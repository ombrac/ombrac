use std::path::PathBuf;

use clap::Parser;

#[cfg(feature = "tracing")]
use crate::config::LoggingConfig;
use crate::config::{EndpointConfig, TransportConfig};

/// Command-line arguments for the ombrac client
#[derive(Parser, Debug)]
#[command(version, about, long_about = None, styles = ombrac::config::styles())]
pub struct Args {
    /// Path to the JSON configuration file
    #[arg(long, short = 'c', value_name = "FILE")]
    pub config: Option<PathBuf>,

    #[command(flatten)]
    pub overrides: CliConfig,
}

/// The part of the configuration that the command line sets. It comes before
/// the configuration file.
#[derive(clap::Args, Debug)]
pub struct CliConfig {
    /// Protocol Secret
    #[arg(
        long,
        short = 'k',
        help_heading = "Required",
        value_name = "STR",
        required_unless_present = "config"
    )]
    pub secret: Option<String>,

    /// Address of the server to connect to
    #[arg(
        long,
        short = 's',
        help_heading = "Required",
        value_name = "ADDR",
        required_unless_present = "config"
    )]
    pub server: Option<String>,

    /// Extended parameter of the protocol, used for authentication related information
    #[arg(
        long,
        help_heading = "Protocol",
        value_name = "STR",
        alias = "handshake-option"
    )]
    pub auth_option: Option<String>,

    #[command(flatten)]
    pub endpoint: EndpointConfig,

    #[command(flatten)]
    pub transport: TransportConfig,

    #[cfg(feature = "tracing")]
    #[command(flatten)]
    pub logging: LoggingConfig,
}
