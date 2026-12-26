//! Pacing of packet transmissions.

use crate::proto::{Duration, Instant};

/// A token bucket that fills at the rate at which packets should leave
///
/// Sending waits until a small burst has come together, as every wakeup costs CPU time. The bucket
/// holds several of those, so that a timer which fires late does not lower the rate.
pub(super) struct Pacer {
    /// Bytes that may be sent now
    tokens: f64,
    prev: Instant,
}

impl Pacer {
    /// Obtains a new [`Pacer`] with a full bucket for the given rate in bytes per second
    pub(super) fn new(rate: f64, mtu: u16, now: Instant) -> Self {
        Self {
            tokens: capacity(rate, mtu),
            prev: now,
        }
    }

    /// Record that a packet has been transmitted
    pub(super) fn on_transmit(&mut self, packet_length: u16) {
        self.tokens = (self.tokens - f64::from(packet_length)).max(0.0);
    }

    /// Return how long we need to wait before sending `bytes_to_send`
    ///
    /// If we can send a packet right away, this returns `None`. Otherwise, returns `Some(d)`,
    /// where `d` is the time before this function should be called again.
    pub(super) fn delay(
        &mut self,
        rate: f64,
        bytes_to_send: u64,
        mtu: u16,
        now: Instant,
    ) -> Option<Instant> {
        let bytes_to_send = bytes_to_send as f64;
        // Nothing to compute for the other packets of a burst
        if self.tokens >= bytes_to_send {
            return None;
        }

        let elapsed = now.saturating_duration_since(self.prev);
        self.prev = self.prev.max(now);
        self.tokens = (self.tokens + rate * elapsed.as_secs_f64()).min(capacity(rate, mtu));
        if self.tokens >= bytes_to_send {
            return None;
        }

        let missing = burst(rate, mtu).max(bytes_to_send) - self.tokens;
        let delay = (missing / rate).min(MAX_DELAY.as_secs_f64());
        Some(now + Duration::from_secs_f64(delay))
    }
}

/// Bytes to send at once
fn burst(rate: f64, mtu: u16) -> f64 {
    (rate * BURST_INTERVAL.as_secs_f64()).max(MIN_BURST * f64::from(mtu))
}

fn capacity(rate: f64, mtu: u16) -> f64 {
    burst(rate, mtu) * BURSTS
}

/// Time between two bursts. Timers are not more precise than this.
const BURST_INTERVAL: Duration = Duration::from_millis(1);

/// Smallest burst in packets. Allows some usage of GSO, and doesn't slow down the handshake.
const MIN_BURST: f64 = 5.0;

/// Bursts that the bucket holds
const BURSTS: f64 = 4.0;

/// Limits the damage of a rate close to zero
const MAX_DELAY: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    const MTU: u16 = 1000;
    const PACKET: u64 = MTU as u64;

    /// Sends as much as possible and returns the number of packets
    fn send(pacer: &mut Pacer, rate: f64, now: Instant) -> (u64, Instant) {
        let mut packets = 0;
        loop {
            match pacer.delay(rate, PACKET, MTU, now) {
                Some(next) => return (packets, next),
                None => pacer.on_transmit(MTU),
            }
            packets += 1;
        }
    }

    #[test]
    fn time_going_backwards() {
        let now = Instant::now();
        let mut pacer = Pacer::new(1e6, MTU, now + Duration::from_micros(15));
        let (_, next) = send(&mut pacer, 1e6, now);
        assert!(next > now);
    }

    #[test]
    fn a_rate_of_zero_does_not_wait_forever() {
        let now = Instant::now();
        let mut pacer = Pacer::new(0.0, MTU, now);
        let (_, next) = send(&mut pacer, 0.0, now);
        assert_eq!(next, now + MAX_DELAY);
    }

    #[test]
    fn keeps_the_rate_with_late_timers() {
        for late in [0, 500, 1500, 2500] {
            for rate in [1e5, 1e6, 1e7, 1e9] {
                let start = Instant::now();
                let mut pacer = Pacer::new(rate, MTU, start);
                send(&mut pacer, rate, start);

                let (mut now, mut packets) = (start, 0);
                for _ in 0..1000 {
                    let (sent, next) = send(&mut pacer, rate, now);
                    packets += sent;
                    now = next + Duration::from_micros(late);
                }
                let expected = rate * now.duration_since(start).as_secs_f64();
                let ratio = (packets * PACKET) as f64 / expected;
                assert!((0.98..1.02).contains(&ratio), "{ratio} at {rate}, {late}");
            }
        }
    }

    #[test]
    fn waits_for_a_burst() {
        let start = Instant::now();
        let mut pacer = Pacer::new(1e8, MTU, start);
        let (first, next) = send(&mut pacer, 1e8, start);
        assert_eq!(first, 400);
        assert_eq!(next, start + BURST_INTERVAL);
        assert_eq!(send(&mut pacer, 1e8, next).0, 100);

        // Not more than a full bucket after a pause
        let later = next + Duration::from_secs(1);
        assert_eq!(send(&mut pacer, 1e8, later).0, 400);
    }
}
