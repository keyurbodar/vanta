use self::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use vanta_proto::{ControlMode, ErrorCode, VantaError};
use vanta_telemetry::{Event, TelemetrySession};

#[cfg(loom)]
mod sync {
    pub(super) use loom::sync::atomic;
}

#[cfg(not(loom))]
mod sync {
    pub(super) use std::sync::atomic;
}

const MODE_AGENT_ACTIVE: u8 = 0;
const MODE_HUMAN_CONTROL: u8 = 1;
const MODE_READ_ONLY_LOCKED: u8 = 2;

const fn encode_mode(mode: ControlMode) -> u8 {
    match mode {
        ControlMode::AgentActive => MODE_AGENT_ACTIVE,
        ControlMode::HumanControl => MODE_HUMAN_CONTROL,
        ControlMode::ReadOnlyLocked => MODE_READ_ONLY_LOCKED,
    }
}

const fn decode_mode(raw: u8) -> ControlMode {
    match raw {
        MODE_AGENT_ACTIVE => ControlMode::AgentActive,
        MODE_HUMAN_CONTROL => ControlMode::HumanControl,
        _ => ControlMode::ReadOnlyLocked,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlSnapshot {
    pub session_id: String,
    pub mode: ControlMode,
    pub generation: u64,
}

pub struct ControlGate {
    session_id: String,
    mode: AtomicU8,
    generation: AtomicU64,
    telemetry: Option<Arc<TelemetrySession>>,
}

impl ControlGate {
    pub fn new(session_id: impl Into<String>, initial_mode: ControlMode) -> Self {
        Self {
            session_id: session_id.into(),
            mode: AtomicU8::new(encode_mode(initial_mode)),
            generation: AtomicU64::new(0),
            telemetry: None,
        }
    }

    pub fn with_telemetry(
        session_id: impl Into<String>,
        initial_mode: ControlMode,
        telemetry: Arc<TelemetrySession>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            mode: AtomicU8::new(encode_mode(initial_mode)),
            generation: AtomicU64::new(0),
            telemetry: Some(telemetry),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[inline]
    pub fn mode(&self) -> ControlMode {
        decode_mode(self.mode.load(Ordering::Acquire))
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_read_only(&self) -> bool {
        self.mode() == ControlMode::ReadOnlyLocked
    }

    #[inline]
    pub fn is_human_control(&self) -> bool {
        self.mode() == ControlMode::HumanControl
    }

    #[inline]
    pub fn is_agent_active(&self) -> bool {
        self.mode() == ControlMode::AgentActive
    }

    pub fn snapshot(&self) -> ControlSnapshot {
        ControlSnapshot {
            session_id: self.session_id.clone(),
            mode: self.mode(),
            generation: self.generation(),
        }
    }

    #[inline]
    pub fn check_agent_action(&self) -> Result<(), VantaError> {
        match self.mode() {
            ControlMode::AgentActive | ControlMode::ReadOnlyLocked => Ok(()),
            ControlMode::HumanControl => Err(VantaError::new(
                ErrorCode::HumanTakeoverActive,
                "agent action blocked: human takeover control is active",
            )),
        }
    }

    #[inline]
    pub fn check_human_input(&self) -> Result<(), VantaError> {
        match self.mode() {
            ControlMode::HumanControl => Ok(()),
            ControlMode::ReadOnlyLocked => Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                "human input rejected: session is read-only locked",
            )),
            ControlMode::AgentActive => Err(VantaError::new(
                ErrorCode::PolicyDenied,
                "human input rejected: human control has not been acquired",
            )),
        }
    }

    pub fn acquire_human_control(&self) -> Result<u64, VantaError> {
        loop {
            let current = self.mode.load(Ordering::Acquire);
            match current {
                MODE_READ_ONLY_LOCKED => {
                    return Err(VantaError::new(
                        ErrorCode::ReadOnlyViolation,
                        "cannot acquire human control: session is read-only locked",
                    ));
                }
                MODE_HUMAN_CONTROL => {
                    return Ok(self.generation.load(Ordering::Acquire));
                }
                MODE_AGENT_ACTIVE => {
                    if self
                        .mode
                        .compare_exchange(
                            MODE_AGENT_ACTIVE,
                            MODE_HUMAN_CONTROL,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                        self.emit_mode_changed(ControlMode::HumanControl);
                        return Ok(generation);
                    }
                }
                _ => {
                    return Err(VantaError::new(
                        ErrorCode::ReadOnlyViolation,
                        "cannot acquire human control: session is read-only locked",
                    ));
                }
            }
        }
    }

    pub fn release_human_control(&self) -> Result<u64, VantaError> {
        loop {
            let current = self.mode.load(Ordering::Acquire);
            match current {
                MODE_READ_ONLY_LOCKED => {
                    return Err(VantaError::new(
                        ErrorCode::ReadOnlyViolation,
                        "cannot release control: session is permanently read-only locked",
                    ));
                }
                MODE_AGENT_ACTIVE => {
                    return Ok(self.generation.load(Ordering::Acquire));
                }
                MODE_HUMAN_CONTROL => {
                    if self
                        .mode
                        .compare_exchange(
                            MODE_HUMAN_CONTROL,
                            MODE_AGENT_ACTIVE,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
                        self.emit_mode_changed(ControlMode::AgentActive);
                        return Ok(generation);
                    }
                }
                _ => {
                    return Err(VantaError::new(
                        ErrorCode::ReadOnlyViolation,
                        "cannot release control: session is permanently read-only locked",
                    ));
                }
            }
        }
    }

    pub fn lock_read_only(&self) -> u64 {
        let prev = self.mode.swap(MODE_READ_ONLY_LOCKED, Ordering::AcqRel);
        if prev != MODE_READ_ONLY_LOCKED {
            let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
            self.emit_mode_changed(ControlMode::ReadOnlyLocked);
            generation
        } else {
            self.generation.load(Ordering::Acquire)
        }
    }

    fn emit_mode_changed(&self, mode: ControlMode) {
        if let Some(telemetry) = &self.telemetry {
            telemetry.publish(Event::control_mode_changed(self.session_id.clone(), mode));
        }
    }
}
