pub(crate) mod compressor;
pub(crate) mod flow;
mod hole_punch;
pub(crate) mod ip;
pub mod stun;

pub use flow::FlowKey;

pub(crate) use hole_punch::{
    HOLE_PUNCH_PACKET_BODY_LEN, hole_punch_packet_tid, new_hole_punch_packet,
};

use bytes::Buf;
use bytes::Bytes;
use bytes::BytesMut;
use easytier_proto::common::CompressionAlgoPb;
use zerocopy::AsBytes;
use zerocopy::FromBytes;
use zerocopy::FromZeroes;
use zerocopy::byteorder::*;

use crate::peers::conn::peer_session::PeerSession;

type DefaultEndian = LittleEndian;

const fn max(a: usize, b: usize) -> usize {
    [a, b][(a < b) as usize]
}

// TCP TunnelHeader
#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct TCPTunnelHeader {
    pub len: U32<DefaultEndian>,
}
pub const TCP_TUNNEL_HEADER_SIZE: usize = std::mem::size_of::<TCPTunnelHeader>();

#[derive(AsBytes, FromZeroes, Clone, Debug)]
#[repr(u8)]
pub enum UdpPacketType {
    Invalid = 0,
    Syn = 1,
    Sack = 2,
    Data = 3,
    Fin = 4,
    HolePunch = 5,
    V4HolePunch = 6, // when receiving v4 hole punch packet, the packet contains a socket addr of other peer, we
    // will send a hole punch packet to that peer. we only accept this packet from loopback interface.
    V6HolePunch = 7, // when receiving v6 hole punch packet, the packet contains a socket addr of other peer, we
                     // will send a hole punch packet to that peer. we only accept this packet from lookback interface.
}

#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct V4HolePunchPacket {
    pub dst_ipv4: [u8; 4],
    pub dst_port: U16<DefaultEndian>,
}

#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct V6HolePunchPacket {
    pub dst_ipv6: [u8; 16],
    pub dst_port: U16<DefaultEndian>,
    pub preferred_src_ipv6: [u8; 16],
    pub preferred_src_ifindex: U32<DefaultEndian>,
}

#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct UDPTunnelHeader {
    pub conn_id: U32<DefaultEndian>,
    pub msg_type: u8,
    pub padding: u8,
    pub len: U16<DefaultEndian>,
}
pub const UDP_TUNNEL_HEADER_SIZE: usize = std::mem::size_of::<UDPTunnelHeader>();

#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct WGTunnelHeader {
    pub ipv4_header: [u8; 20],
}
pub const WG_TUNNEL_HEADER_SIZE: usize = std::mem::size_of::<WGTunnelHeader>();

#[derive(AsBytes, FromZeroes, Copy, Clone, Debug)]
#[repr(u8)]
// Keep ordinary peer packet types below 64. The UDP FEC envelope reserves
// the high two bits at this field's wire offset (byte 8) to distinguish its
// independent frames from plain peer packets, including reordered handshakes.
// See peers/conn/fec/wire.rs; these are not UDP transport message types.
pub enum PacketType {
    Invalid = 0,
    Data = 1,
    HandShake = 2,
    RoutePacket = 3, // deprecated
    Ping = 4,
    Pong = 5,
    TaRpc = 6, // deprecated
    Route = 7, // deprecated
    RpcReq = 8,
    RpcResp = 9,
    ForeignNetworkPacket = 10,
    KcpSrc = 11,
    KcpDst = 12,
    QuicSrc = 16,
    QuicDst = 17,
    NoiseHandshakeMsg1 = 13,
    NoiseHandshakeMsg2 = 14,
    NoiseHandshakeMsg3 = 15,
    RelayHandshake = 20,
    RelayHandshakeAck = 21,
    L4MuxTcp = 22,
    L4MuxUdp = 23,

    // used internally,
    DataWithKcpSrcModified = 18,
    DataWithQuicSrcModified = 19,
    DataWithL4MuxSrcModified = 24,
}

/// Largest expansion relative to a complete peer packet: the independent
/// 14-byte FEC repair header and the encoded original length.
pub const FEC_MAX_OVERHEAD: usize = 14 + 2;

// The independent FEC envelope and ordinary peer packets share a discriminator
// at byte 8. Keep these values shared with peers/conn/fec/wire.rs: UDP queue
// admission must treat FEC frames as lossy data, not as reserved control traffic.
pub(crate) const FEC_SOURCE_KIND: u8 = 0x40;
pub(crate) const FEC_REPAIR_KIND: u8 = 0x80;
pub(crate) const FEC_KIND_MASK: u8 = 0xc0;

bitflags::bitflags! {
    struct PeerManagerHeaderFlags: u8 {
        const ENCRYPTED = 0b0000_0001;
        const LATENCY_FIRST = 0b0000_0010;
        const EXIT_NODE = 0b0000_0100;
        const NO_PROXY = 0b0000_1000;
        const COMPRESSED = 0b0001_0000;
        // deprecated flags, can be reused.
        const LIVENESS_PROBE = 0b0010_0000;
        const NOT_SEND_TO_TUN = 0b0100_0000;
        const LIVENESS_ECHO = 0b1000_0000;

        const _ = !0;
    }
}

#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct PeerManagerHeader {
    pub from_peer_id: U32<DefaultEndian>,
    pub to_peer_id: U32<DefaultEndian>,
    pub packet_type: u8,
    pub flags: u8,
    pub forward_counter: u8,
    reserved: u8,
    pub len: U32<DefaultEndian>,
}
pub const PEER_MANAGER_HEADER_SIZE: usize = std::mem::size_of::<PeerManagerHeader>();

impl PeerManagerHeader {
    pub fn is_encrypted(&self) -> bool {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::ENCRYPTED)
    }

    pub fn set_encrypted(&mut self, encrypted: bool) {
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        if encrypted {
            flags.insert(PeerManagerHeaderFlags::ENCRYPTED);
        } else {
            flags.remove(PeerManagerHeaderFlags::ENCRYPTED);
        }
        self.flags = flags.bits();
    }

    pub fn is_latency_first(&self) -> bool {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::LATENCY_FIRST)
    }

    pub fn is_exit_node(&self) -> bool {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::EXIT_NODE)
    }

    pub fn is_no_proxy(&self) -> bool {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::NO_PROXY)
    }

    pub fn is_compressed(&self) -> bool {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::COMPRESSED)
    }

    pub fn set_latency_first(&mut self, latency_first: bool) -> &mut Self {
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        if latency_first {
            flags.insert(PeerManagerHeaderFlags::LATENCY_FIRST);
        } else {
            flags.remove(PeerManagerHeaderFlags::LATENCY_FIRST);
        }
        self.flags = flags.bits();
        self
    }

    pub fn set_exit_node(&mut self, exit_node: bool) -> &mut Self {
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        if exit_node {
            flags.insert(PeerManagerHeaderFlags::EXIT_NODE);
        } else {
            flags.remove(PeerManagerHeaderFlags::EXIT_NODE);
        }
        self.flags = flags.bits();
        self
    }

    pub fn set_no_proxy(&mut self, no_proxy: bool) -> &mut Self {
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        if no_proxy {
            flags.insert(PeerManagerHeaderFlags::NO_PROXY);
        } else {
            flags.remove(PeerManagerHeaderFlags::NO_PROXY);
        }
        self.flags = flags.bits();
        self
    }

    pub fn set_compressed(&mut self, compressed: bool) -> &mut Self {
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        if compressed {
            flags.insert(PeerManagerHeaderFlags::COMPRESSED);
        } else {
            flags.remove(PeerManagerHeaderFlags::COMPRESSED);
        }
        self.flags = flags.bits();
        self
    }

    pub(crate) fn liveness_probe_token(&self) -> Option<u8> {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::LIVENESS_PROBE)
            .then_some(self.reserved)
    }

    pub(crate) fn liveness_echo_token(&self) -> Option<u8> {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::LIVENESS_ECHO)
            .then_some(self.reserved)
    }

    pub(crate) fn set_liveness_probe(&mut self, token: u8) {
        self.set_liveness_marker(PeerManagerHeaderFlags::LIVENESS_PROBE, token);
    }

    pub(crate) fn set_liveness_echo(&mut self, token: u8) {
        self.set_liveness_marker(PeerManagerHeaderFlags::LIVENESS_ECHO, token);
    }

    pub(crate) fn clear_liveness_marker(&mut self) {
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        flags
            .remove(PeerManagerHeaderFlags::LIVENESS_PROBE | PeerManagerHeaderFlags::LIVENESS_ECHO);
        self.flags = flags.bits();
        self.reserved = 0;
    }

    fn set_liveness_marker(&mut self, marker: PeerManagerHeaderFlags, token: u8) {
        self.clear_liveness_marker();
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        flags.insert(marker);
        self.flags = flags.bits();
        self.reserved = token;
    }

    pub fn mark_kcp_src_modified(&mut self) -> &mut Self {
        assert_eq!(self.packet_type, PacketType::Data as u8);
        self.packet_type = PacketType::DataWithKcpSrcModified as u8;
        self
    }

    pub fn mark_quic_src_modified(&mut self) -> &mut Self {
        assert_eq!(self.packet_type, PacketType::Data as u8);
        self.packet_type = PacketType::DataWithQuicSrcModified as u8;
        self
    }

    pub fn mark_l4_mux_src_modified(&mut self) -> &mut Self {
        assert_eq!(self.packet_type, PacketType::Data as u8);
        self.packet_type = PacketType::DataWithL4MuxSrcModified as u8;
        self
    }

    pub fn set_not_send_to_tun(&mut self, not_send_to_tun: bool) -> &mut Self {
        let mut flags = PeerManagerHeaderFlags::from_bits(self.flags).unwrap();
        if not_send_to_tun {
            flags.insert(PeerManagerHeaderFlags::NOT_SEND_TO_TUN);
        } else {
            flags.remove(PeerManagerHeaderFlags::NOT_SEND_TO_TUN);
        }
        self.flags = flags.bits();
        self
    }

    pub fn is_not_send_to_tun(&self) -> bool {
        PeerManagerHeaderFlags::from_bits(self.flags)
            .unwrap()
            .contains(PeerManagerHeaderFlags::NOT_SEND_TO_TUN)
    }
}

#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct ForeignNetworkPacketHeader {
    pub header_len: U16<DefaultEndian>,
    pub dst_peer_id: U32<DefaultEndian>,
    pub network_name_offset: U16<DefaultEndian>,
    pub network_name_len: U16<DefaultEndian>,
    /* variable length network_name string */
}

impl ForeignNetworkPacketHeader {
    pub fn new(dst_peer_id: u32, network_name: &str) -> Self {
        let network_name_offset = std::mem::size_of::<ForeignNetworkPacketHeader>() as u16;
        let network_name_len = network_name.len() as u16;
        let header_len = network_name_offset + network_name_len;
        Self {
            header_len: U16::new(header_len),
            dst_peer_id: U32::new(dst_peer_id),
            network_name_offset: U16::new(network_name_offset),
            network_name_len: U16::new(network_name_len),
        }
    }

    pub fn get_network_name(&self, zc_packet_payload: &[u8]) -> String {
        let offset = self.network_name_offset.get() as usize;
        let len = self.network_name_len.get() as usize;
        std::str::from_utf8(&zc_packet_payload[offset..offset + len])
            .unwrap()
            .to_string()
    }

    pub fn get_dst_peer_id(&self) -> u32 {
        self.dst_peer_id.get()
    }

    pub fn get_header_len(&self) -> usize {
        self.header_len.get() as usize
    }
}

// reserve space for AEAD authentication tag and nonce
#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug)]
pub struct AeadTail<const TAG_SIZE: usize, const NONCE_SIZE: usize> {
    pub tag: [u8; TAG_SIZE],
    pub nonce: [u8; NONCE_SIZE],
}

impl<const TAG_SIZE: usize, const NONCE_SIZE: usize> AeadTail<TAG_SIZE, NONCE_SIZE> {
    pub const TAG_SIZE: usize = TAG_SIZE;
    pub const NONCE_SIZE: usize = NONCE_SIZE;

    pub const SIZE: usize = std::mem::size_of::<Self>();
}

pub type StandardAeadTail = AeadTail<16, 12>;

#[derive(AsBytes, FromZeroes, Clone, Debug, Copy, PartialEq, Hash, Eq)]
#[repr(u8)]
pub enum CompressorAlgo {
    None = 0,
    ZstdDefault = 1,
    Lzo = 2,
}

impl CompressorAlgo {
    pub fn is_available(self) -> bool {
        match self {
            Self::None => true,
            Self::ZstdDefault => compressor::zstd_available(),
            Self::Lzo => cfg!(feature = "lzo"),
        }
    }

    pub fn ensure_available(self) -> Result<(), CompressionUnavailableError> {
        self.is_available()
            .then_some(())
            .ok_or(CompressionUnavailableError(self))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid compression algorithm: {0:?}")]
pub struct CompressionAlgoError(pub CompressionAlgoPb);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("compression algorithm is unavailable in this build: {0:?}")]
pub struct CompressionUnavailableError(pub CompressorAlgo);

impl TryFrom<CompressionAlgoPb> for CompressorAlgo {
    type Error = CompressionAlgoError;

    fn try_from(value: CompressionAlgoPb) -> Result<Self, Self::Error> {
        match value {
            CompressionAlgoPb::Zstd => Ok(CompressorAlgo::ZstdDefault),
            CompressionAlgoPb::Lzo => Ok(CompressorAlgo::Lzo),
            CompressionAlgoPb::None => Ok(CompressorAlgo::None),
            _ => Err(CompressionAlgoError(value)),
        }
    }
}

impl TryFrom<CompressorAlgo> for CompressionAlgoPb {
    type Error = CompressionAlgoError;

    fn try_from(value: CompressorAlgo) -> Result<Self, Self::Error> {
        match value {
            CompressorAlgo::ZstdDefault => Ok(CompressionAlgoPb::Zstd),
            CompressorAlgo::Lzo => Ok(CompressionAlgoPb::Lzo),
            CompressorAlgo::None => Ok(CompressionAlgoPb::None),
        }
    }
}

#[repr(C, packed)]
#[derive(AsBytes, FromBytes, FromZeroes, Clone, Debug, Default)]
pub struct CompressorTail {
    pub algo: u8,
}
pub const COMPRESSOR_TAIL_SIZE: usize = std::mem::size_of::<CompressorTail>();

impl CompressorTail {
    pub fn get_algo(&self) -> Option<CompressorAlgo> {
        match self.algo {
            1 => Some(CompressorAlgo::ZstdDefault),
            2 => Some(CompressorAlgo::Lzo),
            _ => None,
        }
    }

    pub fn new(algo: CompressorAlgo) -> Self {
        Self { algo: algo as u8 }
    }
}

pub const TAIL_RESERVED_SIZE: usize = max(StandardAeadTail::SIZE, COMPRESSOR_TAIL_SIZE);

#[derive(Default, Debug)]
pub struct ZCPacketOffsets {
    pub payload_offset: usize,
    pub peer_manager_header_offset: usize,
    pub tcp_tunnel_header_offset: usize,
    pub udp_tunnel_header_offset: usize,
    pub wg_tunnel_header_offset: usize,
    pub dummy_tunnel_header_offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ZCPacketType {
    // received from peer tcp connection
    TCP,
    // received from peer udp connection
    UDP,
    // received from peer wireguard connection
    WG,
    // received from local tun device, should reserve header space for tcp or udp tunnel
    NIC,
    // tunnel without header
    DummyTunnel,
}

pub(crate) const PAYLOAD_OFFSET_FOR_NIC_PACKET: usize = max(
    max(TCP_TUNNEL_HEADER_SIZE, UDP_TUNNEL_HEADER_SIZE),
    WG_TUNNEL_HEADER_SIZE,
) + PEER_MANAGER_HEADER_SIZE;

// UDP Tunnel: TUN MTU + 24 (Easy) + 20 (Encrypted) + 8(UDP) + 20(IP) = TUN MTU + 72
// TCP Tunnel: TUN MTU + 20 (Easy) + 20 (Encrypted) + 20(TCP) + 20(IP) = TUN MTU + 80

const INVALID_OFFSET: usize = usize::MAX;

const fn get_converted_offset(old_hdr_size: usize, new_hdr_size: usize) -> usize {
    if old_hdr_size < new_hdr_size {
        INVALID_OFFSET
    } else {
        old_hdr_size - new_hdr_size
    }
}

impl ZCPacketType {
    pub fn get_packet_offsets(&self) -> ZCPacketOffsets {
        match self {
            ZCPacketType::TCP => ZCPacketOffsets {
                payload_offset: TCP_TUNNEL_HEADER_SIZE + PEER_MANAGER_HEADER_SIZE,
                peer_manager_header_offset: TCP_TUNNEL_HEADER_SIZE,
                tcp_tunnel_header_offset: 0,
                udp_tunnel_header_offset: get_converted_offset(
                    TCP_TUNNEL_HEADER_SIZE,
                    UDP_TUNNEL_HEADER_SIZE,
                ),
                wg_tunnel_header_offset: get_converted_offset(
                    TCP_TUNNEL_HEADER_SIZE,
                    WG_TUNNEL_HEADER_SIZE,
                ),
                dummy_tunnel_header_offset: get_converted_offset(TCP_TUNNEL_HEADER_SIZE, 0),
            },
            ZCPacketType::UDP => ZCPacketOffsets {
                payload_offset: UDP_TUNNEL_HEADER_SIZE + PEER_MANAGER_HEADER_SIZE,
                peer_manager_header_offset: UDP_TUNNEL_HEADER_SIZE,
                tcp_tunnel_header_offset: get_converted_offset(
                    UDP_TUNNEL_HEADER_SIZE,
                    TCP_TUNNEL_HEADER_SIZE,
                ),
                udp_tunnel_header_offset: 0,
                wg_tunnel_header_offset: get_converted_offset(
                    UDP_TUNNEL_HEADER_SIZE,
                    WG_TUNNEL_HEADER_SIZE,
                ),
                dummy_tunnel_header_offset: get_converted_offset(UDP_TUNNEL_HEADER_SIZE, 0),
            },
            ZCPacketType::WG => ZCPacketOffsets {
                payload_offset: WG_TUNNEL_HEADER_SIZE + PEER_MANAGER_HEADER_SIZE,
                peer_manager_header_offset: WG_TUNNEL_HEADER_SIZE,
                tcp_tunnel_header_offset: get_converted_offset(
                    WG_TUNNEL_HEADER_SIZE,
                    TCP_TUNNEL_HEADER_SIZE,
                ),
                udp_tunnel_header_offset: get_converted_offset(
                    WG_TUNNEL_HEADER_SIZE,
                    UDP_TUNNEL_HEADER_SIZE,
                ),
                wg_tunnel_header_offset: 0,
                dummy_tunnel_header_offset: get_converted_offset(WG_TUNNEL_HEADER_SIZE, 0),
            },
            ZCPacketType::NIC => ZCPacketOffsets {
                payload_offset: PAYLOAD_OFFSET_FOR_NIC_PACKET,
                peer_manager_header_offset: PAYLOAD_OFFSET_FOR_NIC_PACKET
                    - PEER_MANAGER_HEADER_SIZE,
                tcp_tunnel_header_offset: PAYLOAD_OFFSET_FOR_NIC_PACKET
                    - PEER_MANAGER_HEADER_SIZE
                    - TCP_TUNNEL_HEADER_SIZE,
                udp_tunnel_header_offset: PAYLOAD_OFFSET_FOR_NIC_PACKET
                    - PEER_MANAGER_HEADER_SIZE
                    - UDP_TUNNEL_HEADER_SIZE,
                wg_tunnel_header_offset: PAYLOAD_OFFSET_FOR_NIC_PACKET
                    - PEER_MANAGER_HEADER_SIZE
                    - WG_TUNNEL_HEADER_SIZE,
                dummy_tunnel_header_offset: PAYLOAD_OFFSET_FOR_NIC_PACKET
                    - PEER_MANAGER_HEADER_SIZE,
            },
            ZCPacketType::DummyTunnel => ZCPacketOffsets {
                payload_offset: PEER_MANAGER_HEADER_SIZE,
                peer_manager_header_offset: 0,
                tcp_tunnel_header_offset: get_converted_offset(0, TCP_TUNNEL_HEADER_SIZE),
                udp_tunnel_header_offset: get_converted_offset(0, UDP_TUNNEL_HEADER_SIZE),
                wg_tunnel_header_offset: get_converted_offset(0, WG_TUNNEL_HEADER_SIZE),
                dummy_tunnel_header_offset: 0,
            },
        }
    }
}

const L4MUX_META_IS_DATA: u8 = 0b1000_0000;
const L4MUX_META_HAS_SHARD: u8 = 0b0100_0000;
const L4MUX_META_SHARD_MASK: u8 = 0b0011_1111;
const AQM_FLAG_DROPPABLE: u8 = 0b0000_0001;
const AQM_FLAG_SKIP_TUN_L4_MUX_ONCE: u8 = 0b0000_0010;
const AQM_FLAG_LOCAL_SYNTHETIC_REPLY: u8 = 0b0000_0100;

#[derive(Clone, Copy)]
struct CompactFlowKey {
    src_ip: std::net::IpAddr,
    dst_ip: std::net::IpAddr,
    src_port: u16,
    dst_port: u16,
    protocol: u8,
}

impl From<FlowKey> for CompactFlowKey {
    fn from(value: FlowKey) -> Self {
        Self {
            src_ip: value.src.ip(),
            dst_ip: value.dst.ip(),
            src_port: value.src.port(),
            dst_port: value.dst.port(),
            protocol: value.protocol,
        }
    }
}

impl From<CompactFlowKey> for FlowKey {
    fn from(value: CompactFlowKey) -> Self {
        Self {
            src: std::net::SocketAddr::new(value.src_ip, value.src_port),
            dst: std::net::SocketAddr::new(value.dst_ip, value.dst_port),
            protocol: value.protocol,
        }
    }
}

#[derive(Clone)]
pub struct ZCPacket {
    inner: BytesMut,
    packet_type: ZCPacketType,
    /// Compact non-serialized L4Mux metadata: bit7=is_data, bit6=has_shard, bits0..=5=shard_bucket.
    l4_mux_meta: u8,
    /// Pre-encryption AQM scheduling flags (bit0=droppable); never serialized into a tunnel packet.
    pub(crate) aqm_flags: u8,
    /// Local scheduling metadata; never serialized into a tunnel packet.
    flow_key: Option<CompactFlowKey>,
    /// Pre-encryption AQM flow hash; never serialized into a tunnel packet.
    pub(crate) flow_hash: Option<std::num::NonZeroU32>,
    /// Remaining RPC fragments, kept together only until the connection writer.
    /// Box the Vec header so ordinary packets only carry one extra pointer.
    #[allow(clippy::box_collection)]
    batch: Option<Box<Vec<ZCPacket>>>,
    /// A locally selected relay session; encryption is deferred to the writer.
    pub(crate) peer_session: Option<std::sync::Arc<PeerSession>>,
    /// Direct ingress `(peer_id, conn_id)` attached to L4Mux frames so streams stay
    /// pinned to one ordered transport connection and responder VIP validation cannot
    /// be bypassed by forwarded packets.
    ingress_peer_conn: Option<Box<(u32, uuid::Uuid)>>,
    /// Local deferred-SYN admission generation for transparent TUN L4Mux handoff;
    /// never serialized onto the wire.
    l4_mux_tun_generation: Option<std::num::NonZeroU64>,
}

impl std::fmt::Debug for ZCPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZCPacket")
            .field("inner", &self.inner)
            .field("packet_type", &self.packet_type)
            .field("flow_key", &self.flow_key())
            .field("flow_hash", &self.flow_hash)
            .field("aqm_droppable", &self.is_aqm_droppable())
            .field("l4_mux_shard_key", &self.l4_mux_shard_key())
            .field("l4_mux_is_data", &self.l4_mux_is_data())
            .field("batch", &self.batch)
            .field("peer_session", &self.peer_session.is_some())
            .finish()
    }
}

impl ZCPacket {
    pub fn flow_key(&self) -> Option<FlowKey> {
        self.flow_key.map(Into::into)
    }

    pub fn set_flow_key(&mut self, flow_key: Option<FlowKey>) {
        self.flow_key = flow_key.map(Into::into);
    }

    pub fn flow_hash(&self) -> Option<std::num::NonZeroU32> {
        self.flow_hash
    }

    pub fn set_flow_hash(&mut self, flow_hash: Option<std::num::NonZeroU32>) {
        self.flow_hash = flow_hash;
    }

    pub(crate) fn is_aqm_droppable(&self) -> bool {
        (self.aqm_flags & AQM_FLAG_DROPPABLE) != 0
    }

    pub(crate) fn set_aqm_droppable(&mut self, droppable: bool) {
        if droppable {
            self.aqm_flags |= AQM_FLAG_DROPPABLE;
        } else {
            self.aqm_flags &= !AQM_FLAG_DROPPABLE;
        }
    }

    pub fn l4_mux_shard_key(&self) -> Option<u32> {
        ((self.l4_mux_meta & L4MUX_META_HAS_SHARD) != 0)
            .then_some(u32::from(self.l4_mux_meta & L4MUX_META_SHARD_MASK))
    }

    pub fn set_l4_mux_shard_key(&mut self, l4_mux_shard_key: Option<u32>) {
        match l4_mux_shard_key {
            Some(key) => {
                let folded = ((key ^ (key >> 6) ^ (key >> 12) ^ (key >> 18) ^ (key >> 24))
                    & u32::from(L4MUX_META_SHARD_MASK)) as u8;
                self.l4_mux_meta =
                    (self.l4_mux_meta & L4MUX_META_IS_DATA) | L4MUX_META_HAS_SHARD | folded;
            }
            None => {
                self.l4_mux_meta &= L4MUX_META_IS_DATA;
            }
        }
    }

    pub(crate) fn l4_mux_is_data(&self) -> bool {
        (self.l4_mux_meta & L4MUX_META_IS_DATA) != 0
    }

    pub(crate) fn set_l4_mux_is_data(&mut self, is_data: bool) {
        if is_data {
            self.l4_mux_meta |= L4MUX_META_IS_DATA;
        } else {
            self.l4_mux_meta &= !L4MUX_META_IS_DATA;
        }
    }

    pub(crate) fn set_skip_tun_l4_mux_once(&mut self, skip: bool) {
        if skip {
            self.aqm_flags |= AQM_FLAG_SKIP_TUN_L4_MUX_ONCE;
        } else {
            self.aqm_flags &= !AQM_FLAG_SKIP_TUN_L4_MUX_ONCE;
        }
    }

    pub(crate) fn take_skip_tun_l4_mux_once(&mut self) -> bool {
        let was_set = (self.aqm_flags & AQM_FLAG_SKIP_TUN_L4_MUX_ONCE) != 0;
        self.aqm_flags &= !AQM_FLAG_SKIP_TUN_L4_MUX_ONCE;
        was_set
    }

    pub(crate) fn is_local_synthetic_reply(&self) -> bool {
        (self.aqm_flags & AQM_FLAG_LOCAL_SYNTHETIC_REPLY) != 0
    }

    pub(crate) fn set_local_synthetic_reply(&mut self, local_synthetic_reply: bool) {
        if local_synthetic_reply {
            self.aqm_flags |= AQM_FLAG_LOCAL_SYNTHETIC_REPLY;
        } else {
            self.aqm_flags &= !AQM_FLAG_LOCAL_SYNTHETIC_REPLY;
        }
    }

    pub(crate) fn ingress_peer_conn(&self) -> Option<(u32, uuid::Uuid)> {
        self.ingress_peer_conn.as_deref().copied()
    }

    #[allow(dead_code)]
    pub(crate) fn ingress_conn_id(&self) -> Option<uuid::Uuid> {
        self.ingress_peer_conn.as_deref().map(|&(_, id)| id)
    }

    pub(crate) fn set_ingress_peer_conn(&mut self, peer_conn: Option<(u32, uuid::Uuid)>) {
        self.ingress_peer_conn = peer_conn.map(Box::new);
    }

    pub(crate) fn l4_mux_tun_generation(&self) -> Option<u64> {
        self.l4_mux_tun_generation.map(std::num::NonZeroU64::get)
    }

    pub(crate) fn set_l4_mux_tun_generation(&mut self, generation: Option<std::num::NonZeroU64>) {
        self.l4_mux_tun_generation = generation;
    }

    /// Keep a locally generated RPC in one queue entry without changing its wire format.
    pub(crate) fn batch(mut packets: Vec<Self>) -> Self {
        let mut first = packets.remove(0);
        debug_assert!(first.batch.is_none());
        if !packets.is_empty() {
            debug_assert!(packets.iter().all(|packet| packet.batch.is_none()));
            first.batch = Some(Box::new(packets));
        }
        first
    }

    pub(crate) fn into_batch(mut self) -> impl Iterator<Item = Self> {
        let rest = self.batch.take().map(|rest| *rest).unwrap_or_default();
        std::iter::once(self).chain(rest)
    }

    pub(crate) fn take_batch(&mut self) -> std::vec::IntoIter<Self> {
        self.batch
            .take()
            .map(|rest| *rest)
            .unwrap_or_default()
            .into_iter()
    }

    pub(crate) fn batch_len(&self) -> usize {
        1 + self.batch.as_ref().map_or(0, |rest| rest.len())
    }

    pub(crate) fn all_packets(&self, mut pred: impl FnMut(&Self) -> bool) -> bool {
        pred(self) && self.batch.as_ref().is_none_or(|rest| rest.iter().all(pred))
    }

    pub(crate) fn batch_buf_len(&self) -> usize {
        self.buf_len()
            + self
                .batch
                .as_ref()
                .map_or(0, |rest| rest.iter().map(ZCPacket::buf_len).sum::<usize>())
    }

    pub(crate) fn for_each_packet_mut(&mut self, mut f: impl FnMut(&mut Self)) {
        let mut rest = self.batch.take();
        f(self);
        if let Some(rest) = &mut rest {
            for packet in rest.iter_mut() {
                f(packet);
            }
        }
        self.batch = rest;
    }

    pub(crate) fn try_for_each_packet_mut<E>(
        &mut self,
        mut f: impl FnMut(&mut Self) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut result = Ok(());
        self.for_each_packet_mut(|packet| {
            if result.is_ok() {
                result = f(packet);
            }
        });
        result
    }

    fn bytes_from_offset(&self, offset: usize) -> Option<&[u8]> {
        self.inner.get(offset..)
    }

    fn mut_bytes_from_offset(&mut self, offset: usize) -> Option<&mut [u8]> {
        self.inner.get_mut(offset..)
    }

    pub fn new_nic_packet() -> Self {
        Self {
            inner: BytesMut::new(),
            packet_type: ZCPacketType::NIC,
            l4_mux_meta: 0,
            aqm_flags: 0,
            flow_key: None,
            flow_hash: None,
            batch: None,
            peer_session: None,
            ingress_peer_conn: None,
            l4_mux_tun_generation: None,
        }
    }

    pub fn new_from_buf(buf: BytesMut, packet_type: ZCPacketType) -> Self {
        Self {
            inner: buf,
            packet_type,
            l4_mux_meta: 0,
            aqm_flags: 0,
            flow_key: None,
            flow_hash: None,
            batch: None,
            peer_session: None,
            ingress_peer_conn: None,
            l4_mux_tun_generation: None,
        }
    }

    pub fn new_with_payload(payload: &[u8]) -> Self {
        let mut ret = Self::new_nic_packet();
        let payload_off = ret.packet_type.get_packet_offsets().payload_offset;
        let total_len = payload_off + payload.len();
        ret.inner.reserve(total_len);
        unsafe { ret.inner.set_len(total_len) };
        ret.mut_payload().copy_from_slice(payload);
        ret
    }

    pub fn new_for_tun(cap: usize, packet_info_len: usize) -> Self {
        let mut ret = Self::new_nic_packet();
        ret.inner.reserve(cap);
        let total_len = ret.packet_type.get_packet_offsets().payload_offset - packet_info_len;
        unsafe { ret.inner.set_len(total_len) };
        ret
    }

    pub fn new_for_foreign_network(
        network_name: &String,
        dst_peer_id: u32,
        foreign_zc_packet: &ZCPacket,
    ) -> Self {
        let foreign_network_hdr = ForeignNetworkPacketHeader::new(dst_peer_id, network_name);
        let total_payload_len =
            foreign_network_hdr.get_header_len() + foreign_zc_packet.tunnel_payload().len();

        let mut ret = Self::new_nic_packet();
        let payload_off = ret.packet_type.get_packet_offsets().payload_offset;
        ret.inner.reserve(payload_off + total_payload_len);
        unsafe { ret.inner.set_len(payload_off + total_payload_len) };

        let fixed_hdr_len = std::mem::size_of::<ForeignNetworkPacketHeader>();
        ret.mut_payload()[..fixed_hdr_len].copy_from_slice(foreign_network_hdr.as_bytes());

        let name_offset = foreign_network_hdr.network_name_offset.get() as usize;
        let name_len = foreign_network_hdr.network_name_len.get() as usize;
        ret.mut_payload()[name_offset..name_offset + name_len]
            .copy_from_slice(network_name.as_bytes());

        ret.mut_payload()[foreign_network_hdr.get_header_len()..]
            .copy_from_slice(foreign_zc_packet.tunnel_payload());

        ret.fill_peer_manager_hdr(0, 0, PacketType::ForeignNetworkPacket as u8);
        ret.flow_key = foreign_zc_packet.flow_key;
        ret.flow_hash = foreign_zc_packet.flow_hash;
        ret.l4_mux_meta = foreign_zc_packet.l4_mux_meta;
        ret.aqm_flags = foreign_zc_packet.aqm_flags;
        ret.batch = foreign_zc_packet.batch.as_ref().map(|rest| {
            Box::new(
                rest.iter()
                    .map(|packet| Self::new_for_foreign_network(network_name, dst_peer_id, packet))
                    .collect(),
            )
        });

        ret
    }

    pub fn packet_type(&self) -> ZCPacketType {
        self.packet_type
    }

    pub fn payload_offset(&self) -> usize {
        self.packet_type.get_packet_offsets().payload_offset
    }

    pub fn mut_payload(&mut self) -> &mut [u8] {
        let offset = self.payload_offset();
        &mut self.inner[offset..]
    }

    pub fn mut_peer_manager_header(&mut self) -> Option<&mut PeerManagerHeader> {
        let offset = self
            .packet_type
            .get_packet_offsets()
            .peer_manager_header_offset;
        let bytes = self.mut_bytes_from_offset(offset)?;
        PeerManagerHeader::mut_from_prefix(bytes)
    }

    pub fn mut_tcp_tunnel_header(&mut self) -> Option<&mut TCPTunnelHeader> {
        let offset = self
            .packet_type
            .get_packet_offsets()
            .tcp_tunnel_header_offset;
        let bytes = self.mut_bytes_from_offset(offset)?;
        TCPTunnelHeader::mut_from_prefix(bytes)
    }

    pub fn mut_udp_tunnel_header(&mut self) -> Option<&mut UDPTunnelHeader> {
        let offset = self
            .packet_type
            .get_packet_offsets()
            .udp_tunnel_header_offset;
        let bytes = self.mut_bytes_from_offset(offset)?;
        UDPTunnelHeader::mut_from_prefix(bytes)
    }

    pub fn mut_wg_tunnel_header(&mut self) -> Option<&mut WGTunnelHeader> {
        let offset = self
            .packet_type
            .get_packet_offsets()
            .wg_tunnel_header_offset;
        let bytes = self.mut_bytes_from_offset(offset)?;
        WGTunnelHeader::mut_from_prefix(bytes)
    }

    // ref versions
    pub fn payload(&self) -> &[u8] {
        &self.inner[self.payload_offset()..]
    }

    pub fn payload_bytes(mut self) -> BytesMut {
        self.inner.advance(self.payload_offset());
        self.inner
    }

    pub fn peer_manager_header(&self) -> Option<&PeerManagerHeader> {
        let offset = self
            .packet_type
            .get_packet_offsets()
            .peer_manager_header_offset;
        let bytes = self.bytes_from_offset(offset)?;
        PeerManagerHeader::ref_from_prefix(bytes)
    }

    pub fn udp_tunnel_header(&self) -> Option<&UDPTunnelHeader> {
        let offset = self
            .packet_type
            .get_packet_offsets()
            .udp_tunnel_header_offset;
        let bytes = self.bytes_from_offset(offset)?;
        UDPTunnelHeader::ref_from_prefix(bytes)
    }

    pub fn udp_payload(&self) -> &[u8] {
        &self.inner[self
            .packet_type
            .get_packet_offsets()
            .udp_tunnel_header_offset
            + UDP_TUNNEL_HEADER_SIZE..]
    }

    pub fn udp_payload_bytes(mut self) -> BytesMut {
        self.inner.advance(
            self.packet_type
                .get_packet_offsets()
                .udp_tunnel_header_offset
                + UDP_TUNNEL_HEADER_SIZE,
        );
        self.inner
    }

    pub fn payload_len(&self) -> usize {
        self.inner.len() - self.payload_offset()
    }

    pub fn buf_len(&self) -> usize {
        self.inner.len()
    }

    pub fn fill_peer_manager_hdr(&mut self, from_peer_id: u32, to_peer_id: u32, packet_type: u8) {
        self.for_each_packet_mut(|packet| {
            let payload_len = packet.payload_len();
            let hdr = packet.mut_peer_manager_header().unwrap();
            hdr.from_peer_id.set(from_peer_id);
            hdr.to_peer_id.set(to_peer_id);
            hdr.packet_type = packet_type;
            hdr.flags = 0;
            hdr.forward_counter = 1;
            hdr.reserved = 0;
            hdr.len.set(payload_len as u32);
        });
    }

    pub fn tunnel_payload(&self) -> &[u8] {
        &self.inner[self
            .packet_type
            .get_packet_offsets()
            .peer_manager_header_offset..]
    }

    pub fn tunnel_payload_bytes(mut self) -> BytesMut {
        self.inner.advance(
            self.packet_type
                .get_packet_offsets()
                .peer_manager_header_offset,
        );
        self.inner
    }

    pub fn convert_type(mut self, target_packet_type: ZCPacketType) -> Self {
        if target_packet_type == self.packet_type {
            return self;
        }

        let new_offset = match target_packet_type {
            ZCPacketType::TCP => {
                self.packet_type
                    .get_packet_offsets()
                    .tcp_tunnel_header_offset
            }
            ZCPacketType::UDP => {
                self.packet_type
                    .get_packet_offsets()
                    .udp_tunnel_header_offset
            }
            ZCPacketType::WG => {
                self.packet_type
                    .get_packet_offsets()
                    .wg_tunnel_header_offset
            }
            ZCPacketType::DummyTunnel => {
                self.packet_type
                    .get_packet_offsets()
                    .dummy_tunnel_header_offset
            }
            ZCPacketType::NIC => unreachable!(),
        };

        tracing::trace!(?self.packet_type, ?target_packet_type, ?new_offset, "convert zc packet type");

        if new_offset == INVALID_OFFSET {
            // copy peer manager header and payload to new buffer
            let tunnel_payload = self.tunnel_payload();
            let new_pm_offset = target_packet_type
                .get_packet_offsets()
                .peer_manager_header_offset;
            let mut buf = BytesMut::with_capacity(new_pm_offset + tunnel_payload.len());
            unsafe { buf.set_len(new_pm_offset) };
            buf.extend_from_slice(tunnel_payload);
            let mut packet = Self::new_from_buf(buf, target_packet_type);
            packet.flow_key = self.flow_key;
            packet.flow_hash = self.flow_hash;
            packet.l4_mux_meta = self.l4_mux_meta;
            packet.aqm_flags = self.aqm_flags;
            packet.l4_mux_tun_generation = self.l4_mux_tun_generation;
            packet.batch = self.batch.take();
            packet.peer_session = self.peer_session.take();
            return packet;
        }

        self.inner.advance(new_offset);
        self.packet_type = target_packet_type;
        self
    }

    pub fn into_bytes(self) -> Bytes {
        debug_assert!(
            self.batch.is_none(),
            "expand RPC batch before serialization"
        );
        self.inner.freeze()
    }

    pub fn inner(self) -> BytesMut {
        self.inner
    }

    pub fn mut_inner(&mut self) -> &mut BytesMut {
        &mut self.inner
    }

    pub fn is_lossy(&self) -> bool {
        self.peer_manager_header()
            .map(|hdr| {
                // For FEC this byte is the envelope discriminator, not an
                // actual peer header. No other peer fields are inspected.
                let kind = hdr.packet_type;
                kind == PacketType::Data as u8
                    || kind == PacketType::L4MuxUdp as u8
                    || kind == FEC_SOURCE_KIND
                    || kind & FEC_KIND_MASK == FEC_REPAIR_KIND
            })
            .unwrap_or(false)
    }

    pub fn foreign_network_hdr(&self) -> Option<&ForeignNetworkPacketHeader> {
        if self.peer_manager_header().unwrap().packet_type == PacketType::ForeignNetworkPacket as u8
        {
            ForeignNetworkPacketHeader::ref_from_prefix(self.payload())
        } else {
            None
        }
    }

    pub fn foreign_network_inner_packet_type(&self) -> Option<u8> {
        self.foreign_network_inner_packet_info()
            .map(|(hdr, _)| hdr.packet_type)
    }

    pub fn foreign_network_inner_packet_info(&self) -> Option<(&PeerManagerHeader, usize)> {
        if self.peer_manager_header()?.packet_type != PacketType::ForeignNetworkPacket as u8 {
            return None;
        }

        let payload = self.payload();
        let hdr = ForeignNetworkPacketHeader::ref_from_prefix(payload)?;
        let inner_packet = payload.get(hdr.get_header_len()..)?;
        let peer_manager_header = PeerManagerHeader::ref_from_prefix(inner_packet)?;
        let payload_len = inner_packet.len() - PEER_MANAGER_HEADER_SIZE;
        Some((peer_manager_header, payload_len))
    }

    pub fn foreign_network_packet(mut self) -> Self {
        let batch = self.batch.take();
        let hdr = self.foreign_network_hdr().unwrap();
        let foreign_hdr_len = hdr.get_header_len();

        let mut packet = Self::new_from_buf(
            {
                self.inner.advance(foreign_hdr_len + self.payload_offset());
                self.inner
            },
            ZCPacketType::DummyTunnel,
        );
        packet.flow_key = self.flow_key;
        packet.flow_hash = self.flow_hash;
        packet.l4_mux_meta = self.l4_mux_meta;
        packet.aqm_flags = self.aqm_flags;
        packet.l4_mux_tun_generation = self.l4_mux_tun_generation;
        packet.batch = batch.map(|rest| {
            Box::new(
                (*rest)
                    .into_iter()
                    .map(Self::foreign_network_packet)
                    .collect(),
            )
        });
        packet
    }

    pub fn get_src_peer_id(&self) -> Option<u32> {
        self.peer_manager_header().map(|hdr| hdr.from_peer_id.get())
    }

    pub fn get_dst_peer_id(&self) -> Option<u32> {
        self.peer_manager_header().map(|hdr| hdr.to_peer_id.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "proxy-packet")]
    impl PeerManagerHeader {
        pub(crate) fn is_kcp_src_modified(&self) -> bool {
            self.packet_type == PacketType::DataWithKcpSrcModified as u8
        }

        pub(crate) fn is_quic_src_modified(&self) -> bool {
            self.packet_type == PacketType::DataWithQuicSrcModified as u8
        }

        #[allow(dead_code)]
        pub(crate) fn is_l4_mux_src_modified(&self) -> bool {
            self.packet_type == PacketType::DataWithL4MuxSrcModified as u8
        }
    }

    impl ZCPacket {
        fn tcp_tunnel_header(&self) -> Option<&TCPTunnelHeader> {
            let offset = self
                .packet_type
                .get_packet_offsets()
                .tcp_tunnel_header_offset;
            let bytes = self.bytes_from_offset(offset)?;
            TCPTunnelHeader::ref_from_prefix(bytes)
        }
    }

    #[cfg(feature = "aes-gcm")]
    #[test]
    fn rpc_batch_foreign_wrapping_preserves_each_wire_packet() {
        let packets: Vec<_> = (0u32..207)
            .map(|index| {
                let mut packet = ZCPacket::new_with_payload(&index.to_le_bytes());
                packet.fill_peer_manager_hdr(1, 2, PacketType::RpcReq as u8);
                packet
            })
            .collect();
        let expected: Vec<_> = packets
            .iter()
            .map(|packet| packet.tunnel_payload().to_vec())
            .collect();
        let mut batch = ZCPacket::batch(packets);
        let encryptor = crate::tunnel::encrypt::create_encryptor("aes-gcm", [1; 16], [2; 32]);
        batch
            .try_for_each_packet_mut(|packet| encryptor.encrypt(packet))
            .unwrap();
        let mut wrapped = ZCPacket::new_for_foreign_network(&"foreign".to_owned(), 2, &batch);
        wrapped.fill_peer_manager_hdr(10, 20, PacketType::ForeignNetworkPacket as u8);
        assert_eq!(wrapped.batch_len(), 207);
        for packet in wrapped.clone().into_batch() {
            let header = packet.peer_manager_header().unwrap();
            assert_eq!(header.from_peer_id.get(), 10);
            assert_eq!(header.to_peer_id.get(), 20);
            assert_eq!(
                packet.foreign_network_inner_packet_type(),
                Some(PacketType::RpcReq as u8)
            );
        }
        let restored: Vec<_> = wrapped
            .foreign_network_packet()
            .into_batch()
            .map(|mut packet| {
                assert!(packet.peer_manager_header().unwrap().is_encrypted());
                encryptor.decrypt(&mut packet).unwrap();
                packet
                    .convert_type(ZCPacketType::TCP)
                    .tunnel_payload()
                    .to_vec()
            })
            .collect();
        assert_eq!(restored, expected);
    }

    #[test]
    fn test_zc_packet() {
        let payload = b"hello world";
        let mut packet = ZCPacket::new_with_payload(payload);
        let peer_manager_header = packet.mut_peer_manager_header().unwrap();
        peer_manager_header.packet_type = PacketType::Data as u8;
        peer_manager_header.len.set(payload.len() as u32);

        let tcp_tunnel_header = packet.mut_tcp_tunnel_header().unwrap();
        tcp_tunnel_header.len.set(payload.len() as u32);

        // let udp_tunnel_header = packet.mut_udp_tunnel_header().unwrap();
        // udp_tunnel_header.conn_id = 1;
        // udp_tunnel_header.msg_type = 2;
        // udp_tunnel_header.len = payload.len() as u32;

        assert_eq!(packet.payload(), b"hello world");
        assert_eq!(packet.payload_len(), 11);
        println!("{:?}", packet.inner);

        let tcp_packet = packet.convert_type(ZCPacketType::TCP).into_bytes();
        assert_eq!(&tcp_packet[..1], b"\x0b");
        println!("{:?}", tcp_packet);
    }

    #[test]
    fn test_short_tcp_packet_header_access_is_safe() {
        let mut packet = ZCPacket::new_from_buf(BytesMut::from(&b"\x01"[..]), ZCPacketType::TCP);

        assert!(packet.peer_manager_header().is_none());
        assert!(packet.tcp_tunnel_header().is_none());
        assert!(packet.udp_tunnel_header().is_none());
        assert!(packet.mut_peer_manager_header().is_none());
        assert!(packet.mut_tcp_tunnel_header().is_none());
        assert!(packet.mut_udp_tunnel_header().is_none());
        assert!(packet.mut_wg_tunnel_header().is_none());
    }

    #[test]
    fn test_invalid_converted_header_offset_is_safe() {
        let mut packet = ZCPacket::new_from_buf(BytesMut::from(&b"\x01"[..]), ZCPacketType::UDP);

        assert!(packet.mut_wg_tunnel_header().is_none());
    }

    #[test]
    fn converts_compression_algo_none() {
        assert_eq!(
            CompressorAlgo::None,
            CompressorAlgo::try_from(CompressionAlgoPb::None).unwrap()
        );
        assert_eq!(
            CompressionAlgoPb::None,
            CompressionAlgoPb::try_from(CompressorAlgo::None).unwrap()
        );
    }

    #[test]
    fn converts_zstd_compression_algo_in_every_profile() {
        assert_eq!(
            CompressorAlgo::ZstdDefault,
            CompressorAlgo::try_from(CompressionAlgoPb::Zstd).unwrap()
        );
        assert_eq!(
            CompressionAlgoPb::Zstd,
            CompressionAlgoPb::try_from(CompressorAlgo::ZstdDefault).unwrap()
        );
        assert_eq!(
            Some(CompressorAlgo::ZstdDefault),
            CompressorTail { algo: 1 }.get_algo()
        );
    }

    #[test]
    fn converts_lzo_compression_algo_in_every_profile() {
        assert_eq!(
            CompressorAlgo::Lzo,
            CompressorAlgo::try_from(CompressionAlgoPb::Lzo).unwrap()
        );
        assert_eq!(
            CompressionAlgoPb::Lzo,
            CompressionAlgoPb::try_from(CompressorAlgo::Lzo).unwrap()
        );
        assert_eq!(
            Some(CompressorAlgo::Lzo),
            CompressorTail { algo: 2 }.get_algo()
        );
        assert_eq!(CompressorAlgo::Lzo.is_available(), cfg!(feature = "lzo"));
    }

    #[cfg(not(feature = "zstd"))]
    #[test]
    fn reports_zstd_as_unavailable_without_changing_vocabulary() {
        assert!(!CompressorAlgo::ZstdDefault.is_available());
        assert_eq!(
            CompressorAlgo::ZstdDefault.ensure_available().unwrap_err(),
            CompressionUnavailableError(CompressorAlgo::ZstdDefault)
        );
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn reports_zstd_as_available_when_compiled() {
        assert!(CompressorAlgo::ZstdDefault.is_available());
    }

    #[test]
    fn zc_packet_stays_under_large_err_threshold_and_preserves_l4_mux_metadata() {
        assert!(std::mem::size_of::<ZCPacket>() < 128);
        let mut pkt = ZCPacket::new_with_payload(b"l4mux");
        pkt.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
        assert!(!pkt.is_lossy());
        assert_eq!(pkt.l4_mux_shard_key(), None);
        assert!(!pkt.l4_mux_is_data());
        assert_eq!(pkt.flow_hash(), None);
        assert!(!pkt.is_aqm_droppable());
        let hash = std::num::NonZeroU32::new(0x1234_5678).unwrap();
        pkt.set_flow_hash(Some(hash));
        pkt.set_aqm_droppable(true);
        assert_eq!(pkt.flow_hash(), Some(hash));
        assert!(pkt.is_aqm_droppable());

        for key in [0u32, 1, 2, 63] {
            pkt.set_l4_mux_shard_key(Some(key));
            assert_eq!(pkt.l4_mux_shard_key(), Some(key));
        }
        pkt.set_l4_mux_is_data(true);
        assert!(pkt.l4_mux_is_data());
        pkt.set_l4_mux_shard_key(Some(1));
        assert!(pkt.l4_mux_is_data());
        pkt.set_l4_mux_tun_generation(std::num::NonZeroU64::new(42));
        assert_eq!(pkt.l4_mux_tun_generation(), Some(42));

        let converted = pkt.convert_type(ZCPacketType::WG);
        assert_eq!(converted.l4_mux_shard_key(), Some(1));
        assert!(converted.l4_mux_is_data());
        assert_eq!(converted.l4_mux_tun_generation(), Some(42));
        assert_eq!(converted.flow_hash(), Some(hash));
        assert!(converted.is_aqm_droppable());

        let foreign = ZCPacket::new_for_foreign_network(&"foreign".to_owned(), 2, &converted);
        assert_eq!(foreign.flow_hash(), Some(hash));
        assert!(foreign.is_aqm_droppable());
        let unwrapped = foreign.foreign_network_packet();
        assert_eq!(unwrapped.flow_hash(), Some(hash));
        assert!(unwrapped.is_aqm_droppable());

        let mut converted = converted;
        converted.set_l4_mux_shard_key(None);
        assert_eq!(converted.l4_mux_shard_key(), None);
        assert!(converted.l4_mux_is_data());

        let mut udp_pkt = ZCPacket::new_with_payload(b"udp");
        udp_pkt.fill_peer_manager_hdr(1, 2, PacketType::L4MuxUdp as u8);
        assert!(udp_pkt.is_lossy());
    }
}
