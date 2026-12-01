//! 루트 명령줄 틀. 원본 `coding-agent/src/cli-main.ts`(`runCliAfterAdmission`의 도움말·버전 빠른 길, `isSubcommand`,
//! `routeRootArgv`)와 `cli/root-flags.ts`(`ROOT_LAUNCH_FLAGS`), `cli/fast-help.ts`(도움말 꼬리), `commands/launch.ts`의 도움말 정의를 옮겼다.
//!
//! 도움말은 터미널 폭·색·TTY 여부와 무관한 고정 문자열이다(원본 `renderRootHelp`는 chalk·COLUMNS를 읽지 않는다).
//! 실행 파일 이름은 `APP_NAME`(`gjcn`)이고 원본의 `gjc` 자리에 들어간다.

use crate::subcmd::{ArgDef, CommandDef, FlagDef, render_command_body, render_command_help};

/// 원본 `ROOT_THINKING_LEVELS.join(", ")`.
pub const THINKING_LEVELS: &str = "off, minimal, low, medium, high, xhigh, max";

/// 원본 `ROOT_LAUNCH_FLAGS`: 선언 순서가 도움말 순서다.
pub fn root_launch_flags() -> Vec<FlagDef> {
    let s = FlagDef::string;
    let b = FlagDef::boolean;
    vec![
        s("model", "Model to use (fuzzy match: \"opus\", \"gpt-5.2\", or \"openai/gpt-5.2\")"),
        s("plan", "Plan model for architectural planning (or GJC_PLAN_MODEL env)"),
        s("mpreset", "Model profile preset to activate for this session"),
        b("default", "Persist --mpreset as the default model profile"),
        s("provider", "Provider to use (legacy; prefer --model)"),
        s("api-key", "API key (defaults to env vars)"),
        s("credential", "Stored credential selector: email:<addr>, id:<n>, account:<id>, project:<id>, org:<id|name>, or provider/email:<addr>"),
        s("prefer-credential", "Preferred stored credential with quota fallback: email:<addr>, id:<n>, account:<id>, project:<id>, org:<id|name>, or provider/id:<n>"),
        s("system-prompt", "System prompt (default: coding assistant prompt)"),
        s("append-system-prompt", "Append text or file contents to the system prompt"),
        s("mcp-config", "Tools-only MCP config file (absolute path)"),
        b("no-mcp", "Disable conventional MCP autoload (native user ~/.gjc/agent/mcp.json and project .gjc/mcp.json registrations)"),
        s("clipboard-transport", "Clipboard transport: auto (default), native, osc52, or ssh"),
        s("clipboard-ssh-host", "SSH host alias for --clipboard-transport ssh (from ~/.ssh/config)"),
        b("allow-home", "Allow starting in ~ without auto-switching to a temp dir"),
        s("mode", "Output mode: text (default), json, or acp"),
        b("print", "Non-interactive mode: process prompt and exit").char('p'),
        b("continue", "Continue previous session").char('c'),
        s("resume", "Resume a session (by ID prefix, path, or picker if omitted)").char('r').optional_value(),
        s("fork", "Fork a session (by ID prefix or path)"),
        s("worktree", "Launch in a managed worktree (optional branch name)").char('w').optional_value(),
        s("session-dir", "Explicit session storage directory and lookup override (default uses managed v2 workspace scope)"),
        b("no-session", "Don't save session (ephemeral)"),
        s("models", "Comma-separated model patterns for Alt+N cycling"),
        b("no-tools", "Disable all built-in tools"),
        b("no-lsp", "Disable LSP tools, formatting, and diagnostics"),
        b("no-pty", "Disable PTY-based interactive bash execution"),
        b("tmux", "Launch interactive startup inside tmux"),
        s("tools", "Comma-separated list of tools to enable (default: all)"),
        s("thinking", "Set thinking level: off, minimal, low, medium, high, xhigh, max"),
        b("no-rules", "Disable rules discovery and loading"),
        s("export", "Export session file to HTML and exit"),
        s("list-models", "List available models (with optional fuzzy search)").optional_value(),
        b("no-title", "Disable title auto-generation"),
        b("master", "Launch an interactive master session"),
        s("scope", "Master scope: repo (default), pwd, or global"),
    ]
}

/// 원본 `ROOT_LAUNCH_FLAGS`에 없고 인자 파서만 받는 숨김 플래그(`CONSUMER_LAUNCH_FLAGS`)의 토큰.
pub const CONSUMER_FLAG_TOKENS: &[&str] = &["--hook", "--extension", "-e", "--no-extensions", "--no-skills", "--skills"];

/// 원본 `INTERNAL_ROOT_FLAG_TOKENS`.
const INTERNAL_FLAG_TOKENS: &[&str] = &["--help", "-h", "--version", "-v", "--session", "--provider-session-id"];

/// 이 구현만 받는 플래그(원본에는 없다). 호스트 모드 보조 플래그.
pub const EXTENSION_FLAG_TOKENS: &[&str] = &["--host-form"];

/// 원본 `isKnownRootFlagToken`.
pub fn is_known_root_flag_token(arg: &str) -> bool {
    let flags = root_launch_flags();
    flags.iter().any(|f| arg.strip_prefix("--") == Some(f.name) || f.char.is_some_and(|c| arg.len() == 2 && arg.strip_prefix('-') == Some(c.to_string().as_str())))
        || CONSUMER_FLAG_TOKENS.contains(&arg)
        || INTERNAL_FLAG_TOKENS.contains(&arg)
        || EXTENSION_FLAG_TOKENS.contains(&arg)
        || is_externally_parsed_root_flag_token(arg)
}

/// 원본 `isExternallyParsedRootFlagToken`: `-w…`는 접두사만 맞아도 이 길이다.
pub fn is_externally_parsed_root_flag_token(arg: &str) -> bool {
    arg == "--acp-terminal-auth" || arg == "--worktree" || arg.starts_with("-w")
}

/// 원본 `isLaunchWorktreeSelector`.
fn is_launch_worktree_selector(arg: &str) -> bool {
    arg == "--worktree" || arg == "-w" || arg.starts_with("--worktree=") || arg.starts_with("-w=") || (arg.starts_with("-w") && arg.len() > 2)
}

/// 원본 `commands` 배열의 이름·별칭(`cli-main.ts`). `isSubcommand`가 쓴다.
const COMMAND_NAMES: &[&str] = &[
    "doctor", "codex-native-hook", "state", "setup", "acp", "auth-broker", "auth-gateway", "skills", "session", "accounts", "harness",
    "coordinator", "ultragoal", "gc", "crash", "autoresearch", "ralplan", "config", "stats", "notify", "sdk", "daemon", "web-search", "q",
    "local-provider", "model-presets", "mcp-serve", "mcp", "contribute-pr", "contribution-prep", "deep-interview", "migrate", "update",
    "read", "customize", "plugin", "completion", "launch", "quick-lane",
];

/// 원본 `isSubcommand`.
pub fn is_subcommand(first: Option<&str>) -> bool {
    match first {
        Some(f) if !f.is_empty() && !f.starts_with('-') && !f.starts_with('@') => COMMAND_NAMES.contains(&f),
        _ => false,
    }
}

/// 원본 `normalizeResumeAlias`: 단독 `resume`은 값 없는 `--resume`이다.
pub fn normalize_resume_alias(argv: &[String]) -> Vec<String> {
    if argv.len() == 1 && argv[0] == "resume" { vec!["--resume".to_string()] } else { argv.to_vec() }
}

/// 원본 `rootFlagValueIndex`: 값을 받는 루트 플래그면 다음 토큰(대시로 시작하지 않을 때)까지 건너뛴 위치.
fn root_flag_value_index(argv: &[String], index: usize) -> usize {
    let arg = argv.get(index).map(String::as_str).unwrap_or("");
    let flags = root_launch_flags();
    let descriptor = if arg.starts_with("--") && !arg.contains('=') {
        flags.iter().find(|f| Some(f.name) == arg.strip_prefix("--"))
    } else if arg.chars().count() == 2 && arg.starts_with('-') && !arg.starts_with("--") {
        flags.iter().find(|f| f.char.is_some_and(|c| arg.ends_with(c)))
    } else {
        None
    };
    match descriptor {
        Some(f) if f.kind != crate::subcmd::Kind::Bool => match argv.get(index + 1) {
            Some(v) if !v.is_empty() && !v.starts_with('-') => index + 1,
            _ => index,
        },
        _ => index,
    }
}

/// 원본 `hasRootFastFlag`.
fn has_root_fast_flag(argv: &[String], flags: &[&str]) -> bool {
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].as_str();
        if arg == "--" || is_subcommand(Some(arg)) || is_launch_worktree_selector(arg) {
            return false;
        }
        if flags.contains(&arg) {
            return true;
        }
        i = root_flag_value_index(argv, i) + 1;
    }
    false
}

/// 원본 `hasRootHelpFlag`(`--help`·`-h`·`help`).
pub fn has_root_help_flag(argv: &[String]) -> bool {
    has_root_fast_flag(argv, &["--help", "-h", "help"])
}

/// 원본 `hasRootVersionFlag`.
pub fn has_root_version_flag(argv: &[String]) -> bool {
    has_root_fast_flag(argv, &["--version", "-v"])
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn messages_arg() -> ArgDef {
    ArgDef::new("messages", "Messages to send (prefix files with @)").multiple()
}

/// 루트 도움말(`RootHelpCommand`)의 예제 13개.
fn root_examples(bin: &str) -> Vec<&'static str> {
    [
        format!("# Interactive mode\n  {bin}"),
        format!("# Interactive mode with initial prompt\n  {bin} \"List all .ts files in src/\""),
        format!("# Include files in initial message\n  {bin} @prompt.md @image.png \"What color is the sky?\""),
        format!("# Non-interactive mode (process and exit)\n  {bin} -p \"List all .ts files in src/\""),
        format!("# Continue previous session\n  {bin} --continue \"What did we discuss?\""),
        format!("# Launch in a sibling git worktree\n  {bin} --worktree"),
        format!("# Use different model (fuzzy matching)\n  {bin} --model opus \"Help me refactor this code\""),
        format!("# Limit model cycling to specific models\n  {bin} --models claude-sonnet,claude-haiku,gpt-4o"),
        format!("# Pin a stored credential for this session\n  {bin} --credential email:me@example.com"),
        format!("# Prefer a stored credential, falling back on quota limits\n  {bin} --prefer-credential id:15"),
        format!("# Activate a model profile for this session\n  {bin} --mpreset codex-medium"),
        format!("# Persist a model profile as the default\n  {bin} --mpreset opencodego --default"),
        format!("# Export a session file to HTML\n  {bin} --export ~/.gjc/agent/sessions/--path--/session.jsonl"),
    ]
    .into_iter()
    .map(leak)
    .collect()
}

/// `launch` 명령(`commands/launch.ts`)의 정의. 오류 뒤·`launch --help`에 찍힌다. 예제는 루트 도움말보다 하나 많고 내보내기 경로가 다르다.
fn launch_def(bin: &str) -> CommandDef {
    let mut def = CommandDef::new("launch", "Red-claw AI coding assistant");
    def.args = vec![messages_arg()];
    def.flags = root_launch_flags();
    let mut examples = root_examples(bin);
    examples[12] = leak(format!("# Export a session file to HTML\n  {bin} --export ~/.gjc/agent/sessions/v2-<scope>/session.jsonl"));
    examples.push(leak(format!("# Use an explicit session storage directory\n  {bin} --session-dir ./sessions")));
    def.examples = examples;
    def.strict = false;
    def
}

/// `renderCommandHelp(bin, "launch", Index)`: 인자 오류 뒤와 `launch --help`의 stdout.
pub fn launch_help(bin: &str) -> String {
    render_command_help(bin, "launch", &launch_def(bin))
}

/// `renderRootHelp` + 꼬리(`getExtraHelpText`): `gjc --help`의 stdout.
pub fn root_help(bin: &str, version: &str) -> String {
    let mut def = CommandDef::new("launch", "Red-claw AI coding assistant");
    def.args = vec![messages_arg()];
    def.flags = root_launch_flags();
    def.examples = root_examples(bin);
    let mut lines: Vec<String> = vec![format!("{bin} v{version}\n"), "USAGE".to_string(), format!("  $ {bin} [COMMAND]\n")];
    render_command_body(&mut lines, &def);
    let extra = include_str!("../data/root-help-extra.txt").replace("${APP_NAME}", bin);
    format!("{}\n{extra}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn 빠른_길은_값을_건너뛰고_명령_앞에서_멈춘다() {
        assert!(has_root_help_flag(&v(&["--help"])));
        assert!(has_root_help_flag(&v(&["help"])));
        assert!(has_root_help_flag(&v(&["hello", "--help"])));
        assert!(has_root_help_flag(&v(&["--model", "x", "--help"])));
        assert!(has_root_help_flag(&v(&["--model", "--help"])));
        assert!(!has_root_help_flag(&v(&["--", "--help"])));
        assert!(!has_root_help_flag(&v(&["launch", "--help"])));
        assert!(!has_root_help_flag(&v(&["-w", "--help"])));
        assert!(!has_root_help_flag(&v(&["--help=1"])));
        assert!(has_root_version_flag(&v(&["-p", "-v"])));
        assert!(!has_root_version_flag(&v(&["-pv"])));
    }

    #[test]
    fn 하위_명령_판정은_원본_목록을_따른다() {
        assert!(is_subcommand(Some("setup")));
        assert!(is_subcommand(Some("q")));
        assert!(!is_subcommand(Some("hello")));
        assert!(!is_subcommand(Some("-v")));
        assert!(!is_subcommand(Some("@setup")));
        assert_eq!(normalize_resume_alias(&v(&["resume"])), v(&["--resume"]));
        assert_eq!(normalize_resume_alias(&v(&["resume", "x"])), v(&["resume", "x"]));
    }

    #[test]
    fn 루트_도움말_머리와_꼬리() {
        let h = root_help("gjc", "0.20.0");
        assert!(h.starts_with("gjc v0.20.0\n\nUSAGE\n  $ gjc [COMMAND]\n\nARGUMENTS\n  MESSAGES   Messages to send (prefix files with @)\n\nFLAGS\n"));
        assert!(h.contains("  -r, --resume[=<value>]              Resume a session"));
        assert!(h.ends_with("  gjc --help               - Show this help\n"));
    }
}
