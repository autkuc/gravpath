use clap::{Parser, Subcommand};
use gravpath::{
    Client, Config, Error, Result, SessionOpts, TARGET_AGY_VERSION, TurnRequest, VERSION,
};
use serde_json::Value;
use std::io::Read;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "gravpath",
    version = const_version(),
    about = "Stable headless wrapper for agy (Google Antigravity CLI)"
)]
struct Cli {
    /// Path to the agy binary
    #[arg(long, global = true)]
    bin: Option<PathBuf>,

    /// Default working directory for sessions
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,

    /// Auto-approve all tool permission requests
    #[arg(long = "dangerously-skip-permissions", alias = "yolo", global = true)]
    allow_all: bool,

    /// Extra arguments passed straight through to agy (use after `--`)
    #[arg(last = true, global = true)]
    extra_args: Vec<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a single prompt (reads stdin if omitted or "-")
    Run {
        prompt: Option<String>,
        #[arg(short, long)]
        model: Option<String>,
        #[arg(short, long)]
        session: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        schema: Option<String>,
    },
    /// Start the REST + OpenAI-compatible HTTP server
    #[cfg(feature = "server")]
    Serve {
        #[arg(short, long, env = "GRAVPATH_BIND", default_value = "127.0.0.1:4141")]
        bind: String,
        #[arg(long, env = "GRAVPATH_TOKEN")]
        token: Option<String>,
    },
    /// Run the stable ACP v1 JSON-RPC stdio server
    Acp,
    /// Run the stable NDJSON stdin/stdout channel
    Stdio,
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
    let cfg = Config {
        binary: cli.bin,
        cwd: cli.cwd.clone(),
        allow_all: cli.allow_all,
        extra_args: cli.extra_args,
        ..Default::default()
    };

    match cli.command {
        Commands::Run {
            prompt,
            model,
            session,
            json,
            schema,
        } => {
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
        #[cfg(feature = "server")]
        Commands::Serve { bind, token } => {
            let client = Client::connect(cfg).await?;
            let app = gravpath::http::router(client.backend(), token);
            let listener = tokio::net::TcpListener::bind(&bind).await?;
            eprintln!("gravpath {VERSION} listening on http://{bind}");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_signal())
                .await?;
            Ok(())
        }
        Commands::Acp => {
            let client = Client::connect(cfg).await?;
            gravpath::proxy_acp::run(client.backend()).await
        }
        Commands::Stdio => {
            let client = Client::connect(cfg).await?;
            gravpath::stdio::run(client.backend()).await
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
