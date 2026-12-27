//! Routing of packets to the worker that owns their connection.
//!
//! Every worker of a server has its own socket on the same port, and the kernel
//! picks one by the addresses and ports of a packet. That keeps a connection on
//! one socket until the client moves to another address, which happens when a
//! phone changes networks or a NAT forgets its mapping. Its packets then arrive
//! at some other worker. The connection ID tells which one owns them.

use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use aws_lc_rs::aead::quic::{AES_128, HeaderProtectionKey};
use ombrac_quic::proto::InvalidCid;
use ombrac_quic::udp::{RecvMeta, Transmit};
use ombrac_quic::{AsyncUdpSocket, ConnectionId, ConnectionIdGenerator, UdpPoller};
use tokio::sync::mpsc;

/// Same length as the connection IDs of quinn.
const CID_LEN: usize = 8;
/// Packets on their way to another worker. This is only for the short time
/// until the client uses its new address everywhere, so a queue that is full
/// drops packets like a socket does.
const QUEUE: usize = 128;
/// Packets with a long header carry a connection ID chosen by the client until
/// the first answer arrives, and are only used for the handshake.
const LONG_HEADER: u8 = 0x80;

/// Hides the worker in the first byte of a connection ID.
///
/// It looks random to anyone without the key, since an ID must not tell which
/// connections belong together.
#[derive(Clone)]
pub(super) struct CidKey {
    // Made for this: it turns a few random bytes into others.
    key: Arc<HeaderProtectionKey>,
    workers: u8,
}

impl CidKey {
    /// The key should outlive a restart. Then the server recognizes packets of
    /// connections that it has lost, and tells their clients.
    pub(super) fn new(key: &[u8; 16], workers: u8) -> Self {
        let key = HeaderProtectionKey::new(&AES_128, key).expect("the length of the key fits");
        Self {
            key: Arc::new(key),
            workers,
        }
    }

    fn mask(&self, rest: &[u8]) -> u8 {
        let mut sample = [0; 16];
        sample[..rest.len()].copy_from_slice(rest);
        let mask = self.key.new_mask(&sample);
        mask.expect("the length of the sample fits")[0]
    }

    fn create(&self, worker: u8) -> [u8; CID_LEN] {
        let mut cid = [0; CID_LEN];
        aws_lc_rs::rand::fill(&mut cid[1..]).expect("the system has no random numbers");
        cid[0] = worker ^ self.mask(&cid[1..]);
        cid
    }

    fn worker(&self, cid: &[u8]) -> Option<u8> {
        let worker = cid[0] ^ self.mask(&cid[1..]);
        (worker < self.workers).then_some(worker)
    }

    /// The worker that owns the connection of a packet, if the packet says so.
    fn owner(&self, packet: &[u8]) -> Option<u8> {
        if *packet.first()? & LONG_HEADER != 0 {
            return None;
        }
        self.worker(packet.get(1..1 + CID_LEN)?)
    }
}

#[derive(Clone)]
pub(super) struct CidGenerator {
    key: CidKey,
    worker: u8,
}

impl CidGenerator {
    pub(super) fn new(key: CidKey, worker: u8) -> Self {
        Self { key, worker }
    }
}

impl ConnectionIdGenerator for CidGenerator {
    fn generate_cid(&mut self) -> ConnectionId {
        ConnectionId::new(&self.key.create(self.worker))
    }

    fn validate(&self, cid: &ConnectionId) -> Result<(), InvalidCid> {
        match self.key.worker(cid) {
            Some(worker) if worker == self.worker => Ok(()),
            _ => Err(InvalidCid),
        }
    }

    fn cid_len(&self) -> usize {
        CID_LEN
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }
}

type Packet = (Vec<u8>, RecvMeta);

/// One worker's view of the others.
pub(super) struct Route {
    key: CidKey,
    worker: u8,
    others: Arc<[mpsc::Sender<Packet>]>,
    // Only the endpoint of this worker receives, so nobody waits for the lock.
    forwarded: Mutex<mpsc::Receiver<Packet>>,
}

impl Route {
    /// Routes between the workers of this key, one for each.
    pub(super) fn between(key: &CidKey) -> Vec<Self> {
        let workers = key.workers;
        let (senders, receivers): (Vec<_>, Vec<_>) =
            (0..workers).map(|_| mpsc::channel(QUEUE)).unzip();
        let others: Arc<[_]> = senders.into();
        (0..workers)
            .zip(receivers)
            .map(|(worker, forwarded)| Self {
                key: key.clone(),
                worker,
                others: others.clone(),
                forwarded: Mutex::new(forwarded),
            })
            .collect()
    }

    pub(super) fn cid_generator(&self) -> CidGenerator {
        CidGenerator::new(self.key.clone(), self.worker)
    }

    /// Passes packets of other workers on. Returns whether this was one.
    fn forward(&self, packets: &[u8], meta: &RecvMeta) -> bool {
        match self.key.owner(packets) {
            Some(owner) if owner != self.worker => {
                let packet = (packets[..meta.len].to_vec(), *meta);
                let _ = self.others[usize::from(owner)].try_send(packet);
                true
            }
            _ => false,
        }
    }
}

pub(super) struct RoutedSocket {
    socket: Arc<dyn AsyncUdpSocket>,
    route: Route,
}

impl RoutedSocket {
    pub(super) fn new(socket: Arc<dyn AsyncUdpSocket>, route: Route) -> Self {
        Self { socket, route }
    }
}

impl fmt::Debug for RoutedSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutedSocket")
            .field("socket", &self.socket)
            .field("worker", &self.route.worker)
            .finish_non_exhaustive()
    }
}

impl AsyncUdpSocket for RoutedSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.socket.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        self.socket.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let forwarded = self.route.forwarded.lock().unwrap().poll_recv(cx);
        if let Poll::Ready(Some((packets, packet_meta))) = forwarded {
            // The buffers of all workers have the same size.
            bufs[0][..packets.len()].copy_from_slice(&packets);
            meta[0] = packet_meta;
            return Poll::Ready(Ok(1));
        }

        let received = std::task::ready!(self.socket.poll_recv(cx, bufs, meta))?;
        for (buf, meta) in bufs.iter().zip(meta.iter_mut()).take(received) {
            // Packets that the kernel merged come from one address, and so from
            // one client. A client has more than one connection to a server
            // only while it reconnects.
            if self.route.forward(buf, meta) {
                // The endpoint skips entries without data.
                meta.len = 0;
            }
        }
        Poll::Ready(Ok(received))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.socket.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.socket.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.socket.may_fragment()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routes(workers: u8) -> Vec<Route> {
        Route::between(&CidKey::new(&[7; 16], workers))
    }

    fn short_header(cid: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x40];
        packet.extend_from_slice(cid);
        packet.extend_from_slice(&[0; 20]);
        packet
    }

    #[test]
    fn a_connection_id_names_its_worker() {
        for route in routes(200) {
            let mut generator = route.cid_generator();
            for _ in 0..50 {
                let cid = generator.generate_cid();
                generator.validate(&cid).unwrap();
                assert_eq!(route.key.owner(&short_header(&cid)), Some(route.worker));
            }
        }
    }

    #[test]
    fn a_restarted_server_knows_its_connection_ids() {
        let cid = routes(4)[2].cid_generator().generate_cid();
        assert_eq!(routes(4)[0].key.owner(&short_header(&cid)), Some(2));

        let other_server = Route::between(&CidKey::new(&[8; 16], 4));
        let known = (0..100)
            .map(|_| routes(4)[2].cid_generator().generate_cid())
            .filter(|cid| other_server[2].cid_generator().validate(cid).is_ok());
        assert!(known.count() < 10);
    }

    #[test]
    fn handshakes_and_garbage_stay_where_they_arrive() {
        let routes = routes(4);
        let mut cid = routes[1].cid_generator();
        let mut packet = short_header(&cid.generate_cid());
        packet[0] |= LONG_HEADER;
        assert_eq!(routes[0].key.owner(&packet), None);
        assert_eq!(routes[0].key.owner(&[]), None);
        assert_eq!(routes[0].key.owner(&[0x40, 1, 2, 3]), None);
    }

    #[test]
    fn packets_reach_the_worker_that_owns_them() {
        let routes = routes(3);
        let packet = short_header(&routes[2].cid_generator().generate_cid());
        let meta = RecvMeta {
            len: packet.len(),
            stride: packet.len(),
            ..RecvMeta::default()
        };

        assert!(!routes[2].forward(&packet, &meta));
        assert!(routes[0].forward(&packet, &meta));
        let (forwarded, _) = routes[2].forwarded.lock().unwrap().try_recv().unwrap();
        assert_eq!(forwarded, packet);
        assert!(routes[1].forwarded.lock().unwrap().try_recv().is_err());
    }
}
