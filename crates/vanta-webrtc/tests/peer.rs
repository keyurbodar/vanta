use openh264::decoder::Decoder;
use openh264::formats::YUVSource;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use str0m::change::SdpAnswer;
use str0m::channel::ChannelId;
use str0m::media::{Direction, KeyframeRequestKind, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};
use vanta_policy::ViewerAccess;
use vanta_proto::{ControlMode, ErrorCode};
use vanta_webrtc::{
    AtomicControl, MockCaptureBackend, MockInputBackend, OpenH264Encoder, PeerOutput, RtcPeer,
    StepOutcome, WebRtcSessionHub, contains_idr,
};

const TICK: Duration = Duration::from_millis(5);
const MOUSE: &str =
    r#"{"type":"mouse","event":"down","x":3,"y":4,"button":"left","clicks":1,"modifiers":0}"#;
const KEY: &str =
    r#"{"type":"key","event":"down","key":"a","code":"KeyA","text":"a","modifiers":0}"#;

fn server_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], 5000))
}

fn browser_addr() -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 2], 6000))
}

fn crypto(config: RtcConfig) -> RtcConfig {
    config.set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
}

struct Call {
    now: Instant,
    hub: WebRtcSessionHub,
    capture: MockCaptureBackend,
    input: MockInputBackend,
    peer: RtcPeer,
    peer_closed: bool,
    dropped_input: Vec<ErrorCode>,
    browser: Rtc,
    channel: ChannelId,
    channel_open: bool,
    video: Mid,
    received: Vec<Vec<u8>>,
    network_up: bool,
}

impl Call {
    fn negotiate(mode: ControlMode, read_only: bool) -> Self {
        let now = Instant::now();
        let capture = MockCaptureBackend::default();
        let input = MockInputBackend::default();
        let hub = WebRtcSessionHub::new(
            Box::new(capture.clone()),
            Box::new(OpenH264Encoder::default()),
            Box::new(input.clone()),
            Arc::new(AtomicControl::new(mode)),
        );
        let access = ViewerAccess::from_link(read_only);
        let mut peer = RtcPeer::new(hub.clone(), access, None, now);
        peer.add_local_candidate(server_addr()).unwrap();

        let mut browser = crypto(Rtc::builder()).build(now);
        let mut change = browser.sdp_api();
        let video = change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        let channel = change.add_channel("input".into());
        let (offer, pending) = change.apply().unwrap();
        let offer = serde_json::json!({ "type": "offer", "sdp": offer.to_sdp_string() });
        let reply = peer.handle_signal(&offer.to_string()).unwrap().unwrap();
        let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["type"], "answer");
        let sdp = reply["sdp"].as_str().unwrap();
        for expected in ["a=sendonly", "H264/90000", "10.0.0.1 5000", "m=application"] {
            assert!(sdp.contains(expected), "no {expected:?} in\n{sdp}");
        }
        assert!(!sdp.contains("VP8"));
        let answer = SdpAnswer::from_sdp_string(sdp).unwrap();
        browser.sdp_api().accept_answer(pending, answer).unwrap();

        let candidate = Candidate::host(browser_addr(), "udp").unwrap();
        let mdns = "candidate:1 1 udp 2113937151 0b1f-44.local 51000 typ host generation 0";
        for line in [candidate.to_sdp_string().as_str(), mdns, ""] {
            let ice = serde_json::json!({ "type": "ice", "candidate": line });
            assert_eq!(peer.handle_signal(&ice.to_string()).unwrap(), None);
        }
        browser.add_local_candidate(candidate);
        Self {
            now,
            hub,
            capture,
            input,
            peer,
            peer_closed: false,
            dropped_input: Vec::new(),
            browser,
            channel,
            channel_open: false,
            video,
            received: Vec::new(),
            network_up: true,
        }
    }

    fn connected(mode: ControlMode, read_only: bool) -> Self {
        let mut call = Self::negotiate(mode, read_only);
        assert_eq!(call.hub.viewer_count(), 0);
        call.run_until("connected", |call| {
            call.channel_open && call.peer.is_watching()
        });
        assert_eq!(call.hub.viewer_count(), 1);
        call
    }

    fn tick(&mut self) {
        self.now += TICK;
        if !self.peer_closed {
            self.peer.handle_timeout(self.now).unwrap();
        }
        self.browser.handle_input(Input::Timeout(self.now)).unwrap();
        while self.pump_peer() | self.pump_browser() {}
    }

    fn pump_peer(&mut self) -> bool {
        let mut sent = false;
        while !self.peer_closed {
            match self.peer.poll().unwrap() {
                PeerOutput::Transmit(transmit) => {
                    sent = true;
                    if self.network_up && self.browser.is_alive() {
                        let receive = Receive {
                            proto: Protocol::Udp,
                            source: transmit.source,
                            destination: transmit.destination,
                            contents: transmit.contents.as_slice().try_into().unwrap(),
                        };
                        self.browser
                            .handle_input(Input::Receive(self.now, receive))
                            .unwrap();
                        self.pump_browser();
                    }
                }
                PeerOutput::InputDropped(error) => self.dropped_input.push(error.code),
                PeerOutput::Timeout(_) => break,
                PeerOutput::Closed => self.peer_closed = true,
            }
        }
        sent
    }

    fn pump_browser(&mut self) -> bool {
        let mut outbox = Vec::new();
        loop {
            match self.browser.poll_output().unwrap() {
                Output::Transmit(transmit) => outbox.push(transmit),
                Output::Event(Event::ChannelOpen(..)) => self.channel_open = true,
                Output::Event(Event::MediaData(media)) => self.received.push(media.data.to_vec()),
                Output::Event(_) => {}
                Output::Timeout(_) => break,
            }
        }
        let sent = !outbox.is_empty();
        for transmit in outbox {
            if self.network_up && !self.peer_closed {
                let (source, destination) = (transmit.source, transmit.destination);

                if !self.peer.accepts(source, destination, &transmit.contents) {
                    continue;
                }
                self.peer
                    .handle_datagram(self.now, source, destination, &transmit.contents)
                    .unwrap();
                self.pump_peer();
            }
        }
        sent
    }

    fn run_until(&mut self, goal: &str, done: impl Fn(&Self) -> bool) {
        let deadline = self.now + Duration::from_secs(60);
        while !done(self) {
            assert!(self.now < deadline, "timed out waiting until {goal}");
            self.tick();
        }
    }

    fn send_input(&mut self, message: &str) {
        let mut channel = self.browser.channel(self.channel).unwrap();
        assert!(channel.write(false, message.as_bytes()).unwrap());
        self.tick();
    }

    fn next_video(&mut self) -> Vec<u8> {
        assert!(matches!(self.hub.step(), Ok(StepOutcome::Encoded(_))));
        let before = self.received.len();
        self.run_until("a frame arrived", |call| call.received.len() > before);
        self.received.pop().unwrap()
    }
}

#[test]
fn video_reaches_the_browser_and_decodes() {
    let mut call = Call::connected(ControlMode::AgentActive, true);
    let mut decoder = Decoder::new().unwrap();
    for color in [[220, 30, 30], [30, 200, 40], [30, 40, 210]] {
        call.capture.push_solid(640, 480, color);
        let video = call.next_video();
        let image = decoder.decode(&video).unwrap().unwrap();
        assert_eq!(image.dimensions(), (640, 480));
        let mut rgb = vec![0; 640 * 480 * 3];
        image.write_rgb8(&mut rgb);
        let center = (240 * 640 + 320) * 3;
        for (actual, expected) in rgb[center..].iter().zip(color) {
            assert!(actual.abs_diff(expected) < 16, "{color:?}: {actual}");
        }
    }
    let stats = call.hub.stats();
    assert_eq!(stats.frames_encoded, 3);
    assert!(stats.bytes_sent > 0);
}

#[test]
fn a_keyframe_request_is_answered_on_a_static_screen() {
    let mut call = Call::connected(ControlMode::AgentActive, true);
    call.capture.push_solid(64, 64, [9, 9, 9]);
    call.next_video();
    assert!(matches!(call.hub.step(), Ok(StepOutcome::Clean)));
    call.browser
        .writer(call.video)
        .unwrap()
        .request_keyframe(None, KeyframeRequestKind::Pli)
        .unwrap();
    for _ in 0..20 {
        call.tick();
    }
    assert!(contains_idr(&call.next_video()));
}

#[test]
fn read_only_input_is_dropped_on_the_server() {
    for (mode, read_only) in [
        (ControlMode::HumanControl, true),
        (ControlMode::ReadOnlyLocked, false),
    ] {
        let mut call = Call::connected(mode, read_only);
        call.send_input(MOUSE);
        call.send_input(KEY);
        call.run_until("both were rejected", |call| {
            call.hub.stats().input_events_rejected_ro == 2
        });
        assert_eq!(call.dropped_input, [ErrorCode::ReadOnlyViolation; 2]);
        assert_eq!(call.hub.stats().input_events_applied, 0);
        assert!(call.input.events().is_empty());
    }
}

#[test]
fn writable_input_is_delivered_and_bad_input_is_survived() {
    let mut call = Call::connected(ControlMode::HumanControl, false);
    call.send_input(MOUSE);
    call.send_input("{");
    call.send_input(KEY);
    call.run_until("both were applied", |call| {
        call.hub.stats().input_events_applied == 2
    });
    assert_eq!(call.input.events().len(), 2);
    assert_eq!(call.dropped_input, [ErrorCode::InvalidArgument]);
    assert_eq!(call.hub.stats().input_events_rejected_ro, 0);
}

#[test]
fn closing_the_page_stops_capture() {
    let mut call = Call::connected(ControlMode::AgentActive, false);
    assert!(call.capture.is_running());
    call.browser.close().unwrap();
    call.run_until("the viewer left", |call| call.hub.viewer_count() == 0);
    assert!(!call.capture.is_running());
}

#[test]
fn a_viewer_behind_a_dead_network_stops_capture_until_it_returns() {
    let mut call = Call::connected(ControlMode::AgentActive, false);
    call.capture.push_solid(64, 64, [9, 9, 9]);
    call.next_video();

    for _ in 0..2000 {
        call.tick();
        assert!(call.peer.is_watching());
    }

    call.network_up = false;
    let lost_at = call.now;
    call.run_until("the viewer was dropped", |call| !call.peer.is_watching());
    let noticed_after = call.now - lost_at;
    assert!(
        noticed_after <= Duration::from_secs(5) + TICK,
        "took {noticed_after:?}"
    );
    assert!(!call.capture.is_running());

    call.network_up = true;
    call.run_until("the viewer was back", |call| call.peer.is_watching());
    assert!(contains_idr(&call.next_video()));

    call.network_up = false;
    call.run_until("the peer ended", |call| call.peer_closed);
    assert_eq!(call.hub.viewer_count(), 0);
}

#[test]
fn an_abandoned_handshake_never_starts_capture() {
    let mut call = Call::negotiate(ControlMode::AgentActive, false);
    call.network_up = false;
    let deadline = call.now + Duration::from_secs(31);

    while !call.peer_closed {
        assert!(call.now < deadline, "the peer never gave up");
        call.now += TICK;
        call.peer.handle_timeout(call.now).unwrap();
        call.pump_peer();
    }
    assert_eq!(call.capture.polls(), 0);
    assert_eq!(call.hub.stats().viewer_count, 0);
}

#[test]
fn bad_signaling_is_an_error() {
    let mut call = Call::negotiate(ControlMode::AgentActive, false);
    for message in ["", "{}", r#"{"type":"offer","sdp":"nonsense"}"#] {
        let error = call.peer.handle_signal(message).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidArgument);
    }
}

#[test]
fn a_viewer_without_the_codec_is_refused() {
    let call = Call::negotiate(ControlMode::AgentActive, false);
    let now = Instant::now();
    let mut browser = crypto(Rtc::builder())
        .clear_codecs()
        .enable_vp8(true)
        .build(now);
    let mut change = browser.sdp_api();
    change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, _) = change.apply().unwrap();
    let mut peer = RtcPeer::new(call.hub, ViewerAccess::from_link(false), None, now);
    let error = peer.accept_offer(&offer.to_sdp_string()).unwrap_err();
    assert_eq!(error.code, ErrorCode::TransportFailed);
}

#[test]
fn custom_udp_bind_port_binds_deterministically() {
    use vanta_webrtc::{DEFAULT_BIND_UDP_ADDR, HubConfig, WebRtcConfig};

    let default_cfg = WebRtcConfig::default();
    assert_eq!(default_cfg.bind_udp_addr, None);
    assert_eq!(default_cfg.resolved_bind_udp_addr(), DEFAULT_BIND_UDP_ADDR);
    let ephemeral = default_cfg.bind_udp_socket().expect("bind default UDP");
    assert_ne!(ephemeral.local_addr().expect("local_addr").port(), 0);
    drop(ephemeral);

    let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe free port");
    let custom_addr = probe.local_addr().expect("probe local_addr");
    drop(probe);

    let hub_cfg = HubConfig {
        bind_udp_addr: Some(custom_addr),
    };
    assert_eq!(hub_cfg.resolved_bind_udp_addr(), custom_addr);

    let hub = WebRtcSessionHub::with_config(
        Box::new(MockCaptureBackend::default()),
        Box::new(OpenH264Encoder::default()),
        Box::new(MockInputBackend::default()),
        Arc::new(AtomicControl::new(ControlMode::AgentActive)),
        hub_cfg,
    );
    assert_eq!(hub.bind_udp_addr(), custom_addr);

    let mut peer = RtcPeer::new(hub, ViewerAccess::from_link(false), None, Instant::now());
    assert_eq!(peer.bind_udp_addr(), custom_addr);

    let socket = peer
        .config()
        .bind_udp_socket()
        .expect("bind custom UDP port");
    let bound_addr = socket.local_addr().expect("bound local_addr");
    assert_eq!(bound_addr, custom_addr);
    peer.add_local_candidate(bound_addr)
        .expect("add custom local candidate");
}
