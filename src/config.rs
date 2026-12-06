use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct Config {
    pub db: PathBuf,
    pub router_events: PathBuf,
    pub router_limits: PathBuf,
    pub cline_dir: PathBuf,
    pub recovered_setting: Option<i64>,
    pub quiet: bool,
    pub port: u16,
    pub idle_timeout: u64,
    pub tui: bool,
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(""))
}

impl Default for Config {
    fn default() -> Self {
        let home = home();
        Self {
            db: home.join(".local/share/opencode/opencode.db"),
            router_events: home.join(".codex/codex-router/usage-events.jsonl"),
            router_limits: home.join(".codex/codex-router/rate-limits.json"),
            cline_dir: home.join(".cline/data"),
            recovered_setting: None,
            quiet: false,
            port: 8765,
            idle_timeout: 0,
            tui: false,
        }
    }
}

#[derive(Default)]
pub struct Caches {
    pub local: Mutex<Option<(String, Arc<Value>)>>,
    pub router: Mutex<Option<(String, Arc<Value>)>>,
    pub cline: Mutex<Option<(String, Arc<Value>)>>,
}

impl Clone for Caches {
    fn clone(&self) -> Self {
        Self {
            local: Mutex::new(self.local.lock().unwrap().clone()),
            router: Mutex::new(self.router.lock().unwrap().clone()),
            cline: Mutex::new(self.cline.lock().unwrap().clone()),
        }
    }
}

impl Caches {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        *self.local.lock().unwrap() = None;
        *self.router.lock().unwrap() = None;
        *self.cline.lock().unwrap() = None;
    }
}
