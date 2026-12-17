use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use bytes::{BufMut, Bytes, BytesMut};
use thiserror::Error;

use crate::packet::{PacketType, ZCPacket, ZCPacketType};

pub const L4_MUX_HEADER_LEN: usize = 16;
pub const L4_MUX_VERSION: u8 = 1;
pub const L4_MUX_MAX_DATA_CHUNK: usize = 16_256;
pub const L4_MUX_MAX_RX_DATA_CHUNK: usize = 16_384;
pub const L4_MUX_UDP_MAX_PAYLOAD: usize = 1_340;
pub const L4_MUX_UDP_MAX_DATAGRAM: usize = 65_507;
pub const L4_MUX_UDP_FRAG_HEADER_LEN: usize = 4;
pub const L4_MUX_UDP_FRAG_CHUNK_SIZE: usize = L4_MUX_UDP_MAX_PAYLOAD - L4_MUX_UDP_FRAG_HEADER_LEN;
pub const L4_MUX_UDP_MAX_FRAG_COUNT: usize = 50;
pub const L4_MUX_FLAG_FROM_RESPONDER: u16 = 0x0001;
pub const L4_MUX_FLAG_UDP_FRAG: u16 = 0x0002;
pub const L4_MUX_FLAG_TUN_ORIGIN: u16 = 0x0004;

const ADDR_TYPE_IPV4: u8 = 1;
const ADDR_TYPE_IPV6: u8 = 2;
const ADDR_TYPE_DOMAIN: u8 = 3;

const UDP_FAMILY_IPV4: u8 = 4;
const UDP_FAMILY_IPV6: u8 = 6;

const UDP_FLAG_REPLY_BIT: u8 = 0x01;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum L4MuxMsgType {
    Syn = 0x01,
    SynAck = 0x02,
    Data = 0x03,
    WindowUpdate = 0x04,
    Fin = 0x05,
    Rst = 0x06,
    UdpData = 0x10,
}

impl L4MuxMsgType {
    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            0x01 => Some(Self::Syn),
            0x02 => Some(Self::SynAck),
            0x03 => Some(Self::Data),
            0x04 => Some(Self::WindowUpdate),
            0x05 => Some(Self::Fin),
            0x06 => Some(Self::Rst),
            0x10 => Some(Self::UdpData),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum L4MuxErrorCode {
    NormalAbort = 0,
    ConnRefused = 1,
    DeniedPolicy = 2,
    WindowViolation = 3,
    Timeout = 4,
    StreamLimit = 5,
    UnsupportedVersion = 6,
    L4MuxDisabled = 7,
}

impl L4MuxErrorCode {
    pub fn from_u32(value: u32) -> Self {
        match value {
            0 => Self::NormalAbort,
            1 => Self::ConnRefused,
            2 => Self::DeniedPolicy,
            3 => Self::WindowViolation,
            4 => Self::Timeout,
            5 => Self::StreamLimit,
            6 => Self::UnsupportedVersion,
            7 => Self::L4MuxDisabled,
            _ => Self::NormalAbort,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L4MuxHeader {
    pub version: u8,
    pub msg_type: u8,
    pub flags: u16,
    pub stream_id: u32,
    pub window_delta_or_err_or_epoch: u32,
    pub payload_len: u16,
    pub reserved_or_port: u16,
}

impl L4MuxHeader {
    pub fn encode_into(&self, buf: &mut BytesMut) {
        buf.put_u8(self.version);
        buf.put_u8(self.msg_type);
        buf.put_u16(self.flags);
        buf.put_u32(self.stream_id);
        buf.put_u32(self.window_delta_or_err_or_epoch);
        buf.put_u16(self.payload_len);
        buf.put_u16(self.reserved_or_port);
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, L4MuxCodecError> {
        if bytes.len() < L4_MUX_HEADER_LEN {
            return Err(L4MuxCodecError::TruncatedHeader(bytes.len()));
        }
        Ok(Self {
            version: bytes[0],
            msg_type: bytes[1],
            flags: u16::from_be_bytes([bytes[2], bytes[3]]),
            stream_id: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            window_delta_or_err_or_epoch: u32::from_be_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11],
            ]),
            payload_len: u16::from_be_bytes([bytes[12], bytes[13]]),
            reserved_or_port: u16::from_be_bytes([bytes[14], bytes[15]]),
        })
    }

    #[inline]
    pub fn is_from_responder(&self) -> bool {
        (self.flags & L4_MUX_FLAG_FROM_RESPONDER) != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L4MuxTargetAddr {
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
    Domain(String),
}

impl From<IpAddr> for L4MuxTargetAddr {
    fn from(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::Ipv4(v4),
            IpAddr::V6(v6) => Self::Ipv6(v6),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L4MuxSyn {
    pub stream_id: u32,
    pub initial_rx_window: u32,
    pub initiator_epoch: u32,
    pub src_ip: IpAddr,
    pub src_port: u16,
    pub dst_addr: L4MuxTargetAddr,
    pub dst_port: u16,
    pub tun_origin: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L4MuxSynAck {
    pub stream_id: u32,
    pub initial_rx_window: u32,
    pub initiator_epoch: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L4MuxData {
    pub stream_id: u32,
    pub from_responder: bool,
    pub window_delta: u32,
    pub payload: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L4MuxWindowUpdate {
    pub stream_id: u32,
    pub from_responder: bool,
    pub window_delta: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L4MuxFin {
    pub stream_id: u32,
    pub from_responder: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L4MuxRst {
    pub stream_id: u32,
    pub from_responder: bool,
    pub error_code: L4MuxErrorCode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum L4MuxTcpFrame {
    Syn(L4MuxSyn),
    SynAck(L4MuxSynAck),
    Data(L4MuxData),
    WindowUpdate(L4MuxWindowUpdate),
    Fin(L4MuxFin),
    Rst(L4MuxRst),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct L4MuxUdpFragHeader {
    pub msg_id: u16,
    pub frag_idx: u8,
    pub frag_cnt: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L4MuxUdpFrame {
    pub assoc_id: u32,
    pub initiator_epoch: u32,
    pub is_reply: bool,
    pub src_addr: SocketAddr,
    pub dst_addr: SocketAddr,
    pub frag: Option<L4MuxUdpFragHeader>,
    pub payload: Bytes,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum L4MuxCodecError {
    #[error("L4Mux header truncated: {0} bytes")]
    TruncatedHeader(usize),
    #[error("L4Mux unsupported version {version} for msg_type 0x{msg_type:02x}")]
    UnsupportedVersion {
        version: u8,
        msg_type: u8,
        stream_id: u32,
    },
    #[error("L4Mux unknown message type 0x{0:02x}")]
    UnknownMsgType(u8),
    #[error("L4Mux payload length mismatch: header={header_len}, actual={actual_len}")]
    PayloadLengthMismatch {
        header_len: usize,
        actual_len: usize,
    },
    #[error("L4Mux invalid payload: {0}")]
    InvalidPayload(&'static str),
    #[error("L4Mux data payload exceeds max chunk: {0}")]
    DataChunkTooLarge(usize),
    #[error("L4Mux domain exceeds 255 bytes: {0}")]
    DomainTooLong(usize),
    #[error("L4Mux payload exceeds u16::MAX: {0}")]
    FrameTooLarge(usize),
}

fn push_ip_address(buf: &mut BytesMut, ip: IpAddr, ipv4_tag: u8, ipv6_tag: u8) {
    match ip {
        IpAddr::V4(v4) => {
            buf.put_u8(ipv4_tag);
            buf.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            buf.put_u8(ipv6_tag);
            buf.extend_from_slice(&v6.octets());
        }
    }
}

fn read_ip_address(
    bytes: &[u8],
    offset: &mut usize,
    ipv4_tag: u8,
    ipv6_tag: u8,
) -> Result<IpAddr, L4MuxCodecError> {
    let tag = *bytes
        .get(*offset)
        .ok_or(L4MuxCodecError::InvalidPayload("missing address family"))?;
    *offset += 1;
    if tag == ipv4_tag {
        let slice = bytes
            .get(*offset..*offset + 4)
            .ok_or(L4MuxCodecError::InvalidPayload("truncated IPv4 address"))?;
        *offset += 4;
        let octets: [u8; 4] = slice.try_into().expect("4 bytes");
        Ok(IpAddr::V4(Ipv4Addr::from(octets)))
    } else if tag == ipv6_tag {
        let slice = bytes
            .get(*offset..*offset + 16)
            .ok_or(L4MuxCodecError::InvalidPayload("truncated IPv6 address"))?;
        *offset += 16;
        let octets: [u8; 16] = slice.try_into().expect("16 bytes");
        Ok(IpAddr::V6(Ipv6Addr::from(octets)))
    } else {
        Err(L4MuxCodecError::InvalidPayload("unknown IP address family"))
    }
}

fn read_target_addr(bytes: &[u8], offset: &mut usize) -> Result<L4MuxTargetAddr, L4MuxCodecError> {
    let tag = *bytes
        .get(*offset)
        .ok_or(L4MuxCodecError::InvalidPayload("missing dst address type"))?;
    *offset += 1;
    match tag {
        ADDR_TYPE_IPV4 => {
            let slice = bytes
                .get(*offset..*offset + 4)
                .ok_or(L4MuxCodecError::InvalidPayload("truncated dst IPv4"))?;
            *offset += 4;
            let octets: [u8; 4] = slice.try_into().expect("4 bytes");
            Ok(L4MuxTargetAddr::Ipv4(Ipv4Addr::from(octets)))
        }
        ADDR_TYPE_IPV6 => {
            let slice = bytes
                .get(*offset..*offset + 16)
                .ok_or(L4MuxCodecError::InvalidPayload("truncated dst IPv6"))?;
            *offset += 16;
            let octets: [u8; 16] = slice.try_into().expect("16 bytes");
            Ok(L4MuxTargetAddr::Ipv6(Ipv6Addr::from(octets)))
        }
        ADDR_TYPE_DOMAIN => {
            let domain_len = *bytes
                .get(*offset)
                .ok_or(L4MuxCodecError::InvalidPayload("missing domain length"))?
                as usize;
            *offset += 1;
            if domain_len == 0 {
                return Err(L4MuxCodecError::InvalidPayload("empty domain"));
            }
            let domain_bytes = bytes
                .get(*offset..*offset + domain_len)
                .ok_or(L4MuxCodecError::InvalidPayload("truncated domain"))?;
            *offset += domain_len;
            let domain = std::str::from_utf8(domain_bytes)
                .map_err(|_| L4MuxCodecError::InvalidPayload("invalid UTF-8 domain"))?;
            Ok(L4MuxTargetAddr::Domain(domain.to_owned()))
        }
        _ => Err(L4MuxCodecError::InvalidPayload("unknown dst address type")),
    }
}

fn target_addr_wire_len(addr: &L4MuxTargetAddr) -> Result<usize, L4MuxCodecError> {
    match addr {
        L4MuxTargetAddr::Ipv4(_) => Ok(1 + 4),
        L4MuxTargetAddr::Ipv6(_) => Ok(1 + 16),
        L4MuxTargetAddr::Domain(domain) => {
            let len = domain.len();
            if len == 0 {
                return Err(L4MuxCodecError::InvalidPayload("empty domain"));
            }
            if len > u8::MAX as usize {
                return Err(L4MuxCodecError::DomainTooLong(len));
            }
            Ok(1 + 1 + len)
        }
    }
}

fn ip_wire_len(ip: IpAddr) -> usize {
    match ip {
        IpAddr::V4(_) => 1 + 4,
        IpAddr::V6(_) => 1 + 16,
    }
}

fn new_zc_packet_buf(packet_type: PacketType, body_len: usize) -> (BytesMut, PacketType) {
    let payload_offset = ZCPacketType::NIC.get_packet_offsets().payload_offset;
    let mut buf = BytesMut::with_capacity(payload_offset + L4_MUX_HEADER_LEN + body_len);
    buf.resize(payload_offset, 0);
    (buf, packet_type)
}

fn finalize_zc_packet(buf: BytesMut, packet_type: PacketType) -> ZCPacket {
    let mut packet = ZCPacket::new_from_buf(buf, ZCPacketType::NIC);
    packet.fill_peer_manager_hdr(0, 0, packet_type as u8);
    packet
}

impl L4MuxTcpFrame {
    #[allow(dead_code)]
    pub fn encode_to_bytes(&self) -> Result<Bytes, L4MuxCodecError> {
        let mut buf = BytesMut::new();
        self.encode_into(&mut buf)?;
        Ok(buf.freeze())
    }

    pub fn encode_to_zc_packet(&self) -> Result<ZCPacket, L4MuxCodecError> {
        let body_len = self.encoded_payload_len()?;
        let (mut buf, packet_type) = new_zc_packet_buf(PacketType::L4MuxTcp, body_len);
        self.encode_into(&mut buf)?;
        Ok(finalize_zc_packet(buf, packet_type))
    }

    /// Encodes a TCP `Data` frame directly from `payload` into a newly allocated
    /// [`ZCPacket`] buffer without an intermediate `Bytes::copy_from_slice` heap allocation.
    pub fn encode_data_slice_to_zc_packet(
        stream_id: u32,
        from_responder: bool,
        window_delta: u32,
        payload: &[u8],
    ) -> Result<ZCPacket, L4MuxCodecError> {
        if payload.len() > L4_MUX_MAX_DATA_CHUNK {
            return Err(L4MuxCodecError::DataChunkTooLarge(payload.len()));
        }
        let (mut buf, packet_type) = new_zc_packet_buf(PacketType::L4MuxTcp, payload.len());
        L4MuxHeader {
            version: L4_MUX_VERSION,
            msg_type: L4MuxMsgType::Data as u8,
            flags: if from_responder {
                L4_MUX_FLAG_FROM_RESPONDER
            } else {
                0
            },
            stream_id,
            window_delta_or_err_or_epoch: window_delta,
            payload_len: payload.len() as u16,
            reserved_or_port: 0,
        }
        .encode_into(&mut buf);
        buf.extend_from_slice(payload);
        Ok(finalize_zc_packet(buf, packet_type))
    }

    fn encoded_payload_len(&self) -> Result<usize, L4MuxCodecError> {
        match self {
            Self::Syn(syn) => {
                let len = 4 + 2 + target_addr_wire_len(&syn.dst_addr)? + ip_wire_len(syn.src_ip);
                if len > u16::MAX as usize {
                    return Err(L4MuxCodecError::FrameTooLarge(len));
                }
                Ok(len)
            }
            Self::SynAck(_) => Ok(4),
            Self::Data(data) => {
                if data.payload.len() > L4_MUX_MAX_DATA_CHUNK {
                    return Err(L4MuxCodecError::DataChunkTooLarge(data.payload.len()));
                }
                Ok(data.payload.len())
            }
            Self::WindowUpdate(_) | Self::Fin(_) | Self::Rst(_) => Ok(0),
        }
    }

    pub fn encode_into(&self, buf: &mut BytesMut) -> Result<(), L4MuxCodecError> {
        let payload_len = self.encoded_payload_len()?;
        buf.reserve(L4_MUX_HEADER_LEN + payload_len);
        match self {
            Self::Syn(syn) => {
                L4MuxHeader {
                    version: L4_MUX_VERSION,
                    msg_type: L4MuxMsgType::Syn as u8,
                    flags: if syn.tun_origin {
                        L4_MUX_FLAG_TUN_ORIGIN
                    } else {
                        0
                    },
                    stream_id: syn.stream_id,
                    window_delta_or_err_or_epoch: syn.initial_rx_window,
                    payload_len: payload_len as u16,
                    reserved_or_port: syn.src_port,
                }
                .encode_into(buf);
                buf.put_u32(syn.initiator_epoch);
                buf.put_u16(syn.dst_port);
                match &syn.dst_addr {
                    L4MuxTargetAddr::Ipv4(v4) => {
                        buf.put_u8(ADDR_TYPE_IPV4);
                        buf.extend_from_slice(&v4.octets());
                    }
                    L4MuxTargetAddr::Ipv6(v6) => {
                        buf.put_u8(ADDR_TYPE_IPV6);
                        buf.extend_from_slice(&v6.octets());
                    }
                    L4MuxTargetAddr::Domain(domain) => {
                        buf.put_u8(ADDR_TYPE_DOMAIN);
                        buf.put_u8(domain.len() as u8);
                        buf.extend_from_slice(domain.as_bytes());
                    }
                }
                push_ip_address(buf, syn.src_ip, ADDR_TYPE_IPV4, ADDR_TYPE_IPV6);
            }
            Self::SynAck(ack) => {
                L4MuxHeader {
                    version: L4_MUX_VERSION,
                    msg_type: L4MuxMsgType::SynAck as u8,
                    flags: L4_MUX_FLAG_FROM_RESPONDER,
                    stream_id: ack.stream_id,
                    window_delta_or_err_or_epoch: ack.initial_rx_window,
                    payload_len: 4,
                    reserved_or_port: 0,
                }
                .encode_into(buf);
                buf.put_u32(ack.initiator_epoch);
            }
            Self::Data(data) => {
                L4MuxHeader {
                    version: L4_MUX_VERSION,
                    msg_type: L4MuxMsgType::Data as u8,
                    flags: if data.from_responder {
                        L4_MUX_FLAG_FROM_RESPONDER
                    } else {
                        0
                    },
                    stream_id: data.stream_id,
                    window_delta_or_err_or_epoch: data.window_delta,
                    payload_len: data.payload.len() as u16,
                    reserved_or_port: 0,
                }
                .encode_into(buf);
                buf.extend_from_slice(&data.payload);
            }
            Self::WindowUpdate(wu) => {
                L4MuxHeader {
                    version: L4_MUX_VERSION,
                    msg_type: L4MuxMsgType::WindowUpdate as u8,
                    flags: if wu.from_responder {
                        L4_MUX_FLAG_FROM_RESPONDER
                    } else {
                        0
                    },
                    stream_id: wu.stream_id,
                    window_delta_or_err_or_epoch: wu.window_delta,
                    payload_len: 0,
                    reserved_or_port: 0,
                }
                .encode_into(buf);
            }
            Self::Fin(fin) => {
                L4MuxHeader {
                    version: L4_MUX_VERSION,
                    msg_type: L4MuxMsgType::Fin as u8,
                    flags: if fin.from_responder {
                        L4_MUX_FLAG_FROM_RESPONDER
                    } else {
                        0
                    },
                    stream_id: fin.stream_id,
                    window_delta_or_err_or_epoch: 0,
                    payload_len: 0,
                    reserved_or_port: 0,
                }
                .encode_into(buf);
            }
            Self::Rst(rst) => {
                L4MuxHeader {
                    version: L4_MUX_VERSION,
                    msg_type: L4MuxMsgType::Rst as u8,
                    flags: if rst.from_responder {
                        L4_MUX_FLAG_FROM_RESPONDER
                    } else {
                        0
                    },
                    stream_id: rst.stream_id,
                    window_delta_or_err_or_epoch: rst.error_code as u32,
                    payload_len: 0,
                    reserved_or_port: 0,
                }
                .encode_into(buf);
            }
        }
        Ok(())
    }

    pub fn decode_bytes(bytes: Bytes) -> Result<Self, L4MuxCodecError> {
        let header = L4MuxHeader::decode(&bytes)?;
        if header.version != L4_MUX_VERSION {
            return Err(L4MuxCodecError::UnsupportedVersion {
                version: header.version,
                msg_type: header.msg_type,
                stream_id: header.stream_id,
            });
        }
        let expected_len = usize::from(header.payload_len);
        let actual_len = bytes.len() - L4_MUX_HEADER_LEN;
        if expected_len != actual_len {
            return Err(L4MuxCodecError::PayloadLengthMismatch {
                header_len: expected_len,
                actual_len,
            });
        }
        let payload = bytes.slice(L4_MUX_HEADER_LEN..);
        let from_responder = header.is_from_responder();
        match L4MuxMsgType::from_u8(header.msg_type) {
            Some(L4MuxMsgType::Syn) => {
                if payload.len() < 4 + 2 + 1 + 1 {
                    return Err(L4MuxCodecError::InvalidPayload("Syn payload too short"));
                }
                let initiator_epoch =
                    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                let dst_port = u16::from_be_bytes([payload[4], payload[5]]);
                let mut offset = 6;
                let dst_addr = read_target_addr(&payload, &mut offset)?;
                let src_ip =
                    read_ip_address(&payload, &mut offset, ADDR_TYPE_IPV4, ADDR_TYPE_IPV6)?;
                if offset != payload.len() {
                    return Err(L4MuxCodecError::InvalidPayload("trailing bytes in Syn"));
                }
                Ok(Self::Syn(L4MuxSyn {
                    stream_id: header.stream_id,
                    initial_rx_window: header.window_delta_or_err_or_epoch,
                    initiator_epoch,
                    src_ip,
                    src_port: header.reserved_or_port,
                    dst_addr,
                    dst_port,
                    tun_origin: (header.flags & L4_MUX_FLAG_TUN_ORIGIN) != 0,
                }))
            }
            Some(L4MuxMsgType::SynAck) => {
                if payload.len() != 4 {
                    return Err(L4MuxCodecError::InvalidPayload("SynAck payload must be 4B"));
                }
                let initiator_epoch =
                    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                Ok(Self::SynAck(L4MuxSynAck {
                    stream_id: header.stream_id,
                    initial_rx_window: header.window_delta_or_err_or_epoch,
                    initiator_epoch,
                }))
            }
            Some(L4MuxMsgType::Data) => {
                if payload.len() > L4_MUX_MAX_RX_DATA_CHUNK {
                    return Err(L4MuxCodecError::DataChunkTooLarge(payload.len()));
                }
                Ok(Self::Data(L4MuxData {
                    stream_id: header.stream_id,
                    from_responder,
                    window_delta: header.window_delta_or_err_or_epoch,
                    payload,
                }))
            }
            Some(L4MuxMsgType::WindowUpdate) => {
                if !payload.is_empty() {
                    return Err(L4MuxCodecError::InvalidPayload(
                        "WindowUpdate must have empty payload",
                    ));
                }
                Ok(Self::WindowUpdate(L4MuxWindowUpdate {
                    stream_id: header.stream_id,
                    from_responder,
                    window_delta: header.window_delta_or_err_or_epoch,
                }))
            }
            Some(L4MuxMsgType::Fin) => {
                if !payload.is_empty() {
                    return Err(L4MuxCodecError::InvalidPayload(
                        "Fin must have empty payload",
                    ));
                }
                Ok(Self::Fin(L4MuxFin {
                    stream_id: header.stream_id,
                    from_responder,
                }))
            }
            Some(L4MuxMsgType::Rst) => {
                if !payload.is_empty() {
                    return Err(L4MuxCodecError::InvalidPayload(
                        "Rst must have empty payload",
                    ));
                }
                Ok(Self::Rst(L4MuxRst {
                    stream_id: header.stream_id,
                    from_responder,
                    error_code: L4MuxErrorCode::from_u32(header.window_delta_or_err_or_epoch),
                }))
            }
            Some(L4MuxMsgType::UdpData) | None => {
                Err(L4MuxCodecError::UnknownMsgType(header.msg_type))
            }
        }
    }

    #[allow(dead_code)]
    pub fn decode_slice(bytes: &[u8]) -> Result<Self, L4MuxCodecError> {
        Self::decode_bytes(Bytes::copy_from_slice(bytes))
    }
}

impl L4MuxUdpFrame {
    pub fn encoded_payload_len(&self) -> Result<usize, L4MuxCodecError> {
        let frag_len = if self.frag.is_some() {
            L4_MUX_UDP_FRAG_HEADER_LEN
        } else {
            0
        };
        let len = 1
            + 2
            + ip_wire_len(self.dst_addr.ip())
            + ip_wire_len(self.src_addr.ip())
            + frag_len
            + self.payload.len();
        if len > u16::MAX as usize {
            return Err(L4MuxCodecError::FrameTooLarge(len));
        }
        Ok(len)
    }

    #[allow(dead_code)]
    pub fn encode_to_bytes(&self) -> Result<Bytes, L4MuxCodecError> {
        let mut buf = BytesMut::new();
        self.encode_into(&mut buf)?;
        Ok(buf.freeze())
    }

    pub fn encode_to_zc_packet(&self) -> Result<ZCPacket, L4MuxCodecError> {
        let body_len = self.encoded_payload_len()?;
        let (mut buf, packet_type) = new_zc_packet_buf(PacketType::L4MuxUdp, body_len);
        self.encode_into(&mut buf)?;
        Ok(finalize_zc_packet(buf, packet_type))
    }

    pub fn encode_udp_fragments(
        assoc_id: u32,
        initiator_epoch: u32,
        is_reply: bool,
        src_addr: SocketAddr,
        dst_addr: SocketAddr,
        payload: Bytes,
        msg_id: u16,
    ) -> Result<Vec<ZCPacket>, L4MuxCodecError> {
        if payload.len() > L4_MUX_UDP_MAX_DATAGRAM {
            return Err(L4MuxCodecError::FrameTooLarge(payload.len()));
        }
        if payload.len() <= L4_MUX_UDP_MAX_PAYLOAD {
            let frame = Self {
                assoc_id,
                initiator_epoch,
                is_reply,
                src_addr,
                dst_addr,
                frag: None,
                payload,
            };
            return Ok(vec![frame.encode_to_zc_packet()?]);
        }
        let chunks: Vec<&[u8]> = payload.chunks(L4_MUX_UDP_FRAG_CHUNK_SIZE).collect();
        if chunks.len() > L4_MUX_UDP_MAX_FRAG_COUNT {
            return Err(L4MuxCodecError::FrameTooLarge(payload.len()));
        }
        let frag_cnt = chunks.len() as u8;
        let mut packets = Vec::with_capacity(chunks.len());
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let frame = Self {
                assoc_id,
                initiator_epoch,
                is_reply,
                src_addr,
                dst_addr,
                frag: Some(L4MuxUdpFragHeader {
                    msg_id,
                    frag_idx: idx as u8,
                    frag_cnt,
                }),
                payload: payload.slice_ref(chunk),
            };
            packets.push(frame.encode_to_zc_packet()?);
        }
        Ok(packets)
    }

    pub fn encode_into(&self, buf: &mut BytesMut) -> Result<(), L4MuxCodecError> {
        let payload_len = self.encoded_payload_len()?;
        buf.reserve(L4_MUX_HEADER_LEN + payload_len);
        L4MuxHeader {
            version: L4_MUX_VERSION,
            msg_type: L4MuxMsgType::UdpData as u8,
            flags: if self.frag.is_some() {
                L4_MUX_FLAG_UDP_FRAG
            } else {
                0
            },
            stream_id: self.assoc_id,
            window_delta_or_err_or_epoch: self.initiator_epoch,
            payload_len: payload_len as u16,
            reserved_or_port: self.dst_addr.port(),
        }
        .encode_into(buf);
        buf.put_u8(if self.is_reply { UDP_FLAG_REPLY_BIT } else { 0 });
        buf.put_u16(self.src_addr.port());
        push_ip_address(buf, self.dst_addr.ip(), UDP_FAMILY_IPV4, UDP_FAMILY_IPV6);
        push_ip_address(buf, self.src_addr.ip(), UDP_FAMILY_IPV4, UDP_FAMILY_IPV6);
        if let Some(frag) = self.frag {
            buf.put_u16(frag.msg_id);
            buf.put_u8(frag.frag_idx);
            buf.put_u8(frag.frag_cnt);
        }
        buf.extend_from_slice(&self.payload);
        Ok(())
    }

    pub fn decode_bytes(bytes: Bytes) -> Result<Self, L4MuxCodecError> {
        let header = L4MuxHeader::decode(&bytes)?;
        if header.version != L4_MUX_VERSION {
            return Err(L4MuxCodecError::UnsupportedVersion {
                version: header.version,
                msg_type: header.msg_type,
                stream_id: header.stream_id,
            });
        }
        if header.msg_type != L4MuxMsgType::UdpData as u8 {
            return Err(L4MuxCodecError::UnknownMsgType(header.msg_type));
        }
        let expected_len = usize::from(header.payload_len);
        let actual_len = bytes.len() - L4_MUX_HEADER_LEN;
        if expected_len != actual_len {
            return Err(L4MuxCodecError::PayloadLengthMismatch {
                header_len: expected_len,
                actual_len,
            });
        }
        let payload = bytes.slice(L4_MUX_HEADER_LEN..);
        if payload.len() < 1 + 2 + 5 + 5 {
            return Err(L4MuxCodecError::InvalidPayload("UdpData payload too short"));
        }
        let flags_byte = payload[0];
        let is_reply = (flags_byte & UDP_FLAG_REPLY_BIT) != 0;
        let src_port = u16::from_be_bytes([payload[1], payload[2]]);
        let mut offset = 3;
        let dst_ip = read_ip_address(&payload, &mut offset, UDP_FAMILY_IPV4, UDP_FAMILY_IPV6)?;
        let src_ip = read_ip_address(&payload, &mut offset, UDP_FAMILY_IPV4, UDP_FAMILY_IPV6)?;
        let (frag, udp_payload) = if (header.flags & L4_MUX_FLAG_UDP_FRAG) != 0 {
            if payload.len() < offset + L4_MUX_UDP_FRAG_HEADER_LEN {
                return Err(L4MuxCodecError::InvalidPayload(
                    "UdpData fragment header truncated",
                ));
            }
            let msg_id = u16::from_be_bytes([payload[offset], payload[offset + 1]]);
            let frag_idx = payload[offset + 2];
            let frag_cnt = payload[offset + 3];
            if frag_cnt < 2
                || usize::from(frag_cnt) > L4_MUX_UDP_MAX_FRAG_COUNT
                || frag_idx >= frag_cnt
            {
                return Err(L4MuxCodecError::InvalidPayload(
                    "invalid UdpData fragment header",
                ));
            }
            let chunk = payload.slice(offset + L4_MUX_UDP_FRAG_HEADER_LEN..);
            if chunk.len() > L4_MUX_UDP_FRAG_CHUNK_SIZE {
                return Err(L4MuxCodecError::InvalidPayload(
                    "UdpData fragment exceeds max chunk size",
                ));
            }
            (
                Some(L4MuxUdpFragHeader {
                    msg_id,
                    frag_idx,
                    frag_cnt,
                }),
                chunk,
            )
        } else {
            (None, payload.slice(offset..))
        };
        Ok(Self {
            assoc_id: header.stream_id,
            initiator_epoch: header.window_delta_or_err_or_epoch,
            is_reply,
            src_addr: SocketAddr::new(src_ip, src_port),
            dst_addr: SocketAddr::new(dst_ip, header.reserved_or_port),
            frag,
            payload: udp_payload,
        })
    }

    #[allow(dead_code)]
    pub fn decode_slice(bytes: &[u8]) -> Result<Self, L4MuxCodecError> {
        Self::decode_bytes(Bytes::copy_from_slice(bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_frames_roundtrip_across_all_opcodes_and_address_types() {
        let frames = vec![
            L4MuxTcpFrame::Syn(L4MuxSyn {
                stream_id: 42,
                initial_rx_window: 1_048_576,
                initiator_epoch: 0x1234_5678,
                src_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)),
                src_port: 51000,
                dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(198, 51, 100, 20)),
                dst_port: 443,
                tun_origin: false,
            }),
            L4MuxTcpFrame::Syn(L4MuxSyn {
                stream_id: 43,
                initial_rx_window: 524_288,
                initiator_epoch: 0xdead_beef,
                src_ip: IpAddr::V6("2001:db8::1".parse().unwrap()),
                src_port: 51001,
                dst_addr: L4MuxTargetAddr::Ipv6("2001:db8::2".parse().unwrap()),
                dst_port: 8080,
                tun_origin: false,
            }),
            L4MuxTcpFrame::Syn(L4MuxSyn {
                stream_id: 44,
                initial_rx_window: 1_048_576,
                initiator_epoch: 99,
                src_ip: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 11)),
                src_port: 51002,
                dst_addr: L4MuxTargetAddr::Domain("service.example.com".to_owned()),
                dst_port: 8443,
                tun_origin: false,
            }),
            L4MuxTcpFrame::Syn(L4MuxSyn {
                stream_id: 45,
                initial_rx_window: 4_194_304,
                initiator_epoch: 100,
                src_ip: IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1)),
                src_port: 54321,
                dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::new(198, 51, 100, 2)),
                dst_port: 1111,
                tun_origin: true,
            }),
            L4MuxTcpFrame::SynAck(L4MuxSynAck {
                stream_id: 42,
                initial_rx_window: 1_048_576,
                initiator_epoch: 0x1234_5678,
            }),
            L4MuxTcpFrame::Data(L4MuxData {
                stream_id: 42,
                from_responder: false,
                window_delta: 262_144,
                payload: Bytes::from_static(b"hello-l4-mux-payload"),
            }),
            L4MuxTcpFrame::Data(L4MuxData {
                stream_id: 42,
                from_responder: true,
                window_delta: 0,
                payload: Bytes::from(vec![0xAB; L4_MUX_MAX_DATA_CHUNK]),
            }),
            L4MuxTcpFrame::WindowUpdate(L4MuxWindowUpdate {
                stream_id: 42,
                from_responder: true,
                window_delta: 262_144,
            }),
            L4MuxTcpFrame::Fin(L4MuxFin {
                stream_id: 42,
                from_responder: false,
            }),
            L4MuxTcpFrame::Rst(L4MuxRst {
                stream_id: 42,
                from_responder: true,
                error_code: L4MuxErrorCode::L4MuxDisabled,
            }),
        ];

        for frame in frames {
            let encoded = frame.encode_to_bytes().unwrap();
            let decoded = L4MuxTcpFrame::decode_bytes(encoded).unwrap();
            assert_eq!(decoded, frame);

            let pkt = frame.encode_to_zc_packet().unwrap();
            assert_eq!(
                pkt.peer_manager_header().unwrap().packet_type,
                PacketType::L4MuxTcp as u8
            );
            let decoded_pkt = L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap();
            assert_eq!(decoded_pkt, frame);
        }
    }

    #[test]
    fn udp_frame_roundtrips_ipv4_and_ipv6() {
        let frames = vec![
            L4MuxUdpFrame {
                assoc_id: 7,
                initiator_epoch: 0xAABB_CCDD,
                is_reply: false,
                src_addr: "192.0.2.5:50000".parse().unwrap(),
                dst_addr: "198.51.100.8:53".parse().unwrap(),
                frag: None,
                payload: Bytes::from_static(b"dns-query"),
            },
            L4MuxUdpFrame {
                assoc_id: 8,
                initiator_epoch: 0x1122_3344,
                is_reply: true,
                src_addr: "[2001:db8::5]:53".parse().unwrap(),
                dst_addr: "[2001:db8::1]:50001".parse().unwrap(),
                frag: None,
                payload: Bytes::from(vec![0x55; L4_MUX_UDP_MAX_PAYLOAD]),
            },
        ];

        for frame in frames {
            let encoded = frame.encode_to_bytes().unwrap();
            let decoded = L4MuxUdpFrame::decode_bytes(encoded).unwrap();
            assert_eq!(decoded, frame);

            let pkt = frame.encode_to_zc_packet().unwrap();
            assert_eq!(
                pkt.peer_manager_header().unwrap().packet_type,
                PacketType::L4MuxUdp as u8
            );
            let decoded_pkt = L4MuxUdpFrame::decode_slice(pkt.payload()).unwrap();
            assert_eq!(decoded_pkt, frame);
        }
    }

    #[test]
    fn udp_fragment_encoding_splits_oversized_datagrams_and_roundtrips() {
        let small = Bytes::from(vec![0x11; L4_MUX_UDP_MAX_PAYLOAD]);
        let small_pkts = L4MuxUdpFrame::encode_udp_fragments(
            1,
            2,
            false,
            "192.0.2.5:5000".parse().unwrap(),
            "198.51.100.8:53".parse().unwrap(),
            small.clone(),
            7,
        )
        .unwrap();
        assert_eq!(small_pkts.len(), 1);
        let decoded_small = L4MuxUdpFrame::decode_slice(small_pkts[0].payload()).unwrap();
        assert_eq!(decoded_small.frag, None);
        assert_eq!(decoded_small.payload, small);

        for total_len in [1_900usize, 4_096usize, L4_MUX_UDP_MAX_DATAGRAM] {
            let payload = Bytes::from((0..total_len).map(|i| (i & 0xff) as u8).collect::<Vec<_>>());
            let pkts = L4MuxUdpFrame::encode_udp_fragments(
                9,
                0xCAFE_BABE,
                true,
                "198.51.100.8:53".parse().unwrap(),
                "192.0.2.5:5000".parse().unwrap(),
                payload.clone(),
                42,
            )
            .unwrap();
            assert!(pkts.len() >= 2 && pkts.len() <= L4_MUX_UDP_MAX_FRAG_COUNT);

            let mut reassembled = Vec::with_capacity(total_len);
            for (idx, pkt) in pkts.iter().enumerate() {
                assert!(
                    pkt.payload().len()
                        <= L4_MUX_HEADER_LEN + 1 + 2 + 5 + 5 + L4_MUX_UDP_MAX_PAYLOAD
                );
                let decoded = L4MuxUdpFrame::decode_slice(pkt.payload()).unwrap();
                let frag = decoded.frag.expect("fragment header must be present");
                assert_eq!(frag.msg_id, 42);
                assert_eq!(frag.frag_idx, idx as u8);
                assert_eq!(frag.frag_cnt, pkts.len() as u8);
                reassembled.extend_from_slice(&decoded.payload);
            }
            assert_eq!(reassembled, payload.as_ref());
        }

        assert!(matches!(
            L4MuxUdpFrame::encode_udp_fragments(
                1,
                2,
                false,
                "192.0.2.5:5000".parse().unwrap(),
                "198.51.100.8:53".parse().unwrap(),
                Bytes::from(vec![0u8; L4_MUX_UDP_MAX_DATAGRAM + 1]),
                1,
            ),
            Err(L4MuxCodecError::FrameTooLarge(_))
        ));
    }

    #[test]
    fn malformed_and_unknown_version_frames_are_rejected() {
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(&[0u8; 15]),
            Err(L4MuxCodecError::TruncatedHeader(15))
        ));

        let mut bad_ver = L4MuxTcpFrame::Syn(L4MuxSyn {
            stream_id: 9,
            initial_rx_window: 1024,
            initiator_epoch: 1,
            src_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            src_port: 1000,
            dst_addr: L4MuxTargetAddr::Ipv4(Ipv4Addr::LOCALHOST),
            dst_port: 80,
            tun_origin: false,
        })
        .encode_to_bytes()
        .unwrap()
        .to_vec();
        bad_ver[0] = 99;
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(&bad_ver),
            Err(L4MuxCodecError::UnsupportedVersion {
                version: 99,
                msg_type: 0x01,
                stream_id: 9,
            })
        ));

        let mut mismatched_len = L4MuxTcpFrame::Fin(L4MuxFin {
            stream_id: 1,
            from_responder: false,
        })
        .encode_to_bytes()
        .unwrap()
        .to_vec();
        mismatched_len.push(0xFF);
        assert!(matches!(
            L4MuxTcpFrame::decode_slice(&mismatched_len),
            Err(L4MuxCodecError::PayloadLengthMismatch {
                header_len: 0,
                actual_len: 1,
            })
        ));

        let oversized = L4MuxTcpFrame::Data(L4MuxData {
            stream_id: 1,
            from_responder: false,
            window_delta: 0,
            payload: Bytes::from(vec![0u8; L4_MUX_MAX_DATA_CHUNK + 1]),
        });
        assert!(matches!(
            oversized.encode_to_bytes(),
            Err(L4MuxCodecError::DataChunkTooLarge(_))
        ));
    }

    #[test]
    fn max_data_chunk_fits_single_tls13_plaintext_record_with_all_headers() {
        assert_eq!(L4_MUX_MAX_DATA_CHUNK, 16_256);
        let max_1x_aead_record = L4_MUX_MAX_DATA_CHUNK
            + L4_MUX_HEADER_LEN
            + crate::packet::PEER_MANAGER_HEADER_SIZE
            + crate::packet::TCP_TUNNEL_HEADER_SIZE;
        assert!(max_1x_aead_record <= 16_384);

        let standard_aead_tail_bytes = 28;
        let max_2x_aead_record = max_1x_aead_record + standard_aead_tail_bytes;
        assert!(max_2x_aead_record <= 16_384);
    }

    #[test]
    fn legacy_v4_0_0_4_rx_16384_data_chunk_decodes_while_tx_caps_at_16256() {
        assert_eq!(L4_MUX_MAX_RX_DATA_CHUNK, 16_384);

        let oversized_tx = L4MuxTcpFrame::Data(L4MuxData {
            stream_id: 7,
            from_responder: false,
            window_delta: 0,
            payload: Bytes::from(vec![0xCD; L4_MUX_MAX_DATA_CHUNK + 1]),
        });
        assert!(matches!(
            oversized_tx.encode_to_bytes(),
            Err(L4MuxCodecError::DataChunkTooLarge(16_257))
        ));

        let mut legacy_wire = BytesMut::with_capacity(L4_MUX_HEADER_LEN + L4_MUX_MAX_RX_DATA_CHUNK);
        L4MuxHeader {
            version: L4_MUX_VERSION,
            msg_type: L4MuxMsgType::Data as u8,
            flags: L4_MUX_FLAG_FROM_RESPONDER,
            stream_id: 7,
            window_delta_or_err_or_epoch: 1024,
            payload_len: L4_MUX_MAX_RX_DATA_CHUNK as u16,
            reserved_or_port: 0,
        }
        .encode_into(&mut legacy_wire);
        legacy_wire.extend_from_slice(&vec![0xEF; L4_MUX_MAX_RX_DATA_CHUNK]);

        let decoded = L4MuxTcpFrame::decode_bytes(legacy_wire.freeze()).unwrap();
        match decoded {
            L4MuxTcpFrame::Data(data) => {
                assert_eq!(data.stream_id, 7);
                assert!(data.from_responder);
                assert_eq!(data.window_delta, 1024);
                assert_eq!(data.payload.len(), 16_384);
            }
            other => panic!("expected L4MuxTcpFrame::Data, got {other:?}"),
        }

        let mut too_large_rx =
            BytesMut::with_capacity(L4_MUX_HEADER_LEN + L4_MUX_MAX_RX_DATA_CHUNK + 1);
        L4MuxHeader {
            version: L4_MUX_VERSION,
            msg_type: L4MuxMsgType::Data as u8,
            flags: 0,
            stream_id: 7,
            window_delta_or_err_or_epoch: 0,
            payload_len: (L4_MUX_MAX_RX_DATA_CHUNK + 1) as u16,
            reserved_or_port: 0,
        }
        .encode_into(&mut too_large_rx);
        too_large_rx.extend_from_slice(&vec![0xEF; L4_MUX_MAX_RX_DATA_CHUNK + 1]);
        assert!(matches!(
            L4MuxTcpFrame::decode_bytes(too_large_rx.freeze()),
            Err(L4MuxCodecError::DataChunkTooLarge(16_385))
        ));
    }

    #[test]
    fn encode_data_slice_to_zc_packet_matches_frame_encoding_and_enforces_max_chunk() {
        let payload: Vec<u8> = (0..L4_MUX_MAX_DATA_CHUNK)
            .map(|idx| (idx & 0xff) as u8)
            .collect();
        for from_responder in [false, true] {
            let direct_pkt =
                L4MuxTcpFrame::encode_data_slice_to_zc_packet(42, from_responder, 65_536, &payload)
                    .unwrap();
            let legacy_pkt = L4MuxTcpFrame::Data(L4MuxData {
                stream_id: 42,
                from_responder,
                window_delta: 65_536,
                payload: Bytes::copy_from_slice(&payload),
            })
            .encode_to_zc_packet()
            .unwrap();

            assert_eq!(direct_pkt.into_bytes(), legacy_pkt.into_bytes());
        }

        let empty_pkt = L4MuxTcpFrame::encode_data_slice_to_zc_packet(9, false, 0, b"").unwrap();
        let decoded = L4MuxTcpFrame::decode_bytes(Bytes::copy_from_slice(empty_pkt.payload()))
            .expect("empty data slice packet must decode");
        assert_eq!(
            decoded,
            L4MuxTcpFrame::Data(L4MuxData {
                stream_id: 9,
                from_responder: false,
                window_delta: 0,
                payload: Bytes::new(),
            })
        );

        let too_big = vec![0xAA; L4_MUX_MAX_DATA_CHUNK + 1];
        assert_eq!(
            L4MuxTcpFrame::encode_data_slice_to_zc_packet(1, false, 0, &too_big).unwrap_err(),
            L4MuxCodecError::DataChunkTooLarge(L4_MUX_MAX_DATA_CHUNK + 1)
        );
    }
}
