use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use arc_swap::{ArcSwap, ArcSwapOption};
use crossbeam_utils::atomic::AtomicCell;
use dashmap::{DashMap, DashSet};
use parking_lot::{Mutex, RwLock};

use tokio::{select, sync::mpsc};

use tracing::Instrument;

use super::{
    peer_conn::{PeerConn, PeerConnId},
    peer_flow::FlowBindings,
};
use crate::peers::{
    PacketRecvChan,
    context::{ArcPeerContext, PeerEvent},
    util::shrink_dashmap,
};
use crate::{
    config::PeerId,
    connectivity::transport_priority::{
        SUPERSEDED_DIRECT_CONN_PRUNE_AGE, TransportPriority, is_conn_health_degraded_for_scheme,
        is_conn_loss_degraded_for_scheme,
    },
    foundation::small_map_shard_amount,
    foundation::time::Instant as TimeInstant,
    packet::{FlowKey, PacketType, ZCPacket},
    peers::{PeerConnectionOrigin, error::Error},
    proto::{core_peer::peer::PeerConnInfo, peer_rpc::PeerIdentityType},
    tunnel::encrypt::Encryptor,
};
use tokio_util::task::AbortOnDropHandle;

type ArcPeerConn = Arc<PeerConn>;
type ConnMap = Arc<DashMap<PeerConnId, ArcPeerConn>>;

#[derive(Debug, Clone)]
struct CachedTransportPriority {
    priority_spec: String,
    default_protocol: String,
    priority: Arc<TransportPriority>,
}

fn resolve_cached_priority_entry(flags: &easytier_proto::common::Flags) -> CachedTransportPriority {
    let parsed = TransportPriority::parse_or_default(&flags.transport_priority)
        .with_compatibility_default_protocol(&flags.default_protocol);
    CachedTransportPriority {
        priority_spec: flags.transport_priority.clone(),
        default_protocol: flags.default_protocol.clone(),
        priority: Arc::new(parsed),
    }
}

fn load_cached_priority(
    cache: &ArcSwap<CachedTransportPriority>,
    context: &ArcPeerContext,
) -> Arc<TransportPriority> {
    let flags = context.flags();
    let guard = cache.load();
    if guard.priority_spec == flags.transport_priority
        && guard.default_protocol == flags.default_protocol
    {
        return guard.priority.clone();
    }
    cache.rcu(|current| {
        let latest = context.flags();
        if current.priority_spec == latest.transport_priority
            && current.default_protocol == latest.default_protocol
        {
            current.clone()
        } else {
            Arc::new(resolve_cached_priority_entry(&latest))
        }
    });
    cache.load().priority.clone()
}

fn is_conn_degraded(conn: &PeerConn, min_positive_latency_us: u64) -> bool {
    is_conn_health_degraded_for_scheme(
        conn.tunnel_scheme(),
        conn.get_stats().latency_us,
        min_positive_latency_us,
        conn.loss_rate_percent(),
        conn.consecutive_ping_losses(),
    )
}

fn is_ready_for_priority_failback(conn: &PeerConn, min_positive_latency_us: u64) -> bool {
    let latency_us = conn.get_stats().latency_us;
    if conn.is_closed() || latency_us == 0 || is_conn_degraded(conn, min_positive_latency_us) {
        return false;
    }
    conn.consecutive_pongs() >= 2
}

fn conn_selection_key(
    conn: &PeerConn,
    priority: &TransportPriority,
    min_positive_latency_us: u64,
) -> (u8, usize, u64) {
    let latency = conn.get_stats().latency_us;
    priority.conn_selection_key_with_health(
        conn.tunnel_scheme(),
        latency,
        conn.is_hole_punched(),
        min_positive_latency_us,
        conn.loss_rate_percent(),
        conn.consecutive_ping_losses(),
    )
}

fn min_measured_latency_us(conns: &ConnMap) -> u64 {
    conns
        .iter()
        .filter(|entry| !entry.value().is_closed())
        .map(|entry| entry.value().get_stats().latency_us)
        .filter(|latency| *latency > 0)
        .min()
        .unwrap_or(0)
}

pub(crate) fn collect_superseded_direct_conns(
    conns: &ConnMap,
    priority: &TransportPriority,
    now: TimeInstant,
) -> Vec<PeerConnId> {
    if priority.ordered_ranks().is_empty() || conns.len() <= 1 {
        return Vec::new();
    }

    let min_latency_us = min_measured_latency_us(conns);
    let best_mature_rank = conns
        .iter()
        .filter_map(|entry| {
            let conn = entry.value();
            if conn.is_closed() || conn.is_hole_punched() || conn.is_attached() {
                return None;
            }
            let rank = priority.effective_rank(conn.tunnel_scheme());
            if rank == usize::MAX {
                return None;
            }
            let mature = now.saturating_duration_since(conn.established_at())
                >= SUPERSEDED_DIRECT_CONN_PRUNE_AGE;
            let degraded = is_conn_degraded(conn, min_latency_us);
            (mature && !degraded).then_some(rank)
        })
        .min();

    let Some(best_rank) = best_mature_rank else {
        return Vec::new();
    };

    conns
        .iter()
        .filter_map(|entry| {
            let conn = entry.value();
            if conn.is_closed() || conn.origin() != PeerConnectionOrigin::Direct {
                return None;
            }
            let rank = priority.effective_rank(conn.tunnel_scheme());
            (rank > best_rank).then_some(conn.get_conn_id())
        })
        .collect()
}

fn hdr_is_l4_mux_tcp_data(packet: &ZCPacket) -> bool {
    packet.peer_manager_header().is_some_and(|hdr| {
        hdr.packet_type == PacketType::L4MuxTcp as u8
            && !hdr.is_encrypted()
            && packet.payload().get(1).copied() == Some(0x03)
    })
}

fn can_skip_inner_aead_on_conn(msg: &ZCPacket, conn: &PeerConn) -> bool {
    if !conn.is_transport_authenticated_aead() {
        return false;
    }
    let my_peer_id = conn.get_my_peer_id();
    let dst_peer_id = conn.get_peer_id();
    msg.all_packets(|pkt| {
        pkt.peer_manager_header().is_some_and(|hdr| {
            (hdr.packet_type == PacketType::Data as u8
                || hdr.packet_type == PacketType::L4MuxTcp as u8
                || hdr.packet_type == PacketType::L4MuxUdp as u8)
                && !hdr.is_encrypted()
                && hdr.from_peer_id.get() != 0
                && hdr.from_peer_id.get() == my_peer_id
                && hdr.to_peer_id.get() == dst_peer_id
                && hdr.forward_counter <= 1
        })
    })
}

pub struct Peer {
    pub peer_node_id: PeerId,
    conns: ConnMap,
    context: ArcPeerContext,

    packet_recv_chan: PacketRecvChan,

    close_event_sender: mpsc::Sender<PeerConnId>,
    #[allow(dead_code)]
    close_event_listener: AbortOnDropHandle<()>,

    shutdown_notifier: Arc<tokio::sync::Notify>,

    default_conn: Arc<ArcSwapOption<PeerConn>>,
    default_conn_update_lock: Arc<Mutex<()>>,
    flow_bindings: Mutex<FlowBindings>,
    data_active: Arc<AtomicBool>,
    peer_identity_type: Arc<AtomicCell<Option<PeerIdentityType>>>,
    peer_public_key: Arc<RwLock<Option<Vec<u8>>>>,
    cached_priority: Arc<ArcSwap<CachedTransportPriority>>,
    #[allow(dead_code)]
    default_conn_clear_task: AbortOnDropHandle<()>,
}

impl Peer {
    pub(crate) fn new(
        peer_node_id: PeerId,
        packet_recv_chan: PacketRecvChan,
        context: ArcPeerContext,
    ) -> Self {
        let conns: ConnMap = Arc::new(DashMap::with_shard_amount(small_map_shard_amount()));
        let (close_event_sender, mut close_event_receiver) = mpsc::channel(10);
        let shutdown_notifier = Arc::new(tokio::sync::Notify::new());
        let peer_identity_type = Arc::new(AtomicCell::new(None));
        let peer_identity_type_copy = peer_identity_type.clone();
        let peer_public_key = Arc::new(RwLock::new(None));
        let peer_public_key_copy = peer_public_key.clone();
        let cached_priority = Arc::new(ArcSwap::from_pointee(resolve_cached_priority_entry(
            &context.flags(),
        )));
        let cached_priority_for_clear = cached_priority.clone();
        let default_conn = Arc::new(ArcSwapOption::empty());
        let default_conn_update_lock = Arc::new(Mutex::new(()));
        let data_active = Arc::new(AtomicBool::new(false));
        let flow_bindings = Mutex::new(FlowBindings::default());

        let conns_copy = conns.clone();
        let shutdown_notifier_copy = shutdown_notifier.clone();
        let context_copy = context.clone();
        let default_conn_copy = default_conn.clone();
        let default_conn_update_lock_copy = default_conn_update_lock.clone();
        let close_event_listener = AbortOnDropHandle::new(tokio::spawn(
            async move {
                loop {
                    select! {
                        ret = close_event_receiver.recv() => {
                            if ret.is_none() {
                                break;
                            }
                            let ret = ret.unwrap();
                            tracing::warn!(
                                ?peer_node_id,
                                ?ret,
                                "notified that peer conn is closed",
                            );

                            let removed_conn = {
                                let _update_guard = default_conn_update_lock_copy.lock();
                                let removed_conn = conns_copy.remove(&ret);
                                if let Some((_, conn)) = removed_conn.as_ref() {
                                    let cached_conn = default_conn_copy.load();
                                    if cached_conn
                                        .as_ref()
                                        .is_some_and(|cached| Arc::ptr_eq(cached, conn))
                                    {
                                        default_conn_copy.store(None);
                                    }
                                }
                                removed_conn
                            };

                            if let Some((_, conn)) = removed_conn {
                                context_copy.issue_event(PeerEvent::PeerConnRemoved(
                                    conn.get_conn_info(),
                                ));
                                shrink_dashmap(&conns_copy, Some(4));
                                if conns_copy.is_empty() {
                                    peer_identity_type_copy.store(None);
                                    *peer_public_key_copy.write() = None;
                                }
                            }
                        }

                        _ = shutdown_notifier_copy.notified() => {
                            close_event_receiver.close();
                            tracing::warn!(?peer_node_id, "peer close event listener notified");
                        }
                    }
                }
                tracing::info!("peer {} close event listener exit", peer_node_id);
            }
            .instrument(tracing::info_span!(
                "peer_close_event_listener",
                ?peer_node_id,
            )),
        ));

        let conns_copy = conns.clone();
        let default_conn_copy = default_conn.clone();
        let data_active_copy = data_active.clone();
        let context_for_clear = context.clone();
        let close_event_sender_for_clear = close_event_sender.clone();
        let default_conn_clear_task = AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                crate::foundation::time::sleep(Duration::from_secs(5)).await;
                if conns_copy.len() > 1 {
                    default_conn_copy.store(None);
                    let priority =
                        load_cached_priority(&cached_priority_for_clear, &context_for_clear);
                    for conn_id in
                        collect_superseded_direct_conns(&conns_copy, &priority, TimeInstant::now())
                    {
                        let _ = close_event_sender_for_clear.try_send(conn_id);
                    }
                }
                let active = data_active_copy.swap(false, Ordering::Relaxed);
                let multi = conns_copy.len() > 1;
                for conn in conns_copy.iter() {
                    let needs_recovery_probe = multi
                        && (active
                            || conn.loss_rate_percent() > 0
                            || conn.consecutive_ping_losses() > 0
                            || conn.consecutive_pongs() < 2);
                    conn.fast_ping
                        .store(needs_recovery_probe, Ordering::Relaxed);
                }
            }
        }));

        Peer {
            peer_node_id,
            conns,
            packet_recv_chan,
            context,

            close_event_sender,
            close_event_listener,

            shutdown_notifier,
            default_conn,
            default_conn_update_lock,
            flow_bindings,
            data_active,
            peer_identity_type,
            peer_public_key,
            cached_priority,
            default_conn_clear_task,
        }
    }

    pub async fn add_peer_conn(&self, mut conn: PeerConn) -> Result<(), Error> {
        let conn_identity_type = conn.get_peer_identity_type();
        let peer_identity_type = self.peer_identity_type.load();
        if let Some(peer_identity_type) = peer_identity_type {
            if peer_identity_type != conn_identity_type {
                return Err(Error::SecretKeyError(format!(
                    "peer identity type mismatch. peer: {:?}, conn: {:?}",
                    peer_identity_type, conn_identity_type
                )));
            }
        } else {
            self.peer_identity_type.store(Some(conn_identity_type));
        }

        let close_notifier = conn.get_close_notifier();
        let conn_info = conn.get_conn_info();
        let conn_pubkey = conn_info.noise_remote_static_pubkey.clone();
        {
            let mut peer_pubkey = self.peer_public_key.write();
            if let Some(existing_pubkey) = peer_pubkey.as_ref() {
                if existing_pubkey != &conn_pubkey {
                    return Err(Error::SecretKeyError(format!(
                        "peer public key mismatch. peer_id: {}, existing_len: {}, new_len: {}",
                        self.peer_node_id,
                        existing_pubkey.len(),
                        conn_pubkey.len()
                    )));
                }
            } else {
                *peer_pubkey = Some(conn_pubkey);
            }
        }

        conn.start_recv_loop(self.packet_recv_chan.clone()).await;
        conn.start_pingpong();
        {
            let _update_guard = self.default_conn_update_lock.lock();
            self.conns.insert(conn.get_conn_id(), Arc::new(conn));
            if self.conns.len() > 1 {
                self.default_conn.store(None);
                for entry in self.conns.iter() {
                    entry.value().fast_ping.store(true, Ordering::Relaxed);
                }
            }
        }

        let close_event_sender = self.close_event_sender.clone();
        tokio::spawn(async move {
            let conn_id = close_notifier.get_conn_id();
            if let Some(mut waiter) = close_notifier.get_waiter().await {
                let _ = waiter.recv().await;
            }
            if let Err(e) = close_event_sender.send(conn_id).await {
                tracing::warn!(?conn_id, "failed to send close event: {}", e);
            }
        });

        self.context
            .issue_event(PeerEvent::PeerConnAdded(conn_info));
        Ok(())
    }

    fn has_higher_priority_failback_conn(
        &self,
        priority: &TransportPriority,
        bound_rank: usize,
        min_positive_latency_us: u64,
        require_reliable: bool,
    ) -> bool {
        if bound_rank == 0 || priority.ordered_ranks().is_empty() || self.conns.len() <= 1 {
            return false;
        }
        self.conns.iter().any(|entry| {
            let candidate = entry.value();
            (!require_reliable || candidate.is_reliable_scheme())
                && priority.effective_rank(candidate.tunnel_scheme()) < bound_rank
                && is_ready_for_priority_failback(candidate, min_positive_latency_us)
        })
    }

    fn select_conn(&self) -> Option<ArcPeerConn> {
        let _update_guard = self.default_conn_update_lock.lock();
        let priority = load_cached_priority(&self.cached_priority, &self.context);
        let min_latency_us = if priority.ordered_ranks().is_empty() {
            0
        } else {
            min_measured_latency_us(&self.conns)
        };

        if let Some(conn) = self.default_conn.load_full()
            && !conn.is_closed()
            && (self.conns.len() <= 1
                || priority.ordered_ranks().is_empty()
                || (!is_conn_degraded(&conn, min_latency_us)
                    && !self.has_higher_priority_failback_conn(
                        &priority,
                        priority.effective_rank(conn.tunnel_scheme()),
                        min_latency_us,
                        false,
                    )))
        {
            return Some(conn);
        }

        // Unmeasured paths are usable for startup/recovery, but cannot outrank a
        // measured path merely because their RTT is still zero.
        let selected = self
            .conns
            .iter()
            .filter(|conn| !conn.is_closed())
            .min_by_key(|conn| conn_selection_key(conn.value(), &priority, min_latency_us))
            .map(|conn| conn.value().clone());

        if let Some(conn) = selected.as_ref() {
            self.default_conn.store(Some(conn.clone()));
        }
        selected
    }

    fn select_reliable_conn(&self) -> Option<ArcPeerConn> {
        let _update_guard = self.default_conn_update_lock.lock();
        let priority = load_cached_priority(&self.cached_priority, &self.context);
        let min_latency_us = if priority.ordered_ranks().is_empty() {
            0
        } else {
            min_measured_latency_us(&self.conns)
        };

        if let Some(conn) = self.default_conn.load_full()
            && !conn.is_closed()
            && conn.is_reliable_scheme()
            && (self.conns.len() <= 1
                || priority.ordered_ranks().is_empty()
                || (!is_conn_degraded(&conn, min_latency_us)
                    && !self.has_higher_priority_failback_conn(
                        &priority,
                        priority.effective_rank(conn.tunnel_scheme()),
                        min_latency_us,
                        true,
                    )))
        {
            return Some(conn);
        }

        self.conns
            .iter()
            .filter(|conn| !conn.is_closed() && conn.is_reliable_scheme())
            .min_by_key(|conn| conn_selection_key(conn.value(), &priority, min_latency_us))
            .map(|conn| conn.value().clone())
    }

    fn select_flow_conn(&self, key: FlowKey) -> Option<ArcPeerConn> {
        let now = Instant::now();
        let bucket = {
            let mut flows = self.flow_bindings.lock();
            let bucket = flows.bucket(key);
            if let Some(binding) = flows.buckets.get_mut(&bucket)
                && binding.last_active.elapsed() < FlowBindings::IDLE_TIMEOUT
            {
                let bound = self
                    .conns
                    .get(&binding.conn_id)
                    .map(|conn| conn.value().clone());
                if let Some(conn) = bound.filter(|conn| !conn.is_closed()) {
                    // Preserve active 5-tuple flow affinity on equal-rank multipath links to avoid
                    // packet reordering, while immediately migrating off genuinely broken tunnels
                    // AND promptly failing back (`fallover`) whenever a higher-priority transport
                    // (`quic-hy2` over `tls-stealth` / `tcp`) recovers healthy pongs.
                    let multi_conn = self.conns.len() > 1;
                    let degraded = multi_conn
                        && is_conn_loss_degraded_for_scheme(
                            conn.tunnel_scheme(),
                            conn.loss_rate_percent(),
                            conn.consecutive_ping_losses(),
                        );
                    let should_failback = multi_conn && !degraded && {
                        let priority = load_cached_priority(&self.cached_priority, &self.context);
                        let bound_rank = priority.effective_rank(conn.tunnel_scheme());
                        bound_rank > 0
                            && self.has_higher_priority_failback_conn(
                                &priority,
                                bound_rank,
                                min_measured_latency_us(&self.conns),
                                false,
                            )
                    };
                    if !degraded && !should_failback {
                        binding.last_active = now;
                        return Some(conn);
                    }
                }
            }
            bucket
        };
        let conn = self.select_conn()?;
        // A collision joins the bucket's active binding rather than evicting an
        // existing flow, unless the previously bound connection closed or degraded.
        self.flow_bindings
            .lock()
            .bind(bucket, conn.get_conn_id(), Instant::now());
        Some(conn)
    }

    pub async fn send_msg(&self, msg: ZCPacket) -> Result<(), Error> {
        match self.try_send_msg(msg).await? {
            None => Ok(()),
            Some(_) => Err(Error::PeerNoConnectionError(self.peer_node_id)),
        }
    }

    pub async fn send_msg_reliable(
        &self,
        msg: ZCPacket,
        wait_timeout: Duration,
    ) -> Result<(), Error> {
        match self
            .try_send_msg_with_options(msg, None, Some(wait_timeout))
            .await?
        {
            None => Ok(()),
            Some(_) => Err(Error::PeerNoConnectionError(self.peer_node_id)),
        }
    }

    /// Returns the unsent packet only when no usable connection can be selected.
    pub(crate) async fn try_send_msg(&self, msg: ZCPacket) -> Result<Option<ZCPacket>, Error> {
        self.try_send_msg_with_encryptor(msg, None).await
    }

    /// Selects the concrete outbound `PeerConn` first, and only skips inner AEAD
    /// when the actually chosen connection is mutually TLS-authenticated (`quic-hy2`
    /// with `et-tls-auth-v1`) and `msg` is a 1-hop direct `Data` / `L4Mux` packet.
    pub(crate) async fn try_send_msg_with_encryptor(
        &self,
        msg: ZCPacket,
        deferred_encryptor: Option<&dyn Encryptor>,
    ) -> Result<Option<ZCPacket>, Error> {
        self.try_send_msg_with_options(msg, deferred_encryptor, None)
            .await
    }

    fn prepare_conn_and_encrypt(
        &self,
        mut msg: ZCPacket,
        deferred_encryptor: Option<&dyn Encryptor>,
    ) -> Result<Result<(ArcPeerConn, ZCPacket), ZCPacket>, Error> {
        if crate::peers::traffic_metrics::data_packet_payload_len(&msg).is_some() {
            self.data_active.store(true, Ordering::Relaxed);
        }
        let require_reliable = msg
            .peer_manager_header()
            .is_some_and(|hdr| hdr.packet_type == PacketType::L4MuxTcp as u8);
        let selected_conn = if require_reliable {
            if let Some(key) = msg.flow_key() {
                self.select_flow_conn(key)
                    .filter(|conn| conn.is_reliable_scheme())
                    .or_else(|| self.select_reliable_conn())
            } else {
                self.select_reliable_conn()
            }
        } else if let Some(key) = msg.flow_key() {
            self.select_flow_conn(key)
        } else {
            let cached = self
                .default_conn
                .load_full()
                .filter(|conn| !conn.is_closed() && self.conns.len() <= 1);
            cached.or_else(|| self.select_conn())
        };
        let Some(conn) = selected_conn else {
            return Ok(Err(msg));
        };
        msg.for_each_packet_mut(crate::peers::peer_manager::capture_pre_encrypt_aqm_metadata);
        if let Some(encryptor) = deferred_encryptor
            && !can_skip_inner_aead_on_conn(&msg, &conn)
        {
            msg.try_for_each_packet_mut(|packet| {
                if packet
                    .peer_manager_header()
                    .is_some_and(|hdr| !hdr.is_encrypted())
                {
                    if hdr_is_l4_mux_tcp_data(packet) {
                        packet.set_l4_mux_is_data(true);
                    }
                    encryptor.encrypt(packet)
                } else {
                    Ok(())
                }
            })
            .map_err(|error| anyhow::anyhow!("encrypt failed: {error}"))?;
        }
        Ok(Ok((conn, msg)))
    }

    pub(crate) async fn try_send_msg_with_options(
        &self,
        msg: ZCPacket,
        deferred_encryptor: Option<&dyn Encryptor>,
        reliable_wait_timeout: Option<Duration>,
    ) -> Result<Option<ZCPacket>, Error> {
        let (conn, msg) = match self.prepare_conn_and_encrypt(msg, deferred_encryptor)? {
            Ok(prepared) => prepared,
            Err(unsent) => return Ok(Some(unsent)),
        };
        if let Some(wait_timeout) = reliable_wait_timeout {
            conn.send_msg_reliable(msg, wait_timeout).await?;
        } else {
            conn.send_msg(msg).await?;
        }
        Ok(None)
    }

    pub(crate) fn try_send_msg_nonblocking_with_encryptor(
        &self,
        msg: ZCPacket,
        deferred_encryptor: Option<&dyn Encryptor>,
    ) -> Result<Option<ZCPacket>, Error> {
        let (conn, msg) = match self.prepare_conn_and_encrypt(msg, deferred_encryptor)? {
            Ok(prepared) => prepared,
            Err(unsent) => return Ok(Some(unsent)),
        };
        conn.try_send_msg(msg)?;
        Ok(None)
    }

    fn prepare_specific_conn_and_encrypt(
        &self,
        conn_id: PeerConnId,
        mut msg: ZCPacket,
        deferred_encryptor: Option<&dyn Encryptor>,
    ) -> Result<Option<(ArcPeerConn, ZCPacket)>, Error> {
        if crate::peers::traffic_metrics::data_packet_payload_len(&msg).is_some() {
            self.data_active.store(true, Ordering::Relaxed);
        }
        let Some(conn) = self
            .conns
            .get(&conn_id)
            .map(|entry| entry.value().clone())
            .filter(|conn| !conn.is_closed())
        else {
            return Ok(None);
        };
        msg.for_each_packet_mut(crate::peers::peer_manager::capture_pre_encrypt_aqm_metadata);
        if let Some(encryptor) = deferred_encryptor
            && !can_skip_inner_aead_on_conn(&msg, &conn)
        {
            msg.try_for_each_packet_mut(|packet| {
                if packet
                    .peer_manager_header()
                    .is_some_and(|hdr| !hdr.is_encrypted())
                {
                    if hdr_is_l4_mux_tcp_data(packet) {
                        packet.set_l4_mux_is_data(true);
                    }
                    encryptor.encrypt(packet)
                } else {
                    Ok(())
                }
            })
            .map_err(|error| anyhow::anyhow!("encrypt failed: {error}"))?;
        }
        Ok(Some((conn, msg)))
    }

    pub(crate) async fn try_send_msg_on_conn(
        &self,
        conn_id: PeerConnId,
        msg: ZCPacket,
        deferred_encryptor: Option<&dyn Encryptor>,
        reliable_wait_timeout: Option<Duration>,
    ) -> Result<(), Error> {
        let Some((conn, msg)) =
            self.prepare_specific_conn_and_encrypt(conn_id, msg, deferred_encryptor)?
        else {
            return Err(Error::PeerNoConnectionError(self.peer_node_id));
        };
        if let Some(wait_timeout) = reliable_wait_timeout {
            conn.send_msg_reliable(msg, wait_timeout).await
        } else {
            conn.send_msg(msg).await
        }
    }

    pub(crate) fn try_send_msg_nonblocking_on_conn(
        &self,
        conn_id: PeerConnId,
        msg: ZCPacket,
        deferred_encryptor: Option<&dyn Encryptor>,
    ) -> Result<(), Error> {
        let Some((conn, msg)) =
            self.prepare_specific_conn_and_encrypt(conn_id, msg, deferred_encryptor)?
        else {
            return Err(Error::PeerNoConnectionError(self.peer_node_id));
        };
        conn.try_send_msg(msg)
    }

    pub(crate) fn has_open_conn(&self, conn_id: PeerConnId) -> bool {
        self.conns
            .get(&conn_id)
            .is_some_and(|entry| !entry.value().is_closed())
    }

    pub(crate) fn verify_tun_origin_ingress_conn(&self, conn_id: PeerConnId) -> bool {
        self.conns.get(&conn_id).is_some_and(|entry| {
            let conn = entry.value();
            // Responder-side gate checks that the ingress PeerConn is an open, eligible
            // direct transport. The `et-l4-mux-tun-v1` feature advertises responder kernel
            // reverse-TUN-NAT capability, so asymmetric `--use-smoltcp` initiators do not
            // advertise it yet are still authorized to open `tun_origin` flows toward a
            // kernel-TUN responder.
            !conn.is_closed()
                && matches!(conn.tunnel_scheme(), "quic-hy2" | "tls-stealth")
                && !conn.is_hybrid_stream_conn()
        })
    }

    pub(crate) fn active_tun_l4_mux_eligibility(&self) -> Option<PeerConnId> {
        let conn = self.select_conn()?;
        if conn.is_closed()
            || !conn.remote_supports_l4_mux_tun()
            || !matches!(conn.tunnel_scheme(), "quic-hy2" | "tls-stealth")
            || conn.is_hybrid_stream_conn()
        {
            return None;
        }
        let rtt_us = conn.get_stats().latency_us;
        let wan_or_lossy = rtt_us >= 20_000
            || (rtt_us > 0 && conn.loss_rate_percent() >= 5 && conn.consecutive_ping_losses() >= 1);
        wan_or_lossy.then_some(conn.get_conn_id())
    }

    pub(crate) fn best_direct_priority_rank(&self, priority: &TransportPriority) -> usize {
        if priority.ordered_ranks().is_empty() {
            return 0;
        }
        let min_latency_us = min_measured_latency_us(&self.conns);
        self.conns
            .iter()
            .filter_map(|entry| {
                let conn = entry.value();
                if conn.is_closed() || conn.is_hole_punched() {
                    return None;
                }
                if is_conn_degraded(conn, min_latency_us) {
                    return None;
                }
                Some(priority.effective_rank(conn.tunnel_scheme()))
            })
            .min()
            .unwrap_or(usize::MAX)
    }

    pub(crate) fn needs_priority_upgrade(&self, priority: &TransportPriority) -> bool {
        if priority.ordered_ranks().is_empty() || !self.has_directly_connected_conn() {
            return false;
        }
        let has_open_rank_zero_direct_conn = self.conns.iter().any(|entry| {
            let conn = entry.value();
            !conn.is_closed()
                && !conn.is_hole_punched()
                && priority.effective_rank(conn.tunnel_scheme()) == 0
        });
        !has_open_rank_zero_direct_conn && self.best_direct_priority_rank(priority) > 0
    }

    pub async fn close_peer_conn(&self, conn_id: &PeerConnId) -> Result<(), Error> {
        let has_key = self.conns.contains_key(conn_id);
        if !has_key {
            return Err(Error::NotFound);
        }
        self.close_event_sender.send(*conn_id).await.unwrap();
        Ok(())
    }

    pub async fn list_peer_conns(&self) -> Vec<PeerConnInfo> {
        let mut conns = vec![];
        for conn in self.conns.iter() {
            // do not lock here, otherwise it will cause dashmap deadlock
            conns.push(conn.clone());
        }

        let mut ret = Vec::new();
        for conn in conns {
            let info = conn.get_conn_info();
            if !info.is_closed {
                ret.push(info);
            } else {
                let conn_id = info.conn_id.parse().unwrap();
                let _ = self.close_peer_conn(&conn_id).await;
            }
        }
        ret
    }

    pub fn has_live_conns(&self) -> bool {
        if self
            .default_conn
            .load()
            .as_ref()
            .is_some_and(|conn| !conn.is_closed())
        {
            return true;
        }
        self.conns.iter().any(|entry| !entry.value().is_closed())
    }

    pub fn has_directly_connected_conn(&self) -> bool {
        self.conns
            .iter()
            .any(|entry| !entry.value().is_closed() && !entry.value().is_hole_punched())
    }

    pub fn has_reliable_direct_conn(&self) -> bool {
        self.conns.iter().any(|entry| {
            let conn = entry.value();
            !conn.is_closed() && conn.is_reliable_scheme()
        })
    }

    pub(crate) fn has_direct_attached_conn(&self) -> bool {
        self.conns.iter().any(|entry| {
            let conn = entry.value();
            !conn.is_closed() && !conn.is_hole_punched() && conn.is_attached()
        })
    }

    pub fn get_directly_connections(&self) -> DashSet<uuid::Uuid> {
        self.conns
            .iter()
            .filter(|entry| !(entry.value()).is_hole_punched())
            .map(|entry| (entry.value()).get_conn_id())
            .collect()
    }

    pub fn get_default_conn_id(&self) -> PeerConnId {
        self.default_conn
            .load()
            .as_ref()
            .map(|conn| conn.get_conn_id())
            .unwrap_or_default()
    }

    pub fn get_peer_identity_type(&self) -> Option<PeerIdentityType> {
        self.peer_identity_type.load()
    }

    pub fn get_peer_public_key(&self) -> Option<Vec<u8>> {
        self.peer_public_key.read().clone()
    }
}

// pritn on drop
impl Drop for Peer {
    fn drop(&mut self) {
        self.conns.retain(|_, conn| {
            self.context
                .issue_event(PeerEvent::PeerConnRemoved(conn.get_conn_info()));
            false
        });
        self.shutdown_notifier.notify_one();
        tracing::info!("peer {} drop", self.peer_node_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        packet::PacketType,
        peers::{
            PeerConnectionOrigin, conn::peer_session::PeerSessionStore, create_packet_recv_chan,
            recv_packet_envelope_from_chan, test_support::NoopPeerContext,
        },
        tunnel::ring::create_ring_tunnel_pair,
    };

    fn flow(port: u16) -> FlowKey {
        FlowKey {
            src: ([10, 0, 0, 1], port).into(),
            dst: ([10, 0, 0, 2], 5000).into(),
            protocol: 17,
        }
    }

    async fn add_connection(
        peer: &Peer,
        recv: PacketRecvChan,
        rtt: Option<u32>,
    ) -> (PeerConnId, PeerConn) {
        let (left, right) = create_ring_tunnel_pair();
        let sessions = Arc::new(PeerSessionStore::new());
        let context = Arc::new(NoopPeerContext::default());
        let mut client = PeerConn::new(1, context.clone(), left, sessions.clone());
        let mut server = PeerConn::new(2, context, right, sessions);
        let (left, right) = tokio::join!(
            client.do_handshake_as_client(),
            server.do_handshake_as_server_ext(|_, _| Ok(())),
        );
        left.unwrap();
        right.unwrap();
        server.start_recv_loop(recv).await;
        if let Some(rtt) = rtt {
            client.record_latency_for_test(rtt);
        }
        let id = client.get_conn_id();
        peer.add_peer_conn(client).await.unwrap();
        (id, server)
    }

    fn new_peer() -> Peer {
        let (sender, _receiver) = create_packet_recv_chan();
        Peer::new(2, sender, Arc::new(NoopPeerContext::default()))
    }

    #[tokio::test]
    async fn cached_live_connection_does_not_scan_connection_map() {
        let peer = Arc::new(new_peer());
        assert!(!peer.has_live_conns());
        let (sender, _receiver) = create_packet_recv_chan();
        let (conn_id, _server) = add_connection(&peer, sender, Some(1_000)).await;
        assert!(peer.has_live_conns());
        peer.select_conn().unwrap();

        // Cached availability must not wait for the connection map's shard lock.
        let conn_guard = peer.conns.get_mut(&conn_id).unwrap();
        let check_peer = peer.clone();
        let check = tokio::task::spawn_blocking(move || check_peer.has_live_conns());
        let result = crate::foundation::time::timeout(Duration::from_secs(1), check).await;
        drop(conn_guard);
        assert!(result.unwrap().unwrap());
    }

    #[tokio::test]
    async fn send_failure_marks_connection_closed_without_waiting_for_ping() {
        let (left, right) = create_ring_tunnel_pair();
        let (stream, _sink) = right.split();
        drop(stream);
        let conn = PeerConn::new(
            1,
            Arc::new(NoopPeerContext::default()),
            left,
            Arc::new(PeerSessionStore::new()),
        );
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            loop {
                let mut packet = ZCPacket::new_with_payload(b"closed sink");
                packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
                if conn.send_msg(packet).await.is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(conn.is_closed());
    }

    async fn packet_skips_failed_connection_before_cache_cleanup(flow_key: Option<FlowKey>) {
        let peer = new_peer();
        let (sender, mut receiver) = create_packet_recv_chan();
        let (old, old_server) = add_connection(&peer, sender.clone(), Some(20_000)).await;
        let (_, new_server) = add_connection(&peer, sender, Some(1_000)).await;
        let old_conn = peer.conns.get(&old).unwrap().value().clone();
        peer.default_conn.store(Some(old_conn.clone()));
        if let Some(key) = flow_key {
            assert_eq!(peer.select_flow_conn(key).unwrap().get_conn_id(), old);
        }
        // Keep the stale cache entry so the result cannot depend on task ordering.
        peer.close_event_listener.abort();
        drop(old_server);
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            loop {
                let mut packet = ZCPacket::new_with_payload(b"closed sink");
                packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
                if old_conn.send_msg(packet).await.is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(old_conn.is_closed());
        assert!(peer.has_live_conns());
        assert_eq!(peer.get_default_conn_id(), old);

        let mut packet = ZCPacket::new_with_payload(b"packet after failure");
        packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        packet.set_flow_key(flow_key);
        peer.send_msg(packet).await.unwrap();
        let envelope = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap();
        let (packet, ingress) = envelope.into_parts();
        assert_eq!(packet.payload(), b"packet after failure");
        assert_eq!(
            ingress.peer_connection().unwrap().1,
            new_server.get_conn_id()
        );
    }

    #[tokio::test]
    async fn unkeyed_packet_skips_failed_connection_before_cache_cleanup() {
        packet_skips_failed_connection_before_cache_cleanup(None).await;
    }

    #[tokio::test]
    async fn active_flow_skips_failed_connection_before_cache_cleanup() {
        packet_skips_failed_connection_before_cache_cleanup(Some(flow(1234))).await;
    }

    #[tokio::test]
    async fn unmeasured_regular_connection_precedes_unverified_hole_punch() {
        let (tunnel, _remote) = create_ring_tunnel_pair();
        let regular = PeerConn::new(
            1,
            Arc::new(NoopPeerContext::default()),
            tunnel,
            Arc::new(PeerSessionStore::new()),
        );
        for origin in [
            PeerConnectionOrigin::TcpHolePunch,
            PeerConnectionOrigin::UdpHolePunch,
        ] {
            let (tunnel, _remote) = create_ring_tunnel_pair();
            let hole_punched = PeerConn::new_with_peer_id_hint_and_origin(
                1,
                Arc::new(NoopPeerContext::default()),
                tunnel,
                None,
                Arc::new(PeerSessionStore::new()),
                origin,
            );
            let default_priority = TransportPriority::default();
            assert!(
                conn_selection_key(&regular, &default_priority, 0)
                    < conn_selection_key(&hole_punched, &default_priority, 0)
            );
            hole_punched.record_latency_for_test(1_000);
            assert!(
                conn_selection_key(&hole_punched, &default_priority, 0)
                    < conn_selection_key(&regular, &default_priority, 0)
            );
        }
    }

    fn distinct_flow(peer: &Peer, existing: FlowKey) -> FlowKey {
        let flows = peer.flow_bindings.lock();
        (1..=u16::MAX)
            .map(flow)
            .find(|key| flows.bucket(*key) != flows.bucket(existing))
            .unwrap()
    }

    #[tokio::test]
    async fn active_flow_survives_new_connection_and_periodic_reselection() {
        let peer = new_peer();
        let (sender, mut receiver) = create_packet_recv_chan();
        let (old, old_server) = add_connection(&peer, sender.clone(), Some(20_000)).await;
        let key = flow(1234);
        assert_eq!(peer.select_flow_conn(key).unwrap().get_conn_id(), old);
        let (new, new_server) = add_connection(&peer, sender, Some(1_000)).await;
        // A slow but open connection must keep its existing flow.
        for _ in 0..15 {
            peer.conns
                .get(&old)
                .unwrap()
                .record_latency_for_test(500_000);
        }
        peer.default_conn.store(None);
        assert_eq!(peer.select_flow_conn(key).unwrap().get_conn_id(), old);
        let new_key = distinct_flow(&peer, key);
        assert_eq!(peer.select_flow_conn(new_key).unwrap().get_conn_id(), new);

        for (key, expected) in [
            (key, old_server.get_conn_id()),
            (new_key, new_server.get_conn_id()),
        ] {
            let mut packet = ZCPacket::new_with_payload(b"business data");
            packet.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
            packet.set_flow_key(Some(key));
            peer.send_msg(packet).await.unwrap();
            let envelope = crate::foundation::time::timeout(
                Duration::from_secs(1),
                recv_packet_envelope_from_chan(&mut receiver),
            )
            .await
            .unwrap()
            .unwrap();
            let (packet, ingress) = envelope.into_parts();
            assert_eq!(packet.payload(), b"business data");
            assert_eq!(ingress.peer_connection().unwrap().1, expected);
        }
    }

    #[tokio::test]
    async fn idle_flow_can_rebind_and_closed_connection_cannot_trap_active_flow() {
        let peer = new_peer();
        let (sender, _receiver) = create_packet_recv_chan();
        let (old, _old_server) = add_connection(&peer, sender.clone(), Some(20_000)).await;
        let key = flow(1234);
        assert_eq!(peer.select_flow_conn(key).unwrap().get_conn_id(), old);
        let (new, _new_server) = add_connection(&peer, sender, Some(1_000)).await;
        peer.default_conn.store(None);
        // Activity renews the idle timeout even across repeated intervals.
        for _ in 0..2 {
            {
                let mut flows = peer.flow_bindings.lock();
                let bucket = flows.bucket(key);
                flows.buckets.get_mut(&bucket).unwrap().last_active -=
                    FlowBindings::IDLE_TIMEOUT - Duration::from_secs(1);
            }
            assert_eq!(peer.select_flow_conn(key).unwrap().get_conn_id(), old);
        }
        {
            let mut flows = peer.flow_bindings.lock();
            let bucket = flows.bucket(key);
            flows.buckets.get_mut(&bucket).unwrap().last_active -= FlowBindings::IDLE_TIMEOUT;
        }
        assert_eq!(peer.select_flow_conn(key).unwrap().get_conn_id(), new);
        peer.close_peer_conn(&new).await.unwrap();
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            while peer.conns.contains_key(&new) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(peer.select_flow_conn(key).unwrap().get_conn_id(), old);
    }

    #[tokio::test]
    async fn bucket_collisions_and_capacity_never_evict_an_active_binding() {
        let peer = new_peer();
        let (sender, _receiver) = create_packet_recv_chan();
        let (old, _old_server) = add_connection(&peer, sender.clone(), Some(20_000)).await;
        for port in 1..=u16::MAX {
            assert_eq!(
                peer.select_flow_conn(flow(port)).unwrap().get_conn_id(),
                old
            );
        }
        assert!(peer.flow_bindings.lock().buckets.len() <= FlowBindings::BUCKETS);
        let (_new, _new_server) = add_connection(&peer, sender, Some(1_000)).await;
        peer.default_conn.store(None);
        for port in 1..=u16::MAX {
            assert_eq!(
                peer.select_flow_conn(flow(port)).unwrap().get_conn_id(),
                old
            );
        }
    }

    fn wrap_tunnel_with_scheme_url(
        tunnel: Box<dyn crate::tunnel::Tunnel>,
        scheme: &str,
        remote_url: &str,
    ) -> Box<dyn crate::tunnel::Tunnel> {
        let (reader, writer) = tunnel.split();
        Box::new(crate::tunnel::wrapper::TunnelWrapper::new(
            reader,
            writer,
            Some(crate::proto::common::TunnelInfo {
                tunnel_type: scheme.to_owned(),
                local_addr: None,
                remote_addr: Some(remote_url.parse::<url::Url>().unwrap().into()),
                resolved_remote_addr: None,
            }),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn add_typed_connection(
        peer: &Peer,
        client_ctx: Arc<NoopPeerContext>,
        server_ctx: Arc<NoopPeerContext>,
        recv: PacketRecvChan,
        scheme: &str,
        remote_url: &str,
        origin: PeerConnectionOrigin,
        rtt_us: u32,
    ) -> (PeerConnId, PeerConn) {
        let (left, right) = create_ring_tunnel_pair();
        let left = wrap_tunnel_with_scheme_url(left, scheme, remote_url);
        let right = wrap_tunnel_with_scheme_url(right, scheme, remote_url);
        let sessions = Arc::new(PeerSessionStore::new());
        let mut client = PeerConn::new_with_peer_id_hint_and_origin(
            1,
            client_ctx,
            left,
            None,
            sessions.clone(),
            origin,
        );
        let mut server = PeerConn::new_with_peer_id_hint_and_origin(
            2,
            server_ctx,
            right,
            None,
            sessions,
            PeerConnectionOrigin::Listener,
        );
        let (c_res, s_res) = tokio::join!(
            client.do_handshake_as_client(),
            server.do_handshake_as_server_ext(|_, _| Ok(())),
        );
        c_res.unwrap();
        s_res.unwrap();
        server.start_recv_loop(recv).await;
        client.record_latency_for_test(rtt_us);
        let id = client.get_conn_id();
        peer.add_peer_conn(client).await.unwrap();
        (id, server)
    }

    #[tokio::test]
    async fn transport_priority_hysteresis_and_superseded_direct_conn_pruning() {
        let flags = easytier_proto::common::Flags {
            transport_priority: "quic-hy2,tcp".to_owned(),
            ..Default::default()
        };
        let ctx = Arc::new(NoopPeerContext::default().with_flags(flags));
        let (sender, _receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), ctx.clone());

        let (tcp_direct_id, _tcp_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tcp",
            "tcp://203.0.113.9:11010",
            PeerConnectionOrigin::Direct,
            25_000,
        )
        .await;
        let (tcp_manual_id, _tcp_manual_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tcp",
            "tcp://203.0.113.9:11010",
            PeerConnectionOrigin::Manual,
            26_000,
        )
        .await;
        let (hy2_id, _hy2_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender,
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            90_000,
        )
        .await;

        // Hysteresis keeps quic-hy2 selected at 90ms vs 25ms TCP (threshold = max(75ms, 175ms) = 175ms).
        assert_eq!(peer.select_conn().unwrap().get_conn_id(), hy2_id);

        let priority = TransportPriority::parse("quic-hy2,tcp").unwrap();
        let hy2_established = peer.conns.get(&hy2_id).unwrap().established_at();

        // Not yet mature at 14s -> do not prune lower-priority direct TCP yet.
        assert!(
            collect_superseded_direct_conns(
                &peer.conns,
                &priority,
                hy2_established + Duration::from_secs(14),
            )
            .is_empty()
        );

        // Mature at 15s and healthy -> prunes superseded Direct TCP, but NEVER prunes Manual TCP.
        let pruned = collect_superseded_direct_conns(
            &peer.conns,
            &priority,
            hy2_established + SUPERSEDED_DIRECT_CONN_PRUNE_AGE,
        );
        assert_eq!(pruned, vec![tcp_direct_id]);
        assert!(!pruned.contains(&tcp_manual_id));

        // Severely degraded quic-hy2 (220ms > 175ms) fails over to TCP and stops pruning TCP.
        for _ in 0..20 {
            peer.conns
                .get(&hy2_id)
                .unwrap()
                .record_latency_for_test(220_000);
        }
        let selected_after_degrade = peer.select_conn().unwrap().get_conn_id();
        assert!(selected_after_degrade == tcp_direct_id || selected_after_degrade == tcp_manual_id);
        assert!(
            collect_superseded_direct_conns(
                &peer.conns,
                &priority,
                hy2_established + Duration::from_secs(30),
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn lossy_primary_stops_pruning_healthy_tls_stealth_backup_and_fails_over() {
        let flags = easytier_proto::common::Flags {
            transport_priority: "quic-hy2,tls-stealth".to_owned(),
            ..Default::default()
        };
        let ctx = Arc::new(NoopPeerContext::default().with_flags(flags));
        let (sender, _receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), ctx.clone());

        let (tls_id, _tls_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tls-stealth",
            "tls-stealth://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            40_000,
        )
        .await;
        let (hy2_id, _hy2_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender,
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            25_000,
        )
        .await;

        assert_eq!(peer.select_conn().unwrap().get_conn_id(), hy2_id);
        let priority = TransportPriority::parse("quic-hy2,tls-stealth").unwrap();
        let hy2_established = peer.conns.get(&hy2_id).unwrap().established_at();

        // Moderate UDP QoS loss (10%) keeps quic-hy2 primary; real UDP collapse (>= 70% loss)
        // or blackout (>= 4 consecutive missed pongs) stops pruning tls-stealth and fails over.
        peer.conns.get(&hy2_id).unwrap().record_loss_for_test(10, 0);
        assert_eq!(peer.select_conn().unwrap().get_conn_id(), hy2_id);

        peer.default_conn.store(None);
        peer.conns.get(&hy2_id).unwrap().record_loss_for_test(75, 0);
        assert_eq!(peer.select_conn().unwrap().get_conn_id(), tls_id);
        assert!(
            collect_superseded_direct_conns(
                &peer.conns,
                &priority,
                hy2_established + SUPERSEDED_DIRECT_CONN_PRUNE_AGE,
            )
            .is_empty()
        );

        // Consecutive ping losses >= 4 (even with low historical rate) also trigger failover
        // and stop pruning.
        peer.default_conn
            .store(Some(peer.conns.get(&hy2_id).unwrap().value().clone()));
        peer.conns.get(&hy2_id).unwrap().record_loss_for_test(0, 4);
        assert_eq!(peer.select_conn().unwrap().get_conn_id(), tls_id);
        assert!(
            collect_superseded_direct_conns(
                &peer.conns,
                &priority,
                hy2_established + SUPERSEDED_DIRECT_CONN_PRUNE_AGE,
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn active_five_tuple_flow_rebinds_off_degraded_primary_tunnel() {
        let flags = easytier_proto::common::Flags {
            transport_priority: "quic-hy2,tls-stealth".to_owned(),
            ..Default::default()
        };
        let identity = crate::config::NetworkIdentity::new(
            "default".to_owned(),
            "flow-failover-secret".to_owned(),
        );
        let ctx = Arc::new(NoopPeerContext::new(identity).with_flags(flags));
        let (sender, mut receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), ctx.clone());

        let (tls_id, tls_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tls-stealth",
            "tls-stealth://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            40_000,
        )
        .await;
        let (hy2_id, hy2_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender,
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            25_000,
        )
        .await;

        let flow_key = FlowKey {
            src: "10.144.0.1:52345".parse().unwrap(),
            dst: "10.144.0.2:443".parse().unwrap(),
            protocol: 6,
        };

        // 1. Healthy primary binds the 5-tuple flow bucket to quic-hy2.
        let mut pkt1 = ZCPacket::new_with_payload(b"flow-pkt-1");
        pkt1.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        pkt1.set_flow_key(Some(flow_key));
        peer.send_msg(pkt1).await.unwrap();
        let (_, ingress1) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert_eq!(
            ingress1.peer_connection().unwrap().1,
            hy2_server.get_conn_id()
        );
        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            hy2_id
        );

        // 2. When quic-hy2 suffers a real UDP blackout (consecutive ping losses >= 4) without closing,
        // the active 5-tuple flow immediately migrates and rebinds to healthy tls-stealth.
        peer.conns.get(&hy2_id).unwrap().record_loss_for_test(20, 4);
        assert!(!peer.conns.get(&hy2_id).unwrap().is_closed());

        let mut pkt2 = ZCPacket::new_with_payload(b"flow-pkt-2");
        pkt2.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        pkt2.set_flow_key(Some(flow_key));
        peer.send_msg(pkt2).await.unwrap();
        let (_, ingress2) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert_eq!(
            ingress2.peer_connection().unwrap().1,
            tls_server.get_conn_id(),
            "active 5-tuple flow must fail over off degraded quic-hy2 onto healthy tls-stealth"
        );
        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            tls_id
        );
    }

    #[tokio::test]
    async fn quic_hy2_outage_failback_keeps_quic_hy2_under_moderate_qos_loss() {
        let flags = easytier_proto::common::Flags {
            transport_priority: "quic-hy2,tls-stealth".to_owned(),
            ..Default::default()
        };
        let ctx = Arc::new(NoopPeerContext::default().with_flags(flags));
        let (sender, _receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), ctx.clone());

        let (_tls_id, _tls_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tls-stealth",
            "tls-stealth://203.0.113.9:11014",
            PeerConnectionOrigin::Manual,
            136_000,
        )
        .await;
        let (hy2_id, _hy2_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender,
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Manual,
            136_000,
        )
        .await;

        let flow_key = FlowKey {
            src: "10.144.0.14:52345".parse().unwrap(),
            dst: "10.144.0.13:1111".parse().unwrap(),
            protocol: 6,
        };

        for (loss_pct, consecutive) in [(10, 0), (25, 1), (35, 2), (45, 3)] {
            peer.default_conn.store(None);
            peer.conns
                .get(&hy2_id)
                .unwrap()
                .record_loss_and_pongs_for_test(loss_pct, consecutive, 0);
            assert_eq!(
                peer.select_conn().unwrap().get_conn_id(),
                hy2_id,
                "quic-hy2 at loss={loss_pct}% consecutive={consecutive} must stay primary"
            );
            assert_eq!(
                peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
                hy2_id,
                "active flow on quic-hy2 at loss={loss_pct}% consecutive={consecutive} must not fall back"
            );
        }
    }

    #[tokio::test]
    async fn quic_hy2_outage_failback_migrates_active_five_tuple_flow_back_on_recovery() {
        let flags = easytier_proto::common::Flags {
            transport_priority: "quic-hy2,tls-stealth".to_owned(),
            ..Default::default()
        };
        let identity = crate::config::NetworkIdentity::new(
            "default".to_owned(),
            "hy2-qos-failback-secret".to_owned(),
        );
        let ctx = Arc::new(NoopPeerContext::new(identity).with_flags(flags));
        let (sender, mut receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), ctx.clone());

        let (tls_id, tls_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tls-stealth",
            "tls-stealth://203.0.113.9:11014",
            PeerConnectionOrigin::Manual,
            136_000,
        )
        .await;
        let (hy2_id, hy2_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Manual,
            136_000,
        )
        .await;

        let flow_key = FlowKey {
            src: "10.144.0.14:52345".parse().unwrap(),
            dst: "10.144.0.13:1111".parse().unwrap(),
            protocol: 6,
        };

        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            hy2_id
        );

        // 1. Real UDP blackout (4 consecutive missed pings) fails over both default_conn and
        // active non-idle 5-tuple flow onto tls-stealth.
        peer.conns
            .get(&hy2_id)
            .unwrap()
            .record_loss_and_pongs_for_test(20, 4, 0);
        let mut fallback_pkt = ZCPacket::new_with_payload(b"during-udp-outage");
        fallback_pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        fallback_pkt.set_flow_key(Some(flow_key));
        peer.send_msg(fallback_pkt).await.unwrap();
        let (_, fallback_ingress) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert_eq!(
            fallback_ingress.peer_connection().unwrap().1,
            tls_server.get_conn_id()
        );
        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            tls_id
        );

        // 2. Anti-flap: 1 single Pong after an outage (loss=20%, consecutive=0, pongs=1) keeps
        // the active flow on tls-stealth until a 2nd consecutive Pong confirms stability.
        peer.conns
            .get(&hy2_id)
            .unwrap()
            .record_loss_and_pongs_for_test(20, 0, 1);
        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            tls_id,
            "single stray Pong after outage must wait for 2nd consecutive Pong before failing back"
        );

        // 3. Prompt Failback (in-place recovery): 2nd consecutive Pong (pongs=2, loss=18% < 50%)
        // immediately migrates the active non-idle 5-tuple flow back to quic-hy2 WITHOUT waiting
        // for FlowBindings::IDLE_TIMEOUT (120s) or default_conn_clear_task (5s)!
        peer.conns
            .get(&hy2_id)
            .unwrap()
            .record_loss_and_pongs_for_test(18, 0, 2);
        let mut failback_pkt = ZCPacket::new_with_payload(b"after-udp-recovery");
        failback_pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        failback_pkt.set_flow_key(Some(flow_key));
        peer.send_msg(failback_pkt).await.unwrap();
        let (_, failback_ingress) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert_eq!(
            failback_ingress.peer_connection().unwrap().1,
            hy2_server.get_conn_id(),
            "active non-idle flow must promptly fail back (fallover) to recovered quic-hy2"
        );
        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            hy2_id
        );

        // 4. Prompt Failback (reconnected fresh quic-hy2 after full teardown):
        peer.close_peer_conn(&hy2_id).await.unwrap();
        drop(hy2_server);
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            while peer.conns.contains_key(&hy2_id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            tls_id
        );

        let (new_hy2_id, new_hy2_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender,
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Manual,
            136_000,
        )
        .await;
        peer.conns
            .get(&new_hy2_id)
            .unwrap()
            .record_loss_and_pongs_for_test(0, 0, 1);
        assert_eq!(
            peer.select_flow_conn(flow_key).unwrap().get_conn_id(),
            tls_id,
            "freshly reconnected quic-hy2 waits for 2nd consecutive Pong (~1s fast_ping) before moving active flow"
        );
        peer.conns
            .get(&new_hy2_id)
            .unwrap()
            .record_loss_and_pongs_for_test(0, 0, 2);
        let mut reconnect_pkt = ZCPacket::new_with_payload(b"after-hy2-reconnect");
        reconnect_pkt.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        reconnect_pkt.set_flow_key(Some(flow_key));
        peer.send_msg(reconnect_pkt).await.unwrap();
        let (_, reconnect_ingress) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert_eq!(
            reconnect_ingress.peer_connection().unwrap().1,
            new_hy2_server.get_conn_id(),
            "active flow must promptly fail back to freshly reconnected quic-hy2"
        );
    }

    #[tokio::test]
    async fn tls_stealth_one_hop_data_uses_1x_aead_and_retains_2x_on_relay_and_empty_secret() {
        let flags = easytier_proto::common::Flags {
            transport_priority: "tls-stealth,tcp".to_owned(),
            ..Default::default()
        };
        let identity = crate::config::NetworkIdentity::new(
            "default".to_owned(),
            "shared-tls-stealth-secret".to_owned(),
        );
        let ctx = Arc::new(NoopPeerContext::new(identity).with_flags(flags));
        let (sender, mut receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), ctx.clone());

        let (tls_id, _tls_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tls-stealth",
            "tls-stealth://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            10_000,
        )
        .await;
        assert!(
            peer.conns
                .get(&tls_id)
                .unwrap()
                .is_transport_authenticated_aead()
        );
        assert!(peer.conns.get(&tls_id).unwrap().is_reliable_scheme());

        let cipher = crate::tunnel::encrypt::xor::XorCipher::new(&[0x3c; 16]);
        let mut one_hop_data = ZCPacket::new_with_payload(b"tls-stealth-1x-aead");
        one_hop_data.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        assert!(
            peer.try_send_msg_with_encryptor(one_hop_data, Some(&cipher))
                .await
                .unwrap()
                .is_none()
        );
        let (rx_pkt, rx_ingress) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert!(!rx_pkt.peer_manager_header().unwrap().is_encrypted());
        assert!(rx_ingress.is_transport_authenticated_direct_from(1));

        // Relayed packet retains inner AEAD even over tls-stealth.
        let mut relayed_data = ZCPacket::new_with_payload(b"tls-stealth-multihop");
        relayed_data.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        relayed_data
            .mut_peer_manager_header()
            .unwrap()
            .forward_counter = 2;
        assert!(
            peer.try_send_msg_with_encryptor(relayed_data, Some(&cipher))
                .await
                .unwrap()
                .is_none()
        );
        let (rx_relayed, _) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert!(rx_relayed.peer_manager_header().unwrap().is_encrypted());

        // Empty network_secret must keep 2x AEAD (never skip inner cipher).
        let empty_ctx = Arc::new(NoopPeerContext::default());
        let (empty_tx, _empty_rx) = create_packet_recv_chan();
        let empty_peer = Peer::new(2, empty_tx.clone(), empty_ctx.clone());
        let (empty_tls_id, _empty_tls_server) = add_typed_connection(
            &empty_peer,
            empty_ctx.clone(),
            empty_ctx,
            empty_tx,
            "tls-stealth",
            "tls-stealth://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            10_000,
        )
        .await;
        assert!(
            !empty_peer
                .conns
                .get(&empty_tls_id)
                .unwrap()
                .is_transport_authenticated_aead()
        );
    }

    #[tokio::test]
    async fn tls_authenticated_aead_skips_inner_cipher_only_on_selected_quic_hy2_one_hop_data() {
        let client_flags = easytier_proto::common::Flags {
            transport_priority: "quic-hy2,tcp".to_owned(),
            quic_rx_mbps: 100,
            ..Default::default()
        };
        let server_flags = easytier_proto::common::Flags {
            quic_rx_mbps: 250,
            ..Default::default()
        };

        let identity = crate::config::NetworkIdentity::new(
            "default".to_owned(),
            "shared-hy2-secret".to_owned(),
        );
        let client_ctx = Arc::new(NoopPeerContext::new(identity.clone()).with_flags(client_flags));
        let server_ctx = Arc::new(NoopPeerContext::new(identity).with_flags(server_flags));
        let (sender, mut receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), client_ctx.clone());

        let (hy2_id, _hy2_server) = add_typed_connection(
            &peer,
            client_ctx.clone(),
            server_ctx.clone(),
            sender.clone(),
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            10_000,
        )
        .await;
        let (tcp_id, _tcp_server) = add_typed_connection(
            &peer,
            client_ctx,
            server_ctx,
            sender,
            "tcp",
            "tcp://203.0.113.9:11010",
            PeerConnectionOrigin::Direct,
            15_000,
        )
        .await;

        {
            let hy2_conn = peer.conns.get(&hy2_id).unwrap();
            assert!(hy2_conn.is_transport_authenticated_aead());
            assert_eq!(hy2_conn.peer_brutal_rx_bps(), 250_000_000);
            let tcp_conn = peer.conns.get(&tcp_id).unwrap();
            assert!(!tcp_conn.is_transport_authenticated_aead());
        }

        let cipher = crate::tunnel::encrypt::xor::XorCipher::new(&[0x5a; 16]);
        peer.default_conn.store(None);

        // 1. Direct 1-hop Data selected onto quic-hy2 skips inner encryption.
        let mut one_hop_data = ZCPacket::new_with_payload(b"zero-double-aead");
        one_hop_data.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        assert!(
            peer.try_send_msg_with_encryptor(one_hop_data, Some(&cipher))
                .await
                .unwrap()
                .is_none()
        );
        let (rx_pkt, rx_ingress) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert!(!rx_pkt.peer_manager_header().unwrap().is_encrypted());
        assert_eq!(rx_pkt.payload(), b"zero-double-aead");
        assert!(rx_ingress.is_transport_authenticated_direct_from(1));
        assert!(
            crate::peers::peer_manager::can_accept_unencrypted_local_data(
                2, 1, 2, 1, rx_ingress, true, false,
            )
        );
        // Multi-hop (forward_counter = 2) or spoofed sender (from_peer_id != conn_peer_id) is rejected!
        assert!(
            !crate::peers::peer_manager::can_accept_unencrypted_local_data(
                2, 1, 2, 2, rx_ingress, true, false,
            )
        );
        assert!(
            !crate::peers::peer_manager::can_accept_unencrypted_local_data(
                2, 99, 2, 1, rx_ingress, true, false,
            )
        );

        // 2. Relayed / multi-hop Data (forward_counter = 2) over quic-hy2 MUST retain E2E encryption.
        let mut relayed_data = ZCPacket::new_with_payload(b"multihop-e2e");
        relayed_data.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        relayed_data
            .mut_peer_manager_header()
            .unwrap()
            .forward_counter = 2;
        assert!(
            peer.try_send_msg_with_encryptor(relayed_data, Some(&cipher))
                .await
                .unwrap()
                .is_none()
        );
        let (rx_relayed, _) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert!(rx_relayed.peer_manager_header().unwrap().is_encrypted());
        assert_ne!(rx_relayed.payload(), b"multihop-e2e");

        // 3. When quic-hy2 degrades and selection falls back to TCP, 1-hop Data MUST be encrypted before send!
        for _ in 0..20 {
            peer.conns
                .get(&hy2_id)
                .unwrap()
                .record_latency_for_test(400_000);
        }
        peer.default_conn.store(None);
        assert_eq!(peer.select_conn().unwrap().get_conn_id(), tcp_id);

        let mut fallback_data = ZCPacket::new_with_payload(b"tcp-fallback-must-encrypt");
        fallback_data.fill_peer_manager_hdr(1, 2, PacketType::Data as u8);
        assert!(
            peer.try_send_msg_with_encryptor(fallback_data, Some(&cipher))
                .await
                .unwrap()
                .is_none()
        );
        let (mut rx_tcp, tcp_ingress) = crate::foundation::time::timeout(
            Duration::from_secs(1),
            recv_packet_envelope_from_chan(&mut receiver),
        )
        .await
        .unwrap()
        .unwrap()
        .into_parts();
        assert!(!tcp_ingress.is_transport_authenticated_direct_from(1));
        assert!(
            !crate::peers::peer_manager::can_accept_unencrypted_local_data(
                2,
                1,
                2,
                1,
                tcp_ingress,
                true,
                false,
            )
        );
        assert!(rx_tcp.peer_manager_header().unwrap().is_encrypted());
        cipher.decrypt(&mut rx_tcp).unwrap();
        assert_eq!(rx_tcp.payload(), b"tcp-fallback-must-encrypt");
    }

    #[tokio::test]
    async fn tls_authenticated_aead_requires_non_empty_secret_and_enforces_control_packet_encryption()
     {
        let empty_secret_ctx = Arc::new(NoopPeerContext::default());
        let (sender, _receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), empty_secret_ctx.clone());

        let (hy2_id, _hy2_server) = add_typed_connection(
            &peer,
            empty_secret_ctx.clone(),
            empty_secret_ctx,
            sender,
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            10_000,
        )
        .await;
        assert!(
            !peer
                .conns
                .get(&hy2_id)
                .unwrap()
                .is_transport_authenticated_aead(),
            "empty network_secret must never enable 1-hop inner AEAD skip"
        );

        let auth_ingress = crate::peers::PeerPacketIngress::Peer {
            peer_id: 1,
            conn_id: uuid::Uuid::from_u128(1),
            origin: PeerConnectionOrigin::Direct,
            transport_authenticated_aead: true,
        };
        for pkt_type in [
            PacketType::TaRpc,
            PacketType::RpcReq,
            PacketType::RpcResp,
            PacketType::KcpSrc,
            PacketType::KcpDst,
            PacketType::QuicSrc,
            PacketType::QuicDst,
        ] {
            assert!(
                !crate::peers::peer_manager::can_accept_unencrypted_local_packet(
                    pkt_type as u8,
                    2,
                    1,
                    2,
                    1,
                    auth_ingress,
                    true,
                    false,
                    false,
                ),
                "{pkt_type:?} must retain inner encryption under PSK enable_encryption"
            );
        }

        // Foreign / zero-knowledge public-server RPCs may arrive unencrypted, while wrapped proxy
        // packets (KCP/QUIC) and non-transport-authenticated Data must still be rejected.
        let foreign_ingress = crate::peers::PeerPacketIngress::Peer {
            peer_id: 77,
            conn_id: uuid::Uuid::from_u128(3),
            origin: PeerConnectionOrigin::Direct,
            transport_authenticated_aead: false,
        };
        for rpc_type in [PacketType::TaRpc, PacketType::RpcReq, PacketType::RpcResp] {
            assert!(
                crate::peers::peer_manager::can_accept_unencrypted_local_packet(
                    rpc_type as u8,
                    2,
                    77,
                    2,
                    1,
                    foreign_ingress,
                    true,
                    false,
                    true,
                )
            );
        }
        for data_or_proxy_type in [
            PacketType::Data,
            PacketType::KcpSrc,
            PacketType::KcpDst,
            PacketType::QuicSrc,
            PacketType::QuicDst,
        ] {
            assert!(
                !crate::peers::peer_manager::can_accept_unencrypted_local_packet(
                    data_or_proxy_type as u8,
                    2,
                    77,
                    2,
                    1,
                    foreign_ingress,
                    true,
                    false,
                    true,
                ),
                "{data_or_proxy_type:?} must never bypass encryption via foreign RPC allowance"
            );
        }

        // Relayed packet in --secure-mode (ingress peer_id != header from_peer_id) must be rejected if unencrypted.
        let relayed_ingress = crate::peers::PeerPacketIngress::Peer {
            peer_id: 99,
            conn_id: uuid::Uuid::from_u128(2),
            origin: PeerConnectionOrigin::Direct,
            transport_authenticated_aead: false,
        };
        for pkt_type in [PacketType::Data, PacketType::L4MuxTcp, PacketType::L4MuxUdp] {
            assert!(
                !crate::peers::peer_manager::can_accept_unencrypted_local_packet(
                    pkt_type as u8,
                    2,
                    1,
                    2,
                    2,
                    relayed_ingress,
                    true,
                    true,
                    false,
                ),
                "relayed unencrypted {pkt_type:?} must be rejected"
            );
            assert!(
                !crate::peers::peer_manager::can_accept_unencrypted_local_packet(
                    pkt_type as u8,
                    2,
                    77,
                    2,
                    1,
                    foreign_ingress,
                    true,
                    false,
                    true,
                ),
                "unauthenticated {pkt_type:?} must be rejected when enable_encryption=true"
            );
            assert!(
                crate::peers::peer_manager::can_accept_unencrypted_local_packet(
                    pkt_type as u8,
                    2,
                    1,
                    2,
                    1,
                    auth_ingress,
                    true,
                    false,
                    false,
                ),
                "1-hop transport-authenticated {pkt_type:?} must be accepted"
            );
        }
    }

    #[tokio::test]
    async fn needs_priority_upgrade_ignores_degraded_rank_zero_direct_conn() {
        let flags = easytier_proto::common::Flags {
            transport_priority: "quic-hy2,tls-stealth".to_owned(),
            ..Default::default()
        };
        let ctx = Arc::new(NoopPeerContext::default().with_flags(flags));
        let (sender, _receiver) = create_packet_recv_chan();
        let peer = Peer::new(2, sender.clone(), ctx.clone());

        let (tls_id, _tls_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender.clone(),
            "tls-stealth",
            "tls-stealth://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            25_000,
        )
        .await;
        let (hy2_id, hy2_server) = add_typed_connection(
            &peer,
            ctx.clone(),
            ctx.clone(),
            sender,
            "quic-hy2",
            "quic-hy2://203.0.113.9:11014",
            PeerConnectionOrigin::Direct,
            90_000,
        )
        .await;

        let priority = TransportPriority::parse("quic-hy2,tls-stealth").unwrap();
        assert!(!peer.needs_priority_upgrade(&priority));

        for _ in 0..20 {
            peer.conns
                .get(&hy2_id)
                .unwrap()
                .record_latency_for_test(220_000);
        }

        // Degraded quic-hy2 fails over to tls-stealth, raising best_direct_priority_rank to 1,
        // but must NOT trigger priority upgrade re-dialing while quic-hy2 remains open.
        assert_eq!(peer.select_conn().unwrap().get_conn_id(), tls_id);
        assert_eq!(peer.best_direct_priority_rank(&priority), 1);
        assert!(!peer.needs_priority_upgrade(&priority));

        // Once the open rank-0 connection closes, priority upgrade is allowed again.
        let hy2_conn = peer.conns.get(&hy2_id).unwrap().value().clone();
        drop(hy2_server);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !hy2_conn.is_closed() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(hy2_conn.is_closed());
        assert!(peer.needs_priority_upgrade(&priority));
    }
}
