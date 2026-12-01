//! 원본이 쓰는 마크다운 파서 marked 18.0.6의 GFM 렌즈(`Lexer`/`Tokenizer`) 이식.
//! 정규식은 `rules_gen.rs`(원본 정규식을 fancy-regex 문법으로 자동 변환)를 쓰고, 문자열 위치는 UTF-8 바이트 기준이다
//! (원본은 UTF-16 단위지만 구분 기호가 모두 ASCII라 같은 결과가 나오며, 마스킹은 바이트 길이를 보존한다).
//! 확장·훅·pedantic·breaks 옵션은 원본이 쓰지 않아 옮기지 않았다.

mod block;
mod helpers;
mod inline;
mod re;
mod rules;
mod rules_gen;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

pub use block::Lexer;
pub use helpers::js_trim;

/// 토큰 종류(원본 `token.type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ty {
    Space,
    Code,
    Heading,
    Hr,
    Blockquote,
    List,
    ListItem,
    Html,
    Def,
    Table,
    Paragraph,
    Text,
    Escape,
    Link,
    Image,
    Strong,
    Em,
    Codespan,
    Br,
    Del,
    Checkbox,
}

impl Ty {
    pub fn name(self) -> &'static str {
        match self {
            Ty::Space => "space",
            Ty::Code => "code",
            Ty::Heading => "heading",
            Ty::Hr => "hr",
            Ty::Blockquote => "blockquote",
            Ty::List => "list",
            Ty::ListItem => "list_item",
            Ty::Html => "html",
            Ty::Def => "def",
            Ty::Table => "table",
            Ty::Paragraph => "paragraph",
            Ty::Text => "text",
            Ty::Escape => "escape",
            Ty::Link => "link",
            Ty::Image => "image",
            Ty::Strong => "strong",
            Ty::Em => "em",
            Ty::Codespan => "codespan",
            Ty::Br => "br",
            Ty::Del => "del",
            Ty::Checkbox => "checkbox",
        }
    }
}

/// 인라인 토큰 목록(원본에선 배열을 참조로 공유한다: 인라인 큐가 나중에 채운다).
pub type TokVec = Rc<RefCell<Vec<Token>>>;

pub fn tokvec(v: Vec<Token>) -> TokVec {
    Rc::new(RefCell::new(v))
}

#[derive(Clone, Debug)]
pub struct TableCell {
    pub text: String,
    pub tokens: TokVec,
}

/// 원본 `Token`의 모든 종류를 한 구조체로 합친 것. 쓰지 않는 필드는 기본값이다.
#[derive(Clone, Debug)]
pub struct Token {
    pub ty: Ty,
    pub raw: String,
    pub text: String,
    /// code: 펜스 정보 문자열(들여쓰기 코드는 `None`).
    pub lang: Option<String>,
    pub depth: usize,
    /// list
    pub ordered: bool,
    pub start: Option<i64>,
    pub loose: bool,
    pub items: Vec<Token>,
    /// list_item
    pub task: bool,
    pub checked: Option<bool>,
    /// link/image/def
    pub href: String,
    pub title: Option<String>,
    pub tag: String,
    /// html
    pub block: bool,
    pub pre: bool,
    /// blockquote·list_item의 블록 자식
    pub children: Vec<Token>,
    /// heading·paragraph·text·strong·em·del·link·image의 인라인 자식(`None`이면 원본에서 `tokens`가 없다)
    pub tokens: Option<TokVec>,
    /// table
    pub header: Vec<TableCell>,
    pub rows: Vec<Vec<TableCell>>,
}

impl Token {
    pub fn new(ty: Ty, raw: impl Into<String>) -> Self {
        Self {
            ty,
            raw: raw.into(),
            text: String::new(),
            lang: None,
            depth: 0,
            ordered: false,
            start: None,
            loose: false,
            items: Vec::new(),
            task: false,
            checked: None,
            href: String::new(),
            title: None,
            tag: String::new(),
            block: false,
            pre: false,
            children: Vec::new(),
            tokens: None,
            header: Vec::new(),
            rows: Vec::new(),
        }
    }

    /// 인라인 자식의 복사본(렌더용).
    pub fn inline_tokens(&self) -> Vec<Token> {
        self.tokens.as_ref().map(|t| t.borrow().clone()).unwrap_or_default()
    }
}

/// 참조 링크 정의표.
pub type Links = HashMap<String, (String, Option<String>)>;

/// 문서 전체를 토큰화한다(원본 `marked.lexer`). `strict_del`이 참이면 앱이 쓰는 엄격한 취소선 규칙을 쓴다.
pub fn lex(src: &str, strict_del: bool) -> Vec<Token> {
    Lexer::new(strict_del).lex(src)
}

/// 블록·인라인 규칙의 정규식(전역 `OnceLock`)을 배경 스레드에서 미리 짓는다. 첫 메시지를 그릴 때 컴파일 비용(릴리스 약 17ms)이
/// 화면 스레드에 들면, 같은 태스크가 모는 첫 응답 스트림의 처리도 그만큼 밀린다.
pub fn warm_up() {
    let _ = std::thread::Builder::new().name("markdown-warmup".into()).spawn(|| {
        for strict_del in [true, false] {
            lex("# h\n\nwarm *a* **b** ~~c~~ `d` [e](f) <g@h.i>\n\n- j\n1. k\n\n> l\n\n```\nm\n```\n\n| n | o |\n|---|---|\n| p | q |\n", strict_del);
        }
    });
}
