use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use tokio::task::JoinSet;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Mutex, mpsc},
};

use crate::packet::{PAYLOAD_OFFSET_FOR_NIC_PACKET, ZCPacket};

use super::{
    DATAPLANE_CHANNEL_CAP, default_low_memory_smoltcp, smoltcp_max_tcp_sockets,
    smoltcp_tcp_buffer_size,
    tokio_smoltcp::{BufferSize, Net, NetConfig, TcpListener, channel_device},
};
use crate::gateway::proxy::traits::TcpProxyStream;

pub const DEFAULT_SMOLTCP_MTU: usize = 1380;
pub const MIN_SMOLTCP_MTU: usize = 1280;
pub const MAX_SMOLTCP_MTU: usize = 1500;

pub const fn clamp_smoltcp_mtu(mtu: usize) -> usize {
    if mtu < MIN_SMOLTCP_MTU {
        MIN_SMOLTCP_MTU
    } else if mtu > MAX_SMOLTCP_MTU {
        MAX_SMOLTCP_MTU
    } else {
        mtu
    }
}

pub struct SmolTcpStack {
    ingress_tx: mpsc::Sender<ZCPacket>,
    local_port: u16,
    mtu: usize,
    output_rx: Mutex<Option<mpsc::Receiver<bytes::BytesMut>>>,
    listener: Mutex<TcpListener>,
    _net: Net,
    tasks: Arc<std::sync::Mutex<JoinSet<()>>>,
}

impl SmolTcpStack {
    #[allow(dead_code)]
    pub async fn new(local_ip: Ipv4Addr, local_port: u16) -> anyhow::Result<Arc<Self>> {
        Self::new_with_low_memory(local_ip, local_port, default_low_memory_smoltcp()).await
    }

    pub async fn new_with_low_memory(
        local_ip: Ipv4Addr,
        local_port: u16,
        low_memory: bool,
    ) -> anyhow::Result<Arc<Self>> {
        Self::new_with_mtu_and_low_memory(local_ip, local_port, DEFAULT_SMOLTCP_MTU, low_memory)
            .await
    }

    #[allow(dead_code)]
    pub async fn new_with_mtu(
        local_ip: Ipv4Addr,
        local_port: u16,
        mtu: usize,
    ) -> anyhow::Result<Arc<Self>> {
        Self::new_with_mtu_and_low_memory(local_ip, local_port, mtu, default_low_memory_smoltcp())
            .await
    }

    pub async fn new_with_mtu_and_low_memory(
        local_ip: Ipv4Addr,
        local_port: u16,
        mtu: usize,
        low_memory: bool,
    ) -> anyhow::Result<Arc<Self>> {
        let mtu = clamp_smoltcp_mtu(mtu);
        let tasks = Arc::new(std::sync::Mutex::new(JoinSet::new()));
        let mut cap = smoltcp::phy::DeviceCapabilities::default();
        cap.max_transmission_unit = mtu;
        cap.medium = smoltcp::phy::Medium::Ip;
        let channel_cap = DATAPLANE_CHANNEL_CAP;
        let (dev, stack_sink, stack_stream) =
            channel_device::ChannelDevice::new_with_capacity(cap, channel_cap);

        let (ingress_tx, mut ingress_rx) = mpsc::channel::<ZCPacket>(channel_cap);
        tasks.lock().unwrap().spawn(async move {
            let mut batch = Vec::with_capacity(64);
            while ingress_rx.recv_many(&mut batch, 64).await > 0 {
                for packet in batch.drain(..) {
                    tracing::trace!(
                        target: "easytier_core::gateway::stack",
                        ?packet,
                        "receive from peer send to smoltcp packet"
                    );
                    if let Err(err) = stack_sink.send(Ok(packet.payload_bytes())).await {
                        tracing::error!(
                            target: "easytier_core::gateway::stack",
                            ?err,
                            "send to smoltcp stack failed"
                        );
                    }
                }
            }
            tracing::error!(
                target: "easytier_core::gateway::stack",
                "smoltcp stack sink exited"
            );
        });

        let tcp_buf_size = smoltcp_tcp_buffer_size(low_memory);
        let interface_config = smoltcp::iface::Config::new(smoltcp::wire::HardwareAddress::Ip);
        let net = Net::new(
            dev,
            NetConfig::new(
                interface_config,
                format!("{local_ip}/24").parse().unwrap(),
                vec![format!("{local_ip}").parse().unwrap()],
                Some(BufferSize {
                    tcp_rx_size: tcp_buf_size,
                    tcp_tx_size: tcp_buf_size,
                    max_tcp_sockets: smoltcp_max_tcp_sockets(low_memory),
                    ..Default::default()
                }),
            )
            .with_tx_headroom(PAYLOAD_OFFSET_FOR_NIC_PACKET),
        );
        net.set_any_ip(true);
        let listener = net
            .tcp_bind(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), local_port))
            .await
            .map_err(|error| anyhow::anyhow!("bind smoltcp listener failed: {error}"))?;

        Ok(Arc::new(Self {
            ingress_tx,
            local_port,
            mtu,
            output_rx: Mutex::new(Some(stack_stream)),
            listener: Mutex::new(listener),
            _net: net,
            tasks,
        }))
    }

    #[allow(dead_code)]
    pub fn mtu(&self) -> usize {
        self.mtu
    }

    #[cfg(test)]
    pub const fn stream_buffer_size() -> usize {
        smoltcp_tcp_buffer_size(default_low_memory_smoltcp())
    }

    #[cfg(test)]
    pub const fn stream_buffer_size_for_low_memory(low_memory: bool) -> usize {
        smoltcp_tcp_buffer_size(low_memory)
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub async fn send_ingress(&self, packet: ZCPacket) -> anyhow::Result<()> {
        self.ingress_tx
            .send(packet)
            .await
            .map_err(|err| anyhow::anyhow!("send to smoltcp ingress failed: {:?}", err))
    }

    pub fn try_send_ingress(
        &self,
        packet: ZCPacket,
    ) -> Result<(), mpsc::error::TrySendError<ZCPacket>> {
        self.ingress_tx.try_send(packet)
    }

    pub async fn take_output_rx(&self) -> anyhow::Result<mpsc::Receiver<bytes::BytesMut>> {
        self.output_rx
            .lock()
            .await
            .take()
            .ok_or_else(|| anyhow::anyhow!("smoltcp output receiver already taken"))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn accept(&self) -> anyhow::Result<(SocketAddr, Box<dyn TcpProxyStream>)> {
        let (src, stream, _abort) = self.accept_abortable().await?;
        Ok((src, stream))
    }

    pub async fn accept_abortable(
        &self,
    ) -> anyhow::Result<(SocketAddr, Box<dyn TcpProxyStream>, Arc<AtomicBool>)> {
        let (stream, src) = self
            .listener
            .lock()
            .await
            .accept()
            .await
            .map_err(|error| anyhow::anyhow!("smoltcp listener accept failed: {error}"))?;
        tracing::info!(
            target: "easytier_core::gateway::stack",
            ?src,
            "smol tcp listener accepted"
        );
        let abort_on_drop = Arc::new(AtomicBool::new(false));
        Ok((
            src,
            Box::new(AbortableSmolTcpStream {
                inner: stream,
                abort_on_drop: abort_on_drop.clone(),
            }),
            abort_on_drop,
        ))
    }
}

struct AbortableSmolTcpStream {
    inner: super::tokio_smoltcp::TcpStream,
    abort_on_drop: Arc<AtomicBool>,
}

impl Drop for AbortableSmolTcpStream {
    fn drop(&mut self) {
        if self.abort_on_drop.load(Ordering::Acquire) {
            self.inner.set_abort_on_drop(true);
        }
    }
}

impl AsyncRead for AbortableSmolTcpStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for AbortableSmolTcpStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl Drop for SmolTcpStack {
    fn drop(&mut self) {
        self.tasks.lock().unwrap().abort_all();
    }
}

pub fn output_dst_ip(data: &[u8]) -> anyhow::Result<IpAddr> {
    let ipv4 = smoltcp::wire::Ipv4Packet::new_checked(data)
        .map_err(|err| anyhow::anyhow!("smoltcp output is not an IPv4 packet: {:?}", err))?;
    Ok(IpAddr::V4(ipv4.dst_addr()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use smoltcp::wire::{Ipv4Address, TcpControl, TcpSeqNumber};

    use super::SmolTcpStack;
    use crate::{
        gateway::smoltcp::tokio_smoltcp::test_utils::{TcpPackets, recv_tcp},
        packet::ZCPacket,
    };

    const LOCAL_ADDR: Ipv4Address = Ipv4Address::new(192, 88, 99, 254);
    const LOCAL_PORT: u16 = 8900;
    const PACKETS: TcpPackets = TcpPackets::new(LOCAL_ADDR, LOCAL_PORT);

    #[tokio::test]
    async fn accepts_concurrent_connections_with_one_logical_listener() {
        let stack = SmolTcpStack::new(LOCAL_ADDR, LOCAL_PORT).await.unwrap();
        let mut output = stack.take_output_rx().await.unwrap();
        let client_addr = Ipv4Address::new(192, 88, 99, 1);

        for (port, sequence) in [(40000, 1000), (40001, 2000)] {
            stack
                .send_ingress(ZCPacket::new_with_payload(&PACKETS.syn(
                    client_addr,
                    port,
                    sequence,
                )))
                .await
                .unwrap();
        }

        let mut syn_acks = Vec::new();
        for _ in 0..2 {
            let syn_ack = recv_tcp(&mut output).await;
            assert_eq!(syn_ack.control, TcpControl::Syn);
            syn_acks.push((syn_ack.dst_port, syn_ack.sequence));
        }
        for (port, sequence) in syn_acks {
            let client_sequence = if port == 40000 { 1001 } else { 2001 };
            stack
                .send_ingress(ZCPacket::new_with_payload(&PACKETS.ack(
                    client_addr,
                    port,
                    TcpSeqNumber(client_sequence),
                    sequence + 1,
                )))
                .await
                .unwrap();
        }

        let mut peers = Vec::new();
        let mut streams = Vec::new();
        for _ in 0..2 {
            let (peer, stream) = tokio::time::timeout(Duration::from_secs(1), stack.accept())
                .await
                .unwrap()
                .unwrap();
            peers.push(peer.port());
            streams.push(stream);
        }
        peers.sort_unstable();
        assert_eq!(peers, vec![40000, 40001]);
    }

    #[test]
    fn stream_buffer_size_meets_high_bdp_minimum() {
        assert_eq!(
            SmolTcpStack::stream_buffer_size_for_low_memory(true),
            256 * 1024
        );
        assert_eq!(
            SmolTcpStack::stream_buffer_size_for_low_memory(false),
            1024 * 1024
        );
        assert!(SmolTcpStack::stream_buffer_size() >= 256 * 1024);
        #[cfg(all(target_pointer_width = "64", not(target_family = "wasm")))]
        assert_eq!(SmolTcpStack::stream_buffer_size(), 1024 * 1024);
        #[cfg(any(target_arch = "wasm32", target_pointer_width = "32"))]
        assert_eq!(SmolTcpStack::stream_buffer_size(), 256 * 1024);
    }

    #[tokio::test]
    async fn mtu_defaults_to_1380_and_clamps_bounds() {
        let default_stack = SmolTcpStack::new(LOCAL_ADDR, 0).await.unwrap();
        assert_eq!(default_stack.mtu(), 1380);

        let low = SmolTcpStack::new_with_mtu(LOCAL_ADDR, 0, 576)
            .await
            .unwrap();
        assert_eq!(low.mtu(), 1280);

        let high = SmolTcpStack::new_with_mtu(LOCAL_ADDR, 0, 9000)
            .await
            .unwrap();
        assert_eq!(high.mtu(), 1500);

        let mid = SmolTcpStack::new_with_mtu(LOCAL_ADDR, 0, 1420)
            .await
            .unwrap();
        assert_eq!(mid.mtu(), 1420);
    }
}
