//! Client side of the benchmarks.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ombrac_transport::Connection;
use ombrac_transport::quic::Connection as QuicConnection;
use ombrac_transport::quic::client::{Client as QuicClient, Config as QuicConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

use crate::target::{CHUNK, ECHO, SINK, SOURCE};
use crate::{Direction, Result, RouteArgs};

trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

#[derive(Clone)]
enum Route {
    Direct(SocketAddr),
    Socks {
        proxy: SocketAddr,
        target: SocketAddr,
    },
    // The client owns the UDP socket, so it has to live as long as the connection.
    Quic(QuicConnection, #[allow(dead_code)] Arc<QuicClient>),
}

impl Route {
    async fn new(args: &RouteArgs) -> Result<Self> {
        if let Some(proxy) = args.socks {
            let target = args.target;
            return Ok(Self::Socks { proxy, target });
        }
        let Some(addr) = args.quic else {
            return Ok(Self::Direct(args.target));
        };
        let mut config = QuicConfig::new(addr, "localhost".into());
        config.root_ca_path = args.ca.clone();
        config.alpn_protocols = vec![b"h3".to_vec()];
        config.transport_config(args.window.transport()?);
        let client = QuicClient::new(config)?;
        Ok(Self::Quic(client.connect().await?, Arc::new(client)))
    }

    async fn open(&self, mode: u8) -> Result<Box<dyn Io>> {
        let mut stream: Box<dyn Io> = match self {
            Self::Direct(target) => {
                let stream = TcpStream::connect(target).await?;
                stream.set_nodelay(true)?;
                Box::new(stream)
            }
            Self::Socks { proxy, target } => {
                Box::new(socks5(*proxy, 1, socks_domain(*target)).await?.0)
            }
            Self::Quic(connection, _) => Box::new(connection.open_bidirectional().await?),
        };
        stream.write_u8(mode).await?;
        stream.flush().await?;
        Ok(stream)
    }
}

fn socks_addr(addr: SocketAddr) -> Vec<u8> {
    let mut out = Vec::with_capacity(19);
    match addr {
        SocketAddr::V4(addr) => {
            out.push(1);
            out.extend(addr.ip().octets());
        }
        SocketAddr::V6(addr) => {
            out.push(4);
            out.extend(addr.ip().octets());
        }
    }
    out.extend(addr.port().to_be_bytes());
    out
}

/// The IP address in the form of a domain. Browsers leave the lookup to the
/// proxy and send the domain, which tunnels may handle in a different way. This
/// does the same without measuring a DNS server.
fn socks_domain(addr: SocketAddr) -> Vec<u8> {
    let name = addr.ip().to_string();
    let mut out = vec![3, name.len() as u8];
    out.extend(name.as_bytes());
    out.extend(addr.port().to_be_bytes());
    out
}

/// Sends a SOCKS5 request and returns the stream with the address in the reply.
async fn socks5(proxy: SocketAddr, command: u8, addr: Vec<u8>) -> Result<(TcpStream, SocketAddr)> {
    let mut stream = TcpStream::connect(proxy).await?;
    stream.set_nodelay(true)?;
    stream.write_all(&[5, 1, 0]).await?;
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await?;
    if method != [5, 0] {
        return Err("proxy refused SOCKS5 without authentication".into());
    }

    let mut request = vec![5, command, 0];
    request.extend(addr);
    stream.write_all(&request).await?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[1] != 0 {
        return Err(format!("SOCKS5 request failed with code {}", head[1]).into());
    }
    let ip = match head[3] {
        1 => {
            let mut ip = [0u8; 4];
            stream.read_exact(&mut ip).await?;
            ip.into()
        }
        4 => {
            let mut ip = [0u8; 16];
            stream.read_exact(&mut ip).await?;
            ip.into()
        }
        other => return Err(format!("unsupported SOCKS5 address type {other}").into()),
    };
    let port = stream.read_u16().await?;
    Ok((stream, SocketAddr::new(ip, port)))
}

pub async fn wait(args: RouteArgs, secs: u64) -> Result<Value> {
    let start = Instant::now();
    let limit = Duration::from_secs(secs);
    loop {
        let attempt = async {
            let mut stream = Route::new(&args).await?.open(ECHO).await?;
            stream.write_u8(1).await?;
            stream.flush().await?;
            stream.read_u8().await?;
            Result::Ok(())
        };
        let error = match timeout(limit, attempt).await {
            Ok(Ok(())) => return Ok(json!({ "ready_ms": ms(start.elapsed()) })),
            Ok(Err(error)) => error,
            Err(error) => error.into(),
        };
        if start.elapsed() >= limit {
            return Err(error);
        }
        sleep(Duration::from_millis(50)).await;
    }
}

async fn download(route: Route, received: Arc<AtomicU64>) -> Result<()> {
    let mut stream = route.open(SOURCE).await?;
    let mut buf = vec![0u8; CHUNK];
    loop {
        match stream.read(&mut buf).await? {
            0 => return Err("stream closed by target".into()),
            n => received.fetch_add(n as u64, Ordering::Relaxed),
        };
    }
}

async fn upload(route: Route, received: Arc<AtomicU64>) -> Result<()> {
    let stream = route.open(SINK).await?;
    let (mut reader, mut writer) = tokio::io::split(stream);
    let write = async {
        let buf = vec![0u8; CHUNK];
        loop {
            writer.write_all(&buf).await?;
        }
    };
    let read = async {
        let mut last = 0;
        loop {
            let total = reader.read_u64().await?;
            received.fetch_add(total - last, Ordering::Relaxed);
            last = total;
        }
    };
    tokio::select! {
        result = write => result,
        result = read => result,
    }
}

pub async fn throughput(
    args: RouteArgs,
    direction: Direction,
    streams: usize,
    warmup: u64,
    secs: u64,
) -> Result<Value> {
    let route = Route::new(&args).await?;
    let received = Arc::new(AtomicU64::new(0));
    let mut tasks = JoinSet::new();
    for _ in 0..streams {
        let (route, received) = (route.clone(), received.clone());
        match direction {
            Direction::Download => tasks.spawn(download(route, received)),
            Direction::Upload => tasks.spawn(upload(route, received)),
        };
    }

    let mut samples = Vec::new();
    let mut tick = interval(Duration::from_secs(1));
    tick.tick().await;
    let mut last = (Instant::now(), 0);
    let mut measured = (Duration::ZERO, 0);
    for second in 0..warmup + secs {
        tick.tick().await;
        let now = (Instant::now(), received.load(Ordering::Relaxed));
        let (elapsed, bytes) = (now.0 - last.0, now.1 - last.1);
        last = now;
        samples.push(mbps(bytes, elapsed).round());
        if second >= warmup {
            measured = (measured.0 + elapsed, measured.1 + bytes);
        }
    }

    // Streams run until they are aborted, so one that ended has failed.
    let mut errors = Vec::new();
    while let Some(result) = tasks.try_join_next() {
        if let Err(error) = result? {
            errors.push(error.to_string());
        }
    }
    Ok(json!({
        "mbps": mbps(measured.1, measured.0),
        "mbps_by_second": samples,
        "bytes_total": received.load(Ordering::Relaxed),
        "failed_streams": errors.len(),
        "first_error": errors.first(),
    }))
}

pub async fn latency(
    args: RouteArgs,
    parallel: usize,
    secs: u64,
    background: usize,
) -> Result<Value> {
    let route = Route::new(&args).await?;
    let received = Arc::new(AtomicU64::new(0));
    let mut bulk = JoinSet::new();
    for _ in 0..background {
        bulk.spawn(download(route.clone(), received.clone()));
    }
    if background > 0 {
        sleep(Duration::from_secs(5)).await;
    }

    let bulk_start = (Instant::now(), received.load(Ordering::Relaxed));
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut probes = JoinSet::new();
    for _ in 0..parallel {
        let route = route.clone();
        probes.spawn(async move {
            let (mut first_byte, mut round_trip) = (Vec::new(), Vec::new());
            let mut failed = 0;
            while Instant::now() < deadline {
                let probe = async {
                    let start = Instant::now();
                    let mut stream = route.open(ECHO).await?;
                    stream.write_u8(1).await?;
                    stream.flush().await?;
                    stream.read_u8().await?;
                    let opened = start.elapsed();

                    let start = Instant::now();
                    stream.write_u8(2).await?;
                    stream.flush().await?;
                    stream.read_u8().await?;
                    Result::Ok((opened, start.elapsed()))
                };
                match timeout(Duration::from_secs(10), probe).await {
                    Ok(Ok((opened, trip))) => {
                        first_byte.push(ms(opened));
                        round_trip.push(ms(trip));
                    }
                    _ => failed += 1,
                }
            }
            (first_byte, round_trip, failed)
        });
    }

    let (mut first_byte, mut round_trip, mut failed) = (Vec::new(), Vec::new(), 0);
    while let Some(result) = probes.join_next().await {
        let (a, b, c) = result?;
        first_byte.extend(a);
        round_trip.extend(b);
        failed += c;
    }
    let bulk_bytes = received.load(Ordering::Relaxed) - bulk_start.1;
    Ok(json!({
        "samples": first_byte.len(),
        "failed": failed,
        "background_mbps": mbps(bulk_bytes, bulk_start.0.elapsed()),
        "first_byte_ms": percentiles(first_byte),
        "round_trip_ms": percentiles(round_trip),
    }))
}

pub async fn udp(args: RouteArgs, pps: f64, size: usize, secs: u64) -> Result<Value> {
    if size < 16 {
        return Err("--size must be at least 16".into());
    }
    let any: SocketAddr = match args.target {
        SocketAddr::V4(_) => "0.0.0.0:0".parse()?,
        SocketAddr::V6(_) => "[::]:0".parse()?,
    };
    let socket = Arc::new(UdpSocket::bind(any).await?);
    // The association ends when its TCP connection does, so hold on to it.
    let (header, _control) = match args.socks {
        Some(proxy) => {
            let (control, mut relay) = socks5(proxy, 3, socks_addr(any)).await?;
            if relay.ip().is_unspecified() {
                relay.set_ip(proxy.ip());
            }
            socket.connect(relay).await?;
            let mut header = vec![0, 0, 0];
            header.extend(socks_addr(args.target));
            (header, Some(control))
        }
        None if args.quic.is_some() => return Err("bare QUIC has no UDP mode".into()),
        None => {
            socket.connect(args.target).await?;
            (Vec::new(), None)
        }
    };

    let total = (pps * secs as f64) as u64;
    let start = Instant::now();
    let receiver = tokio::spawn({
        let (socket, skip) = (socket.clone(), header.len());
        async move {
            let mut buf = vec![0u8; 65535];
            let mut seen = vec![false; total as usize];
            let mut trips = Vec::new();
            // Two seconds of silence means that nothing is left in flight.
            while let Ok(Ok(n)) = timeout(Duration::from_secs(2), socket.recv(&mut buf)).await {
                let Some(payload) = buf[..n].get(skip..).filter(|p| p.len() == size) else {
                    continue;
                };
                let seq = u64::from_be_bytes(payload[..8].try_into().unwrap()) as usize;
                let sent = u64::from_be_bytes(payload[8..16].try_into().unwrap());
                if let Some(slot) = seen.get_mut(seq).filter(|slot| !**slot) {
                    *slot = true;
                    trips.push(ms(start.elapsed() - Duration::from_nanos(sent)));
                }
            }
            trips
        }
    });

    let mut packet = header.clone();
    packet.resize(header.len() + size, 0);
    let mut tick = interval(Duration::from_millis(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut sent = 0;
    while sent < total {
        tick.tick().await;
        let due = ((start.elapsed().as_secs_f64() * pps) as u64).min(total);
        while sent < due {
            let at = header.len();
            packet[at..at + 8].copy_from_slice(&sent.to_be_bytes());
            let now = start.elapsed().as_nanos() as u64;
            packet[at + 8..at + 16].copy_from_slice(&now.to_be_bytes());
            socket.send(&packet).await?;
            sent += 1;
        }
    }

    let trips = receiver.await?;
    let jitter = trips.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f64>()
        / trips.len().saturating_sub(1).max(1) as f64;
    Ok(json!({
        "sent": sent,
        "received": trips.len(),
        "loss_pct": 100.0 * (1.0 - trips.len() as f64 / sent.max(1) as f64),
        "jitter_ms": jitter,
        "round_trip_ms": percentiles(trips),
    }))
}

fn mbps(bytes: u64, elapsed: Duration) -> f64 {
    bytes as f64 * 8.0 / elapsed.as_secs_f64() / 1e6
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e3
}

fn percentiles(mut values: Vec<f64>) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    values.sort_by(f64::total_cmp);
    let at = |p: f64| values[((values.len() - 1) as f64 * p).round() as usize];
    json!({ "p50": at(0.5), "p90": at(0.9), "p99": at(0.99), "max": at(1.0) })
}
