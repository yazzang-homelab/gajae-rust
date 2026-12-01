//! 컴파일한 정규식 모음(원본 `rules.ts`의 `block.gfm`·`inline.gfm`·`other`).

use super::re::{Re, WS};
use super::rules_gen::*;
use std::sync::OnceLock;

pub struct Rules {
    // block
    pub newline: Re,
    pub code: Re,
    pub fences: Re,
    pub heading: Re,
    pub hr: Re,
    pub blockquote: Re,
    pub list: Re,
    pub html: Re,
    pub def: Re,
    pub table: Re,
    pub lheading: Re,
    pub paragraph: Re,
    pub text: Re,
    // inline
    pub backpedal: Re,
    pub any_punctuation: Re,
    pub autolink: Re,
    pub block_skip: Re,
    pub br: Re,
    pub codespan: Re,
    pub del_l_delim: Re,
    pub del_r_delim: Re,
    pub em_strong_l_delim: Re,
    pub em_strong_r_delim_ast: Re,
    pub em_strong_r_delim_und: Re,
    pub escape: Re,
    pub link: Re,
    pub nolink: Re,
    pub punctuation: Re,
    pub reflink: Re,
    pub reflink_search: Re,
    pub tag: Re,
    pub inline_text: Re,
    pub url: Re,
    // other
    pub unicode_alnum: Re,
    pub list_is_task: Re,
    pub list_replace_task: Re,
    pub list_task_checkbox: Re,
    pub any_line: Re,
    pub href_brackets: Re,
    pub block_quote_start: Re,
    pub blockquote_setext: Re,
    pub blockquote_setext2: Re,
    pub start_a_tag: Re,
    pub end_a_tag: Re,
    pub start_pre_script: Re,
    pub end_pre_script: Re,
    pub multiple_space: Re,
}

pub fn rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| Rules {
        newline: Re::new(BLOCK_NEWLINE),
        code: Re::new(BLOCK_CODE),
        fences: Re::new(BLOCK_FENCES),
        heading: Re::new(BLOCK_HEADING),
        hr: Re::new(BLOCK_HR),
        blockquote: Re::new(BLOCK_BLOCKQUOTE),
        list: Re::new(BLOCK_LIST),
        html: Re::new(BLOCK_HTML),
        def: Re::new(BLOCK_DEF),
        table: Re::new(BLOCK_TABLE),
        lheading: Re::new(BLOCK_LHEADING),
        paragraph: Re::new(BLOCK_PARAGRAPH),
        text: Re::new(BLOCK_TEXT),
        backpedal: Re::new(INLINE_BACKPEDAL),
        any_punctuation: Re::new(INLINE_ANY_PUNCTUATION),
        autolink: Re::new(INLINE_AUTOLINK),
        block_skip: Re::new(INLINE_BLOCK_SKIP),
        br: Re::new(INLINE_BR),
        codespan: Re::new(INLINE_CODE),
        del_l_delim: Re::new(INLINE_DEL_L_DELIM),
        del_r_delim: Re::new(INLINE_DEL_R_DELIM),
        em_strong_l_delim: Re::new(INLINE_EM_STRONG_L_DELIM),
        em_strong_r_delim_ast: Re::new(INLINE_EM_STRONG_R_DELIM_AST),
        em_strong_r_delim_und: Re::new(INLINE_EM_STRONG_R_DELIM_UND),
        escape: Re::new(INLINE_ESCAPE),
        link: Re::new(INLINE_LINK),
        nolink: Re::new(INLINE_NOLINK),
        punctuation: Re::new(INLINE_PUNCTUATION),
        reflink: Re::new(INLINE_REFLINK),
        reflink_search: Re::new(INLINE_REFLINK_SEARCH),
        tag: Re::new(INLINE_TAG),
        inline_text: Re::new(INLINE_TEXT),
        url: Re::new(INLINE_URL),
        unicode_alnum: Re::new(r"[\p{L}\p{N}]"),
        list_is_task: Re::new(&format!(r"^\[[ xX]\] +[^{WS}]")),
        list_replace_task: Re::new(r"^\[[ xX]\] +"),
        list_task_checkbox: Re::new(r"\[[ xX]\]"),
        any_line: Re::new(r"\n[^\n\r\x{2028}\x{2029}]*\n"),
        href_brackets: Re::new(r"^<([^\n\r\x{2028}\x{2029}]*)>$"),
        block_quote_start: Re::new(r"^ {0,3}>"),
        blockquote_setext: Re::new(r"\n {0,3}((?:=+|-+) *)(?=\n|$)"),
        blockquote_setext2: Re::new(r"^ {0,3}>[ \t]?"),
        start_a_tag: Re::new(r"(?i)^<a "),
        end_a_tag: Re::new(r"(?i)^</a>"),
        start_pre_script: Re::new(&format!(r"(?i)^<(pre|code|kbd|script)([{WS}]|>)")),
        end_pre_script: Re::new(&format!(r"(?i)^</(pre|code|kbd|script)([{WS}]|>)")),
        multiple_space: Re::new(&format!(r"[{WS}]+")),
    })
}

impl Rules {
    /// `str.replace(/\s+/g, ' ')`
    pub fn multiple_space_replace(&self, s: &str) -> String {
        super::block::replace_all(&self.multiple_space, s, |_| " ".to_string())
    }

    /// 끝의 `| *`(정렬 줄 끝 파이프) 앞 위치. 없으면 `None`.
    pub fn table_trailing_pipe(&self, s: &str) -> Option<usize> {
        let t = s.trim_end_matches(' ');
        t.strip_suffix('|').map(|x| x.len())
    }

    /// 끝의 `\n[ \t]*$`를 뗀 길이(없으면 전체 길이).
    pub fn table_row_blank_line(&self, s: &str) -> usize {
        let t = s.trim_end_matches([' ', '\t']);
        match t.strip_suffix('\n') {
            Some(x) => x.len(),
            None => s.len(),
        }
    }
}
