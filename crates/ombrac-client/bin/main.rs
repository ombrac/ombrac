use std::io;

// The allocator of musl takes one lock for all threads, which costs about a
// fifth of the throughput.
#[cfg(target_env = "musl")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    let config = match ombrac_client::config::load() {
        Ok(cfg) => cfg,
        Err(error) => {
            eprintln!("failed to load configuration: {}", error);
            std::process::exit(1);
        }
    };

    // Initialize logging for the binary.
    #[cfg(feature = "tracing")]
    ombrac_client::logging::init_for_binary(&config.logging);

    #[cfg(unix)]
    match ombrac_client::limits::raise_open_files() {
        Ok(limit) => ombrac_macros::info!(limit, "open files and connections"),
        Err(e) => ombrac_macros::warn!("can't raise the limit of open files: {e}"),
    }

    // The client runs on threads of its own. This one only waits for a signal.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    if let Err(e) = rt.block_on(run_from_cli(config)) {
        eprintln!("fatal error occurred during runtime: {}", e);
        std::process::exit(1);
    }
}

/// A high-level function to run the client from a command-line context.
/// It builds the session, waits for a shutdown signal, and then gracefully shuts down.
pub async fn run_from_cli(config: ombrac_client::config::ServiceConfig) -> io::Result<()> {
    use ombrac_client::OmbracClient;
    use std::sync::Arc;

    match OmbracClient::build(Arc::new(config)).await {
        Ok(client) => {
            wait_for_shutdown_signal().await?;
            client.shutdown().await;
            Ok(())
        }
        Err(e) => Err(io::Error::other(e.to_string())),
    }
}

async fn wait_for_shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sigterm.recv() => {},
        }
        Ok(())
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
