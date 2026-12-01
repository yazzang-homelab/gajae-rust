//! 슬래시 자동완성의 겉 제공자(원본 `modes/prompt-action-autocomplete.ts`의 `PromptActionAutocompleteProvider`).
//!
//! 안쪽 `CombinedAutocompleteProvider`의 슬래시 제안에서 `skill:*` 항목을 빼고, 스킬 명령은 따로(이름·`skill-이름` 별칭·스킬 이름·설명에
//! 대해 퍼지/포함 일치) 찾아 합친 뒤 원본 `sortSlashCommandSuggestions` 차례로 다시 늘어놓는다. 둘을 합친 결과는 원본처럼 종류
//! (`slash-command`)가 빠져 기본 열 폭을 쓴다. 문장 속 `/skill:…` 토큰도 스킬 제안을 띄운다.
//!
//! 원본과 다른 점: `#` 프롬프트 동작(새 세션·도움말·줄 복사·붙여넣기·커서 이동 등)과 이모지 제안은 없다(안쪽 제공자로 넘긴다).

use std::collections::HashMap;
use std::sync::LazyLock;

use gjc_tui::autocomplete::{
    AutocompleteItem, AutocompleteProvider, AutocompleteSuggestions, CombinedAutocompleteProvider, CompletionResult, ForceSuggestions, InlineReplace, SyncSlashCompletion, autocomplete_fuzzy_match,
    autocomplete_fuzzy_score, extract_slash_command_token_prefix, get_slash_command_match_rank, has_inline_code_delimiter, is_inside_inline_code_span, normalize_fuzzy_text,
};
use regex::Regex;

/// 자동완성 목록에 오르는 명령 하나의 요약(원본 `SlashCommand`의 이름·설명·우선순위).
pub struct CommandMeta {
    pub name: String,
    pub description: Option<String>,
    pub priority: Option<f64>,
}

struct Meta {
    index: usize,
    lower_name: String,
    normalized_name: String,
    normalized_description: Option<String>,
    priority: Option<f64>,
}

struct SkillMeta {
    name: String,
    description: Option<String>,
    lower_skill_name: String,
    search_targets: Vec<String>,
    collision_targets: Vec<String>,
}

pub struct PromptActionProvider {
    base: CombinedAutocompleteProvider,
    meta: HashMap<String, Meta>,
    skills: Vec<SkillMeta>,
    /// 스킬 제안에서 고른 항목의 값(원본 `normalizedSkillCommand` 표지 대신).
    skill_values: std::collections::HashSet<String>,
}

static RAW_SLASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\s)(/\S*)$").expect("regex"));

/// 원본 `ADVANCED_SLASH_COMMAND_PRIORITIES`.
fn advanced_priority(value: &str) -> f64 {
    if value == "grok-build-usage" { -100.0 } else { 0.0 }
}

fn is_ascii(s: &str) -> bool {
    s.bytes().all(|b| b < 0x80)
}

impl PromptActionProvider {
    pub fn new(base: CombinedAutocompleteProvider, commands: Vec<CommandMeta>) -> Self {
        let mut meta = HashMap::new();
        let mut skills = Vec::new();
        let mut skill_values = std::collections::HashSet::new();
        for (index, c) in commands.into_iter().enumerate() {
            if let Some(skill_name) = c.name.strip_prefix("skill:") {
                let name = normalize_fuzzy_text(&c.name);
                let alias = normalize_fuzzy_text(&format!("skill-{skill_name}"));
                let description = normalize_fuzzy_text(c.description.as_deref().unwrap_or(""));
                skills.push(SkillMeta {
                    name: c.name.clone(),
                    description: c.description.clone(),
                    lower_skill_name: skill_name.to_lowercase(),
                    search_targets: vec![name.clone(), alias.clone(), normalize_fuzzy_text(skill_name), description.clone()],
                    collision_targets: vec![name, alias, description],
                });
                skill_values.insert(c.name.clone());
            }
            // 원본 `Map.set`: 같은 이름이면 나중 것이 덮는다.
            meta.insert(
                c.name.clone(),
                Meta {
                    index,
                    lower_name: c.name.to_lowercase(),
                    normalized_name: normalize_fuzzy_text(&c.name),
                    normalized_description: c.description.as_ref().map(|d| normalize_fuzzy_text(&d.to_lowercase())),
                    priority: c.priority,
                },
            );
        }
        PromptActionProvider { base, meta, skills, skill_values }
    }

    /// 원본 `#getSkillCommandSuggestions`(`includeEmpty: false`).
    fn skill_suggestions(&self, text_before_cursor: &str) -> Option<(Vec<AutocompleteItem>, String)> {
        let prefix = extract_slash_command_token_prefix(text_before_cursor)?;
        let query = prefix[1..].to_lowercase();
        if query.is_empty() {
            return None;
        }
        let normalized_query = normalize_fuzzy_text(&match query.strip_prefix("skill-") {
            Some(rest) => format!("skill:{rest}"),
            None => query.clone(),
        });
        if normalized_query.is_empty() {
            return None;
        }
        let exact_non_skill = self.meta.contains_key(&query) && !query.starts_with("skill:");
        let mut items: Vec<(AutocompleteItem, f64)> = self
            .skills
            .iter()
            .filter_map(|s| {
                if exact_non_skill && query == s.lower_skill_name {
                    return None;
                }
                let targets = if exact_non_skill { &s.collision_targets } else { &s.search_targets };
                if !targets.iter().any(|t| autocomplete_fuzzy_match(&normalized_query, t) || t.contains(&normalized_query)) {
                    return None;
                }
                let best = targets
                    .iter()
                    .map(|t| if autocomplete_fuzzy_match(&normalized_query, t) { autocomplete_fuzzy_score(&normalized_query, t) } else if t.contains(&normalized_query) { 60.0 } else { 0.0 })
                    .fold(f64::NEG_INFINITY, f64::max);
                Some((AutocompleteItem { value: s.name.clone(), label: s.name.clone(), description: s.description.clone(), hint: None }, best))
            })
            .collect();
        if items.is_empty() {
            return None;
        }
        // 안정 정렬(원본 `Array.prototype.sort`도 안정).
        items.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        Some((items.into_iter().map(|(i, _)| i).collect(), prefix))
    }

    /// 원본 `sortSlashCommandSuggestions`.
    fn sort(&self, items: Vec<AutocompleteItem>, prefix: &str) -> Vec<AutocompleteItem> {
        let query = prefix.get(1..).unwrap_or("").to_lowercase();
        let normalized_query = normalize_fuzzy_text(&query);
        let mut keyed: Vec<(u32, f64, f64, usize, usize, AutocompleteItem)> = items
            .into_iter()
            .enumerate()
            .map(|(index, item)| {
                let m = self.meta.get(&item.value);
                let command_index = m.map_or(index, |m| m.index);
                let lower_name = m.map_or_else(|| item.value.to_lowercase(), |m| m.lower_name.clone());
                let normalized_name = m.map_or_else(|| normalize_fuzzy_text(&item.value), |m| m.normalized_name.clone());
                let normalized_desc = m.and_then(|m| m.normalized_description.clone()).unwrap_or_else(|| normalize_fuzzy_text(&item.description.as_deref().unwrap_or("").to_lowercase()));
                let name_score = if autocomplete_fuzzy_match(&normalized_query, &normalized_name) { autocomplete_fuzzy_score(&normalized_query, &normalized_name) } else { 0.0 };
                let desc_score = if autocomplete_fuzzy_match(&normalized_query, &normalized_desc) { autocomplete_fuzzy_score(&normalized_query, &normalized_desc) * 0.5 } else { 0.0 };
                let rank = if is_ascii(&format!("{query}{}", item.value)) { get_slash_command_match_rank(&query, &lower_name) } else { 4 };
                let priority = m.and_then(|m| m.priority).unwrap_or_else(|| advanced_priority(&item.value));
                (rank, priority, name_score.max(desc_score), command_index, index, item)
            })
            .collect();
        keyed.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
                .then(b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
                .then(a.3.cmp(&b.3))
                .then(a.4.cmp(&b.4))
        });
        keyed.into_iter().map(|k| k.5).collect()
    }

    /// 원본 `mergeAutocompleteSuggestions` + 정렬. 둘 다 있으면 종류가 빠진다(원본은 `{items, prefix}`만 새로 만든다).
    fn merge(&self, base: Option<AutocompleteSuggestions>, skills: Option<(Vec<AutocompleteItem>, String)>) -> Option<AutocompleteSuggestions> {
        let merged = match (base, skills) {
            (None, None) => return None,
            (Some(b), None) => b,
            (None, Some((items, prefix))) => AutocompleteSuggestions { items, prefix, kind: None },
            (Some(b), Some((items, prefix))) => {
                if b.prefix != prefix {
                    b
                } else {
                    let mut seen = std::collections::HashSet::new();
                    let all: Vec<AutocompleteItem> = b.items.into_iter().chain(items).filter(|i| seen.insert(format!("{}\0{}", i.value, i.label))).collect();
                    AutocompleteSuggestions { items: all, prefix: b.prefix, kind: None }
                }
            }
        };
        let items = self.sort(merged.items, &merged.prefix);
        Some(AutocompleteSuggestions { items, ..merged })
    }
}

/// 원본 `withoutSkillCommandSuggestions`.
fn without_skills(s: Option<AutocompleteSuggestions>) -> Option<AutocompleteSuggestions> {
    let mut s = s?;
    s.items.retain(|i| !i.value.to_lowercase().starts_with("skill:"));
    (!s.items.is_empty()).then_some(s)
}

impl AutocompleteProvider for PromptActionProvider {
    fn get_suggestions(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize) -> Option<AutocompleteSuggestions> {
        let current_line = lines.get(cursor_line).map_or("", String::as_str);
        let text_before_cursor = &current_line[..cursor_col.min(current_line.len())];
        let raw = RAW_SLASH.captures(text_before_cursor).and_then(|c| c.get(1)).map(|m| m.as_str().to_string());
        let slash = extract_slash_command_token_prefix(text_before_cursor);
        let inside_code = raw.as_ref().is_some_and(|r| {
            let token_start = text_before_cursor.len() - r.len();
            let mut before: Vec<&str> = lines.iter().take(cursor_line).map(String::as_str).collect();
            before.push(&text_before_cursor[..token_start]);
            has_inline_code_delimiter(r) || is_inside_inline_code_span(&before.join("\n"))
        });
        if slash.is_some() && !inside_code {
            let base = without_skills(self.base.get_suggestions(lines, cursor_line, cursor_col));
            // 원본 `isRootPathSuggestionResult`: `/`로 시작하는 경로 제안이면 그대로.
            if base.as_ref().is_some_and(|b| b.prefix.starts_with('/') && b.items.iter().any(|i| i.value.starts_with('/'))) {
                return base;
            }
            let skills = self.skill_suggestions(text_before_cursor);
            return self.merge(base, skills);
        }
        if raw.is_some() && inside_code {
            return without_skills(self.base.get_suggestions(lines, cursor_line, cursor_col));
        }
        self.base.get_suggestions(lines, cursor_line, cursor_col)
    }

    fn apply_completion(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize, item: &AutocompleteItem, prefix: &str) -> CompletionResult {
        if prefix.starts_with('/') && self.skill_values.contains(&item.value) {
            let current_line = lines.get(cursor_line).map_or("", String::as_str);
            let cursor_col = cursor_col.min(current_line.len());
            let before_prefix = &current_line[..cursor_col.saturating_sub(prefix.len())];
            let after_cursor = &current_line[cursor_col..];
            let separator = if after_cursor.is_empty() { " " } else { "" };
            let mut new_lines = lines.to_vec();
            new_lines[cursor_line] = format!("{before_prefix}/{}{separator}{after_cursor}", item.value);
            return CompletionResult { lines: new_lines, cursor_line, cursor_col: before_prefix.len() + item.value.len() + 1 + separator.len(), on_applied: None };
        }
        self.base.apply_completion(lines, cursor_line, cursor_col, item, prefix)
    }

    fn get_inline_hint(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize) -> Option<String> {
        self.base.get_inline_hint(lines, cursor_line, cursor_col)
    }

    fn try_sync_slash_completion(&mut self, text_before_cursor: &str) -> Option<SyncSlashCompletion> {
        let base = self.base.try_sync_slash_completion(text_before_cursor).map(|s| AutocompleteSuggestions { items: s.items, prefix: s.prefix, kind: None });
        let skills = self.skill_suggestions(text_before_cursor);
        self.merge(without_skills(base), skills).map(|s| SyncSlashCompletion { items: s.items, prefix: s.prefix })
    }

    fn try_sync_inline_replace(&mut self, text_before_cursor: &str) -> Option<InlineReplace> {
        self.base.try_sync_inline_replace(text_before_cursor)
    }

    fn supports_force_file_suggestions(&self) -> bool {
        self.base.supports_force_file_suggestions()
    }

    fn get_force_file_suggestions(&mut self, lines: &[String], cursor_line: usize, cursor_col: usize) -> Option<ForceSuggestions> {
        self.base.get_force_file_suggestions(lines, cursor_line, cursor_col)
    }

    fn should_trigger_file_completion(&self, lines: &[String], cursor_line: usize, cursor_col: usize) -> bool {
        self.base.should_trigger_file_completion(lines, cursor_line, cursor_col)
    }
}
