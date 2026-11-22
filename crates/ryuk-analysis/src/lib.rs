pub mod adaptive;
pub mod align;
pub mod anomaly;
pub mod baseline;
pub mod comparability;
pub mod comparison;
pub mod divergence;
pub mod fingerprint;
pub mod history;
pub mod policy;
pub mod range;
pub mod summary;
pub mod timeline;
pub mod window;

pub use adaptive::{AdaptiveDriver, AdaptivePolicy};
pub use align::{Aligned, NoSharedWindow, RunSide, SharedWindow, align};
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
    DivergenceUnavailable, MAX_DIVERGENCE_POINTS, detect_divergence, stride_points,
};
pub use fingerprint::{Fingerprint, FingerprintBucket, cosine as fingerprint_cosine};
pub use history::{RangeAnalysis, summarize_range, summarize_session, summarize_wall_range};
pub use policy::{AnomalyPolicy, StreamingDetector};
pub use range::wall_range_to_monotonic;
pub use summary::{
    ContextSwitchSummary, CounterSummary, CpuSummary, IoSummary, MemoryMetric, MemorySummary,
    WindowSummary, summarize,
};
pub use timeline::{TimelinePoint, timeline};
pub use window::{
    MAX_WINDOW_POINTS, MAX_WINDOW_REGIONS, WINDOW_BUCKETS, WINDOW_THRESHOLD, WindowComparison,
    WindowDivergence, compare_window, detect_window_divergence,
};
