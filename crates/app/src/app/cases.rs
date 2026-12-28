//! Background investigation tasks. Links use physical lines, never display ranks.
use super::*;
use crate::jobs::Job;
use neolog_core::{
    filter::{exact_term, log_template},
    session::ScanControl,
    LogDoc,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, VecDeque};

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(crate) enum Tool {
    #[default]
    Window,
    Compare,
    Trace,
    Rules,
    Link,
    Workspaces,
    Report,
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub(super) enum Kind {
    #[default]
    Streak,
    Timeout,
    Missing,
    Rate,
}
impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Streak => "连续失败",
            Self::Timeout => "响应超时",
            Self::Missing => "事件缺失",
            Self::Rate => "频率异常",
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Rule {
    kind: Kind,
    a: String,
    b: String,
    count: usize,
    seconds: f64,
    group: String,
    enabled: bool,
}
impl Default for Rule {
    fn default() -> Self {
        Self {
            kind: Kind::Streak,
            a: "error|fail".into(),
            b: "success|ok".into(),
            count: 3,
            seconds: 5.,
            group: String::new(),
            enabled: true,
        }
    }
}
impl Rule {
    fn compile(&self) -> Result<(SearchMatcher, Option<SearchMatcher>), String> {
        let options = SearchOptions {
            regex: true,
            ..Default::default()
        };
        let a = SearchMatcher::build(&self.a, options)?.ok_or("请填写事件 A")?;
        let b = if self.kind == Kind::Rate {
            None
        } else {
            SearchMatcher::build(&self.b, options)?
        };
        if matches!(self.kind, Kind::Timeout | Kind::Missing) && b.is_none() {
            return Err("请填写响应 B".into());
        }
        if !(0.001..=86400.).contains(&self.seconds) || !(1..=1000000).contains(&self.count) {
            return Err("规则阈值超出范围".into());
        }
        Ok((a, b))
    }
}
#[derive(Default)]
pub(super) struct Cases {
    pub open: bool,
    pub tool: Tool,
    at: Option<LineRef>,
    before: f64,
    after: f64,
    baseline: Option<ViewId>,
    target: Option<ViewId>,
    factor: f64,
    trace: String,
    thread: String,
    draft: Rule,
    pub rules: Vec<Rule>,
    error: String,
    pending: Option<Job<Result<Table, String>>>,
    links: HashMap<DocId, Vec<Link>>,
    live: Option<ViewId>,
    last: Option<(u64, Instant)>,
    last_idle: f64,
    live_scan: Option<Job<Result<RuleState, String>>>,
    alerts: Option<RuleState>,
    alert_count: usize,
}
enum Link {
    Source(LineRef, u64),
    Template(ViewId, String),
}
fn signature(s: &Session, l: LineRef) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.line_text(l).hash(&mut h);
    h.finish()
}
struct Table {
    doc: LogDoc,
    links: Vec<Link>,
}
struct Rows {
    title: String,
    text: String,
    links: Vec<Link>,
    times: Vec<i64>,
}
impl Rows {
    fn new(title: &str) -> Self {
        Self {
            title: title.into(),
            text: String::new(),
            links: vec![],
            times: vec![],
        }
    }
    fn push(&mut self, line: String, link: Link, t: Option<i64>) {
        self.text.push_str(&line.replace(['\n', '\r'], " "));
        self.text.push('\n');
        self.links.push(link);
        self.times.push(t.unwrap_or(neolog_core::time::UNKNOWN));
    }
    fn finish(self) -> Table {
        let mut doc = LogDoc::from_string(
            0,
            format!("{} · {}", self.title, self.links.len()),
            self.text,
        );
        doc.ephemeral = true;
        doc.set_owned(vec![true; self.links.len()]);
        doc.set_times(self.times);
        Table {
            doc,
            links: self.links,
        }
    }
}
fn check(token: &ScanControl, i: usize, n: usize) -> Result<(), String> {
    if i.is_multiple_of(1024) {
        token.report(i, n);
        if token.cancelled() {
            return Err("已取消".into());
        }
    }
    Ok(())
}
fn events(s: &Session, v: ViewId) -> impl Iterator<Item = LineRef> + '_ {
    (0..s.visible_len(v))
        .filter_map(move |i| s.line_ref(v, i))
        .filter(|&lr| s.event_head(lr) == lr)
}
fn stamp(t: Option<i64>) -> String {
    t.map_or_else(|| "无时间".into(), format_ts)
}
fn source(s: &Session, l: LineRef) -> String {
    format!(
        "{}:{}",
        s.doc(l.doc).unwrap().short_name(),
        l.line as u64 + 1
    )
}
fn compare(
    s: &Session,
    a: ViewId,
    b: ViewId,
    factor: f64,
    c: &ScanControl,
) -> Result<Table, String> {
    let mut groups = HashMap::<String, [usize; 2]>::new();
    let mut totals = [0usize; 2];
    for (side, v) in [a, b].into_iter().enumerate() {
        for (i, l) in events(s, v).enumerate() {
            check(c, i, s.visible_len(v))?;
            let key = log_template(s.plugin_for(l.doc), &s.line_text(l));
            groups.entry(key).or_default()[side] += 1;
            totals[side] += 1;
        }
    }
    if totals.contains(&0) {
        return Err("两个视图都需要至少一条事件".into());
    }
    let mut changes = vec![];
    for (key, [x, y]) in groups {
        let ratio = (y as f64 / totals[1] as f64) / (x as f64 / totals[0] as f64);
        let kind = if x == 0 {
            "新增"
        } else if y == 0 {
            "消失"
        } else if ratio >= factor {
            "升高"
        } else if ratio <= 1. / factor {
            "降低"
        } else {
            continue;
        };
        changes.push((kind, x, y, ratio, key))
    }
    changes.sort_by(|a, b| {
        a.0.cmp(b.0)
            .then(b.2.max(b.1).cmp(&a.2.max(a.1)))
            .then(a.4.cmp(&b.4))
    });
    let mut out = Rows::new("模板对比");
    for (kind, x, y, ratio, key) in changes {
        let change = if x == 0 || y == 0 {
            "—".into()
        } else {
            format!("{ratio:.3}×")
        };
        out.push(
            format!(
                "{kind}  正常 {x}/{} → 异常 {y}/{}  占比 {change}  {key}",
                totals[0], totals[1]
            ),
            Link::Template(if y == 0 { a } else { b }, key),
            None,
        )
    }
    Ok(out.finish())
}
fn thread(s: &Session, l: LineRef) -> Option<String> {
    let p = s.plugin_for(l.doc);
    let text = s.line_text(l);
    [
        "thread_id",
        "threadId",
        "thread",
        "tid",
        "thread_name",
        "线程",
    ]
    .iter()
    .find_map(|k| p.field(&text, k))
}
fn ids(s: &Session, l: LineRef) -> Vec<String> {
    let p = s.plugin_for(l.doc);
    let text = s.line_text(l);
    let mut values = neolog_core::correlation_ids(p, &text)
        .into_iter()
        .map(|i| i.value)
        .collect::<Vec<_>>();
    for k in [
        "traceId",
        "requestId",
        "trace_id",
        "request_id",
        "spanId",
        "parentSpanId",
        "parent_span_id",
    ] {
        if let Some(v) = p
            .field(&text, k)
            .filter(|v| !v.is_empty() && v != "-" && !values.contains(v))
        {
            values.push(v)
        }
    }
    values
}
struct Step {
    lr: LineRef,
    time: Option<i64>,
    ids: Vec<String>,
    thread: String,
}
fn trace(
    s: &Session,
    origin: LineRef,
    id: &str,
    tid: &str,
    range: (i64, i64),
    c: &ScanControl,
) -> Result<Table, String> {
    if tid.is_empty() && id.is_empty() {
        return Err("请选择关联 ID 或输入线程".into());
    }
    let mut steps = vec![];
    let mut by_id = HashMap::<String, Vec<usize>>::new();
    let mut queue = VecDeque::new();
    if !id.is_empty() {
        queue.push_back(id.to_string())
    }
    for d in s.docs().iter().filter(|d| !d.missing && !d.ephemeral) {
        let mut i = 0;
        while i < d.len() {
            if c.cancelled() {
                return Err("已取消".into());
            }
            let lr = LineRef::new(d.id, i);
            let (start, end) = d.event_bounds(i);
            i = end;
            let time = s.line_time(lr);
            if time.is_some_and(|t| t < range.0 || t > range.1) {
                continue;
            }
            let mut fields = vec![];
            for j in start..end {
                fields.extend(ids(s, LineRef::new(d.id, j)))
            }
            let name = thread(s, lr).unwrap_or_default();
            let same = !tid.is_empty() && d.id == origin.doc && name == tid;
            if fields.is_empty() && !same {
                continue;
            }
            if same && id.is_empty() {
                queue.extend(fields.iter().cloned())
            }
            for value in &fields {
                by_id.entry(value.clone()).or_default().push(steps.len())
            }
            steps.push(Step {
                lr,
                time,
                ids: fields,
                thread: name,
            });
        }
    }
    let mut linked = BTreeSet::new();
    while let Some(key) = queue.pop_front() {
        if let Some(indices) = by_id.remove(&key) {
            for idx in indices {
                if linked.insert(idx) {
                    queue.extend(steps[idx].ids.iter().cloned())
                }
            }
        }
    }
    let mut ordered = steps
        .into_iter()
        .enumerate()
        .filter(|(idx, r)| {
            linked.contains(idx)
                || (!tid.is_empty()
                    && r.lr.doc == origin.doc
                    && r.thread == tid
                    && r.ids.is_empty())
        })
        .collect::<Vec<_>>();
    ordered.sort_by_key(|(_, r)| (r.time.unwrap_or(i64::MAX), r.lr));
    let mut out = Rows::new("调用链");
    let mut prev = None;
    let mut first = None;
    for (i, (idx, r)) in ordered.into_iter().enumerate() {
        let elapsed = |base: Option<i64>| {
            r.time.zip(base).map_or_else(
                || "—".into(),
                |(t, p)| format!("{:.3}ms", t.saturating_sub(p) as f64 / 1e6),
            )
        };
        first = first.or(r.time);
        out.push(
            format!(
                "#{} {}  Δ{}  累计 {}  {}  {}  线程 {}  {}",
                i + 1,
                stamp(r.time),
                elapsed(prev.or(r.time)),
                elapsed(first),
                source(s, r.lr),
                if linked.contains(&idx) {
                    "关联 ID"
                } else {
                    "线程推断"
                },
                r.thread,
                s.line_text(r.lr)
            ),
            Link::Source(r.lr, signature(s, r.lr)),
            r.time,
        );
        prev = r.time;
    }
    Ok(out.finish())
}

type Buckets = HashMap<String, VecDeque<(i64, LineRef)>>;
#[derive(Default)]
struct RuleState {
    rev: u64,
    rows: usize,
    latest: Option<i64>,
    buckets: Vec<Buckets>,
    hits: usize,
    missing: usize,
}
fn evaluate(
    s: &Session,
    v: ViewId,
    rules: &[Rule],
    idle_ns: i64,
    c: &ScanControl,
) -> Result<Table, String> {
    let mut out = Rows::new("规则命中");
    scan_rules(
        s,
        v,
        rules,
        idle_ns,
        c,
        RuleState::default(),
        Some(&mut out),
    )?;
    Ok(out.finish())
}
// Reuse automata only if the previous visible rows are an intact prefix.
// Partial-line updates, reordering, rotation or a view edit force a full scan.
fn scan_rules(
    s: &Session,
    v: ViewId,
    rules: &[Rule],
    idle_ns: i64,
    c: &ScanControl,
    mut state: RuleState,
    mut result: Option<&mut Rows>,
) -> Result<RuleState, String> {
    let rev = s.rows_rev(v);
    let rows = s.visible_len(v);
    if state.rev != rev && s.appended_after(v) != Some((state.rev, state.rows)) {
        state = RuleState::default()
    }
    let mut lines = Vec::new();
    for i in state.rows..rows {
        check(c, i, rows)?;
        if let Some(l) = s.line_ref(v, i).filter(|&l| s.event_head(l) == l) {
            lines.push((s.line_time(l), l))
        }
    }
    lines.sort_by_key(|&(t, l)| (t.unwrap_or(i64::MAX), l));
    if lines
        .first()
        .and_then(|x| x.0)
        .zip(state.latest)
        .is_some_and(|(a, b)| a < b)
    {
        return scan_rules(s, v, rules, idle_ns, c, RuleState::default(), result);
    }
    state.rows = rows;
    state.rev = rev;
    state.latest = lines.iter().rev().find_map(|x| x.0).or(state.latest);
    let latest = state.latest.unwrap_or(0).saturating_add(idle_ns);
    state.missing = 0;
    state.buckets.resize_with(rules.len(), Default::default);
    for (rule_no, rule) in rules.iter().enumerate().filter(|(_, r)| r.enabled) {
        let (a, b) = rule.compile()?;
        let buckets = &mut state.buckets[rule_no];
        let span = (rule.seconds * 1e9) as i64;
        let mut hit = |lr: LineRef, detail: String, pending: bool| {
            if pending {
                state.missing += 1
            } else {
                state.hits += 1
            }
            let Some(out) = result.as_deref_mut() else {
                return;
            };
            let t = s.line_time(lr);
            out.push(
                format!(
                    "规则 {} · {}  {}  {}  {}  {}",
                    rule_no + 1,
                    rule.kind.label(),
                    stamp(t),
                    detail,
                    source(s, lr),
                    s.line_text(lr)
                ),
                Link::Source(lr, signature(s, lr)),
                t,
            )
        };
        for (i, &(t, lr)) in lines.iter().enumerate() {
            check(c, i, lines.len())?;
            if t.is_none() && rule.kind != Kind::Streak {
                continue;
            }
            let t = t.unwrap_or_default();
            let text = s.event_text(lr);
            let is_a = a.is_match(&text);
            let is_b = b.as_ref().is_some_and(|m| m.is_match(&text));
            if !is_a && !is_b && (rule.kind != Kind::Streak || b.is_some()) {
                continue;
            }
            let key = if rule.group.is_empty() {
                lr.doc.to_string()
            } else if let Some(value) = s.plugin_for(lr.doc).field(&text, &rule.group) {
                value
            } else {
                continue;
            };
            if !is_a && !buckets.contains_key(&key) {
                continue;
            }
            let q = buckets.entry(key).or_default();
            match rule.kind {
                Kind::Streak | Kind::Rate => {
                    if rule.kind == Kind::Streak && !is_a {
                        q.clear();
                        continue;
                    }
                    while q
                        .front()
                        .is_some_and(|(first, _)| t.saturating_sub(*first) > span)
                    {
                        q.pop_front();
                    }
                    q.push_back((t, lr));
                    if q.len() == rule.count {
                        hit(lr, format!("{} 次 / {}s", rule.count, rule.seconds), false)
                    }
                }
                Kind::Timeout | Kind::Missing => {
                    if is_b {
                        if let Some((start, from)) = q.pop_front() {
                            let delay = t.saturating_sub(start);
                            if delay > span && rule.kind == Kind::Timeout {
                                hit(
                                    from,
                                    format!("等待 {:.3}ms → {}", delay as f64 / 1e6, source(s, lr)),
                                    false,
                                )
                            }
                        }
                    }
                    if is_a {
                        q.push_back((t, lr))
                    }
                }
            }
        }
        if matches!(rule.kind, Kind::Missing | Kind::Timeout) {
            for &(start, lr) in buckets.values().flatten() {
                if latest.saturating_sub(start) >= span {
                    hit(lr, format!("{}s 内未收到响应", rule.seconds), true)
                }
            }
        }
    }
    Ok(state)
}
impl NeoLogApp {
    pub(super) fn trace_selection(&mut self, lr: LineRef, value: String) {
        self.case_open(Tool::Trace, Some(lr));
        self.cases.trace = value;
    }
    pub(super) fn case_open(&mut self, tool: Tool, at: Option<LineRef>) {
        if tool == Tool::Link {
            self.show_link(at);
            return;
        }
        if tool == Tool::Workspaces {
            self.spaces.open = true;
            return;
        }
        if tool == Tool::Report {
            self.export_case_report();
            return;
        }
        let p = &mut self.cases;
        p.at = at.or(self.selected);
        if p.before + p.after == 0. {
            p.before = 5.;
            p.after = 5.
        }
        p.trace.clear();
        p.thread.clear();
        if let Some(lr) = p.at {
            p.trace = ids(&self.session, lr)
                .into_iter()
                .next()
                .unwrap_or_default();
            p.thread = thread(&self.session, self.session.event_head(lr)).unwrap_or_default();
        }
        p.target = if tool == Tool::Rules {
            p.live.or_else(|| self.active.last().copied())
        } else {
            self.active.last().copied()
        };
        if p.baseline
            .is_none_or(|a| Some(a) == p.target || self.session.view(a).is_none())
        {
            p.baseline = self
                .session
                .roots()
                .iter()
                .copied()
                .find(|&a| Some(a) != p.target)
        }
        if p.factor < 1.01 {
            p.factor = 2.
        }
        p.error.clear();
        p.tool = tool;
        p.open = true;
    }
    pub(super) fn case_menu(&mut self, ui: &mut Ui) {
        for (tool, label) in [
            (Tool::Window, "提取故障时段…"),
            (Tool::Compare, "正常 / 异常对比…"),
            (Tool::Trace, "调用链分析…"),
            (Tool::Link, "联动 MCAP 属性与曲线"),
            (Tool::Rules, "组合异常规则…"),
            (Tool::Workspaces, "切换工作区…"),
            (Tool::Report, "导出排障报告…"),
        ] {
            if ui.button(label).clicked() {
                self.case_open(tool, None);
                ui.close_menu()
            }
        }
    }
    fn publish_table(&mut self, table: Table) {
        if table.links.is_empty() {
            self.status = "分析完成 · 无匹配事件".into();
            return;
        }
        let id = self.session.attach_prepared(table.doc);
        self.cases.links.insert(id, table.links);
        if let Some(v) = self.session.create_doc_view(id) {
            self.activate_root(v);
            self.status = "分析结果 · 双击行查看来源，临时标签可导出".into();
        }
    }
    pub(super) fn has_links(&self, v: ViewId) -> bool {
        self.session
            .view_docs(v)
            .iter()
            .any(|id| self.cases.links.contains_key(id))
    }
    pub(super) fn case_jump(&mut self, lr: LineRef) -> bool {
        let Some(link) = self
            .cases
            .links
            .get(&lr.doc)
            .and_then(|rows| rows.get(lr.line as usize))
        else {
            return false;
        };
        match link {
            Link::Source(l, expected) => {
                let l = *l;
                if self.session.doc(l.doc).is_some_and(|d| {
                    d.len() > l.line as usize && signature(&self.session, l) == *expected
                }) {
                    self.activate_doc_line(l.doc, l.line)
                } else {
                    self.status = "源文件已关闭或发生变化".into()
                }
            }
            Link::Template(v, key) => self.start_edit(Edit::Named(
                *v,
                exact_term("log.template", key),
                truncate_chars(key, 28),
                key.clone(),
                false,
            )),
        }
        true
    }
    fn run_case(&mut self) -> Result<(), String> {
        let p = &mut self.cases;
        let s = self.session.clone();
        let range = || {
            let l = p.at.ok_or("请先选中异常事件")?;
            let t = s.line_time(l).ok_or("该行没有时间戳")?;
            Ok::<_, String>((
                l,
                t.saturating_sub((p.before * 1e9).round() as i64),
                t.saturating_add((p.after * 1e9).round() as i64),
            ))
        };
        match p.tool {
            Tool::Window => {
                let (_, a, b) = range()?;
                let docs = s
                    .docs()
                    .iter()
                    .filter(|d| !d.ephemeral && !d.missing)
                    .map(|d| d.id)
                    .collect::<Vec<_>>();
                self.start_edit(Edit::Global(
                    docs,
                    format!("故障 · {}", format_ts(a)),
                    format!(
                        "{} order:time",
                        neolog_core::time_range_query(
                            a,
                            b.saturating_add(1),
                            &[],
                            neolog_core::McapClock::LogTime
                        )
                    ),
                ));
                return Ok(());
            }
            Tool::Compare => {
                let a = p.baseline.ok_or("请选择正常视图")?;
                let b = p.target.ok_or("请选择异常视图")?;
                if a == b {
                    return Err("请选择不同的视图".into());
                }
                let factor = p.factor;
                p.pending = Some(Job::start(move |c| compare(&s, a, b, factor, &c)));
            }
            Tool::Trace => {
                let (l, a, b) = range()?;
                let id = p.trace.trim().to_owned();
                let tid = p.thread.trim().to_owned();
                if id.is_empty() && tid.is_empty() {
                    return Err("请填写关联 ID 或线程".into());
                }
                p.pending = Some(Job::start(move |c| trace(&s, l, &id, &tid, (a, b), &c)));
            }
            Tool::Rules => {
                let v = p.target.ok_or("请选择分析视图")?;
                let mut rules = p.rules.clone();
                if rules.is_empty() {
                    p.draft.compile()?;
                    rules.push(p.draft.clone())
                }
                if !rules.iter().any(|r| r.enabled) {
                    return Err("请启用至少一条规则".into());
                }
                p.pending = Some(Job::start(move |c| evaluate(&s, v, &rules, 0, &c)));
            }
            _ => {}
        }
        Ok(())
    }
    pub(super) fn case_window(&mut self, ctx: &egui::Context) {
        if !self.cases.open {
            return;
        }
        let p = &mut self.cases;
        let mut open = true;
        let mut go = false;
        let mut changed = false;
        let s = &self.session;
        let choose = |ui: &mut Ui, label: &str, v: &mut Option<ViewId>| {
            egui::ComboBox::from_label(label)
                .width(280.)
                .selected_text(
                    v.and_then(|id| s.view(id))
                        .map_or("选择视图", |n| n.title.as_str()),
                )
                .show_ui(ui, |ui| {
                    for node in s.views() {
                        let name = s
                            .view_path(node.id)
                            .iter()
                            .filter_map(|&id| Some(s.view(id)?.title.as_str()))
                            .collect::<Vec<_>>()
                            .join(" / ");
                        ui.push_id(node.id, |ui| ui.selectable_value(v, Some(node.id), name));
                    }
                });
        };
        let title = match p.tool {
            Tool::Window => "提取故障时段",
            Tool::Compare => "正常 / 异常对比",
            Tool::Trace => "调用链分析",
            _ => "组合异常规则",
        };
        let mut body = |ui: &mut Ui| {
            match p.tool {
                Tool::Window | Tool::Trace => {
                    if let Some(l) =
                        p.at.filter(|l| s.doc(l.doc).is_some_and(|d| d.len() > l.line as usize))
                    {
                        ui.label(format!("{} · {}", source(s, l), stamp(s.line_time(l))));
                        if p.tool == Tool::Trace {
                            ui.horizontal(|ui| {
                                ui.label("关联 ID");
                                ui.text_edit_singleline(&mut p.trace);
                            });
                            ui.horizontal_wrapped(|ui| {
                                for id in ids(s, l) {
                                    if ui.small_button(&id).clicked() {
                                        p.trace = id
                                    }
                                }
                            });
                            ui.horizontal(|ui| {
                                ui.label("同文件线程");
                                ui.text_edit_singleline(&mut p.thread);
                            });
                            ui.small("按时间排序，串联同一事件里出现的 ID。线程推断单独标记，Δ 表示相邻事件间隔。");
                        } else {
                            ui.small("提取所有已打开的源文件，按校准时间排列，保留事件堆栈。");
                        }
                    } else {
                        ui.label("请先右键选中日志事件");
                    }
                    ui.horizontal(|ui| {
                        for (label, x) in [("前", &mut p.before), ("后", &mut p.after)] {
                            ui.label(label);
                            ui.add(
                                egui::DragValue::new(x)
                                    .speed(0.1)
                                    .range(0.0..=604800.)
                                    .suffix(" s"),
                            );
                        }
                        for sec in [1., 5., 30., 60.] {
                            if ui.small_button(format!("±{sec}s")).clicked() {
                                p.before = sec;
                                p.after = sec
                            }
                        }
                    });
                }
                Tool::Compare => {
                    choose(ui, "正常基线", &mut p.baseline);
                    choose(ui, "异常样本", &mut p.target);
                    ui.horizontal(|ui| {
                        ui.label("模板占比异常倍数");
                        ui.add(
                            egui::DragValue::new(&mut p.factor)
                                .range(1.01..=1000.)
                                .speed(0.1),
                        );
                    });
                    ui.small("按各自总事件数归一化，列出新增、消失及占比升降超过阈值的模板。双击查看原始事件。");
                }
                Tool::Rules => {
                    choose(ui, "检查范围", &mut p.target);
                    if p.live.is_some() && p.live != p.target {
                        p.live = p.target;
                        changed = true
                    }
                    let r = &mut p.draft;
                    ui.horizontal(|ui| {
                        for k in [Kind::Streak, Kind::Timeout, Kind::Missing, Kind::Rate] {
                            ui.selectable_value(&mut r.kind, k, k.label());
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label("A · 正则");
                        ui.text_edit_singleline(&mut r.a);
                    });
                    if r.kind != Kind::Rate {
                        ui.horizontal(|ui| {
                            ui.label(if r.kind == Kind::Streak {
                                "B · 重置（留空则任一非 A 重置）"
                            } else {
                                "B · 响应正则"
                            });
                            ui.text_edit_singleline(&mut r.b);
                        });
                    }
                    ui.horizontal(|ui| {
                        ui.label("窗口");
                        ui.add(
                            egui::DragValue::new(&mut r.seconds)
                                .speed(0.1)
                                .range(0.001..=86400.)
                                .suffix(" 秒"),
                        );
                        if matches!(r.kind, Kind::Streak | Kind::Rate) {
                            ui.add(
                                egui::DragValue::new(&mut r.count)
                                    .range(1..=1000000)
                                    .suffix(" 次"),
                            );
                        }
                        ui.label("分组");
                        ui.add(
                            TextEdit::singleline(&mut r.group)
                                .hint_text("默认按文件，或 request_id")
                                .desired_width(170.),
                        );
                    });
                    if ui.button("加入规则集").clicked() {
                        match r.compile() {
                            Ok(_) => {
                                p.rules.push(r.clone());
                                changed = true;
                                p.error.clear()
                            }
                            Err(e) => p.error = e,
                        }
                    }
                    let mut del = None;
                    egui::ScrollArea::vertical()
                        .max_height(148.)
                        .show(ui, |ui| {
                            for (i, r) in p.rules.iter_mut().enumerate() {
                                ui.push_id(i, |ui| {
                                    ui.horizontal(|ui| {
                                        changed |= ui
                                            .checkbox(
                                                &mut r.enabled,
                                                format!(
                                                    "{} · {} · {}s · {}",
                                                    i + 1,
                                                    r.kind.label(),
                                                    r.seconds,
                                                    truncate_chars(&r.a, 20)
                                                ),
                                            )
                                            .changed();
                                        if ui.small_button("载入").clicked() {
                                            p.draft = r.clone()
                                        }
                                        if ui.small_button("移除").clicked() {
                                            del = Some(i)
                                        }
                                    })
                                });
                            }
                        });
                    if let Some(i) = del {
                        p.rules.remove(i);
                        changed = true
                    }
                    ui.small("未加入规则时可直接试跑。启用跟随后，实时检查在状态栏显示命中数。");
                    let mut live = p.live.is_some();
                    if ui
                        .add_enabled(
                            !p.rules.is_empty(),
                            egui::Checkbox::new(&mut live, "实时检查所选视图"),
                        )
                        .changed()
                    {
                        p.live = if live { p.target } else { None };
                        changed = true
                    }
                }
                _ => {}
            }
            if !p.error.is_empty() {
                ui.colored_label(egui::Color32::LIGHT_RED, &p.error);
            }
            go = ui.button("在新标签中打开").clicked();
        };
        egui::Window::new(title)
            .open(&mut open)
            .default_width(460.)
            .show(ctx, &mut body);
        if changed {
            p.live_scan = None;
            p.last = None;
            p.alert_count = 0;
            p.alerts = None;
            if p.rules.is_empty() {
                p.live = None
            }
        }
        p.open = open;
        if changed {
            self.save_session(true)
        }
        if go {
            match self.run_case() {
                Ok(()) => self.cases.open = false,
                Err(e) => self.cases.error = e,
            }
        }
    }

    pub(super) fn poll_cases(&mut self, ctx: &egui::Context) {
        self.cases
            .links
            .retain(|id, _| self.session.doc(*id).is_some());
        if let Some(result) = self.cases.pending.as_ref().and_then(|j| j.poll(ctx)) {
            self.cases.pending = None;
            match result.and_then(|r| r) {
                Ok(t) => self.publish_table(t),
                Err(e) => self.status = e,
            }
        }
        let p = &mut self.cases;
        if p.live.is_some_and(|v| self.session.view(v).is_none()) {
            p.live = None;
            p.alerts = None;
            p.last = None;
            p.alert_count = 0
        }
        let Some(v) = p
            .live
            .filter(|&v| self.follow && self.session.view(v).is_some())
        else {
            p.live_scan = None;
            p.last = None;
            p.alerts = None;
            p.alert_count = 0;
            return;
        };
        let rev = self.session.rows_rev(v);
        if let Some(j) = &p.live_scan {
            if let Some(result) = j.poll(ctx) {
                p.live_scan = None;
                {
                    match result.and_then(|r| r) {
                        Ok(table) => {
                            p.alert_count = table.hits + table.missing;
                            p.alerts = Some(table);
                        }
                        Err(e) => {
                            self.status = e;
                            p.live = None;
                        }
                    }
                }
            }
            return;
        }
        let idle = match p.last {
            Some((r, when)) if r == rev => {
                let elapsed = when.elapsed();
                if !p.rules.iter().any(|rule| {
                    rule.enabled
                        && matches!(rule.kind, Kind::Missing | Kind::Timeout)
                        && elapsed.as_secs_f64() >= rule.seconds
                }) {
                    return;
                }
                if elapsed.as_secs_f64() - p.last_idle < 1.
                    || p.rules.iter().all(|r| r.seconds <= p.last_idle)
                {
                    return;
                }
                p.last_idle = elapsed.as_secs_f64();
                elapsed.as_nanos() as i64
            }
            _ => {
                p.last = Some((rev, Instant::now()));
                p.last_idle = 0.;
                0
            }
        };
        let s = self.session.clone();
        let rules = p.rules.clone();
        let prior = p.alerts.take().unwrap_or_default();
        p.live_scan = Some(Job::start(move |c| {
            scan_rules(&s, v, &rules, idle, &c, prior, None)
        }));
    }
    pub(super) fn case_status(&mut self, ui: &mut Ui) {
        if self.report.is_some() {
            if ui.small_button("报告生成中 · 取消").clicked() {
                self.report = None
            }
        } else if self.cases.pending.is_some() {
            if ui.small_button("分析中 · 取消").clicked() {
                self.cases.pending = None
            }
        } else if self.follow
            && self.cases.live.is_some()
            && ui
                .small_button(format!("规则 {}", self.cases.alert_count))
                .clicked()
        {
            if let Some(v) = self.cases.live {
                let rules = self.cases.rules.clone();
                let idle = (self.cases.last_idle * 1e9) as i64;
                let s = self.session.clone();
                self.cases.pending = Some(Job::start(move |c| evaluate(&s, v, &rules, idle, &c)));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn session() -> Session {
        Session::new(PluginRegistry::new(builtin_plugins()))
    }
    #[test]
    fn live_rules_reuse_prefix_and_reject_stale_links_after_rotation() {
        use std::io::Write;
        let mut s = session();
        let path = std::env::temp_dir().join(format!("neo-rules-live-{}.txt", std::process::id()));
        std::fs::write(&path, "10:00:00 fail\n10:00:01 fail\n").unwrap();
        let d = s.open_path(&path).unwrap();
        s.unpin_doc(d).unwrap();
        let v = s.create_doc_view(d).unwrap();
        let rules = [Rule::default()];
        let c = Default::default();
        let scan = |s: &Session, prior| scan_rules(s, v, &rules, 0, &c, prior, None).unwrap();
        let initial = scan(&s, Default::default());
        assert_eq!(initial.hits, 0);
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap(),
            "10:00:02 fail"
        )
        .unwrap();
        s.reload_doc(d, ReloadMode::Append).unwrap();
        let next = scan(&s, initial);
        assert_eq!(next.hits, 1);
        let table = evaluate(&s, v, &rules, 0, &c).unwrap();
        std::fs::write(&path, "10:00:00 ok\n10:00:01 ok\n10:00:02 ok\n").unwrap();
        s.reload_doc(d, ReloadMode::Rewrite).unwrap();
        assert_eq!(scan(&s, next).hits, 0);
        let mut app = NeoLogApp::with_session(s, vec![v], Default::default(), Default::default());
        app.publish_table(table);
        let result = app.active[0];
        assert!(app.case_jump(app.session.line_ref(result, 0).unwrap()));
        assert!(app.status.contains("发生变化"));
        assert_eq!(app.active[0], result);
        drop(app);
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn compares_normalized_frequencies_and_keeps_source() {
        let mut s = session();
        let a = s.open_text("good", "ok 1\nok 2\nok 3\nold\n");
        let b = s.open_text("bad", "ok 1\nnew\nnew\nnew\n");
        let va = s.create_doc_view(a).unwrap();
        let vb = s.create_doc_view(b).unwrap();
        let t = compare(&s, va, vb, 2., &Default::default()).unwrap();
        assert_eq!(t.links.len(), 3);
        assert!((0..3).any(|i| t.doc.line_text(i).contains("降低")));
        assert!(t
            .links
            .iter()
            .any(|l| matches!(l,Link::Template(v,key) if *v==va&&key=="old")));
    }
    #[test]
    fn trace_bridges_ids_thread_and_calibrated_clocks() {
        let mut s = session();
        let a = s.open_text(
            "one",
            "10:00:01 trace_id=abcd tid=42\n10:00:02 tid=42\n10:00:03 trace_id=other tid=42\n",
        );
        s.open_text(
            "two",
            "10:00:02 trace_id=abcd request_id=efgh\n10:00:04 request_id=efgh\n10:00:05 tid=42\n",
        );
        s.calibrate(a, -500_000_000, 0).unwrap();
        let first = s.doc(a).unwrap().time_at(0).unwrap();
        let t = trace(
            &s,
            LineRef::new(a, 0),
            "abcd",
            "42",
            (first, first + 10_000_000_000),
            &Default::default(),
        )
        .unwrap();
        assert_eq!(t.links.len(), 4);
        assert!(t.doc.line_text(1).contains("线程推断"));
        assert!(t.doc.line_text(3).contains("3500.000ms"));
    }
    #[test]
    fn group_rules_distinguish_missing_late_and_streaks() {
        let mut s = session();
        let d=s.open_text("rules","10:00:00 start req=1\n10:00:01 start req=2\n10:00:02 end req=2\n10:00:03 start req=3\n10:00:04 end req=1\n10:00:05 fail\n10:00:06 fail\n10:00:07 fail\n10:00:08 ok\n");
        let v = s.create_doc_view(d).unwrap();
        let base = Rule {
            a: "start".into(),
            b: "end".into(),
            group: "req".into(),
            seconds: 2.,
            ..Default::default()
        };
        for (kind, n) in [
            (Kind::Missing, 1),
            (Kind::Timeout, 2),
            (Kind::Streak, 1),
            (Kind::Rate, 1),
        ] {
            let r = if matches!(kind, Kind::Missing | Kind::Timeout) {
                Rule {
                    kind,
                    ..base.clone()
                }
            } else {
                Rule {
                    kind,
                    ..Default::default()
                }
            };
            let t = evaluate(&s, v, &[r], 0, &Default::default()).unwrap();
            assert_eq!(t.links.len(), n, "{}", kind.label());
        }
        let a = s.fork_view(v, "start").unwrap();
        assert_eq!(
            evaluate(
                &s,
                a,
                &[Rule {
                    kind: Kind::Missing,
                    ..base
                }],
                3_000_000_000,
                &Default::default()
            )
            .unwrap()
            .links
            .len(),
            3
        );
    }
    #[test]
    fn extraction_includes_both_limits_stacks_and_all_files() {
        let mut s = session();
        let a = s.open_text(
            "a",
            "10:00:00 before\n10:00:01 begin\n10:00:02 fault\n stack\n",
        );
        s.open_text("b", "10:00:03 end\n10:00:04 after\n");
        let v = s.create_doc_view(a).unwrap();
        let mut app = NeoLogApp::with_session(s, vec![v], Default::default(), Default::default());
        app.case_open(Tool::Window, Some(LineRef::new(a, 2)));
        app.cases.before = 1.;
        app.cases.after = 1.;
        app.run_case().unwrap();
        let ctx = egui::Context::default();
        let limit = Instant::now() + Duration::from_secs(8);
        while app.editing() {
            assert!(Instant::now() < limit);
            app.poll_tasks(&ctx);
            std::thread::yield_now()
        }
        let result = app.active[0];
        assert_ne!(result, v);
        assert_eq!(app.session.visible_len(result), 4);
        assert_eq!(app.session.line_ref(result, 3).unwrap().doc, 1);
    }
}
