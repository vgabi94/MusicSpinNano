use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use musicspin_core::paths::DataDirectory;
use musicspin_core::updater::{
    DEFAULT_LATEST_RELEASE_URL, DownloadProgress, InstallStage, InstalledUpdate, PlatformTarget,
    ReleaseInfo, SemVer, UpdateCheckResult, UpdateError, check_latest_release,
    cleanup_update_artifacts, download_and_install_release, format_relative_check_time,
};
use slint::SharedString;

use crate::MainWindow;

const STATUS_IDLE: i32 = 0;
const STATUS_CHECKING: i32 = 1;
const STATUS_UP_TO_DATE: i32 = 2;
const STATUS_AVAILABLE: i32 = 3;
const STATUS_ERROR: i32 = 4;
const STATUS_INSTALLED: i32 = 5;

const DIALOG_HIDDEN: i32 = 0;
const DIALOG_AVAILABLE: i32 = 1;
const DIALOG_DOWNLOADING: i32 = 2;
const DIALOG_FAILED: i32 = 3;
const DIALOG_INSTALLED: i32 = 4;

enum UpdateWorkerEvent {
    CheckFinished {
        manual: bool,
        result: Result<UpdateCheckResult, UpdateError>,
    },
    InstallProgress(InstallStage),
    InstallFinished(Result<InstalledUpdate, UpdateError>),
}

enum UpdatePhase {
    Idle,
    Checking,
    UpToDate {
        checked_at: Instant,
    },
    Available {
        release: ReleaseInfo,
        checked_at: Instant,
    },
    Downloading {
        release: ReleaseInfo,
        stage: InstallStage,
        cancelling: bool,
        cancel: Arc<AtomicBool>,
    },
    Installed {
        version: SemVer,
        main_binary_path: PathBuf,
    },
    Failed {
        is_check: bool,
        error: UpdateError,
        release: Option<ReleaseInfo>,
        checked_at: Instant,
    },
}

pub struct UpdateController {
    current_version: String,
    api_url: String,
    allow_localhost: bool,
    target_override: Option<PlatformTarget>,
    install_dir: Option<PathBuf>,
    updates_dir: PathBuf,
    phase: UpdatePhase,
    worker_rx: Option<mpsc::Receiver<UpdateWorkerEvent>>,
    dialog_visible: bool,
    last_relative_refresh: Instant,
}

impl UpdateController {
    pub fn new(data_dir: &DataDirectory) -> Self {
        let install_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from));
        let updates_dir = data_dir.updates_dir();

        if let Some(dir) = install_dir.as_deref() {
            cleanup_update_artifacts(dir, &updates_dir);
        }

        Self {
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            api_url: DEFAULT_LATEST_RELEASE_URL.to_string(),
            allow_localhost: false,
            target_override: None,
            install_dir,
            updates_dir,
            phase: UpdatePhase::Idle,
            worker_rx: None,
            dialog_visible: false,
            last_relative_refresh: Instant::now(),
        }
    }

    #[cfg(test)]
    pub fn with_test_config(
        current_version: impl Into<String>,
        api_url: impl Into<String>,
        target: PlatformTarget,
        install_dir: PathBuf,
        updates_dir: PathBuf,
    ) -> Self {
        Self {
            current_version: current_version.into(),
            api_url: api_url.into(),
            allow_localhost: true,
            target_override: Some(target),
            install_dir: Some(install_dir),
            updates_dir,
            phase: UpdatePhase::Idle,
            worker_rx: None,
            dialog_visible: false,
            last_relative_refresh: Instant::now(),
        }
    }

    fn effective_target(&self) -> Option<PlatformTarget> {
        self.target_override.or_else(PlatformTarget::current)
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.phase,
            UpdatePhase::Checking | UpdatePhase::Downloading { .. }
        )
    }

    pub fn sync_to_ui(&self, win: &MainWindow) {
        win.set_update_current_version(SharedString::from(self.current_version.as_str()));
        win.set_update_version_label(SharedString::from(format!(
            "Version {}  ·  GitHub Releases",
            self.current_version
        )));

        match &self.phase {
            UpdatePhase::Idle => {
                win.set_update_check_busy(false);
                win.set_update_status_kind(STATUS_IDLE);
                win.set_update_status_title(SharedString::from("No checks yet"));
                win.set_update_status_subtitle(SharedString::from(
                    "You can also check manually at any time.",
                ));
                win.set_update_action_label(SharedString::from("Check for updates"));
                win.set_update_dialog_mode(DIALOG_HIDDEN);
            }
            UpdatePhase::Checking => {
                win.set_update_check_busy(true);
                win.set_update_status_kind(STATUS_CHECKING);
                win.set_update_status_title(SharedString::from("Checking for updates…"));
                win.set_update_status_subtitle(SharedString::from("Contacting GitHub Releases."));
                win.set_update_action_label(SharedString::from("Checking…"));
                win.set_update_dialog_mode(DIALOG_HIDDEN);
            }
            UpdatePhase::UpToDate { checked_at } => {
                win.set_update_check_busy(false);
                win.set_update_status_kind(STATUS_UP_TO_DATE);
                win.set_update_status_title(SharedString::from("You’re up to date"));
                win.set_update_status_subtitle(SharedString::from(format_relative_check_time(
                    checked_at.elapsed(),
                )));
                win.set_update_action_label(SharedString::from("Check for updates"));
                win.set_update_dialog_mode(DIALOG_HIDDEN);
            }
            UpdatePhase::Available {
                release,
                checked_at,
            } => {
                win.set_update_check_busy(false);
                win.set_update_status_kind(STATUS_AVAILABLE);
                win.set_update_status_title(SharedString::from(format!(
                    "Update {} available",
                    release.version
                )));
                win.set_update_status_subtitle(SharedString::from(format!(
                    "{} · Click to update",
                    format_relative_check_time(checked_at.elapsed())
                )));
                win.set_update_action_label(SharedString::from("Check for updates"));
                win.set_update_available_version(SharedString::from(release.version.to_string()));
                win.set_update_dialog_mode(if self.dialog_visible {
                    DIALOG_AVAILABLE
                } else {
                    DIALOG_HIDDEN
                });
            }
            UpdatePhase::Downloading {
                release,
                stage,
                cancelling,
                ..
            } => {
                win.set_update_check_busy(true);
                win.set_update_status_kind(STATUS_CHECKING);
                win.set_update_status_title(SharedString::from(format!(
                    "Updating to {}…",
                    release.version
                )));
                win.set_update_action_label(SharedString::from("Updating…"));
                win.set_update_available_version(SharedString::from(release.version.to_string()));

                let (pct, line1, line2, can_cancel) = match stage {
                    InstallStage::Downloading(DownloadProgress { percent, .. }) => (
                        i32::from(*percent),
                        if *cancelling {
                            "Cancelling download…"
                        } else {
                            "Downloading from GitHub Releases…"
                        },
                        "Installation starts automatically when ready.",
                        !*cancelling,
                    ),
                    InstallStage::Verifying => (
                        100,
                        "Verifying update checksum…",
                        "Checking SHA-256 signature before installing.",
                        !*cancelling,
                    ),
                    InstallStage::Installing => (
                        100,
                        "Installing update…",
                        "Preserving settings, library, playlists and skins.",
                        false,
                    ),
                };
                win.set_update_status_subtitle(SharedString::from(line1));
                win.set_update_download_percent(pct);
                win.set_update_progress_line_1(SharedString::from(line1));
                win.set_update_progress_line_2(SharedString::from(line2));
                win.set_update_can_cancel(can_cancel);
                win.set_update_dialog_mode(if self.dialog_visible {
                    DIALOG_DOWNLOADING
                } else {
                    DIALOG_HIDDEN
                });
            }
            UpdatePhase::Installed { version, .. } => {
                win.set_update_check_busy(false);
                win.set_update_status_kind(STATUS_INSTALLED);
                win.set_update_status_title(SharedString::from(format!(
                    "Update {version} installed"
                )));
                win.set_update_status_subtitle(SharedString::from(
                    "Restart MusicSpinNano to apply.",
                ));
                win.set_update_action_label(SharedString::from("Restart now"));
                win.set_update_available_version(SharedString::from(version.to_string()));
                win.set_update_dialog_mode(if self.dialog_visible {
                    DIALOG_INSTALLED
                } else {
                    DIALOG_HIDDEN
                });
            }
            UpdatePhase::Failed {
                is_check,
                error,
                checked_at,
                ..
            } => {
                win.set_update_check_busy(false);
                win.set_update_status_kind(STATUS_ERROR);
                let title = if *is_check {
                    "Check failed"
                } else {
                    "Update failed"
                };
                win.set_update_status_title(SharedString::from(title));
                win.set_update_status_subtitle(SharedString::from(format!(
                    "{} ({})",
                    error.ui_headline(*is_check),
                    format_relative_check_time(checked_at.elapsed())
                )));
                win.set_update_action_label(SharedString::from("Check for updates"));
                win.set_update_error_title(SharedString::from(title));
                win.set_update_error_headline(SharedString::from(error.ui_headline(*is_check)));
                win.set_update_error_detail(SharedString::from(error.ui_detail()));
                win.set_update_dialog_mode(if self.dialog_visible {
                    DIALOG_FAILED
                } else {
                    DIALOG_HIDDEN
                });
            }
        }
    }

    fn close_other_overlays(win: &MainWindow) {
        win.set_settings_open(false);
        win.set_about_open(false);
        win.set_menu_open(false);
        win.set_filter_open(false);
    }

    pub fn start_check(&mut self, win: &MainWindow, manual: bool) {
        if matches!(self.phase, UpdatePhase::Installed { .. }) {
            if manual {
                Self::close_other_overlays(win);
                self.dialog_visible = true;
                self.sync_to_ui(win);
            }
            return;
        }
        if self.is_busy() {
            return;
        }

        let Some(target) = self.effective_target() else {
            self.phase = UpdatePhase::Failed {
                is_check: true,
                error: UpdateError::UnsupportedPlatform,
                release: None,
                checked_at: Instant::now(),
            };
            if manual {
                Self::close_other_overlays(win);
                self.dialog_visible = true;
            }
            self.sync_to_ui(win);
            return;
        };

        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.phase = UpdatePhase::Checking;
        self.dialog_visible = false;
        self.sync_to_ui(win);

        let current_version = self.current_version.clone();
        let api_url = self.api_url.clone();
        let allow_localhost = self.allow_localhost;
        let _ = thread::Builder::new()
            .name("musicspin-updater-check".into())
            .spawn(move || {
                let result =
                    check_latest_release(&current_version, &api_url, target, allow_localhost);
                let _ = tx.send(UpdateWorkerEvent::CheckFinished { manual, result });
            });
    }

    pub fn start_download_and_install(&mut self, win: &MainWindow) {
        if self.is_busy() {
            return;
        }
        let release = match &self.phase {
            UpdatePhase::Available { release, .. } => release.clone(),
            UpdatePhase::Failed {
                release: Some(release),
                ..
            } => release.clone(),
            _ => return,
        };

        let Some(target) = self.effective_target() else {
            self.phase = UpdatePhase::Failed {
                is_check: false,
                error: UpdateError::UnsupportedPlatform,
                release: Some(release),
                checked_at: Instant::now(),
            };
            self.dialog_visible = true;
            self.sync_to_ui(win);
            return;
        };

        let Some(install_dir) = self.install_dir.clone() else {
            self.phase = UpdatePhase::Failed {
                is_check: false,
                error: UpdateError::NotWritable("unable to locate application folder".to_string()),
                release: Some(release),
                checked_at: Instant::now(),
            };
            self.dialog_visible = true;
            self.sync_to_ui(win);
            return;
        };

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.phase = UpdatePhase::Downloading {
            release: release.clone(),
            stage: InstallStage::Downloading(DownloadProgress {
                downloaded_bytes: 0,
                total_bytes: release.asset_size,
                percent: 0,
            }),
            cancelling: false,
            cancel: Arc::clone(&cancel),
        };
        Self::close_other_overlays(win);
        self.dialog_visible = true;
        self.sync_to_ui(win);

        let updates_dir = self.updates_dir.clone();
        let allow_localhost = self.allow_localhost;
        let _ = thread::Builder::new()
            .name("musicspin-updater-install".into())
            .spawn(move || {
                let res = download_and_install_release(
                    &release,
                    &install_dir,
                    &updates_dir,
                    target,
                    allow_localhost,
                    &cancel,
                    |stage| {
                        let _ = tx.send(UpdateWorkerEvent::InstallProgress(stage));
                    },
                );
                let _ = tx.send(UpdateWorkerEvent::InstallFinished(res));
            });
    }

    pub fn cancel_download(&mut self, win: &MainWindow) {
        if let UpdatePhase::Downloading {
            stage,
            cancelling,
            cancel,
            ..
        } = &mut self.phase
            && !matches!(stage, InstallStage::Installing)
        {
            cancel.store(true, Ordering::Relaxed);
            *cancelling = true;
            self.sync_to_ui(win);
        }
    }

    pub fn dismiss_dialog(&mut self, win: &MainWindow) {
        if matches!(self.phase, UpdatePhase::Downloading { .. }) {
            return;
        }
        self.dialog_visible = false;
        self.sync_to_ui(win);
    }

    pub fn open_action_from_settings(&mut self, win: &MainWindow) {
        if matches!(
            self.phase,
            UpdatePhase::Available { .. } | UpdatePhase::Installed { .. }
        ) {
            Self::close_other_overlays(win);
            self.dialog_visible = true;
            self.sync_to_ui(win);
        }
    }

    pub fn retry(&mut self, win: &MainWindow) {
        let retry_download = matches!(
            self.phase,
            UpdatePhase::Failed {
                is_check: false,
                release: Some(_),
                ..
            }
        );
        if retry_download {
            self.start_download_and_install(win);
        } else {
            self.start_check(win, true);
        }
    }

    pub fn installed_binary_for_restart(&self) -> Option<PathBuf> {
        match &self.phase {
            UpdatePhase::Installed {
                main_binary_path, ..
            } => Some(main_binary_path.clone()),
            _ => None,
        }
    }

    pub fn poll(&mut self, win: &MainWindow) {
        let mut events = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.worker_rx {
            loop {
                match rx.try_recv() {
                    Ok(ev) => events.push(ev),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if disconnected {
            self.worker_rx = None;
        }

        let mut dirty = false;
        for ev in events {
            match ev {
                UpdateWorkerEvent::CheckFinished { manual, result } => {
                    self.worker_rx = None;
                    let now = Instant::now();
                    match result {
                        Ok(UpdateCheckResult::UpToDate { .. }) => {
                            self.phase = UpdatePhase::UpToDate { checked_at: now };
                            self.dialog_visible = false;
                        }
                        Ok(UpdateCheckResult::UpdateAvailable { release, .. }) => {
                            self.phase = UpdatePhase::Available {
                                release,
                                checked_at: now,
                            };
                            Self::close_other_overlays(win);
                            self.dialog_visible = true;
                        }
                        Err(error) => {
                            self.phase = UpdatePhase::Failed {
                                is_check: true,
                                error,
                                release: None,
                                checked_at: now,
                            };
                            if manual {
                                Self::close_other_overlays(win);
                                self.dialog_visible = true;
                            } else {
                                self.dialog_visible = false;
                            }
                        }
                    }
                    dirty = true;
                }
                UpdateWorkerEvent::InstallProgress(new_stage) => {
                    if let UpdatePhase::Downloading { stage, .. } = &mut self.phase {
                        *stage = new_stage;
                        dirty = true;
                    }
                }
                UpdateWorkerEvent::InstallFinished(result) => {
                    self.worker_rx = None;
                    let active_release = match &self.phase {
                        UpdatePhase::Downloading { release, .. } => Some(release.clone()),
                        _ => None,
                    };
                    match result {
                        Ok(installed) => {
                            self.phase = UpdatePhase::Installed {
                                version: installed.version,
                                main_binary_path: installed.main_binary_path,
                            };
                            Self::close_other_overlays(win);
                            self.dialog_visible = true;
                        }
                        Err(UpdateError::Cancelled) => {
                            if let Some(release) = active_release {
                                self.phase = UpdatePhase::Available {
                                    release,
                                    checked_at: Instant::now(),
                                };
                            } else {
                                self.phase = UpdatePhase::Idle;
                            }
                            self.dialog_visible = false;
                        }
                        Err(error) => {
                            self.phase = UpdatePhase::Failed {
                                is_check: false,
                                error,
                                release: active_release,
                                checked_at: Instant::now(),
                            };
                            Self::close_other_overlays(win);
                            self.dialog_visible = true;
                        }
                    }
                    dirty = true;
                }
            }
        }

        if !dirty
            && win.get_settings_open()
            && win.get_settings_tab() == 4
            && self.last_relative_refresh.elapsed() >= Duration::from_secs(15)
            && matches!(
                self.phase,
                UpdatePhase::UpToDate { .. }
                    | UpdatePhase::Available { .. }
                    | UpdatePhase::Failed { .. }
            )
        {
            self.last_relative_refresh = Instant::now();
            dirty = true;
        }

        if dirty {
            self.sync_to_ui(win);
        }
    }
}
