use crate::host::{HostSet, parse_url};
use crate::json::parse_strict;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use vanta_proto::{
    CommandGroup, CommandRequest, CommandSpec, ControlMode, ErrorCode, VantaError,
    canonical_commands, find_command,
};

const MAX_BATCH_DEPTH: usize = 4;

const MIN_TOKEN_LEN: usize = 32;

fn denied(message: impl Into<String>, target: &str) -> VantaError {
    VantaError::with_detail(ErrorCode::PolicyDenied, message, target)
}

fn bad_args(command: &str, why: &str) -> VantaError {
    VantaError::with_detail(
        ErrorCode::InvalidArgument,
        format!("cannot check '{command}': {why}"),
        command,
    )
}

#[derive(Debug)]
struct Action {
    spec: &'static CommandSpec,
    verb: Option<String>,

    url: Option<String>,
}

impl Action {
    fn label(&self) -> String {
        match &self.verb {
            Some(verb) => format!("{}.{verb}", self.spec.name),
            None => self.spec.name.to_string(),
        }
    }
}

fn read_actions(request: &CommandRequest) -> Result<Vec<Action>, VantaError> {
    let args = parse_args(&request.command, &request.args_json)?;
    let mut actions = Vec::new();
    collect_actions(&request.command, &args, 0, &mut actions)?;
    Ok(actions)
}

fn parse_args(command: &str, args_json: &str) -> Result<Map<String, Value>, VantaError> {
    match parse_strict(args_json) {
        Ok(Value::Object(args)) => Ok(args),
        Ok(_) => Err(bad_args(command, "arguments are not an object")),
        Err(_) => Err(bad_args(command, "arguments are not JSON with unique keys")),
    }
}

fn collect_actions(
    command: &str,
    args: &Map<String, Value>,
    depth: usize,
    out: &mut Vec<Action>,
) -> Result<(), VantaError> {
    let spec = find_command(command).ok_or_else(|| denied("unknown command", command))?;
    let verb = string_arg(command, args, "action")?
        .map(|verb| {
            normalize_verb(verb).ok_or_else(|| bad_args(command, "'action' is not a plain word"))
        })
        .transpose()?;

    if command == "find"
        && let Some(verb) = verb.as_deref().filter(|verb| *verb != "text")
    {
        let spec = find_command(verb)
            .filter(|spec| spec.group == CommandGroup::Interact && spec.name != "find")
            .ok_or_else(|| bad_args(command, "'action' is not an interaction"))?;
        out.push(Action {
            spec,
            verb: None,
            url: None,
        });
    }
    let url = match command {
        "open" | "fetch" | "tab" => string_arg(command, args, "url")?.map(str::to_owned),
        _ => None,
    };
    out.push(Action { spec, verb, url });
    if command != "batch" {
        return Ok(());
    }
    if depth >= MAX_BATCH_DEPTH {
        return Err(bad_args(command, "steps are nested too deeply"));
    }
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| bad_args(command, "'steps' is not a list"))?;
    let no_args = Map::new();
    for step in steps {
        let step = step
            .as_object()
            .ok_or_else(|| bad_args(command, "a step is not an object"))?;
        let name = string_arg(command, step, "command")?
            .ok_or_else(|| bad_args(command, "a step has no 'command'"))?;
        let step_args = match step.get("args") {
            None => &no_args,
            Some(Value::Object(args)) => args,
            Some(_) => return Err(bad_args(command, "a step's 'args' is not an object")),
        };
        collect_actions(name, step_args, depth + 1, out)?;
    }
    Ok(())
}

fn string_arg<'a>(
    command: &str,
    args: &'a Map<String, Value>,
    name: &str,
) -> Result<Option<&'a str>, VantaError> {
    match args.get(name) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(bad_args(command, &format!("'{name}' is not a string"))),
    }
}

fn normalize_verb(verb: &str) -> Option<String> {
    let plain = !verb.is_empty()
        && verb
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    plain.then(|| verb.to_ascii_lowercase().replace('-', "_"))
}

const CATEGORIES: [&str; 14] = [
    "navigate", "click", "fill", "interact", "eval", "download", "upload", "snapshot", "scroll",
    "wait", "read", "get", "network", "state",
];

fn action_categories(command: &str, verb: &str) -> &'static [&'static str] {
    match command {
        "open" | "back" | "forward" | "reload" => &["navigate"],
        "tab" if matches!(verb, "open" | "new") => &["navigate"],
        "click" | "dblclick" => &["click"],
        "fill" | "type" | "select" | "check" | "uncheck" => &["fill"],
        "keyboard" if matches!(verb, "insert" | "type") => &["fill"],
        "computer" => match verb {
            "click" | "click_mouse" => &["click"],
            "type" | "type_text" => &["fill"],
            "scroll" => &["scroll"],
            "screenshot" => &["snapshot"],
            "press_key" | "move_mouse" | "drag_mouse" => &["interact"],
            _ => &["interact", "click", "fill", "scroll"],
        },
        "keyboard" | "hover" | "focus" | "drag" | "press" | "mouse" => &["interact"],
        "eval" => &["eval"],
        "download" => &["download"],
        "upload" => &["upload"],
        "snapshot" | "screenshot" | "pdf" | "diff" => &["snapshot"],
        "scroll" => &["scroll"],
        "wait" => &["wait"],
        "read" | "fetch" => &["read"],
        "get" | "is" | "find" => &["get"],
        "network" | "set" => &["network"],
        "cookies" | "storage" => &["state"],
        _ => &[],
    }
}

fn is_destructive(command: &str, verb: &str) -> bool {
    if command == "proc" {
        return !matches!(verb, "list" | "status" | "stdout");
    }
    let first_word = verb.split('_').next().unwrap_or_default();
    matches!(
        first_word,
        "delete" | "remove" | "rm" | "rmdir" | "clear" | "purge" | "destroy" | "kill" | "drain"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DefaultAction {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActionPolicyConfig {
    pub default: Option<DefaultAction>,
    pub allow: Vec<String>,
    pub confirm: Vec<String>,
    pub deny: Vec<String>,

    pub confirm_destructive: bool,

    pub allowed_domains: Option<Vec<String>>,
    pub denied_domains: Vec<String>,
}

impl Default for ActionPolicyConfig {
    fn default() -> Self {
        Self {
            default: None,
            allow: Vec::new(),
            confirm: Vec::new(),
            deny: Vec::new(),
            confirm_destructive: true,
            allowed_domains: None,
            denied_domains: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Confirm { reason: String },
    Deny { error: VantaError },
}

#[derive(Debug, Clone)]
pub struct ActionPolicy {
    default: DefaultAction,
    confirm_destructive: bool,
    allow: BTreeSet<String>,
    confirm: BTreeSet<String>,
    deny: BTreeSet<String>,
    domains: DomainPolicy,
}

impl ActionPolicy {
    pub fn new(config: &ActionPolicyConfig) -> Result<Self, VantaError> {
        let implied = if config.allow.is_empty() {
            DefaultAction::Allow
        } else {
            DefaultAction::Deny
        };
        Ok(Self {
            default: config.default.unwrap_or(implied),
            confirm_destructive: config.confirm_destructive,
            allow: entry_names(&config.allow)?,
            confirm: entry_names(&config.confirm)?,
            deny: entry_names(&config.deny)?,
            domains: DomainPolicy::new(config.allowed_domains.as_deref(), &config.denied_domains)?,
        })
    }

    pub fn domains(&self) -> &DomainPolicy {
        &self.domains
    }

    pub fn evaluate(&self, request: &CommandRequest) -> Decision {
        let actions = match read_actions(request) {
            Ok(actions) => actions,
            Err(error) => return Decision::Deny { error },
        };
        let mut strictest = Decision::Allow;
        for action in &actions {
            match self.decide(action) {
                Decision::Allow => {}
                confirm @ Decision::Confirm { .. } => strictest = confirm,
                deny @ Decision::Deny { .. } => return deny,
            }
        }
        strictest
    }

    fn decide(&self, action: &Action) -> Decision {
        let command = action.spec.name;
        let verb = action.verb.as_deref().unwrap_or_default();
        let label = action.label();
        let categories = action_categories(command, verb);
        let named_in = |rules: &BTreeSet<String>| {
            rules.contains(&label)
                || rules.contains(command)
                || categories.iter().any(|category| rules.contains(*category))
        };

        if named_in(&self.deny) {
            return Decision::Deny {
                error: denied(format!("action '{label}' is denied by policy"), &label),
            };
        }
        let allowed = self.default == DefaultAction::Allow
            || self.allow.contains(&label)
            || self.allow.contains(command)
            || (!categories.is_empty() && categories.iter().all(|c| self.allow.contains(*c)));
        let needs_confirm = named_in(&self.confirm);
        if !allowed && !needs_confirm {
            return Decision::Deny {
                error: denied(format!("action '{label}' is not in the allow list"), &label),
            };
        }
        if let Some(url) = &action.url
            && self.domains.is_restricted()
            && let Err(error) = self.domains.check_url(url)
        {
            return Decision::Deny { error };
        }
        if needs_confirm {
            return Decision::Confirm {
                reason: format!("action '{label}' needs confirmation"),
            };
        }
        let pre_approved = action.verb.is_some() && self.allow.contains(&label);
        if self.confirm_destructive && is_destructive(command, verb) && !pre_approved {
            return Decision::Confirm {
                reason: format!("action '{label}' is destructive"),
            };
        }
        Decision::Allow
    }
}

fn entry_names(entries: &[String]) -> Result<BTreeSet<String>, VantaError> {
    entries.iter().map(|entry| entry_name(entry)).collect()
}

fn entry_name(entry: &str) -> Result<String, VantaError> {
    let name = entry.trim().to_ascii_lowercase();
    let known = match name.split_once('.') {
        None => (find_command(&name).is_some() || CATEGORIES.contains(&name.as_str()))
            .then(|| name.clone()),
        Some((command, verb)) => find_command(command)
            .and(normalize_verb(verb))
            .map(|verb| format!("{command}.{verb}")),
    };
    known.ok_or_else(|| {
        VantaError::with_detail(
            ErrorCode::InvalidArgument,
            "policy entry names no known action or category",
            entry,
        )
    })
}

#[derive(Debug, Clone, Default)]
pub struct DomainPolicy {
    allow: Option<HostSet>,
    deny: Option<HostSet>,
}

impl DomainPolicy {
    pub fn new(allow: Option<&[String]>, deny: &[String]) -> Result<Self, VantaError> {
        if allow.is_some_and(<[String]>::is_empty) {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "domain allowlist is empty: name a domain or remove the list",
            ));
        }
        Ok(Self {
            allow: allow.map(HostSet::from_patterns).transpose()?,
            deny: (!deny.is_empty())
                .then(|| HostSet::from_patterns(deny))
                .transpose()?,
        })
    }

    fn is_restricted(&self) -> bool {
        self.allow.is_some() || self.deny.is_some()
    }

    pub fn check_url(&self, url: &str) -> Result<(), VantaError> {
        let Some(url) = parse_url(url)? else {
            return Ok(());
        };
        let host = url.host.text();
        if self.deny.as_ref().is_some_and(|deny| deny.contains(&host)) {
            return Err(denied("domain is denied by policy", &host));
        }
        if self.allow.as_ref().is_some_and(|set| !set.contains(&host)) {
            return Err(denied("domain is not in the allowed domains list", &host));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolSurface {
    Mcp,
    Lua,
}

#[derive(Debug, Clone)]
pub struct ToolAllowlist {
    tools: BTreeSet<&'static str>,
}

impl ToolAllowlist {
    pub fn new(surface: ToolSurface, requested: Option<&[String]>) -> Result<Self, VantaError> {
        let exposed = canonical_commands()
            .iter()
            .filter(|spec| match surface {
                ToolSurface::Mcp => spec.expose_mcp,
                ToolSurface::Lua => spec.expose_lua,
            })
            .map(|spec| spec.name)
            .collect::<BTreeSet<_>>();
        let Some(requested) = requested else {
            return Ok(Self { tools: exposed });
        };
        let tools = requested
            .iter()
            .map(|name| {
                exposed.get(name.trim()).copied().ok_or_else(|| {
                    VantaError::with_detail(
                        ErrorCode::InvalidArgument,
                        "no such tool on this surface",
                        name,
                    )
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { tools })
    }

    pub fn tools(&self) -> impl Iterator<Item = &'static str> {
        self.tools.iter().copied()
    }

    pub fn check(&self, request: &CommandRequest) -> Result<(), VantaError> {
        for action in read_actions(request)? {
            let name = action.spec.name;
            if !self.tools.contains(name) {
                return Err(denied("tool is not allowed for this session", name));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct PendingAction {
    request: CommandRequest,
    expires_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ConfirmationGate {
    pending: BTreeMap<String, PendingAction>,
    ttl_ms: i64,
    max_pending: usize,
}

impl ConfirmationGate {
    pub fn new(ttl_ms: i64, max_pending: usize) -> Self {
        Self {
            pending: BTreeMap::new(),
            ttl_ms,
            max_pending,
        }
    }

    pub fn hold(
        &mut self,
        id: &str,
        request: CommandRequest,
        now_ms: i64,
    ) -> Result<(), VantaError> {
        if id.len() < MIN_TOKEN_LEN {
            return Err(VantaError::new(
                ErrorCode::InvalidArgument,
                "confirmation id is too short to be unguessable",
            ));
        }
        self.pending
            .retain(|_, waiting| waiting.expires_at_ms > now_ms);
        if self.pending.contains_key(id) {
            return Err(VantaError::new(
                ErrorCode::AlreadyExists,
                "confirmation id is already in use",
            ));
        }
        if self.pending.len() >= self.max_pending {
            return Err(VantaError::new(
                ErrorCode::LimitExceeded,
                "too many actions are waiting for confirmation",
            ));
        }
        self.pending.insert(
            id.to_owned(),
            PendingAction {
                request,
                expires_at_ms: now_ms.saturating_add(self.ttl_ms),
            },
        );
        Ok(())
    }

    pub fn confirm(&mut self, id: &str, now_ms: i64) -> Result<CommandRequest, VantaError> {
        let waiting = self.take(id)?;
        if waiting.expires_at_ms <= now_ms {
            return Err(VantaError::new(
                ErrorCode::Timeout,
                "the confirmation expired and the action was denied",
            ));
        }
        Ok(waiting.request)
    }

    pub fn deny(&mut self, id: &str) -> Result<(), VantaError> {
        self.take(id).map(|_| ())
    }

    fn take(&mut self, id: &str) -> Result<PendingAction, VantaError> {
        self.pending.remove(id).ok_or_else(|| {
            VantaError::new(
                ErrorCode::NotFound,
                "no action is waiting under this confirmation id",
            )
        })
    }
}

pub fn wrap_page_content(content: &str, page_url: &str, nonce: &str) -> Result<String, VantaError> {
    if nonce.len() < MIN_TOKEN_LEN || !nonce.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(VantaError::new(
            ErrorCode::InvalidArgument,
            "boundary nonce must be at least 32 letters and digits",
        ));
    }
    if content.contains(nonce) {
        return Err(VantaError::new(
            ErrorCode::PolicyDenied,
            "page content contains the boundary nonce",
        ));
    }
    let origin = match parse_url(page_url) {
        Ok(Some(url)) => url.origin(),
        Ok(None) => "about:blank".to_owned(),
        Err(_) => "unknown".to_owned(),
    };
    Ok(format!(
        "--- VANTA_PAGE_CONTENT nonce={nonce} origin={origin} ---\n\
         {content}\n\
         --- END_VANTA_PAGE_CONTENT nonce={nonce} ---"
    ))
}

pub const READ_ONLY_COMMANDS: &[&str] = &[
    "read",
    "snapshot",
    "get",
    "is",
    "screenshot",
    "pdf",
    "console",
    "errors",
    "vitals",
    "a11y",
];

pub fn enforce_input_allowed(mode: ControlMode) -> Result<(), VantaError> {
    match mode {
        ControlMode::AgentActive | ControlMode::HumanControl => Ok(()),
        ControlMode::ReadOnlyLocked => Err(VantaError::new(
            ErrorCode::ReadOnlyViolation,
            "this session is read-only",
        )),
    }
}

pub fn enforce_command_allowed(
    mode: ControlMode,
    request: &CommandRequest,
) -> Result<(), VantaError> {
    let Err(refusal) = enforce_input_allowed(mode) else {
        return Ok(());
    };
    let command = request.command.as_str();
    let Some(spec) = find_command(command).filter(|_| READ_ONLY_COMMANDS.contains(&command)) else {
        return Err(refusal);
    };
    let args = parse_args(command, &request.args_json)?;
    let schema: Value = serde_json::from_str(spec.input_schema_json)
        .map_err(|error| VantaError::new(ErrorCode::Internal, error.to_string()))?;
    let known = &schema["properties"];
    if args
        .keys()
        .all(|name| name != "path" && known.get(name).is_some())
    {
        Ok(())
    } else {
        Err(refusal)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewerInput {
    Mouse,
    Wheel,
    Keyboard,
    Touch,
    Ime,
    Clipboard,
    FileDrop,
    Resize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewerMessage {
    SetReadOnly(bool),
    TakeControl,
    ReleaseControl,
    Input(ViewerInput),
    Heartbeat,
    KeyframeRequest,
    Signaling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ViewerEffect {
    Passive,

    ReadOnlyChanged(bool),

    SwitchMode(ControlMode),

    DeliverInput(ViewerInput),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewerAccess {
    link_read_only: bool,
    requested_read_only: bool,
}

impl ViewerAccess {
    pub fn from_link(link_read_only: bool) -> Self {
        Self {
            link_read_only,
            requested_read_only: false,
        }
    }

    pub fn effective_mode(self, session: ControlMode) -> ControlMode {
        if self.link_read_only || self.requested_read_only {
            ControlMode::ReadOnlyLocked
        } else {
            session
        }
    }

    pub fn handle(
        &mut self,
        session: ControlMode,
        message: ViewerMessage,
    ) -> Result<ViewerEffect, VantaError> {
        let gate = enforce_input_allowed(self.effective_mode(session));
        match message {
            ViewerMessage::SetReadOnly(read_only) => {
                self.requested_read_only = read_only;
                let locked = self.effective_mode(session) == ControlMode::ReadOnlyLocked;
                Ok(ViewerEffect::ReadOnlyChanged(locked))
            }
            ViewerMessage::Heartbeat
            | ViewerMessage::KeyframeRequest
            | ViewerMessage::Signaling => Ok(ViewerEffect::Passive),
            ViewerMessage::TakeControl => {
                gate.map(|()| ViewerEffect::SwitchMode(ControlMode::HumanControl))
            }
            ViewerMessage::ReleaseControl => {
                gate.map(|()| ViewerEffect::SwitchMode(ControlMode::AgentActive))
            }
            ViewerMessage::Input(input) => gate.map(|()| ViewerEffect::DeliverInput(input)),
        }
    }
}
