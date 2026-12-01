//! 시스템 프롬프트 조립과 컨텍스트 파일 탐색 (계약 §8).
//!
//! 원본 `packages/coding-agent/src/system-prompt.ts`와 `prompts/system/*.md`(MIT)를 옮겼다.
//! 템플릿 본문은 `prompts/` 아래 원본 파일을 그대로 복사해 `include_str!`로 쓴다.
//!
//! 미구현:
//! - 컨텍스트 파일 프로바이더 중 `agents`(`.agent`/`.agents`), `gemini`, `github`, `opencode`
//!   (이 구현은 `native`(`.gjc/AGENTS.md`)와 `agents-md`(조상 `AGENTS.md`)만 탐색한다).
//! - `repoRoot` 기반 탐색 중단 지점, no-follow/단일 링크/신원(dev·ino) 검사.
//! - 워크스페이스 트리 스캔과 `AGENTS.md` 목록 수집(호출자가 `agents_md_files`/`workspace_tree`로 넘긴다).
//! - GPU 이름(`lspci`/`wmic`) 수집, 규칙(rulebook) 로딩과 frontmatter 해석(호출자가 `rules`로 넘긴다).
//! - 준비 단계 5초 마감과 폴백 경고, 스킬 프롬프트, `volatile-project-context`의 30초 트리 TTL.

use crate::paths::Paths;
use crate::template;
use chrono::{Datelike, NaiveDate};
use gjc_core::ToolSpec;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub use template::{format as format_prompt, render as render_template};

const SYSTEM_PROMPT_TEMPLATE: &str = include_str!("../prompts/system-prompt.md");
const CUSTOM_SYSTEM_PROMPT_TEMPLATE: &str = include_str!("../prompts/custom-system-prompt.md");
const PROJECT_PROMPT_TEMPLATE: &str = include_str!("../prompts/project-prompt.md");
const VOLATILE_PROJECT_CONTEXT_TEMPLATE: &str = include_str!("../prompts/volatile-project-context.md");

/// `AGENTS.md` 목록(`<dir-context>`) 상한.
pub const AGENTS_MD_LIMIT: usize = 200;
const WORKSTATION_VALUE_CAP: usize = 180;

// ───────────────────────── 이스케이프 ─────────────────────────

/// 프롬프트 마크업에 넣는 신뢰할 수 없는 값을 인코딩한다(원본 `escapePromptMetadata`).
/// `& < > "`와 제어·양방향 문자는 보이는 이스케이프로 바뀐다.
pub fn escape_prompt_metadata(value: &str, preserve_newlines: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        let code = u32::from(c);
        let special = matches!(c, '&' | '<' | '>' | '"')
            || code <= 0x1f
            || (0x7f..=0x9f).contains(&code)
            || code == 0x061c
            || (0x200e..=0x200f).contains(&code)
            || (0x202a..=0x202e).contains(&code)
            || (0x2066..=0x2069).contains(&code);
        if !special {
            out.push(c);
            continue;
        }
        if preserve_newlines && (c == '\n' || c == '\t') {
            out.push(c);
            continue;
        }
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push_str(&format!("\\u{code:04x}")),
        }
    }
    out
}

fn escape_untrusted_content(content: &str) -> String {
    const NEEDLE: &str = "</untrusted-content";
    let lower = content.to_ascii_lowercase();
    let mut out = String::with_capacity(content.len());
    let mut pos = 0usize;
    while let Some(rel) = lower.get(pos..).and_then(|t| t.find(NEEDLE)) {
        let start = pos + rel;
        let mut end = start + NEEDLE.len();
        let tail = lower.get(end..).unwrap_or("");
        let ws = tail.bytes().take_while(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)).count();
        if tail.as_bytes().get(ws) == Some(&b'>') {
            end += ws + 1;
            out.push_str(content.get(pos..start).unwrap_or(""));
            out.push_str("&lt;/untrusted-content>");
            pos = end;
        } else {
            out.push_str(content.get(pos..end).unwrap_or(""));
            pos = end;
        }
    }
    out.push_str(content.get(pos..).unwrap_or(""));
    out
}

/// `<untrusted-content>` 울타리로 감싼다(원본 `wrapUntrustedContent`).
pub fn wrap_untrusted_content(content: &str) -> String {
    format!("<untrusted-content>\n{}\n</untrusted-content>", escape_untrusted_content(content))
}

fn escape_inventory_description(description: &str) -> String {
    const OPEN: &str = "<untrusted-content>\n";
    const CLOSE: &str = "\n</untrusted-content>";
    if description.len() >= OPEN.len() + CLOSE.len() && description.starts_with(OPEN) && description.ends_with(CLOSE) {
        let body = description.get(OPEN.len()..description.len() - CLOSE.len()).unwrap_or("");
        if !body.to_ascii_lowercase().contains("</untrusted-content>") {
            return format!("{OPEN}{}{CLOSE}", escape_prompt_metadata(body, true));
        }
    }
    escape_prompt_metadata(description, true)
}

fn clip_workstation_value(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= WORKSTATION_VALUE_CAP {
        return value.to_string();
    }
    if chars.len() <= WORKSTATION_VALUE_CAP * 2 {
        return chars.get(chars.len() - WORKSTATION_VALUE_CAP..).unwrap_or(&[]).iter().collect();
    }
    let side = WORKSTATION_VALUE_CAP / 2;
    let head: String = chars.get(..side).unwrap_or(&[]).iter().collect();
    let tail: String = chars.get(chars.len() - side..).unwrap_or(&[]).iter().collect();
    format!("{head}\n…\n{tail}")
}

fn frame_workstation_value(value: &str) -> String {
    let encoded = escape_prompt_metadata(&clip_workstation_value(value), false)
        .replace("[PROJECT]", "[\u{200b}PROJECT]")
        .replace("[/PROJECT]", "[\u{200b}/PROJECT]")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    wrap_untrusted_content(&encoded)
}

/// 홈 아래 경로를 `~`로 줄인다(원본 `shortenPath`).
pub fn shorten_path(file_path: &str, home: Option<&Path>) -> String {
    let Some(home) = home.map(|h| h.to_string_lossy().into_owned()) else { return file_path.to_string() };
    if home.is_empty() {
        return file_path.to_string();
    }
    let boundary = if home.ends_with('/') { home.clone() } else { format!("{home}/") };
    if file_path == home || file_path.starts_with(&boundary) {
        return format!("~{}", file_path.get(home.len()..).unwrap_or(""));
    }
    file_path.to_string()
}

// ───────────────────────── 중복 제거 ─────────────────────────

fn first_non_empty(values: &[Option<&str>]) -> Option<String> {
    values.iter().flatten().map(|v| v.trim()).find(|v| !v.is_empty()).map(str::to_string)
}

fn comparable_blocks(content: Option<&str>) -> Vec<String> {
    let Some(normalized) = first_non_empty(&[content]) else { return Vec::new() };
    format_prompt(&normalized)
        .trim()
        .split("\n\n")
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect()
}

fn source_contains_rule(source: Option<&str>, rule_content: &str) -> bool {
    let source_blocks = comparable_blocks(source);
    let rule_blocks = comparable_blocks(Some(rule_content));
    if source_blocks.is_empty() || rule_blocks.is_empty() || rule_blocks.len() > source_blocks.len() {
        return false;
    }
    source_blocks.windows(rule_blocks.len()).any(|w| w == rule_blocks.as_slice())
}

/// 다른 소스가 같은 규칙 텍스트를 이미 포함하면 빈 문자열(원본 `dedupePromptSource`).
fn dedupe_prompt_source(source: Option<&str>, others: &[Option<&str>]) -> String {
    let Some(resolved) = first_non_empty(&[source]) else { return String::new() };
    if others.iter().any(|o| source_contains_rule(*o, &resolved)) { String::new() } else { resolved }
}

// ───────────────────────── 입력 해석 ─────────────────────────

/// 입력을 파일 경로 또는 리터럴로 해석한다(원본 `resolvePromptInput`).
/// 비어 있으면 `None`, 개행이 있으면 리터럴, 아니면 파일로 읽고 실패하면 입력 자체를 쓴다.
pub fn resolve_prompt_input(input: &str) -> Option<String> {
    if input.is_empty() {
        return None;
    }
    if input.contains('\n') {
        return Some(input.to_string());
    }
    match std::fs::read(input) {
        Ok(bytes) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(_) => Some(input.to_string()),
    }
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read(path).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// 사용자 `SYSTEM.md`(프로젝트 `SYSTEM.md`는 신뢰하지 않아 읽지 않는다).
pub fn load_system_prompt_customization(paths: &Paths) -> Option<String> {
    read_text(&paths.user_system_md()).filter(|c| !c.is_empty())
}

/// 사용자 `APPEND_SYSTEM.md`.
pub fn load_user_append_system_prompt(paths: &Paths) -> Option<String> {
    read_text(&paths.user_append_system_md()).filter(|c| !c.is_empty())
}

// ───────────────────────── 컨텍스트 파일 탐색 ─────────────────────────

/// 시스템 프롬프트에 넣는 컨텍스트 파일.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub content: String,
}

/// 컨텍스트 파일 탐색. 경고는 버린다.
pub fn discover_context_files(paths: &Paths, cwd: &Path) -> Vec<ContextFile> {
    discover_context_files_with_warnings(paths, cwd).0
}

/// 컨텍스트 파일 탐색과 경고(설정 없이: 꺼진 제공자·확장 없음). 설정을 반영하려면 `context_files::discover`를 쓴다.
///
/// 순서·우선순위·한도는 `context_files` 모듈 문서 참고.
pub fn discover_context_files_with_warnings(paths: &Paths, cwd: &Path) -> (Vec<ContextFile>, Vec<String>) {
    crate::context_files::discover(&crate::capability::LoadCtx::new(paths, cwd, None))
}

// ───────────────────────── 환경 정보 ─────────────────────────

fn read_trimmed(p: &str) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// `<workstation>` 라벨과 값(순서: OS, Distro, Kernel, Arch, CPU, GPU, Terminal). 값이 있는 것만.
/// `gpu`는 `detect_gpu` 결과(없으면 줄을 생략).
pub fn detect_environment(gpu: Option<String>) -> Vec<(String, String)> {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    };
    let cpu = read_trimmed("/proc/cpuinfo").and_then(|info| {
        info.lines().find(|l| l.starts_with("model name")).and_then(|l| l.split_once(':')).map(|(_, v)| v.trim().to_string())
    });
    let terminal = match non_empty_env("TERM_PROGRAM") {
        Some(p) => Some(match non_empty_env("TERM_PROGRAM_VERSION") {
            Some(v) => format!("{p} {v}"),
            None => p,
        }),
        None => non_empty_env("WT_SESSION")
            .map(|_| "Windows Terminal".to_string())
            .or_else(|| non_empty_env("TERM"))
            .or_else(|| non_empty_env("COLORTERM"))
            .or_else(|| non_empty_env("TERMINAL_EMULATOR")),
    };
    let release = read_trimmed("/proc/sys/kernel/osrelease");
    let entries: Vec<(&str, Option<String>)> = vec![
        ("OS", Some(format!("{platform} {}", release.unwrap_or_default()).trim_end().to_string())),
        ("Distro", read_trimmed("/proc/sys/kernel/ostype")),
        ("Kernel", read_trimmed("/proc/sys/kernel/version")),
        ("Arch", Some(arch.to_string())),
        ("CPU", cpu),
        ("GPU", gpu),
        ("Terminal", terminal),
    ];
    entries.into_iter().filter_map(|(l, v)| v.filter(|v| !v.is_empty()).map(|v| (l.to_string(), v))).collect()
}

/// GPU 이름. 캐시 파일(`{"gpu": "..."}`)이 있으면 그 값을 쓰고, 없으면 리눅스에서 `lspci`를 한 번 실행해
/// 결과를 캐시에 쓴다(원본 `getCachedGpu`/`getGpuModel`). 리눅스 밖의 탐지(wmic, system_profiler)는 미구현.
pub fn detect_gpu(cache_path: &Path) -> Option<String> {
    if let Ok(text) = std::fs::read_to_string(cache_path)
        && let Ok(v) = serde_json::from_str::<Value>(&text) {
            return v.get("gpu").and_then(Value::as_str).filter(|g| !g.is_empty()).map(str::to_string);
        }
    if std::env::consts::OS != "linux" {
        return None;
    }
    let output = std::process::Command::new("lspci").stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let gpu = pick_gpu(&String::from_utf8_lossy(&output.stdout))?;
    if let Some(dir) = cache_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(cache_path, format!("{{\n\t\"gpu\": {}\n}}", Value::String(gpu.clone())));
    Some(gpu)
}

/// `lspci` 출력에서 GPU 한 줄을 고른다. 외장(NVIDIA/AMD) 3, 기타 2, Intel 1 순, 동률이면 먼저 나온 것.
fn pick_gpu(lspci: &str) -> Option<String> {
    let mut best: Option<(u8, String)> = None;
    for line in lspci.lines() {
        let upper = line.to_ascii_uppercase();
        if !(upper.contains("VGA") || upper.contains("3D") || upper.contains("DISPLAY")) {
            continue;
        }
        let name = line.split_once(':').map_or(line, |(_, rest)| rest).trim().to_string();
        let lower = name.to_lowercase();
        if lower.contains("aspeed") || lower.contains("matrox g200") || lower.contains("mgag200") {
            continue;
        }
        let priority = if ["nvidia", "geforce", "quadro", "rtx", "amd", "radeon", "rx "].iter().any(|k| lower.contains(k)) {
            3
        } else if lower.contains("intel") {
            1
        } else {
            2
        };
        if best.as_ref().is_none_or(|(p, _)| priority > *p) {
            best = Some((priority, name));
        }
    }
    best.map(|(_, n)| n)
}

// ───────────────────────── 시스템 프롬프트 ─────────────────────────

/// 규칙(rulebook) 한 건. 설명과 글롭만 프롬프트에 들어간다.
#[derive(Debug, Clone, Default)]
pub struct PromptRule {
    pub name: String,
    pub description: Option<String>,
    pub globs: Vec<String>,
}

/// `alwaysApply` 규칙. 본문이 그대로 프롬프트에 들어간다.
#[derive(Debug, Clone, Default)]
pub struct AlwaysApplyRule {
    pub name: String,
    pub content: String,
    pub path: String,
}

/// `build_system_prompt` 입력.
#[derive(Debug, Clone)]
pub struct PromptInput<'a> {
    pub cwd: &'a Path,
    pub tools: &'a [ToolSpec],
    pub context_files: Vec<ContextFile>,
    /// `--system-prompt`. 파일 경로 또는 리터럴(개행 포함이면 리터럴).
    pub custom_prompt: Option<String>,
    /// `--append-system-prompt` 또는 사용자 `APPEND_SYSTEM.md` 내용.
    pub append_prompt: Option<String>,
    /// 사용자 `SYSTEM.md` 내용.
    pub system_prompt_customization: Option<String>,
    /// `(라벨, 값)`. 보통 `detect_environment()`.
    pub environment: Vec<(String, String)>,
    /// `<dir-context>`에 나열할 `AGENTS.md` 경로(정렬·상한은 이 함수가 적용).
    pub agents_md_files: Vec<String>,
    pub rules: Vec<PromptRule>,
    pub always_apply_rules: Vec<AlwaysApplyRule>,
    pub plugin_appendices: Option<String>,
    pub intent_field: Option<String>,
    /// 도구 이름 → 인벤토리 표시 라벨(원본 `AgentTool.label`). 없으면 빈 라벨.
    pub tool_labels: Vec<(String, String)>,
    /// `~` 축약용 홈 디렉터리.
    pub home: Option<PathBuf>,
    pub repeat_tool_descriptions: bool,
    pub reasoning_language_english: bool,
    pub tool_discovery_active: bool,
    pub eager_tasks: bool,
    pub secrets_enabled: bool,
    pub task_isolation_enabled: bool,
    pub subagent: bool,
}

impl<'a> PromptInput<'a> {
    pub fn new(cwd: &'a Path, tools: &'a [ToolSpec]) -> Self {
        Self {
            cwd,
            tools,
            context_files: Vec::new(),
            custom_prompt: None,
            append_prompt: None,
            system_prompt_customization: None,
            environment: Vec::new(),
            agents_md_files: Vec::new(),
            rules: Vec::new(),
            always_apply_rules: Vec::new(),
            plugin_appendices: None,
            intent_field: None,
            tool_labels: Vec::new(),
            home: None,
            repeat_tool_descriptions: false,
            reasoning_language_english: false,
            tool_discovery_active: false,
            eager_tasks: false,
            secrets_enabled: false,
            task_isolation_enabled: false,
            subagent: false,
        }
    }
}

/// 시스템 프롬프트 블록 배열을 만든다. 블록은 제공자 프롬프트 캐시를 위해 연결하지 않는다.
/// `[0]` = 본 템플릿, `[1]` = `project-prompt.md`(customPrompt가 없고 비어 있지 않을 때), 마지막 = 플러그인 부록.
/// `NULL_PROMPT=true`면 빈 배열.
pub fn build_system_prompt(input: &PromptInput<'_>) -> Vec<String> {
    if std::env::var("NULL_PROMPT").is_ok_and(|v| v == "true") {
        return Vec::new();
    }
    let custom = input.custom_prompt.as_deref().and_then(resolve_prompt_input);
    let append = input.append_prompt.as_deref().and_then(resolve_prompt_input);
    let customization_raw = dedupe_prompt_source(
        input.system_prompt_customization.as_deref(),
        &[custom.as_deref(), append.as_deref()],
    );
    let customization = if customization_raw.is_empty() {
        String::new()
    } else {
        escape_prompt_metadata(&customization_raw, true)
    };
    let sources = [Some(customization_raw.as_str()), custom.as_deref(), append.as_deref()];
    let always_apply: Vec<Value> = input
        .always_apply_rules
        .iter()
        .filter(|r| !sources.iter().any(|s| source_contains_rule(*s, &r.content)))
        .map(|r| {
            json!({
                "name": escape_prompt_metadata(&r.name, false),
                "path": escape_prompt_metadata(&r.path, false),
                "content": escape_prompt_metadata(&r.content, true),
            })
        })
        .collect();

    let context_files = crate::context_files::dedupe_exact(input.context_files.clone());
    let tool_names: Vec<&str> = input.tools.iter().map(|t| t.name.as_str()).collect();
    // 원본 `toolPromptNames`: 프롬프트가 부르는 이름은 와이어 이름(`apply_patch`)이 있으면 그것이다. `tools` 목록은 내부 이름 그대로다.
    let tool_refs: serde_json::Map<String, Value> =
        input.tools.iter().map(|t| (t.name.clone(), Value::String(t.custom_wire_name.clone().unwrap_or_else(|| t.name.clone())))).collect();
    let tool_info: Vec<Value> = input
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": escape_prompt_metadata(t.custom_wire_name.as_deref().unwrap_or(&t.name), false),
                "internalName": escape_prompt_metadata(&t.name, false),
                "label": escape_prompt_metadata(input.tool_labels.iter().find(|(n, _)| *n == t.name).map_or("", |(_, l)| l.as_str()), false),
                "description": escape_inventory_description(&t.description),
            })
        })
        .collect();
    let has_discovery_tool = tool_names.contains(&"search_tool_bm25");

    let environment: Vec<Value> = input
        .environment
        .iter()
        .map(|(label, value)| json!({ "label": label, "value": frame_workstation_value(value) }))
        .collect();
    let mut agents_md: Vec<&String> = input.agents_md_files.iter().collect();
    agents_md.sort();
    agents_md.dedup();
    let agents_md_files: Vec<String> =
        agents_md.into_iter().take(AGENTS_MD_LIMIT).map(|f| escape_prompt_metadata(f, false)).collect();
    let rules: Vec<Value> = input
        .rules
        .iter()
        .map(|r| {
            json!({
                "name": escape_prompt_metadata(&r.name, false),
                "description": r.description.as_deref().map(|d| escape_prompt_metadata(d, true)),
                "globs": r.globs.iter().map(|g| escape_prompt_metadata(g, false)).collect::<Vec<_>>(),
            })
        })
        .collect();
    let prompt_cwd = shorten_path(&input.cwd.to_string_lossy().replace('\\', "/"), input.home.as_deref());

    let data = json!({
        "systemPromptCustomization": customization,
        "customPrompt": custom.clone(),
        "appendPrompt": append.clone().unwrap_or_default(),
        "tools": tool_names,
        "toolInfo": tool_info,
        "repeatToolDescriptions": input.repeat_tool_descriptions,
        "reasoningLanguageEnglish": input.reasoning_language_english,
        "toolRefs": Value::Object(tool_refs),
        "environment": environment,
        "contextFiles": context_files.iter().map(|f| json!({
            "path": escape_prompt_metadata(&f.path.to_string_lossy(), false),
            "content": escape_prompt_metadata(&f.content, true),
        })).collect::<Vec<_>>(),
        "agentsMdSearch": { "files": agents_md_files },
        "rules": rules,
        "alwaysApplyRules": always_apply,
        "cwd": prompt_cwd,
        "intentTracing": input.intent_field.as_deref().is_some_and(|f| !f.is_empty()),
        "intentField": input.intent_field.clone().unwrap_or_default(),
        "toolDiscoveryActive": input.tool_discovery_active && has_discovery_tool,
        "eagerTasks": input.eager_tasks,
        "secretsEnabled": input.secrets_enabled,
        "taskIsolationEnabled": input.task_isolation_enabled,
        "subagent": input.subagent,
    });

    // 번들 템플릿은 정적이고 테스트로 검증되므로 렌더 오류는 빈 블록으로 처리한다.
    let main_template = if custom.is_some() { CUSTOM_SYSTEM_PROMPT_TEMPLATE } else { SYSTEM_PROMPT_TEMPLATE };
    let mut blocks = vec![template::render(main_template, &data).unwrap_or_default()];
    if custom.is_none() {
        let project = template::render(PROJECT_PROMPT_TEMPLATE, &data).unwrap_or_default();
        let project = project.trim();
        if !project.is_empty() {
            blocks.push(project.to_string());
        }
    }
    if let Some(appendix) = input.plugin_appendices.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        blocks.push(appendix.to_string());
    }
    blocks
}

// ───────────────────────── 턴별 휘발 컨텍스트 ─────────────────────────

/// `buildVolatileProjectContext` 입력.
#[derive(Debug, Clone)]
pub struct VolatileInput<'a> {
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    /// 렌더된 워크스페이스 트리(없으면 트리 구역을 생략).
    pub workspace_tree: Option<&'a str>,
    pub tree_truncated: bool,
    /// 형식 검증을 통과한 경우에만 쓰는 날짜 재정의(`YYYY-MM-DD` 또는 `YYYY-MM-DD (Www)`).
    pub date: Option<&'a str>,
    /// 형식 검증을 통과한 경우에만 쓰는 시각 재정의(`HH:MM UTC±HH:MM (Zone/Name)`).
    pub local_time: Option<&'a str>,
}

fn digits(s: &str, n: usize) -> Option<u32> {
    if s.len() == n && s.bytes().all(|b| b.is_ascii_digit()) { s.parse().ok() } else { None }
}

/// `YYYY-MM-DD` 또는 `YYYY-MM-DD (Www)`이고 실제 달력에 존재하며 요일이 맞는지.
pub fn is_valid_local_date_override(value: &str) -> bool {
    let (date, weekday) = match value.split_once(" (") {
        Some((d, w)) => match w.strip_suffix(')') {
            Some(w) => (d, Some(w)),
            None => return false,
        },
        None => (value, None),
    };
    let mut parts = date.split('-');
    let (Some(y), Some(m), Some(d), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let (Some(y), Some(m), Some(d)) = (digits(y, 4), digits(m, 2), digits(d, 2)) else { return false };
    let Some(date) = NaiveDate::from_ymd_opt(y as i32, m, d) else { return false };
    match weekday {
        None => true,
        Some(w) => {
            let ok_shape = w.len() == 3
                && w.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && w.chars().skip(1).all(|c| c.is_ascii_lowercase());
            ok_shape && date.weekday().to_string() == w
        }
    }
}

/// `HH:MM UTC±HH:MM (Zone/Name)` 형식인지.
pub fn is_valid_local_time_override(value: &str) -> bool {
    let Some((clock, rest)) = value.split_once(" UTC") else { return false };
    let Some((h, m)) = clock.split_once(':') else { return false };
    let (Some(h), Some(m)) = (digits(h, 2), digits(m, 2)) else { return false };
    if h >= 24 || m >= 60 {
        return false;
    }
    let Some(rest) = rest.strip_prefix(['+', '-']) else { return false };
    let Some(off) = rest.get(..5) else { return false };
    let Some((oh, om)) = off.split_once(':') else { return false };
    let (Some(oh), Some(om)) = (digits(oh, 2), digits(om, 2)) else { return false };
    if oh >= 24 || om >= 60 {
        return false;
    }
    let Some(zone) = rest.get(5..).and_then(|z| z.strip_prefix(" (")).and_then(|z| z.strip_suffix(')')) else {
        return false;
    };
    let seg_ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'));
    !zone.is_empty() && zone.split('/').all(seg_ok)
}

fn host_timezone_name() -> Option<String> {
    if let Some(tz) = non_empty_env("TZ") {
        let tz = tz.trim_start_matches(':').to_string();
        if !tz.is_empty() {
            return Some(tz);
        }
    }
    if let Some(tz) = read_trimmed("/etc/timezone") {
        return Some(tz);
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let s = target.to_string_lossy();
    s.split_once("zoneinfo/").map(|(_, z)| z.to_string())
}

/// 호스트 현지 날짜·시각 문자열. 예: `("2026-08-19 (Wed)", "21:04 UTC+09:00 (Asia/Seoul)")`.
pub fn local_time_context(now: chrono::DateTime<chrono::Local>) -> (String, String) {
    let date = now.format("%Y-%m-%d (%a)").to_string();
    let mut time = format!("{} UTC{}", now.format("%H:%M"), now.format("%:z"));
    if let Some(zone) = host_timezone_name() {
        time.push_str(&format!(" ({zone})"));
    }
    (date, time)
}

/// 매 턴 주입하는 `volatile-project-context` 본문(`<system-reminder>…</system-reminder>`).
pub fn build_volatile_project_context(input: &VolatileInput<'_>, now: chrono::DateTime<chrono::Local>) -> String {
    let (local_date, local_time) = local_time_context(now);
    let date = input.date.filter(|d| is_valid_local_date_override(d)).map(str::to_string).unwrap_or(local_date);
    let time = input.local_time.filter(|t| is_valid_local_time_override(t)).map(str::to_string).unwrap_or(local_time);
    let rendered = input.workspace_tree.map(|t| escape_prompt_metadata(t, true)).unwrap_or_default();
    let data = json!({
        "date": escape_prompt_metadata(&date, false),
        "localTime": escape_prompt_metadata(&time, false),
        "cwd": escape_prompt_metadata(&shorten_path(&input.cwd.to_string_lossy().replace('\\', "/"), input.home), false),
        "workspaceTree": { "rendered": rendered, "truncated": input.tree_truncated },
    });
    template::render(VOLATILE_PROJECT_CONTEXT_TEMPLATE, &data).unwrap_or_default().trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_files::{FILE_LIMIT_WARNING, MAX_FILE_BYTES};
    use chrono::TimeZone;

    fn spec(name: &str, desc: &str) -> ToolSpec {
        ToolSpec { name: name.into(), description: desc.into(), parameters: json!({"type": "object"}), ..Default::default() }
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn 이스케이프는_태그와_제어문자를_가린다() {
        assert_eq!(escape_prompt_metadata("a<b>&\"c\u{1}\u{7f}\u{202e}", false), "a&lt;b&gt;&amp;&quot;c\\u0001\\u007f\\u202e");
        assert_eq!(escape_prompt_metadata("x\n\ty<", true), "x\n\ty&lt;");
        assert_eq!(escape_prompt_metadata("x\ny", false), "x\\u000ay");
        assert_eq!(escape_prompt_metadata("한글🙂", false), "한글🙂", "유효한 유니코드는 그대로");
    }

    #[test]
    fn 울타리_닫는_태그는_무력화된다() {
        let w = wrap_untrusted_content("a </UNTRUSTED-CONTENT > b </untrusted-content> c </untrusted-content-x>");
        assert_eq!(
            w,
            "<untrusted-content>\na &lt;/untrusted-content> b &lt;/untrusted-content> c </untrusted-content-x>\n</untrusted-content>"
        );
    }

    #[test]
    fn 작업_공간_값은_길면_자르고_project_표식을_깨뜨린다() {
        let long = "x".repeat(200);
        let framed = frame_workstation_value(&long);
        assert_eq!(framed, format!("<untrusted-content>\n{}\n</untrusted-content>", "x".repeat(180)));
        let v = frame_workstation_value("[PROJECT] [/PROJECT]");
        assert!(v.contains("[\u{200b}PROJECT]") && v.contains("[\u{200b}/PROJECT]"));
        let huge = format!("{}{}", "a".repeat(200), "b".repeat(200));
        let framed = frame_workstation_value(&huge);
        assert!(framed.contains(&format!("{}\\u000a…\\u000a{}", "a".repeat(90), "b".repeat(90))));
    }

    #[test]
    fn shorten_path는_경계에서만_줄인다() {
        let home = Path::new("/home/woody");
        assert_eq!(shorten_path("/home/woody/p", Some(home)), "~/p");
        assert_eq!(shorten_path("/home/woody", Some(home)), "~");
        assert_eq!(shorten_path("/home/woodyx/p", Some(home)), "/home/woodyx/p");
        assert_eq!(shorten_path("/etc", None), "/etc");
    }

    #[test]
    fn 기본_프롬프트는_본문과_프로젝트_블록으로_나뉜다() {
        let tools = [spec("read", "읽기"), spec("bash", "셸")];
        let cwd = Path::new("/work/proj");
        let mut input = PromptInput::new(cwd, &tools);
        input.context_files = vec![ContextFile { path: "/work/proj/AGENTS.md".into(), content: "규칙 <A>\n둘째".into() }];
        input.environment = vec![("OS".into(), "linux 6.1".into())];
        input.agents_md_files = vec!["/work/proj/AGENTS.md".into(), "/work/AGENTS.md".into(), "/work/AGENTS.md".into()];
        input.append_prompt = Some("추가 지침\n한 줄 더".into());
        input.plugin_appendices = Some("  부록  ".into());
        let blocks = build_system_prompt(&input);
        assert_eq!(blocks.len(), 3);
        let main = &blocks[0];
        assert!(main.starts_with("<gajae-code-system-prompt>\n<identity>\nYou are GJC"));
        assert!(main.ends_with("</gajae-code-system-prompt>") || main.contains("</soul>"));
        assert!(main.contains("- `read`\n- `bash`"), "도구 목록은 라벨 없이 이름만");
        assert!(main.contains("<gjc-runtime>"), "subagent=false면 gjc-runtime 포함");
        assert!(!main.contains("<reasoning-language>"));
        assert!(!main.contains("<lsp>"), "lsp 도구가 없으면 구역이 사라진다");
        assert!(!main.contains("\n\n\n"), "연속 빈 줄 없음");
        let project = &blocks[1];
        assert!(project.starts_with("[PROJECT]\n<workstation>\n- OS: <untrusted-content>\nlinux 6.1\n</untrusted-content>\n</workstation>"));
        assert!(project.contains("<file path=\"/work/proj/AGENTS.md\">\n규칙 &lt;A&gt;\n둘째\n</file>"));
        assert!(project.contains("MUST read before making changes within:\n- /work/AGENTS.md\n- /work/proj/AGENTS.md\n</dir-context>"));
        assert!(project.contains("추가 지침\n한 줄 더\n[/PROJECT]"));
        assert!(project.ends_with("[/PROJECT]"));
        assert_eq!(blocks[2], "부록");
    }

    #[test]
    fn 조건부_구역은_도구와_옵션에_따라_켜진다() {
        let tools = [spec("read", "d"), spec("lsp", "d"), spec("search_tool_bm25", "d"), spec("task", "d")];
        let mut input = PromptInput::new(Path::new("/w"), &tools);
        input.reasoning_language_english = true;
        input.tool_discovery_active = true;
        input.intent_field = Some("intent".into());
        input.secrets_enabled = true;
        let main = build_system_prompt(&input).remove(0);
        assert!(main.contains("<reasoning-language>"));
        assert!(main.contains("<lsp>") && main.contains("`lsp definition`"));
        assert!(main.contains("Use `search_tool_bm25` to activate hidden tools"));
        assert!(main.contains("call `task` before saying agents are running"));
        assert!(main.contains("Most tools have a `intent` parameter"));
        assert!(main.contains("<redacted-content>"));
        input.subagent = true;
        let sub = build_system_prompt(&input).remove(0);
        assert!(!sub.contains("<gjc-runtime>") && !sub.contains("<soul>"), "subagent는 runtime/soul 제외");
    }

    #[test]
    fn 도구_설명_반복과_이스케이프() {
        let tools = [spec("read", "a <b> \"c\"")];
        let mut input = PromptInput::new(Path::new("/w"), &tools);
        input.repeat_tool_descriptions = true;
        let main = build_system_prompt(&input).remove(0);
        assert!(main.contains("<tool name=\"read\" internal-name=\"read\" label=\"\">\na &lt;b&gt; &quot;c&quot;\n</tool>"));
    }

    #[test]
    fn 커스텀_프롬프트는_custom_템플릿을_쓰고_프로젝트_블록이_없다() {
        let tools = [spec("read", "d")];
        let mut input = PromptInput::new(Path::new("/w"), &tools);
        input.custom_prompt = Some("너는 도우미다.\n간단히 답하라.".into());
        input.append_prompt = Some("덧붙임\n둘째 줄".into());
        input.system_prompt_customization = Some("사용자 커스터마이즈".into());
        input.context_files = vec![ContextFile { path: "/w/AGENTS.md".into(), content: "ctx".into() }];
        let blocks = build_system_prompt(&input);
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0],
            "사용자 커스터마이즈\n너는 도우미다.\n간단히 답하라.\n덧붙임\n둘째 줄\n<project>\n## Context\n<instructions>\n<file path=\"/w/AGENTS.md\">\nctx\n</file>\n</instructions>\n</project>"
        );
    }

    #[test]
    fn 커스터마이즈는_다른_소스가_이미_포함하면_빠진다() {
        let tools = [spec("read", "d")];
        let mut input = PromptInput::new(Path::new("/w"), &tools);
        input.system_prompt_customization = Some("같은 규칙".into());
        input.append_prompt = Some("앞\n\n같은 규칙\n\n뒤".into());
        let main = build_system_prompt(&input).remove(0);
        assert!(!main.contains("<system-prompt-customization>"));
        input.append_prompt = None;
        let main = build_system_prompt(&input).remove(0);
        assert!(main.contains("<system-prompt-customization>\n같은 규칙\n</system-prompt-customization>"));
    }

    #[test]
    fn 프롬프트_입력_해석은_개행이면_리터럴_파일이면_읽는다() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("p.md");
        write(&f, "파일 본문");
        assert_eq!(resolve_prompt_input(f.to_str().unwrap()).as_deref(), Some("파일 본문"));
        assert_eq!(resolve_prompt_input("없는/파일").as_deref(), Some("없는/파일"));
        assert_eq!(resolve_prompt_input("a\nb").as_deref(), Some("a\nb"));
        assert_eq!(resolve_prompt_input(""), None);
    }

    #[test]
    fn 컨텍스트_파일은_사용자_다음_멀리서_가까이_순서이고_같은_깊이는_native가_이긴다() {
        let tmp = tempfile::tempdir().unwrap();
        // 홈 = tmp/home, cwd = home/a/b/c
        let home = tmp.path().join("home");
        let paths = Paths::with_agent_dir(home.join(".gjc").join("agent"));
        assert_eq!(paths.home(), home.as_path());
        let cwd = home.join("a").join("b").join("c");
        std::fs::create_dir_all(&cwd).unwrap();
        write(&paths.user_agents_md(), "사용자 전역");
        write(&home.join("a").join("AGENTS.md"), "깊이2 agents-md");
        write(&home.join("a").join("b").join("AGENTS.md"), "깊이1 agents-md");
        write(&cwd.join("AGENTS.md"), "깊이0 agents-md");
        // 같은 깊이 0에서 native(.gjc/AGENTS.md)가 agents-md를 이긴다.
        write(&cwd.join(".gjc").join("AGENTS.md"), "깊이0 native");
        let (files, warnings) = discover_context_files_with_warnings(&paths, &cwd);
        assert!(warnings.is_empty());
        let contents: Vec<&str> = files.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(contents, ["사용자 전역", "깊이2 agents-md", "깊이1 agents-md", "깊이0 native"]);
        assert_eq!(files[3].path, cwd.join(".gjc").join("AGENTS.md"));
        assert_eq!(discover_context_files(&paths, &cwd), files);
    }

    #[test]
    fn 컨텍스트_파일_탐색은_홈에서_멈추고_내용_중복은_가까운_것만_남긴다() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let paths = Paths::with_agent_dir(home.join(".gjc").join("agent"));
        let cwd = home.join("p");
        std::fs::create_dir_all(&cwd).unwrap();
        write(&tmp.path().join("AGENTS.md"), "홈 위쪽: 읽으면 안 된다");
        write(&home.join("AGENTS.md"), "같은 내용");
        write(&cwd.join("AGENTS.md"), "같은 내용");
        let files = discover_context_files(&paths, &cwd);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, cwd.join("AGENTS.md"), "마지막(가까운) 항목 유지");
    }

    #[test]
    fn 점으로_시작하는_디렉터리와_큰_파일은_건너뛰고_경고한다() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let paths = Paths::with_agent_dir(home.join(".gjc").join("agent"));
        let cwd = home.join("proj");
        write(&cwd.join("AGENTS.md"), &"x".repeat(MAX_FILE_BYTES + 1));
        let hidden = home.join(".hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        write(&hidden.join("AGENTS.md"), "숨김");
        let (files, warnings) = discover_context_files_with_warnings(&paths, &hidden);
        assert!(files.is_empty());
        assert!(warnings.is_empty());
        let (files, warnings) = discover_context_files_with_warnings(&paths, &cwd);
        assert!(files.is_empty());
        assert_eq!(warnings, [format!("[AGENTS.md] {FILE_LIMIT_WARNING}")]);
    }

    #[test]
    fn 날짜와_시각_재정의_검증() {
        for ok in ["2026-08-19", "2026-08-19 (Wed)", "2024-02-29"] {
            assert!(is_valid_local_date_override(ok), "{ok}");
        }
        for bad in ["2026-08-19 (Mon)", "2026-02-30", "2026-8-19", "2026-08-19 (wed)", "x", "2026-08-19 (Wed"] {
            assert!(!is_valid_local_date_override(bad), "{bad}");
        }
        assert!(is_valid_local_time_override("21:04 UTC+09:00 (Asia/Seoul)"));
        assert!(is_valid_local_time_override("00:00 UTC-03:30 (America/Argentina/Buenos_Aires)"));
        for bad in ["24:00 UTC+09:00 (Asia/Seoul)", "21:04 UTC+09:00", "21:04 UTC+9:00 (A/B)", "21:04 UTC+09:00 ()", "21:04 +09:00 (A)"] {
            assert!(!is_valid_local_time_override(bad), "{bad}");
        }
    }

    #[test]
    fn 휘발_컨텍스트는_트리와_날짜를_렌더한다() {
        let now = chrono::Local.with_ymd_and_hms(2026, 11, 10, 20, 25, 0).unwrap();
        let input = VolatileInput {
            cwd: Path::new("/home/u/tmp"),
            home: Some(Path::new("/home/u")),
            workspace_tree: Some("- a/\n  - b <x>"),
            tree_truncated: true,
            date: Some("2026-11-10 (Tue)"),
            local_time: Some("20:25 UTC+09:00 (Asia/Seoul)"),
        };
        let out = build_volatile_project_context(&input, now);
        assert!(out.starts_with("<system-reminder>\n<workspace-tree>\nWorking directory layout (sorted by mtime, recent first; depth ≤ 3):\n- a/\n  - b &lt;x&gt;\n(some entries elided"));
        assert!(out.contains("</workspace-tree>\nToday is 2026-11-10 (Tue), the local time is 20:25 UTC+09:00 (Asia/Seoul), and the current working directory is '~/tmp'."));
        assert!(out.ends_with("</system-reminder>"));
        // 잘못된 재정의는 무시하고 호스트 시각을 쓴다.
        let bad = VolatileInput { date: Some("nope"), local_time: Some("nope"), ..input.clone() };
        let out = build_volatile_project_context(&bad, now);
        assert!(out.contains("Today is 2026-11-10 ("), "{out}");
        assert!(!out.contains("nope"));
        // 트리가 없으면 구역 생략.
        let none = VolatileInput { workspace_tree: None, ..input };
        assert!(!build_volatile_project_context(&none, now).contains("<workspace-tree>"));
    }
    #[test]
    fn lspci에서_외장_gpu를_고르고_bmc는_건너뛴다() {
        let out = "00:02.0 VGA compatible controller: Intel Corporation UHD 630\n03:00.0 VGA compatible controller: ASPEED Technology, Inc. ASPEED Graphics Family\n01:00.0 VGA compatible controller: NVIDIA Corporation TU117GL [T600] (rev a1)\n00:1f.3 Audio device: Intel\n";
        assert_eq!(pick_gpu(out).as_deref(), Some("00.0 VGA compatible controller: NVIDIA Corporation TU117GL [T600] (rev a1)"));
        assert_eq!(pick_gpu("00:1f.3 Audio device: Intel\n"), None);
    }

    #[test]
    fn 도구_이름은_와이어_이름이_있으면_그것으로_나온다() {
        let mut edit = spec("edit", "d");
        edit.custom_wire_name = Some("apply_patch".into());
        let tools = [spec("read", "d"), edit];
        let mut input = PromptInput::new(Path::new("/w"), &tools);
        input.tool_labels = vec![("edit".into(), "Edit".into())];
        let main = &build_system_prompt(&input)[0];
        assert!(main.contains("- Edit: `apply_patch`"), "{main}");
        assert!(main.contains("- Surgical text edits → `apply_patch`."));
        assert!(main.contains("- File/dir reads → `read`."));
    }
}
