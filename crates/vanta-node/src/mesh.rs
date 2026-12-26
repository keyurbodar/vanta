use crate::runtime::NodeRuntime;
use vanta_mesh::{
    CloseSessionMeshRequest, CreateSessionMeshRequest, HeartbeatAck, MeshDatagram, MeshHandler,
    MeshPeer, MeshRequest, MeshResponse, MeshRole, NodeRegistered, ProfileDeltaAck,
};
use vanta_proto::{ErrorCode, VantaError};

const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 5_000;

impl NodeRuntime {
    fn require_control_plane_peer(&self, peer: &MeshPeer) -> Result<(), VantaError> {
        let refusal = match peer.role() {
            Some(MeshRole::ControlPlane) => return Ok(()),
            Some(_) => "only the control plane may do this",
            None if self.config().ctl_ca.is_some() => "a control-plane CA role is required",
            None if peer.certificate().is_none() => "a client certificate is required",
            None => return Ok(()),
        };
        Err(VantaError::new(ErrorCode::AuthFailed, refusal))
    }
}

impl MeshHandler for NodeRuntime {
    async fn handle_request(
        &self,
        peer: &MeshPeer,
        request: MeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        match request {
            MeshRequest::ExecCommand(cmd) => {
                self.require_control_plane_peer(peer)?;
                let response = self.execute_command(cmd).await;
                Ok(MeshResponse::ExecCommand(response))
            }
            MeshRequest::RegisterNode(info) => Ok(MeshResponse::RegisterNode(NodeRegistered {
                node_id: info.id,
                heartbeat_interval_ms: DEFAULT_HEARTBEAT_INTERVAL_MS,
            })),
            MeshRequest::Heartbeat(hb) => {
                self.record_heartbeat(hb.seq, &hb.node_id);
                Ok(MeshResponse::Heartbeat(HeartbeatAck { seq: hb.seq }))
            }
            MeshRequest::PushProfileDelta(chunk) => {
                self.require_control_plane_peer(peer)?;
                let ack = ProfileDeltaAck {
                    profile_id: chunk.meta.profile_id.clone(),
                    version: chunk.meta.version,
                    chunk_index: chunk.meta.chunk_index,
                };
                self.store_profile_delta(chunk)?;
                Ok(MeshResponse::PushProfileDelta(ack))
            }
            MeshRequest::PullProfileDelta(pull) => {
                self.require_control_plane_peer(peer)?;
                let chunk = self.find_profile_delta(
                    &pull.profile_id,
                    pull.since_version,
                    pull.chunk_index,
                )?;
                Ok(MeshResponse::PullProfileDelta(chunk))
            }

            MeshRequest::CreateSession(_) | MeshRequest::CloseSession(_) => Err(VantaError::new(
                ErrorCode::Internal,
                "session requests are not handled here",
            )),
        }
    }

    async fn create_session(
        &self,
        peer: &MeshPeer,
        request: CreateSessionMeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        self.require_control_plane_peer(peer)?;
        let ready = self
            .browsers()
            .create_session(
                request.session_id.clone(),
                request.config,
                request.fencing_token,
            )
            .await?;
        Ok(MeshResponse::SessionCreated {
            session_id: request.session_id,
            ready,
        })
    }

    async fn close_session(
        &self,
        peer: &MeshPeer,
        request: CloseSessionMeshRequest,
    ) -> Result<MeshResponse, VantaError> {
        self.require_control_plane_peer(peer)?;
        self.close_session(&request.session_id, request.fencing_token)
            .await?;
        Ok(MeshResponse::SessionClosed {
            session_id: request.session_id,
        })
    }

    fn handle_datagram(&self, _peer: &MeshPeer, datagram: MeshDatagram) {
        if let MeshDatagram::Heartbeat(hb) = datagram {
            self.record_heartbeat(hb.seq, &hb.node_id);
        }
    }
}
