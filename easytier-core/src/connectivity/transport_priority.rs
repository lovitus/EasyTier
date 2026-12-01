//! Scoped transport priority parsing, RTT-hysteresis selection, and storm-free
//! upgrade cooldown tracking for portable connectors and peer connection selection.

use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    net::{IpAddr, Ipv4Addr},
};

use url::Url;

use crate::{
    config::PeerId,
    foundation::time::{Duration, Instant},
    proto::common::TunnelInfo,
};

/// Minimum additive RTT slack (150ms) before a higher-priority path is treated as degraded.
pub const HYSTERESIS_MIN_DELTA_US: u64 = 150_000;

/// Multiplicative RTT slack (3x minimum peer RTT) before a higher-priority path is degraded.
pub const HYSTERESIS_MULTIPLIER: u64 = 3;

/// Minimum healthy lifetime of a higher-priority direct connection before pruning superseded
/// lower-priority direct connections.
pub const SUPERSEDED_DIRECT_CONN_PRUNE_AGE: Duration = Duration::from_secs(15);

/// Exponential backoff steps for failed priority-upgrade probes when a fallback direct
/// connection is already working.
pub const UPGRADE_COOLDOWN_STEPS: [Duration; 5] = [
    Duration::from_secs(60),
    Duration::from_secs(300),
    Duration::from_secs(900),
    Duration::from_secs(1800),
    Duration::from_secs(3600),
];

const MAX_UPGRADE_COOLDOWN_ENTRIES: usize = 4096;

/// Network reachability scope used by scoped transport priority lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransportScope {
    Wan,
    Lan,
}

/// Parsed transport priority policy from `flags.transport_priority`.
///
/// Supports scoped policies such as `"wan:quic-hy2,quic,wss,tcp;lan:udp,tcp"`
/// as well as unscoped policies such as `"quic-hy2,quic,tcp"`.
/// An empty policy preserves existing `default_protocol` behavior.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransportPriority {
    wan: Vec<String>,
    lan: Vec<String>,
}

impl TransportPriority {
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::default();
        }

        let mut explicit_wan: Option<Vec<String>> = None;
        let mut explicit_lan: Option<Vec<String>> = None;
        let mut fallback: Option<Vec<String>> = None;

        if !trimmed.contains(';') && !trimmed.contains(':') {
            let list = parse_scheme_list(trimmed);
            return Self {
                wan: list.clone(),
                lan: list,
            };
        }

        for clause in trimmed.split(';') {
            let clause = clause.trim();
            if clause.is_empty() {
                continue;
            }
            if let Some((scope_raw, schemes_raw)) = clause.split_once(':') {
                let scope = scope_raw.trim().to_ascii_lowercase();
                let list = parse_scheme_list(schemes_raw);
                match scope.as_str() {
                    "wan" => explicit_wan = Some(list),
                    "lan" => explicit_lan = Some(list),
                    "all" | "default" | "*" => fallback = Some(list),
                    _ => {}
                }
            } else {
                fallback = Some(parse_scheme_list(clause));
            }
        }

        Self {
            wan: explicit_wan
                .or_else(|| fallback.clone())
                .unwrap_or_default(),
            lan: explicit_lan.or(fallback).unwrap_or_default(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.wan.is_empty() && self.lan.is_empty()
    }

    pub fn schemes_for(&self, scope: TransportScope) -> &[String] {
        match scope {
            TransportScope::Wan => &self.wan,
            TransportScope::Lan => &self.lan,
        }
    }

    pub fn is_configured_for(&self, scope: TransportScope) -> bool {
        !self.schemes_for(scope).is_empty()
    }

    /// Returns the 0-based priority index (0 = highest priority) if `scheme` is listed
    /// for `scope`.
    pub fn rank(&self, scope: TransportScope, scheme: &str) -> Option<usize> {
        let normalized = normalize_tunnel_scheme(scheme);
        self.schemes_for(scope)
            .iter()
            .position(|entry| entry.eq_ignore_ascii_case(normalized))
    }

    /// Returns the 0-based priority index, or `usize::MAX` for unlisted schemes.
    pub fn effective_rank(&self, scope: TransportScope, scheme: &str) -> usize {
        self.rank(scope, scheme).unwrap_or(usize::MAX)
    }

    /// Computes a deterministic ordering key `(tier, priority_rank, latency_us)` for
    /// active peer connections.
    ///
    /// When priority is configured for `scope`:
    /// - Tier 0: measured and non-degraded (`latency_us <= max(min * 3, min + 150_000)`),
    ///   ordered by `(rank, latency_us)`.
    /// - Tier 1: measured but severely degraded, ordered by `(rank, latency_us)`.
    /// - Tier 2: unmeasured regular connections, ordered by `(rank, 0)`.
    /// - Tier 3: unmeasured hole-punched connections, ordered by `(rank, 0)`.
    pub fn conn_selection_key(
        &self,
        scope: TransportScope,
        scheme: &str,
        latency_us: u64,
        is_hole_punched: bool,
        min_positive_latency_us: u64,
    ) -> (u8, usize, u64) {
        if !self.is_configured_for(scope) {
            let tier = if latency_us > 0 {
                0
            } else if is_hole_punched {
                3
            } else {
                2
            };
            return (tier, usize::MAX, latency_us);
        }

        let rank = self.effective_rank(scope, scheme);
        if latency_us > 0 {
            if is_latency_severely_degraded(latency_us, min_positive_latency_us) {
                (1, rank, latency_us)
            } else {
                (0, rank, latency_us)
            }
        } else if is_hole_punched {
            (3, rank, 0)
        } else {
            (2, rank, 0)
        }
    }
}

fn parse_scheme_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in raw.split(',') {
        let normalized = normalize_tunnel_scheme(token).to_ascii_lowercase();
        if !normalized.is_empty() && !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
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

pub fn classify_ip_scope(ip: IpAddr) -> TransportScope {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_private() || v4.is_loopback() || v4.is_link_local() {
                TransportScope::Lan
            } else {
                TransportScope::Wan
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local() {
                TransportScope::Lan
            } else {
                TransportScope::Wan
            }
        }
    }
}

pub fn classify_url_scope(url: &Url, local_lan_ipv4s: Option<&[Ipv4Addr]>) -> TransportScope {
    let Some(host_str) = url.host_str() else {
        return TransportScope::Wan;
    };
    let trimmed_host = host_str
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host_str);
    let Ok(ip) = trimmed_host.parse::<IpAddr>() else {
        return TransportScope::Wan;
    };
    if let (IpAddr::V4(v4), Some(local_ips)) = (ip, local_lan_ipv4s)
        && v4.is_private()
        && !local_ips.is_empty()
    {
        let shares_lan_prefix = local_ips.iter().any(|local| {
            let a = local.octets();
            let b = v4.octets();
            a[0] == b[0] && a[1] == b[1]
        });
        return if shares_lan_prefix {
            TransportScope::Lan
        } else {
            TransportScope::Wan
        };
    }
    classify_ip_scope(ip)
}

pub fn classify_tunnel_scope(info: Option<&TunnelInfo>) -> TransportScope {
    let Some(info) = info else {
        return TransportScope::Wan;
    };
    let addr_url = info
        .resolved_remote_addr
        .as_ref()
        .or(info.remote_addr.as_ref())
        .and_then(|proto_url| Url::parse(&proto_url.url).ok());
    match addr_url {
        Some(url) => classify_url_scope(&url, None),
        None => TransportScope::Wan,
    }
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
        let key = UpgradeCooldownKey {
            peer_id,
            candidate: candidate.to_ascii_lowercase(),
        };
        self.entries.remove(&key);
        self.peer_holdoff_until.remove(&peer_id);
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
    fn transport_priority_parses_empty_unscoped_and_scoped_policies() {
        let empty = TransportPriority::parse("   ");
        assert!(empty.is_empty());
        assert!(!empty.is_configured_for(TransportScope::Wan));
        assert!(!empty.is_configured_for(TransportScope::Lan));

        let unscoped = TransportPriority::parse(" QUIC-HY2 , quic , tcp , quic-hy2 ");
        assert!(!unscoped.is_empty());
        assert_eq!(
            unscoped.schemes_for(TransportScope::Wan),
            &["quic-hy2", "quic", "tcp"]
        );
        assert_eq!(
            unscoped.schemes_for(TransportScope::Lan),
            &["quic-hy2", "quic", "tcp"]
        );
        assert_eq!(unscoped.rank(TransportScope::Wan, "QUIC-HY2"), Some(0));
        assert_eq!(unscoped.rank(TransportScope::Wan, "txt-quic-hy2"), Some(0));
        assert_eq!(unscoped.rank(TransportScope::Lan, "tcp"), Some(2));
        assert_eq!(unscoped.rank(TransportScope::Lan, "udp"), None);

        let scoped = TransportPriority::parse("wan:quic-hy2,quic,wss,tcp;lan:udp,tcp");
        assert_eq!(
            scoped.schemes_for(TransportScope::Wan),
            &["quic-hy2", "quic", "wss", "tcp"]
        );
        assert_eq!(scoped.schemes_for(TransportScope::Lan), &["udp", "tcp"]);
        assert_eq!(scoped.rank(TransportScope::Wan, "quic-hy2"), Some(0));
        assert_eq!(scoped.rank(TransportScope::Lan, "quic-hy2"), None);
        assert_eq!(scoped.rank(TransportScope::Lan, "udp"), Some(0));

        let wan_only = TransportPriority::parse("wan:quic-hy2,tcp");
        assert!(wan_only.is_configured_for(TransportScope::Wan));
        assert!(!wan_only.is_configured_for(TransportScope::Lan));
    }

    #[test]
    fn scope_classification_distinguishes_lan_and_wan_urls() {
        let local_ips = [Ipv4Addr::new(192, 168, 1, 10)];
        let cases = [
            ("quic-hy2://203.0.113.9:11014", TransportScope::Wan),
            ("quic-hy2://192.168.1.25:11014", TransportScope::Lan),
            ("udp://10.88.0.5:11010", TransportScope::Wan),
            ("tcp://127.0.0.1:11010", TransportScope::Lan),
            ("quic-hy2://[2001:db8::1]:11014", TransportScope::Wan),
            ("udp://[fd00::1]:11010", TransportScope::Lan),
            ("wss://relay.example.com:443", TransportScope::Wan),
        ];

        for (raw, expected) in cases {
            let url = Url::parse(raw).unwrap();
            assert_eq!(
                classify_url_scope(&url, Some(&local_ips)),
                expected,
                "url={raw}"
            );
        }
    }

    #[test]
    fn hysteresis_prefers_higher_priority_until_severely_degraded() {
        let policy = TransportPriority::parse("wan:quic-hy2,quic,tcp;lan:udp,tcp");

        // Normal load jitter: TCP 25ms, QUIC-HY2 90ms (threshold = max(75ms, 175ms) = 175ms).
        let quic_key =
            policy.conn_selection_key(TransportScope::Wan, "quic-hy2", 90_000, false, 25_000);
        let tcp_key = policy.conn_selection_key(TransportScope::Wan, "tcp", 25_000, false, 25_000);
        assert!(
            quic_key < tcp_key,
            "quic-hy2 ({quic_key:?}) must beat tcp ({tcp_key:?}) within hysteresis window"
        );

        // Severe degradation: TCP 25ms, QUIC-HY2 180ms (> 175ms threshold).
        let degraded_quic =
            policy.conn_selection_key(TransportScope::Wan, "quic-hy2", 180_000, false, 25_000);
        assert!(
            tcp_key < degraded_quic,
            "healthy tcp ({tcp_key:?}) must beat severely degraded quic-hy2 ({degraded_quic:?})"
        );

        // High-latency transoceanic link: TCP 120ms, threshold = max(360ms, 270ms) = 360ms.
        assert!(!is_latency_severely_degraded(350_000, 120_000));
        assert!(is_latency_severely_degraded(360_001, 120_000));
    }

    #[test]
    fn upgrade_cooldown_advances_exponentially_and_clears_on_context_change() {
        let mut tracker = UpgradeCooldownTracker::new();
        let base = Instant::now();
        let peer_id = 42;
        let url = "quic-hy2://203.0.113.9:11014";

        assert!(!tracker.sync_context("wan:quic-hy2,tcp", 0x1111));

        let mut now = base;
        for expected_secs in [60u64, 300, 900, 1800, 3600, 3600] {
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
}
