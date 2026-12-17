use std::{
    any::Any,
    collections::VecDeque,
    io::IoSlice,
    pin::Pin,
    task::{Poll, ready},
};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures::{Sink, Stream};
use pin_project_lite::pin_project;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_util::io::poll_write_buf;
use zerocopy::FromBytes as _;

use crate::{
    packet::{
        PEER_MANAGER_HEADER_SIZE, TCP_TUNNEL_HEADER_SIZE, TCPTunnelHeader, ZCPacket, ZCPacketType,
    },
    tunnel::{SinkError, SinkItem, StreamItem, TunnelError},
};

pub const TCP_MTU_BYTES: usize = 2000;
pub const TCP_MAX_PACKET_SIZE: usize = 65_536;

pub fn reserve_buf(buf: &mut BytesMut, min_size: usize, max_size: usize) {
    if buf.capacity() < min_size {
        buf.reserve(max_size);
    }
}

pin_project! {
    pub struct FramedReader<R> {
        #[pin]
        reader: R,
        buf: BytesMut,
        max_packet_size: usize,
        _associate_data: Option<Box<dyn Any + Send + 'static>>,
        error: Option<TunnelError>,
    }
}

impl<R> FramedReader<R> {
    pub fn new(reader: R, max_packet_size: usize) -> Self {
        Self::new_with_associate_data(reader, max_packet_size, None)
    }

    pub fn new_with_associate_data(
        reader: R,
        max_packet_size: usize,
        associate_data: Option<Box<dyn Any + Send + 'static>>,
    ) -> Self {
        Self {
            reader,
            buf: BytesMut::with_capacity(max_packet_size.min(8192)),
            max_packet_size,
            _associate_data: associate_data,
            error: None,
        }
    }

    pub fn extract_one_packet(
        buf: &mut BytesMut,
        max_packet_size: usize,
    ) -> Option<Result<ZCPacket, TunnelError>> {
        if buf.len() < TCP_TUNNEL_HEADER_SIZE {
            return None;
        }

        let header = TCPTunnelHeader::ref_from_prefix(&buf[..]).unwrap();
        let body_len = header.len.get() as usize;
        if body_len > max_packet_size {
            return Some(Err(TunnelError::InvalidPacket("body too long".to_owned())));
        }

        if body_len < PEER_MANAGER_HEADER_SIZE {
            return Some(Err(TunnelError::InvalidPacket("body too short".to_owned())));
        }

        if buf.len() < TCP_TUNNEL_HEADER_SIZE + body_len {
            return None;
        }

        let packet_buf = buf.split_to(TCP_TUNNEL_HEADER_SIZE + body_len);
        Some(Ok(ZCPacket::new_from_buf(packet_buf, ZCPacketType::TCP)))
    }
}

impl<R> Stream for FramedReader<R>
where
    R: AsyncRead + Send + 'static + Unpin,
{
    type Item = StreamItem;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        loop {
            if let Some(error) = this.error.as_ref() {
                tracing::warn!("poll_next on a failed FramedReader, {:?}", error);
                return Poll::Ready(None);
            }

            if let Some(packet) = Self::extract_one_packet(this.buf, *this.max_packet_size) {
                if let Err(TunnelError::InvalidPacket(msg)) = packet.as_ref() {
                    this.error.replace(TunnelError::InvalidPacket(msg.clone()));
                }
                return Poll::Ready(Some(packet));
            }

            #[cfg(not(any(target_arch = "wasm32", target_pointer_width = "32")))]
            const BASE_SPARE_LIMIT: usize = 32 * 1024;
            #[cfg(any(target_arch = "wasm32", target_pointer_width = "32"))]
            const BASE_SPARE_LIMIT: usize = 16 * 1024;

            let base_spare = (*this.max_packet_size)
                .saturating_add(TCP_TUNNEL_HEADER_SIZE)
                .clamp(1, BASE_SPARE_LIMIT);
            let needed_spare = if this.buf.len() >= TCP_TUNNEL_HEADER_SIZE {
                let expected_total = TCP_TUNNEL_HEADER_SIZE.saturating_add(
                    TCPTunnelHeader::ref_from_prefix(&this.buf[..])
                        .unwrap()
                        .len
                        .get() as usize,
                );
                expected_total
                    .saturating_sub(this.buf.len())
                    .max(base_spare)
            } else {
                base_spare
            };
            if this.buf.capacity() - this.buf.len() < needed_spare {
                this.buf.reserve(needed_spare);
            }

            let cap = this.buf.capacity() - this.buf.len();
            debug_assert!(cap >= 1);
            let buf = this.buf.chunk_mut().as_mut_ptr();
            let buf = unsafe { std::slice::from_raw_parts_mut(buf, cap) };
            let mut buf = ReadBuf::new(buf);

            let ret = ready!(this.reader.as_mut().poll_read(cx, &mut buf));
            let len = buf.filled().len();
            unsafe { this.buf.advance_mut(len) };

            match ret {
                Ok(_) if len == 0 => {
                    if !this.buf.is_empty() {
                        this.buf.clear();
                        return Poll::Ready(Some(Err(TunnelError::IOError(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "unexpected EOF with partial frame in FramedReader",
                        )))));
                    }
                    return Poll::Ready(None);
                }
                Ok(_) => {}
                Err(error) => return Poll::Ready(Some(Err(TunnelError::IOError(error)))),
            }
        }
    }
}

pub trait ZCPacketToBytes {
    fn zcpacket_into_bytes(&self, zc_packet: ZCPacket) -> Result<Bytes, TunnelError>;
}

pub struct TcpZCPacketToBytes;

impl ZCPacketToBytes for TcpZCPacketToBytes {
    fn zcpacket_into_bytes(&self, item: ZCPacket) -> Result<Bytes, TunnelError> {
        let mut item = item.convert_type(ZCPacketType::TCP);

        let tcp_len = PEER_MANAGER_HEADER_SIZE + item.payload_len();
        let Some(header) = item.mut_tcp_tunnel_header() else {
            return Err(TunnelError::InvalidPacket("packet too short".to_owned()));
        };
        header.len.set(
            u32::try_from(tcp_len)
                .map_err(|_| TunnelError::InvalidPacket("body too long".to_owned()))?,
        );

        Ok(item.into_bytes())
    }
}

struct SendBufs {
    bufs: VecDeque<Bytes>,
}

impl SendBufs {
    fn new() -> Self {
        Self {
            bufs: VecDeque::new(),
        }
    }

    fn len(&self) -> usize {
        self.bufs.len()
    }

    fn push(&mut self, buf: Bytes) {
        debug_assert!(buf.has_remaining());
        self.bufs.push_back(buf);
    }
}

impl Buf for SendBufs {
    fn remaining(&self) -> usize {
        self.bufs.iter().map(Buf::remaining).sum()
    }

    fn chunk(&self) -> &[u8] {
        self.bufs.front().map(Buf::chunk).unwrap_or_default()
    }

    fn advance(&mut self, mut cnt: usize) {
        while cnt > 0 {
            let Some(front) = self.bufs.front_mut() else {
                return;
            };
            let rem = front.remaining();
            if rem > cnt {
                front.advance(cnt);
                return;
            }
            front.advance(rem);
            cnt -= rem;
            self.bufs.pop_front();
        }
    }

    fn chunks_vectored<'a>(&'a self, dst: &mut [IoSlice<'a>]) -> usize {
        if dst.is_empty() {
            return 0;
        }

        let mut count = 0;
        for buf in &self.bufs {
            count += buf.chunks_vectored(&mut dst[count..]);
            if count == dst.len() {
                break;
            }
        }
        count
    }

    fn copy_to_bytes(&mut self, len: usize) -> Bytes {
        match self.bufs.front_mut() {
            Some(front) if front.remaining() == len => {
                let bytes = front.copy_to_bytes(len);
                self.bufs.pop_front();
                bytes
            }
            Some(front) if front.remaining() > len => front.copy_to_bytes(len),
            _ => {
                assert!(len <= self.remaining(), "len greater than remaining");
                let mut bytes = BytesMut::with_capacity(len);
                bytes.put(self.take(len));
                bytes.freeze()
            }
        }
    }
}

pin_project! {
    pub struct FramedWriter<W, C> {
        #[pin]
        writer: W,
        sending_bufs: SendBufs,
        _associate_data: Option<Box<dyn Any + Send + 'static>>,
        converter: C,
    }
}

impl<W, C> FramedWriter<W, C> {
    fn max_buffer_count(&self) -> usize {
        64
    }
}

impl<W> FramedWriter<W, TcpZCPacketToBytes> {
    pub fn new(writer: W) -> Self {
        Self::new_with_associate_data(writer, None)
    }

    pub fn new_with_associate_data(
        writer: W,
        associate_data: Option<Box<dyn Any + Send + 'static>>,
    ) -> Self {
        Self {
            writer,
            sending_bufs: SendBufs::new(),
            _associate_data: associate_data,
            converter: TcpZCPacketToBytes,
        }
    }
}

impl<W, C: ZCPacketToBytes + Send + 'static> FramedWriter<W, C> {
    pub fn new_with_converter(writer: W, converter: C) -> Self {
        Self::new_with_converter_and_associate_data(writer, converter, None)
    }

    pub fn new_with_converter_and_associate_data(
        writer: W,
        converter: C,
        associate_data: Option<Box<dyn Any + Send + 'static>>,
    ) -> Self {
        Self {
            writer,
            sending_bufs: SendBufs::new(),
            _associate_data: associate_data,
            converter,
        }
    }
}

impl<W, C> Sink<SinkItem> for FramedWriter<W, C>
where
    W: AsyncWrite + Send + 'static,
    C: ZCPacketToBytes + Send + 'static,
{
    type Error = SinkError;

    fn poll_ready(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        let max_buffer_count = self.max_buffer_count();
        if self.sending_bufs.len() >= max_buffer_count {
            match self.as_mut().poll_flush(cx) {
                Poll::Ready(res) => Poll::Ready(res),
                Poll::Pending if self.sending_bufs.len() < max_buffer_count => Poll::Ready(Ok(())),
                Poll::Pending => Poll::Pending,
            }
        } else {
            tracing::trace!(
                bufs_cnt = self.sending_bufs.len(),
                bufs_bytes = self.sending_bufs.remaining(),
                "ready to send"
            );
            Poll::Ready(Ok(()))
        }
    }

    fn start_send(self: Pin<&mut Self>, item: SinkItem) -> Result<(), Self::Error> {
        let this = self.project();
        this.sending_bufs
            .push(this.converter.zcpacket_into_bytes(item)?);
        Ok(())
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        let mut this = self.project();
        let mut remaining = this.sending_bufs.remaining();
        while remaining != 0 {
            let n = ready!(poll_write_buf(this.writer.as_mut(), cx, this.sending_bufs))?;
            if n == 0 {
                return Poll::Ready(Err(TunnelError::IOError(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write frame to transport",
                ))));
            }
            remaining -= n;
        }

        tracing::trace!(?remaining, "flushed");
        ready!(this.writer.poll_flush(cx))?;
        Poll::Ready(Ok(()))
    }

    fn poll_close(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Result<(), Self::Error>> {
        ready!(self.as_mut().poll_flush(cx))?;
        ready!(self.project().writer.poll_shutdown(cx))?;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn framed_reader_rejects_short_peer_manager_body() {
        let mut buf = BytesMut::new();
        buf.put_u32_le((PEER_MANAGER_HEADER_SIZE - 1) as u32);
        buf.resize(TCP_TUNNEL_HEADER_SIZE + PEER_MANAGER_HEADER_SIZE - 1, 0);

        let ret = FramedReader::<tokio::io::Empty>::extract_one_packet(&mut buf, 2000);

        assert!(matches!(
            ret,
            Some(Err(TunnelError::InvalidPacket(msg))) if msg == "body too short"
        ));
    }

    #[test]
    fn send_bufs_exposes_all_queued_buffers_for_vectored_write() {
        let mut bufs = SendBufs::new();
        bufs.push(Bytes::from_static(b"abc"));
        bufs.push(Bytes::from_static(b"defg"));

        let mut slices = [IoSlice::new(&[]); 4];
        let count = bufs.chunks_vectored(&mut slices);

        assert_eq!(count, 2);
        assert_eq!(&*slices[0], b"abc");
        assert_eq!(&*slices[1], b"defg");
    }

    #[tokio::test]
    async fn tcp_tunnel_roundtrips_16k_and_max_packet_frames() {
        use std::{
            io,
            net::SocketAddr,
            pin::Pin,
            task::{Context, Poll},
        };

        use futures::{SinkExt, StreamExt};
        use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};

        use crate::{
            proto::common::TunnelInfo,
            socket::tcp::VirtualTcpSocket,
            tunnel::{Tunnel, tcp::TcpTunnelUpgrader},
        };

        struct MockTcpSocket {
            stream: DuplexStream,
            local_addr: SocketAddr,
            peer_addr: SocketAddr,
        }

        impl AsyncRead for MockTcpSocket {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.stream).poll_read(cx, buf)
            }
        }

        impl AsyncWrite for MockTcpSocket {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.stream).poll_write(cx, buf)
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.stream).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.stream).poll_shutdown(cx)
            }
        }

        impl VirtualTcpSocket for MockTcpSocket {
            fn local_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.local_addr)
            }

            fn peer_addr(&self) -> io::Result<SocketAddr> {
                Ok(self.peer_addr)
            }
        }

        struct SplitChunkReader {
            chunks: VecDeque<Bytes>,
        }

        impl AsyncRead for SplitChunkReader {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                if buf.remaining() == 0 {
                    return Poll::Ready(Ok(()));
                }
                while let Some(front) = self.chunks.front_mut() {
                    if front.is_empty() {
                        self.chunks.pop_front();
                        continue;
                    }
                    let n = front.len().min(buf.remaining());
                    buf.put_slice(&front.split_to(n));
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Ok(()))
            }
        }

        let info = TunnelInfo {
            tunnel_type: "tcp".to_owned(),
            local_addr: None,
            remote_addr: None,
            resolved_remote_addr: None,
        };

        // 1. Default TcpTunnelUpgrader must roundtrip a 16_444-byte L4Mux frame.
        let (client_stream, server_stream) = tokio::io::duplex(256 * 1024);
        let client = TcpTunnelUpgrader::new(info.clone())
            .upgrade(MockTcpSocket {
                stream: client_stream,
                local_addr: "127.0.0.1:1000".parse().unwrap(),
                peer_addr: "127.0.0.1:2000".parse().unwrap(),
            })
            .unwrap();
        let server = TcpTunnelUpgrader::new(info)
            .upgrade(MockTcpSocket {
                stream: server_stream,
                local_addr: "127.0.0.1:2000".parse().unwrap(),
                peer_addr: "127.0.0.1:1000".parse().unwrap(),
            })
            .unwrap();

        let (mut client_stream, mut client_sink) = client.split();
        let (mut server_stream, mut server_sink) = server.split();
        let payload_16k: Vec<u8> = (0..(16_444 - PEER_MANAGER_HEADER_SIZE))
            .map(|i| (i & 0xff) as u8)
            .collect();
        client_sink
            .send(ZCPacket::new_with_payload(&payload_16k))
            .await
            .unwrap();
        client_sink.flush().await.unwrap();

        let received = server_stream
            .next()
            .await
            .expect("server must receive 16_444-byte frame")
            .expect("16_444-byte frame must not fail with body too long");
        assert_eq!(received.payload(), payload_16k.as_slice());

        server_sink
            .send(ZCPacket::new_with_payload(&payload_16k))
            .await
            .unwrap();
        server_sink.flush().await.unwrap();
        let echo = client_stream
            .next()
            .await
            .expect("client must receive 16_444-byte echo")
            .expect("16_444-byte echo must succeed");
        assert_eq!(echo.payload(), payload_16k.as_slice());

        // 2. Exact 65_536-byte body split into 65_536 + 4 bytes must not hit 0-byte poll_read false EOF.
        let exact_body_len = 65_536usize;
        let mut wire = BytesMut::with_capacity(TCP_TUNNEL_HEADER_SIZE + exact_body_len);
        wire.put_u32_le(exact_body_len as u32);
        wire.resize(TCP_TUNNEL_HEADER_SIZE + exact_body_len, 0x5au8);
        let first_chunk = wire.split_to(65_536).freeze();
        let second_chunk = wire.freeze();
        assert_eq!(first_chunk.len(), 65_536);
        assert_eq!(second_chunk.len(), 4);

        let mut reader = FramedReader::new(
            SplitChunkReader {
                chunks: VecDeque::from([first_chunk, second_chunk]),
            },
            65_536,
        );
        let max_packet = reader
            .next()
            .await
            .expect("exact 65_536-byte body must not trigger false EOF")
            .expect("exact 65_536-byte body must decode cleanly");
        assert_eq!(
            max_packet.payload_len(),
            exact_body_len - PEER_MANAGER_HEADER_SIZE
        );

        // 3. 65_537-byte body must be rejected cleanly with InvalidPacket("body too long").
        let oversized_len = 65_537usize;
        let mut oversized_wire = BytesMut::with_capacity(TCP_TUNNEL_HEADER_SIZE + oversized_len);
        oversized_wire.put_u32_le(oversized_len as u32);
        oversized_wire.resize(TCP_TUNNEL_HEADER_SIZE + oversized_len, 0x7bu8);

        let mut oversized_reader = FramedReader::new(
            SplitChunkReader {
                chunks: VecDeque::from([oversized_wire.freeze()]),
            },
            65_536,
        );
        let err = oversized_reader
            .next()
            .await
            .expect("oversized frame must yield an error")
            .unwrap_err();
        assert!(
            matches!(err, TunnelError::InvalidPacket(ref msg) if msg == "body too long"),
            "unexpected error for 65_537-byte frame: {err:?}"
        );

        // 4. EOF with partial header or partial body must yield UnexpectedEof, never clean None.
        let mut partial_header_reader = FramedReader::new(
            SplitChunkReader {
                chunks: VecDeque::from([Bytes::from_static(&[0x10, 0x00])]),
            },
            65_536,
        );
        let hdr_err = partial_header_reader
            .next()
            .await
            .expect("partial header EOF must yield an error")
            .unwrap_err();
        assert!(
            matches!(hdr_err, TunnelError::IOError(ref ioe) if ioe.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof for partial header, got {hdr_err:?}"
        );
        assert!(partial_header_reader.next().await.is_none());

        let mut truncated_body = BytesMut::with_capacity(TCP_TUNNEL_HEADER_SIZE + 8);
        truncated_body.put_u32_le(64);
        truncated_body.extend_from_slice(&[0xaa; 8]);
        let mut partial_body_reader = FramedReader::new(
            SplitChunkReader {
                chunks: VecDeque::from([truncated_body.freeze()]),
            },
            65_536,
        );
        let body_err = partial_body_reader
            .next()
            .await
            .expect("partial body EOF must yield an error")
            .unwrap_err();
        assert!(
            matches!(body_err, TunnelError::IOError(ref ioe) if ioe.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof for partial body, got {body_err:?}"
        );
        assert!(partial_body_reader.next().await.is_none());
    }
}
