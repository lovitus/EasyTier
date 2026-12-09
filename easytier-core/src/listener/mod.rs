use std::{collections::HashMap, fmt::Debug, future::Future, pin::Pin, sync::Arc, time::Duration};

use async_trait::async_trait;
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
use url::Url;

use crate::{
    connectivity::{
        hole_punch::port_mapping::{
            UdpPortMappingPlatform, mapped_listener_url, resolve_external_mapped_socket_addr,
            should_map_udp_listener, start_external_udp_port_mapping,
        },
        stun::StunInfoProvider,
    },
    events::{CoreEvent, CoreEventSink},
    socket::{SocketContext, SocketListener},
};

pub mod plan;
#[cfg(any(
    test,
    all(
        feature = "wasm-host-tunnel",
        not(feature = "wasm-host-tunnel-outbound")
    )
))]
pub(crate) mod queue;
pub mod transport;

pub trait ExternalListenerFactory<Accepted>: Send + Sync + 'static
where
    Accepted: Send + 'static,
{
    fn supports_scheme(&self, scheme: &str) -> bool;

    fn create(
        &self,
        request: ExternalListenerRequest,
    ) -> Box<dyn SocketListener<Accepted = Accepted>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalListenerRequest {
    pub url: Url,
    pub socket_context: SocketContext,
}

/// One listener supplied by the Host rather than the portable TOML model.
/// Host listeners are mandatory: startup fails when one cannot bind.
pub type HostListenerRegistration = ExternalListenerRequest;

#[async_trait]
pub trait AcceptedSocketHandler<Accepted>: Send + Sync {
    async fn handle_accepted_socket(&self, accepted: Accepted) -> anyhow::Result<()>;
}

#[async_trait]
impl<Accepted, F, Fut> AcceptedSocketHandler<Accepted> for F
where
    Accepted: Send + 'static,
    F: Fn(Accepted) -> Fut + Send + Sync,
    Fut: Future<Output = anyhow::Result<()>> + Send,
{
    async fn handle_accepted_socket(&self, accepted: Accepted) -> anyhow::Result<()> {
        self(accepted).await
    }
}

#[derive(Debug, Default)]
pub(crate) struct RunningListenerRegistry {
    listeners: std::sync::Mutex<Vec<(Url, usize)>>,
}

impl RunningListenerRegistry {
    pub(crate) fn running_listeners(&self) -> Vec<Url> {
        self.listeners
            .lock()
            .unwrap()
            .iter()
            .map(|(url, _)| url.clone())
            .collect()
    }

    fn register(self: &Arc<Self>, url: Url) -> RunningListenerRegistration {
        let mut listeners = self.listeners.lock().unwrap();
        if let Some((_, count)) = listeners.iter_mut().find(|(listener, _)| listener == &url) {
            *count += 1;
        } else {
            listeners.push((url.clone(), 1));
        }
        RunningListenerRegistration {
            registry: self.clone(),
            url,
        }
    }

    fn unregister(&self, url: &Url) {
        let mut listeners = self.listeners.lock().unwrap();
        let Some(index) = listeners.iter().position(|(listener, _)| listener == url) else {
            return;
        };
        if listeners[index].1 == 1 {
            listeners.remove(index);
        } else {
            listeners[index].1 -= 1;
        }
    }
}

struct RunningListenerRegistration {
    registry: Arc<RunningListenerRegistry>,
    url: Url,
}

impl Drop for RunningListenerRegistration {
    fn drop(&mut self) {
        self.registry.unregister(&self.url);
    }
}

impl crate::connectivity::LocalListenerUrls for RunningListenerRegistry {
    fn local_listener_urls(&self) -> Vec<Url> {
        self.running_listeners()
    }
}

type ListenerCreatorArc<Accepted> =
    Arc<dyn Fn() -> Box<dyn SocketListener<Accepted = Accepted>> + Send + Sync>;

#[derive(Clone)]
pub(crate) struct ListenerFactory<Accepted> {
    creator: ListenerCreatorArc<Accepted>,
    must_succeed: bool,
    wildcard_group: Option<u32>,
}

impl<Accepted> ListenerFactory<Accepted> {
    pub(crate) fn new<C>(creator: C, must_succeed: bool) -> Self
    where
        C: Fn() -> Box<dyn SocketListener<Accepted = Accepted>> + Send + Sync + 'static,
    {
        Self {
            creator: Arc::new(creator),
            must_succeed,
            wildcard_group: None,
        }
    }

    pub(crate) fn with_wildcard_group(mut self, wildcard_group: Option<u32>) -> Self {
        self.wildcard_group = wildcard_group;
        self
    }
}

#[derive(Debug, Clone)]
pub struct ListenerManagerOptions {
    pub listen_retry_delay: Duration,
    pub accept_retry_delay: Duration,
}

impl Default for ListenerManagerOptions {
    fn default() -> Self {
        Self {
            listen_retry_delay: Duration::from_millis(100),
            accept_retry_delay: Duration::from_millis(100),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ListenerPortMappingConfig {
    pub(crate) platform: Arc<dyn UdpPortMappingPlatform>,
    pub(crate) stun: Option<Arc<dyn StunInfoProvider>>,
}

pub struct ListenerManager<Accepted, H: ?Sized> {
    factories: Vec<ListenerFactory<Accepted>>,
    handler: Arc<H>,
    events: Arc<dyn CoreEventSink>,
    registry: Arc<RunningListenerRegistry>,
    port_mapping: Option<ListenerPortMappingConfig>,
    options: ListenerManagerOptions,
    operation: Mutex<()>,
    cancel: CancellationToken,
    tasks: Mutex<JoinSet<()>>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    accepted_tasks: AcceptedTaskSpawner,
    accepted_task_rx: std::sync::Mutex<Option<mpsc::UnboundedReceiver<AcceptedTask>>>,
}

type AcceptedTask = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

#[derive(Clone)]
struct AcceptedTaskSpawner {
    tx: mpsc::UnboundedSender<AcceptedTask>,
}

impl AcceptedTaskSpawner {
    fn new() -> (Self, mpsc::UnboundedReceiver<AcceptedTask>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, rx)
    }

    fn spawn<F>(&self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if self.tx.send(Box::pin(future)).is_err() {
            tracing::warn!("accepted socket handler task runner stopped");
        }
    }
}

impl<Accepted, H> ListenerManager<Accepted, H>
where
    Accepted: Send + 'static,
    H: AcceptedSocketHandler<Accepted> + ?Sized + 'static,
{
    pub fn new_with_events(handler: Arc<H>, events: Arc<dyn CoreEventSink>) -> Self {
        Self::new_with_options(handler, events, ListenerManagerOptions::default())
    }

    pub fn new_with_options(
        handler: Arc<H>,
        events: Arc<dyn CoreEventSink>,
        options: ListenerManagerOptions,
    ) -> Self {
        Self::new_with_registry(
            handler,
            events,
            Arc::new(RunningListenerRegistry::default()),
            options,
        )
    }

    pub(crate) fn new_with_registry(
        handler: Arc<H>,
        events: Arc<dyn CoreEventSink>,
        registry: Arc<RunningListenerRegistry>,
        options: ListenerManagerOptions,
    ) -> Self {
        let (accepted_tasks, accepted_task_rx) = AcceptedTaskSpawner::new();
        Self {
            factories: Vec::new(),
            handler,
            events,
            registry,
            port_mapping: None,
            options,
            operation: Mutex::new(()),
            cancel: CancellationToken::new(),
            tasks: Mutex::new(JoinSet::new()),
            handler_tasks: Arc::new(Mutex::new(JoinSet::new())),
            accepted_tasks,
            accepted_task_rx: std::sync::Mutex::new(Some(accepted_task_rx)),
        }
    }

    pub fn add_listener<C>(&mut self, creator: C, must_succeed: bool)
    where
        C: Fn() -> Box<dyn SocketListener<Accepted = Accepted>> + Send + Sync + 'static,
    {
        self.factories
            .push(ListenerFactory::new(creator, must_succeed));
    }

    pub(crate) fn add_factory(&mut self, factory: ListenerFactory<Accepted>) {
        self.factories.push(factory);
    }

    pub(crate) fn set_port_mapping(&mut self, port_mapping: Option<ListenerPortMappingConfig>) {
        self.port_mapping = port_mapping;
    }

    pub async fn run(&self) -> anyhow::Result<()> {
        let _operation = self.operation.lock().await;
        if self.cancel.is_cancelled() {
            anyhow::bail!("listener manager is stopped");
        }
        let accepted_task_rx = self
            .accepted_task_rx
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("listener manager is one-shot and already ran"))?;
        enum InitialListenState<Accepted>
        where
            Accepted: Send + 'static,
        {
            Deferred,
            Ready(Box<RegisteredListener<Accepted>>),
            SuppressedPermanentFailure,
        }

        type InitialListenOutcome<Accepted> =
            Option<Result<Box<dyn SocketListener<Accepted = Accepted>>, (Url, anyhow::Error)>>;

        let mut initial_outcomes: Vec<InitialListenOutcome<Accepted>> =
            Vec::with_capacity(self.factories.len());
        let mut wildcard_group_succeeded: HashMap<u32, bool> = HashMap::new();

        for factory in &self.factories {
            if factory.wildcard_group.is_some() || factory.must_succeed {
                let result = tokio::select! {
                    _ = self.cancel.cancelled() => {
                        anyhow::bail!("listener manager stopped during startup")
                    }
                    result = listen_once_with_url(factory.creator.clone()) => result,
                };
                match (factory.wildcard_group, result) {
                    (None, Err((_, err))) => {
                        return Err(err.context("required listener failed to start"));
                    }
                    (Some(group_id), Ok(listener)) => {
                        wildcard_group_succeeded.insert(group_id, true);
                        initial_outcomes.push(Some(Ok(listener)));
                    }
                    (Some(group_id), Err((url, err))) => {
                        wildcard_group_succeeded.entry(group_id).or_insert(false);
                        initial_outcomes.push(Some(Err((url, err))));
                    }
                    (None, Ok(listener)) => {
                        initial_outcomes.push(Some(Ok(listener)));
                    }
                }
            } else {
                initial_outcomes.push(None);
            }
        }
        if self.cancel.is_cancelled() {
            anyhow::bail!("listener manager stopped during startup");
        }
        for (group_id, any_succeeded) in &wildcard_group_succeeded {
            if !any_succeeded {
                let first_error = self
                    .factories
                    .iter()
                    .zip(initial_outcomes.iter_mut())
                    .find_map(|(factory, outcome)| {
                        if factory.wildcard_group == Some(*group_id)
                            && let Some(Err((_, err))) = outcome.take()
                        {
                            Some(err)
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| {
                        anyhow::anyhow!("all wildcard group {group_id} listeners failed")
                    });
                return Err(first_error.context("required wildcard listener group failed to start"));
            }
        }
        let initial_states = self
            .factories
            .iter()
            .zip(initial_outcomes)
            .map(|(factory, outcome)| match outcome {
                None => InitialListenState::Deferred,
                Some(Ok(listener)) => InitialListenState::Ready(Box::new(RegisteredListener::new(
                    listener,
                    self.events.clone(),
                    self.registry.clone(),
                    self.port_mapping.clone(),
                ))),
                Some(Err((url, err))) => {
                    if is_permanent_address_family_error(&err) {
                        tracing::warn!(
                            ?err,
                            %url,
                            wildcard_group = ?factory.wildcard_group,
                            "wildcard listener address family unavailable; suppressing retry"
                        );
                        self.events.emit(CoreEvent::ListenerAddFailed {
                            url,
                            error: format!("{err:?}"),
                            retry_count: 1,
                            will_retry: false,
                        });
                        InitialListenState::SuppressedPermanentFailure
                    } else {
                        InitialListenState::Deferred
                    }
                }
            })
            .collect::<Vec<_>>();

        let mut tasks = self.tasks.lock().await;
        tasks.spawn(run_accepted_task_runner(
            accepted_task_rx,
            self.handler_tasks.clone(),
            self.cancel.clone(),
        ));

        for (factory, initial_state) in self.factories.iter().zip(initial_states) {
            let initial_listener = match initial_state {
                InitialListenState::Deferred => None,
                InitialListenState::Ready(registered) => Some(*registered),
                InitialListenState::SuppressedPermanentFailure => continue,
            };
            let cancel = self.cancel.clone();
            let listener = run_listener(
                factory.creator.clone(),
                self.handler.clone(),
                self.events.clone(),
                self.registry.clone(),
                self.port_mapping.clone(),
                self.options.clone(),
                self.accepted_tasks.clone(),
                initial_listener,
            );
            tasks.spawn(async move {
                tokio::select! {
                    _ = cancel.cancelled() => {}
                    _ = listener => {}
                }
            });
        }

        Ok(())
    }

    pub async fn stop(&self) {
        self.cancel.cancel();
        let _operation = self.operation.lock().await;
        let mut tasks = self.tasks.lock().await;
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        drop(tasks);

        let mut handler_tasks = self.handler_tasks.lock().await;
        handler_tasks.abort_all();
        while handler_tasks.join_next().await.is_some() {}
    }
}

async fn listen_once_with_url<Accepted>(
    creator: ListenerCreatorArc<Accepted>,
) -> Result<Box<dyn SocketListener<Accepted = Accepted>>, (Url, anyhow::Error)>
where
    Accepted: Send + 'static,
{
    let mut listener = creator();
    let local_url = listener.local_url();
    match listener.listen().await {
        Ok(()) => Ok(listener),
        Err(err) => Err((
            local_url.clone(),
            err.context(format!("failed to listen on {local_url}")),
        )),
    }
}

fn is_permanent_address_family_io_error(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::AddrNotAvailable
    ) {
        return true;
    }
    let Some(raw) = error.raw_os_error() else {
        return false;
    };
    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    {
        // EPROTONOSUPPORT (120), EAFNOSUPPORT (124), EADDRNOTAVAIL (126)
        matches!(raw, 120 | 124 | 126)
    }
    #[cfg(all(
        target_os = "linux",
        not(any(target_arch = "mips", target_arch = "mips64"))
    ))]
    {
        // EPROTONOSUPPORT (93), EAFNOSUPPORT (97), EADDRNOTAVAIL (99)
        matches!(raw, 93 | 97 | 99)
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        // EPROTONOSUPPORT (43), EAFNOSUPPORT (47), EADDRNOTAVAIL (49)
        matches!(raw, 43 | 47 | 49)
    }
    #[cfg(windows)]
    {
        // WSAEPROTONOSUPPORT (10043), WSAEAFNOSUPPORT (10047), WSAEADDRNOTAVAIL (10049)
        matches!(raw, 10043 | 10047 | 10049)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        windows
    )))]
    {
        let _ = raw;
        false
    }
}

fn is_permanent_address_family_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(is_permanent_address_family_io_error)
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_listener<Accepted, H>(
    creator: ListenerCreatorArc<Accepted>,
    handler: Arc<H>,
    events: Arc<dyn CoreEventSink>,
    registry: Arc<RunningListenerRegistry>,
    port_mapping: Option<ListenerPortMappingConfig>,
    options: ListenerManagerOptions,
    accepted_tasks: AcceptedTaskSpawner,
    mut initial_listener: Option<RegisteredListener<Accepted>>,
) where
    Accepted: Send + 'static,
    H: AcceptedSocketHandler<Accepted> + ?Sized + 'static,
{
    let mut listen_error_count: usize = 0;
    loop {
        let registered_listener = match initial_listener.take() {
            Some(listener) => listener,
            None => {
                let mut listener = creator();
                match listener.listen().await {
                    Ok(()) => {
                        listen_error_count = 0;
                        RegisteredListener::new(
                            listener,
                            events.clone(),
                            registry.clone(),
                            port_mapping.clone(),
                        )
                    }
                    Err(error) => {
                        listen_error_count = listen_error_count.saturating_add(1);
                        events.emit(CoreEvent::ListenerAddFailed {
                            url: listener.local_url(),
                            error: format!("{error:?}"),
                            retry_count: listen_error_count,
                            will_retry: true,
                        });
                        tracing::error!(?error, ?listener, "listener listen error");
                        drop(listener);
                        crate::foundation::time::sleep(options.listen_retry_delay).await;
                        continue;
                    }
                }
            }
        };
        let mut listener = registered_listener.listener;
        let registration = registered_listener.registration;

        loop {
            let listener_url = listener.local_url();
            let accepted = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    events.emit(CoreEvent::ListenerAcceptFailed {
                        url: listener_url.clone(),
                        error: format!("{error:?}"),
                    });
                    tracing::error!(?error, ?listener, "listener accept error");
                    break;
                }
            };

            events.emit(CoreEvent::ListenerSocketAccepted {
                url: listener_url.clone(),
            });
            let handler = handler.clone();
            let events = events.clone();
            accepted_tasks.spawn(async move {
                if let Err(error) = handler.handle_accepted_socket(accepted).await {
                    events.emit(CoreEvent::ListenerAcceptedSocketHandleFailed {
                        url: listener_url,
                        error: format!("{error:?}"),
                    });
                }
            });
        }
        drop(listener);
        drop(registration);
        crate::foundation::time::sleep(options.accept_retry_delay).await;
    }
}

async fn run_accepted_task_runner(
    mut accepted_task_rx: mpsc::UnboundedReceiver<AcceptedTask>,
    handler_tasks: Arc<Mutex<JoinSet<()>>>,
    cancel: CancellationToken,
) {
    // Preserve the reaping deadline when new accepts win the select.
    let mut reap_interval = crate::foundation::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            maybe_task = accepted_task_rx.recv() => {
                match maybe_task {
                    Some(task) => {
                        handler_tasks.lock().await.spawn(task);
                    }
                    None => break,
                }
            }
            _ = reap_interval.tick() => {
                let mut handler_tasks = handler_tasks.lock().await;
                while let Some(task) = handler_tasks.try_join_next() {
                    if let Err(error) = task {
                        tracing::error!(?error, "accepted socket handler task failed");
                    }
                }
            }
        }
    }

    let mut handler_tasks = handler_tasks.lock().await;
    if cancel.is_cancelled() {
        handler_tasks.abort_all();
    }
    while let Some(task) = handler_tasks.join_next().await {
        if let Err(error) = task {
            tracing::error!(?error, "accepted socket handler task failed");
        }
    }
}

const PORT_MAPPING_REFRESH_INTERVAL: Duration = Duration::from_secs(60);

async fn run_quic_hy2_port_mapping_task(
    url: Url,
    events: Arc<dyn CoreEventSink>,
    registry: Arc<RunningListenerRegistry>,
    pm_cfg: ListenerPortMappingConfig,
) {
    let mapping = match start_external_udp_port_mapping(pm_cfg.platform.clone(), events, &url).await
    {
        Ok(Some(mapping)) => mapping,
        Ok(None) => return,
        Err(error) => {
            tracing::debug!(?error, %url, "quic-hy2 udp port mapping skipped/failed");
            return;
        }
    };

    let mut current_mapped_addr = None;
    let mut mapped_registration = None;
    let mut initial_delays = [0u64, 1, 2, 5, 10, 15].into_iter();
    loop {
        let delay = match initial_delays.next() {
            Some(secs) => Duration::from_secs(secs),
            None => PORT_MAPPING_REFRESH_INTERVAL,
        };
        if !delay.is_zero() {
            crate::foundation::time::sleep(delay).await;
        }
        let stun_info = pm_cfg.stun.as_deref().map(StunInfoProvider::get_stun_info);
        let next_mapped_addr = resolve_external_mapped_socket_addr(
            stun_info.as_ref(),
            mapping.gateway_external_ip,
            mapping.gateway_external_port,
        );
        if next_mapped_addr != current_mapped_addr {
            current_mapped_addr = next_mapped_addr;
            drop(mapped_registration.take());
            mapped_registration = next_mapped_addr.map(|mapped_addr| {
                mapping.lease.public_addr_resolved(mapped_addr);
                registry.register(mapped_listener_url(&url, mapped_addr))
            });
        }
    }
}

struct RegisteredListener<Accepted>
where
    Accepted: Send + 'static,
{
    listener: Box<dyn SocketListener<Accepted = Accepted>>,
    registration: ListenerRegistration,
}

impl<Accepted> RegisteredListener<Accepted>
where
    Accepted: Send + 'static,
{
    fn new(
        listener: Box<dyn SocketListener<Accepted = Accepted>>,
        events: Arc<dyn CoreEventSink>,
        registry: Arc<RunningListenerRegistry>,
        port_mapping: Option<ListenerPortMappingConfig>,
    ) -> Self {
        let url = listener.local_url();
        let registration = registry.register(url.clone());
        events.emit(CoreEvent::ListenerAdded {
            url: url.clone(),
            connection_counter: listener.connection_counter(),
        });
        let port_mapping_task =
            if url.scheme().eq_ignore_ascii_case("quic-hy2") && should_map_udp_listener(&url) {
                port_mapping.map(|pm_cfg| {
                    let url = url.clone();
                    let events = events.clone();
                    let registry = registry.clone();
                    AbortOnDropHandle::new(tokio::spawn(run_quic_hy2_port_mapping_task(
                        url, events, registry, pm_cfg,
                    )))
                })
            } else {
                None
            };
        Self {
            listener,
            registration: ListenerRegistration {
                url,
                events,
                registry: Some(registration),
                port_mapping_task,
            },
        }
    }
}

struct ListenerRegistration {
    url: Url,
    events: Arc<dyn CoreEventSink>,
    registry: Option<RunningListenerRegistration>,
    port_mapping_task: Option<AbortOnDropHandle<()>>,
}

impl Drop for ListenerRegistration {
    fn drop(&mut self) {
        drop(self.port_mapping_task.take());
        drop(self.registry.take());
        self.events.emit(CoreEvent::ListenerRemoved {
            url: self.url.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        fmt,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::*;

    #[derive(Debug)]
    struct MockListener {
        url: Url,
        listen_results: Arc<Mutex<VecDeque<anyhow::Result<()>>>>,
        accepts: Arc<Mutex<VecDeque<anyhow::Result<usize>>>>,
        listen_count: Arc<AtomicUsize>,
        drop_count: Arc<AtomicUsize>,
    }

    impl Drop for MockListener {
        fn drop(&mut self) {
            self.drop_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[async_trait]
    impl SocketListener for MockListener {
        type Accepted = usize;

        async fn listen(&mut self) -> anyhow::Result<()> {
            self.listen_count.fetch_add(1, Ordering::Relaxed);
            self.listen_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))
        }

        async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
            let next_accept = self.accepts.lock().unwrap().pop_front();
            match next_accept {
                Some(ret) => ret,
                None => std::future::pending().await,
            }
        }

        fn local_url(&self) -> Url {
            self.url.clone()
        }
    }

    #[derive(Debug)]
    struct BlockingListenListener {
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SocketListener for BlockingListenListener {
        type Accepted = usize;

        async fn listen(&mut self) -> anyhow::Result<()> {
            self.started.notify_one();
            std::future::pending().await
        }

        async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
            std::future::pending().await
        }

        fn local_url(&self) -> Url {
            "mock://blocking-start".parse().unwrap()
        }
    }

    #[derive(Debug, Default)]
    struct MockHandler {
        accepted: Mutex<Vec<usize>>,
        accepted_notify: tokio::sync::Notify,
    }

    #[async_trait]
    impl AcceptedSocketHandler<usize> for MockHandler {
        async fn handle_accepted_socket(&self, accepted: usize) -> anyhow::Result<()> {
            self.accepted.lock().unwrap().push(accepted);
            self.accepted_notify.notify_one();
            Ok(())
        }
    }

    #[derive(Default)]
    struct Events {
        events: Mutex<Vec<CoreEvent>>,
    }

    impl Debug for Events {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Events").finish()
        }
    }

    impl CoreEventSink for Events {
        fn emit(&self, event: CoreEvent) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[test]
    fn running_listener_registry_reference_counts_duplicate_urls() {
        let registry = Arc::new(RunningListenerRegistry::default());
        let url: Url = "tcp://127.0.0.1:11010".parse().unwrap();
        let first = registry.register(url.clone());
        let second = registry.register(url.clone());
        assert_eq!(registry.running_listeners(), vec![url.clone()]);

        drop(first);
        assert_eq!(registry.running_listeners(), vec![url.clone()]);
        drop(second);
        assert!(registry.running_listeners().is_empty());
    }

    #[tokio::test]
    async fn required_listener_reuses_successful_initial_listen() {
        let handler = Arc::new(MockHandler::default());
        let events = Arc::new(Events::default());
        let listen_count = Arc::new(AtomicUsize::new(0));
        let drop_count = Arc::new(AtomicUsize::new(0));
        let accepts = Arc::new(Mutex::new(VecDeque::from([Ok::<_, anyhow::Error>(7)])));
        let mut manager = ListenerManager::new_with_options(
            handler.clone(),
            events.clone(),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(1),
            },
        );

        let listener_accepts = accepts.clone();
        let listener_listen_count = listen_count.clone();
        let listener_drop_count = drop_count.clone();
        manager.add_listener(
            move || {
                Box::new(MockListener {
                    url: "mock://required".parse().unwrap(),
                    listen_results: Arc::new(Mutex::new(VecDeque::from([Ok(())]))),
                    accepts: listener_accepts.clone(),
                    listen_count: listener_listen_count.clone(),
                    drop_count: listener_drop_count.clone(),
                })
            },
            true,
        );

        manager.run().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), handler.accepted_notify.notified())
            .await
            .expect("required listener did not handle the accepted socket");

        assert_eq!(listen_count.load(Ordering::Relaxed), 1);
        assert_eq!(handler.accepted.lock().unwrap().as_slice(), &[7]);
        assert!(
            events
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event, CoreEvent::ListenerAdded { .. }))
        );
    }

    #[tokio::test]
    async fn optional_listener_retries_until_listen_succeeds() {
        let handler = Arc::new(MockHandler::default());
        let events = Arc::new(Events::default());
        let listen_count = Arc::new(AtomicUsize::new(0));
        let listen_results = Arc::new(Mutex::new(VecDeque::from([
            Err(anyhow::anyhow!("not ready")),
            Ok(()),
        ])));
        let accepts = Arc::new(Mutex::new(VecDeque::from([Ok::<_, anyhow::Error>(3)])));
        let mut manager = ListenerManager::new_with_options(
            handler.clone(),
            events.clone(),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(1),
            },
        );

        let listener_results = listen_results.clone();
        let listener_accepts = accepts.clone();
        let listener_listen_count = listen_count.clone();
        manager.add_listener(
            move || {
                Box::new(MockListener {
                    url: "mock://optional".parse().unwrap(),
                    listen_results: listener_results.clone(),
                    accepts: listener_accepts.clone(),
                    listen_count: listener_listen_count.clone(),
                    drop_count: Arc::new(AtomicUsize::new(0)),
                })
            },
            false,
        );

        manager.run().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), handler.accepted_notify.notified())
            .await
            .expect("optional listener did not handle the accepted socket after retry");

        assert!(listen_count.load(Ordering::Relaxed) >= 2);
        assert_eq!(handler.accepted.lock().unwrap().as_slice(), &[3]);
        assert!(events.events.lock().unwrap().iter().any(|event| matches!(
            event,
            CoreEvent::ListenerAddFailed {
                will_retry: true,
                ..
            }
        )));
    }

    #[tokio::test]
    async fn required_listener_failure_does_not_leave_partial_tasks_running() {
        let handler = Arc::new(MockHandler::default());
        let events = Arc::new(Events::default());
        let first_accepts = Arc::new(Mutex::new(VecDeque::from([Ok::<_, anyhow::Error>(9)])));
        let mut manager = ListenerManager::new_with_options(
            handler.clone(),
            events.clone(),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(1),
            },
        );

        let first_accepts_clone = first_accepts.clone();
        manager.add_listener(
            move || {
                Box::new(MockListener {
                    url: "mock://first".parse().unwrap(),
                    listen_results: Arc::new(Mutex::new(VecDeque::from([Ok(())]))),
                    accepts: first_accepts_clone.clone(),
                    listen_count: Arc::new(AtomicUsize::new(0)),
                    drop_count: Arc::new(AtomicUsize::new(0)),
                })
            },
            true,
        );
        manager.add_listener(
            move || {
                Box::new(MockListener {
                    url: "mock://second".parse().unwrap(),
                    listen_results: Arc::new(Mutex::new(VecDeque::from([Err(anyhow::anyhow!(
                        "bind failed"
                    ))]))),
                    accepts: Arc::new(Mutex::new(VecDeque::new())),
                    listen_count: Arc::new(AtomicUsize::new(0)),
                    drop_count: Arc::new(AtomicUsize::new(0)),
                })
            },
            true,
        );

        let error = manager.run().await.unwrap_err();
        assert!(format!("{error:#}").contains("mock://second"));
        crate::foundation::time::sleep(Duration::from_millis(20)).await;
        assert!(handler.accepted.lock().unwrap().is_empty());
        assert!(
            events
                .events
                .lock()
                .unwrap()
                .iter()
                .all(|event| !matches!(event, CoreEvent::ListenerAdded { .. }))
        );
    }

    #[tokio::test]
    async fn manager_owned_closure_handler_handles_accepted_socket() {
        let accepted = Arc::new(Mutex::new(Vec::new()));
        let mut manager = ListenerManager::new_with_options(
            Arc::new({
                let accepted = accepted.clone();
                move |value| {
                    let accepted = accepted.clone();
                    async move {
                        accepted.lock().unwrap().push(value);
                        Ok(())
                    }
                }
            }),
            Arc::new(Events::default()),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(1),
            },
        );

        manager.add_listener(
            move || {
                Box::new(MockListener {
                    url: "mock://closure".parse().unwrap(),
                    listen_results: Arc::new(Mutex::new(VecDeque::from([Ok(())]))),
                    accepts: Arc::new(Mutex::new(VecDeque::from([Ok::<_, anyhow::Error>(11)]))),
                    listen_count: Arc::new(AtomicUsize::new(0)),
                    drop_count: Arc::new(AtomicUsize::new(0)),
                })
            },
            true,
        );

        manager.run().await.unwrap();
        crate::foundation::time::sleep(Duration::from_millis(20)).await;

        assert_eq!(accepted.lock().unwrap().as_slice(), &[11]);
    }

    #[derive(Debug)]
    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    #[derive(Debug)]
    struct DropSignalListener {
        url: Url,
        listen_results: Arc<Mutex<VecDeque<anyhow::Result<()>>>>,
        accepts: Arc<Mutex<VecDeque<anyhow::Result<DropSignal>>>>,
    }

    #[async_trait]
    impl SocketListener for DropSignalListener {
        type Accepted = DropSignal;

        async fn listen(&mut self) -> anyhow::Result<()> {
            self.listen_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(()))
        }

        async fn accept(&mut self) -> anyhow::Result<Self::Accepted> {
            let next_accept = self.accepts.lock().unwrap().pop_front();
            match next_accept {
                Some(ret) => ret,
                None => std::future::pending().await,
            }
        }

        fn local_url(&self) -> Url {
            self.url.clone()
        }
    }

    #[derive(Debug)]
    struct PendingHandler;

    #[async_trait]
    impl AcceptedSocketHandler<DropSignal> for PendingHandler {
        async fn handle_accepted_socket(&self, accepted: DropSignal) -> anyhow::Result<()> {
            let _accepted = accepted;
            std::future::pending::<()>().await;
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_accepts_do_not_prevent_completed_handler_reaping() {
        let (spawner, rx) = AcceptedTaskSpawner::new();
        let handler_tasks = Arc::new(tokio::sync::Mutex::new(JoinSet::new()));
        let cancel = CancellationToken::new();
        let runner = tokio::spawn(run_accepted_task_runner(
            rx,
            handler_tasks.clone(),
            cancel.clone(),
        ));

        // Keep accepting more frequently than the one-second reaping period.
        // Waiting for completion ensures that retained entries are finished tasks.
        for _ in 0..100 {
            let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
            spawner.spawn(async move {
                completed_tx.send(()).unwrap();
            });
            completed_rx.await.unwrap();
            tokio::time::advance(Duration::from_millis(100)).await;
            tokio::task::yield_now().await;
        }

        let retained = handler_tasks.lock().await.len();
        cancel.cancel();
        runner.await.unwrap();

        assert!(
            retained <= 10,
            "continuous accepts retained {retained} completed handlers"
        );
        assert!(handler_tasks.lock().await.is_empty());
    }

    #[tokio::test]
    async fn stop_joins_in_flight_handler_tasks_and_is_one_shot() {
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
        let mut manager = ListenerManager::new_with_options(
            Arc::new(PendingHandler),
            Arc::new(Events::default()),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(1),
            },
        );
        let accepts = Arc::new(Mutex::new(VecDeque::from([Ok::<_, anyhow::Error>(
            DropSignal(Some(drop_tx)),
        )])));
        let listener_accepts = accepts.clone();
        manager.add_listener(
            move || {
                Box::new(DropSignalListener {
                    url: "mock://drop".parse().unwrap(),
                    listen_results: Arc::new(Mutex::new(VecDeque::from([Ok(())]))),
                    accepts: listener_accepts.clone(),
                })
            },
            true,
        );

        manager.run().await.unwrap();
        crate::foundation::time::sleep(Duration::from_millis(20)).await;
        manager.stop().await;

        crate::foundation::time::timeout(Duration::from_secs(1), drop_rx)
            .await
            .unwrap()
            .unwrap();
        assert!(manager.run().await.is_err());
    }

    #[tokio::test]
    async fn stop_interrupts_required_listener_startup() {
        let started = Arc::new(tokio::sync::Notify::new());
        let mut manager = ListenerManager::new_with_events(
            Arc::new(MockHandler::default()),
            Arc::new(Events::default()),
        );
        let listener_started = started.clone();
        manager.add_listener(
            move || {
                Box::new(BlockingListenListener {
                    started: listener_started.clone(),
                })
            },
            true,
        );
        let manager = Arc::new(manager);
        let run_task = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.run().await })
        };

        crate::foundation::time::timeout(Duration::from_secs(1), started.notified())
            .await
            .unwrap();
        manager.stop().await;

        assert!(run_task.await.unwrap().is_err());
        assert!(manager.tasks.lock().await.is_empty());
    }

    #[tokio::test]
    async fn listen_recovery_keeps_in_flight_handler_tasks_until_manager_drop() {
        let (drop_tx, mut drop_rx) = tokio::sync::oneshot::channel();
        let listen_results = Arc::new(Mutex::new(
            std::iter::once(Ok(()))
                .chain((0..8).map(|_| Err(anyhow::anyhow!("bind failed"))))
                .collect::<VecDeque<_>>(),
        ));
        let accepts = Arc::new(Mutex::new(VecDeque::from([
            Ok::<_, anyhow::Error>(DropSignal(Some(drop_tx))),
            Err(anyhow::anyhow!("accept failed")),
        ])));
        let events = Arc::new(Events::default());
        let mut manager = ListenerManager::new_with_options(
            Arc::new(PendingHandler),
            events.clone(),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(1),
            },
        );
        let listener_results = listen_results.clone();
        let listener_accepts = accepts.clone();
        manager.add_listener(
            move || {
                Box::new(DropSignalListener {
                    url: "mock://retrying".parse().unwrap(),
                    listen_results: listener_results.clone(),
                    accepts: listener_accepts.clone(),
                })
            },
            true,
        );

        manager.run().await.unwrap();
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            loop {
                let recovered = {
                    let events = events.events.lock().unwrap();
                    assert!(events.iter().all(|event| !matches!(
                        event,
                        CoreEvent::ListenerAddFailed {
                            will_retry: false,
                            ..
                        }
                    )));
                    events
                        .iter()
                        .filter(|event| matches!(event, CoreEvent::ListenerAdded { .. }))
                        .count()
                        == 2
                };
                if recovered {
                    break;
                }
                crate::foundation::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();

        assert!(matches!(
            drop_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));

        drop(manager);
        crate::foundation::time::timeout(Duration::from_secs(1), drop_rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn quic_hy2_listener_drives_upnp_port_mapping_and_registers_mapped_url() {
        use crate::connectivity::hole_punch::port_mapping::{
            ActiveUdpPortMapping, UdpPortMappingAttemptError, UdpPortMappingBackend,
        };
        use std::net::{Ipv4Addr, SocketAddr};

        #[derive(Debug)]
        struct FakeMapping {
            removals: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ActiveUdpPortMapping for FakeMapping {
            fn backend(&self) -> UdpPortMappingBackend {
                UdpPortMappingBackend::Igd
            }
            fn local_addr(&self) -> SocketAddr {
                "127.0.0.1:11014".parse().unwrap()
            }
            fn gateway_external_port(&self) -> u16 {
                41014
            }
            fn gateway_external_ip(&self) -> Option<Ipv4Addr> {
                Some(Ipv4Addr::new(203, 0, 113, 55))
            }
            async fn renew(&self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn remove(&self) -> anyhow::Result<()> {
                self.removals.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        struct FakePlatform {
            removals: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl UdpPortMappingPlatform for FakePlatform {
            async fn establish_udp_port_mapping(
                &self,
                _backend: UdpPortMappingBackend,
                _local_listener: &Url,
            ) -> Result<Box<dyn ActiveUdpPortMapping>, UdpPortMappingAttemptError> {
                Ok(Box::new(FakeMapping {
                    removals: self.removals.clone(),
                }))
            }
        }

        let removals = Arc::new(AtomicUsize::new(0));
        let registry = Arc::new(RunningListenerRegistry::default());
        let events = Arc::new(Events::default());
        let mut manager = ListenerManager::new_with_registry(
            Arc::new(MockHandler::default()),
            events.clone(),
            registry.clone(),
            ListenerManagerOptions::default(),
        );
        manager.set_port_mapping(Some(ListenerPortMappingConfig {
            platform: Arc::new(FakePlatform {
                removals: removals.clone(),
            }),
            stun: None,
        }));
        manager.add_listener(
            || {
                Box::new(MockListener {
                    url: "quic-hy2://0.0.0.0:11014?stealth=salamander"
                        .parse()
                        .unwrap(),
                    listen_results: Arc::new(Mutex::new(VecDeque::from(vec![Ok(())]))),
                    accepts: Arc::new(Mutex::new(VecDeque::new())),
                    listen_count: Arc::new(AtomicUsize::new(0)),
                    drop_count: Arc::new(AtomicUsize::new(0)),
                })
            },
            true,
        );

        manager.run().await.unwrap();
        let expected_mapped: Url = "quic-hy2://203.0.113.55:41014?stealth=salamander"
            .parse()
            .unwrap();
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            loop {
                if registry.running_listeners().contains(&expected_mapped) {
                    break;
                }
                crate::foundation::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        assert!(events.events.lock().unwrap().iter().any(|event| matches!(
            event,
            CoreEvent::UdpPortMappingEstablished { mapped_listener, .. } if mapped_listener == &expected_mapped
        )));

        manager.stop().await;
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            while removals.load(Ordering::SeqCst) == 0 {
                crate::foundation::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn quic_hy2_port_mapping_skips_cgnat_gateway_and_refreshes_on_late_and_changed_stun_ip() {
        use crate::connectivity::hole_punch::port_mapping::{
            ActiveUdpPortMapping, UdpPortMappingAttemptError, UdpPortMappingBackend,
        };
        use crate::proto::common::StunInfo;
        use std::net::{Ipv4Addr, SocketAddr};

        #[derive(Debug)]
        struct CgnatGatewayMapping {
            removals: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl ActiveUdpPortMapping for CgnatGatewayMapping {
            fn backend(&self) -> UdpPortMappingBackend {
                UdpPortMappingBackend::Igd
            }
            fn local_addr(&self) -> SocketAddr {
                "127.0.0.1:11014".parse().unwrap()
            }
            fn gateway_external_port(&self) -> u16 {
                41014
            }
            fn gateway_external_ip(&self) -> Option<Ipv4Addr> {
                Some(Ipv4Addr::new(100, 64, 1, 2))
            }
            async fn renew(&self) -> anyhow::Result<()> {
                Ok(())
            }
            async fn remove(&self) -> anyhow::Result<()> {
                self.removals.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        struct FakePlatform {
            removals: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl UdpPortMappingPlatform for FakePlatform {
            async fn establish_udp_port_mapping(
                &self,
                _backend: UdpPortMappingBackend,
                _local_listener: &Url,
            ) -> Result<Box<dyn ActiveUdpPortMapping>, UdpPortMappingAttemptError> {
                Ok(Box::new(CgnatGatewayMapping {
                    removals: self.removals.clone(),
                }))
            }
        }

        struct DynamicStun(Mutex<Option<String>>);

        #[async_trait]
        impl StunInfoProvider for DynamicStun {
            fn get_stun_info(&self) -> StunInfo {
                StunInfo {
                    public_ip: self.0.lock().unwrap().iter().cloned().collect(),
                    ..Default::default()
                }
            }
            async fn get_udp_port_mapping(&self, _local_port: u16) -> anyhow::Result<SocketAddr> {
                unreachable!()
            }
            async fn get_tcp_port_mapping(&self, _local_port: u16) -> anyhow::Result<SocketAddr> {
                unreachable!()
            }
            fn update_stun_info(&self) {}
        }

        let removals = Arc::new(AtomicUsize::new(0));
        let stun = Arc::new(DynamicStun(Mutex::new(None)));
        let registry = Arc::new(RunningListenerRegistry::default());
        let events = Arc::new(Events::default());
        let local_url: Url = "quic-hy2://0.0.0.0:11014?stealth=salamander"
            .parse()
            .unwrap();

        let task = tokio::spawn(run_quic_hy2_port_mapping_task(
            local_url,
            events.clone(),
            registry.clone(),
            ListenerPortMappingConfig {
                platform: Arc::new(FakePlatform {
                    removals: removals.clone(),
                }),
                stun: Some(stun.clone()),
            },
        ));

        // Exhaust the initial 33s backoff while STUN still has no public IP and gateway reports CGNAT.
        tokio::task::yield_now().await;
        for secs in [1u64, 2, 5, 10, 15] {
            tokio::time::advance(Duration::from_secs(secs)).await;
            tokio::task::yield_now().await;
        }
        assert!(registry.running_listeners().is_empty());

        // STUN recovers after >33s; the 60s periodic poll should pick up the public IP.
        *stun.0.lock().unwrap() = Some("198.51.100.10".to_owned());
        tokio::time::advance(PORT_MAPPING_REFRESH_INTERVAL).await;
        tokio::task::yield_now().await;
        let first_expected: Url = "quic-hy2://198.51.100.10:41014?stealth=salamander"
            .parse()
            .unwrap();
        assert_eq!(registry.running_listeners(), vec![first_expected.clone()]);

        // Public IP later changes; the periodic poll should replace the stale registration.
        *stun.0.lock().unwrap() = Some("203.0.113.20".to_owned());
        tokio::time::advance(PORT_MAPPING_REFRESH_INTERVAL).await;
        tokio::task::yield_now().await;
        let second_expected: Url = "quic-hy2://203.0.113.20:41014?stealth=salamander"
            .parse()
            .unwrap();
        assert_eq!(registry.running_listeners(), vec![second_expected]);
        assert!(!registry.running_listeners().contains(&first_expected));
        assert_eq!(
            events
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| matches!(event, CoreEvent::UdpPortMappingEstablished { .. }))
                .count(),
            2
        );

        task.abort();
        let _ = task.await;
        tokio::task::yield_now().await;
        assert_eq!(removals.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wildcard_group_succeeds_when_sibling_binds_and_suppresses_permanent_family_retry() {
        let handler = Arc::new(MockHandler::default());
        let events = Arc::new(Events::default());
        let registry = Arc::new(RunningListenerRegistry::default());
        let v4_listen_count = Arc::new(AtomicUsize::new(0));
        let v6_listen_count = Arc::new(AtomicUsize::new(0));
        let mut manager = ListenerManager::new_with_registry(
            handler.clone(),
            events.clone(),
            registry.clone(),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(2),
            },
        );

        let v4_count = v4_listen_count.clone();
        manager.add_factory(
            ListenerFactory::new(
                move || {
                    Box::new(MockListener {
                        url: "quic-hy2://0.0.0.0:11014".parse().unwrap(),
                        listen_results: Arc::new(Mutex::new(VecDeque::from([Err(
                            anyhow::Error::new(std::io::Error::new(
                                std::io::ErrorKind::Unsupported,
                                "EAFNOSUPPORT",
                            )),
                        )]))),
                        accepts: Arc::new(Mutex::new(VecDeque::new())),
                        listen_count: v4_count.clone(),
                        drop_count: Arc::new(AtomicUsize::new(0)),
                    })
                },
                true,
            )
            .with_wildcard_group(Some(1)),
        );

        let v6_count = v6_listen_count.clone();
        manager.add_factory(
            ListenerFactory::new(
                move || {
                    Box::new(MockListener {
                        url: "quic-hy2://[::]:11014".parse().unwrap(),
                        listen_results: Arc::new(Mutex::new(VecDeque::from([Ok(())]))),
                        accepts: Arc::new(Mutex::new(VecDeque::from([Ok::<_, anyhow::Error>(42)]))),
                        listen_count: v6_count.clone(),
                        drop_count: Arc::new(AtomicUsize::new(0)),
                    })
                },
                false,
            )
            .with_wildcard_group(Some(1)),
        );

        manager.run().await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), handler.accepted_notify.notified())
            .await
            .expect("v6 wildcard listener should handle accepted socket");
        // Allow enough time for multiple 2ms retry intervals if a loop had spawned.
        crate::foundation::time::sleep(Duration::from_millis(30)).await;

        assert_eq!(v4_listen_count.load(Ordering::Relaxed), 1);
        assert_eq!(v6_listen_count.load(Ordering::Relaxed), 1);
        assert_eq!(
            registry.running_listeners(),
            vec!["quic-hy2://[::]:11014".parse::<Url>().unwrap()]
        );

        let recorded_events = events.events.lock().unwrap();
        let failed_events: Vec<_> = recorded_events
            .iter()
            .filter(|event| matches!(event, CoreEvent::ListenerAddFailed { .. }))
            .collect();
        assert_eq!(failed_events.len(), 1);
        assert!(matches!(
            failed_events[0],
            CoreEvent::ListenerAddFailed {
                url,
                retry_count: 1,
                will_retry: false,
                ..
            } if url.as_str() == "quic-hy2://0.0.0.0:11014"
        ));
    }

    #[tokio::test]
    async fn wildcard_group_fails_startup_when_all_members_fail() {
        let handler = Arc::new(MockHandler::default());
        let events = Arc::new(Events::default());
        let mut manager = ListenerManager::new_with_events(handler, events.clone());

        manager.add_factory(
            ListenerFactory::new(
                || {
                    Box::new(MockListener {
                        url: "quic-hy2://0.0.0.0:11014".parse().unwrap(),
                        listen_results: Arc::new(Mutex::new(VecDeque::from([Err(
                            anyhow::Error::new(std::io::Error::new(
                                std::io::ErrorKind::AddrNotAvailable,
                                "no ipv4",
                            )),
                        )]))),
                        accepts: Arc::new(Mutex::new(VecDeque::new())),
                        listen_count: Arc::new(AtomicUsize::new(0)),
                        drop_count: Arc::new(AtomicUsize::new(0)),
                    })
                },
                true,
            )
            .with_wildcard_group(Some(1)),
        );
        manager.add_factory(
            ListenerFactory::new(
                || {
                    Box::new(MockListener {
                        url: "quic-hy2://[::]:11014".parse().unwrap(),
                        listen_results: Arc::new(Mutex::new(VecDeque::from([Err(
                            anyhow::Error::new(std::io::Error::new(
                                std::io::ErrorKind::AddrInUse,
                                "port busy",
                            )),
                        )]))),
                        accepts: Arc::new(Mutex::new(VecDeque::new())),
                        listen_count: Arc::new(AtomicUsize::new(0)),
                        drop_count: Arc::new(AtomicUsize::new(0)),
                    })
                },
                false,
            )
            .with_wildcard_group(Some(1)),
        );

        let err = manager.run().await.unwrap_err();
        assert!(format!("{err:#}").contains("wildcard listener group failed to start"));
        assert!(events.events.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn wildcard_group_retries_transient_error_when_sibling_succeeds() {
        let handler = Arc::new(MockHandler::default());
        let events = Arc::new(Events::default());
        let v4_results = Arc::new(Mutex::new(VecDeque::from([
            Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "transient busy",
            ))),
            Err(anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "still busy",
            ))),
            Ok(()),
        ])));
        let v4_listen_count = Arc::new(AtomicUsize::new(0));
        let mut manager = ListenerManager::new_with_options(
            handler,
            events.clone(),
            ListenerManagerOptions {
                accept_retry_delay: Duration::from_millis(1),
                listen_retry_delay: Duration::from_millis(2),
            },
        );

        let v4_results_clone = v4_results.clone();
        let v4_count_clone = v4_listen_count.clone();
        manager.add_factory(
            ListenerFactory::new(
                move || {
                    Box::new(MockListener {
                        url: "quic-hy2://0.0.0.0:11014".parse().unwrap(),
                        listen_results: v4_results_clone.clone(),
                        accepts: Arc::new(Mutex::new(VecDeque::new())),
                        listen_count: v4_count_clone.clone(),
                        drop_count: Arc::new(AtomicUsize::new(0)),
                    })
                },
                true,
            )
            .with_wildcard_group(Some(1)),
        );
        manager.add_factory(
            ListenerFactory::new(
                || {
                    Box::new(MockListener {
                        url: "quic-hy2://[::]:11014".parse().unwrap(),
                        listen_results: Arc::new(Mutex::new(VecDeque::from([Ok(())]))),
                        accepts: Arc::new(Mutex::new(VecDeque::new())),
                        listen_count: Arc::new(AtomicUsize::new(0)),
                        drop_count: Arc::new(AtomicUsize::new(0)),
                    })
                },
                false,
            )
            .with_wildcard_group(Some(1)),
        );

        manager.run().await.unwrap();
        crate::foundation::time::timeout(Duration::from_secs(1), async {
            loop {
                let added_count = events
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| matches!(event, CoreEvent::ListenerAdded { .. }))
                    .count();
                if added_count == 2 {
                    break;
                }
                crate::foundation::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("transiently failing wildcard sibling should retry and recover");
        assert!(v4_listen_count.load(Ordering::Relaxed) >= 3);
    }
}
