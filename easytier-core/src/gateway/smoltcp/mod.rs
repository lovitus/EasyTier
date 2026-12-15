mod stack;
mod tokio_smoltcp;

pub const DATAPLANE_CHANNEL_CAP: usize = 2048;

pub const fn default_low_memory_smoltcp() -> bool {
    cfg!(any(target_arch = "wasm32", target_pointer_width = "32"))
}

pub const fn smoltcp_tcp_buffer_size(low_memory: bool) -> usize {
    if low_memory { 256 * 1024 } else { 1024 * 1024 }
}

pub const fn smoltcp_udp_buffer_size(low_memory: bool) -> usize {
    if low_memory { 64 * 1024 } else { 256 * 1024 }
}

pub const fn smoltcp_udp_meta_size(low_memory: bool) -> usize {
    if low_memory { 128 } else { 256 }
}

pub const fn smoltcp_max_tcp_sockets(low_memory: bool) -> Option<usize> {
    if low_memory { Some(64) } else { None }
}

pub(super) use stack::{SmolTcpStack, output_dst_ip};
pub(super) use tokio_smoltcp::{
    BufferSize, Net, NetConfig, TcpListener, TcpStream, UdpSocket, channel_device,
};
