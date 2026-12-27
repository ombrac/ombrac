use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use ombrac::config::{DEFAULT_IDLE_TIMEOUT, DEFAULT_KEEP_ALIVE, default_alpn_protocols};
use ombrac_transport::quic::{
    Congestion, DEFAULT_SEND_WINDOW, DEFAULT_STREAM_RECEIVE_WINDOW, deserialize_alpn_protocols,
};

pub mod cli;
pub mod json;

#[cfg(feature = "tracing")]
pub use ombrac::config::LoggingConfig;
pub use ombrac::config::TlsMode;

/// Where applications connect to. Read from the configuration file and the
/// command line, like the sections below.
#[derive(clap::Args, Deserialize, Serialize, Debug, Clone, Default)]
#[command(next_help_heading = "Endpoint")]
pub struct EndpointConfig {
    /// The address to bind for the HTTP/HTTPS server
    #[cfg(feature = "endpoint-http")]
    #[arg(long, value_name = "ADDR")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http: Option<SocketAddr>,

    /// The address to bind for the SOCKS server
    #[cfg(feature = "endpoint-socks")]
    #[arg(long, value_name = "ADDR")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socks: Option<SocketAddr>,

    /// Report success to HTTP and SOCKS clients before the server has reached
    /// the destination, if that is a domain. Saves a round trip, but a failure
    /// shows as a connection that is reset [default: true]
    #[cfg(any(feature = "endpoint-http", feature = "endpoint-socks"))]
    #[arg(long, value_name = "BOOL")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_open: Option<bool>,
}

impl EndpointConfig {
    /// Takes what is set here, and the rest from `base`.
    fn or(self, base: Self) -> Self {
        // Without endpoints there are no fields.
        let _ = &base;
        Self {
            #[cfg(feature = "endpoint-http")]
            http: self.http.or(base.http),
            #[cfg(feature = "endpoint-socks")]
            socks: self.socks.or(base.socks),
            #[cfg(any(feature = "endpoint-http", feature = "endpoint-socks"))]
            fast_open: self.fast_open.or(base.fast_open),
        }
    }
}

/// Transport configuration for the QUIC connection
#[derive(clap::Args, Deserialize, Serialize, Debug, Clone)]
#[command(next_help_heading = "Transport")]
#[serde(rename_all = "snake_case")]
pub struct TransportConfig {
    /// The address to bind for transport
    #[arg(long, value_name = "ADDR")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bind: Option<SocketAddr>,

    /// Name of the server to connect (derived from `server` if not provided)
    #[arg(long, value_name = "STR")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,

    /// Set the TLS mode for the connection
    #[arg(long, value_enum)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_mode: Option<TlsMode>,

    /// Path to the certificate of the Certificate Authority (CA) that the server
    /// has its certificate from. Without it, the built-in public CAs are trusted
    #[arg(long, value_name = "FILE")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<PathBuf>,

    /// Path to the client's TLS certificate for mTLS
    #[arg(long, value_name = "FILE")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<PathBuf>,

    /// Path to the client's TLS private key for mTLS
    #[arg(long, value_name = "FILE")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_key: Option<PathBuf>,

    /// Send requests together with the handshake when reconnecting (0-RTT) [default: true]
    #[arg(long, value_name = "BOOL")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zero_rtt: Option<bool>,

    /// Application-Layer protocol negotiation (ALPN) protocols [default: h3]
    #[arg(long, value_name = "PROTOCOLS", value_delimiter = ',')]
    #[serde(
        default,
        deserialize_with = "deserialize_alpn_protocols",
        skip_serializing_if = "Option::is_none"
    )]
    pub alpn_protocols: Option<Vec<Vec<u8>>>,

    /// Congestion control algorithm to use (e.g. bbr, cubic, newreno) [default: bbr]
    #[arg(long, value_name = "ALGORITHM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub congestion: Option<Congestion>,

    /// Initial congestion window size in bytes
    #[arg(long, value_name = "NUM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwnd_init: Option<u64>,

    /// Maximum idle time (in milliseconds) before closing the connection [default: 30000]
    #[arg(long, value_name = "TIME")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<u64>,

    /// Keep-alive interval (in milliseconds) [default: 8000]
    #[arg(long, value_name = "TIME")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_alive: Option<u64>,

    /// Maximum number of bidirectional streams that can be open simultaneously [default: 100]
    #[arg(long, value_name = "NUM")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_streams: Option<u64>,

    /// Maximum bytes (per stream) the peer may send before the application reads them.
    /// Streams only get as much as they need. Caps single-stream throughput at
    /// roughly `window / RTT` [default: 67108864]
    #[arg(long, value_name = "BYTES")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_receive_window: Option<u64>,

    /// Maximum bytes (whole connection) the peer may send before the application reads them [default: unlimited]
    #[arg(long, value_name = "BYTES")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receive_window: Option<u64>,

    /// Maximum unacknowledged bytes (whole connection) to buffer for sending [default: 67108864]
    #[arg(long, value_name = "BYTES")]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_window: Option<u64>,
}

impl TransportConfig {
    /// Takes what is set here, and the rest from `base`.
    fn or(self, base: Self) -> Self {
        Self {
            bind: self.bind.or(base.bind),
            server_name: self.server_name.or(base.server_name),
            tls_mode: self.tls_mode.or(base.tls_mode),
            ca_cert: self.ca_cert.or(base.ca_cert),
            client_cert: self.client_cert.or(base.client_cert),
            client_key: self.client_key.or(base.client_key),
            zero_rtt: self.zero_rtt.or(base.zero_rtt),
            alpn_protocols: self.alpn_protocols.or(base.alpn_protocols),
            congestion: self.congestion.or(base.congestion),
            cwnd_init: self.cwnd_init.or(base.cwnd_init),
            idle_timeout: self.idle_timeout.or(base.idle_timeout),
            keep_alive: self.keep_alive.or(base.keep_alive),
            max_streams: self.max_streams.or(base.max_streams),
            stream_receive_window: self.stream_receive_window.or(base.stream_receive_window),
            receive_window: self.receive_window.or(base.receive_window),
            send_window: self.send_window.or(base.send_window),
        }
    }
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            bind: None,
            server_name: None,
            tls_mode: Some(TlsMode::default()),
            ca_cert: None,
            client_cert: None,
            client_key: None,
            zero_rtt: Some(true),
            alpn_protocols: Some(default_alpn_protocols()),
            congestion: Some(Congestion::Bbr),
            cwnd_init: None,
            idle_timeout: Some(DEFAULT_IDLE_TIMEOUT),
            keep_alive: Some(DEFAULT_KEEP_ALIVE),
            max_streams: Some(100),
            stream_receive_window: Some(DEFAULT_STREAM_RECEIVE_WINDOW),
            receive_window: None,
            send_window: Some(DEFAULT_SEND_WINDOW),
        }
    }
}

/// Final service configuration with all defaults applied
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub secret: String,
    pub server: String,
    pub auth_option: Option<String>,
    pub endpoint: EndpointConfig,
    pub transport: TransportConfig,
    #[cfg(feature = "tracing")]
    pub logging: LoggingConfig,
}

/// Configuration builder that merges different configuration sources
/// and applies defaults in a clear, predictable order
pub struct ConfigBuilder {
    secret: Option<String>,
    server: Option<String>,
    auth_option: Option<String>,
    endpoint: EndpointConfig,
    transport: TransportConfig,
    #[cfg(feature = "tracing")]
    logging: LoggingConfig,
}

impl ConfigBuilder {
    /// Create a new builder with default values
    pub fn new() -> Self {
        Self {
            secret: None,
            server: None,
            auth_option: None,
            endpoint: EndpointConfig::default(),
            transport: TransportConfig::default(),
            #[cfg(feature = "tracing")]
            logging: LoggingConfig::default(),
        }
    }

    /// Merge JSON configuration into the builder
    pub fn merge_json(mut self, json: json::JsonConfig) -> Self {
        self.secret = json.secret.or(self.secret);
        self.server = json.server.or(self.server);
        self.auth_option = json.auth_option.or(self.auth_option);
        if let Some(endpoint) = json.endpoint {
            self.endpoint = endpoint.or(self.endpoint);
        }
        if let Some(transport) = json.transport {
            self.transport = transport.or(self.transport);
        }
        #[cfg(feature = "tracing")]
        if let Some(logging) = json.logging {
            self.logging = logging.or(self.logging);
        }
        self
    }

    /// Merge CLI configuration into the builder (CLI overrides JSON)
    pub fn merge_cli(self, cli: cli::CliConfig) -> Self {
        Self {
            secret: cli.secret.or(self.secret),
            server: cli.server.or(self.server),
            auth_option: cli.auth_option.or(self.auth_option),
            endpoint: cli.endpoint.or(self.endpoint),
            transport: cli.transport.or(self.transport),
            #[cfg(feature = "tracing")]
            logging: cli.logging.or(self.logging),
        }
    }

    /// Build the final ServiceConfig, validating required fields
    pub fn build(self) -> Result<ServiceConfig, String> {
        Ok(ServiceConfig {
            secret: self.secret.ok_or("missing required field: secret")?,
            server: self.server.ok_or("missing required field: server")?,
            auth_option: self.auth_option,
            endpoint: self.endpoint,
            transport: self.transport,
            #[cfg(feature = "tracing")]
            logging: self.logging,
        })
    }
}

impl Default for ConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Load configuration from command-line arguments and/or JSON file.
///
/// This function merges configurations in the following order:
/// 1. Default configuration values
/// 2. Values from JSON config file (if provided)
/// 3. Command-line argument overrides
///
/// # Returns
///
/// A `ServiceConfig` ready to use, or an error if required fields are missing.
#[cfg(feature = "binary")]
pub fn load() -> Result<ServiceConfig, Box<dyn std::error::Error>> {
    let args = <cli::Args as clap::Parser>::parse();
    let mut builder = ConfigBuilder::new();
    if let Some(path) = &args.config {
        builder = builder.merge_json(ombrac::config::load_file(path)?);
    }
    builder
        .merge_cli(args.overrides)
        .build()
        .map_err(Into::into)
}

/// Loads configuration from a JSON string.
///
/// This function is useful for programmatic configuration or when loading
/// from external sources (e.g., environment variables, API responses).
///
/// # Arguments
///
/// * `json_str` - A JSON string containing the configuration
///
/// # Returns
///
/// A `ServiceConfig` ready to use, or an error if parsing fails or required fields are missing.
pub fn load_from_json(json_str: &str) -> Result<ServiceConfig, Box<dyn std::error::Error>> {
    let json_config = json::JsonConfig::from_json_str(json_str)?;
    ConfigBuilder::new()
        .merge_json(json_config)
        .build()
        .map_err(Into::into)
}

/// Loads configuration from a JSON file.
///
/// This function reads configuration from a file path.
///
/// # Arguments
///
/// * `config_path` - Path to the JSON configuration file
///
/// # Returns
///
/// A `ServiceConfig` ready to use, or an error if the file doesn't exist,
/// parsing fails, or required fields are missing.
pub fn load_from_file(
    config_path: &std::path::Path,
) -> Result<ServiceConfig, Box<dyn std::error::Error>> {
    let json_config = json::JsonConfig::from_file(config_path)?;
    ConfigBuilder::new()
        .merge_json(json_config)
        .build()
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_json() -> &'static str {
        r#"{
            "secret": "topsecret",
            "server": "example.com:443"
        }"#
    }

    #[test]
    fn load_from_json_with_only_required_fields_uses_defaults() {
        let cfg = load_from_json(minimal_json()).unwrap();
        assert_eq!(cfg.secret, "topsecret");
        assert_eq!(cfg.server, "example.com:443");
        // Transport defaults applied
        assert_eq!(cfg.transport.tls_mode, Some(TlsMode::Tls));
        assert_eq!(cfg.transport.idle_timeout, Some(30000));
        assert_eq!(cfg.transport.keep_alive, Some(8000));
        assert_eq!(cfg.transport.max_streams, Some(100));
        assert_eq!(cfg.transport.zero_rtt, Some(true));
        assert_eq!(cfg.transport.stream_receive_window, Some(64 * 1024 * 1024));
        assert_eq!(cfg.transport.receive_window, None);
        assert_eq!(cfg.transport.send_window, Some(64 * 1024 * 1024));
    }

    #[test]
    fn load_from_json_missing_secret_fails() {
        let json = r#"{ "server": "example.com:443" }"#;
        let err = load_from_json(json).unwrap_err();
        assert!(err.to_string().contains("secret"));
    }

    #[test]
    fn load_from_json_missing_server_fails() {
        let json = r#"{ "secret": "s" }"#;
        let err = load_from_json(json).unwrap_err();
        assert!(err.to_string().contains("server"));
    }

    #[test]
    fn load_from_json_invalid_json_returns_error() {
        let result = load_from_json("not json {");
        assert!(result.is_err());
    }

    #[test]
    fn load_from_json_overrides_transport_defaults() {
        let json = r#"{
            "secret": "k",
            "server": "1.2.3.4:443",
            "transport": {
                "tls_mode": "insecure",
                "idle_timeout": 60000,
                "keep_alive": 4000,
                "max_streams": 200,
                "zero_rtt": false
            }
        }"#;
        let cfg = load_from_json(json).unwrap();
        assert_eq!(cfg.transport.tls_mode, Some(TlsMode::Insecure));
        assert_eq!(cfg.transport.idle_timeout, Some(60000));
        assert_eq!(cfg.transport.keep_alive, Some(4000));
        assert_eq!(cfg.transport.max_streams, Some(200));
        assert_eq!(cfg.transport.zero_rtt, Some(false));
    }

    #[test]
    fn cli_overrides_json_in_merge_order() {
        let json = json::JsonConfig {
            secret: Some("from_json".into()),
            server: Some("from_json:1".into()),
            auth_option: None,
            endpoint: None,
            transport: Some(TransportConfig {
                idle_timeout: Some(11111),
                keep_alive: Some(2222),
                ..Default::default()
            }),
            #[cfg(feature = "tracing")]
            logging: None,
        };

        let cli = cli::CliConfig {
            secret: Some("from_cli".into()),
            server: None, // CLI doesn't override → JSON wins
            auth_option: None,
            endpoint: EndpointConfig::default(),
            transport: TransportConfig {
                idle_timeout: Some(99999),
                keep_alive: None, // CLI doesn't override this one
                ..Default::default()
            },
            #[cfg(feature = "tracing")]
            logging: LoggingConfig::default(),
        };

        let cfg = ConfigBuilder::new()
            .merge_json(json)
            .merge_cli(cli)
            .build()
            .unwrap();

        assert_eq!(cfg.secret, "from_cli"); // CLI wins
        assert_eq!(cfg.server, "from_json:1"); // JSON wins (CLI absent)
        assert_eq!(cfg.transport.idle_timeout, Some(99999)); // CLI wins
        assert_eq!(cfg.transport.keep_alive, Some(2222)); // JSON wins (CLI absent)
    }

    #[test]
    fn json_config_roundtrips_serialization() {
        let json = r#"{
            "secret": "abc",
            "server": "127.0.0.1:5555",
            "transport": {
                "tls_mode": "tls",
                "congestion": "Bbr",
                "max_streams": 50
            }
        }"#;
        let parsed = json::JsonConfig::from_json_str(json).unwrap();
        let reserialized = serde_json::to_string(&parsed).unwrap();
        let reparsed = json::JsonConfig::from_json_str(&reserialized).unwrap();
        assert_eq!(reparsed.secret.as_deref(), Some("abc"));
        assert_eq!(reparsed.server.as_deref(), Some("127.0.0.1:5555"));
    }

    #[test]
    fn tls_mode_serializes_kebab_case() {
        let s_tls = serde_json::to_string(&TlsMode::Tls).unwrap();
        let s_mtls = serde_json::to_string(&TlsMode::MTls).unwrap();
        let s_insecure = serde_json::to_string(&TlsMode::Insecure).unwrap();
        assert_eq!(s_tls, "\"tls\"");
        assert_eq!(s_mtls, "\"m-tls\"");
        assert_eq!(s_insecure, "\"insecure\"");
    }

    #[test]
    fn tls_mode_default_is_tls() {
        assert_eq!(TlsMode::default(), TlsMode::Tls);
    }

    #[test]
    fn endpoint_config_defaults_are_empty() {
        let cfg = EndpointConfig::default();
        #[cfg(feature = "endpoint-socks")]
        assert!(cfg.socks.is_none());
        #[cfg(feature = "endpoint-http")]
        assert!(cfg.http.is_none());
        let _ = cfg;
    }

    #[test]
    fn load_from_file_missing_path_returns_error() {
        let path = std::path::Path::new("/this/path/does/not/exist/config.json");
        let result = load_from_file(path);
        assert!(result.is_err());
    }

    #[test]
    fn load_from_file_reads_real_file() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("ombrac-client-cfg-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"secret":"k","server":"1.1.1.1:443"}"#).unwrap();

        let cfg = load_from_file(&path).unwrap();
        assert_eq!(cfg.secret, "k");
        assert_eq!(cfg.server, "1.1.1.1:443");

        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn config_builder_build_fails_without_required_fields() {
        let err = ConfigBuilder::new().build().unwrap_err();
        assert!(err.contains("secret"));
    }

    #[cfg(feature = "endpoint-socks")]
    #[test]
    fn endpoint_socks_address_parses_from_json() {
        let json = r#"{
            "secret": "k",
            "server": "s:1",
            "endpoint": { "socks": "127.0.0.1:1080" }
        }"#;
        let cfg = load_from_json(json).unwrap();
        assert_eq!(cfg.endpoint.socks.unwrap().to_string(), "127.0.0.1:1080");
    }

    #[test]
    fn json_takes_the_same_spelling_as_the_command_line() {
        let load = |transport: &str| {
            load_from_json(&format!(
                r#"{{ "secret": "k", "server": "s:1", "transport": {transport} }}"#
            ))
            .map(|config| config.transport)
        };

        // The capitalized names were the only ones that JSON used to take.
        for (name, expected) in [
            ("bbr", Congestion::Bbr),
            ("cubic", Congestion::Cubic),
            ("newreno", Congestion::NewReno),
            ("Bbr", Congestion::Bbr),
            ("NewReno", Congestion::NewReno),
        ] {
            let transport = load(&format!(r#"{{ "congestion": "{name}" }}"#)).unwrap();
            assert_eq!(transport.congestion, Some(expected));
        }
        assert!(load(r#"{ "congestion": "reno" }"#).is_err());

        // Lists of bytes likewise.
        let h3 = b"h3".to_vec();
        let h2 = b"h2".to_vec();
        for (value, expected) in [
            (r#""h3""#, vec![h3.clone()]),
            (r#""h3, h2""#, vec![h3.clone(), h2.clone()]),
            (r#"["h3", "h2"]"#, vec![h3.clone(), h2.clone()]),
            ("[[104, 51]]", vec![h3.clone()]),
            ("null", vec![h3]),
        ] {
            let transport = load(&format!(r#"{{ "alpn_protocols": {value} }}"#)).unwrap();
            assert_eq!(transport.alpn_protocols, Some(expected), "{value}");
        }
        let error = load(r#"{ "alpn_protocols": 3 }"#).unwrap_err().to_string();
        assert!(error.contains("a protocol name"), "{error}");
    }

    #[test]
    fn flow_control_windows_merge_from_json_and_cli() {
        let json = json::JsonConfig::from_json_str(
            r#"{
                "secret": "k",
                "server": "s:1",
                "transport": {
                    "stream_receive_window": 8388608,
                    "receive_window": 20971520
                }
            }"#,
        )
        .unwrap();
        let args = <cli::Args as clap::Parser>::parse_from([
            "ombrac",
            "--config",
            "unused.json",
            "--receive-window",
            "33554432",
            "--send-window",
            "67108864",
        ]);
        let cfg = ConfigBuilder::new()
            .merge_json(json)
            .merge_cli(args.overrides)
            .build()
            .unwrap();

        assert_eq!(cfg.transport.stream_receive_window, Some(8388608)); // JSON only
        assert_eq!(cfg.transport.receive_window, Some(33554432)); // CLI wins
        assert_eq!(cfg.transport.send_window, Some(67108864)); // CLI only
    }
}
