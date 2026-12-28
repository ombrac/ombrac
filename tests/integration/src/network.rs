//! A network between clients and a server that does what a test needs.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const MAX_PACKET: usize = 2048;

/// The first bits of a Retry packet of QUIC version 1.
const RETRY: u8 = 0xf0;

/// Somebody between the clients and the server.
pub(crate) struct Network {
    /// Holds back what the server sends.
    pub(crate) mute_server: AtomicBool,
    /// Shows clients to the server under another IP address. Only Linux has one.
    pub(crate) moved: AtomicBool,
    /// How often the server has asked a client to prove its address.
    /// The first message takes two packets, and it may answer to each of them.
    pub(crate) retries: AtomicUsize,
    /// What clients have sent.
    pub(crate) recorded: Mutex<Vec<Vec<u8>>>,
    /// The largest UDP payload that gets through.
    pub(crate) limit: usize,
}

impl Default for Network {
    fn default() -> Self {
        Self {
            mute_server: AtomicBool::new(false),
            moved: AtomicBool::new(false),
            retries: AtomicUsize::new(0),
            recorded: Mutex::default(),
            limit: MAX_PACKET,
        }
    }
}

impl Network {
    /// Passes packets on to the server. Returns the address for the clients.
    pub(crate) async fn start(self: Arc<Self>, server: SocketAddr) -> SocketAddr {
        let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let addr = front.local_addr().unwrap();
        tokio::spawn(async move {
            let mut clients = HashMap::new();
            let mut packet = [0; MAX_PACKET];
            loop {
                let Ok((len, client)) = front.recv_from(&mut packet).await else {
                    continue;
                };
                if len > self.limit {
                    continue;
                }
                let packet = &packet[..len];
                self.recorded.lock().unwrap().push(packet.to_vec());
                let moved = self.moved.load(Ordering::Relaxed);
                let back = match clients.entry((client, moved)) {
                    Entry::Occupied(back) => back.into_mut(),
                    Entry::Vacant(entry) => {
                        let ip = if moved { "127.0.0.2:0" } else { "127.0.0.1:0" };
                        let back = tokio::net::UdpSocket::bind(ip).await.unwrap();
                        let back = entry.insert(Arc::new(back));
                        tokio::spawn(self.clone().pass_back(back.clone(), front.clone(), client));
                        back
                    }
                };
                let _ = back.send_to(packet, server).await;
            }
        });
        addr
    }

    async fn pass_back(
        self: Arc<Self>,
        back: Arc<tokio::net::UdpSocket>,
        front: Arc<tokio::net::UdpSocket>,
        client: SocketAddr,
    ) {
        let mut packet = [0; MAX_PACKET];
        loop {
            let Ok(len) = back.recv(&mut packet).await else {
                continue;
            };
            if packet[0] & RETRY == RETRY {
                self.retries.fetch_add(1, Ordering::Relaxed);
            }
            if len <= self.limit && !self.mute_server.load(Ordering::Relaxed) {
                let _ = front.send_to(&packet[..len], client).await;
            }
        }
    }
}
