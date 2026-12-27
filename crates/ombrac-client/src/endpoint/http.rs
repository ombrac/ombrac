use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, combinators::BoxBody};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::rt::TokioIo;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

use ombrac::protocol::Address;
use ombrac_macros::{error, info};
use ombrac_transport::io::{RelayStats, relay};
use ombrac_transport::quic::Connection as QuicConnection;
use ombrac_transport::quic::client::Client as QuicClient;

use crate::client::Client;
use crate::connection::TunnelStream;

type QuicStream = <QuicConnection as ombrac_transport::Connection>::Stream;
type HttpResult = Result<Response<BoxBody<Bytes, hyper::Error>>, hyper::Error>;
type HyperClientBuilder = hyper::client::conn::http1::Builder;
type HyperServerBuilder = hyper::server::conn::http1::Builder;

pub struct Server {
    client: Arc<Client<QuicClient, QuicConnection>>,
    fast_open: bool,
}

impl Server {
    pub fn new(client: Arc<Client<QuicClient, QuicConnection>>) -> Self {
        Self {
            client,
            fast_open: false,
        }
    }

    /// Whether to report success for a domain before the server has reached it.
    ///
    /// Saves a round trip. If the server fails, the connection is reset. This
    /// does not apply to IP addresses, because an application that resolves
    /// names itself tries the next address when the first one fails.
    pub fn fast_open(mut self, enabled: bool) -> Self {
        self.fast_open = enabled;
        self
    }

    pub async fn accept_loop(
        &self,
        listener: TcpListener,
        shutdown_signal: impl Future<Output = ()>,
    ) -> io::Result<()> {
        tokio::pin!(shutdown_signal);

        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown_signal => {
                    return Ok(());
                },
                result = listener.accept() => {
                    let (stream, remote_addr) = match result {
                        Ok(res) => res,
                        Err(e) => {
                            error!(error = %e, "failed to accept connection");
                            super::pause_after_accept_error().await;
                            continue;
                        }
                    };

                    let _ = stream.set_nodelay(true);
                    let client = self.client.clone();
                    let fast_open = self.fast_open;
                    tokio::spawn(async move {
                        let io = TokioIo::new(stream);
                        let service = hyper::service::service_fn(move |req| {
                            Self::proxy_handler(req, client.clone(), remote_addr, fast_open)
                        });

                        if let Err(e) = HyperServerBuilder::new()
                            .preserve_header_case(true)
                            .title_case_headers(true)
                            .serve_connection(io, service)
                            .with_upgrades()
                            .await
                            && !is_connection_closed_error(&e) {
                                error!(
                                    src_addr = %remote_addr,
                                    error = %e,
                                    "failed to serve connection"
                                );
                            }
                    });
                }
            }
        }
    }

    async fn proxy_handler(
        req: Request<hyper::body::Incoming>,
        client: Arc<Client<QuicClient, QuicConnection>>,
        remote_addr: SocketAddr,
        fast_open: bool,
    ) -> HttpResult {
        let target_addr = match Self::extract_target_address(&req) {
            Ok(addr) => addr,
            Err(response) => return Ok(*response),
        };

        // The answer to a plain request comes from the destination, so there we
        // learn about a failure in time without waiting for the connection.
        let early = req.method() != Method::CONNECT
            || (fast_open && matches!(target_addr, Address::Domain(..)));
        let result = if early {
            client.open_early(target_addr.clone()).await
        } else {
            client.open_bidirectional(target_addr.clone()).await
        };
        let outbound_conn = match result {
            Ok(conn) => conn,
            Err(e) => {
                error!(
                    dst_addr = %target_addr,
                    error = %e,
                    "failed to open outbound connection"
                );
                return Ok(Self::create_error_response(StatusCode::SERVICE_UNAVAILABLE));
            }
        };

        if req.method() == Method::CONNECT {
            Self::handle_connect(req, outbound_conn, remote_addr, target_addr).await
        } else {
            Self::handle_http(req, outbound_conn, remote_addr, target_addr).await
        }
    }

    async fn handle_connect(
        req: Request<hyper::body::Incoming>,
        mut dest_stream: TunnelStream<QuicStream>,
        remote_addr: SocketAddr,
        target_addr: Address,
    ) -> HttpResult {
        tokio::spawn(async move {
            match hyper::upgrade::on(req).await {
                Ok(upgraded) => {
                    let (stats, result) = Self::tunnel(upgraded, &mut dest_stream).await;
                    match result {
                        Ok(()) => {
                            info!(
                                src_addr = %remote_addr,
                                dst_addr = %target_addr,
                                send = stats.to_tunnel,
                                recv = stats.from_tunnel,
                                "tcp connect"
                            );
                        }
                        Err(err) => {
                            error!(
                                src_addr = %remote_addr,
                                dst_addr = %target_addr,
                                send = stats.to_tunnel,
                                recv = stats.from_tunnel,
                                error = %err,
                                "tcp connect"
                            );
                        }
                    }
                }
                Err(e) => {
                    error!(
                        src_addr = %remote_addr,
                        error = %e,
                        "upgrade error"
                    );
                }
            }
        });

        Ok(Response::new(empty_body()))
    }

    /// Relays the connection of the application once it is no longer HTTP.
    async fn tunnel(
        upgraded: hyper::upgrade::Upgraded,
        dest_stream: &mut TunnelStream<QuicStream>,
    ) -> (RelayStats, io::Result<()>) {
        let parts = match upgraded.downcast::<TokioIo<TcpStream>>() {
            Ok(parts) => parts,
            Err(_) => {
                let error = io::Error::other("not a TCP connection");
                return (RelayStats::default(), Err(error));
            }
        };
        let mut stream = parts.io.into_inner();

        // What the application has sent together with its request
        let early_data = parts.read_buf;
        let (stats, result) = match dest_stream.write_all(&early_data).await {
            Ok(()) => {
                let (mut stats, result) = relay(&mut stream, dest_stream).await;
                stats.to_tunnel += early_data.len() as u64;
                (stats, result)
            }
            Err(e) => (RelayStats::default(), Err(e)),
        };
        if result.is_err() {
            // Reset the connection, or the application would take what it
            // received for everything.
            let _ = stream.set_zero_linger();
        }
        (stats, result)
    }

    async fn handle_http(
        mut req: Request<hyper::body::Incoming>,
        outbound_conn: TunnelStream<QuicStream>,
        remote_addr: SocketAddr,
        target_addr: Address,
    ) -> HttpResult {
        let io = TokioIo::new(outbound_conn);

        let (mut sender, conn) = HyperClientBuilder::new()
            .preserve_header_case(true)
            .title_case_headers(true)
            .handshake(io)
            .await?;

        tokio::spawn(async move {
            if let Err(err) = conn.await {
                error!(
                    src_addr = %remote_addr,
                    dst_addr = %target_addr,
                    error = ?err,
                    "connection failed"
                );
            }
        });

        request_for_origin(&mut req);

        // Fails if the server can't reach the destination, among others. The
        // task above logs the reason.
        match sender.send_request(req).await {
            Ok(mut resp) => {
                remove_connection_headers(resp.headers_mut());
                Ok(resp.map(|b| b.boxed()))
            }
            Err(_) => Ok(Self::create_error_response(StatusCode::SERVICE_UNAVAILABLE)),
        }
    }

    fn extract_target_address(
        req: &Request<hyper::body::Incoming>,
    ) -> Result<Address, Box<Response<BoxBody<Bytes, hyper::Error>>>> {
        let host = req.uri().host().ok_or_else(|| {
            error!("request uri does not contain a host");
            Self::create_error_response(StatusCode::BAD_REQUEST)
        })?;

        let port = req
            .uri()
            .port_u16()
            .unwrap_or(if req.uri().scheme_str() == Some("https") {
                443
            } else {
                80
            });
        let addr_str = format!("{}:{}", host, port);

        Ok(Address::try_from(addr_str).map_err(|e| {
            error!(
                error = %e,
                "invalid target address format"
            );
            Self::create_error_response(StatusCode::BAD_REQUEST)
        })?)
    }

    fn create_error_response(status: StatusCode) -> Response<BoxBody<Bytes, hyper::Error>> {
        let mut resp = Response::new(empty_body());
        *resp.status_mut() = status;
        resp
    }
}

/// Turns a request to a proxy into the one that the destination expects.
///
/// Clients address a proxy with the full URL, and may add headers for it. The
/// destination must not see them: they can hold a password.
fn request_for_origin<B>(req: &mut Request<B>) {
    remove_connection_headers(req.headers_mut());
    req.headers_mut().remove(header::PROXY_AUTHORIZATION);

    // The URL decides about the host, not the header (RFC 9112, section 3.2.2).
    let host = req.uri().authority().map(|authority| {
        let authority = authority.as_str();
        // Without a user name and password
        authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host)
    });
    if let Some(host) = host.and_then(|host| HeaderValue::from_str(host).ok()) {
        req.headers_mut().insert(header::HOST, host);
    }

    let path = req.uri().path_and_query().cloned();
    *req.uri_mut() = path.map_or_else(|| Uri::from_static("/"), Uri::from);
}

/// Removes the headers that are about one connection and end at a proxy
/// (RFC 9110, section 7.6.1). The body keeps its headers, `hyper` handles them.
fn remove_connection_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .filter(|name| *name != header::TRANSFER_ENCODING && *name != header::CONTENT_LENGTH)
        .collect();
    for name in named {
        headers.remove(name);
    }
    headers.remove(header::CONNECTION);
    headers.remove("proxy-connection");
    headers.remove("keep-alive");
}

fn empty_body() -> BoxBody<Bytes, hyper::Error> {
    http_body_util::Empty::new()
        .map_err(|never| match never {})
        .boxed()
}

fn is_connection_closed_error(e: &hyper::Error) -> bool {
    e.to_string().contains("connection closed")
}
