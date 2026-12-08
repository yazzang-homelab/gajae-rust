//! bash 도구: 원본과 같은 내장 셸(`pi-shell`+brush)로 명령을 실행한다. 원본 `exec/bash-executor.ts`의 `executeBash`와 `tools/bash.ts`의 준비 단계를 옮겼다.
//!
//! - 실행은 `shell_client`가 띄운 격리 프로세스 사슬(감시자→감독자→실행기)의 내장 셸이 한다. 세션 범위(작업 장부)가 있는 호출과 `monitor`는 한 번 쓰고 닫는 셸이다(원본 관리형 작업의 `oneShot: true`).
//!   세션 범위가 없는 호출만 지속 셸(`cd`·변수·함수가 호출 사이에 이어진다)을 쓴다(원본 `executeBash`의 세션 키 경로).
//! - 실행 전에 원본처럼 끝의 `| head`/`| tail`과 군더더기 `2>&1`을 걷어내고(`pi_shell::fixup`), `PI_SHELL_PREFIX`를 앞에 붙이고, 셸 스냅샷을 불러오고, 출력 minimizer를 건다.
//! - stdout/stderr는 내장 셸이 합쳐 도착 순서를 보존한다.
//! - 출력은 [`crate::sink::OutputSink`]가 받는다: 꼬리 1024바이트만 남기고, 한 줄은 768바이트에서 자른다.
//!   잘랐으면 `ctx.artifacts_dir`에 전체 출력(최대 10 MiB)을 저장하고 본문과 안내에서 산출물을 가리킨다.
//! - 결과는 원본 `#buildCompletedResult`(`tools/bash.ts:999`)의 관리형 실행 경로(`tools/bash.ts:1194`)를 따른다: 본문 끝에 산출물 참조를 붙이고,
//!   `details`에는 `timeoutSeconds`와 절단 메타(`meta.truncation`)만 둔다. 절단 안내는 마무리 단계([`crate::meta`])가 붙인다.
//! - 타임아웃·취소 시 셸에 abort를 보내고(250ms 안에 안 끝나면 사슬을 닫아 프로세스 그룹과 손자까지 정리) 그 셸은 다시 쓰지 않는다.
//! - `pty: true`는 대화형 오버레이 다리([`crate::pty::BashPtyBridge`])가 있을 때만 로컬 PTY로 돈다
//!   (원본 `canUseInteractiveBashPty`): UI가 없거나 `GJC_NO_PTY`/`PI_NO_PTY=1`이면 일반 파이프 실행이다.

use std::sync::Arc;

use crate::bash_allowed_prefixes::{
    self, GJC_RALPLAN_ARTIFACT_ENV, GJC_RESTRICTED_ROLE_AGENT_BASH_ENV, GjcSessionBinding, Options as RestrictionOptions, READ_ONLY_BASH_ENV,
};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use gjc_core::{AgentTool, Concurrency, ToolContext, ToolError, ToolResult, jobs::JobHandle};
use serde_json::{Map, Value, json};

use crate::composer_bash_policy::check_composer_bash_policy;
use crate::meta::{ResultBuilder, format_artifact_reference};
use crate::path::resolve_path;
use crate::shell_client::{self, RunHandle, ShellClient};
use crate::shell_env;
use crate::shell_worker::{InitOptions, MinimizerWire, ResultWire, RunWire};
use crate::sink::{OutputSink, OutputSummary};
use crate::trunc::truncate_tail_bytes;
use crate::{fmt_num, req_str};

const DESCRIPTION: &str = include_str!("../prompts/bash.md");

const DEFAULT_TIMEOUT_SECS: f64 = 300.0;
const MIN_TIMEOUT_SECS: f64 = 1.0;
const MAX_TIMEOUT_SECS: f64 = 3600.0;
/// 원본 `tools.bashOutputTailBytes` 기본값(1 KiB) · `tools.bashOutputHeadBytes` 기본값(0 KiB).
pub const DEFAULT_TAIL_BYTES: usize = 1024;
pub const DEFAULT_HEAD_BYTES: usize = 0;
/// 원본 `resolveBashOutputSinkTailBytes`·`resolveBashOutputSinkHeadBytes`(`tools/output-meta.ts`, #8037).
/// bash 전용 키 `tools.bashOutputTailBytes`·`tools.bashOutputHeadBytes`(KiB, 소수 허용)를 바이트로 바꾼다.
/// 공용 `tools.artifact*Bytes`는 읽지 않는다. `_has`는 호출부 호환을 위해 남긴다.
pub fn resolve_output_budget(get: impl Fn(&str) -> Option<f64>, _has: impl Fn(&str) -> bool) -> (usize, usize) {
    let kib = |path: &str, default: usize| -> usize {
        get(path).filter(|v| v.is_finite()).map_or(default, |kb| (kb * 1024.0).max(0.0) as usize)
    };
    (kib("tools.bashOutputTailBytes", DEFAULT_TAIL_BYTES), kib("tools.bashOutputHeadBytes", DEFAULT_HEAD_BYTES))
}
/// 원본 `tools.outputMaxColumns` 기본값: 한 줄에 남기는 바이트 상한.
const MAX_COLUMNS: usize = 768;
/// 원본 `LONG_SLEEP_THRESHOLD_SEC`.
const LONG_SLEEP_THRESHOLD_SECS: f64 = 120.0;
/// 원본 `BASH_ERROR_MAX_BYTES`.
const ERROR_MAX_BYTES: usize = 4096;
/// 원본 `CANCEL_CLEANUP_WAIT_MS`: 취소 뒤 셸이 abort를 받아 끝나길 기다리는 시간.
const CANCEL_CLEANUP_WAIT: Duration = Duration::from_millis(250);
/// 원본 `buildMinimizerOptions`의 `maxCaptureBytes` 상한이자 설정 기본값.
const MINIMIZER_MAX_CAPTURE_BYTES: u32 = 4 * 1024 * 1024;
const UPDATE_THROTTLE: Duration = Duration::from_millis(50);

/// 원본 `NON_INTERACTIVE_ENV`.
pub const NON_INTERACTIVE_ENV: &[(&str, &str)] = &[
    ("PAGER", "cat"),
    ("GIT_PAGER", "cat"),
    ("MANPAGER", "cat"),
    ("SYSTEMD_PAGER", "cat"),
    ("BAT_PAGER", "cat"),
    ("DELTA_PAGER", "cat"),
    ("GH_PAGER", "cat"),
    ("GLAB_PAGER", "cat"),
    ("PSQL_PAGER", "cat"),
    ("MYSQL_PAGER", "cat"),
    ("AWS_PAGER", ""),
    ("HOMEBREW_PAGER", "cat"),
    ("LESS", "FRX"),
    ("TERM", "dumb"),
    ("GPG_TTY", "not a tty"),
    ("NO_COLOR", "1"),
    ("PYTHONUNBUFFERED", "1"),
    ("GIT_EDITOR", "true"),
    ("VISUAL", "true"),
    ("EDITOR", "true"),
    ("GIT_TERMINAL_PROMPT", "0"),
    ("SSH_ASKPASS", "/usr/bin/false"),
    ("npm_config_yes", "true"),
    ("npm_config_update_notifier", "false"),
    ("npm_config_fund", "false"),
    ("npm_config_audit", "false"),
    ("npm_config_progress", "false"),
    ("PNPM_DISABLE_SELF_UPDATE_CHECK", "true"),
    ("PNPM_UPDATE_NOTIFIER", "false"),
    ("YARN_ENABLE_TELEMETRY", "0"),
    ("YARN_ENABLE_PROGRESS_BARS", "0"),
    ("CARGO_TERM_PROGRESS_WHEN", "never"),
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("PIP_NO_INPUT", "1"),
    ("PIP_DISABLE_PIP_VERSION_CHECK", "1"),
    ("TF_INPUT", "0"),
    ("TF_IN_AUTOMATION", "1"),
    ("GH_PROMPT_DISABLED", "1"),
    ("COMPOSER_NO_INTERACTION", "1"),
    ("CLOUDSDK_CORE_DISABLE_PROMPTS", "1"),
];

/// 마스터 세션이 bash 자식에 심는 env(원본 `masterModeContext`의 bash 연결).
/// `SessionScope`의 [`MASTER_ENV_KEY`] 확장으로 건다.
pub const MASTER_ENV_KEY: &str = "master-bash-env";

/// 원본 `#executeDirectMasterSpawn`의 실행 콜: strict `gjc sdk spawn`을 마스터 세션 안에서 셸 없이
/// 프로세스 내 실행한다. `SessionScope`의 [`DIRECT_SPAWN_KEY`] 확장으로 건다(등록은 마스터 세션만).
pub const DIRECT_SPAWN_KEY: &str = "master-direct-spawn";

/// 프로세스 내 strict spawn의 출력(원본 `#runDirectMasterSpawn`의 `BashResult`).
pub struct DirectSpawnOutput {
    /// 렌더된 표 또는 `--json`의 `rendered` 직렬화(원본 `output`).
    pub output: String,
    /// 원본 `exitCode`(성공은 0).
    pub exit_code: i32,
}

/// (strict 토큰, 명령 cwd, 마스터 env) → 출력. `Err`는 도구 오류 문구다(원본 `ToolError`·`SdkMasterCliError`·`PublicCommandFailure`의 message).
pub type DirectSpawnFn = dyn Fn(Vec<String>, std::path::PathBuf, Arc<MasterEnv>) -> Result<DirectSpawnOutput, String> + Send + Sync;
pub struct DirectSpawn(pub Arc<DirectSpawnFn>);
/// 원본 `GJC_MASTER_CAPABILITY`·`GJC_MASTER_OWNER_SESSION_ID`(`MASTER_OWNER_SESSION_ENV`).
pub const MASTER_CAPABILITY_ENV: &str = "GJC_MASTER_CAPABILITY";
pub const MASTER_OWNER_SESSION_ENV: &str = "GJC_MASTER_OWNER_SESSION_ID";

/// 마스터 문맥의 bash env: 1회 spawn 권한과 소유 세션 id.
#[derive(Debug)]
pub struct MasterEnv {
    pub capability: String,
    pub owner_session_id: String,
}

/// 원본 `strictDirectSdkSpawnTokens`의 조그만 렉서: 셸 인용은 인자 값에 허용하고 연산자·확장·줄바꿈은 전부 거절한다.
/// `gjc sdk spawn …` 모양일 때만 토큰 목록을 돌려준다.
pub fn strict_sdk_spawn_tokens(command: &str) -> Option<Vec<String>> {
    if command.is_empty() {
        return None;
    }
    let mut tokens: Vec<String> = Vec::new();
    let mut token = String::new();
    let mut started = false;
    let mut quote: Option<char> = None;
    for c in command.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                token.push(c);
            }
            started = true;
            continue;
        }
        if ";&|<>()$`\\*?[]{}#!\n\r".contains(c) {
            return None;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            started = true;
            continue;
        }
        if c.is_whitespace() {
            if started {
                tokens.push(std::mem::take(&mut token));
                started = false;
            }
            continue;
        }
        token.push(c);
        started = true;
    }
    if quote.is_some() {
        return None;
    }
    if started {
        tokens.push(token);
    }
    (tokens.len() >= 3 && tokens[0] == "gjc" && tokens[1] == "sdk" && tokens[2] == "spawn").then_some(tokens)
}

/// 원본 `masterCommandEnvOverrides` + `resolvedEnv`의 마스터 칸 + `unsetEnv`의 소유 id 벗기기(원본 bash.ts 1522-1550).
/// strict `gjc sdk spawn`이면 호출 env를 통째로 버리고 권한을 심는다. 그 밖의 명령은 호출 env에서 두 마스터 변수를 걸러낸다.
/// `raw`는 인자 그대로의 명령, `command`는 정규화된 명령: 둘 다 strict일 때만 권한 경로다(원본 1522).
/// 반환은 (env에 얹는 쌍, unset할 이름).
fn master_env_overrides(ctx: &ToolContext, raw: &str, command: &str, caller_env: &[(String, String)]) -> (Vec<(String, String)>, Vec<String>) {
    let master = ctx
        .scope
        .as_ref()
        .and_then(|scope| scope.extension(MASTER_ENV_KEY))
        .and_then(|a| a.downcast::<MasterEnv>().ok());
    let strict = strict_sdk_spawn_tokens(raw).is_some() && strict_sdk_spawn_tokens(command).is_some();
    let mut out: Vec<(String, String)> = if strict {
        Vec::new()
    } else {
        caller_env.iter().filter(|(k, _)| k != MASTER_CAPABILITY_ENV && k != MASTER_OWNER_SESSION_ENV).cloned().collect()
    };
    let mut unset: Vec<String> = Vec::new();
    match master {
        Some(master) => {
            if strict {
                out.push((MASTER_CAPABILITY_ENV.to_string(), master.capability.clone()));
            }
            out.push((MASTER_OWNER_SESSION_ENV.to_string(), master.owner_session_id.clone()));
        }
        // 마스터가 아닌 세션은 상속된 소유 id가 스스로 표시를 틀리지 않게 벗긴다(원본 1544-1550).
        None => unset.push(MASTER_OWNER_SESSION_ENV.to_string()),
    }
    (out, unset)
}

/// 원본 `buildGjcRuntimeSessionEnv({sessionFile: null, sessionId, cwd})`: 명령이 자기 세션을 알도록 `GJC_SESSION_ID`·`GJC_SESSION_CWD`를 얹는다.
/// 호출 env(마스터 칸)가 뒤에 얹혀 이긴다.
fn session_env(ctx: &ToolContext) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(id) = ctx.scope.as_ref().map(|s| s.session_id()).filter(|id| !id.is_empty()) {
        out.push(("GJC_SESSION_ID".to_string(), id));
    }
    if !ctx.cwd.as_os_str().is_empty() {
        out.push(("GJC_SESSION_CWD".to_string(), ctx.cwd.to_string_lossy().into_owned()));
    }
    out
}

/// `bash` 도구.
#[derive(Debug, Clone)]
pub struct BashTool {
    /// 결과에 남기는 tail 윈도우 크기(원본 기본 1024바이트).
    pub tail_bytes: usize,
    /// 머리 창 크기(원본 `headBytes`). 0이면 꼬리 창만 남긴다.
    pub head_bytes: usize,
    /// 원본 `async.enabled`(기본 꺼짐): 켜지면 스키마에 `async` 인자가 생기고 설명에 async 안내가 붙는다.
    async_enabled: bool,
    description: String,
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new(false)
    }
}

impl BashTool {
    pub fn new(async_enabled: bool) -> Self {
        Self { tail_bytes: DEFAULT_TAIL_BYTES, head_bytes: 0, async_enabled, description: render_description(async_enabled) }
    }

    /// 출력 예산(꼬리·머리 바이트)을 건다(원본이 싱크에 거는 `spillThreshold`·`headBytes`).
    pub fn with_output_budget(mut self, tail_bytes: usize, head_bytes: usize) -> Self {
        self.tail_bytes = tail_bytes;
        self.head_bytes = head_bytes;
        self
    }
}

/// 원본 `prompts/tools/bash.md`의 `{{#if asyncEnabled}}` 두 곳을 펼친다(제한 프로필·접기 분기는 이 재구현에서 늘 같은 값이다).
fn render_description(async_enabled: bool) -> String {
    if !async_enabled {
        return DESCRIPTION.to_string();
    }
    const URIS: &str = "- Internal URIs (`agent://`, `artifact://`, `rule://`, `local://`) are auto-resolved to filesystem paths\n";
    const WAIT: &str = "# Waiting for background work\n";
    debug_assert!(DESCRIPTION.matches(URIS).count() == 1 && DESCRIPTION.matches(WAIT).count() == 1);
    DESCRIPTION
        .replacen(URIS, &format!("{URIS}{ASYNC_INSTRUCTION}"), 1)
        .replacen(WAIT, &format!("{ASYNC_SECTION}{WAIT}"), 1)
}

const ASYNC_INSTRUCTION: &str = "- Use `async: true` for long-running commands when you don't need immediate output; the call returns a background job ID and the result is delivered automatically as a follow-up.\n";
const ASYNC_SECTION: &str = "# Timeout and async\n\n- `timeout` (seconds) caps the **wall-clock duration** of the command. When it elapses the process is killed and the call returns with a timeout annotation. Range: `1`–`3600`s; default `300`s.\n- `async: true` only defers **reporting** of the result — it does NOT disable, extend, or detach the timeout. A daemon started with `async: true` is still killed when `timeout` elapses, regardless of how long the agent waits before reading the result.\n- For long-running daemons (dev servers, watchers): either pass an explicit large `timeout` (up to `3600`), or fully detach the process from this shell using `nohup …  &` / `setsid … &` / `disown` so it survives independent of the bash call's lifecycle.\n";

/// 선두 `cd <한 단어> && 나머지`를 `(cwd, 나머지)`로 분해한다(원본 `bash.ts:239-255`).
fn promote_leading_cd(command: &str) -> Option<(&str, &str)> {
    let rest = command.trim_start().strip_prefix("cd ")?.trim_start();
    let word_end = rest.find(char::is_whitespace)?;
    let word = rest.get(..word_end)?;
    if word.is_empty() || word == "-" || !word.chars().all(|c| c.is_alphanumeric() || "_./~@+-%:,=".contains(c)) {
        return None;
    }
    let after = rest.get(word_end..)?.trim_start();
    let cmd = after.strip_prefix("&&")?;
    if cmd.starts_with('&') {
        return None;
    }
    let cmd = cmd.trim_start();
    if cmd.is_empty() { None } else { Some((word, cmd)) }
}

fn valid_env_name(k: &str) -> bool {
    let mut chars = k.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_') && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

// ─── 결과 조립 ───────────────────────────────────────────────

/// JS 숫자처럼 적는다: 정수면 정수로(`300`), 아니면 소수로.
fn number_json(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e15 { json!(n as i64) } else { json!(n) }
}

/// 원본 `formatDuration`(`bash-sleep-advisory.ts`): 1분 미만은 `Ns`, 그 밖은 반올림한 `Nm`.
fn advisory_duration(seconds: f64) -> String {
    if seconds < 60.0 { format!("{}s", seconds.round() as i64) } else { format!("{}m", (seconds / 60.0).round() as i64) }
}

/// 명령에서 `sleep <수>[smhd]`를 찾아 초로 돌려준다. 원본 `SLEEP_DURATION_RE`
/// (`/(?:^|[\s;&|]+)sleep\s+([0-9]+(?:\.[0-9]+)?)([smhd]?)/`)의 첫 일치.
fn first_sleep_seconds(command: &str) -> Option<f64> {
    let mut from = 0;
    while let Some(found) = command.get(from..).and_then(|rest| rest.find("sleep")) {
        let at = from + found;
        from = at + "sleep".len();
        let boundary = command.get(..at).and_then(|before| before.chars().next_back()).is_none_or(|c| c.is_whitespace() || matches!(c, ';' | '&' | '|'));
        if !boundary {
            continue;
        }
        let after = command.get(from..).unwrap_or("");
        let digits_at = after.find(|c: char| !c.is_whitespace()).unwrap_or(after.len());
        if digits_at == 0 {
            continue;
        }
        let number = after.get(digits_at..).unwrap_or("");
        let int_len = number.find(|c: char| !c.is_ascii_digit()).unwrap_or(number.len());
        if int_len == 0 {
            continue;
        }
        let mut len = int_len;
        if let Some(fraction) = number.get(int_len..).and_then(|r| r.strip_prefix('.')) {
            let fraction_len = fraction.find(|c: char| !c.is_ascii_digit()).unwrap_or(fraction.len());
            if fraction_len > 0 {
                len += 1 + fraction_len;
            }
        }
        let value: f64 = number.get(..len)?.parse().ok()?;
        let unit = number.get(len..).and_then(|r| r.chars().next());
        return Some(match unit {
            Some('m') => value * 60.0,
            Some('h') => value * 3600.0,
            Some('d') => value * 86400.0,
            _ => value,
        });
    }
    None
}

/// 원본 `longSleepAdvisory`: 긴 `sleep`에 붙이는 권고. 명령을 막지는 않는다.
fn long_sleep_advisory(command: &str, timeout_secs: f64) -> Option<String> {
    let requested = first_sleep_seconds(command)?;
    if requested < LONG_SLEEP_THRESHOLD_SECS {
        return None;
    }
    let mut parts = vec![format!(
        "Note: this command requests a sleep of ~{}, during which the session produces no output and is indistinguishable from a hang (#4465).",
        advisory_duration(requested)
    )];
    if timeout_secs < requested {
        parts.push(format!(
            "The execution timeout will kill this command after ~{}, so the effective silent wait is bounded by the timeout, not the requested sleep.",
            advisory_duration(timeout_secs)
        ));
    }
    parts.push("Long blocking sleeps are not how to wait for subagents or background jobs.".to_string());
    parts.push("Prefer `subagent await` (which emits periodic liveness) or `job poll` to wait observably.".to_string());
    Some(parts.join(" "))
}

/// 원본 `artifactReferenceForResult`.
fn artifact_reference(summary: &OutputSummary) -> Option<String> {
    summary.artifact_id.as_deref().map(|id| format_artifact_reference(id, summary.artifact_truncated_bytes))
}

/// 원본 `artifactReferenceIsReachable`: 글 안에 이미 그 산출물을 가리키는 말이 있는가.
fn artifact_reference_is_reachable(text: &str, summary: &OutputSummary) -> bool {
    let Some(id) = summary.artifact_id.as_deref() else { return false };
    if !text.contains(&format!("artifact://{id}")) {
        return false;
    }
    summary.artifact_truncated_bytes.is_none() || text.contains(&format_artifact_reference(id, summary.artifact_truncated_bytes))
}

/// 원본 `artifactWriterFailureNotice`.
fn artifact_writer_failure_notice(summary: &OutputSummary) -> Option<String> {
    let diagnostic = summary.artifact_failure_diagnostic.as_deref().filter(|d| !d.is_empty())?;
    if let Some(rest) = diagnostic.strip_prefix("unavailable:") {
        return Some(format!("Bash output artifact unavailable: {}", rest.trim()));
    }
    let normalized = diagnostic.strip_prefix("failed:").map_or(diagnostic, str::trim);
    Some(format!("Bash output artifact writer failed: {normalized}"))
}

/// 원본 `appendArtifactDetails`: 본문 끝에 산출물 참조와 저장 실패 안내를 붙인다.
fn append_artifact_details(text: &str, summary: &OutputSummary) -> String {
    let mut suffix_parts: Vec<String> = Vec::new();
    if let Some(reference) = artifact_reference(summary)
        && !artifact_reference_is_reachable(text, summary)
    {
        suffix_parts.push(reference);
    }
    if let Some(notice) = artifact_writer_failure_notice(summary)
        && !text.contains(&notice)
    {
        suffix_parts.push(notice);
    }
    if suffix_parts.is_empty() {
        return text.to_string();
    }
    format!("{text}{}{}", if text.ends_with('\n') { "" } else { "\n" }, suffix_parts.join("\n\n"))
}

/// `text`의 `at`에서 시작하는 상태 문구(`Command timed out[ after N second[s]]`, `Command cancelled`, `Command aborted`)의 길이.
fn status_phrase_len(text: &str, allow_aborted: bool) -> Option<usize> {
    let rest = text.strip_prefix("Command ")?;
    let base = "Command ".len();
    if rest.starts_with("cancelled") {
        return Some(base + "cancelled".len());
    }
    if allow_aborted && rest.starts_with("aborted") {
        return Some(base + "aborted".len());
    }
    let after = rest.strip_prefix("timed out")?;
    let mut len = base + "timed out".len();
    if let Some(tail) = after.strip_prefix(" after ") {
        let digits = tail.find(|c: char| !c.is_ascii_digit()).unwrap_or(tail.len());
        if digits > 0
            && let Some(unit) = tail.get(digits..).and_then(|r| r.strip_prefix(" second"))
        {
            len += " after ".len() + digits + " second".len() + usize::from(unit.starts_with('s'));
        }
    }
    Some(len)
}

/// 원본 `failureStatusCause`의 취소 가지(시간 초과도 실행기는 `cancelled`로 돌려준다): 글 맨 앞의 `[상태]`, 없으면 글에 마지막으로 나온 상태 문구, 그것도 없으면 `Command cancelled`.
fn cancelled_status_cause(text: &str) -> String {
    if let Some(inner) = text.strip_prefix('[')
        && let Some(len) = status_phrase_len(inner, false)
        && inner.get(len..).is_some_and(|r| r.starts_with(']'))
    {
        return inner.get(..len).unwrap_or("Command cancelled").to_string();
    }
    let mut last: Option<&str> = None;
    let mut from = 0;
    while let Some(found) = text.get(from..).and_then(|rest| rest.find("Command ")) {
        let at = from + found;
        match text.get(at..).and_then(|rest| status_phrase_len(rest, true)) {
            Some(len) => {
                last = text.get(at..at + len);
                from = at + len;
            }
            None => from = at + "Command ".len(),
        }
    }
    last.unwrap_or("Command cancelled").to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Exited,
    TimedOut,
    Cancelled,
    /// 사용자 steer로 뒤로 넘겨졌다(명령은 그대로 돈다).
    Folded,
}

/// 실패 메시지(원본 `formatBashFailureMessage`): 본문(꼬리 절단) + `\n\n` + 접미(산출물 참조, 저장 실패 안내, 원인),
/// 전체 4096 바이트 이내. `text` 끝에 원인이 이미 있으면 한 번만 남긴다.
fn failure_message(summary: &OutputSummary, text: &str, status_cause: &str) -> String {
    let body_text = [format!("\n\n{status_cause}"), format!("\n{status_cause}"), status_cause.to_string()]
        .iter()
        .find_map(|suffix| text.strip_suffix(suffix.as_str()))
        .unwrap_or(text);
    let mut suffix_parts: Vec<String> = Vec::new();
    if let Some(reference) = artifact_reference(summary)
        && !artifact_reference_is_reachable(text, summary)
    {
        suffix_parts.push(reference);
    }
    if let Some(notice) = artifact_writer_failure_notice(summary) {
        suffix_parts.push(notice);
    }
    suffix_parts.push(status_cause.to_string());
    let suffix = suffix_parts.join("\n\n");
    let separator = if body_text.is_empty() { "" } else { "\n\n" };
    let budget = ERROR_MAX_BYTES.saturating_sub(suffix.len() + separator.len());
    let body = truncate_tail_bytes(body_text, budget).0;
    format!("{body}{}{suffix}", if body.is_empty() { "" } else { separator })
}

fn parse_timeout(args: &Value) -> (f64, f64) {
    let requested = args.get("timeout").and_then(Value::as_f64).unwrap_or(DEFAULT_TIMEOUT_SECS);
    let requested = if requested.is_finite() { requested } else { DEFAULT_TIMEOUT_SECS };
    (requested, requested.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS))
}

/// 명령을 띄운다: 인자 검사·작업 디렉터리·환경·시간 제한을 풀고 셸을 시작한다. 돌려주는 글은 앞의 `cd`를 떼어낸 명령이다.
/// 실행 방식. `one_shot`: 쓰고 닫는 셸(원본 `oneShot`). `unbounded`: 시간 제한이 없다(제한 없는 monitor).
#[derive(Clone, Copy)]
struct Spawn {
    composer_policy: bool,
    one_shot: bool,
    unbounded: bool,
}

/// 인자에서 푼 명령 준비물(원본 `#prepareBashExecution`의 공용 앞부분). `command`는 끝의 `| head`·`| tail`·
/// 군더더기 `2>&1` 걷어내기(`pi_shell::fixup`)와 선두 `cd` 승격이 반영된 것이다.
struct Prep {
    command: String,
    cwd: std::path::PathBuf,
    env: Vec<(String, String)>,
    timeout: f64,
    requested: f64,
    clamped: bool,
    notices: Vec<String>,
    /// 제한 세션: 셸 스냅샷·`PI_SHELL_PREFIX`를 끄고 한 번 쓰는 셸로 돈다(원본 `#isolateRestrictedShell`).
    isolate_shell: bool,
    /// 제한 세션이 명령에 얹는 고정 환경(원본 `READ_ONLY_BASH_ENV`·`GJC_RESTRICTED_ROLE_AGENT_BASH`).
    restricted_env: Vec<(String, String)>,
}

/// `spawn_run`·`run_bash_pty`가 같이 쓰는 인자 검사·준비(원본 `#prepareBashExecution`).
fn prepare(args: &Value, ctx: &ToolContext, composer_policy: bool) -> Result<Prep, ToolError> {
    let command_arg = req_str(args, "command")?;
    let (requested, timeout) = parse_timeout(args);

    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(obj) = args.get("env").and_then(Value::as_object) {
        for (k, v) in obj {
            if !valid_env_name(k) {
                return Err(ToolError::new(format!("Invalid bash env name: {k}")));
            }
            let Some(s) = v.as_str() else { return Err(ToolError::new(format!("Invalid bash env value for {k}: expected a string"))) };
            env.push((k.clone(), s.to_string()));
        }
    }

    let mut cwd_arg = args.get("cwd").and_then(Value::as_str);
    // 원본 `#prepareBashExecution`(`tools/bash.ts:1381`): `bash.stripTrailingHeadTail`(기본 켜짐)이면 끝의 `| head`·`| tail`과 군더더기 `2>&1`을 먼저 걷어낸다.
    let fixup = pi_shell::fixup::apply_bash_fixups(command_arg);
    let fixed: &str = if fixup.stripped.is_empty() { command_arg } else { fixup.command.as_str() };
    let mut command = fixed.to_string();
    if cwd_arg.is_none()
        && let Some((dir, rest)) = promote_leading_cd(fixed)
    {
        cwd_arg = Some(dir);
        command = rest.to_string();
    }
    // ─── 제한 세션 게이트(원본 `#prepareBashExecution`의 allowlist·정규화) ──────────
    let restriction = ctx.scope.as_ref().map(|s| s.bash_restriction()).unwrap_or_default();
    let read_only = restriction.profile.is_some_and(|p| p.is_read_only());
    let restricted = read_only || !restriction.prefixes.is_empty();
    // 제한 세션의 env 인수는 `GJC_RALPLAN_ARTIFACT` 단독 + `--artifact-env` 명령 한 가지만 허용한다.
    if restricted && !env.is_empty() {
        let is_ralplan_artifact_env = !read_only
            && env.len() == 1
            && env.iter().any(|(k, _)| k == GJC_RALPLAN_ARTIFACT_ENV)
            && command_arg.contains(&format!("--artifact-env {GJC_RALPLAN_ARTIFACT_ENV}"));
        if !is_ralplan_artifact_env {
            let mode = if read_only { "Read-only" } else { "Restricted role-agent" };
            return Err(ToolError::new(format!("{mode} bash only allows the {GJC_RALPLAN_ARTIFACT_ENV} env override for --artifact-env.")));
        }
    }
    if !restriction.prefixes.is_empty() {
        // 원본: 걷어내기 전 원문과 정규화된 명령을 둘 다 접두로 검사한다.
        let commands_to_check: Vec<&str> = if command_arg == command { vec![command.as_str()] } else { vec![command_arg, command.as_str()] };
        let binding = (!read_only).then(|| GjcSessionBinding {
            session_id: ctx.scope.as_ref().map(|s| s.session_id()),
            credential_session_id: restriction.credential_session_id.clone(),
            worktree_root: ctx.cwd.clone(),
            invocation_cwd: match cwd_arg {
                Some(c) if !c.contains("://") && !c.contains("local:/") => resolve_path(&ctx.cwd, c),
                _ => ctx.cwd.clone(),
            },
        });
        for command_to_check in commands_to_check {
            let gate = bash_allowed_prefixes::check_bash_allowed_prefixes(
                command_to_check,
                &restriction.prefixes,
                &RestrictionOptions { profile: restriction.profile, binding: binding.as_ref() },
            );
            if !gate.allowed {
                return Err(ToolError::new(gate.reason.unwrap_or_else(|| "Command blocked by restricted role-agent bash allowlist.".into())));
            }
        }
    }
    if read_only {
        // 원본 `normalizeReadOnlyBashCommand`: 검사를 통과한 명령만 `'푼 실행파일' '인자'…`로 바꾼다.
        let Some(normalized) = bash_allowed_prefixes::normalize_read_only_bash_command(&command) else {
            return Err(ToolError::new("Read-only bash command could not be normalized safely."));
        };
        command = normalized;
    }
    // 원본 `bash.ts`: 원본 명령과 변환된 명령이 다르면 둘 다 활성 모델 기준 Composer 정책에 건다. 모델은 호출마다 문맥에서 읽는다.
    if composer_policy && let Some(model) = &ctx.model {
        let commands: Vec<&str> = if command_arg == command { vec![command_arg] } else { vec![command_arg, command.as_str()] };
        if let Err(block) = check_composer_bash_policy(Some(&model.id), Some(&model.provider), &commands) {
            return Err(ToolError::new(block.message));
        }
    }
    let cwd = match cwd_arg {
        Some(c) => resolve_path(&ctx.cwd, c),
        None => ctx.cwd.clone(),
    };
    match std::fs::metadata(&cwd) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Err(ToolError::new(format!("Working directory is not a directory: {}", cwd.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::new(format!(
                "Working directory does not exist: {}. Pass an existing directory as `cwd` (relative paths resolve against {}); the command was not run.",
                cwd.display(),
                ctx.cwd.display()
            )));
        }
        Err(e) => return Err(ToolError::new(format!("Cannot access working directory {}: {e}", cwd.display()))),
    }

    // 제한 세션의 cwd는 작업 폴더 안이어야 한다(원본 `assertCwdInsideWorkspace`).
    if restricted {
        let real_workspace = std::fs::canonicalize(&ctx.cwd).map_err(|e| ToolError::new(format!("{e}")))?;
        let real_cwd = std::fs::canonicalize(&cwd).map_err(|e| ToolError::new(format!("{e}")))?;
        if real_cwd != real_workspace && !real_cwd.starts_with(&real_workspace) {
            return Err(ToolError::new("restricted bash cwd must stay inside the workspace"));
        }
    }
    if !read_only && !restriction.prefixes.is_empty() {
        // 원본 마지막 단계: workflow 제한 명령을 `'푼 실행파일' '인자'…`로 바꿔 실행한다(git diff 계열에는 --no-ext-diff/--no-textconv가 붙는다).
        let binding = GjcSessionBinding {
            session_id: ctx.scope.as_ref().map(|s| s.session_id()),
            credential_session_id: restriction.credential_session_id.clone(),
            worktree_root: ctx.cwd.clone(),
            invocation_cwd: cwd.clone(),
        };
        let Some(normalized) = bash_allowed_prefixes::normalize_workflow_bash_command(
            &command,
            &restriction.prefixes,
            &RestrictionOptions { profile: None, binding: Some(&binding) },
        ) else {
            return Err(ToolError::new("Restricted role-agent bash command could not be normalized safely."));
        };
        command = normalized;
    }

    let clamped = (requested - timeout).abs() > f64::EPSILON;
    let mut notices: Vec<String> = Vec::new();
    if clamped {
        notices.push(format!("Timeout clamped to {}s (requested {}s; allowed range 1-3600s).", fmt_num(timeout), fmt_num(requested)));
    }
    if let Some(advisory) = long_sleep_advisory(&command, timeout) {
        notices.push(advisory);
    }
    let isolate_shell = restricted;
    // 원본 `resolvedEnv`: read-only면 `READ_ONLY_BASH_ENV`, 접두가 있으면 `GJC_RESTRICTED_ROLE_AGENT_BASH=1`.
    let mut restricted_env: Vec<(String, String)> = Vec::new();
    if read_only {
        restricted_env.extend(READ_ONLY_BASH_ENV.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())));
    }
    if !restriction.prefixes.is_empty() {
        restricted_env.push((GJC_RESTRICTED_ROLE_AGENT_BASH_ENV.to_string(), "1".to_string()));
    }
    Ok(Prep { command, cwd, env, timeout, requested, clamped, notices, isolate_shell, restricted_env })
}

async fn spawn_run(tail_bytes: usize, head_bytes: usize, args: &Value, ctx: &ToolContext, how: Spawn) -> Result<(Run, Params, String), ToolError> {
    let Prep { command, cwd, env, timeout, requested, clamped, notices, isolate_shell, restricted_env } = prepare(args, ctx, how.composer_policy)?;

    // 원본 `executeBash`(`bash-executor.ts:524`): 셸 설정·스냅샷·minimizer를 정하고 지속 셸(세션 키)이나 일회용 셸을 얻는다.
    let config = shell_env::shell_config();
    // 제한 세션은 스냅샷·셸 접두를 쓰지 않는다(원본 `#isolateRestrictedShell`: 스냅샷 함수가 허용 실행 파일과 같은 이름을 가질 수 있다).
    let configured_prefix = if isolate_shell { None } else { config.prefix.as_deref() };
    let snapshot = if !isolate_shell && config.shell.contains("bash") { shell_env::get_or_create_snapshot(&config.shell, &config.env).await } else { None };
    let minimizer = MinimizerWire { enabled: Some(true), max_capture_bytes: Some(MINIMIZER_MAX_CAPTURE_BYTES), ..MinimizerWire::default() };
    // 원본 `execute`(`tools/bash.ts:1957`): 전경 호출은 작업 장부가 있으면 관리형 작업(`#startManagedBashJob`)으로 돌고 그 길은 늘 `oneShot: true`다 —
    // 호출마다 새 셸이라 `cd`·변수·함수는 호출 사이에 이어지지 않는다(원본 실측). 지속 셸(세션 키 `executeBash`)은 작업 장부가 없을 때만 쓰인다.
    // 세션 정체성(원본 `getSessionId`)을 대신하는 것은 세션별 산출물 폴더다; 그것도 없는 호출은 나눌 키가 없어 한 번 쓰고 닫는다.
    let session_identity = ctx.artifacts_dir.as_ref().map(|dir| dir.to_string_lossy().into_owned());
    let one_shot = how.one_shot || ctx.scope.is_some() || session_identity.is_none();
    let init = InitOptions { session_env: Some(config.env.clone()), snapshot_path: snapshot.clone(), minimizer: Some(minimizer.clone()) };
    let session_key = (!one_shot).then(|| build_session_key(&config.shell, configured_prefix, snapshot.as_deref(), &config.env, session_identity.as_deref().unwrap_or(""), &minimizer));
    let shell = match &session_key {
        Some(key) => shell_client::persistent_shell(key, init.clone()).await,
        None => ShellClient::start(init.clone()).await,
    }
    .map_err(ToolError::new)?;

    // 원본 `commandEnv`: `NON_INTERACTIVE_ENV` 위에 호출의 `env`. 작업 디렉터리는 원본 `resolveShellCwd`처럼 심볼릭 링크를 푼다.
    // 원본 `masterCommandEnvOverrides`: strict `gjc sdk spawn`이면 호출 env를 버리고 spawn 권한을 심고, 아니면 두 마스터 변수를 걸러낸다.
    let (master_env, master_unset) = master_env_overrides(ctx, args.get("command").and_then(Value::as_str).unwrap_or_default(), &command, &env);
    let mut run_env: std::collections::BTreeMap<String, String> = NON_INTERACTIVE_ENV.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
    run_env.extend(session_env(ctx));
    run_env.extend(master_env);
    run_env.extend(restricted_env);
    let shell_cwd = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
    let timeout_ms = (!how.unbounded).then(|| (timeout * 1000.0).round().clamp(1.0, f64::from(u32::MAX)) as u32);
    let wire = RunWire {
        command: match configured_prefix {
            Some(prefix) => format!("{prefix} {command}"),
            None => command.to_string(),
        },
        cwd: Some(shell_cwd.to_string_lossy().into_owned()),
        env: Some(run_env),
        unset_env: (!master_unset.is_empty()).then_some(master_unset),
        timeout_ms,
    };
    let handle = shell.run(wire.clone());
    let deadline_secs = if how.unbounded { 60.0 * 60.0 * 24.0 * 365.0 * 30.0 } else { timeout };

    let run = Run {
        handle,
        shell,
        session_key,
        init,
        wire,
        retried: false,
        sink: OutputSink::new(tail_bytes.max(1), MAX_COLUMNS, ctx.artifacts_dir.clone(), "bash").with_head_bytes(head_bytes).publish_at_end(),
        artifacts_dir: ctx.artifacts_dir.clone(),
        deadline: Box::pin(tokio::time::sleep(Duration::from_secs_f64(deadline_secs))),
        eof: false,
        result: None,
        last_update: None,
    };
    let params = Params { timeout, requested, clamped, notices, monitor: false };
    Ok((run, params, command.to_string()))
}

/// 원본 `buildSessionKey`(`bash-executor.ts:906`): 세션 키·셸·접두사·스냅샷·환경(이름순)·minimizer를 줄로 이은 것.
fn build_session_key(shell: &str, prefix: Option<&str>, snapshot: Option<&str>, env: &std::collections::BTreeMap<String, String>, agent_session_key: &str, minimizer: &MinimizerWire) -> String {
    let env_serialized = env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("\n");
    let minimizer_serialized = serde_json::to_string(minimizer).unwrap_or_default();
    [agent_session_key, shell, prefix.unwrap_or(""), snapshot.unwrap_or(""), env_serialized.as_str(), minimizer_serialized.as_str()].join("\n")
}

/// 원본 `#runDirectMasterSpawn` + `#buildCompletedResult` 갈래: strict `gjc sdk spawn`이고 마스터 권한·실행 콜이
/// 있으면 셸을 세우지 않고 프로세스 안에서 spawn을 돌린다. strict가 아니거나 마스터가 아니면 `None`으로 빠져
/// 평소 셸 경로로 간다(마스터가 아닌 세션의 strict 명령은 그대로 셸에서 돌린다 — 원본 1887-1888·1943).
async fn run_direct_master_spawn(args: &Value, ctx: &ToolContext) -> Result<Option<ToolResult>, ToolError> {
    let raw = args.get("command").and_then(Value::as_str).unwrap_or_default();
    let Some(tokens) = strict_sdk_spawn_tokens(raw) else { return Ok(None) };
    let master = ctx.scope.as_ref().and_then(|s| s.extension(MASTER_ENV_KEY)).and_then(|a| a.downcast::<MasterEnv>().ok());
    let Some(master) = master else { return Ok(None) };
    let direct = ctx.scope.as_ref().and_then(|s| s.extension(DIRECT_SPAWN_KEY)).and_then(|a| a.downcast::<DirectSpawn>().ok());
    let Some(direct) = direct else { return Ok(None) };
    let prep = prepare(args, ctx, true)?;
    // 정규화된 명령도 strict여야 한다(원본은 rawCommand·command 둘 다 검사해 한쪽이 셸 구문이면 권한 경로가 아니다).
    if strict_sdk_spawn_tokens(&prep.command).is_none() {
        return Ok(None);
    }
    let cwd = prep.cwd.clone();
    let timeout = prep.timeout;
    let cancel = ctx.cancel.clone();
    let work = tokio::task::spawn_blocking(move || (direct.0)(tokens, cwd, master));
    let outcome = tokio::select! {
        joined = work => joined.map_err(|e| ToolError::new(e.to_string()))?,
        _ = cancel.cancelled() => return Err(ToolError::new("Command aborted")),
        () = tokio::time::sleep(Duration::from_secs_f64(timeout)) => return Err(ToolError::new(format!("Command timed out after {} seconds", timeout.round() as u64))),
    };
    let out = outcome.map_err(ToolError::new)?;
    // 원본 `#buildCompletedResult`: 본문은 출력(없으면 "(no output)") + 빈 줄 뒤 알림, 세부는 timeoutSeconds(+requested).
    let formatted = if out.output.is_empty() { "(no output)".to_string() } else { out.output };
    let output_text = if prep.notices.is_empty() { formatted } else { format!("{formatted}\n\n{}", prep.notices.join("\n")) };
    // 원본 `#buildResultText`: 0이 아닌 종료 코드는 도구 오류다.
    if out.exit_code != 0 {
        return Err(ToolError::new(format!("{output_text}\n\nCommand exited with code {}", out.exit_code)));
    }
    let mut details = Map::new();
    details.insert("timeoutSeconds".into(), number_json(timeout));
    if prep.clamped {
        details.insert("requestedTimeoutSeconds".into(), number_json(prep.requested));
    }
    Ok(Some(ResultBuilder::new(details).text(output_text).retention("bash").done()))
}

async fn run_bash(tail_bytes: usize, head_bytes: usize, async_enabled: bool, args: Value, ctx: ToolContext) -> Result<ToolResult, ToolError> {
    // 원본 `BashTool.execute` 머리: `async` 허용 검사, 작업 관리자 유무, 도는 작업 수 상한(앞마당 명령도 관리형 작업이라 모두 센다).
    let async_requested = args.get("async").and_then(Value::as_bool).unwrap_or(false);
    if async_requested && !async_enabled {
        return Err(ToolError::new("Async bash execution is disabled. Enable async.enabled to use async mode."));
    }
    // 원본 `BashTool.execute`: read-only 제한 프로필은 PTY를 거절한다.
    if args.get("pty").and_then(Value::as_bool).unwrap_or(false)
        && ctx.scope.as_ref().is_some_and(|s| s.bash_restriction().profile.is_some_and(|p| p.is_read_only()))
    {
        return Err(ToolError::new("Read-only bash does not allow PTY mode."));
    }
    if async_requested && ctx.scope.is_none() {
        return Err(ToolError::new("Async job manager unavailable for this session."));
    }
    if let Some(scope) = &ctx.scope
        && !scope.jobs().has_capacity()
    {
        return Err(ToolError::new("Background job limit reached. Wait for running jobs to finish or cancel one."));
    }
    if async_requested && let Some(scope) = ctx.scope.clone() {
        return run_bash_async(tail_bytes, head_bytes, args, ctx, scope.jobs().clone()).await;
    }
    // 원본 `directMasterSpawn && masterCapability !== undefined && !asyncRequested` 갈래(`bash.ts:1888`, `#executeDirectMasterSpawn`):
    // 마스터 세션의 strict `gjc sdk spawn`은 셸·스냅숏·PTY 없이 프로세스 안에서 실행한다.
    if let Some(result) = run_direct_master_spawn(&args, &ctx).await? {
        return Ok(result);
    }
    // 원본 `canUseInteractiveBashPty`(`tools/bash-pty-selection.ts`): `pty` 인수이고 로컬 UI 오버레이 다리가 있을 때만 PTY로 돈다.
    let pty_bridge = ctx
        .scope
        .as_ref()
        .and_then(|scope| scope.extension(crate::pty::EXTENSION_KEY))
        .and_then(|a| a.downcast::<crate::pty::BashPtyBridge>().ok());
    if let Some(bridge) = pty_bridge.filter(|b| crate::pty::can_use_interactive_bash_pty(args.get("pty").and_then(Value::as_bool).unwrap_or(false), Some(b.as_ref()))) {
        return run_bash_pty(tail_bytes, head_bytes, args, ctx, bridge).await;
    }
    let (mut run, params, command) = spawn_run(tail_bytes, head_bytes, &args, &ctx, Spawn { composer_policy: true, one_shot: false, unbounded: false }).await?;
    let command = command.as_str();
    // 세션의 작업 장부에 올린다. 도는 동안 사용자 steer가 오면(시작한 지 2초 뒤) 명령을 뒤로 넘긴다.
    let job = ctx.scope.as_ref().map(|scope| scope.jobs().start(&job_label(command)));
    if let Some(job) = &job {
        let keep = job.clone();
        run.sink.set_raw_hook(Box::new(move |chunk| keep.append_output(chunk)));
    }
    let fold = job.as_ref().map(JobHandle::fold_requested);
    // `job` 도구의 `cancel`이 이 작업을 취소하면 명령도 멈춘다.
    let abort = job.as_ref().map(JobHandle::aborted).unwrap_or_default();
    let end = pump(&mut run, &ctx.cancel, &abort, ctx.on_update.as_ref(), fold.as_ref()).await?;
    if end == End::Folded
        && let Some(job) = job
    {
        return Ok(fold_to_background(run, params, job, command));
    }
    let result = conclude(run, end, params, ctx.on_update.as_ref()).await;
    if let Some(job) = &job {
        job.finish(result.is_ok(), &match &result {
            Ok(done) => done.joined_text(),
            Err(e) => e.0.clone(),
        });
    }
    result
}

/// 원본 `async: true` 갈래(`#startManagedBashJob` + `markStartedInBackground` + `#buildBackgroundStartResult`): 한 번 쓰는 셸로 명령을 띄워
/// 작업 장부에 뒤에서 시작한 작업으로 올리고, 바로 "뒤에서 시작했다"는 결과를 낸다. 끝나면 알림 몫이 쌓인다.
async fn run_bash_async(tail_bytes: usize, head_bytes: usize, args: Value, ctx: ToolContext, hub: Arc<gjc_core::jobs::JobHub>) -> Result<ToolResult, ToolError> {
    let (mut run, params, command) = spawn_run(tail_bytes, head_bytes, &args, &ctx, Spawn { composer_policy: true, one_shot: true, unbounded: false }).await?;
    let job = hub.start(&job_label(&command));
    let keep = job.clone();
    run.sink.set_raw_hook(Box::new(move |chunk| keep.append_output(chunk)));
    job.started_in_background();
    let result = folded_result_text("", &params, job.id(), &command, None);
    tokio::spawn(async move {
        let abort = job.aborted();
        let end = match pump(&mut run, &gjc_core::Cancel::new(), &abort, None, None).await {
            Ok(end) => end,
            Err(e) => {
                job.finish(false, &e.0);
                return;
            }
        };
        let result = conclude(run, end, params, None).await;
        let (ok, text) = match result {
            Ok(done) => (true, done.joined_text()),
            Err(e) => (false, e.0),
        };
        job.finish(ok, &text);
    });
    Ok(result)
}

// ─── PTY 모드(원본 `runInteractiveBashPty`·`tools/bash-interactive.ts`) ──────────

/// 원본 `runInteractiveBashPty`: 실행(세션·싱크)은 도구가 소유하고 오버레이는 관찰자다.
/// 명령이 끝나거나, 실행 취소·작업 취소로 죽거나, steer·접기 단추로 뒤로 넘겨질 때까지 출력을 받는다.
async fn run_bash_pty(tail_bytes: usize, head_bytes: usize, args: Value, ctx: ToolContext, bridge: Arc<crate::pty::BashPtyBridge>) -> Result<ToolResult, ToolError> {
    use crate::pty::{PtySession, PtyStartOptions, PtyView, normalize_capture_chunk};

    let prep = prepare(&args, &ctx, true)?;
    let params = Params { timeout: prep.timeout, requested: prep.requested, clamped: prep.clamped, notices: prep.notices.clone(), monitor: false };
    // 원본 `commandEnv`(`bash.ts:1529`): `NON_INTERACTIVE_ENV` 위에 호출의 `env`. PTY 자식은 프로세스 환경을
    // 이어받는다(원본의 프로젝트 갈고리 변수 벗기기 `ptyUnsetHookNames`·`ptyHomeOverride`는 이 재구현에 없다 — shell_env.rs 주석).
    let (master_env, master_unset) = master_env_overrides(&ctx, args.get("command").and_then(Value::as_str).unwrap_or_default(), &prep.command, &prep.env);
    let mut env: std::collections::BTreeMap<String, String> = NON_INTERACTIVE_ENV.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect();
    env.extend(session_env(&ctx));
    env.extend(master_env);
    let shell = shell_env::shell_config().shell.clone();
    let (cols, rows) = bridge.pty_seed_size();

    let session = PtySession::new();
    // 원본의 관찰자 자산: 실행 스레드가 원시 조각을 먹이는 화면(`@xterm/headless` 120x40, scrollback 10_000 ↔ `vt100`).
    let screen = Arc::new(std::sync::Mutex::new(vt100::Parser::new(40, 120, 10_000)));
    let end = Arc::new(std::sync::Mutex::new(None::<crate::pty::PtyRunResult>));
    let detached = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut sink = OutputSink::new(tail_bytes.max(1), MAX_COLUMNS, ctx.artifacts_dir.clone(), "bash").with_head_bytes(head_bytes).publish_at_end();

    let (chunk_tx, mut chunk_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let feed = screen.clone();
    let mut done = session
        .start(
            PtyStartOptions {
                command: prep.command.clone(),
                cwd: Some(prep.cwd.to_string_lossy().into_owned()),
                env,
                unset_env: master_unset,
                timeout: Some(Duration::from_secs_f64(prep.timeout)),
                cols,
                rows,
                shell,
            },
            move |chunk| {
                feed.lock().unwrap_or_else(std::sync::PoisonError::into_inner).process(chunk.as_bytes());
                let _ = chunk_tx.send(chunk.to_string());
            },
        )
        .map_err(ToolError::new)?;

    // 오버레이 요청(원본 `ui.custom`): 앱이 다음 pump에서 띄운다. 요청은 세션을 띄운 뒤에 둔다.
    bridge.post(PtyView { command: prep.command.clone(), session: session.clone(), screen, end: end.clone(), detached: detached.clone(), jobs: ctx.scope.as_ref().map(|s| s.jobs().clone()) });

    // 세션의 작업 장부에 올린다(원본의 관리형 PTY 작업: steer 접힘·`job` 취소가 명령에 닿는다).
    let job = ctx.scope.as_ref().map(|scope| scope.jobs().start(&job_label(&prep.command)));
    if let Some(job) = &job {
        let keep = job.clone();
        sink.set_raw_hook(Box::new(move |chunk| keep.append_output(chunk)));
    }
    let fold = job.as_ref().map(JobHandle::fold_requested);
    let abort = job.as_ref().map(JobHandle::aborted).unwrap_or_default();
    let never = gjc_core::Cancel::new();
    let fold = fold.as_ref().unwrap_or(&never);
    let mut cancel_seen = false;
    let mut abort_seen = false;
    enum Break {
        Done(crate::pty::PtyRunResult),
        Folded,
    }
    let brk = 'pump: {
        loop {
            let brk = tokio::select! {
                // 원본 `signal` → `processAbortController`: 실행 취소는 명령을 죽이고 취소 결과로 맺는다.
                _ = ctx.cancel.cancelled(), if !cancel_seen => {
                    cancel_seen = true;
                    let _ = session.kill();
                    continue;
                }
                // `job` 도구의 cancel(원본 `lifecycle.onCancel` → killPtyOnce).
                _ = abort.cancelled(), if !abort_seen => {
                    abort_seen = true;
                    let _ = session.kill();
                    continue;
                }
                _ = fold.cancelled() => Break::Folded,
                chunk = chunk_rx.recv() => match chunk {
                    Some(chunk) => {
                        sink.push(normalize_capture_chunk(&chunk).as_bytes());
                        continue;
                    }
                    None => continue,
                },
                res = &mut done => Break::Done(res.unwrap_or_default()),
            };
            break 'pump brk;
        }
    };
    match brk {
        Break::Folded => {
            let job = job.expect("접기 신호는 작업이 있을 때만 온다");
            Ok(fold_pty_to_background(session, done, chunk_rx, sink, end, detached, params, job, &prep.command))
        }
        Break::Done(result) => {
            // 채널에 남은 조각을 모두 받은 다음에 맺는다.
            while let Ok(chunk) = chunk_rx.try_recv() {
                sink.push(normalize_capture_chunk(&chunk).as_bytes());
            }
            *end.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
            let assembled = assemble_pty(&result, sink, &params, ctx.cancel.is_cancelled(), ctx.on_update.as_ref());
            if let Some(job) = &job {
                job.finish(assembled.is_ok(), &match &assembled {
                    Ok(r) => r.joined_text(),
                    Err(e) => e.0.clone(),
                });
            }
            assembled
        }
    }
}

/// PTY 명령을 뒤로 넘긴다(원본 `ptyFoldAdapter.detachObserver` + `#buildBackgroundStartResult`): 오버레이를 떼고
/// 입력 전달을 멈추지만 프로세스는 그대로 돌고, 끝나면 실제 결과가 작업 몫으로 쌓인다.
#[allow(clippy::too_many_arguments)]
fn fold_pty_to_background(
    session: crate::pty::PtySession,
    mut done: tokio::sync::oneshot::Receiver<crate::pty::PtyRunResult>,
    mut chunk_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    mut sink: OutputSink,
    end: Arc<std::sync::Mutex<Option<crate::pty::PtyRunResult>>>,
    detached: Arc<std::sync::atomic::AtomicBool>,
    params: Params,
    job: JobHandle,
    command: &str,
) -> ToolResult {
    // 원본 `detachObserver`: 입력 전달을 멈추고 오버레이를 떼는 표지(프로세스는 죽지 않는다).
    detached.store(true, std::sync::atomic::Ordering::SeqCst);
    let reason = job.requested_reason();
    job.folded(reason);
    let result = folded_result_text("", &params, job.id(), command, Some(reason));
    tokio::spawn(async move {
        let abort = job.aborted();
        let mut abort_seen = false;
        let result = loop {
            let brk = tokio::select! {
                _ = abort.cancelled(), if !abort_seen => {
                    abort_seen = true;
                    let _ = session.kill();
                    continue;
                }
                chunk = chunk_rx.recv() => match chunk {
                    Some(chunk) => {
                        sink.push(crate::pty::normalize_capture_chunk(&chunk).as_bytes());
                        continue;
                    }
                    None => continue,
                },
                res = &mut done => res.unwrap_or_default(),
            };
            break brk;
        };

        while let Ok(chunk) = chunk_rx.try_recv() {
            sink.push(crate::pty::normalize_capture_chunk(&chunk).as_bytes());
        }
        *end.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
        // 원본 `detachForegroundCancellation`: 접힌 실행은 전경 취소와 무관하게 제 시간 제한으로 끝까지 돈다.
        let assembled = assemble_pty(&result, sink, &params, false, None);
        let (ok, text) = match assembled {
            Ok(r) => (true, r.joined_text()),
            Err(e) => (false, e.0),
        };
        job.finish(ok, &text);
    });
    result
}

/// 끝난 PTY 실행의 결과(원본 `bash.ts:2949`의 interactive 결과 갈래: `result.cancelled`·`result.timedOut`·`#buildCompletedResult`).
/// PTY 싱크는 `sink.dump()`에 알림을 건네지 않는다(일반 경로의 `[Command cancelled]` 줄이 없다).
fn assemble_pty(result: &crate::pty::PtyRunResult, sink: OutputSink, params: &Params, signal_aborted: bool, on_update: Option<&gjc_core::ToolUpdate>) -> Result<ToolResult, ToolError> {
    let summary = sink.dump(None);
    let notice_suffix = if params.notices.is_empty() { String::new() } else { format!("\n\n{}", params.notices.join("\n")) };

    if result.cancelled {
        // 원본 `bash.ts:2949`: 출력(없으면 `Command aborted`) + 알림. 신호 취소면 원인은 `Command aborted`,
        // 아니면 글의 마지막 상태 문구(없으면 `Command cancelled`).
        let base = if summary.output.is_empty() { "Command aborted".to_string() } else { summary.output.clone() };
        let failure_text = format!("{base}{notice_suffix}");
        if signal_aborted {
            return Err(ToolError::new(failure_message(&summary, &failure_text, "Command aborted")));
        }
        let cause = cancelled_status_cause(&failure_text);
        return Err(ToolError::new(failure_message(&summary, &failure_text, &cause)));
    }
    if result.timed_out {
        // 원본 `bash.ts:2958`: 출력 + `Command timed out after N seconds`(+ 알림).
        let message = format!("Command timed out after {} seconds", fmt_num(params.timeout.round()));
        let base = if summary.output.is_empty() { message.clone() } else { format!("{}\n\n{message}", summary.output) };
        return Err(ToolError::new(failure_message(&summary, &format!("{base}{notice_suffix}"), &message)));
    }

    // 원본 `#buildCompletedResult`(관리형 실행 경로): 본문 + 산출물 참조·저장 실패 안내 + 알림.
    let short_artifact_in_body = !summary.truncated && summary.artifact_id.is_some();
    let formatted = if summary.output.is_empty() { "(no output)" } else { summary.output.as_str() };
    let base_body = append_artifact_details(formatted, &summary);
    let body = match artifact_writer_failure_notice(&summary) {
        Some(notice) if !base_body.contains(&notice) => format!("{base_body}{}{notice}", if base_body.ends_with('\n') { "" } else { "\n" }),
        _ => base_body,
    };
    let output_text = if params.notices.is_empty() { body } else { format!("{body}\n\n{}", params.notices.join("\n")) };

    // 원본 `failureStatusCause`·`nonZeroExitCause`(interactive 결과에는 signal이 없다).
    let cause = match result.exit_code {
        Some(0) => None,
        Some(code) => Some(format!("Command exited with code {code}")),
        None => Some("Command failed: missing exit status".to_string()),
    };
    let failure = cause.map(|cause| failure_message(&summary, &format!("{output_text}\n\n{cause}"), &cause));
    // 원본은 관리형 작업이 끝날 때 최종 글을 진행 결과로 한 번 더 알린다(멈춘 실행은 알리지 않는다).
    if let Some(cb) = on_update {
        let final_text = failure.clone().unwrap_or_else(|| output_text.clone());
        cb(ToolResult::text(final_text).with_details(json!({})));
    }
    if let Some(message) = failure {
        return Err(ToolError::new(message));
    }
    let mut details = Map::new();
    details.insert("timeoutSeconds".into(), number_json(params.timeout));
    if params.clamped {
        details.insert("requestedTimeoutSeconds".into(), number_json(params.requested));
    }
    Ok(ResultBuilder::new(details).text(output_text).retention("bash").truncation_from_summary(&summary, short_artifact_in_body).done())
}

/// 실행 중인 명령 하나의 상태.
struct Run {
    handle: RunHandle,
    shell: ShellClient,
    /// 지속 셸이면 그 등록 키. 일회용 셸이면 `None`.
    session_key: Option<String>,
    init: InitOptions,
    wire: RunWire,
    /// 셸이 요청을 받기 전에 죽어 새 지속 셸로 한 번 다시 보냈는가(원본 `executeBash`의 재시도).
    retried: bool,
    sink: OutputSink,
    artifacts_dir: Option<std::path::PathBuf>,
    deadline: std::pin::Pin<Box<tokio::time::Sleep>>,
    /// 출력 조각이 더 오지 않는다.
    eof: bool,
    result: Option<ResultWire>,
    last_update: Option<Instant>,
}

impl Run {
    /// 이 셸을 다시 쓰지 않는다: 등록부에서 빼고 사슬을 닫는다.
    fn retire(&self) {
        if let Some(key) = &self.session_key {
            shell_client::forget_shell(key, &self.shell);
        }
        let shell = self.shell.clone();
        tokio::spawn(async move { shell.close().await });
    }

    fn feed(&mut self, chunk: &str, on_update: Option<&gjc_core::ToolUpdate>) {
        self.sink.push(chunk.as_bytes());
        if let Some(cb) = on_update
            && self.last_update.is_none_or(|t| t.elapsed() >= UPDATE_THROTTLE)
        {
            self.last_update = Some(Instant::now());
            // 원본 `streamTailUpdates`는 진행 결과에 빈 `details`를 싣는다.
            cb(ToolResult::text(self.sink.preview().to_string()).with_details(json!({})));
        }
    }
}

/// 결과를 만들 때 쓰는 입력값.
struct Params {
    timeout: f64,
    requested: f64,
    clamped: bool,
    notices: Vec<String>,
    /// `monitor` 도구의 실행(원본 `startMonitorJob`): 취소는 관리형 중단 문구(`Command aborted`)가 아니라 `#buildResultText`의 문구를 쓴다.
    monitor: bool,
}

/// 명령이 끝나거나 멈추거나 뒤로 넘겨질 때까지 출력을 받는다. `fold`가 풀리면 `End::Folded`로 돌아오고 명령은 그대로 돈다.
async fn pump(run: &mut Run, cancel: &gjc_core::Cancel, abort: &gjc_core::Cancel, on_update: Option<&gjc_core::ToolUpdate>, fold: Option<&gjc_core::Cancel>) -> Result<End, ToolError> {
    let never = gjc_core::Cancel::new();
    let fold = fold.unwrap_or(&never);
    loop {
        let finished = tokio::select! {
            _ = cancel.cancelled() => return Ok(End::Cancelled),
            _ = abort.cancelled() => return Ok(End::Cancelled),
            _ = run.deadline.as_mut() => return Ok(End::TimedOut),
            _ = fold.cancelled() => return Ok(End::Folded),
            chunk = run.handle.chunks.recv(), if !run.eof => {
                match chunk {
                    Some(chunk) => run.feed(&chunk, on_update),
                    None => run.eof = true,
                }
                None
            }
            result = &mut run.handle.result, if run.result.is_none() => Some(result),
        };
        let Some(result) = finished else { continue };
        // 결과는 조각보다 뒤에 오므로 채널에 남은 조각을 모두 받은 다음에 맺는다.
        while let Ok(chunk) = run.handle.chunks.try_recv() {
            run.feed(&chunk, on_update);
        }
        run.eof = true;
        match result {
            Ok(Ok(done)) => {
                let end = if done.timed_out {
                    End::TimedOut
                } else if done.cancelled {
                    End::Cancelled
                } else {
                    End::Exited
                };
                run.result = Some(done);
                return Ok(end);
            }
            Ok(Err(message)) => {
                // 원본 `executeBash`: 지속 셸이 실행 요청을 받기 전에 죽었으면 새 지속 셸로 한 번 다시 보낸다.
                let undelivered = !run.handle.dispatched.load(std::sync::atomic::Ordering::SeqCst);
                if !run.retried && undelivered && run.session_key.is_some() && run.shell.is_terminal() {
                    run.retried = true;
                    if let Some(key) = run.session_key.clone()
                        && let Ok(shell) = shell_client::persistent_shell(&key, run.init.clone()).await
                    {
                        run.handle = shell.run(run.wire.clone());
                        run.shell = shell;
                        run.eof = false;
                        continue;
                    }
                }
                run.retire();
                return Err(ToolError::new(message));
            }
            Err(_) => {
                run.retire();
                return Err(ToolError::new("Isolated shell worker dropped the run."));
            }
        }
    }
}

/// 명령을 뒤로 넘긴다(원본 `#buildBackgroundStartResult`의 steer 접힘): 도구는 바로 "뒤에서 시작했다"는 결과를 내고, 명령은 제 취소 신호로
/// 끝까지 돈다. 끝나면 장부에 적고 알림 몫을 쌓는다.
fn fold_to_background(mut run: Run, params: Params, job: JobHandle, command: &str) -> ToolResult {
    let result = folded_result_text(run.sink.preview(), &params, job.id(), command, Some(job.requested_reason()));
    let reason = job.requested_reason();
    job.folded(reason);
    tokio::spawn(async move {
        let abort = job.aborted();
        let end = match pump(&mut run, &gjc_core::Cancel::new(), &abort, None, None).await {
            Ok(end) => end,
            Err(e) => {
                job.finish(false, &e.0);
                return;
            }
        };
        let result = conclude(run, end, params, None).await;
        let (ok, text) = match result {
            Ok(done) => (true, done.joined_text()),
            Err(e) => (false, e.0),
        };
        job.finish(ok, &text);
    });
    result
}

/// 뒤로 넘긴 실행의 배경 시작 결과(원본 `#buildBackgroundStartResult`): 미리보기·알림·시작 줄·안내와 details.
/// `preview`는 남은 출력 미리보기다(PTY 갈래는 원본처럼 비워 둔다).
/// `reason`이 없으면 처음부터 뒤에서 시작한 `async` 실행이다(접힘 줄·`foldReason` 없음).
fn folded_result_text(preview: &str, params: &Params, id: &str, command: &str, reason: Option<&str>) -> ToolResult {
    let mut lines: Vec<String> = Vec::new();
    let preview = preview.trim_end();
    if !preview.is_empty() {
        lines.push(preview.to_string());
        lines.push(String::new());
    }
    if !params.notices.is_empty() {
        lines.extend(params.notices.iter().cloned());
        lines.push(String::new());
    }
    lines.push(format!("Background job {id} started: {}", job_label(command)));
    if reason == Some("steer") {
        lines.push(format!("Folded into background job {id} because a user steer arrived; the command keeps running with its original timeout and its result will wake a later turn."));
    }
    lines.push("Result will be delivered automatically when complete.".to_string());
    lines.push("You can use `job` to poll until complete, but prefer to continue with another task in the meanwhile if it's not blocking.".to_string());
    let mut details = Map::new();
    details.insert("timeoutSeconds".into(), number_json(params.timeout));
    if params.clamped {
        details.insert("requestedTimeoutSeconds".into(), number_json(params.requested));
    }
    details.insert("async".into(), json!({"state": "running", "jobId": id, "type": "bash"}));
    if let Some(reason) = reason {
        details.insert("foldReason".into(), json!(reason));
    }
    ResultBuilder::new(details).text(lines.join("\n")).retention("bash").done()
}

/// 작업 이름표(원본 `#startManagedBashJob`의 `label`): 120자를 넘으면 117자에 `...`을 붙인다(JS 문자열 길이 기준).
fn job_label(command: &str) -> String {
    let units: Vec<u16> = command.encode_utf16().collect();
    if units.len() <= 120 {
        return command.to_string();
    }
    format!("{}...", String::from_utf16_lossy(&units[..117]))
}

/// 원본 `BashArtifactSaveResult`(minimizer 원본 저장): 저장했다·만들 수 없다·실패했다.
enum MinimizedSave {
    /// `reference`: 산출물 참조, 일부만 담았을 때는 빠진 바이트가 붙은 안내.
    Saved { reference: String },
    Unavailable,
    Failed(String),
}

/// 원본 `saveBashOriginalArtifact` + `summarizeOriginalArtifactSave`: 원본 출력을 `bash-original` 산출물로 저장한다.
/// 10 MiB를 넘으면 앞부분만 남고 빠진 바이트 수가 참조에 붙는다.
fn save_minimized_original(dir: Option<&std::path::Path>, original: &str) -> MinimizedSave {
    let Some(dir) = dir else { return MinimizedSave::Unavailable };
    match crate::artifact::save(dir, original, "bash-original") {
        Ok(id) => {
            if original.len() <= crate::artifact::ARTIFACT_MAX_BYTES {
                MinimizedSave::Saved { reference: format!("artifact://{id}") }
            } else {
                let retained = crate::trunc::truncate_head_bytes_raw(original.as_bytes(), crate::artifact::ARTIFACT_MAX_BYTES).1;
                MinimizedSave::Saved { reference: format_artifact_reference(&id, Some(original.len() - retained)) }
            }
        }
        Err(e) => {
            // 원본 `boundArtifactSaveDiagnostic`: 공백을 한 칸으로 줄이고 512바이트 안.
            let message = e.to_string().split_whitespace().collect::<Vec<_>>().join(" ");
            let message = if message.is_empty() { "unknown storage error".to_string() } else { message };
            MinimizedSave::Failed(crate::trunc::truncate_head_bytes_raw(message.as_bytes(), 512).0)
        }
    }
}

/// 원본 `minimizedSaveNotice`(`bash-executor.ts:314`).
fn minimized_save_notice(saved: &MinimizedSave, summary: &OutputSummary) -> Option<String> {
    match saved {
        MinimizedSave::Failed(diagnostic) => Some(format!("Bash output artifact save failed: {diagnostic}")),
        MinimizedSave::Unavailable => {
            let complete_raw = summary.artifact_id.is_some() && summary.artifact_truncated_bytes.unwrap_or(0) == 0 && summary.artifact_failure_diagnostic.is_none();
            (!complete_raw).then(|| "Bash output artifact unavailable: full original output could not be stored because artifact storage is unavailable.".to_string())
        }
        MinimizedSave::Saved { .. } => None,
    }
}

/// 끝난 명령의 결과를 만든다: 남은 출력을 비우고 종료 사유에 맞는 결과나 오류로 바꾼다.
async fn conclude(run: Run, end: End, params: Params, on_update: Option<&gjc_core::ToolUpdate>) -> Result<ToolResult, ToolError> {
    let mut run = run;
    let Params { timeout, requested, clamped, notices, monitor } = params;
    // 원본 `executeBash`: 시간 초과·취소면 셸에 abort를 보내고 250ms 안에 끝나길 기다린 뒤 그 셸을 다시 쓰지 않는다. 이후 출력은 버린다.
    if matches!(end, End::TimedOut | End::Cancelled) {
        run.handle.cancel(CANCEL_CLEANUP_WAIT).await;
        let settled = run.result.is_some() || tokio::time::timeout(CANCEL_CLEANUP_WAIT, &mut run.handle.result).await.is_ok();
        if let Some(key) = &run.session_key {
            shell_client::forget_shell(key, &run.shell);
        }
        if settled {
            let shell = run.shell.clone();
            tokio::spawn(async move { shell.close().await });
        } else {
            // 멈춘 사슬은 프로토콜 응답이 없으니 닫아서 감독자가 그룹을 확실히 죽이게 한다.
            run.shell.close().await;
        }
    } else if let Some(done) = &run.result {
        // 셸 스스로 시간 초과·취소를 알렸거나 신호로 끝났으면 그 셸은 물러난다.
        if done.timed_out || done.cancelled || done.signal.is_some() {
            run.retire();
        }
    }
    // 일회용 셸은 늘 닫는다. 원본(`bash-executor.ts:904`)은 닫기를 250ms까지 기다린 뒤 결과를 돌려준다.
    // gjcn은 기다리지 않는다(MVP D): 사슬의 정리(감독자 재수확·감시자 정리)는 결과와 상관없이 끝까지 돌고,
    // gjcn이 먼저 끝나도 감시자가 표준 입력 EOF로 남은 프로세스를 거둔다. 이 대기는 도구 호출마다 약 250ms였다.
    if run.session_key.is_none() {
        let shell = run.shell.clone();
        tokio::spawn(async move { shell.close().await });
    }
    let exit_code = run.result.as_ref().and_then(|r| r.exit_code);
    let signal = run.result.as_ref().and_then(|r| r.signal.clone());
    let minimized = if end == End::Exited { run.result.as_ref().and_then(|r| r.minimized.clone()) } else { None };
    let mut sink = run.sink;

    // 원본 `executeBash`: minimizer가 출력을 고쳤으면 싱크의 글을 고친 글로 바꾸고, 원본 출력을 산출물로 저장해 꼬리에 안내를 붙인다.
    let mut minimized_save: Option<MinimizedSave> = None;
    if let Some(m) = minimized.as_ref().filter(|m| m.text != m.original_text) {
        sink.replace(&m.text);
        let saved = save_minimized_original(run.artifacts_dir.as_deref(), &m.original_text);
        if let MinimizedSave::Saved { reference } = &saved {
            let sep = if m.text.ends_with('\n') { "" } else { "\n" };
            sink.push(format!("{sep}[raw output: {reference}]\n").as_bytes());
        }
        minimized_save = Some(saved);
    }

    // 원본 `sink.dump(notice)`: 시간 초과·취소 때 출력 앞에 `[<알림>]` 줄을 붙인다(`bash-executor.ts:731,807,822`).
    let timeout_whole = fmt_num(timeout.round());
    let summary = match end {
        End::TimedOut => sink.dump(Some(&format!("Command timed out after {timeout_whole} seconds"))),
        End::Cancelled => sink.dump(Some("Command cancelled")),
        End::Exited | End::Folded => sink.dump(None),
    };
    let mut summary = summary;
    if let Some(saved) = &minimized_save
        && let Some(notice) = minimized_save_notice(saved, &summary)
    {
        // 원본 `appendModelNotice`.
        let separator = if !summary.output.is_empty() && !summary.output.ends_with('\n') { "\n" } else { "" };
        summary.output = format!("{}{separator}{notice}\n", summary.output);
    }

    // 원본 `#buildCompletedResult`(관리형 실행은 `artifactReferenceInBody: true`).
    let short_artifact_in_body = !summary.truncated && summary.artifact_id.is_some();
    let formatted = if summary.output.is_empty() { "(no output)" } else { summary.output.as_str() };
    let base_body = append_artifact_details(formatted, &summary);
    let body = match artifact_writer_failure_notice(&summary) {
        Some(notice) if !base_body.contains(&notice) => format!("{base_body}{}{notice}", if base_body.ends_with('\n') { "" } else { "\n" }),
        _ => base_body,
    };
    let output_text = if notices.is_empty() { body } else { format!("{body}\n\n{}", notices.join("\n")) };

    // 원본 `#buildResultText`: 취소·시간 초과·0이 아닌 종료 코드는 도구 오류다.
    let failure: Option<String> = match end {
        // 원본 `formatManagedAbortFailure`(`tools/bash.ts:683`): 알림 줄을 지운 출력에 `Command aborted`를 원인으로 붙인다.
        End::Cancelled if !monitor => {
            let output = summary.output.replace("[Command cancelled]\n", "").replace("[Command cancelled]", "");
            let output = output.replace("[Command aborted]\n", "").replace("[Command aborted]", "");
            Some(failure_message(&summary, if output.is_empty() { "Command aborted" } else { output.as_str() }, "Command aborted"))
        }
        End::TimedOut | End::Cancelled => {
            let trimmed = output_text.trim();
            let rendered = if !trimmed.is_empty() && trimmed != "(no output)" { output_text.as_str() } else { summary.output.as_str() };
            let rendered = if rendered.is_empty() { "Command aborted" } else { rendered };
            Some(failure_message(&summary, rendered, &cancelled_status_cause(rendered)))
        }
        End::Exited | End::Folded => {
            let cause = match (exit_code, signal.as_deref()) {
                (Some(0), None) => None,
                (Some(code), Some(sig)) => Some(format!("Command terminated by {sig} (exit code {code})")),
                (Some(code), None) => Some(format!("Command exited with code {code}")),
                (None, _) => Some("Command failed: missing exit status".to_string()),
            };
            cause.map(|cause| failure_message(&summary, &format!("{output_text}\n\n{cause}"), &cause))
        }
    };
    // 원본은 bash를 관리형 작업으로 돌리고, 작업이 끝나면 최종 글을 진행 결과로 한 번 더 알린다(`#startManagedBashJob`의
    // `reportProgress(finalText)`, 전경 실행이라 `details`는 빈 객체). 멈춘 실행은 에이전트 루프가 결과를 정하므로 알리지 않는다.
    if end != End::Cancelled
        && let Some(cb) = on_update
    {
        let final_text = failure.as_deref().unwrap_or(output_text.as_str());
        cb(ToolResult::text(final_text.to_string()).with_details(json!({})));
    }
    if let Some(message) = failure {
        return Err(ToolError::new(message));
    }

    let mut details = Map::new();
    details.insert("timeoutSeconds".into(), number_json(timeout));
    if clamped {
        details.insert("requestedTimeoutSeconds".into(), number_json(requested));
    }
    Ok(ResultBuilder::new(details).text(output_text).retention("bash").truncation_from_summary(&summary, short_artifact_in_body).done())
}

/// `monitor` 도구가 명령에 거는 갈고리(원본 `startMonitorJob`의 `opts`).
/// 모니터 한 줄 갈고리(줄, 작업 ID).
pub(crate) type LineHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub(crate) struct MonitorSpec {
    pub label: String,
    /// 명시한 시간 제한(초). 없으면 세션이 끝날 때까지 돈다.
    pub timeout: Option<f64>,
    pub lifecycle: gjc_core::jobs::Lifecycle,
    /// 줄을 받아도 되는가(원본 `shouldAcceptRawLine`).
    pub accept: Arc<dyn Fn() -> bool + Send + Sync>,
    /// 한 줄(개행 제외)과 작업 ID(원본 `onRawLine`).
    pub on_line: LineHook,
    /// 원본 `shouldAcknowledgeCompletion` (#7993): 정상 종료 시 완료 배달을 미리 확인해 중복 async-result를 막는다.
    pub should_acknowledge_completion: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// 원본 `startMonitorJob`: 명령을 작업 장부의 monitor 작업으로 돌린다. 돌려주는 값은 작업 ID다.
pub(crate) async fn start_monitor(tail_bytes: usize, head_bytes: usize, args: Value, ctx: &ToolContext, spec: MonitorSpec) -> Result<String, ToolError> {
    let Some(scope) = ctx.scope.as_ref() else {
        return Err(ToolError::new("Async job manager unavailable for this session."));
    };
    let hub = scope.jobs().clone();
    if !hub.has_capacity() {
        return Err(ToolError::new("Background job limit reached. Wait for running jobs to finish or cancel one."));
    }
    let (mut run, mut params, _command) = spawn_run(tail_bytes, head_bytes, &args, ctx, Spawn { composer_policy: false, one_shot: true, unbounded: spec.timeout.is_none() }).await?;
    params.monitor = true;
    let job = hub.start_monitor(&spec.label, spec.lifecycle.clone()).map_err(ToolError::new)?;
    let id = job.id().to_string();
    // 걸러낸 조각을 개행으로 나눠 한 줄씩 넘긴다(원본 `dispatchLines`·`flushTrailingLine`).
    let buffer = Arc::new(std::sync::Mutex::new(String::new()));
    {
        let (keep, buffer, spec, id) = (job.clone(), buffer.clone(), (spec.accept.clone(), spec.on_line.clone()), id.clone());
        run.sink.set_raw_hook(Box::new(move |chunk| {
            keep.append_output(chunk);
            if !(spec.0)() {
                return;
            }
            let mut lines = Vec::new();
            {
                let mut buf = buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                buf.push_str(chunk);
                while let Some(at) = buf.find('\n') {
                    lines.push(buf[..at].to_string());
                    buf.drain(..=at);
                }
            }
            for line in lines {
                if !(spec.0)() {
                    return;
                }
                (spec.1)(&line, &id);
            }
        }));
    }
    let (accept, on_line, should_ack, run_id) = (spec.accept, spec.on_line, spec.should_acknowledge_completion, id.clone());
    tokio::spawn(async move {
        let abort = job.aborted();
        let end = match pump(&mut run, &gjc_core::Cancel::new(), &abort, None, None).await {
            Ok(end) => end,
            Err(e) => {
                job.finish(false, &e.0);
                return;
            }
        };
        let result = conclude(run, end, params, None).await;
        let rest = std::mem::take(&mut *buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        if !rest.is_empty() && accept() {
            on_line(&rest, &run_id);
        }
        let (ok, text) = match result {
            Ok(done) => (true, done.joined_text()),
            Err(e) => (false, e.0),
        };
        if ok && should_ack.as_ref().is_some_and(|f| f()) {
            job.hub().acknowledge(std::slice::from_ref(&run_id));
        }
        job.finish(ok, &text);
    });
    Ok(id)
}

impl AgentTool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        let mut schema = json!({"type": "object", "properties": {"_i": {"type": "string"}, "command": {"type": "string", "description": "command to execute"}, "env": {"description": "extra env vars", "type": "object", "propertyNames": {"type": "string", "pattern": "^[A-Za-z_][A-Za-z0-9_]*$"}, "additionalProperties": {"type": "string"}}, "timeout": {"default": 300, "description": "timeout in seconds, NOT milliseconds (30 = 30s)", "type": "number"}, "cwd": {"type": "string", "description": "working directory"}, "pty": {"type": "boolean", "description": "run in pty mode"}, "activity": {"description": "declare browser activity for the aside browser backend: repl or exec", "type": "object", "properties": {"kind": {"type": "string", "const": "browser"}, "provider": {"type": "string", "const": "aside"}, "mode": {"type": "string", "enum": ["repl", "exec"]}}, "required": ["kind", "provider", "mode"], "additionalProperties": false}}, "required": ["command"], "additionalProperties": false});
        // 원본 `bashSchemaWithAsync`: `async.enabled`면 `activity` 뒤에 `async`가 붙는다.
        if self.async_enabled
            && let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut)
        {
            props.insert("async".into(), json!({"type": "boolean", "description": "run in background"}));
        }
        schema
    }

    fn concurrency(&self) -> Concurrency {
        Concurrency::Exclusive
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(run_bash(self.tail_bytes, self.head_bytes, self.async_enabled, args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use crate::meta::{SpillConfig, finish_result};
    use std::path::Path;

    /// 도구를 돌리고 결과 마무리(절단 안내 붙이기)까지 건다. 모델이 받는 결과가 이것이다.
    async fn run_in(ctx: ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        run_tool_in(BashTool::default(), ctx, args).await
    }

    async fn run(dir: &Path, args: Value) -> Result<ToolResult, ToolError> {
        run_in(ToolContext::new(dir), args).await
    }

    fn proc_state(pid: u32) -> Option<char> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) S ...` — comm에 공백·괄호가 있을 수 있으므로 마지막 `)` 뒤를 본다.
        stat.rsplit_once(')')?.1.trim_start().chars().next()
    }

    #[tokio::test]
    async fn merges_stdout_and_stderr_in_order() {
        let d = tempfile::tempdir().unwrap();
        let r = run(d.path(), json!({"command": "echo out1; echo err1 >&2; echo out2"})).await.unwrap();
        assert_eq!(r.joined_text(), "out1\nerr1\nout2\n");
    }

    #[tokio::test]
    async fn empty_output_placeholder() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(run(d.path(), json!({"command": "true"})).await.unwrap().joined_text(), "(no output)");
    }

    #[tokio::test]
    async fn nonzero_exit_is_error_with_output_and_code() {
        let d = tempfile::tempdir().unwrap();
        // 원본 실측: 출력이 개행으로 끝나면 본문의 개행 뒤에 빈 줄 둘이 남는다(stderr는 stdout과 합쳐진다).
        let e = run(d.path(), json!({"command": "printf 'a\\nb\\n'; echo err >&2; exit 3"})).await.unwrap_err();
        assert_eq!(e.0, "a\nb\nerr\n\n\nCommand exited with code 3");
        // 개행으로 끝나지 않는 출력은 빈 줄 하나.
        let e = run(d.path(), json!({"command": "printf hi; exit 3"})).await.unwrap_err();
        assert_eq!(e.0, "hi\n\nCommand exited with code 3");
        // 출력이 없으면 `(no output)` 자리표시자가 본문이다(원본 `#buildCompletedResult`의 `#formatResultOutput`).
        let e = run(d.path(), json!({"command": "exit 3"})).await.unwrap_err();
        assert_eq!(e.0, "(no output)\n\nCommand exited with code 3");
    }

    #[tokio::test]
    async fn killed_by_signal_reports_signal() {
        let d = tempfile::tempdir().unwrap();
        let e = run(d.path(), json!({"command": "kill -KILL $$"})).await.unwrap_err();
        assert_eq!(e.0, "(no output)\n\nCommand terminated by SIGKILL (exit code 137)");
    }

    #[tokio::test]
    async fn cwd_env_and_cd_promotion() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("sub")).unwrap();
        let canon = std::fs::canonicalize(d.path().join("sub")).unwrap();
        let r = run(d.path(), json!({"command": "pwd; echo $FOO", "cwd": "sub", "env": {"FOO": "bar baz"}})).await.unwrap();
        assert_eq!(r.joined_text(), format!("{}\nbar baz\n", canon.display()));
        let r = run(d.path(), json!({"command": "cd sub && pwd"})).await.unwrap();
        assert_eq!(r.joined_text(), format!("{}\n", canon.display()));
    }

    #[tokio::test]
    async fn invalid_env_name_and_missing_cwd() {
        let d = tempfile::tempdir().unwrap();
        let e = run(d.path(), json!({"command": "true", "env": {"1BAD": "x"}})).await.unwrap_err();
        assert_eq!(e.0, "Invalid bash env name: 1BAD");
        let e = run(d.path(), json!({"command": "true", "cwd": "missing"})).await.unwrap_err();
        assert!(e.0.starts_with("Working directory does not exist: "), "{e}");
        assert!(e.0.ends_with("the command was not run."), "{e}");
    }

    #[tokio::test]
    async fn timeout_kills_whole_process_group() {
        let d = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let e = run(d.path(), json!({"command": "sh -c 'echo $$; exec sleep 30' & wait", "timeout": 1})).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10), "타임아웃 후 즉시 정리되어야 한다");
        assert!(e.0.ends_with("Command timed out after 1 seconds"), "{e}");
        assert!(e.0.starts_with("[Command timed out after 1 seconds]\n"), "시간 초과 알림 줄이 출력 앞에 붙어야 한다: {e}");
        let pid: u32 = e.0.lines().nth(1).unwrap().trim().parse().expect("둘째 줄은 sleep의 pid(brush의 `$!`는 비어 있어 자식이 제 pid를 낸다)");
        // 프로세스가 사라졌거나(수거됨) 이미 죽은 좀비(Z)여야 한다. 실행 중이면 안 된다.
        let mut state = proc_state(pid);
        for _ in 0..50 {
            if matches!(state, None | Some('Z')) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            state = proc_state(pid);
        }
        assert!(matches!(state, None | Some('Z')), "sleep 자식이 아직 살아 있다: {state:?}");
    }

    #[tokio::test]
    async fn cancellation_stops_command_and_children() {
        let d = tempfile::tempdir().unwrap();
        let ctx = ToolContext::new(d.path());
        let cancel = ctx.cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            cancel.cancel();
        });
        let started = Instant::now();
        let e = BashTool::default().execute("t", json!({"command": "sh -c 'echo $$; exec sleep 30' & wait"}), ctx).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(e.0.ends_with("\n\n\nCommand aborted"), "{e}");
        assert!(!e.0.contains("[Command cancelled]"), "취소 알림 줄은 지워야 한다: {e}");
        let pid: u32 = e.0.lines().next().unwrap().trim().parse().unwrap();
        let mut state = proc_state(pid);
        for _ in 0..50 {
            if matches!(state, None | Some('Z')) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            state = proc_state(pid);
        }
        assert!(matches!(state, None | Some('Z')), "{state:?}");
    }

    #[tokio::test]
    async fn timeout_is_clamped_with_notice() {
        let d = tempfile::tempdir().unwrap();
        let r = run(d.path(), json!({"command": "echo ok", "timeout": 0.2})).await.unwrap();
        // 원본 `#buildCompletedResult`: 본문, 빈 줄, 안내를 `\n`으로 잇는다(대괄호 없음).
        assert_eq!(r.joined_text(), "ok\n\n\nTimeout clamped to 1s (requested 0.2s; allowed range 1-3600s).");
        assert_eq!(r.details.unwrap(), json!({"timeoutSeconds": 1, "requestedTimeoutSeconds": 0.2, "meta": {"retention": "bash"}}));
    }

    #[tokio::test]
    async fn large_output_keeps_tail_and_spills_to_artifact() {
        // 원본 실측(`parity/out/tool-details/orig`의 `seq 1 5000`)과 같은 모양: 꼬리 1024바이트, 본문 끝의 산출물 참조, 절단 안내.
        let d = tempfile::tempdir().unwrap();
        let art = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(d.path());
        ctx.artifacts_dir = Some(art.path().to_path_buf());
        let r = run_in(ctx, json!({"command": "seq 1 5000"})).await.unwrap();
        let text = r.joined_text();
        assert!(text.starts_with("796\n4797\n4798\n"), "{text}");
        assert!(text.ends_with("4999\n5000\nRead artifact://0 for full output\n\n[Showing lines 4796-5001 of 5001 (1.0KB limit). Read artifact://0 for full output]"), "{text}");
        assert_eq!(
            r.details.unwrap(),
            json!({"timeoutSeconds": 300, "meta": {"retention": "bash", "truncation": {"direction": "tail", "truncatedBy": "bytes", "totalLines": 5001, "totalBytes": 23893, "outputLines": 206, "outputBytes": 1024, "shownRange": {"start": 4796, "end": 5001}, "artifactId": "0"}}})
        );
        let full = std::fs::read_to_string(art.path().join("0.bash.log")).unwrap();
        assert!(full.starts_with("1\n2\n3\n") && full.ends_with("4999\n5000\n"), "전체 출력이 산출물에 있어야 한다");
        assert_eq!(full.lines().count(), 5000);
    }

    #[tokio::test]
    async fn long_line_is_cut_at_column_cap() {
        // 원본 실측(`head -c 40000 /dev/zero | tr '\0' q`): 765바이트 + `…`, 안내의 한도는 남긴 바이트(768B).
        let d = tempfile::tempdir().unwrap();
        let art = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(d.path());
        ctx.artifacts_dir = Some(art.path().to_path_buf());
        let r = run_in(ctx, json!({"command": "head -c 40000 /dev/zero | tr '\\0' 'q'"})).await.unwrap();
        assert_eq!(r.joined_text(), format!("{}…\nRead artifact://0 for full output\n\n[Showing lines 1-1 of 1 (768B limit). Read artifact://0 for full output]", "q".repeat(765)));
        assert_eq!(std::fs::metadata(art.path().join("0.bash.log")).unwrap().len(), 40000);
    }

    #[tokio::test]
    async fn failed_command_with_large_output_points_at_artifact_once() {
        let d = tempfile::tempdir().unwrap();
        let art = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(d.path());
        ctx.artifacts_dir = Some(art.path().to_path_buf());
        let e = run_in(ctx, json!({"command": "seq 1 5000; exit 2"})).await.unwrap_err();
        assert!(e.0.ends_with("4999\n5000\nRead artifact://0 for full output\n\nCommand exited with code 2"), "{e}");
        assert_eq!(e.0.matches("artifact://0").count(), 1, "{e}");
    }

    #[tokio::test]
    async fn large_output_without_artifacts_dir_is_still_bounded() {
        let d = tempfile::tempdir().unwrap();
        let r = run(d.path(), json!({"command": "seq 1 200000"})).await.unwrap();
        let text = r.joined_text();
        assert!(text.contains("\n200000\n"), "{text}");
        assert!(text.len() < 1500);
        assert!(!text.contains("artifact://"), "{text}");
        assert!(text.ends_with("[Showing lines 199854-200001 of 200001 (1.0KB limit)]"), "{text}");
    }

    #[tokio::test]
    async fn streams_partial_output_through_on_update() {
        let d = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&seen);
        let mut ctx = ToolContext::new(d.path());
        ctx.on_update = Some(Arc::new(move |r: ToolResult| {
            sink.lock().unwrap().push(r.joined_text());
        }));
        let r = BashTool::default().execute("t", json!({"command": "echo first; sleep 0.3; echo second"}), ctx).await.unwrap();
        assert_eq!(r.joined_text(), "first\nsecond\n");
        let seen = seen.lock().unwrap();
        assert!(seen.iter().any(|s| s == "first\n"), "{seen:?}");
        assert_eq!(seen.last().map(String::as_str), Some("first\nsecond\n"), "마지막 진행 결과는 최종 글이어야 합니다: {seen:?}");
    }

    #[tokio::test]
    async fn 끝난_명령은_최종_글을_진행_결과로_한_번_더_알리고_멈춘_명령은_알리지_않는다() {
        let d = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let ctx_with = |seen: &Arc<Mutex<Vec<(String, Value)>>>| {
            let mut ctx = ToolContext::new(d.path());
            let sink = Arc::clone(seen);
            ctx.on_update = Some(Arc::new(move |r: ToolResult| sink.lock().unwrap().push((r.joined_text(), r.details.clone().unwrap_or(Value::Null)))));
            ctx
        };
        let e = BashTool::default().execute("t", json!({"command": "true; exit 3"}), ctx_with(&seen)).await.unwrap_err();
        assert_eq!(*seen.lock().unwrap(), vec![(e.0.clone(), json!({}))], "출력 없는 실패는 오류 글 하나만 알려야 합니다(원본 실측: `(no output)` 진행 결과)");
        seen.lock().unwrap().clear();
        let ctx = ctx_with(&seen);
        let cancel = ctx.cancel.clone();
        let tool = BashTool::default();
        let run = tool.execute("t", json!({"command": "sleep 5"}), ctx);
        tokio::pin!(run);
        tokio::select! { _ = &mut run => panic!("멈추기 전에 끝났습니다"), _ = tokio::time::sleep(Duration::from_millis(200)) => cancel.cancel() }
        let _ = run.await;
        assert!(seen.lock().unwrap().is_empty(), "멈춘 명령은 진행 결과를 내지 않아야 합니다: {:?}", seen.lock().unwrap());
    }

    #[test]
    fn cd_promotion_rules() {
        assert_eq!(promote_leading_cd("cd src && ls -la"), Some(("src", "ls -la")));
        assert_eq!(promote_leading_cd("cd 'a b' && ls"), None);
        assert_eq!(promote_leading_cd("cd src; ls"), None);
        assert_eq!(promote_leading_cd("cd - && ls"), None);
        assert_eq!(promote_leading_cd("ls"), None);
    }

    #[test]
    fn failure_message_respects_byte_budget() {
        let body = "x".repeat(10_000);
        let m = failure_message(&OutputSummary::default(), &format!("{body}\n\nCommand exited with code 1"), "Command exited with code 1");
        assert!(m.len() <= ERROR_MAX_BYTES);
        assert!(m.ends_with("x\n\nCommand exited with code 1"), "원인은 한 번만 남는다");
        assert_eq!(m.matches("Command exited").count(), 1);
    }

    #[test]
    fn cancelled_cause_prefers_leading_status_line() {
        assert_eq!(cancelled_status_cause("[Command timed out after 1 seconds]\nout"), "Command timed out after 1 seconds");
        assert_eq!(cancelled_status_cause("[Command cancelled]\n"), "Command cancelled");
        assert_eq!(cancelled_status_cause("x\nCommand timed out\ny Command aborted z"), "Command aborted");
        assert_eq!(cancelled_status_cause("nothing here"), "Command cancelled");
    }

    #[test]
    fn long_sleep_gets_advisory() {
        assert_eq!(long_sleep_advisory("sleep 5", 300.0), None);
        assert_eq!(long_sleep_advisory("nosleep 500", 300.0), None);
        let a = long_sleep_advisory("sleep 800; git log", 300.0).unwrap();
        assert!(a.starts_with("Note: this command requests a sleep of ~13m, during which"), "{a}");
        assert!(a.contains("The execution timeout will kill this command after ~5m, so"), "{a}");
        let b = long_sleep_advisory("true && sleep 2m", 300.0).unwrap();
        assert!(b.contains("~2m") && !b.contains("execution timeout"), "{b}");
    }

    #[tokio::test]
    async fn 접힌_명령은_뒤에서_끝까지_돌고_끝나면_알림_몫이_쌓인다() {
        let dir = tempfile::tempdir().unwrap();
        let scope = std::sync::Arc::new(gjc_core::SessionScope::new("fold-test"));
        let mut ctx = ToolContext::new(dir.path());
        ctx.scope = Some(scope.clone());
        let tool = BashTool::default();
        let running = tokio::spawn(async move { run_bash(tool.tail_bytes, tool.head_bytes, false, json!({"command": "echo 먼저; sleep 3; echo 끝남"}), ctx).await });
        // 시작한 지 2초 전의 steer는 접지 못한다.
        tokio::time::sleep(Duration::from_millis(500)).await;
        scope.jobs().request_fold_for_steer();
        tokio::time::sleep(Duration::from_millis(1800)).await;
        scope.jobs().request_fold_for_steer();
        let folded = running.await.unwrap().unwrap();
        let text = folded.joined_text();
        assert!(text.contains("Background job bg_1 started: echo 먼저; sleep 3; echo 끝남") && text.contains("Folded into background job bg_1 because a user steer arrived"), "{text}");
        assert_eq!(folded.details.as_ref().unwrap()["async"], json!({"state": "running", "jobId": "bg_1", "type": "bash"}));
        assert_eq!(folded.details.as_ref().unwrap()["foldReason"], "steer");
        assert_eq!(scope.jobs().snapshot()["running"][0]["metadata"], json!({"backgrounded": true, "foldReason": "steer"}), "접힌 작업은 아직 돌고 있다");
        assert!(scope.jobs().take_completed().is_empty());
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let done = scope.jobs().take_completed();
        assert_eq!(done.len(), 1, "명령이 끝나면 알림 몫이 하나 쌓인다");
        assert!(done[0].result.contains("끝남"), "{}", done[0].result);
        assert_eq!(done[0].receipt.as_deref(), Some("This result came from a folded bash-managed wait (job bg_1).\nOutput reference: Use the job tool's tail operation for bg_1 to read this command's output.\nSession cwd is unchanged; any directory change made by the folded command does not apply to later commands."));
        assert!(scope.jobs().read_output_since("bg_1", 0).unwrap().text.contains("먼저"), "출력은 job tail이 읽도록 남는다");
        assert_eq!(scope.jobs().snapshot()["recent"][0]["status"], "completed");
    }

    #[test]
    fn async_설정이_켜져야_스키마와_설명에_async가_생긴다() {
        let off = BashTool::default();
        assert!(off.parameters()["properties"].get("async").is_none());
        assert!(!off.description().contains("async: true"));
        let on = BashTool::new(true);
        let props = on.parameters()["properties"].as_object().unwrap().keys().cloned().collect::<Vec<_>>();
        assert_eq!(props.last().map(String::as_str), Some("async"), "원본 `bashSchemaWithAsync`처럼 activity 뒤에 붙어야 합니다: {props:?}");
        let d = on.description();
        assert!(d.contains("auto-resolved to filesystem paths\n- Use `async: true` for long-running commands"), "{d}");
        assert!(d.contains("of the bash call's lifecycle.\n# Waiting for background work"), "{d}");
    }

    #[tokio::test]
    async fn async_실행은_바로_돌아오고_끝나면_접힘_없이_알림_몫이_쌓인다() {
        let dir = tempfile::tempdir().unwrap();
        let scope = std::sync::Arc::new(gjc_core::SessionScope::new("async-test"));
        let mut ctx = ToolContext::new(dir.path());
        ctx.scope = Some(scope.clone());
        let err = run_bash(DEFAULT_TAIL_BYTES, 0, false, json!({"command": "true", "async": true}), ctx.clone()).await.unwrap_err();
        assert_eq!(err.0, "Async bash execution is disabled. Enable async.enabled to use async mode.");
        let started = run_bash(DEFAULT_TAIL_BYTES, 0, true, json!({"command": "echo 시작; sleep 1; echo 끝", "async": true}), ctx).await.unwrap();
        assert_eq!(
            started.joined_text(),
            "Background job bg_1 started: echo 시작; sleep 1; echo 끝\nResult will be delivered automatically when complete.\nYou can use `job` to poll until complete, but prefer to continue with another task in the meanwhile if it's not blocking."
        );
        assert_eq!(started.details, Some(json!({"timeoutSeconds": 300, "async": {"state": "running", "jobId": "bg_1", "type": "bash"}, "meta": {"retention": "bash"}})));
        assert_eq!(scope.jobs().snapshot()["running"][0]["metadata"], json!({"backgrounded": true}), "처음부터 뒤에서 시작한 작업은 접힘 까닭이 없다");
        assert!(scope.jobs().take_events().is_empty(), "접힘 이벤트를 쌓지 않는다");
        tokio::time::sleep(Duration::from_millis(2000)).await;
        let done = scope.jobs().take_completed();
        assert_eq!(done.len(), 1, "끝나면 알림 몫이 하나 쌓인다");
        assert_eq!(done[0].result, "시작\n끝\n");
        assert_eq!(done[0].receipt, None, "접힘 영수증은 없다");
    }


    // ─── 마스터 env(원본 `strictDirectSdkSpawnTokens`·`masterCommandEnvOverrides`) ───

    #[test]
    fn strict_spawn_렉서는_셸_구문을_거절한다() {
        assert!(strict_sdk_spawn_tokens("gjc sdk spawn --cwd /w --prompt \"do it\"").is_some());
        assert!(strict_sdk_spawn_tokens("gjc sdk spawn").is_some());
        assert!(strict_sdk_spawn_tokens("gjc sdk spawn --prompt a && rm x").is_none());
        assert!(strict_sdk_spawn_tokens("gjcn sdk spawn").is_none());
        assert!(strict_sdk_spawn_tokens("gjc sdk spawn --prompt $HOME").is_none());
        assert!(strict_sdk_spawn_tokens("").is_none());
        assert!(strict_sdk_spawn_tokens("gjc sdk spawn 'unterminated").is_none());
    }

    #[test]
    fn 마스터_env는_소유_id를_얹고_strict_spawn에만_권한을_심는다() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        let scope = std::sync::Arc::new(gjc_core::SessionScope::new("s1"));
        ctx.scope = Some(scope.clone());

        // 비마스터: 호출 env의 두 변수는 걸러지고, 소유 id는 unset된다.
        let caller = vec![("FOO".to_string(), "1".to_string()), (MASTER_CAPABILITY_ENV.to_string(), "x".to_string()), (MASTER_OWNER_SESSION_ENV.to_string(), "y".to_string())];
        let (env, unset) = master_env_overrides(&ctx, "echo hi", "echo hi", &caller);
        assert_eq!(env, vec![("FOO".to_string(), "1".to_string())]);
        assert_eq!(unset, vec![MASTER_OWNER_SESSION_ENV.to_string()]);

        scope.set_extension(MASTER_ENV_KEY, std::sync::Arc::new(MasterEnv { capability: "cap".into(), owner_session_id: "owner".into() }));
        // 마스터 일반 명령: 소유 id만 얹는다.
        let (env, unset) = master_env_overrides(&ctx, "echo hi", "echo hi", &caller);
        assert_eq!(env, vec![("FOO".to_string(), "1".to_string()), (MASTER_OWNER_SESSION_ENV.to_string(), "owner".to_string())]);
        assert!(unset.is_empty());
        // 마스터 strict spawn: 호출 env를 버리고 권한·소유 id만 남는다.
        let (env, unset) = master_env_overrides(&ctx, "gjc sdk spawn --prompt hi", "gjc sdk spawn --prompt hi", &caller);
        assert_eq!(env, vec![(MASTER_CAPABILITY_ENV.to_string(), "cap".to_string()), (MASTER_OWNER_SESSION_ENV.to_string(), "owner".to_string())]);
        assert!(unset.is_empty());
        // strict이 원문에만 맞고 정규화에 안 맞으면(또는 반대면) 권한을 심지 않는다.
        let (env, _) = master_env_overrides(&ctx, "gjc sdk spawn", "echo hi", &caller);
        assert_eq!(env, vec![("FOO".to_string(), "1".to_string()), (MASTER_OWNER_SESSION_ENV.to_string(), "owner".to_string())]);
    }

    #[test]
    fn 세션_env는_세션_id와_세션_cwd를_얹고_빈_id는_뺀다() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        let cwd = dir.path().to_string_lossy().into_owned();
        assert_eq!(session_env(&ctx), vec![("GJC_SESSION_CWD".to_string(), cwd.clone())]);
        ctx.scope = Some(std::sync::Arc::new(gjc_core::SessionScope::new("s1")));
        assert_eq!(session_env(&ctx), vec![("GJC_SESSION_ID".to_string(), "s1".to_string()), ("GJC_SESSION_CWD".to_string(), cwd)]);
    }

    #[tokio::test]
    async fn direct_spawn은_마스터_strict_spawn만_프로세스_안에서_돌린다() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(dir.path());
        let scope = std::sync::Arc::new(gjc_core::SessionScope::new("s1"));
        scope.set_extension(MASTER_ENV_KEY, std::sync::Arc::new(MasterEnv { capability: "cap".into(), owner_session_id: "owner".into() }));
        scope.set_extension(
            DIRECT_SPAWN_KEY,
            std::sync::Arc::new(DirectSpawn(std::sync::Arc::new(|tokens: Vec<String>, cwd: std::path::PathBuf, master: std::sync::Arc<MasterEnv>| {
                assert_eq!(tokens, vec!["gjc", "sdk", "spawn", "--cwd", "/x", "--prompt", "y"].into_iter().map(String::from).collect::<Vec<_>>());
                assert_eq!(master.owner_session_id, "owner");
                let _ = cwd;
                Ok(DirectSpawnOutput { output: "Result: spawn_accepted".into(), exit_code: 0 })
            }))),
        );
        ctx.scope = Some(scope);

        // strict + 마스터 + 콜: 프로세스 내 실행으로 표 텍스트를 돌린다.
        let out = run_direct_master_spawn(&json!({"command": "gjc sdk spawn --cwd /x --prompt y"}), &ctx).await.unwrap().expect("프로세스 내 실행");
        let text = out.joined_text();
        assert!(text.contains("Result: spawn_accepted"), "{text}");
        // strict가 아니면 콜이 있어도 셸 경로로 빠진다.
        assert!(run_direct_master_spawn(&json!({"command": "echo x | gjc sdk spawn --prompt y"}), &ctx).await.unwrap().is_none());
        // 실행 콜이 없으면(비마스터 등록) 셸 경로로 빠진다.
        ctx.scope = Some(std::sync::Arc::new(gjc_core::SessionScope::new("s2")));
        assert!(run_direct_master_spawn(&json!({"command": "gjc sdk spawn --prompt y"}), &ctx).await.unwrap().is_none());
    }
    // ─── PTY 결과 조립(원본 `bash.ts`의 interactive 결과 갈래) ───

    fn pty_params() -> Params {
        Params { timeout: 30.0, requested: 30.0, clamped: false, notices: Vec::new(), monitor: false }
    }

    fn pty_sink(text: &str) -> OutputSink {
        let mut sink = OutputSink::new(DEFAULT_TAIL_BYTES, MAX_COLUMNS, None, "bash");
        sink.push(text.as_bytes());
        sink
    }

    #[test]
    fn pty_esc_kill은_출력_없으면_aborted_있으면_cancelled() {
        let killed = crate::pty::PtyRunResult { exit_code: None, cancelled: true, timed_out: false };
        // 원본: 출력이 없으면 본문은 `Command aborted`이고, 상태 문구를 원인으로 다시 쓴다.
        let e = assemble_pty(&killed, pty_sink(""), &pty_params(), false, None).unwrap_err();
        assert_eq!(e.0, "Command aborted");
        let e = assemble_pty(&killed, pty_sink("partial\n"), &pty_params(), false, None).unwrap_err();
        assert_eq!(e.0, "partial\n\n\nCommand cancelled", "원본도 출력의 뒤 개행과 접미 사이에 빈 줄이 하나 더 들어간다");
    }

    #[test]
    fn pty_신호_취소는_aborted다() {
        let killed = crate::pty::PtyRunResult { exit_code: None, cancelled: true, timed_out: false };
        let e = assemble_pty(&killed, pty_sink("part"), &pty_params(), true, None).unwrap_err();
        assert_eq!(e.0, "part\n\nCommand aborted");
    }

    #[test]
    fn pty_시간_제한은_timed_out_문구다() {
        let timed_out = crate::pty::PtyRunResult { exit_code: Some(143), cancelled: false, timed_out: true };
        let e = assemble_pty(&timed_out, pty_sink(""), &pty_params(), false, None).unwrap_err();
        assert_eq!(e.0, "Command timed out after 30 seconds");
        let e = assemble_pty(&timed_out, pty_sink("out"), &pty_params(), false, None).unwrap_err();
        assert_eq!(e.0, "out\n\nCommand timed out after 30 seconds");
    }

    #[test]
    fn pty_종료_코드별_결과() {
        let ok = assemble_pty(&crate::pty::PtyRunResult { exit_code: Some(0), cancelled: false, timed_out: false }, pty_sink("hi\n"), &pty_params(), false, None).unwrap();
        assert_eq!(ok.joined_text(), "hi\n");
        let e = assemble_pty(&crate::pty::PtyRunResult { exit_code: Some(2), cancelled: false, timed_out: false }, pty_sink("oops"), &pty_params(), false, None).unwrap_err();
        assert_eq!(e.0, "oops\n\nCommand exited with code 2");
        let e = assemble_pty(&crate::pty::PtyRunResult::default(), pty_sink(""), &pty_params(), false, None).unwrap_err();
        assert_eq!(e.0, "(no output)\n\nCommand failed: missing exit status");
    }
    // ─── 출력 예산(원본 `resolveBashOutputSink*Bytes`, `tools.artifact*Bytes` 명시분) ───

    /// 설정된 도구를 돌리고 결과 마무리까지 건다.
    async fn run_tool_in(tool: BashTool, ctx: ToolContext, args: Value) -> Result<ToolResult, ToolError> {
        let artifacts_dir = ctx.artifacts_dir.clone();
        let result = tool.execute("t", args, ctx).await?;
        Ok(finish_result(result, "bash", artifacts_dir.as_deref(), &SpillConfig::default()))
    }

    #[test]
    fn output_budget_해석은_전용_bash_키를_쓴다() {
        // 설정 없음: 꼬리 1024·머리 0(꼬리만).
        assert_eq!(resolve_output_budget(|_| None, |_| false), (1024, 0));
        // 공용 `tools.artifact*Bytes`는 bash에 적용되지 않는다(#8037).
        assert_eq!(
            resolve_output_budget(|k| matches!(k, "tools.artifactTailBytes" | "tools.artifactHeadBytes").then_some(20.0), |_| true),
            (1024, 0)
        );
        // 꼬리만 지정 (`has`와 무관하게 스키마/설정 값을 읽는다).
        assert_eq!(
            resolve_output_budget(|k| (k == "tools.bashOutputTailBytes").then_some(2.0), |_| false),
            (2048, 0)
        );
        // 머리만 지정: 꼬리는 기본 1024.
        assert_eq!(
            resolve_output_budget(|k| (k == "tools.bashOutputHeadBytes").then_some(1.0), |_| false),
            (1024, 1024)
        );
        // 소수 KiB도 받는다(2.5 KiB → 2560바이트).
        assert_eq!(
            resolve_output_budget(|k| if k == "tools.bashOutputTailBytes" { Some(2.5) } else if k == "tools.bashOutputHeadBytes" { Some(1.5) } else { None }, |_| false),
            (2560, 1536)
        );
        // NaN/무한대는 기본으로 물러선다.
        assert_eq!(resolve_output_budget(|_| Some(f64::NAN), |_| true), (1024, 0));
    }

    #[tokio::test]
    async fn explicit_tail_window_keeps_configured_bytes() {
        // `tools.artifactTailBytes: 2` 상당: 꼬리 창이 2048바이트로 커지고 머리 창은 없다(가운데 생략 표지 없음).
        let d = tempfile::tempdir().unwrap();
        let art = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(d.path());
        ctx.artifacts_dir = Some(art.path().to_path_buf());
        let tool = BashTool::default().with_output_budget(2048, 0);
        let r = run_tool_in(tool, ctx, json!({"command": "seq 1 5000"})).await.unwrap();
        let text = r.joined_text();
        assert!(text.starts_with("91\n4592\n4593\n"), "{text}");
        assert!(text.ends_with("4999\n5000\nRead artifact://0 for full output\n\n[Showing lines 4591-5001 of 5001 (2.0KB limit). Read artifact://0 for full output]"), "{text}");
        assert!(!text.contains("elided"), "{text}");
        let details = r.details.unwrap();
        assert_eq!(details["meta"]["truncation"]["direction"], json!("tail"), "{details}");
        assert_eq!(details["meta"]["truncation"]["outputBytes"], json!(2048), "{details}");
    }

    #[tokio::test]
    async fn explicit_head_window_gives_middle_elision() {
        // `tools.artifactTailBytes: 2` + `tools.artifactHeadBytes: 1` 상당: 머리 1024·꼬리 2048을 남기고 가운데를 생략한다.
        let d = tempfile::tempdir().unwrap();
        let art = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(d.path());
        ctx.artifacts_dir = Some(art.path().to_path_buf());
        let tool = BashTool::default().with_output_budget(2048, 1024);
        let r = run_tool_in(tool, ctx, json!({"command": "seq 1 5000"})).await.unwrap();
        let text = r.joined_text();
        assert!(text.starts_with("1\n2\n3\n"), "{text}");
        assert!(text.contains("[… "), "{text}");
        assert!(text.contains(" lines elided ("), "{text}");
        assert!(text.contains("4999\n5000\n"), "{text}");
        assert!(text.contains("artifact://0"), "{text}");
        let details = r.details.unwrap();
        assert_eq!(details["meta"]["truncation"]["direction"], json!("middle"), "{details}");
        // 전체 출력은 산출물에 그대로 있다.
        let full = std::fs::read_to_string(art.path().join("0.bash.log")).unwrap();
        assert!(full.starts_with("1\n2\n") && full.ends_with("4999\n5000\n"));
    }

    #[tokio::test]
    async fn small_output_is_untouched_by_budget() {
        // 출력이 예산보다 작으면 명시한 예산이어도 자르지 않고 산출물도 없다.
        let d = tempfile::tempdir().unwrap();
        let art = tempfile::tempdir().unwrap();
        let mut ctx = ToolContext::new(d.path());
        ctx.artifacts_dir = Some(art.path().to_path_buf());
        let tool = BashTool::default().with_output_budget(2048, 1024);
        let r = run_tool_in(tool, ctx, json!({"command": "seq 1 10"})).await.unwrap();
        assert_eq!(r.joined_text(), "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n");
        assert_eq!(r.details.unwrap(), json!({"timeoutSeconds": 300, "meta": {"retention": "bash"}}));
        assert!(!art.path().join("0.bash.log").exists());
    }

    #[tokio::test]
    async fn detached_session_survives_normal_exit_on_one_shot_shell() {
        // 원본 #8102: 정상 완료된 일회용 셸 명령이 새 세션(`setsid -f`)으로 띄운 데몬은 셸 종료 뒤에도 살아 남는다.
        let d = tempfile::tempdir().unwrap();
        let pid_file = d.path().join("daemon.pid");
        let scope = std::sync::Arc::new(gjc_core::SessionScope::new("release-test"));
        let mut ctx = ToolContext::new(d.path());
        ctx.scope = Some(scope);
        let cmd = format!("setsid -f sh -c 'echo $$ > {}; exec sleep 15' </dev/null >/dev/null 2>&1; while [ ! -s {} ]; do sleep 0.05; done", pid_file.display(), pid_file.display());
        let _ = run_in(ctx, json!({"command": cmd})).await.unwrap();
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        // 일회용 셸 닫기와 재수확(감독자·감시자 각 3 waves)이 끝난 뒤에도 데몬이 살아 있어야 한다.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let state = proc_state(pid as u32);
        // 테스트 종료 전에 데몬 정리.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(!matches!(state, None | Some('Z')), "정상 완료 뒤 setsid 데몬이 죽으면 안 된다: {state:?}");
    }

    #[tokio::test]
    async fn detached_session_is_reaped_on_timeout() {
        // 원본 #8102: 시간 초과된 명령이 `setsid -f`로 띄운 데몬은 해제하지 않고 수확해야 한다.
        let d = tempfile::tempdir().unwrap();
        let pid_file = d.path().join("timeout-daemon.pid");
        let scope = std::sync::Arc::new(gjc_core::SessionScope::new("timeout-reap-test"));
        let mut ctx = ToolContext::new(d.path());
        ctx.scope = Some(scope);
        let cmd = format!("setsid -f sh -c 'echo $$ > {}; exec sleep 15' </dev/null >/dev/null 2>&1; while [ ! -s {} ]; do sleep 0.05; done; sleep 15", pid_file.display(), pid_file.display());
        let err = run_in(ctx, json!({"command": cmd, "timeout": 1})).await.unwrap_err();
        assert!(err.0.contains("timed out"), "시간 초과 오류여야 한다: {}", err.0);
        let pid: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let mut reaped = false;
        for _ in 0..40 {
            if matches!(proc_state(pid as u32), None | Some('Z')) {
                reaped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(reaped, "시간 초과 뒤 setsid 데몬이 살아 남으면 안 된다: pid={pid}");
    }
}
