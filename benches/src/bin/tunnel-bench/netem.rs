//! A userspace stand-in for `tc netem`, for kernels built without it.
//!
//! Packets from one TUN device go to the other after a random loss, a
//! rate-limited drop-tail queue and a delay, in that order and per direction.
//! Order is preserved: jitter changes the spacing of packets, not their order.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use serde_json::{Value, json};

use crate::Result;

/// Packets due within this time of each other leave together. Waking up for
/// each one would cost more CPU than the tunnels under test.
const COALESCE: Duration = Duration::from_micros(200);

#[derive(Args, Clone)]
pub struct NetemArgs {
    /// Name of the first TUN device to create
    #[arg(long)]
    a: String,
    /// Name of the second TUN device to create
    #[arg(long)]
    b: String,
    /// Link rate in Mbit/s; unlimited when omitted
    #[arg(long)]
    rate: Option<f64>,
    /// One-way delay in milliseconds
    #[arg(long, default_value_t = 0.0)]
    delay: f64,
    /// Largest random change of the one-way delay, in milliseconds
    #[arg(long, default_value_t = 0.0)]
    jitter: f64,
    /// Packets lost at random, in percent
    #[arg(long, default_value_t = 0.0)]
    loss: f64,
    /// Longest time a packet may queue for the link, in milliseconds
    #[arg(long, default_value_t = 100.0)]
    queue: f64,
    #[arg(long, default_value_t = 1)]
    seed: u64,
}

#[derive(Default)]
struct Counters {
    delivered: AtomicU64,
    lost: AtomicU64,
    queue_full: AtomicU64,
}

impl Counters {
    fn to_json(&self) -> Value {
        json!({
            "delivered": self.delivered.load(Relaxed),
            "lost": self.lost.load(Relaxed),
            "queue_full": self.queue_full.load(Relaxed),
        })
    }
}

pub fn run(args: NetemArgs) -> Result<Value> {
    let a = Arc::new(open_tun(&args.a)?);
    let b = Arc::new(open_tun(&args.b)?);
    let forward = Arc::new(Counters::default());
    let backward = Arc::new(Counters::default());
    link(a.clone(), b.clone(), &args, args.seed, forward.clone());
    link(b, a, &args, args.seed.wrapping_add(1), backward.clone());

    // The caller moves the devices into namespaces once this line appears.
    println!("ready");
    std::io::stdout().flush()?;
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink())?;
    Ok(json!({ "a_to_b": forward.to_json(), "b_to_a": backward.to_json() }))
}

fn link(from: Arc<File>, to: Arc<File>, args: &NetemArgs, seed: u64, counters: Arc<Counters>) {
    let (sender, receiver) = mpsc::channel::<(Instant, Vec<u8>)>();
    let args = args.clone();
    let counts = counters.clone();

    thread::spawn(move || {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut buf = vec![0u8; 65536];
        let mut link_free = Instant::now();
        let mut last_due = link_free;
        let queue = millis(args.queue);
        loop {
            // Reads fail until the device is up, which happens after `ready`.
            let Ok(n) = (&*from).read(&mut buf) else {
                thread::sleep(Duration::from_millis(1));
                continue;
            };
            if rng.random::<f64>() * 100.0 < args.loss {
                counts.lost.fetch_add(1, Relaxed);
                continue;
            }
            let now = Instant::now();
            link_free = link_free.max(now);
            if let Some(rate) = args.rate {
                if link_free - now > queue {
                    counts.queue_full.fetch_add(1, Relaxed);
                    continue;
                }
                link_free += Duration::from_secs_f64(n as f64 * 8.0 / (rate * 1e6));
            }
            let jitter = (rng.random::<f64>() * 2.0 - 1.0) * args.jitter;
            last_due = last_due.max(link_free + millis((args.delay + jitter).max(0.0)));
            if sender.send((last_due, buf[..n].to_vec())).is_err() {
                return;
            }
        }
    });

    thread::spawn(move || {
        for (due, packet) in receiver {
            let wait = due.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                thread::sleep(wait.max(COALESCE));
            }
            if (&*to).write_all(&packet).is_ok() {
                counters.delivered.fetch_add(1, Relaxed);
            }
        }
    });
}

fn millis(value: f64) -> Duration {
    Duration::from_secs_f64(value / 1e3)
}

fn open_tun(name: &str) -> Result<File> {
    if name.is_empty() || name.len() >= libc::IFNAMSIZ {
        return Err(format!("invalid device name: {name}").into());
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")?;
    // SAFETY: `ifreq` is plain data, so all zeroes is a valid value.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in request.ifr_name.iter_mut().zip(name.bytes()) {
        *to = from as libc::c_char;
    }
    request.ifr_ifru.ifru_flags = (libc::IFF_TUN | libc::IFF_NO_PI) as libc::c_short;
    // SAFETY: the descriptor is open and `request` outlives the call.
    if unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF as _, &request) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(file)
}
