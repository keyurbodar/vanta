use crate::control_bridge::UnifiedControl;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use vanta_proto::ControlMode;
use vanta_telemetry::TelemetrySession;

#[derive(Default)]
struct Gates {
    by_session: HashMap<String, Arc<UnifiedControl>>,

    all_locked: bool,
}

pub struct SessionControls {
    telemetry: Arc<TelemetrySession>,
    gates: Mutex<Gates>,
}

impl SessionControls {
    pub fn new(telemetry: Arc<TelemetrySession>) -> Self {
        Self {
            telemetry,
            gates: Mutex::default(),
        }
    }

    pub fn gate(&self, session_id: &str) -> Arc<UnifiedControl> {
        let mut gates = self.gates.lock();
        if let Some(gate) = gates.by_session.get(session_id) {
            return Arc::clone(gate);
        }

        gates.by_session.retain(|_, gate| {
            Arc::strong_count(gate) > 1 || gate.mode() != ControlMode::AgentActive
        });
        let mode = if gates.all_locked {
            ControlMode::ReadOnlyLocked
        } else {
            ControlMode::AgentActive
        };
        let gate = Arc::new(UnifiedControl::new(
            session_id,
            mode,
            Arc::clone(&self.telemetry),
        ));
        gates
            .by_session
            .insert(session_id.to_owned(), Arc::clone(&gate));
        gate
    }

    pub fn lock_all(&self) {
        let mut gates = self.gates.lock();
        gates.all_locked = true;
        for gate in gates.by_session.values() {
            gate.lock_read_only();
        }
    }

    pub(crate) fn session_closed(&self, session_id: &str) {
        let mut gates = self.gates.lock();
        if gates.by_session.get(session_id).is_some_and(|gate| {
            gate.session_closed();
            Arc::strong_count(gate) == 1 && gate.mode() != ControlMode::ReadOnlyLocked
        }) {
            gates.by_session.remove(session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanta_telemetry::TelemetryConfig;

    fn controls() -> SessionControls {
        SessionControls::new(Arc::new(TelemetrySession::new(TelemetryConfig::default())))
    }

    #[test]
    fn gates_are_independent_and_a_node_lock_covers_all() {
        let controls = controls();
        controls.gate("a").acquire_human_control().unwrap();
        assert!(controls.gate("a").check_agent_action().is_err());
        assert!(controls.gate("b").check_agent_action().is_ok());

        controls.session_closed("a");
        assert!(controls.gate("a").check_agent_action().is_ok());

        controls.lock_all();
        assert!(controls.gate("a").is_read_only());
        assert!(controls.gate("new").is_read_only());
        controls.session_closed("a");
        assert!(controls.gate("a").is_read_only());
    }
}
