//! Chunked observation records: one versioned, checksummed envelope.
//!
//! A profiler that writes one database row per observation pays one
//! transaction per sample; a profiler that writes chunks pays one per
//! minute and reads history sequentially (PLAN.md §7.2). A chunk is the
//! HOT → WARM handoff: the sink's [`ChunkBuilder`] seals it, the store
//! persists it, retention prunes it.
//!
//! Framing (all integers little-endian):
//!
//! ```text
//! magic "RYUK" (4) │ version u32 │ payload_len u64 │ payload │ fnv1a64 u64
//! ```
//!
//! where `payload` is the JSON of `{start_nanos, end_nanos, samples}`.
//! JSON — not a packed binary codec — is the deliberate v1 choice:
//! debuggable with standard tools, forward-tolerant to additive field
//! changes, and fast enough at one write per minute. Cheap transforms
//! (delta/columnar encoding) and real compression plug in here later
//! (PLAN.md §7.4) behind the same envelope: bump [`CHUNK_FORMAT_VERSION`]
//! and teach `decode` both.
//!
//! Corruption anywhere — torn write, bit rot, a future version this
//! binary does not read — decodes as `Err` and the reader *skips the
//! chunk* instead of failing history (PLAN.md §7.7).

use serde::{Deserialize, Serialize};
use thiserror::Error;

use ryuk_core::sample::RawSample;
use ryuk_core::time::MonotonicTimestamp;

/// Envelope version this binary writes. Decoders accept exactly this
/// version; anything else is a clean skip, never a misread.
pub const CHUNK_FORMAT_VERSION: u32 = 1;

/// Format identity: the first four bytes of every stored chunk.
const CHUNK_MAGIC: &[u8; 4] = b"RYUK";

/// Envelope overhead: magic + version + length + checksum.
const ENVELOPE_OVERHEAD: usize = 4 + 4 + 8 + 8;

/// How a stored chunk fails to decode. Every variant means "skip this
/// chunk and keep reading history" at the call site — never a fatal
/// storage error.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ChunkDecodeError {
    /// Fewer bytes than the envelope header, or a declared length the
    /// buffer cannot satisfy: a torn write, interrupted mid-commit.
    #[error("truncated chunk: {0} bytes")]
    Truncated(usize),
    /// Wrong magic: not a ryuk chunk at all.
    #[error("bad chunk magic")]
    BadMagic,
    /// A version this binary does not read (older or newer).
    #[error("unsupported chunk version: {0}")]
    UnsupportedVersion(u32),
    /// Payload bits changed after the checksum was written.
    #[error("chunk checksum mismatch")]
    ChecksumMismatch,
    /// Well-framed but unparsable payload.
    #[error("chunk payload is not valid JSON: {0}")]
    BadPayload(String),
}

/// FNV-1a 64: a 15-line, dependency-free integrity hash. Not
/// cryptographic — it catches torn writes and rot, not adversaries —
/// which is the actual threat model for a local profiler file.
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// The JSON payload inside the envelope. Timestamps live here (not just
/// in the store key) so a chunk stays self-describing if it ever moves
/// between backends.
#[derive(Debug, Serialize, Deserialize)]
struct ChunkPayload {
    start_nanos: u64,
    end_nanos: u64,
    samples: Vec<RawSample>,
}

/// A sealed run of consecutive observations, ready to persist or freshly
/// read. `start`/`end` bound the samples' monotonic timestamps;
/// counters inside stay cumulative — downsampling and range math derive
/// later exactly as they do on the live stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredChunk {
    /// First sample's monotonic capture time. Also the store key.
    pub start: MonotonicTimestamp,
    /// Last sample's monotonic capture time.
    pub end: MonotonicTimestamp,
    /// The observations, in capture order, cumulative counters intact.
    pub samples: Vec<RawSample>,
}

impl StoredChunk {
    /// Build from consecutive samples. Empty input is a programming bug
    /// at every call site (builders only seal non-empty buffers), so it
    /// fails loudly rather than persisting a meaningless chunk.
    pub fn new(samples: Vec<RawSample>) -> Self {
        assert!(!samples.is_empty(), "a chunk must hold at least one sample");
        let start = samples[0].timestamp;
        let end = samples[samples.len() - 1].timestamp;
        Self {
            start,
            end,
            samples,
        }
    }

    /// Serialize into the v1 envelope.
    pub fn encode(&self) -> Vec<u8> {
        let payload = serde_json::to_vec(&ChunkPayload {
            start_nanos: self.start.as_nanos(),
            end_nanos: self.end.as_nanos(),
            samples: self.samples.clone(),
        })
        .expect("RawSample serialization is infallible");
        let mut out = Vec::with_capacity(payload.len() + ENVELOPE_OVERHEAD);
        out.extend_from_slice(CHUNK_MAGIC);
        out.extend_from_slice(&CHUNK_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        out.extend_from_slice(&payload);
        out.extend_from_slice(&fnv1a64(&payload).to_le_bytes());
        out
    }

    /// Decode and verify one envelope. Every failure mode is an
    /// explicit variant — the reader maps all of them to "skip".
    pub fn decode(bytes: &[u8]) -> Result<Self, ChunkDecodeError> {
        if bytes.len() < ENVELOPE_OVERHEAD {
            return Err(ChunkDecodeError::Truncated(bytes.len()));
        }
        if &bytes[..4] != CHUNK_MAGIC {
            return Err(ChunkDecodeError::BadMagic);
        }
        let version = u32::from_le_bytes(bytes[4..8].try_into().expect("sliced length checked"));
        if version != CHUNK_FORMAT_VERSION {
            return Err(ChunkDecodeError::UnsupportedVersion(version));
        }
        let len =
            u64::from_le_bytes(bytes[8..16].try_into().expect("sliced length checked")) as usize;
        if bytes.len() < 16 + len + 8 {
            return Err(ChunkDecodeError::Truncated(bytes.len()));
        }
        let payload = &bytes[16..16 + len];
        let checksum = u64::from_le_bytes(
            bytes[16 + len..16 + len + 8]
                .try_into()
                .expect("length checked"),
        );
        if fnv1a64(payload) != checksum {
            return Err(ChunkDecodeError::ChecksumMismatch);
        }
        let decoded: ChunkPayload = serde_json::from_slice(payload)
            .map_err(|e| ChunkDecodeError::BadPayload(e.to_string()))?;
        Ok(Self {
            start: MonotonicTimestamp::from_nanos(decoded.start_nanos),
            end: MonotonicTimestamp::from_nanos(decoded.end_nanos),
            samples: decoded.samples,
        })
    }
}

/// HOT assembler: accumulates the live stream and seals a [`StoredChunk`]
/// every `capacity` samples. One minute at 1 Hz with the default —
/// small enough to bound loss on crash, large enough that persistence
/// costs one transaction per minute, not per second.
#[derive(Debug)]
pub struct ChunkBuilder {
    buf: Vec<RawSample>,
    capacity: usize,
}

impl ChunkBuilder {
    /// Buffer up to `capacity` samples per chunk; clamped to at least 1.
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    /// Accept one sample. Returns a sealed chunk exactly when the buffer
    /// reaches capacity — the caller persists it now, on the slow path,
    /// never inside the sampler's hot tick.
    pub fn push(&mut self, sample: RawSample) -> Option<StoredChunk> {
        self.buf.push(sample);
        if self.buf.len() >= self.capacity {
            Some(self.seal())
        } else {
            None
        }
    }

    /// Seal the trailing partial chunk at session end. `None` when
    /// nothing was staged — an empty tail persists nothing.
    pub fn finish(&mut self) -> Option<StoredChunk> {
        if self.buf.is_empty() {
            None
        } else {
            Some(self.seal())
        }
    }

    /// Staged but unsealed sample count (hot memory, for tests).
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether anything is staged.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    fn seal(&mut self) -> StoredChunk {
        StoredChunk::new(std::mem::take(&mut self.buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_at(tick: u64, nanos: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick,
            cpu_ticks: Some(tick * 10),
            rss_bytes: Some(1_024),
            pss_bytes: None,
            voluntary_ctxsw: Some(tick),
            nonvoluntary_ctxsw: Some(0),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    /// Envelope round trip preserves bounds, order, and counters.
    #[test]
    fn chunk_round_trip() {
        let samples: Vec<RawSample> = (0..5).map(|t| sample_at(t, t * 1_000)).collect();
        let chunk = StoredChunk::new(samples.clone());
        assert_eq!(chunk.start.as_nanos(), 0);
        assert_eq!(chunk.end.as_nanos(), 4_000);
        let back = StoredChunk::decode(&chunk.encode()).expect("decode own encoding");
        assert_eq!(back, chunk);
        assert_eq!(back.samples, samples);
    }

    /// Every corruption shape skips cleanly with its own variant:
    /// truncation, bad magic, unknown version, flipped payload bit, and
    /// valid framing around garbage JSON.
    #[test]
    fn corruption_shapes_skip_with_distinct_errors() {
        let good = StoredChunk::new(vec![sample_at(0, 0)]).encode();

        assert!(matches!(
            StoredChunk::decode(&good[..10]),
            Err(ChunkDecodeError::Truncated(_))
        ));

        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            StoredChunk::decode(&bad_magic),
            Err(ChunkDecodeError::BadMagic)
        );

        let mut bad_version = good.clone();
        bad_version[4..8].copy_from_slice(&99u32.to_le_bytes());
        assert_eq!(
            StoredChunk::decode(&bad_version),
            Err(ChunkDecodeError::UnsupportedVersion(99))
        );

        let mut flipped = good.clone();
        // Envelope: 4 magic + 4 version + 8 length + payload + 8
        // checksum, so the last payload byte sits 9 back from the end.
        let last_payload = flipped.len() - 8 - 1;
        flipped[last_payload] ^= 0x01;
        assert_eq!(
            StoredChunk::decode(&flipped),
            Err(ChunkDecodeError::ChecksumMismatch)
        );

        // Well-framed garbage: recompute framing around non-JSON bytes.
        let garbage = b"not json at all";
        let mut framed = Vec::new();
        framed.extend_from_slice(b"RYUK");
        framed.extend_from_slice(&1u32.to_le_bytes());
        framed.extend_from_slice(&(garbage.len() as u64).to_le_bytes());
        framed.extend_from_slice(garbage);
        framed.extend_from_slice(&fnv1a64(garbage).to_le_bytes());
        assert!(matches!(
            StoredChunk::decode(&framed),
            Err(ChunkDecodeError::BadPayload(_))
        ));
    }

    /// The builder seals exactly on capacity and returns the partial
    /// tail from `finish`; an empty builder finishes to nothing.
    #[test]
    fn builder_seals_on_capacity_and_tail() {
        let mut builder = ChunkBuilder::new(3);
        assert!(builder.is_empty());
        assert!(builder.push(sample_at(0, 0)).is_none());
        assert!(builder.push(sample_at(1, 1)).is_none());
        let sealed = builder.push(sample_at(2, 2)).expect("seals on capacity");
        assert_eq!(sealed.samples.len(), 3);
        assert!(builder.is_empty());

        assert!(builder.push(sample_at(3, 3)).is_none());
        assert_eq!(builder.len(), 1);
        let tail = builder.finish().expect("partial tail seals");
        assert_eq!(tail.samples.len(), 1);

        let mut empty = ChunkBuilder::new(3);
        assert!(empty.finish().is_none());
    }
}
