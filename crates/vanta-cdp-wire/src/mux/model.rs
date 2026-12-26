use super::*;
use serde_json::{Value, json};
use stateright::{Checker, HasDiscoveries, Model, Property};
use std::hash::{Hash, Hasher};

const CLIENTS: usize = 2;

const CALLS: [i64; CLIENTS] = [3, 2];
const ROOTS: [&str; CLIENTS] = ["root0", "root1"];
const PAGES: [&str; CLIENTS] = ["page0", "page1"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Method {
    OnRoot,
    OnPage,
    Input,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Action {
    Send(usize, Method),
    Reply(usize),
    Event(usize),
    Crash(usize),
    Detach(usize),
    SetMode(ControlMode),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EngineCall {
    engine_id: u32,
    session: String,
    client: usize,
    id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
struct ClientView {
    sent: Vec<(i64, Method)>,
    replies: Vec<i64>,
    events: u8,
    foreign_frames: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Page {
    Live,
    Crashed,
    Detached,
}

#[derive(Debug, Clone)]
struct State {
    mux: CdpMux,
    ids: [ClientId; CLIENTS],
    mode: ControlMode,
    mode_changes: u8,
    engine: Vec<EngineCall>,
    clients: [ClientView; CLIENTS],
    pages: [Page; CLIENTS],
    events_sent: [u8; CLIENTS],
    gate_breached: bool,
}

impl State {
    fn canonical(&self) -> impl Hash + PartialEq + '_ {
        let mut engine: Vec<_> = self
            .engine
            .iter()
            .map(|c| {
                (
                    c.client,
                    c.id,
                    &c.session,
                    self.mux.pending.get(&c.engine_id),
                )
            })
            .collect();
        engine.sort_unstable_by_key(|&(client, id, ..)| (client, id));
        let mut by_wire_id: Vec<_> = self.mux.by_wire_id.iter().collect();
        by_wire_id.sort_unstable();
        let mut clients = self.clients.clone();
        clients[1].replies.sort_unstable();
        (
            self.mux.clients.iter().collect::<Vec<_>>(),
            self.mux.sessions.iter().collect::<Vec<_>>(),
            (by_wire_id, engine, self.mux.pending.len()),
            (self.mode, self.mode_changes, self.gate_breached),
            (clients, self.pages, self.events_sent),
        )
    }

    fn unanswered(&self, client: usize) -> impl Iterator<Item = (i64, Method)> + '_ {
        let view = &self.clients[client];
        view.sent
            .iter()
            .copied()
            .filter(|(id, _)| !view.replies.contains(id))
    }

    fn absorb(&mut self, out: &MuxOutput) {
        for (destination, frame) in out.frames() {
            let frame: Value = serde_json::from_slice(frame).expect("mux emits valid JSON");
            match destination {
                Destination::Engine => {
                    let method = frame["method"].as_str().unwrap_or_default();
                    self.gate_breached |=
                        method.starts_with("Input.") && self.mode != ControlMode::AgentActive;
                    self.engine.push(EngineCall {
                        engine_id: frame["id"]
                            .as_u64()
                            .and_then(|id| u32::try_from(id).ok())
                            .expect("engine id"),
                        session: frame["sessionId"].as_str().expect("session").to_owned(),
                        client: frame["params"]["client"].as_u64().expect("token") as usize,
                        id: frame["params"]["id"].as_i64().expect("token"),
                    });
                }
                Destination::Client(id) => {
                    let client = usize::from(id == self.ids[1]);
                    let view = &mut self.clients[client];
                    let payload = [&frame["params"], &frame["result"]]
                        .into_iter()
                        .find(|p| p.is_object());
                    let token_ok = payload.is_none_or(|p| {
                        p["client"] == client && (frame["id"].is_null() || p["id"] == frame["id"])
                    });
                    let session = &frame["sessionId"];
                    let session_ok = session.is_null() || session == PAGES[client];
                    view.foreign_frames += u8::from(!token_ok || !session_ok);
                    match frame["id"].as_i64() {
                        Some(id) => view.replies.push(id),
                        None => view.events += 1,
                    }
                }
            }
        }
    }
}

impl PartialEq for State {
    fn eq(&self, other: &Self) -> bool {
        self.canonical() == other.canonical()
    }
}

impl Hash for State {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.canonical().hash(state);
    }
}

struct MuxModel;

impl Model for MuxModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        let mut mux = CdpMux::new(Arc::default());
        let mut out = MuxOutput::new();
        let ids = [ReplyOrdering::RequestOrder, ReplyOrdering::ArrivalOrder]
            .map(|ordering| mux.add_client(ordering, &mut out));
        for (i, (root, page)) in ROOTS.into_iter().zip(PAGES).enumerate() {
            for frame in [
                json!({"id": i + 1, "result": {"sessionId": root}}),
                json!({"method": "Target.attachedToTarget", "sessionId": root,
                       "params": {"sessionId": page}}),
            ] {
                mux.handle_engine_frame(frame.to_string().as_bytes(), &mut out)
                    .expect("setup");
            }
        }
        vec![State {
            mux,
            ids,
            mode: ControlMode::AgentActive,
            mode_changes: 0,
            engine: Vec::new(),
            clients: Default::default(),
            pages: [Page::Live; CLIENTS],
            events_sent: [0; CLIENTS],
            gate_breached: false,
        }]
    }

    fn actions(&self, state: &State, actions: &mut Vec<Action>) {
        for client in 0..CLIENTS {
            if (state.clients[client].sent.len() as i64) < CALLS[client] {
                actions.extend(
                    [Method::OnRoot, Method::OnPage, Method::Input]
                        .map(|method| Action::Send(client, method)),
                );
            }
            if state.pages[client] != Page::Detached {
                actions.push(Action::Detach(client));
                if state.events_sent[client] == 0 {
                    actions.push(Action::Event(client));
                }
            }
            if state.pages[client] == Page::Live {
                actions.push(Action::Crash(client));
            }
        }
        actions.extend((0..state.engine.len()).map(Action::Reply));
        if state.mode_changes == 0 {
            actions.push(Action::SetMode(ControlMode::HumanControl));
            actions.push(Action::SetMode(ControlMode::ReadOnlyLocked));
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut state = last.clone();

        state.mux.control = Arc::new(ControlLock::new(state.mode));
        let mut out = MuxOutput::new();
        let frame = match action {
            Action::Send(client, method) => {
                let id = state.clients[client].sent.len() as i64 + 1;
                state.clients[client].sent.push((id, method));
                let name = match method {
                    Method::Input => "Input.insertText",
                    Method::OnRoot | Method::OnPage => "Any.call",
                };
                let mut frame = json!({"id": id, "method": name,
                                       "params": {"client": client, "id": id}});
                if method != Method::OnRoot {
                    frame["sessionId"] = json!(PAGES[client]);
                }
                state
                    .mux
                    .handle_client_frame(state.ids[client], frame.to_string().as_bytes(), &mut out)
                    .expect("client frames are valid");
                state.absorb(&out);
                return Some(state);
            }
            Action::SetMode(mode) => {
                state.mode = mode;
                state.mode_changes += 1;
                return Some(state);
            }
            Action::Reply(index) => {
                let call = state.engine.remove(index);
                json!({"id": call.engine_id, "sessionId": call.session,
                       "result": {"client": call.client, "id": call.id}})
            }
            Action::Event(client) => {
                state.events_sent[client] += 1;
                json!({"method": "Any.event", "sessionId": PAGES[client],
                       "params": {"client": client}})
            }
            Action::Crash(client) => {
                state.pages[client] = Page::Crashed;
                state.events_sent[client] += 1;
                json!({"method": "Inspector.targetCrashed", "sessionId": PAGES[client],
                       "params": {"client": client}})
            }
            Action::Detach(client) => {
                state.pages[client] = Page::Detached;
                state.events_sent[client] += 1;
                json!({"method": "Target.detachedFromTarget", "sessionId": ROOTS[client],
                       "params": {"client": client, "sessionId": PAGES[client]}})
            }
        };
        state
            .mux
            .handle_engine_frame(frame.to_string().as_bytes(), &mut out)
            .expect("engine frames are valid");
        state.absorb(&out);
        Some(state)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(
                "request-order client sees replies in order",
                |_, s: &State| {
                    s.clients[0]
                        .replies
                        .iter()
                        .copied()
                        .eq(1..=s.clients[0].replies.len() as i64)
                },
            ),
            Property::always("at most one reply per call", |_, s: &State| {
                s.clients.iter().all(|c| {
                    let mut ids = c.replies.clone();
                    ids.sort_unstable();
                    ids.dedup();
                    ids.len() == c.replies.len()
                })
            }),
            Property::always("no frame reaches the wrong client", |_, s: &State| {
                s.clients.iter().all(|c| c.foreign_frames == 0)
                    && s.clients.iter().map(|c| c.events).eq(s.events_sent)
            }),
            Property::always("no call is lost", |_, s: &State| {
                (0..CLIENTS).all(|client| {
                    s.engine.iter().any(|call| call.client == client)
                        || s.unanswered(client).next().is_none()
                })
            }),
            Property::always(
                "arrival-order calls wait only on the engine",
                |_, s: &State| {
                    s.unanswered(1)
                        .all(|(id, _)| s.engine.iter().any(|c| c.client == 1 && c.id == id))
                },
            ),
            Property::always(
                "crash or detach settles the page's calls",
                |_, s: &State| {
                    (0..CLIENTS).all(|client| {
                    let Some(&page) = s.mux.by_wire_id.get(PAGES[client]) else {
                        return s.pages[client] == Page::Detached && s.mux.sessions.len() < 4;
                    };
                    s.pages[client] == Page::Live
                        || !s.mux.pending.values().any(
                            |p| matches!(p, Pending::Client(call) if call.session == page),
                        )
                }) && s.mux.pending.values().all(|p| {
                    matches!(p, Pending::Client(call) if s.mux.sessions.contains_key(call.session))
                })
                },
            ),
            Property::always("input never passes a closed gate", |_, s: &State| {
                !s.gate_breached
            }),
            Property::sometimes("a reply is held back", |_, s: &State| {
                s.mux.clients.values().any(|c| {
                    c.held
                        .as_ref()
                        .is_some_and(|h| h.iter().any(Option::is_some))
                })
            }),
            Property::sometimes("everything settles after a crash", |_, s: &State| {
                s.engine.is_empty()
                    && s.pages[0] == Page::Crashed
                    && s.clients.iter().map(|c| c.replies.len() as i64).eq(CALLS)
            }),
        ]
    }
}

#[test]
fn mux_model_holds() {
    let checker = MuxModel
        .checker()
        .threads(4)
        .finish_when(HasDiscoveries::AnyFailures)
        .spawn_bfs()
        .join();
    println!("explored {} unique states", checker.unique_state_count());
    checker.assert_properties();
}
