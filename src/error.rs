use thiserror::Error;

#[derive(Debug, Error)]
pub enum ShieldError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(String),
    #[error("git error: {0}")]
    Git(String),
    #[error("command failed: {0}")]
    CommandFailed(String),
    #[error("sync drift detected: {0}")]
    SyncDrift(String),
    #[error("gate refused: {0}")]
    Gate(String),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid argument: {0}")]
    InvalidArg(String),
}

pub type Result<T> = std::result::Result<T, ShieldError>;
