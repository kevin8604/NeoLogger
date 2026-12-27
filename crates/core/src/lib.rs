mod row_set;
pub use row_set::RowSet;
pub mod bits;
pub mod correlate;
pub mod filter;
pub mod matcher;
pub mod mcap;
pub mod mcap_analysis;
pub mod merge;
pub mod persist;
pub mod plugin;
pub mod session;
pub mod source;
pub mod style;
pub mod text;
pub mod time;

pub use bits::Bitmap;
pub use correlate::{correlation_ids, line_has_id, CorrelationId};
pub use filter::{invert_query, parse_query, Filter, MatchCtx, Query};
pub use mcap::{
    sorted_topics, topics_query, HistoryKind, McapCatalog, McapHealth, McapNode, McapPayload,
    McapPayloadKind, McapProp, McapTopic, McapTopicSort,
};
pub use mcap_analysis::{
    clock_bias, clock_points, detect_anomalies, events, series, time_range_query, topic_timing,
    McapAnomaly, McapAnomalyKind, McapAnomalyRules, McapBiasSummary, McapClock, McapClockPoint,
    McapEvent, McapPoint, McapSeries, McapTiming, McapTimingPoint,
};
pub use persist::{MatcherSnapshot, SessionSnapshot};
pub use plugin::{PluginRegistry, Severity};
pub use session::{
    Base, BitRows, BitsSource, ReloadMode, ReloadReport, Rows, Session, ViewId, ViewNode,
};
pub use source::{DocId, LineRef, LogDoc, TextEncoding};
pub use style::{HighlightRule, Rgb, RowStyle, RuleScope, StyledSpan, TextStyle};
pub use time::format_ts;
