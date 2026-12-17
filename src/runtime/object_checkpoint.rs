// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use super::{
    object_shard_hash, shard_budget, shard_index, ObjectCache, ObjectShard, ShardedObjectCache,
};
use crate::{CacheError, CacheKey};
use ahash::AHashSet;
use std::borrow::Cow;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"MXOBJ001";
const SHARDED_MAGIC: &[u8; 8] = b"MXSHO001";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct UnpublishedFile(Option<PathBuf>);

impl Drop for UnpublishedFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn publish_checkpoint(path: &Path, bytes: &[u8]) -> Result<(), CacheError> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let (temporary, mut output) = loop {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(
            ".matrixcache-object-{}-{sequence}.tmp",
            std::process::id()
        ));
        match options.open(&temporary) {
            Ok(output) => break (temporary, output),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    };
    let mut cleanup = UnpublishedFile(Some(temporary));
    let result = output.write_all(bytes).and_then(|()| output.sync_all());
    // Windows requires the temporary file to be closed before it can be renamed.
    drop(output);
    result?;
    fs::rename(cleanup.0.as_ref().expect("unpublished file"), path)?;
    cleanup.0 = None;
    #[cfg(unix)]
    crate::sync_parent_dir(path)?;
    Ok(())
}

fn invalid() -> CacheError {
    CacheError::CorruptBlock("invalid object checkpoint".into())
}

fn take<'a>(source: &mut &'a [u8], length: usize) -> Result<&'a [u8], CacheError> {
    let (value, remainder) = source.split_at_checked(length).ok_or_else(invalid)?;
    *source = remainder;
    Ok(value)
}

fn read_u64(source: &mut &[u8]) -> Result<u64, CacheError> {
    Ok(u64::from_le_bytes(take(source, 8)?.try_into().unwrap()))
}

fn write_field(output: &mut Vec<u8>, field: &[u8]) -> Result<(), CacheError> {
    let length = u32::try_from(field.len()).map_err(|_| CacheError::CapacityExceeded)?;
    output.extend_from_slice(&length.to_le_bytes());
    output.extend_from_slice(field);
    Ok(())
}

fn read_field<'a>(source: &mut &'a [u8]) -> Result<&'a [u8], CacheError> {
    let length = u32::from_le_bytes(take(source, 4)?.try_into().unwrap()) as usize;
    take(source, length)
}

fn read_string<'a>(source: &mut &'a [u8]) -> Result<&'a str, CacheError> {
    std::str::from_utf8(read_field(source)?).map_err(|_| invalid())
}

fn remaining(deadline_ms: u64) -> Result<Option<Duration>, CacheError> {
    if deadline_ms == 0 {
        return Ok(None);
    }
    let deadline = UNIX_EPOCH
        .checked_add(Duration::from_millis(deadline_ms))
        .ok_or_else(invalid)?;
    Ok(Some(
        deadline
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    ))
}

fn append_checksum(output: &mut Vec<u8>) {
    let checksum = crc32c::crc32c(output);
    output.extend_from_slice(&checksum.to_le_bytes());
}

fn checked_body<'a>(checkpoint: &'a [u8], magic: &[u8; 8]) -> Result<&'a [u8], CacheError> {
    let body_len = checkpoint.len().checked_sub(4).ok_or_else(invalid)?;
    let (body, checksum) = checkpoint.split_at(body_len);
    if crc32c::crc32c(body) != u32::from_le_bytes(checksum.try_into().unwrap()) {
        return Err(invalid());
    }
    body.strip_prefix(magic).ok_or_else(invalid)
}

impl<T> ObjectCache<T> {
    /// Saves a checkpoint by syncing a temporary file and atomically replacing the destination.
    ///
    /// The parent directory must exist. On Unix the directory is synced after
    /// replacement. A directory-sync error can occur after the replacement is visible.
    pub fn save_checkpoint(
        &self,
        path: &Path,
        encode: impl FnMut(&T) -> Result<Vec<u8>, CacheError>,
    ) -> Result<(), CacheError> {
        publish_checkpoint(path, &self.checkpoint(encode)?)
    }

    /// Opens a saved checkpoint and restores objects within the supplied limits.
    pub fn open_checkpoint(
        max_entries: NonZeroUsize,
        max_bytes: NonZeroUsize,
        path: &Path,
        decode: impl FnMut(&[u8]) -> Result<T, CacheError>,
    ) -> Result<Self, CacheError> {
        Self::from_checkpoint(max_entries, max_bytes, &fs::read(path)?, decode)
    }

    /// Encodes a checksummed snapshot of live objects in eviction order.
    ///
    /// The codec runs outside the cache lock. The caller owns publication and
    /// durability of the resulting bytes. Expirations use wall-clock milliseconds
    /// in the checkpoint so time spent offline counts toward expiry.
    pub fn checkpoint(
        &self,
        mut encode: impl FnMut(&T) -> Result<Vec<u8>, CacheError>,
    ) -> Result<Vec<u8>, CacheError> {
        let state = self.state.read().expect("object cache poisoned");
        let now = Instant::now();
        let wall = SystemTime::now();
        let objects: Vec<_> = state
            .order
            .iter()
            .filter_map(|key| {
                let (key, entry) = state.entries.get_key_value(key).expect("ordered object");
                (!entry.expired(now)).then(|| {
                    (
                        Arc::clone(key),
                        Arc::clone(&entry.object),
                        entry.bytes,
                        entry.expires,
                    )
                })
            })
            .collect();
        drop(state);

        let mut output = MAGIC.to_vec();
        for (key, object, bytes, expires) in objects {
            let deadline_ms = match expires {
                None => 0,
                Some(expiry) => {
                    let deadline = wall
                        .checked_add(expiry.duration_since(now))
                        .ok_or_else(invalid)?;
                    let since_epoch = deadline.duration_since(UNIX_EPOCH).map_err(|_| invalid())?;
                    u64::try_from(since_epoch.as_millis()).map_err(|_| invalid())?
                }
            };
            output.extend_from_slice(&key.shard_id.to_le_bytes());
            write_field(&mut output, key.record_key.as_bytes())?;
            write_field(&mut output, key.namespace.as_bytes())?;
            write_field(&mut output, key.selector.as_bytes())?;
            output.extend_from_slice(&(bytes as u64).to_le_bytes());
            output.extend_from_slice(&deadline_ms.to_le_bytes());
            write_field(&mut output, &encode(&object)?)?;
        }
        append_checksum(&mut output);
        Ok(output)
    }

    /// Restores live objects into a new cache with the supplied resident limits.
    ///
    /// Expired entries are skipped. An invalid checkpoint, codec error or
    /// insufficient capacity returns an error instead of a partial cache.
    pub fn from_checkpoint(
        max_entries: NonZeroUsize,
        max_bytes: NonZeroUsize,
        checkpoint: &[u8],
        mut decode: impl FnMut(&[u8]) -> Result<T, CacheError>,
    ) -> Result<Self, CacheError> {
        let mut body = checked_body(checkpoint, MAGIC)?;
        let cache = Self::new(max_entries, max_bytes);
        let mut seen = AHashSet::new();
        let mut count = 0;
        let mut charged = 0;
        while !body.is_empty() {
            let shard_id = read_u64(&mut body)?;
            let record_key = read_string(&mut body)?;
            let namespace = read_string(&mut body)?;
            let selector = read_string(&mut body)?;
            if !seen.insert((shard_id, record_key, namespace, selector)) {
                return Err(invalid());
            }
            let bytes = usize::try_from(read_u64(&mut body)?)
                .ok()
                .and_then(NonZeroUsize::new)
                .ok_or_else(invalid)?;
            let deadline_ms = read_u64(&mut body)?;
            let payload = read_field(&mut body)?;
            if remaining(deadline_ms)? == Some(Duration::ZERO) {
                continue;
            }
            let object = decode(payload)?;
            let ttl = remaining(deadline_ms)?;
            if ttl == Some(Duration::ZERO) {
                continue;
            }
            count += 1;
            if count > max_entries.get() || bytes.get() > max_bytes.get() - charged {
                return Err(CacheError::CapacityExceeded);
            }
            charged += bytes.get();
            let key = CacheKey {
                shard_id,
                record_key: Arc::from(record_key),
                namespace: Cow::Owned(namespace.to_owned()),
                selector: Cow::Owned(selector.to_owned()),
            };
            cache
                .insert(key, Arc::new(object), bytes, ttl)
                .map_err(|(reason, _)| CacheError::InvalidConfig(reason.to_string()))?;
        }
        Ok(cache)
    }
}

impl<T> ShardedObjectCache<T> {
    /// Saves a checkpoint using the publication guarantees of [`ObjectCache::save_checkpoint`].
    pub fn save_checkpoint(
        &self,
        path: &Path,
        encode: impl FnMut(&T) -> Result<Vec<u8>, CacheError>,
    ) -> Result<(), CacheError> {
        publish_checkpoint(path, &self.checkpoint(encode)?)
    }

    /// Opens a saved checkpoint and restores its shards within the supplied limits.
    pub fn open_checkpoint(
        max_entries: NonZeroUsize,
        max_bytes: NonZeroUsize,
        path: &Path,
        decode: impl FnMut(&[u8]) -> Result<T, CacheError>,
    ) -> Result<Self, CacheError> {
        Self::from_checkpoint(max_entries, max_bytes, &fs::read(path)?, decode)
    }

    /// Encodes each shard's resident state, including its eviction order.
    ///
    /// Shards are captured independently. Mutations in different shards may
    /// therefore be observed at different times. Codec callbacks run outside
    /// the locks. The caller owns durable publication of the checkpoint.
    pub fn checkpoint(
        &self,
        mut encode: impl FnMut(&T) -> Result<Vec<u8>, CacheError>,
    ) -> Result<Vec<u8>, CacheError> {
        let mut output = SHARDED_MAGIC.to_vec();
        output.extend_from_slice(&(self.shards.len() as u64).to_le_bytes());
        for seed in self.seeds {
            output.extend_from_slice(&seed.to_le_bytes());
        }
        for shard in &self.shards {
            write_field(&mut output, &shard.0.checkpoint(&mut encode)?)?;
        }
        append_checksum(&mut output);
        Ok(output)
    }

    /// Restores the original shard count, key placement, and eviction order.
    ///
    /// The supplied total budgets are divided across the saved shard count.
    /// Restore validates shard routing and requires a compatible hash implementation.
    pub fn from_checkpoint(
        max_entries: NonZeroUsize,
        max_bytes: NonZeroUsize,
        checkpoint: &[u8],
        mut decode: impl FnMut(&[u8]) -> Result<T, CacheError>,
    ) -> Result<Self, CacheError> {
        let mut body = checked_body(checkpoint, SHARDED_MAGIC)?;
        let count = usize::try_from(read_u64(&mut body)?).map_err(|_| invalid())?;
        if count == 0 {
            return Err(invalid());
        }
        if count > max_entries.get() || count > max_bytes.get() {
            return Err(CacheError::CapacityExceeded);
        }
        let mut seeds = [0; 4];
        for seed in &mut seeds {
            *seed = read_u64(&mut body)?;
        }
        if count > body.len() / (4 + MAGIC.len() + 4) {
            return Err(invalid());
        }
        let hash = object_shard_hash(seeds);
        let mut shards = Vec::with_capacity(count);
        for index in 0..count {
            let frame = read_field(&mut body)?;
            let shard = ObjectCache::from_checkpoint(
                shard_budget(max_entries, count, index),
                shard_budget(max_bytes, count, index),
                frame,
                &mut decode,
            )?;
            if shard
                .state
                .read()
                .expect("object cache poisoned")
                .entries
                .keys()
                .any(|key| shard_index(&hash, count, key) != index)
            {
                return Err(CacheError::InvalidConfig(
                    "incompatible object checkpoint shard routing".into(),
                ));
            }
            shards.push(ObjectShard(shard));
        }
        if !body.is_empty() {
            return Err(invalid());
        }
        Ok(Self {
            shards,
            hash,
            seeds,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> CacheKey {
        CacheKey::string(9, text)
    }

    fn nz(value: usize) -> NonZeroUsize {
        NonZeroUsize::new(value).unwrap()
    }

    fn decode(bytes: &[u8]) -> Result<String, CacheError> {
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| invalid())
    }

    #[test]
    fn file_publication_preserves_previous_checkpoint_on_codec_failure() {
        let cache = ObjectCache::new(nz(2), nz(16));
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("objects.bin");
        let item = key("a");
        cache
            .insert(item.clone(), Arc::new("old".to_owned()), nz(4), None)
            .unwrap();
        cache
            .save_checkpoint(&path, |value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        let previous = fs::read(&path).unwrap();
        cache
            .insert_or_replace(item.clone(), Arc::new("new".to_owned()), nz(4), None)
            .unwrap();
        assert!(cache
            .save_checkpoint(&path, |_| Err(CacheError::InvalidConfig(
                "codec failure".into()
            )))
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), previous);
        cache
            .save_checkpoint(&path, |value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        let restored = ObjectCache::open_checkpoint(nz(2), nz(16), &path, decode).unwrap();
        assert_eq!(
            restored.get(&item).as_deref().map(String::as_str),
            Some("new")
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn rename_failure_leaves_destination_directory_and_cleans_temporary_file() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("objects");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("marker"), b"untouched").unwrap();
        let cache = ShardedObjectCache::new(nz(2), nz(4), nz(32)).unwrap();
        assert!(matches!(
            cache.save_checkpoint(&destination, |value: &String| Ok(value.as_bytes().to_vec())),
            Err(CacheError::Io(_))
        ));
        assert_eq!(fs::read(destination.join("marker")).unwrap(), b"untouched");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        let file = directory.path().join("sharded.bin");
        let item = key("a");
        cache
            .insert(item.clone(), Arc::new("persisted".to_owned()), nz(9), None)
            .unwrap();
        cache
            .save_checkpoint(&file, |value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        let restored = ShardedObjectCache::open_checkpoint(nz(4), nz(32), &file, decode).unwrap();
        assert_eq!(
            restored.get(&item).as_deref().map(String::as_str),
            Some("persisted")
        );
    }

    #[test]
    fn concurrent_saves_publish_one_complete_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("objects.bin");
        let item = key("shared");
        let old = ObjectCache::new(nz(1), nz(16));
        let new = ObjectCache::new(nz(1), nz(16));
        old.insert(item.clone(), Arc::new("old".to_owned()), nz(4), None)
            .unwrap();
        new.insert(item.clone(), Arc::new("new".to_owned()), nz(4), None)
            .unwrap();
        old.save_checkpoint(&path, |value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        std::thread::scope(|scope| {
            for cache in [&old, &new] {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..8 {
                        cache
                            .save_checkpoint(path, |value| Ok(value.as_bytes().to_vec()))
                            .unwrap();
                    }
                });
            }
            for _ in 0..16 {
                let restored = ObjectCache::open_checkpoint(nz(1), nz(16), &path, decode).unwrap();
                let value = restored.get(&item).unwrap();
                assert!(matches!(value.as_str(), "old" | "new"));
            }
        });
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn sharded_checkpoint_preserves_routing_and_local_eviction_order() {
        let cache = ShardedObjectCache::new(nz(2), nz(4), nz(32)).unwrap();
        let keys: [Vec<_>; 2] = std::array::from_fn(|shard| {
            (0..1024)
                .map(|i| key(&format!("object-{i}")))
                .filter(|key| shard_index(&cache.hash, 2, key) == shard)
                .take(3)
                .collect()
        });
        for group in &keys {
            cache
                .insert(group[0].clone(), Arc::new("first".to_owned()), nz(7), None)
                .unwrap();
            cache
                .insert(group[1].clone(), Arc::new("second".to_owned()), nz(9), None)
                .unwrap();
            assert_eq!(
                cache.get(&group[0]).as_deref().map(String::as_str),
                Some("first")
            );
        }
        let snapshot = cache
            .checkpoint(|value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        let restored =
            ShardedObjectCache::from_checkpoint(nz(4), nz(32), &snapshot, decode).unwrap();
        assert_eq!(restored.stats().bytes, 32);
        for (shard, group) in keys.iter().enumerate() {
            assert_eq!(shard_index(&restored.hash, 2, &group[0]), shard);
            assert_eq!(
                restored.inspect(&group[1]).as_deref().map(String::as_str),
                Some("second")
            );
            restored
                .insert(group[2].clone(), Arc::new("third".into()), nz(9), None)
                .unwrap();
            assert_eq!(restored.inspect(&group[1]), None);
            assert_eq!(
                restored.inspect(&group[0]).as_deref().map(String::as_str),
                Some("first")
            );
        }
        assert!(matches!(
            ShardedObjectCache::from_checkpoint(nz(1), nz(32), &snapshot, decode),
            Err(CacheError::CapacityExceeded)
        ));
    }

    #[test]
    fn sharded_restore_rejects_valid_shard_frames_in_the_wrong_order() {
        let cache = ShardedObjectCache::new(nz(2), nz(4), nz(32)).unwrap();
        let key = (0..1024)
            .map(|i| key(&format!("key-{i}")))
            .find(|key| shard_index(&cache.hash, 2, key) == 0)
            .unwrap();
        cache
            .insert(key, Arc::new("value".to_owned()), nz(7), None)
            .unwrap();
        let snapshot = cache
            .checkpoint(|value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        let header_len = SHARDED_MAGIC.len() + 8 + 4 * 8;
        let mut frames = &snapshot[header_len..snapshot.len() - 4];
        let first = read_field(&mut frames).unwrap();
        let second = read_field(&mut frames).unwrap();
        let mut swapped = snapshot[..header_len].to_vec();
        write_field(&mut swapped, second).unwrap();
        write_field(&mut swapped, first).unwrap();
        append_checksum(&mut swapped);
        assert!(matches!(
            ShardedObjectCache::from_checkpoint(nz(4), nz(32), &swapped, decode),
            Err(CacheError::InvalidConfig(_))
        ));
    }

    #[test]
    fn checkpoint_file_restores_payloads_charges_and_eviction_order() {
        let cache = ObjectCache::new(nz(2), nz(16));
        let old = key("old\t\n");
        let newest = key("new");
        cache
            .insert(old.clone(), Arc::new("first".to_owned()), nz(7), None)
            .unwrap();
        cache
            .insert(newest.clone(), Arc::new("second".to_owned()), nz(9), None)
            .unwrap();
        assert_eq!(
            cache.get(&old).as_deref().map(String::as_str),
            Some("first")
        );
        let snapshot = cache
            .checkpoint(|value| {
                assert!(cache.stats().entries > 0);
                Ok(value.as_bytes().to_vec())
            })
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("objects.bin");
        std::fs::write(&path, snapshot).unwrap();
        drop(cache);
        let restored =
            ObjectCache::from_checkpoint(nz(2), nz(16), &std::fs::read(path).unwrap(), decode)
                .unwrap();
        assert_eq!(restored.stats().bytes, 16);
        assert_eq!(
            restored.inspect(&newest).as_deref().map(String::as_str),
            Some("second")
        );
        restored
            .insert(key("third"), Arc::new("third".into()), nz(9), None)
            .unwrap();
        assert_eq!(restored.inspect(&newest), None);
        assert_eq!(
            restored.inspect(&old).as_deref().map(String::as_str),
            Some("first")
        );
    }

    #[test]
    fn expired_checkpoint_entries_are_skipped_before_decoding() {
        let cache = ObjectCache::new(nz(1), nz(16));
        cache
            .insert(
                key("soon"),
                Arc::new("object".to_owned()),
                nz(8),
                Some(Duration::from_millis(900)),
            )
            .unwrap();
        let snapshot = cache
            .checkpoint(|value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        assert!(snapshot.len() > MAGIC.len() + 4);
        std::thread::sleep(Duration::from_millis(950));
        let restored = ObjectCache::<String>::from_checkpoint(nz(1), nz(16), &snapshot, |_| {
            panic!("expired values should not be decoded")
        })
        .unwrap();
        assert_eq!(restored.stats().entries, 0);
    }

    #[test]
    fn checkpoint_rejects_duplicate_keys_even_when_expired() {
        let mut checkpoint = MAGIC.to_vec();
        for deadline in [1_u64, 0] {
            checkpoint.extend_from_slice(&3_u64.to_le_bytes());
            write_field(&mut checkpoint, b"record").unwrap();
            write_field(&mut checkpoint, b"namespace").unwrap();
            write_field(&mut checkpoint, b"selector").unwrap();
            checkpoint.extend_from_slice(&1_u64.to_le_bytes());
            checkpoint.extend_from_slice(&deadline.to_le_bytes());
            write_field(&mut checkpoint, b"x").unwrap();
        }
        append_checksum(&mut checkpoint);

        let result: Result<ObjectCache<String>, _> =
            ObjectCache::from_checkpoint(nz(2), nz(2), &checkpoint, |_| {
                panic!("duplicate or expired object should not be decoded")
            });
        assert!(matches!(result, Err(CacheError::CorruptBlock(_))));
    }

    #[test]
    fn invalid_checksum_and_insufficient_capacity_do_not_restore() {
        let cache = ObjectCache::new(nz(1), nz(16));
        cache
            .insert(key("a"), Arc::new("value".to_owned()), nz(12), None)
            .unwrap();
        let snapshot = cache
            .checkpoint(|value| Ok(value.as_bytes().to_vec()))
            .unwrap();
        assert!(matches!(
            ObjectCache::from_checkpoint(nz(1), nz(11), &snapshot, decode),
            Err(CacheError::CapacityExceeded),
        ));
        let mut corrupt = snapshot;
        corrupt[9] ^= 1;
        assert!(matches!(
            ObjectCache::<String>::from_checkpoint(nz(1), nz(16), &corrupt, |_| panic!(
                "bad checksum"
            )),
            Err(CacheError::CorruptBlock(_)),
        ));
    }
}
