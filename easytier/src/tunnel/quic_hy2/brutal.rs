use std::{
    any::Any,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use atomic_shim::AtomicU64;
use easytier_core::tunnel::TunnelError;
use parking_lot::RwLock;
use quinn::{
    AckFrequencyConfig, EndpointConfig, MtuDiscoveryConfig, TransportConfig, VarInt,
    congestion::{BbrConfig, Controller, ControllerFactory, ControllerMetrics, CubicConfig},
};
use quinn_proto::RttEstimator;

use super::stealth_udp::{SALAMANDER_SALT_LEN, StealthMode};

pub const BYTES_PER_MEGABIT: u64 = 125_000;
pub const INITIAL_QUIC_MTU: u16 = 1200;
pub const IPV4_PMTU_UPPER_BOUND: u16 = 1444;
pub const IPV6_PMTU_UPPER_BOUND: u16 = 1424;
pub const ENDPOINT_MAX_UDP_PAYLOAD: u16 = 1472;

pub const SEND_WINDOW_BYTES: u64 = 32 * 1024 * 1024;
pub const STREAM_RECEIVE_WINDOW_BYTES: u32 = 8 * 1024 * 1024;
pub const CONN_RECEIVE_WINDOW_BYTES: u32 = 16 * 1024 * 1024;
pub const DATAGRAM_RECV_BUFFER_BYTES: usize = 8 * 1024 * 1024;
pub const DATAGRAM_SEND_BUFFER_BYTES: usize = 4 * 1024 * 1024;
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(10);
pub const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

const BRUTAL_MAX_WINDOW_BYTES: u64 = 64 * 1024 * 1024;
const BRUTAL_MIN_WINDOW_MTU_MULT: u64 = 2;
const ACK_LOSS_SLOTS: usize = 5;
const MIN_SAMPLE_PACKETS_FOR_LOSS_RATE: u64 = 32;
const SEVERE_LOSS_RECOVERY_ACK_RATE: f64 = 0.65;
const SEVERE_LOSS_TAPER_LOW_ACK_RATE: f64 = 0.45;
const SEVERE_STEPDOWN_HOLD_DURATION: Duration = Duration::from_secs(2);
const MIN_EFFECTIVE_SRTT: Duration = Duration::from_micros(200);

/// Minimum accounted TX bytes within a 1-second bucket before a connection counts as an
/// active bulk sender (`32 KiB` across enqueue + ACK/loss feedback ~= `16 KiB/s` wire rate),
/// keeping idle mesh neighbors (periodic pings / route syncs < `1.5 KiB/s`) from dividing an
/// active transfer's Brutal target rate while still dividing across `K >= 2` concurrent bulk
/// transfers for storm safety.
pub const BRUTAL_ACTIVE_TX_THRESHOLD_BYTES: u64 = 32 * 1024;
pub const BRUTAL_ACTIVE_WINDOW: Duration = Duration::from_secs(2);
const BRUTAL_ACTIVE_WINDOW_MS: u64 = 2_000;
const BRUTAL_CACHE_QUANTUM_MS: u64 = 250;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuicHy2Profile {
    Baseline,
    #[default]
    JitterBbr,
    JitterBbrFixedMtu,
    JitterCubic,
    JitterBrutal,
    HybridStream,
}

impl QuicHy2Profile {
    pub fn parse(raw: &str) -> Result<Self, TunnelError> {
        let normalized = raw.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "" | "auto" | "jitter-bbr" => Ok(Self::JitterBbr),
            "baseline" => Ok(Self::Baseline),
            "jitter-bbr-fixed-mtu" => Ok(Self::JitterBbrFixedMtu),
            "jitter-cubic" => Ok(Self::JitterCubic),
            "jitter-brutal" => Ok(Self::JitterBrutal),
            "hybrid-stream" => Ok(Self::HybridStream),
            _ => Err(TunnelError::InvalidAddr(format!(
                "unknown quic-hy2 profile: '{raw}'"
            ))),
        }
    }

    pub fn resolve(url: &url::Url, flags_profile: &str) -> Result<Self, TunnelError> {
        let mut url_override: Option<String> = None;
        for (k, v) in url.query_pairs() {
            if k.eq_ignore_ascii_case("profile") {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    let _ = Self::parse(trimmed)?;
                    url_override = Some(trimmed.to_owned());
                }
            }
        }
        match url_override {
            Some(raw) => Self::parse(&raw),
            None => Self::parse(flags_profile),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::JitterBbr => "jitter-bbr",
            Self::JitterBbrFixedMtu => "jitter-bbr-fixed-mtu",
            Self::JitterCubic => "jitter-cubic",
            Self::JitterBrutal => "jitter-brutal",
            Self::HybridStream => "hybrid-stream",
        }
    }

    pub const fn is_hybrid_stream(self) -> bool {
        matches!(self, Self::HybridStream)
    }
}

#[inline]
pub const fn mbps_to_bytes_per_sec(mbps: u32) -> u64 {
    (mbps as u64).saturating_mul(BYTES_PER_MEGABIT)
}

pub fn resolve_mbps_param(url: &url::Url, key: &str, flag_default: u32) -> u32 {
    url.query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .and_then(|(_, v)| v.trim().parse::<u32>().ok())
        .unwrap_or(flag_default)
}

#[inline]
pub const fn stealth_overhead_bytes(stealth_mode: StealthMode) -> u16 {
    match stealth_mode {
        StealthMode::H3 => 0,
        StealthMode::Salamander => SALAMANDER_SALT_LEN as u16,
    }
}

#[inline]
pub const fn effective_endpoint_max_udp_payload(stealth_mode: StealthMode) -> u16 {
    ENDPOINT_MAX_UDP_PAYLOAD - stealth_overhead_bytes(stealth_mode)
}

#[inline]
pub const fn effective_pmtu_upper_bound(is_ipv6: bool, stealth_mode: StealthMode) -> u16 {
    let base = if is_ipv6 {
        IPV6_PMTU_UPPER_BOUND
    } else {
        IPV4_PMTU_UPPER_BOUND
    };
    base - stealth_overhead_bytes(stealth_mode)
}

pub fn build_endpoint_config(stealth_mode: StealthMode) -> EndpointConfig {
    let mut cfg = EndpointConfig::default();
    let max_udp_payload = effective_endpoint_max_udp_payload(stealth_mode);
    debug_assert!(
        usize::from(effective_pmtu_upper_bound(false, stealth_mode))
            + usize::from(stealth_overhead_bytes(stealth_mode))
            <= usize::from(max_udp_payload)
    );
    debug_assert!(
        usize::from(effective_pmtu_upper_bound(true, stealth_mode))
            + usize::from(stealth_overhead_bytes(stealth_mode))
            <= usize::from(max_udp_payload)
    );
    cfg.max_udp_payload_size(max_udp_payload)
        .expect("effective QUIC max_udp_payload_size is valid");
    cfg
}

#[derive(Debug, Default)]
pub struct BrutalConnSlot {
    last_bulk_active_ms: AtomicU64,
}

/// Tracks actively transmitting `quic-hy2` connections on a shared listener or outbound pool
/// so idle mesh peers do not divide `BrutalSharedState::effective_bps`, while concurrent bulk
/// senders share `local_tx_bps` storm-safely.
#[derive(Debug)]
pub struct BrutalActivityPool {
    epoch: Instant,
    slots: RwLock<Vec<Weak<BrutalConnSlot>>>,
    cached_active: AtomicU64,
}

impl Default for BrutalActivityPool {
    fn default() -> Self {
        Self::new()
    }
}

impl BrutalActivityPool {
    pub fn new() -> Self {
        Self::with_epoch(Instant::now())
    }

    pub fn with_epoch(epoch: Instant) -> Self {
        Self {
            epoch,
            slots: RwLock::new(Vec::new()),
            cached_active: AtomicU64::new(0),
        }
    }

    #[inline]
    fn rel_ms(&self, now: Instant) -> u64 {
        (now.saturating_duration_since(self.epoch).as_millis() as u64).saturating_add(1)
    }

    pub fn register(&self) -> Arc<BrutalConnSlot> {
        let slot = Arc::new(BrutalConnSlot::default());
        let mut guard = self.slots.write();
        guard.retain(|w| w.strong_count() > 0);
        guard.push(Arc::downgrade(&slot));
        drop(guard);
        self.cached_active.store(0, Ordering::Relaxed);
        slot
    }

    pub fn record_bulk_activity(&self, slot: &BrutalConnSlot, now: Instant) {
        let now_ms = self.rel_ms(now);
        let prev_ms = slot.last_bulk_active_ms.load(Ordering::Relaxed);
        if prev_ms == 0 || now_ms.saturating_sub(prev_ms) >= BRUTAL_CACHE_QUANTUM_MS {
            slot.last_bulk_active_ms.store(now_ms, Ordering::Relaxed);
            if prev_ms == 0 || now_ms.saturating_sub(prev_ms) > BRUTAL_ACTIVE_WINDOW_MS {
                self.cached_active.store(0, Ordering::Relaxed);
            }
        }
    }

    pub fn active_senders_at(&self, now: Instant) -> usize {
        let now_ms = self.rel_ms(now);
        let bucket = (now_ms / BRUTAL_CACHE_QUANTUM_MS).saturating_add(1);
        let cached = self.cached_active.load(Ordering::Relaxed);
        if (cached >> 16) == bucket {
            return ((cached & 0xFFFF) as usize).max(1);
        }

        let count = {
            let guard = self.slots.read();
            let mut active = 0usize;
            for weak in guard.iter() {
                if let Some(slot) = weak.upgrade() {
                    let ts = slot.last_bulk_active_ms.load(Ordering::Relaxed);
                    if ts > 0 && now_ms.saturating_sub(ts) <= BRUTAL_ACTIVE_WINDOW_MS {
                        active += 1;
                    }
                }
            }
            active.clamp(1, 0xFFFF)
        };

        self.cached_active
            .store((bucket << 16) | (count as u64), Ordering::Relaxed);
        count
    }
}

/// Shared rate-control state between a `QuicHy2Tunnel` (which negotiates `peer_rx_bps` on
/// Stream 0 and tracks active bulk-sending connections) and its live `BrutalController` instances.
#[derive(Debug)]
pub struct BrutalSharedState {
    local_tx_bps: AtomicU64,
    negotiated_peer_rx_bps: AtomicU64,
    active_endpoint_conns: Arc<AtomicUsize>,
    activity_lease: Option<(Arc<BrutalActivityPool>, Arc<BrutalConnSlot>)>,
    tx_sec_bucket: AtomicU64,
    tx_sec_bytes: AtomicU64,
}

impl Drop for BrutalSharedState {
    fn drop(&mut self) {
        if let Some((pool, _)) = &self.activity_lease {
            pool.cached_active.store(0, Ordering::Relaxed);
        }
    }
}

impl BrutalSharedState {
    pub fn new(local_tx_bps: u64, active_endpoint_conns: Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            local_tx_bps: AtomicU64::new(local_tx_bps),
            negotiated_peer_rx_bps: AtomicU64::new(0),
            active_endpoint_conns,
            activity_lease: None,
            tx_sec_bucket: AtomicU64::new(0),
            tx_sec_bytes: AtomicU64::new(0),
        })
    }

    pub fn from_mbps(tx_mbps: u32, active_endpoint_conns: Arc<AtomicUsize>) -> Arc<Self> {
        Self::new(mbps_to_bytes_per_sec(tx_mbps), active_endpoint_conns)
    }

    pub fn from_mbps_with_pool(
        tx_mbps: u32,
        active_endpoint_conns: Arc<AtomicUsize>,
        pool: Arc<BrutalActivityPool>,
    ) -> Arc<Self> {
        let slot = pool.register();
        Arc::new(Self {
            local_tx_bps: AtomicU64::new(mbps_to_bytes_per_sec(tx_mbps)),
            negotiated_peer_rx_bps: AtomicU64::new(0),
            active_endpoint_conns,
            activity_lease: Some((pool, slot)),
            tx_sec_bucket: AtomicU64::new(0),
            tx_sec_bytes: AtomicU64::new(0),
        })
    }

    pub fn set_negotiated_peer_rx_bps(&self, peer_rx_bps: u64) {
        self.negotiated_peer_rx_bps
            .store(peer_rx_bps, Ordering::Relaxed);
    }

    pub fn set_local_tx_bps(&self, local_tx_bps: u64) {
        self.local_tx_bps.store(local_tx_bps, Ordering::Relaxed);
    }

    pub fn record_tx_bytes(&self, now: Instant, bytes: u64) {
        let Some((pool, slot)) = &self.activity_lease else {
            return;
        };
        if bytes == 0 {
            return;
        }
        let sec = now
            .saturating_duration_since(pool.epoch)
            .as_secs()
            .saturating_add(1);
        let prev_sec = self.tx_sec_bucket.load(Ordering::Relaxed);
        let total_in_sec = if prev_sec == sec {
            self.tx_sec_bytes
                .fetch_add(bytes, Ordering::Relaxed)
                .saturating_add(bytes)
        } else {
            self.tx_sec_bucket.store(sec, Ordering::Relaxed);
            self.tx_sec_bytes.store(bytes, Ordering::Relaxed);
            bytes
        };
        if total_in_sec >= BRUTAL_ACTIVE_TX_THRESHOLD_BYTES {
            pool.record_bulk_activity(slot, now);
        }
    }

    /// Computes `min(local_tx_bps, negotiated_peer_rx_bps) / active_sending_conns.max(1)`.
    pub fn effective_bps_at(&self, now: Instant) -> u64 {
        let local = self.local_tx_bps.load(Ordering::Relaxed);
        let peer_rx = self.negotiated_peer_rx_bps.load(Ordering::Relaxed);
        let capped = if peer_rx > 0 {
            local.min(peer_rx)
        } else {
            local
        };
        let conns = if let Some((pool, _)) = &self.activity_lease {
            pool.active_senders_at(now).max(1) as u64
        } else {
            self.active_endpoint_conns.load(Ordering::Relaxed).max(1) as u64
        };
        (capped / conns).max(1)
    }

    pub fn effective_bps(&self) -> u64 {
        self.effective_bps_at(Instant::now())
    }
}

#[derive(Debug, Clone)]
pub struct BrutalConfig {
    shared: Arc<BrutalSharedState>,
}

impl BrutalConfig {
    pub fn new(shared: Arc<BrutalSharedState>) -> Self {
        Self { shared }
    }
}

impl ControllerFactory for BrutalConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(BrutalController::new(self.shared.clone(), now, current_mtu))
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct AckLossSlot {
    sec_bucket: u64,
    acked_bytes: u64,
    lost_bytes: u64,
}

/// Storm-safe Hysteria2 Brutal congestion controller:
/// - Uses `rtt.get()` (`smoothed_rtt`) capped at `2 * rtt.min()` to eliminate bufferbloat runaways.
/// - Multiplies target BDP by `4 / 5` to cancel Quinn's `1.25x` (`5 / 4`) pacer multiplier.
/// - Clamps dynamically to `min(local_tx_bps, negotiated_peer_rx_bps) / active_endpoint_conns.max(1)`.
/// - Smoothly tapers loss compensation across `0.65..0.45` and holds `0.5x` step-down on
///   `is_persistent_congestion` or severe collapse (`ack_rate < 0.45`) until sustained recovery.
#[derive(Debug, Clone)]
pub struct BrutalController {
    shared: Arc<BrutalSharedState>,
    epoch: Instant,
    last_now: Instant,
    mtu: u16,
    capped_srtt: Duration,
    has_rtt_sample: bool,
    slots: [AckLossSlot; ACK_LOSS_SLOTS],
    severe_congestion_stepdown: bool,
    stepdown_since: Option<Instant>,
    current_window: u64,
}

impl BrutalController {
    pub fn new(shared: Arc<BrutalSharedState>, now: Instant, current_mtu: u16) -> Self {
        let mtu = current_mtu.max(INITIAL_QUIC_MTU);
        let mut ctrl = Self {
            shared,
            epoch: now,
            last_now: now,
            mtu,
            capped_srtt: Duration::from_millis(50),
            has_rtt_sample: false,
            slots: [AckLossSlot::default(); ACK_LOSS_SLOTS],
            severe_congestion_stepdown: false,
            stepdown_since: None,
            current_window: u64::from(mtu) * BRUTAL_MIN_WINDOW_MTU_MULT,
        };
        ctrl.recompute_window(now, false);
        ctrl
    }

    #[inline]
    fn sec_since_epoch(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.epoch).as_secs()
    }

    fn slot_mut(&mut self, now: Instant) -> &mut AckLossSlot {
        let sec = self.sec_since_epoch(now);
        let idx = (sec as usize) % ACK_LOSS_SLOTS;
        let slot = &mut self.slots[idx];
        if slot.sec_bucket != sec {
            *slot = AckLossSlot {
                sec_bucket: sec,
                acked_bytes: 0,
                lost_bytes: 0,
            };
        }
        slot
    }

    fn observed_ack_rate_with_sample(&self, now: Instant) -> (f64, bool) {
        let cur_sec = self.sec_since_epoch(now);
        let mut acked = 0u64;
        let mut lost = 0u64;
        for slot in &self.slots {
            if cur_sec.saturating_sub(slot.sec_bucket) < ACK_LOSS_SLOTS as u64 {
                acked = acked.saturating_add(slot.acked_bytes);
                lost = lost.saturating_add(slot.lost_bytes);
            }
        }
        let total = acked.saturating_add(lost);
        let min_sample = u64::from(self.mtu) * MIN_SAMPLE_PACKETS_FOR_LOSS_RATE;
        if total < min_sample || total == 0 {
            return (1.0, false);
        }
        ((acked as f64) / (total as f64), true)
    }

    pub fn observed_ack_rate(&self, now: Instant) -> f64 {
        self.observed_ack_rate_with_sample(now).0
    }

    #[inline]
    pub fn compute_window_bytes(
        effective_bps: u64,
        srtt: Duration,
        min_rtt: Duration,
        ack_rate: f64,
        severe_stepdown: bool,
        mtu: u16,
    ) -> u64 {
        let srtt_capped = if min_rtt.is_zero() {
            srtt.max(MIN_EFFECTIVE_SRTT)
        } else {
            srtt.min(min_rtt.saturating_mul(2)).max(MIN_EFFECTIVE_SRTT)
        };

        let min_window = u64::from(mtu.max(INITIAL_QUIC_MTU)) * BRUTAL_MIN_WINDOW_MTU_MULT;
        // Base pacer-cancelled BDP: effective_bps * srtt_capped * 4 / 5
        let base_bdp = ((effective_bps as u128)
            .saturating_mul(srtt_capped.as_nanos())
            .saturating_mul(4))
            / (5 * 1_000_000_000u128);

        let raw_window = if severe_stepdown || ack_rate < SEVERE_LOSS_TAPER_LOW_ACK_RATE {
            (base_bdp / 2) as u64
        } else if ack_rate < SEVERE_LOSS_RECOVERY_ACK_RATE {
            let t = ((ack_rate - SEVERE_LOSS_TAPER_LOW_ACK_RATE)
                / (SEVERE_LOSS_RECOVERY_ACK_RATE - SEVERE_LOSS_TAPER_LOW_ACK_RATE))
                .clamp(0.0, 1.0);
            let max_comp = 1.0 / SEVERE_LOSS_RECOVERY_ACK_RATE;
            let mult = 0.5 + t * (max_comp - 0.5);
            ((base_bdp as f64) * mult) as u64
        } else {
            let clamped_ack = ack_rate.clamp(SEVERE_LOSS_RECOVERY_ACK_RATE, 1.0);
            ((base_bdp as f64) / clamped_ack) as u64
        };

        raw_window.clamp(min_window, BRUTAL_MAX_WINDOW_BYTES)
    }

    fn recompute_window(&mut self, now: Instant, allow_stepdown_latch: bool) {
        let (ack_rate, has_sample) = self.observed_ack_rate_with_sample(now);
        if allow_stepdown_latch && has_sample && ack_rate < SEVERE_LOSS_TAPER_LOW_ACK_RATE {
            self.severe_congestion_stepdown = true;
            self.stepdown_since = Some(now);
        }
        let effective_bps = self.shared.effective_bps_at(now);
        if self.has_rtt_sample {
            self.current_window = Self::compute_window_bytes(
                effective_bps,
                self.capped_srtt,
                self.capped_srtt,
                ack_rate,
                self.severe_congestion_stepdown,
                self.mtu,
            );
        } else {
            let clamped_mtu = u64::from(self.mtu.max(INITIAL_QUIC_MTU));
            let min_window = clamped_mtu * BRUTAL_MIN_WINDOW_MTU_MULT;
            let ten_ms_bytes = ((effective_bps as u128).saturating_mul(10) / 1_000) as u64;
            let mut pre_rtt_window = ten_ms_bytes.min(clamped_mtu * 32);
            if self.severe_congestion_stepdown || ack_rate < SEVERE_LOSS_TAPER_LOW_ACK_RATE {
                pre_rtt_window /= 2;
            }
            self.current_window = pre_rtt_window.clamp(min_window, BRUTAL_MAX_WINDOW_BYTES);
        }
    }

    fn record_ack_sample(&mut self, now: Instant, bytes: u64, srtt: Duration, min_rtt: Duration) {
        self.last_now = now;
        self.has_rtt_sample = true;
        self.capped_srtt = if min_rtt.is_zero() {
            srtt.max(MIN_EFFECTIVE_SRTT)
        } else {
            srtt.min(min_rtt.saturating_mul(2)).max(MIN_EFFECTIVE_SRTT)
        };

        {
            let slot = self.slot_mut(now);
            slot.acked_bytes = slot.acked_bytes.saturating_add(bytes);
        }
        let (ack_rate, has_sample) = self.observed_ack_rate_with_sample(now);
        if self.severe_congestion_stepdown {
            let held_long_enough = self.stepdown_since.is_some_and(|since| {
                now.saturating_duration_since(since) >= SEVERE_STEPDOWN_HOLD_DURATION
            });
            if held_long_enough && has_sample && ack_rate >= SEVERE_LOSS_RECOVERY_ACK_RATE {
                self.severe_congestion_stepdown = false;
                self.stepdown_since = None;
            }
        }
        self.recompute_window(now, true);
    }
}

impl Controller for BrutalController {
    fn on_ack(
        &mut self,
        now: Instant,
        _sent: Instant,
        bytes: u64,
        _app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.shared.record_tx_bytes(now, bytes);
        self.record_ack_sample(now, bytes, rtt.get(), rtt.min());
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.last_now = now;
        self.shared.record_tx_bytes(now, lost_bytes);
        {
            let slot = self.slot_mut(now);
            slot.lost_bytes = slot.lost_bytes.saturating_add(lost_bytes);
        }
        if is_persistent_congestion {
            self.severe_congestion_stepdown = true;
            self.stepdown_since = Some(now);
        }
        self.recompute_window(now, true);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = new_mtu.max(INITIAL_QUIC_MTU);
        self.recompute_window(self.last_now, false);
    }

    fn window(&self) -> u64 {
        self.current_window
    }

    #[allow(clippy::field_reassign_with_default)]
    fn metrics(&self) -> ControllerMetrics {
        let mut metrics = ControllerMetrics::default();
        metrics.congestion_window = self.current_window;
        let effective = if self.severe_congestion_stepdown {
            self.shared.effective_bps_at(self.last_now) / 2
        } else {
            self.shared.effective_bps_at(self.last_now)
        };
        metrics.pacing_rate = Some(effective.saturating_mul(8));
        metrics
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.current_window
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Builds a tuned `quinn::TransportConfig` for `quic-hy2` according to [`QuicHy2Profile`].
pub fn build_hy2_transport_config(
    is_ipv6: bool,
    brutal_state: Option<Arc<BrutalSharedState>>,
    stealth_mode: StealthMode,
    profile: QuicHy2Profile,
) -> Arc<TransportConfig> {
    let mut cfg = TransportConfig::default();

    let upper_bound = effective_pmtu_upper_bound(is_ipv6, stealth_mode);
    debug_assert!(
        usize::from(upper_bound) + usize::from(stealth_overhead_bytes(stealth_mode))
            <= usize::from(effective_endpoint_max_udp_payload(stealth_mode))
    );

    let mut mtud = MtuDiscoveryConfig::default();
    mtud.upper_bound(upper_bound);

    cfg.max_concurrent_bidi_streams(VarInt::from_u32(32))
        .max_concurrent_uni_streams(VarInt::from_u32(32))
        .send_window(SEND_WINDOW_BYTES)
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW_BYTES))
        .receive_window(VarInt::from_u32(CONN_RECEIVE_WINDOW_BYTES))
        .datagram_receive_buffer_size(Some(DATAGRAM_RECV_BUFFER_BYTES))
        .datagram_send_buffer_size(DATAGRAM_SEND_BUFFER_BYTES)
        .keep_alive_interval(Some(KEEP_ALIVE_INTERVAL))
        .max_idle_timeout(Some(
            MAX_IDLE_TIMEOUT
                .try_into()
                .expect("30s fits in QUIC IdleTimeout"),
        ))
        .enable_segmentation_offload(true);

    match profile {
        QuicHy2Profile::Baseline => {
            cfg.initial_mtu(INITIAL_QUIC_MTU)
                .min_mtu(INITIAL_QUIC_MTU)
                .mtu_discovery_config(Some(mtud));
        }
        QuicHy2Profile::JitterBbrFixedMtu => {
            let mut ack_freq = AckFrequencyConfig::default();
            ack_freq
                .ack_eliciting_threshold(VarInt::from_u32(2))
                .max_ack_delay(Some(Duration::from_millis(10)))
                .reordering_threshold(VarInt::from_u32(3));
            mtud.black_hole_cooldown(Duration::from_secs(3));
            cfg.packet_threshold(6)
                .time_threshold(1.25)
                .ack_frequency_config(Some(ack_freq))
                .initial_mtu(upper_bound)
                .min_mtu(upper_bound)
                .mtu_discovery_config(Some(mtud));
        }
        QuicHy2Profile::HybridStream => {
            // Reliable 8-shard QUIC streams carry TUN TCP (`protocol == 6`) and `L4MuxTcp`.
            // Use RFC 9002 fast retransmit (`packet_threshold = 3`, `time_threshold = 9/8`)
            // and immediate gap-ACK (`reordering_threshold = 1`) so lost stream packets
            // retransmit within ~1 RTT instead of stalling head-of-line for `2.0 * RTT`.
            let mut ack_freq = AckFrequencyConfig::default();
            ack_freq
                .ack_eliciting_threshold(VarInt::from_u32(2))
                .max_ack_delay(Some(Duration::from_millis(10)))
                .reordering_threshold(VarInt::from_u32(1));
            mtud.black_hole_cooldown(Duration::from_secs(3));
            cfg.packet_threshold(3)
                .time_threshold(1.125)
                .ack_frequency_config(Some(ack_freq))
                .initial_mtu(upper_bound)
                .min_mtu(INITIAL_QUIC_MTU)
                .mtu_discovery_config(Some(mtud));
        }
        QuicHy2Profile::JitterBbr | QuicHy2Profile::JitterCubic | QuicHy2Profile::JitterBrutal => {
            // Default profile carries TUN datagrams alongside 8-shard `L4MuxTcp` (`--socks5`)
            // and Stream 0 control frames: tolerate mild ECMP/Wi-Fi packet reordering (`6`
            // packets / `1.25 * RTT`) without paralyzing reliable-stream fast retransmit.
            let mut ack_freq = AckFrequencyConfig::default();
            ack_freq
                .ack_eliciting_threshold(VarInt::from_u32(2))
                .max_ack_delay(Some(Duration::from_millis(10)))
                .reordering_threshold(VarInt::from_u32(3));
            mtud.black_hole_cooldown(Duration::from_secs(3));
            cfg.packet_threshold(6)
                .time_threshold(1.25)
                .ack_frequency_config(Some(ack_freq))
                .initial_mtu(upper_bound)
                .min_mtu(INITIAL_QUIC_MTU)
                .mtu_discovery_config(Some(mtud));
        }
    }

    match profile {
        QuicHy2Profile::JitterCubic => {
            let mut cubic = CubicConfig::default();
            cubic.initial_window(32 * u64::from(IPV4_PMTU_UPPER_BOUND));
            cfg.congestion_controller_factory(Arc::new(cubic));
        }
        _ => {
            if let Some(shared) = brutal_state {
                cfg.congestion_controller_factory(Arc::new(BrutalConfig::new(shared)));
            } else {
                cfg.congestion_controller_factory(Arc::new(BbrConfig::default()));
            }
        }
    }

    Arc::new(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quic_hy2_profile_parses_and_resolves_url_override_strictly() {
        assert_eq!(
            QuicHy2Profile::parse("").unwrap(),
            QuicHy2Profile::JitterBbr
        );
        assert_eq!(
            QuicHy2Profile::parse("auto").unwrap(),
            QuicHy2Profile::JitterBbr
        );
        assert_eq!(
            QuicHy2Profile::parse("BASELINE").unwrap(),
            QuicHy2Profile::Baseline
        );
        assert_eq!(
            QuicHy2Profile::parse("jitter-bbr").unwrap(),
            QuicHy2Profile::JitterBbr
        );
        assert_eq!(
            QuicHy2Profile::parse("jitter-bbr-fixed-mtu").unwrap(),
            QuicHy2Profile::JitterBbrFixedMtu
        );
        assert_eq!(
            QuicHy2Profile::parse("jitter-cubic").unwrap(),
            QuicHy2Profile::JitterCubic
        );
        assert_eq!(
            QuicHy2Profile::parse("jitter-brutal").unwrap(),
            QuicHy2Profile::JitterBrutal
        );
        assert_eq!(
            QuicHy2Profile::parse("hybrid-stream").unwrap(),
            QuicHy2Profile::HybridStream
        );
        assert!(QuicHy2Profile::parse("bogus-profile").is_err());

        let base_url: url::Url = "quic-hy2://198.51.100.1:11014".parse().unwrap();
        assert_eq!(
            QuicHy2Profile::resolve(&base_url, "jitter-cubic").unwrap(),
            QuicHy2Profile::JitterCubic
        );

        let override_url: url::Url = "quic-hy2://198.51.100.1:11014?profile=hybrid-stream"
            .parse()
            .unwrap();
        assert_eq!(
            QuicHy2Profile::resolve(&override_url, "baseline").unwrap(),
            QuicHy2Profile::HybridStream
        );

        let auto_override_url: url::Url = "quic-hy2://198.51.100.1:11014?profile=auto"
            .parse()
            .unwrap();
        assert_eq!(
            QuicHy2Profile::resolve(&auto_override_url, "baseline").unwrap(),
            QuicHy2Profile::JitterBbr
        );

        let bad_override_url: url::Url = "quic-hy2://198.51.100.1:11014?profile=unknown"
            .parse()
            .unwrap();
        assert!(QuicHy2Profile::resolve(&bad_override_url, "baseline").is_err());
        assert!(QuicHy2Profile::resolve(&base_url, "invalid-flag").is_err());
    }

    #[test]
    fn salamander_clamps_endpoint_payload_and_pmtu_bounds_by_8_bytes() {
        assert_eq!(effective_endpoint_max_udp_payload(StealthMode::H3), 1472);
        assert_eq!(
            effective_endpoint_max_udp_payload(StealthMode::Salamander),
            1464
        );

        assert_eq!(effective_pmtu_upper_bound(false, StealthMode::H3), 1444);
        assert_eq!(
            effective_pmtu_upper_bound(false, StealthMode::Salamander),
            1436
        );

        assert_eq!(effective_pmtu_upper_bound(true, StealthMode::H3), 1424);
        assert_eq!(
            effective_pmtu_upper_bound(true, StealthMode::Salamander),
            1416
        );

        // Verify RX buffer headroom invariant: PMTU upper bound + 8B salt <= endpoint max payload.
        assert!(
            usize::from(effective_pmtu_upper_bound(false, StealthMode::Salamander))
                + SALAMANDER_SALT_LEN
                <= usize::from(effective_endpoint_max_udp_payload(StealthMode::Salamander))
        );
        assert!(
            usize::from(effective_pmtu_upper_bound(true, StealthMode::Salamander))
                + SALAMANDER_SALT_LEN
                <= usize::from(effective_endpoint_max_udp_payload(StealthMode::Salamander))
        );

        let ep_h3 = build_endpoint_config(StealthMode::H3);
        let ep_sal = build_endpoint_config(StealthMode::Salamander);
        assert_eq!(ep_h3.get_max_udp_payload_size(), 1472);
        assert_eq!(ep_sal.get_max_udp_payload_size(), 1464);

        for profile in [
            QuicHy2Profile::Baseline,
            QuicHy2Profile::JitterBbr,
            QuicHy2Profile::JitterBbrFixedMtu,
            QuicHy2Profile::JitterCubic,
            QuicHy2Profile::JitterBrutal,
            QuicHy2Profile::HybridStream,
        ] {
            let _ = build_hy2_transport_config(false, None, StealthMode::Salamander, profile);
            let _ = build_hy2_transport_config(true, None, StealthMode::Salamander, profile);
        }
    }

    #[test]
    fn brutal_on_mtu_update_uses_last_now_and_ignores_stale_loss_slots() {
        let active_conns = Arc::new(AtomicUsize::new(1));
        let shared = BrutalSharedState::from_mbps(100, active_conns);
        let t0 = Instant::now();
        let mut ctrl = BrutalController::new(shared, t0, 1200);
        let rtt = Duration::from_millis(40);

        // Record heavy loss at t0 (e.g. startup burst), then advance 10s (> ACK_LOSS_SLOTS).
        ctrl.on_congestion_event(t0, t0, false, 64 * 1200);
        let t1 = t0 + Duration::from_secs(10);
        // Simulate sustained clean ACKs at t1 (32 * 1444 bytes).
        ctrl.record_ack_sample(t1, 40 * 1444, rtt, rtt);
        assert!(
            !ctrl.severe_congestion_stepdown,
            "clean ACKs at t1 must have cleared stepdown"
        );

        // MTU probe completes at t1: must use last_now (t1), NOT self.epoch (t0),
        // and must NOT resurrect stale loss from t0!
        ctrl.on_mtu_update(1444);
        assert!(!ctrl.severe_congestion_stepdown);
    }

    #[test]
    fn brutal_stepdown_requires_hold_duration_and_32_mtu_sample_and_smooth_taper() {
        let active_conns = Arc::new(AtomicUsize::new(1));
        let shared = BrutalSharedState::from_mbps(100, active_conns);
        let t0 = Instant::now();
        let mut ctrl = BrutalController::new(shared, t0, 1400);

        // Pre-RTT-sample initial window is conservatively bounded to min(bps * 10ms, 32 * mtu).
        assert_eq!(ctrl.initial_window(), 32 * 1400);
        assert_eq!(ctrl.window(), 32 * 1400);

        // Persistent congestion sets stepdown; a small ACK < 2s / < 32*mtu must NOT clear it.
        let rtt = Duration::from_millis(50);
        ctrl.on_congestion_event(t0, t0, true, 1400);
        assert!(ctrl.severe_congestion_stepdown);
        ctrl.record_ack_sample(t0 + Duration::from_millis(500), 1400, rtt, rtt);
        assert!(
            ctrl.severe_congestion_stepdown,
            "single small ACK before 2s hold and 32*mtu sample must not clear stepdown"
        );

        // Even after 3s, < 32*mtu sample bytes must NOT clear stepdown.
        let t3 = t0 + Duration::from_secs(3);
        ctrl.record_ack_sample(t3, 1400, rtt, rtt);
        assert!(
            ctrl.severe_congestion_stepdown,
            "insufficient sample bytes (< 32*mtu) must not clear stepdown"
        );

        // With >= 2s elapsed and >= 32*mtu ACKed cleanly, stepdown clears.
        ctrl.record_ack_sample(t3, 32 * 1400, rtt, rtt);
        assert!(!ctrl.severe_congestion_stepdown);

        // Smooth piecewise loss curve across 0.45..0.65 (no 4x cliff at 0.50).
        let w_44 = BrutalController::compute_window_bytes(
            12_500_000,
            Duration::from_millis(100),
            Duration::from_millis(100),
            0.44,
            false,
            1400,
        );
        let w_45 = BrutalController::compute_window_bytes(
            12_500_000,
            Duration::from_millis(100),
            Duration::from_millis(100),
            0.45,
            false,
            1400,
        );
        let w_55 = BrutalController::compute_window_bytes(
            12_500_000,
            Duration::from_millis(100),
            Duration::from_millis(100),
            0.55,
            false,
            1400,
        );
        let w_65 = BrutalController::compute_window_bytes(
            12_500_000,
            Duration::from_millis(100),
            Duration::from_millis(100),
            0.65,
            false,
            1400,
        );
        assert_eq!(w_44, 500_000);
        assert_eq!(w_45, 500_000);
        assert!(w_45 < w_55 && w_55 < w_65, "{w_45} < {w_55} < {w_65}");
        assert!((w_65 as i64 - (1_000_000.0 / 0.65) as i64).abs() <= 1);

        // Low-RTT LAN (0.54ms at 100 Mbps): BDP*4/5 = 5,400 B is NOT inflated to 10 * mtu.
        let w_lan = BrutalController::compute_window_bytes(
            12_500_000,
            Duration::from_micros(540),
            Duration::from_micros(540),
            1.0,
            false,
            1444,
        );
        assert_eq!(w_lan, 5_400);
    }

    #[test]
    fn brutal_activity_pool_ignores_idle_neighbors_shares_concurrent_bursts_and_decays() {
        let t0 = Instant::now();
        let pool = Arc::new(BrutalActivityPool::with_epoch(t0));
        let total_conns = Arc::new(AtomicUsize::new(10));

        let peers: Vec<Arc<BrutalSharedState>> = (0..10)
            .map(|_| BrutalSharedState::from_mbps_with_pool(100, total_conns.clone(), pool.clone()))
            .collect();

        // 1. 9 peers send only tiny mesh keepalive/heartbeat traffic (< 16 KiB/s), while
        //    peer 0 sends bulk payload (>= 16 KiB). Peer 0 must get the full 100 Mbps
        //    (12,500,000 B/s), NOT 100 / 10 = 10 Mbps!
        for idle_peer in &peers[1..10] {
            idle_peer.record_tx_bytes(t0, 512);
        }
        peers[0].record_tx_bytes(t0, 64 * 1024);
        assert_eq!(pool.active_senders_at(t0), 1);
        assert_eq!(peers[0].effective_bps_at(t0), 12_500_000);

        // 2. 3 more peers start simultaneous bulk transfers: storm safety immediately clamps
        //    all 4 active peers to 100 / 4 = 25 Mbps (3,125,000 B/s) each.
        for active_peer in &peers[1..4] {
            active_peer.record_tx_bytes(t0 + Duration::from_millis(50), 32 * 1024);
        }
        let t_burst = t0 + Duration::from_millis(50);
        assert_eq!(pool.active_senders_at(t_burst), 4);
        for active_peer in &peers[0..4] {
            assert_eq!(active_peer.effective_bps_at(t_burst), 3_125_000);
        }

        // 3. Peers 1..3 stop transmitting and remain silently connected (no further packets sent).
        //    After BRUTAL_ACTIVE_WINDOW (2s), peer 0 automatically reclaims the full 100 Mbps.
        let t_after_idle = t_burst + BRUTAL_ACTIVE_WINDOW + Duration::from_millis(300);
        peers[0].record_tx_bytes(t_after_idle, 64 * 1024);
        assert_eq!(pool.active_senders_at(t_after_idle), 1);
        assert_eq!(peers[0].effective_bps_at(t_after_idle), 12_500_000);
    }
}
