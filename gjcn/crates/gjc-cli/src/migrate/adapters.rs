//! 출처 어댑터(원본 `migrate/adapters/{index,claude-code,codex,opencode}.ts`와 `skill-normalizer.ts`).
//!
//! 어댑터는 아무것에도 접속하지 않고 파일만 읽는다. Claude Code는 홈(또는 프로젝트) 뿌리 아래에서 심볼릭 링크를 따르지 않고 읽는다.

use std::os::unix::fs::OpenOptionsExt;

use serde_json::{Map, Value};
use unicode_normalization::UnicodeNormalization;

use super::{
    AdapterResult, AgentCandidate, CommandCandidate, Diagnostic, HookCandidate, InstructionCandidate, ItemType, ManualAction, McpCandidate, SkillCandidate, Source, Status,
    basename, hook_module, io_message, is_enoent, join, relative, resolve,
};

/// JS `String.prototype.trim`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// 읽기 실패: 원래 io 오류(ENOENT 판정용)이거나 안전 검사 실패.
enum ReadError {
    Io(String, bool),
    Unsafe(String),
}

impl ReadError {
    fn message(&self) -> &str {
        match self {
            ReadError::Io(m, _) | ReadError::Unsafe(m) => m,
        }
    }
    fn is_enoent(&self) -> bool {
        matches!(self, ReadError::Io(_, true))
    }
}

fn io_err(e: std::io::Error, syscall: &str, path: &str) -> ReadError {
    let enoent = is_enoent(&e);
    ReadError::Io(io_message(&e, syscall, path), enoent)
}

/// 원본 `migrateSourceInsideRoot`.
fn inside_root(root: &str, target: &str) -> bool {
    let rel = relative(root, target);
    rel != ".." && !rel.starts_with("../") && !rel.starts_with('/')
}

#[derive(PartialEq)]
enum Kind {
    File,
    Dir,
}

/// 원본 `locateSource`: 뿌리 아래의 경로를 심볼릭 링크를 따르지 않고 확인한다.
fn locate(target: &str, root: &str, kind: Kind) -> Result<String, ReadError> {
    let resolved = resolve(target);
    if !inside_root(root, &resolved) {
        return Err(ReadError::Unsafe(format!("source escapes root: {resolved}")));
    }
    let rel = relative(root, &resolved);
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    let mut current = resolve(root);
    if parts.is_empty() {
        if kind == Kind::Dir {
            return Ok(current);
        }
        return Err(ReadError::Unsafe(format!("source is not a regular file: {resolved}")));
    }
    for (i, part) in parts.iter().enumerate() {
        current = join(&current, &[part]);
        let meta = std::fs::symlink_metadata(&current).map_err(|e| io_err(e, "lstat", &current))?;
        if meta.file_type().is_symlink() {
            return Err(ReadError::Unsafe(format!("refusing to follow symlink: {current}")));
        }
        let last = i == parts.len() - 1;
        if !last && !meta.is_dir() {
            return Err(ReadError::Unsafe(format!("source ancestor is not a real directory: {current}")));
        }
        if last && kind == Kind::File && !meta.is_file() {
            return Err(ReadError::Unsafe(format!("source is not a regular file: {current}")));
        }
        if last && kind == Kind::Dir && !meta.is_dir() {
            return Err(ReadError::Unsafe(format!("source is not a real directory: {current}")));
        }
    }
    Ok(current)
}

/// 원본 `readRegularSource`.
fn read_regular(path: &str, root: Option<&str>) -> Result<String, ReadError> {
    let Some(root) = root else {
        let bytes = std::fs::read(path).map_err(|e| io_err(e, if e_is_dir(path) { "read" } else { "open" }, path))?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    };
    let open_path = locate(path, root, Kind::File)?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&open_path)
        .map_err(|e| io_err(e, "open", &open_path))?;
    let meta = file.metadata().map_err(|e| io_err(e, "fstat", &open_path))?;
    if !meta.is_file() {
        return Err(ReadError::Unsafe(format!("source is not a regular file: {open_path}")));
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut &file, &mut bytes).map_err(|e| io_err(e, "read", &open_path))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn e_is_dir(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_dir())
}

fn read_diag(err: &ReadError, path: &str, source: Source, absent: String) -> Diagnostic {
    if err.is_enoent() {
        return Diagnostic { source, status: Status::SkippedAbsentSource, message: absent };
    }
    Diagnostic { source, status: Status::FailedIo, message: format!("failed to read {path}: {}", err.message()) }
}

/// 원본 `readSourceText`.
fn read_source_text(path: &str, source: Source, ty: ItemType, root: Option<&str>) -> Result<String, Diagnostic> {
    read_regular(path, root).map_err(|e| read_diag(&e, path, source, format!("no {} config at {path}", ty.id())))
}

enum Optional {
    Data(Map<String, Value>),
    Diag(Diagnostic),
    Absent,
}

/// 원본 `readOptionalJson`.
fn read_optional_json(path: &str, source: Source, ty: ItemType, root: Option<&str>) -> Optional {
    match read_regular(path, root) {
        Ok(text) => match parse_source_json(&text, path, source) {
            Ok(d) => Optional::Data(d),
            Err(d) => Optional::Diag(d),
        },
        Err(e) if e.is_enoent() => Optional::Absent,
        Err(e) => Optional::Diag(read_diag(&e, path, source, format!("no {} config at {path}", ty.id()))),
    }
}

/// 원본 `parseSourceJson`. 배열도 JS에서는 객체라 통과한다(키는 없다).
fn parse_source_json(text: &str, path: &str, source: Source) -> Result<Map<String, Value>, Diagnostic> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(Value::Array(_)) => Ok(Map::new()),
        Ok(_) => Err(Diagnostic { source, status: Status::FailedInvalidSource, message: format!("{path} is not a JSON object") }),
        Err(e) => Err(Diagnostic {
            source,
            status: Status::FailedInvalidSource,
            message: format!("invalid JSON in {path}: JSON Parse error: {}", crate::subcmd::mcp_store::json_parse_message(text, &e)),
        }),
    }
}

/// `readdir(dir, {withFileTypes:true})` 한 항목.
struct Entry {
    name: String,
    is_file: bool,
    is_dir: bool,
}

fn read_dir(dir: &str) -> Result<Vec<Entry>, ReadError> {
    let rd = std::fs::read_dir(dir).map_err(|e| io_err(e, "scandir", dir))?;
    let mut out = Vec::new();
    for ent in rd {
        let ent = ent.map_err(|e| io_err(e, "scandir", dir))?;
        let Ok(ft) = ent.file_type() else { continue };
        out.push(Entry { name: ent.file_name().to_string_lossy().into_owned(), is_file: ft.is_file(), is_dir: ft.is_dir() });
    }
    Ok(out)
}

/// JS 기본 `sort()`(UTF-16 단위 비교).
fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// 원본 `collectInstructionFile`.
fn collect_instruction(path: &str, source: Source, root: Option<&str>, out: &mut AdapterResult) {
    match read_source_text(path, source, ItemType::Instruction, root) {
        Ok(text) => out.instructions.push(InstructionCandidate { source, name: basename(path), content: text }),
        Err(d) => out.diagnostics.push(d),
    }
}

// ── 스킬 정규화(원본 `skill-normalizer.ts`) ────────────────────────────────────

/// 원본 `slugify`: NFKD → `[^\w\s-]` 제거 → trim → 소문자 → 공백·밑줄을 `-`로 → `-` 겹침 접기 → 양끝 `-` 제거.
pub fn slugify(name: &str) -> String {
    let decomposed: String = name.nfkd().collect();
    let kept: String = decomposed.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || is_js_space(*c)).collect();
    let lowered = js_trim(&kept).to_lowercase();
    let mut out = String::new();
    let mut prev_dash = false;
    for c in lowered.chars() {
        let mapped = if is_js_space(c) || c == '_' || c == '-' { '-' } else { c };
        if mapped == '-' {
            if !prev_dash {
                out.push('-');
            }
            prev_dash = true;
        } else {
            out.push(mapped);
            prev_dash = false;
        }
    }
    out.trim_matches('-').to_string()
}

fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn first_non_empty_line(body: &str) -> Option<String> {
    for raw in body.split('\n') {
        let stripped = raw.trim_start_matches('#');
        let stripped = if stripped.len() < raw.len() { stripped.trim_start_matches(is_js_space) } else { raw };
        let line = js_trim(stripped);
        if !line.is_empty() {
            return Some(line.to_string());
        }
    }
    None
}

/// 원본 `normalizeSkill`. 오류는 쓸 수 있는 이름을 못 만들 때뿐이다.
pub fn normalize_skill(raw_name: &str, content: &str) -> Result<(String, String, Vec<String>), String> {
    let mut warnings = Vec::new();
    let parsed = gjc_tools::skill::frontmatter::parse_frontmatter(content);
    let fm = parsed.frontmatter;
    let fm_name = fm.get("name").and_then(Value::as_str);
    let source_name = match fm_name {
        Some(n) if !js_trim(n).is_empty() => n,
        _ => raw_name,
    };
    let slug = slugify(source_name);
    if slug.is_empty() {
        return Err(format!("cannot derive a valid slug from skill name \"{raw_name}\""));
    }
    if slugify(raw_name) != slug && fm_name.is_some() {
        warnings.push(format!("renamed skill \"{raw_name}\" to slug \"{slug}\""));
    }
    let mut description = fm.get("description").and_then(Value::as_str).map(|d| js_trim(d).to_string()).unwrap_or_default();
    if description.is_empty() {
        description = first_non_empty_line(&parsed.body).unwrap_or_else(|| format!("Imported {slug} skill."));
        warnings.push(format!("synthesized description for skill \"{slug}\""));
    }
    // `{ description, ...rest }`: rest는 JS 객체 순서(정수 키가 먼저)로 펼쳐진다. 정수 키는 펼침에서도 앞에 선다.
    let mut out = Map::new();
    out.insert("description".into(), Value::String(description));
    for (k, v) in super::yaml::js_key_order(&fm) {
        if k != "name" && k != "description" {
            out.insert(k.clone(), v.clone());
        }
    }
    let yaml = super::yaml::stringify(&Value::Object(out));
    Ok((slug, format!("---\n{}\n---\n\n{}\n", yaml.trim_end(), js_trim(&parsed.body)), warnings))
}

// ── 모음 함수들 ────────────────────────────────────────────────────────────

/// 원본 `collectSkillDir`.
fn collect_skill_dir(dir: &str, source: Source, root: Option<&str>, out: &mut AdapterResult) {
    let listed = (|| {
        if let Some(root) = root {
            locate(dir, root, Kind::Dir)?;
        }
        read_dir(dir)
    })();
    let mut names: Vec<String> = match listed {
        Ok(entries) => entries.into_iter().filter(|e| e.is_dir).map(|e| e.name).collect(),
        Err(e) => {
            out.diagnostics.push(if e.is_enoent() {
                Diagnostic { source, status: Status::SkippedAbsentSource, message: format!("no skills dir at {dir}") }
            } else {
                Diagnostic { source, status: Status::FailedIo, message: format!("failed to read {dir}: {}", e.message()) }
            });
            return;
        }
    };
    names.sort_by(|a, b| utf16_cmp(a, b));
    for name in names {
        let skill_file = format!("{dir}/{name}/SKILL.md");
        match read_source_text(&skill_file, source, ItemType::Skill, root) {
            Err(d) => {
                if d.status != Status::SkippedAbsentSource {
                    out.diagnostics.push(d);
                }
            }
            Ok(text) => push_skill(&name, &text, source, &skill_file, "failed to normalize skill", out),
        }
    }
}

fn push_skill(raw_name: &str, text: &str, source: Source, file: &str, prefix: &str, out: &mut AdapterResult) {
    match normalize_skill(raw_name, text) {
        Ok((slug, content, warnings)) => out.skills.push(SkillCandidate { source, slug, content, warnings }),
        Err(e) => out.diagnostics.push(Diagnostic { source, status: Status::FailedInvalidSource, message: format!("{prefix} {file}: {e}") }),
    }
}

/// 원본 `collectMarkdownPrompts`(OpenCode commands → 스킬).
fn collect_markdown_prompts(dir: &str, source: Source, out: &mut AdapterResult) {
    let mut files: Vec<String> = match read_dir(dir) {
        Ok(entries) => entries.into_iter().filter(|e| e.is_file && e.name.ends_with(".md")).map(|e| e.name).collect(),
        Err(e) => {
            out.diagnostics.push(if e.is_enoent() {
                Diagnostic { source, status: Status::SkippedAbsentSource, message: format!("no prompts dir at {dir}") }
            } else {
                Diagnostic { source, status: Status::FailedIo, message: format!("failed to read {dir}: {}", e.message()) }
            });
            return;
        }
    };
    files.sort_by(|a, b| utf16_cmp(a, b));
    for file in files {
        let prompt_file = format!("{dir}/{file}");
        match read_source_text(&prompt_file, source, ItemType::Skill, None) {
            Err(d) => out.diagnostics.push(d),
            Ok(text) => push_skill(file.strip_suffix(".md").unwrap_or(&file), &text, source, &prompt_file, "failed to convert prompt", out),
        }
    }
}

/// 원본 `collectSkillTree`(OpenCode): 아래 모든 `SKILL.md`. 하위 폴더는 readdir 순서대로 내려간다.
fn collect_skill_tree(root: &str, source: Source, out: &mut AdapterResult) {
    fn walk(dir: &str, source: Source, out: &mut AdapterResult) {
        let entries = match read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.is_enoent() => return,
            Err(e) => {
                out.diagnostics.push(Diagnostic { source, status: Status::FailedIo, message: format!("failed to read {dir}: {}", e.message()) });
                return;
            }
        };
        if entries.iter().any(|e| e.is_file && e.name == "SKILL.md") {
            let skill_file = format!("{dir}/SKILL.md");
            match read_source_text(&skill_file, source, ItemType::Skill, None) {
                Err(d) => {
                    if d.status != Status::SkippedAbsentSource {
                        out.diagnostics.push(d);
                    }
                }
                Ok(text) => {
                    let raw_name = dir.rsplit('/').next().unwrap_or(dir);
                    push_skill(raw_name, &text, source, &skill_file, "failed to normalize skill", out);
                }
            }
        }
        for e in &entries {
            if e.is_dir {
                walk(&format!("{dir}/{}", e.name), source, out);
            }
        }
    }
    match std::fs::read_dir(root) {
        Ok(_) => walk(root, source, out),
        Err(e) => {
            let enoent = is_enoent(&e);
            out.diagnostics.push(if enoent {
                Diagnostic { source, status: Status::SkippedAbsentSource, message: format!("no skills dir at {root}") }
            } else {
                Diagnostic { source, status: Status::FailedIo, message: format!("failed to read {root}: {}", io_message(&e, "scandir", root)) }
            });
        }
    }
}

fn valid_segment(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// 원본 `collectMarkdownCommands`. 하위 폴더 이름은 `:`로 잇는다.
fn collect_markdown_commands(dir: &str, source: Source, recursive: bool, root: Option<&str>) -> (Vec<CommandCandidate>, Vec<Diagnostic>) {
    let mut cands = Vec::new();
    let mut diags = Vec::new();
    #[allow(clippy::too_many_arguments)]
    fn walk(current: &str, parents: &[String], listing_root: bool, dir: &str, source: Source, recursive: bool, root: Option<&str>, cands: &mut Vec<CommandCandidate>, diags: &mut Vec<Diagnostic>) {
        if listing_root
            && let Some(root) = root
            && let Err(e) = locate(current, root, Kind::Dir)
        {
            diags.push(read_diag(&e, dir, source, format!("no commands dir at {dir}")));
            return;
        }
        let mut entries = match read_dir(current) {
            Ok(e) => e,
            Err(e) => {
                if listing_root && e.is_enoent() {
                    diags.push(Diagnostic { source, status: Status::SkippedAbsentSource, message: format!("no commands dir at {dir}") });
                } else if !e.is_enoent() {
                    diags.push(Diagnostic { source, status: Status::FailedIo, message: format!("failed to read {current}: {}", e.message()) });
                }
                return;
            }
        };
        entries.sort_by(|a, b| gjc_tools::recipe_runners::locale_compare(&a.name, &b.name));
        for e in entries {
            if e.name.starts_with('.') {
                continue;
            }
            let entry_path = join(current, &[&e.name]);
            if e.is_dir {
                if recursive {
                    let mut next = parents.to_vec();
                    next.push(e.name.clone());
                    walk(&entry_path, &next, false, dir, source, recursive, root, cands, diags);
                }
                continue;
            }
            if !e.is_file || !e.name.ends_with(".md") {
                continue;
            }
            let mut parts = parents.to_vec();
            parts.push(e.name[..e.name.len() - 3].to_string());
            if !parts.iter().all(|p| valid_segment(p)) {
                diags.push(Diagnostic {
                    source,
                    status: Status::FailedInvalidSource,
                    message: format!("unsupported slash-command path {}; names must use letters, numbers, dots, underscores, or hyphens", relative(dir, &entry_path)),
                });
                continue;
            }
            match read_source_text(&entry_path, source, ItemType::Command, root) {
                Err(d) => diags.push(d),
                Ok(text) => cands.push(CommandCandidate { source, name: parts.join(":"), content: text }),
            }
        }
    }
    walk(dir, &[], true, dir, source, recursive, root, &mut cands, &mut diags);
    (cands, diags)
}

/// 원본 `AGENT_TOOL_EQUIVALENTS`.
fn agent_tool_equivalent(key: &str) -> Option<Option<&'static str>> {
    Some(match key {
        "read" => Some("read"),
        "write" | "edit" | "multiedit" => Some("edit"),
        "bash" => Some("bash"),
        "grep" => Some("grep"),
        "glob" => Some("glob"),
        "task" | "agent" => Some("task"),
        "webfetch" | "websearch" => Some("web_search"),
        "notebookedit" | "bashoutput" | "killbash" | "ls" | "todowrite" | "todoread" | "exitplanmode" => None,
        _ => return None,
    })
}

fn imported_agent_tools(raw: Option<&Value>, warnings: &mut Vec<String>) -> Option<Vec<String>> {
    let list: Vec<String> = match raw {
        Some(Value::String(s)) => s.split(',').map(str::to_string).collect(),
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => Vec::new(),
    };
    let mut mapped: Vec<String> = Vec::new();
    for entry in list {
        let key = js_trim(&entry).to_lowercase();
        if key.is_empty() {
            continue;
        }
        match agent_tool_equivalent(&key) {
            None => warnings.push(format!("dropped unsupported agent tool \"{}\"", js_trim(&entry))),
            Some(None) => warnings.push(format!("dropped agent tool \"{}\" (no GJC equivalent)", js_trim(&entry))),
            Some(Some(eq)) => {
                if !mapped.iter().any(|m| m == eq) {
                    mapped.push(eq.to_string());
                }
            }
        }
    }
    (!mapped.is_empty()).then_some(mapped)
}

/// 원본 `collectMarkdownAgents`.
fn collect_markdown_agents(dir: &str, source: Source, root: Option<&str>, out: &mut AdapterResult) {
    if let Some(root) = root
        && let Err(e) = locate(dir, root, Kind::Dir)
    {
        out.diagnostics.push(read_diag(&e, dir, source, format!("no agents dir at {dir}")));
        return;
    }
    let mut entries = match read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            out.diagnostics.push(if e.is_enoent() {
                Diagnostic { source, status: Status::SkippedAbsentSource, message: format!("no agents dir at {dir}") }
            } else {
                Diagnostic { source, status: Status::FailedIo, message: format!("failed to read {dir}: {}", e.message()) }
            });
            return;
        }
    };
    entries.sort_by(|a, b| gjc_tools::recipe_runners::locale_compare(&a.name, &b.name));
    for e in entries {
        if e.name.starts_with('.') || !e.is_file || !e.name.ends_with(".md") {
            continue;
        }
        let entry_path = join(dir, &[&e.name]);
        let text = match read_source_text(&entry_path, source, ItemType::Agent, root) {
            Ok(t) => t,
            Err(d) => {
                out.diagnostics.push(d);
                continue;
            }
        };
        let mut warnings = Vec::new();
        let parsed = gjc_tools::skill::frontmatter::parse_frontmatter(&text);
        let fm = &parsed.frontmatter;
        let raw_name = match fm.get("name") {
            Some(Value::String(n)) => js_trim(n).to_string(),
            _ => e.name[..e.name.len() - 3].to_string(),
        };
        let description = fm.get("description").and_then(Value::as_str).map(|d| js_trim(d).to_string()).unwrap_or_default();
        if !valid_segment(&raw_name) {
            out.diagnostics.push(Diagnostic {
                source,
                status: Status::FailedInvalidSource,
                message: format!("unsupported agent name \"{raw_name}\" in {}; names must use letters, numbers, dots, underscores, or hyphens", e.name),
            });
            continue;
        }
        if description.is_empty() || js_trim(&parsed.body).is_empty() {
            out.diagnostics.push(Diagnostic {
                source,
                status: Status::FailedInvalidSource,
                message: format!("agent {} needs both a description and a prompt body", e.name),
            });
            continue;
        }
        let tools = imported_agent_tools(fm.get("tools"), &mut warnings);
        let mut normalized = Map::new();
        normalized.insert("name".into(), Value::String(raw_name.clone()));
        normalized.insert("description".into(), Value::String(description));
        if let Some(tools) = tools {
            normalized.insert("tools".into(), Value::Array(tools.into_iter().map(Value::String).collect()));
        }
        let yaml = super::yaml::stringify(&Value::Object(normalized));
        out.agents.push(AgentCandidate { source, name: raw_name, content: format!("---\n{}\n---\n\n{}\n", yaml.trim_end(), js_trim(&parsed.body)), warnings });
    }
}

// ── Claude Code ────────────────────────────────────────────────────────────

fn list_keys(keys: &[String]) -> String {
    const MAX: usize = 8;
    if keys.len() <= MAX {
        return keys.join(", ");
    }
    format!("{}, +{} more", keys[..MAX].join(", "), keys.len() - MAX)
}

fn string_count(v: Option<&Value>) -> usize {
    v.and_then(Value::as_array).map_or(0, |a| a.iter().filter(|x| x.is_string()).count())
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

/// 원본 `collectHookCommands`.
fn collect_hook_commands(hooks: &Map<String, Value>, source: Source) -> Vec<HookCandidate> {
    let mut out = Vec::new();
    for (event, matchers) in super::yaml::js_key_order(hooks) {
        let Some(matchers) = matchers.as_array() else { continue };
        for m in matchers {
            let Some(rec) = m.as_object() else { continue };
            let matcher = rec.get("matcher").and_then(Value::as_str).map(|s| js_trim(s).to_string()).unwrap_or_default();
            let Some(inner) = rec.get("hooks").and_then(Value::as_array) else { continue };
            for hook in inner {
                let Some(command) = hook.as_object().and_then(|h| h.get("command")).and_then(Value::as_str) else { continue };
                if js_trim(command).is_empty() {
                    continue;
                }
                out.push(HookCandidate { source, event: event.clone(), matcher: (!matcher.is_empty()).then(|| matcher.clone()), command: command.to_string() });
            }
        }
    }
    out
}

/// 원본 `describeSettings`.
fn describe_settings(data: &Map<String, Value>, label: &str) -> Vec<ManualAction> {
    let source = Source::ClaudeCode;
    let mut actions = Vec::new();
    if let Some(Value::Object(hooks)) = data.get("hooks") {
        let mut by_event: Vec<(String, usize)> = Vec::new();
        for c in collect_hook_commands(hooks, source) {
            if hook_module::is_supported(&c.event) {
                continue;
            }
            match by_event.iter_mut().find(|(e, _)| *e == c.event) {
                Some((_, n)) => *n += 1,
                None => by_event.push((c.event, 1)),
            }
        }
        by_event.sort_by(|a, b| gjc_tools::recipe_runners::locale_compare(&a.0, &b.0));
        for (event, n) in by_event {
            actions.push(ManualAction {
                source,
                area: format!("{label}: hooks.{event}"),
                detail: format!(
                    "{n} shell command{} run on {event}, which has no faithful gjc equivalent; port {} by hand to a .gjc/hooks module. Importable events: {}.",
                    plural(n),
                    if n == 1 { "it" } else { "them" },
                    hook_module::SUPPORTED.join(", ")
                ),
            });
        }
    }
    if let Some(Value::String(model)) = data.get("model")
        && !js_trim(model).is_empty()
    {
        actions.push(ManualAction {
            source,
            area: format!("{label}: model"),
            detail: format!("model \"{model}\" is provider-specific and was not imported; select it with gjc config or --model."),
        });
    }
    if let Some(Value::Object(p)) = data.get("permissions") {
        let (allow, deny, ask) = (string_count(p.get("allow")), string_count(p.get("deny")), string_count(p.get("ask")));
        if allow + deny + ask > 0 {
            actions.push(ManualAction {
                source,
                area: format!("{label}: permissions"),
                detail: format!(
                    "{allow} allow, {deny} deny, {ask} ask rule{} have no gjc equivalent and were not imported; re-express the approvals you still need in gjc's tool settings.{}",
                    plural(allow + deny + ask),
                    if deny > 0 { " Deny rules are the security-relevant ones — review them first." } else { "" }
                ),
            });
        }
    }
    if let Some(Value::Object(env)) = data.get("env") {
        let mut keys: Vec<String> = super::yaml::js_key_order(env).into_iter().map(|(k, _)| k.clone()).collect();
        keys.sort_by(|a, b| utf16_cmp(a, b));
        if !keys.is_empty() {
            actions.push(ManualAction {
                source,
                area: format!("{label}: env"),
                detail: format!(
                    "{} variable{} ({}) were not imported and their values were not read; export them in your shell or project environment instead.",
                    keys.len(),
                    plural(keys.len()),
                    list_keys(&keys)
                ),
            });
        }
    }
    actions
}

fn push_mcp_servers(servers: Option<&Value>, source: Source, out: &mut AdapterResult) {
    if let Some(Value::Object(servers)) = servers {
        for (name, raw) in super::yaml::js_key_order(servers) {
            out.mcp.push(McpCandidate { source, name: name.clone(), raw: raw.clone() });
        }
    }
}

fn claude_code(home: &str, cwd: &str, project: bool) -> AdapterResult {
    let source = Source::ClaudeCode;
    let mut out = AdapterResult::default();
    let config_path = join(home, &[".claude.json"]);
    let source_root = if project { cwd } else { home };
    match read_source_text(&config_path, source, ItemType::Mcp, Some(home)) {
        Err(d) => out.diagnostics.push(d),
        Ok(text) => match parse_source_json(&text, &config_path, source) {
            Err(d) => out.diagnostics.push(d),
            Ok(data) => push_mcp_servers(data.get("mcpServers"), source, &mut out),
        },
    }
    collect_skill_dir(&join(home, &[".claude", "skills"]), source, Some(home), &mut out);
    let base = if project { cwd } else { home };
    let (cmds, diags) = collect_markdown_commands(&join(base, &[".claude", "commands"]), source, true, Some(source_root));
    out.commands.extend(cmds);
    out.diagnostics.extend(diags);
    collect_markdown_agents(&join(base, &[".claude", "agents"]), source, Some(source_root), &mut out);
    let instructions = if project { join(cwd, &["CLAUDE.md"]) } else { join(home, &[".claude", "CLAUDE.md"]) };
    collect_instruction(&instructions, source, Some(source_root), &mut out);
    let settings_files = if project {
        vec![join(cwd, &[".claude", "settings.json"]), join(cwd, &[".claude", "settings.local.json"])]
    } else {
        vec![join(home, &[".claude", "settings.json"])]
    };
    for file in settings_files {
        match read_optional_json(&file, source, ItemType::Source, Some(source_root)) {
            Optional::Absent => {}
            Optional::Diag(d) => out.diagnostics.push(d),
            Optional::Data(data) => {
                if let Some(Value::Object(hooks)) = data.get("hooks") {
                    out.hooks.extend(collect_hook_commands(hooks, source));
                }
                out.manual.extend(describe_settings(&data, &basename(&file)));
            }
        }
    }
    out
}

// ── Codex ──────────────────────────────────────────────────────────────────

fn describe_codex_settings(data: &Map<String, Value>) -> Vec<ManualAction> {
    let source = Source::Codex;
    let mut actions = Vec::new();
    if let Some(Value::String(model)) = data.get("model")
        && !js_trim(model).is_empty()
    {
        actions.push(ManualAction {
            source,
            area: "config.toml: model".into(),
            detail: format!("model \"{model}\" is provider-specific and was not imported; select it with gjc config or --model."),
        });
    }
    for key in ["approval_policy", "sandbox_mode"] {
        if let Some(Value::String(value)) = data.get(key)
            && !js_trim(value).is_empty()
        {
            actions.push(ManualAction {
                source,
                area: format!("config.toml: {key}"),
                detail: format!("\"{value}\" has no gjc equivalent and was not imported; review gjc's tool approval and sandbox settings."),
            });
        }
    }
    if let Some(Value::Object(policy)) = data.get("shell_environment_policy") {
        let mut set_keys: Vec<String> = match policy.get("set") {
            Some(Value::Object(m)) => super::yaml::js_key_order(m).into_iter().map(|(k, _)| k.clone()).collect(),
            Some(Value::Array(a)) => (0..a.len()).map(|i| i.to_string()).collect(),
            Some(Value::String(s)) => (0..s.encode_utf16().count()).map(|i| i.to_string()).collect(),
            _ => Vec::new(),
        };
        set_keys.sort_by(|a, b| utf16_cmp(a, b));
        let mut unset_keys: Vec<String> = policy.get("unset").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        unset_keys.sort_by(|a, b| utf16_cmp(a, b));
        if !set_keys.is_empty() || !unset_keys.is_empty() {
            let mut parts = Vec::new();
            if !set_keys.is_empty() {
                parts.push(format!("sets {}", set_keys.join(", ")));
            }
            if !unset_keys.is_empty() {
                parts.push(format!("unsets {}", unset_keys.join(", ")));
            }
            actions.push(ManualAction {
                source,
                area: "config.toml: shell_environment_policy".into(),
                detail: format!("shell_environment_policy {}; variable names were reported without values and nothing was imported.", parts.join(" and ")),
            });
        }
    }
    actions
}

pub(crate) fn toml_to_json(v: toml::Value) -> Value {
    match v {
        toml::Value::String(s) => Value::String(s),
        toml::Value::Integer(i) => Value::from(i),
        toml::Value::Float(f) => serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null),
        toml::Value::Boolean(b) => Value::Bool(b),
        toml::Value::Datetime(d) => Value::String(d.to_string()),
        toml::Value::Array(a) => Value::Array(a.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(t) => Value::Object(t.into_iter().map(|(k, v)| (k, toml_to_json(v))).collect()),
    }
}

fn codex(home: &str, project: bool) -> AdapterResult {
    let source = Source::Codex;
    let mut out = AdapterResult::default();
    let config_path = join(home, &[".codex", "config.toml"]);
    match read_source_text(&config_path, source, ItemType::Mcp, None) {
        Err(d) => out.diagnostics.push(d),
        Ok(text) => match text.parse::<toml::Table>() {
            Err(e) => out.diagnostics.push(Diagnostic {
                source,
                status: Status::FailedInvalidSource,
                message: format!("invalid TOML in {config_path}: {}", e.message()),
            }),
            Ok(table) => {
                let data = match toml_to_json(toml::Value::Table(table)) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                };
                push_mcp_servers(data.get("mcp_servers"), source, &mut out);
                out.manual.extend(describe_codex_settings(&data));
            }
        },
    }
    let (cmds, diags) = collect_markdown_commands(&join(home, &[".codex", "prompts"]), source, false, None);
    out.commands.extend(cmds.into_iter().map(|c| CommandCandidate { name: format!("prompts:{}", c.name), ..c }));
    out.diagnostics.extend(diags);
    if !project {
        collect_instruction(&join(home, &[".codex", "AGENTS.md"]), source, None, &mut out);
    }
    out
}

// ── OpenCode ───────────────────────────────────────────────────────────────

fn opencode(home: &str) -> AdapterResult {
    let source = Source::Opencode;
    let mut out = AdapterResult::default();
    let base = join(home, &[".config", "opencode"]);
    let config_path = join(&base, &["opencode.json"]);
    match read_source_text(&config_path, source, ItemType::Mcp, None) {
        Err(d) => out.diagnostics.push(d),
        Ok(text) => match parse_source_json(&text, &config_path, source) {
            Err(d) => out.diagnostics.push(d),
            Ok(data) => push_mcp_servers(data.get("mcp"), source, &mut out),
        },
    }
    collect_skill_tree(&join(&base, &["skills"]), source, &mut out);
    collect_markdown_prompts(&join(&base, &["commands"]), source, &mut out);
    out
}

/// 원본 `getAdapter(source).collect(...)`.
pub fn collect(source: Source, home: &str, cwd: &str, project: bool) -> AdapterResult {
    match source {
        Source::ClaudeCode => claude_code(home, cwd, project),
        Source::Codex => codex(home, project),
        Source::Opencode => opencode(home),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify는_원본_규칙을_따른다() {
        assert_eq!(slugify("My Skill_Name!!"), "my-skill-name");
        assert_eq!(slugify("  --Café  Résumé-- "), "cafe-resume");
        assert_eq!(slugify("한글"), "");
        assert_eq!(slugify("a__b  c"), "a-b-c");
    }

    #[test]
    fn 스킬_정규화는_이름을_버리고_설명을_채운다() {
        let (slug, content, warnings) = normalize_skill("dir", "---\nname: Fancy Tool\nallowed-tools: [Read]\n---\n# Title\n\nbody\n").unwrap();
        assert_eq!(slug, "fancy-tool");
        assert_eq!(content, "---\n{description: Title,allowedTools: [Read]}\n---\n\n# Title\n\nbody\n");
        assert_eq!(warnings, vec!["renamed skill \"dir\" to slug \"fancy-tool\"", "synthesized description for skill \"fancy-tool\""]);
        assert!(normalize_skill("!!!", "body").is_err());
    }
}
