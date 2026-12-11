use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    str::FromStr,
    sync::{Arc, atomic::AtomicBool},
};

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    connectivity::{
        protocol::{ProtocolTransport, ServerProtocolUpgrader, protocol_transport},
        transport::UdpSessionMode,
        transport_priority::TransportPriority,
    },
    socket::{
        SocketContext,
        tcp::{TcpBindOptions, TcpListenOptions},
        udp::{UdpBindOptions, UdpSessionAcceptKind, UdpSessionListenRequest},
    },
};

use super::{ExternalListenerFactory, transport::TransportListenerConfig};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListenerKind {
    Ring,
    TcpStream,
    UdpSession,
    External,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListenerPlanSource {
    Ring,
    Configured,
    Ipv6Shadow { original: Url },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedListener {
    pub url: Url,
    pub kind: ListenerKind,
    pub must_succeed: bool,
    pub wildcard_group: Option<u32>,
    pub source: ListenerPlanSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListenerPlanFailure {
    pub url: Url,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ListenerPlan {
    pub listeners: Vec<PlannedListener>,
    pub failures: Vec<ListenerPlanFailure>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ListenerSchemeRegistry {
    schemes: BTreeMap<String, ListenerKind>,
    no_ipv6_shadow: BTreeSet<String>,
}

impl ListenerSchemeRegistry {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn support(mut self, scheme: impl Into<String>, kind: ListenerKind) -> Self {
        self.schemes.insert(normalize_scheme(scheme), kind);
        self
    }

    pub(crate) fn disable_ipv6_shadow(mut self, scheme: impl Into<String>) -> Self {
        self.no_ipv6_shadow.insert(normalize_scheme(scheme));
        self
    }

    pub(crate) fn classify(&self, url: &Url) -> Option<ListenerKind> {
        self.schemes.get(url.scheme()).copied()
    }

    fn allows_ipv6_shadow(&self, url: &Url) -> bool {
        !self.no_ipv6_shadow.contains(url.scheme())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ListenerPlanRequest {
    pub self_id: uuid::Uuid,
    pub listeners: Vec<Url>,
    pub enable_ipv6: bool,
}

/// Normalized listener inputs owned and planned by one core instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListenerRuntimeConfig {
    pub urls: Vec<Url>,
    pub enable_ipv6: bool,
    pub socket_context: SocketContext,
}

impl ListenerRuntimeConfig {
    pub fn new(urls: Vec<Url>, enable_ipv6: bool, socket_context: SocketContext) -> Self {
        Self {
            urls,
            enable_ipv6,
            socket_context,
        }
    }

    pub(crate) fn request(&self, self_id: uuid::Uuid) -> ListenerPlanRequest {
        ListenerPlanRequest::new(self_id, self.urls.clone(), self.enable_ipv6)
    }
}

pub(crate) struct PreparedListenerPlan {
    pub transports: Vec<TransportListenerConfig>,
    pub external: Vec<(PlannedListener, SocketContext)>,
    pub failures: Vec<ListenerPlanFailure>,
}

#[cfg(test)]
pub(crate) fn prepare_listener_plan<Accepted, TcpSocket: 'static>(
    config: Option<&ListenerRuntimeConfig>,
    self_id: uuid::Uuid,
    server_protocol: Option<&dyn ServerProtocolUpgrader<TcpSocket>>,
    external_factory: Option<&dyn ExternalListenerFactory<Accepted>>,
) -> anyhow::Result<PreparedListenerPlan>
where
    Accepted: Send + 'static,
{
    prepare_listener_plan_with_posture(config, self_id, server_protocol, external_factory, None)
}

#[cfg(test)]
pub(crate) fn prepare_listener_plan_with_posture<Accepted, TcpSocket: 'static>(
    config: Option<&ListenerRuntimeConfig>,
    self_id: uuid::Uuid,
    server_protocol: Option<&dyn ServerProtocolUpgrader<TcpSocket>>,
    external_factory: Option<&dyn ExternalListenerFactory<Accepted>>,
    priority: Option<&TransportPriority>,
) -> anyhow::Result<PreparedListenerPlan>
where
    Accepted: Send + 'static,
{
    prepare_listener_plan_with_posture_and_gates(
        config,
        self_id,
        server_protocol,
        external_factory,
        priority,
        None,
    )
}

pub(crate) fn prepare_listener_plan_with_posture_and_gates<Accepted, TcpSocket: 'static>(
    config: Option<&ListenerRuntimeConfig>,
    self_id: uuid::Uuid,
    server_protocol: Option<&dyn ServerProtocolUpgrader<TcpSocket>>,
    external_factory: Option<&dyn ExternalListenerFactory<Accepted>>,
    priority: Option<&TransportPriority>,
    udp_gates: Option<(&Arc<AtomicBool>, &Arc<AtomicBool>)>,
) -> anyhow::Result<PreparedListenerPlan>
where
    Accepted: Send + 'static,
{
    let Some(config) = config else {
        return Ok(PreparedListenerPlan {
            transports: Vec::new(),
            external: Vec::new(),
            failures: Vec::new(),
        });
    };
    let mut schemes = ListenerSchemeRegistry::new()
        .support("tcp", ListenerKind::TcpStream)
        .support("udp", ListenerKind::UdpSession);
    for (scheme, kind) in [
        ("ws", ListenerKind::TcpStream),
        ("wss", ListenerKind::TcpStream),
        ("tls-stealth", ListenerKind::TcpStream),
        ("wg", ListenerKind::UdpSession),
        ("quic", ListenerKind::UdpSession),
    ] {
        if server_protocol.is_some_and(|protocol| protocol.supports_scheme(scheme)) {
            schemes = schemes.support(scheme, kind);
        }
    }
    schemes = schemes.disable_ipv6_shadow("quic");
    if server_protocol.is_some_and(|protocol| protocol.supports_scheme("faketcp"))
        && external_factory.is_some_and(|factory| factory.supports_scheme("faketcp"))
    {
        schemes = schemes.support("faketcp", ListenerKind::External);
    }
    if external_factory.is_some_and(|factory| factory.supports_scheme("unix")) {
        schemes = schemes.support("unix", ListenerKind::External);
    }
    if external_factory.is_some_and(|factory| factory.supports_scheme("quic-hy2")) {
        schemes = schemes.support("quic-hy2", ListenerKind::External);
    }
    schemes = schemes.disable_ipv6_shadow("faketcp");

    let enable_stun_responder = priority.is_none_or(TransportPriority::allows_stun_responder);
    let enable_v4_hole_punch = priority.is_none_or(TransportPriority::allows_v4_hole_punch_probe);

    let plan = plan_listeners(config.request(self_id), &schemes);
    let mut transports = Vec::new();
    let mut external = Vec::new();
    for listener in plan.listeners {
        let must_succeed = listener.must_succeed;
        let wildcard_group = listener.wildcard_group;
        match listener.kind {
            ListenerKind::Ring => transports.push(TransportListenerConfig::Ring {
                url: listener.url,
                must_succeed,
                wildcard_group,
            }),
            ListenerKind::TcpStream => {
                let max_pending_upgrades = server_protocol
                    .and_then(|protocol| protocol.max_pending_tcp_upgrades(listener.url.scheme()));
                transports.push(TransportListenerConfig::Tcp {
                    url: listener.url,
                    options: unresolved_tcp_listener_options(config.socket_context.clone()),
                    max_pending_upgrades,
                    must_succeed,
                    wildcard_group,
                });
            }
            ListenerKind::UdpSession => {
                let accept_kind = match protocol_transport(listener.url.scheme()) {
                    Some(ProtocolTransport::Udp(UdpSessionMode::EasyTierMux)) => {
                        UdpSessionAcceptKind::EasyTierMux
                    }
                    Some(ProtocolTransport::Udp(UdpSessionMode::Classified(protocol))) => {
                        UdpSessionAcceptKind::Classified(protocol)
                    }
                    _ => anyhow::bail!(
                        "listener scheme {} cannot produce a core UDP session",
                        listener.url.scheme()
                    ),
                };
                let mut request = unresolved_udp_session_listen_request(
                    &listener.url,
                    config.socket_context.clone(),
                )
                .with_enable_stun_responder(enable_stun_responder)
                .with_enable_v4_hole_punch(enable_v4_hole_punch);
                if let Some((stun_gate, v4_hole_punch_gate)) = udp_gates {
                    request =
                        request.with_live_gates(stun_gate.clone(), v4_hole_punch_gate.clone());
                }
                transports.push(TransportListenerConfig::Udp {
                    url: listener.url,
                    request,
                    accept_kind,
                    must_succeed,
                    wildcard_group,
                });
            }
            ListenerKind::External => external.push((listener, config.socket_context.clone())),
        }
    }
    validate_listener_protocols(&transports, server_protocol.is_some())?;

    Ok(PreparedListenerPlan {
        transports,
        external,
        failures: plan.failures,
    })
}

fn validate_listener_protocols(
    listeners: &[TransportListenerConfig],
    has_server_protocol: bool,
) -> anyhow::Result<()> {
    if has_server_protocol {
        return Ok(());
    }
    if let Some(listener) = listeners
        .iter()
        .find(|listener| !listener.supports_raw_handler())
    {
        anyhow::bail!(
            "listener {} requires a server protocol upgrader",
            listener.url()
        );
    }
    Ok(())
}

impl ListenerPlanRequest {
    pub(crate) fn new(self_id: uuid::Uuid, listeners: Vec<Url>, enable_ipv6: bool) -> Self {
        Self {
            self_id,
            listeners,
            enable_ipv6,
        }
    }
}

pub(crate) fn plan_listeners(
    request: ListenerPlanRequest,
    registry: &ListenerSchemeRegistry,
) -> ListenerPlan {
    let mut plan = ListenerPlan::default();
    plan.listeners.push(PlannedListener {
        url: ring_listener_url(request.self_id),
        kind: ListenerKind::Ring,
        must_succeed: true,
        wildcard_group: None,
        source: ListenerPlanSource::Ring,
    });

    let mut next_wildcard_group: u32 = 1;
    for url in request.listeners {
        let Some(kind) = registry.classify(&url) else {
            plan.failures.push(unsupported_listener(&url));
            continue;
        };

        let ipv6_shadow = should_add_ipv6_shadow_listener(&url, request.enable_ipv6, registry)
            .then(|| ipv6_shadow_listener(&url));
        let wildcard_group = if matches!(ipv6_shadow, Some(Ok(_))) {
            let group_id = next_wildcard_group;
            next_wildcard_group = next_wildcard_group.wrapping_add(1).max(1);
            Some(group_id)
        } else {
            None
        };

        plan.listeners.push(PlannedListener {
            url: url.clone(),
            kind,
            must_succeed: true,
            wildcard_group,
            source: ListenerPlanSource::Configured,
        });

        if let Some(shadow_result) = ipv6_shadow {
            match shadow_result {
                Ok(ipv6_url) => plan.listeners.push(PlannedListener {
                    url: ipv6_url,
                    kind,
                    must_succeed: false,
                    wildcard_group,
                    source: ListenerPlanSource::Ipv6Shadow { original: url },
                }),
                Err(message) => plan.failures.push(ListenerPlanFailure { url, message }),
            }
        }
    }

    plan
}

pub(crate) fn ring_listener_url(self_id: uuid::Uuid) -> Url {
    format!("ring://{self_id}")
        .parse()
        .expect("ring listener url should be valid")
}

pub(crate) fn listener_default_port(scheme: &str) -> Option<u16> {
    crate::connectivity::protocol::protocol_default_port(scheme)
}

pub(crate) fn listener_url_bind_device(url: &Url) -> Option<String> {
    url.path().strip_prefix('/').and_then(|path| {
        if path.is_empty() {
            None
        } else {
            Some(String::from_utf8(percent_decode_str(path).collect()).unwrap())
        }
    })
}

pub(crate) fn unresolved_udp_session_listen_request(
    url: &Url,
    context: SocketContext,
) -> UdpSessionListenRequest {
    UdpSessionListenRequest::new(
        UdpBindOptions::port_bound_listener("0.0.0.0:0".parse().unwrap())
            .with_local_addr(None)
            .with_context(context)
            .with_bind_device(listener_url_bind_device(url)),
    )
}

pub(crate) fn unresolved_tcp_listener_options(context: SocketContext) -> TcpListenOptions {
    TcpListenOptions::direct_connect("0.0.0.0:0".parse().unwrap())
        .with_bind(TcpBindOptions::default().with_context(context))
}

pub(crate) fn is_url_host_ipv6(url: &Url) -> bool {
    url.host_str().is_some_and(|h| h.contains(':'))
}

pub(crate) fn is_url_host_unspecified(url: &Url) -> bool {
    if let Ok(ip) = IpAddr::from_str(url.host_str().unwrap_or_default()) {
        ip.is_unspecified()
    } else {
        false
    }
}

fn should_add_ipv6_shadow_listener(
    url: &Url,
    enable_ipv6: bool,
    registry: &ListenerSchemeRegistry,
) -> bool {
    enable_ipv6
        && registry.allows_ipv6_shadow(url)
        && !is_url_host_ipv6(url)
        && is_url_host_unspecified(url)
}

fn ipv6_shadow_listener(url: &Url) -> Result<Url, String> {
    let mut ipv6_url = url.clone();
    ipv6_url
        .set_host(Some("[::]"))
        .map_err(|_| format!("failed to set ipv6 host for listener: {url}"))?;
    Ok(ipv6_url)
}

fn unsupported_listener(url: &Url) -> ListenerPlanFailure {
    ListenerPlanFailure {
        url: url.clone(),
        message: format!("failed to get listener by url: {url}, maybe not supported"),
    }
}

fn normalize_scheme(scheme: impl Into<String>) -> String {
    scheme.into().to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> ListenerSchemeRegistry {
        ListenerSchemeRegistry::new()
            .support("tcp", ListenerKind::TcpStream)
            .support("udp", ListenerKind::UdpSession)
            .support("quic", ListenerKind::External)
            .support("faketcp", ListenerKind::External)
            .disable_ipv6_shadow("quic")
            .disable_ipv6_shadow("faketcp")
    }

    #[test]
    fn listener_plan_adds_ring_and_configured_listener() {
        let self_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let plan = plan_listeners(
            ListenerPlanRequest::new(
                self_id,
                vec!["udp://127.0.0.1:11010".parse().unwrap()],
                false,
            ),
            &registry(),
        );

        assert_eq!(plan.failures, Vec::new());
        assert_eq!(
            plan.listeners
                .iter()
                .map(|entry| (&entry.url, entry.kind, entry.must_succeed))
                .collect::<Vec<_>>(),
            vec![
                (
                    &"ring://00000000-0000-0000-0000-000000000001"
                        .parse()
                        .unwrap(),
                    ListenerKind::Ring,
                    true
                ),
                (
                    &"udp://127.0.0.1:11010".parse().unwrap(),
                    ListenerKind::UdpSession,
                    true
                ),
            ]
        );
    }

    #[test]
    fn listener_plan_adds_ipv6_shadow_for_unspecified_ip_listener() {
        let plan = plan_listeners(
            ListenerPlanRequest::new(
                uuid::Uuid::new_v4(),
                vec!["tcp://0.0.0.0:11010".parse().unwrap()],
                true,
            ),
            &registry(),
        );

        assert_eq!(plan.failures, Vec::new());
        assert_eq!(plan.listeners.len(), 3);
        assert_eq!(plan.listeners[2].url, "tcp://[::]:11010".parse().unwrap());
        assert!(!plan.listeners[2].must_succeed);
        assert!(plan.listeners[1].wildcard_group.is_some());
        assert_eq!(
            plan.listeners[1].wildcard_group,
            plan.listeners[2].wildcard_group
        );
        assert!(matches!(
            plan.listeners[2].source,
            ListenerPlanSource::Ipv6Shadow { .. }
        ));

        let explicit_v6 = plan_listeners(
            ListenerPlanRequest::new(
                uuid::Uuid::new_v4(),
                vec!["tcp://[::]:11010".parse().unwrap()],
                true,
            ),
            &registry(),
        );
        assert_eq!(explicit_v6.listeners.len(), 2);
        assert_eq!(explicit_v6.listeners[1].wildcard_group, None);
    }

    #[test]
    fn listener_plan_skips_ipv6_shadow_for_excluded_schemes() {
        for url in ["quic://0.0.0.0:11012", "faketcp://0.0.0.0:11013"] {
            let plan = plan_listeners(
                ListenerPlanRequest::new(uuid::Uuid::new_v4(), vec![url.parse().unwrap()], true),
                &registry(),
            );

            assert_eq!(plan.failures, Vec::new());
            assert_eq!(plan.listeners.len(), 2);
        }
    }

    #[test]
    fn listener_plan_reports_unsupported_scheme() {
        let url = "http://0.0.0.0:8080".parse().unwrap();
        let plan = plan_listeners(
            ListenerPlanRequest::new(uuid::Uuid::new_v4(), vec![url], true),
            &registry(),
        );

        assert_eq!(plan.listeners.len(), 1);
        assert_eq!(plan.failures.len(), 1);
        assert_eq!(
            plan.failures[0].message,
            "failed to get listener by url: http://0.0.0.0:8080/, maybe not supported"
        );
    }

    #[test]
    fn listener_url_bind_device_decodes_url_path() {
        let url = "udp://0.0.0.0:11010/eth%2Btest".parse().unwrap();

        assert_eq!(listener_url_bind_device(&url), Some("eth+test".to_owned()));
    }

    #[test]
    fn prepare_listener_plan_registers_quic_hy2_external_listener_with_ipv6_shadow() {
        struct QuicHy2ExternalFactory {
            enabled: bool,
        }

        impl ExternalListenerFactory<()> for QuicHy2ExternalFactory {
            fn supports_scheme(&self, scheme: &str) -> bool {
                self.enabled && scheme == "quic-hy2"
            }

            fn create(
                &self,
                _request: crate::listener::ExternalListenerRequest,
            ) -> Box<dyn crate::socket::SocketListener<Accepted = ()>> {
                unreachable!("prepare_listener_plan only inspects supported schemes")
            }
        }

        let self_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000042").unwrap();
        let config = ListenerRuntimeConfig {
            urls: vec!["quic-hy2://0.0.0.0:11014".parse().unwrap()],
            enable_ipv6: true,
            socket_context: SocketContext::default(),
        };

        let enabled_plan = prepare_listener_plan::<(), ()>(
            Some(&config),
            self_id,
            None,
            Some(&QuicHy2ExternalFactory { enabled: true }),
        )
        .unwrap();
        assert!(enabled_plan.failures.is_empty());
        assert_eq!(enabled_plan.transports.len(), 1);
        assert_eq!(enabled_plan.external.len(), 2);
        assert_eq!(
            enabled_plan.external[0].0.url,
            "quic-hy2://0.0.0.0:11014".parse().unwrap()
        );
        assert!(enabled_plan.external[0].0.must_succeed);
        assert_eq!(enabled_plan.external[0].0.kind, ListenerKind::External);
        assert_eq!(
            enabled_plan.external[1].0.url,
            "quic-hy2://[::]:11014".parse().unwrap()
        );
        assert!(!enabled_plan.external[1].0.must_succeed);
        assert_eq!(enabled_plan.external[1].0.kind, ListenerKind::External);

        let disabled_plan = prepare_listener_plan::<(), ()>(
            Some(&config),
            self_id,
            None,
            Some(&QuicHy2ExternalFactory { enabled: false }),
        )
        .unwrap();
        assert!(disabled_plan.external.is_empty());
        assert_eq!(disabled_plan.failures.len(), 1);

        let udp_cfg = ListenerRuntimeConfig {
            urls: vec!["udp://0.0.0.0:11010".parse().unwrap()],
            enable_ipv6: false,
            socket_context: SocketContext::default(),
        };
        let stealth = TransportPriority::stealth_first();
        let stealth_plan = prepare_listener_plan_with_posture::<(), ()>(
            Some(&udp_cfg),
            self_id,
            None,
            None,
            Some(&stealth),
        )
        .unwrap();
        match &stealth_plan.transports[1] {
            TransportListenerConfig::Udp { request, .. } => {
                assert!(!request.enable_stun_responder);
                assert!(!request.enable_v4_hole_punch);
            }
            other => panic!("expected udp transport config, got {other:?}"),
        }

        let auto_default = TransportPriority::auto();
        let auto_plan = prepare_listener_plan_with_posture::<(), ()>(
            Some(&udp_cfg),
            self_id,
            None,
            None,
            Some(&auto_default),
        )
        .unwrap();
        match &auto_plan.transports[1] {
            TransportListenerConfig::Udp { request, .. } => {
                assert!(request.enable_stun_responder);
                assert!(request.enable_v4_hole_punch);
            }
            other => panic!("expected udp transport config, got {other:?}"),
        }

        let compat = TransportPriority::compatibility_first();
        let compat_plan = prepare_listener_plan_with_posture::<(), ()>(
            Some(&udp_cfg),
            self_id,
            None,
            None,
            Some(&compat),
        )
        .unwrap();
        match &compat_plan.transports[1] {
            TransportListenerConfig::Udp { request, .. } => {
                assert!(request.enable_stun_responder);
                assert!(request.enable_v4_hole_punch);
            }
            other => panic!("expected udp transport config, got {other:?}"),
        }
    }

    #[test]
    fn prepare_listener_plan_registers_tls_stealth_tcp_listener_with_ipv6_shadow() {
        struct TlsStealthProtocol {
            enabled: bool,
        }

        #[async_trait::async_trait]
        impl ServerProtocolUpgrader<()> for TlsStealthProtocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                self.enabled && scheme == "tls-stealth"
            }

            async fn upgrade_tcp(
                &self,
                _socket: (),
                _local_url: Url,
            ) -> anyhow::Result<crate::connectivity::protocol::ServerProtocolUpgrade> {
                unreachable!()
            }

            async fn upgrade_udp(
                &self,
                _session: crate::socket::udp::UdpSession,
                _local_url: Url,
                _admission: Option<crate::connectivity::protocol::ServerProtocolAdmission>,
            ) -> anyhow::Result<crate::connectivity::protocol::ServerProtocolUpgrade> {
                unreachable!()
            }

            async fn upgrade_byte_stream(
                &self,
                _socket: (),
                _local_url: Url,
                _remote_url: Option<Url>,
            ) -> anyhow::Result<crate::connectivity::protocol::ServerProtocolUpgrade> {
                unreachable!()
            }
        }

        let self_id = uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000043").unwrap();
        let config = ListenerRuntimeConfig {
            urls: vec!["tls-stealth://0.0.0.0:11014".parse().unwrap()],
            enable_ipv6: true,
            socket_context: SocketContext::default(),
        };

        let enabled_plan = prepare_listener_plan::<(), ()>(
            Some(&config),
            self_id,
            Some(&TlsStealthProtocol { enabled: true }),
            None,
        )
        .unwrap();
        assert!(enabled_plan.failures.is_empty());
        assert_eq!(enabled_plan.transports.len(), 3);
        assert_eq!(
            enabled_plan.transports[1].url(),
            &"tls-stealth://0.0.0.0:11014".parse::<Url>().unwrap()
        );
        assert_eq!(
            enabled_plan.transports[2].url(),
            &"tls-stealth://[::]:11014".parse::<Url>().unwrap()
        );

        let disabled_plan = prepare_listener_plan::<(), ()>(
            Some(&config),
            self_id,
            Some(&TlsStealthProtocol { enabled: false }),
            None,
        )
        .unwrap();
        assert_eq!(disabled_plan.transports.len(), 1);
        assert_eq!(disabled_plan.failures.len(), 1);
    }
}
