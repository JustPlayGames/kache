//! Compact remote key Bloom filter (`_index/keys.kbf`) for zero-cost miss
//! short-circuiting without paid `ListObjectsV2` bucket scans.
//!
//! A single `GetObject` fetches the zstd-compressed bitset (~100 KiB – 1.5 MiB
//! for up to 1.5M keys at <0.8% FPR). Publishers merge newly uploaded keys via
//! bitwise OR (`Bloom(A ∪ B) == Bloom(A) | Bloom(B)`) using conditional ETag
//! writes (`put_if_match`), so maintaining the index never requires listing
//! bucket keys either.

use std::collections::HashSet;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::remote_backend::{ConditionalPut, RemoteBackend};

const BLOOM_MAGIC: &[u8; 4] = b"KBF1";
const BLOOM_VERSION: u8 = 1;
const BLOOM_HEADER_LEN: usize = 60;

/// Remote object name under the configured prefix.
pub const BLOOM_OBJECT_NAME: &str = "_index/keys.kbf";

/// Default bitset width: 16,777,216 bits (2 MiB raw, ~0.4% FPR at 1.2M keys).
pub const DEFAULT_M_BITS: u32 = 16_777_216;

/// Default number of independent bit positions per key.
pub const DEFAULT_K_HASHES: u8 = 7;

/// Upper bound on downloaded Bloom object size (compressed).
const MAX_BLOOM_OBJECT_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum uncompressed bitset size accepted on decode (32 MiB = 256M bits).
const MAX_DECODED_BITSET_BYTES: usize = 32 * 1024 * 1024;

/// Rotate a published Bloom filter when it is older than 7 days so evicted
/// remote keys do not accumulate indefinitely.
const BLOOM_MAX_AGE_SECS: i64 = 7 * 24 * 3600;

/// Rotate a published Bloom filter if more than half of its bits are set,
/// keeping the false-positive rate bounded below ~1%.
const BLOOM_MAX_FILL_NUMERATOR: u64 = 1;
const BLOOM_MAX_FILL_DENOMINATOR: u64 = 2;

/// Maximum conditional-write retry attempts when merging concurrently.
const BLOOM_PUBLISH_ATTEMPTS: usize = 5;

/// Cap the local overlay set so long-lived daemons bound memory even without
/// remote refreshes.
const MAX_LOCAL_OVERLAY_KEYS: usize = 65_536;

/// Object key for the remote Bloom filter under `prefix`.
pub fn bloom_object_key(prefix: &str) -> String {
    crate::config::join_remote_key(prefix, BLOOM_OBJECT_NAME)
}

/// Fixed-width Bloom filter over remote cache keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteKeyBloom {
    m_bits: u32,
    k_hashes: u8,
    updated_at_secs: i64,
    key_count: u64,
    bits: Vec<u8>,
}

impl RemoteKeyBloom {
    /// Create an empty filter with the default parameters.
    pub fn new(now_secs: i64) -> Self {
        Self::with_params(DEFAULT_M_BITS, DEFAULT_K_HASHES, now_secs)
    }

    /// Create an empty filter with explicit `(m_bits, k_hashes)`.
    pub fn with_params(m_bits: u32, k_hashes: u8, now_secs: i64) -> Self {
        assert!(m_bits >= 64 && m_bits.is_multiple_of(8), "m_bits must be a non-zero multiple of 8");
        assert!(k_hashes >= 1, "k_hashes must be at least 1");
        Self {
            m_bits,
            k_hashes,
            updated_at_secs: now_secs,
            key_count: 0,
            bits: vec![0u8; (m_bits / 8) as usize],
        }
    }

    /// Derive double-hash coordinates `(h1, h2)` from `key`.
    fn key_hashes(key: &str) -> (u64, u64) {
        let digest = blake3::hash(key.as_bytes());
        let bytes = digest.as_bytes();
        let h1 = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        let h2 = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) | 1;
        (h1, h2)
    }

    /// Insert `key` into the filter.
    pub fn insert(&mut self, key: &str) {
        let (h1, h2) = Self::key_hashes(key);
        let m = u64::from(self.m_bits);
        for i in 0..u64::from(self.k_hashes) {
            let pos = (h1.wrapping_add(i.wrapping_mul(h2)) % m) as usize;
            self.bits[pos >> 3] |= 1u8 << (pos & 7);
        }
        self.key_count = self.key_count.saturating_add(1);
    }

    /// Returns `false` if `key` is definitely absent from the filter.
    pub fn may_contain(&self, key: &str) -> bool {
        let (h1, h2) = Self::key_hashes(key);
        let m = u64::from(self.m_bits);
        for i in 0..u64::from(self.k_hashes) {
            let pos = (h1.wrapping_add(i.wrapping_mul(h2)) % m) as usize;
            if (self.bits[pos >> 3] & (1u8 << (pos & 7))) == 0 {
                return false;
            }
        }
        true
    }

    /// Bitwise-OR `other` into `self` when parameters match.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn merge_or(&mut self, other: &Self) -> Result<()> {
        ensure!(
            self.m_bits == other.m_bits && self.k_hashes == other.k_hashes,
            "cannot merge Bloom filters with mismatched parameters ({}/{}) vs ({}/{})",
            self.m_bits,
            self.k_hashes,
            other.m_bits,
            other.k_hashes
        );
        for (dst, src) in self.bits.iter_mut().zip(other.bits.iter()) {
            *dst |= *src;
        }
        self.key_count = self.key_count.saturating_add(other.key_count);
        self.updated_at_secs = self.updated_at_secs.max(other.updated_at_secs);
        Ok(())
    }

    /// Number of set bits in the bitset.
    pub fn ones(&self) -> u64 {
        self.bits.iter().map(|b| u64::from(b.count_ones())).sum()
    }

    /// Whether this filter should be rotated (too old or too full).
    pub fn should_rotate(&self, now_secs: i64) -> bool {
        if now_secs.saturating_sub(self.updated_at_secs) > BLOOM_MAX_AGE_SECS {
            return true;
        }
        self.ones().saturating_mul(BLOOM_MAX_FILL_DENOMINATOR)
            > u64::from(self.m_bits).saturating_mul(BLOOM_MAX_FILL_NUMERATOR)
    }

    pub fn key_count(&self) -> u64 {
        self.key_count
    }

    pub fn m_bits(&self) -> u32 {
        self.m_bits
    }

    /// Encode header + zstd-compressed bitset with BLAKE3 integrity check.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let checksum = blake3::hash(&self.bits);
        let compressed =
            zstd::bulk::compress(&self.bits, 3).context("compressing remote key Bloom filter")?;
        let mut out = Vec::with_capacity(BLOOM_HEADER_LEN + compressed.len());
        out.extend_from_slice(BLOOM_MAGIC);
        out.push(BLOOM_VERSION);
        out.push(self.k_hashes);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&self.m_bits.to_le_bytes());
        out.extend_from_slice(&self.updated_at_secs.to_le_bytes());
        out.extend_from_slice(&self.key_count.to_le_bytes());
        out.extend_from_slice(checksum.as_bytes());
        debug_assert_eq!(out.len(), BLOOM_HEADER_LEN);
        out.extend_from_slice(&compressed);
        Ok(out)
    }

    /// Decode and verify a binary Bloom filter payload.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() >= BLOOM_HEADER_LEN,
            "Bloom filter payload too short ({} bytes)",
            bytes.len()
        );
        ensure!(&bytes[0..4] == BLOOM_MAGIC, "invalid Bloom filter magic");
        ensure!(
            bytes[4] == BLOOM_VERSION,
            "unsupported Bloom filter version {}",
            bytes[4]
        );
        let k_hashes = bytes[5];
        ensure!(
            (1..=32).contains(&k_hashes),
            "invalid Bloom k_hashes {k_hashes}"
        );
        let m_bits = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        ensure!(
            m_bits >= 64 && m_bits.is_multiple_of(8),
            "invalid Bloom m_bits {m_bits}"
        );
        let expected_len = (m_bits / 8) as usize;
        ensure!(
            expected_len <= MAX_DECODED_BITSET_BYTES,
            "Bloom bitset exceeds limit ({expected_len} bytes)"
        );
        let updated_at_secs = i64::from_le_bytes(bytes[12..20].try_into().unwrap());
        let key_count = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
        let expected_hash: [u8; 32] = bytes[28..60].try_into().unwrap();
        let bits = zstd::bulk::decompress(&bytes[BLOOM_HEADER_LEN..], expected_len)
            .context("decompressing remote key Bloom filter")?;
        ensure!(
            bits.len() == expected_len,
            "Bloom bitset length mismatch: got {}, expected {expected_len}",
            bits.len()
        );
        let actual_hash = blake3::hash(&bits);
        if actual_hash.as_bytes() != &expected_hash {
            bail!("Bloom filter BLAKE3 checksum mismatch");
        }
        Ok(Self {
            m_bits,
            k_hashes,
            updated_at_secs,
            key_count,
            bits,
        })
    }
}

struct LoadedBloom {
    bloom: RemoteKeyBloom,
    fetched_at: Instant,
    etag: Option<String>,
}

#[derive(Default)]
struct BloomState {
    loaded: Option<LoadedBloom>,
    local_overlay: HashSet<String>,
}

/// Thread-safe daemon cache for the remote key Bloom filter.
pub struct RemoteBloomCache {
    state: RwLock<BloomState>,
    skips: AtomicU64,
}

impl Default for RemoteBloomCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteBloomCache {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(BloomState::default()),
            skips: AtomicU64::new(0),
        }
    }

    /// Returns `true` when a fresh Bloom filter proves `key` is absent on the
    /// remote (and not present in the local upload/download overlay).
    pub fn definitely_absent(&self, key: &str, max_age: Duration) -> bool {
        let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
        let Some(loaded) = guard.loaded.as_ref() else {
            return false;
        };
        if loaded.fetched_at.elapsed() > max_age {
            return false;
        }
        if guard.local_overlay.contains(key) {
            return false;
        }
        if !loaded.bloom.may_contain(key) {
            self.skips.fetch_add(1, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Record a key known to exist on the remote (after upload or download) so
    /// subsequent lookups never treat it as absent before the next refresh.
    pub fn insert_known(&self, key: &str) {
        let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        if let Some(loaded) = guard.loaded.as_mut() {
            loaded.bloom.insert(key);
        }
        if guard.local_overlay.len() < MAX_LOCAL_OVERLAY_KEYS {
            guard.local_overlay.insert(key.to_owned());
        }
    }

    /// Total remote round trips avoided via Bloom-filter absence proofs.
    #[allow(dead_code)]
    pub fn skips(&self) -> u64 {
        self.skips.load(Ordering::Relaxed)
    }

    /// Fetch `<prefix>/_index/keys.kbf` from `backend` and install it if
    /// present. Returns `Ok(true)` when a Bloom filter is now active.
    pub async fn refresh_from_remote(
        &self,
        backend: &dyn RemoteBackend,
        prefix: &str,
    ) -> Result<bool> {
        let object_key = bloom_object_key(prefix);
        let fetched = backend
            .get_versioned(&object_key, Some(MAX_BLOOM_OBJECT_BYTES))
            .await
            .context("downloading remote key Bloom filter")?;
        let Some((object, etag)) = fetched else {
            return Ok(false);
        };
        let prev_etag = {
            let guard = self.state.read().unwrap_or_else(|p| p.into_inner());
            guard.loaded.as_ref().and_then(|l| l.etag.clone())
        };
        if etag.is_some() && etag == prev_etag {
            let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
            if let Some(loaded) = guard.loaded.as_mut() {
                loaded.fetched_at = Instant::now();
                return Ok(true);
            }
        }
        let mut bloom = RemoteKeyBloom::decode(&object.body)?;
        let mut guard = self.state.write().unwrap_or_else(|p| p.into_inner());
        for key in &guard.local_overlay {
            bloom.insert(key);
        }
        guard.loaded = Some(LoadedBloom {
            bloom,
            fetched_at: Instant::now(),
            etag,
        });
        Ok(true)
    }
}

/// Summary returned by [`publish_merged_bloom`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PublishBloomReport {
    pub keys_added: usize,
    pub total_key_count: u64,
    pub bits_set: u64,
    pub m_bits: u32,
    pub compressed_bytes: usize,
    pub rotated: bool,
}

fn strong_etag(etag: Option<String>) -> Option<String> {
    etag.filter(|tag| !tag.trim_start().starts_with("W/"))
}

/// Merge `keys` into `<prefix>/_index/keys.kbf` via bitwise OR and conditional
/// ETag `put_if_match`, requiring zero `ListObjectsV2` requests.
pub async fn publish_merged_bloom(
    backend: &dyn RemoteBackend,
    prefix: &str,
    keys: &[String],
    reset: bool,
) -> Result<PublishBloomReport> {
    let object_key = bloom_object_key(prefix);
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let now = jiff::Timestamp::now().as_second();
        let fetched = backend
            .get_versioned(&object_key, Some(MAX_BLOOM_OBJECT_BYTES))
            .await
            .context("downloading remote key Bloom filter to merge")?;
        let present = fetched.is_some();
        let (existing_body, etag) = match fetched {
            Some((obj, tag)) => (Some(obj.body), strong_etag(tag)),
            None => (None, None),
        };

        let mut rotated = reset;
        let mut bloom = if reset {
            RemoteKeyBloom::new(now)
        } else if let Some(body) = existing_body.as_deref() {
            match RemoteKeyBloom::decode(body) {
                Ok(existing)
                    if !existing.should_rotate(now)
                        && existing.m_bits == DEFAULT_M_BITS
                        && existing.k_hashes == DEFAULT_K_HASHES =>
                {
                    existing
                }
                Ok(_) => {
                    rotated = true;
                    RemoteKeyBloom::new(now)
                }
                Err(error) => {
                    tracing::warn!("remote bloom: replacing unreadable filter: {error:#}");
                    rotated = true;
                    RemoteKeyBloom::new(now)
                }
            }
        } else {
            RemoteKeyBloom::new(now)
        };
        drop(existing_body);

        for key in keys {
            bloom.insert(key);
        }
        bloom.updated_at_secs = now;

        let encoded = bloom.encode()?;
        let report = PublishBloomReport {
            keys_added: keys.len(),
            total_key_count: bloom.key_count(),
            bits_set: bloom.ones(),
            m_bits: bloom.m_bits(),
            compressed_bytes: encoded.len(),
            rotated,
        };

        let outcome = if present && etag.is_none() {
            ConditionalPut::Unsupported
        } else {
            backend
                .put_if_match(
                    &object_key,
                    encoded.clone(),
                    Some("application/octet-stream"),
                    etag.as_deref(),
                )
                .await
                .context("publishing merged remote key Bloom filter")?
        };
        match outcome {
            ConditionalPut::Stored => return Ok(report),
            ConditionalPut::Conflict if attempt < BLOOM_PUBLISH_ATTEMPTS => {
                let jitter = u64::from(jiff::Timestamp::now().subsec_nanosecond().unsigned_abs());
                let wait = Duration::from_millis((attempt as u64 * 50 + jitter % 50).min(300));
                tokio::time::sleep(wait).await;
            }
            ConditionalPut::Conflict => bail!(
                "{} kept changing during {BLOOM_PUBLISH_ATTEMPTS} merge attempts",
                backend.describe(&object_key)
            ),
            ConditionalPut::Unsupported => {
                backend
                    .put(&object_key, encoded.into(), Some("application/octet-stream"))
                    .await
                    .context("uploading remote key Bloom filter")?;
                return Ok(report);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_and_checksum() {
        let mut bloom = RemoteKeyBloom::with_params(8192, 7, 1_700_000_000);
        for i in 0..200 {
            bloom.insert(&format!("key-{i:060}"));
        }
        let encoded = bloom.encode().unwrap();
        let decoded = RemoteKeyBloom::decode(&encoded).unwrap();
        assert_eq!(decoded, bloom);
        for i in 0..200 {
            assert!(decoded.may_contain(&format!("key-{i:060}")));
        }

        let mut corrupted = encoded.clone();
        corrupted[30] ^= 0xff;
        assert!(RemoteKeyBloom::decode(&corrupted).is_err());
    }

    #[test]
    fn merge_or_preserves_both_sets() {
        let mut a = RemoteKeyBloom::with_params(8192, 7, 100);
        let mut b = RemoteKeyBloom::with_params(8192, 7, 200);
        a.insert("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        b.insert("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        a.merge_or(&b).unwrap();
        assert!(a.may_contain("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(a.may_contain("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert_eq!(a.updated_at_secs, 200);
    }

    #[test]
    fn cache_definitely_absent_respects_freshness_and_local_overlay() {
        let cache = RemoteBloomCache::new();
        let present = "1111111111111111111111111111111111111111111111111111111111111111";
        let absent = "2222222222222222222222222222222222222222222222222222222222222222";
        // Unloaded filter never claims absence.
        assert!(!cache.definitely_absent(absent, Duration::from_secs(60)));

        let mut bloom = RemoteKeyBloom::with_params(65_536, 7, 100);
        bloom.insert(present);
        {
            let mut guard = cache.state.write().unwrap();
            guard.loaded = Some(LoadedBloom {
                bloom,
                fetched_at: Instant::now(),
                etag: Some("\"v1\"".into()),
            });
        }

        assert!(!cache.definitely_absent(present, Duration::from_secs(60)));
        assert!(cache.definitely_absent(absent, Duration::from_secs(60)));
        assert_eq!(cache.skips(), 1);

        // Local upload overlay prevents false absence immediately.
        cache.insert_known(absent);
        assert!(!cache.definitely_absent(absent, Duration::from_secs(60)));

        // Expired filter never claims absence.
        let other = "3333333333333333333333333333333333333333333333333333333333333333";
        assert!(!cache.definitely_absent(other, Duration::ZERO));
    }

    #[test]
    fn false_positive_rate_stays_below_one_percent_at_design_load() {
        let mut bloom = RemoteKeyBloom::with_params(1_048_576, 7, 100);
        for i in 0..75_000 {
            bloom.insert(&format!("in-{i:061}"));
        }
        let mut fps = 0usize;
        for i in 0..10_000 {
            if bloom.may_contain(&format!("out-{i:060}")) {
                fps += 1;
            }
        }
        assert!(fps < 100, "expected <1% FPR, got {fps}/10000");
    }

    #[tokio::test]
    async fn publish_merged_bloom_and_refresh_roundtrip_on_memory_backend() {
        let backend = crate::remote_backend::memory_backend();
        let k1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let k2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        let k3 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc".to_string();

        let r1 = publish_merged_bloom(&backend, "artifacts", std::slice::from_ref(&k1), false)
            .await
            .unwrap();
        assert_eq!(r1.keys_added, 1);
        assert!(!r1.rotated);

        let r2 = publish_merged_bloom(&backend, "artifacts", std::slice::from_ref(&k2), false)
            .await
            .unwrap();
        assert_eq!(r2.keys_added, 1);
        assert_eq!(r2.total_key_count, 2);

        let cache = RemoteBloomCache::new();
        assert!(cache.refresh_from_remote(&backend, "artifacts").await.unwrap());
        assert!(!cache.definitely_absent(&k1, Duration::from_secs(60)));
        assert!(!cache.definitely_absent(&k2, Duration::from_secs(60)));
        assert!(cache.definitely_absent(&k3, Duration::from_secs(60)));
        assert_eq!(cache.skips(), 1);
    }
}
