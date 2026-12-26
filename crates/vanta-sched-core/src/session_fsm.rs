use serde::{Deserialize, Serialize};
use vanta_proto::{ControlMode, EngineKind, ErrorCode, RenderMode, SessionState, VantaError};

pub const WARM_CLAIM_BUDGET_MS: u64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ViewerAccess {
    ReadOnly,
    Writable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InputSource {
    Agent,
    Viewer(ViewerAccess),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EscalationStep {
    AcquiringTarget,
    Hydrating,
    Verifying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Event {
    ClaimWarmSlot {
        engine: EngineKind,
        render_mode: RenderMode,
        read_only: bool,
        elapsed_ms: u64,
    },
    NodeAssigned,
    PlacementFailed,
    BootVerified,
    BootFailed,
    Attach,
    Input(InputSource),
    TakeControl(ViewerAccess),
    ReleaseControl(ViewerAccess),

    LockReadOnly,
    Escalate,
    EscalationTargetReady,
    EscalationHydrated,

    EscalationVerified,
    EscalationFailed,
    Hibernate,

    HibernateSynced,
    Resume,

    BrowserCrashed {
        engine: EngineKind,
    },
    Close,

    DrainComplete,
    CleanupComplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Effect {
    BindWarmSlot,
    ReportSlowWarmClaim { elapsed_ms: u64 },
    LaunchBrowser { engine: EngineKind },
    ReapBrowser { engine: EngineKind },
    DispatchInput { source: InputSource },
    ExportPortableState,

    AcquireEscalationTarget { engine: EngineKind },
    HydrateEscalationTarget,
    VerifyEscalationTarget,
    SwapRoute { from: EngineKind, to: EngineKind },
    SyncProfileDelta,
    FlushProfile,
    ReleaseProfileLease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Phase {
    WarmIdle,
    Allocating,
    Booting,
    Ready,
    Active,
    Escalating(EscalationStep),
    Hibernating,
    Hibernated,
    Draining,
    Closed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Session {
    phase: Phase,
    engine: EngineKind,
    render_mode: RenderMode,
    control: ControlMode,
}

const ESCALATION_SOURCE: EngineKind = EngineKind::BloodBrowser;
const ESCALATION_TARGET: EngineKind = EngineKind::Chrome;

impl Session {
    pub fn warm_slot(engine: EngineKind, render_mode: RenderMode) -> Self {
        Self {
            phase: Phase::WarmIdle,
            engine,
            render_mode,
            control: ControlMode::AgentActive,
        }
    }

    pub fn cold(engine: EngineKind, render_mode: RenderMode, read_only: bool) -> Self {
        Self {
            phase: Phase::Allocating,
            engine,
            render_mode,
            control: initial_control(read_only),
        }
    }

    pub fn state(&self) -> SessionState {
        match self.phase {
            Phase::WarmIdle => SessionState::WarmIdle,
            Phase::Allocating => SessionState::Allocating,
            Phase::Booting => SessionState::Booting,
            Phase::Ready => SessionState::Ready,
            Phase::Active => SessionState::Active,
            Phase::Escalating(_) => SessionState::Escalating,
            Phase::Hibernating => SessionState::Hibernating,
            Phase::Hibernated => SessionState::Hibernated,
            Phase::Draining => SessionState::Draining,
            Phase::Closed => SessionState::Closed,
            Phase::Failed => SessionState::Failed,
        }
    }

    pub fn engine(&self) -> EngineKind {
        self.engine
    }

    pub fn render_mode(&self) -> RenderMode {
        self.render_mode
    }

    pub fn control_mode(&self) -> ControlMode {
        self.control
    }

    pub fn escalation_step(&self) -> Option<EscalationStep> {
        match self.phase {
            Phase::Escalating(step) => Some(step),
            _ => None,
        }
    }

    pub fn apply(&mut self, event: Event) -> Result<Vec<Effect>, VantaError> {
        let (next, effects) = self.step(event)?;
        *self = next;
        Ok(effects)
    }

    pub fn step(&self, event: Event) -> Result<(Self, Vec<Effect>), VantaError> {
        match event {
            Event::Input(source) => self.input(source),
            Event::TakeControl(access) => self.set_control(access, ControlMode::HumanControl),
            Event::ReleaseControl(access) => self.set_control(access, ControlMode::AgentActive),
            Event::LockReadOnly => self.lock_read_only(),
            Event::BrowserCrashed { engine } => self.browser_crashed(engine),
            Event::Close => self.close(),
            _ => self.advance(event),
        }
    }

    fn advance(&self, event: Event) -> Result<(Self, Vec<Effect>), VantaError> {
        use EscalationStep::{AcquiringTarget, Hydrating, Verifying};

        let engine = self.engine;
        let (phase, effects) = match (self.phase, event) {
            (
                Phase::WarmIdle,
                Event::ClaimWarmSlot {
                    engine,
                    render_mode,
                    read_only,
                    elapsed_ms,
                },
            ) => return self.claim(engine, render_mode, read_only, elapsed_ms),
            (Phase::Allocating, Event::NodeAssigned) | (Phase::Hibernated, Event::Resume) => {
                (Phase::Booting, vec![Effect::LaunchBrowser { engine }])
            }
            (Phase::Allocating, Event::PlacementFailed) => (Phase::Failed, vec![]),
            (Phase::Booting, Event::BootVerified) => (Phase::Ready, vec![]),
            (Phase::Booting, Event::BootFailed) => (Phase::Failed, self.reap_all()),
            (Phase::Ready | Phase::Active, Event::Attach) => (Phase::Active, vec![]),
            (Phase::Active, Event::Escalate) => {
                if engine != ESCALATION_SOURCE {
                    return Err(VantaError::unsupported(engine, "escalation to chrome"));
                }
                (
                    Phase::Escalating(AcquiringTarget),
                    vec![
                        Effect::ExportPortableState,
                        Effect::AcquireEscalationTarget {
                            engine: ESCALATION_TARGET,
                        },
                    ],
                )
            }
            (Phase::Escalating(AcquiringTarget), Event::EscalationTargetReady) => (
                Phase::Escalating(Hydrating),
                vec![Effect::HydrateEscalationTarget],
            ),
            (Phase::Escalating(Hydrating), Event::EscalationHydrated) => (
                Phase::Escalating(Verifying),
                vec![Effect::VerifyEscalationTarget],
            ),
            (Phase::Escalating(Verifying), Event::EscalationVerified) => {
                let next = Self {
                    phase: Phase::Active,
                    engine: ESCALATION_TARGET,
                    ..*self
                };
                let effects = vec![
                    Effect::SwapRoute {
                        from: engine,
                        to: ESCALATION_TARGET,
                    },
                    Effect::ReapBrowser { engine },
                ];
                return Ok((next, effects));
            }
            (Phase::Escalating(_), Event::EscalationFailed) => return Ok(self.roll_back()),
            (Phase::Ready | Phase::Active, Event::Hibernate) => {
                let control = match self.control {
                    ControlMode::ReadOnlyLocked => ControlMode::ReadOnlyLocked,
                    ControlMode::AgentActive | ControlMode::HumanControl => {
                        ControlMode::AgentActive
                    }
                };
                let next = Self {
                    phase: Phase::Hibernating,
                    control,
                    ..*self
                };
                return Ok((next, vec![Effect::SyncProfileDelta]));
            }
            (Phase::Hibernating, Event::HibernateSynced) => {
                (Phase::Hibernated, vec![Effect::ReapBrowser { engine }])
            }
            (Phase::Draining, Event::DrainComplete) | (Phase::Failed, Event::CleanupComplete) => {
                (Phase::Closed, vec![Effect::ReleaseProfileLease])
            }
            _ => return Err(self.illegal(event)),
        };
        Ok((self.with_phase(phase), effects))
    }

    fn claim(
        &self,
        engine: EngineKind,
        render_mode: RenderMode,
        read_only: bool,
        elapsed_ms: u64,
    ) -> Result<(Self, Vec<Effect>), VantaError> {
        if engine != self.engine || render_mode != self.render_mode {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                format!(
                    "warm slot is {} {:?}, claim wants {engine} {render_mode:?}",
                    self.engine, self.render_mode
                ),
            ));
        }
        let mut effects = vec![Effect::BindWarmSlot];
        if elapsed_ms >= WARM_CLAIM_BUDGET_MS {
            effects.push(Effect::ReportSlowWarmClaim { elapsed_ms });
        }
        let next = Self {
            phase: Phase::Ready,
            control: initial_control(read_only),
            ..*self
        };
        Ok((next, effects))
    }

    fn input(&self, source: InputSource) -> Result<(Self, Vec<Effect>), VantaError> {
        if let InputSource::Viewer(access) = source {
            self.require_writable(access)?;
        }
        self.require_unlocked()?;
        if self.phase != Phase::Active {
            return Err(self.illegal(Event::Input(source)));
        }
        let control = match (source, self.control) {
            (InputSource::Agent, ControlMode::HumanControl) => {
                return Err(VantaError::new(
                    ErrorCode::HumanTakeoverActive,
                    "a human controls this session",
                ));
            }
            (InputSource::Agent, mode) => mode,

            (InputSource::Viewer(_), _) => ControlMode::HumanControl,
        };
        Ok((
            Self { control, ..*self },
            vec![Effect::DispatchInput { source }],
        ))
    }

    fn set_control(
        &self,
        access: ViewerAccess,
        control: ControlMode,
    ) -> Result<(Self, Vec<Effect>), VantaError> {
        self.require_writable(access)?;
        self.require_unlocked()?;
        if self.phase != Phase::Active {
            return Err(VantaError::new(
                ErrorCode::NotReady,
                format!("control cannot change in state {:?}", self.state()),
            ));
        }
        Ok((Self { control, ..*self }, vec![]))
    }

    fn lock_read_only(&self) -> Result<(Self, Vec<Effect>), VantaError> {
        match self.phase {
            Phase::WarmIdle | Phase::Draining | Phase::Closed | Phase::Failed => {
                Err(self.illegal(Event::LockReadOnly))
            }
            _ => Ok((
                Self {
                    control: ControlMode::ReadOnlyLocked,
                    ..*self
                },
                vec![],
            )),
        }
    }

    fn browser_crashed(&self, engine: EngineKind) -> Result<(Self, Vec<Effect>), VantaError> {
        if !self.browsers().any(|held| held == engine) {
            return Err(self.illegal(Event::BrowserCrashed { engine }));
        }
        if matches!(self.phase, Phase::Escalating(_)) && engine == ESCALATION_TARGET {
            return Ok(self.roll_back());
        }
        Ok((self.with_phase(Phase::Failed), self.reap_all()))
    }

    fn close(&self) -> Result<(Self, Vec<Effect>), VantaError> {
        let mut effects = match self.phase {
            Phase::Draining | Phase::Closed | Phase::Failed => {
                return Err(self.illegal(Event::Close));
            }
            Phase::WarmIdle | Phase::Allocating | Phase::Booting | Phase::Hibernated => vec![],
            Phase::Ready | Phase::Active | Phase::Escalating(_) | Phase::Hibernating => {
                vec![Effect::FlushProfile]
            }
        };
        effects.extend(self.reap_all());
        Ok((self.with_phase(Phase::Draining), effects))
    }

    fn browsers(&self) -> impl Iterator<Item = EngineKind> + use<> {
        let route = match self.phase {
            Phase::Allocating | Phase::Hibernated | Phase::Closed | Phase::Failed => None,
            _ => Some(self.engine),
        };
        let target = self.escalation_step().map(|_| ESCALATION_TARGET);
        route.into_iter().chain(target)
    }

    fn reap_all(&self) -> Vec<Effect> {
        self.browsers()
            .map(|engine| Effect::ReapBrowser { engine })
            .collect()
    }

    fn roll_back(&self) -> (Self, Vec<Effect>) {
        (
            self.with_phase(Phase::Active),
            vec![Effect::ReapBrowser {
                engine: ESCALATION_TARGET,
            }],
        )
    }

    fn with_phase(&self, phase: Phase) -> Self {
        Self { phase, ..*self }
    }

    fn require_unlocked(&self) -> Result<(), VantaError> {
        if self.control == ControlMode::ReadOnlyLocked {
            return Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                "session is locked read-only",
            ));
        }
        Ok(())
    }

    fn require_writable(&self, access: ViewerAccess) -> Result<(), VantaError> {
        if access == ViewerAccess::ReadOnly {
            return Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                "viewer link is read-only",
            ));
        }
        Ok(())
    }

    fn illegal(&self, event: Event) -> VantaError {
        VantaError::new(
            ErrorCode::NotReady,
            format!("{event:?} is not legal in state {:?}", self.state()),
        )
    }
}

fn initial_control(read_only: bool) -> ControlMode {
    if read_only {
        ControlMode::ReadOnlyLocked
    } else {
        ControlMode::AgentActive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(mut session: Session, events: &[Event]) -> Session {
        for event in events {
            session.apply(*event).unwrap();
        }
        session
    }

    fn active(engine: EngineKind) -> Session {
        run(
            Session::cold(engine, RenderMode::Headless, false),
            &[Event::NodeAssigned, Event::BootVerified, Event::Attach],
        )
    }

    fn claim(elapsed_ms: u64) -> Event {
        Event::ClaimWarmSlot {
            engine: EngineKind::Chrome,
            render_mode: RenderMode::Headful,
            read_only: false,
            elapsed_ms,
        }
    }

    #[test]
    fn warm_claim_is_one_step_and_happens_once() {
        let mut slot = Session::warm_slot(EngineKind::Chrome, RenderMode::Headful);
        assert_eq!(slot.apply(claim(49)).unwrap(), [Effect::BindWarmSlot]);
        assert_eq!(slot.state(), SessionState::Ready);
        assert_eq!(slot.apply(claim(1)).unwrap_err().code, ErrorCode::NotReady);
    }

    #[test]
    fn slow_warm_claim_succeeds_and_is_reported() {
        let mut slot = Session::warm_slot(EngineKind::Chrome, RenderMode::Headful);
        assert_eq!(
            slot.apply(claim(50)).unwrap(),
            [
                Effect::BindWarmSlot,
                Effect::ReportSlowWarmClaim { elapsed_ms: 50 }
            ]
        );
    }

    #[test]
    fn warm_claim_rejects_a_mismatched_slot() {
        for slot in [
            Session::warm_slot(EngineKind::Firefox, RenderMode::Headful),
            Session::warm_slot(EngineKind::Chrome, RenderMode::Headless),
        ] {
            let error = slot.step(claim(1)).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidArgument);
        }
    }

    #[test]
    fn escalation_swaps_the_route_before_reaping_the_source() {
        let mut session = run(
            active(EngineKind::BloodBrowser),
            &[
                Event::Escalate,
                Event::EscalationTargetReady,
                Event::EscalationHydrated,
            ],
        );
        assert_eq!(session.engine(), EngineKind::BloodBrowser);
        assert_eq!(
            session.apply(Event::EscalationVerified).unwrap(),
            [
                Effect::SwapRoute {
                    from: EngineKind::BloodBrowser,
                    to: EngineKind::Chrome
                },
                Effect::ReapBrowser {
                    engine: EngineKind::BloodBrowser
                },
            ]
        );
        assert_eq!(session.engine(), EngineKind::Chrome);

        let late_exit = Event::BrowserCrashed {
            engine: EngineKind::BloodBrowser,
        };
        assert!(session.apply(late_exit).is_err());
        assert_eq!(session.state(), SessionState::Active);
    }

    #[test]
    fn escalation_target_crash_keeps_the_source_running() {
        let mut session = run(active(EngineKind::BloodBrowser), &[Event::Escalate]);
        session
            .apply(Event::BrowserCrashed {
                engine: EngineKind::Chrome,
            })
            .unwrap();
        assert_eq!(session, active(EngineKind::BloodBrowser));
    }

    #[test]
    fn only_blood_browser_escalates() {
        let error = active(EngineKind::Chrome)
            .step(Event::Escalate)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::UnsupportedByEngine);
    }

    #[test]
    fn human_input_takes_over_until_released() {
        let mut session = active(EngineKind::Chrome);
        let human = Event::Input(InputSource::Viewer(ViewerAccess::Writable));
        let agent = Event::Input(InputSource::Agent);
        session.apply(human).unwrap();
        assert_eq!(
            session.apply(agent).unwrap_err().code,
            ErrorCode::HumanTakeoverActive
        );
        assert_eq!(
            session
                .apply(Event::ReleaseControl(ViewerAccess::ReadOnly))
                .unwrap_err()
                .code,
            ErrorCode::ReadOnlyViolation
        );
        session
            .apply(Event::ReleaseControl(ViewerAccess::Writable))
            .unwrap();
        session.apply(agent).unwrap();
    }

    #[test]
    fn hibernation_drops_human_control_but_keeps_the_lock() {
        let human = run(
            active(EngineKind::Chrome),
            &[
                Event::TakeControl(ViewerAccess::Writable),
                Event::Hibernate,
                Event::HibernateSynced,
                Event::Resume,
            ],
        );
        assert_eq!(human.state(), SessionState::Booting);
        assert_eq!(human.control_mode(), ControlMode::AgentActive);

        let locked = run(
            active(EngineKind::Chrome),
            &[Event::LockReadOnly, Event::Hibernate],
        );
        assert_eq!(locked.control_mode(), ControlMode::ReadOnlyLocked);
    }

    #[test]
    fn survives_a_json_round_trip_mid_escalation() {
        let session = run(active(EngineKind::BloodBrowser), &[Event::Escalate]);
        let json = serde_json::to_string(&session).unwrap();
        assert_eq!(serde_json::from_str::<Session>(&json).unwrap(), session);
    }
}
