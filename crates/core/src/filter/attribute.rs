use crate::{mcap::McapBag, McapClock};
use serde_json::Value;
use std::cmp::Ordering;

#[derive(Debug, Clone)]
pub struct Attribute {
    pub(super) term: String,
    key: String,
    op: Test,
    pub(crate) clock: McapClock,
}
#[derive(Debug, Clone)]
enum Test {
    Exists,
    Changed,
    Transition(Value, Value),
    Compare(Measure, Comparison),
}
#[derive(Debug, Clone, Copy, PartialEq)]
enum Measure {
    Current,
    Delta,
    Rate,
}
#[derive(Debug, Clone)]
enum Comparison {
    Eq(Value, bool),
    Range(Value, Value),
    Order(Ordering, bool, Value),
}

fn number(v: &Value) -> Option<i128> {
    v.as_i64()
        .map(i128::from)
        .or_else(|| v.as_u64().map(i128::from))
}
fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    if let (Some(x), Some(y)) = (number(a), number(b)) {
        Some(x.cmp(&y))
    } else {
        a.as_f64()?.partial_cmp(&b.as_f64()?)
    }
}
fn same(a: &Value, b: &Value) -> bool {
    a == b || compare(a, b) == Some(Ordering::Equal)
}

fn literal(s: &str) -> Result<Value, String> {
    if s.is_empty() {
        return Err("缺少属性值".into());
    }
    if let Some(s) = s.strip_prefix("str:") {
        return Ok(Value::String(super::decode(s)));
    }
    Ok(serde_json::from_str(s).unwrap_or_else(|_| Value::String(super::decode(s))))
}
fn numeric(s: &str) -> Result<Value, String> {
    let v = literal(s)?;
    if v.is_number() {
        Ok(v)
    } else {
        Err("需要数值".into())
    }
}
impl Comparison {
    fn matches(&self, v: &Value) -> bool {
        match self {
            Self::Eq(n, negate) => same(v, n) != *negate,
            Self::Order(order, eq, n) => {
                compare(v, n).is_some_and(|o| o == *order || *eq && o == Ordering::Equal)
            }
            Self::Range(lo, hi) => {
                compare(v, lo).is_some_and(|o| o.is_ge())
                    && compare(v, hi).is_some_and(|o| o.is_le())
            }
        }
    }
}
impl Attribute {
    pub(super) fn parse(term: &str, head: &str, body: &str) -> Result<Self, String> {
        let (name, clock) = match head.split_once('@') {
            Some((name, "header")) => (name, McapClock::HeaderStamp),
            Some((name, "publish")) => (name, McapClock::PublishTime),
            Some((name, "log")) => (name, McapClock::LogTime),
            Some(_) => return Err("无效的属性时钟".into()),
            None => (head, McapClock::LogTime),
        };
        let pos = body.find(['<', '>', '!', '=']).unwrap_or(body.len());
        let (key, rest) = body.split_at(pos);
        if key.is_empty() {
            return Err("需要属性路径".into());
        }
        let op = match name {
            "exists" | "changed" => {
                if !rest.is_empty() {
                    return Err("exists 和 changed 只接受属性路径".into());
                }
                if name == "exists" {
                    Test::Exists
                } else {
                    Test::Changed
                }
            }
            "transition" => {
                let (a, b) = rest
                    .strip_prefix('=')
                    .and_then(|s| s.split_once("->"))
                    .ok_or("格式为 transition:属性=旧值->新值")?;
                Test::Transition(literal(a)?, literal(b)?)
            }
            _ => {
                let measure = match name {
                    "delta" => Measure::Delta,
                    "rate" => Measure::Rate,
                    _ => Measure::Current,
                };
                let op = ["<=", ">=", "!=", "==", "=", "<", ">"]
                    .into_iter()
                    .find(|s| rest.starts_with(s))
                    .ok_or("缺少属性比较符")?;
                let rhs = &rest[op.len()..];
                let cmp = if op.starts_with(['<', '>']) {
                    Comparison::Order(
                        if op.starts_with('>') {
                            Ordering::Greater
                        } else {
                            Ordering::Less
                        },
                        op.len() == 2,
                        numeric(rhs)?,
                    )
                } else if let Some((a, b)) = rhs
                    .split_once("..")
                    .filter(|_| !rhs.starts_with("str:") && op != "!=")
                {
                    let (a, b) = (numeric(a)?, numeric(b)?);
                    if compare(&a, &b) == Some(Ordering::Greater) {
                        return Err("范围下限超过上限".into());
                    }
                    Comparison::Range(a, b)
                } else {
                    if rhs.starts_with(['>', '<', '=', '!']) {
                        return Err("无效的属性比较符".into());
                    }
                    Comparison::Eq(
                        if measure == Measure::Current {
                            literal(rhs)?
                        } else {
                            numeric(rhs)?
                        },
                        op == "!=",
                    )
                };
                Test::Compare(measure, cmp)
            }
        };
        Ok(Self {
            term: term.into(),
            key: super::decode(key),
            op,
            clock,
        })
    }
    pub(crate) fn matches(
        &self,
        bag: &McapBag,
        line: usize,
        previous: impl FnOnce() -> Option<(usize, i64)>,
    ) -> bool {
        let read = |l| {
            bag.selected_attributes(l, &[&self.key])
                .ok()
                .map(|mut m| m.remove(&self.key))
        };
        let Some(now) = read(line) else { return false };
        match &self.op {
            Test::Exists => return now.is_some(),
            Test::Compare(Measure::Current, cmp) => {
                return now.as_ref().is_some_and(|v| cmp.matches(v))
            }
            _ => {}
        }
        let Some((prev, dt)) = previous() else {
            return false;
        };
        let Some(old) = read(prev) else { return false };
        if matches!(self.op, Test::Changed) {
            return old != now;
        }
        let (Some(a), Some(b)) = (old, now) else {
            return false;
        };
        match &self.op {
            Test::Transition(from, to) => same(from, &a) && same(to, &b),
            Test::Compare(measure, cmp) => {
                let delta = match (number(&a), number(&b)) {
                    (Some(x), Some(y)) => {
                        let d = y - x;
                        if *measure == Measure::Delta {
                            if let Ok(i) = i64::try_from(d) {
                                return cmp.matches(&i.into());
                            }
                            if let Ok(i) = u64::try_from(d) {
                                return cmp.matches(&i.into());
                            }
                        }
                        d as f64
                    }
                    _ => match (a.as_f64(), b.as_f64()) {
                        (Some(x), Some(y)) => y - x,
                        _ => return false,
                    },
                };
                let result = if *measure == Measure::Rate {
                    if dt <= 0 {
                        return false;
                    }
                    delta * 1e9 / dt as f64
                } else {
                    delta
                };
                result.is_finite() && cmp.matches(&result.into())
            }
            _ => false,
        }
    }
}
