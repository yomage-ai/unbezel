use thiserror::Error;

/// Error type for hardware capture, encode, decode, and surface operations.
#[derive(Debug, Error)]
pub enum HwError {
    /// Invalid caller configuration (zero dimensions, unsupported fps/bitrate, etc.).
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Invalid input frame, bitstream, or destination buffer.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// Missing OS permission (e.g., macOS Screen Recording TCC consent).
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// Requested codec, pixel format, or backend feature is not supported on this host.
    #[error("unsupported hardware capability: {0}")]
    Unsupported(String),

    /// Timed out waiting for a captured frame or hardware session response.
    #[error("operation timed out: {0}")]
    Timeout(String),

    /// Video encoder or decoder error.
    #[error("codec error: {0}")]
    Codec(String),

    /// Screen capture pipeline error.
    #[error("capture error: {0}")]
    Capture(String),

    /// Zero-copy surface mapping, creation, or readback error.
    #[error("surface error: {0}")]
    Surface(String),

    /// Underlying OS status / HRESULT / FFI error with status code.
    #[error("backend error (code={code}): {message}")]
    Backend { code: i32, message: String },
}

/// Convenience result alias for hardware streaming operations.
pub type HwResult<T> = Result<T, HwError>;
