use std::error::Error;

use serde::{Deserialize, Serialize};

#[cfg(feature = "tracing")]
use crate::config::LoggingConfig;
use crate::config::{EndpointConfig, TransportConfig};

/// JSON configuration file structure
#[derive(Deserialize, Serialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub struct JsonConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,

    /// Authentication option for protocol extensions
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_option: Option<String>,

    pub endpoint: Option<EndpointConfig>,

    pub transport: Option<TransportConfig>,

    #[cfg(feature = "tracing")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logging: Option<LoggingConfig>,
}

impl JsonConfig {
    /// Load configuration from a JSON string
    ///
    /// # Arguments
    ///
    /// * `json_str` - A JSON string containing the configuration
    ///
    /// # Returns
    ///
    /// A `JsonConfig` instance, or an error if parsing fails
    pub fn from_json_str(json_str: &str) -> Result<Self, Box<dyn Error>> {
        let config: JsonConfig = serde_json::from_str(json_str)?;
        Ok(config)
    }

    /// Load configuration from a JSON file
    ///
    /// # Arguments
    ///
    /// * `config_path` - Path to the JSON configuration file
    ///
    /// # Returns
    ///
    /// A `JsonConfig` instance, or an error if the file doesn't exist or parsing fails
    pub fn from_file(config_path: &std::path::Path) -> Result<Self, Box<dyn Error>> {
        Self::from_json_str(&read_file(config_path)?)
    }
}

pub(crate) fn read_file(path: &std::path::Path) -> Result<String, Box<dyn Error>> {
    if !path.exists() {
        return Err(format!("Configuration file not found: {}", path.display()).into());
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Fields of a configuration that nothing reads, such as misspelt ones, or
/// those of features that this build does not have.
pub fn unknown_fields(json_str: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut deserializer = serde_json::Deserializer::from_str(json_str);
    let _: Result<JsonConfig, _> = serde_ignored::deserialize(&mut deserializer, |path| {
        // Optional parts of the configuration show up as question marks.
        fields.push(path.to_string().replace(".?", ""));
    });
    fields
}
