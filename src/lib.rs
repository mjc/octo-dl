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
//! // Fetch nodes from a URL
//! let nodes = downloader.client().fetch_public_nodes("https://mega.nz/...").await?;
//!
//! // Collect files to download
//! let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);
//! let collected = downloader.collect_files(&nodes, &progress).await;
//!
//! // Download with no progress reporting
//! let stats = downloader.download_all(&collected.to_download, &progress, collected.skipped).await?;
//! println!("Downloaded {} files", stats.files_downloaded);
//! # Ok(())
//! # }
//! ```

#![warn(clippy::pedantic)]
#![warn(clippy::nursery)]
#![cfg_attr(test, allow(clippy::disallowed_macros))]

pub mod config;
pub mod core;
pub mod dlc;
pub mod download;
pub mod error;
#[cfg(any(feature = "tui", test))]
pub mod fake_mega;
pub mod format;
pub mod fs;
pub(crate) mod progress;
pub mod stats;
#[cfg(test)]
mod test_support;
pub mod url;

// Re-export main types for convenience
pub use config::{
    ApiConfig, ApiKey, ApiKeyError, DownloadConfig, DownloadConfigError, ServiceConfig,
    ServiceCredentials,
};
pub use core::{
    FileSnapshot, PackageSnapshot, SavedCredentials, SavedMegaSession, SessionSnapshot,
};
pub use dlc::{DlcKeyCache, expand_dlc_path, parse_dlc_data, parse_dlc_file};
pub use download::{
    CollectedFiles, CompletedFileVerify, DownloadItem, DownloadProgress, Downloader, FileStatus,
    NoProgress, OwnedDownloadItem, ResumeReuse, ResumeReuseSource, ResumeReverify,
    delete_download_artifacts, delete_resume_artifacts, fetch_public_nodes,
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
