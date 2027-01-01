use nanocode::{antigravity::AuthMethod, codex::transport::ApiFormat};
use nanocode_arguments::{self as arguments, Alias, Argument, Choice, Group, Matches, Parser};
use nanocode_observability::ObservabilityOutputArgs;
use std::{
    ffi::OsStr,
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
};
const fn val(
    id: &'static str,
    meta: &'static str,
    p: Parser,
    long: &'static str,
    help: &'static str,
) -> Argument {
    Argument::value(id, meta, p).long(long).help(help)
}
const fn val_env(
    id: &'static str,
    meta: &'static str,
    p: Parser,
    long: &'static str,
    env: &'static str,
    help: &'static str,
) -> Argument {
    Argument::value(id, meta, p).long(long).env(env).help(help)
}
const fn flag(id: &'static str, long: &'static str, help: &'static str) -> Argument {
    Argument::flag(id).long(long).help(help)
}
const fn flag_env(
    id: &'static str,
    long: &'static str,
    env: &'static str,
    help: &'static str,
) -> Argument {
    Argument::flag(id).long(long).env(env).help(help)
}
fn pick<T: Copy>(m: &Matches, id: &str, all: &[T]) -> Option<T> {
    m.choice(id).map(|i| all[i])
}
fn or_vec<T>(a: Vec<T>, b: Vec<T>) -> Vec<T> {
    if a.is_empty() { b } else { a }
}
#[derive(Debug)]
pub struct Cli {
    pub command: Option<Command>,
    pub session: SessionArgs,
    pub observability: ObservabilityOutputArgs,
}
#[derive(Debug)]
pub enum Command {
    Acp(SessionArgs),
    Hand(HandArgs),
    Sessions(SessionsArgs),
    Log(LogArgs),
    Exec(SessionArgs),
    Models {
        all: bool,
    },
    Resume {
        id: Option<String>,
    },
    #[cfg(unix)]
    Cua(CuaArgs),
    #[cfg(unix)]
    Update,
    Setup(SetupArgs),
    Login(LoginArgs),
    Default {
        words: Vec<String>,
    },
}
#[derive(Clone, Debug)]
pub struct LoginArgs {
    pub google: GoogleArgs,
    pub no_browser: bool,
    pub opencode: bool,
}
impl LoginArgs {
    fn from_matches(matches: &Matches) -> Self {
        let (name, m) = matches.subcommand().expect("login requires a subcommand");
        let mut google = GoogleArgs::from_matches(m);
        match name {
            "google" | "opencode" => {}
            "antigravity" => google.auth = Some(GoogleAuthArg::Antigravity),
            "google-ai-plan" => google.auth = Some(GoogleAuthArg::GoogleAiPlan),
            "vertex" => google.auth = Some(GoogleAuthArg::Vertex),
            other => unreachable!("{other} is not a login subcommand"),
        }
        Self {
            google,
            no_browser: name != "opencode" && m.flag("no_browser"),
            opencode: name == "opencode",
        }
    }
}
#[derive(Clone, Debug)]
pub struct SetupArgs {
    pub command: SetupCommand,
}
#[derive(Clone, Debug)]
pub enum SetupCommand {
    Google {
        google: GoogleArgs,
        model: Option<String>,
        check: bool,
        no_browser: bool,
    },
}
impl SetupArgs {
    fn from_matches(matches: &Matches) -> Self {
        let (name, m) = matches.subcommand().expect("setup requires a subcommand");
        let command = match name {
            "google" => SetupCommand::Google {
                google: GoogleArgs::from_matches(m),
                model: m.text("setup_model"),
                check: m.flag("check"),
                no_browser: m.flag("no_browser"),
            },
            other => unreachable!("{other} is not a setup subcommand"),
        };
        Self { command }
    }
}
#[derive(Clone, Debug)]
pub struct CuaArgs {
    pub command: CuaCommand,
}
#[derive(Clone, Debug)]
pub enum CuaCommand {
    Install {
        browser: Vec<String>,
        skip_driver: bool,
    },
    Uninstall {
        browser: Vec<String>,
    },
    Status,
    #[cfg(target_os = "macos")]
    DriverMcp,
    BrowserHost {
        #[allow(dead_code)]
        args: Vec<String>,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HarnessArg {
    Codex,
    Claude,
    Antigravity,
    Pi,
    Freehand,
}
impl HarnessArg {
    const ALL: [Self; 5] = [
        Self::Codex,
        Self::Claude,
        Self::Antigravity,
        Self::Pi,
        Self::Freehand,
    ];
    const CHOICES: [Choice; 5] = [
        Choice::new("codex").help("OpenAI Codex models (ChatGPT login)"),
        Choice::new("claude").help("Anthropic Claude models (Claude Code login)"),
        Choice::new("antigravity").help("Google Antigravity's engine on Gemini models (nanocode login google for a subscription, GEMINI_API_KEY, AGY_LLM_GATEWAY_URL, or Vertex AI after nanocode setup google)"),
        Choice::new("pi").help("Pi 1.8.0 prompt and tool harness running on Claude or OpenAI/GPT models"),
        Choice::new("freehand").help("Freehand 0.2.2 on tempo/ models: one bash tool, a transcript the model edits, and a meter"),
    ];
    pub fn named(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "codex" | "openai" | "chatgpt" => Some(Self::Codex),
            "claude" | "anthropic" => Some(Self::Claude),
            "antigravity" | "google" | "gemini" => Some(Self::Antigravity),
            "pi" => Some(Self::Pi),
            "freehand" => Some(Self::Freehand),
            _ => None,
        }
    }
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Pi => "pi",
            Self::Freehand => "freehand",
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CyberAccessProgramArg {
    Standard,
    DaybreakBlue,
    DaybreakRed,
}
impl CyberAccessProgramArg {
    const ALL: [Self; 3] = [Self::Standard, Self::DaybreakBlue, Self::DaybreakRed];
    const CHOICES: [Choice; 3] = [
        Choice::new("standard"),
        Choice::new("daybreak_blue"),
        Choice::new("daybreak_red"),
    ];
}
impl From<CyberAccessProgramArg> for nanocode::codex::CyberAccessProgram {
    fn from(program: CyberAccessProgramArg) -> Self {
        match program {
            CyberAccessProgramArg::Standard => Self::Standard,
            CyberAccessProgramArg::DaybreakBlue => Self::DaybreakBlue,
            CyberAccessProgramArg::DaybreakRed => Self::DaybreakRed,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexOrchestrationArg {
    CodeMode,
    Direct,
}
impl CodexOrchestrationArg {
    const ALL: [Self; 2] = [Self::CodeMode, Self::Direct];
    const CHOICES: [Choice; 2] = [
        Choice::new("code-mode")
            .help("Codex models call their tools from JavaScript cells (exec and wait)"),
        Choice::new("direct")
            .help("Codex models call their tools directly, as Codex CLI does (the default)"),
    ];
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotifyArg {
    Auto,
    Osc9,
    Osc777,
    Bell,
    Off,
}
impl NotifyArg {
    const ALL: [Self; 5] = [Self::Auto, Self::Osc9, Self::Osc777, Self::Bell, Self::Off];
    const CHOICES: [Choice; 5] = [
        Choice::new("auto")
            .help("Use Rex Activity in Rex when available, desktop notifications in other supported terminals, and the bell elsewhere"),
        Choice::new("osc9").help("A desktop notification with OSC 9"),
        Choice::new("osc777").help("A desktop notification with a title, with OSC 777"),
        Choice::new("bell").help("The terminal bell"),
        Choice::new("off").help("No notification"),
    ];
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttemptPickArg {
    Verifier,
    SelfCheck,
}
impl AttemptPickArg {
    const ALL: [Self; 2] = [Self::Verifier, Self::SelfCheck];
    const CHOICES: [Choice; 2] = [
        Choice::new("verifier").help("A verifier turn checks every finished attempt and picks one"),
        Choice::new("self-check").help("Each attempt names a command that runs the task's checks, which runs again in its copy; the first attempt whose command exits 0 with every counted check passing wins and the rest stop, and when none does nothing is applied"),
    ];
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GatewayArg {
    Openrouter,
    Vercel,
    Cloudflare,
    CloudflareGateway,
}
const API_FORMATS: [Choice; 3] = [
    Choice::new("openai-chat").help("OpenAI Chat Completions, at /v1/chat/completions"),
    Choice::new("openai-responses").help("OpenAI Responses, at /v1/responses"),
    Choice::new("anthropic").help("Anthropic Messages, at /v1/messages"),
];
impl GatewayArg {
    const ALL: [Self; 4] = [
        Self::Openrouter,
        Self::Vercel,
        Self::Cloudflare,
        Self::CloudflareGateway,
    ];
    const CHOICES: [Choice; 4] = [
        Choice::new("openrouter").help("OpenRouter Responses API; key from OPENROUTER_API_KEY"),
        Choice::new("vercel").help("Vercel AI Gateway; key from AI_GATEWAY_API_KEY or VERCEL_OIDC_TOKEN"),
        Choice::new("cloudflare").help("Cloudflare unified API; token from CLOUDFLARE_API_TOKEN, needs --cloudflare-account"),
        Choice::new("cloudflare-gateway").help("Cloudflare AI Gateway OpenAI proxy; OPENAI_API_KEY, CF_AIG_TOKEN for stored keys, or CLOUDFLARE_API_TOKEN for Unified Billing; needs --cloudflare-account and --cloudflare-gateway"),
    ];
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoogleAuthArg {
    Auto,
    Antigravity,
    GoogleAiPlan,
    ApiKey,
    Vertex,
    VertexExpress,
    Gateway,
}
impl GoogleAuthArg {
    const ALL: [Self; 7] = [
        Self::Auto,
        Self::Antigravity,
        Self::GoogleAiPlan,
        Self::ApiKey,
        Self::Vertex,
        Self::VertexExpress,
        Self::Gateway,
    ];
    const CHOICES: [Choice; 7] = [
        Choice::new("auto").help("Pick the first that is configured: AGY_LLM_GATEWAY_URL, GOOGLE_GENAI_USE_VERTEXAI, GEMINI_API_KEY or GOOGLE_API_KEY, then a saved Google AI plan sign-in, then a saved Antigravity subscription, then Application Default Credentials for Vertex AI; explicit Google Cloud project, location or credential paths keep Vertex AI"),
        Choice::new("antigravity").help("Opt in to unsupported Google consumer subscription access; third-party use can restrict your Antigravity or Gemini CLI access"),
        Choice::new("google-ai-plan").help("Your Google AI plan's quota through the Interactions API, after nanocode login google-ai-plan with a Google-approved OAuth client"),
        Choice::new("api-key").help("Gemini API with GEMINI_API_KEY or GOOGLE_API_KEY"),
        Choice::new("vertex").help("Vertex AI with Application Default Credentials (GOOGLE_APPLICATION_CREDENTIALS, gcloud auth application-default login, the metadata server or gcloud)"),
        Choice::new("vertex-express").help("Vertex AI express mode with a GOOGLE_API_KEY express key"),
        Choice::new("gateway").help("An Antigravity LLM gateway at AGY_LLM_GATEWAY_URL"),
    ];
    pub const fn method(self) -> Option<AuthMethod> {
        match self {
            Self::Auto => None,
            Self::Antigravity => Some(AuthMethod::Antigravity),
            Self::GoogleAiPlan => Some(AuthMethod::GoogleAiPlan),
            Self::ApiKey => Some(AuthMethod::ApiKey),
            Self::Vertex => Some(AuthMethod::Vertex),
            Self::VertexExpress => Some(AuthMethod::VertexExpress),
            Self::Gateway => Some(AuthMethod::Gateway),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RunnerModeArg {
    #[default]
    Alongside,
    Replace,
}
impl RunnerModeArg {
    const ALL: [Self; 2] = [Self::Alongside, Self::Replace];
    const CHOICES: [Choice; 2] = [
        Choice::new("alongside")
            .help("Keep local tools; the runner's workspace is reachable under /<runner-name>"),
        Choice::new("replace").help("Run every tool on the runner instead of this machine"),
    ];
}
const TIERS: [Choice; 3] = [
    Choice::new("standard"),
    Choice::new("fast"),
    Choice::new("ultrafast"),
];
const SESSION: Group = Group::new(&[
    Argument::positional("prompt", "PROMPT", Parser::Text).allow_hyphen_values().help("Prompt to send as soon as the session is ready"),
    val_env("model", "MODEL", Parser::Text, "model", "NANOCODE_MODEL", "Model id or alias (see 'nanocode models'); tempo/<model> runs it on the Tempo gateway, paid from your Tempo wallet; defaults to claude-opus-5-5 at xhigh thinking, or to what nc default saved").short('m'),
    val("harness", "HARNESS", Parser::Choice(&HarnessArg::CHOICES), "harness", "Harness to run on: its default model when --model is not given, and the harness for a tempo/ model that is not a Codex or Claude model (Codex unless set)"),
    val("thinking", "THINKING", Parser::Text, "thinking", "Thinking level supported by the model (none, low, medium, high, xhigh, max)").short('t'),
    val("tier", "TIER", Parser::OneOf(&TIERS), "tier", "Service tier; only tiers the model supports are accepted"),
    val_env("context_window", "TOKENS", Parser::U64, "context-window", "NANOCODE_CONTEXT_WINDOW", "The model's context window in tokens, for a model nanocode does not know, such as one on a custom endpoint; a known model's window cannot be raised past its maximum"),
    val_env("max_output_tokens", "TOKENS", Parser::U64, "max-output-tokens", "NANOCODE_MAX_OUTPUT_TOKENS", "Longest reply in tokens the Claude harness asks for (max_tokens); Codex requests carry no reply limit, as Codex's do not"),
    val_env("spend_cap", "USD", Parser::NonEmptyText, "spend-cap", "NANOCODE_SPEND_CAP", "Freehand harness: stop the session before the step that would take its spend past this many US dollars, such as 2.50"),
    flag_env("compact_instructions", "compact-instructions", "NANOCODE_COMPACT_INSTRUCTIONS", "Codex harness: send a model nanocode does not know, such as one on a custom endpoint, nanocode's compact base instructions (about 2 KB) instead of Codex's 17 KB unknown-model prompt; off unless set"),
    val_env("working_state_budget", "TOKENS", Parser::U64, "working-state-budget", "NANOCODE_WORKING_STATE_BUDGET", "Codex harness: once a session's tool results pass this many tokens, elide the oldest ones and large tool inputs into a compact working state block (files patched, commands and exit codes) until --working-state-retain tokens of results remain; off unless set"),
    val_env("working_state_retain", "TOKENS", Parser::U64, "working-state-retain", "NANOCODE_WORKING_STATE_RETAIN", "Tokens of the newest tool results the working state keeps verbatim (defaults to half of --working-state-budget)"),
    val_env("hedge_floor_ms", "MS", Parser::U64, "hedge-floor-ms", "NANOCODE_HEDGE_FLOOR_MS", "Shortest wait in milliseconds for a model request's first response byte before one duplicate request is sent (defaults to 1500; the wait is the model's recent first-byte p90 when that is longer)"),
    val_env("hedge_cap_percent", "PERCENT", Parser::U64, "hedge-cap-percent", "NANOCODE_HEDGE_CAP_PERCENT", "Most duplicate model requests, as a percent of the model's recent requests (defaults to 10; 0 sends none)"),
    val_env("hedge_window", "REQUESTS", Parser::U64, "hedge-window", "NANOCODE_HEDGE_WINDOW", "Recent requests per model that set the first-byte p90 and the duplicate request cap (defaults to 100)"),
    val("cyber_access_program", "PROGRAM", Parser::Choice(&CyberAccessProgramArg::CHOICES), "cyber-access-program", "Request an experimental Cyber access program on Codex models (OpenAI only, not with --gateway), as Codex's --cyber-access-program; omit to use server defaults"),
    val("workspace", "WORKSPACE", Parser::Path, "cd", "Workspace directory (defaults to the current directory)").short('C'),
    Argument::optional_value("resume", "SESSION", Parser::Text).short('r').long("resume").help("Resume a saved session by id or name; without one, pick one interactively"),
    Argument::value("reload_state", "RELOAD_STATE", Parser::Path).long("reload-state").hidden(),
    flag("continue_last", "continue", "Resume the most recent session in this workspace").short('c'),
    val("name", "TITLE", Parser::NonEmptyText, "name", "Title for the session this run starts or resumes, kept instead of a generated one"),
    flag("ephemeral", "ephemeral", "Keep the session in memory only; nothing is saved"),
    val_env("home", "HOME", Parser::Path, "home", "NANOCODE_HOME", "Directory for saved sessions, history, pasted images and mcp.json, the MCP servers to connect in Claude Code's mcpServers format (defaults to ~/.nanocode)"),
    flag("no_reasoning_replay", "no-reasoning-replay", "Leave earlier reasoning out of every request to a custom model (Codex reasoning items, Claude thinking blocks)"),
    val("tool_output_token_limit", "TOKENS", Parser::U64, "tool-output-token-limit", "Codex harness: cut each tool output of a custom model to this many tokens (4 bytes each), head and tail kept, as Codex CLI's tool_output_token_limit does (defaults to 2500, Codex CLI's 10,000 bytes)"),
    flag("lean_tool_arguments", "lean-tool-arguments", "Codex harness: offer a custom model exec_command with only cmd, workdir and yield_time_ms and write_stdin without max_output_tokens, so it emits no default arguments; off unless set"),
    flag("no_mouse", "no-mouse", "Leave mouse capture off so the terminal keeps native text selection"),
    flag_env("no_alt_screen", "no-alt-screen", "NANOCODE_NO_ALT_SCREEN", "Draw on the main screen so transcript lines that scroll off the top stay in the terminal's scrollback, for tmux copy mode and terminal search"),
    flag_env("vim", "vim", "NANOCODE_VIM", "Enable vim modal editing in the composer"),
    val_env("notify", "METHOD", Parser::Choice(&NotifyArg::CHOICES), "notify", "NANOCODE_NOTIFY", "Notify when Nanocode finishes, fails or needs attention while the terminal is unfocused. Choose auto (the default), osc9, osc777, bell or off."),
    val_env("codex_orchestration", "MODE", Parser::Choice(&CodexOrchestrationArg::CHOICES), "codex-orchestration", "NANOCODE_CODEX_ORCHESTRATION", "How Codex models call tools: code-mode (the default, as Codex CLI does) or direct"),
    val_env("direct_tools", "TOOLS", Parser::Text, "direct-tools", "NANOCODE_DIRECT_TOOLS", "Comma-separated tools to offer as direct tool calls as well as inside Code Mode's exec, such as Edit,Write so Claude models edit files without escaping them into JavaScript strings"),
    flag_env("no_codesign", "no-codesign", "NANOCODE_NO_CODESIGN", "Send the stock Codex and Claude Code requests: leave out nanocode's per-model prompt and tool tuning, headless additions, nudges and finish checks"),
    flag("no_subagents", "no-subagents", "Disable subagent tools"),
    flag("subagents", "subagents", "Offer subagent tools to models that get the harness tools directly too (off for them by default)").conflicts(&["no_subagents"]),
    flag_env("lenient_patches", "lenient-patches", "NANOCODE_LENIENT_PATCHES", "Codex harness: apply_patch also matches hunks out of file order and lines that differ only in whitespace runs, and accepts a deleted file added again; Codex CLI rejects these (off by default)"),
    val_env("min_wait_ms", "MS", Parser::U64, "min-wait-ms", "NANOCODE_MIN_WAIT_MS", "Codex harness: exec_command and empty write_stdin polls wait up to this long for the process to exit before they return, at least their requested wait; Codex CLI caps exec_command at 30000 ms (off by default)"),
    val_env("time_limit", "SECONDS", Parser::U64, "time-limit", "NANOCODE_TIME_LIMIT", "Codex harness: exec_command, write_stdin and job results report the seconds left of this wall-clock limit, counted from the start of the run; Codex CLI reports none (off by default)"),
]);
const ATTEMPTS: Group = Group::named("AttemptsArgs", &[
    val("attempts", "N", Parser::U64, "attempts", "Run the prompt as N independent attempts at once, each in its own copy of the workspace in a directory beside it, then a verifier turn that checks the attempts and picks one, whose changes are applied to the workspace"),
    val("attempt_timeout", "SECONDS", Parser::U64, "attempt-timeout", "Stop each attempt, its check command and the verifier after this many seconds; a stopped attempt's copy stays a candidate for the verifier").requires("attempts"),
    val("attempt_pick", "PICK", Parser::Choice(&AttemptPickArg::CHOICES), "attempt-pick", "How the attempt whose changes are applied is picked (default: verifier)").requires("attempts"),
]);
const ESCALATION: Group = Group::named(
    "EscalationArgs",
    &[
        val(
            "escalate_model",
            "MODEL",
            Parser::Text,
            "escalate-model",
            "Continue the prompt on MODEL once the session model makes --escalate-after tool calls in a row that write no file",
        )
        .requires("escalate_after")
        .conflicts(&["attempts"]),
        val(
            "escalate_after",
            "N",
            Parser::U64,
            "escalate-after",
            "Tool calls in a row without a file write that switch the prompt to --escalate-model",
        )
        .requires("escalate_model"),
    ],
);
const EXEC_AUTH: Group = Group::new(&[val(
    "auth_home",
    "DIR",
    Parser::Path,
    "auth-home",
    "Use the subscription logins and refresh state in this absolute directory while keeping sessions in --home (native Codex and Claude models only)",
)]);
const EXEC_OUTPUT: Group = Group::named("ExecOutputArgs", &[
    flag("json", "json", "Write every agent event of the run to stdout as one JSON object per line (the SDK's event wire format: protocol_version, request_id, seq, type, payload) instead of the reply text; the session line stays on stderr").conflicts(&["attempts"]),
]);
const GATEWAY: Group = Group::named("GatewayArgs", &[
    val_env("gateway", "GATEWAY", Parser::Choice(&GatewayArg::CHOICES), "gateway", "NANOCODE_GATEWAY", "Route Codex models (sol, astra, gpt-6.1-sol, gpt-6-astra, terra, luna) through a Responses gateway for this process, including /new, /model and resumed sessions; keys are read from the provider's environment variable and never saved; Claude models keep their own login, and models named tempo/<model> run on the Tempo gateway; restart to change"),
    val_env("cloudflare_account", "ID", Parser::Text, "cloudflare-account", "CLOUDFLARE_ACCOUNT_ID", "Cloudflare account id for --gateway cloudflare or cloudflare-gateway"),
    val_env("cloudflare_gateway", "ID", Parser::Text, "cloudflare-gateway", "CLOUDFLARE_GATEWAY_ID", "Cloudflare AI Gateway id; required for cloudflare-gateway, optional for cloudflare (account default gateway when unset)"),
    val("gateway_base_url", "URL", Parser::Text, "gateway-base-url", "Override the gateway base URL, for example a Cloudflare custom domain").requires("gateway"),
    val("base_url", "URL", Parser::Text, "base-url", "Run this process's models on a custom endpoint; an OpenAI URL without a path gets /v1; needs --api-format, reads keys from the environment (NANOCODE_OPENAI_API_KEY or OPENAI_API_KEY; NANOCODE_ANTHROPIC_API_KEY, NANOCODE_ANTHROPIC_AUTH_TOKEN, ANTHROPIC_API_KEY or ANTHROPIC_AUTH_TOKEN), sends none when none is set, and saves neither the URL nor a key").conflicts(&["gateway", "gateway_base_url", "auth_home"]),
    val("api_format", "FORMAT", Parser::Choice(&API_FORMATS), "api-format", "API a custom endpoint speaks, from --base-url or the NANOCODE_OPENAI_BASE_URL, OPENAI_BASE_URL, NANOCODE_ANTHROPIC_BASE_URL and ANTHROPIC_BASE_URL variables; NANOCODE_API_FORMAT sets it too, and an OpenAI base URL variable alone means openai-responses").conflicts(&["auth_home"]),
    val_env("tempo_currency", "TOKEN", Parser::Text, "tempo-currency", "NANOCODE_TEMPO_CURRENCY", "Token to prefer paying the Tempo gateway in: mach (the default), ousd, usdc.e or a token address; when the gateway does not take it, it is paid in one it does, in a session of its own"),
    val_env("tempo_fee_token", "TOKEN", Parser::Text, "tempo-fee-token", "NANOCODE_TEMPO_FEE_TOKEN", "Token to pay the gas of Tempo gateway session opens and top-ups in, instead of the fee token its payment challenge names: usdc.e, usdt0 or a token address; MACH and OUSD cannot pay gas"),
    val_env("tempo_session", "NAME", Parser::Text, "tempo-session", "NANOCODE_TEMPO_SESSION", "Pay each Tempo service (the Tempo gateway's models and tools, Mercator and the services shell commands reach) from this named session instead of the shared one every process pays it from"),
    flag_env("tempo_close_session", "tempo-close-session", "NANOCODE_TEMPO_CLOSE_SESSION", "Close the Tempo gateway's session and those of the services shell commands paid cooperatively on exit, which returns the unspent deposit at once; the default, so this flag only spells it out. A session another running process still pays from stays open"),
    flag_env("tempo_keep_session", "tempo-keep-session", "NANOCODE_TEMPO_KEEP_SESSION", "Keep the Tempo sessions open on exit for the next run to reuse instead of closing them cooperatively, which leaves their unspent deposit locked until a later run closes them").conflicts(&["tempo_close_session"]),
    val_env("tempo_deposit", "BASE_UNITS", Parser::U128, "tempo-deposit", "NANOCODE_TEMPO_DEPOSIT", "Session deposit and top-up for the Tempo gateway's models and tools, in the token's base units (6 decimals), when it suggests no deposit of its own: 2000000 (2 MACH) unless set"),
    val_env("tempo_tool_deposit", "BASE_UNITS", Parser::U128, "tempo-tool-deposit", "NANOCODE_TEMPO_TOOL_DEPOSIT", "Session deposit and top-up, in base units, for the Tempo gateway's tools and the paid services shell commands reach, when a service suggests no deposit of its own (the Tempo gateway suggests 1 MACH): 100000 (0.1 MACH) unless set"),
    flag_env("no_tempo_tools", "no-tempo-tools", "NANOCODE_NO_TEMPO_TOOLS", "Leave out the paid tools of the Tempo gateway (key-value store, buckets, compute) and Mercator, and the local proxy through which shell commands pay Tempo's services (*.mpp.tempo.xyz), the Tempo gateway and Mercator; every session has them by default and pays from your Tempo wallet (/wallet fund) when one charges. A session whose environment sets its own HTTP(S)_PROXY, ALL_PROXY or CA bundle keeps those and gets no proxy"),
    Argument::repeated("identity_issuer", "URL", Parser::Text).long("identity-issuer").env("NANOCODE_IDENTITY_ISSUER").help("Identity issuer an MPP service may name when it asks for an email pass, repeatable or comma-separated: the address and code go only to these and to an issuer on the service's own origin; https://identity.mpp.tempo.xyz unless set"),
    val_env("identity_email", "ADDRESS", Parser::Text, "identity-email", "NANOCODE_IDENTITY_EMAIL", "Email address to get an email pass for when an MPP service asks for one; without it the session asks (/pass <email>)"),
    Argument::repeated("identity_attestation", "JWS", Parser::Text).long("identity-attestation").env("NANOCODE_IDENTITY_ATTESTATION").help("Email pass already obtained from an issuer, sent in Identity-Attestation to the origin it names until it expires, repeatable or comma-separated"),
]);
const GOOGLE: Group = Group::named(
    "GoogleArgs",
    &[
        val_env(
            "google_auth",
            "METHOD",
            Parser::Choice(&GoogleAuthArg::CHOICES),
            "google-auth",
            "NANOCODE_GOOGLE_AUTH",
            "How the antigravity harness reaches Gemini: auto (the default), antigravity (unsupported consumer subscription), google-ai-plan (your Google AI plan's quota), api-key, vertex, vertex-express or gateway",
        ),
        val(
            "google_project",
            "PROJECT",
            Parser::Text,
            "google-project",
            "Google Cloud project for Vertex AI; defaults to GOOGLE_CLOUD_PROJECT, then the credentials' quota or service account project, the metadata server's, the gcloud configuration's, then the project nanocode setup google saved or found by probing",
        ),
        val(
            "google_location",
            "LOCATION",
            Parser::Text,
            "google-location",
            "Vertex AI location such as us-central1; defaults to GOOGLE_CLOUD_LOCATION, then global",
        ),
    ],
);
const REMOTE: Group = Group::named("RemoteArgs", &[
    val("runner_connect", "WS_URL", Parser::Text, "runner-connect", "Dial a hand started with 'nanocode hand --listen ADDR'").conflicts(&["runner_host"]),
    val("runner_host", "ADDR", Parser::SocketAddress, "runner-host", "Listen on a loopback address for a hand started with 'nanocode hand URL'"),
    val_env("runner_token", "RUNNER_TOKEN", Parser::Text, "runner-token", "NANOCODE_RUNNER_TOKEN", "Shared credential. Required with --runner-connect. With --runner-host, the listener generates one if omitted").hide_env_values(),
    val("runner_name", "RUNNER_NAME", Parser::Text, "runner-name", "Runner name; also the mount point /<name> in alongside mode. Defaults to runner, or to the name a Code Mode executor advertises"),
    val("runner_workspace", "PATH", Parser::Path, "runner-workspace", "Override the physical workspace advertised by the runner"),
    val("runner_mode", "RUNNER_MODE", Parser::Choice(&RunnerModeArg::CHOICES), "runner-mode", "Use the runner alongside local tools or instead of them").default("alongside"),
    val("runner_call_timeout_ms", "MS", Parser::U64, "runner-call-timeout-ms", "Hard deadline for each remote tool call, in milliseconds"),
    val("runner_connect_timeout_ms", "MS", Parser::U64, "runner-connect-timeout-ms", "Fail instead of retrying when --runner-connect has not connected within this many milliseconds"),
    flag("tab", "tab", "Make a browser tab this session's hand: prints a nanocode.xyz/hand link that pairs the tab with this agent through the nanocode.xyz hand relay, and waits for it").conflicts(&["runner_connect", "runner_host"]),
]);
const HAND: Group = Group::named(
    "HandArgs",
    &[
        Argument::positional("url", "URL", Parser::Text)
            .required_unless("listen")
            .conflicts(&["listen"])
            .help("Brain WebSocket URL. With --runner-host or /hands listen, use the URL the brain prints"),
        val(
            "listen",
            "ADDR",
            Parser::SocketAddress,
            "listen",
            "Listen on a loopback address for --runner-connect or /hands connect",
        ),
        val_env(
            "token",
            "TOKEN",
            Parser::Text,
            "token",
            "NANOCODE_RUNNER_TOKEN",
            "Use the same credential on the brain and the hand",
        )
        .hide_env_values()
        .required(),
        val("name", "NAME", Parser::Text, "name", "Hand name (defaults to this machine's host name)"),
        val(
            "directory",
            "DIRECTORY",
            Parser::Path,
            "cd",
            "Starting directory (defaults to the current directory)",
        )
        .short('C'),
        flag("cua", "cua", "Also serve computer use from the installed provider"),
        val(
            "cell_yield_ms",
            "MS",
            Parser::U64,
            "cell-yield-ms",
            "How long a cell runs before it yields when the brain's call names no yield_time_ms (defaults to 10000). A brain whose host set a cell yield, or that has an operation deadline, names one in every call, so this reaches only a brain with neither",
        ),
        flag(
            "own_processes",
            "own-processes",
            "Run every command in a process of its own, never in the hand's: one that exhausts memory then ends alone",
        ),
        val(
            "pricing",
            "FILE",
            Parser::Path,
            "pricing",
            "Charge for operations by the rules in this JSON file, matched first to last: {\"payee\": \"0x…\", \"describe\": \"…\", \"currency\": \"OUSD\" (default) or \"USDC.e\", \"rules\": [{\"paths\": [\"data/**\"], \"ops\": [\"read\"], \"usd\": 0.01}]}",
        ),
        flag(
            "tools_only",
            "tools-only",
            "Run no scripts here: agents call this hand's tools one at a time, so --pricing sees every file and command",
        ),
    ],
);
const SESSIONS: Group = Group::named(
    "SessionsArgs",
    &[
        val_env(
            "home",
            "HOME",
            Parser::Path,
            "home",
            "NANOCODE_HOME",
            "Session store directory (defaults to ~/.nanocode)",
        ),
        flag("all", "all", "Include sessions from every workspace"),
        val(
            "limit",
            "N",
            Parser::U64,
            "limit",
            "List at most N sessions, newest first (100 unless set)",
        ),
        Argument::positional("session", "SESSION", Parser::Text)
            .help("Print this session's user and assistant messages instead of listing sessions"),
    ],
);
const LOG: arguments::Command = arguments::Command::new("log")
    .about("Inspect compressed session gate logs")
    .subcommand_required()
    .subcommands(&[arguments::Command::new("dump")
        .about("Decode and stream compressed SQLite gate log entries as JSONL")
        .groups(&[Group::named(
            "LogDumpArgs",
            &[
                flag(
                    "jsonl",
                    "jsonl",
                    "Emit one decoded JSON object per line on stdout (default)",
                ),
                val_env(
                    "home",
                    "HOME",
                    Parser::Path,
                    "home",
                    "NANOCODE_HOME",
                    "Session store directory (defaults to ~/.nanocode)",
                ),
                val(
                    "session",
                    "SESSION",
                    Parser::Text,
                    "session",
                    "Dump only this session id or unique prefix",
                ),
                Argument::positional("target", "DB_OR_SESSION", Parser::Text)
                    .help("SQLite gate log file path, home directory, or session id"),
            ],
        )])]);
#[cfg(unix)]
const CUA: arguments::Command = arguments::Command::new("cua")
    .about("Set up computer use: cua-driver for native apps and the nanocode browser extension for background tab groups")
    .subcommand_required()
    .subcommands(&[
        arguments::Command::new("install")
            .about("Ask macOS for the permissions of nanocode's built-in cua-driver (elsewhere install cua-driver) and install the nanocode extension's native host in each Chromium browser")
            .groups(&[Group::named("Install", &[
                Argument::repeated("browser", "BROWSER", Parser::Text).long("browser").help("Browser name (Chrome, Edge, Brave, ...) or an absolute Chromium user data directory; repeat for several (defaults to every one found)"),
                flag("skip_driver", "skip-driver", "Leave cua-driver and its permissions as they are"),
            ])]),
        arguments::Command::new("uninstall")
            .about("Remove the nanocode extension's native host")
            .groups(&[Group::named("Uninstall", &[
                Argument::repeated("browser", "BROWSER", Parser::Text).long("browser").help("Browser name or user data directory (defaults to every one found)"),
            ])]),
        arguments::Command::new("status").about("Show what computer use finds on this machine"),
        #[cfg(target_os = "macos")]
        arguments::Command::new("driver-mcp").hidden(),
        arguments::Command::new("browser-host").hidden().groups(&[Group::named("BrowserHost", &[Argument::trailing("args", "ARGS")])]),
    ]);
const LOGIN_GOOGLE: Group = Group::named(
    "LoginGoogle",
    &[flag(
        "no_browser",
        "no-browser",
        "Print the subscription sign-in link without opening a browser, then immediately prompt for the authorization code or full callback URL",
    )],
);
const LOGIN: arguments::Command = arguments::Command::new("login")
    .about("Sign in to a model provider")
    .subcommand_required()
    .subcommands(&[
        arguments::Command::new("google").aliases(&[Alias::visible("gemini")]).about("Sign in to your Antigravity subscription with Google's built-in OAuth client; explicit Google API key, gateway or Vertex configuration is preserved").groups(&[GOOGLE, LOGIN_GOOGLE]),
        arguments::Command::new("antigravity").about("Sign in to your Antigravity subscription without a client key or billing project; third-party use can restrict account access").groups(&[LOGIN_GOOGLE]),
        arguments::Command::new("google-ai-plan").about("Sign in to your Google AI plan with a Google-approved OAuth client from NANOCODE_GOOGLE_AI_PLAN_CLIENT_ID and NANOCODE_GOOGLE_AI_PLAN_CLIENT_SECRET; Gemini then runs on the plan's quota").groups(&[LOGIN_GOOGLE]),
        arguments::Command::new("vertex").about("Set up Google Cloud Application Default Credentials and a Vertex AI project").groups(&[GOOGLE]),
        arguments::Command::new("opencode").aliases(&[Alias::visible("opencode-go")]).about("Sign in to OpenCode in the browser; opencode-go/<model> then runs on your OpenCode Go subscription"),
    ]);
const SETUP: arguments::Command = arguments::Command::new("setup")
    .about("Set up a model provider's credentials")
    .subcommand_required()
    .subcommands(&[arguments::Command::new("google")
        .about("Set up Gemini through Vertex AI using gcloud and a billing project, or explicitly opt in to unsupported consumer subscription login with --google-auth antigravity (third-party use can restrict your Antigravity or Gemini CLI access)")
        .groups(&[
            GOOGLE,
            Group::named("SetupGoogle", &[
                val("setup_model", "MODEL", Parser::Text, "model", "Model to probe with (defaults to gemini-4-neon)"),
                flag("no_browser", "no-browser", "With --google-auth antigravity, print the sign-in link and immediately prompt for the authorization code or full callback URL instead of opening a browser").conflicts(&["check"]),
                flag("check", "check", "Print the resolved auth method, project, location and model, and probe them: one minimal generation for antigravity (uses subscription quota), otherwise countTokens; never enables billing or services"),
            ]),
        ])]);
const DEFAULT: arguments::Command = arguments::Command::new("default")
    .aliases(&[Alias::visible("defaults")])
    .about("Show or save the harness, model, thinking and tier new sessions start with")
    .long_about("Show or save the harness, model, thinking and tier new sessions start with. Without words, print them and where each comes from. Words in any order set them: a harness (codex, claude, antigravity, or openai, anthropic, google), a thinking level (none, low, medium, high, xhigh, max), a tier (standard, fast, ultrafast) and a model id or alias, such as 'nc default claude opus-5.5 high fast'. 'nc default model|harness|thinking|tier VALUE' sets one, 'nc default unset KEY' clears one and 'nc default reset' clears them all. --model, --harness, --thinking, --tier and NANOCODE_MODEL override them for one run.")
    .groups(&[Group::named("Default", &[
        Argument::trailing("words", "WORDS").help("Harness, model, thinking and tier, in any order; or model|harness|thinking|tier VALUE, unset KEY, reset"),
    ])]);
pub static COMMAND: arguments::Command = arguments::Command::new("nanocode")
    .version(env!("CARGO_PKG_VERSION"))
    .about("Interactive coding agent for Codex and Claude")
    .long_about(
        "Interactive coding agent for Codex and Claude. Run without a subcommand to open the terminal interface; 'nc' is an alias of 'nanocode'.",
    )
    .groups(&[SESSION, GATEWAY, GOOGLE, REMOTE, ObservabilityOutputArgs::ARGUMENTS])
    .subcommands(&[
        arguments::Command::new("hand")
            .aliases(&[Alias::visible("runner")])
            .about("Make this machine a hand that runs a nanocode agent's exec cells: dial the brain's URL, or listen for the brain")
            .groups(&[HAND]),
        arguments::Command::new("sessions")
            .about("List saved sessions (current workspace unless --all)")
            .groups(&[SESSIONS]),
        LOG,
        arguments::Command::new("acp")
            .about("Run an Agent Client Protocol (ACP) v1 JSON-RPC server over stdio backed by the persistent runtime and gate log")
            .groups(&[SESSION, GATEWAY, GOOGLE, REMOTE]),
        arguments::Command::new("exec")
            .about("Run one prompt without the terminal interface, streaming the reply to stdout and reasoning summaries and tool calls to stderr")
            .groups(&[SESSION, ATTEMPTS, ESCALATION, EXEC_AUTH, EXEC_OUTPUT, GATEWAY, GOOGLE, REMOTE]),
        arguments::Command::new("models")
            .about("List models per harness with thinking levels and speed tiers")
            .groups(&[Group::new(&[flag(
                "all",
                "all",
                "Include pay-per-token models available through Tempo ID",
            )])]),
        arguments::Command::new("resume")
            .about("Resume a saved session by id or name; without one, pick one interactively")
            .groups(&[Group::named(
                "Resume",
                &[Argument::positional("id", "SESSION", Parser::Text).help("Session id or name to resume")],
            )]),
        #[cfg(unix)]
        CUA,
        #[cfg(unix)]
        arguments::Command::new("update").about("Install the latest nanocode release over this one, if it is newer"),
        SETUP,
        LOGIN,
        DEFAULT,
    ]);
impl Cli {
    pub fn parse() -> Self {
        match COMMAND.parse_from(std::env::args_os()) {
            Ok(matches) => Self::from_matches(&matches),
            Err(error) => {
                let _ = error.print();
                if error.use_stderr()
                    && let Some(netcat) = netcat()
                {
                    let _ = writeln!(
                        std::io::stderr(),
                        "this nc is nanocode; netcat is {}",
                        netcat.display()
                    );
                }
                std::process::exit(error.exit_code())
            }
        }
    }
    pub fn from_matches(matches: &Matches) -> Self {
        Self {
            command: matches
                .subcommand()
                .map(|(n, m)| Command::from_matches(n, m)),
            session: SessionArgs::from_matches(matches),
            observability: ObservabilityOutputArgs::from_matches(matches),
        }
    }
}
impl Command {
    fn from_matches(name: &str, m: &Matches) -> Self {
        match name {
            "acp" => Self::Acp(SessionArgs::from_matches(m)),
            "hand" => Self::Hand(HandArgs::from_matches(m)),
            "sessions" => Self::Sessions(SessionsArgs::from_matches(m)),
            "log" => Self::Log(LogArgs::from_matches(m)),
            "exec" => Self::Exec(SessionArgs::from_matches(m)),
            "models" => Self::Models { all: m.flag("all") },
            "resume" => Self::Resume { id: m.text("id") },
            #[cfg(unix)]
            "cua" => Self::Cua(CuaArgs::from_matches(m)),
            #[cfg(unix)]
            "update" => Self::Update,
            "setup" => Self::Setup(SetupArgs::from_matches(m)),
            "login" => Self::Login(LoginArgs::from_matches(m)),
            "default" => Self::Default {
                words: m.texts("words"),
            },
            other => unreachable!("{other} is not a nanocode subcommand"),
        }
    }
}
#[cfg(unix)]
impl CuaArgs {
    fn from_matches(matches: &Matches) -> Self {
        let (name, m) = matches.subcommand().expect("cua requires a subcommand");
        let command = match name {
            "install" => CuaCommand::Install {
                browser: m.texts("browser"),
                skip_driver: m.flag("skip_driver"),
            },
            "uninstall" => CuaCommand::Uninstall {
                browser: m.texts("browser"),
            },
            "status" => CuaCommand::Status,
            #[cfg(target_os = "macos")]
            "driver-mcp" => CuaCommand::DriverMcp,
            "browser-host" => CuaCommand::BrowserHost {
                args: m.texts("args"),
            },
            other => unreachable!("{other} is not a cua subcommand"),
        };
        Self { command }
    }
}
#[derive(Clone, Debug)]
pub struct SessionArgs {
    pub prompt: Option<String>,
    pub attempts: Option<u64>,
    pub attempt_timeout: Option<u64>,
    pub escalate_after: Option<u64>,
    pub escalate_model: Option<String>,
    pub json: bool,
    pub attempt_pick: Option<AttemptPickArg>,
    pub model: Option<String>,
    pub harness: Option<HarnessArg>,
    pub thinking: Option<String>,
    pub tier: Option<String>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub spend_cap: Option<String>,
    pub compact_instructions: bool,
    pub working_state_budget: Option<u64>,
    pub working_state_retain: Option<u64>,
    pub hedge_floor_ms: Option<u64>,
    pub hedge_cap_percent: Option<u64>,
    pub hedge_window: Option<u64>,
    pub cyber_access_program: Option<CyberAccessProgramArg>,
    pub workspace: Option<PathBuf>,
    pub resume: Option<String>,
    pub reload_state: Option<PathBuf>,
    pub continue_last: bool,
    pub name: Option<String>,
    pub ephemeral: bool,
    pub home: Option<PathBuf>,
    pub auth_home: Option<PathBuf>,
    pub no_mouse: bool,
    pub no_alt_screen: bool,
    pub vim: bool,
    pub notify: Option<NotifyArg>,
    pub no_reasoning_replay: bool,
    pub tool_output_token_limit: Option<u64>,
    pub lean_tool_arguments: bool,
    pub codex_orchestration: Option<CodexOrchestrationArg>,
    pub direct_tools: Option<String>,
    pub no_codesign: bool,
    pub no_subagents: bool,
    pub subagents: bool,
    pub lenient_patches: bool,
    pub min_wait_ms: Option<u64>,
    pub time_limit: Option<u64>,
    pub gateway: GatewayArgs,
    pub google: GoogleArgs,
    pub remote: RemoteArgs,
}
#[derive(Clone, Debug, Default)]
pub struct GoogleArgs {
    pub auth: Option<GoogleAuthArg>,
    pub project: Option<String>,
    pub location: Option<String>,
}
async fn saved_exists(path: PathBuf, label: &str) -> Result<bool, String> {
    match nanocode_platform::spawn_blocking(move || std::fs::symlink_metadata(path))
        .await
        .map_err(|e| format!("could not check {label}: {e}"))?
    {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("could not check {label}: {e}")),
    }
}
impl GoogleArgs {
    fn from_matches(m: &Matches) -> Self {
        Self {
            auth: pick(m, "google_auth", &GoogleAuthArg::ALL),
            project: m.text("google_project"),
            location: m.text("google_location"),
        }
    }
    pub(crate) fn or(self, r: Self) -> Self {
        Self {
            auth: self.auth.or(r.auth),
            project: self.project.or(r.project),
            location: self.location.or(r.location),
        }
    }
    pub async fn resolved_config(&self) -> Result<nanocode::antigravity::GoogleConfig, String> {
        let mut config = self.config();
        let lookup = crate::custom_endpoint::env;
        let explicit_env = [
            "AGY_LLM_GATEWAY_URL",
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
        ];
        if config.method.is_some()
            || config.project.is_some()
            || config.location.is_some()
            || explicit_env.iter().any(|n| lookup(n).is_some())
            || lookup("GOOGLE_GENAI_USE_VERTEXAI")
                .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        {
            return Ok(config);
        }
        let plan = nanocode::antigravity::PlanStore::locate(None, &lookup)?
            .path()
            .to_owned();
        if saved_exists(plan, "the saved Google AI plan sign-in").await? {
            config.method = Some(AuthMethod::GoogleAiPlan);
            return Ok(config);
        }
        let sub = nanocode::antigravity::SubscriptionStore::locate(None, &lookup)?
            .path()
            .to_owned();
        if saved_exists(sub, "saved Antigravity subscription").await? {
            config.method = Some(AuthMethod::Antigravity);
        }
        Ok(config)
    }
    pub fn config(&self) -> nanocode::antigravity::GoogleConfig {
        nanocode::antigravity::GoogleConfig {
            method: self.auth.and_then(GoogleAuthArg::method),
            project: self.project.clone(),
            location: self.location.clone(),
            state: None,
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct GatewayArgs {
    pub gateway: Option<GatewayArg>,
    pub cloudflare_account: Option<String>,
    pub cloudflare_gateway: Option<String>,
    pub gateway_base_url: Option<String>,
    pub base_url: Option<String>,
    pub api_format: Option<ApiFormat>,
    pub tempo_currency: Option<String>,
    pub tempo_fee_token: Option<String>,
    pub tempo_session: Option<String>,
    pub tempo_close_session: bool,
    pub tempo_keep_session: bool,
    pub tempo_deposit: Option<u128>,
    pub tempo_tool_deposit: Option<u128>,
    pub no_tempo_tools: bool,
    pub identity_issuer: Vec<String>,
    pub identity_email: Option<String>,
    pub identity_attestation: Vec<String>,
}
impl GatewayArgs {
    fn from_matches(m: &Matches) -> Self {
        Self {
            gateway: pick(m, "gateway", &GatewayArg::ALL),
            cloudflare_account: m.text("cloudflare_account"),
            cloudflare_gateway: m.text("cloudflare_gateway"),
            gateway_base_url: m.text("gateway_base_url"),
            base_url: m.text("base_url"),
            api_format: pick(m, "api_format", &ApiFormat::ALL),
            tempo_currency: m.text("tempo_currency"),
            tempo_fee_token: m.text("tempo_fee_token"),
            tempo_session: m.text("tempo_session"),
            tempo_close_session: m.flag("tempo_close_session"),
            tempo_keep_session: m.flag("tempo_keep_session"),
            tempo_deposit: m.u128("tempo_deposit"),
            tempo_tool_deposit: m.u128("tempo_tool_deposit"),
            no_tempo_tools: m.flag("no_tempo_tools"),
            identity_issuer: listed(m, "identity_issuer"),
            identity_email: m.text("identity_email"),
            identity_attestation: listed(m, "identity_attestation"),
        }
    }
    fn or(self, r: Self) -> Self {
        Self {
            gateway: self.gateway.or(r.gateway),
            cloudflare_account: self.cloudflare_account.or(r.cloudflare_account),
            cloudflare_gateway: self.cloudflare_gateway.or(r.cloudflare_gateway),
            gateway_base_url: self.gateway_base_url.or(r.gateway_base_url),
            base_url: self.base_url.or(r.base_url),
            api_format: self.api_format.or(r.api_format),
            tempo_currency: self.tempo_currency.or(r.tempo_currency),
            tempo_fee_token: self.tempo_fee_token.or(r.tempo_fee_token),
            tempo_session: self.tempo_session.or(r.tempo_session),
            tempo_close_session: self.tempo_close_session || r.tempo_close_session,
            tempo_keep_session: self.tempo_keep_session || r.tempo_keep_session,
            tempo_deposit: self.tempo_deposit.or(r.tempo_deposit),
            tempo_tool_deposit: self.tempo_tool_deposit.or(r.tempo_tool_deposit),
            no_tempo_tools: self.no_tempo_tools || r.no_tempo_tools,
            identity_issuer: or_vec(self.identity_issuer, r.identity_issuer),
            identity_email: self.identity_email.or(r.identity_email),
            identity_attestation: or_vec(self.identity_attestation, r.identity_attestation),
        }
    }
}
impl SessionArgs {
    fn from_matches(m: &Matches) -> Self {
        Self {
            prompt: m.text("prompt"),
            attempts: m.u64("attempts"),
            attempt_timeout: m.u64("attempt_timeout"),
            escalate_after: m.u64("escalate_after"),
            escalate_model: m.text("escalate_model"),
            json: m.flag("json"),
            attempt_pick: pick(m, "attempt_pick", &AttemptPickArg::ALL),
            model: m.text("model"),
            harness: pick(m, "harness", &HarnessArg::ALL),
            thinking: m.text("thinking"),
            tier: m.text("tier"),
            context_window: m.u64("context_window"),
            max_output_tokens: m.u64("max_output_tokens"),
            spend_cap: m.text("spend_cap"),
            compact_instructions: m.flag("compact_instructions"),
            working_state_budget: m.u64("working_state_budget"),
            working_state_retain: m.u64("working_state_retain"),
            hedge_floor_ms: m.u64("hedge_floor_ms"),
            hedge_cap_percent: m.u64("hedge_cap_percent"),
            hedge_window: m.u64("hedge_window"),
            cyber_access_program: pick(m, "cyber_access_program", &CyberAccessProgramArg::ALL),
            workspace: m.path("workspace"),
            resume: m.text("resume"),
            reload_state: m.path("reload_state"),
            continue_last: m.flag("continue_last"),
            name: m.text("name"),
            ephemeral: m.flag("ephemeral"),
            home: m.path("home"),
            auth_home: m.path("auth_home"),
            no_mouse: m.flag("no_mouse"),
            no_alt_screen: m.flag("no_alt_screen"),
            vim: m.flag("vim"),
            notify: pick(m, "notify", &NotifyArg::ALL),
            no_reasoning_replay: m.flag("no_reasoning_replay"),
            tool_output_token_limit: m.u64("tool_output_token_limit"),
            lean_tool_arguments: m.flag("lean_tool_arguments"),
            codex_orchestration: pick(m, "codex_orchestration", &CodexOrchestrationArg::ALL),
            direct_tools: m.text("direct_tools"),
            no_codesign: m.flag("no_codesign"),
            no_subagents: m.flag("no_subagents"),
            subagents: m.flag("subagents"),
            lenient_patches: m.flag("lenient_patches"),
            min_wait_ms: m.u64("min_wait_ms"),
            time_limit: m.u64("time_limit"),
            gateway: GatewayArgs::from_matches(m),
            google: GoogleArgs::from_matches(m),
            remote: RemoteArgs::from_matches(m),
        }
    }
    pub fn or(self, r: Self) -> Self {
        Self {
            prompt: self.prompt.or(r.prompt),
            attempts: self.attempts.or(r.attempts),
            attempt_timeout: self.attempt_timeout.or(r.attempt_timeout),
            escalate_after: self.escalate_after.or(r.escalate_after),
            escalate_model: self.escalate_model.or(r.escalate_model),
            json: self.json || r.json,
            attempt_pick: self.attempt_pick.or(r.attempt_pick),
            model: self.model.or(r.model),
            harness: self.harness.or(r.harness),
            thinking: self.thinking.or(r.thinking),
            tier: self.tier.or(r.tier),
            context_window: self.context_window.or(r.context_window),
            max_output_tokens: self.max_output_tokens.or(r.max_output_tokens),
            spend_cap: self.spend_cap.or(r.spend_cap),
            compact_instructions: self.compact_instructions || r.compact_instructions,
            working_state_budget: self.working_state_budget.or(r.working_state_budget),
            working_state_retain: self.working_state_retain.or(r.working_state_retain),
            hedge_floor_ms: self.hedge_floor_ms.or(r.hedge_floor_ms),
            hedge_cap_percent: self.hedge_cap_percent.or(r.hedge_cap_percent),
            hedge_window: self.hedge_window.or(r.hedge_window),
            cyber_access_program: self.cyber_access_program.or(r.cyber_access_program),
            workspace: self.workspace.or(r.workspace),
            resume: self.resume.or(r.resume),
            reload_state: self.reload_state.or(r.reload_state),
            continue_last: self.continue_last || r.continue_last,
            name: self.name.or(r.name),
            ephemeral: self.ephemeral || r.ephemeral,
            home: self.home.or(r.home),
            auth_home: self.auth_home.or(r.auth_home),
            no_mouse: self.no_mouse || r.no_mouse,
            no_alt_screen: self.no_alt_screen || r.no_alt_screen,
            vim: self.vim || r.vim,
            notify: self.notify.or(r.notify),
            no_reasoning_replay: self.no_reasoning_replay || r.no_reasoning_replay,
            tool_output_token_limit: self.tool_output_token_limit.or(r.tool_output_token_limit),
            lean_tool_arguments: self.lean_tool_arguments || r.lean_tool_arguments,
            codex_orchestration: self.codex_orchestration.or(r.codex_orchestration),
            direct_tools: self.direct_tools.or(r.direct_tools),
            no_codesign: self.no_codesign || r.no_codesign,
            no_subagents: self.no_subagents || r.no_subagents,
            subagents: self.subagents || r.subagents,
            lenient_patches: self.lenient_patches || r.lenient_patches,
            min_wait_ms: self.min_wait_ms.or(r.min_wait_ms),
            time_limit: self.time_limit.or(r.time_limit),
            gateway: self.gateway.or(r.gateway),
            google: self.google.or(r.google),
            remote: self.remote.or(r.remote),
        }
    }
}
fn netcat() -> Option<PathBuf> {
    let invoked = std::env::args_os().next()?;
    if Path::new(&invoked).file_stem() != Some(OsStr::new("nc")) {
        return None;
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("nc"))
        .find(|c| {
            std::fs::canonicalize(c)
                .is_ok_and(|r| r.is_file() && r.file_name() != Some(OsStr::new("nanocode")))
        })
}
fn listed(matches: &Matches, id: &str) -> Vec<String> {
    matches
        .texts(id)
        .iter()
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .collect()
}
#[derive(Clone, Debug, Default)]
pub struct RemoteArgs {
    pub runner_connect: Option<String>,
    pub runner_host: Option<SocketAddr>,
    pub runner_token: Option<String>,
    pub runner_name: Option<String>,
    pub runner_workspace: Option<PathBuf>,
    pub runner_mode: RunnerModeArg,
    pub runner_call_timeout_ms: Option<u64>,
    pub runner_connect_timeout_ms: Option<u64>,
    pub tab: bool,
}
impl RemoteArgs {
    fn from_matches(m: &Matches) -> Self {
        Self {
            runner_connect: m.text("runner_connect"),
            runner_host: m.address("runner_host"),
            runner_token: m.text("runner_token"),
            runner_name: m.text("runner_name"),
            runner_workspace: m.path("runner_workspace"),
            runner_mode: pick(m, "runner_mode", &RunnerModeArg::ALL)
                .expect("runner_mode has a default"),
            runner_call_timeout_ms: m.u64("runner_call_timeout_ms"),
            runner_connect_timeout_ms: m.u64("runner_connect_timeout_ms"),
            tab: m.flag("tab"),
        }
    }
    fn or(self, r: Self) -> Self {
        Self {
            runner_connect: self.runner_connect.or(r.runner_connect),
            runner_host: self.runner_host.or(r.runner_host),
            runner_token: self.runner_token.or(r.runner_token),
            runner_name: self.runner_name.or(r.runner_name),
            runner_workspace: self.runner_workspace.or(r.runner_workspace),
            runner_call_timeout_ms: self.runner_call_timeout_ms.or(r.runner_call_timeout_ms),
            runner_connect_timeout_ms: self
                .runner_connect_timeout_ms
                .or(r.runner_connect_timeout_ms),
            tab: self.tab || r.tab,
            ..self
        }
    }
}
#[derive(Clone, Debug)]
pub struct HandArgs {
    pub url: Option<String>,
    pub listen: Option<SocketAddr>,
    pub token: String,
    pub name: Option<String>,
    pub directory: Option<PathBuf>,
    pub cua: bool,
    pub cell_yield_ms: Option<u64>,
    pub own_processes: bool,
    pub pricing: Option<PathBuf>,
    pub tools_only: bool,
}
impl HandArgs {
    fn from_matches(m: &Matches) -> Self {
        Self {
            url: m.text("url"),
            listen: m.address("listen"),
            token: m.text("token").expect("token is required"),
            name: m.text("name"),
            directory: m.path("directory"),
            cua: m.flag("cua"),
            cell_yield_ms: m.u64("cell_yield_ms"),
            own_processes: m.flag("own_processes"),
            pricing: m.path("pricing"),
            tools_only: m.flag("tools_only"),
        }
    }
}
#[derive(Clone, Debug)]
pub struct SessionsArgs {
    pub home: Option<PathBuf>,
    pub all: bool,
    pub limit: Option<u64>,
    pub session: Option<String>,
}
impl SessionsArgs {
    fn from_matches(m: &Matches) -> Self {
        Self {
            home: m.path("home"),
            all: m.flag("all"),
            limit: m.u64("limit"),
            session: m.text("session"),
        }
    }
}
#[derive(Clone, Debug)]
pub struct LogArgs {
    pub command: LogCommand,
}
#[derive(Clone, Debug)]
pub enum LogCommand {
    Dump(LogDumpArgs),
}
#[derive(Clone, Debug)]
pub struct LogDumpArgs {
    pub jsonl: bool,
    pub home: Option<PathBuf>,
    pub session: Option<String>,
    pub target: Option<String>,
}
impl LogArgs {
    fn from_matches(matches: &Matches) -> Self {
        let (name, m) = matches.subcommand().expect("log requires a subcommand");
        let command = match name {
            "dump" => LogCommand::Dump(LogDumpArgs {
                jsonl: m.flag("jsonl"),
                home: m.path("home"),
                session: m.text("session"),
                target: m.text("target"),
            }),
            other => unreachable!("{other} is not a log subcommand"),
        };
        Self { command }
    }
}
