//! Error types for the octo-dl library.

use thiserror::Error;

/// DLC parsing and decryption service failures.
#[derive(Error, Debug)]
pub enum DlcError {
    /// The DLC file could not be read.
    #[error("failed to read DLC file")]
    ReadFile(#[source] std::io::Error),
    /// The DLC content is shorter than the minimum supported size.
    #[error("DLC content too small (minimum {minimum} bytes)")]
    ContentTooSmall { minimum: usize },
    /// The fixed-size encryption key is missing.
    #[error("DLC content is missing its encryption key")]
    MissingEncryptionKey,
    /// A DLC component is not valid UTF-8.
    #[error("DLC {component} is not valid UTF-8")]
    InvalidUtf8 {
        component: &'static str,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
    },
    /// A DLC component is not valid standard base64.
    #[error("DLC {component} is not valid base64")]
    InvalidBase64 {
        component: &'static str,
        #[source]
        source: base64::DecodeError,
    },
    /// The DLC key or encrypted data does not begin on a UTF-8 boundary.
    #[error("DLC {component} does not start on a UTF-8 boundary")]
    InvalidUtf8Boundary { component: &'static str },
    /// The decryption service request failed.
    #[error("DLC decryption service request failed")]
    ServiceRequest(#[source] reqwest::Error),
    /// The decryption service returned a non-success status.
    #[error("DLC decryption service returned HTTP status {0}")]
    ServiceStatus(reqwest::StatusCode),
    /// The decryption service response did not contain an RC value.
    #[error("DLC decryption service response is malformed")]
    MalformedServiceResponse,
    /// The decryption service rate limited this request.
    #[error("DLC decryption service rate limited the request")]
    ServiceRateLimited,
    /// The service key has a malformed block length.
    #[error("DLC service key has an invalid block length")]
    InvalidServiceKeyLength,
    /// Repeated service requests failed; the final failure is preserved.
    #[error("DLC decryption service failed after retries")]
    ServiceRetriesExceeded(#[source] Box<Self>),
    /// The DLC encrypted payload could not be decrypted.
    #[error("failed to decrypt DLC content")]
    DecryptionFailed,
    /// The decrypted payload contained no MEGA links.
    #[error("no MEGA links found in DLC content")]
    NoMegaLinks,
}

/// Errors that can occur during download operations.
#[derive(Error, Debug)]
pub enum Error {
    /// Error from the MEGA API.
    #[error("MEGA API error: {0}")]
    Mega(#[from] mega::Error),

    /// DLC file parsing failed.
    #[error("DLC parsing failed: {0}")]
    Dlc(#[from] DlcError),

    /// I/O error during file operations.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// File already exists and force overwrite is disabled.
    #[error("File already exists: {path}")]
    FileExists {
        /// Path to the existing file.
        path: String,
    },

    /// Download operation failed.
    #[error("Download failed: {0}")]
    Download(String),

    /// Download configuration cannot be used for a transfer.
    #[error("Invalid download configuration: {0}")]
    InvalidDownloadConfig(#[from] crate::config::DownloadConfigError),

    /// A persisted session snapshot violates its invariants.
    #[error("Invalid session snapshot: {0}")]
    InvalidSessionSnapshot(#[from] crate::core::SnapshotValidationError),

    /// HTTP request error.
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// Download was cancelled by user.
    #[error("Download cancelled")]
    Cancelled,
}

impl Error {
    #[must_use]
    pub const fn is_cancelled(&self) -> bool {
        match self {
            Self::Cancelled => true,
            Self::Mega(_)
            | Self::Dlc(_)
            | Self::Io(_)
            | Self::FileExists { .. }
            | Self::Download(_)
            | Self::InvalidDownloadConfig(_)
            | Self::InvalidSessionSnapshot(_)
            | Self::Http(_) => false,
        }
    }
}

/// A specialized `Result` type for octo-dl operations.
pub type Result<T> = std::result::Result<T, Error>;
