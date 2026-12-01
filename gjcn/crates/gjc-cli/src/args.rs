//! 루트 플래그 파서. 원본 `cli/args.ts`의 `parseArgs`(순차 파서)를 그대로 옮겼다. 계약: appclone/recon/01-cli.md §1.
//!
//! 원본이 받는 플래그는 전부 받는다(오류 문구·검사 순서·종료 코드 포함). 이 구현에 동작이 없는 플래그는
//! 조용히 무시하지 않고 `unsupported`에 기록해 두었다가 실행 직전에 `gjcn: --<flag> is not supported yet`(종료 2)로 거부한다
//! (`Args::unsupported_flags`). `--master`는 `master.rs`가 처리하고 `-w/--worktree`는 `launch_worktree.rs`가 `main.rs`에서 처리한다.
//!
//! 원본과 다른 점(의도): `--mode host`·`--host-form`은 이 구현의 호스트 모드(`host.rs`) 전용이라 추가로 받는다.

use crate::root_cli::{self, THINKING_LEVELS};
use gjc_core::Effort;

#[derive(Debug, Default, PartialEq)]
pub struct Args {
    pub version: bool,
    pub print: bool,
    /// "text" | "json" | "acp" | "host"(이 구현 전용)
    pub mode: Option<String>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub plan: Option<String>,
    pub mpreset: Option<String>,
    pub default_preset: bool,
    pub api_key: Option<String>,
    pub credential: Option<String>,
    pub prefer_credential: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub clipboard_transport: Option<String>,
    pub clipboard_ssh_host: Option<String>,
    pub mcp_config: Option<String>,
    pub no_mcp: bool,
    /// `Some(None)` = `--thinking off`.
    pub thinking: Option<Option<Effort>>,
    pub continue_recent: bool,
    /// 세션 id 접두사 또는 파일 경로. 값 없는 `--resume`(선택기)은 `resume_picker`다.
    pub resume: Option<String>,
    /// 원본 `resume === true`: `--resume`·`-r`·`--session`에 값이 없을 때.
    pub resume_picker: bool,
    /// `--fork <세션 id 접두사 또는 파일 경로>`: 그 세션의 기록을 옮긴 새 세션으로 시작한다.
    pub fork: Option<String>,
    pub no_session: bool,
    /// `--host-form broker`: ACP가 띄우는 호스트(원본 브로커가 띄우는 헤드리스 세션 호스트의 조회 면). 없으면 TUI 호스트 형태다.
    pub host_broker: bool,
    pub session_dir: Option<String>,
    pub provider_session_id: Option<String>,
    pub models: Option<Vec<String>>,
    pub no_tools: bool,
    pub tools: Option<Vec<String>>,
    pub no_lsp: bool,
    pub no_pty: bool,
    pub tmux: bool,
    pub allow_home: bool,
    pub no_rules: bool,
    pub no_title: bool,
    pub no_skills: bool,
    pub hooks: Vec<String>,
    pub extensions: Vec<String>,
    pub no_extensions: bool,
    pub skills: Option<Vec<String>>,
    pub master: bool,
    pub master_scope: Option<String>,
    /// `-w`·`--worktree`(원본은 `launch-worktree`가 따로 파싱한다).
    pub worktree: bool,
    /// `--acp-terminal-auth`(파싱 전에 원본 `prepareAcpTerminalAuthArgs`가 걷어낸다).
    pub acp_terminal_auth: bool,
    /// 원본 `authBootstrap`: 시작 인자가 `/login [공급자]`.
    pub auth_bootstrap: bool,
    pub list_models: Option<Option<String>>,
    /// `--export <세션파일>`: HTML로 내보내고 종료. 출력 경로는 첫 위치 인자(`messages[0]`).
    pub export: Option<String>,
    pub messages: Vec<String>,
    pub file_args: Vec<String>,
    /// 원본 `unknownFlags`(삽입 순서, 중복 없음).
    pub unknown_flags: Vec<String>,
    /// 원본 `CONSUMER_FLAGS_BY_ARGS`: (이름, 토큰) 삽입 순서.
    pub(crate) consumer_flags: Vec<(&'static str, &'static str)>,
    /// 동작이 없는 플래그(정식 긴 이름), 명령줄 등장 순서.
    pub(crate) unsupported: Vec<&'static str>,
}

/// 인자 파싱 오류. 종료 코드 2.
#[derive(Debug, PartialEq)]
pub struct CliParseError(pub String);

impl Args {
    /// 원본 `assertLocalLaunchArgs`: 지역 실행이 받지 않는 플래그는 `Unknown option`.
    pub fn assert_local(&self) -> Result<(), CliParseError> {
        if let Some(unknown) = self.unknown_flags.first() {
            return Err(CliParseError(format!("Unknown option: {unknown}")));
        }
        // `no-skills`만 지역 실행이 가진다(`LAUNCH_FLAG_CONSUMERS`).
        for (name, token) in &self.consumer_flags {
            if *name != "no-skills" {
                return Err(CliParseError(format!("Unknown option: {token}")));
            }
        }
        Ok(())
    }

    /// 파서만 있고 동작이 없는 플래그(정식 긴 이름), 명령줄 등장 순서.
    pub fn unsupported_flags(&self) -> &[&'static str] {
        &self.unsupported
    }

    /// 원본 `buildAcpStartupOptions`의 "Unsupported under SDK-backed ACP" 목록(`main.ts`). 원본과 달리 `--session-dir`는
    /// 이 구현의 ACP 에이전트가 쓰므로(`acp/agent.rs`) 막지 않는다.
    pub fn acp_unsupported(&self) -> Vec<String> {
        let some = |present: bool, name: &str| present.then(|| name.to_string());
        [
            some(self.allow_home, "--allow-home"),
            some(self.default_preset, "--default"),
            some(self.api_key.is_some(), "--api-key"),
            some(self.append_system_prompt.is_some(), "--append-system-prompt"),
            some(self.credential.is_some(), "--credential"),
            some(self.prefer_credential.is_some(), "--prefer-credential"),
            some(self.continue_recent, "--continue"),
            some(!self.file_args.is_empty(), "@file"),
            some(self.fork.is_some(), "--fork"),
            some(!self.hooks.is_empty(), "--hook"),
            some(!self.messages.is_empty(), "initial prompt"),
            some(self.models.as_ref().is_some_and(|m| !m.is_empty()), "--models"),
            some(self.mcp_config.is_some(), "--mcp-config"),
            some(self.no_mcp, "--no-mcp"),
            some(self.no_lsp, "--no-lsp"),
            some(self.no_pty, "--no-pty"),
            some(self.no_rules, "--no-rules"),
            some(self.no_session, "--no-session"),
            some(self.no_skills, "--no-skills"),
            some(self.no_title, "--no-title"),
            some(self.no_tools, "--no-tools"),
            some(self.print, "--print"),
            some(self.provider.is_some() && self.model.is_none(), "--provider"),
            some(self.provider_session_id.is_some(), "--provider-session-id"),
            some(self.resume.is_some() || self.resume_picker, "--resume"),
            some(self.skills.is_some(), "--skills"),
            some(self.plan.is_some(), "--plan"),
            some(self.system_prompt.is_some(), "--system-prompt"),
            some(self.tmux, "--tmux"),
            some(self.tools.is_some(), "--tools"),
            some(!self.extensions.is_empty(), "--extension"),
            some(!self.unknown_flags.is_empty(), &format!("unknown flags: {}", self.unknown_flags.join(" "))),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// 원본 `isBareResume`가 쓰는 `parsed.resume === true`.
    pub fn is_bare_resume(&self) -> bool {
        self.resume_picker && !self.version && self.list_models.is_none() && self.export.is_none()
    }
}

/// 원본 `takeFlagValue`: 다음 토큰이 없거나 비었거나(`allow_dash`가 아니면) `-`로 시작하면 오류. 성공하면 `i`를 값 위치로 옮긴다.
fn take_flag_value(args: &[String], i: &mut usize, flag: &str, allow_dash: bool) -> Result<String, CliParseError> {
    match args.get(*i + 1) {
        Some(v) if !v.is_empty() && (allow_dash || !v.starts_with('-')) => {
            *i += 1;
            Ok(v.clone())
        }
        _ => Err(CliParseError(format!("{flag} requires a value"))),
    }
}

fn take_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, CliParseError> {
    take_flag_value(args, i, flag, false)
}

/// 원본 `takePromptValue`: 인라인(`=`) 값이면 `-` 시작 허용, 분리 값이면 `-` 또는 `"- "` 시작만 허용.
fn take_prompt_value(args: &[String], i: &mut usize, flag: &str, inline: bool) -> Result<String, CliParseError> {
    let separated_dash = args.get(*i + 1).is_some_and(|v| v == "-" || v.starts_with("- "));
    take_flag_value(args, i, flag, inline || separated_dash)
}

/// 값이 필요한 플래그(`--credential` 등)의 사용 오류용: 다음 토큰이 없거나 `-`로 시작하면 `msg`.
fn take_selector(args: &[String], i: &mut usize, msg: &str) -> Result<String, CliParseError> {
    match args.get(*i + 1) {
        Some(v) if !v.is_empty() && !v.starts_with('-') => {
            *i += 1;
            Ok(v.clone())
        }
        _ => Err(CliParseError(msg.to_string())),
    }
}

/// 원본 `isStartupLoginCommandArg`.
fn is_startup_login_command_arg(args: &[String], index: usize) -> bool {
    let command = args[index].as_str();
    if command != "/login" && command != "login" {
        return false;
    }
    let count = args.len() - index - 1;
    count == 0 || (count == 1 && !args[index + 1].starts_with('-'))
}

/// 원본 `isStartupSlashCommandArg`(`/provider`와 그 오타 `/provicer`).
fn is_startup_slash_command_arg(arg: &str) -> bool {
    arg == "/provider" || arg.starts_with("/provider:") || arg == "/provicer" || arg.starts_with("/provicer:")
}

/// 원본 `prepareAcpTerminalAuthArgs`: `--acp-terminal-auth`를 걷어내고, 있었으면 `--mode acp`도 걷어낸다.
fn strip_acp_terminal_auth(input: &[String]) -> (Vec<String>, bool) {
    let without: Vec<String> = input.iter().filter(|a| a.as_str() != "--acp-terminal-auth").cloned().collect();
    if without.len() == input.len() {
        return (without, false);
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < without.len() {
        let arg = &without[i];
        if arg == "--mode" && without.get(i + 1).is_some_and(|v| v == "acp") {
            i += 2;
            continue;
        }
        if arg != "--mode=acp" {
            out.push(arg.clone());
        }
        i += 1;
    }
    (out, true)
}

impl Args {
    fn note_consumer(&mut self, name: &'static str, token: &'static str) {
        match self.consumer_flags.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 = token,
            None => self.consumer_flags.push((name, token)),
        }
    }
}

pub fn parse_args(input: &[String]) -> Result<Args, CliParseError> {
    let (stripped, terminal_auth) = strip_acp_terminal_auth(input);
    let mut args: Vec<String> = stripped;
    let mut out = Args::default();
    if terminal_auth {
        // 원본 `commands/acp.ts`: 터미널 인증이면 같은 `acp` 명령이 ACP 서버 대신 대화형 시작 흐름을 연다(모드를 acp로 고정하지 않는다).
        out.acp_terminal_auth = true;
    }
    let mut has_thinking = false;
    let mut i = 0;
    while i < args.len() {
        let mut arg = args[i].clone();
        let mut inline = false;
        if is_startup_login_command_arg(&args, i) {
            out.auth_bootstrap = true;
            let command = if arg == "login" { "/login" } else { arg.as_str() };
            let mut parts = vec![command.to_string()];
            parts.extend(args[i + 1..].iter().cloned());
            out.messages.push(parts.join(" "));
            break;
        }
        if is_startup_slash_command_arg(&arg) {
            out.messages.push(args[i..].join(" "));
            break;
        }
        if arg == "--" {
            for rest in args.iter().skip(i + 1) {
                match rest.strip_prefix('@') {
                    Some(f) => out.file_args.push(f.to_string()),
                    None => out.messages.push(rest.clone()),
                }
            }
            break;
        }
        // `--flag=value`는 첫 `=`에서 나눠 값이 다음 토큰인 것처럼 처리한다.
        if arg.starts_with("--")
            && let Some((name, value)) = arg.clone().split_once('=')
        {
            arg = name.to_string();
            args.insert(i + 1, value.to_string());
            inline = true;
        }
        if arg.starts_with('-') && !root_cli::is_known_root_flag_token(&arg) {
            if !out.unknown_flags.contains(&arg) {
                out.unknown_flags.push(arg.clone());
            }
            if inline {
                i += 1;
            }
            i += 1;
            continue;
        }
        match arg.as_str() {
            // 원본도 도움말은 빠른 길(`root_cli`)에서만 보여 주고, 여기서 찾은 `--help`는 쓰지 않는다.
            "--help" | "-h" => {}
            "--version" | "-v" => out.version = true,
            "--master" => {
                out.master = true;
            }
            "--scope" => {
                let scope = take_value(&args, &mut i, "--scope")?;
                if scope != "repo" && scope != "pwd" && scope != "global" {
                    return Err(CliParseError("invalid --scope value (expected repo, pwd, or global)".into()));
                }
                if out.master_scope.as_ref().is_some_and(|s| *s != scope) {
                    return Err(CliParseError("--scope cannot be specified with conflicting values".into()));
                }
                out.master_scope = Some(scope);
            }
            "--allow-home" => {
                out.allow_home = true;
            }
            "--mode" => {
                let m = take_value(&args, &mut i, "--mode")?;
                match m.as_str() {
                    // "host"는 원본에 없는 모드다(TUI 없이 세션 호스트만 띄운다. `host.rs`).
                    "text" | "json" | "host" | "acp" => out.mode = Some(m),
                    "rpc" | "rpc-ui" | "bridge" => {
                        return Err(CliParseError(format!(
                            "--mode {m} was removed; external control now uses the Gajae-Code SDK (docs/sdk.md)"
                        )));
                    }
                    _ => return Err(CliParseError(format!("invalid --mode value: {m} (expected text, json, or acp)"))),
                }
            }
            "--host-form" => match take_value(&args, &mut i, "--host-form")?.as_str() {
                "broker" => out.host_broker = true,
                "tui" => out.host_broker = false,
                other => return Err(CliParseError(format!("--host-form must be tui or broker, got {other}."))),
            },
            "--continue" | "-c" => out.continue_recent = true,
            "--resume" | "-r" | "--session" => match args.get(i + 1) {
                Some(next) if !next.is_empty() && !next.starts_with('-') => {
                    out.resume = Some(next.clone());
                    out.resume_picker = false;
                    i += 1;
                }
                _ => {
                    out.resume = None;
                    out.resume_picker = true;
                }
            },
            "--fork" => out.fork = Some(take_value(&args, &mut i, "--fork")?),
            "--provider" => {
                out.provider = Some(take_value(&args, &mut i, "--provider")?);
            }
            "--model" => out.model = Some(take_value(&args, &mut i, "--model")?),
            "--plan" => {
                // `plan` 모델 역할을 이번 실행만 덮는다(`main.rs`가 설정 덮어쓰기로 올린다).
                out.plan = Some(take_value(&args, &mut i, "--plan")?);
            }
            "--mpreset" => {
                out.mpreset = Some(take_value(&args, &mut i, "--mpreset")?);
            }
            "--default" => {
                out.default_preset = true;
            }
            "--api-key" => out.api_key = Some(take_value(&args, &mut i, "--api-key")?),
            "--credential" => {
                out.credential = Some(take_selector(&args, &mut i, "--credential requires <selector>")?);
            }
            "--prefer-credential" => {
                out.prefer_credential = Some(take_selector(&args, &mut i, "--prefer-credential requires <selector>")?);
            }
            "--system-prompt" => out.system_prompt = Some(take_prompt_value(&args, &mut i, "--system-prompt", inline)?),
            "--append-system-prompt" => {
                out.append_system_prompt = Some(take_prompt_value(&args, &mut i, "--append-system-prompt", inline)?)
            }
            "--clipboard-transport" => {
                let v = take_selector(&args, &mut i, "--clipboard-transport requires <auto|native|osc52|ssh>")?;
                if !matches!(v.as_str(), "auto" | "native" | "osc52" | "ssh") {
                    return Err(CliParseError(format!("invalid --clipboard-transport value: {v} (expected auto, native, osc52, or ssh)")));
                }
                out.clipboard_transport = Some(v);
            }
            "--clipboard-ssh-host" => {
                let v = take_selector(&args, &mut i, "--clipboard-ssh-host requires <alias>")?;
                if !is_bare_host_alias(&v) {
                    let quoted = serde_json::to_string(&v).unwrap_or_default();
                    return Err(CliParseError(format!(
                        "invalid --clipboard-ssh-host value: {quoted} (must be a bare host alias — no whitespace, control characters, or leading dash)"
                    )));
                }
                out.clipboard_ssh_host = Some(v);
            }
            "--mcp-config" => {
                if out.mcp_config.is_some() {
                    return Err(CliParseError("--mcp-config can only be specified once".into()));
                }
                if out.no_mcp {
                    return Err(CliParseError("--no-mcp and --mcp-config are mutually exclusive".into()));
                }
                match args.get(i + 1) {
                    Some(v) if !v.is_empty() && !v.starts_with('-') && std::path::Path::new(v).is_absolute() => {
                        out.mcp_config = Some(v.clone());
                        i += 1;
                    }
                    _ => return Err(CliParseError("--mcp-config requires <absolute-path>".into())),
                }
            }
            "--no-mcp" => {
                out.no_mcp = true;
                if out.mcp_config.is_some() {
                    return Err(CliParseError("--no-mcp and --mcp-config are mutually exclusive".into()));
                }
            }
            "--provider-session-id" => {
                out.provider_session_id = Some(take_value(&args, &mut i, "--provider-session-id")?);
            }
            "--no-session" => out.no_session = true,
            "--session-dir" => out.session_dir = Some(take_value(&args, &mut i, "--session-dir")?),
            "--models" => {
                let v = take_value(&args, &mut i, "--models")?;
                out.models = Some(v.split(',').map(|s| s.trim().to_string()).collect());
            }
            "--no-tools" => out.no_tools = true,
            "--no-lsp" => {
                out.no_lsp = true;
            }
            "--no-pty" => {
                out.no_pty = true;
            }
            "--tmux" => {
                out.tmux = true;
            }
            "--extension" | "-e" => {
                out.extensions.push(take_value(&args, &mut i, "--extension")?);
                out.note_consumer("extension", "--extension");
            }
            "--hook" => {
                out.hooks.push(take_value(&args, &mut i, "--hook")?);
                out.note_consumer("hook", "--hook");
            }
            "--no-extensions" => {
                out.no_extensions = true;
                out.note_consumer("no-extensions", "--no-extensions");
            }
            // 원본에서도 동작이 없다: "arbitrary skill discovery is always disabled"(`args.ts` `noSkills` 주석).
            "--no-skills" => {
                out.no_skills = true;
                out.note_consumer("no-skills", "--no-skills");
            }
            "--skills" => {
                let v = take_value(&args, &mut i, "--skills")?;
                out.skills = Some(v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect());
                out.note_consumer("skills", "--skills");
            }
            "--tools" => {
                let v = take_value(&args, &mut i, "--tools")?;
                out.tools = Some(v.split(',').map(|t| t.trim().to_lowercase()).filter(|t| !t.is_empty()).collect());
            }
            "--thinking" => {
                if has_thinking {
                    return Err(CliParseError("--thinking can only be specified once".into()));
                }
                has_thinking = true;
                let raw = match args.get(i + 1) {
                    Some(v) if !v.is_empty() && !v.starts_with('-') => {
                        i += 1;
                        v.clone()
                    }
                    _ => return Err(CliParseError(format!("--thinking requires <level> ({THINKING_LEVELS})"))),
                };
                out.thinking = Some(if raw == "off" {
                    None
                } else {
                    Some(Effort::parse(&raw).ok_or_else(|| {
                        CliParseError(format!("Invalid --thinking level \"{raw}\". Expected one of: {THINKING_LEVELS}"))
                    })?)
                });
            }
            "--print" | "-p" => out.print = true,
            "--export" => out.export = Some(take_value(&args, &mut i, "--export")?),
            "--no-rules" => {
                out.no_rules = true;
            }
            "--no-title" => {
                out.no_title = true;
            }
            "--list-models" => match args.get(i + 1) {
                Some(v) if !v.starts_with('-') && !v.starts_with('@') => {
                    out.list_models = Some(Some(v.clone()));
                    i += 1;
                }
                _ => out.list_models = Some(None),
            },
            a if a.starts_with('@') => out.file_args.push(a.get(1..).unwrap_or_default().to_string()),
            a if !a.starts_with('-') => out.messages.push(arg.clone()),
            // `-w`·`--worktree`: 원본은 `launch-worktree`가 따로 파싱하고 여기서는 건너뛴다.
            a if root_cli::is_externally_parsed_root_flag_token(a) => {
                out.worktree = true;
            }
            a => return Err(CliParseError(format!("Root option is declared but not parsed: {a}"))),
        }
        i += 1;
    }
    if out.master_scope.is_some() && !out.master {
        return Err(CliParseError("--scope requires --master".into()));
    }
    if out.master && out.master_scope.is_none() {
        out.master_scope = Some("repo".to_string());
    }
    if out.default_preset && out.mpreset.is_none() {
        return Err(CliParseError("--default requires --mpreset <name>".into()));
    }
    if out.credential.is_some() && out.prefer_credential.is_some() {
        return Err(CliParseError("--credential and --prefer-credential cannot be used together".into()));
    }
    if out.api_key.is_some() && out.prefer_credential.is_some() {
        return Err(CliParseError("--api-key and --prefer-credential cannot be used together".into()));
    }
    if out.mcp_config.is_some() && (out.list_models.is_some() || out.export.is_some()) {
        return Err(CliParseError(
            "--mcp-config is only supported in standalone interactive, tmux, print, text, or json modes.".into(),
        ));
    }
    Ok(out)
}

/// 원본 `/^[A-Za-z0-9][A-Za-z0-9._-]*$/`.
fn is_bare_host_alias(v: &str) -> bool {
    let mut chars = v.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Args, CliParseError> {
        parse_args(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn inline_values_files_and_double_dash() {
        let a = p(&["--model=x/y", "-p", "@a.txt", "hello", "--", "-not-a-flag", "@b.txt"]).unwrap();
        assert_eq!(a.model.as_deref(), Some("x/y"));
        assert!(a.print);
        assert_eq!(a.file_args, ["a.txt", "b.txt"]);
        assert_eq!(a.messages, ["hello", "-not-a-flag"]);
    }

    #[test]
    fn host_form은_broker_또는_tui만_받는다() {
        assert!(p(&["--mode", "host", "--host-form", "broker"]).unwrap().host_broker);
        assert!(!p(&["--mode", "host", "--host-form", "tui"]).unwrap().host_broker);
        assert!(!p(&["--mode", "host"]).unwrap().host_broker, "기본은 TUI 호스트 형태");
        assert_eq!(p(&["--host-form", "x"]).unwrap_err().0, "--host-form must be tui or broker, got x.");
    }

    #[test]
    fn export_takes_a_value_and_output_is_first_message() {
        let a = p(&["--export", "s.jsonl", "out.html"]).unwrap();
        assert_eq!(a.export.as_deref(), Some("s.jsonl"));
        assert_eq!(a.messages, ["out.html"]);
        assert_eq!(p(&["--export=s.jsonl"]).unwrap().export.as_deref(), Some("s.jsonl"));
        assert_eq!(p(&["--export"]).unwrap_err().0, "--export requires a value");
        assert_eq!(p(&["--export", "-p"]).unwrap_err().0, "--export requires a value");
    }

    #[test]
    fn thinking_rules_and_messages() {
        assert_eq!(p(&["--thinking", "off"]).unwrap().thinking, Some(None));
        assert_eq!(p(&["--thinking", "xhigh"]).unwrap().thinking, Some(Some(Effort::Xhigh)));
        assert_eq!(p(&["--thinking"]).unwrap_err().0, "--thinking requires <level> (off, minimal, low, medium, high, xhigh, max)");
        assert_eq!(
            p(&["--thinking", "inherit"]).unwrap_err().0,
            "Invalid --thinking level \"inherit\". Expected one of: off, minimal, low, medium, high, xhigh, max"
        );
        assert_eq!(p(&["--thinking", "low", "--thinking", "low"]).unwrap_err().0, "--thinking can only be specified once");
    }

    #[test]
    fn value_and_mode_errors() {
        assert_eq!(p(&["--model"]).unwrap_err().0, "--model requires a value");
        assert_eq!(p(&["--model", "-p"]).unwrap_err().0, "--model requires a value");
        assert_eq!(p(&["--mode=acp"]).unwrap().mode.as_deref(), Some("acp"));
        assert_eq!(p(&["--mode", "acp"]).unwrap().mode.as_deref(), Some("acp"));
        assert_eq!(p(&["--mode", "xml"]).unwrap_err().0, "invalid --mode value: xml (expected text, json, or acp)");
        assert_eq!(p(&["--mode", "rpc"]).unwrap_err().0, "--mode rpc was removed; external control now uses the Gajae-Code SDK (docs/sdk.md)");
        assert_eq!(p(&["--bogus"]).unwrap().assert_local().unwrap_err().0, "Unknown option: --bogus");
        assert!(p(&["--tmux"]).unwrap().tmux);
        assert!(p(&["--tmux"]).unwrap().unsupported_flags().is_empty(), "--tmux는 launch_tmux가 처리한다");
    }

    #[test]
    fn prompt_values_and_optional_list_models() {
        assert_eq!(p(&["--system-prompt=-x"]).unwrap().system_prompt.as_deref(), Some("-x"));
        assert_eq!(p(&["--system-prompt", "- item"]).unwrap().system_prompt.as_deref(), Some("- item"));
        assert_eq!(p(&["--system-prompt", "-x"]).unwrap_err().0, "--system-prompt requires a value");
        assert_eq!(p(&["--list-models"]).unwrap().list_models, Some(None));
        assert_eq!(p(&["--list-models", "gpt"]).unwrap().list_models, Some(Some("gpt".into())));
        assert_eq!(p(&["--list-models", "-p"]).unwrap().list_models, Some(None));
        assert_eq!(p(&["--tools", "Read, ,BASH"]).unwrap().tools, Some(vec!["read".into(), "bash".into()]));
    }

    #[test]
    fn 원본이_받는_플래그는_전부_받는다() {
        let a = p(&["--plan", "x", "--mpreset", "m", "--default", "--provider", "q", "--credential", "email:a@b", "--no-mcp", "--clipboard-transport=osc52", "--clipboard-ssh-host", "h1", "--allow-home", "--models", "a, b", "--no-lsp", "--no-pty", "--tmux", "--no-rules", "--no-title", "--provider-session-id", "pid"]).unwrap();
        assert_eq!(a.models, Some(vec!["a".to_string(), "b".to_string()]));
        assert!(a.unsupported_flags().is_empty(), "이 목록의 플래그는 모두 동작이 있다");
        assert!(a.tmux);
        assert_eq!(a.plan.as_deref(), Some("x"));
        assert_eq!(a.mpreset.as_deref(), Some("m"));
        assert_eq!(a.clipboard_transport.as_deref(), Some("osc52"));
        assert_eq!(p(&["--no-skills"]).unwrap().unsupported_flags().first().copied(), None, "원본에서도 동작이 없는 플래그");
        // `-w/--worktree`는 `launch_worktree`가 처리하므로 거부 목록에 오르지 않고 표지만 선다.
        for argv in [&["-w", "x"][..], &["-wfoo"][..], &["--worktree"][..]] {
            let a = p(argv).unwrap();
            assert!(a.worktree, "{argv:?}");
            assert!(a.unsupported_flags().is_empty(), "{argv:?}");
        }
    }

    #[test]
    fn 값과_선택기_오류_문구() {
        assert_eq!(p(&["--credential"]).unwrap_err().0, "--credential requires <selector>");
        assert_eq!(p(&["--clipboard-transport", "x"]).unwrap_err().0, "invalid --clipboard-transport value: x (expected auto, native, osc52, or ssh)");
        assert_eq!(p(&["--clipboard-ssh-host", "a b"]).unwrap_err().0, "invalid --clipboard-ssh-host value: \"a b\" (must be a bare host alias — no whitespace, control characters, or leading dash)");
        assert_eq!(p(&["--mcp-config", "rel"]).unwrap_err().0, "--mcp-config requires <absolute-path>");
        assert_eq!(p(&["--mcp-config", "/x", "--no-mcp"]).unwrap_err().0, "--no-mcp and --mcp-config are mutually exclusive");
        assert_eq!(p(&["--mcp-config", "/x", "--list-models"]).unwrap_err().0, "--mcp-config is only supported in standalone interactive, tmux, print, text, or json modes.");
        assert_eq!(p(&["--scope", "x"]).unwrap_err().0, "invalid --scope value (expected repo, pwd, or global)");
        assert_eq!(p(&["--scope", "pwd"]).unwrap_err().0, "--scope requires --master");
        assert_eq!(p(&["--master", "--scope", "pwd", "--scope", "repo"]).unwrap_err().0, "--scope cannot be specified with conflicting values");
        assert_eq!(p(&["--default"]).unwrap_err().0, "--default requires --mpreset <name>");
        assert_eq!(p(&["--credential", "a", "--prefer-credential", "b"]).unwrap_err().0, "--credential and --prefer-credential cannot be used together");
        assert_eq!(p(&["--api-key", "k", "--prefer-credential", "b"]).unwrap_err().0, "--api-key and --prefer-credential cannot be used together");
    }

    #[test]
    fn 알_수_없는_플래그는_끝에서_보고되고_다른_오류가_앞선다() {
        let a = p(&["--bogus=1", "-x", "--bogus", "hi"]).unwrap();
        assert_eq!(a.unknown_flags, ["--bogus", "-x"]);
        assert_eq!(a.messages, ["hi"]);
        assert_eq!(a.assert_local().unwrap_err().0, "Unknown option: --bogus");
        assert_eq!(p(&["--bogus", "--thinking", "foo"]).unwrap_err().0, "Invalid --thinking level \"foo\". Expected one of: off, minimal, low, medium, high, xhigh, max");
        assert_eq!(p(&["--hook", "a"]).unwrap().assert_local().unwrap_err().0, "Unknown option: --hook");
        assert_eq!(p(&["-e", "a"]).unwrap().assert_local().unwrap_err().0, "Unknown option: --extension");
        assert!(p(&["--no-skills"]).unwrap().assert_local().is_ok());
        assert_eq!(p(&["-"]).unwrap().unknown_flags, ["-"]);
        assert_eq!(p(&["-pv"]).unwrap().unknown_flags, ["-pv"]);
    }

    #[test]
    fn resume는_값이_없으면_선택기이고_충돌_검사는_파서에_없다() {
        let a = p(&["-r"]).unwrap();
        assert!(a.resume_picker && a.resume.is_none() && a.is_bare_resume());
        let a = p(&["--resume", "abc"]).unwrap();
        assert_eq!(a.resume.as_deref(), Some("abc"));
        assert!(!a.resume_picker);
        assert!(p(&["--session"]).unwrap().resume_picker);
        assert!(p(&["--resume=x", "--continue", "--fork", "y", "--no-session"]).is_ok());
        assert!(!p(&["-r", "--list-models"]).unwrap().is_bare_resume());
        assert!(!p(&["-r", "-p"]).unwrap().resume.is_some());
    }

    #[test]
    fn 시작_인자_login과_provider_슬래시_명령은_메시지가_된다() {
        let a = p(&["--model", "m", "login", "anthropic"]).unwrap();
        assert!(a.auth_bootstrap);
        assert_eq!(a.messages, ["/login anthropic"]);
        assert_eq!(p(&["/provider", "add", "--preset", "x"]).unwrap().messages, ["/provider add --preset x"]);
        assert!(!p(&["login", "a", "b"]).unwrap().auth_bootstrap);
    }

    #[test]
    fn acp_terminal_auth는_걷어내고_mode_acp도_함께_걷어낸다() {
        let a = p(&["--acp-terminal-auth", "--mode", "acp", "--model", "m"]).unwrap();
        assert!(a.acp_terminal_auth);
        assert_eq!(a.mode, None);
        assert!(a.unsupported_flags().is_empty(), "터미널 인증은 대화형 시작 흐름으로 이어지므로 거부하지 않는다");
    }
}
