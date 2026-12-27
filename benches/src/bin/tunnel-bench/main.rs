//! Load generator and network emulator behind `benches/tunnel/run.py`.
//!
//! Every subcommand prints one JSON object on stdout. See `benches/README.md`.

mod load;
#[cfg(target_os = "linux")]
mod netem;
mod target;

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use ombrac_transport::quic::{
    Congestion, DEFAULT_SEND_WINDOW, DEFAULT_STREAM_RECEIVE_WINDOW, TransportConfig,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Parser)]
#[command(about = "Load generator and network emulator for tunnel benchmarks")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the traffic source, sink and echo that the other commands talk to
    Target {
        /// TCP and UDP listen address
        #[arg(long)]
        listen: SocketAddr,
        /// Also serve the same protocol on bare QUIC streams
        #[arg(long, requires_all = ["cert", "key"])]
        quic: Option<SocketAddr>,
        #[arg(long)]
        cert: Option<PathBuf>,
        #[arg(long)]
        key: Option<PathBuf>,
        #[command(flatten)]
        window: WindowArgs,
    },
    /// Wait until one echo succeeds, then exit
    Wait {
        #[command(flatten)]
        route: RouteArgs,
        #[arg(long, default_value_t = 10)]
        timeout: u64,
    },
    /// Measure throughput, counted where the data is received
    Throughput {
        #[command(flatten)]
        route: RouteArgs,
        #[arg(long)]
        direction: Direction,
        #[arg(long, default_value_t = 1)]
        streams: usize,
        /// Seconds measured after the warm-up
        #[arg(long, default_value_t = 30)]
        secs: u64,
        /// Seconds discarded at the start
        #[arg(long, default_value_t = 5)]
        warmup: u64,
    },
    /// Measure time to first byte on new streams and round trips on open ones
    Latency {
        #[command(flatten)]
        route: RouteArgs,
        #[arg(long, default_value_t = 1)]
        parallel: usize,
        #[arg(long, default_value_t = 10)]
        secs: u64,
        /// Bulk downloads to run in the background while measuring
        #[arg(long, default_value_t = 0)]
        background: usize,
    },
    /// Send paced UDP packets to the echo target and measure loss and delay
    Udp {
        #[command(flatten)]
        route: RouteArgs,
        #[arg(long, default_value_t = 1000.0)]
        pps: f64,
        /// Payload bytes, at least 16
        #[arg(long, default_value_t = 1000)]
        size: usize,
        #[arg(long, default_value_t = 10)]
        secs: u64,
    },
    /// Emulate a slow, lossy link between two TUN devices until stdin closes
    #[cfg(target_os = "linux")]
    Netem(netem::NetemArgs),
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Direction {
    Download,
    Upload,
}

#[derive(Args, Clone)]
pub struct WindowArgs {
    /// QUIC stream receive window in bytes, for the bare QUIC baseline
    #[arg(long)]
    stream_receive_window: Option<u64>,
    /// QUIC send window in bytes, for the bare QUIC baseline
    #[arg(long)]
    send_window: Option<u64>,
}

impl WindowArgs {
    /// Same settings the ombrac binaries use by default, unless given.
    pub fn transport(&self) -> Result<TransportConfig> {
        let mut config = TransportConfig::default();
        config.congestion(Congestion::Bbr, None)?;
        config.max_open_bidirectional_streams(1000)?;
        config.stream_receive_window(
            self.stream_receive_window
                .unwrap_or(DEFAULT_STREAM_RECEIVE_WINDOW),
        )?;
        config.send_window(self.send_window.unwrap_or(DEFAULT_SEND_WINDOW))?;
        Ok(config)
    }
}

/// How to reach the target: directly, through SOCKS5, or over bare QUIC.
#[derive(Args, Clone)]
pub struct RouteArgs {
    /// Address given to `target --listen`
    #[arg(long)]
    target: SocketAddr,
    /// Go through this SOCKS5 proxy
    #[arg(long, conflicts_with = "quic")]
    socks: Option<SocketAddr>,
    /// Use bare QUIC streams to this `target --quic` address
    #[arg(long, requires = "ca")]
    quic: Option<SocketAddr>,
    /// CA certificate for `--quic`
    #[arg(long)]
    ca: Option<PathBuf>,
    #[command(flatten)]
    window: WindowArgs,
}

#[tokio::main]
async fn main() -> Result<()> {
    let output = match Cli::parse().command {
        Command::Target {
            listen,
            quic,
            cert,
            key,
            window,
        } => {
            let quic = quic.zip(cert.zip(key));
            return target::serve(listen, quic, &window).await;
        }
        Command::Wait { route, timeout } => load::wait(route, timeout).await?,
        Command::Throughput {
            route,
            direction,
            streams,
            secs,
            warmup,
        } => load::throughput(route, direction, streams, warmup, secs).await?,
        Command::Latency {
            route,
            parallel,
            secs,
            background,
        } => load::latency(route, parallel, secs, background).await?,
        Command::Udp {
            route,
            pps,
            size,
            secs,
        } => load::udp(route, pps, size, secs).await?,
        #[cfg(target_os = "linux")]
        Command::Netem(args) => tokio::task::spawn_blocking(move || netem::run(args)).await??,
    };
    println!("{output}");
    Ok(())
}
