use std::{
    any::Any,
    collections::VecDeque,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use atomic_shim::AtomicU64;
use easytier_core::{config::MemoryTier, tunnel::TunnelError};
use parking_lot::RwLock;
use quinn::{
    AckFrequencyConfig, EndpointConfig, MtuDiscoveryConfig, TransportConfig, VarInt,
    congestion::{Controller, ControllerFactory, ControllerMetrics, CubicConfig},
};
use quinn_proto::RttEstimator;

use super::stealth_udp::{SALAMANDER_SALT_LEN, StealthMode};

pub const BYTES_PER_MEGABIT: u64 = 125_000;
pub const INITIAL_QUIC_MTU: u16 = 1200;
pub const IPV4_PMTU_UPPER_BOUND: u16 = 1444;
pub const IPV6_PMTU_UPPER_BOUND: u16 = 1424;
pub const ENDPOINT_MAX_UDP_PAYLOAD: u16 = 1472;

pub const SEND_WINDOW_BYTES: u64 =
    crate::common::memory_tier::quic_hy2_send_window_bounds(MemoryTier::default_const()).2;
pub const STREAM_RECEIVE_WINDOW_BYTES: u32 =
    crate::common::memory_tier::quic_hy2_stream_receive_window(MemoryTier::default_const());
pub const CONN_RECEIVE_WINDOW_BYTES: u32 =
    crate::common::memory_tier::quic_hy2_conn_receive_window(MemoryTier::default_const());
pub const DATAGRAM_RECV_BUFFER_BYTES: usize =
    crate::common::memory_tier::quic_hy2_datagram_recv_buffer(MemoryTier::default_const());
pub const DATAGRAM_SEND_BUFFER_BYTES: usize =
    crate::common::memory_tier::quic_hy2_datagram_send_buffer(MemoryTier::default_const());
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

/// Converts a bit-per-second rate (e.g. `et-brutal-rx-bps` peer feature) into bytes/sec.
#[inline]
pub const fn bits_per_sec_to_bytes_per_sec(bps: u64) -> u64 {
    bps / 8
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
/// Stream 0 in **bytes/sec** and tracks active bulk-sending connections) and its live
/// `BrutalController` instances.
#[derive(Debug)]
pub struct BrutalSharedState {
    local_tx_bps: AtomicU64,
    negotiated_peer_rx_bps: AtomicU64,
    active_endpoint_conns: Arc<AtomicUsize>,
    activity_lease: Option<(Arc<BrutalActivityPool>, Arc<BrutalConnSlot>)>,
    /// Packed `(sec_bucket: u32 << 32) | tx_bytes_in_sec: u32` updated atomically via CAS.
    tx_sec_state: AtomicU64,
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
            tx_sec_state: AtomicU64::new(0),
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
            tx_sec_state: AtomicU64::new(0),
        })
    }

    /// Sets the peer's advertised RX cap in **bytes/sec** (matching `AuthOutcome::peer_rx_bps`).
    pub fn set_negotiated_peer_rx_bps(&self, peer_rx_bytes_per_sec: u64) {
        self.negotiated_peer_rx_bps
            .store(peer_rx_bytes_per_sec, Ordering::Relaxed);
    }

    /// Sets the peer's advertised RX cap from a **bits/sec** value (e.g. `et-brutal-rx-bps`).
    pub fn set_negotiated_peer_rx_bits_per_sec(&self, peer_rx_bits_per_sec: u64) {
        self.set_negotiated_peer_rx_bps(bits_per_sec_to_bytes_per_sec(peer_rx_bits_per_sec));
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
            .saturating_add(1)
            .min(u32::MAX as u64);
        let add_bytes = bytes.min(u32::MAX as u64);
        let mut prev = self.tx_sec_state.load(Ordering::Relaxed);
        let total_in_sec = loop {
            let prev_sec = prev >> 32;
            if sec < prev_sec {
                return;
            }
            let prev_bytes = prev & 0xFFFF_FFFF;
            let new_bytes = if prev_sec == sec {
                prev_bytes.saturating_add(add_bytes).min(u32::MAX as u64)
            } else {
                add_bytes
            };
            let next = (sec << 32) | new_bytes;
            match self.tx_sec_state.compare_exchange_weak(
                prev,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break new_bytes,
                Err(actual) => prev = actual,
            }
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

const HY2_BBR_MAX_WINDOW_BYTES: u64 = 64 * 1024 * 1024;
const PROBE_BW_GAINS: [f64; 6] = [1.20, 0.85, 1.00, 1.00, 1.00, 1.00];
const BW_FILTER_ROUNDS: u64 = 6;
const PROBE_RTT_INTERVAL: Duration = Duration::from_secs(10);
const PROBE_RTT_DURATION: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hy2BbrMode {
    Startup,
    Drain,
    ProbeBw,
    ProbeRtt,
}

#[derive(Debug, Clone)]
pub struct Hy2BbrConfig {
    initial_window: u64,
}

impl Hy2BbrConfig {
    pub fn new(initial_window: u64) -> Self {
        Self { initial_window }
    }
}

impl ControllerFactory for Hy2BbrConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Hy2BbrController::new(self.initial_window, now, current_mtu))
    }
}

/// Round-based delivery-rate BBR controller for `quic-hy2` replacing `quinn-proto`'s built-in
/// `Bbr` (which triggers immediate `ProbeRtt` on first non-app-limited RTT, derives bandwidth
/// from single packet/ACK pairs, and exits Startup on isolated `fq_codel` packet drops).
#[derive(Debug, Clone)]
pub struct Hy2BbrController {
    init_cwnd: u64,
    current_mtu: u64,
    min_cwnd: u64,
    mode: Hy2BbrMode,
    startup_cwnd: u64,
    drain_cwnd: u64,
    startup_rounds: u64,
    bw_at_last_round: u64,
    round_wo_bw_gain: u64,
    delivered_bytes: u64,
    max_sent_pn: u64,
    max_acked_pn: u64,
    last_in_flight: u64,
    round_count: u64,
    round_start_time: Option<Instant>,
    round_start_delivered: u64,
    round_end_pn: u64,
    round_lost: u64,
    round_non_app_limited_bytes: u64,
    last_ack_time: Option<Instant>,
    bw_history: VecDeque<(u64, u64)>,
    min_rtt: Duration,
    round_min_sample_rtt: Duration,
    startup_high_rtt_acks: u32,
    probe_bw_idx: usize,
    loss_scale: f64,
    probe_rtt_last_at: Option<Instant>,
    probe_rtt_exit_at: Option<Instant>,
    pre_probe_rtt_mode: Hy2BbrMode,
}

impl Hy2BbrController {
    pub fn new(initial_window: u64, _now: Instant, current_mtu: u16) -> Self {
        let mtu = u64::from(current_mtu).max(u64::from(INITIAL_QUIC_MTU));
        let min_cwnd = 4 * mtu;
        let init_cwnd = initial_window.clamp(min_cwnd, HY2_BBR_MAX_WINDOW_BYTES);
        Self {
            init_cwnd,
            current_mtu: mtu,
            min_cwnd,
            mode: Hy2BbrMode::Startup,
            startup_cwnd: init_cwnd,
            drain_cwnd: 0,
            startup_rounds: 0,
            bw_at_last_round: 0,
            round_wo_bw_gain: 0,
            delivered_bytes: 0,
            max_sent_pn: 0,
            max_acked_pn: 0,
            last_in_flight: 0,
            round_count: 0,
            round_start_time: None,
            round_start_delivered: 0,
            round_end_pn: 0,
            round_lost: 0,
            round_non_app_limited_bytes: 0,
            last_ack_time: None,
            bw_history: VecDeque::with_capacity(BW_FILTER_ROUNDS as usize + 1),
            min_rtt: Duration::ZERO,
            round_min_sample_rtt: Duration::MAX,
            startup_high_rtt_acks: 0,
            probe_bw_idx: 0,
            loss_scale: 1.0,
            probe_rtt_last_at: None,
            probe_rtt_exit_at: None,
            pre_probe_rtt_mode: Hy2BbrMode::ProbeBw,
        }
    }

    #[inline]
    fn max_bw(&self) -> u64 {
        self.bw_history.iter().map(|(_, bw)| *bw).max().unwrap_or(0)
    }

    #[inline]
    fn bdp_bytes(&self) -> u64 {
        let bw = self.max_bw();
        if bw == 0 {
            return 0;
        }
        let rtt = self.min_rtt.max(Duration::from_millis(1));
        ((bw as u128).saturating_mul(rtt.as_nanos()) / 1_000_000_000u128) as u64
    }

    #[inline]
    fn target_window_for_mode(&self) -> u64 {
        let bdp = self.bdp_bytes();
        if bdp == 0 {
            return self.init_cwnd;
        }
        match self.mode {
            Hy2BbrMode::Startup => self.startup_cwnd,
            Hy2BbrMode::Drain => bdp,
            Hy2BbrMode::ProbeBw => {
                (bdp as f64 * PROBE_BW_GAINS[self.probe_bw_idx] * self.loss_scale) as u64
            }
            Hy2BbrMode::ProbeRtt => (bdp as f64 * 0.75) as u64,
        }
    }

    fn on_ack_sample(
        &mut self,
        now: Instant,
        bytes: u64,
        app_limited: bool,
        sample_rtt: Duration,
        min_rtt: Duration,
    ) {
        self.delivered_bytes = self.delivered_bytes.saturating_add(bytes);
        if !app_limited {
            self.round_non_app_limited_bytes =
                self.round_non_app_limited_bytes.saturating_add(bytes);
        }
        if !sample_rtt.is_zero() {
            self.round_min_sample_rtt = self.round_min_sample_rtt.min(sample_rtt);
            if self.mode == Hy2BbrMode::Startup && !self.min_rtt.is_zero() {
                if sample_rtt > self.min_rtt + Duration::from_millis(25) {
                    self.startup_high_rtt_acks = self.startup_high_rtt_acks.saturating_add(1);
                } else if sample_rtt <= self.min_rtt + Duration::from_millis(20) {
                    self.startup_high_rtt_acks = self.startup_high_rtt_acks.saturating_sub(1);
                }
            }
        }
        match self.mode {
            Hy2BbrMode::Startup => {
                if self.round_wo_bw_gain == 0
                    && self.startup_high_rtt_acks < 8
                    && (!app_limited || self.last_in_flight >= self.startup_cwnd / 2)
                {
                    let growth = if self.startup_cwnd >= self.init_cwnd.saturating_mul(4) {
                        bytes.saturating_mul(2) / 5
                    } else {
                        bytes.saturating_mul(3) / 4
                    };
                    self.startup_cwnd = self
                        .startup_cwnd
                        .saturating_add(growth)
                        .min(HY2_BBR_MAX_WINDOW_BYTES);
                }
            }
            Hy2BbrMode::Drain => {
                let target = self.bdp_bytes().max(self.min_cwnd);
                self.drain_cwnd = self.drain_cwnd.saturating_sub(bytes / 2).max(target);
            }
            Hy2BbrMode::ProbeBw | Hy2BbrMode::ProbeRtt => {
                if self.drain_cwnd > 0 {
                    let target = self.target_window_for_mode().max(self.min_cwnd);
                    if self.drain_cwnd > target {
                        self.drain_cwnd = self.drain_cwnd.saturating_sub(bytes / 2).max(target);
                    } else {
                        self.drain_cwnd = 0;
                    }
                }
            }
        }
        self.last_ack_time = Some(now);
        self.probe_rtt_last_at.get_or_insert(now);
        if !min_rtt.is_zero() && (self.min_rtt.is_zero() || min_rtt < self.min_rtt) {
            self.min_rtt = min_rtt;
        }
    }
}

impl Controller for Hy2BbrController {
    fn on_sent(&mut self, now: Instant, _bytes: u64, last_packet_number: u64) {
        self.max_sent_pn = self.max_sent_pn.max(last_packet_number);
        let idle_gap = self
            .min_rtt
            .max(Duration::from_millis(50))
            .saturating_mul(2);
        let is_idle_restart = self.last_in_flight == 0
            && self
                .last_ack_time
                .is_some_and(|t| now.saturating_duration_since(t) > idle_gap);
        if self.round_start_time.is_none() || is_idle_restart {
            self.round_start_time = Some(now);
            self.round_end_pn = last_packet_number;
            self.round_start_delivered = self.delivered_bytes;
            self.round_lost = 0;
            self.round_non_app_limited_bytes = 0;
            self.round_min_sample_rtt = Duration::MAX;
            if is_idle_restart && self.mode == Hy2BbrMode::Startup {
                self.round_wo_bw_gain = 0;
                self.startup_rounds = 0;
                self.bw_at_last_round = 0;
                self.startup_high_rtt_acks = 0;
                self.probe_rtt_last_at = Some(now);
            }
        }
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.on_ack_sample(
            now,
            bytes,
            app_limited,
            now.saturating_duration_since(sent),
            rtt.min(),
        );
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        self.last_in_flight = in_flight;
        if let Some(pn) = largest_packet_num_acked {
            self.max_acked_pn = self.max_acked_pn.max(pn);
        }

        let min_round_dt = self.min_rtt.max(Duration::from_millis(20));
        let round_delivered = self
            .delivered_bytes
            .saturating_sub(self.round_start_delivered);
        if let Some(start) = self.round_start_time
            && now.saturating_duration_since(start) >= min_round_dt
            && self.max_acked_pn >= self.round_end_pn
            && round_delivered > 0
        {
            let prev_max_bw = self.max_bw();
            let dt_ns = now.saturating_duration_since(start).as_nanos().max(1);
            let sample_bw =
                ((round_delivered as u128).saturating_mul(1_000_000_000) / dt_ns) as u64;
            if self.round_non_app_limited_bytes > 0
                || (sample_bw > prev_max_bw && round_delivered >= self.init_cwnd / 2)
            {
                self.bw_history.push_back((self.round_count, sample_bw));
                while let Some((r, _)) = self.bw_history.front() {
                    if self.round_count.saturating_sub(*r) > BW_FILTER_ROUNDS {
                        self.bw_history.pop_front();
                    } else {
                        break;
                    }
                }
            }

            match self.mode {
                Hy2BbrMode::Startup => {
                    if round_delivered >= self.init_cwnd {
                        let has_meaningful_bw_sample = self.round_non_app_limited_bytes > 0
                            || !app_limited
                            || round_delivered >= self.init_cwnd.saturating_mul(4);
                        if sample_bw >= self.bw_at_last_round.saturating_mul(5) / 4 {
                            self.bw_at_last_round = sample_bw;
                            self.round_wo_bw_gain = 0;
                        } else if has_meaningful_bw_sample
                            && round_delivered >= self.init_cwnd.saturating_mul(2)
                            && sample_bw > 0
                        {
                            self.round_wo_bw_gain += 1;
                        }
                        let bdp = self.bdp_bytes();
                        if self.round_wo_bw_gain == 1 && bdp >= self.init_cwnd.saturating_mul(2) {
                            self.startup_cwnd = self
                                .startup_cwnd
                                .min((bdp.saturating_mul(5) / 4).max(self.init_cwnd));
                        }
                        let standing_queue_inflated = self.startup_rounds >= 3
                            && round_delivered >= self.init_cwnd.saturating_mul(2)
                            && bdp >= self.init_cwnd.saturating_mul(2)
                            && !self.min_rtt.is_zero()
                            && (self.startup_high_rtt_acks >= 16
                                || (self.round_min_sample_rtt != Duration::MAX
                                    && self.round_min_sample_rtt
                                        > self.min_rtt + Duration::from_millis(25)));
                        if self.round_wo_bw_gain >= 2
                            || (self.startup_rounds >= 3
                                && round_delivered >= self.init_cwnd.saturating_mul(2)
                                && self.round_lost > round_delivered / 4)
                            || standing_queue_inflated
                        {
                            self.mode = Hy2BbrMode::Drain;
                            self.startup_high_rtt_acks = 0;
                            self.probe_rtt_last_at = Some(now);
                            self.drain_cwnd = in_flight
                                .saturating_add(self.current_mtu.saturating_mul(2))
                                .max(bdp)
                                .max(self.min_cwnd);
                        }
                        self.startup_rounds += 1;
                    }
                }
                Hy2BbrMode::Drain => {
                    let bdp = self.bdp_bytes();
                    if bdp > 0
                        && self.drain_cwnd <= bdp.max(self.min_cwnd)
                        && in_flight <= bdp.saturating_mul(11) / 10
                    {
                        self.mode = Hy2BbrMode::ProbeBw;
                        self.startup_high_rtt_acks = 0;
                        self.probe_rtt_last_at = Some(now);
                        self.probe_bw_idx = 0;
                        self.drain_cwnd = 0;
                    }
                }
                Hy2BbrMode::ProbeBw => {
                    if self.round_lost > round_delivered / 8 {
                        self.loss_scale = (self.loss_scale * 0.85).max(0.65);
                        self.probe_bw_idx = 1;
                    } else {
                        self.loss_scale = (self.loss_scale + 0.05).min(1.0);
                        let bw_expanded = prev_max_bw > 0
                            && sample_bw >= prev_max_bw.saturating_mul(108) / 100
                            && self.round_lost <= round_delivered / 16
                            && (self.min_rtt.is_zero()
                                || self.round_min_sample_rtt == Duration::MAX
                                || self.round_min_sample_rtt
                                    <= self.min_rtt + Duration::from_millis(25));
                        if self.probe_bw_idx == 0 && bw_expanded {
                            self.probe_bw_idx = 0;
                        } else {
                            self.probe_bw_idx = (self.probe_bw_idx + 1) % PROBE_BW_GAINS.len();
                        }
                    }
                    let target = self.target_window_for_mode().max(self.min_cwnd);
                    if in_flight > target {
                        self.drain_cwnd = in_flight
                            .saturating_add(self.current_mtu.saturating_mul(2))
                            .max(target);
                    } else {
                        self.drain_cwnd = 0;
                    }
                }
                Hy2BbrMode::ProbeRtt => {}
            }

            self.round_count += 1;
            self.round_start_time = Some(now);
            self.round_end_pn = self.max_sent_pn;
            self.round_start_delivered = self.delivered_bytes;
            self.round_lost = 0;
            self.round_non_app_limited_bytes = 0;
            self.round_min_sample_rtt = Duration::MAX;
        }

        let bdp = self.bdp_bytes();
        if self.mode == Hy2BbrMode::Drain && bdp > 0 && in_flight <= bdp {
            self.mode = Hy2BbrMode::ProbeBw;
            self.startup_high_rtt_acks = 0;
            self.probe_rtt_last_at = Some(now);
            self.probe_bw_idx = 0;
            self.drain_cwnd = 0;
        }
        if !app_limited
            && self.mode != Hy2BbrMode::ProbeRtt
            && self
                .probe_rtt_last_at
                .is_some_and(|t| now.saturating_duration_since(t) >= PROBE_RTT_INTERVAL)
        {
            self.pre_probe_rtt_mode = self.mode;
            self.mode = Hy2BbrMode::ProbeRtt;
            self.startup_high_rtt_acks = 0;
            self.probe_rtt_exit_at = Some(now + PROBE_RTT_DURATION);
            self.probe_rtt_last_at = Some(now);
            let target = self.target_window_for_mode().max(self.min_cwnd);
            self.drain_cwnd = in_flight
                .saturating_add(self.current_mtu.saturating_mul(2))
                .max(target);
        }
        if self.mode == Hy2BbrMode::ProbeRtt
            && self.probe_rtt_exit_at.is_some_and(|exit| now >= exit)
        {
            self.mode = if self.pre_probe_rtt_mode == Hy2BbrMode::ProbeRtt {
                Hy2BbrMode::ProbeBw
            } else {
                self.pre_probe_rtt_mode
            };
            self.startup_high_rtt_acks = 0;
            self.probe_rtt_exit_at = None;
            self.probe_rtt_last_at = Some(now);
            self.drain_cwnd = 0;
        }
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        _is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.round_lost = self.round_lost.saturating_add(lost_bytes);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.current_mtu = u64::from(new_mtu).max(u64::from(INITIAL_QUIC_MTU));
        self.min_cwnd = 4 * self.current_mtu;
    }

    fn window(&self) -> u64 {
        match self.mode {
            Hy2BbrMode::Startup => self
                .startup_cwnd
                .clamp(self.min_cwnd, HY2_BBR_MAX_WINDOW_BYTES),
            Hy2BbrMode::Drain => self
                .drain_cwnd
                .max(self.bdp_bytes())
                .clamp(self.min_cwnd, HY2_BBR_MAX_WINDOW_BYTES),
            Hy2BbrMode::ProbeBw | Hy2BbrMode::ProbeRtt => self
                .target_window_for_mode()
                .max(self.drain_cwnd)
                .clamp(self.min_cwnd, HY2_BBR_MAX_WINDOW_BYTES),
        }
    }

    #[allow(clippy::field_reassign_with_default)]
    fn metrics(&self) -> ControllerMetrics {
        let mut m = ControllerMetrics::default();
        m.congestion_window = self.window();
        let bw = self.max_bw();
        m.pacing_rate = (bw > 0).then(|| bw.saturating_mul(8));
        m
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.init_cwnd
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Builds a tuned `quinn::TransportConfig` for `quic-hy2` according to [`QuicHy2Profile`]
/// using the detected host [`MemoryTier`].
pub fn build_hy2_transport_config(
    is_ipv6: bool,
    brutal_state: Option<Arc<BrutalSharedState>>,
    stealth_mode: StealthMode,
    profile: QuicHy2Profile,
) -> Arc<TransportConfig> {
    build_hy2_transport_config_with_tier(
        is_ipv6,
        brutal_state,
        stealth_mode,
        profile,
        crate::common::memory_tier::host_memory_tier(),
    )
}

/// Builds a tuned `quinn::TransportConfig` for `quic-hy2` according to [`QuicHy2Profile`]
/// and an explicit [`MemoryTier`].
pub fn build_hy2_transport_config_with_tier(
    is_ipv6: bool,
    brutal_state: Option<Arc<BrutalSharedState>>,
    stealth_mode: StealthMode,
    profile: QuicHy2Profile,
    tier: MemoryTier,
) -> Arc<TransportConfig> {
    let mut cfg = TransportConfig::default();

    let upper_bound = effective_pmtu_upper_bound(is_ipv6, stealth_mode);
    debug_assert!(
        usize::from(upper_bound) + usize::from(stealth_overhead_bytes(stealth_mode))
            <= usize::from(effective_endpoint_max_udp_payload(stealth_mode))
    );

    let mut mtud = MtuDiscoveryConfig::default();
    mtud.upper_bound(upper_bound);

    let (_, _, max_send_window) = crate::common::memory_tier::quic_hy2_send_window_bounds(tier);
    cfg.max_concurrent_bidi_streams(VarInt::from_u32(32))
        .max_concurrent_uni_streams(VarInt::from_u32(32))
        .send_window(max_send_window)
        .stream_receive_window(VarInt::from_u32(
            crate::common::memory_tier::quic_hy2_stream_receive_window(tier),
        ))
        .receive_window(VarInt::from_u32(
            crate::common::memory_tier::quic_hy2_conn_receive_window(tier),
        ))
        .datagram_receive_buffer_size(Some(
            crate::common::memory_tier::quic_hy2_datagram_recv_buffer(tier),
        ))
        .datagram_send_buffer_size(crate::common::memory_tier::quic_hy2_datagram_send_buffer(
            tier,
        ))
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
                .ack_eliciting_threshold(VarInt::from_u32(1))
                .max_ack_delay(Some(Duration::from_millis(10)))
                .reordering_threshold(VarInt::from_u32(3));
            mtud.black_hole_cooldown(Duration::from_secs(30));
            cfg.packet_threshold(6)
                .time_threshold(1.25)
                .ack_frequency_config(Some(ack_freq))
                .initial_mtu(upper_bound)
                .min_mtu(upper_bound)
                .mtu_discovery_config(Some(mtud));
        }
        QuicHy2Profile::HybridStream => {
            // Reliable 8-shard QUIC streams carry TUN TCP (`protocol == 6`) and `L4MuxTcp`
            // (and `Ping`/`Pong` when `hybrid-stream` is selected). Use the same jitter-tolerant
            // recovery thresholds (`packet_threshold = 6`, `time_threshold = 1.25`,
            // `reordering_threshold = 3`) and delayed ACK (`ack_eliciting_threshold = 1`) as
            // `JitterBbr` so `fq_codel` queueing jitter does not trigger spurious
            // `in_recovery()` Startup exit in `Bbr` while still recovering promptly under loss.
            let mut ack_freq = AckFrequencyConfig::default();
            ack_freq
                .ack_eliciting_threshold(VarInt::from_u32(1))
                .max_ack_delay(Some(Duration::from_millis(10)))
                .reordering_threshold(VarInt::from_u32(3));
            mtud.black_hole_cooldown(Duration::from_secs(30));
            cfg.packet_threshold(6)
                .time_threshold(1.25)
                .ack_frequency_config(Some(ack_freq))
                .initial_mtu(INITIAL_QUIC_MTU)
                .min_mtu(INITIAL_QUIC_MTU)
                .mtu_discovery_config(Some(mtud));
        }
        QuicHy2Profile::JitterBbr | QuicHy2Profile::JitterCubic | QuicHy2Profile::JitterBrutal => {
            // Default profile shards `L4MuxTcp` and TUN TCP (`FlowKey.protocol == 6`) across 8
            // `HybridShard` uni-streams while carrying lossy UDP/ICMP/`L4MuxUdp` and `Ping`/`Pong`
            // on `QUIC DATAGRAM` alongside Stream 0 control frames: tolerate mild ECMP/Wi-Fi
            // packet reordering (`6` packets / `1.25 * RTT`) without paralyzing reliable-stream
            // fast retransmit.
            let mut ack_freq = AckFrequencyConfig::default();
            ack_freq
                .ack_eliciting_threshold(VarInt::from_u32(1))
                .max_ack_delay(Some(Duration::from_millis(10)))
                .reordering_threshold(VarInt::from_u32(3));
            mtud.black_hole_cooldown(Duration::from_secs(30));
            cfg.packet_threshold(6)
                .time_threshold(1.25)
                .ack_frequency_config(Some(ack_freq))
                .initial_mtu(INITIAL_QUIC_MTU)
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
                cfg.congestion_controller_factory(Arc::new(Hy2BbrConfig::new(
                    32 * u64::from(IPV4_PMTU_UPPER_BOUND),
                )));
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

    #[test]
    fn brutal_tx_rollover_is_atomic_and_rx_bits_conversion_matches_bytes_per_sec() {
        let t0 = Instant::now();
        let pool = Arc::new(BrutalActivityPool::with_epoch(t0));
        let total_conns = Arc::new(AtomicUsize::new(1));
        let shared = BrutalSharedState::from_mbps_with_pool(100, total_conns, pool);

        assert_eq!(bits_per_sec_to_bytes_per_sec(80_000_000), 10_000_000);
        shared.set_negotiated_peer_rx_bits_per_sec(32_000_000); // 32 Mbps = 4,000,000 B/s
        assert_eq!(shared.effective_bps_at(t0), 4_000_000);

        // Concurrent updates within the same second accumulate, and rollover resets cleanly.
        shared.record_tx_bytes(t0, 20_000);
        shared.record_tx_bytes(t0, 20_000);
        assert_eq!(
            shared.tx_sec_state.load(Ordering::Relaxed) & 0xFFFF_FFFF,
            40_000
        );

        let t1 = t0 + Duration::from_secs(1);
        shared.record_tx_bytes(t1, 1_500);
        assert_eq!(
            shared.tx_sec_state.load(Ordering::Relaxed) & 0xFFFF_FFFF,
            1_500
        );
        // Stale timestamp from an earlier second must not clobber the newer bucket.
        shared.record_tx_bytes(t0, 500);
        assert_eq!(
            shared.tx_sec_state.load(Ordering::Relaxed) & 0xFFFF_FFFF,
            1_500
        );
    }

    #[test]
    fn hy2_bbr_skips_immediate_probe_rtt_after_app_limited_pings() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, INITIAL_QUIC_MTU);
        let rtt = Duration::from_millis(150);

        // Initial app-limited pings must seed probe_rtt_last_at without triggering ProbeRtt
        // on the very first non-app-limited RTT.
        for i in 1..=3u64 {
            let t_sent = t0 + Duration::from_millis((i - 1) * 200);
            let t_ack = t_sent + rtt;
            ctrl.on_sent(t_sent, 64, i);
            ctrl.on_ack_sample(t_ack, 64, true, rtt, rtt);
            ctrl.on_end_acks(t_ack, 0, true, Some(i));
        }

        let t_burst = t0 + Duration::from_millis(600);
        ctrl.on_sent(t_burst, 1444, 4);
        ctrl.on_ack_sample(t_burst + rtt, 1444, false, rtt, rtt);
        ctrl.on_end_acks(t_burst + rtt, 10_000, false, Some(4));
        assert_eq!(ctrl.mode, Hy2BbrMode::Startup);
        assert!(ctrl.window() >= init_cwnd);

        // After PROBE_RTT_INTERVAL (10s) of non-app-limited traffic, ProbeRtt engages for 150ms.
        let t_probe = t0 + PROBE_RTT_INTERVAL + Duration::from_secs(1);
        ctrl.on_end_acks(t_probe, 10_000, false, None);
        assert_eq!(ctrl.mode, Hy2BbrMode::ProbeRtt);
        ctrl.on_end_acks(t_probe + PROBE_RTT_DURATION, 10_000, false, None);
        assert_eq!(ctrl.mode, Hy2BbrMode::Startup);
    }

    #[test]
    fn hy2_bbr_round_bandwidth_tracks_true_delivery_rate() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let rtt = Duration::from_millis(150);

        ctrl.on_sent(t0, 1444, 10);
        // Small bypass datagram sent mid-round must not corrupt round delivery-rate sampling.
        ctrl.on_sent(t0 + Duration::from_millis(10), 64, 11);

        let t_end = t0 + rtt;
        ctrl.on_ack_sample(t_end, 375_000, false, rtt, rtt);
        ctrl.on_end_acks(t_end, 100_000, false, Some(10));

        assert_eq!(ctrl.max_bw(), 2_500_000);
        assert_eq!(ctrl.bdp_bytes(), 375_000);
        assert_eq!(ctrl.metrics().pacing_rate, Some(20_000_000));
    }

    #[test]
    fn hy2_bbr_startup_survives_isolated_fq_codel_drop() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let rtt = Duration::from_millis(150);

        // 3 rounds with >1.25x BW growth and an isolated 1-packet drop (<= round_delivered / 4):
        // Startup must remain active and keep growing startup_cwnd.
        let round_deliveries = [90_000u64, 200_000, 375_000];
        let mut now = t0;
        let mut pn = 1u64;
        for (round_idx, delivered) in round_deliveries.into_iter().enumerate() {
            pn += 10;
            ctrl.on_sent(now, delivered, pn);
            now += rtt;
            ctrl.on_ack_sample(now, delivered, false, rtt, rtt);
            if round_idx == 2 {
                ctrl.on_congestion_event(now, now - rtt, false, 1444);
            }
            ctrl.on_end_acks(now, delivered / 2, false, Some(pn));
            assert_eq!(ctrl.mode, Hy2BbrMode::Startup);
        }
        assert!(ctrl.startup_cwnd > init_cwnd);
    }

    #[test]
    fn hy2_bbr_probe_bw_bounds_bdp_and_scales_down_on_sustained_loss() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let rtt = Duration::from_millis(150);
        let mut now = t0;
        let mut pn = 0u64;

        // 3 flat-BW rounds at 20 Mbps (375 KiB/round) exit Startup -> Drain -> ProbeBw.
        for _ in 0..3 {
            pn += 20;
            ctrl.on_sent(now, 375_000, pn);
            now += rtt;
            ctrl.on_ack_sample(now, 375_000, false, rtt, rtt);
            ctrl.on_end_acks(now, 300_000, false, Some(pn));
        }
        assert_eq!(ctrl.mode, Hy2BbrMode::ProbeBw);

        let bdp = ctrl.bdp_bytes();
        assert_eq!(bdp, 375_000);
        let min_probe_w = (bdp as f64 * 0.85) as u64;
        let max_probe_w = (bdp as f64 * 1.20) as u64;
        for _ in 0..PROBE_BW_GAINS.len() {
            let w = ctrl.window();
            assert!(
                (min_probe_w..=max_probe_w).contains(&w),
                "ProbeBw window {w} outside [{min_probe_w}, {max_probe_w}]"
            );
            pn += 20;
            ctrl.on_sent(now, 375_000, pn);
            now += rtt;
            ctrl.on_ack_sample(now, 375_000, false, rtt, rtt);
            ctrl.on_end_acks(now, 300_000, false, Some(pn));
        }

        // Sustained >12.5% round loss scales ProbeBw down cleanly.
        pn += 20;
        ctrl.on_sent(now, 375_000, pn);
        now += rtt;
        ctrl.on_congestion_event(now, now - rtt, false, 60_000);
        ctrl.on_ack_sample(now, 375_000, false, rtt, rtt);
        ctrl.on_end_acks(now, 300_000, false, Some(pn));
        assert!((ctrl.loss_scale - 0.85).abs() < 1e-9);
        assert_eq!(ctrl.probe_bw_idx, 1);
        assert_eq!(
            ctrl.window(),
            300_000 + 2 * u64::from(IPV4_PMTU_UPPER_BOUND)
        );
        ctrl.on_ack_sample(now + Duration::from_millis(20), 64_000, false, rtt, rtt);
        assert_eq!(ctrl.window(), (375_000.0 * 0.85 * 0.85) as u64);
    }

    #[test]
    fn hy2_bbr_smooth_drain_never_drops_window_below_in_flight() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let rtt = Duration::from_millis(150);
        let mut now = t0;
        let mut pn = 0u64;

        // 3 flat-BW rounds at 20 Mbps (375 KiB/round) with 900 KiB overshoot in flight
        // transition Startup -> Drain with drain_cwnd >= in_flight + 2 * mtu (no blackout cliff).
        let mut in_flight = 900_000u64;
        for _ in 0..3 {
            pn += 20;
            ctrl.on_sent(now, 375_000, pn);
            now += rtt;
            ctrl.on_ack_sample(now, 375_000, false, rtt, rtt);
            ctrl.on_end_acks(now, in_flight, false, Some(pn));
        }
        assert_eq!(ctrl.mode, Hy2BbrMode::Drain);
        assert_eq!(
            ctrl.window(),
            in_flight + 2 * u64::from(IPV4_PMTU_UPPER_BOUND)
        );
        assert_eq!(ctrl.bdp_bytes(), 375_000);

        // Each ACK reduces in_flight by `bytes` while drain_cwnd steps down by `bytes / 2`,
        // keeping window() > in_flight so QUIC DATAGRAM probes never black out.
        while in_flight > 375_000 {
            let acked = 60_000u64.min(in_flight - 375_000);
            in_flight -= acked;
            now += Duration::from_millis(20);
            ctrl.on_ack_sample(now, acked, false, rtt, rtt);
            assert!(
                ctrl.window() > in_flight,
                "Drain window {} did not retain headroom above in_flight {}",
                ctrl.window(),
                in_flight
            );
            assert!(ctrl.window() >= 375_000);
        }

        ctrl.on_end_acks(now, in_flight, false, Some(pn));
        assert_eq!(ctrl.mode, Hy2BbrMode::ProbeBw);
        assert_eq!(ctrl.drain_cwnd, 0);
    }

    #[test]
    fn hy2_bbr_standing_queue_exits_startup_above_25ms_with_hysteresis_and_mid_round_freeze() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let min_rtt = Duration::from_millis(150);
        let mut now = t0;
        let mut pn = 0u64;

        // First 3 Startup rounds with growing BW and sample_rtt = min_rtt + 25 ms (<= 25 ms)
        // must remain in Startup.
        for delivered in [100_000u64, 200_000, 375_000] {
            pn += 20;
            ctrl.on_sent(now, delivered, pn);
            now += min_rtt;
            ctrl.on_ack_sample(
                now,
                delivered,
                false,
                min_rtt + Duration::from_millis(25),
                min_rtt,
            );
            ctrl.on_end_acks(now, delivered, false, Some(pn));
            assert_eq!(ctrl.mode, Hy2BbrMode::Startup);
        }

        // Round 3 starts with an unqueued packet (min_rtt + 2 ms) keeping round_min_sample_rtt
        // low, then hits 8+ high-RTT ACKs (> 25 ms) which freezes startup_cwnd mid-round, decays
        // by only -1 on a <= 20 ms ACK, and exits Startup -> Drain at >= 16 ACKs.
        let in_flight = 500_000u64;
        pn += 20;
        ctrl.on_sent(now, 500_000, pn);
        now += min_rtt;
        ctrl.on_ack_sample(
            now,
            20_000,
            false,
            min_rtt + Duration::from_millis(2),
            min_rtt,
        );
        for _ in 0..8 {
            ctrl.on_ack_sample(
                now,
                20_000,
                false,
                min_rtt + Duration::from_millis(26),
                min_rtt,
            );
        }
        assert_eq!(ctrl.startup_high_rtt_acks, 8);
        let frozen_cwnd = ctrl.startup_cwnd;
        ctrl.on_ack_sample(
            now,
            20_000,
            false,
            min_rtt + Duration::from_millis(26),
            min_rtt,
        );
        assert_eq!(ctrl.startup_cwnd, frozen_cwnd);
        assert_eq!(ctrl.startup_high_rtt_acks, 9);

        ctrl.on_ack_sample(
            now,
            10_000,
            false,
            min_rtt + Duration::from_millis(20),
            min_rtt,
        );
        assert_eq!(ctrl.startup_high_rtt_acks, 8);
        for _ in 0..8 {
            ctrl.on_ack_sample(
                now,
                20_000,
                false,
                min_rtt + Duration::from_millis(26),
                min_rtt,
            );
        }
        assert_eq!(ctrl.startup_high_rtt_acks, 16);
        ctrl.on_end_acks(now, in_flight, false, Some(pn));
        assert_eq!(ctrl.mode, Hy2BbrMode::Drain);
        assert_eq!(ctrl.startup_high_rtt_acks, 0);
        assert_eq!(
            ctrl.window(),
            in_flight + 2 * u64::from(IPV4_PMTU_UPPER_BOUND)
        );
    }

    #[test]
    fn hy2_bbr_startup_tapers_growth_at_four_x_init_cwnd() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let rtt = Duration::from_millis(150);

        // Below 4 * init_cwnd: grows by 0.75 * bytes (1.75x/RTT).
        ctrl.on_ack_sample(t0 + rtt, 10_000, false, rtt, rtt);
        assert_eq!(ctrl.startup_cwnd, init_cwnd + 7_500);

        // At or above 4 * init_cwnd: tapers growth to 0.40 * bytes (1.40x/RTT).
        let four_x = init_cwnd * 4;
        ctrl.startup_cwnd = four_x;
        ctrl.on_ack_sample(t0 + rtt * 2, 10_000, false, rtt, rtt);
        assert_eq!(ctrl.startup_cwnd, four_x + 4_000);
    }

    #[test]
    fn hy2_bbr_startup_ignores_ping_rounds_and_does_not_freeze_on_single_flat_round() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let rtt = Duration::from_millis(150);
        let mut now = t0;
        let mut pn = 0u64;

        // 1. Small app-limited ping rounds must neither pollute bw_history nor advance startup_rounds.
        for _ in 0..5 {
            pn += 1;
            ctrl.on_sent(now, 128, pn);
            now += rtt;
            ctrl.on_ack_sample(now, 128, true, rtt, rtt);
            ctrl.on_end_acks(now, 0, true, Some(pn));
        }
        assert_eq!(ctrl.max_bw(), 0);
        assert_eq!(ctrl.startup_rounds, 0);
        assert_eq!(ctrl.round_wo_bw_gain, 0);
        assert_eq!(ctrl.mode, Hy2BbrMode::Startup);

        // 2. Round 0 (non-app-limited) sets initial bw_at_last_round.
        pn += 20;
        ctrl.on_sent(now, 100_000, pn);
        now += rtt;
        ctrl.on_ack_sample(now, 100_000, false, rtt, rtt);
        ctrl.on_end_acks(now, 100_000, false, Some(pn));
        assert_eq!(ctrl.startup_rounds, 1);
        assert_eq!(ctrl.round_wo_bw_gain, 0);

        // 3. An app-limited inner-TCP slow-start round < 4 * init_cwnd must NOT increment round_wo_bw_gain.
        pn += 20;
        ctrl.on_sent(now, 100_000, pn);
        now += rtt;
        ctrl.on_ack_sample(now, 100_000, true, rtt, rtt);
        ctrl.on_end_acks(now, 50_000, true, Some(pn));
        assert_eq!(ctrl.round_wo_bw_gain, 0);
        assert_eq!(ctrl.mode, Hy2BbrMode::Startup);

        // 4. A single flat non-app-limited round increments round_wo_bw_gain to 1 and bounds
        //    startup_cwnd to 1.25 * BDP; the following growth round resets round_wo_bw_gain
        //    to 0 and resumes Startup cwnd growth.
        pn += 20;
        ctrl.on_sent(now, 100_000, pn);
        now += rtt;
        ctrl.on_ack_sample(now, 100_000, false, rtt, rtt);
        ctrl.on_end_acks(now, 100_000, false, Some(pn));
        assert_eq!(ctrl.round_wo_bw_gain, 1);
        assert_eq!(ctrl.mode, Hy2BbrMode::Startup);
        let expected_cap = (ctrl.bdp_bytes().saturating_mul(5) / 4).max(init_cwnd);
        assert_eq!(ctrl.startup_cwnd, expected_cap);
        assert!((124_990..=125_000).contains(&ctrl.startup_cwnd));

        let cwnd_before = ctrl.startup_cwnd;
        pn += 20;
        ctrl.on_sent(now, 200_000, pn);
        now += rtt;
        ctrl.on_ack_sample(now, 200_000, false, rtt, rtt);
        assert_eq!(ctrl.startup_cwnd, cwnd_before);
        ctrl.on_end_acks(now, 150_000, false, Some(pn));
        assert_eq!(ctrl.round_wo_bw_gain, 0);
        assert_eq!(ctrl.mode, Hy2BbrMode::Startup);

        pn += 20;
        ctrl.on_sent(now, 250_000, pn);
        now += rtt;
        ctrl.on_ack_sample(now, 250_000, false, rtt, rtt);
        assert!(ctrl.startup_cwnd > cwnd_before);
    }

    #[test]
    fn hy2_bbr_probe_bw_scales_up_promptly_when_bottleneck_lifts() {
        let t0 = Instant::now();
        let init_cwnd = 32 * u64::from(IPV4_PMTU_UPPER_BOUND);
        let mut ctrl = Hy2BbrController::new(init_cwnd, t0, IPV4_PMTU_UPPER_BOUND);
        let rtt = Duration::from_millis(150);
        let mut now = t0;
        let mut pn = 0u64;

        // 1. Settle into ProbeBw at 20 Mbps (375 KiB / 150 ms).
        for _ in 0..3 {
            pn += 20;
            ctrl.on_sent(now, 375_000, pn);
            now += rtt;
            ctrl.on_ack_sample(now, 375_000, false, rtt, rtt);
            ctrl.on_end_acks(now, 300_000, false, Some(pn));
        }
        assert_eq!(ctrl.mode, Hy2BbrMode::ProbeBw);
        assert_eq!(ctrl.probe_bw_idx, 0);

        // 2. Under a steady 20 Mbps bottleneck, ProbeBw cycles through [1.20, 0.85, 1.00...].
        let mut seen_indices = Vec::new();
        for _ in 0..PROBE_BW_GAINS.len() {
            seen_indices.push(ctrl.probe_bw_idx);
            pn += 20;
            ctrl.on_sent(now, 375_000, pn);
            now += rtt;
            ctrl.on_ack_sample(now, 375_000, false, rtt, rtt);
            ctrl.on_end_acks(now, 300_000, false, Some(pn));
        }
        assert_eq!(seen_indices, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(ctrl.probe_bw_idx, 0);

        // 3. Bottleneck lifts: sustained >= 8% BW growth with low queue keeps probe_bw_idx == 0
        //    so bandwidth ramps promptly without waiting for a 6-round cycle per +20% step.
        for delivered in [450_000u64, 540_000] {
            pn += 20;
            ctrl.on_sent(now, delivered, pn);
            now += rtt;
            ctrl.on_ack_sample(now, delivered, false, rtt + Duration::from_millis(5), rtt);
            ctrl.on_end_acks(now, delivered / 2, false, Some(pn));
            assert_eq!(ctrl.probe_bw_idx, 0);
            assert_eq!(ctrl.window(), (ctrl.bdp_bytes() as f64 * 1.20) as u64);
        }

        // 4. Once queue builds (> min_rtt + 25 ms), ProbeUp stops holding idx 0 and drains.
        pn += 20;
        ctrl.on_sent(now, 648_000, pn);
        now += rtt;
        ctrl.on_ack_sample(now, 648_000, false, rtt + Duration::from_millis(30), rtt);
        ctrl.on_end_acks(now, 400_000, false, Some(pn));
        assert_eq!(ctrl.probe_bw_idx, 1);
    }
}
