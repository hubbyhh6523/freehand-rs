//! Bounded in-memory snapshots for explicit, session-local archive reads.
//! A snapshot denotes exactly the captured bytes, not the current file at a path.
//! Contents and identifiers are never persisted by this module.

use ring::rand::{SecureRandom, SystemRandom};
use std::collections::VecDeque;
use std::fmt::Write as _;

const MAX_SNAPSHOT_BYTES: usize = 4_000_000;
const MAX_TOTAL_BYTES: usize = 8_000_000;
const MAX_SNAPSHOTS: usize = 16;
pub(crate) const MAX_READ_BYTES: usize = 16_384;

struct Snapshot {
    id: String,
    data: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct Snapshots {
    entries: VecDeque<Snapshot>,
    bytes: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SnapshotError {
    TooLarge,
    RandomUnavailable,
    NotFound,
    InvalidRange,
}

pub(crate) struct Page<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) next_offset: usize,
    pub(crate) eof: bool,
}

impl Snapshots {
    /// A new random identity names a copy of the given bytes only. The caller
    /// must not infer that an externally writable source was atomic or stable.
    pub(crate) fn insert(&mut self, data: Vec<u8>) -> Result<String, SnapshotError> {
        if data.len() > MAX_SNAPSHOT_BYTES {
            return Err(SnapshotError::TooLarge);
        }
        let mut id_bytes = [0u8; 16];
        SystemRandom::new()
            .fill(&mut id_bytes)
            .map_err(|_| SnapshotError::RandomUnavailable)?;
        let mut id = String::with_capacity(32);
        for byte in id_bytes {
            // Writing to a String is infallible; keep failures non-panicking.
            write!(&mut id, "{byte:02x}").map_err(|_| SnapshotError::RandomUnavailable)?;
        }
        // A collision must not silently alias two captures.
        if self.entries.iter().any(|entry| entry.id == id) {
            return Err(SnapshotError::RandomUnavailable);
        }
        while self.entries.len() >= MAX_SNAPSHOTS || self.bytes + data.len() > MAX_TOTAL_BYTES {
            if let Some(old) = self.entries.pop_front() {
                self.bytes -= old.data.len();
            }
        }
        self.bytes += data.len();
        self.entries.push_back(Snapshot {
            id: id.clone(),
            data,
        });
        Ok(id)
    }

    pub(crate) fn read(
        &self,
        id: &str,
        offset: usize,
        length: usize,
    ) -> Result<Page<'_>, SnapshotError> {
        if length == 0 || length > MAX_READ_BYTES {
            return Err(SnapshotError::InvalidRange);
        }
        let snapshot = self
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .ok_or(SnapshotError::NotFound)?;
        if offset > snapshot.data.len() {
            return Err(SnapshotError::InvalidRange);
        }
        let end = offset.saturating_add(length).min(snapshot.data.len());
        Ok(Page {
            data: &snapshot.data[offset..end],
            next_offset: end,
            eof: end == snapshot.data.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_cover_exact_bytes_and_enforce_limits() {
        let mut store = Snapshots::default();
        let id = store.insert(vec![0, 255, 1]).unwrap();
        assert_eq!(id.len(), 32);
        let first = store.read(&id, 0, 2).unwrap();
        assert_eq!(first.data, &[0, 255]);
        assert_eq!(first.next_offset, 2);
        assert!(!first.eof);
        let last = store.read(&id, 2, 2).unwrap();
        assert_eq!(last.data, &[1]);
        assert!(last.eof);
        assert!(store.read(&id, 3, 1).unwrap().eof);
        assert!(matches!(
            store.read(&id, 4, 1),
            Err(SnapshotError::InvalidRange)
        ));
        assert!(matches!(
            store.read(&id, 0, 0),
            Err(SnapshotError::InvalidRange)
        ));
        assert!(matches!(
            store.read(&id, 0, MAX_READ_BYTES + 1),
            Err(SnapshotError::InvalidRange)
        ));
        assert!(matches!(
            store.read("missing", 0, 1),
            Err(SnapshotError::NotFound)
        ));
    }

    #[test]
    fn ids_are_scoped_and_old_entries_are_evicted() {
        let mut store = Snapshots::default();
        let first = store.insert(b"first".to_vec()).unwrap();
        let second = store.insert(b"second".to_vec()).unwrap();
        assert_ne!(first, second);
        for _ in 0..MAX_SNAPSHOTS {
            store.insert(Vec::new()).unwrap();
        }
        assert!(matches!(
            store.read(&first, 0, 1),
            Err(SnapshotError::NotFound)
        ));
        assert!(matches!(
            Snapshots::default().read(&second, 0, 1),
            Err(SnapshotError::NotFound)
        ));
        assert!(matches!(
            store.insert(vec![0; MAX_SNAPSHOT_BYTES + 1]),
            Err(SnapshotError::TooLarge)
        ));
    }
}
