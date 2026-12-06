//! Codex Router usage-events reader (JSONL). Read-only by construction.

use crate::config::{Caches, Config};
use crate::opencode::collect_repo_commits;
use crate::util::*;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone)]
pub struct RouterEvent {
    pub at: Value,
    pub at_str: String,
    pub time_key: f64,
    pub date: Option<String>,
    pub hour: Option<i64>,
    pub model: String,
    pub short: String,
    pub provider: String,
    pub status: i64,
    pub ok: bool,
    pub ti: f64,
    pub cache: f64,
    pub to: f64,
    pub total: f64,
    pub ms: f64,
    pub free: bool,
    pub what_if: f64,
}

fn int_or_zero(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn parse_router_events_with_count(
    path: &Path,
    limit: usize,
) -> Result<(Vec<RouterEvent>, usize), String> {
    let file = std::fs::File::open(path)
        .map_err(|_| format!("Router usage file not found: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut lines = VecDeque::new();
    let mut total_lines = 0usize;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        total_lines += 1;
        if limit == 0 {
            lines.push_back(std::mem::take(&mut line));
        } else {
            lines.push_back(std::mem::take(&mut line));
            while lines.len() > limit {
                lines.pop_front();
            }
        }
    }
    let mut events = Vec::with_capacity(lines.len());
    for line in lines {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(Value::Object(e)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let model = match e.get("model").and_then(Value::as_str) {
            Some(s) if !s.is_empty() => s.to_string(),
            _ => "—".to_string(),
        };
        let status = int_or_zero(e.get("status"));
        let ok = status == 0 || status == 200 || (200..300).contains(&status);
        let ti = get_num(&e, "inputTokens");
        let cache = get_num(&e, "cachedInputTokens");
        let to = get_num(&e, "outputTokens");
        let mut total = get_num(&e, "totalTokens");
        if total == 0.0 {
            total = ti + to;
        }
        let ms = get_num(&e, "durationMs");
        let at = e.get("at").cloned().unwrap_or(Value::Null);
        let at_str = at.as_str().map(|s| s.to_string()).unwrap_or_default();
        let (date, hour, time_key) = parse_iso_local(&at_str);
        let short = router_short(&model);
        events.push(RouterEvent {
            at,
            at_str,
            time_key,
            date,
            hour,
            model: model.clone(),
            short: short.clone(),
            provider: e
                .get("provider")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("—")
                .to_string(),
            status,
            ok,
            ti,
            cache,
            to,
            total,
            ms,
            free: router_is_free(&model),
            what_if: what_if_cost(&short, ti, to),
        });
    }
    Ok((events, total_lines))
}

pub fn read_rate_limits(path: &Path) -> Value {
    match std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    {
        Some(Value::Object(o)) => Value::Object(o),
        _ => json!({}),
    }
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn query_router_stats(
    events_path: &Path,
    limits_path: Option<&Path>,
    worktrees: &[(String, String)],
) -> Result<Value, String> {
    let (scanned, total_lines) = parse_router_events_with_count(events_path, MAX_ROUTER_EVENTS)?;
    let truncated = total_lines > MAX_ROUTER_EVENTS;

    let unmetered = scanned.iter().filter(|e| e.ok && e.total == 0.0).count();
    let events: Vec<&RouterEvent> = scanned.iter().filter(|e| !e.ok || e.total != 0.0).collect();
    let ok_events: Vec<&RouterEvent> = events.iter().copied().filter(|e| e.ok).collect();
    let err_events: Vec<&RouterEvent> = events.iter().copied().filter(|e| !e.ok).collect();
    let err429 = events.iter().filter(|e| e.status == 429).count();
    let err500 = events.iter().filter(|e| e.status >= 500).count();

    let ti: f64 = ok_events.iter().map(|e| e.ti).sum();
    let cache: f64 = ok_events.iter().map(|e| e.cache).sum();
    let to: f64 = ok_events.iter().map(|e| e.to).sum();
    let what_if = py_round(ok_events.iter().map(|e| e.what_if).sum::<f64>(), 4);
    let free_unpriced = ok_events
        .iter()
        .filter(|e| e.free && e.what_if == 0.0)
        .count();
    let ms_vals: Vec<f64> = ok_events
        .iter()
        .filter(|e| e.ms > 0.0)
        .map(|e| e.ms)
        .collect();
    let avg_ms = if ms_vals.is_empty() {
        0.0
    } else {
        py_round(ms_vals.iter().sum::<f64>() / ms_vals.len() as f64, 1)
    };

    #[derive(Default)]
    struct M {
        provider: String,
        reqs: i64,
        ok: i64,
        err: i64,
        ti: f64,
        to: f64,
        cache: f64,
        total: f64,
        what_if: f64,
        ms: f64,
        free: bool,
    }
    let mut by_model: HashMap<String, M> = HashMap::new();
    let mut model_order: Vec<String> = Vec::new();
    for e in &events {
        if !by_model.contains_key(&e.model) {
            model_order.push(e.model.clone());
            by_model.insert(
                e.model.clone(),
                M {
                    provider: e.provider.clone(),
                    free: e.free,
                    ..Default::default()
                },
            );
        }
        let entry = by_model.get_mut(&e.model).unwrap();
        entry.reqs += 1;
        if e.ok {
            entry.ok += 1;
            entry.ti += e.ti;
            entry.to += e.to;
            entry.cache += e.cache;
            entry.total += e.total;
            entry.what_if += e.what_if;
        } else {
            entry.err += 1;
        }
        entry.ms += e.ms;
    }

    let mut model_rows: Vec<Value> = model_order
        .iter()
        .filter_map(|name| by_model.get(name).map(|m| (name, m)))
        .map(|(name, m)| {
            let tot = m.total;
            json!([
                name,
                m.reqs,
                tot,
                m.ti,
                m.to,
                m.cache,
                m.ok,
                m.err,
                if m.ok != 0 {
                    py_round(tot / m.ok as f64, 0)
                } else {
                    0.0
                },
                router_cache_rate(m.ti, m.cache),
                m.provider,
                m.free,
                py_round(m.what_if, 4)
            ])
        })
        .collect();
    model_rows.sort_by(|a, b| {
        num(&b[2])
            .partial_cmp(&num(&a[2]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut by_provider: HashMap<String, (i64, f64)> = HashMap::new();
    let mut provider_order: Vec<String> = Vec::new();
    for e in &ok_events {
        if !by_provider.contains_key(&e.provider) {
            provider_order.push(e.provider.clone());
            by_provider.insert(e.provider.clone(), (0, 0.0));
        }
        let v = by_provider.get_mut(&e.provider).unwrap();
        v.0 += 1;
        v.1 += e.total;
    }

    #[derive(Default)]
    struct Day {
        reqs: i64,
        ok: i64,
        err: i64,
        err429: i64,
        err500: i64,
        ti: f64,
        to: f64,
        cache: f64,
        what_if: f64,
    }
    let mut day_buckets: HashMap<String, Day> = HashMap::new();
    let mut hour_reqs = [0i64; 24];
    let mut hour_tokens = [0f64; 24];
    for e in &events {
        if let Some(h) = e.hour {
            if (0..24).contains(&h) {
                hour_reqs[h as usize] += 1;
                if e.ok {
                    hour_tokens[h as usize] += e.total;
                }
            }
        }
        let Some(date) = &e.date else { continue };
        let b = day_buckets.entry(date.clone()).or_default();
        b.reqs += 1;
        if e.status == 429 {
            b.err429 += 1;
        }
        if e.status >= 500 {
            b.err500 += 1;
        }
        if e.ok {
            b.ok += 1;
            b.ti += e.ti;
            b.to += e.to;
            b.cache += e.cache;
            b.what_if += e.what_if;
        } else {
            b.err += 1;
        }
    }

    let mut day_keys: Vec<&String> = day_buckets.keys().collect();
    day_keys.sort();
    let mut day_entries: Vec<Value> = Vec::new();
    for d in &day_keys {
        let b = &day_buckets[*d];
        let tot = b.ti + b.to;
        day_entries.push(json!({
            "date": d,
            "msgs": b.reqs,
            "sessions": b.ok,
            "reqs": b.reqs,
            "ok": b.ok,
            "err": b.err,
            "err429": b.err429,
            "err500": b.err500,
            "ti": py_round(b.ti, 1),
            "to": py_round(b.to, 1),
            "tr": 0,
            "cache": py_round(b.cache, 1),
            "cost": py_round(b.what_if, 4),
            "what_if": py_round(b.what_if, 4),
            "total": py_round(tot, 1),
        }));
    }
    let mut activity = pad_activity(&day_entries);
    for slot in activity.iter_mut() {
        let total = py_round(num(&slot["ti"]) + num(&slot["to"]) + num(&slot["tr"]), 1);
        let obj = slot.as_object_mut().unwrap();
        obj.insert("total".to_string(), jnum(total));
        let reqs = obj.get("reqs").cloned().unwrap_or_else(|| json!(0));
        obj.entry("reqs".to_string()).or_insert(reqs);
        if obj.get("reqs").map(num).unwrap_or(0.0) == 0.0 {
            let msgs = obj.get("msgs").map(num).unwrap_or(0.0);
            obj.insert("reqs".to_string(), jnum(msgs));
        }
    }

    let mut recent: Vec<&RouterEvent> = events.clone();
    recent.sort_by(|a, b| {
        b.time_key
            .partial_cmp(&a.time_key)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.at_str.cmp(&a.at_str))
    });
    recent.truncate(MAX_ROUTER_ROWS);
    let recent_rows: Vec<Value> = recent
        .iter()
        .map(|e| {
            json!({
                "at": e.at,
                "date": e.date,
                "hour": e.hour,
                "model": e.model,
                "short": e.short,
                "provider": e.provider,
                "status": e.status,
                "ok": e.ok,
                "ti": e.ti,
                "cache": e.cache,
                "to": e.to,
                "total": e.total,
                "ms": e.ms,
                "free": e.free,
                "what_if": e.what_if,
            })
        })
        .collect();

    let mut ok_times: Vec<(f64, f64)> = ok_events
        .iter()
        .filter(|e| e.time_key > 0.0)
        .map(|e| (e.time_key * 1000.0, e.total))
        .collect();
    ok_times.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let window_ms = (COMMIT_WINDOW_HOURS * 3600 * 1000) as f64;
    let mut r_commit_rows: Vec<Value> = Vec::new();
    for c in collect_repo_commits(worktrees, MAX_COMMITS_PER_REPO) {
        let lo = c.time as f64 - window_ms;
        let mut toks = 0.0;
        let mut reqs = 0i64;
        for (t_ms, tot) in &ok_times {
            if *t_ms > c.time as f64 {
                break;
            }
            if *t_ms >= lo {
                toks += *tot;
                reqs += 1;
            }
        }
        r_commit_rows.push(json!([
            c.sha,
            truncate_chars(&c.subject, 72),
            c.date,
            c.project,
            c.files,
            c.add,
            c.del,
            py_round(toks, 1),
            reqs
        ]));
    }
    r_commit_rows.sort_by(|a, b| {
        num(&b[7])
            .partial_cmp(&num(&a[7]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    r_commit_rows.truncate(MAX_COMMIT_ROWS);

    let avg_per_session = if ok_events.is_empty() {
        0.0
    } else {
        py_round((ti + to) / ok_events.len() as f64, 0)
    };

    let totals = json!({
        "requests": events.len(),
        "ok": ok_events.len(),
        "errors": err_events.len(),
        "err429": err429,
        "err500": err500,
        "unmetered": unmetered,
        "tokens_input": ti,
        "tokens_output": to,
        "tokens_reasoning": 0,
        "tokens_cache_read": cache,
        "tokens_cache_write": 0,
        "tokens_total": ti + to,
        "cache_rate": router_cache_rate(ti, cache),
        "models": by_model.len(),
        "providers": by_provider.len(),
        "what_if_cost": what_if,
        "avg_ms": avg_ms,
        "sessions": ok_events.len(),
        "messages": events.len(),
        "cost": 0,
        "avg_duration_min": 0,
        "avg_tokens_per_session": avg_per_session,
        "avg_tokens_per_metered": avg_per_session,
    });

    let biggest_day = day_entries.iter().fold(None::<&Value>, |acc, d| match acc {
        Some(b) if num(&b["total"]) >= num(&d["total"]) => Some(b),
        _ => Some(d),
    });
    let top_model = model_rows.first();
    let biggest_req = ok_events
        .iter()
        .fold(None::<&&RouterEvent>, |acc, e| match acc {
            Some(b) if b.total >= e.total => Some(b),
            _ => Some(e),
        });
    let has_hour = hour_tokens.iter().any(|v| *v != 0.0);
    let peak_hour = if has_hour {
        let mut best = 0usize;
        for h in 1..24 {
            if hour_tokens[h] > hour_tokens[best] {
                best = h;
            }
        }
        Some(best)
    } else {
        None
    };

    let mut insights: Vec<String> = Vec::new();
    insights.push(format!(
        "Codex made {} requests across {} models — {} ok, {} errors.",
        format_int_comma(events.len() as f64),
        by_model.len(),
        format_int_comma(ok_events.len() as f64),
        format_int_comma(err_events.len() as f64)
    ));
    if let Some(m) = top_model {
        insights.push(format!(
            "Top model: {} — {} tokens over {} requests.",
            router_short(m[0].as_str().unwrap_or("")),
            format_int_comma(num(&m[2])),
            format_int_comma(num(&m[1]))
        ));
    } else {
        insights.push(String::new());
    }
    if let Some(d) = biggest_day {
        insights.push(format!(
            "Busiest day: {} — {} tokens, {} requests.",
            d["date"].as_str().unwrap_or(""),
            format_int_comma(num(&d["total"])),
            d["reqs"]
        ));
    } else {
        insights.push("No Codex activity recorded yet.".to_string());
    }
    if err429 > 0 {
        insights.push(format!(
            "{} requests hit 429 rate limits — usually free-model capacity, not token size.",
            err429
        ));
    }
    if unmetered > 0 {
        insights.push(format!(
            "{} successful requests reported no token counts (local / unmetered models) — excluded from all counts and averages.",
            format_int_comma(unmetered as f64)
        ));
    }
    if free_unpriced > 0 {
        insights.push(format!(
            "What-if paid ${:.2} covers only models with known pricing (muse-spark) — {} other free-model requests have no rate on file.",
            what_if,
            format_int_comma(free_unpriced as f64)
        ));
    }
    if truncated {
        insights.push(format!(
            "Showing the most recent {} of {} events — totals cover the scanned window only.",
            format_int_comma(scanned.len() as f64),
            format_int_comma(total_lines as f64)
        ));
    }
    insights.retain(|s| !s.is_empty());

    let limits = limits_path
        .map(read_rate_limits)
        .unwrap_or_else(|| json!({}));

    let mut providers: Vec<Value> = provider_order
        .iter()
        .filter_map(|k| by_provider.get(k).map(|v| (k, v)))
        .map(|(k, (reqs, toks))| json!([k, reqs, py_round(*toks, 1)]))
        .collect();
    providers.sort_by(|a, b| {
        num(&b[2])
            .partial_cmp(&num(&a[2]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let hours: Vec<Value> = (0..24).map(|h| json!(hour_reqs[h])).collect();
    let range = if day_entries.is_empty() {
        "no activity".to_string()
    } else {
        format!(
            "{} → {}",
            day_entries[0]["date"].as_str().unwrap_or(""),
            day_entries[day_entries.len() - 1]["date"]
                .as_str()
                .unwrap_or("")
        )
    };

    Ok(json!({
        "source": "router",
        "source_label": "Codex data",
        "totals": totals,
        "models": model_rows,
        "providers": providers,
        "days": day_entries,
        "hours": hours,
        "commits": r_commit_rows,
        "activity": activity,
        "requests": recent_rows,
        "rate_limits": limits,
        "insights": insights,
        "records": {
            "biggest_day": biggest_day.map(|d| json!({
                "date": d["date"], "total": d["total"], "sessions": d["reqs"]
            })),
            "biggest_session": Value::Null,
            "fastest_burn": Value::Null,
            "biggest_model": top_model.map(|m| json!({
                "name": m[0], "total": m[2], "requests": m[1]
            })),
            "biggest_request": biggest_req.map(|e| json!({
                "at": e.at, "model": e.model, "total": e.total
            })),
            "peak_hour": peak_hour,
            "streaks": compute_streaks(&activity, true),
        },
        "range": range,
        "generated_at": iso_now(),
        "scanned": scanned.len(),
        "total_lines": total_lines,
        "truncated": truncated,
    }))
}

pub fn blank_router_stats(error: Option<&str>) -> Value {
    let mut stats = json!({
        "source": "router",
        "source_label": "Codex data",
        "totals": {
            "requests": 0, "ok": 0, "errors": 0, "err429": 0, "err500": 0,
            "unmetered": 0,
            "tokens_input": 0, "tokens_output": 0, "tokens_reasoning": 0,
            "tokens_cache_read": 0, "tokens_cache_write": 0, "tokens_total": 0,
            "cache_rate": 0.0, "models": 0, "providers": 0, "what_if_cost": 0,
            "avg_ms": 0, "sessions": 0, "messages": 0, "cost": 0,
            "avg_duration_min": 0, "avg_tokens_per_session": 0,
            "avg_tokens_per_metered": 0
        },
        "models": [],
        "providers": [],
        "days": [],
        "hours": (0..24).map(|_| json!(0)).collect::<Vec<_>>(),
        "commits": [],
        "activity": zero_days_window(),
        "requests": [],
        "rate_limits": {},
        "insights": ["No Codex activity found."],
        "records": {
            "biggest_day": null, "biggest_session": null, "fastest_burn": null,
            "biggest_model": null, "biggest_request": null, "peak_hour": null,
            "streaks": {"current": 0, "longest": 0}
        },
        "range": "no activity",
        "generated_at": iso_now(),
        "scanned": 0, "total_lines": 0, "truncated": false,
    });
    if let Some(error) = error {
        stats["error"] = json!(error);
    }
    stats
}

fn file_stat(path: &Path) -> (String, Option<i64>, Option<u64>) {
    match std::fs::metadata(path) {
        Ok(st) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                (
                    path.display().to_string(),
                    Some(st.mtime()),
                    Some(st.size()),
                )
            }
            #[cfg(not(unix))]
            {
                (
                    path.display().to_string(),
                    st.modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64),
                    Some(st.len()),
                )
            }
        }
        Err(_) => (path.display().to_string(), None, None),
    }
}

pub fn cached_router_stats(
    cfg: &Config,
    caches: &Caches,
    worktrees: &[(String, String)],
) -> Result<Arc<Value>, String> {
    let events = PathBuf::from(&cfg.router_events);
    if !events.exists() {
        return Err(format!("Router usage file not found: {}", events.display()));
    }
    let mut key = String::new();
    key.push_str(&format!("{:?}", file_stat(&events)));
    if cfg.router_limits.exists() {
        key.push_str(&format!("{:?}", file_stat(&cfg.router_limits)));
    }
    key.push_str(&format!("{:?}", worktrees));
    if let Some((k, v)) = caches.router.lock().unwrap().as_ref() {
        if *k == key {
            return Ok(v.clone());
        }
    }
    let stats = query_router_stats(&events, Some(&PathBuf::from(&cfg.router_limits)), worktrees)?;
    let arc = Arc::new(stats);
    *caches.router.lock().unwrap() = Some((key, arc.clone()));
    Ok(arc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_events_and_totals() {
        let dir = std::env::temp_dir().join(format!("ocd-router-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("usage-events.jsonl");
        let rows = [
            json!({"at": "2026-09-05T09:00:00+00:00", "model": "a/b-free", "provider": "p",
                   "status": 200, "durationMs": 10, "inputTokens": 100,
                   "cachedInputTokens": 40, "outputTokens": 20, "totalTokens": 120}),
            json!({"at": "2026-09-05T10:00:00+00:00", "model": "a/b-free", "provider": "p",
                   "status": 429}),
            json!({"at": "2026-09-04T15:30:00.000Z", "model": "m", "provider": "q",
                   "status": 200, "inputTokens": 1, "outputTokens": 1, "totalTokens": 2}),
        ];
        let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let (events, total_lines) = parse_router_events_with_count(&path, 2).unwrap();
        assert_eq!(total_lines, 3);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].status, 429);

        let stats = query_router_stats(&path, None, &[]).unwrap();
        assert_eq!(stats["totals"]["requests"], 3);
        assert_eq!(stats["totals"]["ok"], 2);
        assert_eq!(stats["totals"]["errors"], 1);
        assert_eq!(stats["totals"]["err429"], 1);
        assert_eq!(stats["totals"]["tokens_input"], 101.0);
        assert_eq!(stats["totals"]["tokens_output"], 21.0);
        assert_eq!(stats["totals"]["cache_rate"], 39.6);
        assert_eq!(stats["requests"][0]["at"], "2026-09-05T10:00:00+00:00");
        let _ = std::fs::remove_dir_all(dir);
    }
}
