//! Shared helpers. Pure functions only, so they are cheap to unit-test.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use serde_json::{json, Map, Value};

pub const ACTIVITY_DAYS: i64 = 364;
pub const MAX_SESSION_ROWS: i64 = 500;
pub const COMMIT_WINDOW_HOURS: i64 = 24;
pub const MAX_COMMITS_PER_REPO: usize = 200;
pub const MAX_FILE_ROWS: usize = 15;
pub const MAX_COMMIT_ROWS: usize = 60;
pub const MAX_ROUTER_EVENTS: usize = 30_000;
pub const MAX_ROUTER_ROWS: usize = 400;
pub const MAX_CLINE_MESSAGES: usize = 30_000;
pub const MAX_CLINE_ROWS: usize = 400;
pub const RECOVERED_OPENCODE_TOKENS: i64 = 4_500_000_000;

pub fn num(v: &Value) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub fn get_num(obj: &Map<String, Value>, key: &str) -> f64 {
    obj.get(key).map(num).unwrap_or(0.0)
}

pub fn get_str<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// serde_json number that stays integral when the value is integral.
pub fn jnum(x: f64) -> Value {
    if x.is_finite() && x.fract() == 0.0 && x.abs() < 9.0e15 {
        json!(x as i64)
    } else {
        Value::from(x)
    }
}

fn round_half_even(v: f64) -> f64 {
    let sign = if v.is_sign_negative() { -1.0 } else { 1.0 };
    let a = v.abs();
    let f = a.floor();
    let diff = a - f;
    let r = if (diff - 0.5).abs() < 1e-9 {
        if (f as i64) % 2 == 0 {
            f
        } else {
            f + 1.0
        }
    } else {
        a.round()
    };
    sign * r
}

/// Python's round(): half-to-even, with `nd` decimal places.
pub fn py_round(x: f64, nd: i32) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let m = 10f64.powi(nd);
    round_half_even(x * m) / m
}

pub fn py_round_int(x: f64) -> i64 {
    round_half_even(x) as i64
}

pub fn day_from_ms(ms: i64) -> Option<String> {
    if ms == 0 {
        return None;
    }
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
}

/// Parse the loose ISO timestamps used by Codex Router / Cline.
/// Returns local date, local hour and epoch seconds.
pub fn parse_iso_local(s: &str) -> (Option<String>, Option<i64>, f64) {
    let s = s.trim();
    if s.is_empty() {
        return (None, None, 0.0);
    }
    let normalized = if let Some(stripped) = s.strip_suffix('Z') {
        format!("{stripped}+00:00")
    } else {
        s.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        let local = dt.with_timezone(&Local);
        return (
            Some(local.format("%Y-%m-%d").to_string()),
            Some(local.hour() as i64),
            dt.timestamp() as f64,
        );
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, fmt) {
            if let Some(dt) = Local.from_local_datetime(&naive).single() {
                return (
                    Some(dt.format("%Y-%m-%d").to_string()),
                    Some(dt.hour() as i64),
                    dt.timestamp() as f64,
                );
            }
        }
    }
    (None, None, 0.0)
}

pub fn iso_now() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

pub fn today() -> NaiveDate {
    Local::now().date_naive()
}

pub fn zero_days_window() -> Vec<Value> {
    let end = today();
    let start = end - chrono::Duration::days(ACTIVITY_DAYS - 1);
    let mut out = Vec::with_capacity(ACTIVITY_DAYS as usize);
    let mut d = start;
    while d <= end {
        out.push(json!({
            "date": d.format("%Y-%m-%d").to_string(),
            "msgs": 0,
            "sessions": 0,
            "ti": 0,
            "to": 0,
            "tr": 0,
            "cache": 0,
            "cost": 0.0,
        }));
        d += chrono::Duration::days(1);
    }
    out
}

/// Overlay recorded day rows onto the canonical 52-week window. Numeric keys
/// other than `date`/`total` are carried over (so Codex reqs/ok/err survive).
pub fn pad_activity(days: &[Value]) -> Vec<Value> {
    let mut window = zero_days_window();
    for slot in window.iter_mut() {
        let obj = slot.as_object_mut().unwrap();
        obj.entry("reqs".to_string()).or_insert(json!(0));
        obj.entry("ok".to_string()).or_insert(json!(0));
        obj.entry("err".to_string()).or_insert(json!(0));
    }
    let mut by_date: std::collections::HashMap<String, &Value> = std::collections::HashMap::new();
    for d in days {
        if let Some(date) = d.get("date").and_then(Value::as_str) {
            by_date.insert(date.to_string(), d);
        }
    }
    for slot in window.iter_mut() {
        let date = slot
            .get("date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let Some(entry) = by_date.get(&date) else {
            continue;
        };
        if let Some(entry_obj) = entry.as_object() {
            let slot_obj = slot.as_object_mut().unwrap();
            for (key, value) in entry_obj {
                if key == "date" || key == "total" {
                    continue;
                }
                if !value.is_number() {
                    continue;
                }
                let prev = slot_obj.get(key).map(num).unwrap_or(0.0);
                slot_obj.insert(key.clone(), jnum(prev + num(value)));
            }
        }
    }
    window
}

pub fn day_total(d: &Value) -> f64 {
    let obj = match d.as_object() {
        Some(o) => o,
        None => return 0.0,
    };
    get_num(obj, "ti") + get_num(obj, "to") + get_num(obj, "tr") + get_num(obj, "cache")
}

pub fn router_day_tokens(d: &Value) -> f64 {
    let obj = match d.as_object() {
        Some(o) => o,
        None => return 0.0,
    };
    get_num(obj, "ti") + get_num(obj, "to") + get_num(obj, "tr")
}

pub fn cache_rate(ti: f64, cache: f64) -> f64 {
    let denom = ti + cache;
    if denom != 0.0 {
        py_round(cache / denom * 100.0, 1)
    } else {
        0.0
    }
}

pub fn router_cache_rate(input_total: f64, cached_input: f64) -> f64 {
    if input_total != 0.0 {
        py_round(cached_input.min(input_total) / input_total * 100.0, 1)
    } else {
        0.0
    }
}

pub fn compute_streaks(activity: &[Value], tokens_only: bool) -> Value {
    let active = |slot: &Value| {
        if tokens_only {
            router_day_tokens(slot) > 0.0
        } else {
            let obj = slot.as_object();
            let msgs = obj.map(|o| get_num(o, "msgs")).unwrap_or(0.0);
            msgs > 0.0 || day_total(slot) > 0.0
        }
    };
    let mut slots: &[Value] = activity;
    if let Some(last) = slots.last() {
        if !active(last) {
            slots = &slots[..slots.len() - 1];
        }
    }
    let mut current = 0;
    for slot in slots.iter().rev() {
        if active(slot) {
            current += 1;
        } else {
            break;
        }
    }
    let mut best = 0;
    let mut run = 0;
    for slot in activity {
        if active(slot) {
            run += 1;
            best = best.max(run);
        } else {
            run = 0;
        }
    }
    json!({"current": current, "longest": best})
}

pub fn parse_model(raw: &str) -> String {
    if raw.is_empty() {
        return "—".to_string();
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(obj)) => match obj.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(other) if !other.is_null() => other.to_string(),
            _ => raw.to_string(),
        },
        _ => raw.to_string(),
    }
}

pub fn short_dir(path: &str) -> String {
    if path.is_empty() {
        return "—".to_string();
    }
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() > 2 {
        parts[parts.len() - 2..].join("/")
    } else {
        path.to_string()
    }
}

pub fn fmt_dur_min(minutes: f64) -> String {
    if minutes < 1.0 {
        return "under a minute".to_string();
    }
    if minutes < 60.0 {
        return format!("{} min", py_round_int(minutes));
    }
    format!(
        "{}h {}m",
        py_round_int((minutes / 60.0).floor()),
        py_round_int(minutes % 60.0)
    )
}

pub fn subsystem_for_file(filepath: &str, worktrees: &[String]) -> String {
    let mut best = "";
    for wt in worktrees {
        let w = wt.trim_end_matches('/');
        if !w.is_empty()
            && (filepath == w || filepath.starts_with(&format!("{w}/")))
            && w.len() > best.len()
        {
            best = w;
        }
    }
    if !best.is_empty() {
        let rel = filepath[best.len()..].trim_start_matches('/');
        if rel.is_empty() {
            return "(root)".to_string();
        }
        let first = rel.split('/').next().unwrap_or("");
        return if first.is_empty() {
            "(root)".to_string()
        } else {
            first.to_string()
        };
    }
    let parent = match filepath.rsplit_once('/') {
        Some((p, _)) => p,
        None => "",
    };
    let name = parent.rsplit('/').next().unwrap_or("");
    if name.is_empty() {
        "(root)".to_string()
    } else {
        name.to_string()
    }
}

/// Python `_fmt`: 1.23B / 4.56M / 7.8K / 1,234.
pub fn fmt_compact(n: f64) -> String {
    if !n.is_finite() {
        return n.to_string();
    }
    let a = n.abs();
    if a >= 1_000_000_000.0 {
        format!("{:.2}B", n / 1_000_000_000.0)
    } else if a >= 1_000_000.0 {
        format!("{:.2}M", n / 1_000_000.0)
    } else if a >= 1_000.0 {
        format!("{:.1}K", n / 1_000.0)
    } else {
        format_int_comma(n)
    }
}

pub fn format_int_comma(n: f64) -> String {
    let v = py_round(n, 0) as i64;
    let neg = v < 0;
    let digits = v.abs().to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    if neg {
        format!("-{out}")
    } else {
        out
    }
}

/// JSON that is safe to inline inside a <script> tag.
pub fn json_html(value: &Value) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "null".to_string())
        .replace('<', "\\u003c")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

pub fn router_short(model: &str) -> String {
    if model.is_empty() {
        return "—".to_string();
    }
    match model.split('/').next_back() {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => model.to_string(),
    }
}

pub fn router_is_free(model: &str) -> bool {
    model.ends_with("-free")
}

pub fn what_if_cost(short: &str, ti: f64, to: f64) -> f64 {
    let (pi, po) = match short {
        "muse-spark-1.3-contributor-free"
        | "muse-spark-1.2-contributor-free"
        | "muse-spark-1.2-contributor" => (0.10, 0.20),
        _ => return 0.0,
    };
    py_round(ti / 1e6 * pi + to / 1e6 * po, 6)
}

pub fn cline_is_free(model: &str) -> bool {
    model.ends_with("-free") || model.starts_with("cline-free/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding_matches_python() {
        assert_eq!(py_round(2.5, 0), 2.0);
        assert_eq!(py_round(3.5, 0), 4.0);
        assert_eq!(py_round(-2.5, 0), -2.0);
        assert_eq!(py_round(1.2345, 3), 1.234);
    }

    #[test]
    fn streaks_skip_quiet_today() {
        let mut act = zero_days_window();
        for slot in act.iter_mut().rev().take(5).skip(1) {
            slot["msgs"] = json!(1);
        }
        let s = compute_streaks(&act, false);
        assert_eq!(s["current"], 4);
    }

    #[test]
    fn subsystem_mapping() {
        let wt = vec!["/work/demo".to_string(), "/other/repo".to_string()];
        assert_eq!(subsystem_for_file("/work/demo/app/main.py", &wt), "app");
        assert_eq!(subsystem_for_file("/work/demo/README.md", &wt), "README.md");
        assert_eq!(subsystem_for_file("/tmp/x/build.py", &wt), "x");
        assert_eq!(subsystem_for_file("lonely.py", &wt), "(root)");
    }

    #[test]
    fn compact_format() {
        assert_eq!(fmt_compact(1_234.0), "1.2K");
        assert_eq!(fmt_compact(1_500.0), "1.5K");
        assert_eq!(fmt_compact(2_500_000.0), "2.50M");
    }

    #[test]
    fn cache_math() {
        assert_eq!(cache_rate(100.0, 100.0), 50.0);
        assert_eq!(router_cache_rate(100.0, 120.0), 100.0);
    }
}
