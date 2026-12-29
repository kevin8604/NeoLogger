mod attribute;
pub use attribute::Attribute;
use regex::{Regex, RegexBuilder};

use crate::matcher::{regex_prefilter, Needle, RegexPrefilter};
use crate::plugin::{LogPlugin, Severity};

pub struct MatchCtx<'a> {
    pub event_head: Option<&'a str>,
    pub text: &'a str,
    pub plugin: &'a dyn LogPlugin,
    pub time: i64,
    pub bookmarked: bool,
    pub highlighted: bool,
}

#[derive(Debug, Clone)]
pub enum Filter {
    Highlighted,
    Search(String, crate::matcher::SearchMatcher),
    Exact(String, String),
    Attribute(Attribute),
    Contains(Needle),
    Regex {
        re: Regex,
        prefilter: Option<RegexPrefilter>,
    },
    LevelAtLeast(Severity),
    Level(Severity),
    Module(Needle),
    Field {
        key: String,
        needle: Needle,
        exact: bool,
    },
    /// Time-of-day or absolute window. `wrap` is only meaningful for time-of-day.
    TimeRange {
        start: i64,
        end: i64,
        absolute: bool,
        wrap: bool,
    },
    McapTimeRange {
        start: i64,
        end: i64,
        clock: crate::McapClock,
    },
    Bookmarked,
    /// Same trace / request / correlation id, matched across files.
    Id(Needle),
    /// Numeric comparison, `field:temp>40` and the other three operators.
    FieldNum {
        key: String,
        op: NumOp,
        value: f64,
    },
    Not(Box<Filter>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumOp {
    Gt,
    Ge,
    Lt,
    Le,
}

impl NumOp {
    pub fn compare(self, left: f64, right: f64) -> bool {
        match self {
            NumOp::Gt => left > right,
            NumOp::Ge => left >= right,
            NumOp::Lt => left < right,
            NumOp::Le => left <= right,
        }
    }

    fn token(self) -> &'static str {
        match self {
            NumOp::Gt => ">",
            NumOp::Ge => ">=",
            NumOp::Lt => "<",
            NumOp::Le => "<=",
        }
    }
}

impl Filter {
    fn metadata_only(&self) -> bool {
        match self {
            Self::LevelAtLeast(_)
            | Self::Level(_)
            | Self::Module(_)
            | Self::TimeRange { .. }
            | Self::Bookmarked => true,
            Self::Not(f) => f.metadata_only(),
            _ => false,
        }
    }
    fn matches_metadata(
        &self,
        cx: &MatchCtx,
        level: Option<Severity>,
        module: Option<&str>,
    ) -> bool {
        match self {
            Self::LevelAtLeast(n) => level.is_some_and(|l| l >= *n),
            Self::Level(n) => level == Some(*n),
            Self::Module(m) => module.is_some_and(|s| m.contains(s)),
            Self::Not(f) => !f.matches_metadata(cx, level, module),
            _ => self.matches(cx),
        }
    }

    /// Whether evaluating this filter reads the bookmark set. Bookmark lookups
    /// are skipped entirely for the common level/text filters.
    pub fn uses_bookmarks(&self) -> bool {
        match self {
            Filter::Bookmarked => true,
            Filter::Not(inner) => inner.uses_bookmarks(),
            _ => false,
        }
    }

    pub fn matches(&self, cx: &MatchCtx) -> bool {
        match self {
            Filter::Contains(n) => n.contains(cx.text),
            Filter::Regex { re, prefilter } => {
                prefilter.as_ref().map_or(true, |p| p.accepts(cx.text)) && re.is_match(cx.text)
            }
            Filter::LevelAtLeast(sev) => cx.plugin.severity(cx.text).is_some_and(|s| s >= *sev),
            Filter::Level(sev) => cx.plugin.severity(cx.text) == Some(*sev),
            Filter::Module(m) => cx
                .plugin
                .module(cx.text)
                .is_some_and(|module| m.contains(module)),
            Filter::Field { key, needle, exact } => {
                if *exact {
                    cx.plugin.field_eq(cx.text, key, needle.raw())
                } else {
                    cx.plugin.field_contains(cx.text, key, needle)
                }
            }
            Filter::TimeRange {
                start,
                end,
                absolute,
                wrap,
            } => {
                cx.time > 0
                    && if *absolute {
                        *start <= cx.time && cx.time < *end
                    } else {
                        let tod = cx.time.rem_euclid(crate::time::NS_PER_DAY);
                        if *wrap {
                            tod >= *start || tod < *end
                        } else {
                            *start <= tod && tod < *end
                        }
                    }
            }
            Filter::McapTimeRange { start, end, clock } => (*clock == crate::McapClock::LogTime)
                .then(|| cx.time)
                .filter(|time| *time > 0)
                .is_some_and(|time| *start <= time && time < *end),
            Filter::Bookmarked => cx.bookmarked,
            Filter::Highlighted => cx.highlighted,
            Filter::Search(_, matcher) => matcher.is_match(cx.text),
            Filter::Attribute(_) => false,
            Filter::Exact(k, v) if k == "log.template" => {
                log_template(cx.plugin, cx.event_head.unwrap_or(cx.text)) == *v
            }
            Filter::Exact(k, v) => {
                crate::correlate::inspector_field(cx.plugin, cx.text, k).as_ref() == Some(v)
            }
            Filter::Id(needle) => crate::correlate::line_has_id(cx.plugin, cx.text, needle.raw()),
            Filter::FieldNum { key, op, value } => cx
                .plugin
                .field(cx.text, key)
                .and_then(|text| text.parse::<f64>().ok())
                .is_some_and(|got| op.compare(got, *value)),
            Filter::Not(inner) => !inner.matches(cx),
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Filter::Contains(n) => n.raw().to_string(),
            Filter::Regex { re, .. } => format!("/{}/", re.as_str()),
            Filter::LevelAtLeast(s) => format!("level>={}", s.label()),
            Filter::Level(s) => format!("level={}", s.label()),
            Filter::Module(m) => format!("module:{}", m.raw()),
            Filter::Field { key, needle, exact } => {
                if *exact {
                    format!("field:{key}={}", needle.raw())
                } else {
                    format!("field:{key}~={}", needle.raw())
                }
            }
            Filter::TimeRange {
                start,
                end,
                absolute,
                wrap,
            } => {
                if *absolute {
                    format!("time:{start}..{end}")
                } else if *wrap {
                    format!(
                        "time:{}..{} (跨午夜)",
                        crate::time::format_time_of_day(*start),
                        crate::time::format_time_of_day(*end)
                    )
                } else {
                    format!(
                        "time:{}..{}",
                        crate::time::format_time_of_day(*start),
                        crate::time::format_time_of_day(*end)
                    )
                }
            }
            Filter::McapTimeRange { start, end, clock } => format!(
                "mcap-time:{}:{start}..{end}",
                match clock {
                    crate::McapClock::HeaderStamp => "header",
                    crate::McapClock::LogTime => "log",
                    crate::McapClock::PublishTime => "publish",
                }
            ),
            Filter::Bookmarked => "bm:".to_string(),
            Filter::Highlighted => "hl:".into(),
            Filter::Search(token, _) => format!("\"{token}\""),
            Filter::Attribute(a) => format!("\"{}\"", a.term),
            Filter::Exact(k, v) => exact_term(k, v),
            Filter::Id(needle) => format!("id:{}", needle.raw()),
            Filter::FieldNum { key, op, value } => format!("field:{key}{}{value}", op.token()),
            Filter::Not(f) => format!("!{}", f.describe()),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Expr {
    True,
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Atom(Filter),
}

impl Expr {
    pub(crate) fn uses_template(&self) -> bool {
        match self {
            Self::True => false,
            Self::And(children) | Self::Or(children) => children.iter().any(Self::uses_template),
            Self::Not(inner) => inner.uses_template(),
            Self::Atom(Filter::Exact(k, _)) => k == "log.template",
            _ => false,
        }
    }
    /// Only predicates whose meaning is identical on the ordinary index.
    /// Field lookups and highlighting still go through the original plugin.
    pub(crate) fn metadata_only(&self) -> bool {
        match self {
            Self::True => true,
            Self::And(items) | Self::Or(items) => items.iter().all(Self::metadata_only),
            Self::Not(e) => e.metadata_only(),
            Self::Atom(f) => f.metadata_only(),
        }
    }
    pub(crate) fn matches_metadata(
        &self,
        cx: &MatchCtx,
        level: Option<Severity>,
        module: Option<&str>,
    ) -> bool {
        let matches = |e: &Expr| e.matches_metadata(cx, level, module);
        match self {
            Self::True => true,
            Self::And(items) => items.iter().all(matches),
            Self::Or(items) => items.iter().any(matches),
            Self::Not(e) => !matches(e),
            Self::Atom(f) => f.matches_metadata(cx, level, module),
        }
    }

    pub fn matches(&self, cx: &MatchCtx) -> bool {
        match self {
            Expr::True => true,
            Expr::And(items) => items.iter().all(|item| item.matches(cx)),
            Expr::Or(items) => items.iter().any(|item| item.matches(cx)),
            Expr::Not(inner) => !inner.matches(cx),
            Expr::Atom(filter) => filter.matches(cx),
        }
    }

    pub fn uses_bookmarks(&self) -> bool {
        match self {
            Expr::True => false,
            Expr::And(items) | Expr::Or(items) => items.iter().any(Expr::uses_bookmarks),
            Expr::Not(inner) => inner.uses_bookmarks(),
            Expr::Atom(filter) => filter.uses_bookmarks(),
        }
    }
}

/// A parsed filter. `around` is extra parent rows kept before and after each hit.
/// Hits also keep the rest of their multi-line event; that expansion lives in the session.
#[derive(Debug, Clone)]
pub struct Query {
    pub order: Option<SearchOrder>,
    pub all_files: bool,
    pub expr: Expr,
    pub around: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchOrder {
    Time,
    File,
    Level,
}
impl Query {
    pub fn all() -> Self {
        Self {
            expr: Expr::True,
            around: 0,
            order: None,
            all_files: false,
        }
    }

    pub fn is_all(&self) -> bool {
        matches!(self.expr, Expr::True)
    }

    pub fn matches(&self, cx: &MatchCtx) -> bool {
        self.expr.matches(cx)
    }

    pub fn uses_bookmarks(&self) -> bool {
        self.expr.uses_bookmarks()
    }

    /// True when a correct answer needs the formatted line. Topic, level,
    /// time and numeric field comparisons can be answered from an index.
    pub fn scans_text(&self) -> bool {
        expr_scans(&self.expr)
    }

    pub fn matches_index(&self, row: &dyn IndexedLine) -> bool {
        expr_index(&self.expr, row)
    }

    pub fn matches_bag(&self, row: &dyn IndexedLine, cx: &MatchCtx) -> bool {
        expr_bag(&self.expr, row, cx)
    }

    pub fn uses_highlights(&self) -> bool {
        fn uses(expr: &Expr) -> bool {
            match expr {
                Expr::Atom(Filter::Highlighted) => true,
                Expr::And(items) | Expr::Or(items) => items.iter().any(uses),
                Expr::Not(inner) => uses(inner),
                _ => false,
            }
        }
        uses(&self.expr)
    }
    pub fn only_atom(&self) -> Option<&Filter> {
        match &self.expr {
            Expr::Atom(filter) => Some(filter),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum Tok {
    Term(String),
    Or,
    And,
    Not,
    LParen,
    RParen,
}

/// Negates a query, keeping `around:` / `context:` / `ctx:` on the outside.
/// A query that is already `!(...)` unwraps back to the inner text.
pub fn invert_query(query: &str) -> Result<String, String> {
    let parsed = parse_query(query)?;
    if parsed.is_all() {
        return Err("没有可反转的过滤条件".to_string());
    }
    let (body, directives) = split_directives(query)?;
    let body = body.trim();
    if body.is_empty() {
        return Err("没有可反转的过滤条件".to_string());
    }
    let inverted = unwrap_negation(body).unwrap_or_else(|| format!("!({body})"));
    let mut out = inverted;
    if !directives.is_empty() {
        out.push(' ');
        out.push_str(&directives);
    }
    parse_query(&out)?;
    Ok(out)
}

fn split_directives(query: &str) -> Result<(String, String), String> {
    let mut body = String::new();
    let mut directives = String::new();
    let mut token = String::new();
    let mut quoted = false;
    let flush = |token: &mut String, body: &mut String, directives: &mut String| {
        if token.is_empty() {
            return;
        }
        let term = std::mem::take(token);
        let directive = term == "scope:all"
            || term.starts_with("order:")
            || term.starts_with("around:")
            || term.starts_with("context:")
            || term.starts_with("ctx:");
        let dest = if directive {
            &mut *directives
        } else {
            &mut *body
        };
        if !dest.is_empty() {
            dest.push(' ');
        }
        dest.push_str(&term);
    };
    for ch in query.chars() {
        if ch == '"' {
            quoted = !quoted;
            token.push(ch);
            continue;
        }
        if ch.is_whitespace() && !quoted {
            flush(&mut token, &mut body, &mut directives);
            continue;
        }
        token.push(ch);
    }
    if quoted {
        return Err("引号未闭合".to_string());
    }
    flush(&mut token, &mut body, &mut directives);
    Ok((body, directives))
}

fn unwrap_negation(body: &str) -> Option<String> {
    let rest = body.trim().strip_prefix("!(")?;
    let rest = rest.strip_suffix(')')?;
    let mut depth = 0i32;
    let mut quoted = false;
    for ch in rest.chars() {
        if ch == '"' {
            quoted = !quoted;
            continue;
        }
        if quoted {
            continue;
        }
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    if depth != 0 || quoted {
        return None;
    }
    let inner = rest.trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_string())
    }
}

pub fn parse_query(query: &str) -> Result<Query, String> {
    if query.trim() == "templates:" {
        return Ok(Query::all());
    }
    let tokens = tokenize(query)?;
    let mut around = 0usize;
    let mut order = None;
    let mut all_files = false;
    let mut filtered = Vec::new();
    for token in tokens {
        if let Tok::Term(term) = &token {
            if term == "scope:all" {
                all_files = true;
                continue;
            }
            if let Some(mode) = term.strip_prefix("order:") {
                order = Some(match mode {
                    "time" => SearchOrder::Time,
                    "level" => SearchOrder::Level,
                    "file" => SearchOrder::File,
                    _ => return Err("排序支持 time / level / file".into()),
                });
                continue;
            }
            if let Some(rest) = term
                .strip_prefix("around:")
                .or_else(|| term.strip_prefix("context:"))
                .or_else(|| term.strip_prefix("ctx:"))
            {
                around = rest
                    .parse::<usize>()
                    .map_err(|_| format!("上下文行数无效: {rest}"))?;
                continue;
            }
        }
        filtered.push(token);
    }
    if filtered.is_empty() {
        return Ok(Query {
            expr: Expr::True,
            order,
            all_files,
            around,
        });
    }
    let mut parser = Parser {
        tokens: filtered,
        pos: 0,
    };
    let expr = parser.parse_or()?;
    if parser.pos != parser.tokens.len() {
        return Err("过滤表达式有多余内容".to_string());
    }
    Ok(Query {
        expr,
        around,
        order,
        all_files,
    })
}

struct Parser {
    tokens: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut items = vec![self.parse_and()?];
        while self.eat_or() {
            items.push(self.parse_and()?);
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Expr::Or(items))
        }
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut items = vec![self.parse_unary()?];
        while self.peek_continues_and() {
            if matches!(self.tokens.get(self.pos), Some(Tok::And)) {
                self.pos += 1;
            }
            items.push(self.parse_unary()?);
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Expr::And(items))
        }
    }

    fn peek_continues_and(&self) -> bool {
        matches!(
            self.tokens.get(self.pos),
            Some(Tok::Term(_) | Tok::Not | Tok::LParen | Tok::And)
        )
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if matches!(self.tokens.get(self.pos), Some(Tok::Not)) {
            self.pos += 1;
            return Ok(Expr::Not(Box::new(self.parse_unary()?)));
        }
        if let Some(Tok::Term(term)) = self.tokens.get(self.pos) {
            if let Some(rest) = term.strip_prefix('!') {
                if !rest.is_empty() {
                    self.pos += 1;
                    return Ok(Expr::Not(Box::new(Expr::Atom(parse_positive(rest)?))));
                }
            }
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        if matches!(self.tokens.get(self.pos), Some(Tok::LParen)) {
            self.pos += 1;
            let expr = self.parse_or()?;
            if !matches!(self.tokens.get(self.pos), Some(Tok::RParen)) {
                return Err("括号未闭合".to_string());
            }
            self.pos += 1;
            return Ok(expr);
        }
        if matches!(self.tokens.get(self.pos), Some(Tok::Term(_))) {
            let Tok::Term(term) = self.tokens[self.pos].take_term() else {
                unreachable!();
            };
            self.pos += 1;
            return Ok(Expr::Atom(parse_positive(&term)?));
        }
        match self.tokens.get(self.pos) {
            Some(Tok::RParen) => Err("多余的右括号".to_string()),
            Some(Tok::Or | Tok::And) => Err("缺少过滤条件".to_string()),
            Some(Tok::Not) => Err("! 后面缺少条件".to_string()),
            _ => Err("缺少过滤条件".to_string()),
        }
    }

    fn eat_or(&mut self) -> bool {
        if matches!(self.tokens.get(self.pos), Some(Tok::Or)) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
}

impl Tok {
    fn take_term(&mut self) -> Tok {
        std::mem::replace(self, Tok::And)
    }
}

// Keep arbitrary search expressions and exact values safe inside a quoted DSL term.
fn encode(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('"', "%22")
        .replace(')', "%29")
        .replace('=', "%3D")
}
fn decode(value: &str) -> String {
    value
        .replace("%3E", ">")
        .replace("%3C", "<")
        .replace("%21", "!")
        .replace("%3D", "=")
        .replace("%29", ")")
        .replace("%22", "\"")
        .replace("%25", "%")
}
pub fn attribute_path(key: &str) -> String {
    encode(key)
        .replace('>', "%3E")
        .replace('<', "%3C")
        .replace('!', "%21")
}
pub fn exact_term(k: &str, v: &str) -> String {
    format!("\"exact:{}={}\"", encode(k), encode(v))
}
pub fn search_term(text: &str, opts: crate::matcher::SearchOptions) -> String {
    let flags = opts.case_sensitive as u8 + 2 * opts.whole_word as u8 + 4 * opts.regex as u8;
    format!("\"find:{flags}:{}\"", encode(text))
}
fn parse_positive(term: &str) -> Result<Filter, String> {
    if let Some((key, value)) = term.split_once(':') {
        if matches!(
            key.split('@').next(),
            Some("attr" | "exists" | "delta" | "rate" | "transition" | "changed")
        ) {
            return Attribute::parse(term, key, value).map(Filter::Attribute);
        }
        if matches!(key, "host" | "process" | "pid" | "facility") {
            return parse_positive(&format!("field:{key}={value}"));
        }
    }
    if term == "hl:" {
        return Ok(Filter::Highlighted);
    }
    if let Some(payload) = term.strip_prefix("exact:") {
        let (k, v) = payload.split_once('=').ok_or("需要字段和值")?;
        return Ok(Filter::Exact(decode(k), decode(v)));
    }
    if let Some(payload) = term.strip_prefix("find:") {
        let (bits, q) = payload.split_once(':').ok_or("缺少查找参数")?;
        let flags = bits
            .parse::<u8>()
            .ok()
            .filter(|&v| v <= 7)
            .ok_or("无效查找参数")?;
        let matcher = crate::matcher::SearchMatcher::build(
            &decode(q),
            crate::matcher::SearchOptions {
                case_sensitive: flags & 1 != 0,
                whole_word: flags & 2 != 0,
                regex: flags & 4 != 0,
            },
        )?
        .ok_or("查找内容为空")?;
        return Ok(Filter::Search(term.into(), matcher));
    }
    if let Some(pattern) = term
        .strip_prefix("re-s:")
        .or_else(|| term.strip_prefix("re:"))
    {
        let case_insensitive = !term.starts_with("re-s:");
        let re = RegexBuilder::new(pattern)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| format!("正则错误: {e}"))?;
        return Ok(Filter::Regex {
            re,
            prefilter: regex_prefilter(pattern),
        });
    }
    if let Some(rest) = term.strip_prefix("id:") {
        if rest.is_empty() {
            return Err("id: 后面要有关联值".to_string());
        }
        return Ok(Filter::Id(Needle::new(rest, false)));
    }
    if let Some(rest) = term.strip_prefix("module:") {
        return Ok(Filter::Module(Needle::new(rest, false)));
    }
    if let Some(rest) = term.strip_prefix("field:") {
        if let Some(filter) = parse_field_cmp(rest) {
            return Ok(filter);
        }
        if rest.contains('>') || rest.contains('<') {
            return Err("数值比较格式: field:key>40，也支持 >=、<=、<".to_string());
        }
        let (key, value) = rest
            .split_once('=')
            .ok_or_else(|| "字段过滤格式: field:key=value 或 field:key~=value".to_string())?;
        let (key, exact) = if let Some(key) = key.strip_suffix('~') {
            (key, false)
        } else {
            (key, true)
        };
        let value = value.strip_prefix('=').unwrap_or(value);
        if key.is_empty() || value.is_empty() {
            return Err("字段过滤的 key 和 value 都不能为空".to_string());
        }
        return Ok(Filter::Field {
            key: key.to_string(),
            needle: Needle::new(value, false),
            exact,
        });
    }
    if let Some(rest) = term.strip_prefix("mcap-time:") {
        let (clock, range) = rest
            .split_once(':')
            .ok_or_else(|| "MCAP 时间范围格式: mcap-time:header|log|publish:起..止".to_string())?;
        let clock = match clock {
            "header" => crate::McapClock::HeaderStamp,
            "log" => crate::McapClock::LogTime,
            "publish" => crate::McapClock::PublishTime,
            _ => return Err(format!("未知 MCAP 时钟: {clock}")),
        };
        return parse_mcap_time_filter(range, clock);
    }
    if let Some(rest) = term.strip_prefix("time:") {
        return parse_time_filter(rest);
    }
    let lower = term.to_ascii_lowercase();
    if lower == "bm:" || lower == "bookmark" || lower == "bookmarked" {
        return Ok(Filter::Bookmarked);
    }
    if let Some(rest) = lower.strip_prefix("level:") {
        return Severity::parse(rest)
            .map(Filter::Level)
            .ok_or_else(|| format!("未知日志级别: {rest}"));
    }
    if let Some(rest) = lower.strip_prefix("level") {
        for op in [">=", "<=", ">", "<", "="] {
            if let Some(value) = rest.strip_prefix(op) {
                let sev = Severity::parse(value).ok_or_else(|| format!("未知日志级别: {value}"))?;
                return Ok(match op {
                    ">=" => Filter::LevelAtLeast(sev),
                    "=" => Filter::Level(sev),
                    ">" => Filter::LevelAtLeast(
                        sev.next().ok_or_else(|| "FATAL 之上没有级别".to_string())?,
                    ),
                    "<" => Filter::Not(Box::new(Filter::LevelAtLeast(sev))),
                    "<=" => Filter::Not(Box::new(Filter::Level(sev))),
                    _ => unreachable!(),
                });
            }
        }
    }
    Ok(Filter::Contains(Needle::new(term, false)))
}

/// Facts already known from a bag index, before a line is formatted.
pub trait IndexedLine {
    fn attribute_test(&self, _a: &Attribute) -> bool {
        false
    }
    fn matches_attribute(&self, _key: &str, _json: &str) -> bool {
        false
    }
    fn severity(&self) -> Option<Severity>;
    fn topic(&self) -> &str;
    fn node(&self) -> &str;
    fn schema(&self) -> &str;
    fn log_like(&self) -> bool;
    fn time(&self) -> i64;
    fn mcap_time(&self, clock: crate::McapClock) -> Option<i64> {
        (clock == crate::McapClock::LogTime).then(|| self.time())
    }
    fn number(&self, key: &str) -> Option<f64>;
}

fn expr_scans(expr: &Expr) -> bool {
    match expr {
        Expr::True => false,
        Expr::And(items) | Expr::Or(items) => items.iter().any(expr_scans),
        Expr::Not(inner) => expr_scans(inner),
        Expr::Atom(filter) => filter_scans(filter),
    }
}

fn filter_scans(filter: &Filter) -> bool {
    match filter {
        Filter::Exact(key, _) if key.starts_with("mcap.attr:") => false,
        Filter::Highlighted
        | Filter::Search(..)
        | Filter::Exact(..)
        | Filter::Contains(_)
        | Filter::Regex { .. }
        | Filter::Id(_)
        | Filter::Bookmarked => true,
        Filter::Field { key, exact, .. } => {
            !*exact
                || !matches!(
                    key.as_str(),
                    "topic" | "node" | "schema" | "log" | "series" | "level"
                )
        }
        Filter::Not(inner) => filter_scans(inner),
        _ => false,
    }
}

fn expr_index(expr: &Expr, row: &dyn IndexedLine) -> bool {
    match expr {
        Expr::True => true,
        Expr::And(items) => items.iter().all(|item| expr_index(item, row)),
        Expr::Or(items) => items.iter().any(|item| expr_index(item, row)),
        Expr::Not(inner) => !expr_index(inner, row),
        Expr::Atom(filter) => filter_index(filter, row),
    }
}

fn expr_bag(expr: &Expr, row: &dyn IndexedLine, cx: &MatchCtx) -> bool {
    match expr {
        Expr::True => true,
        Expr::And(items) => items.iter().all(|item| expr_bag(item, row, cx)),
        Expr::Or(items) => items.iter().any(|item| expr_bag(item, row, cx)),
        Expr::Not(inner) => !expr_bag(inner, row, cx),
        Expr::Atom(filter @ Filter::Exact(key, _)) if key.starts_with("mcap.attr:") => {
            filter_index(filter, row)
        }
        Expr::Atom(filter @ (Filter::Attribute(_) | Filter::McapTimeRange { .. })) => {
            filter_index(filter, row)
        }
        Expr::Atom(filter) => filter.matches(cx),
    }
}

fn filter_index(filter: &Filter, row: &dyn IndexedLine) -> bool {
    match filter {
        Filter::Attribute(a) => row.attribute_test(a),
        Filter::Exact(key, json) if key.starts_with("mcap.attr:") => {
            row.matches_attribute(&key["mcap.attr:".len()..], json)
        }
        Filter::LevelAtLeast(sev) => row.severity().is_some_and(|level| level >= *sev),
        Filter::Level(sev) => row.severity() == Some(*sev),
        Filter::Module(needle) => needle.contains(row.topic()),
        Filter::Field {
            key,
            needle,
            exact: true,
        } => match key.as_str() {
            "topic" => needle.raw() == row.topic(),
            "node" => !row.node().is_empty() && needle.raw() == row.node(),
            "schema" => needle.raw() == row.schema(),
            "log" => needle.raw() == if row.log_like() { "1" } else { "0" },
            "series" => needle.raw() == "-",
            "level" => row
                .severity()
                .is_some_and(|level| level.label().eq_ignore_ascii_case(needle.raw())),
            _ => false,
        },
        Filter::FieldNum { key, op, value } => {
            row.number(key).is_some_and(|got| op.compare(got, *value))
        }
        Filter::TimeRange {
            start,
            end,
            absolute,
            wrap,
        } => {
            let time = row.time();
            time > 0
                && if *absolute {
                    *start <= time && time < *end
                } else {
                    let tod = time.rem_euclid(crate::time::NS_PER_DAY);
                    if *wrap {
                        tod >= *start || tod < *end
                    } else {
                        *start <= tod && tod < *end
                    }
                }
        }
        Filter::McapTimeRange { start, end, clock } => row
            .mcap_time(*clock)
            .filter(|time| *time > 0)
            .is_some_and(|time| *start <= time && time < *end),
        Filter::Not(inner) => !filter_index(inner, row),
        _ => false,
    }
}

fn parse_field_cmp(rest: &str) -> Option<Filter> {
    for (token, op) in [
        (">=", NumOp::Ge),
        ("<=", NumOp::Le),
        (">", NumOp::Gt),
        ("<", NumOp::Lt),
    ] {
        let Some((key, value)) = rest.split_once(token) else {
            continue;
        };
        if key.is_empty() || key.contains('~') || key.contains('=') {
            return None;
        }
        let value = value.parse::<f64>().ok()?;
        if !value.is_finite() {
            return None;
        }
        return Some(Filter::FieldNum {
            key: key.to_string(),
            op,
            value,
        });
    }
    None
}

fn parse_time_filter(rest: &str) -> Result<Filter, String> {
    let (from, to) = rest
        .split_once("..")
        .ok_or_else(|| "时间范围格式: time:起..止".to_string())?;
    if from.contains('-') || to.contains('-') {
        let start =
            crate::time::parse_instant(from).ok_or_else(|| format!("无法解析时间: {from}"))?;
        let end = crate::time::parse_instant(to).ok_or_else(|| format!("无法解析时间: {to}"))?;
        if start >= end {
            return Err("绝对时间范围的起点必须早于终点".to_string());
        }
        return Ok(Filter::TimeRange {
            start,
            end,
            absolute: true,
            wrap: false,
        });
    }
    let start = crate::time::parse_time_of_day(from)
        .ok_or_else(|| format!("无法解析时间: {from}（期望 HH:MM:SS[.fff]）"))?;
    let end = crate::time::parse_time_of_day(to)
        .ok_or_else(|| format!("无法解析时间: {to}（期望 HH:MM:SS[.fff]）"))?;
    if start == end {
        return Err("时间范围不能为空".to_string());
    }
    Ok(Filter::TimeRange {
        start,
        end,
        absolute: false,
        wrap: start > end,
    })
}

fn parse_mcap_time_filter(rest: &str, clock: crate::McapClock) -> Result<Filter, String> {
    let (from, to) = rest
        .split_once("..")
        .ok_or_else(|| "MCAP 时间范围格式: mcap-time:时钟:起..止".to_string())?;
    let start = crate::time::parse_instant(from).ok_or_else(|| format!("无法解析时间: {from}"))?;
    let end = crate::time::parse_instant(to).ok_or_else(|| format!("无法解析时间: {to}"))?;
    if start >= end {
        return Err("绝对时间范围的起点必须早于终点".to_string());
    }
    Ok(Filter::McapTimeRange { start, end, clock })
}

fn tokenize(query: &str) -> Result<Vec<Tok>, String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = query.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted && current.is_empty() => tokens.push(Tok::LParen),
            ')' if !quoted && current.is_empty() => tokens.push(Tok::RParen),
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    push_term(&mut tokens, &mut current);
                }
            }
            c => current.push(c),
        }
    }
    if quoted {
        return Err("引号未闭合".to_string());
    }
    if !current.is_empty() {
        push_term(&mut tokens, &mut current);
    }
    Ok(tokens)
}

fn push_term(tokens: &mut Vec<Tok>, current: &mut String) {
    let term = std::mem::take(current);
    if term.eq_ignore_ascii_case("OR") {
        tokens.push(Tok::Or);
        return;
    }
    if term.eq_ignore_ascii_case("AND") {
        tokens.push(Tok::And);
        return;
    }
    let mut rest = term.as_str();
    if rest == "!" {
        tokens.push(Tok::Not);
        return;
    }
    if let Some(stripped) = rest.strip_prefix('!') {
        tokens.push(Tok::Not);
        rest = stripped;
    }
    while let Some(stripped) = rest.strip_prefix('(') {
        tokens.push(Tok::LParen);
        rest = stripped;
    }
    let regex = rest.starts_with("re:") || rest.starts_with("re-s:");
    let mut trailing = 0;
    if !regex {
        let bytes = rest.as_bytes();
        while trailing < rest.len() && bytes[rest.len() - 1 - trailing] == b')' {
            trailing += 1;
        }
    }
    let core = &rest[..rest.len() - trailing];
    if !core.is_empty() {
        tokens.push(Tok::Term(core.to_string()));
    }
    for _ in 0..trailing {
        tokens.push(Tok::RParen);
    }
}

/// Group by event header. Preserve words and units while normalizing variable identifiers.
pub fn log_template(plugin: &dyn crate::plugin::LogPlugin, line: &str) -> String {
    static VARIABLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
        r"(?i)\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b|\b0x[0-9a-f]+|\b[0-9a-f]{12,}\b|\b(?:[0-9]{1,3}\.){3}[0-9]{1,3}\b|[-+]?[0-9]+(?:\.[0-9]+)?(?:e[-+]?[0-9]+)?"
    ).unwrap()
    });
    let message = if plugin.id() == "syslog" {
        plugin.field(line, "message")
    } else {
        None
    };
    let body = message
        .as_deref()
        .unwrap_or_else(|| &line[crate::time::timestamp_prefix_end(line).unwrap_or(0)..]);
    VARIABLE.replace_all(body.trim(), "<*>").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PlainPlugin;

    fn ctx<'a>(text: &'a str, plugin: &'a dyn LogPlugin, bookmarked: bool) -> MatchCtx<'a> {
        MatchCtx {
            event_head: None,
            text,
            plugin,
            time: 0,
            highlighted: false,
            bookmarked,
        }
    }

    struct TestRow {
        log: i64,
        publish: i64,
        stamp: i64,
    }

    impl IndexedLine for TestRow {
        fn severity(&self) -> Option<Severity> {
            None
        }
        fn topic(&self) -> &str {
            "/test"
        }
        fn node(&self) -> &str {
            ""
        }
        fn schema(&self) -> &str {
            ""
        }
        fn log_like(&self) -> bool {
            false
        }
        fn time(&self) -> i64 {
            self.log
        }
        fn number(&self, _key: &str) -> Option<f64> {
            None
        }
        fn mcap_time(&self, clock: crate::McapClock) -> Option<i64> {
            Some(match clock {
                crate::McapClock::LogTime => self.log,
                crate::McapClock::PublishTime => {
                    if self.publish > 0 {
                        self.publish
                    } else {
                        self.log
                    }
                }
                crate::McapClock::HeaderStamp => {
                    if self.stamp > 0 {
                        self.stamp
                    } else {
                        self.log
                    }
                }
            })
        }
    }

    #[test]
    fn mcap_time_filters_use_the_selected_clock_and_half_open_bounds() {
        let row = TestRow {
            log: crate::time::parse_instant("2026-01-01 00:00:30").unwrap(),
            publish: crate::time::parse_instant("2026-01-01 00:00:20").unwrap(),
            stamp: crate::time::parse_instant("2026-01-01 00:00:10").unwrap(),
        };
        let header =
            parse_query(r#""mcap-time:header:2026-01-01 00:00:10..2026-01-01 00:00:20""#).unwrap();
        assert!(header.matches_index(&row));
        assert!(!header.matches_index(&TestRow {
            log: row.log,
            publish: row.publish,
            stamp: 0
        }));
        let publish =
            parse_query(r#""mcap-time:publish:2026-01-01 00:00:20..2026-01-01 00:00:30""#).unwrap();
        assert!(publish.matches_index(&row));
        let log =
            parse_query(r#""mcap-time:log:2026-01-01 00:00:30..2026-01-01 00:00:31""#).unwrap();
        assert!(log.matches_index(&row));
        assert!(parse_query("mcap-time:header:2026-01-02..2026-01-01").is_err());
        assert!(!header.scans_text());
    }

    #[test]
    fn mcap_clock_filter_combines_with_text_conditions() {
        let plugin = PlainPlugin;
        let row = TestRow {
            log: crate::time::parse_instant("2026-01-01 00:00:30").unwrap(),
            publish: crate::time::parse_instant("2026-01-01 00:00:20").unwrap(),
            stamp: crate::time::parse_instant("2026-01-01 00:00:10").unwrap(),
        };
        let query =
            parse_query(r#""mcap-time:header:2026-01-01 00:00:10..2026-01-01 00:00:20" sample"#)
                .unwrap();
        assert!(query.matches_bag(&row, &ctx("sample", &plugin, false)));
        assert!(!query.matches_bag(&row, &ctx("other", &plugin, false)));
    }

    #[test]
    fn plain_terms_are_and_ed() {
        let plugin = PlainPlugin;
        let query = parse_query("error timeout").unwrap();
        assert!(query.matches(&ctx("ERROR: connection timeout", &plugin, false)));
        assert!(!query.matches(&ctx("ERROR: connection reset", &plugin, false)));
    }

    #[test]
    fn quoted_terms_keep_spaces() {
        let plugin = PlainPlugin;
        let query = parse_query(r#"level>=warn "connection reset""#).unwrap();
        assert!(query.matches(&ctx("WARN connection reset now", &plugin, false)));
        assert!(!query.matches(&ctx("WARN connection", &plugin, false)));
    }

    #[test]
    fn level_filters() {
        let plugin = PlainPlugin;
        let filters = parse_query("level>=warn").unwrap();
        assert!(filters.matches(&ctx("x ERROR y", &plugin, false)));
        assert!(!filters.matches(&ctx("x INFO y", &plugin, false)));

        let only = parse_query("level=warn").unwrap();
        assert!(only.matches(&ctx("WARN", &plugin, false)));
        assert!(!only.matches(&ctx("ERROR", &plugin, false)));

        let below = parse_query("!level>=warn").unwrap();
        assert!(below.matches(&ctx("INFO", &plugin, false)));
        assert!(!below.matches(&ctx("ERROR", &plugin, false)));
    }

    #[test]
    fn or_and_parentheses() {
        let plugin = PlainPlugin;
        let query = parse_query("error OR timeout").unwrap();
        assert!(query.matches(&ctx("ERROR ready", &plugin, false)));
        assert!(query.matches(&ctx("timeout", &plugin, false)));
        assert!(!query.matches(&ctx("info", &plugin, false)));

        let grouped = parse_query("(error OR timeout) camera").unwrap();
        assert!(grouped.matches(&ctx("ERROR camera", &plugin, false)));
        assert!(!grouped.matches(&ctx("ERROR lidar", &plugin, false)));

        let negated = parse_query("!(error OR timeout)").unwrap();
        assert!(negated.matches(&ctx("info ready", &plugin, false)));
        assert!(!negated.matches(&ctx("ERROR", &plugin, false)));
        assert_eq!(parse_query("timeout around:2").unwrap().around, 2);
    }

    #[test]
    fn bookmark_filter() {
        let plugin = PlainPlugin;
        let filters = parse_query("bm:").unwrap();
        assert!(filters.matches(&ctx("whatever", &plugin, true)));
        assert!(!filters.matches(&ctx("whatever", &plugin, false)));
    }

    #[test]
    fn regex_filter_is_case_insensitive_unless_asked() {
        let plugin = PlainPlugin;
        let filters = parse_query("re:time.?out").unwrap();
        assert!(filters.matches(&ctx("Timeout", &plugin, false)));
        let sensitive = parse_query("re-s:Timeout").unwrap();
        assert!(sensitive.matches(&ctx("Timeout", &plugin, false)));
        assert!(!sensitive.matches(&ctx("timeout", &plugin, false)));
    }

    #[test]
    fn regex_prefilter_extracts_required_literal() {
        let filters = parse_query(r#""re:latency 49[0-9]ms""#).unwrap();
        let Filter::Regex { prefilter, .. } = filters.only_atom().unwrap() else {
            panic!("expected regex filter");
        };
        let prefilter = prefilter.as_ref().expect("literal prefilter");
        assert_eq!(prefilter.literal(), "latency 49");
        assert!(prefilter.accepts("latency 495ms"));
        assert!(!prefilter.accepts("latency 485ms"));

        let alternation = parse_query("re:error|warning").unwrap();
        let Filter::Regex { prefilter, .. } = alternation.only_atom().unwrap() else {
            panic!("expected regex filter");
        };
        assert!(prefilter.is_none());
    }

    #[test]
    fn regex_prefilter_keeps_engine_semantics() {
        let plugin = PlainPlugin;
        let cases = [
            (r#""re:latency 49[0-9]ms""#, "x latency 495ms", true),
            (r#""re:latency 49[0-9]ms""#, "x latency 485ms", false),
            ("re:TIMEOUT", "a timeout", true),
            ("re:(?:abc)?defg", "defg", true),
            ("re:(?:abc)?defg", "xyz", false),
            ("re:error|warning", "warning", true),
            ("re:time.?out", "timeout", true),
            (r#""re:(?-i:ABC) def""#, "ABC def", true),
            (r#""re:(?-i:ABC) def""#, "abc def", false),
        ];
        for (query, text, expected) in cases {
            let filters = parse_query(query).unwrap();
            assert_eq!(
                filters.matches(&ctx(text, &plugin, false)),
                expected,
                "{query} on {text:?}"
            );
        }
    }

    #[test]
    fn regex_prefilter_skips_unicode_lines() {
        let plugin = PlainPlugin;
        let filters = parse_query("re:status").unwrap();
        // U+017F folds to 's', so the regex engine matches while the byte-level
        // prefilter would not; non-ASCII lines therefore bypass the prefilter.
        assert!(filters.matches(&ctx("ſtatus", &plugin, false)));
    }

    #[test]
    fn bad_regex_is_reported() {
        assert!(parse_query("re:[").is_err());
    }

    #[test]
    fn field_filter_uses_plugin_fields() {
        let plugin = PlainPlugin;
        let filters = parse_query("field:module=lidar").unwrap();
        assert!(filters.matches(&ctx("level=INFO module=lidar msg=ready", &plugin, false)));
        assert!(!filters.matches(&ctx(
            "level=INFO module=lidar_extra msg=ready",
            &plugin,
            false
        )));
        assert!(!filters.matches(&ctx("level=INFO module=camera msg=ready", &plugin, false)));
        let contains = parse_query("field:module~=lid").unwrap();
        assert!(contains.matches(&ctx("level=INFO module=lidar msg=ready", &plugin, false)));
        assert!(parse_query("field:broken").is_err());
    }

    #[test]
    fn invert_query_negates_and_keeps_context() {
        let plugin = PlainPlugin;
        let inverted = invert_query("error OR timeout around:2").unwrap();
        assert_eq!(inverted, "!(error OR timeout) around:2");
        let query = parse_query(&inverted).unwrap();
        assert_eq!(query.around, 2);
        assert!(!query.matches(&ctx("ERROR: camera timeout", &plugin, false)));
        assert!(query.matches(&ctx("INFO ready", &plugin, false)));
        assert_eq!(
            invert_query(&inverted).unwrap(),
            "error OR timeout around:2"
        );
        assert!(invert_query("").is_err());
        assert!(invert_query("around:2").is_err());
    }

    #[test]
    fn numeric_field_comparison_parses_and_matches() {
        let plugin = PlainPlugin;
        let query = parse_query("field:temp>40").unwrap();
        assert!(!query.scans_text());
        assert!(query.matches(&ctx("INFO temp=41 hot", &plugin, false)));
        assert!(!query.matches(&ctx("INFO temp=40 warm", &plugin, false)));
        let ge = parse_query("field:temp>=40").unwrap();
        assert!(ge.matches(&ctx("INFO temp=40 warm", &plugin, false)));
        assert!(parse_query("field:temp<10")
            .unwrap()
            .matches(&ctx("temp=9", &plugin, false)));
    }

    #[test]
    fn id_filter_matches_the_same_correlation_value() {
        let plugin = PlainPlugin;
        let query = parse_query("id:abc-123").unwrap();
        assert!(query.matches(&ctx("INFO trace_id=abc-123 ready", &plugin, false)));
        assert!(!query.matches(&ctx("INFO trace_id=abc-1234 ready", &plugin, false)));
        assert!(!query.matches(&ctx("INFO other", &plugin, false)));
    }

    #[test]
    fn time_range_matches_time_of_day_and_absolute() {
        let plugin = PlainPlugin;
        let filters = parse_query("time:10:00:00..10:05:00").unwrap();
        let day = 1_793_404_800_000_000_000;
        assert!(filters.matches(&MatchCtx {
            event_head: None,
            text: "x",
            plugin: &plugin,
            time: day + 10 * 3_600_000_000_000,
            highlighted: false,
            bookmarked: false,
        }));
        assert!(!filters.matches(&MatchCtx {
            event_head: None,
            text: "x",
            plugin: &plugin,
            time: day + 10 * 3_600_000_000_000 + 5 * 60_000_000_000,
            highlighted: false,
            bookmarked: false,
        }));
        let wrap = parse_query("time:23:00:00..01:00:00").unwrap();
        assert!(wrap.matches(&MatchCtx {
            event_head: None,
            text: "x",
            plugin: &plugin,
            time: day + 23 * 3_600_000_000_000,
            highlighted: false,
            bookmarked: false,
        }));
        assert!(wrap.matches(&MatchCtx {
            event_head: None,
            text: "x",
            plugin: &plugin,
            time: day + 30 * 60_000_000_000,
            highlighted: false,
            bookmarked: false,
        }));
        assert!(!wrap.matches(&MatchCtx {
            event_head: None,
            text: "x",
            plugin: &plugin,
            time: day + 12 * 3_600_000_000_000,
            highlighted: false,
            bookmarked: false,
        }));
        let absolute = parse_query("time:2026-10-31T08:00:00..2026-10-31T09:30:00").unwrap();
        let start = crate::time::parse_instant("2026-10-31T08:30:00").unwrap();
        let outside = crate::time::parse_instant("2026-10-31T10:00:00").unwrap();
        assert!(absolute.matches(&MatchCtx {
            event_head: None,
            text: "x",
            plugin: &plugin,
            time: start,
            highlighted: false,
            bookmarked: false,
        }));
        assert!(!absolute.matches(&MatchCtx {
            event_head: None,
            text: "x",
            plugin: &plugin,
            time: outside,
            highlighted: false,
            bookmarked: false,
        }));
    }
}
