//! 복사 주석(원본 `utils.ts`의 `CopyRowAnnotation`·`retainCopyAnnotations`·`annotateCopyRow`·`extractCopyRowAnnotation`·
//! `splitCopyAnnotations`): 마우스로 고른 글을 클립보드에 옮길 때 그린 글 대신 마크다운 원문을 쓰도록 렌더러가 줄마다 붙이는
//! 폭 없는 APC 메타데이터다.
//!
//! 마우스 복사를 켠 화면이 하나라도 돌 때만 붙인다(프로세스 공통 스위치). 꺼져 있으면 렌더 결과는 바이트 그대로다.
//! 터미널에는 닿지 않는다: 쓰기 출구(`Tui::write_terminal`)가 [`crate::component::strip_copy_apcs`]로 지운다.
//! 표지에는 프로세스만 아는 난수(`nonce`)가 들어 있어 모델·도구 글이 같은 바이트를 흉내 내도 주석으로 읽히지 않는다.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

use crate::utils::visible_width;

const ROW_PREFIX: &str = "\x1b_AGJC_COPY:";
const ORIGIN_PREFIX: &str = "\x1b_AGJC_COPY_ORIGIN:";
const ST: &str = "\x1b\\";

/// 렌더러가 줄 하나에 붙이는 의미 정보(원본 `CopyRowAnnotation`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyRowAnnotation {
    /// 문서 안 최상위 토큰 번호.
    pub token: usize,
    /// 토큰 종류(`paragraph`·`code`·`list`·`table`…).
    pub kind: String,
    /// 이 줄에 해당하는 원문 조각(토큰 전체가 아니다).
    pub source: String,
    /// 토큰의 마지막 줄에만: 토큰 전체 원문(`raw`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_source: Option<String>,
    /// 토큰이 그린 줄 가운데 이 줄의 자리.
    pub token_row: usize,
    /// 토큰의 마지막 줄에만: 토큰이 그린 줄 수.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_rows: Option<usize>,
    /// `source`가 코드 줄의 원문 조각이다.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub original_code: bool,
    /// 앞줄에서 이어진 줄이면 줄바꿈 대신 넣을 글(줄바꿈이 지운 공백).
    pub join_gap: String,
    pub content_start: usize,
    pub content_end: usize,
    /// 앞줄의 줄바꿈 이음인가.
    pub continuation: bool,
    /// 내용 앞의 장식 열 수(코드 들여쓰기·인용 테두리).
    pub prefix_columns: usize,
    /// 코드 블록 울타리 줄(```)인가.
    pub fence: bool,
    pub quote_depth: usize,
    /// 표 줄의 칸별 열 범위(`[]`는 테두리 줄).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ranges: Option<Vec<[usize; 2]>>,
    /// 칸 줄바꿈으로 이어진 표 줄의 칸별 지운 글.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_gaps: Option<Vec<String>>,
}

/// 줄에서 읽은 주석.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CopyRow {
    /// 주석 표지를 뺀 줄.
    pub line: String,
    pub source_id: String,
    pub annotation: CopyRowAnnotation,
    /// 내용이 시작하는 보이는 열(감싼 컴포넌트가 앞에 붙인 열 수).
    pub origin_column: usize,
}

static RETAINERS: AtomicUsize = AtomicUsize::new(0);

/// 복사 주석을 켜 둔다. 돌려준 값을 버리면 다시 끈다(원본 `retainCopyAnnotations`의 해제 함수).
#[must_use]
pub struct CopyAnnotationGuard(());

impl Drop for CopyAnnotationGuard {
    fn drop(&mut self) {
        RETAINERS.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn retain_copy_annotations() -> CopyAnnotationGuard {
    RETAINERS.fetch_add(1, Ordering::SeqCst);
    CopyAnnotationGuard(())
}

/// 원본 `copyAnnotationsEnabled`.
pub fn copy_annotations_enabled() -> bool {
    RETAINERS.load(Ordering::SeqCst) > 0
}

/// 프로세스만 아는 표지 난수.
fn nonce() -> &'static str {
    static NONCE: OnceLock<String> = OnceLock::new();
    NONCE.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let mut out = String::new();
        for salt in 0..2u64 {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u64(salt);
            h.write_u32(std::process::id());
            h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
            out.push_str(&format!("{:016x}", h.finish()));
        }
        out
    })
}

/// 원본 `annotateCopyOrigin`: 내용이 시작하는 자리에 폭 없는 표지를 둔다(감싼 컴포넌트가 앞에 붙인 열을 잴 수 있게).
pub fn annotate_copy_origin(line: &str) -> String {
    format!("{ORIGIN_PREFIX}{}{ST}{line}", nonce())
}

/// 원본 `annotateCopyRow`: 줄의 보이는 내용 뒤에 주석을 붙인다.
pub fn annotate_copy_row(line: &str, source_id: &str, annotation: &CopyRowAnnotation) -> String {
    // serde_json은 제어 문자를 `\u001b`처럼 쓰므로 본문에 ESC가 들어가지 않는다(APC 끝 표지와 섞이지 않는다).
    let payload = serde_json::to_string(annotation).unwrap_or_default();
    format!("{line}{ROW_PREFIX}{}:{source_id}:{payload}{ST}", nonce())
}

/// `line`에서 `prefix`로 시작하는 APC를 차례로 찾는다: (시작, 끝(ST 다음), 본문).
fn find_apcs<'a>(line: &'a str, prefix: &str) -> Vec<(usize, usize, &'a str)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = line[from..].find(prefix) {
        let start = from + i;
        let body_start = start + prefix.len();
        let Some(j) = line[body_start..].find('\x1b') else { break };
        let body_end = body_start + j;
        if !line[body_end..].starts_with(ST) {
            from = body_end;
            continue;
        }
        out.push((start, body_end + ST.len(), &line[body_start..body_end]));
        from = body_end + ST.len();
    }
    out
}

/// `ranges`의 구간을 지운다.
fn remove_ranges(line: &str, ranges: &[(usize, usize)]) -> String {
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    for &(s, e) in ranges {
        out.push_str(&line[at..s]);
        at = e;
    }
    out.push_str(&line[at..]);
    out
}

/// 행 주석 APC를 찾는다(`_AGJC_COPY_ORIGIN:`처럼 접두가 겹치는 다른 표지는 거른다).
fn row_apcs(line: &str) -> Vec<(usize, usize, &str)> {
    find_apcs(line, ROW_PREFIX)
}

/// 원본 `extractCopyRowAnnotation`: 이 줄에 붙은 주석을 읽는다. 난수가 다르거나 모양이 틀린 주석은 무시한다.
pub fn extract_copy_row_annotation(line: &str) -> Option<CopyRow> {
    if !line.contains("\x1b_AGJC_COPY") {
        return None;
    }
    let nonce = nonce();
    let origins = find_apcs(line, ORIGIN_PREFIX);
    let origin_column = origins.iter().find(|(_, _, body)| *body == nonce).map(|(s, _, _)| visible_width(&line[..*s]));
    let origin_ranges: Vec<(usize, usize)> = origins.iter().map(|(s, e, _)| (*s, *e)).collect();
    let without_origin = remove_ranges(line, &origin_ranges);
    let rows = row_apcs(&without_origin);
    let mut found: Option<(String, CopyRowAnnotation)> = None;
    for (_, _, body) in &rows {
        if found.is_some() {
            break;
        }
        let mut parts = body.splitn(3, ':');
        let (Some(n), Some(source_id), Some(payload)) = (parts.next(), parts.next(), parts.next()) else { continue };
        if n != nonce || source_id.is_empty() {
            continue;
        }
        let Ok(annotation) = serde_json::from_str::<CopyRowAnnotation>(payload) else { continue };
        if !valid(&annotation) {
            continue;
        }
        found = Some((source_id.to_string(), annotation));
    }
    let (source_id, annotation) = found?;
    let row_ranges: Vec<(usize, usize)> = rows.iter().map(|(s, e, _)| (*s, *e)).collect();
    Some(CopyRow { line: remove_ranges(&without_origin, &row_ranges), source_id, annotation, origin_column: origin_column.unwrap_or(0) })
}

/// 원본의 주석 모양 검사(종류 목록·행 번호·열 범위).
fn valid(a: &CopyRowAnnotation) -> bool {
    const KINDS: [&str; 11] = ["heading", "paragraph", "code", "list", "table", "blockquote", "hr", "html", "space", "text", "def"];
    KINDS.contains(&a.kind.as_str())
        && a.token_rows.is_none_or(|rows| a.token_row < rows)
        && a.content_end >= a.content_start
        && a.ranges.as_ref().is_none_or(|ranges| ranges.iter().all(|[s, e]| e >= s))
}

/// [`split_copy_annotations`]의 결과.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SplitCopy {
    /// 모든 복사 APC(내용 시작 표지·행 주석)를 뺀 줄.
    pub line: String,
    /// 이 프로세스가 붙인 내용 시작 표지(없으면 빈 글).
    pub origin: String,
    pub origin_column: usize,
    /// 떼어 낸 행 주석(그대로 줄 끝에 다시 붙인다).
    pub rows: String,
}

/// 원본 `splitCopyAnnotations`: 선택을 칠하기 전에 복사 APC를 뜻풀이 없이 그대로 떼어 낸다. 칠한 줄에 다시 붙이면 다음 복사가 읽는다.
pub fn split_copy_annotations(line: &str) -> SplitCopy {
    if !line.contains("\x1b_AGJC_COPY") {
        return SplitCopy { line: line.to_string(), ..Default::default() };
    }
    let nonce = nonce();
    let origins = find_apcs(line, ORIGIN_PREFIX);
    let (origin, origin_column) = origins.iter().find(|(_, _, body)| *body == nonce).map_or((String::new(), 0), |(s, e, _)| (line[*s..*e].to_string(), visible_width(&line[..*s])));
    let without_origin = remove_ranges(line, &origins.iter().map(|(s, e, _)| (*s, *e)).collect::<Vec<_>>());
    let rows = row_apcs(&without_origin);
    let detached: String = rows.iter().map(|(s, e, _)| &without_origin[*s..*e]).collect();
    let clean = remove_ranges(&without_origin, &rows.iter().map(|(s, e, _)| (*s, *e)).collect::<Vec<_>>());
    SplitCopy { line: clean, origin, origin_column, rows: detached }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CopyRowAnnotation {
        CopyRowAnnotation { token: 2, kind: "paragraph".into(), source: "a: b".into(), token_source: Some("**a**: b\n".into()), token_row: 0, token_rows: Some(1), content_end: 4, ..Default::default() }
    }

    #[test]
    fn roundtrip_reads_origin_column_and_strips_markers() {
        let line = format!("> {}", annotate_copy_row(&annotate_copy_origin("a: b"), "md1", &sample()));
        let row = extract_copy_row_annotation(&line).unwrap();
        assert_eq!(row.line, "> a: b");
        assert_eq!(row.source_id, "md1");
        assert_eq!(row.origin_column, 2);
        assert_eq!(row.annotation, sample());
        assert_eq!(visible_width(&line), 6, "주석은 폭이 없다");
        assert_eq!(crate::component::strip_copy_apcs(&line), "> a: b");
    }

    #[test]
    fn forged_nonce_and_bad_shapes_are_ignored() {
        let payload = serde_json::to_string(&sample()).unwrap();
        assert_eq!(extract_copy_row_annotation(&format!("x\x1b_AGJC_COPY:forged:md1:{payload}\x1b\\")), None);
        let mut bad = sample();
        bad.kind = "evil".into();
        assert_eq!(extract_copy_row_annotation(&annotate_copy_row("x", "md1", &bad)), None);
        bad = sample();
        bad.token_row = 3;
        assert_eq!(extract_copy_row_annotation(&annotate_copy_row("x", "md1", &bad)), None);
    }

    #[test]
    fn split_detaches_markers_for_reattachment() {
        let line = format!("> {}", annotate_copy_row(&annotate_copy_origin("hello"), "md1", &sample()));
        let split = split_copy_annotations(&line);
        assert_eq!(split.line, "> hello");
        assert_eq!(split.origin_column, 2);
        let rebuilt = format!("> {}hello{}", split.origin, split.rows);
        assert_eq!(extract_copy_row_annotation(&rebuilt).unwrap().origin_column, 2);
        assert_eq!(extract_copy_row_annotation(&rebuilt).unwrap().annotation, sample());
        // 다른 프로세스의 내용 시작 표지는 지우기만 하고 되살리지 않는다.
        let forged = split_copy_annotations("\x1b_AGJC_COPY_ORIGIN:forged\x1b\\x");
        assert_eq!((forged.line.as_str(), forged.origin.as_str()), ("x", ""));
    }
}
