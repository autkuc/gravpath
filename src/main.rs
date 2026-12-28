mod help {
    pub mod root;
    pub mod run;
    pub mod start;
}
mod lock;

use gravpath::{
    Client, Config, Error, Mode, Result, SessionOpts, TARGET_AGY_VERSION, TurnRequest, VERSION,
};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

struct Cli {
    bin: Option<PathBuf>,
    cwd: Option<PathBuf>,
    input: Option<Mode>,
    output: Option<Mode>,
    allow_all: bool,
    extra_args: Vec<String>,
    command: Command,
}

enum Command {
    Run {
        prompt: Option<String>,
        model: Option<String>,
        session: Option<String>,
        json: bool,
        schema: Option<String>,
    },
    Start {
        mode: Mode,
        model: Option<String>,
        #[cfg(feature = "http")]
        bind: String,
        #[cfg(feature = "http")]
        token: Option<String>,
        #[cfg(feature = "ipc")]
        socket: Option<String>,
    },
}

fn version_string() -> String {
    format!("gravpath {VERSION} (target agy {TARGET_AGY_VERSION})")
}

fn print_root_help() {
    println!(
        "{}\n\n\
         Usage: gravpath [OPTIONS] <COMMAND>\n\n\
         Commands:\n  \
           run    {}\n  \
           start  {}\n\n\
         Options:\n  \
           --bin <BIN>                     Path to the agy binary\n  \
           --cwd <CWD>                     Default working directory for sessions\n  \
           --input <MODE>                  Input/backend mode: acp, http, stdio, ipc [default: acp]\n  \
           --output <MODE>                 Output/frontend mode: acp, http, stdio, ipc\n  \
           --dangerously-skip-permissions  Auto-approve all tool permission requests (alias: --yolo)\n  \
           -h, --help                      Print help\n  \
           -V, --version                   Print version\n\n\
         {}",
        help::root::ABOUT,
        help::run::ABOUT,
        help::start::ABOUT,
        help::root::AFTER_HELP,
    );
}

fn print_run_help() {
    println!(
        "{}\n\n\
         Usage: gravpath run [OPTIONS] [PROMPT] [-- <EXTRA_ARGS>...]\n\n\
         Options:\n  \
           -m, --model <MODEL>             Model slug\n  \
           -s, --session <SESSION>         Resume an existing session by ID\n  \
               --json                      Print full TurnResult as JSON\n  \
               --schema <SCHEMA>           Inline JSON schema or path to schema file\n  \
               --bin <BIN>                 Path to the agy binary\n  \
               --cwd <CWD>                 Default working directory for sessions\n  \
               --input <MODE>              Input/backend mode: acp, http, stdio, ipc [default: acp]\n  \
               --output <MODE>             Force output format: acp, http, stdio, ipc\n  \
               --dangerously-skip-permissions  Auto-approve all permissions (alias: --yolo)\n  \
           -h, --help                      Print help\n\n\
         {}",
        help::run::ABOUT,
        help::run::AFTER_HELP,
    );
}

fn print_start_help() {
    println!(
        "{}\n\n\
         Usage: gravpath start [OPTIONS] --mode <MODE> [-- <EXTRA_ARGS>...]\n\n\
         Options:\n  \
           -m, --mode <MODE>               Mode: http, acp, stdio, ipc (or use --output)\n  \
               --model <MODEL>             Default model slug for sessions\n  \
           -b, --bind <BIND>               HTTP bind address [default: 127.0.0.1:4141]\n  \
               --token <TOKEN>             Bearer token for /v1/*\n  \
               --socket <PATH>             IPC socket/pipe path (default: platform temp/runtime dir)\n  \
               --bin <BIN>                 Path to the agy binary\n  \
               --cwd <CWD>                 Default working directory for sessions\n  \
               --input <MODE>              Input/backend mode: acp, http, stdio, ipc [default: acp]\n  \
               --output <MODE>             Output/frontend mode: acp, http, stdio, ipc\n  \
               --dangerously-skip-permissions  Auto-approve all permissions (alias: --yolo)\n  \
           -h, --help                      Print help\n\n\
         {}",
        help::start::ABOUT,
        help::start::AFTER_HELP,
    );
}

fn parse_mode(s: &str) -> Result<Mode> {
    match s {
        "http" => Ok(Mode::Http),
        "acp" => Ok(Mode::Acp),
        "stdio" => Ok(Mode::Stdio),
        "ipc" => Ok(Mode::Ipc),
        _ => Err(Error::InvalidRequest(format!(
            "invalid mode `{s}` (expected: http, acp, stdio, ipc)"
        ))),
    }
}

fn next_val(iter: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    iter.next()
        .ok_or_else(|| Error::InvalidRequest(format!("missing value for {flag}")))
}

/// Returns `Ok(None)` when help or version was printed and the process should exit 0.
fn parse_args() -> Result<Option<Cli>> {
    let mut iter = std::env::args().skip(1);
    let mut bin = None;
    let mut cwd = None;
    let mut input: Option<Mode> = None;
    let mut output: Option<Mode> = None;
    let mut allow_all = false;
    let mut extra_args = Vec::new();
    let mut subcmd: Option<String> = None;

    let mut prompt = None;
    let mut model = None;
    let mut session = None;
    let mut json = false;
    let mut schema = None;

    let mut mode: Option<Mode> = None;
    #[cfg(feature = "http")]
    let mut bind = "127.0.0.1:4141".to_string();
    #[cfg(feature = "http")]
    let mut token: Option<String> = None;
    #[cfg(feature = "ipc")]
    let mut socket: Option<String> = None;

    while let Some(raw_arg) = iter.next() {
        if raw_arg == "--" {
            extra_args.extend(iter);
            break;
        }
        let (arg, inline_val) = match raw_arg.strip_prefix("--").and_then(|s| s.split_once('=')) {
            Some(_) => {
                let idx = raw_arg.find('=').unwrap();
                (&raw_arg[..idx], Some(raw_arg[idx + 1..].to_string()))
            }
            None => (raw_arg.as_str(), None),
        };
        let mut take_val = |flag: &str| -> Result<String> {
            match inline_val.clone() {
                Some(v) => Ok(v),
                None => next_val(&mut iter, flag),
            }
        };
        match arg {
            "-h" | "--help" => {
                match subcmd.as_deref() {
                    Some("run") => print_run_help(),
                    Some("start") => print_start_help(),
                    _ => print_root_help(),
                }
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("{}", version_string());
                return Ok(None);
            }
            "--bin" => bin = Some(PathBuf::from(take_val("--bin")?)),
            "--cwd" => cwd = Some(PathBuf::from(take_val("--cwd")?)),
            "--input" => input = Some(parse_mode(&take_val("--input")?)?),
            "--output" => output = Some(parse_mode(&take_val("--output")?)?),
            "--dangerously-skip-permissions" | "--yolo" => allow_all = true,
            _ if subcmd.is_none() => match arg {
                "run" | "start" => subcmd = Some(raw_arg),
                other => {
                    return Err(Error::InvalidRequest(format!("unknown command `{other}`")));
                }
            },
            _ if subcmd.as_deref() == Some("run") => match arg {
                "-m" | "--model" => model = Some(take_val("--model")?),
                "-s" | "--session" => session = Some(take_val("--session")?),
                "--json" => json = true,
                "--schema" => schema = Some(take_val("--schema")?),
                other if other.starts_with('-') && other != "-" => {
                    return Err(Error::InvalidRequest(format!("unknown flag `{other}`")));
                }
                _ => prompt = Some(raw_arg),
            },
            _ if subcmd.as_deref() == Some("start") => match arg {
                "-m" | "--mode" => mode = Some(parse_mode(&take_val("--mode")?)?),
                "--model" => model = Some(take_val("--model")?),
                #[cfg(feature = "http")]
                "-b" | "--bind" => bind = take_val("--bind")?,
                #[cfg(feature = "http")]
                "--token" => token = Some(take_val("--token")?),
                #[cfg(feature = "ipc")]
                "--socket" => socket = Some(take_val("--socket")?),
                other => {
                    return Err(Error::InvalidRequest(format!("unknown flag `{other}`")));
                }
            },
            _ => unreachable!(),
        }
    }

    let command = match subcmd.as_deref() {
        Some("run") => Command::Run {
            prompt,
            model,
            session,
            json,
            schema,
        },
        Some("start") => {
            let resolved_mode = match (mode, output) {
                (Some(m), Some(o)) if m != o => {
                    return Err(Error::InvalidRequest(format!(
                        "--mode {} conflicts with --output {}",
                        m.as_str(),
                        o.as_str()
                    )));
                }
                (Some(m), _) => m,
                (None, Some(o)) => o,
                (None, None) => {
                    return Err(Error::InvalidRequest(
                        "missing --mode <http|acp|stdio|ipc> (or --output)".into(),
                    ));
                }
            };
            Command::Start {
                mode: resolved_mode,
                model,
                #[cfg(feature = "http")]
                bind,
                #[cfg(feature = "http")]
                token,
                #[cfg(feature = "ipc")]
                socket,
            }
        }
        _ => {
            print_root_help();
            return Err(Error::InvalidRequest("missing command (run | start)".into()));
        }
    };

    Ok(Some(Cli {
        bin,
        cwd,
        input,
        output,
        allow_all,
        extra_args,
        command,
    }))
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match parse_args() {
        Ok(Some(c)) => c,
        Ok(None) => return ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gravpath: {err}");
            return ExitCode::from(2);
        }
    };

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gravpath: {err}");
            match err {
                Error::BinaryNotFound | Error::AuthRequired(_) => ExitCode::from(3),
                Error::InvalidRequest(_) => ExitCode::from(2),
                _ => ExitCode::from(1),
            }
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let cfg = Config {
        binary: cli.bin,
        cwd: cli.cwd.clone(),
        allow_all: cli.allow_all,
        extra_args: cli.extra_args,
        ..Default::default()
    };

    let input_mode = cli.input.unwrap_or(Mode::Acp);
    match cli.command {
        Command::Run {
            prompt,
            model,
            session,
            json,
            schema,
        } => {
            let _lock = lock::acquire_shared()?;
            let prompt_text = read_prompt(prompt)?;
            let schema_val = match schema {
                Some(s) => Some(parse_schema(&s)?),
                None => None,
            };
            let client = Client::connect_with_mode(cfg, input_mode).await?;
            let req = TurnRequest {
                prompt: prompt_text,
                model: model.clone(),
                schema: schema_val,
                timeout_ms: None,
            };
            let opts = SessionOpts {
                cwd: cli.cwd,
                model,
                mode: None,
            };
            let result = match session {
                Some(id) => client.resume(&id, opts).await?.ask_request(req).await?,
                None => {
                    let s = client.session(opts).await?;
                    let r = s.ask_request(req).await;
                    let _ = s.close().await;
                    r?
                }
            };
            if let Some(out_mode) = cli.output {
                println!("{}", gravpath::transform::format_turn_result(out_mode, &result)?);
            } else if json {
                println!(
                    "{}",
                    serde_json::to_string(&result)
                        .map_err(|e| Error::Protocol(e.to_string()))?
                );
            } else {
                print!("{}", result.text);
                if !result.text.ends_with('\n') {
                    println!();
                }
            }
            Ok(())
        }
        Command::Start {
            mode,
            model,
            #[cfg(feature = "http")]
            bind,
            #[cfg(feature = "http")]
            token,
            #[cfg(feature = "ipc")]
            socket,
        } => {
            let enabled = match mode {
                Mode::Http => cfg!(feature = "http"),
                Mode::Acp => cfg!(feature = "acp"),
                Mode::Stdio => cfg!(feature = "stdio"),
                Mode::Ipc => cfg!(feature = "ipc"),
            };
            if !enabled {
                return Err(Error::Unsupported(format!(
                    "{} feature not enabled",
                    mode.as_str()
                )));
            }
            let _lock = lock::acquire_exclusive(mode.as_str())?;
            let _cfg = Config { model, ..cfg };
            if input_mode != mode {
                eprintln!(
                    "gravpath: pairing input={} output={} (transforming)",
                    input_mode.as_str(),
                    mode.as_str()
                );
            }
            match mode {
                #[cfg(feature = "http")]
                Mode::Http => {
                    let listener = tokio::net::TcpListener::bind(&bind).await?;
                    if token.as_deref().unwrap_or("").is_empty()
                        && let Ok(addr) = listener.local_addr()
                        && !addr.ip().is_loopback()
                    {
                        eprintln!(
                            "gravpath: warning: listening on non-loopback address {addr} without --token"
                        );
                    }
                    let client = Client::connect_with_mode(_cfg, input_mode).await?;
                    let app = gravpath::frontend::http::router(client.backend(), token);
                    eprintln!("gravpath {VERSION} listening on http://{bind}");
                    axum::serve(listener, app)
                        .with_graceful_shutdown(shutdown_signal())
                        .await?;
                    Ok(())
                }
                #[cfg(feature = "acp")]
                Mode::Acp => {
                    let client = Client::connect_with_mode(_cfg, input_mode).await?;
                    gravpath::frontend::acp::run(client.backend()).await
                }
                #[cfg(feature = "stdio")]
                Mode::Stdio => {
                    let client = Client::connect_with_mode(_cfg, input_mode).await?;
                    gravpath::frontend::stdio::run(client.backend()).await
                }
                #[cfg(feature = "ipc")]
                Mode::Ipc => {
                    let endpoint = socket.unwrap_or_else(gravpath::frontend::ipc::default_endpoint);
                    let client = Client::connect_with_mode(_cfg, input_mode).await?;
                    eprintln!("gravpath {VERSION} listening on ipc://{endpoint}");
                    gravpath::frontend::ipc::serve_with_shutdown(
                        client.backend(),
                        &endpoint,
                        shutdown_signal(),
                    )
                    .await
                }
                #[allow(unreachable_patterns)]
                _ => unreachable!(),
            }
        }
    }
}

fn read_prompt(arg: Option<String>) -> Result<String> {
    match arg {
        Some(p) if p != "-" => Ok(p),
        _ => {
            let mut buf = String::new();
            std::io::stdin().read_to_string(&mut buf)?;
            if buf.is_empty() {
                return Err(Error::InvalidRequest("empty prompt".into()));
            }
            Ok(buf)
        }
    }
}

fn parse_schema(raw: &str) -> Result<Value> {
    let path = std::path::Path::new(raw);
    let content = if path.is_file() {
        std::fs::read_to_string(path)?
    } else {
        raw.to_string()
    };
    serde_json::from_str(&content)
        .map_err(|e| Error::InvalidRequest(format!("invalid json schema: {e}")))
}

#[cfg(any(feature = "http", feature = "ipc"))]
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
