//! OpenCode SQLite reader. The source database is opened READ-ONLY and is
//! never written by this crate. The deletion-proof ledger is a separate file.

use crate::config::{Caches, Config};
use crate::util::*;
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

fn path_to_uri(path: &Path) -> String {
    let mut out = String::from("file:");
    for ch in path.to_string_lossy().chars() {
        match ch {
            '%' => out.push_str("%25"),
            '?' => out.push_str("%3f"),
            '#' => out.push_str("%23"),
            ' ' => out.push_str("%20"),
            _ => out.push(ch),
        }
    }
    out
}

/// Open a SQLite database strictly read-only.
pub fn connect_ro(db: &Path) -> Result<Connection, String> {
    if !db.exists() {
        return Err(format!("Database not found: {}", db.display()));
    }
    let uri = format!("{}?mode=ro", path_to_uri(db));
    let con = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    // Connection-level guard only: no writes are attempted anywhere.
    let _ = con.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;");
    Ok(con)
}

fn tables(con: &Connection) -> HashSet<String> {
    let mut out = HashSet::new();
    if let Ok(mut stmt) = con.prepare("SELECT name FROM sqlite_master WHERE type='table'") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for r in rows.flatten() {
                out.insert(r);
            }
        }
    }
    out
}

fn session_table(con: &Connection) -> String {
    if tables(con).contains("session_v2") {
        "session_v2".to_string()
    } else {
        "session".to_string()
    }
}

fn message_table(con: &Connection) -> String {
    if tables(con).contains("session_message") {
        "session_message".to_string()
    } else {
        "message".to_string()
    }
}

fn part_table(con: &Connection) -> String {
    if tables(con).contains("session_part") {
        "session_part".to_string()
    } else {
        "part".to_string()
    }
}

fn has_table(con: &Connection, name: &str) -> bool {
    tables(con).contains(name)
}

#[derive(Clone)]
struct Roll {
    start_day: Option<String>,
    ti: f64,
    to: f64,
    tr: f64,
    cr: f64,
    cw: f64,
    cost: f64,
    total: f64,
}

#[derive(Clone)]
struct Entry {
    day: Option<String>,
    ti: f64,
    to: f64,
    tr: f64,
    cr: f64,
    cw: f64,
    cost: f64,
}

impl Entry {
    fn token_total(&self) -> f64 {
        self.ti + self.to + self.tr + self.cr + self.cw
    }
}

struct Tokens {
    ti: f64,
    to: f64,
    tr: f64,
    cr: f64,
    cw: f64,
    cost: f64,
}

fn parse_tokens(data: &Value) -> Tokens {
    let obj = data.as_object();
    let tokens = obj.and_then(|o| o.get("tokens")).and_then(Value::as_object);
    let ti = tokens.map(|t| get_num(t, "input")).unwrap_or(0.0);
    let to = tokens.map(|t| get_num(t, "output")).unwrap_or(0.0);
    let tr = tokens.map(|t| get_num(t, "reasoning")).unwrap_or(0.0);
    let total = tokens.map(|t| get_num(t, "total")).unwrap_or(0.0);
    let cache = tokens
        .and_then(|t| t.get("cache"))
        .and_then(Value::as_object);
    let (cr, cw) = match cache {
        Some(c) if c.contains_key("read") || c.contains_key("write") => {
            (get_num(c, "read"), get_num(c, "write"))
        }
        _ => ((total - ti - to - tr).max(0.0), 0.0),
    };
    let cost = obj.map(|o| get_num(o, "cost")).unwrap_or(0.0);
    Tokens {
        ti,
        to,
        tr,
        cr,
        cw,
        cost,
    }
}

#[derive(Default)]
struct DayTok {
    ti: f64,
    to: f64,
    tr: f64,
    cr: f64,
    cw: f64,
    cost: f64,
}

fn add_day_tokens(map: &mut HashMap<String, DayTok>, day: &str, e: &Entry) {
    let b = map.entry(day.to_string()).or_default();
    b.ti += e.ti;
    b.to += e.to;
    b.tr += e.tr;
    b.cr += e.cr;
    b.cw += e.cw;
    b.cost += e.cost;
}

fn round4(x: f64) -> f64 {
    py_round(x, 4)
}

pub fn query_stats(con: &Connection) -> Result<Value, String> {
    let st = session_table(con);
    let mt = message_table(con);
    let pt = part_table(con);

    let messages_count: i64 = con
        .query_row(&format!("SELECT COUNT(*) FROM {mt}"), [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    let mut sessions_count = 0i64;
    let mut ti_total = 0.0f64;
    let mut to_total = 0.0f64;
    let mut tr_total = 0.0f64;
    let mut cr_total = 0.0f64;
    let mut cw_total = 0.0f64;
    let mut cost_total = 0.0f64;
    let mut duration_total = 0.0f64;
    let mut duration_count = 0i64;

    let mut session_roll: HashMap<String, Roll> = HashMap::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT id, time_created, time_updated,
                        COALESCE(tokens_input,0) AS ti,
                        COALESCE(tokens_output,0) AS to_,
                        COALESCE(tokens_reasoning,0) AS tr,
                        COALESCE(tokens_cache_read,0) AS cr,
                        COALESCE(tokens_cache_write,0) AS cw,
                        COALESCE(cost,0) AS cost
                 FROM {st}"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    r.get::<_, f64>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, f64>(5)?,
                    r.get::<_, f64>(6)?,
                    r.get::<_, f64>(7)?,
                    r.get::<_, f64>(8)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            let (id, start, updated, ti, to, tr, cr, cw, cost) = row;
            sessions_count += 1;
            ti_total += ti;
            to_total += to;
            tr_total += tr;
            cr_total += cr;
            cw_total += cw;
            cost_total += cost;
            if start > 0 && updated > start {
                duration_total += (updated - start) as f64 / 60000.0;
                duration_count += 1;
            }
            let total = ti + to + tr + cr + cw;
            session_roll.insert(
                id,
                Roll {
                    start_day: day_from_ms(start),
                    ti,
                    to,
                    tr,
                    cr,
                    cw,
                    cost,
                    total,
                },
            );
        }
    }
    let avg_dur = if duration_count > 0 {
        duration_total / duration_count as f64
    } else {
        0.0
    };

    let mut session_parts: HashMap<String, Vec<Entry>> = HashMap::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT session_id, time_created, data FROM {pt}
                 WHERE json_extract(data,'$.type')='step-finish'
                   AND session_id IN (SELECT id FROM {st})"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            let (sid, created, raw) = row;
            let data: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
            let t = parse_tokens(&data);
            let start_day = session_roll.get(&sid).and_then(|r| r.start_day.clone());
            let day = day_from_ms(created).or(start_day);
            session_parts.entry(sid).or_default().push(Entry {
                day,
                ti: t.ti,
                to: t.to,
                tr: t.tr,
                cr: t.cr,
                cw: t.cw,
                cost: t.cost,
            });
        }
    }

    let incomplete: Vec<String> = session_roll
        .iter()
        .filter(|(sid, roll)| {
            let covered: f64 = session_parts
                .get(*sid)
                .map(|v| v.iter().map(Entry::token_total).sum())
                .unwrap_or(0.0);
            covered < roll.total - 0.5
        })
        .map(|(sid, _)| sid.clone())
        .collect();

    let mut session_messages: HashMap<String, Vec<Entry>> = HashMap::new();
    if !incomplete.is_empty() && mt == "session_message" {
        for chunk in incomplete.chunks(400) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT session_id, time_created, data
                 FROM session_message
                 WHERE session_id IN ({placeholders}) AND type='assistant'"
            );
            let mut stmt = con.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(params_from_iter(chunk.iter()), |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                        r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    ))
                })
                .map_err(|e| e.to_string())?;
            for row in rows.flatten() {
                let (sid, created, raw) = row;
                let Ok(data) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let t = parse_tokens(&data);
                if t.ti == 0.0 && t.to == 0.0 && t.tr == 0.0 && t.cr == 0.0 && t.cw == 0.0 {
                    continue;
                }
                let start_day = session_roll.get(&sid).and_then(|r| r.start_day.clone());
                let day = day_from_ms(created).or(start_day);
                session_messages.entry(sid).or_default().push(Entry {
                    day,
                    ti: t.ti,
                    to: t.to,
                    tr: t.tr,
                    cr: t.cr,
                    cw: t.cw,
                    cost: 0.0,
                });
            }
        }
    }

    let mut tokens_by_day: HashMap<String, DayTok> = HashMap::new();
    let mut unattributed = 0.0f64;

    for (sid, roll) in &session_roll {
        let mut entries: Vec<Entry> = session_parts.get(sid).cloned().unwrap_or_default();
        let target = roll.total;
        let part_covered: f64 = entries.iter().map(Entry::token_total).sum();

        if part_covered < target - 0.5 {
            if let Some(msgs) = session_messages.get(sid) {
                let room = target - part_covered;
                let msg_total: f64 = msgs.iter().map(Entry::token_total).sum();
                let factor = if msg_total > 0.0 {
                    (room / msg_total).min(1.0)
                } else {
                    0.0
                };
                for e in msgs {
                    entries.push(Entry {
                        day: e.day.clone(),
                        ti: e.ti * factor,
                        to: e.to * factor,
                        tr: e.tr * factor,
                        cr: e.cr * factor,
                        cw: e.cw * factor,
                        cost: e.cost * factor,
                    });
                }
            }
        }

        let mut attributed: f64 = entries.iter().map(Entry::token_total).sum();
        if attributed > target && attributed > 0.0 {
            let factor = target / attributed;
            for e in entries.iter_mut() {
                e.ti *= factor;
                e.to *= factor;
                e.tr *= factor;
                e.cr *= factor;
                e.cw *= factor;
                e.cost *= factor;
            }
            attributed = entries.iter().map(Entry::token_total).sum();
        }

        let missing = target - attributed;
        if missing > 0.5 || (entries.is_empty() && target > 0.0) {
            let mut used = [0.0f64; 5];
            for e in &entries {
                used[0] += e.ti;
                used[1] += e.to;
                used[2] += e.tr;
                used[3] += e.cr;
                used[4] += e.cw;
            }
            let roll_buckets = [roll.ti, roll.to, roll.tr, roll.cr, roll.cw];
            let mut residual = [0.0f64; 5];
            for i in 0..5 {
                residual[i] = (roll_buckets[i] - used[i]).max(0.0);
            }
            let residual_sum: f64 = residual.iter().sum();
            if missing > 0.5 {
                if residual_sum > 0.0 {
                    let scale = missing / residual_sum;
                    for r in residual.iter_mut() {
                        *r *= scale;
                    }
                } else {
                    residual[0] = missing;
                }
            } else {
                residual = [0.0; 5];
            }
            let dated: Vec<&str> = entries.iter().filter_map(|e| e.day.as_deref()).collect();
            let day = dated
                .iter()
                .max()
                .map(|s| s.to_string())
                .or_else(|| roll.start_day.clone());
            let cost_missing = roll.cost - entries.iter().map(|e| e.cost).sum::<f64>();
            entries.push(Entry {
                day,
                ti: residual[0],
                to: residual[1],
                tr: residual[2],
                cr: residual[3],
                cw: residual[4],
                cost: cost_missing,
            });
        }

        for entry in &entries {
            if entry.token_total() == 0.0 && entry.cost == 0.0 {
                continue;
            }
            match entry.day.as_deref() {
                Some(day) => add_day_tokens(&mut tokens_by_day, day, entry),
                None => unattributed += entry.token_total(),
            }
        }
    }

    let mut day_msgs: HashMap<String, i64> = HashMap::new();
    let mut hours: HashMap<i64, i64> = HashMap::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT date(time_created/1000,'unixepoch','localtime') AS d,
                        CAST(strftime('%H',time_created/1000,'unixepoch','localtime') AS INTEGER) AS h,
                        COUNT(*) AS c
                 FROM {mt} WHERE time_created > 0 GROUP BY d,h"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for (d, h, c) in rows.flatten() {
            *day_msgs.entry(d).or_insert(0) += c;
            *hours.entry(h).or_insert(0) += c;
        }
    }
    let mut day_sessions: HashMap<String, i64> = HashMap::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT date(time_created/1000,'unixepoch','localtime') AS d, COUNT(*) AS c
                 FROM {st} WHERE time_created > 0 GROUP BY d"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, i64>(1)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for (d, c) in rows.flatten() {
            day_sessions.insert(d, c);
        }
    }

    #[derive(Default)]
    struct AgentAgg {
        n: i64,
        toks: f64,
    }
    let mut agents: HashMap<String, AgentAgg> = HashMap::new();
    let mut agent_order: Vec<String> = Vec::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT agent, COUNT(*) AS n,
                        COALESCE(SUM(tokens_input)+SUM(tokens_output)+SUM(tokens_reasoning)
                                 +SUM(tokens_cache_read)+SUM(tokens_cache_write),0) AS t
                 FROM {st} GROUP BY agent"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for (agent, n, toks) in rows.flatten() {
            let key = if agent.is_empty() {
                "default".to_string()
            } else {
                agent
            };
            if !agents.contains_key(&key) {
                agent_order.push(key.clone());
                agents.insert(key.clone(), AgentAgg::default());
            }
            let a = agents.get_mut(&key).unwrap();
            a.n += n;
            a.toks += toks;
        }
    }

    #[derive(Default)]
    struct ModelAgg {
        n: i64,
        ti: f64,
        to: f64,
        tr: f64,
        cache: f64,
        cr: f64,
        cost: f64,
    }
    let mut models: HashMap<String, ModelAgg> = HashMap::new();
    let mut model_order: Vec<String> = Vec::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT model, COUNT(*) AS n,
                        COALESCE(SUM(tokens_input),0) AS ti,
                        COALESCE(SUM(tokens_output),0) AS to_,
                        COALESCE(SUM(tokens_reasoning),0) AS tr,
                        COALESCE(SUM(tokens_cache_read),0) AS cr,
                        COALESCE(SUM(tokens_cache_write),0) AS cw,
                        COALESCE(SUM(cost),0) AS cost
                 FROM {st} GROUP BY model"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, f64>(5)?,
                    r.get::<_, f64>(6)?,
                    r.get::<_, f64>(7)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for (model, n, ti, to, tr, cr, cw, cost) in rows.flatten() {
            let key = parse_model(&model);
            if !models.contains_key(&key) {
                model_order.push(key.clone());
                models.insert(key.clone(), ModelAgg::default());
            }
            let m = models.get_mut(&key).unwrap();
            m.n += n;
            m.ti += ti;
            m.to += to;
            m.tr += tr;
            m.cache += cr + cw;
            m.cr += cr;
            m.cost += cost;
        }
    }

    let mut sessions: Vec<Value> = Vec::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT s.id, s.title, s.agent, s.model, s.time_created, s.time_updated,
                        s.tokens_input, s.tokens_output, s.tokens_reasoning,
                        COALESCE(s.tokens_cache_read,0)+COALESCE(s.tokens_cache_write,0) AS cache_read,
                        s.cost, p.worktree,
                        (SELECT COUNT(*) FROM {mt} m WHERE m.session_id = s.id) AS msgs
                 FROM {st} s LEFT JOIN project p ON p.id = s.project_id
                 ORDER BY s.time_created DESC LIMIT ?"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([MAX_SESSION_ROWS], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    r.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
                    r.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
                    r.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
                    r.get::<_, Option<f64>>(9)?.unwrap_or(0.0),
                    r.get::<_, Option<f64>>(10)?.unwrap_or(0.0),
                    r.get::<_, Option<String>>(11)?.unwrap_or_default(),
                    r.get::<_, i64>(12)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows.flatten() {
            let (id, title, agent, model, created, updated, ti, to, tr, cache, cost, wt, msgs) =
                row;
            let dur = ((updated - created) as f64 / 60000.0).max(0.0);
            let total = ti + to + tr + cache;
            let burn = if dur >= 0.5 {
                py_round(total / dur, 0)
            } else {
                total
            };
            sessions.push(json!({
                "id": id,
                "title": title,
                "agent": if agent.is_empty() { "default".to_string() } else { agent },
                "model": parse_model(&model),
                "time_created": created,
                "time_updated": updated,
                "duration_min": py_round(dur, 1),
                "tokens_input": ti,
                "tokens_output": to,
                "tokens_reasoning": tr,
                "tokens_cache": cache,
                "tokens_total": total,
                "burn": burn,
                "cost": cost,
                "worktree": short_dir(&wt),
                "msgs": msgs,
            }));
        }
    }

    #[derive(Default)]
    struct ProjAgg {
        n: i64,
        toks: f64,
    }
    let mut projects: HashMap<String, ProjAgg> = HashMap::new();
    let mut project_order: Vec<String> = Vec::new();
    let mut pid_info: HashMap<String, (String, String)> = HashMap::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT p.id, p.name, p.worktree, COUNT(s.id) AS n,
                        COALESCE(SUM(s.tokens_input)+SUM(s.tokens_output)+SUM(s.tokens_reasoning)
                                 +SUM(s.tokens_cache_read)+SUM(s.tokens_cache_write),0) AS t
                 FROM project p LEFT JOIN {st} s ON s.project_id=p.id GROUP BY p.id"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    r.get::<_, i64>(3)?,
                    r.get::<_, f64>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for (id, name, worktree, n, toks) in rows.flatten() {
            let key = if name.is_empty() {
                short_dir(&worktree)
            } else {
                name
            };
            pid_info.insert(id, (key.clone(), worktree));
            if n > 0 {
                if !projects.contains_key(&key) {
                    project_order.push(key.clone());
                    projects.insert(key.clone(), ProjAgg::default());
                }
                let p = projects.get_mut(&key).unwrap();
                p.n += n;
                p.toks += toks;
            }
        }
    }
    let mut worktree_paths: Vec<String> = pid_info
        .values()
        .filter(|(_, wt)| !wt.is_empty())
        .map(|(_, wt)| wt.clone())
        .collect();
    worktree_paths.sort();

    let mut sess_all: HashMap<String, (f64, i64, String, String)> = HashMap::new();
    {
        let mut stmt = con
            .prepare(&format!(
                "SELECT id, project_id, time_updated,
                        COALESCE(tokens_input,0)+COALESCE(tokens_output,0)
                         +COALESCE(tokens_reasoning,0)+COALESCE(tokens_cache_read,0)
                         +COALESCE(tokens_cache_write,0) AS tot
                 FROM {st}"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    r.get::<_, f64>(3)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for (id, pid, updated, tot) in rows.flatten() {
            let (nm, wt) = pid_info
                .get(&pid)
                .cloned()
                .unwrap_or_else(|| ("—".to_string(), String::new()));
            sess_all.insert(id, (tot, updated, nm, wt));
        }
    }

    let mut sess_files: HashMap<String, BTreeSet<String>> = HashMap::new();
    {
        let sql = format!(
            "SELECT session_id,
                    COALESCE(json_extract(data,'$.state.input.filePath'),
                             json_extract(data,'$.state.input.path')) AS fp
             FROM {pt}
             WHERE json_extract(data,'$.type')='tool'
               AND COALESCE(json_extract(data,'$.tool'), json_extract(data,'$.name'))
                   IN ('edit','write')
               AND session_id IN (SELECT id FROM {st})"
        );
        if let Ok(mut stmt) = con.prepare(&sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            }) {
                for (sid, fp) in rows.flatten() {
                    if !fp.is_empty() && !sid.is_empty() {
                        sess_files.entry(sid).or_default().insert(fp);
                    }
                }
            }
        }
    }

    #[derive(Default)]
    struct FileAgg {
        toks: f64,
        sess: HashSet<String>,
    }
    #[derive(Default)]
    struct SubAgg {
        toks: f64,
        sess: HashSet<String>,
        files: BTreeSet<String>,
    }
    let mut file_agg: HashMap<String, FileAgg> = HashMap::new();
    let mut subsys_agg: HashMap<String, SubAgg> = HashMap::new();
    let mut file_subsys: BTreeMap<String, String> = BTreeMap::new();
    let mut sess_file_ids: Vec<&String> = sess_files.keys().collect();
    sess_file_ids.sort();
    for sid in sess_file_ids {
        let files = &sess_files[sid];
        let Some(info) = sess_all.get(sid) else {
            continue;
        };
        if files.is_empty() {
            continue;
        }
        let share = info.0 / files.len() as f64;
        for fp in files {
            let fa = file_agg.entry(fp.clone()).or_default();
            fa.toks += share;
            fa.sess.insert(sid.clone());
            let sub = subsystem_for_file(fp, &worktree_paths);
            file_subsys.insert(fp.clone(), sub.clone());
            let sa = subsys_agg.entry(sub).or_default();
            sa.toks += share;
            sa.sess.insert(sid.clone());
            sa.files.insert(fp.clone());
        }
    }
    let mut file_rows: Vec<Value> = file_agg
        .iter()
        .map(|(fp, v)| {
            let avg = if v.sess.is_empty() {
                0.0
            } else {
                py_round(v.toks / v.sess.len() as f64, 0)
            };
            json!([fp, round4(v.toks), v.sess.len(), avg])
        })
        .collect();
    file_rows.sort_by(|a, b| {
        num(&b[1])
            .partial_cmp(&num(&a[1]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    file_rows.truncate(MAX_FILE_ROWS);

    let mut subsys_rows: Vec<Value> = subsys_agg
        .iter()
        .map(|(k, v)| json!([k, round4(v.toks), v.sess.len(), v.files.len()]))
        .collect();
    subsys_rows.sort_by(|a, b| {
        num(&b[1])
            .partial_cmp(&num(&a[1]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    subsys_rows.truncate(MAX_FILE_ROWS);

    let window_ms = COMMIT_WINDOW_HOURS * 3600 * 1000;
    let mut sess_by_proj: HashMap<String, Vec<(i64, f64, String)>> = HashMap::new();
    for (sid, (tot, t_upd, nm, _)) in &sess_all {
        sess_by_proj
            .entry(nm.clone())
            .or_default()
            .push((*t_upd, *tot, sid.clone()));
    }
    let mut commit_worktrees: Vec<(String, String)> = pid_info
        .values()
        .filter(|(_, wt)| !wt.is_empty())
        .cloned()
        .collect();
    commit_worktrees.sort();
    let mut commit_rows: Vec<Value> = Vec::new();
    let mut commit_sessions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for c in collect_repo_commits(&commit_worktrees, MAX_COMMITS_PER_REPO) {
        let lo = c.time - window_ms;
        let mut matched: Vec<(i64, f64, String)> = sess_by_proj
            .get(&c.project)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|(t, _, _)| *t >= lo && *t <= c.time)
            .collect();
        matched.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
                .then_with(|| b.2.cmp(&a.2))
        });
        let toks: f64 = matched.iter().map(|(_, tot, _)| tot).sum();
        let sids: Vec<String> = matched
            .iter()
            .take(25)
            .map(|(_, _, sid)| sid.clone())
            .collect();
        commit_rows.push(json!([
            c.sha,
            c.subject.chars().take(72).collect::<String>(),
            c.date,
            c.project,
            c.files,
            c.add,
            c.del,
            round4(toks),
            matched.len()
        ]));
        if !sids.is_empty() {
            commit_sessions.insert(c.sha.clone(), sids);
        }
    }
    commit_rows.sort_by(|a, b| {
        num(&b[7])
            .partial_cmp(&num(&a[7]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    commit_rows.truncate(MAX_COMMIT_ROWS);
    let keep: HashSet<String> = commit_rows
        .iter()
        .filter_map(|r| r[0].as_str().map(str::to_string))
        .collect();
    commit_sessions.retain(|k, _| keep.contains(k));

    let mut day_keys: BTreeSet<String> = BTreeSet::new();
    day_keys.extend(day_msgs.keys().cloned());
    day_keys.extend(day_sessions.keys().cloned());
    day_keys.extend(tokens_by_day.keys().cloned());
    let mut day_entries: Vec<Value> = Vec::new();
    for d in &day_keys {
        let tok = tokens_by_day.get(d);
        let (ti, to, tr, cr, cw, cost) = tok
            .map(|t| (t.ti, t.to, t.tr, t.cr, t.cw, t.cost))
            .unwrap_or((0.0, 0.0, 0.0, 0.0, 0.0, 0.0));
        let cache = cr + cw;
        day_entries.push(json!({
            "date": d,
            "msgs": day_msgs.get(d).copied().unwrap_or(0),
            "sessions": day_sessions.get(d).copied().unwrap_or(0),
            "ti": round4(ti),
            "to": round4(to),
            "tr": round4(tr),
            "cache": round4(cache),
            "cache_read": round4(cr),
            "cache_write": round4(cw),
            "cost": round4(cost),
        }));
    }
    for e in day_entries.iter_mut() {
        let total = py_round(
            num(&e["ti"]) + num(&e["to"]) + num(&e["tr"]) + num(&e["cache"]),
            1,
        );
        e.as_object_mut()
            .unwrap()
            .insert("total".to_string(), jnum(total));
    }
    let mut activity = pad_activity(&day_entries);
    for slot in activity.iter_mut() {
        let total = py_round(
            num(&slot["ti"]) + num(&slot["to"]) + num(&slot["tr"]) + num(&slot["cache"]),
            1,
        );
        slot.as_object_mut()
            .unwrap()
            .insert("total".to_string(), jnum(total));
    }

    let total_tokens = ti_total + to_total + tr_total + cr_total + cw_total;
    let cache_total = cr_total + cw_total;
    let cache_rate_v = cache_rate(ti_total, cr_total);
    let avg_per_session = if sessions_count > 0 {
        py_round(total_tokens / sessions_count as f64, 0)
    } else {
        0.0
    };

    // Records.
    let mut biggest_day: Option<&Value> = None;
    for e in &day_entries {
        if biggest_day
            .map(|b| num(&e["total"]) > num(&b["total"]))
            .unwrap_or(true)
        {
            biggest_day = Some(e);
        }
    }
    let biggest_row = con
        .query_row(
            &format!(
                "SELECT title, model,
                        COALESCE(tokens_input,0)+COALESCE(tokens_output,0)
                         +COALESCE(tokens_reasoning,0)+COALESCE(tokens_cache_read,0)
                         +COALESCE(tokens_cache_write,0) AS tot
                 FROM {st} ORDER BY tot DESC LIMIT 1"
            ),
            [],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    r.get::<_, f64>(2)?,
                ))
            },
        )
        .ok();
    let biggest_session = biggest_row.map(|(title, model, tot)| {
        json!({"title": title, "tokens_total": tot, "model": parse_model(&model)})
    });
    let fastest_row = con
        .query_row(
            &format!(
                "SELECT title,
                        (COALESCE(tokens_input,0)+COALESCE(tokens_output,0)
                         +COALESCE(tokens_reasoning,0)+COALESCE(tokens_cache_read,0)
                         +COALESCE(tokens_cache_write,0)) AS tot,
                        (time_updated-time_created)/60000.0 AS mins
                 FROM {st}
                 WHERE time_created>0 AND time_updated>time_created
                   AND (time_updated-time_created)/60000.0 >= 0.5
                 ORDER BY tot/((time_updated-time_created)/60000.0) DESC LIMIT 1"
            ),
            [],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, f64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            },
        )
        .ok();
    let fastest = fastest_row
        .map(|(title, tot, mins)| json!({"title": title, "burn": py_round(tot / mins, 0)}));
    let streaks = compute_streaks(&activity, false);
    let busiest = biggest_day.and_then(|b| b["date"].as_str().map(str::to_string));
    let top_model = models
        .iter()
        .max_by(|a, b| {
            let ta = a.1.ti + a.1.to + a.1.tr + a.1.cache;
            let tb = b.1.ti + b.1.to + b.1.tr + b.1.cache;
            ta.partial_cmp(&tb).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(k, v)| (k.clone(), v.n, v.ti + v.to + v.tr + v.cache));
    let top_agent = agents
        .iter()
        .max_by_key(|(_, v)| v.n)
        .map(|(k, v)| (k.clone(), v.n, v.toks));
    let longest_row = con
        .query_row(
            &format!(
                "SELECT title, (time_updated-time_created)/60000.0 AS mins FROM {st}
                 WHERE time_created>0 AND time_updated>time_created
                 ORDER BY (time_updated-time_created) DESC LIMIT 1"
            ),
            [],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, f64>(1)?,
                ))
            },
        )
        .ok();

    let mut insights: Vec<String> = Vec::new();
    insights.push(format!(
        "Across {} sessions you used {} tokens in {} messages.",
        format_int_comma(sessions_count as f64),
        format_int_comma(total_tokens),
        format_int_comma(messages_count as f64)
    ));
    if let Some(b) = biggest_day {
        insights.push(format!(
            "Your biggest token day was {} — {} tokens across {} sessions.",
            busiest.clone().unwrap_or_default(),
            format_int_comma(num(&b["total"])),
            b["sessions"]
        ));
    } else {
        insights.push("No activity recorded yet.".to_string());
    }
    if let Some((name, n, tot)) = &top_model {
        insights.push(format!(
            "Most-used model: {} — {} sessions, {} tokens.",
            name,
            format_int_comma(*n as f64),
            format_int_comma(*tot)
        ));
    }
    if let Some((name, n, toks)) = &top_agent {
        insights.push(format!(
            "The {} agent did the heavy lifting with {} sessions and {} tokens.",
            name,
            n,
            format_int_comma(*toks)
        ));
    }
    if let Some(first) = subsys_rows.first() {
        insights.push(format!(
            "Top subsystem: {} — {} tokens across {} sessions.",
            first[0].as_str().unwrap_or(""),
            format_int_comma(num(&first[1])),
            first[2]
        ));
    }
    if let Some(first) = commit_rows.first() {
        if num(&first[7]) != 0.0 {
            let subject = first[1].as_str().unwrap_or("");
            insights.push(format!(
                "Priciest commit: “{}” — {} tokens in the prior 24h.",
                subject.chars().take(60).collect::<String>(),
                format_int_comma(num(&first[7]))
            ));
        }
    }
    if let Some((title, mins)) = &longest_row {
        insights.push(format!(
            "Longest session: “{}” — {}.",
            title,
            fmt_dur_min(*mins)
        ));
    }
    if cr_total != 0.0 {
        insights.push(format!(
            "Cache hit rate is {}% — {} cache tokens reused.",
            cache_rate_v,
            format_int_comma(cache_total)
        ));
    }

    let mut model_rows: Vec<Value> = model_order
        .iter()
        .filter_map(|k| models.get(k).map(|v| (k, v)))
        .map(|(k, v)| {
            let tot = v.ti + v.to + v.tr + v.cache;
            json!([
                k,
                v.n,
                tot,
                v.ti,
                v.to,
                v.tr,
                v.cache,
                v.cost,
                if v.n != 0 {
                    py_round(tot / v.n as f64, 0)
                } else {
                    0.0
                },
                cache_rate(v.ti, v.cr)
            ])
        })
        .collect();
    model_rows.sort_by(|a, b| {
        num(&b[2])
            .partial_cmp(&num(&a[2]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let recent_ids: HashSet<String> = sessions
        .iter()
        .filter_map(|s| s["id"].as_str().map(str::to_string))
        .collect();
    let mut session_files: BTreeMap<String, Value> = BTreeMap::new();
    for (sid, files) in &sess_files {
        if recent_ids.contains(sid) {
            let arr: Vec<Value> = files.iter().take(20).cloned().map(Value::String).collect();
            session_files.insert(sid.clone(), Value::Array(arr));
        }
    }

    let mut agent_rows: Vec<Value> = agent_order
        .iter()
        .filter_map(|k| agents.get(k).map(|v| (k, v)))
        .map(|(k, v)| json!([k, v.n, v.toks]))
        .collect();
    agent_rows.sort_by(|a, b| {
        num(&b[1])
            .partial_cmp(&num(&a[1]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut project_rows: Vec<Value> = project_order
        .iter()
        .filter_map(|k| projects.get(k).map(|v| (k, v)))
        .map(|(k, v)| json!([k, v.n, v.toks]))
        .collect();
    project_rows.sort_by(|a, b| {
        num(&b[2])
            .partial_cmp(&num(&a[2]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let hours_arr: Vec<Value> = (0..24)
        .map(|h| jnum(hours.get(&h).copied().unwrap_or(0) as f64))
        .collect();
    let range = if day_keys.is_empty() {
        "no activity".to_string()
    } else {
        format!(
            "{} → {}",
            day_keys.iter().next().unwrap(),
            day_keys.iter().next_back().unwrap()
        )
    };

    let records = json!({
        "biggest_day": biggest_day.map(|b| json!({
            "date": b["date"], "total": b["total"], "sessions": b["sessions"]
        })),
        "biggest_session": biggest_session,
        "fastest_burn": fastest,
        "streaks": streaks,
    });

    let stats = json!({
        "source": "local",
        "source_label": "Local OpenCode data",
        "totals": {
            "sessions": sessions_count,
            "messages": messages_count,
            "tokens_input": ti_total,
            "tokens_output": to_total,
            "tokens_reasoning": tr_total,
            "tokens_cache_read": cr_total,
            "tokens_cache_write": cw_total,
            "tokens_cache_total": cache_total,
            "tokens_total": total_tokens,
            "unattributed": py_round(unattributed, 1),
            "cache_rate": cache_rate_v,
            "avg_tokens_per_session": avg_per_session,
            "cost": cost_total,
            "avg_duration_min": avg_dur,
        },
        "sessions": sessions,
        "tools": [],
        "agents": agent_rows,
        "models": model_rows,
        "projects": project_rows,
        "files": file_rows,
        "subsystems": subsys_rows,
        "file_subsys": file_subsys,
        "commits": commit_rows,
        "session_files": session_files,
        "commit_sessions": commit_sessions,
        "days": day_entries,
        "hours": hours_arr,
        "activity": activity,
        "insights": insights,
        "records": records,
        "range": range,
        "generated_at": iso_now(),
    });
    Ok(stats)
}

pub fn session_prompts(con: &Connection, session_id: &str) -> Vec<Value> {
    // Legacy OpenCode 1.0 prompt table.
    if has_table(con, "session_input") {
        if let Ok(mut stmt) =
            con.prepare("SELECT time_created, prompt FROM session_input WHERE session_id=? ORDER BY time_created")
        {
            if let Ok(rows) = stmt.query_map([session_id], |r| {
                Ok(json!({
                    "t": r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    "p": r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                }))
            }) {
                let rows: Vec<Value> = rows.flatten().collect();
                if !rows.is_empty() {
                    return rows.into_iter().rev().take(50).collect::<Vec<_>>().into_iter().rev().collect();
                }
            }
        }
    }
    // OpenCode 2.0 user messages.
    if has_table(con, "session_message") {
        if let Ok(mut stmt) = con.prepare(
            "SELECT time_created, json_extract(data,'$.text') AS txt
             FROM session_message WHERE session_id=? AND type='user' ORDER BY time_created",
        ) {
            if let Ok(rows) = stmt.query_map([session_id], |r| {
                Ok((
                    r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            }) {
                let rows: Vec<Value> = rows
                    .flatten()
                    .filter(|(_, txt)| !txt.trim().is_empty())
                    .map(|(t, p)| json!({"t": t, "p": p.trim()}))
                    .collect();
                if !rows.is_empty() {
                    return rows
                        .into_iter()
                        .rev()
                        .take(50)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                }
            }
        }
    }
    // Fallback: user text parts.
    let mt = message_table(con);
    let pt = part_table(con);
    let user_check = if mt == "session_message" {
        "m.type='user'"
    } else {
        "json_extract(m.data,'$.role')='user'"
    };
    let sql = format!(
        "SELECT p.time_created, json_extract(p.data,'$.text') AS txt
         FROM {pt} p LEFT JOIN {mt} m ON m.id = p.message_id
         WHERE p.session_id = ?
           AND json_extract(p.data,'$.type')='text'
           AND (m.id IS NULL OR {user_check})
         ORDER BY p.time_created"
    );
    let mut rows: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = con.prepare(&sql) {
        if let Ok(iter) = stmt.query_map([session_id], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        }) {
            for (t, txt) in iter.flatten() {
                let txt = txt.trim();
                if !txt.is_empty() {
                    rows.push(json!({"t": t, "p": txt}));
                }
            }
        }
    }
    rows.into_iter()
        .rev()
        .take(50)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

// ---------------------------------------------------------------------------
// Git helpers
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct RepoCommit {
    pub sha: String,
    pub subject: String,
    pub time: i64,
    pub date: String,
    pub project: String,
    pub files: i64,
    pub add: i64,
    pub del: i64,
}

type RepoCommitCache = Mutex<HashMap<(String, usize, String), Vec<RepoCommit>>>;

static REPO_COMMIT_CACHE: OnceLock<RepoCommitCache> = OnceLock::new();

fn git_dir(worktree: &Path) -> Option<PathBuf> {
    let dotgit = worktree.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    let text = std::fs::read_to_string(dotgit).ok()?;
    let target = text.trim().strip_prefix("gitdir:")?.trim();
    let path = PathBuf::from(target);
    Some(if path.is_absolute() {
        path
    } else {
        worktree.join(path)
    })
}

fn git_head_value(worktree: &Path) -> String {
    let Some(git_dir) = git_dir(worktree) else {
        return "None".to_string();
    };
    let Ok(head) = std::fs::read_to_string(git_dir.join("HEAD")) else {
        return "None".to_string();
    };
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref:") else {
        return head.to_string();
    };
    let reference = reference.trim();

    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|path| {
            let path = PathBuf::from(path.trim());
            if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            }
        })
        .unwrap_or_else(|| git_dir.clone());
    for candidate in [git_dir.join(reference), common_dir.join(reference)] {
        if let Ok(value) = std::fs::read_to_string(candidate) {
            return value.trim().to_string();
        }
    }
    if let Ok(packed) = std::fs::read_to_string(common_dir.join("packed-refs")) {
        if let Some(value) = packed
            .lines()
            .find_map(|line| line.strip_suffix(reference))
            .and_then(|line| line.split_whitespace().next())
        {
            return value.to_string();
        }
    }
    head.to_string()
}

#[cfg(test)]
mod git_head_tests {
    use super::*;

    #[test]
    fn reads_head_without_spawning_git() {
        let root = std::env::temp_dir().join(format!(
            "ocd-git-head-{}-{}",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("refs/heads")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(git.join("refs/heads/main"), "abc123\n").unwrap();
        assert_eq!(git_head_value(&root), "abc123");
        let _ = std::fs::remove_dir_all(root);
    }
}

pub fn collect_repo_commits(worktrees: &[(String, String)], per_repo: usize) -> Vec<RepoCommit> {
    let mut commits = Vec::new();
    let mut seen = HashSet::new();
    let cache = REPO_COMMIT_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    for (name, wt) in worktrees {
        if wt.is_empty() || !seen.insert(wt.clone()) {
            continue;
        }
        if !Path::new(wt).is_dir() {
            continue;
        }
        let head = git_head_value(Path::new(wt));
        let key = (wt.clone(), per_repo, head);
        if let Some(cached) = cache.lock().unwrap().get(&key).cloned() {
            commits.extend(cached);
            continue;
        }
        let out = Command::new("git")
            .arg("-C")
            .arg(wt)
            .arg("log")
            .arg(format!("-n{per_repo}"))
            .arg("--format=%H\u{1f}%s\u{1f}%ct")
            .arg("--numstat")
            .output();
        let Ok(out) = out else { continue };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut repo_commits = Vec::new();
        let mut cur: Option<RepoCommit> = None;
        for line in text.lines() {
            if line.contains('\u{1f}') {
                if let Some(c) = cur.take() {
                    repo_commits.push(c);
                }
                let parts: Vec<&str> = line.split('\u{1f}').collect();
                let ts = parts.get(2).and_then(|s| s.parse::<i64>().ok());
                let Some(ts) = ts else { continue };
                cur = Some(RepoCommit {
                    sha: parts.first().map(|s| s.to_string()).unwrap_or_default(),
                    subject: parts.get(1).map(|s| s.to_string()).unwrap_or_default(),
                    time: ts * 1000,
                    date: day_from_ms(ts * 1000).unwrap_or_default(),
                    project: name.clone(),
                    files: 0,
                    add: 0,
                    del: 0,
                });
            } else if let Some(c) = cur.as_mut() {
                if line.trim().is_empty() {
                    continue;
                }
                let bits: Vec<&str> = line.split_whitespace().collect();
                if bits.len() >= 3 {
                    c.files += 1;
                    if let Ok(v) = bits[0].parse::<i64>() {
                        c.add += v;
                    }
                    if let Ok(v) = bits[1].parse::<i64>() {
                        c.del += v;
                    }
                }
            }
        }
        if let Some(c) = cur {
            repo_commits.push(c);
        }
        cache.lock().unwrap().insert(key, repo_commits.clone());
        commits.extend(repo_commits);
    }
    commits
}

pub fn repo_heads(worktrees: &[(String, String)]) -> String {
    let mut out = String::new();
    let mut seen = HashSet::new();
    for (_, wt) in worktrees {
        if wt.is_empty() || !seen.insert(wt.clone()) {
            continue;
        }
        if !Path::new(wt).is_dir() {
            out.push_str(&format!("{wt}=None;"));
            continue;
        }
        out.push_str(&format!("{wt}={:?};", git_head_value(Path::new(wt))));
    }
    out
}

pub fn db_worktrees(db: &Path) -> Vec<(String, String)> {
    let Ok(con) = connect_ro(db) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Ok(mut stmt) = con.prepare("SELECT name, worktree FROM project") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        }) {
            for (name, worktree) in rows.flatten() {
                let display = if name.is_empty() {
                    short_dir(&worktree)
                } else {
                    name
                };
                out.push((display, worktree));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Ledger (separate file; the source DB stays read-only)
// ---------------------------------------------------------------------------

pub fn ledger_path_for(db_path: &Path) -> PathBuf {
    let name = db_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "opencode.db".to_string());
    db_path.with_file_name(format!("{name}.usage-ledger.sqlite"))
}

pub fn ledger_connect(db_path: &Path) -> Result<Connection, String> {
    let lp = ledger_path_for(db_path);
    let con = Connection::open(&lp).map_err(|e| e.to_string())?;
    con.execute_batch(
        "PRAGMA busy_timeout=5000;
         CREATE TABLE IF NOT EXISTS session_usage (
            session_id TEXT PRIMARY KEY,
            title TEXT, agent TEXT, model TEXT, project_id TEXT, project_name TEXT,
            worktree TEXT, time_created INTEGER, time_updated INTEGER,
            tokens_input INTEGER DEFAULT 0, tokens_output INTEGER DEFAULT 0,
            tokens_reasoning INTEGER DEFAULT 0, tokens_cache_read INTEGER DEFAULT 0,
            tokens_cache_write INTEGER DEFAULT 0, cost REAL DEFAULT 0, msgs INTEGER DEFAULT 0,
            deleted INTEGER DEFAULT 0, last_seen INTEGER
         );
         CREATE TABLE IF NOT EXISTS prefs (key TEXT PRIMARY KEY, value TEXT);",
    )
    .map_err(|e| e.to_string())?;
    Ok(con)
}

pub fn ledger_get_prefs(db_path: &Path) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let path = ledger_path_for(db_path);
    if !path.exists() {
        return out;
    }
    let Ok(con) = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return out;
    };
    let Ok(mut stmt) = con.prepare("SELECT key, value FROM prefs") else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
    else {
        return out;
    };
    for (key, raw) in rows.flatten() {
        if let Ok(value) = serde_json::from_str(&raw) {
            out.insert(key, value);
        }
    }
    out
}

pub fn ledger_set_prefs(db_path: &Path, prefs: &[(&str, &Value)]) -> bool {
    let Ok(mut con) = ledger_connect(db_path) else {
        return false;
    };
    let Ok(tx) = con.transaction() else {
        return false;
    };
    let Ok(mut stmt) = tx.prepare(
        "INSERT INTO prefs(key, value) VALUES(?, ?)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    ) else {
        return false;
    };
    for (key, value) in prefs {
        let Ok(text) = serde_json::to_string(value) else {
            return false;
        };
        if stmt.execute(rusqlite::params![key, text]).is_err() {
            return false;
        }
    }
    drop(stmt);
    tx.commit().is_ok()
}

pub fn ledger_set_pref(db_path: &Path, key: &str, value: &Value) -> bool {
    ledger_set_prefs(db_path, &[(key, value)])
}

pub fn sync_session_ledger(db_path: &Path, con: &Connection) -> bool {
    let Ok(mut lcon) = ledger_connect(db_path) else {
        return false;
    };
    let st = session_table(con);
    let mt = message_table(con);
    let mut pid_info: HashMap<String, (String, String)> = HashMap::new();
    if let Ok(mut stmt) = con.prepare("SELECT id, name, worktree FROM project") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            ))
        }) {
            for (id, name, wt) in rows.flatten() {
                let display = if name.is_empty() {
                    short_dir(&wt)
                } else {
                    name
                };
                pid_info.insert(id, (display, wt));
            }
        }
    }
    let mut msgs: HashMap<String, i64> = HashMap::new();
    if let Ok(mut stmt) = con.prepare(&format!(
        "SELECT session_id, COUNT(*) AS c FROM {mt} GROUP BY session_id"
    )) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        {
            for (sid, c) in rows.flatten() {
                msgs.insert(sid, c);
            }
        }
    }
    let rows_res = (|| -> Result<Vec<Value>, rusqlite::Error> {
        let mut stmt = con.prepare(&format!(
            "SELECT id, title, agent, model, project_id, time_created, time_updated,
                    tokens_input, tokens_output, tokens_reasoning, tokens_cache_read,
                    tokens_cache_write, cost FROM {st}"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?,
                "title": r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                "agent": r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                "model": r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                "project_id": r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                "time_created": r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                "time_updated": r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                "ti": r.get::<_, Option<i64>>(7)?.unwrap_or(0),
                "to": r.get::<_, Option<i64>>(8)?.unwrap_or(0),
                "tr": r.get::<_, Option<i64>>(9)?.unwrap_or(0),
                "cr": r.get::<_, Option<i64>>(10)?.unwrap_or(0),
                "cw": r.get::<_, Option<i64>>(11)?.unwrap_or(0),
                "cost": r.get::<_, Option<f64>>(12)?.unwrap_or(0.0),
            }))
        })?;
        Ok(rows.flatten().collect())
    })();
    let (rows, query_failed) = match rows_res {
        Ok(r) => (r, false),
        Err(_) => (Vec::new(), true),
    };
    let now = chrono::Local::now().timestamp_millis();
    let mut ok = !query_failed;
    let mut cur_ids: Vec<String> = Vec::new();
    let tx = lcon.transaction();
    let Ok(tx) = tx else { return false };
    {
        let Ok(mut stmt) = tx.prepare(
            "INSERT INTO session_usage (
                session_id, title, agent, model, project_id, project_name, worktree,
                time_created, time_updated, tokens_input, tokens_output, tokens_reasoning,
                tokens_cache_read, tokens_cache_write, cost, msgs, deleted, last_seen)
             VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,0,?)
             ON CONFLICT(session_id) DO UPDATE SET
                title=excluded.title, agent=excluded.agent, model=excluded.model,
                project_id=excluded.project_id, project_name=excluded.project_name,
                worktree=excluded.worktree, time_created=excluded.time_created,
                time_updated=excluded.time_updated, tokens_input=excluded.tokens_input,
                tokens_output=excluded.tokens_output, tokens_reasoning=excluded.tokens_reasoning,
                tokens_cache_read=excluded.tokens_cache_read,
                tokens_cache_write=excluded.tokens_cache_write, cost=excluded.cost,
                msgs=excluded.msgs, deleted=0, last_seen=excluded.last_seen",
        ) else {
            return false;
        };
        for r in &rows {
            let sid = r["id"].as_str().unwrap_or("").to_string();
            let pid = r["project_id"].as_str().unwrap_or("");
            let (nm, wt) = pid_info
                .get(pid)
                .cloned()
                .unwrap_or_else(|| ("—".to_string(), String::new()));
            cur_ids.push(sid.clone());
            let _ = stmt.execute(rusqlite::params![
                sid,
                r["title"].as_str(),
                r["agent"].as_str(),
                r["model"].as_str(),
                pid,
                nm,
                wt,
                r["time_created"].as_i64().unwrap_or(0),
                r["time_updated"].as_i64().unwrap_or(0),
                r["ti"].as_i64().unwrap_or(0),
                r["to"].as_i64().unwrap_or(0),
                r["tr"].as_i64().unwrap_or(0),
                r["cr"].as_i64().unwrap_or(0),
                r["cw"].as_i64().unwrap_or(0),
                r["cost"].as_f64().unwrap_or(0.0),
                msgs.get(&sid).copied().unwrap_or(0),
                now,
            ]);
        }
        if !query_failed {
            if cur_ids.is_empty() {
                let _ = tx.execute("UPDATE session_usage SET deleted=1", []);
            } else {
                let placeholders = std::iter::repeat_n("?", cur_ids.len())
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "UPDATE session_usage SET deleted=1 WHERE session_id NOT IN ({placeholders})"
                );
                let _ = tx.execute(&sql, params_from_iter(cur_ids.iter()));
            }
        }
    }
    if tx.commit().is_err() {
        ok = false;
    }
    ok
}

struct LedgerTotals {
    sessions: i64,
    messages: i64,
    ti: f64,
    to: f64,
    tr: f64,
    cr: f64,
    cw: f64,
    cost: f64,
}

fn ledger_totals(db_path: &Path) -> Option<LedgerTotals> {
    let con = ledger_connect(db_path).ok()?;
    con.query_row(
        "SELECT COUNT(*) AS sessions,
                COALESCE(SUM(msgs),0) AS messages,
                COALESCE(SUM(tokens_input),0) AS ti,
                COALESCE(SUM(tokens_output),0) AS to_,
                COALESCE(SUM(tokens_reasoning),0) AS tr,
                COALESCE(SUM(tokens_cache_read),0) AS cr,
                COALESCE(SUM(tokens_cache_write),0) AS cw,
                COALESCE(SUM(cost),0) AS cost
         FROM session_usage",
        [],
        |r| {
            Ok(LedgerTotals {
                sessions: r.get(0)?,
                messages: r.get(1)?,
                ti: r.get(2)?,
                to: r.get(3)?,
                tr: r.get(4)?,
                cr: r.get(5)?,
                cw: r.get(6)?,
                cost: r.get(7)?,
            })
        },
    )
    .ok()
}

#[derive(Clone)]
struct LedgerDay {
    ti: f64,
    to: f64,
    tr: f64,
    cache: f64,
    cache_read: f64,
    cache_write: f64,
    cost: f64,
    sessions: i64,
    msgs: i64,
}

fn ledger_day_tokens(db_path: &Path, deleted_only: bool) -> HashMap<String, LedgerDay> {
    let mut out: HashMap<String, LedgerDay> = HashMap::new();
    let live_ids: Option<HashSet<String>> = if deleted_only {
        connect_ro(db_path).ok().map(|src| {
            let st = session_table(&src);
            let mut set = HashSet::new();
            if let Ok(mut stmt) = src.prepare(&format!("SELECT id FROM {st}")) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for id in rows.flatten() {
                        set.insert(id);
                    }
                }
            }
            set
        })
    } else {
        None
    };
    let Ok(con) = ledger_connect(db_path) else {
        return out;
    };
    let Ok(mut stmt) = con.prepare(
        "SELECT session_id, deleted, time_created, tokens_input, tokens_output,
                tokens_reasoning, tokens_cache_read, tokens_cache_write, cost, msgs
         FROM session_usage",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<i64>>(2)?.unwrap_or(0),
            r.get::<_, Option<f64>>(3)?.unwrap_or(0.0),
            r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
            r.get::<_, Option<f64>>(5)?.unwrap_or(0.0),
            r.get::<_, Option<f64>>(6)?.unwrap_or(0.0),
            r.get::<_, Option<f64>>(7)?.unwrap_or(0.0),
            r.get::<_, Option<f64>>(8)?.unwrap_or(0.0),
            r.get::<_, Option<i64>>(9)?.unwrap_or(0),
        ))
    }) else {
        return out;
    };
    for row in rows.flatten() {
        let (sid, deleted, created, ti, to, tr, cr, cw, cost, msgs) = row;
        if deleted_only {
            let missing = live_ids
                .as_ref()
                .map(|s| !s.contains(&sid))
                .unwrap_or(false);
            if deleted == 0 && !missing {
                continue;
            }
        }
        let Some(day) = day_from_ms(created) else {
            continue;
        };
        let e = out.entry(day).or_insert(LedgerDay {
            ti: 0.0,
            to: 0.0,
            tr: 0.0,
            cache: 0.0,
            cache_read: 0.0,
            cache_write: 0.0,
            cost: 0.0,
            sessions: 0,
            msgs: 0,
        });
        e.ti += ti;
        e.to += to;
        e.tr += tr;
        e.cache += cr + cw;
        e.cache_read += cr;
        e.cache_write += cw;
        e.cost += cost;
        e.sessions += 1;
        e.msgs += msgs;
    }
    out
}

fn ledger_rollups(db_path: &Path, ldays: &HashMap<String, Value>) -> Option<Value> {
    let con = ledger_connect(db_path).ok()?;

    #[derive(Default)]
    struct M {
        n: i64,
        ti: f64,
        to: f64,
        tr: f64,
        cache: f64,
        cr: f64,
        cost: f64,
    }
    let mut models: HashMap<String, M> = HashMap::new();
    let mut model_order: Vec<String> = Vec::new();
    {
        let mut stmt = con
            .prepare(
                "SELECT model, COUNT(*) AS n,
                        COALESCE(SUM(tokens_input),0) AS ti,
                        COALESCE(SUM(tokens_output),0) AS to_,
                        COALESCE(SUM(tokens_reasoning),0) AS tr,
                        COALESCE(SUM(tokens_cache_read),0) AS cr,
                        COALESCE(SUM(tokens_cache_write),0) AS cw,
                        COALESCE(SUM(cost),0) AS cost
                 FROM session_usage GROUP BY model",
            )
            .ok()?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                    r.get::<_, f64>(3)?,
                    r.get::<_, f64>(4)?,
                    r.get::<_, f64>(5)?,
                    r.get::<_, f64>(6)?,
                    r.get::<_, f64>(7)?,
                ))
            })
            .ok()?;
        for (model, n, ti, to, tr, cr, cw, cost) in rows.flatten() {
            let key = parse_model(&model);
            if !models.contains_key(&key) {
                model_order.push(key.clone());
                models.insert(key.clone(), M::default());
            }
            let m = models.get_mut(&key).unwrap();
            m.n += n;
            m.ti += ti;
            m.to += to;
            m.tr += tr;
            m.cache += cr + cw;
            m.cr += cr;
            m.cost += cost;
        }
    }
    let mut model_rows: Vec<Value> = model_order
        .iter()
        .filter_map(|k| models.get(k).map(|v| (k, v)))
        .map(|(k, v)| {
            let tot = v.ti + v.to + v.tr + v.cache;
            json!([
                k,
                v.n,
                tot,
                v.ti,
                v.to,
                v.tr,
                v.cache,
                v.cost,
                if v.n != 0 {
                    py_round(tot / v.n as f64, 0)
                } else {
                    0.0
                },
                cache_rate(v.ti, v.cr)
            ])
        })
        .collect();
    model_rows.sort_by(|a, b| {
        num(&b[2])
            .partial_cmp(&num(&a[2]))
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let agent_rows: Vec<Value> = {
        let mut rows_out = Vec::new();
        if let Ok(mut stmt) = con.prepare(
            "SELECT agent, COUNT(*) AS n,
                    COALESCE(SUM(tokens_input)+SUM(tokens_output)+SUM(tokens_reasoning)
                             +SUM(tokens_cache_read)+SUM(tokens_cache_write),0) AS t
             FROM session_usage GROUP BY agent",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            }) {
                for (a, n, t) in rows.flatten() {
                    let key = if a.is_empty() {
                        "default".to_string()
                    } else {
                        a
                    };
                    rows_out.push(json!([key, n, t]));
                }
            }
        }
        rows_out.sort_by(|a, b| {
            num(&b[1])
                .partial_cmp(&num(&a[1]))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        rows_out
    };

    let project_rows: Vec<Value> = {
        let mut rows_out = Vec::new();
        if let Ok(mut stmt) = con.prepare(
            "SELECT project_name, COUNT(*) AS n,
                    COALESCE(SUM(tokens_input)+SUM(tokens_output)+SUM(tokens_reasoning)
                             +SUM(tokens_cache_read)+SUM(tokens_cache_write),0) AS t
             FROM session_usage GROUP BY project_name",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    r.get::<_, i64>(1)?,
                    r.get::<_, f64>(2)?,
                ))
            }) {
                for (p, n, t) in rows.flatten() {
                    let key = if p.is_empty() { "—".to_string() } else { p };
                    rows_out.push(json!([key, n, t]));
                }
            }
        }
        rows_out.sort_by(|a, b| {
            num(&b[2])
                .partial_cmp(&num(&a[2]))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        rows_out
    };

    let mut records = json!({
        "biggest_day": null,
        "biggest_session": null,
        "fastest_burn": null,
        "streaks": {"current": 0, "longest": 0},
    });
    let mut day_keys: Vec<&String> = ldays.keys().collect();
    day_keys.sort();
    for date in day_keys {
        let ld = &ldays[date];
        let tot = num(&ld["ti"]) + num(&ld["to"]) + num(&ld["tr"]) + num(&ld["cache"]);
        let better =
            records["biggest_day"].is_null() || tot > num(&records["biggest_day"]["total"]);
        if better {
            records["biggest_day"] = json!({
                "date": date,
                "total": py_round(tot, 1),
                "sessions": ld["sessions"],
            });
        }
    }
    if let Ok((title, model, tot)) = con.query_row(
        "SELECT title, model,
                COALESCE(tokens_input,0)+COALESCE(tokens_output,0)
                 +COALESCE(tokens_reasoning,0)+COALESCE(tokens_cache_read,0)
                 +COALESCE(tokens_cache_write,0) AS tot
         FROM session_usage ORDER BY tot DESC LIMIT 1",
        [],
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, f64>(2)?,
            ))
        },
    ) {
        if tot != 0.0 {
            records["biggest_session"] = json!({
                "title": title,
                "total": tot,
                "model": parse_model(&model),
            });
        }
    }
    if let Ok((title, tot, mins)) = con.query_row(
        "SELECT title,
                (COALESCE(tokens_input,0)+COALESCE(tokens_output,0)
                 +COALESCE(tokens_reasoning,0)+COALESCE(tokens_cache_read,0)
                 +COALESCE(tokens_cache_write,0)) AS tot,
                (time_updated-time_created)/60000.0 AS mins
         FROM session_usage
         WHERE time_created>0 AND time_updated>time_created
           AND (time_updated-time_created) >= 30000
         ORDER BY tot/((time_updated-time_created)/60000.0) DESC LIMIT 1",
        [],
        |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, f64>(1)?,
                r.get::<_, f64>(2)?,
            ))
        },
    ) {
        if mins != 0.0 {
            records["fastest_burn"] = json!({
                "title": title,
                "burn": py_round(tot / mins, 0),
            });
        }
    }
    let mut activity = zero_days_window();
    for slot in activity.iter_mut() {
        let date = slot["date"].as_str().unwrap_or("").to_string();
        let Some(ld) = ldays.get(&date) else {
            continue;
        };
        let obj = slot.as_object_mut().unwrap();
        obj.insert("ti".to_string(), json!(ld["ti"]));
        obj.insert("to".to_string(), json!(ld["to"]));
        obj.insert("tr".to_string(), json!(ld["tr"]));
        obj.insert("cache".to_string(), json!(ld["cache"]));
        obj.insert(
            "cache_read".to_string(),
            ld.get("cache_read").cloned().unwrap_or(json!(0)),
        );
        obj.insert(
            "cache_write".to_string(),
            ld.get("cache_write").cloned().unwrap_or(json!(0)),
        );
        obj.insert(
            "msgs".to_string(),
            ld.get("msgs").cloned().unwrap_or(json!(0)),
        );
        obj.insert(
            "sessions".to_string(),
            ld.get("sessions").cloned().unwrap_or(json!(0)),
        );
    }
    records["streaks"] = compute_streaks(&activity, false);

    let range = if ldays.is_empty() {
        "no activity".to_string()
    } else {
        let mut keys: Vec<&String> = ldays.keys().collect();
        keys.sort();
        format!("{} → {}", keys[0], keys[keys.len() - 1])
    };

    Some(json!({
        "models": model_rows,
        "agents": agent_rows,
        "projects": project_rows,
        "records": records,
        "range": range,
    }))
}

fn merge_ledger_into_stats(stats: &mut Value, db_path: &Path) {
    let Some(agg) = ledger_totals(db_path) else {
        return;
    };
    if agg.sessions <= 0 {
        return;
    }
    let Some(totals) = stats.get_mut("totals").and_then(Value::as_object_mut) else {
        return;
    };
    totals.insert("sessions".to_string(), json!(agg.sessions));
    if agg.messages > 0 {
        totals.insert("messages".to_string(), json!(agg.messages));
    }
    totals.insert("tokens_input".to_string(), jnum(agg.ti));
    totals.insert("tokens_output".to_string(), jnum(agg.to));
    totals.insert("tokens_reasoning".to_string(), jnum(agg.tr));
    totals.insert("tokens_cache_read".to_string(), jnum(agg.cr));
    totals.insert("tokens_cache_write".to_string(), jnum(agg.cw));
    totals.insert("cost".to_string(), Value::from(agg.cost));
    let total_tokens = agg.ti + agg.to + agg.tr + agg.cr + agg.cw;
    totals.insert("tokens_total".to_string(), jnum(total_tokens));
    totals.insert("tokens_cache_total".to_string(), jnum(agg.cr + agg.cw));
    totals.insert(
        "cache_rate".to_string(),
        Value::from(cache_rate(agg.ti, agg.cr)),
    );
    totals.insert(
        "avg_tokens_per_session".to_string(),
        jnum(if agg.sessions > 0 {
            py_round(total_tokens / agg.sessions as f64, 0)
        } else {
            0.0
        }),
    );

    let deleted_days = ledger_day_tokens(db_path, true);
    let days = stats.get_mut("days").and_then(Value::as_array_mut);
    if let Some(days) = days {
        let mut live_by_date: HashMap<String, usize> = HashMap::new();
        for (i, e) in days.iter().enumerate() {
            if let Some(date) = e["date"].as_str() {
                live_by_date.insert(date.to_string(), i);
            }
        }
        for (date, ld) in &deleted_days {
            let idx = if let Some(i) = live_by_date.get(date) {
                *i
            } else {
                days.push(json!({
                    "date": date,
                    "msgs": 0,
                    "sessions": 0,
                    "ti": 0.0, "to": 0.0, "tr": 0.0,
                    "cache": 0.0, "cache_read": 0.0, "cache_write": 0.0, "cost": 0.0,
                }));
                let i = days.len() - 1;
                live_by_date.insert(date.clone(), i);
                i
            };
            let e = days[idx].as_object_mut().unwrap();
            let bump = |obj: &mut Map<String, Value>, key: &str, delta: f64, nd: i32| {
                let prev = obj.get(key).map(num).unwrap_or(0.0);
                obj.insert(key.to_string(), jnum(py_round(prev + delta, nd)));
            };
            bump(e, "ti", ld.ti, 4);
            bump(e, "to", ld.to, 4);
            bump(e, "tr", ld.tr, 4);
            bump(e, "cache", ld.cache, 4);
            bump(e, "cache_read", ld.cache_read, 4);
            bump(e, "cache_write", ld.cache_write, 4);
            bump(e, "cost", ld.cost, 4);
            let sessions = e.get("sessions").map(num).unwrap_or(0.0) + ld.sessions as f64;
            e.insert("sessions".to_string(), jnum(sessions));
            let msgs = e.get("msgs").map(num).unwrap_or(0.0) + ld.msgs as f64;
            e.insert("msgs".to_string(), jnum(msgs));
        }
        for e in days.iter_mut() {
            let total = py_round(
                num(&e["ti"]) + num(&e["to"]) + num(&e["tr"]) + num(&e["cache"]),
                1,
            );
            if let Some(obj) = e.as_object_mut() {
                obj.insert("total".to_string(), jnum(total));
            }
        }
        days.sort_by(|a, b| {
            a["date"]
                .as_str()
                .unwrap_or("")
                .cmp(b["date"].as_str().unwrap_or(""))
        });
    }

    if let Some(activity) = stats.get_mut("activity").and_then(Value::as_array_mut) {
        for slot in activity.iter_mut() {
            let date = slot["date"].as_str().unwrap_or("").to_string();
            let Some(ld) = deleted_days.get(&date) else {
                continue;
            };
            let obj = slot.as_object_mut().unwrap();
            let bump = |obj: &mut Map<String, Value>, key: &str, delta: f64, nd: i32| {
                let prev = obj.get(key).map(num).unwrap_or(0.0);
                obj.insert(key.to_string(), jnum(py_round(prev + delta, nd)));
            };
            bump(obj, "ti", ld.ti, 4);
            bump(obj, "to", ld.to, 4);
            bump(obj, "tr", ld.tr, 4);
            bump(obj, "cache", ld.cache, 4);
            bump(obj, "cache_read", ld.cache_read, 4);
            bump(obj, "cache_write", ld.cache_write, 4);
            bump(obj, "cost", ld.cost, 4);
            let sessions = obj.get("sessions").map(num).unwrap_or(0.0) + ld.sessions as f64;
            obj.insert("sessions".to_string(), jnum(sessions));
            let msgs = obj.get("msgs").map(num).unwrap_or(0.0) + ld.msgs as f64;
            obj.insert("msgs".to_string(), jnum(msgs));
            let total = py_round(
                num(&obj["ti"]) + num(&obj["to"]) + num(&obj["tr"]) + num(&obj["cache"]),
                1,
            );
            obj.insert("total".to_string(), jnum(total));
        }
    }

    let merged_days: HashMap<String, Value> = stats
        .get("days")
        .and_then(Value::as_array)
        .map(|days| {
            days.iter()
                .filter_map(|e| e["date"].as_str().map(|d| (d.to_string(), e.clone())))
                .collect()
        })
        .unwrap_or_default();
    let rollups = ledger_rollups(db_path, &merged_days);
    if let Some(rollups) = rollups {
        if let Some(obj) = stats.as_object_mut() {
            obj.insert("models".to_string(), rollups["models"].clone());
            obj.insert("agents".to_string(), rollups["agents"].clone());
            obj.insert("projects".to_string(), rollups["projects"].clone());
            obj.insert("records".to_string(), rollups["records"].clone());
            obj.insert("range".to_string(), rollups["range"].clone());
        }
    } else if let Some(days) = stats.get("days").and_then(Value::as_array).cloned() {
        if !days.is_empty() {
            let mut biggest = &days[0];
            for d in &days {
                if num(&d["total"]) > num(&biggest["total"]) {
                    biggest = d;
                }
            }
            if let Some(records) = stats.get_mut("records").and_then(Value::as_object_mut) {
                records.insert(
                    "biggest_day".to_string(),
                    json!({
                        "date": biggest["date"],
                        "total": biggest["total"],
                        "sessions": biggest.get("sessions").cloned().unwrap_or(json!(0)),
                    }),
                );
            }
            if let Some(obj) = stats.as_object_mut() {
                obj.insert(
                    "range".to_string(),
                    json!(format!(
                        "{} → {}",
                        days[0]["date"].as_str().unwrap_or(""),
                        days[days.len() - 1]["date"].as_str().unwrap_or("")
                    )),
                );
            }
        }
    }

    let day_sum: f64 = stats
        .get("days")
        .and_then(Value::as_array)
        .map(|days| days.iter().map(|e| num(&e["total"])).sum())
        .unwrap_or(0.0);
    let residual = total_tokens - day_sum;
    if let Some(totals) = stats.get_mut("totals").and_then(Value::as_object_mut) {
        totals.insert(
            "unattributed".to_string(),
            jnum(if residual > 0.5 {
                py_round(residual, 1)
            } else {
                0.0
            }),
        );
    }

    let has_rollups = stats.get("models").is_some();
    let biggest_day = stats
        .get("records")
        .and_then(|r| r.get("biggest_day"))
        .filter(|v| !v.is_null())
        .cloned();
    if let Some(insights) = stats.get_mut("insights").and_then(Value::as_array_mut) {
        if !insights.is_empty() {
            insights[0] = json!(format!(
                "Across {} sessions you used {} tokens in {} messages.",
                agg.sessions,
                format_int_comma(total_tokens),
                format_int_comma(agg.messages as f64)
            ));
            let stale = "No activity recorded yet.";
            if has_rollups {
                if let Some(bd) = biggest_day {
                    let fresh = format!(
                        "Your biggest token day was {} — {} tokens across {} sessions.",
                        bd["date"].as_str().unwrap_or(""),
                        format_int_comma(num(&bd["total"])),
                        bd["sessions"]
                    );
                    for item in insights.iter_mut() {
                        if item.as_str() == Some(stale) {
                            *item = json!(fresh);
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Recovered history (metadata only)
// ---------------------------------------------------------------------------

pub fn recovered_tokens_for(db_path: &Path, setting: Option<i64>, default_db: &Path) -> i64 {
    match setting {
        Some(v) => v.max(0),
        None => {
            let a = std::fs::canonicalize(db_path);
            let b = std::fs::canonicalize(default_db);
            match (a, b) {
                (Ok(a), Ok(b)) if a == b => RECOVERED_OPENCODE_TOKENS,
                _ => 0,
            }
        }
    }
}

pub fn apply_recovered_adjustment(stats: &mut Value, amount: i64) {
    if amount <= 0 {
        return;
    }
    let Some(totals) = stats.get("totals").and_then(Value::as_object).cloned() else {
        return;
    };
    let buckets = [
        ("input", get_num(&totals, "tokens_input")),
        ("output", get_num(&totals, "tokens_output")),
        ("reasoning", get_num(&totals, "tokens_reasoning")),
        ("cache_read", get_num(&totals, "tokens_cache_read")),
        ("cache_write", get_num(&totals, "tokens_cache_write")),
    ];
    let base_sum: f64 = buckets.iter().map(|(_, v)| *v).sum();
    if base_sum <= 0.0 {
        return;
    }
    let mut parts: Vec<(&str, i64)> = buckets
        .iter()
        .map(|(k, v)| (*k, py_round_int(amount as f64 * *v / base_sum)))
        .collect();
    let allocated: i64 = parts.iter().map(|(_, v)| *v).sum();
    let diff = amount - allocated;
    if diff != 0 {
        let mut placed = false;
        for (_, v) in parts.iter_mut().rev() {
            if *v > 0 {
                *v += diff;
                placed = true;
                break;
            }
        }
        if !placed {
            parts[0].1 += diff;
        }
    }
    let map: HashMap<&str, i64> = parts.iter().cloned().collect();
    let cache_total = map["cache_read"] + map["cache_write"];
    let recorded_total = {
        let v = get_num(&totals, "tokens_total");
        if v == 0.0 {
            base_sum
        } else {
            v
        }
    };
    let recorded_cache = {
        let v = get_num(&totals, "tokens_cache_total");
        if v == 0.0 {
            get_num(&totals, "tokens_cache_read") + get_num(&totals, "tokens_cache_write")
        } else {
            v
        }
    };

    let recovered = json!({
        "tokens_total": amount,
        "tokens_input": map["input"],
        "tokens_output": map["output"],
        "tokens_reasoning": map["reasoning"],
        "tokens_cache": cache_total,
        "included_in_totals": false,
    });
    let lifetime = json!({
        "tokens_total": jnum(recorded_total + amount as f64),
        "tokens_input": jnum(get_num(&totals, "tokens_input") + map["input"] as f64),
        "tokens_output": jnum(get_num(&totals, "tokens_output") + map["output"] as f64),
        "tokens_reasoning": jnum(get_num(&totals, "tokens_reasoning") + map["reasoning"] as f64),
        "tokens_cache": jnum(recorded_cache + cache_total as f64),
        "cost": jnum(get_num(&totals, "cost")),
        "recorded_total": jnum(recorded_total),
        "recovered_total": amount,
    });
    if let Some(obj) = stats.as_object_mut() {
        obj.insert("recovered".to_string(), recovered);
        obj.insert("lifetime".to_string(), lifetime);
    }
    if let Some(insights) = stats.get_mut("insights").and_then(Value::as_array_mut) {
        let note = format!(
            "Recovered history: {} tokens from deleted sessions — lifetime metadata only, excluded from recorded totals and daily charts.",
            format_int_comma(amount as f64)
        );
        let pos = if insights.is_empty() { 0 } else { 1 };
        insights.insert(pos, json!(note));
    }
}

// ---------------------------------------------------------------------------
// Fingerprints and caching
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn stat_fingerprint(path: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(st) => format!("{}:{}:{}", path.display(), st.mtime(), st.mtime_nsec()),
        Err(_) => format!("{}:None", path.display()),
    }
}

#[cfg(not(unix))]
fn stat_fingerprint(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(st) => {
            let m = st
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("{}:{}:{}", path.display(), m, st.len())
        }
        Err(_) => format!("{}:None", path.display()),
    }
}

fn fingerprint_paths(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        out.push_str(&stat_fingerprint(p));
        let ext = p
            .extension()
            .map(|e| e.to_string_lossy().to_string())
            .unwrap_or_default();
        if ext.is_empty() || ext == "db" {
            out.push_str(&stat_fingerprint(&PathBuf::from(format!(
                "{}-wal",
                p.display()
            ))));
            out.push_str(&stat_fingerprint(&PathBuf::from(format!(
                "{}-shm",
                p.display()
            ))));
        }
        out.push('|');
    }
    out
}

fn local_fingerprint(cfg: &Config) -> String {
    let mut fp = fingerprint_paths(std::slice::from_ref(&cfg.db));
    let worktrees = db_worktrees(&cfg.db);
    fp.push_str(&repo_heads(&worktrees));
    fp.push('|');
    fp.push_str(
        &recovered_tokens_for(&cfg.db, cfg.recovered_setting, &Config::default().db).to_string(),
    );
    fp
}

/// Cached local stats. Returns an Arc so concurrent requests share one payload.
pub fn cached_local_stats(cfg: &Config, caches: &Caches) -> Result<Arc<Value>, String> {
    if !cfg.db.exists() {
        return Err(format!(
            "Database not found: {}\nRun OpenCode at least once to create it.",
            cfg.db.display()
        ));
    }
    let key = local_fingerprint(cfg);
    if let Some((k, v)) = caches.local.lock().unwrap().as_ref() {
        if *k == key {
            return Ok(v.clone());
        }
    }
    let con = connect_ro(&cfg.db)?;
    let synced = sync_session_ledger(&cfg.db, &con);
    let mut stats = query_stats(&con)?;
    drop(con);
    if synced {
        merge_ledger_into_stats(&mut stats, &cfg.db);
    }
    let amount = recovered_tokens_for(&cfg.db, cfg.recovered_setting, &Config::default().db);
    if amount > 0 {
        apply_recovered_adjustment(&mut stats, amount);
    }
    let arc = Arc::new(stats);
    *caches.local.lock().unwrap() = Some((key, arc.clone()));
    Ok(arc)
}

pub fn blank_stats(error: Option<&str>, insight: Option<&str>) -> Value {
    let mut stats = json!({
        "source": "local",
        "source_label": "Local OpenCode data",
        "totals": {
            "sessions": 0, "messages": 0,
            "tokens_input": 0, "tokens_output": 0, "tokens_reasoning": 0,
            "tokens_cache_read": 0, "tokens_cache_write": 0,
            "tokens_cache_total": 0, "tokens_total": 0, "unattributed": 0,
            "cache_rate": 0.0, "avg_tokens_per_session": 0,
            "cost": 0, "avg_duration_min": 0,
        },
        "sessions": [],
        "tools": [],
        "agents": [],
        "models": [],
        "projects": [],
        "files": [],
        "subsystems": [],
        "file_subsys": {},
        "commits": [],
        "session_files": {},
        "commit_sessions": {},
        "days": [],
        "hours": (0..24).map(|_| json!(0)).collect::<Vec<_>>(),
        "activity": zero_days_window(),
        "insights": [],
        "records": {
            "biggest_day": null,
            "biggest_session": null,
            "fastest_burn": null,
            "streaks": {"current": 0, "longest": 0},
        },
        "range": "no activity",
        "generated_at": iso_now(),
    });
    if let Some(insight) = insight {
        stats["insights"] = json!([insight]);
    }
    if let Some(error) = error {
        stats["error"] = json!(error);
    }
    stats
}

// ---------------------------------------------------------------------------
// Accuracy / safety contracts mirrored from the Python test suite
// ---------------------------------------------------------------------------

#[cfg(test)]
mod accuracy_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir()
            .join("opencode")
            .join(format!("rs-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("opencode.db")
    }

    /// Legacy schema fixture: two sessions, each with one measured part.
    fn seed_fixture(db: &Path) {
        let con = Connection::open(db).unwrap();
        con.execute_batch(
            "CREATE TABLE session(id TEXT PRIMARY KEY, title TEXT, agent TEXT, model TEXT,
               time_created INTEGER, time_updated INTEGER, tokens_input INTEGER, tokens_output INTEGER,
               tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER,
               cost REAL, project_id TEXT);
             CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE project(id TEXT PRIMARY KEY, name TEXT, worktree TEXT);
             CREATE TABLE session_input(session_id TEXT, prompt TEXT, time_created INTEGER);",
        )
        .unwrap();
        con.execute("INSERT INTO project VALUES ('p1','Demo','/work/demo')", [])
            .unwrap();
        let model = r#"{"id":"anthropic/claude-sonnet-4-6"}"#;
        let start = 1_700_000_000_000i64;
        let part_tokens = r#"{"type":"step-finish","tokens":{"input":100,"output":50,"reasoning":10,"total":200},"cost":0.001}"#;
        for i in 0..2 {
            let sid = format!("s{i}");
            con.execute(
                "INSERT INTO session VALUES (?1,?2,'build',?3,?4,?5,100,50,10,40,0,0.01,'p1')",
                rusqlite::params![sid, format!("Session {i}"), model, start, start + 60_000],
            )
            .unwrap();
            for j in 0..2 {
                let mid = format!("m{i}-{j}");
                con.execute(
                    "INSERT INTO message VALUES (?1,?2,?3,?4)",
                    rusqlite::params![mid, sid, start + j * 1000, r#"{"role":"assistant"}"#],
                )
                .unwrap();
                con.execute(
                    "INSERT INTO part VALUES (?1,?2,?3,?4,?5)",
                    rusqlite::params![format!("p{i}-{j}"), mid, sid, start + j * 1000, part_tokens],
                )
                .unwrap();
            }
            con.execute(
                "INSERT INTO session_input VALUES (?1,?2,?3)",
                rusqlite::params![sid, format!("prompt {i}"), start],
            )
            .unwrap();
        }
    }

    fn cfg_for(db: &Path) -> Config {
        Config {
            db: db.to_path_buf(),
            recovered_setting: None,
            ..Config::default()
        }
    }

    fn file_bytes(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[test]
    fn read_only_connection_rejects_writes() {
        let db = temp_db("readonly");
        seed_fixture(&db);
        let before = file_bytes(&db);

        let con = connect_ro(&db).unwrap();
        assert!(con
            .execute("DELETE FROM session WHERE id='s0'", [])
            .is_err());
        assert!(con
            .execute("INSERT INTO project VALUES ('x','x','x')", [])
            .is_err());
        let query_only: i64 = con
            .query_row("PRAGMA query_only", [], |r| r.get(0))
            .unwrap();
        assert_eq!(query_only, 1);
        drop(con);

        assert_eq!(before, file_bytes(&db));
        assert_eq!(
            query_stats(&connect_ro(&db).unwrap()).unwrap()["totals"]["sessions"],
            2
        );
    }

    #[test]
    fn ledger_is_separate_and_source_db_is_untouched() {
        let db = temp_db("ledger-separate");
        seed_fixture(&db);
        let before = file_bytes(&db);

        let stats = cached_local_stats(&cfg_for(&db), &Caches::new()).unwrap();
        assert_eq!(stats["totals"]["sessions"], 2);
        assert_eq!(stats["totals"]["tokens_total"], 400.0);
        assert_eq!(before, file_bytes(&db), "source DB bytes changed");

        let ledger = ledger_path_for(&db);
        assert!(ledger.exists(), "ledger must live beside the source DB");
        assert_ne!(ledger, db);
        let lcon = Connection::open(&ledger).unwrap();
        let rows: i64 = lcon
            .query_row("SELECT COUNT(*) FROM session_usage", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn totals_reconcile_with_days_and_unattributed() {
        let db = temp_db("reconcile");
        seed_fixture(&db);
        let stats = cached_local_stats(&cfg_for(&db), &Caches::new()).unwrap();
        let totals = &stats["totals"];
        let tokens = num(&totals["tokens_input"])
            + num(&totals["tokens_output"])
            + num(&totals["tokens_reasoning"])
            + num(&totals["tokens_cache_read"])
            + num(&totals["tokens_cache_write"]);
        assert_eq!(num(&totals["tokens_total"]), tokens);
        assert_eq!(num(&totals["unattributed"]), 0.0);
        let day_total: f64 = stats["days"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| num(&d["total"]))
            .sum();
        assert_eq!(day_total, tokens);
    }

    #[test]
    fn ledger_retains_tokens_after_source_deletion() {
        let db = temp_db("ledger-delete");
        seed_fixture(&db);
        let first = cached_local_stats(&cfg_for(&db), &Caches::new()).unwrap();
        assert_eq!(first["totals"]["tokens_total"], 400.0);

        // Deliberately mutate only the disposable fixture, never a real DB.
        let con = Connection::open(&db).unwrap();
        con.execute("DELETE FROM session", []).unwrap();
        con.execute("DELETE FROM message", []).unwrap();
        con.execute("DELETE FROM part", []).unwrap();
        drop(con);

        let second = cached_local_stats(&cfg_for(&db), &Caches::new()).unwrap();
        assert_eq!(second["totals"]["sessions"], 2);
        assert_eq!(second["totals"]["tokens_total"], 400.0);
    }

    #[test]
    fn recovered_tokens_are_metadata_only() {
        let db = temp_db("recovered");
        seed_fixture(&db);
        let base = cached_local_stats(&cfg_for(&db), &Caches::new()).unwrap();
        assert!(base.get("recovered").is_none());
        let base_total = num(&base["totals"]["tokens_total"]);

        let mut cfg = cfg_for(&db);
        cfg.recovered_setting = Some(100_000);
        let stats = cached_local_stats(&cfg, &Caches::new()).unwrap();

        assert_eq!(num(&stats["recovered"]["tokens_total"]), 100_000.0);
        assert_eq!(stats["recovered"]["included_in_totals"], false);
        assert_eq!(num(&stats["totals"]["tokens_total"]), base_total);
        assert_eq!(
            num(&stats["lifetime"]["tokens_total"]),
            base_total + 100_000.0
        );
    }
}

#[cfg(test)]
mod v2_schema_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir()
            .join("opencode")
            .join(format!("rs-v2-{tag}-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("opencode.db")
    }

    /// OpenCode 2.4.x schema: session_v2 / session_message / session_part.
    fn seed_v2(db: &Path) {
        let con = Connection::open(db).unwrap();
        con.execute_batch(
            "CREATE TABLE session_v2(id TEXT PRIMARY KEY, project_id TEXT,
               title TEXT, agent TEXT, model TEXT, cost REAL,
               tokens_input INTEGER, tokens_output INTEGER, tokens_reasoning INTEGER,
               tokens_cache_read INTEGER, tokens_cache_write INTEGER,
               time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
               seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE session_part(message_id TEXT, session_id TEXT, ordinal INTEGER,
               type TEXT, call_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE project(id TEXT PRIMARY KEY, name TEXT, worktree TEXT);",
        )
        .unwrap();
        con.execute("INSERT INTO project VALUES ('p1','Demo','/work/demo')", [])
            .unwrap();
        let start = 1_700_000_000_000i64;
        con.execute(
            "INSERT INTO session_v2 VALUES ('v1','p1','V2 Session','build',?1,0.01,100,50,10,40,0,?2,?3)",
            rusqlite::params![
                r#"{"id":"opencode-go/deepseek-v4-flash"}"#,
                start,
                start + 60_000
            ],
        )
        .unwrap();
        con.execute(
            "INSERT INTO session_message VALUES ('v1-u','v1','user',0,?1,?1,?2)",
            rusqlite::params![start, r#"{"type":"user","text":"hello"}"#],
        )
        .unwrap();
        con.execute(
            "INSERT INTO session_message VALUES ('v1-a','v1','assistant',1,?1,?1,?2)",
            rusqlite::params![
                start + 1000,
                r#"{"type":"assistant","tokens":{"input":100,"output":50,"reasoning":10,"cache":{"read":40,"write":0}}}"#
            ],
        )
        .unwrap();
        con.execute(
            "INSERT INTO session_part VALUES ('v1-a','v1',0,'tool',NULL,?1,?1,?2)",
            rusqlite::params![
                start + 1000,
                r#"{"type":"tool","id":"c1","name":"edit","state":{"status":"completed","input":{"path":"/work/demo/app.py"}}}"#
            ],
        )
        .unwrap();
    }

    #[test]
    fn v2_schema_reads_activity_instead_of_erroring() {
        let db = temp_db("stats");
        seed_v2(&db);
        let stats = cached_local_stats(
            &Config {
                db: db.clone(),
                recovered_setting: None,
                ..Config::default()
            },
            &Caches::new(),
        )
        .unwrap();

        assert!(
            stats.get("error").is_none(),
            "unexpected error: {}",
            stats["error"]
        );
        assert_eq!(stats["totals"]["sessions"], 1);
        assert_eq!(stats["totals"]["tokens_total"], 200.0);
        assert_eq!(
            stats["sessions"][0]["model"],
            "opencode-go/deepseek-v4-flash"
        );
        assert_eq!(stats["files"][0][0], "/work/demo/app.py");
        let day_total: f64 = stats["days"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| num(&d["total"]))
            .sum();
        assert_eq!(day_total, 200.0);
    }

    #[test]
    fn v2_schema_prompts_use_session_messages() {
        let db = temp_db("prompts");
        seed_v2(&db);
        let con = connect_ro(&db).unwrap();
        let prompts = session_prompts(&con, "v1");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["p"], "hello");
    }
}
