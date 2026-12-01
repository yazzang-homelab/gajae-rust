//! `gjc skills [list|read|discover]`. 원본 `commands/skills.ts`·`cli/skills-cli.ts`.
//!
//! 번들 워크플로 스킬 카탈로그와 파일시스템 발견은 `gjc-tools::skill`(`skill_discovery` 도구와 같은 구현)을 쓴다.
//! 인자 없이 부르면 `renderCommandHelp("gjc", "skills", …)`(실행 파일 이름이 문자 그대로 `gjc`)를 stdout에 쓰고 0으로 끝난다.

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse, quick_lane::js_trim, render_command_help};
use gjc_session::{Paths, Settings};
use gjc_tools::skill::bundled::SKILLS;
use gjc_tools::skill::discovery::{DiscoverOptions, SKILL_DISCOVERY_MAX_LIMIT, SkillPolicy, SourceScope, discover_runtime_skills};
use serde_json::{Map, Value, json};

const ACTIONS: &[&str] = &["list", "read", "discover"];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("skills", "Inspect bundled GJC workflow skills and discover custom filesystem skills");
    d.args = vec![ArgDef::new("action", "Skills action").options(ACTIONS), ArgDef::new("name", "Bundled skill name to read")];
    d.flags = vec![
        FlagDef::boolean("json", "Output JSON"),
        FlagDef::string("source", "Scope for discover: all, project, or user").options(&["all", "project", "user"]).default("all"),
        FlagDef::integer("limit", "Max discover results, clamped to 1-50 (default 50)"),
        FlagDef::integer("offset", "Zero-based offset into the discover results (default 0)"),
        FlagDef::string("query", "Filter discover results by name, description, source, or use conditions"),
    ];
    d.examples = vec![
        "# List bundled workflow skills\n  gjc skills list",
        "# Read an embedded workflow skill without requiring .gjc files\n  gjc skills read ultragoal",
        "# Machine-readable embedded skill content\n  gjc skills read ralplan --json",
        "# Show filesystem-discovered skills (project and user) with diagnostics\n  gjc skills discover",
        "# Show only project-scope skills (project .gjc/skills locations)\n  gjc skills discover --source project --json",
        "# Narrow a truncated catalog to the skills you care about\n  gjc skills discover --query ego-browser",
        "# Show only the first 10 discovered skills\n  gjc skills discover --limit 10",
        "# Page past the first 50: discover prints the exact next-page command\n  gjc skills discover --offset 50",
    ];
    d
}

fn write_json(io: &mut Io, value: &Value) {
    io.println(&serde_json::to_string_pretty(value).unwrap_or_default());
}

/// 원본 `DEFAULT_GJC_DEFINITION_NAMES`(이름 오름차순).
fn definition_names() -> String {
    let mut names: Vec<&str> = SKILLS.iter().map(|s| s.name).collect();
    names.sort();
    names.join(", ")
}

/// 원본 `quoteArg`: 한 단어 질의가 입력한 그대로 복사되게, 필요할 때만 따옴표를 씌운다.
fn quote_arg(value: &str) -> String {
    if !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ',' | ':' | '/' | '@' | '=' | '+' | '-')) {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn sanitize(text: &str) -> String {
    gjc_tui::autocomplete::sanitize_display_line(text)
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let Some(action) = parsed.arg("action") else {
        io.print(&render_command_help("gjc", "skills", def));
        return Ok(());
    };
    let json_out = parsed.flag_bool("json") == Some(true);
    if action == "list" {
        if json_out {
            let skills: Vec<Value> = SKILLS
                .iter()
                .map(|s| json!({"name": s.name, "description": s.description, "path": format!("embedded:gjc/{}", s.relative_path), "source": "bundled:default"}))
                .collect();
            write_json(io, &json!({"skills": skills}));
            return Ok(());
        }
        for s in SKILLS.iter() {
            io.println(&format!("{}\t{}\tembedded:gjc/{}", s.name, s.description, s.relative_path));
        }
        return Ok(());
    }
    if action == "discover" {
        return discover(&parsed, io, json_out);
    }
    let name = js_trim(parsed.arg("name").unwrap_or(""));
    if name.is_empty() {
        io.eprint(&format!("error: skill name is required for read ({})\n", definition_names()));
        io.code = 1;
        return Ok(());
    }
    let Some(skill) = SKILLS.iter().find(|s| s.name == name) else {
        io.eprint(&format!("error: unknown embedded skill \"{name}\" ({})\n", definition_names()));
        io.code = 1;
        return Ok(());
    };
    if json_out {
        write_json(io, &json!({"name": skill.name, "description": skill.description, "path": format!("embedded:gjc/{}", skill.relative_path), "source": "bundled:default", "content": skill.content}));
        return Ok(());
    }
    io.print(skill.content);
    if !skill.content.ends_with('\n') {
        io.print("\n");
    }
    Ok(())
}

fn discover(parsed: &super::Parsed, io: &mut Io, json_out: bool) -> Result<(), CliParseError> {
    let source_name = parsed.flag_str("source").unwrap_or("all");
    let source = SourceScope::parse(source_name).unwrap_or(SourceScope::All);
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            io.eprintln(&e);
            io.code = 1;
            return Ok(());
        }
    };
    let settings = Settings::load(&paths, &cwd);
    let policy = SkillPolicy::from_settings(settings.raw(), settings.global_layer());
    let query = parsed.flag_str("query");
    // 사람이 쪽을 넘기는 기본값은 라이브러리가 내주는 가장 넓은 쪽이다(라이브러리 기본은 에이전트 도구 문맥 크기).
    let limit = parsed.flag_int("limit").map(|l| l as f64).unwrap_or(SKILL_DISCOVERY_MAX_LIMIT as f64);
    let offset = parsed.flag_int("offset").map(|o| o.max(0) as usize);
    let result = discover_runtime_skills(&DiscoverOptions {
        cwd: &cwd,
        home: paths.home(),
        agent_dir: paths.agent_dir(),
        config_dir_name: paths.config_dir_name(),
        query,
        source,
        limit: Some(limit),
        offset,
        policy: &policy,
    });
    if json_out {
        let mut out = Map::new();
        out.insert("candidates".into(), serde_json::to_value(&result.candidates).unwrap_or(Value::Null));
        out.insert("scanned".into(), json!(result.scanned));
        out.insert("matching".into(), json!(result.matching));
        out.insert("offset".into(), json!(result.offset));
        if let Some(next) = result.next_offset {
            out.insert("nextOffset".into(), json!(next));
        }
        out.insert("diagnostics".into(), json!(result.diagnostics));
        write_json(io, &Value::Object(out));
        return Ok(());
    }
    for c in &result.candidates {
        let use_when = match &c.use_when {
            Some(w) if !w.is_empty() => format!(" [when: {}]", w.iter().map(|x| sanitize(x)).collect::<Vec<_>>().join(", ")),
            _ => String::new(),
        };
        io.println(&format!("{}\t{}\t{}\t{}{use_when}", sanitize(&c.name), sanitize(&c.source), sanitize(&c.description), sanitize(&c.path)));
    }
    if let Some(next) = result.next_offset {
        let mut parts = vec!["gjc skills discover".to_string(), format!("--offset {next}")];
        if let Some(l) = parsed.flag_int("limit") {
            parts.push(format!("--limit {l}"));
        }
        if let Some(q) = query.filter(|q| !q.is_empty()) {
            parts.push(format!("--query {}", quote_arg(q)));
        }
        if source_name != "all" {
            parts.push(format!("--source {source_name}"));
        }
        io.println(&format!("\nNext page: {}", parts.join(" ")));
    }
    if !result.diagnostics.is_empty() {
        io.print("\nDiagnostics:\n");
        for m in &result.diagnostics {
            io.println(&format!("- {}", sanitize(m)));
        }
    }
    Ok(())
}
