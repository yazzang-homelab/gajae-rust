//! 원본 셸 구문 분석부: `opensRedirectionOperand`(638)·`maskQuotedSpans`(680)·`isDeviceSinkPath`(949)·
//! `maskLineForSyntax`(995)·`commandPositionWords`(1139)·`commandListSegments`(1185)·
//! `hasShellEvaluatedCommand`(1195)·`hasDataConsumerShadow`(1207)·`firstCommandWord`(1237)·
//! `heredocConsumerKind`(1249)·`maskHeredocBodies`/`maskHeredocBodiesPass`(1299/1315)·
//! `scanDollarParenBody`(1424)·`scanBacktickBody`(1502)·`extractSubstitutionBodies`(1570)·
//! `interpreterStatementEnd`(1792)·`shellWordHasExpansion`(2920)·`shellSyntaxPosition`(2715).
//! JS 문자열 인덱스(UTF-16)는 바이트 인덱스+문자 단위 전진으로 옮겼다. 마스크는 바이트 길이를 보존한다.

use super::consts::*;
use std::sync::LazyLock;

/// 원본 `MaskedQuotedSpans` (655줄).
pub(super) struct MaskedQuotedSpans {
    pub masked: String,
    /// 따옴표 제거 뷰: 따옴표 안 word 문자는 살리고 구분자는 `_`로 중화.
    pub dequoted: String,
    /// 가벼운 파서가 균형을 못 잡는 실구문이 있었다.
    pub unmodeled: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Root,
    Paren,
    Backtick,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameQuote {
    None,
    Single,
    Double,
}

/// 원본 `QuotedSpanFrame` (667줄).
struct QuotedSpanFrame {
    kind: FrameKind,
    quote: FrameQuote,
    paren_depth: usize,
    quoted_operand: bool,
    /// 이 live 프레임 줄의 나머지를 잡아먹는 따옴표 없는 `#` 주석.
    comment: bool,
    /// 이 프레임의 마지막 live 문자(주석 경계 인식용). 원본의 ""은 None.
    previous: Option<char>,
    /// 첫 단어 앞 명령 목록 경계에 있는 동안 true.
    expect_command: bool,
}

fn new_frame(kind: FrameKind) -> QuotedSpanFrame {
    QuotedSpanFrame {
        kind,
        quote: FrameQuote::None,
        paren_depth: 0,
        quoted_operand: false,
        comment: false,
        previous: None,
        expect_command: true,
    }
}

fn append_live(frame: &mut QuotedSpanFrame, masked: &mut String, dequoted: &mut String, c: char) {
    masked.push(c);
    dequoted.push(c);
    frame.previous = Some(c);
    if c == '\n' || matches!(c, ';' | '|' | '&') || (c == '(' && frame.kind == FrameKind::Paren) {
        frame.expect_command = true;
    } else if !is_space(c) {
        frame.expect_command = false;
    }
}

fn append_quoted(masked: &mut String, dequoted: &mut String, c: char, operand: bool) {
    if operand {
        masked.push(c);
    } else if c == '\n' {
        masked.push('\n');
    } else {
        // 바이트 길이 보존: 문자 하나가 차지하는 바이트 수만큼 공백을 둔다.
        masked.push_str(&" ".repeat(c.len_utf8()));
    }
    let data = dequote_data(c);
    for _ in 0..c.len_utf8() {
        dequoted.push(data);
    }
}

/// 원본 `opensRedirectionOperand` (638줄).
fn opens_redirection_operand(command: &str, quote_index: usize) -> bool {
    let bytes = command.as_bytes();
    let mut cursor = quote_index as isize - 1;
    while cursor >= 0 && matches!(bytes[cursor as usize], b' ' | b'\t') {
        cursor -= 1;
    }
    if cursor < 0 {
        return false;
    }
    let previous = bytes[cursor as usize];
    if matches!(previous, b'>' | b'<' | b'|' | b'&') {
        // `|`/`&`는 리다이렉션 연산자(`>|`, `>&`)의 일부일 때만 해당.
        if matches!(previous, b'|' | b'&') {
            let before = if cursor > 0 { bytes[cursor as usize - 1] } else { 0 };
            return before == b'>' || before == b'<';
        }
        return true;
    }
    // `of="..."`(dd)도 리다이렉션처럼 출력 파일을 가리킨다.
    static OF_RE: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)(?:^|[\s;&|])of=$"));
    previous == b'=' && OF_RE.is_match(&command[..cursor as usize + 1])
}

/// 원본 `maskQuotedSpans` (680줄).
pub(super) fn mask_quoted_spans(command: &str) -> MaskedQuotedSpans {
    let mut masked = String::with_capacity(command.len());
    let mut dequoted = String::with_capacity(command.len());
    let mut unmodeled_syntax = false;
    let mut frames: Vec<QuotedSpanFrame> = vec![new_frame(FrameKind::Root)];

    let mut index = 0;
    while index < command.len() {
        let character = char_at(command, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        let next = char_at(command, index + step);

        // live 치환 안의 주석이 리터럴 `)`로 그 치환을 닫지 못하게 한다.
        if frames.last().unwrap().comment {
            if character == '\n' {
                let f = frames.last_mut().unwrap();
                f.comment = false;
                append_live(f, &mut masked, &mut dequoted, character);
            } else {
                append_quoted(&mut masked, &mut dequoted, character, false);
            }
            index += step;
            continue;
        }

        let frame_idx = frames.len() - 1;
        let frame_quote = frames[frame_idx].quote;

        // 백슬래시 이스케이프는 따옴표 구문이지 명령 경계가 아니다.
        if character == '\\' && frame_quote != FrameQuote::Single {
            match next {
                None => {
                    append_quoted(&mut masked, &mut dequoted, character, frame_quote != FrameQuote::None && frames[frame_idx].quoted_operand);
                    index += step;
                    continue;
                }
                Some('\n') => {
                    index += step + 1;
                    continue;
                }
                Some(next_c) => {
                    if frame_quote == FrameQuote::None || frames[frame_idx].quoted_operand {
                        masked.push(character);
                        masked.push(next_c);
                    } else {
                        masked.push_str(&" ".repeat(step + next_c.len_utf8()));
                    }
                    let data = dequote_data(next_c);
                    for _ in 0..next_c.len_utf8() {
                        dequoted.push(data);
                    }
                    let f = frames.last_mut().unwrap();
                    f.previous = Some('_');
                    if f.quote == FrameQuote::None {
                        f.expect_command = false;
                    }
                    index += step + next_c.len_utf8();
                    continue;
                }
            }
        }

        if frame_quote == FrameQuote::Single {
            if character == '\'' {
                masked.push(character);
                let f = frames.last_mut().unwrap();
                f.quote = FrameQuote::None;
                f.quoted_operand = false;
                f.previous = Some(character);
            } else {
                append_quoted(&mut masked, &mut dequoted, character, frames[frame_idx].quoted_operand);
            }
            index += step;
            continue;
        }

        if frame_quote == FrameQuote::Double {
            if character == '"' {
                masked.push(character);
                let f = frames.last_mut().unwrap();
                f.quote = FrameQuote::None;
                f.quoted_operand = false;
                f.previous = Some(character);
                index += step;
                continue;
            }
            // `"…"` 안의 치환도 live 코드다 — 별도 파서 프레임을 올린다.
            if character == '$' && next == Some('(') {
                masked.push('$');
                masked.push('(');
                dequoted.push('$');
                dequoted.push('(');
                let f = frames.last_mut().unwrap();
                f.previous = Some('(');
                f.expect_command = false;
                frames.push(new_frame(FrameKind::Paren));
                index += step + 1;
                continue;
            }
            if character == '`' {
                masked.push(character);
                dequoted.push(character);
                let f = frames.last_mut().unwrap();
                f.previous = Some(character);
                f.expect_command = false;
                frames.push(new_frame(FrameKind::Backtick));
                index += step;
                continue;
            }
            append_quoted(&mut masked, &mut dequoted, character, frames[frame_idx].quoted_operand);
            index += step;
            continue;
        }

        // 명령 치환 프레임은 자기 따옴표 없는 `)`에서만 닫힌다.
        let frame_kind = frames[frame_idx].kind;
        if frame_kind == FrameKind::Paren && character == ')' {
            if frames[frame_idx].paren_depth > 0 {
                let f = frames.last_mut().unwrap();
                f.paren_depth -= 1;
                append_live(f, &mut masked, &mut dequoted, character);
            } else {
                let f = frames.last_mut().unwrap();
                append_live(f, &mut masked, &mut dequoted, character);
                frames.pop();
                if let Some(parent) = frames.last_mut() {
                    parent.previous = Some('_');
                    parent.expect_command = false;
                }
            }
            index += step;
            continue;
        }
        if frame_kind == FrameKind::Backtick && character == '`' {
            let f = frames.last_mut().unwrap();
            append_live(f, &mut masked, &mut dequoted, character);
            frames.pop();
            if let Some(parent) = frames.last_mut() {
                parent.previous = Some(character);
                parent.expect_command = false;
            }
            index += step;
            continue;
        }

        let f_prev = frames[frame_idx].previous;
        if frames[frame_idx].quote == FrameQuote::None
            && character == '#'
            && (f_prev.is_none() || f_prev.is_some_and(|p| is_space(p) || matches!(p, ';' | '|' | '&' | '(' | ')')))
        {
            let f = frames.last_mut().unwrap();
            f.comment = true;
            append_quoted(&mut masked, &mut dequoted, character, false);
            index += step;
            continue;
        }

        if frames[frame_idx].quote == FrameQuote::None && frames[frame_idx].expect_command {
            let ahead = command.get(index..index + 9).unwrap_or(&command[index..]);
            static SUBST_COMPOUND_RE: LazyLock<Regex> = LazyLock::new(|| {
                re(r"^(?:case|if|for|while|until|select|function|time|!|\{)(?:[\s;|&()]|$)")
            });
            static ROOT_COMPOUND_RE: LazyLock<Regex> =
                LazyLock::new(|| re(r"^(?:case|select|function)(?:[\s;|&()]|$)"));
            let root = frames[frame_idx].kind == FrameKind::Root;
            if (!root && SUBST_COMPOUND_RE.is_match(ahead)) || (root && ROOT_COMPOUND_RE.is_match(ahead)) {
                unmodeled_syntax = true;
            }
        }

        if character == '\'' {
            masked.push(character);
            let operand = opens_redirection_operand(command, index);
            let f = frames.last_mut().unwrap();
            f.quote = FrameQuote::Single;
            f.quoted_operand = operand;
            f.previous = Some(character);
            f.expect_command = false;
            index += step;
            continue;
        }
        if character == '"' {
            masked.push(character);
            let operand = opens_redirection_operand(command, index);
            let f = frames.last_mut().unwrap();
            f.quote = FrameQuote::Double;
            f.quoted_operand = operand;
            f.previous = Some(character);
            f.expect_command = false;
            index += step;
            continue;
        }
        if character == '$' && next == Some('(') {
            masked.push('$');
            masked.push('(');
            dequoted.push('$');
            dequoted.push('(');
            let f = frames.last_mut().unwrap();
            f.previous = Some('(');
            f.expect_command = false;
            frames.push(new_frame(FrameKind::Paren));
            index += step + 1;
            continue;
        }
        // ANSI-C(`$'…'`)·로케일 번역(`$"…"`) 따옴표: 따옴표 제거 때 `$`가 빠진다.
        if character == '$' && matches!(next, Some('\'') | Some('"')) {
            let next_c = next.unwrap();
            masked.push(character);
            masked.push(next_c);
            let operand = opens_redirection_operand(command, index);
            let f = frames.last_mut().unwrap();
            f.quote = if next_c == '\'' { FrameQuote::Single } else { FrameQuote::Double };
            f.quoted_operand = operand;
            f.previous = Some(next_c);
            f.expect_command = false;
            index += step + 1;
            continue;
        }
        if character == '`' {
            let f = frames.last_mut().unwrap();
            append_live(f, &mut masked, &mut dequoted, character);
            frames.push(new_frame(FrameKind::Backtick));
            index += step;
            continue;
        }
        if frame_kind == FrameKind::Paren && character == '(' {
            frames.last_mut().unwrap().paren_depth += 1;
        }
        let f = frames.last_mut().unwrap();
        append_live(f, &mut masked, &mut dequoted, character);
        index += step;
    }

    // 불균형 따옴표/치환이면 파스를 믿을 수 없다 — 원문을 유지해 fail-closed.
    let unbalanced = frames.len() != 1 || frames[0].quote != FrameQuote::None;
    if unbalanced || unmodeled_syntax {
        return MaskedQuotedSpans {
            masked: command.to_string(),
            dequoted: command.to_string(),
            unmodeled: true,
        };
    }

    // `then rm x` 같은 키워드 명령 위치를 `;`로 바꿔 변이 정규식이 보게 한다.
    MaskedQuotedSpans {
        masked: expose_command_positions(&masked),
        dequoted: expose_command_positions(&dequoted),
        unmodeled: false,
    }
}

fn expose_command_positions(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut last = 0;
    for caps in BASH_COMMAND_POSITION_KEYWORD_RE.captures_iter(value).flatten() {
        let matched = caps.get(0).unwrap();
        out.push_str(&value[last..matched.start()]);
        let segment = matched.as_str();
        let keyword = segment.trim_end();
        let mut replacement = String::from(&keyword[..keyword.len() - 1]);
        replacement.push(';');
        while replacement.len() < segment.len() {
            replacement.push(' ');
        }
        out.push_str(&replacement);
        last = matched.end();
    }
    out.push_str(&value[last..]);
    out
}

/// 원본 `isDeviceSinkPath` (949줄).
pub(super) fn is_device_sink_path(value: &str) -> bool {
    DEVICE_SINK_PATHS.contains(clean_shell_word(value).as_str())
}

/// 원본 `HeredocMaskResult` (953줄).
pub(super) struct HeredocMaskResult {
    pub masked: String,
    /// 따옴표 없는 구분자 본문이 `$(…)`/백틱 확장을 담았다.
    pub opaque_expansion: bool,
    /// stdin 적용기(patch/ed/ex/sqlite3)로 흘러 본문 효과를 정적으로 알 수 없다.
    pub mutating_consumer: bool,
}

/// 원본 `ShellQuoteState` (962줄) — 물리 줄을 넘나드는 따옴표/치환 상태.
#[derive(Default)]
pub(super) struct ShellQuoteState {
    in_single: bool,
    in_double: bool,
    /// 열린 단따옴표가 ANSI-C(`$'…'`): 안의 백슬래시 이스케이프가 런타임에 디코딩된다.
    in_ansi_c: bool,
    /// 치환 안의 괄호 스택: `$(`/`<(`/`>(`은 true, 중첩 subshell `(`는 false.
    paren_stack: Vec<bool>,
}

/// 원본 `maskLineForSyntax`의 반환 (995줄).
struct MaskedLine {
    masked: String,
    dequoted: String,
    continued: bool,
    ansi_c_escape: bool,
}

/// 원본 `maskLineForSyntax` (995줄).
fn mask_line_for_syntax(line: &str, state: &mut ShellQuoteState) -> MaskedLine {
    let mut masked = String::with_capacity(line.len());
    let mut dequoted = String::with_capacity(line.len());
    let mut escaped = false;
    let mut previous: Option<char> = None;
    let mut ansi_c_escape = false;

    let mut index = 0;
    while index < line.len() {
        let character = char_at(line, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        index += step;

        if state.in_single {
            if character == '\'' {
                state.in_single = false;
                state.in_ansi_c = false;
                masked.push('\'');
                previous = Some(character);
                continue;
            }
            // ANSI-C 이스케이프(`$'\145val'`)는 런타임에 디코딩 — 호출자가 fail-closed.
            if state.in_ansi_c && character == '\\' {
                ansi_c_escape = true;
            }
            masked.push_str(&" ".repeat(step));
            let data = dequote_data(character);
            for _ in 0..step {
                dequoted.push(data);
            }
            previous = Some(character);
            continue;
        }
        if escaped {
            escaped = false;
            masked.push_str(&" ".repeat(step));
            let data = dequote_data(character);
            for _ in 0..step {
                dequoted.push(data);
            }
            previous = Some(character);
            continue;
        }
        if character == '\\' {
            escaped = true;
            masked.push(' ');
            previous = Some(character);
            continue;
        }
        if state.in_double {
            if character == '"' {
                state.in_double = false;
                masked.push('"');
                previous = Some(character);
                continue;
            }
            masked.push_str(&" ".repeat(step));
            let data = dequote_data(character);
            for _ in 0..step {
                dequoted.push(data);
            }
            previous = Some(character);
            continue;
        }
        if character == '('
            && (matches!(previous, Some('$') | Some('<') | Some('>')) || !state.paren_stack.is_empty())
        {
            state
                .paren_stack
                .push(matches!(previous, Some('$') | Some('<') | Some('>')));
            masked.push(character);
            dequoted.push(character);
            previous = Some(character);
            continue;
        }
        if character == ')' && !state.paren_stack.is_empty() {
            let was_substitution_opener = state.paren_stack.pop() == Some(true);
            masked.push(character);
            dequoted.push(character);
            // 치환 닫힘은 감싸는 단어에 속하고(`x=$(true)#lit`), subshell 닫힘은 연산자.
            previous = Some(if was_substitution_opener { 'x' } else { ')' });
            continue;
        }
        if character == '#'
            && (previous.is_none()
                || previous.is_some_and(|p| matches!(p, ' ' | '\t' | ';' | '|' | '&' | '(' | ')')))
        {
            // 주석: 나머지를 공백으로 지우되 따옴표 상태는 건드리지 않는다.
            masked.push_str(&" ".repeat(line.len() - masked.len()));
            return MaskedLine { masked, dequoted, continued: false, ansi_c_escape };
        }
        if character == '\'' {
            state.in_single = true;
            masked.push('\'');
            // ANSI-C `$'…'`: 따옴표 제거로 `$`가 빠지고 안의 이스케이프가 디코딩된다.
            if dequoted.ends_with('$') {
                dequoted.pop();
                state.in_ansi_c = true;
            }
            previous = Some(character);
            continue;
        }
        if character == '"' {
            state.in_double = true;
            masked.push('"');
            // `$"…"` 로케일 번역 문자열도 `$`가 빠진다.
            if dequoted.ends_with('$') {
                dequoted.pop();
            }
            previous = Some(character);
            continue;
        }
        masked.push(character);
        dequoted.push(character);
        previous = Some(character);
    }
    MaskedLine { masked, dequoted, continued: escaped, ansi_c_escape }
}

/// 원본 `commandPositionWords` (1139줄): 한 명령 목록 세그먼트의 명령 위치 단어들.
pub(super) fn command_position_words(segment: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut expect_command = true;
    let mut after_wrapper = false;
    let mut after_bare_redirection = false;

    static WRAPPER_OPTION_V_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^-[a-zA-Z]*[vV]"));
    static ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z0-9_]+="));
    static BARE_REDIRECT_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^[0-9]*[<>]+$"));

    for word in segment.split_whitespace() {
        if word.is_empty() {
            continue;
        }
        // 벌거벗은 리다이렉션(`<`, `2>`)은 다음 단어를 대상으로 먹는다.
        if after_bare_redirection {
            after_bare_redirection = false;
            continue;
        }
        if expect_command {
            if ASSIGN_RE.is_match(word) {
                continue;
            }
            // 선두 리다이렉션은 명령어 앞에 올 수 있다(`</dev/null eval …`).
            if SHELL_REDIRECTION_TOKEN_RE.is_match(word) {
                if BARE_REDIRECT_RE.is_match(word) {
                    after_bare_redirection = true;
                }
                continue;
            }
            if SHELL_COMMAND_WRAPPER_WORDS.contains(word.to_lowercase().as_str()) {
                // 래퍼의 실제 명령은 뒤에 온다 — 옵션/`--` 지나서.
                after_wrapper = true;
                continue;
            }
            if after_wrapper && (word == "--" || word.starts_with('-')) {
                // `command -v`/`-V`는 피연산자를 설명만 한다 — 나머지는 데이터.
                if WRAPPER_OPTION_V_RE.is_match(word) {
                    return words;
                }
                continue;
            }
            after_wrapper = false;
            if SHELL_RESERVED_PREFIX_WORDS.contains(word.to_lowercase().as_str()) {
                // 예약어는 다음 단어도 명령 위치에 둔다.
                continue;
            }
            words.push(word.rsplit('/').next().unwrap_or("").to_lowercase());
            expect_command = false;
        }
    }
    words
}

/// 원본 `commandListSegments` (1185줄): `;`, `|`, `&`, `(`, 백틱, 개행에서 자른다.
pub(super) fn command_list_segments(dequoted_view: &str) -> Vec<&str> {
    dequoted_view
        .split([';', '|', '&', '(', '`', '\n'])
        .collect()
}

/// 원본 `hasShellEvaluatedCommand` (1195줄).
fn has_shell_evaluated_command(dequoted_view: &str) -> bool {
    command_list_segments(dequoted_view).iter().any(|segment| {
        command_position_words(segment)
            .iter()
            .any(|word| SHELL_EVALUATED_COMMANDS.contains(word.as_str()))
    })
}

/// 원본 `hasDataConsumerShadow` (1207줄).
fn has_data_consumer_shadow(dequoted_view: &str) -> bool {
    for segment in command_list_segments(dequoted_view) {
        let words = command_position_words(segment);
        for word in &words {
            if word == "function" {
                // commandPositionWords는 첫 비예약어에서 멈추므로 원 세그먼트를 다시 본다.
                let raw_words: Vec<&str> = segment.split_whitespace().collect();
                let at = raw_words.iter().position(|raw| raw.to_lowercase() == "function");
                let name = at
                    .and_then(|i| raw_words.get(i + 1))
                    .map(|raw| raw.rsplit('/').next().unwrap_or("").to_lowercase())
                    .unwrap_or_default();
                if data_consumer_names().contains(name.as_str()) {
                    return true;
                }
            }
            if word == "alias" {
                let raw_words: Vec<&str> = segment.split_whitespace().collect();
                if raw_words.iter().any(|raw| {
                    data_consumer_names().contains(
                        raw.split('=').next().unwrap_or("").to_lowercase().as_str(),
                    )
                }) {
                    return true;
                }
            }
        }
    }
    // 명령 위치의 `name()` / `name ()` — 앞의 예약어 접두(`then cat() { … }`) 허용.
    let name_group = data_consumer_names().iter().copied().collect::<Vec<_>>().join("|");
    let reserved_group = SHELL_RESERVED_PREFIX_WORDS
        .iter()
        .filter(|word| word.chars().all(is_word))
        .copied()
        .collect::<Vec<_>>()
        .join("|");
    let pattern = format!(
        "(?i)(?:^|[;|&{{(`\n])\\s*(?:(?:{}|\\{{|!)\\s+)*(?:{})\\s*\\(\\s*\\)",
        reserved_group, name_group
    );
    re(&pattern).is_match(dequoted_view)
}

/// 원본 `firstCommandWord` (1237줄).
fn first_command_word(segment: &str) -> String {
    command_position_words(segment).into_iter().next().unwrap_or_default()
}

/// 원본 `heredocConsumerKind` (1249줄): "data" | "mutating" | "other".
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConsumerKind {
    Data,
    Mutating,
    Other,
}

fn heredoc_consumer_kind(syntax_line: &str, at: usize) -> ConsumerKind {
    let bytes = syntax_line.as_bytes();
    let mut start = 0;
    let mut index = at as isize - 1;
    while index >= 0 {
        let c = bytes[index as usize];
        if matches!(c, b';' | b'|' | b'&' | b'(' | b'`' | b'\n') {
            start = index as usize + 1;
            break;
        }
        index -= 1;
    }
    // 자기 단순 명령 + 명령 목록이 끝날 때까지의 모든 하류 `|` 스테이지.
    let mut segments: Vec<&str> = vec![&syntax_line[start..at]];
    let mut cursor = at;
    while cursor < syntax_line.len() {
        let c = bytes[cursor];
        if matches!(c, b';' | b'&' | b'`' | b')') {
            break;
        }
        if c == b'|' {
            if bytes.get(cursor + 1) == Some(&b'|') {
                break;
            }
            let mut stage_end = cursor + 1;
            while stage_end < syntax_line.len()
                && !matches!(bytes[stage_end], b';' | b'|' | b'&' | b'`' | b')')
            {
                stage_end += 1;
            }
            segments.push(&syntax_line[cursor + 1..stage_end]);
            cursor = stage_end;
            continue;
        }
        cursor += 1;
    }
    let mut kind = ConsumerKind::Data;
    for segment in segments {
        let base = first_command_word(segment);
        if HEREDOC_MUTATING_CONSUMERS.contains(base.as_str()) {
            return ConsumerKind::Mutating;
        }
        if !HEREDOC_DATA_CONSUMERS.contains(base.as_str()) {
            kind = ConsumerKind::Other;
        }
    }
    kind
}

/// 원본 `maskHeredocBodies` (1299줄).
pub(super) fn mask_heredoc_bodies(command: &str) -> HeredocMaskResult {
    if !command.contains("<<") {
        return HeredocMaskResult {
            masked: command.to_string(),
            opaque_expansion: false,
            mutating_consumer: false,
        };
    }
    let first = mask_heredoc_bodies_pass(command, false);
    // fail-closed 조건: allowlisted 소비자 이름의 함수/alias 정의나 명령 위치
    // eval/source/`.` — 둘 다 DEQUOTED 뷰에 대해 검사한다.
    if first.ansi_c_escape
        || has_data_consumer_shadow(&first.dequoted_view)
        || has_shell_evaluated_command(&first.dequoted_view)
    {
        return mask_heredoc_bodies_pass(command, true).result;
    }
    first.result
}

/// 원본 `maskHeredocBodiesPass` (1315줄).
fn mask_heredoc_bodies_pass(
    command: &str,
    shadowed: bool,
) -> HeredocPass {
    let lines: Vec<&str> = command.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut dequoted_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut state = ShellQuoteState::default();
    let mut previous_continued = false;
    let mut opaque_expansion = false;
    let mut mutating_consumer = false;
    let mut saw_ansi_c_escape = false;

    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        out.push(line.to_string());
        // 줄 넘나드는 따옴표 마스킹이 `<<`가 실구문인지 데이터인지 정한다.
        let MaskedLine { masked, dequoted, continued, ansi_c_escape } =
            mask_line_for_syntax(line, &mut state);
        if ansi_c_escape {
            saw_ansi_c_escape = true;
        }
        let syntax = &masked;
        let is_continuation_line = previous_continued;
        // 백슬래시-개행은 제거된다: 이어지는 dequoted 줄을 접어 단어(`e\`+`val`)를 복원.
        if is_continuation_line && !dequoted_lines.is_empty() {
            let mut previous_dequoted = dequoted_lines.last().cloned().unwrap_or_default();
            // 이어짐이 ANSI-C/로케일 따옴표(`$\`+`'eval'`)를 쪼갤 수도 있다.
            if previous_dequoted.ends_with('$') && (line.starts_with('\'') || line.starts_with('"')) {
                previous_dequoted.pop();
                // 마스커는 이 따옴표를 일반으로 열었으므로 재결합 ANSI-C의 이스케이프를 재검사.
                if line.starts_with('\'') {
                    static ANSI_TAIL_RE: LazyLock<Regex> =
                        LazyLock::new(|| re(r"^'[^']*\\"));
                    if ANSI_TAIL_RE.is_match(line) {
                        saw_ansi_c_escape = true;
                    }
                }
            }
            let last = dequoted_lines.last_mut().unwrap();
            *last = previous_dequoted + &dequoted;
        } else {
            dequoted_lines.push(dequoted);
        }
        previous_continued = continued;

        for caps_result in BASH_HEREDOC_OPEN_RE.captures_iter(line) {
            let caps = caps_result.expect("heredoc 오프너 캡처");
            let at = caps.get(0).unwrap().start();
            if syntax.get(at..at + 2) != Some("<<") {
                continue;
            }
            let delimiter = caps
                .get(2)
                .or_else(|| caps.get(3))
                .or_else(|| caps.get(5))
                .map(|m| m.as_str())
                .unwrap_or("");
            if delimiter.is_empty() {
                continue;
            }
            let mut kind = heredoc_consumer_kind(syntax, at);
            // 이어지는/이어진 오프너 줄이나 그림자진 소비자명은 마스킹 자격을 낮춘다.
            if kind == ConsumerKind::Data && (shadowed || continued || is_continuation_line) {
                kind = ConsumerKind::Other;
            }
            if kind == ConsumerKind::Mutating {
                mutating_consumer = true;
            }
            let quoted = caps.get(2).is_some() || caps.get(3).is_some() || caps.get(4).is_some();
            let strip_tabs = caps.get(1).is_some_and(|m| m.as_str() == "-");
            let mut end = usize::MAX;
            for (scan, line) in lines.iter().enumerate().skip(index + 1) {
                let candidate = if strip_tabs { line.trim_start_matches('\t') } else { line };
                if candidate == delimiter {
                    end = scan;
                    break;
                }
            }
            if end == usize::MAX {
                return HeredocPass {
                    result: HeredocMaskResult {
                        masked: command.to_string(),
                        opaque_expansion,
                        mutating_consumer,
                    },
                    dequoted_view: dequoted_lines.join("\n"),
                    ansi_c_escape: saw_ansi_c_escape,
                };
            }
            let mask_body = kind == ConsumerKind::Data || kind == ConsumerKind::Mutating;
            for &body_line in &lines[index + 1..end] {
                if mask_body && !quoted && (body_line.contains("$(") || body_line.contains('`')) {
                    opaque_expansion = true;
                }
                out.push(if mask_body { String::new() } else { body_line.to_string() });
            }
            out.push(lines[end].to_string());
            index = end;
            // heredoc 본문은 데이터 — 셸 따옴표 상태나 구문 뷰에 영향을 주지 않는다.
            previous_continued = false;
        }
        index += 1;
    }
    HeredocPass {
        result: HeredocMaskResult {
            masked: out.join("\n"),
            opaque_expansion,
            mutating_consumer,
        },
        dequoted_view: dequoted_lines.join("\n"),
        ansi_c_escape: saw_ansi_c_escape,
    }
}

/// 원본 `maskHeredocBodiesPass` 반환.
struct HeredocPass {
    result: HeredocMaskResult,
    dequoted_view: String,
    ansi_c_escape: bool,
}

/// 원본 `SubstitutionBody` (1408줄).
pub(super) struct SubstitutionBody {
    pub body: String,
    pub balanced: bool,
}

struct ScannedBody {
    body: String,
    balanced: bool,
    end: usize,
}

/// 원본 `scanDollarParenBody` (1424줄): `$(` 직후부터 본문을 스캔한다.
fn scan_dollar_paren_body(command: &str, start: usize, parser_depth: usize) -> ScannedBody {
    let mut depth = 1usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut previous: Option<char> = None;
    let mut cursor = start;
    while cursor < command.len() {
        let character = char_at(command, cursor).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if in_comment {
            if character == '\n' {
                in_comment = false;
                previous = Some(character);
            }
            cursor += step;
            continue;
        }
        if character == '\\' && !in_single {
            cursor += step;
            previous = Some('x');
            cursor += char_len(command, cursor);
            continue;
        }
        if character == '\'' && !in_double {
            in_single = !in_single;
            previous = Some(character);
            cursor += step;
            continue;
        }
        if character == '"' && !in_single {
            in_double = !in_double;
            previous = Some(character);
            cursor += step;
            continue;
        }
        if in_single {
            cursor += step;
            continue;
        }
        if character == '$' && char_at(command, cursor + step) == Some('(') {
            if parser_depth >= SUBSTITUTION_PARSER_MAX_DEPTH {
                return ScannedBody {
                    body: command[start..].to_string(),
                    balanced: false,
                    end: command.len(),
                };
            }
            let nested = scan_dollar_paren_body(command, cursor + step + 1, parser_depth + 1);
            if !nested.balanced {
                return ScannedBody {
                    body: command[start..].to_string(),
                    balanced: false,
                    end: command.len(),
                };
            }
            cursor = nested.end;
            previous = Some('x');
            continue;
        }
        if character == '`' {
            if parser_depth >= SUBSTITUTION_PARSER_MAX_DEPTH {
                return ScannedBody {
                    body: command[start..].to_string(),
                    balanced: false,
                    end: command.len(),
                };
            }
            let nested = scan_backtick_body(command, cursor + step, parser_depth + 1);
            if !nested.balanced {
                return ScannedBody {
                    body: command[start..].to_string(),
                    balanced: false,
                    end: command.len(),
                };
            }
            cursor = nested.end;
            previous = Some('x');
            continue;
        }
        if !in_double
            && character == '#'
            && (previous.is_none()
                || previous.is_some_and(|p| is_space(p) || matches!(p, ';' | '|' | '&' | '(' | ')')))
        {
            in_comment = true;
            cursor += step;
            continue;
        }
        if !in_double && character == '(' {
            depth += 1;
        } else if !in_double && character == ')' {
            depth -= 1;
            if depth == 0 {
                return ScannedBody {
                    body: command[start..cursor].to_string(),
                    balanced: true,
                    end: cursor + step,
                };
            }
            previous = Some(')');
            cursor += step;
            continue;
        }
        previous = Some(character);
        cursor += step;
    }
    ScannedBody {
        body: command[start..].to_string(),
        balanced: false,
        end: command.len(),
    }
}

/// 원본 `scanBacktickBody` (1502줄).
fn scan_backtick_body(command: &str, start: usize, parser_depth: usize) -> ScannedBody {
    let mut in_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut previous: Option<char> = None;
    let mut cursor = start;
    while cursor < command.len() {
        let character = char_at(command, cursor).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if in_comment {
            if character == '\n' {
                in_comment = false;
                previous = Some(character);
            }
            cursor += step;
            continue;
        }
        if character == '\\' && !in_single {
            cursor += step;
            previous = Some('x');
            cursor += char_len(command, cursor);
            continue;
        }
        if character == '\'' && !in_double {
            in_single = !in_single;
            previous = Some(character);
            cursor += step;
            continue;
        }
        if character == '"' && !in_single {
            in_double = !in_double;
            previous = Some(character);
            cursor += step;
            continue;
        }
        if in_single {
            cursor += step;
            continue;
        }
        if character == '$' && char_at(command, cursor + step) == Some('(') {
            if parser_depth >= SUBSTITUTION_PARSER_MAX_DEPTH {
                return ScannedBody {
                    body: command[start..].to_string(),
                    balanced: false,
                    end: command.len(),
                };
            }
            let nested = scan_dollar_paren_body(command, cursor + step + 1, parser_depth + 1);
            if !nested.balanced {
                return ScannedBody {
                    body: command[start..].to_string(),
                    balanced: false,
                    end: command.len(),
                };
            }
            cursor = nested.end;
            previous = Some('x');
            continue;
        }
        if character == '`' {
            return ScannedBody {
                body: command[start..cursor].to_string(),
                balanced: true,
                end: cursor + step,
            };
        }
        if !in_double
            && character == '#'
            && (previous.is_none()
                || previous.is_some_and(|p| is_space(p) || matches!(p, ';' | '|' | '&' | '(' | ')')))
        {
            in_comment = true;
            cursor += step;
            continue;
        }
        previous = Some(character);
        cursor += step;
    }
    ScannedBody {
        body: command[start..].to_string(),
        balanced: false,
        end: command.len(),
    }
}

/// 원본 `extractSubstitutionBodies` (1570줄): `$(...)`·백틱 치환 본문 수집.
pub(super) fn extract_substitution_bodies(command: &str) -> Vec<SubstitutionBody> {
    let mut bodies = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut in_comment = false;
    let mut previous: Option<char> = None;
    let mut index = 0;
    while index < command.len() {
        let character = char_at(command, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if in_comment {
            if character == '\n' {
                in_comment = false;
                previous = Some(character);
            }
            index += step;
            continue;
        }
        if character == '\\' && !in_single {
            index += step;
            previous = Some('x');
            index += char_len(command, index);
            continue;
        }
        if character == '\'' && !in_double {
            in_single = !in_single;
            previous = Some(character);
            index += step;
            continue;
        }
        if character == '"' && !in_single {
            in_double = !in_double;
            previous = Some(character);
            index += step;
            continue;
        }
        if in_single {
            index += step;
            continue;
        }
        if character == '$' && char_at(command, index + step) == Some('(') {
            let scanned = scan_dollar_paren_body(command, index + step + 1, 0);
            bodies.push(SubstitutionBody { body: scanned.body, balanced: scanned.balanced });
            index = scanned.end;
            previous = Some('x');
            continue;
        }
        if character == '`' {
            let scanned = scan_backtick_body(command, index + step, 0);
            bodies.push(SubstitutionBody { body: scanned.body, balanced: scanned.balanced });
            index = scanned.end;
            previous = Some('x');
            continue;
        }
        if !in_double
            && character == '#'
            && (previous.is_none()
                || previous.is_some_and(|p| is_space(p) || matches!(p, ';' | '|' | '&' | '(' | ')')))
        {
            in_comment = true;
            index += step;
            continue;
        }
        previous = Some(character);
        index += step;
    }
    bodies
}

/// 원본 `interpreterStatementEnd` (1792줄): `-c`/`-e` 본문은 한 셸 단어라 `;`가 문장 끝이 아니다.
pub(super) fn interpreter_statement_end(command: &str, start: usize) -> usize {
    let mut index = start;
    let mut in_single = false;
    let mut in_double = false;
    while index < command.len() {
        let character = char_at(command, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if in_single {
            if character == '\'' {
                in_single = false;
            }
            index += step;
            continue;
        }
        if in_double {
            if character == '\\' {
                index += step + char_len(command, index + step);
                continue;
            }
            if character == '"' {
                in_double = false;
            }
            index += step;
            continue;
        }
        if character == '\'' {
            in_single = true;
            index += step;
            continue;
        }
        if character == '"' {
            in_double = true;
            index += step;
            continue;
        }
        if character == '\\' {
            index += step + char_len(command, index + step);
            continue;
        }
        if matches!(character, ';' | '&' | '|' | '\n') {
            break;
        }
        index += step;
    }
    index
}

/// 원본 `shellSyntaxPosition` (2715줄): 인덱스가 따옴표/주석 밖 구문 위치인지.
pub(super) fn shell_syntax_position(command: &str, target_index: usize, allow_comment: bool) -> bool {
    let mut quote: Option<char> = None;
    let mut in_comment = false;
    let mut previous: Option<char> = None;
    let mut index = 0;
    while index < target_index {
        let character = char_at(command, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if in_comment {
            if character == '\n' {
                in_comment = false;
                previous = Some(character);
            }
            index += step;
            continue;
        }
        if quote == Some('\'') {
            if character == '\'' {
                quote = None;
            }
            index += step;
            continue;
        }
        if quote == Some('"') {
            if character == '\\' {
                index += step;
                index += char_len(command, index);
                continue;
            }
            if character == '"' {
                quote = None;
            }
            index += step;
            continue;
        }
        if character == '\\' {
            index += step;
            index += char_len(command, index);
            continue;
        }
        if character == '\'' || character == '"' {
            quote = Some(character);
            index += step;
            continue;
        }
        if character == '#'
            && (previous.is_none()
                || previous.is_some_and(|p| is_space(p) || matches!(p, ';' | '|' | '&' | '(' | ')')))
        {
            in_comment = true;
            index += step;
            continue;
        }
        previous = Some(character);
        index += step;
    }
    if char_at(command, target_index) == Some('\n') && in_comment {
        return quote.is_none();
    }
    quote.is_none() && (allow_comment || !in_comment)
}

/// 원본 `shellWordHasExpansion` (2920줄).
pub(super) fn shell_word_has_expansion(word: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < word.len() {
        let character = char_at(word, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if quote == Some('\'') {
            if character == '\'' {
                quote = None;
            }
            index += step;
            continue;
        }
        if quote == Some('"') {
            if character == '\\' {
                index += step;
                index += char_len(word, index);
                continue;
            }
            if character == '"' {
                quote = None;
            } else if character == '$' || character == '`' {
                return true;
            }
            index += step;
            continue;
        }
        if character == '\\' {
            index += step;
            index += char_len(word, index);
            continue;
        }
        if character == '\'' || character == '"' {
            quote = Some(character);
        } else if character == '$' || character == '`' {
            return true;
        }
        index += step;
    }
    quote.is_some()
}

/// 원본 `hasUnquotedGlobCharacters` (#7859): 따옴표 밖의 `*`, `?`, `[`만 셸 글롭 확장으로 본다.
/// 따옴표 안의 글롭 문자는 리터럴이므로 `false`다.
pub(super) fn has_unquoted_glob_characters(word: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < word.len() {
        let character = char_at(word, index).unwrap_or('\u{ffff}');
        let step = character.len_utf8();
        if quote == Some('\'') {
            if character == '\'' {
                quote = None;
            }
            index += step;
            continue;
        }
        if quote == Some('"') {
            if character == '\\' {
                index += step;
                index += char_len(word, index);
                continue;
            }
            if character == '"' {
                quote = None;
            }
            index += step;
            continue;
        }
        if character == '\\' {
            index += step;
            index += char_len(word, index);
            continue;
        }
        if character == '\'' || character == '"' {
            quote = Some(character);
        } else if matches!(character, '*' | '?' | '[') {
            return true;
        }
        index += step;
    }
    false
}
