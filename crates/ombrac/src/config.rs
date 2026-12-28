//! What the configurations of the client and the server have in common.

use std::error::Error;
use std::path::Path;

use clap::builder::Styles;
use clap::builder::styling::{AnsiColor, Style};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Maximum idle time of a connection, in milliseconds.
pub const DEFAULT_IDLE_TIMEOUT: u64 = 30_000;

/// Keep-alive interval, in milliseconds.
pub const DEFAULT_KEEP_ALIVE: u64 = 8_000;

pub fn default_alpn_protocols() -> Vec<Vec<u8>> {
    vec![b"h3".to_vec()]
}

#[derive(clap::ValueEnum, Clone, Debug, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TlsMode {
    #[default]
    Tls,
    MTls,
    Insecure,
}

/// Logging configuration
#[derive(clap::Args, Deserialize, Serialize, Debug, Clone)]
#[command(next_help_heading = "Logging")]
#[serde(rename_all = "snake_case")]
pub struct LoggingConfig {
    /// Logging level (e.g., INFO, WARN, ERROR) [default: INFO]
    #[arg(long, value_name = "LEVEL")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
}

impl LoggingConfig {
    const DEFAULT_LEVEL: &str = "INFO";

    /// Takes what is set here, and the rest from `base`.
    pub fn or(self, base: Self) -> Self {
        Self {
            log_level: self.log_level.or(base.log_level),
        }
    }

    /// Get log level with default
    pub fn log_level(&self) -> &str {
        self.log_level.as_deref().unwrap_or(Self::DEFAULT_LEVEL)
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            log_level: Some(Self::DEFAULT_LEVEL.to_string()),
        }
    }
}

/// Reads a configuration file.
///
/// # Errors
///
/// Returns an error if the file does not exist or can't be read.
pub fn read_file(path: &Path) -> Result<String, Box<dyn Error>> {
    if !path.exists() {
        return Err(format!("configuration file not found: {}", path.display()).into());
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Fields of a configuration that `T` does not have, such as misspelt ones, or
/// those of features that this build does not have.
pub fn unknown_fields<T: DeserializeOwned>(json_str: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut deserializer = serde_json::Deserializer::from_str(json_str);
    let _: Result<T, _> = serde_ignored::deserialize(&mut deserializer, |path| {
        // Optional parts of the configuration show up as question marks.
        fields.push(path.to_string().replace(".?", ""));
    });
    fields
}

/// Reads and parses the configuration file that the command line names, and
/// prints a warning for each unknown field.
///
/// Logging starts later, as its level is part of the configuration.
///
/// # Errors
///
/// Returns an error if the file can't be read or parsed.
pub fn load_file<T: DeserializeOwned>(path: &Path) -> Result<T, Box<dyn Error>> {
    let content = read_file(path)?;
    let config = serde_json::from_str(&content)?;
    for field in unknown_fields::<T>(&content) {
        eprintln!("warning: unknown field '{field}' in the configuration is ignored");
    }
    Ok(config)
}

/// The colors of the help on the command line.
pub fn styles() -> Styles {
    let bold = |color: AnsiColor| Style::new().bold().fg_color(Some(color.into()));
    Styles::styled()
        .header(bold(AnsiColor::Green))
        .usage(bold(AnsiColor::Green))
        .literal(bold(AnsiColor::Cyan))
        .placeholder(Style::new().fg_color(Some(AnsiColor::Cyan.into())))
        .valid(bold(AnsiColor::Cyan))
        .invalid(bold(AnsiColor::Yellow))
        .error(bold(AnsiColor::Red))
}
