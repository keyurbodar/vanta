use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Parser)]
#[command(
    name = "vanta",
    version,
    about = "Vanta CLI, official rmcp stdio server, sandboxed Lua/batch runner, and VPS fleet tool"
)]
pub struct Cli {
    #[arg(long, global = true, env = "VANTA_ENGINE", value_name = "ENGINE")]
    pub engine: Option<String>,

    #[arg(long, global = true, env = "VANTA_CTL_URL", value_name = "URL")]
    pub ctl: Option<String>,

    #[arg(long, global = true, env = "VANTA_CTL_API_TOKEN", value_name = "TOKEN")]
    pub api_token: Option<String>,

    #[arg(long, global = true, env = "VANTA_SESSION", value_name = "ID")]
    pub session: Option<String>,

    #[arg(long, global = true)]
    pub json: bool,

    #[arg(long, global = true, default_value_t = DEFAULT_TIMEOUT_MS, value_name = "MS")]
    pub timeout_ms: u64,

    #[arg(long, global = true, env = "VANTA_STORE_PATH", value_name = "PATH")]
    pub store: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    Commands(CommandsArgs),

    Doctor,

    Fetch(FetchArgs),

    Run(RunArgs),

    Batch(BatchArgs),

    Flow {
        #[command(subcommand)]
        action: FlowCommand,
    },

    Vps {
        #[command(subcommand)]
        action: VpsCommand,
    },

    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },

    Mcp,

    Exec(ExecArgs),

    Open(OpenArgs),

    Snapshot(SnapshotArgs),

    Get {
        #[command(subcommand)]
        kind: GetCommand,
    },

    Click(ClickArgs),

    Fill(FillArgs),

    Headers(HeadersArgs),

    Highlight(HighlightArgs),

    Profiler(ProfilerArgs),

    Script(ScriptArgs),

    #[command(name = "scrollintoview")]
    ScrollIntoView(ScrollIntoViewArgs),

    State(StateArgs),

    Session {
        #[command(subcommand)]
        action: Option<SessionCommand>,
    },

    Profile(ProfileArgs),

    Close(CloseArgs),
}

#[derive(Debug, Clone, Args)]
pub struct CommandsArgs {
    #[arg(long, value_name = "GROUP")]
    pub group: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct FetchArgs {
    pub url: String,

    #[arg(long, default_value = "GET")]
    pub method: String,

    #[arg(long = "header", value_name = "K:V")]
    pub headers: Vec<String>,

    #[arg(long)]
    pub body: Option<String>,

    #[arg(long)]
    pub allow_private: bool,

    #[arg(long, default_value_t = vanta_flow_io::DEFAULT_MAX_REDIRECTS)]
    pub max_redirects: usize,
}

#[derive(Debug, Clone, Args)]
pub struct RunArgs {
    pub script: String,

    #[arg(long)]
    pub inline: bool,

    #[arg(long, value_name = "N")]
    pub max_instructions: Option<u64>,

    #[arg(long, value_name = "MB")]
    pub max_memory_mb: Option<usize>,

    #[arg(long, value_name = "N")]
    pub max_calls: Option<usize>,

    #[arg(long, value_name = "TOOLS")]
    pub tools: Option<String>,

    #[arg(long)]
    pub trace: bool,
}

#[derive(Debug, Clone, Args)]
pub struct BatchArgs {
    pub plan: String,

    #[arg(long)]
    pub inline: bool,

    #[arg(long, value_name = "MB")]
    pub max_memory_mb: Option<usize>,

    #[arg(long, value_name = "N")]
    pub max_calls: Option<usize>,

    #[arg(long, value_name = "TOOLS")]
    pub tools: Option<String>,

    #[arg(long)]
    pub trace: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum FlowCommand {
    List,

    Show { name: String },

    Replay(FlowReplayArgs),

    Delete { name: String },
}

#[derive(Debug, Clone, Args)]
pub struct FlowReplayArgs {
    pub name: String,

    #[arg(long = "param", value_name = "K=V")]
    pub params: Vec<String>,

    #[arg(long = "header", value_name = "K:V")]
    pub headers: Vec<String>,

    #[arg(long)]
    pub allow_private: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum VpsCommand {
    InitScript(VpsInitScriptArgs),

    List,

    Add(VpsAddArgs),

    Remove { id: String },
}

#[derive(Debug, Clone, Args)]
pub struct VpsInitScriptArgs {
    #[arg(long)]
    pub name: String,

    #[arg(long)]
    pub zone: String,

    #[arg(long, value_name = "HOST:PORT")]
    pub ctl_endpoint: Option<String>,

    #[arg(long, value_name = "USER@HOST")]
    pub ssh: Option<String>,

    #[arg(long, default_value_t = 7443)]
    pub listen_port: u16,

    #[arg(
        long,
        default_value = "https://releases.vanta.dev/vanta-node/latest/vanta-node-linux-x86_64"
    )]
    pub binary_url: String,

    #[arg(
        long,
        default_value = "0000000000000000000000000000000000000000000000000000000000000000"
    )]
    pub binary_sha256: String,

    #[arg(long)]
    pub systemd_only: bool,
}

#[derive(Debug, Clone, Args)]
pub struct VpsAddArgs {
    #[arg(long)]
    pub id: String,

    #[arg(long)]
    pub zone: String,

    #[arg(long)]
    pub endpoint: String,

    #[arg(long = "tag")]
    pub tags: Vec<String>,

    #[arg(long = "supported-engine", value_name = "ENGINE")]
    pub engines: Vec<String>,

    #[arg(long, default_value_t = 4096)]
    pub ram_total_mb: u64,
}

#[derive(Debug, Clone, Args)]
pub struct ExecArgs {
    pub command: String,

    #[arg(long, default_value = "{}")]
    pub args_json: String,
}

#[derive(Debug, Clone, Args)]
pub struct OpenArgs {
    pub url: String,
}

#[derive(Debug, Clone, Args)]
pub struct SnapshotArgs {
    #[arg(short = 'i', long)]
    pub interactive: bool,

    #[arg(long)]
    pub diff: bool,
}

#[derive(Debug, Clone, Args)]
pub struct ClickArgs {
    pub target: String,
}

#[derive(Debug, Clone, Args)]
pub struct FillArgs {
    pub target: String,

    pub value: String,
}

#[derive(Debug, Clone, Subcommand)]
pub enum GetCommand {
    Title,

    Url,

    Text {
        target: Option<String>,
    },

    Html {
        target: Option<String>,
    },

    Value {
        target: String,
    },

    Attr {
        target: String,

        attr: String,
    },

    Count {
        target: String,
    },

    Box {
        target: String,
    },

    Styles {
        target: String,

        property: Option<String>,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum SessionCommand {
    List,

    #[command(alias = "new")]
    Create(SessionCreateArgs),

    #[command(aliases = ["get", "inspect"])]
    Info(SessionTargetArgs),

    #[command(alias = "delete")]
    Close(SessionTargetArgs),

    Mint(SessionLinkArgs),

    Url(SessionLinkArgs),

    Takeover(SessionTakeoverArgs),

    #[command(name = "read-only", alias = "read_only")]
    ReadOnly(SessionReadOnlyArgs),

    Hibernate(SessionTargetArgs),

    Resume(SessionTargetArgs),

    Escalate(SessionTargetArgs),
}

#[derive(Debug, Clone, Args)]
pub struct SessionTargetArgs {
    pub target_id: Option<String>,

    #[arg(long = "id", value_name = "ID", conflicts_with = "target_id")]
    pub id_flag: Option<String>,
}

impl SessionTargetArgs {
    pub fn resolved_id(&self) -> Option<String> {
        self.target_id.clone().or_else(|| self.id_flag.clone())
    }
}

#[derive(Debug, Clone, Args)]
pub struct SessionCreateArgs {
    #[arg(long, value_name = "MODE")]
    pub render_mode: Option<String>,

    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,

    #[arg(long, value_name = "ZONE")]
    pub zone: Option<String>,

    #[arg(long)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Args)]
pub struct SessionLinkArgs {
    pub target_id: Option<String>,

    #[arg(long = "id", value_name = "ID", conflicts_with = "target_id")]
    pub id_flag: Option<String>,

    #[arg(long)]
    pub read_only: bool,
}

impl SessionLinkArgs {
    pub fn resolved_id(&self) -> Option<String> {
        self.target_id.clone().or_else(|| self.id_flag.clone())
    }
}

#[derive(Debug, Clone, Args)]
pub struct SessionTakeoverArgs {
    pub target_id: Option<String>,

    #[arg(long = "id", value_name = "ID", conflicts_with = "target_id")]
    pub id_flag: Option<String>,

    #[arg(long)]
    pub release: bool,
}

impl SessionTakeoverArgs {
    pub fn resolved_id(&self) -> Option<String> {
        self.target_id.clone().or_else(|| self.id_flag.clone())
    }
}

#[derive(Debug, Clone, Args)]
pub struct SessionReadOnlyArgs {
    pub target_id: Option<String>,

    #[arg(long = "id", value_name = "ID", conflicts_with = "target_id")]
    pub id_flag: Option<String>,

    #[arg(long)]
    pub disable: bool,
}

impl SessionReadOnlyArgs {
    pub fn resolved_id(&self) -> Option<String> {
        self.target_id.clone().or_else(|| self.id_flag.clone())
    }
}

#[derive(Debug, Clone, Args)]
pub struct ProfileArgs {
    #[arg(default_value = "list")]
    pub action: String,

    #[arg(long)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct CloseArgs {
    #[arg(long)]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DaemonCommand {
    Status,

    Stop,
}

#[derive(Debug, Clone, Args)]
pub struct HeadersArgs {
    #[arg(long = "header", value_name = "K:V")]
    pub headers: Vec<String>,

    #[arg(long)]
    pub clear: bool,

    #[arg(long = "headers-json", value_name = "JSON")]
    pub headers_json: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct HighlightArgs {
    pub target: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ProfilerArgs {
    pub action: String,

    #[arg(long, value_name = "PATH")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ScriptArgs {
    pub script: String,

    #[arg(long)]
    pub inline: bool,

    #[arg(long, value_name = "N")]
    pub max_steps: Option<usize>,

    #[arg(long, value_name = "N")]
    pub max_instructions: Option<u64>,
}

#[derive(Debug, Clone, Args)]
pub struct ScrollIntoViewArgs {
    pub target: String,
}

#[derive(Debug, Clone, Args)]
pub struct StateArgs {
    pub action: String,

    #[arg(long, value_name = "PATH")]
    pub path: Option<String>,

    #[arg(long = "state-json", value_name = "JSON")]
    pub state_json: Option<String>,
}
