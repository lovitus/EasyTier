//! Preset-based transport priority parsing, stealth posture gating, RTT-hysteresis
//! selection, and storm-free upgrade cooldown tracking for portable connectors and
//! peer connection selection.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    net::Ipv4Addr,
};

use crate::{
    config::PeerId,
    foundation::time::{Duration, Instant},
};

/// Minimum additive RTT slack (150ms) before a higher-priority path is treated as degraded.
pub const HYSTERESIS_MIN_DELTA_US: u64 = 150_000;

/// Multiplicative RTT slack (3x minimum peer RTT) before a higher-priority path is degraded.
pub const HYSTERESIS_MULTIPLIER: u64 = 3;

/// Sliding-window ping loss percentage threshold (`>= 5%`) before a non-`quic-hy2` path is
/// treated as degraded.
pub const SEVERE_LOSS_RATE_PERCENT: u32 = 5;

/// Consecutive missed pongs threshold (`>= 2`) before a non-`quic-hy2` path is treated as stalled.
pub const SEVERE_CONSECUTIVE_PING_LOSSES: u32 = 2;

/// `quic-hy2` sends non-retransmitted `QUIC DATAGRAM` heartbeats specifically to ride through
/// lossy / carrier-QoS UDP links where QUIC BBR/Brutal outperforms TCP-over-TCP fallback.
/// Keep `quic-hy2` primary across normal UDP loss/QoS; only treat `quic-hy2` as loss-degraded on
/// genuine UDP blackouts (`>= 4` consecutive missed pongs), near-total UDP collapse (`>= 70%`
/// window loss), or sustained heavy collapse (`>= 50%` window loss with `>= 2` consecutive misses).
pub const QUIC_HY2_SEVERE_LOSS_RATE_PERCENT: u32 = 50;
pub const QUIC_HY2_EXTREME_LOSS_RATE_PERCENT: u32 = 70;
pub const QUIC_HY2_SEVERE_CONSECUTIVE_PING_LOSSES: u32 = 4;

/// Minimum healthy lifetime of a higher-priority direct connection before pruning superseded
/// lower-priority direct connections.
pub const SUPERSEDED_DIRECT_CONN_PRUNE_AGE: Duration = Duration::from_secs(15);

/// Exponential backoff steps for failed priority-upgrade probes when a fallback direct
/// connection is already working (traffic-gated so idle peers emit zero probes).
pub const UPGRADE_COOLDOWN_STEPS: [Duration; 5] = [
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

const MAX_UPGRADE_COOLDOWN_ENTRIES: usize = 4096;

/// Normalized transport schemes recognized by `TransportPriority`.
pub const VALID_TRANSPORT_SCHEMES: &[&str] = &[
    "quic-hy2",
    "tls-stealth",
    "quic",
    "wss",
    "ws",
    "tcp",
    "udp",
    "wg",
    "faketcp",
];

const SPEED_FIRST_RANKS: &[&str] = &[
    "quic-hy2",
    "tls-stealth",
    "udp",
    "tcp",
    "quic",
    "wg",
    "wss",
    "ws",
    "faketcp",
];

const STEALTH_FALLBACK_RANKS: &[&str] = &[
    "quic-hy2",
    "tls-stealth",
    "tcp",
    "udp",
    "quic",
    "wss",
    "ws",
    "wg",
    "faketcp",
];

const COMPATIBILITY_FIRST_RANKS: &[&str] = &[
    "tcp",
    "udp",
    "quic",
    "wss",
    "ws",
    "wg",
    "faketcp",
    "quic-hy2",
    "tls-stealth",
];

/// Returns `true` when `scheme` (after stripping discovery prefixes such as `txt-` or
/// `srv-`) names a built-in stealth transport (`quic-hy2` or `tls-stealth`).
pub fn is_stealth_scheme(scheme: &str) -> bool {
    let normalized = normalize_tunnel_scheme(scheme);
    normalized.eq_ignore_ascii_case("quic-hy2") || normalized.eq_ignore_ascii_case("tls-stealth")
}

/// Returns `true` when `scheme` (after stripping discovery prefixes such as `txt-` or
/// `srv-`) matches a supported EasyTier transport scheme.
pub fn is_valid_transport_scheme(scheme: &str) -> bool {
    let normalized = normalize_tunnel_scheme(scheme);
    VALID_TRANSPORT_SCHEMES
        .iter()
        .any(|known| known.eq_ignore_ascii_case(normalized))
}

/// Wire stealth posture derived from `flags.transport_priority`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TransportPosture {
    /// Strict stealth-only posture (`--transport-priority stealth-first`): bare `-l <port>`
    /// expands only to stealth schemes (`quic-hy2` + `tls-stealth`), outbound STUN omits the
    /// `0xdeadbeef` TID marker, and passive STUN / hole-punch responders are suppressed.
    StealthFirst,
    /// Default posture (`""` / `"auto"` / `"stealth-fallback"`): stealth-first dialing and
    /// ranking with backward-compatible legacy listeners (`:11010`, etc.), `0xdeadbeef` STUN,
    /// and UDP/TCP hole-punching enabled as fallback.
    #[default]
    StealthFallback,
    /// Explicit upstream `v2.6.x`/`v2.7.x` compatibility posture: unmasked vanilla
    /// listeners, `0xdeadbeef` STUN, and UDP/TCP hole-punching are enabled when the
    /// corresponding scheme is allowed.
    Compatibility,
}

/// Set of transport schemes that `DirectConnector` is allowed to auto-dial from peer
/// `GetIpListResponse.listeners`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowedAutoDial {
    Only(Vec<String>),
    All,
}

/// Parsed transport priority policy from `flags.transport_priority`.
///
/// Supports preset profiles (`"auto"`/`""`, `"stealth-first"`/`"stealth"`,
/// `"speed-first"`/`"speed"`, `"compatibility-first"`/`"compatibility"`/`"compat"`/`"legacy"`),
/// comma-separated ordered scheme lists (such as `"quic-hy2,tcp,udp"`), and deprecated
/// scoped strings (such as `"wan:quic-hy2,tcp;lan:udp"`), which emit a warning and
/// flatten into an ordered scheme list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportPriority {
    posture: TransportPosture,
    allowed_auto_dial: AllowedAutoDial,
    ordered_ranks: Vec<String>,
    is_compatibility_preset: bool,
    is_speed_preset: bool,
}

impl Default for TransportPriority {
    fn default() -> Self {
        Self::auto()
    }
}

impl TransportPriority {
    /// Default backward-compatible stealth-fallback posture (`""` / `"auto"`).
    pub fn auto() -> Self {
        Self::stealth_fallback()
    }

    /// Strict stealth-first preset (`"stealth-first"` / `"stealth"` / `"stealth-only"`).
    pub fn stealth_first() -> Self {
        Self {
            posture: TransportPosture::StealthFirst,
            allowed_auto_dial: AllowedAutoDial::Only(vec![
                "quic-hy2".to_owned(),
                "tls-stealth".to_owned(),
            ]),
            ordered_ranks: vec!["quic-hy2".to_owned(), "tls-stealth".to_owned()],
            is_compatibility_preset: false,
            is_speed_preset: false,
        }
    }

    /// Stealth-fallback preset (`"auto"` / `"stealth-fallback"` / `"fallback"`): prioritizes
    /// `quic-hy2` and `tls-stealth` while keeping legacy listeners (`:11010` etc.),
    /// `0xdeadbeef` STUN, and hole-punching enabled for fallback/interop.
    pub fn stealth_fallback() -> Self {
        Self {
            posture: TransportPosture::StealthFallback,
            allowed_auto_dial: AllowedAutoDial::All,
            ordered_ranks: STEALTH_FALLBACK_RANKS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            is_compatibility_preset: false,
            is_speed_preset: false,
        }
    }

    /// Speed-first preset (`"speed-first"` / `"speed"`): preserves stealth-first
    /// listener expansion while allowing `DirectConnector` to rank `quic-hy2`, `udp`,
    /// `tcp`, etc.
    pub fn speed_first() -> Self {
        Self {
            posture: TransportPosture::StealthFirst,
            allowed_auto_dial: AllowedAutoDial::All,
            ordered_ranks: SPEED_FIRST_RANKS.iter().map(|s| (*s).to_owned()).collect(),
            is_compatibility_preset: false,
            is_speed_preset: true,
        }
    }

    /// Explicit upstream compatibility preset (`"compatibility-first"` / `"compatibility"`
    /// / `"compat"` / `"legacy"`).
    pub fn compatibility_first() -> Self {
        Self {
            posture: TransportPosture::Compatibility,
            allowed_auto_dial: AllowedAutoDial::All,
            ordered_ranks: COMPATIBILITY_FIRST_RANKS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            is_compatibility_preset: true,
            is_speed_preset: false,
        }
    }

    /// Parses a preset name, comma-separated scheme list, or deprecated scoped string.
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(Self::auto());
        }

        match trimmed.to_ascii_lowercase().as_str() {
            "auto" | "stealth-fallback" | "fallback" => return Ok(Self::stealth_fallback()),
            "stealth-first" | "stealth" | "stealth-only" => return Ok(Self::stealth_first()),
            "speed-first" | "speed" => return Ok(Self::speed_first()),
            "compatibility-first" | "compatibility" | "compat" | "legacy" => {
                return Ok(Self::compatibility_first());
            }
            _ => {}
        }

        let ordered_ranks = if trimmed.contains(':') || trimmed.contains(';') {
            tracing::warn!(
                target: "easytier::connectivity::transport_priority",
                transport_priority = %trimmed,
                "scoped transport_priority syntax ('wan:/lan:') is deprecated; flattening into an ordered scheme list. Use presets (auto, stealth-first, stealth-fallback, speed-first, compatibility-first) or a comma-separated list such as 'quic-hy2,tcp,udp'"
            );
            parse_legacy_scoped_list(trimmed)?
        } else {
            parse_validated_scheme_list(trimmed, trimmed)?
        };

        let leading_stealth = ordered_ranks
            .iter()
            .take_while(|s| is_stealth_scheme(s))
            .count();
        let posture = if leading_stealth == ordered_ranks.len() {
            TransportPosture::StealthFirst
        } else if leading_stealth >= 1 {
            TransportPosture::StealthFallback
        } else {
            TransportPosture::Compatibility
        };

        Ok(Self {
            posture,
            allowed_auto_dial: AllowedAutoDial::Only(ordered_ranks.clone()),
            ordered_ranks,
            is_compatibility_preset: false,
            is_speed_preset: false,
        })
    }

    pub fn is_stealth_scheme(scheme: &str) -> bool {
        is_stealth_scheme(scheme)
    }

    /// Parses `raw`, logging a warning and falling back to [`TransportPriority::auto`]
    /// only if a corrupted legacy value slips past config validation.
    pub fn parse_or_default(raw: &str) -> Self {
        match Self::parse(raw) {
            Ok(parsed) => parsed,
            Err(err) => {
                tracing::warn!(
                    target: "easytier::connectivity::transport_priority",
                    transport_priority = %raw,
                    error = %err,
                    "invalid transport_priority; falling back to auto (stealth-fallback)"
                );
                Self::auto()
            }
        }
    }

    /// In `compatibility-first` preset mode, promotes `default_protocol` to rank 0 when
    /// it names a valid transport scheme. Ignored for `auto`, `stealth-first`,
    /// `speed-first`, and explicit scheme lists.
    pub fn with_compatibility_default_protocol(mut self, default_protocol: &str) -> Self {
        if !self.is_compatibility_preset {
            return self;
        }
        let normalized = normalize_tunnel_scheme(default_protocol).to_ascii_lowercase();
        if normalized.is_empty() || !is_valid_transport_scheme(&normalized) {
            return self;
        }
        self.ordered_ranks.retain(|s| s != &normalized);
        self.ordered_ranks.insert(0, normalized);
        self
    }

    pub fn posture(&self) -> TransportPosture {
        self.posture
    }

    pub fn is_stealth_first(&self) -> bool {
        self.posture == TransportPosture::StealthFirst
    }

    pub fn is_stealth_fallback(&self) -> bool {
        self.posture == TransportPosture::StealthFallback
    }

    pub fn is_compatibility_preset(&self) -> bool {
        self.is_compatibility_preset
    }

    pub fn is_speed_preset(&self) -> bool {
        self.is_speed_preset
    }

    pub fn allowed_auto_dial(&self) -> &AllowedAutoDial {
        &self.allowed_auto_dial
    }

    pub fn ordered_ranks(&self) -> &[String] {
        &self.ordered_ranks
    }

    /// Returns `true` when `scheme` is permitted for automatic dialing by
    /// `DirectConnector`.
    pub fn allows_auto_dial(&self, scheme: &str) -> bool {
        let normalized = normalize_tunnel_scheme(scheme);
        if normalized.is_empty() {
            return false;
        }
        match &self.allowed_auto_dial {
            AllowedAutoDial::All => true,
            AllowedAutoDial::Only(allowed) => allowed
                .iter()
                .any(|entry| entry.eq_ignore_ascii_case(normalized)),
        }
    }

    /// Returns `true` when the passive UDP STUN `0xdeadbeef` responder may answer
    /// incoming probes.
    pub fn allows_stun_responder(&self) -> bool {
        if self.posture == TransportPosture::StealthFirst {
            return false;
        }
        self.allows_udp_hole_punch() || self.allows_tcp_hole_punch()
    }

    /// Returns `true` when `UdpSessionLayer` may process incoming unmasked IPv4/raw
    /// hole-punch probes.
    pub fn allows_v4_hole_punch_probe(&self) -> bool {
        self.posture != TransportPosture::StealthFirst && self.allows_udp_hole_punch()
    }

    /// Returns `true` when outbound public STUN probes must avoid the `0xdeadbeef` TID
    /// marker.
    pub fn uses_stealth_stun_tid(&self) -> bool {
        !self.allows_stun_responder()
    }

    /// Returns `true` when passive UDP hole-punch server admission / RPC handlers may
    /// accept or emit unmasked UDP hole-punch packets.
    pub fn allows_passive_udp_hole_punch(&self) -> bool {
        self.posture != TransportPosture::StealthFirst && self.allows_udp_hole_punch()
    }

    /// Returns `true` when outbound UDP hole-punch attempts may be initiated (allowed in
    /// compatibility or stealth-fallback mode when `udp` is enabled, or in `speed-first`
    /// when `udp` is a candidate).
    pub fn allows_udp_hole_punch(&self) -> bool {
        (matches!(
            self.posture,
            TransportPosture::Compatibility | TransportPosture::StealthFallback
        ) || self.is_speed_preset)
            && self.allows_auto_dial("udp")
    }

    /// Returns `true` when unmasked TCP hole punching is permitted.
    pub fn allows_tcp_hole_punch(&self) -> bool {
        matches!(
            self.posture,
            TransportPosture::Compatibility | TransportPosture::StealthFallback
        ) && self.allows_auto_dial("tcp")
    }

    /// Returns `true` if automatic dialing or posture can emit unmasked non-stealth
    /// traffic.
    pub fn allows_unmasked_auto_dial(&self) -> bool {
        match &self.allowed_auto_dial {
            AllowedAutoDial::All => true,
            AllowedAutoDial::Only(allowed) => allowed.iter().any(|s| !is_stealth_scheme(s)),
        }
    }

    /// Returns the 0-based priority index (0 = highest priority) if `scheme` is in
    /// [`Self::ordered_ranks`].
    pub fn rank(&self, scheme: &str) -> Option<usize> {
        let normalized = normalize_tunnel_scheme(scheme);
        self.ordered_ranks
            .iter()
            .position(|entry| entry.eq_ignore_ascii_case(normalized))
    }

    /// Returns the 0-based priority index, or `usize::MAX` for unlisted schemes.
    pub fn effective_rank(&self, scheme: &str) -> usize {
        self.rank(scheme).unwrap_or(usize::MAX)
    }

    /// Computes a deterministic ordering key `(tier, priority_rank, latency_us)` for
    /// active peer connections without link-loss penalties.
    pub fn conn_selection_key(
        &self,
        scheme: &str,
        latency_us: u64,
        is_hole_punched: bool,
        min_positive_latency_us: u64,
    ) -> (u8, usize, u64) {
        self.conn_selection_key_with_health(
            scheme,
            latency_us,
            is_hole_punched,
            min_positive_latency_us,
            0,
            0,
        )
    }

    /// Computes a deterministic ordering key `(tier, priority_rank, penalized_latency_us)`
    /// accounting for both RTT hysteresis and ping-loss / stall health.
    ///
    /// - Tier 0: measured (`latency_us > 0`) and healthy (`!is_conn_health_degraded`),
    ///   ordered by `(rank, latency_us)`.
    /// - Tier 1: measured and degraded, ordered by `(rank, latency_us + loss_rate_percent * 10_000)`.
    /// - Tier 2: unmeasured healthy regular connections, ordered by `(rank, 0)`.
    /// - Tier 3: unmeasured healthy hole-punched connections, ordered by `(rank, 0)`.
    /// - Tier 4: unmeasured lossy (`loss >= 5%` or `consecutive >= 2`) connections,
    ///   ordered by `(rank, loss_rate_percent * 10_000)`.
    pub fn conn_selection_key_with_health(
        &self,
        scheme: &str,
        latency_us: u64,
        is_hole_punched: bool,
        min_positive_latency_us: u64,
        loss_rate_percent: u32,
        consecutive_losses: u32,
    ) -> (u8, usize, u64) {
        let lossy = is_conn_loss_degraded_for_scheme(scheme, loss_rate_percent, consecutive_losses);
        if self.ordered_ranks.is_empty() {
            if latency_us > 0 {
                if lossy {
                    return (
                        1,
                        usize::MAX,
                        latency_us.saturating_add(u64::from(loss_rate_percent) * 10_000),
                    );
                }
                return (0, usize::MAX, latency_us);
            }
            if lossy {
                return (4, usize::MAX, u64::from(loss_rate_percent) * 10_000);
            }
            let tier = if is_hole_punched { 3 } else { 2 };
            return (tier, usize::MAX, 0);
        }

        let rank = self.effective_rank(scheme);
        let degraded = is_conn_health_degraded_for_scheme(
            scheme,
            latency_us,
            min_positive_latency_us,
            loss_rate_percent,
            consecutive_losses,
        );
        if latency_us > 0 {
            if degraded {
                (
                    1,
                    rank,
                    latency_us.saturating_add(u64::from(loss_rate_percent) * 10_000),
                )
            } else {
                (0, rank, latency_us)
            }
        } else if lossy {
            (4, rank, u64::from(loss_rate_percent) * 10_000)
        } else if is_hole_punched {
            (3, rank, 0)
        } else {
            (2, rank, 0)
        }
    }
}

fn parse_legacy_scoped_list(raw: &str) -> anyhow::Result<Vec<String>> {
    let mut flattened = Vec::new();
    let mut had_clause = false;
    for clause in raw.split(';') {
        let clause = clause.trim();
        if clause.is_empty() {
            continue;
        }
        had_clause = true;
        let schemes_raw = if let Some((scope_raw, rest)) = clause.split_once(':') {
            let scope = scope_raw.trim().to_ascii_lowercase();
            match scope.as_str() {
                "wan" | "lan" | "global" | "all" | "default" | "*" => rest,
                _ => {
                    anyhow::bail!(
                        "unknown legacy scope prefix '{}' in transport_priority '{}'; valid presets are auto, stealth-first, stealth-fallback, speed-first, compatibility-first",
                        scope_raw.trim(),
                        raw
                    );
                }
            }
        } else {
            clause
        };

        for scheme in parse_validated_scheme_list(schemes_raw, raw)? {
            if !flattened.contains(&scheme) {
                flattened.push(scheme);
            }
        }
    }

    if !had_clause || flattened.is_empty() {
        anyhow::bail!(
            "empty scheme list in transport_priority '{}'; valid presets are auto, stealth-first, stealth-fallback, speed-first, compatibility-first, or a comma-separated list of {:?}",
            raw,
            VALID_TRANSPORT_SCHEMES
        );
    }

    Ok(flattened)
}

fn parse_validated_scheme_list(list_raw: &str, full_raw: &str) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for token in list_raw.split(',') {
        let normalized = normalize_tunnel_scheme(token).to_ascii_lowercase();
        if normalized.is_empty() {
            anyhow::bail!(
                "empty scheme token in transport_priority '{}'; valid presets are auto, stealth-first, stealth-fallback, speed-first, compatibility-first, or a comma-separated list of {:?}",
                full_raw,
                VALID_TRANSPORT_SCHEMES
            );
        }
        if !is_valid_transport_scheme(&normalized) {
            anyhow::bail!(
                "unknown transport scheme '{}' in transport_priority '{}'; valid presets are auto, stealth-first, stealth-fallback, speed-first, compatibility-first, and valid schemes are {:?}",
                token.trim(),
                full_raw,
                VALID_TRANSPORT_SCHEMES
            );
        }
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }

    if out.is_empty() {
        anyhow::bail!(
            "empty scheme list in transport_priority '{}'; valid presets are auto, stealth-first, stealth-fallback, speed-first, compatibility-first, or a comma-separated list of {:?}",
            full_raw,
            VALID_TRANSPORT_SCHEMES
        );
    }

    Ok(out)
}

/// Strips endpoint-discovery wrapper prefixes (such as `txt-`, `srv-`, `http-`, `https-`)
/// from a tunnel type or URL scheme so priority matching sees the underlying transport.
pub fn normalize_tunnel_scheme(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        let lower_prefix_len = ["https-", "http-", "srv-", "txt-"]
            .into_iter()
            .find_map(|prefix| {
                (s.len() > prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix))
                    .then_some(prefix.len())
            });
        match lower_prefix_len {
            Some(len) => s = &s[len..],
            None => return s,
        }
    }
}

/// Returns `true` when `latency_us` exceeds `max(min_latency_us * 3, min_latency_us + 150_000)`.
pub fn is_latency_severely_degraded(latency_us: u64, min_positive_latency_us: u64) -> bool {
    if latency_us == 0 || min_positive_latency_us == 0 {
        return false;
    }
    let threshold = min_positive_latency_us
        .saturating_mul(HYSTERESIS_MULTIPLIER)
        .max(min_positive_latency_us.saturating_add(HYSTERESIS_MIN_DELTA_US));
    latency_us > threshold
}

/// Returns `true` when `scheme` (after stripping discovery prefixes) is `quic-hy2`.
pub fn is_quic_hy2_scheme(scheme: &str) -> bool {
    normalize_tunnel_scheme(scheme).eq_ignore_ascii_case("quic-hy2")
}

/// Returns `true` when a non-`quic-hy2` connection suffers severe ping loss
/// (`>= SEVERE_LOSS_RATE_PERCENT`) or consecutive missed pongs
/// (`>= SEVERE_CONSECUTIVE_PING_LOSSES`).
pub fn is_conn_loss_degraded(loss_rate_percent: u32, consecutive_losses: u32) -> bool {
    loss_rate_percent >= SEVERE_LOSS_RATE_PERCENT
        || consecutive_losses >= SEVERE_CONSECUTIVE_PING_LOSSES
}

/// Scheme-aware ping-loss degradation check: keeps `quic-hy2` primary across normal UDP loss and
/// carrier QoS policing, failing over only on real UDP blackouts (`>= 4` consecutive missed
/// pongs) or severe UDP collapse (`>= 70%` window loss, or `>= 50%` with `>= 2` consecutive misses).
pub fn is_conn_loss_degraded_for_scheme(
    scheme: &str,
    loss_rate_percent: u32,
    consecutive_losses: u32,
) -> bool {
    if is_quic_hy2_scheme(scheme) {
        consecutive_losses >= QUIC_HY2_SEVERE_CONSECUTIVE_PING_LOSSES
            || loss_rate_percent >= QUIC_HY2_EXTREME_LOSS_RATE_PERCENT
            || (loss_rate_percent >= QUIC_HY2_SEVERE_LOSS_RATE_PERCENT && consecutive_losses >= 2)
    } else {
        is_conn_loss_degraded(loss_rate_percent, consecutive_losses)
    }
}

/// Returns `true` when a non-`quic-hy2` connection is degraded due to high RTT, sliding-window
/// ping loss (`>= SEVERE_LOSS_RATE_PERCENT`), or consecutive missed pongs
/// (`>= SEVERE_CONSECUTIVE_PING_LOSSES`).
pub fn is_conn_health_degraded(
    latency_us: u64,
    min_positive_latency_us: u64,
    loss_rate_percent: u32,
    consecutive_losses: u32,
) -> bool {
    is_latency_severely_degraded(latency_us, min_positive_latency_us)
        || is_conn_loss_degraded(loss_rate_percent, consecutive_losses)
}

/// Scheme-aware connection health check combining RTT hysteresis with scheme-appropriate loss
/// tolerance (`quic-hy2` anti-QoS tolerance vs standard TCP/UDP thresholds).
pub fn is_conn_health_degraded_for_scheme(
    scheme: &str,
    latency_us: u64,
    min_positive_latency_us: u64,
    loss_rate_percent: u32,
    consecutive_losses: u32,
) -> bool {
    is_latency_severely_degraded(latency_us, min_positive_latency_us)
        || is_conn_loss_degraded_for_scheme(scheme, loss_rate_percent, consecutive_losses)
}

pub fn fingerprint_local_ips(v4: &[Ipv4Addr], v6: &[std::net::Ipv6Addr]) -> u64 {
    let mut sorted_v4 = v4.to_vec();
    sorted_v4.sort_unstable();
    sorted_v4.dedup();
    let mut sorted_v6 = v6.to_vec();
    sorted_v6.sort_unstable();
    sorted_v6.dedup();

    let mut hasher = DefaultHasher::new();
    sorted_v4.hash(&mut hasher);
    sorted_v6.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct UpgradeCooldownKey {
    peer_id: PeerId,
    candidate: String,
}

#[derive(Debug, Clone, Copy)]
struct UpgradeCooldownEntry {
    failures: u32,
    cooldown_until: Instant,
}

/// Anti-storm exponential cooldown tracker for priority upgrade probes when a peer
/// already has a working lower-priority direct connection.
#[derive(Debug, Default)]
pub struct UpgradeCooldownTracker {
    entries: HashMap<UpgradeCooldownKey, UpgradeCooldownEntry>,
    peer_holdoff_until: HashMap<PeerId, Instant>,
    priority_spec: Option<String>,
    local_ip_fingerprint: Option<u64>,
}

impl UpgradeCooldownTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all upgrade cooldowns if `transport_priority` or local interface IPs changed.
    /// Returns `true` if cooldowns were reset.
    pub fn sync_context(&mut self, priority_spec: &str, local_ip_fingerprint: u64) -> bool {
        let normalized_spec = priority_spec.trim().to_ascii_lowercase();
        let spec_changed = self
            .priority_spec
            .as_deref()
            .is_some_and(|prev| prev != normalized_spec);
        let ip_changed = self
            .local_ip_fingerprint
            .is_some_and(|prev| prev != local_ip_fingerprint);
        self.priority_spec = Some(normalized_spec);
        self.local_ip_fingerprint = Some(local_ip_fingerprint);
        if spec_changed || ip_changed {
            self.clear();
            return true;
        }
        false
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.peer_holdoff_until.clear();
    }

    pub fn is_peer_in_holdoff(&self, peer_id: PeerId, now: Instant) -> bool {
        self.peer_holdoff_until
            .get(&peer_id)
            .is_some_and(|until| now < *until)
    }

    pub fn is_candidate_cooled_down(&self, peer_id: PeerId, candidate: &str, now: Instant) -> bool {
        let key = UpgradeCooldownKey {
            peer_id,
            candidate: candidate.to_ascii_lowercase(),
        };
        self.entries
            .get(&key)
            .is_some_and(|entry| now < entry.cooldown_until)
    }

    pub fn record_failure(
        &mut self,
        peer_id: PeerId,
        candidate: impl Into<String>,
        now: Instant,
    ) -> Duration {
        self.prune_if_needed(now);
        let key = UpgradeCooldownKey {
            peer_id,
            candidate: candidate.into().to_ascii_lowercase(),
        };
        let next_failures = self
            .entries
            .get(&key)
            .map_or(1, |prev| prev.failures.saturating_add(1));
        let step_idx = (next_failures as usize)
            .saturating_sub(1)
            .min(UPGRADE_COOLDOWN_STEPS.len() - 1);
        let delay = UPGRADE_COOLDOWN_STEPS[step_idx];
        let cooldown_until = now + delay;
        self.entries.insert(
            key,
            UpgradeCooldownEntry {
                failures: next_failures,
                cooldown_until,
            },
        );
        delay
    }

    pub fn record_peer_window_holdoff(&mut self, peer_id: PeerId, holdoff_until: Instant) {
        self.peer_holdoff_until.insert(peer_id, holdoff_until);
    }

    /// Computes the earliest `cooldown_until` among all active cooldowns for `peer_id`,
    /// updating `peer_holdoff_until` so the scheduler skips redundant RPCs until at least
    /// one candidate becomes eligible again.
    pub fn refresh_peer_holdoff_from_candidates(&mut self, peer_id: PeerId, now: Instant) {
        let earliest = self
            .entries
            .iter()
            .filter(|(k, v)| k.peer_id == peer_id && v.cooldown_until > now)
            .map(|(_, v)| v.cooldown_until)
            .min();
        match earliest {
            Some(until) => {
                self.peer_holdoff_until.insert(peer_id, until);
            }
            None => {
                self.peer_holdoff_until.remove(&peer_id);
            }
        }
    }

    pub fn record_success(&mut self, peer_id: PeerId, candidate: &str) {
        self.record_success_at(peer_id, candidate, Instant::now());
    }

    pub fn record_success_at(&mut self, peer_id: PeerId, candidate: &str, now: Instant) {
        let normalized = candidate.to_ascii_lowercase();
        let priority = self.resolved_priority();
        let achieved_rank = normalized
            .split_once("://")
            .map(|(scheme, _)| priority.effective_rank(scheme))
            .unwrap_or(0);
        if achieved_rank == 0 {
            self.clear_peer(peer_id);
            return;
        }
        self.entries.retain(|k, v| {
            if k.peer_id != peer_id {
                return true;
            }
            if k.candidate == normalized || v.cooldown_until <= now {
                return false;
            }
            let Some((scheme, _)) = k.candidate.split_once("://") else {
                return false;
            };
            priority.effective_rank(scheme) < achieved_rank
        });
        self.refresh_peer_holdoff_from_candidates(peer_id, now);
    }

    fn resolved_priority(&self) -> TransportPriority {
        let Some(spec) = self.priority_spec.as_deref() else {
            return TransportPriority::auto();
        };
        if let Some((base, default_proto)) = spec.split_once("|default_protocol=") {
            TransportPriority::parse_or_default(base)
                .with_compatibility_default_protocol(default_proto)
        } else {
            TransportPriority::parse_or_default(spec)
        }
    }

    pub fn clear_peer(&mut self, peer_id: PeerId) {
        self.entries.retain(|k, _| k.peer_id != peer_id);
        self.peer_holdoff_until.remove(&peer_id);
    }

    pub fn active_peers_snapshot(&self, now: Instant) -> HashSet<PeerId> {
        self.peer_holdoff_until
            .iter()
            .filter_map(|(peer_id, until)| (now < *until).then_some(*peer_id))
            .collect()
    }

    fn prune_if_needed(&mut self, now: Instant) {
        self.peer_holdoff_until.retain(|_, until| *until > now);
        if self.entries.len() < MAX_UPGRADE_COOLDOWN_ENTRIES {
            return;
        }
        self.entries.retain(|_, entry| entry.cooldown_until > now);
        if self.entries.len() >= MAX_UPGRADE_COOLDOWN_ENTRIES
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.cooldown_until)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_priority_parses_presets_lists_and_legacy_scopes() {
        assert_eq!(
            TransportPriority::auto(),
            TransportPriority::stealth_fallback()
        );
        assert_eq!(
            TransportPriority::default(),
            TransportPriority::stealth_fallback()
        );
        assert_eq!(
            TransportPosture::default(),
            TransportPosture::StealthFallback
        );

        let stealth_first_cases = ["stealth-first", "Stealth", "stealth-only", "STEALTH-ONLY"];
        for raw in stealth_first_cases {
            let parsed = TransportPriority::parse(raw).unwrap();
            assert_eq!(
                parsed.posture(),
                TransportPosture::StealthFirst,
                "raw={raw}"
            );
            assert_eq!(parsed.ordered_ranks(), &["quic-hy2", "tls-stealth"]);
            assert!(parsed.allows_auto_dial("quic-hy2"));
            assert!(parsed.allows_auto_dial("tls-stealth"));
            assert!(parsed.allows_auto_dial("txt-quic-hy2"));
            assert!(parsed.allows_auto_dial("srv-tls-stealth"));
            assert!(!parsed.allows_auto_dial("tcp"));
            assert!(!parsed.allows_auto_dial("udp"));
            assert!(!parsed.allows_auto_dial("quic"));
            assert!(!parsed.allows_stun_responder());
            assert!(!parsed.allows_v4_hole_punch_probe());
            assert!(parsed.uses_stealth_stun_tid());
            assert!(!parsed.allows_udp_hole_punch());
            assert!(!parsed.allows_tcp_hole_punch());
            assert!(!parsed.allows_unmasked_auto_dial());
            assert!(parsed.is_stealth_first());
            assert!(!parsed.is_stealth_fallback());
        }

        for raw in [
            "",
            "   ",
            "auto",
            "AUTO",
            "stealth-fallback",
            "STEALTH-FALLBACK",
            "fallback",
        ] {
            let fallback = TransportPriority::parse(raw).unwrap();
            assert_eq!(
                fallback.posture(),
                TransportPosture::StealthFallback,
                "raw={raw}"
            );
            assert!(fallback.is_stealth_fallback());
            assert!(!fallback.is_stealth_first());
            assert_eq!(fallback.allowed_auto_dial(), &AllowedAutoDial::All);
            assert_eq!(
                fallback.ordered_ranks(),
                &[
                    "quic-hy2",
                    "tls-stealth",
                    "tcp",
                    "udp",
                    "quic",
                    "wss",
                    "ws",
                    "wg",
                    "faketcp"
                ]
            );
            assert!(fallback.allows_stun_responder());
            assert!(fallback.allows_v4_hole_punch_probe());
            assert!(!fallback.uses_stealth_stun_tid());
            assert!(fallback.allows_passive_udp_hole_punch());
            assert!(fallback.allows_udp_hole_punch());
            assert!(fallback.allows_tcp_hole_punch());
            assert!(fallback.allows_unmasked_auto_dial());
        }

        let speed = TransportPriority::parse("speed-first").unwrap();
        assert_eq!(speed.posture(), TransportPosture::StealthFirst);
        assert_eq!(speed.allowed_auto_dial(), &AllowedAutoDial::All);
        assert_eq!(
            speed.ordered_ranks(),
            &[
                "quic-hy2",
                "tls-stealth",
                "udp",
                "tcp",
                "quic",
                "wg",
                "wss",
                "ws",
                "faketcp"
            ]
        );
        assert!(speed.allows_auto_dial("udp"));
        assert!(!speed.allows_stun_responder());
        assert!(speed.uses_stealth_stun_tid());
        assert!(speed.allows_udp_hole_punch());
        assert!(!speed.allows_passive_udp_hole_punch());

        for raw in ["compatibility-first", "compatibility", "compat", "LEGACY"] {
            let compat = TransportPriority::parse(raw).unwrap();
            assert_eq!(compat.posture(), TransportPosture::Compatibility);
            assert_eq!(compat.allowed_auto_dial(), &AllowedAutoDial::All);
            assert!(compat.allows_stun_responder());
            assert!(compat.allows_v4_hole_punch_probe());
            assert!(!compat.uses_stealth_stun_tid());
            assert!(compat.allows_udp_hole_punch());
            assert!(compat.allows_tcp_hole_punch());

            let with_quic = compat.with_compatibility_default_protocol("quic");
            assert_eq!(with_quic.ordered_ranks()[0], "quic");
        }

        // default_protocol must NOT hijack auto (stealth-fallback), stealth-first, or explicit CSV priority.
        let auto_with_default = TransportPriority::parse("auto")
            .unwrap()
            .with_compatibility_default_protocol("tcp");
        assert_eq!(auto_with_default.ordered_ranks()[0], "quic-hy2");
        assert_eq!(auto_with_default.ordered_ranks()[1], "tls-stealth");

        let stealth_with_default = TransportPriority::parse("stealth-first")
            .unwrap()
            .with_compatibility_default_protocol("tcp");
        assert_eq!(
            stealth_with_default.ordered_ranks(),
            &["quic-hy2", "tls-stealth"]
        );

        let csv_stealth = TransportPriority::parse(" QUIC-HY2 ").unwrap();
        assert_eq!(csv_stealth.posture(), TransportPosture::StealthFirst);
        assert_eq!(
            csv_stealth.allowed_auto_dial(),
            &AllowedAutoDial::Only(vec!["quic-hy2".to_owned()])
        );
        assert!(!csv_stealth.allows_unmasked_auto_dial());

        for csv_raw in ["tls-stealth", "quic-hy2,tls-stealth"] {
            let parsed = TransportPriority::parse(csv_raw).unwrap();
            assert_eq!(parsed.posture(), TransportPosture::StealthFirst);
            assert!(!parsed.allows_unmasked_auto_dial());
            assert!(!parsed.allows_stun_responder());
        }

        assert!(is_stealth_scheme("quic-hy2"));
        assert!(is_stealth_scheme("tls-stealth"));
        assert!(is_stealth_scheme("txt-TLS-STEALTH"));
        assert!(!is_stealth_scheme("tcp"));

        // Leading stealth followed by non-stealth enters StealthFallback and keeps 0xdeadbeef
        // STUN active when TCP hole-punching is enabled, even without UDP in the CSV list.
        let csv_stealth_tcp = TransportPriority::parse("quic-hy2,tls-stealth,tcp").unwrap();
        assert_eq!(csv_stealth_tcp.posture(), TransportPosture::StealthFallback);
        assert!(csv_stealth_tcp.allows_tcp_hole_punch());
        assert!(!csv_stealth_tcp.allows_udp_hole_punch());
        assert!(csv_stealth_tcp.allows_stun_responder());
        assert!(!csv_stealth_tcp.uses_stealth_stun_tid());
        assert!(!csv_stealth_tcp.allows_passive_udp_hole_punch());
        assert!(!csv_stealth_tcp.allows_v4_hole_punch_probe());

        let csv_multi = TransportPriority::parse(" QUIC-HY2 , quic , tcp , quic-hy2 ").unwrap();
        assert_eq!(csv_multi.posture(), TransportPosture::StealthFallback);
        assert_eq!(csv_multi.ordered_ranks(), &["quic-hy2", "quic", "tcp"]);
        assert!(csv_multi.allows_auto_dial("quic-hy2"));
        assert!(csv_multi.allows_auto_dial("tcp"));
        assert!(!csv_multi.allows_auto_dial("udp"));
        assert!(csv_multi.allows_stun_responder());
        assert!(!csv_multi.uses_stealth_stun_tid());
        assert!(csv_multi.allows_tcp_hole_punch());
        assert!(!csv_multi.allows_udp_hole_punch());

        // Non-stealth leading scheme classifies as Compatibility.
        let csv_compat = TransportPriority::parse("tcp,udp,quic-hy2").unwrap();
        assert_eq!(csv_compat.posture(), TransportPosture::Compatibility);
        assert!(csv_compat.allows_stun_responder());

        // StealthFallback CSV with neither tcp nor udp (e.g. quic-hy2,wss) keeps STUN responder off.
        let csv_wss_only = TransportPriority::parse("quic-hy2,wss").unwrap();
        assert_eq!(csv_wss_only.posture(), TransportPosture::StealthFallback);
        assert!(!csv_wss_only.allows_stun_responder());
        assert!(csv_wss_only.uses_stealth_stun_tid());

        let legacy = TransportPriority::parse("wan:quic-hy2,quic,wss,tcp;lan:udp,tcp").unwrap();
        assert_eq!(legacy.posture(), TransportPosture::StealthFallback);
        assert_eq!(
            legacy.ordered_ranks(),
            &["quic-hy2", "quic", "wss", "tcp", "udp"]
        );
        assert!(legacy.allows_stun_responder());
        assert!(!legacy.uses_stealth_stun_tid());

        let legacy_global = TransportPriority::parse("global:quic-hy2").unwrap();
        assert_eq!(legacy_global.posture(), TransportPosture::StealthFirst);
        assert_eq!(legacy_global.ordered_ranks(), &["quic-hy2"]);
    }

    #[test]
    fn transport_priority_rejects_invalid_and_empty_tokens() {
        for invalid in [
            "foo,bar",
            "quic-hy2,,tcp",
            "quic-hy2,",
            ",tcp",
            ";",
            "wan:",
            "bogus:quic-hy2",
            "quic-hy2,unknown-scheme",
        ] {
            let err = TransportPriority::parse(invalid)
                .expect_err(&format!("expected error for '{invalid}'"))
                .to_string();
            assert!(
                err.contains("stealth-fallback"),
                "parse error for '{invalid}' must advertise stealth-fallback: {err}"
            );
        }
    }

    #[test]
    fn hysteresis_prefers_higher_priority_until_severely_degraded() {
        let policy = TransportPriority::parse("quic-hy2,quic,tcp").unwrap();

        // Normal load jitter: TCP 25ms, QUIC-HY2 90ms (threshold = max(75ms, 175ms) = 175ms).
        let quic_key = policy.conn_selection_key("quic-hy2", 90_000, false, 25_000);
        let tcp_key = policy.conn_selection_key("tcp", 25_000, false, 25_000);
        assert!(
            quic_key < tcp_key,
            "quic-hy2 ({quic_key:?}) must beat tcp ({tcp_key:?}) within hysteresis window"
        );

        // Severe degradation: TCP 25ms, QUIC-HY2 180ms (> 175ms threshold).
        let degraded_quic = policy.conn_selection_key("quic-hy2", 180_000, false, 25_000);
        assert!(
            tcp_key < degraded_quic,
            "healthy tcp ({tcp_key:?}) must beat severely degraded quic-hy2 ({degraded_quic:?})"
        );

        // High-latency transoceanic link: TCP 120ms, threshold = max(360ms, 270ms) = 360ms.
        assert!(!is_latency_severely_degraded(350_000, 120_000));
        assert!(is_latency_severely_degraded(360_001, 120_000));

        // Moderate 15% QoS loss on quic-hy2 stays primary; real UDP blackout (4 consecutive
        // losses or >= 70% collapse) yields to healthy tls-stealth.
        let stealth_policy = TransportPriority::parse("quic-hy2,tls-stealth").unwrap();
        let qos_hy2 =
            stealth_policy.conn_selection_key_with_health("quic-hy2", 25_000, false, 25_000, 15, 0);
        let blackholed_hy2 =
            stealth_policy.conn_selection_key_with_health("quic-hy2", 25_000, false, 25_000, 20, 4);
        let healthy_tls = stealth_policy.conn_selection_key_with_health(
            "tls-stealth",
            40_000,
            false,
            25_000,
            0,
            0,
        );
        assert!(
            qos_hy2 < healthy_tls,
            "moderate-loss quic-hy2 ({qos_hy2:?}) must stay ahead of tls-stealth ({healthy_tls:?})"
        );
        assert!(
            healthy_tls < blackholed_hy2,
            "healthy tls-stealth ({healthy_tls:?}) must outrank blackholed quic-hy2 ({blackholed_hy2:?})"
        );
        assert!(is_conn_health_degraded(25_000, 25_000, 5, 0));
        assert!(is_conn_health_degraded(25_000, 25_000, 0, 2));
        assert!(!is_conn_health_degraded(25_000, 25_000, 4, 1));
        assert!(!is_conn_health_degraded_for_scheme(
            "quic-hy2", 25_000, 25_000, 35, 3
        ));
        assert!(is_conn_health_degraded_for_scheme(
            "quic-hy2", 25_000, 25_000, 20, 4
        ));

        // Unmeasured 100%-lossy rank-0 connection (Tier 4) must lose to unmeasured healthy rank-1 (Tier 2).
        let unmeasured_lossy_hy2 =
            stealth_policy.conn_selection_key_with_health("quic-hy2", 0, false, 0, 100, 3);
        let unmeasured_healthy_tls =
            stealth_policy.conn_selection_key_with_health("tls-stealth", 0, false, 0, 0, 0);
        assert_eq!(unmeasured_lossy_hy2.0, 4);
        assert_eq!(unmeasured_healthy_tls.0, 2);
        assert!(
            unmeasured_healthy_tls < unmeasured_lossy_hy2,
            "unmeasured healthy tls-stealth ({unmeasured_healthy_tls:?}) must beat unmeasured lossy quic-hy2 ({unmeasured_lossy_hy2:?})"
        );
    }

    #[test]
    fn upgrade_cooldown_advances_exponentially_and_clears_on_context_change() {
        let mut tracker = UpgradeCooldownTracker::new();
        let base = Instant::now();
        let peer_id = 42;
        let url = "quic-hy2://203.0.113.9:11014";

        assert!(!tracker.sync_context("wan:quic-hy2,tcp", 0x1111));

        let mut now = base;
        for expected_secs in [15u64, 30, 60, 120, 300, 300] {
            assert!(!tracker.is_candidate_cooled_down(peer_id, url, now));
            let delay = tracker.record_failure(peer_id, url, now);
            assert_eq!(delay, Duration::from_secs(expected_secs));
            tracker.refresh_peer_holdoff_from_candidates(peer_id, now);
            assert!(tracker.is_candidate_cooled_down(
                peer_id,
                url,
                now + Duration::from_secs(expected_secs - 1)
            ));
            assert!(
                tracker.is_peer_in_holdoff(peer_id, now + Duration::from_secs(expected_secs - 1))
            );
            now += Duration::from_secs(expected_secs);
            assert!(!tracker.is_candidate_cooled_down(peer_id, url, now));
            assert!(!tracker.is_peer_in_holdoff(peer_id, now));
        }

        // Record another failure so it is cooled down, then verify IP change clears it.
        tracker.record_failure(peer_id, url, now);
        assert!(tracker.is_candidate_cooled_down(peer_id, url, now));
        assert!(tracker.sync_context("wan:quic-hy2,tcp", 0x2222));
        assert!(!tracker.is_candidate_cooled_down(peer_id, url, now));

        // Config change also clears cooldowns.
        tracker.record_failure(peer_id, url, now);
        assert!(tracker.is_candidate_cooled_down(peer_id, url, now));
        assert!(tracker.sync_context("wan:quic,tcp", 0x2222));
        assert!(!tracker.is_candidate_cooled_down(peer_id, url, now));
    }

    #[test]
    fn partial_upgrade_preserves_higher_rank_holdoff_until_rank0_cooldown_expires() {
        let mut tracker = UpgradeCooldownTracker::new();
        let peer_id = 77;
        let now = Instant::now();
        tracker.sync_context("quic-hy2,tls-stealth,tcp", 0x3333);

        let hy2_url = "quic-hy2://203.0.113.9:11014";
        let tls_url = "tls-stealth://203.0.113.9:11014";

        // Rank 0 (quic-hy2) fails and enters 15s cooldown, then rank 1 (tls-stealth) succeeds
        // as a partial upgrade from rank 2 (tcp -> tls-stealth).
        let delay = tracker.record_failure(peer_id, hy2_url, now);
        assert_eq!(delay, Duration::from_secs(15));
        tracker.record_success(peer_id, tls_url);

        // Peer holdoff MUST remain active for the 15s rank-0 cooldown so the 5s scheduler
        // does not fire a wasted get_ip_list RPC while rank 0 is still cooled down.
        assert!(tracker.is_candidate_cooled_down(peer_id, hy2_url, now + Duration::from_secs(5)));
        assert!(
            tracker.is_peer_in_holdoff(peer_id, now + Duration::from_secs(5)),
            "partial rank 2 -> 1 upgrade must preserve holdoff until rank 0 cooldown expires"
        );
        assert!(tracker.is_peer_in_holdoff(peer_id, now + Duration::from_secs(14)));
        assert!(!tracker.is_peer_in_holdoff(peer_id, now + Duration::from_secs(15)));

        // Full upgrade to rank 0 clears all peer cooldowns and holdoff immediately.
        tracker.record_failure(peer_id, hy2_url, now);
        tracker.refresh_peer_holdoff_from_candidates(peer_id, now);
        assert!(tracker.is_peer_in_holdoff(peer_id, now + Duration::from_secs(5)));
        tracker.record_success(peer_id, hy2_url);
        assert!(!tracker.is_candidate_cooled_down(peer_id, hy2_url, now));
        assert!(!tracker.is_peer_in_holdoff(peer_id, now));
    }

    #[test]
    fn quic_hy2_outage_failback_resists_moderate_qos_loss_until_real_blackout() {
        let policy = TransportPriority::parse("quic-hy2,tls-stealth,tcp").unwrap();
        let healthy_tls =
            policy.conn_selection_key_with_health("tls-stealth", 136_000, false, 136_000, 0, 0);

        for (loss_pct, consecutive) in [(5, 0), (11, 0), (25, 1), (35, 2), (45, 3)] {
            let hy2_key = policy.conn_selection_key_with_health(
                "quic-hy2",
                136_000,
                false,
                136_000,
                loss_pct,
                consecutive,
            );
            assert!(
                hy2_key < healthy_tls,
                "quic-hy2 at loss={loss_pct}% consecutive={consecutive} ({hy2_key:?}) must stay selected ahead of tls-stealth ({healthy_tls:?})"
            );
        }

        for (loss_pct, consecutive) in [(20, 4), (55, 2), (75, 0)] {
            let blackholed_hy2 = policy.conn_selection_key_with_health(
                "quic-hy2",
                136_000,
                false,
                136_000,
                loss_pct,
                consecutive,
            );
            assert!(
                healthy_tls < blackholed_hy2,
                "healthy tls-stealth ({healthy_tls:?}) must outrank genuinely blackholed/collapsed quic-hy2 at loss={loss_pct}% consecutive={consecutive} ({blackholed_hy2:?})"
            );
        }
    }
}
