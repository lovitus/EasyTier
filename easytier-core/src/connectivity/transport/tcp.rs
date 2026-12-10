use std::{net::SocketAddr, sync::Arc};

use futures::stream::FuturesUnordered;

use crate::socket::{
    IpVersion,
    tcp::{TcpBindOptions, TcpConnectOptions, TcpSocketPurpose, VirtualTcpSocketFactory},
};

use super::first_success;

pub(super) fn tcp_bind_candidates(
    remote_addr: SocketAddr,
    bind_addrs: Vec<SocketAddr>,
    default_bind: TcpBindOptions,
) -> Vec<TcpBindOptions> {
    let ip_version = if remote_addr.is_ipv4() {
        IpVersion::V4
    } else {
        IpVersion::V6
    };
    let default_bind = default_bind.with_ip_version(ip_version);
    if bind_addrs.is_empty() {
        vec![default_bind]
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

pub(super) async fn bind_and_connect_tcp<H>(
    host: Arc<H>,
    remote_addr: SocketAddr,
    bind: TcpBindOptions,
    purpose: TcpSocketPurpose,
) -> anyhow::Result<H::Socket>
where
    H: VirtualTcpSocketFactory,
{
    host.connect_tcp(
        TcpConnectOptions::direct_connect(remote_addr)
            .with_purpose(purpose)
            .with_bind(bind),
    )
    .await
}

pub async fn connect_tcp<H>(
    host: Arc<H>,
    remote_addr: SocketAddr,
    bind_addrs: Vec<SocketAddr>,
    default_bind: TcpBindOptions,
    purpose: TcpSocketPurpose,
) -> anyhow::Result<H::Socket>
where
    H: VirtualTcpSocketFactory,
{
    let futures = FuturesUnordered::new();
    for bind in tcp_bind_candidates(remote_addr, bind_addrs, default_bind) {
        futures.push(bind_and_connect_tcp(
            host.clone(),
            remote_addr,
            bind,
            purpose,
        ));
    }
    first_success(futures).await
}
