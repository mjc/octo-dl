use std::borrow::Cow;
use std::collections::HashSet;
#[cfg(any(feature = "cli", test))]
use std::collections::hash_map::Entry;
#[cfg(any(feature = "cli", feature = "tui", test))]
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use crate::core::{PackageId, PackageKey};
#[cfg(any(feature = "cli", feature = "tui", test))]
use crate::download::volumes::{
    ArchiveFileClassification, MultiVolumeKind, classify_archive_file_name,
    normalize_split_folder_base_name,
};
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
    let mut roots = nodes.roots();
    let Some(first) = roots.next() else {
        return Vec::new();
    };
    let second = roots.next();
    let single_root_file = second.is_none() && first.kind().is_file();
    let mut visited_folders = HashSet::new();
    let mut items = Vec::new();
    for root in std::iter::once(first).chain(second).chain(roots) {
        if root.kind().is_folder() {
            collect_folder_items_with_visited(nodes, root, &mut visited_folders, &mut items);
        } else {
            items.push(DownloadItem {
                path: root_file_output_path(single_root_file, root.name()),
                node: root,
            });
        }
    }
    items
}

fn root_file_output_path(single_root_file: bool, name: &str) -> String {
    let component = safe_path_component(name);
    if single_root_file {
        single_file_package_path(&component)
    } else {
        component.into_owned()
    }
}

/// Collected download candidate paired with caller metadata.
pub struct CollectedCandidate<'a, M = ()> {
    pub item: DownloadItem<'a>,
    #[cfg_attr(
        not(any(feature = "tui", test)),
        expect(dead_code, reason = "CLI candidates use unit metadata")
    )]
    pub meta: M,
}

/// Result of pure package collection before collision resolution or filesystem inspection.
pub struct PureCollectedSource<'a, M = ()> {
    pub package_id: PackageId,
    pub package_display_name: String,
    #[cfg_attr(
        not(any(feature = "cli", feature = "tui", test)),
        expect(
            dead_code,
            reason = "Used during batch merging when CLI or TUI is enabled"
        )
    )]
    pub has_folder_root: bool,
    pub unfiltered_owners: Vec<(String, &'a str)>,
    pub candidates: Vec<CollectedCandidate<'a, M>>,
    pub filtered_out: usize,
}

/// Result of inspecting collected candidates against local disk state.
pub struct InspectedCandidates<'a, M = ()> {
    pub to_download: Vec<CollectedCandidate<'a, M>>,
    #[cfg_attr(
        not(any(feature = "tui", test)),
        expect(
            dead_code,
            reason = "CLI only uses skipped counts for already-complete files"
        )
    )]
    pub completed: Vec<CollectedCandidate<'a, M>>,
    pub skipped: usize,
    pub partial: usize,
}

/// Collects package items and computes package identity from unfiltered items without disk I/O.
#[cfg(any(feature = "cli", feature = "tui", test))]
pub fn collect_pure_source<'a, M>(
    nodes: &'a mega::Nodes,
    mut keep_file: impl FnMut(&DownloadItem<'a>, PackageId, &str) -> Option<M>,
) -> PureCollectedSource<'a, M> {
    let all_items = collect_download_items(nodes);
    let has_folder_root = nodes.roots().any(|root| root.kind().is_folder());
    let (package_id, package_display_name) = infer_package_identity_from_items(nodes, &all_items);
    let unfiltered_owners = all_items
        .iter()
        .map(|item| (item.path.clone(), item.node.handle()))
        .collect();
    let total_items = all_items.len();
    let candidates = all_items
        .into_iter()
        .filter_map(|item| {
            keep_file(&item, package_id, &package_display_name)
                .map(|meta| CollectedCandidate { item, meta })
        })
        .collect::<Vec<_>>();
    let filtered_out = total_items.saturating_sub(candidates.len());

    PureCollectedSource {
        package_id,
        package_display_name,
        has_folder_root,
        unfiltered_owners,
        candidates,
        filtered_out,
    }
}

#[cfg(any(feature = "cli", feature = "tui", test))]
struct BatchUnionFind {
    parent: Vec<usize>,
}

#[cfg(any(feature = "cli", feature = "tui", test))]
impl BatchUnionFind {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn source_relative_path<'a, M>(source: &PureCollectedSource<'_, M>, path: &'a str) -> &'a str {
    if source.has_folder_root {
        let safe_root = safe_path_component(&source.package_display_name);
        if let Some(rest) = path.strip_prefix(safe_root.as_ref())
            && let Some(rest) = rest.strip_prefix('/')
        {
            return rest;
        }
        return path;
    }
    if source.unfiltered_owners.len() == 1 {
        return path.split_once('/').map_or(path, |(_, rest)| rest);
    }
    path
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn rebase_source_path(
    path: &str,
    has_folder_root: bool,
    is_single_file_wrapper: bool,
    old_safe_prefix: &str,
    target_prefix: &str,
) -> String {
    let rel = if has_folder_root {
        path.strip_prefix(old_safe_prefix)
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(path)
    } else if is_single_file_wrapper {
        path.split_once('/').map_or(path, |(_, rest)| rest)
    } else {
        path
    };
    format!("{target_prefix}/{rel}")
}

#[cfg(any(feature = "cli", feature = "tui", test))]
type ArchiveBatchKey = (String, MultiVolumeKind, String);

#[cfg(any(feature = "cli", feature = "tui", test))]
fn union_split_folders<M>(
    sources: &[PureCollectedSource<'_, M>],
    uf: &mut BatchUnionFind,
) -> Vec<Option<(String, String)>> {
    let mut folder_bases: Vec<Option<(String, String)>> = vec![None; sources.len()];
    let mut first_by_folder_base: HashMap<String, usize> = HashMap::new();
    for (idx, source) in sources.iter().enumerate() {
        if !source.has_folder_root {
            continue;
        }
        let base = normalize_split_folder_base_name(&source.package_display_name);
        if base.is_empty() {
            continue;
        }
        let base_lower = base.to_ascii_lowercase();
        if let Some(&first_idx) = first_by_folder_base.get(&base_lower) {
            uf.union(first_idx, idx);
        } else {
            first_by_folder_base.insert(base_lower.clone(), idx);
        }
        folder_bases[idx] = Some((base, base_lower));
    }
    folder_bases
}

#[cfg(any(feature = "cli", feature = "tui", test))]
fn union_multi_volume_archives<M>(
    sources: &[PureCollectedSource<'_, M>],
    uf: &mut BatchUnionFind,
) -> Vec<Option<String>> {
    let mut explicit_multi: BTreeMap<ArchiveBatchKey, (String, BTreeMap<usize, BTreeSet<u32>>)> =
        BTreeMap::new();
    let mut standalone_rar: BTreeMap<(String, String), BTreeSet<usize>> = BTreeMap::new();
    let mut standalone_zip: BTreeMap<(String, String), BTreeSet<usize>> = BTreeMap::new();

    for (idx, source) in sources.iter().enumerate() {
        for (path, _) in &source.unfiltered_owners {
            let rel = source_relative_path(source, path);
            let (rel_parent, file_name) = rel
                .rsplit_once('/')
                .map_or(("", rel), |(parent, name)| (parent, name));
            let rel_parent_lower = rel_parent.to_ascii_lowercase();
            match classify_archive_file_name(file_name) {
                Some(ArchiveFileClassification::MultiVolume(part)) => {
                    let key = (rel_parent_lower, part.kind, part.stem_lower);
                    let entry = explicit_multi
                        .entry(key)
                        .or_insert_with(|| (part.stem, BTreeMap::new()));
                    entry.1.entry(idx).or_default().insert(part.index);
                }
                Some(ArchiveFileClassification::StandaloneRar { stem_lower, .. }) => {
                    standalone_rar
                        .entry((rel_parent_lower, stem_lower))
                        .or_default()
                        .insert(idx);
                }
                Some(ArchiveFileClassification::StandaloneZip { stem_lower, .. }) => {
                    standalone_zip
                        .entry((rel_parent_lower, stem_lower))
                        .or_default()
                        .insert(idx);
                }
                None => {}
            }
        }
    }

    for ((rel_parent_lower, stem_lower), source_indices) in standalone_rar {
        let key = (rel_parent_lower, MultiVolumeKind::RarLegacy, stem_lower);
        if let Some((_, per_source)) = explicit_multi.get_mut(&key) {
            for idx in source_indices {
                per_source.entry(idx).or_default().insert(0);
            }
        }
    }

    for ((rel_parent_lower, stem_lower), source_indices) in standalone_zip {
        let key = (rel_parent_lower, MultiVolumeKind::ZipSplit, stem_lower);
        if let Some((_, per_source)) = explicit_multi.get_mut(&key) {
            for idx in source_indices {
                per_source.entry(idx).or_default().insert(u32::MAX);
            }
        }
    }

    let mut multi_stems_by_source: Vec<Option<String>> = vec![None; sources.len()];
    for ((_, _, _), (stem, per_source)) in explicit_multi {
        if per_source.len() < 2 {
            continue;
        }
        let Some(first_indices) = per_source.values().next() else {
            continue;
        };
        // Guard against merging distinct sources that happen to carry the exact same single
        // volume index (e.g. two unrelated folders both containing `archive.part01.rar`).
        if !per_source.values().any(|indices| indices != first_indices) {
            continue;
        }
        let mut iter = per_source.keys().copied();
        if let Some(first_idx) = iter.next() {
            multi_stems_by_source[first_idx].get_or_insert_with(|| stem.clone());
            for other_idx in iter {
                uf.union(first_idx, other_idx);
                multi_stems_by_source[other_idx].get_or_insert_with(|| stem.clone());
            }
        }
    }
    multi_stems_by_source
}

/// Detects batch-level split-folder and multi-volume archive groups, merging matching
/// sources into a unified package identity and rebasing their top-level output paths.
///
/// Output length and source ordering are preserved 1-to-1 with the input `sources`.
#[cfg(any(feature = "cli", feature = "tui", test))]
#[must_use]
pub fn merge_batch_sources<M>(
    mut sources: Vec<PureCollectedSource<'_, M>>,
) -> Vec<PureCollectedSource<'_, M>> {
    if sources.len() < 2 {
        return sources;
    }

    let mut uf = BatchUnionFind::new(sources.len());
    let folder_bases = union_split_folders(&sources, &mut uf);
    let multi_stems_by_source = union_multi_volume_archives(&sources, &mut uf);

    let mut components: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..sources.len() {
        components.entry(uf.find(idx)).or_default().push(idx);
    }

    for member_indices in components.into_values() {
        if member_indices.len() < 2 {
            continue;
        }

        let member_folder_bases: Vec<&(String, String)> = member_indices
            .iter()
            .filter_map(|&idx| folder_bases[idx].as_ref())
            .collect();
        let all_folders_share_base = member_folder_bases.first().is_some_and(|first| {
            member_folder_bases
                .iter()
                .all(|candidate| candidate.1 == first.1)
        });
        let shared_multi_stem = member_indices
            .iter()
            .find_map(|&idx| multi_stems_by_source[idx].as_ref());

        let merged_display_name = if all_folders_share_base {
            member_folder_bases[0].0.clone()
        } else if let Some(stem) = shared_multi_stem {
            stem.clone()
        } else if let Some(first) = member_folder_bases.first() {
            first.0.clone()
        } else {
            sources[member_indices[0]].package_display_name.clone()
        };

        let merged_key = PackageKey::new(merged_display_name.clone());
        let merged_id = PackageId::for_package_key(&merged_key);
        let target_prefix = safe_path_component(&merged_display_name).into_owned();

        for idx in member_indices {
            let source = &mut sources[idx];
            let old_safe_prefix = safe_path_component(&source.package_display_name).into_owned();
            let is_single_file_wrapper =
                !source.has_folder_root && source.unfiltered_owners.len() == 1;
            let has_folder_root = source.has_folder_root;

            for (path, _) in &mut source.unfiltered_owners {
                *path = rebase_source_path(
                    path,
                    has_folder_root,
                    is_single_file_wrapper,
                    &old_safe_prefix,
                    &target_prefix,
                );
            }
            for candidate in &mut source.candidates {
                candidate.item.path = rebase_source_path(
                    &candidate.item.path,
                    has_folder_root,
                    is_single_file_wrapper,
                    &old_safe_prefix,
                    &target_prefix,
                );
            }
            source.package_id = merged_id;
            source.package_display_name.clone_from(&merged_display_name);
            source.has_folder_root = true;
        }
    }

    sources
}

/// Ensures no two distinct remote handles claim the same output path.
#[cfg(any(feature = "cli", test))]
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

#[cfg(any(feature = "cli", test))]
pub fn validate_distinct_output_owners<'a>(
    owners: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(), OutputPathCollision> {
    let mut paths = HashMap::<String, &'a str>::new();
    for (path, handle) in owners {
        let path_key = case_insensitive_path_key(path);
        match paths.entry(path_key) {
            Entry::Occupied(entry) => {
                if *entry.get() != handle {
                    return Err(OutputPathCollision {
                        path: path.to_owned(),
                        existing_handle: (*entry.get()).to_owned(),
                        conflicting_handle: handle.to_owned(),
                    });
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(handle);
            }
        }
    }
    Ok(())
}

#[cfg(any(feature = "cli", test))]
pub fn validate_sources_distinct_output_owners<M>(
    sources: &[PureCollectedSource<'_, M>],
) -> Result<(), OutputPathCollision> {
    validate_distinct_output_owners(sources.iter().flat_map(|source| {
        source
            .unfiltered_owners
            .iter()
            .map(|(path, handle)| (path.as_str(), *handle))
    }))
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
pub fn deduplicate_and_rename_sources<M>(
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
            has_folder_root: source.has_folder_root,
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

#[cfg(any(feature = "cli", feature = "tui", test))]
pub(super) async fn inspect_candidates<'a, F: FileSystem, M>(
    downloader: &Downloader<F>,
    candidates: impl IntoIterator<Item = CollectedCandidate<'a, M>>,
    progress: &dyn DownloadProgress,
) -> InspectedCandidates<'a, M> {
    let mut to_download = Vec::new();
    let mut completed = Vec::new();
    let mut skipped = 0;
    let mut partial = 0;

    for candidate in candidates {
        let Ok(target) = downloader.resolve_output_target(&candidate.item.path) else {
            to_download.push(candidate);
            continue;
        };
        let local = downloader
            .inspect_local_file_target(&target, candidate.item.node.size())
            .await;
        match local {
            InspectedLocalFile::Complete => {
                if Downloader::<F>::verify_existing_complete_target(
                    candidate.item.node,
                    &target,
                    progress,
                )
                .await
                .is_some()
                {
                    skipped += 1;
                    completed.push(candidate);
                } else {
                    to_download.push(candidate);
                }
            }
            InspectedLocalFile::Partial {
                existing_partial_bytes,
                ..
            } => {
                progress.on_partial_detected(
                    &candidate.item.path,
                    existing_partial_bytes,
                    candidate.item.node.size(),
                );
                partial += 1;
                to_download.push(candidate);
            }
            InspectedLocalFile::Missing => {
                to_download.push(candidate);
            }
        }
    }

    InspectedCandidates {
        to_download,
        completed,
        skipped,
        partial,
    }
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
fn collect_folder_items_with_visited<'a>(
    nodes: &'a mega::Nodes,
    node: &'a mega::Node,
    visited: &mut HashSet<&'a str>,
    out: &mut Vec<DownloadItem<'a>>,
) {
    let mut file_nodes = Vec::new();
    collect_folder_file_nodes(nodes, node, visited, &mut file_nodes);
    out.reserve(file_nodes.len());
    for file in file_nodes {
        out.push(DownloadItem {
            path: build_path(nodes, file),
            node: file,
        });
    }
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
    let mut roots = nodes.roots();
    let first = roots.next();
    let second = roots.next();
    std::iter::once(first)
        .flatten()
        .chain(second)
        .chain(roots)
        .find(|root| root.kind().is_folder())
        .map(|root| root.name().to_string())
        .or_else(|| {
            let single_file = first.filter(|root| second.is_none() && root.kind().is_file())?;
            Some(stemmed_package_name(single_file.name()).to_string())
        })
        .or_else(|| common_collected_root_from_paths(paths).map(str::to_string))
        .unwrap_or_else(|| "root".to_string())
}

#[cfg(any(feature = "cli", feature = "tui", test))]
#[must_use]
fn infer_package_identity_from_items(
    nodes: &mega::Nodes,
    items: &[DownloadItem<'_>],
) -> (PackageId, String) {
    let display_name =
        infer_package_display_name_for_paths(nodes, items.iter().map(|item| item.path.as_str()));
    let package_id = PackageId::for_package_key(&PackageKey::new(display_name.clone()));
    (package_id, display_name)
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
    use std::sync::Mutex;

    use super::super::callbacks::NoProgress;
    use super::super::sidecar::part_path;
    use super::super::test_support::*;
    use super::*;
    use crate::fake_mega::{
        FakeMegaFolderFile, FakeMegaMultiServerBuilder, FakeMegaServer, create_fake_mega_fixture,
    };
    use crate::test_support::CurrentDirGuard;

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

    async fn single_file_nodes(seed: u64) -> (tempfile::TempDir, FakeMegaServer, mega::Nodes) {
        single_file_nodes_sized(seed, 262_219).await
    }

    async fn single_file_nodes_sized(
        seed: u64,
        size: u64,
    ) -> (tempfile::TempDir, FakeMegaServer, mega::Nodes) {
        let temp = tempfile::tempdir().unwrap();
        let fixture = create_fake_mega_fixture("payload.bin", size, seed).unwrap();
        let server = FakeMegaServer::spawn(fixture, 1).unwrap();
        let client = mega::Client::builder()
            .origin(server.origin().clone())
            .build(mega::http_client_builder().unwrap().build().unwrap())
            .unwrap();
        let nodes = client
            .fetch_public_nodes(&server.fixture().public_url())
            .await
            .unwrap();
        (temp, server, nodes)
    }

    #[tokio::test]
    async fn inspect_candidates_marks_existing_output_complete() {
        let (temp, server, nodes) = single_file_nodes(51).await;
        let _cwd = CurrentDirGuard::set(temp.path());
        let pure = collect_pure_source(&nodes, |_, _, _| Some(()));
        let path = pure.candidates[0].item.path.clone();
        let size = pure.candidates[0].item.node.size();
        let output_path = Path::new(&path);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        let mut bytes = vec![0u8; usize::try_from(size).unwrap()];
        server.fixture().fill_plaintext(0, &mut bytes);
        tokio::fs::write(output_path, &bytes).await.unwrap();
        let fs = MockFileSystem::new();
        fs.add_file(&path, size);
        let downloader = mock_downloader(fs);

        let inspected = inspect_candidates(&downloader, pure.candidates, &NoProgress).await;

        assert_eq!(inspected.skipped, 1);
        assert_eq!(inspected.partial, 0);
        assert!(inspected.to_download.is_empty());
        assert_eq!(inspected.completed.len(), 1);
        assert_eq!(inspected.completed[0].item.path, path);

        tokio::fs::remove_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn inspect_candidates_redownloads_same_size_corrupt_output() {
        let (temp, server, nodes) = single_file_nodes(57).await;
        let _cwd = CurrentDirGuard::set(temp.path());
        let pure = collect_pure_source(&nodes, |_, _, _| Some(()));
        let path = pure.candidates[0].item.path.clone();
        let size = pure.candidates[0].item.node.size();
        let output_path = Path::new(&path);
        tokio::fs::create_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        let mut bytes = vec![0u8; usize::try_from(size).unwrap()];
        server.fixture().fill_plaintext(0, &mut bytes);
        bytes[0] ^= 0xff;
        tokio::fs::write(output_path, &bytes).await.unwrap();
        let fs = MockFileSystem::new();
        fs.add_file(&path, size);
        let downloader = mock_downloader(fs);

        let inspected = inspect_candidates(&downloader, pure.candidates, &NoProgress).await;

        assert_eq!(inspected.skipped, 0);
        assert_eq!(inspected.partial, 0);
        assert_eq!(inspected.to_download.len(), 1);
        assert!(inspected.completed.is_empty());

        tokio::fs::remove_dir_all(output_path.parent().unwrap())
            .await
            .unwrap();
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn inspect_candidates_marks_existing_partials_and_reports_detected_bytes() {
        let (_temp, server, nodes) = single_file_nodes(53).await;
        let pure = collect_pure_source(&nodes, |_, _, _| Some(()));
        let path = pure.candidates[0].item.path.clone();
        let size = pure.candidates[0].item.node.size();
        let partial_bytes = size / 3;
        let fs = MockFileSystem::new();
        fs.add_file(part_path(&path), partial_bytes);
        let downloader = mock_downloader(fs);
        let progress = PartialRecordingProgress::default();

        let inspected = inspect_candidates(&downloader, pure.candidates, &progress).await;

        assert_eq!(inspected.skipped, 0);
        assert_eq!(inspected.partial, 1);
        assert_eq!(inspected.to_download.len(), 1);
        assert_eq!(inspected.to_download[0].item.path, path);
        assert!(inspected.completed.is_empty());
        assert_eq!(
            progress.detected.lock().unwrap().as_slice(),
            &[(path, partial_bytes, size)]
        );

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn inspect_candidates_force_overwrite_treats_existing_output_as_missing() {
        let (_temp, server, nodes) = single_file_nodes(59).await;
        let pure = collect_pure_source(&nodes, |_, _, _| Some(()));
        let path = pure.candidates[0].item.path.clone();
        let size = pure.candidates[0].item.node.size();
        let fs = MockFileSystem::new();
        fs.add_file(&path, size);
        let downloader = mock_downloader_force(fs);

        let inspected = inspect_candidates(&downloader, pure.candidates, &NoProgress).await;

        assert_eq!(inspected.skipped, 0);
        assert_eq!(inspected.partial, 0);
        assert_eq!(inspected.to_download.len(), 1);
        assert_eq!(inspected.to_download[0].item.path, path);
        assert!(inspected.completed.is_empty());

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn collect_package_files_skips_disk_inspection_for_filtered_out_items() {
        let (_temp, server, nodes) = single_file_nodes(67).await;
        let items = collect_download_items(&nodes);
        let path = items[0].path.clone();
        let size = items[0].node.size();
        let fs = MockFileSystem::new();
        fs.add_file(part_path(&path), size / 2);
        let downloader = mock_downloader(fs);
        let progress = PartialRecordingProgress::default();

        let pure = collect_pure_source(&nodes, |_, _, _| None::<()>);
        let resolved = deduplicate_and_rename_sources(vec![pure])
            .into_iter()
            .next()
            .expect("single source");
        let inspected = inspect_candidates(&downloader, resolved.candidates, &progress).await;

        assert_eq!(resolved.package_display_name, "payload");
        assert_eq!(
            resolved.package_id,
            PackageId::for_package_key(&crate::core::PackageKey::new("payload"))
        );
        assert_eq!(resolved.filtered_out, 1);
        assert_eq!(resolved.unfiltered_owners.len(), 1);
        assert!(inspected.to_download.is_empty());
        assert!(inspected.completed.is_empty());
        assert!(progress.detected.lock().unwrap().is_empty());
        assert_eq!(downloader.fs.total_probe_count(), 0);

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
        let (_small_temp, small_server, small_nodes) = single_file_nodes_sized(67, 128).await;
        let (_large_temp, large_server, large_nodes) = single_file_nodes_sized(130, 262_219).await;

        let fs = MockFileSystem::new();
        fs.add_file(part_path("payload/payload (2).bin"), 32);
        let downloader = mock_downloader(fs);
        let progress = PartialRecordingProgress::default();

        // Distinct-handle validation rejects before any filesystem probes happen.
        let strict_sources = vec![
            collect_pure_source(&small_nodes, |_, _, _| Some(())),
            collect_pure_source(&large_nodes, |_, _, _| Some(())),
        ];
        assert!(validate_sources_distinct_output_owners(&strict_sources).is_err());
        assert_eq!(downloader.fs.total_probe_count(), 0);

        // DeduplicateAndRename renames the smaller file to `payload (2).bin` BEFORE inspecting disk.
        let renamed = deduplicate_and_rename_sources(vec![
            collect_pure_source(&small_nodes, |_, _, _| Some("small")),
            collect_pure_source(&large_nodes, |_, _, _| Some("large")),
        ]);
        let mut inspected = Vec::with_capacity(renamed.len());
        for source in renamed {
            inspected.push(
                downloader
                    .inspect_candidates(source.candidates, &progress)
                    .await,
            );
        }

        assert_eq!(inspected.len(), 2);
        assert_eq!(inspected[0].partial, 1);
        assert_eq!(
            inspected[0].to_download[0].item.path,
            "payload/payload (2).bin"
        );
        assert_eq!(inspected[1].partial, 0);
        assert_eq!(inspected[1].to_download[0].item.path, "payload/payload.bin");

        let detected = progress.detected.lock().unwrap().clone();
        assert_eq!(
            detected,
            vec![("payload/payload (2).bin".to_string(), 32, 128)]
        );
        assert!(
            downloader
                .fs
                .has_size_probe(Path::new("payload/payload (2).bin"))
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

        let (_small_temp, small_server, small_nodes) = single_file_nodes_sized(67, 128).await;
        let (_large_temp, large_server, large_nodes) = single_file_nodes_sized(130, 262_219).await;

        let resolved = deduplicate_and_rename_with_metadata(
            vec![
                collect_pure_source(&small_nodes, |_, _, _| Some(())),
                collect_pure_source(&large_nodes, |_, _, _| Some(())),
                collect_pure_source(&small_nodes, |_, _, _| Some(())),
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

        let (_small_temp, small_server, small_nodes) = single_file_nodes_sized(67, 128).await;
        let (_large_temp, large_server, large_nodes) = single_file_nodes_sized(130, 262_219).await;

        let mut first_source = collect_pure_source(&small_nodes, |_, _, _| Some("small"));
        first_source.candidates[0].item.path = "Docs/Readme.txt".to_string();
        let mut second_source = collect_pure_source(&large_nodes, |_, _, _| Some("large"));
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

    async fn fetch_multi_urls(server_origin: &reqwest::Url, urls: &[String]) -> Vec<mega::Nodes> {
        let client = mega::Client::builder()
            .origin(server_origin.clone())
            .build(mega::http_client_builder().unwrap().build().unwrap())
            .unwrap();
        let mut fetched = Vec::with_capacity(urls.len());
        for url in urls {
            fetched.push(client.fetch_public_nodes(url).await.unwrap());
        }
        fetched
    }

    #[tokio::test]
    async fn merge_batch_sources_merges_three_part_split_release_folders_and_preserves_subdirs() {
        crate::test_support::with_test_timeout(
            "merge_batch_sources_merges_three_part_split_release_folders_and_preserves_subdirs",
            async {
                let base_name = "Dracula.1958.Directors.Cut.2160p.UHD.Blu-Ray.Remux.DV.HDR.HEVC.FLAC.2.0-Th3Dud3";
                let mut builder = FakeMegaMultiServerBuilder::new();
                let url_1 = builder
                    .add_folder(
                        &format!("{base_name} [part01-03]"),
                        &[
                            FakeMegaFolderFile::deterministic(
                                format!("{base_name}.part01.rar"),
                                128,
                                1,
                            ),
                            FakeMegaFolderFile::deterministic(
                                format!("{base_name}.part02.rar"),
                                128,
                                2,
                            ),
                            FakeMegaFolderFile::deterministic(
                                format!("{base_name}.part03.rar"),
                                128,
                                3,
                            ),
                            FakeMegaFolderFile::deterministic("Subs/en.srt", 64, 4),
                        ],
                        101,
                    )
                    .unwrap();
                let url_2 = builder
                    .add_folder(
                        &format!("{base_name} [part04-16]"),
                        &[
                            FakeMegaFolderFile::deterministic(
                                format!("{base_name}.part04.rar"),
                                128,
                                5,
                            ),
                            FakeMegaFolderFile::deterministic(
                                format!("{base_name}.part05.rar"),
                                128,
                                6,
                            ),
                        ],
                        102,
                    )
                    .unwrap();
                let url_3 = builder
                    .add_folder(
                        &format!("{base_name} [part17-27]"),
                        &[FakeMegaFolderFile::deterministic(
                            format!("{base_name}.part17.rar"),
                            128,
                            7,
                        )],
                        103,
                    )
                    .unwrap();
                let server = builder.spawn(1).unwrap();
                let nodes_list = fetch_multi_urls(server.origin(), &[url_1, url_2, url_3]).await;

                let sources = nodes_list
                    .iter()
                    .enumerate()
                    .map(|(idx, nodes)| collect_pure_source(nodes, move |_, _, _| Some(idx)))
                    .collect();
                let merged = merge_batch_sources(sources);

                assert_eq!(merged.len(), 3);
                let expected_id =
                    PackageId::for_package_key(&PackageKey::new(base_name.to_string()));
                for source in &merged {
                    assert_eq!(source.package_display_name, base_name);
                    assert_eq!(source.package_id, expected_id);
                    assert!(source.has_folder_root);
                }

                let mut paths_and_meta: Vec<(String, usize)> = merged
                    .iter()
                    .flat_map(|source| &source.candidates)
                    .map(|candidate| (candidate.item.path.clone(), candidate.meta))
                    .collect();
                paths_and_meta.sort();
                assert_eq!(
                    paths_and_meta,
                    vec![
                        (format!("{base_name}/{base_name}.part01.rar"), 0),
                        (format!("{base_name}/{base_name}.part02.rar"), 0),
                        (format!("{base_name}/{base_name}.part03.rar"), 0),
                        (format!("{base_name}/{base_name}.part04.rar"), 1),
                        (format!("{base_name}/{base_name}.part05.rar"), 1),
                        (format!("{base_name}/{base_name}.part17.rar"), 2),
                        (format!("{base_name}/Subs/en.srt"), 0),
                    ]
                );

                server.shutdown().await.unwrap();
            },
        )
        .await;
    }

    #[tokio::test]
    async fn merge_batch_sources_merges_standalone_multivolume_files_and_keeps_unrelated_separate()
    {
        let mut builder = FakeMegaMultiServerBuilder::new();
        let part1 = builder.add_file("Release.part01.rar", 128, 10).unwrap();
        let part2 = builder.add_file("Release.part02.rar", 128, 11).unwrap();
        let sz1 = builder.add_file("Backup.7z.001", 128, 12).unwrap();
        let sz2 = builder.add_file("Backup.7z.002", 128, 13).unwrap();
        let rar_main = builder.add_file("OldStyle.rar", 128, 14).unwrap();
        let rar_vol = builder.add_file("OldStyle.r00", 128, 15).unwrap();
        let zip_vol = builder.add_file("SplitZip.z01", 128, 16).unwrap();
        let zip_main = builder.add_file("SplitZip.zip", 128, 17).unwrap();
        let zip_num1 = builder.add_file("ZipParts.zip.001", 128, 18).unwrap();
        let zip_num2 = builder.add_file("ZipParts.zip.002", 128, 19).unwrap();
        let generic1 = builder.add_file("PlainSet.001", 128, 20).unwrap();
        let generic2 = builder.add_file("PlainSet.002", 128, 21).unwrap();
        let unrelated = builder.add_file("unrelated.mkv", 256, 22).unwrap();
        let server = builder.spawn(1).unwrap();

        let nodes_list = fetch_multi_urls(
            server.origin(),
            &[
                part1, part2, sz1, sz2, rar_main, rar_vol, zip_vol, zip_main, zip_num1, zip_num2,
                generic1, generic2, unrelated,
            ],
        )
        .await;
        let sources = nodes_list
            .iter()
            .map(|nodes| collect_pure_source(nodes, |_, _, _| Some(())))
            .collect();
        let merged = merge_batch_sources(sources);

        assert_eq!(merged.len(), 13);
        let mut grouped: Vec<(PackageId, String, Vec<String>)> = Vec::new();
        for source in merged {
            if let Some(existing) = grouped
                .iter_mut()
                .find(|(id, _, _)| *id == source.package_id)
            {
                assert_eq!(existing.1, source.package_display_name);
                existing
                    .2
                    .extend(source.candidates.into_iter().map(|c| c.item.path));
            } else {
                grouped.push((
                    source.package_id,
                    source.package_display_name,
                    source.candidates.into_iter().map(|c| c.item.path).collect(),
                ));
            }
        }
        assert_eq!(grouped.len(), 7);
        let summary: Vec<(&str, Vec<&str>)> = grouped
            .iter()
            .map(|(_, name, paths)| {
                let mut sorted: Vec<&str> = paths.iter().map(String::as_str).collect();
                sorted.sort_unstable();
                (name.as_str(), sorted)
            })
            .collect();

        assert_eq!(
            summary[0],
            (
                "Release",
                vec!["Release/Release.part01.rar", "Release/Release.part02.rar"]
            )
        );
        assert_eq!(
            summary[1],
            (
                "Backup",
                vec!["Backup/Backup.7z.001", "Backup/Backup.7z.002"]
            )
        );
        assert_eq!(
            summary[2],
            (
                "OldStyle",
                vec!["OldStyle/OldStyle.r00", "OldStyle/OldStyle.rar"]
            )
        );
        assert_eq!(
            summary[3],
            (
                "SplitZip",
                vec!["SplitZip/SplitZip.z01", "SplitZip/SplitZip.zip"]
            )
        );
        assert_eq!(
            summary[4],
            (
                "ZipParts",
                vec!["ZipParts/ZipParts.zip.001", "ZipParts/ZipParts.zip.002"]
            )
        );
        assert_eq!(
            summary[5],
            (
                "PlainSet",
                vec!["PlainSet/PlainSet.001", "PlainSet/PlainSet.002"]
            )
        );
        assert_eq!(summary[6], ("unrelated", vec!["unrelated/unrelated.mkv"]));

        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn merge_batch_sources_negative_guards_prevent_false_merges() {
        let mut builder = FakeMegaMultiServerBuilder::new();
        let movie_a = builder
            .add_folder(
                "Movie.A.2024",
                &[FakeMegaFolderFile::deterministic("movie_a.mkv", 128, 30)],
                201,
            )
            .unwrap();
        let movie_b = builder
            .add_folder(
                "Movie.B.2024",
                &[FakeMegaFolderFile::deterministic("movie_b.mkv", 128, 31)],
                202,
            )
            .unwrap();
        let season_1 = builder
            .add_folder(
                "Show.S01",
                &[FakeMegaFolderFile::deterministic("s01e01.mkv", 128, 32)],
                203,
            )
            .unwrap();
        let season_2 = builder
            .add_folder(
                "Show.S02",
                &[FakeMegaFolderFile::deterministic("s02e01.mkv", 128, 33)],
                204,
            )
            .unwrap();
        let ep_1 = builder.add_file("Show.S01E01.mkv", 128, 34).unwrap();
        let ep_2 = builder.add_file("Show.S01E02.mkv", 128, 35).unwrap();
        let same_part_a = builder
            .add_folder(
                "Movie.Alpha",
                &[FakeMegaFolderFile::deterministic(
                    "archive.part01.rar",
                    128,
                    36,
                )],
                205,
            )
            .unwrap();
        let same_part_b = builder
            .add_folder(
                "Movie.Beta",
                &[FakeMegaFolderFile::deterministic(
                    "archive.part01.rar",
                    128,
                    37,
                )],
                206,
            )
            .unwrap();
        let bare_rar_1 = builder.add_file("archive.rar", 128, 38).unwrap();
        let bare_rar_2 = builder.add_file("other.rar", 128, 39).unwrap();

        let server = builder.spawn(1).unwrap();
        let nodes_list = fetch_multi_urls(
            server.origin(),
            &[
                movie_a,
                movie_b,
                season_1,
                season_2,
                ep_1,
                ep_2,
                same_part_a,
                same_part_b,
                bare_rar_1,
                bare_rar_2,
            ],
        )
        .await;
        let sources = nodes_list
            .iter()
            .map(|nodes| collect_pure_source(nodes, |_, _, _| Some(())))
            .collect();
        let merged = merge_batch_sources(sources);

        let distinct_packages: BTreeSet<PackageId> =
            merged.iter().map(|source| source.package_id).collect();
        assert_eq!(distinct_packages.len(), 10);
        server.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn merge_batch_sources_and_deduplicate_handles_colliding_readme_across_split_folders() {
        let mut builder = FakeMegaMultiServerBuilder::new();
        let url_1 = builder
            .add_folder(
                "SplitRelease [part01-02]",
                &[
                    FakeMegaFolderFile::deterministic("SplitRelease.part01.rar", 128, 40),
                    FakeMegaFolderFile::deterministic("README.txt", 128, 41),
                    FakeMegaFolderFile::deterministic("proof.jpg", 256, 42),
                ],
                301,
            )
            .unwrap();
        let url_2 = builder
            .add_folder(
                "SplitRelease [part03-04]",
                &[
                    FakeMegaFolderFile::deterministic("SplitRelease.part03.rar", 128, 43),
                    FakeMegaFolderFile::deterministic("README.txt", 256, 44),
                    FakeMegaFolderFile::deterministic("proof.jpg", 256, 42),
                ],
                302,
            )
            .unwrap();

        let server = builder.spawn(1).unwrap();
        let nodes_list = fetch_multi_urls(server.origin(), &[url_1, url_2]).await;
        let sources = nodes_list
            .iter()
            .map(|nodes| collect_pure_source(nodes, |_, _, _| Some(())))
            .collect();
        let merged = merge_batch_sources(sources);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].package_id, merged[1].package_id);
        assert_eq!(merged[0].package_display_name, "SplitRelease");
        assert_eq!(merged[1].package_display_name, "SplitRelease");

        let deduped = deduplicate_and_rename_with_metadata(merged, |node| RemoteFileMetadata {
            size: node.size(),
            modified_at: Some(1_700_000_000),
            sparse_checksum: None,
        });
        assert_eq!(deduped.len(), 2);

        let mut paths: Vec<&str> = deduped
            .iter()
            .flat_map(|source| &source.candidates)
            .map(|candidate| candidate.item.path.as_str())
            .collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            vec![
                "SplitRelease/README (2).txt",
                "SplitRelease/README.txt",
                "SplitRelease/SplitRelease.part01.rar",
                "SplitRelease/SplitRelease.part03.rar",
                "SplitRelease/proof.jpg",
            ]
        );

        server.shutdown().await.unwrap();
    }
}
