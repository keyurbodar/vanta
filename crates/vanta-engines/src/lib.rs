#![forbid(unsafe_code)]

mod discovery;
mod engines;
mod escalation;
mod launcher;
mod plan;
mod pool;
mod probe;
mod wire;

#[cfg(test)]
mod real_engine_tests;

pub use discovery::{EngineLocator, resolve_engine};
pub use escalation::{
    CdpStep, Completion, EscalationPlan, build_escalation_plan, build_export_steps,
    build_hydration_steps, parse_exported_state,
};
pub use launcher::{
    EngineEndpoint, EngineLauncher, EngineProcess, LaunchedEngine, TokioEngineProcess,
    TokioProcessLauncher,
};
pub use plan::{ControlProtocol, LaunchOptions, LaunchPlan, ProfileFile, build_launch_plan};
pub use pool::{
    Acquisition, ReleaseOutcome, SlotUse, WarmPool, WarmPoolConfig, WarmPoolManager, WarmPoolStats,
    WarmSlot,
};
pub use probe::{
    CdpVersion, ProbeConfig, fetch_bidi_status, fetch_cdp_version, wait_for_bidi, wait_for_cdp,
};
