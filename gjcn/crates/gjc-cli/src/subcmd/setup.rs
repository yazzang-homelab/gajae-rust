//! `gjc setup [COMPONENT]` — 원본 `commands/setup.ts`·`cli/setup-cli.ts`.
//!
//! 옮긴 구성 요소:
//! - `defaults`(생략 시): 번들 워크플로 스킬·조각을 에이전트 폴더에 깐다(`defaults/gjc-defaults.ts`의 `installDefaultGjcDefinitions`,
//!   은퇴한 정의의 격리 `retireRemovedGjcDefinitions` 포함).
//! - `hooks`: `~/.codex/hooks.json`에 GJC 관리 Codex 훅을 합친다(`hooks/codex-native-hooks-config.ts`).
//! - `provider`: `models.yml`에 API 호환 공급자를 더한다(`/provider add`와 같은 `add_api_compatible_provider`).
//! - `python`: 파이썬 인터프리터를 찾고 한 번 돌려 본다.
//! - `claude`·`codex`: 호스트 플러그인 설치 안내와 코디네이터 MCP 설정 미리보기(`setup/host-plugin-setup.ts`, 쓰기 없음).
//!
//! 아직 없는 구성 요소(`stt`·`credentials`·`hermes`·`paseo`)는 "not supported yet"로 멈춘다: 음성 입력·외부 자격 가져오기·
//! Hermes/Paseo 연동이 이 구현에 없다.

use std::path::{Path, PathBuf};

use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, Parsed, chalk, parse};
use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

const COMPONENTS: [&str; 10] = ["claude", "codex", "credentials", "defaults", "hermes", "hooks", "paseo", "provider", "python", "stt"];
const SUCCESS: &str = "✔";
const ERROR: &str = "✘";

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("setup", "Install GJC defaults or optional feature dependencies");
    d.args = vec![ArgDef::new("component", "Component to install (defaults when omitted)").options(&COMPONENTS)];
    d.flags = vec![
        FlagDef::boolean("check", "Check if dependencies are installed").char('c'),
        FlagDef::boolean("force", "Overwrite existing default workflow skill files").char('f'),
        FlagDef::boolean("json", "Output status as JSON"),
        FlagDef::boolean("smoke", "Run Hermes MCP setup smoke checks"),
        FlagDef::boolean("install", "Install generated Hermes setup files"),
        FlagDef::string("root", "Allowed Hermes MCP workdir/artifact root (repeatable)").multiple(),
        FlagDef::string("repo", "Hermes MCP repo namespace"),
        FlagDef::string("profile", "Hermes MCP profile namespace"),
        FlagDef::string("session-command", "Typed GJC lifecycle selector: gjc | gjc --worktree [name]"),
        FlagDef::boolean("no-worktree", "Disable default GJC --worktree isolation for Hermes sessions"),
        FlagDef::string("worktree-name", "Named GJC --worktree branch for Hermes sessions"),
        FlagDef::boolean("require-worktree", "Refuse Hermes session creation that did not name its own worktree"),
        FlagDef::string("state-root", "Hermes MCP coordination state root"),
        FlagDef::string("coding-agent-dir", "GJC agent-directory override rendered as GJC_CODING_AGENT_DIR (distinct from --state-root)"),
        FlagDef::string("mutation", "Hermes MCP mutation classes: sessions,questions,reports,all").multiple(),
        FlagDef::string("artifact-byte-cap", "Hermes MCP artifact read byte cap"),
        FlagDef::string("server-key", "Hermes MCP server key in coordinator config"),
        FlagDef::string(
            "gjc-command",
            "Full command the controller execs: one token = executable substitute for gjc (mcp-serve coordinator still appended); multiple tokens = complete server command rendered verbatim, nothing appended; quote-aware, never shell-evaluated",
        ),
        FlagDef::string("target", "Hermes config file target for config-only install"),
        FlagDef::string("profile-dir", "Hermes profile directory for full setup install"),
        FlagDef::string(
            "timeout",
            "Hermes MCP client call timeout in whole seconds 1-3600 (default 180); host client budget, not a GJC turn deadline",
        ),
        FlagDef::string(
            "connect-timeout",
            "Hermes MCP connect timeout in whole seconds 1-3600 (default 60); host client budget, not a GJC turn deadline",
        ),
        FlagDef::string("preset", "Provider preset id (run setup provider --help to list available presets)"),
        FlagDef::string("compat", "Provider compatibility: openai or anthropic"),
        FlagDef::string("provider", "Provider id to add to models.yml"),
        FlagDef::string("base-url", "Provider API base URL (required for proxy presets: litellm, openai-compatible-proxy)"),
        FlagDef::string("api-key-env", "Read provider API key from this environment variable"),
        FlagDef::string("model", "Model id to add (repeat or comma-separate)").multiple(),
        FlagDef::boolean("discover", "Discover models from the provider OpenAI /v1/models endpoint"),
        FlagDef::string("models-path", "Override models config path"),
        FlagDef::boolean("remove", "Roll back the Paseo registration GJC created"),
        FlagDef::string("mpreset", "Register an additional gjc-<preset> Paseo provider"),
        FlagDef::boolean("yes", "Import discovered credentials without an interactive prompt").char('y'),
        FlagDef::boolean("dry-run", "Preview discovered credentials without importing"),
    ];
    d
}

fn strs(parsed: &Parsed, name: &str) -> Option<Vec<String>> {
    match parsed.flags.get(name) {
        Some(super::FlagVal::Strs(v)) => Some(v.clone()),
        Some(super::FlagVal::Str(s)) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// 원본 `PASEO_ONLY_FLAGS`·`HERMES_ONLY_FLAGS`(플래그 이름은 이미 케밥 표기다).
const PASEO_ONLY: [&str; 2] = ["remove", "mpreset"];
const HERMES_ONLY: [&str; 17] = [
    "smoke",
    "install",
    "session-command",
    "no-worktree",
    "worktree-name",
    "require-worktree",
    "state-root",
    "coding-agent-dir",
    "mutation",
    "artifact-byte-cap",
    "server-key",
    "gjc-command",
    "target",
    "profile",
    "profile-dir",
    "timeout",
    "connect-timeout",
];
const PROVIDER_FLAGS: [&str; 8] = ["compat", "preset", "provider", "base-url", "api-key-env", "model", "discover", "models-path"];

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let component = parsed.arg("component").unwrap_or("defaults").to_string();
    let bin = crate::APP_NAME;
    let present = |name: &str| parsed.flags.contains_key(name);
    let on = |name: &str| parsed.flag_bool(name) == Some(true);

    // 원본 `rejectProviderFlagsOutsideProvider` → `rejectPaseoFlagsOutsidePaseo` → `rejectHermesFlagsOutsideHermes`.
    if component != "provider" && PROVIDER_FLAGS.iter().any(|f| present(f)) {
        io.eprintln(&chalk::red("Provider setup flags require the explicit `provider` component."));
        io.eprintln(&chalk::dim(&format!(
            "Run: {bin} setup provider --preset <id> (see --help for presets) or {bin} setup provider --compat <openai|anthropic> --provider <id> --base-url <url> --api-key-env <ENV> --model <id>"
        )));
        io.code = 1;
        return Ok(());
    }
    for (owner, list) in [("paseo", &PASEO_ONLY[..]), ("hermes", &HERMES_ONLY[..])] {
        if component == owner {
            continue;
        }
        let offending: Vec<String> = list.iter().filter(|f| present(f)).map(|f| format!("--{f}")).collect();
        if !offending.is_empty() {
            let joined = offending.join(", ");
            io.eprintln(&chalk::red(&format!("{joined} require the explicit `{owner}` component.")));
            io.eprintln(&chalk::dim(&format!("Run: {bin} setup {owner} {}", offending.join(" "))));
            io.code = 1;
            return Ok(());
        }
    }

    let cwd = std::env::current_dir().unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    match component.as_str() {
        "claude" | "codex" => host_plugin(io, &component, on("check"), on("json"), strs(&parsed, "root").as_deref(), parsed.flag_str("repo"), &cwd),
        "defaults" => {
            let agent_dir = match gjc_session::Paths::from_env() {
                Ok(p) => p.agent_dir().to_path_buf(),
                Err(e) => return fail(io, &e.to_string()),
            };
            defaults(io, &agent_dir, on("check"), on("force"), on("json"))
        }
        "hooks" => hooks(io, &home, on("check"), on("json")),
        "provider" => provider(io, &parsed, on("json")),
        "python" => python(io, &home, on("json")),
        other => {
            io.eprintln(&format!("{bin}: setup {other} is not supported yet"));
            io.code = 2;
        }
    }
    Ok(())
}

fn fail(io: &mut Io, message: &str) -> Result<(), CliParseError> {
    io.eprintln(&chalk::red(message));
    io.code = 1;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// defaults
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `RETIRED_GJC_DEFINITION_NAMES`.
const RETIRED: [&str; 1] = ["team"];

#[derive(Default)]
struct DefaultsResult {
    target_root: PathBuf,
    files: Vec<Value>,
    retired: Vec<Value>,
}

impl DefaultsResult {
    fn count(&self, status: &str) -> usize {
        self.files.iter().filter(|f| f["status"] == status).count()
    }
    fn to_json(&self) -> Value {
        json!({
            "targetRoot": self.target_root.to_string_lossy(),
            "total": self.files.len(),
            "written": self.count("written"),
            "skipped": self.count("skipped"),
            "matching": self.count("matching"),
            "missing": self.count("missing"),
            "different": self.count("different"),
            "files": self.files,
            "retired": self.retired,
        })
    }
}

/// `installDefaultGjcDefinitions`가 고르는 쓰기 방식. 원본의 `refreshOnly`(`gjc update` 뒤 새로 고침)는 `update`가 아직 없어 옮기지 않았다.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DefaultsMode {
    /// 없거나 `force`면 쓴다.
    Install { force: bool },
    /// 읽기만 한다(`--check`).
    Check,
}

/// 원본 `installDefaultGjcDefinitions`. 카탈로그 순서(스킬 넷, 조각들)대로 다루고 끝에 은퇴한 정의를 격리한다.
fn install_defaults(target_root: &Path, mode: DefaultsMode) -> Result<DefaultsResult, String> {
    use gjc_tools::skill::bundled::{FRAGMENTS, SKILLS};
    let mut result = DefaultsResult { target_root: target_root.to_path_buf(), ..Default::default() };
    let entries = SKILLS
        .iter()
        .map(|s| (s.relative_path, s.content, ("name", s.name), "skill"))
        .chain(FRAGMENTS.iter().map(|f| (f.relative_path, f.content, ("parentSkillName", f.parent), "skill-fragment")));
    for (relative, content, (key, owner), kind) in entries {
        let destination = target_root.join(relative);
        let existing = match std::fs::read(&destination) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("{}: {}", destination.display(), e)),
        };
        let same = existing.as_deref() == Some(content.as_bytes());
        let status = match mode {
            DefaultsMode::Check => match existing {
                None => "missing",
                Some(_) if same => "matching",
                Some(_) => "different",
            },
            DefaultsMode::Install { force } => {
                if existing.is_some() && !force {
                    "skipped"
                } else {
                    write_file(&destination, content.as_bytes())?;
                    "written"
                }
            }
        };
        let mut file = Map::new();
        file.insert("kind".into(), json!(kind));
        file.insert(key.into(), json!(owner));
        file.insert("path".into(), json!(destination.to_string_lossy()));
        file.insert("status".into(), json!(status));
        result.files.push(Value::Object(file));
    }
    result.retired = retire_removed(target_root, mode == DefaultsMode::Check)?;
    Ok(result)
}

/// `Bun.write`: 부모 폴더를 만들고 쓴다.
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {}", parent.display(), e))?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("{}: {}", path.display(), e))
}

/// 원본 `retireRemovedGjcDefinitions`: 지우지 않고 `<root>/retired/<name>.<ISO 시각>[-N]`로 옮긴다. `check`면 옮기지 않고 알린다.
fn retire_removed(target_root: &Path, check: bool) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for name in RETIRED {
        let directory = target_root.join("skills").join(name);
        let path = directory.to_string_lossy().to_string();
        if !directory.is_dir() {
            out.push(json!({"name": name, "path": path, "status": "absent"}));
            continue;
        }
        if check {
            out.push(json!({"name": name, "path": path, "status": "quarantined"}));
            continue;
        }
        let retired_root = target_root.join("retired");
        std::fs::create_dir_all(&retired_root).map_err(|e| format!("{}: {}", retired_root.display(), e))?;
        let stamp = iso_now().replace([':', '.'], "-");
        let base = retired_root.join(format!("{name}.{stamp}"));
        let mut target = base.clone();
        let mut attempt = 2;
        while target.is_dir() {
            target = PathBuf::from(format!("{}-{attempt}", base.display()));
            attempt += 1;
        }
        std::fs::rename(&directory, &target).map_err(|e| format!("{}: {}", directory.display(), e))?;
        out.push(json!({"name": name, "path": path, "quarantinedTo": target.to_string_lossy(), "status": "quarantined"}));
    }
    Ok(out)
}

fn iso_now() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
    gjc_session::tmux::owner::iso_from_ms(ms)
}

fn defaults(io: &mut Io, agent_dir: &Path, check: bool, force: bool, as_json: bool) {
    let mode = if check { DefaultsMode::Check } else { DefaultsMode::Install { force } };
    let result = match install_defaults(agent_dir, mode) {
        Ok(r) => r,
        Err(e) => {
            io.eprintln(&chalk::red(&e));
            io.code = 1;
            return;
        }
    };
    let bin = crate::APP_NAME;
    let (missing, different, matching) = (result.count("missing"), result.count("different"), result.count("matching"));
    let has_check_failure = missing > 0 || different > 0;
    let guidance = format!("Inspect bundled skills with: {bin} skills list; read one with: {bin} skills read ralplan");
    let target = result.target_root.display().to_string();
    if as_json {
        io.println(&js_json(&result.to_json(), Some(2)));
        if check && has_check_failure {
            io.code = 1;
        }
        return;
    }
    if check {
        if has_check_failure {
            io.eprintln(&chalk::red(&format!("{ERROR} Default GJC workflow skills are not fully installed")));
            io.eprintln(&chalk::dim(&format!("Target: {target}")));
            io.eprintln(&chalk::dim(&format!("Missing: {missing}; different: {different}; matching: {matching}")));
            io.eprintln(&chalk::dim(&guidance));
            io.eprintln(&chalk::dim(&format!("Compare embedded defaults before overwriting local files with: {bin} setup defaults --force")));
            io.code = 1;
            return;
        }
        io.println(&chalk::green(&format!("{SUCCESS} Default GJC workflow skills are installed")));
        io.println(&chalk::dim(&format!("Target: {target}")));
        io.println(&chalk::dim(&guidance));
        return;
    }
    let skipped = result.count("skipped");
    io.println(&chalk::green(&format!("{SUCCESS} Default GJC workflow skills installed")));
    io.println(&chalk::dim(&format!("Target: {target}")));
    io.println(&chalk::dim(&format!("Written: {}; skipped: {skipped}", result.count("written"))));
    io.println(&chalk::dim(&guidance));
    for entry in result.retired.iter().filter(|e| e["status"] == "quarantined") {
        io.println(&chalk::dim(&format!(
            "Retired: `{}` is no longer a bundled workflow skill; moved to {} so it is no longer discoverable.",
            entry["name"].as_str().unwrap_or_default(),
            entry["quarantinedTo"].as_str().unwrap_or_default()
        )));
    }
    if skipped > 0 && !force {
        io.println(&chalk::dim(&format!(
            "Existing local default workflow skill files were preserved. Use {bin} setup defaults --force to overwrite them intentionally."
        )));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// hooks
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `GJC_MANAGED_CODEX_HOOK_EVENTS`.
const HOOK_EVENTS: [&str; 2] = ["UserPromptSubmit", "Stop"];

/// 원본 `commandIsGjcManaged`: 명령에 낱말 `gjc`(또는 `gjc.exe`)와 `codex-native-hook`이 함께 있다.
fn command_is_gjc_managed(value: &Value) -> bool {
    let Some(text) = value.as_str() else { return false };
    let word = |needle: &str| {
        text.match_indices(needle).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + needle.len()..].chars().next();
            let is_word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            !is_word(before) && !is_word(after)
        })
    };
    (word("gjc") || word("gjc.exe")) && word("codex-native-hook")
}

fn entry_contains_gjc_managed_hook(value: &Value) -> bool {
    value.get("hooks").and_then(Value::as_array).is_some_and(|hooks| hooks.iter().any(|h| h.is_object() && h.get("command").is_some_and(command_is_gjc_managed)))
}

/// 원본 `managedEntry`. 명령은 원본처럼 `gjc codex-native-hook`이다(이 구현에는 그 명령이 아직 없다).
fn managed_entry(event: &str) -> Value {
    let mut hook = json!({"type": "command", "command": "gjc codex-native-hook", "statusMessage": "GJC skill state"});
    if event == "Stop" {
        hook["timeout"] = json!(30);
    }
    json!({"hooks": [hook]})
}

fn parse_hooks_root(content: Option<&str>) -> Map<String, Value> {
    content
        .filter(|c| !c.trim().is_empty())
        .and_then(|c| serde_json::from_str::<Value>(c).ok())
        .and_then(|v| match v {
            Value::Object(m) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

/// 원본 `mergeGjcManagedCodexHooksConfig`: 관리 항목을 맨 앞에 두고 사용자 항목은 그대로 잇는다. 읽지 못한 파일은 빈 설정으로 본다.
fn merge_codex_hooks(existing: Option<&str>) -> (String, bool) {
    let mut root = parse_hooks_root(existing);
    if !root.get("hooks").is_some_and(Value::is_object) {
        root.insert("hooks".into(), Value::Object(Map::new()));
    }
    let hooks = root.get_mut("hooks").and_then(Value::as_object_mut).expect("hooks object");
    for event in HOOK_EVENTS {
        let user: Vec<Value> = hooks.get(event).and_then(Value::as_array).map(|a| a.iter().filter(|e| !entry_contains_gjc_managed_hook(e)).cloned().collect()).unwrap_or_default();
        let mut next = vec![managed_entry(event)];
        next.extend(user);
        hooks.insert(event.into(), Value::Array(next));
    }
    let content = format!("{}\n", js_json(&Value::Object(root), Some(2)));
    let changed = content != existing.unwrap_or("");
    (content, changed)
}

/// 원본 `readGjcManagedCodexHooksStatus`.
fn codex_hooks_status(content: Option<&str>, hooks_path: &Path) -> Map<String, Value> {
    let root = parse_hooks_root(content);
    let empty = Map::new();
    let hooks = root.get("hooks").and_then(Value::as_object).unwrap_or(&empty);
    let mut missing = Vec::new();
    let mut managed = 0;
    for event in HOOK_EVENTS {
        let count = hooks.get(event).and_then(Value::as_array).map_or(0, |a| a.iter().filter(|e| entry_contains_gjc_managed_hook(e)).count());
        managed += count;
        if count == 0 {
            missing.push(event);
        }
    }
    let mut out = Map::new();
    out.insert("hooksPath".into(), json!(hooks_path.to_string_lossy()));
    out.insert("installed".into(), json!(missing.is_empty()));
    out.insert("missingEvents".into(), json!(missing));
    out.insert("managedHookCount".into(), json!(managed));
    out
}

fn hooks(io: &mut Io, home: &Path, check: bool, as_json: bool) {
    let hooks_path = home.join(".codex").join("hooks.json");
    let existing = std::fs::read_to_string(&hooks_path).ok();
    let status = codex_hooks_status(existing.as_deref(), &hooks_path);
    let target = hooks_path.display().to_string();
    if check {
        let installed = status["installed"] == true;
        if as_json {
            io.println(&js_json(&Value::Object(status.clone()), Some(2)));
            if !installed {
                io.code = 1;
            }
            return;
        }
        if !installed {
            let missing: Vec<&str> = status["missingEvents"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            io.eprintln(&chalk::red(&format!("{ERROR} GJC native Codex hooks are not fully installed")));
            io.eprintln(&chalk::dim(&format!("Target: {target}")));
            io.eprintln(&chalk::dim(&format!("Missing events: {}", missing.join(", "))));
            io.code = 1;
            return;
        }
        io.println(&chalk::green(&format!("{SUCCESS} GJC native Codex hooks are installed")));
        io.println(&chalk::dim(&format!("Target: {target}")));
        return;
    }
    let (content, changed) = merge_codex_hooks(existing.as_deref());
    if let Err(e) = write_file(&hooks_path, content.as_bytes()) {
        io.eprintln(&chalk::red(&e));
        io.code = 1;
        return;
    }
    let mut installed = codex_hooks_status(Some(&content), &hooks_path);
    if as_json {
        installed.insert("changed".into(), json!(changed));
        io.println(&js_json(&Value::Object(installed), Some(2)));
        return;
    }
    io.println(&chalk::green(&format!("{SUCCESS} GJC native Codex hooks installed")));
    io.println(&chalk::dim(&format!("Target: {target}")));
    io.println(&chalk::dim(&format!("Managed events: UserPromptSubmit, Stop; changed: {}", if changed { "yes" } else { "no" })));
}

// ─────────────────────────────────────────────────────────────────────────────
// provider
// ─────────────────────────────────────────────────────────────────────────────

fn provider(io: &mut Io, parsed: &Parsed, as_json: bool) {
    use crate::provider_cmd as pc;
    let preset = parsed.flag_str("preset").map(str::to_string);
    let compat = parsed.flag_str("compat").map(str::to_string);
    let provider_id = parsed.flag_str("provider").map(str::to_string);
    let base_url = parsed.flag_str("base-url").map(str::to_string);
    let api_key_env = parsed.flag_str("api-key-env").map(str::to_string);
    let models = strs(parsed, "model").unwrap_or_default();
    let discover = parsed.flag_bool("discover") == Some(true);
    let outcome = (|| -> Result<pc::SetupResult, String> {
        let mut missing = Vec::new();
        if preset.as_deref().is_none_or(str::is_empty) {
            let blank = |v: &Option<String>| v.as_deref().is_none_or(str::is_empty);
            if blank(&compat) {
                missing.push("--compat");
            }
            if blank(&provider_id) {
                missing.push("--provider");
            }
            if blank(&base_url) {
                missing.push("--base-url");
            }
            if blank(&api_key_env) {
                missing.push("--api-key-env");
            }
            if models.is_empty() && !discover {
                missing.push("--model or --discover");
            }
        }
        if !missing.is_empty() {
            return Err(format!(
                "Missing required provider setup option(s): {}. Or use --preset <preset>.\nAvailable presets:\n{}",
                missing.join(", "),
                pc::format_provider_preset_list()
            ));
        }
        let paths = gjc_session::Paths::from_env().map_err(|e| e.to_string())?;
        let env = gjc_session::CredentialEnv::from_paths(&paths);
        let input = pc::AddInput {
            compatibility: compat.clone(),
            preset: preset.clone(),
            provider_id: provider_id.clone(),
            base_url: base_url.clone(),
            api_key_env: api_key_env.clone(),
            models: models.clone(),
            force: parsed.flag_bool("force") == Some(true),
            discover,
            models_path: parsed.flag_str("models-path").map(PathBuf::from),
        };
        pc::add_api_compatible_provider(&input, &paths, &env)
    })();
    match outcome {
        Ok(result) => {
            if as_json {
                io.println(&js_json(&setup_result_json(&result), Some(2)));
                return;
            }
            io.println(&chalk::green(&format!("{SUCCESS} Provider configured")));
            io.println(&chalk::dim(&pc::format_setup_result(&result)));
        }
        Err(message) => {
            if as_json {
                io.println(&js_json(&json!({"ok": false, "error": message}), Some(2)));
            } else {
                io.eprintln(&chalk::red(&format!("{ERROR} Provider setup failed")));
                io.eprintln(&chalk::dim(&message));
            }
            io.code = 1;
        }
    }
}

/// 원본 `ProviderSetupResult`의 JSON(값이 `undefined`인 키는 빠진다).
fn setup_result_json(result: &crate::provider_cmd::SetupResult) -> Value {
    let mut out = Map::new();
    out.insert("providerId".into(), json!(result.provider_id));
    out.insert("compatibility".into(), json!(result.compatibility));
    out.insert("api".into(), json!(result.api));
    out.insert("baseUrl".into(), json!(result.base_url));
    out.insert("modelIds".into(), json!(result.model_ids));
    out.insert("modelsPath".into(), json!(result.models_path.to_string_lossy()));
    out.insert("redactedApiKey".into(), json!("***"));
    out.insert("credentialSource".into(), json!(result.credential_source));
    out.insert("discoveryEnabled".into(), json!(result.discovery_enabled));
    if let Some(t) = &result.discovery_type {
        out.insert("discoveryType".into(), json!(t));
    }
    if let Some(p) = &result.preset {
        out.insert("preset".into(), json!(p));
    }
    if let Some(n) = &result.preset_name {
        out.insert("presetName".into(), json!(n));
    }
    Value::Object(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// python
// ─────────────────────────────────────────────────────────────────────────────

/// Bun `$which`: PATH에서 실행 가능한 첫 파일.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|candidate| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(candidate).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// 원본 `checkPythonSetup`. 관리형 환경은 `getPythonEnvDir()`(`~/.gjc/python-env`).
fn python(io: &mut Io, home: &Path, as_json: bool) {
    let managed_env = home.join(".gjc").join("python-env");
    let managed_path = managed_env.join("bin").join("python");
    let system = which("python").or_else(|| which("python3"));
    let python_path = system.or_else(|| managed_path.is_file().then(|| managed_path.clone()));
    let mut result = Map::new();
    result.insert("available".into(), json!(false));
    result.insert("managedEnvPath".into(), json!(managed_env.to_string_lossy()));
    if let Some(path) = &python_path {
        let ok = std::process::Command::new(path)
            .args(["-c", "import sys;sys.exit(0)"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        result.insert("available".into(), json!(ok));
        result.insert("pythonPath".into(), json!(path.to_string_lossy()));
        result.insert("usingManagedEnv".into(), json!(*path == managed_path));
    }
    let available = result["available"] == true;
    if as_json {
        io.println(&js_json(&Value::Object(result), Some(2)));
        if !available {
            io.code = 1;
        }
        return;
    }
    let Some(path) = python_path else {
        io.eprintln(&chalk::red(&format!("{ERROR} Python not found")));
        io.eprintln(&chalk::dim("Install Python 3.8+ and ensure it's in your PATH"));
        io.code = 1;
        return;
    };
    io.println(&chalk::dim(&format!("Python: {}", path.display())));
    if path == managed_path {
        io.println(&chalk::dim(&format!("Using managed environment: {}", managed_env.display())));
    }
    if available {
        io.println(&chalk::green(&format!("\n{SUCCESS} Python execution is ready")));
        return;
    }
    io.eprintln(&chalk::red(&format!("\n{ERROR} Python interpreter reported failure")));
    io.code = 1;
}

// ─────────────────────────────────────────────────────────────────────────────
// claude / codex
// ─────────────────────────────────────────────────────────────────────────────

const MUTATION_POLICY: &str =
    "Fail-closed: delegation is read-only until you set GJC_COORDINATOR_MCP_MUTATIONS=sessions and pass allow_mutation:true per call.";

/// 원본 `buildHostPluginSetup` + `formatHostPluginSetup`. 렌더만 하고 아무것도 쓰지 않는다.
fn host_plugin(io: &mut Io, host: &str, check: bool, as_json: bool, roots: Option<&[String]>, repo: Option<&str>, cwd: &Path) {
    let project_root = match roots.and_then(|r| r.iter().find(|r| !r.trim().is_empty())) {
        Some(explicit) => super::gc::path_resolve(explicit),
        None => cwd.to_path_buf(),
    };
    let marketplace_root = project_root.join("plugins");
    let plugin_dir = marketplace_root.join("gajae-code");
    let repo = repo.map(str::trim).filter(|r| !r.is_empty()).unwrap_or("gajae-code-plugin");
    let s = |p: &Path| p.to_string_lossy().to_string();
    let (manifest, marketplace, guidance, notes, checked): (PathBuf, PathBuf, [String; 3], Vec<&str>, Vec<PathBuf>) = if host == "claude" {
        let manifest = plugin_dir.join(".claude-plugin").join("plugin.json");
        let marketplace = marketplace_root.join(".claude-plugin").join("marketplace.json");
        let checked = vec![manifest.clone(), marketplace.clone(), plugin_dir.join(".mcp.json")];
        (
            manifest,
            marketplace,
            [
                format!("Add the local marketplace: /plugin marketplace add {}", s(&marketplace_root)),
                "Install the plugin: /plugin install gajae-code".into(),
                "Then call gjc_delegate_plan / gjc_delegate_execute from Claude Code.".into(),
            ],
            vec![],
            checked,
        )
    } else {
        let manifest = plugin_dir.join(".codex-plugin").join("plugin.json");
        let marketplace = marketplace_root.join(".agents").join("plugins").join("marketplace.json");
        let checked = vec![manifest.clone(), marketplace.clone(), plugin_dir.join(".codex.mcp.json"), plugin_dir.join("skills").join("gjc-delegation").join("SKILL.md")];
        (
            manifest,
            marketplace,
            [
                format!("Add the local marketplace: codex plugin marketplace add {}", s(&marketplace_root)),
                "Install the plugin: codex plugin add gajae-code@gajae-code-local".into(),
                "Then call gjc_delegate_plan / gjc_delegate_execute from Codex.".into(),
            ],
            vec![
                "Verified on Codex CLI 0.139.0: marketplace add + plugin add install the plugin (enabled) and `codex mcp list` registers gjc-coordinator with the fail-closed env.",
                "The bundled .codex.mcp.json workdir root is host-neutral; `gjc setup codex` renders a concrete root, and operators should re-run the local marketplace smoke on their target Codex version.",
            ],
            checked,
        )
    };
    let mut result = Map::new();
    result.insert("ok".into(), json!(true));
    result.insert("host".into(), json!(host));
    result.insert("mode".into(), json!("render"));
    result.insert("gated".into(), json!(false));
    result.insert("pluginPath".into(), json!(s(&marketplace_root)));
    result.insert("manifestPath".into(), json!(s(&manifest)));
    result.insert("marketplacePath".into(), json!(s(&marketplace)));
    result.insert("installGuidance".into(), json!(guidance));
    result.insert(
        "coordinatorConfigPreview".into(),
        json!({
            "command": "gjc",
            "args": ["mcp-serve", "coordinator"],
            "env": {
                "GJC_COORDINATOR_MCP_WORKDIR_ROOTS": s(&project_root),
                "GJC_COORDINATOR_MCP_REPO": repo,
                "GJC_COORDINATOR_MCP_SESSION_COMMAND": "gjc --worktree",
            },
        }),
    );
    result.insert("mutationPolicy".into(), json!(MUTATION_POLICY));
    result.insert("notes".into(), json!(notes));
    if check {
        let missing: Vec<String> = checked.iter().filter(|p| !p.exists()).map(|p| s(p)).collect();
        let checked: Vec<String> = checked.iter().map(|p| s(p)).collect();
        result.insert("check".into(), json!({"ok": missing.is_empty(), "checked": checked, "missing": missing}));
    }
    if as_json {
        io.println(&js_json(&Value::Object(result), Some(2)));
        return;
    }
    let label = if host == "claude" { "Claude Code" } else { "Codex" };
    io.println(&chalk::green(&format!("{SUCCESS} {label} plugin setup ready")));
    let mut lines = vec![format!("host: {host}"), format!("plugin: {}", s(&marketplace_root)), "install:".to_string()];
    lines.extend(guidance.iter().map(|g| format!("  - {g}")));
    lines.push("mcp: gjc mcp-serve coordinator".into());
    lines.push(format!("  GJC_COORDINATOR_MCP_WORKDIR_ROOTS={}", s(&project_root)));
    lines.push(MUTATION_POLICY.into());
    lines.extend(notes.iter().map(|n| format!("note: {n}")));
    io.println(&chalk::dim(&lines.join("\n")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 관리_훅은_맨_앞에_서고_사용자_훅과_다른_키는_남는다() {
        let existing = r#"{"x":1,"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/usr/bin/gjc codex-native-hook --old"}]},{"hooks":[{"type":"command","command":"my-stop"}]}],"Other":[]}}"#;
        let (content, changed) = merge_codex_hooks(Some(existing));
        assert!(changed);
        let v: Value = serde_json::from_str(&content).unwrap();
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2, "옛 관리 항목은 새 것으로 바뀐다");
        assert_eq!(stop[0]["hooks"][0]["timeout"], 30);
        assert_eq!(stop[1]["hooks"][0]["command"], "my-stop");
        assert_eq!(v["x"], 1);
        assert!(v["hooks"]["Other"].is_array());
        let (again, changed_again) = merge_codex_hooks(Some(&content));
        assert_eq!(again, content);
        assert!(!changed_again);
        assert_eq!(codex_hooks_status(Some(&content), Path::new("/h"))["installed"], true);
    }

    #[test]
    fn 낱말_경계가_없는_gjcn은_관리_명령이_아니다() {
        assert!(command_is_gjc_managed(&json!("gjc codex-native-hook")));
        assert!(command_is_gjc_managed(&json!("/opt/gjc.exe codex-native-hook")));
        assert!(!command_is_gjc_managed(&json!("gjcn codex-native-hook")));
        assert!(!command_is_gjc_managed(&json!("gjc codex-native-hooks")));
    }

    #[test]
    fn 기본값은_없을_때만_쓰고_force면_덮고_은퇴한_정의는_격리한다() {
        let dir = std::env::temp_dir().join(format!("gjcn-setup-defaults-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let first = install_defaults(&dir, DefaultsMode::Install { force: false }).unwrap();
        assert_eq!(first.count("written"), first.files.len());
        let ralplan = dir.join("skills/ralplan/SKILL.md");
        std::fs::write(&ralplan, "local edit").unwrap();
        std::fs::remove_file(dir.join("skills/ultragoal/SKILL.md")).unwrap();
        let check = install_defaults(&dir, DefaultsMode::Check).unwrap();
        assert_eq!((check.count("different"), check.count("missing")), (1, 1));
        let kept = install_defaults(&dir, DefaultsMode::Install { force: false }).unwrap();
        assert_eq!((kept.count("written"), kept.count("skipped")), (1, kept.files.len() - 1));
        assert_eq!(std::fs::read_to_string(&ralplan).unwrap(), "local edit", "force 없이는 고친 파일을 남긴다");
        let forced = install_defaults(&dir, DefaultsMode::Install { force: true }).unwrap();
        assert_eq!(forced.count("written"), forced.files.len());
        std::fs::create_dir_all(dir.join("skills/team")).unwrap();
        let again = install_defaults(&dir, DefaultsMode::Install { force: false }).unwrap();
        assert_eq!(again.retired[0]["status"], "quarantined");
        assert!(!dir.join("skills/team").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
