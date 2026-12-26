mod actions;
pub(crate) mod args;
mod axtree;
mod diff;
mod events;
mod inspect;
mod keys;
mod locator;
mod mock;
mod native;
mod page;
mod state;
pub(crate) mod stealth;

use crate::config::ScreenSize;
use crate::control_bridge::UnifiedControl;
use crate::display::{DisplayClaim, DisplaySession, Displays};
use crate::egress::EgressGate;
use crate::egress_proxy::{EgressProxy, UpstreamProxy};
use crate::profiles::{ProfileClaim, ProfileDirs};
use crate::runtime::acts_on_page;
use crate::session_controls::SessionControls;
use args::{invalid, not_ready, required, target, text};
use axtree::AxTransport;
use events::{Dialog, Observed};
use futures_util::future::join_all;
use mock::MockCdpTransport;
use page::{Frame, Page};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use vanta_cdp_io::{AxTreeDriver, CdpClient, CdpClientConfig, CdpTransport};
use vanta_engines::{
    ControlProtocol, EngineLocator, EngineProcess, LaunchOptions, SlotUse, TokioEngineProcess,
    TokioProcessLauncher, WarmPoolConfig, WarmPoolManager, WarmPoolStats, WarmSlot,
    build_launch_plan,
};
use vanta_node_sys::JailedFs;
use vanta_proto::{EngineKind, ErrorCode, RenderMode, SessionConfig, VantaError, Viewport};

const DEFAULT_CDP_TIMEOUT_MS: u64 = 15_000;

const EVENT_CAPACITY: usize = 8_192;
const POOL_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(30);

type AxDriver = AxTreeDriver<AxTransport>;
type EngineSlot = WarmSlot<TokioEngineProcess>;
type Pool = WarmPoolManager<TokioProcessLauncher>;

#[derive(Default)]
struct Tabs {
    order: Vec<String>,
    active: Option<String>,

    attached: HashMap<String, String>,
}

struct BrowserSession {
    transport: Arc<dyn CdpTransport>,

    driver: AxDriver,

    finder: AxDriver,
    observed: Arc<Observed>,
    gate: Arc<EgressGate>,
    fs: JailedFs,
    config: SessionConfig,
    frames: Mutex<Vec<Frame>>,
    pointer: Mutex<(f64, f64)>,
    modifiers: Mutex<u32>,
    tabs: Mutex<Tabs>,

    active: watch::Sender<Option<String>>,

    sticky: Mutex<Vec<(&'static str, Value)>>,

    turn: tokio::sync::Mutex<()>,
    fencing_token: AtomicU64,

    whole_browser: bool,
    live: Option<LiveBrowser>,

    leases: Mutex<Leases>,
}

#[derive(Default)]
struct Leases {
    control: Option<Arc<UnifiedControl>>,
    display: Option<DisplayClaim>,
    profile: Option<ProfileClaim>,

    proxy: Option<EgressProxy>,
}

struct LiveBrowser {
    client: Arc<CdpClient>,

    cdp_url: Arc<str>,
    listener: JoinHandle<()>,

    engine: Mutex<Option<EngineSlot>>,
}

impl Drop for LiveBrowser {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

impl BrowserSession {
    fn assemble(
        transport: Arc<dyn CdpTransport>,
        observed: Arc<Observed>,
        context: &SessionContext,
        config: SessionConfig,
        fencing_token: u64,
        leases: Leases,
    ) -> Self {
        let ax = AxTransport::new(Arc::clone(&transport));
        Self {
            driver: AxTreeDriver::new(ax.clone()),
            finder: AxTreeDriver::new(ax),
            transport,
            observed,
            gate: Arc::clone(&context.gate),
            fs: context.fs.clone(),
            config,
            frames: Mutex::default(),
            pointer: Mutex::default(),
            modifiers: Mutex::default(),
            tabs: Mutex::default(),
            active: watch::channel(None).0,
            sticky: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
            fencing_token: AtomicU64::new(fencing_token),
            whole_browser: true,
            live: None,
            leases: Mutex::new(leases),
        }
    }

    async fn mock(
        context: &SessionContext,
        config: SessionConfig,
        fencing_token: u64,
        leases: Leases,
    ) -> Result<Self, VantaError> {
        let session = Self::assemble(
            Arc::new(MockCdpTransport::new()),
            Arc::new(Observed::new()),
            context,
            config,
            fencing_token,
            leases,
        );
        session.attach_first_tab(DEFAULT_CDP_TIMEOUT_MS).await?;
        Ok(session)
    }

    async fn connect(
        engine: EngineSlot,
        context: &SessionContext,
        config: SessionConfig,
        fencing_token: u64,
        leases: Leases,
    ) -> Result<Self, VantaError> {
        let client_config = CdpClientConfig {
            event_channel_capacity: EVENT_CAPACITY,
            ..CdpClientConfig::default()
        };
        let url = &engine.endpoint.ws_url;
        let client = match CdpClient::connect_with_config(url, client_config).await {
            Ok(client) => Arc::new(client),
            Err(error) => {
                retire(engine, None).await;
                return Err(error);
            }
        };
        let transport: Arc<dyn CdpTransport> = Arc::clone(&client) as Arc<dyn CdpTransport>;
        let observed = Arc::new(Observed::new());

        let listener = tokio::spawn(events::listen(
            Arc::clone(&transport),
            transport.subscribe_events(),
            Arc::clone(&observed),
            Arc::clone(&context.gate),
        ));
        let mut session =
            Self::assemble(transport, observed, context, config, fencing_token, leases);
        session.live = Some(LiveBrowser {
            client,
            cdp_url: engine.endpoint.ws_url.as_str().into(),
            listener,
            engine: Mutex::new(Some(engine)),
        });
        if let Err(error) = session.prepare().await {
            session.shutdown(None).await;
            return Err(error);
        }
        Ok(session)
    }

    async fn prepare(&mut self) -> Result<(), VantaError> {
        const ALL: &str = r#"{"patterns":[{"urlPattern":"*"}]}"#;
        self.whole_browser = self
            .transport
            .call("Fetch.enable", Some(ALL), None, DEFAULT_CDP_TIMEOUT_MS)
            .await
            .is_ok();
        self.attach_first_tab(DEFAULT_CDP_TIMEOUT_MS).await?;

        let page = Page::new(self, DEFAULT_CDP_TIMEOUT_MS);
        page.call("Page.navigate", json!({ "url": "about:blank" }))
            .await?;
        Ok(())
    }

    async fn attach_first_tab(&self, timeout_ms: u64) -> Result<(), VantaError> {
        let page = Page::new(self, timeout_ms);
        let id = match page.tab_ids().await?.pop() {
            Some(id) => id,
            None => page.open_blank_tab().await?,
        };
        self.activate_tab(&id, timeout_ms).await
    }

    fn is_live(&self) -> bool {
        self.live.is_some()
    }

    fn control(&self) -> Result<Arc<UnifiedControl>, VantaError> {
        let leases = self.leases.lock();
        let control = leases.control.as_ref().map(Arc::clone);
        control.ok_or_else(|| not_ready("the session is closed"))
    }

    fn display(&self) -> Option<Arc<DisplaySession>> {
        let leases = self.leases.lock();
        leases.display.as_ref()?.session().map(Arc::clone)
    }

    fn is_viewport_emulated(&self) -> bool {
        let sticky = self.sticky.lock();
        sticky
            .iter()
            .any(|(method, _)| *method == "Emulation.setDeviceMetricsOverride")
    }

    fn gates_whole_browser(&self) -> bool {
        self.whole_browser
    }

    fn is_alive(&self) -> bool {
        self.live.as_ref().is_none_or(|live| {
            !live.client.is_closed()
                && live
                    .engine
                    .lock()
                    .as_mut()
                    .is_some_and(|slot| slot.process.is_alive())
        })
    }

    fn check_fencing(&self, token: u64) -> Result<(), VantaError> {
        check_fencing(token, self.fencing_token.load(Ordering::Acquire))
    }

    fn active_tab(&self) -> Option<String> {
        self.active.borrow().clone()
    }

    fn enter_frames(&self, frames: Vec<Frame>) {
        let scope = frames
            .last()
            .filter(|frame| !frame.is_remote())
            .map(|frame| frame.frame_id.clone());
        self.driver.transport().set_frame(scope);
        *self.frames.lock() = frames;
    }

    fn leave_frames(&self) {
        self.enter_frames(Vec::new());
    }

    async fn attach(&self, target_id: &str, timeout_ms: u64) -> Result<String, VantaError> {
        if let Some(known) = self.tabs.lock().attached.get(target_id)
            && !self.observed.is_detached(known)
        {
            return Ok(known.clone());
        }
        let page = Page::new(self, timeout_ms);
        let attached = page
            .call_browser(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let cdp_session = attached["sessionId"]
            .as_str()
            .ok_or_else(|| VantaError::new(ErrorCode::Internal, "browser returned no CDP session"))?
            .to_owned();
        let sid = Some(cdp_session.as_str());
        if !self.whole_browser {
            page.call_in(
                sid,
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*" }] }),
            )
            .await
            .map_err(|error| {
                VantaError::with_detail(
                    ErrorCode::UnsupportedByEngine,
                    "this engine cannot intercept requests, so egress policy could not be enforced",
                    error.to_string(),
                )
            })?;
        }
        page.call_in(sid, "Page.enable", json!({})).await?;
        for method in [
            "DOM.enable",
            "Accessibility.enable",
            "Runtime.enable",
            "Network.enable",
            "Log.enable",
        ] {
            let _ = page.call_in(sid, method, json!({})).await;
        }
        if self.config.stealth {
            stealth::apply_stealth(&*self.transport, sid, timeout_ms).await;
        }
        self.tabs
            .lock()
            .attached
            .insert(target_id.to_owned(), cdp_session.clone());
        Ok(cdp_session)
    }

    async fn activate_tab(&self, target_id: &str, timeout_ms: u64) -> Result<(), VantaError> {
        let cdp_session = self.attach(target_id, timeout_ms).await?;
        {
            let mut tabs = self.tabs.lock();
            if !tabs.order.iter().any(|id| id == target_id) {
                tabs.order.push(target_id.to_owned());
            }
            tabs.active = Some(target_id.to_owned());
        }
        self.leave_frames();
        *self.pointer.lock() = (0.0, 0.0);
        self.active.send_replace(Some(cdp_session));
        let page = Page::new(self, timeout_ms);
        let _ = page
            .call_browser("Target.activateTarget", json!({ "targetId": target_id }))
            .await;

        let _ = page
            .call(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
            )
            .await;
        let sticky = self.sticky.lock().clone();
        for (method, params) in sticky {
            page.call(method, params).await?;
        }
        Ok(())
    }

    fn forget_tab(&self, target_id: &str) {
        let mut tabs = self.tabs.lock();
        tabs.order.retain(|id| id != target_id);
        tabs.attached.remove(target_id);
    }

    async fn set_sticky(
        &self,
        page: &Page<'_>,
        method: &'static str,
        params: Value,
    ) -> Result<(), VantaError> {
        page.call(method, params.clone()).await?;
        let mut sticky = self.sticky.lock();
        sticky.retain(|(known, _)| *known != method);
        sticky.push((method, params));
        Ok(())
    }

    async fn execute(
        &self,
        command: &str,
        args: &Value,
        timeout_ms: u64,
    ) -> Result<Value, VantaError> {
        let page = Page::new(self, timeout_ms);
        match command {
            "dialog" => return page.dialog(args).await,
            "console" => return Ok(read_log(&self.observed.console, "messages", args)),
            "errors" => return Ok(read_log(&self.observed.errors, "errors", args)),
            _ => {}
        }
        let _turn = tokio::time::timeout(Duration::from_millis(timeout_ms), self.turn.lock())
            .await
            .map_err(|_| {
                VantaError::new(
                    ErrorCode::Timeout,
                    "another command is still running in this session",
                )
            })?;
        if self
            .active_tab()
            .is_some_and(|tab| self.observed.is_detached(&tab))
        {
            self.attach_first_tab(timeout_ms).await?;
        }
        let mut page = Page::new(self, timeout_ms);
        page.acts = acts_on_page(command, args);
        if page.acts {
            self.control()?.check_agent_action()?;
        }
        let mut dialogs = self.observed.dialog.subscribe();
        let in_the_way = |dialog: &Option<Dialog>| {
            dialog.as_ref().is_some_and(|dialog| {
                dialog.cdp_session == page.tab
                    || page
                        .frames()
                        .iter()
                        .any(|frame| frame.cdp_session == dialog.cdp_session)
            })
        };
        if in_the_way(&dialogs.borrow_and_update()) {
            return Err(not_ready(
                "a JavaScript dialog is open; use `dialog accept` or `dialog dismiss` first",
            ));
        }
        tokio::select! {
            biased;
            result = page.run(command, args) => result,
            Ok(dialog) = dialogs.wait_for(in_the_way) => {
                let dialog = dialog.as_ref().map(Dialog::to_json);
                Ok(json!({ "dialog_opened": true, "dialog": dialog }))
            }
        }
    }

    async fn shutdown(&self, pool: Option<&Pool>) {
        match &self.live {
            Some(live) => {
                let engine = live.engine.lock().take();
                let _ = live.client.close().await;
                if let Some(engine) = engine {
                    retire(engine, pool).await;
                }
            }
            None => {
                let _ = self.transport.close().await;
            }
        }
        let leases = std::mem::take(&mut *self.leases.lock());

        let _ = tokio::task::spawn_blocking(move || drop(leases)).await;
    }
}

async fn retire(engine: EngineSlot, pool: Option<&Pool>) {
    let outcome = match pool {
        Some(pool) => pool
            .release_or_recycle(engine, SlotUse::Used)
            .await
            .map(drop),
        None => engine.process.shutdown().await,
    };
    if let Err(error) = outcome {
        tracing::warn!(%error, "browser did not shut down cleanly");
    }
}

fn check_fencing(token: u64, held: u64) -> Result<(), VantaError> {
    if token != 0 && token < held {
        return Err(VantaError::new(
            ErrorCode::LeaseConflict,
            format!("stale fencing token {token} < {held}"),
        ));
    }
    Ok(())
}

fn read_log(log: &Mutex<std::collections::VecDeque<Value>>, name: &str, args: &Value) -> Value {
    let mut log = log.lock();
    let entries: Vec<Value> = log.iter().cloned().collect();
    if args::flag(args, &["clear"]) || text(args, &["action"]) == Some("clear") {
        log.clear();
    }
    json!({ name: entries })
}

impl Page<'_> {
    async fn run(&self, command: &str, args: &Value) -> Result<Value, VantaError> {
        let element = || async { self.resolve(target(args)?).await };
        match command {
            "open" => self.open(required(args, &["url"])?).await,
            "back" => self.history(-1).await,
            "forward" => self.history(1).await,
            "reload" => self.reload(args).await,
            "read" => self.read(args).await,
            "snapshot" => self.snapshot(args).await,
            "get" => self.get(args).await,
            "is" => self.is(args).await,
            "eval" => {
                let script = required(args, &["script", "expression", "expr"])?;
                Ok(json!({ "value": self.eval_raw(script).await? }))
            }
            "click" => self.click(args, 1).await,
            "dblclick" => self.click(args, 2).await,
            "fill" => {
                let value = required(args, &["value", "text"])?;
                self.fill(&element().await?, value).await
            }
            "type" => self.type_into(args).await,
            "press" => self.press(args).await,
            "hover" => self.hover(&element().await?).await,
            "focus" => self.focus(&element().await?).await,
            "select" => self.select(&element().await?, args).await,
            "check" => self.set_checked(&element().await?, true).await,
            "uncheck" => self.set_checked(&element().await?, false).await,
            "scroll" => self.scroll(args).await,
            "scrollintoview" => self.scroll_into_view(&element().await?).await,
            "drag" => self.drag(args).await,
            "upload" => self.upload(args).await,
            "mouse" => self.mouse_command(args).await,
            "keyboard" => self.keyboard(args).await,
            "computer" => self.computer(args).await,
            "find" => self.find(args).await,
            "wait" => self.wait(args).await,
            "highlight" => self.highlight(args).await,
            "screenshot" => self.screenshot(args).await,
            "pdf" => self.pdf(args).await,
            "download" => self.download(args).await,
            "diff" => self.diff(args).await,
            "cookies" => self.cookies(args).await,
            "storage" => self.storage(args).await,
            "network" => self.network(args).await,
            "headers" => self.headers(args).await,
            "set" => self.set(args).await,
            "clipboard" => self.clipboard(args).await,
            "state" => self.state(args).await,
            "tab" => self.tab(args).await,
            "frame" => self.frame(args).await,
            "trace" => self.trace(args).await,
            "profiler" => self.profiler(args).await,
            "vitals" => self.vitals().await,
            "a11y" => self.a11y().await,
            "webmcp" => self.webmcp(args).await,
            other => Err(VantaError::new(
                ErrorCode::UnsupportedByEngine,
                format!("command '{other}' is not a browser command"),
            )),
        }
    }
}

pub struct SessionContext {
    pub gate: Arc<EgressGate>,
    pub controls: Arc<SessionControls>,
    pub fs: JailedFs,
    pub displays: Arc<Displays>,
    pub profiles: Arc<ProfileDirs>,
}

enum Slot {
    Booting {
        reservation: u64,
        fencing_token: u64,

        done: watch::Receiver<()>,
    },
    Ready(Arc<BrowserSession>),
}

type Slots = Mutex<HashMap<String, Slot>>;

struct Reservation<'a> {
    slots: &'a Slots,
    session_id: String,
    id: u64,
    _done: watch::Sender<()>,
}

impl Reservation<'_> {
    fn holds(&self, slots: &HashMap<String, Slot>) -> bool {
        matches!(
            slots.get(&self.session_id),
            Some(Slot::Booting { reservation, .. }) if *reservation == self.id
        )
    }

    fn fulfil(self, session: Arc<BrowserSession>) -> Result<(), Arc<BrowserSession>> {
        let mut slots = self.slots.lock();
        if !self.holds(&slots) {
            return Err(session);
        }
        slots.insert(self.session_id.clone(), Slot::Ready(session));
        Ok(())
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut slots = self.slots.lock();
        if self.holds(&slots) {
            slots.remove(&self.session_id);
        }
    }
}

struct Engines {
    proxy: EgressProxy,
    launcher: Arc<TokioProcessLauncher>,
    pool: Arc<Pool>,
}

#[derive(Debug, Clone)]
pub struct BrowserLaunchConfig {
    pub engine: EngineKind,
    pub render_mode: RenderMode,
    pub display: Option<String>,
    pub no_sandbox: bool,

    pub warm_pool_min: usize,

    pub warm_pool_max: usize,

    pub screen_size: ScreenSize,
}

#[derive(Clone)]
pub struct SessionView {
    pub transport: Arc<dyn CdpTransport>,

    pub active_tab: watch::Receiver<Option<String>>,

    pub(crate) cdp_url: Arc<str>,
}

pub struct BrowserSessionManager {
    config: BrowserLaunchConfig,
    context: SessionContext,

    engines: Option<Engines>,
    slots: Slots,
    next_reservation: AtomicU64,
    stopping: AtomicBool,
}

impl BrowserSessionManager {
    pub fn new(
        config: BrowserLaunchConfig,
        locator: EngineLocator,
        context: SessionContext,
    ) -> Result<Self, VantaError> {
        let launcher = Arc::new(TokioProcessLauncher::new(locator));
        let proxy = EgressProxy::bind(Arc::clone(&context.gate))?;
        let mut manager = Self::new_mock(config, context);
        let max = match manager.config.render_mode {
            RenderMode::Headful => 0,
            RenderMode::Headless => manager.config.warm_pool_max,
        };
        let pools = if max == 0 {
            Vec::new()
        } else {
            let template = manager.launch_options(&manager.default_config(), &proxy, None);
            let min = manager.config.warm_pool_min.min(max);
            vec![WarmPoolConfig::new(template, min, max)]
        };
        let pool = WarmPoolManager::new(Arc::clone(&launcher), pools).or_else(|error| {
            tracing::warn!(%error, "browsers of this kind cannot be kept warm");
            WarmPoolManager::new(Arc::clone(&launcher), Vec::new())
        })?;
        manager.engines = Some(Engines {
            proxy,
            launcher,
            pool: Arc::new(pool),
        });
        Ok(manager)
    }

    pub fn new_mock(config: BrowserLaunchConfig, context: SessionContext) -> Self {
        Self {
            config,
            context,
            engines: None,
            slots: Mutex::default(),
            next_reservation: AtomicU64::new(1),
            stopping: AtomicBool::new(false),
        }
    }

    fn default_config(&self) -> SessionConfig {
        let mut viewport = Viewport::default();
        if self.config.render_mode == RenderMode::Headful {
            viewport.width = self.config.screen_size.width.into();
            viewport.height = self.config.screen_size.height.into();
        }
        SessionConfig {
            viewport,
            engine: self.config.engine,
            render_mode: self.config.render_mode,
            ..SessionConfig::default()
        }
    }

    fn launch_options(
        &self,
        config: &SessionConfig,
        proxy: &EgressProxy,
        profile_dir: Option<&Path>,
    ) -> LaunchOptions {
        let mut options = LaunchOptions::from(config);
        options.user_data_dir = profile_dir.map(Path::to_path_buf);

        options.proxy_url = Some(proxy.url());
        if options.engine == EngineKind::Chrome {
            options.extra_args.extend([
                "--proxy-bypass-list=<-loopback>".to_owned(),
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".to_owned(),
            ]);
            if options.render_mode == RenderMode::Headful {
                options.extra_args.push("--disable-infobars".to_owned());
            }
        }
        options.no_sandbox = self.config.no_sandbox;
        if options.display.is_none() {
            options.display.clone_from(&self.config.display);
        }
        options
    }

    pub(crate) fn start_pool_maintenance(self: &Arc<Self>) {
        let has_pool = self
            .engines
            .as_ref()
            .is_some_and(|engines| !engines.pool.pools().is_empty());
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if let Some(engines) = &self.engines
            && let Err(error) = engines.proxy.start()
        {
            tracing::error!(%error, "browsers will have no network");
        }
        if !has_pool {
            return;
        }
        let manager = Arc::downgrade(self);
        runtime.spawn(async move {
            loop {
                let Some(pool) = manager
                    .upgrade()
                    .filter(|manager| !manager.stopping.load(Ordering::Acquire))
                    .and_then(|manager| Some(Arc::clone(&manager.engines.as_ref()?.pool)))
                else {
                    return;
                };
                if let Err(error) = pool.maintain().await {
                    tracing::warn!(%error, "warm pool maintenance failed");
                }
                drop(pool);
                tokio::time::sleep(POOL_MAINTENANCE_INTERVAL).await;
            }
        });
    }

    pub fn warm_pool_stats(&self) -> WarmPoolStats {
        self.engines
            .as_ref()
            .and_then(|engines| engines.pool.stats().into_iter().next())
            .unwrap_or(WarmPoolStats {
                engine: self.config.engine,
                render_mode: self.config.render_mode,
                min_warm: 0,
                max_warm: 0,
                idle: 0,
                booting: 0,
                warm_hits: 0,
                cold_misses: 0,
                booted: 0,
                boot_failures: 0,
                returned: 0,
                recycled: 0,
                evicted: 0,
            })
    }

    pub fn canonical_id(&self, session_id: &str, node_name: &str) -> String {
        let slots = self.slots.lock();
        if slots.contains_key(session_id) {
            return session_id.to_owned();
        }
        if session_id != "default" && session_id != node_name {
            return session_id.to_owned();
        }
        let mut ids = slots.keys();
        match (ids.next(), ids.next()) {
            (Some(only), None) => only.clone(),
            _ => node_name.to_owned(),
        }
    }

    pub fn kind_of(&self, session_id: &str) -> Option<(RenderMode, EngineKind)> {
        match self.slots.lock().get(session_id)? {
            Slot::Ready(session) => Some((session.config.render_mode, session.config.engine)),
            Slot::Booting { .. } => None,
        }
    }

    pub fn available_engines(&self) -> Vec<EngineKind> {
        let speaks_cdp = |engine: &EngineKind| {
            build_launch_plan(LaunchOptions::for_engine(*engine))
                .is_ok_and(|plan| plan.protocol() == ControlProtocol::Cdp)
        };
        let mut engines: Vec<EngineKind> = self
            .engines
            .as_ref()
            .map(|engines| engines.launcher.locator.available())
            .unwrap_or_default();
        engines.retain(speaks_cdp);
        if engines.is_empty() {
            engines.push(self.config.engine);
        }
        engines
    }

    pub fn view(&self, session_id: &str) -> Option<SessionView> {
        match self.slots.lock().get(session_id)? {
            Slot::Ready(session) => Some(SessionView {
                transport: Arc::clone(&session.transport),
                active_tab: session.active.subscribe(),
                cdp_url: Arc::clone(&session.live.as_ref()?.cdp_url),
            }),
            Slot::Booting { .. } => None,
        }
    }

    pub async fn create_session(
        &self,
        session_id: String,
        config: SessionConfig,
        fencing_token: u64,
    ) -> Result<bool, VantaError> {
        self.ensure_session(session_id, config, fencing_token)
            .await
            .map(|_| true)
    }

    async fn ensure_session(
        &self,
        session_id: String,
        config: SessionConfig,
        fencing_token: u64,
    ) -> Result<Arc<BrowserSession>, VantaError> {
        let (reservation, dead) = loop {
            let mut boot = {
                let mut slots = self.slots.lock();
                if self.stopping.load(Ordering::Acquire) {
                    return Err(not_ready("the node is shutting down"));
                }
                let dead = match slots.get(&session_id) {
                    Some(Slot::Booting {
                        fencing_token: held,
                        done,
                        ..
                    }) => {
                        check_fencing(fencing_token, *held)?;
                        Err(done.clone())
                    }
                    Some(Slot::Ready(session)) => {
                        session.check_fencing(fencing_token)?;
                        if session.is_alive() {
                            session
                                .fencing_token
                                .fetch_max(fencing_token, Ordering::AcqRel);
                            return Ok(Arc::clone(session));
                        }
                        Ok(Some(Arc::clone(session)))
                    }
                    None => Ok(None),
                };
                match dead {
                    Err(done) => done,
                    Ok(dead) => {
                        let id = self.next_reservation.fetch_add(1, Ordering::Relaxed);
                        let (tx, done) = watch::channel(());
                        slots.insert(
                            session_id.clone(),
                            Slot::Booting {
                                reservation: id,
                                fencing_token,
                                done,
                            },
                        );
                        let reservation = Reservation {
                            slots: &self.slots,
                            session_id,
                            id,
                            _done: tx,
                        };
                        break (reservation, dead);
                    }
                }
            };

            let _ = boot.changed().await;
        };
        if let Some(dead) = dead {
            dead.shutdown(self.pool()).await;
        }
        let session = self
            .boot(&reservation.session_id, config, fencing_token)
            .await?;
        let session = Arc::new(session);
        match reservation.fulfil(Arc::clone(&session)) {
            Ok(()) => Ok(session),
            Err(session) => {
                session.shutdown(self.pool()).await;
                Err(not_ready("the session was closed while it was starting"))
            }
        }
    }

    fn pool(&self) -> Option<&Pool> {
        self.engines.as_ref().map(|engines| &*engines.pool)
    }

    async fn lease(
        &self,
        session_id: &str,
        config: &SessionConfig,
        fencing_token: u64,
    ) -> Result<Leases, VantaError> {
        let display = match config.render_mode {
            RenderMode::Headful => Some(self.context.displays.claim(session_id).await?),
            RenderMode::Headless => None,
        };
        let profile = match config.profile.clone() {
            Some(name) => {
                let (dirs, mode) = (Arc::clone(&self.context.profiles), config.profile_mode);
                let claim =
                    tokio::task::spawn_blocking(move || dirs.claim(&name, mode, fencing_token));
                Some(claim.await.map_err(|error| {
                    VantaError::with_detail(
                        ErrorCode::Internal,
                        "profile worker failed",
                        error.to_string(),
                    )
                })??)
            }
            None => None,
        };
        Ok(Leases {
            control: Some(self.context.controls.gate(session_id)),
            display,
            profile,
            proxy: None,
        })
    }

    async fn boot(
        &self,
        session_id: &str,
        mut config: SessionConfig,
        fencing_token: u64,
    ) -> Result<BrowserSession, VantaError> {
        let upstream = config.proxy_url.as_deref().map(UpstreamProxy::parse);
        let upstream = upstream.transpose()?;

        config.proxy_url = upstream.as_ref().map(UpstreamProxy::redacted);
        let mut leases = self.lease(session_id, &config, fencing_token).await?;
        let Some(engines) = &self.engines else {
            return BrowserSession::mock(&self.context, config, fencing_token, leases).await;
        };
        engines.proxy.start()?;
        if let Some(upstream) = upstream {
            self.context
                .gate
                .check_destination(&upstream.policy_url())
                .await?;
            let proxy = EgressProxy::bind_via(Arc::clone(&self.context.gate), upstream)?;
            proxy.start()?;
            leases.proxy = Some(proxy);
        }
        let profile_dir = leases.profile.as_ref().map(ProfileClaim::dir);
        let proxy = leases.proxy.as_ref().unwrap_or(&engines.proxy);
        let options = self.launch_options(&config, proxy, profile_dir);
        if build_launch_plan(options.clone())?.protocol() != ControlProtocol::Cdp {
            return Err(VantaError::new(
                ErrorCode::UnsupportedByEngine,
                format!("{} does not speak CDP", options.engine),
            ));
        }
        let engine = engines
            .pool
            .acquire(&options)?
            .into_slot(&*engines.launcher)
            .await
            .map_err(|error| match error.code {
                ErrorCode::NotFound => VantaError {
                    code: ErrorCode::NotReady,
                    ..error
                },
                _ => error,
            })?;
        let session =
            BrowserSession::connect(engine, &self.context, config, fencing_token, leases).await?;
        if !engines.pool.pools().is_empty() {
            let pool = Arc::clone(&engines.pool);
            tokio::spawn(async move {
                if let Err(error) = pool.maintain().await {
                    tracing::warn!(%error, "could not refill the warm pool");
                }
            });
        }
        Ok(session)
    }

    pub async fn close_session(
        &self,
        session_id: &str,
        fencing_token: u64,
    ) -> Result<(), VantaError> {
        let removed = {
            let mut slots = self.slots.lock();
            match slots.get(session_id) {
                Some(Slot::Ready(session)) => session.check_fencing(fencing_token)?,
                Some(Slot::Booting {
                    fencing_token: held,
                    ..
                }) => check_fencing(fencing_token, *held)?,
                None => {}
            }
            slots.remove(session_id)
        };
        match removed {
            Some(Slot::Ready(session)) => {
                session.shutdown(self.pool()).await;
                Ok(())
            }
            Some(Slot::Booting { .. }) => Ok(()),
            None => Err(VantaError::new(
                ErrorCode::NotFound,
                format!("browser session '{session_id}' not found"),
            )),
        }
    }

    pub async fn shutdown_all(&self) {
        let removed: Vec<Slot> = {
            let mut slots = self.slots.lock();
            self.stopping.store(true, Ordering::Release);
            slots.drain().map(|(_, slot)| slot).collect()
        };

        if let Some(pool) = self.pool()
            && let Err(error) = pool.close().await
        {
            tracing::warn!(%error, "warm pool did not shut down cleanly");
        }
        join_all(removed.into_iter().map(|slot| async {
            if let Slot::Ready(session) = slot {
                session.shutdown(self.pool()).await;
            }
        }))
        .await;
    }

    pub async fn active_session_count(&self) -> usize {
        self.session_count()
    }

    pub(crate) fn session_count(&self) -> usize {
        self.slots.lock().len()
    }

    pub fn list_sessions(&self) -> Vec<Value> {
        let slots = self.slots.lock();
        let mut ids: Vec<&String> = slots.keys().collect();
        ids.sort();
        ids.into_iter()
            .map(|id| match &slots[id] {
                Slot::Booting { .. } => json!({ "id": id, "state": "starting" }),
                Slot::Ready(session) => json!({
                    "id": id,
                    "state": if session.is_alive() { "running" } else { "crashed" },
                    "engine": session.config.engine,
                    "render_mode": session.config.render_mode,

                    "proxy_url": session.config.proxy_url,
                }),
            })
            .collect()
    }

    async fn running(&self, session_id: &str) -> Option<Arc<BrowserSession>> {
        loop {
            let mut done = match self.slots.lock().get(session_id)? {
                Slot::Ready(session) => return Some(Arc::clone(session)),
                Slot::Booting { done, .. } => done.clone(),
            };
            let _ = done.changed().await;
        }
    }

    pub async fn execute_command(
        &self,
        command: &str,
        args: &Value,
        session_id: &str,
        timeout_ms: u64,
    ) -> Result<Value, VantaError> {
        let timeout_ms = if timeout_ms == 0 {
            DEFAULT_CDP_TIMEOUT_MS
        } else {
            timeout_ms
        };
        if command == "close" {
            return match self.close_session(session_id, 0).await {
                Ok(()) => Ok(json!({ "closed": true, "session_id": session_id })),
                Err(error) if error.code == ErrorCode::NotFound => Err(not_ready(format!(
                    "browser session '{session_id}' is not running"
                ))),
                Err(error) => Err(error),
            };
        }
        if !args.is_object() && !args.is_null() {
            return Err(invalid("command arguments must be a JSON object"));
        }
        let session = if command == "open" {
            self.context
                .gate
                .policy()
                .check_url(required(args, &["url"])?)?;
            self.ensure_session(session_id.to_owned(), self.default_config(), 0)
                .await?
        } else {
            match self.running(session_id).await {
                Some(session) => session,
                None if self.engines.is_none() => {
                    self.ensure_session(session_id.to_owned(), self.default_config(), 0)
                        .await?
                }
                None => {
                    return Err(not_ready(format!(
                        "browser session '{session_id}' is not running; call create_session or open first"
                    )));
                }
            }
        };
        if !session.is_alive() {
            return Err(VantaError::new(
                ErrorCode::TargetCrashed,
                "the browser is gone; open a page to start a new one",
            ));
        }
        session.execute(command, args, timeout_ms).await
    }
}
