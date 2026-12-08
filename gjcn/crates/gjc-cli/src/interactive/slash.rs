//! 슬래시 명령 자동완성 목록과 입력 해석(원본 `extensibility/slash-commands.ts`의 `BUILTIN_SLASH_COMMANDS`와
//! `slash-commands/builtin-registry.ts`의 `executeBuiltinSlashCommand`).
//!
//! 실행은 이 실행기에 이미 있는 처리기에만 연결한다: `/exit`·`/quit`. 나머지 명령은 선택기·설정 화면·세션 조작이 필요한 "다음 층"이라
//! 알려 진 명령이면 사용할 수 없다는 경고를 내고 입력을 비운다(원본은 해당 처리기를 실행한다).

use gjc_tui::autocomplete::{AutocompleteItem, CommandEntry, SlashCommand};

use super::slash_table::{SLASH_COMMANDS, SlashSpec};

/// 원본 `BUILTIN_SLASH_COMMAND_LOOKUP`의 별칭.
const ALIASES: [(&str, &str); 5] = [("models", "model"), ("account", "credential"), ("contribution-prep", "contribute-pr"), ("bg", "background"), ("quit", "exit")];

/// 원본 `buildArgumentCompletions`·`buildSubcommandInlineHint`·`buildStaticInlineHint`를 그대로 옮긴 명령 목록.
/// 내장 명령 뒤에 스킬 명령과 파일 명령을 붙인다(원본 `[...base, ...skill, ...file]`).
/// `/mcp`가 보이는 면(원본 `getBuiltinSlashCommandsForSession`): 세션 제어 세션은 `connect|disconnect|reconnect`,
/// 정확한 파일 세션은 `suspend|resume|reconnect`, 제어가 없는 세션은 `/mcp`가 목록에서 빠진다.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpSurface {
    None,
    Exact,
    Session,
}

/// 세션 면의 `/mcp` 하위 명령(원본 `SESSION_MCP_SUBCOMMANDS`).
const SESSION_MCP_SUBS: &[(&str, &str, Option<&str>)] = &[
    ("status", "Show MCP server status for this session", None),
    ("list", "Alias for status", None),
    ("connect", "Connect one server", Some("<name>")),
    ("disconnect", "Disconnect one server", Some("<name>")),
    ("reconnect", "Reconnect one server", Some("<name>")),
];

static MCP_SURFACE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

pub(crate) fn set_mcp_surface(surface: McpSurface) {
    let value = match surface {
        McpSurface::None => 0,
        McpSurface::Exact => 1,
        McpSurface::Session => 2,
    };
    MCP_SURFACE.store(value, std::sync::atomic::Ordering::Relaxed);
}

fn mcp_surface() -> McpSurface {
    match MCP_SURFACE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => McpSurface::Exact,
        2 => McpSurface::Session,
        _ => McpSurface::None,
    }
}

/// 확장 명령 하나(자동완성에 보일 이름, 설명, 인자 완성을 물을 확장 런타임). 내장 이름과 겹친 명령은 `extension:<이름>`으로 바뀌어 있다.
pub type ExtensionCommand = (String, Option<String>, std::sync::Arc<crate::extension::Extensions>);

/// 원본 `interactive-mode.ts`의 목록 차례: 내장 → 확장 명령(`hookCommands`, 설명이 없으면 `(hook command)`) → 스킬 → 파일 명령.
pub fn command_entries(skills: &[super::skill_cmd::SkillCommand], file: &crate::file_commands::FileCommands, extension: &[ExtensionCommand]) -> Vec<CommandEntry> {
    let surface = mcp_surface();
    let mut out: Vec<CommandEntry> = SLASH_COMMANDS.iter().filter(|spec| spec.name != "mcp" || surface != McpSurface::None).map(|spec| entry(spec, surface)).collect();
    out.extend(extension.iter().map(|(name, description, extensions)| {
        let mut s = SlashCommand::new(name);
        s.description = Some(description.clone().unwrap_or_else(|| "(hook command)".to_string()));
        let (extensions, command) = (extensions.clone(), name.clone());
        s.get_argument_completions = Some(Box::new(move |prefix: &str| {
            let items = extensions.argument_completions(&command, prefix)?;
            Some(items.into_iter().map(|(value, label, description)| gjc_tui::autocomplete::AutocompleteItem { value, label, description, hint: None }).collect())
        }));
        CommandEntry::Slash(s)
    }));
    out.extend(skills.iter().map(|c| {
        let mut s = SlashCommand::new(&c.name);
        s.description = Some(c.skill.description.clone());
        s.priority = c.priority();
        CommandEntry::Slash(s)
    }));
    out.extend(file.commands.iter().map(|c| {
        let mut s = SlashCommand::new(&c.name);
        s.description = Some(c.description.clone());
        CommandEntry::Slash(s)
    }));
    out
}

fn entry(spec: &SlashSpec, surface: McpSurface) -> CommandEntry {
    let mut c = SlashCommand::new(spec.name);
    c.description = Some(spec.description.to_string());
    c.priority = spec.priority;
    // `/mcp`의 하위 명령만 면에 따라 바꾼다(정적 표는 정확한 파일 면의 목록이다).
    let subs: &[(&str, &str, Option<&str>)] = if spec.name == "mcp" && surface == McpSurface::Session { SESSION_MCP_SUBS } else { spec.subcommands };
    if !subs.is_empty() {
        c.get_argument_completions = Some(Box::new(move |prefix: &str| {
            if prefix.contains(' ') {
                return None;
            }
            let lower = prefix.to_lowercase();
            let items: Vec<AutocompleteItem> = subs
                .iter()
                .filter(|(name, _, _)| name.to_lowercase().starts_with(&lower))
                .map(|(name, description, usage)| AutocompleteItem {
                    value: format!("{name} "),
                    label: (*name).to_string(),
                    description: Some((*description).to_string()),
                    hint: usage.map(str::to_string),
                })
                .collect();
            (!items.is_empty()).then_some(items)
        }));
        c.get_inline_hint = Some(Box::new(move |argument_text: &str| subcommand_hint(subs, argument_text)));
    } else if let Some(hint) = spec.inline_hint {
        c.get_inline_hint = Some(Box::new(move |argument_text: &str| argument_text.trim().is_empty().then(|| hint.to_string())));
    }
    CommandEntry::Slash(c)
}

/// 대화형 입력창의 자동완성 제공자(원본 `createPromptActionAutocompleteProvider(commands, basePath)`).
pub fn provider(skills: &[super::skill_cmd::SkillCommand], file: &crate::file_commands::FileCommands, extension: &[ExtensionCommand], cwd: &str) -> std::rc::Rc<std::cell::RefCell<dyn gjc_tui::autocomplete::AutocompleteProvider>> {
    let entries = command_entries(skills, file, extension);
    let meta = entries
        .iter()
        .filter_map(|e| match e {
            CommandEntry::Slash(c) => Some(super::prompt_actions::CommandMeta { name: c.name.clone(), description: c.description.clone(), priority: c.priority }),
            CommandEntry::Item(_) => None,
        })
        .collect();
    let base = gjc_tui::autocomplete::CombinedAutocompleteProvider::new(entries, cwd);
    std::rc::Rc::new(std::cell::RefCell::new(super::prompt_actions::PromptActionProvider::new(base, meta)))
}

/// 원본 `buildSubcommandInlineHint`.
fn subcommand_hint(subs: &[(&str, &str, Option<&str>)], argument_text: &str) -> Option<String> {
    let trimmed = argument_text.trim_start();
    let Some(space) = trimmed.find(' ') else {
        let prefix = trimmed.to_lowercase();
        if prefix.is_empty() {
            return None;
        }
        let m = subs.iter().find(|(n, _, _)| n.to_lowercase().starts_with(&prefix))?;
        let remaining = &m.0[prefix.len()..];
        return Some(format!("{remaining}{}", m.2.map(|u| format!(" {u}")).unwrap_or_default()));
    };
    let sub_name = trimmed[..space].to_lowercase();
    let after = &trimmed[space + 1..];
    let sub = subs.iter().find(|(n, _, _)| n.to_lowercase() == sub_name)?;
    let usage = sub.2?;
    if !after.is_empty() {
        let usage_parts: Vec<&str> = usage.split(' ').collect();
        let typed = after.split_whitespace().count();
        let remaining: Vec<&str> = usage_parts.into_iter().skip(typed).collect();
        return (!remaining.is_empty()).then(|| remaining.join(" "));
    }
    Some(usage.to_string())
}

/// 원본 `BUILTIN_SLASH_COMMANDS`의 정규 이름인가(확장 명령 이름 충돌 판정, 별칭은 보지 않는다).
pub fn is_builtin_command_name(name: &str) -> bool {
    SLASH_COMMANDS.iter().any(|s| s.name == name)
}

/// 원본 `parseSlashCommand`: `/이름 [인자]` 또는 `/이름:인자`.
/// 구분자는 가장 먼저 나오는 공백 또는 `:`이다(`393f8573e9`, `parse.ts`).
pub fn parse(text: &str) -> Option<(String, String)> {
    let body = text.strip_prefix('/')?;
    if body.is_empty() {
        return None;
    }
    let first_ws = body.find(char::is_whitespace);
    let first_colon = body.find(':');
    let sep = match (first_ws, first_colon) {
        (Some(w), Some(c)) => Some(w.min(c)),
        (Some(w), None) => Some(w),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    };
    let (name, args) = match sep {
        Some(i) => {
            let sep_len = body[i..].chars().next().map_or(1, char::len_utf8);
            (&body[..i], body[i + sep_len..].trim())
        }
        None => (body, ""),
    };
    (!name.is_empty()).then(|| (name.to_string(), args.to_string()))
}

/// 내장 명령의 정식 이름(별칭을 풀어서). 모르면 `None`.
pub fn builtin_name(name: &str) -> Option<&'static str> {
    if let Some((_, target)) = ALIASES.iter().find(|(a, _)| *a == name) {
        return SLASH_COMMANDS.iter().find(|s| s.name == *target).map(|s| s.name);
    }
    SLASH_COMMANDS.iter().find(|s| s.name == name).map(|s| s.name)
}

/// 세션 초기화·종료 슬래시 명령(`clear`, `new`, `drop`, `exit` 및 별칭 `quit`) 여부(`393f8573e9`, `#8139`).
/// 확장 `input` 처리기가 응답 대기 중이어도 이 명령들은 우회해 즉시 실행된다.
/// 네 명령 모두 `allowArgs: false`이므로 인자가 비어 있어야 한다(`/clear:`는 인자 없음, `/clear note`는 아님).
pub fn is_session_reset_slash_command(text: &str) -> bool {
    let Some((name, args)) = parse(text.trim()) else {
        return false;
    };
    let Some(canon) = builtin_name(&name) else {
        return false;
    };
    matches!(canon, "clear" | "new" | "drop" | "exit") && args.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_splits_on_earliest_whitespace_or_colon() {
        assert_eq!(parse("/clear"), Some(("clear".into(), String::new())));
        assert_eq!(parse("/clear:"), Some(("clear".into(), String::new())));
        assert_eq!(parse("/clear:   "), Some(("clear".into(), String::new())));
        assert_eq!(parse("/clear note"), Some(("clear".into(), "note".into())));
        assert_eq!(parse("/foo:bar baz"), Some(("foo".into(), "bar baz".into())));
        assert_eq!(parse("/foo bar:baz"), Some(("foo".into(), "bar:baz".into())));
        assert_eq!(parse("/"), None);
        assert_eq!(parse("/:"), None);
    }

    #[test]
    fn session_reset_classification_matches_upstream_rules() {
        for cmd in ["/clear", "/clear:", "/new", "/new:", "/drop", "/exit", "/quit", "  /quit:  "] {
            assert!(is_session_reset_slash_command(cmd), "expected reset for {cmd:?}");
        }
        for cmd in ["/clear note", "/new extra", "/quit now", "/help", "/resume", "/model", "hello", "/CLEAR"] {
            assert!(!is_session_reset_slash_command(cmd), "expected non-reset for {cmd:?}");
        }
    }
}
