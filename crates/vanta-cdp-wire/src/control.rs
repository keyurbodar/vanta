use self::sync::atomic::{AtomicU8, Ordering};
use vanta_proto::{ControlMode, ErrorCode, VantaError};

#[cfg(loom)]
mod sync {
    pub(super) use loom::sync::atomic;
}

#[cfg(not(loom))]
mod sync {
    pub(super) use std::sync::atomic;
}

const AGENT: u8 = 0;
const HUMAN: u8 = 1;
const READ_ONLY: u8 = 2;

const fn to_bits(mode: ControlMode) -> u8 {
    match mode {
        ControlMode::AgentActive => AGENT,
        ControlMode::HumanControl => HUMAN,
        ControlMode::ReadOnlyLocked => READ_ONLY,
    }
}

const fn from_bits(bits: u8) -> ControlMode {
    match bits {
        AGENT => ControlMode::AgentActive,
        HUMAN => ControlMode::HumanControl,
        _ => ControlMode::ReadOnlyLocked,
    }
}

#[derive(Debug)]
pub struct ControlLock(AtomicU8);

impl Default for ControlLock {
    fn default() -> Self {
        Self::new(ControlMode::default())
    }
}

impl ControlLock {
    #[cfg(not(loom))]
    pub const fn new(mode: ControlMode) -> Self {
        Self(AtomicU8::new(to_bits(mode)))
    }

    #[cfg(loom)]
    pub fn new(mode: ControlMode) -> Self {
        Self(AtomicU8::new(to_bits(mode)))
    }

    pub fn mode(&self) -> ControlMode {
        from_bits(self.0.load(Ordering::Acquire))
    }

    pub fn set(&self, mode: ControlMode) {
        self.0.swap(to_bits(mode), Ordering::AcqRel);
    }

    pub fn take_over(&self) -> Result<(), VantaError> {
        match self.transition(AGENT, HUMAN) {
            Ok(_) | Err(HUMAN) => Ok(()),
            Err(_) => Err(VantaError::new(
                ErrorCode::ReadOnlyViolation,
                "session is locked read-only",
            )),
        }
    }

    pub fn release(&self) -> bool {
        self.transition(HUMAN, AGENT).is_ok()
    }

    fn transition(&self, from: u8, to: u8) -> Result<u8, u8> {
        self.0
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takeover_and_release_round_trip() {
        let lock = ControlLock::default();
        assert!(!lock.release());
        assert!(lock.take_over().is_ok());
        assert!(lock.take_over().is_ok());
        assert_eq!(lock.mode(), ControlMode::HumanControl);
        assert!(lock.release());
        assert_eq!(lock.mode(), ControlMode::AgentActive);
    }

    #[test]
    fn read_only_survives_takeover_and_release() {
        let lock = ControlLock::new(ControlMode::ReadOnlyLocked);
        let error = lock.take_over().expect_err("takeover must fail");
        assert_eq!(error.code, ErrorCode::ReadOnlyViolation);
        assert!(!lock.release());
        assert_eq!(lock.mode(), ControlMode::ReadOnlyLocked);
    }
}
