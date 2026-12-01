//! turndown 7.2.4 + turndown-plugin-gfm 1.0.2 + markit의 `createTurndown` 설정(atx 제목·fenced 코드·`-` 목록)의 이식.
//! 원본: `vendor/markit-ai/dist/utils/turndown.js`와 turndown 본체. 규칙은 `read_html_rules.rs`.

use super::read_html::{Dom, Kind, is_void};

const BLOCK: &[&str] = &[
    "ADDRESS", "ARTICLE", "ASIDE", "AUDIO", "BLOCKQUOTE", "BODY", "CANVAS", "CENTER", "DD", "DIR", "DIV", "DL", "DT", "FIELDSET", "FIGCAPTION", "FIGURE", "FOOTER", "FORM", "FRAMESET", "H1", "H2", "H3", "H4",
    "H5", "H6", "HEADER", "HGROUP", "HR", "HTML", "ISINDEX", "LI", "MAIN", "MENU", "NAV", "NOFRAMES", "NOSCRIPT", "OL", "OUTPUT", "P", "PRE", "SECTION", "TABLE", "TBODY", "TD", "TFOOT", "TH", "THEAD", "TR", "UL",
];
const MEANINGFUL_WHEN_BLANK: [&str; 11] = ["A", "TABLE", "THEAD", "TBODY", "TFOOT", "TH", "TD", "IFRAME", "SCRIPT", "AUDIO", "VIDEO"];

/// JS `\s`.
pub(super) fn is_js_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn is_ascii_ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

pub(super) fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

pub(super) fn is_block(dom: &Dom, id: usize) -> bool {
    dom.is_element(id) && BLOCK.contains(&dom.name(id))
}

fn text_of(dom: &Dom, id: usize) -> Option<&str> {
    match &dom.nodes[id].kind {
        Kind::Text(t) => Some(t),
        Kind::Element { .. } => None,
    }
}

fn set_text(dom: &mut Dom, id: usize, s: String) {
    dom.nodes[id].kind = Kind::Text(s);
}

fn remove(dom: &mut Dom, id: usize) -> usize {
    let next = dom.next_sibling(id).or(dom.nodes[id].parent).unwrap_or(0);
    if let Some(p) = dom.nodes[id].parent {
        dom.nodes[p].children.retain(|&c| c != id);
    }
    next
}

fn next_node(dom: &Dom, prev: Option<usize>, current: usize) -> usize {
    let is_pre = dom.name(current) == "PRE";
    if prev.is_some_and(|p| dom.nodes[p].parent == Some(current)) || is_pre {
        return dom.next_sibling(current).or(dom.nodes[current].parent).unwrap_or(0);
    }
    dom.first_child(current).or_else(|| dom.next_sibling(current)).or(dom.nodes[current].parent).unwrap_or(0)
}

/// 원본 `collapseWhitespace`.
pub(super) fn collapse_whitespace(dom: &mut Dom, element: usize) {
    if dom.first_child(element).is_none() || dom.name(element) == "PRE" {
        return;
    }
    let mut prev_text: Option<usize> = None;
    let mut keep_leading = false;
    let mut prev: Option<usize> = None;
    let mut node = next_node(dom, prev, element);
    while node != element {
        if let Some(data) = text_of(dom, node) {
            let mut collapsed = String::new();
            let mut in_ws = false;
            for c in data.chars() {
                if matches!(c, ' ' | '\r' | '\n' | '\t') {
                    if !in_ws {
                        collapsed.push(' ');
                    }
                    in_ws = true;
                } else {
                    collapsed.push(c);
                    in_ws = false;
                }
            }
            let prev_ends_space = prev_text.is_some_and(|p| text_of(dom, p).is_some_and(|t| t.ends_with(' ')));
            if (prev_text.is_none() || prev_ends_space) && !keep_leading && collapsed.starts_with(' ') {
                collapsed.remove(0);
            }
            if collapsed.is_empty() {
                node = remove(dom, node);
                continue;
            }
            set_text(dom, node, collapsed);
            prev_text = Some(node);
        } else {
            let name = dom.name(node).to_string();
            if is_block(dom, node) || name == "BR" {
                if let Some(p) = prev_text
                    && let Some(t) = text_of(dom, p)
                    && let Some(stripped) = t.strip_suffix(' ')
                {
                    let s = stripped.to_string();
                    set_text(dom, p, s);
                }
                prev_text = None;
                keep_leading = false;
            } else if is_void(&name) || name == "PRE" {
                prev_text = None;
                keep_leading = true;
            } else if prev_text.is_some() {
                keep_leading = false;
            }
        }
        let n = next_node(dom, prev, node);
        prev = Some(node);
        node = n;
    }
    if let Some(p) = prev_text
        && let Some(t) = text_of(dom, p)
    {
        let stripped = t.strip_suffix(' ').unwrap_or(t).to_string();
        if stripped.is_empty() {
            remove(dom, p);
        } else {
            set_text(dom, p, stripped);
        }
    }
}

/// 원본 `escapeMarkdown`.
pub(super) fn escape_markdown(s: &str) -> String {
    let mut s = s.replace('\\', "\\\\").replace('*', "\\*");
    if s.starts_with('-') {
        s.insert(0, '\\');
    }
    if s.starts_with("+ ") {
        s.insert(0, '\\');
    }
    let eq = s.chars().take_while(|&c| c == '=').count();
    if eq > 0 {
        s.insert(0, '\\');
    }
    let hashes = s.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&hashes) && s[hashes..].starts_with(' ') {
        s.insert(0, '\\');
    }
    s = s.replace('`', "\\`");
    if s.starts_with("~~~~") {
        s.insert(0, '\\');
    }
    s = s.replace('[', "\\[").replace(']', "\\]");
    if s.starts_with('>') {
        s.insert(0, '\\');
    }
    s = s.replace('_', "\\_");
    let digits = s.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && s[digits..].starts_with(". ") {
        s = format!("{}\\{}", &s[..digits], &s[digits..]);
    }
    s
}

fn is_blank(dom: &Dom, id: usize) -> bool {
    let name = dom.name(id);
    !is_void(name) && !MEANINGFUL_WHEN_BLANK.contains(&name) && dom.text_content(id).chars().all(is_js_space) && !dom.has_descendant(id, &["AREA", "BASE", "BR", "COL", "COMMAND", "EMBED", "HR", "IMG", "INPUT", "KEYGEN", "LINK", "META", "PARAM", "SOURCE", "TRACK", "WBR"]) && !dom.has_descendant(id, &MEANINGFUL_WHEN_BLANK)
}

fn flanked(dom: &Dom, left: bool, id: usize) -> bool {
    let sibling = if left { dom.prev_sibling(id) } else { dom.next_sibling(id) };
    let Some(s) = sibling else { return false };
    let check = |t: &str| if left { t.ends_with(' ') } else { t.starts_with(' ') };
    if let Some(t) = text_of(dom, s) {
        return check(t);
    }
    if !is_block(dom, s) { check(&dom.text_content(s)) } else { false }
}

/// 원본 `flankingWhitespace`: `(앞, 뒤)`.
fn flanking_whitespace(dom: &Dom, id: usize) -> (String, String) {
    if is_block(dom, id) {
        return (String::new(), String::new());
    }
    let text = dom.text_content(id);
    let chars: Vec<char> = text.chars().collect();
    let all_space = chars.iter().all(|&c| is_js_space(c));
    let lead_ascii_len = chars.iter().take_while(|&&c| is_ascii_ws(c)).count();
    let lead_total = chars.iter().take_while(|&&c| is_js_space(c)).count();
    let mut leading: String = chars[..lead_total].iter().collect();
    let leading_ascii: String = chars[..lead_ascii_len].iter().collect();
    let leading_non_ascii: String = chars[lead_ascii_len..lead_total].iter().collect();
    let (mut trailing, mut trailing_ascii, mut trailing_non_ascii) = (String::new(), String::new(), String::new());
    if !all_space {
        let trail_total = chars.iter().rev().take_while(|&&c| is_js_space(c)).count();
        let trail_ascii = chars.iter().rev().take_while(|&&c| is_ascii_ws(c)).count();
        let n = chars.len();
        trailing = chars[n - trail_total..].iter().collect();
        trailing_ascii = chars[n - trail_ascii..].iter().collect();
        trailing_non_ascii = chars[n - trail_total..n - trail_ascii].iter().collect();
    }
    if !leading_ascii.is_empty() && flanked(dom, true, id) {
        leading = leading_non_ascii;
    }
    if !trailing_ascii.is_empty() && flanked(dom, false, id) {
        trailing = trailing_non_ascii;
    }
    (leading, trailing)
}

fn is_code(dom: &Dom, id: usize) -> bool {
    let mut cur = Some(id);
    while let Some(n) = cur {
        if dom.name(n) == "CODE" {
            return true;
        }
        cur = dom.nodes[n].parent;
    }
    false
}

fn trim_leading_newlines(s: &str) -> &str {
    s.trim_start_matches('\n')
}

fn trim_trailing_newlines(s: &str) -> &str {
    s.trim_end_matches('\n')
}

pub(super) fn trim_newlines(s: &str) -> &str {
    trim_trailing_newlines(trim_leading_newlines(s))
}

fn join(output: &str, replacement: &str) -> String {
    let s1 = trim_trailing_newlines(output);
    let s2 = trim_leading_newlines(replacement);
    let nls = (output.len() - s1.len()).max(replacement.len() - s2.len());
    format!("{s1}{}{s2}", &"\n\n"[..nls.min(2)])
}

fn process(dom: &Dom, parent: usize) -> String {
    let mut output = String::new();
    for &child in &dom.nodes[parent].children {
        let replacement = match &dom.nodes[child].kind {
            Kind::Text(t) => {
                if is_code(dom, child) { t.clone() } else { escape_markdown(t) }
            }
            Kind::Element { .. } => replacement_for_node(dom, child),
        };
        output = join(&output, &replacement);
    }
    output
}

fn replacement_for_node(dom: &Dom, id: usize) -> String {
    let content = process(dom, id);
    let (leading, trailing) = flanking_whitespace(dom, id);
    let content = if !leading.is_empty() || !trailing.is_empty() { js_trim(&content).to_string() } else { content };
    let body = if is_blank(dom, id) { if is_block(dom, id) { "\n\n".to_string() } else { String::new() } } else { super::read_html_rules::replace(dom, id, &content) };
    format!("{leading}{body}{trailing}")
}

/// 원본 `turndown(input)`.
pub(super) fn turndown(html: &str) -> String {
    if html.is_empty() {
        return String::new();
    }
    let mut dom = Dom::parse(html);
    collapse_whitespace(&mut dom, 0);
    let output = process(&dom, 0);
    let output = output.trim_start_matches(['\t', '\r', '\n']);
    output.trim_end_matches(is_js_space).to_string()
}

/// markit `normalizeTablesHtml`.
pub(super) fn normalize_tables_html(html: &str) -> String {
    let cell = regex::Regex::new(r"(?is)<(td|th)([^>]*)>(.*?)</(td|th)>").expect("정적 정규식");
    let lead_p = regex::Regex::new(r"(?i)^\s*<p>").expect("정적 정규식");
    let trail_p = regex::Regex::new(r"(?i)</p>\s*$").expect("정적 정규식");
    let mid_p = regex::Regex::new(r"(?i)</p>\s*<p>").expect("정적 정규식");
    let result = cell.replace_all(html, |c: &regex::Captures| {
        let stripped = lead_p.replace(&c[3], "");
        let stripped = trail_p.replace(&stripped, "");
        let stripped = mid_p.replace_all(&stripped, " ");
        format!("<{}{}>{}</{}>", &c[1], &c[2], stripped, &c[4])
    });
    let table = regex::Regex::new(r"(?is)<table([^>]*)>\s*(?:<tbody>\s*)?(<tr.*?</tr>)(.*?)</(?:tbody>\s*</)?table>").expect("정적 정규식");
    let td_open = regex::Regex::new(r"(?i)<td").expect("정적 정규식");
    let td_close = regex::Regex::new(r"(?i)</td>").expect("정적 정규식");
    table
        .replace_all(&result, |c: &regex::Captures| {
            let opened = td_open.replace_all(&c[2], "<th");
            let head = td_close.replace_all(&opened, "</th>");
            format!("<table{}><thead>{}</thead><tbody>{}</tbody></table>", &c[1], head, &c[3])
        })
        .into_owned()
}

/// 원본 `htmlToMarkdown(html, { cleanContent: true })`의 자리: 머리·스크립트·스타일 등 본문이 아닌 요소를 걷어내고 turndown 규칙으로 바꾼다.
/// 원본 네이티브 변환기(`html-to-markdown-rs`)와는 세부 출력이 다를 수 있다.
pub(super) fn html_to_markdown_clean(html: &str) -> Option<String> {
    let strip = regex::Regex::new(r"(?is)<(head|script|style|noscript|template|svg)\b.*?</(head|script|style|noscript|template|svg)\s*>").expect("정적 정규식");
    let cleaned = strip.replace_all(html, "");
    let md = turndown(&normalize_tables_html(&cleaned));
    Some(md)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 기대값은 `vendor/markit-ai/dist/utils/turndown.js`(`createTurndown` + `normalizeTablesHtml`)를 bun으로 돌려 얻었다.
    #[test]
    fn turndown_matches_original_outputs() {
        let cases: [(&str, &str); 5] = [
        ("<h1>T</h1><p>a <b>b</b> <i>c</i> <a href='/x' title='t'>l</a></p><ul><li>one</li><li>two<ul><li>n</li></ul></li></ul><ol start='3'><li>x</li><li>y</li></ol>", "# T\n\na **b** _c_ [l](/x \"t\")\n\n- one\n- two\n  - n\n\n3. x\n4. y"),
        ("<table><tr><th>a</th><th>b</th></tr><tr><td>1</td><td>2</td></tr></table>", "| a | b |\n| --- | --- |\n| 1 | 2 |"),
        ("<table><tr><td>a</td><td>b</td></tr><tr><td><p>1</p></td><td>2</td></tr></table>", "| a | b |\n| --- | --- |\n| 1 | 2 |"),
        ("<pre><code class='language-js'>x()\n</code></pre><p>inline <code>a`b</code> <del>gone</del></p><blockquote><p>q</p></blockquote><hr><img src='a.png' alt='A'>", "```js\nx()\n```\n\ninline ``a`b`` ~~gone~~\n\n> q\n\n* * *\n\n![A](a.png)"),
        ("<p>1. not list *star* _u_ [b] #</p><br><p>x<br>y</p>", "1\\. not list \\*star\\* \\_u\\_ \\[b\\] #\n\n  \n\nx  \ny"),
        ];
        for (html, expected) in cases {
            assert_eq!(turndown(&normalize_tables_html(html)), expected, "{html}");
        }
    }
}
