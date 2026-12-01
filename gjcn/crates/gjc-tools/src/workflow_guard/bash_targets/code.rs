//! 원본 코드 도구 스캐너(3425~3830줄): `simpleLiteral`·`pythonFStringContainsDynamicExecution`·
//! `skipNoise`·`readArg`·`modeWrites`·`nextCallArg`·`openModeWrites`·`skipCallGap`·`literalWrite`·
//! `readPathConstructor`·`literalPathReceiver`·`pathlibOpenModeWrites`·`scanInterpreterWrites`·
//! `extractCodeToolTargets` — `python`/`eval` 도구의 리터럴 쓰기 대상을 찾는다.

use super::consts::*;
use super::ExtractedTargets;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;

/// `"py"`/`"js"` 언어 표기.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CodeLang {
    Py,
    Js,
}

/// 원본 `simpleLiteral` (3425줄): 양끝 같은 따옴표의 순수 리터럴만 받는다.
fn simple_literal(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let quote = trimmed.chars().next()?;
    if (quote != '\'' && quote != '"') || trimmed.len() < 2 || !trimmed.ends_with(quote) {
        return None;
    }
    let body = &trimmed[quote.len_utf8()..trimmed.len() - quote.len_utf8()];
    if body.contains('\\') || body.contains('\n') || body.contains('$') || body.contains('{') || body.contains(quote) {
        return None;
    }
    Some(body.to_string())
}

/// 원본 `pythonFStringContainsDynamicExecution` (3433줄).
fn python_fstring_contains_dynamic_execution(code: &str, start: usize, end: usize) -> bool {
    let source = &code[start..end];
    static FSTRING_PREFIX_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?:^|[^A-Za-z0-9_])(?:[rR]?[fF]|[fF][rR])$"));
    let is_fstring =
        FSTRING_PREFIX_RE.is_match(code.get(start.saturating_sub(3)..start).unwrap_or(""));
    is_fstring && source.contains('{') && PYTHON_DYNAMIC_EXECUTION_TOKEN_RE.is_match(source)
}

/// 원본 `skipNoise` (3439줄): 문자열·주석·블록 주석을 건너뛴 끝 인덱스.
pub(super) fn skip_noise(code: &str, index: usize, language: CodeLang) -> usize {
    if language == CodeLang::Py
        && (code[index..].starts_with("\"\"\"") || code[index..].starts_with("'''"))
    {
        let quote = &code[index..index + 3];
        let mut cursor = index + 3;
        while cursor < code.len() && !code[cursor..].starts_with(quote) {
            cursor += if char_at(code, cursor) == Some('\\') {
                char_len(code, cursor) + char_len(code, cursor + 1)
            } else {
                char_len(code, cursor)
            };
        }
        return code.len().min(cursor + 3);
    }
    let character = char_at(code, index).unwrap_or('\u{ffff}');
    if character == '\'' || character == '"' {
        let mut cursor = index + 1;
        while cursor < code.len() && char_at(code, cursor) != Some(character) {
            cursor += if char_at(code, cursor) == Some('\\') {
                char_len(code, cursor) + char_len(code, cursor + 1)
            } else {
                char_len(code, cursor)
            };
        }
        return code.len().min(cursor + 1);
    }
    if (language == CodeLang::Py && character == '#')
        || (language == CodeLang::Js && character == '/' && char_at(code, index + 1) == Some('/'))
    {
        let tail = &code[index..];
        let end = if language == CodeLang::Js {
            static JS_LINE_END: LazyLock<Regex> =
                LazyLock::new(|| re(r"[\n\r\u{2028}\u{2029}]"));
            JS_LINE_END.find(tail).map(|m| m.start())
        } else {
            tail.find('\n')
        };
        return match end {
            None => code.len(),
            Some(e) => index + e,
        };
    }
    if language == CodeLang::Js && character == '/' && char_at(code, index + 1) == Some('*') {
        return match code[index + 2..].find("*/") {
            None => code.len(),
            Some(e) => index + 2 + e + 2,
        };
    }
    index
}

/// 원본 `readArg` (3466줄): 호출 인자 하나와 끝 인덱스.
fn read_arg(code: &str, index: usize) -> Option<(String, usize)> {
    let mut cursor = index;
    while char_at(code, cursor).is_some_and(is_space) {
        cursor += char_len(code, cursor);
    }
    if cursor >= code.len() || char_at(code, cursor) == Some(')') {
        return None;
    }
    let start = cursor;
    let mut depth = 0i32;
    while cursor < code.len() {
        let character = char_at(code, cursor).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if character == '(' {
            depth += 1;
        } else if (character == ',' || character == ')') && depth == 0 {
            break;
        } else if character == ')' {
            depth -= 1;
        } else if character == '\'' || character == '"' {
            let quote = character;
            cursor += step;
            while cursor < code.len() && char_at(code, cursor) != Some(quote) {
                cursor += if char_at(code, cursor) == Some('\\') {
                    char_len(code, cursor) + char_len(code, cursor + 1)
                } else {
                    char_len(code, cursor)
                };
            }
        }
        cursor += step;
    }
    let raw = code[start..cursor].trim().to_string();
    if raw.is_empty() {
        None
    } else {
        Some((raw, cursor))
    }
}

/// 원본 `modeWrites` (3489줄): 생략 모드는 `"r"` — 리터럴이 아니면 읽기 전용임을 증명 못 함.
fn mode_writes(raw: Option<&str>) -> Option<bool> {
    let Some(raw) = raw else {
        return Some(false);
    };
    simple_literal(raw).map(|literal| literal.contains('w') || literal.contains('a') || literal.contains('x') || literal.contains('+'))
}

/// 원본 `nextCallArg` (3510줄).
fn next_call_arg(code: &str, end: usize) -> Option<(String, usize)> {
    let mut cursor = end;
    while char_at(code, cursor).is_some_and(is_space) {
        cursor += char_len(code, cursor);
    }
    if char_at(code, cursor) != Some(',') {
        return None;
    }
    read_arg(code, cursor + 1)
}

/// 원본 `openModeWrites` (3517줄).
fn open_mode_writes(code: &str, first: &(String, usize)) -> Option<bool> {
    let mut cursor = first.1;
    let mut positional_index = 1;
    let mut mode: Option<String> = None;
    let mut unknown_mode = false;
    while cursor < code.len() {
        while char_at(code, cursor).is_some_and(is_space) {
            cursor += char_len(code, cursor);
        }
        if char_at(code, cursor) != Some(',') {
            break;
        }
        let Some(argument) = read_arg(code, cursor + 1) else { break };
        let raw = argument.0.trim().to_string();
        if raw.starts_with('*') {
            unknown_mode = true;
        } else {
            static KEYWORD_RE: LazyLock<Regex> =
                LazyLock::new(|| re(r"^([A-Za-z_][A-Za-z0-9_]*)\s*=\s*([\s\S]*)$"));
            let keyword = KEYWORD_RE.captures(&raw);
            if keyword.as_ref().and_then(|k| k.get(1)).is_some_and(|m| m.as_str() == "mode") {
                if mode.is_some() {
                    unknown_mode = true;
                } else {
                    mode = keyword.unwrap().get(2).map(|m| m.as_str().to_string());
                }
            } else if keyword.is_none() && positional_index == 1 {
                if mode.is_some() {
                    unknown_mode = true;
                } else {
                    mode = Some(raw.clone());
                }
            }
        }
        positional_index += 1;
        cursor = argument.1;
    }
    if unknown_mode {
        return None;
    }
    mode_writes(mode.as_deref())
}

/// 원본 `skipCallGap` (3548줄): 속성 앞의 공백·백슬래시-개행(`shutil .copy`).
fn skip_call_gap(code: &str, index: usize) -> usize {
    let mut cursor = index;
    while cursor < code.len() {
        let character = char_at(code, cursor).unwrap_or('\u{ffff}');
        if is_space(character) {
            cursor += char_len(code, cursor);
            continue;
        }
        if character == '\\' && char_at(code, cursor + 1) == Some('\n') {
            cursor += 2;
            continue;
        }
        if character == '\\'
            && char_at(code, cursor + 1) == Some('\r')
            && char_at(code, cursor + 2) == Some('\n')
        {
            cursor += 3;
            continue;
        }
        break;
    }
    cursor
}

/// 원본 `literalWrite` (3569줄).
fn literal_write(targets: &mut ExtractedTargets, raw: Option<&str>, write: Option<bool>) {
    if write == Some(false) {
        return;
    }
    targets.explicit_mutation = true;
    let literal = raw.and_then(simple_literal);
    if write.is_none() || literal.as_deref().unwrap_or("").is_empty() {
        targets.unknown = true;
        return;
    }
    add_path_str(targets, &literal.unwrap());
}

/// 원본 `readPathConstructor` (3581줄): `Path()` 호출의 인자들과 닫는 괄호 뒤 위치.
fn read_path_constructor(code: &str, arg_at: usize) -> Option<(Vec<String>, usize)> {
    let mut cursor = arg_at;
    let mut parts: Vec<String> = Vec::new();
    while cursor < code.len() {
        while char_at(code, cursor).is_some_and(is_space) {
            cursor += char_len(code, cursor);
        }
        if char_at(code, cursor) == Some(')') {
            return Some((parts, cursor + 1));
        }
        let argument = read_arg(code, cursor)?;
        parts.push(argument.0);
        cursor = argument.1;
        while char_at(code, cursor).is_some_and(is_space) {
            cursor += char_len(code, cursor);
        }
        if char_at(code, cursor) == Some(',') {
            cursor += 1;
            continue;
        }
        if char_at(code, cursor) == Some(')') {
            return Some((parts, cursor + 1));
        }
        return None;
    }
    None
}

/// 원본 `literalPathReceiver` (3603줄): pathlib은 마지막 절대 세그먼트를 유지한다.
fn literal_path_receiver(parts: &[String]) -> Option<String> {
    if parts.is_empty() {
        return Some(".".to_string());
    }
    let mut joined = String::new();
    for part in parts {
        let literal = simple_literal(part)?;
        if literal.starts_with('/') {
            // path.isAbsolute — POSIX만 다루므로 선두 `/`면 충분하다.
            joined = literal;
        } else if joined.is_empty() {
            joined = literal;
        } else {
            if !joined.ends_with('/') {
                joined.push('/');
            }
            joined.push_str(&literal);
        }
    }
    Some(if joined.is_empty() { ".".to_string() } else { joined })
}

/// 원본 `pathlibOpenModeWrites` (3616줄): `Path.open()` 기본은 읽기 — 동적 모드는 증명 불가.
fn pathlib_open_mode_writes(code: &str, method_at: usize) -> Option<bool> {
    static CALL_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*\.\s*open\s*\("));
    let call = CALL_RE.find(&code[method_at..])?;
    let mut cursor = method_at + call.end();
    let mut mode: Option<String> = None;
    let mut mode_seen = false;
    let mut unknown_mode = false;
    let mut positional_index = 0;
    while cursor < code.len() {
        while char_at(code, cursor).is_some_and(is_space) {
            cursor += char_len(code, cursor);
        }
        if char_at(code, cursor) == Some(')') {
            break;
        }
        let argument = read_arg(code, cursor)?;
        let raw = argument.0.trim().to_string();
        if raw.starts_with('*') {
            unknown_mode = true;
        } else {
            static KEYWORD_RE: LazyLock<Regex> =
                LazyLock::new(|| re(r"^([A-Za-z_][A-Za-z0-9_]*)\s*=\s*([\s\S]*)$"));
            let keyword = KEYWORD_RE.captures(&raw);
            if keyword.as_ref().and_then(|k| k.get(1)).is_some_and(|m| m.as_str() == "mode") {
                if mode_seen {
                    unknown_mode = true;
                } else {
                    mode = keyword.unwrap().get(2).map(|m| m.as_str().to_string());
                    mode_seen = true;
                }
            } else if keyword.is_none() && positional_index == 0 {
                if mode_seen {
                    unknown_mode = true;
                } else {
                    mode = Some(raw.clone());
                    mode_seen = true;
                }
            }
        }
        positional_index += 1;
        cursor = argument.1;
        while char_at(code, cursor).is_some_and(is_space) {
            cursor += char_len(code, cursor);
        }
        if char_at(code, cursor) == Some(',') {
            cursor += 1;
        } else if char_at(code, cursor) != Some(')') {
            return None;
        }
    }
    if unknown_mode {
        None
    } else {
        mode_writes(mode.as_deref())
    }
}

/// 원본 `scanInterpreterWrites` (3658줄): 문자열·주석 안 호출은 건너뛰고, 비리터럴 쓰기는 fail-closed.
pub(super) fn scan_interpreter_writes(code: &str, language: CodeLang, targets: &mut ExtractedTargets) {
    let mut index = 0;
    let mut recognized_path_method_indexes: HashSet<usize> = HashSet::new();
    while index < code.len() {
        let trivia = skip_noise(code, index, language);
        if trivia != index {
            if language == CodeLang::Py
                && python_fstring_contains_dynamic_execution(code, index, trivia)
            {
                targets.explicit_mutation = true;
                targets.unknown = true;
                return;
            }
            index = trivia;
            continue;
        }
        if INTERPRETER_OUTPUT_METHOD_ASSIGNMENT_RE
            .is_match(&code[index..])
            .unwrap_or(true)
            || INTERPRETER_OUTPUT_STREAM_MUTATION_RE.is_match(&code[index..])
        {
            targets.explicit_mutation = true;
            targets.unknown = true;
            return;
        }
        let previous = if index == 0 { None } else { char_at(code, index - 1) };
        if (index > 0 && previous.is_some_and(is_word))
            || !char_at(code, index).is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            index += char_len(code, index);
            continue;
        }
        static IDENT_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"^[A-Za-z_][A-Za-z0-9_]*"));
        let Some(ident) = IDENT_RE.find(&code[index..]) else {
            index += char_len(code, index);
            continue;
        };
        let name = ident.as_str();
        if language == CodeLang::Py && PYTHON_DYNAMIC_EXECUTION_IDENTIFIER_RE.is_match(name) {
            targets.explicit_mutation = true;
            targets.unknown = true;
            return;
        }
        let mut receiver_dot = index as isize - 1;
        while receiver_dot >= 0
            && char_at(code, receiver_dot as usize).is_some_and(is_space)
        {
            receiver_dot -= 1;
        }
        static WRITE_METHOD_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"^write_[A-Za-z0-9_]+$"));
        let unresolved_path_method = language == CodeLang::Py
            && receiver_dot >= 0
            && char_at(code, receiver_dot as usize) == Some('.')
            && (WRITE_METHOD_RE.is_match(name) || name == "touch" || name == "open");
        if unresolved_path_method && !recognized_path_method_indexes.contains(&index) {
            let call_at = skip_call_gap(code, index + name.len());
            if char_at(code, call_at) == Some('(') {
                let writes = if name == "open" {
                    pathlib_open_mode_writes(code, receiver_dot as usize)
                } else {
                    Some(true)
                };
                if writes != Some(false) {
                    targets.explicit_mutation = true;
                    targets.unknown = true;
                }
                index = (call_at + 1).max(index + name.len());
                continue;
            }
        }
        if (name == "write" || name == "append")
            && previous == Some('.')
        {
            index += name.len();
            continue;
        }
        let mut cursor = skip_call_gap(code, index + name.len());
        let mut dotted = String::new();
        if char_at(code, cursor) == Some('.') {
            let method_at = skip_call_gap(code, cursor + 1);
            static DOT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_]+"));
            let dot = DOT_RE.find(&code[method_at..]);
            dotted = dot.map(|m| m.as_str().to_string()).unwrap_or_default();
            cursor = method_at + dotted.len();
        }
        static PAREN_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*\("));
        let paren = PAREN_RE.find(&code[cursor..]);
        let helper = (name == "write" || name == "append") && dotted.is_empty();
        let open = (name == "open" && language == CodeLang::Py)
            || (name == "openSync" && language == CodeLang::Js);
        let path_ctor = (name == "Path" && dotted.is_empty())
            || (language == CodeLang::Py && name == "pathlib" && dotted == "Path");
        let os_call = language == CodeLang::Py
            && ((name == "os" && PY_OS_MUTATORS.contains(dotted.as_str()))
                || (name == "shutil" && PY_OS_MUTATORS.contains(dotted.as_str())));
        let js_call = language == CodeLang::Js
            && ((JS_FS_MUTATORS.contains(name) && dotted.is_empty())
                || (name == "Bun" && dotted == "write"));
        let Some(paren) = paren else {
            index += name.len();
            continue;
        };
        if !helper && !(open && dotted.is_empty()) && !path_ctor && !os_call && !js_call {
            index += name.len();
            continue;
        }
        let arg_at = cursor + paren.end();
        let first = read_arg(code, arg_at);
        if path_ctor {
            let Some(ctor) = read_path_constructor(code, arg_at) else {
                index += char_len(code, index);
                continue;
            };
            static METHOD_RE: LazyLock<Regex> =
                LazyLock::new(|| re(r"^\s*\.\s*(write_[A-Za-z0-9_]+|open|touch)\s*\("));
            let method = METHOD_RE.captures(&code[ctor.1..]);
            if let Some(method) = &method {
                if ctor.0.len() > 1 {
                    let method_name_start = method.get(0).unwrap().as_str().find(method.get(1).unwrap().as_str()).unwrap_or(0);
                    recognized_path_method_indexes.insert(ctor.1 + method_name_start);
                }
                let writes = if method.get(1).unwrap().as_str() == "open" {
                    pathlib_open_mode_writes(code, ctor.1)
                } else {
                    Some(true)
                };
                if writes != Some(false) {
                    targets.explicit_mutation = true;
                    let receiver = literal_path_receiver(&ctor.0);
                    if writes.is_none() || receiver.as_deref().unwrap_or("").is_empty() {
                        targets.unknown = true;
                    } else {
                        add_path_str(targets, &receiver.unwrap());
                    }
                }
            }
            // 나머지 세그먼트는 인자 워크에 남겨 중첩 변이자를 기록한다.
            index = if ctor.0.len() > 1 {
                index + name.len()
            } else {
                (ctor.1 + method.map(|m| m.get(0).unwrap().end()).unwrap_or(0)).max(index + 1)
            };
            continue;
        }
        let Some(first) = first else {
            literal_write(targets, None, None);
            index = arg_at.max(index + 1);
            continue;
        };
        if open && dotted.is_empty() {
            literal_write(targets, Some(&first.0), open_mode_writes(code, &first));
            index = first.1.max(index + 1);
            continue;
        }
        literal_write(targets, Some(&first.0), Some(true));
        let mut end = first.1;
        if TWO_ARG_MUTATORS.contains(if dotted.is_empty() { name } else { dotted.as_str() }) {
            match next_call_arg(code, first.1) {
                None => literal_write(targets, None, None),
                Some(second) => {
                    literal_write(targets, Some(&second.0), Some(true));
                    end = second.1;
                }
            }
        }
        index = end.max(index + 1);
    }
}

/// 원본 `extractCodeToolTargets` (3790줄): toolName은 "python" | "eval".
pub(super) fn extract_code_tool_targets(tool_name: &str, args: &Value) -> ExtractedTargets {
    let mut targets = ExtractedTargets::default();
    let Some(record) = get_record(args) else {
        targets.unknown = true;
        targets.explicit_mutation = true;
        return targets;
    };
    if tool_name == "python" {
        if record
            .get("action")
            .map(|a| if a.is_string() { safe_str(a).to_string() } else { "execute".to_string() })
            .as_deref()
            .unwrap_or("execute")
            == "clear"
        {
            return targets;
        }
        let code = record.get("code");
        if !code.is_some_and(|c| c.is_string() && !safe_str(c).trim().is_empty()) {
            return targets;
        }
        scan_interpreter_writes(safe_str(code.unwrap()), CodeLang::Py, &mut targets);
        return targets;
    }
    let Some(cells) = record.get("cells").and_then(|c| c.as_array()) else {
        targets.unknown = true;
        targets.explicit_mutation = true;
        return targets;
    };
    for cell in cells {
        let cell_record = get_record(cell);
        let code_value = cell_record.and_then(|r| r.get("code"));
        if !code_value.is_some_and(|c| c.is_string()) {
            targets.unknown = true;
            targets.explicit_mutation = true;
            continue;
        }
        let code = safe_str(code_value.unwrap());
        let language = cell_record.and_then(|r| r.get("language")).map(safe_str);
        if language == Some("py") {
            scan_interpreter_writes(code, CodeLang::Py, &mut targets);
        } else if language == Some("js") {
            scan_interpreter_writes(code, CodeLang::Js, &mut targets);
            if super::sed_awk::interpreter_code_contains_write_api(code, "js", None) {
                targets.unknown = true;
                targets.explicit_mutation = true;
            }
        } else {
            targets.unknown = true;
            targets.explicit_mutation = true;
        }
    }
    targets
}
