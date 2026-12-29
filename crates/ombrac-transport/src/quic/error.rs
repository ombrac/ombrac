use std::io;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),

    #[error(transparent)]
    Rustls(#[from] rustls::Error),

    #[error(transparent)]
    Rcgen(#[from] rcgen::Error),

    #[error(transparent)]
    QuinnRustls(#[from] ombrac_quic::crypto::rustls::NoInitialCipherSuite),

    #[error(transparent)]
    QuinnConnect(#[from] ombrac_quic::ConnectError),

    #[error(transparent)]
    QuinnConnection(#[from] ombrac_quic::ConnectionError),

    #[cfg(feature = "datagram")]
    #[error(transparent)]
    QuinnSendDatagram(#[from] ombrac_quic::SendDatagramError),

    #[error(transparent)]
    QuinnVarInt(#[from] ombrac_quic::VarIntBoundsExceeded),

    #[error("certificate or key must be provided when TLS is enabled")]
    ServerMissingCertificate,

    #[error("invalid congestion algorithm")]
    InvalidCongestion,

    #[error("flow-control window must be greater than zero")]
    InvalidWindow,

    #[error("connection closed")]
    ConnectionClosed,
}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        match err {
            Error::Io(e) => e,
            Error::QuinnConnect(e) => io::Error::new(io::ErrorKind::InvalidInput, e),
            Error::QuinnConnection(e) if is_tls_error(&e) => {
                io::Error::new(io::ErrorKind::InvalidData, e)
            }
            Error::QuinnConnection(e) => super::ConnectionError::from(e).into(),
            _ => io::Error::other(err),
        }
    }
}

/// Whether the two sides could not agree on TLS, for example because one does
/// not trust the certificate of the other.
fn is_tls_error(error: &ombrac_quic::ConnectionError) -> bool {
    use ombrac_quic::ConnectionError::*;
    let code = match error {
        TransportError(error) => error.code,
        ConnectionClosed(close) => close.error_code,
        _ => return false,
    };
    // The codes that QUIC sets aside for the alerts of TLS (RFC 9001, section 4.8).
    (0x100..0x200).contains(&u64::from(code))
}
