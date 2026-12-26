use bytes::BytesMut;
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::time::Instant;
use tokio::sync::mpsc;

use crate::stack::{NetStackConfig, Packet};

pub struct NetstackDevice {
    rx_sender: mpsc::Sender<Packet>,
    rx_queue: mpsc::Receiver<Packet>,

    tx_sender: mpsc::Sender<Packet>,
    capabilities: DeviceCapabilities,
}

impl NetstackDevice {
    pub fn new(tx_sender: mpsc::Sender<Packet>, config: &NetStackConfig) -> Self {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.max_transmission_unit = config.mtu;
        capabilities.medium = Medium::Ip;

        let (rx_sender, rx_queue) = mpsc::channel::<Packet>(config.channel_size);

        Self {
            rx_sender,
            rx_queue,
            tx_sender,
            capabilities,
        }
    }

    pub fn create_injector(&self) -> mpsc::Sender<Packet> {
        self.rx_sender.clone()
    }
}

impl Device for NetstackDevice {
    type RxToken<'a> = RxTokenImpl;
    type TxToken<'a> = TxTokenImpl<'a>;

    fn receive(&mut self, _timestamp: Instant) -> Option<(Self::RxToken<'_>, Self::TxToken<'_>)> {
        // Without room for a reply the packet has to stay in the queue.
        let tx_sender = self.tx_sender.try_reserve().ok()?;
        match self.rx_queue.try_recv() {
            Ok(packet) => Some((RxTokenImpl { packet }, TxTokenImpl { tx_sender })),
            Err(_) => None,
        }
    }

    fn transmit(&mut self, _timestamp: Instant) -> Option<Self::TxToken<'_>> {
        self.tx_sender
            .try_reserve()
            .map(|tx_sender| TxTokenImpl { tx_sender })
            .ok()
    }

    fn capabilities(&self) -> DeviceCapabilities {
        self.capabilities.clone()
    }
}

pub struct RxTokenImpl {
    packet: Packet,
}

impl RxToken for RxTokenImpl {
    fn consume<R, F>(self, f: F) -> R
    where
        F: FnOnce(&[u8]) -> R,
    {
        f(self.packet.data())
    }
}

pub struct TxTokenImpl<'a> {
    tx_sender: mpsc::Permit<'a, Packet>,
}

impl<'a> TxToken for TxTokenImpl<'a> {
    fn consume<R, F>(self, len: usize, f: F) -> R
    where
        F: FnOnce(&mut [u8]) -> R,
    {
        let mut buffer = BytesMut::zeroed(len);
        let result = f(&mut buffer);
        self.tx_sender.send(Packet::new(buffer.freeze()));
        result
    }
}
