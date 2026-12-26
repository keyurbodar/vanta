use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{OwnedRwLockReadGuard, RwLock};
use vanta_node_sys::{ControlGate, ControlSnapshot};
use vanta_proto::{ControlMode, ErrorCode, VantaError};
use vanta_telemetry::TelemetrySession;
use vanta_webrtc::ControlPlane;

const SETTLE: Duration = Duration::from_secs(1);

pub struct UnifiedControl {
    gate: Arc<ControlGate>,

    in_flight: Arc<RwLock<()>>,

    viewer_generation: Mutex<Option<u64>>,
}

pub struct AgentTurn {
    _in_flight: OwnedRwLockReadGuard<()>,
}

impl UnifiedControl {
    pub fn new(
        session_id: impl Into<String>,
        initial_mode: ControlMode,
        telemetry: Arc<TelemetrySession>,
    ) -> Self {
        Self {
            gate: Arc::new(ControlGate::with_telemetry(
                session_id,
                initial_mode,
                telemetry,
            )),
            in_flight: Arc::default(),
            viewer_generation: Mutex::new(None),
        }
    }

    pub fn gate(&self) -> &Arc<ControlGate> {
        &self.gate
    }

    pub fn mode(&self) -> ControlMode {
        self.gate.mode()
    }

    pub fn is_read_only(&self) -> bool {
        self.gate.is_read_only()
    }

    pub fn snapshot(&self) -> ControlSnapshot {
        self.gate.snapshot()
    }

    pub fn check_agent_action(&self) -> Result<(), VantaError> {
        self.gate.check_agent_action()
    }

    pub async fn agent_turn(&self) -> Result<AgentTurn, VantaError> {
        let in_flight = Arc::clone(&self.in_flight).read_owned().await;
        self.admit(in_flight)
    }

    pub fn try_agent_turn(&self) -> Result<AgentTurn, VantaError> {
        let in_flight = Arc::clone(&self.in_flight).try_read_owned().map_err(|_| {
            VantaError::new(
                ErrorCode::HumanTakeoverActive,
                "agent action blocked: a human is taking control",
            )
        })?;
        self.admit(in_flight)
    }

    fn admit(&self, in_flight: OwnedRwLockReadGuard<()>) -> Result<AgentTurn, VantaError> {
        self.gate.check_agent_action()?;
        Ok(AgentTurn {
            _in_flight: in_flight,
        })
    }

    pub async fn take_over(&self) -> Result<ControlSnapshot, VantaError> {
        self.acquire_human_control()?;
        self.settle().await;
        Ok(self.gate.snapshot())
    }

    pub(crate) async fn settle(&self) {
        if tokio::time::timeout(SETTLE, self.in_flight.write())
            .await
            .is_err()
        {
            tracing::warn!("the browser is still handling input sent before the takeover");
        }
    }

    pub fn acquire_human_control(&self) -> Result<ControlSnapshot, VantaError> {
        let mut viewer_generation = self.viewer_generation.lock();
        self.gate.acquire_human_control()?;
        *viewer_generation = None;
        Ok(self.gate.snapshot())
    }

    pub fn acquire_from_viewer(&self) -> Result<u64, VantaError> {
        let mut viewer_generation = self.viewer_generation.lock();
        let before = self.gate.generation();
        let generation = self.gate.acquire_human_control()?;
        if generation != before {
            *viewer_generation = Some(generation);
        }
        Ok(generation)
    }

    pub fn release_human_control(&self) -> Result<ControlSnapshot, VantaError> {
        let mut viewer_generation = self.viewer_generation.lock();
        self.gate.release_human_control()?;
        *viewer_generation = None;
        Ok(self.gate.snapshot())
    }

    pub fn release_from_viewer(&self, acquired: u64) -> bool {
        let mut viewer_generation = self.viewer_generation.lock();
        let released = *viewer_generation == Some(acquired)
            && self.gate.generation() == acquired
            && self.gate.is_human_control()
            && self.gate.release_human_control().is_ok();
        if released {
            *viewer_generation = None;
        }
        released
    }

    pub(crate) fn session_closed(&self) {
        let viewer_generation = self.viewer_generation.lock();
        if viewer_generation.is_none() && self.gate.is_human_control() {
            let _ = self.gate.release_human_control();
        }
    }

    pub fn lock_read_only(&self) -> ControlSnapshot {
        let mut viewer_generation = self.viewer_generation.lock();
        self.gate.lock_read_only();
        *viewer_generation = None;
        self.gate.snapshot()
    }
}

pub(crate) struct ViewerControl {
    session: Arc<UnifiedControl>,

    acquired: AtomicU64,
}

impl ViewerControl {
    pub(crate) fn new(session: Arc<UnifiedControl>) -> Self {
        Self {
            session,
            acquired: AtomicU64::new(0),
        }
    }

    pub(crate) async fn take_over(&self) -> Result<(), VantaError> {
        self.acquire_human_control()?;
        self.session.settle().await;
        Ok(())
    }
}

impl ControlPlane for ViewerControl {
    fn mode(&self) -> ControlMode {
        self.session.mode()
    }

    fn acquire_human_control(&self) -> Result<(), VantaError> {
        let generation = self.session.acquire_from_viewer()?;
        self.acquired.fetch_max(generation, Ordering::AcqRel);
        Ok(())
    }

    fn release_human_control(&self) {
        let acquired = self.acquired.load(Ordering::Acquire);
        self.session.release_from_viewer(acquired);
    }

    fn lock_read_only(&self) {
        self.session.lock_read_only();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanta_telemetry::TelemetryConfig;

    fn control() -> UnifiedControl {
        let telemetry = Arc::new(TelemetrySession::new(TelemetryConfig::default()));
        UnifiedControl::new("s", ControlMode::AgentActive, telemetry)
    }

    #[tokio::test]
    async fn a_takeover_waits_for_input_under_way_and_stops_the_next() {
        let control = Arc::new(control());
        let turn = control.agent_turn().await.unwrap();
        let taker = Arc::clone(&control);
        let takeover = tokio::spawn(async move { taker.take_over().await });
        while control.mode() == ControlMode::AgentActive {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!takeover.is_finished());
        drop(turn);
        let snapshot = takeover.await.unwrap().unwrap();
        assert_eq!(snapshot.mode, ControlMode::HumanControl);
        let refused = control.agent_turn().await.err().unwrap();
        assert_eq!(refused.code, ErrorCode::HumanTakeoverActive);

        let viewers = ViewerControl::new(Arc::clone(&control));
        assert_eq!(viewers.mode(), ControlMode::HumanControl);
        control.release_human_control().unwrap();
        assert_eq!(control.gate().mode(), ControlMode::AgentActive);
        control.gate().lock_read_only();
        assert_eq!(viewers.mode(), ControlMode::ReadOnlyLocked);
        assert!(control.take_over().await.is_err());
    }

    #[tokio::test]
    async fn a_second_turn_is_refused_rather_than_waited_for_during_a_takeover() {
        let control = Arc::new(control());
        let first = control.agent_turn().await.unwrap();
        let second = control.try_agent_turn().unwrap();
        drop(second);
        let taker = Arc::clone(&control);
        let takeover = tokio::spawn(async move { taker.take_over().await });
        while control.mode() == ControlMode::AgentActive {
            tokio::task::yield_now().await;
        }
        let refused = control.try_agent_turn().err().unwrap();
        assert_eq!(refused.code, ErrorCode::HumanTakeoverActive);
        drop(first);
        takeover.await.unwrap().unwrap();
    }

    #[test]
    fn viewers_give_back_only_the_control_they_took() {
        let control = Arc::new(control());
        let viewers = ViewerControl::new(Arc::clone(&control));
        let human = || control.mode() == ControlMode::HumanControl;

        viewers.acquire_human_control().unwrap();
        viewers.release_human_control();
        assert!(!human());

        viewers.acquire_human_control().unwrap();
        control.acquire_human_control().unwrap();
        viewers.release_human_control();
        assert!(human());
        viewers.acquire_human_control().unwrap();
        viewers.release_human_control();
        assert!(human());
        control.release_human_control().unwrap();

        let stale = control.acquire_from_viewer().unwrap();
        control.release_human_control().unwrap();
        let current = control.acquire_from_viewer().unwrap();
        assert!(!control.release_from_viewer(stale));
        assert!(human());

        control.session_closed();
        assert!(human());
        assert!(control.release_from_viewer(current));
        control.acquire_human_control().unwrap();
        control.session_closed();
        assert!(!human());

        let acquired = control.acquire_from_viewer().unwrap();
        control.lock_read_only();
        assert!(!control.release_from_viewer(acquired));
        assert!(control.is_read_only());
    }
}
