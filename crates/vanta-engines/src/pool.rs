use crate::launcher::{EngineEndpoint, EngineLauncher, EngineProcess, LaunchedEngine};
use crate::plan::{LaunchOptions, LaunchPlan, build_launch_plan, invalid};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::task::JoinSet;
use tokio::time::Instant;
use vanta_proto::{EngineKind, ErrorCode, RenderMode, VantaError};

#[derive(Debug, Clone, PartialEq)]
pub struct WarmPoolConfig {
    pub template: LaunchOptions,

    pub min_warm: usize,

    pub max_warm: usize,

    pub max_idle: Duration,
}

impl WarmPoolConfig {
    pub fn new(template: LaunchOptions, min_warm: usize, max_warm: usize) -> Self {
        Self {
            template,
            min_warm,
            max_warm,
            max_idle: Duration::from_secs(15 * 60),
        }
    }
}

#[derive(Debug)]
pub struct WarmSlot<P> {
    id: u64,
    options: LaunchOptions,
    ready_since: Instant,
    pub endpoint: EngineEndpoint,
    pub process: P,
}

impl<P> WarmSlot<P> {
    fn new(options: LaunchOptions, engine: LaunchedEngine<P>) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            options,
            ready_since: Instant::now(),
            endpoint: engine.endpoint,
            process: engine.process,
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn engine(&self) -> EngineKind {
        self.options.engine
    }

    pub fn render_mode(&self) -> RenderMode {
        self.options.render_mode
    }
}

#[derive(Debug)]
pub enum Acquisition<P> {
    Warm(WarmSlot<P>),

    Cold(LaunchPlan),
}

impl<P: EngineProcess> Acquisition<P> {
    pub fn is_warm(&self) -> bool {
        matches!(self, Self::Warm(_))
    }

    pub async fn into_slot<L>(self, launcher: &L) -> Result<WarmSlot<P>, VantaError>
    where
        L: EngineLauncher<Process = P>,
    {
        match self {
            Self::Warm(slot) => Ok(slot),
            Self::Cold(plan) => {
                let engine = launcher.launch(&plan).await?;
                Ok(WarmSlot::new(plan.options().clone(), engine))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotUse {
    Pristine,
    Used,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseOutcome {
    Returned,

    Recycled,

    Discarded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarmPoolStats {
    pub engine: EngineKind,
    pub render_mode: RenderMode,
    pub min_warm: usize,
    pub max_warm: usize,
    pub idle: usize,
    pub booting: usize,
    pub warm_hits: u64,
    pub cold_misses: u64,
    pub booted: u64,
    pub boot_failures: u64,
    pub returned: u64,
    pub recycled: u64,

    pub evicted: u64,
}

#[derive(Debug)]
struct State<P> {
    idle: VecDeque<WarmSlot<P>>,

    retired: Vec<WarmSlot<P>>,
    closed: bool,
    booting: usize,
    warm_hits: u64,
    cold_misses: u64,
    booted: u64,
    boot_failures: u64,
    returned: u64,
    recycled: u64,
    evicted: u64,
}

#[derive(Debug)]
struct Inner<L: EngineLauncher> {
    launcher: Arc<L>,
    config: WarmPoolConfig,
    plan: LaunchPlan,
    state: Mutex<State<L::Process>>,
}

impl<L: EngineLauncher> Inner<L> {
    fn state(&self) -> MutexGuard<'_, State<L::Process>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_fresh(&self, slot: &mut WarmSlot<L::Process>) -> bool {
        slot.ready_since.elapsed() < self.config.max_idle && slot.process.is_alive()
    }
}

#[derive(Debug)]
pub struct WarmPool<L: EngineLauncher> {
    inner: Arc<Inner<L>>,
}

impl<L: EngineLauncher> Clone for WarmPool<L> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

struct Booting<L: EngineLauncher> {
    inner: Arc<Inner<L>>,
    settled: bool,
}

impl<L: EngineLauncher> Booting<L> {
    fn settle(&mut self) -> MutexGuard<'_, State<L::Process>> {
        self.settled = true;
        let mut state = self.inner.state();
        state.booting -= 1;
        state
    }
}

impl<L: EngineLauncher> Drop for Booting<L> {
    fn drop(&mut self) {
        if !self.settled {
            self.inner.state().booting -= 1;
        }
    }
}

impl<L: EngineLauncher> WarmPool<L> {
    pub fn new(launcher: Arc<L>, config: WarmPoolConfig) -> Result<Self, VantaError> {
        let template = &config.template;
        if config.max_warm == 0 || config.min_warm > config.max_warm {
            return Err(invalid(
                "warm pool needs 0 <= min_warm <= max_warm, max_warm > 0",
            ));
        }
        if template.debug_port != 0 || template.user_data_dir.is_some() {
            return Err(invalid(
                "warm slots cannot share a debugging port or profile directory",
            ));
        }
        if template.render_mode == RenderMode::Headful && config.max_warm > 1 {
            return Err(invalid(
                "headful slots would overlap on one X display; use one pool of one slot per display",
            ));
        }
        let plan = build_launch_plan(template.clone())?;
        Ok(Self {
            inner: Arc::new(Inner {
                launcher,
                config,
                plan,
                state: Mutex::new(State {
                    idle: VecDeque::new(),
                    retired: Vec::new(),
                    closed: false,
                    booting: 0,
                    warm_hits: 0,
                    cold_misses: 0,
                    booted: 0,
                    boot_failures: 0,
                    returned: 0,
                    recycled: 0,
                    evicted: 0,
                }),
            }),
        })
    }

    pub fn config(&self) -> &WarmPoolConfig {
        &self.inner.config
    }

    pub fn acquire(&self) -> Result<Acquisition<L::Process>, VantaError> {
        let mut state = self.inner.state();
        if state.closed {
            return Err(closed());
        }
        while let Some(mut slot) = state.idle.pop_front() {
            if self.inner.is_fresh(&mut slot) {
                state.warm_hits += 1;
                return Ok(Acquisition::Warm(slot));
            }
            state.evicted += 1;
            state.retired.push(slot);
        }
        state.cold_misses += 1;
        Ok(Acquisition::Cold(self.inner.plan.clone()))
    }

    pub async fn fill(&self) -> Result<usize, VantaError> {
        self.prewarm(self.inner.config.min_warm).await
    }

    pub async fn prewarm(&self, target: usize) -> Result<usize, VantaError> {
        let target = target.min(self.inner.config.max_warm);
        let mut boots = JoinSet::new();
        {
            let mut state = self.inner.state();
            if state.closed {
                return Err(closed());
            }
            let missing = target.saturating_sub(state.idle.len() + state.booting);
            state.booting += missing;
            drop(state);
            for _ in 0..missing {
                let claim = Booting {
                    inner: Arc::clone(&self.inner),
                    settled: false,
                };
                boots.spawn(boot(claim));
            }
        }
        let mut added = 0;
        let mut first_error = None;
        while let Some(joined) = boots.join_next().await {
            let result = joined.unwrap_or_else(|error| {
                Err(VantaError::new(
                    ErrorCode::Internal,
                    format!("warm boot task failed: {error}"),
                ))
            });
            match result {
                Ok(()) => added += 1,
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }
        first_error.map_or(Ok(added), Err)
    }

    pub async fn release_or_recycle(
        &self,
        mut slot: WarmSlot<L::Process>,
        slot_use: SlotUse,
    ) -> Result<ReleaseOutcome, VantaError> {
        if slot_use == SlotUse::Pristine
            && slot.options == self.inner.config.template
            && self.inner.is_fresh(&mut slot)
        {
            let mut state = self.inner.state();
            if !state.closed && state.idle.len() + state.booting < self.inner.config.max_warm {
                let at = state
                    .idle
                    .partition_point(|other| other.ready_since <= slot.ready_since);
                state.idle.insert(at, slot);
                state.returned += 1;
                return Ok(ReleaseOutcome::Returned);
            }
        }
        slot.process.shutdown().await?;
        if self.inner.state().closed || self.fill().await? == 0 {
            return Ok(ReleaseOutcome::Discarded);
        }
        self.inner.state().recycled += 1;
        Ok(ReleaseOutcome::Recycled)
    }

    pub async fn evict_expired(&self) -> Result<usize, VantaError> {
        let doomed = {
            let mut state = self.inner.state();
            let mut doomed = std::mem::take(&mut state.retired);
            for mut slot in std::mem::take(&mut state.idle) {
                if self.inner.is_fresh(&mut slot) {
                    state.idle.push_back(slot);
                } else {
                    state.evicted += 1;
                    doomed.push(slot);
                }
            }
            doomed
        };
        let count = doomed.len();
        shutdown_all(doomed).await?;
        Ok(count)
    }

    pub async fn maintain(&self) -> Result<(), VantaError> {
        let evicted = self.evict_expired().await;
        self.fill().await?;
        evicted.map(drop)
    }

    pub fn stats(&self) -> WarmPoolStats {
        let config = &self.inner.config;
        let state = self.inner.state();
        WarmPoolStats {
            engine: config.template.engine,
            render_mode: config.template.render_mode,
            min_warm: config.min_warm,
            max_warm: config.max_warm,
            idle: state.idle.len(),
            booting: state.booting,
            warm_hits: state.warm_hits,
            cold_misses: state.cold_misses,
            booted: state.booted,
            boot_failures: state.boot_failures,
            returned: state.returned,
            recycled: state.recycled,
            evicted: state.evicted,
        }
    }

    pub async fn close(&self) -> Result<(), VantaError> {
        let slots = {
            let mut state = self.inner.state();
            state.closed = true;
            let mut slots = std::mem::take(&mut state.retired);
            slots.extend(std::mem::take(&mut state.idle));
            slots
        };
        shutdown_all(slots).await
    }
}

async fn boot<L: EngineLauncher>(mut claim: Booting<L>) -> Result<(), VantaError> {
    let inner = Arc::clone(&claim.inner);
    let launched = inner.launcher.launch(&inner.plan).await;
    let slot = {
        let mut state = claim.settle();
        let engine = launched.inspect_err(|_| state.boot_failures += 1)?;
        state.booted += 1;
        let slot = WarmSlot::new(inner.config.template.clone(), engine);
        if !state.closed {
            state.idle.push_back(slot);
            return Ok(());
        }
        slot
    };
    slot.process.shutdown().await?;
    Err(closed())
}

async fn shutdown_all<P: EngineProcess>(slots: Vec<WarmSlot<P>>) -> Result<(), VantaError> {
    let mut tasks = JoinSet::new();
    for slot in slots {
        tasks.spawn(slot.process.shutdown());
    }
    let mut outcome = Ok(());
    while let Some(joined) = tasks.join_next().await {
        let result = joined.unwrap_or_else(|error| {
            Err(VantaError::new(
                ErrorCode::Internal,
                format!("shutdown task failed: {error}"),
            ))
        });
        outcome = outcome.and(result);
    }
    outcome
}

fn closed() -> VantaError {
    VantaError::new(ErrorCode::NotReady, "warm pool is closed")
}

#[derive(Debug)]
pub struct WarmPoolManager<L: EngineLauncher> {
    launcher: Arc<L>,
    pools: Vec<WarmPool<L>>,
}

impl<L: EngineLauncher> WarmPoolManager<L> {
    pub fn new(launcher: Arc<L>, configs: Vec<WarmPoolConfig>) -> Result<Self, VantaError> {
        let mut pools: Vec<WarmPool<L>> = Vec::with_capacity(configs.len());
        for config in configs {
            if pools
                .iter()
                .any(|pool| pool.config().template == config.template)
            {
                return Err(VantaError::new(
                    ErrorCode::AlreadyExists,
                    "two warm pools have the same launch options",
                ));
            }
            pools.push(WarmPool::new(Arc::clone(&launcher), config)?);
        }
        Ok(Self { launcher, pools })
    }

    pub fn launcher(&self) -> &L {
        &self.launcher
    }

    pub fn pools(&self) -> &[WarmPool<L>] {
        &self.pools
    }

    fn pool_for(&self, options: &LaunchOptions) -> Option<&WarmPool<L>> {
        self.pools
            .iter()
            .find(|pool| pool.config().template == *options)
    }

    pub fn acquire(&self, options: &LaunchOptions) -> Result<Acquisition<L::Process>, VantaError> {
        match self.pool_for(options) {
            Some(pool) => pool.acquire(),
            None => Ok(Acquisition::Cold(build_launch_plan(options.clone())?)),
        }
    }

    pub async fn release_or_recycle(
        &self,
        slot: WarmSlot<L::Process>,
        slot_use: SlotUse,
    ) -> Result<ReleaseOutcome, VantaError> {
        match self.pool_for(&slot.options) {
            Some(pool) => pool.release_or_recycle(slot, slot_use).await,
            None => {
                slot.process.shutdown().await?;
                Ok(ReleaseOutcome::Discarded)
            }
        }
    }

    pub async fn maintain(&self) -> Result<(), VantaError> {
        let mut outcome = Ok(());
        for pool in &self.pools {
            outcome = outcome.and(pool.maintain().await);
        }
        outcome
    }

    pub fn stats(&self) -> Vec<WarmPoolStats> {
        self.pools.iter().map(WarmPool::stats).collect()
    }

    pub async fn close(&self) -> Result<(), VantaError> {
        let mut outcome = Ok(());
        for pool in &self.pools {
            outcome = outcome.and(pool.close().await);
        }
        outcome
    }
}
