use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    net::{IpAddr, SocketAddr},
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use bytes::{Buf as _, BytesMut};
use easytier_core::{
    socket::tcp::{VirtualTcpReadHalf, VirtualTcpSocket, VirtualTcpSplit, VirtualTcpWriteHalf},
    tunnel::{
        Tunnel, TunnelError,
        framed::{FramedReader, FramedWriter, TCP_MAX_PACKET_SIZE},
        wrapper::TunnelWrapper,
    },
};
use futures::task::AtomicWaker;
use hmac::{Hmac, Mac as _};
use parking_lot::Mutex;
use rand::{Rng as _, RngCore as _};
use rustls::pki_types::ServerName;
use sha2::{Digest as _, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf},
    sync::{Notify, OwnedSemaphorePermit, Semaphore},
};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_util::sync::CancellationToken;

use crate::{
    common::netns::NetNS,
    proto::common::TunnelInfo,
    tunnel::{
        build_url_from_socket_addr,
        stealth_tls::{
            build_tls13_client_config, build_tls13_server_config, resolve_client_sni,
            resolve_server_sni,
        },
    },
};

type HmacSha256 = Hmac<Sha256>;

pub const TLS_STEALTH_SCHEME: &str = "tls-stealth";
pub const TLS_STEALTH_PORT_OFFSET: u16 = 4;
pub const TLS_STEALTH_DEFAULT_PORT: u16 = 11010 + TLS_STEALTH_PORT_OFFSET;
pub const TLS_STEALTH_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const TLS_STEALTH_CLIENT_AUTH_TIMEOUT: Duration = Duration::from_secs(8);
pub const TLS_STEALTH_PRE_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
pub const TLS_STEALTH_SERVER_IDLE_MIN_MS: u64 = 10_000;
pub const TLS_STEALTH_SERVER_IDLE_MAX_MS: u64 = 15_000;
pub const TLS_STEALTH_PROBE_DRAIN_TIMEOUT: Duration = Duration::from_millis(1_000);
pub const TLS_STEALTH_DECOY_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
pub const TLS_STEALTH_FALLBACK_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const TLS_STEALTH_FALLBACK_SPLICE_TIMEOUT: Duration = Duration::from_secs(15);
pub const TLS_STEALTH_MAX_PENDING_UPGRADES: usize = 256;
pub const TLS_STEALTH_PREAUTH_EVICT_WATERMARK: usize = 192;
pub const TLS_STEALTH_MAX_PER_IP_PREAUTH: usize = 8;
pub const TLS_STEALTH_MAX_FALLBACK_SPLICES: usize = 64;
const TLS_STEALTH_MAX_EVICTED_DECOY_WRITERS: usize = 64;
const MAX_PENDING_TLS_PLAINTEXT_BYTES: usize = 16 * 1024;
const TLS13_RECORD_OVERHEAD_BYTES: usize = 22;
const MAX_PENDING_TLS_WRITE_BYTES: usize =
    MAX_PENDING_TLS_PLAINTEXT_BYTES + 8 * TLS13_RECORD_OVERHEAD_BYTES;
const READER_CIPHER_BUF_LEN: usize = 32 * 1024;

pub const EKM_LABEL: &[u8] = b"easytier-tls-stealth-v1";
pub const AUTH_MAGIC: &[u8; 4] = b"ETS\x01";
pub const NONCE_LEN: usize = 16;
pub const MAC_LEN: usize = 32;
pub const PAD_LEN_FIELD_LEN: usize = 2;
pub const MAX_AUTH_PADDING_LEN: usize = 128;
pub const FIXED_AUTH_HEADER_LEN: usize = AUTH_MAGIC.len() + NONCE_LEN + MAC_LEN + PAD_LEN_FIELD_LEN; // 54 bytes

pub const ALPN_H2: &[u8] = b"h2";
pub const ALPN_HTTP11: &[u8] = b"http/1.1";
pub const DECOY_404_BODY: &[u8] = b"404 page not found\n";
pub const DECOY_400_BODY: &[u8] = b"400 bad request\n";

const H2_CLIENT_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
/// RFC 9113 `SETTINGS` frame (`type=0x04, flags=0x00, stream=0`, `SETTINGS_MAX_CONCURRENT_STREAMS=100`).
const H2_SERVER_SETTINGS_FRAME: [u8; 15] = [
    0x00, 0x00, 0x06, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x64,
];
const H2_SETTINGS_ACK_FRAME: [u8; 9] = [0x00, 0x00, 0x00, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00];
const H2_ERROR_NO_ERROR: u32 = 0x00;
const H2_ERROR_PROTOCOL_ERROR: u32 = 0x01;
const H2_404_CONTENT_TYPE: &[u8] = b"text/plain; charset=utf-8";
const H2_MAX_FRAMES_TO_INSPECT: usize = 8;
const H2_MAX_INSPECT_BUF: usize = 32 * 1024;
const HTTP11_MAX_DRAIN_BYTES: usize = 4096;

struct SharedTlsSession {
    conn: Mutex<rustls::Connection>,
    writer_waker: AtomicWaker,
    flush_notifier: Arc<Notify>,
}

pub struct TlsStealthReader {
    io: VirtualTcpReadHalf,
    shared: Arc<SharedTlsSession>,
    cipher_buf: Box<[u8]>,
    cipher_pos: usize,
    cipher_len: usize,
    eof: bool,
}

impl TlsStealthReader {
    fn new(io: VirtualTcpReadHalf, shared: Arc<SharedTlsSession>) -> Self {
        Self {
            io,
            shared,
            cipher_buf: vec![0u8; READER_CIPHER_BUF_LEN].into_boxed_slice(),
            cipher_pos: 0,
            cipher_len: 0,
            eof: false,
        }
    }
}

impl AsyncRead for TlsStealthReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if out.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let this = self.get_mut();

        loop {
            let mut wake_writer = false;
            let mut outcome: Option<io::Result<()>> = None;
            {
                let mut conn = this.shared.conn.lock();
                while this.cipher_pos < this.cipher_len && conn.wants_read() {
                    let mut slice: &[u8] = &this.cipher_buf[this.cipher_pos..this.cipher_len];
                    let consumed = match conn.read_tls(&mut slice) {
                        Ok(n) => n,
                        Err(err) => {
                            outcome = Some(Err(err));
                            break;
                        }
                    };
                    if consumed == 0 {
                        break;
                    }
                    this.cipher_pos += consumed;
                    if let Err(err) = conn.process_new_packets() {
                        if conn.wants_write() {
                            wake_writer = true;
                        }
                        outcome = Some(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
                        break;
                    }
                    if conn.wants_write() {
                        wake_writer = true;
                    }
                }
                if this.cipher_pos == this.cipher_len {
                    this.cipher_pos = 0;
                    this.cipher_len = 0;
                }

                if outcome.is_none() {
                    let dst = out.initialize_unfilled();
                    match std::io::Read::read(&mut conn.reader(), dst) {
                        Ok(0) => {
                            outcome = Some(Ok(()));
                        }
                        Ok(n) => {
                            out.advance(n);
                            outcome = Some(Ok(()));
                        }
                        Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
                        Err(err) => {
                            outcome = Some(Err(err));
                        }
                    }
                }
            }

            if wake_writer {
                this.shared.writer_waker.wake();
                this.shared.flush_notifier.notify_one();
            }
            if let Some(res) = outcome {
                return Poll::Ready(res);
            }
            if this.eof {
                return Poll::Ready(Ok(()));
            }

            if this.cipher_len == this.cipher_buf.len() {
                if this.cipher_pos > 0 {
                    this.cipher_buf
                        .copy_within(this.cipher_pos..this.cipher_len, 0);
                    this.cipher_len -= this.cipher_pos;
                    this.cipher_pos = 0;
                } else {
                    return Poll::Ready(Err(io::Error::other(
                        "tls-stealth reader ciphertext staging buffer saturated",
                    )));
                }
            }

            // Read ciphertext from OS socket 100% outside SharedTlsSession::conn mutex.
            let mut os_buf = ReadBuf::new(&mut this.cipher_buf[this.cipher_len..]);
            match Pin::new(&mut this.io).poll_read(cx, &mut os_buf) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {
                    let filled = os_buf.filled().len();
                    if filled == 0 {
                        this.eof = true;
                        let mut wake_on_eof = false;
                        let mut eof_err: Option<io::Error> = None;
                        {
                            let mut conn = this.shared.conn.lock();
                            let mut empty: &[u8] = &[];
                            let _ = conn.read_tls(&mut empty);
                            if let Err(err) = conn.process_new_packets() {
                                if conn.wants_write() {
                                    wake_on_eof = true;
                                }
                                eof_err = Some(io::Error::new(io::ErrorKind::InvalidData, err));
                            } else if conn.wants_write() {
                                wake_on_eof = true;
                            }
                        }
                        if wake_on_eof {
                            this.shared.writer_waker.wake();
                            this.shared.flush_notifier.notify_one();
                        }
                        if let Some(err) = eof_err {
                            return Poll::Ready(Err(err));
                        }
                    } else {
                        this.cipher_len += filled;
                    }
                }
            }
        }
    }
}

struct TlsChunkDrain<'a> {
    buf: &'a mut BytesMut,
    chunk_lens: &'a mut VecDeque<usize>,
    remaining_budget: usize,
}

impl io::Write for TlsChunkDrain<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() || self.remaining_budget == 0 {
            return Ok(0);
        }
        let take = buf.len().min(self.remaining_budget);
        self.buf.extend_from_slice(&buf[..take]);
        self.chunk_lens.push_back(take);
        self.remaining_budget -= take;
        Ok(take)
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        if self.remaining_budget == 0 {
            return Ok(0);
        }
        let mut written = 0usize;
        for slice in bufs {
            if self.remaining_budget == 0 {
                break;
            }
            if slice.is_empty() {
                continue;
            }
            let take = slice.len().min(self.remaining_budget);
            self.buf.extend_from_slice(&slice[..take]);
            self.chunk_lens.push_back(take);
            self.remaining_budget -= take;
            written += take;
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct TlsStealthWriter {
    io: VirtualTcpWriteHalf,
    shared: Arc<SharedTlsSession>,
    pending_buf: BytesMut,
    chunk_lens: VecDeque<usize>,
    close_queued: bool,
}

impl TlsStealthWriter {
    fn new(io: VirtualTcpWriteHalf, shared: Arc<SharedTlsSession>) -> Self {
        Self {
            io,
            shared,
            pending_buf: BytesMut::with_capacity(64 * 1024),
            chunk_lens: VecDeque::with_capacity(64),
            close_queued: false,
        }
    }

    fn drain_conn_locked(
        conn: &mut rustls::Connection,
        pending_buf: &mut BytesMut,
        chunk_lens: &mut VecDeque<usize>,
    ) -> io::Result<()> {
        if pending_buf.is_empty() {
            pending_buf.clear();
            pending_buf.reserve(MAX_PENDING_TLS_WRITE_BYTES);
        }
        while conn.wants_write() {
            let remaining_budget = MAX_PENDING_TLS_WRITE_BYTES.saturating_sub(pending_buf.len());
            if remaining_budget == 0 {
                break;
            }
            let n = conn.write_tls(&mut TlsChunkDrain {
                buf: pending_buf,
                chunk_lens,
                remaining_budget,
            })?;
            if n == 0 {
                break;
            }
        }
        Ok(())
    }

    fn drain_session_tls(&mut self) -> io::Result<()> {
        let mut conn = self.shared.conn.lock();
        Self::drain_conn_locked(&mut conn, &mut self.pending_buf, &mut self.chunk_lens)
    }

    fn consume_pending(&mut self, mut written: usize) {
        self.pending_buf.advance(written);
        while written > 0 {
            let front = self
                .chunk_lens
                .front_mut()
                .expect("written bytes cannot exceed queued TLS records");
            if written >= *front {
                written -= *front;
                self.chunk_lens.pop_front();
            } else {
                *front -= written;
                break;
            }
        }
        if self.pending_buf.is_empty() {
            self.chunk_lens.clear();
        }
    }

    /// Flushes `pending_buf` to the underlying OS socket **100% outside `SharedTlsSession::conn`**
    /// using `poll_write_vectored` (`writev(2)`) whenever multiple TLS records are queued or
    /// vectored writes are supported.
    fn poll_flush_pending_io(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.pending_buf.is_empty() {
            let poll_res = if self.chunk_lens.len() > 1 || self.io.is_write_vectored() {
                let mut slices = [io::IoSlice::new(&[]); 64];
                let mut offset = 0usize;
                let mut count = 0usize;
                for &len in &self.chunk_lens {
                    if count == slices.len() {
                        break;
                    }
                    slices[count] = io::IoSlice::new(&self.pending_buf[offset..offset + len]);
                    offset += len;
                    count += 1;
                }
                if count == 0 {
                    slices[0] = io::IoSlice::new(&self.pending_buf);
                    count = 1;
                }
                Pin::new(&mut self.io).poll_write_vectored(cx, &slices[..count])
            } else {
                Pin::new(&mut self.io).poll_write(cx, &self.pending_buf)
            };

            match poll_res {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::from(io::ErrorKind::WriteZero)));
                }
                Poll::Ready(Ok(written)) => {
                    self.consume_pending(written);
                }
            }
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for TlsStealthWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        this.shared.writer_waker.register(cx.waker());
        this.drain_session_tls()?;

        // Enforce the bounded user-space ciphertext budget on EVERY call — including
        // initial admission when pending_buf starts empty — via partial scalar writes
        // accounting for TLS 1.3 record framing overhead so a backpressured OS TCP
        // socket can never accumulate > MAX_PENDING_TLS_WRITE_BYTES (~16 KiB) ahead
        // of sparse control/ping traffic.
        if !this.pending_buf.is_empty() {
            let _ = this.poll_flush_pending_io(cx)?;
            this.drain_session_tls()?;
        }
        let avail_cipher = MAX_PENDING_TLS_WRITE_BYTES.saturating_sub(this.pending_buf.len());
        if avail_cipher <= TLS13_RECORD_OVERHEAD_BYTES {
            return Poll::Pending;
        }
        let max_plain =
            (avail_cipher - TLS13_RECORD_OVERHEAD_BYTES).min(MAX_PENDING_TLS_PLAINTEXT_BYTES);
        let capped = &buf[..buf.len().min(max_plain)];

        let written = {
            let mut conn = this.shared.conn.lock();
            let n = io::Write::write(&mut conn.writer(), capped)?;
            Self::drain_conn_locked(&mut conn, &mut this.pending_buf, &mut this.chunk_lens)?;
            n
        };

        let flush_poll = this.poll_flush_pending_io(cx)?;
        if written == 0 && flush_poll.is_pending() {
            return Poll::Pending;
        }
        Poll::Ready(Ok(written))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if bufs.iter().all(|b| b.is_empty()) {
            return Poll::Ready(Ok(0));
        }
        let this = self.get_mut();
        this.shared.writer_waker.register(cx.waker());
        this.drain_session_tls()?;

        // Enforce MAX_PENDING_TLS_WRITE_BYTES on initial and ongoing vectored admission
        // via partial vectored writes clipped to the remaining ciphertext budget.
        if !this.pending_buf.is_empty() {
            let _ = this.poll_flush_pending_io(cx)?;
            this.drain_session_tls()?;
        }
        let avail_cipher = MAX_PENDING_TLS_WRITE_BYTES.saturating_sub(this.pending_buf.len());
        if avail_cipher <= TLS13_RECORD_OVERHEAD_BYTES {
            return Poll::Pending;
        }
        let max_plain =
            (avail_cipher - TLS13_RECORD_OVERHEAD_BYTES).min(MAX_PENDING_TLS_PLAINTEXT_BYTES);
        let mut clipped = [io::IoSlice::new(&[]); 64];
        let mut count = 0usize;
        let mut rem = max_plain;
        for slice in bufs {
            if rem == 0 || count == clipped.len() {
                break;
            }
            if slice.is_empty() {
                continue;
            }
            let take = slice.len().min(rem);
            clipped[count] = io::IoSlice::new(&slice[..take]);
            count += 1;
            rem -= take;
        }

        let written = {
            let mut conn = this.shared.conn.lock();
            let n = io::Write::write_vectored(&mut conn.writer(), &clipped[..count])?;
            Self::drain_conn_locked(&mut conn, &mut this.pending_buf, &mut this.chunk_lens)?;
            n
        };

        let flush_poll = this.poll_flush_pending_io(cx)?;
        if written == 0 && flush_poll.is_pending() {
            return Poll::Pending;
        }
        Poll::Ready(Ok(written))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.shared.writer_waker.register(cx.waker());
        loop {
            this.drain_session_tls()?;
            if this.poll_flush_pending_io(cx)?.is_pending() {
                return Poll::Pending;
            }
            if !this.shared.conn.lock().wants_write() {
                break;
            }
        }
        Pin::new(&mut this.io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.shared.writer_waker.register(cx.waker());
        this.drain_session_tls()?;
        if !this.pending_buf.is_empty() {
            let _ = this.poll_flush_pending_io(cx)?;
            this.drain_session_tls()?;
        }
        if !this.close_queued {
            let remaining_budget =
                MAX_PENDING_TLS_WRITE_BYTES.saturating_sub(this.pending_buf.len());
            if remaining_budget < TLS13_RECORD_OVERHEAD_BYTES + 2 {
                // Flush existing pending ciphertext before queuing close_notify so
                // pending_buf never exceeds MAX_PENDING_TLS_WRITE_BYTES.
                if this.poll_flush_pending_io(cx)?.is_pending() {
                    return Poll::Pending;
                }
                this.drain_session_tls()?;
            }
            {
                let mut conn = this.shared.conn.lock();
                conn.send_close_notify();
                Self::drain_conn_locked(&mut conn, &mut this.pending_buf, &mut this.chunk_lens)?;
            }
            this.close_queued = true;
        }
        loop {
            this.drain_session_tls()?;
            if this.poll_flush_pending_io(cx)?.is_pending() {
                return Poll::Pending;
            }
            if !this.shared.conn.lock().wants_write() {
                break;
            }
        }
        if Pin::new(&mut this.io).poll_flush(cx)?.is_pending() {
            return Poll::Pending;
        }
        Pin::new(&mut this.io).poll_shutdown(cx)
    }
}

pub struct TlsStealthStream<S> {
    inner: tokio_rustls::TlsStream<S>,
    local_addr: SocketAddr,
    peer_addr: SocketAddr,
}

impl<S> TlsStealthStream<S> {
    pub fn new(
        inner: impl Into<tokio_rustls::TlsStream<S>>,
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
    ) -> Self {
        Self {
            inner: inner.into(),
            local_addr,
            peer_addr,
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStealthStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStealthStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

impl<S> TlsStealthStream<S>
where
    S: VirtualTcpSocket,
{
    fn into_split_with_notifier(self) -> (TlsStealthReader, TlsStealthWriter, Arc<Notify>) {
        let (io, session) = match self.inner {
            tokio_rustls::TlsStream::Client(client) => {
                let (io, conn) = client.into_inner();
                (io, rustls::Connection::Client(conn))
            }
            tokio_rustls::TlsStream::Server(server) => {
                let (io, conn) = server.into_inner();
                (io, rustls::Connection::Server(conn))
            }
        };
        let (io_read, io_write) = io.into_split();
        let flush_notifier = Arc::new(Notify::new());
        let shared = Arc::new(SharedTlsSession {
            conn: Mutex::new(session),
            writer_waker: AtomicWaker::new(),
            flush_notifier: flush_notifier.clone(),
        });
        (
            TlsStealthReader::new(io_read, shared.clone()),
            TlsStealthWriter::new(io_write, shared),
            flush_notifier,
        )
    }
}

fn wrap_tls_stealth_tunnel<S>(stream: TlsStealthStream<S>, info: TunnelInfo) -> Box<dyn Tunnel>
where
    S: VirtualTcpSocket,
{
    let (reader, writer, flush_notifier) = stream.into_split_with_notifier();
    Box::new(
        TunnelWrapper::new(
            FramedReader::new(reader, TCP_MAX_PACKET_SIZE),
            FramedWriter::new(writer),
            Some(info),
        )
        .with_flush_notifier(flush_notifier),
    )
}

impl<S> VirtualTcpSocket for TlsStealthStream<S>
where
    S: VirtualTcpSocket,
{
    fn into_split(self) -> VirtualTcpSplit {
        let (reader, writer, _) = self.into_split_with_notifier();
        (Box::new(reader), Box::new(writer))
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }

    fn peer_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.peer_addr)
    }

    fn transport_label(&self) -> Option<&str> {
        Some(TLS_STEALTH_SCHEME)
    }
}

pub fn derive_tls_stealth_auth_key(network_name: &str, network_secret: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"easytier-tls-stealth-auth-v1:");
    hasher.update((network_name.len() as u32).to_be_bytes());
    hasher.update(network_name.as_bytes());
    hasher.update((network_secret.len() as u32).to_be_bytes());
    hasher.update(network_secret.as_bytes());
    hasher.finalize().into()
}

fn compute_client_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
) -> [u8; MAC_LEN] {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"client-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.finalize().into_bytes().into()
}

fn verify_client_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
    tag: &[u8],
) -> bool {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"client-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.verify_slice(tag).is_ok()
}

fn compute_server_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
    server_nonce: &[u8; NONCE_LEN],
) -> [u8; MAC_LEN] {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"server-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.finalize().into_bytes().into()
}

fn verify_server_mac(
    auth_key: &[u8; 32],
    ekm: &[u8; 32],
    client_nonce: &[u8; NONCE_LEN],
    server_nonce: &[u8; NONCE_LEN],
    tag: &[u8],
) -> bool {
    let mut mac = HmacSha256::new_from_slice(auth_key).expect("HMAC accepts 32-byte key");
    mac.update(b"server-auth-v1");
    mac.update(ekm);
    mac.update(client_nonce);
    mac.update(server_nonce);
    mac.verify_slice(tag).is_ok()
}

fn encode_auth_frame(nonce: &[u8; NONCE_LEN], mac: &[u8; MAC_LEN]) -> Vec<u8> {
    let mut rng = rand::thread_rng();
    let pad_len = rng.gen_range(0..=MAX_AUTH_PADDING_LEN);
    let mut frame = Vec::with_capacity(FIXED_AUTH_HEADER_LEN + pad_len);
    frame.extend_from_slice(AUTH_MAGIC);
    frame.extend_from_slice(nonce);
    frame.extend_from_slice(mac);
    frame.extend_from_slice(&(pad_len as u16).to_be_bytes());
    let pad_start = frame.len();
    frame.resize(pad_start + pad_len, 0);
    rng.fill_bytes(&mut frame[pad_start..]);
    frame
}

pub(crate) fn parse_client_alpn(url: &url::Url) -> Result<Vec<Vec<u8>>, TunnelError> {
    let mut selected: Option<Vec<Vec<u8>>> = None;
    for (k, v) in url.query_pairs() {
        if !k.eq_ignore_ascii_case("alpn") {
            continue;
        }
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.eq_ignore_ascii_case("h2") {
            selected = Some(vec![ALPN_H2.to_vec()]);
        } else if trimmed.eq_ignore_ascii_case("http1.1")
            || trimmed.eq_ignore_ascii_case("http/1.1")
        {
            selected = Some(vec![ALPN_HTTP11.to_vec()]);
        } else {
            return Err(TunnelError::InvalidProtocol(format!(
                "unsupported tls-stealth alpn query value '{trimmed}'; expected h2 or http1.1"
            )));
        }
    }
    Ok(selected.unwrap_or_else(|| vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()]))
}

pub fn server_alpn_protocols(prefer_http11_for_fallback: bool) -> Vec<Vec<u8>> {
    if prefer_http11_for_fallback {
        vec![ALPN_HTTP11.to_vec(), ALPN_H2.to_vec()]
    } else {
        vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()]
    }
}

pub fn build_server_tls_config(
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> Result<Arc<rustls::ServerConfig>, TunnelError> {
    let config = build_tls13_server_config(
        stealth_sni,
        cert_path,
        key_path,
        server_alpn_protocols(false),
    )
    .map_err(|e| {
        TunnelError::ProtocolError(format!("tls-stealth server TLS config failed: {e}"))
    })?;
    Ok(Arc::new(config))
}

pub fn build_client_tls_config() -> Result<Arc<rustls::ClientConfig>, TunnelError> {
    let config =
        build_tls13_client_config(vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()]).map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth client TLS config failed: {e}"))
        })?;
    Ok(Arc::new(config))
}

pub fn resolve_fallback_addr(local_url: &url::Url, flags_fallback_addr: &str) -> Option<String> {
    if let Some(from_query) = local_url
        .query_pairs()
        .find(|(k, _)| k.eq_ignore_ascii_case("fallback"))
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        return Some(from_query);
    }
    let trimmed = flags_fallback_addr.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceIpBucket {
    V4([u8; 4]),
    V6Prefix64([u8; 8]),
}

impl SourceIpBucket {
    pub fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::V4(v4.octets()),
            IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    return Self::V4(mapped.octets());
                }
                let octets = v6.octets();
                let mut prefix = [0u8; 8];
                prefix.copy_from_slice(&octets[..8]);
                Self::V6Prefix64(prefix)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreAuthStage {
    PreTls,
    PostTlsSilent,
}

struct ActivePreAuthEntry {
    bucket: SourceIpBucket,
    stage: PreAuthStage,
    cancel: CancellationToken,
    _permit: OwnedSemaphorePermit,
}

struct AdmissionState {
    next_id: u64,
    entries: BTreeMap<u64, ActivePreAuthEntry>,
    per_ip_counts: HashMap<SourceIpBucket, usize>,
}

impl AdmissionState {
    fn new() -> Self {
        Self {
            next_id: 1,
            entries: BTreeMap::new(),
            per_ip_counts: HashMap::new(),
        }
    }

    fn per_ip_count(&self, bucket: SourceIpBucket) -> usize {
        self.per_ip_counts.get(&bucket).copied().unwrap_or(0)
    }

    fn decrement_ip(&mut self, bucket: SourceIpBucket) {
        if let Some(count) = self.per_ip_counts.get_mut(&bucket) {
            if *count <= 1 {
                self.per_ip_counts.remove(&bucket);
            } else {
                *count -= 1;
            }
        }
    }

    fn evict_entry(&mut self, id: u64) -> Option<CancellationToken> {
        let entry = self.entries.remove(&id)?;
        self.decrement_ip(entry.bucket);
        Some(entry.cancel)
    }
}

pub struct TlsStealthAdmissionSupervisor {
    max_per_ip: usize,
    evict_watermark: usize,
    global_sem: Arc<Semaphore>,
    fallback_sem: Arc<Semaphore>,
    decoy_sem: Arc<Semaphore>,
    state: Arc<Mutex<AdmissionState>>,
}

impl Default for TlsStealthAdmissionSupervisor {
    fn default() -> Self {
        Self::new(
            TLS_STEALTH_MAX_PENDING_UPGRADES,
            TLS_STEALTH_PREAUTH_EVICT_WATERMARK,
            TLS_STEALTH_MAX_PER_IP_PREAUTH,
            TLS_STEALTH_MAX_FALLBACK_SPLICES,
        )
    }
}

impl TlsStealthAdmissionSupervisor {
    pub fn new(
        max_pending: usize,
        evict_watermark: usize,
        max_per_ip: usize,
        max_fallback_splices: usize,
    ) -> Self {
        Self {
            max_per_ip: max_per_ip.max(1),
            evict_watermark: evict_watermark.min(max_pending).max(1),
            global_sem: Arc::new(Semaphore::new(max_pending.max(1))),
            fallback_sem: Arc::new(Semaphore::new(max_fallback_splices.max(1))),
            decoy_sem: Arc::new(Semaphore::new(TLS_STEALTH_MAX_EVICTED_DECOY_WRITERS)),
            state: Arc::new(Mutex::new(AdmissionState::new())),
        }
    }

    pub fn admit(&self, peer_ip: IpAddr) -> Option<PreAuthSlotGuard> {
        let bucket = SourceIpBucket::from_ip(peer_ip);
        let mut to_cancel = Vec::new();
        let guard = {
            let mut state = self.state.lock();

            // 1. Per-source-IP (/32 IPv4, /64 IPv6) concurrency cap: evict oldest pre-auth slot
            // from the same source bucket (preferring post-TLS silent waiters first) so a single
            // source IP can never hold > `max_per_ip` slots AND legitimate peers behind CGNAT or
            // loopback are never starved by idle Slowloris sockets from the same IP.
            while state.per_ip_count(bucket) >= self.max_per_ip {
                let candidate_id = state
                    .entries
                    .iter()
                    .find(|(_, e)| e.bucket == bucket && e.stage == PreAuthStage::PostTlsSilent)
                    .or_else(|| state.entries.iter().find(|(_, e)| e.bucket == bucket))
                    .map(|(&id, _)| id);
                let Some(id) = candidate_id else {
                    break;
                };
                if let Some(cancel) = state.evict_entry(id) {
                    to_cancel.push(cancel);
                }
            }

            // 2. Global high-watermark FIFO eviction (`watermark = 192`): immediately evict the
            // oldest post-TLS silent waiter so legitimate < 1 RTT peers always authenticate fast.
            while state.entries.len() >= self.evict_watermark {
                let oldest_silent_id = state
                    .entries
                    .iter()
                    .find(|(_, e)| e.stage == PreAuthStage::PostTlsSilent)
                    .map(|(&id, _)| id);
                let Some(id) = oldest_silent_id else {
                    break;
                };
                if let Some(cancel) = state.evict_entry(id) {
                    to_cancel.push(cancel);
                }
            }

            let Ok(permit) = self.global_sem.clone().try_acquire_owned() else {
                drop(state);
                for cancel in to_cancel {
                    cancel.cancel();
                }
                return None;
            };

            let id = state.next_id;
            state.next_id += 1;
            let cancel = CancellationToken::new();
            state.entries.insert(
                id,
                ActivePreAuthEntry {
                    bucket,
                    stage: PreAuthStage::PreTls,
                    cancel: cancel.clone(),
                    _permit: permit,
                },
            );
            *state.per_ip_counts.entry(bucket).or_insert(0) += 1;

            PreAuthSlotGuard {
                id,
                evict_watermark: self.evict_watermark,
                cancel,
                state: self.state.clone(),
            }
        };

        for cancel in to_cancel {
            cancel.cancel();
        }
        Some(guard)
    }

    pub fn try_acquire_fallback_splice(&self) -> Option<OwnedSemaphorePermit> {
        self.fallback_sem.clone().try_acquire_owned().ok()
    }

    pub fn try_acquire_evicted_decoy(&self) -> Option<OwnedSemaphorePermit> {
        self.decoy_sem.clone().try_acquire_owned().ok()
    }

    pub fn active_preauth_count(&self) -> usize {
        self.state.lock().entries.len()
    }

    pub fn per_ip_preauth_count(&self, ip: IpAddr) -> usize {
        self.state.lock().per_ip_count(SourceIpBucket::from_ip(ip))
    }
}

pub struct PreAuthSlotGuard {
    id: u64,
    evict_watermark: usize,
    cancel: CancellationToken,
    state: Arc<Mutex<AdmissionState>>,
}

impl PreAuthSlotGuard {
    fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    fn enter_post_tls_silent(&self) -> bool {
        let mut to_cancel = Vec::new();
        let active = {
            let mut state = self.state.lock();
            let Some(entry) = state.entries.get_mut(&self.id) else {
                return false;
            };
            entry.stage = PreAuthStage::PostTlsSilent;

            while state.entries.len() > self.evict_watermark {
                let oldest_other = state
                    .entries
                    .iter()
                    .find(|(id, e)| **id != self.id && e.stage == PreAuthStage::PostTlsSilent)
                    .map(|(&id, _)| id);
                let Some(id) = oldest_other else {
                    break;
                };
                if let Some(cancel) = state.evict_entry(id) {
                    to_cancel.push(cancel);
                }
            }
            true
        };
        for cancel in to_cancel {
            cancel.cancel();
        }
        active
    }
}

impl Drop for PreAuthSlotGuard {
    fn drop(&mut self) {
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.remove(&self.id) {
            state.decrement_ip(entry.bucket);
        }
    }
}

fn sample_server_idle_timeout() -> Duration {
    let ms = rand::thread_rng()
        .gen_range(TLS_STEALTH_SERVER_IDLE_MIN_MS..=TLS_STEALTH_SERVER_IDLE_MAX_MS);
    Duration::from_millis(ms)
}

fn format_rfc9110_imf_fixdate() -> String {
    chrono::Utc::now()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

fn build_http11_404_response() -> Vec<u8> {
    let date = format_rfc9110_imf_fixdate();
    let mut out = Vec::with_capacity(160);
    out.extend_from_slice(b"HTTP/1.1 404 Not Found\r\nDate: ");
    out.extend_from_slice(date.as_bytes());
    out.extend_from_slice(
        b"\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 19\r\nConnection: close\r\n\r\n",
    );
    out.extend_from_slice(DECOY_404_BODY);
    out
}

fn build_http11_400_response() -> Vec<u8> {
    let date = format_rfc9110_imf_fixdate();
    let mut out = Vec::with_capacity(160);
    out.extend_from_slice(b"HTTP/1.1 400 Bad Request\r\nDate: ");
    out.extend_from_slice(date.as_bytes());
    out.extend_from_slice(
        b"\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 16\r\nConnection: close\r\n\r\n",
    );
    out.extend_from_slice(DECOY_400_BODY);
    out
}

fn build_http11_408_response() -> Vec<u8> {
    let date = format_rfc9110_imf_fixdate();
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(b"HTTP/1.1 408 Request Timeout\r\nDate: ");
    out.extend_from_slice(date.as_bytes());
    out.extend_from_slice(b"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    out
}

fn contains_non_http_binary(buf: &[u8]) -> bool {
    buf.iter()
        .any(|&b| b != b'\r' && b != b'\n' && b != b'\t' && !(0x20..=0x7e).contains(&b))
}

fn looks_like_http11_request_line(buf: &[u8]) -> bool {
    let line_end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|p| p + 2))
        .unwrap_or(buf.len());
    if contains_non_http_binary(&buf[..header_end]) {
        return false;
    }
    let mut line = &buf[..line_end];
    if let Some(stripped) = line.strip_suffix(b"\r") {
        line = stripped;
    }
    let mut parts = line.split(|&b| b == b' ');
    let Some(method) = parts.next() else {
        return false;
    };
    let Some(target) = parts.next() else {
        return false;
    };
    let Some(version) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    let valid_method =
        (1..=16).contains(&method.len()) && method.iter().all(|b| b.is_ascii_uppercase());
    let valid_target = !target.is_empty() && target.iter().all(|&b| (0x21..=0x7e).contains(&b));
    let valid_version =
        version.starts_with(b"HTTP/1.") && version.len() == 8 && version[7].is_ascii_digit();
    valid_method && valid_target && valid_version
}

fn append_h2_frame(out: &mut Vec<u8>, frame_type: u8, flags: u8, stream_id: u32, payload: &[u8]) {
    let len = payload.len();
    out.push(((len >> 16) & 0xff) as u8);
    out.push(((len >> 8) & 0xff) as u8);
    out.push((len & 0xff) as u8);
    out.push(frame_type);
    out.push(flags);
    out.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    out.extend_from_slice(payload);
}

fn build_h2_goaway_frame(last_stream_id: u32, error_code: u32) -> Vec<u8> {
    let mut payload = [0u8; 8];
    payload[..4].copy_from_slice(&(last_stream_id & 0x7fff_ffff).to_be_bytes());
    payload[4..].copy_from_slice(&error_code.to_be_bytes());
    let mut out = Vec::with_capacity(9 + 8);
    append_h2_frame(&mut out, 0x07, 0x00, 0, &payload);
    out
}

fn build_h2_404_response_frames(stream_id: u32) -> Vec<u8> {
    let mut hpack = Vec::with_capacity(4 + H2_404_CONTENT_TYPE.len());
    // RFC 7541 static table index 13: `:status: 404` -> 0x80 | 13 = 0x8d
    hpack.push(0x8d);
    // RFC 7541 §6.2.2 literal header without indexing (0000xxxx), static name index 31 (`content-type`):
    // 4-bit prefix 15 (0x0f), remainder 31 - 15 = 16 (0x10).
    hpack.extend_from_slice(&[0x0f, 0x10]);
    hpack.push(H2_404_CONTENT_TYPE.len() as u8);
    hpack.extend_from_slice(H2_404_CONTENT_TYPE);

    let mut out = Vec::with_capacity(9 + hpack.len() + 9 + DECOY_404_BODY.len() + 9 + 8);
    // HEADERS (type=0x01, flags=END_HEADERS 0x04)
    append_h2_frame(&mut out, 0x01, 0x04, stream_id, &hpack);
    // DATA (type=0x00, flags=END_STREAM 0x01)
    append_h2_frame(&mut out, 0x00, 0x01, stream_id, DECOY_404_BODY);
    // GOAWAY (type=0x07, NO_ERROR=0)
    out.extend_from_slice(&build_h2_goaway_frame(stream_id, H2_ERROR_NO_ERROR));
    out
}

fn has_http_header_terminator(buf: &[u8]) -> bool {
    buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.windows(2).any(|w| w == b"\n\n")
}

async fn write_decoy_and_shutdown<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    payload: &[u8],
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(TLS_STEALTH_DECOY_WRITE_TIMEOUT, async {
        stream.write_all(payload).await?;
        stream.flush().await?;
        stream.shutdown().await
    })
    .await;
}

async fn respond_http11_probe_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    already_read: &[u8],
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut drained = already_read.to_vec();
    if !drained.is_empty()
        && !drained.starts_with(AUTH_MAGIC)
        && !contains_non_http_binary(&drained)
        && !has_http_header_terminator(&drained)
        && drained.len() < HTTP11_MAX_DRAIN_BYTES
    {
        let deadline = tokio::time::Instant::now() + TLS_STEALTH_PROBE_DRAIN_TIMEOUT;
        let mut scratch = [0u8; 1024];
        while drained.len() < HTTP11_MAX_DRAIN_BYTES {
            let max_read = (HTTP11_MAX_DRAIN_BYTES - drained.len()).min(scratch.len());
            match tokio::time::timeout_at(deadline, stream.read(&mut scratch[..max_read])).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => {
                    drained.extend_from_slice(&scratch[..n]);
                    if contains_non_http_binary(&scratch[..n])
                        || has_http_header_terminator(&drained)
                    {
                        break;
                    }
                }
            }
        }
    }

    let response = if looks_like_http11_request_line(&drained) {
        build_http11_404_response()
    } else {
        build_http11_400_response()
    };
    write_decoy_and_shutdown(stream, &response).await;
}

async fn respond_http11_408_and_close<S>(stream: &mut tokio_rustls::server::TlsStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = build_http11_408_response();
    write_decoy_and_shutdown(stream, &response).await;
}

async fn fill_inspect_buffer<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    buf: &mut Vec<u8>,
    target_len: usize,
    deadline: tokio::time::Instant,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if target_len > H2_MAX_INSPECT_BUF {
        return false;
    }
    let mut tmp = [0u8; 1024];
    while buf.len() < target_len {
        let want = (H2_MAX_INSPECT_BUF - buf.len()).min(tmp.len());
        if want == 0 {
            return false;
        }
        match tokio::time::timeout_at(deadline, stream.read(&mut tmp[..want])).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return false,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    true
}

async fn respond_h2_404_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    already_read: &[u8],
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let write_deadline = tokio::time::Instant::now() + TLS_STEALTH_DECOY_WRITE_TIMEOUT;
    let settings_sent = tokio::time::timeout_at(write_deadline, async {
        stream.write_all(&H2_SERVER_SETTINGS_FRAME).await?;
        stream.flush().await
    })
    .await;
    if !matches!(settings_sent, Ok(Ok(()))) {
        let _ = tokio::time::timeout(TLS_STEALTH_DECOY_WRITE_TIMEOUT, stream.shutdown()).await;
        return;
    }

    let mut response_stream_id: Option<u32> = None;
    let mut goaway_error_code: u32 = H2_ERROR_NO_ERROR;

    if already_read.starts_with(AUTH_MAGIC) {
        goaway_error_code = H2_ERROR_PROTOCOL_ERROR;
    } else if !already_read.is_empty() {
        let drain_deadline = tokio::time::Instant::now() + TLS_STEALTH_PROBE_DRAIN_TIMEOUT;
        let mut buf = already_read.to_vec();

        if buf.len() < H2_CLIENT_PREFACE.len() && H2_CLIENT_PREFACE.starts_with(&buf) {
            let _ = fill_inspect_buffer(stream, &mut buf, H2_CLIENT_PREFACE.len(), drain_deadline)
                .await;
        }

        if buf.starts_with(H2_CLIENT_PREFACE) {
            let mut cursor = H2_CLIENT_PREFACE.len();
            for _ in 0..H2_MAX_FRAMES_TO_INSPECT {
                if !fill_inspect_buffer(stream, &mut buf, cursor + 9, drain_deadline).await {
                    break;
                }
                let h = &buf[cursor..cursor + 9];
                let frame_len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | (h[2] as usize);
                let frame_type = h[3];
                let flags = h[4];
                let stream_id = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
                cursor += 9;

                if frame_len > 16_384 {
                    goaway_error_code = H2_ERROR_PROTOCOL_ERROR;
                    break;
                }
                if !fill_inspect_buffer(stream, &mut buf, cursor + frame_len, drain_deadline).await
                {
                    break;
                }
                cursor += frame_len;

                if frame_type == 0x04 {
                    if stream_id != 0 {
                        goaway_error_code = H2_ERROR_PROTOCOL_ERROR;
                        break;
                    }
                    if (flags & 0x01) == 0 {
                        let ack_ok = tokio::time::timeout(TLS_STEALTH_DECOY_WRITE_TIMEOUT, async {
                            stream.write_all(&H2_SETTINGS_ACK_FRAME).await?;
                            stream.flush().await
                        })
                        .await;
                        if !matches!(ack_ok, Ok(Ok(()))) {
                            break;
                        }
                    }
                } else if frame_type == 0x01 {
                    if stream_id != 0 && (stream_id & 1) == 1 {
                        response_stream_id = Some(stream_id);
                    } else {
                        goaway_error_code = H2_ERROR_PROTOCOL_ERROR;
                    }
                    break;
                }
            }
        } else {
            goaway_error_code = H2_ERROR_PROTOCOL_ERROR;
        }
    }

    // RFC 9113 §5.1: NEVER send HEADERS/DATA on an unopened `idle` stream!
    let frames = match response_stream_id {
        Some(stream_id) => build_h2_404_response_frames(stream_id),
        None => build_h2_goaway_frame(0, goaway_error_code),
    };
    write_decoy_and_shutdown(stream, &frames).await;
}

async fn respond_h2_timeout_and_close<S>(stream: &mut tokio_rustls::server::TlsStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut out = Vec::with_capacity(H2_SERVER_SETTINGS_FRAME.len() + 17);
    out.extend_from_slice(&H2_SERVER_SETTINGS_FRAME);
    out.extend_from_slice(&build_h2_goaway_frame(0, H2_ERROR_NO_ERROR));
    write_decoy_and_shutdown(stream, &out).await;
}

async fn emit_decoy_probe_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    alpn: Option<&[u8]>,
    already_read: &[u8],
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if alpn == Some(ALPN_H2) {
        respond_h2_404_and_close(stream, already_read).await;
    } else {
        respond_http11_probe_and_close(stream, already_read).await;
    }
}

async fn emit_decoy_timeout_and_close<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    alpn: Option<&[u8]>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if alpn == Some(ALPN_H2) {
        respond_h2_timeout_and_close(stream).await;
    } else {
        respond_http11_408_and_close(stream).await;
    }
}

async fn try_splice_to_fallback_backend<S>(
    tls_stream: &mut tokio_rustls::server::TlsStream<S>,
    fallback_addr: &str,
    already_read: &[u8],
    supervisor: Option<&TlsStealthAdmissionSupervisor>,
    net_ns: Option<&NetNS>,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _splice_permit = match supervisor {
        Some(sup) => match sup.try_acquire_fallback_splice() {
            Some(p) => Some(p),
            None => return false,
        },
        None => None,
    };

    let connect_fut = async {
        let stream = match net_ns {
            Some(ns) => {
                let addr = fallback_addr.to_owned();
                ns.run_async(|| async move { tokio::net::TcpStream::connect(&addr).await })
                    .await?
            }
            None => tokio::net::TcpStream::connect(fallback_addr).await?,
        };
        let _ = stream.set_nodelay(true);
        Ok::<_, io::Error>(stream)
    };

    let Ok(Ok(mut backend)) =
        tokio::time::timeout(TLS_STEALTH_FALLBACK_CONNECT_TIMEOUT, connect_fut).await
    else {
        return false;
    };

    if !already_read.is_empty() {
        let preface_write = tokio::time::timeout(TLS_STEALTH_FALLBACK_CONNECT_TIMEOUT, async {
            backend.write_all(already_read).await?;
            backend.flush().await
        })
        .await;
        if !matches!(preface_write, Ok(Ok(()))) {
            return false;
        }
    }

    let _ = tokio::time::timeout(
        TLS_STEALTH_FALLBACK_SPLICE_TIMEOUT,
        tokio::io::copy_bidirectional(tls_stream, &mut backend),
    )
    .await;
    let _ = tokio::time::timeout(TLS_STEALTH_DECOY_WRITE_TIMEOUT, tls_stream.shutdown()).await;
    true
}

pub async fn upgrade_client<S>(
    socket: S,
    requested_url: url::Url,
    network_name: &str,
    network_secret: &str,
    flags_stealth_sni: &str,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let client_config = build_client_tls_config()?;
    upgrade_client_with_config(
        socket,
        requested_url,
        network_name,
        network_secret,
        flags_stealth_sni,
        client_config,
    )
    .await
}

pub async fn upgrade_client_with_config<S>(
    socket: S,
    requested_url: url::Url,
    network_name: &str,
    network_secret: &str,
    flags_stealth_sni: &str,
    client_config: Arc<rustls::ClientConfig>,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let alpn_protocols = parse_client_alpn(&requested_url)?;
    let sni = resolve_client_sni(&requested_url, flags_stealth_sni, network_name);
    let server_name = ServerName::try_from(sni.clone()).map_err(|_| {
        TunnelError::InvalidProtocol(format!("invalid tls-stealth TLS SNI '{sni}'"))
    })?;

    let local_addr = socket.local_addr()?;
    let peer_addr = socket.peer_addr()?;

    let effective_client_config = if client_config.alpn_protocols == alpn_protocols {
        client_config
    } else {
        let mut overridden = (*client_config).clone();
        overridden.alpn_protocols = alpn_protocols;
        Arc::new(overridden)
    };
    let connector = TlsConnector::from(effective_client_config);
    let auth_key = derive_tls_stealth_auth_key(network_name, network_secret);

    let tls_stream = tokio::time::timeout(TLS_STEALTH_CLIENT_AUTH_TIMEOUT, async move {
        let mut tls_stream = connector.connect(server_name, socket).await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth TLS 1.3 handshake failed: {e}"))
        })?;
        let ekm = tls_stream
            .get_ref()
            .1
            .export_keying_material([0u8; 32], EKM_LABEL, None)
            .map_err(|e| {
                TunnelError::ProtocolError(format!("tls-stealth TLS 1.3 EKM export failed: {e}"))
            })?;

        let mut client_nonce = [0u8; NONCE_LEN];
        rand::thread_rng().fill_bytes(&mut client_nonce);
        let client_mac = compute_client_mac(&auth_key, &ekm, &client_nonce);
        let auth_frame = encode_auth_frame(&client_nonce, &client_mac);

        tls_stream.write_all(&auth_frame).await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth client auth write failed: {e}"))
        })?;
        tls_stream.flush().await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth client auth flush failed: {e}"))
        })?;

        let mut reply_header = [0u8; FIXED_AUTH_HEADER_LEN];
        tls_stream
            .read_exact(&mut reply_header)
            .await
            .map_err(|e| {
                TunnelError::ProtocolError(format!("tls-stealth server auth read failed: {e}"))
            })?;

        if &reply_header[..AUTH_MAGIC.len()] != AUTH_MAGIC {
            return Err(TunnelError::ProtocolError(
                "tls-stealth server rejected auth or returned decoy".to_owned(),
            ));
        }

        let server_nonce: &[u8; NONCE_LEN] = reply_header
            [AUTH_MAGIC.len()..AUTH_MAGIC.len() + NONCE_LEN]
            .try_into()
            .expect("slice matches NONCE_LEN");
        let server_tag =
            &reply_header[AUTH_MAGIC.len() + NONCE_LEN..AUTH_MAGIC.len() + NONCE_LEN + MAC_LEN];
        let pad_len = u16::from_be_bytes([
            reply_header[FIXED_AUTH_HEADER_LEN - 2],
            reply_header[FIXED_AUTH_HEADER_LEN - 1],
        ]) as usize;

        if pad_len > MAX_AUTH_PADDING_LEN {
            return Err(TunnelError::ProtocolError(
                "tls-stealth server auth padding exceeds maximum bound".to_owned(),
            ));
        }

        if pad_len > 0 {
            let mut pad_buf = [0u8; MAX_AUTH_PADDING_LEN];
            tls_stream
                .read_exact(&mut pad_buf[..pad_len])
                .await
                .map_err(|e| {
                    TunnelError::ProtocolError(format!(
                        "tls-stealth server auth padding read failed: {e}"
                    ))
                })?;
        }

        if !verify_server_mac(&auth_key, &ekm, &client_nonce, server_nonce, server_tag) {
            return Err(TunnelError::ProtocolError(
                "tls-stealth server mutual HMAC verification failed".to_owned(),
            ));
        }

        Ok::<_, TunnelError>(tls_stream)
    })
    .await
    .map_err(TunnelError::Timeout)??;

    let info = TunnelInfo {
        tunnel_type: TLS_STEALTH_SCHEME.to_owned(),
        local_addr: Some(
            build_url_from_socket_addr(&local_addr.to_string(), TLS_STEALTH_SCHEME).into(),
        ),
        remote_addr: Some(requested_url.into()),
        resolved_remote_addr: Some(
            build_url_from_socket_addr(&peer_addr.to_string(), TLS_STEALTH_SCHEME).into(),
        ),
    };
    Ok(wrap_tls_stealth_tunnel(
        TlsStealthStream::new(tls_stream, local_addr, peer_addr),
        info,
    ))
}

enum ServerPreAuthRead {
    Complete {
        header: [u8; FIXED_AUTH_HEADER_LEN],
        raw_frame: Vec<u8>,
    },
    ProbeOrEof {
        already_read: Vec<u8>,
        io_closed: bool,
    },
    TimedOut {
        partial_read: Vec<u8>,
        evicted: bool,
    },
}

async fn read_server_auth_frame<S>(
    stream: &mut tokio_rustls::server::TlsStream<S>,
    deadline: tokio::time::Instant,
    cancel: Option<&CancellationToken>,
) -> ServerPreAuthRead
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut header = [0u8; FIXED_AUTH_HEADER_LEN];
    let mut filled = 0usize;

    while filled < FIXED_AUTH_HEADER_LEN {
        let read_res = match cancel {
            Some(token) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        return ServerPreAuthRead::TimedOut {
                            partial_read: header[..filled].to_vec(),
                            evicted: true,
                        };
                    }
                    res = tokio::time::timeout_at(deadline, stream.read(&mut header[filled..])) => res,
                }
            }
            None => tokio::time::timeout_at(deadline, stream.read(&mut header[filled..])).await,
        };

        match read_res {
            Err(_) => {
                return ServerPreAuthRead::TimedOut {
                    partial_read: header[..filled].to_vec(),
                    evicted: false,
                };
            }
            Ok(Ok(0)) | Ok(Err(_)) => {
                return ServerPreAuthRead::ProbeOrEof {
                    already_read: header[..filled].to_vec(),
                    io_closed: true,
                };
            }
            Ok(Ok(n)) => {
                filled += n;
                let checked = filled.min(AUTH_MAGIC.len());
                if header[..checked] != AUTH_MAGIC[..checked] {
                    return ServerPreAuthRead::ProbeOrEof {
                        already_read: header[..filled].to_vec(),
                        io_closed: false,
                    };
                }
            }
        }
    }

    let pad_len = u16::from_be_bytes([
        header[FIXED_AUTH_HEADER_LEN - 2],
        header[FIXED_AUTH_HEADER_LEN - 1],
    ]) as usize;
    if pad_len > MAX_AUTH_PADDING_LEN {
        return ServerPreAuthRead::ProbeOrEof {
            already_read: header.to_vec(),
            io_closed: false,
        };
    }

    let mut raw_frame = Vec::with_capacity(FIXED_AUTH_HEADER_LEN + pad_len);
    raw_frame.extend_from_slice(&header);
    if pad_len > 0 {
        let mut pad_buf = [0u8; MAX_AUTH_PADDING_LEN];
        let pad_res = match cancel {
            Some(token) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        return ServerPreAuthRead::TimedOut {
                            partial_read: raw_frame,
                            evicted: true,
                        };
                    }
                    res = tokio::time::timeout_at(deadline, stream.read_exact(&mut pad_buf[..pad_len])) => res,
                }
            }
            None => {
                tokio::time::timeout_at(deadline, stream.read_exact(&mut pad_buf[..pad_len])).await
            }
        };
        match pad_res {
            Err(_) => {
                return ServerPreAuthRead::TimedOut {
                    partial_read: raw_frame,
                    evicted: false,
                };
            }
            Ok(Ok(_)) => {
                raw_frame.extend_from_slice(&pad_buf[..pad_len]);
            }
            Ok(Err(_)) => {
                return ServerPreAuthRead::ProbeOrEof {
                    already_read: raw_frame,
                    io_closed: true,
                };
            }
        }
    }

    ServerPreAuthRead::Complete { header, raw_frame }
}

pub async fn upgrade_server<S>(
    socket: S,
    local_url: url::Url,
    network_name: &str,
    network_secret: &str,
    stealth_sni: &str,
    cert_path: Option<&Path>,
    key_path: Option<&Path>,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let effective_sni = resolve_server_sni(stealth_sni, network_name);
    let server_config = build_server_tls_config(&effective_sni, cert_path, key_path)?;
    upgrade_server_with_config(
        socket,
        local_url,
        network_name,
        network_secret,
        server_config,
    )
    .await
}

pub async fn upgrade_server_with_config<S>(
    socket: S,
    local_url: url::Url,
    network_name: &str,
    network_secret: &str,
    server_config: Arc<rustls::ServerConfig>,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    upgrade_server_supervised(
        socket,
        local_url,
        network_name,
        network_secret,
        server_config,
        None,
        None,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn upgrade_server_supervised<S>(
    socket: S,
    local_url: url::Url,
    network_name: &str,
    network_secret: &str,
    server_config: Arc<rustls::ServerConfig>,
    supervisor: Option<&TlsStealthAdmissionSupervisor>,
    fallback_addr: Option<&str>,
    net_ns: Option<&NetNS>,
) -> Result<Box<dyn Tunnel>, TunnelError>
where
    S: VirtualTcpSocket,
{
    let local_addr = socket.local_addr()?;
    let peer_addr = socket.peer_addr()?;

    let mut pre_auth_guard = match supervisor {
        Some(sup) => match sup.admit(peer_addr.ip()) {
            Some(guard) => Some(guard),
            None => {
                return Err(TunnelError::ProtocolError(
                    "tls-stealth pre-auth admission cap reached; closing overflow socket"
                        .to_owned(),
                ));
            }
        },
        None => None,
    };

    // Stage 1: hard 3s timeout on pre-TLS handshake so raw empty TCP connections never hold slots.
    let acceptor = TlsAcceptor::from(server_config);
    let accept_res = match pre_auth_guard.as_ref() {
        Some(guard) => {
            tokio::select! {
                biased;
                _ = guard.cancel_token().cancelled() => {
                    return Err(TunnelError::ProtocolError(
                        "tls-stealth pre-TLS connection evicted under pre-auth pressure".to_owned(),
                    ));
                }
                res = tokio::time::timeout(TLS_STEALTH_PRE_TLS_HANDSHAKE_TIMEOUT, acceptor.accept(socket)) => res,
            }
        }
        None => {
            tokio::time::timeout(
                TLS_STEALTH_PRE_TLS_HANDSHAKE_TIMEOUT,
                acceptor.accept(socket),
            )
            .await
        }
    };
    let mut tls_stream = accept_res
        .map_err(TunnelError::Timeout)?
        .map_err(|e| TunnelError::ProtocolError(format!("tls-stealth TLS accept failed: {e}")))?;

    if let Some(guard) = pre_auth_guard.as_ref()
        && !guard.enter_post_tls_silent()
    {
        return Err(TunnelError::ProtocolError(
            "tls-stealth connection evicted before post-TLS auth phase".to_owned(),
        ));
    }

    let negotiated_alpn = tls_stream.get_ref().1.alpn_protocol().map(|v| v.to_vec());
    let ekm = tls_stream
        .get_ref()
        .1
        .export_keying_material([0u8; 32], EKM_LABEL, None)
        .map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth TLS 1.3 EKM export failed: {e}"))
        })?;

    // Stage 2: jittered 10..15s timeout ONLY on post-TLS auth frame read (with FIFO watermark eviction).
    let post_tls_deadline = tokio::time::Instant::now() + sample_server_idle_timeout();
    let cancel_token = pre_auth_guard.as_ref().map(|g| g.cancel_token());
    let (header, raw_frame) =
        match read_server_auth_frame(&mut tls_stream, post_tls_deadline, cancel_token).await {
            ServerPreAuthRead::Complete { header, raw_frame } => (header, raw_frame),
            ServerPreAuthRead::ProbeOrEof {
                already_read,
                io_closed,
            } => {
                // Release pre-auth slot BEFORE fallback splicing or writing decoy response.
                drop(pre_auth_guard.take());
                if !io_closed
                    && let Some(backend_addr) = fallback_addr
                    && try_splice_to_fallback_backend(
                        &mut tls_stream,
                        backend_addr,
                        &already_read,
                        supervisor,
                        net_ns,
                    )
                    .await
                {
                    return Err(TunnelError::InvalidPacket(
                        "tls-stealth unauthorized probe spliced to fallback backend".to_owned(),
                    ));
                }
                emit_decoy_probe_and_close(
                    &mut tls_stream,
                    negotiated_alpn.as_deref(),
                    &already_read,
                )
                .await;
                return Err(TunnelError::InvalidPacket(
                    "tls-stealth unauthorized probe served decoy".to_owned(),
                ));
            }
            ServerPreAuthRead::TimedOut {
                partial_read,
                evicted,
            } => {
                drop(pre_auth_guard.take());
                if evicted {
                    let _decoy_permit = match supervisor {
                        Some(sup) => match sup.try_acquire_evicted_decoy() {
                            Some(p) => Some(p),
                            None => {
                                return Err(TunnelError::InvalidPacket(
                                    "tls-stealth evicted silent waiter dropped under decoy flood"
                                        .to_owned(),
                                ));
                            }
                        },
                        None => None,
                    };
                    emit_decoy_timeout_and_close(&mut tls_stream, negotiated_alpn.as_deref()).await;
                    return Err(TunnelError::InvalidPacket(
                        "tls-stealth post-TLS silent waiter evicted cleanly".to_owned(),
                    ));
                }

                if let Some(backend_addr) = fallback_addr
                    && try_splice_to_fallback_backend(
                        &mut tls_stream,
                        backend_addr,
                        &partial_read,
                        supervisor,
                        net_ns,
                    )
                    .await
                {
                    return Err(TunnelError::InvalidPacket(
                        "tls-stealth slow pre-auth probe spliced to fallback backend".to_owned(),
                    ));
                }
                emit_decoy_timeout_and_close(&mut tls_stream, negotiated_alpn.as_deref()).await;
                return Err(TunnelError::InvalidPacket(
                    "tls-stealth slow pre-auth probe closed cleanly".to_owned(),
                ));
            }
        };

    let client_nonce: &[u8; NONCE_LEN] = header[AUTH_MAGIC.len()..AUTH_MAGIC.len() + NONCE_LEN]
        .try_into()
        .expect("slice matches NONCE_LEN");
    let client_tag = &header[AUTH_MAGIC.len() + NONCE_LEN..AUTH_MAGIC.len() + NONCE_LEN + MAC_LEN];
    let auth_key = derive_tls_stealth_auth_key(network_name, network_secret);

    if !verify_client_mac(&auth_key, &ekm, client_nonce, client_tag) {
        drop(pre_auth_guard.take());
        if let Some(backend_addr) = fallback_addr
            && try_splice_to_fallback_backend(
                &mut tls_stream,
                backend_addr,
                &raw_frame,
                supervisor,
                net_ns,
            )
            .await
        {
            return Err(TunnelError::InvalidPacket(
                "tls-stealth invalid network auth spliced to fallback backend".to_owned(),
            ));
        }
        emit_decoy_probe_and_close(&mut tls_stream, negotiated_alpn.as_deref(), AUTH_MAGIC).await;
        return Err(TunnelError::InvalidPacket(
            "tls-stealth invalid network auth served decoy".to_owned(),
        ));
    }

    let mut server_nonce = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut server_nonce);
    let server_mac = compute_server_mac(&auth_key, &ekm, client_nonce, &server_nonce);
    let reply_frame = encode_auth_frame(&server_nonce, &server_mac);

    tokio::time::timeout(TLS_STEALTH_PRE_TLS_HANDSHAKE_TIMEOUT, async {
        tls_stream.write_all(&reply_frame).await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth server auth write failed: {e}"))
        })?;
        tls_stream.flush().await.map_err(|e| {
            TunnelError::ProtocolError(format!("tls-stealth server auth flush failed: {e}"))
        })?;
        Ok::<_, TunnelError>(())
    })
    .await
    .map_err(TunnelError::Timeout)??;

    drop(pre_auth_guard.take());

    let remote_url = build_url_from_socket_addr(&peer_addr.to_string(), TLS_STEALTH_SCHEME);
    let info = TunnelInfo {
        tunnel_type: TLS_STEALTH_SCHEME.to_owned(),
        local_addr: Some(local_url.into()),
        remote_addr: Some(remote_url.clone().into()),
        resolved_remote_addr: Some(remote_url.into()),
    };
    Ok(wrap_tls_stealth_tunnel(
        TlsStealthStream::new(tls_stream, local_addr, peer_addr),
        info,
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use easytier_core::packet::ZCPacket;
    use futures::{SinkExt as _, StreamExt as _};
    use rcgen::generate_simple_self_signed;
    use rustls::pki_types::ServerName;
    use tempfile::NamedTempFile;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream, duplex};

    use super::*;
    use crate::{
        socket::tcp::RuntimeTcpSocket,
        tunnel::stealth_tls::{build_tls13_client_config, derive_auto_sni},
    };

    struct DuplexVirtualTcpSocket {
        inner: DuplexStream,
        local: SocketAddr,
        peer: SocketAddr,
    }

    impl AsyncRead for DuplexVirtualTcpSocket {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for DuplexVirtualTcpSocket {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    impl VirtualTcpSocket for DuplexVirtualTcpSocket {
        fn into_split(self) -> VirtualTcpSplit {
            let (reader, writer) = tokio::io::split(self);
            (Box::new(reader), Box::new(writer))
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(self.local)
        }

        fn peer_addr(&self) -> io::Result<SocketAddr> {
            Ok(self.peer)
        }
    }

    fn duplex_pair() -> (DuplexVirtualTcpSocket, DuplexVirtualTcpSocket) {
        let (a, b) = duplex(64 * 1024);
        let client_addr: SocketAddr = "127.0.0.1:41001".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:11014".parse().unwrap();
        (
            DuplexVirtualTcpSocket {
                inner: a,
                local: client_addr,
                peer: server_addr,
            },
            DuplexVirtualTcpSocket {
                inner: b,
                local: server_addr,
                peer: client_addr,
            },
        )
    }

    fn assert_no_easytier_bytes(bytes: &[u8]) {
        assert!(
            !bytes.windows(4).any(|w| {
                w == AUTH_MAGIC
                    || w == b"ETQ1"
                    || w == 0xd1e1_a5e1u32.to_be_bytes()
                    || w == 0xd1e1_a5e1u32.to_le_bytes()
            }),
            "decoy response leaked EasyTier signature bytes: {bytes:?}"
        );
    }

    fn parse_h2_frames(bytes: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        let mut cursor = 0usize;
        let mut frames = Vec::new();
        while cursor < bytes.len() {
            assert!(
                cursor + 9 <= bytes.len(),
                "truncated HTTP/2 frame header at offset {cursor} in {} bytes",
                bytes.len()
            );
            let h = &bytes[cursor..cursor + 9];
            let len = ((h[0] as usize) << 16) | ((h[1] as usize) << 8) | (h[2] as usize);
            let frame_type = h[3];
            let flags = h[4];
            let stream_id = u32::from_be_bytes([h[5] & 0x7f, h[6], h[7], h[8]]);
            cursor += 9;
            assert!(
                cursor + len <= bytes.len(),
                "truncated HTTP/2 frame payload (need {len}, have {})",
                bytes.len() - cursor
            );
            let payload = bytes[cursor..cursor + len].to_vec();
            cursor += len;
            frames.push((frame_type, flags, stream_id, payload));
        }
        frames
    }

    fn assert_http11_response_shape(
        response: &[u8],
        expected_status_line: &str,
        expected_body: &[u8],
    ) {
        assert_no_easytier_bytes(response);
        let split = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP/1.1 decoy must contain CRLFCRLF header terminator");
        let headers_str = std::str::from_utf8(&response[..split]).unwrap();
        let body = &response[split + 4..];
        assert_eq!(body, expected_body);

        let mut lines = headers_str.split("\r\n");
        assert_eq!(lines.next(), Some(expected_status_line));
        let mut saw_date = false;
        let mut saw_conn_close = false;
        let mut saw_content_len = false;
        let expected_cl = format!("Content-Length: {}", expected_body.len());
        for line in lines {
            if let Some(date_val) = line.strip_prefix("Date: ") {
                // RFC 9110 §5.6.7 IMF-fixdate: "Sat, 12 Dec 2026 05:45:09 GMT" (29 chars)
                assert_eq!(date_val.len(), 29, "invalid IMF-fixdate: {date_val}");
                assert!(
                    date_val.ends_with(" GMT"),
                    "Date must end in GMT: {date_val}"
                );
                saw_date = true;
            } else if line.eq_ignore_ascii_case("Connection: close") {
                saw_conn_close = true;
            } else if line == expected_cl {
                saw_content_len = true;
            }
        }
        assert!(saw_date, "missing RFC 9110 Date header in {headers_str}");
        assert!(saw_conn_close, "missing Connection: close in {headers_str}");
        assert!(saw_content_len, "missing {expected_cl} in {headers_str}");
    }

    fn assert_h2_goaway_without_headers(
        bytes: &[u8],
        expect_settings_ack: bool,
        expected_error_code: u32,
    ) {
        assert_no_easytier_bytes(bytes);
        let frames = parse_h2_frames(bytes);
        assert!(
            frames
                .iter()
                .any(|(t, f, s, _)| *t == 0x04 && (*f & 0x01) == 0 && *s == 0),
            "expected server SETTINGS frame, got {frames:?}"
        );
        if expect_settings_ack {
            assert!(
                frames.iter().any(|(t, f, s, p)| *t == 0x04
                    && (*f & 0x01) == 0x01
                    && *s == 0
                    && p.is_empty()),
                "expected server SETTINGS ACK frame, got {frames:?}"
            );
        }
        assert!(
            !frames.iter().any(|(t, _, _, _)| *t == 0x01 || *t == 0x00),
            "RFC 9113 violation: server wrote HEADERS/DATA when no client stream was opened: {frames:?}"
        );
        let goaway = frames
            .iter()
            .find(|(t, _, s, _)| *t == 0x07 && *s == 0)
            .expect("expected GOAWAY frame");
        assert_eq!(goaway.3.len(), 8);
        assert_eq!(u32::from_be_bytes(goaway.3[..4].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_be_bytes(goaway.3[4..8].try_into().unwrap()),
            expected_error_code
        );
    }

    fn assert_h2_404_sequence(bytes: &[u8], expected_stream_id: u32, expect_settings_ack: bool) {
        assert_no_easytier_bytes(bytes);
        let frames = parse_h2_frames(bytes);
        assert!(
            frames
                .iter()
                .any(|(t, f, s, _)| *t == 0x04 && (*f & 0x01) == 0 && *s == 0),
            "expected server SETTINGS frame, got {frames:?}"
        );
        if expect_settings_ack {
            assert!(
                frames.iter().any(|(t, f, s, p)| *t == 0x04
                    && (*f & 0x01) == 0x01
                    && *s == 0
                    && p.is_empty()),
                "expected server SETTINGS ACK frame, got {frames:?}"
            );
        }

        let headers = frames
            .iter()
            .find(|(t, _, s, _)| *t == 0x01 && *s == expected_stream_id)
            .expect("expected HEADERS frame on target stream");
        assert_ne!(headers.1 & 0x04, 0, "HEADERS must carry END_HEADERS");
        assert_eq!(headers.3[0], 0x8d, "HPACK must encode :status 404 (0x8d)");
        assert_eq!(
            &headers.3[1..3],
            &[0x0f, 0x10],
            "HPACK content-type index 31"
        );
        assert_eq!(headers.3[3] as usize, H2_404_CONTENT_TYPE.len());
        assert_eq!(&headers.3[4..], H2_404_CONTENT_TYPE);

        let data = frames
            .iter()
            .find(|(t, _, s, _)| *t == 0x00 && *s == expected_stream_id)
            .expect("expected DATA frame on target stream");
        assert_ne!(data.1 & 0x01, 0, "DATA must carry END_STREAM");
        assert_eq!(data.3.as_slice(), DECOY_404_BODY);

        let goaway = frames
            .iter()
            .find(|(t, _, s, _)| *t == 0x07 && *s == 0)
            .expect("expected GOAWAY frame");
        assert_eq!(goaway.3.len(), 8);
        assert_eq!(
            u32::from_be_bytes(goaway.3[..4].try_into().unwrap()),
            expected_stream_id
        );
        assert_eq!(u32::from_be_bytes(goaway.3[4..8].try_into().unwrap()), 0);
    }

    #[tokio::test]
    async fn ephemeral_p256_cert_and_ekm_mutual_auth_roundtrip() {
        crate::utils::init_crypto_provider();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let local_url: url::Url = format!("tls-stealth://{addr}").parse().unwrap();

        let server_url = local_url.clone();
        let server_task = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            upgrade_server(
                RuntimeTcpSocket::new(sock),
                server_url,
                "corp-stealth",
                "corp-secret",
                "",
                None,
                None,
            )
            .await
            .unwrap()
        });

        let client_sock = tokio::net::TcpStream::connect(addr).await.unwrap();
        let client_tunnel = upgrade_client(
            RuntimeTcpSocket::new(client_sock),
            local_url,
            "corp-stealth",
            "corp-secret",
            "",
        )
        .await
        .unwrap();
        let server_tunnel = server_task.await.unwrap();

        assert_eq!(
            client_tunnel.info().unwrap().tunnel_type,
            TLS_STEALTH_SCHEME
        );
        assert_eq!(
            server_tunnel.info().unwrap().tunnel_type,
            TLS_STEALTH_SCHEME
        );

        let (mut c_recv, mut c_send) = client_tunnel.split();
        let (mut s_recv, mut s_send) = server_tunnel.split();

        c_send
            .send(ZCPacket::new_with_payload(b"client-to-server-tls-stealth"))
            .await
            .unwrap();
        let from_client = s_recv.next().await.unwrap().unwrap();
        assert_eq!(from_client.payload(), b"client-to-server-tls-stealth");

        s_send
            .send(ZCPacket::new_with_payload(b"server-to-client-tls-stealth"))
            .await
            .unwrap();
        let from_server = c_recv.next().await.unwrap().unwrap();
        assert_eq!(from_server.payload(), b"server-to-client-tls-stealth");
    }

    #[tokio::test]
    async fn empty_secret_allows_matching_network_name_and_separates_names() {
        crate::utils::init_crypto_provider();
        assert_ne!(
            derive_tls_stealth_auth_key("mesh-alpha", ""),
            derive_tls_stealth_auth_key("mesh-beta", "")
        );

        let (client_sock, server_sock) = duplex_pair();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        let (client_res, server_res) = tokio::join!(
            upgrade_client(client_sock, url.clone(), "open-mesh", "", ""),
            upgrade_server(server_sock, url, "open-mesh", "", "", None, None),
        );
        let client_tunnel = client_res.unwrap();
        let server_tunnel = server_res.unwrap();

        let (mut c_recv, mut c_send) = client_tunnel.split();
        let (mut s_recv, mut s_send) = server_tunnel.split();

        c_send
            .send(ZCPacket::new_with_payload(b"empty-secret-ping"))
            .await
            .unwrap();
        assert_eq!(
            s_recv.next().await.unwrap().unwrap().payload(),
            b"empty-secret-ping"
        );

        s_send
            .send(ZCPacket::new_with_payload(b"empty-secret-pong"))
            .await
            .unwrap();
        assert_eq!(
            c_recv.next().await.unwrap().unwrap().payload(),
            b"empty-secret-pong"
        );
    }

    #[tokio::test]
    async fn wrong_network_name_or_secret_serves_alpn_consistent_404_with_zero_easytier_bytes() {
        crate::utils::init_crypto_provider();
        let server_cfg =
            build_server_tls_config(&derive_auto_sni("prod-mesh", None), None, None).unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        for (client_name, client_secret) in [
            ("wrong-mesh", "prod-secret"),
            ("prod-mesh", "wrong-secret"),
            ("prod-mesh", ""),
        ] {
            // 1. ALPN http/1.1 -> HTTP/1.1 404 decoy
            {
                let (client_sock, server_sock) = duplex_pair();
                let server_handle = tokio::spawn({
                    let server_cfg = server_cfg.clone();
                    let url = url.clone();
                    async move {
                        upgrade_server_with_config(
                            server_sock,
                            url,
                            "prod-mesh",
                            "prod-secret",
                            server_cfg,
                        )
                        .await
                    }
                });

                let tls_cfg = build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap();
                let connector = TlsConnector::from(Arc::new(tls_cfg));
                let sni = ServerName::try_from(derive_auto_sni("prod-mesh", None)).unwrap();
                let mut tls_stream = connector.connect(sni, client_sock).await.unwrap();
                let ekm = tls_stream
                    .get_ref()
                    .1
                    .export_keying_material([0u8; 32], EKM_LABEL, None)
                    .unwrap();
                let auth_key = derive_tls_stealth_auth_key(client_name, client_secret);
                let frame = encode_auth_frame(
                    &[0x11; NONCE_LEN],
                    &compute_client_mac(&auth_key, &ekm, &[0x11; NONCE_LEN]),
                );
                tls_stream.write_all(&frame).await.unwrap();
                tls_stream.flush().await.unwrap();

                let mut response = Vec::new();
                tls_stream.read_to_end(&mut response).await.unwrap();
                assert_http11_response_shape(&response, "HTTP/1.1 400 Bad Request", DECOY_400_BODY);
                assert!(server_handle.await.unwrap().is_err());
            }

            // 2. ALPN h2 with non-H2 binary auth bytes -> RFC 9113 SETTINGS + GOAWAY(0, PROTOCOL_ERROR)
            //    with ZERO HEADERS/DATA written on unopened Stream 1!
            {
                let (client_sock, server_sock) = duplex_pair();
                let server_handle = tokio::spawn({
                    let server_cfg = server_cfg.clone();
                    let url = url.clone();
                    async move {
                        upgrade_server_with_config(
                            server_sock,
                            url,
                            "prod-mesh",
                            "prod-secret",
                            server_cfg,
                        )
                        .await
                    }
                });

                let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
                let connector = TlsConnector::from(Arc::new(tls_cfg));
                let sni = ServerName::try_from(derive_auto_sni("prod-mesh", None)).unwrap();
                let mut tls_stream = connector.connect(sni, client_sock).await.unwrap();
                let ekm = tls_stream
                    .get_ref()
                    .1
                    .export_keying_material([0u8; 32], EKM_LABEL, None)
                    .unwrap();
                let auth_key = derive_tls_stealth_auth_key(client_name, client_secret);
                let frame = encode_auth_frame(
                    &[0x22; NONCE_LEN],
                    &compute_client_mac(&auth_key, &ekm, &[0x22; NONCE_LEN]),
                );
                tls_stream.write_all(&frame).await.unwrap();
                tls_stream.flush().await.unwrap();

                let mut response = Vec::new();
                tls_stream.read_to_end(&mut response).await.unwrap();
                assert_h2_goaway_without_headers(&response, false, H2_ERROR_PROTOCOL_ERROR);
                assert!(server_handle.await.unwrap().is_err());
            }

            // 3. Also confirm upgrade_client fails cleanly on mismatched secret.
            let (client_sock, server_sock) = duplex_pair();
            let (client_res, server_res) = tokio::join!(
                upgrade_client(client_sock, url.clone(), client_name, client_secret, ""),
                upgrade_server_with_config(
                    server_sock,
                    url.clone(),
                    "prod-mesh",
                    "prod-secret",
                    server_cfg.clone()
                ),
            );
            assert!(client_res.is_err());
            assert!(server_res.is_err());
        }
    }

    #[tokio::test]
    async fn active_http11_and_http2_probes_receive_valid_404_matching_negotiated_alpn() {
        crate::utils::init_crypto_provider();
        let sni_str = derive_auto_sni("probe-mesh", None);
        let server_cfg = build_server_tls_config(&sni_str, None, None).unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        // 1. Active HTTP/1.1 probe
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "probe-mesh",
                        "probe-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str.clone()).unwrap(), client_sock)
                .await
                .unwrap();
            assert_eq!(tls_stream.get_ref().1.alpn_protocol(), Some(ALPN_HTTP11));

            tls_stream
                .write_all(b"GET / HTTP/1.1\r\nHost: edge.example.com\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            tls_stream.flush().await.unwrap();

            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_http11_response_shape(&response, "HTTP/1.1 404 Not Found", DECOY_404_BODY);
            assert!(server_handle.await.unwrap().is_err());
        }

        // 1b. Non-HTTP binary garbage over HTTP/1.1 ALPN -> HTTP/1.1 400 Bad Request + Date
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "probe-mesh",
                        "probe-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str.clone()).unwrap(), client_sock)
                .await
                .unwrap();
            tls_stream
                .write_all(b"\x16\x03\x01\x00\x20binary-scanner-garbage")
                .await
                .unwrap();
            tls_stream.flush().await.unwrap();

            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_http11_response_shape(&response, "HTTP/1.1 400 Bad Request", DECOY_400_BODY);
            assert!(server_handle.await.unwrap().is_err());
        }

        // 2. Active HTTP/2 probe (preface + SETTINGS + WINDOW_UPDATE + HEADERS on stream 3)
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "probe-mesh",
                        "probe-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str.clone()).unwrap(), client_sock)
                .await
                .unwrap();
            assert_eq!(tls_stream.get_ref().1.alpn_protocol(), Some(ALPN_H2));

            let mut probe = Vec::new();
            probe.extend_from_slice(H2_CLIENT_PREFACE);
            // Client SETTINGS (empty)
            append_h2_frame(&mut probe, 0x04, 0x00, 0, &[]);
            // Client WINDOW_UPDATE (stream 0, increment 65535)
            append_h2_frame(&mut probe, 0x08, 0x00, 0, &65535u32.to_be_bytes());
            // Client HEADERS on stream 3 (`:method: GET` = 0x82, `:path: /` = 0x84, `:scheme: https` = 0x87)
            append_h2_frame(&mut probe, 0x01, 0x05, 3, &[0x82, 0x84, 0x87]);
            tls_stream.write_all(&probe).await.unwrap();
            tls_stream.flush().await.unwrap();

            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_h2_404_sequence(&response, 3, true);
            assert!(server_handle.await.unwrap().is_err());
        }

        // 2b. HTTP/2 preface + SETTINGS WITHOUT HEADERS (no stream opened) -> SETTINGS + ACK + GOAWAY(0, NO_ERROR),
        //     NEVER writing HEADERS on unopened Stream 1!
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "probe-mesh",
                        "probe-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str).unwrap(), client_sock)
                .await
                .unwrap();

            let mut preface_only = Vec::new();
            preface_only.extend_from_slice(H2_CLIENT_PREFACE);
            append_h2_frame(&mut preface_only, 0x04, 0x00, 0, &[]);
            tls_stream.write_all(&preface_only).await.unwrap();
            tls_stream.flush().await.unwrap();
            tls_stream.shutdown().await.unwrap();

            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_h2_goaway_without_headers(&response, true, H2_ERROR_NO_ERROR);
            assert!(server_handle.await.unwrap().is_err());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_or_silent_probe_past_t_idle_receives_alpn_consistent_timeout() {
        crate::utils::init_crypto_provider();

        let mut min_seen = u64::MAX;
        let mut max_seen = 0u64;
        for _ in 0..100 {
            let ms = sample_server_idle_timeout().as_millis() as u64;
            assert!(
                (TLS_STEALTH_SERVER_IDLE_MIN_MS..=TLS_STEALTH_SERVER_IDLE_MAX_MS).contains(&ms),
                "sampled T_idle {ms}ms outside [10000, 15000]"
            );
            min_seen = min_seen.min(ms);
            max_seen = max_seen.max(ms);
        }
        assert!(min_seen < max_seen, "T_idle must be jittered");

        let sni_str = derive_auto_sni("idle-mesh", None);
        let server_cfg = build_server_tls_config(&sni_str, None, None).unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        // 1. Silent/partial slowloris over http/1.1 ALPN -> HTTP/1.1 408 + close_notify
        for send_partial_magic in [false, true] {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "idle-mesh",
                        "idle-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_HTTP11.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str.clone()).unwrap(), client_sock)
                .await
                .unwrap();

            if send_partial_magic {
                // Partial magic prefix stalls before completing header -> slowloris timeout path.
                tls_stream.write_all(b"ET").await.unwrap();
                tls_stream.flush().await.unwrap();
            }

            tokio::time::advance(Duration::from_millis(9_999)).await;
            tokio::task::yield_now().await;
            assert!(
                !server_handle.is_finished(),
                "server must not drop slow probe before T_idle minimum 10_000ms"
            );

            tokio::time::advance(Duration::from_millis(5_002)).await;
            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_http11_response_shape(&response, "HTTP/1.1 408 Request Timeout", b"");
            assert!(server_handle.await.unwrap().is_err());
        }

        // 2. Silent probe over h2 ALPN -> SETTINGS + GOAWAY(0, NO_ERROR) + close_notify
        {
            let (client_sock, server_sock) = duplex_pair();
            let server_handle = tokio::spawn({
                let server_cfg = server_cfg.clone();
                let url = url.clone();
                async move {
                    upgrade_server_with_config(
                        server_sock,
                        url,
                        "idle-mesh",
                        "idle-secret",
                        server_cfg,
                    )
                    .await
                }
            });

            let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let mut tls_stream = connector
                .connect(ServerName::try_from(sni_str).unwrap(), client_sock)
                .await
                .unwrap();

            tokio::time::advance(Duration::from_millis(9_999)).await;
            tokio::task::yield_now().await;
            assert!(!server_handle.is_finished());

            tokio::time::advance(Duration::from_millis(5_002)).await;
            let mut response = Vec::new();
            tls_stream.read_to_end(&mut response).await.unwrap();
            assert_no_easytier_bytes(&response);
            let frames = parse_h2_frames(&response);
            assert_eq!(
                frames.len(),
                2,
                "expected SETTINGS + GOAWAY, got {frames:?}"
            );
            assert_eq!(frames[0].0, 0x04);
            assert_eq!(frames[1].0, 0x07);
            assert_eq!(frames[1].2, 0);
            assert_eq!(frames[1].3, [0u8; 8]);
            assert!(server_handle.await.unwrap().is_err());
        }
    }

    #[tokio::test]
    async fn pem_cert_and_key_override_and_invalid_path_failures() {
        crate::utils::init_crypto_provider();
        let certified = generate_simple_self_signed(vec!["pem.example.org".to_owned()]).unwrap();
        let expected_der = certified.cert.der().as_ref().to_vec();

        let mut cert_file = NamedTempFile::new().unwrap();
        cert_file
            .write_all(certified.cert.pem().as_bytes())
            .unwrap();
        let mut key_file = NamedTempFile::new().unwrap();
        key_file
            .write_all(certified.signing_key.serialize_pem().as_bytes())
            .unwrap();

        // Missing/partial/corrupted paths must fail cleanly.
        let missing = cert_file.path().with_file_name("missing-tls-stealth.pem");
        assert!(
            build_server_tls_config("pem.example.org", Some(&missing), Some(key_file.path()))
                .is_err()
        );
        assert!(
            build_server_tls_config("pem.example.org", Some(cert_file.path()), Some(&missing))
                .is_err()
        );
        assert!(build_server_tls_config("pem.example.org", Some(cert_file.path()), None).is_err());
        assert!(build_server_tls_config("pem.example.org", None, Some(key_file.path())).is_err());

        let mut bad_pem = NamedTempFile::new().unwrap();
        bad_pem.write_all(b"invalid pem content").unwrap();
        assert!(
            build_server_tls_config(
                "pem.example.org",
                Some(bad_pem.path()),
                Some(key_file.path())
            )
            .is_err()
        );

        // Verify valid PEM override is served verbatim on the wire and completes EKM auth.
        let (client_sock, server_sock) = duplex_pair();
        let server_cfg = build_server_tls_config(
            "ignored.example.org",
            Some(cert_file.path()),
            Some(key_file.path()),
        )
        .unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014?sni=pem.example.org"
            .parse()
            .unwrap();

        let server_handle = tokio::spawn({
            let url = url.clone();
            async move {
                upgrade_server_with_config(server_sock, url, "pem-mesh", "pem-secret", server_cfg)
                    .await
                    .unwrap()
            }
        });

        let tls_cfg = build_tls13_client_config(vec![ALPN_H2.to_vec()]).unwrap();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let mut tls_stream = connector
            .connect(
                ServerName::try_from("pem.example.org").unwrap(),
                client_sock,
            )
            .await
            .unwrap();
        let peer_certs = tls_stream.get_ref().1.peer_certificates().unwrap();
        assert_eq!(peer_certs[0].as_ref(), expected_der.as_slice());

        // Complete EKM auth over that verified PEM TLS session.
        let ekm = tls_stream
            .get_ref()
            .1
            .export_keying_material([0u8; 32], EKM_LABEL, None)
            .unwrap();
        let auth_key = derive_tls_stealth_auth_key("pem-mesh", "pem-secret");
        let client_nonce = [0x44u8; NONCE_LEN];
        let frame = encode_auth_frame(
            &client_nonce,
            &compute_client_mac(&auth_key, &ekm, &client_nonce),
        );
        tls_stream.write_all(&frame).await.unwrap();
        tls_stream.flush().await.unwrap();

        let mut reply_hdr = [0u8; FIXED_AUTH_HEADER_LEN];
        tls_stream.read_exact(&mut reply_hdr).await.unwrap();
        assert_eq!(&reply_hdr[..4], AUTH_MAGIC);
        let server_nonce: &[u8; NONCE_LEN] = reply_hdr[4..20].try_into().unwrap();
        assert!(verify_server_mac(
            &auth_key,
            &ekm,
            &client_nonce,
            server_nonce,
            &reply_hdr[20..52]
        ));
        let pad_len = u16::from_be_bytes([reply_hdr[52], reply_hdr[53]]) as usize;
        if pad_len > 0 {
            let mut pad = vec![0u8; pad_len];
            tls_stream.read_exact(&mut pad).await.unwrap();
        }
        assert!(server_handle.await.is_ok());
    }

    #[tokio::test]
    async fn sni_precedence_and_alpn_query_validation() {
        crate::utils::init_crypto_provider();
        let auto_sni = derive_auto_sni("corp-mesh", None);

        // 1. SNI precedence: ?sni= > --stealth-sni > URL domain > derive_auto_sni
        let cases = [
            (
                "tls-stealth://198.51.100.10:11014?sni=query.example.org",
                "flag.example.net",
                "query.example.org",
            ),
            (
                "tls-stealth://edge.example.com:11014?sni=query.example.org",
                "flag.example.net",
                "query.example.org",
            ),
            (
                "tls-stealth://edge.example.com:11014",
                "flag.example.net",
                "flag.example.net",
            ),
            (
                "tls-stealth://edge.example.com:11014",
                "",
                "edge.example.com",
            ),
            ("tls-stealth://198.51.100.10:11014", "", auto_sni.as_str()),
            ("tls-stealth://localhost:11014", "", auto_sni.as_str()),
            ("tls-stealth://nas.local:11014", "", auto_sni.as_str()),
        ];
        for (raw_url, flag_sni, expected_sni) in cases {
            let url: url::Url = raw_url.parse().unwrap();
            assert_eq!(
                resolve_client_sni(&url, flag_sni, "corp-mesh"),
                expected_sni,
                "url={raw_url}"
            );
        }

        // Verify ClientHello SNI observed on the wire matches resolved precedence.
        let server_cfg = build_server_tls_config(&auto_sni, None, None).unwrap();
        let acceptor = TlsAcceptor::from(server_cfg);
        let (client_sock, server_sock) = duplex_pair();
        let url: url::Url = "tls-stealth://edge.example.com:11014?sni=wire.example.org"
            .parse()
            .unwrap();
        let server_task = tokio::spawn(async move {
            let tls_stream = acceptor.accept(server_sock).await.unwrap();
            tls_stream.get_ref().1.server_name().map(str::to_owned)
        });
        let _ = upgrade_client(client_sock, url, "corp-mesh", "secret", "flag.example.net").await;
        assert_eq!(
            server_task.await.unwrap().as_deref(),
            Some("wire.example.org")
        );

        // 2. ?alpn= validation
        assert_eq!(
            parse_client_alpn(&"tls-stealth://127.0.0.1:11014".parse().unwrap()).unwrap(),
            vec![ALPN_H2.to_vec(), ALPN_HTTP11.to_vec()]
        );
        assert_eq!(
            parse_client_alpn(&"tls-stealth://127.0.0.1:11014?alpn=h2".parse().unwrap()).unwrap(),
            vec![ALPN_H2.to_vec()]
        );
        assert_eq!(
            parse_client_alpn(
                &"tls-stealth://127.0.0.1:11014?alpn=http1.1"
                    .parse()
                    .unwrap()
            )
            .unwrap(),
            vec![ALPN_HTTP11.to_vec()]
        );
        assert_eq!(
            parse_client_alpn(
                &"tls-stealth://127.0.0.1:11014?alpn=http/1.1"
                    .parse()
                    .unwrap()
            )
            .unwrap(),
            vec![ALPN_HTTP11.to_vec()]
        );
        assert!(
            parse_client_alpn(&"tls-stealth://127.0.0.1:11014?alpn=h3".parse().unwrap()).is_err()
        );

        let (bad_client_sock, _bad_server_sock) = duplex_pair();
        assert!(
            upgrade_client(
                bad_client_sock,
                "tls-stealth://127.0.0.1:11014?alpn=invalid"
                    .parse()
                    .unwrap(),
                "corp-mesh",
                "secret",
                "",
            )
            .await
            .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pre_tls_empty_tcp_connection_times_out_in_3s_without_waiting_t_idle() {
        crate::utils::init_crypto_provider();
        let sni_str = derive_auto_sni("pretls-mesh", None);
        let server_cfg = build_server_tls_config(&sni_str, None, None).unwrap();
        let url: url::Url = "tls-stealth://127.0.0.1:11014".parse().unwrap();

        let (_raw_idle_client, server_sock) = duplex_pair();
        let server_handle = tokio::spawn(async move {
            upgrade_server_with_config(server_sock, url, "pretls-mesh", "pretls-secret", server_cfg)
                .await
        });
        // Poll the spawned upgrade task once at t = 0 so its 3s pre-TLS timer is armed before advancing clock.
        tokio::task::yield_now().await;

        tokio::time::advance(Duration::from_millis(2_950)).await;
        tokio::task::yield_now().await;
        assert!(!server_handle.is_finished());

        tokio::time::advance(Duration::from_millis(100)).await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            server_handle.is_finished(),
            "empty pre-TLS socket must finish by 3.05s rather than holding slot for 10..15s"
        );
        assert!(
            server_handle.await.unwrap().is_err(),
            "empty pre-TLS socket must time out promptly at 3s rather than holding slot for 10..15s"
        );
    }

    #[test]
    fn admission_supervisor_enforces_256_cap_per_ip_8_cap_and_192_watermark_fifo_eviction() {
        let sup = TlsStealthAdmissionSupervisor::default();

        // 1. Single /32 IPv4 or /64 IPv6 never holds > 8 concurrent slots; 9th evicts oldest from same bucket.
        let ip_a: IpAddr = "198.51.100.10".parse().unwrap();
        let mut guards_a = Vec::new();
        for _ in 0..12 {
            guards_a.push(sup.admit(ip_a).unwrap());
        }
        assert_eq!(sup.per_ip_preauth_count(ip_a), 8);
        assert!(guards_a[0].cancel_token().is_cancelled());
        assert!(guards_a[3].cancel_token().is_cancelled());
        assert!(!guards_a[4].cancel_token().is_cancelled());
        drop(guards_a);
        assert_eq!(sup.active_preauth_count(), 0);

        // Verify /64 IPv6 bucket sharing (`2001:db8:abcd:1234::1` and `2001:db8:abcd:1234::ffff`).
        let mut guards_v6 = Vec::new();
        for host in 1..=10u16 {
            let v6: IpAddr = format!("2001:db8:abcd:1234::{host:x}").parse().unwrap();
            guards_v6.push(sup.admit(v6).unwrap());
        }
        assert_eq!(
            sup.per_ip_preauth_count("2001:db8:abcd:1234::9999".parse().unwrap()),
            8
        );
        drop(guards_v6);
        assert_eq!(sup.active_preauth_count(), 0);

        // 2. Global watermark (192) FIFO-evicts the oldest post-TLS silent waiter.
        let mut post_tls_guards = Vec::new();
        for idx in 0..192u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::new(
                198,
                18,
                ((idx / 250) & 0xff) as u8,
                ((idx % 250) + 1) as u8,
            ));
            let g = sup.admit(ip).unwrap();
            assert!(g.enter_post_tls_silent());
            post_tls_guards.push(g);
        }
        assert_eq!(sup.active_preauth_count(), 192);
        assert!(!post_tls_guards[0].cancel_token().is_cancelled());

        let newcomer = sup.admit("203.0.113.200".parse().unwrap()).unwrap();
        assert!(
            post_tls_guards[0].cancel_token().is_cancelled(),
            "oldest post-TLS silent waiter must be FIFO-evicted once watermark 192 is reached"
        );
        assert!(!post_tls_guards[1].cancel_token().is_cancelled());
        assert_eq!(sup.active_preauth_count(), 192);
        drop(newcomer);
        drop(post_tls_guards);
        assert_eq!(sup.active_preauth_count(), 0);

        // 3. Hard cap 256 rejects socket #257 immediately when all 256 slots are active PreTls from distinct IPs.
        let mut pre_tls_256 = Vec::with_capacity(256);
        for idx in 0..256u32 {
            let ip = IpAddr::V4(std::net::Ipv4Addr::new(
                198,
                19,
                ((idx / 250) & 0xff) as u8,
                ((idx % 250) + 1) as u8,
            ));
            pre_tls_256.push(sup.admit(ip).unwrap());
        }
        assert_eq!(sup.active_preauth_count(), 256);
        assert!(
            sup.admit("203.0.113.250".parse().unwrap()).is_none(),
            "257th pre-TLS connection must be rejected immediately without blocking"
        );
    }

    #[tokio::test]
    async fn tls_stealth_split_writer_flushes_multi_record_batches_via_vectored_io() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct SpyWriteHalf {
            inner: tokio::io::WriteHalf<DuplexStream>,
            vectored_calls: Arc<AtomicUsize>,
            multi_slice_calls: Arc<AtomicUsize>,
            max_slices_seen: Arc<AtomicUsize>,
            blocked: Arc<AtomicBool>,
        }

        impl AsyncWrite for SpyWriteHalf {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.blocked.load(Ordering::Acquire) {
                    return Poll::Pending;
                }
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }

            fn poll_write_vectored(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bufs: &[io::IoSlice<'_>],
            ) -> Poll<io::Result<usize>> {
                if self.blocked.load(Ordering::Acquire) {
                    return Poll::Pending;
                }
                self.vectored_calls.fetch_add(1, Ordering::Relaxed);
                if bufs.len() >= 2 {
                    self.multi_slice_calls.fetch_add(1, Ordering::Relaxed);
                }
                self.max_slices_seen
                    .fetch_max(bufs.len(), Ordering::Relaxed);
                // Drain all slices into underlying DuplexStream so one vectored call writes multiple records.
                let total: usize = bufs.iter().map(|s| s.len()).sum();
                let mut combined = Vec::with_capacity(total);
                for s in bufs {
                    combined.extend_from_slice(s);
                }
                Pin::new(&mut self.inner).poll_write(cx, &combined)
            }

            fn is_write_vectored(&self) -> bool {
                true
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        struct VectoredSpySocket {
            inner: DuplexStream,
            local: SocketAddr,
            peer: SocketAddr,
            vectored_calls: Arc<AtomicUsize>,
            multi_slice_calls: Arc<AtomicUsize>,
            max_slices_seen: Arc<AtomicUsize>,
            blocked: Arc<AtomicBool>,
        }

        impl AsyncRead for VectoredSpySocket {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }

        impl AsyncWrite for VectoredSpySocket {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        impl VirtualTcpSocket for VectoredSpySocket {
            fn into_split(self) -> VirtualTcpSplit {
                let (r, w) = tokio::io::split(self.inner);
                (
                    Box::new(r),
                    Box::new(SpyWriteHalf {
                        inner: w,
                        vectored_calls: self.vectored_calls,
                        multi_slice_calls: self.multi_slice_calls,
                        max_slices_seen: self.max_slices_seen,
                        blocked: self.blocked,
                    }),
                )
            }

            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.local)
            }

            fn peer_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.peer)
            }
        }

        crate::utils::init_crypto_provider();
        let (a, b) = duplex(256 * 1024);
        let client_addr: SocketAddr = "127.0.0.1:41010".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:11014".parse().unwrap();
        let vectored_calls = Arc::new(AtomicUsize::new(0));
        let multi_slice_calls = Arc::new(AtomicUsize::new(0));
        let max_slices_seen = Arc::new(AtomicUsize::new(0));
        let blocked = Arc::new(AtomicBool::new(false));

        let client_sock = VectoredSpySocket {
            inner: a,
            local: client_addr,
            peer: server_addr,
            vectored_calls: vectored_calls.clone(),
            multi_slice_calls: multi_slice_calls.clone(),
            max_slices_seen: max_slices_seen.clone(),
            blocked: blocked.clone(),
        };
        let server_sock = DuplexVirtualTcpSocket {
            inner: b,
            local: server_addr,
            peer: client_addr,
        };

        let sni = derive_auto_sni("vectored-mesh", None);
        let server_cfg = build_server_tls_config(&sni, None, None).unwrap();
        let client_cfg = build_client_tls_config().unwrap();
        let acceptor = TlsAcceptor::from(server_cfg);
        let connector = TlsConnector::from(client_cfg);

        let (c_tls, s_tls) = tokio::join!(
            connector.connect(ServerName::try_from(sni).unwrap(), client_sock),
            acceptor.accept(server_sock),
        );
        let c_stream = TlsStealthStream::new(c_tls.unwrap(), client_addr, server_addr);
        let s_stream = TlsStealthStream::new(s_tls.unwrap(), server_addr, client_addr);

        let (_c_read, mut c_write, _) = c_stream.into_split_with_notifier();
        let (mut s_read, _s_write, _) = s_stream.into_split_with_notifier();
        assert!(c_write.is_write_vectored());

        // 1. Enqueue 4 x 4 KiB distinct TLS records while underlying socket is backpressured
        //    (4 * 4_118 = 16_472 B <= MAX_PENDING_TLS_WRITE_BYTES), then unblock and flush all
        //    4 TLS records in a single multi-slice poll_write_vectored call.
        blocked.store(true, Ordering::Release);
        let rec_a = vec![0xa1u8; 4_096];
        let rec_b = vec![0xb2u8; 4_096];
        let rec_c = vec![0xc3u8; 4_096];
        let rec_d = vec![0xd4u8; 4_096];
        for rec in [&rec_a, &rec_b, &rec_c, &rec_d] {
            let n = c_write.write(rec).await.unwrap();
            assert_eq!(n, 4_096);
        }
        assert_eq!(c_write.chunk_lens.len(), 4);
        assert!(c_write.pending_buf.len() <= MAX_PENDING_TLS_WRITE_BYTES);
        blocked.store(false, Ordering::Release);
        c_write.flush().await.unwrap();

        assert!(vectored_calls.load(Ordering::Relaxed) >= 1);
        assert!(
            multi_slice_calls.load(Ordering::Relaxed) >= 1,
            "multi-record flush must issue multi-slice poll_write_vectored"
        );
        assert!(
            max_slices_seen.load(Ordering::Relaxed) >= 4,
            "expected >= 4 encrypted TLS record IoSlices in a single vectored write, got {}",
            max_slices_seen.load(Ordering::Relaxed)
        );

        let mut first_16k = vec![0u8; 16_384];
        s_read.read_exact(&mut first_16k).await.unwrap();
        assert_eq!(&first_16k[0..4_096], rec_a.as_slice());
        assert_eq!(&first_16k[4_096..8_192], rec_b.as_slice());
        assert_eq!(&first_16k[8_192..12_288], rec_c.as_slice());
        assert_eq!(&first_16k[12_288..16_384], rec_d.as_slice());

        // 2. A 64 KiB vectored write enforces the 16 KiB per-call plaintext admission cap via
        //    partial writes while still roundtripping all 65,536 bytes cleanly.
        let chunk_a = vec![0x11u8; 16_384];
        let chunk_b = vec![0x22u8; 16_384];
        let chunk_c = vec![0x33u8; 16_384];
        let chunk_d = vec![0x44u8; 16_384];
        let slices = [
            io::IoSlice::new(&chunk_a),
            io::IoSlice::new(&chunk_b),
            io::IoSlice::new(&chunk_c),
            io::IoSlice::new(&chunk_d),
        ];
        let first_written = c_write.write_vectored(&slices).await.unwrap();
        assert_eq!(first_written, MAX_PENDING_TLS_PLAINTEXT_BYTES);
        c_write.write_all(&chunk_b).await.unwrap();
        c_write.write_all(&chunk_c).await.unwrap();
        c_write.write_all(&chunk_d).await.unwrap();
        c_write.flush().await.unwrap();

        let mut received = vec![0u8; 65_536];
        s_read.read_exact(&mut received).await.unwrap();
        assert_eq!(&received[0..16_384], chunk_a.as_slice());
        assert_eq!(&received[16_384..32_768], chunk_b.as_slice());
        assert_eq!(&received[32_768..49_152], chunk_c.as_slice());
        assert_eq!(&received[49_152..65_536], chunk_d.as_slice());
    }

    #[tokio::test]
    async fn tls_stealth_blocked_underlying_writer_caps_retained_ciphertext_at_16k() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct BlockedWriteHalf {
            inner: tokio::io::WriteHalf<DuplexStream>,
            blocked: Arc<AtomicBool>,
        }

        impl AsyncWrite for BlockedWriteHalf {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                if self.blocked.load(Ordering::Acquire) {
                    return Poll::Pending;
                }
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }

            fn poll_write_vectored(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bufs: &[io::IoSlice<'_>],
            ) -> Poll<io::Result<usize>> {
                if self.blocked.load(Ordering::Acquire) {
                    return Poll::Pending;
                }
                let total: usize = bufs.iter().map(|s| s.len()).sum();
                let mut combined = Vec::with_capacity(total);
                for s in bufs {
                    combined.extend_from_slice(s);
                }
                Pin::new(&mut self.inner).poll_write(cx, &combined)
            }

            fn is_write_vectored(&self) -> bool {
                true
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        struct BlockedSpySocket {
            inner: DuplexStream,
            local: SocketAddr,
            peer: SocketAddr,
            blocked: Arc<AtomicBool>,
        }

        impl AsyncRead for BlockedSpySocket {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }

        impl AsyncWrite for BlockedSpySocket {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.inner).poll_write(cx, buf)
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        impl VirtualTcpSocket for BlockedSpySocket {
            fn into_split(self) -> VirtualTcpSplit {
                let (r, w) = tokio::io::split(self.inner);
                (
                    Box::new(r),
                    Box::new(BlockedWriteHalf {
                        inner: w,
                        blocked: self.blocked,
                    }),
                )
            }

            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.local)
            }

            fn peer_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.peer)
            }
        }

        crate::utils::init_crypto_provider();
        let waker = futures::task::noop_waker_ref();
        let mut cx = Context::from_waker(waker);

        // Verify BOTH initial 64 KiB vectored write and initial 64 KiB scalar write when the
        // underlying socket is already backpressured before pending_buf has any bytes.
        for use_vectored in [true, false] {
            let (a, b) = duplex(256 * 1024);
            let client_addr: SocketAddr = "127.0.0.1:41015".parse().unwrap();
            let server_addr: SocketAddr = "127.0.0.1:11014".parse().unwrap();
            let blocked = Arc::new(AtomicBool::new(false));

            let client_sock = BlockedSpySocket {
                inner: a,
                local: client_addr,
                peer: server_addr,
                blocked: blocked.clone(),
            };
            let server_sock = DuplexVirtualTcpSocket {
                inner: b,
                local: server_addr,
                peer: client_addr,
            };

            let sni = derive_auto_sni("blocked-cap-mesh", None);
            let server_cfg = build_server_tls_config(&sni, None, None).unwrap();
            let client_cfg = build_client_tls_config().unwrap();
            let (c_tls, s_tls) = tokio::join!(
                TlsConnector::from(client_cfg)
                    .connect(ServerName::try_from(sni).unwrap(), client_sock),
                TlsAcceptor::from(server_cfg).accept(server_sock),
            );
            let (_c_read, mut c_write, _) =
                TlsStealthStream::new(c_tls.unwrap(), client_addr, server_addr)
                    .into_split_with_notifier();
            let (mut s_read, _s_write, _) =
                TlsStealthStream::new(s_tls.unwrap(), server_addr, client_addr)
                    .into_split_with_notifier();
            assert!(c_write.pending_buf.is_empty());

            // Block underlying writer BEFORE the very first write (pending_buf is empty!).
            blocked.store(true, Ordering::Release);
            let batch_a = vec![0x51u8; 16_384];
            let batch_b = vec![0x52u8; 16_384];
            let batch_c = vec![0x53u8; 16_384];
            let batch_d = vec![0x54u8; 16_384];
            let mut total_accepted = 0usize;

            let first_poll = if use_vectored {
                let slices = [
                    io::IoSlice::new(&batch_a),
                    io::IoSlice::new(&batch_b),
                    io::IoSlice::new(&batch_c),
                    io::IoSlice::new(&batch_d),
                ];
                Pin::new(&mut c_write).poll_write_vectored(&mut cx, &slices)
            } else {
                let mut combined = Vec::with_capacity(65_536);
                combined.extend_from_slice(&batch_a);
                combined.extend_from_slice(&batch_b);
                combined.extend_from_slice(&batch_c);
                combined.extend_from_slice(&batch_d);
                Pin::new(&mut c_write).poll_write(&mut cx, &combined)
            };
            let Poll::Ready(Ok(first_n)) = first_poll else {
                panic!("initial write on empty pending_buf must accept bounded prefix");
            };
            assert_eq!(first_n, MAX_PENDING_TLS_PLAINTEXT_BYTES);
            total_accepted += first_n;
            assert!(
                c_write.pending_buf.len() <= MAX_PENDING_TLS_WRITE_BYTES,
                "initial write exceeded MAX_PENDING_TLS_WRITE_BYTES: {} > {}",
                c_write.pending_buf.len(),
                MAX_PENDING_TLS_WRITE_BYTES
            );

            // Repeated writes while blocked must top out strictly <= MAX_PENDING_TLS_WRITE_BYTES
            // and return Poll::Pending once the ciphertext budget is full.
            let mut saw_pending = false;
            for _ in 0..8 {
                let p = if use_vectored {
                    let slices = [io::IoSlice::new(&batch_b), io::IoSlice::new(&batch_c)];
                    Pin::new(&mut c_write).poll_write_vectored(&mut cx, &slices)
                } else {
                    Pin::new(&mut c_write).poll_write(&mut cx, &batch_b)
                };
                assert!(
                    c_write.pending_buf.len() <= MAX_PENDING_TLS_WRITE_BYTES,
                    "retained ciphertext exceeded cap: {} > {}",
                    c_write.pending_buf.len(),
                    MAX_PENDING_TLS_WRITE_BYTES
                );
                match p {
                    Poll::Ready(Ok(n)) => total_accepted += n,
                    Poll::Pending => {
                        saw_pending = true;
                        break;
                    }
                    other => panic!("unexpected poll result while blocked: {other:?}"),
                }
            }
            assert!(
                saw_pending,
                "blocked writer must return Poll::Pending once retained ciphertext reaches cap"
            );

            // Queue a post-handshake TLS 1.3 control record (KeyUpdate) while the writer is
            // blocked at cap: draining control traffic must NOT exceed MAX_PENDING_TLS_WRITE_BYTES.
            c_write
                .shared
                .conn
                .lock()
                .refresh_traffic_keys()
                .expect("TLS 1.3 connection supports refresh_traffic_keys");
            let flush_poll = Pin::new(&mut c_write).poll_flush(&mut cx);
            assert!(
                flush_poll.is_pending(),
                "blocked writer poll_flush with queued KeyUpdate must return Poll::Pending"
            );
            assert!(
                c_write.pending_buf.len() <= MAX_PENDING_TLS_WRITE_BYTES,
                "KeyUpdate control drain exceeded ciphertext cap: {} > {}",
                c_write.pending_buf.len(),
                MAX_PENDING_TLS_WRITE_BYTES
            );

            // Polling shutdown while blocked at cap must defer/bound close_notify so
            // pending_buf never exceeds MAX_PENDING_TLS_WRITE_BYTES.
            let shutdown_poll = Pin::new(&mut c_write).poll_shutdown(&mut cx);
            assert!(
                shutdown_poll.is_pending(),
                "blocked writer poll_shutdown must return Poll::Pending"
            );
            assert!(
                c_write.pending_buf.len() <= MAX_PENDING_TLS_WRITE_BYTES,
                "poll_shutdown exceeded ciphertext cap: {} > {}",
                c_write.pending_buf.len(),
                MAX_PENDING_TLS_WRITE_BYTES
            );

            // Unblock and confirm every accepted byte + KeyUpdate + close_notify flush cleanly
            // without corruption or truncation.
            blocked.store(false, Ordering::Release);
            let s_read_task = tokio::spawn(async move {
                let mut received = Vec::new();
                s_read.read_to_end(&mut received).await.unwrap();
                received
            });
            c_write.shutdown().await.unwrap();
            let received = tokio::time::timeout(Duration::from_secs(5), s_read_task)
                .await
                .expect("server read_to_end must complete cleanly after unblocked shutdown")
                .unwrap();
            assert_eq!(received.len(), total_accepted);
            assert_eq!(&received[..16_384], batch_a.as_slice());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tls_stealth_split_full_duplex_multi_mib_concurrent_transfer_zero_corruption() {
        crate::utils::init_crypto_provider();
        // Use a tight 8 KiB underlying duplex pipe in each direction to heavily exercise
        // concurrent Poll::Pending backpressure on both TlsStealthReader and TlsStealthWriter!
        let (a, b) = duplex(8 * 1024);
        let client_addr: SocketAddr = "127.0.0.1:41011".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:11014".parse().unwrap();
        let client_sock = DuplexVirtualTcpSocket {
            inner: a,
            local: client_addr,
            peer: server_addr,
        };
        let server_sock = DuplexVirtualTcpSocket {
            inner: b,
            local: server_addr,
            peer: client_addr,
        };

        let sni = derive_auto_sni("duplex-mib-mesh", None);
        let server_cfg = build_server_tls_config(&sni, None, None).unwrap();
        let client_cfg = build_client_tls_config().unwrap();
        let (c_tls, s_tls) = tokio::join!(
            TlsConnector::from(client_cfg).connect(ServerName::try_from(sni).unwrap(), client_sock),
            TlsAcceptor::from(server_cfg).accept(server_sock),
        );

        let (mut c_read, mut c_write) =
            TlsStealthStream::new(c_tls.unwrap(), client_addr, server_addr).into_split();
        let (mut s_read, mut s_write) =
            TlsStealthStream::new(s_tls.unwrap(), server_addr, client_addr).into_split();

        const TOTAL_BYTES: usize = 3 * 1024 * 1024; // 3 MiB in each direction concurrently (6 MiB total)
        let c2s_payload: Arc<Vec<u8>> = Arc::new(
            (0..TOTAL_BYTES)
                .map(|i| ((i * 73 + 19) & 0xff) as u8)
                .collect(),
        );
        let s2c_payload: Arc<Vec<u8>> = Arc::new(
            (0..TOTAL_BYTES)
                .map(|i| ((i * 131 + 7) & 0xff) as u8)
                .collect(),
        );

        let c_tx_data = c2s_payload.clone();
        let c_tx = tokio::spawn(async move {
            for chunk in c_tx_data.chunks(24 * 1024) {
                c_write.write_all(chunk).await.unwrap();
            }
            c_write.flush().await.unwrap();
            c_write.shutdown().await.unwrap();
        });

        let s_tx_data = s2c_payload.clone();
        let s_tx = tokio::spawn(async move {
            for chunk in s_tx_data.chunks(20 * 1024) {
                s_write.write_all(chunk).await.unwrap();
            }
            s_write.flush().await.unwrap();
            s_write.shutdown().await.unwrap();
        });

        let s_rx = tokio::spawn(async move {
            let mut out = Vec::with_capacity(TOTAL_BYTES);
            s_read.read_to_end(&mut out).await.unwrap();
            out
        });

        let c_rx = tokio::spawn(async move {
            let mut out = Vec::with_capacity(TOTAL_BYTES);
            c_read.read_to_end(&mut out).await.unwrap();
            out
        });

        let (r1, r2, s_got, c_got) = tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(c_tx, s_tx, s_rx, c_rx)
        })
        .await
        .expect("full-duplex multi-MiB transfer must not deadlock");
        r1.unwrap();
        r2.unwrap();
        assert_eq!(s_got.unwrap(), *c2s_payload);
        assert_eq!(c_got.unwrap(), *s2c_payload);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tls_stealth_idle_tx_key_update_flushes_via_control_flush_notifier() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use easytier_core::tunnel::{
            framed::{TcpZCPacketToBytes, ZCPacketToBytes as _},
            mpsc::MpscTunnel,
        };
        use futures::StreamExt as _;

        struct CountingWriteHalf {
            inner: tokio::io::WriteHalf<DuplexStream>,
            bytes_written: Arc<AtomicUsize>,
        }

        impl AsyncWrite for CountingWriteHalf {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                match Pin::new(&mut self.inner).poll_write(cx, buf) {
                    Poll::Ready(Ok(n)) => {
                        self.bytes_written.fetch_add(n, Ordering::Relaxed);
                        Poll::Ready(Ok(n))
                    }
                    other => other,
                }
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        struct CountingSocket {
            inner: DuplexStream,
            local: SocketAddr,
            peer: SocketAddr,
            bytes_written: Arc<AtomicUsize>,
        }

        impl AsyncRead for CountingSocket {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_read(cx, buf)
            }
        }

        impl AsyncWrite for CountingSocket {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                match Pin::new(&mut self.inner).poll_write(cx, buf) {
                    Poll::Ready(Ok(n)) => {
                        self.bytes_written.fetch_add(n, Ordering::Relaxed);
                        Poll::Ready(Ok(n))
                    }
                    other => other,
                }
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.inner).poll_shutdown(cx)
            }
        }

        impl VirtualTcpSocket for CountingSocket {
            fn into_split(self) -> VirtualTcpSplit {
                let (r, w) = tokio::io::split(self.inner);
                (
                    Box::new(r),
                    Box::new(CountingWriteHalf {
                        inner: w,
                        bytes_written: self.bytes_written,
                    }),
                )
            }

            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.local)
            }

            fn peer_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.peer)
            }
        }

        crate::utils::init_crypto_provider();
        let (a, b) = duplex(64 * 1024);
        let client_addr: SocketAddr = "127.0.0.1:41020".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:11014".parse().unwrap();
        let server_bytes_written = Arc::new(AtomicUsize::new(0));

        let client_sock = DuplexVirtualTcpSocket {
            inner: a,
            local: client_addr,
            peer: server_addr,
        };
        let server_sock = CountingSocket {
            inner: b,
            local: server_addr,
            peer: client_addr,
            bytes_written: server_bytes_written.clone(),
        };

        let sni = derive_auto_sni("idle-key-update-mesh", None);
        let server_cfg = build_server_tls_config(&sni, None, None).unwrap();
        let client_cfg = build_client_tls_config().unwrap();
        let (c_tls_res, s_tls_res) = tokio::join!(
            TlsConnector::from(client_cfg).connect(ServerName::try_from(sni).unwrap(), client_sock),
            TlsAcceptor::from(server_cfg).accept(server_sock),
        );
        let mut c_tls = c_tls_res.unwrap();
        let server_info = TunnelInfo {
            tunnel_type: TLS_STEALTH_SCHEME.to_owned(),
            local_addr: None,
            remote_addr: None,
            resolved_remote_addr: None,
        };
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
        }

        let server_tunnel = wrap_tls_stealth_tunnel(
            TlsStealthStream::new(s_tls_res.unwrap(), server_addr, client_addr),
            server_info,
        );
        assert!(server_tunnel.control_flush_notifier().is_some());

        let mut mpsc = MpscTunnel::new(BoxedTunnel(server_tunnel), Some(Duration::from_secs(5)));
        let mut server_rx = mpsc.get_stream();
        let _server_tx_kept_idle = mpsc.get_sink();

        let pkt = ZCPacket::new_with_payload(b"trigger-tls-control-read");
        let frame = TcpZCPacketToBytes.zcpacket_into_bytes(pkt).unwrap();
        c_tls.write_all(&frame).await.unwrap();
        c_tls.flush().await.unwrap();

        let got = tokio::time::timeout(Duration::from_secs(2), server_rx.next())
            .await
            .expect("server must receive initial packet")
            .unwrap()
            .unwrap();
        assert_eq!(got.payload(), b"trigger-tls-control-read");

        let bytes_before_alert = server_bytes_written.load(Ordering::Relaxed);

        // Inject a malformed TLS ciphertext record directly onto the underlying duplex socket
        // while server MpscTunnel TX is completely idle. rustls ServerConnection queues a fatal
        // bad_record_mac alert (`wants_write() == true`), TlsStealthReader signals
        // control_flush_notifier, and MpscTunnel must flush the encrypted alert onto the wire.
        c_tls
            .get_mut()
            .0
            .write_all(b"\x17\x03\x03\x00\x05bad!!")
            .await
            .unwrap();
        c_tls.get_mut().0.flush().await.unwrap();

        let err_res = tokio::time::timeout(Duration::from_secs(2), server_rx.next())
            .await
            .expect("server reader must observe bad_record_mac error");
        assert!(matches!(err_res, Some(Err(_))));

        // MpscTunnel must wake via control_flush_notifier and flush the TLS alert response
        // even though _server_tx_kept_idle never sends any EasyTier packet!
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server_bytes_written.load(Ordering::Relaxed) > bytes_before_alert {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect(
            "MpscTunnel must flush TLS alert ciphertext via control_flush_notifier while TX is idle",
        );
        drop(mpsc);
    }
}
