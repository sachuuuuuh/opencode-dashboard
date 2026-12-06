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

/// Resolve the user's home/profile directory on any OS.
/// Windows does not set `HOME` by default, so we fall back to `USERPROFILE`
/// (and `HOMEDRIVE` + `HOMEPATH`) before `HOME`.
fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .or_else(
                || match (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH")) {
                    (Some(d), Some(p)) => Some(PathBuf::from(d).join(p)),
                    _ => None,
                },
            )
            .unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default()
    }
}

/// Locate OpenCode's SQLite database on the current machine.
/// On Windows OpenCode can live in several places, so probe the known ones
/// and return the first that actually exists.
fn default_opencode_db() -> PathBuf {
    let home = home_dir();
    #[cfg(windows)]
    {
        let candidates = [
            home.join(".opencode").join("opencode.db"),
            home.join("AppData")
                .join("Roaming")
                .join("OpenCode")
                .join("opencode.db"),
            home.join("AppData")
                .join("Local")
                .join("OpenCode")
                .join("opencode.db"),
            home.join(".local")
                .join("share")
                .join("opencode")
                .join("opencode.db"),
        ];
        for c in &candidates {
            if c.exists() {
                return c.clone();
            }
        }
        candidates[0].clone()
    }
    #[cfg(not(windows))]
    {
        home.join(".local/share/opencode/opencode.db")
    }
}

/// Return the first existing path, or the first candidate as a fallback.
#[cfg(windows)]
fn first_existing(candidates: &[PathBuf]) -> PathBuf {
    for c in candidates {
        if c.exists() {
            return c.clone();
        }
    }
    candidates.first().cloned().unwrap_or_default()
}

/// Codex Router file, probing the likely locations on each OS.
fn default_router_file(name: &str) -> PathBuf {
    let home = home_dir();
    #[cfg(windows)]
    {
        let mut candidates = vec![home.join(".codex").join("codex-router").join(name)];
        if let Some(appdata) = std::env::var_os("APPDATA") {
            candidates.push(
                PathBuf::from(appdata)
                    .join("Codex")
                    .join("codex-router")
                    .join(name),
            );
        }
        first_existing(&candidates)
    }
    #[cfg(not(windows))]
    {
        home.join(".codex").join("codex-router").join(name)
    }
}

/// Cline Desktop data directory, probing the likely locations on each OS.
fn default_cline_dir() -> PathBuf {
    let home = home_dir();
    #[cfg(windows)]
    {
        let mut candidates = vec![home.join(".cline").join("data")];
        if let Some(appdata) = std::env::var_os("APPDATA") {
            candidates.push(PathBuf::from(appdata).join("Cline").join("data"));
        }
        first_existing(&candidates)
    }
    #[cfg(not(windows))]
    {
        home.join(".cline").join("data")
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            db: default_opencode_db(),
            router_events: default_router_file("usage-events.jsonl"),
            router_limits: default_router_file("rate-limits.json"),
            cline_dir: default_cline_dir(),
            recovered_setting: None,
            quiet: false,
            port: 8765,
            idle_timeout: 0,
            tui: true,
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
