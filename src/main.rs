mod cline;
mod config;
mod opencode;
mod router;
mod server;
mod tui;
mod util;

use config::Config;
use std::io::IsTerminal;
use std::process::ExitCode;

fn usage() {
    println!(
        "OpenCode usage dashboard (Rust)\n\n\
Usage: opencode-dashboard [DB] [OPTIONS]\n\n\
Arguments:\n  DB                       path to opencode.db (default: auto-detected OpenCode DB)\n\n\
Options:\n  --port PORT              HTTP port to serve on (default 8765)\n  \
--idle-timeout SECONDS   shut down after SECONDS with no requests (0 = off)\n  \
--quiet                  suppress per-request logging\n  \
--tui                    run the terminal UI (default)\n  \
--web                    run the web server only, without the terminal UI\n  \
--router-events PATH     path to Codex Router usage-events.jsonl\n  \
--router-limits PATH     path to Codex Router rate-limits.json\n  \
--cline-dir PATH         path to Cline Desktop data dir\n  \
--recovered-tokens N     recovered OpenCode tokens (metadata only; 0 disables)\n  \
-V, --version            show version\n  \
-h, --help               show this help"
    );
}

fn parse_args() -> Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1).peekable();
    let mut positional = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("opencode-dashboard {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "--tui" => cfg.tui = true,
            "--web" => cfg.tui = false,
            "--quiet" => cfg.quiet = true,
            "--port" => {
                let v = args.next().ok_or("--port needs a value")?;
                cfg.port = v.parse().map_err(|_| "invalid --port")?;
            }
            "--idle-timeout" => {
                let v = args.next().ok_or("--idle-timeout needs a value")?;
                cfg.idle_timeout = v.parse().map_err(|_| "invalid --idle-timeout")?;
            }
            "--router-events" => {
                let v = args.next().ok_or("--router-events needs a value")?;
                cfg.router_events = v.into();
            }
            "--router-limits" => {
                let v = args.next().ok_or("--router-limits needs a value")?;
                cfg.router_limits = v.into();
            }
            "--cline-dir" => {
                let v = args.next().ok_or("--cline-dir needs a value")?;
                cfg.cline_dir = v.into();
            }
            "--recovered-tokens" => {
                let v = args.next().ok_or("--recovered-tokens needs a value")?;
                cfg.recovered_setting = Some(v.parse().map_err(|_| "invalid --recovered-tokens")?);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option: {other}"));
            }
            other => {
                if positional {
                    return Err(format!("unexpected argument: {other}"));
                }
                cfg.db = other.into();
                positional = true;
            }
        }
    }
    Ok(cfg)
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    if cfg.tui {
        if std::io::stdout().is_terminal() {
            return match tui::run(cfg) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("error: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        eprintln!("warning: stdout is not a terminal; starting the web server instead");
    }

    if !cfg.db.exists() {
        eprintln!("warning: database not found: {}", cfg.db.display());
        eprintln!(
            "The dashboard will still start and show a setup page once OpenCode has written data."
        );
    }
    let port = cfg.port;
    let quiet = cfg.quiet;
    let idle_timeout = cfg.idle_timeout;
    match server::launch(
        cfg,
        config::Caches::new(),
        port,
        0,
        quiet,
        false,
        idle_timeout,
    ) {
        Ok((app, handle)) => {
            let url = app
                .url
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
            println!("Dashboard live at {url}  (Ctrl+C to stop)");
            let _ = handle.join();
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: could not bind 127.0.0.1:{port}: {e}");
            ExitCode::FAILURE
        }
    }
}
