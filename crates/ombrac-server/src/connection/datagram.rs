use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use moka::future::Cache;
use tokio::net::UdpSocket;
use tokio::sync::{OnceCell, Semaphore};
use tokio::task::AbortHandle;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use ombrac::metrics::Metrics;
use ombrac::protocol::{Address, UdpPacket};
use ombrac::reassembly::UdpReassembler;
use ombrac_macros::{info, warn};
use ombrac_transport::Connection;

use crate::connection::filter::AddressFilter;
use crate::connection::{dns, spawn_in_current_span};

// --- Resource Limits ---
const MAX_SESSIONS: u64 = 8192;
const MAX_CACHED_DOMAINS: u64 = 8192;
/// Most sessions only have one. With more than this, the oldest may change its address.
const MAX_SESSION_DOMAINS: usize = 16;
const MAX_UDP_RECV_BUFFER_SIZE: usize = 65535;

// --- Timeouts & TTL ---
const SESSION_IDLE_TIMEOUT: Duration = Duration::from_secs(65);
/// The cache only looks for idle sessions when it is used, or told to. Until
/// then they would keep their sockets.
const SESSION_CLEANUP_INTERVAL: Duration = Duration::from_secs(10);
/// How long new sessions use an address that was looked up for another one.
const DNS_CACHE_TTL: Duration = Duration::from_secs(300);
const DATAGRAM_SEND_TIMEOUT: Duration = Duration::from_secs(5);

// --- Retry Strategy ---
const SOCKET_BIND_RETRY_MAX: u32 = 3;
const SOCKET_BIND_RETRY_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct DatagramTunnel<C: Connection> {
    connection: Arc<C>,
    shutdown: CancellationToken,
    sessions: Cache<u64, Arc<DatagramSession>>,
    dns_cache: Cache<Bytes, IpAddr>,
    reassembler: Arc<UdpReassembler>,
    semaphore: Arc<Semaphore>,
    metrics: Metrics,
    filter: AddressFilter,
}

pub(crate) struct DatagramSession {
    // One socket per address family, opened for the first packet that needs it.
    ipv4: OnceCell<SessionSocket>,
    ipv6: OnceCell<SessionSocket>,
    /// Where the packets to a domain go. This stays the same during a session,
    /// as another address of the domain would not know what was sent so far.
    domains: Mutex<Vec<(Bytes, IpAddr)>>,
    upstream_bytes: AtomicU64,
    downstream_bytes: Arc<AtomicU64>,
    destination: Address,
    created_at: Instant,
}

impl DatagramSession {
    fn new(destination: Address) -> Self {
        Self {
            ipv4: OnceCell::new(),
            ipv6: OnceCell::new(),
            domains: Mutex::default(),
            upstream_bytes: AtomicU64::new(0),
            downstream_bytes: Arc::default(),
            destination,
            created_at: Instant::now(),
        }
    }

    /// Where the socket that can reach `dest` is, or will be.
    fn socket_for(&self, dest: SocketAddr) -> &OnceCell<SessionSocket> {
        match dest {
            SocketAddr::V4(_) => &self.ipv4,
            SocketAddr::V6(_) => &self.ipv6,
        }
    }

    fn domains(&self) -> MutexGuard<'_, Vec<(Bytes, IpAddr)>> {
        self.domains.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where packets for `address` go, if that is known without a DNS lookup.
    fn known_addr(&self, address: &Address) -> Option<SocketAddr> {
        match address {
            Address::SocketV4(addr) => Some(SocketAddr::V4(*addr)),
            Address::SocketV6(addr) => Some(SocketAddr::V6(*addr)),
            Address::Domain(domain, port) => {
                let domains = self.domains();
                let (_, ip) = domains.iter().find(|(known, _)| known == domain)?;
                Some(SocketAddr::new(*ip, *port))
            }
        }
    }

    /// Keeps the address that was looked up for the packets of this session,
    /// unless another packet was faster. Returns the one that is used.
    fn keep_addr(&self, address: &Address, found: SocketAddr) -> SocketAddr {
        let Address::Domain(domain, port) = address else {
            return found;
        };
        let mut domains = self.domains();
        if let Some((_, ip)) = domains.iter().find(|(known, _)| known == domain) {
            return SocketAddr::new(*ip, *port);
        }
        if domains.len() == MAX_SESSION_DOMAINS {
            domains.remove(0);
        }
        domains.push((domain.clone(), found.ip()));
        found
    }

    fn count_upstream(&self, data: &Bytes) {
        self.upstream_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
    }
}

/// A socket of a session, and the task that reads from it.
struct SessionSocket {
    socket: Arc<UdpSocket>,
    downstream: AbortHandle,
}

impl Drop for SessionSocket {
    fn drop(&mut self) {
        self.downstream.abort();
    }
}

impl<C: Connection> DatagramTunnel<C> {
    pub(crate) fn new(
        connection: Arc<C>,
        shutdown: CancellationToken,
        metrics: Metrics,
        max_concurrent_handlers: usize,
        filter: AddressFilter,
    ) -> Self {
        Self {
            connection,
            shutdown,
            sessions: Self::create_session_cache(metrics.clone()),
            dns_cache: Self::create_dns_cache(),
            reassembler: Arc::new(UdpReassembler::default()),
            semaphore: Arc::new(Semaphore::new(max_concurrent_handlers)),
            metrics,
            filter,
        }
    }

    fn create_session_cache(metrics: Metrics) -> Cache<u64, Arc<DatagramSession>> {
        Cache::builder()
            .max_capacity(MAX_SESSIONS)
            .time_to_idle(SESSION_IDLE_TIMEOUT)
            .eviction_listener(move |session_id, session: Arc<DatagramSession>, _cause| {
                let c = metrics.counters();
                c.udp_sessions_closed.fetch_add(1, Ordering::Relaxed);
                c.bytes_rx.fetch_add(
                    session.upstream_bytes.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );
                c.bytes_tx.fetch_add(
                    session.downstream_bytes.load(Ordering::Relaxed),
                    Ordering::Relaxed,
                );

                info!(
                    session_id = *session_id,
                    dest = %session.destination,
                    up = session.upstream_bytes.load(Ordering::Relaxed),
                    down = session.downstream_bytes.load(Ordering::Relaxed),
                    duration = session.created_at.elapsed().as_millis(),
                    reason = %"ok",
                );
            })
            .build()
    }

    fn create_dns_cache() -> Cache<Bytes, IpAddr> {
        Cache::builder()
            .max_capacity(MAX_CACHED_DOMAINS)
            // Not by idle time, or a domain that is always in use would keep its
            // first address forever.
            .time_to_live(DNS_CACHE_TTL)
            .build()
    }

    /// Main loop to accept incoming datagrams from the client connection.
    pub(crate) async fn accept_loop(self) -> io::Result<()> {
        let tunnel = Arc::new(self);
        let result = tunnel.run().await;
        // Handlers may still hold the tunnel while they wait for DNS, so end
        // the sessions here instead of leaving that to the last of them.
        tunnel.shutdown.cancel();
        tunnel.sessions.invalidate_all();
        tunnel.sessions.run_pending_tasks().await;
        result
    }

    async fn run(self: &Arc<Self>) -> io::Result<()> {
        let mut cleanup = tokio::time::interval(SESSION_CLEANUP_INTERVAL);
        cleanup.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                _ = cleanup.tick() => self.sessions.run_pending_tasks().await,
                result = self.connection.read_datagram() => {
                    match result {
                        Ok(packet_bytes) => {
                            if let Err(e) = self.handle_upstream_packet(packet_bytes).await {
                                warn!("failed to handle upstream packet: {}", e);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                            tokio::time::sleep(Duration::from_millis(1)).await;
                            continue
                        },
                        Err(e) => return Err(e),
                    };
                }
            }
        }
        Ok(())
    }

    /// Handles a single upstream packet from the client.
    /// This involves decoding, reassembly, session management, and forwarding to the destination.
    async fn handle_upstream_packet(self: &Arc<Self>, packet_bytes: Bytes) -> io::Result<()> {
        let packet = match UdpPacket::decode(&packet_bytes) {
            Ok(p) => p,
            Err(e) => {
                warn!("failed to decode udp packet from connection: {e}");
                return Ok(()); // Not an IO error, just a bad packet
            }
        };

        // Reassemble packet if fragmented
        let is_fragment = matches!(packet, UdpPacket::Fragmented { .. });
        let reassembled = self.reassembler.process(packet).await?;
        if is_fragment && reassembled.is_some() {
            self.metrics
                .counters()
                .reassemblies_completed
                .fetch_add(1, Ordering::Relaxed);
        }
        let Some((session_id, address, data)) = reassembled else {
            return Ok(());
        };

        // Packets of a known session to a known address leave right here. That
        // keeps them in order and costs no task for each of them.
        if let Some(session) = self.sessions.get(&session_id).await
            && let Some(dest) = session.known_addr(&address)
            && self.filter.allows(&dest)
            && let Some(SessionSocket { socket, .. }) = session.socket_for(dest).get()
        {
            session.count_upstream(&data);
            match socket.try_send_to(&data, dest) {
                Ok(_) => return Ok(()),
                // The socket buffer is full, so wait for space in a task.
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let socket = Arc::clone(socket);
                    self.spawn_limited(async move {
                        if let Err(err) = socket.send_to(&data, dest).await {
                            warn!("failed to send udp packet to {address}: {err}");
                        }
                    })
                    .await;
                }
                Err(err) => warn!("failed to send udp packet to {address}: {err}"),
            }
            return Ok(());
        }

        // Anything else may have to wait for DNS. Do that in a task, so that it
        // does not hold up the packets of other sessions.
        let tunnel = Arc::clone(self);
        self.spawn_limited(async move {
            let dest = match lookup_host(&tunnel.dns_cache, tunnel.filter, &address).await {
                Ok(dest) => dest,
                Err(err) => {
                    warn!("dropped udp packet to {address}: {err}");
                    return;
                }
            };
            let session = tunnel.get_or_create_session(session_id, &address).await;
            let dest = session.keep_addr(&address, dest);
            let socket = match tunnel.get_or_open_socket(session_id, &session, dest).await {
                Ok(socket) => socket,
                Err(err) => {
                    warn!("failed to open a udp socket: {err}");
                    return;
                }
            };
            session.count_upstream(&data);
            if let Err(err) = socket.send_to(&data, dest).await {
                warn!("failed to send udp packet to {address}: {err}");
            }
        })
        .await;

        Ok(())
    }

    /// Spawns a packet handler, after waiting for one of the limited permits.
    async fn spawn_limited(&self, handler: impl Future<Output = ()> + Send + 'static) {
        let Ok(permit) = self.semaphore.clone().acquire_owned().await else {
            warn!("semaphore closed, dropping packet");
            return;
        };
        spawn_in_current_span(async move {
            // Permit is automatically released when dropped
            let _permit = permit;
            handler.await;
        });
    }

    /// Retrieves an existing session or creates a new one.
    async fn get_or_create_session(
        &self,
        session_id: u64,
        dest_addr: &Address,
    ) -> Arc<DatagramSession> {
        self.sessions
            .get_with(session_id, async {
                self.metrics
                    .counters()
                    .udp_sessions_opened
                    .fetch_add(1, Ordering::Relaxed);
                Arc::new(DatagramSession::new(dest_addr.clone()))
            })
            .await
    }

    /// Retrieves the socket of a session that can reach `dest`. A new one gets
    /// a task that sends what it receives to the client.
    async fn get_or_open_socket<'a>(
        &self,
        session_id: u64,
        session: &'a DatagramSession,
        dest: SocketAddr,
    ) -> io::Result<&'a UdpSocket> {
        let opened = session
            .socket_for(dest)
            .get_or_try_init(|| async {
                let bind_addr = match dest {
                    SocketAddr::V4(_) => "0.0.0.0:0",
                    SocketAddr::V6(_) => "[::]:0",
                };
                let socket = Arc::new(Self::bind_udp_socket_with_retry(bind_addr).await?);
                let downstream = self.spawn_downstream_loop(
                    session_id,
                    socket.clone(),
                    session.downstream_bytes.clone(),
                );
                Ok::<_, io::Error>(SessionSocket { socket, downstream })
            })
            .await?;
        Ok(&opened.socket)
    }

    /// Binds a UDP socket with retry logic to handle transient resource exhaustion.
    async fn bind_udp_socket_with_retry(bind_addr: &str) -> io::Result<UdpSocket> {
        let mut last_error = None;
        for attempt in 0..SOCKET_BIND_RETRY_MAX {
            match UdpSocket::bind(bind_addr).await {
                Ok(socket) => return Ok(socket),
                Err(e) => {
                    last_error = Some(e);
                    if attempt < SOCKET_BIND_RETRY_MAX - 1 {
                        tokio::time::sleep(SOCKET_BIND_RETRY_INTERVAL).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            io::Error::other(format!(
                "UDP socket bind failed after {SOCKET_BIND_RETRY_MAX} retries"
            ))
        }))
    }

    /// Spawns a new asynchronous task to handle the downstream traffic for a session.
    fn spawn_downstream_loop(
        &self,
        session_id: u64,
        socket: Arc<UdpSocket>,
        downstream_bytes: Arc<AtomicU64>,
    ) -> AbortHandle {
        let handler = DownstreamHandler {
            connection: Arc::clone(&self.connection),
            shutdown: self.shutdown.child_token(),
            session_id,
            socket,
            downstream_bytes,
        };
        tokio::spawn(handler.accept_loop()).abort_handle()
    }
}

struct DownstreamHandler<C: Connection> {
    connection: Arc<C>,
    session_id: u64,
    socket: Arc<UdpSocket>,
    shutdown: CancellationToken,
    downstream_bytes: Arc<AtomicU64>,
}

impl<C: Connection> DownstreamHandler<C> {
    /// Runs the downstream loop, receiving packets from the destination and sending them to the client connection.
    async fn accept_loop(self) {
        let mut buf = vec![0u8; MAX_UDP_RECV_BUFFER_SIZE];

        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => break,
                result = self.socket.recv_from(&mut buf) => {
                    match result {
                        Ok((len, from_addr)) => {
                            let address = Address::from(from_addr);
                            let data = Bytes::copy_from_slice(&buf[..len]);
                            self.downstream_bytes.fetch_add(len as u64, Ordering::Relaxed);

                            if let Err(err) = self.send_datagrams(address, data).await {
                                warn!("failed to send packet to client: {err}");
                            }
                        },
                        Err(err) => {
                            warn!("failed to receive from remote socket: {err}");
                        }
                    };
                }
            }
        }
    }

    /// Sends a UDP packet to the client.
    ///
    /// Fails if it is too large, see [`UdpPacket::encode_datagrams`].
    async fn send_datagrams(&self, address: Address, data: Bytes) -> io::Result<()> {
        let max_size = self.connection.max_datagram_size();
        let datagrams = UdpPacket::encode_datagrams(self.session_id, address, data, max_size)?;
        let send = async {
            for datagram in datagrams {
                self.connection.send_datagram(datagram).await?;
            }
            Ok(())
        };
        // Add timeout to prevent permanent blocking
        tokio::time::timeout(DATAGRAM_SEND_TIMEOUT, send)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("send_datagram timeout after {:?}", DATAGRAM_SEND_TIMEOUT),
                )
            })?
    }
}

/// Finds out where to send packets for `address`.
///
/// # Errors
///
/// Returns an error if DNS resolution fails, or clients may not reach the address.
async fn lookup_host(
    dns_cache: &Cache<Bytes, IpAddr>,
    filter: AddressFilter,
    address: &Address,
) -> io::Result<SocketAddr> {
    let (domain, port) = match address {
        Address::SocketV4(addr) => return filter.check(SocketAddr::V4(*addr)),
        Address::SocketV6(addr) => return filter.check(SocketAddr::V6(*addr)),
        Address::Domain(domain, port) => (domain, *port),
    };

    // The cache only has addresses that clients may reach.
    if let Some(ip) = dns_cache.get(domain).await {
        return Ok(SocketAddr::new(ip, port));
    }

    // Use shared DNS resolver for DNS resolution. The result is never empty.
    let addr = filter.apply(dns::resolve_all(domain, port).await?)?[0];

    // Cache only the IP: the port belongs to the packet, not the domain.
    // Note: There's a race condition here where multiple tasks might resolve
    // the same domain concurrently, but that's acceptable - we'll just cache
    // the first successful result, and subsequent lookups will use the cache.
    dns_cache.insert(domain.clone(), addr.ip()).await;
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    fn domain(address: &str) -> Address {
        Address::try_from(address).unwrap()
    }

    #[test]
    fn a_session_stays_with_the_address_of_a_domain() {
        let game = domain("game.example:1000");
        let session = DatagramSession::new(game.clone());
        assert_eq!(session.known_addr(&game), None);

        let first = addr("192.0.2.1:1000");
        assert_eq!(session.keep_addr(&game, first), first);
        assert_eq!(session.known_addr(&game), Some(first));
        // Somebody else has looked it up again meanwhile.
        assert_eq!(session.keep_addr(&game, addr("192.0.2.2:1000")), first);
        // The port belongs to the packet.
        assert_eq!(
            session.known_addr(&domain("game.example:2000")),
            Some(addr("192.0.2.1:2000"))
        );
    }

    #[test]
    fn a_session_with_many_domains_takes_little_memory() {
        let session = DatagramSession::new(domain("0.example:53"));
        for i in 0..100 {
            let address = domain(&format!("{i}.example:53"));
            session.keep_addr(&address, addr("192.0.2.1:53"));
        }
        assert_eq!(session.domains().len(), MAX_SESSION_DOMAINS);
        assert!(session.known_addr(&domain("99.example:53")).is_some());
        assert_eq!(session.known_addr(&domain("0.example:53")), None);
    }
}
