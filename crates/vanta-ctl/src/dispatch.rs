use crate::ControlPlane;
use crate::batch::needs_control_plane;
use crate::error::{invalid, not_found};
use crate::sessions::{CreateSessionRequest, LOCAL_NODE_ID, is_live, redacted};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Instant;
use vanta_flow_core::FlowHeader;
use vanta_flow_io::FetchRequest;
use vanta_mcp::{DEFAULT_TIMEOUT_MS, McpCommandExecutor, async_trait};
use vanta_policy::{Decision, enforce_command_allowed};
use vanta_proto::{
    CommandRequest, CommandResponse, CommandSpec, ControlMode, ErrorCode, SessionState, VantaError,
    find_command,
};
use vanta_store::SessionRecord;

const MAX_TIMEOUT_MS: u64 = 30 * 60 * 1000;

pub(crate) fn is_control_command(name: &str) -> bool {
    matches!(
        name,
        "session" | "profile" | "vps" | "flow" | "fetch" | "auth" | "close"
    )
}

#[async_trait]
impl McpCommandExecutor for ControlPlane {
    async fn execute(&self, request: CommandRequest) -> CommandResponse {
        let started = Instant::now();
        let outcome = self.dispatch(request).await;
        outcome.unwrap_or_else(|error| CommandResponse::err(error, elapsed_ms(started)))
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl ControlPlane {
    fn enforce_policy(&self, request: &CommandRequest) -> Result<(), VantaError> {
        match self.policy.evaluate(request) {
            Decision::Allow => Ok(()),
            Decision::Deny { error } => Err(error),
            Decision::Confirm { reason } => Err(VantaError::with_detail(
                ErrorCode::PolicyDenied,
                reason,
                "allow this exact action in the control plane's policy file to approve it",
            )),
        }
    }

    pub(crate) fn enforce_route_policy(
        &self,
        command: &str,
        action: &str,
        name: &str,
    ) -> Result<(), VantaError> {
        self.enforce_policy(&CommandRequest {
            session_id: None,
            command: command.to_owned(),
            args_json: json!({ "action": action, "name": name }).to_string(),
            timeout_ms: 0,
        })
    }

    fn check_destinations(&self, request: &CommandRequest) -> Result<(), VantaError> {
        let args: Value = serde_json::from_str(&request.args_json)
            .map_err(|e| invalid(format!("arguments are not a JSON object: {e}")))?;
        self.check_urls(&request.command, &args)
    }

    fn check_urls(&self, command: &str, args: &Value) -> Result<(), VantaError> {
        if command == "batch" {
            for step in args["steps"].as_array().into_iter().flatten() {
                let name = step["command"].as_str().unwrap_or_default();
                self.check_urls(name, &step["args"])?;
            }
            return Ok(());
        }
        for (name, value) in args.as_object().into_iter().flatten() {
            let Some(text) = value.as_str() else { continue };
            let is_destination = match command {
                "wait" | "network" => false,

                "auth" => false,

                "diff" => name == "url" || text.contains("://"),
                _ => name == "url",
            };
            if is_destination {
                self.egress.check_url(text)?;
            }
        }
        Ok(())
    }

    async fn dispatch(&self, mut request: CommandRequest) -> Result<CommandResponse, VantaError> {
        let started = Instant::now();
        let spec =
            find_command(&request.command).ok_or_else(|| not_found("command", &request.command))?;
        if request.timeout_ms == 0 {
            request.timeout_ms = DEFAULT_TIMEOUT_MS;
        }
        request.timeout_ms = request.timeout_ms.min(MAX_TIMEOUT_MS);
        self.enforce_policy(&request)?;
        self.check_destinations(&request)?;

        let data = match spec.name {
            "session" => self.session_command(&request).await?,
            "profile" => self.profile_command(&request)?,
            "vps" => self.vps_command(&request)?,
            "flow" => self.flow_command(&request)?,
            "fetch" => self.fetch_command(&request).await?,
            "auth" => self.auth_command(&request)?,
            "batch" if needs_control_plane(&request) => self.run_mixed_batch(&request).await?,
            "close" => {
                let session = self.target_session(&request)?.ok_or_else(no_session)?;
                to_json(redacted(self.close_session(&session.id).await?))?
            }
            _ => return self.browser_command(spec, request).await,
        };
        Ok(CommandResponse::ok(data.to_string(), elapsed_ms(started)))
    }

    async fn session_command(&self, request: &CommandRequest) -> Result<Value, VantaError> {
        let (action, mut args) = action_and_args(request)?;
        if action == "list" {
            return Ok(json!({ "sessions": self.redacted_sessions()? }));
        }
        if action == "create" {
            let create: CreateSessionRequest = serde_json::from_value(Value::Object(args))
                .map_err(|e| invalid(format!("cannot read session options: {e}")))?;
            return to_json(self.create_session(create).await?);
        }
        let id = match take_string(&mut args, "id")? {
            Some(id) => id,
            None => self.target_session(request)?.ok_or_else(no_session)?.id,
        };
        match action.as_str() {
            "get" | "inspect" | "info" => to_json(self.view(self.session(&id)?)?),
            "url" => {
                let view = self.view(self.live_session(&id)?)?;
                let url = json!(view.live_view_url);
                let mut view = to_json(view)?;
                view["url"] = url;
                Ok(view)
            }
            "mint" => to_json(self.mint_link(&id, args)?),
            "takeover" => to_json(self.take_over(&id).await?),
            "release" => to_json(self.view(self.release_control(&id).await?)?),
            "read_only" | "read-only" => match args.remove("read_only") {
                None | Some(Value::Bool(true)) => to_json(self.lock_read_only(&id).await?),
                Some(Value::Bool(false)) => Err(VantaError::new(
                    ErrorCode::ReadOnlyViolation,
                    "a read-only lock is permanent: create a new session instead",
                )),
                Some(_) => Err(invalid("'read_only' must be true or false")),
            },
            "hibernate" => to_json(self.hibernate_session(&id).await?),
            "resume" => to_json(self.resume_session(&id).await?),
            "close" => to_json(redacted(self.close_session(&id).await?)),
            "escalate" => to_json(self.escalate_session(&id).await?),
            _ => Err(unknown_action(
                "session",
                "list, create, info, url, mint, takeover, release, read_only, hibernate, resume, \
                 escalate, close",
            )),
        }
    }

    fn profile_command(&self, request: &CommandRequest) -> Result<Value, VantaError> {
        let (action, mut args) = action_and_args(request)?;
        if action == "list" {
            return Ok(json!({ "profiles": self.store.list_profiles()? }));
        }
        let name = require_string(&mut args, "name")?;
        match action.as_str() {
            "get" | "inspect" => {}
            "create" => {
                let _transition = self.transitions.lock();
                self.ensure_profile(&name)?;
            }
            "delete" => {
                self.delete_profile(&name)?;
                return Ok(json!({ "deleted": name }));
            }
            _ => return Err(unknown_action("profile", "list, get, create, delete")),
        }
        to_json(self.profile(&name)?)
    }

    fn vps_command(&self, request: &CommandRequest) -> Result<Value, VantaError> {
        let (action, mut args) = action_and_args(request)?;
        if action == "list" {
            return Ok(json!({ "nodes": self.nodes()? }));
        }
        let name = require_string(&mut args, "name")?;
        match action.as_str() {
            "get" | "inspect" => to_json(self.node(&name)?),
            "remove" => {
                self.remove_node(&name, false)?;
                Ok(json!({ "deleted": name }))
            }
            _ => Err(unknown_action("vps", "list, inspect, remove")),
        }
    }

    fn flow_command(&self, request: &CommandRequest) -> Result<Value, VantaError> {
        let (action, mut args) = action_and_args(request)?;
        if action == "list" {
            return Ok(json!({ "flows": self.store.list_flows()? }));
        }
        let name = require_string(&mut args, "name")?;
        match action.as_str() {
            "get" | "inspect" => to_json(self.flow(&name)?),
            "delete" => {
                self.delete_flow(&name)?;
                Ok(json!({ "deleted": name }))
            }
            _ => Err(unknown_action("flow", "list, inspect, delete")),
        }
    }

    async fn fetch_command(&self, request: &CommandRequest) -> Result<Value, VantaError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            url: String,
            method: Option<String>,
            #[serde(default)]
            headers: BTreeMap<String, String>,
            body: Option<String>,
            max_redirects: Option<usize>,
        }
        let args: Args = serde_json::from_str(&request.args_json)
            .map_err(|e| invalid(format!("cannot read fetch options: {e}")))?;
        let mut fetch = FetchRequest::get(args.url);
        if let Some(method) = args.method {
            fetch.method = method;
        }
        if let Some(limit) = args.max_redirects {
            fetch.max_redirects = limit.min(fetch.max_redirects);
        }
        fetch.headers = args
            .headers
            .into_iter()
            .map(|(name, value)| FlowHeader { name, value })
            .collect();
        fetch.body = args.body;
        fetch.timeout_ms = request.timeout_ms;
        let page = self.tier0.fetch(fetch).await?;
        for url in page.redirect_chain.iter().chain([&page.final_url]) {
            self.policy.domains().check_url(url)?;
        }
        to_json(page)
    }

    fn target_session(
        &self,
        request: &CommandRequest,
    ) -> Result<Option<SessionRecord>, VantaError> {
        if let Some(id) = &request.session_id {
            return self.live_session(id).map(Some);
        }
        let preparing = self.preparing.lock().clone();
        Ok(self
            .sessions()?
            .into_iter()
            .filter(|session| {
                is_live(session.state)
                    && session.state != SessionState::Hibernated
                    && !preparing.contains(&session.id)
            })
            .max_by_key(|session| session.updated_at_ms))
    }

    async fn browser_command(
        &self,
        spec: &CommandSpec,
        mut request: CommandRequest,
    ) -> Result<CommandResponse, VantaError> {
        let mut created = false;
        let session = match self.target_session(&request)? {
            Some(session) => session,
            None if spec.name == "open" => {
                created = true;
                let made = self.create_session(CreateSessionRequest::default()).await?;

                self.session(&made.session.id)?
            }
            None if spec.requires_session => return Err(no_session()),
            None => {
                let local = self.config.local_executor.as_ref().ok_or_else(no_session)?;
                return Ok(local.execute(request).await);
            }
        };
        let mode = if session.read_only {
            ControlMode::ReadOnlyLocked
        } else {
            session.control_mode
        };
        enforce_control(mode, &request)?;
        let _active = self.begin_activity(&session);
        self.ensure_started(&session).await?;
        request.session_id = Some(session.id.clone());
        let outcome = self.run_on_node(&session, request).await;
        if outcome.as_ref().is_ok_and(|response| response.ok) {
            self.mark_active(&session.id)?;
        } else if created {
            self.close_session(&session.id).await?;
        }
        outcome
    }

    pub(crate) async fn run_on_node(
        &self,
        session: &SessionRecord,
        request: CommandRequest,
    ) -> Result<CommandResponse, VantaError> {
        if session.node_id == LOCAL_NODE_ID {
            let local = self.config.local_executor.as_ref().ok_or_else(|| {
                VantaError::new(
                    ErrorCode::NotReady,
                    "this control plane no longer runs local sessions",
                )
            })?;
            return Ok(local.execute(request).await);
        }
        let node = self.node(&session.node_id)?;

        let repeatable = enforce_command_allowed(ControlMode::ReadOnlyLocked, &request).is_ok();
        self.mesh.exec(&node, request, repeatable).await
    }
}

fn enforce_control(mode: ControlMode, request: &CommandRequest) -> Result<(), VantaError> {
    if mode != ControlMode::HumanControl {
        return enforce_command_allowed(mode, request);
    }
    enforce_command_allowed(ControlMode::ReadOnlyLocked, request).map_err(|error| {
        if error.code != ErrorCode::ReadOnlyViolation {
            return error;
        }
        VantaError::new(
            ErrorCode::HumanTakeoverActive,
            "a person has control of this session: wait until they release it",
        )
    })
}

fn no_session() -> VantaError {
    VantaError::new(
        ErrorCode::NotFound,
        "no session is open: create one or name it in 'session_id'",
    )
}

pub(crate) fn unknown_action(command: &str, known: &str) -> VantaError {
    invalid(format!(
        "the control plane's '{command}' actions are: {known}"
    ))
}

pub(crate) fn to_json(value: impl Serialize) -> Result<Value, VantaError> {
    serde_json::to_value(value).map_err(|e| {
        VantaError::with_detail(ErrorCode::Internal, "cannot encode result", e.to_string())
    })
}

pub(crate) fn action_and_args(
    request: &CommandRequest,
) -> Result<(String, Map<String, Value>), VantaError> {
    let mut args: Map<String, Value> = serde_json::from_str(&request.args_json)
        .map_err(|e| invalid(format!("arguments are not a JSON object: {e}")))?;
    let action = require_string(&mut args, "action")?;
    Ok((action, args))
}

pub(crate) fn require_string(
    args: &mut Map<String, Value>,
    name: &str,
) -> Result<String, VantaError> {
    take_string(args, name)?.ok_or_else(|| invalid(format!("'{name}' is required")))
}

pub(crate) fn take_string(
    args: &mut Map<String, Value>,
    name: &str,
) -> Result<Option<String>, VantaError> {
    match args.remove(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(invalid(format!("'{name}' must be a string"))),
    }
}
