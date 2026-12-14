use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6},
    sync::{Arc, Mutex},
};

use bytes::{BufMut, Bytes, BytesMut};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify},
    task::JoinSet,
};

use crate::{
    foundation::time::{Duration, Instant},
    host::dns::{DnsQuery, DnsResolver},
    socket::{
        IpVersion, SocketContext,
        udp::{UdpBindOptions, VirtualUdpSocket, VirtualUdpSocketFactory},
    },
};

#[cfg(test)]
use super::codec::new_udp_header;
use super::{
    codec::{AddrError, Result, SocksError, TargetAddr, parse_udp_request},
    server::{Socks5ServerRuntime, Socks5UdpAssociation},
};

const UDP_DNS_CACHE_CAPACITY: usize = 64;
const UDP_DNS_CACHE_TTL: Duration = Duration::from_secs(30);
const MAX_INFLIGHT_UDP_DNS_TASKS: usize = 32;

#[async_trait::async_trait]
pub(crate) trait Socks5OverlayUdpSocket: Send + Sync {
    async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize>;
    async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)>;
}

#[async_trait::async_trait]
pub(crate) trait Socks5OverlayUdpRouter: Send + Sync {
    async fn has_overlay_route(&self, dst_ip: IpAddr) -> bool;
    async fn bind_overlay_udp(&self) -> anyhow::Result<Arc<dyn Socks5OverlayUdpSocket>>;
}

#[derive(Default)]
struct BoundedDnsCache {
    entries: Mutex<HashMap<String, (Vec<IpAddr>, Instant)>>,
}

impl BoundedDnsCache {
    fn get(&self, domain: &str) -> Option<Vec<IpAddr>> {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap();
        if let Some((ips, expires_at)) = guard.get(domain) {
            if *expires_at > now {
                return Some(ips.clone());
            }
            guard.remove(domain);
        }
        None
    }

    fn insert(&self, domain: String, ips: Vec<IpAddr>) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap();
        guard.retain(|_, (_, expires_at)| *expires_at > now);
        if guard.len() >= UDP_DNS_CACHE_CAPACITY
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, (_, expires_at))| *expires_at)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(domain, (ips, now + UDP_DNS_CACHE_TTL));
    }
}

async fn prioritize_dns_candidates(
    overlay_router: Option<&Arc<dyn Socks5OverlayUdpRouter>>,
    ips: Vec<IpAddr>,
) -> Vec<IpAddr> {
    let mut unique = Vec::with_capacity(ips.len());
    for ip in ips {
        if !unique.contains(&ip) {
            unique.push(ip);
        }
    }
    let Some(router) = overlay_router else {
        unique.sort_by_key(IpAddr::is_ipv6);
        return unique;
    };
    let mut overlay = Vec::new();
    let mut non_overlay = Vec::new();
    for ip in unique {
        if router.has_overlay_route(ip).await {
            overlay.push(ip);
        } else {
            non_overlay.push(ip);
        }
    }
    overlay.sort_by_key(IpAddr::is_ipv6);
    non_overlay.sort_by_key(IpAddr::is_ipv6);
    overlay.extend(non_overlay);
    overlay
}

/// Portable SOCKS command runtime backed exclusively by host capabilities.
pub(crate) struct HostSocks5ServerRuntime<H>
where
    H: VirtualUdpSocketFactory,
{
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    dns_cache: Arc<BoundedDnsCache>,
    socket_context: SocketContext,
    overlay_router: Option<Arc<dyn Socks5OverlayUdpRouter>>,
}

impl<H> HostSocks5ServerRuntime<H>
where
    H: VirtualUdpSocketFactory,
{
    pub fn new(host: Arc<H>, dns: Arc<dyn DnsResolver>, socket_context: SocketContext) -> Self {
        Self {
            host,
            dns,
            dns_cache: Arc::new(BoundedDnsCache::default()),
            socket_context,
            overlay_router: None,
        }
    }

    pub fn with_overlay_router(mut self, router: Arc<dyn Socks5OverlayUdpRouter>) -> Self {
        self.overlay_router = Some(router);
        self
    }

    async fn resolve_target_candidates(&self, target: TargetAddr) -> Result<Vec<SocketAddr>> {
        match target {
            TargetAddr::Ip(address) => Ok(vec![address]),
            TargetAddr::Domain(domain, port) => {
                let raw_ips = if let Some(cached_ips) = self.dns_cache.get(&domain) {
                    cached_ips
                } else {
                    tracing::debug!(%domain, "attempting SOCKS DNS resolution");
                    let resolved = self
                        .dns
                        .resolve(DnsQuery::new(domain.clone(), self.socket_context.clone()))
                        .await
                        .map_err(|error| {
                            SocksError::Other(error.context(AddrError::DNSResolutionFailed))
                        })?;
                    if resolved.is_empty() {
                        return Err(SocksError::Other(anyhow::Error::new(AddrError::Custom(
                            format!("cannot resolve SOCKS domain {domain}"),
                        ))));
                    }
                    self.dns_cache.insert(domain.clone(), resolved.clone());
                    resolved
                };
                let ordered =
                    prioritize_dns_candidates(self.overlay_router.as_ref(), raw_ips).await;
                if ordered.is_empty() {
                    return Err(SocksError::Other(anyhow::Error::new(AddrError::Custom(
                        format!("cannot resolve SOCKS domain {domain}"),
                    ))));
                }
                let addrs: Vec<SocketAddr> = ordered
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();
                tracing::debug!(?addrs, "SOCKS domain resolved");
                Ok(addrs)
            }
        }
    }

    fn udp_bind_options(&self) -> UdpBindOptions {
        UdpBindOptions::socks5()
            .with_need_protect(false)
            .with_context(self.socket_context.clone().with_ip_version(IpVersion::V6))
            .with_local_addr(Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::UNSPECIFIED,
                0,
                0,
                0,
            ))))
    }
}

#[async_trait::async_trait]
impl<H> Socks5ServerRuntime for HostSocks5ServerRuntime<H>
where
    H: VirtualUdpSocketFactory,
{
    async fn resolve_dns(&self, target_addr: TargetAddr) -> Result<TargetAddr> {
        let addrs = self.resolve_target_candidates(target_addr).await?;
        Ok(TargetAddr::Ip(addrs[0]))
    }

    async fn resolve_dns_candidates(&self, target_addr: TargetAddr) -> Result<Vec<SocketAddr>> {
        self.resolve_target_candidates(target_addr).await
    }

    async fn bind_udp_association(&self) -> Result<Box<dyn Socks5UdpAssociation>> {
        let inbound = self
            .host
            .bind_udp(self.udp_bind_options())
            .await
            .map_err(SocksError::Other)?;
        Ok(Box::new(HostSocks5UdpAssociationHandle(Arc::new(
            HostSocks5UdpAssociation {
                inbound,
                host: self.host.clone(),
                dns: self.dns.clone(),
                dns_cache: self.dns_cache.clone(),
                socket_context: self.socket_context.clone(),
                overlay_router: self.overlay_router.clone(),
                overlay_outbound: AsyncMutex::new(None),
                overlay_bound: Notify::new(),
                client: Mutex::new(None),
            },
        ))))
    }
}

struct HostSocks5UdpAssociationHandle<H>(Arc<HostSocks5UdpAssociation<H>>)
where
    H: VirtualUdpSocketFactory;

struct HostSocks5UdpAssociation<H>
where
    H: VirtualUdpSocketFactory,
{
    inbound: Arc<H::Socket>,
    host: Arc<H>,
    dns: Arc<dyn DnsResolver>,
    dns_cache: Arc<BoundedDnsCache>,
    socket_context: SocketContext,
    overlay_router: Option<Arc<dyn Socks5OverlayUdpRouter>>,
    overlay_outbound: AsyncMutex<Option<Arc<dyn Socks5OverlayUdpSocket>>>,
    overlay_bound: Notify,
    client: Mutex<Option<SocketAddr>>,
}

impl<H> HostSocks5UdpAssociation<H>
where
    H: VirtualUdpSocketFactory,
{
    async fn resolve_udp_domain(&self, domain: &str, port: u16) -> Vec<SocketAddr> {
        let raw_ips = if let Some(ips) = self.dns_cache.get(domain) {
            ips
        } else {
            let ips = match self
                .dns
                .resolve(DnsQuery::new(
                    domain.to_owned(),
                    self.socket_context.clone(),
                ))
                .await
            {
                Ok(ips) => ips,
                Err(error) => {
                    tracing::debug!(%domain, ?error, "SOCKS UDP DNS resolution failed; dropping datagram");
                    return Vec::new();
                }
            };
            if ips.is_empty() {
                return Vec::new();
            }
            self.dns_cache.insert(domain.to_owned(), ips.clone());
            ips
        };
        prioritize_dns_candidates(self.overlay_router.as_ref(), raw_ips)
            .await
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect()
    }

    async fn get_or_bind_overlay_udp(&self) -> Option<Arc<dyn Socks5OverlayUdpSocket>> {
        let router = self.overlay_router.as_ref()?;
        let mut guard = self.overlay_outbound.lock().await;
        if let Some(existing) = guard.as_ref() {
            return Some(existing.clone());
        }
        match router.bind_overlay_udp().await {
            Ok(sock) => {
                *guard = Some(sock.clone());
                self.overlay_bound.notify_waiters();
                Some(sock)
            }
            Err(error) => {
                tracing::debug!(?error, "failed to bind overlay UDP socket for SOCKS5");
                None
            }
        }
    }
}

#[async_trait::async_trait]
impl<H> Socks5UdpAssociation for HostSocks5UdpAssociationHandle<H>
where
    H: VirtualUdpSocketFactory,
{
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.inbound.local_addr()
    }

    async fn transfer(self: Box<Self>) -> Result<()> {
        let outbound = self
            .0
            .host
            .bind_udp(
                UdpBindOptions::socks5()
                    .with_context(self.0.socket_context.clone().with_ip_version(IpVersion::V6))
                    .with_local_addr(Some(SocketAddr::V6(SocketAddrV6::new(
                        Ipv6Addr::UNSPECIFIED,
                        0,
                        0,
                        0,
                    )))),
            )
            .await
            .map_err(SocksError::Other)?;
        tokio::select! {
            res = transfer_requests(self.0.clone(), outbound.clone()) => res,
            res = transfer_responses(self.0.as_ref(), outbound.as_ref()) => res,
            res = transfer_overlay_responses(self.0.as_ref()) => res,
        }
    }
}

async fn send_udp_to_targets<H>(
    association: &HostSocks5UdpAssociation<H>,
    outbound: &H::Socket,
    targets: &[SocketAddr],
    data: &[u8],
) -> Result<()>
where
    H: VirtualUdpSocketFactory,
{
    if let Some(router) = &association.overlay_router {
        for &candidate in targets {
            if router.has_overlay_route(candidate.ip()).await {
                if let Some(overlay_sock) = association.get_or_bind_overlay_udp().await
                    && let Err(error) = overlay_sock.send_to(data, candidate).await
                {
                    tracing::debug!(?error, %candidate, "overlay SOCKS UDP send failed");
                }
                return Ok(());
            }
        }
    }

    let mut last_err = None;
    for (idx, candidate) in targets.iter().copied().enumerate() {
        match outbound.send_to(data, ipv4_mapped_addr(candidate)).await {
            Ok(_) => {
                return Ok(());
            }
            Err(err) => {
                if idx + 1 < targets.len() {
                    tracing::debug!(
                        %candidate,
                        ?err,
                        "SOCKS UDP outbound send failed; trying next resolved address"
                    );
                }
                last_err = Some(err);
            }
        }
    }
    if let Some(err) = last_err {
        return Err(err.into());
    }
    Ok(())
}

async fn transfer_requests<H>(
    association: Arc<HostSocks5UdpAssociation<H>>,
    outbound: Arc<H::Socket>,
) -> Result<()>
where
    H: VirtualUdpSocketFactory,
{
    let mut buffer = vec![0u8; 0x10000];
    let mut inflight_domain_sends: JoinSet<Result<()>> = JoinSet::new();
    loop {
        let recv_res = loop {
            tokio::select! {
                res = association.inbound.recv_from(&mut buffer) => break res,
                Some(task_res) = inflight_domain_sends.join_next(), if !inflight_domain_sends.is_empty() => {
                    match task_res {
                        Ok(Ok(())) => {}
                        Ok(Err(err)) => return Err(err),
                        Err(join_err) => {
                            tracing::debug!(?join_err, "SOCKS UDP domain send task cancelled");
                        }
                    }
                }
            }
        };
        let (size, client) = match recv_res {
            Ok(res) => res,
            Err(err) => {
                while let Some(task_res) = inflight_domain_sends.join_next().await {
                    if let Ok(Err(send_err)) = task_res {
                        return Err(send_err);
                    }
                }
                return Err(err.into());
            }
        };
        {
            let mut pinned = association.client.lock().unwrap();
            match *pinned {
                None => *pinned = Some(client),
                Some(current) if current == client => {}
                Some(_) => continue,
            }
        }

        let (fragment, target, data) = match parse_udp_request(&buffer[..size]).await {
            Ok(parsed) => parsed,
            Err(error) => {
                tracing::debug!(?error, "discarding malformed SOCKS UDP request");
                continue;
            }
        };
        if fragment != 0 {
            tracing::debug!(fragment, "discarding fragmented SOCKS UDP request");
            continue;
        }

        match target {
            TargetAddr::Ip(address) => {
                send_udp_to_targets(association.as_ref(), outbound.as_ref(), &[address], data)
                    .await?;
            }
            TargetAddr::Domain(domain, port) => {
                if let Some(cached_ips) = association.dns_cache.get(&domain) {
                    let ordered =
                        prioritize_dns_candidates(association.overlay_router.as_ref(), cached_ips)
                            .await;
                    if !ordered.is_empty() {
                        let targets: Vec<SocketAddr> = ordered
                            .into_iter()
                            .map(|ip| SocketAddr::new(ip, port))
                            .collect();
                        send_udp_to_targets(
                            association.as_ref(),
                            outbound.as_ref(),
                            &targets,
                            data,
                        )
                        .await?;
                    }
                } else {
                    while let Some(task_res) = inflight_domain_sends.try_join_next() {
                        match task_res {
                            Ok(Ok(())) => {}
                            Ok(Err(err)) => return Err(err),
                            Err(join_err) => {
                                tracing::debug!(?join_err, "SOCKS UDP domain send task cancelled");
                            }
                        }
                    }
                    if inflight_domain_sends.len() >= MAX_INFLIGHT_UDP_DNS_TASKS {
                        tracing::debug!(
                            %domain,
                            "dropping SOCKS UDP datagram because in-flight DNS lookup limit is reached"
                        );
                        continue;
                    }
                    let assoc = association.clone();
                    let out = outbound.clone();
                    let payload = Bytes::copy_from_slice(data);
                    inflight_domain_sends.spawn(async move {
                        let targets = assoc.resolve_udp_domain(&domain, port).await;
                        if targets.is_empty() {
                            return Ok(());
                        }
                        send_udp_to_targets(assoc.as_ref(), out.as_ref(), &targets, &payload).await
                    });
                }
            }
        }
    }
}

fn write_socks5_udp_frame(scratch: &mut BytesMut, remote: SocketAddr, payload: &[u8]) {
    scratch.clear();
    scratch.put_slice(&[0, 0, 0]);
    match remote {
        SocketAddr::V4(addr) => {
            scratch.put_u8(super::codec::consts::SOCKS5_ADDR_TYPE_IPV4);
            scratch.put_slice(&addr.ip().octets());
            scratch.put_u16(addr.port());
        }
        SocketAddr::V6(addr) => {
            scratch.put_u8(super::codec::consts::SOCKS5_ADDR_TYPE_IPV6);
            scratch.put_slice(&addr.ip().octets());
            scratch.put_u16(addr.port());
        }
    }
    scratch.put_slice(payload);
}

async fn transfer_responses<H>(
    association: &HostSocks5UdpAssociation<H>,
    outbound: &H::Socket,
) -> Result<()>
where
    H: VirtualUdpSocketFactory,
{
    let mut buffer = vec![0u8; 0x10000];
    let mut scratch = BytesMut::with_capacity(65_536);
    loop {
        let (size, remote) = outbound.recv_from(&mut buffer).await?;
        let client = *association.client.lock().unwrap();
        let Some(client) = client else {
            continue;
        };
        write_socks5_udp_frame(&mut scratch, ipv4_mapped_addr(remote), &buffer[..size]);
        association.inbound.send_to(&scratch, client).await?;
    }
}

async fn transfer_overlay_responses<H>(association: &HostSocks5UdpAssociation<H>) -> Result<()>
where
    H: VirtualUdpSocketFactory,
{
    let overlay_sock = loop {
        let notified = association.overlay_bound.notified();
        tokio::pin!(notified);
        let _ = notified.as_mut().enable();
        if let Some(sock) = association.overlay_outbound.lock().await.clone() {
            break sock;
        }
        notified.await;
    };
    let mut buffer = vec![0u8; 0x10000];
    let mut scratch = BytesMut::with_capacity(65_536);
    loop {
        let (size, remote) = overlay_sock.recv_from(&mut buffer).await?;
        let client = *association.client.lock().unwrap();
        let Some(client) = client else {
            continue;
        };
        write_socks5_udp_frame(&mut scratch, remote, &buffer[..size]);
        association.inbound.send_to(&scratch, client).await?;
    }
}

fn ipv4_mapped_addr(mut address: SocketAddr) -> SocketAddr {
    if let IpAddr::V4(ipv4) = address.ip() {
        address.set_ip(IpAddr::V6(ipv4.to_ipv6_mapped()));
    }
    address
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StaticDns;

    #[async_trait::async_trait]
    impl DnsResolver for StaticDns {
        async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
            assert_eq!(query.context.ip_version, IpVersion::Both);
            let ipv6 = "2001:db8::8".parse().unwrap();
            match query.host.as_str() {
                "peer.example" => Ok(vec![ipv6, "192.0.2.8".parse().unwrap()]),
                "overlay.example" => Ok(vec!["198.51.100.44".parse().unwrap()]),
                "ipv6-only.example" => Ok(vec![ipv6]),
                host => anyhow::bail!("unexpected DNS query for {host}"),
            }
        }
    }

    #[derive(Default)]
    struct MockSocket {
        receives: Mutex<VecDeque<(Vec<u8>, SocketAddr)>>,
        sends: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
    }

    #[async_trait::async_trait]
    impl VirtualUdpSocket for MockSocket {
        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok("[::]:42000".parse().unwrap())
        }

        async fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
            self.sends.lock().unwrap().push((data.to_vec(), addr));
            Ok(data.len())
        }

        async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            let Some((data, addr)) = self.receives.lock().unwrap().pop_front() else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "mock socket queue exhausted",
                ));
            };
            buf[..data.len()].copy_from_slice(&data);
            Ok((data.len(), addr))
        }
    }

    #[derive(Default)]
    struct MockOverlayUdpSocket {
        sends: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
    }

    #[async_trait::async_trait]
    impl Socks5OverlayUdpSocket for MockOverlayUdpSocket {
        async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> io::Result<usize> {
            self.sends.lock().unwrap().push((buf.to_vec(), addr));
            Ok(buf.len())
        }

        async fn recv_from(&self, _buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed"))
        }
    }

    struct MockOverlayRouter {
        overlay_ips: Vec<IpAddr>,
        socket: Arc<MockOverlayUdpSocket>,
    }

    #[async_trait::async_trait]
    impl Socks5OverlayUdpRouter for MockOverlayRouter {
        async fn has_overlay_route(&self, dst_ip: IpAddr) -> bool {
            self.overlay_ips.contains(&dst_ip)
        }

        async fn bind_overlay_udp(&self) -> anyhow::Result<Arc<dyn Socks5OverlayUdpSocket>> {
            Ok(self.socket.clone())
        }
    }

    #[derive(Default)]
    struct MockHost {
        binds: AtomicUsize,
        options: Mutex<Vec<UdpBindOptions>>,
    }

    #[async_trait::async_trait]
    impl VirtualUdpSocketFactory for MockHost {
        type Socket = MockSocket;

        async fn bind_udp(&self, options: UdpBindOptions) -> anyhow::Result<Arc<Self::Socket>> {
            self.binds.fetch_add(1, Ordering::Relaxed);
            self.options.lock().unwrap().push(options);
            Ok(Arc::new(MockSocket::default()))
        }
    }

    fn test_association(
        inbound: Arc<MockSocket>,
        overlay_router: Option<Arc<dyn Socks5OverlayUdpRouter>>,
    ) -> HostSocks5UdpAssociation<MockHost> {
        HostSocks5UdpAssociation {
            inbound,
            host: Arc::new(MockHost::default()),
            dns: Arc::new(StaticDns),
            dns_cache: Arc::new(BoundedDnsCache::default()),
            socket_context: SocketContext::default(),
            overlay_router,
            overlay_outbound: AsyncMutex::new(None),
            overlay_bound: Notify::new(),
            client: Mutex::new(None),
        }
    }

    #[tokio::test]
    async fn resolves_and_binds_only_through_host_capabilities() {
        let host = Arc::new(MockHost::default());
        let context = SocketContext::default().with_socket_mark(Some(7));
        let runtime =
            HostSocks5ServerRuntime::new(host.clone(), Arc::new(StaticDns), context.clone());

        assert_eq!(
            runtime
                .resolve_dns(TargetAddr::Domain("peer.example".into(), 443))
                .await
                .unwrap(),
            TargetAddr::Ip("192.0.2.8:443".parse().unwrap())
        );
        assert_eq!(
            runtime
                .resolve_dns(TargetAddr::Domain("ipv6-only.example".into(), 443))
                .await
                .unwrap(),
            TargetAddr::Ip("[2001:db8::8]:443".parse().unwrap())
        );
        let association = runtime.bind_udp_association().await.unwrap();
        assert_eq!(association.local_addr().unwrap().port(), 42000);
        assert_eq!(host.binds.load(Ordering::Relaxed), 1);
        let options = host.options.lock().unwrap();
        assert_eq!(
            options[0].purpose,
            crate::socket::udp::UdpSocketPurpose::Socks5
        );
        assert_eq!(options[0].context.socket_mark, context.socket_mark);
        assert_eq!(options[0].context.ip_version, IpVersion::V6);
        assert!(
            !options[0].need_protect,
            "SOCKS5 association socket is inbound"
        );
    }

    #[tokio::test]
    async fn udp_requests_pin_first_client_and_keep_association_alive_after_fragments() {
        let client: SocketAddr = "192.0.2.1:1000".parse().unwrap();
        let other_client: SocketAddr = "192.0.2.2:1000".parse().unwrap();
        let target: SocketAddr = "198.51.100.3:53".parse().unwrap();
        let inbound = Arc::new(MockSocket::default());
        let outbound = Arc::new(MockSocket::default());

        let mut request = new_udp_header(target).unwrap();
        request.extend_from_slice(b"first");
        let mut ignored = new_udp_header(target).unwrap();
        ignored.extend_from_slice(b"ignored");
        let mut fragmented = new_udp_header(target).unwrap();
        fragmented[2] = 1;
        fragmented.extend_from_slice(b"frag");
        let mut post_frag = new_udp_header(target).unwrap();
        post_frag.extend_from_slice(b"after-frag");
        inbound.receives.lock().unwrap().extend([
            (request, client),
            (ignored, other_client),
            (fragmented, client),
            (post_frag, client),
        ]);

        let association = Arc::new(test_association(inbound, None));
        let err = transfer_requests(association.clone(), outbound.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(err, SocksError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof)
        );

        assert_eq!(*association.client.lock().unwrap(), Some(client));
        let sends = outbound.sends.lock().unwrap();
        assert_eq!(sends.len(), 2);
        assert_eq!(sends[0].0, b"first");
        assert_eq!(sends[0].1, "[::ffff:198.51.100.3]:53".parse().unwrap());
        assert_eq!(sends[1].0, b"after-frag");
        assert_eq!(sends[1].1, "[::ffff:198.51.100.3]:53".parse().unwrap());
    }

    #[tokio::test]
    async fn udp_requests_resolve_domain_targets_and_route_overlay_destinations() {
        let client: SocketAddr = "192.0.2.1:1000".parse().unwrap();
        let inbound = Arc::new(MockSocket::default());
        let outbound = Arc::new(MockSocket::default());
        let overlay_socket = Arc::new(MockOverlayUdpSocket::default());
        let router = Arc::new(MockOverlayRouter {
            overlay_ips: vec!["198.51.100.44".parse().unwrap()],
            socket: overlay_socket.clone(),
        });

        let mut direct_domain = new_udp_header(("peer.example", 53)).unwrap();
        direct_domain.extend_from_slice(b"dns-direct");
        let mut bad_domain = new_udp_header(("missing.example", 53)).unwrap();
        bad_domain.extend_from_slice(b"dns-miss");
        let mut overlay_domain = new_udp_header(("overlay.example", 5353)).unwrap();
        overlay_domain.extend_from_slice(b"dns-overlay");
        inbound.receives.lock().unwrap().extend([
            (direct_domain, client),
            (bad_domain, client),
            (overlay_domain, client),
        ]);

        let association = Arc::new(test_association(inbound, Some(router)));
        let err = transfer_requests(association, outbound.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(err, SocksError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof)
        );

        let direct_sends = outbound.sends.lock().unwrap();
        assert_eq!(direct_sends.len(), 1);
        assert_eq!(direct_sends[0].0, b"dns-direct");
        assert_eq!(direct_sends[0].1, "[::ffff:192.0.2.8]:53".parse().unwrap());

        let overlay_sends = overlay_socket.sends.lock().unwrap();
        assert_eq!(overlay_sends.len(), 1);
        assert_eq!(overlay_sends[0].0, b"dns-overlay");
        assert_eq!(overlay_sends[0].1, "198.51.100.44:5353".parse().unwrap());
    }

    #[test]
    fn udp_response_preserves_ipv6_wire_family_for_mapped_ipv4() {
        let remote = ipv4_mapped_addr("198.51.100.3:53".parse().unwrap());
        let header = new_udp_header(remote).unwrap();

        assert_eq!(
            header[3],
            crate::gateway::socks5::codec::consts::SOCKS5_ADDR_TYPE_IPV6
        );
    }

    #[tokio::test]
    async fn resolves_overlay_ipv6_before_non_overlay_ipv4_and_routes_ipv6_overlay_udp() {
        struct MixedDns;

        #[async_trait::async_trait]
        impl DnsResolver for MixedDns {
            async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
                match query.host.as_str() {
                    "mixed-overlay.example" => Ok(vec![
                        "192.0.2.8".parse().unwrap(),
                        "fd00::2".parse().unwrap(),
                    ]),
                    "dual.example" => Ok(vec![
                        "192.0.2.9".parse().unwrap(),
                        "2001:db8::9".parse().unwrap(),
                    ]),
                    host => anyhow::bail!("unexpected host {host}"),
                }
            }
        }

        #[derive(Default)]
        struct FailIpv4UdpSocket {
            receives: Mutex<VecDeque<(Vec<u8>, SocketAddr)>>,
            sends: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
        }

        #[async_trait::async_trait]
        impl VirtualUdpSocket for FailIpv4UdpSocket {
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok("[::]:42001".parse().unwrap())
            }

            async fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
                if let IpAddr::V6(v6) = addr.ip()
                    && v6.to_ipv4_mapped().is_some()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::NetworkUnreachable,
                        "ipv4 unreachable",
                    ));
                }
                self.sends.lock().unwrap().push((data.to_vec(), addr));
                Ok(data.len())
            }

            async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
                let Some((data, addr)) = self.receives.lock().unwrap().pop_front() else {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "mock socket queue exhausted",
                    ));
                };
                buf[..data.len()].copy_from_slice(&data);
                Ok((data.len(), addr))
            }
        }

        #[derive(Default)]
        struct FailIpv4UdpHost;

        #[async_trait::async_trait]
        impl VirtualUdpSocketFactory for FailIpv4UdpHost {
            type Socket = FailIpv4UdpSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                Ok(Arc::new(FailIpv4UdpSocket::default()))
            }
        }

        let overlay_socket = Arc::new(MockOverlayUdpSocket::default());
        let router: Arc<dyn Socks5OverlayUdpRouter> = Arc::new(MockOverlayRouter {
            overlay_ips: vec!["fd00::2".parse().unwrap()],
            socket: overlay_socket.clone(),
        });

        let host = Arc::new(MockHost::default());
        let runtime =
            HostSocks5ServerRuntime::new(host, Arc::new(MixedDns), SocketContext::default())
                .with_overlay_router(router.clone());
        let candidates = runtime
            .resolve_dns_candidates(TargetAddr::Domain("mixed-overlay.example".into(), 443))
            .await
            .unwrap();
        assert_eq!(
            candidates,
            vec![
                "[fd00::2]:443".parse::<SocketAddr>().unwrap(),
                "192.0.2.8:443".parse::<SocketAddr>().unwrap(),
            ]
        );

        let dual = runtime
            .resolve_dns_candidates(TargetAddr::Domain("dual.example".into(), 443))
            .await
            .unwrap();
        assert_eq!(
            dual,
            vec![
                "192.0.2.9:443".parse::<SocketAddr>().unwrap(),
                "[2001:db8::9]:443".parse::<SocketAddr>().unwrap(),
            ]
        );

        let client: SocketAddr = "[::1]:1000".parse().unwrap();
        let inbound = Arc::new(FailIpv4UdpSocket::default());
        let mut overlay_req = new_udp_header(("mixed-overlay.example", 5353)).unwrap();
        overlay_req.extend_from_slice(b"v6-overlay");
        let mut fallback_req = new_udp_header(("dual.example", 53)).unwrap();
        fallback_req.extend_from_slice(b"v6-fallback");
        inbound
            .receives
            .lock()
            .unwrap()
            .extend([(overlay_req, client), (fallback_req, client)]);

        let association = Arc::new(HostSocks5UdpAssociation {
            inbound,
            host: Arc::new(FailIpv4UdpHost),
            dns: Arc::new(MixedDns),
            dns_cache: Arc::new(BoundedDnsCache::default()),
            socket_context: SocketContext::default(),
            overlay_router: Some(router),
            overlay_outbound: AsyncMutex::new(None),
            overlay_bound: Notify::new(),
            client: Mutex::new(None),
        });
        let outbound = Arc::new(FailIpv4UdpSocket::default());
        let err = transfer_requests(association, outbound.clone())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            SocksError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof
        ));

        let overlay_sends = overlay_socket.sends.lock().unwrap();
        assert_eq!(overlay_sends.len(), 1);
        assert_eq!(overlay_sends[0].0, b"v6-overlay");
        assert_eq!(overlay_sends[0].1, "[fd00::2]:5353".parse().unwrap());

        let direct_sends = outbound.sends.lock().unwrap();
        assert_eq!(direct_sends.len(), 1);
        assert_eq!(direct_sends[0].0, b"v6-fallback");
        assert_eq!(direct_sends[0].1, "[2001:db8::9]:53".parse().unwrap());
    }

    #[tokio::test]
    async fn slow_dns_resolution_does_not_block_subsequent_udp_datagrams() {
        struct SlowDns {
            gate: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl DnsResolver for SlowDns {
            async fn resolve(&self, query: DnsQuery) -> anyhow::Result<Vec<IpAddr>> {
                assert_eq!(query.host, "slow.example");
                self.gate.notified().await;
                Ok(vec!["192.0.2.55".parse().unwrap()])
            }
        }

        struct AsyncChannelSocket {
            rx: AsyncMutex<tokio::sync::mpsc::Receiver<(Vec<u8>, SocketAddr)>>,
            sends: Mutex<Vec<(Vec<u8>, SocketAddr)>>,
        }

        #[async_trait::async_trait]
        impl VirtualUdpSocket for AsyncChannelSocket {
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok("[::]:42002".parse().unwrap())
            }

            async fn send_to(&self, data: &[u8], addr: SocketAddr) -> io::Result<usize> {
                self.sends.lock().unwrap().push((data.to_vec(), addr));
                Ok(data.len())
            }

            async fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
                let Some((data, addr)) = self.rx.lock().await.recv().await else {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "channel closed",
                    ));
                };
                buf[..data.len()].copy_from_slice(&data);
                Ok((data.len(), addr))
            }
        }

        struct DummyHost;

        #[async_trait::async_trait]
        impl VirtualUdpSocketFactory for DummyHost {
            type Socket = AsyncChannelSocket;

            async fn bind_udp(
                &self,
                _options: UdpBindOptions,
            ) -> anyhow::Result<Arc<Self::Socket>> {
                unreachable!()
            }
        }

        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let inbound = Arc::new(AsyncChannelSocket {
            rx: AsyncMutex::new(rx),
            sends: Mutex::new(Vec::new()),
        });
        let outbound = Arc::new(AsyncChannelSocket {
            rx: AsyncMutex::new(tokio::sync::mpsc::channel(1).1),
            sends: Mutex::new(Vec::new()),
        });
        let dns_gate = Arc::new(Notify::new());
        let association = Arc::new(HostSocks5UdpAssociation {
            inbound,
            host: Arc::new(DummyHost),
            dns: Arc::new(SlowDns {
                gate: dns_gate.clone(),
            }),
            dns_cache: Arc::new(BoundedDnsCache::default()),
            socket_context: SocketContext::default(),
            overlay_router: None,
            overlay_outbound: AsyncMutex::new(None),
            overlay_bound: Notify::new(),
            client: Mutex::new(None),
        });

        let client: SocketAddr = "192.0.2.1:1000".parse().unwrap();
        let mut slow_req = new_udp_header(("slow.example", 53)).unwrap();
        slow_req.extend_from_slice(b"slow-dns");
        let mut fast_req =
            new_udp_header("198.51.100.77:5353".parse::<SocketAddr>().unwrap()).unwrap();
        fast_req.extend_from_slice(b"fast-ip");

        tx.send((slow_req, client)).await.unwrap();
        tx.send((fast_req, client)).await.unwrap();

        let task = tokio::spawn(transfer_requests(association, outbound.clone()));

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !outbound.sends.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("IP datagram must bypass blocked uncached DNS lookup");

        assert_eq!(outbound.sends.lock().unwrap()[0].0, b"fast-ip");

        dns_gate.notify_waiters();
        drop(tx);
        let err = task.await.unwrap().unwrap_err();
        assert!(matches!(
            err,
            SocksError::Io(ref io_err) if io_err.kind() == io::ErrorKind::UnexpectedEof
        ));
        assert_eq!(outbound.sends.lock().unwrap().len(), 2);
        assert_eq!(outbound.sends.lock().unwrap()[1].0, b"slow-dns");
    }
}
