use std::{collections::hash_map::DefaultHasher, hash::Hasher, net::SocketAddr};

#[cfg(any(
    feature = "faketcp",
    feature = "websocket",
    feature = "wireguard",
    feature = "tls-stealth"
))]
#[cfg_attr(
    not(any(feature = "faketcp", feature = "websocket", feature = "wireguard")),
    allow(dead_code, unused_imports)
)]
use crate::common::dns::socket_addrs;
use crate::common::error::Error;
use derive_more::{From, TryInto};
#[cfg(any(
    feature = "faketcp",
    feature = "websocket",
    feature = "wireguard",
    feature = "tls-stealth"
))]
#[cfg_attr(
    not(any(feature = "faketcp", feature = "websocket", feature = "wireguard")),
    allow(dead_code, unused_imports)
)]
use easytier_core::tunnel::{IpVersion, TunnelError};
use strum::{Display, EnumString, IntoStaticStr, VariantArray};

pub mod common;
pub(crate) mod protocol;
pub mod sys_tuning;

#[cfg(any(feature = "quic", feature = "tls-stealth"))]
pub mod stealth_tls;

#[cfg(feature = "tls-stealth")]
pub mod tls_stealth;

#[cfg(feature = "wireguard")]
pub mod wireguard;

#[cfg(feature = "quic")]
pub mod quic;

#[cfg(feature = "quic")]
pub mod quic_hy2;

#[cfg(feature = "websocket")]
pub mod websocket;

pub fn build_url_from_socket_addr(addr: &String, scheme: &str) -> url::Url {
    if let Ok(sock_addr) = addr.parse::<SocketAddr>() {
        let url_str = format!("{}://0.0.0.0", scheme);
        let mut ret_url = url::Url::parse(url_str.as_str())
            .unwrap_or_else(|_| panic!("invalid url: {}", url_str));
        ret_url.set_ip_host(sock_addr.ip()).unwrap();
        ret_url.set_port(Some(sock_addr.port())).unwrap();
        ret_url
    } else {
        url::Url::parse(format!("{}://{}", scheme, addr).as_str()).unwrap()
    }
}

#[async_trait::async_trait]
#[cfg(any(
    feature = "faketcp",
    feature = "websocket",
    feature = "wireguard",
    feature = "tls-stealth"
))]
#[cfg_attr(
    not(any(feature = "faketcp", feature = "websocket", feature = "wireguard")),
    allow(dead_code, unused_imports)
)]
pub(crate) trait FromUrl {
    async fn from_url(url: url::Url, ip_version: IpVersion) -> Result<Self, TunnelError>
    where
        Self: Sized;
}

#[async_trait::async_trait]
#[cfg(any(
    feature = "faketcp",
    feature = "websocket",
    feature = "wireguard",
    feature = "tls-stealth"
))]
#[cfg_attr(
    not(any(feature = "faketcp", feature = "websocket", feature = "wireguard")),
    allow(dead_code, unused_imports)
)]
impl FromUrl for SocketAddr {
    async fn from_url(url: url::Url, ip_version: IpVersion) -> Result<Self, TunnelError> {
        let addrs = socket_addrs(&url, || {
            easytier_core::connectivity::protocol::protocol_default_port(url.scheme())
        })
        .await
        .map_err(|e| {
            TunnelError::InvalidAddr(format!(
                "failed to resolve socket addr, url: {}, error: {}",
                url, e
            ))
        })?;
        tracing::debug!(?addrs, ?ip_version, ?url, "convert url to socket addrs");
        let addrs = addrs
            .into_iter()
            .filter(|addr| match ip_version {
                IpVersion::V4 => addr.is_ipv4(),
                IpVersion::V6 => addr.is_ipv6(),
                IpVersion::Both => true,
            })
            .collect::<Vec<_>>();

        use rand::seq::SliceRandom;
        // randomly select one address
        addrs
            .choose(&mut rand::thread_rng())
            .copied()
            .ok_or(TunnelError::NoDnsRecordFound(ip_version))
    }
}

pub struct TunnelUrl {
    inner: url::Url,
}

impl From<url::Url> for TunnelUrl {
    fn from(url: url::Url) -> Self {
        TunnelUrl { inner: url }
    }
}

impl From<TunnelUrl> for url::Url {
    fn from(url: TunnelUrl) -> Self {
        url.into_inner()
    }
}

impl TunnelUrl {
    pub fn into_inner(self) -> url::Url {
        self.inner
    }

    pub fn bind_dev(&self) -> Option<String> {
        self.inner.path().strip_prefix("/").and_then(|s| {
            if s.is_empty() {
                None
            } else {
                Some(String::from_utf8(percent_encoding::percent_decode_str(s).collect()).unwrap())
            }
        })
    }
}

pub fn generate_digest_from_str(str1: &str, str2: &str, digest: &mut [u8]) {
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

#[derive(Debug, Clone, Copy, PartialEq, Display, EnumString, IntoStaticStr, VariantArray)]
#[strum(serialize_all = "lowercase")]
pub enum IpScheme {
    Tcp,
    Udp,
    #[cfg(feature = "wireguard")]
    Wg,
    #[cfg(feature = "quic")]
    Quic,
    #[cfg(feature = "websocket")]
    Ws,
    #[cfg(feature = "websocket")]
    Wss,
    #[cfg(feature = "faketcp")]
    FakeTcp,
}

impl IpScheme {
    pub fn port_offset(self) -> u16 {
        let scheme: &'static str = self.into();
        easytier_core::connectivity::protocol::protocol_port_offset(scheme)
            .expect("IpScheme must have core protocol metadata")
    }

    pub fn default_port(self) -> u16 {
        let scheme: &'static str = self.into();
        easytier_core::connectivity::protocol::protocol_default_port(scheme)
            .expect("IpScheme must have core protocol metadata")
    }
}

/// Returns all endpoint URL schemes supported by the native runtime, including `quic-hy2` and
/// `tls-stealth`.
pub fn supported_endpoint_schemes() -> Vec<String> {
    #[allow(unused_mut)]
    let mut schemes: Vec<String> = IpScheme::VARIANTS.iter().map(ToString::to_string).collect();
    #[cfg(feature = "quic")]
    schemes.push("quic-hy2".to_owned());
    #[cfg(feature = "tls-stealth")]
    schemes.push("tls-stealth".to_owned());
    schemes
}

/// Expands a bare `-l <port>` / `<ip>` / `<ip>:<port>` specification into concrete listener
/// URLs according to the resolved [`TransportPriority`] posture:
/// - `StealthFallback` (`""` / `auto`, `stealth-fallback`): binds ONLY the 4 clean listeners:
///   `quic-hy2://<ip>:<port+4>`, `tls-stealth://<ip>:<port+4>`, `tcp://<ip>:<port>`, and
///   `udp://<ip>:<port>` (or `:0` when `addr.port() == 0`).
/// - `StealthFirst` (`stealth-first`, `speed-first`, or CSV stealth-only): binds
///   only `quic-hy2://<ip>:<port+4>` and `tls-stealth://<ip>:<port+4>` (or `:0` when
///   `addr.port() == 0`) with zero unmasked vanilla listeners (falling back to
///   `IpScheme::VARIANTS` only when compiled without `quic` and `tls-stealth`).
///   Returns an error if `port + offset` overflows `u16`.
/// - `Compatibility` (`compatibility-first`): expands `IpScheme::VARIANTS` plus `quic-hy2`
///   and `tls-stealth` (`+4`) when compiled in.
/// - Explicit CSV scheme list (e.g. `quic-hy2,tcp`): expands only the listed supported schemes.
pub fn try_expand_default_listeners(
    addr: SocketAddr,
    priority: &easytier_core::connectivity::transport_priority::TransportPriority,
) -> anyhow::Result<Vec<String>> {
    use easytier_core::connectivity::transport_priority::{AllowedAutoDial, is_stealth_scheme};

    let dynamic = addr.port() == 0;
    let supported = supported_endpoint_schemes();
    let format_scheme = |scheme: &str| -> anyhow::Result<Option<String>> {
        if !supported.iter().any(|s| s.eq_ignore_ascii_case(scheme)) {
            return Ok(None);
        }
        let Some(offset) = easytier_core::connectivity::protocol::protocol_port_offset(scheme)
        else {
            return Ok(None);
        };
        let mut target = addr;
        if !dynamic {
            let port = addr.port().checked_add(offset).ok_or_else(|| {
                anyhow::anyhow!(
                    "listener port {} + offset {} for '{}' overflows u16",
                    addr.port(),
                    offset,
                    scheme
                )
            })?;
            target.set_port(port);
        }
        Ok(Some(format!(
            "{}://{}",
            scheme.to_ascii_lowercase(),
            target
        )))
    };

    if priority.is_stealth_first() {
        let mut urls = Vec::new();
        for scheme in priority.ordered_ranks() {
            if is_stealth_scheme(scheme)
                && let Some(url) = format_scheme(scheme)?
            {
                urls.push(url);
            }
        }
        if !urls.is_empty() {
            return Ok(urls);
        }
        for scheme in ["quic-hy2", "tls-stealth"] {
            if let Some(url) = format_scheme(scheme)? {
                urls.push(url);
            }
        }
        if !urls.is_empty() {
            return Ok(urls);
        }
        for proto in IpScheme::VARIANTS {
            if let Some(url) = format_scheme(proto.into())? {
                urls.push(url);
            }
        }
        return Ok(urls);
    }

    if priority.is_stealth_fallback()
        && matches!(priority.allowed_auto_dial(), AllowedAutoDial::All)
    {
        let mut urls = Vec::new();
        for scheme in ["quic-hy2", "tls-stealth", "tcp", "udp"] {
            if let Some(url) = format_scheme(scheme)? {
                urls.push(url);
            }
        }
        return Ok(urls);
    }

    if priority.is_compatibility_preset() {
        let mut urls = Vec::new();
        for proto in IpScheme::VARIANTS {
            if let Some(url) = format_scheme(proto.into())? {
                urls.push(url);
            }
        }
        for scheme in ["quic-hy2", "tls-stealth"] {
            if let Some(url) = format_scheme(scheme)? {
                urls.push(url);
            }
        }
        return Ok(urls);
    }

    let mut urls = Vec::new();
    for scheme in priority.ordered_ranks() {
        if let Some(url) = format_scheme(scheme)? {
            urls.push(url);
        }
    }
    Ok(urls)
}

pub fn expand_default_listeners(
    addr: SocketAddr,
    priority: &easytier_core::connectivity::transport_priority::TransportPriority,
) -> Vec<String> {
    try_expand_default_listeners(addr, priority).unwrap_or_default()
}

pub fn validate_stealth_cert_key_files(flags: &crate::proto::common::Flags) -> anyhow::Result<()> {
    use anyhow::Context as _;

    let cert = flags.stealth_cert_path.trim();
    let key = flags.stealth_key_path.trim();
    if cert.is_empty() && key.is_empty() {
        return Ok(());
    }
    if cert.is_empty() || key.is_empty() {
        anyhow::bail!("stealth_cert_path and stealth_key_path must both be configured together");
    }
    #[cfg(any(feature = "quic", feature = "tls-stealth"))]
    {
        let sni = if flags.stealth_sni.trim().is_empty() {
            "auto.example.com"
        } else {
            flags.stealth_sni.trim()
        };
        crate::tunnel::stealth_tls::build_tls13_server_config(
            sni,
            Some(std::path::Path::new(cert)),
            Some(std::path::Path::new(key)),
            Vec::new(),
        )
        .context("failed to validate stealth_cert_path / stealth_key_path")?;
    }
    #[cfg(not(any(feature = "quic", feature = "tls-stealth")))]
    {
        std::fs::metadata(cert)
            .with_context(|| format!("failed to access stealth_cert_path '{cert}'"))?;
        std::fs::metadata(key)
            .with_context(|| format!("failed to access stealth_key_path '{key}'"))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, EnumString, From, TryInto)]
#[strum(serialize_all = "lowercase")]
pub enum TunnelScheme {
    #[strum(disabled)]
    Ip(IpScheme),
    #[cfg(feature = "quic")]
    #[strum(serialize = "quic-hy2")]
    QuicHy2,
    #[cfg(feature = "tls-stealth")]
    #[strum(serialize = "tls-stealth")]
    TlsStealth,
    #[cfg(unix)]
    Unix,
    // Only for connector
    Http,
    Https,
    Ring,
    Txt,
    Srv,
}

impl TryFrom<&url::Url> for TunnelScheme {
    type Error = Error;

    fn try_from(value: &url::Url) -> Result<Self, Self::Error> {
        let scheme = value.scheme();
        scheme.parse().or_else(|_| {
            Ok(TunnelScheme::Ip(
                scheme
                    .parse()
                    .map_err(|_| Error::InvalidUrl(value.to_string()))?,
            ))
        })
    }
}

#[cfg(all(test, any(feature = "quic", feature = "tls-stealth")))]
mod tests {
    use super::*;
    use easytier_core::connectivity::transport_priority::TransportPriority;

    #[test]
    fn try_expand_default_listeners_errors_on_port_overflow_without_unmasked_fallback() {
        for port in 65532..=65535 {
            let addr = SocketAddr::new("0.0.0.0".parse().unwrap(), port);
            assert!(
                try_expand_default_listeners(addr, &TransportPriority::auto()).is_err(),
                "default auto port {port} + 4 must error rather than silently dropping stealth"
            );
            assert!(
                try_expand_default_listeners(addr, &TransportPriority::stealth_first()).is_err(),
                "stealth-first port {port} + 4 must error rather than falling back to tcp/udp"
            );
        }
    }

    #[test]
    fn try_expand_default_listeners_handles_ipv4_and_ipv6_wildcards_across_postures() {
        let mut expected_v4_stealth = Vec::new();
        let mut expected_v6_stealth = Vec::new();
        if cfg!(feature = "quic") {
            expected_v4_stealth.push("quic-hy2://0.0.0.0:11014".to_owned());
            expected_v6_stealth.push("quic-hy2://[::]:11014".to_owned());
        }
        if cfg!(feature = "tls-stealth") {
            expected_v4_stealth.push("tls-stealth://0.0.0.0:11014".to_owned());
            expected_v6_stealth.push("tls-stealth://[::]:11014".to_owned());
        }

        let mut expected_v4_fallback = expected_v4_stealth.clone();
        expected_v4_fallback.push("tcp://0.0.0.0:11010".to_owned());
        expected_v4_fallback.push("udp://0.0.0.0:11010".to_owned());

        let mut expected_v6_fallback = expected_v6_stealth.clone();
        expected_v6_fallback.push("tcp://[::]:11010".to_owned());
        expected_v6_fallback.push("udp://[::]:11010".to_owned());

        let v4_stealth = try_expand_default_listeners(
            "0.0.0.0:11010".parse().unwrap(),
            &TransportPriority::stealth_first(),
        )
        .unwrap();
        assert_eq!(v4_stealth, expected_v4_stealth);

        let v6_stealth = try_expand_default_listeners(
            "[::]:11010".parse().unwrap(),
            &TransportPriority::stealth_first(),
        )
        .unwrap();
        assert_eq!(v6_stealth, expected_v6_stealth);

        let v4_auto = try_expand_default_listeners(
            "0.0.0.0:11010".parse().unwrap(),
            &TransportPriority::auto(),
        )
        .unwrap();
        assert_eq!(v4_auto, expected_v4_fallback);
        assert!(
            !v4_auto.iter().any(|u| {
                u.starts_with("ws://")
                    || u.starts_with("wss://")
                    || u.starts_with("wg://")
                    || u.starts_with("quic://")
                    || u.starts_with("faketcp://")
            }),
            "StealthFallback must NOT auto-bind ws/wss/wg/quic/faketcp: {v4_auto:?}"
        );

        let v6_auto =
            try_expand_default_listeners("[::]:11010".parse().unwrap(), &TransportPriority::auto())
                .unwrap();
        assert_eq!(v6_auto, expected_v6_fallback);

        let v4_fallback = try_expand_default_listeners(
            "0.0.0.0:11010".parse().unwrap(),
            &TransportPriority::parse("stealth-fallback").unwrap(),
        )
        .unwrap();
        assert_eq!(v4_fallback, expected_v4_fallback);

        let v4_compat = try_expand_default_listeners(
            "0.0.0.0:11010".parse().unwrap(),
            &TransportPriority::compatibility_first(),
        )
        .unwrap();
        let v6_compat = try_expand_default_listeners(
            "[::]:11010".parse().unwrap(),
            &TransportPriority::compatibility_first(),
        )
        .unwrap();
        assert!(v4_compat.contains(&"tcp://0.0.0.0:11010".to_owned()));
        assert!(v4_compat.contains(&"udp://0.0.0.0:11010".to_owned()));
        assert!(v6_compat.contains(&"tcp://[::]:11010".to_owned()));
        assert!(v6_compat.contains(&"udp://[::]:11010".to_owned()));
        if cfg!(feature = "quic") {
            assert!(v4_compat.contains(&"quic-hy2://0.0.0.0:11014".to_owned()));
            assert!(v6_compat.contains(&"quic-hy2://[::]:11014".to_owned()));
        }
        if cfg!(feature = "tls-stealth") {
            assert!(v4_compat.contains(&"tls-stealth://0.0.0.0:11014".to_owned()));
            assert!(v6_compat.contains(&"tls-stealth://[::]:11014".to_owned()));
        }
    }

    #[cfg(feature = "tls-stealth")]
    #[tokio::test]
    async fn from_url_resolves_tls_stealth_and_quic_hy2_default_port_11014() {
        let addr_v4 = SocketAddr::from_url(
            "tls-stealth://198.51.100.10".parse().unwrap(),
            IpVersion::V4,
        )
        .await
        .unwrap();
        assert_eq!(
            addr_v4,
            "198.51.100.10:11014".parse::<SocketAddr>().unwrap()
        );

        let addr_v6 = SocketAddr::from_url(
            "tls-stealth://[2001:db8::1]".parse().unwrap(),
            IpVersion::V6,
        )
        .await
        .unwrap();
        assert_eq!(
            addr_v6,
            "[2001:db8::1]:11014".parse::<SocketAddr>().unwrap()
        );

        let domain_addr =
            SocketAddr::from_url("tls-stealth://localhost".parse().unwrap(), IpVersion::V4)
                .await
                .unwrap();
        assert_eq!(domain_addr.port(), 11014);
        assert!(domain_addr.ip().is_loopback());

        let hy2_v4 =
            SocketAddr::from_url("quic-hy2://198.51.100.10".parse().unwrap(), IpVersion::V4)
                .await
                .unwrap();
        assert_eq!(hy2_v4, "198.51.100.10:11014".parse::<SocketAddr>().unwrap());

        let hy2_domain =
            SocketAddr::from_url("quic-hy2://localhost".parse().unwrap(), IpVersion::V4)
                .await
                .unwrap();
        assert_eq!(hy2_domain.port(), 11014);
        assert!(hy2_domain.ip().is_loopback());
    }
}
