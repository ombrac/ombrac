//! Ombrac protocol implementation
//!
//! This crate provides the core protocol components:
//! - **auth**: Proofs that both sides know the secret
//! - **config**: Common parts of the client and server configuration (feature `config`)
//! - **codec**: Message encoding/decoding with length-delimited framing
//! - **protocol**: Protocol message definitions and serialization
//! - **reassembly**: UDP packet fragmentation and reassembly

pub mod auth;
pub mod codec;
#[cfg(feature = "config")]
pub mod config;
#[cfg(feature = "logging")]
pub mod logging;
pub mod metrics;
pub mod protocol;
pub mod reassembly;
