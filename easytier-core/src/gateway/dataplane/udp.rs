//! UDP socket resources exposed by the data plane.

use std::{io, net::SocketAddr, sync::Arc};

use crate::gateway::l4_mux::L4MuxUdpSocketHandle;

use super::{DataPlaneIoGuard, DataPlaneLease, DataPlaneUdpIo, FlowData, FlowLease};

pub struct DataPlaneUdpSocket {
    pub(super) socket: Option<Arc<DataPlaneUdpIo>>,
    pub(super) l4_mux: Option<L4MuxUdpSocketHandle>,
    pub(super) _bind_flow: FlowLease<FlowData>,
    pub(super) local_addr: SocketAddr,
    pub(super) _data_plane_lease: DataPlaneLease,
    pub(super) generation: DataPlaneIoGuard,
}

impl DataPlaneUdpSocket {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> Result<usize, io::Error> {
        self.generation
            .ensure_open()
            .map_err(|error| error.into_io_error())?;
        if let Some(l4_mux) = &self.l4_mux {
            let sent = tokio::select! {
                biased;
                _ = self.generation.closed() => return Err(self.generation.closed_io_error()),
                result = l4_mux.try_send_to(buf, addr) => result?,
            };
            if let Some(len) = sent {
                return Ok(len);
            }
        }
        let Some(socket) = &self.socket else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "UDP destination requires L4Mux-capable direct peer on IPv6-only data plane",
            ));
        };
        tokio::select! {
            biased;
            _ = self.generation.closed() => Err(self.generation.closed_io_error()),
            result = socket.send_to(buf, addr) => result,
        }
    }

    pub async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), io::Error> {
        self.generation
            .ensure_open()
            .map_err(|error| error.into_io_error())?;
        match (&self.l4_mux, &self.socket) {
            (Some(l4_mux), Some(socket)) => {
                tokio::select! {
                    biased;
                    _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                    result = l4_mux.recv() => match result {
                        Some((payload, addr)) => {
                            let copy_len = payload.len().min(buf.len());
                            buf[..copy_len].copy_from_slice(&payload[..copy_len]);
                            Ok((copy_len, addr))
                        }
                        None => {
                            tokio::select! {
                                biased;
                                _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                                result = socket.recv_from(buf) => result,
                            }
                        }
                    },
                    result = socket.recv_from(buf) => result,
                }
            }
            (Some(l4_mux), None) => {
                tokio::select! {
                    biased;
                    _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                    result = l4_mux.recv() => match result {
                        Some((payload, addr)) => {
                            let copy_len = payload.len().min(buf.len());
                            buf[..copy_len].copy_from_slice(&payload[..copy_len]);
                            Ok((copy_len, addr))
                        }
                        None => Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "L4Mux UDP channel closed",
                        )),
                    },
                }
            }
            (None, Some(socket)) => {
                tokio::select! {
                    biased;
                    _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                    result = socket.recv_from(buf) => result,
                }
            }
            (None, None) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "UDP socket closed",
            )),
        }
    }

    pub(super) async fn recv_from_limited(
        &self,
        max_len: usize,
    ) -> Result<(Vec<u8>, SocketAddr, bool), io::Error> {
        self.generation
            .ensure_open()
            .map_err(|error| error.into_io_error())?;
        match (&self.l4_mux, &self.socket) {
            (Some(l4_mux), Some(socket)) => {
                tokio::select! {
                    biased;
                    _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                    result = l4_mux.recv() => match result {
                        Some((payload, addr)) => {
                            let copy_len = payload.len().min(max_len);
                            let truncated = copy_len < payload.len();
                            Ok((payload[..copy_len].to_vec(), addr, truncated))
                        }
                        None => {
                            tokio::select! {
                                biased;
                                _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                                result = socket.recv_from_limited(max_len) => result,
                            }
                        }
                    },
                    result = socket.recv_from_limited(max_len) => result,
                }
            }
            (Some(l4_mux), None) => {
                tokio::select! {
                    biased;
                    _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                    result = l4_mux.recv() => match result {
                        Some((payload, addr)) => {
                            let copy_len = payload.len().min(max_len);
                            let truncated = copy_len < payload.len();
                            Ok((payload[..copy_len].to_vec(), addr, truncated))
                        }
                        None => Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "L4Mux UDP channel closed",
                        )),
                    },
                }
            }
            (None, Some(socket)) => {
                tokio::select! {
                    biased;
                    _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                    result = socket.recv_from_limited(max_len) => result,
                }
            }
            (None, None) => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "UDP socket closed",
            )),
        }
    }
}
