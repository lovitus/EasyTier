//! UDP socket resources exposed by the data plane.

use std::{net::SocketAddr, sync::Arc};

use crate::gateway::l4_mux::L4MuxUdpSocketHandle;

use super::{DataPlaneIoGuard, DataPlaneLease, DataPlaneUdpIo, FlowData, FlowLease};

pub struct DataPlaneUdpSocket {
    pub(super) socket: Arc<DataPlaneUdpIo>,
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

    pub async fn send_to(&self, buf: &[u8], addr: SocketAddr) -> Result<usize, std::io::Error> {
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
        tokio::select! {
            biased;
            _ = self.generation.closed() => Err(self.generation.closed_io_error()),
            result = self.socket.send_to(buf, addr) => result,
        }
    }

    pub async fn recv_from(&self, buf: &mut [u8]) -> Result<(usize, SocketAddr), std::io::Error> {
        self.generation
            .ensure_open()
            .map_err(|error| error.into_io_error())?;
        if let Some(l4_mux) = &self.l4_mux {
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
                            result = self.socket.recv_from(buf) => result,
                        }
                    }
                },
                result = self.socket.recv_from(buf) => result,
            }
        } else {
            tokio::select! {
                biased;
                _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                result = self.socket.recv_from(buf) => result,
            }
        }
    }

    pub(super) async fn recv_from_limited(
        &self,
        max_len: usize,
    ) -> Result<(Vec<u8>, SocketAddr, bool), std::io::Error> {
        self.generation
            .ensure_open()
            .map_err(|error| error.into_io_error())?;
        if let Some(l4_mux) = &self.l4_mux {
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
                            result = self.socket.recv_from_limited(max_len) => result,
                        }
                    }
                },
                result = self.socket.recv_from_limited(max_len) => result,
            }
        } else {
            tokio::select! {
                biased;
                _ = self.generation.closed() => Err(self.generation.closed_io_error()),
                result = self.socket.recv_from_limited(max_len) => result,
            }
        }
    }
}
