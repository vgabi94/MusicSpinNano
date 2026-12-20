use std::sync::mpsc;

pub const BTN_PREV_ID: u32 = 1001;
pub const BTN_PLAY_PAUSE_ID: u32 = 1002;
pub const BTN_NEXT_ID: u32 = 1003;

/// High word of `WM_COMMAND`'s `wParam` when a taskbar thumbnail toolbar button is clicked (`THBN_CLICKED`).
pub const THBN_CLICKED_HIWORD: u16 = 0x1800;

/// User action triggered from the Windows taskbar hover thumbnail media buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarCommand {
    Previous,
    TogglePlay,
    Next,
}

/// Playback state projected onto the Windows taskbar thumbnail buttons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TaskbarMediaState {
    pub playing: bool,
    pub has_track: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ButtonGlyph {
    Previous,
    Play,
    Pause,
    Next,
}

/// Decodes a `WM_COMMAND` `wParam` into a `TaskbarCommand` when its high word is `THBN_CLICKED`.
pub fn decode_wm_command(wparam: usize) -> Option<TaskbarCommand> {
    let notify_code = ((wparam >> 16) & 0xFFFF) as u16;
    if notify_code != THBN_CLICKED_HIWORD {
        return None;
    }
    let button_id = (wparam & 0xFFFF) as u32;
    match button_id {
        BTN_PREV_ID => Some(TaskbarCommand::Previous),
        BTN_PLAY_PAUSE_ID => Some(TaskbarCommand::TogglePlay),
        BTN_NEXT_ID => Some(TaskbarCommand::Next),
        _ => None,
    }
}

pub fn play_pause_tooltip(playing: bool) -> &'static str {
    if playing {
        "Pause"
    } else {
        "Play"
    }
}

/// Encodes a UTF-8 tooltip into a fixed-size null-terminated UTF-16 buffer for `THUMBBUTTON::szTip`.
pub fn encode_tooltip_utf16(tip: &str) -> [u16; 260] {
    let mut buf = [0u16; 260];
    for (dst, ch) in buf.iter_mut().take(259).zip(tip.encode_utf16()) {
        *dst = ch;
    }
    buf
}

/// Returns the icon foreground RGB color for the Windows taskbar thumbnail popup.
/// Dark taskbar uses crisp light icons; light taskbar uses crisp dark icons.
pub fn taskbar_icon_rgb(light_theme: bool) -> (u8, u8, u8) {
    if light_theme {
        (24, 24, 24)
    } else {
        (248, 248, 248)
    }
}

/// Rasterizes a crisp 4×4 supersampled premultiplied BGRA bitmap for a transport icon
/// in the 24×24 coordinate space matching `assets/icons/{prev,play,pause,next}.svg`.
pub(crate) fn rasterize_glyph_bgra(
    glyph: ButtonGlyph,
    width: u32,
    height: u32,
    rgb: (u8, u8, u8),
) -> Vec<u8> {
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let mut out = vec![0u8; w * h * 4];
    const SUB: usize = 4;
    const INV_SAMPLES: f32 = 1.0 / ((SUB * SUB) as f32);

    for py in 0..h {
        for px in 0..w {
            let mut hits = 0u32;
            for sy in 0..SUB {
                let y = ((py as f32) + (sy as f32 + 0.5) / (SUB as f32)) / (h as f32) * 24.0;
                for sx in 0..SUB {
                    let x = ((px as f32) + (sx as f32 + 0.5) / (SUB as f32)) / (w as f32) * 24.0;
                    if glyph_contains(glyph, x, y) {
                        hits += 1;
                    }
                }
            }
            if hits > 0 {
                let alpha = ((hits as f32 * INV_SAMPLES * 255.0).round()).clamp(0.0, 255.0) as u8;
                let a = u32::from(alpha);
                let b = ((u32::from(rgb.2) * a + 127) / 255) as u8;
                let g = ((u32::from(rgb.1) * a + 127) / 255) as u8;
                let r = ((u32::from(rgb.0) * a + 127) / 255) as u8;
                let idx = (py * w + px) * 4;
                out[idx] = b;
                out[idx + 1] = g;
                out[idx + 2] = r;
                out[idx + 3] = alpha;
            }
        }
    }
    out
}

fn glyph_contains(glyph: ButtonGlyph, x: f32, y: f32) -> bool {
    match glyph {
        ButtonGlyph::Play => point_in_triangle(x, y, (7.0, 4.5), (19.5, 12.0), (7.0, 19.5)),
        ButtonGlyph::Pause => {
            point_in_rounded_rect(x, y, 5.5, 4.5, 10.0, 19.5, 1.2)
                || point_in_rounded_rect(x, y, 14.0, 4.5, 18.5, 19.5, 1.2)
        }
        ButtonGlyph::Previous => {
            point_in_rounded_rect(x, y, 4.5, 5.0, 7.0, 19.0, 0.9)
                || point_in_triangle(x, y, (19.0, 5.0), (8.8, 12.0), (19.0, 19.0))
        }
        ButtonGlyph::Next => {
            point_in_triangle(x, y, (5.0, 5.0), (15.2, 12.0), (5.0, 19.0))
                || point_in_rounded_rect(x, y, 17.0, 5.0, 19.5, 19.0, 0.9)
        }
    }
}

fn point_in_triangle(
    px: f32,
    py: f32,
    (ax, ay): (f32, f32),
    (bx, by): (f32, f32),
    (cx, cy): (f32, f32),
) -> bool {
    let cross = |x1: f32, y1: f32, x2: f32, y2: f32| (px - x2) * (y1 - y2) - (x1 - x2) * (py - y2);
    let d1 = cross(ax, ay, bx, by);
    let d2 = cross(bx, by, cx, cy);
    let d3 = cross(cx, cy, ax, ay);
    let has_neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
    let has_pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
    !(has_neg && has_pos)
}

fn point_in_rounded_rect(
    px: f32,
    py: f32,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    r: f32,
) -> bool {
    if px < x0 || px > x1 || py < y0 || py > y1 {
        return false;
    }
    let rx = r.min((x1 - x0) * 0.5).min((y1 - y0) * 0.5);
    let cx = px.clamp(x0 + rx, x1 - rx);
    let cy = py.clamp(y0 + rx, y1 - rx);
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy <= rx * rx
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};

    use windows::core::{BOOL, w};
    use windows::Win32::Foundation::{
        ERROR_SUCCESS, HWND, LPARAM, LRESULT, RPC_E_CHANGED_MODE, S_FALSE, S_OK, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject, HGDIOBJ,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows::Win32::UI::Shell::{
        DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, THBF_DISABLED,
        THBF_ENABLED, THB_FLAGS, THB_ICON, THB_TOOLTIP, THUMBBUTTON, TaskbarList,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        ChangeWindowMessageFilterEx, CreateIconIndirect, DestroyIcon, GetSystemMetrics, HICON,
        ICONINFO, MSGFLT_ALLOW, RegisterWindowMessageW, SM_CXSMICON, SM_CYSMICON, WM_COMMAND,
        WM_DPICHANGED, WM_NCDESTROY, WM_SETTINGCHANGE,
    };

    use super::{
        BTN_NEXT_ID, BTN_PLAY_PAUSE_ID, BTN_PREV_ID, ButtonGlyph, TaskbarCommand,
        TaskbarMediaState, decode_wm_command, encode_tooltip_utf16, play_pause_tooltip,
        rasterize_glyph_bgra, taskbar_icon_rgb,
    };

    const SUBCLASS_ID: usize = 0x4D53_4E54; // "MSNT"

    enum SubclassEvent {
        Command(TaskbarCommand),
        TaskbarCreated,
        AppearanceChanged,
    }

    struct SubclassContext {
        tx: mpsc::Sender<SubclassEvent>,
        taskbar_created_msg: u32,
        detached: AtomicBool,
    }

    struct OwnedIcon(HICON);

    impl Drop for OwnedIcon {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DestroyIcon(self.0);
                }
            }
        }
    }

    struct ToolbarIcons {
        prev: OwnedIcon,
        play: OwnedIcon,
        pause: OwnedIcon,
        next: OwnedIcon,
        width: u32,
        height: u32,
        light_theme: bool,
    }

    impl ToolbarIcons {
        fn create(hwnd: HWND) -> Option<Self> {
            let (width, height) = query_small_icon_size(hwnd);
            let light_theme = query_system_uses_light_theme();
            let rgb = taskbar_icon_rgb(light_theme);
            Some(Self {
                prev: create_glyph_icon(ButtonGlyph::Previous, width, height, rgb)?,
                play: create_glyph_icon(ButtonGlyph::Play, width, height, rgb)?,
                pause: create_glyph_icon(ButtonGlyph::Pause, width, height, rgb)?,
                next: create_glyph_icon(ButtonGlyph::Next, width, height, rgb)?,
                width,
                height,
                light_theme,
            })
        }
    }

    pub struct TaskbarToolbar {
        hwnd: HWND,
        taskbar: Option<ITaskbarList3>,
        icons: ToolbarIcons,
        buttons_added: bool,
        add_retries_remaining: u8,
        last_state: TaskbarMediaState,
        rx: mpsc::Receiver<SubclassEvent>,
        subclass_ctx: Arc<SubclassContext>,
        subclass_raw: *const SubclassContext,
        com_initialized: bool,
    }

    impl TaskbarToolbar {
        pub fn attach(hwnd_raw: isize, initial_state: TaskbarMediaState) -> Option<Self> {
            if hwnd_raw == 0 {
                return None;
            }
            let hwnd = HWND(hwnd_raw as *mut c_void);

            let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let com_initialized = if hr == S_OK || hr == S_FALSE {
                true
            } else if hr == RPC_E_CHANGED_MODE {
                false
            } else {
                return None;
            };

            let icons = match ToolbarIcons::create(hwnd) {
                Some(i) => i,
                None => {
                    if com_initialized {
                        unsafe { CoUninitialize() };
                    }
                    return None;
                }
            };

            let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) };
            unsafe {
                if taskbar_created_msg != 0 {
                    let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_created_msg, MSGFLT_ALLOW, None);
                }
                let _ = ChangeWindowMessageFilterEx(hwnd, WM_COMMAND, MSGFLT_ALLOW, None);
            }

            let (tx, rx) = mpsc::channel::<SubclassEvent>();
            let subclass_ctx = Arc::new(SubclassContext {
                tx,
                taskbar_created_msg,
                detached: AtomicBool::new(false),
            });
            let subclass_raw = Arc::into_raw(Arc::clone(&subclass_ctx));
            let installed = unsafe {
                SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, subclass_raw as usize)
                    .as_bool()
            };
            if !installed {
                unsafe {
                    let _ = Arc::from_raw(subclass_raw);
                    if com_initialized {
                        CoUninitialize();
                    }
                }
                return None;
            }

            let taskbar = create_taskbar_list();
            let mut toolbar = Self {
                hwnd,
                taskbar,
                icons,
                buttons_added: false,
                add_retries_remaining: 20,
                last_state: initial_state,
                rx,
                subclass_ctx,
                subclass_raw,
                com_initialized,
            };
            toolbar.try_add_buttons();
            Some(toolbar)
        }

        pub fn poll_commands(&mut self) -> Vec<TaskbarCommand> {
            let mut commands = Vec::new();
            let mut recreate_taskbar = false;
            let mut refresh_appearance = false;

            while let Ok(ev) = self.rx.try_recv() {
                match ev {
                    SubclassEvent::Command(cmd) => commands.push(cmd),
                    SubclassEvent::TaskbarCreated => recreate_taskbar = true,
                    SubclassEvent::AppearanceChanged => refresh_appearance = true,
                }
            }

            if refresh_appearance {
                let (w, h) = query_small_icon_size(self.hwnd);
                let light = query_system_uses_light_theme();
                if w != self.icons.width || h != self.icons.height || light != self.icons.light_theme
                {
                    if let Some(new_icons) = ToolbarIcons::create(self.hwnd) {
                        let old_icons = std::mem::replace(&mut self.icons, new_icons);
                        if self.buttons_added {
                            self.try_update_buttons();
                        }
                        drop(old_icons);
                    }
                }
            }

            if recreate_taskbar {
                self.taskbar = create_taskbar_list();
                self.buttons_added = false;
                if !self.try_add_buttons() {
                    // If Explorer kept the existing toolbar across a message resend, update in place.
                    if self.try_update_buttons() {
                        self.buttons_added = true;
                    }
                }
            }

            commands
        }

        pub fn sync_state(&mut self, state: TaskbarMediaState) {
            let state_changed = state != self.last_state;
            self.last_state = state;

            if !self.buttons_added {
                if self.add_retries_remaining > 0 {
                    self.add_retries_remaining -= 1;
                    if self.taskbar.is_none() {
                        self.taskbar = create_taskbar_list();
                    }
                    self.try_add_buttons();
                }
                return;
            }

            if state_changed {
                self.try_update_buttons();
            }
        }

        fn build_buttons(&self) -> [THUMBBUTTON; 3] {
            let mask = THB_ICON | THB_TOOLTIP | THB_FLAGS;
            let flags = if self.last_state.has_track {
                THBF_ENABLED
            } else {
                THBF_DISABLED
            };
            let play_icon = if self.last_state.playing {
                self.icons.pause.0
            } else {
                self.icons.play.0
            };

            [
                THUMBBUTTON {
                    dwMask: mask,
                    iId: BTN_PREV_ID,
                    iBitmap: 0,
                    hIcon: self.icons.prev.0,
                    szTip: encode_tooltip_utf16("Previous"),
                    dwFlags: flags,
                },
                THUMBBUTTON {
                    dwMask: mask,
                    iId: BTN_PLAY_PAUSE_ID,
                    iBitmap: 0,
                    hIcon: play_icon,
                    szTip: encode_tooltip_utf16(play_pause_tooltip(self.last_state.playing)),
                    dwFlags: flags,
                },
                THUMBBUTTON {
                    dwMask: mask,
                    iId: BTN_NEXT_ID,
                    iBitmap: 0,
                    hIcon: self.icons.next.0,
                    szTip: encode_tooltip_utf16("Next"),
                    dwFlags: flags,
                },
            ]
        }

        fn try_add_buttons(&mut self) -> bool {
            let Some(tb) = &self.taskbar else {
                return false;
            };
            let buttons = self.build_buttons();
            if unsafe { tb.ThumbBarAddButtons(self.hwnd, &buttons) }.is_ok() {
                self.buttons_added = true;
                true
            } else {
                false
            }
        }

        fn try_update_buttons(&self) -> bool {
            let Some(tb) = &self.taskbar else {
                return false;
            };
            let buttons = self.build_buttons();
            unsafe { tb.ThumbBarUpdateButtons(self.hwnd, &buttons) }.is_ok()
        }
    }

    impl Drop for TaskbarToolbar {
        fn drop(&mut self) {
            if !self.subclass_ctx.detached.swap(true, Ordering::AcqRel) {
                let removed = unsafe {
                    RemoveWindowSubclass(self.hwnd, Some(subclass_proc), SUBCLASS_ID).as_bool()
                };
                if removed {
                    unsafe {
                        let _ = Arc::from_raw(self.subclass_raw);
                    }
                }
            }
            // Release COM interface before CoUninitialize.
            self.taskbar = None;
            if self.com_initialized {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        uid_subclass: usize,
        dw_ref_data: usize,
    ) -> LRESULT {
        if dw_ref_data != 0 {
            let ctx = unsafe { &*(dw_ref_data as *const SubclassContext) };
            if msg == WM_COMMAND {
                if let Some(cmd) = decode_wm_command(wparam.0) {
                    let _ = ctx.tx.send(SubclassEvent::Command(cmd));
                    return LRESULT(0);
                }
            } else if ctx.taskbar_created_msg != 0 && msg == ctx.taskbar_created_msg {
                let _ = ctx.tx.send(SubclassEvent::TaskbarCreated);
            } else if msg == WM_SETTINGCHANGE || msg == WM_DPICHANGED {
                let _ = ctx.tx.send(SubclassEvent::AppearanceChanged);
            } else if msg == WM_NCDESTROY {
                if !ctx.detached.swap(true, Ordering::AcqRel) {
                    unsafe {
                        let _ = RemoveWindowSubclass(hwnd, Some(subclass_proc), uid_subclass);
                        let _ = Arc::from_raw(dw_ref_data as *const SubclassContext);
                    }
                }
            }
        }
        unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
    }

    fn create_taskbar_list() -> Option<ITaskbarList3> {
        let tb: ITaskbarList3 =
            unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }.ok()?;
        unsafe { tb.HrInit() }.ok()?;
        Some(tb)
    }

    fn query_small_icon_size(hwnd: HWND) -> (u32, u32) {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let (cx, cy) = if dpi > 0 {
            unsafe {
                (
                    GetSystemMetricsForDpi(SM_CXSMICON, dpi),
                    GetSystemMetricsForDpi(SM_CYSMICON, dpi),
                )
            }
        } else {
            unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) }
        };
        let w = if cx > 0 { cx as u32 } else { 16 }.clamp(16, 64);
        let h = if cy > 0 { cy as u32 } else { 16 }.clamp(16, 64);
        (w, h)
    }

    fn query_system_uses_light_theme() -> bool {
        let mut value: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
                w!("SystemUsesLightTheme"),
                RRF_RT_REG_DWORD,
                None,
                Some((&mut value as *mut u32).cast::<c_void>()),
                Some(&mut size),
            )
        };
        status == ERROR_SUCCESS && value != 0
    }

    fn create_glyph_icon(
        glyph: ButtonGlyph,
        width: u32,
        height: u32,
        rgb: (u8, u8, u8),
    ) -> Option<OwnedIcon> {
        let pixels = rasterize_glyph_bgra(glyph, width, height, rgb);
        create_bgra_hicon(&pixels, width, height)
    }

    fn create_bgra_hicon(bgra: &[u8], width: u32, height: u32) -> Option<OwnedIcon> {
        let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
        if bgra.len() != expected {
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // top-down DIB
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: Default::default(),
        };

        let mut bits: *mut c_void = ptr::null_mut();
        let hbm_color =
            unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
        if bits.is_null() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            }
            return None;
        }
        unsafe {
            ptr::copy_nonoverlapping(bgra.as_ptr(), bits.cast::<u8>(), bgra.len());
        }

        // All-zero 1bpp AND mask so Windows renders using the 32-bit alpha channel in hbmColor.
        let mask_stride = ((width as usize + 15) / 16) * 2;
        let mask_bytes = vec![0u8; mask_stride * height as usize];
        let hbm_mask = unsafe {
            CreateBitmap(
                width as i32,
                height as i32,
                1,
                1,
                Some(mask_bytes.as_ptr().cast::<c_void>()),
            )
        };
        if hbm_mask.is_invalid() {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(hbm_color.0));
            }
            return None;
        }

        let icon_info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = unsafe { CreateIconIndirect(&icon_info) }.ok();

        unsafe {
            let _ = DeleteObject(HGDIOBJ(hbm_mask.0));
            let _ = DeleteObject(HGDIOBJ(hbm_color.0));
        }

        icon.map(OwnedIcon)
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{TaskbarCommand, TaskbarMediaState};

    pub struct TaskbarToolbar;

    impl TaskbarToolbar {
        pub fn attach(_hwnd_raw: isize, _initial_state: TaskbarMediaState) -> Option<Self> {
            None
        }

        pub fn poll_commands(&mut self) -> Vec<TaskbarCommand> {
            Vec::new()
        }

        pub fn sync_state(&mut self, _state: TaskbarMediaState) {}
    }
}

pub use platform::TaskbarToolbar;

// Suppress unused import warning on non-Windows targets where `mpsc` is only used in platform::windows.
#[allow(dead_code)]
fn _keep_mpsc_imported(_: Option<mpsc::Sender<()>>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_wm_command_matches_only_thbn_clicked_button_ids() {
        let pack = |hi: u16, lo: u16| ((usize::from(hi)) << 16) | usize::from(lo);

        assert_eq!(
            decode_wm_command(pack(THBN_CLICKED_HIWORD, BTN_PREV_ID as u16)),
            Some(TaskbarCommand::Previous)
        );
        assert_eq!(
            decode_wm_command(pack(THBN_CLICKED_HIWORD, BTN_PLAY_PAUSE_ID as u16)),
            Some(TaskbarCommand::TogglePlay)
        );
        assert_eq!(
            decode_wm_command(pack(THBN_CLICKED_HIWORD, BTN_NEXT_ID as u16)),
            Some(TaskbarCommand::Next)
        );

        // Wrong notification code or unknown button ID must be ignored
        assert_eq!(decode_wm_command(pack(0, BTN_PLAY_PAUSE_ID as u16)), None);
        assert_eq!(decode_wm_command(pack(THBN_CLICKED_HIWORD, 9999)), None);
    }

    #[test]
    fn tooltip_encoding_and_theme_colors_are_well_formed() {
        assert_eq!(play_pause_tooltip(false), "Play");
        assert_eq!(play_pause_tooltip(true), "Pause");

        let tip = encode_tooltip_utf16("Previous");
        let decoded: String = tip.iter().take_while(|&&u| u != 0).map(|&u| char::from_u32(u as u32).unwrap()).collect();
        assert_eq!(decoded, "Previous");
        assert_eq!(tip[259], 0);

        // Overlong tooltip truncates safely and remains null-terminated
        let long = "x".repeat(400);
        let tip_long = encode_tooltip_utf16(&long);
        assert_eq!(tip_long[258], b'x' as u16);
        assert_eq!(tip_long[259], 0);

        let dark_fg = taskbar_icon_rgb(false);
        let light_fg = taskbar_icon_rgb(true);
        assert!(dark_fg.0 > 200 && dark_fg.1 > 200 && dark_fg.2 > 200);
        assert!(light_fg.0 < 60 && light_fg.1 < 60 && light_fg.2 < 60);
    }

    #[test]
    fn rasterized_transport_glyphs_have_visible_pixels_and_valid_premultiplied_alpha() {
        for glyph in [
            ButtonGlyph::Previous,
            ButtonGlyph::Play,
            ButtonGlyph::Pause,
            ButtonGlyph::Next,
        ] {
            for size in [16u32, 24u32, 32u32] {
                let buf = rasterize_glyph_bgra(glyph, size, size, (248, 248, 248));
                assert_eq!(buf.len(), (size * size * 4) as usize);

                let mut non_empty = 0usize;
                for px in buf.chunks_exact(4) {
                    let [b, g, r, a] = [px[0], px[1], px[2], px[3]];
                    // Premultiplied channels must never exceed alpha
                    assert!(b <= a && g <= a && r <= a);
                    if a > 0 {
                        non_empty += 1;
                    }
                }
                assert!(
                    non_empty >= (size as usize),
                    "glyph {glyph:?} at {size}px should have visible pixels"
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_hicon_creation_and_hidden_window_attach_cleanup_safely() {
        use std::ffi::c_void;
        use std::ptr;
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WINDOW_STYLE};

        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("MusicSpinNanoTaskbarTest"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                Some(ptr::null::<c_void>()),
            )
            .expect("test window creation")
        };

        let mut tb = TaskbarToolbar::attach(
            hwnd.0 as isize,
            TaskbarMediaState {
                playing: false,
                has_track: true,
            },
        )
        .expect("taskbar toolbar attach should succeed on real HWND");

        // Simulating WM_COMMAND with THBN_CLICKED delivers commands through the subclass
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_COMMAND};
        let wparam = ((THBN_CLICKED_HIWORD as usize) << 16) | (BTN_PLAY_PAUSE_ID as usize);
        unsafe {
            let _ = SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(wparam)), Some(LPARAM(0)));
        }
        assert_eq!(tb.poll_commands(), vec![TaskbarCommand::TogglePlay]);

        tb.sync_state(TaskbarMediaState {
            playing: true,
            has_track: true,
        });
        drop(tb);

        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}
