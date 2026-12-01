//! HTML 조각 파서(느슨한 토큰 분석) — `read_html_md.rs`의 turndown 이식판이 쓰는 DOM을 만든다.
//! 원본은 turndown이 domino(HTML5 파서)로 파싱한다. 여기서는 HTML5 트리 구성 전체를 흉내 내지 않고 void 요소·원문 요소(script/style)·
//! `p`·`li`·`dt`/`dd`·`tr`·`td`/`th`·`thead`/`tbody` 암묵 종료만 처리한다(원본과 다른 점).

/// 노드 종류.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Kind {
    Text(String),
    /// 대문자 태그 이름(`nodeName`)과 속성.
    Element { name: String, attrs: Vec<(String, String)> },
}

#[derive(Debug, Clone)]
pub(super) struct Node {
    pub kind: Kind,
    pub parent: Option<usize>,
    pub children: Vec<usize>,
}

/// 노드 배열(0번이 루트 요소).
pub(super) struct Dom {
    pub nodes: Vec<Node>,
}

const VOID: [&str; 16] = ["AREA", "BASE", "BR", "COL", "COMMAND", "EMBED", "HR", "IMG", "INPUT", "KEYGEN", "LINK", "META", "PARAM", "SOURCE", "TRACK", "WBR"];
const RAW_TEXT: [&str; 2] = ["SCRIPT", "STYLE"];
const BLOCK_CLOSES_P: [&str; 34] = [
    "ADDRESS", "ARTICLE", "ASIDE", "BLOCKQUOTE", "DIV", "DL", "FIELDSET", "FIGCAPTION", "FIGURE", "FOOTER", "FORM", "H1", "H2", "H3", "H4", "H5", "H6", "HEADER", "HR", "MAIN", "MENU", "NAV", "OL", "P",
    "PRE", "SECTION", "TABLE", "UL", "LI", "DD", "DT", "TR", "TD", "TH",
];

pub(super) fn is_void(name: &str) -> bool {
    VOID.contains(&name)
}

/// HTML 엔터티를 푼다(자주 쓰는 이름과 숫자 참조).
pub(super) fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let Some(semi) = rest[..rest.len().min(12)].find(';') else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let name = &rest[1..semi];
        let decoded = if let Some(num) = name.strip_prefix('#') {
            let code = if let Some(h) = num.strip_prefix(['x', 'X']) { u32::from_str_radix(h, 16).ok() } else { num.parse::<u32>().ok() };
            code.and_then(char::from_u32)
        } else {
            match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                "copy" => Some('©'),
                "reg" => Some('®'),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "hellip" => Some('…'),
                "laquo" => Some('«'),
                "raquo" => Some('»'),
                "ldquo" => Some('“'),
                "rdquo" => Some('”'),
                "lsquo" => Some('‘'),
                "rsquo" => Some('’'),
                "bull" => Some('•'),
                "middot" => Some('·'),
                "trade" => Some('™'),
                "euro" => Some('€'),
                "times" => Some('×'),
                _ => None,
            }
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn parse_attrs(s: &str) -> Vec<(String, String)> {
    let b = s.as_bytes();
    let mut attrs = Vec::new();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' {
            i += 1;
        }
        if start == i {
            break;
        }
        let name = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                i += 1;
                let vs = i;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                value = decode_entities(&s[vs..i]);
                i = (i + 1).min(b.len());
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = decode_entities(&s[vs..i]);
            }
        }
        if !attrs.iter().any(|(n, _)| *n == name) {
            attrs.push((name, value));
        }
    }
    attrs
}

impl Dom {
    /// `<x-turndown>` 루트 아래에 `html`을 파싱한다.
    pub fn parse(html: &str) -> Dom {
        let mut dom = Dom { nodes: vec![Node { kind: Kind::Element { name: "X-TURNDOWN".into(), attrs: Vec::new() }, parent: None, children: Vec::new() }] };
        let mut stack: Vec<usize> = vec![0];
        let mut i = 0;
        let b = html.as_bytes();
        let mut text_start = 0;
        while i < b.len() {
            if b[i] != b'<' {
                i += 1;
                continue;
            }
            let rest = &html[i..];
            if rest.starts_with("<!--") {
                dom.push_text(&mut stack, &html[text_start..i]);
                let end = rest.find("-->").map_or(html.len(), |e| i + e + 3);
                i = end;
                text_start = i;
                continue;
            }
            let next = rest.as_bytes().get(1).copied().unwrap_or(0);
            if next == b'!' || next == b'?' {
                dom.push_text(&mut stack, &html[text_start..i]);
                let end = rest.find('>').map_or(html.len(), |e| i + e + 1);
                i = end;
                text_start = i;
                continue;
            }
            let closing = next == b'/';
            if !(closing && rest.as_bytes().get(2).is_some_and(u8::is_ascii_alphabetic)) && !(!closing && next.is_ascii_alphabetic()) {
                i += 1;
                continue;
            }
            let Some(gt) = find_tag_end(rest) else {
                i += 1;
                continue;
            };
            dom.push_text(&mut stack, &html[text_start..i]);
            let inner = &rest[if closing { 2 } else { 1 }..gt];
            let name_end = inner.find(|c: char| c.is_ascii_whitespace() || c == '/').unwrap_or(inner.len());
            let name = inner[..name_end].to_ascii_uppercase();
            let attr_src = &inner[name_end..];
            i += gt + 1;
            text_start = i;
            if closing {
                if let Some(pos) = stack.iter().rposition(|&n| matches!(&dom.nodes[n].kind, Kind::Element { name: nn, .. } if *nn == name)) && pos > 0 {
                    stack.truncate(pos);
                }
                continue;
            }
            dom.implied_close(&mut stack, &name);
            let id = dom.push_element(&mut stack, &name, parse_attrs(attr_src));
            if is_void(&name) {
                stack.pop();
            } else if RAW_TEXT.contains(&name.as_str()) {
                let close = format!("</{}", name.to_ascii_lowercase());
                let lower = html[i..].to_ascii_lowercase();
                let end = lower.find(&close).map_or(html.len(), |e| i + e);
                let raw = &html[i..end];
                if !raw.is_empty() {
                    let t = dom.nodes.len();
                    dom.nodes.push(Node { kind: Kind::Text(raw.to_string()), parent: Some(id), children: Vec::new() });
                    dom.nodes[id].children.push(t);
                }
                stack.pop();
                i = html[end..].find('>').map_or(html.len(), |e| end + e + 1);
                text_start = i;
            }
        }
        dom.push_text(&mut stack, &html[text_start..]);
        dom
    }

    fn push_text(&mut self, stack: &mut [usize], raw: &str) {
        if raw.is_empty() {
            return;
        }
        let parent = *stack.last().unwrap_or(&0);
        let text = decode_entities(raw);
        let id = self.nodes.len();
        self.nodes.push(Node { kind: Kind::Text(text), parent: Some(parent), children: Vec::new() });
        self.nodes[parent].children.push(id);
    }

    fn push_element(&mut self, stack: &mut Vec<usize>, name: &str, attrs: Vec<(String, String)>) -> usize {
        let parent = *stack.last().unwrap_or(&0);
        let id = self.nodes.len();
        self.nodes.push(Node { kind: Kind::Element { name: name.to_string(), attrs }, parent: Some(parent), children: Vec::new() });
        self.nodes[parent].children.push(id);
        stack.push(id);
        id
    }

    fn name_of(&self, id: usize) -> &str {
        match &self.nodes[id].kind {
            Kind::Element { name, .. } => name,
            Kind::Text(_) => "",
        }
    }

    /// 새 태그가 열리기 전에 암묵적으로 닫히는 요소를 닫는다.
    fn implied_close(&self, stack: &mut Vec<usize>, name: &str) {
        let top = |s: &Vec<usize>| s.last().map_or("", |&n| self.name_of(n));
        match name {
            "LI" => {
                if let Some(p) = stack.iter().rposition(|&n| self.name_of(n) == "LI")
                    && !stack[p..].iter().any(|&n| matches!(self.name_of(n), "UL" | "OL"))
                {
                    stack.truncate(p);
                }
            }
            "DT" | "DD" => {
                if let Some(p) = stack.iter().rposition(|&n| matches!(self.name_of(n), "DT" | "DD")) {
                    stack.truncate(p);
                }
            }
            "TD" | "TH" => {
                if let Some(p) = stack.iter().rposition(|&n| matches!(self.name_of(n), "TD" | "TH")).filter(|p| !stack[*p..].iter().any(|&n| self.name_of(n) == "TABLE")) {
                    stack.truncate(p);
                }
            }
            "TR" => {
                if let Some(p) = stack.iter().rposition(|&n| self.name_of(n) == "TR").filter(|p| !stack[*p..].iter().any(|&n| self.name_of(n) == "TABLE")) {
                    stack.truncate(p);
                }
            }
            "THEAD" | "TBODY" | "TFOOT" => {
                if let Some(p) = stack.iter().rposition(|&n| matches!(self.name_of(n), "THEAD" | "TBODY" | "TFOOT")).filter(|p| !stack[*p..].iter().any(|&n| self.name_of(n) == "TABLE")) {
                    stack.truncate(p);
                }
            }
            _ => {}
        }
        if BLOCK_CLOSES_P.contains(&name)
            && top(stack) == "P"
            && let Some(p) = stack.iter().rposition(|&n| self.name_of(n) == "P")
        {
            stack.truncate(p);
        }
    }

    pub fn name(&self, id: usize) -> &str {
        self.name_of(id)
    }

    pub fn attr(&self, id: usize, key: &str) -> Option<&str> {
        match &self.nodes[id].kind {
            Kind::Element { attrs, .. } => attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()),
            Kind::Text(_) => None,
        }
    }

    pub fn next_sibling(&self, id: usize) -> Option<usize> {
        let p = self.nodes[id].parent?;
        let siblings = &self.nodes[p].children;
        let pos = siblings.iter().position(|&c| c == id)?;
        siblings.get(pos + 1).copied()
    }

    pub fn prev_sibling(&self, id: usize) -> Option<usize> {
        let p = self.nodes[id].parent?;
        let siblings = &self.nodes[p].children;
        let pos = siblings.iter().position(|&c| c == id)?;
        pos.checked_sub(1).map(|q| siblings[q])
    }

    pub fn first_child(&self, id: usize) -> Option<usize> {
        self.nodes[id].children.first().copied()
    }

    /// 원본 `textContent`.
    pub fn text_content(&self, id: usize) -> String {
        match &self.nodes[id].kind {
            Kind::Text(t) => t.clone(),
            Kind::Element { .. } => self.nodes[id].children.iter().map(|&c| self.text_content(c)).collect(),
        }
    }

    pub fn is_element(&self, id: usize) -> bool {
        matches!(self.nodes[id].kind, Kind::Element { .. })
    }

    /// 후손 가운데 `names` 요소가 있는가(원본 `getElementsByTagName(..).length`).
    pub fn has_descendant(&self, id: usize, names: &[&str]) -> bool {
        self.nodes[id].children.iter().any(|&c| self.is_element(c) && (names.contains(&self.name_of(c)) || self.has_descendant(c, names)))
    }

    /// 원본 `outerHTML`.
    pub fn outer_html(&self, id: usize) -> String {
        match &self.nodes[id].kind {
            Kind::Text(t) => {
                let parent_raw = self.nodes[id].parent.is_some_and(|p| RAW_TEXT.contains(&self.name_of(p)));
                if parent_raw { t.clone() } else { t.replace('&', "&amp;").replace('\u{a0}', "&nbsp;").replace('<', "&lt;").replace('>', "&gt;") }
            }
            Kind::Element { name, attrs } => {
                let lower = name.to_ascii_lowercase();
                let attr_text: String = attrs.iter().map(|(k, v)| format!(" {k}=\"{}\"", v.replace('&', "&amp;").replace('\u{a0}', "&nbsp;").replace('"', "&quot;"))).collect();
                if is_void(name) {
                    return format!("<{lower}{attr_text}>");
                }
                let inner: String = self.nodes[id].children.iter().map(|&c| self.outer_html(c)).collect();
                format!("<{lower}{attr_text}>{inner}</{lower}>")
            }
        }
    }
}

/// 태그 끝 `>`의 위치(따옴표 안은 건너뛴다).
fn find_tag_end(s: &str) -> Option<usize> {
    let mut quote: Option<u8> = None;
    for (i, &c) in s.as_bytes().iter().enumerate().skip(1) {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'"' | b'\'' if s.as_bytes()[i - 1] == b'=' => quote = Some(c),
                b'>' => return Some(i),
                _ => {}
            },
        }
    }
    None
}
