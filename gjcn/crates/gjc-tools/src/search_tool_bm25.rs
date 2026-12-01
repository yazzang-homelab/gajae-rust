//! `search_tool_bm25` 도구: 숨은(discoverable) 도구의 메타데이터를 BM25로 찾아 활성화한다.
//! 원본 `tools/search-tool-bm25.ts`와 `tool-discovery/tool-index.ts`를 옮겼다.
//!
//! 검색 대상과 활성화는 세션이 [`ToolDiscovery`]로 내놓는다(원본 `ToolSession`의 `getDiscoverableTools`·
//! `getSelectedDiscoveredToolNames`·`activateDiscoveredTools`·`isToolDiscoveryEnabled`).
//!
//! # 미구현
//! - MCP 도구·확장 도구·`serverName`·`mcpToolName`: 이 재구현에는 MCP가 없어 숨은 도구는 내장 도구뿐이다.
//!   색인 필드 가중치(`serverName`·`mcpToolName`)는 원본대로 두되 값은 늘 비어 있다.
//! - TUI 렌더러.

use std::collections::HashMap;
use std::sync::Arc;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult};
use regex::Regex;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

const DESCRIPTION: &str = include_str!("../prompts/search_tool_bm25.md");

const DEFAULT_LIMIT: u64 = 8;
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;
const BM25_DELTA: f64 = 1.0;

/// 색인 필드 가중치(원본 `FIELD_WEIGHTS`).
const WEIGHT_NAME: f64 = 6.0;
const WEIGHT_LABEL: f64 = 4.0;
const WEIGHT_SERVER_NAME: f64 = 2.0;
const WEIGHT_MCP_TOOL_NAME: f64 = 4.0;
const WEIGHT_SUMMARY: f64 = 2.0;
const WEIGHT_SCHEMA_KEY: f64 = 1.0;

/// 숨은 도구 하나의 검색용 설명(원본 `DiscoverableTool`).
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoverableTool {
    pub name: String,
    pub label: String,
    pub description: String,
    /// 짧은 BM25 말뭉치 항목. 도구가 요약을 내지 않으면 설명의 앞 200자.
    pub summary: String,
    pub server_name: Option<String>,
    pub mcp_tool_name: Option<String>,
    pub schema_keys: Vec<String>,
}

/// 세션이 `search_tool_bm25`에 내놓는 도구 찾기 상태.
pub trait ToolDiscovery: Send + Sync {
    /// 도구 찾기가 켜져 있는가(`tools.discoveryMode`가 `off`가 아니거나 `mcp.discoveryMode`).
    fn enabled(&self) -> bool;
    /// 지금 숨어 있어 찾을 수 있는 도구(이미 활성인 도구는 빠진다).
    fn discoverable(&self) -> Vec<DiscoverableTool>;
    /// 앞선 검색이 활성화한 도구 이름.
    fn selected(&self) -> Vec<String>;
    /// 도구를 활성 목록 뒤에 붙인다. 새로 활성화된 이름을 돌려준다.
    fn activate(&self, names: &[String]) -> Vec<String>;
}

struct Document {
    tool: DiscoverableTool,
    term_frequencies: HashMap<String, f64>,
    length: f64,
}

/// 숨은 도구의 BM25 색인(원본 `DiscoverableToolSearchIndex`).
pub struct SearchIndex {
    documents: Vec<Document>,
    average_length: f64,
    document_frequencies: HashMap<String, usize>,
}

/// 원본 `tokenize`: NFKD로 풀고 결합 문자를 버리고 camelCase를 나눈 뒤 글자·숫자가 아닌 것을 구분자로 본다.
fn tokenize(value: &str) -> Vec<String> {
    use std::sync::OnceLock;
    static RES: OnceLock<[Regex; 4]> = OnceLock::new();
    let [marks, acronym, camel, separators] = RES.get_or_init(|| {
        [
            Regex::new(r"\p{M}+").unwrap(),
            Regex::new(r"(\p{Lu}+)(\p{Lu}\p{Ll})").unwrap(),
            Regex::new(r"(\p{Ll}|\p{N})(\p{Lu})").unwrap(),
            Regex::new(r"[^\p{L}\p{N}]+").unwrap(),
        ]
    });
    let normalized: String = value.nfkd().collect();
    let text = marks.replace_all(&normalized, "");
    let text = acronym.replace_all(&text, "$1 $2");
    let text = camel.replace_all(&text, "$1 $2");
    let text = separators.replace_all(&text, " ").to_lowercase();
    text.split_whitespace().map(str::to_string).collect()
}

fn add_weighted_tokens(frequencies: &mut HashMap<String, f64>, value: Option<&str>, weight: f64) {
    let Some(value) = value.filter(|v| !v.is_empty()) else { return };
    for token in tokenize(value) {
        *frequencies.entry(token).or_insert(0.0) += weight;
    }
}

fn build_document(tool: DiscoverableTool) -> Document {
    let mut frequencies = HashMap::new();
    add_weighted_tokens(&mut frequencies, Some(&tool.name), WEIGHT_NAME);
    add_weighted_tokens(&mut frequencies, Some(&tool.label), WEIGHT_LABEL);
    add_weighted_tokens(&mut frequencies, tool.server_name.as_deref(), WEIGHT_SERVER_NAME);
    add_weighted_tokens(&mut frequencies, tool.mcp_tool_name.as_deref(), WEIGHT_MCP_TOOL_NAME);
    add_weighted_tokens(&mut frequencies, Some(&tool.summary), WEIGHT_SUMMARY);
    for key in &tool.schema_keys {
        add_weighted_tokens(&mut frequencies, Some(key), WEIGHT_SCHEMA_KEY);
    }
    let length = frequencies.values().sum();
    Document { tool, term_frequencies: frequencies, length }
}

impl SearchIndex {
    pub fn build(tools: Vec<DiscoverableTool>) -> SearchIndex {
        let documents: Vec<Document> = tools.into_iter().map(build_document).collect();
        let total: f64 = documents.iter().map(|d| d.length).sum();
        // 원본 `… / documents.length || 1`: 문서가 없으면 NaN이라 1이 된다.
        let average_length = if documents.is_empty() { 1.0 } else { total / documents.len() as f64 };
        let mut document_frequencies: HashMap<String, usize> = HashMap::new();
        for document in &documents {
            for token in document.term_frequencies.keys() {
                *document_frequencies.entry(token.clone()).or_insert(0) += 1;
            }
        }
        SearchIndex { documents, average_length, document_frequencies }
    }

    pub fn len(&self) -> usize {
        self.documents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }

    /// 원본 `searchDiscoverableTools`. 점수가 0보다 큰 문서를 점수 내림차순(같으면 이름순)으로 `limit`개.
    pub fn search(&self, query: &str, limit: usize) -> Result<Vec<(&DiscoverableTool, f64)>, String> {
        let query_tokens = tokenize(query);
        if query_tokens.is_empty() {
            return Err("Query must contain at least one letter or number.".into());
        }
        if self.documents.is_empty() {
            return Ok(Vec::new());
        }
        // 첫 등장 순서를 지킨다(JS `Map`의 순회 순서).
        let mut query_terms: Vec<(String, f64)> = Vec::new();
        for token in query_tokens {
            match query_terms.iter_mut().find(|(t, _)| *t == token) {
                Some((_, count)) => *count += 1.0,
                None => query_terms.push((token, 1.0)),
            }
        }
        let n = self.documents.len() as f64;
        let mut ranked: Vec<(&DiscoverableTool, f64)> = self
            .documents
            .iter()
            .map(|document| {
                let mut score = 0.0;
                for (token, query_count) in &query_terms {
                    let frequency = document.term_frequencies.get(token).copied().unwrap_or(0.0);
                    if frequency == 0.0 {
                        continue;
                    }
                    let df = self.document_frequencies.get(token).copied().unwrap_or(0) as f64;
                    let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                    let normalization = BM25_K1 * (1.0 - BM25_B + BM25_B * (document.length / self.average_length));
                    score += query_count * idf * ((frequency * (BM25_K1 + 1.0)) / (frequency + normalization) + BM25_DELTA);
                }
                (&document.tool, score)
            })
            .filter(|(_, score)| *score > 0.0)
            .collect();
        ranked.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.name.cmp(&b.0.name)));
        ranked.truncate(limit);
        Ok(ranked)
    }
}

/// 원본 `Number(score.toFixed(6))`.
fn round6(score: f64) -> f64 {
    format!("{score:.6}").parse().unwrap_or(score)
}

fn match_json(tool: &DiscoverableTool, score: f64) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("name".into(), json!(tool.name));
    m.insert("label".into(), json!(tool.label));
    m.insert("description".into(), json!(tool.summary));
    if let Some(server) = &tool.server_name {
        m.insert("server_name".into(), json!(server));
    }
    if let Some(name) = &tool.mcp_tool_name {
        m.insert("mcp_tool_name".into(), json!(name));
    }
    m.insert("schema_keys".into(), json!(tool.schema_keys));
    m.insert("score".into(), json!(round6(score)));
    Value::Object(m)
}

pub struct SearchToolBm25Tool {
    discovery: Arc<dyn ToolDiscovery>,
}

impl SearchToolBm25Tool {
    pub fn shared(discovery: Arc<dyn ToolDiscovery>) -> Arc<dyn AgentTool> {
        crate::meta::WithMetaNotice::wrap(Arc::new(SearchToolBm25Tool { discovery }))
    }

    fn run(&self, args: &Value) -> Result<ToolResult, ToolError> {
        if !self.discovery.enabled() {
            return Err(ToolError::new("Tool discovery is disabled. Enable tools.discoveryMode or mcp.discoveryMode to use search_tool_bm25."));
        }
        let query = crate::req_str(args, "query")?.trim().to_string();
        if query.is_empty() {
            return Err(ToolError::new("Query is required and must not be empty."));
        }
        let limit = match args.get("limit") {
            None | Some(Value::Null) => DEFAULT_LIMIT,
            Some(v) => match v.as_u64().filter(|n| *n > 0) {
                Some(n) => n,
                None => return Err(ToolError::new("Limit must be a positive integer.")),
            },
        };
        let index = SearchIndex::build(self.discovery.discoverable());
        let selected: Vec<String> = self.discovery.selected();
        let ranked: Vec<(&DiscoverableTool, f64)> = index
            .search(&query, index.len())
            .map_err(ToolError::new)?
            .into_iter()
            .filter(|(tool, _)| !selected.contains(&tool.name))
            .take(usize::try_from(limit).unwrap_or(usize::MAX))
            .collect();
        let activated = if ranked.is_empty() {
            Vec::new()
        } else {
            let names: Vec<String> = ranked.iter().map(|(tool, _)| tool.name.clone()).collect();
            self.discovery.activate(&names)
        };
        let content = json!({"query": query, "activated_tools": activated, "match_count": ranked.len(), "total_tools": index.len()});
        let details = json!({
            "query": query,
            "limit": limit,
            "total_tools": index.len(),
            "activated_tools": activated,
            "active_selected_tools": self.discovery.selected(),
            "tools": ranked.iter().map(|(tool, score)| match_json(tool, *score)).collect::<Vec<_>>(),
        });
        Ok(ToolResult::text(content.to_string()).with_details(details))
    }
}

impl AgentTool for SearchToolBm25Tool {
    fn name(&self) -> &str {
        "search_tool_bm25"
    }
    fn description(&self) -> &str {
        DESCRIPTION
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "_i": {"type": "string"},
                "query": {"type": "string", "description": "tool search query"},
                "limit": {"description": "max matches", "type": "integer", "minimum": 1},
            },
            "required": ["query"],
            "additionalProperties": false,
        })
    }
    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, _ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move { self.run(&args) })
    }
}

/// 도구의 입력 스키마에서 속성 이름을 정렬해 꺼낸다(원본 `getSchemaPropertyKeys`). 의도 필드 `_i`는
/// 원본에서 모델에 보낼 때 주입되므로(스키마 원본에는 없다) 뺀다.
pub fn schema_property_keys(parameters: &Value) -> Vec<String> {
    let mut keys: Vec<String> = parameters
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.keys().filter(|k| k.as_str() != "_i").cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn tool(name: &str, label: &str, summary: &str, keys: &[&str]) -> DiscoverableTool {
        DiscoverableTool {
            name: name.into(),
            label: label.into(),
            description: summary.into(),
            summary: summary.into(),
            server_name: None,
            mcp_tool_name: None,
            schema_keys: keys.iter().map(|k| (*k).into()).collect(),
        }
    }

    struct Fake {
        enabled: bool,
        hidden: Mutex<Vec<DiscoverableTool>>,
        selected: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(hidden: Vec<DiscoverableTool>) -> Arc<Fake> {
            Arc::new(Fake { enabled: true, hidden: Mutex::new(hidden), selected: Mutex::new(Vec::new()) })
        }
    }

    impl ToolDiscovery for Fake {
        fn enabled(&self) -> bool {
            self.enabled
        }
        fn discoverable(&self) -> Vec<DiscoverableTool> {
            self.hidden.lock().unwrap().clone()
        }
        fn selected(&self) -> Vec<String> {
            self.selected.lock().unwrap().clone()
        }
        fn activate(&self, names: &[String]) -> Vec<String> {
            let mut hidden = self.hidden.lock().unwrap();
            let mut done = Vec::new();
            for name in names {
                if let Some(at) = hidden.iter().position(|t| t.name == *name) {
                    hidden.remove(at);
                    self.selected.lock().unwrap().push(name.clone());
                    done.push(name.clone());
                }
            }
            done
        }
    }

    fn catalog() -> Vec<DiscoverableTool> {
        vec![
            tool("todo_write", "Todo Write", "Write a structured todo list to track progress within a session", &["ops"]),
            tool("web_search", "Web Search", "Search the web for up-to-date information", &["query", "recency"]),
            tool("calc", "Calc", "Evaluate arithmetic expressions", &["expression"]),
        ]
    }

    fn run(tool: &Arc<dyn AgentTool>, args: Value) -> Result<ToolResult, ToolError> {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(tool.execute("c", args, ToolContext::new("/")))
    }

    #[test]
    fn 토큰화는_camel_case와_결합문자와_구분자를_원본처럼_다룬다() {
        assert_eq!(tokenize("MCPTool fooBar v2Beta"), ["mcp", "tool", "foo", "bar", "v2", "beta"]);
        assert_eq!(tokenize("café_au-lait"), ["cafe", "au", "lait"]);
        assert_eq!(tokenize("  --  "), Vec::<String>::new());
        assert_eq!(tokenize("todo_write"), ["todo", "write"]);
    }

    #[test]
    fn 검색은_점수순으로_찾고_활성화하며_결과_문구와_details를_원본_모양으로_낸다() {
        let fake = Fake::new(catalog());
        let t = SearchToolBm25Tool::shared(fake.clone());
        let r = run(&t, json!({"query": "todo list", "limit": 2})).unwrap();
        let content: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(content, json!({"query": "todo list", "activated_tools": ["todo_write"], "match_count": 1, "total_tools": 3}));
        assert_eq!(r.joined_text(), r#"{"query":"todo list","activated_tools":["todo_write"],"match_count":1,"total_tools":3}"#, "키 차례가 원본과 다릅니다");
        let details = r.details.unwrap();
        assert_eq!(details["limit"], json!(2));
        assert_eq!(details["active_selected_tools"], json!(["todo_write"]));
        let first = &details["tools"][0];
        assert_eq!(first["name"], json!("todo_write"));
        assert_eq!(first["label"], json!("Todo Write"));
        assert_eq!(first["schema_keys"], json!(["ops"]));
        assert!(first["score"].as_f64().unwrap() > 0.0);
        assert!(first.get("server_name").is_none() && first.get("mcp_tool_name").is_none());
        assert_eq!(fake.selected(), ["todo_write"]);
        // 이미 활성화한 도구는 다시 나오지 않고, 숨은 도구가 줄어든 만큼 total_tools도 준다.
        let again = run(&t, json!({"query": "todo list"})).unwrap();
        assert_eq!(again.joined_text(), r#"{"query":"todo list","activated_tools":[],"match_count":0,"total_tools":2}"#);
    }

    #[test]
    fn 점수가_같으면_이름순이고_limit_기본값은_8이다() {
        let many: Vec<DiscoverableTool> = (0..10).rev().map(|i| tool(&format!("t{i}"), "Same", "same words", &[])).collect();
        let index = SearchIndex::build(many);
        let found: Vec<&str> = index.search("same", 100).unwrap().iter().map(|(t, _)| t.name.as_str()).collect();
        assert_eq!(found, ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8", "t9"]);
        let t = SearchToolBm25Tool::shared(Fake::new((0..10).map(|i| tool(&format!("t{i}"), "Same", "same words", &[])).collect()));
        let r = run(&t, json!({"query": "same"})).unwrap();
        assert_eq!(r.details.unwrap()["tools"].as_array().unwrap().len(), 8);
    }

    #[test]
    fn 거절_문구는_원본과_같다() {
        let t = SearchToolBm25Tool::shared(Fake::new(catalog()));
        assert_eq!(run(&t, json!({"query": "   "})).unwrap_err().0, "Query is required and must not be empty.");
        assert_eq!(run(&t, json!({"query": "!!!"})).unwrap_err().0, "Query must contain at least one letter or number.");
        assert_eq!(run(&t, json!({"query": "todo", "limit": 0})).unwrap_err().0, "Limit must be a positive integer.");
        let off = Arc::new(Fake { enabled: false, hidden: Mutex::new(Vec::new()), selected: Mutex::new(Vec::new()) });
        let t = SearchToolBm25Tool::shared(off);
        assert_eq!(run(&t, json!({"query": "todo"})).unwrap_err().0, "Tool discovery is disabled. Enable tools.discoveryMode or mcp.discoveryMode to use search_tool_bm25.");
    }

    #[test]
    fn 숨은_도구가_없으면_빈_결과다() {
        let t = SearchToolBm25Tool::shared(Fake::new(Vec::new()));
        let r = run(&t, json!({"query": "todo"})).unwrap();
        assert_eq!(r.joined_text(), r#"{"query":"todo","activated_tools":[],"match_count":0,"total_tools":0}"#);
        assert_eq!(r.details.unwrap()["tools"], json!([]));
        // 질의에 글자·숫자가 없는 오류는 숨은 도구가 없어도 먼저 난다(원본 `searchDiscoverableTools`).
        assert_eq!(run(&t, json!({"query": "..."})).unwrap_err().0, "Query must contain at least one letter or number.");
    }

    #[test]
    fn 스키마_키는_정렬하고_의도_필드를_뺀다() {
        let p = json!({"properties": {"_i": {}, "ops": {}, "a": {}}});
        assert_eq!(schema_property_keys(&p), ["a", "ops"]);
        assert!(schema_property_keys(&json!({})).is_empty());
    }

    #[test]
    fn 도구_정의는_원본_요청의_정의와_같다() {
        let t = SearchToolBm25Tool::shared(Fake::new(Vec::new()));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../parity/out/host/ref-orig-request.json");
        let reference: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap();
        let def = reference["tools"].as_array().unwrap().iter().find(|d| d["function"]["name"] == "search_tool_bm25").expect("원본 요청에 search_tool_bm25가 없습니다");
        assert_eq!(def["function"]["description"], json!(t.description()));
        assert_eq!(def["function"]["parameters"], t.parameters());
        assert_eq!(def["function"]["parameters"].to_string(), t.parameters().to_string(), "키 차례까지 같아야 합니다");
    }
}
