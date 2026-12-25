pub mod brutal;
pub mod stealth_udp;
pub mod tls;

use std::{
    collections::VecDeque,
    fmt,
    future::Future,
    hash::{Hash as _, Hasher as _},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use async_trait::async_trait;
use bytes::{BufMut, Bytes, BytesMut};
use easytier_core::{
    connectivity::protocol::raw::TunnelDialer,
    packet::{FlowKey, PEER_MANAGER_HEADER_SIZE, PacketType, ZCPacket, ZCPacketType},
    socket::{ListenerConnectionCounter, SocketContext, SocketListener},
    tunnel::{
        DatagramBypassSink, Tunnel, TunnelError, ZCPacketSink, ZCPacketStream,
        framed::{FramedReader, FramedWriter, TcpZCPacketToBytes},
        wrapper::TunnelWrapper,
    },
};
use futures::{
    Sink, Stream, StreamExt,
    stream::{self, FuturesUnordered, SelectAll},
};
use quinn::{Connection, ConnectionError, Endpoint, RecvStream, SendStream, default_runtime};
use rand::seq::SliceRandom as _;
use tokio::{
    sync::{
        Semaphore,
        mpsc::{Receiver, Sender, channel},
    },
    task::JoinSet,
};
use tokio_util::task::AbortOnDropHandle;

use crate::{
    common::{dns::socket_addrs, global_ctx::GlobalCtx, netns::NetNS},
    proto::common::TunnelInfo,
    tunnel::{TunnelUrl, build_url_from_socket_addr, common::BindDev},
};

use self::{
    brutal::{
        BrutalActivityPool, BrutalSharedState, DynamicHy2SharedState, QuicHy2Profile,
        SEND_WINDOW_BOUNDS, build_endpoint_config, build_hy2_transport_config,
        build_hy2_transport_config_with_dynamic, mbps_to_bytes_per_sec, resolve_mbps_param,
    },
    stealth_udp::{
        BoundStealthUdpOptions, StealthMode, bind_quinn_stealth_socket, derive_salamander_psk,
    },
    tls::{
        ALPN_H3, build_client_config, build_client_quic_crypto, build_server_config,
        client_authenticate_stream0, derive_auth_secret_key, resolve_client_sni,
        server_authenticate_connection_with_permit,
    },
};
use crate::tunnel::stealth_tls::ServerTlsConfigCache;

pub const QUIC_HY2_SCHEME: &str = "quic-hy2";
pub const QUIC_HY2_PORT_OFFSET: u16 = 4;
pub const QUIC_HY2_DEFAULT_PORT: u16 = 11010 + QUIC_HY2_PORT_OFFSET;
pub const QUIC_HY2_MAX_FRAME_SIZE: usize = 65_536;
pub const ET_DATA_STREAM_MAGIC: u8 = 0x54;
pub const ET_L4MUX_STREAM_MAGIC: u8 = 0x4d;
pub const HYBRID_TCP_SHARD_COUNT: usize = 16;
const QUIC_HY2_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const QUIC_HY2_MAX_CONCURRENT_HANDSHAKES: usize = 64;
const HYBRID_SHARD_MAX_OPENING_QUEUE: usize = 64;

fn cached_client_quic_crypto() -> anyhow::Result<Arc<quinn::crypto::rustls::QuicClientConfig>> {
    static CLIENT_QUIC_CRYPTO_CACHE: std::sync::OnceLock<
        Arc<quinn::crypto::rustls::QuicClientConfig>,
    > = std::sync::OnceLock::new();
    if let Some(cached) = CLIENT_QUIC_CRYPTO_CACHE.get() {
        return Ok(cached.clone());
    }
    let built = build_client_quic_crypto()?;
    Ok(CLIENT_QUIC_CRYPTO_CACHE.get_or_init(|| built).clone())
}

const HY2_DGRAM_FRAG_HEADER_LEN: usize = 16;
const HY2_DGRAM_FRAG_MAGIC_TYPE: u8 = 0x7f;
const HY2_DGRAM_FRAG_SUBMAGIC: u8 = 0xa5;
const HY2_DGRAM_MAX_FRAGS: usize = 64;
const HY2_DGRAM_MAX_TOTAL_LEN: usize = QUIC_HY2_MAX_FRAME_SIZE + 64;
const HY2_DGRAM_MIN_CHUNK_CAP: usize = 64;
const HY2_DGRAM_REASM_MAX_SLOTS: usize = 64;
const HY2_DGRAM_REASM_MAX_BYTES: usize = 256 * 1024;
const HY2_DGRAM_REASM_TTL: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct QuicHy2Options {
    pub network_name: String,
    pub network_secret: String,
    pub stealth_mode: String,
    pub stealth_sni: String,
    pub stealth_cert_path: String,
    pub stealth_key_path: String,
    pub stealth_first: bool,
    pub quic_tx_mbps: u32,
    pub quic_rx_mbps: u32,
    pub quic_accept_peer_rx_mbps: u32,
    pub quic_hy2_profile: String,
    pub bind_device: bool,
    pub enable_ipv6: bool,
    pub socket_context: SocketContext,
    pub need_protect: bool,
    pub active_conns: Option<Arc<AtomicUsize>>,
    pub brutal_activity_pool: Option<Arc<BrutalActivityPool>>,
}

impl QuicHy2Options {
    pub fn new(network_name: impl Into<String>, network_secret: impl Into<String>) -> Self {
        Self {
            network_name: network_name.into(),
            network_secret: network_secret.into(),
            stealth_mode: String::new(),
            stealth_sni: String::new(),
            stealth_cert_path: String::new(),
            stealth_key_path: String::new(),
            stealth_first: true,
            quic_tx_mbps: 0,
            quic_rx_mbps: 0,
            quic_accept_peer_rx_mbps: 0,
            quic_hy2_profile: String::new(),
            bind_device: true,
            enable_ipv6: true,
            socket_context: SocketContext::default(),
            need_protect: true,
            active_conns: None,
            brutal_activity_pool: None,
        }
    }

    pub fn from_global_ctx(global_ctx: &GlobalCtx, socket_context: SocketContext) -> Self {
        let flags = global_ctx.get_flags();
        let stealth_first =
            easytier_core::connectivity::transport_priority::TransportPriority::parse_or_default(
                &flags.transport_priority,
            )
            .is_stealth_first();
        Self {
            network_name: global_ctx.network.network_name.clone(),
            network_secret: global_ctx
                .network
                .network_secret
                .clone()
                .unwrap_or_default(),
            stealth_mode: flags.stealth_mode.clone(),
            stealth_sni: flags.stealth_sni.clone(),
            stealth_cert_path: flags.stealth_cert_path.clone(),
            stealth_key_path: flags.stealth_key_path.clone(),
            stealth_first,
            quic_tx_mbps: flags.quic_tx_mbps,
            quic_rx_mbps: flags.quic_rx_mbps,
            quic_accept_peer_rx_mbps: flags.quic_accept_peer_rx_mbps,
            quic_hy2_profile: flags.quic_hy2_profile.clone(),
            bind_device: flags.bind_device,
            enable_ipv6: flags.enable_ipv6,
            socket_context,
            need_protect: true,
            active_conns: None,
            brutal_activity_pool: Some(global_ctx.quic_hy2_brutal_pool()),
        }
    }

    pub fn with_active_conns(mut self, active_conns: Arc<AtomicUsize>) -> Self {
        self.active_conns = Some(active_conns);
        self
    }

    pub fn with_brutal_activity_pool(mut self, pool: Arc<BrutalActivityPool>) -> Self {
        self.brutal_activity_pool = Some(pool);
        self
    }
}

fn apply_stealth_mode_query(url: &mut url::Url, stealth_mode: StealthMode) {
    if stealth_mode != StealthMode::Salamander {
        return;
    }
    let has_non_empty_stealth = url
        .query_pairs()
        .any(|(k, v)| k.eq_ignore_ascii_case("stealth") && !v.trim().is_empty());
    if has_non_empty_stealth {
        return;
    }
    let preserved: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("stealth"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    let mut pairs = url.query_pairs_mut();
    pairs.clear();
    for (k, v) in preserved {
        pairs.append_pair(&k, &v);
    }
    pairs.append_pair("stealth", "salamander");
}

struct QuicHy2ConnGuard {
    conn: Connection,
    _local_ctrl_stream: SendStream,
    _endpoint: Endpoint,
    active_conns: Arc<AtomicUsize>,
}

impl QuicHy2ConnGuard {
    fn new(
        conn: Connection,
        local_ctrl_stream: SendStream,
        endpoint: Endpoint,
        active_conns: Arc<AtomicUsize>,
    ) -> Arc<Self> {
        active_conns.fetch_add(1, Ordering::Relaxed);
        Arc::new(Self {
            conn,
            _local_ctrl_stream: local_ctrl_stream,
            _endpoint: endpoint,
            active_conns,
        })
    }
}

impl Drop for QuicHy2ConnGuard {
    fn drop(&mut self) {
        self.active_conns.fetch_sub(1, Ordering::Relaxed);
        self.conn.close(0u32.into(), b"done");
    }
}

type OpenShardFut = Pin<Box<dyn Future<Output = Result<SendStream, TunnelError>> + Send>>;

enum HybridShard {
    Unopened,
    Opening {
        fut: OpenShardFut,
        pending: VecDeque<ZCPacket>,
    },
    Ready {
        writer: FramedWriter<SendStream, TcpZCPacketToBytes>,
    },
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HybridShardTarget {
    L4Mux(usize),
    L3Hybrid(usize),
}

#[inline]
fn hybrid_shard_index(flow_key: &FlowKey) -> usize {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    flow_key.hash(&mut hasher);
    (hasher.finish() as usize) % HYBRID_TCP_SHARD_COUNT
}

fn open_hybrid_shard(conn: &Connection, first_pkt: ZCPacket, magic: u8) -> HybridShard {
    let conn = conn.clone();
    let fut: OpenShardFut = Box::pin(async move {
        let mut send = conn.open_uni().await.map_err(|err| {
            anyhow::Error::new(err).context("quic-hy2 hybrid-stream open_uni failed")
        })?;
        send.write_all(&[magic]).await.map_err(|err| {
            anyhow::Error::new(err).context("quic-hy2 hybrid-stream magic write failed")
        })?;
        Ok(send)
    });
    let mut pending = VecDeque::with_capacity(4);
    pending.push_back(first_pkt);
    HybridShard::Opening { fut, pending }
}

fn poll_opening_shard(
    shard: &mut HybridShard,
    conn: &Connection,
    guard: &Arc<QuicHy2ConnGuard>,
    fail_on_error: bool,
    cx: &mut Context<'_>,
) -> Poll<Result<(), TunnelError>> {
    let res = {
        let HybridShard::Opening { fut, .. } = shard else {
            return Poll::Ready(Ok(()));
        };
        match fut.as_mut().poll(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(res) => res,
        }
    };
    let HybridShard::Opening { mut pending, .. } = std::mem::replace(shard, HybridShard::Closed)
    else {
        unreachable!();
    };
    match res {
        Ok(send) => {
            let mut writer =
                FramedWriter::new_with_associate_data(send, Some(Box::new(guard.clone())));
            for pkt in pending.drain(..) {
                if let Err(err) = Pin::new(&mut writer).start_send(pkt) {
                    if conn.close_reason().is_some() || fail_on_error {
                        if conn.close_reason().is_none() {
                            conn.close(1u32.into(), b"l4mux shard write error");
                        }
                        return Poll::Ready(Err(err));
                    }
                    tracing::debug!(
                        ?err,
                        "quic-hy2 hybrid-stream initial shard write failed; resetting shard"
                    );
                    return Poll::Ready(Ok(()));
                }
            }
            *shard = HybridShard::Ready { writer };
            Poll::Ready(Ok(()))
        }
        Err(err) => {
            if conn.close_reason().is_some() || fail_on_error {
                if conn.close_reason().is_none() {
                    conn.close(1u32.into(), b"l4mux shard open error");
                }
                Poll::Ready(Err(err))
            } else {
                tracing::debug!(
                    ?err,
                    "quic-hy2 hybrid-stream shard open failed; closing only that shard"
                );
                Poll::Ready(Ok(()))
            }
        }
    }
}

type PendingDgramFut = Pin<Box<dyn Future<Output = Result<(), quinn::SendDatagramError>> + Send>>;

#[inline]
fn is_l4_mux_tcp_pkt(pkt: &ZCPacket) -> bool {
    pkt.peer_manager_header()
        .is_some_and(|hdr| hdr.packet_type == PacketType::L4MuxTcp as u8)
}

#[inline]
fn is_fragmentable_datagram_pkt(pkt: &ZCPacket) -> bool {
    pkt.peer_manager_header().is_some_and(|hdr| {
        hdr.packet_type == PacketType::Data as u8 || hdr.packet_type == PacketType::L4MuxUdp as u8
    })
}

#[inline]
fn should_route_on_hybrid_shard(
    profile: QuicHy2Profile,
    pkt: &ZCPacket,
) -> Option<HybridShardTarget> {
    let hdr = pkt.peer_manager_header()?;
    if hdr.packet_type == PacketType::L4MuxTcp as u8 {
        let shard_key = pkt.l4_mux_shard_key()?;
        return Some(HybridShardTarget::L4Mux(
            (shard_key as usize) % HYBRID_TCP_SHARD_COUNT,
        ));
    }
    if profile.is_hybrid_stream()
        && hdr.packet_type == PacketType::Data as u8
        && let Some(flow_key) = pkt.flow_key()
        && flow_key.protocol == 6
    {
        return Some(HybridShardTarget::L3Hybrid(hybrid_shard_index(&flow_key)));
    }
    None
}

#[inline]
fn can_fragment_dgram_len(dummy_len: usize, max_dgram: usize) -> bool {
    if dummy_len <= max_dgram || dummy_len > HY2_DGRAM_MAX_TOTAL_LEN {
        return false;
    }
    let Some(chunk_cap) = max_dgram.checked_sub(HY2_DGRAM_FRAG_HEADER_LEN) else {
        return false;
    };
    if chunk_cap < HY2_DGRAM_MIN_CHUNK_CAP {
        return false;
    }
    let frag_count = dummy_len.div_ceil(chunk_cap);
    (2..=HY2_DGRAM_MAX_FRAGS).contains(&frag_count)
}

fn fragment_datagram_bytes(
    raw: &Bytes,
    max_dgram: usize,
    pkt_id_alloc: &AtomicU32,
) -> Option<VecDeque<Bytes>> {
    let total_len = raw.len();
    if !can_fragment_dgram_len(total_len, max_dgram) {
        return None;
    }
    let total_len_u32 = u32::try_from(total_len).ok()?;
    let chunk_cap = max_dgram.checked_sub(HY2_DGRAM_FRAG_HEADER_LEN)?;
    let frag_count = total_len.div_ceil(chunk_cap);
    let frag_count_u8 = u8::try_from(frag_count).ok()?;
    let pkt_id = pkt_id_alloc.fetch_add(1, Ordering::Relaxed);

    let mut out = VecDeque::with_capacity(frag_count);
    let mut offset = 0usize;
    for frag_idx in 0..frag_count {
        let end = (offset + chunk_cap).min(total_len);
        let chunk = &raw[offset..end];
        let offset_u32 = u32::try_from(offset).ok()?;
        let mut frag = BytesMut::with_capacity(HY2_DGRAM_FRAG_HEADER_LEN + chunk.len());
        // Keep magic/submagic at byte offsets [8..10] matching PeerManagerHeader.packet_type
        // so fragmented datagrams can never collide with unfragmented DummyTunnel packets.
        frag.put_u32(pkt_id);
        frag.put_u32(total_len_u32);
        frag.put_u8(HY2_DGRAM_FRAG_MAGIC_TYPE);
        frag.put_u8(HY2_DGRAM_FRAG_SUBMAGIC);
        frag.put_u8(frag_idx as u8);
        frag.put_u8(frag_count_u8);
        frag.put_u32(offset_u32);
        frag.put_slice(chunk);
        out.push_back(frag.freeze());
        offset = end;
    }
    Some(out)
}

#[derive(Default)]
struct PendingDgramQueue {
    pending_fut: Option<PendingDgramFut>,
    queued_frags: VecDeque<Bytes>,
}

impl PendingDgramQueue {
    fn clear(&mut self) {
        self.pending_fut = None;
        self.queued_frags.clear();
    }

    fn poll_ready(
        &mut self,
        conn: &Connection,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), TunnelError>> {
        loop {
            if let Some(fut) = self.pending_fut.as_mut() {
                match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(res) => {
                        self.pending_fut = None;
                        match res {
                            Ok(())
                            | Err(
                                quinn::SendDatagramError::Disabled
                                | quinn::SendDatagramError::UnsupportedByPeer
                                | quinn::SendDatagramError::TooLarge,
                            ) => {}
                            Err(quinn::SendDatagramError::ConnectionLost(err)) => {
                                self.queued_frags.clear();
                                return Poll::Ready(Err(anyhow::Error::new(err)
                                    .context("quic-hy2 datagram send lost connection")
                                    .into()));
                            }
                        }
                    }
                }
            }

            let Some(next) = self.queued_frags.pop_front() else {
                return Poll::Ready(Ok(()));
            };
            if conn.datagram_send_buffer_space() >= next.len() {
                match conn.send_datagram(next) {
                    Ok(())
                    | Err(
                        quinn::SendDatagramError::Disabled
                        | quinn::SendDatagramError::UnsupportedByPeer
                        | quinn::SendDatagramError::TooLarge,
                    ) => continue,
                    Err(quinn::SendDatagramError::ConnectionLost(err)) => {
                        self.queued_frags.clear();
                        return Poll::Ready(Err(anyhow::Error::new(err)
                            .context("quic-hy2 datagram send lost connection")
                            .into()));
                    }
                }
            } else {
                let conn_clone = conn.clone();
                self.pending_fut = Some(Box::pin(async move {
                    conn_clone.send_datagram_wait(next).await
                }));
            }
        }
    }

    fn send_or_enqueue_one(
        &mut self,
        conn: &Connection,
        dgram: Bytes,
        on_nonfatal_drop: impl FnOnce(usize),
    ) -> Result<(), TunnelError> {
        let len = dgram.len();
        if self.pending_fut.is_none()
            && self.queued_frags.is_empty()
            && conn.datagram_send_buffer_space() >= len
        {
            match conn.send_datagram(dgram) {
                Ok(()) => Ok(()),
                Err(
                    quinn::SendDatagramError::TooLarge
                    | quinn::SendDatagramError::UnsupportedByPeer
                    | quinn::SendDatagramError::Disabled,
                ) => {
                    on_nonfatal_drop(len);
                    Ok(())
                }
                Err(quinn::SendDatagramError::ConnectionLost(err)) => Err(anyhow::Error::new(err)
                    .context("quic-hy2 datagram send lost connection")
                    .into()),
            }
        } else if self.pending_fut.is_none() && self.queued_frags.is_empty() {
            let conn_clone = conn.clone();
            self.pending_fut = Some(Box::pin(async move {
                conn_clone.send_datagram_wait(dgram).await
            }));
            Ok(())
        } else {
            self.queued_frags.push_back(dgram);
            Ok(())
        }
    }

    fn send_or_enqueue_batch(
        &mut self,
        conn: &Connection,
        mut batch: VecDeque<Bytes>,
        mut on_nonfatal_drop: impl FnMut(usize),
    ) -> Result<(), TunnelError> {
        while let Some(frag) = batch.pop_front() {
            let len = frag.len();
            if self.pending_fut.is_none()
                && self.queued_frags.is_empty()
                && conn.datagram_send_buffer_space() >= len
            {
                match conn.send_datagram(frag) {
                    Ok(()) => {}
                    Err(
                        quinn::SendDatagramError::TooLarge
                        | quinn::SendDatagramError::UnsupportedByPeer
                        | quinn::SendDatagramError::Disabled,
                    ) => {
                        on_nonfatal_drop(len);
                        // Abort remaining fragments of a dropped packet cleanly.
                        break;
                    }
                    Err(quinn::SendDatagramError::ConnectionLost(err)) => {
                        return Err(anyhow::Error::new(err)
                            .context("quic-hy2 datagram fragment send lost connection")
                            .into());
                    }
                }
            } else if self.pending_fut.is_none() && self.queued_frags.is_empty() {
                let conn_clone = conn.clone();
                self.pending_fut = Some(Box::pin(async move {
                    conn_clone.send_datagram_wait(frag).await
                }));
                self.queued_frags.extend(batch);
                break;
            } else {
                self.queued_frags.push_back(frag);
                self.queued_frags.extend(batch);
                break;
            }
        }
        Ok(())
    }
}

struct ReasmEntry {
    pkt_id: u32,
    total_len: usize,
    frag_count: u8,
    received_mask: u64,
    received_bytes: usize,
    first_seen: Instant,
    ranges: [(u32, u32); HY2_DGRAM_MAX_FRAGS],
    buf: BytesMut,
}

#[derive(Default)]
struct Hy2DatagramReassembler {
    entries: VecDeque<ReasmEntry>,
    buffered_bytes: usize,
}

impl Hy2DatagramReassembler {
    #[inline]
    fn is_fragment_datagram(dgram: &[u8]) -> bool {
        dgram.len() > HY2_DGRAM_FRAG_HEADER_LEN
            && dgram[8] == HY2_DGRAM_FRAG_MAGIC_TYPE
            && dgram[9] == HY2_DGRAM_FRAG_SUBMAGIC
    }

    fn evict_expired(&mut self, now: Instant) {
        let mut idx = 0usize;
        while idx < self.entries.len() {
            if now.saturating_duration_since(self.entries[idx].first_seen) >= HY2_DGRAM_REASM_TTL {
                if let Some(removed) = self.entries.remove(idx) {
                    self.buffered_bytes = self.buffered_bytes.saturating_sub(removed.total_len);
                }
            } else {
                idx += 1;
            }
        }
    }

    fn push_fragment(&mut self, dgram: &Bytes, now: Instant) -> Option<ZCPacket> {
        self.evict_expired(now);
        if !Self::is_fragment_datagram(dgram) {
            return None;
        }
        let pkt_id = u32::from_be_bytes([dgram[0], dgram[1], dgram[2], dgram[3]]);
        let total_len = u32::from_be_bytes([dgram[4], dgram[5], dgram[6], dgram[7]]) as usize;
        let frag_idx = dgram[10];
        let frag_count = dgram[11];
        let frag_offset = u32::from_be_bytes([dgram[12], dgram[13], dgram[14], dgram[15]]) as usize;
        let payload = &dgram[HY2_DGRAM_FRAG_HEADER_LEN..];
        let frag_len = payload.len();

        if frag_len == 0
            || !(2..=HY2_DGRAM_MAX_FRAGS as u8).contains(&frag_count)
            || frag_idx >= frag_count
            || !(PEER_MANAGER_HEADER_SIZE..=HY2_DGRAM_MAX_TOTAL_LEN).contains(&total_len)
        {
            return None;
        }
        let frag_end = frag_offset.checked_add(frag_len)?;
        if frag_end > total_len {
            return None;
        }
        if frag_idx == 0 && frag_offset != 0 {
            return None;
        }
        if frag_idx + 1 == frag_count && frag_end != total_len {
            return None;
        }

        let pos = if let Some(pos) = self.entries.iter().position(|e| e.pkt_id == pkt_id) {
            let entry = &self.entries[pos];
            if entry.total_len != total_len || entry.frag_count != frag_count {
                return None;
            }
            pos
        } else {
            while self.entries.len() >= HY2_DGRAM_REASM_MAX_SLOTS
                || self.buffered_bytes.saturating_add(total_len) > HY2_DGRAM_REASM_MAX_BYTES
            {
                let Some(evicted) = self.entries.pop_front() else {
                    break;
                };
                self.buffered_bytes = self.buffered_bytes.saturating_sub(evicted.total_len);
            }
            if total_len > HY2_DGRAM_REASM_MAX_BYTES {
                return None;
            }
            self.entries.push_back(ReasmEntry {
                pkt_id,
                total_len,
                frag_count,
                received_mask: 0,
                received_bytes: 0,
                first_seen: now,
                ranges: [(0, 0); HY2_DGRAM_MAX_FRAGS],
                buf: BytesMut::zeroed(total_len),
            });
            self.buffered_bytes = self.buffered_bytes.saturating_add(total_len);
            self.entries.len() - 1
        };

        let bit = 1u64 << frag_idx;
        let start_u32 = u32::try_from(frag_offset).ok()?;
        let end_u32 = u32::try_from(frag_end).ok()?;
        let complete = {
            let entry = &mut self.entries[pos];
            if (entry.received_mask & bit) != 0 {
                return None;
            }
            if entry.received_bytes.saturating_add(frag_len) > entry.total_len {
                return None;
            }
            for prev_idx in 0..usize::from(entry.frag_count) {
                if (entry.received_mask & (1u64 << prev_idx)) != 0 {
                    let (ps, pe) = entry.ranges[prev_idx];
                    if !(end_u32 <= ps || start_u32 >= pe) {
                        return None;
                    }
                }
            }
            entry.buf[frag_offset..frag_end].copy_from_slice(payload);
            entry.ranges[usize::from(frag_idx)] = (start_u32, end_u32);
            entry.received_mask |= bit;
            entry.received_bytes += frag_len;

            let full_mask = if entry.frag_count == 64 {
                u64::MAX
            } else {
                (1u64 << entry.frag_count) - 1
            };
            entry.received_mask == full_mask && entry.received_bytes == entry.total_len
        };

        if complete {
            let entry = self.entries.remove(pos)?;
            self.buffered_bytes = self.buffered_bytes.saturating_sub(entry.total_len);
            if entry.buf.len() < PEER_MANAGER_HEADER_SIZE
                || entry.buf[8] == HY2_DGRAM_FRAG_MAGIC_TYPE
            {
                return None;
            }
            let reconstructed_type = entry.buf[8];
            if reconstructed_type != PacketType::Data as u8
                && reconstructed_type != PacketType::L4MuxUdp as u8
            {
                return None;
            }
            return Some(ZCPacket::new_from_buf(entry.buf, ZCPacketType::DummyTunnel));
        }

        None
    }
}

#[inline]
fn is_heartbeat_pkt(pkt: &ZCPacket) -> bool {
    pkt.peer_manager_header().is_some_and(|hdr| {
        hdr.packet_type == PacketType::Ping as u8 || hdr.packet_type == PacketType::Pong as u8
    })
}

struct QuicHy2DatagramBypassSink {
    conn: Connection,
    peer_supports_dgram_frag: bool,
    dgram_frag_pkt_id: Arc<AtomicU32>,
    pending_dgram: PendingDgramQueue,
    saturated_dgram_drops: u64,
    last_dgram_drop_warn: Option<Instant>,
}

impl QuicHy2DatagramBypassSink {
    fn new(
        conn: Connection,
        peer_supports_dgram_frag: bool,
        dgram_frag_pkt_id: Arc<AtomicU32>,
    ) -> Self {
        Self {
            conn,
            peer_supports_dgram_frag,
            dgram_frag_pkt_id,
            pending_dgram: PendingDgramQueue::default(),
            saturated_dgram_drops: 0,
            last_dgram_drop_warn: None,
        }
    }

    fn record_saturated_dgram_drop(&mut self, pkt_len: usize, avail_space: usize) {
        self.saturated_dgram_drops = self.saturated_dgram_drops.saturating_add(1);
        let now = Instant::now();
        let should_warn = self
            .last_dgram_drop_warn
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(5));
        if should_warn {
            self.last_dgram_drop_warn = Some(now);
            tracing::warn!(
                drops = self.saturated_dgram_drops,
                pkt_len,
                avail_space,
                "quic-hy2 datagram bypass send buffer saturated; dropping lossy datagram cleanly"
            );
        }
    }
}

impl Sink<ZCPacket> for QuicHy2DatagramBypassSink {
    type Error = TunnelError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        this.pending_dgram.poll_ready(&this.conn, cx)
    }

    fn start_send(self: Pin<&mut Self>, pkt: ZCPacket) -> Result<(), Self::Error> {
        let this = self.get_mut();
        let fragmentable = is_fragmentable_datagram_pkt(&pkt);
        let dgram_bytes = pkt.convert_type(ZCPacketType::DummyTunnel).into_bytes();
        let len = dgram_bytes.len();
        let max_dgram = this.conn.max_datagram_size().unwrap_or(0);
        if len > max_dgram {
            if this.peer_supports_dgram_frag
                && fragmentable
                && let Some(frags) =
                    fragment_datagram_bytes(&dgram_bytes, max_dgram, &this.dgram_frag_pkt_id)
            {
                let mut dropped_len = None;
                let res = this
                    .pending_dgram
                    .send_or_enqueue_batch(&this.conn, frags, |l| {
                        dropped_len = Some(l);
                    });
                if let Some(l) = dropped_len {
                    this.record_saturated_dgram_drop(l, 0);
                }
                return res;
            }
            this.record_saturated_dgram_drop(len, max_dgram);
            return Ok(());
        }
        let mut dropped_len = None;
        let res = this
            .pending_dgram
            .send_or_enqueue_one(&this.conn, dgram_bytes, |l| {
                dropped_len = Some(l);
            });
        if let Some(l) = dropped_len {
            this.record_saturated_dgram_drop(l, 0);
        }
        res
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        this.pending_dgram.poll_ready(&this.conn, cx)
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.get_mut().pending_dgram.clear();
        Poll::Ready(Ok(()))
    }
}

struct ShardFlushWaker(Arc<tokio::sync::Notify>);

impl std::task::Wake for ShardFlushWaker {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

struct SendWindowSmoother {
    min: u64,
    lowat: u64,
    max: u64,
    last_send_window: u64,
    smoothed_cwnd: u64,
    last_cwnd_sample: Option<Instant>,
}

impl SendWindowSmoother {
    // Decay slowly enough (100ms step, ~520ms half-life) that a normal ~600ms WAN ProbeRtt
    // (`cwnd = 4*MTU`) does not collapse `conn.send_window` down to 512 KiB while megabytes
    // are legitimately in flight, yet genuine sustained drops still converge within ~2s.
    const DECAY_INTERVAL: Duration = Duration::from_millis(100);

    fn new((min, lowat, max): (u64, u64, u64)) -> Self {
        Self {
            min,
            lowat,
            max,
            last_send_window: 0,
            smoothed_cwnd: 0,
            last_cwnd_sample: None,
        }
    }

    fn update(&mut self, cwnd: u64, now: Instant) -> Option<u64> {
        if cwnd == 0 {
            return None;
        }
        if cwnd >= self.smoothed_cwnd {
            self.smoothed_cwnd = cwnd;
            self.last_cwnd_sample = Some(now);
        } else if self
            .last_cwnd_sample
            .is_none_or(|last| now.saturating_duration_since(last) >= Self::DECAY_INTERVAL)
        {
            self.smoothed_cwnd = (self.smoothed_cwnd.saturating_mul(7).saturating_add(cwnd)) / 8;
            self.last_cwnd_sample = Some(now);
        }
        let target = self
            .smoothed_cwnd
            .saturating_mul(2)
            .saturating_add(self.lowat)
            .clamp(self.min, self.max);
        if target.abs_diff(self.last_send_window) >= self.lowat / 2 {
            self.last_send_window = target;
            Some(target)
        } else {
            None
        }
    }
}

struct QuicHy2PacketSink {
    framed_writer: FramedWriter<SendStream, TcpZCPacketToBytes>,
    stream0_closed: bool,
    conn: Connection,
    _guard: Arc<QuicHy2ConnGuard>,
    profile: QuicHy2Profile,
    _brutal_state: Option<Arc<BrutalSharedState>>,
    peer_supports_dgram_frag: bool,
    dgram_frag_pkt_id: Arc<AtomicU32>,
    l4_mux_shards: Option<Box<[HybridShard; HYBRID_TCP_SHARD_COUNT]>>,
    l3_hybrid_shards: Option<Box<[HybridShard; HYBRID_TCP_SHARD_COUNT]>>,
    shard_waker: std::task::Waker,
    pending_dgram: PendingDgramQueue,
    pending_shard_pkt: Option<(HybridShardTarget, ZCPacket)>,
    send_window: SendWindowSmoother,
    saturated_dgram_drops: u64,
    last_dgram_drop_warn: Option<Instant>,
}

impl QuicHy2PacketSink {
    #[allow(clippy::too_many_arguments)]
    #[allow(dead_code)]
    fn new(
        send: SendStream,
        conn: Connection,
        guard: Arc<QuicHy2ConnGuard>,
        profile: QuicHy2Profile,
        brutal_state: Option<Arc<BrutalSharedState>>,
        peer_supports_dgram_frag: bool,
        dgram_frag_pkt_id: Arc<AtomicU32>,
        flush_notifier: Arc<tokio::sync::Notify>,
    ) -> Self {
        let l4_mux_shards = (!matches!(profile, QuicHy2Profile::Baseline))
            .then(|| Box::new(std::array::from_fn(|_| HybridShard::Unopened)));
        let l3_hybrid_shards = profile
            .is_hybrid_stream()
            .then(|| Box::new(std::array::from_fn(|_| HybridShard::Unopened)));
        let shard_waker = std::task::Waker::from(Arc::new(ShardFlushWaker(flush_notifier)));
        Self {
            framed_writer: FramedWriter::new_with_associate_data(
                send,
                Some(Box::new(guard.clone())),
            ),
            stream0_closed: false,
            conn,
            _guard: guard,
            profile,
            _brutal_state: brutal_state,
            peer_supports_dgram_frag,
            dgram_frag_pkt_id,
            l4_mux_shards,
            l3_hybrid_shards,
            shard_waker,
            pending_dgram: PendingDgramQueue::default(),
            pending_shard_pkt: None,
            send_window: SendWindowSmoother::new(SEND_WINDOW_BOUNDS),
            saturated_dgram_drops: 0,
            last_dgram_drop_warn: None,
        }
    }

    fn l4_mux_shard_magic(&self) -> u8 {
        if self.peer_supports_dgram_frag {
            ET_L4MUX_STREAM_MAGIC
        } else {
            ET_DATA_STREAM_MAGIC
        }
    }

    fn shard_mut(&mut self, target: HybridShardTarget) -> Option<(&mut HybridShard, bool, u8)> {
        let l4_magic = self.l4_mux_shard_magic();
        match target {
            HybridShardTarget::L4Mux(idx) => self
                .l4_mux_shards
                .as_deref_mut()
                .map(|shards| (&mut shards[idx], true, l4_magic)),
            HybridShardTarget::L3Hybrid(idx) => self
                .l3_hybrid_shards
                .as_deref_mut()
                .map(|shards| (&mut shards[idx], false, ET_DATA_STREAM_MAGIC)),
        }
    }

    fn sync_send_window(&mut self) {
        let cwnd = self.conn.stats().path.cwnd;
        if let Some(target) = self.send_window.update(cwnd, Instant::now()) {
            self.conn.set_send_window(target);
        }
    }

    fn poll_pending_dgram(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), TunnelError>> {
        self.pending_dgram.poll_ready(&self.conn, cx)
    }

    fn poll_pending_shard_pkt(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), TunnelError>> {
        let Some((target, pkt)) = self.pending_shard_pkt.take() else {
            return Poll::Ready(Ok(()));
        };
        let conn = self.conn.clone();
        let guard = self._guard.clone();
        let Some((shard, fail_on_error, magic)) = self.shard_mut(target) else {
            return Poll::Ready(Pin::new(&mut self.framed_writer).start_send(pkt));
        };
        match shard {
            HybridShard::Unopened | HybridShard::Closed => {
                if conn.close_reason().is_some() {
                    return Poll::Ready(Err(TunnelError::Shutdown));
                }
                *shard = open_hybrid_shard(&conn, pkt, magic);
                Poll::Ready(Ok(()))
            }
            HybridShard::Opening { .. } => {
                let _ = poll_opening_shard(shard, &conn, &guard, fail_on_error, cx)?;
                match shard {
                    HybridShard::Opening { pending, .. } => {
                        if pending.len() < HYBRID_SHARD_MAX_OPENING_QUEUE {
                            pending.push_back(pkt);
                            Poll::Ready(Ok(()))
                        } else {
                            self.pending_shard_pkt = Some((target, pkt));
                            Poll::Pending
                        }
                    }
                    HybridShard::Ready { writer } => match Pin::new(&mut *writer).poll_ready(cx) {
                        Poll::Ready(Ok(())) => match Pin::new(writer).start_send(pkt) {
                            Ok(()) => Poll::Ready(Ok(())),
                            Err(err) => {
                                *shard = HybridShard::Closed;
                                if conn.close_reason().is_some() || fail_on_error {
                                    if conn.close_reason().is_none() {
                                        conn.close(1u32.into(), b"l4mux shard write error");
                                    }
                                    Poll::Ready(Err(err))
                                } else {
                                    Poll::Ready(Ok(()))
                                }
                            }
                        },
                        Poll::Pending => {
                            self.pending_shard_pkt = Some((target, pkt));
                            Poll::Pending
                        }
                        Poll::Ready(Err(err)) => {
                            *shard = HybridShard::Closed;
                            if conn.close_reason().is_some() || fail_on_error {
                                if conn.close_reason().is_none() {
                                    conn.close(1u32.into(), b"l4mux shard poll_ready error");
                                }
                                Poll::Ready(Err(err))
                            } else {
                                Poll::Ready(Ok(()))
                            }
                        }
                    },
                    HybridShard::Closed | HybridShard::Unopened => {
                        if conn.close_reason().is_some() || fail_on_error {
                            if conn.close_reason().is_none() {
                                conn.close(1u32.into(), b"l4mux shard closed");
                            }
                            Poll::Ready(Err(TunnelError::Shutdown))
                        } else {
                            Poll::Ready(Ok(()))
                        }
                    }
                }
            }
            HybridShard::Ready { writer } => match Pin::new(&mut *writer).poll_ready(cx) {
                Poll::Ready(Ok(())) => match Pin::new(writer).start_send(pkt) {
                    Ok(()) => Poll::Ready(Ok(())),
                    Err(err) => {
                        *shard = HybridShard::Closed;
                        if conn.close_reason().is_some() || fail_on_error {
                            if conn.close_reason().is_none() {
                                conn.close(1u32.into(), b"l4mux shard write error");
                            }
                            Poll::Ready(Err(err))
                        } else {
                            Poll::Ready(Ok(()))
                        }
                    }
                },
                Poll::Pending => {
                    self.pending_shard_pkt = Some((target, pkt));
                    Poll::Pending
                }
                Poll::Ready(Err(err)) => {
                    *shard = HybridShard::Closed;
                    if conn.close_reason().is_some() || fail_on_error {
                        if conn.close_reason().is_none() {
                            conn.close(1u32.into(), b"l4mux shard poll_ready error");
                        }
                        Poll::Ready(Err(err))
                    } else {
                        Poll::Ready(Ok(()))
                    }
                }
            },
        }
    }

    fn record_saturated_dgram_drop(&mut self, pkt_len: usize, avail_space: usize) {
        self.saturated_dgram_drops = self.saturated_dgram_drops.saturating_add(1);
        let now = Instant::now();
        let should_warn = self
            .last_dgram_drop_warn
            .is_none_or(|last| now.saturating_duration_since(last) >= Duration::from_secs(5));
        if should_warn {
            self.last_dgram_drop_warn = Some(now);
            tracing::warn!(
                drops = self.saturated_dgram_drops,
                pkt_len,
                avail_space,
                "quic-hy2 datagram send buffer saturated; dropping lossy datagram cleanly"
            );
        }
    }

    fn send_on_hybrid_shard(
        &mut self,
        target: HybridShardTarget,
        pkt: ZCPacket,
    ) -> Result<(), TunnelError> {
        let conn = self.conn.clone();
        let shard_waker = self.shard_waker.clone();
        let Some((shard, fail_on_error, magic)) = self.shard_mut(target) else {
            return Pin::new(&mut self.framed_writer).start_send(pkt);
        };
        match shard {
            HybridShard::Unopened => {
                *shard = open_hybrid_shard(&conn, pkt, magic);
                Ok(())
            }
            HybridShard::Closed => {
                if conn.close_reason().is_some() {
                    return Err(TunnelError::Shutdown);
                }
                *shard = open_hybrid_shard(&conn, pkt, magic);
                Ok(())
            }
            HybridShard::Opening { pending, .. } => {
                if pending.len() >= HYBRID_SHARD_MAX_OPENING_QUEUE {
                    self.pending_shard_pkt = Some((target, pkt));
                    return Ok(());
                }
                pending.push_back(pkt);
                Ok(())
            }
            HybridShard::Ready { writer } => {
                let mut probe_cx = Context::from_waker(&shard_waker);
                match Pin::new(&mut *writer).poll_ready(&mut probe_cx) {
                    Poll::Ready(Ok(())) => match Pin::new(writer).start_send(pkt) {
                        Ok(()) => Ok(()),
                        Err(err) => {
                            *shard = HybridShard::Closed;
                            if conn.close_reason().is_some() || fail_on_error {
                                if conn.close_reason().is_none() {
                                    conn.close(1u32.into(), b"l4mux shard write error");
                                }
                                Err(err)
                            } else {
                                tracing::debug!(
                                    ?err,
                                    ?target,
                                    "quic-hy2 hybrid-stream shard send failed; marking shard closed"
                                );
                                Ok(())
                            }
                        }
                    },
                    Poll::Pending => {
                        self.pending_shard_pkt = Some((target, pkt));
                        Ok(())
                    }
                    Poll::Ready(Err(err)) => {
                        *shard = HybridShard::Closed;
                        if conn.close_reason().is_some() || fail_on_error {
                            if conn.close_reason().is_none() {
                                conn.close(1u32.into(), b"l4mux shard poll_ready error");
                            }
                            Err(err)
                        } else {
                            tracing::debug!(
                                ?err,
                                ?target,
                                "quic-hy2 hybrid-stream shard poll_ready failed; marking shard closed"
                            );
                            Ok(())
                        }
                    }
                }
            }
        }
    }
}

fn poll_ready_shard_group(
    shards: &mut [HybridShard; HYBRID_TCP_SHARD_COUNT],
    conn: &Connection,
    guard: &Arc<QuicHy2ConnGuard>,
    fail_on_error: bool,
    cx: &mut Context<'_>,
) -> Result<(), TunnelError> {
    for (idx, shard) in shards.iter_mut().enumerate() {
        if matches!(shard, HybridShard::Opening { .. }) {
            let _ = poll_opening_shard(shard, conn, guard, fail_on_error, cx)?;
        }
        if let HybridShard::Ready { writer } = shard
            && let Poll::Ready(Err(err)) = Pin::new(writer).poll_ready(cx)
        {
            *shard = HybridShard::Closed;
            if conn.close_reason().is_some() || fail_on_error {
                if conn.close_reason().is_none() {
                    conn.close(1u32.into(), b"l4mux shard poll_ready error");
                }
                return Err(err);
            }
            tracing::debug!(
                ?err,
                shard = idx,
                "quic-hy2 hybrid-stream shard poll_ready failed; isolating shard"
            );
        }
    }
    Ok(())
}

fn poll_flush_shard_group(
    shards: &mut [HybridShard; HYBRID_TCP_SHARD_COUNT],
    conn: &Connection,
    guard: &Arc<QuicHy2ConnGuard>,
    fail_on_error: bool,
    cx: &mut Context<'_>,
) -> Result<(), TunnelError> {
    for (idx, shard) in shards.iter_mut().enumerate() {
        if matches!(shard, HybridShard::Opening { .. }) {
            let _ = poll_opening_shard(shard, conn, guard, fail_on_error, cx)?;
        }
        if let HybridShard::Ready { writer } = shard {
            match Pin::new(writer).poll_flush(cx) {
                Poll::Ready(Ok(())) | Poll::Pending => {}
                Poll::Ready(Err(err)) => {
                    *shard = HybridShard::Closed;
                    if conn.close_reason().is_some() || fail_on_error {
                        if conn.close_reason().is_none() {
                            conn.close(1u32.into(), b"l4mux shard flush error");
                        }
                        return Err(err);
                    }
                    tracing::debug!(
                        ?err,
                        shard = idx,
                        "quic-hy2 hybrid-stream shard poll_flush failed; isolating shard"
                    );
                }
            }
        }
    }
    Ok(())
}

fn poll_close_shard_group(
    shards: &mut [HybridShard; HYBRID_TCP_SHARD_COUNT],
    conn: &Connection,
    guard: &Arc<QuicHy2ConnGuard>,
    cx: &mut Context<'_>,
) -> Result<bool, TunnelError> {
    let mut any_pending = false;
    for shard in shards.iter_mut() {
        if let HybridShard::Opening { pending, .. } = shard {
            if pending.is_empty() {
                *shard = HybridShard::Closed;
            } else if poll_opening_shard(shard, conn, guard, false, cx)?.is_pending() {
                any_pending = true;
            }
        }
        if let HybridShard::Ready { writer } = shard {
            match Pin::new(writer).poll_close(cx) {
                Poll::Pending => {
                    any_pending = true;
                }
                Poll::Ready(Ok(())) => {
                    *shard = HybridShard::Closed;
                }
                Poll::Ready(Err(err)) => {
                    *shard = HybridShard::Closed;
                    if conn.close_reason().is_some() {
                        return Err(err);
                    }
                }
            }
        }
    }
    Ok(any_pending)
}

impl Sink<ZCPacket> for QuicHy2PacketSink {
    type Error = TunnelError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        this.sync_send_window();
        ready!(this.poll_pending_dgram(cx))?;
        ready!(this.poll_pending_shard_pkt(cx))?;
        let shard_waker = this.shard_waker.clone();
        let mut shard_cx = Context::from_waker(&shard_waker);
        if let Some(shards) = this.l4_mux_shards.as_deref_mut() {
            poll_ready_shard_group(shards, &this.conn, &this._guard, true, &mut shard_cx)?;
        }
        if let Some(shards) = this.l3_hybrid_shards.as_deref_mut() {
            poll_ready_shard_group(shards, &this.conn, &this._guard, false, &mut shard_cx)?;
        }
        Pin::new(&mut this.framed_writer).poll_ready(cx)
    }

    fn start_send(self: Pin<&mut Self>, pkt: ZCPacket) -> Result<(), Self::Error> {
        let this = self.get_mut();
        if (this.l4_mux_shards.is_some() || this.l3_hybrid_shards.is_some())
            && let Some(target) = should_route_on_hybrid_shard(this.profile, &pkt)
        {
            return this.send_on_hybrid_shard(target, pkt);
        }

        let is_lossy = pkt.is_lossy();
        let is_ping_pong = !this.profile.is_hybrid_stream() && is_heartbeat_pkt(&pkt);
        let fragmentable = is_fragmentable_datagram_pkt(&pkt);

        if is_lossy || is_ping_pong {
            let max_dgram = this.conn.max_datagram_size().unwrap_or(0);
            let dummy_len = PEER_MANAGER_HEADER_SIZE + pkt.payload_len();
            if dummy_len <= max_dgram {
                let dgram_bytes = pkt.convert_type(ZCPacketType::DummyTunnel).into_bytes();
                if is_ping_pong {
                    if this.conn.datagram_send_buffer_space() < dummy_len {
                        let fallback_buf = dgram_bytes
                            .try_into_mut()
                            .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
                        let fallback_pkt =
                            ZCPacket::new_from_buf(fallback_buf, ZCPacketType::DummyTunnel);
                        return Pin::new(&mut this.framed_writer).start_send(fallback_pkt);
                    }
                    match this.conn.send_datagram(dgram_bytes.clone()) {
                        Ok(()) => return Ok(()),
                        Err(
                            quinn::SendDatagramError::TooLarge
                            | quinn::SendDatagramError::UnsupportedByPeer
                            | quinn::SendDatagramError::Disabled,
                        ) => {
                            let fallback_buf = dgram_bytes
                                .try_into_mut()
                                .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
                            let fallback_pkt =
                                ZCPacket::new_from_buf(fallback_buf, ZCPacketType::DummyTunnel);
                            return Pin::new(&mut this.framed_writer).start_send(fallback_pkt);
                        }
                        Err(quinn::SendDatagramError::ConnectionLost(err)) => {
                            return Err(anyhow::Error::new(err)
                                .context("quic-hy2 datagram send lost connection")
                                .into());
                        }
                    }
                } else {
                    let mut dropped_len = None;
                    let res =
                        this.pending_dgram
                            .send_or_enqueue_one(&this.conn, dgram_bytes, |l| {
                                dropped_len = Some(l);
                            });
                    if let Some(l) = dropped_len {
                        this.record_saturated_dgram_drop(l, 0);
                    }
                    return res;
                }
            } else if is_lossy && fragmentable && this.peer_supports_dgram_frag {
                // Never fall back to Stream 0 for Data / L4MuxUdp once the peer supports
                // Hysteria-2-style QUIC DATAGRAM fragmentation: fragment and send over DATAGRAM,
                // or drop cleanly if oversized beyond the bounded fragment budget.
                let dgram_bytes = pkt.convert_type(ZCPacketType::DummyTunnel).into_bytes();
                if let Some(frags) =
                    fragment_datagram_bytes(&dgram_bytes, max_dgram, &this.dgram_frag_pkt_id)
                {
                    let mut dropped_len = None;
                    let res = this
                        .pending_dgram
                        .send_or_enqueue_batch(&this.conn, frags, |l| {
                            dropped_len = Some(l);
                        });
                    if let Some(l) = dropped_len {
                        this.record_saturated_dgram_drop(l, 0);
                    }
                    return res;
                }
                this.record_saturated_dgram_drop(dummy_len, max_dgram);
                return Ok(());
            }
        }

        Pin::new(&mut this.framed_writer).start_send(pkt)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        this.sync_send_window();
        let mut any_pending = this.poll_pending_dgram(cx)?.is_pending();
        if Pin::new(&mut this.framed_writer)
            .poll_flush(cx)?
            .is_pending()
        {
            any_pending = true;
        }
        let shard_waker = this.shard_waker.clone();
        let mut shard_cx = Context::from_waker(&shard_waker);
        let _ = this.poll_pending_shard_pkt(&mut shard_cx)?;
        if let Some(shards) = this.l4_mux_shards.as_deref_mut() {
            poll_flush_shard_group(shards, &this.conn, &this._guard, true, &mut shard_cx)?;
        }
        if let Some(shards) = this.l3_hybrid_shards.as_deref_mut() {
            poll_flush_shard_group(shards, &this.conn, &this._guard, false, &mut shard_cx)?;
        }
        if any_pending {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        let this = self.get_mut();
        this.pending_dgram.clear();
        let mut any_pending = false;
        match this.poll_pending_shard_pkt(cx) {
            Poll::Pending => any_pending = true,
            Poll::Ready(Ok(())) => {}
            Poll::Ready(Err(err)) => {
                if this.conn.close_reason().is_some() {
                    return Poll::Ready(Err(err));
                }
            }
        }
        if !this.stream0_closed {
            if Pin::new(&mut this.framed_writer)
                .poll_close(cx)?
                .is_pending()
            {
                any_pending = true;
            } else {
                this.stream0_closed = true;
            }
        }
        if let Some(shards) = this.l4_mux_shards.as_deref_mut()
            && poll_close_shard_group(shards, &this.conn, &this._guard, cx)?
        {
            any_pending = true;
        }
        if let Some(shards) = this.l3_hybrid_shards.as_deref_mut()
            && poll_close_shard_group(shards, &this.conn, &this._guard, cx)?
        {
            any_pending = true;
        }
        if any_pending {
            return Poll::Pending;
        }
        this.conn.close(0u32.into(), b"done");
        Poll::Ready(Ok(()))
    }
}

struct HybridShardStream {
    reader: FramedReader<RecvStream>,
    conn: Connection,
    is_reliable_l4_mux: bool,
    saw_l4_mux_tcp: bool,
}

impl Stream for HybridShardStream {
    type Item = ZCPacket;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match Pin::new(&mut this.reader).poll_next(cx) {
            Poll::Ready(Some(Ok(pkt))) => {
                if is_l4_mux_tcp_pkt(&pkt) {
                    this.saw_l4_mux_tcp = true;
                }
                Poll::Ready(Some(pkt))
            }
            Poll::Ready(Some(Err(err))) => {
                if (this.is_reliable_l4_mux || this.saw_l4_mux_tcp)
                    && this.conn.close_reason().is_none()
                {
                    tracing::warn!(
                        ?err,
                        is_reliable_l4_mux = this.is_reliable_l4_mux,
                        saw_l4_mux_tcp = this.saw_l4_mux_tcp,
                        "quic-hy2 reliable L4Mux shard read error; closing QUIC connection"
                    );
                    this.conn.close(1u32.into(), b"l4mux shard read error");
                } else {
                    tracing::debug!(
                        ?err,
                        "quic-hy2 hybrid-stream shard read error; dropping shard"
                    );
                }
                Poll::Ready(None)
            }
            Poll::Ready(None) => {
                if (this.is_reliable_l4_mux || this.saw_l4_mux_tcp)
                    && this.conn.close_reason().is_none()
                {
                    tracing::warn!(
                        is_reliable_l4_mux = this.is_reliable_l4_mux,
                        saw_l4_mux_tcp = this.saw_l4_mux_tcp,
                        "quic-hy2 reliable L4Mux shard ended unexpectedly; closing QUIC connection"
                    );
                    this.conn.close(1u32.into(), b"l4mux shard unexpected eof");
                }
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

enum AcceptedUniHeader {
    Control(RecvStream),
    Data {
        reader: FramedReader<RecvStream>,
        is_reliable_l4_mux: bool,
    },
    HeaderError,
    Ignore,
}

async fn read_hybrid_uni_header(mut recv: RecvStream) -> AcceptedUniHeader {
    let mut tag = [0u8; 1];
    match recv.read_exact(&mut tag).await {
        Ok(()) if tag[0] == tls::H3_STREAM_TYPE_CONTROL => AcceptedUniHeader::Control(recv),
        Ok(()) if tag[0] == ET_L4MUX_STREAM_MAGIC => AcceptedUniHeader::Data {
            reader: FramedReader::new(recv, QUIC_HY2_MAX_FRAME_SIZE),
            is_reliable_l4_mux: true,
        },
        Ok(()) if tag[0] == ET_DATA_STREAM_MAGIC => AcceptedUniHeader::Data {
            reader: FramedReader::new(recv, QUIC_HY2_MAX_FRAME_SIZE),
            is_reliable_l4_mux: false,
        },
        Ok(_) => {
            let _ = recv.stop(0u32.into());
            AcceptedUniHeader::Ignore
        }
        Err(_) => AcceptedUniHeader::HeaderError,
    }
}

async fn drain_h3_control_stream(mut recv: RecvStream) -> RecvStream {
    let mut buf = [0u8; 256];
    loop {
        match recv.read(&mut buf).await {
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return recv,
        }
    }
}

struct HybridStreamState {
    framed_reader: FramedReader<RecvStream>,
    conn: Connection,
    _guard: Arc<QuicHy2ConnGuard>,
    enable_hybrid_uni: bool,
    is_hybrid_stream: bool,
    peer_supports_dedicated_l4_mux_shards: bool,
    dgram_reassembler: Hy2DatagramReassembler,
    uni_header_futs: FuturesUnordered<Pin<Box<dyn Future<Output = AcceptedUniHeader> + Send>>>,
    control_drains: FuturesUnordered<Pin<Box<dyn Future<Output = RecvStream> + Send>>>,
    retained_ctrl_streams: Vec<RecvStream>,
    shard_readers: SelectAll<HybridShardStream>,
    terminated: bool,
}

fn build_hybrid_packet_stream(
    recv: RecvStream,
    conn: Connection,
    guard: Arc<QuicHy2ConnGuard>,
    is_hybrid_stream: bool,
    peer_supports_dedicated_l4_mux_shards: bool,
) -> Pin<Box<dyn ZCPacketStream>> {
    let framed_reader = FramedReader::new_with_associate_data(
        recv,
        QUIC_HY2_MAX_FRAME_SIZE,
        Some(Box::new(guard.clone())),
    );
    let initial_state = HybridStreamState {
        framed_reader,
        conn,
        _guard: guard,
        enable_hybrid_uni: true,
        is_hybrid_stream,
        peer_supports_dedicated_l4_mux_shards,
        dgram_reassembler: Hy2DatagramReassembler::default(),
        uni_header_futs: FuturesUnordered::new(),
        control_drains: FuturesUnordered::new(),
        retained_ctrl_streams: Vec::new(),
        shard_readers: SelectAll::new(),
        terminated: false,
    };

    let stream = stream::unfold(initial_state, |mut state| async move {
        if state.terminated {
            return None;
        }
        loop {
            tokio::select! {
                stream_item = state.framed_reader.next() => {
                    match stream_item {
                        Some(Ok(pkt)) => {
                            return Some((Ok(pkt), state));
                        }
                        Some(Err(err)) => {
                            state.terminated = true;
                            return Some((Err(err), state));
                        }
                        None => {
                            return None;
                        }
                    }
                }
                dgram_res = state.conn.read_datagram() => {
                    match dgram_res {
                        Ok(dgram) => {
                            if Hy2DatagramReassembler::is_fragment_datagram(&dgram) {
                                if let Some(pkt) = state
                                    .dgram_reassembler
                                    .push_fragment(&dgram, Instant::now())
                                {
                                    return Some((Ok(pkt), state));
                                }
                                continue;
                            }
                            if dgram.len() < PEER_MANAGER_HEADER_SIZE {
                                tracing::debug!(len = dgram.len(), "drop undersized quic-hy2 datagram");
                                continue;
                            }
                            let buf = dgram
                                .try_into_mut()
                                .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
                            let pkt = ZCPacket::new_from_buf(buf, ZCPacketType::DummyTunnel);
                            return Some((Ok(pkt), state));
                        }
                        Err(
                            ConnectionError::ApplicationClosed(_)
                            | ConnectionError::LocallyClosed,
                        ) => {
                            return None;
                        }
                        Err(err) => {
                            state.terminated = true;
                            let tunnel_err: TunnelError = anyhow::Error::new(err)
                                .context("quic-hy2 connection lost")
                                .into();
                            return Some((Err(tunnel_err), state));
                        }
                    }
                }
                uni_res = state.conn.accept_uni(), if state.enable_hybrid_uni => {
                    match uni_res {
                        Ok(uni_recv) => {
                            state.uni_header_futs.push(Box::pin(read_hybrid_uni_header(uni_recv)));
                        }
                        Err(
                            ConnectionError::ApplicationClosed(_)
                            | ConnectionError::LocallyClosed,
                        ) => {
                            return None;
                        }
                        Err(err) => {
                            state.terminated = true;
                            let tunnel_err: TunnelError = anyhow::Error::new(err)
                                .context("quic-hy2 accept_uni connection lost")
                                .into();
                            return Some((Err(tunnel_err), state));
                        }
                    }
                }
                Some(accepted) = state.uni_header_futs.next(), if !state.uni_header_futs.is_empty() => {
                    match accepted {
                        AcceptedUniHeader::Control(ctrl_recv) => {
                            state.control_drains.push(Box::pin(drain_h3_control_stream(ctrl_recv)));
                        }
                        AcceptedUniHeader::Data {
                            reader,
                            is_reliable_l4_mux,
                        } => {
                            // Capable peers (v4.0.0-11+) always tag dedicated L4Mux shards with
                            // ET_L4MUX_STREAM_MAGIC (0x4d) and raw L3 shards with
                            // ET_DATA_STREAM_MAGIC (0x54). Trust the decoded magic directly so
                            // a hybrid-stream sender's raw L3 shard reset never closes a
                            // jitter-bbr/baseline receiver's QUIC connection. Only fall back to
                            // treating 0x54 as reliable for legacy peers lacking dedicated shards.
                            let reliable_shard = if state.peer_supports_dedicated_l4_mux_shards {
                                is_reliable_l4_mux
                            } else {
                                is_reliable_l4_mux || !state.is_hybrid_stream
                            };
                            state.shard_readers.push(HybridShardStream {
                                reader,
                                conn: state.conn.clone(),
                                is_reliable_l4_mux: reliable_shard,
                                saw_l4_mux_tcp: false,
                            });
                        }
                        AcceptedUniHeader::HeaderError => {
                            if state.conn.close_reason().is_none() {
                                tracing::warn!(
                                    "quic-hy2 unclassifiable uni shard header read failed; closing QUIC connection"
                                );
                                state.conn.close(1u32.into(), b"uni shard header error");
                            }
                        }
                        AcceptedUniHeader::Ignore => {}
                    }
                }
                Some(ctrl_recv) = state.control_drains.next(), if !state.control_drains.is_empty() => {
                    if state.retained_ctrl_streams.len() < 4 {
                        state.retained_ctrl_streams.push(ctrl_recv);
                    }
                }
                Some(pkt) = state.shard_readers.next(), if !state.shard_readers.is_empty() => {
                    return Some((Ok(pkt), state));
                }
            }
        }
    });

    Box::pin(stream)
}

#[allow(clippy::too_many_arguments)]
fn build_quic_hy2_tunnel(
    conn: Connection,
    endpoint: Endpoint,
    send: SendStream,
    recv: RecvStream,
    local_ctrl_stream: SendStream,
    active_conns: Arc<AtomicUsize>,
    profile: QuicHy2Profile,
    brutal_state: Option<Arc<BrutalSharedState>>,
    peer_supports_dgram_frag: bool,
    info: TunnelInfo,
) -> Box<dyn Tunnel> {
    let guard = QuicHy2ConnGuard::new(conn.clone(), local_ctrl_stream, endpoint, active_conns);
    let packet_stream = build_hybrid_packet_stream(
        recv,
        conn.clone(),
        guard.clone(),
        profile.is_hybrid_stream(),
        peer_supports_dgram_frag,
    );
    let flush_notifier = Arc::new(tokio::sync::Notify::new());
    let dgram_frag_pkt_id = Arc::new(AtomicU32::new(1));
    let bypass_conn = conn.clone();
    let dgram_bypass_conn = conn.clone();
    let is_hybrid_stream = profile.is_hybrid_stream();
    let can_bypass: Arc<dyn Fn(&ZCPacket) -> bool + Send + Sync> = Arc::new(move |pkt| {
        let Some(max_dgram) = bypass_conn.max_datagram_size() else {
            return false;
        };
        if should_route_on_hybrid_shard(profile, pkt).is_some() {
            return false;
        }
        let is_lossy = pkt.is_lossy();
        let is_ping_pong = !is_hybrid_stream && is_heartbeat_pkt(pkt);
        if !is_lossy && !is_ping_pong {
            return false;
        }
        let dummy_len = PEER_MANAGER_HEADER_SIZE + pkt.payload_len();
        if dummy_len <= max_dgram {
            return true;
        }
        is_lossy
            && peer_supports_dgram_frag
            && is_fragmentable_datagram_pkt(pkt)
            && can_fragment_dgram_len(dummy_len, max_dgram)
    });
    let packet_sink = Box::pin(QuicHy2PacketSink::new(
        send,
        conn,
        guard,
        profile,
        brutal_state,
        peer_supports_dgram_frag,
        dgram_frag_pkt_id.clone(),
        flush_notifier.clone(),
    )) as Pin<Box<dyn ZCPacketSink>>;
    Box::new(
        TunnelWrapper::new(packet_stream, packet_sink, Some(info))
            .with_flush_notifier(flush_notifier)
            .with_bypass_sink(DatagramBypassSink {
                sink: Box::pin(QuicHy2DatagramBypassSink::new(
                    dgram_bypass_conn,
                    peer_supports_dgram_frag,
                    dgram_frag_pkt_id,
                )),
                can_bypass,
            }),
    )
}

#[derive(Debug)]
struct ActiveCountCounter(Arc<AtomicUsize>);

impl ListenerConnectionCounter for ActiveCountCounter {
    fn get(&self) -> Option<u32> {
        Some(u32::try_from(self.0.load(Ordering::Relaxed)).unwrap_or(u32::MAX))
    }
}

struct CachedServerTlsConfig {
    server_sni: String,
    cert_path: String,
    key_path: String,
    tls_cache: ServerTlsConfigCache,
    quic_crypto: parking_lot::Mutex<Arc<quinn::crypto::rustls::QuicServerConfig>>,
}

impl CachedServerTlsConfig {
    fn new(server_sni: String, cert_path: String, key_path: String) -> anyhow::Result<Self> {
        let tls_cache = ServerTlsConfigCache::new();
        let (tls_cfg, _) =
            tls_cache.get_or_reload(&server_sni, &cert_path, &key_path, &[ALPN_H3.to_vec()])?;
        let quic_crypto = Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(tls_cfg)
                .context("failed to create QuicServerConfig from TLS 1.3 config")?,
        );
        Ok(Self {
            server_sni,
            cert_path,
            key_path,
            tls_cache,
            quic_crypto: parking_lot::Mutex::new(quic_crypto),
        })
    }

    async fn current_quic_crypto(
        &self,
    ) -> (
        Arc<quinn::crypto::rustls::QuicServerConfig>,
        bool, /* reloaded */
    ) {
        match self
            .tls_cache
            .get_or_reload_async(
                &self.server_sni,
                &self.cert_path,
                &self.key_path,
                &[ALPN_H3.to_vec()],
            )
            .await
        {
            Ok((tls_cfg, true)) => {
                if let Ok(rebuilt) = quinn::crypto::rustls::QuicServerConfig::try_from(tls_cfg) {
                    let rebuilt = Arc::new(rebuilt);
                    *self.quic_crypto.lock() = rebuilt.clone();
                    return (rebuilt, true);
                }
                (self.quic_crypto.lock().clone(), false)
            }
            Ok((_, false)) => (self.quic_crypto.lock().clone(), false),
            Err(err) => {
                tracing::warn!(
                    ?err,
                    "quic-hy2 server TLS reload failed; retaining active QuicServerConfig"
                );
                (self.quic_crypto.lock().clone(), false)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_accept_loop(
    endpoint: Endpoint,
    local_url: url::Url,
    network_name: String,
    auth_secret: [u8; 32],
    server_rx_bps: u64,
    server_tx_mbps: u32,
    accept_peer_rx_mbps: u32,
    is_ipv6: bool,
    stealth_mode: StealthMode,
    profile: QuicHy2Profile,
    server_tls_cache: Arc<CachedServerTlsConfig>,
    active_conns: Arc<AtomicUsize>,
    brutal_pool: Arc<BrutalActivityPool>,
    completed_tx: Sender<Box<dyn Tunnel>>,
) {
    let handshakes = Arc::new(Semaphore::new(QUIC_HY2_MAX_CONCURRENT_HANDSHAKES));
    let mut tasks = JoinSet::new();

    loop {
        tokio::select! {
            Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                if let Ok(Some(tunnel)) = joined
                    && completed_tx.send(tunnel).await.is_err()
                {
                    break;
                }
            }
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    break;
                };
                let Ok(permit) = handshakes.clone().try_acquire_owned() else {
                    tracing::debug!(
                        remote_addr = ?incoming.remote_address(),
                        "quic-hy2 concurrent handshake cap reached; refusing incoming connection"
                    );
                    incoming.refuse();
                    continue;
                };
                let remote_addr = incoming.remote_address();
                let endpoint_clone = endpoint.clone();
                let local_url_clone = local_url.clone();
                let active_conns_clone = active_conns.clone();
                let server_tls_cache_clone = server_tls_cache.clone();
                let brutal_pool_clone = brutal_pool.clone();
                let network_name_clone = network_name.clone();
                tasks.spawn(async move {
                    let (server_crypto, reloaded) = server_tls_cache_clone.current_quic_crypto().await;
                    if reloaded {
                        let default_transport =
                            build_hy2_transport_config(is_ipv6, None, stealth_mode, profile);
                        endpoint_clone.set_server_config(Some(build_server_config(
                            server_crypto.clone(),
                            default_transport,
                        )));
                    }
                    let brutal_state = (server_tx_mbps > 0).then(|| {
                        BrutalSharedState::from_mbps_with_pool(
                            server_tx_mbps,
                            active_conns_clone.clone(),
                            brutal_pool_clone.clone(),
                        )
                    });
                    let dynamic_state = (server_tx_mbps == 0
                        && accept_peer_rx_mbps > 0
                        && !matches!(profile, QuicHy2Profile::JitterCubic))
                    .then(|| {
                        DynamicHy2SharedState::new_with_pool(
                            mbps_to_bytes_per_sec(accept_peer_rx_mbps),
                            active_conns_clone.clone(),
                            Some(brutal_pool_clone),
                        )
                    });
                    let per_conn_transport = build_hy2_transport_config_with_dynamic(
                        is_ipv6,
                        brutal_state.clone(),
                        dynamic_state.clone(),
                        stealth_mode,
                        profile,
                        Some((&network_name_clone, true)),
                    );
                    let per_conn_server_cfg =
                        Arc::new(build_server_config(server_crypto, per_conn_transport));

                    let connecting = match incoming.accept_with(per_conn_server_cfg) {
                        Ok(c) => c,
                        Err(err) => {
                            tracing::debug!(?err, ?remote_addr, "quic-hy2 incoming.accept_with failed");
                            return None;
                        }
                    };
                    let conn = match tokio::time::timeout(QUIC_HY2_CONNECT_TIMEOUT, connecting).await {
                        Ok(Ok(c)) => c,
                        Ok(Err(err)) => {
                            tracing::debug!(?err, ?remote_addr, "quic-hy2 server handshake failed");
                            return None;
                        }
                        Err(_) => {
                            tracing::debug!(?remote_addr, "quic-hy2 server handshake timed out");
                            return None;
                        }
                    };
                    let (send, recv, ctrl_send, outcome) = match server_authenticate_connection_with_permit(
                        &conn,
                        &auth_secret,
                        server_rx_bps,
                        Some(permit),
                    )
                    .await
                    {
                        Ok(res) => res,
                        Err(err) => {
                            tracing::debug!(?err, ?remote_addr, "quic-hy2 inbound probe/auth rejected");
                            return None;
                        }
                    };
                    if let Some(brutal) = &brutal_state {
                        brutal.set_negotiated_peer_rx_bps(outcome.peer_rx_bps);
                    }
                    if let Some(dynamic) = &dynamic_state {
                        dynamic.commit_peer_rx_bps(outcome.peer_rx_bps);
                    }
                    let remote_url = build_url_from_socket_addr(&remote_addr.to_string(), QUIC_HY2_SCHEME);
                    let info = TunnelInfo {
                        tunnel_type: QUIC_HY2_SCHEME.to_owned(),
                        local_addr: Some(local_url_clone.into()),
                        remote_addr: Some(remote_url.clone().into()),
                        resolved_remote_addr: Some(remote_url.into()),
                    };
                    Some(build_quic_hy2_tunnel(
                        conn,
                        endpoint_clone,
                        send,
                        recv,
                        ctrl_send,
                        active_conns_clone,
                        profile,
                        brutal_state,
                        outcome.peer_supports_dgram_frag,
                        info,
                    ))
                });
            }
        }
    }
}

pub struct QuicHy2TunnelListener {
    listen_url: url::Url,
    bound_url: Option<url::Url>,
    options: QuicHy2Options,
    endpoint: Option<Endpoint>,
    completed_rx: Option<Receiver<Box<dyn Tunnel>>>,
    accept_task: Option<AbortOnDropHandle<()>>,
    active_conns: Arc<AtomicUsize>,
    brutal_pool: Arc<BrutalActivityPool>,
}

impl fmt::Debug for QuicHy2TunnelListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicHy2TunnelListener")
            .field("listen_url", &self.listen_url)
            .field("bound_url", &self.bound_url)
            .field("listening", &self.endpoint.is_some())
            .finish()
    }
}

impl QuicHy2TunnelListener {
    pub fn new(listen_url: url::Url, options: QuicHy2Options) -> Self {
        let active_conns = options
            .active_conns
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicUsize::new(0)));
        let brutal_pool = options
            .brutal_activity_pool
            .clone()
            .unwrap_or_else(|| Arc::new(BrutalActivityPool::new()));
        Self {
            listen_url,
            bound_url: None,
            options,
            endpoint: None,
            completed_rx: None,
            accept_task: None,
            active_conns,
            brutal_pool,
        }
    }

    async fn resolve_listen_addr(&self) -> anyhow::Result<SocketAddr> {
        let addrs = socket_addrs(&self.listen_url, || Some(QUIC_HY2_DEFAULT_PORT))
            .await
            .with_context(|| {
                format!("failed to resolve quic-hy2 listen url {}", self.listen_url)
            })?;
        addrs
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no socket address found for {}", self.listen_url))
    }
}

#[async_trait]
impl SocketListener for QuicHy2TunnelListener {
    type Accepted = Box<dyn Tunnel>;

    async fn listen(&mut self) -> anyhow::Result<()> {
        if self.endpoint.is_some() {
            return Ok(());
        }

        let profile = QuicHy2Profile::resolve(&self.listen_url, &self.options.quic_hy2_profile)?;

        if self.options.stealth_first && self.options.network_secret.trim().is_empty() {
            tracing::warn!(
                target: "easytier::tunnel::quic_hy2",
                network_name = %self.options.network_name,
                "quic-hy2 listener starting in stealth-first posture with an empty network_secret; anyone who knows network_name can authenticate to this endpoint"
            );
        }

        let bind_addr = self.resolve_listen_addr().await?;
        let tunnel_url = TunnelUrl::from(self.listen_url.clone());
        let bind_dev = match tunnel_url.bind_dev() {
            Some(dev) => BindDev::Custom(dev),
            None if self.options.bind_device && !bind_addr.ip().is_unspecified() => BindDev::Auto,
            None => BindDev::Disabled,
        };
        let stealth_mode = StealthMode::resolve(&self.listen_url, &self.options.stealth_mode);
        let salamander_psk =
            derive_salamander_psk(&self.options.network_name, &self.options.network_secret);

        let reuse_addr = bind_addr.port() != 0 && !cfg!(target_os = "windows");
        let udp_socket = bind_quinn_stealth_socket(BoundStealthUdpOptions {
            bind_addr,
            remote_addr: None,
            bind_dev,
            net_ns: NetNS::from_socket_context(&self.options.socket_context),
            only_v6: bind_addr.is_ipv6(),
            reuse_addr,
            socket_mark: self.options.socket_context.socket_mark,
            need_protect: self.options.need_protect,
            stealth_mode,
            salamander_psk,
        })
        .await?;

        let actual_local = udp_socket.local_addr()?;
        let mut bound_url = self.listen_url.clone();
        let _ = bound_url.set_ip_host(actual_local.ip());
        let _ = bound_url.set_port(Some(actual_local.port()));
        apply_stealth_mode_query(&mut bound_url, stealth_mode);

        let server_sni = resolve_client_sni(
            &self.listen_url,
            &self.options.stealth_sni,
            &self.options.network_name,
        );
        let server_tls_cache = Arc::new(CachedServerTlsConfig::new(
            server_sni,
            self.options.stealth_cert_path.clone(),
            self.options.stealth_key_path.clone(),
        )?);
        let (server_crypto, _) = server_tls_cache.current_quic_crypto().await;
        let tx_mbps = resolve_mbps_param(&self.listen_url, "tx_mbps", self.options.quic_tx_mbps);
        let rx_mbps = resolve_mbps_param(&self.listen_url, "rx_mbps", self.options.quic_rx_mbps);
        let accept_peer_rx_mbps = resolve_mbps_param(
            &self.listen_url,
            "accept_peer_rx_mbps",
            self.options.quic_accept_peer_rx_mbps,
        );
        let default_transport =
            build_hy2_transport_config(actual_local.is_ipv6(), None, stealth_mode, profile);
        let server_config = build_server_config(server_crypto, default_transport);

        let runtime = default_runtime().ok_or_else(|| {
            anyhow::anyhow!("no async runtime available for QuicHy2TunnelListener")
        })?;
        let endpoint = Endpoint::new_with_abstract_socket(
            build_endpoint_config(stealth_mode),
            Some(server_config),
            udp_socket,
            runtime,
        )?;

        let auth_secret =
            derive_auth_secret_key(&self.options.network_name, &self.options.network_secret);
        let (completed_tx, completed_rx) = channel(128);
        let accept_task = AbortOnDropHandle::new(tokio::spawn(run_accept_loop(
            endpoint.clone(),
            bound_url.clone(),
            self.options.network_name.clone(),
            auth_secret,
            mbps_to_bytes_per_sec(rx_mbps),
            tx_mbps,
            accept_peer_rx_mbps,
            actual_local.is_ipv6(),
            stealth_mode,
            profile,
            server_tls_cache,
            self.active_conns.clone(),
            self.brutal_pool.clone(),
            completed_tx,
        )));

        self.bound_url = Some(bound_url);
        self.endpoint = Some(endpoint);
        self.completed_rx = Some(completed_rx);
        self.accept_task = Some(accept_task);
        Ok(())
    }

    async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
        let rx = self
            .completed_rx
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("QuicHy2TunnelListener is not listening"))?;
        rx.recv()
            .await
            .ok_or_else(|| anyhow::anyhow!(TunnelError::Shutdown))
    }

    fn local_url(&self) -> url::Url {
        if let Some(bound) = &self.bound_url {
            return bound.clone();
        }
        let mut url = self.listen_url.clone();
        let stealth_mode = StealthMode::resolve(&self.listen_url, &self.options.stealth_mode);
        apply_stealth_mode_query(&mut url, stealth_mode);
        url
    }

    fn connection_counter(&self) -> Arc<dyn ListenerConnectionCounter> {
        Arc::new(ActiveCountCounter(self.active_conns.clone()))
    }
}

impl Drop for QuicHy2TunnelListener {
    fn drop(&mut self) {
        self.accept_task.take();
        self.completed_rx.take();
        if let Some(endpoint) = self.endpoint.take() {
            // Stop accepting new inbound handshakes without killing already-accepted tunnels;
            // each accepted Tunnel retains its own Endpoint + Connection inside QuicHy2ConnGuard.
            endpoint.set_server_config(None);
        }
    }
}

struct EndpointCloseOnDrop {
    endpoint: Option<Endpoint>,
    conn: Option<Connection>,
}

impl Drop for EndpointCloseOnDrop {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            conn.close(0u32.into(), b"connect aborted");
        }
        if let Some(endpoint) = self.endpoint.take() {
            endpoint.close(0u32.into(), b"connect aborted");
        }
    }
}

pub struct QuicHy2TunnelConnector {
    remote_url: url::Url,
    options: QuicHy2Options,
    active_conns: Arc<AtomicUsize>,
    brutal_pool: Arc<BrutalActivityPool>,
}

impl fmt::Debug for QuicHy2TunnelConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuicHy2TunnelConnector")
            .field("remote_url", &self.remote_url)
            .finish()
    }
}

fn can_route_udp(target: SocketAddr) -> bool {
    let bind_addr: SocketAddr = if target.is_ipv4() {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    };
    let Ok(socket) = std::net::UdpSocket::bind(bind_addr) else {
        return false;
    };
    socket.connect(target).is_ok()
}

const MAX_WORKING_ADDR_CACHE: usize = 256;

static LAST_WORKING_HY2_ADDRS: std::sync::LazyLock<
    parking_lot::Mutex<VecDeque<(String, SocketAddr)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(VecDeque::with_capacity(64)));

fn working_addr_cache_key(url: &url::Url) -> Option<String> {
    let host = url.host_str()?;
    let port = url.port().unwrap_or(QUIC_HY2_DEFAULT_PORT);
    Some(format!("{host}:{port}"))
}

fn get_prior_working_addr(url: &url::Url) -> Option<SocketAddr> {
    let key = working_addr_cache_key(url)?;
    let guard = LAST_WORKING_HY2_ADDRS.lock();
    guard
        .iter()
        .rev()
        .find(|(k, _)| *k == key)
        .map(|(_, addr)| *addr)
}

fn record_working_addr(url: &url::Url, addr: SocketAddr) {
    let Some(key) = working_addr_cache_key(url) else {
        return;
    };
    let mut guard = LAST_WORKING_HY2_ADDRS.lock();
    guard.retain(|(k, _)| *k != key);
    if guard.len() >= MAX_WORKING_ADDR_CACHE {
        guard.pop_front();
    }
    guard.push_back((key, addr));
}

fn clear_working_addr(url: &url::Url, addr: SocketAddr) {
    let Some(key) = working_addr_cache_key(url) else {
        return;
    };
    let mut guard = LAST_WORKING_HY2_ADDRS.lock();
    guard.retain(|(k, a)| *k != key || *a != addr);
}

fn order_candidate_addrs_with_prior(
    addrs: Vec<SocketAddr>,
    net_ns: &NetNS,
    prior_working: Option<SocketAddr>,
) -> Vec<SocketAddr> {
    let mut deduped = Vec::with_capacity(addrs.len());
    for addr in addrs {
        if !deduped.contains(&addr) {
            deduped.push(addr);
        }
    }
    let (mut routable, unroutable): (Vec<SocketAddr>, Vec<SocketAddr>) =
        net_ns.run(|| deduped.into_iter().partition(|addr| can_route_udp(*addr)));
    let mut rng = rand::thread_rng();
    routable.shuffle(&mut rng);
    routable.extend(unroutable);
    if let Some(prior) = prior_working
        && let Some(pos) = routable.iter().position(|addr| *addr == prior)
    {
        routable.remove(pos);
        routable.insert(0, prior);
    }
    routable
}

#[allow(dead_code)]
fn order_candidate_addrs(addrs: Vec<SocketAddr>, net_ns: &NetNS) -> Vec<SocketAddr> {
    order_candidate_addrs_with_prior(addrs, net_ns, None)
}

impl QuicHy2TunnelConnector {
    pub fn new(remote_url: url::Url, options: QuicHy2Options) -> Self {
        let active_conns = options
            .active_conns
            .clone()
            .unwrap_or_else(|| Arc::new(AtomicUsize::new(0)));
        let brutal_pool = options
            .brutal_activity_pool
            .clone()
            .unwrap_or_else(|| Arc::new(BrutalActivityPool::new()));
        Self {
            remote_url,
            options,
            active_conns,
            brutal_pool,
        }
    }

    async fn resolve_remote_addrs(&self) -> Result<Vec<SocketAddr>, TunnelError> {
        let net_ns = NetNS::from_socket_context(&self.options.socket_context);
        let addrs = net_ns
            .run_async(|| socket_addrs(&self.remote_url, || Some(QUIC_HY2_DEFAULT_PORT)))
            .await
            .map_err(|e| {
                TunnelError::InvalidAddr(format!(
                    "failed to resolve quic-hy2 url {}: {e}",
                    self.remote_url
                ))
            })?;

        let explicit_ipv6 = matches!(self.remote_url.host(), Some(url::Host::Ipv6(_)));
        let filtered: Vec<SocketAddr> = addrs
            .into_iter()
            .filter(|addr| self.options.enable_ipv6 || explicit_ipv6 || addr.is_ipv4())
            .collect();
        let candidates = order_candidate_addrs_with_prior(
            filtered,
            &net_ns,
            get_prior_working_addr(&self.remote_url),
        );
        if candidates.is_empty() {
            return Err(TunnelError::NoDnsRecordFound(
                easytier_core::tunnel::IpVersion::Both,
            ));
        }
        Ok(candidates)
    }

    async fn connect_to_addr(
        &self,
        remote_addr: SocketAddr,
        profile: QuicHy2Profile,
        attempt_timeout: Duration,
    ) -> Result<Box<dyn Tunnel>, TunnelError> {
        let attempt_deadline = tokio::time::Instant::now() + attempt_timeout;
        let bind_addr = match remote_addr {
            SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };

        let tunnel_url = TunnelUrl::from(self.remote_url.clone());
        let bind_dev = match tunnel_url.bind_dev() {
            Some(dev) => BindDev::Custom(dev),
            None if self.options.bind_device => BindDev::Auto,
            None => BindDev::Disabled,
        };

        let stealth_mode = StealthMode::resolve(&self.remote_url, &self.options.stealth_mode);
        let salamander_psk =
            derive_salamander_psk(&self.options.network_name, &self.options.network_secret);

        let udp_socket = bind_quinn_stealth_socket(BoundStealthUdpOptions {
            bind_addr,
            remote_addr: Some(remote_addr),
            bind_dev,
            net_ns: NetNS::from_socket_context(&self.options.socket_context),
            only_v6: remote_addr.is_ipv6(),
            reuse_addr: false,
            socket_mark: self.options.socket_context.socket_mark,
            need_protect: self.options.need_protect,
            stealth_mode,
            salamander_psk,
        })
        .await?;

        let local_addr = udp_socket.local_addr()?;
        let runtime = default_runtime().ok_or_else(|| {
            TunnelError::InternalError("no async runtime available for quic-hy2".to_owned())
        })?;
        let mut endpoint = Endpoint::new_with_abstract_socket(
            build_endpoint_config(stealth_mode),
            None,
            udp_socket,
            runtime,
        )?;
        let mut cleanup = EndpointCloseOnDrop {
            endpoint: Some(endpoint.clone()),
            conn: None,
        };

        let tx_mbps = resolve_mbps_param(&self.remote_url, "tx_mbps", self.options.quic_tx_mbps);
        let rx_mbps = resolve_mbps_param(&self.remote_url, "rx_mbps", self.options.quic_rx_mbps);
        let accept_peer_rx_mbps = resolve_mbps_param(
            &self.remote_url,
            "accept_peer_rx_mbps",
            self.options.quic_accept_peer_rx_mbps,
        );
        let brutal_state = (tx_mbps > 0).then(|| {
            BrutalSharedState::from_mbps_with_pool(
                tx_mbps,
                self.active_conns.clone(),
                self.brutal_pool.clone(),
            )
        });
        let dynamic_state = (tx_mbps == 0
            && accept_peer_rx_mbps > 0
            && !matches!(profile, QuicHy2Profile::JitterCubic))
        .then(|| {
            DynamicHy2SharedState::new_with_pool(
                mbps_to_bytes_per_sec(accept_peer_rx_mbps),
                self.active_conns.clone(),
                Some(self.brutal_pool.clone()),
            )
        });

        let client_crypto = cached_client_quic_crypto()?;
        let transport = build_hy2_transport_config_with_dynamic(
            remote_addr.is_ipv6(),
            brutal_state.clone(),
            dynamic_state.clone(),
            stealth_mode,
            profile,
            Some((&self.options.network_name, false)),
        );
        let client_cfg = build_client_config(client_crypto, transport);
        endpoint.set_default_client_config(client_cfg.clone());

        let sni = resolve_client_sni(
            &self.remote_url,
            &self.options.stealth_sni,
            &self.options.network_name,
        );
        let connecting = endpoint
            .connect_with(client_cfg, remote_addr, &sni)
            .with_context(|| format!("quic-hy2 failed to initiate connect to {remote_addr}"))?;

        let remaining = attempt_deadline.saturating_duration_since(tokio::time::Instant::now());
        let conn = tokio::time::timeout(remaining, connecting)
            .await
            .map_err(TunnelError::Timeout)?
            .with_context(|| format!("quic-hy2 TLS connect to {remote_addr} failed"))?;
        cleanup.conn = Some(conn.clone());

        let remaining = attempt_deadline.saturating_duration_since(tokio::time::Instant::now());
        let (mut send, mut recv) = tokio::time::timeout(remaining, conn.open_bi())
            .await
            .map_err(TunnelError::Timeout)?
            .context("quic-hy2 open_bi Control Stream 0 failed")?;
        let _ = send.set_priority(10);

        let auth_secret =
            derive_auth_secret_key(&self.options.network_name, &self.options.network_secret);
        let remaining = attempt_deadline.saturating_duration_since(tokio::time::Instant::now());
        let (ctrl_send, outcome) = tokio::time::timeout(
            remaining,
            client_authenticate_stream0(
                &conn,
                &mut send,
                &mut recv,
                &auth_secret,
                mbps_to_bytes_per_sec(rx_mbps),
            ),
        )
        .await
        .map_err(TunnelError::Timeout)??;

        if let Some(brutal) = &brutal_state {
            brutal.set_negotiated_peer_rx_bps(outcome.peer_rx_bps);
        }
        if let Some(dynamic) = &dynamic_state {
            dynamic.commit_peer_rx_bps(outcome.peer_rx_bps);
        }

        let resolved_remote = conn.remote_address();
        let info = TunnelInfo {
            tunnel_type: QUIC_HY2_SCHEME.to_owned(),
            local_addr: Some(
                build_url_from_socket_addr(&local_addr.to_string(), QUIC_HY2_SCHEME).into(),
            ),
            remote_addr: Some(self.remote_url.clone().into()),
            resolved_remote_addr: Some(
                build_url_from_socket_addr(&resolved_remote.to_string(), QUIC_HY2_SCHEME).into(),
            ),
        };

        // Hand connection and endpoint lifecycle cleanly to QuicHy2ConnGuard.
        cleanup.conn = None;
        cleanup.endpoint = None;

        Ok(build_quic_hy2_tunnel(
            conn,
            endpoint,
            send,
            recv,
            ctrl_send,
            self.active_conns.clone(),
            profile,
            brutal_state,
            outcome.peer_supports_dgram_frag,
            info,
        ))
    }

    async fn connect_candidates(
        &self,
        candidates: Vec<SocketAddr>,
        profile: QuicHy2Profile,
    ) -> Result<Box<dyn Tunnel>, TunnelError> {
        let deadline = tokio::time::Instant::now() + QUIC_HY2_CONNECT_TIMEOUT;
        let total = candidates.len();
        let mut last_err: Option<TunnelError> = None;

        for (idx, remote_addr) in candidates.into_iter().enumerate() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let remaining_count = (total - idx) as u32;
            let attempt_timeout = if remaining_count <= 1 {
                remaining
            } else {
                (remaining / remaining_count).max(Duration::from_millis(500).min(remaining))
            };
            match self
                .connect_to_addr(remote_addr, profile, attempt_timeout)
                .await
            {
                Ok(tunnel) => {
                    record_working_addr(&self.remote_url, remote_addr);
                    return Ok(tunnel);
                }
                Err(err) => {
                    clear_working_addr(&self.remote_url, remote_addr);
                    tracing::debug!(
                        ?err,
                        %remote_addr,
                        url = %self.remote_url,
                        "quic-hy2 candidate dial failed"
                    );
                    if matches!(err, TunnelError::ProtocolError(_))
                        || !matches!(last_err, Some(TunnelError::ProtocolError(_)))
                    {
                        last_err = Some(err);
                    }
                }
            }
        }

        Err(last_err.unwrap_or(TunnelError::NoDnsRecordFound(
            easytier_core::tunnel::IpVersion::Both,
        )))
    }

    pub async fn connect_tunnel(&self) -> Result<Box<dyn Tunnel>, TunnelError> {
        if self.remote_url.scheme() != QUIC_HY2_SCHEME {
            return Err(TunnelError::InvalidProtocol(
                self.remote_url.scheme().to_owned(),
            ));
        }

        let profile = QuicHy2Profile::resolve(&self.remote_url, &self.options.quic_hy2_profile)?;
        let candidates = self.resolve_remote_addrs().await?;
        self.connect_candidates(candidates, profile).await
    }
}

#[async_trait]
impl TunnelDialer for QuicHy2TunnelConnector {
    fn remote_url(&self) -> url::Url {
        self.remote_url.clone()
    }

    async fn connect(&self) -> anyhow::Result<Box<dyn Tunnel>> {
        Ok(self.connect_tunnel().await?)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, IoSliceMut},
        sync::Mutex as StdMutex,
        time::Instant,
    };

    use easytier_core::packet::PacketType;
    use futures::SinkExt;
    use quinn::UdpPoller;
    use quinn_proto::congestion::Controller as _;
    use quinn_udp::{RecvMeta, Transmit};

    use super::{
        brutal::{
            BrutalController, BrutalSharedState, build_hy2_transport_config, mbps_to_bytes_per_sec,
        },
        stealth_udp::{SALAMANDER_SALT_LEN, SalamanderUdpSocket, derive_salamander_psk},
        tls::{
            H3_DECOY_404_BODY, H3_DECOY_404_RESPONSE, H3_SETTINGS_FRAME, derive_auto_sni,
            resolve_client_sni,
        },
        *,
    };

    #[derive(Debug)]
    struct RecordedTransmit {
        bytes: Vec<u8>,
        segment_size: Option<usize>,
        destination: SocketAddr,
    }

    #[derive(Debug)]
    struct LoopbackBatchUdpSocket {
        addr: SocketAddr,
        sent: StdMutex<Vec<RecordedTransmit>>,
        recv_queue: StdMutex<Vec<(Vec<u8>, RecvMeta)>>,
    }

    impl LoopbackBatchUdpSocket {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                addr: "127.0.0.1:44000".parse().unwrap(),
                sent: StdMutex::new(Vec::new()),
                recv_queue: StdMutex::new(Vec::new()),
            })
        }
    }

    #[derive(Debug)]
    struct ReadyUdpPoller;

    impl UdpPoller for ReadyUdpPoller {
        fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl quinn::AsyncUdpSocket for LoopbackBatchUdpSocket {
        fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
            Box::pin(ReadyUdpPoller)
        }

        fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
            self.sent.lock().unwrap().push(RecordedTransmit {
                bytes: transmit.contents.to_vec(),
                segment_size: transmit.segment_size,
                destination: transmit.destination,
            });
            Ok(())
        }

        fn poll_recv(
            &self,
            _cx: &mut Context<'_>,
            bufs: &mut [IoSliceMut<'_>],
            meta: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            let mut q = self.recv_queue.lock().unwrap();
            if q.is_empty() {
                return Poll::Pending;
            }
            let count = q.len().min(bufs.len()).min(meta.len());
            for (idx, (data, m)) in q.drain(..count).enumerate() {
                bufs[idx][..data.len()].copy_from_slice(&data);
                meta[idx] = m;
            }
            Poll::Ready(Ok(count))
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(self.addr)
        }

        fn max_transmit_segments(&self) -> usize {
            64
        }

        fn max_receive_segments(&self) -> usize {
            64
        }
    }

    fn make_test_packet(payload: &[u8], packet_type: PacketType) -> ZCPacket {
        let mut pkt = ZCPacket::new_with_payload(payload);
        pkt.fill_peer_manager_hdr(1001, 1002, packet_type as u8);
        pkt
    }

    #[test]
    fn client_sni_resolution_follows_query_flag_domain_and_auto_sni_fallback() {
        let expected_auto = derive_auto_sni("mesh-alpha", None);
        assert_ne!(expected_auto, "www.cloudflare.com");

        let cases = [
            (
                "quic-hy2://198.51.100.10:11014?sni=cdn.example.org",
                "flag.example.net",
                "cdn.example.org",
            ),
            (
                "quic-hy2://198.51.100.10:11014",
                "flag.example.net",
                "flag.example.net",
            ),
            ("quic-hy2://edge.example.com:11014", "", "edge.example.com"),
            ("quic-hy2://198.51.100.10:11014", "", expected_auto.as_str()),
            ("quic-hy2://[2001:db8::1]:11014", "", expected_auto.as_str()),
            ("quic-hy2://localhost:11014", "", expected_auto.as_str()),
            ("quic-hy2://nas.local:11014", "", expected_auto.as_str()),
        ];

        for (raw_url, flag_sni, expected) in cases {
            let url: url::Url = raw_url.parse().unwrap();
            assert_eq!(
                resolve_client_sni(&url, flag_sni, "mesh-alpha"),
                expected,
                "url={raw_url}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn active_prober_without_network_secret_receives_h3_404_decoy_and_zero_easytier_bytes() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server_opts = QuicHy2Options::new("corp-mesh", "top-secret-key");
            server_opts.bind_device = false;
            let mut listener =
                QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), server_opts);
            listener.listen().await.unwrap();
            let listen_url = listener.local_url();
            let server_addr: SocketAddr = format!("127.0.0.1:{}", listen_url.port().unwrap())
                .parse()
                .unwrap();

            // 1. Raw HTTP/3 prober sending an RFC 9114 GET request without EasyTier secret.
            let client_crypto = build_client_quic_crypto().unwrap();
            let transport =
                build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::Baseline);
            let client_cfg = build_client_config(client_crypto, transport);
            let mut prober_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            prober_ep.set_default_client_config(client_cfg);

            let prober_conn = prober_ep
                .connect(server_addr, &derive_auto_sni("corp-mesh", None))
                .unwrap()
                .await
                .unwrap();

            // RFC 9114 §6.2.1 / §7.2.4: server must eagerly open unidirectional Control Stream (0x00 || SETTINGS).
            let mut server_uni = prober_conn.accept_uni().await.unwrap();
            let mut ctrl_prefix = [0u8; 1 + H3_SETTINGS_FRAME.len()];
            server_uni.read_exact(&mut ctrl_prefix).await.unwrap();
            assert_eq!(ctrl_prefix[0], tls::H3_STREAM_TYPE_CONTROL);
            assert_eq!(&ctrl_prefix[1..], &H3_SETTINGS_FRAME);

            let (mut prober_send, mut prober_recv) = prober_conn.open_bi().await.unwrap();
            // Send realistic HTTP/3 HEADERS frame (`GET /`, static QPACK `:method=GET` 0xd1, `:path=/` 0xc1).
            prober_send
                .write_all(&[0x01, 0x04, 0x00, 0x00, 0xd1, 0xc1])
                .await
                .unwrap();
            prober_send.finish().unwrap();

            let response = prober_recv.read_to_end(4096).await.unwrap();
            assert_eq!(response.as_slice(), &H3_DECOY_404_RESPONSE);
            assert_ne!(
                response[0], 0x04,
                "SETTINGS (0x04) is forbidden on bidirectional HTTP/3 request streams"
            );
            assert_eq!(&response[0..6], &[0x01, 0x04, 0x00, 0x00, 0xdb, 0xf4]);
            assert!(response.ends_with(H3_DECOY_404_BODY));

            // 2. Client with WRONG network secret is also rejected with HTTP/3 404 decoy
            //    and never produces an accepted EasyTier Tunnel on the server.
            let mut wrong_opts = QuicHy2Options::new("corp-mesh", "wrong-secret");
            wrong_opts.bind_device = false;
            let wrong_connector = QuicHy2TunnelConnector::new(listen_url.clone(), wrong_opts);
            let err = wrong_connector
                .connect_tunnel()
                .await
                .expect_err("wrong network secret must fail mutual auth");
            assert!(matches!(err, TunnelError::ProtocolError(_)));

            let leaked_accept =
                tokio::time::timeout(Duration::from_millis(150), listener.accept()).await;
            assert!(
                leaked_accept.is_err(),
                "listener must never yield a tunnel for unauthorized probes"
            );

            prober_ep.close(0u32.into(), b"done");
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stealth_h3_and_salamander_roundtrip_datagrams_and_large_control_frames() {
        for mode in ["h3", "salamander"] {
            tokio::time::timeout(Duration::from_secs(10), async move {
                let mut server_opts = QuicHy2Options::new("mesh-v4", "shared-secret-v4");
                server_opts.bind_device = false;
                server_opts.stealth_mode = mode.to_owned();
                server_opts.quic_rx_mbps = 200;

                let listen_url: url::Url = format!("quic-hy2://127.0.0.1:0?stealth={mode}")
                    .parse()
                    .unwrap();
                let mut listener = QuicHy2TunnelListener::new(listen_url, server_opts);
                listener.listen().await.unwrap();
                let dial_url = listener.local_url();

                let server_task = tokio::spawn(async move {
                    let server_tunnel = listener.accept().await.unwrap();
                    assert_eq!(server_tunnel.info().unwrap().tunnel_type, "quic-hy2");
                    let (mut rx, mut tx) = server_tunnel.split();
                    for _ in 0..3 {
                        let pkt = rx.next().await.unwrap().unwrap();
                        tx.send(pkt).await.unwrap();
                    }
                    tx.flush().await.unwrap();
                    // Keep server tunnel alive until client reads all 3 echoed packets.
                    let _ = rx.next().await;
                });

                let mut client_opts = QuicHy2Options::new("mesh-v4", "shared-secret-v4");
                client_opts.bind_device = false;
                client_opts.stealth_mode = mode.to_owned();
                client_opts.quic_tx_mbps = if mode == "salamander" { 100 } else { 0 };
                let connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
                let client_tunnel = connector.connect_tunnel().await.unwrap();
                assert_eq!(client_tunnel.info().unwrap().tunnel_type, "quic-hy2");

                let (mut rx, mut tx) = client_tunnel.split();

                // 1) Lossy Data packet (<= MTU -> QUIC DATAGRAM fast path)
                let small_data = vec![0xA5u8; 512];
                tx.send(make_test_packet(&small_data, PacketType::Data))
                    .await
                    .unwrap();
                let echoed_small = rx.next().await.unwrap().unwrap();
                assert_eq!(echoed_small.payload(), small_data.as_slice());

                // 2) Reliable RPC/HandShake control packet (Stream 0 path)
                let control_payload = b"reliable-control-handshake-payload".to_vec();
                tx.send(make_test_packet(&control_payload, PacketType::HandShake))
                    .await
                    .unwrap();
                let echoed_ctrl = rx.next().await.unwrap().unwrap();
                assert_eq!(echoed_ctrl.payload(), control_payload.as_slice());

                // 3) Large 24 KiB lossy Data packet (> MTU -> seamlessly falls back to Stream 0)
                let jumbo_payload = vec![0x3Cu8; 24 * 1024];
                tx.send(make_test_packet(&jumbo_payload, PacketType::Data))
                    .await
                    .unwrap();
                let echoed_jumbo = rx.next().await.unwrap().unwrap();
                assert_eq!(echoed_jumbo.payload(), jumbo_payload.as_slice());

                tx.close().await.unwrap();
                server_task.await.unwrap();
            })
            .await
            .unwrap_or_else(|_| panic!("roundtrip timed out for stealth={mode}"));
        }
    }

    #[test]
    fn salamander_preserves_uniform_gso_segment_stride_and_unmasks_gro_in_place() {
        let raw_socket = LoopbackBatchUdpSocket::new();
        let psk = derive_salamander_psk("net-gso", "secret-gso");
        let tx_salamander = SalamanderUdpSocket::new(raw_socket.clone(), psk);
        let rx_salamander = SalamanderUdpSocket::new(LoopbackBatchUdpSocket::new(), psk);

        // Build 3-segment GSO batch: 1200B + 1200B + 450B tail.
        let seg0: Vec<u8> = (0..1200).map(|i| (i % 251) as u8).collect();
        let seg1: Vec<u8> = (0..1200).map(|i| ((i + 77) % 251) as u8).collect();
        let seg2: Vec<u8> = (0..450).map(|i| ((i + 133) % 251) as u8).collect();
        let mut gso_plain = Vec::with_capacity(2850);
        gso_plain.extend_from_slice(&seg0);
        gso_plain.extend_from_slice(&seg1);
        gso_plain.extend_from_slice(&seg2);

        let dst: SocketAddr = "198.51.100.42:11014".parse().unwrap();
        quinn::AsyncUdpSocket::try_send(
            tx_salamander.as_ref(),
            &Transmit {
                destination: dst,
                ecn: None,
                contents: &gso_plain,
                segment_size: Some(1200),
                src_ip: None,
            },
        )
        .unwrap();

        let recorded = raw_socket.sent.lock().unwrap();
        assert_eq!(recorded.len(), 1, "3 segments fit in a single GSO sendmsg");
        assert_eq!(recorded[0].destination, dst);
        assert_eq!(
            recorded[0].segment_size,
            Some(1200 + SALAMANDER_SALT_LEN),
            "GSO segment_size must increase uniformly by 8 bytes"
        );
        assert_eq!(
            recorded[0].bytes.len(),
            gso_plain.len() + 3 * SALAMANDER_SALT_LEN
        );
        // Obfuscated wire bytes must not contain raw QUIC plaintext segments.
        assert_ne!(&recorded[0].bytes[8..1208], seg0.as_slice());
        // Distinct per-segment 8B salts prevent identical plaintext segments from matching on wire.
        assert_ne!(&recorded[0].bytes[0..8], &recorded[0].bytes[1208..1216]);

        // Simulate kernel UDP_GRO coalescing all 3 wire segments into one buffer with stride=1208.
        let mut gro_buf = recorded[0].bytes.clone();
        let gro_meta = RecvMeta {
            addr: dst,
            len: gro_buf.len(),
            stride: 1200 + SALAMANDER_SALT_LEN,
            ecn: None,
            dst_ip: None,
        };
        let (unmasked_len, unmasked_stride) =
            rx_salamander.unmask_gro_buffer_in_place(&mut gro_buf, &gro_meta);
        assert_eq!(unmasked_len, gso_plain.len());
        assert_eq!(unmasked_stride, 1200);
        assert_eq!(&gro_buf[..unmasked_len], gso_plain.as_slice());
    }

    #[test]
    fn brutal_controller_cancels_quinn_pacer_caps_bloat_clamps_peer_rx_and_steps_down() {
        let active_conns = Arc::new(AtomicUsize::new(1));
        // 100 Mbps = 12,500,000 Bytes/sec
        let shared = BrutalSharedState::from_mbps(100, active_conns.clone());
        assert_eq!(shared.effective_bps(), 12_500_000);

        // 1) Exact 4/5 pacer cancellation: 12.5 MB/s * 0.1s * 4/5 = 1,000,000 B
        //    (so Quinn's 1.25x pacer sends at exact 1,000,000 * 1.25 / 0.1s = 12.5 MB/s = 100 Mbps).
        let w_clean = BrutalController::compute_window_bytes(
            shared.effective_bps(),
            Duration::from_millis(100),
            Duration::from_millis(100),
            1.0,
            false,
            1400,
        );
        assert_eq!(w_clean, 1_000_000);

        // 2) Bufferbloat SRTT cap at 2 * min_rtt: srtt=500ms with min_rtt=50ms caps at 100ms!
        let w_bloated = BrutalController::compute_window_bytes(
            shared.effective_bps(),
            Duration::from_millis(500),
            Duration::from_millis(50),
            1.0,
            false,
            1400,
        );
        assert_eq!(w_bloated, 1_000_000);

        // 3) Fair-share peer_rx_bps clamping: with 100 Mbps local ceiling and peer advertising
        //    40 Mbps (5,000,000 B/s), 2 active connections still give the slower peer its full
        //    40 Mbps (min(100/2, 40) = 40 Mbps), while 4 active connections clamp to 100/4 = 25 Mbps.
        shared.set_negotiated_peer_rx_bps(mbps_to_bytes_per_sec(40));
        active_conns.store(2, Ordering::Relaxed);
        assert_eq!(shared.effective_bps(), 5_000_000);
        active_conns.store(4, Ordering::Relaxed);
        assert_eq!(shared.effective_bps(), 3_125_000);
        let w_clamped = BrutalController::compute_window_bytes(
            shared.effective_bps(),
            Duration::from_millis(100),
            Duration::from_millis(100),
            1.0,
            false,
            1400,
        );
        assert_eq!(w_clamped, 250_000);

        // 4) Severe loss (ack_rate = 0.35 < 0.5) & persistent congestion step down 0.5x!
        let w_stepdown_loss = BrutalController::compute_window_bytes(
            12_500_000,
            Duration::from_millis(100),
            Duration::from_millis(100),
            0.35,
            false,
            1400,
        );
        assert_eq!(w_stepdown_loss, 500_000);

        let now = Instant::now();
        active_conns.store(1, Ordering::Relaxed);
        shared.set_negotiated_peer_rx_bps(0);
        let mut ctrl = BrutalController::new(shared, now, 1400);
        let baseline = ctrl.window();
        ctrl.on_congestion_event(now, now, true, 14_000);
        assert_eq!(ctrl.window(), baseline / 2);
    }

    #[test]
    fn salamander_whitened_salts_have_no_static_prefix_or_monotonic_step_and_kdf_is_length_prefixed()
     {
        use std::collections::HashSet;

        assert_ne!(
            derive_salamander_psk("alpha:beta", "gamma"),
            derive_salamander_psk("alpha", "beta:gamma")
        );
        assert_ne!(
            derive_auth_secret_key("alpha:beta", "gamma"),
            derive_auth_secret_key("alpha", "beta:gamma")
        );

        let raw_socket = LoopbackBatchUdpSocket::new();
        let psk = derive_salamander_psk("mesh-salt", "secret-salt");
        let salamander = SalamanderUdpSocket::new(raw_socket.clone(), psk);
        let dst: SocketAddr = "198.51.100.55:11014".parse().unwrap();

        for _ in 0..16 {
            quinn::AsyncUdpSocket::try_send(
                salamander.as_ref(),
                &Transmit {
                    destination: dst,
                    ecn: None,
                    contents: &[0x42; 64],
                    segment_size: None,
                    src_ip: None,
                },
            )
            .unwrap();
        }

        let recorded = raw_socket.sent.lock().unwrap();
        assert_eq!(recorded.len(), 16);
        let mut prefixes = HashSet::new();
        let mut salts = HashSet::new();
        for window in recorded.windows(2) {
            let s0: [u8; 8] = window[0].bytes[0..8].try_into().unwrap();
            let s1: [u8; 8] = window[1].bytes[0..8].try_into().unwrap();
            prefixes.insert([s0[0], s0[1], s0[2], s0[3]]);
            prefixes.insert([s1[0], s1[1], s1[2], s1[3]]);
            salts.insert(s0);
            salts.insert(s1);
            let tail0 = u32::from_be_bytes(s0[4..8].try_into().unwrap());
            let tail1 = u32::from_be_bytes(s1[4..8].try_into().unwrap());
            assert_ne!(
                tail0.wrapping_add(1),
                tail1,
                "whitened 8B Salamander salt must not expose a +1 big-endian counter"
            );
        }
        assert_eq!(salts.len(), 16);
        assert!(
            prefixes.len() > 8,
            "whitened 8B Salamander salt must not share a static 4-byte per-socket prefix"
        );
    }

    #[test]
    fn ephemeral_server_cert_uses_configured_sni_random_serial_and_omits_rcgen_defaults() {
        let (certs_a, _) = tls::generate_ephemeral_p256_cert("cdn.example.test").unwrap();
        let (certs_b, _) = tls::generate_ephemeral_p256_cert("cdn.example.test").unwrap();
        let der_a = certs_a[0].as_ref();
        let der_b = certs_b[0].as_ref();

        assert!(
            der_a
                .windows(b"cdn.example.test".len())
                .any(|w| w == b"cdn.example.test"),
            "DER must embed configured stealth_sni"
        );
        assert!(
            !der_a.windows(b"localhost".len()).any(|w| w == b"localhost"),
            "DER must not unconditionally embed localhost SAN for non-localhost SNI"
        );
        assert!(
            !der_a
                .windows(b"rcgen self signed cert".len())
                .any(|w| w == b"rcgen self signed cert"),
            "DER must not leak default rcgen CN"
        );
        assert!(
            !der_a
                .windows(b"750101000000Z".len())
                .any(|w| w == b"750101000000Z"),
            "DER must not leak default 1975 not_before"
        );
        assert!(
            !der_a
                .windows(b"40960101000000Z".len())
                .any(|w| w == b"40960101000000Z"),
            "DER must not leak default 4096 not_after"
        );
        assert_ne!(der_a, der_b, "ephemeral certs must randomize serials/keys");

        let mut grease_small = Vec::new();
        tls::append_h3_grease_frame_with_len(&mut grease_small, 0, &mut rand::thread_rng());
        assert_eq!(grease_small, vec![tls::H3_GREASE_FRAME_TYPE, 0]);

        let mut grease_large = Vec::new();
        tls::append_h3_grease_frame_with_len(&mut grease_large, 128, &mut rand::thread_rng());
        assert_eq!(grease_large[0], tls::H3_GREASE_FRAME_TYPE);
        assert_eq!(&grease_large[1..3], &[0x40, 0x80]);
        assert_eq!(grease_large.len(), 3 + 128);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bound_url_propagates_salamander_and_mismatched_sni_with_custom_pem_succeeds() {
        use std::io::Write as _;

        tokio::time::timeout(Duration::from_secs(10), async {
            let certified =
                rcgen::generate_simple_self_signed(vec!["server-custom.example.net".to_owned()])
                    .unwrap();
            let mut cert_file = tempfile::NamedTempFile::new().unwrap();
            cert_file
                .write_all(certified.cert.pem().as_bytes())
                .unwrap();
            let mut key_file = tempfile::NamedTempFile::new().unwrap();
            key_file
                .write_all(certified.signing_key.serialize_pem().as_bytes())
                .unwrap();

            let mut server_opts = QuicHy2Options::new("sni-mesh", "sni-secret");
            server_opts.bind_device = false;
            server_opts.stealth_mode = "salamander".to_owned();
            server_opts.stealth_cert_path = cert_file.path().display().to_string();
            server_opts.stealth_key_path = key_file.path().display().to_string();

            let mut listener =
                QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), server_opts);
            listener.listen().await.unwrap();
            let dial_url = listener.local_url();
            assert!(
                dial_url
                    .query_pairs()
                    .any(|(k, v)| k == "stealth" && v == "salamander"),
                "bound_url must advertise ?stealth=salamander when flag sets salamander: {dial_url}"
            );

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                let pkt = rx.next().await.unwrap().unwrap();
                tx.send(pkt).await.unwrap();
                tx.flush().await.unwrap();
                let _ = rx.next().await;
            });

            // Client uses a different explicit --stealth-sni AND lacks global stealth_mode flag,
            // relying on advertised ?stealth=salamander + ExporterBoundCertVerifier EKM binding.
            let mut client_opts = QuicHy2Options::new("sni-mesh", "sni-secret");
            client_opts.bind_device = false;
            client_opts.stealth_sni = "client-override.example.org".to_owned();
            let connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
            let client_tunnel = connector.connect_tunnel().await.unwrap();
            let (mut rx, mut tx) = client_tunnel.split();
            tx.send(make_test_packet(b"ekm-cross-sni", PacketType::Data))
                .await
                .unwrap();
            let echoed = rx.next().await.unwrap().unwrap();
            assert_eq!(echoed.payload(), b"ekm-cross-sni");

            tx.close().await.unwrap();
            server_task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn apply_stealth_mode_query_replaces_empty_stealth_param_and_preserves_others() {
        let mut url: url::Url = "quic-hy2://198.51.100.10:11014?stealth=&profile=jitter-bbr"
            .parse()
            .unwrap();
        apply_stealth_mode_query(&mut url, StealthMode::Salamander);
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("profile".to_owned(), "jitter-bbr".to_owned()),
                ("stealth".to_owned(), "salamander".to_owned()),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn listener_and_connector_reject_unknown_profile_fast() {
        let mut listener_opts = QuicHy2Options::new("prof-mesh", "prof-secret");
        listener_opts.bind_device = false;
        let mut bad_url_listener = QuicHy2TunnelListener::new(
            "quic-hy2://127.0.0.1:0?profile=nonexistent"
                .parse()
                .unwrap(),
            listener_opts,
        );
        assert!(bad_url_listener.listen().await.is_err());

        let mut bad_flag_opts = QuicHy2Options::new("prof-mesh", "prof-secret");
        bad_flag_opts.bind_device = false;
        bad_flag_opts.quic_hy2_profile = "nonexistent".to_owned();
        let mut bad_flag_listener =
            QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), bad_flag_opts);
        assert!(bad_flag_listener.listen().await.is_err());

        let mut conn_opts = QuicHy2Options::new("prof-mesh", "prof-secret");
        conn_opts.bind_device = false;
        let bad_connector = QuicHy2TunnelConnector::new(
            "quic-hy2://127.0.0.1:11014?profile=nonexistent"
                .parse()
                .unwrap(),
            conn_opts,
        );
        assert!(matches!(
            bad_connector.connect_tunnel().await,
            Err(TunnelError::InvalidAddr(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_stream_roundtrips_tcp_shards_udp_datagrams_and_control_frames() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server_opts = QuicHy2Options::new("hybrid-mesh", "hybrid-secret");
            server_opts.bind_device = false;
            server_opts.quic_hy2_profile = "hybrid-stream".to_owned();

            let mut listener = QuicHy2TunnelListener::new(
                "quic-hy2://127.0.0.1:0?profile=hybrid-stream"
                    .parse()
                    .unwrap(),
                server_opts,
            );
            listener.listen().await.unwrap();
            let dial_url = listener.local_url();

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                let echo_tcp_flow = FlowKey {
                    src: "10.0.0.2:443".parse().unwrap(),
                    dst: "10.0.0.1:41000".parse().unwrap(),
                    protocol: 6,
                };
                for _ in 0..4 {
                    let mut pkt = rx.next().await.unwrap().unwrap();
                    if pkt.payload() == b"tcp-flow-a-small" || pkt.payload().len() == 4096 {
                        pkt.set_flow_key(Some(echo_tcp_flow));
                    }
                    tx.send(pkt).await.unwrap();
                }
                tx.flush().await.unwrap();
                let _ = rx.next().await;
            });

            let mut client_opts = QuicHy2Options::new("hybrid-mesh", "hybrid-secret");
            client_opts.bind_device = false;
            client_opts.quic_hy2_profile = "hybrid-stream".to_owned();
            let connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
            let client_tunnel = connector.connect_tunnel().await.unwrap();
            let (mut rx, mut tx) = client_tunnel.split();

            let tcp_flow_a = FlowKey {
                src: "10.0.0.1:41000".parse().unwrap(),
                dst: "10.0.0.2:443".parse().unwrap(),
                protocol: 6,
            };
            let tcp_flow_b = FlowKey {
                src: "10.0.0.1:41001".parse().unwrap(),
                dst: "10.0.0.2:80".parse().unwrap(),
                protocol: 6,
            };
            let udp_flow = FlowKey {
                src: "10.0.0.1:50000".parse().unwrap(),
                dst: "10.0.0.2:53".parse().unwrap(),
                protocol: 17,
            };

            let mut tcp_pkt_a = make_test_packet(b"tcp-flow-a-small", PacketType::Data);
            tcp_pkt_a.set_flow_key(Some(tcp_flow_a));

            let large_tcp_payload = vec![0x5Au8; 4096];
            let mut tcp_pkt_b = make_test_packet(&large_tcp_payload, PacketType::Data);
            tcp_pkt_b.set_flow_key(Some(tcp_flow_b));

            let mut udp_pkt = make_test_packet(b"udp-datagram-fast-path", PacketType::Data);
            udp_pkt.set_flow_key(Some(udp_flow));

            let ctrl_pkt = make_test_packet(b"control-stream0-frame", PacketType::HandShake);

            tx.send(tcp_pkt_a).await.unwrap();
            tx.send(tcp_pkt_b).await.unwrap();
            tx.send(udp_pkt).await.unwrap();
            tx.send(ctrl_pkt).await.unwrap();
            tx.flush().await.unwrap();

            let mut received_payloads = Vec::new();
            for _ in 0..4 {
                let pkt = rx.next().await.unwrap().unwrap();
                received_payloads.push(pkt.payload().to_vec());
            }

            assert!(received_payloads.contains(&b"tcp-flow-a-small".to_vec()));
            assert!(received_payloads.contains(&large_tcp_payload));
            assert!(received_payloads.contains(&b"udp-datagram-fast-path".to_vec()));
            assert!(received_payloads.contains(&b"control-stream0-frame".to_vec()));

            tx.close().await.unwrap();
            server_task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_stream_accept_uni_isolates_shard_eof_and_ignores_unknown_streams() {
        use easytier_core::tunnel::framed::ZCPacketToBytes as _;

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server_opts = QuicHy2Options::new("uni-iso-mesh", "uni-iso-secret");
            server_opts.bind_device = false;
            server_opts.quic_hy2_profile = "hybrid-stream".to_owned();
            let mut listener = QuicHy2TunnelListener::new(
                "quic-hy2://127.0.0.1:0?profile=hybrid-stream"
                    .parse()
                    .unwrap(),
                server_opts,
            );
            listener.listen().await.unwrap();
            let dial_url = listener.local_url();
            let server_addr: SocketAddr = format!("127.0.0.1:{}", dial_url.port().unwrap())
                .parse()
                .unwrap();

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                for _ in 0..2 {
                    let pkt = rx.next().await.unwrap().unwrap();
                    tx.send(pkt).await.unwrap();
                }
                tx.flush().await.unwrap();
                let _ = rx.next().await;
            });

            let client_crypto = build_client_quic_crypto().unwrap();
            let transport = build_hy2_transport_config(
                false,
                None,
                StealthMode::H3,
                QuicHy2Profile::HybridStream,
            );
            let client_cfg = build_client_config(client_crypto, transport);
            let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            client_ep.set_default_client_config(client_cfg);
            let conn = client_ep
                .connect(server_addr, &derive_auto_sni("uni-iso-mesh", None))
                .unwrap()
                .await
                .unwrap();
            let (mut send0, mut recv0) = conn.open_bi().await.unwrap();
            let auth_secret = derive_auth_secret_key("uni-iso-mesh", "uni-iso-secret");
            let (_ctrl_send, _) =
                client_authenticate_stream0(&conn, &mut send0, &mut recv0, &auth_secret, 0)
                    .await
                    .unwrap();

            // 1. Send an unknown uni-stream tag (0x99); server must stop/drop it without closing tunnel.
            let mut unknown_uni = conn.open_uni().await.unwrap();
            unknown_uni.write_all(&[0x99, 0x01, 0x02]).await.unwrap();
            unknown_uni.finish().unwrap();

            // 2. Send one TCP packet on a 0x54 shard and immediately EOF that shard.
            let mut shard_uni = conn.open_uni().await.unwrap();
            shard_uni.write_all(&[ET_DATA_STREAM_MAGIC]).await.unwrap();
            let frame1 = TcpZCPacketToBytes
                .zcpacket_into_bytes(make_test_packet(b"shard-before-eof", PacketType::Data))
                .unwrap();
            shard_uni.write_all(&frame1).await.unwrap();
            shard_uni.finish().unwrap();

            // 3. Send another packet on Stream 0 after shard EOF & unknown uni-stream; tunnel must stay healthy.
            let mut framed0 = FramedWriter::new(send0);
            framed0
                .send(make_test_packet(b"stream0-still-alive", PacketType::Data))
                .await
                .unwrap();
            framed0.flush().await.unwrap();

            let mut reader0 = FramedReader::new(recv0, QUIC_HY2_MAX_FRAME_SIZE);
            let mut got = Vec::new();
            while got.len() < 2 {
                tokio::select! {
                    item = reader0.next() => {
                        let pkt = item.unwrap().unwrap();
                        got.push(pkt.payload().to_vec());
                    }
                    dgram = conn.read_datagram() => {
                        let dgram = dgram.unwrap();
                        let pkt = ZCPacket::new_from_buf(
                            dgram
                                .try_into_mut()
                                .unwrap_or_else(|b| BytesMut::from(b.as_ref())),
                            ZCPacketType::DummyTunnel,
                        );
                        got.push(pkt.payload().to_vec());
                    }
                }
            }
            assert!(got.contains(&b"shard-before-eof".to_vec()));
            assert!(got.contains(&b"stream0-still-alive".to_vec()));

            framed0.close().await.unwrap();
            conn.close(0u32.into(), b"done");
            client_ep.close(0u32.into(), b"done");
            server_task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_listener_keeps_already_accepted_tunnel_alive() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server_opts = QuicHy2Options::new("drop-listener-mesh", "drop-listener-secret");
            server_opts.bind_device = false;
            let mut listener =
                QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), server_opts);
            listener.listen().await.unwrap();
            let dial_url = listener.local_url();

            let mut client_opts = QuicHy2Options::new("drop-listener-mesh", "drop-listener-secret");
            client_opts.bind_device = false;
            let connector = QuicHy2TunnelConnector::new(dial_url.clone(), client_opts.clone());

            let (server_res, client_res) = tokio::join!(
                async {
                    let accepted = listener.accept().await;
                    // Immediately drop the listener as soon as accept() completes (even before
                    // connect_tunnel finishes reading the auth reply); existing tunnels must stay alive.
                    drop(listener);
                    accepted
                },
                connector.connect_tunnel()
            );
            let server_tunnel = server_res.unwrap();
            let client_tunnel = client_res.unwrap();

            let (mut s_rx, mut s_tx) = server_tunnel.split();
            let (mut c_rx, mut c_tx) = client_tunnel.split();

            c_tx.send(make_test_packet(b"c2s-after-drop-1", PacketType::Ping))
                .await
                .unwrap();
            c_tx.send(make_test_packet(b"c2s-after-drop-2", PacketType::Data))
                .await
                .unwrap();
            c_tx.flush().await.unwrap();

            let mut c2s_received = vec![
                s_rx.next().await.unwrap().unwrap().payload().to_vec(),
                s_rx.next().await.unwrap().unwrap().payload().to_vec(),
            ];
            c2s_received.sort();
            assert_eq!(
                c2s_received,
                vec![b"c2s-after-drop-1".to_vec(), b"c2s-after-drop-2".to_vec()]
            );

            s_tx.send(make_test_packet(b"s2c-after-drop-1", PacketType::Data))
                .await
                .unwrap();
            s_tx.send(make_test_packet(b"s2c-after-drop-2", PacketType::Pong))
                .await
                .unwrap();
            s_tx.flush().await.unwrap();

            let mut s2c_received = vec![
                c_rx.next().await.unwrap().unwrap().payload().to_vec(),
                c_rx.next().await.unwrap().unwrap().payload().to_vec(),
            ];
            s2c_received.sort();
            assert_eq!(
                s2c_received,
                vec![b"s2c-after-drop-1".to_vec(), b"s2c-after-drop-2".to_vec()]
            );

            let post_drop_connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
            let post_drop_attempt = tokio::time::timeout(
                Duration::from_millis(200),
                post_drop_connector.connect_tunnel(),
            )
            .await;
            assert!(
                !matches!(post_drop_attempt, Ok(Ok(_))),
                "post-drop dial must not succeed after listener stops accepting new connections"
            );

            c_tx.close().await.unwrap();
            s_tx.close().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn jitter_bbr_default_shards_l4_mux_tcp_and_routes_l4_mux_udp_via_datagram() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server_opts = QuicHy2Options::new("l4mux-shard-mesh", "l4mux-shard-secret");
            server_opts.bind_device = false;
            // Default profile is JitterBbr (not HybridStream).
            let mut listener =
                QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), server_opts);
            listener.listen().await.unwrap();
            let dial_url = listener.local_url();

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                for _ in 0..3 {
                    let pkt = rx.next().await.unwrap().unwrap();
                    tx.send(pkt).await.unwrap();
                }
                tx.flush().await.unwrap();
                let _ = rx.next().await;
            });

            let mut client_opts = QuicHy2Options::new("l4mux-shard-mesh", "l4mux-shard-secret");
            client_opts.bind_device = false;
            let connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
            let client_tunnel = connector.connect_tunnel().await.unwrap();
            let (mut rx, mut tx) = client_tunnel.split();

            let mut l4_tcp_1 = make_test_packet(b"l4mux-tcp-shard-1", PacketType::L4MuxTcp);
            l4_tcp_1.set_l4_mux_shard_key(Some(1));
            assert!(!l4_tcp_1.is_lossy());

            let mut l4_tcp_2 = make_test_packet(b"l4mux-tcp-shard-2", PacketType::L4MuxTcp);
            l4_tcp_2.set_l4_mux_shard_key(Some(2));

            let l4_udp = make_test_packet(b"l4mux-udp-dgram", PacketType::L4MuxUdp);
            assert!(l4_udp.is_lossy());

            tx.send(l4_tcp_1).await.unwrap();
            tx.send(l4_tcp_2).await.unwrap();
            tx.send(l4_udp).await.unwrap();
            tx.flush().await.unwrap();

            let mut received = Vec::new();
            for _ in 0..3 {
                let pkt = rx.next().await.unwrap().unwrap();
                received.push(pkt.payload().to_vec());
            }
            assert!(received.contains(&b"l4mux-tcp-shard-1".to_vec()));
            assert!(received.contains(&b"l4mux-tcp-shard-2".to_vec()));
            assert!(received.contains(&b"l4mux-udp-dgram".to_vec()));

            tx.close().await.unwrap();
            server_task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn baseline_receiver_accepts_jitter_bbr_l4_mux_shards_and_datagrams() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server_opts = QuicHy2Options::new("baseline-rx-mesh", "baseline-rx-secret");
            server_opts.bind_device = false;
            server_opts.quic_hy2_profile = "baseline".to_owned();
            let mut listener = QuicHy2TunnelListener::new(
                "quic-hy2://127.0.0.1:0?profile=baseline".parse().unwrap(),
                server_opts,
            );
            listener.listen().await.unwrap();
            let listener_port = listener.local_url().port().unwrap();

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                for _ in 0..3 {
                    let pkt = rx.next().await.unwrap().unwrap();
                    tx.send(pkt).await.unwrap();
                }
                tx.flush().await.unwrap();
                let _ = rx.next().await;
            });

            // Client uses JitterBbr (default) so L4MuxTcp opens 0x54 uni shards while
            // server uses Baseline (Stream 0 / datagram replies).
            let mut client_opts = QuicHy2Options::new("baseline-rx-mesh", "baseline-rx-secret");
            client_opts.bind_device = false;
            let client_url: url::Url = format!("quic-hy2://127.0.0.1:{listener_port}")
                .parse()
                .unwrap();
            let connector = QuicHy2TunnelConnector::new(client_url, client_opts);
            let client_tunnel = connector.connect_tunnel().await.unwrap();
            let (mut rx, mut tx) = client_tunnel.split();

            let mut l4_tcp_1 = make_test_packet(b"jb-to-base-tcp-1", PacketType::L4MuxTcp);
            l4_tcp_1.set_l4_mux_shard_key(Some(1));
            let mut l4_tcp_2 = make_test_packet(b"jb-to-base-tcp-2", PacketType::L4MuxTcp);
            l4_tcp_2.set_l4_mux_shard_key(Some(2));
            let l4_udp = make_test_packet(b"jb-to-base-udp", PacketType::L4MuxUdp);

            tx.send(l4_tcp_1).await.unwrap();
            tx.send(l4_tcp_2).await.unwrap();
            tx.send(l4_udp).await.unwrap();
            tx.flush().await.unwrap();

            let mut received = Vec::new();
            for _ in 0..3 {
                let pkt = rx.next().await.unwrap().unwrap();
                received.push(pkt.payload().to_vec());
            }
            assert!(received.contains(&b"jb-to-base-tcp-1".to_vec()));
            assert!(received.contains(&b"jb-to-base-tcp-2".to_vec()));
            assert!(received.contains(&b"jb-to-base-udp".to_vec()));

            tx.close().await.unwrap();
            server_task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn order_candidate_addrs_deduplicates_and_retains_all_candidates() {
        let a1: SocketAddr = "192.0.2.99:11014".parse().unwrap();
        let a2: SocketAddr = "[2001:db8::1]:11014".parse().unwrap();
        let ordered = order_candidate_addrs(vec![a1, a2, a1, a2], &NetNS::new(None));
        assert_eq!(ordered.len(), 2);
        assert!(ordered.contains(&a1));
        assert!(ordered.contains(&a2));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_hy2_connector_falls_through_unreachable_candidate_to_reachable_listener() {
        tokio::time::timeout(Duration::from_secs(12), async {
            let mut server_opts = QuicHy2Options::new("mesh-multi-cand", "secret-multi-cand");
            server_opts.bind_device = false;
            let mut listener =
                QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), server_opts);
            listener.listen().await.unwrap();
            let bound_addr: SocketAddr =
                format!("127.0.0.1:{}", listener.local_url().port().unwrap())
                    .parse()
                    .unwrap();

            let accept_task = tokio::spawn(async move { listener.accept().await.unwrap() });

            let mut client_opts = QuicHy2Options::new("mesh-multi-cand", "secret-multi-cand");
            client_opts.bind_device = false;
            let connector = QuicHy2TunnelConnector::new(
                "quic-hy2://dual.example:11014".parse().unwrap(),
                client_opts,
            );
            let unreachable: SocketAddr = "192.0.2.99:11014".parse().unwrap();
            let tunnel = connector
                .connect_candidates(vec![unreachable, bound_addr], QuicHy2Profile::Baseline)
                .await
                .unwrap();
            assert_eq!(
                tunnel.info().unwrap().resolved_remote_addr,
                Some(
                    url::Url::parse(&format!("quic-hy2://{bound_addr}"))
                        .expect("valid quic-hy2 url")
                        .into()
                )
            );
            let _accepted = accept_task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_hy2_listener_hot_reloads_renewed_pem_certificate_on_disk() {
        use std::{io::Write as _, time::SystemTime};

        use rcgen::generate_simple_self_signed;
        use rustls::pki_types::CertificateDer;
        use tempfile::NamedTempFile;

        crate::utils::init_crypto_provider();
        let cert_v1 = generate_simple_self_signed(vec!["hy2-acme.example.net".to_owned()]).unwrap();
        let cert_v2 = generate_simple_self_signed(vec![
            "hy2-acme.example.net".to_owned(),
            "renewed.hy2-acme.example.net".to_owned(),
        ])
        .unwrap();
        let der_v1 = cert_v1.cert.der().as_ref().to_vec();
        let der_v2 = cert_v2.cert.der().as_ref().to_vec();
        assert_ne!(der_v1, der_v2);

        let mut cert_file = NamedTempFile::new().unwrap();
        cert_file.write_all(cert_v1.cert.pem().as_bytes()).unwrap();
        cert_file.flush().unwrap();
        let mut key_file = NamedTempFile::new().unwrap();
        key_file
            .write_all(cert_v1.signing_key.serialize_pem().as_bytes())
            .unwrap();
        key_file.flush().unwrap();

        let mut server_opts = QuicHy2Options::new("hy2-pem-reload", "hy2-pem-secret");
        server_opts.bind_device = false;
        server_opts.stealth_sni = "hy2-acme.example.net".to_owned();
        server_opts.stealth_cert_path = cert_file.path().display().to_string();
        server_opts.stealth_key_path = key_file.path().display().to_string();

        let mut listener =
            QuicHy2TunnelListener::new("quic-hy2://127.0.0.1:0".parse().unwrap(), server_opts);
        listener.listen().await.unwrap();
        let server_addr: SocketAddr = format!("127.0.0.1:{}", listener.local_url().port().unwrap())
            .parse()
            .unwrap();

        let fetch_presented_der = |addr: SocketAddr| async move {
            let client_crypto = build_client_quic_crypto().unwrap();
            let transport =
                build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::Baseline);
            let client_cfg = build_client_config(client_crypto, transport);
            let mut ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            ep.set_default_client_config(client_cfg);
            let conn = ep
                .connect(addr, "hy2-acme.example.net")
                .unwrap()
                .await
                .unwrap();
            let id_any = conn.peer_identity().unwrap();
            let certs = id_any
                .downcast_ref::<Vec<CertificateDer<'static>>>()
                .unwrap();
            let leaf = certs[0].as_ref().to_vec();
            conn.close(0u32.into(), b"probe");
            ep.close(0u32.into(), b"probe");
            leaf
        };

        assert_eq!(fetch_presented_der(server_addr).await, der_v1);

        // Renew PEM files on disk and bump mtime so the running listener hot-reloads them.
        std::fs::write(cert_file.path(), cert_v2.cert.pem().as_bytes()).unwrap();
        std::fs::write(
            key_file.path(),
            cert_v2.signing_key.serialize_pem().as_bytes(),
        )
        .unwrap();
        let bumped = SystemTime::now() + Duration::from_secs(10);
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(cert_file.path())
            .and_then(|f| f.set_modified(bumped));
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .open(key_file.path())
            .and_then(|f| f.set_modified(bumped));

        // Wait past the 5s PEM stat poll TTL so the listener checks disk mtime and hot-reloads.
        tokio::time::sleep(Duration::from_secs(5) + Duration::from_millis(50)).await;

        assert_eq!(fetch_presented_der(server_addr).await, der_v2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_stream_and_l4_mux_recover_promptly_under_sub_64_packet_loss() {
        use std::sync::atomic::AtomicBool;

        async fn run_lossy_burst_profile(profile_name: &str, use_l4_mux: bool) -> Duration {
            let mut server_opts = QuicHy2Options::new("loss-fast-retx", "loss-fast-secret");
            server_opts.bind_device = false;
            server_opts.quic_hy2_profile = profile_name.to_owned();
            let listen_url: url::Url = format!("quic-hy2://127.0.0.1:0?profile={profile_name}")
                .parse()
                .unwrap();
            let mut listener = QuicHy2TunnelListener::new(listen_url, server_opts);
            listener.listen().await.unwrap();
            let server_addr: SocketAddr =
                format!("127.0.0.1:{}", listener.local_url().port().unwrap())
                    .parse()
                    .unwrap();

            // Delayed UDP proxy (95ms each way => 190ms base RTT) that drops 1 data packet
            // per 16-packet flight (< 64 packets trailing the gap!).
            // With packet_threshold=64 & time_threshold=2.0, < 64 trailing packets cannot
            // trigger fast retransmit, forcing >= 3.0 * RTT (570ms+) per round (5 rounds >= 2850ms).
            // With packet_threshold <= 6 & prompt gap-ACK, fast retransmit completes in ~2.0 * RTT
            // (~380ms/round => 5 rounds ~1900ms).
            let proxy_sock = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let proxy_addr = proxy_sock.local_addr().unwrap();
            let drop_next_c2s = Arc::new(AtomicBool::new(false));
            let drop_flag_proxy = drop_next_c2s.clone();
            let proxy_sock_rx = proxy_sock.clone();

            let one_way = Duration::from_millis(95);
            let proxy_task = AbortOnDropHandle::new(tokio::spawn(async move {
                let mut client_addr: Option<SocketAddr> = None;
                let mut buf = vec![0u8; 2048];
                loop {
                    let Ok((len, src)) = proxy_sock_rx.recv_from(&mut buf).await else {
                        break;
                    };
                    let payload = buf[..len].to_vec();
                    let dst = if src == server_addr {
                        let Some(c) = client_addr else {
                            continue;
                        };
                        c
                    } else {
                        client_addr = Some(src);
                        if len > 600 && drop_flag_proxy.swap(false, Ordering::AcqRel) {
                            continue;
                        }
                        server_addr
                    };
                    let tx_sock = proxy_sock_rx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(one_way).await;
                        let _ = tx_sock.send_to(&payload, dst).await;
                    });
                }
            }));

            const ROUNDS: usize = 5;
            const BURST_PKTS: usize = 16;

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                for round in 0..ROUNDS {
                    for _ in 0..BURST_PKTS {
                        let pkt = rx.next().await.unwrap().unwrap();
                        assert_eq!(pkt.payload()[0], round as u8);
                    }
                    let ack = make_test_packet(&[round as u8], PacketType::Pong);
                    tx.send(ack).await.unwrap();
                    tx.flush().await.unwrap();
                }
                let _ = rx.next().await;
            });

            let mut client_opts = QuicHy2Options::new("loss-fast-retx", "loss-fast-secret");
            client_opts.bind_device = false;
            client_opts.quic_hy2_profile = profile_name.to_owned();
            client_opts.quic_tx_mbps = 100;
            let dial_url: url::Url = format!("quic-hy2://{proxy_addr}?profile={profile_name}")
                .parse()
                .unwrap();
            let connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
            let client_tunnel = connector.connect_tunnel().await.unwrap();
            let (mut rx, mut tx) = client_tunnel.split();

            let tcp_flow = FlowKey {
                src: "192.0.2.1:41000".parse().unwrap(),
                dst: "198.51.100.2:443".parse().unwrap(),
                protocol: 6,
            };

            let start = Instant::now();
            for round in 0..ROUNDS {
                let mut payload = vec![0x42u8; 900];
                payload[0] = round as u8;
                for i in 0..BURST_PKTS {
                    if i == 1 {
                        drop_next_c2s.store(true, Ordering::Release);
                    }
                    let mut pkt = make_test_packet(
                        &payload,
                        if use_l4_mux {
                            PacketType::L4MuxTcp
                        } else {
                            PacketType::Data
                        },
                    );
                    if use_l4_mux {
                        pkt.set_l4_mux_shard_key(Some(0));
                    } else {
                        pkt.set_flow_key(Some(tcp_flow));
                    }
                    tx.send(pkt).await.unwrap();
                    tx.flush().await.unwrap();
                }
                let reply = rx.next().await.unwrap().unwrap();
                assert_eq!(reply.payload(), &[round as u8]);
            }
            let elapsed = start.elapsed();

            tx.close().await.unwrap();
            server_task.await.unwrap();
            drop(proxy_task);
            elapsed
        }

        tokio::time::timeout(Duration::from_secs(20), async {
            let ctx = crate::common::global_ctx::tests::get_mock_global_ctx();
            let o1 = QuicHy2Options::from_global_ctx(&ctx, SocketContext::default());
            let o2 = QuicHy2Options::from_global_ctx(&ctx, SocketContext::default());
            assert!(
                Arc::ptr_eq(
                    o1.brutal_activity_pool.as_ref().unwrap(),
                    o2.brutal_activity_pool.as_ref().unwrap(),
                ),
                "all inbound/outbound quic-hy2 options on an instance must share one BrutalActivityPool"
            );

            let hybrid_elapsed = run_lossy_burst_profile("hybrid-stream", false).await;
            assert!(
                hybrid_elapsed < Duration::from_millis(2500),
                "hybrid-stream reliable shard took {hybrid_elapsed:?} (expected < 2500ms via RFC 9002 fast retransmit; >= 2850ms indicates packet_threshold=64 stall)"
            );

            let l4_mux_elapsed = run_lossy_burst_profile("jitter-bbr", true).await;
            assert!(
                l4_mux_elapsed < Duration::from_millis(2500),
                "jitter-bbr L4MuxTcp shard took {l4_mux_elapsed:?} (expected < 2500ms via fast retransmit; >= 2850ms indicates packet_threshold=64 stall)"
            );
        })
        .await
        .unwrap();
    }

    #[test]
    fn order_candidate_addrs_prioritizes_working_addr_first() {
        let net_ns = NetNS::new(None);
        let a: SocketAddr = "127.0.0.1:11014".parse().unwrap();
        let b: SocketAddr = "198.51.100.1:11014".parse().unwrap();
        let c: SocketAddr = "203.0.113.2:11014".parse().unwrap();
        let ordered = order_candidate_addrs_with_prior(vec![a, b, c, b], &net_ns, Some(c));
        assert_eq!(ordered.len(), 3);
        assert_eq!(ordered[0], c);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sink_isolates_stalled_or_closed_shard_and_routes_ping_over_datagram() {
        use std::task::{RawWaker, RawWakerVTable, Waker};

        fn noop_waker() -> Waker {
            unsafe fn clone(_: *const ()) -> RawWaker {
                RawWaker::new(std::ptr::null(), &VTABLE)
            }
            unsafe fn noop(_: *const ()) {}
            static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, noop, noop, noop);
            unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) }
        }

        tokio::time::timeout(Duration::from_secs(10), async {
            let mut server_opts = QuicHy2Options::new("sink-iso-mesh", "sink-iso-secret");
            server_opts.bind_device = false;
            let mut listener = QuicHy2TunnelListener::new(
                "quic-hy2://127.0.0.1:0?profile=jitter-bbr".parse().unwrap(),
                server_opts,
            );
            listener.listen().await.unwrap();
            let server_addr: SocketAddr =
                format!("127.0.0.1:{}", listener.local_url().port().unwrap())
                    .parse()
                    .unwrap();

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, _tx) = server_tunnel.split();
                rx.next().await.unwrap().unwrap()
            });

            let client_crypto = build_client_quic_crypto().unwrap();
            let transport =
                build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::JitterBbr);
            let client_cfg = build_client_config(client_crypto, transport);
            let mut ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            ep.set_default_client_config(client_cfg);
            let conn = ep
                .connect(server_addr, &derive_auto_sni("sink-iso-mesh", None))
                .unwrap()
                .await
                .unwrap();
            let (mut send0, mut recv0) = conn.open_bi().await.unwrap();
            let auth_secret = derive_auth_secret_key("sink-iso-mesh", "sink-iso-secret");
            let (ctrl_send, _) =
                client_authenticate_stream0(&conn, &mut send0, &mut recv0, &auth_secret, 0)
                    .await
                    .unwrap();

            let guard = QuicHy2ConnGuard::new(
                conn.clone(),
                ctrl_send,
                ep.clone(),
                Arc::new(AtomicUsize::new(0)),
            );
            let mut sink = QuicHy2PacketSink::new(
                send0,
                conn.clone(),
                guard,
                QuicHy2Profile::JitterBbr,
                None,
                true,
                Arc::new(AtomicU32::new(1)),
                Arc::new(tokio::sync::Notify::new()),
            );

            // Simulate shard 0 Closed and shard 1 Opening with full 64-item queue.
            {
                let shards = sink.l4_mux_shards.as_deref_mut().unwrap();
                shards[0] = HybridShard::Closed;
                let mut full_q = VecDeque::with_capacity(HYBRID_SHARD_MAX_OPENING_QUEUE);
                for _ in 0..HYBRID_SHARD_MAX_OPENING_QUEUE {
                    full_q.push_back(make_test_packet(b"queued", PacketType::L4MuxTcp));
                }
                shards[1] = HybridShard::Opening {
                    fut: Box::pin(std::future::pending()),
                    pending: full_q,
                };
            }

            let waker = noop_waker();
            let mut cx = Context::from_waker(&waker);
            // 1. Stalled shard 1 & Closed shard 0 must NOT block poll_ready for Stream 0 / datagrams.
            assert!(matches!(
                Pin::new(&mut sink).poll_ready(&mut cx),
                Poll::Ready(Ok(()))
            ));

            // 2. Sending to Closed shard 0 lazily reopens it instead of returning Shutdown.
            sink.send_on_hybrid_shard(
                HybridShardTarget::L4Mux(0),
                make_test_packet(b"reopen-shard0", PacketType::L4MuxTcp),
            )
            .expect("Closed shard must lazily reopen while connection is open");
            assert!(matches!(
                sink.l4_mux_shards.as_deref().unwrap()[0],
                HybridShard::Opening { .. }
            ));

            // 3. Sending to saturated Opening shard 1 parks overflow in pending_shard_pkt without error.
            sink.send_on_hybrid_shard(
                HybridShardTarget::L4Mux(1),
                make_test_packet(b"overflow-drop", PacketType::L4MuxTcp),
            )
            .expect("saturated shard must park overflow cleanly");
            if let HybridShard::Opening { pending, .. } = &sink.l4_mux_shards.as_deref().unwrap()[1]
            {
                assert_eq!(pending.len(), HYBRID_SHARD_MAX_OPENING_QUEUE);
            } else {
                panic!("expected shard 1 to stay Opening");
            }

            // 4. Ping under !is_hybrid_stream() routes over QUIC DATAGRAM (arrives immediately without flush).
            Pin::new(&mut sink)
                .start_send(make_test_packet(b"dgram-ping", PacketType::Ping))
                .unwrap();
            let received = server_task.await.unwrap();
            assert_eq!(received.payload(), b"dgram-ping");

            drop(sink);
            drop(recv0);
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_shard_flush_notifier_wakes_idle_mpsc_tunnel_after_flow_control_backpressure() {
        use easytier_core::tunnel::mpsc::MpscTunnel;

        struct BoxedTunnel(Box<dyn Tunnel>);
        impl Tunnel for BoxedTunnel {
            fn split(&self) -> easytier_core::tunnel::SplitTunnel {
                self.0.split()
            }

            fn info(&self) -> Option<TunnelInfo> {
                self.0.info()
            }

            fn control_flush_notifier(&self) -> Option<Arc<tokio::sync::Notify>> {
                self.0.control_flush_notifier()
            }

            fn datagram_bypass_sink(&self) -> Option<DatagramBypassSink> {
                self.0.datagram_bypass_sink()
            }
        }

        tokio::time::timeout(Duration::from_secs(10), async {
            let sni = derive_auto_sni("shard-wake-mesh", None);
            let server_crypto = tls::build_server_quic_crypto(&sni, None, None).unwrap();
            let mut srv_transport = quinn::TransportConfig::default();
            srv_transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(16));
            srv_transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(16));
            srv_transport.stream_receive_window(quinn::VarInt::from_u32(4096));
            srv_transport.receive_window(quinn::VarInt::from_u32(1024 * 1024));
            let server_cfg = build_server_config(server_crypto, Arc::new(srv_transport));
            let server_ep =
                Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let server_addr = server_ep.local_addr().unwrap();

            let auth_secret = derive_auth_secret_key("shard-wake-mesh", "shard-wake-secret");
            let auth_secret_srv = auth_secret;
            let server_ep_clone = server_ep.clone();
            let server_accept = tokio::spawn(async move {
                let incoming = server_ep_clone.accept().await.unwrap();
                let conn = incoming.await.unwrap();
                let (send0, recv0, ctrl_send, outcome) =
                    tls::server_authenticate_connection(&conn, &auth_secret_srv, 0)
                        .await
                        .unwrap();
                build_quic_hy2_tunnel(
                    conn,
                    server_ep_clone,
                    send0,
                    recv0,
                    ctrl_send,
                    Arc::new(AtomicUsize::new(0)),
                    QuicHy2Profile::HybridStream,
                    None,
                    outcome.peer_supports_dgram_frag,
                    TunnelInfo {
                        tunnel_type: QUIC_HY2_SCHEME.to_owned(),
                        local_addr: None,
                        remote_addr: None,
                        resolved_remote_addr: None,
                    },
                )
            });

            let client_crypto = build_client_quic_crypto().unwrap();
            let client_transport =
                build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::HybridStream);
            let client_cfg = build_client_config(client_crypto, client_transport);
            let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            client_ep.set_default_client_config(client_cfg);
            let c_conn = client_ep
                .connect(server_addr, &derive_auto_sni("shard-wake-mesh", None))
                .unwrap()
                .await
                .unwrap();
            let (mut c_send0, mut c_recv0) = c_conn.open_bi().await.unwrap();
            let (c_ctrl_send, c_outcome) =
                client_authenticate_stream0(&c_conn, &mut c_send0, &mut c_recv0, &auth_secret, 0)
                    .await
                    .unwrap();
            let client_tunnel = build_quic_hy2_tunnel(
                c_conn,
                client_ep,
                c_send0,
                c_recv0,
                c_ctrl_send,
                Arc::new(AtomicUsize::new(0)),
                QuicHy2Profile::HybridStream,
                None,
                c_outcome.peer_supports_dgram_frag,
                TunnelInfo {
                    tunnel_type: QUIC_HY2_SCHEME.to_owned(),
                    local_addr: None,
                    remote_addr: None,
                    resolved_remote_addr: None,
                },
            );
            assert!(client_tunnel.control_flush_notifier().is_some());

            let server_tunnel = server_accept.await.unwrap();
            let (mut s_rx, _s_tx) = server_tunnel.split();

            let client_mpsc =
                MpscTunnel::new(BoxedTunnel(client_tunnel), Some(Duration::from_secs(5)));
            let c_tx = client_mpsc.get_sink();

            // Send 20 x 1500B L4MuxTcp packets (~30 KiB > 4 KiB stream_receive_window) on shard 1,
            // staying under FramedWriter::max_buffer_count() = 64 so zero frames are dropped.
            const COUNT: usize = 20;
            let mut payload = vec![0x5au8; 1500];
            for seq in 0..COUNT {
                payload[..8].copy_from_slice(&(seq as u64).to_be_bytes());
                let mut pkt = make_test_packet(&payload, PacketType::L4MuxTcp);
                pkt.set_l4_mux_shard_key(Some(1));
                c_tx.send_reliable(pkt, Duration::from_secs(2))
                    .await
                    .unwrap();
            }

            // Pause reading on server while client MpscTunnel TX goes completely idle;
            // MpscTunnel must finish its round immediately without blocking on the stalled shard.
            tokio::time::sleep(Duration::from_millis(150)).await;

            // Now drain server RX: MAX_STREAM_DATA unblocks SendStream, ShardFlushWake triggers
            // control_flush_notifier, and idle MpscTunnel drains every remaining buffered frame
            // well under 1s (without waiting for any 5s heartbeat/next packet).
            let drain_start = Instant::now();
            let mut received_seqs = Vec::with_capacity(COUNT);
            while received_seqs.len() < COUNT {
                let pkt = tokio::time::timeout(Duration::from_secs(2), s_rx.next())
                    .await
                    .expect("idle MpscTunnel must wake via control_flush_notifier and drain tail frames")
                    .unwrap()
                    .unwrap();
                assert_eq!(pkt.payload().len(), 1500);
                let seq = u64::from_be_bytes(pkt.payload()[..8].try_into().unwrap()) as usize;
                received_seqs.push(seq);
            }
            assert_eq!(received_seqs, (0..COUNT).collect::<Vec<_>>());
            assert!(
                drain_start.elapsed() < Duration::from_secs(2),
                "expected prompt idle flush wakeup, took {:?}",
                drain_start.elapsed()
            );

            drop(client_mpsc);
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_shard_flush_notifier_wakes_idle_mpsc_tunnel_after_bypass_drain() {
        use easytier_core::tunnel::mpsc::MpscTunnel;

        struct BoxedTunnel(Box<dyn Tunnel>);
        impl Tunnel for BoxedTunnel {
            fn split(&self) -> easytier_core::tunnel::SplitTunnel {
                self.0.split()
            }

            fn info(&self) -> Option<TunnelInfo> {
                self.0.info()
            }

            fn control_flush_notifier(&self) -> Option<Arc<tokio::sync::Notify>> {
                self.0.control_flush_notifier()
            }

            fn datagram_bypass_sink(&self) -> Option<DatagramBypassSink> {
                self.0.datagram_bypass_sink()
            }
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            let sni = derive_auto_sni("shard-wake-bypass-mesh", None);
            let server_crypto = tls::build_server_quic_crypto(&sni, None, None).unwrap();
            let mut srv_transport = quinn::TransportConfig::default();
            srv_transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(16));
            srv_transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(16));
            srv_transport.stream_receive_window(quinn::VarInt::from_u32(4096));
            srv_transport.receive_window(quinn::VarInt::from_u32(1024 * 1024));
            srv_transport.datagram_receive_buffer_size(Some(256 * 1024));
            let server_cfg = build_server_config(server_crypto, Arc::new(srv_transport));
            let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let server_addr = server_ep.local_addr().unwrap();

            let auth_secret =
                derive_auth_secret_key("shard-wake-bypass-mesh", "shard-wake-bypass-secret");
            let server_accept = tokio::spawn(async move {
                let incoming = server_ep.accept().await.unwrap();
                let conn = incoming.await.unwrap();
                let (send0, recv0, ctrl_send, _) =
                    tls::server_authenticate_connection(&conn, &auth_secret, 0)
                        .await
                        .unwrap();
                (server_ep, conn, send0, recv0, ctrl_send)
            });

            let client_crypto = build_client_quic_crypto().unwrap();
            let client_transport =
                build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::JitterBbr);
            let client_cfg = build_client_config(client_crypto, client_transport);
            let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            client_ep.set_default_client_config(client_cfg);
            let c_conn = client_ep
                .connect(
                    server_addr,
                    &derive_auto_sni("shard-wake-bypass-mesh", None),
                )
                .unwrap()
                .await
                .unwrap();
            let (mut c_send0, mut c_recv0) = c_conn.open_bi().await.unwrap();
            let (c_ctrl_send, c_outcome) =
                client_authenticate_stream0(&c_conn, &mut c_send0, &mut c_recv0, &auth_secret, 0)
                    .await
                    .unwrap();
            let client_tunnel = build_quic_hy2_tunnel(
                c_conn,
                client_ep,
                c_send0,
                c_recv0,
                c_ctrl_send,
                Arc::new(AtomicUsize::new(0)),
                QuicHy2Profile::JitterBbr,
                None,
                c_outcome.peer_supports_dgram_frag,
                TunnelInfo {
                    tunnel_type: QUIC_HY2_SCHEME.to_owned(),
                    local_addr: None,
                    remote_addr: None,
                    resolved_remote_addr: None,
                },
            );
            assert!(client_tunnel.control_flush_notifier().is_some());
            // Note: `Tunnel::datagram_bypass_sink()` takes ownership (`.take()`), so leave it
            // intact on `client_tunnel` for `MpscTunnel::new_peer_conn` to consume below.

            let (_server_ep, s_conn, _s_send0, _s_recv0, _s_ctrl_send) =
                server_accept.await.unwrap();

            let client_mpsc = MpscTunnel::new_peer_conn(
                BoxedTunnel(client_tunnel),
                Duration::from_secs(5),
                false,
                None,
            );
            let c_tx = client_mpsc.get_sink();

            // Send a backpressuring burst of 72 x 1500B keyed L4MuxTcp packets (> 64-packet
            // FramedWriter buffer + 4 KiB stream_receive_window), followed by 1 trailing
            // bypass UDP Data(protocol==17) packet while the server holds stream_receive_window.
            // (Default JitterBbr routes L3 Data(protocol==6) over QUIC DATAGRAM to avoid
            // double-reliable-layer WAN HoL blocking; L4MuxTcp owns the reliable HybridShard.)
            const TCP_COUNT: usize = 72;
            let mut tcp_payload = vec![0x5bu8; 1500];
            for seq in 0..TCP_COUNT {
                tcp_payload[..8].copy_from_slice(&(seq as u64).to_be_bytes());
                let mut pkt = make_test_packet(&tcp_payload, PacketType::L4MuxTcp);
                pkt.set_l4_mux_shard_key(Some(1));
                c_tx.send_reliable(pkt, Duration::from_secs(2))
                    .await
                    .unwrap();
            }

            // Let MpscTunnel drain the TCP burst into HybridShard until it stalls on
            // stream_receive_window(4096) + FramedWriter(64) before enqueueing the bypass probe.
            tokio::time::sleep(Duration::from_millis(30)).await;

            let udp_flow = FlowKey {
                src: "192.0.2.10:50001".parse().unwrap(),
                dst: "198.51.100.20:9998".parse().unwrap(),
                protocol: 17,
            };
            // Trailing UDP packet must bypass immediately over QUIC DATAGRAM even while the TCP
            // shard is stalled behind stream_receive_window(4096). Retry up to 3 datagram probes
            // in case an isolated un-retransmitted loopback UDP packet is dropped under CI load.
            let mut dgram_opt = None;
            for _ in 0..3 {
                let mut udp_pkt = make_test_packet(b"udp-trailing-bypass", PacketType::Data);
                udp_pkt.set_flow_key(Some(udp_flow));
                c_tx.send(udp_pkt).await.unwrap();
                if let Ok(res) =
                    tokio::time::timeout(Duration::from_millis(700), s_conn.read_datagram()).await
                {
                    dgram_opt = Some(res.unwrap());
                    break;
                }
            }
            let dgram = dgram_opt
                .expect("trailing UDP packet must bypass stalled TCP HybridShard immediately");
            let dgram_buf = dgram
                .try_into_mut()
                .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
            let dgram_pkt = ZCPacket::new_from_buf(dgram_buf, ZCPacketType::DummyTunnel);
            assert_eq!(dgram_pkt.payload(), b"udp-trailing-bypass");

            // Let MpscTunnel finish bypass drain and settle idle while TCP shard remains stalled.
            tokio::time::sleep(Duration::from_millis(150)).await;

            // Now accept and drain the 0x54 uni shard on server: flush_notifier must wake idle
            // MpscTunnel after bypass drain and deliver all TCP packets including the tail packet.
            let drain_start = Instant::now();
            let mut uni_recv = loop {
                let recv = tokio::time::timeout(Duration::from_secs(2), s_conn.accept_uni())
                    .await
                    .unwrap()
                    .unwrap();
                if let AcceptedUniHeader::Data { reader, .. } = read_hybrid_uni_header(recv).await {
                    break reader;
                }
            };
            let mut received_seqs = Vec::with_capacity(TCP_COUNT);
            while received_seqs.len() < TCP_COUNT {
                let pkt = tokio::time::timeout(Duration::from_secs(2), uni_recv.next())
                    .await
                    .expect("idle MpscTunnel must re-arm flush_notifier after bypass drain")
                    .unwrap()
                    .unwrap();
                assert_eq!(pkt.payload().len(), 1500);
                let seq = u64::from_be_bytes(pkt.payload()[..8].try_into().unwrap()) as usize;
                received_seqs.push(seq);
            }
            assert_eq!(received_seqs, (0..TCP_COUNT).collect::<Vec<_>>());
            assert!(
                drain_start.elapsed() < Duration::from_secs(2),
                "expected prompt idle flush wakeup after bypass drain, took {:?}",
                drain_start.elapsed()
            );

            drop(client_mpsc);
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn datagram_bypass_sink_delivers_udp_and_ping_while_hybrid_shard_is_backpressured() {
        use futures::SinkExt as _;

        tokio::time::timeout(Duration::from_secs(15), async {
            let sni = derive_auto_sni("dgram-bypass-mesh", None);
            let server_crypto = tls::build_server_quic_crypto(&sni, None, None).unwrap();
            let mut srv_transport = quinn::TransportConfig::default();
            srv_transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(16));
            srv_transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(16));
            srv_transport.stream_receive_window(quinn::VarInt::from_u32(4096));
            srv_transport.receive_window(quinn::VarInt::from_u32(1024 * 1024));
            srv_transport.datagram_receive_buffer_size(Some(256 * 1024));
            let server_cfg = build_server_config(server_crypto, Arc::new(srv_transport));
            let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let server_addr = server_ep.local_addr().unwrap();

            let auth_secret = derive_auth_secret_key("dgram-bypass-mesh", "dgram-bypass-secret");
            let server_accept = tokio::spawn(async move {
                let incoming = server_ep.accept().await.unwrap();
                let conn = incoming.await.unwrap();
                let (send0, recv0, ctrl_send, _) =
                    tls::server_authenticate_connection(&conn, &auth_secret, 0)
                        .await
                        .unwrap();
                (server_ep, conn, send0, recv0, ctrl_send)
            });

            let client_crypto = build_client_quic_crypto().unwrap();
            let client_transport =
                build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::JitterBbr);
            let client_cfg = build_client_config(client_crypto, client_transport);
            let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            client_ep.set_default_client_config(client_cfg);
            let c_conn = client_ep
                .connect(server_addr, &derive_auto_sni("dgram-bypass-mesh", None))
                .unwrap()
                .await
                .unwrap();
            let (mut c_send0, mut c_recv0) = c_conn.open_bi().await.unwrap();
            let (c_ctrl_send, c_outcome) =
                client_authenticate_stream0(&c_conn, &mut c_send0, &mut c_recv0, &auth_secret, 0)
                    .await
                    .unwrap();
            let client_tunnel = build_quic_hy2_tunnel(
                c_conn,
                client_ep,
                c_send0,
                c_recv0,
                c_ctrl_send,
                Arc::new(AtomicUsize::new(0)),
                QuicHy2Profile::JitterBbr,
                None,
                c_outcome.peer_supports_dgram_frag,
                TunnelInfo {
                    tunnel_type: QUIC_HY2_SCHEME.to_owned(),
                    local_addr: None,
                    remote_addr: None,
                    resolved_remote_addr: None,
                },
            );
            let mut bypass = client_tunnel
                .datagram_bypass_sink()
                .expect("quic-hy2 tunnel must expose DatagramBypassSink");
            let (_c_rx, mut c_tx) = client_tunnel.split();

            let (_server_ep, s_conn, _s_send0, _s_recv0, _s_ctrl_send) =
                server_accept.await.unwrap();

            // Saturate a HybridShard (Compact FramedWriter cap = 32 KiB + 4 KiB stream_receive_window)
            // using keyed L4MuxTcp without reading uni shards on the server until c_tx.poll_ready stalls.
            // Under default JitterBbr, raw L3 Data(protocol==6) bypasses over QUIC DATAGRAM rather
            // than entering reliable HybridShard streams.
            let tcp_flow = FlowKey {
                src: "192.0.2.10:42000".parse().unwrap(),
                dst: "198.51.100.20:5201".parse().unwrap(),
                protocol: 6,
            };
            let mut l4_mux_tcp = make_test_packet(b"l4-mux-tcp", PacketType::L4MuxTcp);
            l4_mux_tcp.set_l4_mux_shard_key(Some(1));
            assert!(!(bypass.can_bypass)(&l4_mux_tcp));

            let mut tcp_count = 0usize;
            let mut tcp_payload = vec![0x55u8; 1500];
            for seq in 0..128usize {
                tcp_payload[..8].copy_from_slice(&(seq as u64).to_be_bytes());
                let mut pkt = make_test_packet(&tcp_payload, PacketType::L4MuxTcp);
                pkt.set_l4_mux_shard_key(Some(1));
                assert!(!(bypass.can_bypass)(&pkt));
                match tokio::time::timeout(
                    Duration::from_millis(200),
                    std::future::poll_fn(|cx| c_tx.as_mut().poll_ready(cx)),
                )
                .await
                {
                    Ok(res) => {
                        res.unwrap();
                        c_tx.as_mut().start_send(pkt).unwrap();
                        tcp_count += 1;
                    }
                    Err(_) => break,
                }
            }
            assert!(
                tcp_count > 0 && tcp_count < 128,
                "expected HybridShard to backpressure primary sink, accepted {tcp_count} packets"
            );

            // Send an L3 TCP Data(protocol==6) packet, a UDP Data(protocol==17) packet, and a
            // Ping heartbeat via DatagramBypassSink while c_tx is stalled on L4MuxTcp HybridShard.
            let mut l3_tcp_pkt = make_test_packet(b"l3-tcp-dgram-bypass", PacketType::Data);
            l3_tcp_pkt.set_flow_key(Some(tcp_flow));
            let udp_flow = FlowKey {
                src: "192.0.2.10:50000".parse().unwrap(),
                dst: "198.51.100.20:9999".parse().unwrap(),
                protocol: 17,
            };
            let mut udp_pkt = make_test_packet(b"udp-bypass-echo", PacketType::Data);
            udp_pkt.set_flow_key(Some(udp_flow));
            let ping_pkt = make_test_packet(b"ping-bypass", PacketType::Ping);
            assert!((bypass.can_bypass)(&l3_tcp_pkt));
            assert!((bypass.can_bypass)(&udp_pkt));
            assert!((bypass.can_bypass)(&ping_pkt));

            bypass.sink.send(l3_tcp_pkt).await.unwrap();
            bypass.sink.send(udp_pkt).await.unwrap();
            bypass.sink.send(ping_pkt).await.unwrap();
            bypass.sink.flush().await.unwrap();

            let mut dgram_payloads = Vec::new();
            for _ in 0..3 {
                let dgram = tokio::time::timeout(Duration::from_secs(2), s_conn.read_datagram())
                    .await
                    .expect(
                        "L3 TCP, UDP, and Ping datagrams must bypass stalled L4MuxTcp HybridShard immediately",
                    )
                    .unwrap();
                let buf = dgram
                    .try_into_mut()
                    .unwrap_or_else(|b| BytesMut::from(b.as_ref()));
                let pkt = ZCPacket::new_from_buf(buf, ZCPacketType::DummyTunnel);
                dgram_payloads.push(pkt.payload().to_vec());
            }
            assert!(dgram_payloads.contains(&b"l3-tcp-dgram-bypass".to_vec()));
            assert!(dgram_payloads.contains(&b"udp-bypass-echo".to_vec()));
            assert!(dgram_payloads.contains(&b"ping-bypass".to_vec()));

            // Now accept and drain the uni shard on the server and verify all TCP frames arrive.
            let mut uni_recv = loop {
                let recv = tokio::time::timeout(Duration::from_secs(2), s_conn.accept_uni())
                    .await
                    .unwrap()
                    .unwrap();
                if let AcceptedUniHeader::Data { reader, .. } = read_hybrid_uni_header(recv).await {
                    break reader;
                }
            };
            let mut tcp_seqs = Vec::with_capacity(tcp_count);
            let drain_fut = async {
                while tcp_seqs.len() < tcp_count {
                    let pkt = tokio::time::timeout(Duration::from_secs(2), uni_recv.next())
                        .await
                        .unwrap()
                        .unwrap()
                        .unwrap();
                    let seq = u64::from_be_bytes(pkt.payload()[..8].try_into().unwrap()) as usize;
                    tcp_seqs.push(seq);
                }
                Ok::<(), TunnelError>(())
            };
            let flush_loop = async {
                loop {
                    std::future::poll_fn(|cx| c_tx.as_mut().poll_ready(cx)).await?;
                    c_tx.flush().await?;
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                #[allow(unreachable_code)]
                Ok::<(), TunnelError>(())
            };
            tokio::select! {
                res = drain_fut => res.unwrap(),
                res = flush_loop => unreachable!("flush_loop exited early: {res:?}"),
            }
            assert_eq!(tcp_seqs, (0..tcp_count).collect::<Vec<_>>());

            bypass.sink.close().await.unwrap();
            c_tx.close().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn hy2_datagram_reassembler_handles_out_of_order_duplicates_overlap_and_expiry() {
        let pkt = make_test_packet(&vec![0x7au8; 2_500], PacketType::Data);
        let raw = pkt.convert_type(ZCPacketType::DummyTunnel).into_bytes();
        let alloc = AtomicU32::new(100);
        let mut frags: Vec<Bytes> = fragment_datagram_bytes(&raw, 1_150, &alloc)
            .expect("2516B packet must fragment cleanly at 1150B max_dgram")
            .into_iter()
            .collect();
        assert_eq!(frags.len(), 3);
        for f in &frags {
            assert!(f.len() <= 1_150);
            assert!(Hy2DatagramReassembler::is_fragment_datagram(f));
        }

        let mut reasm = Hy2DatagramReassembler::default();
        let t0 = Instant::now();
        // Out-of-order + duplicate fragment must reassemble once without corruption.
        assert!(reasm.push_fragment(&frags[2], t0).is_none());
        assert!(reasm.push_fragment(&frags[2], t0).is_none());
        assert!(reasm.push_fragment(&frags[0], t0).is_none());
        let completed = reasm
            .push_fragment(&frags[1], t0)
            .expect("final missing fragment must complete packet");
        assert_eq!(completed.payload(), &vec![0x7au8; 2_500][..]);
        assert_eq!(reasm.buffered_bytes, 0);

        // Single-byte final fragment (total datagram len = 13 < PEER_MANAGER_HEADER_SIZE = 16)
        // must still be recognized as a fragment and reassemble cleanly.
        let chunk_cap = 1_150 - HY2_DGRAM_FRAG_HEADER_LEN;
        let exact_1b_tail_payload_len = 2 * chunk_cap - PEER_MANAGER_HEADER_SIZE + 1;
        let tail_pkt = make_test_packet(
            &vec![0x33u8; exact_1b_tail_payload_len],
            PacketType::L4MuxUdp,
        );
        let tail_raw = tail_pkt
            .convert_type(ZCPacketType::DummyTunnel)
            .into_bytes();
        let tail_frags: Vec<Bytes> = fragment_datagram_bytes(&tail_raw, 1_150, &alloc)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(tail_frags.len(), 3);
        assert_eq!(tail_frags[2].len(), HY2_DGRAM_FRAG_HEADER_LEN + 1);
        assert!(Hy2DatagramReassembler::is_fragment_datagram(&tail_frags[2]));
        assert!(reasm.push_fragment(&tail_frags[2], t0).is_none());
        assert!(reasm.push_fragment(&tail_frags[0], t0).is_none());
        let completed_tail = reasm.push_fragment(&tail_frags[1], t0).unwrap();
        assert_eq!(completed_tail.payload().len(), exact_1b_tail_payload_len);

        // Expired incomplete entry must be evicted after HY2_DGRAM_REASM_TTL.
        let stale_pkt = make_test_packet(&vec![0x11u8; 1_500], PacketType::Data);
        let stale_raw = stale_pkt
            .convert_type(ZCPacketType::DummyTunnel)
            .into_bytes();
        let stale_frags: Vec<Bytes> = fragment_datagram_bytes(&stale_raw, 1_150, &alloc)
            .unwrap()
            .into_iter()
            .collect();
        assert!(reasm.push_fragment(&stale_frags[0], t0).is_none());
        assert_eq!(reasm.entries.len(), 1);
        assert!(
            reasm
                .push_fragment(
                    &stale_frags[1],
                    t0 + HY2_DGRAM_REASM_TTL + Duration::from_secs(1)
                )
                .is_none()
        );
        // After expiry, fragment 1 started a fresh incomplete slot; evict again cleanly.
        reasm.evict_expired(t0 + HY2_DGRAM_REASM_TTL * 2 + Duration::from_secs(2));
        assert_eq!(reasm.entries.len(), 0);
        assert_eq!(reasm.buffered_bytes, 0);

        // Overlapping offset forgery must be rejected without completing.
        let mut bad_frag = BytesMut::from(frags.pop().unwrap().as_ref());
        bad_frag[12..16].fill(0); // collides with frag 0 at offset 0
        assert!(reasm.push_fragment(&frags[0], t0).is_none());
        assert!(reasm.push_fragment(&bad_frag.freeze(), t0).is_none());

        // Jumbo 20,000-byte IPv4 TUN payload (> old 16 KiB / 16-frag cap) must fragment
        // and reassemble cleanly up to the full 65,600-byte u32 budget without black-holing.
        let jumbo_body: Vec<u8> = (0..20_000usize)
            .map(|i| (i.wrapping_mul(37).wrapping_add(11) & 0xff) as u8)
            .collect();
        let jumbo_pkt = make_test_packet(&jumbo_body, PacketType::Data);
        let jumbo_raw = jumbo_pkt
            .convert_type(ZCPacketType::DummyTunnel)
            .into_bytes();
        let jumbo_frags = fragment_datagram_bytes(&jumbo_raw, 1_150, &alloc)
            .expect("20,000-byte jumbo packet must fragment cleanly");
        assert!(
            jumbo_frags.len() > 16 && jumbo_frags.len() <= HY2_DGRAM_MAX_FRAGS,
            "expected >16 and <=64 fragments for 20,000B jumbo packet, got {}",
            jumbo_frags.len()
        );
        let mut jumbo_out = None;
        for f in jumbo_frags.into_iter().rev() {
            jumbo_out = reasm.push_fragment(&f, t0);
        }
        let jumbo_reasm = jumbo_out.expect("20,000-byte jumbo packet must reassemble");
        assert_eq!(jumbo_reasm.payload(), jumbo_body.as_slice());

        // Max-MTU boundary tests: DummyTunnel total lengths 65_535, 65_536, and 65_567
        // (65_535B IPv4 + 16B PeerManagerHeader + 16B AEAD tail) must fragment and reassemble
        // bit-identically at max_dgram = 1_150, while 65_601 (> HY2_DGRAM_MAX_TOTAL_LEN) fails cleanly.
        for total_dummy_len in [65_535usize, 65_536, 65_567] {
            let payload_len = total_dummy_len - PEER_MANAGER_HEADER_SIZE;
            let body: Vec<u8> = (0..payload_len)
                .map(|i| (i.wrapping_mul(29).wrapping_add(5) & 0xff) as u8)
                .collect();
            let pkt = make_test_packet(&body, PacketType::Data);
            let raw = pkt.convert_type(ZCPacketType::DummyTunnel).into_bytes();
            assert_eq!(raw.len(), total_dummy_len);
            let frags = fragment_datagram_bytes(&raw, 1_150, &alloc).unwrap_or_else(|| {
                panic!("DummyTunnel len {total_dummy_len} must fragment cleanly")
            });
            assert!(frags.len() <= HY2_DGRAM_MAX_FRAGS);
            let mut out = None;
            for f in frags.into_iter().rev() {
                assert!(Hy2DatagramReassembler::is_fragment_datagram(&f));
                out = reasm.push_fragment(&f, t0);
            }
            let got = out.unwrap_or_else(|| {
                panic!("DummyTunnel len {total_dummy_len} must reassemble cleanly")
            });
            assert_eq!(got.payload(), body.as_slice());
        }

        let over_max_body = vec![0x42u8; (HY2_DGRAM_MAX_TOTAL_LEN + 1) - PEER_MANAGER_HEADER_SIZE];
        let over_max_raw = make_test_packet(&over_max_body, PacketType::Data)
            .convert_type(ZCPacketType::DummyTunnel)
            .into_bytes();
        assert_eq!(over_max_raw.len(), HY2_DGRAM_MAX_TOTAL_LEN + 1);
        assert!(
            fragment_datagram_bytes(&over_max_raw, 1_150, &alloc).is_none(),
            "DummyTunnel len > HY2_DGRAM_MAX_TOTAL_LEN (65_601) must be rejected cleanly"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_hy2_default_fragments_oversized_data_over_datagram_without_stream0_hol() {
        use futures::SinkExt as _;

        tokio::time::timeout(Duration::from_secs(15), async {
            let sni = derive_auto_sni("dgram-frag-mesh", None);
            let server_crypto = tls::build_server_quic_crypto(&sni, None, None).unwrap();
            let mut srv_transport = quinn::TransportConfig::default();
            srv_transport.initial_mtu(1200);
            srv_transport.min_mtu(1200);
            srv_transport.mtu_discovery_config(None);
            srv_transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(16));
            srv_transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(16));
            srv_transport.stream_receive_window(quinn::VarInt::from_u32(4096));
            srv_transport.receive_window(quinn::VarInt::from_u32(1024 * 1024));
            srv_transport.datagram_receive_buffer_size(Some(512 * 1024));
            let server_cfg = build_server_config(server_crypto, Arc::new(srv_transport));
            let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let server_addr = server_ep.local_addr().unwrap();

            let auth_secret = derive_auth_secret_key("dgram-frag-mesh", "dgram-frag-secret");
            let server_accept = tokio::spawn(async move {
                let incoming = server_ep.accept().await.unwrap();
                let conn = incoming.await.unwrap();
                let (send0, recv0, ctrl_send, outcome) =
                    tls::server_authenticate_connection(&conn, &auth_secret, 0)
                        .await
                        .unwrap();
                assert!(
                    outcome.peer_supports_dgram_frag,
                    "server must negotiate peer_supports_dgram_frag via GREASE capability tag"
                );
                build_quic_hy2_tunnel(
                    conn,
                    server_ep,
                    send0,
                    recv0,
                    ctrl_send,
                    Arc::new(AtomicUsize::new(0)),
                    QuicHy2Profile::JitterBbr,
                    None,
                    outcome.peer_supports_dgram_frag,
                    TunnelInfo {
                        tunnel_type: QUIC_HY2_SCHEME.to_owned(),
                        local_addr: None,
                        remote_addr: None,
                        resolved_remote_addr: None,
                    },
                )
            });

            let client_crypto = build_client_quic_crypto().unwrap();
            let mut client_transport = quinn::TransportConfig::default();
            client_transport.initial_mtu(1200);
            client_transport.min_mtu(1200);
            client_transport.mtu_discovery_config(None);
            client_transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(16));
            client_transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(16));
            client_transport.datagram_receive_buffer_size(Some(512 * 1024));
            client_transport.datagram_send_buffer_size(512 * 1024);
            let client_cfg = build_client_config(client_crypto, Arc::new(client_transport));
            let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            client_ep.set_default_client_config(client_cfg);
            let c_conn = client_ep
                .connect(server_addr, &derive_auto_sni("dgram-frag-mesh", None))
                .unwrap()
                .await
                .unwrap();
            let max_dgram = c_conn.max_datagram_size().unwrap();
            assert!(
                max_dgram < 1_380,
                "fixed 1200B QUIC MTU must yield max_dgram < 1380 (got {max_dgram})"
            );
            let (mut c_send0, mut c_recv0) = c_conn.open_bi().await.unwrap();
            let (c_ctrl_send, c_outcome) =
                client_authenticate_stream0(&c_conn, &mut c_send0, &mut c_recv0, &auth_secret, 0)
                    .await
                    .unwrap();
            assert!(
                c_outcome.peer_supports_dgram_frag,
                "client must negotiate peer_supports_dgram_frag via GREASE capability tag"
            );

            let client_tunnel = build_quic_hy2_tunnel(
                c_conn,
                client_ep,
                c_send0,
                c_recv0,
                c_ctrl_send,
                Arc::new(AtomicUsize::new(0)),
                QuicHy2Profile::JitterBbr,
                None,
                c_outcome.peer_supports_dgram_frag,
                TunnelInfo {
                    tunnel_type: QUIC_HY2_SCHEME.to_owned(),
                    local_addr: None,
                    remote_addr: None,
                    resolved_remote_addr: None,
                },
            );
            let mut bypass = client_tunnel
                .datagram_bypass_sink()
                .expect("quic-hy2 must expose DatagramBypassSink");
            let (_c_rx, mut c_tx) = client_tunnel.split();
            let server_tunnel = server_accept.await.unwrap();
            let (mut s_rx, _s_tx) = server_tunnel.split();

            // Send oversized 1400B Data(protocol==6) and 1400B L4MuxUdp packets (> max_dgram):
            // can_bypass must accept BOTH and deliver them fragmented over QUIC DATAGRAM,
            // reassembled identically on the server stream.
            let tcp_flow = FlowKey {
                src: "192.0.2.10:42000".parse().unwrap(),
                dst: "198.51.100.20:5201".parse().unwrap(),
                protocol: 6,
            };
            let tcp_body: Vec<u8> = (0..1_400usize).map(|i| (i.wrapping_mul(13) & 0xff) as u8).collect();
            let mut oversized_tcp = make_test_packet(&tcp_body, PacketType::Data);
            oversized_tcp.set_flow_key(Some(tcp_flow));
            assert!(
                (bypass.can_bypass)(&oversized_tcp),
                "oversized 1400B L3 TCP Data must fragment via DatagramBypassSink rather than falling back to Stream 0"
            );

            let udp_body: Vec<u8> = (0..1_400usize).map(|i| (i.wrapping_mul(29) & 0xff) as u8).collect();
            let oversized_udp = make_test_packet(&udp_body, PacketType::L4MuxUdp);
            assert!(
                (bypass.can_bypass)(&oversized_udp),
                "oversized 1400B L4MuxUdp must fragment via DatagramBypassSink"
            );

            bypass.sink.send(oversized_tcp).await.unwrap();
            bypass.sink.send(oversized_udp).await.unwrap();
            bypass.sink.flush().await.unwrap();

            let mut received = Vec::new();
            for _ in 0..2 {
                let pkt = tokio::time::timeout(Duration::from_secs(3), s_rx.next())
                    .await
                    .expect("fragmented datagram must reassemble promptly")
                    .unwrap()
                    .unwrap();
                received.push(pkt.payload().to_vec());
            }
            assert!(received.contains(&tcp_body));
            assert!(received.contains(&udp_body));

            bypass.sink.close().await.unwrap();
            c_tx.close().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn quic_hy2_hybrid_stream_closes_conn_on_l4_mux_shard_read_error_while_isolating_l3() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let sni = derive_auto_sni("hybrid-l4mux-err", None);
            let server_crypto = tls::build_server_quic_crypto(&sni, None, None).unwrap();
            let mut transport = quinn::TransportConfig::default();
            transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(16));
            transport.max_concurrent_uni_streams(quinn::VarInt::from_u32(16));
            let transport = Arc::new(transport);
            let server_cfg = build_server_config(server_crypto, transport.clone());
            let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let server_addr = server_ep.local_addr().unwrap();

            let client_crypto = build_client_quic_crypto().unwrap();
            let client_cfg = build_client_config(client_crypto, transport);
            let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            client_ep.set_default_client_config(client_cfg);

            let (c_conn, s_conn) = tokio::join!(
                async { client_ep.connect(server_addr, &sni).unwrap().await.unwrap() },
                async { server_ep.accept().await.unwrap().await.unwrap() },
            );

            // 1. Raw-L3 shard under HybridStream: framing reset isolates ONLY the shard while
            //    keeping the QUIC connection open.
            use easytier_core::tunnel::framed::ZCPacketToBytes as _;
            let mut l3_send = c_conn.open_uni().await.unwrap();
            let l3_bytes = TcpZCPacketToBytes
                .zcpacket_into_bytes(make_test_packet(b"raw-l3-frame", PacketType::Data))
                .unwrap();
            l3_send.write_all(&l3_bytes).await.unwrap();
            let l3_recv = s_conn.accept_uni().await.unwrap();
            let mut l3_stream = HybridShardStream {
                reader: FramedReader::new(l3_recv, QUIC_HY2_MAX_FRAME_SIZE),
                conn: s_conn.clone(),
                is_reliable_l4_mux: false,
                saw_l4_mux_tcp: false,
            };
            let first = l3_stream.next().await.expect("raw L3 packet");
            assert_eq!(first.payload(), b"raw-l3-frame");
            let _ = l3_send.reset(42u32.into());
            assert!(l3_stream.next().await.is_none());
            assert!(
                s_conn.close_reason().is_none(),
                "raw-L3 shard reset under hybrid-stream must keep QUIC connection alive"
            );

            // 2. Dedicated ET_L4MUX_STREAM_MAGIC (0x4d) shard under HybridStream: first-frame
            //    reset BEFORE any complete frame decodes MUST still close the QUIC connection.
            let mut first_err_send = c_conn.open_uni().await.unwrap();
            first_err_send
                .write_all(&[ET_L4MUX_STREAM_MAGIC])
                .await
                .unwrap();
            let mux_bytes = TcpZCPacketToBytes
                .zcpacket_into_bytes(make_test_packet(b"l4mux-first-frame", PacketType::L4MuxTcp))
                .unwrap();
            first_err_send.write_all(&mux_bytes[..6]).await.unwrap();
            let first_err_recv = s_conn.accept_uni().await.unwrap();
            let AcceptedUniHeader::Data {
                reader: first_err_reader,
                is_reliable_l4_mux,
            } = read_hybrid_uni_header(first_err_recv).await
            else {
                panic!("expected Data header for ET_L4MUX_STREAM_MAGIC");
            };
            assert!(
                is_reliable_l4_mux,
                "ET_L4MUX_STREAM_MAGIC must identify reliable L4Mux shard from byte 0"
            );
            let mut first_err_stream = HybridShardStream {
                reader: first_err_reader,
                conn: s_conn.clone(),
                is_reliable_l4_mux,
                saw_l4_mux_tcp: false,
            };
            let _ = first_err_send.reset(7u32.into());
            assert!(first_err_stream.next().await.is_none());
            assert!(
                s_conn.close_reason().is_some(),
                "first-frame reset on 0x4d reliable L4Mux shard MUST close QUIC connection"
            );

            // 3. Partial-frame clean FIN on a reliable L4Mux shard MUST trigger UnexpectedEof and
            //    close a fresh QUIC connection even without STOP_SENDING / RESET_STREAM.
            let (c_conn2, s_conn2) = tokio::join!(
                async { client_ep.connect(server_addr, &sni).unwrap().await.unwrap() },
                async { server_ep.accept().await.unwrap().await.unwrap() },
            );
            let mut eof_send = c_conn2.open_uni().await.unwrap();
            eof_send.write_all(&[ET_L4MUX_STREAM_MAGIC]).await.unwrap();
            eof_send.write_all(&mux_bytes[..10]).await.unwrap();
            eof_send.finish().unwrap();
            let eof_recv = s_conn2.accept_uni().await.unwrap();
            let AcceptedUniHeader::Data {
                reader: eof_reader,
                is_reliable_l4_mux,
            } = read_hybrid_uni_header(eof_recv).await
            else {
                panic!("expected Data header for ET_L4MUX_STREAM_MAGIC");
            };
            let mut eof_stream = HybridShardStream {
                reader: eof_reader,
                conn: s_conn2.clone(),
                is_reliable_l4_mux,
                saw_l4_mux_tcp: false,
            };
            assert!(eof_stream.next().await.is_none());
            assert!(
                s_conn2.close_reason().is_some(),
                "partial-frame EOF on reliable L4Mux shard MUST close QUIC connection"
            );

            // 4. Mixed-profile end-to-end classification through build_hybrid_packet_stream:
            //    a jitter-bbr receiver (`is_hybrid_stream = false`) receiving from a capable
            //    hybrid-stream sender (`peer_supports_dedicated_l4_mux_shards = true`) MUST
            //    isolate 0x54 raw-L3 shard resets without closing the QUIC connection while
            //    still closing the QUIC connection on a 0x4d reliable L4Mux shard reset.
            let (c_conn3, s_conn3) = tokio::join!(
                async { client_ep.connect(server_addr, &sni).unwrap().await.unwrap() },
                async { server_ep.accept().await.unwrap().await.unwrap() },
            );
            let (mut c_bidi_tx, _c_bidi_rx) = c_conn3.open_bi().await.unwrap();
            c_bidi_tx.write_all(&l3_bytes).await.unwrap();
            let (_s_bidi_tx, s_bidi_rx) = s_conn3.accept_bi().await.unwrap();
            let s_ctrl = s_conn3.open_uni().await.unwrap();
            let s_guard = QuicHy2ConnGuard::new(
                s_conn3.clone(),
                s_ctrl,
                server_ep.clone(),
                Arc::new(AtomicUsize::new(1)),
            );
            let mut mixed_stream =
                build_hybrid_packet_stream(s_bidi_rx, s_conn3.clone(), s_guard, false, true);

            let init_pkt = mixed_stream.next().await.unwrap().unwrap();
            assert_eq!(init_pkt.payload(), b"raw-l3-frame");

            // 4a. 0x54 raw-L3 shard reset -> isolated, connection stays open!
            let mut mixed_l3_send = c_conn3.open_uni().await.unwrap();
            mixed_l3_send
                .write_all(&[ET_DATA_STREAM_MAGIC])
                .await
                .unwrap();
            mixed_l3_send.write_all(&l3_bytes).await.unwrap();
            let got_l3 = mixed_stream.next().await.unwrap().unwrap();
            assert_eq!(got_l3.payload(), b"raw-l3-frame");
            let _ = mixed_l3_send.reset(99u32.into());

            // Subsequent packet over the control bidi stream proves the QUIC conn is still alive!
            let follow_bytes = TcpZCPacketToBytes
                .zcpacket_into_bytes(make_test_packet(b"still-alive", PacketType::Data))
                .unwrap();
            c_bidi_tx.write_all(&follow_bytes).await.unwrap();
            let got_follow = mixed_stream.next().await.unwrap().unwrap();
            assert_eq!(got_follow.payload(), b"still-alive");
            assert!(
                s_conn3.close_reason().is_none(),
                "0x54 raw-L3 shard reset from capable hybrid-stream sender must NOT close jitter-bbr receiver QUIC conn"
            );

            // 4b. 0x4d dedicated L4Mux shard partial-frame EOF (before any complete frame decodes)
            //     through build_hybrid_packet_stream MUST close the QUIC connection!
            let mut mixed_l4_send = c_conn3.open_uni().await.unwrap();
            mixed_l4_send
                .write_all(&[ET_L4MUX_STREAM_MAGIC])
                .await
                .unwrap();
            mixed_l4_send.write_all(&mux_bytes[..6]).await.unwrap();
            mixed_l4_send.finish().unwrap();
            let _ = mixed_stream.next().await;
            assert!(
                s_conn3.close_reason().is_some(),
                "0x4d reliable L4Mux shard partial-frame EOF through build_hybrid_packet_stream MUST close QUIC conn"
            );

            // 4c. 0x4d dedicated L4Mux shard RESET_STREAM after header acceptance through
            //     build_hybrid_packet_stream MUST also close the QUIC connection!
            let (c_conn4, s_conn4) = tokio::join!(
                async { client_ep.connect(server_addr, &sni).unwrap().await.unwrap() },
                async { server_ep.accept().await.unwrap().await.unwrap() },
            );
            let (mut c_bidi_tx4, _c_bidi_rx4) = c_conn4.open_bi().await.unwrap();
            c_bidi_tx4.write_all(&l3_bytes).await.unwrap();
            let (_s_bidi_tx4, s_bidi_rx4) = s_conn4.accept_bi().await.unwrap();
            let s_ctrl4 = s_conn4.open_uni().await.unwrap();
            let s_guard4 = QuicHy2ConnGuard::new(
                s_conn4.clone(),
                s_ctrl4,
                server_ep.clone(),
                Arc::new(AtomicUsize::new(1)),
            );
            let mut mixed_stream4 =
                build_hybrid_packet_stream(s_bidi_rx4, s_conn4.clone(), s_guard4, false, true);
            let _ = mixed_stream4.next().await.unwrap().unwrap();
            let mut mixed_l4_rst = c_conn4.open_uni().await.unwrap();
            mixed_l4_rst
                .write_all(&[ET_L4MUX_STREAM_MAGIC])
                .await
                .unwrap();
            mixed_l4_rst.write_all(&mux_bytes).await.unwrap();
            let got_mux = mixed_stream4.next().await.unwrap().unwrap();
            assert_eq!(got_mux.payload(), b"l4mux-first-frame");
            let _ = mixed_l4_rst.reset(7u32.into());
            let _ = mixed_stream4.next().await;
            assert!(
                s_conn4.close_reason().is_some(),
                "0x4d reliable L4Mux shard reset through build_hybrid_packet_stream MUST close QUIC conn"
            );

            // 4d. Reset BEFORE byte-0 header decoding (AcceptedUniHeader::HeaderError) MUST
            //     close an open QUIC connection even for capable peers so a reliable 0x4d shard
            //     reset in flight before header read can never be silently ignored.
            let (c_conn5, s_conn5) = tokio::join!(
                async { client_ep.connect(server_addr, &sni).unwrap().await.unwrap() },
                async { server_ep.accept().await.unwrap().await.unwrap() },
            );
            let (mut c_bidi_tx5, _c_bidi_rx5) = c_conn5.open_bi().await.unwrap();
            c_bidi_tx5.write_all(&l3_bytes).await.unwrap();
            let (_s_bidi_tx5, s_bidi_rx5) = s_conn5.accept_bi().await.unwrap();
            let s_ctrl5 = s_conn5.open_uni().await.unwrap();
            let s_guard5 = QuicHy2ConnGuard::new(
                s_conn5.clone(),
                s_ctrl5,
                server_ep.clone(),
                Arc::new(AtomicUsize::new(1)),
            );
            let mut mixed_stream5 =
                build_hybrid_packet_stream(s_bidi_rx5, s_conn5.clone(), s_guard5, false, true);
            let _ = mixed_stream5.next().await.unwrap().unwrap();
            let mut pre_hdr_rst = c_conn5.open_uni().await.unwrap();
            pre_hdr_rst
                .write_all(&[ET_L4MUX_STREAM_MAGIC])
                .await
                .unwrap();
            pre_hdr_rst.write_all(&mux_bytes[..6]).await.unwrap();
            // Immediately reset before receiver consumes byte 0 so Quinn delivers HeaderError.
            let _ = pre_hdr_rst.reset(7u32.into());
            let _ = tokio::time::timeout(Duration::from_secs(5), mixed_stream5.next())
                .await
                .expect("mixed_stream5 did not terminate on HeaderError");
            assert!(
                s_conn5.close_reason().is_some(),
                "unclassifiable uni shard reset before header read MUST close QUIC conn"
            );
        })
        .await
        .unwrap();
    }

    #[test]
    fn send_window_smoother_survives_probe_rtt_dip_and_decays_on_sustained_drop() {
        let t0 = Instant::now();
        let mut smoother = SendWindowSmoother::new(SEND_WINDOW_BOUNDS);
        let peak_cwnd = 1_500_000u64;
        let probe_rtt_cwnd = 4 * u64::from(brutal::IPV4_PMTU_UPPER_BOUND);

        let initial = smoother
            .update(peak_cwnd, t0)
            .expect("initial cwnd must set send_window");
        assert_eq!(initial, peak_cwnd * 2 + SEND_WINDOW_BOUNDS.1);

        // Simulate a 600ms WAN ProbeRtt where cwnd drops to 4*MTU while polled every 10ms.
        // The send_window must stay above 1.4 MiB instead of collapsing down to 512 KiB.
        let mut now = t0;
        let mut min_during_probe_rtt = smoother.last_send_window;
        for _ in 0..60 {
            now += Duration::from_millis(10);
            if let Some(win) = smoother.update(probe_rtt_cwnd, now) {
                min_during_probe_rtt = min_during_probe_rtt.min(win);
            }
        }
        assert!(
            min_during_probe_rtt >= 1_400_000,
            "600ms ProbeRtt must not collapse send_window toward 512 KiB: min={min_during_probe_rtt}"
        );

        // Once ProbeRtt ends and cwnd recovers, send_window must snap back immediately.
        now += Duration::from_millis(10);
        let recovered = smoother
            .update(peak_cwnd, now)
            .expect("cwnd recovery must immediately restore send_window");
        assert_eq!(recovered, initial);

        // Under a genuine sustained 2.5s bottleneck drop (cwnd = 100 KB), smoothed_cwnd must
        // converge toward 100 KB and send_window must converge within the lowat/2 hysteresis band
        // of send_window_min (512 KiB).
        for _ in 0..250 {
            now += Duration::from_millis(10);
            let _ = smoother.update(100_000, now);
        }
        assert!(
            smoother.smoothed_cwnd <= 155_000,
            "genuine sustained cwnd drop must decay smoothed_cwnd toward 100 KB, got {}",
            smoother.smoothed_cwnd
        );
        assert!(
            smoother.last_send_window <= SEND_WINDOW_BOUNDS.0 + SEND_WINDOW_BOUNDS.1 / 2,
            "genuine sustained cwnd drop must converge send_window within lowat/2 of send_window_min: got {}",
            smoother.last_send_window
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_stream_opens_33_concurrent_uni_streams_with_16_shards_without_deadlock() {
        assert_eq!(HYBRID_TCP_SHARD_COUNT, 16);

        tokio::time::timeout(Duration::from_secs(15), async {
            let mut server_opts = QuicHy2Options::new("shards16-mesh", "shards16-secret");
            server_opts.bind_device = false;
            server_opts.quic_hy2_profile = "hybrid-stream".to_owned();
            let mut listener = QuicHy2TunnelListener::new(
                "quic-hy2://127.0.0.1:0?profile=hybrid-stream"
                    .parse()
                    .unwrap(),
                server_opts,
            );
            listener.listen().await.unwrap();
            let dial_url = listener.local_url();

            let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                let mut payloads = Vec::with_capacity(32);
                for _ in 0..32 {
                    let pkt = rx.next().await.unwrap().unwrap();
                    payloads.push(pkt.payload().to_vec());
                }
                tx.send(make_test_packet(b"all-32-shards-ok", PacketType::Pong))
                    .await
                    .unwrap();
                tx.flush().await.unwrap();
                let _ = done_rx.await;
                payloads
            });

            let mut client_opts = QuicHy2Options::new("shards16-mesh", "shards16-secret");
            client_opts.bind_device = false;
            client_opts.quic_hy2_profile = "hybrid-stream".to_owned();
            let connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
            let client_tunnel = connector.connect_tunnel().await.unwrap();
            let (mut rx, mut tx) = client_tunnel.split();

            // Find 16 FlowKeys whose hybrid_shard_index covers all 16 L3Hybrid shards 0..16.
            let mut l3_flows: [Option<FlowKey>; HYBRID_TCP_SHARD_COUNT] = [None; 16];
            let mut port = 10_000u16;
            while l3_flows.iter().any(|f| f.is_none()) {
                let fk = FlowKey {
                    src: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10)), port),
                    dst: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 20)), 443),
                    protocol: 6,
                };
                let bucket = hybrid_shard_index(&fk);
                if l3_flows[bucket].is_none() {
                    l3_flows[bucket] = Some(fk);
                }
                port = port
                    .checked_add(1)
                    .expect("exhausted u16 ports finding buckets");
            }

            // Open all 16 L4MuxTcp shards + 16 L3Hybrid shards + 1 H3 control stream = 33
            // concurrent uni-streams (> old 32 limit) without MAX_STREAMS deadlock.
            for (idx, flow) in l3_flows.iter().enumerate() {
                let mut l4_pkt = make_test_packet(
                    format!("l4mux-shard-{idx}").as_bytes(),
                    PacketType::L4MuxTcp,
                );
                l4_pkt.set_l4_mux_shard_key(Some(idx as u32));
                tx.send(l4_pkt).await.unwrap();

                let mut l3_pkt =
                    make_test_packet(format!("l3-shard-{idx}").as_bytes(), PacketType::Data);
                l3_pkt.set_flow_key(*flow);
                tx.send(l3_pkt).await.unwrap();
            }
            tx.flush().await.unwrap();

            let ack = rx.next().await.unwrap().unwrap();
            assert_eq!(ack.payload(), b"all-32-shards-ok");
            let _ = done_tx.send(());
            let received = server_task.await.unwrap();
            for idx in 0..HYBRID_TCP_SHARD_COUNT {
                assert!(received.contains(&format!("l4mux-shard-{idx}").into_bytes()));
                assert!(received.contains(&format!("l3-shard-{idx}").into_bytes()));
            }

            tx.close().await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cached_client_quic_crypto_returns_arc_ptr_eq_across_concurrent_calls() {
        let mut handles = Vec::with_capacity(8);
        for _ in 0..8 {
            handles.push(tokio::spawn(async { cached_client_quic_crypto().unwrap() }));
        }
        let mut configs = Vec::with_capacity(8);
        for h in handles {
            configs.push(h.await.unwrap());
        }
        let first = &configs[0];
        for cfg in &configs[1..] {
            assert!(
                Arc::ptr_eq(first, cfg),
                "cached_client_quic_crypto must return the exact same Arc across concurrent callers"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stream0_and_h3_control_use_priority_10_while_hybrid_shards_use_priority_0() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let sni = derive_auto_sni("prio10-mesh", None);
            let server_crypto = tls::build_server_quic_crypto(&sni, None, None).unwrap();
            let transport =
                build_hy2_transport_config(false, None, StealthMode::H3, QuicHy2Profile::JitterBbr);
            let server_cfg = build_server_config(server_crypto, transport.clone());
            let server_ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
            let server_addr = server_ep.local_addr().unwrap();

            let auth_secret = derive_auth_secret_key("prio10-mesh", "prio10-secret");
            let server_task = tokio::spawn(async move {
                let incoming = server_ep.accept().await.unwrap();
                let conn = incoming.await.unwrap();
                let (s_send0, _s_recv0, s_ctrl_send, _) =
                    tls::server_authenticate_connection(&conn, &auth_secret, 0)
                        .await
                        .unwrap();
                assert_eq!(s_send0.priority(), Ok(10));
                assert_eq!(s_ctrl_send.priority(), Ok(10));
                (server_ep, conn, s_send0, s_ctrl_send)
            });

            let client_crypto = cached_client_quic_crypto().unwrap();
            let client_cfg = build_client_config(client_crypto, transport);
            let mut client_ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
            client_ep.set_default_client_config(client_cfg);
            let c_conn = client_ep.connect(server_addr, &sni).unwrap().await.unwrap();

            let (mut c_send0, mut c_recv0) = c_conn.open_bi().await.unwrap();
            let _ = c_send0.set_priority(10);
            let (c_ctrl_send, _) =
                client_authenticate_stream0(&c_conn, &mut c_send0, &mut c_recv0, &auth_secret, 0)
                    .await
                    .unwrap();

            assert_eq!(c_send0.priority(), Ok(10));
            assert_eq!(c_ctrl_send.priority(), Ok(10));

            let shard = open_hybrid_shard(
                &c_conn,
                make_test_packet(b"shard-prio0", PacketType::L4MuxTcp),
                ET_L4MUX_STREAM_MAGIC,
            );
            let raw_shard_uni = c_conn.open_uni().await.unwrap();
            assert_eq!(raw_shard_uni.priority(), Ok(0));
            if let HybridShard::Opening { mut fut, .. } = shard {
                let shard_send = fut.as_mut().await.unwrap();
                assert_eq!(shard_send.priority(), Ok(0));
            } else {
                panic!("expected HybridShard::Opening");
            }

            let (_server_ep, _s_conn, _s_send0, _s_ctrl_send) = server_task.await.unwrap();
            c_conn.close(0u32.into(), b"done");
            client_ep.close(0u32.into(), b"done");
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dynamic_hy2_handshake_respects_accept_peer_rx_mbps_opt_in_and_caps_at_min() {
        use brutal::snapshot_test_dynamic_hy2;

        let ctx = crate::common::global_ctx::tests::get_mock_global_ctx();
        let default_opts = QuicHy2Options::new("dyn-default", "dyn-secret");
        assert_eq!(default_opts.quic_accept_peer_rx_mbps, 0);
        let ctx_opts = QuicHy2Options::from_global_ctx(&ctx, SocketContext::default());
        assert_eq!(
            ctx_opts.quic_accept_peer_rx_mbps,
            ctx.get_flags().quic_accept_peer_rx_mbps
        );

        async fn run_case(
            net_name: &str,
            server_accept_mbps: u32,
            listen_query: &str,
            client_rx_mbps: u32,
        ) -> brutal::DynamicHy2Snapshot {
            let mut server_opts = QuicHy2Options::new(net_name, "dyn-shared-secret");
            server_opts.bind_device = false;
            server_opts.quic_tx_mbps = 0;
            server_opts.quic_accept_peer_rx_mbps = server_accept_mbps;
            let listen_url: url::Url = format!("quic-hy2://127.0.0.1:0{listen_query}")
                .parse()
                .unwrap();
            let mut listener = QuicHy2TunnelListener::new(listen_url, server_opts);
            listener.listen().await.unwrap();
            let dial_url = listener.local_url();

            let server_task = tokio::spawn(async move {
                let server_tunnel = listener.accept().await.unwrap();
                let (mut rx, mut tx) = server_tunnel.split();
                let pkt = rx.next().await.unwrap().unwrap();
                tx.send(pkt).await.unwrap();
                tx.flush().await.unwrap();
                let _ = rx.next().await;
            });

            let mut client_opts = QuicHy2Options::new(net_name, "dyn-shared-secret");
            client_opts.bind_device = false;
            client_opts.quic_tx_mbps = 0;
            client_opts.quic_rx_mbps = client_rx_mbps;
            let connector = QuicHy2TunnelConnector::new(dial_url, client_opts);
            let client_tunnel = connector.connect_tunnel().await.unwrap();
            let (mut rx, mut tx) = client_tunnel.split();
            tx.send(make_test_packet(b"dyn-hy2-ping", PacketType::Data))
                .await
                .unwrap();
            let echoed = rx.next().await.unwrap().unwrap();
            assert_eq!(echoed.payload(), b"dyn-hy2-ping");
            tx.close().await.unwrap();
            server_task.await.unwrap();

            assert_eq!(
                snapshot_test_dynamic_hy2(net_name, false).upgraded,
                0,
                "client side without accept_peer_rx_mbps must stay Hy2Bbr"
            );
            snapshot_test_dynamic_hy2(net_name, true)
        }

        tokio::time::timeout(Duration::from_secs(15), async {
            // 1. accept_peer_rx_mbps == 0 stays Hy2Bbr even with peer quic_rx_mbps = 200.
            let snap_off = run_case("dyn-e2e-accept-0", 0, "", 200).await;
            assert_eq!(snap_off.instances, 0);
            assert_eq!(snap_off.upgraded, 0);

            // 2. accept_peer_rx_mbps = 500 activates DynamicHy2 capped at min(500, 200) = 200 Mbps.
            let snap_200 = run_case("dyn-e2e-accept-500-peer-200", 500, "", 200).await;
            assert_eq!(snap_200.instances, 1);
            assert_eq!(snap_200.upgraded, 1);
            assert_eq!(snap_200.effective_bps, vec![mbps_to_bytes_per_sec(200)]);

            // 3. URL ?accept_peer_rx_mbps=150 overrides option 500 -> capped at min(150, 200) = 150 Mbps.
            let snap_url = run_case(
                "dyn-e2e-accept-url-150",
                500,
                "?accept_peer_rx_mbps=150",
                200,
            )
            .await;
            assert_eq!(snap_url.instances, 1);
            assert_eq!(snap_url.upgraded, 1);
            assert_eq!(snap_url.effective_bps, vec![mbps_to_bytes_per_sec(150)]);

            // 4. accept_peer_rx_mbps = 500 caps an 800 Mbps peer down to 500 Mbps ceiling.
            let snap_cap = run_case("dyn-e2e-accept-500-peer-800", 500, "", 800).await;
            assert_eq!(snap_cap.instances, 1);
            assert_eq!(snap_cap.upgraded, 1);
            assert_eq!(snap_cap.effective_bps, vec![mbps_to_bytes_per_sec(500)]);
        })
        .await
        .unwrap();
    }
}
