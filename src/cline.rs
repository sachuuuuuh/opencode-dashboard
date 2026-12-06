//! Cline Desktop reader (sessions db + per-session message JSON). Read-only.

use crate::config::{Caches, Config};
use crate::opencode::{collect_repo_commits, connect_ro};
use crate::util::*;
use chrono::{DateTime, Local, TimeZone};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

#[derive(Clone)]
pub struct ClineEvent {
    pub at: Option<String>,
    pub ts: f64,
    pub date: Option<String>,
    pub hour: Option<i64>,
    pub model: String,
    pub short: String,
    pub provider: String,
    pub ti: f64,
    pub cache: f64,
    pub to: f64,
    pub total: f64,
    pub session_id: String,
    pub cwd: String,
    pub prompt: String,
}

fn at_local(ts_ms: f64) -> Option<String> {
    if ts_ms == 0.0 {
        return None;
    }
    // Mirrors datetime.fromtimestamp(ts/1000).astimezone().isoformat():
    // local offset, microsecond precision, fraction omitted when zero.
    let seconds = ts_ms / 1000.0;
    let mut secs = seconds.floor() as i64;
    let mut micros = ((seconds - secs as f64) * 1_000_000.0).round() as i64;
    if micros >= 1_000_000 {
        secs += 1;
        micros = 0;
    }
    let dt = Local
        .timestamp_opt(secs, (micros * 1_000) as u32)
        .single()?;
    let fmt = if micros == 0 {
        chrono::SecondsFormat::Secs
    } else {
        chrono::SecondsFormat::Micros
    };
    Some(dt.to_rfc3339_opts(fmt, false))
}

fn parse_started_at(raw: &str) -> f64 {
    let s = raw.trim();
    if s.is_empty() {
        return 0.0;
    }
    let normalized = if let Some(stripped) = s.strip_suffix('Z') {
        format!("{stripped}+00:00")
    } else {
        s.to_string()
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(&normalized) {
        return dt.timestamp_millis() as f64;
    }
    let (_, _, secs) = parse_iso_local(s);
    secs * 1000.0
}

fn msg_time(ts: f64) -> f64 {
    if ts == 0.0 {
        0.0
    } else {
        ts / 1000.0
    }
}

pub fn parse_cline_messages(
    cline_dir: &Path,
    limit: usize,
) -> Result<(Vec<ClineEvent>, usize, bool), String> {
    let base = cline_dir;
    let mut meta: HashMap<String, (String, String, String, String, String)> = HashMap::new();
    let db_path = base.join("db").join("sessions.db");
    if let Ok(con) = connect_ro(&db_path) {
        if let Ok(mut stmt) = con.prepare(
            "SELECT session_id, provider, model, cwd, workspace_root, started_at, prompt FROM sessions",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                ))
            }) {
                for (sid, provider, model, cwd, workspace, started, prompt) in rows.flatten() {
                    meta.insert(
                        sid,
                        (
                            if provider.is_empty() {
                                "cline".to_string()
                            } else {
                                provider
                            },
                            if model.is_empty() {
                                "—".to_string()
                            } else {
                                model
                            },
                            if !workspace.is_empty() { workspace } else { cwd },
                            started,
                            prompt,
                        ),
                    );
                }
            }
        }
    }

    let sess_dir = base.join("sessions");
    let entries = std::fs::read_dir(&sess_dir)
        .map_err(|_| format!("Cline sessions dir not found: {}", sess_dir.display()))?;
    let mut session_dirs: Vec<(PathBuf, PathBuf, i64)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Ok(read_dir) = std::fs::read_dir(&path) else {
            continue;
        };
        let newest = read_dir
            .flatten()
            .filter_map(|entry| {
                let file = entry.path();
                if !file
                    .file_name()
                    .map(|name| name.to_string_lossy().ends_with(".messages.json"))
                    .unwrap_or(false)
                {
                    return None;
                }
                let mtime = std::fs::metadata(&file)
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_nanos() as i64)
                    .unwrap_or(0);
                Some((file, mtime))
            })
            .max_by_key(|(_, mtime)| *mtime);
        if let Some((msg_file, mtime)) = newest {
            session_dirs.push((path, msg_file, mtime));
        }
    }
    session_dirs.sort_by_key(|(_, _, mtime)| *mtime);
    session_dirs.reverse();

    let mut events: Vec<ClineEvent> = Vec::new();
    let mut unmetered = 0usize;
    let mut truncated_scan = false;
    for (sdir, msg_file, _) in &session_dirs {
        let sid = sdir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let info = meta.get(&sid).cloned().unwrap_or_default();
        let Ok(text) = std::fs::read_to_string(msg_file) else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(Value::Array(msgs)) = data.get("messages") else {
            continue;
        };
        for m in msgs {
            let Value::Object(m) = m else { continue };
            if get_str(m, "role") != "assistant" {
                continue;
            }
            let metrics = m.get("metrics").and_then(Value::as_object);
            let ti = metrics.map(|x| get_num(x, "inputTokens")).unwrap_or(0.0);
            let to = metrics.map(|x| get_num(x, "outputTokens")).unwrap_or(0.0);
            let cr = metrics
                .map(|x| get_num(x, "cacheReadTokens"))
                .unwrap_or(0.0);
            let cw = metrics
                .map(|x| get_num(x, "cacheWriteTokens"))
                .unwrap_or(0.0);
            let total = ti + to + cr + cw;
            let model_info = m.get("modelInfo").and_then(Value::as_object);
            let model = model_info
                .and_then(|x| x.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    if info.1.is_empty() {
                        "—".to_string()
                    } else {
                        info.1.clone()
                    }
                });
            let provider = model_info
                .and_then(|x| x.get("provider"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    if info.0.is_empty() {
                        "cline".to_string()
                    } else {
                        info.0.clone()
                    }
                });
            let mut ts = m.get("ts").map(num).unwrap_or(0.0);
            if ts == 0.0 && !info.3.is_empty() {
                ts = parse_started_at(&info.3);
            }
            let (date, hour, _) = if ts != 0.0 {
                let secs = (ts / 1000.0).floor() as i64;
                match Local.timestamp_opt(secs, 0).single() {
                    Some(dt) => (
                        Some(dt.format("%Y-%m-%d").to_string()),
                        Some(chrono::Timelike::hour(&dt) as i64),
                        0.0,
                    ),
                    None => (None, None, 0.0),
                }
            } else {
                (None, None, 0.0)
            };
            let at = at_local(ts);
            if total == 0.0 {
                unmetered += 1;
                continue;
            }
            events.push(ClineEvent {
                at,
                ts,
                date,
                hour,
                model: model.clone(),
                short: router_short(&model),
                provider,
                ti,
                cache: cr + cw,
                to,
                total,
                session_id: sid.clone(),
                cwd: info.2.clone(),
                prompt: info.4.chars().take(120).collect(),
            });
        }
        if limit > 0 && events.len() >= limit {
            truncated_scan = true;
            break;
        }
    }
    events.sort_by(|a, b| {
        msg_time(a.ts)
            .partial_cmp(&msg_time(b.ts))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.at.as_deref()
                    .unwrap_or("")
                    .cmp(b.at.as_deref().unwrap_or(""))
            })
    });
    let truncated = truncated_scan || (limit > 0 && events.len() > limit);
    if limit > 0 && events.len() > limit {
        events = events[events.len() - limit..].to_vec();
    }
    Ok((events, unmetered, truncated))
}

pub fn query_cline_stats(
    cline_dir: &Path,
    worktrees: &[(String, String)],
) -> Result<Value, String> {
    let base = cline_dir;
    if !base.join("sessions").is_dir() {
        return Err(format!(
            "Cline sessions dir not found: {}",
            base.join("sessions").display()
        ));
    }
    let (events, unmetered, truncated_scan) = parse_cline_messages(cline_dir, MAX_CLINE_MESSAGES)?;
    let ti: f64 = events.iter().map(|e| e.ti).sum();
    let cache: f64 = events.iter().map(|e| e.cache).sum();
    let to: f64 = events.iter().map(|e| e.to).sum();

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
                    ..Default::default()
                },
            );
        }
        let m = by_model.get_mut(&e.model).unwrap();
        m.reqs += 1;
        m.ok += 1;
        m.ti += e.ti;
        m.to += e.to;
        m.cache += e.cache;
        m.total += e.total;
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
                cache_rate(m.ti, m.cache),
                m.provider,
                cline_is_free(name),
                0.0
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
    for e in &events {
        if !by_provider.contains_key(&e.provider) {
            provider_order.push(e.provider.clone());
            by_provider.insert(e.provider.clone(), (0, 0.0));
        }
        let v = by_provider.get_mut(&e.provider).unwrap();
        v.0 += 1;
        v.1 += e.total;
    }

    #[derive(Clone)]
    struct Sess {
        model: String,
        provider: String,
        cwd: String,
        prompt: String,
        ts: f64,
        at: Option<String>,
        msgs: i64,
        ti: f64,
        to: f64,
        cache: f64,
        total: f64,
    }
    let mut by_session: HashMap<String, Sess> = HashMap::new();
    let mut session_order: Vec<String> = Vec::new();
    for e in &events {
        let s = match by_session.get_mut(&e.session_id) {
            Some(s) => s,
            None => {
                session_order.push(e.session_id.clone());
                by_session.entry(e.session_id.clone()).or_insert(Sess {
                    model: e.model.clone(),
                    provider: e.provider.clone(),
                    cwd: e.cwd.clone(),
                    prompt: e.prompt.clone(),
                    ts: 0.0,
                    at: None,
                    msgs: 0,
                    ti: 0.0,
                    to: 0.0,
                    cache: 0.0,
                    total: 0.0,
                })
            }
        };
        s.msgs += 1;
        s.ti += e.ti;
        s.to += e.to;
        s.cache += e.cache;
        s.total += e.total;
        if msg_time(e.ts) >= msg_time(s.ts) {
            s.ts = e.ts;
            s.at = e.at.clone().or(s.at.take());
            s.model = e.model.clone();
            s.provider = e.provider.clone();
        }
    }
    let mut sessions: Vec<Value> = Vec::new();
    for sid in &session_order {
        let Some(v) = by_session.get(sid) else {
            continue;
        };
        let title = if !v.prompt.is_empty() {
            v.prompt.chars().take(80).collect::<String>()
        } else {
            sid.chars().take(80).collect::<String>()
        };
        sessions.push(json!({
            "id": sid,
            "title": title,
            "agent": "cline",
            "model": v.model,
            "provider": v.provider,
            "time_created": jnum(v.ts),
            "at": v.at,
            "worktree": short_dir(&v.cwd),
            "msgs": v.msgs,
            "tokens_input": v.ti,
            "tokens_output": v.to,
            "tokens_reasoning": 0,
            "tokens_cache": v.cache,
            "tokens_total": v.total,
        }));
    }
    sessions.sort_by(|a, b| {
        num(&b["time_created"])
            .partial_cmp(&num(&a["time_created"]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    #[derive(Default)]
    struct Day {
        reqs: i64,
        ok: i64,
        ti: f64,
        to: f64,
        cache: f64,
    }
    let mut day_buckets: HashMap<String, Day> = HashMap::new();
    let mut hour_reqs = [0i64; 24];
    let mut hour_tokens = [0f64; 24];
    for e in &events {
        if let Some(h) = e.hour {
            if (0..24).contains(&h) {
                hour_reqs[h as usize] += 1;
                hour_tokens[h as usize] += e.total;
            }
        }
        let Some(date) = &e.date else { continue };
        let b = day_buckets.entry(date.clone()).or_default();
        b.reqs += 1;
        b.ok += 1;
        b.ti += e.ti;
        b.to += e.to;
        b.cache += e.cache;
    }
    let mut day_keys: Vec<&String> = day_buckets.keys().collect();
    day_keys.sort();
    let mut day_entries: Vec<Value> = Vec::new();
    for d in &day_keys {
        let b = &day_buckets[*d];
        day_entries.push(json!({
            "date": d,
            "msgs": b.reqs,
            "sessions": b.ok,
            "reqs": b.reqs,
            "ok": b.ok,
            "err": 0,
            "ti": py_round(b.ti, 1),
            "to": py_round(b.to, 1),
            "tr": 0,
            "cache": py_round(b.cache, 1),
            "cost": 0,
            "total": py_round(b.ti + b.to + b.cache, 1),
        }));
    }
    let mut activity = pad_activity(&day_entries);
    for slot in activity.iter_mut() {
        let total = py_round(
            num(&slot["ti"]) + num(&slot["to"]) + num(&slot["tr"]) + num(&slot["cache"]),
            1,
        );
        let obj = slot.as_object_mut().unwrap();
        obj.insert("total".to_string(), jnum(total));
        let reqs = obj.get("reqs").cloned().unwrap_or_else(|| json!(0));
        obj.entry("reqs".to_string()).or_insert(reqs);
    }

    let mut recent: Vec<&ClineEvent> = events.iter().collect();
    recent.sort_by(|a, b| {
        msg_time(b.ts)
            .partial_cmp(&msg_time(a.ts))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.at.as_deref()
                    .unwrap_or("")
                    .cmp(a.at.as_deref().unwrap_or(""))
            })
    });
    recent.truncate(MAX_CLINE_ROWS);
    let recent_rows: Vec<Value> = recent
        .iter()
        .map(|e| {
            json!({
                "at": e.at,
                "ts": jnum(e.ts),
                "date": e.date,
                "hour": e.hour,
                "model": e.model,
                "short": e.short,
                "provider": e.provider,
                "status": 200,
                "ok": true,
                "ti": e.ti,
                "cache": e.cache,
                "to": e.to,
                "total": e.total,
                "ms": 0.0,
                "free": cline_is_free(&e.model),
                "session_id": e.session_id,
                "cwd": e.cwd,
                "prompt": e.prompt,
            })
        })
        .collect();

    let mut ok_times: Vec<(f64, f64)> = events
        .iter()
        .filter(|e| msg_time(e.ts) > 0.0)
        .map(|e| (msg_time(e.ts) * 1000.0, e.total))
        .collect();
    ok_times.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let window_ms = (COMMIT_WINDOW_HOURS * 3600 * 1000) as f64;
    let mut c_commit_rows: Vec<Value> = Vec::new();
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
        c_commit_rows.push(json!([
            c.sha,
            c.subject.chars().take(72).collect::<String>(),
            c.date,
            c.project,
            c.files,
            c.add,
            c.del,
            py_round(toks, 1),
            reqs
        ]));
    }
    c_commit_rows.sort_by(|a, b| {
        num(&b[7])
            .partial_cmp(&num(&a[7]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    c_commit_rows.truncate(MAX_COMMIT_ROWS);

    let totals = json!({
        "requests": events.len(),
        "ok": events.len(),
        "errors": 0,
        "err429": 0,
        "err500": 0,
        "unmetered": unmetered,
        "tokens_input": ti,
        "tokens_output": to,
        "tokens_reasoning": 0,
        "tokens_cache_read": cache,
        "tokens_cache_write": 0,
        "tokens_total": ti + to + cache,
        "cache_rate": cache_rate(ti, cache),
        "models": by_model.len(),
        "providers": by_provider.len(),
        "what_if_cost": 0,
        "avg_ms": 0,
        "sessions": by_session.len(),
        "messages": events.len(),
        "cost": 0,
        "avg_duration_min": 0,
        "avg_tokens_per_session": if by_session.is_empty() { 0.0 } else {
            py_round((ti + to + cache) / by_session.len() as f64, 0)
        },
        "avg_tokens_per_metered": if events.is_empty() { 0.0 } else {
            py_round((ti + to + cache) / events.len() as f64, 0)
        },
    });

    let biggest_day = day_entries.iter().fold(None::<&Value>, |acc, d| match acc {
        Some(b) if num(&b["total"]) >= num(&d["total"]) => Some(b),
        _ => Some(d),
    });
    let top_model = model_rows.first();
    let biggest_req = events.iter().fold(None::<&ClineEvent>, |acc, e| match acc {
        Some(b) if b.total >= e.total => Some(b),
        _ => Some(e),
    });
    let biggest_sess = sessions.iter().fold(None::<&Value>, |acc, s| match acc {
        Some(b) if num(&b["tokens_total"]) >= num(&s["tokens_total"]) => Some(b),
        _ => Some(s),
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
        "Cline ran {} assistant messages across {} sessions and {} models.",
        format_int_comma(events.len() as f64),
        by_session.len(),
        by_model.len()
    ));
    if let Some(m) = top_model {
        insights.push(format!(
            "Top model: {} — {} tokens over {} messages.",
            router_short(m[0].as_str().unwrap_or("")),
            format_int_comma(num(&m[2])),
            format_int_comma(num(&m[1]))
        ));
    } else {
        insights.push(String::new());
    }
    if let Some(d) = biggest_day {
        insights.push(format!(
            "Busiest day: {} — {} tokens, {} messages.",
            d["date"].as_str().unwrap_or(""),
            format_int_comma(num(&d["total"])),
            d["reqs"]
        ));
    } else {
        insights.push("No Cline activity recorded yet.".to_string());
    }
    if unmetered > 0 {
        insights.push(format!(
            "{} assistant messages reported no token counts — excluded from all counts.",
            format_int_comma(unmetered as f64)
        ));
    }
    if truncated_scan {
        insights.push(format!(
            "Showing the most recent {} of the scanned Cline messages — totals cover that window only.",
            format_int_comma(events.len() as f64)
        ));
    }
    insights.retain(|s| !s.is_empty());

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

    // Keep original insertion order for ties (stable descending sort).

    Ok(json!({
        "source": "cline",
        "source_label": "Cline data",
        "totals": totals,
        "models": model_rows,
        "providers": providers,
        "sessions": sessions,
        "days": day_entries,
        "hours": hours,
        "commits": c_commit_rows,
        "activity": activity,
        "requests": recent_rows,
        "insights": insights,
        "records": {
            "biggest_day": biggest_day.map(|d| json!({
                "date": d["date"], "total": d["total"], "sessions": d["reqs"]
            })),
            "biggest_session": biggest_sess.map(|s| json!({
                "title": s["title"], "total": s["tokens_total"], "model": s["model"]
            })),
            "fastest_burn": Value::Null,
            "biggest_model": top_model.map(|m| json!({
                "name": m[0], "total": m[2], "requests": m[1]
            })),
            "biggest_request": biggest_req.map(|e| json!({
                "at": e.at, "model": e.model, "total": e.total
            })),
            "peak_hour": peak_hour,
            "streaks": compute_streaks(&activity, false),
        },
        "range": range,
        "generated_at": iso_now(),
        "scanned": events.len(),
        "truncated": truncated_scan,
    }))
}

pub fn blank_cline_stats(error: Option<&str>) -> Value {
    let mut stats = json!({
        "source": "cline",
        "source_label": "Cline data",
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
        "sessions": [],
        "days": [],
        "hours": (0..24).map(|_| json!(0)).collect::<Vec<_>>(),
        "commits": [],
        "activity": zero_days_window(),
        "requests": [],
        "insights": ["No Cline activity found."],
        "records": {
            "biggest_day": null, "biggest_session": null, "fastest_burn": null,
            "biggest_model": null, "biggest_request": null, "peak_hour": null,
            "streaks": {"current": 0, "longest": 0}
        },
        "range": "no activity",
        "generated_at": iso_now(),
        "scanned": 0, "truncated": false,
    });
    if let Some(error) = error {
        stats["error"] = json!(error);
    }
    stats
}

fn cline_fingerprint(cline_dir: &Path) -> String {
    let base = cline_dir;
    let db = base.join("db").join("sessions.db");
    let mut out = String::new();
    for q in [
        db.clone(),
        PathBuf::from(format!("{}-wal", db.display())),
        PathBuf::from(format!("{}-shm", db.display())),
    ] {
        match std::fs::metadata(&q) {
            Ok(st) => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    out.push_str(&format!("{}:{}:{}|", q.display(), st.mtime(), st.size()));
                }
                #[cfg(not(unix))]
                {
                    out.push_str(&format!("{}:{}:{}|", q.display(), st.len(), st.len()));
                }
            }
            Err(_) => out.push_str(&format!("{}:None|", q.display())),
        }
    }
    let mut newest: (Option<i64>, Option<u64>) = (None, None);
    if let Ok(rd) = std::fs::read_dir(base.join("sessions")) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_dir() {
                continue;
            }
            if let Ok(md) = std::fs::read_dir(&p) {
                for f in md.flatten() {
                    let fp = f.path();
                    if fp
                        .file_name()
                        .map(|n| n.to_string_lossy().ends_with(".messages.json"))
                        .unwrap_or(false)
                    {
                        if let Ok(st) = std::fs::metadata(&fp) {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::MetadataExt;
                                if newest.0.is_none() || st.mtime() > newest.0.unwrap() {
                                    newest = (Some(st.mtime()), Some(st.size()));
                                }
                            }
                            #[cfg(not(unix))]
                            {
                                let m = st
                                    .modified()
                                    .ok()
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs() as i64);
                                if newest.0.is_none() || m > newest.0 {
                                    newest = (m, Some(st.len()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out.push_str(&format!("cline-newest:{:?}:{:?}", newest.0, newest.1));
    out
}

pub fn cached_cline_stats(
    cfg: &Config,
    caches: &Caches,
    worktrees: &[(String, String)],
) -> Result<Arc<Value>, String> {
    let cline_dir = PathBuf::from(&cfg.cline_dir);
    if !cline_dir.join("sessions").is_dir() {
        return Err(format!(
            "Cline sessions dir not found: {}",
            cline_dir.join("sessions").display()
        ));
    }
    let key = format!("{:?}|{:?}", cline_fingerprint(&cline_dir), worktrees);
    if let Some((k, v)) = caches.cline.lock().unwrap().as_ref() {
        if *k == key {
            return Ok(v.clone());
        }
    }
    let stats = query_cline_stats(&cline_dir, worktrees)?;
    let arc = Arc::new(stats);
    *caches.cline.lock().unwrap() = Some((key, arc.clone()));
    Ok(arc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_synthetic_cline() {
        let root = std::env::temp_dir().join(format!("ocd-cline-{}", std::process::id()));
        let sessions = root.join("sessions").join("s1");
        std::fs::create_dir_all(&sessions).unwrap();
        let msgs = json!({"messages": [
            {"role": "user", "ts": 1700000000000i64},
            {"role": "assistant", "ts": 1700000001000i64,
             "modelInfo": {"id": "cline-free/x", "provider": "cline"},
             "metrics": {"inputTokens": 100, "outputTokens": 50,
                         "cacheReadTokens": 10, "cacheWriteTokens": 5}},
            {"role": "assistant", "ts": 1700000002000i64, "metrics": {}}
        ]});
        std::fs::write(
            sessions.join("s1.messages.json"),
            serde_json::to_string(&msgs).unwrap(),
        )
        .unwrap();
        let (limited, _, truncated) = parse_cline_messages(&root, 1).unwrap();
        assert_eq!(limited.len(), 1);
        assert!(truncated);

        let stats = query_cline_stats(&root, &[]).unwrap();
        assert_eq!(stats["totals"]["requests"], 1);
        assert_eq!(stats["totals"]["tokens_total"], 165.0);
        assert_eq!(stats["totals"]["unmetered"], 1);
        assert_eq!(stats["sessions"][0]["tokens_cache"], 15.0);
        let _ = std::fs::remove_dir_all(root);
    }
}
