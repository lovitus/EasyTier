use std::collections::VecDeque;
use std::future::Future;
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use atomic_shim::AtomicU64;
use parking_lot::Mutex;
use smoltcp::wire::{IpProtocol, Ipv4Packet, TcpPacket};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinSet;

use crate::{
    foundation::time::timeout,
    host::packet::HostPacket,
    packet::ZCPacket,
    peers::{
        NicPacketFilter, PeerPacketFilter, PeerPacketFilterResult,
        peer_manager::{PeerManagerCore, PipelineRegistrationGuard},
    },
    socket::{
        SocketContext,
        tcp::{TcpBindOptions, TcpListenOptions, VirtualTcpListener, VirtualTcpListenerFactory},
    },
};

use super::cidr_table::ProxyCidrTable;
use super::tcp_proxy_engine::{
    TcpNatEntry, TcpNatEntryState, TcpProxyEngine, TcpProxyMode, TcpProxyNicContext,
    TcpProxyPacketAction, TcpProxyPeerContext,
};
use super::traits::{
    AbortableVirtualTcpStream, ProgressTrackedStream, ProxyRuntimeError, TcpProxyConnectContext,
    TcpProxyDestinationConnector, TcpProxyRuntime, TcpProxyStream, wait_post_fin_drain_stall,
};
#[cfg(feature = "proxy-smoltcp-stack")]
use crate::gateway::smoltcp::{SmolTcpStack, output_dst_ip};

const TCP_PROXY_INGRESS_OVERFLOW_CAP: usize = 256;
const TCP_PROXY_INGRESS_TEARDOWN_RESERVE: usize = 4_096;

enum PendingProxyIngress {
    Nic(HostPacket),
    #[cfg(feature = "proxy-smoltcp-stack")]
    SmolTcp(ZCPacket),
}

struct QueuedProxyIngress {
    item: PendingProxyIngress,
    is_teardown: bool,
}

#[derive(Default)]
struct ProxyIngressOverflowBuffer {
    queue: VecDeque<QueuedProxyIngress>,
    data_count: usize,
    teardown_count: usize,
    open: bool,
}

fn spawn_tcp_proxy_task(
    lifecycle: &AtomicU64,
    expected_generation: u64,
    tasks: &Mutex<JoinSet<()>>,
    task: impl Future<Output = ()> + Send + 'static,
) -> bool {
    let mut tasks = tasks.lock();
    if lifecycle.load(Ordering::Acquire) != expected_generation {
        return false;
    }
    tasks.spawn(task);
    true
}

pub struct TcpProxyService<
    R: TcpProxyRuntime + 'static,
    F: VirtualTcpListenerFactory,
    C: TcpProxyDestinationConnector,
> {
    peer_manager: Arc<PeerManagerCore>,
    runtime: Arc<R>,
    listener_factory: Arc<F>,
    socket_context: SocketContext,
    connector: Arc<C>,
    engine: Arc<TcpProxyEngine>,
    mode: TcpProxyMode,
    peer_pipeline_guard: Mutex<Option<PipelineRegistrationGuard>>,
    nic_pipeline_guard: Mutex<Option<PipelineRegistrationGuard>>,
    kernel_listener: Mutex<Option<Arc<F::Listener>>>,
    #[cfg(feature = "proxy-smoltcp-stack")]
    smoltcp_stack: Mutex<Option<Arc<SmolTcpStack>>>,
    ingress_overflow_buf: Arc<Mutex<ProxyIngressOverflowBuffer>>,
    ingress_overflow_notify: Arc<Notify>,
    ingress_overflow_in_flight: Arc<AtomicUsize>,
    ingress_overflow_drops: AtomicU64,
    tasks: Mutex<JoinSet<()>>,
    lifecycle: AtomicU64,
}

impl<R: TcpProxyRuntime + 'static, F: VirtualTcpListenerFactory, C: TcpProxyDestinationConnector>
    TcpProxyService<R, F, C>
{
    pub fn new_with_socket_context(
        peer_manager: Arc<PeerManagerCore>,
        runtime: Arc<R>,
        listener_factory: Arc<F>,
        connector: Arc<C>,
        cidr_table: Arc<ProxyCidrTable>,
        socket_context: SocketContext,
    ) -> Arc<Self> {
        let mode = connector.proxy_mode();
        Arc::new(Self {
            peer_manager,
            runtime,
            listener_factory,
            socket_context,
            connector,
            engine: Arc::new(TcpProxyEngine::new(cidr_table)),
            mode,
            peer_pipeline_guard: Mutex::new(None),
            nic_pipeline_guard: Mutex::new(None),
            kernel_listener: Mutex::new(None),
            #[cfg(feature = "proxy-smoltcp-stack")]
            smoltcp_stack: Mutex::new(None),
            ingress_overflow_buf: Arc::new(Mutex::new(ProxyIngressOverflowBuffer::default())),
            ingress_overflow_notify: Arc::new(Notify::new()),
            ingress_overflow_in_flight: Arc::new(AtomicUsize::new(0)),
            ingress_overflow_drops: AtomicU64::new(0),
            tasks: Mutex::new(JoinSet::new()),
            lifecycle: AtomicU64::new(0),
        })
    }

    #[cfg(test)]
    pub(crate) fn ingress_overflow_drops(&self) -> u64 {
        self.ingress_overflow_drops.load(Ordering::Relaxed)
    }

    pub fn engine(&self) -> Arc<TcpProxyEngine> {
        self.engine.clone()
    }

    pub fn is_started(&self) -> bool {
        self.lifecycle.load(Ordering::Acquire) & 1 != 0
    }

    pub async fn start(self: &Arc<Self>, register_pipeline: bool) -> Result<(), ProxyRuntimeError> {
        struct StartRollbackGuard<
            'a,
            R: TcpProxyRuntime + 'static,
            F: VirtualTcpListenerFactory,
            C: TcpProxyDestinationConnector,
        > {
            service: &'a TcpProxyService<R, F, C>,
            generation: u64,
            register_pipeline: bool,
            armed: bool,
        }

        impl<
            R: TcpProxyRuntime + 'static,
            F: VirtualTcpListenerFactory,
            C: TcpProxyDestinationConnector,
        > Drop for StartRollbackGuard<'_, R, F, C>
        {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                if self
                    .service
                    .lifecycle
                    .compare_exchange(
                        self.generation,
                        self.generation.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    if self.register_pipeline {
                        if let Some(guard) = self.service.peer_pipeline_guard.lock().take() {
                            guard.close();
                        }
                        if let Some(guard) = self.service.nic_pipeline_guard.lock().take() {
                            guard.close();
                        }
                    }
                    if let Some(listener) = self.service.kernel_listener.lock().take() {
                        drop(listener);
                    }
                    {
                        let mut g = self.service.ingress_overflow_buf.lock();
                        g.open = false;
                        g.queue.clear();
                        g.data_count = 0;
                        g.teardown_count = 0;
                    }
                    self.service
                        .ingress_overflow_in_flight
                        .store(0, Ordering::Release);
                    self.service.ingress_overflow_notify.notify_waiters();
                    #[cfg(feature = "proxy-smoltcp-stack")]
                    if let Some(stack) = self.service.smoltcp_stack.lock().take() {
                        drop(stack);
                    }
                    self.service.tasks.lock().abort_all();
                    self.service.engine.clear();
                }
            }
        }

        let generation = loop {
            let stopped = self.lifecycle.load(Ordering::Acquire);
            if stopped & 1 != 0 {
                return Ok(());
            }
            let active = stopped.wrapping_add(1);
            if self
                .lifecycle
                .compare_exchange(stopped, active, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break active;
            }
        };
        let mut rollback = StartRollbackGuard {
            service: self.as_ref(),
            generation,
            register_pipeline,
            armed: true,
        };

        self.engine.clear();

        let snapshot = self.runtime.proxy_runtime_snapshot();
        let start_result = if snapshot.smoltcp_enabled {
            #[cfg(feature = "proxy-smoltcp-stack")]
            {
                self.start_smoltcp(generation).await
            }

            #[cfg(not(feature = "proxy-smoltcp-stack"))]
            {
                Err(ProxyRuntimeError::Other(anyhow::anyhow!(
                    "smoltcp proxy stack feature is disabled"
                )))
            }
        } else {
            self.start_kernel_listener(generation).await
        };

        start_result?;

        if register_pipeline {
            self.register_pipeline().await;
        }
        self.spawn_ingress_overflow_drainer(generation);
        self.spawn_syn_cleanup(generation);
        rollback.armed = false;

        Ok(())
    }

    pub fn stop(&self) {
        self.stop_resources();
        self.tasks.lock().abort_all();
        self.engine.clear();
    }

    pub(crate) async fn stop_and_wait(&self) {
        self.stop_resources();
        let mut tasks = std::mem::take(&mut *self.tasks.lock());
        tasks.shutdown().await;
        self.engine.clear();
    }

    fn stop_resources(&self) {
        loop {
            let generation = self.lifecycle.load(Ordering::Acquire);
            if generation & 1 == 0
                || self
                    .lifecycle
                    .compare_exchange(
                        generation,
                        generation.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            {
                break;
            }
        }
        if let Some(guard) = self.peer_pipeline_guard.lock().take() {
            guard.close();
        }
        if let Some(guard) = self.nic_pipeline_guard.lock().take() {
            guard.close();
        }
        if let Some(listener) = self.kernel_listener.lock().take() {
            drop(listener);
        }
        {
            let mut g = self.ingress_overflow_buf.lock();
            g.open = false;
            g.queue.clear();
            g.data_count = 0;
            g.teardown_count = 0;
        }
        self.ingress_overflow_in_flight.store(0, Ordering::Release);
        self.ingress_overflow_notify.notify_waiters();
        #[cfg(feature = "proxy-smoltcp-stack")]
        if let Some(stack) = self.smoltcp_stack.lock().take() {
            drop(stack);
        }
    }

    async fn register_pipeline(self: &Arc<Self>) {
        self.register_peer_pipeline().await;
        self.register_nic_pipeline().await;
    }

    pub async fn register_peer_pipeline(self: &Arc<Self>) {
        if self.peer_pipeline_guard.lock().is_some() {
            return;
        }
        let peer_guard = self
            .peer_manager
            .add_managed_packet_process_pipeline(Box::new(TcpProxyServiceFilter {
                service: Arc::downgrade(self),
            }))
            .await;
        self.peer_pipeline_guard.lock().replace(peer_guard);
    }

    pub async fn register_nic_pipeline(self: &Arc<Self>) {
        if self.nic_pipeline_guard.lock().is_some() {
            return;
        }
        let nic_guard = self
            .peer_manager
            .add_managed_nic_packet_process_pipeline(Box::new(TcpProxyServiceFilter {
                service: Arc::downgrade(self),
            }))
            .await;
        self.nic_pipeline_guard.lock().replace(nic_guard);
    }

    fn spawn_ingress_overflow_drainer(self: &Arc<Self>, generation: u64) {
        {
            let mut g = self.ingress_overflow_buf.lock();
            g.queue.clear();
            g.data_count = 0;
            g.teardown_count = 0;
            g.open = true;
        }
        self.ingress_overflow_in_flight.store(0, Ordering::Release);
        let service = Arc::downgrade(self);
        let buf = self.ingress_overflow_buf.clone();
        let notify = self.ingress_overflow_notify.clone();
        let in_flight = self.ingress_overflow_in_flight.clone();
        let _ = spawn_tcp_proxy_task(&self.lifecycle, generation, &self.tasks, async move {
            loop {
                let notified = notify.notified();
                let next = {
                    let mut g = buf.lock();
                    if let Some(queued_item) = g.queue.pop_front() {
                        if queued_item.is_teardown {
                            g.teardown_count = g.teardown_count.saturating_sub(1);
                        } else {
                            g.data_count = g.data_count.saturating_sub(1);
                        }
                        Some(queued_item.item)
                    } else if !g.open {
                        break;
                    } else {
                        None
                    }
                };
                if let Some(item) = next {
                    let Some(service) = service.upgrade() else {
                        in_flight.store(0, Ordering::Release);
                        break;
                    };
                    match item {
                        PendingProxyIngress::Nic(host_pkt) => {
                            if let Err(err) =
                                service.peer_manager.get_nic_channel().send(host_pkt).await
                            {
                                tracing::error!(
                                    ?err,
                                    "send to nic failed in tcp proxy overflow task"
                                );
                            }
                        }
                        #[cfg(feature = "proxy-smoltcp-stack")]
                        PendingProxyIngress::SmolTcp(packet) => {
                            service.handle_smoltcp_packet(packet).await;
                        }
                    }
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                } else {
                    notified.await;
                }
            }
        });
    }

    fn spawn_syn_cleanup(self: &Arc<Self>, generation: u64) {
        let service = Arc::downgrade(self);
        let _ = spawn_tcp_proxy_task(&self.lifecycle, generation, &self.tasks, async move {
            loop {
                crate::foundation::time::sleep(Duration::from_secs(10)).await;
                let Some(service) = service.upgrade() else {
                    break;
                };
                service.engine.cleanup_expired_syn(Duration::from_secs(30));
                service.drain_completed_tasks();
            }
        });
    }

    fn drain_completed_tasks(&self) {
        let mut tasks = self.tasks.lock();
        while let Some(result) = tasks.try_join_next() {
            if let Err(err) = result {
                tracing::warn!(?err, "tcp proxy task finished with error");
            }
        }
    }

    async fn start_kernel_listener(
        self: &Arc<Self>,
        generation: u64,
    ) -> Result<(), ProxyRuntimeError> {
        let listen_addr = std::net::SocketAddr::new(std::net::Ipv4Addr::UNSPECIFIED.into(), 0);
        let listener = self
            .listener_factory
            .bind_tcp(
                TcpListenOptions::proxy_nat(listen_addr).with_bind(
                    TcpBindOptions::default()
                        .with_need_protect(false)
                        .with_context(
                            self.socket_context
                                .clone()
                                .with_ip_version(crate::socket::IpVersion::V4),
                        )
                        .with_local_addr(Some(listen_addr)),
                ),
            )
            .await?;
        self.engine.set_local_port(listener.local_addr()?.port());
        self.kernel_listener.lock().replace(listener.clone());

        let service = Arc::downgrade(self);
        let _ = spawn_tcp_proxy_task(&self.lifecycle, generation, &self.tasks, async move {
            loop {
                let accept_ret = listener.accept().await;
                let Ok((src_stream, socket_addr)) = accept_ret else {
                    tracing::error!(
                        error = ?accept_ret.err(),
                        "nat tcp listener accept failed"
                    );
                    continue;
                };
                let Some(service) = service.upgrade() else {
                    break;
                };
                let src_abort = Arc::new(AtomicBool::new(false));
                let wrapped: Box<dyn TcpProxyStream> = Box::new(AbortableVirtualTcpStream::new(
                    src_stream,
                    src_abort.clone(),
                ));
                service
                    .handle_accept(generation, socket_addr, wrapped, src_abort)
                    .await;
            }
        });

        Ok(())
    }

    #[cfg(feature = "proxy-smoltcp-stack")]
    async fn start_smoltcp(self: &Arc<Self>, generation: u64) -> Result<(), ProxyRuntimeError> {
        let local_ip = self
            .runtime
            .proxy_runtime_snapshot()
            .local_inet
            .map(|inet| inet.address())
            .unwrap_or(std::net::Ipv4Addr::new(192, 88, 99, 254));
        let stack = SmolTcpStack::new_with_low_memory(
            local_ip,
            self.mode.smoltcp_listener_port(),
            self.runtime.low_memory_smoltcp(),
        )
        .await?;
        self.engine.set_local_port(stack.local_port());

        let mut output_rx = stack.take_output_rx().await?;
        let peer_manager = self.peer_manager.clone();
        let output_service = Arc::downgrade(self);
        let _ = spawn_tcp_proxy_task(&self.lifecycle, generation, &self.tasks, async move {
            let mut batch = Vec::with_capacity(64);
            while output_rx.recv_many(&mut batch, 64).await > 0 {
                let Some(service) = output_service.upgrade() else {
                    break;
                };
                let my_peer_id = peer_manager.my_peer_id();
                let latency_first = peer_manager.flags().latency_first;
                let mut cached_route: Option<(std::net::IpAddr, crate::config::PeerId, bool)> =
                    None;

                for data in batch.drain(..) {
                    let mut packet = ZCPacket::new_from_buf(data, crate::packet::ZCPacketType::NIC);
                    tracing::trace!(
                        ?packet,
                        "receive from smoltcp stack and send to peer manager"
                    );
                    packet.fill_peer_manager_hdr(
                        my_peer_id,
                        0,
                        crate::packet::PacketType::Data as u8,
                    );
                    // Restore authorized original flow tuple BEFORE route lookup and ACL
                    // evaluation so strict outbound/inbound ACLs see the real endpoints and
                    // locally originated synthetic replies preserve internal provenance.
                    let rewritten = service.handle_nic_packet_sync(&mut packet);
                    let dst = match output_dst_ip(packet.payload()) {
                        Ok(dst) => dst,
                        Err(err) => {
                            tracing::error!(?err, ?packet, "invalid smoltcp output packet");
                            continue;
                        }
                    };
                    let is_local_synthetic_inbound = rewritten && packet.is_local_synthetic_reply();
                    let (target_peer_id, is_exit_node) = if is_local_synthetic_inbound {
                        (my_peer_id, false)
                    } else {
                        match cached_route {
                            Some((cached_ip, peer_id, is_exit_node)) if cached_ip == dst => {
                                (peer_id, is_exit_node)
                            }
                            _ => {
                                let (dst_peers, is_exit_node) =
                                    peer_manager.get_msg_dst_peer(&dst).await;
                                if dst_peers.len() == 1 {
                                    let peer_id = dst_peers[0];
                                    cached_route = Some((dst, peer_id, is_exit_node));
                                    (peer_id, is_exit_node)
                                } else {
                                    if let Err(err) =
                                        peer_manager.send_msg_by_ip(packet, dst, false).await
                                    {
                                        tracing::error!(
                                            ?err,
                                            "send to peer failed in smoltcp sender"
                                        );
                                    }
                                    continue;
                                }
                            }
                        }
                    };
                    let acl_allowed = if is_local_synthetic_inbound {
                        peer_manager.acl_filter().process_packet_with_acl(
                            &packet,
                            true,
                            service.runtime.proxy_runtime_snapshot().virtual_ipv4,
                            |_| false,
                            peer_manager.get_route().as_ref(),
                        )
                    } else {
                        peer_manager.acl_filter().process_packet_with_acl(
                            &packet,
                            false,
                            None,
                            |_| false,
                            peer_manager.get_route().as_ref(),
                        )
                    };
                    if !acl_allowed {
                        continue;
                    }
                    let final_target_peer_id = if is_local_synthetic_inbound {
                        my_peer_id
                    } else {
                        target_peer_id
                    };
                    if let Some(hdr) = packet.mut_peer_manager_header() {
                        hdr.to_peer_id.set(final_target_peer_id);
                        hdr.set_latency_first(latency_first).set_exit_node(
                            if is_local_synthetic_inbound {
                                false
                            } else {
                                is_exit_node
                            },
                        );
                    }
                    if let Err(err) = peer_manager
                        .send_msg_for_proxy(packet, final_target_peer_id)
                        .await
                    {
                        tracing::error!(?err, "send to peer failed in smoltcp sender");
                    }
                }
            }
            tracing::error!("smoltcp stack stream exited");
        });

        let service = Arc::downgrade(self);
        let accept_stack = stack.clone();
        let _ = spawn_tcp_proxy_task(&self.lifecycle, generation, &self.tasks, async move {
            loop {
                let accept_ret = accept_stack.accept_abortable().await;
                let Ok((socket_addr, src_stream, src_abort)) = accept_ret else {
                    tracing::error!(error = ?accept_ret.err(), "smoltcp accept failed");
                    continue;
                };
                let Some(service) = service.upgrade() else {
                    break;
                };
                service
                    .handle_accept(generation, socket_addr, src_stream, src_abort)
                    .await;
            }
        });

        self.smoltcp_stack.lock().replace(stack);
        Ok(())
    }

    async fn handle_accept(
        self: Arc<Self>,
        generation: u64,
        socket_addr: std::net::SocketAddr,
        mut src_stream: Box<dyn TcpProxyStream>,
        src_abort: Arc<AtomicBool>,
    ) {
        let snapshot = self.runtime.proxy_runtime_snapshot();
        let Some(entry) = self
            .engine
            .accept_connection(socket_addr, snapshot.local_inet)
        else {
            tracing::error!(
                ?socket_addr,
                "tcp connection from unknown source, ignore it"
            );
            spawn_tcp_proxy_task(&self.lifecycle, generation, &self.tasks, async move {
                let _ = timeout(Duration::from_secs(2), src_stream.shutdown()).await;
                drop(src_stream);
            });
            return;
        };
        tracing::info!(
            ?socket_addr,
            "tcp connection accepted for proxy, nat dst: {:?}",
            entry.real_dst()
        );

        if !spawn_tcp_proxy_task(
            &self.lifecycle,
            generation,
            &self.tasks,
            Self::connect_to_nat_dst(self.clone(), src_stream, src_abort, entry.clone()),
        ) {
            entry.set_state(TcpNatEntryState::Closed);
            self.engine.remove_entry(entry.id());
        }
    }

    async fn connect_to_nat_dst(
        service: Arc<Self>,
        src_stream: Box<dyn TcpProxyStream>,
        src_abort: Arc<AtomicBool>,
        entry: Arc<TcpNatEntry>,
    ) {
        if service.runtime.should_deny_tcp_proxy(entry.real_dst()) {
            tracing::error!(
                ?entry,
                "nat dst port {} is in running listeners, ignore it",
                entry.real_dst().port()
            );
            entry.set_state(TcpNatEntryState::ClosingSrc);
            src_abort.store(true, Ordering::Release);
            drop(src_stream);
            entry.set_state(TcpNatEntryState::Closed);
            crate::foundation::time::sleep(Duration::from_secs(10)).await;
            service.engine.remove_entry(entry.id());
            return;
        }

        let ctx = TcpProxyConnectContext {
            src: entry.src(),
            real_dst: entry.real_dst(),
            mapped_dst: entry.mapped_dst(),
            admission_generation: entry.admission_generation(),
        };
        let socket_dst = if service.runtime.is_ip_local_virtual_ip(&ctx.real_dst.ip()) {
            std::net::SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), ctx.real_dst.port())
        } else {
            ctx.real_dst
        };
        if service.mode != TcpProxyMode::L4MuxSrc {
            service.runtime.record_tcp_proxy_connect(ctx, socket_dst);
        }

        let dst_abort = Arc::new(AtomicBool::new(false));
        let Ok(dst_stream) = service
            .connector
            .connect_with_context(ctx, socket_dst, dst_abort.clone())
            .await
        else {
            tracing::error!("connect to dst failed: {:?}", entry);
            entry.set_state(TcpNatEntryState::ClosingSrc);
            src_abort.store(true, Ordering::Release);
            drop(src_stream);
            entry.set_state(TcpNatEntryState::Closed);
            crate::foundation::time::sleep(Duration::from_secs(10)).await;
            service.engine.remove_entry(entry.id());
            return;
        };
        let dst_reset = service.connector.reset_signal(&dst_stream);
        let post_fin_drain = service.connector.post_fin_drain_signal(&dst_stream);
        let mut dst_stream: Box<dyn TcpProxyStream> = Box::new(dst_stream);

        tracing::info!(?entry, "tcp connection to dst established");
        if entry.state() == TcpNatEntryState::ConnectingDst {
            entry.set_state(TcpNatEntryState::Connected);
        }

        let (mut tracked_src, src_progress) = ProgressTrackedStream::new(src_stream);
        let copy_ret = tokio::select! {
            ret = copy_bidirectional(&mut tracked_src, dst_stream.as_mut()) => ret,
            () = dst_reset => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "destination mux stream reset while proxy copy backpressured",
            ).into()),
            () = entry.wait_client_rst() => Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "local client sent TCP RST on established L4MuxSrc proxy flow",
            ).into()),
            err = wait_post_fin_drain_stall(post_fin_drain, src_progress) => Err(err.into()),
        };
        tracing::info!(nat_entry = ?entry, ret = ?copy_ret, "nat tcp connection closed");

        let abortive_teardown = copy_ret.is_err();
        if copy_ret.is_ok() {
            entry.set_state(TcpNatEntryState::ClosingSrc);
            let ret = timeout(Duration::from_secs(10), tracked_src.shutdown()).await;
            tracing::info!(nat_entry = ?entry, ret = ?ret, "src tcp stream shutdown");

            entry.set_state(TcpNatEntryState::ClosingDst);
            let ret = timeout(Duration::from_secs(10), dst_stream.shutdown()).await;
            tracing::info!(nat_entry = ?entry, ret = ?ret, "dst tcp stream shutdown");
        } else {
            // Propagate abnormal stream/transport termination via TCP RST rather than
            // graceful FIN so local applications never observe silent truncation as EOF.
            entry.set_state(TcpNatEntryState::ClosingSrc);
            src_abort.store(true, Ordering::Release);
            dst_abort.store(true, Ordering::Release);
        }

        drop(tracked_src);
        drop(dst_stream);
        if abortive_teardown {
            service.engine.record_abortive_src_teardown();
        }

        entry.set_state(TcpNatEntryState::Closed);
        crate::foundation::time::sleep(Duration::from_secs(10)).await;
        service.engine.remove_entry(entry.id());
    }

    fn extract_ipv4_tcp_syn_tuple(
        packet: &ZCPacket,
    ) -> Option<(std::net::SocketAddr, std::net::SocketAddr)> {
        let ip = Ipv4Packet::new_checked(packet.payload()).ok()?;
        if ip.version() != 4
            || ip.next_header() != IpProtocol::Tcp
            || ip.more_frags()
            || ip.frag_offset() != 0
        {
            return None;
        }
        let tcp = TcpPacket::new_checked(ip.payload()).ok()?;
        if !tcp.syn() || tcp.ack() {
            return None;
        }
        Some((
            std::net::SocketAddr::V4(std::net::SocketAddrV4::new(ip.src_addr(), tcp.src_port())),
            std::net::SocketAddr::V4(std::net::SocketAddrV4::new(ip.dst_addr(), tcp.dst_port())),
        ))
    }

    fn is_new_local_source_syn(packet: &ZCPacket, local_ip: std::net::Ipv4Addr) -> bool {
        let Ok(ip) = Ipv4Packet::new_checked(packet.payload()) else {
            return false;
        };
        if ip.version() != 4
            || ip.next_header() != IpProtocol::Tcp
            || ip.more_frags()
            || ip.frag_offset() != 0
            || ip.src_addr() != local_ip
        {
            return false;
        }
        let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
            return false;
        };
        tcp.syn() && !tcp.ack()
    }

    fn is_ipv4_tcp_teardown(packet: &ZCPacket) -> bool {
        let Ok(ip) = Ipv4Packet::new_checked(packet.payload()) else {
            return false;
        };
        if ip.version() != 4
            || ip.next_header() != IpProtocol::Tcp
            || ip.more_frags()
            || ip.frag_offset() != 0
        {
            return false;
        }
        let Ok(tcp) = TcpPacket::new_checked(ip.payload()) else {
            return false;
        };
        tcp.rst() || tcp.fin()
    }

    fn enqueue_overflow(&self, item: PendingProxyIngress, is_teardown: bool) {
        let admitted = {
            let mut g = self.ingress_overflow_buf.lock();
            if !g.open {
                false
            } else if is_teardown {
                if g.teardown_count < TCP_PROXY_INGRESS_TEARDOWN_RESERVE {
                    g.teardown_count += 1;
                    g.queue.push_back(QueuedProxyIngress {
                        item,
                        is_teardown: true,
                    });
                    self.ingress_overflow_in_flight
                        .fetch_add(1, Ordering::AcqRel);
                    true
                } else {
                    false
                }
            } else if g.data_count < TCP_PROXY_INGRESS_OVERFLOW_CAP {
                g.data_count += 1;
                g.queue.push_back(QueuedProxyIngress {
                    item,
                    is_teardown: false,
                });
                self.ingress_overflow_in_flight
                    .fetch_add(1, Ordering::AcqRel);
                true
            } else {
                false
            }
        };
        if admitted {
            self.ingress_overflow_notify.notify_one();
        } else {
            self.ingress_overflow_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn handle_peer_packet_sync(self: &Arc<Self>, mut packet: ZCPacket) -> Option<ZCPacket> {
        let snapshot = self.runtime.proxy_runtime_snapshot();
        // Defer collision-aware fake-IP scanning until a relevant new local-source SYN arrives.
        let fake_local_ipv4 = if snapshot.smoltcp_enabled {
            None
        } else {
            snapshot.local_inet.and_then(|inet| {
                if !Self::is_new_local_source_syn(&packet, inet.address()) {
                    return None;
                }
                TcpProxyEngine::select_fake_local_ipv4(&inet, |ip| {
                    self.peer_manager.has_known_peer_ipv4(ip)
                })
            })
        };
        let peer_ctx = TcpProxyPeerContext {
            local_inet: snapshot.local_inet,
            virtual_ipv4: snapshot.virtual_ipv4,
            fake_local_ipv4,
            local_port: self.engine.local_port(),
            enable_exit_node: snapshot.enable_exit_node,
            no_tun: snapshot.no_tun,
            smoltcp_enabled: snapshot.smoltcp_enabled,
        };
        let is_l4_mux_src_pkt = packet.peer_manager_header().is_some_and(|hdr| {
            !hdr.is_no_proxy()
                && hdr.packet_type == crate::packet::PacketType::DataWithL4MuxSrcModified as u8
                && hdr.from_peer_id == hdr.to_peer_id
        });
        let action = if self.mode == TcpProxyMode::L4MuxSrc
            && is_l4_mux_src_pkt
            && let Some((src, dst)) = Self::extract_ipv4_tcp_syn_tuple(&packet)
        {
            let generation = packet.l4_mux_tun_generation()?;
            self.runtime
                .with_valid_l4_mux_syn_release(src, dst, generation, &mut || {
                    self.engine
                        .try_handle_peer_packet(self.mode, &mut packet, peer_ctx)
                })?
        } else {
            self.engine
                .try_handle_peer_packet(self.mode, &mut packet, peer_ctx)
        };
        match action {
            TcpProxyPacketAction::Handled { new_syn: _ } => {}
            TcpProxyPacketAction::Drop => return None,
            TcpProxyPacketAction::Pass => return Some(packet),
        }

        let is_teardown = Self::is_ipv4_tcp_teardown(&packet);

        // Never await bounded NIC/smoltcp channels directly inside PeerPacketRouter so a
        // full consumer queue cannot stall unrelated peer control frames (e.g. L4Mux credit/RST).
        if snapshot.smoltcp_enabled {
            #[cfg(feature = "proxy-smoltcp-stack")]
            {
                if self.ingress_overflow_in_flight.load(Ordering::Acquire) > 0 {
                    self.enqueue_overflow(PendingProxyIngress::SmolTcp(packet), is_teardown);
                } else {
                    let stack = self.smoltcp_stack.lock().clone();
                    match stack {
                        Some(stack) => match stack.try_send_ingress(packet) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(packet)) => {
                                self.enqueue_overflow(
                                    PendingProxyIngress::SmolTcp(packet),
                                    is_teardown,
                                );
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                tracing::error!("smoltcp ingress channel is closed");
                            }
                        },
                        None => {
                            tracing::error!("smoltcp stack is not started");
                        }
                    }
                }
            }

            #[cfg(not(feature = "proxy-smoltcp-stack"))]
            tracing::error!("smoltcp packet received but proxy-smoltcp-stack is disabled");
        } else {
            let host_pkt = HostPacket::from_core_packet(packet);
            if self.ingress_overflow_in_flight.load(Ordering::Acquire) > 0 {
                self.enqueue_overflow(PendingProxyIngress::Nic(host_pkt), is_teardown);
            } else {
                match self.peer_manager.get_nic_channel().try_send(host_pkt) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(host_pkt)) => {
                        self.enqueue_overflow(PendingProxyIngress::Nic(host_pkt), is_teardown);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        tracing::error!("send to nic failed: channel closed");
                    }
                }
            }
        }

        None
    }

    #[cfg(feature = "proxy-smoltcp-stack")]
    async fn handle_smoltcp_packet(&self, packet: ZCPacket) {
        let stack = self.smoltcp_stack.lock().clone();
        let Some(stack) = stack else {
            tracing::error!("smoltcp stack is not started");
            return;
        };
        if let Err(err) = stack.send_ingress(packet).await {
            tracing::error!(?err, "send to smoltcp stack failed");
        }
    }

    fn handle_nic_packet_sync(&self, packet: &mut ZCPacket) -> bool {
        let snapshot = self.runtime.proxy_runtime_snapshot();
        self.engine.try_process_packet_from_nic(
            packet,
            TcpProxyNicContext {
                local_inet: snapshot.local_inet,
                local_port: self.engine.local_port(),
                my_peer_id: self.peer_manager.my_peer_id(),
            },
        )
    }

    async fn handle_nic_packet(&self, packet: &mut ZCPacket) -> bool {
        self.handle_nic_packet_sync(packet)
    }
}

async fn copy_bidirectional(
    src: &mut dyn TcpProxyStream,
    dst: &mut dyn TcpProxyStream,
) -> Result<(), ProxyRuntimeError> {
    // Forward EOF to the opposite writer while continuing to relay its reply.
    // Returning on the first EOF would discard responses to half-closed requests.
    tokio::io::copy_bidirectional_with_sizes(src, dst, 65_536, 65_536).await?;
    Ok(())
}

impl<R: TcpProxyRuntime + 'static, F: VirtualTcpListenerFactory, C: TcpProxyDestinationConnector>
    Drop for TcpProxyService<R, F, C>
{
    fn drop(&mut self) {
        self.stop();
    }
}

struct TcpProxyServiceFilter<
    R: TcpProxyRuntime + 'static,
    F: VirtualTcpListenerFactory,
    C: TcpProxyDestinationConnector,
> {
    service: Weak<TcpProxyService<R, F, C>>,
}

#[async_trait::async_trait]
impl<R: TcpProxyRuntime + 'static, F: VirtualTcpListenerFactory, C: TcpProxyDestinationConnector>
    PeerPacketFilter for TcpProxyServiceFilter<R, F, C>
{
    fn try_process_packet_from_peer_sync(
        &self,
        packet: ZCPacket,
    ) -> Result<PeerPacketFilterResult, ZCPacket> {
        let Some(service) = self.service.upgrade() else {
            return Ok(PeerPacketFilterResult::Pass(packet));
        };
        Ok(service.handle_peer_packet_sync(packet).into())
    }

    async fn try_process_packet_from_peer(&self, packet: ZCPacket) -> PeerPacketFilterResult {
        let Some(service) = self.service.upgrade() else {
            return PeerPacketFilterResult::Pass(packet);
        };
        service.handle_peer_packet_sync(packet).into()
    }
}

#[async_trait::async_trait]
impl<R: TcpProxyRuntime + 'static, F: VirtualTcpListenerFactory, C: TcpProxyDestinationConnector>
    NicPacketFilter for TcpProxyServiceFilter<R, F, C>
{
    fn try_restore_synthetic_listener_reply_pre_acl(&self, data: &mut ZCPacket) -> bool {
        self.service
            .upgrade()
            .is_some_and(|service| service.handle_nic_packet_sync(data))
    }

    async fn try_process_packet_from_nic(&self, mut packet: ZCPacket) -> Option<ZCPacket> {
        if let Some(service) = self.service.upgrade() {
            service.handle_nic_packet(&mut packet).await;
        }
        Some(packet)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tokio::io::AsyncReadExt;

    async fn response_after_half_close(source_closes_first: bool, request_size: usize) {
        // Small buffers force the relay to make progress in both directions;
        // the response is deliberately larger than either relay buffer.
        let (mut client, mut src) = tokio::io::duplex(64);
        let (mut dst, mut server) = tokio::io::duplex(64);
        let request = vec![0x35; request_size];
        let response = vec![0xa7; 64 * 1024];
        let relay = async {
            if source_closes_first {
                copy_bidirectional(&mut src, &mut dst).await
            } else {
                copy_bidirectional(&mut dst, &mut src).await
            }
            .unwrap();
        };
        let requester = async {
            client.write_all(&request).await.unwrap();
            client.shutdown().await.unwrap();
            let mut received = Vec::new();
            client.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, response);
        };
        let responder = async {
            let mut received = Vec::new();
            server.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, request);
            server.write_all(&response).await.unwrap();
            server.shutdown().await.unwrap();
        };
        timeout(Duration::from_secs(5), async {
            tokio::join!(relay, requester, responder);
        })
        .await
        .expect("half-closed relay did not finish");
    }

    #[tokio::test]
    async fn source_half_close_preserves_response() {
        for request_size in [0, 32 * 1024] {
            response_after_half_close(true, request_size).await;
        }
    }

    #[tokio::test]
    async fn destination_half_close_preserves_response() {
        for request_size in [0, 32 * 1024] {
            response_after_half_close(false, request_size).await;
        }
    }

    struct DropSignal(Arc<AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    fn pending_task(dropped: Arc<AtomicBool>) -> impl Future<Output = ()> + Send + 'static {
        let signal = DropSignal(dropped);
        async move {
            let _signal = signal;
            std::future::pending::<()>().await;
        }
    }

    #[tokio::test]
    async fn stop_fence_linearizes_task_registration() {
        let lifecycle = AtomicU64::new(1);
        let tasks = Mutex::new(JoinSet::new());
        let accepted_dropped = Arc::new(AtomicBool::new(false));

        assert!(spawn_tcp_proxy_task(
            &lifecycle,
            1,
            &tasks,
            pending_task(accepted_dropped.clone()),
        ));
        lifecycle.store(2, Ordering::Release);
        let mut stopping = std::mem::take(&mut *tasks.lock());
        stopping.shutdown().await;
        assert!(accepted_dropped.load(Ordering::Acquire));

        lifecycle.store(3, Ordering::Release);

        let rejected_dropped = Arc::new(AtomicBool::new(false));
        assert!(!spawn_tcp_proxy_task(
            &lifecycle,
            1,
            &tasks,
            pending_task(rejected_dropped.clone()),
        ));
        assert!(rejected_dropped.load(Ordering::Acquire));

        let current_dropped = Arc::new(AtomicBool::new(false));
        assert!(spawn_tcp_proxy_task(
            &lifecycle,
            3,
            &tasks,
            pending_task(current_dropped.clone()),
        ));
        let mut current = std::mem::take(&mut *tasks.lock());
        current.shutdown().await;
        assert!(current_dropped.load(Ordering::Acquire));
    }

    struct TestProxyRuntime {
        local_inet: cidr::Ipv4Inet,
    }

    impl crate::gateway::proxy::traits::ProxyRuntimeInfo for TestProxyRuntime {
        fn proxy_runtime_snapshot(&self) -> crate::gateway::proxy::traits::ProxyRuntimeSnapshot {
            crate::gateway::proxy::traits::ProxyRuntimeSnapshot {
                local_inet: Some(self.local_inet),
                virtual_ipv4: Some(self.local_inet.address()),
                no_tun: false,
                enable_exit_node: false,
                smoltcp_enabled: false,
                latency_first: false,
            }
        }

        fn is_ip_local_virtual_ip(&self, ip: &std::net::IpAddr) -> bool {
            *ip == std::net::IpAddr::V4(self.local_inet.address())
        }
    }

    impl TcpProxyRuntime for TestProxyRuntime {
        fn should_deny_tcp_proxy(&self, _dst: std::net::SocketAddr) -> bool {
            false
        }

        fn record_tcp_proxy_connect(
            &self,
            _ctx: TcpProxyConnectContext,
            _socket_dst: std::net::SocketAddr,
        ) {
        }
    }

    struct DummyListenerFactory;
    struct DummyListener;

    #[async_trait::async_trait]
    impl VirtualTcpListener for DummyListener {
        type Socket = DummyVirtualTcpSocket;

        fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
            Ok("127.0.0.1:8902".parse().unwrap())
        }

        async fn accept(&self) -> std::io::Result<(Self::Socket, std::net::SocketAddr)> {
            std::future::pending().await
        }
    }

    struct DummyVirtualTcpSocket(tokio::io::DuplexStream);
    impl tokio::io::AsyncRead for DummyVirtualTcpSocket {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }
    impl tokio::io::AsyncWrite for DummyVirtualTcpSocket {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }
    impl crate::socket::tcp::VirtualTcpSocket for DummyVirtualTcpSocket {
        fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
            Ok("127.0.0.1:1".parse().unwrap())
        }
        fn peer_addr(&self) -> std::io::Result<std::net::SocketAddr> {
            Ok("127.0.0.1:2".parse().unwrap())
        }
    }

    #[async_trait::async_trait]
    impl VirtualTcpListenerFactory for DummyListenerFactory {
        type Listener = DummyListener;

        async fn bind_tcp(
            &self,
            _options: TcpListenOptions,
        ) -> anyhow::Result<Arc<Self::Listener>> {
            Ok(Arc::new(DummyListener))
        }
    }

    struct DummyL4MuxConnector;

    #[async_trait::async_trait]
    impl TcpProxyDestinationConnector for DummyL4MuxConnector {
        type DstStream = tokio::io::DuplexStream;

        async fn connect(
            &self,
            _src: std::net::SocketAddr,
            _dst: std::net::SocketAddr,
        ) -> anyhow::Result<Self::DstStream> {
            anyhow::bail!("unused")
        }

        fn proxy_mode(&self) -> TcpProxyMode {
            TcpProxyMode::L4MuxSrc
        }
    }

    fn make_ipv4_tcp_packet(
        src: std::net::SocketAddrV4,
        dst: std::net::SocketAddrV4,
        syn: bool,
        ack: bool,
    ) -> ZCPacket {
        make_ipv4_tcp_packet_flags(src, dst, syn, ack, false)
    }

    fn make_ipv4_tcp_packet_flags(
        src: std::net::SocketAddrV4,
        dst: std::net::SocketAddrV4,
        syn: bool,
        ack: bool,
        rst: bool,
    ) -> ZCPacket {
        use smoltcp::wire::{IPV4_HEADER_LEN, IpAddress, TCP_HEADER_LEN};

        let mut raw = [0u8; IPV4_HEADER_LEN + TCP_HEADER_LEN];
        {
            let mut ip = Ipv4Packet::new_unchecked(&mut raw[..]);
            ip.set_version(4);
            ip.set_header_len(IPV4_HEADER_LEN as u8);
            ip.set_total_len((IPV4_HEADER_LEN + TCP_HEADER_LEN) as u16);
            ip.set_hop_limit(64);
            ip.set_next_header(IpProtocol::Tcp);
            ip.set_src_addr(*src.ip());
            ip.set_dst_addr(*dst.ip());
            {
                let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
                tcp.set_src_port(src.port());
                tcp.set_dst_port(dst.port());
                tcp.set_header_len(TCP_HEADER_LEN as u8);
                tcp.set_syn(syn);
                tcp.set_ack(ack);
                tcp.set_rst(rst);
                tcp.fill_checksum(&IpAddress::Ipv4(*src.ip()), &IpAddress::Ipv4(*dst.ip()));
            }
            ip.fill_checksum();
        }
        ZCPacket::new_with_payload(&raw)
    }

    struct DropTrackStream {
        inner: tokio::io::DuplexStream,
        dropped: Arc<AtomicBool>,
    }

    impl Drop for DropTrackStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    impl tokio::io::AsyncRead for DropTrackStream {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl tokio::io::AsyncWrite for DropTrackStream {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn tcp_proxy_service_saturated_nic_channel_does_not_block_peer_packet_filter() {
        use crate::config::peers::{HostRoutingPolicy, PeerRuntimeConfig};
        use crate::config::{CoreConfig, NetworkIdentity, NodeConfig};
        use crate::peers::peer_manager::PortablePeerManagerConfig;
        use crate::proto::common::{PeerFeatureFlag, StunInfo};

        struct TrackingL4MuxConnector {
            dst_abort: Mutex<Option<Arc<AtomicBool>>>,
            dst_dropped: Arc<AtomicBool>,
            peer_hold: Mutex<Option<tokio::io::DuplexStream>>,
        }

        #[async_trait::async_trait]
        impl TcpProxyDestinationConnector for TrackingL4MuxConnector {
            type DstStream = DropTrackStream;

            async fn connect(
                &self,
                _src: std::net::SocketAddr,
                _dst: std::net::SocketAddr,
            ) -> anyhow::Result<Self::DstStream> {
                anyhow::bail!("use connect_with_context")
            }

            async fn connect_with_context(
                &self,
                _ctx: TcpProxyConnectContext,
                _socket_dst: std::net::SocketAddr,
                abort_on_drop: Arc<AtomicBool>,
            ) -> anyhow::Result<Self::DstStream> {
                let (a, b) = tokio::io::duplex(4096);
                *self.dst_abort.lock() = Some(abort_on_drop);
                *self.peer_hold.lock() = Some(b);
                Ok(DropTrackStream {
                    inner: a,
                    dropped: self.dst_dropped.clone(),
                })
            }

            fn proxy_mode(&self) -> TcpProxyMode {
                TcpProxyMode::L4MuxSrc
            }
        }

        let (nic_tx, _nic_rx) = mpsc::channel(1);
        nic_tx
            .send(HostPacket::copy_from_payload(b"full"))
            .await
            .unwrap();

        let local_inet: cidr::Ipv4Inet = "198.51.100.1/24".parse().unwrap();
        let mut core_cfg = CoreConfig {
            node: NodeConfig {
                peer_id: Some(11),
                network_name: "tcp-proxy-sat".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        core_cfg.routes.ipv4 = Some(crate::config::IpPrefix {
            address: std::net::IpAddr::V4(local_inet.address()),
            prefix_len: local_inet.network_length(),
        });
        let pm = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(PeerRuntimeConfig {
                    core: core_cfg,
                    network_identity: NetworkIdentity {
                        network_name: "tcp-proxy-sat".to_owned(),
                        network_secret: Some("secret".to_owned()),
                        network_secret_digest: None,
                    },
                    stun_info: StunInfo::default(),
                    feature_flags: PeerFeatureFlag::default(),
                    secure_mode: None,
                    host_routing: HostRoutingPolicy::default(),
                }),
                nic_tx,
            )
            .unwrap(),
        );
        let dst_dropped = Arc::new(AtomicBool::new(false));
        let connector = Arc::new(TrackingL4MuxConnector {
            dst_abort: Mutex::new(None),
            dst_dropped: dst_dropped.clone(),
            peer_hold: Mutex::new(None),
        });
        let service = TcpProxyService::new_with_socket_context(
            pm.clone(),
            Arc::new(TestProxyRuntime { local_inet }),
            Arc::new(DummyListenerFactory),
            connector.clone(),
            Arc::new(ProxyCidrTable::new()),
            SocketContext::default(),
        );
        service.start(false).await.unwrap();
        let filter = TcpProxyServiceFilter {
            service: Arc::downgrade(&service),
        };
        let my_id = pm.my_peer_id();

        // Establish one active L4MuxSrc flow whose copy task is running in connect_to_nat_dst.
        let est_src = std::net::SocketAddrV4::new(local_inet.address(), 39_999);
        let est_dst: std::net::SocketAddrV4 = "198.51.100.2:443".parse().unwrap();
        let mut est_syn = make_ipv4_tcp_packet(est_src, est_dst, true, false);
        est_syn.set_l4_mux_tun_generation(std::num::NonZeroU64::new(1));
        est_syn.fill_peer_manager_hdr(
            my_id,
            my_id,
            crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
        );
        assert_eq!(
            service.engine().try_handle_peer_packet(
                TcpProxyMode::L4MuxSrc,
                &mut est_syn,
                TcpProxyPeerContext {
                    local_inet: Some(local_inet),
                    virtual_ipv4: Some(local_inet.address()),
                    fake_local_ipv4: Some(std::net::Ipv4Addr::new(198, 51, 100, 250)),
                    local_port: service.engine().local_port(),
                    enable_exit_node: false,
                    no_tun: false,
                    smoltcp_enabled: false,
                },
            ),
            TcpProxyPacketAction::Handled { new_syn: true }
        );
        let est_translated_src = {
            let ip = Ipv4Packet::new_checked(est_syn.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            std::net::SocketAddr::V4(std::net::SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
        };
        let est_entry = service
            .engine()
            .accept_connection(est_translated_src, Some(local_inet))
            .expect("established flow accept_connection");
        let (src_stream, _src_peer) = tokio::io::duplex(4096);
        let src_abort = Arc::new(AtomicBool::new(false));
        let copy_task = tokio::spawn(TcpProxyService::connect_to_nat_dst(
            service.clone(),
            Box::new(src_stream),
            src_abort.clone(),
            est_entry.clone(),
        ));
        timeout(Duration::from_secs(2), async {
            while est_entry.state() != TcpNatEntryState::Connected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("established L4MuxSrc flow must reach Connected");

        // Saturate both the 1-slot NIC channel and the 256-slot data overflow queue via the actual
        // PeerPacketFilter without ever blocking PeerPacketRouter.
        timeout(Duration::from_secs(2), async {
            for port in 40_000u16..40_300u16 {
                let mut pkt = make_ipv4_tcp_packet(
                    std::net::SocketAddrV4::new(local_inet.address(), port),
                    "198.51.100.2:443".parse().unwrap(),
                    true,
                    false,
                );
                pkt.set_l4_mux_tun_generation(std::num::NonZeroU64::new(port as u64));
                pkt.fill_peer_manager_hdr(
                    my_id,
                    my_id,
                    crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
                );
                let res = filter.try_process_packet_from_peer(pkt).await;
                assert!(matches!(res, PeerPacketFilterResult::Consumed));
            }
        })
        .await
        .expect("saturated NIC channel must never block TcpProxyServiceFilter");
        let drops_before_rst = service.ingress_overflow_drops();
        assert!(
            drops_before_rst > 0,
            "overflowing 300 packets into 256-slot queue must record drops instead of blocking"
        );

        // H3: Inject a post-claim client RST for the established flow while NIC egress AND all
        // 256 data overflow slots remain completely saturated and unread. The RST MUST enter
        // the teardown reserve without dropping AND immediately tear down the mux dst_stream!
        let mut est_rst = make_ipv4_tcp_packet_flags(est_src, est_dst, false, false, true);
        est_rst.set_l4_mux_tun_generation(std::num::NonZeroU64::new(1));
        est_rst.fill_peer_manager_hdr(
            my_id,
            my_id,
            crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
        );
        let res = filter.try_process_packet_from_peer(est_rst).await;
        assert!(matches!(res, PeerPacketFilterResult::Consumed));
        assert_eq!(
            service.ingress_overflow_drops(),
            drops_before_rst,
            "established-flow RST must use teardown reserve instead of being dropped"
        );
        timeout(Duration::from_secs(2), async {
            while !dst_dropped.load(Ordering::Acquire)
                || est_entry.state() != TcpNatEntryState::Closed
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(
            "established L4MuxSrc flow must abort and drop dst_stream immediately on client RST even under saturated NIC ingress",
        );
        assert!(src_abort.load(Ordering::Acquire));
        assert!(
            connector
                .dst_abort
                .lock()
                .as_ref()
                .unwrap()
                .load(Ordering::Acquire)
        );
        copy_task.abort();
        service.stop_and_wait().await;
    }

    #[tokio::test]
    async fn tcp_proxy_pre_acl_restores_synthetic_listener_reply_under_strict_outbound_acl() {
        use crate::config::peers::{HostRoutingPolicy, PeerRuntimeConfig};
        use crate::config::{CoreConfig, NetworkIdentity, NodeConfig};
        use crate::peers::peer_manager::PortablePeerManagerConfig;
        use crate::proto::common::{PeerFeatureFlag, StunInfo};
        use easytier_proto::acl::{Acl, AclV1, Action, Chain, ChainType, Protocol, Rule};

        let (nic_tx, mut nic_rx) = mpsc::channel(16);
        let local_inet: cidr::Ipv4Inet = "198.51.100.1/24".parse().unwrap();
        let mut core_cfg = CoreConfig {
            node: NodeConfig {
                peer_id: Some(22),
                network_name: "tcp-proxy-acl".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        core_cfg.routes.ipv4 = Some(crate::config::IpPrefix {
            address: std::net::IpAddr::V4(local_inet.address()),
            prefix_len: local_inet.network_length(),
        });
        let pm = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(PeerRuntimeConfig {
                    core: core_cfg,
                    network_identity: NetworkIdentity {
                        network_name: "tcp-proxy-acl".to_owned(),
                        network_secret: Some("secret".to_owned()),
                        network_secret_digest: None,
                    },
                    stun_info: StunInfo::default(),
                    feature_flags: PeerFeatureFlag::default(),
                    secure_mode: None,
                    host_routing: HostRoutingPolicy::default(),
                }),
                nic_tx,
            )
            .unwrap(),
        );
        // Strict outbound ACL: allow ONLY TCP 198.51.100.1 -> 198.51.100.2:443 (stateful),
        // default-drop everything else (including synthetic local_ip:8902 -> fake_ip:port).
        let strict_acl = Acl {
            acl_v1: Some(AclV1 {
                chains: vec![
                    Chain {
                        name: "strict-out".to_owned(),
                        chain_type: ChainType::Outbound as i32,
                        default_action: Action::Drop as i32,
                        enabled: true,
                        rules: vec![Rule {
                            name: "allow-https".to_owned(),
                            enabled: true,
                            protocol: Protocol::Tcp as i32,
                            ports: vec!["443".to_owned()],
                            source_ips: vec!["198.51.100.1/32".to_owned()],
                            destination_ips: vec!["198.51.100.2/32".to_owned()],
                            action: Action::Allow as i32,
                            stateful: true,
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    Chain {
                        name: "strict-in".to_owned(),
                        chain_type: ChainType::Inbound as i32,
                        default_action: Action::Drop as i32,
                        enabled: true,
                        rules: vec![],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
        };
        pm.acl_filter().reload_rules(Some(&strict_acl));

        let service = TcpProxyService::new_with_socket_context(
            pm.clone(),
            Arc::new(TestProxyRuntime { local_inet }),
            Arc::new(DummyListenerFactory),
            Arc::new(DummyL4MuxConnector),
            Arc::new(ProxyCidrTable::new()),
            SocketContext::default(),
        );
        service.start(true).await.unwrap();
        let my_id = pm.my_peer_id();
        let client_addr: std::net::SocketAddrV4 = "198.51.100.1:51234".parse().unwrap();
        let remote_addr: std::net::SocketAddrV4 = "198.51.100.2:443".parse().unwrap();

        // 1. Original outbound SYN passes strict outbound ACL and creates stateful session.
        let mut orig_syn = make_ipv4_tcp_packet(client_addr, remote_addr, true, false);
        orig_syn.fill_peer_manager_hdr(my_id, 0, crate::packet::PacketType::Data as u8);
        assert!(
            pm.run_nic_packet_process_pipeline_for_test(orig_syn)
                .await
                .is_some(),
            "authorized outbound SYN must pass strict outbound ACL"
        );

        // 2. Establish L4MuxSrc NAT entry via handle_peer_packet_sync to obtain synthetic tuple.
        let mut peer_syn = make_ipv4_tcp_packet(client_addr, remote_addr, true, false);
        peer_syn.set_l4_mux_tun_generation(std::num::NonZeroU64::new(1));
        peer_syn.fill_peer_manager_hdr(
            my_id,
            my_id,
            crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
        );
        assert!(service.handle_peer_packet_sync(peer_syn).is_none());
        let delivered_to_nic = nic_rx.try_recv().expect("rewritten SYN delivered to NIC");
        let syn_ip = Ipv4Packet::new_checked(delivered_to_nic.payload()).unwrap();
        let syn_tcp = TcpPacket::new_checked(syn_ip.payload()).unwrap();
        let translated_src = std::net::SocketAddrV4::new(syn_ip.src_addr(), syn_tcp.src_port());

        // 3. Local synthetic listener replies (local_ip:8902 -> fake_ip:translated_port).
        //    Pre-ACL restoration MUST rewrite it back to (198.51.100.2:443 -> 198.51.100.1:51234)
        //    before ACL evaluation so strict outbound/inbound ACL permits the stateful reply!
        let mut syn_ack = make_ipv4_tcp_packet(
            std::net::SocketAddrV4::new(local_inet.address(), service.engine().local_port()),
            translated_src,
            true,
            true,
        );
        syn_ack.fill_peer_manager_hdr(my_id, 0, crate::packet::PacketType::Data as u8);
        let out = pm
            .run_nic_packet_process_pipeline_for_test(syn_ack)
            .await
            .expect("synthetic listener SYN|ACK must be restored before ACL and permitted");
        let hdr = out.peer_manager_header().unwrap();
        assert!(hdr.is_no_proxy());
        assert_eq!(hdr.to_peer_id.get(), my_id);
        let ip = Ipv4Packet::new_checked(out.payload()).unwrap();
        let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
        assert_eq!(ip.src_addr(), *remote_addr.ip());
        assert_eq!(ip.dst_addr(), *client_addr.ip());
        assert_eq!(tcp.src_port(), remote_addr.port());
        assert_eq!(tcp.dst_port(), client_addr.port());

        service.stop_and_wait().await;
    }

    #[tokio::test]
    async fn backpressured_src_write_aborts_immediately_on_dst_reset_without_src_progress() {
        use crate::config::peers::{HostRoutingPolicy, PeerRuntimeConfig};
        use crate::config::{CoreConfig, NetworkIdentity, NodeConfig};
        use crate::peers::peer_manager::PortablePeerManagerConfig;
        use crate::proto::common::{PeerFeatureFlag, StunInfo};

        struct BlockedWriteProxyStream {
            abort_flag: Arc<AtomicBool>,
            dropped: Arc<AtomicBool>,
            aborted_on_drop: Arc<AtomicBool>,
            first_nonempty_write_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        }

        impl Drop for BlockedWriteProxyStream {
            fn drop(&mut self) {
                self.aborted_on_drop
                    .store(self.abort_flag.load(Ordering::Acquire), Ordering::Release);
                self.dropped.store(true, Ordering::Release);
            }
        }

        impl tokio::io::AsyncRead for BlockedWriteProxyStream {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Pending
            }
        }

        impl tokio::io::AsyncWrite for BlockedWriteProxyStream {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                if !buf.is_empty()
                    && let Some(tx) = self.first_nonempty_write_tx.lock().take()
                {
                    let _ = tx.send(());
                }
                // Permanently backpressured: can NEVER make progress until cancelled.
                std::task::Poll::Pending
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }

        struct ResettableDstConnector {
            dst_stream: Mutex<Option<tokio::io::DuplexStream>>,
            reset_flag: Arc<AtomicBool>,
            reset_notify: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl TcpProxyDestinationConnector for ResettableDstConnector {
            type DstStream = tokio::io::DuplexStream;

            async fn connect(
                &self,
                _src: std::net::SocketAddr,
                _dst: std::net::SocketAddr,
            ) -> anyhow::Result<Self::DstStream> {
                anyhow::bail!("use connect_with_context")
            }

            async fn connect_with_context(
                &self,
                _ctx: TcpProxyConnectContext,
                _socket_dst: std::net::SocketAddr,
                _abort_on_drop: Arc<AtomicBool>,
            ) -> anyhow::Result<Self::DstStream> {
                self.dst_stream
                    .lock()
                    .take()
                    .ok_or_else(|| anyhow::anyhow!("stream already taken"))
            }

            fn reset_signal(
                &self,
                _dst: &Self::DstStream,
            ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
                let flag = self.reset_flag.clone();
                let notify = self.reset_notify.clone();
                Box::pin(async move {
                    loop {
                        let notified = notify.notified();
                        if flag.load(Ordering::Acquire) {
                            return;
                        }
                        notified.await;
                    }
                })
            }

            fn proxy_mode(&self) -> TcpProxyMode {
                TcpProxyMode::L4MuxSrc
            }
        }

        let (nic_tx, _nic_rx) = mpsc::channel(16);
        let local_inet: cidr::Ipv4Inet = "198.51.100.1/24".parse().unwrap();
        let mut core_cfg = CoreConfig {
            node: NodeConfig {
                peer_id: Some(33),
                network_name: "tcp-proxy-bp".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        core_cfg.routes.ipv4 = Some(crate::config::IpPrefix {
            address: std::net::IpAddr::V4(local_inet.address()),
            prefix_len: local_inet.network_length(),
        });
        let pm = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(PeerRuntimeConfig {
                    core: core_cfg,
                    network_identity: NetworkIdentity {
                        network_name: "tcp-proxy-bp".to_owned(),
                        network_secret: Some("secret".to_owned()),
                        network_secret_digest: None,
                    },
                    stun_info: StunInfo::default(),
                    feature_flags: PeerFeatureFlag::default(),
                    secure_mode: None,
                    host_routing: HostRoutingPolicy::default(),
                }),
                nic_tx,
            )
            .unwrap(),
        );
        let (dst_a, mut dst_peer) = tokio::io::duplex(64 * 1024);
        let reset_flag = Arc::new(AtomicBool::new(false));
        let reset_notify = Arc::new(Notify::new());
        let connector = Arc::new(ResettableDstConnector {
            dst_stream: Mutex::new(Some(dst_a)),
            reset_flag: reset_flag.clone(),
            reset_notify: reset_notify.clone(),
        });
        let service = TcpProxyService::new_with_socket_context(
            pm.clone(),
            Arc::new(TestProxyRuntime { local_inet }),
            Arc::new(DummyListenerFactory),
            connector,
            Arc::new(ProxyCidrTable::new()),
            SocketContext::default(),
        );
        service.start(false).await.unwrap();

        let my_id = pm.my_peer_id();
        let client_addr = std::net::SocketAddrV4::new(local_inet.address(), 42_000);
        let remote_addr: std::net::SocketAddrV4 = "198.51.100.2:443".parse().unwrap();
        let mut syn = make_ipv4_tcp_packet(client_addr, remote_addr, true, false);
        syn.set_l4_mux_tun_generation(std::num::NonZeroU64::new(7));
        syn.fill_peer_manager_hdr(
            my_id,
            my_id,
            crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
        );
        assert_eq!(
            service.engine().try_handle_peer_packet(
                TcpProxyMode::L4MuxSrc,
                &mut syn,
                TcpProxyPeerContext {
                    local_inet: Some(local_inet),
                    virtual_ipv4: Some(local_inet.address()),
                    fake_local_ipv4: Some(std::net::Ipv4Addr::new(198, 51, 100, 250)),
                    local_port: service.engine().local_port(),
                    enable_exit_node: false,
                    no_tun: false,
                    smoltcp_enabled: false,
                },
            ),
            TcpProxyPacketAction::Handled { new_syn: true }
        );
        let translated_src = {
            let ip = Ipv4Packet::new_checked(syn.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            std::net::SocketAddr::V4(std::net::SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
        };
        let entry = service
            .engine()
            .accept_connection(translated_src, Some(local_inet))
            .unwrap();
        let src_abort = Arc::new(AtomicBool::new(false));
        let src_dropped = Arc::new(AtomicBool::new(false));
        let src_aborted_on_drop = Arc::new(AtomicBool::new(false));
        let (first_write_tx, first_write_rx) = tokio::sync::oneshot::channel();
        let src_stream = BlockedWriteProxyStream {
            abort_flag: src_abort.clone(),
            dropped: src_dropped.clone(),
            aborted_on_drop: src_aborted_on_drop.clone(),
            first_nonempty_write_tx: Mutex::new(Some(first_write_tx)),
        };
        let copy_task = tokio::spawn(TcpProxyService::connect_to_nat_dst(
            service.clone(),
            Box::new(src_stream),
            src_abort.clone(),
            entry.clone(),
        ));
        timeout(Duration::from_secs(2), async {
            while entry.state() != TcpNatEntryState::Connected {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("flow must reach Connected");

        // Feed data into dst_stream and deterministically await the first non-empty
        // poll_write returning Poll::Pending before triggering destination reset.
        dst_peer.write_all(&vec![0x33u8; 16 * 1024]).await.unwrap();
        timeout(Duration::from_secs(2), first_write_rx)
            .await
            .expect("copy task must enter BlockedWriteProxyStream::poll_write with non-empty data before reset")
            .expect("first_nonempty_write_tx dropped unexpectedly");
        assert!(!src_dropped.load(Ordering::Acquire));
        assert_eq!(
            service.engine().active_connected_and_aborted_counts(),
            (1, 0)
        );

        // Signal destination mux reset while src_stream.poll_write makes zero progress.
        reset_flag.store(true, Ordering::Release);
        reset_notify.notify_waiters();
        timeout(Duration::from_secs(1), async {
            while !src_dropped.load(Ordering::Acquire) || entry.state() != TcpNatEntryState::Closed
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect(
            "connect_to_nat_dst must abort and drop permanently backpressured src_stream immediately on dst_reset",
        );
        assert!(src_aborted_on_drop.load(Ordering::Acquire));
        assert_eq!(
            service.engine().active_connected_and_aborted_counts(),
            (0, 1)
        );
        copy_task.abort();
        service.stop_and_wait().await;
    }

    #[tokio::test]
    async fn saturated_destination_nic_channel_preserves_client_facing_rst_kernel_and_smoltcp() {
        use crate::config::peers::{HostRoutingPolicy, PeerRuntimeConfig};
        use crate::config::{CoreConfig, NetworkIdentity, NodeConfig};
        use crate::peers::peer_manager::PortablePeerManagerConfig;
        use crate::proto::common::{PeerFeatureFlag, StunInfo};
        use easytier_proto::acl::{Acl, AclV1, Action, Chain, ChainType, Protocol, Rule};
        use smoltcp::wire::{IPV4_HEADER_LEN, IpAddress, TCP_HEADER_LEN, TcpSeqNumber};

        fn build_strict_acl() -> Acl {
            Acl {
                acl_v1: Some(AclV1 {
                    chains: vec![
                        Chain {
                            name: "strict-out".to_owned(),
                            chain_type: ChainType::Outbound as i32,
                            default_action: Action::Drop as i32,
                            enabled: true,
                            rules: vec![Rule {
                                name: "allow-https".to_owned(),
                                enabled: true,
                                protocol: Protocol::Tcp as i32,
                                ports: vec!["443".to_owned()],
                                source_ips: vec!["198.51.100.1/32".to_owned()],
                                destination_ips: vec!["198.51.100.2/32".to_owned()],
                                action: Action::Allow as i32,
                                stateful: true,
                                ..Default::default()
                            }],
                            ..Default::default()
                        },
                        Chain {
                            name: "strict-in".to_owned(),
                            chain_type: ChainType::Inbound as i32,
                            default_action: Action::Drop as i32,
                            enabled: true,
                            rules: vec![],
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
            }
        }

        fn make_tcp_seg(
            src: std::net::SocketAddrV4,
            dst: std::net::SocketAddrV4,
            seq: i32,
            ack_num: i32,
            syn: bool,
            ack: bool,
            rst: bool,
        ) -> ZCPacket {
            let mut raw = [0u8; IPV4_HEADER_LEN + TCP_HEADER_LEN];
            {
                let mut ip = Ipv4Packet::new_unchecked(&mut raw[..]);
                ip.set_version(4);
                ip.set_header_len(IPV4_HEADER_LEN as u8);
                ip.set_total_len((IPV4_HEADER_LEN + TCP_HEADER_LEN) as u16);
                ip.set_hop_limit(64);
                ip.set_next_header(IpProtocol::Tcp);
                ip.set_src_addr(*src.ip());
                ip.set_dst_addr(*dst.ip());
                {
                    let mut tcp = TcpPacket::new_unchecked(ip.payload_mut());
                    tcp.set_src_port(src.port());
                    tcp.set_dst_port(dst.port());
                    tcp.set_seq_number(TcpSeqNumber(seq));
                    tcp.set_ack_number(TcpSeqNumber(ack_num));
                    tcp.set_header_len(TCP_HEADER_LEN as u8);
                    tcp.set_window_len(65_535);
                    tcp.set_syn(syn);
                    tcp.set_ack(ack);
                    tcp.set_rst(rst);
                    tcp.fill_checksum(&IpAddress::Ipv4(*src.ip()), &IpAddress::Ipv4(*dst.ip()));
                }
                ip.fill_checksum();
            }
            ZCPacket::new_with_payload(&raw)
        }

        let local_inet: cidr::Ipv4Inet = "198.51.100.1/24".parse().unwrap();
        let client_addr: std::net::SocketAddrV4 = "198.51.100.1:51900".parse().unwrap();
        let remote_addr: std::net::SocketAddrV4 = "198.51.100.2:443".parse().unwrap();

        // Part 1: Kernel listener restored synthetic reply -> PeerPacketRouter -> NicPacketProcessor
        //         with a saturated capacity-1 destination NIC channel under strict outbound ACL.
        {
            let (nic_tx, mut nic_rx) = mpsc::channel(1);
            let mut core_cfg = CoreConfig {
                node: NodeConfig {
                    peer_id: Some(41),
                    network_name: "tcp-proxy-nic-rst-kernel".to_owned(),
                    ..Default::default()
                },
                ..Default::default()
            };
            core_cfg.routes.ipv4 = Some(crate::config::IpPrefix {
                address: std::net::IpAddr::V4(local_inet.address()),
                prefix_len: local_inet.network_length(),
            });
            let pm = Arc::new(
                PeerManagerCore::new_portable_for_test(
                    PortablePeerManagerConfig::new(PeerRuntimeConfig {
                        core: core_cfg,
                        network_identity: NetworkIdentity {
                            network_name: "tcp-proxy-nic-rst-kernel".to_owned(),
                            network_secret: Some("secret".to_owned()),
                            network_secret_digest: None,
                        },
                        stun_info: StunInfo::default(),
                        feature_flags: PeerFeatureFlag::default(),
                        secure_mode: None,
                        host_routing: HostRoutingPolicy::default(),
                    }),
                    nic_tx.clone(),
                )
                .unwrap(),
            );
            pm.acl_filter().reload_rules(Some(&build_strict_acl()));
            pm.run().await.unwrap();

            let service = TcpProxyService::new_with_socket_context(
                pm.clone(),
                Arc::new(TestProxyRuntime { local_inet }),
                Arc::new(DummyListenerFactory),
                Arc::new(DummyL4MuxConnector),
                Arc::new(ProxyCidrTable::new()),
                SocketContext::default(),
            );
            service.start(true).await.unwrap();
            let my_id = pm.my_peer_id();

            // Seed stateful outbound ACL record via original client SYN.
            let mut orig_syn = make_tcp_seg(client_addr, remote_addr, 1000, 0, true, false, false);
            orig_syn.fill_peer_manager_hdr(my_id, 0, crate::packet::PacketType::Data as u8);
            assert!(
                pm.run_nic_packet_process_pipeline_for_test(orig_syn)
                    .await
                    .is_some()
            );

            // Install NAT entry and capture translated_src.
            let mut peer_syn = make_tcp_seg(client_addr, remote_addr, 1000, 0, true, false, false);
            peer_syn.set_l4_mux_tun_generation(std::num::NonZeroU64::new(1));
            peer_syn.fill_peer_manager_hdr(
                my_id,
                my_id,
                crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
            );
            assert!(service.handle_peer_packet_sync(peer_syn).is_none());
            let syn_to_nic = timeout(Duration::from_secs(2), nic_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let syn_ip = Ipv4Packet::new_checked(syn_to_nic.payload()).unwrap();
            let syn_tcp = TcpPacket::new_checked(syn_ip.payload()).unwrap();
            let translated_src = std::net::SocketAddrV4::new(syn_ip.src_addr(), syn_tcp.src_port());

            // Completely saturate the actual destination nic_channel before triggering RST.
            nic_tx
                .send(HostPacket::copy_from_payload(b"nic-filler"))
                .await
                .unwrap();

            // Send the kernel listener's abortive RST through send_msg_by_ip (real NIC->ACL->
            // PeerPacketRouter->NicPacketProcessor path) while nic_channel is full.
            let listener_rst = make_tcp_seg(
                std::net::SocketAddrV4::new(local_inet.address(), service.engine().local_port()),
                translated_src,
                2000,
                1001,
                false,
                false,
                true,
            );
            pm.send_msg_by_ip(
                listener_rst,
                std::net::IpAddr::V4(*translated_src.ip()),
                false,
            )
            .await
            .unwrap();

            // Deterministically observe that the client-facing RST hit the saturated nic_channel
            // and entered NicPacketProcessor's overflow reserve BEFORE resuming consumption.
            timeout(Duration::from_secs(2), async {
                while pm.nic_overflow_in_flight() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("kernel client-facing RST must queue in NicPacketProcessor overflow while nic_channel is full");

            // Resume NIC consumption: first packet is the filler, next MUST be the restored RST!
            let first = timeout(Duration::from_secs(2), nic_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(first.payload(), b"nic-filler");
            let delivered_rst = timeout(Duration::from_secs(2), nic_rx.recv())
                .await
                .expect("client-facing RST must survive destination nic_channel saturation")
                .unwrap();
            let ip = Ipv4Packet::new_checked(delivered_rst.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            assert!(tcp.rst(), "expected client-facing TCP RST");
            assert_eq!(ip.src_addr(), *remote_addr.ip());
            assert_eq!(ip.dst_addr(), *client_addr.ip());
            assert_eq!(tcp.src_port(), remote_addr.port());
            assert_eq!(tcp.dst_port(), client_addr.port());

            service.stop_and_wait().await;
            pm.clear_resources().await;
        }

        // Part 2: Real SmolTcpStack path (--use-smoltcp) with production-style distinct internal
        //         listener address (`local_inet = 192.0.2.254/24`) vs client VIP
        //         (`virtual_ipv4 = 198.51.100.1`): establish 3-way handshake under strict ACL,
        //         fill the capacity-1 destination nic_channel, trigger remote dst_reset, resume
        //         NIC consumption, and verify the restored client-facing TCP RST arrives intact.
        #[cfg(feature = "proxy-smoltcp-stack")]
        {
            struct SmoltcpProxyRuntime {
                listener_inet: cidr::Ipv4Inet,
                virtual_ipv4: std::net::Ipv4Addr,
            }
            impl crate::gateway::proxy::traits::ProxyRuntimeInfo for SmoltcpProxyRuntime {
                fn proxy_runtime_snapshot(
                    &self,
                ) -> crate::gateway::proxy::traits::ProxyRuntimeSnapshot {
                    crate::gateway::proxy::traits::ProxyRuntimeSnapshot {
                        local_inet: Some(self.listener_inet),
                        virtual_ipv4: Some(self.virtual_ipv4),
                        no_tun: false,
                        enable_exit_node: false,
                        smoltcp_enabled: true,
                        latency_first: false,
                    }
                }
                fn is_ip_local_virtual_ip(&self, ip: &std::net::IpAddr) -> bool {
                    *ip == std::net::IpAddr::V4(self.virtual_ipv4)
                }
            }
            impl TcpProxyRuntime for SmoltcpProxyRuntime {
                fn should_deny_tcp_proxy(&self, _dst: std::net::SocketAddr) -> bool {
                    false
                }
                fn record_tcp_proxy_connect(
                    &self,
                    _ctx: TcpProxyConnectContext,
                    _socket_dst: std::net::SocketAddr,
                ) {
                }
            }

            struct ResettableSmoltcpDstConnector {
                dst_stream: Mutex<Option<tokio::io::DuplexStream>>,
                reset_flag: Arc<AtomicBool>,
                reset_notify: Arc<Notify>,
            }
            #[async_trait::async_trait]
            impl TcpProxyDestinationConnector for ResettableSmoltcpDstConnector {
                type DstStream = tokio::io::DuplexStream;
                async fn connect(
                    &self,
                    _src: std::net::SocketAddr,
                    _dst: std::net::SocketAddr,
                ) -> anyhow::Result<Self::DstStream> {
                    anyhow::bail!("use connect_with_context")
                }
                async fn connect_with_context(
                    &self,
                    _ctx: TcpProxyConnectContext,
                    _socket_dst: std::net::SocketAddr,
                    _abort_on_drop: Arc<AtomicBool>,
                ) -> anyhow::Result<Self::DstStream> {
                    self.dst_stream
                        .lock()
                        .take()
                        .ok_or_else(|| anyhow::anyhow!("stream already taken"))
                }
                fn reset_signal(
                    &self,
                    _dst: &Self::DstStream,
                ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> {
                    let flag = self.reset_flag.clone();
                    let notify = self.reset_notify.clone();
                    Box::pin(async move {
                        loop {
                            let notified = notify.notified();
                            if flag.load(Ordering::Acquire) {
                                return;
                            }
                            notified.await;
                        }
                    })
                }
                fn proxy_mode(&self) -> TcpProxyMode {
                    TcpProxyMode::L4MuxSrc
                }
            }

            let (nic_tx, mut nic_rx) = mpsc::channel(1);
            let mut core_cfg = CoreConfig {
                node: NodeConfig {
                    peer_id: Some(42),
                    network_name: "tcp-proxy-nic-rst-smoltcp".to_owned(),
                    ..Default::default()
                },
                ..Default::default()
            };
            core_cfg.routes.ipv4 = Some(crate::config::IpPrefix {
                address: std::net::IpAddr::V4(local_inet.address()),
                prefix_len: local_inet.network_length(),
            });
            let pm = Arc::new(
                PeerManagerCore::new_portable_for_test(
                    PortablePeerManagerConfig::new(PeerRuntimeConfig {
                        core: core_cfg,
                        network_identity: NetworkIdentity {
                            network_name: "tcp-proxy-nic-rst-smoltcp".to_owned(),
                            network_secret: Some("secret".to_owned()),
                            network_secret_digest: None,
                        },
                        stun_info: StunInfo::default(),
                        feature_flags: PeerFeatureFlag::default(),
                        secure_mode: None,
                        host_routing: HostRoutingPolicy::default(),
                    }),
                    nic_tx.clone(),
                )
                .unwrap(),
            );
            pm.acl_filter().reload_rules(Some(&build_strict_acl()));
            pm.run().await.unwrap();

            let listener_inet: cidr::Ipv4Inet = "192.0.2.254/24".parse().unwrap();
            let (dst_a, _dst_peer) = tokio::io::duplex(64 * 1024);
            let reset_flag = Arc::new(AtomicBool::new(false));
            let reset_notify = Arc::new(Notify::new());
            let service = TcpProxyService::new_with_socket_context(
                pm.clone(),
                Arc::new(SmoltcpProxyRuntime {
                    listener_inet,
                    virtual_ipv4: local_inet.address(),
                }),
                Arc::new(DummyListenerFactory),
                Arc::new(ResettableSmoltcpDstConnector {
                    dst_stream: Mutex::new(Some(dst_a)),
                    reset_flag: reset_flag.clone(),
                    reset_notify: reset_notify.clone(),
                }),
                Arc::new(ProxyCidrTable::new()),
                SocketContext::default(),
            );
            service.start(true).await.unwrap();
            let my_id = pm.my_peer_id();

            // Seed stateful outbound ACL entry.
            let mut orig_syn = make_tcp_seg(client_addr, remote_addr, 5000, 0, true, false, false);
            orig_syn.fill_peer_manager_hdr(my_id, 0, crate::packet::PacketType::Data as u8);
            assert!(
                pm.run_nic_packet_process_pipeline_for_test(orig_syn)
                    .await
                    .is_some()
            );

            // 1. Send SYN into SmolTcpStack via TcpProxyService.
            let mut syn = make_tcp_seg(client_addr, remote_addr, 5000, 0, true, false, false);
            syn.set_l4_mux_tun_generation(std::num::NonZeroU64::new(1));
            syn.fill_peer_manager_hdr(
                my_id,
                my_id,
                crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
            );
            assert!(service.handle_peer_packet_sync(syn).is_none());

            // 2. Receive restored SYN|ACK from SmolTcpStack via NicPacketProcessor.
            let syn_ack = timeout(Duration::from_secs(2), nic_rx.recv())
                .await
                .expect("smoltcp SYN|ACK must arrive on nic_rx")
                .unwrap();
            let syn_ack_ip = Ipv4Packet::new_checked(syn_ack.payload()).unwrap();
            let syn_ack_tcp = TcpPacket::new_checked(syn_ack_ip.payload()).unwrap();
            assert!(syn_ack_tcp.syn() && syn_ack_tcp.ack());
            assert_eq!(syn_ack_ip.src_addr(), *remote_addr.ip());
            assert_eq!(syn_ack_ip.dst_addr(), *client_addr.ip());

            // 3. Complete 3-way handshake with ACK so connect_to_nat_dst reaches Connected.
            let mut ack = make_tcp_seg(
                client_addr,
                remote_addr,
                5001,
                syn_ack_tcp.seq_number().0 + 1,
                false,
                true,
                false,
            );
            ack.set_l4_mux_tun_generation(std::num::NonZeroU64::new(1));
            ack.fill_peer_manager_hdr(
                my_id,
                my_id,
                crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
            );
            assert!(service.handle_peer_packet_sync(ack).is_none());
            timeout(Duration::from_secs(2), async {
                while service.engine().active_connected_and_aborted_counts().0 != 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("smoltcp L4MuxSrc flow must reach Connected");

            // 4. Fill capacity-1 destination nic_channel, then trigger remote dst_reset.
            nic_tx
                .send(HostPacket::copy_from_payload(b"smoltcp-nic-filler"))
                .await
                .unwrap();
            reset_flag.store(true, Ordering::Release);
            reset_notify.notify_waiters();
            timeout(Duration::from_secs(2), async {
                while service.engine().active_connected_and_aborted_counts().1 < 1 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("remote reset must abort smoltcp src_stream");

            // Deterministically observe that the restored smoltcp RST hit the saturated
            // nic_channel and entered NicPacketProcessor's overflow reserve BEFORE resuming.
            timeout(Duration::from_secs(2), async {
                while pm.nic_overflow_in_flight() == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("smoltcp client-facing RST must queue in NicPacketProcessor overflow while nic_channel is full");

            // 5. Resume NIC consumption and verify the restored client-facing TCP RST arrives.
            let filler = timeout(Duration::from_secs(2), nic_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(filler.payload(), b"smoltcp-nic-filler");
            let delivered_rst = timeout(Duration::from_secs(2), async {
                loop {
                    let pkt = nic_rx.recv().await.expect("nic_rx unexpectedly closed");
                    if let Ok(ip) = Ipv4Packet::new_checked(pkt.payload())
                        && ip.next_header() == IpProtocol::Tcp
                        && let Ok(tcp) = TcpPacket::new_checked(ip.payload())
                        && tcp.rst()
                    {
                        break pkt;
                    }
                }
            })
            .await
            .expect("smoltcp client-facing RST must survive destination nic_channel saturation");
            let ip = Ipv4Packet::new_checked(delivered_rst.payload()).unwrap();
            let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
            assert!(tcp.rst());
            assert_eq!(ip.src_addr(), *remote_addr.ip());
            assert_eq!(ip.dst_addr(), *client_addr.ip());
            assert_eq!(tcp.src_port(), remote_addr.port());
            assert_eq!(tcp.dst_port(), client_addr.port());

            service.stop_and_wait().await;
            pm.clear_resources().await;
        }
    }

    #[cfg(feature = "proxy-smoltcp-stack")]
    #[tokio::test]
    async fn initiator_post_fin_drain_retains_admission_and_enforces_progress_bound() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
        use std::pin::Pin;
        use std::task::{Context, Poll};

        use bytes::Bytes;
        use easytier_proto::{
            acl::Protocol,
            common::{PeerFeatureFlag, StunInfo},
        };
        use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};

        use crate::config::peers::{HostRoutingPolicy, PeerRuntimeConfig, PeerRuntimeSnapshot};
        use crate::config::runtime::{CoreRuntimeConfig, CoreRuntimeConfigStore};
        use crate::config::{CoreConfig, NetworkIdentity, NodeConfig, PeerId};
        use crate::gateway::l4_mux::codec::{L4MuxData, L4MuxFin, L4MuxSynAck, L4MuxTcpFrame};
        use crate::gateway::l4_mux::runtime::{
            L4MuxDestinationPolicy, L4MuxPeerPort, L4MuxRuntime,
        };
        use crate::gateway::l4_mux::stream::{
            L4_MUX_INITIAL_RX_WINDOW, L4MuxStream, L4MuxTransport,
        };
        use crate::host::testkit::TestHost;
        use crate::peers::conn::peer_conn::PeerConnId;
        use crate::peers::context::PeerContextEvent;
        use crate::peers::peer_manager::{PeerManagerCore, PortablePeerManagerConfig};

        struct AllowAllPolicy;
        impl L4MuxDestinationPolicy for AllowAllPolicy {
            fn should_deny_tcp_proxy(&self, _dst: SocketAddr) -> bool {
                false
            }
            fn should_deny_udp_proxy(&self, _dst: SocketAddr) -> bool {
                false
            }
        }

        struct InitDrainPeerPort {
            local_v4: Ipv4Addr,
            tx: mpsc::UnboundedSender<(PeerId, ZCPacket)>,
            live_peers: Mutex<Vec<PeerId>>,
        }

        #[async_trait::async_trait]
        impl L4MuxTransport for InitDrainPeerPort {
            async fn send_l4_mux_packet(
                &self,
                dst_peer_id: PeerId,
                _is_exit_node: bool,
                _reliable: bool,
                packet: ZCPacket,
            ) -> anyhow::Result<()> {
                let _ = self.tx.send((dst_peer_id, packet));
                Ok(())
            }

            fn try_send_l4_mux_packet(
                &self,
                dst_peer_id: PeerId,
                _is_exit_node: bool,
                packet: ZCPacket,
            ) -> anyhow::Result<()> {
                let _ = self.tx.send((dst_peer_id, packet));
                Ok(())
            }
        }

        #[async_trait::async_trait]
        impl L4MuxPeerPort for InitDrainPeerPort {
            fn my_peer_id(&self) -> Option<PeerId> {
                Some(1)
            }
            fn is_exit_node_enabled(&self) -> bool {
                false
            }
            fn local_ipv4(&self) -> Option<cidr::Ipv4Inet> {
                cidr::Ipv4Inet::new(self.local_v4, 24).ok()
            }
            fn local_ipv6(&self) -> Option<cidr::Ipv6Inet> {
                None
            }
            fn is_local_virtual_ip(&self, ip: &IpAddr) -> bool {
                *ip == IpAddr::V4(self.local_v4)
            }
            fn feature_flags(&self) -> Option<PeerFeatureFlag> {
                Some(PeerFeatureFlag {
                    l4_mux: true,
                    ..Default::default()
                })
            }
            fn peer_has_reliable_direct_conn(&self, peer_id: PeerId) -> bool {
                self.live_peers.lock().contains(&peer_id)
            }
            async fn peer_supports_l4_mux(&self, peer_id: PeerId) -> bool {
                self.live_peers.lock().contains(&peer_id)
            }
            fn peer_has_live_conns(&self, peer_id: PeerId) -> bool {
                self.live_peers.lock().contains(&peer_id)
            }
            async fn get_msg_dst_peer(&self, _addr: &IpAddr) -> (Vec<PeerId>, bool) {
                (vec![2], false)
            }
            fn check_l4_mux_acl(
                &self,
                _is_in: bool,
                _protocol: Protocol,
                _src_ip: IpAddr,
                _dst_ip: IpAddr,
                _src_port: u16,
                _dst_port: u16,
                _src_peer_id: Option<PeerId>,
                _dst_peer_id: Option<PeerId>,
            ) -> bool {
                true
            }
            fn subscribe_peer_events(
                &self,
            ) -> Option<tokio::sync::broadcast::Receiver<PeerContextEvent>> {
                None
            }
        }

        struct TestProxyRuntime {
            local_inet: cidr::Ipv4Inet,
        }
        impl crate::gateway::proxy::traits::ProxyRuntimeInfo for TestProxyRuntime {
            fn proxy_runtime_snapshot(
                &self,
            ) -> crate::gateway::proxy::traits::ProxyRuntimeSnapshot {
                crate::gateway::proxy::traits::ProxyRuntimeSnapshot {
                    local_inet: Some(self.local_inet),
                    virtual_ipv4: Some(self.local_inet.address()),
                    no_tun: false,
                    enable_exit_node: false,
                    smoltcp_enabled: false,
                    latency_first: false,
                }
            }
            fn is_ip_local_virtual_ip(&self, ip: &IpAddr) -> bool {
                *ip == IpAddr::V4(self.local_inet.address())
            }
        }
        impl TcpProxyRuntime for TestProxyRuntime {
            fn should_deny_tcp_proxy(&self, _dst: SocketAddr) -> bool {
                false
            }
            fn record_tcp_proxy_connect(
                &self,
                _ctx: TcpProxyConnectContext,
                _socket_dst: SocketAddr,
            ) {
            }
        }

        struct PreEstablishedL4MuxConnector {
            streams: Mutex<VecDeque<L4MuxStream>>,
            stall_window: Duration,
        }
        #[async_trait::async_trait]
        impl TcpProxyDestinationConnector for PreEstablishedL4MuxConnector {
            type DstStream = L4MuxStream;

            async fn connect(
                &self,
                _src: SocketAddr,
                _dst: SocketAddr,
            ) -> anyhow::Result<Self::DstStream> {
                anyhow::bail!("use connect_with_context")
            }

            async fn connect_with_context(
                &self,
                _ctx: TcpProxyConnectContext,
                _socket_dst: SocketAddr,
                abort_on_drop: Arc<AtomicBool>,
            ) -> anyhow::Result<Self::DstStream> {
                self.streams
                    .lock()
                    .pop_front()
                    .map(|s| s.with_abort_on_drop(abort_on_drop))
                    .ok_or_else(|| anyhow::anyhow!("no queued stream"))
            }

            fn reset_signal(
                &self,
                stream: &Self::DstStream,
            ) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
                stream.reset_waiter()
            }

            fn post_fin_drain_signal(
                &self,
                stream: &Self::DstStream,
            ) -> Option<(Pin<Box<dyn Future<Output = ()> + Send + 'static>>, Duration)>
            {
                Some((stream.lifecycle_closed_waiter(), self.stall_window))
            }

            fn proxy_mode(&self) -> TcpProxyMode {
                TcpProxyMode::L4MuxSrc
            }
        }

        struct AbortSpyDuplex {
            inner: tokio::io::DuplexStream,
            abort_flag: Arc<AtomicBool>,
            dropped: Arc<AtomicBool>,
            aborted_on_drop: Arc<AtomicBool>,
        }
        impl Drop for AbortSpyDuplex {
            fn drop(&mut self) {
                self.aborted_on_drop
                    .store(self.abort_flag.load(Ordering::Acquire), Ordering::Release);
                self.dropped.store(true, Ordering::Release);
            }
        }
        impl AsyncRead for AbortSpyDuplex {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }
        impl AsyncWrite for AbortSpyDuplex {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }
            fn poll_flush(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }
            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        let local_inet: cidr::Ipv4Inet = "198.51.100.1/24".parse().unwrap();
        let remote_ip = Ipv4Addr::new(198, 51, 100, 2);
        let stall_window = Duration::from_millis(120);

        let (mux_tx, mut mux_rx) = mpsc::unbounded_channel();
        let peer_port = Arc::new(InitDrainPeerPort {
            local_v4: local_inet.address(),
            tx: mux_tx,
            live_peers: Mutex::new(vec![2]),
        });
        let rt = L4MuxRuntime::new_with_parts_and_drain_timeout(
            CoreRuntimeConfigStore::new(
                CoreRuntimeConfig::default(),
                Arc::new(PeerRuntimeSnapshot::default()),
            ),
            peer_port.clone(),
            Arc::new(TestHost::default()),
            SocketContext::default(),
            Arc::new(ProxyCidrTable::new()),
            false,
            Arc::new(AllowAllPolicy),
            None,
            stall_window,
        );

        let (nic_tx, _nic_rx) = mpsc::channel(16);
        let mut core_cfg = CoreConfig {
            node: NodeConfig {
                peer_id: Some(1),
                network_name: "init-post-fin-drain".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        core_cfg.routes.ipv4 = Some(crate::config::IpPrefix {
            address: IpAddr::V4(local_inet.address()),
            prefix_len: local_inet.network_length(),
        });
        let pm = Arc::new(
            PeerManagerCore::new_portable_for_test(
                PortablePeerManagerConfig::new(PeerRuntimeConfig {
                    core: core_cfg,
                    network_identity: NetworkIdentity {
                        network_name: "init-post-fin-drain".to_owned(),
                        network_secret: Some("secret".to_owned()),
                        network_secret_digest: None,
                    },
                    stun_info: StunInfo::default(),
                    feature_flags: PeerFeatureFlag {
                        l4_mux: true,
                        ..Default::default()
                    },
                    secure_mode: None,
                    host_routing: HostRoutingPolicy::default(),
                }),
                nic_tx,
            )
            .unwrap(),
        );
        let connector = Arc::new(PreEstablishedL4MuxConnector {
            streams: Mutex::new(VecDeque::new()),
            stall_window,
        });
        let service = TcpProxyService::new_with_socket_context(
            pm.clone(),
            Arc::new(TestProxyRuntime { local_inet }),
            Arc::new(DummyListenerFactory),
            connector.clone(),
            Arc::new(ProxyCidrTable::new()),
            SocketContext::default(),
        );
        service.start(false).await.unwrap();
        let my_id = pm.my_peer_id();
        let pinned_conn = PeerConnId::new_v4();

        #[allow(clippy::too_many_arguments)]
        async fn open_initiator_flow(
            rt: &Arc<L4MuxRuntime<TestHost>>,
            mux_rx: &mut mpsc::UnboundedReceiver<(PeerId, ZCPacket)>,
            service: &Arc<
                TcpProxyService<
                    TestProxyRuntime,
                    DummyListenerFactory,
                    PreEstablishedL4MuxConnector,
                >,
            >,
            connector: &Arc<PreEstablishedL4MuxConnector>,
            my_id: u32,
            pinned_conn: PeerConnId,
            local_inet: cidr::Ipv4Inet,
            src_port: u16,
            remote_ip: Ipv4Addr,
            generation: u64,
        ) -> (
            u32,
            tokio::io::DuplexStream,
            Arc<AtomicBool>,
            Arc<AtomicBool>,
            tokio::task::JoinHandle<()>,
        ) {
            let src_v4 = SocketAddrV4::new(local_inet.address(), src_port);
            let dst_v4 = SocketAddrV4::new(remote_ip, 8080);
            let rt_dial = rt.clone();
            let dial = tokio::spawn(async move {
                rt_dial
                    .connect_tcp_tun(2, pinned_conn, src_v4, dst_v4)
                    .await
                    .expect("connect_tcp_tun must succeed")
            });
            let syn_frame = timeout(Duration::from_secs(2), async {
                loop {
                    let (_, pkt) = mux_rx.recv().await.unwrap();
                    if let L4MuxTcpFrame::Syn(syn_frame) =
                        L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap()
                    {
                        break syn_frame;
                    }
                }
            })
            .await
            .expect("expected initiator Syn");
            let stream_id = syn_frame.stream_id;
            let syn_ack = L4MuxTcpFrame::SynAck(L4MuxSynAck {
                stream_id,
                initial_rx_window: L4_MUX_INITIAL_RX_WINDOW,
                initiator_epoch: syn_frame.initiator_epoch,
            })
            .encode_to_bytes()
            .unwrap();
            rt.handle_tcp_packet_with_conn(2, Some(pinned_conn), false, syn_ack)
                .await;
            let mux_stream = timeout(Duration::from_secs(2), dial)
                .await
                .unwrap()
                .unwrap();
            connector.streams.lock().push_back(mux_stream);

            let mut syn = make_ipv4_tcp_packet(src_v4, dst_v4, true, false);
            syn.set_l4_mux_tun_generation(std::num::NonZeroU64::new(generation));
            syn.fill_peer_manager_hdr(
                my_id,
                my_id,
                crate::packet::PacketType::DataWithL4MuxSrcModified as u8,
            );
            assert_eq!(
                service.engine().try_handle_peer_packet(
                    TcpProxyMode::L4MuxSrc,
                    &mut syn,
                    TcpProxyPeerContext {
                        local_inet: Some(local_inet),
                        virtual_ipv4: Some(local_inet.address()),
                        fake_local_ipv4: Some(Ipv4Addr::new(198, 51, 100, 250)),
                        local_port: service.engine().local_port(),
                        enable_exit_node: false,
                        no_tun: false,
                        smoltcp_enabled: false,
                    },
                ),
                TcpProxyPacketAction::Handled { new_syn: true }
            );
            let translated_src = {
                let ip = Ipv4Packet::new_checked(syn.payload()).unwrap();
                let tcp = TcpPacket::new_checked(ip.payload()).unwrap();
                SocketAddr::V4(SocketAddrV4::new(ip.src_addr(), tcp.src_port()))
            };
            let entry = service
                .engine()
                .accept_connection(translated_src, Some(local_inet))
                .unwrap();
            let (proxy_side, client_peer) = tokio::io::duplex(4096);
            let src_abort = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            let aborted_on_drop = Arc::new(AtomicBool::new(false));
            let spy = AbortSpyDuplex {
                inner: proxy_side,
                abort_flag: src_abort.clone(),
                dropped: dropped.clone(),
                aborted_on_drop: aborted_on_drop.clone(),
            };
            let task = tokio::spawn(TcpProxyService::connect_to_nat_dst(
                service.clone(),
                Box::new(spy),
                src_abort,
                entry.clone(),
            ));
            timeout(Duration::from_secs(2), async {
                while entry.state() != TcpNatEntryState::Connected {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("initiator proxy flow must reach Connected");
            (stream_id, client_peer, dropped, aborted_on_drop, task)
        }

        // Open two initiator streams:
        //   flow_slow: slowly drains 97,536 bytes across > 4x stall_window (must finish gracefully)
        //   flow_stalled: stops reading completely after client half-close (must abort on bound)
        let (sid_slow, mut client_slow, dropped_slow, aborted_slow, task_slow) =
            open_initiator_flow(
                &rt,
                &mut mux_rx,
                &service,
                &connector,
                my_id,
                pinned_conn,
                local_inet,
                46_101,
                remote_ip,
                1,
            )
            .await;
        let (sid_stalled, mut client_stalled, dropped_stalled, aborted_stalled, task_stalled) =
            open_initiator_flow(
                &rt,
                &mut mux_rx,
                &service,
                &connector,
                my_id,
                pinned_conn,
                local_inet,
                46_102,
                remote_ip,
                2,
            )
            .await;
        assert_eq!(rt.accounting_counts(2), (2, 2));

        // 1. Both local clients half-close their write halves -> initiator emits L4MuxFin.
        client_slow.shutdown().await.unwrap();
        client_stalled.shutdown().await.unwrap();
        let mut init_fins = 0usize;
        timeout(Duration::from_secs(2), async {
            while init_fins < 2 {
                let (_, pkt) = mux_rx.recv().await.unwrap();
                if matches!(
                    L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap(),
                    L4MuxTcpFrame::Fin(_)
                ) {
                    init_fins += 1;
                }
            }
        })
        .await
        .expect("both initiator streams must emit L4MuxFin after client write half-close");

        // 2. Remote responder sends 6 * 16,256 = 97,536 bytes + responder Fin on BOTH streams,
        //    completing mux double-FIN while local client sockets remain completely backpressured.
        let payload_len = 6 * 16_256usize;
        let chunk = Bytes::from(vec![0x6du8; 16_256]);
        for stream_id in [sid_slow, sid_stalled] {
            for _ in 0..6 {
                let data = L4MuxTcpFrame::Data(L4MuxData {
                    stream_id,
                    from_responder: true,
                    window_delta: 0,
                    payload: chunk.clone(),
                })
                .encode_to_bytes()
                .unwrap();
                rt.handle_tcp_packet_with_conn(2, Some(pinned_conn), false, data)
                    .await;
            }
            let fin = L4MuxTcpFrame::Fin(L4MuxFin {
                stream_id,
                from_responder: true,
            })
            .encode_to_bytes()
            .unwrap();
            rt.handle_tcp_packet_with_conn(2, Some(pinned_conn), false, fin)
                .await;
        }
        timeout(Duration::from_secs(2), async {
            while !rt.initiator_streams_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("double-FIN must remove completed mux streams from initiator_streams");
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Admission capacity MUST remain retained while backpressured downloads are still alive!
        assert_eq!(
            rt.accounting_counts(2),
            (2, 2),
            "initiator double-FIN must NOT release StreamSlotLease while proxy copy task still owns L4MuxStream"
        );

        // 3. flow_slow reads 4 KiB every 20ms (~480ms > 4x stall_window) and MUST finish cleanly.
        let slow_reader = tokio::spawn(async move {
            let mut total = 0usize;
            let mut buf = [0u8; 4096];
            loop {
                let n = client_slow.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                total += n;
                if total < payload_len {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            total
        });

        // 4. flow_stalled makes zero progress and MUST abort on the progress bound, freeing its
        //    StreamSlotLease immediately while peer 2 stays connected.
        timeout(Duration::from_secs(2), async {
            while !dropped_stalled.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stalled post-FIN initiator drain must abort on progress bound");
        assert!(
            aborted_stalled.load(Ordering::Acquire),
            "stalled post-FIN initiator drain must set abortive close on local client socket"
        );

        let slow_total = timeout(Duration::from_secs(5), slow_reader)
            .await
            .expect("slow post-FIN initiator reader timed out")
            .unwrap();
        assert_eq!(slow_total, payload_len);
        timeout(Duration::from_secs(2), async {
            while !dropped_slow.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("completed slow initiator drain must drop stream");
        assert!(
            !aborted_slow.load(Ordering::Acquire),
            "actively draining post-FIN initiator stream must complete gracefully without RST"
        );
        assert_eq!(
            rt.accounting_counts(2),
            (0, 0),
            "initiator admission accounting must return to zero after both streams exit"
        );
        drop(client_stalled);
        task_slow.abort();
        task_stalled.abort();

        // 5. Post-double-FIN peer disconnect reconciliation (`initiator_live_streams`):
        //    even after double-FIN removed the stream from `initiator_streams`, `on_peer_disconnected`
        //    MUST find and abort the draining initiator stream immediately and recover its slot.
        let (sid_disc, mut client_disc, dropped_disc, aborted_disc, task_disc) =
            open_initiator_flow(
                &rt,
                &mut mux_rx,
                &service,
                &connector,
                my_id,
                pinned_conn,
                local_inet,
                46_103,
                remote_ip,
                3,
            )
            .await;
        client_disc.shutdown().await.unwrap();
        timeout(Duration::from_secs(2), async {
            loop {
                let (_, pkt) = mux_rx.recv().await.unwrap();
                if matches!(
                    L4MuxTcpFrame::decode_slice(pkt.payload()).unwrap(),
                    L4MuxTcpFrame::Fin(_)
                ) {
                    break;
                }
            }
        })
        .await
        .expect("flow_disc must emit L4MuxFin");
        for _ in 0..6 {
            let data = L4MuxTcpFrame::Data(L4MuxData {
                stream_id: sid_disc,
                from_responder: true,
                window_delta: 0,
                payload: chunk.clone(),
            })
            .encode_to_bytes()
            .unwrap();
            rt.handle_tcp_packet_with_conn(2, Some(pinned_conn), false, data)
                .await;
        }
        let fin = L4MuxTcpFrame::Fin(L4MuxFin {
            stream_id: sid_disc,
            from_responder: true,
        })
        .encode_to_bytes()
        .unwrap();
        rt.handle_tcp_packet_with_conn(2, Some(pinned_conn), false, fin)
            .await;
        timeout(Duration::from_secs(2), async {
            while !rt.initiator_streams_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("flow_disc double-FIN must remove from initiator_streams");
        assert_eq!(rt.accounting_counts(2), (1, 1));

        rt.on_peer_disconnected(2);
        timeout(Duration::from_millis(80), async {
            while !dropped_disc.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("on_peer_disconnected must abort post-double-FIN initiator stream immediately");
        assert!(aborted_disc.load(Ordering::Acquire));
        assert_eq!(rt.accounting_counts(2), (0, 0));
        drop(client_disc);
        task_disc.abort();

        service.stop_and_wait().await;
        pm.clear_resources().await;
    }
}
