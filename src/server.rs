//! Loopback HTTP server. Serves the same HTML page and JSON endpoints as the
//! Python dashboard.

use crate::cline::{blank_cline_stats, cached_cline_stats};
use crate::config::{Caches, Config};
use crate::opencode::{blank_stats, cached_local_stats, connect_ro, db_worktrees, session_prompts};
use crate::router::{blank_router_stats, cached_router_stats};
use crate::util::{iso_now, json_html};
use serde_json::json;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Response, Server};

const PAGE: &str = include_str!("../assets/page.html");

/// How many times to retry binding a port before giving up on it.
const BIND_ATTEMPTS: usize = 8;
/// Briefly retry an occupied port because a just-stopped listener may still
/// be releasing it on Windows.
const ADDR_IN_USE_ATTEMPTS: usize = 4;
/// Delay between bind attempts.
const BIND_RETRY_MS: u64 = 25;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub struct App {
    pub cfg: Config,
    pub caches: Caches,
    pub quiet: AtomicBool,
    pub keep_alive: AtomicBool,
    pub stopped: AtomicBool,
    last_request: Mutex<f64>,
    windows: Mutex<HashMap<String, f64>>,
    had_window: AtomicBool,
    close_gen: AtomicU64,
    server: Mutex<Option<Arc<Server>>>,
    pub url: Mutex<Option<String>>,
}

impl App {
    pub fn new(cfg: Config, caches: Caches) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            caches,
            quiet: AtomicBool::new(false),
            keep_alive: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            last_request: Mutex::new(now_secs()),
            windows: Mutex::new(HashMap::new()),
            had_window: AtomicBool::new(false),
            close_gen: AtomicU64::new(0),
            server: Mutex::new(None),
            url: Mutex::new(None),
        })
    }

    fn touch(&self, wid: Option<&str>) {
        let now = now_secs();
        *self.last_request.lock().unwrap() = now;
        if let Some(wid) = wid.filter(|w| !w.is_empty()) {
            self.windows.lock().unwrap().insert(wid.to_string(), now);
            self.had_window.store(true, Ordering::SeqCst);
        }
    }

    fn cancel_close(&self) {
        self.close_gen.fetch_add(1, Ordering::SeqCst);
    }

    fn arm_close(self: &Arc<Self>) {
        let token = self.close_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let app = self.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(3));
            if app.close_gen.load(Ordering::SeqCst) == token
                && !app.keep_alive.load(Ordering::SeqCst)
            {
                app.shutdown();
            }
        });
    }

    pub fn shutdown(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Some(server) = self.server.lock().unwrap().as_ref() {
            server.unblock();
        }
        // Drop the listener so the port is released immediately and a restart
        // on the same port can bind straight away.
        *self.server.lock().unwrap() = None;
        *self.url.lock().unwrap() = None;
    }

    pub fn start_idle_monitor(self: &Arc<Self>, idle_timeout: u64) {
        let app = self.clone();
        thread::spawn(move || loop {
            if app.stopped.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_secs(5));
            if app.stopped.load(Ordering::SeqCst) {
                return;
            }
            let now = now_secs();
            let last = *app.last_request.lock().unwrap();
            let windowless =
                app.had_window.load(Ordering::SeqCst) && app.windows.lock().unwrap().is_empty();
            let stop = (idle_timeout > 0 && now - last > idle_timeout as f64)
                || (windowless && now - last > 120.0);
            if stop {
                app.shutdown();
                return;
            }
        });
    }
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap()
}

fn send(req: tiny_http::Request, code: u16, ctype: &str, body: Vec<u8>) {
    let len = body.len();
    let response = Response::from_data(body)
        .with_status_code(code)
        .with_header(header("Content-Type", ctype))
        .with_header(header("Content-Length", &len.to_string()))
        .with_header(header("Cache-Control", "no-store"));
    let _ = req.respond(response);
}

fn netloc(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    Some(rest.split(['/', '?', '#']).next().unwrap_or(""))
}

fn check_origin(req: &tiny_http::Request) -> bool {
    let origin = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Origin"))
        .map(|h| h.value.as_str().to_string());
    let Some(origin) = origin else { return true };
    let host = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Host"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();
    match netloc(&origin) {
        Some(loc) => !loc.is_empty() && loc == host,
        None => false,
    }
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or("");
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

fn path_of(url: &str) -> &str {
    url.split(['?', '#']).next().unwrap_or(url)
}

fn worktrees(app: &App) -> Vec<(String, String)> {
    db_worktrees(&app.cfg.db)
}

fn handle(app: &Arc<App>, req: tiny_http::Request) {
    let url = req.url().to_string();
    let path = path_of(&url).to_string();
    let method = req.method().clone();
    if method == Method::Post && !check_origin(&req) {
        send(req, 403, "text/plain", b"forbidden".to_vec());
        return;
    }
    match method {
        Method::Get => {
            app.cancel_close();
            let wid = query_param(&url, "wid").or_else(|| {
                req.headers()
                    .iter()
                    .find(|h| h.field.equiv("X-Window-Id"))
                    .map(|h| h.value.as_str().to_string())
            });
            app.touch(wid.as_deref());
            if path == "/" || path == "/index.html" {
                let local = match cached_local_stats(&app.cfg, &app.caches) {
                    Ok(v) => json_html(&v),
                    Err(e) => json_html(&blank_stats(
                        Some(&e),
                        Some("Could not read the local database."),
                    )),
                };
                let wt = worktrees(app);
                let router = match cached_router_stats(&app.cfg, &app.caches, &wt) {
                    Ok(v) => json_html(&v),
                    Err(e) => json_html(&blank_router_stats(Some(&e))),
                };
                let cline = match cached_cline_stats(&app.cfg, &app.caches, &wt) {
                    Ok(v) => json_html(&v),
                    Err(e) => json_html(&blank_cline_stats(Some(&e))),
                };
                let body = PAGE
                    .replace("__DATA__", &local)
                    .replace("__ROUTER__", &router)
                    .replace("__CLINE__", &cline);
                send(req, 200, "text/html; charset=utf-8", body.into_bytes());
            } else if let Some(sid) = path.strip_prefix("/api/session/") {
                if sid.is_empty() {
                    send(
                        req,
                        404,
                        "application/json",
                        b"{\"error\":\"missing session id\"}".to_vec(),
                    );
                    return;
                }
                match connect_ro(&app.cfg.db) {
                    Ok(con) => {
                        let prompts = session_prompts(&con, sid);
                        let body = serde_json::to_vec(&json!({"prompts": prompts}))
                            .unwrap_or_else(|_| b"{\"prompts\":[]}".to_vec());
                        send(req, 200, "application/json", body);
                    }
                    Err(e) => {
                        let body = serde_json::to_vec(&json!({"error": e}))
                            .unwrap_or_else(|_| b"{\"error\":\"failed\"}".to_vec());
                        send(req, 404, "application/json", body);
                    }
                }
            } else if path.starts_with("/api/stats") {
                let body = match cached_local_stats(&app.cfg, &app.caches) {
                    Ok(value) => serde_json::to_vec(value.as_ref()),
                    Err(e) => serde_json::to_vec(&blank_stats(Some(&e), None)),
                }
                .unwrap_or_else(|_| b"{}".to_vec());
                send(req, 200, "application/json", body);
            } else if path.starts_with("/api/router") {
                let wt = worktrees(app);
                let body = match cached_router_stats(&app.cfg, &app.caches, &wt) {
                    Ok(value) => serde_json::to_vec(value.as_ref()),
                    Err(e) => serde_json::to_vec(&blank_router_stats(Some(&e))),
                }
                .unwrap_or_else(|_| b"{}".to_vec());
                send(req, 200, "application/json", body);
            } else if path.starts_with("/api/cline") {
                let wt = worktrees(app);
                let body = match cached_cline_stats(&app.cfg, &app.caches, &wt) {
                    Ok(value) => serde_json::to_vec(value.as_ref()),
                    Err(e) => serde_json::to_vec(&blank_cline_stats(Some(&e))),
                }
                .unwrap_or_else(|_| b"{}".to_vec());
                send(req, 200, "application/json", body);
            } else {
                send(req, 404, "text/plain", b"not found".to_vec());
            }
        }
        Method::Post => {
            if path == "/api/close" {
                let wid = query_param(&url, "wid").unwrap_or_default();
                send(req, 200, "text/plain", b"bye".to_vec());
                if !wid.is_empty() {
                    app.windows.lock().unwrap().remove(&wid);
                }
                let now = now_secs();
                let others = app
                    .windows
                    .lock()
                    .unwrap()
                    .values()
                    .any(|last| now - *last < 90.0);
                if app.keep_alive.load(Ordering::SeqCst) {
                    return;
                }
                if !others {
                    app.arm_close();
                }
            } else {
                send(req, 404, "text/plain", b"not found".to_vec());
            }
        }
        _ => {
            send(req, 404, "text/plain", b"not found".to_vec());
        }
    }
    if !app.quiet.load(Ordering::SeqCst) {
        println!("[{}] {} {}", iso_now(), method, url);
    }
}

/// Bind a TCP listener with the platform's recommended reuse semantics.
///
/// On Unix we set `SO_REUSEADDR` so a restarted server can reclaim its port
/// while connections from the previous run are still in `TIME_WAIT`. On
/// Windows we leave it unset, because there it would let another process
/// hijack a live port.
fn bind_listener(addr: SocketAddr) -> std::io::Result<TcpListener> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    let sock_addr: socket2::SockAddr = addr.into();
    socket.bind(&sock_addr)?;
    socket.listen(1024)?;
    Ok(socket.into())
}

fn bind(port: u16, cfg: &Config, caches: Caches) -> Result<Arc<App>, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    // A server that was just stopped closes its listener asynchronously, so the
    // port can still be held for a few milliseconds. Retry briefly instead of
    // failing the restart outright.
    let mut last_err = String::new();
    let mut addr_in_use_attempts = 0usize;
    for attempt in 0..BIND_ATTEMPTS {
        match bind_listener(addr) {
            Ok(listener) => {
                // Hand the listener straight to tiny_http: no probe-then-rebind
                // race, and the socket keeps the reuse flags we set above.
                let server = Server::from_listener(listener, None).map_err(
                    |e: Box<dyn std::error::Error + Send + Sync + 'static>| e.to_string(),
                )?;
                let app = App::new(cfg.clone(), caches);
                *app.server.lock().unwrap() = Some(Arc::new(server));
                *app.url.lock().unwrap() = Some(format!("http://127.0.0.1:{port}"));
                return Ok(app);
            }
            Err(e) => {
                last_err = e.to_string();
                if e.kind() == std::io::ErrorKind::AddrInUse {
                    addr_in_use_attempts += 1;
                    if addr_in_use_attempts >= ADDR_IN_USE_ATTEMPTS {
                        break;
                    }
                }
                if attempt + 1 < BIND_ATTEMPTS {
                    thread::sleep(Duration::from_millis(BIND_RETRY_MS));
                }
            }
        }
    }
    Err(last_err)
}

/// Bind the first free port in `[port, port+walk]`.
pub fn start(cfg: Config, caches: Caches, port: u16, walk: usize) -> Result<Arc<App>, String> {
    let mut last_err = String::new();
    for offset in 0..=walk {
        let p = match port.checked_add(offset as u16) {
            Some(p) => p,
            None => break,
        };
        match bind(p, &cfg, caches.clone()) {
            Ok(app) => return Ok(app),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Blocking accept loop. Returns when the server is unblocked.
pub fn serve(app: Arc<App>) {
    let server = app.server.lock().unwrap().clone();
    let Some(server) = server else { return };
    for request in server.incoming_requests() {
        let app = app.clone();
        thread::spawn(move || handle(&app, request));
    }
}

pub fn launch(
    cfg: Config,
    caches: Caches,
    port: u16,
    walk: usize,
    quiet: bool,
    keep_alive: bool,
    idle_timeout: u64,
) -> Result<(Arc<App>, std::thread::JoinHandle<()>), String> {
    let app = start(cfg, caches, port, walk)?;
    app.quiet.store(quiet, Ordering::SeqCst);
    app.keep_alive.store(keep_alive, Ordering::SeqCst);
    app.start_idle_monitor(idle_timeout);
    let app2 = app.clone();
    let handle = thread::spawn(move || serve(app2));
    Ok((app, handle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_extraction() {
        assert_eq!(
            query_param("/api/close?wid=abc", "wid"),
            Some("abc".to_string())
        );
        assert_eq!(path_of("/api/close?wid=abc"), "/api/close");
        assert_eq!(netloc("http://127.0.0.1:8765/x"), Some("127.0.0.1:8765"));
    }

    #[test]
    fn page_has_placeholders() {
        assert!(PAGE.contains("__DATA__"));
        assert!(PAGE.contains("__ROUTER__"));
        assert!(PAGE.contains("__CLINE__"));
    }
}
