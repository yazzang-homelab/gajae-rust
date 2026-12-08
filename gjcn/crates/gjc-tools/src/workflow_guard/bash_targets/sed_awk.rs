
//! 원본 sed·awk·인터프리터 one-liner 분석부:
//! `sedCommandPosition`(1634)·`sedWriteName`(1639)·`sedAddressEnd`(1649)·`sedAddressWithModifiersEnd`(1673)·
//! `sedRegexAddressWritePath`(1682)·`sedScriptRunsShellCommand`(1713)·`sedScriptWritePath`(1720)·
//! `pythonFStringExecutableCode`(1832)·`pythonSystemCallArguments`(1879)·`pythonSystemCommand`(1978)·
//! `collectPythonSystemWrites`(2009)·`cleanInterpreterCodeWord`(2037)·`collectInterpreterOneLinerWrites`(2133)·
//! `interpreterCodeOptions`(2247)·`containsOpaqueInterpreterSource`(2257)·`interpreterCodeContainsWriteApi`(2267)·
//! `isReadOnlyPerlOpen`(2387)·`skipJavaScriptTrivia`(2453)·`javaScriptExposesConstructor`(2462)·
//! `javaScriptLoadsOpaqueModule`(2499)·`skipJavaScriptRegex`(2517)·`readJavaScriptTemplate`(2577)·
//! `skipOtherInterpreterNoise`(2628)·`collectSedScriptWrites`(2647)·`sedScriptOperands`(2667)·
//! `awkRegexCanStart`(2758)·`awkRegexEnd`(2769)·`tokenizeAwkProgram`(2791)·`awkPrograms`(2947)·
//! `analyzeAwkProgram`(3072)·`collectAwkProgramWrites`(3201).
use super::code::{skip_noise, CodeLang};
use super::consts::*;
use super::shell::{
    has_unquoted_glob_characters, interpreter_statement_end, is_device_sink_path,
    shell_syntax_position, shell_word_has_expansion,
};
use super::ExtractedTargets;
use std::sync::LazyLock;

// ---------- sed ----------

/// 원본 `sedCommandPosition` (1634줄): 인덱스가 패턴이 아닌 sed 명령 글자 위치인지.
fn sed_command_position(script: &str, index: usize) -> bool {
    if index == 0 {
        return true;
    }
    let Some(prev) = char_at(script, index - 1) else { return false };
    is_space(prev) || matches!(prev, ';' | '{' | '}' | '$' | ',') || prev.is_ascii_digit()
}

/// 원본 `sedWriteName` (1639줄).
fn sed_write_name(script: &str, index: usize) -> (Option<String>, usize) {
    let bytes = script.as_bytes();
    let mut cursor = index;
    while cursor < script.len() && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    let start = cursor;
    while cursor < script.len() && !matches!(bytes[cursor], b';' | b'\n' | b'}') {
        cursor += 1;
    }
    (
        if cursor > start { Some(script[start..cursor].to_string()) } else { None },
        cursor,
    )
}

/// 원본 `sedAddressEnd` (1649줄).
fn sed_address_end(script: &str, start: usize) -> Option<usize> {
    let first = char_at(script, start)?;
    if first == '/' {
        let mut cursor = start + 1;
        while cursor < script.len() {
            match char_at(script, cursor)? {
                '\\' => {
                    cursor += char_len(script, cursor) + char_len(script, cursor + 1);
                    continue;
                }
                '/' => return Some(cursor + 1),
                _ => cursor += char_len(script, cursor),
            }
        }
        return None;
    }
    if first == '$' {
        return Some(start + 1);
    }
    if !first.is_ascii_digit() {
        return None;
    }
    let mut cursor = start + 1;
    while char_at(script, cursor).is_some_and(|c| c.is_ascii_digit()) {
        cursor += 1;
    }
    if char_at(script, cursor) == Some('~') {
        cursor += 1;
        while char_at(script, cursor).is_some_and(|c| c.is_ascii_digit()) {
            cursor += 1;
        }
    }
    Some(cursor)
}

/// 원본 `sedAddressWithModifiersEnd` (1673줄).
fn sed_address_with_modifiers_end(script: &str, start: usize) -> Option<usize> {
    let mut cursor = sed_address_end(script, start)?;
    if char_at(script, start) == Some('/') {
        while matches!(char_at(script, cursor), Some('I') | Some('M')) {
            cursor += 1;
        }
    }
    Some(cursor)
}

/// 원본 `sedRegexAddressWritePath` (1682줄).
fn sed_regex_address_write_path(script: &str, start: usize) -> Option<(Option<String>, usize)> {
    let mut cursor = sed_address_with_modifiers_end(script, start)?;
    while matches!(char_at(script, cursor), Some(' ') | Some('\t')) {
        cursor += 1;
    }
    if char_at(script, cursor) == Some(',') {
        cursor += 1;
        while matches!(char_at(script, cursor), Some(' ') | Some('\t')) {
            cursor += 1;
        }
        cursor = sed_address_with_modifiers_end(script, cursor)?;
        while matches!(char_at(script, cursor), Some(' ') | Some('\t')) {
            cursor += 1;
        }
    }
    if char_at(script, cursor) == Some('!') {
        cursor += 1;
    }
    while matches!(char_at(script, cursor), Some(' ') | Some('\t')) {
        cursor += 1;
    }
    let c = char_at(script, cursor);
    let next_after = char_at(script, cursor + 1).unwrap_or('\n');
    if !matches!(c, Some('w') | Some('W')) || !matches!(next_after, ' ' | '\t' | ';' | '\n' | '}') {
        return None;
    }
    Some(sed_write_name(script, cursor + 1))
}

/// 원본 `sedScriptRunsShellCommand` (1713줄): GNU sed의 `e` 명령/`s///e`는 셸을 실행한다.
fn sed_script_runs_shell_command(script: &str) -> bool {
    static E_COMMAND_RE: LazyLock<FRegex> = LazyLock::new(|| {
        fre(r"(?:^|[;{}\n])\s*(?:(?:[0-9$]+(?:,[0-9$]+)?|\/(?:\\[\s\S]|[^\\/\n])*\/)\s*!?\s*)?e(?=[\s;}\n]|$)")
    });
    static S_E_FLAG_RE: LazyLock<FRegex> = LazyLock::new(|| {
        fre(&format!(
            r"{}s(\W)(?:\\.|(?!\1)[^\n])*?\1(?:\\.|(?!\1)[^\n])*?\1[gpiImM0-9]*e(?![A-Za-z])",
            JS_B
        ))
    });
    E_COMMAND_RE.is_match(script).unwrap_or(true) || S_E_FLAG_RE.is_match(script).unwrap_or(true)
}

/// 원본 `sedScriptWritePath` (1720줄): `Some(값)`=리터럴 쓰기 대상, `Some(None)`=대상 불명 쓰기, `None`=쓰기 아님.
fn sed_script_write_path(script: &str) -> Option<Option<String>> {
    if sed_script_runs_shell_command(script) {
        return Some(None);
    }
    let mut index = 0;
    let mut found_write = false;
    let mut found_path: Option<String> = None;
    while index < script.len() {
        let character = char_at(script, index).unwrap_or('\u{ffff}');
        if matches!(character, ' ' | '\t' | '\n' | ';' | '{' | '}') {
            index += 1;
            continue;
        }
        if character == '/' && sed_command_position(script, index)
            && let Some(written) = sed_regex_address_write_path(script, index) {
                if found_write {
                    return Some(None);
                }
                found_write = true;
                found_path = written.0;
                index = written.1.max(index + 1);
                continue;
            }
        if matches!(character, 'w' | 'W') && sed_command_position(script, index) {
            let next = char_at(script, index + 1);
            if next.is_none() || matches!(next, Some(' ' | '\t' | ';' | '\n' | '}')) {
                let taken = sed_write_name(script, index + 1);
                if found_write {
                    return Some(None);
                }
                found_write = true;
                found_path = taken.0;
                index = taken.1.max(index + 1);
                continue;
            }
        }
        if character == 's' && index + 1 < script.len() {
            let delimiter = char_at(script, index + 1);
            if let Some(delim) = delimiter
                && !is_space(delim) && delim != '\\' {
                    index += 1 + delim.len_utf8();
                    let mut fields = 1;
                    while index < script.len() && fields < 3 {
                        let c = char_at(script, index).unwrap_or('\u{ffff}');
                        if c == '\\' {
                            index += char_len(script, index) + char_len(script, index + char_len(script, index));
                            continue;
                        }
                        if c == delim {
                            fields += 1;
                        }
                        index += char_len(script, index);
                    }
                    while index < script.len()
                        && !matches!(char_at(script, index), Some(';' | '\n' | '}'))
                    {
                        let c = char_at(script, index).unwrap_or('\u{ffff}');
                        if matches!(c, 'w' | 'W')
                            && matches!(char_at(script, index + 1), Some(' ' | '\t'))
                        {
                            let taken = sed_write_name(script, index + 1);
                            if found_write {
                                return Some(None);
                            }
                            found_write = true;
                            found_path = taken.0;
                            index = taken.1.max(index + 1);
                            break;
                        }
                        index += char_len(script, index);
                    }
                    continue;
                }
        }
        index += char_len(script, index);
    }
    if found_write {
        Some(found_path)
    } else {
        None
    }
}

// ---------- Python os.system 분석 ----------

struct FStringCode {
    code: String,
    end: usize,
}

/// 원본 `pythonFStringExecutableCode` (1832줄).
fn python_fstring_executable_code(source: &str, start: usize) -> FStringCode {
    let quote_length =
        if source[start..].starts_with("\"\"\"") || source[start..].starts_with("'''") { 3 } else { 1 };
    let quote = &source[start..start + quote_length];
    let quote_char = source.as_bytes()[start] as char;
    let mut fields: Vec<(usize, bool)> = Vec::new(); // (brackets, format)
    let mut code = String::new();
    let mut index = start + quote_length;
    while index < source.len() {
        let character = char_at(source, index).unwrap_or('\u{ffff}');
        let field = fields.last().copied();
        if field.is_none() && source[index..].starts_with(quote) {
            return FStringCode { code, end: index + quote_length };
        }
        if field.is_none() || field.unwrap().1 {
            // 원본 두 갈래(따옴표·역슬래시 이스케이프, `{{`·`}}` 겹 괄호)는 모두 한 글자를 더 건너뛴다.
            if field.is_none()
                && ((character == '\\'
                    && (char_at(source, index + 1) == Some(quote_char)
                        || char_at(source, index + 1) == Some('\\')))
                    || source[index..].starts_with("{{")
                    || source[index..].starts_with("}}"))
            {
                index += 1;
            } else if character == '{' {
                fields.push((0, false));
                code.push(';');
            } else if field.is_some() && character == '}' {
                fields.pop();
                code.push(';');
            }
            index += char_len(source, index);
            continue;
        }
        static FSTRING_PREFIX_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"(?:^|[^A-Za-z0-9_])(?:[rR]?[fF]|[fF][rR])$"));
        let is_fstring = matches!(character, '\'' | '"')
            && FSTRING_PREFIX_RE
                .is_match(source.get(index.saturating_sub(3)..index).unwrap_or(""));
        let nested = if is_fstring {
            Some(python_fstring_executable_code(source, index))
        } else {
            None
        };
        let end = nested
            .as_ref()
            .map(|n| n.end)
            .unwrap_or_else(|| skip_noise(source, index, CodeLang::Py));
        if end != index {
            if let Some(n) = nested {
                code.push(';');
                code.push_str(&n.code);
                code.push(';');
            } else {
                code.push(' ');
            }
            index = end;
            continue;
        }
        let Some((brackets, format)) = fields.last().copied() else {
            index += char_len(source, index);
            continue;
        };
        if character == '}' && brackets == 0 {
            fields.pop();
            code.push(';');
        } else if character == ':' && brackets == 0 {
            if let Some(last) = fields.last_mut() {
                last.1 = true;
            }
            let _ = format;
        } else {
            if matches!(character, '(' | '[' | '{')
                && let Some(last) = fields.last_mut() {
                    last.0 += 1;
                }
            if matches!(character, ')' | ']' | '}')
                && let Some(last) = fields.last_mut() {
                    last.0 = last.0.saturating_sub(1);
                }
            code.push(character);
        }
        index += char_len(source, index);
    }
    FStringCode { code, end: source.len() }
}

/// 원본 `pythonSystemCallArguments` (1879줄).
fn python_system_call_arguments(script: &str) -> (Vec<usize>, bool) {
    let mut starts: Vec<usize> = Vec::new();
    let mut quote: Option<char> = None;
    let mut triple_quote = false;
    let mut in_comment = false;
    let mut unclassifiable = false;

    static OS_SYSTEM_BODY_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?-u:\b)os\s*\.\s*system\s*\("));

    let mut index = 0;
    while index < script.len() {
        let character = char_at(script, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if in_comment {
            if character == '\n' {
                in_comment = false;
            }
            index += step;
            continue;
        }
        if let Some(q) = quote {
            if character == '\\' {
                index += step;
                index += char_len(script, index);
                continue;
            }
            let triple = q.to_string().repeat(3);
            if triple_quote && script[index..].starts_with(&triple) {
                quote = None;
                triple_quote = false;
                index += 3;
                continue;
            }
            if !triple_quote && character == q {
                quote = None;
            }
            index += step;
            continue;
        }
        if character == '#' {
            in_comment = true;
            index += step;
            continue;
        }
        if character == '\'' || character == '"' {
            static FSTRING_PREFIX_RE: LazyLock<Regex> =
                LazyLock::new(|| re(r"(?:^|[^A-Za-z0-9_])(?:[rR]?[fF]|[fF][rR])$"));
            let is_fstring = FSTRING_PREFIX_RE.is_match(&script[..index]);
            triple_quote = script[index..].starts_with(&character.to_string().repeat(3));
            quote = Some(character);
            if triple_quote {
                let triple = character.to_string().repeat(3);
                let close = script[index + 3..].find(&triple).map(|p| index + 3 + p);
                let body = match close {
                    None => &script[index + 3..],
                    Some(c) => &script[index + 3..c],
                };
                if is_fstring && OS_SYSTEM_BODY_RE.is_match(body) {
                    unclassifiable = true;
                }
                index += 2;
            } else if is_fstring {
                let mut close = index + 1;
                while close < script.len() {
                    let c = char_at(script, close).unwrap_or('\u{ffff}');
                    if c == '\\' {
                        close += char_len(script, close) + char_len(script, close + 1);
                        continue;
                    }
                    if c == character {
                        break;
                    }
                    close += char_len(script, close);
                }
                if OS_SYSTEM_BODY_RE.is_match(&script[index + 1..close]) {
                    unclassifiable = true;
                }
            }
            index += step;
            continue;
        }
        static CALL_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"^(?-u:\b)os\s*\.\s*system\s*\("));
        if let Some(call) = CALL_RE.find(&script[index..]) {
            starts.push(index + call.end());
            index += call.end();
            continue;
        }
        index += step;
    }

    // `os.system`이 다른 이름으로 불릴 수 있는 형태들은 분류 불가.
    static DOT_SYSTEM_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\.\s*system\s*\("));
    static OS_SYSTEM_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?-u:\b)os\s*\.\s*system\s*\("));
    static ALIAS_ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?-u:\b)[A-Za-z_][A-Za-z0-9_]*\s*=\s*(?:os\s*\.\s*(?:system|popen)|subprocess\s*\.\s*[A-Za-z0-9_]+)(?-u:\b)")
    });
    let system_calls = DOT_SYSTEM_RE.find_iter(script).count();
    let os_system_calls = OS_SYSTEM_RE.find_iter(script).count();
    if system_calls > os_system_calls {
        unclassifiable = true;
    }
    if ALIAS_ASSIGN_RE.is_match(script) {
        unclassifiable = true;
    }
    // 인터프리터 렉서를 재사용해 죽은 import/호출 텍스트가 live 별칭을 가리지 않게 한다.
    let mut code = String::new();
    let mut interpolated_code = String::new();
    let mut index = 0;
    while index < script.len() {
        let c = char_at(script, index).unwrap_or('\u{ffff}');
        static FSTRING_PREFIX_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"(?:^|[^A-Za-z0-9_])(?:[rR]?[fF]|[fF][rR])$"));
        let is_fstring = matches!(c, '\'' | '"')
            && FSTRING_PREFIX_RE
                .is_match(script.get(index.saturating_sub(3)..index).unwrap_or(""));
        let fstring = if is_fstring {
            Some(python_fstring_executable_code(script, index))
        } else {
            None
        };
        let end = fstring
            .as_ref()
            .map(|f| f.end)
            .unwrap_or_else(|| skip_noise(script, index, CodeLang::Py));
        if end != index {
            let source = &script[index..end];
            if let Some(f) = fstring {
                interpolated_code.push(';');
                interpolated_code.push_str(&f.code);
                interpolated_code.push(';');
            }
            code.extend(source.chars().map(|ch| if ch == '\n' { '\n' } else { ' ' }));
            index = end;
        } else {
            code.push(c);
            index += char_len(script, index);
        }
    }
    static LINE_CONT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"\\\r?\n"));
    let code = LINE_CONT_RE.replace_all(&code, " ").into_owned();
    let callable_code =
        LINE_CONT_RE.replace_all(&format!("{}\n{}", code, interpolated_code), " ").into_owned();
    static FROM_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?-u:\b)from\s+os\s+import\s+(?:\(([^)]*)\)|([^;\n]+))")
    });
    static IMPORT_NAME_RE: LazyLock<FRegex> = LazyLock::new(|| {
        fre(r"(?:^|,)\s*(?:system(?:\s+as\s+([A-Za-z_][A-Za-z0-9_]*))?|\*)\s*(?=,|$)")
    });
    for imported in FROM_IMPORT_RE.captures_iter(&code) {
        let names = imported
            .get(1)
            .or_else(|| imported.get(2))
            .map(|m| m.as_str())
            .unwrap_or("");
        for name in IMPORT_NAME_RE.captures_iter(names) {
            let name = name.expect("import 이름 캡처");
            let imported_name = name.get(1).map(|m| m.as_str()).unwrap_or("system");
            let call_re = re(&format!(r"(?-u:\b){}\s*\(", imported_name));
            if call_re.is_match(&callable_code) {
                unclassifiable = true;
            }
        }
    }
    (starts, unclassifiable)
}

/// 원본 `pythonSystemCommand` (1978줄).
fn python_system_command(script: &str, start: usize) -> Option<String> {
    let mut index = start;
    while char_at(script, index).is_some_and(is_space) {
        index += char_len(script, index);
    }
    let quote = char_at(script, index)?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let triple_quote = script[index..].starts_with(&quote.to_string().repeat(3));
    index += if triple_quote { 3 } else { 1 };
    let mut value = String::new();
    let mut has_escape = false;
    while index < script.len() {
        let c = char_at(script, index).unwrap_or('\u{ffff}');
        let step = c.len_utf8();
        if c == '\\' {
            has_escape = true;
            index += step + char_len(script, index + step);
            continue;
        }
        if triple_quote && script[index..].starts_with(&quote.to_string().repeat(3)) {
            index += 3;
            while char_at(script, index).is_some_and(is_space) {
                index += char_len(script, index);
            }
            return if !has_escape && char_at(script, index) == Some(')') {
                Some(value)
            } else {
                None
            };
        }
        if !triple_quote && c == quote {
            index += 1;
            while char_at(script, index).is_some_and(is_space) {
                index += char_len(script, index);
            }
            return if !has_escape && char_at(script, index) == Some(')') {
                Some(value)
            } else {
                None
            };
        }
        value.push(c);
        index += step;
    }
    None
}

/// 원본 `collectPythonSystemWrites` (2009줄).
fn collect_python_system_writes(
    script: &str,
    targets: &mut ExtractedTargets,
    depth: usize,
    perl_startup_configured: bool,
) {
    let (starts, unclassifiable) = python_system_call_arguments(script);
    if unclassifiable {
        targets.explicit_mutation = true;
        targets.unknown = true;
    }
    for start in starts {
        let Some(payload) = python_system_command(script, start) else {
            targets.explicit_mutation = true;
            targets.unknown = true;
            continue;
        };
        if depth >= 2 {
            targets.explicit_mutation = true;
            targets.unknown = true;
            continue;
        }
        let nested = super::extract::extract_bash_targets_inner(&payload, false, depth + 1, perl_startup_configured);
        for nested_path in &nested.paths {
            add_path_str(targets, nested_path);
        }
        if nested.unknown {
            targets.explicit_mutation = true;
            targets.unknown = true;
        }
        if nested.explicit_mutation {
            targets.explicit_mutation = true;
        }
    }
}

/// 원본 `cleanInterpreterCodeWord` (2037줄): `$'…'` ANSI-C 디코딩 포함.
fn clean_interpreter_code_word(word: &str) -> Option<String> {
    if !word.starts_with("$'") {
        static SINGLE_Q_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^'[^']*'$"));
        static DOUBLE_Q_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r#"^"(?:\\.|[^"\\])*"$"#));
        let fully_quoted =
            (SINGLE_Q_RE.is_match(word) || DOUBLE_Q_RE.is_match(word)) && word.len() >= 2;
        if word.contains("$'") && !fully_quoted {
            return None;
        }
        return Some(clean_shell_word(word));
    }
    if word.len() < 3 || !word.ends_with('\'') {
        return None;
    }

    let mut decoded = String::new();
    let mut index = 2;
    while index < word.len() - 1 {
        let byte = word.as_bytes()[index];
        if byte != b'\\' {
            if byte == b'\'' {
                return None;
            }
            if let Some(c) = char_at(word, index) {
                decoded.push(c);
            }
            index += 1;
            continue;
        }
        index += 1;
        let &escape_code = word.as_bytes().get(index)?;
        match escape_code {
            b'a' => decoded.push('\x07'),
            b'b' => decoded.push('\x08'),
            b'e' | b'E' => decoded.push('\x1b'),
            b'f' => decoded.push('\x0c'),
            b'n' => decoded.push('\n'),
            b'r' => decoded.push('\r'),
            b't' => decoded.push('\t'),
            b'v' => decoded.push('\x0b'),
            b'\\' | b'\'' | b'"' | b'?' => decoded.push(escape_code as char),
            b'c' => {
                index += 1;
                let &control = word.as_bytes().get(index)?;
                if control > 0x7f {
                    return None;
                }
                let code = if control == b'?' {
                    0x7f
                } else {
                    (control as char).to_ascii_uppercase() as u32 & 0x1f
                };
                if code == 0 {
                    return None;
                }
                decoded.push(char::from_u32(code)?);
            }
            b'x' => {
                let mut digits = String::new();
                while digits.len() < 2
                    && word.as_bytes().get(index + 1).is_some_and(|b| b.is_ascii_hexdigit())
                {
                    index += 1;
                    digits.push(word.as_bytes()[index] as char);
                }
                if digits.is_empty() {
                    return None;
                }
                let code = u32::from_str_radix(&digits, 16).ok()?;
                if code == 0 {
                    return None;
                }
                decoded.push(char::from_u32(code)?);
            }
            b'u' | b'U' => {
                let width = if escape_code == b'u' { 4 } else { 8 };
                let digits = word
                    .get(index + 1..(index + 1 + width).min(word.len()))
                    .unwrap_or("");
                if digits.len() != width || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                let code = u32::from_str_radix(digits, 16).ok()?;
                if code == 0 || code > 0x10ffff || (0xd800..=0xdfff).contains(&code) {
                    return None;
                }
                decoded.push(char::from_u32(code)?);
                index += width;
            }
            _ => {
                if !escape_code.is_ascii_digit() || escape_code > b'7' {
                    return None;
                }
                let mut digits = String::from(escape_code as char);
                while digits.len() < 3
                    && word.as_bytes().get(index + 1).is_some_and(|b| (b'0'..=b'7').contains(b))
                {
                    index += 1;
                    digits.push(word.as_bytes()[index] as char);
                }
                let code = u32::from_str_radix(&digits, 8).ok()?;
                if code == 0 || code > 0xff {
                    return None;
                }
                decoded.push(char::from_u32(code)?);
            }
        }
        index += 1;
    }
    Some(decoded)
}

/// 원본 `WriteApi` 선택지 — `api?: RegExp` 인자.
#[derive(Clone, Copy)]
pub(super) enum WriteApi {
    Full,
    ExcludingOpen,
}

fn api_regex(api: Option<WriteApi>) -> Option<&'static Regex> {
    match api {
        None => None,
        Some(WriteApi::Full) => Some(&BASH_INTERPRETER_WRITE_API_RE),
        Some(WriteApi::ExcludingOpen) => Some(&BASH_INTERPRETER_WRITE_API_EXCLUDING_OPEN_RE),
    }
}

fn api_at_start_regex(api: Option<WriteApi>) -> Option<&'static Regex> {
    static AT_START_FULL: LazyLock<Regex> = LazyLock::new(|| {
        re(&format!("(?i)^(?:{})", bash_interpreter_write_api_source()))
    });
    static AT_START_EXOPEN: LazyLock<Regex> = LazyLock::new(|| {
        re(&format!("(?i)^(?:(?:{}))", BASH_INTERPRETER_WRITE_API_PATTERNS[1..].join("|")))
    });
    match api {
        None => None,
        Some(WriteApi::Full) => Some(&AT_START_FULL),
        Some(WriteApi::ExcludingOpen) => Some(&AT_START_EXOPEN),
    }
}

/// 원본 `collectInterpreterOneLinerWrites` (2133줄).
pub(super) fn collect_interpreter_one_liner_writes(
    command: &str,
    targets: &mut ExtractedTargets,
    depth: usize,
    perl_startup_configured: bool,
) {
    static NAMES_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(&format!(
            r"(?i)(?:^|[;&|\n])\s*(?:(?:if|then|else|elif|do|in|while|until)\s+)*(?:!\s+)?(?:[A-Za-z0-9_]+=[^\s]+\s+)*(?:sudo\s+)?{}(?:[^\s;&|()]*\/)?(?:busybox\s+)?(python(?:[0-9]+(?:\.[0-9]+)*)?|pypy(?:[0-9]+(?:\.[0-9]+)*)?|node(?:js)?|bun|deno|ruby|jruby|perl|php(?:[0-9]+(?:\.[0-9]+)*)?|lua(?:[0-9]+(?:\.[0-9]+)*)?|bash|ash|sh|zsh|dash|ksh|fish)(?-u:\b)",
            BASH_COMMAND_WRAPPER_SOURCE
        ))
    });
    static SHELL_BINARY_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(?:bash|ash|sh|zsh|dash|ksh|fish)$"));
    static PYTHON_BINARY_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:python|pypy)"));
    static JS_BINARY_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:node|bun|deno)$"));
    static NODE_PRELOAD_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:node|bun)$"));
    static RUBY_BINARY_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:ruby|jruby)"));
    static PERL_MODULE_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^-[^eEImMd]*[mMd]"));

    for caps in NAMES_RE.captures_iter(command) {
        let start = caps.get(0).unwrap().end();
        let tail = &command[start..interpreter_statement_end(command, start)];
        let words = shell_words(tail);
        let parts: Vec<String> = words.iter().map(|w| clean_shell_word(w)).collect();
        let binary = caps.get(1).unwrap().as_str().to_lowercase();
        if binary == "perl" {
            if perl_startup_configured {
                targets.explicit_mutation = true;
                targets.unknown = true;
                return;
            }
            // shellWords는 따옴표 없는 이스케이프를 디코딩하지 않는다.
            for escape_match in re(r"\\").find_iter(tail) {
                if !shell_syntax_position(tail, escape_match.start(), false) {
                    continue;
                }
                targets.explicit_mutation = true;
                targets.unknown = true;
                return;
            }
        }
        let options = interpreter_code_options(&binary);
        // 모델링하지 않은 옵션 단어가 뒤따르는 `--`를 값으로 삼킬 수 있으므로 그 뒤 `--`를 종료 표지로 믿지 않는다.
        let mut saw_unmodeled_option = false;
        let mut index = 0;
        while index < parts.len() {
            let part = parts[index].clone();
            let flag_word = part.replace(['\'', '"'], "");
            // 모듈/디버거 스위치(-wM 포함)는 스캔 안 된 코드를 실행한다.
            if binary == "perl" && PERL_MODULE_RE.is_match(&part) {
                targets.explicit_mutation = true;
                targets.unknown = true;
                return;
            }
            // Node/Bun 프리로드 플래그는 스캔할 수 없는 모듈을 적재하므로 모든 철자에서 fail-closed.
            if NODE_PRELOAD_RE.is_match(&binary) {
                if flag_word == "--" && !saw_unmodeled_option {
                    break;
                }
                if NODE_PRELOAD_FLAG_RE.is_match(&flag_word) {
                    targets.explicit_mutation = true;
                    targets.unknown = true;
                    return;
                }
            }
            let raw_script: Option<String>;
            let option = options.iter().copied().find(|candidate| {
                part == *candidate
                    || (candidate.len() == 2 && part.starts_with(*candidate) && part.len() > 2)
            });
            if let Some(option) = option {
                if part == *option {
                    index += 1;
                    raw_script = words.get(index).cloned();
                } else {
                    let raw_word = &words[index];
                    raw_script = Some(
                        if raw_word.starts_with('-') {
                            raw_word[option.len()..].to_string()
                        } else {
                            part[option.len()..].to_string()
                        },
                    );
                }
            } else {
                let equals_form_option = options
                    .iter()
                    .find(|c| c.starts_with("--") && part.starts_with(&format!("{}=", c)));
                match equals_form_option {
                    None => {
                        let original_word = words.get(index).map(String::as_str).unwrap_or(&part);
                        if flag_word.starts_with('-')
                            || has_unquoted_glob_characters(original_word)
                            || shell_word_has_expansion(original_word)
                        {
                            saw_unmodeled_option = true;
                        }
                        index += 1;
                        continue;
                    }
                    Some(lo) => {
                        raw_script = words.get(index).map(|w| w[lo.len() + 1..].to_string());
                    }
                }
            }
            let Some(raw_script) = raw_script else {
                index += 1;
                continue;
            };
            let script = clean_interpreter_code_word(&raw_script);
            if script.is_none()
                || (!raw_script.starts_with("$'") && shell_word_has_expansion(&raw_script))
                || contains_opaque_interpreter_source(script.as_deref().unwrap_or(""), &binary)
            {
                targets.explicit_mutation = true;
                targets.unknown = true;
                return;
            }
            let script = script.unwrap();
            if SHELL_BINARY_RE.is_match(&binary) {
                if depth >= 2 {
                    targets.explicit_mutation = true;
                    targets.unknown = true;
                    return;
                }
                let nested = super::extract::extract_bash_targets_inner(
                    &script,
                    false,
                    depth + 1,
                    perl_startup_configured,
                );
                for nested_path in &nested.paths {
                    add_path_str(targets, nested_path);
                }
                if nested.unknown {
                    targets.unknown = true;
                }
                if nested.explicit_mutation {
                    targets.explicit_mutation = true;
                }
                index += 1;
                continue;
            }
            let language = if PYTHON_BINARY_RE.is_match(&binary) {
                "py"
            } else if JS_BINARY_RE.is_match(&binary) {
                "js"
            } else if RUBY_BINARY_RE.is_match(&binary) {
                "ruby"
            } else {
                "perl"
            };
            if PYTHON_BINARY_RE.is_match(&binary) {
                super::code::scan_interpreter_writes(&script, CodeLang::Py, targets);
                if interpreter_code_contains_write_api(&script, "py", Some(WriteApi::ExcludingOpen)) {
                    targets.explicit_mutation = true;
                    targets.unknown = true;
                }
                collect_python_system_writes(&script, targets, depth, perl_startup_configured);
                index += 1;
                continue;
            }
            if interpreter_code_contains_write_api(&script, language, Some(WriteApi::Full)) {
                targets.explicit_mutation = true;
                targets.unknown = true;
                return;
            }
            index += 1;
        }
    }
}

/// 원본 `interpreterCodeOptions` (2247줄).
fn interpreter_code_options(binary: &str) -> Vec<&'static str> {
    if re(r"^(?:python|pypy)").is_match(binary) {
        return vec!["-c"];
    }
    if re(r"^(?:node|bun)$").is_match(binary) {
        return vec!["-r", "--require", "-e", "--eval", "-p", "--print"];
    }
    if binary == "deno" {
        return vec!["eval", "-e", "--eval"];
    }
    if re(r"^(?:ruby|jruby|perl|lua)").is_match(binary) {
        return vec!["-e"];
    }
    if re(r"^php").is_match(binary) {
        return vec!["-r"];
    }
    if re(r"^(?:bash|ash|sh|zsh|dash|ksh|fish)$").is_match(binary) {
        return vec!["-c"];
    }
    Vec::new()
}

/// 원본 `containsOpaqueInterpreterSource` (2257줄).
fn contains_opaque_interpreter_source(source: &str, binary: &str) -> bool {
    static ASSERT_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?i)(?-u:\b)assert(?-u:\b)"));
    (!re(r"^(?:python|pypy)").is_match(binary) && INTERPRETER_DYNAMIC_EXECUTION_RE.is_match(source))
        || INTERPRETER_FILESYSTEM_REQUIRE_RE.is_match(source).unwrap_or(true)
        || INTERPRETER_NONLITERAL_REQUIRE_RE.is_match(source).unwrap_or(true)
        || (binary.starts_with("php") && ASSERT_RE.is_match(source))
        || (re(r"^(?:bash|ash|sh|zsh|dash|ksh|fish)$").is_match(binary)
            && SHELL_DOT_SOURCE_RE.is_match(source))
}

/// 원본 `interpreterCodeContainsWriteApi` (2267줄).
pub(super) fn interpreter_code_contains_write_api(
    script: &str,
    language: &str,
    api: Option<WriteApi>,
) -> bool {
    let api_at_start = api_at_start_regex(api);
    let api_re = api_regex(api);
    // 스트림 객체의 반사적 변이는 stdout/stderr 쓰기 면제를 무력화한다 — fail closed.
    let stream_mutated = INTERPRETER_OUTPUT_METHOD_ASSIGNMENT_RE
        .is_match(script)
        .unwrap_or(true)
        || INTERPRETER_OUTPUT_STREAM_MUTATION_RE.is_match(script);

    let mut index = 0;
    while index < script.len() {
        let c = char_at(script, index).unwrap_or('\u{ffff}');
        if language == "js" && c == '`' {
            match read_java_script_template(script, index, 0) {
                None => return true,
                Some(template) => {
                    if template
                        .expressions
                        .iter()
                        .any(|e| interpreter_code_contains_write_api(e, "js", api))
                    {
                        return true;
                    }
                    index = template.end;
                    continue;
                }
            }
        }
        if language == "py" || language == "js" {
            let lang = if language == "py" { CodeLang::Py } else { CodeLang::Js };
            let next = skip_noise(script, index, lang);
            if next != index {
                let skipped = &script[index..next];
                static FSTRING_PREFIX_RE: LazyLock<Regex> =
                    LazyLock::new(|| re(r"(?:^|[^A-Za-z0-9_])(?:[rR]?[fF]|[fF][rR])$"));
                let is_interpolated = language == "py"
                    && FSTRING_PREFIX_RE
                        .is_match(script.get(index.saturating_sub(3)..index).unwrap_or(""))
                    && skipped.contains('{');
                if is_interpolated
                    && (api_re.is_some_and(|a| a.is_match(skipped))
                        || PYTHON_DYNAMIC_EXECUTION_TOKEN_RE.is_match(skipped))
                {
                    return true;
                }
                index = next;
                continue;
            }
            if language == "js" && c == '/' {
                match skip_java_script_regex(script, index) {
                    None => return true,
                    Some(end) if end != index => {
                        index = end;
                        continue;
                    }
                    _ => {}
                }
            }
        } else {
            let next = skip_other_interpreter_noise(script, index);
            if next != index {
                let skipped = &script[index..next];
                if language == "perl" && c == '"' {
                    static PERL_INTERP_RE: LazyLock<Regex> =
                        LazyLock::new(|| re(r"(?:^|[^\\])(?:\\\\)*[$@]"));
                    if PERL_INTERP_RE.is_match(skipped) {
                        return true;
                    }
                }
                if language == "ruby"
                    && c != '\''
                    && skipped.contains("#{")
                    && api_re.is_some_and(|a| a.is_match(skipped))
                {
                    return true;
                }
                index = next;
                continue;
            }
        }
        if INTERPRETER_OUTPUT_METHOD_ASSIGNMENT_RE
            .is_match(&script[index..])
            .unwrap_or(true)
        {
            return true;
        }
        if language == "js" && c == '\\' {
            return true;
        }
        if language == "js" && java_script_exposes_constructor(script, index) {
            return true;
        }
        if language == "py" && PYTHON_DYNAMIC_EXECUTION_IDENTIFIER_RE.is_match(&script[index..]) {
            return true;
        }
        let prev_non_word = !char_at(script, index.wrapping_sub(1))
            .is_some_and(|p| is_word(p) || p == '$')
            || index == 0;
        if language == "js"
            && prev_non_word
            && JAVASCRIPT_DYNAMIC_EXECUTION_IDENTIFIER_RE
                .is_match(&script[index..])
                .unwrap_or(true)
        {
            return true;
        }
        if language == "js" && prev_non_word && java_script_loads_opaque_module(script, index) {
            return true;
        }
        static ROOT_OBJECT_RE: LazyLock<FRegex> = LazyLock::new(|| {
            fre(r"^(?:process|Bun|globalThis|global|module)(?![A-Za-z0-9_$])")
        });
        if language == "js"
            && prev_non_word
            && ROOT_OBJECT_RE.is_match(&script[index..]).unwrap_or(true)
        {
            static ROOT_PREFIX_RE: LazyLock<Regex> =
                LazyLock::new(|| re(r"^(?:process|Bun|globalThis|global|module)\s*"));
            let access = ROOT_PREFIX_RE.replace(&script[index..], "").into_owned();
            static MODULE_RE: LazyLock<Regex> =
                LazyLock::new(|| re(r"^module(?-u:\b)"));
            static MODULE_SAFE_RE: LazyLock<FRegex> = LazyLock::new(|| {
                fre(r"^\.\s*(?:filename|id|loaded)(?![A-Za-z0-9_$\\])")
            });
            if MODULE_RE.is_match(&script[index..]) && !MODULE_SAFE_RE.is_match(&access).unwrap_or(true) {
                return true;
            }
            static BINDING_RE: LazyLock<FRegex> = LazyLock::new(|| {
                fre(r"^\.\s*(?:binding|_linkedBinding|getBuiltinModule)(?![A-Za-z0-9_$\\])")
            });
            if BINDING_RE.is_match(&access).unwrap_or(true) {
                return true;
            }
            // 직접 쓰기와 스칼라 종단 속성만이 mutable 스트림 노출을 막는다.
            static SAFE_ACCESS_RE: LazyLock<FRegex> = LazyLock::new(|| {
                fre(r#"^(?:\.\s*[A-Za-z_$][A-Za-z0-9_$]*(?![A-Za-z0-9_$\\])|\[\s*["'][^"'\\]+["']\s*\])"#)
            });
            if !SAFE_ACCESS_RE.is_match(&access).unwrap_or(false) {
                return true;
            }
            static OPAQUE_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
                re(r#"^\[\s*["'](?:process|Bun|globalThis|global|module|require|eval|Function|binding|_linkedBinding|getBuiltinModule)["']\s*\]"#)
            });
            if OPAQUE_KEY_RE.is_match(&access) {
                return true;
            }
            static STREAM_ACCESS_RE: LazyLock<Regex> = LazyLock::new(|| {
                re(r#"^(?:\.\s*(?:stdout|stderr)(?-u:\b)|\[\s*["'`](?:stdout|stderr)["'`]\s*\])"#)
            });
            static STREAM_SAFE_RE: LazyLock<FRegex> = LazyLock::new(|| {
                fre(r"^[.]\s*(?:stdout|stderr)\s*\.\s*(?:write\s*\(|(?:isTTY|columns|rows|fd)(?![A-Za-z0-9_$\\]))")
            });
            if STREAM_ACCESS_RE.is_match(&access)
                && !STREAM_SAFE_RE.is_match(&access).unwrap_or(true)
            {
                return true;
            }
        }
        static USE_NO_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:use|no)(?-u:\b)"));
        static ID_END_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"[\p{ID_Continue}:'$@%&]$"));
        if language == "perl"
            && USE_NO_RE.is_match(&script[index..])
            && !ID_END_RE.is_match(&script[..index])
        {
            return true;
        }
        static PERL_OPEN_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"^(?:CORE::)?open(?-u:\b)"));
        if language == "perl"
            && let Some(perl_open) = PERL_OPEN_RE.find(&script[index..]) {
                // `open(...)`과 리스트 형 `open H, MODE, EXPR` 둘 다 해당 — 명시적 읽기 모드만 안전.
                if !is_read_only_perl_open(script, index) {
                    return true;
                }
                index += perl_open.end();
                continue;
            }
        if let Some(api_start) = api_at_start
            && api_start.is_match(&script[index..]) {
                static WRITE_CALL_RE: LazyLock<Regex> =
                    LazyLock::new(|| re(r"^\.\s*write\s*\("));
                static OUTPUT_STREAM_RE: LazyLock<Regex> = LazyLock::new(|| {
                    re(r"(?-u:\b)(?:process|Bun)\s*\.\s*(?:stdout|stderr)\s*$")
                });
                let output_write = !stream_mutated
                    && WRITE_CALL_RE.is_match(&script[index..])
                    && OUTPUT_STREAM_RE.is_match(&script[..index]);
                if !output_write {
                    return true;
                }
            }
        index += char_len(script, index);
    }
    false
}

/// 원본 `isReadOnlyPerlOpen` (2387줄).
fn is_read_only_perl_open(script: &str, index: usize) -> bool {
    let prefix = &script[..index];
    static ID_END_RE: LazyLock<Regex> = LazyLock::new(|| re(r"[\p{ID_Continue}:'$@%&]$"));
    static METHOD_CALL_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?:->|::|&)\s*(?:#[^\n]*\n\s*)*$"));
    // 커스텀 함수·메서드는 읽기처럼 보이는 모드 피연산자를 무시할 수 있다.
    if ID_END_RE.is_match(prefix) || METHOD_CALL_RE.is_match(prefix) {
        return false;
    }
    let rest = &script[index..];
    static OPEN_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:CORE::)?open(?-u:\b)"));
    let Some(open) = OPEN_RE.find(rest) else { return false };
    static OPEN_PAREN_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(?:CORE::)?open\s*\("));
    let parenthesized = OPEN_PAREN_RE.find(rest);
    let body = &rest[parenthesized.map(|p| p.end()).unwrap_or(open.end())..];
    let mut delimiters: Vec<char> = Vec::new();
    let mut string_char: Option<char> = None;
    let mut mode_start: Option<usize> = None;
    let mut mode_end: Option<usize> = None;
    let mut end = body.len();
    let mut closed = parenthesized.is_none();

    let mut i = 0;
    while i < body.len() {
        let ch = char_at(body, i).unwrap_or('\u{ffff}');
        let step = ch.len_utf8();
        if let Some(sc) = string_char {
            if ch == '\\' && i + step < body.len() {
                i += step + char_len(body, i + step);
                continue;
            }
            if ch == sc {
                string_char = None;
            }
            i += step;
            continue;
        }
        if ch == '\'' || ch == '"' {
            string_char = Some(ch);
            i += step;
            continue;
        }
        if ch == '#' || ch == '`' {
            return false;
        }
        if matches!(ch, '(' | '[' | '{') {
            delimiters.push(ch);
        } else if matches!(ch, ')' | ']' | '}') {
            if delimiters.is_empty() {
                if ch != ')' && (parenthesized.is_some() || ch != '}') {
                    return false;
                }
                end = i;
                closed = ch == ')' || parenthesized.is_none();
                break;
            }
            let expected = match ch {
                ')' => '(',
                ']' => '[',
                _ => '{',
            };
            if delimiters.pop() != Some(expected) {
                return false;
            }
        } else if ch == ';' && delimiters.is_empty() {
            end = i;
            break;
        } else if ch == ',' && delimiters.is_empty() {
            if mode_start.is_none() {
                mode_start = Some(i + 1);
            } else if mode_end.is_none() {
                mode_end = Some(i);
            } else {
                return false;
            }
        }
        i += step;
    }

    if !closed || !delimiters.is_empty() || string_char.is_some() || mode_start.is_none() {
        return false;
    }
    let mode_start = mode_start.unwrap();
    static HANDLE_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^(?:(?:my|our|local)\s+)?[$*]?(?:::)?[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*$")
    });
    if !HANDLE_RE.is_match(body[..mode_start - 1].trim()) {
        return false;
    }
    if let Some(me) = mode_end
        && body.get(me + 1..end).unwrap_or("").trim().is_empty() {
            return false;
        }
    let mode_arg = body[mode_start..mode_end.unwrap_or(end)].trim();
    static QUOTED_MODE_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r#"^(?:'((?:[^'\\]|\\\\)*)'|"((?:[^"\\$@]|\\\\)*)")$"#)
    });
    let Some(quoted_mode) = QUOTED_MODE_RE.captures(mode_arg) else {
        return false;
    };
    let mode = quoted_mode
        .get(1)
        .or_else(|| quoted_mode.get(2))
        .map(|m| m.as_str().trim())
        .unwrap_or("");
    mode.starts_with('<') && !mode.starts_with("<+") && !mode.contains('|')
}

/// 원본 `skipJavaScriptTrivia` (2453줄).
fn skip_java_script_trivia(script: &str, index: usize) -> usize {
    let mut index = index;
    while index < script.len() {
        let c = char_at(script, index).unwrap_or('\u{ffff}');
        if is_space(c) {
            index += char_len(script, index);
        } else if script[index..].starts_with("//") || script[index..].starts_with("/*") {
            index = skip_noise(script, index, CodeLang::Js);
        } else {
            break;
        }
    }
    index
}

/// 원본 `javaScriptExposesConstructor` (2462줄).
fn java_script_exposes_constructor(script: &str, index: usize) -> bool {
    static CONSTRUCTOR_RE: LazyLock<FRegex> =
        LazyLock::new(|| fre(r"^constructor(?![A-Za-z0-9_$])"));
    if char_at(script, index) == Some('.') {
        let member = skip_java_script_trivia(script, index + 1);
        return CONSTRUCTOR_RE.is_match(&script[member..]).unwrap_or(true);
    }
    if char_at(script, index) != Some('[') {
        return false;
    }
    let member = skip_java_script_trivia(script, index + 1);
    let Some(quote) = char_at(script, member) else {
        return false;
    };
    if quote != '"' && quote != '\'' && quote != '`' {
        return false;
    }
    let end = if quote == '`' {
        read_java_script_template(script, member, 0).map(|t| t.end)
    } else {
        Some(skip_noise(script, member, CodeLang::Js))
    };
    let Some(end) = end else { return true };
    if end == 0 {
        return true;
    }
    let key = &script[member + 1..end - 1];
    if key != "constructor"
        && !key.contains('\\')
        && !(quote == '`' && key.contains("${"))
        && char_at(script, skip_java_script_trivia(script, end)) == Some(']')
    {
        return false;
    }
    let mut prefix = String::new();
    let mut cursor = 0;
    while cursor < index {
        let next = skip_noise(script, cursor, CodeLang::Js);
        if next != cursor {
            prefix.push_str(if char_at(script, cursor) == Some('/') { " " } else { "\"\"" });
            cursor = next;
            continue;
        }
        let c = char_at(script, cursor).unwrap_or('\u{ffff}');
        if c == '/' || c == '`' {
            let end = if c == '/' {
                skip_java_script_regex(script, cursor)
            } else {
                read_java_script_template(script, cursor, 0).map(|t| t.end)
            };
            if end.is_none() || end > Some(index) {
                return true;
            }
            let end = end.unwrap();
            if end == cursor {
                prefix.push('/');
                cursor += 1;
            } else {
                prefix.push_str("\"\"");
                cursor = end;
            }
        } else {
            prefix.push(c);
            cursor += char_len(script, cursor);
        }
    }
    let prefix = prefix.trim_end().to_string();
    static PREFIX_END_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r#"(?:[A-Za-z0-9_$)\]}"'`]|\?\.)$"#));
    static KEYWORD_END_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"(?-u:\b)(?:return|yield|throw)$"));
    PREFIX_END_RE.is_match(&prefix) && !KEYWORD_END_RE.is_match(&prefix)
}

/// 원본 `javaScriptLoadsOpaqueModule` (2499줄).
fn java_script_loads_opaque_module(script: &str, index: usize) -> bool {
    static LOADER_RE: LazyLock<FRegex> =
        LazyLock::new(|| fre(r"^(require|import|from)(?![A-Za-z0-9_$])"));
    let Some(loader) = LOADER_RE.captures(&script[index..]).ok().flatten() else {
        return false;
    };
    let mut cursor = skip_java_script_trivia(script, index + loader.get(0).unwrap().end());
    let parenthesized = char_at(script, cursor) == Some('(');
    let loader_name = loader.get(1).unwrap().as_str();
    if loader_name == "from" && parenthesized {
        return false;
    }
    if parenthesized {
        cursor = skip_java_script_trivia(script, cursor + 1);
    }
    if char_at(script, cursor) != Some('"') && char_at(script, cursor) != Some('\'') {
        return loader_name == "require" || parenthesized;
    }
    let end = skip_noise(script, cursor, CodeLang::Js);
    let module = simple_literal_pub(&script[cursor..end]);
    static PROCESS_MODULE_RE: LazyLock<Regex> =
        LazyLock::new(|| re(r"^(?:node:)?(?:process|module)$"));
    match module {
        None => true,
        Some(module) => {
            if parenthesized && char_at(script, skip_java_script_trivia(script, end)) != Some(')') {
                return true;
            }
            PROCESS_MODULE_RE.is_match(&module)
                || INTERPRETER_FILESYSTEM_REQUIRE_RE
                    .is_match(&format!("require({})", serde_json::to_string(&module).unwrap_or_default()))
                    .unwrap_or(true)
        }
    }
}

/// `simpleLiteral`의 sed_awk용 pub(super) 래퍼 — code.rs의 비공개 함수 대신 여기서 판본을 둔다.
fn simple_literal_pub(raw: &str) -> Option<String> {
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

/// 원본 `skipJavaScriptRegex` (2517줄): 모호한 `/`는 regexp brace를 템플릿 경계로 오독하지 않게 fail-closed.
fn skip_java_script_regex(script: &str, index: usize) -> Option<usize> {
    let prefix = script[..index].trim_end().to_string();
    let previous = prefix.chars().last();
    static KEYWORD_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"(?:^|([^A-Za-z0-9_$]))(?:return|throw|case|yield|await|void|typeof|delete|in|of|instanceof|else|do|break|continue)$")
    });
    let keyword = KEYWORD_RE.captures(&prefix);
    // 원본 `beforeKeyword`: 키워드 직전의 마지막 비공백 문자(문자열 건너뜀은 '"' 센티넬).
    let mut before_keyword: Option<char> = None;
    if let Some(keyword) = &keyword {
        let end = keyword.get(0).unwrap().start()
            + keyword.get(1).map(|m| m.end() - m.start()).unwrap_or(0);
        let mut cursor = 0;
        while cursor < end {
            let next = skip_noise(&prefix, cursor, CodeLang::Js);
            if next != cursor {
                if char_at(&prefix, cursor) != Some('/') {
                    before_keyword = Some('"');
                }
                cursor = next;
                continue;
            }
            let c = char_at(&prefix, cursor).unwrap_or('\u{ffff}');
            if c == '/' || c == '`' {
                return None;
            }
            if !is_space(c) {
                before_keyword = Some(c);
            }
            cursor += char_len(&prefix, cursor);
        }
    }
    let mut starts_expression = previous.is_none()
        || previous.is_some_and(|p| matches!(p, '(' | '[' | '{' | '=' | ',' | ':' | ';' | '!' | '?' | '&' | '|' | '*' | '%' | '~' | '^' | '<' | '>'))
        || (keyword.is_some() && before_keyword != Some('.'));
    if !starts_expression {
        if previous == Some(')') {
            let mut parentheses: Vec<usize> = Vec::new();
            let mut opening: i64 = -1;
            let mut cursor = 0;
            while cursor < prefix.len() {
                let next = skip_noise(&prefix, cursor, CodeLang::Js);
                if next != cursor {
                    cursor = next;
                    continue;
                }
                let c = char_at(&prefix, cursor).unwrap_or('\u{ffff}');
                if c == '`' || c == '/' {
                    return None;
                }
                if c == '(' {
                    parentheses.push(cursor);
                } else if c == ')' {
                    opening = parentheses.pop().map(|p| p as i64).unwrap_or(-1);
                }
                cursor += char_len(&prefix, cursor);
            }
            let before_opening = if opening >= 0 {
                prefix[..opening as usize].trim_end()
            } else {
                ""
            };
            if opening < 0 || before_opening.ends_with("*/") {
                return None;
            }
            static CONTROL_HEAD_RE: LazyLock<Regex> = LazyLock::new(|| {
                re(r"(?:^|[;{}])\s*(?:else\s+)?(?:if|while|for|with|switch|catch)$")
            });
            starts_expression = CONTROL_HEAD_RE.is_match(before_opening);
            static CONTROL_TAIL_RE: LazyLock<Regex> = LazyLock::new(|| {
                re(r"(?-u:\b)(?:if|while|for|with|switch|catch)$")
            });
            if !starts_expression && CONTROL_TAIL_RE.is_match(before_opening) {
                return None;
            }
        }
        if !starts_expression {
            return if previous.is_some_and(|p| {
                is_word(p) || p == '$' || matches!(p, ']' | ')' | '\'' | '"' | '`')
            }) {
                Some(index)
            } else {
                None
            };
        }
    }
    let mut character_class = false;
    let mut cursor = index + 1;
    while cursor < script.len() {
        let character = char_at(script, cursor).unwrap_or('\u{ffff}');
        if matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            return None;
        }
        if character == '\\' {
            cursor += char_len(script, cursor) + char_len(script, cursor + char_len(script, cursor));
            continue;
        }
        if character == '[' {
            character_class = true;
        } else if character == ']' {
            character_class = false;
        } else if character == '/' && !character_class {
            cursor += 1;
            while char_at(script, cursor).is_some_and(|c| c.is_ascii_alphabetic()) {
                cursor += 1;
            }
            return Some(cursor);
        }
        cursor += char_len(script, cursor);
    }
    None
}

/// 원본 `readJavaScriptTemplate`의 반환.
pub(super) struct JsTemplate {
    pub end: usize,
    pub expressions: Vec<String>,
}

/// 원본 `readJavaScriptTemplate` (2577줄).
fn read_java_script_template(script: &str, index: usize, depth: usize) -> Option<JsTemplate> {
    if depth >= 8 {
        return None;
    }
    let mut expressions: Vec<String> = Vec::new();
    let mut cursor = index + 1;
    while cursor < script.len() {
        let c = char_at(script, cursor).unwrap_or('\u{ffff}');
        if c == '\\' {
            cursor += char_len(script, cursor) + char_len(script, cursor + char_len(script, cursor));
            continue;
        }
        if c == '`' {
            return Some(JsTemplate { end: cursor + 1, expressions });
        }
        if script[cursor..].starts_with("${") {
            let start = cursor + 2;
            cursor = start;
            let mut braces = 1;
            while cursor < script.len() && braces > 0 {
                let c = char_at(script, cursor).unwrap_or('\u{ffff}');
                if c == '`' {
                    let nested = read_java_script_template(script, cursor, depth + 1)?;
                    cursor = nested.end;
                    continue;
                }
                let next = skip_noise(script, cursor, CodeLang::Js);
                if next != cursor {
                    cursor = next;
                    continue;
                }
                if c == '/' {
                    match skip_java_script_regex(script, cursor) {
                        None => return None,
                        Some(end) if end != cursor => {
                            cursor = end;
                            continue;
                        }
                        _ => {}
                    }
                }
                if c == '{' {
                    braces += 1;
                } else if c == '}' {
                    braces -= 1;
                }
                cursor += char_len(script, cursor);
            }
            if braces != 0 {
                return None;
            }
            expressions.push(script[start..cursor - 1].to_string());
            continue;
        }
        cursor += char_len(script, cursor);
    }
    None
}

/// 원본 `skipOtherInterpreterNoise` (2628줄).
fn skip_other_interpreter_noise(script: &str, index: usize) -> usize {
    let character = char_at(script, index).unwrap_or('\u{ffff}');
    if character == '#' {
        return match script[index..].find('\n') {
            None => script.len(),
            Some(end) => index + end,
        };
    }
    if character != '\'' && character != '"' && character != '`' {
        return index;
    }
    let mut cursor = index + 1;
    while cursor < script.len() {
        let c = char_at(script, cursor).unwrap_or('\u{ffff}');
        if c == '\\' {
            cursor += char_len(script, cursor) + char_len(script, cursor + char_len(script, cursor));
            continue;
        }
        if c == character {
            return cursor + 1;
        }
        cursor += char_len(script, cursor);
    }
    script.len()
}

/// 원본 `collectSedScriptWrites` (2647줄).
pub(super) fn collect_sed_script_writes(command: &str, targets: &mut ExtractedTargets) {
    for caps in BASH_SED_COMMAND_RE.captures_iter(command) {
        let match_index = caps.get(0).unwrap().start();
        if !shell_syntax_position(command, match_index, false) {
            continue;
        }
        let words: Vec<String> = shell_words(caps.get(1).map(|m| m.as_str()).unwrap_or(""))
            .iter()
            .map(|w| clean_shell_word(w))
            .collect();
        let parsed = sed_script_operands(&words);
        if parsed.1 {
            targets.explicit_mutation = true;
            targets.unknown = true;
        }
        for script in &parsed.0 {
            match sed_script_write_path(script) {
                None => continue,
                Some(None) => {
                    targets.explicit_mutation = true;
                    targets.unknown = true;
                }
                Some(Some(path)) => {
                    targets.explicit_mutation = true;
                    if !is_device_sink_path(&path) {
                        add_path_str(targets, &path);
                    }
                }
            }
        }
    }
}

/// 원본 `sedScriptOperands` (2667줄): (scripts, unknown).
fn sed_script_operands(words: &[String]) -> (Vec<String>, bool) {
    let mut scripts: Vec<String> = Vec::new();
    let mut has_bare_script = false;
    let mut unknown = false;
    let mut index = 0;
    while index < words.len() {
        let word = words[index].clone();
        if word.is_empty() {
            index += 1;
            continue;
        }
        if word == "--" {
            if !has_bare_script && scripts.is_empty() && words.get(index + 1).is_some() {
                scripts.push(words[index + 1].clone());
            }
            break;
        }
        if word == "-e" || word == "--expression" {
            if let Some(script) = words.get(index + 1) {
                scripts.push(script.clone());
            }
            index += 2;
            continue;
        }
        if let Some(expr) = word.strip_prefix("--expression=") {
            scripts.push(expr.to_string());
            index += 1;
            continue;
        }
        if word.starts_with("-e") && word.len() > 2 {
            scripts.push(word[2..].to_string());
            index += 1;
            continue;
        }
        if word == "-f" || word == "--file" {
            // 스크립트 내용이 명령 안에 없어 쓰기 행위가 불투명하다.
            unknown = true;
            index += 2;
            continue;
        }
        if word.starts_with("--file=") || (word.starts_with("-f") && word.len() > 2) {
            unknown = true;
            index += 1;
            continue;
        }
        if word == "-l" || word == "--line-length" {
            index += 2;
            continue;
        }
        if word.starts_with('-') {
            index += 1;
            continue;
        }
        if !has_bare_script && scripts.is_empty() {
            scripts.push(word.clone());
            has_bare_script = true;
        }
        index += 1;
    }
    (scripts, unknown)
}

// ---------- awk ----------

#[derive(Clone, PartialEq, Eq)]
enum AwkTokenKind {
    Word,
    String,
    Symbol,
    Separator,
}

#[derive(Clone)]
struct AwkToken {
    kind: AwkTokenKind,
    value: String,
    unsafe_escapes: bool,
}

/// 원본 `awkRegexCanStart` (2758줄).
fn awk_regex_can_start(tokens: &[AwkToken]) -> bool {
    let Some(previous) = tokens.last() else { return true };
    if previous.kind == AwkTokenKind::Separator {
        return true;
    }
    (previous.kind == AwkTokenKind::Symbol
        && [
            "{", "(", "[", ",", "?", ":", "=", "==", "!=", "!", "&&", "||", "~", "!~",
        ]
        .contains(&previous.value.as_str()))
        || (previous.kind == AwkTokenKind::Word
            && ["print", "printf", "return"].contains(&previous.value.as_str()))
}

/// 원본 `awkRegexEnd` (2769줄).
fn awk_regex_end(program: &str, start: usize) -> Option<usize> {
    let mut in_character_class = false;
    let mut index = start + 1;
    while index < program.len() {
        let character = char_at(program, index).unwrap_or('\u{ffff}');
        if character == '\\' {
            index += char_len(program, index) + char_len(program, index + char_len(program, index));
            continue;
        }
        if character == '[' && !in_character_class {
            in_character_class = true;
        } else if character == ']' && in_character_class {
            in_character_class = false;
        } else if character == '/' && !in_character_class {
            return Some(index + 1);
        } else if character == '\n' {
            return None;
        }
        index += char_len(program, index);
    }
    None
}

/// 원본 `tokenizeAwkProgram` (2791줄): (tokens, balanced).
fn tokenize_awk_program(program: &str) -> (Vec<AwkToken>, bool) {
    let mut tokens: Vec<AwkToken> = Vec::new();
    let mut balanced = true;
    let mut index = 0;
    while index < program.len() {
        let character = char_at(program, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if character == '\n' {
            tokens.push(AwkToken { kind: AwkTokenKind::Separator, value: "\n".into(), unsafe_escapes: false });
            index += step;
            continue;
        }
        if is_space(character) {
            index += step;
            continue;
        }
        if character == '#' {
            while index < program.len() && char_at(program, index) != Some('\n') {
                index += char_len(program, index);
            }
            continue;
        }
        if character == '"' {
            let mut value = String::new();
            let mut unsafe_escapes = false;
            let mut closed = false;
            index += step;
            while index < program.len() {
                let next_c = char_at(program, index).unwrap_or('\u{ffff}');
                let nstep = next_c.len_utf8();
                if next_c == '\\' {
                    let escaped_char = char_at(program, index + nstep);
                    if escaped_char == Some('\\') || escaped_char == Some('"') {
                        value.push(escaped_char.unwrap());
                        index += nstep * 2;
                        continue;
                    }
                    match escaped_char {
                        Some('a') => {
                            value.push('\x07');
                            index += nstep * 2;
                            continue;
                        }
                        Some('b') => {
                            value.push('\x08');
                            index += nstep * 2;
                            continue;
                        }
                        Some('f') => {
                            value.push('\x0c');
                            index += nstep * 2;
                            continue;
                        }
                        Some('n') => {
                            value.push('\n');
                            index += nstep * 2;
                            continue;
                        }
                        Some('r') => {
                            value.push('\r');
                            index += nstep * 2;
                            continue;
                        }
                        Some('t') => {
                            value.push('\t');
                            index += nstep * 2;
                            continue;
                        }
                        Some('v') => {
                            value.push('\x0b');
                            index += nstep * 2;
                            continue;
                        }
                        _ => {}
                    }
                    if escaped_char.is_some_and(|c| ('0'..='7').contains(&c)) {
                        let mut end = index + nstep;
                        while end < program.len()
                            && end < index + 4
                            && char_at(program, end).is_some_and(|c| ('0'..='7').contains(&c))
                        {
                            end += 1;
                        }
                        let code = u32::from_str_radix(&program[index + nstep..end], 8).unwrap_or(0);
                        value.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        index = end;
                        continue;
                    }
                    if escaped_char == Some('x') {
                        let mut end = index + 2 * nstep;
                        while end < program.len()
                            && char_at(program, end).is_some_and(|c| c.is_ascii_hexdigit())
                        {
                            end += 1;
                        }
                        let hex = &program[index + 2 * nstep..end];
                        let code_point = u32::from_str_radix(hex, 16).ok();
                        if !hex.is_empty() && code_point.is_some_and(|c| c <= 0xffff) {
                            value.push(char::from_u32(code_point.unwrap()).unwrap_or('\u{fffd}'));
                        } else {
                            unsafe_escapes = true;
                        }
                        index = end;
                        continue;
                    }
                    unsafe_escapes = true;
                    if let Some(ec) = escaped_char {
                        value.push(ec);
                    }
                    index += if escaped_char.is_some() { nstep * 2 } else { nstep };
                    continue;
                }
                if next_c == '"' {
                    closed = true;
                    index += nstep;
                    break;
                }
                value.push(next_c);
                index += nstep;
            }
            if !closed {
                balanced = false;
            }
            tokens.push(AwkToken { kind: AwkTokenKind::String, value, unsafe_escapes });
            continue;
        }
        if character == '/' && awk_regex_can_start(&tokens) {
            match awk_regex_end(program, index) {
                None => balanced = false,
                Some(end) => {
                    tokens.push(AwkToken { kind: AwkTokenKind::Symbol, value: "regex".into(), unsafe_escapes: false });
                    index = end;
                    continue;
                }
            }
        }
        if character.is_ascii_alphabetic() || character == '_' {
            let start = index;
            index += step;
            while char_at(program, index).is_some_and(is_word) {
                index += char_len(program, index);
            }
            tokens.push(AwkToken {
                kind: AwkTokenKind::Word,
                value: program[start..index].to_string(),
                unsafe_escapes: false,
            });
            continue;
        }
        if character == ';' {
            tokens.push(AwkToken { kind: AwkTokenKind::Separator, value: ";".into(), unsafe_escapes: false });
            index += step;
            continue;
        }
        let pair = program.get(index..index + 2).unwrap_or(&program[index..]);
        let operator = if [
            ">>", ">=", "==", "!=", "<=", "&&", "||", "!~", "++", "--",
        ]
        .contains(&pair)
        {
            pair.to_string()
        } else {
            character.to_string()
        };
        tokens.push(AwkToken { kind: AwkTokenKind::Symbol, value: operator.clone(), unsafe_escapes: false });
        index += operator.len();
    }
    (tokens, balanced)
}

struct AwkProgramSource {
    source: String,
    expanded: bool,
}

/// 원본 `awkPrograms` (2947줄): (programs, unknown).
fn awk_programs(words: &[String]) -> (Vec<AwkProgramSource>, bool) {
    let mut programs: Vec<AwkProgramSource> = Vec::new();
    let no_operand_options: std::collections::HashSet<&'static str> = [
        "-b", "-c", "-C", "-g", "-h", "-M", "-n", "-N", "-O", "-P", "-r", "-s", "-S", "-t", "-V",
        "--characters-as-bytes", "--csv", "--help", "--lint", "--lint-no-ext", "--lint-old",
        "--posix", "--sandbox", "--traditional", "--version",
    ]
    .into_iter()
    .collect();
    let mut unknown = false;
    let mut has_file_program = false;
    let mut has_source_option = false;
    let program_source = |raw: &str| AwkProgramSource {
        source: clean_shell_word(raw),
        expanded: shell_word_has_expansion(raw),
    };

    let mut index = 0;
    while index < words.len() {
        let Some(word) = words.get(index) else {
            index += 1;
            continue;
        };
        let word = word.clone();
        if word.is_empty() {
            index += 1;
            continue;
        }
        static REDIR_WORD_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"^(?:[0-9]+)?(?:>>?|<<<?|&>)"));
        static REDIR_BARE_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"^(?:[0-9]+)?(?:>>?|<<<?)$"));
        if REDIR_WORD_RE.is_match(&word) {
            if REDIR_BARE_RE.is_match(&word) {
                index += 1;
            }
            index += 1;
            continue;
        }
        let part = clean_shell_word(&word);
        let operand = |i: usize, unknown: &mut bool| -> Option<String> {
            match words.get(i + 1) {
                None => {
                    *unknown = true;
                    None
                }
                Some(next) => Some(next.clone()),
            }
        };
        if part == "--" {
            if has_file_program || has_source_option {
                break;
            }
            match words.get(index + 1) {
                None => unknown = true,
                Some(program) => programs.push(program_source(program)),
            }
            break;
        }
        if part == "-e" || part == "--source" {
            if let Some(program) = operand(index, &mut unknown) {
                programs.push(program_source(&program));
            }
            has_source_option = true;
            index += 2;
            continue;
        }
        if let Some(src) = part.strip_prefix("--source=") {
            programs.push(program_source(src));
            has_source_option = true;
            index += 1;
            continue;
        }
        if part == "-v" || part == "--assign" || part == "-F" || part == "--field-separator" {
            if operand(index, &mut unknown).is_none() {
                index += 1;
                continue;
            }
            index += 2;
            continue;
        }
        if part == "-W" {
            let extension = operand(index, &mut unknown);
            if !matches!(extension.as_deref(), Some("version") | Some("lint") | Some("posix")) {
                unknown = true;
                break;
            }
            index += 2;
            continue;
        }
        if let Some(extension) = part.strip_prefix("-W") {
            if !matches!(extension, "version" | "lint" | "posix") {
                unknown = true;
                break;
            }
            index += 1;
            continue;
        }
        if part.starts_with("--assign=") || part.starts_with("--field-separator=") {
            index += 1;
            continue;
        }
        if part == "-f" || part == "--file" || part == "-E" {
            if operand(index, &mut unknown).is_none() {
                index += 1;
                continue;
            }
            has_file_program = true;
            index += 2;
            continue;
        }
        if part.starts_with("--file=") || (part.starts_with("-f") && part.len() > 2) {
            has_file_program = true;
            index += 1;
            continue;
        }
        if part.starts_with("-e") && part.len() > 2 {
            programs.push(program_source(&part[2..]));
            has_source_option = true;
            index += 1;
            continue;
        }
        if part.starts_with("-v") && part.len() > 2 {
            index += 1;
            continue;
        }
        if part.starts_with("-F") && part.len() > 2 {
            index += 1;
            continue;
        }
        static SHORT_OPT_RE: LazyLock<Regex> =
            LazyLock::new(|| re(r"^-[bcCghMnNPrStV]+$"));
        if part.starts_with('-') && no_operand_options.contains(part.as_str()) {
            index += 1;
            continue;
        }
        if part.starts_with('-') && SHORT_OPT_RE.is_match(&part) {
            index += 1;
            continue;
        }
        if part.starts_with('-') {
            unknown = true;
            break;
        }
        if has_file_program || has_source_option {
            break;
        }
        programs.push(program_source(&word));
        break;
    }
    if has_file_program {
        unknown = true;
    }
    (programs, unknown)
}

/// 원본 `analyzeAwkProgram` (3072줄): (paths, unknown).
fn analyze_awk_program(program: &str) -> (Vec<String>, bool) {
    let (tokens, balanced) = tokenize_awk_program(program);
    let mut paths: Vec<String> = Vec::new();
    let mut unknown = !balanced
        || tokens.iter().enumerate().any(|(index, token)| {
            token.kind == AwkTokenKind::Word
                && token.value == "system"
                && tokens.get(index + 1).is_some_and(|t| t.value == "(")
        });
    let mut brace_depth = 0i32;
    let mut paren_depth = 0i32;
    let mut bracket_depth = 0i32;
    let mut statement_start = true;
    let mut pending_control_paren = false;
    let mut control_parens: Vec<bool> = Vec::new();
    let mut print_statement: Option<(i32, i32, i32)> = None;

    for index in 0..tokens.len() {
        let token = tokens[index].clone();
        if token.kind == AwkTokenKind::Separator {
            if paren_depth == 0 && bracket_depth == 0 {
                print_statement = None;
                statement_start = true;
                pending_control_paren = false;
            }
            continue;
        }
        if token.kind == AwkTokenKind::String || token.kind == AwkTokenKind::Word {
            if token.kind == AwkTokenKind::Word
                && statement_start
                && (token.value == "print" || token.value == "printf")
            {
                print_statement = Some((brace_depth, paren_depth, bracket_depth));
                statement_start = false;
                pending_control_paren = false;
                continue;
            }
            if token.kind == AwkTokenKind::Word
                && statement_start
                && ["for", "if", "while"].contains(&token.value.as_str())
            {
                pending_control_paren = true;
                statement_start = false;
                continue;
            }
            if token.kind == AwkTokenKind::Word
                && statement_start
                && ["do", "else"].contains(&token.value.as_str())
            {
                statement_start = true;
                pending_control_paren = false;
                continue;
            }
            statement_start = false;
            pending_control_paren = false;
            continue;
        }
        match token.value.as_str() {
            "{" => {
                brace_depth += 1;
                print_statement = None;
                statement_start = true;
                pending_control_paren = false;
                continue;
            }
            "}" => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    unknown = true;
                }
                print_statement = None;
                statement_start = true;
                pending_control_paren = false;
                continue;
            }
            "(" => {
                control_parens.push(pending_control_paren);
                pending_control_paren = false;
                paren_depth += 1;
                statement_start = false;
                continue;
            }
            ")" => {
                paren_depth -= 1;
                if paren_depth < 0 {
                    unknown = true;
                }
                statement_start = control_parens.pop().unwrap_or(false);
                continue;
            }
            "[" => {
                bracket_depth += 1;
                statement_start = false;
                continue;
            }
            "]" => {
                bracket_depth -= 1;
                if bracket_depth < 0 {
                    unknown = true;
                }
                statement_start = false;
                continue;
            }
            ">" | ">>" => {
                if let Some((bd, pd, kd)) = print_statement
                    && brace_depth == bd && paren_depth == pd && bracket_depth == kd {
                        let destination = tokens.get(index + 1);
                        let trailing = tokens.get(index + 2);
                        match destination {
                            Some(d)
                                if d.kind == AwkTokenKind::String
                                    && !d.unsafe_escapes
                                    && !d.value.is_empty()
                                    && trailing.is_none_or(|t| t.kind == AwkTokenKind::Separator || t.value == "}") =>
                            {
                                paths.push(d.value.clone());
                            }
                            _ => unknown = true,
                        }
                    }
                statement_start = false;
                continue;
            }
            "|" => {
                // AWK 파이프 I/O는 명령을 실행한다 — print/getline 효과가 불투명.
                unknown = true;
                statement_start = false;
                continue;
            }
            ";" if paren_depth == 0 && bracket_depth == 0 => {
                print_statement = None;
                statement_start = true;
                pending_control_paren = false;
                continue;
            }
            _ => {
                statement_start = false;
                pending_control_paren = false;
            }
        }
    }
    if brace_depth != 0 || paren_depth != 0 || bracket_depth != 0 || !control_parens.is_empty() {
        unknown = true;
    }
    (paths, unknown)
}

/// 원본 `collectAwkProgramWrites` (3201줄).
pub(super) fn collect_awk_program_writes(command: &str, targets: &mut ExtractedTargets) {
    for caps in BASH_AWK_COMMAND_RE.captures_iter(command) {
        let match_index = caps.get(0).unwrap().start();
        if !shell_syntax_position(command, match_index, false) {
            continue;
        }
        let match_end = match_index + caps.get(0).unwrap().end();
        let (programs, unknown) =
            awk_programs(&shell_words(caps.get(1).map(|m| m.as_str()).unwrap_or("")));
        if !shell_syntax_position(command, match_end, true) || unknown {
            targets.explicit_mutation = true;
            targets.unknown = true;
        }
        for program in &programs {
            if program.expanded {
                targets.explicit_mutation = true;
                targets.unknown = true;
            }
            let (paths, analyzed_unknown) = analyze_awk_program(&program.source);
            if analyzed_unknown {
                targets.explicit_mutation = true;
                targets.unknown = true;
            }
            for destination in paths {
                targets.explicit_mutation = true;
                if !is_device_sink_path(&destination) {
                    add_path_str(targets, &destination);
                }
            }
        }
    }
}

