use std::{net::SocketAddr, sync::Arc};

use crate::{
    connectivity::transport::ConnectedUdpSession,
    socket::udp::{UdpSessionLayer, UdpSessionLayerOptions, VirtualUdpSocketFactory},
};

use super::DirectConnectorHost;

pub(super) async fn connect_with_socket<H>(
    host: Arc<H>,
    socket: Arc<<H as VirtualUdpSocketFactory>::Socket>,
    remote_addr: SocketAddr,
) -> anyhow::Result<ConnectedUdpSession>
where
    H: DirectConnectorHost,
{
    let tier = host.memory_tier();
    let layer = Arc::new(UdpSessionLayer::new_with_options_and_tier(
        socket,
        host,
        UdpSessionLayerOptions::default(),
        tier,
    ));
    let session = layer.connect(remote_addr).await?;
    Ok(ConnectedUdpSession::new(session, layer))
}
