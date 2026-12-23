mod help;
mod lock;

use clap::{Parser, Subcommand, ValueEnum};
use gravpath::{
    Client, Config, Error, Mode, Result, SessionOpts, TARGET_AGY_VERSION, TurnRequest, VERSION,
};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "gravpath",
    version = const_version(),
    about = help::root::ABOUT,
    after_help = help::root::AFTER_HELP
)]
struct Cli {
    /// Path to the agy binary
    #[arg(long, global = true)]
    bin: Option<PathBuf>,

    /// Default working directory for sessions
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,

    /// Auto-approve all tool permission requests (alias: --yolo)
    #[arg(long = "dangerously-skip-permissions", alias = "yolo", global = true)]
    allow_all: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum StartMode {
    #[cfg(feature = "server")]
    #[value(alias = "serve")]
    Http,
    Acp,
    Stdio,
}

impl From<StartMode> for Mode {
    fn from(m: StartMode) -> Self {
        match m {
            #[cfg(feature = "server")]
            StartMode::Http => Mode::Http,
            StartMode::Acp => Mode::Acp,
            StartMode::Stdio => Mode::Stdio,
        }
    }
}

#[derive(Subcommand)]
enum Commands {
    #[command(about = help::run::ABOUT, after_help = help::run::AFTER_HELP)]
    Run {
        /// Prompt text (reads stdin if omitted or "-")
        prompt: Option<String>,
        /// Model slug
        #[arg(short, long)]
        model: Option<String>,
        /// Resume an existing session by ID
        #[arg(short, long)]
        session: Option<String>,
        /// Print full TurnResult as JSON
        #[arg(long)]
        json: bool,
        /// Inline JSON schema or path to schema file
        #[arg(long)]
        schema: Option<String>,
        /// Extra arguments passed verbatim to agy (after `--`)
        #[arg(last = true)]
        extra_args: Vec<String>,
    },
    #[command(about = help::start::ABOUT, after_help = help::start::AFTER_HELP)]
    Start {
        /// Mode to run
        #[arg(short, long, value_enum)]
        mode: StartMode,
        /// HTTP listen address (used with --mode http)
        #[cfg(feature = "server")]
        #[arg(short, long, env = "GRAVPATH_BIND", default_value = "127.0.0.1:4141")]
        bind: String,
        /// Optional bearer token for /v1/* routes (used with --mode http)
        #[cfg(feature = "server")]
        #[arg(long, env = "GRAVPATH_TOKEN")]
        token: Option<String>,
        /// Extra arguments passed verbatim to agy (after `--`)
        #[arg(last = true)]
        extra_args: Vec<String>,
    },
}

fn const_version() -> &'static str {
    // Leak once for clap's &'static str requirement.
    Box::leak(format!("{VERSION} (target agy {TARGET_AGY_VERSION})").into_boxed_str())
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return if e.exit_code() == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            };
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
    let mut cfg = Config {
        binary: cli.bin,
        cwd: cli.cwd.clone(),
        allow_all: cli.allow_all,
        ..Default::default()
    };

    match cli.command {
        Commands::Run {
            prompt,
            model,
            session,
            json,
            schema,
            extra_args,
        } => {
            cfg.extra_args = extra_args;
            let _lock = lock::acquire_shared()?;
            let prompt_text = read_prompt(prompt)?;
            let schema_val = match schema {
                Some(s) => Some(parse_schema(&s)?),
                None => None,
            };
            let client = Client::connect(cfg).await?;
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
            if json {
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
        Commands::Start {
            mode,
            #[cfg(feature = "server")]
            bind,
            #[cfg(feature = "server")]
            token,
            extra_args,
        } => {
            cfg.extra_args = extra_args;
            let mode: Mode = mode.into();
            let _lock = lock::acquire_exclusive(mode.as_str())?;
            let client = Client::connect(cfg).await?;
            match mode {
                #[cfg(feature = "server")]
                Mode::Http => {
                    let app = gravpath::frontend::http::router(client.backend(), token);
                    let listener = tokio::net::TcpListener::bind(&bind).await?;
                    eprintln!("gravpath {VERSION} listening on http://{bind}");
                    axum::serve(listener, app)
                        .with_graceful_shutdown(shutdown_signal())
                        .await?;
                    Ok(())
                }
                #[cfg(not(feature = "server"))]
                Mode::Http => Err(Error::Unsupported("server feature not enabled".into())),
                Mode::Acp => gravpath::frontend::acp::run(client.backend()).await,
                Mode::Stdio => gravpath::frontend::stdio::run(client.backend()).await,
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

#[cfg(feature = "server")]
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
