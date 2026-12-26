use std::sync::atomic::{AtomicU8, Ordering};
use vanta_proto::{ControlMode, ErrorCode, VantaError};

pub trait ControlPlane: Send + Sync {
    fn mode(&self) -> ControlMode;

    fn acquire_human_control(&self) -> Result<(), VantaError>;

    fn release_human_control(&self) {}

    fn lock_read_only(&self) {}
}

#[derive(Debug)]
pub struct AtomicControl(AtomicU8);

const AGENT: u8 = 0;
const HUMAN: u8 = 1;
const LOCKED: u8 = 2;

impl AtomicControl {
    pub fn new(mode: ControlMode) -> Self {
        Self(AtomicU8::new(match mode {
            ControlMode::AgentActive => AGENT,
            ControlMode::HumanControl => HUMAN,
            ControlMode::ReadOnlyLocked => LOCKED,
        }))
    }

    pub fn lock_read_only(&self) {
        self.0.store(LOCKED, Ordering::Release);
    }

    pub fn release_human_control(&self) {
        let _ = self
            .0
            .compare_exchange(HUMAN, AGENT, Ordering::AcqRel, Ordering::Acquire);
    }
}

impl ControlPlane for AtomicControl {
    fn mode(&self) -> ControlMode {
        match self.0.load(Ordering::Acquire) {
            AGENT => ControlMode::AgentActive,
            HUMAN => ControlMode::HumanControl,
            _ => ControlMode::ReadOnlyLocked,
        }
    }

    fn acquire_human_control(&self) -> Result<(), VantaError> {
        match self
            .0
            .compare_exchange(AGENT, HUMAN, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) | Err(HUMAN) => Ok(()),
            Err(_) => Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                "this session is read-only",
            )),
        }
    }

    fn release_human_control(&self) {
        AtomicControl::release_human_control(self);
    }

    fn lock_read_only(&self) {
        AtomicControl::lock_read_only(self);
    }
}
