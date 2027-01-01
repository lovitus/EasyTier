pub mod discovery;

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use async_trait::async_trait;
use dashmap::DashSet;
use percent_encoding::percent_decode_str;
use quanta::Instant;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use url::Url;

use crate::tunnel::ring::RingTunnelRegistry;
use crate::{
    connectivity::{
        protocol::{ClientProtocolUpgrader, ProtocolTransport, protocol_transport},
        transport::{
            self, ConnectedByteStream, ConnectedTransport, TransportConnectKind, UdpSessionMode,
        },
    },
    events::{CoreEvent, CoreEventSink},
    foundation::time,
    host::dns::{DnsQuery, DnsResolver},
    peers::{PeerConnectionOrigin, peer_manager::PeerManagerCore},
    proto::common::TunnelInfo,
    socket::{
        IpVersion, SocketContext,
        tcp::{TcpBindOptions, TcpSocketPurpose, VirtualTcpSocketFactory},
        udp::{UdpBindOptions, VirtualUdpSocketFactory},
    },
    tunnel::{SplitTunnel, Tunnel, TunnelError},
};

const MANUAL_PREFLIGHT_DEFAULT_PORT: u16 = 1000;
const MAX_MANUAL_ENDPOINT_HOPS: usize = 16;
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(60);
const MANUAL_STEALTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

fn manual_default_port(url: &Url) -> u16 {
    crate::connectivity::protocol::protocol_default_port(url.scheme()).unwrap_or(11010)
}

fn is_manual_endpoint_scheme(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "txt" | "srv")
}

/// Checks supported connector and discovery schemes without resolving the URL.
pub fn validate_manual_url(url: &Url) -> anyhow::Result<()> {
    if ManualTransport::from_url(url).is_ok() || is_manual_endpoint_scheme(url.scheme()) {
        Ok(())
    } else {
        anyhow::bail!("unsupported core manual connector URL: {url}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManualTransport {
    Tcp(TcpSocketPurpose),
    Udp(UdpSessionMode),
    ByteStream,
    External,
}

impl ManualTransport {
    pub(crate) fn from_url(url: &Url) -> anyhow::Result<Self> {
        match protocol_transport(url.scheme()) {
            Some(ProtocolTransport::Tcp) => Ok(Self::Tcp(TcpSocketPurpose::ManualConnect)),
            Some(ProtocolTransport::FakeTcp) => Ok(Self::Tcp(TcpSocketPurpose::FakeTcp)),
            Some(ProtocolTransport::Udp(mode)) => Ok(Self::Udp(mode)),
            None if matches!(url.scheme(), "ring" | "unix") => Ok(Self::ByteStream),
            None if url.scheme().eq_ignore_ascii_case("quic-hy2") => Ok(Self::External),
            None => anyhow::bail!("unsupported core manual connector URL: {url}"),
        }
    }

    fn is_udp(self) -> bool {
        matches!(self, Self::Udp(_) | Self::External)
    }

    fn supports_interface_bind(self) -> bool {
        !matches!(
            self,
            Self::Tcp(TcpSocketPurpose::FakeTcp) | Self::ByteStream | Self::External
        )
    }

    fn connect_kind(self) -> anyhow::Result<TransportConnectKind> {
        match self {
            Self::Tcp(purpose) => Ok(TransportConnectKind::Tcp(purpose)),
            Self::Udp(mode) => Ok(TransportConnectKind::Udp(mode)),
            Self::ByteStream => {
                anyhow::bail!("external byte streams do not use an IP transport address")
            }
            Self::External => {
                anyhow::bail!(
                    "external tunnels are connected via ManualConnectorHost::connect_external_tunnel"
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualInterfaceAddrs {
    pub interface_ipv4s: Vec<Ipv4Addr>,
    pub interface_ipv6s: Vec<Ipv6Addr>,
    pub public_ipv6: Option<Ipv6Addr>,
}

#[async_trait]
pub trait ManualConnectorHost: VirtualTcpSocketFactory + VirtualUdpSocketFactory {
    fn supports_external_tunnel(&self, _scheme: &str) -> bool {
        false
    }

    async fn connect_external_tunnel(&self, _url: &Url) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
        Ok(None)
    }

    async fn local_addr_for_remote(
        &self,
        remote_addr: SocketAddr,
        context: SocketContext,
    ) -> anyhow::Result<SocketAddr>;

    async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs>;

    async fn connect_byte_stream(
        &self,
        url: &Url,
    ) -> anyhow::Result<ConnectedByteStream<<Self as VirtualTcpSocketFactory>::Socket>> {
        anyhow::bail!("host does not support external byte stream: {url}")
    }
}

#[async_trait]
pub trait ExternalTunnelConnector: Send + Sync + 'static {
    fn supports_scheme(&self, scheme: &str) -> bool;

    async fn connect(&self, url: &Url) -> anyhow::Result<Box<dyn Tunnel>>;
}

#[async_trait]
pub(crate) trait ManualEndpointResolver: Send + Sync + 'static {
    async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url>;
}

/// Connects one endpoint without owning peer-manager retry or admission policy.
///
/// This is intended for application protocols such as standalone RPC and the
/// configuration client. The host creates transports, while core resolves the
/// endpoint chain and upgrades the resulting socket or session into a tunnel.
pub struct ManualTunnelConnector<H>
where
    H: ManualConnectorHost,
{
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    endpoint_resolver: Arc<dyn ManualEndpointResolver>,
    protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
    options: ManualConnectorOptions,
    ring_registry: Option<Arc<RingTunnelRegistry>>,
}

impl<H> ManualTunnelConnector<H>
where
    H: ManualConnectorHost,
{
    pub(crate) fn new(
        host: Arc<H>,
        dns: Arc<dyn DnsResolver>,
        endpoint_resolver: Arc<dyn ManualEndpointResolver>,
        protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
        options: ManualConnectorOptions,
    ) -> Self {
        Self {
            host,
            dns,
            endpoint_resolver,
            protocol,
            options,
            ring_registry: None,
        }
    }

    pub(crate) fn with_ring_registry(mut self, ring_registry: Arc<RingTunnelRegistry>) -> Self {
        self.ring_registry = Some(ring_registry);
        self
    }

    pub async fn connect(
        &self,
        requested_url: Url,
        ip_version: IpVersion,
    ) -> anyhow::Result<Box<dyn Tunnel>> {
        validate_manual_url(&requested_url)?;
        let endpoint = resolve_manual_endpoint(
            self.endpoint_resolver.as_ref(),
            convert_idn_to_ascii(requested_url.clone())?,
        )
        .await?;
        if endpoint.url.scheme() == "ring" {
            let registry = self
                .ring_registry
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("ring registry is not configured"))?;
            let tunnel = connect_ring_tunnel(registry, &endpoint.url)?;
            return Ok(apply_resolved_endpoint_info(
                tunnel,
                requested_url,
                endpoint.tunnel_prefixes,
            ));
        }

        if let Some(tunnel) = self.host.connect_external_tunnel(&endpoint.url).await? {
            return Ok(apply_resolved_endpoint_info(
                tunnel,
                requested_url,
                endpoint.tunnel_prefixes,
            ));
        }

        if !self.protocol.supports_scheme(endpoint.url.scheme()) {
            anyhow::bail!(
                "unsupported client protocol upgrader: {}",
                endpoint.url.scheme()
            );
        }

        let transport = ManualTransport::from_url(&endpoint.url)?;
        let tunnel = if transport == ManualTransport::ByteStream {
            let connected =
                ConnectedTransport::ByteStream(self.host.connect_byte_stream(&endpoint.url).await?);
            self.protocol
                .upgrade_client(connected, endpoint.url)
                .await?
        } else {
            let raw_addrs = resolve_url_addrs(
                &endpoint.url,
                manual_default_port(&endpoint.url),
                self.options.socket_context(transport, ip_version),
                self.dns.as_ref(),
            )
            .await?;
            let mut candidates = Vec::with_capacity(raw_addrs.len());
            for addr in raw_addrs {
                if !candidates.contains(&addr) {
                    candidates.push(addr);
                }
            }
            if candidates.is_empty() {
                return Err(TunnelError::NoDnsRecordFound(ip_version).into());
            }
            let kind = transport.connect_kind()?;
            let mut last_error = None;
            let mut connected_tunnel = None;
            for remote_addr in candidates {
                match transport::connect_and_upgrade(
                    self.host.clone(),
                    self.protocol.as_ref(),
                    kind,
                    remote_addr,
                    Vec::new(),
                    self.options.tcp_bind.clone(),
                    self.options.udp_bind.clone(),
                    endpoint.url.clone(),
                )
                .await
                {
                    Ok(tunnel) => {
                        connected_tunnel = Some(tunnel);
                        break;
                    }
                    Err(error) => last_error = Some(error),
                }
            }
            connected_tunnel.ok_or_else(|| {
                last_error.unwrap_or_else(|| TunnelError::NoDnsRecordFound(ip_version).into())
            })?
        };
        Ok(apply_resolved_endpoint_info(
            tunnel,
            requested_url,
            endpoint.tunnel_prefixes,
        ))
    }
}

struct ResolvedManualTunnel {
    inner: Box<dyn Tunnel>,
    info: TunnelInfo,
}

impl Tunnel for ResolvedManualTunnel {
    fn split(&self) -> SplitTunnel {
        self.inner.split()
    }

    fn info(&self) -> Option<TunnelInfo> {
        Some(self.info.clone())
    }

    fn control_flush_notifier(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.inner.control_flush_notifier()
    }

    fn datagram_bypass_sink(&self) -> Option<crate::tunnel::DatagramBypassSink> {
        self.inner.datagram_bypass_sink()
    }
}

#[derive(Debug)]
struct ResolvedManualEndpoint {
    url: Url,
    tunnel_prefixes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualConnectorStatus {
    Connected,
    Disconnected,
    Connecting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualConnectorSnapshot {
    pub url: Url,
    pub status: ManualConnectorStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManualConnectorOptions {
    pub reconnect_interval: Duration,
    pub connect_timeout: Duration,
    pub endpoint_discovery_timeout: Duration,
    pub bind_device: bool,
    pub allow_interface_bind: bool,
    pub tcp_bind: TcpBindOptions,
    pub udp_bind: UdpBindOptions,
}

impl Default for ManualConnectorOptions {
    fn default() -> Self {
        Self {
            reconnect_interval: Duration::from_secs(1),
            connect_timeout: Duration::from_secs(2),
            endpoint_discovery_timeout: Duration::from_secs(20),
            bind_device: false,
            allow_interface_bind: true,
            tcp_bind: TcpBindOptions::default(),
            udp_bind: UdpBindOptions::direct_connect(),
        }
    }
}

impl ManualConnectorOptions {
    fn connect_timeout<TcpSocket: 'static>(
        &self,
        url: &Url,
        protocol: &dyn ClientProtocolUpgrader<TcpSocket>,
    ) -> Duration {
        if is_manual_endpoint_scheme(url.scheme()) {
            self.endpoint_discovery_timeout
        } else {
            protocol
                .connect_timeout(url.scheme())
                .or_else(|| {
                    crate::connectivity::transport_priority::is_stealth_scheme(url.scheme())
                        .then_some(MANUAL_STEALTH_CONNECT_TIMEOUT)
                })
                .unwrap_or(self.connect_timeout)
        }
    }

    pub(crate) fn socket_context(
        &self,
        transport: ManualTransport,
        ip_version: IpVersion,
    ) -> SocketContext {
        let context = match transport {
            ManualTransport::Tcp(_) => self.tcp_bind.context.clone(),
            ManualTransport::Udp(_) | ManualTransport::External => self.udp_bind.context.clone(),
            ManualTransport::ByteStream => SocketContext::default(),
        };
        context.with_ip_version(ip_version)
    }
}

struct RetryBackoff {
    retry_at: time::Instant,
    delay: Duration,
}

impl RetryBackoff {
    fn after_failure(previous: Option<&Self>, interval: Duration) -> Self {
        let delay = previous
            .map_or(interval, |previous| previous.delay.saturating_mul(2))
            .min(MAX_RECONNECT_DELAY);
        Self {
            retry_at: time::Instant::now() + delay,
            delay,
        }
    }
}

#[derive(Default)]
struct ManualConnectorState {
    connectors: DashSet<Url>,
    bootstrap_helpers: DashSet<Url>,
    reconnecting: DashSet<Url>,
    removed: DashSet<Url>,
    // The same lock guards the retry schedule and transitions between the sets.
    state_lock: Mutex<BTreeMap<Url, RetryBackoff>>,
}

struct ManualConnectorData<H>
where
    H: ManualConnectorHost,
{
    state: Arc<ManualConnectorState>,
    peer_manager: Weak<PeerManagerCore>,
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    endpoint_resolver: Arc<dyn ManualEndpointResolver>,
    protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
    ring_registry: Arc<RingTunnelRegistry>,
    events: Arc<dyn CoreEventSink>,
    options: ManualConnectorOptions,
}

pub(crate) struct ManualConnectorManager<H>
where
    H: ManualConnectorHost,
{
    data: Arc<ManualConnectorData<H>>,
    task: Mutex<Option<ManualConnectorTask>>,
}

struct ManualConnectorTask {
    cancel: CancellationToken,
    handle: AbortOnDropHandle<()>,
}

struct ReconnectReservation {
    state: Arc<ManualConnectorState>,
    url: Url,
}

impl ReconnectReservation {
    fn new(state: Arc<ManualConnectorState>, url: Url) -> Self {
        Self { state, url }
    }

    fn record_result(&self, result: anyhow::Result<()>, interval: Duration) {
        let mut retries = self.state.state_lock.lock().unwrap();
        if self.state.removed.contains(&self.url) {
            return;
        }
        match result {
            Ok(()) => {
                retries.remove(&self.url);
            }
            Err(error) => {
                let previous = retries.get(&self.url);
                if previous.is_none() {
                    tracing::warn!(target: "CORE::INSTANCE::CONNECTION", url = %self.url, error = %format_args!("{error:#}"), "manual connection failed; retrying");
                }
                let next = RetryBackoff::after_failure(previous, interval);
                retries.insert(self.url.clone(), next);
            }
        }
    }
}

impl Drop for ReconnectReservation {
    fn drop(&mut self) {
        let _state_guard = self
            .state
            .state_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if finish_reconnect_attempt(&self.state, &self.url) {
            tracing::warn!(url = %self.url, "manual connector removed after reconnect");
        }
    }
}

impl<H> ManualConnectorManager<H>
where
    H: ManualConnectorHost,
{
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        peer_manager: Arc<PeerManagerCore>,
        host: Arc<H>,
        dns: Arc<dyn DnsResolver>,
        endpoint_resolver: Arc<dyn ManualEndpointResolver>,
        protocol: Arc<dyn ClientProtocolUpgrader<<H as VirtualTcpSocketFactory>::Socket>>,
        ring_registry: Arc<RingTunnelRegistry>,
        options: ManualConnectorOptions,
        events: Arc<dyn CoreEventSink>,
    ) -> Self {
        let data = Arc::new(ManualConnectorData {
            state: Arc::new(ManualConnectorState::default()),
            peer_manager: Arc::downgrade(&peer_manager),
            host,
            dns,
            endpoint_resolver,
            protocol,
            ring_registry,
            events,
            options,
        });
        Self {
            data,
            task: Mutex::new(None),
        }
    }

    pub fn start(&self) {
        let mut task_slot = self.task.lock().unwrap();
        if task_slot
            .as_ref()
            .is_some_and(|task| !task.handle.is_finished())
        {
            return;
        }
        let cancel = CancellationToken::new();
        task_slot.replace(ManualConnectorTask {
            handle: AbortOnDropHandle::new(tokio::spawn(Self::run(
                self.data.clone(),
                cancel.clone(),
            ))),
            cancel,
        });
    }

    pub async fn stop(&self) {
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            task.cancel.cancel();
            let _ = task.handle.await;
        }
        let _state_guard = self.data.state.state_lock.lock().unwrap();
        restore_interrupted_connectors(&self.data.state);
    }

    pub fn add_connector(&self, url: Url) -> anyhow::Result<()> {
        validate_manual_url(&url)?;
        let _state_guard = self.data.state.state_lock.lock().unwrap();
        self.data.state.removed.remove(&url);
        self.data.state.bootstrap_helpers.remove(&url);
        if !self.data.state.reconnecting.contains(&url) {
            self.data.state.connectors.insert(url);
        }
        Ok(())
    }

    /// Registers a runtime bootstrap helper URL whose reconnect loop pauses whenever
    /// either the primary peer map or the foreign network client peer map has any
    /// live connection, and resumes automatically once disconnected.
    pub fn add_runtime_bootstrap_helper(&self, url: Url) -> anyhow::Result<()> {
        validate_manual_url(&url)?;
        let _state_guard = self.data.state.state_lock.lock().unwrap();
        let already_permanent = (self.data.state.connectors.contains(&url)
            || self.data.state.reconnecting.contains(&url))
            && !self.data.state.bootstrap_helpers.contains(&url);
        if already_permanent {
            return Ok(());
        }
        self.data.state.removed.remove(&url);
        self.data.state.bootstrap_helpers.insert(url.clone());
        if !self.data.state.reconnecting.contains(&url) {
            self.data.state.connectors.insert(url);
        }
        Ok(())
    }

    pub fn remove_connector(&self, url: &Url) -> bool {
        let mut retries = self.data.state.state_lock.lock().unwrap();
        retries.remove(url);
        self.data.state.bootstrap_helpers.remove(url);
        if self.data.state.connectors.remove(url).is_some() {
            tracing::warn!(%url, "manual connector removed");
            return true;
        }
        if self.data.state.reconnecting.contains(url) {
            self.data.state.removed.insert(url.clone());
            return true;
        }
        false
    }

    pub fn clear_connectors(&self) {
        let mut retries = self.data.state.state_lock.lock().unwrap();
        retries.clear();
        self.data.state.bootstrap_helpers.clear();
        self.data.state.connectors.clear();
        for url in self.data.state.reconnecting.iter() {
            self.data.state.removed.insert(url.key().clone());
        }
    }

    pub fn list_connectors(&self) -> Vec<ManualConnectorSnapshot> {
        let _state_guard = self.data.state.state_lock.lock().unwrap();
        let peer_manager = self.data.peer_manager.upgrade();
        let mut snapshots = self
            .data
            .state
            .connectors
            .iter()
            .map(|entry| {
                let url = entry.key().clone();
                let connected = peer_manager
                    .as_ref()
                    .is_some_and(|peer_manager| client_url_is_alive(peer_manager, &url));
                ManualConnectorSnapshot {
                    url,
                    status: if connected {
                        ManualConnectorStatus::Connected
                    } else {
                        ManualConnectorStatus::Disconnected
                    },
                }
            })
            .collect::<Vec<_>>();
        snapshots.extend(self.data.state.reconnecting.iter().map(|entry| {
            ManualConnectorSnapshot {
                url: entry.key().clone(),
                status: ManualConnectorStatus::Connecting,
            }
        }));
        snapshots
    }

    async fn run(data: Arc<ManualConnectorData<H>>, cancel: CancellationToken) {
        let mut interval = crate::foundation::time::interval(data.options.reconnect_interval);
        let mut reconnect_tasks = JoinSet::new();

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {
                    let Some(peer_manager) = data.peer_manager.upgrade() else {
                        break;
                    };
                    let network_has_live_conn = peer_manager.has_any_live_network_conn();
                    for url in take_dead_connectors_for_reconnect_with_pause(
                        &data.state,
                        network_has_live_conn,
                        |url| client_url_is_alive(&peer_manager, url),
                    ) {
                        let task_data = data.clone();
                        let reservation =
                            ReconnectReservation::new(data.state.clone(), url.clone());
                        reconnect_tasks.spawn(async move {
                            let interval = task_data.options.reconnect_interval;
                            reservation.record_result(reconnect(task_data, url).await, interval);
                        });
                    }
                }
                result = reconnect_tasks.join_next(), if !reconnect_tasks.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::error!(?error, "manual reconnect task failed");
                    }
                }
            }
        }

        reconnect_tasks.abort_all();
        while reconnect_tasks.join_next().await.is_some() {}

        let _state_guard = data.state.state_lock.lock().unwrap();
        restore_interrupted_connectors(&data.state);
    }
}

fn finish_reconnect_attempt(state: &ManualConnectorState, url: &Url) -> bool {
    if state.reconnecting.remove(url).is_none() {
        return false;
    }
    if state.removed.remove(url).is_some() {
        return true;
    }
    state.connectors.insert(url.clone());
    false
}

fn restore_interrupted_connectors(state: &ManualConnectorState) {
    let interrupted = state
        .reconnecting
        .iter()
        .map(|entry| entry.key().clone())
        .collect::<Vec<_>>();
    for url in interrupted {
        finish_reconnect_attempt(state, &url);
    }
}

#[cfg(test)]
fn take_dead_connectors_for_reconnect(
    state: &ManualConnectorState,
    is_alive: impl Fn(&Url) -> bool,
) -> BTreeSet<Url> {
    take_dead_connectors_for_reconnect_with_pause(state, false, is_alive)
}

fn take_dead_connectors_for_reconnect_with_pause(
    state: &ManualConnectorState,
    network_has_live_conn: bool,
    is_alive: impl Fn(&Url) -> bool,
) -> BTreeSet<Url> {
    let mut retries = state.state_lock.lock().unwrap();
    let now = time::Instant::now();
    let dead_connectors = state
        .connectors
        .iter()
        .filter_map(|entry| {
            let url = entry.key();
            if is_alive(url) || (network_has_live_conn && state.bootstrap_helpers.contains(url)) {
                retries.remove(url);
                None
            } else {
                retries
                    .get(url)
                    .is_none_or(|retry| now >= retry.retry_at)
                    .then(|| url.clone())
            }
        })
        .collect::<BTreeSet<_>>();
    for url in &dead_connectors {
        let removed = state.connectors.remove(url);
        debug_assert!(removed.is_some());
        let inserted = state.reconnecting.insert(url.clone());
        debug_assert!(inserted);
    }
    dead_connectors
}

fn client_url_is_alive(peer_manager: &PeerManagerCore, url: &Url) -> bool {
    peer_manager.get_peer_map().is_client_url_alive(url)
        || peer_manager
            .get_foreign_network_client()
            .is_client_url_alive(url)
}

async fn resolve_manual_endpoint(
    resolver: &dyn ManualEndpointResolver,
    requested_url: Url,
) -> anyhow::Result<ResolvedManualEndpoint> {
    let mut url = requested_url;
    let mut tunnel_prefixes = Vec::new();
    let mut visited = BTreeSet::new();
    loop {
        if !visited.insert(url.clone()) {
            anyhow::bail!("manual endpoint resolution cycle detected at {url}");
        }
        if ManualTransport::from_url(&url).is_ok() {
            return Ok(ResolvedManualEndpoint {
                url,
                tunnel_prefixes,
            });
        }
        if !is_manual_endpoint_scheme(url.scheme()) {
            anyhow::bail!("unsupported resolved manual connector URL: {url}");
        }
        if tunnel_prefixes.len() >= MAX_MANUAL_ENDPOINT_HOPS {
            anyhow::bail!("manual endpoint resolution exceeded {MAX_MANUAL_ENDPOINT_HOPS} hops");
        }
        tunnel_prefixes.push(url.scheme().to_owned());
        url = convert_idn_to_ascii(resolver.resolve_endpoint(&url).await?)?;
    }
}

fn apply_resolved_endpoint_info(
    tunnel: Box<dyn Tunnel>,
    requested_url: Url,
    tunnel_prefixes: Vec<String>,
) -> Box<dyn Tunnel> {
    let requested_remote: crate::proto::common::Url = requested_url.into();
    let current_info = tunnel.info();
    let remote_already_matches = current_info
        .as_ref()
        .and_then(|info| info.remote_addr.as_ref())
        == Some(&requested_remote);
    if tunnel_prefixes.is_empty() && remote_already_matches {
        return tunnel;
    }
    let inner_info = current_info.unwrap_or_default();
    let tunnel_type = if tunnel_prefixes.is_empty() {
        inner_info.tunnel_type
    } else if inner_info.tunnel_type.is_empty() {
        tunnel_prefixes.join("-")
    } else {
        format!("{}-{}", tunnel_prefixes.join("-"), inner_info.tunnel_type)
    };
    Box::new(ResolvedManualTunnel {
        inner: tunnel,
        info: TunnelInfo {
            local_addr: inner_info.local_addr,
            remote_addr: Some(requested_remote),
            resolved_remote_addr: inner_info.resolved_remote_addr.or(inner_info.remote_addr),
            tunnel_type,
        },
    })
}

fn connect_ring_tunnel(
    registry: &RingTunnelRegistry,
    endpoint: &Url,
) -> anyhow::Result<Box<dyn Tunnel>> {
    let remote_id = endpoint
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("ring URL has no peer id: {endpoint}"))?
        .parse()?;
    Ok(registry.connect(remote_id)?.into_tunnel())
}

async fn resolve_reconnect_ip_versions(
    url: &Url,
    connect_timeout: Duration,
    context: SocketContext,
    dns: &dyn DnsResolver,
) -> anyhow::Result<Vec<IpVersion>> {
    if matches!(
        ManualTransport::from_url(url),
        Ok(ManualTransport::ByteStream)
    ) {
        return Ok(vec![IpVersion::Both]);
    }
    if matches!(url.scheme(), "txt" | "srv") {
        return Ok(vec![IpVersion::Both]);
    }

    let addrs = with_timeout_budget(
        "resolve",
        Instant::now(),
        connect_timeout,
        resolve_url_addrs(
            url,
            MANUAL_PREFLIGHT_DEFAULT_PORT,
            context.with_ip_version(IpVersion::Both),
            dns,
        ),
    )
    .await?;
    tracing::debug!(?addrs, %url, "manual preflight resolve done");

    let mut ip_versions = Vec::new();
    if addrs.iter().any(SocketAddr::is_ipv4) {
        ip_versions.push(IpVersion::V4);
    }
    if addrs.iter().any(SocketAddr::is_ipv6) {
        ip_versions.push(IpVersion::V6);
    }
    Ok(ip_versions)
}

async fn reconnect<H>(data: Arc<ManualConnectorData<H>>, url: Url) -> anyhow::Result<()>
where
    H: ManualConnectorHost,
{
    validate_manual_url(&url)?;
    let connect_timeout = data.options.connect_timeout(&url, data.protocol.as_ref());
    tracing::debug!(%url, "manual reconnect start");
    let normalized_url = match convert_idn_to_ascii(url.clone()) {
        Ok(url) => url,
        Err(error) => {
            emit_connect_error(&data, &url, IpVersion::Both, &error);
            return Err(error);
        }
    };
    let ip_versions = match if data.host.supports_external_tunnel(normalized_url.scheme()) {
        Ok(vec![IpVersion::Both])
    } else {
        resolve_reconnect_ip_versions(
            &normalized_url,
            connect_timeout,
            ManualTransport::from_url(&normalized_url)
                .ok()
                .map(|transport| data.options.socket_context(transport, IpVersion::Both))
                .unwrap_or_default(),
            data.dns.as_ref(),
        )
        .await
    } {
        Ok(ip_versions) => ip_versions,
        Err(error) => {
            emit_connect_error(&data, &url, IpVersion::Both, &error);
            return Err(error);
        }
    };

    let mut last_error = anyhow::anyhow!("cannot get IP from URL");
    for ip_version in ip_versions {
        let started_at = Instant::now();
        match reconnect_with_ip_version(
            data.clone(),
            url.clone(),
            ip_version,
            started_at,
            connect_timeout,
        )
        .await
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                emit_connect_error(&data, &url, ip_version, &error);
                last_error = error;
            }
        }
    }
    Err(last_error)
}

async fn reconnect_with_ip_version<H>(
    data: Arc<ManualConnectorData<H>>,
    requested_url: Url,
    ip_version: IpVersion,
    started_at: Instant,
    connect_timeout: Duration,
) -> anyhow::Result<()>
where
    H: ManualConnectorHost,
{
    if data.state.bootstrap_helpers.contains(&requested_url)
        && data
            .peer_manager
            .upgrade()
            .is_some_and(|peer_manager| peer_manager.has_any_live_network_conn())
    {
        return Ok(());
    }
    let endpoint = with_timeout_budget(
        "discover",
        started_at,
        connect_timeout,
        resolve_manual_endpoint(
            data.endpoint_resolver.as_ref(),
            convert_idn_to_ascii(requested_url.clone())?,
        ),
    )
    .await?;
    let uses_external_tunnel = data.host.supports_external_tunnel(endpoint.url.scheme());
    if endpoint.url.scheme() != "ring"
        && !uses_external_tunnel
        && !data.protocol.supports_scheme(endpoint.url.scheme())
    {
        anyhow::bail!(
            "unsupported client protocol upgrader: {}",
            endpoint.url.scheme()
        );
    }
    let external_addrs = if uses_external_tunnel {
        Some(
            with_timeout_budget("resolve", started_at, connect_timeout, async {
                let peer_manager = data.peer_manager.upgrade().ok_or_else(|| {
                    anyhow::anyhow!("peer manager is gone, cannot resolve connector")
                })?;
                resolve_remote_addrs(
                    peer_manager.as_ref(),
                    data.host.as_ref(),
                    data.dns.as_ref(),
                    &endpoint.url,
                    manual_default_port(&endpoint.url),
                    data.options
                        .socket_context(ManualTransport::External, ip_version),
                )
                .await
            })
            .await?,
        )
    } else {
        None
    };
    let transport = (endpoint.url.scheme() != "ring" && !uses_external_tunnel)
        .then(|| ManualTransport::from_url(&endpoint.url))
        .transpose()?;
    let resolved = match transport {
        None | Some(ManualTransport::ByteStream) => None,
        Some(transport) => Some(
            with_timeout_budget("resolve", started_at, connect_timeout, async {
                let peer_manager = data.peer_manager.upgrade().ok_or_else(|| {
                    anyhow::anyhow!("peer manager is gone, cannot resolve connector")
                })?;
                let remote_addrs = resolve_remote_addrs(
                    peer_manager.as_ref(),
                    data.host.as_ref(),
                    data.dns.as_ref(),
                    &endpoint.url,
                    manual_default_port(&endpoint.url),
                    data.options.socket_context(transport, ip_version),
                )
                .await?;
                let mut candidates = Vec::with_capacity(remote_addrs.len());
                for remote_addr in remote_addrs {
                    let bind_addrs = if data.options.bind_device
                        && data.options.allow_interface_bind
                        && transport.supports_interface_bind()
                    {
                        collect_bind_addrs(
                            peer_manager.as_ref(),
                            data.host.as_ref(),
                            transport.is_udp(),
                            remote_addr,
                        )
                        .await?
                    } else {
                        Vec::new()
                    };
                    candidates.push((remote_addr, bind_addrs));
                }
                Ok(candidates)
            })
            .await?,
        ),
    };
    data.events.emit(CoreEvent::ManualConnecting {
        url: requested_url.clone(),
    });

    let mut interface_connect_pending = false;
    let tunnel = with_timeout_budget("connect", started_at, connect_timeout, async {
        if endpoint.url.scheme() == "ring" {
            return connect_ring_tunnel(&data.ring_registry, &endpoint.url);
        }
        if uses_external_tunnel {
            let candidates = external_addrs.expect("external tunnel must resolve candidate addrs");
            let total = candidates.len();
            let mut last_error = None;
            for (idx, remote_addr) in candidates.into_iter().enumerate() {
                let remaining = connect_timeout
                    .checked_sub(started_at.elapsed())
                    .filter(|remaining| !remaining.is_zero())
                    .ok_or_else(|| {
                        anyhow::anyhow!("connect timeout after {:?}", started_at.elapsed())
                    })?;
                let remaining_count = (total - idx) as u32;
                let attempt_timeout = if remaining_count <= 1 {
                    remaining
                } else {
                    (remaining / remaining_count).max(Duration::from_millis(250).min(remaining))
                };
                let candidate_url = build_resolved_external_url(&endpoint.url, remote_addr)?;
                match crate::foundation::time::timeout(
                    attempt_timeout,
                    data.host.connect_external_tunnel(&candidate_url),
                )
                .await
                {
                    Ok(Ok(Some(tunnel))) => return Ok(tunnel),
                    Ok(Ok(None)) => {
                        last_error = Some(anyhow::anyhow!(
                            "host did not provide external tunnel for {candidate_url}"
                        ));
                    }
                    Ok(Err(error)) => last_error = Some(error),
                    Err(_) => {
                        last_error =
                            Some(anyhow::anyhow!("connect timeout after {attempt_timeout:?}"));
                    }
                }
            }
            return Err(last_error.unwrap_or_else(|| {
                anyhow::anyhow!("no candidate addresses for {}", endpoint.url)
            }));
        }
        let transport = transport.expect("non-Ring endpoint should have a transport");
        match resolved {
            Some(candidates) => {
                let kind = transport.connect_kind()?;
                let total = candidates.len();
                let mut last_error = None;
                for (idx, (remote_addr, bind_addrs)) in candidates.into_iter().enumerate() {
                    let remaining = connect_timeout
                        .checked_sub(started_at.elapsed())
                        .filter(|remaining| !remaining.is_zero())
                        .ok_or_else(|| {
                            anyhow::anyhow!("connect timeout after {:?}", started_at.elapsed())
                        })?;
                    let remaining_count = (total - idx) as u32;
                    let attempt_timeout = if remaining_count <= 1 {
                        remaining
                    } else {
                        (remaining / remaining_count).max(Duration::from_millis(250).min(remaining))
                    };
                    interface_connect_pending = !bind_addrs.is_empty();
                    let attempt = transport::connect_and_upgrade(
                        data.host.clone(),
                        data.protocol.as_ref(),
                        kind,
                        remote_addr,
                        bind_addrs,
                        data.options.tcp_bind.clone(),
                        data.options.udp_bind.clone(),
                        endpoint.url.clone(),
                    );
                    match crate::foundation::time::timeout(attempt_timeout, attempt).await {
                        Ok(Ok(tunnel)) => {
                            interface_connect_pending = false;
                            return Ok(tunnel);
                        }
                        Ok(Err(error)) => {
                            interface_connect_pending = false;
                            last_error = Some(error);
                        }
                        Err(_) => {
                            interface_connect_pending = false;
                            last_error =
                                Some(anyhow::anyhow!("connect timeout after {attempt_timeout:?}"));
                        }
                    }
                }
                Err(last_error.unwrap_or_else(|| {
                    anyhow::anyhow!("no candidate addresses for {}", endpoint.url)
                }))
            }
            None => {
                let connected = ConnectedTransport::ByteStream(
                    data.host.connect_byte_stream(&endpoint.url).await?,
                );
                data.protocol.upgrade_client(connected, endpoint.url).await
            }
        }
    })
    .await
    .map_err(|error| {
        if interface_connect_pending {
            anyhow::anyhow!("{error}; if the peer is otherwise reachable, try --bind-device false")
        } else {
            error
        }
    })?;
    let tunnel =
        apply_resolved_endpoint_info(tunnel, requested_url.clone(), endpoint.tunnel_prefixes);
    let peer_manager = data
        .peer_manager
        .upgrade()
        .ok_or_else(|| anyhow::anyhow!("peer manager is gone, cannot reconnect"))?;
    let (peer_id, conn_id) =
        with_timeout_budget("handshake", started_at, connect_timeout, async move {
            peer_manager
                .add_client_tunnel_with_peer_id_hint(tunnel, PeerConnectionOrigin::Manual, None)
                .await
                .map_err(anyhow::Error::from)
        })
        .await?;
    tracing::info!(peer_id, %conn_id, %requested_url, "manual reconnect succeeded");
    Ok(())
}

fn is_usable_sni_domain(domain: &str) -> bool {
    let trimmed = domain.trim().trim_end_matches('.');
    let bytes = trimmed.as_bytes();
    !(trimmed.is_empty()
        || trimmed.parse::<IpAddr>().is_ok()
        || trimmed.eq_ignore_ascii_case("localhost")
        || (bytes.len() >= 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".local")))
}

fn build_resolved_external_url(base_url: &Url, remote_addr: SocketAddr) -> anyhow::Result<Url> {
    let mut resolved_url = base_url.clone();
    if let Some(domain) = resolved_url
        .domain()
        .filter(|host| is_usable_sni_domain(host))
        .map(str::to_owned)
        && !resolved_url
            .query_pairs()
            .any(|(k, _)| k.eq_ignore_ascii_case("sni"))
    {
        resolved_url.query_pairs_mut().append_pair("sni", &domain);
    }
    resolved_url
        .set_ip_host(remote_addr.ip())
        .map_err(|_| anyhow::anyhow!("failed to set resolved IP host on {base_url}"))?;
    resolved_url
        .set_port(Some(remote_addr.port()))
        .map_err(|_| anyhow::anyhow!("failed to set resolved port on {base_url}"))?;
    Ok(resolved_url)
}

pub(crate) async fn resolve_remote_addrs<H>(
    peer_manager: &PeerManagerCore,
    host: &H,
    dns: &dyn DnsResolver,
    url: &Url,
    default_port: u16,
    context: SocketContext,
) -> anyhow::Result<Vec<SocketAddr>>
where
    H: ManualConnectorHost,
{
    let ip_version = context.ip_version;
    let addrs = resolve_url_addrs(url, default_port, context.clone(), dns).await?;
    let mut deduped = Vec::with_capacity(addrs.len());
    for addr in addrs {
        if !deduped.contains(&addr) {
            deduped.push(addr);
        }
    }
    let mut usable = Vec::new();
    let mut rejected_reason = None;
    let mut route_error = None;
    for addr in deduped {
        let SocketAddr::V6(v6_addr) = addr else {
            usable.push(addr);
            continue;
        };
        if peer_manager.is_easytier_managed_ipv6(v6_addr.ip()).await {
            rejected_reason = Some(format!(
                "{url} resolves to EasyTier-managed IPv6 {}",
                v6_addr.ip()
            ));
            continue;
        }
        match host.local_addr_for_remote(addr, context.clone()).await {
            Ok(SocketAddr::V6(local_addr))
                if peer_manager.is_easytier_managed_ipv6(local_addr.ip()).await =>
            {
                rejected_reason = Some(format!(
                    "{url} would use EasyTier-managed IPv6 {} as local source for {v6_addr}",
                    local_addr.ip()
                ));
            }
            Ok(_) => usable.push(addr),
            Err(error) => {
                route_error = Some(error);
            }
        }
    }

    if usable.is_empty() {
        if let Some(reason) = rejected_reason {
            anyhow::bail!("{reason}, refusing overlay-backed underlay connection");
        }
        if let Some(error) = route_error {
            return Err(error);
        }
        return Err(TunnelError::NoDnsRecordFound(ip_version).into());
    }
    Ok(usable)
}

pub(crate) async fn resolve_remote_addr<H>(
    peer_manager: &PeerManagerCore,
    host: &H,
    dns: &dyn DnsResolver,
    url: &Url,
    default_port: u16,
    context: SocketContext,
) -> anyhow::Result<SocketAddr>
where
    H: ManualConnectorHost,
{
    let ip_version = context.ip_version;
    resolve_remote_addrs(peer_manager, host, dns, url, default_port, context)
        .await?
        .choose(&mut rand::thread_rng())
        .copied()
        .ok_or_else(|| TunnelError::NoDnsRecordFound(ip_version).into())
}

pub(crate) async fn collect_bind_addrs<H>(
    peer_manager: &PeerManagerCore,
    host: &H,
    is_udp: bool,
    remote_addr: SocketAddr,
) -> anyhow::Result<Vec<SocketAddr>>
where
    H: ManualConnectorHost,
{
    if is_udp && remote_addr.is_ipv6() {
        return Ok(Vec::new());
    }

    let addrs = host.interface_addrs().await?;
    if remote_addr.is_ipv4() {
        return Ok(addrs
            .interface_ipv4s
            .into_iter()
            .map(|addr| SocketAddr::new(IpAddr::V4(addr), 0))
            .collect());
    }

    let mut ipv6s = addrs.interface_ipv6s;
    ipv6s.extend(addrs.public_ipv6);
    let mut ret = Vec::new();
    for addr in ipv6s {
        if !peer_manager.is_easytier_managed_ipv6(&addr).await {
            ret.push(SocketAddr::new(IpAddr::V6(addr), 0));
        }
    }
    Ok(ret)
}

pub(crate) async fn resolve_url_addrs(
    url: &Url,
    default_port: u16,
    context: SocketContext,
    dns: &dyn DnsResolver,
) -> anyhow::Result<Vec<SocketAddr>> {
    let ip_version = context.ip_version;
    let host = url
        .host()
        .ok_or_else(|| anyhow::anyhow!("URL has no host: {url}"))?;
    let port = url.port().unwrap_or(default_port);
    let addrs = match host {
        url::Host::Ipv4(addr) => vec![SocketAddr::new(IpAddr::V4(addr), port)],
        url::Host::Ipv6(addr) => vec![SocketAddr::new(IpAddr::V6(addr), port)],
        url::Host::Domain(host) => {
            let ips = if let Ok(ip) = host.parse::<IpAddr>() {
                vec![ip]
            } else {
                dns.resolve(DnsQuery::new(host, context)).await?
            };
            ips.into_iter()
                .map(|addr| SocketAddr::new(addr, port))
                .collect()
        }
    };
    let addrs = addrs
        .into_iter()
        .filter(|addr| match ip_version {
            IpVersion::V4 => addr.is_ipv4(),
            IpVersion::V6 => addr.is_ipv6(),
            IpVersion::Both => true,
        })
        .collect::<Vec<_>>();
    if addrs.is_empty() {
        return Err(TunnelError::NoDnsRecordFound(ip_version).into());
    }
    Ok(addrs)
}

pub(crate) fn convert_idn_to_ascii(mut url: Url) -> anyhow::Result<Url> {
    if url.is_special() {
        return Ok(url);
    }
    if let Some(domain) = url.domain() {
        let domain = percent_decode_str(domain).decode_utf8()?;
        let domain = idna::domain_to_ascii(&domain)?;
        url.set_host(Some(&domain))?;
    }
    Ok(url)
}

fn emit_connect_error<H>(
    data: &ManualConnectorData<H>,
    url: &Url,
    ip_version: IpVersion,
    error: &anyhow::Error,
) where
    H: ManualConnectorHost,
{
    data.events.emit(CoreEvent::ManualConnectError {
        url: url.clone(),
        ip_version,
        error: format!("{error:#?}"),
    });
}

async fn with_timeout_budget<T, F>(
    stage: &'static str,
    started_at: Instant,
    total_timeout: Duration,
    future: F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    let remaining = total_timeout
        .checked_sub(started_at.elapsed())
        .filter(|remaining| !remaining.is_zero())
        .ok_or_else(|| anyhow::anyhow!("{stage} timeout after {:?}", started_at.elapsed()))?;
    crate::foundation::time::timeout(remaining, future)
        .await
        .map_err(|_| anyhow::anyhow!("{stage} timeout after {remaining:?}"))?
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::socket::udp::UdpSessionProtocol;

    use super::*;

    fn reserve_pending_connector(
        state: &Arc<ManualConnectorState>,
        url: &Url,
    ) -> ReconnectReservation {
        let _state_guard = state.state_lock.lock().unwrap();
        assert!(state.connectors.remove(url).is_some());
        assert!(state.reconnecting.insert(url.clone()));
        ReconnectReservation::new(state.clone(), url.clone())
    }

    fn assert_connector_is_pending(state: &ManualConnectorState, url: &Url) {
        assert!(state.connectors.contains(url));
        assert!(!state.reconnecting.contains(url));
        assert!(!state.removed.contains(url));
    }

    #[tokio::test(start_paused = true)]
    async fn offline_connector_backs_off_independently_until_recovery() {
        let state = Arc::new(ManualConnectorState::default());
        let peer: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        let other: Url = "tcp://127.0.0.1:11011".parse().unwrap();
        let tick = Duration::from_secs(1);
        let due = || take_dead_connectors_for_reconnect(&state, |_| false);
        let finish = |url: &Url, result| {
            ReconnectReservation::new(state.clone(), url.clone()).record_result(result, tick);
        };
        state.connectors.insert(peer.clone());
        assert_eq!(due(), BTreeSet::from([peer.clone()]));
        for seconds in [1, 2, 4, 8, 16, 32, 60, 60] {
            finish(&peer, Err(anyhow::anyhow!("offline")));
            if seconds == 8 {
                state.connectors.insert(other.clone());
                assert_eq!(due(), BTreeSet::from([other.clone()]));
                finish(&other, Ok(()));
            }
            let due_peer = || take_dead_connectors_for_reconnect(&state, |url| url == &other);
            tokio::time::advance(Duration::from_secs(seconds) - tick).await;
            assert!(due_peer().is_empty());
            tokio::time::advance(tick).await;
            assert_eq!(due_peer(), BTreeSet::from([peer.clone()]));
        }
        finish(&peer, Ok(()));
        let due_peer = || take_dead_connectors_for_reconnect(&state, |url| url == &other);
        assert_eq!(due_peer(), BTreeSet::from([peer.clone()]));
        finish(&peer, Err(anyhow::anyhow!("offline again")));
        tokio::time::advance(tick).await;
        assert_eq!(due_peer(), BTreeSet::from([peer]));
    }

    #[test]
    fn idn_normalization_covers_connector_schemes_and_url_round_trips() {
        let cases = [
            ("example.com", "example.com"),
            ("test.org:8080/path", "test.org:8080/path"),
            ("räksmörgås.nu", "xn--rksmrgs-5wao1o.nu"),
            ("中文.测试", "xn--fiq228c.xn--0zwm56d"),
            ("räksmörgås.nu:8080", "xn--rksmrgs-5wao1o.nu:8080"),
            ("例子.测试/path", "xn--fsqu00a.xn--0zwm56d/path"),
            ("中文.测试:9000/api", "xn--fiq228c.xn--0zwm56d:9000/api"),
            ("räksmörgås.nu:8080/path", "xn--rksmrgs-5wao1o.nu:8080/path"),
            (
                "中文.测试:8000/用户/管理",
                "xn--fiq228c.xn--0zwm56d:8000/%E7%94%A8%E6%88%B7/%E7%AE%A1%E7%90%86",
            ),
            ("[2001:db8::1]:8080", "[2001:db8::1]:8080"),
            ("[2001:db8::1]/path", "[2001:db8::1]/path"),
            (
                "[2001:db8::1]/路径/资源",
                "[2001:db8::1]/%E8%B7%AF%E5%BE%84/%E8%B5%84%E6%BA%90",
            ),
        ];
        let schemes = ["tcp", "udp", "ws", "wss", "wg", "quic", "http", "https"];

        for (host_part, expected_host_part) in cases {
            for scheme in schemes {
                for round_trip in [false, true] {
                    let input = Url::parse(&format!("{scheme}://{host_part}")).unwrap();
                    let input = if round_trip {
                        input.to_string().parse().unwrap()
                    } else {
                        input
                    };
                    let actual = convert_idn_to_ascii(input.clone()).unwrap().to_string();
                    let mut expected = format!("{scheme}://{expected_host_part}");
                    if input.is_special()
                        && actual.ends_with('/')
                        && !expected_host_part.ends_with('/')
                    {
                        expected.push('/');
                    }
                    assert_eq!(actual, expected, "scheme={scheme}, input={host_part}");
                }
            }
        }
    }

    struct StaticDnsResolver {
        ips: Vec<IpAddr>,
        queries: Mutex<Vec<DnsQuery>>,
    }

    struct ChainedEndpointResolver;

    struct CyclingEndpointResolver;

    struct PlainRedirectChainResolver;

    #[async_trait]
    impl ManualEndpointResolver for ChainedEndpointResolver {
        async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url> {
            match url.scheme() {
                "http" => Ok("txt://discovery.example".parse().unwrap()),
                "txt" => Ok("tcp://peer.example:12000".parse().unwrap()),
                scheme => anyhow::bail!("unexpected endpoint scheme: {scheme}"),
            }
        }
    }

    #[async_trait]
    impl ManualEndpointResolver for PlainRedirectChainResolver {
        async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url> {
            match url.as_str() {
                "https://alias.example/" => Ok("https://discovery.example/".parse().unwrap()),
                "https://discovery.example/" => Ok("txt://discovery.example".parse().unwrap()),
                "txt://discovery.example" => Ok("tcp://peer.example:12000".parse().unwrap()),
                url => anyhow::bail!("unexpected endpoint URL: {url}"),
            }
        }
    }

    #[async_trait]
    impl ManualEndpointResolver for CyclingEndpointResolver {
        async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url> {
            Ok(url.clone())
        }
    }

    #[async_trait]
    impl DnsResolver for StaticDnsResolver {
        async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            self.queries.lock().unwrap().push(query);
            Ok(self.ips.clone())
        }
    }

    #[test]
    fn manual_transport_maps_ip_protocols_to_their_socket_boundary() {
        let cases = [
            (
                "tcp://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::ManualConnect),
            ),
            (
                "ws://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::ManualConnect),
            ),
            (
                "wss://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::ManualConnect),
            ),
            (
                "faketcp://127.0.0.1:1",
                ManualTransport::Tcp(TcpSocketPurpose::FakeTcp),
            ),
            (
                "udp://127.0.0.1:1",
                ManualTransport::Udp(UdpSessionMode::EasyTierMux),
            ),
            (
                "wg://127.0.0.1:1",
                ManualTransport::Udp(UdpSessionMode::Classified(UdpSessionProtocol::WireGuard)),
            ),
            (
                "quic://127.0.0.1:1",
                ManualTransport::Udp(UdpSessionMode::Classified(UdpSessionProtocol::Quic)),
            ),
            ("quic-hy2://127.0.0.1:11014", ManualTransport::External),
            ("ring://local", ManualTransport::ByteStream),
            ("unix:///tmp/easytier.sock", ManualTransport::ByteStream),
        ];

        for (url, expected) in cases {
            assert_eq!(
                ManualTransport::from_url(&url.parse().unwrap()).unwrap(),
                expected
            );
        }
        assert!(ManualTransport::from_url(&"http://127.0.0.1:1".parse().unwrap()).is_err());
        assert!(validate_manual_url(&"http://127.0.0.1:1".parse().unwrap()).is_ok());
    }

    #[tokio::test]
    async fn manual_endpoint_resolution_preserves_the_discovery_chain() {
        let endpoint = resolve_manual_endpoint(
            &ChainedEndpointResolver,
            "http://discovery.example".parse().unwrap(),
        )
        .await
        .unwrap();

        assert_eq!(endpoint.url.as_str(), "tcp://peer.example:12000");
        assert_eq!(endpoint.tunnel_prefixes, ["http", "txt"]);
    }

    #[tokio::test]
    async fn manual_endpoint_resolution_follows_plain_http_redirects() {
        // Mirrors a CDN domain alias: https://alias.example answers with a 308
        // whose Location is another plain https URL, e.g. during a domain
        // migration. The resolution loop must follow it to the final peer URL.
        let endpoint = resolve_manual_endpoint(
            &PlainRedirectChainResolver,
            "https://alias.example/".parse().unwrap(),
        )
        .await
        .unwrap();

        assert_eq!(endpoint.url.as_str(), "tcp://peer.example:12000");
        assert_eq!(endpoint.tunnel_prefixes, ["https", "https", "txt"]);
    }

    #[tokio::test]
    async fn manual_endpoint_resolution_rejects_cycles() {
        let error = resolve_manual_endpoint(
            &CyclingEndpointResolver,
            "http://discovery.example".parse().unwrap(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("cycle detected"));
    }

    #[tokio::test]
    async fn txt_discovery_does_not_require_address_records() {
        let resolver = StaticDnsResolver {
            ips: Vec::new(),
            queries: Mutex::new(Vec::new()),
        };
        let versions = resolve_reconnect_ip_versions(
            &"txt://discovery.example".parse().unwrap(),
            Duration::from_secs(1),
            SocketContext::default(),
            &resolver,
        )
        .await
        .unwrap();

        assert_eq!(versions, [IpVersion::Both]);
        assert!(resolver.queries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn external_byte_stream_does_not_require_address_records() {
        let resolver = StaticDnsResolver {
            ips: Vec::new(),
            queries: Mutex::new(Vec::new()),
        };
        let versions = resolve_reconnect_ip_versions(
            &"ring://local".parse().unwrap(),
            Duration::from_secs(1),
            SocketContext::default(),
            &resolver,
        )
        .await
        .unwrap();

        assert_eq!(versions, [IpVersion::Both]);
        assert!(resolver.queries.lock().unwrap().is_empty());
    }

    #[test]
    fn external_protocol_and_discovery_timeouts_are_explicit() {
        struct Protocol;

        #[async_trait]
        impl ClientProtocolUpgrader<()> for Protocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                scheme == "external"
            }

            fn connect_timeout(&self, scheme: &str) -> Option<Duration> {
                (scheme == "external").then_some(Duration::from_secs(20))
            }

            async fn upgrade_client(
                &self,
                _connected: ConnectedTransport<()>,
                _requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                unreachable!()
            }
        }

        let options = ManualConnectorOptions::default();
        assert_eq!(
            options.connect_timeout(&"external://127.0.0.1".parse().unwrap(), &Protocol),
            Duration::from_secs(20)
        );
        assert_eq!(
            options.connect_timeout(&"txt://example.com".parse().unwrap(), &Protocol),
            Duration::from_secs(20)
        );
        assert_eq!(
            options.connect_timeout(&"tcp://127.0.0.1".parse().unwrap(), &Protocol),
            Duration::from_secs(2)
        );
    }

    #[tokio::test]
    async fn literal_urls_bypass_dns_and_keep_port_and_family_filters() {
        let resolver = StaticDnsResolver {
            ips: Vec::new(),
            queries: Mutex::new(Vec::new()),
        };
        for (url, expected) in [
            ("tcp://192.168.10.2", "192.168.10.2:11010"),
            ("udp://0.0.0.0:12000", "0.0.0.0:12000"),
            ("ws://198.51.100.2:12000", "198.51.100.2:12000"),
            ("tcp://[2001:db8::1]", "[2001:db8::1]:11010"),
        ] {
            let url: Url = url.parse().unwrap();
            let expected: SocketAddr = expected.parse().unwrap();
            for ip_version in [IpVersion::Both, IpVersion::V4, IpVersion::V6] {
                let result = resolve_url_addrs(
                    &url,
                    11010,
                    SocketContext::default().with_ip_version(ip_version),
                    &resolver,
                )
                .await;
                if matches!(ip_version, IpVersion::Both)
                    || matches!(ip_version, IpVersion::V4) == expected.is_ipv4()
                {
                    assert_eq!(result.unwrap(), [expected]);
                } else {
                    assert!(matches!(
                        result.unwrap_err().downcast_ref::<TunnelError>(),
                        Some(TunnelError::NoDnsRecordFound(version)) if *version == ip_version
                    ));
                }
            }
        }
        assert!(resolver.queries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn resolver_receives_instance_socket_context_and_filters_family() {
        let resolver = StaticDnsResolver {
            ips: vec![IpAddr::from([127, 0, 0, 1]), Ipv6Addr::LOCALHOST.into()],
            queries: Mutex::new(Vec::new()),
        };
        let url: Url = "udp://example.com:12000".parse().unwrap();

        let addrs = resolve_url_addrs(
            &url,
            crate::connectivity::protocol::protocol_default_port("tcp").unwrap(),
            SocketContext::default()
                .with_ip_version(IpVersion::V6)
                .with_socket_mark(Some(7)),
            &resolver,
        )
        .await
        .unwrap();

        assert_eq!(addrs, vec!["[::1]:12000".parse().unwrap()]);
        assert_eq!(
            resolver.queries.lock().unwrap().as_slice(),
            &[DnsQuery::new(
                "example.com",
                SocketContext {
                    ip_version: IpVersion::V6,
                    socket_mark: Some(7),
                    netns: None,
                }
            )]
        );
    }

    #[tokio::test]
    async fn timeout_budget_reports_the_active_stage() {
        let error = with_timeout_budget(
            "connect",
            Instant::now(),
            Duration::from_millis(1),
            std::future::pending::<anyhow::Result<()>>(),
        )
        .await
        .unwrap_err();

        assert!(error.to_string().contains("connect timeout after"));
    }

    #[test]
    fn interrupted_reconnects_return_to_the_pending_set_unless_removed() {
        let state = ManualConnectorState::default();
        let retained: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        let deleted: Url = "udp://127.0.0.1:11010".parse().unwrap();
        state.reconnecting.insert(retained.clone());
        state.reconnecting.insert(deleted.clone());
        state.removed.insert(deleted.clone());

        restore_interrupted_connectors(&state);
        restore_interrupted_connectors(&state);

        assert!(state.connectors.contains(&retained));
        assert!(!state.connectors.contains(&deleted));
        assert!(state.reconnecting.is_empty());
        assert!(state.removed.is_empty());
    }

    #[test]
    fn reconnect_reservation_restores_connector_on_normal_drop() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());

        let reservation = reserve_pending_connector(&state, &url);
        assert!(!state.connectors.contains(&url));
        assert!(state.reconnecting.contains(&url));

        drop(reservation);

        assert_connector_is_pending(&state, &url);
    }

    #[tokio::test]
    async fn reconnect_reservation_restores_connector_after_attempt_panic() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());
        let reservation = reserve_pending_connector(&state, &url);

        let task = tokio::spawn(async move {
            let _reservation = reservation;
            panic!("reconnect attempt panic");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert_connector_is_pending(&state, &url);

        let retry_reservation = reserve_pending_connector(&state, &url);
        drop(retry_reservation);
        assert_connector_is_pending(&state, &url);
    }

    #[tokio::test]
    async fn reconnect_reservation_restores_connector_after_attempt_abort() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());
        let reservation = reserve_pending_connector(&state, &url);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();

        let task = tokio::spawn(async move {
            let _reservation = reservation;
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        started_rx.await.unwrap();
        task.abort();

        assert!(task.await.unwrap_err().is_cancelled());
        assert_connector_is_pending(&state, &url);

        let retry_reservation = reserve_pending_connector(&state, &url);
        drop(retry_reservation);
        assert_connector_is_pending(&state, &url);
    }

    #[test]
    fn reconnect_reservation_does_not_restore_removed_connector() {
        let state = Arc::new(ManualConnectorState::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        state.connectors.insert(url.clone());
        let reservation = reserve_pending_connector(&state, &url);
        state.removed.insert(url.clone());

        drop(reservation);

        assert!(!state.connectors.contains(&url));
        assert!(!state.reconnecting.contains(&url));
        assert!(!state.removed.contains(&url));
    }

    #[test]
    fn bootstrap_helpers_pause_while_network_connected_and_resume_on_disconnect() {
        let quic_hy2_helper: Url = "quic-hy2://198.51.100.10:11014?stealth=salamander"
            .parse()
            .unwrap();
        let permanent_peer: Url = "tcp://203.0.113.20:11010".parse().unwrap();
        validate_manual_url(&quic_hy2_helper).expect("quic-hy2 must be accepted as manual URL");

        let state = Arc::new(ManualConnectorState::default());
        state.connectors.insert(quic_hy2_helper.clone());
        state.bootstrap_helpers.insert(quic_hy2_helper.clone());
        state.connectors.insert(permanent_peer.clone());

        // Seed a future retry backoff on the helper to verify pausing clears stale backoff state.
        {
            let reservation = reserve_pending_connector(&state, &quic_hy2_helper);
            reservation.record_result(Err(anyhow::anyhow!("offline")), Duration::from_secs(30));
            drop(reservation);
        }
        assert!(
            state
                .state_lock
                .lock()
                .unwrap()
                .contains_key(&quic_hy2_helper)
        );

        // While the mesh has any live connection, the bootstrap helper is NOT scheduled for
        // reconnect (and its retry backoff is cleared), whereas permanent connectors still run.
        let scheduled_when_connected =
            take_dead_connectors_for_reconnect_with_pause(&state, true, |_| false);
        assert_eq!(
            scheduled_when_connected,
            BTreeSet::from([permanent_peer.clone()])
        );
        assert!(state.connectors.contains(&quic_hy2_helper));
        assert!(!state.reconnecting.contains(&quic_hy2_helper));
        assert!(
            !state
                .state_lock
                .lock()
                .unwrap()
                .contains_key(&quic_hy2_helper)
        );

        // Return permanent_peer from its reconnect reservation.
        finish_reconnect_attempt(&state, &permanent_peer);

        // Once the mesh loses its last live connection, the bootstrap helper immediately resumes!
        let scheduled_when_disconnected =
            take_dead_connectors_for_reconnect_with_pause(&state, false, |_| false);
        assert_eq!(
            scheduled_when_disconnected,
            BTreeSet::from([quic_hy2_helper.clone(), permanent_peer])
        );
        assert!(state.reconnecting.contains(&quic_hy2_helper));
    }

    #[tokio::test]
    async fn manual_tunnel_connector_tries_all_candidate_addrs_on_mixed_dns_response() {
        use std::pin::Pin;
        use std::task::{Context, Poll};
        use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

        use crate::socket::tcp::TcpConnectOptions;

        struct DummyTcp(DuplexStream, SocketAddr, SocketAddr);

        impl AsyncRead for DummyTcp {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.0).poll_read(cx, buf)
            }
        }
        impl AsyncWrite for DummyTcp {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Pin::new(&mut self.0).poll_write(cx, buf)
            }
            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.0).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.0).poll_shutdown(cx)
            }
        }
        impl crate::socket::tcp::VirtualTcpSocket for DummyTcp {
            fn local_addr(&self) -> std::io::Result<SocketAddr> {
                Ok(self.1)
            }
            fn peer_addr(&self) -> std::io::Result<SocketAddr> {
                Ok(self.2)
            }
        }

        struct DualStackFallbackHost {
            attempted: Mutex<Vec<SocketAddr>>,
            _server_stream: Mutex<Option<DuplexStream>>,
        }

        #[async_trait]
        impl VirtualTcpSocketFactory for DualStackFallbackHost {
            type Socket = DummyTcp;
            async fn connect_tcp(
                &self,
                options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                self.attempted.lock().unwrap().push(options.remote_addr);
                if options.remote_addr.is_ipv4() {
                    anyhow::bail!("simulated ipv4 unreachable");
                }
                let (client, server) = tokio::io::duplex(64);
                *self._server_stream.lock().unwrap() = Some(server);
                Ok(DummyTcp(
                    client,
                    "[::1]:40000".parse().unwrap(),
                    options.remote_addr,
                ))
            }
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for DualStackFallbackHost {
            type Socket = crate::host::testkit::TestUdpSocket;
            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                unreachable!()
            }
        }

        #[async_trait]
        impl ManualConnectorHost for DualStackFallbackHost {
            async fn local_addr_for_remote(
                &self,
                remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok(remote_addr)
            }
            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: Vec::new(),
                    interface_ipv6s: vec![Ipv6Addr::LOCALHOST],
                    public_ipv6: None,
                })
            }
        }

        struct PassThroughEndpointResolver;
        #[async_trait]
        impl ManualEndpointResolver for PassThroughEndpointResolver {
            async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url> {
                Ok(url.clone())
            }
        }

        struct OkProtocol;
        #[async_trait]
        impl ClientProtocolUpgrader<DummyTcp> for OkProtocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                scheme == "tcp"
            }
            fn connect_timeout(&self, _scheme: &str) -> Option<Duration> {
                Some(Duration::from_secs(2))
            }
            async fn upgrade_client(
                &self,
                connected: ConnectedTransport<DummyTcp>,
                requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                let ConnectedTransport::Tcp(sock) = connected else {
                    unreachable!();
                };
                Ok(crate::connectivity::protocol::raw::upgrade_connected_tcp(
                    sock,
                    requested_url,
                )?)
            }
        }

        let host = Arc::new(DualStackFallbackHost {
            attempted: Mutex::new(Vec::new()),
            _server_stream: Mutex::new(None),
        });
        let dns = Arc::new(StaticDnsResolver {
            ips: vec![
                IpAddr::V4(Ipv4Addr::new(192, 0, 2, 99)),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            ],
            queries: Mutex::new(Vec::new()),
        });
        let connector = ManualTunnelConnector::new(
            host.clone(),
            dns,
            Arc::new(PassThroughEndpointResolver),
            Arc::new(OkProtocol),
            ManualConnectorOptions::default(),
        );

        let tunnel = connector
            .connect("tcp://dual.example:11010".parse().unwrap(), IpVersion::Both)
            .await
            .unwrap();
        assert_eq!(
            tunnel.info().unwrap().resolved_remote_addr,
            Some("tcp://[::1]:11010".parse::<Url>().unwrap().into())
        );
        let attempted = host.attempted.lock().unwrap().clone();
        assert_eq!(
            attempted,
            vec![
                "192.0.2.99:11010".parse::<SocketAddr>().unwrap(),
                "[::1]:11010".parse::<SocketAddr>().unwrap()
            ]
        );
    }

    #[tokio::test]
    async fn manual_classified_udp_races_upgrade_past_unreachable_bind_addr() {
        use crate::{
            config::peers::PeerRuntimeSnapshot,
            host::{
                packet::host_packet_channel,
                testkit::{TestDns, TestTcpSocket, TestUdpSocket},
            },
            peers::peer_manager::PortablePeerManagerConfig,
            socket::{tcp::TcpConnectOptions, udp::UdpSessionSocket as _},
            tunnel::{ring::create_ring_tunnel_pair, wrapper::TunnelWrapper},
        };

        struct RaceManualHost;

        #[async_trait]
        impl VirtualTcpSocketFactory for RaceManualHost {
            type Socket = TestTcpSocket;

            async fn connect_tcp(
                &self,
                _options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                anyhow::bail!("unexpected tcp connect in classified UDP test")
            }
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for RaceManualHost {
            type Socket = TestUdpSocket;

            async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
                let local_addr = options
                    .local_addr
                    .unwrap_or_else(|| "0.0.0.0:0".parse().unwrap());
                let ip = local_addr.ip();
                if ip == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)) {
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                let port = if local_addr.port() == 0 {
                    40000
                } else {
                    local_addr.port()
                };
                Ok(Arc::new(TestUdpSocket(SocketAddr::new(ip, port))))
            }
        }

        #[async_trait]
        impl ManualConnectorHost for RaceManualHost {
            async fn local_addr_for_remote(
                &self,
                remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok(remote_addr)
            }

            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: vec![
                        Ipv4Addr::new(192, 0, 2, 10),
                        Ipv4Addr::new(192, 0, 2, 20),
                    ],
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                })
            }
        }

        struct PassThroughResolver;

        #[async_trait]
        impl ManualEndpointResolver for PassThroughResolver {
            async fn resolve_endpoint(&self, url: &Url) -> anyhow::Result<Url> {
                Ok(url.clone())
            }
        }

        struct RaceManualProtocol {
            remote_pm: Arc<PeerManagerCore>,
        }

        #[async_trait]
        impl ClientProtocolUpgrader<TestTcpSocket> for RaceManualProtocol {
            fn supports_scheme(&self, scheme: &str) -> bool {
                matches!(scheme, "quic" | "wg")
            }

            fn connect_timeout(&self, _scheme: &str) -> Option<Duration> {
                Some(Duration::from_millis(500))
            }

            async fn upgrade_client(
                &self,
                connected: ConnectedTransport<TestTcpSocket>,
                requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                let ConnectedTransport::Udp(udp) = connected else {
                    anyhow::bail!("expected UDP transport");
                };
                let local_addr = udp.session().local_addr()?;
                if local_addr.ip() == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)) {
                    std::future::pending::<anyhow::Result<Box<dyn Tunnel>>>().await
                } else if local_addr.ip() == IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20)) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let (c_ring, s_ring) = create_ring_tunnel_pair();
                    let (c_r, c_w) = c_ring.split();
                    let (s_r, s_w) = s_ring.split();
                    let scheme = requested_url.scheme().to_owned();
                    let local_url: Url = format!("{scheme}://{local_addr}").parse().unwrap();
                    let c_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
                        c_r,
                        c_w,
                        Some(TunnelInfo {
                            tunnel_type: scheme.clone(),
                            local_addr: Some(local_url.clone().into()),
                            remote_addr: Some(requested_url.clone().into()),
                            resolved_remote_addr: Some(requested_url.clone().into()),
                        }),
                    ));
                    let s_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
                        s_r,
                        s_w,
                        Some(TunnelInfo {
                            tunnel_type: scheme,
                            local_addr: Some(requested_url.into()),
                            remote_addr: Some(local_url.clone().into()),
                            resolved_remote_addr: Some(local_url.into()),
                        }),
                    ));
                    let remote_pm = self.remote_pm.clone();
                    tokio::spawn(async move {
                        let _ = remote_pm.add_tunnel_as_server(s_tun).await;
                    });
                    Ok(c_tun)
                } else {
                    anyhow::bail!("unexpected bind addr {local_addr}")
                }
            }
        }

        let mut runtime = PeerRuntimeSnapshot::default().runtime;
        runtime.core.peer_policy.encryption_required = false;
        let cfg = PortablePeerManagerConfig::new(runtime);
        let (l_tx, _l_rx) = host_packet_channel();
        let local_pm = Arc::new(PeerManagerCore::new_portable_for_test(cfg.clone(), l_tx).unwrap());
        local_pm.run().await.unwrap();
        let (r_tx, _r_rx) = host_packet_channel();
        let remote_pm = Arc::new(PeerManagerCore::new_portable_for_test(cfg, r_tx).unwrap());
        remote_pm.run().await.unwrap();

        let manager = ManualConnectorManager::new(
            local_pm.clone(),
            Arc::new(RaceManualHost),
            Arc::new(TestDns),
            Arc::new(PassThroughResolver),
            Arc::new(RaceManualProtocol {
                remote_pm: remote_pm.clone(),
            }),
            Arc::new(RingTunnelRegistry::default()),
            ManualConnectorOptions {
                bind_device: true,
                allow_interface_bind: true,
                connect_timeout: Duration::from_millis(500),
                ..ManualConnectorOptions::default()
            },
            Arc::new(()),
        );

        let remote_peer_id = remote_pm.my_peer_id();
        for trial in 0..20usize {
            let url: Url = if trial % 2 == 0 {
                "quic://198.51.100.1:11012"
            } else {
                "wg://198.51.100.1:11011"
            }
            .parse()
            .unwrap();
            reconnect_with_ip_version(
                manager.data.clone(),
                url.clone(),
                IpVersion::V4,
                Instant::now(),
                Duration::from_millis(500),
            )
            .await
            .unwrap_or_else(|err| panic!("manual trial {trial} ({url}) failed: {err:#}"));
            assert!(
                local_pm.has_directly_connected_conn(remote_peer_id),
                "trial {trial} must admit direct connection"
            );
            let _ = local_pm.get_peer_map().close_peer(remote_peer_id).await;
            let _ = remote_pm
                .get_peer_map()
                .close_peer(local_pm.my_peer_id())
                .await;
        }

        local_pm.clear_resources().await;
        remote_pm.clear_resources().await;
    }

    #[test]
    fn stealth_schemes_use_10s_connect_timeout_even_when_external() {
        struct NoStealthTimeoutProtocol;

        #[async_trait]
        impl ClientProtocolUpgrader<()> for NoStealthTimeoutProtocol {
            fn supports_scheme(&self, _scheme: &str) -> bool {
                false
            }

            async fn upgrade_client(
                &self,
                _connected: ConnectedTransport<()>,
                _requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                unreachable!()
            }
        }

        let options = ManualConnectorOptions::default();
        assert_eq!(
            options.connect_timeout(
                &"quic-hy2://198.51.100.10:11014".parse().unwrap(),
                &NoStealthTimeoutProtocol
            ),
            Duration::from_secs(10)
        );
        assert_eq!(
            options.connect_timeout(
                &"tls-stealth://198.51.100.10:11014".parse().unwrap(),
                &NoStealthTimeoutProtocol
            ),
            Duration::from_secs(10)
        );
        assert_eq!(
            options.connect_timeout(
                &"tcp://198.51.100.10:11010".parse().unwrap(),
                &NoStealthTimeoutProtocol
            ),
            Duration::from_secs(2)
        );
    }

    #[tokio::test]
    async fn manual_external_tunnel_filters_managed_ipv6_preserves_sni_and_delegates_flush_notifier()
     {
        use crate::{
            config::{IpPrefix, peers::PeerRuntimeSnapshot},
            host::{
                packet::host_packet_channel,
                testkit::{TestTcpSocket, TestUdpSocket},
            },
            peers::peer_manager::PortablePeerManagerConfig,
            socket::tcp::TcpConnectOptions,
            tunnel::{ring::create_ring_tunnel_pair, wrapper::TunnelWrapper},
        };

        struct CaptureExternalHost {
            urls: Mutex<Vec<Url>>,
        }

        #[async_trait]
        impl VirtualTcpSocketFactory for CaptureExternalHost {
            type Socket = TestTcpSocket;

            async fn connect_tcp(
                &self,
                _options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                unreachable!()
            }
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for CaptureExternalHost {
            type Socket = TestUdpSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                unreachable!()
            }
        }

        #[async_trait]
        impl ManualConnectorHost for CaptureExternalHost {
            async fn local_addr_for_remote(
                &self,
                remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok(remote_addr)
            }

            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: Vec::new(),
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                })
            }

            fn supports_external_tunnel(&self, scheme: &str) -> bool {
                scheme == "quic-hy2"
            }

            async fn connect_external_tunnel(
                &self,
                url: &Url,
            ) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
                self.urls.lock().unwrap().push(url.clone());
                anyhow::bail!("captured external url")
            }
        }

        struct PassThroughProtocol;

        #[async_trait]
        impl ClientProtocolUpgrader<TestTcpSocket> for PassThroughProtocol {
            fn supports_scheme(&self, _scheme: &str) -> bool {
                false
            }

            async fn upgrade_client(
                &self,
                _connected: ConnectedTransport<TestTcpSocket>,
                _requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                unreachable!()
            }
        }

        let mut runtime = PeerRuntimeSnapshot::default().runtime;
        runtime.core.routes.ipv6 =
            Some(IpPrefix::new("2001:db8:aaaa::1".parse().unwrap(), 64).unwrap());
        let (l_tx, _l_rx) = host_packet_channel();
        let local_pm = Arc::new(
            PeerManagerCore::new_portable_for_test(PortablePeerManagerConfig::new(runtime), l_tx)
                .unwrap(),
        );
        let host = Arc::new(CaptureExternalHost {
            urls: Mutex::new(Vec::new()),
        });
        let dns = Arc::new(StaticDnsResolver {
            ips: vec![
                "2001:db8:aaaa::1".parse().unwrap(),
                "198.51.100.77".parse().unwrap(),
            ],
            queries: Mutex::new(Vec::new()),
        });
        let manager = ManualConnectorManager::new(
            local_pm.clone(),
            host.clone(),
            dns,
            Arc::new(CyclingEndpointResolver),
            Arc::new(PassThroughProtocol),
            Arc::new(RingTunnelRegistry::default()),
            ManualConnectorOptions::default(),
            Arc::new(()),
        );

        let _ = reconnect_with_ip_version(
            manager.data.clone(),
            "quic-hy2://edge.example.com:11014".parse().unwrap(),
            IpVersion::Both,
            Instant::now(),
            Duration::from_secs(10),
        )
        .await;

        let captured = host.urls.lock().unwrap().clone();
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0].as_str(),
            "quic-hy2://198.51.100.77:11014?sni=edge.example.com"
        );

        // Verify ResolvedManualTunnel delegates control_flush_notifier().
        let (c_ring, _s_ring) = create_ring_tunnel_pair();
        let (c_r, c_w) = c_ring.split();
        let notify = Arc::new(tokio::sync::Notify::new());
        let wrapped = apply_resolved_endpoint_info(
            Box::new(TunnelWrapper::new(c_r, c_w, None).with_flush_notifier(notify.clone())),
            "txt://discovery.example".parse().unwrap(),
            vec!["txt".to_owned()],
        );
        assert!(Arc::ptr_eq(
            &wrapped.control_flush_notifier().unwrap(),
            &notify
        ));

        local_pm.clear_resources().await;
    }

    #[tokio::test]
    async fn manual_external_domain_tunnel_registers_requested_url_alive_and_does_not_redial() {
        use crate::{
            config::peers::PeerRuntimeSnapshot,
            host::{
                packet::host_packet_channel,
                testkit::{TestTcpSocket, TestUdpSocket},
            },
            peers::peer_manager::PortablePeerManagerConfig,
            socket::tcp::TcpConnectOptions,
            tunnel::{DatagramBypassSink, ring::create_ring_tunnel_pair, wrapper::TunnelWrapper},
        };

        struct ExternalDomainHost {
            remote_pm: Arc<PeerManagerCore>,
            urls: Mutex<Vec<Url>>,
        }

        #[async_trait]
        impl VirtualTcpSocketFactory for ExternalDomainHost {
            type Socket = TestTcpSocket;

            async fn connect_tcp(
                &self,
                _options: TcpConnectOptions,
            ) -> anyhow::Result<Self::Socket> {
                unreachable!()
            }
        }

        #[async_trait]
        impl VirtualUdpSocketFactory for ExternalDomainHost {
            type Socket = TestUdpSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                unreachable!()
            }
        }

        #[async_trait]
        impl ManualConnectorHost for ExternalDomainHost {
            async fn local_addr_for_remote(
                &self,
                remote_addr: SocketAddr,
                _context: SocketContext,
            ) -> anyhow::Result<SocketAddr> {
                Ok(remote_addr)
            }

            async fn interface_addrs(&self) -> anyhow::Result<ManualInterfaceAddrs> {
                Ok(ManualInterfaceAddrs {
                    interface_ipv4s: Vec::new(),
                    interface_ipv6s: Vec::new(),
                    public_ipv6: None,
                })
            }

            fn supports_external_tunnel(&self, scheme: &str) -> bool {
                scheme == "quic-hy2"
            }

            async fn connect_external_tunnel(
                &self,
                url: &Url,
            ) -> anyhow::Result<Option<Box<dyn Tunnel>>> {
                self.urls.lock().unwrap().push(url.clone());
                let (c_ring, s_ring) = create_ring_tunnel_pair();
                let (c_r, c_w) = c_ring.split();
                let (s_r, s_w) = s_ring.split();
                let (bypass_ring, _bypass_peer) = create_ring_tunnel_pair();
                let (_bypass_r, bypass_w) = bypass_ring.split();
                let local_url: Url = "quic-hy2://198.51.100.1:45000".parse().unwrap();
                let resolved_remote_url: Url = "quic-hy2://198.51.100.77:11014".parse().unwrap();
                let flush_notifier = Arc::new(tokio::sync::Notify::new());
                let c_tun: Box<dyn Tunnel> = Box::new(
                    TunnelWrapper::new(
                        c_r,
                        c_w,
                        Some(TunnelInfo {
                            tunnel_type: "quic-hy2".to_owned(),
                            local_addr: Some(local_url.clone().into()),
                            remote_addr: Some(url.clone().into()),
                            resolved_remote_addr: Some(resolved_remote_url.into()),
                        }),
                    )
                    .with_flush_notifier(flush_notifier)
                    .with_bypass_sink(DatagramBypassSink {
                        sink: bypass_w,
                        can_bypass: Arc::new(|_| false),
                    }),
                );
                let s_tun: Box<dyn Tunnel> = Box::new(TunnelWrapper::new(
                    s_r,
                    s_w,
                    Some(TunnelInfo {
                        tunnel_type: "quic-hy2".to_owned(),
                        local_addr: Some(
                            "quic-hy2://198.51.100.77:11014"
                                .parse::<Url>()
                                .unwrap()
                                .into(),
                        ),
                        remote_addr: Some(local_url.clone().into()),
                        resolved_remote_addr: Some(local_url.into()),
                    }),
                ));
                let remote_pm = self.remote_pm.clone();
                tokio::spawn(async move {
                    let _ = remote_pm.add_tunnel_as_server(s_tun).await;
                });
                Ok(Some(c_tun))
            }
        }

        struct PassThroughProtocol;

        #[async_trait]
        impl ClientProtocolUpgrader<TestTcpSocket> for PassThroughProtocol {
            fn supports_scheme(&self, _scheme: &str) -> bool {
                false
            }

            async fn upgrade_client(
                &self,
                _connected: ConnectedTransport<TestTcpSocket>,
                _requested_url: Url,
            ) -> anyhow::Result<Box<dyn Tunnel>> {
                unreachable!()
            }
        }

        let mut runtime = PeerRuntimeSnapshot::default().runtime;
        runtime.core.peer_policy.encryption_required = false;
        let cfg = PortablePeerManagerConfig::new(runtime);
        let (l_tx, _l_rx) = host_packet_channel();
        let local_pm = Arc::new(PeerManagerCore::new_portable_for_test(cfg.clone(), l_tx).unwrap());
        local_pm.run().await.unwrap();
        let (r_tx, _r_rx) = host_packet_channel();
        let remote_pm = Arc::new(PeerManagerCore::new_portable_for_test(cfg, r_tx).unwrap());
        remote_pm.run().await.unwrap();

        let host = Arc::new(ExternalDomainHost {
            remote_pm: remote_pm.clone(),
            urls: Mutex::new(Vec::new()),
        });
        let dns = Arc::new(StaticDnsResolver {
            ips: vec!["198.51.100.77".parse().unwrap()],
            queries: Mutex::new(Vec::new()),
        });
        let manager = ManualConnectorManager::new(
            local_pm.clone(),
            host.clone(),
            dns,
            Arc::new(CyclingEndpointResolver),
            Arc::new(PassThroughProtocol),
            Arc::new(RingTunnelRegistry::default()),
            ManualConnectorOptions::default(),
            Arc::new(()),
        );

        let requested_url: Url = "quic-hy2://lxb.example.com:11014".parse().unwrap();
        for (idx, (case_url, expected_dial_url)) in [
            (
                requested_url.clone(),
                "quic-hy2://198.51.100.77:11014?sni=lxb.example.com",
            ),
            (
                "quic-hy2://lxb.example.com".parse().unwrap(),
                "quic-hy2://198.51.100.77:11014?sni=lxb.example.com",
            ),
            (
                "quic-hy2://lxb.example.com:11014?stealth=salamander"
                    .parse()
                    .unwrap(),
                "quic-hy2://198.51.100.77:11014?stealth=salamander&sni=lxb.example.com",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            manager.clear_connectors();
            host.urls.lock().unwrap().clear();
            manager.add_connector(case_url.clone()).unwrap();

            let due =
                take_dead_connectors_for_reconnect_with_pause(&manager.data.state, false, |url| {
                    client_url_is_alive(&local_pm, url)
                });
            assert_eq!(due, BTreeSet::from([case_url.clone()]), "case {idx}");

            let reservation =
                ReconnectReservation::new(manager.data.state.clone(), case_url.clone());
            let res = reconnect(manager.data.clone(), case_url.clone()).await;
            assert!(
                res.is_ok(),
                "case {idx} external domain manual reconnect failed: {res:?}"
            );
            reservation.record_result(res, manager.data.options.reconnect_interval);
            drop(reservation);

            let captured = host.urls.lock().unwrap().clone();
            assert_eq!(captured.len(), 1, "case {idx}");
            assert_eq!(captured[0].as_str(), expected_dial_url, "case {idx}");
            assert!(
                local_pm.get_peer_map().is_client_url_alive(&case_url),
                "case {idx}: requested domain URL must remain tracked alive in PeerMap::alive_client_urls"
            );
            assert!(
                take_dead_connectors_for_reconnect_with_pause(&manager.data.state, true, |url| {
                    client_url_is_alive(&local_pm, url)
                })
                .is_empty(),
                "case {idx}: connected domain external manual connector must not redial on subsequent ticks"
            );
            assert_eq!(
                manager.list_connectors(),
                vec![ManualConnectorSnapshot {
                    url: case_url.clone(),
                    status: ManualConnectorStatus::Connected,
                }],
                "case {idx}"
            );

            let peer_conns = local_pm
                .get_peer_map()
                .list_peer_conns(remote_pm.my_peer_id())
                .await
                .unwrap();
            assert_eq!(peer_conns.len(), 1, "case {idx}");
            let tunnel_info = peer_conns[0].tunnel.as_ref().unwrap();
            assert_eq!(tunnel_info.tunnel_type, "quic-hy2", "case {idx}");
            assert_eq!(
                tunnel_info.remote_addr,
                Some(case_url.clone().into()),
                "case {idx}"
            );
            assert_eq!(
                tunnel_info.resolved_remote_addr,
                Some(
                    "quic-hy2://198.51.100.77:11014"
                        .parse::<Url>()
                        .unwrap()
                        .into()
                ),
                "case {idx}"
            );

            // Closing the connection must clear alive_client_urls and allow exactly one reconnect.
            let conn_id: crate::peers::conn::peer_conn::PeerConnId =
                peer_conns[0].conn_id.parse().unwrap();
            local_pm
                .get_peer_map()
                .close_peer_conn(remote_pm.my_peer_id(), &conn_id)
                .await
                .unwrap();
            let _ = remote_pm
                .get_peer_map()
                .close_peer(local_pm.my_peer_id())
                .await;
            crate::foundation::time::timeout(Duration::from_secs(2), async {
                while local_pm.get_peer_map().is_client_url_alive(&case_url) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("closing manual external peer conn must clear alive_client_urls");
            let due_after_close =
                take_dead_connectors_for_reconnect_with_pause(&manager.data.state, false, |url| {
                    client_url_is_alive(&local_pm, url)
                });
            assert_eq!(due_after_close, BTreeSet::from([case_url.clone()]));

            // Execute the second reconnect and verify clean recovery with no third dial.
            let reservation2 =
                ReconnectReservation::new(manager.data.state.clone(), case_url.clone());
            let res2 = reconnect(manager.data.clone(), case_url.clone()).await;
            assert!(
                res2.is_ok(),
                "case {idx} second manual reconnect after close failed: {res2:?}"
            );
            reservation2.record_result(res2, manager.data.options.reconnect_interval);
            drop(reservation2);

            assert_eq!(host.urls.lock().unwrap().len(), 2, "case {idx}");
            assert!(
                local_pm.get_peer_map().is_client_url_alive(&case_url),
                "case {idx}: URL must become alive again after second reconnect"
            );
            assert!(
                take_dead_connectors_for_reconnect_with_pause(&manager.data.state, true, |url| {
                    client_url_is_alive(&local_pm, url)
                })
                .is_empty(),
                "case {idx}: no third dial after recovery"
            );
            let conns_after_recovery = local_pm
                .get_peer_map()
                .list_peer_conns(remote_pm.my_peer_id())
                .await
                .unwrap();
            assert_eq!(conns_after_recovery.len(), 1, "case {idx}");

            // Clean up recovered connection before next table iteration.
            let recovered_id: crate::peers::conn::peer_conn::PeerConnId =
                conns_after_recovery[0].conn_id.parse().unwrap();
            local_pm
                .get_peer_map()
                .close_peer_conn(remote_pm.my_peer_id(), &recovered_id)
                .await
                .unwrap();
            let _ = remote_pm
                .get_peer_map()
                .close_peer(local_pm.my_peer_id())
                .await;
            crate::foundation::time::timeout(Duration::from_secs(2), async {
                while local_pm.get_peer_map().is_client_url_alive(&case_url) {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("cleanup of recovered connection must clear alive_client_urls");
        }

        // Verify direct external wrapping (empty tunnel_prefixes) preserves bypass sink & notifier.
        let (c_ring, _s_ring) = create_ring_tunnel_pair();
        let (c_r, c_w) = c_ring.split();
        let (b_ring, _b_peer) = create_ring_tunnel_pair();
        let (_b_r, b_w) = b_ring.split();
        let notify = Arc::new(tokio::sync::Notify::new());
        let wrapped = apply_resolved_endpoint_info(
            Box::new(
                TunnelWrapper::new(
                    c_r,
                    c_w,
                    Some(TunnelInfo {
                        tunnel_type: "quic-hy2".to_owned(),
                        local_addr: None,
                        remote_addr: Some(
                            "quic-hy2://198.51.100.77:11014?sni=lxb.example.com"
                                .parse::<Url>()
                                .unwrap()
                                .into(),
                        ),
                        resolved_remote_addr: Some(
                            "quic-hy2://198.51.100.77:11014"
                                .parse::<Url>()
                                .unwrap()
                                .into(),
                        ),
                    }),
                )
                .with_flush_notifier(notify.clone())
                .with_bypass_sink(DatagramBypassSink {
                    sink: b_w,
                    can_bypass: Arc::new(|_| true),
                }),
            ),
            requested_url.clone(),
            Vec::new(),
        );
        let wrapped_info = wrapped.info().unwrap();
        assert_eq!(wrapped_info.tunnel_type, "quic-hy2");
        assert_eq!(wrapped_info.remote_addr, Some(requested_url.into()));
        assert!(Arc::ptr_eq(
            &wrapped.control_flush_notifier().unwrap(),
            &notify
        ));
        assert!(wrapped.datagram_bypass_sink().is_some());

        local_pm.clear_resources().await;
        remote_pm.clear_resources().await;
    }
}
