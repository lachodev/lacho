mod build;
mod client;
mod mcp;
mod server;
mod settings;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "lacho",
    // Version and commit: what a server compares before it takes a package
    // built here.
    version = lacho_runtime::LACHO_BUILD,
    about = "Run apps, the edge, the API and the dashboard from one binary"
)]
struct Cli {
    /// Path to lacho.toml (default: $LACHO_CONFIG, ./lacho.toml, /etc/lacho/lacho.toml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// API base URL for client commands.
    #[arg(long, global = true, env = "LACHO_URL")]
    url: Option<String>,
    /// Bearer token for client commands (key or session). On the server
    /// itself the platform key from lacho.toml is used when unset.
    #[arg(long, global = true, env = "LACHO_TOKEN", hide_env_values = true)]
    token: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (default).
    Serve,
    /// Apply database migrations and exit.
    Migrate,
    /// Check lacho.toml and print the resolved settings.
    Check,
    /// MCP over stdio, forwarded to the API.
    Mcp,
    /// List every API operation.
    Ops,
    /// Call an API operation: `lacho call apps.get app=web`, `key:=<json>` for JSON values.
    Call {
        op: String,
        args: Vec<String>,
        /// JSON object merged under the key=value arguments.
        #[arg(long)]
        data: Option<String>,
    },
    /// Upload a directory and deploy it. The server builds it, or, with
    /// `--build-here`, this machine builds it and the server only installs it.
    Deploy {
        app: String,
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Return once the deploy is queued.
        #[arg(long)]
        no_wait: bool,
        /// Build here, for the server's CPU and the app's addons, and send
        /// the built package: the server compiles nothing.
        #[arg(long)]
        build_here: bool,
    },
    /// Build an app here as a deploy builds it on the server, and pack it
    /// for `lacho deploy` (a directory with `lacho-package.json`).
    Build {
        #[arg(default_value = ".")]
        dir: PathBuf,
        /// Where the package goes.
        #[arg(long, default_value = "lacho-package")]
        out: PathBuf,
        /// Engines to link in, comma separated (sqlite,postgres,valkey).
        #[arg(long, value_delimiter = ',')]
        addons: Vec<String>,
        /// CPU to compile for: x86_64, aarch64, or a target triple. Default: this machine.
        #[arg(long)]
        target: Option<String>,
    },
    /// Back up addon files for an app, or the platform database when no app is given.
    Backup {
        app: Option<String>,
        /// `sqlite`, `postgres`, or `valkey`. Omit for every addon on the app.
        #[arg(long)]
        addon: Option<String>,
    },
    /// List backups for an app.
    Backups { app: String },
    /// Replace addon files from a backup. The next request reads the restored files.
    Restore {
        app: String,
        id: String,
        /// Restore one addon. Omit to restore every addon in the backup.
        #[arg(long)]
        addon: Option<String>,
    },
    /// Print app logs.
    Logs {
        app: String,
        #[arg(short = 'n', long, default_value_t = 200)]
        limit: u32,
        #[arg(short, long)]
        follow: bool,
    },
}

/// Big blocks go back to the system when freed. glibc otherwise raises its
/// mmap threshold after the first big free and keeps every later block of
/// that size in its heaps: each app that slept left its memory image's
/// buffer (tens of MB) behind, so a server's memory grew with every app ever
/// woken, not with the apps awake. Measured with five Postgres apps asleep:
/// 152 MB before, 42 MB after.
fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only sets allocator parameters; called before any
    // other thread starts.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
    }
}

/// The build cache name for a project: its directory's name.
fn app_name(dir: &std::path::Path) -> String {
    dir.canonicalize()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "app".into())
}

/// `x86_64` and `aarch64` (or `arm64`) mean Linux on that CPU.
fn triple(target: &str) -> String {
    match target {
        "x86_64" | "amd64" => "x86_64-unknown-linux-gnu".into(),
        "aarch64" | "arm64" => "aarch64-unknown-linux-gnu".into(),
        other => other.into(),
    }
}

fn main() -> ExitCode {
    return_freed_memory();
    lacho_core::certs::install_crypto_provider();
    let cli = Cli::parse();
    let server = matches!(
        cli.command,
        None | Some(Command::Serve | Command::Migrate | Command::Check)
    );
    let filter = if server { "info" } else { "warn" };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("LACHO_LOG")
                .unwrap_or_else(|_| filter.into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(cli)) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<bool> {
    let load = || -> Result<settings::Settings> {
        settings::Settings::load(&settings::locate(cli.config.clone())?)
    };
    let command = cli.command.unwrap_or(Command::Serve);
    // Builds use the [builder] of lacho.toml when there is one.
    let config_path = cli.config.clone();
    let local_settings = move || settings::locate(config_path.clone()).ok().and_then(|p| settings::Settings::load(&p).ok());
    match command {
        Command::Build { dir, out, addons, target } => {
            let app = app_name(&dir);
            let args = build::BuildArgs { dir, out, addons, target: target.map(|t| triple(&t)), app };
            build::build(&args, local_settings().as_ref()).await.map(|_| true)
        }
        Command::Serve => server::serve(load()?).await.map(|_| true),
        Command::Migrate => {
            let s = load()?;
            std::fs::create_dir_all(&s.core.data_dir)?;
            lacho_core::migrate_db(&s.core.database_url()).await?;
            eprintln!("migrated {}", s.core.database_path().display());
            Ok(true)
        }
        Command::Check => {
            let s = load()?;
            println!("config      {}", s.path.display());
            println!("data_dir    {}", s.core.data_dir.display());
            println!("public_base {}", s.core.public_base);
            println!("tls         {}", s.core.tls_mode);
            println!(
                "addons      {:?}",
                s.runtime.addon_wasm.keys().collect::<Vec<_>>()
            );
            println!(
                "backup      {}",
                s.core.backup_location().unwrap_or_else(|| "off".into())
            );
            println!("extensions  {}", s.extensions.len());
            println!(
                "listen      api={:?} http={:?} https={:?}",
                s.listen.api, s.listen.http, s.listen.https
            );
            Ok(true)
        }
        client_cmd => {
            let (url, token) = client_target(cli.url, cli.token, cli.config)?;
            let c = client::Client::new(&url, token)?;
            match client_cmd {
                Command::Mcp => c.mcp_stdio(local_settings()).await.map(|_| true),
                Command::Ops => {
                    for op in c.ops().await? {
                        println!(
                            "{:24} {:6} {:44} {}",
                            op["name"].as_str().unwrap_or(""),
                            op["method"].as_str().unwrap_or(""),
                            op["path"].as_str().unwrap_or(""),
                            op["summary"].as_str().unwrap_or("")
                        );
                    }
                    Ok(true)
                }
                Command::Call { op, args, data } => {
                    let args = client::parse_args(&args, data.as_deref())?;
                    let out = c.call(&op, args).await?;
                    if !out.is_null() {
                        println!("{}", serde_json::to_string_pretty(&out)?);
                    }
                    Ok(true)
                }
                Command::Deploy { app, dir, no_wait, build_here: false } => c.deploy(&app, &dir, !no_wait).await,
                Command::Deploy { app, dir, no_wait, build_here: true } => {
                    build::deploy_here(&c, &app, &dir, !no_wait, local_settings().as_ref(), None).await
                }
                Command::Backup { app, addon } => {
                    let mut args = serde_json::Map::new();
                    let name = if let Some(app) = app {
                        args.insert("app".into(), serde_json::json!(app));
                        if let Some(addon) = addon {
                            args.insert("addon".into(), serde_json::json!(addon));
                        }
                        "apps.backup"
                    } else {
                        "system.backup"
                    };
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&c.call(name, args).await?)?
                    );
                    Ok(true)
                }
                Command::Backups { app } => {
                    let mut args = serde_json::Map::new();
                    args.insert("app".into(), serde_json::json!(app));
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&c.call("apps.backups", args).await?)?
                    );
                    Ok(true)
                }
                Command::Restore { app, id, addon } => {
                    let mut args = serde_json::Map::new();
                    args.insert("app".into(), serde_json::json!(app));
                    args.insert("id".into(), serde_json::json!(id));
                    if let Some(addon) = addon {
                        args.insert("addon".into(), serde_json::json!(addon));
                    }
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&c.call("apps.restore", args).await?)?
                    );
                    Ok(true)
                }
                Command::Logs { app, limit, follow } => {
                    c.logs(&app, limit, follow).await.map(|_| true)
                }
                Command::Serve | Command::Migrate | Command::Check | Command::Build { .. } => unreachable!(),
            }
        }
    }
}

/// Explicit `--url`/`--token` win. Otherwise a readable lacho.toml on this
/// machine gives the loopback API and the platform key.
fn client_target(
    url: Option<String>,
    token: Option<String>,
    config: Option<PathBuf>,
) -> Result<(String, Option<String>)> {
    if url.is_some() && token.is_some() {
        return Ok((url.unwrap(), token));
    }
    let local = settings::locate(config)
        .ok()
        .and_then(|p| settings::Settings::load(&p).ok());
    let Some(mut s) = local else {
        let url = url.context("no --url and no local lacho.toml")?;
        return Ok((url, token));
    };
    let url = match url {
        Some(u) => u,
        None => {
            let addr = s.listen.api.context("[listen].api is off; pass --url")?;
            format!("http://{addr}")
        }
    };
    let token = match token {
        Some(t) => Some(t),
        None => {
            if s.core.platform_key.is_empty() {
                s.core.platform_key = std::fs::read_to_string(s.core.data_dir.join("platform.key"))
                    .unwrap_or_default()
                    .trim()
                    .to_string();
            }
            Some(s.core.platform_key).filter(|k| !k.is_empty())
        }
    };
    Ok((url, token))
}
