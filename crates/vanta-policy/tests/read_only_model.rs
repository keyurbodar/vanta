use stateright::{Checker, Model, Property};
use vanta_policy::{ViewerAccess, ViewerEffect, ViewerInput, ViewerMessage};
use vanta_proto::ControlMode;

const LINK_READ_ONLY: [bool; 2] = [true, false];

const MESSAGES: [ViewerMessage; 15] = [
    ViewerMessage::SetReadOnly(true),
    ViewerMessage::SetReadOnly(false),
    ViewerMessage::TakeControl,
    ViewerMessage::ReleaseControl,
    ViewerMessage::Input(ViewerInput::Mouse),
    ViewerMessage::Input(ViewerInput::Wheel),
    ViewerMessage::Input(ViewerInput::Keyboard),
    ViewerMessage::Input(ViewerInput::Touch),
    ViewerMessage::Input(ViewerInput::Ime),
    ViewerMessage::Input(ViewerInput::Clipboard),
    ViewerMessage::Input(ViewerInput::FileDrop),
    ViewerMessage::Input(ViewerInput::Resize),
    ViewerMessage::Heartbeat,
    ViewerMessage::KeyframeRequest,
    ViewerMessage::Signaling,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bug {
    None,

    PageOverridesLink,

    SessionLockIgnored,
}

struct LiveView {
    bug: Bug,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct State {
    session: ControlMode,
    viewers: [ViewerAccess; 2],

    server_locked: bool,
    asked_read_only: [bool; 2],

    leaked: bool,
    delivered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Action {
    ServerLock(bool),
    Send(usize, ViewerMessage),
}

impl Model for LiveView {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        [
            (ControlMode::ReadOnlyLocked, true),
            (ControlMode::AgentActive, false),
        ]
        .map(|(session, server_locked)| State {
            session,
            viewers: LINK_READ_ONLY.map(ViewerAccess::from_link),
            server_locked,
            asked_read_only: [false; 2],
            leaked: false,
            delivered: false,
        })
        .to_vec()
    }

    fn actions(&self, _: &State, actions: &mut Vec<Action>) {
        actions.extend([Action::ServerLock(true), Action::ServerLock(false)]);
        for viewer in 0..LINK_READ_ONLY.len() {
            actions.extend(MESSAGES.map(|message| Action::Send(viewer, message)));
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut next = last.clone();
        next.delivered = false;
        let (viewer, message) = match action {
            Action::ServerLock(locked) => {
                next.server_locked = locked;
                next.session = if locked {
                    ControlMode::ReadOnlyLocked
                } else {
                    ControlMode::AgentActive
                };
                return Some(next);
            }
            Action::Send(viewer, message) => (viewer, message),
        };
        let must_be_read_only =
            last.server_locked || LINK_READ_ONLY[viewer] || last.asked_read_only[viewer];
        if let ViewerMessage::SetReadOnly(read_only) = message {
            next.asked_read_only[viewer] = read_only;
            if self.bug == Bug::PageOverridesLink {
                next.viewers[viewer] = ViewerAccess::from_link(read_only);
                return Some(next);
            }
        }
        let seen = match self.bug {
            Bug::SessionLockIgnored => ControlMode::AgentActive,
            _ => last.session,
        };
        match next.viewers[viewer].handle(seen, message) {
            Ok(ViewerEffect::SwitchMode(mode)) => {
                next.session = mode;
                next.leaked |= must_be_read_only;
            }
            Ok(ViewerEffect::DeliverInput(_)) => {
                next.session = ControlMode::HumanControl;
                next.delivered = true;
                next.leaked |= must_be_read_only;
            }
            Ok(ViewerEffect::Passive | ViewerEffect::ReadOnlyChanged(_)) | Err(_) => {}
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("read-only viewers never act", |_, s: &State| !s.leaked),
            Property::always("only the server unlocks", |_, s: &State| {
                !s.server_locked || s.session == ControlMode::ReadOnlyLocked
            }),
            Property::sometimes("a writable viewer can type", |_, s: &State| s.delivered),
            Property::sometimes("control returns to the agent", |_, s: &State| {
                !s.server_locked && s.session == ControlMode::AgentActive
            }),
        ]
    }
}

#[test]
fn no_message_sequence_bypasses_a_read_only_lock() {
    let checker = LiveView { bug: Bug::None }.checker().spawn_bfs().join();
    assert!(checker.is_done());
    checker.assert_properties();
    println!(
        "explored {} unique states, {} transitions",
        checker.unique_state_count(),
        checker.state_count()
    );
}

#[test]
fn the_proof_catches_planted_bugs() {
    let leaks = |bug| {
        let checker = LiveView { bug }.checker().spawn_bfs().join();
        checker.discovery("read-only viewers never act").is_some()
    };
    assert!(leaks(Bug::PageOverridesLink));
    assert!(leaks(Bug::SessionLockIgnored));
}
