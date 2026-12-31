//! `schoolos-edge` — the SchoolOS Edge connector.
//!
//! ```text
//! schoolos-edge pair <CODE> [--cloud <url>]   one-time pairing
//! schoolos-edge run                           the daemon (foreground)
//! schoolos-edge service install|uninstall|start|stop
//! schoolos-edge status                        what the state dir knows
//! schoolos-edge discover [--timeout N]        scan the LAN for terminals
//! schoolos-edge version
//! ```

use std::time::Duration;

use clap::{Parser, Subcommand};
use edge_protocol::PairRequest;

use schoolos_edge::VERSION;
use schoolos_edge::cloud::{Cloud, CloudError};
use schoolos_edge::discovery;
use schoolos_edge::machine;
use schoolos_edge::service;
use schoolos_edge::state::StateDir;

#[derive(Parser)]
#[command(name = "schoolos-edge", version, about = "SchoolOS Edge connector")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Exchange a one-time pairing code for this machine's edge token.
    Pair {
        /// The code shown once in the portal.
        code: String,
        /// Cloud base URL.
        #[arg(long, default_value = "https://api.schoolos.pk")]
        cloud: String,
    },
    /// Run the daemon in the foreground.
    Run,
    /// Manage the OS service (systemd on Linux, SCM on Windows).
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Print what the state dir knows: pairing, config, buffer.
    Status,
    /// Scan the LAN for terminals (SADP + HTTP probe).
    Discover {
        #[arg(long, default_value_t = 8)]
        timeout: u32,
    },
    /// Print version and build target.
    Version,
}

#[derive(Subcommand)]
enum ServiceAction {
    Install,
    Uninstall,
    Start,
    Stop,
    /// Entry point the service manager invokes — not for interactive use.
    #[command(hide = true)]
    Run,
}

#[tokio::main(flavor = "multi_thread")]
async fn main() {
    let cli = Cli::parse();
    let code = match run(cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    };
    std::process::exit(code);
}

async fn run(cli: Cli) -> Result<i32, String> {
    match cli.command {
        Commands::Pair { code, cloud } => pair(&code, &cloud).await,
        Commands::Run => {
            init_logging(true);
            schoolos_edge::daemon_entry().await.map(|_| 0)
        }
        Commands::Service { action } => service_command(action).await,
        Commands::Status => status().await,
        Commands::Discover { timeout } => discover(timeout).await,
        Commands::Version => {
            println!("schoolos-edge {VERSION} ({})", update_target());
            Ok(0)
        }
    }
}

fn update_target() -> String {
    schoolos_edge::update::target()
}

/// `pair <code>` — talk to the cloud once, store the token and identity.
async fn pair(code: &str, cloud_base: &str) -> Result<i32, String> {
    // Before the cloud is asked: it accepts a code only once.
    let state = StateDir::open().map_err(|e| e.to_string())?;
    let cloud = Cloud::new(cloud_base, None);
    let request = PairRequest {
        code: code.to_string(),
        machine: machine::machine_info(),
    };
    let response = cloud
        .pair(&request)
        .await
        .map_err(|e| pairing_problem(&e, cloud.base()))?;

    // A running service keeps the pairing it started with.
    let running = service::is_running();
    if running {
        service::stop().map_err(|e| e.to_string())?;
    }
    let previous = state.identity().ok().flatten();
    if previous.is_some_and(|previous| previous.edge_id != response.edge_id) {
        state.forget_devices().map_err(|e| e.to_string())?;
    }
    state
        .write_identity(&schoolos_edge::state::Identity {
            edge_id: response.edge_id,
            cloud_base: cloud.base().to_string(),
            tenant_name: response.tenant_name.clone(),
            campus_name: response.campus_name.clone(),
        })
        .map_err(|e| e.to_string())?;
    state.write_token(&response.token).map_err(|e| e.to_string())?;
    if running {
        service::start().map_err(|e| e.to_string())?;
    }

    println!("Connected to {}, {}.", response.tenant_name, response.campus_name);
    if !running {
        println!("Start with `schoolos-edge run` (or `service install` + `service start`).");
    }
    Ok(0)
}

/// Why pairing failed, for the person who typed the code.
fn pairing_problem(e: &CloudError, cloud: &str) -> String {
    match e {
        CloudError::Http(404 | 422, _) => {
            "SchoolOS doesn't know this code. A code works once, for 15 minutes. Make a new one in SchoolOS.".into()
        }
        CloudError::Transport(_) => format!("Can't reach {cloud}. Check the internet connection and the address."),
        CloudError::Http(429, _) => "Too many tries. Wait a minute, then try again.".into(),
        CloudError::Http(status, _) => format!("{cloud} answered with an error ({status}). Try again later."),
        CloudError::Decode(_) => format!("{cloud} isn't SchoolOS. Check the address."),
    }
}

async fn service_command(action: ServiceAction) -> Result<i32, String> {
    match action {
        ServiceAction::Install => service::install().map(|_| 0).map_err(|e| e.to_string()),
        ServiceAction::Uninstall => service::uninstall().map(|_| 0).map_err(|e| e.to_string()),
        ServiceAction::Start => service::start().map(|_| 0).map_err(|e| e.to_string()),
        ServiceAction::Stop => service::stop().map(|_| 0).map_err(|e| e.to_string()),
        #[cfg(windows)]
        ServiceAction::Run => {
            init_logging(true);
            service::dispatch().map(|_| 0).map_err(|e| e.to_string())
        }
        #[cfg(not(windows))]
        ServiceAction::Run => Err("`service run` is only used by the Windows service manager".into()),
    }
}

/// `status` — local facts only; no cloud call.
async fn status() -> Result<i32, String> {
    let state = StateDir::open().map_err(|e| e.to_string())?;
    match state.identity().map_err(|e| e.to_string())? {
        Some(id) => {
            println!("edge:    {}", id.edge_id);
            println!("cloud:   {}", id.cloud_base);
            println!("school:  {} / {}", id.tenant_name, id.campus_name);
        }
        None => println!("not paired"),
    }
    println!(
        "token:   {}",
        if state.token().ok().flatten().is_some() {
            "stored"
        } else {
            "missing"
        }
    );
    match state.config().map_err(|e| e.to_string())? {
        Some(config) => {
            println!("config:  v{} ({} devices)", config.version, config.devices.len());
            for device in &config.devices {
                println!(
                    "  - {} [{}] {}:{}{}",
                    device.name,
                    format!("{:?}", device.driver).to_lowercase(),
                    device.host,
                    device.port,
                    if device.enabled { "" } else { " (disabled)" }
                );
            }
        }
        None => println!("config:  none yet"),
    }
    let buffer = schoolos_edge::buffer::Buffer::open(&state.buffer_path()).map_err(|e| e.to_string())?;
    let stats = buffer.stats().await.map_err(|e| e.to_string())?;
    println!("buffer:  {} events pending", stats.events);
    if let Some(pending) = state.pending_update().map_err(|e| e.to_string())? {
        println!("update:  v{} pending verification", pending.version);
    }
    Ok(0)
}

/// `discover` — SADP + HTTP probe, then print what was found.
async fn discover(timeout_seconds: u32) -> Result<i32, String> {
    println!("Scanning for {timeout_seconds}s…");
    let found = discovery::scan(Duration::from_secs(u64::from(timeout_seconds))).await;
    if found.is_empty() {
        println!("No terminals found.");
        return Ok(0);
    }
    for t in &found {
        println!(
            "{:<16} {:<24} {:<20} {:<18} {}",
            t.ip,
            t.model.clone().unwrap_or_else(|| "?".into()),
            t.serial.clone().unwrap_or_else(|| "?".into()),
            t.firmware.clone().unwrap_or_else(|| "?".into()),
            match t.activated {
                Some(true) => "activated",
                Some(false) => "NOT activated",
                None => "",
            }
        );
    }
    println!("{} terminal(s) found.", found.len());
    Ok(0)
}

/// tracing → stdout, plus a rolling file in the state dir when it opens.
fn init_logging(with_file: bool) {
    use tracing_subscriber::prelude::*;
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("schoolos_edge=info,warn"));
    let stdout = fmt::layer().with_target(true);
    let registry = tracing_subscriber::registry().with(filter).with(stdout);

    if with_file && let Ok(state) = StateDir::open() {
        let appender = tracing_appender::rolling::daily(state.logs_dir(), "schoolos-edge.log");
        let (writer, _guard) = tracing_appender::non_blocking(appender);
        // Leak the guard: it must live for the process's life.
        Box::leak(Box::new(_guard));
        registry.with(fmt::layer().with_writer(writer).with_ansi(false)).init();
        return;
    }
    registry.init();
}
