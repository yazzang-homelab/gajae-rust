//! 세션 트리 선택기(원본 `components/tree-selector.ts`의 `TreeSelectorComponent`·`TreeList`·`SearchLine`·`LabelInput`).
//! 항목은 세션 파일의 줄 그대로의 JSON(`serde_json::Value`)을 받는다. 원본 `SessionTreeNode`는 `{ entry, children, label }`이다.
//! 원본의 "트리가 비어 있으면 100ms 뒤 취소"는 시계가 없는 이 층에서 하지 않는다: 호출자가 빈 트리면 열지 않는다.

use std::collections::{HashMap, HashSet};

use gjc_tui::component::Component;
use gjc_tui::components::{Input, Spacer, Text, TruncatedText};
use gjc_tui::key_input::{extract_printable_text, matches_key};
use gjc_tui::text::Ellipsis;
use gjc_tui::utils::truncate_to_width;
use serde_json::Value;

use super::keybinding_matchers::matches_app_interrupt;
use super::dynamic_border::DynamicBorder;
use crate::theme_keys::{ThemeBg, ThemeColor};
use crate::theme_state::theme;
use crate::tool_render::render_utils::shorten_path;

/// 엔트리 id와 새 꼬리표(없으면 지움)를 받는 콜백.
pub type LabelHook = Box<dyn FnMut(&str, Option<&str>)>;

#[derive(Clone, Debug)]
pub struct TreeNode {
    pub entry: Value,
    pub children: Vec<TreeNode>,
    pub label: Option<String>,
}

impl TreeNode {
    fn id(&self) -> &str {
        self.entry.get("id").and_then(Value::as_str).unwrap_or("")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMode {
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
}

impl FilterMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "no-tools" => Self::NoTools,
            "user-only" => Self::UserOnly,
            "labeled-only" => Self::LabeledOnly,
            "all" => Self::All,
            _ => Self::Default,
        }
    }
    const CYCLE: [FilterMode; 5] = [Self::Default, Self::NoTools, Self::UserOnly, Self::LabeledOnly, Self::All];
}

struct Gutter {
    position: usize,
    show: bool,
}

struct FlatNode {
    entry: Value,
    label: Option<String>,
    indent: usize,
    show_connector: bool,
    is_last: bool,
    gutters: Vec<Gutter>,
    is_virtual_root_child: bool,
}

impl FlatNode {
    fn id(&self) -> &str {
        self.entry.get("id").and_then(Value::as_str).unwrap_or("")
    }
    fn parent_id(&self) -> Option<&str> {
        self.entry.get("parentId").and_then(Value::as_str)
    }
    fn kind(&self) -> &str {
        self.entry.get("type").and_then(Value::as_str).unwrap_or("")
    }
    fn role(&self) -> Option<&str> {
        self.entry.get("message").and_then(|m| m.get("role")).and_then(Value::as_str)
    }
}

enum ListEvent {
    Select(String),
    Cancel,
    LabelEdit(String, Option<String>),
}

struct TreeList {
    flat: Vec<FlatNode>,
    filtered: Vec<usize>,
    selected: usize,
    filter_mode: FilterMode,
    search: String,
    tool_calls: HashMap<String, (String, Value)>,
    multiple_roots: bool,
    active_path: HashSet<String>,
    last_selected_id: Option<String>,
    current_leaf: Option<String>,
    max_visible: usize,
    events: Vec<ListEvent>,
}

fn has_text(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(a)) => a.iter().any(|c| c.get("type").and_then(Value::as_str) == Some("text") && c.get("text").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty())),
        _ => false,
    }
}

fn extract_content(content: Option<&Value>) -> String {
    const MAX: usize = 200;
    match content {
        Some(Value::String(s)) => s.chars().take(MAX).collect(),
        Some(Value::Array(a)) => {
            let mut result = String::new();
            for c in a {
                if c.get("type").and_then(Value::as_str) == Some("text") {
                    result.push_str(c.get("text").and_then(Value::as_str).unwrap_or(""));
                    if result.chars().count() >= MAX {
                        return result.chars().take(MAX).collect();
                    }
                }
            }
            result
        }
        _ => String::new(),
    }
}

fn normalize(s: &str) -> String {
    s.replace(['\n', '\t'], " ").trim().to_string()
}

fn truthy_str(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

fn home() -> Option<String> {
    std::env::var("HOME").ok()
}

fn short(p: &str) -> String {
    shorten_path(p, home().as_deref())
}

fn join_paths(args: &Value, fallback_key: &str, fallback: &str) -> String {
    match args.get("paths") {
        Some(Value::Array(a)) => a.iter().map(|x| x.as_str().map(str::to_string).unwrap_or_else(|| x.to_string())).collect::<Vec<_>>().join(", "),
        _ => truthy_str(args.get(fallback_key)).unwrap_or_else(|| fallback.to_string()),
    }
}

fn format_tool_call(name: &str, args: &Value) -> String {
    let path_arg = || truthy_str(args.get("path")).or_else(|| truthy_str(args.get("file_path"))).unwrap_or_default();
    match name {
        "read" => {
            let mut display = short(&path_arg());
            let offset = args.get("offset").and_then(Value::as_i64);
            let limit = args.get("limit").and_then(Value::as_i64);
            if offset.is_some() || limit.is_some() {
                let start = offset.unwrap_or(1);
                let end = limit.map(|l| start + l - 1).filter(|e| *e != 0);
                display.push_str(&format!(":{start}{}", end.map(|e| format!("-{e}")).unwrap_or_default()));
            }
            format!("[read: {display}]")
        }
        "write" => format!("[write: {}]", short(&path_arg())),
        "edit" => format!("[edit: {}]", short(&path_arg())),
        "bash" => {
            let raw = truthy_str(args.get("command")).unwrap_or_default();
            let cmd: String = raw.replace(['\n', '\t'], " ").trim().chars().take(50).collect();
            format!("[bash: {cmd}{}]", if raw.chars().count() > 50 { "..." } else { "" })
        }
        "search" => {
            let pattern = truthy_str(args.get("pattern")).unwrap_or_default();
            format!("[search: /{pattern}/ in {}]", short(&join_paths(args, "path", ".")))
        }
        "find" => format!("[find: {}]", short(&join_paths(args, "pattern", "."))),
        "ls" => format!("[ls: {}]", short(&truthy_str(args.get("path")).unwrap_or_else(|| ".".into()))),
        _ => {
            let json = args.to_string();
            let cut: String = json.chars().take(40).collect();
            format!("[{name}: {cut}{}]", if json.chars().count() > 40 { "..." } else { "" })
        }
    }
}

impl TreeList {
    fn new(tree: &[TreeNode], current_leaf: Option<String>, max_visible: usize, mode: FilterMode) -> Self {
        let mut me = Self {
            flat: Vec::new(),
            filtered: Vec::new(),
            selected: 0,
            filter_mode: mode,
            search: String::new(),
            tool_calls: HashMap::new(),
            multiple_roots: tree.len() > 1,
            active_path: HashSet::new(),
            last_selected_id: None,
            current_leaf,
            max_visible,
            events: Vec::new(),
        };
        me.flatten(tree);
        me.build_active_path();
        me.apply_filter();
        let target = me.current_leaf.clone();
        me.selected = me.nearest_visible(target.as_deref());
        me.last_selected_id = me.filtered.get(me.selected).map(|&i| me.flat[i].id().to_string());
        me
    }

    fn index_by_id(&self) -> HashMap<&str, usize> {
        self.flat.iter().enumerate().map(|(i, f)| (f.id(), i)).collect()
    }

    fn build_active_path(&mut self) {
        let mut set = HashSet::new();
        if let Some(leaf) = self.current_leaf.clone() {
            let map = self.index_by_id();
            let mut cur = Some(leaf);
            while let Some(id) = cur {
                if !set.insert(id.clone()) {
                    break;
                }
                let Some(&i) = map.get(id.as_str()) else { break };
                cur = self.flat[i].parent_id().map(str::to_string);
            }
        }
        self.active_path = set;
    }

    fn nearest_visible(&self, entry_id: Option<&str>) -> usize {
        if self.filtered.is_empty() {
            return 0;
        }
        let map = self.index_by_id();
        let visible: HashMap<&str, usize> = self.filtered.iter().enumerate().map(|(pos, &i)| (self.flat[i].id(), pos)).collect();
        let mut cur = entry_id;
        let mut seen = HashSet::new();
        while let Some(id) = cur {
            if let Some(&pos) = visible.get(id) {
                return pos;
            }
            if !seen.insert(id) {
                break;
            }
            let Some(&i) = map.get(id) else { break };
            cur = self.flat[i].parent_id();
        }
        self.filtered.len() - 1
    }

    fn clamp(&mut self) {
        self.selected = if self.filtered.is_empty() { 0 } else { self.selected.min(self.filtered.len() - 1) };
    }

    fn flatten(&mut self, roots: &[TreeNode]) {
        self.tool_calls.clear();
        // 현재 leaf를 품은 가지(앞에 놓는다): 선위순회 목록을 거꾸로 훑어 자식 먼저 처리한다.
        let mut contains: HashMap<&str, bool> = HashMap::new();
        {
            let mut all: Vec<&TreeNode> = Vec::new();
            let mut stack: Vec<&TreeNode> = roots.iter().collect();
            while let Some(n) = stack.pop() {
                all.push(n);
                for c in n.children.iter().rev() {
                    stack.push(c);
                }
            }
            for n in all.iter().rev() {
                let mut has = self.current_leaf.as_deref() == Some(n.id());
                for c in &n.children {
                    if contains.get(c.id()).copied().unwrap_or(false) {
                        has = true;
                    }
                }
                contains.insert(n.id(), has);
            }
        }
        let active = |n: &TreeNode| contains.get(n.id()).copied().unwrap_or(false);
        let multiple = roots.len() > 1;
        let mut ordered: Vec<&TreeNode> = roots.iter().collect();
        ordered.sort_by_key(|n| std::cmp::Reverse(active(n)));
        struct Item<'a> {
            node: &'a TreeNode,
            indent: usize,
            just_branched: bool,
            show_connector: bool,
            is_last: bool,
            gutters: Vec<(usize, bool)>,
            virtual_root_child: bool,
        }
        let mut stack: Vec<Item> = Vec::new();
        for i in (0..ordered.len()).rev() {
            stack.push(Item { node: ordered[i], indent: usize::from(multiple), just_branched: multiple, show_connector: multiple, is_last: i == ordered.len() - 1, gutters: Vec::new(), virtual_root_child: multiple });
        }
        let mut result: Vec<FlatNode> = Vec::new();
        while let Some(it) = stack.pop() {
            let entry = &it.node.entry;
            if entry.get("type").and_then(Value::as_str) == Some("message")
                && entry.get("message").and_then(|m| m.get("role")).and_then(Value::as_str) == Some("assistant")
                && let Some(Value::Array(blocks)) = entry.get("message").and_then(|m| m.get("content"))
            {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("toolCall")
                        && let Some(id) = b.get("id").and_then(Value::as_str)
                    {
                        self.tool_calls.insert(id.to_string(), (b.get("name").and_then(Value::as_str).unwrap_or("").to_string(), b.get("arguments").cloned().unwrap_or(Value::Null)));
                    }
                }
            }
            result.push(FlatNode {
                entry: it.node.entry.clone(),
                label: it.node.label.clone(),
                indent: it.indent,
                show_connector: it.show_connector,
                is_last: it.is_last,
                gutters: it.gutters.iter().map(|&(position, show)| Gutter { position, show }).collect(),
                is_virtual_root_child: it.virtual_root_child,
            });
            let children = &it.node.children;
            let multiple_children = children.len() > 1;
            let mut ordered_children: Vec<&TreeNode> = children.iter().filter(|c| active(c)).collect();
            ordered_children.extend(children.iter().filter(|c| !active(c)));
            let child_indent = if multiple_children || (it.just_branched && it.indent > 0) { it.indent + 1 } else { it.indent };
            let connector_displayed = it.show_connector && !it.virtual_root_child;
            let display_indent = if self.multiple_roots { it.indent.saturating_sub(1) } else { it.indent };
            let connector_position = display_indent.saturating_sub(1);
            let mut child_gutters = it.gutters.clone();
            if connector_displayed {
                child_gutters.push((connector_position, !it.is_last));
            }
            for i in (0..ordered_children.len()).rev() {
                stack.push(Item {
                    node: ordered_children[i],
                    indent: child_indent,
                    just_branched: multiple_children,
                    show_connector: multiple_children,
                    is_last: i == ordered_children.len() - 1,
                    gutters: child_gutters.clone(),
                    virtual_root_child: false,
                });
            }
        }
        self.flat = result;
    }

    fn searchable_text(f: &FlatNode) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(l) = &f.label {
            parts.push(l.clone());
        }
        let e = &f.entry;
        let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        match f.kind() {
            "message" => {
                let msg = e.get("message");
                parts.push(f.role().unwrap_or("").to_string());
                let content = msg.and_then(|m| m.get("content"));
                let truthy = match content {
                    Some(Value::String(s)) => !s.is_empty(),
                    Some(Value::Array(_) | Value::Object(_)) => true,
                    _ => false,
                };
                if truthy {
                    parts.push(extract_content(content));
                }
                if f.role() == Some("bashExecution")
                    && let Some(c) = msg.and_then(|m| m.get("command")).and_then(Value::as_str).filter(|c| !c.is_empty())
                {
                    parts.push(c.to_string());
                }
            }
            "custom_message" => {
                parts.push(s("customType"));
                match e.get("content") {
                    Some(Value::String(c)) => parts.push(c.clone()),
                    other => parts.push(extract_content(other)),
                }
            }
            "compaction" => parts.push("compaction".into()),
            "branch_summary" => {
                parts.push("branch summary".into());
                parts.push(s("summary"));
            }
            "model_change" => {
                parts.push("model".into());
                parts.push(s("model"));
            }
            "thinking_level_change" => {
                parts.push("thinking".into());
                parts.push(e.get("thinkingLevel").and_then(Value::as_str).unwrap_or("off").to_string());
            }
            "custom" => {
                parts.push("custom".into());
                parts.push(s("customType"));
            }
            "label" => {
                parts.push("label".into());
                parts.push(s("label"));
            }
            _ => {}
        }
        parts.join(" ")
    }

    fn apply_filter(&mut self) {
        if !self.filtered.is_empty() {
            self.last_selected_id = self.filtered.get(self.selected).map(|&i| self.flat[i].id().to_string()).or(self.last_selected_id.take());
        }
        let tokens: Vec<String> = self.search.to_lowercase().split_whitespace().map(str::to_string).collect();
        let mut out = Vec::new();
        for (i, f) in self.flat.iter().enumerate() {
            let is_leaf = self.current_leaf.as_deref() == Some(f.id());
            if f.kind() == "message" && f.role() == Some("assistant") && !is_leaf {
                let msg = f.entry.get("message");
                let text = has_text(msg.and_then(|m| m.get("content")));
                let stop = msg.and_then(|m| m.get("stopReason")).and_then(Value::as_str).filter(|s| !s.is_empty());
                let err = stop.is_some_and(|s| s != "stop" && s != "toolUse");
                if !text && !err {
                    continue;
                }
            }
            let is_settings = matches!(f.kind(), "label" | "custom" | "model_change" | "thinking_level_change");
            let tool_result = f.kind() == "message" && f.role() == Some("toolResult");
            let pass = match self.filter_mode {
                FilterMode::UserOnly => f.kind() == "message" && f.role() == Some("user"),
                FilterMode::NoTools => !is_settings && !tool_result,
                FilterMode::LabeledOnly => f.label.is_some(),
                FilterMode::All => true,
                FilterMode::Default => !is_settings,
            };
            if !pass {
                continue;
            }
            if !tokens.is_empty() {
                let text = Self::searchable_text(f).to_lowercase();
                if !tokens.iter().all(|t| text.contains(t.as_str())) {
                    continue;
                }
            }
            out.push(i);
        }
        self.filtered = out;
        if let Some(id) = self.last_selected_id.clone() {
            self.selected = self.nearest_visible(Some(&id));
        } else {
            self.clamp();
        }
        if !self.filtered.is_empty() {
            self.last_selected_id = self.filtered.get(self.selected).map(|&i| self.flat[i].id().to_string()).or(self.last_selected_id.take());
        }
    }

    fn filter_label(&self) -> &'static str {
        match self.filter_mode {
            FilterMode::NoTools => " [no-tools]",
            FilterMode::UserOnly => " [user]",
            FilterMode::LabeledOnly => " [labeled]",
            FilterMode::All => " [all]",
            FilterMode::Default => "",
        }
    }

    fn update_label(&mut self, id: &str, label: Option<String>) {
        if let Some(f) = self.flat.iter_mut().find(|f| f.id() == id) {
            f.label = label;
        }
    }

    fn display_text(&self, f: &FlatNode, selected: bool) -> String {
        let t = theme();
        let e = &f.entry;
        let result = match f.kind() {
            "message" => {
                let msg = e.get("message");
                let content = extract_content(msg.and_then(|m| m.get("content")));
                match f.role().unwrap_or("") {
                    "user" => format!("{}{}", t.fg(ThemeColor::Accent, "user: "), normalize(&content)),
                    "developer" => format!("{}{}", t.fg(ThemeColor::Dim, "developer: "), t.fg(ThemeColor::Muted, &normalize(&content))),
                    "assistant" => {
                        let text = normalize(&content);
                        let lead = t.fg(ThemeColor::Success, "assistant: ");
                        if !text.is_empty() {
                            format!("{lead}{text}")
                        } else if msg.and_then(|m| m.get("stopReason")).and_then(Value::as_str) == Some("aborted") {
                            format!("{lead}{}", t.fg(ThemeColor::Muted, "(aborted)"))
                        } else if let Some(err) = msg.and_then(|m| m.get("errorMessage")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            let cut: String = normalize(err).chars().take(80).collect();
                            format!("{lead}{}", t.fg(ThemeColor::Error, &cut))
                        } else {
                            format!("{lead}{}", t.fg(ThemeColor::Muted, "(no content)"))
                        }
                    }
                    "toolResult" => {
                        let call = msg.and_then(|m| m.get("toolCallId")).and_then(Value::as_str).and_then(|id| self.tool_calls.get(id));
                        match call {
                            Some((name, args)) => t.fg(ThemeColor::Muted, &format_tool_call(name, args)),
                            None => t.fg(ThemeColor::Muted, &format!("[{}]", msg.and_then(|m| m.get("toolName")).and_then(Value::as_str).unwrap_or("tool"))),
                        }
                    }
                    "bashExecution" => {
                        let cmd = msg.and_then(|m| m.get("command")).and_then(Value::as_str).unwrap_or("");
                        t.fg(ThemeColor::Dim, &format!("[bash]: {}", normalize(cmd)))
                    }
                    other => t.fg(ThemeColor::Dim, &format!("[{other}]")),
                }
            }
            "custom_message" => {
                let content = match e.get("content") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(a)) => a.iter().filter(|c| c.get("type").and_then(Value::as_str) == Some("text")).filter_map(|c| c.get("text").and_then(Value::as_str)).collect::<String>(),
                    _ => String::new(),
                };
                format!("{}{}", t.fg(ThemeColor::CustomMessageLabel, &format!("[{}]: ", e.get("customType").and_then(Value::as_str).unwrap_or(""))), normalize(&content))
            }
            "compaction" => {
                let before = e.get("tokensBefore").and_then(Value::as_f64).unwrap_or(0.0);
                t.fg(ThemeColor::BorderAccent, &format!("[compaction: {}k tokens]", crate::js::js_round(before / 1000.0)))
            }
            "branch_summary" => format!("{}{}", t.fg(ThemeColor::Warning, "[branch summary]: "), normalize(e.get("summary").and_then(Value::as_str).unwrap_or(""))),
            "model_change" => t.fg(ThemeColor::Dim, &format!("[model: {}]", e.get("model").and_then(Value::as_str).unwrap_or(""))),
            "thinking_level_change" => t.fg(ThemeColor::Dim, &format!("[thinking: {}]", e.get("thinkingLevel").and_then(Value::as_str).unwrap_or("off"))),
            "custom" => t.fg(ThemeColor::Dim, &format!("[custom: {}]", e.get("customType").and_then(Value::as_str).unwrap_or(""))),
            "label" => t.fg(ThemeColor::Dim, &format!("[label: {}]", e.get("label").and_then(Value::as_str).unwrap_or("(cleared)"))),
            _ => String::new(),
        };
        if selected { t.bold(&result) } else { result }
    }

    fn render(&self, width: usize) -> Vec<String> {
        let t = theme();
        let trunc = |s: &str| truncate_to_width(s, width, Ellipsis::Unicode, false);
        let mut lines = Vec::new();
        if self.filtered.is_empty() {
            lines.push(trunc(&t.fg(ThemeColor::Muted, "  No entries found")));
            lines.push(trunc(&t.fg(ThemeColor::Muted, &format!("  (0/0){}", self.filter_label()))));
            return lines;
        }
        let n = self.filtered.len();
        let start = (self.selected as i64 - (self.max_visible / 2) as i64).min(n as i64 - self.max_visible as i64).max(0) as usize;
        let end = (start + self.max_visible).min(n);
        let content_reserve = 24usize.max(width / 2);
        let max_levels = 1usize.max(width.saturating_sub(content_reserve + 4) / 3);
        for i in start..end {
            let f = &self.flat[self.filtered[i]];
            let selected = i == self.selected;
            let cursor = if selected { t.fg(ThemeColor::Accent, "› ") } else { "  ".to_string() };
            let display_indent = if self.multiple_roots { f.indent.saturating_sub(1) } else { f.indent };
            let has_connector = f.show_connector && !f.is_virtual_root_child;
            let symbol = if has_connector { t.symbol(if f.is_last { "tree.last" } else { "tree.branch" }).to_string() } else { String::new() };
            let connector: Vec<String> = symbol.chars().map(|c| c.to_string()).collect();
            let rendered = display_indent.min(max_levels);
            let scroll = display_indent - rendered;
            let connector_pos = if has_connector { rendered as i64 - 1 } else { -1 };
            let mut prefix: Vec<String> = Vec::new();
            for ci in 0..rendered * 3 {
                let level = ci / 3;
                let original = level + scroll;
                let pos = ci % 3;
                if let Some(g) = f.gutters.iter().find(|g| g.position == original) {
                    prefix.push(if pos == 0 && g.show { t.symbol("tree.vertical").to_string() } else { " ".to_string() });
                } else if has_connector && level as i64 == connector_pos {
                    prefix.push(match pos {
                        0 => connector.first().cloned().unwrap_or_else(|| " ".into()),
                        1 => connector.get(1).cloned().unwrap_or_else(|| t.symbol("tree.horizontal").to_string()),
                        _ => connector.get(2).cloned().unwrap_or_else(|| " ".into()),
                    });
                } else {
                    prefix.push(" ".into());
                }
            }
            if scroll > 0 && !prefix.is_empty() {
                prefix[0] = "…".into();
            }
            let prefix = prefix.concat();
            let marker = if self.active_path.contains(f.id()) { t.fg(ThemeColor::Accent, &format!("{} ", t.symbol("md.bullet"))) } else { String::new() };
            let label = f.label.as_ref().map(|l| t.fg(ThemeColor::Warning, &format!("[{l}] "))).unwrap_or_default();
            let mut line = format!("{cursor}{}{marker}{label}{}", t.fg(ThemeColor::Dim, &prefix), self.display_text(f, selected));
            if selected {
                line = t.bg(ThemeBg::SelectedBg, &line);
            }
            lines.push(trunc(&line));
        }
        lines.push(trunc(&t.fg(ThemeColor::Muted, &format!("  ({}/{}){}", self.selected + 1, n, self.filter_label()))));
        lines
    }

    fn move_selection(&mut self, delta: i64, wrap: bool) {
        if self.filtered.is_empty() {
            return;
        }
        let n = self.filtered.len() as i64;
        let next = self.selected as i64 + delta;
        self.selected = if wrap {
            (if next < 0 { n - 1 } else if next >= n { 0 } else { next }) as usize
        } else {
            self.selected = next.max(0) as usize;
            self.clamp();
            self.selected
        };
        self.last_selected_id = self.filtered.get(self.selected).map(|&i| self.flat[i].id().to_string()).or(self.last_selected_id.take());
    }

    fn cycle(&mut self, step: i64) {
        let cur = FilterMode::CYCLE.iter().position(|m| *m == self.filter_mode).unwrap_or(0) as i64;
        self.filter_mode = FilterMode::CYCLE[((cur + step).rem_euclid(5)) as usize];
        self.apply_filter();
    }

    fn handle_input(&mut self, data: &str) {
        if matches_key(data, "up") {
            self.move_selection(-1, true);
        } else if matches_key(data, "down") {
            self.move_selection(1, true);
        } else if matches_key(data, "left") {
            self.move_selection(-(self.max_visible as i64), false);
        } else if matches_key(data, "right") {
            self.move_selection(self.max_visible as i64, false);
        } else if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
            if let Some(&i) = self.filtered.get(self.selected) {
                self.events.push(ListEvent::Select(self.flat[i].id().to_string()));
            }
        } else if matches_app_interrupt(data) {
            if self.search.is_empty() {
                self.events.push(ListEvent::Cancel);
            } else {
                self.search.clear();
                self.apply_filter();
            }
        } else if matches_key(data, "ctrl+c") {
            self.events.push(ListEvent::Cancel);
        } else if matches_key(data, "shift+ctrl+o") || matches_key(data, "ctrl+shift+o") {
            self.cycle(-1);
        } else if matches_key(data, "ctrl+o") {
            self.cycle(1);
        } else if matches_key(data, "alt+d") {
            self.filter_mode = FilterMode::Default;
            self.apply_filter();
        } else if matches_key(data, "alt+t") {
            self.filter_mode = FilterMode::NoTools;
            self.apply_filter();
        } else if matches_key(data, "alt+u") {
            self.filter_mode = FilterMode::UserOnly;
            self.apply_filter();
        } else if matches_key(data, "alt+l") {
            self.filter_mode = FilterMode::LabeledOnly;
            self.apply_filter();
        } else if matches_key(data, "alt+a") {
            self.filter_mode = FilterMode::All;
            self.apply_filter();
        } else if matches_key(data, "backspace") {
            if !self.search.is_empty() {
                // 원본 `slice(0, -1)`은 UTF-16 단위 하나를 지운다. 글자 단위로 지운다(BMP에서 같다).
                self.search.pop();
                self.apply_filter();
            }
        } else if matches_key(data, "shift+l") && self.search.is_empty() {
            if let Some(&i) = self.filtered.get(self.selected) {
                let f = &self.flat[i];
                self.events.push(ListEvent::LabelEdit(f.id().to_string(), f.label.clone()));
            }
        } else if let Some(p) = extract_printable_text(data) {
            self.search.push_str(&p);
            self.apply_filter();
        }
    }
}

struct LabelInput {
    entry_id: String,
    input: Input,
}

pub struct TreeSelectorHooks {
    pub on_select: Box<dyn FnMut(&str)>,
    pub on_cancel: Box<dyn FnMut()>,
    pub on_label_change: Option<LabelHook>,
}

pub struct TreeSelectorComponent {
    list: TreeList,
    label: Option<LabelInput>,
    hooks: TreeSelectorHooks,
}

impl TreeSelectorComponent {
    pub fn new(tree: &[TreeNode], current_leaf: Option<&str>, terminal_height: usize, hooks: TreeSelectorHooks, mode: FilterMode) -> Self {
        let max_visible = 5usize.max(terminal_height / 2);
        Self { list: TreeList::new(tree, current_leaf.map(str::to_string), max_visible, mode), label: None, hooks }
    }

    /// 지금 고른 항목의 id.
    pub fn selected_id(&self) -> Option<&str> {
        self.list.filtered.get(self.list.selected).map(|&i| self.list.flat[i].id())
    }

    fn drain(&mut self) {
        let events = std::mem::take(&mut self.list.events);
        for e in events {
            match e {
                ListEvent::Select(id) => (self.hooks.on_select)(&id),
                ListEvent::Cancel => (self.hooks.on_cancel)(),
                ListEvent::LabelEdit(id, cur) => {
                    let mut input = Input::new();
                    if let Some(c) = cur.filter(|c| !c.is_empty()) {
                        input.set_value(&c);
                    }
                    self.label = Some(LabelInput { entry_id: id, input });
                }
            }
        }
    }
}

impl Component for TreeSelectorComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let width = width.max(1);
        let mut out = Spacer::new(1).render(width);
        out.extend(DynamicBorder::new(None).render(width));
        out.extend(Text::new(t.bold("  Session Tree"), 1, 0, None).render(width));
        out.extend(
            TruncatedText::new(t.fg(ThemeColor::Muted, "Up/Down: move. Left/Right: page. Shift+L: label. Ctrl+O/Shift+Ctrl+O: filter. Alt+D/T/U/L/A: filter. Type to search"), 0, 0).render(width),
        );
        let q = &self.list.search;
        let search = if q.is_empty() { format!("  {}", t.fg(ThemeColor::Muted, "Search:")) } else { format!("  {} {}", t.fg(ThemeColor::Muted, "Search:"), t.fg(ThemeColor::Accent, q)) };
        out.push(truncate_to_width(&search, width, Ellipsis::Unicode, false));
        out.extend(DynamicBorder::new(None).render(width));
        out.extend(Spacer::new(1).render(width));
        if let Some(l) = self.label.as_mut() {
            let avail = width.saturating_sub(2);
            out.push(truncate_to_width(&format!("  {}", t.fg(ThemeColor::Muted, "Label (empty to remove):")), width, Ellipsis::Unicode, false));
            for line in l.input.render(avail) {
                out.push(truncate_to_width(&format!("  {line}"), width, Ellipsis::Unicode, false));
            }
            out.push(truncate_to_width(&format!("  {}", t.fg(ThemeColor::Dim, "enter: save  esc: cancel")), width, Ellipsis::Unicode, false));
        } else {
            out.extend(self.list.render(width));
        }
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        if let Some(l) = self.label.as_mut() {
            if matches_key(data, "enter") || matches_key(data, "return") || data == "\n" {
                let value = l.input.value().trim().to_string();
                let id = l.entry_id.clone();
                let label = (!value.is_empty()).then_some(value);
                self.list.update_label(&id, label.clone());
                if let Some(f) = self.hooks.on_label_change.as_mut() {
                    f(&id, label.as_deref());
                }
                self.label = None;
            } else if matches_app_interrupt(data) {
                self.label = None;
            } else {
                l.input.handle_input(data);
            }
        } else {
            self.list.handle_input(data);
            self.drain();
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "TreeSelectorComponent"
    }
}
