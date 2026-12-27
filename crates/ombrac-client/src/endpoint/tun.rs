#[cfg(feature = "datagram")]
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use dashmap::DashMap;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use ipnet::Ipv4Net;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tun_rs::async_framed::{BytesCodec, DeviceFramed};

use ombrac::protocol::Address;
use ombrac_macros::{debug, error, info};
use ombrac_netstack::{
    stack::{NetStack, NetStackConfig, Packet, StackSplitSink, StackSplitStream},
    tcp::{TcpConnection, TcpStream},
    udp::{SplitWrite, UdpPacket, UdpTunnel},
};
use ombrac_transport::io::relay;
use ombrac_transport::quic::Connection as QuicConnection;
use ombrac_transport::quic::client::Client as QuicClient;

pub use tun_rs::AsyncDevice;

pub use self::fakedns::FakeDns;
pub use crate::client::Client;

mod fakedns {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use crossbeam_queue::SegQueue;
    use hickory_proto::op::{Message, MessageType, ResponseCode};
    use hickory_proto::rr::{Name, RData, Record, RecordType};
    use ipnet::Ipv4Net;
    use moka::future::Cache;
    use moka::notification::ListenerFuture;
    use moka::policy::EvictionPolicy;
    use ombrac_macros::{debug, warn};

    const DNS_RESPONSE_TTL: u32 = 5;
    const CACHE_TTL: Duration = Duration::from_secs(DNS_RESPONSE_TTL as u64 + (7 * 24 * 60 * 60));
    /// Hosts at the start of the network that are not used for domains. The
    /// device itself usually has one of these addresses.
    const FIRST_HOST: u32 = 2;

    #[derive(Clone)]
    pub struct FakeDns {
        ip_net: Ipv4Net,
        domain_to_ip: Cache<Name, Ipv4Addr>,
        ip_to_domain: Cache<Ipv4Addr, Name>,
        recycled_ips: Arc<SegQueue<Ipv4Addr>>,
        cursor: Arc<AtomicU32>,
        max_hosts: u32,
    }

    impl FakeDns {
        pub fn new(ip_net: Ipv4Net) -> Self {
            let max_hosts = ip_net.hosts().count() as u32;
            // The domains used longest ago have to make room while there still
            // are addresses for new ones, as the caches evict with a delay.
            let max_domains = u64::from(max_hosts.saturating_sub(max_hosts / 16 + FIRST_HOST));
            let recycled_ips = Arc::new(SegQueue::new());
            let cursor = Arc::new(AtomicU32::new(FIRST_HOST));

            let domain_to_ip: Cache<Name, Ipv4Addr> = Cache::builder()
                .max_capacity(max_hosts as u64)
                .eviction_policy(EvictionPolicy::lru())
                .time_to_idle(CACHE_TTL)
                .build();

            let recycled_ips_ref = recycled_ips.clone();
            let domain_cache_ref = domain_to_ip.clone();

            let listener = move |k: Arc<Ipv4Addr>, v: Name, cause| -> ListenerFuture {
                let q = recycled_ips_ref.clone();
                let d_cache = domain_cache_ref.clone();
                Box::pin(async move {
                    d_cache.invalidate(&v).await;
                    q.push(*k);
                    debug!(ip = %k, domain = %v, reason = ?cause, "fakedns ip recycled");
                })
            };

            let ip_to_domain = Cache::builder()
                .max_capacity(max_domains)
                .eviction_policy(EvictionPolicy::lru())
                .time_to_idle(CACHE_TTL)
                .async_eviction_listener(listener)
                .build();

            Self {
                ip_net,
                domain_to_ip,
                ip_to_domain,
                recycled_ips,
                cursor,
                max_hosts,
            }
        }

        async fn allocate_unique_ip(&self) -> Option<Ipv4Addr> {
            if let Some(ip) = self.recycled_ips.pop() {
                return Some(ip);
            }

            loop {
                let current = self.cursor.load(Ordering::Relaxed);
                if current >= self.max_hosts {
                    break;
                }

                if self
                    .cursor
                    .compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
                {
                    let network_u32 = u32::from(self.ip_net.network());
                    let new_ip = Ipv4Addr::from(network_u32 + 1 + current);
                    return Some(new_ip);
                }
            }

            self.ip_to_domain.run_pending_tasks().await;
            let ip = self.recycled_ips.pop();
            if ip.is_none() {
                warn!("fakedns ip pool is exhausted! no recycled or new ips available");
            }
            ip
        }

        pub async fn handle_dns_query(&self, query_bytes: &[u8]) -> Option<Message> {
            let query = match Message::from_vec(query_bytes) {
                Ok(q) => q,
                Err(e) => {
                    warn!(error = %e, "failed to parse dns query");
                    return None;
                }
            };

            if query.queries.is_empty() {
                return None;
            }

            let question = &query.queries[0];
            let domain_name = question.name();

            let mut response = query.clone();
            response.metadata.message_type = MessageType::Response;
            // Without this, some resolvers take an answer without records for
            // a server that can't help them, and fail.
            response.metadata.recursion_available = true;

            match question.query_type() {
                RecordType::A => {}
                // Applications ask for these together with the IPv4 address. No
                // records mean that there is only that one, while some of them
                // take an error for a failure of the whole lookup.
                RecordType::AAAA | RecordType::HTTPS | RecordType::SVCB => {
                    response.metadata.response_code = ResponseCode::NoError;
                    return Some(response);
                }
                _ => {
                    response.metadata.response_code = ResponseCode::Refused;
                    return Some(response);
                }
            }

            let fake_ip = if let Some(ip) = self.domain_to_ip.get(domain_name).await {
                ip
            } else {
                let new_ip = self.allocate_unique_ip().await?;
                self.ip_to_domain.insert(new_ip, domain_name.clone()).await;
                self.domain_to_ip.insert(domain_name.clone(), new_ip).await;
                debug!(domain = %domain_name, fake_ip = %new_ip, "fakedns mapped new domain");
                new_ip
            };

            response.metadata.response_code = ResponseCode::NoError;
            let record = Record::from_rdata(
                domain_name.clone(),
                DNS_RESPONSE_TTL,
                RData::A(hickory_proto::rr::rdata::A(fake_ip)),
            );
            response.add_answer(record);

            Some(response)
        }

        pub async fn get_domain_by_ip(&self, ip: &IpAddr) -> Option<Name> {
            if let IpAddr::V4(ipv4) = ip {
                self.ip_to_domain.get(ipv4).await
            } else {
                None
            }
        }
    }
}

/// MTU of a TUN device unless configured otherwise.
pub const DEFAULT_MTU: u16 = 1500;

#[derive(Debug, Clone)]
pub struct TunConfig {
    pub fakedns_cidr: Ipv4Net,
    pub udp_idle_timeout: Duration,
    pub udp_session_channel_capacity: usize,
    pub disable_udp_443: bool,
    /// MTU of the TUN device. Larger packets move more data per system call.
    pub mtu: u16,
}

impl Default for TunConfig {
    fn default() -> Self {
        Self {
            fakedns_cidr: "198.18.0.0/16"
                .parse()
                .expect("default fake dns cidr is invalid"),
            udp_idle_timeout: Duration::from_secs(60),
            udp_session_channel_capacity: 2048,
            disable_udp_443: false,
            mtu: DEFAULT_MTU,
        }
    }
}

/// A UDP packet from an application to the tunnel.
struct OutgoingPacket {
    data: Bytes,
    target: Address,
    /// Where the application has sent it to. The address of a domain is one that
    /// the DNS server in here has made up.
    application_addr: SocketAddr,
}

/// Finds out where the packets to one UDP socket come from, as its application
/// sees it.
///
/// An application can talk to many destinations through the same socket. The
/// server names the real address that a packet came from. That is the one to
/// report, except when the application knows a domain by a made up address.
#[cfg(feature = "datagram")]
#[derive(Default)]
struct ReplySources {
    /// The made up address used last with each port. The port is all that a
    /// real address has in common with it.
    domains: HashMap<u16, SocketAddr>,
    /// Real addresses in use although a domain has the same port.
    direct: HashSet<SocketAddr>,
}

#[cfg(feature = "datagram")]
impl ReplySources {
    fn sent_to(&mut self, target: &Address, application_addr: SocketAddr) {
        let port = application_addr.port();
        if matches!(target, Address::Domain(..)) {
            self.domains.insert(port, application_addr);
        } else if self.domains.contains_key(&port) {
            self.direct.insert(application_addr);
        }
    }

    fn as_seen_by_application(&self, source: &Address) -> Option<SocketAddr> {
        let source = match source {
            Address::SocketV4(addr) => SocketAddr::V4(*addr),
            Address::SocketV6(addr) => SocketAddr::V6(*addr),
            Address::Domain(..) => return None,
        };
        match self.domains.get(&source.port()) {
            Some(domain) if !self.direct.contains(&source) => Some(*domain),
            _ => Some(source),
        }
    }
}

pub struct Tun {
    config: Arc<TunConfig>,
    client: Arc<Client<QuicClient, QuicConnection>>,
    fakedns: Arc<FakeDns>,
    /// The runtime of the relays, if not the one that runs the TCP/IP stack.
    relays: Option<Handle>,
}

impl Clone for Tun {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            client: self.client.clone(),
            fakedns: self.fakedns.clone(),
            relays: self.relays.clone(),
        }
    }
}

impl Tun {
    pub fn new(config: Arc<TunConfig>, client: Arc<Client<QuicClient, QuicConnection>>) -> Self {
        Self {
            fakedns: Arc::new(FakeDns::new(config.fakedns_cidr)),
            config,
            client,
            relays: None,
        }
    }

    /// Relays on another runtime than the one that runs the TCP/IP stack. It
    /// should be the one with the QUIC connection.
    pub fn relays_on(mut self, runtime: Handle) -> Self {
        self.relays = Some(runtime);
        self
    }

    fn spawn_relay(&self, relay: impl Future<Output = ()> + Send + 'static) {
        match &self.relays {
            Some(runtime) => runtime.spawn(relay),
            None => tokio::spawn(relay),
        };
    }

    pub async fn accept_loop(
        &self,
        device: AsyncDevice,
        shutdown_signal: impl Future<Output = ()>,
    ) -> std::io::Result<()> {
        let framed = DeviceFramed::new(device, BytesCodec::new());
        let (tun_sink, tun_stream) = framed.split::<bytes::Bytes>();

        let (stack, tcp_listener, udp_socket) = NetStack::new(NetStackConfig {
            mtu: self.config.mtu.into(),
            ..NetStackConfig::default()
        });
        let (stack_sink, stack_stream) = stack.split();

        let shutdown_token = CancellationToken::new();

        let processing_tasks = vec![
            tokio::spawn(Self::forward_packets_from_stack_to_tun(
                stack_stream,
                tun_sink,
                shutdown_token.clone(),
            )),
            tokio::spawn(Self::forward_packets_from_tun_to_stack(
                tun_stream,
                stack_sink,
                shutdown_token.clone(),
            )),
            tokio::spawn(
                self.clone()
                    .accept_tcp_connections(tcp_listener, shutdown_token.clone()),
            ),
            tokio::spawn(
                self.clone()
                    .process_incoming_udp_packets(udp_socket, shutdown_token.clone()),
            ),
        ];

        shutdown_signal.await;
        shutdown_token.cancel();

        for task in processing_tasks {
            if let Err(err) = task.await {
                error!(error = ?err, "processing task panicked or failed");
            }
        }

        Ok(())
    }

    async fn forward_packets_from_stack_to_tun(
        mut stack_stream: StackSplitStream,
        mut tun_sink: SplitSink<DeviceFramed<BytesCodec>, Bytes>,
        token: CancellationToken,
    ) {
        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => break,
                packet_result = stack_stream.next() => {
                    match packet_result {
                        Some(Ok(packet)) => {
                            if let Err(err) = tun_sink.send(packet.into_bytes()).await {
                                error!("failed to send packet to tun device: {}, stopping forwarding", err);
                                break;
                            }
                        }
                        Some(Err(err)) => {
                            error!("netstack read error: {}, stopping forwarding", err);
                            break;
                        }
                        None => break,
                    }
                }
            }
        }
        debug!("stack-to-tun forwarding finished");
    }

    async fn forward_packets_from_tun_to_stack(
        mut tun_stream: SplitStream<DeviceFramed<BytesCodec>>,
        mut stack_sink: StackSplitSink,
        token: CancellationToken,
    ) {
        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => break,
                packet_result = tun_stream.next() => {
                    match packet_result {
                        Some(Ok(packet)) => {
                            if let Err(err) = stack_sink.send(Packet::new(packet)).await {
                                error!("failed to send packet to stack: {}, stopping forwarding", err);
                                break;
                            }
                        }
                        Some(Err(err)) => {
                            error!("tun device read error: {}, stopping forwarding", err);
                            break;
                        }
                        None => {
                            info!("tun device stream closed, stopping tun-to-stack forwarding");
                            break;
                        }
                    }
                }
            }
        }
        debug!("tun-to-stack forwarding finished");
    }

    async fn accept_tcp_connections(
        self,
        mut tcp_listener: TcpConnection,
        token: CancellationToken,
    ) {
        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => break,
                stream_opt = tcp_listener.next() => {
                    let stream = match stream_opt {
                        Some(s) => s,
                        None => break,
                    };

                    let tun_instance = self.clone();
                    self.spawn_relay(async move {
                        let remote_addr = stream.remote_addr();
                        if let Err(err) = tun_instance.relay_tcp_stream(stream).await {
                            error!(
                                src_addr = %remote_addr,
                                error = %err,
                                "tcp connect"
                            );
                        }
                    });
                }
            }
        }
        debug!("tcp connection acceptor finished");
    }

    async fn relay_tcp_stream(&self, mut stream: TcpStream) -> io::Result<()> {
        let local_addr = stream.local_addr();
        let fake_remote_addr = stream.remote_addr();

        let target_addr =
            if let Some(domain) = self.fakedns.get_domain_by_ip(&fake_remote_addr.ip()).await {
                Address::from((domain.to_utf8(), fake_remote_addr.port()))
            } else {
                if let SocketAddr::V4(addr) = fake_remote_addr
                    && self.config.fakedns_cidr.contains(addr.ip())
                {
                    return Err(io::Error::other(format!(
                        "dns cache miss: {} -> {}",
                        local_addr, fake_remote_addr
                    )));
                }
                Address::from(fake_remote_addr)
            };

        // Skip private/reserved addresses to avoid wasting resources
        if Self::should_skip_address(&target_addr) {
            return Err(io::Error::other(format!(
                "skipping private/reserved address: {} -> {}",
                local_addr, target_addr
            )));
        }

        // The application believes that it is connected already, so there is
        // nothing to gain from waiting for the server.
        let mut remote_stream = self.client.open_early(target_addr.clone()).await?;

        let (stats, result) = relay(&mut stream, &mut remote_stream).await;
        match result {
            Ok(()) => {
                info!(
                    src_addr = %local_addr,
                    fake_addr = %fake_remote_addr,
                    dst_addr = %target_addr,
                    send = stats.to_tunnel,
                    recv = stats.from_tunnel,
                    "tcp connect"
                );
            }
            Err(err) => {
                error!(
                    src_addr = %local_addr,
                    fake_addr = %fake_remote_addr,
                    dst_addr = %target_addr,
                    send = stats.to_tunnel,
                    recv = stats.from_tunnel,
                    error = %err,
                    "tcp connect"
                );
                return Err(err);
            }
        }

        Ok(())
    }

    async fn process_incoming_udp_packets(self, udp_socket: UdpTunnel, token: CancellationToken) {
        let (mut reader, writer) = udp_socket.split();
        let active_sessions = Arc::new(DashMap::new());

        loop {
            tokio::select! {
                biased;
                _ = token.cancelled() => break,

                packet_opt = reader.recv() => {
                    let packet = match packet_opt {
                        Some(p) => p,
                        None => break,
                    };

                    let src_addr = packet.src_addr;
                    let dst_addr = packet.dst_addr;

                    if dst_addr.port() == 53 {
                        let mut dns_writer = writer.clone();
                        self.handle_dns_query_packet(packet, &mut dns_writer).await;
                        continue;
                    }

                    // Skip UDP packets to port 443 if disabled
                    if self.config.disable_udp_443 && dst_addr.port() == 443 {
                        info!(
                            src_addr = %src_addr,
                            dst_addr = %dst_addr,
                            "dropping udp packet to port 443"
                        );
                        continue;
                    }

                    if let Err(err) = self.handle_udp_data_packet(packet, &active_sessions, &writer).await {
                        error!(
                            src_addr = %src_addr,
                            dst_addr = %dst_addr,
                            error = %err,
                            "udp error"
                        );
                    };
                }
            }
        }
        debug!("udp packet processing finished");
    }

    async fn handle_dns_query_packet(&self, packet: UdpPacket, writer: &mut SplitWrite) {
        let query_data: Bytes = packet.data.into_bytes();
        if let Some(response_message) = self.fakedns.handle_dns_query(&query_data).await {
            match response_message.to_vec() {
                Ok(response_bytes) => {
                    let response_packet = UdpPacket {
                        data: Packet::new(response_bytes),
                        src_addr: packet.dst_addr,
                        dst_addr: packet.src_addr,
                    };
                    if let Err(err) = writer.send(response_packet).await {
                        error!(error = %err, "failed to send dns response to tun stack");
                    }
                }
                Err(err) => {
                    error!(error = %err, "failed to serialize dns response");
                }
            }
        }
    }

    async fn handle_udp_data_packet(
        &self,
        packet: UdpPacket,
        active_sessions: &Arc<DashMap<SocketAddr, mpsc::Sender<OutgoingPacket>>>,
        writer: &SplitWrite,
    ) -> io::Result<()> {
        let local_addr = packet.src_addr;
        let fake_remote_addr = packet.dst_addr;
        let packet_data = packet.data.into_bytes();

        let target_addr =
            if let Some(domain) = self.fakedns.get_domain_by_ip(&fake_remote_addr.ip()).await {
                Address::from((domain.to_utf8(), fake_remote_addr.port()))
            } else {
                if let SocketAddr::V4(addr) = fake_remote_addr
                    && self.config.fakedns_cidr.contains(addr.ip())
                {
                    return Err(io::Error::other(format!(
                        "dns cache miss: {} -> {}",
                        local_addr, fake_remote_addr
                    )));
                }
                Address::from(fake_remote_addr)
            };

        // Skip private/reserved addresses to avoid wasting resources
        if Self::should_skip_address(&target_addr) {
            return Err(io::Error::other(format!(
                "skipping private/reserved address: {} -> {}",
                local_addr, target_addr
            )));
        }

        let mut packet = OutgoingPacket {
            data: packet_data,
            target: target_addr,
            application_addr: fake_remote_addr,
        };

        // Never wait for a flow here, as all others and DNS would wait as well.
        if let Some(flow) = active_sessions.get(&local_addr) {
            match flow.try_send(packet) {
                Ok(()) => return Ok(()),
                Err(mpsc::error::TrySendError::Full(_)) => {
                    debug!(src_addr = %local_addr, "udp flow is congested, dropping packet");
                    return Ok(());
                }
                Err(mpsc::error::TrySendError::Closed(returned)) => packet = returned,
            }
        }

        let (sender, receiver) = mpsc::channel(self.config.udp_session_channel_capacity);
        // Can't fail, the channel is new.
        let _ = sender.try_send(packet);
        active_sessions.insert(local_addr, sender);

        #[cfg(feature = "datagram")]
        self.spawn_relay(self.clone().relay_udp_flow(
            receiver,
            writer.clone(),
            active_sessions.clone(),
            local_addr,
            fake_remote_addr,
        ));

        Ok(())
    }

    #[cfg(feature = "datagram")]
    async fn relay_udp_flow(
        self,
        mut receiver: mpsc::Receiver<OutgoingPacket>,
        mut writer: SplitWrite,
        active_sessions: Arc<DashMap<SocketAddr, mpsc::Sender<OutgoingPacket>>>,
        local_addr: SocketAddr,
        fake_remote_addr: SocketAddr,
    ) {
        let mut udp_session = self.client.open_associate();

        let idle_timeout = tokio::time::sleep(self.config.udp_idle_timeout);
        tokio::pin!(idle_timeout);

        let mut total_send_bytes = 0u64;
        let mut total_recv_bytes = 0u64;
        let mut target_addr: Option<Address> = None;
        let mut sources = ReplySources::default();

        loop {
            tokio::select! {
                Some(OutgoingPacket { data, target: addr, application_addr }) = receiver.recv() => {
                    if target_addr.is_none() {
                        target_addr = Some(addr.clone());
                    }
                    sources.sent_to(&addr, application_addr);
                    total_send_bytes += data.len() as u64;
                    if let Err(err) = udp_session.send_to(data, addr.clone()).await {
                        error!(
                            local_addr = %local_addr,
                            target = %addr,
                            error = %err,
                            "udp send failed"
                        );
                    }
                    idle_timeout.as_mut().reset(tokio::time::Instant::now() + self.config.udp_idle_timeout);
                }

                Some((packet_data, source_addr)) = udp_session.recv_from() => {
                    let Some(source_addr) = sources.as_seen_by_application(&source_addr) else {
                        continue;
                    };
                    if source_addr.is_ipv4() != local_addr.is_ipv4() {
                        debug!(
                            local_addr = %local_addr,
                            source_addr = %source_addr,
                            "dropping udp packet from the other address family"
                        );
                        continue;
                    }
                    total_recv_bytes += packet_data.len() as u64;
                    let response_packet = UdpPacket {
                        data: Packet::new(packet_data),
                        src_addr: source_addr,
                        dst_addr: local_addr,
                    };

                    if writer.send(response_packet).await.is_err() {
                        error!(
                            local_addr = %local_addr,
                            "udp send to tun stack failed, terminating flow"
                        );
                        break;
                    }
                    idle_timeout.as_mut().reset(tokio::time::Instant::now() + self.config.udp_idle_timeout);
                }

                _ = &mut idle_timeout => {
                    debug!(
                        local_addr = %local_addr,
                        fake_remote_addr = %fake_remote_addr,
                        idle_timeout_secs = self.config.udp_idle_timeout.as_secs(),
                        "udp session timeout"
                    );
                    break;
                }
            }
        }

        active_sessions.remove(&local_addr);
        if let Some(target) = target_addr {
            info!(
                src_addr = %local_addr,
                fake_addr = %fake_remote_addr,
                dst_addr = %target,
                send = total_send_bytes,
                recv = total_recv_bytes,
                "udp session"
            );
        } else {
            info!(
                src_addr = %local_addr,
                fake_addr = %fake_remote_addr,
                send = total_send_bytes,
                recv = total_recv_bytes,
                "udp session"
            );
        }
    }

    /// Check if an IP address is a private/local network or reserved address.
    /// Returns true if the address should be skipped (not tunneled).
    fn is_private_or_reserved(ip: &IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => {
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_multicast()
                    || v4.is_broadcast()
                    || v4.is_documentation()
                    || match v4.octets() {
                        [0, ..] => true,                                 // Current network
                        [100, b, ..] if (64..=127).contains(&b) => true, // CGNAT
                        [192, 0, 0, ..] => true, // IETF Protocol Assignments
                        [198, 18, ..] | [198, 19, ..] => true, // Benchmarking
                        [240, ..] => true,       // Reserved/Experimental
                        _ => false,
                    }
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
                    || v6.segments()[0] == 0x2001 && v6.segments()[1] == 0xdb8
                    || v6.segments()[0] == 0x100
            }
        }
    }

    fn should_skip_address(addr: &Address) -> bool {
        match addr {
            Address::SocketV4(sock) => Self::is_private_or_reserved(&IpAddr::V4(*sock.ip())),
            Address::SocketV6(sock) => Self::is_private_or_reserved(&IpAddr::V6(*sock.ip())),
            Address::Domain(_, _) => false, // Domain names are resolved later, skip check here
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use hickory_proto::op::{Message, MessageType, OpCode, Query, ResponseCode};
    use hickory_proto::rr::{Name, RData, RecordType};

    async fn ask(dns: &FakeDns, name: &str, record: RecordType) -> Message {
        let mut query = Message::new(1, MessageType::Query, OpCode::Query);
        query.add_query(Query::query(Name::from_ascii(name).unwrap(), record));
        let answer = dns.handle_dns_query(&query.to_vec().unwrap()).await;
        answer.unwrap_or_else(|| panic!("no answer for {name}"))
    }

    #[tokio::test]
    async fn dns_has_only_ipv4_addresses_and_says_so() {
        let dns = FakeDns::new("198.18.0.0/16".parse().unwrap());

        let answer = ask(&dns, "example.com.", RecordType::A).await;
        assert_eq!(answer.metadata.response_code, ResponseCode::NoError);
        assert_eq!(answer.answers.len(), 1);

        // An error would make some resolvers give up on the domain.
        for record in [RecordType::AAAA, RecordType::HTTPS] {
            let answer = ask(&dns, "example.com.", record).await;
            assert_eq!(answer.metadata.response_code, ResponseCode::NoError);
            assert!(answer.metadata.recursion_available);
            assert!(answer.answers.is_empty());
        }

        // There may well be such records.
        let answer = ask(&dns, "example.com.", RecordType::MX).await;
        assert_eq!(answer.metadata.response_code, ResponseCode::Refused);
    }

    #[tokio::test]
    async fn dns_reuses_the_addresses_of_old_domains() {
        let dns = FakeDns::new("198.18.0.0/26".parse().unwrap());
        for i in 0..500 {
            let name = format!("host{i}.example.");
            let answer = ask(&dns, &name, RecordType::A).await;
            let RData::A(ip) = &answer.answers[0].data else {
                panic!("not an IPv4 address");
            };
            let domain = dns.get_domain_by_ip(&IpAddr::V4(ip.0)).await;
            assert_eq!(domain.map(|name| name.to_utf8()), Some(name));
        }
    }

    #[cfg(feature = "datagram")]
    #[test]
    fn udp_answers_come_from_where_the_application_sent_to() {
        let addr = |value: &str| value.parse::<SocketAddr>().unwrap();
        let domain = |name: &str, port: u16| Address::from((name.to_string(), port));
        let mut sources = ReplySources::default();
        let seen = |sources: &ReplySources, source: &str| {
            sources.as_seen_by_application(&Address::from(addr(source)))
        };

        // Two servers by address. Peers may answer without having been asked.
        sources.sent_to(&Address::from(addr("1.1.1.1:3478")), addr("1.1.1.1:3478"));
        sources.sent_to(&Address::from(addr("1.0.0.1:3478")), addr("1.0.0.1:3478"));
        for source in ["1.1.1.1:3478", "1.0.0.1:3478", "9.9.9.9:5000"] {
            assert_eq!(seen(&sources, source), Some(addr(source)));
        }

        // The application only knows the made up address of a domain.
        sources.sent_to(&domain("stun.example", 19302), addr("198.18.0.5:19302"));
        assert_eq!(
            seen(&sources, "8.8.8.8:19302"),
            Some(addr("198.18.0.5:19302"))
        );
        assert_eq!(
            seen(&sources, "1.1.1.1:3478"),
            Some(addr("1.1.1.1:3478")),
            "the domain has another port"
        );

        // An address in use directly keeps its name, also with the same port.
        sources.sent_to(&Address::from(addr("7.7.7.7:19302")), addr("7.7.7.7:19302"));
        assert_eq!(seen(&sources, "7.7.7.7:19302"), Some(addr("7.7.7.7:19302")));
    }
}
