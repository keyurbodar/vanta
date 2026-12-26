use crate::config::UdpPorts;
use crate::display::DisplaySession;
use crate::runtime::NodeRuntime;
use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;
use tokio::net::UdpSocket;
use tokio::sync::Notify;
use vanta_policy::ViewerAccess;
use vanta_telemetry::{Category, Event};
use vanta_webrtc::{PeerOutput, RtcPeer};

fn bind_ip(http_ip: IpAddr, public_ip: Option<IpAddr>) -> IpAddr {
    match public_ip {
        Some(IpAddr::V6(_)) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        Some(IpAddr::V4(_)) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        None if http_ip.is_loopback() => http_ip,
        None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    }
}

fn candidate_addr(local: SocketAddr, public_ip: Option<IpAddr>) -> SocketAddr {
    let ip = public_ip.unwrap_or_else(|| match local.ip() {
        ip if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        ip => ip,
    });
    SocketAddr::new(ip, local.port())
}

async fn bind_media(ip: IpAddr, ports: Option<UdpPorts>) -> std::io::Result<UdpSocket> {
    let ports = ports.map_or(0..=0, |ports| ports.first..=ports.last);
    let mut failure = std::io::Error::from(std::io::ErrorKind::AddrInUse);
    for port in ports {
        match UdpSocket::bind(SocketAddr::new(ip, port)).await {
            Ok(socket) => return Ok(socket),
            Err(error) => failure = error,
        }
    }
    Err(failure)
}

pub async fn serve_rtc_socket(
    runtime: NodeRuntime,
    session_id: String,
    view: Arc<DisplaySession>,
    socket: WebSocket,
    read_only: bool,
) {
    let config = runtime.config();
    let public_ip = config.advertised_ip();
    let bind_ip = bind_ip(config.bind_addr.ip(), public_ip);
    let udp = match bind_media(bind_ip, config.webrtc_udp_ports).await {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!(%session_id, error = %err, "failed to bind UDP socket for WebRTC peer");
            return;
        }
    };
    let local_addr = match udp.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            tracing::warn!(%session_id, error = %err, "failed to read WebRTC UDP local_addr");
            return;
        }
    };

    let frame_notify = Arc::new(Notify::new());
    let notifier_ref = Arc::clone(&frame_notify);
    let notifier = Arc::new(move || notifier_ref.notify_one());

    let access = ViewerAccess::from_link(read_only);
    let mut peer = RtcPeer::new(view.hub().clone(), access, Some(notifier), Instant::now());

    let candidate_addr = candidate_addr(local_addr, public_ip);
    if let Err(err) = peer.add_local_candidate(candidate_addr) {
        tracing::warn!(%session_id, error = %err, "failed to add local ICE candidate");
        return;
    }

    runtime.telemetry().publish(Event::new(
        Category::WebRtc,
        "webrtc.signaling_connected",
        json!({ "session_id": session_id, "read_only": read_only }),
    ));

    let (mut ws_tx, mut ws_rx) = socket.split();
    let mut udp_buf = vec![0u8; 65_535];
    let mut ended = view.subscribe_ended();
    let mut locked = view.subscribe_read_only_locked();

    let mut next_timeout = match drain_peer(&mut peer, &udp, &session_id).await {
        Some(t) => t,
        None => {
            drop(peer);
            return;
        }
    };

    loop {
        let sleep_dur = next_timeout.saturating_duration_since(Instant::now());
        tokio::select! {
            () = async { drop(ended.wait_for(|ended| *ended).await) } => break,
            () = async { drop(locked.wait_for(|locked| *locked).await) }, if !read_only => break,
            ws_msg = ws_rx.next() => {
                match ws_msg {
                    Some(Ok(Message::Text(text))) => {
                        match peer.handle_signal(text.as_str()) {
                            Ok(Some(reply)) => {
                                if ws_tx.send(Message::Text(reply.into())).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let err_payload = json!({
                                    "type": "error",
                                    "code": err.code,
                                    "message": err.message,
                                }).to_string();
                                let _ = ws_tx.send(Message::Text(err_payload.into())).await;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {}
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                        break;
                    }
                }
            }
            recv_res = udp.recv_from(&mut udp_buf) => {
                match recv_res {
                    Ok((len, source)) => {
                        if let Err(err) = peer.handle_datagram(
                            Instant::now(),
                            source,
                            candidate_addr,
                            &udp_buf[..len],
                        ) {
                            tracing::debug!(%session_id, error = %err, "WebRTC datagram error");
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::debug!(%session_id, error = %err, "WebRTC UDP recv error");
                        break;
                    }
                }
            }
            () = frame_notify.notified() => {
                if let Err(err) = peer.handle_timeout(Instant::now()) {
                    tracing::debug!(%session_id, error = %err, "WebRTC frame wake timeout error");
                    break;
                }
            }
            () = tokio::time::sleep(sleep_dur) => {
                if let Err(err) = peer.handle_timeout(Instant::now()) {
                    tracing::debug!(%session_id, error = %err, "WebRTC timer error");
                    break;
                }
            }
        }

        match drain_peer(&mut peer, &udp, &session_id).await {
            Some(t) => next_timeout = t,
            None => break,
        }
    }

    drop(peer);
    runtime.telemetry().publish(Event::new(
        Category::WebRtc,
        "webrtc.signaling_disconnected",
        json!({ "session_id": session_id }),
    ));
}

async fn drain_peer(peer: &mut RtcPeer, udp: &UdpSocket, session_id: &str) -> Option<Instant> {
    loop {
        match peer.poll() {
            Ok(PeerOutput::Transmit(tx)) => {
                let _ = udp.send_to(&tx.contents, tx.destination).await;
            }
            Ok(PeerOutput::InputDropped(err)) => {
                tracing::debug!(%session_id, error = %err, "WebRTC viewer input dropped");
            }
            Ok(PeerOutput::Timeout(at)) => return Some(at),
            Ok(PeerOutput::Closed) => return None,
            Err(err) => {
                tracing::debug!(%session_id, error = %err, "WebRTC peer poll failed");
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_public_ip_replaces_the_local_candidate() {
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let public: IpAddr = "203.0.113.7".parse().unwrap();
        let any = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 40_000));

        assert_eq!(bind_ip(loopback, None), loopback);
        assert!(bind_ip(loopback, Some(public)).is_unspecified());
        assert!(bind_ip(loopback, Some("2001:db8::1".parse().unwrap())).is_ipv6());

        assert_eq!(candidate_addr(any, None), SocketAddr::new(loopback, 40_000));
        assert_eq!(
            candidate_addr(any, Some(public)),
            SocketAddr::new(public, 40_000)
        );
    }

    #[tokio::test]
    async fn media_stays_in_its_port_range() {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let taken = bind_media(ip, None).await.unwrap();
        let port = taken.local_addr().unwrap().port();
        let only = |first, last| Some(UdpPorts { first, last });
        assert!(bind_media(ip, only(port, port)).await.is_err());
        drop(taken);
        let bound = bind_media(ip, only(port, port)).await.unwrap();
        assert_eq!(bound.local_addr().unwrap().port(), port);
    }
}
