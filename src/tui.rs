//! Terminal UI: OpenCode-first tabs, KPI cards, charts, heatmap, tables and
//! detail modals. Pure layout/formatting helpers are unit-tested below.

use crate::cline::cached_cline_stats;
use crate::config::{Caches, Config};
use crate::opencode::{
    cached_local_stats, connect_ro, db_worktrees, ledger_get_prefs, ledger_set_pref,
    ledger_set_prefs, session_prompts,
};
use crate::router::cached_router_stats;
use crate::server::{self, App};
use crate::util::*;
use chrono::{Datelike, Local, NaiveDate, TimeZone};
use crossterm::cursor::MoveTo;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind};
use crossterm::style::{Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor};
use crossterm::{execute, queue, terminal};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{stdout, Write};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

pub const TUI_RANGES: [(&str, i64); 4] = [("14d", 14), ("30d", 30), ("90d", 90), ("All", 0)];
pub const TUI_HARNESS_KEYS: [&str; 3] = ["opencode", "router", "cline"];
pub const TUI_HARNESS_NAMES: [&str; 3] = ["OpenCode", "Codex", "Cline"];
pub const TUI_HARNESS_SHORT: [&str; 3] = ["OC", "CX", "CL"];
pub const TUI_RECAP_TAB: usize = 3;
pub const TUI_SERVER_TAB: usize = 4;

const DEFAULT_VISIBILITY: Visibility = Visibility {
    opencode: true,
    router: false,
    cline: false,
};

// ---------------------------------------------------------------------------
// Visibility + tab helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visibility {
    pub opencode: bool,
    pub router: bool,
    pub cline: bool,
}

impl Visibility {
    pub fn get(&self, key: &str) -> bool {
        match key {
            "opencode" => self.opencode,
            "router" => self.router,
            "cline" => self.cline,
            _ => true,
        }
    }
    pub fn set(&mut self, key: &str, value: bool) {
        match key {
            "opencode" => self.opencode = value,
            "router" => self.router = value,
            "cline" => self.cline = value,
            _ => {}
        }
    }
    pub fn count(&self) -> usize {
        [self.opencode, self.router, self.cline]
            .iter()
            .filter(|v| **v)
            .count()
    }
    fn all() -> Self {
        Visibility {
            opencode: true,
            router: true,
            cline: true,
        }
    }
}

pub fn tui_harness_visibility(value: &Value) -> Visibility {
    let data: Option<Value> = match value {
        Value::String(s) => serde_json::from_str(s).ok(),
        Value::Null => None,
        other => Some(other.clone()),
    };
    let mut out = Visibility::all();
    if let Some(Value::Object(obj)) = data {
        for key in TUI_HARNESS_KEYS {
            if let Some(v) = obj.get(key) {
                out.set(key, truthy(v));
            }
        }
    }
    if out.count() == 0 {
        return Visibility::all();
    }
    out
}

pub fn tui_initial_visibility(pref: Option<&Value>) -> Visibility {
    match pref {
        None => DEFAULT_VISIBILITY,
        Some(v) => tui_harness_visibility(v),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn tui_tab_order(vis: &Visibility) -> Vec<usize> {
    let mut out: Vec<usize> = (0..3).filter(|i| vis.get(TUI_HARNESS_KEYS[*i])).collect();
    out.push(TUI_RECAP_TAB);
    out.push(TUI_SERVER_TAB);
    out
}

pub fn tui_tab_items(vis: &Visibility) -> Vec<(usize, &'static str, &'static str)> {
    let mut out: Vec<(usize, &'static str, &'static str)> = (0..3)
        .filter(|i| vis.get(TUI_HARNESS_KEYS[*i]))
        .map(|i| (i, TUI_HARNESS_NAMES[i], TUI_HARNESS_SHORT[i]))
        .collect();
    out.push((TUI_RECAP_TAB, "Recap", "RC"));
    out.push((TUI_SERVER_TAB, "Server", "SV"));
    out
}

pub fn tui_tab_for_key(key: i64, vis: &Visibility) -> Option<usize> {
    if !(b'1' as i64..=b'9' as i64).contains(&key) {
        return None;
    }
    let items = tui_tab_items(vis);
    let idx = (key - b'1' as i64) as usize;
    items.get(idx).map(|it| it.0)
}

pub fn tui_next_tab(tab: usize, delta: i64, vis: &Visibility) -> usize {
    let order = tui_tab_order(vis);
    let Some(pos) = order.iter().position(|t| *t == tab) else {
        return order[0];
    };
    let len = order.len() as i64;
    order[(((pos as i64 + delta) % len + len) % len) as usize]
}

// ---------------------------------------------------------------------------
// Token split / models
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Buckets {
    pub input: f64,
    pub output: f64,
    pub reasoning: f64,
    pub cache: f64,
    pub cost: f64,
    pub total: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Split {
    pub recorded: Buckets,
    pub recovered: Buckets,
    pub has_recovered: bool,
}

pub fn tui_token_split(stats: &Value) -> Split {
    let mut out = Split::default();
    let Some(stats) = stats.as_object() else {
        return out;
    };
    let totals = stats.get("totals").and_then(Value::as_object);
    let rec = stats.get("recovered").and_then(Value::as_object);
    let mut recovered = Buckets::default();
    if let Some(rec) = rec {
        recovered.input = get_num(rec, "tokens_input");
        recovered.output = get_num(rec, "tokens_output");
        recovered.reasoning = get_num(rec, "tokens_reasoning");
        recovered.cache = get_num(rec, "tokens_cache");
        if recovered.cache == 0.0 {
            recovered.cache =
                get_num(rec, "tokens_cache_read") + get_num(rec, "tokens_cache_write");
        }
        recovered.total = get_num(rec, "tokens_total");
        if recovered.total <= 0.0 {
            recovered.total =
                recovered.input + recovered.output + recovered.reasoning + recovered.cache;
        }
    }
    let mut recorded = Buckets::default();
    if let Some(totals) = totals {
        recorded.input = get_num(totals, "tokens_input");
        recorded.output = get_num(totals, "tokens_output");
        recorded.reasoning = get_num(totals, "tokens_reasoning");
        recorded.cache =
            get_num(totals, "tokens_cache_read") + get_num(totals, "tokens_cache_write");
        recorded.cost = get_num(totals, "cost");
        let has_recorded_total = totals.contains_key("tokens_total_recorded");
        recorded.total = if has_recorded_total {
            get_num(totals, "tokens_total_recorded")
        } else {
            get_num(totals, "tokens_total")
        };
        let included = rec
            .and_then(|r| r.get("included_in_totals"))
            .map(truthy)
            .unwrap_or(true);
        if !has_recorded_total && recovered.total > 0.0 && included {
            recorded.input = (recorded.input - recovered.input).max(0.0);
            recorded.output = (recorded.output - recovered.output).max(0.0);
            recorded.reasoning = (recorded.reasoning - recovered.reasoning).max(0.0);
            recorded.cache = (recorded.cache - recovered.cache).max(0.0);
            recorded.total = (recorded.total - recovered.total).max(0.0);
        }
    }
    out.recorded = recorded;
    out.recovered = recovered;
    out.has_recovered = recovered.total > 0.0;
    out
}

fn row_name(row: &Value) -> String {
    row.get(0).and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn tui_recovered_badge(row: &Value) -> bool {
    let Some(arr) = row.as_array() else {
        return false;
    };
    if arr.is_empty() {
        return false;
    }
    row_name(row).trim().to_lowercase() == "other"
}

pub fn tui_model_badge(row: &Value, cost_idx: usize) -> &'static str {
    let Some(arr) = row.as_array() else {
        return "";
    };
    if arr.is_empty() {
        return "";
    }
    let name = row_name(row);
    if name.trim().to_lowercase() == "other" {
        return "";
    }
    let cost = arr.get(cost_idx).map(num).unwrap_or(0.0);
    let free_flag = arr.get(11).map(truthy).unwrap_or(false);
    if name.to_lowercase().contains("free") || free_flag {
        return "free";
    }
    if cost <= 0.0 {
        return "$0";
    }
    ""
}

pub fn tui_free_model_count(models: &Value, cost_idx: usize) -> i64 {
    models
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|r| !tui_model_badge(r, cost_idx).is_empty())
                .count() as i64
        })
        .unwrap_or(0)
}

pub fn tui_visible_models(models: &Value) -> Vec<Value> {
    models
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|r| r.is_array() && !tui_recovered_badge(r))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

pub fn tui_fmt_cost(value: f64) -> String {
    if value <= 0.0 {
        return "$0".to_string();
    }
    if value < 0.01 {
        return format!("${:.4}", value);
    }
    format!("${}", group_fixed(value, 2))
}

fn group_fixed(value: f64, decimals: usize) -> String {
    let s = format!("{:.*}", decimals, value);
    let (int_part, frac) = match s.split_once('.') {
        Some((i, f)) => (i.to_string(), Some(f.to_string())),
        None => (s, None),
    };
    let neg = int_part.starts_with('-');
    let digits = int_part.trim_start_matches('-');
    let mut grouped = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let mut out = String::new();
    if neg {
        out.push('-');
    }
    out.push_str(&grouped);
    if let Some(frac) = frac {
        out.push('.');
        out.push_str(&frac);
    }
    out
}

// ---------------------------------------------------------------------------
// Period totals / forecast
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default)]
pub struct Period {
    pub ti: f64,
    pub to: f64,
    pub tr: f64,
    pub cache: f64,
    pub tokens_total: f64,
    pub sessions: i64,
    pub messages: i64,
    pub cost: f64,
    pub what_if: f64,
    pub ok: i64,
    pub err: i64,
    pub err429: i64,
    pub days_used: i64,
    pub vmax: f64,
}

pub fn tui_period_totals(stats: &Value, days: i64) -> Period {
    let mut out = Period::default();
    let Some(rows) = stats.get("days").and_then(Value::as_array) else {
        return out;
    };
    let rows: &[Value] = if days > 0 && rows.len() as i64 > days {
        &rows[rows.len() - days as usize..]
    } else {
        rows
    };
    for d in rows {
        let Some(d) = d.as_object() else { continue };
        let ti = get_num(d, "ti");
        let to = get_num(d, "to");
        let tr = get_num(d, "tr");
        let ca = get_num(d, "cache");
        out.ti += ti;
        out.to += to;
        out.tr += tr;
        out.cache += ca;
        let tot = ti + to + tr + ca;
        out.tokens_total += tot;
        out.vmax = out.vmax.max(tot);
        out.sessions += get_num(d, "sessions") as i64;
        out.messages += get_num(d, "msgs") as i64;
        out.cost += get_num(d, "cost");
        out.what_if += get_num(d, "what_if");
        out.ok += get_num(d, "ok") as i64;
        out.err += get_num(d, "err") as i64;
        out.err429 += get_num(d, "err429") as i64;
        out.days_used += 1;
    }
    out
}

pub fn tui_scale_blocks(values: &[f64], width: usize) -> Vec<f64> {
    if width == 0 || values.is_empty() {
        return Vec::new();
    }
    if width >= values.len() {
        return values.to_vec();
    }
    let mut out = Vec::with_capacity(width);
    for i in 0..width {
        let lo = i * values.len() / width;
        let hi = (i + 1) * values.len() / width;
        out.push(if hi > lo {
            values[lo..hi].iter().sum()
        } else {
            0.0
        });
    }
    out
}

pub fn tui_heat(value: f64, vmax: f64) -> usize {
    if value <= 0.0 || vmax <= 0.0 {
        return 0;
    }
    let frac = value / vmax;
    if frac >= 0.75 {
        4
    } else if frac >= 0.5 {
        3
    } else if frac >= 0.25 {
        2
    } else {
        1
    }
}

pub fn tui_fit(text: &str, width: usize, suffix: &str) -> String {
    if width == 0 {
        return String::new();
    }
    let len = text.chars().count();
    if len <= width {
        return text.to_string();
    }
    let suffix_len = suffix.chars().count();
    if width <= suffix_len {
        return suffix.chars().take(width).collect();
    }
    let mut out: String = text.chars().take(width - suffix_len).collect();
    out.push_str(suffix);
    out
}

pub fn tui_wrap(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for para in text.split('\n') {
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut cur = String::new();
        for mut word in words {
            loop {
                let wlen = word.chars().count();
                if wlen <= width {
                    break;
                }
                if !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                }
                lines.push(word.chars().take(width).collect());
                word = &word[word
                    .char_indices()
                    .nth(width)
                    .map(|(i, _)| i)
                    .unwrap_or(word.len())..];
            }
            let clen = cur.chars().count();
            let wlen = word.chars().count();
            if cur.is_empty() {
                cur = word.to_string();
            } else if clen + 1 + wlen <= width {
                cur.push(' ');
                cur.push_str(word);
            } else {
                lines.push(std::mem::take(&mut cur));
                cur = word.to_string();
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    lines
}

pub fn tui_filter_sessions(rows: &Value, text: &str, fields: &[&str]) -> Vec<Value> {
    let q = text.trim().to_lowercase();
    let Some(rows) = rows.as_array() else {
        return Vec::new();
    };
    if q.is_empty() {
        return rows.clone();
    }
    rows.iter()
        .filter(|row| {
            let Some(obj) = row.as_object() else {
                return false;
            };
            let hay = fields
                .iter()
                .map(|f| match obj.get(*f) {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(v) => v.to_string(),
                })
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            hay.contains(&q)
        })
        .cloned()
        .collect()
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Today {
    pub ti: f64,
    pub to: f64,
    pub tr: f64,
    pub cache: f64,
    pub tokens_total: f64,
    pub sessions: i64,
    pub messages: i64,
    pub found: bool,
}

pub fn tui_today_totals(stats: &Value) -> Today {
    let today = Local::now().format("%Y-%m-%d").to_string();
    let mut out = Today::default();
    if let Some(rows) = stats.get("days").and_then(Value::as_array) {
        for d in rows {
            let Some(obj) = d.as_object() else { continue };
            if get_str(obj, "date") != today {
                continue;
            }
            out.ti = get_num(obj, "ti");
            out.to = get_num(obj, "to");
            out.tr = get_num(obj, "tr");
            out.cache = get_num(obj, "cache");
            out.tokens_total = out.ti + out.to + out.tr + out.cache;
            out.sessions = get_num(obj, "sessions") as i64;
            out.messages = get_num(obj, "msgs") as i64;
            out.found = true;
            break;
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct Forecast {
    pub avg: f64,
    pub projected: f64,
    pub recorded: f64,
    pub window: i64,
    pub horizon: i64,
    pub end: String,
    pub basis: i64,
    pub ok: bool,
}

pub fn tui_forecast(
    rows: &Value,
    window: i64,
    horizon: i64,
    today_opt: Option<NaiveDate>,
) -> Forecast {
    let mut out = Forecast {
        window: window.max(0),
        horizon: horizon.max(0),
        ..Default::default()
    };
    if window <= 0 || horizon < 0 {
        return out;
    }
    let end_cap = today_opt.unwrap_or_else(today);
    let mut by_day: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    if let Some(rows) = rows.as_array() {
        for row in rows {
            let Some(obj) = row.as_object() else { continue };
            let ds = get_str(obj, "date");
            let ds: String = ds.chars().take(10).collect();
            let Ok(day) = NaiveDate::parse_from_str(&ds, "%Y-%m-%d") else {
                continue;
            };
            if day > end_cap {
                continue;
            }
            let tokens = get_num(obj, "ti")
                + get_num(obj, "to")
                + get_num(obj, "tr")
                + get_num(obj, "cache");
            *by_day.entry(day).or_insert(0.0) += tokens;
        }
    }
    if by_day.is_empty() {
        return out;
    }
    let end = *by_day.keys().next_back().unwrap();
    let start = end - chrono::Duration::days(window - 1);
    let mut recorded = 0.0;
    let mut basis = 0;
    for i in 0..window {
        let day = start + chrono::Duration::days(i);
        if let Some(v) = by_day.get(&day) {
            recorded += *v;
            basis += 1;
        }
    }
    out.avg = recorded / window as f64;
    out.projected = out.avg * horizon as f64;
    out.recorded = recorded;
    out.end = end.format("%Y-%m-%d").to_string();
    out.basis = basis;
    out.ok = true;
    out
}

pub fn tui_chart_header(total: f64, vmax: f64, n: i64, fc: &Forecast, width: i64) -> String {
    let width = width.max(0) as usize;
    let win = if fc.window > 0 { fc.window } else { 7 };
    let hor = if fc.horizon > 0 { fc.horizon } else { 7 };
    let legacy = format!(
        "total {}  peak {}  days {}",
        fmt_compact(total),
        fmt_compact(vmax),
        n
    );
    let text = if !fc.ok {
        legacy
    } else if width >= 50 {
        format!(
            "total {}  {}d avg {}  next {}d ~{}",
            fmt_compact(total),
            win,
            fmt_compact(fc.avg),
            hor,
            fmt_compact(fc.projected)
        )
    } else if width >= 30 {
        format!(
            "total {}  next {}d ~{}",
            fmt_compact(total),
            hor,
            fmt_compact(fc.projected)
        )
    } else {
        legacy
    };
    tui_fit(&text, width, "…")
}

#[derive(Clone, Debug, Default)]
pub struct InsightRow {
    pub title: String,
    pub value: String,
    pub detail: String,
}

pub fn tui_insight_rows(stats: &Value) -> Vec<InsightRow> {
    let mut rows = Vec::new();
    if !stats.is_object() {
        return rows;
    }
    let split = tui_token_split(stats);
    if split.has_recovered {
        rows.push(InsightRow {
            title: "Recovered history".to_string(),
            value: fmt_compact(split.recovered.total),
            detail: "metadata only — not in recorded totals".to_string(),
        });
    }
    if let Some(cards) = stats.get("insight_cards").and_then(Value::as_array) {
        for card in cards {
            let Some(card) = card.as_object() else {
                continue;
            };
            let title = card.get("title").filter(|v| !v.is_null());
            let value = card.get("value").filter(|v| !v.is_null());
            let detail = card.get("detail").filter(|v| !v.is_null());
            let any = [title, value, detail]
                .iter()
                .any(|v| v.map(|x| !value_str(x).trim().is_empty()).unwrap_or(false));
            if !any {
                continue;
            }
            rows.push(InsightRow {
                title: title.map(value_str).unwrap_or_default(),
                value: value.map(value_str).unwrap_or_default(),
                detail: detail.map(value_str).unwrap_or_default(),
            });
        }
    } else if let Some(legacy) = stats.get("insights").and_then(Value::as_array) {
        for text in legacy {
            if text.is_null() {
                continue;
            }
            let text = value_str(text).trim().to_string();
            if text.is_empty() {
                continue;
            }
            rows.push(InsightRow {
                title: String::new(),
                value: String::new(),
                detail: text,
            });
        }
    }
    rows.truncate(12);
    rows
}

fn value_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Screen buffer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Col {
    Def,
    Idx(u8),
    Black,
    White,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct St {
    pub fg: Col,
    pub bg: Col,
    pub bold: bool,
}

impl St {
    pub const fn new(fg: Col, bg: Col, bold: bool) -> Self {
        St { fg, bg, bold }
    }
    pub fn bold(self) -> Self {
        St { bold: true, ..self }
    }
}

fn crossterm_color(c: Col) -> Color {
    match c {
        Col::Def => Color::Reset,
        Col::Idx(i) => Color::AnsiValue(i),
        Col::Black => Color::Black,
        Col::White => Color::White,
        Col::Red => Color::Red,
        Col::Green => Color::Green,
        Col::Yellow => Color::Yellow,
        Col::Blue => Color::Blue,
        Col::Magenta => Color::Magenta,
        Col::Cyan => Color::Cyan,
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Cell {
    ch: char,
    style: St,
}

pub struct Screen {
    pub w: i64,
    pub h: i64,
    cells: Vec<Cell>,
    previous: Vec<Cell>,
}

impl Screen {
    pub fn new(w: i64, h: i64) -> Self {
        let blank = Cell {
            ch: ' ',
            style: St::new(Col::Def, Col::Def, false),
        };
        let cells = vec![blank; (w.max(0) * h.max(0)) as usize];
        Screen {
            w,
            h,
            previous: cells.clone(),
            cells,
        }
    }

    pub fn clear(&mut self) {
        let blank = Cell {
            ch: ' ',
            style: St::new(Col::Def, Col::Def, false),
        };
        self.cells.fill(blank);
    }

    pub fn put(&mut self, y: i64, x: i64, text: &str, style: St) {
        if y < 0 || y >= self.h || self.w <= 0 {
            return;
        }
        let max_x = if y == self.h - 1 { self.w - 1 } else { self.w };
        let mut cx = x;
        for ch in text.chars() {
            if cx >= max_x {
                break;
            }
            if cx >= 0 {
                let idx = (y * self.w + cx) as usize;
                if let Some(cell) = self.cells.get_mut(idx) {
                    cell.ch = ch;
                    cell.style = style;
                }
            }
            cx += 1;
        }
    }

    pub fn fill(&mut self, y: i64, x: i64, hh: i64, ww: i64, style: St) {
        if hh <= 0 || ww <= 0 {
            return;
        }
        for i in 0..hh {
            self.put(y + i, x, &" ".repeat(ww as usize), style);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn box_(
        &mut self,
        y: i64,
        x: i64,
        hh: i64,
        ww: i64,
        title: &str,
        border: St,
        title_style: St,
    ) {
        if hh < 2 || ww < 2 {
            return;
        }
        let g = glyphs();
        self.put(
            y,
            x,
            &format!("{}{}{}", g.tl, g.h.repeat((ww - 2).max(0) as usize), g.tr),
            border,
        );
        self.put(
            y + hh - 1,
            x,
            &format!("{}{}{}", g.bl, g.h.repeat((ww - 2).max(0) as usize), g.br),
            border,
        );
        for i in 1..hh - 1 {
            self.put(y + i, x, g.v, border);
            self.put(y + i, x + ww - 1, g.v, border);
        }
        if !title.is_empty() && ww > 6 {
            let t = format!(" {} ", tui_fit(title, (ww - 6) as usize, g.ell));
            let tx = x + std::cmp::max(2, (ww - t.chars().count() as i64) / 2);
            self.put(y, tx, &t, title_style);
        }
    }

    pub fn flush(&mut self) -> std::io::Result<()> {
        let mut out = stdout().lock();
        let mut last_style: Option<St> = None;
        let mut cursor: Option<(i64, i64)> = None;
        for y in 0..self.h {
            for x in 0..self.w {
                let index = (y * self.w + x) as usize;
                let cell = self.cells[index];
                if self.previous.get(index) == Some(&cell) {
                    continue;
                }
                if cursor != Some((x - 1, y)) {
                    queue!(out, MoveTo(x as u16, y as u16))?;
                    last_style = None;
                }
                if last_style != Some(cell.style) {
                    let style = cell.style;
                    queue!(
                        out,
                        SetForegroundColor(crossterm_color(style.fg)),
                        SetBackgroundColor(crossterm_color(style.bg)),
                        SetAttribute(if style.bold {
                            crossterm::style::Attribute::Bold
                        } else {
                            crossterm::style::Attribute::NormalIntensity
                        })
                    )?;
                    last_style = Some(style);
                }
                queue!(out, Print(cell.ch))?;
                cursor = Some((x, y));
            }
        }
        out.flush()?;
        self.previous.clone_from(&self.cells);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Glyphs / palette
// ---------------------------------------------------------------------------

pub struct Glyphs {
    pub tl: &'static str,
    pub tr: &'static str,
    pub bl: &'static str,
    pub br: &'static str,
    pub h: &'static str,
    pub v: &'static str,
    pub bar: &'static str,
    pub dot: &'static str,
    pub arrow: &'static str,
    pub ell: &'static str,
    pub mid: &'static str,
    pub spark: [&'static str; 9],
    pub heat: [&'static str; 4],
    pub spin: [&'static str; 4],
}

fn ascii_glyphs() -> bool {
    if std::env::var_os("OCD_ASCII").is_some() {
        return true;
    }
    let loc = std::env::var("LC_ALL")
        .or_else(|_| std::env::var("LC_CTYPE"))
        .or_else(|_| std::env::var("LANG"))
        .unwrap_or_default()
        .to_lowercase();
    !loc.is_empty() && !loc.contains("utf")
}

pub fn glyphs() -> &'static Glyphs {
    static U: Glyphs = Glyphs {
        tl: "╭",
        tr: "╮",
        bl: "╰",
        br: "╯",
        h: "─",
        v: "│",
        bar: "█",
        dot: "●",
        arrow: "▶",
        ell: "…",
        mid: "·",
        spark: [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"],
        heat: ["░", "▒", "▓", "█"],
        spin: ["◐", "◓", "◑", "◒"],
    };
    static A: Glyphs = Glyphs {
        tl: "+",
        tr: "+",
        bl: "+",
        br: "+",
        h: "-",
        v: "|",
        bar: "#",
        dot: "*",
        arrow: ">",
        ell: "..",
        mid: "|",
        spark: [" ", ".", ":", "-", "=", "+", "*", "#", "#"],
        heat: [".", ":", "+", "#"],
        spin: ["|", "/", "-", "\\"],
    };
    if ascii_glyphs() {
        &A
    } else {
        &U
    }
}

#[derive(Clone, Copy)]
pub struct Palette {
    pub hdr: St,
    pub hdr_dim: St,
    pub acc: St,
    pub acc2: St,
    pub good: St,
    pub warn: St,
    pub bad: St,
    pub mag: St,
    pub dim: St,
    pub muted: St,
    pub border: St,
    pub value: St,
    pub sel: St,
    pub tab: St,
    pub heat: [St; 5],
}

impl Palette {
    pub fn key(&self, key: &str) -> St {
        match key {
            "acc" => self.acc,
            "acc2" => self.acc2,
            "good" => self.good,
            "warn" => self.warn,
            "bad" => self.bad,
            "mag" => self.mag,
            "value" => self.value,
            _ => self.dim,
        }
    }
}

pub fn palette() -> Palette {
    if ascii_glyphs() || std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false) {
        return Palette {
            hdr: St::new(Col::White, Col::Blue, false),
            hdr_dim: St::new(Col::Cyan, Col::Blue, false),
            acc: St::new(Col::Cyan, Col::Def, false),
            acc2: St::new(Col::Green, Col::Def, false),
            good: St::new(Col::Green, Col::Def, false),
            warn: St::new(Col::Yellow, Col::Def, false),
            bad: St::new(Col::Red, Col::Def, false),
            mag: St::new(Col::Magenta, Col::Def, false),
            dim: St::new(Col::White, Col::Def, false),
            muted: St::new(Col::White, Col::Def, false),
            border: St::new(Col::Blue, Col::Def, false),
            value: St::new(Col::White, Col::Def, false),
            sel: St::new(Col::Black, Col::Cyan, false),
            tab: St::new(Col::Black, Col::Cyan, false),
            heat: [
                St::new(Col::Blue, Col::Def, false),
                St::new(Col::Cyan, Col::Def, false),
                St::new(Col::Green, Col::Def, false),
                St::new(Col::Yellow, Col::Def, false),
                St::new(Col::Magenta, Col::Def, false),
            ],
        };
    }
    Palette {
        hdr: St::new(Col::Idx(231), Col::Idx(17), false),
        hdr_dim: St::new(Col::Idx(146), Col::Idx(17), false),
        acc: St::new(Col::Idx(51), Col::Def, false),
        acc2: St::new(Col::Idx(44), Col::Def, false),
        good: St::new(Col::Idx(48), Col::Def, false),
        warn: St::new(Col::Idx(214), Col::Def, false),
        bad: St::new(Col::Idx(203), Col::Def, false),
        mag: St::new(Col::Idx(213), Col::Def, false),
        dim: St::new(Col::Idx(245), Col::Def, false),
        muted: St::new(Col::Idx(240), Col::Def, false),
        border: St::new(Col::Idx(60), Col::Def, false),
        value: St::new(Col::Idx(231), Col::Def, false),
        sel: St::new(Col::Idx(231), Col::Idx(24), false),
        tab: St::new(Col::Idx(16), Col::Idx(51), false),
        heat: [
            St::new(Col::Idx(236), Col::Def, false),
            St::new(Col::Idx(24), Col::Def, false),
            St::new(Col::Idx(31), Col::Def, false),
            St::new(Col::Idx(45), Col::Def, false),
            St::new(Col::Idx(51), Col::Def, false),
        ],
    }
}

// ---------------------------------------------------------------------------
// Responsive layout
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Layout {
    pub mode: &'static str,
    pub cards: Vec<(i64, i64, i64, i64)>,
    pub chart: Option<(i64, i64, i64, i64)>,
    pub models: Option<(i64, i64, i64, i64)>,
    pub sessions: Option<(i64, i64, i64, i64)>,
    pub records: Option<(i64, i64, i64, i64)>,
    pub card_h: i64,
}

impl Default for Layout {
    fn default() -> Self {
        Layout {
            mode: "compact",
            cards: Vec::new(),
            chart: None,
            models: None,
            sessions: None,
            records: None,
            card_h: 5,
        }
    }
}

pub fn tui_layout(w: i64, h: i64) -> Layout {
    let mut layout = Layout::default();
    if w < 60 || h < 20 {
        return layout;
    }
    let content_x = 1;
    let content_w = w - 2;
    let content_bottom = h - 3;
    let mut y = 3;
    if content_bottom < y + 6 {
        return layout;
    }

    let (mode, card_h, n_cards): (&'static str, i64, i64) = if w >= 110 && h >= 30 {
        ("wide", 6, 5)
    } else if w >= 84 && h >= 26 {
        ("medium", 6, 4)
    } else {
        ("narrow", 4, if h >= 28 { 4 } else { 2 })
    };
    layout.mode = mode;
    layout.card_h = card_h;

    let rows = if mode == "narrow" && n_cards == 4 {
        2
    } else {
        1
    };
    let per_row = if rows != 0 { n_cards / rows } else { n_cards };
    let gap = 1;
    let card_w = (content_w - gap * (per_row - 1)) / per_row;
    let rest = content_w - (card_w * per_row + gap * (per_row - 1));
    for r in 0..rows {
        let yy = y + r * (card_h + 1);
        if yy + card_h - 1 > content_bottom {
            break;
        }
        for c in 0..per_row {
            let cw = card_w + if c == per_row - 1 { rest } else { 0 };
            layout
                .cards
                .push((yy, content_x + c * (card_w + gap), card_h, cw));
        }
    }
    if let Some(last) = layout.cards.last() {
        y = last.0 + last.2;
    }

    let mut avail = content_bottom - y + 1;
    if avail < 4 {
        return layout;
    }

    let side_by_side = |yy: i64, hh: i64, total_w: i64, frac: f64| {
        let mut left_w = std::cmp::max(10, (total_w as f64 * frac) as i64);
        if total_w - left_w - 1 < 12 {
            left_w = std::cmp::max(10, total_w - 13);
        }
        let right_w = total_w - left_w - 1;
        (
            (yy, content_x, hh, left_w),
            (yy, content_x + left_w + 1, hh, right_w),
        )
    };

    if (mode == "wide" || mode == "medium") && avail >= 16 {
        y += 1;
        avail -= 1;
    }
    if mode == "wide" {
        let mut mid_h = ((avail * 45) / 100).clamp(7, 14);
        if avail - mid_h - 1 < 3 {
            mid_h = std::cmp::max(5, avail - 4);
        }
        let (chart, models) = side_by_side(y, mid_h, content_w, 0.58);
        layout.chart = Some(chart);
        layout.models = Some(models);
        y += mid_h + 1;
        let bottom_h = content_bottom - y + 1;
        if bottom_h >= 4 {
            let (sess, rec) = side_by_side(y, bottom_h, content_w, 0.56);
            layout.sessions = Some(sess);
            layout.records = Some(rec);
        } else if bottom_h >= 2 {
            layout.sessions = Some((y, content_x, bottom_h, content_w));
        }
    } else if mode == "medium" {
        let mid_h = ((avail * 45) / 100).clamp(6, 12);
        let (chart, models) = side_by_side(y, mid_h, content_w, 0.55);
        layout.chart = Some(chart);
        layout.models = Some(models);
        y += mid_h + 1;
        let bottom_h = content_bottom - y + 1;
        if bottom_h >= 4 {
            layout.sessions = Some((y, content_x, bottom_h, content_w));
        }
    } else if avail >= 15 {
        let budget = avail - 7;
        let chart_h = ((budget * 55) / 100).clamp(4, 8);
        let models_h = (budget - chart_h).clamp(4, 7);
        let sessions_h = avail - chart_h - models_h - 2;
        layout.chart = Some((y, content_x, chart_h, content_w));
        layout.models = Some((y + chart_h + 1, content_x, models_h, content_w));
        layout.sessions = Some((y + chart_h + models_h + 2, content_x, sessions_h, content_w));
    } else {
        let chart_h = (avail / 3).clamp(4, 6);
        let sessions_h = avail - chart_h - 1;
        layout.chart = Some((y, content_x, chart_h, content_w));
        if sessions_h >= 4 {
            layout.sessions = Some((y + chart_h + 1, content_x, sessions_h, content_w));
        }
    }
    layout
}

// ---------------------------------------------------------------------------
// Cards data
// ---------------------------------------------------------------------------

struct Card {
    title: String,
    value: String,
    value_key: &'static str,
    bar: Vec<(&'static str, f64)>,
    details: Vec<(String, String)>,
    subvalue: Option<String>,
    subvalue_key: &'static str,
}

fn card(title: &str, value: String, key: &'static str) -> Card {
    Card {
        title: title.to_string(),
        value,
        value_key: key,
        bar: Vec::new(),
        details: Vec::new(),
        subvalue: None,
        subvalue_key: "warn",
    }
}

fn details(pairs: &[(&str, String)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// TUI state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    H,
    T,
    K,
    D,
    Blank,
}

pub struct Modal {
    pub kind: &'static str,
    pub title: String,
    pub lines: Vec<(LineKind, String)>,
    pub scroll: usize,
    pub sel: usize,
}

impl Modal {
    fn new(kind: &'static str, title: &str) -> Self {
        Modal {
            kind,
            title: title.to_string(),
            lines: Vec::new(),
            scroll: 0,
            sel: 0,
        }
    }
    fn line(&mut self, kind: LineKind, text: impl Into<String>) {
        self.lines.push((kind, text.into()));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    Quit,
    Refresh,
    Range,
    Search,
    Insights,
    Help,
    Harness,
    ServerTab,
    OpenWeb,
    Tab(usize),
    Row(usize),
    ModalClose,
    HarnessToggle(usize),
    ServerStart,
    ServerStop,
    ServerRestart,
    ServerAuto,
    PortDec,
    PortInc,
    PortEdit,
}

#[derive(Clone, Copy, Debug)]
pub struct Hotspot {
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
    pub act: Act,
}

impl Hotspot {
    fn contains(&self, x: i64, y: i64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

struct HarnessLoad {
    index: usize,
    generation: u64,
    result: Result<Arc<Value>, String>,
}

fn load_harness(index: usize, cfg: &Config, caches: &Caches) -> Result<Arc<Value>, String> {
    match index {
        0 => cached_local_stats(cfg, caches),
        1 => {
            let worktrees = db_worktrees(&cfg.db);
            cached_router_stats(cfg, caches, &worktrees)
        }
        2 => {
            let worktrees = db_worktrees(&cfg.db);
            cached_cline_stats(cfg, caches, &worktrees)
        }
        _ => Err("unknown harness".to_string()),
    }
}

pub struct Tui {
    cfg: Config,
    caches: Caches,
    app: Option<Arc<App>>,
    url: Option<String>,
    server_handle: Option<std::thread::JoinHandle<()>>,
    auto_start: bool,
    port_edit: Option<String>,
    hot: Vec<Hotspot>,
    last_click: Option<(Instant, Act)>,
    last_click_at: Instant,
    tab: usize,
    s: Option<Arc<Value>>,
    r: Option<Arc<Value>>,
    c: Option<Arc<Value>>,
    msg: String,
    status: String,
    status_at: Instant,
    status_seen: String,
    last: Instant,
    sel: [usize; 5],
    modal: Option<Modal>,
    filter: String,
    search: Option<String>,
    range_idx: usize,
    loading: bool,
    spinner: usize,
    visible: Visibility,
    mode: String,
    pal: Palette,
    data_tx: mpsc::Sender<HarnessLoad>,
    data_rx: mpsc::Receiver<HarnessLoad>,
    pending: HashSet<usize>,
    load_generation: u64,
}

fn load_server_prefs(prefs: &HashMap<String, Value>) -> (bool, Option<u16>) {
    let auto = prefs.get("server_auto").map(truthy).unwrap_or(true);
    let port = prefs
        .get("server_port")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0);
    (auto, port)
}

fn load_visibility(prefs: &HashMap<String, Value>) -> Visibility {
    match prefs.get("harness_visibility") {
        Some(v) => tui_initial_visibility(Some(v)),
        None => tui_initial_visibility(None),
    }
}

impl Tui {
    fn new(cfg: Config) -> Self {
        let prefs = if cfg.db.exists() {
            ledger_get_prefs(&cfg.db)
        } else {
            HashMap::new()
        };
        let visible = load_visibility(&prefs);
        let (auto_start, port_pref) = load_server_prefs(&prefs);
        let mut cfg = cfg;
        // A port chosen in the TUI wins unless the user passed a non-default one.
        if cfg.port == 8765 {
            if let Some(p) = port_pref {
                cfg.port = p;
            }
        }
        let (data_tx, data_rx) = mpsc::channel();
        Tui {
            cfg,
            caches: Caches::new(),
            app: None,
            url: None,
            server_handle: None,
            auto_start,
            port_edit: None,
            hot: Vec::new(),
            last_click: None,
            last_click_at: Instant::now(),
            tab: 0,
            s: None,
            r: None,
            c: None,
            msg: String::new(),
            status: String::new(),
            status_at: Instant::now(),
            status_seen: String::new(),
            last: Instant::now(),
            sel: [0; 5],
            modal: None,
            filter: String::new(),
            search: None,
            range_idx: 1,
            loading: true,
            spinner: 0,
            visible,
            mode: "compact".to_string(),
            pal: palette(),
            data_tx,
            data_rx,
            pending: HashSet::new(),
            load_generation: 0,
        }
    }

    fn server_running(&self) -> bool {
        self.app.is_some()
    }

    /// Set a transient status message. It fades back to the "updated" stamp
    /// after a few seconds so the footer always shows fresh state.
    fn set_status(&mut self, text: impl Into<String>) {
        let text = text.into();
        if text != self.status {
            self.status_at = Instant::now();
        }
        self.status = text;
    }

    /// Clear a status message once its display window has elapsed.
    fn expire_status(&mut self) {
        if !self.status.is_empty()
            && self.status == self.status_seen
            && self.status_at.elapsed() > Duration::from_secs(4)
        {
            self.status.clear();
        }
        self.status_seen = self.status.clone();
    }

    fn save_server_prefs(&self) {
        let auto = Value::Bool(self.auto_start);
        let port = Value::Number(self.cfg.port.into());
        let _ = ledger_set_prefs(
            &self.cfg.db,
            &[("server_auto", &auto), ("server_port", &port)],
        );
    }

    fn start_server(&mut self, walk: usize) {
        if self.app.is_some() {
            self.set_status("server is already running".to_string());
            return;
        }
        match server::launch(
            self.cfg.clone(),
            self.caches.clone(),
            self.cfg.port,
            walk,
            true,
            true,
            0,
        ) {
            Ok((app, handle)) => {
                self.url = app.url.lock().unwrap().clone();
                // The server may have walked to a nearby port; track the real one.
                if let Some(url) = &self.url {
                    if let Some(p) = url.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) {
                        self.cfg.port = p;
                        self.save_server_prefs();
                    }
                }
                self.app = Some(app);
                self.server_handle = Some(handle);
                self.set_status(format!(
                    "server started at {}",
                    self.url.clone().unwrap_or_default()
                ));
            }
            Err(e) => {
                self.set_status(format!(
                    "could not start server on port {}: {e}",
                    self.cfg.port
                ));
            }
        }
    }

    fn stop_server(&mut self) {
        if self.app.is_none() {
            self.set_status("server is not running".to_string());
            return;
        }
        if let Some(app) = self.app.take() {
            app.keep_alive
                .store(false, std::sync::atomic::Ordering::SeqCst);
            app.shutdown();
        }
        if let Some(handle) = self.server_handle.take() {
            let _ = handle.join();
        }
        self.url = None;
        self.set_status("server stopped".to_string());
    }

    fn restart_server(&mut self) {
        self.stop_server();
        self.start_server(0);
        if self.app.is_some() {
            self.set_status(format!(
                "server restarted at {}",
                self.url.clone().unwrap_or_default()
            ));
        }
    }

    fn set_port(&mut self, port: u16) {
        if port == 0 {
            self.set_status("port must be between 1 and 65535".to_string());
            return;
        }
        if port == self.cfg.port {
            return;
        }
        let was_running = self.server_running();
        if was_running {
            self.stop_server();
        }
        self.cfg.port = port;
        self.save_server_prefs();
        if was_running {
            self.start_server(0);
        }
        self.set_status(if was_running {
            format!("port changed to {port} · server restarted")
        } else {
            format!("port changed to {port}")
        });
    }

    fn toggle_auto_start(&mut self) {
        self.auto_start = !self.auto_start;
        self.save_server_prefs();
        self.set_status(format!(
            "server auto-start {}",
            if self.auto_start {
                "enabled"
            } else {
                "disabled"
            }
        ));
    }

    fn ensure_visible_tab(&mut self) {
        let order = tui_tab_order(&self.visible);
        if !order.contains(&self.tab) {
            self.tab = order[0];
        }
    }

    fn save_visibility(&self) {
        let v = serde_json::json!({
            "opencode": self.visible.opencode,
            "router": self.visible.router,
            "cline": self.visible.cline,
        });
        let _ = ledger_set_pref(&self.cfg.db, "harness_visibility", &v);
    }

    fn toggle_harness(&mut self, idx: usize) {
        if idx >= TUI_HARNESS_KEYS.len() {
            return;
        }
        let key = TUI_HARNESS_KEYS[idx];
        let shown = self.visible.count();
        if self.visible.get(key) && shown <= 1 {
            self.set_status("keep one harness visible".to_string());
            return;
        }
        let now = !self.visible.get(key);
        self.visible.set(key, now);
        self.save_visibility();
        self.ensure_visible_tab();
        if now {
            self.start_load(idx);
        }
        self.set_status(format!(
            "{} {} (saved)",
            TUI_HARNESS_NAMES[idx],
            if now { "shown" } else { "hidden" }
        ));
    }

    fn payload(&self, tab: usize) -> Option<&Arc<Value>> {
        match tab {
            0 => self.s.as_ref(),
            1 => self.r.as_ref(),
            2 => self.c.as_ref(),
            _ => None,
        }
    }

    fn days(&self) -> i64 {
        TUI_RANGES[self.range_idx].1
    }

    fn range_label(&self) -> &'static str {
        TUI_RANGES[self.range_idx].0
    }

    fn start_load(&mut self, index: usize) {
        if !self.pending.insert(index) {
            return;
        }
        self.loading = true;
        let cfg = self.cfg.clone();
        let caches = self.caches.clone();
        let tx = self.data_tx.clone();
        let generation = self.load_generation;
        std::thread::spawn(move || {
            let result = load_harness(index, &cfg, &caches);
            let _ = tx.send(HarnessLoad {
                index,
                generation,
                result,
            });
        });
    }

    fn poll_data(&mut self) {
        let mut received = false;
        while let Ok(loaded) = self.data_rx.try_recv() {
            if loaded.generation != self.load_generation {
                continue;
            }
            self.pending.remove(&loaded.index);
            received = true;
            match (loaded.index, loaded.result) {
                (0, Ok(value)) => self.s = Some(value),
                (0, Err(error)) => {
                    self.s = None;
                    self.set_status(format!("OpenCode error: {error}"));
                }
                (1, Ok(value)) => self.r = Some(value),
                (1, Err(_)) => self.r = None,
                (2, Ok(value)) => self.c = Some(value),
                (2, Err(_)) => self.c = None,
                _ => {}
            }
        }
        if received && self.pending.is_empty() {
            self.loading = false;
            self.last = Instant::now();
            self.msg = format!("updated {}", Local::now().format("%H:%M:%S"));
        }
    }

    fn load_data(&mut self) {
        self.status.clear();
        let sync_harness = if self.visible.get("opencode") {
            0
        } else {
            TUI_HARNESS_KEYS
                .iter()
                .position(|k| self.visible.get(k))
                .unwrap_or(0)
        };
        for (index, key) in TUI_HARNESS_KEYS.iter().enumerate() {
            if !self.visible.get(key) {
                continue;
            }
            if index == sync_harness {
                let cfg = self.cfg.clone();
                let caches = self.caches.clone();
                let result = load_harness(index, &cfg, &caches);
                match (index, result) {
                    (0, Ok(value)) => self.s = Some(value),
                    (0, Err(error)) => {
                        self.s = None;
                        self.set_status(format!("OpenCode error: {error}"));
                    }
                    (1, Ok(value)) => self.r = Some(value),
                    (1, Err(_)) => self.r = None,
                    (2, Ok(value)) => self.c = Some(value),
                    (2, Err(_)) => self.c = None,
                    _ => {}
                }
            } else {
                self.start_load(index);
            }
        }
        if self.pending.is_empty() {
            self.loading = false;
            self.last = Instant::now();
            self.msg = format!("updated {}", Local::now().format("%H:%M:%S"));
        }
    }

    fn refresh(&mut self) {
        self.spinner = (self.spinner + 1) % 4;
        self.load_generation += 1;
        self.pending.clear();
        self.caches.clear();
        self.status.clear();
        for (index, key) in TUI_HARNESS_KEYS.iter().enumerate() {
            if self.visible.get(key) {
                self.start_load(index);
            }
        }
        if self.pending.is_empty() {
            self.loading = false;
            self.last = Instant::now();
        }
    }
    fn build_cards(&self, tab: usize) -> Vec<Card> {
        let days = self.days();
        let ell = glyphs().ell;
        let no_data = |title: &str| -> Vec<Card> {
            let mut c = card(title, "no data".to_string(), "warn");
            let hint = if self.msg.is_empty() {
                "waiting…".to_string()
            } else {
                self.msg.clone()
            };
            c.details = details(&[("hint", hint)]);
            vec![c]
        };
        if tab == 0 {
            let Some(s) = &self.s else {
                return no_data("OpenCode");
            };
            let p = tui_period_totals(s, days);
            let split = tui_token_split(s);
            let rec = split.recorded;
            let (tok_total, bar, det) = if days != 0 {
                (
                    p.tokens_total,
                    vec![
                        ("acc", p.ti),
                        ("acc2", p.to),
                        ("mag", p.tr),
                        ("warn", p.cache),
                    ],
                    details(&[
                        ("input", fmt_compact(p.ti)),
                        ("output", fmt_compact(p.to)),
                        ("reasoning", fmt_compact(p.tr)),
                        ("cache", fmt_compact(p.cache)),
                    ]),
                )
            } else {
                (
                    rec.total,
                    vec![
                        ("acc", rec.input),
                        ("acc2", rec.output),
                        ("mag", rec.reasoning),
                        ("warn", rec.cache),
                    ],
                    details(&[
                        ("input", fmt_compact(rec.input)),
                        ("output", fmt_compact(rec.output)),
                        ("reasoning", fmt_compact(rec.reasoning)),
                        ("cache", fmt_compact(rec.cache)),
                    ]),
                )
            };
            let mut tokens_card = card("Tokens · recorded", fmt_compact(tok_total), "acc");
            tokens_card.bar = bar;
            tokens_card.details = det;
            if split.has_recovered {
                tokens_card.subvalue = Some(format!("rec {}", fmt_compact(split.recovered.total)));
            }
            let rec_json = s.get("records").cloned().unwrap_or(Value::Null);
            let streaks = rec_json.get("streaks").cloned().unwrap_or(Value::Null);
            let big = rec_json.get("biggest_day").cloned().unwrap_or(Value::Null);
            let free_n = tui_free_model_count(s.get("models").unwrap_or(&Value::Null), 7);
            let today = tui_today_totals(s);
            let mut today_card = card("Today (recorded)", fmt_compact(today.tokens_total), "mag");
            today_card.details = details(&[
                ("7d", fmt_compact(tui_period_totals(s, 7).tokens_total)),
                ("30d", fmt_compact(tui_period_totals(s, 30).tokens_total)),
                ("sessions", today.sessions.to_string()),
            ]);
            let mut sessions_card = card("Sessions", p.sessions.to_string(), "value");
            sessions_card.details = details(&[
                ("messages", p.messages.to_string()),
                (
                    "avg / session",
                    fmt_compact(if p.sessions != 0 {
                        p.tokens_total / p.sessions as f64
                    } else {
                        0.0
                    }),
                ),
                (
                    "streak",
                    format!("{}d", get_num_obj(&streaks, "current") as i64),
                ),
            ]);
            let mut cost_card = card("Cost", tui_fmt_cost(p.cost), "good");
            cost_card.details = details(&[
                ("cache rate", format!("{:.1}%", cache_rate(p.ti, p.cache))),
                ("free models", free_n.to_string()),
                (
                    "cost / 1M tok",
                    tui_fmt_cost(if p.tokens_total != 0.0 {
                        p.cost / (p.tokens_total / 1e6)
                    } else {
                        0.0
                    }),
                ),
            ]);
            let mut activity_card = card(
                "Activity",
                format!("{}d", get_num_obj(&streaks, "current") as i64),
                "mag",
            );
            activity_card.details = details(&[
                (
                    "longest",
                    format!("{}d", get_num_obj(&streaks, "longest") as i64),
                ),
                (
                    "best day",
                    big.get("date")
                        .and_then(Value::as_str)
                        .unwrap_or("—")
                        .to_string(),
                ),
                ("best day tokens", fmt_compact(get_num_obj(&big, "total"))),
            ]);
            return vec![
                today_card,
                tokens_card,
                sessions_card,
                cost_card,
                activity_card,
            ];
        }
        if tab == 1 {
            let Some(r) = &self.r else {
                return no_data("Codex");
            };
            let p = tui_period_totals(r, days);
            let top = r
                .get("models")
                .and_then(Value::as_array)
                .and_then(|a| a.first());
            let today = tui_today_totals(r);
            let mut today_card = card("Today", fmt_compact(today.tokens_total), "mag");
            today_card.details = details(&[
                ("7d", fmt_compact(tui_period_totals(r, 7).tokens_total)),
                ("30d", fmt_compact(tui_period_totals(r, 30).tokens_total)),
                ("requests", today.messages.to_string()),
            ]);
            let mut req_card = card("Requests", p.messages.to_string(), "acc");
            req_card.details = details(&[
                ("ok", p.ok.to_string()),
                ("errors", p.err.to_string()),
                ("429s", p.err429.to_string()),
            ]);
            let mut tok_card = card("Tokens", fmt_compact(p.tokens_total), "value");
            tok_card.bar = vec![("acc", p.ti), ("acc2", p.to)];
            tok_card.details = details(&[
                ("input incl cache", fmt_compact(p.ti)),
                ("output", fmt_compact(p.to)),
                ("cache", fmt_compact(p.cache)),
            ]);
            let err_key = if p.err != 0 { "bad" } else { "good" };
            let mut err_card = card("Errors", p.err.to_string(), err_key);
            err_card.details = details(&[
                ("429 rate-limit", p.err429.to_string()),
                (
                    "unmetered",
                    r.get("totals")
                        .map(|t| get_num_obj(t, "unmetered") as i64)
                        .unwrap_or(0)
                        .to_string(),
                ),
                (
                    "models",
                    r.get("models")
                        .and_then(Value::as_array)
                        .map(|a| a.len())
                        .unwrap_or(0)
                        .to_string(),
                ),
            ]);
            let mut whatif_card = card("What-if cost", tui_fmt_cost(p.what_if), "good");
            let top_name = top
                .and_then(|t| t.get(0))
                .and_then(Value::as_str)
                .unwrap_or("—");
            whatif_card.details = details(&[
                ("requests", p.messages.to_string()),
                ("top model", tui_fit(&router_short(top_name), 18, ell)),
                (
                    "avg / req",
                    fmt_compact(if p.messages != 0 {
                        p.tokens_total / p.messages as f64
                    } else {
                        0.0
                    }),
                ),
            ]);
            return vec![today_card, req_card, tok_card, err_card, whatif_card];
        }
        let Some(c) = &self.c else {
            return no_data("Cline");
        };
        let p = tui_period_totals(c, days);
        let today = tui_today_totals(c);
        let mut today_card = card("Today", fmt_compact(today.tokens_total), "mag");
        today_card.details = details(&[
            ("7d", fmt_compact(tui_period_totals(c, 7).tokens_total)),
            ("30d", fmt_compact(tui_period_totals(c, 30).tokens_total)),
            ("messages", today.messages.to_string()),
        ]);
        let mut req_card = card("Requests", p.messages.to_string(), "acc");
        req_card.details = details(&[
            ("ok", p.ok.to_string()),
            ("errors", p.err.to_string()),
            (
                "models",
                c.get("models")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0)
                    .to_string(),
            ),
        ]);
        let mut sess_card = card("Sessions", p.sessions.to_string(), "value");
        sess_card.details = details(&[
            ("messages", p.messages.to_string()),
            (
                "avg / session",
                fmt_compact(if p.sessions != 0 {
                    p.tokens_total / p.sessions as f64
                } else {
                    0.0
                }),
            ),
            (
                "providers",
                c.get("providers")
                    .and_then(Value::as_array)
                    .map(|a| a.len())
                    .unwrap_or(0)
                    .to_string(),
            ),
        ]);
        let mut tok_card = card("Tokens", fmt_compact(p.tokens_total), "acc2");
        tok_card.bar = vec![("acc", p.ti), ("acc2", p.to), ("warn", p.cache)];
        tok_card.details = details(&[
            ("input", fmt_compact(p.ti)),
            ("output", fmt_compact(p.to)),
            ("cache", fmt_compact(p.cache)),
        ]);
        let mut cache_card = card("Cache", fmt_compact(p.cache), "warn");
        cache_card.details = details(&[
            ("cache rate", format!("{:.1}%", cache_rate(p.ti, p.cache))),
            (
                "cache / req",
                fmt_compact(if p.messages != 0 {
                    p.cache / p.messages as f64
                } else {
                    0.0
                }),
            ),
        ]);
        vec![today_card, req_card, sess_card, tok_card, cache_card]
    }

    fn filtered_rows(&self, tab: usize) -> Vec<Value> {
        let q = &self.filter;
        match tab {
            0 => {
                let rows = self
                    .s
                    .as_ref()
                    .and_then(|s| s.get("sessions"))
                    .cloned()
                    .unwrap_or(Value::Null);
                tui_filter_sessions(&rows, q, &["title", "model", "agent", "worktree"])
            }
            1 => {
                let rows = self
                    .r
                    .as_ref()
                    .and_then(|r| r.get("requests"))
                    .cloned()
                    .unwrap_or(Value::Null);
                tui_filter_sessions(&rows, q, &["model", "provider", "at", "status"])
            }
            2 => {
                let rows = self
                    .c
                    .as_ref()
                    .and_then(|c| c.get("sessions"))
                    .cloned()
                    .unwrap_or(Value::Null);
                tui_filter_sessions(&rows, q, &["title", "model", "provider", "id"])
            }
            _ => Vec::new(),
        }
    }

    fn table_cells(&self, tab: usize, row: &Value) -> Vec<String> {
        let Some(obj) = row.as_object() else {
            return Vec::new();
        };
        match tab {
            0 => vec![
                {
                    let t = get_str(obj, "title");
                    if t.is_empty() {
                        "(untitled)".to_string()
                    } else {
                        t.to_string()
                    }
                },
                {
                    let m = router_short(get_str(obj, "model"));
                    if m.is_empty() {
                        "—".to_string()
                    } else {
                        m
                    }
                },
                fmt_compact(get_num(obj, "tokens_total")),
                (get_num(obj, "msgs") as i64).to_string(),
                tui_fmt_cost(get_num(obj, "cost")),
            ],
            1 => {
                let at = get_str(obj, "at");
                let hhmm = if at.chars().count() >= 19 {
                    at.chars().skip(11).take(8).collect::<String>()
                } else {
                    let n = at.chars().count();
                    at.chars().skip(n.saturating_sub(8)).collect::<String>()
                };
                vec![
                    if hhmm.is_empty() {
                        "—".to_string()
                    } else {
                        hhmm
                    },
                    router_short(get_str(obj, "model")),
                    if truthy(obj.get("ok").unwrap_or(&Value::Null)) {
                        "ok".to_string()
                    } else {
                        (get_num(obj, "status") as i64).to_string()
                    },
                    fmt_compact(get_num(obj, "total")),
                    format!("{:.0}ms", get_num(obj, "ms")),
                ]
            }
            _ => vec![
                {
                    let t = get_str(obj, "title");
                    let id = get_str(obj, "id");
                    if !t.is_empty() {
                        t.to_string()
                    } else if !id.is_empty() {
                        id.to_string()
                    } else {
                        "(session)".to_string()
                    }
                },
                router_short(get_str(obj, "model")),
                fmt_compact(get_num(obj, "tokens_total")),
                (get_num(obj, "msgs") as i64).to_string(),
            ],
        }
    }

    fn ts_label(ms: f64) -> String {
        if ms == 0.0 {
            return "—".to_string();
        }
        Local
            .timestamp_millis_opt(ms as i64)
            .single()
            .map(|dt| dt.format("%b %d %H:%M").to_string())
            .unwrap_or_else(|| "—".to_string())
    }

    fn session_modal(&self, row: &Value) -> Modal {
        let sid = row.get("id").and_then(Value::as_str).unwrap_or("");
        let mut m = Modal::new("session", "Session detail");
        let g = glyphs();
        m.line(
            LineKind::H,
            format!("session {}", sid.chars().take(20).collect::<String>()),
        );
        m.line(
            LineKind::T,
            row.get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("(untitled)"),
        );
        m.line(
            LineKind::D,
            format!(
                "{} {} agent {} {} {}",
                router_short(row.get("model").and_then(Value::as_str).unwrap_or("")),
                g.mid,
                row.get("agent")
                    .and_then(Value::as_str)
                    .unwrap_or("default"),
                g.mid,
                row.get("worktree").and_then(Value::as_str).unwrap_or("—")
            ),
        );
        m.line(
            LineKind::D,
            format!(
                "{} {} {:.1} min {} {} messages",
                Self::ts_label(get_num_obj(row, "time_created")),
                g.mid,
                get_num_obj(row, "duration_min"),
                g.mid,
                get_num_obj(row, "msgs") as i64
            ),
        );
        m.line(
            LineKind::D,
            format!(
                "tokens {}  (in {}, out {}, reason {}, cache {})",
                fmt_compact(get_num_obj(row, "tokens_total")),
                fmt_compact(get_num_obj(row, "tokens_input")),
                fmt_compact(get_num_obj(row, "tokens_output")),
                fmt_compact(get_num_obj(row, "tokens_reasoning")),
                fmt_compact(get_num_obj(row, "tokens_cache"))
            ),
        );
        m.line(
            LineKind::D,
            format!("cost {}", tui_fmt_cost(get_num_obj(row, "cost"))),
        );
        if let Some(files) = self
            .s
            .as_ref()
            .and_then(|s| s.get("session_files"))
            .and_then(|f| f.get(sid))
            .and_then(Value::as_array)
        {
            if !files.is_empty() {
                m.line(LineKind::Blank, "");
                m.line(LineKind::H, "files touched");
                for f in files.iter().take(8) {
                    m.line(LineKind::D, value_str(f));
                }
            }
        }
        m.line(LineKind::Blank, "");
        m.line(LineKind::H, "prompts");
        match connect_ro(&self.cfg.db) {
            Ok(con) => {
                let prompts = session_prompts(&con, sid);
                if prompts.is_empty() {
                    m.line(LineKind::D, "(no prompts recorded for this session)");
                } else {
                    let start = prompts.len().saturating_sub(12);
                    for p in &prompts[start..] {
                        m.line(
                            LineKind::K,
                            Self::ts_label(p.get("t").map(num).unwrap_or(0.0)),
                        );
                        m.line(
                            LineKind::D,
                            p.get("p").and_then(Value::as_str).unwrap_or("").to_string(),
                        );
                    }
                }
            }
            Err(e) => m.line(LineKind::D, format!("(prompts unavailable: {e})")),
        }
        m
    }

    fn request_modal(&self, row: &Value) -> Modal {
        let ok = truthy(row.get("ok").unwrap_or(&Value::Null));
        let g = glyphs();
        let mut m = Modal::new("request", "Request detail");
        m.line(LineKind::H, "request");
        m.line(
            LineKind::T,
            row.get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("—"),
        );
        m.line(
            LineKind::D,
            row.get("at")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("—"),
        );
        m.line(
            LineKind::D,
            format!(
                "provider {} {} status {} ({})",
                row.get("provider")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("—"),
                g.mid,
                get_num_obj(row, "status") as i64,
                if ok { "ok" } else { "error" }
            ),
        );
        m.line(
            LineKind::D,
            format!(
                "tokens {}  (in {}, out {}, cache {})",
                fmt_compact(get_num_obj(row, "total")),
                fmt_compact(get_num_obj(row, "ti")),
                fmt_compact(get_num_obj(row, "to")),
                fmt_compact(get_num_obj(row, "cache"))
            ),
        );
        m.line(
            LineKind::D,
            format!("duration {:.0} ms", get_num_obj(row, "ms")),
        );
        m
    }

    fn cline_modal(&self, row: &Value) -> Modal {
        let g = glyphs();
        let mut m = Modal::new("cline", "Cline session");
        m.line(LineKind::H, "cline session");
        m.line(
            LineKind::T,
            row.get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| row.get("id").and_then(Value::as_str))
                .unwrap_or("(session)"),
        );
        m.line(
            LineKind::D,
            format!(
                "{} {} provider {}",
                router_short(row.get("model").and_then(Value::as_str).unwrap_or("")),
                g.mid,
                row.get("provider")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("cline")
            ),
        );
        m.line(
            LineKind::D,
            format!(
                "{} messages {} tokens {}",
                get_num_obj(row, "msgs") as i64,
                g.mid,
                fmt_compact(get_num_obj(row, "tokens_total"))
            ),
        );
        m.line(
            LineKind::D,
            format!(
                "cache {} {} worktree {}",
                fmt_compact(get_num_obj(row, "tokens_cache")),
                g.mid,
                row.get("worktree")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("—")
            ),
        );
        m.line(LineKind::Blank, "");
        m.line(
            LineKind::D,
            "Cline keeps transcripts in its own app; prompts are not available here.",
        );
        m
    }

    fn help_modal(&self) -> Modal {
        let web = self
            .url
            .clone()
            .unwrap_or_else(|| "unavailable (server off)".to_string());
        let bindings = [
            ("q", "quit the TUI"),
            ("r", "refresh all data (clears caches)"),
            ("o / w", &format!("open the web UI: {web}")),
            (
                "1-9 visible tabs",
                "switch tabs (tab/left/right also cycle)",
            ),
            ("up/down, j/k", "move selection in lists"),
            ("enter", "open the detail modal"),
            ("/ then enter", "filter sessions (esc cancels)"),
            ("t", "cycle range 14d / 30d / 90d / all"),
            ("i", "insights for this tab"),
            ("h", "show/hide harnesses (saved to the ledger)"),
            ("s", "jump to the Server tab"),
            ("?", "this help"),
            ("esc", "close modal / clear filter"),
        ];
        let server = [
            ("enter", "start the server, or stop it if running"),
            ("c / z", "start / stop the server"),
            ("x", "restart the server"),
            ("p", "type a new port (enter applies)"),
            ("- / +", "decrement / increment the port"),
            ("a", "toggle server auto-start on launch"),
        ];
        let mouse = [
            (
                "click",
                "tabs, footer buttons, list rows and modal controls",
            ),
            ("double-click", "open the detail view for a list row"),
            ("wheel", "scroll lists and modals"),
            ("click outside", "close an open modal"),
        ];
        let mut m = Modal::new("help", "Help");
        m.line(LineKind::H, "key bindings");
        m.line(LineKind::Blank, "");
        for (key, action) in bindings {
            m.line(LineKind::K, key);
            m.line(LineKind::D, format!("    {action}"));
        }
        m.line(LineKind::Blank, "");
        m.line(LineKind::H, "server tab");
        m.line(LineKind::Blank, "");
        for (key, action) in server {
            m.line(LineKind::K, key);
            m.line(LineKind::D, format!("    {action}"));
        }
        m.line(LineKind::Blank, "");
        m.line(LineKind::H, "mouse");
        m.line(LineKind::Blank, "");
        for (key, action) in mouse {
            m.line(LineKind::K, key);
            m.line(LineKind::D, format!("    {action}"));
        }
        m
    }

    fn insights_modal(&self) -> Modal {
        let tab = self.tab;
        let g = glyphs();
        if tab == TUI_SERVER_TAB {
            let mut m = Modal::new("server", "Server");
            m.line(LineKind::H, "server status");
            m.line(LineKind::Blank, "");
            m.line(
                LineKind::K,
                if self.server_running() {
                    "running"
                } else {
                    "stopped"
                },
            );
            m.line(
                LineKind::D,
                format!(
                    "    url     {}",
                    self.url.clone().unwrap_or_else(|| "—".to_string())
                ),
            );
            m.line(LineKind::D, format!("    port    {}", self.cfg.port));
            m.line(
                LineKind::D,
                format!(
                    "    auto    {}",
                    if self.auto_start {
                        "enabled"
                    } else {
                        "disabled"
                    }
                ),
            );
            m.line(LineKind::Blank, "");
            m.line(LineKind::D, "press s to return to the server controls");
            return m;
        }
        let (name, rows) = if tab == TUI_RECAP_TAB {
            let mut rows: Vec<InsightRow> = Vec::new();
            for (i, key) in TUI_HARNESS_KEYS.iter().enumerate() {
                if !self.visible.get(key) {
                    continue;
                }
                let src = [self.s.as_ref(), self.r.as_ref(), self.c.as_ref()][i];
                let src = src.map(|v| v.as_ref()).cloned().unwrap_or(Value::Null);
                for mut row in tui_insight_rows(&src) {
                    if !row.title.is_empty() {
                        row.title = format!("{} · {}", TUI_HARNESS_NAMES[i], row.title);
                    } else if !row.detail.is_empty() {
                        row.detail = format!("{}: {}", TUI_HARNESS_NAMES[i], row.detail);
                    }
                    rows.push(row);
                }
            }
            rows.truncate(12);
            ("Recap", rows)
        } else {
            let payload = self
                .payload(tab)
                .map(|v| v.as_ref().clone())
                .unwrap_or(Value::Null);
            (TUI_HARNESS_NAMES[tab], tui_insight_rows(&payload))
        };
        let mut m = Modal::new("insights", &format!("Insights {} {}", g.mid, name));
        m.line(LineKind::H, format!("{name} insights"));
        m.line(LineKind::Blank, "");
        if rows.is_empty() {
            m.line(LineKind::D, "no insights yet — refresh with r");
        }
        for row in rows {
            if !row.title.is_empty() {
                m.line(
                    LineKind::K,
                    if row.value.is_empty() {
                        row.title.clone()
                    } else {
                        format!("{}: {}", row.title, row.value)
                    },
                );
                if !row.detail.is_empty() {
                    m.line(LineKind::D, format!("    {}", row.detail));
                }
            } else if !row.detail.is_empty() {
                m.line(LineKind::D, format!("{} {}", g.dot, row.detail));
            } else if !row.value.is_empty() {
                m.line(LineKind::D, format!("{} {}", g.dot, row.value));
            }
        }
        m
    }
}

fn get_num_obj(v: &Value, key: &str) -> f64 {
    v.as_object().map(|o| get_num(o, key)).unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

fn pad_left(s: &str, w: usize) -> String {
    let len = s.chars().count();
    if len >= w {
        s.to_string()
    } else {
        format!("{}{}", " ".repeat(w - len), s)
    }
}

fn pad_right(s: &str, w: usize) -> String {
    let len = s.chars().count();
    if len >= w {
        s.to_string()
    } else {
        format!("{}{}", s, " ".repeat(w - len))
    }
}

impl Tui {
    fn draw_cards(
        &self,
        scr: &mut Screen,
        rects: &[(i64, i64, i64, i64)],
        cards: &[Card],
        pal: &Palette,
    ) {
        let g = glyphs();
        for (rect, card) in rects.iter().zip(cards.iter()) {
            let (y, x, hh, ww) = *rect;
            if hh < 3 || ww < 8 {
                continue;
            }
            scr.box_(y, x, hh, ww, &card.title, pal.border, pal.acc.bold());
            let ix = x + 2;
            let iw = ww - 4;
            if iw < 4 {
                continue;
            }
            let mut yy = y + 1;
            let value_attr = pal.key(card.value_key).bold();
            let value_txt = tui_fit(&card.value, iw as usize, g.ell);
            if let Some(sub) = &card.subvalue {
                let sub = tui_fit(sub, iw as usize, g.ell);
                scr.put(yy, ix, &value_txt, value_attr);
                if value_txt.chars().count() + 1 + sub.chars().count() <= iw as usize {
                    scr.put(
                        yy,
                        ix + iw - sub.chars().count() as i64,
                        &sub,
                        pal.key(card.subvalue_key).bold(),
                    );
                }
            } else {
                scr.put(yy, ix, &value_txt, value_attr);
            }
            yy += 1;
            if !card.bar.is_empty() && yy <= y + hh - 2 {
                let total: f64 = card.bar.iter().map(|(_, f)| f.max(0.0)).sum();
                let total = if total == 0.0 { 1.0 } else { total };
                let mut bx = ix;
                for (key, frac) in &card.bar {
                    let seg = py_round_int((*frac).max(0.0) / total * iw as f64);
                    if seg <= 0 || bx >= ix + iw {
                        continue;
                    }
                    let seg = seg.min(ix + iw - bx);
                    scr.put(yy, bx, &g.bar.repeat(seg as usize), pal.key(key));
                    bx += seg;
                }
                yy += 1;
            }
            for (label, value) in &card.details {
                if yy > y + hh - 2 {
                    break;
                }
                let val = tui_fit(value, std::cmp::max(4, iw - 6) as usize, g.ell);
                let lab = tui_fit(
                    label,
                    std::cmp::max(1, iw - val.chars().count() as i64 - 1) as usize,
                    g.ell,
                );
                scr.put(yy, ix, &lab, pal.muted);
                scr.put(
                    yy,
                    ix + std::cmp::max(0, iw - val.chars().count() as i64),
                    &val,
                    pal.dim.bold(),
                );
                yy += 1;
            }
        }
    }

    fn draw_chart(
        &self,
        scr: &mut Screen,
        rect: (i64, i64, i64, i64),
        rows: &[Value],
        pal: &Palette,
        range_label: &str,
    ) {
        let g = glyphs();
        let (y, x, hh, ww) = rect;
        scr.box_(
            y,
            x,
            hh,
            ww,
            &format!("Recorded token activity {} {}", g.mid, range_label),
            pal.border,
            pal.acc.bold(),
        );
        let iw = ww - 4;
        if iw < 8 || hh < 4 {
            return;
        }
        let ix = x + 2;
        let mut vals = Vec::new();
        let mut dates = Vec::new();
        for d in rows {
            let Some(obj) = d.as_object() else { continue };
            vals.push(
                get_num(obj, "ti")
                    + get_num(obj, "to")
                    + get_num(obj, "tr")
                    + get_num(obj, "cache"),
            );
            dates.push(get_str(obj, "date").to_string());
        }
        if vals.is_empty() {
            scr.put(y + 1, ix, "no activity in this range", pal.muted);
            return;
        }
        let total: f64 = vals.iter().sum();
        let vmax = vals.iter().cloned().fold(0.0f64, f64::max).max(1.0);
        let cols = tui_scale_blocks(&vals, iw as usize);
        let col_max = cols.iter().cloned().fold(0.0f64, f64::max).max(1.0);
        let (labels_y, bar_top, bar_bottom);
        if hh >= 5 {
            let arr = Value::Array(rows.to_vec());
            let fc = tui_forecast(&arr, 7, 7, None);
            scr.put(
                y + 1,
                ix,
                &tui_chart_header(total, vmax, vals.len() as i64, &fc, iw),
                pal.muted,
            );
            labels_y = Some(y + hh - 2);
            bar_bottom = y + hh - 3;
            bar_top = y + 2;
        } else {
            labels_y = None;
            bar_top = y + 1;
            bar_bottom = y + hh - 2;
        }
        let bh = std::cmp::max(1, bar_bottom - bar_top + 1);
        for (i, v) in cols.iter().enumerate() {
            if i as i64 >= iw {
                break;
            }
            let eighths = if col_max != 0.0 {
                py_round_int(*v / col_max * bh as f64 * 8.0)
            } else {
                0
            };
            let eighths = eighths.clamp(0, bh * 8);
            let level = tui_heat(*v, col_max);
            let attr = if !pal.heat.is_empty() {
                pal.heat[level.min(4)]
            } else {
                pal.acc
            };
            let cx = ix + i as i64;
            let full = eighths / 8;
            let rem = eighths % 8;
            for j in 0..full.min(bh) {
                scr.put(bar_bottom - j, cx, g.bar, attr);
            }
            if rem != 0 && full < bh {
                scr.put(bar_bottom - full, cx, g.spark[rem as usize], attr);
            }
        }
        if let Some(labels_y) = labels_y {
            if !dates.is_empty() {
                let mid = dates[dates.len() / 2].clone();
                scr.put(
                    labels_y,
                    ix,
                    &tui_fit(&dates[0], std::cmp::max(5, iw / 3) as usize, g.ell),
                    pal.muted,
                );
                scr.put(
                    labels_y,
                    ix + std::cmp::max(0, (iw - mid.chars().count() as i64) / 2),
                    &mid,
                    pal.muted,
                );
                scr.put(
                    labels_y,
                    ix + std::cmp::max(0, iw - dates[dates.len() - 1].chars().count() as i64),
                    &dates[dates.len() - 1],
                    pal.muted,
                );
            }
        }
    }

    fn draw_models(
        &self,
        scr: &mut Screen,
        rect: (i64, i64, i64, i64),
        models: &Value,
        pal: &Palette,
        cost_idx: usize,
        recovered: f64,
    ) {
        let g = glyphs();
        let (y, x, hh, ww) = rect;
        scr.box_(
            y,
            x,
            hh,
            ww,
            &format!("Top models {} all time", g.mid),
            pal.border,
            pal.acc.bold(),
        );
        let iw = ww - 4;
        if iw < 10 || hh < 3 {
            return;
        }
        let ix = x + 2;
        let mut rows: Vec<Value> = tui_visible_models(models)
            .into_iter()
            .filter(|m| m.as_array().map(|a| a.len() >= 3).unwrap_or(false))
            .collect();
        if rows.is_empty() {
            scr.put(y + 1, ix, "no model data", pal.muted);
            if recovered > 0.0 && y + 2 <= y + hh - 2 {
                scr.put(
                    y + 2,
                    ix,
                    &tui_fit(
                        &format!("+ rec {} (metadata)", fmt_compact(recovered)),
                        iw as usize,
                        g.ell,
                    ),
                    pal.warn.bold(),
                );
            }
            return;
        }
        let footer = if recovered > 0.0 {
            format!("+ rec {} (metadata)", fmt_compact(recovered))
        } else {
            String::new()
        };
        let mut visible = std::cmp::max(1, hh - 3);
        if !footer.is_empty() && hh >= 4 {
            visible = std::cmp::max(1, visible - 1);
        }
        let vmax = rows
            .iter()
            .map(|m| num(m.get(2).unwrap_or(&Value::Null)))
            .fold(0.0f64, f64::max)
            .max(1.0);
        let show_cost = iw >= 40;
        let badge_w = 5;
        let tail_w = if show_cost {
            7 + 2 + 7 + 2 + badge_w
        } else {
            7 + 2 + badge_w
        };
        let tail_x = ix + std::cmp::max(0, iw - tail_w);
        let name_space = std::cmp::max(6, tail_x - ix - 1);
        let bar_w = (name_space - 16).clamp(0, 16);
        let name_w = std::cmp::max(6, name_space - if bar_w > 0 { bar_w + 1 } else { 0 });
        scr.put(
            y + 1,
            ix,
            &tui_fit("model", name_w as usize, g.ell),
            pal.muted,
        );
        if show_cost {
            scr.put(
                y + 1,
                tail_x,
                &format!("{}  {}", pad_left("tokens", 7), pad_left("cost", 7)),
                pal.muted,
            );
        } else {
            scr.put(y + 1, tail_x, &pad_left("tokens", 7), pal.muted);
        }
        let shown = rows.len().min(visible as usize);
        for (i, m) in rows.iter().take(shown).enumerate() {
            let yy = y + 2 + i as i64;
            if yy > y + hh - 2 {
                break;
            }
            let name = m.get(0).and_then(Value::as_str).unwrap_or("");
            let tot = num(m.get(2).unwrap_or(&Value::Null));
            let cost = m.get(cost_idx).map(num).unwrap_or(0.0);
            let badge = tui_model_badge(m, cost_idx);
            scr.put(
                yy,
                ix,
                &tui_fit(name, name_w as usize, g.ell),
                if i == 0 { pal.value } else { pal.dim },
            );
            if bar_w > 0 {
                let frac = if vmax != 0.0 { tot / vmax } else { 0.0 };
                let filled = (py_round_int(frac * bar_w as f64) as i64).clamp(0, bar_w);
                let level = tui_heat(tot, vmax);
                let attr = pal.heat[level.min(4)];
                scr.put(yy, ix + name_w + 1, &g.bar.repeat(filled as usize), attr);
            }
            if show_cost {
                let num_txt = format!(
                    "{}  {}  ",
                    pad_left(&fmt_compact(tot), 7),
                    pad_left(&tui_fit(&tui_fmt_cost(cost), 7, g.ell), 7)
                );
                scr.put(yy, tail_x, &num_txt, pal.muted);
                if !badge.is_empty() {
                    let attr = if badge == "recovered" {
                        pal.warn.bold()
                    } else {
                        pal.good.bold()
                    };
                    scr.put(
                        yy,
                        tail_x + num_txt.chars().count() as i64,
                        &pad_right(badge, badge_w as usize),
                        attr,
                    );
                }
            } else {
                scr.put(
                    yy,
                    tail_x,
                    &format!("{}  ", pad_left(&fmt_compact(tot), 7)),
                    pal.dim.bold(),
                );
                if !badge.is_empty() {
                    let attr = if badge == "recovered" {
                        pal.warn.bold()
                    } else {
                        pal.good.bold()
                    };
                    scr.put(yy, tail_x + 9, &pad_right(badge, badge_w as usize), attr);
                }
            }
        }
        let _ = &mut rows;
        if !footer.is_empty() {
            let fy = y + 2 + shown as i64;
            if fy <= y + hh - 2 {
                scr.put(
                    fy,
                    ix,
                    &tui_fit(&footer, iw as usize, g.ell),
                    pal.warn.bold(),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_heatmap(
        &self,
        scr: &mut Screen,
        y: i64,
        x: i64,
        iw: i64,
        hh: i64,
        activity: &Value,
        pal: &Palette,
    ) -> i64 {
        let Some(slots) = activity.as_array() else {
            return 0;
        };
        if slots.is_empty() || iw < 24 || hh < 8 {
            return 0;
        }
        let g = glyphs();
        let weeks = std::cmp::min(iw - 2, 53);
        let need = weeks * 7;
        let wd = Local::now().date_naive().weekday().num_days_from_monday() as i64;
        let last_idx = need - 7 + wd;
        if last_idx < 0 {
            return 0;
        }
        let n = std::cmp::min(slots.len() as i64, last_idx + 1);
        let chunk: &[Value] = if n > 0 {
            &slots[slots.len() - n as usize..]
        } else {
            &[]
        };
        let mut grid: Vec<Vec<Option<&Value>>> = vec![vec![None; weeks as usize]; 7];
        let start = last_idx - n + 1;
        for (i, s) in chunk.iter().enumerate() {
            let gi = start + i as i64;
            if (0..need).contains(&gi) {
                grid[(gi % 7) as usize][(gi / 7) as usize] = Some(s);
            }
        }
        let vmax = chunk
            .iter()
            .map(|s| {
                if let Some(o) = s.as_object() {
                    get_num(o, "ti") + get_num(o, "to") + get_num(o, "tr") + get_num(o, "cache")
                } else {
                    0.0
                }
            })
            .fold(0.0f64, f64::max);
        for col in 0..weeks {
            for row in 0..7 {
                let cx = x + col;
                let cy = y + row;
                match grid[row as usize][col as usize] {
                    None => scr.put(cy, cx, g.heat[0], pal.muted),
                    Some(s) => {
                        let v = if let Some(o) = s.as_object() {
                            get_num(o, "ti")
                                + get_num(o, "to")
                                + get_num(o, "tr")
                                + get_num(o, "cache")
                        } else {
                            0.0
                        };
                        let level = tui_heat(v, vmax);
                        let glyph = if level == 0 {
                            g.heat[0]
                        } else {
                            g.heat[level.min(g.heat.len() - 1)]
                        };
                        scr.put(cy, cx, glyph, pal.heat[level.min(4)]);
                    }
                }
            }
        }
        let mut used = 7;
        if hh >= 9 {
            let mut prev: Option<String> = None;
            for col in 0..weeks {
                let mut s: Option<&Value> = None;
                for row in 0..7 {
                    if let Some(v) = grid[row as usize][col as usize] {
                        s = Some(v);
                        break;
                    }
                }
                let Some(s) = s else { continue };
                let month: String = s
                    .get("date")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .chars()
                    .take(7)
                    .collect();
                if !month.is_empty() && prev.as_deref() != Some(month.as_str()) {
                    let label = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d")
                        .map(|d| d.format("%b").to_string())
                        .unwrap_or_else(|_| month.clone());
                    scr.put(y + 7, x + col, &label, pal.muted);
                    prev = Some(month);
                }
            }
            used = 8;
        }
        used
    }

    fn draw_records(
        &self,
        scr: &mut Screen,
        rect: (i64, i64, i64, i64),
        records: &Value,
        activity: &Value,
        pal: &Palette,
    ) {
        let g = glyphs();
        let (y, x, hh, ww) = rect;
        scr.box_(
            y,
            x,
            hh,
            ww,
            &format!("Records {} recorded", g.mid),
            pal.border,
            pal.acc.bold(),
        );
        let iw = ww - 4;
        if iw < 8 || hh < 4 {
            return;
        }
        let ix = x + 2;
        let mut yy = y + 1;
        if iw >= 24 && hh >= 12 {
            yy += self.draw_heatmap(scr, yy, ix, iw, hh - 2, activity, pal);
        }
        let mut lines: Vec<(&str, String)> = Vec::new();
        if let Some(bd) = records.get("biggest_day").filter(|v| !v.is_null()) {
            lines.push((
                "best day",
                format!(
                    "{} {} {}",
                    bd.get("date").and_then(Value::as_str).unwrap_or("—"),
                    g.mid,
                    fmt_compact(get_num_obj(bd, "total"))
                ),
            ));
        }
        if let Some(bs) = records.get("biggest_session").filter(|v| !v.is_null()) {
            lines.push((
                "best session",
                bs.get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("—")
                    .to_string(),
            ));
        }
        if let Some(fb) = records.get("fastest_burn").filter(|v| !v.is_null()) {
            lines.push((
                "fastest burn",
                format!("{}/min", fmt_compact(get_num_obj(fb, "burn"))),
            ));
        }
        let st = records.get("streaks").cloned().unwrap_or(Value::Null);
        lines.push((
            "streak now",
            format!("{}d", get_num_obj(&st, "current") as i64),
        ));
        lines.push((
            "streak best",
            format!("{}d", get_num_obj(&st, "longest") as i64),
        ));
        for (label, value) in lines {
            if yy > y + hh - 2 {
                break;
            }
            let val = tui_fit(&value, std::cmp::max(4, iw / 2 + 4) as usize, g.ell);
            scr.put(
                yy,
                ix,
                &tui_fit(
                    label,
                    std::cmp::max(4, iw - val.chars().count() as i64 - 1) as usize,
                    g.ell,
                ),
                pal.muted,
            );
            scr.put(
                yy,
                ix + std::cmp::max(0, iw - val.chars().count() as i64),
                &val,
                pal.dim.bold(),
            );
            yy += 1;
        }
    }

    fn draw_side_panel(
        &self,
        scr: &mut Screen,
        rect: (i64, i64, i64, i64),
        tab: usize,
        pal: &Palette,
    ) {
        let g = glyphs();
        let (y, x, hh, ww) = rect;
        let payload = if tab == 1 {
            self.r.as_deref()
        } else {
            self.c.as_deref()
        };
        let title = if tab == 1 { "Rate limits" } else { "Providers" };
        scr.box_(
            y,
            x,
            hh,
            ww,
            &format!("{} {} insights", title, g.mid),
            pal.border,
            pal.acc.bold(),
        );
        let iw = ww - 4;
        if iw < 8 || hh < 4 {
            return;
        }
        let ix = x + 2;
        let mut yy = y + 1;
        let mut lines: Vec<(String, String)> = Vec::new();
        if tab == 1 {
            if let Some(limits) = payload
                .and_then(|p| p.get("rate_limits"))
                .and_then(Value::as_object)
            {
                for (key, value) in limits.iter().take(4) {
                    let value = if let Some(o) = value.as_object() {
                        o.iter()
                            .map(|(k, v)| format!("{k} {}", value_str(v)))
                            .collect::<Vec<_>>()
                            .join("  ")
                    } else {
                        value_str(value)
                    };
                    lines.push((key.clone(), value));
                }
            }
        } else if let Some(provs) = payload
            .and_then(|p| p.get("providers"))
            .and_then(Value::as_array)
        {
            for prov in provs.iter().take(6) {
                if let Some(arr) = prov.as_array() {
                    if arr.len() >= 3 {
                        lines.push((
                            value_str(&arr[0]),
                            format!(
                                "{} req {} {}",
                                value_str(&arr[1]),
                                g.mid,
                                fmt_compact(num(&arr[2]))
                            ),
                        ));
                    }
                }
            }
        }
        if lines.is_empty() {
            if let Some(ins) = payload
                .and_then(|p| p.get("insights"))
                .and_then(Value::as_array)
            {
                for item in ins.iter().take(8) {
                    lines.push((String::new(), value_str(item)));
                }
            }
        }
        for (label, value) in lines {
            if yy > y + hh - 2 {
                break;
            }
            if !label.is_empty() {
                scr.put(
                    yy,
                    ix,
                    &tui_fit(&label, std::cmp::max(6, iw / 3) as usize, g.ell),
                    pal.acc2,
                );
                scr.put(
                    yy,
                    ix + std::cmp::max(0, iw / 3 + 1),
                    &tui_fit(&value, std::cmp::max(6, iw - iw / 3 - 1) as usize, g.ell),
                    pal.dim,
                );
            } else {
                scr.put(yy, ix, &tui_fit(&value, iw as usize, g.ell), pal.muted);
            }
            yy += 1;
        }
        if yy <= y + hh - 2 {
            // nothing left to add; keeps the layout identical
        }
    }

    fn table_spec(&self, tab: usize) -> (&'static str, Vec<(&'static str, i64, char)>) {
        match tab {
            0 => (
                "Recent sessions",
                vec![
                    ("title", -1, 'l'),
                    ("model", 16, 'l'),
                    ("tokens", 8, 'r'),
                    ("msgs", 5, 'r'),
                    ("cost", 8, 'r'),
                ],
            ),
            1 => (
                "Recent requests",
                vec![
                    ("time", 8, 'l'),
                    ("model", -1, 'l'),
                    ("st", 4, 'r'),
                    ("tokens", 8, 'r'),
                    ("ms", 7, 'r'),
                ],
            ),
            _ => (
                "Cline sessions",
                vec![
                    ("title", -1, 'l'),
                    ("model", 16, 'l'),
                    ("tokens", 8, 'r'),
                    ("msgs", 5, 'r'),
                ],
            ),
        }
    }

    fn draw_table(
        &mut self,
        scr: &mut Screen,
        rect: (i64, i64, i64, i64),
        tab: usize,
        rows: &[Value],
        pal: &Palette,
    ) {
        let g = glyphs();
        let (title, mut cols) = self.table_spec(tab);
        let (y, x, hh, ww) = rect;
        scr.box_(y, x, hh, ww, title, pal.border, pal.acc.bold());
        let iw = ww - 2;
        if iw < 16 || hh < 4 {
            return;
        }
        let ix = x + 1;
        let marker_w = 2;
        let fixed: i64 = cols
            .iter()
            .filter(|(_, w, _)| *w > 0)
            .map(|(_, w, _)| *w)
            .sum();
        let flex_n = cols.iter().filter(|(_, w, _)| *w < 0).count() as i64;
        let gaps = cols.len() as i64 - 1;
        let flex_w = if flex_n > 0 {
            std::cmp::max(6, (iw - marker_w - fixed - gaps) / flex_n)
        } else {
            0
        };
        let mut widths: Vec<i64> = cols
            .iter()
            .map(|(_, w, _)| if *w < 0 { flex_w } else { *w })
            .collect();
        while widths.len() > 1
            && widths.iter().sum::<i64>() + marker_w + widths.len() as i64 - 1 > iw
        {
            widths.pop();
            cols = cols[..widths.len()].to_vec();
        }
        let mut selv = self.sel[tab];
        if !rows.is_empty() {
            selv = selv.min(rows.len() - 1);
            self.sel[tab] = selv;
        } else {
            selv = 0;
            self.sel[tab] = 0;
        }
        let hint = hh >= 6;
        let rows_h = std::cmp::max(0, hh - 3 - if hint { 2 } else { 1 });
        let mut first = 0i64;
        if !rows.is_empty() && rows_h > 0 {
            first = std::cmp::max(0, selv as i64 - rows_h / 2);
            first = first.min(std::cmp::max(0, rows.len() as i64 - rows_h));
        }
        let hdr_y = y + 1;
        let mut cx = ix + marker_w;
        for ((name, _, align), wd) in cols.iter().zip(widths.iter()) {
            let txt = tui_fit(&name.to_uppercase(), *wd as usize, g.ell);
            let txt = if *align == 'r' {
                pad_left(&txt, *wd as usize)
            } else {
                pad_right(&txt, *wd as usize)
            };
            scr.put(hdr_y, cx, &txt, pal.muted);
            cx += wd + 1;
        }
        scr.put(y + 2, ix, &g.h.repeat(iw as usize), pal.muted);
        for i in 0..rows_h {
            let idx = first + i;
            if idx >= rows.len() as i64 {
                break;
            }
            let ry = y + 3 + i;
            if ry > y + hh - 2 {
                break;
            }
            let selected = idx == selv as i64;
            if selected {
                scr.put(ry, ix, &" ".repeat(iw as usize), pal.sel);
            }
            let marker = if selected {
                format!("{} ", g.arrow)
            } else {
                "  ".to_string()
            };
            scr.put(
                ry,
                ix,
                &marker,
                if selected { pal.sel.bold() } else { pal.muted },
            );
            let cells = self.table_cells(tab, &rows[idx as usize]);
            let mut cx = ix + marker_w;
            for (j, wd) in widths.iter().enumerate() {
                let txt = cells.get(j).cloned().unwrap_or_default();
                let txt = tui_fit(&txt, *wd as usize, g.ell);
                let txt = if cols[j].2 == 'r' {
                    pad_left(&txt, *wd as usize)
                } else {
                    pad_right(&txt, *wd as usize)
                };
                let attr = if selected {
                    pal.sel
                } else if j == 0 {
                    pal.value
                } else {
                    pal.dim
                };
                scr.put(ry, cx, &txt, attr);
                cx += wd + 1;
            }
            self.hot.push(Hotspot {
                x: ix,
                y: ry,
                w: iw,
                h: 1,
                act: Act::Row(idx as usize),
            });
        }
        if hint {
            let mut note = format!(
                "{}/{}",
                if rows.is_empty() { 0 } else { selv + 1 },
                rows.len()
            );
            if !self.filter.is_empty() {
                note = format!(
                    "filter: {} {} {}",
                    tui_fit(&self.filter, 16, g.ell),
                    g.mid,
                    note
                );
            }
            scr.put(
                y + hh - 2,
                ix,
                &tui_fit(&note, std::cmp::max(4, iw - 18) as usize, g.ell),
                pal.muted,
            );
            scr.put(
                y + hh - 2,
                ix + std::cmp::max(0, iw - 17),
                "j/k enter / esc",
                pal.muted,
            );
        }
    }
}

fn clen(s: &str) -> i64 {
    s.chars().count() as i64
}

impl Tui {
    fn draw_recap(&self, scr: &mut Screen, y: i64, x: i64, hh: i64, ww: i64, pal: &Palette) {
        let g = glyphs();
        let shown_count = self.visible.count();
        let title = if shown_count == 3 {
            format!("Recap {} all harnesses", g.mid)
        } else if shown_count == 1 && self.visible.opencode {
            format!("Recap {} OpenCode only", g.mid)
        } else {
            format!("Recap {} {} of 3 harnesses", g.mid, shown_count)
        };
        scr.box_(y, x, hh, ww, &title, pal.border, pal.acc.bold());
        let iw = ww - 4;
        if iw < 10 || hh < 4 {
            return;
        }
        let ix = x + 2;
        let days = self.days();
        let rng = self.range_label();
        let entries: [(&str, &str, Option<Period>, &str); 3] = [
            (
                "OpenCode",
                "opencode",
                self.s.as_ref().map(|v| tui_period_totals(v, days)),
                "acc",
            ),
            (
                "Codex",
                "router",
                self.r.as_ref().map(|v| tui_period_totals(v, days)),
                "acc2",
            ),
            (
                "Cline",
                "cline",
                self.c.as_ref().map(|v| tui_period_totals(v, days)),
                "mag",
            ),
        ];
        let shown: Vec<&(&str, &str, Option<Period>, &str)> =
            entries.iter().filter(|e| self.visible.get(e.1)).collect();
        let total: f64 = shown
            .iter()
            .map(|e| e.2.map(|p| p.tokens_total).unwrap_or(0.0))
            .sum();
        let today_total: f64 = shown
            .iter()
            .map(|e| {
                let src = match e.1 {
                    "opencode" => self.s.as_deref(),
                    "router" => self.r.as_deref(),
                    _ => self.c.as_deref(),
                };
                src.map(tui_today_totals)
                    .map(|t| t.tokens_total)
                    .unwrap_or(0.0)
            })
            .sum();
        scr.put(
            y + 1,
            ix,
            &format!("TOTAL recorded {}", fmt_compact(total)),
            pal.mag.bold(),
        );
        scr.put(
            y + 1,
            ix + 24,
            &format!("range {rng}   today {}", fmt_compact(today_total)),
            pal.muted,
        );
        scr.put(
            y + 2,
            ix,
            &shown
                .iter()
                .map(|e| {
                    format!(
                        "{} {}",
                        e.0,
                        fmt_compact(e.2.map(|p| p.tokens_total).unwrap_or(0.0))
                    )
                })
                .collect::<Vec<_>>()
                .join("   "),
            pal.dim,
        );
        if let Some(s) = &self.s {
            let split = tui_token_split(s);
            if hh >= 5 && self.visible.opencode && split.has_recovered {
                scr.put(
                    y + 3,
                    ix,
                    &tui_fit(
                        &format!(
                            "Recovered history  {} (not in totals)",
                            fmt_compact(split.recovered.total)
                        ),
                        iw as usize,
                        g.ell,
                    ),
                    pal.warn.bold(),
                );
            }
        }
        let by = y + 4;
        let denom = if total == 0.0 { 1.0 } else { total };
        let mut bx = ix;
        for e in &shown {
            let value = e.2.map(|p| p.tokens_total).unwrap_or(0.0);
            let seg = py_round_int(value / denom * iw as f64);
            if seg > 0 && bx < ix + iw {
                let seg = seg.min(ix + iw - bx);
                scr.put(by, bx, &g.bar.repeat(seg as usize), pal.key(e.3));
                bx += seg;
            }
        }
        let pct = |v: f64| if total != 0.0 { v / total * 100.0 } else { 0.0 };
        scr.put(
            by + 1,
            ix,
            &shown
                .iter()
                .map(|e| {
                    format!(
                        "{:.0}% {}",
                        pct(e.2.map(|p| p.tokens_total).unwrap_or(0.0)),
                        e.0
                    )
                })
                .collect::<Vec<_>>()
                .join(&format!(" {} ", g.mid)),
            pal.muted,
        );
        let mut yy = by + 3;
        for e in &shown {
            if yy > y + hh - 2 {
                break;
            }
            scr.put(yy, ix, &pad_right(e.0, 9), pal.key(e.3).bold());
            if let Some(p) = e.2 {
                scr.put(
                    yy,
                    ix + 10,
                    &format!(
                        "{}   {:>6} req   {:>5} sessions",
                        pad_left(&fmt_compact(p.tokens_total), 9),
                        p.messages,
                        p.sessions
                    ),
                    pal.dim,
                );
            } else {
                scr.put(yy, ix + 10, "no data", pal.muted);
            }
            yy += 1;
        }
        if yy <= y + hh - 2 {
            scr.put(
                yy,
                ix,
                &format!("press t to change range {} bars and cards follow it", g.mid),
                pal.muted,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compact_kv(
        &self,
        scr: &mut Screen,
        ix: i64,
        iw: i64,
        bottom: i64,
        yy: i64,
        label: &str,
        value: &str,
        attr: St,
        pal: &Palette,
    ) {
        if yy > bottom {
            return;
        }
        let g = glyphs();
        let lab = tui_fit(label, std::cmp::max(4, iw / 2) as usize, g.ell);
        let val = tui_fit(value, std::cmp::max(4, iw - clen(&lab) - 1) as usize, g.ell);
        scr.put(yy, ix, &lab, pal.muted);
        scr.put(yy, ix + std::cmp::max(0, iw - clen(&val)), &val, attr);
    }

    #[allow(clippy::too_many_arguments)]
    fn compact_spark(
        &self,
        scr: &mut Screen,
        yy: i64,
        ix: i64,
        iw: i64,
        bottom: i64,
        source: Option<&Value>,
        days: i64,
        pal: &Palette,
    ) {
        if yy > bottom {
            return;
        }
        let g = glyphs();
        let rows: &[Value] = source
            .and_then(|s| s.get("days"))
            .and_then(Value::as_array)
            .map(|a| a.as_slice())
            .unwrap_or(&[]);
        let mut vals: Vec<f64> = rows
            .iter()
            .filter_map(|d| d.as_object())
            .map(|o| get_num(o, "ti") + get_num(o, "to") + get_num(o, "tr") + get_num(o, "cache"))
            .collect();
        if days > 0 && vals.len() as i64 > days {
            vals = vals[vals.len() - days as usize..].to_vec();
        }
        let cols = tui_scale_blocks(&vals, iw as usize);
        let vmax = cols.iter().cloned().fold(0.0f64, f64::max);
        if cols.is_empty() || vmax <= 0.0 {
            scr.put(yy, ix, "no activity in this range", pal.muted);
            return;
        }
        for (i, v) in cols.iter().take(iw as usize).enumerate() {
            let level = if vmax != 0.0 {
                py_round_int(v / vmax * 8.0)
            } else {
                0
            };
            scr.put(
                yy,
                ix + i as i64,
                g.spark[level.clamp(0, 8) as usize],
                pal.acc,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compact_top_model(
        &self,
        scr: &mut Screen,
        ix: i64,
        iw: i64,
        bottom: i64,
        yy: i64,
        models: &Value,
        cost_idx: usize,
        pal: &Palette,
    ) {
        if yy > bottom {
            return;
        }
        let g = glyphs();
        let rows = tui_visible_models(models);
        let Some(m) = rows.first() else { return };
        let badge = tui_model_badge(m, cost_idx);
        scr.put(yy, ix, "top model", pal.muted);
        let room = iw - 11 - if badge.is_empty() { 0 } else { clen(badge) + 1 };
        scr.put(
            yy,
            ix + 10,
            &tui_fit(
                m.get(0).and_then(Value::as_str).unwrap_or(""),
                std::cmp::max(6, room) as usize,
                g.ell,
            ),
            pal.dim,
        );
        if !badge.is_empty() {
            let attr = if badge == "recovered" {
                pal.warn.bold()
            } else {
                pal.good.bold()
            };
            scr.put(yy, ix + iw - clen(badge), badge, attr);
        }
    }

    fn draw_compact(&self, scr: &mut Screen, w: i64, h: i64, pal: &Palette) {
        let g = glyphs();
        let tab = self.tab;
        let days = self.days();
        let rng = self.range_label();
        let names = ["OpenCode", "Codex", "Cline", "Recap"];
        let payload = self.payload(tab).map(|v| v.as_ref());
        let period = |source: Option<&Value>| match source {
            Some(s) => tui_period_totals(s, days),
            None => tui_period_totals(&Value::Null, days),
        };
        let box_h = h - 5;
        if box_h < 4 || w < 26 {
            let p = period(payload);
            let mut lines: Vec<(String, String, &'static str)> = Vec::new();
            if tab == 3 {
                let vis = &self.visible;
                let oc = if vis.opencode {
                    period(self.s.as_deref()).tokens_total
                } else {
                    0.0
                };
                let rx = if vis.router {
                    period(self.r.as_deref()).tokens_total
                } else {
                    0.0
                };
                let cn = if vis.cline {
                    period(self.c.as_deref()).tokens_total
                } else {
                    0.0
                };
                let today: f64 = [
                    ("opencode", self.s.as_deref()),
                    ("router", self.r.as_deref()),
                    ("cline", self.c.as_deref()),
                ]
                .iter()
                .filter(|(k, _)| vis.get(k))
                .map(|(_, src)| {
                    src.map(tui_today_totals)
                        .map(|t| t.tokens_total)
                        .unwrap_or(0.0)
                })
                .sum();
                lines.push(("TOTAL".to_string(), fmt_compact(oc + rx + cn), "mag"));
                if vis.opencode {
                    lines.push(("OpenCode".to_string(), fmt_compact(oc), "acc"));
                }
                if vis.router {
                    lines.push(("Codex".to_string(), fmt_compact(rx), "acc2"));
                }
                if vis.cline {
                    lines.push(("Cline".to_string(), fmt_compact(cn), "mag"));
                }
                lines.push(("Today".to_string(), fmt_compact(today), "mag"));
                if vis.opencode {
                    if let Some(s) = &self.s {
                        let split = tui_token_split(s);
                        if split.has_recovered {
                            lines.push((
                                "Recovered".to_string(),
                                fmt_compact(split.recovered.total),
                                "warn",
                            ));
                        }
                    }
                }
            } else {
                let today = payload.map(tui_today_totals).unwrap_or_default();
                lines.push(("Today".to_string(), fmt_compact(today.tokens_total), "mag"));
                lines.push(("Tokens".to_string(), fmt_compact(p.tokens_total), "acc"));
                lines.push(("Sessions".to_string(), p.sessions.to_string(), "value"));
                lines.push(("Messages".to_string(), p.messages.to_string(), "value"));
                lines.push(("Cost".to_string(), tui_fmt_cost(p.cost), "good"));
                if tab == 0 {
                    if let Some(payload) = payload {
                        let split = tui_token_split(payload);
                        if split.has_recovered {
                            lines.push((
                                "Recovered".to_string(),
                                fmt_compact(split.recovered.total),
                                "warn",
                            ));
                        }
                    }
                }
            }
            let mut yy = 3;
            for (label, value, key) in lines {
                if yy > h - 3 {
                    break;
                }
                scr.put(yy, 2, &pad_right(&label, 10), pal.muted);
                scr.put(
                    yy,
                    13,
                    &tui_fit(&value, std::cmp::max(4, w - 15) as usize, g.ell),
                    pal.key(key).bold(),
                );
                yy += 1;
            }
            return;
        }

        let title = format!(
            "{} {} {}",
            names.get(tab).copied().unwrap_or(""),
            g.mid,
            rng
        );
        scr.box_(3, 1, box_h, w - 2, &title, pal.border, pal.acc.bold());
        let ix = 3;
        let iw = w - 6;
        if iw < 12 {
            return;
        }
        let y = 3;
        let bottom = y + box_h - 2;

        if tab == 3 {
            let vis = &self.visible;
            let sources = [
                ("OpenCode", "opencode", self.s.as_deref(), "acc"),
                ("Codex", "router", self.r.as_deref(), "acc2"),
                ("Cline", "cline", self.c.as_deref(), "mag"),
            ];
            let shown: Vec<&(&str, &str, Option<&Value>, &str)> =
                sources.iter().filter(|e| vis.get(e.1)).collect();
            let total: f64 = shown.iter().map(|e| period(e.2).tokens_total).sum();
            let today: f64 = shown
                .iter()
                .map(|e| {
                    e.2.map(tui_today_totals)
                        .map(|t| t.tokens_total)
                        .unwrap_or(0.0)
                })
                .sum();
            scr.put(y + 1, ix, &fmt_compact(total), pal.mag.bold());
            let denom = if total == 0.0 { 1.0 } else { total };
            let mut bx = ix;
            for e in &shown {
                let seg = py_round_int(period(e.2).tokens_total / denom * iw as f64);
                if seg > 0 && bx < ix + iw {
                    let seg = seg.min(ix + iw - bx);
                    scr.put(y + 2, bx, &g.bar.repeat(seg as usize), pal.key(e.3));
                    bx += seg;
                }
            }
            let mut yy = y + 3;
            for e in &shown {
                self.compact_kv(
                    scr,
                    ix,
                    iw,
                    bottom,
                    yy,
                    e.0,
                    &fmt_compact(period(e.2).tokens_total),
                    pal.key(e.3).bold(),
                    pal,
                );
                yy += 1;
            }
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy,
                "today",
                &fmt_compact(today),
                pal.mag.bold(),
                pal,
            );
            yy += 1;
            if vis.opencode {
                if let Some(s) = &self.s {
                    let split = tui_token_split(s);
                    if split.has_recovered {
                        self.compact_kv(
                            scr,
                            ix,
                            iw,
                            bottom,
                            yy,
                            "recovered",
                            &format!("{} meta", fmt_compact(split.recovered.total)),
                            pal.warn.bold(),
                            pal,
                        );
                    }
                }
            }
            return;
        }

        let p = period(payload);
        let today = payload.map(tui_today_totals).unwrap_or_default();
        scr.put(y + 1, ix, &fmt_compact(p.tokens_total), pal.acc.bold());
        let sec = if tab == 1 {
            format!("{} requests", p.messages)
        } else {
            format!("{} sessions", p.sessions)
        };
        scr.put(
            y + 1,
            ix + std::cmp::max(0, iw - clen(&sec)),
            &tui_fit(&sec, (iw / 2).max(0) as usize, g.ell),
            pal.muted,
        );
        self.compact_spark(scr, y + 2, ix, iw, bottom, payload, days, pal);
        let yy = y + 3;
        self.compact_kv(
            scr,
            ix,
            iw,
            bottom,
            yy,
            "today",
            &fmt_compact(today.tokens_total),
            pal.mag.bold(),
            pal,
        );
        if tab == 0 {
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 1,
                "input",
                &fmt_compact(p.ti),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 2,
                "output",
                &fmt_compact(p.to),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 3,
                "cache",
                &fmt_compact(p.cache),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 4,
                "cost",
                &tui_fmt_cost(p.cost),
                pal.dim.bold(),
                pal,
            );
            if let Some(payload) = payload {
                self.compact_top_model(
                    scr,
                    ix,
                    iw,
                    bottom,
                    yy + 5,
                    payload.get("models").unwrap_or(&Value::Null),
                    7,
                    pal,
                );
                let split = tui_token_split(payload);
                if split.has_recovered {
                    self.compact_kv(
                        scr,
                        ix,
                        iw,
                        bottom,
                        yy + 6,
                        "recovered",
                        &format!("{} meta", fmt_compact(split.recovered.total)),
                        pal.warn.bold(),
                        pal,
                    );
                }
            }
        } else if tab == 1 {
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 1,
                "ok",
                &p.ok.to_string(),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 2,
                "errors",
                &p.err.to_string(),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 3,
                "429s",
                &p.err429.to_string(),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 4,
                "what-if",
                &tui_fmt_cost(p.what_if),
                pal.dim.bold(),
                pal,
            );
            if let Some(payload) = payload {
                self.compact_top_model(
                    scr,
                    ix,
                    iw,
                    bottom,
                    yy + 5,
                    payload.get("models").unwrap_or(&Value::Null),
                    12,
                    pal,
                );
            }
        } else {
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 1,
                "requests",
                &p.messages.to_string(),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 2,
                "sessions",
                &p.sessions.to_string(),
                pal.dim.bold(),
                pal,
            );
            self.compact_kv(
                scr,
                ix,
                iw,
                bottom,
                yy + 3,
                "cache",
                &fmt_compact(p.cache),
                pal.dim.bold(),
                pal,
            );
            if let Some(payload) = payload {
                self.compact_top_model(
                    scr,
                    ix,
                    iw,
                    bottom,
                    yy + 4,
                    payload.get("models").unwrap_or(&Value::Null),
                    12,
                    pal,
                );
            }
        }
    }

    fn draw_body(&mut self, scr: &mut Screen, layout: &Layout, tab: usize, pal: &Palette) {
        let payload = self.payload(tab).cloned();
        let days = self.days();
        let rng_label = self.range_label().to_string();
        let cards = self.build_cards(tab);
        self.draw_cards(scr, &layout.cards, &cards, pal);
        let chart_rows: &[Value] = payload
            .as_ref()
            .and_then(|value| value.get("days"))
            .and_then(Value::as_array)
            .map(|rows| {
                if days > 0 && rows.len() as i64 > days {
                    &rows[rows.len() - days as usize..]
                } else {
                    rows.as_slice()
                }
            })
            .unwrap_or(&[]);
        if let Some(chart) = layout.chart {
            self.draw_chart(scr, chart, chart_rows, pal, &rng_label);
        }
        if let Some(models) = layout.models {
            let cost_idx = if tab == 1 || tab == 2 { 12 } else { 7 };
            let recovered = if tab == 0 {
                self.s
                    .as_ref()
                    .map(|s| tui_token_split(s))
                    .filter(|s| s.has_recovered)
                    .map(|s| s.recovered.total)
                    .unwrap_or(0.0)
            } else {
                0.0
            };
            self.draw_models(
                scr,
                models,
                payload
                    .as_ref()
                    .and_then(|value| value.get("models"))
                    .unwrap_or(&Value::Null),
                pal,
                cost_idx,
                recovered,
            );
        }
        if let Some(sessions) = layout.sessions {
            let rows = self.filtered_rows(tab);
            self.draw_table(scr, sessions, tab, &rows, pal);
        }
        if let Some(records) = layout.records {
            if tab == 0 {
                self.draw_records(
                    scr,
                    records,
                    payload
                        .as_ref()
                        .and_then(|value| value.get("records"))
                        .unwrap_or(&Value::Null),
                    payload
                        .as_ref()
                        .and_then(|value| value.get("activity"))
                        .unwrap_or(&Value::Null),
                    pal,
                );
            } else {
                self.draw_side_panel(scr, records, tab, pal);
            }
        }
    }

    fn draw(&mut self, scr: &mut Screen) {
        let h = scr.h;
        let w = scr.w;
        let g = glyphs();
        let pal = self.pal;
        let tab = self.tab;
        self.hot.clear();
        self.expire_status();

        scr.fill(0, 0, 1, w, pal.hdr);
        let brand = format!("{} OpenCode Dashboard", g.dot);
        let clock = Local::now().format("%a %d %b  %H:%M:%S").to_string();
        let clock_x = std::cmp::max(1, w - clen(&clock) - 2);
        scr.put(0, 1, &brand, pal.hdr.bold());
        let subtitle = format!("{} usage observatory", g.mid);
        let sub_x = 3 + clen(&brand);
        if sub_x + clen(&subtitle) < clock_x - 1 {
            scr.put(0, sub_x, &subtitle, pal.hdr_dim);
        }
        if clock_x > 1 + clen(&brand) {
            scr.put(0, clock_x, &clock, pal.hdr.bold());
        }

        let layout = tui_layout(w, h);
        self.mode = layout.mode.to_string();
        let short = layout.mode == "compact" || w < 64;
        let items = tui_tab_items(&self.visible);
        let mut x = 1;
        for (pos, (idx, name, short_name)) in items.iter().enumerate() {
            let label = if short { short_name } else { name };
            let text = if short {
                format!(" {}{} ", pos + 1, label)
            } else {
                format!(" {} {} ", pos + 1, label)
            };
            if x + clen(&text) > w - 1 {
                break;
            }
            let attr = if *idx == tab {
                pal.tab.bold()
            } else {
                pal.muted
            };
            scr.put(1, x, &text, attr);
            self.hot.push(Hotspot {
                x,
                y: 1,
                w: clen(&text),
                h: 1,
                act: Act::Tab(*idx),
            });
            x += clen(&text) + 1;
        }
        let hidden_count = 3 - self.visible.count();
        if hidden_count > 0 {
            let tag = format!("+{} hidden {} h", hidden_count, g.mid);
            if x + clen(&tag) <= w - 1 {
                scr.put(1, x, &tag, pal.warn);
                x += clen(&tag) + 1;
            }
        }
        let tabs_end = x;
        let rng = self.range_label();
        let right = format!("range {rng}");
        let live = format!("{} live", g.dot);
        let live_x = std::cmp::max(1, w - clen(&live) - 1);
        let right_x = live_x - clen(&right) - 3;
        if w >= 48 && right_x >= tabs_end + 2 {
            scr.put(1, right_x, &right, pal.dim);
            if live_x >= right_x + clen(&right) + 2 {
                scr.put(1, live_x, &live, pal.good.bold());
            }
        } else if w >= 20 && live_x >= tabs_end + 2 {
            scr.put(1, live_x, &live, pal.good.bold());
        }
        if !self.filter.is_empty() && w >= 48 {
            let tag = format!("filter:{}", tui_fit(&self.filter, 12, g.ell));
            let tag_x = right_x - clen(&tag) - 2;
            if tag_x >= tabs_end + 2 {
                scr.put(1, tag_x, &tag, pal.warn);
            }
        }

        if tab == TUI_SERVER_TAB {
            let sh = std::cmp::max(5, h - 4);
            self.draw_server(scr, 3, 1, sh, w - 2, &pal);
        } else if layout.mode == "compact" {
            self.draw_compact(scr, w, h, &pal);
        } else if tab == TUI_RECAP_TAB {
            let rh = (h - 5).clamp(3, 17);
            self.draw_recap(scr, 3, 1, rh, w - 2, &pal);
        } else {
            self.draw_body(scr, &layout, tab, &pal);
        }

        scr.put(
            h - 2,
            0,
            &g.h.repeat(std::cmp::max(0, w - 1) as usize),
            pal.muted,
        );
        self.draw_footer(scr, w, h, &pal);

        if let Some(m) = self.modal.as_mut() {
            if m.kind == "harness" {
                draw_harness_modal(scr, m, &self.visible, &pal, &mut self.hot);
            } else {
                draw_modal(scr, m, &pal, &mut self.hot);
            }
        }
    }

    /// Bottom bar rendered as real buttons: every entry is clickable and maps
    /// to the same action as its keyboard shortcut.
    fn draw_footer(&mut self, scr: &mut Screen, w: i64, h: i64, pal: &Palette) {
        let g = glyphs();
        let y = h - 1;
        let sep = format!(" {} ", g.mid);
        let sep_w = clen(&sep);

        if let Some(text) = self.search.as_ref() {
            let msg = format!("/ {}_   enter apply {} esc cancel", text, g.mid);
            scr.put(
                y,
                1,
                &tui_fit(&msg, std::cmp::max(0, w - 2) as usize, g.ell),
                pal.warn,
            );
            return;
        }

        let (right_msg, right_attr) = if self.loading {
            let spin = g.spin[self.spinner % g.spin.len()];
            (format!("{spin} refreshing…"), pal.acc)
        } else if !self.status.is_empty() {
            (
                tui_fit(&self.status, std::cmp::max(4, w / 2) as usize, g.ell),
                pal.warn,
            )
        } else if !self.filter.is_empty() {
            (
                format!(
                    "filter: {} {} esc clears",
                    tui_fit(&self.filter, 18, g.ell),
                    g.mid
                ),
                pal.warn,
            )
        } else {
            (self.msg.clone(), pal.good)
        };

        // The web button carries the longest label; shorten it in stages so
        // narrow terminals keep every other button rather than dropping them.
        let url_variants: Vec<String> = match &self.url {
            Some(url) => vec![
                format!("o {url}"),
                url.strip_prefix("http://")
                    .map(|u| format!("o {u}"))
                    .unwrap_or_else(|| format!("o {url}")),
                url.rsplit(':')
                    .next()
                    .map(|p| format!("o :{p}"))
                    .unwrap_or_else(|| format!("o {url}")),
            ],
            None => vec!["o web off".to_string()],
        };

        let mut url_idx = 0usize;
        let mut items: Vec<(String, Act, i32)> = vec![
            ("q quit".to_string(), Act::Quit, 100),
            ("r refresh".to_string(), Act::Refresh, 95),
            (url_variants[0].clone(), Act::OpenWeb, 90),
            ("t range".to_string(), Act::Range, 85),
            ("/ search".to_string(), Act::Search, 80),
            ("i insights".to_string(), Act::Insights, 75),
            ("? help".to_string(), Act::Help, 70),
            ("h harness".to_string(), Act::Harness, 65),
            ("s server".to_string(), Act::ServerTab, 40),
        ];

        let right_len = clen(&right_msg);
        let budget = w - if right_len > 0 { right_len + 3 } else { 1 };
        let width_of = |items: &Vec<(String, Act, i32)>| -> i64 {
            let labels: i64 = items.iter().map(|(l, _, _)| clen(l)).sum();
            let seps = if items.is_empty() {
                0
            } else {
                sep_w * (items.len() as i64 - 1)
            };
            labels + seps
        };

        // 1) shrink the URL label, 2) then drop the least important buttons.
        while width_of(&items) > budget && url_idx + 1 < url_variants.len() {
            url_idx += 1;
            items[2].0 = url_variants[url_idx].clone();
        }
        while width_of(&items) > budget && items.len() > 1 {
            let worst = items
                .iter()
                .enumerate()
                .filter(|(_, (_, _, p))| *p < 100)
                .min_by_key(|(_, (_, _, p))| *p)
                .map(|(i, _)| i);
            match worst {
                Some(i) => {
                    items.remove(i);
                }
                None => break,
            }
        }

        let mut x = 1;
        for (i, (label, act, _)) in items.iter().enumerate() {
            if i > 0 {
                scr.put(y, x, &sep, pal.muted);
                x += sep_w;
            }
            let attr = match act {
                Act::Quit => pal.bad,
                Act::Refresh => pal.acc,
                Act::OpenWeb => pal.acc2,
                Act::Range => pal.mag,
                Act::Help => pal.warn,
                _ => pal.muted,
            };
            scr.put(y, x, label, attr);
            self.hot.push(Hotspot {
                x,
                y,
                w: clen(label),
                h: 1,
                act: *act,
            });
            x += clen(label);
        }

        if right_len > 0 {
            let right_x = w - right_len - 1;
            if right_x > x {
                scr.put(y, right_x, &right_msg, right_attr);
            }
        }
    }

    /// Draws a clickable `[ label ]` button and returns the next free column.
    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        scr: &mut Screen,
        x: i64,
        y: i64,
        label: &str,
        act: Act,
        pal: &Palette,
        active: bool,
    ) -> i64 {
        let text = format!("[ {label} ]");
        let attr = if active { pal.acc.bold() } else { pal.dim };
        scr.put(y, x, &text, attr);
        self.hot.push(Hotspot {
            x,
            y,
            w: clen(&text),
            h: 1,
            act,
        });
        x + clen(&text)
    }

    fn draw_server(&mut self, scr: &mut Screen, y: i64, x: i64, hh: i64, ww: i64, pal: &Palette) {
        let g = glyphs();
        scr.box_(y, x, hh, ww, "Server control", pal.border, pal.acc.bold());
        let iw = ww - 4;
        if iw < 24 || hh < 7 {
            return;
        }
        let ix = x + 2;
        let running = self.server_running();
        let url = self
            .url
            .clone()
            .unwrap_or_else(|| "not running".to_string());

        let state = if running {
            format!("{} running", g.dot)
        } else {
            format!("{} stopped", g.dot)
        };
        let state_attr = if running { pal.good.bold() } else { pal.muted };
        scr.put(y + 1, ix, "status", pal.muted);
        scr.put(y + 1, ix + 9, &tui_fit(&state, 20, g.ell), state_attr);
        scr.put(y + 2, ix, "url", pal.muted);
        scr.put(
            y + 2,
            ix + 9,
            &tui_fit(&url, std::cmp::max(8, iw - 10) as usize, g.ell),
            pal.acc2.bold(),
        );

        scr.put(y + 3, ix, "port", pal.muted);
        match self.port_edit.clone() {
            Some(edit) => {
                scr.put(y + 3, ix + 9, &format!("{edit}_"), pal.warn.bold());
                scr.put(
                    y + 3,
                    ix + 11 + clen(&edit),
                    "enter apply · esc cancel",
                    pal.muted,
                );
            }
            None => {
                let port_txt = self.cfg.port.to_string();
                scr.put(y + 3, ix + 9, &port_txt, pal.value.bold());
                let mut bx = ix + 11 + clen(&port_txt);
                bx = self.button(scr, bx, y + 3, "-", Act::PortDec, pal, false);
                bx += 2;
                bx = self.button(scr, bx, y + 3, "+", Act::PortInc, pal, false);
                bx += 2;
                self.button(scr, bx, y + 3, "set", Act::PortEdit, pal, false);
            }
        }

        scr.put(y + 4, ix, "auto", pal.muted);
        self.button(
            scr,
            ix + 9,
            y + 4,
            if self.auto_start { "on" } else { "off" },
            Act::ServerAuto,
            pal,
            self.auto_start,
        );

        let cy = y + 6;
        let mut cx = ix;
        cx = self.button(scr, cx, cy, "start", Act::ServerStart, pal, !running);
        cx += 2;
        cx = self.button(scr, cx, cy, "stop", Act::ServerStop, pal, running);
        cx += 2;
        cx = self.button(scr, cx, cy, "restart", Act::ServerRestart, pal, false);
        cx += 2;
        self.button(scr, cx, cy, "open", Act::OpenWeb, pal, running);

        let hints = format!(
            "enter start/stop {} x restart {} p set port {} a auto {} s back",
            g.mid, g.mid, g.mid, g.mid
        );
        if y + 7 <= y + hh - 2 {
            scr.put(
                y + 7,
                ix,
                &tui_fit(&hints, std::cmp::max(8, iw) as usize, g.ell),
                pal.muted,
            );
        }
    }

    fn draw_loading(&self, scr: &mut Screen) {
        let h = scr.h;
        let w = scr.w;
        let g = glyphs();
        let pal = self.pal;
        scr.fill(0, 0, 1, w, pal.hdr);
        let brand = format!("{} OpenCode Dashboard", g.dot);
        scr.put(0, 1, &brand, pal.hdr.bold());
        let clock = Local::now().format("%H:%M:%S").to_string();
        scr.put(
            0,
            std::cmp::max(1, w - clen(&clock) - 2),
            &clock,
            pal.hdr.bold(),
        );
        let spin = g.spin[self.spinner % g.spin.len()];
        let msg = format!("{spin} Loading dashboard…");
        scr.put(
            std::cmp::max(0, h / 2),
            std::cmp::max(1, (w - clen(&msg)) / 2),
            &msg,
            pal.acc.bold(),
        );
        let shown: Vec<&str> = TUI_HARNESS_KEYS
            .iter()
            .enumerate()
            .filter(|(_, key)| self.visible.get(key))
            .map(|(i, _)| TUI_HARNESS_NAMES[i])
            .collect();
        let reading = match shown.len() {
            1 => format!("reading {} data", shown[0]),
            2 => format!("reading {} and {} data", shown[0], shown[1]),
            0 => "reading OpenCode data".to_string(),
            _ => format!("reading {}, {} and {} data", shown[0], shown[1], shown[2]),
        };
        let reading = tui_fit(&reading, std::cmp::max(8, w - 4) as usize, g.ell);
        scr.put(
            std::cmp::max(0, h / 2 + 2),
            std::cmp::max(1, (w - clen(&reading)) / 2),
            &reading,
            pal.muted,
        );
    }
}

fn draw_modal(scr: &mut Screen, m: &mut Modal, pal: &Palette, hot: &mut Vec<Hotspot>) {
    let g = glyphs();
    let h = scr.h;
    let w = scr.w;
    if w < 30 || h < 10 {
        return;
    }
    let mw = (w - 8).clamp(30, 92);
    let mh = (h - 4).clamp(8, 26);
    let my = std::cmp::max(0, (h - mh) / 2);
    let mx = std::cmp::max(0, (w - mw) / 2);
    let iw = mw - 4;
    let mut wrapped: Vec<(LineKind, String)> = Vec::new();
    for (style, text) in &m.lines {
        if *style == LineKind::Blank {
            wrapped.push((LineKind::Blank, String::new()));
            continue;
        }
        let parts = tui_wrap(text, iw as usize);
        if parts.is_empty() {
            wrapped.push((*style, String::new()));
        } else {
            for part in parts {
                wrapped.push((*style, part));
            }
        }
    }
    let visible = std::cmp::max(1, mh - 4);
    let max_scroll = std::cmp::max(0, wrapped.len() as i64 - visible);
    let scroll = (m.scroll as i64).clamp(0, max_scroll);
    m.scroll = scroll as usize;
    scr.fill(
        my + 1,
        mx + 1,
        mh - 2,
        mw - 2,
        St::new(Col::Def, Col::Def, false),
    );
    scr.box_(my, mx, mh, mw, &m.title, pal.acc.bold(), pal.acc.bold());
    for i in 0..visible {
        let idx = scroll + i;
        if idx >= wrapped.len() as i64 {
            break;
        }
        let (style, text) = &wrapped[idx as usize];
        if *style == LineKind::Blank {
            continue;
        }
        let attr = match style {
            LineKind::H => pal.acc.bold(),
            LineKind::T => pal.value.bold(),
            LineKind::K => pal.good.bold(),
            _ => pal.dim,
        };
        scr.put(my + 1 + i, mx + 2, &tui_fit(text, iw as usize, g.ell), attr);
    }
    let mut hint = "esc close".to_string();
    if wrapped.len() as i64 > visible {
        hint = format!(
            "esc close {} j/k scroll {} {}-{}/{}",
            g.mid,
            g.mid,
            scroll + 1,
            std::cmp::min(scroll + visible, wrapped.len() as i64),
            wrapped.len()
        );
    }
    scr.put(
        my + mh - 2,
        mx + 2,
        &tui_fit(&hint, iw as usize, g.ell),
        pal.muted,
    );
    hot.push(Hotspot {
        x: mx + 2,
        y: my + mh - 2,
        w: iw.min(clen(&hint)),
        h: 1,
        act: Act::ModalClose,
    });
}

fn draw_harness_modal(
    scr: &mut Screen,
    m: &Modal,
    visible: &Visibility,
    pal: &Palette,
    hot: &mut Vec<Hotspot>,
) {
    let g = glyphs();
    let h = scr.h;
    let w = scr.w;
    if w < 30 || h < 8 {
        return;
    }
    let mw = (w - 8).clamp(30, 46);
    let mh = 8;
    let my = std::cmp::max(0, (h - mh) / 2);
    let mx = std::cmp::max(0, (w - mw) / 2);
    let iw = mw - 4;
    scr.fill(
        my + 1,
        mx + 1,
        mh - 2,
        mw - 2,
        St::new(Col::Def, Col::Def, false),
    );
    scr.box_(my, mx, mh, mw, &m.title, pal.acc.bold(), pal.acc.bold());
    let sel = m.sel % TUI_HARNESS_KEYS.len();
    for (i, name) in TUI_HARNESS_NAMES.iter().enumerate() {
        let row = my + 1 + i as i64;
        if row > my + mh - 2 {
            break;
        }
        let shown = visible.get(TUI_HARNESS_KEYS[i]);
        let mark = if shown { "[x]" } else { "[ ]" };
        let cursor = if i == sel {
            format!("{} ", g.arrow)
        } else {
            "  ".to_string()
        };
        let attr = if i == sel {
            pal.value.bold()
        } else if !shown {
            pal.muted
        } else {
            pal.dim
        };
        scr.put(
            row,
            mx + 2,
            &tui_fit(&format!("{cursor}{mark} {name}"), iw as usize, g.ell),
            attr,
        );
        hot.push(Hotspot {
            x: mx + 2,
            y: row,
            w: iw,
            h: 1,
            act: Act::HarnessToggle(i),
        });
    }
    if my + 5 <= my + mh - 2 {
        scr.put(
            my + 5,
            mx + 2,
            &tui_fit("space/enter toggle   h/esc close", iw as usize, g.ell),
            pal.muted,
        );
    }
    if my + 6 <= my + mh - 2 {
        scr.put(
            my + 6,
            mx + 2,
            &tui_fit("hidden leave tabs + Recap · x = shown", iw as usize, g.ell),
            pal.muted,
        );
    }
}

// ---------------------------------------------------------------------------
// Runtime
// ---------------------------------------------------------------------------

fn open_chrome_window(url: &str) -> bool {
    if url.is_empty() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let chrome = std::path::Path::new("/Applications/Google Chrome.app");
        if chrome.is_dir() {
            let home = std::env::var("HOME").unwrap_or_default();
            let profile = format!("{home}/.cache/ocd-dashboard-chrome");
            let ok = std::process::Command::new("open")
                .args([
                    "-na",
                    "/Applications/Google Chrome.app",
                    "--args",
                    &format!("--app={url}"),
                    &format!("--user-data-dir={profile}"),
                    "--window-size=1280,1600",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
            if ok {
                return true;
            }
        }
    }
    #[cfg(windows)]
    {
        // Chrome at its standard Windows install locations, opened as an app window.
        let profile = std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("ocd-dashboard-chrome");
        let chrome = [
            std::env::var_os("ProgramFiles")
                .map(|p| std::path::PathBuf::from(p).join(r"Google\Chrome\Application\chrome.exe")),
            std::env::var_os("ProgramFiles(x86)")
                .map(|p| std::path::PathBuf::from(p).join(r"Google\Chrome\Application\chrome.exe")),
            std::env::var_os("LOCALAPPDATA")
                .map(|p| std::path::PathBuf::from(p).join(r"Google\Chrome\Application\chrome.exe")),
        ];
        for c in chrome.into_iter().flatten() {
            if !c.exists() {
                continue;
            }
            let args = [
                format!("--app={url}"),
                format!("--user-data-dir={}", profile.display()),
                "--window-size=1280,1600".to_string(),
            ];
            let ok = std::process::Command::new(&c)
                .args(&args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok();
            if ok {
                return true;
            }
        }
        // Fallback: open the URL in the default browser via the shell.
        let ok = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok();
        if ok {
            return true;
        }
    }
    for (cmd, args) in [("xdg-open", vec![url]), ("gio", vec!["open", url])] {
        let ok = std::process::Command::new(cmd)
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok();
        if ok {
            return true;
        }
    }
    false
}

impl Tui {
    fn cycle_range(&mut self) {
        self.range_idx = (self.range_idx + 1) % TUI_RANGES.len();
    }

    fn move_sel(&mut self, delta: i64) {
        let tab = self.tab;
        let rows = self.filtered_rows(tab);
        if rows.is_empty() {
            self.sel[tab] = 0;
            return;
        }
        let sel = self.sel[tab] as i64 + delta;
        self.sel[tab] = sel.clamp(0, rows.len() as i64 - 1) as usize;
    }

    fn open_detail(&mut self) {
        let tab = self.tab;
        if tab == TUI_RECAP_TAB {
            self.msg = "recap has no detail view".to_string();
            return;
        }
        if tab == TUI_SERVER_TAB {
            self.set_status("server controls are on this tab · enter starts/stops".to_string());
            return;
        }
        if self.mode == "compact" {
            self.msg = "session list hidden at this size — resize for details".to_string();
            return;
        }
        let rows = self.filtered_rows(tab);
        if rows.is_empty() {
            self.msg = "nothing to open".to_string();
            return;
        }
        let idx = self.sel[tab].min(rows.len() - 1);
        let row = rows[idx].clone();
        self.modal = Some(match tab {
            0 => self.session_modal(&row),
            1 => self.request_modal(&row),
            _ => self.cline_modal(&row),
        });
    }

    /// Perform an action triggered by either a key press or a mouse click.
    /// Returns false when the TUI should quit.
    fn perform(&mut self, act: Act) -> bool {
        match act {
            Act::Quit => return false,
            Act::Refresh => self.refresh(),
            Act::Range => self.cycle_range(),
            Act::Search => self.search = Some(String::new()),
            Act::Insights => self.modal = Some(self.insights_modal()),
            Act::Help => self.modal = Some(self.help_modal()),
            Act::Harness => {
                let mut m = Modal::new("harness", "Harnesses");
                m.sel = 0;
                self.modal = Some(m);
            }
            Act::ServerTab => {
                self.tab = TUI_SERVER_TAB;
            }
            Act::OpenWeb => self.open_web(),
            Act::Tab(idx) => {
                self.tab = idx;
                self.status.clear();
            }
            Act::Row(idx) => {
                let tab = self.tab;
                if tab < 3 {
                    // Double-click a row to open its detail view.
                    let repeat = matches!(self.last_click, Some((_, Act::Row(prev))) if prev == idx)
                        && self.last_click_at.elapsed() < Duration::from_millis(400);
                    self.last_click = Some((Instant::now(), Act::Row(idx)));
                    self.last_click_at = Instant::now();
                    self.sel[tab] = idx;
                    if repeat {
                        self.open_detail();
                    }
                }
            }
            Act::ModalClose => self.modal = None,
            Act::HarnessToggle(idx) => self.toggle_harness(idx),
            Act::ServerStart => self.start_server(0),
            Act::ServerStop => self.stop_server(),
            Act::ServerRestart => self.restart_server(),
            Act::ServerAuto => self.toggle_auto_start(),
            Act::PortDec => {
                let p = self.cfg.port.saturating_sub(1).max(1);
                self.set_port(p);
            }
            Act::PortInc => {
                let p = self.cfg.port.saturating_add(1);
                if p > 0 {
                    self.set_port(p);
                }
            }
            Act::PortEdit => {
                self.port_edit = Some(self.cfg.port.to_string());
                self.set_status("type a port, enter applies · esc cancels".to_string());
            }
        }
        true
    }

    fn open_web(&mut self) {
        if let Some(url) = self.url.clone() {
            if open_chrome_window(&url) {
                self.set_status(format!("opened {url}"));
            } else {
                self.set_status(format!("could not open a browser for {url}"));
            }
        } else {
            self.set_status(format!(
                "server is off — start it on the Server tab (port {})",
                self.cfg.port
            ));
        }
    }

    /// Mouse handling: click a hotspot, scroll lists, drag nothing.
    fn handle_mouse(&mut self, m: crossterm::event::MouseEvent) -> bool {
        use crossterm::event::{MouseButton, MouseEventKind};
        let x = m.column as i64;
        let y = m.row as i64;
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(h) = self.hot.iter().rev().find(|h| h.contains(x, y)).copied() {
                    return self.perform(h.act);
                }
                // Clicking outside a modal closes it.
                if self.modal.is_some() {
                    self.modal = None;
                }
            }
            MouseEventKind::ScrollUp => {
                self.scroll(-3);
            }
            MouseEventKind::ScrollDown => {
                self.scroll(3);
            }
            MouseEventKind::Drag(_) => {
                // Dragging selects rows in the active list.
                if let Some(h) = self.hot.iter().rev().find(|h| h.contains(x, y)).copied() {
                    if matches!(h.act, Act::Row(_)) {
                        return self.perform(h.act);
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn scroll(&mut self, delta: i64) {
        if let Some(m) = self.modal.as_mut() {
            if delta < 0 {
                m.scroll = m.scroll.saturating_sub((-delta) as usize);
            } else {
                m.scroll += delta as usize;
            }
            return;
        }
        if self.tab < 3 {
            self.move_sel(delta);
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return true;
        }
        let code = key.code;
        if self.port_edit.is_some() {
            match code {
                KeyCode::Esc => {
                    self.port_edit = None;
                    self.status.clear();
                }
                KeyCode::Enter => {
                    let text = self.port_edit.take().unwrap_or_default();
                    match text.trim().parse::<u16>() {
                        Ok(p) if p > 0 => self.set_port(p),
                        _ => self.set_status(format!("invalid port: {text}")),
                    }
                }
                KeyCode::Backspace => {
                    if let Some(s) = self.port_edit.as_mut() {
                        s.pop();
                    }
                }
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    if let Some(s) = self.port_edit.as_mut() {
                        if s.chars().count() < 5 {
                            s.push(c);
                        }
                    }
                }
                _ => {}
            }
            return true;
        }
        if self.search.is_some() {
            match code {
                KeyCode::Esc => self.search = None,
                KeyCode::Enter => {
                    self.filter = self.search.take().unwrap_or_default();
                    let tab = self.tab;
                    self.sel[tab] = 0;
                }
                KeyCode::Backspace => {
                    if let Some(s) = self.search.as_mut() {
                        s.pop();
                    }
                }
                KeyCode::Char(c) => {
                    if let Some(s) = self.search.as_mut() {
                        if (c as u32) >= 32 && (c as u32) < 127 && s.chars().count() < 40 {
                            s.push(c);
                        }
                    }
                }
                _ => {}
            }
            return true;
        }
        if self.modal.is_some() {
            let kind = self.modal.as_ref().map(|m| m.kind).unwrap_or("");
            if kind == "harness" {
                match code {
                    KeyCode::Esc
                    | KeyCode::Char('h')
                    | KeyCode::Char('H')
                    | KeyCode::Char('q')
                    | KeyCode::Char('Q') => {
                        self.modal = None;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        if let Some(m) = self.modal.as_mut() {
                            m.sel = (m.sel + TUI_HARNESS_KEYS.len() - 1) % TUI_HARNESS_KEYS.len();
                        }
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        if let Some(m) = self.modal.as_mut() {
                            m.sel = (m.sel + 1) % TUI_HARNESS_KEYS.len();
                        }
                    }
                    KeyCode::Char(' ') | KeyCode::Enter => {
                        let sel = self.modal.as_ref().map(|m| m.sel).unwrap_or(0);
                        self.toggle_harness(sel);
                    }
                    _ => {}
                }
                return true;
            }
            match code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => self.modal = None,
                KeyCode::Up | KeyCode::Char('k') => {
                    if let Some(m) = self.modal.as_mut() {
                        m.scroll = m.scroll.saturating_sub(1);
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if let Some(m) = self.modal.as_mut() {
                        m.scroll += 1;
                    }
                }
                KeyCode::PageUp => {
                    if let Some(m) = self.modal.as_mut() {
                        m.scroll = m.scroll.saturating_sub(8);
                    }
                }
                KeyCode::PageDown => {
                    if let Some(m) = self.modal.as_mut() {
                        m.scroll += 8;
                    }
                }
                _ => {}
            }
            return true;
        }
        match code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return false,
            KeyCode::Char('r') | KeyCode::Char('R') => self.refresh(),
            KeyCode::Char('o') | KeyCode::Char('O') | KeyCode::Char('w') | KeyCode::Char('W') => {
                self.open_web();
            }
            KeyCode::Char('t') | KeyCode::Char('T') => self.cycle_range(),
            KeyCode::Char('?') => self.modal = Some(self.help_modal()),
            KeyCode::Char('i') | KeyCode::Char('I') => self.modal = Some(self.insights_modal()),
            KeyCode::Char('h') | KeyCode::Char('H') => {
                let mut m = Modal::new("harness", "Harnesses");
                m.sel = 0;
                self.modal = Some(m);
            }
            KeyCode::Char('s') | KeyCode::Char('S') => {
                self.tab = TUI_SERVER_TAB;
            }
            KeyCode::Char('/') => self.search = Some(String::new()),
            KeyCode::Tab | KeyCode::Right => {
                self.tab = tui_next_tab(self.tab, 1, &self.visible);
            }
            KeyCode::Left => {
                self.tab = tui_next_tab(self.tab, -1, &self.visible);
            }
            KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                match tui_tab_for_key(c as i64, &self.visible) {
                    Some(idx) => self.tab = idx,
                    None => self.set_status("no tab there — press h to show a harness".to_string()),
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::PageUp => self.move_sel(-8),
            KeyCode::PageDown => self.move_sel(8),
            KeyCode::Home => self.move_sel(-1_000_000_000),
            KeyCode::End => self.move_sel(1_000_000_000),
            KeyCode::Enter => {
                if self.tab == TUI_SERVER_TAB {
                    if self.server_running() {
                        self.stop_server();
                    } else {
                        self.start_server(0);
                    }
                } else {
                    self.open_detail();
                }
            }
            KeyCode::Esc => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                }
            }
            KeyCode::Char('x') | KeyCode::Char('X') if self.tab == TUI_SERVER_TAB => {
                self.restart_server();
            }
            KeyCode::Char('a') | KeyCode::Char('A') if self.tab == TUI_SERVER_TAB => {
                self.toggle_auto_start();
            }
            KeyCode::Char('p') | KeyCode::Char('P') if self.tab == TUI_SERVER_TAB => {
                self.port_edit = Some(self.cfg.port.to_string());
                self.set_status("type a port, enter applies · esc cancels".to_string());
            }
            KeyCode::Char('-') if self.tab == TUI_SERVER_TAB => {
                let p = self.cfg.port.saturating_sub(1).max(1);
                self.set_port(p);
            }
            KeyCode::Char('+') | KeyCode::Char('=') if self.tab == TUI_SERVER_TAB => {
                let p = self.cfg.port.saturating_add(1);
                if p > 0 {
                    self.set_port(p);
                }
            }
            KeyCode::Char('c') | KeyCode::Char('C') if self.tab == TUI_SERVER_TAB => {
                self.start_server(0);
            }
            KeyCode::Char('z') | KeyCode::Char('Z') if self.tab == TUI_SERVER_TAB => {
                self.stop_server();
            }
            _ => {}
        }
        true
    }
}

pub fn run(cfg: Config) -> Result<(), String> {
    let mut tui = Tui::new(cfg.clone());
    tui.ensure_visible_tab();

    let mut out = stdout();
    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    execute!(
        out,
        terminal::EnterAlternateScreen,
        crossterm::cursor::Hide,
        event::EnableMouseCapture
    )
    .map_err(|e| e.to_string())?;

    let result = (|| -> Result<(), String> {
        let (w, h) = terminal::size().unwrap_or((80, 24));
        let mut scr = Screen::new(w as i64, h as i64);
        tui.draw_loading(&mut scr);
        scr.flush().map_err(|e| e.to_string())?;

        tui.load_data();

        if tui.auto_start {
            tui.start_server(11);
        } else {
            tui.status = "server auto-start disabled · open the Server tab".to_string();
        }

        loop {
            tui.poll_data();
            let (w, h) = terminal::size().unwrap_or((80, 24));
            if scr.w != w as i64 || scr.h != h as i64 {
                scr = Screen::new(w as i64, h as i64);
            } else {
                scr.clear();
            }
            tui.draw(&mut scr);
            scr.flush().map_err(|e| e.to_string())?;

            let mut pressed: Option<KeyEvent> = None;
            let mut mouse: Option<crossterm::event::MouseEvent> = None;
            match event::poll(Duration::from_millis(200)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(k)) => {
                        if k.kind != KeyEventKind::Release {
                            pressed = Some(k);
                        }
                    }
                    Ok(Event::Mouse(m)) => mouse = Some(m),
                    Ok(_) => {}
                    Err(e) => return Err(e.to_string()),
                },
                Ok(false) => {}
                Err(e) => return Err(e.to_string()),
            }
            if let Some(m) = mouse {
                if !tui.handle_mouse(m) {
                    break;
                }
            }
            if let Some(key) = pressed {
                if !tui.handle_key(key) {
                    break;
                }
            }
            // Auto-refresh independently of input so the TUI keeps updating
            // even while the user is moving the mouse or pressing keys.
            if tui.pending.is_empty() && tui.last.elapsed() > Duration::from_secs(30) {
                tui.refresh();
            }
        }
        Ok(())
    })();

    let _ = terminal::disable_raw_mode();
    let _ = execute!(
        out,
        event::DisableMouseCapture,
        terminal::LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    if let Some(app) = &tui.app {
        app.keep_alive
            .store(false, std::sync::atomic::Ordering::SeqCst);
        app.shutdown();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn day(offset: i64, tokens: f64) -> Value {
        let d = today() - chrono::Duration::days(offset);
        json!({"date": d.format("%Y-%m-%d").to_string(), "ti": tokens})
    }

    #[test]
    fn visibility_defaults_and_overrides() {
        assert_eq!(
            tui_initial_visibility(None),
            Visibility {
                opencode: true,
                router: false,
                cline: false
            }
        );
        assert_eq!(
            tui_initial_visibility(Some(
                &json!({"opencode": true, "router": false, "cline": true})
            )),
            Visibility {
                opencode: true,
                router: false,
                cline: true
            }
        );
        for corrupt in [json!("garbage"), json!([1, 2, 3]), json!({}), json!(42)] {
            assert_eq!(tui_initial_visibility(Some(&corrupt)), Visibility::all());
        }
        assert_eq!(
            tui_initial_visibility(Some(&json!(
                "{\"opencode\": false, \"router\": true, \"cline\": false}"
            ))),
            Visibility {
                opencode: false,
                router: true,
                cline: false
            }
        );
    }

    #[test]
    fn tab_helpers() {
        let all = Visibility::all();
        let oc = Visibility {
            opencode: true,
            router: false,
            cline: false,
        };
        let cx = Visibility {
            opencode: false,
            router: true,
            cline: false,
        };
        assert_eq!(tui_tab_order(&oc), vec![0, 3, 4]);
        assert_eq!(tui_tab_order(&all), vec![0, 1, 2, 3, 4]);
        assert_eq!(tui_tab_order(&cx), vec![1, 3, 4]);
        assert_eq!(
            tui_tab_items(&all),
            vec![
                (0, "OpenCode", "OC"),
                (1, "Codex", "CX"),
                (2, "Cline", "CL"),
                (3, "Recap", "RC"),
                (4, "Server", "SV")
            ]
        );
        assert_eq!(tui_tab_for_key('1' as i64, &oc), Some(0));
        assert_eq!(tui_tab_for_key('2' as i64, &oc), Some(3));
        assert_eq!(tui_tab_for_key('3' as i64, &oc), Some(4));
        assert_eq!(tui_tab_for_key('4' as i64, &oc), None);
        assert_eq!(tui_tab_for_key('9' as i64, &all), None);
        assert_eq!(tui_tab_for_key('x' as i64, &all), None);
        assert_eq!(tui_next_tab(4, 1, &oc), 0);
        assert_eq!(tui_next_tab(0, -1, &oc), 4);
        assert_eq!(tui_next_tab(3, 1, &oc), 4);
        assert_eq!(tui_next_tab(4, -1, &oc), 3);
    }

    #[test]
    fn token_split_legacy_and_separate() {
        let legacy = json!({
            "totals": {
                "tokens_input": 700, "tokens_output": 300,
                "tokens_reasoning": 100, "tokens_cache_read": 60,
                "tokens_cache_write": 40, "tokens_total": 1200, "cost": 1.5
            },
            "recovered": {
                "tokens_total": 1000, "tokens_input": 600, "tokens_output": 250,
                "tokens_reasoning": 50, "tokens_cache": 100
            }
        });
        let split = tui_token_split(&legacy);
        assert_eq!(split.recorded.total, 200.0);
        assert_eq!(split.recorded.input, 100.0);
        assert_eq!(split.recorded.output, 50.0);
        assert_eq!(split.recorded.reasoning, 50.0);
        assert_eq!(split.recorded.cache, 0.0);
        assert_eq!(split.recorded.cost, 1.5);
        assert_eq!(split.recovered.total, 1000.0);

        let separate = json!({
            "totals": {
                "tokens_input": 5000, "tokens_output": 0, "tokens_reasoning": 0,
                "tokens_cache_read": 0, "tokens_cache_write": 0,
                "tokens_total": 5000, "tokens_total_recorded": 5000, "cost": 2.0
            },
            "recovered": {"tokens_total": 1000, "tokens_input": 1000, "included_in_totals": false}
        });
        let split = tui_token_split(&separate);
        assert_eq!(split.recorded.total, 5000.0);
        assert_eq!(split.recovered.total, 1000.0);
        assert!(split.has_recovered);

        for payload in [Value::Null, json!({}), json!({"totals": null})] {
            let split = tui_token_split(&payload);
            assert!(!split.has_recovered);
            assert_eq!(split.recorded.total, 0.0);
        }
    }

    #[test]
    fn visible_models_and_badges() {
        let models = json!([
            ["claude-sonnet", 10, 900, 5, 4, 3, 2, 0.5],
            ["Other", 1, 1_000_000, 0, 0, 0, 0, 0.0],
            ["free-model", 2, 10, 0, 0, 0, 0, 0.0]
        ]);
        let names: Vec<String> = tui_visible_models(&models).iter().map(row_name).collect();
        assert_eq!(names, vec!["claude-sonnet", "free-model"]);
        assert_eq!(tui_model_badge(&models[0], 7), "");
        assert_eq!(tui_model_badge(&models[1], 7), "");
        assert_eq!(tui_model_badge(&models[2], 7), "free");
        assert_eq!(tui_free_model_count(&models, 7), 1);
        assert_eq!(tui_fmt_cost(0.0), "$0");
        assert_eq!(tui_fmt_cost(0.0042), "$0.0042");
        assert_eq!(tui_fmt_cost(1234.5), "$1,234.50");
    }

    #[test]
    fn forecast_and_header() {
        let rows: Vec<Value> = (0..7).map(|i| day(i, 10.0)).collect();
        let arr = Value::Array(rows);
        let fc = tui_forecast(&arr, 7, 7, Some(today()));
        assert!(fc.ok);
        assert_eq!(fc.avg, 10.0);
        assert_eq!(fc.projected, 70.0);
        assert_eq!(fc.basis, 7);

        let gaps = Value::Array(vec![day(0, 70.0), day(6, 70.0)]);
        let fc = tui_forecast(&gaps, 7, 7, Some(today()));
        assert_eq!(fc.avg, 20.0);
        assert_eq!(fc.projected, 140.0);
        assert_eq!(fc.basis, 2);

        let empty = tui_forecast(&Value::Null, 7, 7, Some(today()));
        assert!(!empty.ok);

        let fc = Forecast {
            ok: true,
            window: 7,
            horizon: 7,
            avg: 10.0,
            projected: 70.0,
            ..Default::default()
        };
        for width in [20, 32, 60] {
            assert!(
                tui_chart_header(1200.0, 300.0, 7, &fc, width)
                    .chars()
                    .count()
                    <= width as usize
            );
        }
        assert!(tui_chart_header(1200.0, 300.0, 7, &fc, 60).contains("next 7d"));
        let failed = Forecast {
            ok: false,
            ..Default::default()
        };
        assert!(!tui_chart_header(1200.0, 300.0, 7, &failed, 60).contains("next 7d"));
    }

    #[test]
    fn insight_rows_and_period_totals() {
        let structured = json!({
            "insight_cards": [
                {"title": "Biggest day", "value": "12.3K", "detail": "Oct 12"},
                {"title": "", "value": "", "detail": ""},
                "not a card",
                {"title": "Cache", "value": "41%", "detail": ""}
            ]
        });
        let rows = tui_insight_rows(&structured);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].title, "Biggest day");
        assert_eq!(rows[1].title, "Cache");

        let legacy = json!({"insights": ["first insight", null, "   ", "second insight"]});
        let rows = tui_insight_rows(&legacy);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].detail, "first insight");
        assert_eq!(rows[1].detail, "second insight");

        let rec = json!({
            "recovered": {"tokens_total": 1000, "included_in_totals": false},
            "insight_cards": [{"title": "Biggest day", "value": "12.3K"}]
        });
        let rows = tui_insight_rows(&rec);
        assert_eq!(rows[0].title, "Recovered history");
        assert_eq!(rows[0].value, "1.0K");
        assert_eq!(rows[1].title, "Biggest day");

        let stats = json!({
            "days": [
                {"ti": 10, "to": 5, "tr": 1, "cache": 4, "sessions": 1, "msgs": 2, "cost": 0.1},
                {"ti": 20, "to": 0, "tr": 0, "cache": 0, "sessions": 2, "msgs": 3, "cost": 0.2}
            ]
        });
        let p = tui_period_totals(&stats, 0);
        assert_eq!(p.tokens_total, 40.0);
        assert_eq!(p.sessions, 3);
        assert_eq!(p.messages, 5);
        assert_eq!(p.days_used, 2);
        assert_eq!(tui_period_totals(&stats, 1).tokens_total, 20.0);
    }

    #[test]
    fn scale_heat_fit_wrap() {
        assert_eq!(tui_scale_blocks(&[1.0, 2.0, 3.0], 5), vec![1.0, 2.0, 3.0]);
        assert_eq!(tui_scale_blocks(&[1.0, 2.0, 3.0, 4.0], 2), vec![3.0, 7.0]);
        assert_eq!(tui_heat(0.0, 10.0), 0);
        assert_eq!(tui_heat(2.4, 10.0), 1);
        assert_eq!(tui_heat(5.0, 10.0), 3);
        assert_eq!(tui_heat(9.0, 10.0), 4);
        assert_eq!(tui_fit("abcdef", 4, "…"), "abc…");
        assert_eq!(tui_fit("abc", 4, "…"), "abc");
        let lines = tui_wrap("the quick brown fox", 10);
        assert!(lines.iter().all(|l| l.chars().count() <= 10));
        assert_eq!(
            lines
                .join(" ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            "the quick brown fox"
        );
    }

    #[test]
    fn hotspot_hit_testing() {
        let h = Hotspot {
            x: 10,
            y: 5,
            w: 4,
            h: 1,
            act: Act::Refresh,
        };
        assert!(h.contains(10, 5));
        assert!(h.contains(13, 5));
        assert!(!h.contains(14, 5));
        assert!(!h.contains(10, 6));
        assert!(!h.contains(9, 5));
    }

    #[test]
    fn idle_poll_keeps_refresh_clock_running() {
        let cfg = Config {
            db: std::env::temp_dir().join("ocd-tui-test-nonexistent.db"),
            ..Config::default()
        };
        let mut tui = Tui::new(cfg);
        tui.last = Instant::now() - Duration::from_secs(60);
        for _ in 0..5 {
            tui.poll_data();
        }
        assert!(tui.last.elapsed() >= Duration::from_secs(60));
    }

    #[test]
    fn server_lifecycle_controls_port_and_prefs() {
        let cfg = Config {
            db: std::env::temp_dir().join("ocd-tui-test-nonexistent.db"),
            port: 18921,
            ..Config::default()
        };
        let mut tui = Tui::new(cfg);

        assert!(!tui.server_running());
        tui.start_server(0);
        assert!(tui.server_running());
        assert!(tui
            .url
            .as_deref()
            .unwrap_or("")
            .starts_with("http://127.0.0.1:"));
        assert_eq!(tui.cfg.port, 18921);

        // Changing the port while running restarts the server on the new port.
        tui.set_port(18922);
        assert!(tui.server_running());
        assert_eq!(tui.cfg.port, 18922);
        assert!(tui.url.as_deref().unwrap_or("").ends_with(":18922"));

        // Stopping releases the port, so it can be bound again right away.
        tui.stop_server();
        assert!(!tui.server_running());
        assert!(tui.url.is_none());
        tui.start_server(0);
        assert!(tui.server_running());
        assert_eq!(tui.cfg.port, 18922);

        // Auto-start toggles and is persisted.
        assert!(tui.auto_start);
        tui.toggle_auto_start();
        assert!(!tui.auto_start);
        tui.toggle_auto_start();
        assert!(tui.auto_start);

        // Port 0 is rejected.
        tui.set_port(0);
        assert_eq!(tui.cfg.port, 18922);

        tui.stop_server();
    }

    #[test]
    fn status_messages_expire_back_to_updated_stamp() {
        let cfg = Config {
            db: std::env::temp_dir().join("ocd-tui-test-nonexistent.db"),
            ..Config::default()
        };
        let mut tui = Tui::new(cfg);
        tui.set_status("hello");
        assert_eq!(tui.status, "hello");
        tui.expire_status();
        assert_eq!(tui.status, "hello");
        tui.status_at = Instant::now() - Duration::from_secs(10);
        tui.expire_status();
        assert!(tui.status.is_empty());
    }

    #[test]
    fn layout_modes() {
        assert_eq!(tui_layout(150, 45).mode, "wide");
        assert_eq!(tui_layout(90, 30).mode, "medium");
        assert_eq!(tui_layout(70, 30).mode, "narrow");
        assert_eq!(tui_layout(40, 10).mode, "compact");
        let wide = tui_layout(150, 45);
        assert!(wide.chart.is_some());
        assert!(wide.models.is_some());
        assert!(wide.sessions.is_some());
        assert!(wide.records.is_some());
    }
}
