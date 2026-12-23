//! Deterministic entity ID hashing, stream-local ID allocation, and 128-bit file fingerprinting.
//!
//! All `MesoDB` entity IDs must fit within positive signed 64-bit integers
//! (`1 ..= 0x7FFF_FFFF_FFFF_FFFF`, bit 63 always `0`). This module partitions the
//! 63-bit ID space into two strictly disjoint halves:
//!
//! - **Stable Deterministic IDs** (`0x0000_0000_0000_0001 ..= 0x3FFF_FFFF_FFFF_FFFF`,
//!   bit 62 = `0`): Derived via 64-bit FNV-1a (`0` mapped to `1`) so Rust and Go adapters
//!   produce identical IDs across toolchains and platforms.
//! - **Stream-Local Ephemeral IDs** (`0x4000_0000_0000_0001 ..= 0x7FFF_FFFF_FFFF_FFFF`,
//!   bit 62 = `1`): Allocated lock-free via [`LocalIdAllocator`] and remapped per stream
//!   during ingestion.

use std::io::{self, Read};
use std::sync::atomic::{AtomicU64, Ordering};

/// Mask covering the 62-bit deterministic entity ID space (bit 63 = `0`, bit 62 = `0`).
pub const STABLE_ID_MASK: u64 = 0x3FFF_FFFF_FFFF_FFFF;

/// Flag marking stream-local ephemeral entity IDs (bit 63 = `0`, bit 62 = `1`).
pub const LOCAL_ID_FLAG: u64 = 0x4000_0000_0000_0000;

/// Maximum positive signed 64-bit integer representable as a `MesoDB` entity ID.
pub const MAX_POSITIVE_I64_ID: u64 = 0x7FFF_FFFF_FFFF_FFFF;

/// Standard 64-bit FNV-1a offset basis.
pub const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

/// Standard 64-bit FNV-1a prime.
pub const FNV1A_64_PRIME: u64 = 0x0100_0000_01b3;

/// Standard 128-bit FNV-1a offset basis.
pub const FNV1A_128_OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;

/// Standard 128-bit FNV-1a prime.
pub const FNV1A_128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// Streaming 64-bit FNV-1a hasher with zero allocations and cross-language parity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fnv1a64Hasher {
    state: u64,
}

impl Default for Fnv1a64Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a64Hasher {
    /// Creates a new hasher initialized with [`FNV1A_64_OFFSET_BASIS`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: FNV1A_64_OFFSET_BASIS,
        }
    }

    /// Feeds a single byte into the hash state.
    pub fn write_byte(&mut self, byte: u8) {
        self.state ^= u64::from(byte);
        self.state = self.state.wrapping_mul(FNV1A_64_PRIME);
    }

    /// Feeds a byte slice into the hash state.
    pub fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.write_byte(byte);
        }
    }

    /// Feeds a UTF-8 string slice into the hash state.
    pub fn write_str(&mut self, s: &str) {
        self.write(s.as_bytes());
    }

    /// Returns the raw 64-bit FNV-1a digest.
    #[must_use]
    pub const fn finish(self) -> u64 {
        self.state
    }

    /// Masks the 64-bit digest into the non-zero 62-bit stable entity ID partition.
    #[must_use]
    pub const fn finish_entity_id(self) -> u64 {
        let masked = self.state & STABLE_ID_MASK;
        if masked == 0 { 1 } else { masked }
    }
}

/// Computes the raw 64-bit FNV-1a hash of `bytes`.
#[must_use]
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hasher = Fnv1a64Hasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Derives a deterministic, non-zero 62-bit stable entity ID from a canonical key (such as an FQSN).
#[must_use]
pub fn stable_entity_id(key: &str) -> u64 {
    let mut hasher = Fnv1a64Hasher::new();
    hasher.write_str(key);
    hasher.finish_entity_id()
}

/// Derives a deterministic 62-bit entity ID for a call site using NUL-delimited fields.
///
/// Including `ordinal` (typed as `u64` for cross-platform width invariance) prevents collisions
/// when a function calls the same target multiple times on the same line (e.g. via chained calls
/// or macro expansions) while remaining deterministic across runs.
#[must_use]
pub fn call_site_id(
    file: &str,
    line: i64,
    col: i64,
    ordinal: u64,
    caller_fqsn: &str,
    target_fqsn: &str,
) -> u64 {
    let mut hasher = Fnv1a64Hasher::new();
    hasher.write(b"call");
    hasher.write_byte(0);
    hasher.write_str(file);
    hasher.write_byte(0);
    hasher.write(&line.to_le_bytes());
    hasher.write_byte(0);
    hasher.write(&col.to_le_bytes());
    hasher.write_byte(0);
    hasher.write(&ordinal.to_le_bytes());
    hasher.write_byte(0);
    hasher.write_str(caller_fqsn);
    hasher.write_byte(0);
    hasher.write_str(target_fqsn);
    hasher.finish_entity_id()
}

/// Returns `true` if `id` belongs to the stream-local ephemeral ID partition (`bit 62 == 1`).
///
/// IDs for which `is_local_id(id)` returns `true` are **stream-local temporary IDs** scoped to a
/// single adapter invocation and must be remapped to persistent entity IDs during ingestion.
#[must_use]
pub const fn is_local_id(id: u64) -> bool {
    (id & LOCAL_ID_FLAG) != 0
}

/// Returns `true` if `id` belongs to the non-zero 62-bit stable entity ID partition.
#[must_use]
pub const fn is_stable_id(id: u64) -> bool {
    id != 0 && (id & LOCAL_ID_FLAG) == 0 && id <= STABLE_ID_MASK
}

/// Lock-free allocator for stream-local ephemeral entity IDs.
///
/// # Stream-Local Semantics
/// Every adapter subprocess starts its internal counter at `1`, so IDs produced by
/// [`LocalIdAllocator::alloc`] (where [`is_local_id`] is `true`) are **strictly stream-local
/// temporary IDs**. Concurrent adapter streams will emit overlapping local IDs; the ingestion
/// pipeline isolates and remaps them per stream before writing to `MesoDB`.
#[derive(Debug)]
pub struct LocalIdAllocator {
    next: AtomicU64,
}

impl Default for LocalIdAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalIdAllocator {
    /// Creates a new stream-local ID allocator starting at sequence `1`.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            next: AtomicU64::new(1),
        }
    }

    /// Allocates the next unique stream-local ID in `0x4000_0000_0000_0001 ..= 0x7FFF_FFFF_FFFF_FFFF`.
    #[must_use]
    pub fn alloc(&self) -> u64 {
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        let masked = seq & STABLE_ID_MASK;
        let non_zero = if masked == 0 { 1 } else { masked };
        LOCAL_ID_FLAG | non_zero
    }

    /// Returns the number of IDs allocated so far.
    #[must_use]
    pub fn allocated_count(&self) -> u64 {
        self.next.load(Ordering::Relaxed).saturating_sub(1)
    }
}

/// Streaming 128-bit FNV-1a hasher for zero-dependency file content fingerprinting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fnv1a128Hasher {
    state: u128,
}

impl Default for Fnv1a128Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a128Hasher {
    /// Creates a new hasher initialized with [`FNV1A_128_OFFSET_BASIS`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: FNV1A_128_OFFSET_BASIS,
        }
    }

    /// Feeds a byte slice into the 128-bit FNV-1a state.
    pub fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u128::from(byte);
            self.state = self.state.wrapping_mul(FNV1A_128_PRIME);
        }
    }

    /// Returns the raw 128-bit FNV-1a digest.
    #[must_use]
    pub const fn finish(self) -> u128 {
        self.state
    }

    /// Formats the 128-bit digest as a 32-character lowercase hexadecimal string.
    #[must_use]
    pub fn finish_hex(self) -> String {
        format!("{:032x}", self.state)
    }
}

/// Computes the raw 128-bit FNV-1a hash of `bytes`.
#[must_use]
pub fn fnv1a_128(bytes: &[u8]) -> u128 {
    let mut hasher = Fnv1a128Hasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// Computes the 128-bit FNV-1a fingerprint of `bytes` as a 32-character lowercase hex string.
#[must_use]
pub fn hash_bytes_128(bytes: &[u8]) -> String {
    let mut hasher = Fnv1a128Hasher::new();
    hasher.write(bytes);
    hasher.finish_hex()
}

/// Stream-hashes an arbitrary [`Read`] source using a 32 KiB stack buffer, returning a
/// 32-character lowercase hexadecimal 128-bit FNV-1a fingerprint.
///
/// # Errors
/// Returns any underlying I/O error other than [`io::ErrorKind::Interrupted`].
pub fn hash_reader_128<R: Read>(reader: &mut R) -> io::Result<String> {
    let mut hasher = Fnv1a128Hasher::new();
    let mut buf = vec![0u8; 32 * 1024].into_boxed_slice();
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hasher.write(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(hasher.finish_hex())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn test_fnv1a_64_ietf_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn test_fnv1a_128_vectors() {
        assert_eq!(fnv1a_128(b""), 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d);
        assert_eq!(fnv1a_128(b"a"), 0xd228_cb69_6f1a_8caf_7891_2b70_4e4a_8964);
        assert_eq!(hash_bytes_128(b"a"), "d228cb696f1a8caf78912b704e4a8964");
    }

    #[test]
    fn test_stable_vs_local_partition_disjointness() {
        let keys = [
            "",
            "rust:lena_core::ingest::ingest_stream",
            "go:fmt/Println",
            "python:app.main::run",
            "clj:clojure.core/str",
        ];

        for key in keys {
            let id = stable_entity_id(key);
            assert!(is_stable_id(id));
            assert!(!is_local_id(id));
            assert!(id >= 1);
            assert!(id <= STABLE_ID_MASK);
            assert!(id <= MAX_POSITIVE_I64_ID);
        }

        let alloc = LocalIdAllocator::new();
        for _ in 0..100 {
            let id = alloc.alloc();
            assert!(is_local_id(id));
            assert!(!is_stable_id(id));
            assert!(id > STABLE_ID_MASK);
            assert!(id <= MAX_POSITIVE_I64_ID);
        }
        assert_eq!(alloc.allocated_count(), 100);
    }

    #[test]
    fn test_call_site_id_determinism_and_field_sensitivity() {
        let base = call_site_id("src/lib.rs", 10, 5, 0, "rust:a::caller", "rust:b::callee");
        let same = call_site_id("src/lib.rs", 10, 5, 0, "rust:a::caller", "rust:b::callee");
        assert_eq!(base, same);
        assert!(is_stable_id(base));

        let diff_ordinal = call_site_id("src/lib.rs", 10, 5, 1, "rust:a::caller", "rust:b::callee");
        let diff_line = call_site_id("src/lib.rs", 11, 5, 0, "rust:a::caller", "rust:b::callee");
        let diff_col = call_site_id("src/lib.rs", 10, 6, 0, "rust:a::caller", "rust:b::callee");
        let diff_file = call_site_id("src/main.rs", 10, 5, 0, "rust:a::caller", "rust:b::callee");
        let diff_caller = call_site_id("src/lib.rs", 10, 5, 0, "rust:a::other", "rust:b::callee");
        let diff_target = call_site_id("src/lib.rs", 10, 5, 0, "rust:a::caller", "rust:b::other");

        let unique: HashSet<u64> = [
            base,
            diff_ordinal,
            diff_line,
            diff_col,
            diff_file,
            diff_caller,
            diff_target,
        ]
        .into_iter()
        .collect();
        assert_eq!(unique.len(), 7);
    }

    #[test]
    fn test_local_id_allocator_eight_thread_stress() {
        let alloc = Arc::new(LocalIdAllocator::new());
        let threads = 8usize;
        let per_thread = 2_000usize;

        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let alloc_clone = Arc::clone(&alloc);
            handles.push(thread::spawn(move || {
                let mut ids = Vec::with_capacity(per_thread);
                for _ in 0..per_thread {
                    ids.push(alloc_clone.alloc());
                }
                ids
            }));
        }

        let mut all_ids = HashSet::with_capacity(threads * per_thread);
        for handle in handles {
            for id in handle.join().expect("worker thread panicked") {
                assert!(is_local_id(id));
                assert!(id <= MAX_POSITIVE_I64_ID);
                assert!(all_ids.insert(id), "duplicate local ID allocated: {id}");
            }
        }
        assert_eq!(all_ids.len(), threads * per_thread);
        assert_eq!(
            alloc.allocated_count(),
            u64::try_from(threads * per_thread).unwrap_or(0)
        );
    }

    #[test]
    fn test_hash_reader_128_matches_oneshot_across_multi_chunk_payload() {
        let mut payload = Vec::with_capacity(100_000);
        for i in 0..100_000u32 {
            payload.push(u8::try_from((i.wrapping_mul(31).wrapping_add(7)) & 0xFF).unwrap_or(0));
        }

        let oneshot = hash_bytes_128(&payload);
        let mut cursor = Cursor::new(&payload);
        let streamed = hash_reader_128(&mut cursor).expect("stream hash failed");

        assert_eq!(oneshot.len(), 32);
        assert_eq!(oneshot, streamed);
    }
}
