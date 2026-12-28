pub mod client;
pub mod config;
pub mod connection;
#[cfg(any(feature = "endpoint-socks", feature = "endpoint-http"))]
pub mod endpoint;
pub mod service;

#[cfg(all(feature = "binary", unix))]
pub use ombrac::limits;
#[cfg(feature = "binary")]
pub use ombrac::logging;

// Re-export commonly used types for convenience
pub use config::{EndpointConfig, ServiceConfig, TransportConfig};
pub use service::{Error as ServiceError, OmbracClient, Result as ServiceResult};
