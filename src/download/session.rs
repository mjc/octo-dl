use std::sync::Arc;

use futures_util::{StreamExt, stream};

use crate::error::Result;
use crate::fs::FileSystem;
use crate::stats::{SessionStats, SessionStatsBuilder};

use super::callbacks::DownloadProgress;
use super::collect::{DownloadItem, OwnedDownloadItem};
use super::downloader::Downloader;

trait SessionDownloadItem {
    fn node(&self) -> &mega::Node;
    fn path(&self) -> &str;
}

impl SessionDownloadItem for DownloadItem<'_> {
    fn node(&self) -> &mega::Node {
        self.node
    }

    fn path(&self) -> &str {
        &self.path
    }
}

impl SessionDownloadItem for OwnedDownloadItem {
    fn node(&self) -> &mega::Node {
        &self.node
    }

    fn path(&self) -> &str {
        &self.path
    }
}

async fn download_all_items<T, F>(
    downloader: &Downloader<F>,
    files: &[T],
    progress: &Arc<dyn DownloadProgress>,
    skipped_count: usize,
) -> Result<SessionStats>
where
    T: SessionDownloadItem + Sync,
    F: FileSystem,
{
    let mut builder = SessionStatsBuilder::new();
    builder.set_skipped(skipped_count);

    downloader.validate_config()?;

    if files.is_empty() {
        return Ok(builder.build());
    }

    let mut peak_speed = 0;
    let mut downloads = stream::iter(files.iter())
        .map(|item| {
            Box::pin(async move {
                downloader
                    .download_file(item.node(), item.path(), progress, None)
                    .await
            })
        })
        .buffer_unordered(downloader.config.concurrent_files.get());

    while let Some(result) = downloads.next().await {
        match result {
            Ok(file_stats) => {
                peak_speed = peak_speed.max(file_stats.peak_speed);
                builder.add_download(&file_stats);
            }
            Err(e) => {
                log::error!(
                    "Download failed: {}",
                    crate::url::redact_mega_url_keys(&e.to_string())
                );
            }
        }
    }
    builder.set_peak_speed(peak_speed);

    Ok(builder.build())
}

impl<F: FileSystem> Downloader<F> {
    /// Downloads all collected files with concurrent downloads.
    ///
    /// Returns session statistics on completion.
    ///
    /// # Errors
    ///
    /// Individual file download errors are logged but do not cause the
    /// entire operation to fail. The returned stats will reflect which
    /// files succeeded.
    pub async fn download_all(
        &self,
        files: &[DownloadItem<'_>],
        progress: &Arc<dyn DownloadProgress>,
        skipped_count: usize,
    ) -> Result<SessionStats> {
        download_all_items(self, files, progress, skipped_count).await
    }

    /// Downloads all owned items with concurrent downloads.
    ///
    /// This is the same as [`download_all`](Self::download_all) but takes
    /// [`OwnedDownloadItem`] values, making it safe to call from inside
    /// `tokio::spawn` (which requires `'static` futures).
    ///
    /// # Errors
    ///
    /// Individual file download errors are logged but do not cause the
    /// entire operation to fail. The returned stats will reflect which
    /// files succeeded.
    pub async fn download_all_owned(
        &self,
        files: &[OwnedDownloadItem],
        progress: &Arc<dyn DownloadProgress>,
        skipped_count: usize,
    ) -> Result<SessionStats> {
        download_all_items(self, files, progress, skipped_count).await
    }
}

#[cfg(test)]
mod tests;
