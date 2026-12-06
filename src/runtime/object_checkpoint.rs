// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 MatrixArkAI

use super::ObjectCache;
use crate::{CacheError, CacheKey};
use ahash::AHashSet;
use std::borrow::Cow;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 8] = b"MXOBJ001";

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

impl<T> ObjectCache<T> {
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
        let checksum = crc32c::crc32c(&output);
        output.extend_from_slice(&checksum.to_le_bytes());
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
        let body_len = checkpoint.len().checked_sub(4).ok_or_else(invalid)?;
        let (body, checksum) = checkpoint.split_at(body_len);
        if crc32c::crc32c(body) != u32::from_le_bytes(checksum.try_into().unwrap()) {
            return Err(invalid());
        }
        let mut body = body.strip_prefix(MAGIC).ok_or_else(invalid)?;
        let cache = Self::new(max_entries, max_bytes);
        let mut seen = AHashSet::new();
        let mut count = 0;
        let mut charged = 0;
        while !body.is_empty() {
            let key = CacheKey {
                shard_id: read_u64(&mut body)?,
                record_key: Arc::from(read_string(&mut body)?),
                namespace: Cow::Owned(read_string(&mut body)?.to_owned()),
                selector: Cow::Owned(read_string(&mut body)?.to_owned()),
            };
            if !seen.insert(key.clone()) {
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
            cache
                .insert(key, Arc::new(object), bytes, ttl)
                .map_err(|(reason, _)| CacheError::InvalidConfig(reason.to_string()))?;
        }
        Ok(cache)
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
