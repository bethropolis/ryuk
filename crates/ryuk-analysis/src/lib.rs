pub mod anomaly;
pub mod baseline;
pub mod comparability;
pub mod comparison;
pub mod divergence;
pub mod history;
pub mod range;
pub mod summary;
pub mod timeline;

pub use anomaly::{
    AnalyzedWindow, AnomalyMarker, AnomalyMetric, EvidenceRange, detect_baseline_deviations,
    detect_z_score_excursions,
};
pub use baseline::{BASELINE_FORMAT_VERSION, Baseline, BaselineError};
pub use comparability::{
    Comparability, ComparabilityCheck, MetricConfidence, ProvenanceFact, Stance, Verdict, assess,
    diff_provenance,
};
pub use comparison::{MeasurementDelta, SummaryComparison, compare_summaries};
pub use divergence::{
    DIVERGENCE_BUCKETS, DIVERGENCE_THRESHOLD, DivergenceRegion, DivergenceReport,
    DivergenceUnavailable, MAX_DIVERGENCE_POINTS, detect_divergence,
};
pub use history::{RangeAnalysis, summarize_range, summarize_wall_range};
pub use range::wall_range_to_monotonic;
pub use summary::{
    ContextSwitchSummary, CounterSummary, CpuSummary, IoSummary, MemoryMetric, MemorySummary,
    WindowSummary, summarize,
};
pub use timeline::{TimelinePoint, timeline};
