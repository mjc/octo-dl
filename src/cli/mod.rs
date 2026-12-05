//! octo-dl CLI - Command-line interface for downloading MEGA files.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};

use crate::{
    DlcKeyCache, DownloadConfig, DownloadItem, DownloadProgress, FileStats, NoProgress,
    ServiceConfig, SessionStats, SessionStatsBuilder,
    config::CredentialKey,
    core::{
        FileId, PackageId, PackageKey, PackageSnapshot, ProgressDelta, SavedCredentials,
        SessionRunStatus, SessionSnapshot, SessionUrlSnapshot, build_restart_snapshot,
    },
    download::build_http_client,
    format_bytes, format_duration,
    url::DownloadSource,
};

const SEPARATOR: &str = "────────────────────────────────────────────────────────────";

// ============================================================================
// CLI Configuration
// ============================================================================

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CliDownloadOverrides {
    chunks_per_file: Option<std::num::NonZeroUsize>,
    concurrent_files: Option<std::num::NonZeroUsize>,
    force_overwrite: bool,
    duplicate_policy: Option<crate::config::DuplicatePolicy>,
    max_download_bytes_per_sec: Option<crate::download::RateLimitOverride>,
    min_free_bytes: Option<u64>,
}

impl CliDownloadOverrides {
    fn to_download_config(self) -> DownloadConfig {
        let mut config = DownloadConfig::default();
        self.apply_to(&mut config);
        config
    }

    const fn apply_to(self, config: &mut DownloadConfig) {
        if let Some(chunks) = self.chunks_per_file {
            config.chunks_per_file = chunks;
        }
        if let Some(concurrent) = self.concurrent_files {
            config.concurrent_files = concurrent;
        }
        if let Some(policy) = self.duplicate_policy {
            config.duplicate_policy = policy;
            config.force_overwrite = match policy {
                crate::config::DuplicatePolicy::Overwrite => true,
                crate::config::DuplicatePolicy::Skip | crate::config::DuplicatePolicy::Rename => {
                    false
                }
            };
        }
        if self.force_overwrite {
            config.force_overwrite = true;
            config.duplicate_policy = crate::config::DuplicatePolicy::Overwrite;
        }
        if let Some(max_rate) = self.max_download_bytes_per_sec {
            config.max_download_bytes_per_sec = max_rate.into_option();
        }
        if let Some(min_free) = self.min_free_bytes {
            config.min_free_bytes = min_free;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Help,
    Resume {
        urls: Vec<String>,
        dlc_files: Vec<String>,
    },
    Download {
        urls: Vec<String>,
        dlc_files: Vec<String>,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CliArchiveOptions {
    extract: bool,
    delete_after_extract: bool,
    passwords: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct CliOptions {
    action: CliAction,
    overrides: CliDownloadOverrides,
    archive: CliArchiveOptions,
}

struct CliDownloadItem<'a> {
    file_id: FileId,
    item: DownloadItem<'a>,
}

struct CliPackageFiles<'a> {
    id: PackageId,
    display_name: String,
    files: Vec<CliDownloadItem<'a>>,
    skipped: usize,
    partial: usize,
}

impl CliPackageFiles<'_> {
    fn total_size(&self) -> u64 {
        self.files.iter().map(|entry| entry.item.node.size()).sum()
    }
}

fn merge_cli_package_files<'a>(
    package_files: &mut Vec<CliPackageFiles<'a>>,
    package: CliPackageFiles<'a>,
) {
    if let Some(existing) = package_files
        .iter_mut()
        .find(|entry| entry.id == package.id)
    {
        let keep_flags = {
            let mut known_paths = existing
                .files
                .iter()
                .map(|entry| entry.item.path.as_str())
                .collect::<HashSet<_>>();
            package
                .files
                .iter()
                .map(|entry| known_paths.insert(entry.item.path.as_str()))
                .collect::<Vec<_>>()
        };
        existing.files.extend(
            package
                .files
                .into_iter()
                .zip(keep_flags)
                .filter_map(|(entry, keep)| keep.then_some(entry)),
        );
        existing.skipped += package.skipped;
        existing.partial += package.partial;
        return;
    }
    package_files.push(package);
}

const fn cli_run_can_complete(had_fetch_failures: bool, had_download_failures: bool) -> bool {
    !had_fetch_failures && !had_download_failures
}

fn deduplicate_source_urls(urls: &mut Vec<String>) {
    let mut seen = indexmap::IndexSet::with_capacity(urls.len());
    for mut url in urls.drain(..) {
        if let Ok(DownloadSource::Mega(normalized)) = DownloadSource::parse(&url) {
            url = normalized.into_string();
        }
        seen.insert(url);
    }
    urls.extend(seen);
}

fn effective_resume_config(
    saved: &DownloadConfig,
    overrides: CliDownloadOverrides,
) -> DownloadConfig {
    let mut effective = saved.clone();
    overrides.apply_to(&mut effective);
    effective
}

fn default_cli_config_path() -> crate::Result<PathBuf> {
    let local = std::env::current_dir()?.join(crate::config::CONFIG_FILE_NAME);
    let state = crate::config::state_config_path();
    Ok(if local.exists() || !state.exists() {
        local
    } else {
        state
    })
}

fn resolve_cli_config_path(path: Option<&Path>) -> crate::Result<Cow<'_, Path>> {
    match path {
        Some(path) => Ok(Cow::Borrowed(path)),
        None => Ok(Cow::Owned(default_cli_config_path()?)),
    }
}

fn load_cli_credential_key(path: Option<&Path>) -> crate::Result<CredentialKey> {
    let path = resolve_cli_config_path(path)?;
    Ok(ServiceConfig::load_or_create_credential_key(&path)?)
}

fn load_cli_resume_key(
    credentials: &SavedCredentials,
    path: Option<&Path>,
) -> crate::Result<CredentialKey> {
    let path = resolve_cli_config_path(path)?;
    Ok(ServiceConfig::load_resume_key(credentials, &path)?)
}

fn resume_mfa(saved: Option<String>, fresh: Option<String>) -> Result<Option<String>, String> {
    match (saved, fresh) {
        (_, Some(fresh)) if !fresh.trim().is_empty() => Ok(Some(fresh)),
        (Some(_), _) => Err("MEGA_MFA must contain a current code to resume this session".into()),
        (None, Some(_) | None) => Ok(None),
    }
}

fn prepare_cli_download_root(config: &mut DownloadConfig) -> crate::Result<()> {
    let Some(root) = config.path.as_deref() else {
        return Ok(());
    };
    let requested = Path::new(root);
    let absolute_root = crate::config::prepare_download_root(Some(requested)).map_err(|error| {
        let display_path = if requested.is_absolute() {
            Cow::Borrowed(requested)
        } else {
            std::env::current_dir().map_or_else(
                |_| Cow::Borrowed(requested),
                |cwd| Cow::Owned(cwd.join(requested)),
            )
        };
        crate::Error::Download(format!(
            "cannot create download root {}: {error}",
            display_path.display()
        ))
    })?;
    config.path = absolute_root
        .map(|path| crate::NonEmptyPath::new(path.to_string_lossy()))
        .transpose()
        .map_err(|error| crate::Error::Download(error.to_string()))?;
    Ok(())
}

// ============================================================================
// Progress Bar Implementation
// ============================================================================

fn make_progress_bar(size: u64, name: &str) -> ProgressBar {
    let bar = ProgressBar::new(size);
    bar.set_style(
        ProgressStyle::with_template(
            "{spinner:.cyan} [{bar:40.cyan/blue}] {bytes}/{total_bytes} @ {bytes_per_sec} - {msg}",
        )
        .expect("progress template is valid")
        .progress_chars("━━╌"),
    );
    bar.set_message(name.to_string());
    bar
}

fn make_total_progress_bar(size: u64) -> ProgressBar {
    let bar = ProgressBar::new(size);
    bar.set_style(
        ProgressStyle::with_template(
            "Total [{bar:40.green/white}] {bytes}/{total_bytes} @ {bytes_per_sec}",
        )
        .expect("template valid")
        .progress_chars("━━╌"),
    );
    bar
}

// ============================================================================
// Download Functions
// ============================================================================

struct CliDownloadProgress {
    progress: MultiProgress,
    total_bar: ProgressBar,
    bars: Mutex<HashMap<String, ProgressBar>>,
    session_peak: AtomicU64,
}

impl CliDownloadProgress {
    fn new(progress: MultiProgress, total_bar: ProgressBar) -> Self {
        Self {
            progress,
            total_bar,
            bars: Mutex::new(HashMap::new()),
            session_peak: AtomicU64::new(0),
        }
    }

    fn peak_speed(&self) -> u64 {
        self.session_peak.load(Ordering::Relaxed)
    }

    fn bars(&self) -> MutexGuard<'_, HashMap<String, ProgressBar>> {
        self.bars
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl DownloadProgress for CliDownloadProgress {
    fn on_file_start(&self, name: &str, size: u64) {
        let bar = self
            .progress
            .insert_before(&self.total_bar, make_progress_bar(size, name));
        bar.enable_steady_tick(Duration::from_millis(250));
        self.bars().insert(name.to_string(), bar);
    }

    fn on_resume_validation_start(&self, name: &str) {
        let _ = self
            .progress
            .println(format!("  checking local partial: {name}"));
    }

    fn on_resume_validation_progress(&self, name: &str, checked_bytes: u64, total_bytes: u64) {
        let pct = crate::download::resume_validation_percent(checked_bytes, total_bytes);
        let _ = self
            .progress
            .println(format!("  checking local partial: {name} ({pct}%)"));
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "The progress display intentionally maps bounded transfer deltas into terminal counters"
    )]
    fn on_progress(&self, name: &str, delta: ProgressDelta) {
        self.total_bar.inc(delta.total_bytes_delta());
        let current_speed = self.total_bar.per_sec() as u64;
        self.session_peak
            .fetch_max(current_speed, Ordering::Relaxed);
        if let Some(bar) = self.bars().get(name) {
            bar.inc(delta.total_bytes_delta());
        }
    }

    fn on_file_complete(&self, name: &str, stats: &FileStats) {
        let bar = self.bars().remove(name);
        if let Some(bar) = bar {
            bar.finish_and_clear();
        }
        let ramp_up = stats.ramp_up_time.map_or_else(
            || "ramp <1s".to_string(),
            |d| format!("ramp {}", format_duration(d)),
        );
        let _ = self.progress.println(format!(
            "  {} - {} in {} ({}/s avg, {}/s peak, {}, {} reused)",
            name,
            format_bytes(stats.size),
            format_duration(stats.elapsed),
            format_bytes(stats.average_speed),
            format_bytes(stats.peak_speed),
            ramp_up,
            format_bytes(stats.reused_bytes),
        ));
    }

    fn on_error(&self, name: &str, _error: &str) {
        let bar = self.bars().remove(name);
        if let Some(bar) = bar {
            bar.abandon();
        }
    }

    fn on_partial_detected(&self, name: &str, existing_size: u64, expected_size: u64) {
        let _ = self.progress.println(format!(
            "  partial: {name} ({}/{})",
            format_bytes(existing_size),
            format_bytes(expected_size),
        ));
    }

    fn on_resume_reused(&self, name: &str, chunks: usize, bytes: u64) {
        let _ = self.progress.println(format!(
            "  resuming: {name} reusing {chunks} verified chunk(s), {}",
            format_bytes(bytes),
        ));
    }
}

fn print_file_list(packages: &[CliPackageFiles<'_>]) {
    let queued_files: usize = packages.iter().map(|package| package.files.len()).sum();
    let skipped: usize = packages.iter().map(|package| package.skipped).sum();
    let partial: usize = packages.iter().map(|package| package.partial).sum();

    if queued_files == 0 && skipped == 0 {
        println!("No files found.");
        return;
    }

    let total_size: u64 = packages.iter().map(CliPackageFiles::total_size).sum();

    println!("\n{SEPARATOR}");
    println!("Packages to download:");
    println!("{SEPARATOR}");

    for package in packages {
        println!("Package: {}", package.display_name);

        for entry in &package.files {
            println!(
                "  {} ({})",
                entry.item.path,
                format_bytes(entry.item.node.size())
            );
        }

        println!(
            "  queued: {} file(s), {}",
            package.files.len(),
            format_bytes(package.total_size())
        );
        if package.skipped > 0 {
            println!("  skipped: {} file(s) already complete", package.skipped);
        }
        if package.partial > 0 {
            println!(
                "  partial: {} file(s) with verified resumable data",
                package.partial
            );
        }
        println!("{SEPARATOR}");
    }

    println!(
        "  {} queued file(s), {} total",
        queued_files,
        format_bytes(total_size)
    );
    if skipped > 0 {
        println!("  {skipped} file(s) skipped (already exist)");
    }
    if partial > 0 {
        println!("  {partial} file(s) with partial downloads (verified chunks will be reused)");
    }
    println!("{SEPARATOR}\n");
}

fn print_summary(stats: &SessionStats) {
    if stats.files_downloaded == 0 && stats.files_skipped == 0 {
        return;
    }

    println!("\n{SEPARATOR}");
    println!("Download Summary");
    println!("{SEPARATOR}");

    if stats.files_downloaded > 0 {
        println!("  Files downloaded:  {}", stats.files_downloaded);
        println!("  Total size:        {}", format_bytes(stats.total_bytes));
        println!("  Network this run:  {}", format_bytes(stats.network_bytes));
        println!("  Reused partials:   {}", format_bytes(stats.reused_bytes));
        println!("  Total time:        {}", format_duration(stats.elapsed));
        println!(
            "  Average speed:     {}/s",
            format_bytes(stats.average_speed())
        );
        println!("  Peak speed:        {}/s", format_bytes(stats.peak_speed));
        if let Some(ramp) = stats.average_ramp_up {
            println!(
                "  Avg ramp-up:       {} to 80% of peak",
                format_duration(ramp)
            );
        }
    }

    if stats.files_skipped > 0 {
        println!("  Files skipped:     {}", stats.files_skipped);
    }

    println!("{SEPARATOR}");
}

fn persist_session(session: &mut SessionSnapshot) -> crate::Result<()> {
    session.save()?;
    *session = SessionSnapshot::load(&session.state_path())?;
    Ok(())
}

async fn collect_cli_batch<'a>(
    downloader: &crate::Downloader,
    progress: &dyn DownloadProgress,
    all_nodes: &'a [(&'a str, mega::Nodes)],
    mut keep_file: impl FnMut(&str, &DownloadItem<'a>) -> bool,
) -> crate::Result<Vec<(&'a str, CliPackageFiles<'a>)>> {
    let pure_sources = all_nodes
        .iter()
        .map(|(url, nodes)| {
            crate::download::collect_pure_source(nodes, |item, _, _| {
                keep_file(url, item).then_some(())
            })
        })
        .collect::<Vec<_>>();
    crate::download::validate_sources_distinct_output_owners(&pure_sources)
        .map_err(|error| crate::Error::Download(error.to_string()))?;
    let merged_sources = crate::download::merge_batch_sources(pure_sources);
    let resolved_sources = crate::download::deduplicate_and_rename_sources(merged_sources);

    let mut packages = Vec::with_capacity(all_nodes.len());
    for ((url, _nodes), source) in all_nodes.iter().zip(resolved_sources) {
        let inspected = downloader
            .inspect_candidates(source.candidates, progress)
            .await;
        packages.push((
            *url,
            CliPackageFiles {
                id: source.package_id,
                display_name: source.package_display_name,
                files: inspected
                    .to_download
                    .into_iter()
                    .map(|c| CliDownloadItem {
                        file_id: FileId::for_remote_file(url, c.item.node.handle()),
                        item: c.item,
                    })
                    .collect(),
                skipped: inspected.skipped + source.filtered_out,
                partial: inspected.partial,
            },
        ));
    }
    Ok(packages)
}

fn register_cli_package_in_session(
    session: &mut SessionSnapshot,
    source_url: &str,
    package: &CliPackageFiles<'_>,
) -> Result<(), String> {
    let package_index = if let Some(index) = session
        .packages
        .iter()
        .position(|entry| entry.id == package.id)
    {
        index
    } else {
        session.packages.push(PackageSnapshot {
            id: package.id,
            key: PackageKey::new(package.display_name.clone()),
            display_name: package.display_name.clone(),
            files: Vec::new(),
            error: None,
            priority: crate::core::PackagePriority::Normal,
        });
        session.packages.len() - 1
    };

    let package_entry = &mut session.packages[package_index];
    let new_files = {
        let existing_ids = package_entry
            .files
            .iter()
            .map(|file| file.id.as_str())
            .collect::<HashSet<_>>();
        let mut legacy_paths = package_entry
            .files
            .iter()
            .filter(|file| file.id.as_str() == file.path)
            .map(|file| file.path.as_str())
            .collect::<HashSet<_>>();
        let mut seen_handles = HashSet::new();
        let mut additions = Vec::new();
        for entry in &package.files {
            let handle = entry.item.node.handle();
            if !legacy_paths.contains(entry.item.path.as_str())
                && seen_handles.insert(handle)
                && !existing_ids.contains(entry.file_id.as_str())
            {
                legacy_paths.insert(entry.item.path.as_str());
                additions.push(crate::core::queued_file_snapshot(
                    entry.file_id.clone(),
                    package.id,
                    source_url.to_string(),
                    entry.item.path.clone(),
                    entry.item.node.size(),
                ));
            }
        }
        additions
    };
    package_entry.files.extend(new_files);
    session.prune_empty_packages();
    crate::core::validate_snapshot(session).map_err(|error| error.to_string())
}

fn resumable_urls<I>(session: &SessionSnapshot, selected_urls: I) -> Vec<(usize, String)>
where
    I: IntoIterator<Item = String>,
{
    selected_urls
        .into_iter()
        .filter_map(|url| {
            session
                .urls
                .iter()
                .position(|entry| entry.url == url)
                .map(|idx| (idx, url))
        })
        .collect()
}

fn should_collect_resumable_item(
    url: &str,
    handle: &str,
    path: &str,
    resumable_file_ids: &HashSet<crate::core::FileId>,
    ignored_paths: &HashSet<&str>,
) -> bool {
    let remote_id = crate::core::FileId::for_remote_file(url, handle);
    resumable_file_ids.contains(&remote_id)
        || resumable_file_ids.contains(path)
        || !ignored_paths.contains(path)
}

async fn collect_and_register_cli_packages<'a>(
    downloader: &crate::Downloader,
    no_progress: &dyn DownloadProgress,
    all_nodes: &'a [(&'a str, mega::Nodes)],
    session: &mut SessionSnapshot,
    keep_file: impl FnMut(&str, &DownloadItem<'a>) -> bool,
) -> crate::Result<Vec<CliPackageFiles<'a>>> {
    let mut package_files = Vec::new();
    for (url, package) in collect_cli_batch(downloader, no_progress, all_nodes, keep_file).await? {
        println!(
            "  {url} ... {} file(s)",
            package.files.len() + package.skipped
        );
        register_cli_package_in_session(session, url, &package).map_err(crate::Error::Download)?;
        merge_cli_package_files(&mut package_files, package);
    }
    Ok(package_files)
}

async fn run_cli_downloads(
    downloader: &crate::Downloader,
    all_files: &[CliDownloadItem<'_>],
    total_skipped: usize,
    session: &mut SessionSnapshot,
) -> crate::Result<bool> {
    let progress = MultiProgress::new();
    let total_size = all_files.iter().map(|entry| entry.item.node.size()).sum();
    let total_bar = progress.add(make_total_progress_bar(total_size));
    total_bar.enable_steady_tick(Duration::from_millis(250));
    let cli_progress = Arc::new(CliDownloadProgress::new(
        progress.clone(),
        total_bar.clone(),
    ));

    let mut builder = SessionStatsBuilder::new();
    builder.set_skipped(total_skipped);
    let had_download_failures =
        download_all(downloader, all_files, &cli_progress, &mut builder, session).await?;

    total_bar.finish_and_clear();
    progress.clear().ok();
    let stats = builder.build();
    print_summary(&stats);
    Ok(had_download_failures)
}

fn finalize_cli_session(
    session: &mut SessionSnapshot,
    had_fetch_failures: bool,
    had_download_failures: bool,
) -> crate::Result<()> {
    if !cli_run_can_complete(had_fetch_failures, had_download_failures) {
        session.status = SessionRunStatus::InProgress;
        persist_session(session)?;
        let message = if had_fetch_failures {
            "Failed to fetch one or more URLs"
        } else {
            "One or more downloads failed"
        };
        return Err(crate::Error::Download(message.to_string()));
    }

    session.status = SessionRunStatus::Completed;
    persist_session(session)
}

async fn download_all(
    downloader: &crate::Downloader,
    files: &[CliDownloadItem<'_>],
    progress: &Arc<CliDownloadProgress>,
    builder: &mut SessionStatsBuilder,
    session_state: &mut SessionSnapshot,
) -> crate::Result<bool> {
    if files.is_empty() {
        return Ok(false);
    }

    let progress_trait: Arc<dyn DownloadProgress> = progress.clone();
    let progress_ref = &progress_trait;

    let mut downloads = stream::iter(files)
        .map(|entry| async move {
            let result = Box::pin(downloader.download_file(
                entry.item.node,
                &entry.item.path,
                progress_ref,
                None,
            ))
            .await;
            (&entry.file_id, entry.item.path.as_str(), result)
        })
        .buffer_unordered(downloader.config().concurrent_files.get());

    let mut had_failures = false;
    while let Some((file_id, path, result)) = downloads.next().await {
        let error_message = match result {
            Ok(file_stats) => {
                builder.add_download(&file_stats);
                None
            }
            Err(e) => {
                had_failures = true;
                let _ = progress.progress.println(format!("Download error: {e:?}"));
                Some(e.to_string())
            }
        };
        if let Some(error) = error_message.as_deref() {
            session_state.mark_file_error_by_id_or_path(file_id.as_str(), path, error);
        } else {
            session_state.mark_file_complete_by_id_or_path(file_id.as_str(), path);
        }
        if let Err(error) = session_state.save() {
            log::warn!("Failed to persist CLI session progress: {error}");
        }
    }

    // Use aggregate peak, not per-file peak
    builder.set_peak_speed(progress.peak_speed());

    Ok(had_failures)
}

// ============================================================================
// CLI Parsing
// ============================================================================

fn parse_args<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = String>,
{
    let mut urls = Vec::new();
    let mut dlc_files = Vec::new();
    let mut overrides = CliDownloadOverrides::default();
    let mut archive = CliArchiveOptions::default();
    let mut resume = false;
    let mut help = false;

    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-j" | "--chunks" => {
                overrides.chunks_per_file = Some(parse_positive_number(&mut args, &arg)?);
            }
            "-p" | "--parallel" => {
                overrides.concurrent_files = Some(parse_positive_number(&mut args, &arg)?);
            }
            "-f" | "--force" => {
                overrides.force_overwrite = true;
            }
            "--duplicate-policy" => {
                let raw = args.next().ok_or_else(|| {
                    "--duplicate-policy requires skip, rename, or overwrite".to_string()
                })?;
                overrides.duplicate_policy = Some(parse_duplicate_policy(&raw)?);
            }
            "--max-rate" => {
                let raw = args.next().ok_or_else(|| {
                    "--max-rate requires a byte rate (e.g. 10M, 500K, 0)".to_string()
                })?;
                overrides.max_download_bytes_per_sec =
                    Some(crate::download::RateLimitOverride::from_option(
                        crate::download::parse_rate_limit(&raw)?,
                    ));
            }
            "--min-free-bytes" => {
                let raw = args.next().ok_or_else(|| {
                    "--min-free-bytes requires a byte size (e.g. 2G, 500M, 0)".to_string()
                })?;
                overrides.min_free_bytes = Some(
                    crate::download::parse_rate_limit(&raw)?.map_or(0, std::num::NonZeroU64::get),
                );
            }
            "--extract" => {
                archive.extract = true;
            }
            "--delete-archives" => {
                archive.delete_after_extract = true;
            }
            "--archive-password" => {
                let pw = args
                    .next()
                    .ok_or_else(|| "--archive-password requires a password value".to_string())?;
                if !pw.is_empty() {
                    archive.passwords.push(pw);
                }
            }
            "--archive-password-file" => {
                let path = args.next().ok_or_else(|| {
                    "--archive-password-file requires a readable file path".to_string()
                })?;
                archive.passwords.extend(read_archive_password_file(&path)?);
            }
            "-r" | "--resume" => {
                resume = true;
            }
            "-h" | "--help" => {
                help = true;
                break;
            }
            _ if !arg.starts_with('-') => match DownloadSource::parse(&arg) {
                Ok(DownloadSource::Mega(url)) => urls.push(url.into_string()),
                Ok(DownloadSource::Dlc(path)) => dlc_files.push(path.into_string()),
                Err(error) => {
                    return Err(format!("invalid download source {arg:?}: {error}"));
                }
            },
            _ => {
                return Err(format!("unknown option: {arg}"));
            }
        }
    }

    if !help && archive.delete_after_extract && !archive.extract {
        return Err("--delete-archives requires --extract".to_string());
    }

    deduplicate_source_urls(&mut urls);

    let action = if help {
        CliAction::Help
    } else if resume {
        CliAction::Resume { urls, dlc_files }
    } else {
        CliAction::Download { urls, dlc_files }
    };

    Ok(CliOptions {
        action,
        overrides,
        archive,
    })
}

fn read_archive_password_file(path: &str) -> Result<Vec<String>, String> {
    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read --archive-password-file {path:?}: {error}"))?;
    Ok(content
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn parse_duplicate_policy(value: &str) -> Result<crate::config::DuplicatePolicy, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "skip" => Ok(crate::config::DuplicatePolicy::Skip),
        "rename" => Ok(crate::config::DuplicatePolicy::Rename),
        "overwrite" => Ok(crate::config::DuplicatePolicy::Overwrite),
        _ => Err(format!(
            "--duplicate-policy requires skip, rename, or overwrite, got {value:?}"
        )),
    }
}

fn parse_positive_number<I>(args: &mut I, flag: &str) -> Result<std::num::NonZeroUsize, String>
where
    I: Iterator<Item = String>,
{
    let value = args
        .next()
        .ok_or_else(|| format!("{flag} requires a positive integer"))?;
    value
        .parse()
        .map_err(|_| format!("{flag} requires a positive integer, got {value:?}"))
}

fn print_usage() {
    let defaults = DownloadConfig::default();
    eprintln!("Usage: octo [OPTIONS] <url|dlc>...");
    eprintln!();
    eprintln!("Arguments:");
    eprintln!("  <url|dlc>           MEGA URL or JDownloader2 .dlc file (MEGA links only)");
    eprintln!();
    eprintln!("Options:");
    eprintln!(
        "  -j, --chunks <N>    Chunks per file for parallel download (default: {})",
        defaults.chunks_per_file
    );
    eprintln!(
        "  -p, --parallel <N>  Concurrent file downloads (default: {})",
        defaults.concurrent_files
    );
    eprintln!("  -f, --force         Overwrite existing files");
    eprintln!("  --duplicate-policy <skip|rename|overwrite>");
    eprintln!("                      Collision policy for existing files (default: skip)");
    eprintln!("  --max-rate <RATE>   Download speed cap (e.g. 10M, 500K, unlimited)");
    eprintln!("  --min-free-bytes <SIZE>");
    eprintln!("                      Minimum free disk space required (e.g. 2G, 0 to disable)");
    eprintln!("  --extract           Auto-extract downloaded archives (.7z, .rar, .zip, .tar.*)");
    eprintln!(
        "  --delete-archives   Delete source archive volumes after successful extraction (requires --extract)"
    );
    eprintln!("  --archive-password <PW>");
    eprintln!("                      Candidate password for encrypted archives (repeatable)");
    eprintln!("  --archive-password-file <PATH>");
    eprintln!(
        "                      Read candidate archive passwords (one per line) without argv exposure"
    );
    eprintln!("  -r, --resume        Resume a previous incomplete session");
    eprintln!("  --tui               Launch interactive TUI mode");
    eprintln!("  --ui tui            Equivalent explicit form");
    eprintln!("  -h, --help          Show this help");
    eprintln!();
    eprintln!("Environment:");
    eprintln!("  MEGA_EMAIL          MEGA account email");
    eprintln!("  MEGA_PASSWORD       MEGA account password");
    eprintln!("  MEGA_MFA            MEGA MFA code (optional)");
    eprintln!("  OCTO_ARCHIVE_PASSWORD");
    eprintln!("                      Candidate archive password (avoids argv exposure)");
}

fn get_credentials() -> crate::Result<(String, String, Option<String>)> {
    let email = std::env::var("MEGA_EMAIL")
        .map_err(|_| crate::Error::Download("MEGA_EMAIL not set".to_string()))?;
    let password = std::env::var("MEGA_PASSWORD")
        .map_err(|_| crate::Error::Download("MEGA_PASSWORD not set".to_string()))?;
    let mfa = std::env::var("MEGA_MFA").ok();
    Ok((email, password, mfa))
}

// ============================================================================
// Entry point
// ============================================================================

/// Run the CLI application.
///
/// # Errors
/// Returns an error if download operations fail or configuration loading fails.
pub async fn run(args: Vec<String>, config_path: Option<PathBuf>) -> crate::Result<()> {
    let options = parse_args(args).map_err(crate::Error::Download)?;
    let (mut urls, dlc_files) = match options.action {
        CliAction::Help => {
            print_usage();
            return Ok(());
        }
        CliAction::Resume { urls, dlc_files } => {
            if let Some(session) = SessionSnapshot::latest() {
                println!(
                    "Resuming session {} ({} files, {} completed)",
                    session.id,
                    session.file_count(),
                    session.completed_count()
                );
                let credential_key =
                    load_cli_resume_key(&session.credentials, config_path.as_deref())?;
                return resume_session(
                    session,
                    options.overrides,
                    &options.archive,
                    &credential_key,
                )
                .await;
            }
            if urls.is_empty() && dlc_files.is_empty() {
                println!("No resumable session found.");
                return Ok(());
            }
            println!("No resumable session found, starting fresh.");
            (urls, dlc_files)
        }
        CliAction::Download { urls, dlc_files } => {
            if urls.is_empty() && dlc_files.is_empty() {
                if let Some(session) = SessionSnapshot::latest() {
                    println!(
                        "Found incomplete session: {} ({} remaining files)",
                        session.id,
                        session.remaining_count()
                    );
                    println!("Use --resume to continue, or provide URLs to start a new session.");
                    return Ok(());
                }
                print_usage();
                return Err(crate::Error::Download(
                    "no download URLs or DLC files provided".to_string(),
                ));
            }
            (urls, dlc_files)
        }
    };

    let credential_key = load_cli_credential_key(config_path.as_deref())?;

    let (email, password, mfa) = get_credentials()?;

    let http = build_http_client()?;

    // Process DLC files before logging in
    if !dlc_files.is_empty() {
        println!("Processing DLC files...\n");
        let dlc_cache = DlcKeyCache::new();
        for dlc_path in &dlc_files {
            print!("  {dlc_path} ... ");
            let expanded_urls = crate::parse_dlc_file(dlc_path, &http, &dlc_cache)
                .await
                .inspect_err(|_| println!())?;
            println!("{} MEGA link(s)", expanded_urls.len());
            urls.extend(expanded_urls);
        }
        deduplicate_source_urls(&mut urls);
        println!();
    }

    let mut fresh_download_config = options.overrides.to_download_config();
    prepare_cli_download_root(&mut fresh_download_config)?;

    let mut session_state = SessionSnapshot::new(
        fresh_download_config.clone(),
        SavedCredentials::encrypt_with_key(&email, &password, None, &credential_key),
    );
    session_state.urls = urls
        .iter()
        .map(|url| SessionUrlSnapshot {
            url: url.clone(),
            error: None,
        })
        .collect();

    execute_cli_session(
        &http,
        &email,
        &password,
        mfa.as_deref(),
        fresh_download_config,
        &options.archive,
        &mut session_state,
        urls.iter()
            .enumerate()
            .map(|(index, url)| (index, url.as_str())),
        false,
        |_, _| true,
    )
    .await
}

/// Resume a previous incomplete session.
async fn resume_session(
    mut session: SessionSnapshot,
    overrides: CliDownloadOverrides,
    archive: &CliArchiveOptions,
    credential_key: &CredentialKey,
) -> crate::Result<()> {
    let mut resume_config = effective_resume_config(&session.config, overrides);
    prepare_cli_download_root(&mut resume_config)?;
    session.config.clone_from(&resume_config);
    let restart = build_restart_snapshot(&session)?;
    let (email, password, saved_mfa) = session
        .credentials
        .decrypt_with_key(credential_key)
        .ok_or_else(|| {
            crate::Error::Download("Failed to decrypt session credentials".to_string())
        })?;
    let fresh_mfa = std::env::var("MEGA_MFA")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let mfa = resume_mfa(saved_mfa, fresh_mfa).map_err(crate::Error::Download)?;

    session.credentials =
        SavedCredentials::encrypt_with_key(&email, &password, None, credential_key);

    let remaining_urls = resumable_urls(&session, restart.resumable_urls());
    let resumable_file_ids: HashSet<_> = restart.resume_file_ids.into_iter().collect();
    let ignored_paths: HashSet<&str> = restart
        .state
        .files()
        .values()
        .filter(|file| !resumable_file_ids.contains(&file.id))
        .map(|file| file.path.as_str())
        .collect();

    let http = build_http_client()?;
    execute_cli_session(
        &http,
        &email,
        &password,
        mfa.as_deref(),
        resume_config,
        archive,
        &mut session,
        remaining_urls
            .iter()
            .map(|(index, url)| (*index, url.as_str())),
        true,
        |url, item| {
            should_collect_resumable_item(
                url,
                item.node.handle(),
                &item.path,
                &resumable_file_ids,
                &ignored_paths,
            )
        },
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI session execution coordinates login, fetch, collection, downloads, and persistence"
)]
async fn execute_cli_session<'a, I>(
    http: &reqwest::Client,
    email: &str,
    password: &str,
    mfa: Option<&str>,
    download_config: DownloadConfig,
    archive_options: &CliArchiveOptions,
    session_state: &mut SessionSnapshot,
    sources: I,
    is_resume: bool,
    keep_file: impl FnMut(&str, &DownloadItem<'_>) -> bool,
) -> crate::Result<()>
where
    I: IntoIterator<Item = (usize, &'a str)>,
    I::IntoIter: ExactSizeIterator,
{
    let mut client = mega::Client::builder().build(http.clone())?;

    println!("Logging in...");
    client.login(email, password, mfa).await?;
    println!("Logged in successfully.");

    let downloader = crate::Downloader::new(client, download_config);
    let sources = sources.into_iter();

    println!("Fetching file lists from {} URL(s)...\n", sources.len());
    let fetched_sources = fetch_source_nodes(http, sources).await;
    let mut all_nodes: Vec<(&str, mega::Nodes)> = Vec::new();
    let mut had_fetch_failures = false;
    for (idx, url, result) in fetched_sources {
        let error = match result {
            Ok(nodes) => {
                all_nodes.push((url, nodes));
                None
            }
            Err(error) => {
                println!("  {url} ... ERROR: {error}");
                had_fetch_failures = true;
                Some(error)
            }
        };
        if let Some(entry) = session_state.urls.get_mut(idx) {
            entry.error = error;
        }
    }

    let package_files = collect_and_register_cli_packages(
        &downloader,
        &NoProgress,
        &all_nodes,
        session_state,
        keep_file,
    )
    .await?;

    persist_session(session_state)?;
    print_file_list(&package_files);

    let total_skipped: usize = package_files.iter().map(|package| package.skipped).sum();
    let all_files: Vec<CliDownloadItem> = package_files
        .into_iter()
        .flat_map(|package| package.files)
        .collect();

    if all_files.is_empty() {
        if !had_fetch_failures && (is_resume || total_skipped > 0) {
            println!("All files already downloaded.");
        }
        return finalize_cli_session(session_state, had_fetch_failures, false);
    }

    session_state.status = SessionRunStatus::InProgress;
    persist_session(session_state)?;

    let had_download_failures =
        run_cli_downloads(&downloader, &all_files, total_skipped, session_state).await?;

    if !had_download_failures && archive_options.extract {
        run_cli_archive_extraction(downloader.config(), &all_files, archive_options).await;
    }

    finalize_cli_session(session_state, had_fetch_failures, had_download_failures)
}

#[cfg(feature = "archives")]
async fn run_cli_archive_extraction(
    download_config: &DownloadConfig,
    all_files: &[CliDownloadItem<'_>],
    options: &CliArchiveOptions,
) {
    let root = download_config
        .path
        .as_deref()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let paths: Vec<PathBuf> = all_files
        .iter()
        .map(|entry| {
            let p = Path::new(&entry.item.path);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                root.join(p)
            }
        })
        .collect();
    let cfg = crate::config::ArchiveConfig {
        auto_extract: true,
        delete_after_extract: options.delete_after_extract,
        ..crate::config::ArchiveConfig::default()
    };
    let mut passwords = options.passwords.clone();
    if let Ok(env_pw) = std::env::var("OCTO_ARCHIVE_PASSWORD")
        && !env_pw.is_empty()
        && !passwords.contains(&env_pw)
    {
        passwords.push(env_pw);
    }
    match tokio::task::spawn_blocking(move || {
        crate::archive::extract_package_archives(&paths, &root, &cfg, &passwords)
    })
    .await
    {
        Ok(outcomes) => {
            for (path, outcome) in outcomes {
                match outcome {
                    Ok(summary) => println!(
                        "Extracted {} ({}) -> {} ({} file(s))",
                        path.display(),
                        summary.format.as_str(),
                        summary.destination.display(),
                        summary.files_extracted
                    ),
                    Err(err) => eprintln!("Failed to extract {}: {err}", path.display()),
                }
            }
        }
        Err(join_err) => eprintln!("Archive extraction task failed: {join_err}"),
    }
}

#[cfg(not(feature = "archives"))]
async fn run_cli_archive_extraction(
    _download_config: &DownloadConfig,
    _all_files: &[CliDownloadItem<'_>],
    _options: &CliArchiveOptions,
) {
    eprintln!("Archive extraction is disabled (build without `archives` feature).");
}

async fn fetch_source_nodes<'a, I>(
    http: &reqwest::Client,
    sources: I,
) -> Vec<(usize, &'a str, Result<mega::Nodes, String>)>
where
    I: ExactSizeIterator<Item = (usize, &'a str)>,
{
    let mut fetched = Vec::with_capacity(sources.len());
    for (index, url) in sources {
        let result = crate::fetch_public_nodes(http, url)
            .await
            .map_err(|error| error.to_string());
        fetched.push((index, url, result));
    }
    fetched
}

#[cfg(test)]
mod tests;
