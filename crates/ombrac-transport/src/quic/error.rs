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

    #[error("Certificate or Key must be provided when TLS is enabled")]
    ServerMissingCertificate,

    #[error("Invalid congestion algorithm")]
    InvalidCongestion,

    #[error("Flow-control window must be greater than zero")]
    InvalidWindow,

    #[error("ConnectionClosed")]
    ConnectionClosed,
}

impl From<Error> for io::Error {
    fn from(err: Error) -> Self {
        match err {
            Error::Io(e) => e,
            _ => io::Error::other(err),
        }
    }
}
