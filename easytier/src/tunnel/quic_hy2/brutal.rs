use std::{
    any::Any,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use atomic_shim::AtomicU64;
use quinn::{
    EndpointConfig, MtuDiscoveryConfig, TransportConfig, VarInt,
    congestion::{BbrConfig, Controller, ControllerFactory, ControllerMetrics},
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
const BRUTAL_MIN_WINDOW_MTU_MULT: u64 = 10;
const ACK_LOSS_SLOTS: usize = 5;
const MIN_SAMPLE_PACKETS_FOR_LOSS_RATE: u64 = 16;
const SEVERE_LOSS_ACK_RATE_FLOOR: f64 = 0.5;
const MIN_EFFECTIVE_SRTT: Duration = Duration::from_millis(1);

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
    cfg.max_udp_payload_size(max_udp_payload)
        .expect("effective QUIC max_udp_payload_size is valid");
    cfg
}

/// Shared rate-control state between a `QuicHy2Tunnel` (which negotiates `peer_rx_bps` on
/// Stream 0 and tracks active endpoint connections) and its live `BrutalController` instances.
#[derive(Debug)]
pub struct BrutalSharedState {
    local_tx_bps: AtomicU64,
    negotiated_peer_rx_bps: AtomicU64,
    active_endpoint_conns: Arc<AtomicUsize>,
}

impl BrutalSharedState {
    pub fn new(local_tx_bps: u64, active_endpoint_conns: Arc<AtomicUsize>) -> Arc<Self> {
        Arc::new(Self {
            local_tx_bps: AtomicU64::new(local_tx_bps),
            negotiated_peer_rx_bps: AtomicU64::new(0),
            active_endpoint_conns,
        })
    }

    pub fn from_mbps(tx_mbps: u32, active_endpoint_conns: Arc<AtomicUsize>) -> Arc<Self> {
        Self::new(mbps_to_bytes_per_sec(tx_mbps), active_endpoint_conns)
    }

    pub fn set_negotiated_peer_rx_bps(&self, peer_rx_bps: u64) {
        self.negotiated_peer_rx_bps
            .store(peer_rx_bps, Ordering::Relaxed);
    }

    pub fn set_local_tx_bps(&self, local_tx_bps: u64) {
        self.local_tx_bps.store(local_tx_bps, Ordering::Relaxed);
    }

    /// Computes `min(local_tx_bps, negotiated_peer_rx_bps) / active_endpoint_conns.max(1)`.
    pub fn effective_bps(&self) -> u64 {
        let local = self.local_tx_bps.load(Ordering::Relaxed);
        let peer_rx = self.negotiated_peer_rx_bps.load(Ordering::Relaxed);
        let capped = if peer_rx > 0 {
            local.min(peer_rx)
        } else {
            local
        };
        let conns = self.active_endpoint_conns.load(Ordering::Relaxed).max(1) as u64;
        (capped / conns).max(1)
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
/// - Steps down `0.5x` on `is_persistent_congestion` or severe collapse (`ack_rate < 0.5`).
#[derive(Debug, Clone)]
pub struct BrutalController {
    shared: Arc<BrutalSharedState>,
    epoch: Instant,
    mtu: u16,
    capped_srtt: Duration,
    slots: [AckLossSlot; ACK_LOSS_SLOTS],
    severe_congestion_stepdown: bool,
    current_window: u64,
}

impl BrutalController {
    pub fn new(shared: Arc<BrutalSharedState>, now: Instant, current_mtu: u16) -> Self {
        let mtu = current_mtu.max(INITIAL_QUIC_MTU);
        let mut ctrl = Self {
            shared,
            epoch: now,
            mtu,
            capped_srtt: Duration::from_millis(50),
            slots: [AckLossSlot::default(); ACK_LOSS_SLOTS],
            severe_congestion_stepdown: false,
            current_window: u64::from(mtu) * BRUTAL_MIN_WINDOW_MTU_MULT,
        };
        ctrl.recompute_window(now);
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

    pub fn observed_ack_rate(&self, now: Instant) -> f64 {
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
            return 1.0;
        }
        (acked as f64) / (total as f64)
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

        let raw_window = if severe_stepdown || ack_rate < SEVERE_LOSS_ACK_RATE_FLOOR {
            (base_bdp / 2) as u64
        } else {
            let clamped_ack = ack_rate.clamp(SEVERE_LOSS_ACK_RATE_FLOOR, 1.0);
            ((base_bdp as f64) / clamped_ack) as u64
        };

        raw_window.clamp(min_window, BRUTAL_MAX_WINDOW_BYTES)
    }

    fn recompute_window(&mut self, now: Instant) {
        let ack_rate = self.observed_ack_rate(now);
        if ack_rate < SEVERE_LOSS_ACK_RATE_FLOOR {
            self.severe_congestion_stepdown = true;
        }
        self.current_window = Self::compute_window_bytes(
            self.shared.effective_bps(),
            self.capped_srtt,
            self.capped_srtt,
            ack_rate,
            self.severe_congestion_stepdown,
            self.mtu,
        );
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
        let srtt = rtt.get();
        let min_rtt = rtt.min();
        self.capped_srtt = if min_rtt.is_zero() {
            srtt.max(MIN_EFFECTIVE_SRTT)
        } else {
            srtt.min(min_rtt.saturating_mul(2)).max(MIN_EFFECTIVE_SRTT)
        };

        {
            let slot = self.slot_mut(now);
            slot.acked_bytes = slot.acked_bytes.saturating_add(bytes);
        }
        let ack_rate = self.observed_ack_rate(now);
        if self.severe_congestion_stepdown && ack_rate >= SEVERE_LOSS_ACK_RATE_FLOOR {
            self.severe_congestion_stepdown = false;
        }
        self.recompute_window(now);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        {
            let slot = self.slot_mut(now);
            slot.lost_bytes = slot.lost_bytes.saturating_add(lost_bytes);
        }
        if is_persistent_congestion {
            self.severe_congestion_stepdown = true;
        }
        self.recompute_window(now);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = new_mtu.max(INITIAL_QUIC_MTU);
        self.recompute_window(self.epoch);
    }

    fn window(&self) -> u64 {
        self.current_window
    }

    #[allow(clippy::field_reassign_with_default)]
    fn metrics(&self) -> ControllerMetrics {
        let mut metrics = ControllerMetrics::default();
        metrics.congestion_window = self.current_window;
        let effective = if self.severe_congestion_stepdown {
            self.shared.effective_bps() / 2
        } else {
            self.shared.effective_bps()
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

/// Builds a tuned `quinn::TransportConfig` for `quic-hy2`:
/// - `tx_mbps == 0`: Quinn's built-in **BBR** (`BbrConfig::default()`).
/// - `tx_mbps > 0`: Storm-safe **`BrutalConfig`** sharing `BrutalSharedState`.
pub fn build_hy2_transport_config(
    is_ipv6: bool,
    brutal_state: Option<Arc<BrutalSharedState>>,
    stealth_mode: StealthMode,
) -> Arc<TransportConfig> {
    let mut cfg = TransportConfig::default();

    let mut mtud = MtuDiscoveryConfig::default();
    mtud.upper_bound(effective_pmtu_upper_bound(is_ipv6, stealth_mode));

    cfg.max_concurrent_bidi_streams(VarInt::from_u32(32))
        .max_concurrent_uni_streams(VarInt::from_u32(8))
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
        .initial_mtu(INITIAL_QUIC_MTU)
        .min_mtu(INITIAL_QUIC_MTU)
        .mtu_discovery_config(Some(mtud))
        .enable_segmentation_offload(true);

    if let Some(shared) = brutal_state {
        cfg.congestion_controller_factory(Arc::new(BrutalConfig::new(shared)));
    } else {
        cfg.congestion_controller_factory(Arc::new(BbrConfig::default()));
    }

    Arc::new(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let ep_h3 = build_endpoint_config(StealthMode::H3);
        let ep_sal = build_endpoint_config(StealthMode::Salamander);
        assert_eq!(ep_h3.get_max_udp_payload_size(), 1472);
        assert_eq!(ep_sal.get_max_udp_payload_size(), 1464);

        let _ = build_hy2_transport_config(false, None, StealthMode::Salamander);
        let _ = build_hy2_transport_config(true, None, StealthMode::Salamander);
    }
}
