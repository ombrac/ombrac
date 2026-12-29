pub mod config;
pub mod connection;
pub mod service;

#[cfg(all(feature = "binary", unix))]
pub use ombrac::limits;
#[cfg(feature = "binary")]
pub use ombrac::logging;

// Re-export commonly used types for convenience
pub use config::{ConnectionConfig, ServiceConfig, TransportConfig};
pub use service::{Error as ServiceError, OmbracServer, Result as ServiceResult};
