//! 편집기 줄바꿈 배치(원본 `editor.ts`의 `wordWrapLine`·`wordWrapAsciiLine`).
//! 위치는 UTF-8 바이트 오프셋이다.

use crate::autocomplete::js_trim_end;
use crate::unicode::graphemes_str;
use crate::utils::{WordNavKind, get_word_nav_kind, is_printable_ascii, visible_width};

/// 줄바꿈 조각: 보이는 글과 원래 줄 안의 위치.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextChunk {
    pub text: String,
    pub start_index: usize,
    pub end_index: usize,
}

fn chunk(text: &str, start_index: usize, end_index: usize) -> TextChunk {
    TextChunk { text: text.to_string(), start_index, end_index }
}

fn word_wrap_ascii_line(line: &str, max_width: usize) -> Vec<TextChunk> {
    let b = line.as_bytes();
    if b.len() <= max_width {
        return vec![chunk(line, 0, line.len())];
    }
    let mut chunks: Vec<TextChunk> = Vec::new();
    let mut chunk_start = 0usize;
    while chunk_start < b.len() {
        let mut chunk_end = b.len().min(chunk_start + max_width);
        if chunk_end < b.len() {
            let mut break_at: Option<usize> = None;
            let mut i = chunk_end;
            while i > chunk_start {
                if b[i - 1] == 0x20 || b[i - 1] == 0x09 {
                    break_at = Some(i - 1);
                    break;
                }
                i -= 1;
            }
            if let Some(at) = break_at
                && at > chunk_start
            {
                chunk_end = at;
            }
        }
        let raw = &line[chunk_start..chunk_end];
        let text = js_trim_end(raw);
        if !text.is_empty() || chunks.is_empty() {
            chunks.push(chunk(text, chunk_start, chunk_start + raw.len()));
        }
        chunk_start = chunk_end;
        while chunk_start < b.len() && (b[chunk_start] == 0x20 || b[chunk_start] == 0x09) {
            chunk_start += 1;
        }
    }
    if chunks.is_empty() { vec![chunk("", 0, 0)] } else { chunks }
}

struct Token {
    text: String,
    start_index: usize,
    end_index: usize,
    is_whitespace: bool,
}

/// `text`의 앞에서 `available_width`칸 안에 드는 만큼(자소 단위)과 그 바이트 길이.
fn consume_prefix_to_width(text: &str, available_width: usize) -> (String, usize) {
    let mut prefix = String::new();
    let mut prefix_width = 0usize;
    let mut len = 0usize;
    for g in graphemes_str(text) {
        let gw = visible_width(g);
        if prefix_width + gw > available_width {
            break;
        }
        prefix.push_str(g);
        prefix_width += gw;
        len += g.len();
        if prefix_width == available_width {
            break;
        }
    }
    (prefix, len)
}

fn has_wide_grapheme(text: &str) -> bool {
    graphemes_str(text).any(|g| visible_width(g) > 1)
}

/// 한 줄을 단어 경계에서(안 되면 자소 단위로) 조각으로 나눈다.
pub fn word_wrap_line(line: &str, max_width: usize) -> Vec<TextChunk> {
    if line.is_empty() || max_width == 0 {
        return vec![chunk("", 0, 0)];
    }
    if is_printable_ascii(line) {
        return word_wrap_ascii_line(line, max_width);
    }
    let line_width = visible_width(line);
    if line_width <= max_width {
        return vec![chunk(line, 0, line.len())];
    }

    let mut chunks: Vec<TextChunk> = Vec::new();
    // 낱말과 공백 덩어리로 가른다.
    let mut tokens: Vec<Token> = Vec::new();
    let mut current_token = String::new();
    let mut token_start = 0usize;
    let mut in_whitespace = false;
    let mut char_index = 0usize;
    for grapheme in graphemes_str(line) {
        let g_ws = get_word_nav_kind(grapheme) == WordNavKind::Whitespace;
        if current_token.is_empty() {
            in_whitespace = g_ws;
            token_start = char_index;
        } else if g_ws != in_whitespace {
            tokens.push(Token { text: std::mem::take(&mut current_token), start_index: token_start, end_index: char_index, is_whitespace: in_whitespace });
            token_start = char_index;
            in_whitespace = g_ws;
        }
        current_token.push_str(grapheme);
        char_index += grapheme.len();
    }
    if !current_token.is_empty() {
        tokens.push(Token { text: current_token, start_index: token_start, end_index: char_index, is_whitespace: in_whitespace });
    }

    let mut current_chunk = String::new();
    let mut current_width = 0usize;
    let mut chunk_start_index = 0usize;
    let mut at_line_start = true;

    for token in &tokens {
        let token_width = visible_width(&token.text);

        if at_line_start && token.is_whitespace {
            chunk_start_index = token.end_index;
            continue;
        }
        at_line_start = false;

        if token_width > max_width {
            // 줄 중간이면 남은 폭을 긴 낱말의 앞부분으로 채운다.
            let mut consumed_prefix = String::new();
            let mut consumed_prefix_len = 0usize;
            if !current_chunk.is_empty() && current_width < max_width {
                let remaining = max_width - current_width;
                let (p, l) = consume_prefix_to_width(&token.text, remaining);
                consumed_prefix = p;
                consumed_prefix_len = l;
            }
            if !current_chunk.is_empty() {
                if !consumed_prefix.is_empty() {
                    chunks.push(TextChunk { text: format!("{current_chunk}{consumed_prefix}"), start_index: chunk_start_index, end_index: token.start_index + consumed_prefix_len });
                    current_chunk.clear();
                    current_width = 0;
                    chunk_start_index = token.start_index + consumed_prefix_len;
                } else {
                    chunks.push(TextChunk { text: current_chunk.clone(), start_index: chunk_start_index, end_index: token.start_index });
                    current_chunk.clear();
                    current_width = 0;
                    chunk_start_index = token.start_index;
                }
            }
            let remaining_text = if consumed_prefix_len > 0 { &token.text[consumed_prefix_len..] } else { &token.text[..] };
            let mut token_chunk = String::new();
            let mut token_chunk_width = 0usize;
            let mut token_chunk_start = token.start_index + consumed_prefix_len;
            let mut token_char_index = token.start_index + consumed_prefix_len;
            for grapheme in graphemes_str(remaining_text) {
                let gw = visible_width(grapheme);
                if token_chunk_width + gw > max_width && !token_chunk.is_empty() {
                    chunks.push(TextChunk { text: std::mem::take(&mut token_chunk), start_index: token_chunk_start, end_index: token_char_index });
                    token_chunk = grapheme.to_string();
                    token_chunk_width = gw;
                    token_chunk_start = token_char_index;
                } else {
                    token_chunk.push_str(grapheme);
                    token_chunk_width += gw;
                }
                token_char_index += grapheme.len();
            }
            if !token_chunk.is_empty() {
                current_chunk = token_chunk;
                current_width = token_chunk_width;
                chunk_start_index = token_chunk_start;
            }
            continue;
        }

        if current_width + token_width > max_width {
            // 넓은 글자 덩어리는 남은 폭을 먼저 쓴다(짧은 ASCII 낱말이 홀로 남는 것을 막는다).
            if !current_chunk.is_empty() && !token.is_whitespace && current_width < max_width && has_wide_grapheme(&token.text) {
                let remaining = max_width - current_width;
                let (cp, cl) = consume_prefix_to_width(&token.text, remaining);
                if !cp.is_empty() {
                    chunks.push(TextChunk { text: format!("{current_chunk}{cp}"), start_index: chunk_start_index, end_index: token.start_index + cl });
                    let remainder = &token.text[cl..];
                    current_chunk = remainder.to_string();
                    current_width = visible_width(remainder);
                    chunk_start_index = token.start_index + cl;
                    at_line_start = false;
                    continue;
                }
            }
            let trimmed = js_trim_end(&current_chunk);
            if !trimmed.is_empty() || chunks.is_empty() {
                chunks.push(TextChunk { text: trimmed.to_string(), start_index: chunk_start_index, end_index: chunk_start_index + current_chunk.len() });
            }
            at_line_start = true;
            if token.is_whitespace {
                current_chunk.clear();
                current_width = 0;
                chunk_start_index = token.end_index;
            } else {
                current_chunk = token.text.clone();
                current_width = token_width;
                chunk_start_index = token.start_index;
                at_line_start = false;
            }
        } else {
            current_chunk.push_str(&token.text);
            current_width += token_width;
        }
    }

    if !current_chunk.is_empty() {
        chunks.push(TextChunk { text: current_chunk, start_index: chunk_start_index, end_index: line.len() });
    }
    if chunks.is_empty() { vec![chunk("", 0, 0)] } else { chunks }
}
