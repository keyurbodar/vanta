use crate::browser::args::{field, text};
use crate::browser::{BrowserLaunchConfig, BrowserSessionManager, SessionContext};
use crate::config::NodeConfig;
use crate::control_bridge::UnifiedControl;
use crate::display::{DisplaySession, Displays, check_display, ensure_display};
use crate::egress::EgressGate;
use crate::profiles::{MAX_PROFILE_DELTA_BYTES, ProfileDeltas, ProfileDirs};
use crate::session_controls::SessionControls;
use crate::stream::Screencasts;
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;
use vanta_cdp_io::{ScreencastHub, ScreencastStats};
use vanta_engines::{EngineLocator, WarmPoolStats};
use vanta_mesh::ProfileDeltaChunk;
use vanta_node_sys::{
    JailedFs, MockRecorderBackend, ProcessRunner, ProcessSupervisor, PtyManager, RecorderBackend,
    RecordingManager,
};
use vanta_policy::NetworkEgressPolicy;
use vanta_proto::{
    CommandRequest, CommandResponse, ControlMode, ErrorCode, RenderMode, VantaError, find_command,
};
use vanta_telemetry::{Category, Event, TelemetryConfig, TelemetrySession};
use vanta_vault::{TokenVerifier, VerifiedSessionToken};
use vanta_webrtc::WebRtcStats;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ScreencastStatsDto {
    pub viewer_count: usize,
    pub frames_published: u64,
    pub frames_delivered: u64,
    pub frames_dropped_backpressure: u64,
    pub frames_ignored_unwatched: u64,
    pub rejected_readonly_inputs: u64,
}

impl From<ScreencastStats> for ScreencastStatsDto {
    fn from(s: ScreencastStats) -> Self {
        Self {
            viewer_count: s.viewer_count,
            frames_published: s.frames_published,
            frames_delivered: s.frames_delivered,
            frames_dropped_backpressure: s.frames_dropped_backpressure,
            frames_ignored_unwatched: s.frames_ignored_unwatched,
            rejected_readonly_inputs: s.rejected_readonly_inputs,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub engine: vanta_proto::EngineKind,
    pub render_mode: RenderMode,
    pub control_mode: ControlMode,
    pub webrtc_stats: WebRtcStats,
    pub screencast_stats: ScreencastStatsDto,
    pub warm_pool_stats: WarmPoolStats,
}

#[derive(Clone)]
pub struct NodeRuntime {
    inner: Arc<NodeRuntimeInner>,
}

#[derive(Clone)]
pub(crate) struct WeakNodeRuntime(Weak<NodeRuntimeInner>);

impl WeakNodeRuntime {
    pub(crate) fn upgrade(&self) -> Option<NodeRuntime> {
        self.0.upgrade().map(|inner| NodeRuntime { inner })
    }
}

struct NodeRuntimeInner {
    config: NodeConfig,
    telemetry: Arc<TelemetrySession>,
    controls: Arc<SessionControls>,
    supervisor: Arc<ProcessSupervisor>,
    fs: JailedFs,
    process_runner: Arc<ProcessRunner>,
    ptys: Arc<PtyManager>,
    recordings: Arc<RecordingManager>,
    displays: Arc<Displays>,
    screencasts: Arc<Screencasts>,
    browsers: Arc<BrowserSessionManager>,
    egress: Arc<EgressGate>,
    token_verifier: Option<Arc<TokenVerifier>>,
    profile_deltas: ProfileDeltas,
    last_heartbeat_seq: AtomicU64,

    background: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for NodeRuntimeInner {
    fn drop(&mut self) {
        for task in self.background.get_mut().drain(..) {
            task.abort();
        }
    }
}

struct Foundation {
    telemetry: Arc<TelemetrySession>,
    supervisor: Arc<ProcessSupervisor>,
}

impl Foundation {
    fn new(config: &NodeConfig) -> Self {
        let telemetry = Arc::new(TelemetrySession::new(
            TelemetryConfig::default().with_session_id(config.node_name.clone()),
        ));
        let supervisor = Arc::new(ProcessSupervisor::with_config(
            100,
            5_000,
            Some(Arc::clone(&telemetry)),
        ));
        Self {
            telemetry,
            supervisor,
        }
    }
}

impl NodeRuntime {
    pub fn new(config: NodeConfig) -> Result<Self, VantaError> {
        let foundation = Foundation::new(&config);
        Self::production(config, foundation)
    }

    pub async fn start(mut config: NodeConfig) -> Result<Self, VantaError> {
        let foundation = Foundation::new(&config);
        let supervisor = Arc::clone(&foundation.supervisor);
        let built = match ensure_display(&mut config, &supervisor).await {
            Ok(()) => Self::production(config, foundation),
            Err(error) => Err(error),
        };
        let runtime = match built {
            Ok(runtime) => runtime,
            Err(error) => {
                let _ = supervisor.shutdown_all().await;
                return Err(error);
            }
        };
        #[cfg(target_os = "linux")]
        if runtime.config().pid1 {
            runtime.keep_task(crate::reaper::spawn());
        }
        Ok(runtime)
    }

    fn production(config: NodeConfig, foundation: Foundation) -> Result<Self, VantaError> {
        if config.render_mode == RenderMode::Headful {
            check_display(config.display.as_deref())?;
        }
        let recorder: Arc<dyn RecorderBackend> = Arc::new(vanta_node_sys::FfmpegBackend::new());
        Self::build(config, foundation, recorder, false)
    }

    pub(crate) fn keep_task(&self, task: JoinHandle<()>) {
        self.inner.background.lock().push(task);
    }

    pub(crate) fn downgrade(&self) -> WeakNodeRuntime {
        WeakNodeRuntime(Arc::downgrade(&self.inner))
    }

    pub fn new_for_testing(config: NodeConfig) -> Result<Self, VantaError> {
        let recorder: Arc<dyn RecorderBackend> = Arc::new(MockRecorderBackend::default());
        let foundation = Foundation::new(&config);
        Self::build(config, foundation, recorder, true)
    }

    fn build(
        config: NodeConfig,
        foundation: Foundation,
        recorder_backend: Arc<dyn RecorderBackend>,
        mock: bool,
    ) -> Result<Self, VantaError> {
        std::fs::create_dir_all(&config.jail_root).map_err(|err| {
            VantaError::with_detail(
                ErrorCode::Internal,
                "failed to create jail root directory",
                err.to_string(),
            )
        })?;

        let Foundation {
            telemetry,
            supervisor,
        } = foundation;
        let controls = Arc::new(SessionControls::new(Arc::clone(&telemetry)));
        let fs = JailedFs::new(&config.jail_root)?;
        let process_runner =
            Arc::new(ProcessRunner::new(&config.jail_root)?.with_telemetry(Arc::clone(&telemetry)));
        let ptys =
            Arc::new(PtyManager::new(&config.jail_root)?.with_telemetry(Arc::clone(&telemetry)));
        let recordings = Arc::new(
            RecordingManager::new(recorder_backend).with_telemetry(Arc::clone(&telemetry)),
        );

        let token_verifier = match &config.jwt_secret {
            Some(secret) if !secret.is_empty() => {
                Some(Arc::new(TokenVerifier::hs256(secret.as_bytes())?))
            }
            _ => None,
        };

        let displays = Arc::new(Displays::new(
            config.display.clone(),
            mock,
            Arc::clone(&controls),
        ));
        if config.render_mode == RenderMode::Headful {
            crate::audio::ensure_virtual_audio_sink();
        }
        let screencasts = Arc::new(Screencasts::new(Arc::clone(&controls)));
        let profiles = Arc::new(ProfileDirs::new(config.profile_root(), &config.jail_root)?);

        let egress = Arc::new(EgressGate::new(&config.egress_config)?);
        let launch = BrowserLaunchConfig {
            engine: config.engine,
            render_mode: config.render_mode,
            display: config.display.clone(),
            no_sandbox: config.no_sandbox,
            warm_pool_min: config.warm_pool_min,
            warm_pool_max: config.warm_pool_max,
            screen_size: config.screen_size,
        };
        let context = SessionContext {
            gate: Arc::clone(&egress),
            controls: Arc::clone(&controls),
            fs: fs.clone(),
            displays: Arc::clone(&displays),
            profiles,
        };
        let browsers = Arc::new(if mock {
            BrowserSessionManager::new_mock(launch, context)
        } else {
            let locator = config
                .engine_locator
                .clone()
                .unwrap_or_else(EngineLocator::from_env);
            BrowserSessionManager::new(launch, locator, context)?
        });
        browsers.start_pool_maintenance();

        telemetry.publish(Event::new(
            Category::System,
            "node.initialized",
            json!({
                "node_name": config.node_name,
                "zone": config.zone,
                "engine": config.engine,
                "render_mode": config.render_mode,
                "pid1": config.pid1,
            }),
        ));

        Ok(Self {
            inner: Arc::new(NodeRuntimeInner {
                config,
                telemetry,
                controls,
                supervisor,
                fs,
                process_runner,
                ptys,
                recordings,
                displays,
                screencasts,
                browsers,
                egress,
                token_verifier,
                profile_deltas: ProfileDeltas::new(MAX_PROFILE_DELTA_BYTES),
                last_heartbeat_seq: AtomicU64::new(0),
                background: Mutex::default(),
            }),
        })
    }

    pub fn config(&self) -> &NodeConfig {
        &self.inner.config
    }

    pub fn telemetry(&self) -> &Arc<TelemetrySession> {
        &self.inner.telemetry
    }

    pub fn control(&self, session_id: &str) -> Arc<UnifiedControl> {
        self.inner
            .controls
            .gate(&self.canonical_session_id(session_id))
    }

    pub fn default_control(&self) -> Arc<UnifiedControl> {
        self.control(&self.inner.config.node_name)
    }

    pub fn lock_session_read_only(&self, session_id: &str) -> vanta_node_sys::ControlSnapshot {
        let canonical = self.canonical_session_id(session_id);
        let snap = self.inner.controls.gate(&canonical).lock_read_only();
        self.inner.screencasts.drop_writable_viewers(&canonical);
        self.inner.displays.drop_writable_viewers(&canonical);
        snap
    }

    pub fn lock_all_read_only(&self) {
        self.inner.controls.lock_all();
    }

    pub fn supervisor(&self) -> &Arc<ProcessSupervisor> {
        &self.inner.supervisor
    }

    pub fn fs(&self) -> &JailedFs {
        &self.inner.fs
    }

    pub fn process_runner(&self) -> &Arc<ProcessRunner> {
        &self.inner.process_runner
    }

    pub fn ptys(&self) -> &Arc<PtyManager> {
        &self.inner.ptys
    }

    pub fn recordings(&self) -> &Arc<RecordingManager> {
        &self.inner.recordings
    }

    pub fn display_view(&self, session_id: &str) -> Result<Arc<DisplaySession>, VantaError> {
        self.inner
            .displays
            .view(&self.canonical_session_id(session_id))
    }

    pub fn screencasts(&self) -> &Arc<Screencasts> {
        &self.inner.screencasts
    }

    pub fn screencast_hub(&self, session_id: &str) -> Option<ScreencastHub> {
        self.inner
            .screencasts
            .hub(&self.canonical_session_id(session_id))
    }

    pub fn canonical_session_id(&self, session_id: &str) -> String {
        self.inner
            .browsers
            .canonical_id(session_id, &self.inner.config.node_name)
    }

    pub fn browsers(&self) -> &Arc<BrowserSessionManager> {
        &self.inner.browsers
    }

    pub fn egress_gate(&self) -> &Arc<EgressGate> {
        &self.inner.egress
    }

    pub fn egress_policy(&self) -> NetworkEgressPolicy {
        self.inner.egress.network_policy()
    }

    pub fn set_egress_policy(&self, policy: NetworkEgressPolicy) -> NetworkEgressPolicy {
        let policy = self.inner.egress.set_network_policy(policy);
        self.inner.telemetry.publish(Event::new(
            Category::Network,
            "network.egress_policy_updated",
            json!({ "filtered": policy.filtered }),
        ));
        policy
    }

    pub fn warm_pool_stats(&self) -> WarmPoolStats {
        self.inner.browsers.warm_pool_stats()
    }

    pub fn is_healthy(&self) -> bool {
        if self.inner.config.render_mode != RenderMode::Headful {
            return true;
        }
        let check = self.inner.displays.check();
        if let Err(error) = &check {
            tracing::warn!(%error, "the display does not answer");
        }
        check.is_ok()
    }

    pub fn health(&self) -> HealthResponse {
        HealthResponse {
            ok: self.is_healthy(),
            engine: self.inner.config.engine,
            render_mode: self.inner.config.render_mode,
            control_mode: self.default_control().mode(),
            webrtc_stats: self.inner.displays.stats(),
            screencast_stats: self.inner.screencasts.stats().into(),
            warm_pool_stats: self.warm_pool_stats(),
        }
    }

    pub fn verify_viewer_token(
        &self,
        session_id: &str,
        raw_token: Option<&str>,
    ) -> Result<Option<VerifiedSessionToken>, VantaError> {
        let Some(verifier) = &self.inner.token_verifier else {
            return Ok(None);
        };
        let token = raw_token.filter(|t| !t.is_empty()).ok_or_else(|| {
            VantaError::new(
                ErrorCode::AuthFailed,
                "missing session token for live-view access",
            )
        })?;
        let now = now_unix_secs();
        let verified = verifier.verify(token, now)?;
        if verified.sid() != session_id {
            return Err(VantaError::new(
                ErrorCode::AuthFailed,
                format!(
                    "token session '{}' does not match requested session '{session_id}'",
                    verified.sid()
                ),
            ));
        }
        Ok(Some(verified))
    }

    pub fn store_profile_delta(&self, chunk: ProfileDeltaChunk) -> Result<(), VantaError> {
        self.inner.profile_deltas.store(chunk)
    }

    pub async fn close_session(
        &self,
        session_id: &str,
        fencing_token: u64,
    ) -> Result<(), VantaError> {
        let closed = self
            .inner
            .browsers
            .close_session(session_id, fencing_token)
            .await;
        if closed.is_ok() {
            self.inner.controls.session_closed(session_id);
        }
        closed
    }

    pub fn find_profile_delta(
        &self,
        profile_id: &str,
        since_version: u64,
        chunk_index: u32,
    ) -> Result<ProfileDeltaChunk, VantaError> {
        self.inner
            .profile_deltas
            .find(profile_id, since_version, chunk_index)
    }

    pub fn record_heartbeat(&self, seq: u64, node_id: &str) {
        self.inner
            .last_heartbeat_seq
            .fetch_max(seq, Ordering::AcqRel);
        self.inner.telemetry.publish(Event::new(
            Category::System,
            "mesh.heartbeat",
            json!({ "node_id": node_id, "seq": seq }),
        ));
    }

    pub async fn execute_command(&self, req: CommandRequest) -> CommandResponse {
        let started = Instant::now();
        let elapsed_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let Some((name, _)) = known_command(&req.command) else {
            return CommandResponse::err(
                VantaError::new(
                    ErrorCode::InvalidArgument,
                    format!("unknown command '{}'", req.command),
                ),
                elapsed_ms(),
            );
        };

        let args: Value = match serde_json::from_str(&req.args_json) {
            Ok(v) => v,
            Err(err) => {
                return CommandResponse::err(
                    VantaError::with_detail(
                        ErrorCode::InvalidArgument,
                        "invalid command args_json",
                        err.to_string(),
                    ),
                    elapsed_ms(),
                );
            }
        };

        let session_id = req
            .session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.inner.config.node_name);

        let affected = match name {
            "session" => text(&args, &["id"]).unwrap_or(session_id),
            _ => session_id,
        };
        if acts_on_page(name, &args)
            && let Err(err) = self.inner.controls.gate(affected).check_agent_action()
        {
            return CommandResponse::err(err, elapsed_ms());
        }

        let result = match self
            .node_command(name, &args, session_id, req.timeout_ms)
            .await
        {
            Some(result) => result,
            None => {
                let res = self
                    .inner
                    .browsers
                    .execute_command(name, &args, session_id, req.timeout_ms)
                    .await;
                if let Ok(ref data) = res
                    && matches!(name, "click" | "dblclick" | "hover" | "fill" | "type")
                {
                    let x = data["x"].as_f64().or_else(|| args["x"].as_f64());
                    let y = data["y"].as_f64().or_else(|| args["y"].as_f64());
                    if let (Some(x), Some(y)) = (x, y) {
                        let canonical = self.canonical_session_id(session_id);
                        self.inner
                            .screencasts
                            .publish_agent_cursor(&canonical, x, y, name);
                    }
                }
                res
            }
        };

        self.inner.telemetry.publish(Event::new(
            Category::Cdp,
            format!("command.{name}"),
            json!({
                "ok": result.is_ok(),
                "session_id": req.session_id,
            }),
        ));

        match result {
            Ok(data) => CommandResponse::ok(data.to_string(), elapsed_ms()),
            Err(err) => CommandResponse::err(err, elapsed_ms()),
        }
    }

    pub fn execute_command_sync(&self, req: &CommandRequest) -> CommandResponse {
        tokio::runtime::Handle::current().block_on(self.execute_command(req.clone()))
    }

    pub async fn shutdown(&self) {
        for task in self.inner.background.lock().drain(..) {
            task.abort();
        }
        self.inner.browsers.shutdown_all().await;
        let ptys = Arc::clone(&self.inner.ptys);
        let _ = tokio::task::spawn_blocking(move || {
            for pty in ptys.list() {
                let _ = ptys.close(&pty.id);
            }
        })
        .await;
        let _ = self.inner.recordings.stop_all().await;
        let _ = self.inner.supervisor.shutdown_all().await;
    }
}

const EXTRA_COMMANDS: &[(&str, bool)] = &[
    ("headers", true),
    ("highlight", false),
    ("profiler", false),
    ("script", true),
    ("scrollintoview", true),
    ("state", false),
];

fn known_command(name: &str) -> Option<(&'static str, bool)> {
    let extra = EXTRA_COMMANDS.iter().find(|(extra, _)| *extra == name);
    extra
        .copied()
        .or_else(|| find_command(name).map(|spec| (spec.name, spec.mutates_page)))
}

pub(crate) fn acts_on_page(name: &str, args: &Value) -> bool {
    known_command(name).is_some_and(|(_, mutates)| mutates) || changes_page(name, args)
}

fn changes_page(name: &str, args: &Value) -> bool {
    let action = text(args, &["action"]);
    match name {
        "find" => action.is_some_and(|action| action != "text"),
        "state" => action != Some("export") && action != Some("save"),
        "wait" => field(args, &["fn", "function"]).is_some(),
        "diff" => text(args, &["kind"]) == Some("url"),
        "session" => action == Some("close"),
        _ => false,
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
