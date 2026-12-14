//! Static configuration schema plus the live runtime configuration store.

#[cfg(feature = "web-client")]
pub mod api;
#[cfg(any(feature = "web-client", feature = "browser-config"))]
pub mod api_input;
#[cfg(all(
    feature = "browser-config",
    target_arch = "wasm32",
    target_os = "unknown"
))]
mod browser;
mod dhcp;
pub mod dns;
mod encryption;
pub mod gateway;
pub mod memory_tier;
pub mod peers;
pub mod runtime;
pub mod toml;

pub use dhcp::DhcpConfig;
pub(crate) use dhcp::valid_ipv6_subnet;
pub use encryption::EncryptionAlgorithm;
pub use memory_tier::MemoryTier;

pub(crate) const DEFAULT_UDP_STUN_SERVERS: &[&str] = &[
    "txt:stun.easytier.cn",
    "stun.miwifi.com",
    "stun.chat.bilibili.com",
    "stun.hitv.com",
];
pub(crate) const DEFAULT_TCP_STUN_SERVERS: &[&str] = &[
    "txt:stun-tcp.easytier.cn",
    "stun.hot-chilli.net",
    "stun.fitauto.ru",
    "fwa.lifesizecloud.com",
    "global.turn.twilio.com",
    "turn.cloudflare.com",
    "stun.voip.blackberry.com",
    "stun.radiojar.com",
];
pub(crate) const DEFAULT_UDP_V6_STUN_SERVERS: &[&str] = &["txt:stun-v6.easytier.cn"];
pub(crate) const DEFAULT_TCP_V6_STUN_SERVERS: &[&str] = &["txt:stun-tcp-v6.easytier.cn"];

pub(crate) fn default_stun_servers(servers: &[&str]) -> Vec<String> {
    servers.iter().map(ToString::to_string).collect()
}

use std::{
    collections::{BTreeSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    net::IpAddr,
};

use anyhow::Context as _;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use easytier_proto::{CollectionExt, common as common_pb, core_config as pb};
use optionize::Optionizable;
use serde::{Deserialize, Serialize};
use url::Url;

pub type PeerId = u32;

pub type NetworkSecretDigest = [u8; 32];

/// Host capabilities used by the portable mapped-listener validation rule.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MappedListenerPolicy {
    implicit_port_schemes: BTreeSet<String>,
}

impl MappedListenerPolicy {
    pub fn new<I, S>(implicit_port_schemes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            implicit_port_schemes: implicit_port_schemes
                .into_iter()
                .map(Into::into)
                .map(|scheme: String| scheme.to_ascii_lowercase())
                .collect(),
        }
    }

    pub fn validate(&self, url: &Url) -> anyhow::Result<()> {
        if url.port().is_none() && !self.implicit_port_schemes.contains(url.scheme()) {
            anyhow::bail!("mapped listener port is missing: {}", url);
        }

        Ok(())
    }

    pub fn parse_urls(&self, mapped_listeners: &[String]) -> anyhow::Result<Vec<Url>> {
        mapped_listeners
            .iter()
            .map(|value| {
                let url: Url = value
                    .parse()
                    .with_context(|| format!("mapped listener is not a valid url: {}", value))?;
                self.validate(&url)?;
                Ok(url)
            })
            .collect()
    }
}

/// Completes and validates the portable secure-mode key configuration.
pub fn normalize_secure_mode_config(
    mut config: common_pb::SecureModeConfig,
) -> anyhow::Result<common_pb::SecureModeConfig> {
    if !config.enabled {
        return Ok(config);
    }

    let private_key = if config.local_private_key.is_none() {
        let private = x25519_dalek::StaticSecret::random_from_rng(rand::rngs::OsRng);
        config.local_private_key = Some(BASE64_STANDARD.encode(private.as_bytes()));
        private
    } else {
        config.private_key()?
    };
    let generated_public_key = x25519_dalek::PublicKey::from(&private_key);
    let generated_public_key = BASE64_STANDARD.encode(generated_public_key.as_bytes());

    match config.local_public_key.as_ref() {
        None => config.local_public_key = Some(generated_public_key),
        Some(configured_public_key) => {
            config.public_key()?;
            if configured_public_key != &generated_public_key {
                anyhow::bail!(
                    "local public key {} does not match generated public key {}",
                    configured_public_key,
                    generated_public_key
                );
            }
        }
    }

    Ok(config)
}

/// Validates portable flag invariants shared across CLI, TOML, API, and hot patches.
pub fn validate_flags(flags: &common_pb::Flags) -> anyhow::Result<()> {
    crate::connectivity::transport_priority::TransportPriority::parse(&flags.transport_priority)?;

    let stealth_mode = flags.stealth_mode.trim();
    if !stealth_mode.is_empty()
        && !stealth_mode.eq_ignore_ascii_case("auto")
        && !stealth_mode.eq_ignore_ascii_case("h3")
        && !stealth_mode.eq_ignore_ascii_case("salamander")
    {
        anyhow::bail!(
            "invalid stealth_mode '{}'; expected auto, h3, or salamander",
            stealth_mode
        );
    }

    let quic_hy2_profile = flags.quic_hy2_profile.trim();
    if !quic_hy2_profile.is_empty()
        && !quic_hy2_profile.eq_ignore_ascii_case("auto")
        && !quic_hy2_profile.eq_ignore_ascii_case("baseline")
        && !quic_hy2_profile.eq_ignore_ascii_case("jitter-bbr")
        && !quic_hy2_profile.eq_ignore_ascii_case("jitter-bbr-fixed-mtu")
        && !quic_hy2_profile.eq_ignore_ascii_case("jitter-cubic")
        && !quic_hy2_profile.eq_ignore_ascii_case("jitter-brutal")
        && !quic_hy2_profile.eq_ignore_ascii_case("hybrid-stream")
    {
        anyhow::bail!(
            "invalid quic_hy2_profile '{}'; expected auto, baseline, jitter-bbr, jitter-bbr-fixed-mtu, jitter-cubic, jitter-brutal, or hybrid-stream",
            quic_hy2_profile
        );
    }

    let has_cert = !flags.stealth_cert_path.trim().is_empty();
    let has_key = !flags.stealth_key_path.trim().is_empty();
    if has_cert != has_key {
        anyhow::bail!(
            "stealth_cert_path and stealth_key_path must both be configured together (stealth_cert_path={}, stealth_key_path={})",
            if has_cert { "set" } else { "empty" },
            if has_key { "set" } else { "empty" }
        );
    }

    validate_stealth_fallback_addr(&flags.stealth_fallback_addr)?;

    Ok(())
}

/// Validates an optional `<host>:<port>` fallback splice target (`SocketAddr` or
/// `<hostname>:<port>` with non-empty host containing no whitespace/`/`/`?` and port `1..=65535`).
pub fn validate_stealth_fallback_addr(raw: &str) -> anyhow::Result<()> {
    let addr = raw.trim();
    if addr.is_empty() {
        return Ok(());
    }
    if addr.contains("://")
        || addr.chars().any(char::is_whitespace)
        || addr.contains(['/', '?', '#', '@'])
    {
        anyhow::bail!(
            "invalid stealth_fallback_addr '{}'; expected <host>:<port> with port 1..=65535 (no URL scheme, whitespace, '/', or '?')",
            addr
        );
    }

    if let Ok(sock_addr) = addr.parse::<std::net::SocketAddr>() {
        if sock_addr.port() == 0 {
            anyhow::bail!(
                "invalid stealth_fallback_addr '{}'; port must be in 1..=65535",
                addr
            );
        }
        return Ok(());
    }

    let (host, port_str) = if let Some(bracketed) = addr.strip_prefix('[') {
        let Some((host, port_str)) = bracketed.split_once("]:") else {
            anyhow::bail!(
                "invalid stealth_fallback_addr '{}'; expected [ipv6]:<port> or <host>:<port>",
                addr
            );
        };
        if host.contains(['[', ']']) {
            anyhow::bail!(
                "invalid stealth_fallback_addr '{}'; malformed bracketed host",
                addr
            );
        }
        (host, port_str)
    } else {
        let Some((host, port_str)) = addr.rsplit_once(':') else {
            anyhow::bail!(
                "invalid stealth_fallback_addr '{}'; missing :<port> (expected <host>:<port>)",
                addr
            );
        };
        if host.contains([':', '[', ']']) {
            anyhow::bail!(
                "invalid stealth_fallback_addr '{}'; IPv6 literals must be bracketed as [ipv6]:<port>",
                addr
            );
        }
        (host, port_str)
    };

    if host.is_empty() || host.chars().any(char::is_control) {
        anyhow::bail!(
            "invalid stealth_fallback_addr '{}'; host must be non-empty",
            addr
        );
    }
    let Ok(port) = port_str.parse::<u16>() else {
        anyhow::bail!(
            "invalid stealth_fallback_addr '{}'; port '{}' is not in 1..=65535",
            addr,
            port_str
        );
    };
    if port == 0 {
        anyhow::bail!(
            "invalid stealth_fallback_addr '{}'; port must be in 1..=65535",
            addr
        );
    }

    Ok(())
}

/// Parses and validates a SOCKS5 listener specification accepted by CLI `--socks5`,
/// management `NetworkConfig.socks5_proxy`, and TOML `socks5_proxy`:
/// - bare port (`"1080"` -> `socks5://0.0.0.0:1080`, or `socks5://[::]:1080` when `prefer_ipv6_bind`),
/// - `<ip>:<port>` (`"127.0.0.1:1080"`, `"[::1]:1080"`),
/// - `[user:pass@]<ip>:<port>`, or
/// - `socks5://[user:pass@]<ip>:<port>` (validating UTF-8 percent-decoded RFC 1929 credentials).
pub fn parse_socks5_portal_url(raw: &str, prefer_ipv6_bind: bool) -> anyhow::Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("socks5 portal address cannot be empty");
    }
    if let Ok(port) = trimmed.parse::<u16>() {
        let host = if prefer_ipv6_bind { "[::]" } else { "0.0.0.0" };
        return Ok(Url::parse(&format!("socks5://{host}:{port}"))?);
    }
    if let Ok(addr) = trimmed.parse::<std::net::SocketAddr>() {
        return Ok(Url::parse(&format!("socks5://{addr}"))?);
    }
    let candidate = if !trimmed.contains("://") && trimmed.contains('@') {
        std::borrow::Cow::Owned(format!("socks5://{trimmed}"))
    } else {
        std::borrow::Cow::Borrowed(trimmed)
    };
    let url = Url::parse(&candidate)
        .with_context(|| format!("invalid socks5 portal address: {trimmed}"))?;
    if !url.scheme().eq_ignore_ascii_case("socks5") {
        anyhow::bail!("socks5 portal URL must use socks5:// scheme: {trimmed}");
    }
    if (!url.path().is_empty() && url.path() != "/")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        anyhow::bail!(
            "socks5 portal URL must not include a path, query, or fragment (percent-encode '/', '?', and '#' in credentials): {trimmed}"
        );
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("socks5 portal URL missing host: {trimmed}"))?;
    let port = url
        .port()
        .ok_or_else(|| anyhow::anyhow!("socks5 portal URL missing port: {trimmed}"))?;
    let _: std::net::SocketAddr = format!("{host}:{port}")
        .parse()
        .with_context(|| format!("invalid socks5 bind socket address in {trimmed}"))?;

    if !url.username().is_empty() || url.password().is_some() {
        let username = percent_encoding::percent_decode_str(url.username())
            .decode_utf8()
            .map_err(|error| {
                anyhow::anyhow!("invalid socks5 portal username encoding in {trimmed}: {error}")
            })?;
        let password = url
            .password()
            .map(|raw_pw| percent_encoding::percent_decode_str(raw_pw).decode_utf8())
            .transpose()
            .map_err(|error| {
                anyhow::anyhow!("invalid socks5 portal password encoding in {trimmed}: {error}")
            })?
            .unwrap_or_default();
        anyhow::ensure!(
            (1..=255).contains(&username.len()) && (1..=255).contains(&password.len()),
            "socks5 portal username and password must both be 1..=255 bytes in {trimmed}"
        );
    }

    Ok(url)
}

/// Emits high-visibility security/downgrade warnings when `StealthFirst` posture is combined
/// with unmasked vanilla listeners, or when stealth listeners are active with an empty
/// `network_secret`.
pub fn warn_stealth_posture_hazards(
    flags: &common_pb::Flags,
    listeners: &[Url],
    network_secret: Option<&str>,
) {
    let priority = crate::connectivity::transport_priority::TransportPriority::parse_or_default(
        &flags.transport_priority,
    );

    let has_stealth = listeners
        .iter()
        .any(|u| crate::connectivity::transport_priority::is_stealth_scheme(u.scheme()));
    let has_unmasked = listeners.iter().any(|u| {
        let scheme = crate::connectivity::transport_priority::normalize_tunnel_scheme(u.scheme());
        !crate::connectivity::transport_priority::is_stealth_scheme(scheme)
            && !scheme.eq_ignore_ascii_case("ring")
            && !scheme.eq_ignore_ascii_case("unix")
    });

    if priority.is_stealth_first() && has_unmasked {
        tracing::warn!(
            target: "easytier::config",
            has_stealth,
            "stealth-first posture is active while unmasked vanilla listeners are configured; active probes on non-stealth ports can reveal EasyTier signatures unless --transport-priority auto, stealth-fallback, or compatibility-first is selected"
        );
    }

    if has_stealth && network_secret.map(str::trim).unwrap_or("").is_empty() {
        tracing::warn!(
            target: "easytier::config",
            posture = ?priority.posture(),
            "stealth listeners are active with an empty network_secret; anyone who knows network_name can authenticate to stealth endpoints"
        );
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkIdentity {
    pub network_name: String,
    pub network_secret: Option<String>,
    pub network_secret_digest: Option<NetworkSecretDigest>,
}

impl NetworkIdentity {
    pub fn new(network_name: String, network_secret: String) -> Self {
        Self {
            network_secret_digest: Some(network_secret_digest(&network_name, &network_secret)),
            network_name,
            network_secret: Some(network_secret),
        }
    }

    pub fn new_credential(network_name: String) -> Self {
        Self {
            network_name,
            network_secret: None,
            network_secret_digest: None,
        }
    }

    pub fn secret_digest(&self) -> Option<NetworkSecretDigest> {
        if self.network_secret_digest.is_some() {
            self.network_secret_digest
        } else if let Some(network_secret) = &self.network_secret {
            let mut network_secret_digest = [0u8; 32];
            generate_digest_from_str(
                &self.network_name,
                network_secret,
                &mut network_secret_digest,
            );
            Some(network_secret_digest)
        } else {
            None
        }
    }

    pub fn with_secret_digest(mut self) -> Self {
        self.network_secret_digest = self.secret_digest();
        self
    }
}

#[derive(Eq, PartialEq, Hash)]
struct NetworkIdentityWithOnlyDigest {
    network_name: String,
    network_secret_digest: Option<NetworkSecretDigest>,
}

fn generate_digest_from_str(str1: &str, str2: &str, digest: &mut [u8]) {
    let mut hasher = DefaultHasher::new();
    hasher.write(str1.as_bytes());
    hasher.write(str2.as_bytes());

    assert_eq!(digest.len() % 8, 0, "digest length must be multiple of 8");

    let shard_count = digest.len() / 8;
    for i in 0..shard_count {
        digest[i * 8..(i + 1) * 8].copy_from_slice(&hasher.finish().to_be_bytes());
        hasher.write(&digest[..(i + 1) * 8]);
    }
}

fn network_secret_digest(network_name: &str, network_secret: &str) -> NetworkSecretDigest {
    let mut digest = [0u8; 32];
    generate_digest_from_str(network_name, network_secret, &mut digest);
    digest
}

impl From<NetworkIdentity> for NetworkIdentityWithOnlyDigest {
    fn from(identity: NetworkIdentity) -> Self {
        Self {
            network_secret_digest: identity.secret_digest(),
            network_name: identity.network_name,
        }
    }
}

impl PartialEq for NetworkIdentity {
    fn eq(&self, other: &Self) -> bool {
        let self_with_digest = NetworkIdentityWithOnlyDigest::from(self.clone());
        let other_with_digest = NetworkIdentityWithOnlyDigest::from(other.clone());
        self_with_digest == other_with_digest
    }
}

impl Eq for NetworkIdentity {}

impl Hash for NetworkIdentity {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let self_with_digest = NetworkIdentityWithOnlyDigest::from(self.clone());
        self_with_digest.hash(state);
    }
}

impl Default for NetworkIdentity {
    fn default() -> Self {
        Self::new("default".to_string(), "".to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CoreConfig {
    pub node: NodeConfig,
    pub routes: RouteConfig,
    pub peer_policy: PeerPolicyConfig,
    pub traffic: TrafficConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NodeConfig {
    pub peer_id: Option<PeerId>,
    pub instance_id: Option<[u8; 16]>,
    pub hostname: Option<String>,
    pub network_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RouteConfig {
    pub ipv4: Option<IpPrefix>,
    pub ipv6: Option<IpPrefix>,
    pub advertised_routes: Vec<IpPrefix>,
    pub proxy_networks: Vec<ProxyNetworkConfig>,
    pub foreign_networks: Vec<ForeignNetworkConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpPrefix {
    pub address: IpAddr,
    pub prefix_len: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyNetworkConfig {
    pub real: IpPrefix,
    pub mapped: Option<IpPrefix>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignNetworkConfig {
    pub name: String,
    pub cidrs: Vec<IpPrefix>,
}

#[optionize::optionized]
#[optionize(object = pb::PeerPolicyConfig)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPolicyConfig {
    pub p2p_enabled: bool,
    pub relay_peer_rpc: bool,
    pub relay_data: bool,
    pub latency_first: bool,
    pub encryption_required: bool,
}

impl Default for PeerPolicyConfig {
    fn default() -> Self {
        Self {
            p2p_enabled: true,
            relay_peer_rpc: false,
            relay_data: true,
            latency_first: false,
            encryption_required: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct P2pPolicyFlags {
    pub disable_udp_hole_punching: bool,
    pub disable_sym_hole_punching: bool,
    pub disable_upnp: bool,
    pub lazy_p2p: bool,
    pub disable_p2p: bool,
    pub need_p2p: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TrafficConfig {
    pub mtu: Option<u16>,
    pub instance_recv_bps_limit: Option<u64>,
    pub foreign_relay_bps_limit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("missing required field: {0}")]
    MissingField(&'static str),
    #[error("invalid IPv4 prefix length: {0}")]
    InvalidIpv4Prefix(u8),
    #[error("invalid IPv6 prefix length: {0}")]
    InvalidIpv6Prefix(u8),
    #[error("invalid MTU: {0}")]
    InvalidMtu(u32),
}

impl IpPrefix {
    pub fn new(address: IpAddr, prefix_len: u8) -> Result<Self, ConfigError> {
        match address {
            IpAddr::V4(_) if prefix_len <= 32 => Ok(Self {
                address,
                prefix_len,
            }),
            IpAddr::V4(_) => Err(ConfigError::InvalidIpv4Prefix(prefix_len)),
            IpAddr::V6(_) if prefix_len <= 128 => Ok(Self {
                address,
                prefix_len,
            }),
            IpAddr::V6(_) => Err(ConfigError::InvalidIpv6Prefix(prefix_len)),
        }
    }
}

impl TryFrom<pb::CoreConfig> for CoreConfig {
    type Error = ConfigError;

    fn try_from(value: pb::CoreConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            node: value
                .node
                .map(TryInto::try_into)
                .transpose()?
                .unwrap_or_default(),
            routes: value
                .routes
                .map(TryInto::try_into)
                .transpose()?
                .unwrap_or_default(),
            peer_policy: value.peer_policy.map(Into::into).unwrap_or_default(),
            traffic: value
                .traffic
                .map(TryInto::try_into)
                .transpose()?
                .unwrap_or_default(),
        })
    }
}

impl From<CoreConfig> for pb::CoreConfig {
    fn from(value: CoreConfig) -> Self {
        Self {
            node: Some(value.node.into()),
            routes: Some(value.routes.into()),
            peer_policy: Some(value.peer_policy.into()),
            traffic: Some(value.traffic.into()),
        }
    }
}

impl TryFrom<pb::NodeConfig> for NodeConfig {
    type Error = ConfigError;

    fn try_from(value: pb::NodeConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            peer_id: value.peer_id,
            instance_id: value.instance_id.map(uuid_to_bytes),
            hostname: value.hostname,
            network_name: value.network_name,
        })
    }
}

impl From<NodeConfig> for pb::NodeConfig {
    fn from(value: NodeConfig) -> Self {
        Self {
            peer_id: value.peer_id,
            instance_id: value.instance_id.map(uuid_from_bytes),
            hostname: value.hostname,
            network_name: value.network_name,
        }
    }
}

impl TryFrom<pb::RouteConfig> for RouteConfig {
    type Error = ConfigError;

    fn try_from(value: pb::RouteConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            ipv4: value.ipv4.map(TryInto::try_into).transpose()?,
            ipv6: value.ipv6.map(TryInto::try_into).transpose()?,
            advertised_routes: value.advertised_routes.try_convert()?,
            proxy_networks: value.proxy_networks.try_convert()?,
            foreign_networks: value.foreign_networks.try_convert()?,
        })
    }
}

impl From<RouteConfig> for pb::RouteConfig {
    fn from(value: RouteConfig) -> Self {
        Self {
            ipv4: value.ipv4.map(Into::into),
            ipv6: value.ipv6.map(Into::into),
            advertised_routes: value.advertised_routes.convert(),
            proxy_networks: value.proxy_networks.convert(),
            foreign_networks: value.foreign_networks.convert(),
        }
    }
}

impl TryFrom<pb::IpPrefix> for IpPrefix {
    type Error = ConfigError;

    fn try_from(value: pb::IpPrefix) -> Result<Self, Self::Error> {
        let address = pb_ip_addr_to_std(
            value
                .address
                .ok_or(ConfigError::MissingField("IpPrefix.address"))?,
        )?;
        let prefix_len = u8::try_from(value.prefix_len)
            .map_err(|_| invalid_prefix_for_address(address, value.prefix_len))?;
        Self::new(address, prefix_len)
    }
}

impl<'m> TryFrom<&'m pb::IpPrefix> for IpPrefix {
    type Error = ConfigError;

    fn try_from(value: &'m pb::IpPrefix) -> Result<Self, Self::Error> {
        (*value).try_into()
    }
}

impl From<IpPrefix> for pb::IpPrefix {
    fn from(value: IpPrefix) -> Self {
        Self {
            address: Some(value.address.into()),
            prefix_len: value.prefix_len.into(),
        }
    }
}

impl TryFrom<pb::ProxyNetworkConfig> for ProxyNetworkConfig {
    type Error = ConfigError;

    fn try_from(value: pb::ProxyNetworkConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            real: value
                .real
                .ok_or(ConfigError::MissingField("ProxyNetworkConfig.real"))?
                .try_into()?,
            mapped: value.mapped.map(TryInto::try_into).transpose()?,
        })
    }
}

impl<'m> TryFrom<&'m pb::ProxyNetworkConfig> for ProxyNetworkConfig {
    type Error = ConfigError;

    fn try_from(value: &'m pb::ProxyNetworkConfig) -> Result<Self, Self::Error> {
        (*value).try_into()
    }
}

impl From<ProxyNetworkConfig> for pb::ProxyNetworkConfig {
    fn from(value: ProxyNetworkConfig) -> Self {
        Self {
            real: Some(value.real.into()),
            mapped: value.mapped.map(Into::into),
        }
    }
}

impl TryFrom<pb::ForeignNetworkConfig> for ForeignNetworkConfig {
    type Error = ConfigError;

    fn try_from(value: pb::ForeignNetworkConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            name: value.name,
            cidrs: value.cidrs.try_convert()?,
        })
    }
}

impl<'m> TryFrom<&'m pb::ForeignNetworkConfig> for ForeignNetworkConfig {
    type Error = ConfigError;

    fn try_from(value: &'m pb::ForeignNetworkConfig) -> Result<Self, Self::Error> {
        value.clone().try_into()
    }
}

impl From<ForeignNetworkConfig> for pb::ForeignNetworkConfig {
    fn from(value: ForeignNetworkConfig) -> Self {
        Self {
            name: value.name,
            cidrs: value.cidrs.convert(),
        }
    }
}

impl From<pb::PeerPolicyConfig> for PeerPolicyConfig {
    fn from(value: pb::PeerPolicyConfig) -> Self {
        let mut config = Self::default();
        config.load(value);
        config
    }
}

impl From<PeerPolicyConfig> for pb::PeerPolicyConfig {
    fn from(value: PeerPolicyConfig) -> Self {
        value.downgrade()
    }
}

impl TryFrom<pb::TrafficConfig> for TrafficConfig {
    type Error = ConfigError;

    fn try_from(value: pb::TrafficConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            mtu: value
                .mtu
                .map(|mtu| u16::try_from(mtu).map_err(|_| ConfigError::InvalidMtu(mtu)))
                .transpose()?,
            instance_recv_bps_limit: value.instance_recv_bps_limit,
            foreign_relay_bps_limit: value.foreign_relay_bps_limit,
        })
    }
}

impl From<TrafficConfig> for pb::TrafficConfig {
    fn from(value: TrafficConfig) -> Self {
        Self {
            mtu: value.mtu.map(Into::into),
            instance_recv_bps_limit: value.instance_recv_bps_limit,
            foreign_relay_bps_limit: value.foreign_relay_bps_limit,
        }
    }
}

fn pb_ip_addr_to_std(value: common_pb::IpAddr) -> Result<IpAddr, ConfigError> {
    match value.ip.ok_or(ConfigError::MissingField("IpAddr.ip"))? {
        common_pb::ip_addr::Ip::Ipv4(addr) => Ok(IpAddr::V4(addr.into())),
        common_pb::ip_addr::Ip::Ipv6(addr) => Ok(IpAddr::V6(addr.into())),
    }
}

fn invalid_prefix_for_address(address: IpAddr, prefix_len: u32) -> ConfigError {
    let prefix_len = u8::try_from(prefix_len).unwrap_or(u8::MAX);
    match address {
        IpAddr::V4(_) => ConfigError::InvalidIpv4Prefix(prefix_len),
        IpAddr::V6(_) => ConfigError::InvalidIpv6Prefix(prefix_len),
    }
}

fn uuid_to_bytes(value: common_pb::Uuid) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[0..4].copy_from_slice(&value.part1.to_be_bytes());
    bytes[4..8].copy_from_slice(&value.part2.to_be_bytes());
    bytes[8..12].copy_from_slice(&value.part3.to_be_bytes());
    bytes[12..16].copy_from_slice(&value.part4.to_be_bytes());
    bytes
}

fn uuid_from_bytes(bytes: [u8; 16]) -> common_pb::Uuid {
    common_pb::Uuid {
        part1: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        part2: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        part3: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
        part4: u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::prelude::BASE64_STANDARD;
    use x25519_dalek::{PublicKey, StaticSecret};

    fn digest(network_name: &str, network_secret: &str) -> NetworkSecretDigest {
        let mut digest = [0u8; 32];
        generate_digest_from_str(network_name, network_secret, &mut digest);
        digest
    }

    #[test]
    fn network_identity_matches_secret_to_digest_identity() {
        let local = NetworkIdentity {
            network_name: "net".to_string(),
            network_secret: Some("secret".to_string()),
            network_secret_digest: None,
        };
        let remote = NetworkIdentity {
            network_name: "net".to_string(),
            network_secret: None,
            network_secret_digest: Some(digest("net", "secret")),
        };

        assert_eq!(local, remote);
    }

    #[test]
    fn network_identity_rejects_different_digest() {
        let local = NetworkIdentity {
            network_name: "net".to_string(),
            network_secret: Some("secret".to_string()),
            network_secret_digest: None,
        };
        let remote = NetworkIdentity {
            network_name: "net".to_string(),
            network_secret: None,
            network_secret_digest: Some(digest("net", "other")),
        };

        assert_ne!(local, remote);
    }

    #[test]
    fn network_identity_equal_values_have_equal_hash() {
        let local = NetworkIdentity {
            network_name: "net".to_string(),
            network_secret: Some("secret".to_string()),
            network_secret_digest: None,
        };
        let remote = NetworkIdentity {
            network_name: "net".to_string(),
            network_secret: None,
            network_secret_digest: Some(digest("net", "secret")),
        };
        let mut local_hasher = DefaultHasher::new();
        let mut remote_hasher = DefaultHasher::new();

        local.hash(&mut local_hasher);
        remote.hash(&mut remote_hasher);

        assert_eq!(local_hasher.finish(), remote_hasher.finish());
    }

    #[test]
    fn network_identity_derives_digest_from_plaintext_secret() {
        let identity = NetworkIdentity {
            network_name: "net".to_string(),
            network_secret: Some("secret".to_string()),
            network_secret_digest: None,
        };

        assert_eq!(identity.secret_digest(), Some(digest("net", "secret")));
    }

    #[test]
    fn network_identity_default_matches_native_default_network() {
        assert_eq!(
            NetworkIdentity::default(),
            NetworkIdentity::new("default".to_string(), "".to_string())
        );
    }

    #[test]
    fn mapped_listener_policy_uses_explicit_host_capabilities() {
        let policy = MappedListenerPolicy::new(["tcp", "ws", "wss"]);
        let parsed = policy
            .parse_urls(&[
                "tcp://127.0.0.1".to_string(),
                "ws://example.com".to_string(),
                "wss://example.com/path".to_string(),
                "ring://peer-id:1000".to_string(),
            ])
            .unwrap();

        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].scheme(), "tcp");
        assert_eq!(parsed[1].scheme(), "ws");
        assert_eq!(parsed[2].scheme(), "wss");
        assert_eq!(parsed[3].port(), Some(1000));

        let error = policy
            .parse_urls(&["ring://peer-id".to_string()])
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("mapped listener port is missing")
        );
    }

    #[test]
    fn secure_mode_normalization_generates_missing_key_pair() {
        let normalized = normalize_secure_mode_config(common_pb::SecureModeConfig {
            enabled: true,
            local_private_key: None,
            local_public_key: None,
        })
        .unwrap();

        let private_key = normalized.private_key().unwrap();
        let public_key = normalized.public_key().unwrap();
        assert_eq!(public_key, PublicKey::from(&private_key));
    }

    #[test]
    fn secure_mode_normalization_preserves_existing_key_configuration() {
        let private_key = StaticSecret::from([7; 32]);
        let public_key = PublicKey::from(&private_key);
        let config = common_pb::SecureModeConfig {
            enabled: true,
            local_private_key: Some(BASE64_STANDARD.encode(private_key.as_bytes())),
            local_public_key: Some(BASE64_STANDARD.encode(public_key.as_bytes())),
        };

        assert_eq!(
            normalize_secure_mode_config(config.clone()).unwrap(),
            config
        );
    }

    #[test]
    fn secure_mode_normalization_rejects_mismatched_public_key() {
        let private_key = StaticSecret::from([7; 32]);
        let other_public_key = PublicKey::from(&StaticSecret::from([9; 32]));
        let error = normalize_secure_mode_config(common_pb::SecureModeConfig {
            enabled: true,
            local_private_key: Some(BASE64_STANDARD.encode(private_key.as_bytes())),
            local_public_key: Some(BASE64_STANDARD.encode(other_public_key.as_bytes())),
        })
        .unwrap_err()
        .to_string();

        assert!(
            error.contains("does not match generated public key"),
            "{error}"
        );
    }

    #[test]
    fn disabled_secure_mode_does_not_validate_keys() {
        let config = common_pb::SecureModeConfig {
            enabled: false,
            local_private_key: Some("not-base64".to_string()),
            local_public_key: Some("not-base64".to_string()),
        };

        assert_eq!(
            normalize_secure_mode_config(config.clone()).unwrap(),
            config
        );
    }

    #[test]
    fn validates_ip_prefix_lengths() {
        assert!(IpPrefix::new("10.0.0.1".parse().unwrap(), 24).is_ok());
        assert_eq!(
            IpPrefix::new("10.0.0.1".parse().unwrap(), 33),
            Err(ConfigError::InvalidIpv4Prefix(33))
        );
        assert!(IpPrefix::new("2001:db8::1".parse().unwrap(), 64).is_ok());
        assert_eq!(
            IpPrefix::new("2001:db8::1".parse().unwrap(), 129),
            Err(ConfigError::InvalidIpv6Prefix(129))
        );
    }

    #[test]
    fn converts_core_config_from_proto_defaults() {
        let config = CoreConfig::try_from(pb::CoreConfig {
            node: Some(pb::NodeConfig {
                peer_id: Some(7),
                instance_id: None,
                hostname: Some("node-a".to_string()),
                network_name: "net".to_string(),
            }),
            routes: None,
            peer_policy: None,
            traffic: Some(pb::TrafficConfig {
                mtu: Some(1380),
                instance_recv_bps_limit: Some(100),
                foreign_relay_bps_limit: None,
            }),
        })
        .unwrap();

        assert_eq!(config.node.peer_id, Some(7));
        assert_eq!(config.node.hostname.as_deref(), Some("node-a"));
        assert!(config.peer_policy.p2p_enabled);
        assert_eq!(config.traffic.mtu, Some(1380));
    }

    #[test]
    fn converts_ip_prefix_round_trip() {
        let prefix = IpPrefix::new("10.1.0.1".parse().unwrap(), 16).unwrap();
        let pb: pb::IpPrefix = prefix.clone().into();
        assert_eq!(IpPrefix::try_from(pb).unwrap(), prefix);
    }

    #[test]
    fn validate_flags_rejects_invalid_priority_and_partial_cert_pair() {
        let mut flags = common_pb::Flags::default();
        assert!(validate_flags(&flags).is_ok());

        flags.transport_priority = "not-a-scheme".to_owned();
        assert!(validate_flags(&flags).is_err());

        flags.transport_priority = "stealth-first".to_owned();
        flags.stealth_cert_path = "/tmp/cert.pem".to_owned();
        assert!(validate_flags(&flags).is_err());

        flags.stealth_cert_path.clear();
        flags.stealth_key_path = "/tmp/key.pem".to_owned();
        assert!(validate_flags(&flags).is_err());

        flags.stealth_cert_path = "/tmp/cert.pem".to_owned();
        assert!(validate_flags(&flags).is_ok());

        for valid_mode in ["", "  ", "auto", "H3", "salamander", " Salamander "] {
            let f = common_pb::Flags {
                stealth_mode: valid_mode.to_owned(),
                ..Default::default()
            };
            assert!(
                validate_flags(&f).is_ok(),
                "expected valid stealth_mode '{valid_mode}'"
            );
        }
        for invalid_mode in ["salmander", "obfs", "quic"] {
            let f = common_pb::Flags {
                stealth_mode: invalid_mode.to_owned(),
                ..Default::default()
            };
            assert!(
                validate_flags(&f).is_err(),
                "expected invalid stealth_mode '{invalid_mode}'"
            );
        }

        for valid_profile in [
            "",
            "  ",
            "auto",
            "AUTO",
            "baseline",
            "jitter-bbr",
            "jitter-bbr-fixed-mtu",
            "jitter-cubic",
            "jitter-brutal",
            "HYBRID-STREAM",
        ] {
            let f = common_pb::Flags {
                quic_hy2_profile: valid_profile.to_owned(),
                ..Default::default()
            };
            assert!(
                validate_flags(&f).is_ok(),
                "expected valid quic_hy2_profile '{valid_profile}'"
            );
        }
        for invalid_profile in ["unknown", "bbr", "jitter_bbr"] {
            let f = common_pb::Flags {
                quic_hy2_profile: invalid_profile.to_owned(),
                ..Default::default()
            };
            assert!(
                validate_flags(&f).is_err(),
                "expected invalid quic_hy2_profile '{invalid_profile}'"
            );
        }

        for valid_fallback in [
            "",
            "   ",
            "127.0.0.1:8080",
            " 127.0.0.1:443 ",
            "[::1]:8080",
            "[2001:db8::1]:8443",
            "localhost:8080",
            "nginx.example.com:80",
        ] {
            let f = common_pb::Flags {
                stealth_fallback_addr: valid_fallback.to_owned(),
                ..Default::default()
            };
            assert!(
                validate_flags(&f).is_ok(),
                "expected valid stealth_fallback_addr '{valid_fallback}'"
            );
        }

        for invalid_fallback in [
            "127.0.0.1",
            "127.0.0.1:0",
            "[::1]:0",
            "[::1]",
            "2001:db8::1:8080",
            "http://127.0.0.1:8080",
            "https://example.com:443",
            "bad host:80",
            "127.0.0.1:8080/path",
            "127.0.0.1:8080?x=1",
            ":8080",
            "localhost:65536",
            "localhost:abc",
        ] {
            let f = common_pb::Flags {
                stealth_fallback_addr: invalid_fallback.to_owned(),
                ..Default::default()
            };
            assert!(
                validate_flags(&f).is_err(),
                "expected invalid stealth_fallback_addr '{invalid_fallback}'"
            );
        }
    }

    #[test]
    fn warn_stealth_posture_hazards_ignores_ring_and_unix_listeners() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct CountWarnSubscriber(Arc<AtomicUsize>);

        impl tracing::Subscriber for CountWarnSubscriber {
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                metadata.target() == "easytier::config" && *metadata.level() <= tracing::Level::WARN
            }

            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }

            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }

            fn event(&self, event: &tracing::Event<'_>) {
                if event.metadata().target() == "easytier::config"
                    && *event.metadata().level() == tracing::Level::WARN
                {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }

            fn enter(&self, _span: &tracing::span::Id) {}

            fn exit(&self, _span: &tracing::span::Id) {}
        }

        let default_auto_flags = common_pb::Flags::default();
        let stealth_first_flags = common_pb::Flags {
            transport_priority: "stealth-first".to_owned(),
            ..Default::default()
        };
        let fallback_flags = common_pb::Flags {
            transport_priority: "stealth-fallback".to_owned(),
            ..Default::default()
        };
        let ring_and_unix = vec![
            "ring://00000000-0000-0000-0000-000000000001"
                .parse()
                .unwrap(),
            "unix:///tmp/easytier-test.sock".parse().unwrap(),
            "quic-hy2://0.0.0.0:11014".parse().unwrap(),
            "tls-stealth://0.0.0.0:11014".parse().unwrap(),
        ];
        let default_four_listeners = vec![
            "quic-hy2://0.0.0.0:11014".parse().unwrap(),
            "tls-stealth://0.0.0.0:11014".parse().unwrap(),
            "tcp://0.0.0.0:11010".parse().unwrap(),
            "udp://0.0.0.0:11010".parse().unwrap(),
        ];
        let warns = Arc::new(AtomicUsize::new(0));
        let dispatch = tracing::Dispatch::new(CountWarnSubscriber(warns.clone()));

        // StealthFirst with ring + unix + stealth and non-empty secret -> 0 warnings.
        tracing::dispatcher::with_default(&dispatch, || {
            warn_stealth_posture_hazards(&stealth_first_flags, &ring_and_unix, Some("secret"));
        });
        assert_eq!(warns.load(Ordering::Relaxed), 0);

        // Default auto (StealthFallback) with 4 listeners (:11014 + :11010) and secret -> 0 false-positive warnings.
        tracing::dispatcher::with_default(&dispatch, || {
            warn_stealth_posture_hazards(
                &default_auto_flags,
                &default_four_listeners,
                Some("secret"),
            );
            warn_stealth_posture_hazards(&fallback_flags, &default_four_listeners, Some("secret"));
        });
        assert_eq!(warns.load(Ordering::Relaxed), 0);

        // Vanilla-only listeners under StealthFallback with empty secret -> 0 warnings.
        let with_tcp_only = vec![
            "ring://00000000-0000-0000-0000-000000000001"
                .parse()
                .unwrap(),
            "tcp://0.0.0.0:11010".parse().unwrap(),
        ];
        tracing::dispatcher::with_default(&dispatch, || {
            warn_stealth_posture_hazards(&default_auto_flags, &with_tcp_only, Some(""));
            warn_stealth_posture_hazards(&fallback_flags, &with_tcp_only, Some(""));
        });
        assert_eq!(warns.load(Ordering::Relaxed), 0);

        // Stealth listeners with empty network_secret MUST warn under auto / stealth-fallback / stealth-first.
        tracing::dispatcher::with_default(&dispatch, || {
            warn_stealth_posture_hazards(&default_auto_flags, &default_four_listeners, Some(""));
        });
        assert_eq!(warns.load(Ordering::Relaxed), 1);

        // Unmasked listeners under StealthFirst MUST warn even with non-empty secret.
        tracing::dispatcher::with_default(&dispatch, || {
            warn_stealth_posture_hazards(&stealth_first_flags, &with_tcp_only, Some("secret"));
        });
        assert_eq!(warns.load(Ordering::Relaxed), 2);
    }
}
