//! 키 바인딩 관리자(원본 `packages/tui/src/keybindings.ts`): 동작 ID ↔ 키 ID 대응, 사용자 재정의, 충돌 감지.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use crate::key_input::{
    SHIFTED_ASCII_LETTERS, canonicalize_key_id, is_kitty_protocol_active, is_windows_terminal_session,
    matches_key_with, resolve_key_match_candidates_with,
};
use crate::keys;

/// 정의 하나: 기본 키 목록과 설명.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingDefinition {
    pub id: String,
    pub default_keys: Vec<String>,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingConflict {
    pub key: String,
    pub keybindings: Vec<String>,
}

/// 원본 `TUI_KEYBINDINGS`(정의 순서 그대로).
pub fn tui_keybindings() -> Vec<KeybindingDefinition> {
    let d = |id: &str, keys: &[&str], desc: &str| KeybindingDefinition {
        id: id.to_string(),
        default_keys: keys.iter().map(|k| k.to_string()).collect(),
        description: Some(desc.to_string()),
    };
    vec![
        d("tui.editor.cursorUp", &["up"], "Move cursor up"),
        d("tui.editor.cursorDown", &["down"], "Move cursor down"),
        d("tui.editor.cursorLeft", &["left", "ctrl+b"], "Move cursor left"),
        d("tui.editor.cursorRight", &["right", "ctrl+f"], "Move cursor right"),
        d("tui.editor.cursorWordLeft", &["alt+left", "ctrl+left", "alt+b"], "Move cursor word left"),
        d("tui.editor.cursorWordRight", &["alt+right", "ctrl+right", "alt+f"], "Move cursor word right"),
        d("tui.editor.cursorLineStart", &["home", "ctrl+a"], "Move to line start"),
        d("tui.editor.cursorLineEnd", &["end", "ctrl+e"], "Move to line end"),
        d("tui.editor.jumpForward", &["ctrl+]"], "Jump forward to character"),
        d("tui.editor.jumpBackward", &["ctrl+alt+]"], "Jump backward to character"),
        d("tui.editor.pageUp", &["pageUp"], "Page up"),
        d("tui.editor.pageDown", &["pageDown"], "Page down"),
        d("tui.editor.deleteCharBackward", &["backspace"], "Delete character backward"),
        d("tui.editor.deleteCharForward", &["delete", "ctrl+d"], "Delete character forward"),
        d("tui.editor.deleteWordBackward", &["ctrl+w", "alt+backspace", "ctrl+backspace"], "Delete word backward"),
        d("tui.editor.deleteWordForward", &["alt+delete", "alt+d"], "Delete word forward"),
        d("tui.editor.deleteToLineStart", &["ctrl+u"], "Delete to line start"),
        d("tui.editor.deleteToLineEnd", &["ctrl+k"], "Delete to line end"),
        d("tui.editor.yank", &["ctrl+y"], "Yank"),
        d("tui.editor.yankPop", &["alt+y"], "Yank pop"),
        d("tui.editor.undo", &["ctrl+-", "ctrl+_"], "Undo"),
        d("tui.input.newLine", &["shift+enter"], "Insert newline"),
        d("tui.input.submit", &["enter"], "Submit input"),
        d("tui.input.tab", &["tab"], "Tab / autocomplete"),
        d("tui.select.up", &["up"], "Move selection up"),
        d("tui.select.down", &["down"], "Move selection down"),
        d("tui.select.pageUp", &["pageUp"], "Selection page up"),
        d("tui.select.pageDown", &["pageDown"], "Selection page down"),
        d("tui.select.confirm", &["enter"], "Confirm selection"),
        d("tui.select.cancel", &["escape", "ctrl+c"], "Cancel selection"),
        d("tui.global.debug", &["shift+ctrl+d"], "Toggle debug overlay"),
    ]
}

const SHIFTED_SYMBOL_KEYS: &[&str] =
    &["!", "@", "#", "$", "%", "^", "&", "*", "(", ")", "_", "+", "{", "}", "|", ":", "<", ">", "?", "~"];

fn normalize_key_id(key: &str) -> String {
    let normalized = key.to_lowercase();
    if let Some(head) = normalized.strip_suffix("pageup") {
        return format!("{head}pageUp");
    }
    if let Some(head) = normalized.strip_suffix("pagedown") {
        return format!("{head}pageDown");
    }
    normalized
}

fn normalize_keys(keys: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for key in keys {
        let n = normalize_key_id(key);
        if seen.insert(n.clone()) {
            result.push(n);
        }
    }
    result
}

/// 사용자 바인딩: 순서를 보존하는 (동작 ID → 키 목록 또는 미정의) 목록.
pub type UserBindings = Vec<(String, Option<Vec<String>>)>;

/// 동작 ID → 정규화된 키 목록. 원본 `getResolvedBindings`의 값(키가 하나면 단일 값).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolvedKeys {
    One(String),
    Many(Vec<String>),
}

pub struct KeybindingsManager {
    definitions: Vec<KeybindingDefinition>,
    user_bindings: UserBindings,
    keys_by_id: Vec<(String, Vec<String>)>,
    conflicts: Vec<KeybindingConflict>,
    bindings_by_canonical_key: HashMap<String, HashSet<String>>,
    bindings_by_shifted_symbol: HashMap<String, HashSet<String>>,
}

impl KeybindingsManager {
    pub fn new(definitions: Vec<KeybindingDefinition>, user_bindings: UserBindings) -> Self {
        let mut m = Self {
            definitions,
            user_bindings,
            keys_by_id: Vec::new(),
            conflicts: Vec::new(),
            bindings_by_canonical_key: HashMap::new(),
            bindings_by_shifted_symbol: HashMap::new(),
        };
        m.rebuild();
        m
    }

    fn rebuild(&mut self) {
        self.keys_by_id.clear();
        self.conflicts.clear();
        self.bindings_by_canonical_key.clear();
        self.bindings_by_shifted_symbol.clear();
        let mut user_claims: Vec<(String, Vec<String>)> = Vec::new();
        for (keybinding, keys) in &self.user_bindings {
            if !self.definitions.iter().any(|d| &d.id == keybinding) {
                continue;
            }
            for key in normalize_keys(keys.as_deref().unwrap_or(&[])) {
                match user_claims.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, set)) => {
                        if !set.contains(keybinding) {
                            set.push(keybinding.clone());
                        }
                    }
                    None => user_claims.push((key, vec![keybinding.clone()])),
                }
            }
        }
        for (key, kbs) in user_claims {
            if kbs.len() > 1 {
                self.conflicts.push(KeybindingConflict { key, keybindings: kbs });
            }
        }
        for def in &self.definitions {
            let user = self.user_bindings.iter().find(|(id, _)| id == &def.id).and_then(|(_, v)| v.as_ref());
            let keys = match user {
                None => normalize_keys(&def.default_keys),
                Some(k) => normalize_keys(k),
            };
            for key in &keys {
                if let Some(canonical) = canonicalize_key_id(key) {
                    self.bindings_by_canonical_key.entry(canonical).or_default().insert(def.id.clone());
                }
                if SHIFTED_SYMBOL_KEYS.contains(&key.as_str()) {
                    self.bindings_by_shifted_symbol.entry(key.clone()).or_default().insert(def.id.clone());
                }
            }
            self.keys_by_id.push((def.id.clone(), keys));
        }
    }

    fn keys_of(&self, id: &str) -> &[String] {
        self.keys_by_id.iter().find(|(k, _)| k == id).map_or(&[][..], |(_, v)| v.as_slice())
    }

    /// 입력이 이 동작에 묶인 키와 맞는가(전역 kitty 상태 사용).
    pub fn matches(&self, data: &str, keybinding: &str) -> bool {
        self.matches_with(data, keybinding, is_kitty_protocol_active(), is_windows_terminal_session())
    }

    pub fn matches_with(&self, data: &str, keybinding: &str, kitty: bool, windows_terminal: bool) -> bool {
        let b = data.as_bytes();
        if b.len() == 1 {
            let code = b[0];
            if (0x20..=0x7e).contains(&code) {
                let canonical = if code == 0x20 {
                    "space"
                } else if code.is_ascii_uppercase() {
                    SHIFTED_ASCII_LETTERS[(code - b'A') as usize]
                } else {
                    data
                };
                return self.bindings_by_canonical_key.get(canonical).is_some_and(|set| set.contains(keybinding));
            }
            if code > 0x7f {
                return false;
            }
            if code == 0x08 {
                let resolved = if windows_terminal { "ctrl+backspace" } else { "backspace" };
                return self.bindings_by_canonical_key.get(resolved).is_some_and(|set| set.contains(keybinding));
            }
            let resolved = resolve_key_match_candidates_with(data, kitty, windows_terminal);
            if resolved.primary.as_deref().is_some_and(|p| self.bindings_by_canonical_key.get(p).is_some_and(|set| set.contains(keybinding))) {
                return true;
            }
            return resolved.secondary.as_deref().is_some_and(|s| self.bindings_by_canonical_key.get(s).is_some_and(|set| set.contains(keybinding)));
        }
        if b.is_empty() || b[0] != 0x1b {
            return false;
        }

        let resolved = resolve_key_match_candidates_with(data, kitty, windows_terminal);
        if resolved.use_fallback {
            let keys = self.keys_of(keybinding);
            for key in keys {
                if matches_key_with(data, key, kitty, windows_terminal) {
                    return true;
                }
            }
            // shift+- 가 미국 배열에서 `_`가 되는 식의 시프트 기호 키 처리
            let Some(parsed) = keys::parse_key(data, kitty) else { return false };
            let Some(key_name) = parsed.strip_prefix("shift+") else { return false };
            if !SHIFTED_SYMBOL_KEYS.contains(&key_name) {
                return false;
            }
            return keys.iter().any(|k| k == key_name);
        }

        if let Some(primary) = resolved.primary.as_deref() {
            if self.bindings_by_canonical_key.get(primary).is_some_and(|set| set.contains(keybinding)) {
                return true;
            }
            if let Some(key_name) = primary.strip_prefix("shift+")
                && SHIFTED_SYMBOL_KEYS.contains(&key_name)
                && self.bindings_by_shifted_symbol.get(key_name).is_some_and(|set| set.contains(keybinding))
            {
                return true;
            }
        }
        resolved.secondary.as_deref().is_some_and(|s| self.bindings_by_canonical_key.get(s).is_some_and(|set| set.contains(keybinding)))
    }

    pub fn get_keys(&self, keybinding: &str) -> Vec<String> {
        self.keys_of(keybinding).to_vec()
    }

    pub fn get_definition(&self, keybinding: &str) -> Option<&KeybindingDefinition> {
        self.definitions.iter().find(|d| d.id == keybinding)
    }

    pub fn get_conflicts(&self) -> Vec<KeybindingConflict> {
        self.conflicts.clone()
    }

    pub fn set_user_bindings(&mut self, user_bindings: UserBindings) {
        self.user_bindings = user_bindings;
        self.rebuild();
    }

    pub fn get_user_bindings(&self) -> UserBindings {
        self.user_bindings.clone()
    }

    pub fn get_resolved_bindings(&self) -> Vec<(String, ResolvedKeys)> {
        self.definitions
            .iter()
            .map(|d| {
                let keys = self.keys_of(&d.id);
                let v = if keys.len() == 1 { ResolvedKeys::One(keys[0].clone()) } else { ResolvedKeys::Many(keys.to_vec()) };
                (d.id.clone(), v)
            })
            .collect()
    }
}

/// 정의들 사이의 기본 키 중복(둘 이상의 동작이 같은 기본 키를 쓰는 경우).
pub fn detect_default_key_collisions(definitions: &[KeybindingDefinition]) -> Vec<KeybindingConflict> {
    let mut claims: Vec<(String, Vec<String>)> = Vec::new();
    for def in definitions {
        for key in normalize_keys(&def.default_keys) {
            match claims.iter_mut().find(|(k, _)| *k == key) {
                Some((_, set)) => {
                    if !set.contains(&def.id) {
                        set.push(def.id.clone());
                    }
                }
                None => claims.push((key, vec![def.id.clone()])),
            }
        }
    }
    claims.into_iter().filter(|(_, v)| v.len() > 1).map(|(key, keybindings)| KeybindingConflict { key, keybindings }).collect()
}

static GLOBAL: OnceLock<Mutex<Option<KeybindingsManager>>> = OnceLock::new();

fn global() -> &'static Mutex<Option<KeybindingsManager>> {
    GLOBAL.get_or_init(|| Mutex::new(None))
}

pub fn set_keybindings(manager: KeybindingsManager) {
    *global().lock().expect("전역 바인딩 잠금") = Some(manager);
}

/// 전역 관리자에 접근한다(없으면 기본 TUI 바인딩으로 만든다).
pub fn with_keybindings<R>(f: impl FnOnce(&KeybindingsManager) -> R) -> R {
    let mut guard = global().lock().expect("전역 바인딩 잠금");
    let m = guard.get_or_insert_with(|| KeybindingsManager::new(tui_keybindings(), Vec::new()));
    f(m)
}
