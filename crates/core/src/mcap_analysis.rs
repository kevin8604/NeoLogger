use crate::mcap::{topics_query, McapBag};
use crate::Severity;
use chrono::{DateTime, Utc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McapClock {
    HeaderStamp,
    LogTime,
    PublishTime,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct McapPoint {
    pub time_ns: i64,
    pub value: f64,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub struct McapSeries {
    pub topic: String,
    pub field: String,
    pub clock: McapClock,
    pub points: Vec<McapPoint>,
}

impl McapSeries {
    pub fn bounds(&self) -> Option<(i64, i64)> {
        time_bounds(&self.points)
    }

    pub fn value_bounds(&self) -> Option<(f64, f64)> {
        value_bounds(&self.points)
    }
}

pub fn series(bag: &McapBag, topic: &str, field: &str, clock: McapClock) -> McapSeries {
    let mut points = Vec::new();
    let Some(field_id) = bag.field_id(field) else {
        return McapSeries {
            topic: topic.to_string(),
            field: field.to_string(),
            clock,
            points,
        };
    };
    for line in 0..bag.len() {
        if bag.topic(line) != topic {
            continue;
        }
        let Some(value) = bag
            .number_by_id(line, field_id)
            .filter(|value| value.is_finite())
        else {
            continue;
        };
        let (log, publish, stamp) = bag.timestamps(line);
        let time_ns = match clock {
            McapClock::HeaderStamp => {
                if stamp > 0 {
                    stamp
                } else {
                    log
                }
            }
            McapClock::LogTime => log,
            McapClock::PublishTime => {
                if publish > 0 {
                    publish
                } else {
                    log
                }
            }
        };
        if time_ns > 0 {
            points.push(McapPoint {
                time_ns,
                value,
                line,
            });
        }
    }
    points.sort_by_key(|point| (point.time_ns, point.line));
    McapSeries {
        topic: topic.to_string(),
        field: field.to_string(),
        clock,
        points,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct McapTimingPoint {
    pub time_ns: i64,
    pub start_ns: i64,
    pub line: usize,
    pub interval_ns: i64,
    pub hz: f64,
    pub late: bool,
}

#[derive(Clone, Debug)]
pub struct McapTiming {
    pub topic: String,
    pub clock: McapClock,
    pub points: Vec<McapTimingPoint>,
    pub p50_ns: Option<f64>,
    pub p95_ns: Option<f64>,
    pub p99_ns: Option<f64>,
    pub max_gap_ns: i64,
    pub max_late_run: usize,
}

pub fn topic_timing(bag: &McapBag, topic: &str, clock: McapClock, late_factor: f64) -> McapTiming {
    let mut samples = Vec::new();
    for line in 0..bag.len() {
        if bag.topic(line) != topic {
            continue;
        }
        let (log, publish, stamp) = bag.timestamps(line);
        let time_ns = clock_time(clock, log, publish, stamp);
        if time_ns > 0 {
            samples.push((time_ns, line));
        }
    }
    samples.sort_unstable();
    timing_from_samples(topic, clock, &samples, late_factor)
}

fn timing_from_samples(
    topic: &str,
    clock: McapClock,
    samples: &[(i64, usize)],
    late_factor: f64,
) -> McapTiming {
    let mut intervals = Vec::new();
    for pair in samples.windows(2) {
        let interval_ns = pair[1].0.saturating_sub(pair[0].0);
        if interval_ns > 0 {
            intervals.push(interval_ns);
        }
    }
    let p50_ns = percentile_i64(&intervals, 0.50);
    let p95_ns = percentile_i64(&intervals, 0.95);
    let p99_ns = percentile_i64(&intervals, 0.99);
    let threshold = p50_ns
        .zip(Some(late_factor))
        .filter(|(_, factor)| factor.is_finite() && *factor >= 1.0)
        .map(|(period, factor)| period * factor);
    let mut points = Vec::new();
    let mut late_run = 0usize;
    let mut max_late_run = 0usize;
    let mut max_gap_ns = 0;
    for pair in samples.windows(2) {
        let interval_ns = pair[1].0.saturating_sub(pair[0].0);
        if interval_ns <= 0 {
            continue;
        }
        let late = threshold.is_some_and(|threshold| interval_ns as f64 > threshold);
        late_run = if late { late_run + 1 } else { 0 };
        max_late_run = max_late_run.max(late_run);
        max_gap_ns = max_gap_ns.max(interval_ns);
        points.push(McapTimingPoint {
            time_ns: pair[1].0,
            start_ns: pair[0].0,
            line: pair[1].1,
            interval_ns,
            hz: 1e9 / interval_ns as f64,
            late,
        });
    }
    McapTiming {
        topic: topic.to_string(),
        clock,
        points,
        p50_ns,
        p95_ns,
        p99_ns,
        max_gap_ns,
        max_late_run,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McapClockPoint {
    pub line: usize,
    pub order_ns: i64,
    pub log_ns: i64,
    pub publish_ns: i64,
    pub stamp_ns: i64,
    pub data_to_log_ns: Option<i64>,
    pub publish_to_log_ns: Option<i64>,
}

pub fn clock_points(bag: &McapBag, topic: Option<&str>) -> Vec<McapClockPoint> {
    let mut points = Vec::new();
    for line in 0..bag.len() {
        if topic.is_some_and(|topic| bag.topic(line) != topic) || bag.topic(line).is_empty() {
            continue;
        }
        let (log, publish, stamp) = bag.timestamps(line);
        if log <= 0 {
            continue;
        }
        points.push(McapClockPoint {
            line,
            order_ns: if stamp > 0 { stamp } else { log },
            log_ns: log,
            publish_ns: publish,
            stamp_ns: stamp,
            data_to_log_ns: (stamp > 0).then(|| log.saturating_sub(stamp)),
            publish_to_log_ns: (publish > 0).then(|| log.saturating_sub(publish)),
        });
    }
    points.sort_by_key(|point| (point.order_ns, point.line));
    points
}

#[derive(Clone, Copy, Debug, Default)]
pub struct McapBiasSummary {
    pub samples: usize,
    pub data_p50_ns: Option<f64>,
    pub data_p95_ns: Option<f64>,
    pub data_p99_ns: Option<f64>,
    pub data_max_abs_ns: i64,
    pub negative_data: usize,
    pub publish_p50_ns: Option<f64>,
    pub publish_p95_ns: Option<f64>,
    pub publish_p99_ns: Option<f64>,
    pub publish_max_abs_ns: i64,
    pub negative_publish: usize,
}

pub fn clock_bias(points: &[McapClockPoint]) -> McapBiasSummary {
    let data: Vec<f64> = points
        .iter()
        .filter_map(|point| point.data_to_log_ns.map(|ns| ns as f64))
        .collect();
    let publish: Vec<f64> = points
        .iter()
        .filter_map(|point| point.publish_to_log_ns.map(|ns| ns as f64))
        .collect();
    McapBiasSummary {
        samples: points.len(),
        data_p50_ns: percentile(&data, 0.50),
        data_p95_ns: percentile(&data, 0.95),
        data_p99_ns: percentile(&data, 0.99),
        data_max_abs_ns: points
            .iter()
            .filter_map(|point| point.data_to_log_ns)
            .map(i64::unsigned_abs)
            .max()
            .map_or(0, |value| value.min(i64::MAX as u64) as i64),
        negative_data: points
            .iter()
            .filter(|point| point.data_to_log_ns.is_some_and(|ns| ns < 0))
            .count(),
        publish_p50_ns: percentile(&publish, 0.50),
        publish_p95_ns: percentile(&publish, 0.95),
        publish_p99_ns: percentile(&publish, 0.99),
        publish_max_abs_ns: points
            .iter()
            .filter_map(|point| point.publish_to_log_ns)
            .map(i64::unsigned_abs)
            .max()
            .map_or(0, |value| value.min(i64::MAX as u64) as i64),
        negative_publish: points
            .iter()
            .filter(|point| point.publish_to_log_ns.is_some_and(|ns| ns < 0))
            .count(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McapEvent {
    pub time_ns: i64,
    pub line: usize,
    pub topic: u16,
    pub severity: Severity,
}

pub fn events(bag: &McapBag, topics: &[String], clock: McapClock) -> Vec<McapEvent> {
    let mut points = Vec::new();
    for line in 0..bag.len() {
        let topic = bag.topic(line);
        if topic.is_empty() || !topics.iter().any(|selected| selected == topic) {
            continue;
        }
        let (log, publish, stamp) = bag.timestamps(line);
        let time_ns = clock_time(clock, log, publish, stamp);
        if time_ns <= 0 {
            continue;
        }
        let channel = topics
            .iter()
            .position(|selected| selected == topic)
            .unwrap_or(0) as u16;
        points.push(McapEvent {
            time_ns,
            line,
            topic: channel,
            severity: bag.severity(line),
        });
    }
    points.sort_by_key(|point| (point.time_ns, point.line));
    points
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum McapAnomalyKind {
    OutOfRange,
    RateSpike,
    MessageGap,
    FieldStuck,
    PeriodJump,
}

#[derive(Clone, Copy, Debug)]
pub struct McapAnomalyRules {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub max_rate_per_s: Option<f64>,
    pub max_gap_ns: Option<i64>,
    pub stuck_samples: usize,
    pub period_factor: f64,
}

impl Default for McapAnomalyRules {
    fn default() -> Self {
        Self {
            min: None,
            max: None,
            max_rate_per_s: None,
            max_gap_ns: Some(1_000_000_000),
            stuck_samples: 3,
            period_factor: 3.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct McapAnomaly {
    pub kind: McapAnomalyKind,
    pub topic: String,
    pub field: Option<String>,
    pub start_ns: i64,
    pub end_ns: i64,
    pub line: usize,
    pub value: Option<f64>,
    pub detail: String,
}

pub fn detect_anomalies(
    bag: &McapBag,
    selected: &[McapSeries],
    rules: &McapAnomalyRules,
) -> Vec<McapAnomaly> {
    let mut found = Vec::new();
    let mut timed_topics = Vec::new();
    for data in selected {
        let mut stuck_start = 0usize;
        let mut stuck_len = 0usize;
        let mut stuck_reported = false;
        for (idx, point) in data.points.iter().enumerate() {
            if rules.min.is_some_and(|min| point.value < min)
                || rules.max.is_some_and(|max| point.value > max)
            {
                found.push(McapAnomaly {
                    kind: McapAnomalyKind::OutOfRange,
                    topic: data.topic.clone(),
                    field: Some(data.field.clone()),
                    start_ns: point.time_ns,
                    end_ns: point.time_ns,
                    line: point.line,
                    value: Some(point.value),
                    detail: format!("{}={} 越过配置阈值", data.field, point.value),
                });
            }
            if idx > 0 {
                let previous = data.points[idx - 1];
                let dt = point.time_ns.saturating_sub(previous.time_ns);
                if dt > 0
                    && rules.max_rate_per_s.is_some_and(|max_rate| {
                        max_rate.is_finite()
                            && max_rate >= 0.0
                            && (point.value - previous.value).abs() * 1e9 / dt as f64 > max_rate
                    })
                {
                    found.push(McapAnomaly {
                        kind: McapAnomalyKind::RateSpike,
                        topic: data.topic.clone(),
                        field: Some(data.field.clone()),
                        start_ns: previous.time_ns,
                        end_ns: point.time_ns,
                        line: point.line,
                        value: Some(point.value),
                        detail: format!(
                            "{} 变化率 {:.3}/s",
                            data.field,
                            (point.value - previous.value).abs() * 1e9 / dt as f64
                        ),
                    });
                }
            }
            if idx > 0 && point.value == data.points[idx - 1].value {
                if stuck_len == 0 {
                    stuck_start = idx - 1;
                }
                stuck_len += 1;
            } else {
                stuck_len = 0;
                stuck_reported = false;
            }
            if rules.stuck_samples >= 2 {
                let needed = rules.stuck_samples;
                if stuck_len + 1 >= needed && !stuck_reported {
                    stuck_reported = true;
                    found.push(McapAnomaly {
                        kind: McapAnomalyKind::FieldStuck,
                        topic: data.topic.clone(),
                        field: Some(data.field.clone()),
                        start_ns: data.points[stuck_start].time_ns,
                        end_ns: point.time_ns,
                        line: point.line,
                        value: Some(point.value),
                        detail: format!("{} 连续 {} 个样本未变化", data.field, stuck_len + 1),
                    });
                }
            }
        }
        if !timed_topics.iter().any(|(topic, _)| topic == &data.topic) {
            timed_topics.push((data.topic.clone(), data.clock));
        }
    }

    for (topic, clock) in timed_topics {
        let timing = topic_timing(bag, &topic, clock, rules.period_factor);
        let intervals: Vec<f64> = timing
            .points
            .iter()
            .map(|point| point.interval_ns as f64)
            .collect();
        let period = percentile(&intervals, 0.50).unwrap_or(0.0);
        for point in &timing.points {
            let start_ns = point.start_ns;
            if rules
                .max_gap_ns
                .is_some_and(|max_gap| point.interval_ns > max_gap)
            {
                found.push(McapAnomaly {
                    kind: McapAnomalyKind::MessageGap,
                    topic: topic.clone(),
                    field: None,
                    start_ns,
                    end_ns: point.time_ns,
                    line: point.line,
                    value: None,
                    detail: format!("消息间隔 {:.3}s", point.interval_ns as f64 / 1e9),
                });
            }
            if intervals.len() >= 2
                && period > 0.0
                && rules.period_factor.is_finite()
                && rules.period_factor >= 1.0
            {
                let ratio = point.interval_ns as f64 / period;
                if ratio > rules.period_factor || 1.0 / ratio > rules.period_factor {
                    found.push(McapAnomaly {
                        kind: McapAnomalyKind::PeriodJump,
                        topic: topic.clone(),
                        field: None,
                        start_ns,
                        end_ns: point.time_ns,
                        line: point.line,
                        value: None,
                        detail: format!(
                            "周期 {:.3}s，相对中位数 {:.2}×",
                            point.interval_ns as f64 / 1e9,
                            ratio
                        ),
                    });
                }
            }
        }
    }
    found.sort_by_key(|anomaly| (anomaly.start_ns, anomaly.line, anomaly.kind));
    found
}

pub fn time_range_query(start_ns: i64, end_ns: i64, topics: &[String], clock: McapClock) -> String {
    let clock = match clock {
        McapClock::HeaderStamp => "header",
        McapClock::LogTime => "log",
        McapClock::PublishTime => "publish",
    };
    let mut terms = vec![format!(
        "\"mcap-time:{clock}:{}..{}\"",
        format_ts_ns(start_ns),
        format_ts_ns(end_ns)
    )];
    let topic_query = topics_query(topics);
    if !topic_query.is_empty() {
        terms.push(topic_query);
    }
    terms.join(" ")
}

fn format_ts_ns(nanos: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(nanos)
        .format("%Y-%m-%d %H:%M:%S%.9f")
        .to_string()
}

pub(crate) fn clock_time(clock: McapClock, log: i64, publish: i64, stamp: i64) -> i64 {
    match clock {
        McapClock::HeaderStamp => {
            if stamp > 0 {
                stamp
            } else {
                log
            }
        }
        McapClock::LogTime => log,
        McapClock::PublishTime => {
            if publish > 0 {
                publish
            } else {
                log
            }
        }
    }
}

fn time_bounds(points: &[McapPoint]) -> Option<(i64, i64)> {
    if points.is_empty() {
        return None;
    }
    Some((
        points.iter().map(|point| point.time_ns).min()?,
        points.iter().map(|point| point.time_ns).max()?,
    ))
}

fn value_bounds(points: &[McapPoint]) -> Option<(f64, f64)> {
    let mut iter = points
        .iter()
        .map(|point| point.value)
        .filter(|value| value.is_finite());
    let first = iter.next()?;
    let mut min = first;
    let mut max = first;
    for value in iter {
        min = min.min(value);
        max = max.max(value);
    }
    Some((min, max))
}

fn percentile(values: &[f64], quantile: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let position = (sorted.len() - 1) as f64 * quantile.clamp(0.0, 1.0);
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    Some(sorted[lower] + (sorted[upper] - sorted[lower]) * position.fract())
}

fn percentile_i64(values: &[i64], quantile: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let position = (sorted.len() - 1) as f64 * quantile.clamp(0.0, 1.0);
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    Some(sorted[lower] as f64 + (sorted[upper] - sorted[lower]) as f64 * position.fract())
}
