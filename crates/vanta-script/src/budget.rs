use crate::limits::ScriptLimits;
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use vanta_proto::{ErrorCode, VantaError};

pub(crate) struct Budget {
    used: Cell<u64>,
    max: u64,
    started: Instant,
    host_time: Cell<Duration>,
    max_vm_time: Duration,
    exhausted: RefCell<Option<VantaError>>,
}

impl Budget {
    pub(crate) fn new(limits: &ScriptLimits) -> Self {
        Self {
            used: Cell::new(0),
            max: limits.max_instructions,
            started: Instant::now(),
            host_time: Cell::new(Duration::ZERO),
            max_vm_time: limits.max_vm_time,
            exhausted: RefCell::new(None),
        }
    }

    pub(crate) fn used(&self) -> u64 {
        self.used.get()
    }

    pub(crate) fn remaining(&self) -> u64 {
        self.max.saturating_sub(self.used.get())
    }

    pub(crate) fn exhausted(&self) -> Option<VantaError> {
        self.exhausted.borrow().clone()
    }

    pub(crate) fn exclude(&self, elapsed: Duration) {
        self.host_time.set(self.host_time.get() + elapsed);
    }

    pub(crate) fn charge(&self, instructions: u64) -> Result<(), VantaError> {
        if let Some(error) = self.exhausted() {
            return Err(error);
        }
        self.used.set(self.used.get().saturating_add(instructions));
        let vm_time = self.started.elapsed().saturating_sub(self.host_time.get());
        let message = if self.used.get() >= self.max {
            format!("script exceeded its budget of {} instructions", self.max)
        } else if vm_time >= self.max_vm_time {
            format!(
                "script exceeded its VM time limit of {:?}",
                self.max_vm_time
            )
        } else {
            return Ok(());
        };
        let error = VantaError::new(ErrorCode::Timeout, message);
        *self.exhausted.borrow_mut() = Some(error.clone());
        Err(error)
    }
}
