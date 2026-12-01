//! 파일 기반 슬래시 명령과 프롬프트 템플릿(원본 `extensibility/slash-commands.ts`의 `loadSlashCommands`·`expandSlashCommand`,
//! `config/prompt-templates.ts`의 `loadPromptTemplates`·`expandPromptTemplate`, `utils/command-args.ts`).
//!
//! 명령 제공자(우선순위 순, 같은 이름은 먼저 든 쪽이 이긴다):
//! - native(100): `<cwd>/.gjc/commands`(프로젝트)·`<agentDir>/commands`(사용자), 하위 폴더까지. 이름은 상대 경로의 `/`를 `:`로.
//! - agents(70): 조상마다 `.agent/commands`·`.agents/commands`(홈 자체는 빼고), `~/.agent(s)/commands`.
//! - opencode(55): `~/.config/opencode/commands`·`<cwd>/.opencode/commands`. 앞머리 `name`이 이름을 바꾼다.
//!   설정 `commands.enableOpencodeUser`·`commands.enableOpencodeProject`(기본 켬)로 끈다.
//! - 내장 `init`(`prompts/agents/init.md`): 같은 이름이 없을 때만.
//!
//! 원본과 다른 점: Claude 플러그인(`~/.claude/plugins`의 `commands/`) 제공자는 없다(이 구현에는 플러그인 루트 탐색이 없다).
//! 템플릿 렌더가 이 구현의 Handlebars 부분 구현이 모르는 문법을 만나면 원본은 오류를 던지지만, 여기서는 인자 치환까지만 한 글을 쓴다.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gjc_session::rules::agents_project_candidates;
use gjc_session::capability::{LoadCtx, dedupe_first_wins, glob_dir_files, glob_dir_files_recursive, is_non_empty_dir, read_plain_file, read_project_file};
use gjc_session::paths::Paths;
use gjc_session::settings::Settings;
use gjc_tools::skill::frontmatter::parse_frontmatter;
use gjc_tui::autocomplete::sanitize_display_line;
use regex::Regex;
use serde_json::{Value, json};

/// 내장 `/init`의 원문(원본 `task/commands.ts`의 `EMBEDDED_COMMANDS`).
const INIT_MD: &str = include_str!("../prompts/init.md");
/// 앞머리 설명이 없을 때 본문 첫 줄을 자르는 길이(원본 `COMMAND_DESCRIPTION_PREVIEW`, UTF-16 단위).
const DESCRIPTION_PREVIEW: usize = 60;

/// 자동완성·펼치기에 쓰는 파일 명령 하나(원본 `FileSlashCommand`).
#[derive(Debug, Clone, PartialEq)]
pub struct FileSlashCommand {
    pub name: String,
    pub description: String,
    /// 앞머리를 뗀 본문(템플릿).
    pub content: String,
}

/// 프롬프트 템플릿 하나(원본 `PromptTemplate`). 자동완성에는 나오지 않고 펼치기만 한다.
#[derive(Debug, Clone, PartialEq)]
pub struct PromptTemplate {
    pub name: String,
    pub content: String,
}

/// 한 세션이 쓰는 파일 명령과 프롬프트 템플릿.
#[derive(Debug, Clone, Default)]
pub struct FileCommands {
    pub commands: Vec<FileSlashCommand>,
    pub templates: Vec<PromptTemplate>,
}

impl FileCommands {
    pub fn load(paths: &Paths, cwd: &Path, settings: &Settings) -> FileCommands {
        let ctx = LoadCtx::new(paths, cwd, Some(settings));
        FileCommands { commands: load_slash_commands(&ctx, settings), templates: load_prompt_templates(paths.agent_dir(), &ctx.cwd) }
    }

    /// 원본 `prompt()`의 펼치기 순서: 파일 명령을 먼저(`/`로 시작할 때), 그다음 프롬프트 템플릿.
    pub fn expand(&self, text: &str) -> String {
        let text = if text.starts_with('/') { expand_with(text, self.commands.iter().map(|c| (c.name.as_str(), c.content.as_str()))) } else { text.to_string() };
        expand_with(&text, self.templates.iter().map(|t| (t.name.as_str(), t.content.as_str())))
    }
}

/// 원본 `parseCommandTemplate`: 앞머리 `description`(다듬어 한 줄로 씻은 것), 없으면 본문의 비지 않은 첫 줄을 씻어 60자로 자른다.
fn parse_command_template(content: &str) -> (String, String) {
    let parsed = parse_frontmatter(content);
    let fm_desc = parsed.frontmatter.get("description").and_then(Value::as_str).map(|d| gjc_tools::skill::frontmatter::js_trim(d).to_string()).unwrap_or_default();
    if !fm_desc.is_empty() {
        return (sanitize_display_line(&fm_desc), parsed.body);
    }
    let Some(first) = parsed.body.split('\n').find(|l| !gjc_tools::skill::frontmatter::js_trim(l).is_empty()) else {
        return (String::new(), parsed.body);
    };
    let clean = sanitize_display_line(first);
    let description = if clean.encode_utf16().count() > DESCRIPTION_PREVIEW { format!("{}...", utf16_prefix(&clean, DESCRIPTION_PREVIEW)) } else { clean };
    (description, parsed.body)
}

/// JS `slice(0, n)`(UTF-16 단위). 반쪽 대리쌍은 남기지 않는다.
fn utf16_prefix(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// 원본 `isDisplaySafeCommandName`: 비지 않고, 탭이 없고, 표시용으로 씻어도 그대로인 이름.
fn is_display_safe_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('\t') && sanitize_display_line(name) == name
}

/// 제공자가 낸 날것의 명령(원본 `SlashCommand` 능력 항목).
struct RawCommand {
    name: String,
    content: String,
}

fn read_for(ctx: &LoadCtx, level: &str, file: &Path) -> Option<String> {
    if level == "project" { read_project_file(ctx, file) } else { read_plain_file(file) }
}

fn file_stem_md(file: &Path) -> String {
    let name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.strip_suffix(".md").map(str::to_string).unwrap_or(name)
}

/// native: `<cwd>/.gjc`(비지 않았을 때)·에이전트 디렉터리의 `commands/`를 하위 폴더까지.
fn native_commands(ctx: &LoadCtx) -> Vec<RawCommand> {
    let mut dirs: Vec<(PathBuf, &str)> = Vec::new();
    let project = ctx.cwd.join(".gjc");
    if is_non_empty_dir(&project) {
        dirs.push((project, "project"));
    }
    if is_non_empty_dir(&ctx.agent_dir) {
        dirs.push((ctx.agent_dir.clone(), "user"));
    }
    let mut out = Vec::new();
    for (dir, level) in dirs {
        let commands_dir = dir.join("commands");
        for file in glob_dir_files_recursive(&commands_dir, &["md"]) {
            let Some(content) = read_for(ctx, level, &file) else { continue };
            let rel = file.strip_prefix(&commands_dir).unwrap_or(&file).to_string_lossy().into_owned();
            let name = rel.strip_suffix(".md").unwrap_or(&rel).split(std::path::MAIN_SEPARATOR).collect::<Vec<_>>().join(":");
            out.push(RawCommand { name, content });
        }
    }
    out
}

/// agents: 프로젝트 조상의 `.agent(s)/commands`, 사용자 홈의 `.agent(s)/commands`(바로 아래 파일만).
fn agents_commands(ctx: &LoadCtx) -> Vec<RawCommand> {
    let mut out = Vec::new();
    let mut load = |dir: &Path, level: &str| {
        for file in glob_dir_files(dir, &["md"]) {
            if let Some(content) = read_for(ctx, level, &file) {
                out.push(RawCommand { name: file_stem_md(&file), content });
            }
        }
    };
    for (_, dir) in agents_project_candidates(ctx, "commands") {
        load(&dir, "project");
    }
    for base in [".agent", ".agents"] {
        load(&ctx.home.join(base).join("commands"), "user");
    }
    out
}

/// opencode: 앞머리 `name`이 있으면 그 이름, 내용은 앞머리를 뗀 본문.
fn opencode_commands(ctx: &LoadCtx, settings: &Settings) -> Vec<RawCommand> {
    let enabled = |key: &str| settings.get(key).and_then(Value::as_bool).unwrap_or(true);
    let mut dirs: Vec<(PathBuf, &str)> = Vec::new();
    if enabled("commands.enableOpencodeUser") {
        dirs.push((ctx.home.join(".config").join("opencode").join("commands"), "user"));
    }
    if enabled("commands.enableOpencodeProject") {
        dirs.push((ctx.cwd.join(".opencode").join("commands"), "project"));
    }
    let mut out = Vec::new();
    for (dir, level) in dirs {
        for file in glob_dir_files(&dir, &["md"]) {
            let Some(content) = read_for(ctx, level, &file) else { continue };
            let parsed = parse_frontmatter(&content);
            // 원본 `String(frontmatter.name || 파일이름)`: 거짓 값(빈 글·0·false·null)이면 파일 이름.
            let name = match parsed.frontmatter.get("name") {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                Some(Value::Number(n)) if n.as_f64() != Some(0.0) => n.to_string(),
                Some(Value::Bool(true)) => "true".into(),
                _ => file_stem_md(&file),
            };
            out.push(RawCommand { name, content: parsed.body });
        }
    }
    out
}

/// 원본 `loadSlashCommands`: 제공자를 모아 이름으로 중복을 없애고(먼저 든 쪽), 꺼 둔 확장·표시할 수 없는 이름을 빼고, 내장 명령을 붙인다.
fn load_slash_commands(ctx: &LoadCtx, settings: &Settings) -> Vec<FileSlashCommand> {
    let mut raw: Vec<RawCommand> = Vec::new();
    if ctx.provider_enabled("native") {
        raw.extend(native_commands(ctx));
    }
    if ctx.provider_enabled("agents") {
        raw.extend(agents_commands(ctx));
    }
    if ctx.provider_enabled("opencode") {
        raw.extend(opencode_commands(ctx, settings));
    }
    let raw = dedupe_first_wins(raw, |c| c.name.clone());
    let mut out: Vec<FileSlashCommand> = raw
        .into_iter()
        .filter(|c| !c.name.is_empty() && !ctx.disabled_extensions.contains(&format!("slash-command:{}", c.name)))
        .filter(|c| is_display_safe_name(&c.name))
        .map(|c| {
            let (description, content) = parse_command_template(&c.content);
            FileSlashCommand { name: c.name, description, content }
        })
        .collect();
    if !out.iter().any(|c| c.name == "init") {
        // 내장 템플릿은 원본에서 한 번 렌더된다(`prompt.render(initMd)`, 변수 없음).
        let rendered = gjc_session::template::render(INIT_MD, &json!({})).unwrap_or_else(|_| INIT_MD.to_string());
        let (description, content) = parse_command_template(&rendered);
        out.push(FileSlashCommand { name: "init".into(), description, content });
    }
    out
}

/// 원본 `loadTemplatesFromDir`: `dir` 아래 모든 `.md`(숨김 제외)를 얕은 것부터. 이름은 파일 이름(하위 폴더는 이름에 들지 않는다).
fn templates_from_dir(dir: &Path) -> Vec<PromptTemplate> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            match std::fs::metadata(&path) {
                Ok(m) if m.is_dir() => stack.push(path),
                Ok(m) if m.is_file() && path.extension().is_some_and(|e| e == "md") => files.push(path),
                _ => {}
            }
        }
    }
    files.sort_by_key(|p| (p.strip_prefix(dir).map(|r| r.components().count()).unwrap_or(0), p.clone()));
    files
        .into_iter()
        .filter_map(|file| {
            let content = std::fs::read_to_string(&file).ok()?;
            Some(PromptTemplate { name: file_stem_md(&file), content: parse_frontmatter(&content).body })
        })
        .collect()
}

/// 원본 `loadPromptTemplates`: 사용자 `<agentDir>/prompts`, 그다음 프로젝트 `<cwd>/.gjc/prompts`.
fn load_prompt_templates(agent_dir: &Path, cwd: &Path) -> Vec<PromptTemplate> {
    let mut out = templates_from_dir(&agent_dir.join("prompts"));
    out.extend(templates_from_dir(&cwd.join(".gjc").join("prompts")));
    out
}

/// `/이름 인자…`가 목록의 이름과 맞으면 펼친 글, 아니면 그대로(원본 `expandSlashCommand`·`expandPromptTemplate`).
fn expand_with<'a>(text: &str, mut items: impl Iterator<Item = (&'a str, &'a str)>) -> String {
    let Some(body) = text.strip_prefix('/') else { return text.to_string() };
    let (name, args_string) = match body.find(' ') {
        Some(i) => (&body[..i], &body[i + 1..]),
        None => (body, ""),
    };
    let Some((_, content)) = items.find(|(n, _)| *n == name) else { return text.to_string() };
    let args = parse_command_args(args_string);
    let args_text = args.join(" ");
    let uses_placeholders = uses_inline_arg_placeholders(content);
    let substituted = substitute_args(content, &args);
    let rendered = gjc_session::template::render(&substituted, &json!({"args": args, "ARGUMENTS": args_text, "arguments": args_text})).unwrap_or(substituted);
    append_inline_args_fallback(rendered, &args_text, uses_placeholders)
}

/// 원본 `parseCommandArgs`: 공백·탭으로 나누고, 작은·큰따옴표 안은 한 덩이로 둔다(따옴표는 뺀다).
pub fn parse_command_args(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for c in input.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == ' ' || c == '\t' => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

static SUBSTITUTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$@\[(\d+)(?::(\d*)?)?\]|\$ARGUMENTS|\$@|\$(\d+)").expect("regex"));
static INLINE_SHELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$(?:ARGUMENTS|@(?:\[\d+(?::\d*)?\])?|\d+)").expect("regex"));
static INLINE_TEMPLATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)\{\{.*?(?:\b(?:arguments|ARGUMENTS|args)\b|\barg\s+[^}]+).*?\}\}").expect("regex"));

/// 원본 `substituteArgs`: `$1`…(위치), `$@`·`$ARGUMENTS`(전부), `$@[시작]`·`$@[시작:개수]`(1부터). 인자 속의 `$`는 다시 펼치지 않는다.
pub fn substitute_args(content: &str, args: &[String]) -> String {
    let all = args.join(" ");
    SUBSTITUTE
        .replace_all(content, |caps: &regex::Captures| {
            if let Some(pos) = caps.get(3) {
                return pos.as_str().parse::<usize>().ok().and_then(|p| p.checked_sub(1)).and_then(|i| args.get(i)).cloned().unwrap_or_default();
            }
            let Some(start) = caps.get(1) else { return all.clone() };
            let Some(start) = start.as_str().parse::<usize>().ok().filter(|s| *s >= 1) else { return String::new() };
            let from = start - 1;
            if from >= args.len() {
                return String::new();
            }
            match caps.get(2).map(|m| m.as_str()).filter(|l| !l.is_empty()) {
                None => args[from..].join(" "),
                Some(len) => match len.parse::<usize>().ok().filter(|l| *l > 0) {
                    Some(len) => args[from..(from + len).min(args.len())].join(" "),
                    None => String::new(),
                },
            }
        })
        .into_owned()
}

/// 원본 `templateUsesInlineArgPlaceholders`.
fn uses_inline_arg_placeholders(source: &str) -> bool {
    INLINE_SHELL.is_match(source) || INLINE_TEMPLATE.is_match(source)
}

/// 원본 `appendInlineArgsFallback`: 자리표시가 없는 템플릿이면 인자를 빈 줄 뒤에 붙인다.
fn append_inline_args_fallback(rendered: String, args_text: &str, uses_placeholders: bool) -> String {
    if args_text.is_empty() || uses_placeholders {
        return rendered;
    }
    if rendered.is_empty() {
        return args_text.to_string();
    }
    format!("{rendered}\n\n{args_text}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parses_quoted_args() {
        assert_eq!(parse_command_args(r#"Bob "Big X"  c 'd e'"#), s(&["Bob", "Big X", "c", "d e"]));
        assert_eq!(parse_command_args("a\"b c\"d"), s(&["ab cd"]));
        assert!(parse_command_args("   ").is_empty());
    }

    #[test]
    fn substitutes_positions_and_slices() {
        let args = s(&["a", "b", "c"]);
        assert_eq!(substitute_args("$1-$3-$4|$@|$ARGUMENTS", &args), "a-c-|a b c|a b c");
        assert_eq!(substitute_args("[$@[2]] [$@[2:1]] [$@[2:]] [$@[0]] [$@[9]] [$@[1:0]]", &args), "[b c] [b] [b c] [] [] []");
        // 인자 속의 자리표시는 다시 펼치지 않는다.
        assert_eq!(substitute_args("$1 $2", &s(&["$2", "x"])), "$2 x");
    }

    #[test]
    fn appends_args_only_without_placeholders() {
        let cmds = [("plain", "Body"), ("ph", "Hi $1"), ("tpl", "Hi {{arg 1}}"), ("empty", "")];
        let expand = |t: &str| expand_with(t, cmds.iter().copied());
        assert_eq!(expand("/plain a b"), "Body\n\na b");
        assert_eq!(expand("/ph a b"), "Hi a");
        assert_eq!(expand("/tpl a b"), "Hi a");
        assert_eq!(expand("/empty x"), "x");
        assert_eq!(expand("/plain"), "Body");
        assert_eq!(expand("/other a"), "/other a");
        assert_eq!(expand("plain a"), "plain a");
    }

    #[test]
    fn description_from_frontmatter_or_first_line() {
        assert_eq!(parse_command_template("---\ndescription: '  설명  '\n---\nbody").0, "설명");
        assert_eq!(parse_command_template("\n\nfirst line\nsecond").0, "first line");
        let long = "x".repeat(70);
        assert_eq!(parse_command_template(&long).0, format!("{}...", "x".repeat(60)));
        assert_eq!(parse_command_template("").0, "");
    }

    #[test]
    fn loads_providers_with_precedence() {
        let tmp = std::env::temp_dir().join(format!("gjcn-fc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let home = tmp.join("home");
        let cwd = tmp.join("work");
        let w = |p: PathBuf, c: &str| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, c).unwrap();
        };
        std::fs::create_dir_all(cwd.join(".git")).unwrap();
        w(home.join(".gjc/agent/commands/greet.md"), "---\ndescription: 인사\n---\nHello $1");
        w(home.join(".gjc/agent/commands/plain.md"), "user plain");
        w(cwd.join(".gjc/commands/plain.md"), "project plain");
        w(cwd.join(".gjc/commands/sub/deep.md"), "deep");
        w(cwd.join(".agents/commands/ag.md"), "agents body");
        w(cwd.join(".opencode/commands/oc.md"), "---\nname: renamed\n---\nopencode body");
        w(home.join(".gjc/agent/prompts/x/tpl.md"), "---\ndescription: d\n---\nTemplate $1");
        let paths = Paths::with_agent_dir(home.join(".gjc/agent"));
        let settings = Settings::from_layers(json!({}), json!({}), Vec::new());
        let fc = FileCommands::load(&paths, &cwd, &settings);
        let names: Vec<&str> = fc.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["plain", "sub:deep", "greet", "ag", "renamed", "init"]);
        assert_eq!(fc.commands[0].content, "project plain");
        assert_eq!(fc.commands[2].description, "인사");
        assert_eq!(fc.commands.last().unwrap().description, "Generate AGENTS.md for current codebase");
        assert_eq!(fc.expand("/greet Bob x"), "Hello Bob");
        assert_eq!(fc.expand("/tpl q"), "Template q");
        assert_eq!(fc.expand("/renamed a"), "opencode body\n\na");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
