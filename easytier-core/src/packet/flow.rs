//! Local IP flow metadata for unfragmented TCP and UDP packets, plus AQM flow hashing.

use std::{
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
};

use zerocopy::FromBytes;

use super::{
    ForeignNetworkPacketHeader, PEER_MANAGER_HEADER_SIZE, PacketType, PeerManagerHeader, ZCPacket,
    ip::{
        IP_PROTO_ICMP, IP_PROTO_ICMPV6, IP_PROTO_TCP, IP_PROTO_UDP, parse_icmp_echo_id,
        parse_ip_packet, parse_transport_ports,
    },
};

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
fn fnv_write_bytes(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(FNV_PRIME);
    }
}

#[inline]
fn fnv_write_u8(h: &mut u64, v: u8) {
    fnv_write_bytes(h, &[v]);
}

#[inline]
fn fnv_write_u16(h: &mut u64, v: u16) {
    fnv_write_bytes(h, &v.to_be_bytes());
}

#[inline]
fn fnv_write_u32(h: &mut u64, v: u32) {
    fnv_write_bytes(h, &v.to_be_bytes());
}

#[inline]
fn fnv_write_ip(h: &mut u64, ip: IpAddr) {
    match ip {
        IpAddr::V4(v4) => {
            fnv_write_u8(h, 4);
            fnv_write_bytes(h, &v4.octets());
        }
        IpAddr::V6(v6) => {
            fnv_write_u8(h, 6);
            fnv_write_bytes(h, &v6.octets());
        }
    }
}

#[inline]
fn fnv_finish_nonzero(h: u64) -> NonZeroU32 {
    let folded = ((h as u32) ^ ((h >> 32) as u32)).max(1);
    NonZeroU32::new(folded).unwrap()
}

fn hash_ip_ports(
    src_ip: IpAddr,
    dst_ip: IpAddr,
    protocol: u8,
    src_port: u16,
    dst_port: u16,
) -> NonZeroU32 {
    let mut h = FNV_OFFSET_BASIS;
    fnv_write_u8(&mut h, 1);
    fnv_write_ip(&mut h, src_ip);
    fnv_write_ip(&mut h, dst_ip);
    fnv_write_u16(&mut h, src_port);
    fnv_write_u16(&mut h, dst_port);
    fnv_write_u8(&mut h, protocol);
    fnv_finish_nonzero(h)
}

fn hash_ip_icmp(src_ip: IpAddr, dst_ip: IpAddr, protocol: u8, echo_id: u16) -> NonZeroU32 {
    let mut h = FNV_OFFSET_BASIS;
    fnv_write_u8(&mut h, 2);
    fnv_write_ip(&mut h, src_ip);
    fnv_write_ip(&mut h, dst_ip);
    fnv_write_u8(&mut h, protocol);
    fnv_write_u16(&mut h, echo_id);
    fnv_finish_nonzero(h)
}

fn hash_ip_proto(src_ip: IpAddr, dst_ip: IpAddr, protocol: u8) -> NonZeroU32 {
    let mut h = FNV_OFFSET_BASIS;
    fnv_write_u8(&mut h, 3);
    fnv_write_ip(&mut h, src_ip);
    fnv_write_ip(&mut h, dst_ip);
    fnv_write_u8(&mut h, protocol);
    fnv_finish_nonzero(h)
}

fn hash_l4_mux_tcp(stream_or_shard: Option<u32>, from_peer_id: u32, to_peer_id: u32) -> NonZeroU32 {
    let mut h = FNV_OFFSET_BASIS;
    fnv_write_u8(&mut h, 4);
    fnv_write_u8(&mut h, PacketType::L4MuxTcp as u8);
    fnv_write_u8(&mut h, u8::from(stream_or_shard.is_some()));
    fnv_write_u32(&mut h, stream_or_shard.unwrap_or(0));
    fnv_write_u32(&mut h, from_peer_id);
    fnv_write_u32(&mut h, to_peer_id);
    fnv_finish_nonzero(h)
}

fn hash_l4_mux_udp(from_peer_id: u32, to_peer_id: u32, assoc_id: u32) -> NonZeroU32 {
    let mut h = FNV_OFFSET_BASIS;
    fnv_write_u8(&mut h, 5);
    fnv_write_u8(&mut h, PacketType::L4MuxUdp as u8);
    fnv_write_u32(&mut h, from_peer_id);
    fnv_write_u32(&mut h, to_peer_id);
    fnv_write_u32(&mut h, assoc_id);
    fnv_finish_nonzero(h)
}

fn hash_pm_fallback(hdr: &PeerManagerHeader) -> NonZeroU32 {
    let mut h = FNV_OFFSET_BASIS;
    fnv_write_u8(&mut h, 6);
    fnv_write_u8(&mut h, hdr.packet_type);
    fnv_write_u32(&mut h, hdr.from_peer_id.get());
    fnv_write_u32(&mut h, hdr.to_peer_id.get());
    fnv_finish_nonzero(h)
}

pub(crate) fn hash_flow_key(fk: &FlowKey) -> NonZeroU32 {
    hash_ip_ports(
        fk.src.ip(),
        fk.dst.ip(),
        fk.protocol,
        fk.src.port(),
        fk.dst.port(),
    )
}

fn derive_hash_for_pm_header(
    hdr: &PeerManagerHeader,
    payload: &[u8],
    l4_mux_shard_key: Option<u32>,
) -> NonZeroU32 {
    let packet_type = hdr.packet_type;
    if packet_type == PacketType::Data as u8
        || packet_type == PacketType::DataWithKcpSrcModified as u8
        || packet_type == PacketType::DataWithQuicSrcModified as u8
        || packet_type == PacketType::DataWithL4MuxSrcModified as u8
    {
        if !hdr.is_encrypted()
            && !hdr.is_compressed()
            && let Some(parsed) = parse_ip_packet(payload)
        {
            if !parsed.is_fragment && parsed.has_valid_length {
                if (parsed.protocol == IP_PROTO_TCP || parsed.protocol == IP_PROTO_UDP)
                    && let Some((Some(sport), Some(dport))) =
                        parse_transport_ports(parsed.protocol, parsed.transport_payload)
                {
                    return hash_ip_ports(
                        parsed.src_ip,
                        parsed.dst_ip,
                        parsed.protocol,
                        sport,
                        dport,
                    );
                }
                if (parsed.protocol == IP_PROTO_ICMP || parsed.protocol == IP_PROTO_ICMPV6)
                    && let Some(echo_id) =
                        parse_icmp_echo_id(parsed.protocol, parsed.transport_payload)
                {
                    return hash_ip_icmp(parsed.src_ip, parsed.dst_ip, parsed.protocol, echo_id);
                }
            }
            return hash_ip_proto(parsed.src_ip, parsed.dst_ip, parsed.protocol);
        }
        return hash_pm_fallback(hdr);
    }

    if packet_type == PacketType::L4MuxTcp as u8 {
        let stream_or_shard = l4_mux_shard_key.or_else(|| {
            (!hdr.is_encrypted() && !hdr.is_compressed() && payload.len() >= 8)
                .then(|| u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]))
        });
        return hash_l4_mux_tcp(
            stream_or_shard,
            hdr.from_peer_id.get(),
            hdr.to_peer_id.get(),
        );
    }

    if packet_type == PacketType::L4MuxUdp as u8 {
        let assoc_id = if !hdr.is_encrypted() && !hdr.is_compressed() && payload.len() >= 8 {
            u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]])
        } else {
            0
        };
        return hash_l4_mux_udp(hdr.from_peer_id.get(), hdr.to_peer_id.get(), assoc_id);
    }

    hash_pm_fallback(hdr)
}

pub fn derive_aqm_flow_hash(packet: &ZCPacket) -> Option<NonZeroU32> {
    if let Some(hash) = packet.flow_hash() {
        return Some(hash);
    }
    if let Some(fk) = packet.flow_key() {
        return Some(hash_flow_key(&fk));
    }
    let hdr = packet.peer_manager_header()?;
    if hdr.packet_type == PacketType::ForeignNetworkPacket as u8 {
        if !hdr.is_encrypted()
            && !hdr.is_compressed()
            && let Some(fhdr) = ForeignNetworkPacketHeader::ref_from_prefix(packet.payload())
            && let Some(inner) = packet.payload().get(fhdr.get_header_len()..)
            && let Some(inner_hdr) = PeerManagerHeader::ref_from_prefix(inner)
            && let Some(inner_payload) = inner.get(PEER_MANAGER_HEADER_SIZE..)
        {
            return Some(derive_hash_for_pm_header(
                inner_hdr,
                inner_payload,
                packet.l4_mux_shard_key(),
            ));
        }
        return Some(hash_pm_fallback(hdr));
    }

    Some(derive_hash_for_pm_header(
        hdr,
        packet.payload(),
        packet.l4_mux_shard_key(),
    ))
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FlowKey {
    pub src: SocketAddr,
    pub dst: SocketAddr,
    pub protocol: u8,
}

pub(crate) fn parse_flow_key(packet: &ZCPacket) -> Option<FlowKey> {
    let parsed = parse_ip_packet(packet.payload())?;
    // Skip every actual fragment, including the first one with ports.
    if parsed.is_fragment || !parsed.has_valid_length {
        return None;
    }
    let (src_port, dst_port) = parse_transport_ports(parsed.protocol, parsed.transport_payload)?;
    Some(FlowKey {
        src: SocketAddr::new(parsed.src_ip, src_port?),
        dst: SocketAddr::new(parsed.dst_ip, dst_port?),
        protocol: parsed.protocol,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::{PacketType, ZCPacketType};

    fn ipv4(protocol: u8, flags: u16, id: u16) -> ZCPacket {
        let len = if protocol == 6 { 40 } else { 28 };
        let mut bytes = vec![0; len];
        bytes[0] = 0x45;
        bytes[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        bytes[4..6].copy_from_slice(&id.to_be_bytes());
        bytes[6..8].copy_from_slice(&flags.to_be_bytes());
        bytes[9] = protocol;
        bytes[12..16].copy_from_slice(&[10, 0, 0, 1]);
        bytes[16..20].copy_from_slice(&[10, 0, 0, 2]);
        bytes[20..24].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        packet(bytes)
    }

    fn packet(bytes: Vec<u8>) -> ZCPacket {
        let mut packet = ZCPacket::new_with_payload(&bytes);
        packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        packet
    }

    fn ipv6(fragment: Option<u16>) -> ZCPacket {
        let mut bytes = vec![0; if fragment.is_some() { 64 } else { 56 }];
        bytes[0] = 0x60;
        let len = (bytes.len() - 40) as u16;
        bytes[4..6].copy_from_slice(&len.to_be_bytes());
        bytes[6] = 0; // Hop-by-hop options before the transport/fragment header.
        bytes[23] = 1;
        bytes[39] = 2;
        bytes[40] = if fragment.is_some() { 44 } else { 17 };
        let offset = if let Some(flags) = fragment {
            bytes[48] = 17;
            bytes[50..52].copy_from_slice(&flags.to_be_bytes());
            bytes[52..56].copy_from_slice(&99u32.to_be_bytes());
            56
        } else {
            48
        };
        bytes[offset..offset + 4].copy_from_slice(&[0x12, 0x34, 0x56, 0x78]);
        packet(bytes)
    }

    #[test]
    fn identifies_ipv4_tcp_udp_and_ipv6_extension_headers() {
        let udp = parse_flow_key(&ipv4(17, 0, 0)).unwrap();
        assert_eq!(udp.src, "10.0.0.1:4660".parse().unwrap());
        assert_eq!(udp.dst, "10.0.0.2:22136".parse().unwrap());
        let tcp = parse_flow_key(&ipv4(6, 0, 0)).unwrap();
        assert_eq!(tcp.src, udp.src);
        assert_eq!(tcp.dst, udp.dst);
        assert_eq!(tcp.protocol, 6);
        assert_ne!(udp, tcp);
        assert_eq!(Some(udp), parse_flow_key(&ipv4(17, 0x4000, 0)));
        let v6 = parse_flow_key(&ipv6(None)).unwrap();
        assert_eq!(v6.src, "[::1]:4660".parse().unwrap());
        assert_eq!(Some(v6), parse_flow_key(&ipv6(Some(0))));
    }

    #[test]
    fn first_middle_and_last_fragments_do_not_supply_a_flow_key() {
        for protocol in [6, 17, 1, 50] {
            for flags in [0x2000, 0x2001, 1] {
                assert!(parse_flow_key(&ipv4(protocol, flags, 99)).is_none());
            }
        }
        for protocol in [6, 17, 58, 50] {
            for flags in [1, 9, 8] {
                let mut fragment = ipv6(Some(flags));
                fragment.mut_payload()[48] = protocol;
                assert!(parse_flow_key(&fragment).is_none());
            }
        }
    }

    #[test]
    fn flow_key_survives_local_conversions_but_is_not_on_the_wire() {
        let mut original = ipv4(17, 0, 0);
        original.set_flow_key(parse_flow_key(&original));
        let key = original.flow_key();
        assert!(key.is_some());
        let mut converted = original.clone();
        for kind in [
            ZCPacketType::TCP,
            ZCPacketType::UDP,
            ZCPacketType::DummyTunnel,
            ZCPacketType::TCP,
        ] {
            converted = converted.convert_type(kind);
            assert_eq!(converted.flow_key(), key);
            assert_eq!(converted.payload(), original.payload());
        }
        let received = ZCPacket::new_from_buf(converted.inner(), ZCPacketType::TCP);
        assert!(received.flow_key().is_none());
        let wrapped = ZCPacket::new_for_foreign_network(&"network".to_owned(), 2, &original);
        assert_eq!(wrapped.flow_key(), key);
        let unwrapped = wrapped.foreign_network_packet();
        assert_eq!(unwrapped.flow_key(), key);
        assert_eq!(unwrapped.payload(), original.payload());
    }

    #[test]
    fn truncated_headers_never_supply_a_flow_key() {
        for original in [ipv4(17, 0, 0), ipv6(None), ipv6(Some(0))] {
            for len in 0..original.payload().len() {
                assert!(parse_flow_key(&packet(original.payload()[..len].to_vec())).is_none());
            }
        }
    }

    #[test]
    fn invalid_ip_header_lengths_do_not_supply_a_flow_key() {
        for ihl in [0, 4, 15] {
            let mut packet = ipv4(17, 0, 0);
            packet.mut_payload()[0] = 0x40 | ihl;
            assert!(parse_flow_key(&packet).is_none());
        }
    }

    #[test]
    fn incomplete_transport_headers_do_not_supply_a_flow_key() {
        for (protocol, header_len) in [(6, 20), (17, 8)] {
            for len in 0..header_len {
                let mut v4 = ipv4(protocol, 0, 0);
                let offset = v4.payload_offset();
                v4.mut_inner().truncate(offset + 20 + len);
                v4.mut_payload()[2..4].copy_from_slice(&((20 + len) as u16).to_be_bytes());
                assert!(parse_flow_key(&v4).is_none());

                let mut v6 = ipv6(None);
                let offset = v6.payload_offset();
                v6.mut_inner().resize(offset + 48 + len, 0);
                v6.mut_payload()[4..6].copy_from_slice(&((8 + len) as u16).to_be_bytes());
                v6.mut_payload()[40] = protocol;
                assert!(parse_flow_key(&v6).is_none());
            }
        }
    }

    #[cfg(all(feature = "zstd", feature = "aes-gcm"))]
    #[tokio::test]
    async fn compression_and_encryption_preserve_local_flow_metadata() {
        use crate::packet::{
            CompressorAlgo,
            compressor::{Compressor, DefaultCompressor},
        };
        let mut original = ipv4(17, 0, 0);
        let offset = original.payload_offset();
        original.mut_inner().resize(offset + 1024, 0);
        original.mut_payload()[2..4].copy_from_slice(&1024u16.to_be_bytes());
        original.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        let mut packet = original.clone();
        packet.set_flow_key(parse_flow_key(&packet));
        let key = packet.flow_key();
        assert!(key.is_some());
        let compressor = DefaultCompressor::new();
        compressor
            .compress(&mut packet, CompressorAlgo::ZstdDefault)
            .await
            .unwrap();
        assert!(packet.peer_manager_header().unwrap().is_compressed());
        let encryptor = crate::tunnel::encrypt::create_encryptor("aes-gcm", [1; 16], [2; 32]);
        encryptor.encrypt(&mut packet).unwrap();
        assert_eq!(packet.flow_key(), key);
        let mut packet = packet.convert_type(ZCPacketType::UDP);
        encryptor.decrypt(&mut packet).unwrap();
        compressor.decompress(&mut packet).await.unwrap();
        assert_eq!(packet.flow_key(), key);
        assert_eq!(packet.payload(), original.payload());
    }

    #[test]
    fn derive_aqm_flow_hash_covers_icmp_l4mux_foreign_and_non_ip_guards() {
        let make_icmp = |is_v6: bool, msg_type: u8, echo_id: u16| {
            let mut bytes = if is_v6 { vec![0u8; 48] } else { vec![0u8; 28] };
            if is_v6 {
                bytes[0] = 0x60;
                bytes[4..6].copy_from_slice(&8u16.to_be_bytes());
                bytes[6] = IP_PROTO_ICMPV6;
                bytes[23] = 1;
                bytes[39] = 2;
                bytes[40] = msg_type;
                bytes[44..46].copy_from_slice(&echo_id.to_be_bytes());
            } else {
                bytes[0] = 0x45;
                bytes[2..4].copy_from_slice(&28u16.to_be_bytes());
                bytes[9] = IP_PROTO_ICMP;
                bytes[12..16].copy_from_slice(&[10, 0, 0, 1]);
                bytes[16..20].copy_from_slice(&[10, 0, 0, 2]);
                bytes[20] = msg_type;
                bytes[24..26].copy_from_slice(&echo_id.to_be_bytes());
            }
            packet(bytes)
        };

        let ping_a = make_icmp(false, 8, 1001);
        let ping_b = make_icmp(false, 8, 1002);
        let reply_a = make_icmp(false, 0, 1001);
        assert_eq!(
            derive_aqm_flow_hash(&ping_a),
            derive_aqm_flow_hash(&reply_a)
        );
        assert_ne!(derive_aqm_flow_hash(&ping_a), derive_aqm_flow_hash(&ping_b));

        let ping6_a = make_icmp(true, 128, 42);
        let ping6_b = make_icmp(true, 128, 43);
        let reply6_a = make_icmp(true, 129, 42);
        assert_eq!(
            derive_aqm_flow_hash(&ping6_a),
            derive_aqm_flow_hash(&reply6_a)
        );
        assert_ne!(
            derive_aqm_flow_hash(&ping6_a),
            derive_aqm_flow_hash(&ping6_b)
        );

        let wrapped = ZCPacket::new_for_foreign_network(&"foreign".to_owned(), 2, &ping_a);
        assert_eq!(
            derive_aqm_flow_hash(&wrapped),
            derive_aqm_flow_hash(&ping_a)
        );

        // KcpSrc / QuicSrc payloads must NEVER be parsed as IP headers.
        let mut kcp = ipv4(6, 0, 0);
        kcp.fill_peer_manager_hdr(1, 2, PacketType::KcpSrc as u8);
        let mut kcp_diff_ip = ipv4(17, 0, 0);
        kcp_diff_ip.fill_peer_manager_hdr(1, 2, PacketType::KcpSrc as u8);
        assert_eq!(
            derive_aqm_flow_hash(&kcp),
            derive_aqm_flow_hash(&kcp_diff_ip)
        );

        let mut l4_1 = ZCPacket::new_with_payload(&[1, 3, 0, 0, 0, 0, 0, 7]);
        l4_1.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
        let mut l4_2 = ZCPacket::new_with_payload(&[1, 3, 0, 0, 0, 0, 0, 8]);
        l4_2.fill_peer_manager_hdr(1, 2, PacketType::L4MuxTcp as u8);
        assert_ne!(derive_aqm_flow_hash(&l4_1), derive_aqm_flow_hash(&l4_2));

        let mut udp_1 = ZCPacket::new_with_payload(&[1, 0x10, 0, 0, 0, 0, 0, 11]);
        udp_1.fill_peer_manager_hdr(1, 2, PacketType::L4MuxUdp as u8);
        let mut udp_2 = ZCPacket::new_with_payload(&[1, 0x10, 0, 0, 0, 0, 0, 12]);
        udp_2.fill_peer_manager_hdr(1, 2, PacketType::L4MuxUdp as u8);
        assert_ne!(derive_aqm_flow_hash(&udp_1), derive_aqm_flow_hash(&udp_2));
    }
}
