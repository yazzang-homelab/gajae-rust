//! 앱 단위 키 바인딩(원본 `packages/coding-agent/src/config/keybindings.ts`): 동작 정의표 `KEYBINDINGS`(TUI + 앱),
//! 옛 이름 이전 표, `toKeybindingsConfig`(사용자 파일 정리), 파일 읽기·이전(.bak·.migration-v1)과 전역 관리자 설치.
//! 키 표시 문자열(`formatKeyHint(s)`)은 `components/keybinding_hints.rs`에 있다.

use std::path::{Path, PathBuf};

use gjc_tui::key_input::parse_key_id;
use gjc_tui::keybindings::{KeybindingDefinition, KeybindingsManager, UserBindings, set_keybindings, tui_keybindings};

/// 실행 플랫폼 이름(`process.platform` 값).
pub fn platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// 원본 `defaultMessageQueueKeysForPlatform`.
pub fn default_message_queue_keys_for_platform(platform: &str) -> &'static str {
    if platform == "win32" || platform == "darwin" { "alt+q" } else { "alt+enter" }
}

/// 원본 `defaultClipboardPasteImageKeysForPlatform`.
pub fn default_clipboard_paste_image_keys_for_platform(platform: &str) -> &'static [&'static str] {
    match platform {
        "darwin" => &["ctrl+v", "super+v"],
        "win32" => &["ctrl+v", "alt+v"],
        _ => &["ctrl+v"],
    }
}

/// 원본 `defaultForegroundFoldKeysForPlatform`.
pub fn default_foreground_fold_keys_for_platform(platform: &str) -> &'static [&'static str] {
    if platform == "darwin" { &["alt+shift+b", "super+b"] } else { &["alt+shift+b"] }
}

/// 원본 `KEYBINDINGS`의 앱 정의(정의 순서 그대로). 기본 키는 `platform` 기준.
pub fn app_keybindings(platform: &str) -> Vec<KeybindingDefinition> {
    let d = |id: &str, keys: &[&str], desc: &str| KeybindingDefinition {
        id: id.to_string(),
        default_keys: keys.iter().map(|k| k.to_string()).collect(),
        description: Some(desc.to_string()),
    };
    vec![
        d("app.interrupt", &["escape"], "Interrupt current operation"),
        d("app.clear", &["ctrl+c"], "Clear screen or cancel"),
        d("app.exit", &["ctrl+d"], "Exit application"),
        d("app.suspend", &["ctrl+z"], "Suspend application"),
        d("app.thinking.cycle", &["shift+tab"], "Cycle thinking level"),
        d("app.thinking.toggle", &["ctrl+t"], "Toggle thinking mode"),
        d("app.commandPalette.open", &["ctrl+p"], "Open command palette"),
        d("app.model.cycleForward", &["alt+n"], "Cycle to next model"),
        d("app.model.cycleBackward", &["alt+shift+n"], "Cycle to previous model"),
        d("app.model.select", &["ctrl+l"], "Select model"),
        d("app.model.selectTemporary", &["alt+p"], "Select temporary model for current session"),
        d("app.tools.expand", &["ctrl+o"], "Expand tools"),
        d("app.tool.backgroundFold", default_foreground_fold_keys_for_platform(platform), "Fold supported foreground tool into a background job"),
        d("app.editor.external", &["ctrl+g"], "Open external editor"),
        d("app.message.followUp", &[], "Send follow-up message (no default; Ctrl+Enter submits)"),
        d("app.message.queue", &[default_message_queue_keys_for_platform(platform)], "Queue message for next turn"),
        d("app.message.dequeue", &["alt+up", "alt+down"], "Select queued message to edit"),
        d("app.clipboard.pasteImage", default_clipboard_paste_image_keys_for_platform(platform), "Paste image from clipboard"),
        d("app.clipboard.pasteText", &[], "Paste text from configured clipboard transport (command palette only; no default key to avoid colliding with image paste)"),
        d("app.clipboard.copyLine", &["alt+shift+l"], "Copy current line"),
        d("app.clipboard.copyPrompt", &["alt+shift+c"], "Copy prompt"),
        d("app.clipboard.copyOAuthUrl", &["alt+shift+u"], "Copy OAuth URL"),
        d("app.session.new", &["ctrl+n"], "Start a new session"),
        d("app.session.tree", &["alt+shift+s"], "Show session tree"),
        d("app.session.fork", &["alt+shift+f"], "Branch from message"),
        d("app.session.resume", &["alt+shift+r"], "Resume session"),
        d("app.session.observe", &["ctrl+s"], "Observe subagent sessions"),
        d("app.session.dashboard", &[], "Show all persisted sessions dashboard"),
        d("app.jobs.open", &["alt+j"], "Open monitor/cron jobs overlay"),
        d("app.session.togglePath", &["ctrl+p"], "Toggle session path display"),
        d("app.session.toggleSort", &["ctrl+s"], "Toggle session sort order"),
        d("app.session.rename", &["ctrl+r"], "Rename session"),
        d("app.session.delete", &["ctrl+d"], "Delete current session transcript/artifacts"),
        d("app.session.deleteNoninvasive", &["ctrl+backspace"], "Delete selected session transcript/artifacts (non-invasive)"),
        d("app.tree.foldOrUp", &["ctrl+left", "alt+left"], "Fold or move up"),
        d("app.tree.unfoldOrDown", &["ctrl+right", "alt+right"], "Unfold or move down"),
        d("app.plan.toggle", &["alt+shift+p"], "Toggle plan mode"),
        d("app.history.search", &["ctrl+r"], "Search history"),
        d("app.stt.toggle", &["alt+h"], "Toggle speech-to-text"),
        d("app.irc.sidebar.toggle", &["alt+i"], "Toggle IRC sidebar"),
        d("app.transcript.browse", &[], "Browse the transcript"),
        d("app.transcript.prevTurn", &[], "Jump to previous user turn"),
        d("app.transcript.nextTurn", &[], "Jump to next user turn"),
        d("app.mode.cycle", &[], "Cycle interaction mode"),
        d("app.tasks.toggle", &["alt+t"], "Toggle tasks pane"),
        d("app.todo.toggle", &["alt+shift+t"], "Toggle todo list expansion"),
        d("app.queue.togglePane", &[], "Toggle message queue pane"),
        d("app.message.sendNow", &[], "Send message immediately"),
    ]
}

/// 원본 `KEYBINDINGS`: TUI 정의 뒤에 앱 정의.
pub fn all_keybindings(platform: &str) -> Vec<KeybindingDefinition> {
    let mut all = tui_keybindings();
    all.extend(app_keybindings(platform));
    all
}

/// 원본 `KEYBINDING_NAME_MIGRATIONS`(옛 이름 → 새 동작 ID).
const NAME_MIGRATIONS: &[(&str, &str)] = &[
    ("interrupt", "app.interrupt"),
    ("clear", "app.clear"),
    ("exit", "app.exit"),
    ("suspend", "app.suspend"),
    ("cycleThinkingLevel", "app.thinking.cycle"),
    ("cycleModelForward", "app.model.cycleForward"),
    ("cycleModelBackward", "app.model.cycleBackward"),
    ("selectModel", "app.model.select"),
    ("selectModelTemporary", "app.model.selectTemporary"),
    ("togglePlanMode", "app.plan.toggle"),
    ("historySearch", "app.history.search"),
    ("expandTools", "app.tools.expand"),
    ("toggleThinking", "app.thinking.toggle"),
    ("externalEditor", "app.editor.external"),
    ("followUp", "app.message.followUp"),
    ("queue", "app.message.queue"),
    ("dequeue", "app.message.dequeue"),
    ("pasteImage", "app.clipboard.pasteImage"),
    ("pasteText", "app.clipboard.pasteText"),
    ("copyLine", "app.clipboard.copyLine"),
    ("copyPrompt", "app.clipboard.copyPrompt"),
    ("newSession", "app.session.new"),
    ("tree", "app.session.tree"),
    ("fork", "app.session.fork"),
    ("resume", "app.session.resume"),
    ("observeSessions", "app.session.observe"),
    ("toggleSTT", "app.stt.toggle"),
    ("cursorUp", "tui.editor.cursorUp"),
    ("cursorDown", "tui.editor.cursorDown"),
    ("cursorLeft", "tui.editor.cursorLeft"),
    ("cursorRight", "tui.editor.cursorRight"),
    ("cursorWordLeft", "tui.editor.cursorWordLeft"),
    ("cursorWordRight", "tui.editor.cursorWordRight"),
    ("cursorLineStart", "tui.editor.cursorLineStart"),
    ("cursorLineEnd", "tui.editor.cursorLineEnd"),
    ("jumpForward", "tui.editor.jumpForward"),
    ("jumpBackward", "tui.editor.jumpBackward"),
    ("pageUp", "tui.editor.pageUp"),
    ("pageDown", "tui.editor.pageDown"),
    ("deleteCharBackward", "tui.editor.deleteCharBackward"),
    ("deleteCharForward", "tui.editor.deleteCharForward"),
    ("deleteWordBackward", "tui.editor.deleteWordBackward"),
    ("deleteWordForward", "tui.editor.deleteWordForward"),
    ("deleteToLineStart", "tui.editor.deleteToLineStart"),
    ("deleteToLineEnd", "tui.editor.deleteToLineEnd"),
    ("yank", "tui.editor.yank"),
    ("yankPop", "tui.editor.yankPop"),
    ("undo", "tui.editor.undo"),
    ("newLine", "tui.input.newLine"),
    ("submit", "tui.input.submit"),
    ("tab", "tui.input.tab"),
    ("copy", "tui.input.copy"),
    ("selectUp", "tui.select.up"),
    ("selectDown", "tui.select.down"),
    ("selectPageUp", "tui.select.pageUp"),
    ("selectPageDown", "tui.select.pageDown"),
    ("selectConfirm", "tui.select.confirm"),
    ("selectCancel", "tui.select.cancel"),
    ("toggleSessionNamedFilter", "app.session.togglePath"),
];

fn legacy_target(key: &str) -> Option<&'static str> {
    NAME_MIGRATIONS.iter().find(|(old, _)| *old == key).map(|(_, new)| *new)
}

/// 사용자 바인딩 항목 하나의 값: 원본은 문자열이면 단일 키, 배열이면 키 목록으로 되돌려 쓴다(파일 되쓰기에서 형태를 보존한다).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigValue {
    One(String),
    Many(Vec<String>),
}

impl ConfigValue {
    pub fn keys(&self) -> Vec<String> {
        match self {
            Self::One(k) => vec![k.clone()],
            Self::Many(v) => v.clone(),
        }
    }
}

/// 순서를 보존하는 사용자 설정(원본 `KeybindingsConfig`: 같은 키가 다시 나오면 앞 값을 덮되 자리는 처음 자리).
pub type Config = Vec<(String, ConfigValue)>;

fn set_config(config: &mut Config, key: &str, value: ConfigValue) {
    match config.iter_mut().find(|(k, _)| k == key) {
        Some((_, v)) => *v = value,
        None => config.push((key.to_string(), value)),
    }
}

/// 원본 `toKeybindingsConfig`: 객체가 아니면 빈 설정. 모르는 항목·문자열도 배열도 아닌 값·문자열이 아닌 원소가 낀 배열·키 문법이 틀린 키가
/// 하나라도 낀 항목은 통째로 무시하고, 나머지 키는 정규형(`parseKeyId().keyId`)으로 적는다. 알려진 옛 이름은 그대로 둔다(이전은 따로).
pub fn to_keybindings_config(value: &serde_json::Value, platform: &str) -> Config {
    let Some(object) = value.as_object() else { return Vec::new() };
    let known: Vec<String> = all_keybindings(platform).into_iter().map(|d| d.id).collect();
    let mut config = Config::new();
    for (key, val) in object {
        if !known.iter().any(|k| k == key) && legacy_target(key).is_none() {
            continue;
        }
        let keys: Vec<&str> = match val {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(a) => {
                let strings: Vec<&str> = a.iter().filter_map(|v| v.as_str()).collect();
                if strings.len() != a.len() {
                    continue;
                }
                strings
            }
            _ => continue,
        };
        let mut normalized: Vec<String> = Vec::new();
        for k in &keys {
            match parse_key_id(k) {
                Some(p) => normalized.push(p.key_id),
                None => {
                    normalized.clear();
                    break;
                }
            }
        }
        if normalized.len() != keys.len() {
            continue;
        }
        let value = if val.is_string() { ConfigValue::One(normalized.remove(0)) } else { ConfigValue::Many(normalized) };
        set_config(&mut config, key, value);
    }
    config
}

/// 원본 `migrateKeybindingNames`: 옛 이름을 새 ID로 옮긴다(나중 항목이 앞 항목을 덮는다). 옮긴 것이 있으면 `true`.
fn migrate_keybinding_names(raw: &serde_json::Value, platform: &str) -> (Config, bool) {
    let config = to_keybindings_config(raw, platform);
    let mut migrated = Config::new();
    let mut did = false;
    for (key, value) in config {
        match legacy_target(&key) {
            Some(new_key) => {
                set_config(&mut migrated, new_key, value);
                did = true;
            }
            None => set_config(&mut migrated, &key, value),
        }
    }
    (migrated, did)
}

/// 원본 `orderKeybindingsConfig`: 정의표 순서로, 나머지 키는 뒤에.
fn order_config(config: Config, platform: &str) -> Config {
    let mut ordered = Config::new();
    for def in all_keybindings(platform) {
        if let Some((_, v)) = config.iter().find(|(k, _)| *k == def.id) {
            ordered.push((def.id, v.clone()));
        }
    }
    for (k, v) in config {
        if !ordered.iter().any(|(o, _)| *o == k) {
            ordered.push((k, v));
        }
    }
    ordered
}

/// `JSON.stringify(config, null, 2)` + 줄바꿈과 같은 글.
fn config_to_json(config: &Config) -> String {
    let mut object = serde_json::Map::new();
    for (k, v) in config {
        let value = match v {
            ConfigValue::One(s) => serde_json::Value::String(s.clone()),
            ConfigValue::Many(list) => serde_json::Value::Array(list.iter().cloned().map(serde_json::Value::String).collect()),
        };
        object.insert(k.clone(), value);
    }
    let mut text = serde_json::to_string_pretty(&serde_json::Value::Object(object)).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    text
}

fn load_raw_config(path: &Path) -> Option<serde_json::Value> {
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Leaf {
    Absent,
    File,
    Symlink,
    Other,
}

fn leaf(path: &Path) -> std::io::Result<Leaf> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_symlink() => Ok(Leaf::Symlink),
        Ok(m) if m.is_file() => Ok(Leaf::File),
        Ok(_) => Ok(Leaf::Other),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Leaf::Absent),
        Err(e) => Err(e),
    }
}

fn not_regular() -> std::io::Error {
    std::io::Error::other("keybindings migration target is not a regular file")
}

/// 새 파일을 만든다(O_EXCL·O_NOFOLLOW). 모드가 있으면 fchmod한다.
fn write_exclusive_no_follow(path: &Path, content: &[u8], mode: Option<u32>) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(mode.unwrap_or(0o666)).open(path)?;
    file.write_all(content)?;
    if let Some(mode) = mode {
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// 원본 `copyKeybindingsBackup`: 바이트를 백업으로 복사한다(백업 경로의 끝 심볼릭 링크는 열지 않는다).
fn copy_backup(source: &Path, dest: &Path, source_kind: Leaf, dest_kind: Leaf) -> std::io::Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let mut src_opts = std::fs::OpenOptions::new();
    src_opts.read(true);
    if source_kind == Leaf::File {
        src_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut src = src_opts.open(source)?;
    let meta = src.metadata()?;
    if !meta.is_file() {
        return Err(not_regular());
    }
    let mut bytes = Vec::new();
    src.read_to_end(&mut bytes)?;
    let mode = meta.mode() & 0o777;
    if dest_kind == Leaf::Absent {
        return write_exclusive_no_follow(dest, &bytes, Some(mode));
    }
    let mut out = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW).open(dest)?;
    let dest_meta = out.metadata()?;
    if !dest_meta.is_file() {
        return Err(not_regular());
    }
    if dest_meta.dev() == meta.dev() && dest_meta.ino() == meta.ino() {
        return Ok(());
    }
    out.set_len(0)?;
    out.write_all(&bytes)?;
    out.set_permissions(std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn marker_present(marker: &Path) -> std::io::Result<(bool, Leaf)> {
    let kind = leaf(marker)?;
    // 심볼릭 링크는 끝난 표지가 아니다. 가리키는 곳이 실제로 있을 때만 옛 건너뜀을 지킨다.
    let present = kind == Leaf::File || kind == Leaf::Other || (kind == Leaf::Symlink && marker.exists());
    Ok((present, kind))
}

/// 원본 `writeMigratedKeybindings`: 백업(.bak)을 만들고 임시 파일을 거쳐 바꿔 쓴 뒤 표지(.migration-v1)를 둔다.
fn write_migrated(file: &Path, marker: &Path, marker_kind: Leaf, body: &str) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let temp = PathBuf::from(format!("{}.{}.tmp", file.display(), std::process::id()));
    let bak = PathBuf::from(format!("{}.bak", file.display()));
    let bak_kind = leaf(&bak)?;
    let temp_kind = leaf(&temp)?;
    let source_kind = leaf(file)?;
    if matches!(bak_kind, Leaf::Symlink | Leaf::Other) || matches!(temp_kind, Leaf::Symlink | Leaf::Other) || !matches!(source_kind, Leaf::File | Leaf::Symlink) {
        return Err(not_regular());
    }
    if temp_kind == Leaf::File {
        std::fs::remove_file(&temp)?;
    }
    if leaf(file)? != source_kind {
        return Err(not_regular());
    }
    let mode = if source_kind == Leaf::File { Some(std::fs::symlink_metadata(file)?.permissions().mode() & 0o777) } else { None };
    let result = (|| -> std::io::Result<()> {
        copy_backup(file, &bak, source_kind, bak_kind)?;
        write_exclusive_no_follow(&temp, body.as_bytes(), mode)?;
        let current = std::fs::symlink_metadata(file)?;
        if source_kind == Leaf::File && (current.file_type().is_symlink() || !current.is_file()) {
            return Err(not_regular());
        }
        std::fs::rename(&temp, file)?;
        if marker_kind == Leaf::Absent {
            write_exclusive_no_follow(marker, b"v1\n", Some(0o600))?;
        }
        Ok(())
    })();
    if result.is_err() && leaf(&temp).is_ok_and(|k| k == Leaf::File) {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// 원본 `loadKeybindingsConfig`: 파일이 없거나 JSON이 깨졌으면 빈 설정. 표지가 없으면 옛 이름을 새 ID로 옮기고(`write_back`이면 파일에 되쓴다).
pub fn load_keybindings_config(file: &Path, write_back: bool, platform: &str) -> Config {
    let Some(raw) = load_raw_config(file) else { return Vec::new() };
    let marker = PathBuf::from(format!("{}.migration-v1", file.display()));
    let (present, marker_kind) = match marker_present(&marker) {
        Ok(state) => state,
        Err(_) => return to_keybindings_config(&raw, platform),
    };
    let (config, migrated) = if present { (to_keybindings_config(&raw, platform), false) } else { migrate_keybinding_names(&raw, platform) };
    if write_back && migrated {
        let body = config_to_json(&order_config(config.clone(), platform));
        let _ = write_migrated(file, &marker, marker_kind, &body);
    }
    config
}

/// 원본 `migrateKeybindingsConfigFile`.
pub fn migrate_keybindings_config_file(agent_dir: &Path) {
    load_keybindings_config(&agent_dir.join("keybindings.json"), true, platform());
}

fn to_user_bindings(config: &Config) -> UserBindings {
    config.iter().map(|(k, v)| (k.clone(), Some(v.keys()))).collect()
}

/// 앱 키 관리자: 정의표(TUI + 앱)와 사용자 바인딩으로 만든 `gjc_tui` 관리자를 그대로 쓴다.
pub fn new_manager(config: &Config, platform: &str) -> KeybindingsManager {
    KeybindingsManager::new(all_keybindings(platform), to_user_bindings(config))
}

/// 원본 `KeybindingsManager.create(agentDir)`: `<agentDir>/keybindings.json`을 읽어 관리자를 만들고 전역으로 설치한다.
pub fn create(agent_dir: &Path) {
    let platform = platform();
    let config = load_keybindings_config(&agent_dir.join("keybindings.json"), true, platform);
    set_keybindings(new_manager(&config, platform));
}

/// 원본 `KeybindingsManager.inMemory()`를 전역으로 설치한다(앱 정의가 전역에 있어야 `app.*` 조회가 맞다).
pub fn install_defaults() {
    set_keybindings(new_manager(&Vec::new(), platform()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn keys(config: &Config, id: &str) -> Option<Vec<String>> {
        config.iter().find(|(k, _)| k == id).map(|(_, v)| v.keys())
    }

    #[test]
    fn 틀린_항목만_통째로_버린다() {
        let raw = json!({
            "app.message.queue": "ctrl+q",
            "app.model.select": ["ctrl+x", "bogus+"],
            "app.thinking.cycle": 5,
            "app.history.search": ["alt+h", 3],
            "unknown.action": "ctrl+z",
            "app.message.dequeue": "ALT+D",
        });
        let config = to_keybindings_config(&raw, "linux");
        assert_eq!(keys(&config, "app.message.queue"), Some(vec!["ctrl+q".into()]));
        assert_eq!(keys(&config, "app.model.select"), None);
        assert_eq!(keys(&config, "app.thinking.cycle"), None);
        assert_eq!(keys(&config, "app.history.search"), None);
        assert_eq!(keys(&config, "unknown.action"), None);
        // 키는 정규형(소문자)으로 적는다.
        assert_eq!(keys(&config, "app.message.dequeue"), Some(vec!["alt+d".into()]));
    }

    #[test]
    fn 객체가_아니면_빈_설정() {
        assert!(to_keybindings_config(&json!([1, 2]), "linux").is_empty());
        assert!(to_keybindings_config(&json!("x"), "linux").is_empty());
    }

    #[test]
    fn 정의표는_앱_동작_48개를_가진다() {
        assert_eq!(app_keybindings("linux").len(), 48);
        let m = new_manager(&vec![("app.message.queue".to_string(), ConfigValue::Many(vec![]))], "linux");
        assert!(m.get_keys("app.message.queue").is_empty());
        assert_eq!(m.get_keys("app.clear"), vec!["ctrl+c".to_string()]);
    }

    #[test]
    fn 옛_이름은_새_id로_옮긴다() {
        let (config, did) = migrate_keybinding_names(&json!({"cursorUp": "ctrl+p"}), "linux");
        assert!(did);
        assert_eq!(keys(&config, "tui.editor.cursorUp"), Some(vec!["ctrl+p".into()]));
    }
}
