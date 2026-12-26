//! Runs TCP connections between the stack and a second smoltcp interface that
//! plays the part of the operating system on the other side of the TUN device.

use std::time::Duration;

use bytes::BytesMut;
use futures::{SinkExt, StreamExt};
use ombrac_netstack::stack::{NetStack, NetStackConfig, Packet, StackSplitSink, StackSplitStream};
use ombrac_netstack::tcp::{TcpConnection, TcpStream};
use smoltcp::iface::{Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::tcp::{Socket, SocketBuffer, State};
use smoltcp::time::Instant;
use smoltcp::wire::{HardwareAddress, IpAddress, IpCidr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Packets on their way to and from the peer.
#[derive(Default)]
struct Wire {
    received: Vec<Packet>,
    sent: Vec<Packet>,
}

struct Rx(Packet);
struct Tx<'a>(&'a mut Vec<Packet>);

impl RxToken for Rx {
    fn consume<R, F: FnOnce(&[u8]) -> R>(self, f: F) -> R {
        f(self.0.data())
    }
}

impl TxToken for Tx<'_> {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, len: usize, f: F) -> R {
        let mut packet = BytesMut::zeroed(len);
        let result = f(&mut packet);
        self.0.push(Packet::new(packet.freeze()));
        result
    }
}

impl Device for Wire {
    type RxToken<'a> = Rx;
    type TxToken<'a> = Tx<'a>;

    fn receive(&mut self, _: Instant) -> Option<(Rx, Tx<'_>)> {
        if self.received.is_empty() {
            return None;
        }
        Some((Rx(self.received.remove(0)), Tx(&mut self.sent)))
    }

    fn transmit(&mut self, _: Instant) -> Option<Tx<'_>> {
        Some(Tx(&mut self.sent))
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ip;
        capabilities.max_transmission_unit = 1500;
        capabilities
    }
}

struct Peer {
    wire: Wire,
    iface: Interface,
    sockets: SocketSet<'static>,
    socket: SocketHandle,
    sink: StackSplitSink,
    stream: StackSplitStream,
}

impl Peer {
    /// Connects through a new stack. Returns the peer with an established
    /// connection, and the stream that the stack accepted.
    async fn connect() -> (Self, TcpStream, TcpConnection) {
        let config = NetStackConfig {
            number_workers: 1,
            ..NetStackConfig::default()
        };
        let (stack, mut listener, _udp) = NetStack::new(config);
        let (sink, stream) = stack.split();

        let mut wire = Wire::default();
        let config = smoltcp::iface::Config::new(HardwareAddress::Ip);
        let mut iface = Interface::new(config, &mut wire, Instant::now());
        iface.update_ip_addrs(|addrs| {
            addrs
                .push(IpCidr::new(IpAddress::v4(10, 0, 0, 2), 0))
                .unwrap();
        });

        let buffer = || SocketBuffer::new(vec![0; 8 * 1024]);
        let mut socket = Socket::new(buffer(), buffer());
        let remote = (IpAddress::v4(1, 1, 1, 1), 80);
        socket.connect(iface.context(), remote, 5000).unwrap();
        let mut sockets = SocketSet::new(vec![]);
        let socket = sockets.add(socket);

        let mut peer = Self {
            wire,
            iface,
            sockets,
            socket,
            sink,
            stream,
        };
        peer.run_until(|socket| socket.state() == State::Established)
            .await;
        let stream = listener.next().await.unwrap();
        (peer, stream, listener)
    }

    /// Exchanges packets with the stack until `done` returns true.
    async fn run_until(&mut self, mut done: impl FnMut(&mut Socket) -> bool) {
        let run = async {
            loop {
                self.iface
                    .poll(Instant::now(), &mut self.wire, &mut self.sockets);
                for packet in self.wire.sent.drain(..) {
                    self.sink.send(packet).await.unwrap();
                }
                if done(self.sockets.get_mut(self.socket)) {
                    return;
                }
                let next = tokio::time::timeout(Duration::from_millis(5), self.stream.next());
                if let Ok(Some(packet)) = next.await {
                    self.wire.received.push(packet.unwrap());
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), run)
            .await
            .expect("the connection got stuck");
    }
}

#[tokio::test]
async fn dropped_stream_still_delivers_what_was_written() {
    const SIZE: usize = 200_000;
    let (mut peer, mut stream, _listener) = Peer::connect().await;

    // Ends as soon as the last byte is buffered, like a relay whose other side
    // was closed after sending a response.
    let data: Vec<u8> = (0..SIZE).map(|i| (i % 251) as u8).collect();
    let expected = data.clone();
    tokio::spawn(async move { stream.write_all(&data).await.unwrap() });

    let mut received = Vec::new();
    peer.run_until(|socket| {
        while socket.can_recv() {
            socket
                .recv(|data| {
                    received.extend_from_slice(data);
                    (data.len(), ())
                })
                .unwrap();
        }
        !socket.may_recv()
    })
    .await;
    assert_eq!(received.len(), SIZE);
    assert!(received == expected);
}

#[tokio::test]
async fn stream_ends_when_the_peer_closes_its_side() {
    let (mut peer, mut stream, _listener) = Peer::connect().await;

    let reader = tokio::spawn(async move {
        let mut data = Vec::new();
        stream.read_to_end(&mut data).await.unwrap();
        data
    });

    peer.run_until(|socket| {
        socket.send_slice(b"request").unwrap();
        socket.close();
        true
    })
    .await;
    // The stream is dropped after its end, which closes the other side as well.
    peer.run_until(|socket| !socket.is_active()).await;
    assert_eq!(reader.await.unwrap(), b"request");
}
