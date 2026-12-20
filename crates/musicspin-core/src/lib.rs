pub mod accent;
pub mod audio;
pub mod covers;
pub mod db;
pub mod ipc;
pub mod media_controls;
pub mod paths;
pub mod playback;
pub mod playlist_io;
pub mod queue;
pub mod radio;
pub mod settings;
pub mod skins;
pub mod tags;
pub mod tray;
pub mod updater;
pub mod watcher;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("audio error: {0}")]
    Audio(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("not found: {0}")]
    NotFound(String),
}

pub type Result<T> = std::result::Result<T, Error>;
