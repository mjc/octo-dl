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

#[cfg(feature = "archives")]
pub mod archive;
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
pub mod webhooks;

// Public library API used by the binary, integration tests, benchmarks, and doctests.
pub use config::DownloadConfig;
pub use core::SessionSnapshot;
pub use download::{DownloadProgress, Downloader, NoProgress};
pub use error::{Error, Result};
pub use stats::FileStats;

// Crate-internal re-exports for convenience across submodules.
#[cfg(test)]
pub(crate) use config::ApiConfig;
#[cfg(any(feature = "tui", test))]
pub(crate) use config::ServiceCredentials;
#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) use config::{NonEmptyPath, ServiceConfig};
#[cfg(any(feature = "tui", test))]
pub(crate) use dlc::parse_dlc_data;
#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) use dlc::{DlcKeyCache, parse_dlc_file};
#[cfg(any(feature = "cli", test))]
pub(crate) use download::DownloadItem;
#[cfg(any(feature = "cli", feature = "tui", test))]
pub(crate) use download::fetch_public_nodes;
#[cfg(any(feature = "tui", test))]
pub(crate) use download::{OwnedDownloadItem, ResumeReverify};
pub(crate) use format::format_bytes;
#[cfg(any(feature = "cli", test))]
pub(crate) use format::format_duration;
#[cfg(any(feature = "cli", test))]
pub(crate) use stats::{SessionStats, SessionStatsBuilder};
#[cfg(any(feature = "tui", test))]
pub(crate) use url::{extract_urls, is_dlc_path};

#[cfg(feature = "tui")]
pub mod tui;

#[cfg(feature = "cli")]
pub mod cli;
