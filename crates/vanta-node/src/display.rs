use crate::config::NodeConfig;
use crate::control_bridge::{UnifiedControl, ViewerControl};
use crate::session_controls::SessionControls;
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;
use vanta_node_sys::{ChildSpec, ProcessSupervisor, RestartPolicy};
use vanta_proto::{ErrorCode, RenderMode, VantaError};
use vanta_webrtc::{
    CaptureBackend, CaptureLoop, H264Config, InputBackend, MockCaptureBackend, MockEncoder,
    MockInputBackend, OpenH264Encoder, VideoEncoder, ViewerInputEvent, WebRtcSessionHub,
    WebRtcStats,
};

const CAPTURE_INTERVAL: Duration = Duration::from_micros(16_667);
const X_SERVER_START: Duration = Duration::from_secs(5);
const X_SERVER_POLL: Duration = Duration::from_millis(50);

type Backends = (
    Box<dyn CaptureBackend>,
    Box<dyn VideoEncoder>,
    Box<dyn InputBackend>,
    Box<dyn InputBackend>,
);

fn mock_backends() -> Backends {
    (
        Box::new(MockCaptureBackend::default()),
        Box::new(MockEncoder::default()),
        Box::new(MockInputBackend::default()),
        Box::new(MockInputBackend::default()),
    )
}

#[cfg(target_os = "linux")]
fn with_retries<T>(mut connect: impl FnMut() -> Result<T, VantaError>) -> Result<T, VantaError> {
    for _ in 0..2 {
        if let Ok(connected) = connect() {
            return Ok(connected);
        }
        std::thread::sleep(X_SERVER_POLL);
    }
    connect()
}

#[cfg(target_os = "linux")]
fn x11_backends(display: Option<&str>) -> Result<Backends, VantaError> {
    with_retries(|| connect_backends(display))
}

#[cfg(target_os = "linux")]
fn connect_backends(display: Option<&str>) -> Result<Backends, VantaError> {
    let (capture, viewers) = vanta_webrtc::X11Backend::connect(display)?.into_parts();
    let agent = vanta_webrtc::X11Input::connect(display)?;
    Ok((
        Box::new(capture),
        Box::new(OpenH264Encoder::new(H264Config::default())),
        Box::new(viewers),
        Box::new(agent),
    ))
}

#[cfg(not(target_os = "linux"))]
fn x11_backends(_display: Option<&str>) -> Result<Backends, VantaError> {
    Err(VantaError::new(
        ErrorCode::UnsupportedByEngine,
        "headful sessions need an X11 display, which only Linux nodes have",
    ))
}

pub(crate) fn check_display(display: Option<&str>) -> Result<(), VantaError> {
    x11_backends(display).map(drop)
}

pub struct DisplaySession {
    hub: WebRtcSessionHub,
    agent_input: Mutex<Box<dyn InputBackend>>,
    ended: watch::Sender<bool>,
    read_only_locked: watch::Sender<bool>,
    _capture_loop: CaptureLoop,
}

impl DisplaySession {
    fn new(backends: Backends, control: Arc<UnifiedControl>) -> Result<Self, VantaError> {
        let (capture, encoder, viewers, agent) = backends;
        let read_only_locked = watch::channel(control.is_read_only()).0;
        let hub = WebRtcSessionHub::new(
            capture,
            encoder,
            viewers,
            Arc::new(ViewerControl::new(control)),
        );
        let capture_loop = hub.spawn_capture_loop(
            CAPTURE_INTERVAL,
            |error| tracing::warn!(%error, "WebRTC capture failed"),
        )?;
        Ok(Self {
            hub,
            agent_input: Mutex::new(agent),
            ended: watch::channel(false).0,
            read_only_locked,
            _capture_loop: capture_loop,
        })
    }

    pub fn hub(&self) -> &WebRtcSessionHub {
        &self.hub
    }

    pub fn subscribe_ended(&self) -> watch::Receiver<bool> {
        self.ended.subscribe()
    }

    pub fn subscribe_read_only_locked(&self) -> watch::Receiver<bool> {
        self.read_only_locked.subscribe()
    }

    pub(crate) fn inject(&self, event: ViewerInputEvent) -> Result<(), VantaError> {
        let mut input = self.agent_input.lock();
        if *self.ended.borrow() {
            return Err(VantaError::new(
                ErrorCode::NotReady,
                "the session no longer has the display",
            ));
        }
        input.apply_input(event)
    }

    pub(crate) fn release_agent_input(&self) {
        if let Err(error) = self.agent_input.lock().release_all() {
            tracing::debug!(%error, "could not release held keys");
        }
    }

    fn end(&self) {
        let mut input = self.agent_input.lock();
        self.ended.send_replace(true);
        if let Err(error) = input.release_all() {
            tracing::debug!(%error, "could not release held keys");
        }
    }
}

struct Occupant {
    session_id: String,

    session: Option<Arc<DisplaySession>>,
}

pub struct Displays {
    display: Option<String>,
    mock: bool,
    controls: Arc<SessionControls>,
    occupant: Mutex<Option<Occupant>>,
}

pub struct DisplayClaim {
    displays: Arc<Displays>,
    session: Option<Arc<DisplaySession>>,
}

impl DisplayClaim {
    pub(crate) fn session(&self) -> Option<&Arc<DisplaySession>> {
        self.session.as_ref()
    }
}

impl Drop for DisplayClaim {
    fn drop(&mut self) {
        if let Some(session) = &self.session {
            session.end();
        }
        *self.displays.occupant.lock() = None;
    }
}

fn occupied() -> VantaError {
    VantaError::new(
        ErrorCode::LeaseConflict,
        "another headful session is using this node's display",
    )
}

impl Displays {
    pub(crate) fn new(display: Option<String>, mock: bool, controls: Arc<SessionControls>) -> Self {
        Self {
            display,
            mock,
            controls,
            occupant: Mutex::default(),
        }
    }

    pub async fn claim(self: &Arc<Self>, session_id: &str) -> Result<DisplayClaim, VantaError> {
        {
            let mut occupant = self.occupant.lock();
            if occupant.is_some() {
                return Err(occupied());
            }
            *occupant = Some(Occupant {
                session_id: session_id.to_owned(),
                session: None,
            });
        }
        let mut claim = DisplayClaim {
            displays: Arc::clone(self),
            session: None,
        };
        let backends = if self.mock {
            mock_backends()
        } else {
            let display = self.display.clone();
            tokio::task::spawn_blocking(move || x11_backends(display.as_deref()))
                .await
                .map_err(|error| {
                    VantaError::with_detail(
                        ErrorCode::Internal,
                        "display worker failed",
                        error.to_string(),
                    )
                })??
        };
        let session = DisplaySession::new(backends, self.controls.gate(session_id))?;
        let session = Arc::new(session);
        if let Some(occupant) = self.occupant.lock().as_mut() {
            occupant.session = Some(Arc::clone(&session));
        }
        claim.session = Some(session);
        Ok(claim)
    }

    pub fn view(&self, session_id: &str) -> Result<Arc<DisplaySession>, VantaError> {
        match &*self.occupant.lock() {
            Some(occupant) if occupant.session_id != session_id => Err(occupied()),
            Some(Occupant {
                session: Some(session),
                ..
            }) => Ok(Arc::clone(session)),
            _ => Err(VantaError::new(
                ErrorCode::NotReady,
                format!("session '{session_id}' has no headful browser running"),
            )),
        }
    }

    pub(crate) fn drop_writable_viewers(&self, session_id: &str) {
        let occupant = self.occupant.lock();
        if let Some(Occupant {
            session_id: active,
            session: Some(session),
        }) = occupant.as_ref()
            && active == session_id
        {
            session.read_only_locked.send_replace(true);
        }
    }

    pub fn stats(&self) -> WebRtcStats {
        let occupant = self.occupant.lock();
        occupant
            .as_ref()
            .and_then(|occupant| occupant.session.as_ref())
            .map(|session| session.hub.stats())
            .unwrap_or_default()
    }

    pub(crate) fn check(&self) -> Result<(), VantaError> {
        #[cfg(target_os = "linux")]
        if !self.mock {
            with_retries(|| vanta_webrtc::X11Input::connect(self.display.as_deref()))?;
        }
        Ok(())
    }
}

fn local_number(display: &str) -> Option<u16> {
    let (number, screen) = match display.strip_prefix(':')?.split_once('.') {
        Some((number, screen)) => (number, screen),
        None => (display.strip_prefix(':')?, "0"),
    };
    let digits = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    (digits(number) && digits(screen))
        .then(|| number.parse().ok())
        .flatten()
}

fn free_display() -> Option<String> {
    (99..200)
        .find(|n| {
            !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists()
                && !Path::new(&format!("/tmp/.X{n}-lock")).exists()
        })
        .map(|n| format!(":{n}"))
}

fn on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

fn remove_stale_lock(number: u16) {
    let lock = format!("/tmp/.X{number}-lock");
    let Ok(holder) = std::fs::read_to_string(&lock) else {
        return;
    };
    let name = std::fs::read_to_string(format!("/proc/{}/comm", holder.trim())).unwrap_or_default();
    if !name.starts_with('X') {
        let _ = std::fs::remove_file(lock);
    }
}

async fn answers(display: Option<String>) -> Result<(), VantaError> {
    tokio::task::spawn_blocking(move || check_display(display.as_deref()))
        .await
        .map_err(|error| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "display worker failed",
                error.to_string(),
            )
        })?
}

pub(crate) async fn ensure_display(
    config: &mut NodeConfig,
    supervisor: &ProcessSupervisor,
) -> Result<(), VantaError> {
    if config.render_mode != RenderMode::Headful {
        return Ok(());
    }
    let unavailable = |why: &str, error: Option<VantaError>| {
        VantaError::with_detail(
            ErrorCode::NotReady,
            format!("headful mode needs an X11 display: {why}"),
            error
                .map(|error| error.detail.unwrap_or(error.message))
                .unwrap_or_default(),
        )
    };
    let configured = config.display.clone().filter(|name| !name.is_empty());
    let refused = match &configured {
        Some(display) => match answers(Some(display.clone())).await {
            Ok(()) => return Ok(()),
            Err(error) => Some(error),
        },
        None => None,
    };
    let Some(name) = configured.or_else(free_display) else {
        return Err(unavailable("no display number is free", None));
    };
    let Some(number) = local_number(&name) else {
        return Err(unavailable(
            &format!("'{name}' does not answer and is not a local display to start"),
            refused,
        ));
    };
    let Some(xvfb) = on_path("Xvfb") else {
        return Err(unavailable(
            &format!("'{name}' does not answer and Xvfb is not installed"),
            refused,
        ));
    };
    remove_stale_lock(number);
    tracing::info!("starting Xvfb on {name}");
    supervisor.spawn(ChildSpec {
        args: [
            &format!(":{number}"),
            "-screen",
            "0",
            &format!("{}x24", config.screen_size),
            "-ac",
            "-noreset",
            "-nolisten",
            "tcp",
        ]
        .map(str::to_owned)
        .to_vec(),
        restart_policy: RestartPolicy::Always,
        ..ChildSpec::new("xvfb", xvfb.to_string_lossy())
    })?;
    let deadline = Instant::now() + X_SERVER_START;
    while let Err(error) = answers(Some(name.clone())).await {
        if Instant::now() >= deadline {
            return Err(unavailable(
                &format!("Xvfb did not come up on '{name}'"),
                Some(error),
            ));
        }
        tokio::time::sleep(X_SERVER_POLL).await;
    }
    if let Some(openbox) = on_path("openbox") {
        let mut spec = ChildSpec::new("openbox", openbox.to_string_lossy());
        spec.env.insert("DISPLAY".to_owned(), name.clone());
        spec.restart_policy = RestartPolicy::Always;
        supervisor.spawn(spec)?;
    }
    config.display = Some(name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_displays_have_a_number_to_start() {
        assert_eq!(local_number(":99"), Some(99));
        assert_eq!(local_number(":1.0"), Some(1));
        for other in ["host:0", "", ":", ":-1", ":1 -foo", ":1.x", ":99999"] {
            assert_eq!(local_number(other), None, "{other}");
        }
    }
}
