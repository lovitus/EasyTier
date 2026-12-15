//! smoltcp stack generation and its peer-packet bridge.

use std::{
    net::{IpAddr, Ipv4Addr},
    sync::{Arc, Weak},
};

use smoltcp::wire::{IpProtocol, Ipv4Packet, UdpPacket};
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
};

use crate::{
    config::PeerId,
    foundation::task::reap_joinset_background,
    gateway::smoltcp::{
        BufferSize, DATAPLANE_CHANNEL_CAP, Net, NetConfig, channel_device,
        default_low_memory_smoltcp, smoltcp_max_tcp_sockets, smoltcp_tcp_buffer_size,
        smoltcp_udp_buffer_size, smoltcp_udp_meta_size,
    },
    packet::{PAYLOAD_OFFSET_FOR_NIC_PACKET, PacketType, ZCPacket, ZCPacketType},
    peers::peer_manager::PeerManagerCore,
};

use super::{DataPlaneErrorKind, DataPlaneIoGuard};

pub(super) const DEFAULT_DATAPLANE_MTU: usize = 1380;
pub(super) const MIN_DATAPLANE_MTU: usize = 1280;
pub(super) const MAX_DATAPLANE_MTU: usize = 1500;
const DATAPLANE_PUMP_BATCH_SIZE: usize = 64;

pub(super) const fn clamp_dataplane_mtu(mtu: usize) -> usize {
    if mtu < MIN_DATAPLANE_MTU {
        MIN_DATAPLANE_MTU
    } else if mtu > MAX_DATAPLANE_MTU {
        MAX_DATAPLANE_MTU
    } else {
        mtu
    }
}

pub(super) struct SmoltcpPlane {
    pub(super) ipv4_addr: cidr::Ipv4Inet,
    #[allow(dead_code)]
    pub(super) mtu: usize,
    pub(super) net: Arc<Net>,
    generation: DataPlaneIoGuard,
    _forward_tasks: Arc<std::sync::Mutex<JoinSet<()>>>,
}

impl SmoltcpPlane {
    #[allow(dead_code)]
    pub(super) fn new(
        ipv4_addr: cidr::Ipv4Inet,
        peer_manager: Weak<PeerManagerCore>,
        packet_recv: Arc<Mutex<mpsc::Receiver<ZCPacket>>>,
    ) -> Self {
        Self::new_with_low_memory(
            ipv4_addr,
            peer_manager,
            packet_recv,
            default_low_memory_smoltcp(),
        )
    }

    pub(super) fn new_with_low_memory(
        ipv4_addr: cidr::Ipv4Inet,
        peer_manager: Weak<PeerManagerCore>,
        packet_recv: Arc<Mutex<mpsc::Receiver<ZCPacket>>>,
        low_memory: bool,
    ) -> Self {
        Self::new_with_mtu_and_low_memory(
            ipv4_addr,
            peer_manager,
            packet_recv,
            DEFAULT_DATAPLANE_MTU,
            low_memory,
        )
    }

    #[allow(dead_code)]
    pub(super) fn new_with_mtu(
        ipv4_addr: cidr::Ipv4Inet,
        peer_manager: Weak<PeerManagerCore>,
        packet_recv: Arc<Mutex<mpsc::Receiver<ZCPacket>>>,
        mtu: usize,
    ) -> Self {
        Self::new_with_mtu_and_low_memory(
            ipv4_addr,
            peer_manager,
            packet_recv,
            mtu,
            default_low_memory_smoltcp(),
        )
    }

    pub(super) fn new_with_mtu_and_low_memory(
        ipv4_addr: cidr::Ipv4Inet,
        peer_manager: Weak<PeerManagerCore>,
        packet_recv: Arc<Mutex<mpsc::Receiver<ZCPacket>>>,
        mtu: usize,
        low_memory: bool,
    ) -> Self {
        let mtu = clamp_dataplane_mtu(mtu);
        let mut forward_tasks = JoinSet::new();
        let mut capabilities = smoltcp::phy::DeviceCapabilities::default();
        capabilities.max_transmission_unit = mtu;
        capabilities.medium = smoltcp::phy::Medium::Ip;
        let (device, stack_sink, mut stack_stream) =
            channel_device::ChannelDevice::new_with_capacity(capabilities, DATAPLANE_CHANNEL_CAP);

        forward_tasks.spawn(async move {
            let mut packet_recv = packet_recv.lock().await;
            let mut batch = Vec::with_capacity(DATAPLANE_PUMP_BATCH_SIZE);
            while packet_recv
                .recv_many(&mut batch, DATAPLANE_PUMP_BATCH_SIZE)
                .await
                > 0
            {
                for packet in batch.drain(..) {
                    tracing::trace!(?packet, "deliver peer packet to smoltcp");
                    match stack_sink.try_send(Ok(packet.payload_bytes())) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(item)) => {
                            if let Err(error) = stack_sink.send(item).await {
                                tracing::error!(?error, "deliver peer packet to smoltcp failed");
                                return;
                            }
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            tracing::debug!("deliver peer packet to smoltcp channel closed");
                            return;
                        }
                    }
                }
            }
            tracing::debug!("peer-to-smoltcp bridge stopped");
        });

        forward_tasks.spawn(async move {
            let mut batch = Vec::with_capacity(DATAPLANE_PUMP_BATCH_SIZE);
            while stack_stream
                .recv_many(&mut batch, DATAPLANE_PUMP_BATCH_SIZE)
                .await
                > 0
            {
                let Some(peer_manager) = peer_manager.upgrade() else {
                    tracing::debug!("smoltcp-to-peer bridge lost PeerManager");
                    return;
                };
                async fn send_by_ip(
                    pm: &PeerManagerCore,
                    packet: ZCPacket,
                    dst: Ipv4Addr,
                ) -> Result<(), crate::peers::error::Error> {
                    pm.send_msg_by_ip(packet, IpAddr::V4(dst), false).await
                }

                let my_peer_id = peer_manager.my_peer_id();
                let latency_first = peer_manager.flags().latency_first;
                let mut cached_route: Option<(Ipv4Addr, PeerId, bool)> = None;
                let mut pipelined_sends = Vec::with_capacity(batch.len());

                for data in batch.drain(..) {
                    let mut packet = ZCPacket::new_from_buf(data, ZCPacketType::NIC);
                    let Ok(ipv4) = Ipv4Packet::new_checked(packet.payload()) else {
                        tracing::error!(?packet, "smoltcp emitted a non-IPv4 packet");
                        continue;
                    };
                    let destination = ipv4.dst_addr();
                    let is_dns_udp = ipv4.next_header() == IpProtocol::Udp
                        && UdpPacket::new_checked(ipv4.payload())
                            .is_ok_and(|udp| udp.dst_port() == 53);

                    if is_dns_udp {
                        pipelined_sends.push(futures::future::Either::Left(send_by_ip(
                            &peer_manager,
                            packet,
                            destination,
                        )));
                        continue;
                    }

                    let (target_peer_id, is_exit_node) = match cached_route {
                        Some((cached_ip, peer_id, is_exit_node)) if cached_ip == destination => {
                            (peer_id, is_exit_node)
                        }
                        _ => {
                            let (dst_peers, is_exit_node) =
                                peer_manager.get_msg_dst_peer_ipv4(&destination).await;
                            if dst_peers.len() == 1 {
                                let peer_id = dst_peers[0];
                                cached_route = Some((destination, peer_id, is_exit_node));
                                (peer_id, is_exit_node)
                            } else {
                                pipelined_sends.push(futures::future::Either::Left(send_by_ip(
                                    &peer_manager,
                                    packet,
                                    destination,
                                )));
                                continue;
                            }
                        }
                    };

                    packet.fill_peer_manager_hdr(
                        my_peer_id,
                        target_peer_id,
                        PacketType::Data as u8,
                    );
                    if let Some(hdr) = packet.mut_peer_manager_header() {
                        hdr.set_latency_first(latency_first)
                            .set_exit_node(is_exit_node);
                    }
                    if !peer_manager.acl_filter().process_packet_with_acl(
                        &packet,
                        false,
                        None,
                        |_| false,
                        peer_manager.get_route().as_ref(),
                    ) {
                        continue;
                    }
                    let pm = &peer_manager;
                    pipelined_sends.push(futures::future::Either::Right(async move {
                        pm.send_msg_for_proxy(packet, target_peer_id).await
                    }));
                }

                for result in futures::future::join_all(pipelined_sends).await {
                    if let Err(error) = result {
                        tracing::error!(?error, "deliver smoltcp packet to peer failed");
                    }
                }
            }
            tracing::debug!("smoltcp-to-peer bridge stopped");
        });

        // A fixed seed replays IP IDs after the last consumer closes and the
        // stack is recreated, potentially reusing a remote shallow-cache route.
        let interface_config = Self::interface_config(rand::random());
        let tcp_buf_size = smoltcp_tcp_buffer_size(low_memory);
        let udp_buf_size = smoltcp_udp_buffer_size(low_memory);
        let udp_meta_size = smoltcp_udp_meta_size(low_memory);
        let net = Net::new(
            device,
            NetConfig::new(
                interface_config,
                format!("{}/{}", ipv4_addr.address(), ipv4_addr.network_length())
                    .parse()
                    .expect("validated IPv4 prefix"),
                vec![
                    ipv4_addr
                        .address()
                        .to_string()
                        .parse()
                        .expect("validated IPv4 address"),
                ],
                Some(BufferSize {
                    tcp_rx_size: tcp_buf_size,
                    tcp_tx_size: tcp_buf_size,
                    max_tcp_sockets: smoltcp_max_tcp_sockets(low_memory),
                    udp_rx_size: udp_buf_size,
                    udp_tx_size: udp_buf_size,
                    udp_rx_meta_size: udp_meta_size,
                    udp_tx_meta_size: udp_meta_size,
                }),
            )
            .with_tx_headroom(PAYLOAD_OFFSET_FOR_NIC_PACKET),
        );

        let forward_tasks = Arc::new(std::sync::Mutex::new(forward_tasks));
        forward_tasks.lock().unwrap().spawn(reap_joinset_background(
            Arc::downgrade(&forward_tasks),
            "SmoltcpPlane",
        ));

        Self {
            ipv4_addr,
            mtu,
            net: Arc::new(net),
            generation: DataPlaneIoGuard::new(),
            _forward_tasks: forward_tasks,
        }
    }

    #[allow(dead_code)]
    pub(super) fn mtu(&self) -> usize {
        self.mtu
    }

    pub(super) fn interface_config(random_seed: u64) -> smoltcp::iface::Config {
        let mut config = smoltcp::iface::Config::new(smoltcp::wire::HardwareAddress::Ip);
        config.random_seed = random_seed;
        config
    }

    pub(super) fn lease(&self) -> DataPlaneIoGuard {
        self.generation.clone()
    }

    pub(super) fn close(&self, kind: DataPlaneErrorKind) {
        self.generation.close(kind);
    }
}

impl Drop for SmoltcpPlane {
    fn drop(&mut self) {
        self.close(DataPlaneErrorKind::HandleClosed);
    }
}
