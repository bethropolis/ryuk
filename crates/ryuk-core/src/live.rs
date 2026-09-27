//! The live-observation wire protocol: what a running session tells a viewer.
//!
//! A durable chunk is flushed to storage every `DEFAULT_CHUNK_CAPACITY`
//! samples, so a reader polling the store sees history that is already a
//! minute old — and cannot read it at all while the session holds the
//! database's writer lock. This module is the other path: the same
//! observations, published the moment they are captured, for whoever is
//! watching right now.
//!
//! # Framing
//!
//! One JSON object per line, newline-delimited, each carrying its protocol
//! version and a tag:
//!
//! ```text
//! {"v":1,"t":"header","pid":1337,…}
//! {"v":1,"t":"sample","samples":[…],"dropped":0}
//! {"v":1,"t":"final","outcome":"…","samples":42}
//! ```
//!
//! JSON rather than a packed binary codec, deliberately: the stream is
//! low-rate (one line per sample tick), and being able to watch a live
//! session with `nc` and `jq` is worth more here than the bytes it costs.
//! Line framing means a reader never has to guess where a record ends.
//!
//! # What is *not* on the wire
//!
//! Derived numbers. A packet carries cumulative counters exactly as
//! [`RawSample`] stores them; CPU percentages, rates, and percentiles are
//! computed by the viewer, from consecutive pairs, at whatever cadence it
//! likes (AGENTS.md §3.4, §23). A producer that published its own
//! arithmetic would freeze one interpretation of the data into the
//! protocol and make it impossible to re-derive honestly later.
//!
//! # Honesty rules
//!
//! Absence is never zero. `None` stays `None` across the wire; loss is
//! reported as a count (`dropped`, `lost_events`, `unpaired`); and
//! `SchedulerSnapshot::p50_nanos` is computed from a bounded reservoir, so
//! it is an approximation and named as one while a session runs.

use serde::{Deserialize, Serialize};

use crate::sample::RawSample;
use crate::time::MonotonicTimestamp;

/// Protocol version this binary writes and reads.
///
/// Bump on any breaking change. A reader that meets a version it does not
/// know reports the mismatch and stops consuming rather than guessing at
/// fields — a misread observation is worse than a missing one.
pub const LIVE_VERSION: u32 = 1;

/// One record on the live stream.
///
/// Serialized with an internal tag so each line names its own kind, which
/// lets a new variant be added without breaking an older reader's framing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum LiveMessage {
    /// Sent once, immediately, when a client connects: who is being
    /// observed and how.
    Header(LiveHeader),
    /// One or more observations, cumulative counters intact.
    ///
    /// Batched rather than one-per-sample so a fast cadence does not turn
    /// into a syscall per sample per client.
    Samples(SampleBatch),
    /// Scheduler progress, sent when it changes materially.
    Scheduler(SchedulerSnapshot),
    /// A lifecycle event: comm change, suspected suspend.
    Event(LifecycleNotice),
    /// Capture lagged behind schedule. Sent while the run continues,
    /// because a stretched interval is exactly what a viewer should learn
    /// *before* the line jumps rather than after.
    Gap(SamplingGapNotice),
    /// The run ended. The last message on the stream, always.
    Final(FinalReport),
}

/// Who is being observed, and the facts a viewer needs to interpret
/// samples without reading the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveHeader {
    /// Observed process.
    pub pid: i32,
    /// Kernel start time, the half of process identity that survives PID
    /// reuse. A viewer that sees a mismatched pair is looking at a
    /// different process and must say so rather than merge the histories.
    pub process_start_time: u64,
    /// Target's `comm`.
    pub comm: String,
    /// Target's `cmdline`.
    pub cmdline: String,
    /// `CLOCK_MONOTONIC` at attach, so a viewer can label the axis in the
    /// same clock base as the samples instead of guessing.
    pub monotonic_start_nanos: u64,
    /// Wall-clock start, for display only. Rates come from the monotonic
    /// stamps, never from this.
    pub wall_start_secs: u64,
    /// `CLK_TCK`, needed to turn `cpu_ticks` into seconds. Sent by the
    /// producer because only it knows the kernel's value.
    pub clock_ticks_per_second: u64,
    /// Configured sampling interval, so a viewer can show a gap as a gap
    /// rather than as a suspiciously large interval.
    pub interval_nanos: u64,
    /// Where this session's durable history is being written, if anywhere.
    /// Lets a viewer switch to stored reads once the writer lock drops.
    pub store_path: Option<String>,
}

/// A batch of consecutive observations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SampleBatch {
    /// The observations, in capture order.
    pub samples: Vec<RawSample>,
    /// Frames this producer could not deliver to *this* client, cumulative
    /// for the connection. Nonzero means the viewer's line is missing
    /// observations, and it must say so rather than draw an unbroken
    /// history it does not have (AGENTS.md §20, §26).
    #[serde(default)]
    pub dropped: u64,
}

impl SampleBatch {
    /// One observation in its own batch.
    pub fn single(sample: RawSample) -> Self {
        Self {
            samples: vec![sample],
            dropped: 0,
        }
    }
}

/// Scheduler progress as of one moment.
///
/// Percentiles come from a bounded reservoir, not from every delay the
/// session has seen: a wakeup-heavy target produces delays faster than any
/// viewer can be handed them, and keeping them all would make the cost of
/// watching grow with the target's activity. That trade is why the fields
/// are named `*_nanos` from a sample, not `exact`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerSnapshot {
    /// Wakeup events observed, cumulative.
    pub wakeups: u64,
    /// Delays successfully paired with a switch-in, cumulative.
    pub paired: u64,
    /// Wakeups still unanswered. Counted, never folded into the rest.
    pub unpaired: u64,
    /// Median delay over the reservoir. `None` when nothing paired yet —
    /// absent, not zero.
    pub p50_nanos: Option<u64>,
    /// 99th percentile delay over the reservoir.
    pub p99_nanos: Option<u64>,
    /// Delay distribution in six fixed buckets, matching the shape the
    /// store persists in `ryuk_storage::SchedulerSummary` so a viewer can
    /// draw the same histogram before and after finalize. Named rather than
    /// linked: this crate cannot depend on the storage crate, which is
    /// where that type lives.
    pub buckets: [u64; 6],
    /// Events the source saw but could not deliver. After loss, exact
    /// totals are unknown, and the viewer must present counts as lower
    /// bounds.
    pub lost_events: u64,
}

/// A lifecycle event, as it happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleNotice {
    /// Sample tick the event was observed on.
    pub tick: u64,
    /// Event family: `comm` or `suspend`.
    pub kind: String,
    /// Human-readable detail.
    pub description: String,
}

/// An interval where capture lagged behind its schedule.
///
/// Sent live because a gap observed *during* a run is exactly the kind of
/// thing a viewer should see immediately: it means the line is about to
/// jump, and the jump is not the target's doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplingGapNotice {
    /// Tick of the sample before the stretched interval.
    pub after_tick: u64,
    /// The interval that should have elapsed.
    pub expected_nanos: u64,
    /// What actually elapsed.
    pub actual_nanos: u64,
}

/// How a live session ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinalReport {
    /// One-line outcome, matching the stored session record's wording.
    pub outcome: String,
    /// Observations captured, including any the pipeline dropped.
    pub samples: u64,
    /// `CLOCK_MONOTONIC` at finalize.
    pub monotonic_end_nanos: u64,
    /// Wall-clock end, display only.
    pub wall_end_secs: u64,
    /// Durable-history outcome: chunks written, samples persisted, and
    /// what failed to persist. A viewer shows this instead of implying the
    /// store holds everything the stream carried.
    pub store: Option<StoreProgress>,
}

/// What became durable, as opposed to what was merely observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreProgress {
    pub chunks_written: u64,
    pub samples_persisted: u64,
    /// Samples given up on: refused writes that had nowhere to wait, plus
    /// anything still held when the run ended. These are lost.
    pub unpersisted_samples: u64,
    /// Chunk writes that failed. A failure is *not* the same as a loss: a
    /// refused chunk is normally held and written moments later, so this
    /// can be non-zero while `unpersisted_samples` is zero.
    pub failed_chunk_writes: u64,
    /// Samples still held in the sink's bounded pending slot, owed but not
    /// yet written. Normally zero at finalize; non-zero means the run ended
    /// before the store accepted them.
    #[serde(default)]
    pub pending_samples: u64,
    /// Samples the pipeline dropped under backpressure. Evidence about the
    /// profiler, never about the target.
    pub dropped_samples: u64,
}

/// One wire line: a version, a payload, and a trailing newline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct WireLine {
    v: u32,
    #[serde(flatten)]
    message: LiveMessage,
}

/// Why a line could not be read.
///
/// Every variant means "skip it and keep reading". A malformed or
/// future-versioned line is a fact about the stream, not a reason to
/// discard the observations around it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LiveDecodeError {
    /// Not valid JSON, or not a `WireLine`.
    #[error("malformed live line: {0}")]
    Malformed(String),
    /// A version this binary does not speak.
    #[error("unsupported live protocol version: {0}")]
    UnsupportedVersion(u32),
}

/// Encode one message as a wire line, newline included.
pub fn encode(message: &LiveMessage) -> Vec<u8> {
    let line = WireLine {
        v: LIVE_VERSION,
        message: message.clone(),
    };
    let mut bytes = serde_json::to_vec(&line).unwrap_or_else(|_| {
        // Every field is a plain data type with no maps keyed by
        // non-string types and no NaN-bearing floats, so this cannot
        // happen; a minimal line beats a panic in an observer.
        br#"{"v":1,"t":"final","outcome":"live encoding failed","samples":0,"monotonic_end_nanos":0,"wall_end_secs":0,"store":null}"#.to_vec()
    });
    bytes.push(b'\n');
    bytes
}

/// Decode one wire line (with or without its trailing newline).
pub fn decode(line: &[u8]) -> Result<LiveMessage, LiveDecodeError> {
    let text =
        std::str::from_utf8(line).map_err(|error| LiveDecodeError::Malformed(error.to_string()))?;
    let parsed: WireLine = serde_json::from_str(text.trim_end_matches(['\r', '\n']))
        .map_err(|error| LiveDecodeError::Malformed(error.to_string()))?;
    if parsed.v != LIVE_VERSION {
        return Err(LiveDecodeError::UnsupportedVersion(parsed.v));
    }
    Ok(parsed.message)
}

/// A monotonic span a viewer can label, derived from a header and its
/// final report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveSpan {
    pub start: MonotonicTimestamp,
    pub end: Option<MonotonicTimestamp>,
}

impl LiveSpan {
    /// The span a session occupies: from attach to finalize, or to now
    /// while it still runs.
    pub fn new(header: &LiveHeader, final_report: Option<&FinalReport>) -> Self {
        Self {
            start: MonotonicTimestamp::from_nanos(header.monotonic_start_nanos),
            end: final_report
                .map(|report| MonotonicTimestamp::from_nanos(report.monotonic_end_nanos)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::NANOS_PER_SEC;

    fn sample(tick: u64, nanos: u64) -> RawSample {
        RawSample {
            timestamp: MonotonicTimestamp::from_nanos(nanos),
            tick,
            cpu_ticks: Some(tick * 10),
            rss_bytes: Some(4096),
            pss_bytes: None,
            voluntary_ctxsw: Some(3),
            nonvoluntary_ctxsw: Some(1),
            io_read_bytes: None,
            io_write_bytes: None,
            io_rchar_bytes: None,
            io_wchar_bytes: None,
        }
    }

    fn header() -> LiveHeader {
        LiveHeader {
            pid: 1337,
            process_start_time: 987_654_321,
            comm: "worker".to_string(),
            cmdline: "worker --serve".to_string(),
            monotonic_start_nanos: 5 * NANOS_PER_SEC,
            wall_start_secs: 1_700_000_000,
            clock_ticks_per_second: 100,
            interval_nanos: NANOS_PER_SEC,
            store_path: Some("/home/u/.local/share/ryuk/sessions/x.redb".to_string()),
        }
    }

    /// Every message survives a round trip, because a viewer that
    /// misreads a field reports numbers the profiler never measured.
    #[test]
    fn every_message_round_trips() {
        let messages = [
            LiveMessage::Header(header()),
            LiveMessage::Samples(SampleBatch::single(sample(0, 5 * NANOS_PER_SEC))),
            LiveMessage::Scheduler(SchedulerSnapshot {
                wakeups: 12,
                paired: 10,
                unpaired: 2,
                p50_nanos: Some(1_500),
                p99_nanos: Some(90_000),
                buckets: [1, 2, 3, 4, 1, 1],
                lost_events: 0,
            }),
            LiveMessage::Event(LifecycleNotice {
                tick: 7,
                kind: "comm".to_string(),
                description: "possible exec at tick 7".to_string(),
            }),
            LiveMessage::Final(FinalReport {
                outcome: "target exited after 42 sample(s)".to_string(),
                samples: 42,
                monotonic_end_nanos: 47 * NANOS_PER_SEC,
                wall_end_secs: 1_700_000_042,
                store: Some(StoreProgress {
                    chunks_written: 2,
                    samples_persisted: 42,
                    unpersisted_samples: 0,
                    failed_chunk_writes: 0,
                    pending_samples: 0,
                    dropped_samples: 0,
                }),
            }),
        ];
        for message in messages {
            let bytes = encode(&message);
            assert_eq!(bytes.last(), Some(&b'\n'), "lines must be delimited");
            assert_eq!(decode(&bytes).expect("round trip"), message);
        }
    }

    /// One line is one record: a viewer reading a stream must never have to
    /// guess where a message ends.
    #[test]
    fn one_message_per_line() {
        let mut stream = Vec::new();
        stream.extend(encode(&LiveMessage::Header(header())));
        stream.extend(encode(&LiveMessage::Samples(SampleBatch::single(sample(
            0, 0,
        )))));
        let text = String::from_utf8(stream).expect("utf-8");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            assert!(!line.contains('\n'));
            assert!(decode(line.as_bytes()).is_ok());
        }
    }

    /// Tag spelling is part of the protocol: the docs, and anyone reading
    /// the stream with `jq`, depend on `final` rather than serde's default
    /// `Final`.
    #[test]
    fn tags_are_lowercase_on_the_wire() {
        let bytes = encode(&LiveMessage::Final(FinalReport {
            outcome: "finished".to_string(),
            samples: 0,
            monotonic_end_nanos: 0,
            wall_end_secs: 0,
            store: None,
        }));
        let text = String::from_utf8(bytes).expect("utf-8");
        assert!(text.contains(r#""t":"final""#), "{text}");
        assert!(text.contains(r#""v":1"#), "{text}");
    }

    /// Uncollected fields must survive as absent, not as zero: "no data"
    /// and "zero bytes" are different claims about a target.
    #[test]
    fn absent_fields_stay_absent() {
        let batch = SampleBatch::single(sample(1, NANOS_PER_SEC));
        let back = match decode(&encode(&LiveMessage::Samples(batch))).expect("decode") {
            LiveMessage::Samples(batch) => batch,
            other => panic!("expected samples, got {other:?}"),
        };
        assert_eq!(back.samples[0].pss_bytes, None);
        assert_eq!(back.samples[0].io_read_bytes, None);
    }

    /// A scheduler snapshot with nothing paired yet carries no percentile.
    /// Zero would be a claim about the target's wakeup latency.
    #[test]
    fn unpaired_scheduler_data_has_no_percentiles() {
        let snapshot = SchedulerSnapshot {
            wakeups: 0,
            paired: 0,
            unpaired: 0,
            p50_nanos: None,
            p99_nanos: None,
            buckets: [0; 6],
            lost_events: 0,
        };
        let back = match decode(&encode(&LiveMessage::Scheduler(snapshot))).expect("decode") {
            LiveMessage::Scheduler(snapshot) => snapshot,
            other => panic!("expected scheduler, got {other:?}"),
        };
        assert_eq!(back.p50_nanos, None);
        assert_eq!(back.p99_nanos, None);
    }

    /// Loss is reported, never hidden: a viewer that dropped lines has to be
    /// able to say so.
    #[test]
    fn dropped_frames_survive_the_wire() {
        let batch = SampleBatch {
            samples: vec![sample(0, 0)],
            dropped: 17,
        };
        let back = match decode(&encode(&LiveMessage::Samples(batch))).expect("decode") {
            LiveMessage::Samples(batch) => batch,
            other => panic!("expected samples, got {other:?}"),
        };
        assert_eq!(back.dropped, 17);
    }

    /// A version this binary does not speak is refused outright. Guessing at
    /// an unknown layout would misread observations, which is worse than
    /// missing them.
    #[test]
    fn unknown_version_is_refused() {
        let line = br#"{"v":99,"t":"final","outcome":"x","samples":0,"monotonic_end_nanos":0,"wall_end_secs":0,"store":null}"#;
        assert_eq!(decode(line), Err(LiveDecodeError::UnsupportedVersion(99)));
    }

    /// Damaged input is a skip, not a crash: a torn line must not take down
    /// a viewer mid-session.
    #[test]
    fn malformed_lines_are_errors_not_panics() {
        for line in [
            &b"not json"[..],
            b"{}",
            br#"{"v":1}"#,
            br#"{"t":"header","v":1}"#,
        ] {
            assert!(matches!(decode(line), Err(LiveDecodeError::Malformed(_))));
        }
    }

    /// The live snapshot and the stored summary are both six fixed buckets,
    /// so a viewer's histogram keeps its meaning across the moment a
    /// session finalizes and the data source switches from stream to store.
    #[test]
    fn live_buckets_match_the_stored_summary_shape() {
        // Wakeups are the *total*: every wakeup either paired with a
        // switch-in or is still unanswered, so the three counts must
        // reconcile or a viewer would be showing contradictory numbers.
        let snapshot = SchedulerSnapshot {
            wakeups: 4,
            paired: 3,
            unpaired: 1,
            p50_nanos: Some(10),
            p99_nanos: Some(20),
            buckets: [1, 1, 1, 0, 0, 0],
            lost_events: 2,
        };
        let back = match decode(&encode(&LiveMessage::Scheduler(snapshot))).expect("decode") {
            LiveMessage::Scheduler(snapshot) => snapshot,
            other => panic!("expected scheduler, got {other:?}"),
        };
        // The stored `SchedulerSummary` in `ryuk-storage` is built from the
        // same six-bucket histogram and the same three counts; keeping the
        // shapes identical is what lets a TUI draw one histogram across
        // both sources.
        assert_eq!(back.buckets.len(), 6);
        assert_eq!(back.buckets.iter().sum::<u64>(), back.paired);
        assert_eq!(back.wakeups, back.paired + back.unpaired);
        assert_eq!(back.lost_events, 2);
    }

    /// A running session's span is open-ended; a finalized one is closed.
    #[test]
    fn span_is_open_until_the_run_ends() {
        let header = header();
        assert_eq!(LiveSpan::new(&header, None).end, None);
        let report = FinalReport {
            outcome: "finished".to_string(),
            samples: 3,
            monotonic_end_nanos: 9 * NANOS_PER_SEC,
            wall_end_secs: 1_700_000_004,
            store: None,
        };
        let span = LiveSpan::new(&header, Some(&report));
        assert_eq!(
            span.start,
            MonotonicTimestamp::from_nanos(5 * NANOS_PER_SEC)
        );
        assert_eq!(
            span.end,
            Some(MonotonicTimestamp::from_nanos(9 * NANOS_PER_SEC))
        );
    }
}
