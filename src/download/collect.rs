use std::borrow::Cow;
#[cfg(any(feature = "cli", feature = "tui", test))]
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(any(feature = "cli", feature = "tui", test))]
use std::collections::hash_map::Entry;
use std::path::Path;
use std::sync::Arc;

use crate::core::{PackageId, PackageKey};
use crate::fs::FileSystem;

use super::callbacks::DownloadProgress;
use super::downloader::Downloader;
use super::inspect::InspectedLocalFile;
/// A file to be downloaded with its destination path.
pub struct DownloadItem<'a> {
    /// Local file path where the file will be saved.
    pub path: String,
    /// Reference to the MEGA node to download.
    pub node: &'a mega::Node,
}

impl DownloadItem<'_> {
    /// Converts this borrowed download item into an owned item by cloning its node.
    #[must_use]
    pub fn into_owned(self) -> OwnedDownloadItem {
        OwnedDownloadItem {
            path: self.path,
            node: self.node.clone(),
        }
    }
}

/// Result of collecting files from nodes.
pub struct CollectedFiles<'a> {
    /// Files that need to be downloaded.
    pub to_download: Vec<DownloadItem<'a>>,
    /// Files already complete on disk.
    pub completed: Vec<DownloadItem<'a>>,
    /// Number of files skipped (already exist with correct size).
    pub skipped: usize,
    /// Number of files with partial `.part` downloads detected.
    pub partial: usize,
}

impl CollectedFiles<'_> {
    /// Returns the total size of files to download in bytes.
    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.to_download.iter().map(|i| i.node.size()).sum()
    }

    /// Returns true if there are no files to download.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.to_download.is_empty()
    }

    /// Converts borrowed download items into owned items by cloning the nodes.
    ///
    /// This is useful when the items need to be sent to a `tokio::spawn`'d task,
    /// which requires `'static` data.
    #[must_use]
    pub fn into_owned(self) -> Vec<OwnedDownloadItem> {
        self.to_download
            .into_iter()
            .map(DownloadItem::into_owned)
            .collect()
    }

    /// Converts both download and already-complete items into owned items.
    #[must_use]
    pub fn into_owned_parts(self) -> (Vec<OwnedDownloadItem>, Vec<OwnedDownloadItem>) {
        let to_download = self
            .to_download
            .into_iter()
            .map(DownloadItem::into_owned)
            .collect();
        let completed = self
            .completed
            .into_iter()
            .map(DownloadItem::into_owned)
            .collect();
        (to_download, completed)
    }
}

/// A file to be downloaded with an owned node (no lifetime parameter).
///
/// Use this instead of [`DownloadItem`] when the items need to cross
/// `tokio::spawn` boundaries (which require `'static` data).
#[derive(Clone)]
pub struct OwnedDownloadItem {
    /// Local file path where the file will be saved.
    pub path: String,
    /// Owned copy of the MEGA node to download.
    pub node: mega::Node,
}

pub fn collect_download_items(nodes: &mega::Nodes) -> Vec<DownloadItem<'_>> {
    let roots = nodes.roots().collect::<Vec<_>>();
    let single_root_file = roots.len() == 1 && roots[0].kind().is_file();
    let mut visited_folders = HashSet::new();
    roots
        .into_iter()
        .flat_map(|root| {
            if root.kind().is_folder() {
                collect_files_recursive_with_visited(nodes, root, &mut visited_folders)
            } else {
                let path = root_file_output_path(single_root_file, root.name());
                vec![DownloadItem { path, node: root }]
            }
        })
        .collect()
}

fn root_file_output_path(single_root_file: bool, name: &str) -> String {
    let component = safe_path_component(name);
    if single_root_file {
        single_file_package_path(&component)
    } else {
        component.into_owned()
    }
}

/// Policy for resolving colliding output paths across collected packages.
#[cfg(any(feature = "cli", feature = "tui", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollisionPolicy {
    /// Reject distinct MEGA file handles claiming the same output path.
    #[cfg_attr(
        all(feature = "tui", not(feature = "cli"), not(test)),
        expect(
            dead_code,
            reason = "TUI builds only construct DeduplicateAndRename while CLI builds use FailOnDistinctHandles"
        )
    )]
    FailOnDistinctHandles,
    /// Drop matching remote duplicates and rename smaller colliding files.
    #[cfg_attr(
        all(feature = "cli", not(feature = "tui"), not(test)),
        expect(
            dead_code,
            reason = "CLI builds only construct FailOnDistinctHandles while TUI builds use both policies"
        )
    )]
    DeduplicateAndRename,
}

/// Pure collected download candidate paired with caller metadata before collision resolution.
pub struct PureCollectedCandidate<'a, M = ()> {
    pub item: DownloadItem<'a>,
    pub meta: M,
}

/// Result of pure package collection before collision resolution or filesystem inspection.
#[cfg(any(feature = "cli", feature = "tui", test))]
pub struct PureCollectedSource<'a, M = ()> {
    pub package_id: PackageId,
    pub package_display_name: String,
    pub unfiltered_owners: Vec<(String, String)>,
    pub candidates: Vec<PureCollectedCandidate<'a, M>>,
    pub filtered_out: usize,
}

/// Inspected download candidate paired with caller metadata after collision resolution.
pub struct InspectedCandidate<'a, M = ()> {
    pub item: DownloadItem<'a>,
    #[cfg_attr(
        not(any(feature = "tui", test)),
        expect(
            dead_code,
            reason = "Library/CLI collect uses unit metadata while TUI consumes per-file candidate metadata"
        )
    )]
    pub meta: M,
}

/// Result of inspecting post-collision package files on disk.
#[cfg(any(feature = "cli", feature = "tui", test))]
pub struct InspectedSource<'a, M = ()> {
    #[cfg_attr(
        all(feature = "tui", not(feature = "cli"), not(test)),
        expect(
            dead_code,
            reason = "CLI consumes post-inspection package identity while TUI uses PureCollectedSource before inspection"
        )
    )]
    pub package_id: PackageId,
    #[cfg_attr(
        all(feature = "tui", not(feature = "cli"), not(test)),
        expect(
            dead_code,
            reason = "CLI consumes post-inspection package display names while TUI consumes PureCollectedSource"
        )
    )]
    pub package_display_name: String,
    pub to_download: Vec<InspectedCandidate<'a, M>>,
    #[cfg_attr(
        all(feature = "cli", not(feature = "tui"), not(test)),
        expect(
            dead_code,
            reason = "CLI ignores already-complete files while TUI displays and verifies them"
        )
    )]
    pub completed: Vec<InspectedCandidate<'a, M>>,
    #[cfg_attr(
        all(feature = "tui", not(feature = "cli"), not(test)),
        expect(
            dead_code,
            reason = "CLI records unfiltered owner pairs after inspection while TUI records them before collision resolution"
        )
    )]
    pub unfiltered_owners: Vec<(String, String)>,
    #[cfg_attr(
        all(feature = "tui", not(feature = "cli"), not(test)),
        expect(
            dead_code,
            reason = "CLI logs filtered_out after inspection while TUI counts it on PureCollectedSource"
        )
    )]
    pub filtered_out: usize,
    pub skipped: usize,
    pub partial: usize,
}

/// Collects package items and computes package identity from unfiltered items without disk I/O.
#[cfg(any(feature = "cli", feature = "tui", test))]
pub fn collect_pure_source<'a, M>(
    nodes: &'a mega::Nodes,
    mut keep_file: impl FnMut(&DownloadItem<'a>) -> Option<M>,
) -> PureCollectedSource<'a, M> {
    let all_items = collect_download_items(nodes);
    let (package_id, package_display_name) = infer_package_identity_from_items(nodes, &all_items);
    let unfiltered_owners = all_items
        .iter()
        .map(|item| (item.path.clone(), item.node.handle().to_string()))
        .collect();
    let total_items = all_items.len();
    let candidates = all_items
        .into_iter()
        .filter_map(|item| keep_file(&item).map(|meta| PureCollectedCandidate { item, meta }))
        .collect::<Vec<_>>();
    let filtered_out = total_items.saturating_sub(candidates.len());

    PureCollectedSource {
        package_id,
        package_display_name,
        unfiltered_owners,
        candidates,
        filtered_out,
    }
}

/// Ensures no two distinct remote handles claim the same output path.
#[cfg(any(feature = "cli", feature = "tui", test))]
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error(
    "different MEGA files ({existing_handle} and {conflicting_handle}) resolve to the same output path {path:?}"
)]
pub struct OutputPathCollision {
    path: String,
    existing_handle: String,
    conflicting_handle: String,
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn case_insensitive_path_key(path: &str) -> String {
    path.to_lowercase()
}

#[cfg(any(feature = "cli", feature = "tui", test))]
pub fn validate_distinct_output_owners<I, P, H>(owners: I) -> Result<(), OutputPathCollision>
where
    I: IntoIterator<Item = (P, H)>,
    P: AsRef<str>,
    H: AsRef<str>,
{
    let mut paths = HashMap::<String, String>::new();
    for (path, handle) in owners {
        let path = path.as_ref();
        let path_key = case_insensitive_path_key(path);
        let handle = handle.as_ref();
        match paths.entry(path_key) {
            Entry::Occupied(entry) => {
                if entry.get() != handle {
                    return Err(OutputPathCollision {
                        path: path.to_owned(),
                        existing_handle: entry.get().clone(),
                        conflicting_handle: handle.to_owned(),
                    });
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(handle.to_owned());
            }
        }
    }
    Ok(())
}

/// Pure collected source after collision resolution.
#[cfg(any(feature = "cli", feature = "tui", test))]
pub struct ResolvedCollectedSource<'a, M = ()>(PureCollectedSource<'a, M>);

#[cfg(any(feature = "tui", test))]
impl<'a, M> ResolvedCollectedSource<'a, M> {
    #[must_use]
    pub fn candidates(&self) -> &[PureCollectedCandidate<'a, M>] {
        &self.0.candidates
    }
}

/// Applies the requested collision policy to pure collected sources before disk inspection.
#[cfg(any(feature = "cli", feature = "tui", test))]
pub fn resolve_source_collisions<M>(
    policy: CollisionPolicy,
    sources: Vec<PureCollectedSource<'_, M>>,
) -> Result<Vec<ResolvedCollectedSource<'_, M>>, OutputPathCollision> {
    let resolved = match policy {
        CollisionPolicy::FailOnDistinctHandles => {
            validate_distinct_output_owners(sources.iter().flat_map(|source| {
                source
                    .unfiltered_owners
                    .iter()
                    .map(|(path, handle)| (path.as_str(), handle.as_str()))
            }))?;
            sources
        }
        CollisionPolicy::DeduplicateAndRename => deduplicate_and_rename_sources(sources),
    };
    Ok(resolved.into_iter().map(ResolvedCollectedSource).collect())
}

#[cfg(any(feature = "cli", feature = "tui", test))]
#[derive(Clone, Copy)]
struct RemoteFileMetadata {
    size: u64,
    modified_at: Option<i64>,
    sparse_checksum: Option<[u8; 16]>,
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn remote_file_metadata(node: &mega::Node) -> RemoteFileMetadata {
    RemoteFileMetadata {
        size: node.size(),
        modified_at: node.modified_at().map(|date| date.timestamp()),
        sparse_checksum: node.sparse_checksum().copied(),
    }
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn remote_files_match(left: RemoteFileMetadata, right: RemoteFileMetadata) -> bool {
    if let (Some(left_checksum), Some(right_checksum)) =
        (left.sparse_checksum, right.sparse_checksum)
    {
        return left_checksum == right_checksum;
    }
    left.size == right.size && left.modified_at.is_some() && left.modified_at == right.modified_at
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn duplicate_path(path: &str, ordinal: usize) -> String {
    let (parent, file_name) = path
        .rsplit_once('/')
        .map_or(("", path), |(parent, file)| (parent, file));
    let (stem, extension) = file_name
        .rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map_or((file_name, ""), |(stem, extension)| (stem, extension));
    match (parent.is_empty(), extension.is_empty()) {
        (true, true) => format!("{stem} ({ordinal})"),
        (true, false) => format!("{stem} ({ordinal}).{extension}"),
        (false, true) => format!("{parent}/{stem} ({ordinal})"),
        (false, false) => format!("{parent}/{stem} ({ordinal}).{extension}"),
    }
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn next_available_duplicate_path(
    path: &str,
    locations: &HashMap<String, (usize, usize)>,
) -> (String, String) {
    for ordinal in 2.. {
        let candidate = duplicate_path(path, ordinal);
        let candidate_key = case_insensitive_path_key(&candidate);
        if !locations.contains_key(&candidate_key) {
            return (candidate, candidate_key);
        }
    }
    unreachable!("unbounded duplicate suffix search should always find a path")
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn deduplicate_and_rename_sources<M>(
    sources: Vec<PureCollectedSource<'_, M>>,
) -> Vec<PureCollectedSource<'_, M>> {
    deduplicate_and_rename_with_metadata(sources, remote_file_metadata)
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn deduplicate_and_rename_with_metadata<M>(
    sources: Vec<PureCollectedSource<'_, M>>,
    metadata_for: fn(&mega::Node) -> RemoteFileMetadata,
) -> Vec<PureCollectedSource<'_, M>> {
    let mut resolved = Vec::with_capacity(sources.len());
    let mut locations = HashMap::<String, (usize, usize)>::new();
    let mut seen_by_original_path = HashMap::<String, Vec<(usize, usize)>>::new();

    for (source_idx, source) in sources.into_iter().enumerate() {
        resolved.push(PureCollectedSource {
            package_id: source.package_id,
            package_display_name: source.package_display_name,
            unfiltered_owners: source.unfiltered_owners,
            candidates: Vec::new(),
            filtered_out: source.filtered_out,
        });

        for mut candidate in source.candidates {
            let original_key = case_insensitive_path_key(&candidate.item.path);
            let incoming_meta = metadata_for(candidate.item.node);

            if let Some(existing_entries) = seen_by_original_path.get(&original_key)
                && existing_entries.iter().any(|&(s_idx, c_idx)| {
                    let existing_meta = metadata_for(resolved[s_idx].candidates[c_idx].item.node);
                    remote_files_match(existing_meta, incoming_meta)
                })
            {
                continue;
            }

            let final_key = if let Some(&(existing_source_idx, existing_cand_idx)) =
                locations.get(&original_key)
            {
                let existing_meta = metadata_for(
                    resolved[existing_source_idx].candidates[existing_cand_idx]
                        .item
                        .node,
                );
                if incoming_meta.size > existing_meta.size {
                    let existing_path = &resolved[existing_source_idx].candidates
                        [existing_cand_idx]
                        .item
                        .path;
                    let (renamed_existing, renamed_key) =
                        next_available_duplicate_path(existing_path, &locations);
                    resolved[existing_source_idx].candidates[existing_cand_idx]
                        .item
                        .path = renamed_existing;
                    locations.insert(renamed_key, (existing_source_idx, existing_cand_idx));
                    original_key.clone()
                } else {
                    let (renamed, renamed_key) =
                        next_available_duplicate_path(&candidate.item.path, &locations);
                    candidate.item.path = renamed;
                    renamed_key
                }
            } else {
                original_key.clone()
            };

            let cand_idx = resolved[source_idx].candidates.len();
            resolved[source_idx].candidates.push(candidate);
            locations.insert(final_key, (source_idx, cand_idx));
            seen_by_original_path
                .entry(original_key)
                .or_default()
                .push((source_idx, cand_idx));
        }
    }

    resolved
}

pub(super) async fn collect_files_with_downloader<'a, F: FileSystem>(
    downloader: &Downloader<F>,
    nodes: &'a mega::Nodes,
    progress: &Arc<dyn DownloadProgress>,
) -> CollectedFiles<'a> {
    let candidates = collect_download_items(nodes)
        .into_iter()
        .map(|item| PureCollectedCandidate { item, meta: () });
    let (to_download, completed, skipped, partial) =
        inspect_candidates(downloader, candidates, progress).await;

    CollectedFiles {
        to_download: to_download.into_iter().map(|c| c.item).collect(),
        completed: completed.into_iter().map(|c| c.item).collect(),
        skipped,
        partial,
    }
}

#[cfg(any(feature = "cli", feature = "tui", test))]
pub(super) async fn inspect_resolved_sources_with_downloader<'a, F: FileSystem, M>(
    downloader: &Downloader<F>,
    sources: Vec<ResolvedCollectedSource<'a, M>>,
    progress: &Arc<dyn DownloadProgress>,
) -> Vec<InspectedSource<'a, M>> {
    let mut inspected = Vec::with_capacity(sources.len());
    for ResolvedCollectedSource(source) in sources {
        let (to_download, completed, skipped, partial) =
            inspect_candidates(downloader, source.candidates, progress).await;
        inspected.push(InspectedSource {
            package_id: source.package_id,
            package_display_name: source.package_display_name,
            to_download,
            completed,
            unfiltered_owners: source.unfiltered_owners,
            filtered_out: source.filtered_out,
            skipped,
            partial,
        });
    }
    inspected
}

async fn inspect_candidates<'a, F: FileSystem, M>(
    downloader: &Downloader<F>,
    candidates: impl IntoIterator<Item = PureCollectedCandidate<'a, M>>,
    progress: &Arc<dyn DownloadProgress>,
) -> (
    Vec<InspectedCandidate<'a, M>>,
    Vec<InspectedCandidate<'a, M>>,
    usize,
    usize,
) {
    let mut to_download = Vec::new();
    let mut completed = Vec::new();
    let mut skipped = 0;
    let mut partial = 0;

    for candidate in candidates {
        let PureCollectedCandidate { item, meta } = candidate;
        let Ok(target) = downloader.resolve_output_target(&item.path) else {
            to_download.push(InspectedCandidate { item, meta });
            continue;
        };
        let local = downloader
            .inspect_local_file_target(&target, item.node.size())
            .await;
        match local {
            InspectedLocalFile::Complete => {
                match downloader
                    .complete_existing_file(item.node, &target, progress.as_ref())
                    .await
                {
                    Ok(Some(_)) => {
                        skipped += 1;
                        completed.push(InspectedCandidate { item, meta });
                    }
                    Ok(None) => to_download.push(InspectedCandidate { item, meta }),
                    Err(error) => {
                        log::warn!(
                            "Existing completed file {} could not be verified; redownloading: {error}",
                            item.path
                        );
                        to_download.push(InspectedCandidate { item, meta });
                    }
                }
            }
            InspectedLocalFile::Partial {
                existing_partial_bytes,
                ..
            } => {
                progress.on_partial_detected(&item.path, existing_partial_bytes, item.node.size());
                partial += 1;
                to_download.push(InspectedCandidate { item, meta });
            }
            InspectedLocalFile::Missing => {
                to_download.push(InspectedCandidate { item, meta });
            }
        }
    }

    (to_download, completed, skipped, partial)
}

trait FolderTreeNode {
    fn node_handle(&self) -> &str;
    fn is_folder_node(&self) -> bool;
    fn child_handles(&self) -> &[String];
}

trait FolderTreeGraph<N> {
    fn get_tree_node(&self, handle: &str) -> Option<&N>;
}

impl FolderTreeNode for mega::Node {
    fn node_handle(&self) -> &str {
        self.handle()
    }

    fn is_folder_node(&self) -> bool {
        self.kind().is_folder()
    }

    fn child_handles(&self) -> &[String] {
        self.children()
    }
}

impl FolderTreeGraph<mega::Node> for mega::Nodes {
    fn get_tree_node(&self, handle: &str) -> Option<&mega::Node> {
        self.get_node_by_handle(handle)
    }
}

fn collect_folder_file_nodes<'a, N: FolderTreeNode, G: FolderTreeGraph<N>>(
    graph: &'a G,
    node: &'a N,
    visited: &mut HashSet<&'a str>,
    out: &mut Vec<&'a N>,
) {
    if !visited.insert(node.node_handle()) {
        return;
    }

    let mut folders = Vec::new();
    for hash in node.child_handles() {
        let Some(child) = graph.get_tree_node(hash) else {
            continue;
        };
        if child.is_folder_node() {
            folders.push(child);
        } else {
            out.push(child);
        }
    }
    for folder in folders {
        collect_folder_file_nodes(graph, folder, visited, out);
    }
}

/// Recursively collects files from a folder node while breaking folder cycles.
fn collect_files_recursive_with_visited<'a>(
    nodes: &'a mega::Nodes,
    node: &'a mega::Node,
    visited: &mut HashSet<&'a str>,
) -> Vec<DownloadItem<'a>> {
    let mut file_nodes = Vec::new();
    collect_folder_file_nodes(nodes, node, visited, &mut file_nodes);
    file_nodes
        .into_iter()
        .map(|file| DownloadItem {
            path: build_path(nodes, file),
            node: file,
        })
        .collect()
}

/// Builds the full path for a file within a folder structure.
fn build_path(nodes: &mega::Nodes, file: &mega::Node) -> String {
    build_relative_path(file.name(), file.parent(), |handle| {
        let node = nodes.get_node_by_handle(handle)?;
        Some((node.name(), node.parent()))
    })
}

fn build_relative_path<'a, F>(
    file_name: &'a str,
    mut parent: Option<&'a str>,
    mut lookup: F,
) -> String
where
    F: FnMut(&'a str) -> Option<(&'a str, Option<&'a str>)>,
{
    let mut components = vec![safe_path_component(file_name)];
    let mut visited = HashSet::new();

    while let Some(handle) = parent {
        if !visited.insert(handle) {
            break;
        }
        let Some((name, next_parent)) = lookup(handle) else {
            break;
        };
        if next_parent.is_none() {
            break;
        }
        components.push(safe_path_component(name));
        parent = next_parent;
    }

    components.reverse();
    components.join("/")
}

fn safe_path_component(component: &str) -> Cow<'_, str> {
    let needs_sanitization = component
        .chars()
        .any(|ch| ch == '/' || ch == '\\' || ch.is_control());
    let sanitized = if needs_sanitization {
        Cow::Owned(
            component
                .chars()
                .map(|ch| {
                    if ch == '/' || ch == '\\' || ch.is_control() {
                        '_'
                    } else {
                        ch
                    }
                })
                .collect::<String>(),
        )
    } else {
        Cow::Borrowed(component)
    };
    if sanitized.is_empty() || sanitized == "." || sanitized == ".." {
        Cow::Borrowed("_")
    } else if super::path::has_reserved_artifact_prefix(&sanitized) {
        Cow::Owned(format!("_{sanitized}"))
    } else {
        sanitized
    }
}

fn infer_package_display_name_for_paths<'a>(
    nodes: &mega::Nodes,
    paths: impl Iterator<Item = &'a str>,
) -> String {
    let roots = nodes.roots().collect::<Vec<_>>();
    roots
        .iter()
        .find(|root| root.kind().is_folder())
        .map(|root| root.name().to_string())
        .or_else(|| {
            (roots.len() == 1 && roots[0].kind().is_file())
                .then(|| stemmed_package_name(roots[0].name()).to_string())
        })
        .or_else(|| common_collected_root_from_paths(paths).map(str::to_string))
        .unwrap_or_else(|| "root".to_string())
}

#[cfg(any(feature = "cli", feature = "tui", test))]
#[must_use]
pub fn infer_package_identity_from_items(
    nodes: &mega::Nodes,
    items: &[DownloadItem<'_>],
) -> (PackageId, String) {
    let display_name =
        infer_package_display_name_for_paths(nodes, items.iter().map(|item| item.path.as_str()));
    let package_id = PackageId::for_package_key(&PackageKey::new(display_name.clone()));
    (package_id, display_name)
}

#[must_use]
pub fn infer_package_display_name(nodes: &mega::Nodes, collected: &CollectedFiles<'_>) -> String {
    infer_package_display_name_for_paths(
        nodes,
        collected
            .to_download
            .iter()
            .chain(collected.completed.iter())
            .map(|item| item.path.as_str()),
    )
}

#[must_use]
pub fn infer_package_id(nodes: &mega::Nodes, collected: &CollectedFiles<'_>) -> PackageId {
    let display_name = infer_package_display_name(nodes, collected);
    PackageId::for_package_key(&PackageKey::new(display_name))
}

fn single_file_package_path(file_name: &str) -> String {
    let package_name = stemmed_package_name(file_name);
    let mut path = String::with_capacity(package_name.len() + file_name.len() + 1);
    path.push_str(package_name);
    path.push('/');
    path.push_str(file_name);
    path
}

fn common_collected_root_from_paths<'a>(paths: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let mut roots = paths
        .filter_map(|path| path.split('/').next())
        .filter(|root| !root.is_empty());
    let first = roots.next()?;
    roots.all(|root| root == first).then_some(first)
}

fn stemmed_package_name(file_name: &str) -> &str {
    Path::new(file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .unwrap_or(file_name)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use super::super::callbacks::NoProgress;
    use super::super::sidecar::part_path;
    use super::super::test_support::*;
    use super::*;
    use crate::fake_mega::{FakeMegaFixture, FakeMegaServer, create_fake_mega_fixture};
    use crate::test_support::CurrentDirGuard;

    #[test]
    fn collected_files_total_size() {
        let collected = CollectedFiles {
            to_download: vec![],
            completed: vec![],
            skipped: 5,
            partial: 0,
        };
        assert_eq!(collected.total_size(), 0);
        assert!(collected.is_empty());
    }

    #[test]
    fn build_relative_path_handles_deep_nesting() {
        let parents = std::collections::HashMap::from([
            ("folder-b", ("b", Some("folder-a"))),
            ("folder-a", ("a", Some("root"))),
            ("root", ("ignored-root", None)),
        ]);

        let path = build_relative_path("file.bin", Some("folder-b"), |handle| {
            parents.get(handle).copied()
        });

        assert_eq!(path, "a/b/file.bin");
    }

    #[test]
    fn build_relative_path_sanitizes_traversal_components() {
        let path = build_relative_path("../outside", Some("folder"), |handle| Some((handle, None)));

        assert!(!path.split('/').any(|component| component == ".."));
        assert!(!path.starts_with('/'));
    }

    #[test]
    fn single_root_file_path_sanitizes_the_filename_before_wrapping_it() {
        let path = single_file_package_path(&safe_path_component("../outside\\file.bin"));

        assert_eq!(path, ".._outside_file/.._outside_file.bin");
        assert!(!path.starts_with('/'));
        assert!(
            !path
                .split('/')
                .any(|component| component == "." || component == "..")
        );
    }

    #[derive(Default)]
    struct PartialRecordingProgress {
        detected: Mutex<Vec<(String, u64, u64)>>,
    }

    impl DownloadProgress for PartialRecordingProgress {
        fn on_partial_detected(&self, name: &str, existing_size: u64, expected_size: u64) {
            self.detected
                .lock()
                .unwrap()
                .push((name.to_string(), existing_size, expected_size));
        }
    }

    async fn single_file_nodes(
        seed: u64,
    ) -> (
        tempfile::TempDir,
        FakeMegaFixture,
        FakeMegaServer,
        mega::Nodes,
    ) {
        single_file_nodes_sized(seed, 262_219).await
    }

    async fn single_file_nodes_sized(
        seed: u64,
        size: u64,
    ) -> (
        tempfile::TempDir,
        FakeMegaFixture,
        FakeMegaServer,
        mega::Nodes,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let fixture_dir = temp.path().join("fixture");
        let fixture = create_fake_mega_fixture(&fixture_dir, "payload.bin", size, seed)
            .await
            .unwrap();
        let server = FakeMegaServer::spawn(fixture.clone(), 1).unwrap();
        let client = mega::Client::builder()
            .origin(server.origin().clone())
            .build(mega::http_client_builder().unwrap().build().unwrap())
            .unwrap();
        let nodes = client
            .fetch_public_nodes(&fixture.public_url())
            .await
            .unwrap();
        (temp, fixture, server, nodes)
    }

    #[tokio::test]
    async fn collect_files_marks_existing_output_complete() {
        let (temp, fixture, server, nodes) = single_file_nodes(51).await;
        let _cwd = CurrentDirGuard::set(temp.path());
        let items = collect_download_items(&nodes);
        let path = items[0].path.clone();
        let size = items[0].node.size();
        let output_path = Path::new(&path);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        let mut bytes = vec![0u8; usize::try_from(size).unwrap()];
        fixture.fill_plaintext(0, &mut bytes);
        tokio::fs::write(output_path, bytes.clone()).await.unwrap();
        let fs = MockFileSystem::new();
        fs.add_bytes(&path, bytes);
        let downloader = mock_downloader(fs);
        let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);

        let collected = collect_files_with_downloader(&downloader, &nodes, &progress).await;

        assert_eq!(collected.skipped, 1);
        assert_eq!(collected.partial, 0);
        assert!(collected.to_download.is_empty());
        assert_eq!(collected.completed.len(), 1);
        assert_eq!(collected.completed[0].path, path);

        tokio::fs::remove_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn collect_files_redownloads_same_size_corrupt_output() {
        let (temp, fixture, server, nodes) = single_file_nodes(57).await;
        let _cwd = CurrentDirGuard::set(temp.path());
        let items = collect_download_items(&nodes);
        let path = items[0].path.clone();
        let size = items[0].node.size();
        let output_path = Path::new(&path);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        let mut bytes = vec![0u8; usize::try_from(size).unwrap()];
        fixture.fill_plaintext(0, &mut bytes);
        bytes[0] ^= 0xff;
        tokio::fs::write(output_path, bytes.clone()).await.unwrap();
        let fs = MockFileSystem::new();
        fs.add_bytes(&path, bytes);
        let downloader = mock_downloader(fs);
        let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);

        let collected = collect_files_with_downloader(&downloader, &nodes, &progress).await;

        assert_eq!(collected.skipped, 0);
        assert_eq!(collected.partial, 0);
        assert_eq!(collected.to_download.len(), 1);
        assert!(collected.completed.is_empty());

        tokio::fs::remove_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn collect_files_marks_existing_partials_and_reports_detected_bytes() {
        let (_temp, _fixture, server, nodes) = single_file_nodes(53).await;
        let items = collect_download_items(&nodes);
        let path = items[0].path.clone();
        let size = items[0].node.size();
        let partial_bytes = size / 3;
        let fs = MockFileSystem::new();
        fs.add_file(part_path(&path), partial_bytes);
        let downloader = mock_downloader(fs);
        let progress_impl = Arc::new(PartialRecordingProgress::default());
        let progress: Arc<dyn DownloadProgress> = progress_impl.clone();

        let collected = collect_files_with_downloader(&downloader, &nodes, &progress).await;

        assert_eq!(collected.skipped, 0);
        assert_eq!(collected.partial, 1);
        assert_eq!(collected.to_download.len(), 1);
        assert_eq!(collected.to_download[0].path, path);
        assert!(collected.completed.is_empty());
        assert_eq!(
            progress_impl.detected.lock().unwrap().as_slice(),
            &[(path, partial_bytes, size)]
        );

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn collect_files_force_overwrite_treats_existing_output_as_missing() {
        let (_temp, _fixture, server, nodes) = single_file_nodes(59).await;
        let items = collect_download_items(&nodes);
        let path = items[0].path.clone();
        let size = items[0].node.size();
        let fs = MockFileSystem::new();
        fs.add_file(&path, size);
        let downloader = mock_downloader_force(fs);
        let progress: Arc<dyn DownloadProgress> = Arc::new(NoProgress);

        let collected = collect_files_with_downloader(&downloader, &nodes, &progress).await;

        assert_eq!(collected.skipped, 0);
        assert_eq!(collected.partial, 0);
        assert_eq!(collected.to_download.len(), 1);
        assert_eq!(collected.to_download[0].path, path);
        assert!(collected.completed.is_empty());

        server.shutdown().await.unwrap();
    }

    struct ProbeCountingFs {
        inner: MockFileSystem,
        probed_paths: Mutex<Vec<std::path::PathBuf>>,
    }

    impl FileSystem for ProbeCountingFs {
        async fn file_exists(&self, path: &Path) -> bool {
            self.probed_paths.lock().unwrap().push(path.to_path_buf());
            self.inner.file_exists(path).await
        }

        async fn file_size(&self, path: &Path) -> Option<u64> {
            self.probed_paths.lock().unwrap().push(path.to_path_buf());
            self.inner.file_size(path).await
        }

        async fn file_fingerprint(&self, path: &Path) -> Option<crate::fs::FileFingerprint> {
            self.probed_paths.lock().unwrap().push(path.to_path_buf());
            self.inner.file_fingerprint(path).await
        }

        async fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.inner.create_dir_all(path).await
        }

        async fn create_file(&self, path: &Path, size: u64) -> std::io::Result<tokio::fs::File> {
            self.inner.create_file(path, size).await
        }

        async fn open_part_file(
            &self,
            path: &Path,
            size: u64,
            preserve_existing: bool,
        ) -> std::io::Result<tokio::fs::File> {
            self.inner
                .open_part_file(path, size, preserve_existing)
                .await
        }

        async fn read_exact_at(
            &self,
            path: &Path,
            offset: u64,
            buf: &mut [u8],
        ) -> std::io::Result<()> {
            self.inner.read_exact_at(path, offset, buf).await
        }

        async fn rename_file(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.inner.rename_file(from, to).await
        }

        async fn sync_file(&self, path: &Path) -> std::io::Result<()> {
            self.inner.sync_file(path).await
        }

        async fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.inner.remove_file(path).await
        }
    }

    #[tokio::test]
    async fn collect_package_files_skips_disk_inspection_for_filtered_out_items() {
        let (_temp, _fixture, server, nodes) = single_file_nodes(67).await;
        let items = collect_download_items(&nodes);
        let path = items[0].path.clone();
        let size = items[0].node.size();
        let inner = MockFileSystem::new();
        inner.add_file(part_path(&path), size / 2);
        let fs = ProbeCountingFs {
            inner,
            probed_paths: Mutex::new(Vec::new()),
        };
        let downloader = Downloader::with_fs(
            mega::Client::builder()
                .build(mega::http_client_builder().unwrap().build().unwrap())
                .unwrap(),
            crate::config::DownloadConfig::default(),
            fs,
        );
        let progress_impl = Arc::new(PartialRecordingProgress::default());
        let progress: Arc<dyn DownloadProgress> = progress_impl.clone();

        let pure = collect_pure_source(&nodes, |_| None::<()>);
        let resolved =
            resolve_source_collisions(CollisionPolicy::DeduplicateAndRename, vec![pure]).unwrap();
        let package = inspect_resolved_sources_with_downloader(&downloader, resolved, &progress)
            .await
            .into_iter()
            .next()
            .expect("single-source inspection returns one entry");

        assert_eq!(package.package_display_name, "payload");
        assert_eq!(
            package.package_id,
            PackageId::for_package_key(&crate::core::PackageKey::new("payload"))
        );
        assert_eq!(package.filtered_out, 1);
        assert_eq!(package.unfiltered_owners.len(), 1);
        assert!(package.to_download.is_empty());
        assert!(package.completed.is_empty());
        assert!(progress_impl.detected.lock().unwrap().is_empty());
        assert!(downloader.fs.probed_paths.lock().unwrap().is_empty());

        server.shutdown().await.unwrap();
    }

    #[test]
    fn remote_files_match_prefers_sparse_checksum_then_size_and_date() {
        let left = RemoteFileMetadata {
            size: 100,
            modified_at: Some(123),
            sparse_checksum: Some([7; 16]),
        };
        let same_checksum_different_date = RemoteFileMetadata {
            modified_at: Some(456),
            ..left
        };
        let same_size_and_date_without_checksum = RemoteFileMetadata {
            sparse_checksum: None,
            ..left
        };
        let different_size = RemoteFileMetadata {
            size: 90,
            sparse_checksum: None,
            ..left
        };

        assert!(remote_files_match(left, same_checksum_different_date));
        assert!(remote_files_match(
            RemoteFileMetadata {
                sparse_checksum: None,
                ..left
            },
            same_size_and_date_without_checksum
        ));
        assert!(!remote_files_match(left, different_size));
    }

    #[test]
    fn duplicate_path_renames_file_inside_folder_preserving_extension() {
        assert_eq!(duplicate_path("folder/file.mkv", 2), "folder/file (2).mkv");
        assert_eq!(duplicate_path("folder/file", 3), "folder/file (3)");
    }

    #[test]
    fn duplicate_path_suffixes_are_reserved_across_packages() {
        let locations = HashMap::from([
            ("folder/file.mkv".to_string(), (0, 0)),
            ("folder/file (2).mkv".to_string(), (0, 1)),
        ]);

        let (renamed, renamed_key) = next_available_duplicate_path("folder/file.mkv", &locations);
        assert_eq!(renamed, "folder/file (3).mkv");
        assert_eq!(renamed_key, "folder/file (3).mkv");
    }

    #[tokio::test]
    async fn collect_and_inspect_batch_resolves_collisions_before_disk_inspection() {
        let (_small_temp, _small_fixture, small_server, small_nodes) =
            single_file_nodes_sized(67, 128).await;
        let (_large_temp, _large_fixture, large_server, large_nodes) =
            single_file_nodes_sized(130, 262_219).await;

        let inner = MockFileSystem::new();
        inner.add_file(part_path("payload/payload (2).bin"), 32);
        let fs = ProbeCountingFs {
            inner,
            probed_paths: Mutex::new(Vec::new()),
        };
        let downloader = Downloader::with_fs(
            mega::Client::builder()
                .build(mega::http_client_builder().unwrap().build().unwrap())
                .unwrap(),
            crate::config::DownloadConfig::default(),
            fs,
        );
        let progress_impl = Arc::new(PartialRecordingProgress::default());
        let progress: Arc<dyn DownloadProgress> = progress_impl.clone();

        // FailOnDistinctHandles rejects before any filesystem probes happen.
        let rejected = downloader
            .collect_and_inspect_batch(
                vec![
                    collect_pure_source(&small_nodes, |_| Some(())),
                    collect_pure_source(&large_nodes, |_| Some(())),
                ],
                CollisionPolicy::FailOnDistinctHandles,
                &progress,
            )
            .await;
        assert!(rejected.is_err());
        assert!(downloader.fs.probed_paths.lock().unwrap().is_empty());

        // DeduplicateAndRename renames the smaller file to `payload (2).bin` BEFORE inspecting disk.
        let inspected = downloader
            .collect_and_inspect_batch(
                vec![
                    collect_pure_source(&small_nodes, |_| Some("small")),
                    collect_pure_source(&large_nodes, |_| Some("large")),
                ],
                CollisionPolicy::DeduplicateAndRename,
                &progress,
            )
            .await
            .expect("rename policy should succeed");

        assert_eq!(inspected.len(), 2);
        assert_eq!(inspected[0].partial, 1);
        assert_eq!(
            inspected[0].to_download[0].item.path,
            "payload/payload (2).bin"
        );
        assert_eq!(inspected[1].partial, 0);
        assert_eq!(inspected[1].to_download[0].item.path, "payload/payload.bin");

        let detected = progress_impl.detected.lock().unwrap().clone();
        assert_eq!(
            detected,
            vec![("payload/payload (2).bin".to_string(), 32, 128)]
        );
        let probed = downloader.fs.probed_paths.lock().unwrap().clone();
        assert!(
            probed
                .iter()
                .any(|path| path == Path::new("payload/payload (2).bin")
                    || path == Path::new("payload/payload (2).bin.mega.part"))
        );

        small_server.shutdown().await.unwrap();
        large_server.shutdown().await.unwrap();
    }

    #[test]
    fn single_file_package_path_wraps_file_in_stemmed_folder() {
        assert_eq!(single_file_package_path("file.bin"), "file/file.bin");
        assert_eq!(
            single_file_package_path("archive.tar.gz"),
            "archive.tar/archive.tar.gz"
        );
    }

    #[test]
    fn stemmed_package_name_uses_file_name_without_extension() {
        assert_eq!(stemmed_package_name("file.bin"), "file");
        assert_eq!(stemmed_package_name("archive.tar.gz"), "archive.tar");
        assert_eq!(stemmed_package_name(".env"), ".env");
    }

    #[test]
    fn common_collected_root_requires_all_unfiltered_items_to_share_root() {
        assert_eq!(
            common_collected_root_from_paths(["alpha/one.bin", "alpha/two.bin"].into_iter()),
            Some("alpha")
        );
        assert_eq!(
            common_collected_root_from_paths(["alpha/one.bin", "beta/two.bin"].into_iter()),
            None
        );
    }

    #[test]
    fn multi_root_collection_sanitizes_parent_traversal_names() {
        assert_eq!(root_file_output_path(false, "../evil"), ".._evil");
        assert_eq!(
            root_file_output_path(true, "../evil.bin"),
            ".._evil/.._evil.bin"
        );
    }

    #[tokio::test]
    async fn deduplicate_and_rename_sources_deduplicates_against_displaced_entry() {
        fn dated_meta(node: &mega::Node) -> RemoteFileMetadata {
            RemoteFileMetadata {
                size: node.size(),
                modified_at: Some(1_700_000_000),
                sparse_checksum: None,
            }
        }

        let (_small_temp, _small_fixture, small_server, small_nodes) =
            single_file_nodes_sized(67, 128).await;
        let (_large_temp, _large_fixture, large_server, large_nodes) =
            single_file_nodes_sized(130, 262_219).await;

        let resolved = deduplicate_and_rename_with_metadata(
            vec![
                collect_pure_source(&small_nodes, |_| Some(())),
                collect_pure_source(&large_nodes, |_| Some(())),
                collect_pure_source(&small_nodes, |_| Some(())),
            ],
            dated_meta,
        );

        assert_eq!(resolved.len(), 3);
        assert_eq!(
            resolved[0].candidates[0].item.path,
            "payload/payload (2).bin"
        );
        assert_eq!(resolved[1].candidates[0].item.path, "payload/payload.bin");
        assert!(resolved[2].candidates.is_empty());

        small_server.shutdown().await.unwrap();
        large_server.shutdown().await.unwrap();
    }

    #[test]
    fn build_relative_path_breaks_parent_cycles() {
        let parents = HashMap::from([
            ("folder-a", ("a", Some("folder-b"))),
            ("folder-b", ("b", Some("folder-a"))),
        ]);

        let path = build_relative_path("file.bin", Some("folder-a"), |handle| {
            parents.get(handle).copied()
        });

        assert_eq!(path, "b/a/file.bin");
    }

    #[test]
    fn folder_traversal_breaks_cycles_without_infinite_recursion() {
        struct MockNode {
            handle: String,
            is_folder: bool,
            children: Vec<String>,
        }

        struct MockGraph(HashMap<String, MockNode>);

        impl FolderTreeNode for MockNode {
            fn node_handle(&self) -> &str {
                &self.handle
            }

            fn is_folder_node(&self) -> bool {
                self.is_folder
            }

            fn child_handles(&self) -> &[String] {
                &self.children
            }
        }

        impl FolderTreeGraph<MockNode> for MockGraph {
            fn get_tree_node(&self, handle: &str) -> Option<&MockNode> {
                self.0.get(handle)
            }
        }

        let graph = MockGraph(HashMap::from([
            (
                "root".to_string(),
                MockNode {
                    handle: "root".to_string(),
                    is_folder: true,
                    children: vec!["sub".to_string(), "file-1".to_string()],
                },
            ),
            (
                "sub".to_string(),
                MockNode {
                    handle: "sub".to_string(),
                    is_folder: true,
                    children: vec!["root".to_string(), "file-2".to_string()],
                },
            ),
            (
                "file-1".to_string(),
                MockNode {
                    handle: "file-1".to_string(),
                    is_folder: false,
                    children: Vec::new(),
                },
            ),
            (
                "file-2".to_string(),
                MockNode {
                    handle: "file-2".to_string(),
                    is_folder: false,
                    children: Vec::new(),
                },
            ),
        ]));

        let mut visited = HashSet::new();
        let mut collected = Vec::new();
        collect_folder_file_nodes(
            &graph,
            graph.get_tree_node("root").unwrap(),
            &mut visited,
            &mut collected,
        );
        let handles: Vec<&str> = collected
            .into_iter()
            .map(FolderTreeNode::node_handle)
            .collect();
        assert_eq!(handles, vec!["file-1", "file-2"]);
    }

    #[test]
    fn safe_path_component_sanitizes_control_chars_and_reserved_artifact_prefix() {
        assert_eq!(
            safe_path_component("bad\0name\x1b[31m\n.bin"),
            "bad_name_[31m_.bin"
        );
        assert_eq!(safe_path_component("\x7f"), "_");
        assert_eq!(
            safe_path_component(".octo-dl-artifact-evil"),
            "_.octo-dl-artifact-evil"
        );
        assert_eq!(
            safe_path_component(".OCTO-DL-ARTIFACT-evil"),
            "_.OCTO-DL-ARTIFACT-evil"
        );
        let sanitized = safe_path_component(".OCTO-DL-ARTIFACT-evil");
        assert!(super::super::path::RelativeOutputPath::new(Path::new(sanitized.as_ref())).is_ok());
    }

    #[tokio::test]
    async fn case_insensitive_collisions_are_rejected_or_renamed() {
        let error = validate_distinct_output_owners([
            ("Folder/Readme.txt", "handle-1"),
            ("folder/readme.txt", "handle-2"),
        ])
        .expect_err("case-only collision across distinct handles must fail");
        assert!(error.to_string().contains("handle-1"));
        assert!(error.to_string().contains("handle-2"));

        let (_small_temp, _small_fixture, small_server, small_nodes) =
            single_file_nodes_sized(67, 128).await;
        let (_large_temp, _large_fixture, large_server, large_nodes) =
            single_file_nodes_sized(130, 262_219).await;

        let mut first_source = collect_pure_source(&small_nodes, |_| Some("small"));
        first_source.candidates[0].item.path = "Docs/Readme.txt".to_string();
        let mut second_source = collect_pure_source(&large_nodes, |_| Some("large"));
        second_source.candidates[0].item.path = "docs/readme.txt".to_string();

        let resolved = deduplicate_and_rename_with_metadata(
            vec![first_source, second_source],
            remote_file_metadata,
        );
        assert_eq!(resolved[0].candidates[0].item.path, "Docs/Readme (2).txt");
        assert_eq!(resolved[1].candidates[0].item.path, "docs/readme.txt");

        small_server.shutdown().await.unwrap();
        large_server.shutdown().await.unwrap();
    }
}
