//! `d1vd`: runs the daemon until it is asked to stop. Five flags, as the first argument,
//! do something else and exit; any other arguments are ignored, as they always were:
//!
//! - `--version`: prints `d1vd <version>` and exits 0 without reading or creating the
//!   data directory or taking the single-instance lock.
//! - `--print-endpoint`: where clients connect (the Unix socket, or on Windows the
//!   named pipe) for the root `D1V_LOCAL_HOME` or the default.
//! - `--stop`: Windows only, asks the daemon on that root to stop and waits for it.
//! - `--agent-tools <file>`: serves D1V's own tools to the agent that started it.
//! - `--chrome-bridge <origin>`: the native messaging host Chrome starts for the D1V
//!   extension. It talks to the running daemon.
//!
//! Windows: the daemon refuses to run elevated (as administrator) unless
//! `--allow-elevated` is given anywhere on the command line. Every command the agent
//! runs would get administrator rights, and the user's ordinary processes could not
//! reach the daemon anyway (its pipe is labelled high integrity when elevated).

use d1v_daemon::DaemonConfig;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("--version") => {
            println!("d1vd {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--print-endpoint") => {
            println!("{}", DaemonConfig::default().paths.endpoint().display());
            return Ok(());
        }
        Some("--stop") => return stop().await,
        Some(d1v_daemon::AGENT_TOOLS_FLAG) => d1v_daemon::serve_agent_tools().await,
        Some(d1v_daemon::CHROME_BRIDGE_FLAG) => {
            d1v_daemon::serve_chrome_bridge(std::env::args().nth(2)).await
        }
        _ => {}
    }
    #[cfg(windows)]
    if d1v_daemon::ipc::is_elevated() && !std::env::args().any(|arg| arg == "--allow-elevated") {
        eprintln!(
            "d1vd: refusing to run elevated (as administrator). The agent's commands would \
             run with administrator rights. Start d1vd from an ordinary, unelevated \
             process, or pass --allow-elevated if this is really intended."
        );
        std::process::exit(2);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    d1v_daemon::run(DaemonConfig::default()).await
}

/// Signals the stop event, then waits up to 15 s for the endpoint to go away.
async fn stop() -> anyhow::Result<()> {
    let paths = DaemonConfig::default().paths;
    if !d1v_daemon::request_stop(&paths)? {
        eprintln!("d1vd is not running on {}", paths.root.display());
        std::process::exit(1);
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    while d1v_daemon::ipc::endpoint_exists(&paths.endpoint()) {
        if tokio::time::Instant::now() > deadline {
            anyhow::bail!("d1vd did not stop within 15 seconds");
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Ok(())
}
