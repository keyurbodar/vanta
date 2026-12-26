#![forbid(unsafe_code)]

pub mod bootstrap;
pub mod client;
pub mod frame;
pub mod protocol;
pub mod server;
pub mod tls;
mod transport;
pub mod tunnel;

pub use bootstrap::{
    CgroupLimits, CtlTrust, NodeServeOptions, VpsInitConfig, generate_systemd_unit,
    generate_vps_init_script, render_bootstrap_script, render_systemd_unit,
};
pub use client::{MeshClient, MeshClientConfig};
pub use frame::{FRAME_PREFIX_LEN, FrameError, MAX_MESH_FRAME_BYTES, MeshFrame};
pub use protocol::{
    CloseSessionMeshRequest, CreateSessionMeshRequest, HeartbeatAck, MAX_PROFILE_DELTA_BLOB_BYTES,
    MeshDatagram, MeshLiveViewFrame, MeshLiveViewOpen, MeshRequest, MeshResponse, NodeHeartbeat,
    NodeRegistered, ProfileDeltaAck, ProfileDeltaChunk, ProfileDeltaMeta, ProfileDeltaPull,
    ScreencastFragment, ScreencastFrame, ScreencastReassembler,
};
pub use server::{MeshHandler, MeshPeer, MeshServer, MeshServerConfig};
pub use tls::{
    ALPN_VANTA_MESH, ClientAuth, MeshCa, MeshRole, NodeIdentity, PeerTrust, RESERVED_CTL_NAMES,
    is_reserved_node_name,
};
pub use tunnel::{LiveViewIo, LiveViewTunnel};
