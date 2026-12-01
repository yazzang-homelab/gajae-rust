//! 스트리밍 중 길어지는 닫히지 않은 마지막 표·코드 블록의 증분 렌더.
//!
//! 앵커 증분(`Incremental`)은 빈 줄 토큰 뒤만 다시 짜므로, 글 끝까지 이어지는 거대한 블록 하나는 틱마다 전부 다시 토큰화·렌더·줄바꿈했다.
//! 여기서는 그 마지막 블록을 이어 쓴다. 결과는 같은 원문을 처음부터 렌더한 것과 줄마다 같아야 하므로, 새로 붙은 원문이 "같은 블록의 이어짐"인지는
//! 새 부분만 작은 문서(`머리 + 새 부분`)로 토큰화해 확인한다(블록 끝을 정하는 규칙은 줄마다 독립이라 앞 줄 없이도 같은 판정이다). 확인이 어긋나면
//! `None`을 돌려 호출한 쪽이 전체 경로로 되돌아간다.
//! - 표: 완결된 행의 셀 글·열별 자연 폭·최소 단어 폭의 최댓값·완성 줄을 쌓는다. 열 너비가 안 바뀌면 새 행만 그리고, 바뀌면 쌓은 셀 글로 모든 행을 다시 그린다.
//! - 코드: 뒤에 줄이 더 이어진 줄(안정 줄)의 완성 줄을 쌓고 마지막 줄만 다시 그린다. 강조는 줄마다 앞 줄에만 좌우되므로(구문 상태가 앞에서 뒤로만 흐름)
//!   전체 코드를 강조기에 넘겨 얻은 줄 중 새 줄만 쓴다(강조기 안의 체크포인트 캐시가 구문 분석을 이어 준다).

use super::{MAX_HIGHLIGHT_BYTES, MAX_HIGHLIGHT_LINES, Markdown, Renderer, Token, Ty, lex, padding, table_column_widths};
use crate::marked::TableCell;

pub(super) enum Tail {
    Table(TableTail),
    Code(CodeTail),
}

fn renderer(m: &Markdown) -> Renderer<'_> {
    Renderer { theme: &m.theme, dts: &m.default_text_style, code_block_indent: m.code_block_indent, terminal: &m.terminal, link_ctx: &m.link_ctx, emitted_code: std::cell::RefCell::default() }
}

impl Tail {
    /// 마지막 토큰이 원문 끝까지 이어지는 닫히지 않은 표·펜스 코드이면 꼬리 상태를 만든다. 반환: (그 토큰의 원문 시작 위치, 꼬리).
    pub(super) fn detect(m: &Markdown, normalized: &str, anchor: usize, tokens: &[Token], content_width: usize, width: usize) -> Option<(usize, Tail)> {
        let (last, before) = tokens.split_last()?;
        let mut off = anchor;
        for t in before {
            if normalized.get(off..off + t.raw.len()) != Some(t.raw.as_str()) {
                return None;
            }
            off += t.raw.len();
        }
        let rest = normalized.get(off..)?.strip_prefix(last.raw.as_str())?;
        let mut tail = match last.ty {
            Ty::Table if rest.bytes().all(|b| b == b'\n') => Tail::Table(TableTail::start(m, last, off, normalized, content_width)?),
            Ty::Code if rest.is_empty() => Tail::Code(CodeTail::start(m, last, off, normalized)?),
            _ => return None,
        };
        // 지금까지의 원문으로 상태를 채운다(결과 줄은 이번 틱엔 전체 렌더 것을 쓴다).
        tail.advance(m, normalized, content_width, width)?;
        Some((off, tail))
    }

    pub(super) fn advance(&mut self, m: &Markdown, normalized: &str, content_width: usize, width: usize) -> Option<Vec<String>> {
        match self {
            Tail::Table(t) => t.advance(m, normalized, width, content_width),
            Tail::Code(c) => c.advance(m, normalized, width, content_width),
        }
    }
}

// ───────────────────────────── 표 ─────────────────────────────

pub(super) struct TableTail {
    /// 머리 줄과 구분 줄(`머리\n구분`): 새 행을 작은 문서로 토큰화할 때 앞에 붙인다.
    head_src: String,
    available_width: usize,
    available_for_cells: usize,
    border_overhead: usize,
    header_texts: Vec<String>,
    /// 머리와 완결된 행 전체의 열별 자연 폭·최소 단어 폭(최댓값).
    natural: Vec<usize>,
    min_word: Vec<usize>,
    /// 아직 안 읽은 원문의 시작(줄 경계, 절대 위치).
    pos: usize,
    row_texts: Vec<Vec<String>>,
    /// `head_rows`·`body_rows`를 그린 열 너비(없으면 아직 안 그림).
    widths: Option<Vec<usize>>,
    head_rows: Vec<String>,
    /// 완결된 행마다 `[행 줄들][뒤 구분선]`을 이어 놓은 완성 줄.
    body_rows: Vec<String>,
    sep_rows: usize,
}

fn lex_rows(head_src: &str, seg: &str, want: usize) -> Option<Vec<Vec<TableCell>>> {
    let mut toks = lex(&format!("{head_src}\n{seg}"), true);
    if toks.len() != 1 {
        return None;
    }
    let t = toks.pop()?;
    if t.ty != Ty::Table || t.rows.len() != want {
        return None;
    }
    Some(t.rows)
}

impl TableTail {
    fn start(m: &Markdown, token: &Token, start: usize, normalized: &str, content_width: usize) -> Option<Self> {
        let num_cols = token.header.len();
        if num_cols == 0 {
            return None;
        }
        let border_overhead = 3 * num_cols + 1;
        let available_for_cells = content_width as isize - border_overhead as isize;
        if available_for_cells < num_cols as isize {
            return None; // 너무 좁으면 원문 줄바꿈 경로라 증분하지 않는다
        }
        let (l1, r) = token.raw.split_once('\n')?;
        let l2 = r.split('\n').next()?;
        let head_src = token.raw[..l1.len() + 1 + l2.len()].to_string();
        if normalized.as_bytes().get(start + head_src.len()) != Some(&b'\n') {
            return None;
        }
        let r = renderer(m);
        let header_texts: Vec<String> = token.header.iter().map(|c| r.cell_text(&c.tokens, None)).collect();
        let natural = header_texts.iter().map(|t| crate::utils::visible_width(t)).collect();
        let min_word = header_texts.iter().map(|t| Renderer::longest_word_width(t, 30).max(1)).collect();
        Some(Self {
            pos: start + head_src.len() + 1,
            head_src,
            available_width: content_width,
            available_for_cells: available_for_cells as usize,
            border_overhead,
            header_texts,
            natural,
            min_word,
            row_texts: Vec::new(),
            widths: None,
            head_rows: Vec::new(),
            body_rows: Vec::new(),
            sep_rows: 0,
        })
    }

    fn row_cell_texts(r: &Renderer, row: &[TableCell]) -> Vec<String> {
        row.iter().map(|c| r.cell_text(&c.tokens, None)).collect()
    }

    fn advance(&mut self, m: &Markdown, normalized: &str, width: usize, content_width: usize) -> Option<Vec<String>> {
        let rest = normalized.get(self.pos..)?;
        let upto = rest.rfind('\n').map_or(0, |i| i + 1);
        let (complete, partial) = rest.split_at(upto);
        let new_rows = if complete.is_empty() { Vec::new() } else { lex_rows(&self.head_src, complete, complete.matches('\n').count())? };
        let vol_row = if partial.is_empty() { None } else { Some(lex_rows(&self.head_src, partial, 1)?.remove(0)) };
        let r = renderer(m);
        let first_new = self.row_texts.len();
        for row in &new_rows {
            let texts = Self::row_cell_texts(&r, row);
            for (i, t) in texts.iter().enumerate() {
                self.natural[i] = self.natural[i].max(crate::utils::visible_width(t));
                self.min_word[i] = self.min_word[i].max(Renderer::longest_word_width(t, 30));
            }
            self.row_texts.push(texts);
        }
        self.pos += complete.len();
        let vol_texts = vol_row.as_ref().map(|row| Self::row_cell_texts(&r, row));
        let (mut natural, mut min_word) = (self.natural.clone(), self.min_word.clone());
        if let Some(texts) = &vol_texts {
            for (i, t) in texts.iter().enumerate() {
                natural[i] = natural[i].max(crate::utils::visible_width(t));
                min_word[i] = min_word[i].max(Renderer::longest_word_width(t, 30));
            }
        }
        let widths = table_column_widths(&natural, &min_word, self.available_width, self.available_for_cells, self.border_overhead);
        let sym = &m.theme.symbols.table;
        let sep_rows_of = |widths: &[usize]| m.finish_lines(vec![r.table_rule(widths, &sym.tee_right, &sym.cross, &sym.tee_left)], content_width, width);
        let sep = sep_rows_of(&widths);
        self.sep_rows = sep.len();
        let push_row = |body: &mut Vec<String>, texts: &[String]| {
            body.extend(m.finish_lines(r.table_data_row_lines(texts, &widths), content_width, width));
            body.extend(sep.iter().cloned());
        };
        if self.widths.as_deref() == Some(widths.as_slice()) {
            for texts in &self.row_texts[first_new..] {
                push_row(&mut self.body_rows, texts);
            }
        } else {
            // 열 너비가 바뀌었다: 쌓아 둔 셀 글로 머리와 모든 행을 다시 그린다.
            self.head_rows = m.finish_lines(r.table_head_lines(&self.header_texts, &widths), content_width, width);
            self.body_rows.clear();
            for texts in &self.row_texts {
                push_row(&mut self.body_rows, texts);
            }
            self.widths = Some(widths.clone());
        }
        let mut out = Vec::with_capacity(self.head_rows.len() + self.body_rows.len() + 8);
        out.extend(self.head_rows.iter().cloned());
        out.extend(self.body_rows.iter().cloned());
        if let Some(texts) = &vol_texts {
            out.extend(m.finish_lines(r.table_data_row_lines(texts, &widths), content_width, width));
        } else if !self.row_texts.is_empty() {
            out.truncate(out.len() - self.sep_rows);
        }
        out.extend(m.finish_lines(vec![r.table_rule(&widths, &sym.bottom_left, &sym.tee_up, &sym.bottom_right)], content_width, width));
        Some(out)
    }
}

// ───────────────────────────── 코드 ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeMode {
    /// 강조 콜백이 코드 전체를 줄 단위로 강조한다.
    Highlight,
    /// 강조 콜백은 있으나 상한을 넘어 건너뛴다(안내 줄 + 코드 색 줄).
    Capped,
    /// 강조 콜백이 없다(코드 색 줄).
    Plain,
}

pub(super) struct CodeTail {
    /// 여는 펜스 줄(개행 없음).
    open_src: String,
    lang: String,
    /// 아직 안 읽은 원문의 시작(줄 경계, 절대 위치).
    pos: usize,
    /// 안정 줄(뒤에 줄이 더 이어진 줄)들을 줄마다 `\n`을 붙여 이은 글.
    code: String,
    stable: usize,
    mode: Option<CodeMode>,
    /// 완성 줄을 만든 안정 줄 수와 그 글의 바이트 위치.
    rendered: usize,
    rendered_off: usize,
    rows: Vec<String>,
}

impl CodeTail {
    fn start(m: &Markdown, token: &Token, start: usize, normalized: &str) -> Option<Self> {
        let lang = token.lang.clone()?;
        if !(token.raw.starts_with('`') || token.raw.starts_with('~')) {
            return None; // 들여쓴 펜스는 줄마다 들여쓰기를 덜어내 줄 단위로 이어 쓸 수 없다
        }
        if lang == "mermaid" && m.theme.resolve_mermaid_ascii.is_some() {
            return None;
        }
        let open_src = token.raw.split('\n').next()?.to_string();
        if normalized.as_bytes().get(start + open_src.len()) != Some(&b'\n') {
            return None;
        }
        let content = &normalized[start + open_src.len() + 1..];
        // 닫히지 않은 펜스: 내용은 끝까지, 글은 마지막 개행 하나만 뗀 것.
        if token.text != content.strip_suffix('\n').unwrap_or(content) || token.raw.len() != normalized.len() - start {
            return None;
        }
        Some(Self { pos: start + open_src.len() + 1, open_src, lang, code: String::new(), stable: 0, mode: None, rendered: 0, rendered_off: 0, rows: Vec::new() })
    }

    fn advance(&mut self, m: &Markdown, normalized: &str, width: usize, content_width: usize) -> Option<Vec<String>> {
        let rest = normalized.get(self.pos..)?;
        let text_rest = rest.strip_suffix('\n').unwrap_or(rest);
        // 이어짐 확인: 여는 줄 + 새 부분이 여전히 닫히지 않은 펜스 하나여야 한다.
        let mini = format!("{}\n{rest}", self.open_src);
        let mut toks = lex(&mini, true);
        if toks.len() != 1 {
            return None;
        }
        let tok = toks.pop()?;
        if tok.ty != Ty::Code || tok.lang.as_deref() != Some(self.lang.as_str()) || tok.text != text_rest || tok.raw.len() != mini.len() {
            return None;
        }
        let mut lines: Vec<&str> = text_rest.split('\n').collect();
        let volatile = lines.pop()?;
        for l in &lines {
            self.code.push_str(l);
            self.code.push('\n');
            self.pos += l.len() + 1;
            self.stable += 1;
        }
        let r = renderer(m);
        let indent = padding(m.code_block_indent);
        let hl = m.theme.highlight_code.as_ref();
        let mode = match hl {
            None => CodeMode::Plain,
            Some(_) if self.code.len() + volatile.len() > MAX_HIGHLIGHT_BYTES || self.stable >= MAX_HIGHLIGHT_LINES => CodeMode::Capped,
            Some(_) => CodeMode::Highlight,
        };
        if self.mode != Some(mode) {
            self.mode = Some(mode);
            self.rendered = 0;
            self.rendered_off = 0;
            self.rows.clear();
        }
        let finish = |row: String| m.finish_lines(vec![row], content_width, width);
        let lang_opt = if self.lang.is_empty() { None } else { Some(self.lang.as_str()) };
        let vol_row = if mode == CodeMode::Highlight {
            let full = format!("{}{volatile}", self.code);
            let out = (hl?)(&full, lang_opt);
            if out.len() != self.stable + 1 {
                return None;
            }
            for line in &out[self.rendered..self.stable] {
                self.rows.extend(finish(r.code_highlighted_row(&indent, line)));
            }
            r.code_highlighted_row(&indent, &out[self.stable])
        } else {
            for line in self.code[self.rendered_off..].split_terminator('\n') {
                self.rows.extend(finish(r.code_plain_row(&indent, line)));
            }
            r.code_plain_row(&indent, volatile)
        };
        self.rendered = self.stable;
        self.rendered_off = self.code.len();
        let mut out = Vec::with_capacity(self.rows.len() + 8);
        out.extend(finish(r.code_open_line(&self.lang)));
        if mode == CodeMode::Capped {
            out.extend(finish(r.code_skipped_notice_row(&indent)));
        }
        out.extend(self.rows.iter().cloned());
        out.extend(finish(vol_row));
        out.extend(finish(r.code_close_line()));
        Some(out)
    }
}
