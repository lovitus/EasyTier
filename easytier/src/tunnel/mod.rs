use std::{collections::hash_map::DefaultHasher, hash::Hasher, net::SocketAddr};

#[cfg(any(feature = "faketcp", feature = "websocket", feature = "wireguard"))]
use crate::common::dns::socket_addrs;
use crate::common::error::Error;
use derive_more::{From, TryInto};
#[cfg(any(feature = "faketcp", feature = "websocket", feature = "wireguard"))]
use easytier_core::tunnel::{IpVersion, TunnelError};
use strum::{Display, EnumString, IntoStaticStr, VariantArray};

pub mod common;
pub(crate) mod protocol;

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
#[cfg(any(feature = "faketcp", feature = "websocket", feature = "wireguard"))]
pub(crate) trait FromUrl {
    async fn from_url(url: url::Url, ip_version: IpVersion) -> Result<Self, TunnelError>
    where
        Self: Sized;
}

#[async_trait::async_trait]
#[cfg(any(feature = "faketcp", feature = "websocket", feature = "wireguard"))]
impl FromUrl for SocketAddr {
    async fn from_url(url: url::Url, ip_version: IpVersion) -> Result<Self, TunnelError> {
        let addrs = socket_addrs(&url, || {
            (&url)
                .try_into()
                .ok()
                .and_then(|s: TunnelScheme| s.try_into().ok())
                .map(IpScheme::default_port)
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

/// Returns all endpoint URL schemes supported by the native runtime, including `quic-hy2`.
pub fn supported_endpoint_schemes() -> Vec<String> {
    #[allow(unused_mut)]
    let mut schemes: Vec<String> = IpScheme::VARIANTS.iter().map(ToString::to_string).collect();
    #[cfg(feature = "quic")]
    schemes.push("quic-hy2".to_owned());
    schemes
}

/// Expands a bare `-l <port>` / `<ip>` / `<ip>:<port>` specification into concrete listener
/// URLs according to the resolved [`TransportPriority`] posture:
/// - `StealthFirst` (`auto`, `stealth-first`, `speed-first`, or CSV `quic-hy2`-only): binds
///   only `quic-hy2://<ip>:<port+4>` (or `:0` when `addr.port() == 0`) with zero unmasked
///   vanilla listeners (falling back to `IpScheme::VARIANTS` only when compiled without `quic`).
///   Returns an error if `port + offset` overflows `u16`.
/// - `Compatibility` (`compatibility-first`): expands `IpScheme::VARIANTS` plus `quic-hy2`
///   (`+4`) when compiled with `quic`.
/// - Explicit CSV scheme list (e.g. `quic-hy2,tcp`): expands only the listed supported schemes.
pub fn try_expand_default_listeners(
    addr: SocketAddr,
    priority: &easytier_core::connectivity::transport_priority::TransportPriority,
) -> anyhow::Result<Vec<String>> {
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
        if supported.iter().any(|s| s.eq_ignore_ascii_case("quic-hy2")) {
            let hy2 = format_scheme("quic-hy2")?
                .ok_or_else(|| anyhow::anyhow!("missing quic-hy2 protocol metadata"))?;
            return Ok(vec![hy2]);
        }
        let mut urls = Vec::new();
        for proto in IpScheme::VARIANTS {
            if let Some(url) = format_scheme(proto.into())? {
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
        if let Some(hy2) = format_scheme("quic-hy2")? {
            urls.push(hy2);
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

#[derive(Debug, Clone, Copy, PartialEq, EnumString, From, TryInto)]
#[strum(serialize_all = "lowercase")]
pub enum TunnelScheme {
    #[strum(disabled)]
    Ip(IpScheme),
    #[cfg(feature = "quic")]
    #[strum(serialize = "quic-hy2")]
    QuicHy2,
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

#[cfg(all(test, feature = "quic"))]
mod tests {
    use super::*;
    use easytier_core::connectivity::transport_priority::TransportPriority;

    #[test]
    fn try_expand_default_listeners_errors_on_port_overflow_without_unmasked_fallback() {
        for port in 65532..=65535 {
            let addr = SocketAddr::new("0.0.0.0".parse().unwrap(), port);
            assert!(
                try_expand_default_listeners(addr, &TransportPriority::auto()).is_err(),
                "stealth-first port {port} + 4 must error rather than falling back to tcp/udp"
            );
        }
    }

    #[test]
    fn try_expand_default_listeners_handles_ipv4_and_ipv6_wildcards_across_postures() {
        let v4_stealth = try_expand_default_listeners(
            "0.0.0.0:11010".parse().unwrap(),
            &TransportPriority::auto(),
        )
        .unwrap();
        assert_eq!(v4_stealth, vec!["quic-hy2://0.0.0.0:11014"]);

        let v6_stealth =
            try_expand_default_listeners("[::]:11010".parse().unwrap(), &TransportPriority::auto())
                .unwrap();
        assert_eq!(v6_stealth, vec!["quic-hy2://[::]:11014"]);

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
        assert!(v4_compat.contains(&"quic-hy2://0.0.0.0:11014".to_owned()));
        assert!(v6_compat.contains(&"tcp://[::]:11010".to_owned()));
        assert!(v6_compat.contains(&"udp://[::]:11010".to_owned()));
        assert!(v6_compat.contains(&"quic-hy2://[::]:11014".to_owned()));
    }
}
