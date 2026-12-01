//! 자유 형식(custom) 도구의 문법 정의 다듬기. 원본 `ai/src/providers/grammar.ts`.

/// 원본 `compactGrammarDefinition`: lark 문법의 `//` 줄 주석과 빈 줄을 걷어 낸다(다른 문법은 그대로).
pub fn compact_grammar_definition(syntax: &str, definition: &str) -> String {
    if syntax != "lark" {
        return definition.to_string();
    }
    let mut lines: Vec<&str> = Vec::new();
    // 원본은 `\r?\n`으로 나눈다.
    for line in definition.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let uncommented = strip_lark_line_comment(line).trim_end();
        if !uncommented.trim().is_empty() {
            lines.push(uncommented);
        }
    }
    lines.join("\n")
}

/// 문자열(`"…"`·`'…'`)과 정규식(`/…/`) 밖의 `//` 뒤를 자른다.
fn strip_lark_line_comment(line: &str) -> &str {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut in_string: Option<char> = None;
    let mut in_regex = false;
    let mut escaped = false;
    for (n, &(at, ch)) in chars.iter().enumerate() {
        let next = chars.get(n + 1).map(|&(_, c)| c);
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(quote) = in_string {
            if ch == quote {
                in_string = None;
            }
            continue;
        }
        if in_regex {
            if ch == '/' {
                in_regex = false;
            }
            continue;
        }
        if ch == '/' && next == Some('/') {
            return &line[..at];
        }
        if ch == '"' || ch == '\'' {
            in_string = Some(ch);
            continue;
        }
        if ch == '/' {
            in_regex = true;
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lark_주석과_빈_줄을_걷는다() {
        let src = "// 머리말\nstart: item+   // 끝 주석\n\nitem: \"//\" /a\\/\\/b/ // 뒤\r\n";
        assert_eq!(compact_grammar_definition("lark", src), "start: item+\nitem: \"//\" /a\\/\\/b/");
    }

    #[test]
    fn lark가_아니면_그대로() {
        assert_eq!(compact_grammar_definition("regex", "a // b\n"), "a // b\n");
    }
}
