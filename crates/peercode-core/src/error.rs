//! Unified error types of peercode-core.

use thiserror::Error;

/// Core error of the library.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("postcard serialization error: {0}")]
    Postcard(#[from] postcard::Error),

    #[error("CRDT error (yrs): {0}")]
    Yrs(String),

    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("disk I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid authentication token")]
    InvalidToken,

    #[error("authentication token expired (> 5 min)")]
    ExpiredToken,

    #[error("incompatible protocol version")]
    VersionMismatch,

    #[error("session full")]
    RoomFull,

    #[error("invalid invite code: {0}")]
    InvalidInviteCode(String),

    #[error("session not found: {0}")]
    SessionNotFound(String),

    #[error("file not found: {0}")]
    FileNotFound(String),

    #[error("network error: {0}")]
    Network(String),

    #[error("mDNS error: {0}")]
    Mdns(String),

    #[error("invalid .peercode snapshot: {0}")]
    InvalidSnapshot(String),

    #[error("snapshot checksum verification failed")]
    ChecksumMismatch,

    #[error("internal error: {0}")]
    Internal(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;
