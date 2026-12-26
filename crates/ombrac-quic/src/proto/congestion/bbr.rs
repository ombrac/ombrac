//! BBR congestion control
//!
//! Sends at the rate at which the path was seen to deliver, instead of sending more until packets
//! are lost. That keeps the queues on the path short, and random loss does not slow it down.
//!
//! The model is that of BBR (draft-ietf-ccwg-bbr): the bandwidth is the highest delivery rate of
//! the last two probing cycles, the delay is the lowest round trip time of the last ten seconds,
//! and their product is what the path holds without a queue. These parts differ from the draft:
//!
//! - Loss counts as congestion only when the queue is full as well, that is when the round trip
//!   time rose. The draft slows down for any loss above 2%, which wireless and long distance links
//!   have without congestion. Version 1 never slows down, which starves other traffic on links with
//!   a short queue.
//! - The bandwidth is also measured anew when a full round trip delivered much less while the queue
//!   grew. Without this the queue fills up for two cycles when a link becomes slower.
//! - After a probe that found more bandwidth, the next one follows right away.
//! - Startup ends early when it has built a queue. Delays that vary by themselves are told apart from
//!   one, or startup would end too early on wireless links.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Controller, ControllerFactory};
use crate::proto::RttEstimator;

const MIN_WINDOW_PACKETS: u64 = 4;
const DEFAULT_INITIAL_WINDOW: u64 = 200 * 1200;

/// Doubles the rate every round trip
const STARTUP_GAIN: f64 = 2.77;
const DRAIN_GAIN: f64 = 0.5;
const UP_GAIN: f64 = 1.25;
const DOWN_GAIN: f64 = 0.75;
/// Others may keep the queue full, so don't wait longer than this until it is empty.
const MAX_DRAIN_ROUNDS: u64 = 3;
/// Slightly below the measured rate, so that a queue shrinks over time
const PACING_MARGIN: f64 = 0.99;
/// Leaves room for acknowledgements that arrive late or in bunches. The pacing rate is what keeps
/// the queue short, this limits it when the rate turns out to be too high.
const WINDOW_GAIN: f64 = 1.5;
const STARTUP_WINDOW_GAIN: f64 = 2.0;
/// If others keep a queue on the path, our share of it is our share of the bandwidth.
const COMPETING_WINDOW_GAIN: f64 = 2.0;
/// During startup, windows to send in a round trip at least
const STARTUP_PACING: f64 = 1.25;

/// Startup ends after this many round trips without `STARTUP_GROWTH`, or after one if a queue has
/// built up as well.
const STARTUP_ROUNDS: u32 = 3;
const STARTUP_GROWTH: f64 = 1.25;

/// Time between two probes for more bandwidth: at least this many round trips, and at least a time
/// that doubles with every probe that did not find more. Each probe builds a queue, and may cost
/// the others on the link some packets.
const CRUISE_ROUNDS: u64 = 6;
const MIN_CRUISE: Duration = Duration::from_millis(200);
const MAX_CRUISE: Duration = Duration::from_secs(2);
/// A probe that found this much more is followed by another one
const PROBE_GROWTH: f64 = 1.1;

const MIN_RTT_EXPIRY: Duration = Duration::from_secs(10);
const PROBE_RTT_GAIN: f64 = 0.5;
const PROBE_RTT_DURATION: Duration = Duration::from_millis(200);
/// Round trip times this close to the lowest one confirm it
const MIN_RTT_NOISE: f64 = 1.02;

/// Share of lost packets, beyond those lost without a queue, that means congestion if there is one
const CONGESTION_LOSS: f64 = 0.02;
/// How fast the loss without a queue follows what a round trip shows
const RANDOM_LOSS_WEIGHT: f64 = 1.0 / 16.0;
/// Share of lost packets that means congestion in any case
const EXCESSIVE_LOSS: f64 = 0.2;
/// What remains of the window after congestion
const BACKOFF: f64 = 0.7;
/// What remains of the rate after congestion, if others use the path as well
const RATE_BACKOFF: f64 = 0.8;
/// A round trip that delivered less than this share of the bandwidth casts doubt on it
const SLOW_ROUND: f64 = 0.75;
const SLOW_ROUNDS: u32 = 2;
/// The lowest round trip time within a round trip shows a queue if it is this much above the
/// lowest one ever.
const QUEUE_RTT: f64 = 1.1;

/// Time over which the lowest round trip time is the one without jitter, but at most a quarter of
/// a round trip
const JITTER_SAMPLE: Duration = Duration::from_millis(10);
/// Share of the round trip time that is worth to be treated as jitter, and that can be jitter
const MIN_JITTER: f64 = 0.1;
const MAX_JITTER: f64 = 0.5;

/// Rounds for which the largest bunch of acknowledgements counts
const AGGREGATION_ROUNDS: u64 = 10;

/// Added to the round trip time, because timers and task switches delay sending and acknowledging.
/// Only matters where the round trip is short.
const HOST_DELAY: Duration = Duration::from_micros(500);
/// Rates measured over less time than this say more about bunches of packets than about the path
const MIN_SAMPLE_TIME: Duration = Duration::from_millis(1);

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

/// The largest value of the last rounds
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
            .is_some_and(|&(r, _)| r + AGGREGATION_ROUNDS < round)
        {
            self.0.pop_front();
        }
    }

    fn get(&self) -> f64 {
        self.0.front().map_or(0.0, |&(_, v)| v)
    }
}

/// State after a batch of acknowledgements
#[derive(Debug, Clone, Copy)]
struct Delivery {
    at: Instant,
    delivered: u64,
    /// When the newest packet acknowledged so far was sent
    newest_sent: Instant,
}

/// Measures the rate at which the path delivers
#[derive(Debug, Clone)]
struct RateSampler {
    delivered: u64,
    history: VecDeque<Delivery>,
    idle: bool,
    /// When there was last less to send than the window allowed
    limited_at: Option<Instant>,
}

struct RateSample {
    /// Bytes per second
    rate: f64,
    /// Whether the application may be the reason that it is not higher
    app_limited: bool,
}

impl RateSampler {
    fn on_sent(&mut self, now: Instant) {
        if !self.idle {
            return;
        }
        // Time without anything in flight says nothing about the path.
        self.idle = false;
        self.history.clear();
        self.history.push_back(Delivery {
            at: now,
            delivered: self.delivered,
            newest_sent: now,
        });
    }

    /// The rate over the round trip that the newest acknowledged packet took
    fn on_acked(&mut self, now: Instant, bytes: u64, newest_sent: Instant) -> Option<RateSample> {
        self.delivered += bytes;
        // Where the round trip is short, a longer time evens out the bunches that
        // acknowledgements arrive in.
        let since = newest_sent.min(now.checked_sub(MIN_SAMPLE_TIME).unwrap_or(newest_sent));
        let index = self.history.partition_point(|d| d.at <= since);
        let index = index.saturating_sub(1);
        self.history.drain(..index);
        let sample = self.history.front().and_then(|before| {
            let acked_over = now.saturating_duration_since(before.at);
            let sent_over = newest_sent.saturating_duration_since(before.newest_sent);
            let over = acked_over.max(sent_over).as_secs_f64();
            (over > 0.0).then(|| RateSample {
                rate: (self.delivered - before.delivered) as f64 / over,
                app_limited: self.limited_at.is_some_and(|at| at >= before.newest_sent),
            })
        });
        let newest_sent = self
            .history
            .back()
            .map_or(newest_sent, |d| d.newest_sent.max(newest_sent));
        self.history.push_back(Delivery {
            at: now,
            delivered: self.delivered,
            newest_sent,
        });
        sample
    }
}

/// Tells the queue that startup builds from delays that vary by themselves, as on wireless links
#[derive(Debug, Clone, Default)]
struct Jitter {
    /// Lowest round trip time of the last and of the current sample
    lowest: [Option<Duration>; 2],
    sample_start: Option<Instant>,
    /// Highest round trip time so far
    highest: Duration,
    /// How far the round trip time fell. We send faster than the path delivers, so a queue would
    /// only grow.
    fell: Duration,
}

impl Jitter {
    /// Returns the round trip time without jitter
    fn remove(&mut self, now: Instant, rtt: Duration, min_rtt: Duration) -> Duration {
        self.highest = self.highest.max(rtt);
        let fell = (self.highest - rtt).min(min_rtt.mul_f64(MAX_JITTER));
        self.fell = self.fell.max(fell);

        let start = *self.sample_start.get_or_insert(now);
        if now.saturating_duration_since(start) > JITTER_SAMPLE.min(min_rtt / 4) {
            self.lowest = [self.lowest[1], None];
            self.sample_start = Some(now);
        }
        let lowest = self.lowest[1].map_or(rtt, |lowest| lowest.min(rtt));
        self.lowest[1] = Some(lowest);
        let lowest = self.lowest[0].map_or(lowest, |last| last.min(lowest));
        match self.fell >= min_rtt.mul_f64(MIN_JITTER) {
            true => lowest.saturating_sub(self.fell),
            // Looking at the past makes us notice a queue later.
            false => rtt,
        }
    }
}

/// What happened since the current round trip began
#[derive(Debug, Clone, Default)]
struct Round {
    acked: u64,
    lost: u64,
    min_rtt: Option<Duration>,
    /// Highest delivery rate
    rate: f64,
    max_in_flight: u64,
    app_limited: bool,
}

impl Round {
    /// Share of the packets that got lost
    fn loss(&self) -> f64 {
        self.lost as f64 / (self.lost + self.acked).max(1) as f64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Look for the bandwidth
    Startup,
    /// Empty the queue that startup left
    Drain,
    /// Look for more bandwidth
    Up,
    /// Empty the queue that this left
    Down,
    /// Send as fast as the path delivers
    Cruise,
    /// Let the queue run empty, to see the round trip time without it
    ProbeRtt { until: Option<Instant> },
}

#[derive(Debug, Clone)]
struct Bbr {
    mode: Mode,
    mode_since: Instant,
    /// Round in which the mode began
    mode_round: u64,
    mtu: u64,
    initial_window: u64,
    window: u64,

    sampler: RateSampler,
    batch_acked: u64,
    batch_newest_sent: Option<Instant>,

    round_count: u64,
    round_start: Instant,
    round: Round,

    /// Highest delivery rate of the last and of the current probing cycle
    bandwidth: [f64; 2],
    /// Bandwidth when the current probe began
    bandwidth_before_probe: f64,
    /// Lower rate to use until the next probe, after congestion
    rate_limit: f64,
    /// Lower window to use until probes show that there is room for more, after congestion
    window_limit: u64,
    /// Whether others keep a queue on the path
    competing: bool,
    /// Share of packets lost while there was no queue
    random_loss: f64,
    /// Time until the next probe
    cruise: Duration,
    slow_rounds: u32,

    full_bandwidth: f64,
    full_bandwidth_at: Instant,
    startup_done: bool,

    min_rtt: Option<Duration>,
    min_rtt_at: Instant,
    /// Whether startup has built a queue
    queue: bool,
    jitter: Jitter,

    aggregation: MaxFilter,
    epoch_start: Instant,
    epoch_acked: f64,
}

impl Bbr {
    fn new(initial_window: u64, now: Instant, mtu: u16) -> Self {
        Self {
            mode: Mode::Startup,
            mode_since: now,
            mode_round: 0,
            mtu: mtu.into(),
            initial_window,
            window: initial_window,
            sampler: RateSampler {
                delivered: 0,
                history: VecDeque::new(),
                idle: true,
                limited_at: None,
            },
            batch_acked: 0,
            batch_newest_sent: None,
            round_count: 0,
            round_start: now,
            round: Round::default(),
            bandwidth: [0.0; 2],
            bandwidth_before_probe: 0.0,
            rate_limit: f64::INFINITY,
            window_limit: u64::MAX,
            competing: false,
            random_loss: 0.0,
            cruise: MIN_CRUISE / 2,
            slow_rounds: 0,
            full_bandwidth: 0.0,
            full_bandwidth_at: now,
            startup_done: false,
            min_rtt: None,
            min_rtt_at: now,
            queue: false,
            jitter: Jitter::default(),
            aggregation: MaxFilter::default(),
            epoch_start: now,
            epoch_acked: 0.0,
        }
    }

    fn on_packet_acked(&mut self, sent: Instant, bytes: u64) {
        self.batch_acked += bytes;
        self.batch_newest_sent = self.batch_newest_sent.max(Some(sent));
    }

    fn min_window(&self) -> u64 {
        MIN_WINDOW_PACKETS * self.mtu
    }

    /// Bytes per second that the path can deliver
    fn bandwidth(&self) -> f64 {
        self.bandwidth[0].max(self.bandwidth[1])
    }

    /// Bytes that are in flight at the given rate, without a queue
    fn bytes_in_path(&self, rate: f64) -> f64 {
        rate * (self.min_rtt.unwrap_or_default() + HOST_DELAY).as_secs_f64()
    }

    fn enter(&mut self, mode: Mode, now: Instant) {
        match mode {
            Mode::Up => {
                self.bandwidth_before_probe = self.bandwidth();
                self.rate_limit = f64::INFINITY;
            }
            Mode::Down => {
                // A cycle in which the application had little to send says nothing. What the probe
                // finds is acknowledged from now on, so it counts for the new cycle.
                if self.bandwidth[1] > 0.0 {
                    self.bandwidth = [self.bandwidth[1], 0.0];
                }
            }
            _ => {}
        }
        self.mode = mode;
        self.mode_since = now;
        self.mode_round = self.round_count;
    }

    /// Bytes that arrived beyond what the bandwidth explains. Acknowledgements that come in
    /// bunches need this much more in flight.
    fn update_aggregation(&mut self, now: Instant, acked: u64) {
        let elapsed = now.saturating_duration_since(self.epoch_start);
        let mut expected = self.bandwidth() * elapsed.as_secs_f64();
        if self.epoch_acked <= expected {
            self.epoch_start = now;
            self.epoch_acked = 0.0;
            expected = 0.0;
        }
        self.epoch_acked += acked as f64;
        let extra = (self.epoch_acked - expected).min(self.window as f64);
        self.aggregation.update(self.round_count, extra);
    }

    /// Returns whether the queue has to run empty to see the round trip time without it
    fn update_min_rtt(&mut self, now: Instant, rtt: Duration) -> bool {
        self.round.min_rtt = Some(self.round.min_rtt.map_or(rtt, |min| min.min(rtt)));
        let expired = now.saturating_duration_since(self.min_rtt_at) > MIN_RTT_EXPIRY;
        match self.min_rtt {
            Some(min) if !expired && rtt > min => {
                if rtt <= min.mul_f64(MIN_RTT_NOISE) {
                    self.min_rtt_at = now;
                }
            }
            _ => {
                self.min_rtt = self.round.min_rtt;
                self.min_rtt_at = now;
            }
        }
        // Whoever sends less than allowed does not build a queue. Holding packets back would only
        // delay them.
        expired && !self.round.app_limited
    }

    /// Whether a queue is the reason for this round trip time
    fn is_queue(&self, rtt: Duration) -> bool {
        self.min_rtt
            .is_some_and(|min| rtt > min.mul_f64(QUEUE_RTT) + HOST_DELAY)
    }

    fn end_round(&mut self, now: Instant) {
        self.round_count += 1;
        self.round_start = now;
        let round = std::mem::take(&mut self.round);

        // Whether all packets of the round trip had to wait
        let queue = round.min_rtt.is_some_and(|rtt| self.is_queue(rtt));
        if self.is_congested(&round, queue) {
            self.on_congested_round(now, &round);
        }

        if self.mode == Mode::Cruise && self.round_count > self.mode_round + 1 {
            // We don't build a queue in this mode, so it must be someone else.
            self.competing = queue;
            if !queue {
                self.random_loss += (round.loss() - self.random_loss) * RANDOM_LOSS_WEIGHT;
            }
        }
        self.notice_slower_path(&round, queue);
    }

    /// Ends startup when the bandwidth has stopped to grow
    fn update_startup(&mut self, now: Instant, rtt: Duration) {
        let bandwidth = self.bandwidth();
        if bandwidth >= self.full_bandwidth * STARTUP_GROWTH || self.round.app_limited {
            self.full_bandwidth = bandwidth;
            self.full_bandwidth_at = now;
            return;
        }
        // Without a queue, something else may have held it back for a moment.
        let round_trips = if self.queue { 1 } else { STARTUP_ROUNDS };
        let min_rtt = self.min_rtt.unwrap_or(rtt) + HOST_DELAY;
        if now.saturating_duration_since(self.full_bandwidth_at) > min_rtt * round_trips {
            self.startup_done = true;
            self.enter(Mode::Drain, now);
        }
    }

    fn is_congested(&self, round: &Round, queue: bool) -> bool {
        // Three standard deviations of what chance does to so few packets
        let packets = (round.lost + round.acked) as f64 / self.mtu as f64;
        let expected = self.random_loss.max(CONGESTION_LOSS);
        let chance = 3.0 * (expected / packets.max(1.0)).sqrt();
        let limit = match queue {
            true => self.random_loss + CONGESTION_LOSS,
            false => EXCESSIVE_LOSS,
        };
        round.loss() > limit + chance
    }

    fn on_congested_round(&mut self, now: Instant, round: &Round) {
        let floor = self.bytes_in_path(self.bandwidth()) * BACKOFF;
        let limit = (round.max_in_flight as f64 * BACKOFF).max(floor);
        self.window_limit = (limit as u64).max(self.min_window());
        if self.competing {
            self.rate_limit = self.bandwidth() * RATE_BACKOFF;
        }
        if self.mode == Mode::Up {
            self.enter(Mode::Down, now);
        }
    }

    /// Forget the bandwidth if the path does not deliver it any more
    fn notice_slower_path(&mut self, round: &Round, queue: bool) {
        let expected = self.bandwidth() * self.pacing_gain().min(1.0);
        let slow = queue && !round.app_limited && round.rate < SLOW_ROUND * expected;
        if !slow || !self.startup_done || matches!(self.mode, Mode::ProbeRtt { .. }) {
            self.slow_rounds = 0;
            return;
        }
        self.slow_rounds += 1;
        if self.slow_rounds >= SLOW_ROUNDS {
            self.slow_rounds = 0;
            self.bandwidth = [0.0, round.rate];
            self.cruise = MIN_CRUISE;
        }
    }

    fn update_mode(&mut self, now: Instant, in_flight: u64, min_rtt_expired: bool) {
        let in_path = self.bytes_in_path(self.bandwidth());
        let rounds = self.round_count - self.mode_round;
        let in_mode = now.saturating_duration_since(self.mode_since);
        match self.mode {
            Mode::Startup => {}
            Mode::Drain | Mode::Down => {
                if in_flight as f64 <= in_path || rounds > MAX_DRAIN_ROUNDS {
                    let found_more = self.bandwidth() > self.bandwidth_before_probe * PROBE_GROWTH;
                    if self.mode == Mode::Down && found_more && self.rate_limit.is_infinite() {
                        self.cruise = MIN_CRUISE;
                        self.enter(Mode::Up, now);
                    } else {
                        self.cruise = (self.cruise * 2).min(MAX_CRUISE);
                        self.enter(Mode::Cruise, now);
                    }
                }
            }
            Mode::Cruise => {
                // Different for each connection, so that they don't probe at the same time
                let extra = self.sampler.delivered / self.mtu % 3;
                if rounds > CRUISE_ROUNDS + extra
                    && in_mode >= self.cruise.mul_f64(1.0 + extra as f64 / 6.0)
                {
                    self.enter(Mode::Up, now);
                }
            }
            Mode::Up => {
                if rounds >= 1 && in_flight as f64 >= UP_GAIN * in_path || rounds >= 3 {
                    self.enter(Mode::Down, now);
                }
            }
            Mode::ProbeRtt { until: None } => {
                if in_flight <= self.target(PROBE_RTT_GAIN) {
                    let min_rtt = self.min_rtt.unwrap_or_default();
                    let until = Some(now + PROBE_RTT_DURATION.max(min_rtt));
                    self.mode = Mode::ProbeRtt { until };
                }
            }
            Mode::ProbeRtt { until: Some(until) } => {
                if now >= until {
                    self.min_rtt_at = now;
                    let next = match self.startup_done {
                        true => Mode::Cruise,
                        false => Mode::Startup,
                    };
                    self.enter(next, now);
                }
            }
        }
        if min_rtt_expired && !matches!(self.mode, Mode::ProbeRtt { .. }) {
            self.enter(Mode::ProbeRtt { until: None }, now);
        }
    }

    fn pacing_gain(&self) -> f64 {
        match self.mode {
            Mode::Startup => STARTUP_GAIN,
            Mode::Drain => DRAIN_GAIN,
            Mode::Up => UP_GAIN,
            Mode::Down => DOWN_GAIN,
            Mode::Cruise | Mode::ProbeRtt { .. } => PACING_MARGIN,
        }
    }

    fn target(&self, gain: f64) -> u64 {
        if self.min_rtt.is_none() {
            return self.initial_window;
        }
        let bytes = gain * self.bytes_in_path(self.bandwidth()) + self.aggregation.get();
        (bytes as u64).max(self.min_window())
    }

    fn update_window(&mut self, acked: u64) {
        let probe_rtt = matches!(self.mode, Mode::ProbeRtt { .. });
        let target = self.target(match self.mode {
            Mode::ProbeRtt { .. } => PROBE_RTT_GAIN,
            Mode::Startup => STARTUP_WINDOW_GAIN,
            _ if self.competing => COMPETING_WINDOW_GAIN,
            _ => WINDOW_GAIN,
        });
        if self.mode == Mode::Up && self.window_limit != u64::MAX {
            // Probe for room beyond the limit, at most as fast as in slow start.
            self.window_limit = self.window_limit.saturating_add(acked);
            if self.window_limit > target {
                self.window_limit = u64::MAX;
            }
        }
        self.window = if self.startup_done || probe_rtt {
            target.min(self.window + acked)
        } else {
            // The first full window shows the bandwidth only when all of it has arrived. It may
            // double like all others until then.
            let limit = match self.round.app_limited {
                true => target,
                false => target.max(2 * self.initial_window),
            };
            let grows = !self.queue && self.window < limit;
            self.window + if grows { acked } else { 0 }
        };
        self.window = self.window.min(self.window_limit).max(self.min_window());
    }
}

impl Controller for Bbr {
    fn on_sent(&mut self, now: Instant, _bytes: u64, _last_packet_number: u64) {
        self.sampler.on_sent(now);
    }

    fn on_app_limited(&mut self, now: Instant) {
        self.sampler.limited_at = Some(now);
        self.round.app_limited = true;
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
        _app_limited: bool,
        _largest_packet_num_acked: Option<u64>,
    ) {
        let acked = std::mem::take(&mut self.batch_acked);
        let Some(sent) = self.batch_newest_sent.take() else {
            return;
        };

        let round_ended = sent >= self.round_start;
        self.round.acked += acked;
        self.round.max_in_flight = self.round.max_in_flight.max(in_flight + acked);
        if let Some(sample) = self.sampler.on_acked(now, acked, sent)
            && (!sample.app_limited || sample.rate >= self.bandwidth())
        {
            self.round.rate = self.round.rate.max(sample.rate);
            self.bandwidth[1] = self.bandwidth[1].max(sample.rate);
        }
        self.update_aggregation(now, acked);
        let rtt = now.saturating_duration_since(sent);
        let min_rtt_expired = self.update_min_rtt(now, rtt);

        if self.mode == Mode::Startup {
            let min_rtt = self.min_rtt.unwrap_or(rtt);
            let steady_rtt = self.jitter.remove(now, rtt, min_rtt);
            self.queue = self.is_queue(steady_rtt);
            self.update_startup(now, rtt);
        }
        if round_ended {
            self.end_round(now);
        }
        self.update_mode(now, in_flight, min_rtt_expired);
        self.update_window(acked);
        self.sampler.idle = in_flight == 0;
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.round.lost += lost_bytes;
        // The path is gone. The window grows back with what arrives.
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

    fn pacing_rate(&self) -> Option<u64> {
        let bandwidth = self.bandwidth().min(self.rate_limit);
        // The bandwidth is what arrives, so send as much more as gets lost by chance.
        let rate = self.pacing_gain() * bandwidth / (1.0 - self.random_loss.min(EXCESSIVE_LOSS));
        let floor = match (self.mode, self.min_rtt) {
            // The bandwidth lags behind, and as long as there was little to send, it is only that
            // of the application.
            (Mode::Startup, Some(rtt)) => {
                STARTUP_PACING * self.window as f64 / (rtt + HOST_DELAY).as_secs_f64()
            }
            _ => 0.0,
        };
        let rate = rate.max(floor);
        (rate > 0.0).then_some(rate as u64)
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
    use crate::proto::congestion::{Cubic, CubicConfig};

    const MTU: u64 = 1200;
    const TICK: Duration = Duration::from_millis(1);

    struct Sender {
        controller: Box<dyn Controller>,
        /// Bytes per second that there are to send, and bytes that wait. Endless by default.
        app: Option<(f64, f64)>,
        /// The most bytes that waited
        max_backlog: f64,
        tokens: f64,
        sent: u64,
        in_flight: u64,
        /// When the acknowledgement or loss is known, when it was sent, lost
        packets: VecDeque<(Instant, Instant, bool)>,
        last_acks: Instant,
        delivered: u64,
        lost: u64,
    }

    impl Sender {
        fn new(controller: Box<dyn Controller>, now: Instant) -> Self {
            Self {
                controller,
                app: None,
                max_backlog: 0.0,
                tokens: 0.0,
                sent: 0,
                in_flight: 0,
                packets: VecDeque::new(),
                last_acks: now,
                delivered: 0,
                lost: 0,
            }
        }

        fn acknowledge(&mut self, now: Instant) {
            self.last_acks = now;
            let rtt = RttEstimator::new(Duration::from_millis(100));
            let mut lost = None;
            while let Some(&(at, sent, is_lost)) = self.packets.front() {
                if at > now {
                    break;
                }
                self.packets.pop_front();
                self.in_flight -= MTU;
                if is_lost {
                    self.lost += MTU;
                    lost = Some((sent, lost.map_or(0, |(_, bytes)| bytes) + MTU));
                } else {
                    self.delivered += MTU;
                    self.controller.on_ack(now, sent, MTU, false, &rtt);
                }
            }
            self.controller
                .on_end_acks(now, self.in_flight, false, None);
            if let Some((sent, bytes)) = lost {
                self.controller.on_congestion_event(now, sent, false, bytes);
            }
        }
    }

    /// Senders that share a link with a queue. Runs on simulated time.
    struct Link {
        now: Instant,
        /// Bytes per second
        rate: f64,
        rtt: Duration,
        /// Packets are dropped when they would wait longer than this
        queue: Duration,
        /// One in this many packets is lost
        loss: Option<u64>,
        /// Packets take up to this much longer, which changes all the time. They never overtake
        /// each other.
        jitter: Duration,
        /// Acknowledgements are held back and released together this often
        ack_interval: Duration,
        free_at: Instant,
        senders: Vec<Sender>,
        /// Time that packets waited, for every tick
        waits: Vec<Duration>,
    }

    impl Link {
        /// A link with one BBR sender
        fn new(mbps: f64, rtt_ms: u64) -> Self {
            let now = Instant::now();
            let bbr = Bbr::new(DEFAULT_INITIAL_WINDOW, now, MTU as u16);
            Self {
                now,
                rate: mbps * 1e6 / 8.0,
                rtt: Duration::from_millis(rtt_ms),
                queue: Duration::from_millis(500),
                loss: None,
                jitter: Duration::ZERO,
                ack_interval: TICK,
                free_at: now,
                senders: vec![Sender::new(Box::new(bbr), now)],
                waits: Vec::new(),
            }
        }

        /// Runs for some seconds and returns the share of the link that each sender got
        fn run(&mut self, secs: f64) -> Vec<f64> {
            let before: Vec<_> = self
                .senders
                .iter_mut()
                .map(|s| {
                    s.lost = 0;
                    s.delivered
                })
                .collect();
            self.waits.clear();
            let mut senders = std::mem::take(&mut self.senders);
            for tick in 0..(secs * 1000.0) as usize {
                self.now += TICK;
                let count = senders.len();
                for i in 0..count {
                    let sender = &mut senders[(tick + i) % count];
                    if self.now >= sender.last_acks + self.ack_interval {
                        sender.acknowledge(self.now);
                    }
                    self.send(sender);
                }
                let wait = self.free_at.saturating_duration_since(self.now);
                self.waits.push(wait);
            }
            self.senders = senders;
            self.waits.sort();
            self.senders
                .iter()
                .zip(before)
                .map(|(s, before)| (s.delivered - before) as f64 / (self.rate * secs))
                .collect()
        }

        fn send(&mut self, sender: &mut Sender) {
            let window = sender.controller.window();
            let rate = match sender.controller.pacing_rate() {
                Some(rate) => rate as f64,
                None => 1.25 * window as f64 / self.rtt.as_secs_f64(),
            };
            let step = rate * TICK.as_secs_f64();
            sender.tokens = (sender.tokens + step).min(4.0 * step.max(MTU as f64));
            if let Some((rate, backlog)) = &mut sender.app {
                *backlog += *rate * TICK.as_secs_f64();
            }
            while sender.tokens >= MTU as f64 && sender.in_flight + MTU <= window {
                if let Some((_, backlog)) = &mut sender.app {
                    if *backlog < MTU as f64 {
                        sender.controller.on_app_limited(self.now);
                        break;
                    }
                    *backlog -= MTU as f64;
                }
                sender.tokens -= MTU as f64;
                sender.sent += 1;
                sender.in_flight += MTU;
                let start = self.free_at.max(self.now);
                let mut lost = self.loss.is_some_and(|n| sender.sent.is_multiple_of(n));
                if start - self.now > self.queue {
                    lost = true;
                } else {
                    self.free_at = start + Duration::from_secs_f64(MTU as f64 / self.rate);
                }
                let slot = (sender.sent / 50) as f64;
                let jitter = slot * 0.618 % 1.0;
                let mut at = self.free_at + self.rtt + self.jitter.mul_f64(jitter);
                if let Some(&(last, ..)) = sender.packets.back() {
                    at = at.max(last);
                }
                sender.packets.push_back((at, self.now, lost));
                sender.controller.on_sent(self.now, MTU, sender.sent);
            }
            if let Some((_, backlog)) = sender.app {
                sender.max_backlog = sender.max_backlog.max(backlog);
            }
        }

        fn wait(&self, quantile: f64) -> Duration {
            self.waits[(quantile * (self.waits.len() - 1) as f64) as usize]
        }

        fn bbr(&self) -> Bbr {
            let controller = self.senders[0].controller.clone_box();
            *controller.into_any().downcast().unwrap()
        }

        fn assert_measures(&self) {
            let ratio = self.bbr().bandwidth() / self.rate;
            assert!((0.9..1.15).contains(&ratio), "measured {ratio} of the rate");
        }
    }

    #[test]
    fn fills_the_link_without_a_queue() {
        let mut link = Link::new(200.0, 100);
        link.run(3.0);
        assert!(link.bbr().startup_done);

        let used = link.run(20.0)[0];
        assert!(used > 0.95, "used {used}");
        link.assert_measures();
        assert!(link.wait(0.5) < Duration::from_millis(5));
        assert!(link.wait(1.0) < Duration::from_millis(50));
        assert_eq!(link.senders[0].lost, 0);
    }

    #[test]
    fn startup_does_not_flood_the_queue() {
        let mut link = Link::new(1000.0, 150);
        link.queue = Duration::from_millis(100);
        let used = link.run(5.0)[0];
        assert!(used > 0.6, "used {used}");
        // Compared to what the path holds without a queue
        let lost = link.senders[0].lost as f64 / (link.rate * 0.15);
        assert!(lost < 0.8, "lost {lost}");
    }

    #[test]
    fn jitter_is_not_a_queue() {
        let mut link = Link::new(50.0, 45);
        link.jitter = Duration::from_millis(30);
        let share = link.run(1.0)[0];
        assert!(share > 0.8, "used {share}");
    }

    #[test]
    fn a_steady_flow_below_the_bandwidth_does_not_wait() {
        let mut link = Link::new(50.0, 50);
        let rate = 1e6;
        link.senders[0].app = Some((rate, 0.0));
        link.run(5.0);
        // The old round trip time will not be seen again.
        link.rtt = Duration::from_millis(60);
        link.senders[0].max_backlog = 0.0;
        link.run(30.0);
        let waited = link.senders[0].max_backlog / rate;
        assert!(waited < 0.01, "waited {waited} s");
        assert!(link.bbr().min_rtt.unwrap() >= link.rtt);
    }

    #[test]
    fn bunched_acknowledgements_do_not_inflate_the_bandwidth() {
        let mut link = Link::new(50.0, 60);
        link.ack_interval = Duration::from_millis(20);
        link.run(3.0);

        let used = link.run(10.0)[0];
        assert!(used > 0.9, "used {used}");
        link.assert_measures();
    }

    #[test]
    fn random_loss_does_not_slow_it_down() {
        let mut link = Link::new(100.0, 100);
        link.loss = Some(20);
        link.run(3.0);

        let used = link.run(10.0)[0];
        assert!(used > 0.9, "used {used}");
    }

    #[test]
    fn follows_a_changing_rate() {
        let mut link = Link::new(200.0, 50);
        link.run(3.0);

        link.rate /= 5.0;
        link.run(3.0);
        link.assert_measures();
        link.run(5.0);
        assert!(link.wait(0.5) < Duration::from_millis(10));

        link.rate *= 5.0;
        link.run(5.0);
        link.assert_measures();
    }

    #[test]
    fn a_pause_keeps_the_bandwidth() {
        let mut link = Link::new(100.0, 50);
        link.run(3.0);

        // Everything in flight arrives, then nothing happens for a while.
        link.now += Duration::from_secs(1);
        let now = link.now;
        link.senders[0].acknowledge(now);
        assert_eq!(link.senders[0].in_flight, 0);
        link.now += Duration::from_secs(30);

        link.run(1.0);
        link.assert_measures();
    }

    #[test]
    fn little_to_send_keeps_the_bandwidth() {
        let mut link = Link::new(100.0, 50);
        link.run(3.0);
        // The window stands in for an application that sends 2% of what it could
        let mut bbr = link.bbr();
        for i in 0..10_000u64 {
            let now = link.now + Duration::from_millis(5 * i);
            bbr.on_sent(now, MTU, i);
            bbr.on_app_limited(now);
            if i >= 10 {
                bbr.on_packet_acked(now - Duration::from_millis(50), MTU);
            }
            bbr.on_end_acks(now, 10 * MTU, true, None);
        }
        let ratio = bbr.bandwidth() / link.rate;
        assert!((0.9..1.15).contains(&ratio), "measured {ratio} of the rate");
    }

    #[test]
    fn recovers_after_the_path_was_gone() {
        let mut link = Link::new(100.0, 50);
        link.run(3.0);

        let now = link.now;
        let controller = &mut link.senders[0].controller;
        controller.on_congestion_event(now, now, true, MTU);
        assert_eq!(controller.window(), MIN_WINDOW_PACKETS * MTU);

        link.run(2.0);
        let used = link.run(5.0)[0];
        assert!(used > 0.9, "used {used}");
    }

    #[test]
    fn a_short_queue_neither_slows_it_down_nor_overflows() {
        let mut link = Link::new(100.0, 50);
        link.queue = Duration::from_millis(10);
        link.run(5.0);
        let used = link.run(20.0)[0];
        assert!(used > 0.85, "used {used}");
        let lost = link.senders[0].lost as f64 / (link.rate * 20.0);
        assert!(lost < 0.02, "lost {lost}");
    }

    #[test]
    fn shares_a_link_with_cubic() {
        for queue in [100, 200] {
            let mut link = Link::new(100.0, 50);
            link.queue = Duration::from_millis(queue);
            let config = Arc::new(CubicConfig::default());
            let cubic = Cubic::new(config, link.now, MTU as u16);
            link.senders.push(Sender::new(Box::new(cubic), link.now));
            link.run(20.0);
            let shares = link.run(100.0);
            println!("{queue} {shares:?} waits {:?}", link.wait(0.5));
            assert!(shares[0].min(shares[1]) > 0.15, "{queue} ms: {shares:?}");
        }
    }

    #[test]
    fn shares_a_link_with_itself() {
        for queue in [20, 200] {
            let mut link = Link::new(100.0, 50);
            link.queue = Duration::from_millis(queue);
            link.run(5.0);
            let bbr = Bbr::new(DEFAULT_INITIAL_WINDOW, link.now, MTU as u16);
            link.senders.push(Sender::new(Box::new(bbr), link.now));
            link.run(20.0);
            let shares = link.run(30.0);
            println!("{queue} {shares:?} waits {:?}", link.wait(0.5));
            assert!(shares[0] + shares[1] > 0.9, "{queue} ms: {shares:?}");
            assert!(shares[0].min(shares[1]) > 0.2, "{queue} ms: {shares:?}");
        }
    }

    #[test]
    fn max_filter_forgets_old_values() {
        let mut filter = MaxFilter::default();
        filter.update(0, 5.0);
        filter.update(1, 3.0);
        assert_eq!(filter.get(), 5.0);
        filter.update(AGGREGATION_ROUNDS + 1, 1.0);
        assert_eq!(filter.get(), 3.0);
    }
}
