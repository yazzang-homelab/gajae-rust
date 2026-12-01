//! turndown 규칙 표(우선순위는 원본 `rules.add`의 unshift 순서): listItem·heading·strikethrough(markit) → taskListItems·table 계열·
//! highlightedCodeBlock(gfm) → 기본 규칙 → table 보존(`keep`) → 기본 대체.

use super::read_html::Dom;
use super::read_html_md::{escape_markdown, is_block, js_trim, trim_newlines};

/// 표 행이 제목 행인가(원본 gfm `isHeadingRow`).
fn is_heading_row(dom: &Dom, tr: usize) -> bool {
    let Some(parent) = dom.nodes[tr].parent else { return false };
    if dom.name(parent) == "THEAD" {
        return true;
    }
    dom.first_child(parent) == Some(tr) && (dom.name(parent) == "TABLE" || is_first_tbody(dom, parent)) && dom.nodes[tr].children.iter().all(|&c| dom.name(c) == "TH")
}

fn is_first_tbody(dom: &Dom, el: usize) -> bool {
    dom.name(el) == "TBODY"
        && match dom.prev_sibling(el) {
            None => true,
            Some(p) => dom.name(p) == "THEAD" && dom.text_content(p).chars().all(super::read_html_md::is_js_space),
        }
}

/// `table.rows[0]`: THEAD 행, 본문 행, TFOOT 행 순.
fn first_row(dom: &Dom, table: usize) -> Option<usize> {
    let kids = &dom.nodes[table].children;
    let rows_of = |section: &str| -> Vec<usize> { kids.iter().filter(|&&c| dom.name(c) == section).flat_map(|&s| dom.nodes[s].children.iter().copied().filter(|&r| dom.name(r) == "TR")).collect() };
    let mut rows = rows_of("THEAD");
    for &c in kids {
        match dom.name(c) {
            "TR" => rows.push(c),
            "TBODY" => rows.extend(dom.nodes[c].children.iter().copied().filter(|&r| dom.name(r) == "TR")),
            _ => {}
        }
    }
    rows.extend(rows_of("TFOOT"));
    rows.first().copied()
}

fn clean_attribute(a: &str) -> String {
    regex::Regex::new(r"(\n+\s*)+").expect("정적 정규식").replace_all(a, "\n").into_owned()
}

fn escape_link_destination(d: &str) -> String {
    let mut e = String::new();
    for c in d.chars() {
        if matches!(c, '<' | '>' | '(' | ')') {
            e.push('\\');
        }
        e.push(c);
    }
    if e.contains(' ') { format!("<{e}>") } else { e }
}

fn cell(content: &str, dom: &Dom, id: usize) -> String {
    let index = dom.nodes[id].parent.and_then(|p| dom.nodes[p].children.iter().position(|&c| c == id)).unwrap_or(0);
    format!("{}{content} |", if index == 0 { "| " } else { " " })
}

fn element_children(dom: &Dom, id: usize) -> Vec<usize> {
    dom.nodes[id].children.iter().copied().filter(|&c| dom.is_element(c)).collect()
}

fn has_highlight_class(dom: &Dom, id: usize) -> Option<String> {
    let class = dom.attr(id, "class")?;
    let re = regex::Regex::new(r"highlight-(?:text|source)-([a-z0-9]+)").expect("정적 정규식");
    re.captures(class).map(|c| c[1].to_string())
}

/// 노드에 맞는 규칙의 치환 결과(`content`는 자식 처리 결과).
pub(super) fn replace(dom: &Dom, id: usize, content: &str) -> String {
    let name = dom.name(id);
    let parent = dom.nodes[id].parent;
    match name {
        "LI" => list_item(dom, id, content, parent),
        "H1" | "H2" | "H3" | "H4" | "H5" | "H6" => {
            let level: usize = name[1..].parse().unwrap_or(1);
            let cleaned = content.replace("\\.", ".");
            format!("\n\n{} {}\n\n", "#".repeat(level), js_trim(&cleaned))
        }
        "DEL" | "S" | "STRIKE" => format!("~~{content}~~"),
        "INPUT" if dom.attr(id, "type") == Some("checkbox") && parent.is_some_and(|p| dom.name(p) == "LI") => {
            format!("{} ", if dom.attr(id, "checked").is_some() { "[x]" } else { "[ ]" })
        }
        "THEAD" | "TBODY" | "TFOOT" => content.to_string(),
        "TABLE" if first_row(dom, id).is_some_and(|r| is_heading_row(dom, r)) => format!("\n\n{}\n\n", content.replacen("\n\n", "\n", 1)),
        "TR" => {
            let mut border = String::new();
            if is_heading_row(dom, id) {
                for &c in &dom.nodes[id].children {
                    let align = dom.attr(c, "align").unwrap_or("").to_lowercase();
                    let b = match align.as_str() {
                        "left" => ":--",
                        "right" => "--:",
                        "center" => ":-:",
                        _ => "---",
                    };
                    border.push_str(&cell(b, dom, c));
                }
            }
            format!("\n{content}{}", if border.is_empty() { String::new() } else { format!("\n{border}") })
        }
        "TH" | "TD" => cell(content, dom, id),
        "DIV" if has_highlight_class(dom, id).is_some() && dom.first_child(id).is_some_and(|f| dom.name(f) == "PRE") => {
            let lang = has_highlight_class(dom, id).unwrap_or_default();
            let first = dom.first_child(id).unwrap_or(0);
            format!("\n\n```{lang}\n{}\n```\n\n", dom.text_content(first))
        }
        "P" => format!("\n\n{content}\n\n"),
        "BR" => "  \n".to_string(),
        "BLOCKQUOTE" => {
            let t = trim_newlines(content);
            let quoted: Vec<String> = t.split('\n').map(|l| format!("> {l}")).collect();
            format!("\n\n{}\n\n", quoted.join("\n"))
        }
        "UL" | "OL" => {
            if parent.is_some_and(|p| dom.name(p) == "LI" && element_children(dom, p).last() == Some(&id)) { format!("\n{content}") } else { format!("\n\n{content}\n\n") }
        }
        "PRE" if dom.first_child(id).is_some_and(|f| dom.name(f) == "CODE") => {
            let code_el = dom.first_child(id).unwrap_or(0);
            let class = dom.attr(code_el, "class").unwrap_or("");
            let language = regex::Regex::new(r"language-(\S+)").expect("정적 정규식").captures(class).map_or(String::new(), |c| c[1].to_string());
            let code = dom.text_content(code_el);
            let mut fence_size = 3;
            for line in code.split('\n') {
                let n = line.chars().take_while(|&c| c == '`').count();
                if n >= 3 && n >= fence_size {
                    fence_size = n + 1;
                }
            }
            let fence = "`".repeat(fence_size);
            let body = code.strip_suffix('\n').unwrap_or(&code);
            format!("\n\n{fence}{language}\n{body}\n{fence}\n\n")
        }
        "HR" => "\n\n* * *\n\n".to_string(),
        "A" if dom.attr(id, "href").is_some_and(|h| !h.is_empty()) => {
            let href = escape_link_destination(dom.attr(id, "href").unwrap_or(""));
            let title = clean_attribute(dom.attr(id, "title").unwrap_or("")).replace('"', "\\\"");
            let title_part = if title.is_empty() { String::new() } else { format!(" \"{title}\"") };
            format!("[{content}]({href}{title_part})")
        }
        "EM" | "I" => {
            if js_trim(content).is_empty() { String::new() } else { format!("_{content}_") }
        }
        "STRONG" | "B" => {
            if js_trim(content).is_empty() { String::new() } else { format!("**{content}**") }
        }
        "CODE" if !(parent.is_some_and(|p| dom.name(p) == "PRE") && dom.prev_sibling(id).is_none() && dom.next_sibling(id).is_none()) => inline_code(content),
        "IMG" => {
            let alt = escape_markdown(&clean_attribute(dom.attr(id, "alt").unwrap_or("")));
            let src = escape_link_destination(dom.attr(id, "src").unwrap_or(""));
            let title = clean_attribute(dom.attr(id, "title").unwrap_or(""));
            let title_part = if title.is_empty() { String::new() } else { format!(" \"{}\"", title.replace('"', "\\\"")) };
            if src.is_empty() { String::new() } else { format!("![{alt}]({src}{title_part})") }
        }
        // `keep`: 제목 행이 없는 표는 HTML 그대로 둔다.
        "TABLE" => {
            if is_block(dom, id) { format!("\n\n{}\n\n", dom.outer_html(id)) } else { dom.outer_html(id) }
        }
        _ => {
            if is_block(dom, id) { format!("\n\n{content}\n\n") } else { content.to_string() }
        }
    }
}

fn list_item(dom: &Dom, id: usize, content: &str, parent: Option<usize>) -> String {
    // 원본: content.replace(/^\n+/,"").replace(/\n+$/,"\n").replace(/\n/gm,"\n  ")
    let c = content.trim_start_matches('\n');
    let stripped = c.trim_end_matches('\n');
    let c = if stripped.len() == c.len() { c.to_string() } else { format!("{stripped}\n") };
    let c = c.replace('\n', "\n  ");
    let mut prefix = "- ".to_string();
    if let Some(p) = parent.filter(|&p| dom.name(p) == "OL") {
        let start = dom.attr(p, "start").filter(|s| !s.is_empty()).and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(1.0);
        let index = element_children(dom, p).iter().position(|&c| c == id).unwrap_or(0);
        prefix = format!("{}. ", super::read_sqlite::js_number(start + index as f64));
    }
    format!("{prefix}{c}{}", if dom.next_sibling(id).is_some() { "\n" } else { "" })
}

fn inline_code(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let content = content.replace("\r\n", " ").replace(['\r', '\n'], " ");
    let chars: Vec<char> = content.chars().collect();
    let spaced_inner = chars.len() >= 3 && chars[0] == ' ' && chars[chars.len() - 1] == ' ' && chars[1..chars.len() - 1].iter().any(|&c| c != ' ');
    let extra = content.starts_with('`') || content.ends_with('`') || spaced_inner;
    let extra_space = if extra { " " } else { "" };
    let runs: Vec<String> = {
        let mut v = Vec::new();
        let mut cur = String::new();
        for c in content.chars() {
            if c == '`' {
                cur.push(c);
            } else if !cur.is_empty() {
                v.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            v.push(cur);
        }
        v
    };
    let mut delimiter = "`".to_string();
    while runs.contains(&delimiter) {
        delimiter.push('`');
    }
    format!("{delimiter}{extra_space}{content}{extra_space}{delimiter}")
}
