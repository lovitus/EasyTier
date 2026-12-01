use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use bytes::Bytes;
use dashmap::DashMap;
use futures::{StreamExt, TryStreamExt};
use prost::Message;
use tokio::{sync::Semaphore, task::JoinSet};

use crate::{
    foundation::{
        small_map_shard_amount,
        stats::{ArcRpcMetrics, RpcMetricLabels, RpcMetricsProvider},
        task::reap_joinset_background,
    },
    proto::{
        common::{self, RpcCompressionInfo, RpcPacket, RpcRequest, RpcResponse, TunnelInfo},
        rpc_types::error::Result,
    },
    rpc::packet::BuildRpcPacketArgs,
    tunnel::{
        Tunnel, ZCPacketStream,
        mpsc::{MpscTunnel, MpscTunnelSender},
        ring::create_ring_tunnel_pair,
    },
};

use super::{
    Transport,
    dispatch::dispatch_request,
    packet::{
        PacketMerger, accepted_compression_algo, build_rpc_packet, compress_packet,
        decompress_packet,
    },
    service_registry::ServiceRegistry,
};

pub(crate) const MAX_RPC_PACKET_MERGERS: usize = 4096;
pub(crate) const MAX_CONCURRENT_RPC_HANDLERS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PacketMergerKey {
    from_peer_id: crate::config::PeerId,
    transaction_id: i64,
}

pub struct Server {
    registry: Arc<ServiceRegistry>,
    mpsc: Mutex<Option<MpscTunnel<Box<dyn Tunnel>>>>,
    transport: Mutex<Transport>,
    tasks: Arc<Mutex<JoinSet<()>>>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    handler_semaphore: Arc<Semaphore>,
    stopped: Arc<AtomicBool>,
    packet_mergers: Arc<DashMap<PacketMergerKey, PacketMerger>>,
    metrics: Option<ArcRpcMetrics>,
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl Server {
    pub fn new() -> Self {
        Server::new_with_registry(Arc::new(ServiceRegistry::new()))
    }

    pub fn new_with_registry(registry: Arc<ServiceRegistry>) -> Self {
        let (ring_a, ring_b) = create_ring_tunnel_pair();

        Self {
            registry,
            mpsc: Mutex::new(Some(MpscTunnel::new(ring_a, None))),
            transport: Mutex::new(MpscTunnel::new(ring_b, None)),
            tasks: Arc::new(Mutex::new(JoinSet::new())),
            handler_tasks: Arc::new(Mutex::new(JoinSet::new())),
            handler_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_RPC_HANDLERS)),
            stopped: Arc::new(AtomicBool::new(false)),
            packet_mergers: Arc::new(DashMap::with_shard_amount(small_map_shard_amount())),
            metrics: None,
        }
    }

    pub fn new_with_registry_and_stats_manager<T>(
        registry: Arc<ServiceRegistry>,
        stats_manager: T,
    ) -> Self
    where
        T: RpcMetricsProvider,
    {
        let mut server = Self::new_with_registry(registry);
        server.metrics = stats_manager.into_rpc_metrics();
        server
    }

    pub fn new_with_registry_and_metrics(
        registry: Arc<ServiceRegistry>,
        metrics: ArcRpcMetrics,
    ) -> Self {
        let mut server = Self::new_with_registry(registry);
        server.metrics = Some(metrics);
        server
    }

    pub fn registry(&self) -> &ServiceRegistry {
        &self.registry
    }

    pub fn get_transport_sink(&self) -> MpscTunnelSender {
        self.transport.lock().unwrap().get_sink()
    }

    pub fn get_transport_stream(&self) -> Pin<Box<dyn ZCPacketStream>> {
        self.transport.lock().unwrap().get_stream()
    }

    pub fn run(&self) {
        self.run_with_tunnel_info(None);
    }

    pub(crate) fn run_with_tunnel_info(&self, tunnel_info: Option<TunnelInfo>) {
        self.stopped.store(false, Ordering::Relaxed);
        let handler_tasks = self.handler_tasks.clone();
        self.tasks.lock().unwrap().spawn(reap_joinset_background(
            Arc::downgrade(&handler_tasks),
            "rpc server handlers",
        ));

        let mpsc = self.mpsc.lock().unwrap().take().unwrap();

        let packet_merges = self.packet_mergers.clone();
        let reg = self.registry.clone();
        let tunnel_info = tunnel_info.or_else(|| mpsc.tunnel_info());
        let metrics = self.metrics.clone();
        let handler_tasks_weak = Arc::downgrade(&handler_tasks);
        let handler_semaphore = self.handler_semaphore.clone();
        let stopped = self.stopped.clone();
        self.tasks.lock().unwrap().spawn(async move {
            let mut mpsc = mpsc;
            let mut rx = mpsc
                .get_stream()
                .map_ok(|packet| {
                    futures::stream::iter(
                        packet.into_batch().map(Ok::<_, crate::tunnel::TunnelError>),
                    )
                })
                .try_flatten();

            while let Some(packet) = rx.next().await {
                let packet = match packet {
                    Err(err) => {
                        tracing::error!(?err, "Failed to receive packet");
                        continue;
                    }
                    Ok(packet) => packet,
                };
                let packet = match common::RpcPacket::decode(packet.payload()) {
                    Err(err) => {
                        tracing::error!(?err, "Failed to decode packet");
                        continue;
                    }
                    Ok(packet) => packet,
                };

                if !packet.is_request {
                    tracing::warn!(?packet, "Received non-request packet");
                    continue;
                }

                let key = PacketMergerKey {
                    from_peer_id: packet.from_peer,
                    transaction_id: packet.transaction_id,
                };

                tracing::trace!(?key, ?packet, "Received request packet");

                if !packet_merges.contains_key(&key)
                    && packet_merges.len() >= MAX_RPC_PACKET_MERGERS
                {
                    packet_merges.retain(|_, v| v.last_updated().elapsed().as_secs() < 10);
                    if !packet_merges.contains_key(&key)
                        && packet_merges.len() >= MAX_RPC_PACKET_MERGERS
                    {
                        tracing::warn!(
                            ?key,
                            max = MAX_RPC_PACKET_MERGERS,
                            "dropping RPC request fragment because packet_mergers cap is reached"
                        );
                        continue;
                    }
                }

                let ret = packet_merges.entry(key.clone()).or_default().feed(packet);

                match ret {
                    Ok(Some(packet)) => {
                        packet_merges.remove(&key);
                        let Ok(permit) = handler_semaphore.clone().try_acquire_owned() else {
                            tracing::warn!(
                                from_peer = packet.from_peer,
                                transaction_id = packet.transaction_id,
                                max = MAX_CONCURRENT_RPC_HANDLERS,
                                "dropping RPC request because max handler concurrency is reached"
                            );
                            continue;
                        };
                        let Some(handler_tasks) = handler_tasks_weak.upgrade() else {
                            tracing::error!("rpc server handler task set is dropped");
                            return;
                        };
                        let mut handler_tasks = handler_tasks.lock().unwrap();
                        if stopped.load(Ordering::Relaxed) {
                            return;
                        }
                        let sink = mpsc.get_sink();
                        let reg = reg.clone();
                        let tunnel_info = tunnel_info.clone();
                        let metrics = metrics.clone();
                        handler_tasks.spawn(async move {
                            let _permit = permit;
                            Self::handle_rpc(sink, packet, reg, tunnel_info, metrics).await;
                        });
                    }
                    Ok(None) => {}
                    Err(err) => {
                        packet_merges.remove(&key);
                        tracing::error!("Failed to feed packet to merger, {}", err);
                    }
                }
            }
        });

        let packet_mergers = self.packet_mergers.clone();
        self.tasks.lock().unwrap().spawn(async move {
            loop {
                crate::foundation::time::sleep(crate::foundation::time::Duration::from_secs(5))
                    .await;
                packet_mergers.retain(|_, v| v.last_updated().elapsed().as_secs() < 10);
                packet_mergers.shrink_to_fit();
            }
        });
    }

    async fn handle_rpc_request(
        packet: RpcPacket,
        descriptor: common::RpcDescriptor,
        reg: Arc<ServiceRegistry>,
        tunnel_info: Option<TunnelInfo>,
    ) -> Result<Bytes> {
        let body = if let Some(compression_info) = packet.compression_info {
            decompress_packet(
                compression_info.algo.try_into().unwrap_or_default(),
                &packet.body,
            )
            .await?
        } else {
            packet.body
        };
        let rpc_request = RpcRequest::decode(Bytes::from(body))?;
        dispatch_request(reg.as_ref(), descriptor, rpc_request, tunnel_info).await
    }

    async fn handle_rpc(
        sender: MpscTunnelSender,
        packet: RpcPacket,
        reg: Arc<ServiceRegistry>,
        tunnel_info: Option<TunnelInfo>,
        metrics: Option<ArcRpcMetrics>,
    ) {
        let from_peer = packet.from_peer;
        let to_peer = packet.to_peer;
        let transaction_id = packet.transaction_id;
        let trace_id = packet.trace_id;
        let Some(desc) = packet.descriptor.clone() else {
            tracing::warn!("received RPC request without a descriptor");
            return;
        };
        let method_name = reg.get_method_name(&desc).unwrap_or("<Nil>".to_owned());
        let labels = RpcMetricLabels {
            network_name: desc.domain_name.clone(),
            src_peer_id: from_peer,
            dst_peer_id: to_peer,
            service_name: desc.service_name.clone(),
            method_name,
        };

        if let Some(metrics) = &metrics {
            metrics.server_rx(&labels);
        }

        let mut resp_msg = RpcResponse::default();
        let now = std::time::Instant::now();

        let compression_info = packet.compression_info;
        let resp_bytes = Self::handle_rpc_request(packet, desc.clone(), reg, tunnel_info).await;

        match &resp_bytes {
            Ok(r) => {
                resp_msg.response = r.clone().into();
                if let Some(metrics) = &metrics {
                    metrics.server_tx(&labels, now.elapsed().as_millis() as u64);
                }
            }
            Err(err) => {
                resp_msg.error = Some(err.into());
                if let Some(metrics) = &metrics {
                    metrics.server_error(
                        &labels,
                        Some(format!("{:?}", err)),
                        now.elapsed().as_millis() as u64,
                    );
                }
            }
        };
        resp_msg.runtime_us = now.elapsed().as_micros() as u64;

        let (compressed_resp, algo) = compress_packet(
            compression_info.unwrap_or_default().accepted_algo(),
            &resp_msg.encode_to_vec(),
        )
        .await
        .unwrap();

        let packets = build_rpc_packet(BuildRpcPacketArgs {
            from_peer: to_peer,
            to_peer: from_peer,
            rpc_desc: desc,
            transaction_id,
            is_req: false,
            content: &compressed_resp,
            trace_id,
            compression_info: RpcCompressionInfo {
                algo: algo.into(),
                accepted_algo: accepted_compression_algo().into(),
            },
        });
        if let Err(err) = sender.send(crate::packet::ZCPacket::batch(packets)).await {
            tracing::error!(?err, "Failed to send response packet");
        }
    }

    pub fn close(&self) {
        self.transport.lock().unwrap().close();
    }

    pub async fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.close();
        let (mut tasks, mut handler_tasks) = {
            let mut task_slot = self.tasks.lock().unwrap();
            let mut handler_task_slot = self.handler_tasks.lock().unwrap();
            (
                std::mem::replace(&mut *task_slot, JoinSet::new()),
                std::mem::replace(&mut *handler_task_slot, JoinSet::new()),
            )
        };
        tasks.abort_all();
        handler_tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        while handler_tasks.join_next().await.is_some() {}
    }
}

#[cfg(any(test, feature = "test-utils"))]
mod test_utils {
    use super::Server;

    impl Server {
        #[doc(hidden)]
        pub fn inflight_count(&self) -> usize {
            self.packet_mergers.len()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use prost::Message as _;

    use super::*;
    use crate::{
        packet::{PacketType, ZCPacket},
        proto::common::RpcDescriptor,
    };

    fn make_rpc_fragment(
        from_peer: u32,
        transaction_id: i64,
        piece_idx: u32,
        total_pieces: u32,
    ) -> ZCPacket {
        let pkt = RpcPacket {
            from_peer,
            to_peer: 1,
            descriptor: Some(RpcDescriptor {
                domain_name: "test".to_owned(),
                proto_name: "Test".to_owned(),
                service_name: "Svc".to_owned(),
                method_index: 0,
            }),
            is_request: true,
            total_pieces,
            piece_idx,
            transaction_id,
            body: vec![0x42; 16],
            trace_id: 0,
            compression_info: None,
        };
        let mut encoded = Vec::new();
        pkt.encode(&mut encoded).unwrap();
        let mut zc = ZCPacket::new_with_payload(&encoded);
        zc.fill_peer_manager_hdr(from_peer, 1, PacketType::RpcReq as u8);
        zc
    }

    #[tokio::test]
    async fn server_caps_incomplete_packet_mergers_and_evicts_malformed_fragments() {
        let server = Server::new();
        server.run();
        let sink = server.get_transport_sink();

        assert_eq!(
            server.handler_semaphore.available_permits(),
            MAX_CONCURRENT_RPC_HANDLERS
        );

        let total_sent = MAX_RPC_PACKET_MERGERS + 64;
        for chunk_start in (0..total_sent).step_by(64) {
            let batch = (chunk_start..(chunk_start + 64).min(total_sent))
                .map(|tx| make_rpc_fragment(7, tx as i64, 0, 2))
                .collect::<Vec<_>>();
            sink.send(ZCPacket::batch(batch)).await.unwrap();
        }

        crate::foundation::time::timeout(Duration::from_secs(2), async {
            while server.inflight_count() < MAX_RPC_PACKET_MERGERS {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        // Extra fragments beyond MAX_RPC_PACKET_MERGERS must not grow packet_mergers unboundedly.
        for extra_tx in total_sent..(total_sent + 32) {
            sink.send(make_rpc_fragment(7, extra_tx as i64, 0, 2))
                .await
                .unwrap();
        }
        tokio::task::yield_now().await;
        assert_eq!(server.inflight_count(), MAX_RPC_PACKET_MERGERS);

        // A malformed follow-up fragment (piece_idx >= total_pieces) evicts that merger slot cleanly.
        sink.send(make_rpc_fragment(7, 0, 1, 0)).await.unwrap();
        crate::foundation::time::timeout(Duration::from_secs(2), async {
            while server.inflight_count() != MAX_RPC_PACKET_MERGERS - 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        server.stop().await;
    }
}
