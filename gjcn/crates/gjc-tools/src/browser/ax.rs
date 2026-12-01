//! 접근성 트리 → 관찰 항목. puppeteer `Accessibility.snapshot`(`interestingOnly` 가지치기·직렬화)과 원본 `tab-worker.ts`의
//! `collectObservationEntries`(241-290)를 옮겼다. 입력은 CDP `Accessibility.getFullAXTree`의 노드 목록이다.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

/// 원본 `INTERACTIVE_AX_ROLES`(`tab-worker.ts:61-79`).
const INTERACTIVE_ROLES: [&str; 17] = [
    "button", "link", "textbox", "combobox", "listbox", "option", "checkbox", "radio", "switch", "tab", "menuitem", "menuitemcheckbox", "menuitemradio",
    "slider", "spinbutton", "searchbox", "treeitem",
];
/// puppeteer `isControl`의 역할 목록.
const CONTROL_ROLES: [&str; 22] = [
    "button", "checkbox", "ColorWell", "combobox", "DisclosureTriangle", "listbox", "menu", "menubar", "menuitem", "menuitemcheckbox", "menuitemradio",
    "radio", "scrollbar", "searchbox", "slider", "spinbutton", "switch", "tab", "textbox", "tree", "treeitem", "treegrid",
];
const LEAF_ROLES: [&str; 9] = ["doc-cover", "graphics-symbol", "img", "image", "Meter", "scrollbar", "slider", "separator", "progressbar"];

struct Node {
    role: String,
    name: String,
    ignored: bool,
    hidden: bool,
    focusable: bool,
    editable: bool,
    richly_editable: bool,
    payload: Value,
    children: Vec<usize>,
}

pub struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    /// `Accessibility.getFullAXTree`의 `nodes`로 트리를 만든다. 뿌리는 첫 노드다(puppeteer `AXNode.createTree`).
    pub fn build(payloads: &[Value]) -> Self {
        let mut index: HashMap<&str, usize> = HashMap::new();
        let mut nodes = Vec::with_capacity(payloads.len());
        for (i, p) in payloads.iter().enumerate() {
            index.insert(p["nodeId"].as_str().unwrap_or(""), i);
            let mut node = Node {
                role: p["role"]["value"].as_str().unwrap_or("Unknown").to_string(),
                name: p["name"]["value"].as_str().unwrap_or("").to_string(),
                ignored: p["ignored"].as_bool().unwrap_or(false),
                hidden: false,
                focusable: false,
                editable: false,
                richly_editable: false,
                payload: p.clone(),
                children: Vec::new(),
            };
            for prop in p["properties"].as_array().into_iter().flatten() {
                match prop["name"].as_str() {
                    Some("editable") => {
                        node.richly_editable = prop["value"]["value"].as_str() == Some("richtext");
                        node.editable = true;
                    }
                    Some("focusable") => node.focusable = prop["value"]["value"].as_bool().unwrap_or(false),
                    Some("hidden") => node.hidden = prop["value"]["value"].as_bool().unwrap_or(false),
                    _ => {}
                }
            }
            nodes.push(node);
        }
        for (i, p) in payloads.iter().enumerate() {
            let kids: Vec<usize> = p["childIds"].as_array().into_iter().flatten().filter_map(|c| c.as_str().and_then(|s| index.get(s).copied())).collect();
            nodes[i].children = kids;
        }
        Self { nodes }
    }

    fn is_plain_text_field(&self, n: &Node) -> bool {
        if n.richly_editable { false } else { n.editable || n.role == "textbox" || n.role == "searchbox" }
    }

    fn is_text_only(n: &Node) -> bool {
        matches!(n.role.as_str(), "LineBreak" | "text" | "InlineTextBox" | "StaticText")
    }

    fn has_focusable_child(&self, i: usize) -> bool {
        self.nodes[i].children.iter().any(|&c| self.nodes[c].focusable || self.has_focusable_child(c))
    }

    fn is_leaf(&self, i: usize) -> bool {
        let n = &self.nodes[i];
        if n.children.is_empty() || self.is_plain_text_field(n) || Self::is_text_only(n) || LEAF_ROLES.contains(&n.role.as_str()) {
            return true;
        }
        if self.has_focusable_child(i) {
            return false;
        }
        (n.focusable && !n.name.is_empty()) || (n.role == "heading" && !n.name.is_empty())
    }

    fn is_control(&self, i: usize) -> bool {
        CONTROL_ROLES.contains(&self.nodes[i].role.as_str())
    }

    fn is_interesting(&self, i: usize, inside_control: bool) -> bool {
        let n = &self.nodes[i];
        if n.role == "Ignored" || n.hidden || n.ignored {
            return false;
        }
        if n.focusable || n.richly_editable || self.is_control(i) {
            return true;
        }
        if inside_control {
            return false;
        }
        self.is_leaf(i) && !n.name.is_empty()
    }

    fn collect_interesting(&self, i: usize, inside_control: bool, out: &mut HashSet<usize>) {
        if self.is_interesting(i, inside_control) {
            out.insert(i);
        }
        if self.is_leaf(i) {
            return;
        }
        let inside = inside_control || self.is_control(i);
        for &c in &self.nodes[i].children {
            self.collect_interesting(c, inside, out);
        }
    }

    /// puppeteer `AXNode.serialize()`: 값이 있는 속성만 담는다.
    fn serialize(&self, i: usize) -> Map<String, Value> {
        let n = &self.nodes[i];
        let mut props: HashMap<String, Value> = HashMap::new();
        for p in n.payload["properties"].as_array().into_iter().flatten() {
            if let Some(name) = p["name"].as_str() {
                props.insert(name.to_lowercase(), p["value"]["value"].clone());
            }
        }
        for key in ["name", "value", "description"] {
            if n.payload.get(key).is_some_and(|v| !v.is_null()) {
                props.insert(key.to_string(), n.payload[key]["value"].clone());
            }
        }
        let mut node = Map::new();
        node.insert("role".into(), json!(n.role));
        for key in ["name", "value", "description", "keyshortcuts", "roledescription", "valuetext", "url"] {
            if let Some(v) = props.get(key) {
                node.insert(key.into(), v.clone());
            }
        }
        for key in ["disabled", "expanded", "focused", "modal", "multiline", "multiselectable", "readonly", "required", "selected"] {
            if key == "focused" && n.role == "RootWebArea" {
                continue;
            }
            if let Some(v) = props.get(key) {
                node.insert(key.into(), v.clone());
            }
        }
        for key in ["checked", "pressed"] {
            if let Some(v) = props.get(key) {
                let out = match v.as_str() {
                    Some("mixed") => json!("mixed"),
                    Some("true") => json!(true),
                    _ => json!(v.as_bool().unwrap_or(false)),
                };
                node.insert(key.into(), out);
            }
        }
        node
    }

    /// `serializeTree`: 허용 집합에 없는 노드는 자식만 위로 올린다. `None`이면 모든 노드를 담는다.
    fn flatten(&self, i: usize, allow: Option<&HashSet<usize>>, out: &mut Vec<(usize, Map<String, Value>)>) {
        let kept = allow.is_none_or(|a| a.contains(&i));
        if kept {
            out.push((i, self.serialize(i)));
        }
        for &c in &self.nodes[i].children {
            self.flatten(c, allow, out);
        }
    }

    /// 관찰 항목(전위 순서). 접근성 스냅샷이 없으면 `None`.
    pub fn entries(&self, include_all: bool) -> Option<Vec<(i64, Map<String, Value>)>> {
        if self.nodes.is_empty() {
            return None;
        }
        let mut allow = HashSet::new();
        if !include_all {
            self.collect_interesting(0, false, &mut allow);
            if !allow.contains(&0) {
                return None;
            }
        }
        let mut flat = Vec::new();
        self.flatten(0, if include_all { None } else { Some(&allow) }, &mut flat);
        Some(
            flat.into_iter()
                .filter_map(|(i, m)| self.nodes[i].payload["backendDOMNodeId"].as_i64().map(|b| (b, m)))
                .collect(),
        )
    }
}

/// `isInteractiveNode`(`tab-worker.ts:163-172`).
pub fn is_interactive(node: &Map<String, Value>) -> bool {
    if node.get("role").and_then(Value::as_str).is_some_and(|r| INTERACTIVE_ROLES.contains(&r)) {
        return true;
    }
    ["checked", "pressed", "selected", "expanded"].iter().any(|k| node.contains_key(*k)) || node.get("focused") == Some(&json!(true))
}

/// 항목의 `states` 글(`tab-worker.ts:259-270`).
pub fn states(node: &Map<String, Value>) -> Vec<String> {
    let t = |k: &str| node.get(k).is_some_and(|v| v == &json!(true));
    let show = |k: &str| node.get(k).map(|v| match v {
        Value::Bool(b) => b.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let mut out = Vec::new();
    if t("disabled") {
        out.push("disabled".to_string());
    }
    for k in ["checked", "pressed", "selected", "expanded"] {
        if let Some(v) = show(k) {
            out.push(format!("{k}={v}"));
        }
    }
    for k in ["required", "readonly", "multiselectable", "multiline", "modal", "focused"] {
        if t(k) {
            out.push(k.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, role: &str, name: Option<&str>, kids: &[&str], backend: i64, props: Value) -> Value {
        let mut n = json!({"nodeId": id, "ignored": false, "role": {"value": role}, "childIds": kids, "backendDOMNodeId": backend, "properties": props});
        if let Some(name) = name {
            n["name"] = json!({"value": name});
        }
        n
    }

    #[test]
    fn 흥미로운_노드만_남기고_나머지는_자식을_올린다() {
        let nodes = vec![
            node("1", "RootWebArea", Some("t"), &["2"], 1, json!([{"name": "focusable", "value": {"value": true}}])),
            node("2", "generic", None, &["3", "4"], 2, json!([])),
            node("3", "button", Some("확인"), &[], 3, json!([{"name": "focusable", "value": {"value": true}}])),
            node("4", "checkbox", Some(""), &[], 4, json!([{"name": "checked", "value": {"value": "false"}}])),
        ];
        let entries = Tree::build(&nodes).entries(false).unwrap();
        let roles: Vec<_> = entries.iter().map(|(b, n)| (*b, n["role"].as_str().unwrap().to_string())).collect();
        assert_eq!(roles, vec![(1, "RootWebArea".into()), (3, "button".into()), (4, "checkbox".into())]);
        assert_eq!(states(&entries[2].1), vec!["checked=false".to_string()]);
        assert!(is_interactive(&entries[1].1) && !is_interactive(&entries[0].1));
        assert_eq!(Tree::build(&nodes).entries(true).unwrap().len(), 4);
    }
}
