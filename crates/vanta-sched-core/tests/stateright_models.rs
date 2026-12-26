use stateright::{Checker, Model, Property};
use std::num::NonZeroU32;
use vanta_proto::{ControlMode, EngineKind, RenderMode, SessionState};
use vanta_sched_core::{
    Effect, Event, InputSource, Lease, LeaseHolder, LeaseKind, LeaseManager, Session, ViewerAccess,
};

const ENGINES: [EngineKind; 5] = [
    EngineKind::Chrome,
    EngineKind::BloodBrowser,
    EngineKind::Firefox,
    EngineKind::Lightpanda,
    EngineKind::Obscura,
];

struct SessionModel;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SessionWorld {
    session: Session,

    processes: [u8; ENGINES.len()],
    last: Option<Step>,
    rejection_mutated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Step {
    before: Session,
    event: Event,
    effects: Vec<Effect>,
}

fn index(engine: EngineKind) -> usize {
    ENGINES.iter().position(|e| *e == engine).unwrap()
}

fn all_events() -> Vec<Event> {
    let mut events = vec![
        Event::NodeAssigned,
        Event::PlacementFailed,
        Event::BootVerified,
        Event::BootFailed,
        Event::Attach,
        Event::Input(InputSource::Agent),
        Event::LockReadOnly,
        Event::Escalate,
        Event::EscalationTargetReady,
        Event::EscalationHydrated,
        Event::EscalationVerified,
        Event::EscalationFailed,
        Event::Hibernate,
        Event::HibernateSynced,
        Event::Resume,
        Event::Close,
        Event::DrainComplete,
        Event::CleanupComplete,
    ];
    for access in [ViewerAccess::ReadOnly, ViewerAccess::Writable] {
        events.extend([
            Event::Input(InputSource::Viewer(access)),
            Event::TakeControl(access),
            Event::ReleaseControl(access),
        ]);
    }
    for engine in ENGINES {
        events.push(Event::BrowserCrashed { engine });
        for render_mode in [RenderMode::Headless, RenderMode::Headful] {
            for read_only in [false, true] {
                for elapsed_ms in [1, 50] {
                    events.push(Event::ClaimWarmSlot {
                        engine,
                        render_mode,
                        read_only,
                        elapsed_ms,
                    });
                }
            }
        }
    }
    events
}

fn edge_is_legal(from: SessionState, to: SessionState) -> bool {
    use SessionState::*;
    match (from, to) {
        (WarmIdle, Ready)
        | (Allocating, Booting | Failed)
        | (Booting, Ready | Failed)
        | (Ready, Active | Hibernating | Draining)
        | (Active, Escalating | Hibernating | Draining)
        | (Escalating, Active)
        | (Hibernating, Hibernated)
        | (Hibernated, Booting)
        | (Draining, Closed)
        | (Failed, Closed) => true,
        (WarmIdle | Allocating | Booting | Escalating | Hibernating | Hibernated, Draining) => true,
        (WarmIdle | Ready | Active | Escalating | Hibernating | Draining, Failed) => true,

        (Allocating | Booting | Ready | Active | Escalating | Hibernating | Hibernated, _) => {
            from == to
        }
        _ => false,
    }
}

fn closes_within_two_steps(session: Session) -> bool {
    let finish = |mut s: Session, events: &[Event]| {
        events.iter().all(|e| s.apply(*e).is_ok()) && s.state() == SessionState::Closed
    };
    session.state() == SessionState::Closed
        || finish(session, &[Event::Close, Event::DrainComplete])
        || finish(session, &[Event::DrainComplete])
        || finish(session, &[Event::CleanupComplete])
}

impl SessionWorld {
    fn start(session: Session) -> Self {
        let mut processes = [0; ENGINES.len()];
        if session.state() == SessionState::WarmIdle {
            processes[index(session.engine())] = 1;
        }
        Self {
            session,
            processes,
            last: None,
            rejection_mutated: false,
        }
    }

    fn last_step(&self, check: impl Fn(&Step) -> bool) -> bool {
        self.last.as_ref().is_none_or(check)
    }

    fn dispatched(step: &Step) -> bool {
        step.effects
            .iter()
            .any(|e| matches!(e, Effect::DispatchInput { .. }))
    }
}

impl Model for SessionModel {
    type State = SessionWorld;
    type Action = Event;

    fn init_states(&self) -> Vec<SessionWorld> {
        let mut states = Vec::new();
        for engine in ENGINES {
            for render_mode in [RenderMode::Headless, RenderMode::Headful] {
                states.push(Session::warm_slot(engine, render_mode));
                states.push(Session::cold(engine, render_mode, false));
                states.push(Session::cold(engine, render_mode, true));
            }
        }
        states.into_iter().map(SessionWorld::start).collect()
    }

    fn actions(&self, _: &SessionWorld, actions: &mut Vec<Event>) {
        actions.extend(all_events());
    }

    fn next_state(&self, world: &SessionWorld, event: Event) -> Option<SessionWorld> {
        let mut next = world.clone();
        let Ok(effects) = next.session.apply(event) else {
            next.rejection_mutated = next.session != world.session;
            return next.rejection_mutated.then_some(next);
        };
        if let Event::BrowserCrashed { engine } = event {
            next.processes[index(engine)] = 0;
        }
        for effect in &effects {
            match effect {
                Effect::LaunchBrowser { engine } | Effect::AcquireEscalationTarget { engine } => {
                    next.processes[index(*engine)] += 1;
                }
                Effect::ReapBrowser { engine } => next.processes[index(*engine)] = 0,
                _ => {}
            }
        }
        next.last = Some(Step {
            before: world.session,
            event,
            effects,
        });
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        use SessionState::*;
        vec![
            Property::always("transitions are legal", |_, w: &SessionWorld| {
                w.last_step(|s| edge_is_legal(s.before.state(), w.session.state()))
            }),
            Property::always("rejected events change nothing", |_, w: &SessionWorld| {
                !w.rejection_mutated
            }),
            Property::always(
                "no deadlock: closable in two steps",
                |_, w: &SessionWorld| closes_within_two_steps(w.session),
            ),
            Property::always("closed is final", |_, w: &SessionWorld| {
                w.last_step(|s| s.before.state() != Closed)
            }),
            Property::always("no leaked process", |_, w: &SessionWorld| {
                let running: u8 = w.processes.iter().sum();
                match w.session.state() {
                    Allocating | Hibernated | Draining | Closed | Failed => running == 0,
                    Escalating => running == 2 && w.processes[index(EngineKind::BloodBrowser)] == 1,
                    _ => running == 1 && w.processes[index(w.session.engine())] == 1,
                }
            }),
            Property::always("read-only lock accepts no input", |_, w: &SessionWorld| {
                w.last_step(|s| {
                    s.before.control_mode() != ControlMode::ReadOnlyLocked
                        || !SessionWorld::dispatched(s)
                })
            }),
            Property::always("read-only lock is permanent", |_, w: &SessionWorld| {
                w.last_step(|s| {
                    s.before.control_mode() != ControlMode::ReadOnlyLocked
                        || w.session.control_mode() == ControlMode::ReadOnlyLocked
                })
            }),
            Property::always("read-only viewers have no effect", |_, w: &SessionWorld| {
                w.last_step(|s| {
                    !matches!(
                        s.event,
                        Event::Input(InputSource::Viewer(ViewerAccess::ReadOnly))
                            | Event::TakeControl(ViewerAccess::ReadOnly)
                            | Event::ReleaseControl(ViewerAccess::ReadOnly)
                    )
                })
            }),
            Property::always("agent never acts over a human", |_, w: &SessionWorld| {
                w.last_step(|s| {
                    s.before.control_mode() != ControlMode::HumanControl
                        || s.event != Event::Input(InputSource::Agent)
                })
            }),
            Property::always("input needs an active session", |_, w: &SessionWorld| {
                w.last_step(|s| s.before.state() == Active || !SessionWorld::dispatched(s))
            }),
            Property::always("escalation is atomic", |_, w: &SessionWorld| {
                w.last_step(|s| {
                    let swapped = s.effects.contains(&Effect::SwapRoute {
                        from: EngineKind::BloodBrowser,
                        to: EngineKind::Chrome,
                    });
                    let changed = s.before.engine() != w.session.engine();
                    let verified = s.event == Event::EscalationVerified;
                    swapped == changed
                        && changed == verified
                        && (s.before.state() != Escalating
                            || w.session.state() != Active
                            || s.before.control_mode() == w.session.control_mode())
                })
            }),
            Property::sometimes("warm slot is claimed", |_, w: &SessionWorld| {
                w.last
                    .as_ref()
                    .is_some_and(|s| s.before.state() == WarmIdle && w.session.state() == Ready)
            }),
            Property::sometimes("escalation completes", |_, w: &SessionWorld| {
                w.last
                    .as_ref()
                    .is_some_and(|s| s.event == Event::EscalationVerified)
            }),
            Property::sometimes("session resumes", |_, w: &SessionWorld| {
                w.last
                    .as_ref()
                    .is_some_and(|s| s.before.state() == Hibernated && w.session.state() == Booting)
            }),
            Property::sometimes("locked session is active", |_, w: &SessionWorld| {
                w.session.state() == Active
                    && w.session.control_mode() == ControlMode::ReadOnlyLocked
            }),
            Property::sometimes("human controls", |_, w: &SessionWorld| {
                w.session.control_mode() == ControlMode::HumanControl
            }),
            Property::sometimes("session closes", |_, w: &SessionWorld| {
                w.session.state() == Closed
            }),
        ]
    }
}

#[test]
fn session_model_holds() {
    let checker = SessionModel.checker().threads(4).spawn_bfs().join();
    checker.assert_properties();
    assert!(checker.is_done());
    println!("session model: {} states", checker.unique_state_count());
}

const PROFILE: &str = "profile";
const TTL: NonZeroU32 = NonZeroU32::new(2).unwrap();

struct LeaseModel {
    nodes: usize,
    max_time: i64,
    max_token: u64,
    max_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct LeaseWorld {
    manager: LeaseManager,
    now: i64,
    nodes: Vec<Node>,
    max_issued_token: u64,
    last_committed_token: u64,
    token_reused: bool,
    stale_commit_accepted: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Node {
    lease: Option<Lease>,

    old: Option<Lease>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Which {
    Current,
    Old,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LeaseAction {
    Tick,
    Sweep,
    Acquire(usize),
    Renew(usize, Which),
    Commit(usize, Which),
    Release(usize, Which),

    Crash(usize),
}

fn holder(node: usize) -> LeaseHolder {
    LeaseHolder::new(format!("vps-{node}"), format!("session-{node}"))
}

fn token(lease: &Lease) -> u64 {
    match lease.kind {
        LeaseKind::Write { fencing_token } => fencing_token,
        LeaseKind::Read => 0,
    }
}

impl Node {
    fn get(&self, which: Which) -> Option<&Lease> {
        match which {
            Which::Current => self.lease.as_ref(),
            Which::Old => self.old.as_ref(),
        }
    }

    fn retire(&mut self) {
        if let Some(lease) = self.lease.take() {
            self.old = Some(lease);
        }
    }
}

impl LeaseWorld {
    fn live_writers(&self) -> usize {
        let believes = |node: &&Node| {
            node.lease
                .as_ref()
                .is_some_and(|lease| lease.expires_at_ms > self.now)
        };
        self.nodes.iter().filter(believes).count()
    }

    fn exists(&self) -> bool {
        self.manager.status(PROFILE, self.now).is_some()
    }
}

impl Model for LeaseModel {
    type State = LeaseWorld;
    type Action = LeaseAction;

    fn init_states(&self) -> Vec<LeaseWorld> {
        vec![LeaseWorld {
            manager: LeaseManager::new(),
            now: 0,
            nodes: vec![Node::default(); self.nodes],
            max_issued_token: 0,
            last_committed_token: 0,
            token_reused: false,
            stale_commit_accepted: false,
        }]
    }

    fn actions(&self, _: &LeaseWorld, actions: &mut Vec<LeaseAction>) {
        actions.extend([LeaseAction::Tick, LeaseAction::Sweep]);
        for node in 0..self.nodes {
            actions.extend([LeaseAction::Acquire(node), LeaseAction::Crash(node)]);
            for which in [Which::Current, Which::Old] {
                actions.extend([
                    LeaseAction::Renew(node, which),
                    LeaseAction::Commit(node, which),
                    LeaseAction::Release(node, which),
                ]);
            }
        }
    }

    fn next_state(&self, world: &LeaseWorld, action: LeaseAction) -> Option<LeaseWorld> {
        let mut next = world.clone();
        let now = world.now;
        match action {
            LeaseAction::Tick => next.now += 1,
            LeaseAction::Sweep => {
                next.manager.expire(now);
            }
            LeaseAction::Acquire(n) => {
                if let Ok(lease) = next.manager.acquire_write(PROFILE, &holder(n), TTL, now) {
                    let issued = token(&lease);

                    let own_retry = world
                        .manager
                        .status(PROFILE, now)
                        .is_some_and(|status| status.writer == Some(holder(n)));
                    next.token_reused |= issued <= world.max_issued_token && !own_retry;
                    next.max_issued_token = world.max_issued_token.max(issued);
                    let node = &mut next.nodes[n];
                    if node.lease.as_ref().is_some_and(|l| token(l) != issued) {
                        node.retire();
                    }
                    node.lease = Some(lease);
                }
            }
            LeaseAction::Renew(n, which) => {
                let lease = world.nodes[n].get(which)?;
                let renewed = next.manager.renew(lease, TTL, now).ok()?;

                next.nodes[n].lease = Some(renewed);
            }
            LeaseAction::Commit(n, which) => {
                let lease = world.nodes[n].get(which)?;
                next.manager.commit(lease, now).ok()?;
                next.stale_commit_accepted |= token(lease) != world.max_issued_token
                    || token(lease) < world.last_committed_token;
                next.last_committed_token = token(lease);
            }
            LeaseAction::Release(n, which) => {
                let lease = world.nodes[n].get(which)?;
                next.manager.release(lease, now).ok()?;
                next.nodes[n].retire();
            }
            LeaseAction::Crash(n) => next.nodes[n].retire(),
        }
        (next != *world).then_some(next)
    }

    fn within_boundary(&self, world: &LeaseWorld) -> bool {
        let version = world
            .manager
            .status(PROFILE, world.now)
            .map_or(0, |status| status.version);
        world.now <= self.max_time
            && world.max_issued_token <= self.max_token
            && version <= self.max_version
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("at most one live writer", |_, w: &LeaseWorld| {
                w.live_writers() <= 1
            }),
            Property::always("tokens strictly increase", |_, w: &LeaseWorld| {
                !w.token_reused
            }),
            Property::always("stale writers cannot commit", |_, w: &LeaseWorld| {
                !w.stale_commit_accepted
            }),
            Property::always("a live lease can commit", |_, w: &LeaseWorld| {
                w.nodes
                    .iter()
                    .filter_map(|node| node.lease.as_ref())
                    .filter(|lease| lease.expires_at_ms > w.now)
                    .all(|lease| w.manager.clone().commit(lease, w.now).is_ok())
            }),
            Property::always("a crashed writer is replaceable", |_, w: &LeaseWorld| {
                let later = w.now + i64::from(TTL.get());
                w.manager
                    .clone()
                    .acquire_write(PROFILE, &LeaseHolder::new("spare", "spare"), TTL, later)
                    .is_ok_and(|lease| token(&lease) > w.max_issued_token)
            }),
            Property::always("readers and forks never block", |_, w: &LeaseWorld| {
                let mut manager = w.manager.clone();
                let before = manager.status(PROFILE, w.now);
                let reader = LeaseHolder::new("reader", "reader");
                !w.exists()
                    || (manager.fork(PROFILE, "fork", &reader, TTL, w.now).is_ok()
                        && manager.status(PROFILE, w.now) == before
                        && manager.acquire_read(PROFILE, &reader, TTL, w.now).is_ok())
            }),
            Property::sometimes("a second node takes over", |_, w: &LeaseWorld| {
                w.last_committed_token > 1
            }),
            Property::sometimes("an expired writer lingers", |_, w: &LeaseWorld| {
                w.live_writers() == 1 && w.nodes.iter().filter(|n| n.lease.is_some()).count() > 1
            }),
        ]
    }
}

fn check_leases(model: LeaseModel) {
    let checker = model.checker().threads(4).spawn_bfs().join();
    checker.assert_properties();
    assert!(checker.is_done());
    println!("lease model: {} states", checker.unique_state_count());
}

#[test]
fn lease_model_holds_for_three_nodes() {
    check_leases(LeaseModel {
        nodes: 3,
        max_time: 4,
        max_token: 3,
        max_version: 2,
    });
}

#[test]
fn lease_model_holds_for_two_nodes_over_a_longer_run() {
    check_leases(LeaseModel {
        nodes: 2,
        max_time: 5,
        max_token: 4,
        max_version: 2,
    });
}
