//! Persisted projections of runtime events.

use ryuk_runtime::SessionEvent;
use ryuk_storage::SessionEventRecord;

/// Events kept in a session record. Bounded so an event storm cannot make
/// the index entry grow without limit; the dropped count records the rest.
pub(super) const MAX_PERSISTED_EVENTS: usize = 256;

/// Turn detected excursions into named evidence ranges for the session
/// record. Only ranges with a real interval are kept; a detector that
/// emitted no markers leaves the list empty rather than claiming that
/// nothing happened.
pub(crate) fn evidence_ranges_from_events(
    events: &[SessionEvent],
    run_start_nanos: u64,
) -> Vec<ryuk_storage::EvidenceRangeRecord> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::AnomalyDetected {
                tick,
                metric,
                description,
                start,
                end,
            } => {
                let start_nanos = start.as_nanos();
                let end_nanos = end.as_nanos();
                if end_nanos <= start_nanos {
                    return None;
                }
                Some(ryuk_storage::EvidenceRangeRecord {
                    name: format!("anomaly-{metric}-{tick}"),
                    reason: description.clone(),
                    start_nanos,
                    end_nanos,
                    start_offset_secs: start_nanos.saturating_sub(run_start_nanos) as f64
                        / 1_000_000_000.0,
                    end_offset_secs: end_nanos.saturating_sub(run_start_nanos) as f64
                        / 1_000_000_000.0,
                })
            }
            _ => None,
        })
        .collect()
}

pub(super) fn persisted_events(events: &[SessionEvent]) -> (Vec<SessionEventRecord>, u64) {
    let kept = events.len().min(MAX_PERSISTED_EVENTS);
    let records = events
        .iter()
        .take(kept)
        .map(|event| {
            let (kind, tick) = match event {
                SessionEvent::CommChanged { tick, .. } => ("comm", *tick),
                SessionEvent::SuspendSuspected { tick, .. } => ("suspend", *tick),
                SessionEvent::AnomalyDetected { tick, .. } => ("anomaly", *tick),
                SessionEvent::CaptureModeChanged { tick, .. } => ("capture", *tick),
            };
            SessionEventRecord {
                kind: kind.to_string(),
                tick,
                description: event.describe(),
            }
        })
        .collect();
    (
        records,
        u64::try_from(events.len().saturating_sub(kept)).unwrap_or(u64::MAX),
    )
}
