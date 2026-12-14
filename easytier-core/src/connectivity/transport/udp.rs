use std::{net::SocketAddr, sync::Arc};

use futures::stream::FuturesUnordered;

use crate::socket::{
    IpVersion,
    udp::{
        UdpBindOptions, UdpSession, UdpSessionLayer, UdpSessionProtocol, VirtualUdpSocketFactory,
    },
};

use super::first_success;

pub struct ConnectedUdpSession {
    session: UdpSession,
    keep_alive: Box<dyn Send + Sync>,
}

impl ConnectedUdpSession {
    pub fn new<T>(session: UdpSession, keep_alive: T) -> Self
    where
        T: Send + Sync + 'static,
    {
        Self {
            session,
            keep_alive: Box::new(keep_alive),
        }
    }

    pub fn session(&self) -> &UdpSession {
        &self.session
    }

    pub fn into_parts(self) -> (UdpSession, Box<dyn Send + Sync>) {
        (self.session, self.keep_alive)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UdpSessionMode {
    EasyTierMux,
    Classified(UdpSessionProtocol),
}

pub(super) fn udp_bind_candidates(
    remote_addr: SocketAddr,
    bind_addrs: Vec<SocketAddr>,
    default_bind: UdpBindOptions,
) -> Vec<UdpBindOptions> {
    let ip_version = if remote_addr.is_ipv4() {
        IpVersion::V4
    } else {
        IpVersion::V6
    };
    let default_bind = default_bind.with_ip_version(ip_version);
    if bind_addrs.is_empty() {
        let local_addr = if remote_addr.is_ipv4() {
            "0.0.0.0:0".parse().expect("static IPv4 bind address")
        } else {
            "[::]:0".parse().expect("static IPv6 bind address")
        };
        vec![
            default_bind
                .with_local_addr(Some(local_addr))
                .with_only_v6(true),
        ]
    } else {
        bind_addrs
            .into_iter()
            .map(|bind_addr| {
                default_bind
                    .clone()
                    .with_local_addr(Some(bind_addr))
                    .with_only_v6(true)
            })
            .collect()
    }
}

pub async fn connect_udp<H>(
    host: Arc<H>,
    remote_addr: SocketAddr,
    bind_addrs: Vec<SocketAddr>,
    default_bind: UdpBindOptions,
    mode: UdpSessionMode,
) -> anyhow::Result<ConnectedUdpSession>
where
    H: VirtualUdpSocketFactory,
{
    let futures = FuturesUnordered::new();
    for bind in udp_bind_candidates(remote_addr, bind_addrs, default_bind) {
        futures.push(bind_and_connect(host.clone(), bind, remote_addr, mode));
    }
    first_success(futures).await
}

pub(super) async fn bind_and_connect<H>(
    host: Arc<H>,
    bind: UdpBindOptions,
    remote_addr: SocketAddr,
    mode: UdpSessionMode,
) -> anyhow::Result<ConnectedUdpSession>
where
    H: VirtualUdpSocketFactory,
{
    let socket = host.bind_udp(bind).await?;
    let tier = host.memory_tier();
    let layer = Arc::new(UdpSessionLayer::new_with_options_and_tier(
        socket,
        host,
        crate::socket::udp::UdpSessionLayerOptions::default(),
        tier,
    ));
    let session = match mode {
        UdpSessionMode::EasyTierMux => layer.connect(remote_addr).await?,
        UdpSessionMode::Classified(protocol) => {
            layer.open_classified_session(protocol, remote_addr)?
        }
    };
    Ok(ConnectedUdpSession::new(session, layer))
}
