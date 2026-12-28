use chrono::{DateTime, Datelike, NaiveDate, Utc};
use neolog_core::{
    matcher::Needle,
    plugin::{detect_severity, kv_field_ref, ColumnCell, LineColumns, LogPlugin},
    Severity,
};
use regex::Regex;
use std::{path::Path, sync::LazyLock};

pub struct SyslogPlugin;
static LEGACY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([A-Z][a-z]{2} +\d{1,2} \d\d:\d\d:\d\d(?:\.\d+)?|\d{4}-\d\d-\d\dT\S+) +(\S+) +([^\s:\[]+)(?:\[([^\]]+)\])?:\s?(.*)$").unwrap()
});
const FACILITIES: [&str; 24] = [
    "kern", "user", "mail", "daemon", "auth", "syslog", "lpr", "news", "uucp", "cron", "authpriv",
    "ftp", "ntp", "audit", "alert", "clock", "local0", "local1", "local2", "local3", "local4",
    "local5", "local6", "local7",
];

struct Entry<'a> {
    pri: Option<u8>,
    time: &'a str,
    host: &'a str,
    process: &'a str,
    pid: &'a str,
    msgid: &'a str,
    message: &'a str,
}
fn message(mut data: &str) -> Option<&str> {
    if let Some(rest) = data.strip_prefix('-') {
        return Some(rest.trim_start());
    }
    if !data.starts_with('[') {
        return None;
    }
    while data.starts_with('[') {
        let mut escaped = false;
        let end = data.find(|ch| {
            let close = !escaped && ch == ']';
            escaped = !escaped && ch == '\\';
            close
        })?;
        data = &data[end + 1..];
    }
    Some(data.trim_start().trim_start_matches('\u{feff}'))
}
fn parse(line: &str) -> Option<Entry<'_>> {
    let (pri, body) = if let Some(s) = line.strip_prefix('<') {
        let (num, body) = s.split_once('>')?;
        (Some(num.parse::<u8>().ok().filter(|v| *v < 192)?), body)
    } else {
        (None, line)
    };
    if pri.is_some() && body.starts_with("1 ") {
        let mut parts = body[2..].splitn(6, ' ');
        return Some(Entry {
            pri,
            time: parts.next()?,
            host: parts.next()?,
            process: parts.next()?,
            pid: parts.next()?,
            msgid: parts.next()?,
            message: message(parts.next()?)?,
        });
    }
    let c = LEGACY.captures(body)?;
    let part = |n| c.get(n).map_or("", |m| m.as_str());
    Some(Entry {
        pri,
        time: part(1),
        host: part(2),
        process: part(3),
        pid: part(4),
        msgid: "",
        message: part(5),
    })
}
fn present(s: &str) -> Option<&str> {
    (!s.is_empty() && s != "-").then_some(s)
}
impl<'a> Entry<'a> {
    fn field(&self, key: &str) -> Option<&'a str> {
        present(match key {
            "timestamp" => self.time,
            "host" => self.host,
            "process" => self.process,
            "pid" => self.pid,
            "msgid" => self.msgid,
            "message" => self.message,
            "facility" => FACILITIES[(self.pri? / 8) as usize],
            _ => return None,
        })
    }
    fn severity(&self) -> Option<Severity> {
        use Severity::*;
        match self.pri.map(|p| p % 8) {
            Some(0..=2) => Some(Fatal),
            Some(3) => Some(Error),
            Some(4) => Some(Warn),
            Some(5 | 6) => Some(Info),
            Some(_) => Some(Debug),
            None => detect_severity(self.message),
        }
    }
    fn stamp(&self, base: i64, zone: i32) -> Option<i64> {
        if self.time.as_bytes().first()?.is_ascii_digit() {
            return DateTime::parse_from_rfc3339(self.time)
                .ok()?
                .timestamp_nanos_opt();
        }
        let mut parts = self.time.split_ascii_whitespace();
        let month = parts.next()?;
        let m = [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ]
        .iter()
        .position(|s| *s == month)? as u32
            + 1;
        let day = parts.next()?.parse().ok()?;
        let clock = chrono::NaiveTime::parse_from_str(parts.next()?, "%H:%M:%S%.f").ok()?;
        let y = DateTime::<Utc>::from_timestamp_nanos(base).year();
        // Use the preceding event as the year anchor, also on incremental reads.
        (y - 1..=y + 1)
            .filter_map(|year| {
                NaiveDate::from_ymd_opt(year, m, day)?
                    .and_time(clock)
                    .and_utc()
                    .timestamp_nanos_opt()?
                    .checked_sub(i64::from(zone) * 60_000_000_000)
            })
            .min_by_key(|t| t.abs_diff(base))
    }
}
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    parse(line)
        .and_then(|e| e.field(key))
        .or_else(|| kv_field_ref(line, key))
}
impl LogPlugin for SyslogPlugin {
    fn index_version(&self) -> Option<u64> {
        Some(1)
    }
    fn id(&self) -> &str {
        "syslog"
    }
    fn name(&self) -> &str {
        "Syslog (RFC 3164 / 5424)"
    }
    fn sniff(&self, _: &Path, sample: &[&str]) -> f32 {
        if sample.iter().take(50).any(|l| {
            parse(l).is_some_and(|e| {
                e.time == "-" || e.stamp(neolog_core::time::local_day_base(), 0).is_some()
            })
        }) {
            0.96
        } else {
            0.0
        }
    }
    fn index_at<'a>(
        &self,
        line: &'a str,
        day: i64,
        prev: Option<i64>,
        zone: i32,
    ) -> (Option<i64>, Option<Severity>, Option<&'a str>) {
        let Some(e) = parse(line) else {
            return (None, None, None);
        };
        (
            e.stamp(prev.unwrap_or(day), zone),
            e.severity(),
            present(e.process),
        )
    }
    fn timestamp(&self, line: &str, day: i64) -> Option<i64> {
        parse(line)?.stamp(day, 0)
    }
    fn severity(&self, line: &str) -> Option<Severity> {
        parse(line)?.severity()
    }
    fn module<'a>(&self, line: &'a str) -> Option<&'a str> {
        present(parse(line)?.process)
    }
    fn field(&self, line: &str, key: &str) -> Option<String> {
        field(line, key).map(str::to_owned)
    }
    fn field_eq(&self, line: &str, key: &str, v: &str) -> bool {
        field(line, key) == Some(v)
    }
    fn field_contains(&self, line: &str, key: &str, n: &Needle) -> bool {
        field(line, key).is_some_and(|v| n.contains(v))
    }
    fn columns<'a>(&self, line: &'a str) -> Option<LineColumns<'a>> {
        let e = parse(line)?;
        let cell = |s: &'a str| {
            let start = s.as_ptr() as usize - line.as_ptr() as usize;
            ColumnCell::sliced(line, (start, start + s.len()))
        };
        Some(LineColumns {
            level: e.severity().map(|v| ColumnCell::owned(v.label())),
            module: present(e.process).map(cell),
            message: cell(e.message),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn syslog_year_zone_stack_and_fields() {
        let mut s =
            neolog_core::Session::new(neolog_core::PluginRegistry::new(crate::builtin_plugins()));
        let d=s.open_text("messages","<27>Dec 31 23:59:59 robot motor[2831]: timeout\n Traceback\nJan  1 00:00:01 robot init: start\n<28>1 2026-01-01T01:00:00+01:00 robot app 3 UID [x a=\"a\\]b\"][y] hi\n");
        let root = s.create_doc_view(d).unwrap();
        let v = s
            .fork_view(
                root,
                "host:robot process:motor pid:2831 facility:daemon level:error",
            )
            .unwrap();
        assert_eq!(s.visible_len(v), 2);
        let doc = s.doc(d).unwrap();
        assert_eq!(
            doc.time_at(2).unwrap() - doc.time_at(0).unwrap(),
            2_000_000_000
        );
        let raw = doc.time_at(0).unwrap();
        let explicit = doc.time_at(3);
        assert_eq!(
            SyslogPlugin.field(&doc.line_text(3), "message").unwrap(),
            "hi"
        );
        s.calibrate(d, 0, 480).unwrap();
        assert_eq!(s.doc(d).unwrap().time_at(3), explicit);
        assert_eq!(s.doc(d).unwrap().time_at(0), Some(raw - 28_800_000_000_000));
    }
}
