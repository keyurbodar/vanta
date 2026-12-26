use crate::cdp::{
    CallId, CdpEvent, CdpMessage, CdpRequest, CdpResponse, encode_attach_to_browser_into,
    encode_detach_into,
};
use crate::control::ControlLock;
use crate::json::{self, put, put_int, put_str};
use bytes::BytesMut;
use serde::Deserialize;
use serde_json::value::RawValue;
use slotmap::{SlotMap, new_key_type};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use vanta_proto::{ControlMode, ErrorCode, VantaError};

#[cfg(test)]
mod model;
#[cfg(test)]
mod tests;

new_key_type! {
    pub struct ClientId;
    struct SessionKey;
}

const MAX_ENGINE_ID: u32 = i32::MAX as u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReplyOrdering {
    #[default]
    ArrivalOrder,

    RequestOrder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Destination {
    Engine,
    Client(ClientId),
}

#[derive(Debug, Default)]
pub struct MuxOutput {
    buf: BytesMut,
    frames: Vec<(Destination, Range<usize>)>,
}

impl MuxOutput {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn frames(&self) -> impl Iterator<Item = (Destination, &[u8])> {
        self.frames
            .iter()
            .map(|(destination, range)| (*destination, &self.buf[range.clone()]))
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.frames.clear();
    }

    fn push(&mut self, destination: Destination, encode: impl FnOnce(&mut BytesMut)) {
        let start = self.buf.len();
        encode(&mut self.buf);
        self.frames.push((destination, start..self.buf.len()));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientOutcome {
    Forwarded,

    Rejected(ErrorCode),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineOutcome {
    Routed(ClientId),

    ClientReady(ClientId),

    ClientClosed(ClientId, VantaError),

    Ignored,
}

#[derive(Clone, Copy)]
struct Rejection {
    code: ErrorCode,

    label: &'static str,
    cdp_code: i64,
    message: &'static str,
}

const READ_ONLY: Rejection = Rejection {
    code: ErrorCode::ReadOnlyViolation,
    label: "read_only_violation",
    cdp_code: -32000,
    message: "Session is locked read-only",
};
const HUMAN_ACTIVE: Rejection = Rejection {
    code: ErrorCode::HumanTakeoverActive,
    label: "human_takeover_active",
    cdp_code: -32000,
    message: "A human is controlling this session",
};
const NOT_FLAT: Rejection = Rejection {
    code: ErrorCode::InvalidArgument,
    label: "invalid_argument",
    cdp_code: -32602,
    message: "Only flat sessions are supported; pass flatten: true",
};
const TUNNEL: Rejection = Rejection {
    code: ErrorCode::PolicyDenied,
    label: "policy_denied",
    cdp_code: -32000,
    message: "Method would bypass session routing and input control",
};
const SESSION_NOT_FOUND: Rejection = Rejection {
    code: ErrorCode::NotFound,
    label: "not_found",
    cdp_code: -32001,
    message: "Session with given id not found.",
};
const SESSION_DETACHED: Rejection = Rejection {
    message: "Session was detached before the call completed",
    ..SESSION_NOT_FOUND
};
const TARGET_CRASHED: Rejection = Rejection {
    code: ErrorCode::TargetCrashed,
    label: "target_crashed",
    cdp_code: -32000,
    message: "Target crashed",
};
const ENGINE_LOST: Rejection = Rejection {
    code: ErrorCode::TransportFailed,
    label: "transport_failed",
    cdp_code: -32000,
    message: "Browser connection was lost",
};

impl Rejection {
    fn encode(&self, buf: &mut BytesMut, id: CallId, session_id: Option<&str>) {
        put(buf, r#"{"id":"#);
        put_int(buf, id);
        put(buf, r#","error":{"code":"#);
        put_int(buf, self.cdp_code);
        put(buf, r#","message":"#);
        put_str(buf, self.message);
        put(buf, r#","data":"#);
        put_str(buf, self.label);
        put(buf, "}");
        if let Some(session_id) = session_id {
            put(buf, r#","sessionId":"#);
            put_str(buf, session_id);
        }
        put(buf, "}");
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
struct Client {
    root: Option<SessionKey>,
    next_ticket: u64,

    held: Option<VecDeque<Option<BytesMut>>>,
}

impl Client {
    fn new(ordering: ReplyOrdering) -> Self {
        Self {
            root: None,
            next_ticket: 0,
            held: match ordering {
                ReplyOrdering::ArrivalOrder => None,
                ReplyOrdering::RequestOrder => Some(VecDeque::new()),
            },
        }
    }

    fn issue_ticket(&mut self) -> u64 {
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        if let Some(held) = &mut self.held {
            held.push_back(None);
        }
        ticket
    }

    fn deliver(
        &mut self,
        id: ClientId,
        ticket: u64,
        out: &mut MuxOutput,
        encode: impl FnOnce(&mut BytesMut),
    ) {
        let destination = Destination::Client(id);
        let Some(held) = &mut self.held else {
            out.push(destination, encode);
            return;
        };
        let oldest = self.next_ticket - held.len() as u64;
        if ticket != oldest {
            let mut reply = BytesMut::new();
            encode(&mut reply);
            if let Some(slot) = held.get_mut((ticket - oldest) as usize) {
                *slot = Some(reply);
            }
            return;
        }
        out.push(destination, encode);
        held.pop_front();
        while let Some(Some(reply)) = held.front() {
            out.push(destination, |buf| buf.extend_from_slice(reply));
            held.pop_front();
        }
    }
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone, PartialEq, Eq, Hash))]
struct Session {
    owner: ClientId,

    parent: Option<SessionKey>,
    wire_id: Box<str>,
    crashed: bool,
}

impl Session {
    fn client_visible_id(&self) -> Option<&str> {
        self.parent.map(|_| &*self.wire_id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ClientCall {
    client: ClientId,
    session: SessionKey,
    id: CallId,
    ticket: u64,

    attaches: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Pending {
    OpenRoot(ClientId),
    Detach,
    Client(ClientCall),
}

#[derive(Deserialize)]
struct SessionRef<'a> {
    #[serde(borrow, rename = "sessionId")]
    session_id: Cow<'a, str>,
}

fn session_ref(payload: Option<&RawValue>) -> Result<Cow<'_, str>, VantaError> {
    let payload = payload.map_or("null", RawValue::get);
    json::decode::<SessionRef<'_>>("CDP session reference", payload.as_bytes())
        .map(|r| r.session_id)
        .map_err(engine_fault)
}

fn engine_fault(error: VantaError) -> VantaError {
    VantaError {
        code: ErrorCode::TransportFailed,
        ..error
    }
}

fn requests_flat_sessions(params: Option<&RawValue>) -> bool {
    #[derive(Deserialize)]
    struct Attach {
        flatten: Option<bool>,
        #[serde(rename = "autoAttach")]
        auto_attach: Option<bool>,
    }
    params
        .and_then(|p| serde_json::from_str::<Attach>(p.get()).ok())
        .is_some_and(|p| p.flatten == Some(true) || p.auto_attach == Some(false))
}

fn works_after_crash(method: &str) -> bool {
    matches!(method, "Page.navigate" | "Page.reload" | "Page.close")
        || method.starts_with("Target.")
        || method.starts_with("Inspector.")
}

#[derive(Debug)]
#[cfg_attr(test, derive(Clone))]
pub struct CdpMux {
    control: Arc<ControlLock>,
    clients: SlotMap<ClientId, Client>,
    sessions: SlotMap<SessionKey, Session>,
    by_wire_id: HashMap<Box<str>, SessionKey>,
    pending: HashMap<u32, Pending>,
    next_engine_id: u32,
}

impl CdpMux {
    pub fn new(control: Arc<ControlLock>) -> Self {
        Self {
            control,
            clients: SlotMap::with_key(),
            sessions: SlotMap::with_key(),
            by_wire_id: HashMap::new(),
            pending: HashMap::new(),
            next_engine_id: 1,
        }
    }

    pub fn control(&self) -> &Arc<ControlLock> {
        &self.control
    }

    pub fn add_client(&mut self, ordering: ReplyOrdering, out: &mut MuxOutput) -> ClientId {
        let client = self.clients.insert(Client::new(ordering));
        let id = self.track(Pending::OpenRoot(client));
        out.push(Destination::Engine, |buf| {
            encode_attach_to_browser_into(buf, id.into());
        });
        client
    }

    pub fn remove_client(&mut self, client: ClientId, out: &mut MuxOutput) {
        let root = self.clients.get(client).and_then(|c| c.root);
        let wire_id = root
            .and_then(|key| self.sessions.get(key))
            .map(|s| s.wire_id.clone());
        self.forget_client(client);
        if let Some(wire_id) = wire_id {
            self.detach(&wire_id, out);
        }
    }

    pub fn handle_client_frame(
        &mut self,
        client_id: ClientId,
        frame: &[u8],
        out: &mut MuxOutput,
    ) -> Result<ClientOutcome, VantaError> {
        let CdpMessage::Request(request) = CdpMessage::decode(frame)? else {
            return Err(json::malformed("CDP request", "not a request"));
        };
        let client = self
            .clients
            .get_mut(client_id)
            .ok_or_else(|| VantaError::new(ErrorCode::NotFound, "unknown CDP client"))?;
        let root = client.root.ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotReady,
                "CDP client is not attached to the engine",
            )
        })?;
        let key = match request.session_id.as_deref() {
            None => Some(root),
            Some(wire_id) => self.by_wire_id.get(wire_id).copied(),
        };
        let session = key
            .and_then(|key| Some((key, self.sessions.get(key)?)))
            .filter(|(key, session)| {
                session.owner == client_id && (request.session_id.is_none() || *key != root)
            });

        let ticket = client.issue_ticket();
        let admitted = match session {
            None => Err(SESSION_NOT_FOUND),
            Some((key, session)) => admit(self.control.mode(), session, &request).map(|()| key),
        };
        let session = match admitted {
            Ok(session) => session,
            Err(rejection) => {
                client.deliver(client_id, ticket, out, |buf| {
                    rejection.encode(buf, request.id, request.session_id.as_deref());
                });
                return Ok(ClientOutcome::Rejected(rejection.code));
            }
        };

        let engine_id = self.track(Pending::Client(ClientCall {
            client: client_id,
            session,
            id: request.id,
            ticket,
            attaches: matches!(
                &*request.method,
                "Target.attachToTarget" | "Target.attachToBrowserTarget"
            ),
        }));
        let forwarded = CdpRequest {
            id: engine_id.into(),
            session_id: self
                .sessions
                .get(session)
                .map(|s| Cow::Borrowed(&*s.wire_id)),
            ..request
        };
        out.push(Destination::Engine, |buf| {
            forwarded.encode_request_into(buf)
        });
        Ok(ClientOutcome::Forwarded)
    }

    pub fn handle_engine_frame(
        &mut self,
        frame: &[u8],
        out: &mut MuxOutput,
    ) -> Result<EngineOutcome, VantaError> {
        match CdpMessage::decode(frame).map_err(engine_fault)? {
            CdpMessage::Response(response) => self.route_response(response, out),
            CdpMessage::Event(event) => self.route_event(event, out),
            CdpMessage::Request(_) => Err(VantaError::new(
                ErrorCode::TransportFailed,
                "engine sent a CDP request",
            )),
        }
    }

    pub fn engine_lost(&mut self, out: &mut MuxOutput) {
        self.fail_calls(|_| true, ENGINE_LOST, out);
        self.pending.clear();
        self.by_wire_id.clear();
        self.sessions.clear();
        self.clients.clear();
    }

    fn route_response(
        &mut self,
        response: CdpResponse<'_>,
        out: &mut MuxOutput,
    ) -> Result<EngineOutcome, VantaError> {
        let Some((engine_id, pending)) = u32::try_from(response.id)
            .ok()
            .and_then(|id| Some((id, *self.pending.get(&id)?)))
        else {
            return Ok(EngineOutcome::Ignored);
        };
        let outcome = match pending {
            Pending::Detach => EngineOutcome::Ignored,
            Pending::OpenRoot(client) => self.open_root(client, &response, out)?,
            Pending::Client(call) => {
                if let (true, Ok(result)) = (call.attaches, &response.outcome) {
                    let wire_id = session_ref(Some(result))?;
                    self.register(&wire_id, call.client, Some(call.session))?;
                }
                if let Some(client) = self.clients.get_mut(call.client) {
                    let reply = CdpResponse {
                        id: call.id,
                        session_id: self
                            .sessions
                            .get(call.session)
                            .and_then(Session::client_visible_id)
                            .map(Cow::Borrowed),
                        ..response
                    };
                    client.deliver(call.client, call.ticket, out, |buf| {
                        reply.encode_response_into(buf);
                    });
                }
                EngineOutcome::Routed(call.client)
            }
        };
        self.pending.remove(&engine_id);
        Ok(outcome)
    }

    fn open_root(
        &mut self,
        client_id: ClientId,
        response: &CdpResponse<'_>,
        out: &mut MuxOutput,
    ) -> Result<EngineOutcome, VantaError> {
        let result = match &response.outcome {
            Ok(result) => result,
            Err(error) => {
                if self.clients.remove(client_id).is_none() {
                    return Ok(EngineOutcome::Ignored);
                }
                let error = VantaError::with_detail(
                    ErrorCode::UnsupportedByEngine,
                    "engine refused a browser session",
                    &*error.message,
                );
                return Ok(EngineOutcome::ClientClosed(client_id, error));
            }
        };
        let wire_id = session_ref(Some(result))?;
        if !self.clients.contains_key(client_id) {
            self.detach(&wire_id, out);
            return Ok(EngineOutcome::Ignored);
        }
        let root = self.register(&wire_id, client_id, None)?;
        if let Some(client) = self.clients.get_mut(client_id) {
            client.root = Some(root);
        }
        Ok(EngineOutcome::ClientReady(client_id))
    }

    fn route_event(
        &mut self,
        event: CdpEvent<'_>,
        out: &mut MuxOutput,
    ) -> Result<EngineOutcome, VantaError> {
        let Some(wire_id) = event.session_id.as_deref() else {
            return self.handle_connection_event(&event, out);
        };
        let Some((key, session)) = self
            .by_wire_id
            .get(wire_id)
            .and_then(|key| Some((*key, self.sessions.get_mut(*key)?)))
        else {
            return Ok(EngineOutcome::Ignored);
        };
        let owner = session.owner;
        match &*event.method {
            "Target.attachedToTarget" => {
                self.register(&session_ref(event.params)?, owner, Some(key))?;
            }
            "Target.detachedFromTarget" => {
                let child = session_ref(event.params)?;
                if let Some(&child) = self.by_wire_id.get(&*child) {
                    self.close_session(child, owner, out)?;
                }
            }
            "Inspector.targetCrashed" => {
                session.crashed = true;
                self.fail_calls(|call| call.session == key, TARGET_CRASHED, out);
            }
            "Inspector.targetReloadedAfterCrash" => session.crashed = false,
            _ => {}
        }
        let forwarded = CdpEvent {
            session_id: self
                .sessions
                .get(key)
                .and_then(Session::client_visible_id)
                .map(Cow::Borrowed),
            ..event
        };
        out.push(Destination::Client(owner), |buf| {
            forwarded.encode_event_into(buf);
        });
        Ok(EngineOutcome::Routed(owner))
    }

    fn handle_connection_event(
        &mut self,
        event: &CdpEvent<'_>,
        out: &mut MuxOutput,
    ) -> Result<EngineOutcome, VantaError> {
        if event.method != "Target.detachedFromTarget" {
            return Ok(EngineOutcome::Ignored);
        }
        let wire_id = session_ref(event.params)?;
        let Some(owner) = self
            .by_wire_id
            .get(&*wire_id)
            .and_then(|key| self.sessions.get(*key))
            .filter(|session| session.parent.is_none())
            .map(|session| session.owner)
        else {
            return Ok(EngineOutcome::Ignored);
        };
        self.fail_calls(|call| call.client == owner, SESSION_DETACHED, out);
        self.forget_client(owner);
        let error = VantaError::new(
            ErrorCode::TransportFailed,
            "engine detached the client's browser session",
        );
        Ok(EngineOutcome::ClientClosed(owner, error))
    }

    fn register(
        &mut self,
        wire_id: &str,
        owner: ClientId,
        parent: Option<SessionKey>,
    ) -> Result<SessionKey, VantaError> {
        if let Some(&key) = self.by_wire_id.get(wire_id) {
            return match self.sessions.get(key) {
                Some(s) if s.owner == owner && s.parent.is_some() == parent.is_some() => Ok(key),
                _ => Err(VantaError::new(
                    ErrorCode::TransportFailed,
                    "engine reused a live session id",
                )),
            };
        }
        let key = self.sessions.insert(Session {
            owner,
            parent,
            wire_id: wire_id.into(),
            crashed: false,
        });
        self.by_wire_id.insert(wire_id.into(), key);
        Ok(key)
    }

    fn close_session(
        &mut self,
        key: SessionKey,
        owner: ClientId,
        out: &mut MuxOutput,
    ) -> Result<(), VantaError> {
        if !self
            .sessions
            .get(key)
            .is_some_and(|s| s.owner == owner && s.parent.is_some())
        {
            return Err(VantaError::new(
                ErrorCode::TransportFailed,
                "engine detached a session on behalf of another client",
            ));
        }
        let mut closing = vec![key];
        let mut next = 0;
        while let Some(&parent) = closing.get(next) {
            let children = self
                .sessions
                .iter()
                .filter(|(_, s)| s.parent == Some(parent));
            closing.extend(children.map(|(key, _)| key));
            next += 1;
        }
        self.fail_calls(
            |call| closing.contains(&call.session),
            SESSION_DETACHED,
            out,
        );
        for key in closing {
            if let Some(session) = self.sessions.remove(key) {
                self.by_wire_id.remove(&session.wire_id);
            }
        }
        Ok(())
    }

    fn forget_client(&mut self, client: ClientId) {
        self.clients.remove(client);
        self.pending
            .retain(|_, p| !matches!(p, Pending::Client(call) if call.client == client));
        let by_wire_id = &mut self.by_wire_id;
        self.sessions.retain(|_, session| {
            let keep = session.owner != client;
            if !keep {
                by_wire_id.remove(&session.wire_id);
            }
            keep
        });
    }

    fn fail_calls(
        &mut self,
        matches: impl Fn(&ClientCall) -> bool,
        rejection: Rejection,
        out: &mut MuxOutput,
    ) {
        let mut failed = Vec::new();
        self.pending.retain(|_, pending| match pending {
            Pending::Client(call) if matches(call) => {
                failed.push(*call);
                false
            }
            _ => true,
        });
        failed.sort_unstable_by_key(|call| (call.client, call.ticket));
        for call in failed {
            let Some(client) = self.clients.get_mut(call.client) else {
                continue;
            };
            let session = self.sessions.get(call.session);
            client.deliver(call.client, call.ticket, out, |buf| {
                rejection.encode(buf, call.id, session.and_then(Session::client_visible_id));
            });
        }
    }

    fn detach(&mut self, wire_id: &str, out: &mut MuxOutput) {
        let id = self.track(Pending::Detach);
        out.push(Destination::Engine, |buf| {
            encode_detach_into(buf, id.into(), wire_id);
        });
    }

    fn track(&mut self, pending: Pending) -> u32 {
        loop {
            let id = self.next_engine_id;
            self.next_engine_id = if id == MAX_ENGINE_ID { 1 } else { id + 1 };
            if let std::collections::hash_map::Entry::Vacant(entry) = self.pending.entry(id) {
                entry.insert(pending);
                return id;
            }
        }
    }
}

fn admit(mode: ControlMode, session: &Session, request: &CdpRequest<'_>) -> Result<(), Rejection> {
    let method = &*request.method;

    if method.starts_with("Input.") {
        match mode {
            ControlMode::AgentActive => {}
            ControlMode::HumanControl => return Err(HUMAN_ACTIVE),
            ControlMode::ReadOnlyLocked => return Err(READ_ONLY),
        }
    }
    match method {
        "Target.sendMessageToTarget" | "Target.exposeDevToolsProtocol" => return Err(TUNNEL),
        "Target.attachToTarget" | "Target.setAutoAttach"
            if !requests_flat_sessions(request.params) =>
        {
            return Err(NOT_FLAT);
        }
        _ => {}
    }
    if session.crashed && !works_after_crash(method) {
        return Err(TARGET_CRASHED);
    }
    Ok(())
}
