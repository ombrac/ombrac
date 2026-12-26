//! BBR congestion control with delivery rate samples.
//!
//! The controller of quinn derives its bandwidth from the time between two
//! acknowledged packets. Acknowledgements arrive in bunches, so it sees many
//! times the real rate, and it then sends until something else stops it. This
//! one measures over a round trip, as BBR describes.
//!
//! This follows version 1 of BBR (draft-cardwell-iccrg-bbr-congestion-control-00)
//! with one difference: quinn paces at 1.25 windows per round trip and takes no
//! rate from the controller, so all gains act on the window. They are smaller
//! than the window gain of 2 in the draft, which would keep a full round trip
//! of data in the queue without a pacing rate to prevent it.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Controller, ControllerFactory};
use crate::proto::RttEstimator;

const MIN_WINDOW_PACKETS: u64 = 4;
const DEFAULT_INITIAL_WINDOW: u64 = 200 * 1200;

const STARTUP_GAIN: f64 = 2.885;
/// Leaves room for jitter and for the time it takes to detect a loss.
const CRUISE_GAIN: f64 = 1.25;
/// Applied on top of `CRUISE_GAIN`, one phase per round trip: probe for more
/// bandwidth, drain the queue that this built, then cruise.
const CYCLE: [f64; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];

/// Startup ends after this many rounds without `STARTUP_GROWTH`.
const STARTUP_ROUNDS: u32 = 3;
const STARTUP_GROWTH: f64 = 1.25;

/// Rounds for which a maximum counts.
const FILTER_ROUNDS: u64 = 10;
const MIN_RTT_EXPIRY: Duration = Duration::from_secs(10);
const PROBE_RTT_GAIN: f64 = 0.5;
const PROBE_RTT_DURATION: Duration = Duration::from_millis(200);

/// Added to the round trip time, because timers and task switches delay
/// sending and acknowledging. Only matters where the round trip is short.
const HOST_DELAY: Duration = Duration::from_millis(5);

/// Configuration of the BBR controller
#[derive(Debug, Clone)]
pub struct BbrConfig {
    /// Window before anything is known about the path, in bytes
    pub initial_window: u64,
}

impl Default for BbrConfig {
    fn default() -> Self {
        Self {
            initial_window: DEFAULT_INITIAL_WINDOW,
        }
    }
}

impl ControllerFactory for BbrConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Bbr::new(self.initial_window, now, current_mtu))
    }
}

/// The largest value of the last `FILTER_ROUNDS` rounds.
#[derive(Debug, Clone, Default)]
struct MaxFilter(VecDeque<(u64, f64)>);

impl MaxFilter {
    fn update(&mut self, round: u64, value: f64) {
        while self.0.back().is_some_and(|&(_, v)| v <= value) {
            self.0.pop_back();
        }
        self.0.push_back((round, value));
        while self
            .0
            .front()
            .is_some_and(|&(r, _)| r + FILTER_ROUNDS < round)
        {
            self.0.pop_front();
        }
    }

    fn get(&self) -> f64 {
        self.0.front().map_or(0.0, |&(_, v)| v)
    }
}

/// State after a batch of acknowledgements.
#[derive(Debug, Clone, Copy)]
struct Delivery {
    at: Instant,
    delivered: u64,
    /// When the newest packet acknowledged so far was sent.
    newest_sent: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Startup,
    Drain,
    ProbeBw,
    ProbeRtt { until: Option<Instant> },
}

#[derive(Debug, Clone)]
struct Bbr {
    mode: Mode,
    mtu: u64,
    initial_window: u64,
    window: u64,

    delivered: u64,
    history: VecDeque<Delivery>,
    idle: bool,
    batch_acked: u64,
    batch_newest_sent: Option<Instant>,

    round: u64,
    round_start: Instant,

    bandwidth: MaxFilter,
    full_bandwidth: f64,
    full_bandwidth_rounds: u32,
    startup_done: bool,

    min_rtt: Option<Duration>,
    min_rtt_at: Instant,

    cycle: usize,
    cycle_start: Instant,

    aggregation: MaxFilter,
    epoch_start: Instant,
    epoch_acked: f64,
}

impl Bbr {
    fn new(initial_window: u64, now: Instant, mtu: u16) -> Self {
        Self {
            mode: Mode::Startup,
            mtu: mtu.into(),
            initial_window,
            window: initial_window,
            delivered: 0,
            history: VecDeque::new(),
            idle: true,
            batch_acked: 0,
            batch_newest_sent: None,
            round: 0,
            round_start: now,
            bandwidth: MaxFilter::default(),
            full_bandwidth: 0.0,
            full_bandwidth_rounds: 0,
            startup_done: false,
            min_rtt: None,
            min_rtt_at: now,
            cycle: 2,
            cycle_start: now,
            aggregation: MaxFilter::default(),
            epoch_start: now,
            epoch_acked: 0.0,
        }
    }

    fn on_packet_acked(&mut self, sent: Instant, bytes: u64) {
        self.delivered += bytes;
        self.batch_acked += bytes;
        self.batch_newest_sent = self.batch_newest_sent.max(Some(sent));
    }

    fn min_window(&self) -> u64 {
        MIN_WINDOW_PACKETS * self.mtu
    }

    /// Bytes per second over the round trip that the newest packet took.
    fn sample_bandwidth(&mut self, now: Instant, sent: Instant) -> Option<f64> {
        let index = self
            .history
            .partition_point(|d| d.at <= sent)
            .checked_sub(1)?;
        let before = self.history[index];
        self.history.drain(..index);
        let acked_over = now.saturating_duration_since(before.at);
        let sent_over = sent.saturating_duration_since(before.newest_sent);
        let over = acked_over.max(sent_over).as_secs_f64();
        (over > 0.0).then(|| (self.delivered - before.delivered) as f64 / over)
    }

    /// Bytes that arrived beyond what the bandwidth explains. Acknowledgements
    /// that come in bunches need this much more in flight.
    fn update_aggregation(&mut self, now: Instant, acked: u64) {
        let elapsed = now.saturating_duration_since(self.epoch_start);
        let mut expected = self.bandwidth.get() * elapsed.as_secs_f64();
        if self.epoch_acked <= expected {
            self.epoch_start = now;
            self.epoch_acked = 0.0;
            expected = 0.0;
        }
        self.epoch_acked += acked as f64;
        let extra = (self.epoch_acked - expected).min(self.window as f64);
        self.aggregation.update(self.round, extra);
    }

    fn target(&self, gain: f64) -> u64 {
        let Some(min_rtt) = self.min_rtt else {
            return self.initial_window;
        };
        let bandwidth = self.bandwidth.get();
        let bytes =
            gain * bandwidth * (min_rtt + HOST_DELAY).as_secs_f64() + self.aggregation.get();
        (bytes as u64).max(self.min_window())
    }

    fn end_round(&mut self, app_limited: bool) {
        if self.startup_done || app_limited {
            return;
        }
        let bandwidth = self.bandwidth.get();
        if bandwidth >= self.full_bandwidth * STARTUP_GROWTH {
            self.full_bandwidth = bandwidth;
            self.full_bandwidth_rounds = 0;
            return;
        }
        self.full_bandwidth_rounds += 1;
        if self.full_bandwidth_rounds >= STARTUP_ROUNDS {
            self.startup_done = true;
            self.mode = Mode::Drain;
        }
    }

    fn enter_probe_bw(&mut self, now: Instant) {
        self.mode = Mode::ProbeBw;
        // Start anywhere but in the drain phase, so that flows spread out.
        let start = self.delivered as usize % (CYCLE.len() - 1);
        self.cycle = if start == 0 { 0 } else { start + 1 };
        self.cycle_start = now;
    }

    fn update_mode(&mut self, now: Instant, in_flight: u64, min_rtt_expired: bool) {
        let min_rtt = self.min_rtt.unwrap_or_default();
        if self.mode == Mode::Drain && in_flight <= self.target(1.0) {
            self.enter_probe_bw(now);
        }
        if self.mode == Mode::ProbeBw {
            let elapsed = now.saturating_duration_since(self.cycle_start) > min_rtt;
            let gain = CYCLE[self.cycle];
            let next = if gain < 1.0 {
                elapsed || in_flight <= self.target(1.0)
            } else {
                elapsed
            };
            if next {
                self.cycle = (self.cycle + 1) % CYCLE.len();
                self.cycle_start = now;
            }
        }
        if min_rtt_expired && !matches!(self.mode, Mode::ProbeRtt { .. }) {
            self.mode = Mode::ProbeRtt { until: None };
        }
        if let Mode::ProbeRtt { until } = self.mode {
            match until {
                None if in_flight <= self.target(PROBE_RTT_GAIN) => {
                    let until = now + PROBE_RTT_DURATION.max(min_rtt);
                    self.mode = Mode::ProbeRtt { until: Some(until) };
                }
                Some(until) if now >= until => {
                    self.min_rtt_at = now;
                    if self.startup_done {
                        self.enter_probe_bw(now);
                    } else {
                        self.mode = Mode::Startup;
                    }
                }
                _ => {}
            }
        }
    }

    fn update_window(&mut self, acked: u64) {
        let gain = match self.mode {
            Mode::Startup => STARTUP_GAIN,
            Mode::Drain => 1.0,
            Mode::ProbeBw => CRUISE_GAIN * CYCLE[self.cycle],
            Mode::ProbeRtt { .. } => PROBE_RTT_GAIN,
        };
        let target = self.target(gain);
        self.window = if self.startup_done || matches!(self.mode, Mode::ProbeRtt { .. }) {
            target.min(self.window + acked)
        } else if self.window < target || self.delivered < self.initial_window {
            self.window + acked
        } else {
            self.window
        };
        self.window = self.window.max(self.min_window());
    }
}

impl Controller for Bbr {
    fn on_sent(&mut self, now: Instant, _bytes: u64, _last_packet_number: u64) {
        // `bytes` is not used, as quinn passes the size of the whole batch for
        // each packet in it.
        if self.idle {
            // Time without anything in flight says nothing about the path.
            self.idle = false;
            self.history.clear();
            self.history.push_back(Delivery {
                at: now,
                delivered: self.delivered,
                newest_sent: now,
            });
        }
    }

    fn on_ack(
        &mut self,
        _now: Instant,
        sent: Instant,
        bytes: u64,
        _app_limited: bool,
        _rtt: &RttEstimator,
    ) {
        self.on_packet_acked(sent, bytes);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        _largest_packet_num_acked: Option<u64>,
    ) {
        let acked = std::mem::take(&mut self.batch_acked);
        let Some(sent) = self.batch_newest_sent.take() else {
            return;
        };

        let round_ended = sent >= self.round_start;
        if round_ended {
            self.round += 1;
            self.round_start = now;
        }

        // Without enough data to send, the rate says little about the path.
        if let Some(sample) = self.sample_bandwidth(now, sent)
            && (!app_limited || sample >= self.bandwidth.get())
        {
            self.bandwidth.update(self.round, sample);
        }
        let newest_sent = self
            .history
            .back()
            .map_or(sent, |d| d.newest_sent.max(sent));
        self.history.push_back(Delivery {
            at: now,
            delivered: self.delivered,
            newest_sent,
        });
        self.update_aggregation(now, acked);

        let rtt = now.saturating_duration_since(sent);
        let expired = now.saturating_duration_since(self.min_rtt_at) > MIN_RTT_EXPIRY;
        if expired || self.min_rtt.is_none_or(|min| rtt <= min) {
            self.min_rtt = Some(rtt);
            self.min_rtt_at = now;
        }

        if round_ended {
            self.end_round(app_limited);
        }
        self.update_mode(now, in_flight, expired);
        self.update_window(acked);
        self.idle = in_flight == 0;
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        _lost_bytes: u64,
    ) {
        // Loss alone does not mean congestion. The path being gone does, and
        // the window then grows back with what arrives.
        if is_persistent_congestion {
            self.window = self.min_window();
        }
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = new_mtu.into();
        self.window = self.window.max(self.min_window());
    }

    fn window(&self) -> u64 {
        self.window
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.initial_window
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MTU: u64 = 1200;
    const TICK: Duration = Duration::from_millis(1);

    /// A sender with endless data, paced like quinn does it, on a link with a
    /// queue. Runs on simulated time.
    struct Link {
        now: Instant,
        /// Bytes per second.
        rate: f64,
        rtt: Duration,
        /// One in this many packets is lost.
        loss: Option<u64>,
        /// Acknowledgements are held back and released together this often.
        ack_interval: Duration,
        last_acks: Instant,
        queue_free_at: Instant,
        tokens: f64,
        sent: u64,
        in_flight: u64,
        /// When the acknowledgement or loss is known, when it was sent, lost.
        packets: VecDeque<(Instant, Instant, bool)>,
        delivered: u64,
        largest_queue: Duration,
    }

    impl Link {
        fn new(now: Instant, mbps: f64, rtt_ms: u64) -> Self {
            Self {
                now,
                rate: mbps * 1e6 / 8.0,
                rtt: Duration::from_millis(rtt_ms),
                loss: None,
                ack_interval: TICK,
                last_acks: now,
                queue_free_at: now,
                tokens: 0.0,
                sent: 0,
                in_flight: 0,
                packets: VecDeque::new(),
                delivered: 0,
                largest_queue: Duration::ZERO,
            }
        }

        /// Returns the share of the link that was used.
        fn run(&mut self, bbr: &mut Bbr, time: Duration) -> f64 {
            let end = self.now + time;
            let before = self.delivered;
            self.largest_queue = Duration::ZERO;
            while self.now < end {
                self.now += TICK;
                self.acknowledge(bbr);
                self.send(bbr);
            }
            (self.delivered - before) as f64 / (self.rate * time.as_secs_f64())
        }

        fn acknowledge(&mut self, bbr: &mut Bbr) {
            if self.now < self.last_acks + self.ack_interval {
                return;
            }
            self.last_acks = self.now;
            while let Some(&(at, sent, lost)) = self.packets.front() {
                if at > self.now {
                    break;
                }
                self.packets.pop_front();
                self.in_flight -= MTU;
                if lost {
                    bbr.on_congestion_event(self.now, sent, false, MTU);
                } else {
                    self.delivered += MTU;
                    bbr.on_packet_acked(sent, MTU);
                }
            }
            bbr.on_end_acks(self.now, self.in_flight, false, None);
        }

        fn send(&mut self, bbr: &mut Bbr) {
            let queue = self.queue_free_at.saturating_duration_since(self.now);
            self.largest_queue = self.largest_queue.max(queue);
            let pace = 1.25 * bbr.window() as f64 / (self.rtt + queue).as_secs_f64();
            let step = pace * TICK.as_secs_f64();
            self.tokens = (self.tokens + step).min(2.0 * step.max(MTU as f64));
            while self.tokens >= MTU as f64 && self.in_flight + MTU <= bbr.window() {
                self.tokens -= MTU as f64;
                self.sent += 1;
                self.in_flight += MTU;
                self.queue_free_at = self.queue_free_at.max(self.now)
                    + Duration::from_secs_f64(MTU as f64 / self.rate);
                let lost = self.loss.is_some_and(|n| self.sent.is_multiple_of(n));
                self.packets
                    .push_back((self.queue_free_at + self.rtt, self.now, lost));
                bbr.on_sent(self.now, MTU, self.sent);
            }
        }
    }

    fn start(mbps: f64, rtt_ms: u64) -> (Link, Bbr) {
        let now = Instant::now();
        let bbr = Bbr::new(DEFAULT_INITIAL_WINDOW, now, MTU as u16);
        (Link::new(now, mbps, rtt_ms), bbr)
    }

    fn assert_measures(link: &Link, bbr: &Bbr) {
        let ratio = bbr.bandwidth.get() / link.rate;
        assert!((0.9..1.15).contains(&ratio), "measured {ratio} of the rate");
    }

    #[test]
    fn fills_the_link_with_a_short_queue() {
        let (mut link, mut bbr) = start(200.0, 100);
        link.run(&mut bbr, Duration::from_secs(3));
        assert!(bbr.startup_done);

        let used = link.run(&mut bbr, Duration::from_secs(20));
        assert!(used > 0.95, "used {used}");
        assert_measures(&link, &bbr);
        assert!(
            link.largest_queue < link.rtt,
            "queue {:?}",
            link.largest_queue
        );
    }

    #[test]
    fn bunched_acknowledgements_do_not_inflate_the_bandwidth() {
        let (mut link, mut bbr) = start(50.0, 60);
        link.ack_interval = Duration::from_millis(20);
        link.run(&mut bbr, Duration::from_secs(3));

        let used = link.run(&mut bbr, Duration::from_secs(10));
        assert!(used > 0.9, "used {used}");
        assert_measures(&link, &bbr);
    }

    #[test]
    fn random_loss_does_not_slow_it_down() {
        let (mut link, mut bbr) = start(100.0, 100);
        link.loss = Some(50);
        link.run(&mut bbr, Duration::from_secs(3));

        let used = link.run(&mut bbr, Duration::from_secs(10));
        assert!(used > 0.9, "used {used}");
    }

    #[test]
    fn follows_a_changing_rate() {
        let (mut link, mut bbr) = start(200.0, 50);
        link.run(&mut bbr, Duration::from_secs(3));

        link.rate /= 5.0;
        link.run(&mut bbr, Duration::from_secs(5));
        assert_measures(&link, &bbr);
        link.run(&mut bbr, Duration::from_secs(5));
        assert!(
            link.largest_queue < link.rtt,
            "queue {:?}",
            link.largest_queue
        );

        link.rate *= 5.0;
        link.run(&mut bbr, Duration::from_secs(10));
        assert_measures(&link, &bbr);
    }

    #[test]
    fn a_pause_keeps_the_bandwidth() {
        let (mut link, mut bbr) = start(100.0, 50);
        link.run(&mut bbr, Duration::from_secs(3));

        // Everything in flight arrives, then nothing happens for a while.
        link.now += Duration::from_secs(1);
        link.acknowledge(&mut bbr);
        assert_eq!(link.in_flight, 0);
        link.now += Duration::from_secs(30);

        link.run(&mut bbr, Duration::from_secs(1));
        assert_measures(&link, &bbr);
    }

    #[test]
    fn recovers_after_the_path_was_gone() {
        let (mut link, mut bbr) = start(100.0, 50);
        link.run(&mut bbr, Duration::from_secs(3));

        bbr.on_congestion_event(link.now, link.now, true, MTU);
        assert_eq!(bbr.window(), MIN_WINDOW_PACKETS * MTU);

        link.run(&mut bbr, Duration::from_secs(2));
        let used = link.run(&mut bbr, Duration::from_secs(5));
        assert!(used > 0.9, "used {used}");
    }

    #[test]
    fn max_filter_forgets_old_values() {
        let mut filter = MaxFilter::default();
        filter.update(0, 5.0);
        filter.update(1, 3.0);
        assert_eq!(filter.get(), 5.0);
        filter.update(FILTER_ROUNDS + 1, 1.0);
        assert_eq!(filter.get(), 3.0);
    }
}
