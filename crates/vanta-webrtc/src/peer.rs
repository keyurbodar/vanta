use crate::encoder::VideoCodec;
use crate::hub::{FrameNotifier, ViewerSession, WebRtcSessionHub};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::format::Codec;
use str0m::media::{MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use vanta_policy::ViewerAccess;
use vanta_proto::{ErrorCode, VantaError};

const INPUT_CHANNEL: &str = "input";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

const SILENCE_TIMEOUT: Duration = Duration::from_secs(5);

pub const DEFAULT_BIND_UDP_ADDR: SocketAddr =
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WebRtcConfig {
    pub bind_udp_addr: Option<SocketAddr>,
}

impl WebRtcConfig {
    pub fn resolved_bind_udp_addr(&self) -> SocketAddr {
        self.bind_udp_addr.unwrap_or(DEFAULT_BIND_UDP_ADDR)
    }

    pub fn bind_udp_socket(&self) -> Result<std::net::UdpSocket, VantaError> {
        let addr = self.resolved_bind_udp_addr();
        std::net::UdpSocket::bind(addr).map_err(|error| {
            VantaError::with_detail(
                ErrorCode::TransportFailed,
                format!("failed to bind WebRTC UDP socket on {addr}"),
                error.to_string(),
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transmit {
    pub source: SocketAddr,
    pub destination: SocketAddr,
    pub contents: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerOutput {
    Transmit(Transmit),

    InputDropped(VantaError),

    Timeout(Instant),

    Closed,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum SignalMessage {
    Offer { sdp: String },
    Ice { candidate: String },
}

pub struct RtcPeer {
    rtc: Rtc,
    hub: WebRtcSessionHub,
    config: WebRtcConfig,
    access: ViewerAccess,
    notifier: Option<FrameNotifier>,
    session: Option<ViewerSession>,

    unconnected_since: Instant,
    last_heard: Instant,
    video: Option<(Mid, Pt)>,
    input_channel: Option<ChannelId>,
    dropped_input: VecDeque<VantaError>,
    epoch: Instant,
    now: Instant,
}

impl RtcPeer {
    pub fn new(
        hub: WebRtcSessionHub,
        access: ViewerAccess,
        notifier: Option<FrameNotifier>,
        now: Instant,
    ) -> Self {
        let config = hub.config().webrtc_config();
        Self::with_config(hub, access, notifier, config, now)
    }

    pub fn with_config(
        hub: WebRtcSessionHub,
        access: ViewerAccess,
        notifier: Option<FrameNotifier>,
        config: WebRtcConfig,
        now: Instant,
    ) -> Self {
        let mut rtc_config = Rtc::builder()
            .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
            .clear_codecs();

        rtc_config.set_max_stun_rto(Duration::from_secs(1));
        let rtc_config = match hub.codec() {
            VideoCodec::H264 => rtc_config.enable_h264(true),
            VideoCodec::Vp8 => rtc_config.enable_vp8(true),
        };
        Self {
            rtc: rtc_config.build(now),
            hub,
            config,
            access,
            notifier,
            session: None,
            unconnected_since: now,
            last_heard: now,
            video: None,
            input_channel: None,
            dropped_input: VecDeque::new(),
            epoch: now,
            now,
        }
    }

    pub fn config(&self) -> WebRtcConfig {
        self.config
    }

    pub fn bind_udp_addr(&self) -> SocketAddr {
        self.config.resolved_bind_udp_addr()
    }

    pub fn add_local_candidate(&mut self, address: SocketAddr) -> Result<(), VantaError> {
        let candidate = Candidate::host(address, "udp").map_err(|error| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "invalid local address",
                error.to_string(),
            )
        })?;
        self.rtc.add_local_candidate(candidate);
        Ok(())
    }

    pub fn accept_offer(&mut self, sdp: &str) -> Result<String, VantaError> {
        let invalid = |error: String| {
            VantaError::with_detail(ErrorCode::InvalidArgument, "invalid SDP offer", error)
        };
        let offer = SdpOffer::from_sdp_string(sdp).map_err(|error| invalid(error.to_string()))?;
        let answer = self
            .rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|error| invalid(error.to_string()))?;
        let answer = answer.to_sdp_string();
        let codec = match self.hub.codec() {
            VideoCodec::H264 => " H264/90000",
            VideoCodec::Vp8 => " VP8/90000",
        };
        if !answer.contains(codec) {
            return Err(self.no_common_codec());
        }
        Ok(answer)
    }

    pub fn add_remote_candidate(&mut self, candidate: &str) {
        if let Ok(candidate) = Candidate::from_sdp_string(candidate) {
            self.rtc.add_remote_candidate(candidate);
        }
    }

    pub fn handle_signal(&mut self, message: &str) -> Result<Option<String>, VantaError> {
        let message = serde_json::from_str(message).map_err(|error| {
            VantaError::with_detail(
                ErrorCode::InvalidArgument,
                "malformed signaling message",
                error.to_string(),
            )
        })?;
        match message {
            SignalMessage::Offer { sdp } => {
                let answer = self.accept_offer(&sdp)?;
                let reply = serde_json::json!({ "type": "answer", "sdp": answer });
                Ok(Some(reply.to_string()))
            }
            SignalMessage::Ice { candidate } => {
                self.add_remote_candidate(&candidate);
                Ok(None)
            }
        }
    }

    pub fn is_watching(&self) -> bool {
        self.session.is_some()
    }

    pub fn accepts(&self, source: SocketAddr, destination: SocketAddr, datagram: &[u8]) -> bool {
        receive(source, destination, datagram)
            .is_some_and(|receive| self.rtc.accepts(&Input::Receive(self.now, receive)))
    }

    pub fn handle_datagram(
        &mut self,
        now: Instant,
        source: SocketAddr,
        destination: SocketAddr,
        datagram: &[u8],
    ) -> Result<(), VantaError> {
        self.now = now;
        match receive(source, destination, datagram) {
            Some(receive) => {
                self.last_heard = now;
                self.rtc
                    .handle_input(Input::Receive(now, receive))
                    .map_err(transport_error)
            }
            None => Ok(()),
        }
    }

    pub fn handle_timeout(&mut self, now: Instant) -> Result<(), VantaError> {
        self.now = now;
        self.rtc
            .handle_input(Input::Timeout(now))
            .map_err(transport_error)
    }

    pub fn poll(&mut self) -> Result<PeerOutput, VantaError> {
        loop {
            if let Some(error) = self.dropped_input.pop_front() {
                return Ok(PeerOutput::InputDropped(error));
            }
            if self.is_silent() {
                self.detach();
            }
            if !self.rtc.is_alive() || (self.session.is_none() && self.now >= self.deadline()) {
                self.session = None;
                return Ok(PeerOutput::Closed);
            }
            match self.rtc.poll_output().map_err(transport_error)? {
                Output::Transmit(transmit) => {
                    self.hub.add_bytes_sent(transmit.contents.len());
                    return Ok(PeerOutput::Transmit(Transmit {
                        source: transmit.source,
                        destination: transmit.destination,
                        contents: transmit.contents.to_vec(),
                    }));
                }
                Output::Event(event) => self.handle_event(event)?,
                Output::Timeout(at) => {
                    self.attach_if_ready()?;
                    if !self.send_next_frame()? {
                        return Ok(PeerOutput::Timeout(at.min(self.deadline())));
                    }
                }
            }
        }
    }

    fn handle_event(&mut self, event: Event) -> Result<(), VantaError> {
        match event {
            Event::MediaAdded(media) if media.kind == MediaKind::Video && self.video.is_none() => {
                let payload_type = self
                    .negotiated_payload_type(media.mid)
                    .ok_or_else(|| self.no_common_codec())?;
                self.video = Some((media.mid, payload_type));
            }
            Event::ChannelOpen(id, label) if label == INPUT_CHANNEL => {
                self.input_channel = Some(id);
            }
            Event::ChannelClose(id) if self.input_channel == Some(id) => {
                self.input_channel = None;
            }
            Event::ChannelData(message) if self.input_channel == Some(message.id) => {
                self.attach_if_ready()?;
                if let Some(session) = &mut self.session
                    && let Err(error) = session.handle_input_message(&message.data)
                {
                    self.dropped_input.push_back(error);
                }
            }
            Event::KeyframeRequest(_) if self.session.is_some() => self.hub.request_keyframe(),
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) | Event::Closed => {
                self.detach();
            }
            _ => {}
        }
        Ok(())
    }

    fn is_silent(&self) -> bool {
        self.now >= self.last_heard + SILENCE_TIMEOUT
    }

    fn deadline(&self) -> Instant {
        if self.session.is_some() {
            self.last_heard + SILENCE_TIMEOUT
        } else {
            self.unconnected_since + CONNECT_TIMEOUT
        }
    }

    fn detach(&mut self) {
        if self.session.take().is_some() {
            self.unconnected_since = self.now;
        }
    }

    fn attach_if_ready(&mut self) -> Result<(), VantaError> {
        let ready = self.video.is_some() && self.rtc.is_connected() && !self.is_silent();
        if self.session.is_none() && ready {
            let session = self.hub.attach_viewer(self.access, self.notifier.clone())?;
            self.session = Some(session);
        }
        Ok(())
    }

    fn no_common_codec(&self) -> VantaError {
        VantaError::new(
            ErrorCode::TransportFailed,
            format!("viewer does not accept {:?} video", self.hub.codec()),
        )
    }

    fn negotiated_payload_type(&mut self, mid: Mid) -> Option<Pt> {
        let codec = match self.hub.codec() {
            VideoCodec::H264 => Codec::H264,
            VideoCodec::Vp8 => Codec::Vp8,
        };
        let writer = self.rtc.writer(mid)?;
        writer
            .payload_params()
            .filter(|params| params.spec().codec == codec)
            .filter(|params| {
                codec != Codec::H264 || params.spec().format.packetization_mode == Some(1)
            })
            .min_by_key(|params| {
                let profile = params.spec().format.profile_level_id.unwrap_or(0) >> 16;
                profile != 0x42
            })
            .map(|params| params.pt())
    }

    fn send_next_frame(&mut self) -> Result<bool, VantaError> {
        let (Some(session), Some((mid, payload_type))) = (&self.session, self.video) else {
            return Ok(false);
        };
        let Some(frame) = session.next_frame() else {
            return Ok(false);
        };
        let Some(writer) = self.rtc.writer(mid) else {
            return Ok(false);
        };
        let elapsed = frame.captured_at.saturating_duration_since(self.epoch);
        let rtp_time = MediaTime::from_90khz((elapsed.as_micros() * 9 / 100) as u64);
        writer
            .write(
                payload_type,
                frame.captured_at,
                rtp_time,
                Arc::clone(&frame.data),
            )
            .map_err(transport_error)?;
        Ok(true)
    }
}

fn receive(source: SocketAddr, destination: SocketAddr, datagram: &[u8]) -> Option<Receive<'_>> {
    Some(Receive {
        proto: Protocol::Udp,
        source,
        destination,
        contents: datagram.try_into().ok()?,
    })
}

fn transport_error(error: str0m::RtcError) -> VantaError {
    VantaError::with_detail(
        ErrorCode::TransportFailed,
        "WebRTC transport failed",
        error.to_string(),
    )
}
