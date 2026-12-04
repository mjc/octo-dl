use std::collections::BTreeMap;

use super::resume_validation::CURRENT_RESUME_SIDECAR_VERSION;
use super::sidecar_store::{ResumeSidecar, VerifiedChunks};
use super::sidecar_writer::SidecarGeneration;

#[derive(Debug)]
pub(super) struct ResumeTracker {
    file_size: u64,
    expected_condensed_mac: [u8; 8],
    chunk_count: usize,
    verified: BTreeMap<u32, [u8; 16]>,
    next_generation: u64,
}

impl ResumeTracker {
    pub(super) fn new(
        file_size: u64,
        expected_condensed_mac: [u8; 8],
        chunk_macs: Vec<Option<[u8; 16]>>,
    ) -> Self {
        let chunk_count = chunk_macs.len();
        let mut verified = BTreeMap::new();
        for (position, mac) in chunk_macs.into_iter().enumerate() {
            let Some(mac) = mac else {
                continue;
            };
            let index = u32::try_from(position).expect("verified chunk index fits in u32");
            verified.insert(index, mac);
        }
        Self {
            file_size,
            expected_condensed_mac,
            chunk_count,
            verified,
            next_generation: 0,
        }
    }

    pub(super) fn mark_verified(&mut self, index: u32, mac: [u8; 16]) -> bool {
        if (index as usize) >= self.chunk_count {
            return false;
        }
        if self.verified.get(&index) == Some(&mac) {
            return false;
        }
        self.verified.insert(index, mac);
        true
    }

    pub(super) const fn next_generation(&mut self) -> SidecarGeneration {
        self.next_generation = self.next_generation.saturating_add(1);
        SidecarGeneration::new(self.next_generation)
    }

    pub(super) const fn current_generation(&self) -> SidecarGeneration {
        SidecarGeneration::new(self.next_generation)
    }

    pub(super) fn snapshot(&self) -> ResumeSidecar {
        ResumeSidecar {
            version: CURRENT_RESUME_SIDECAR_VERSION,
            file_size: self.file_size,
            expected_condensed_mac: self.expected_condensed_mac,
            verified_chunks: VerifiedChunks::from_map(&self.verified),
            part_fingerprint: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::sidecar_store::{VerifiedChunkRecord, VerifiedChunks};
    use super::ResumeTracker;
    use proptest::prelude::*;

    fn expected_verified_chunks(chunk_macs: &[Option<[u8; 16]>]) -> VerifiedChunks {
        chunk_macs
            .iter()
            .enumerate()
            .filter_map(|(index, mac)| {
                mac.map(|mac| VerifiedChunkRecord {
                    index: u32::try_from(index).unwrap(),
                    mac,
                })
            })
            .collect()
    }

    proptest! {
        #[test]
        fn resume_tracker_snapshot_matches_latest_verified_state(
            initial in proptest::collection::vec(proptest::option::of(any::<[u8; 16]>()), 0..16),
            updates in proptest::collection::vec((0usize..32, any::<[u8; 16]>()), 0..32),
        ) {
            let mut tracker = ResumeTracker::new(300_000, [9_u8; 8], initial.clone());
            let mut expected = initial;

            for (raw_index, mac) in updates {
                let changed = expected.get_mut(raw_index).is_some_and(|slot| {
                    let changed = slot.as_ref() != Some(&mac);
                    if changed {
                        *slot = Some(mac);
                    }
                    changed
                });
                prop_assert_eq!(tracker.mark_verified(u32::try_from(raw_index).unwrap(), mac), changed);
            }

            let snapshot = tracker.snapshot();
            prop_assert_eq!(snapshot.file_size, 300_000);
            prop_assert_eq!(snapshot.expected_condensed_mac, [9_u8; 8]);
            prop_assert_eq!(snapshot.verified_chunks, expected_verified_chunks(&expected));
        }
    }

    #[test]
    fn resume_tracker_rejects_out_of_range_chunk_indexes() {
        let mut tracker = ResumeTracker::new(300_000, [9_u8; 8], vec![None; 2]);

        assert!(!tracker.mark_verified(5, [1_u8; 16]));
        assert!(tracker.snapshot().verified_chunks.is_empty());
    }
}
