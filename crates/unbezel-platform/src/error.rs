use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("platform capability unavailable: {0}")]
    Unsupported(String),
    #[error("missing OS permission: {0}")]
    PermissionDenied(String),
    #[error("OS API error: {0}")]
    Os(String),
    #[error("clipboard error: {0}")]
    Clipboard(String),
}
