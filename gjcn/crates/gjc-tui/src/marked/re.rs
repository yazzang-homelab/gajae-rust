//! fancy-regex 얇은 감싸개. JS의 `exec`(처음 일치, 위치 지정 일치)에 대응한다.

use fancy_regex::{Regex, RegexBuilder};

pub type Captures<'t> = fancy_regex::Captures<'t, str>;

pub struct Re(Regex);

/// JS `\s` 집합(공백·줄끝 문자). 규칙 변환기와 같은 집합이다.
pub const WS: &str = "\\t\\n\\x0b\\x0c\\r \\x{a0}\\x{1680}\\x{2000}-\\x{200a}\\x{2028}\\x{2029}\\x{202f}\\x{205f}\\x{3000}\\x{feff}";

impl Re {
    pub fn new(src: &str) -> Self {
        let re = RegexBuilder::new(src)
            .backtrack_limit(50_000_000)
            .delegate_size_limit(64 << 20)
            .delegate_dfa_size_limit(64 << 20)
            .build()
            .unwrap_or_else(|e| panic!("정규식 컴파일 실패: {e}\n{src}"));
        Self(re)
    }

    pub fn exec<'t>(&self, s: &'t str) -> Option<Captures<'t>> {
        self.0.captures(s).ok().flatten()
    }

    /// 전역 정규식의 `lastIndex` 지정 실행(앞쪽 문맥은 룩비하인드가 본다).
    pub fn exec_at<'t>(&self, s: &'t str, pos: usize) -> Option<Captures<'t>> {
        self.0.captures_from_pos(s, pos).ok().flatten()
    }

    pub fn test(&self, s: &str) -> bool {
        self.0.is_match(s).unwrap_or(false)
    }
}

/// 캡처 그룹 `i`의 문자열(일치하지 않았으면 `None`).
pub fn g<'t>(c: &Captures<'t>, i: usize) -> Option<&'t str> {
    c.get(i).map(|m| m.as_str())
}

/// 캡처 그룹 `i`의 문자열, 없으면 빈 문자열(JS에서 `cap[i] || ''`).
pub fn gs<'t>(c: &Captures<'t>, i: usize) -> &'t str {
    g(c, i).unwrap_or("")
}

/// 전체 일치.
pub fn g0<'t>(c: &Captures<'t>) -> &'t str {
    c.get(0).map(|m| m.as_str()).unwrap_or("")
}
