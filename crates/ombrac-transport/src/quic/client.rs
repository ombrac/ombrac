use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ombrac_macros::{debug, info, warn};

use super::Result;
use crate::quic::TransportConfig;

#[derive(Debug, Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub server_name: String,
    pub server_addr: SocketAddr,

    pub enable_zero_rtt: bool,
    pub alpn_protocols: Vec<Vec<u8>>,
    pub skip_server_verification: bool,
    pub root_ca_path: Option<PathBuf>,
    pub client_cert_key_paths: Option<(PathBuf, PathBuf)>,

    transport_config: Arc<ombrac_quic::TransportConfig>,
}

impl Config {
    pub fn new(server_addr: SocketAddr, server_name: String) -> Self {
        let default_bind_addr = match server_addr {
            SocketAddr::V4(_) => SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0),
            SocketAddr::V6(_) => SocketAddr::new(Ipv6Addr::UNSPECIFIED.into(), 0),
        };

        Self {
            server_name,
            server_addr,
            bind_addr: default_bind_addr,
            root_ca_path: None,
            client_cert_key_paths: None,
            skip_server_verification: false,
            enable_zero_rtt: false,
            alpn_protocols: Vec::new(),
            transport_config: Arc::new(ombrac_quic::TransportConfig::default()),
        }
    }

    pub fn transport_config(&mut self, config: TransportConfig) {
        self.transport_config = Arc::new(config.0)
    }

    fn build_endpoint_config(&self) -> Result<ombrac_quic::EndpointConfig> {
        Ok(ombrac_quic::EndpointConfig::default())
    }

    fn build_client_config(&self) -> Result<ombrac_quic::ClientConfig> {
        use ombrac_quic::crypto::rustls::QuicClientConfig;

        let crypto_config = Arc::new(QuicClientConfig::try_from(self.build_tls_config()?)?);

        let mut client_config = ombrac_quic::ClientConfig::new(crypto_config);
        client_config.transport_config(self.transport_config.clone());

        Ok(client_config)
    }

    fn build_tls_config(&self) -> Result<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        if let Some(path) = &self.root_ca_path {
            let certs = super::load_certificates(path)?;
            roots.add_parsable_certificates(certs);
        } else {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        }

        let config_builder =
            rustls::ClientConfig::builder_with_provider(Arc::new(crypto_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_root_certificates(roots);

        let mut tls_config = if let Some((cert_path, key_path)) = &self.client_cert_key_paths {
            let client_certs = super::load_certificates(cert_path)?;
            let client_key = super::load_private_key(key_path)?;
            config_builder.with_client_auth_cert(client_certs, client_key)?
        } else {
            config_builder.with_no_client_auth()
        };

        tls_config.alpn_protocols = self.alpn_protocols.clone();

        if self.skip_server_verification {
            warn!("tls certificate verification is DISABLED - this is not secure!");
            tls_config
                .dangerous()
                .set_certificate_verifier(Arc::new(cert_verifier::NullVerifier));
        }

        if self.enable_zero_rtt {
            tls_config.enable_early_data = true;
        }

        Ok(tls_config)
    }
}

/// Offers the cipher first that this device computes fastest. The server follows this order.
///
/// The default order starts with AES-256, whose longer key only costs time here: nobody can search
/// through the keys of AES-128 either. Devices without instructions for AES, such as many routers,
/// are several times faster with ChaCha20.
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    use rustls::CipherSuite;

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let has_aes = std::arch::is_x86_feature_detected!("aes");
    #[cfg(target_arch = "aarch64")]
    let has_aes = std::arch::is_aarch64_feature_detected!("aes");
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
    let has_aes = false;

    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .cipher_suites
        .sort_by_key(|suite| match suite.suite() {
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => has_aes as u8 * 2,
            CipherSuite::TLS13_AES_128_GCM_SHA256 => 1,
            _ => 2,
        });
    provider
}

const CLOSE_REASON: &[u8] = b"Client shutting down";
const CLOSE_LIMIT: Duration = Duration::from_millis(500);

pub struct Client {
    config: Config,
    endpoint: ombrac_quic::Endpoint,
}

fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    super::enlarge_receive_buffer(&socket);
    Ok(socket)
}

impl Client {
    pub fn new(config: Config) -> Result<Self> {
        let socket = bind(config.bind_addr)?;
        let client_config = config.build_client_config()?;
        let endpoint_config = config.build_endpoint_config()?;

        let runtime = ombrac_quic::default_runtime()
            .ok_or_else(|| io::Error::other("no async runtime found"))?;
        let mut endpoint = ombrac_quic::Endpoint::new_with_abstract_socket(
            endpoint_config,
            None,
            runtime.wrap_udp_socket(socket)?,
            runtime,
        )?;
        endpoint.set_default_client_config(client_config);

        Ok(Self { config, endpoint })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn rebind(&self) -> Result<()> {
        self.endpoint.rebind(bind(self.config.bind_addr)?)?;
        Ok(())
    }

    pub async fn connect(&self) -> Result<ombrac_quic::Connection> {
        let connecting = self
            .endpoint
            .connect(self.config.server_addr, &self.config.server_name)?;

        let (connection, _is_zero_rtt_accepted) = if self.config.enable_zero_rtt {
            match connecting.into_0rtt() {
                Ok((conn, zero_rtt_accepted)) => {
                    let is_accepted = zero_rtt_accepted.await;
                    if !is_accepted {
                        warn!("zero-rtt connection not accepted by server");
                    }

                    (conn, is_accepted)
                }
                Err(conn) => {
                    debug!("zero-rtt not available, using regular connection");
                    (conn.await?, false)
                }
            }
        } else {
            (connecting.await?, false)
        };

        info!(
            server = %self.config.server_name,
            addr = %self.config.server_addr,
            zero_rtt = if _is_zero_rtt_accepted { Some(true) } else { None },
            "connection established"
        );

        Ok(connection)
    }
}

impl crate::Initiator for Client {
    type Connection = ombrac_quic::Connection;

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Client::local_addr(self).map_err(io::Error::other)
    }

    async fn rebind(&self) -> io::Result<()> {
        Client::rebind(self).map_err(io::Error::other)
    }

    async fn connect(&self) -> io::Result<Self::Connection> {
        Client::connect(self).await.map_err(io::Error::other)
    }

    async fn close(&self) {
        self.endpoint.close(0u32.into(), CLOSE_REASON);
        // An answer may never come, for example without a network.
        let _ = tokio::time::timeout(CLOSE_LIMIT, self.endpoint.wait_idle()).await;
    }
}

mod cert_verifier {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};

    #[derive(Debug)]
    pub struct NullVerifier;

    impl ServerCertVerifier for NullVerifier {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            rustls::crypto::aws_lc_rs::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
                .to_vec()
        }
    }
}
