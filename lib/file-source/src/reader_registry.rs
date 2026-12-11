//! Reader ownership is independent of the fingerprint used to discover a file.
//!
//! The ordered reader table owns the watchers. The fingerprint table is only a lookup index;
//! changing a fingerprint cannot move a reader in the scheduling order or replace its identity.

use std::{
    collections::{HashMap, HashSet},
    ops::Index,
};

use file_source_common::FileFingerprint;
use indexmap::{
    IndexMap,
    map::{Values, ValuesMut},
};

use crate::file_watcher::{FileIdentity, FileWatcher};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ReaderId(u64);

pub(crate) struct TrackedReader {
    fingerprint: FileFingerprint,
    watcher: FileWatcher,
}

#[derive(Default)]
pub(crate) struct ReaderRegistry {
    readers: IndexMap<ReaderId, TrackedReader>,
    by_fingerprint: HashMap<FileFingerprint, ReaderId>,
    retired: HashSet<ReaderId>,
    next_id: u64,
}

/// Per-discovery identity index for retired readers; the registry itself remains the owner.
#[derive(Default)]
pub(crate) struct RetiredIdentityIndex {
    by_identity: Option<HashMap<FileIdentity, Vec<ReaderId>>>,
    #[cfg(test)]
    visits: usize,
}

fn pair(reader: &TrackedReader) -> (&FileFingerprint, &FileWatcher) {
    (&reader.fingerprint, &reader.watcher)
}

fn pair_mut(reader: &mut TrackedReader) -> (&FileFingerprint, &mut FileWatcher) {
    (&reader.fingerprint, &mut reader.watcher)
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "Used as an `Iterator::filter` predicate, which takes `&&TrackedReader`."
)]
fn discoverable(reader: &&TrackedReader) -> bool {
    !reader.watcher.retired
}

fn discoverable_mut(reader: &&mut TrackedReader) -> bool {
    !reader.watcher.retired
}

pub(crate) type Iter<'a> = std::iter::Map<
    std::iter::Filter<Values<'a, ReaderId, TrackedReader>, fn(&&TrackedReader) -> bool>,
    fn(&'a TrackedReader) -> (&'a FileFingerprint, &'a FileWatcher),
>;
pub(crate) type IterMut<'a> = std::iter::Map<
    std::iter::Filter<ValuesMut<'a, ReaderId, TrackedReader>, fn(&&mut TrackedReader) -> bool>,
    fn(&'a mut TrackedReader) -> (&'a FileFingerprint, &'a mut FileWatcher),
>;

impl ReaderRegistry {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.readers.len()
    }

    pub(crate) fn reader_id(&self, fingerprint: &FileFingerprint) -> Option<ReaderId> {
        self.by_fingerprint.get(fingerprint).copied()
    }

    pub(crate) fn contains_key(&self, fingerprint: &FileFingerprint) -> bool {
        self.by_fingerprint.contains_key(fingerprint)
    }

    pub(crate) fn get(&self, fingerprint: &FileFingerprint) -> Option<&FileWatcher> {
        self.readers
            .get(self.by_fingerprint.get(fingerprint)?)
            .map(|reader| &reader.watcher)
    }

    pub(crate) fn get_mut(&mut self, fingerprint: &FileFingerprint) -> Option<&mut FileWatcher> {
        let id = self.reader_id(fingerprint)?;
        self.get_by_id_mut(id)
    }

    pub(crate) fn get_by_id_mut(&mut self, id: ReaderId) -> Option<&mut FileWatcher> {
        self.readers.get_mut(&id).map(|reader| &mut reader.watcher)
    }

    pub(crate) fn insert(&mut self, fingerprint: FileFingerprint, watcher: FileWatcher) {
        // Preserve the current discovery policy for duplicate fingerprints. Rotation will use
        // explicit reader lifecycle operations rather than treating this index as ownership.
        if let Some(old_id) = self.reader_id(&fingerprint) {
            let position = self
                .readers
                .get_index_of(&old_id)
                .expect("indexed reader exists");
            let id = self.allocate_reader_id();
            self.readers
                .replace_index(position, id)
                .expect("new reader identity is unique");
            let (_, previous) = self
                .readers
                .get_index_mut(position)
                .expect("replaced reader slot exists");
            let previous = std::mem::replace(
                previous,
                TrackedReader {
                    fingerprint,
                    watcher,
                },
            );
            self.retired.remove(&old_id);
            if self.by_fingerprint.get(&previous.fingerprint) == Some(&old_id) {
                self.by_fingerprint.remove(&previous.fingerprint);
            }
            self.by_fingerprint.insert(fingerprint, id);
            return;
        }

        let id = self.allocate_reader_id();
        self.readers.insert(
            id,
            TrackedReader {
                fingerprint,
                watcher,
            },
        );
        self.by_fingerprint.insert(fingerprint, id);
    }

    fn allocate_reader_id(&mut self) -> ReaderId {
        let id = ReaderId(self.next_id);
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("reader identity exhausted");
        id
    }

    pub(crate) fn rekey(&mut self, old: FileFingerprint, new: FileFingerprint) -> bool {
        if old == new {
            return self.contains_key(&old);
        }
        if self.contains_key(&new) {
            return false;
        }
        let Some(id) = self.by_fingerprint.remove(&old) else {
            return false;
        };
        self.readers
            .get_mut(&id)
            .expect("indexed reader exists")
            .fingerprint = new;
        self.by_fingerprint.insert(new, id);
        true
    }

    pub(crate) fn iter(&self) -> Iter<'_> {
        self.readers
            .values()
            .filter(discoverable as fn(&&TrackedReader) -> bool)
            .map(pair)
    }
    /// All opened readers, including displaced inodes, in their original scheduling order.
    pub(crate) fn reading_mut(
        &mut self,
    ) -> impl Iterator<Item = (&FileFingerprint, &mut FileWatcher)> {
        self.readers.values_mut().map(pair_mut)
    }

    #[cfg(test)]
    pub(crate) fn retired_ids(&self) -> Vec<ReaderId> {
        self.retired.iter().copied().collect()
    }

    /// Whether any reader is still draining a file it no longer owns a discovery key for.
    pub(crate) fn has_retired_identities(&self) -> bool {
        !self.retired.is_empty()
    }

    #[cfg(test)]
    fn retired_with_identity_and_visits(
        &self,
        index: &mut RetiredIdentityIndex,
        identity: FileIdentity,
    ) -> (Option<ReaderId>, usize) {
        index.lookup_with_visits(self, identity)
    }

    /// With oldest-first scheduling, a retired reader cannot bypass an earlier active reader,
    /// even during shutdown. Readers newer than the last pending retired inode are left alone.
    pub(crate) fn shutdown_readers_mut(
        &mut self,
        oldest_first: bool,
    ) -> impl Iterator<Item = (&FileFingerprint, &mut FileWatcher)> {
        let end = self
            .readers
            .values()
            .rposition(|reader| reader.watcher.retired && !reader.watcher.dead())
            .map_or(0, |index| index + 1);
        self.readers
            .values_mut()
            .take(end)
            .filter(move |reader| oldest_first || reader.watcher.retired)
            .map(pair_mut)
    }

    pub(crate) fn all_values(&self) -> impl Iterator<Item = &FileWatcher> {
        self.readers.values().map(|reader| &reader.watcher)
    }

    /// Release only the discovery key; ownership of the opened reader stays in this registry.
    pub(crate) fn retire(&mut self, fingerprint: FileFingerprint) -> bool {
        let Some(id) = self.by_fingerprint.remove(&fingerprint) else {
            return false;
        };
        let watcher = &mut self
            .readers
            .get_mut(&id)
            .expect("indexed reader exists")
            .watcher;
        watcher.retired = true;
        watcher.mark_found();
        watcher.mark_ready_to_read();
        self.retired.insert(id);
        true
    }

    pub(crate) fn restore_retired(
        &mut self,
        id: ReaderId,
        fingerprint: Option<FileFingerprint>,
    ) -> bool {
        if !self.retired.contains(&id) {
            return false;
        }
        let Some(reader) = self.readers.get(&id) else {
            return false;
        };
        let fingerprint = fingerprint.unwrap_or(reader.fingerprint);
        if self.by_fingerprint.contains_key(&fingerprint) {
            return false;
        }

        self.retired.remove(&id);
        let reader = self
            .readers
            .get_mut(&id)
            .expect("checked reader exists before restoring");
        reader.fingerprint = fingerprint;
        reader.watcher.retired = false;
        reader.watcher.set_file_findable(true);
        self.by_fingerprint.insert(fingerprint, id);
        true
    }
    #[cfg(test)]
    pub(crate) fn keys(&self) -> impl Iterator<Item = &FileFingerprint> {
        self.iter().map(|(fingerprint, _)| fingerprint)
    }
    pub(crate) fn values(&self) -> impl Iterator<Item = &FileWatcher> {
        self.iter().map(|(_, watcher)| watcher)
    }
    #[cfg(test)]
    pub(crate) fn values_mut(&mut self) -> impl Iterator<Item = &mut FileWatcher> {
        self.readers
            .values_mut()
            .filter(discoverable_mut)
            .map(|reader| &mut reader.watcher)
    }

    pub(crate) fn retain(
        &mut self,
        mut keep: impl FnMut(&FileFingerprint, &mut FileWatcher) -> bool,
    ) {
        let by_fingerprint = &mut self.by_fingerprint;
        let retired = &mut self.retired;
        self.readers.retain(|id, reader| {
            if keep(&reader.fingerprint, &mut reader.watcher) {
                true
            } else {
                retired.remove(id);
                if by_fingerprint.get(&reader.fingerprint) == Some(id) {
                    by_fingerprint.remove(&reader.fingerprint);
                }
                false
            }
        });
    }
}

impl RetiredIdentityIndex {
    fn build(&mut self, registry: &ReaderRegistry) {
        let mut entries: HashMap<FileIdentity, Vec<ReaderId>> = HashMap::new();
        for &id in &registry.retired {
            #[cfg(test)]
            {
                self.visits += 1;
            }
            let Some(identity) = registry
                .readers
                .get(&id)
                .and_then(|reader| reader.watcher.identity())
            else {
                continue;
            };
            entries.entry(identity).or_default().push(id);
        }
        self.by_identity = Some(entries);
    }

    /// The oldest retired reader (by registry position) still draining the file at `identity`.
    ///
    /// Within one discovery pass a retired reader is reactivated only through
    /// `reactivate_at_path_if_same_identity`, so it cannot gain a new identity and the snapshot has
    /// no false misses; every hit is still checked against the live watcher.
    pub(crate) fn find(
        &mut self,
        registry: &ReaderRegistry,
        identity: FileIdentity,
    ) -> Option<ReaderId> {
        if self.by_identity.is_none() {
            self.build(registry);
        }

        let by_identity = self.by_identity.as_mut().expect("index was built");
        let mut bucket = by_identity.remove(&identity)?;
        #[cfg(test)]
        let mut visits = 0;
        let mut oldest: Option<(usize, ReaderId)> = None;
        bucket.retain(|id| {
            #[cfg(test)]
            {
                visits += 1;
            }
            if !registry.retired.contains(id) {
                return false;
            }
            let Some(position) = registry.readers.get_index_of(id) else {
                return false;
            };
            let Some(reader) = registry.readers.get(id) else {
                return false;
            };
            if reader.watcher.identity() != Some(identity) {
                return false;
            }
            if oldest.is_none_or(|(oldest_position, _)| position < oldest_position) {
                oldest = Some((position, *id));
            }
            true
        });
        if !bucket.is_empty() {
            by_identity.insert(identity, bucket);
        }
        #[cfg(test)]
        {
            self.visits += visits;
        }
        oldest.map(|(_, id)| id)
    }

    /// Add readers retired after the lazy snapshot was built.
    pub(crate) fn retire(
        &mut self,
        registry: &mut ReaderRegistry,
        fingerprint: FileFingerprint,
    ) -> bool {
        let id = registry.reader_id(&fingerprint);
        if !registry.retire(fingerprint) {
            return false;
        }
        if let (Some(by_identity), Some(id)) = (&mut self.by_identity, id)
            && let Some(identity) = registry
                .readers
                .get(&id)
                .and_then(|reader| reader.watcher.identity())
        {
            by_identity.entry(identity).or_default().push(id);
        }
        true
    }

    #[cfg(test)]
    fn lookup_with_visits(
        &mut self,
        registry: &ReaderRegistry,
        identity: FileIdentity,
    ) -> (Option<ReaderId>, usize) {
        let visits_before = self.visits;
        let reader = self.find(registry, identity);
        (reader, self.visits - visits_before)
    }
}

impl<'a> IntoIterator for &'a ReaderRegistry {
    type Item = (&'a FileFingerprint, &'a FileWatcher);
    type IntoIter = Iter<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut ReaderRegistry {
    type Item = (&'a FileFingerprint, &'a mut FileWatcher);
    type IntoIter = IterMut<'a>;
    fn into_iter(self) -> Self::IntoIter {
        self.readers
            .values_mut()
            .filter(discoverable_mut as fn(&&mut TrackedReader) -> bool)
            .map(pair_mut)
    }
}

impl Index<&FileFingerprint> for ReaderRegistry {
    type Output = FileWatcher;
    fn index(&self, fingerprint: &FileFingerprint) -> &Self::Output {
        self.get(fingerprint).expect("fingerprint is tracked")
    }
}

#[cfg(test)]
impl<const N: usize> From<[(FileFingerprint, FileWatcher); N]> for ReaderRegistry {
    fn from(readers: [(FileFingerprint, FileWatcher); N]) -> Self {
        let mut registry = Self::default();
        for (fingerprint, watcher) in readers {
            registry.insert(fingerprint, watcher);
        }
        registry
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use bytes::Bytes;
    use file_source_common::ReadFrom;

    use super::*;

    fn linear_retired_with_identity(
        registry: &ReaderRegistry,
        identity: FileIdentity,
    ) -> Option<ReaderId> {
        registry
            .retired
            .iter()
            .filter_map(|id| {
                let position = registry.readers.get_index_of(id)?;
                let reader = registry.readers.get(id)?;
                (reader.watcher.identity() == Some(identity)).then_some((position, *id))
            })
            .min_by_key(|(position, _)| *position)
            .map(|(_, id)| id)
    }

    #[tokio::test]
    async fn retired_identity_index_survives_aliases_and_partial_removal() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        let archive = directory.path().join("archive.log");
        std::fs::write(&path, b"header\n").unwrap();
        let mut registry = ReaderRegistry::new();
        let mut ids = Vec::new();
        let key = FileFingerprint::FirstLinesChecksum(1);
        for _ in 0..2 {
            let watcher = FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            registry.insert(key, watcher);
            ids.push(registry.reader_id(&key).unwrap());
            assert!(registry.retire(key));
        }
        std::fs::rename(&path, &archive).unwrap();
        let identity = crate::file_watcher::path_identity(&archive).await.unwrap();
        let mut index = RetiredIdentityIndex::default();
        assert_eq!(
            index.find(&registry, identity),
            linear_retired_with_identity(&registry, identity)
        );
        assert!(ids.contains(&index.find(&registry, identity).unwrap()));
        // Identical content at the original path is not the archived inode.
        std::fs::write(&path, b"header\n").unwrap();
        let replacement = crate::file_watcher::path_identity(&path).await.unwrap();
        assert_eq!(index.find(&registry, replacement), None);
        registry.get_by_id_mut(ids[0]).unwrap().set_dead();
        registry.retain(|_, watcher| !watcher.dead());
        assert_eq!(index.find(&registry, identity), Some(ids[1]));
        registry.retain(|_, _| false);
        assert_eq!(index.find(&registry, identity), None);
        assert!(!registry.has_retired_identities());
    }

    #[tokio::test]
    async fn retired_identity_index_visits_each_distinct_identity_once_per_lookup() {
        let directory = tempfile::tempdir().unwrap();
        let mut registry = ReaderRegistry::new();
        let mut retired_readers = Vec::new();
        for index in 0..64 {
            let path = directory.path().join(format!("{index}.log"));
            std::fs::write(&path, format!("header {index}\n")).unwrap();
            let key = FileFingerprint::FirstLinesChecksum(index);
            let watcher = FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
            .await
            .unwrap();
            registry.insert(key, watcher);
            let id = registry.reader_id(&key).unwrap();
            assert!(registry.retire(key));
            let identity = crate::file_watcher::path_identity(&path).await.unwrap();
            retired_readers.push((id, identity));
        }

        let mut index = RetiredIdentityIndex::default();
        let mut visits = 0;
        for &(reader_id, identity) in &retired_readers {
            let (found, lookup_visits) =
                registry.retired_with_identity_and_visits(&mut index, identity);
            assert_eq!(found, Some(reader_id));
            assert_eq!(found, linear_retired_with_identity(&registry, identity));
            visits += lookup_visits;
        }
        assert!(
            visits <= 64 + 64,
            "one retired-reader index build plus one visit per distinct identity expected, got {visits} visits"
        );

        // Restored readers leave stale entries that are discarded lazily in their own buckets.
        for &(reader_id, _) in &retired_readers[..63] {
            assert!(registry.restore_retired(reader_id, None));
        }
        let (reader_id, identity) = retired_readers[63];
        let (found, lookup_visits) =
            registry.retired_with_identity_and_visits(&mut index, identity);
        assert_eq!(found, Some(reader_id));
        assert_eq!(lookup_visits, 1);
    }

    #[tokio::test]
    async fn retired_identity_index_tracks_registry_lifecycle_and_identity_changes() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.log");
        let second = directory.path().join("second.log");
        let third = directory.path().join("third.log");
        std::fs::write(&first, b"first\n").unwrap();
        std::fs::write(&second, b"second\n").unwrap();
        std::fs::write(&third, b"third\n").unwrap();
        let make = |path: PathBuf| {
            FileWatcher::new(
                path,
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
        };

        let older_key = FileFingerprint::FirstLinesChecksum(1);
        let newer_key = FileFingerprint::FirstLinesChecksum(2);
        let active_key = FileFingerprint::FirstLinesChecksum(3);
        let mut registry = ReaderRegistry::new();
        registry.insert(older_key, make(first.clone()).await.unwrap());
        let older_id = registry.reader_id(&older_key).unwrap();
        registry.insert(newer_key, make(first.clone()).await.unwrap());
        let newer_id = registry.reader_id(&newer_key).unwrap();
        assert!(registry.retire(newer_key));

        let first_identity = crate::file_watcher::path_identity(&first).await.unwrap();
        let second_identity = crate::file_watcher::path_identity(&second).await.unwrap();
        let third_identity = crate::file_watcher::path_identity(&third).await.unwrap();
        let mut index = RetiredIdentityIndex::default();
        assert_eq!(index.find(&registry, first_identity), Some(newer_id));
        assert_eq!(
            index.find(&registry, first_identity),
            linear_retired_with_identity(&registry, first_identity)
        );

        // A later retirement can still be older in registry order than the existing bucket entry.
        assert!(index.retire(&mut registry, older_key));
        assert_eq!(index.find(&registry, first_identity), Some(older_id));
        assert_eq!(
            index.find(&registry, first_identity),
            linear_retired_with_identity(&registry, first_identity)
        );

        assert!(registry.restore_retired(older_id, None));
        assert_eq!(index.find(&registry, first_identity), Some(newer_id));
        assert!(index.retire(&mut registry, older_key));
        assert_eq!(index.find(&registry, first_identity), Some(older_id));
        assert!(registry.restore_retired(older_id, None));
        assert_eq!(index.find(&registry, first_identity), Some(newer_id));
        assert_eq!(
            index.find(&registry, first_identity),
            linear_retired_with_identity(&registry, first_identity)
        );

        registry.insert(active_key, make(second.clone()).await.unwrap());
        let active_id = registry.reader_id(&active_key).unwrap();
        assert!(index.retire(&mut registry, active_key));
        assert_eq!(index.find(&registry, second_identity), Some(active_id));
        assert_eq!(
            index.find(&registry, second_identity),
            linear_retired_with_identity(&registry, second_identity)
        );

        // Replacing a restored reader leaves a stale entry that the next lookup discards.
        assert!(registry.restore_retired(active_id, None));
        registry.insert(active_key, make(second.clone()).await.unwrap());
        let replacement_id = registry.reader_id(&active_key).unwrap();
        assert_ne!(replacement_id, active_id);
        assert_eq!(index.find(&registry, second_identity), None);
        assert_eq!(
            index.find(&registry, second_identity),
            linear_retired_with_identity(&registry, second_identity)
        );
        assert!(index.retire(&mut registry, active_key));
        assert_eq!(index.find(&registry, second_identity), Some(replacement_id));
        assert_eq!(
            index.find(&registry, second_identity),
            linear_retired_with_identity(&registry, second_identity)
        );

        // A fresh pass index picks up identities changed since the preceding pass.
        registry
            .get_by_id_mut(newer_id)
            .unwrap()
            .update_path(third.clone())
            .await
            .unwrap();
        let mut index = RetiredIdentityIndex::default();
        assert_eq!(index.find(&registry, first_identity), None);
        assert_eq!(index.find(&registry, third_identity), Some(newer_id));
        assert_eq!(
            index.find(&registry, third_identity),
            linear_retired_with_identity(&registry, third_identity)
        );

        registry.retain(|_, watcher| watcher.path != third);
        assert_eq!(index.find(&registry, third_identity), None);
        assert_eq!(index.find(&registry, second_identity), Some(replacement_id));
        assert_eq!(
            index.find(&registry, second_identity),
            linear_retired_with_identity(&registry, second_identity)
        );
    }

    /// Review finding: `insert` displaces the reader holding a fingerprint, and a rotation whose
    /// replacement reuses the first line arrives at exactly that -- a new reader inserted over a
    /// retired one. Leaving the displaced id behind in `retired` made the next lookup resolve an id
    /// no longer in the table, where `get_by_id_mut` panics.
    #[tokio::test]
    async fn displacing_a_retired_reader_forgets_it_everywhere() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"header\n").unwrap();
        let key = FileFingerprint::FirstLinesChecksum(1);
        let make = || {
            FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
        };

        let mut registry = ReaderRegistry::new();
        registry.insert(key, make().await.unwrap());
        let displaced = registry.reader_id(&key).unwrap();
        assert!(registry.retire(key));

        // Rotation: the retired reader keeps the archived inode, and the replacement -- hashing the
        // same, as a shared header does -- is installed at the original path.
        let archive = directory.path().join("app.log.1");
        std::fs::rename(&path, &archive).unwrap();
        std::fs::write(&path, b"header\n").unwrap();
        registry.insert(key, make().await.unwrap());

        // Retiring released the fingerprint, so the new reader does not displace the retired one:
        // it is still draining its own inode and must stay.
        assert!(
            registry.get_by_id_mut(displaced).is_some(),
            "a retired reader must keep draining, not be displaced by the replacement"
        );
        assert!(
            registry.retired_ids().contains(&displaced),
            "and must stay in the retired set while it drains"
        );
        // The archived inode still resolves to its own reader, and the replacement at the original
        // path does not: the two are separate files that merely hash alike.
        let archived = crate::file_watcher::path_identity(&archive).await.unwrap();
        let mut index = RetiredIdentityIndex::default();
        assert_eq!(index.find(&registry, archived), Some(displaced));
        let replacement = crate::file_watcher::path_identity(&path).await.unwrap();
        assert_eq!(
            index.find(&registry, replacement),
            None,
            "the live replacement is not a retired reader"
        );
    }

    #[tokio::test]
    async fn replacing_a_reader_does_not_reuse_its_identity() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("app.log");
        std::fs::write(&path, b"line\n").unwrap();
        let make = || {
            FileWatcher::new(
                path.clone(),
                ReadFrom::Beginning,
                None,
                1024,
                Bytes::from_static(b"\n"),
                false,
            )
        };
        let first = FileFingerprint::FirstLinesChecksum(1);
        let second = FileFingerprint::FirstLinesChecksum(2);
        let third = FileFingerprint::FirstLinesChecksum(3);
        let mut registry = ReaderRegistry::new();
        registry.insert(first, make().await.unwrap());
        registry.insert(second, make().await.unwrap());
        registry.insert(third, make().await.unwrap());
        let retired_id = registry.reader_id(&first).unwrap();
        let second_id = registry.reader_id(&second).unwrap();
        let third_id = registry.reader_id(&third).unwrap();
        let second_position = registry.readers.get_index_of(&second_id).unwrap();
        let third_position = registry.readers.get_index_of(&third_id).unwrap();
        registry.insert(first, make().await.unwrap());
        let replacement_id = registry.reader_id(&first).unwrap();
        assert_ne!(replacement_id, retired_id);
        assert_eq!(registry.readers.get_index_of(&replacement_id), Some(0));
        assert!(registry.get_by_id_mut(retired_id).is_none());
        assert_eq!(registry.reader_id(&second), Some(second_id));
        assert_eq!(
            registry.readers.get_index_of(&second_id),
            Some(second_position)
        );
        assert_eq!(registry.reader_id(&third), Some(third_id));
        assert_eq!(
            registry.readers.get_index_of(&third_id),
            Some(third_position)
        );
        assert_eq!(
            registry.keys().copied().collect::<Vec<_>>(),
            vec![first, second, third]
        );
        assert!(!registry.rekey(first, second));
        assert_eq!(registry.reader_id(&second), Some(second_id));
        registry.retain(|fingerprint, _| *fingerprint == second);
        assert_eq!(registry.reader_id(&first), None);
        assert_eq!(registry.len(), 1);

        // Rotation releases the lookup key without releasing the opened reader. Removing the
        // retired generation afterwards must not remove its replacement's identical key.
        assert!(registry.retire(second));
        registry.insert(second, make().await.unwrap());
        let replacement_id = registry.reader_id(&second).unwrap();
        assert_ne!(replacement_id, second_id);
        assert_eq!(registry.len(), 2);
        assert_eq!(registry.iter().count(), 1);
        assert_eq!(registry.reading_mut().count(), 2);
        registry.get_by_id_mut(second_id).unwrap().set_dead();
        registry.retain(|_, watcher| !watcher.dead());
        assert_eq!(registry.reader_id(&second), Some(replacement_id));
        assert_eq!(registry.retired_ids(), Vec::<ReaderId>::new());
    }
}
