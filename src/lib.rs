//! octo-dl - A library for downloading files from MEGA.
//!
//! This library provides core functionality for downloading files from MEGA,
//! abstracted from any specific UI or display framework.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use octo_dl::{Downloader, DownloadConfig, DownloadProgress, NoProgress};
//!
//! # async fn example() -> octo_dl::Result<()> {
//! // Create a MEGA client
//! let http = mega::http_client_builder()?.build()?;
//! let mut client = mega::Client::builder().build(http)?;
//! client.login("email", "password", None).await?;
//!
//! // Create downloader with default config
//! let downloader = Downloader::new(client, DownloadConfig::default());
//!
//! // Fetch nodes from a URL and download the first file node
//! let nodes = downloader.client().fetch_public_nodes("https://mega.nz/...").await?;
//! let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);
//! if let Some(node) = nodes.roots().find(|node| node.kind().is_file()) {
//!     let stats = downloader.download_file(node, node.name(), &progress, None).await?;
//!     println!("Downloaded {} bytes", stats.size);
//! }
//! # Ok(())
//! # }
//! ```

#![cfg_attr(test, allow(clippy::disallowed_macros))]

pub mod cli_flags;
pub mod config;
pub mod core;
pub mod dlc;
pub mod download;
pub mod error;
#[cfg(any(feature = "fake-mega", test))]
pub mod fake_mega;
pub mod format;
pub mod fs;
pub mod stats;
#[cfg(test)]
mod test_support;
pub mod url;

// Re-export main types for convenience
pub use config::{
    ApiConfig, ApiKey, ApiKeyError, DownloadConfig, DownloadConfigError, NonEmptyPath,
    ServiceConfig, ServiceCredentials,
};
pub use core::{
    FileState, PackageSnapshot, SavedCredentials, SavedMegaSession, SessionId, SessionSnapshot,
};
pub use dlc::{DlcKeyCache, parse_dlc_data, parse_dlc_file};
pub use download::{
    CompletedFileVerify, DownloadItem, DownloadProgress, Downloader, NoProgress, OwnedDownloadItem,
    ResumeReverify, fetch_public_nodes,
};
pub use error::{Error, Result};
pub use format::{format_bytes, format_duration};
pub use fs::{FileSystem, TokioFileSystem};
pub use stats::{DownloadStatsTracker, FileStats, SessionStats, SessionStatsBuilder};
pub use url::{DlcPath, DownloadSource, MegaUrl, SourceParseError, extract_urls, is_dlc_path};

// Re-export mega types used in the public API
pub use mega::{Client as MegaClient, Node, Nodes};

#[cfg(feature = "tui")]
pub mod tui;

#[cfg(feature = "cli")]
pub mod cli;
