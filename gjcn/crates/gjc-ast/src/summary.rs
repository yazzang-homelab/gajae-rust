// oh-my-pi(MIT) crates/pi-ast/src/summary.rs @ a85bd5228d9f0f619deade1db78fa49420a721e1에서 옮김.
// 바꾼 곳: 기본 빌드(full-langs 끔) 언어 19개의 분기만 남겼다. read가 쓰는 `unfold_until_lines == 0` 경로(가장 바깥 접힘 구간만)만 옮겨,
// 중첩 구간은 따로 모으지 않는다(원본도 이 경로에서는 뿌리 구간만 쓴다). 파싱 캐시(`parse_cached`)는 성능 최적화일 뿐이라 두지 않았다.
//! tree-sitter로 만드는 소스 구조 요약.

use std::collections::BTreeSet;
use std::path::Path;

use ast_grep_core::tree_sitter::LanguageExt;
use tree_sitter::{Node, Parser};

use crate::language::SupportLang;

const DEFAULT_MIN_BODY_LINES: u32 = 4;
const DEFAULT_MIN_COMMENT_LINES: u32 = 6;

#[derive(Debug, Clone, Default)]
pub struct SummaryOptions {
    /// 요약할 소스.
    pub code: String,
    /// 언어 별칭(경로 추론보다 먼저 쓴다).
    pub lang: Option<String>,
    /// `lang`이 없을 때 확장자로 언어를 정하는 경로.
    pub path: Option<String>,
    /// 본문·리터럴을 접는 최소 줄 수.
    pub min_body_lines: Option<u32>,
    /// 여러 줄 블록 주석을 접는 최소 줄 수.
    pub min_comment_lines: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummarySegment {
    /// "kept" 또는 "elided".
    pub kind: String,
    /// 1부터 시작, 끝 포함.
    pub start_line: u32,
    pub end_line: u32,
    /// 남긴 조각의 원문. 접힌 조각에는 없다.
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryResult {
    /// 파싱에 성공했을 때의 언어 이름.
    pub language: Option<String>,
    /// 문법 오류 없이 파싱됐는가.
    pub parsed: bool,
    /// 접힌 구간이 하나라도 있는가.
    pub elided: bool,
    pub total_lines: u32,
    pub segments: Vec<SummarySegment>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LineSpan {
    start: u32,
    end: u32,
}

/// 원본 `summarize_code`.
pub fn summarize_code(options: SummaryOptions) -> Result<SummaryResult, String> {
    let source = options.code;
    let total_lines = count_lines(&source);
    if source.is_empty() {
        return Ok(unparsed_result(source, total_lines));
    }
    let Some(language) = resolve_language(options.lang.as_deref(), options.path.as_deref()) else {
        return Ok(unparsed_result(source, total_lines));
    };
    let mut parser = Parser::new();
    parser.set_language(&language.get_ts_language()).map_err(|err| format!("Failed to load tree-sitter language: {err}"))?;
    let Some(tree) = parser.parse(&source, None) else {
        return Ok(unparsed_result(source, total_lines));
    };
    let root = tree.root_node();
    if root.has_error() {
        return Ok(unparsed_result(source, total_lines));
    }

    let min_body_lines = options.min_body_lines.unwrap_or(DEFAULT_MIN_BODY_LINES).max(2);
    let min_comment_lines = options.min_comment_lines.unwrap_or(DEFAULT_MIN_COMMENT_LINES).max(4);
    let mut roots = Vec::new();
    collect_elidable(root, false, language, min_body_lines, min_comment_lines, &mut roots);
    let spans = normalize_spans(roots, total_lines);
    let segments = build_segments(&source, total_lines, &spans);
    Ok(SummaryResult { language: Some(language.canonical_name().to_string()), parsed: true, elided: !spans.is_empty(), total_lines, segments })
}

fn resolve_language(lang: Option<&str>, path: Option<&str>) -> Option<SupportLang> {
    if let Some(lang) = lang.map(str::trim).filter(|lang| !lang.is_empty()) {
        return SupportLang::from_alias(lang);
    }
    let path = path?.trim();
    if path.is_empty() {
        return None;
    }
    SupportLang::from_path(Path::new(path))
}

fn unparsed_result(source: String, total_lines: u32) -> SummaryResult {
    let segments = if source.is_empty() {
        Vec::new()
    } else {
        vec![SummarySegment { kind: "kept".to_string(), start_line: 1, end_line: total_lines, text: Some(source) }]
    };
    SummaryResult { language: None, parsed: false, elided: false, total_lines, segments }
}

fn count_lines(source: &str) -> u32 {
    if source.is_empty() { 0 } else { source.lines().count().clamp(1, u32::MAX as usize) as u32 }
}

fn node_start_line(node: Node<'_>) -> u32 {
    node.start_position().row.saturating_add(1).min(u32::MAX as usize) as u32
}

fn node_end_line(node: Node<'_>) -> u32 {
    node.end_position().row.saturating_add(1).min(u32::MAX as usize) as u32
}

/// 노드의 마지막 내용 바이트가 있는 줄. tree-sitter의 끝 위치가 개행 다음(다음 줄 0열)이면 한 줄 뺀다.
fn node_content_end_line(node: Node<'_>) -> u32 {
    let pos = node.end_position();
    let row = if pos.column == 0 && pos.row > 0 { pos.row - 1 } else { pos.row };
    row.saturating_add(1).min(u32::MAX as usize) as u32
}

fn node_line_count(node: Node<'_>) -> u32 {
    node_end_line(node).saturating_sub(node_start_line(node)).saturating_add(1)
}

/// 원본 `collect_elidable_tree`. `inside`가 참이면 이미 접힌 구간 안이라 뿌리 구간으로 모으지 않는다.
fn collect_elidable(node: Node<'_>, inside: bool, language: SupportLang, min_body_lines: u32, min_comment_lines: u32, roots: &mut Vec<LineSpan>) {
    let total_lines = node_line_count(node);
    if is_comment_kind(language, node.kind()) {
        if total_lines >= min_comment_lines {
            let start_line = node_start_line(node) + 2;
            let end_line = node_end_line(node).saturating_sub(1);
            if start_line <= end_line && !inside {
                roots.push(LineSpan { start: start_line, end: end_line });
            }
        }
        return;
    }

    let mut current_inside = inside;
    if is_elidable_kind(language, node.kind()) && total_lines >= min_body_lines {
        let start_line = node_start_line(node) + 1;
        let end_line = node_end_line(node).saturating_sub(1);
        if start_line <= end_line {
            if !inside {
                roots.push(LineSpan { start: start_line, end: end_line });
            }
            current_inside = true;
        }
    }

    // 연속한 import 같은 묶음 형제: 합친 줄 범위가 문턱 이상이면 첫·끝 문장은 남기고 그 사이만 접는다.
    let child_count = node.child_count();
    let mut run_first: Option<Node<'_>> = None;
    let mut run_last: Option<Node<'_>> = None;
    let mut run_count: u32 = 0;
    for index in 0..child_count {
        let Some(child) = node.child(index) else { continue };
        if is_groupable_kind(language, child.kind()) {
            if run_first.is_none() {
                run_first = Some(child);
            }
            run_last = Some(child);
            run_count += 1;
        } else {
            flush_groupable_run(run_first, run_last, run_count, min_body_lines, current_inside, roots);
            run_first = None;
            run_last = None;
            run_count = 0;
        }
    }
    flush_groupable_run(run_first, run_last, run_count, min_body_lines, current_inside, roots);

    for index in 0..child_count {
        if let Some(child) = node.child(index) {
            collect_elidable(child, current_inside, language, min_body_lines, min_comment_lines, roots);
        }
    }
}

fn flush_groupable_run(first: Option<Node<'_>>, last: Option<Node<'_>>, count: u32, min_body_lines: u32, inside: bool, roots: &mut Vec<LineSpan>) {
    if count < 2 {
        return;
    }
    let (Some(first), Some(last)) = (first, last) else { return };
    let first_start = node_start_line(first);
    let last_start = node_start_line(last);
    let last_end = node_end_line(last);
    let span_lines = last_end.saturating_sub(first_start).saturating_add(1);
    if span_lines < min_body_lines {
        return;
    }
    // 일부 문법은 노드 범위에 끝 개행을 넣어 end_line이 다음 형제의 첫 줄로 밀린다. 첫 노드의 마지막 내용 줄을 하한으로 쓴다.
    let first_content_end = node_content_end_line(first).min(last_start.saturating_sub(1));
    let start = first_content_end.saturating_add(1);
    let end = last_start.saturating_sub(1);
    if start <= end && !inside {
        roots.push(LineSpan { start, end });
    }
}

fn normalize_spans(mut spans: Vec<LineSpan>, total_lines: u32) -> Vec<LineSpan> {
    if total_lines == 0 {
        return Vec::new();
    }
    spans.retain(|span| span.start <= span.end && span.start <= total_lines);
    for span in &mut spans {
        span.end = span.end.min(total_lines);
    }
    spans.sort_by_key(|span| (span.start, span.end));
    let mut merged: Vec<LineSpan> = Vec::new();
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.start <= last.end.saturating_add(1)
        {
            last.end = last.end.max(span.end);
            continue;
        }
        merged.push(span);
    }
    merged
}

fn build_segments(source: &str, total_lines: u32, spans: &[LineSpan]) -> Vec<SummarySegment> {
    if total_lines == 0 {
        return Vec::new();
    }
    let source_lines: Vec<&str> = source.lines().collect();
    let elided_lines = spans.iter().flat_map(|span| span.start..=span.end).collect::<BTreeSet<_>>();
    let mut segments = Vec::new();
    let mut current_kind: Option<&str> = None;
    let mut current_start = 1;
    let mut current_lines: Vec<&str> = Vec::new();

    for line_number in 1..=total_lines {
        let is_elided = elided_lines.contains(&line_number);
        let kind = if is_elided { "elided" } else { "kept" };
        if current_kind.is_some_and(|existing| existing != kind) {
            push_segment(&mut segments, current_kind.expect("kind set"), current_start, line_number - 1, &current_lines);
            current_start = line_number;
            current_lines.clear();
        }
        current_kind = Some(kind);
        if !is_elided {
            let index = line_number.saturating_sub(1) as usize;
            current_lines.push(source_lines.get(index).copied().unwrap_or_default());
        }
    }
    if let Some(kind) = current_kind {
        push_segment(&mut segments, kind, current_start, total_lines, &current_lines);
    }
    segments
}

fn push_segment(segments: &mut Vec<SummarySegment>, kind: &str, start_line: u32, end_line: u32, lines: &[&str]) {
    segments.push(SummarySegment { kind: kind.to_string(), start_line, end_line, text: (kind == "kept").then(|| lines.join("\n")) });
}

fn is_comment_kind(language: SupportLang, kind: &str) -> bool {
    match language {
        SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript => kind == "comment",
        SupportLang::Rust => kind == "block_comment",
        SupportLang::Python => kind == "comment",
        SupportLang::Go => kind == "comment",
        SupportLang::Java => kind == "block_comment",
        SupportLang::C | SupportLang::Cpp => kind == "comment",
        SupportLang::CSharp => kind == "comment",
        SupportLang::Ruby => kind == "comment",
        SupportLang::Php => kind == "comment",
        _ => false,
    }
}

fn is_elidable_kind(language: SupportLang, kind: &str) -> bool {
    match language {
        SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript => matches!(
            kind,
            "statement_block"
                | "function_body"
                | "object"
                | "array"
                | "template_string"
                | "class_body"
                | "interface_body"
                | "enum_body"
                | "object_type"
                | "switch_body"
                | "jsx_element"
                | "jsx_self_closing_element"
        ),
        SupportLang::Rust => matches!(
            kind,
            "block"
                | "array_expression"
                | "tuple_expression"
                | "struct_expression"
                | "match_block"
                | "raw_string_literal"
                | "declaration_list"
                | "field_declaration_list"
                | "ordered_field_declaration_list"
                | "enum_variant_list"
                | "where_clause"
                | "use_list"
                | "macro_definition"
                | "token_tree"
        ),
        SupportLang::Python => matches!(
            kind,
            "block"
                | "dictionary"
                | "list"
                | "set"
                | "string"
                | "tuple"
                | "argument_list"
                | "parameters"
                | "parenthesized_expression"
                | "list_comprehension"
                | "set_comprehension"
                | "dictionary_comprehension"
                | "generator_expression"
                | "import_from_statement"
                | "subscript"
        ),
        SupportLang::Go => matches!(
            kind,
            "block"
                | "composite_literal"
                | "interpreted_string_literal"
                | "raw_string_literal"
                | "import_spec_list"
                | "const_declaration"
                | "var_declaration"
                | "field_declaration_list"
                | "interface_type"
                | "expression_switch_statement"
                | "type_switch_statement"
                | "select_statement"
        ),
        SupportLang::Java => matches!(
            kind,
            "block"
                | "array_initializer"
                | "class_body"
                | "interface_body"
                | "enum_body"
                | "annotation_type_body"
                | "constructor_body"
                | "switch_block"
                | "string_literal"
        ),
        SupportLang::C => matches!(kind, "compound_statement" | "initializer_list" | "string_literal" | "field_declaration_list" | "enumerator_list" | "concatenated_string"),
        SupportLang::Cpp => matches!(
            kind,
            "compound_statement"
                | "initializer_list"
                | "string_literal"
                | "field_declaration_list"
                | "enumerator_list"
                | "concatenated_string"
                | "declaration_list"
                | "raw_string_literal"
                | "requires_clause"
        ),
        SupportLang::CSharp => matches!(
            kind,
            "block"
                | "initializer_expression"
                | "array_initializer_expression"
                | "declaration_list"
                | "enum_member_declaration_list"
                | "switch_expression"
                | "raw_string_literal"
                | "interpolated_string_expression"
        ),
        SupportLang::Ruby => matches!(kind, "body_statement" | "method" | "do_block" | "array" | "hash" | "block" | "case" | "heredoc_body"),
        SupportLang::Php => matches!(kind, "compound_statement" | "array_creation_expression" | "declaration_list" | "enum_declaration_list" | "match_block" | "heredoc" | "nowdoc"),
        SupportLang::Bash => matches!(kind, "compound_statement" | "if_statement" | "case_statement" | "do_group" | "subshell" | "array" | "heredoc_body"),
        SupportLang::Html => matches!(kind, "element" | "script_element" | "style_element"),
        SupportLang::Css => matches!(kind, "block" | "keyframe_block_list"),
        SupportLang::Json => matches!(kind, "object" | "array"),
        SupportLang::Markdown => matches!(kind, "fenced_code_block" | "pipe_table" | "list"),
        // 닫는 토큰 앵커가 없는 데이터 형식(Yaml 매핑, Toml 표)은 접으면 읽을 내용이 사라지므로 접지 않는다.
        SupportLang::Yaml | SupportLang::Toml => false,
    }
}

fn is_groupable_kind(language: SupportLang, kind: &str) -> bool {
    match language {
        SupportLang::TypeScript | SupportLang::Tsx | SupportLang::JavaScript => kind == "import_statement",
        SupportLang::Rust => matches!(kind, "use_declaration" | "extern_crate_declaration"),
        SupportLang::Python => matches!(kind, "import_statement" | "import_from_statement" | "future_import_statement"),
        SupportLang::Go => kind == "import_declaration",
        SupportLang::Java => kind == "import_declaration",
        SupportLang::C | SupportLang::Cpp => kind == "preproc_include",
        SupportLang::CSharp => kind == "using_directive",
        SupportLang::Php => kind == "namespace_use_declaration",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summarize(code: &str, path: &str) -> SummaryResult {
        summarize_code(SummaryOptions { code: code.to_string(), path: Some(path.to_string()), ..Default::default() }).expect("요약 성공")
    }

    fn kinds(result: &SummaryResult) -> Vec<&str> {
        result.segments.iter().map(|segment| segment.kind.as_str()).collect()
    }

    #[test]
    fn 타입스크립트_함수_본문을_접는다() {
        let result = summarize("export function greet(name: string): string {\n\tconst clean = name.trim();\n\tconst label = clean || 'world';\n\treturn `hello ${label}`;\n}\n", "fixture.ts");
        assert!(result.parsed && result.elided);
        assert_eq!(result.language.as_deref(), Some("typescript"));
        assert_eq!(kinds(&result), vec!["kept", "elided", "kept"]);
        assert_eq!(result.segments[0].text.as_deref(), Some("export function greet(name: string): string {"));
        assert_eq!((result.segments[1].start_line, result.segments[1].end_line), (2, 4));
        assert_eq!(result.segments[2].text.as_deref(), Some("}"));
    }

    #[test]
    fn 러스트_impl_경계는_남기고_메서드_본문만_접는다() {
        let result = summarize("struct Greeter;\n\nimpl Greeter {\n\tfn greet(&self) -> String {\n\t\tlet name = \"world\";\n\t\tlet label = name.to_uppercase();\n\t\tformat!(\"hello {label}\")\n\t}\n}\n", "fixture.rs");
        assert!(result.parsed && result.elided);
        let rendered = result.segments.iter().map(|s| s.text.clone().unwrap_or_else(|| "...".to_string())).collect::<Vec<_>>().join("\n");
        assert!(rendered.contains("impl Greeter {\n...\n}"));
    }

    #[test]
    fn 파이썬_함수_본문을_접는다() {
        let result = summarize("class Greeter:\n    def greet(self, name: str) -> str:\n        clean = name.strip()\n        label = clean or 'world'\n        return f'hello {label}'\n", "fixture.py");
        assert!(result.parsed && result.elided);
        assert_eq!(kinds(&result), vec!["kept", "elided", "kept"]);
    }

    #[test]
    fn 짧은_본문은_문턱_설정에_따라_접는다() {
        let code = "function small() {\n\treturn 1;\n}\n";
        assert!(!summarize(code, "fixture.ts").elided);
        let result = summarize_code(SummaryOptions { code: code.to_string(), lang: Some("typescript".to_string()), min_body_lines: Some(3), ..Default::default() }).unwrap();
        assert!(result.elided);
    }

    #[test]
    fn 문법_오류나_모르는_언어는_파싱하지_않은_결과다() {
        let broken = summarize("export function broken( {\n", "fixture.ts");
        assert!(!broken.parsed && !broken.elided);
        assert_eq!(broken.segments.len(), 1);
        let text = summarize("plain text\nwith lines\n", "fixture.txt");
        assert!(!text.parsed);
        assert_eq!(text.segments[0].text.as_deref(), Some("plain text\nwith lines\n"));
    }

    #[test]
    fn import_묶음은_첫과_끝_문장만_남긴다() {
        let code = "import a from \"a\";\nimport b from \"b\";\nimport c from \"c\";\nimport d from \"d\";\nimport e from \"e\";\nimport f from \"f\";\n\nexport function main() {}\n";
        let result = summarize(code, "fixture.ts");
        let elided = result.segments.iter().find(|seg| seg.kind == "elided").expect("접힌 구간");
        assert_eq!((elided.start_line, elided.end_line), (2, 5));
    }
}
