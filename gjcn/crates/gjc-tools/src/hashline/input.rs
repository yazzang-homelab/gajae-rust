//! hashline 입력 분할: `§PATH` 머리 단위 섹션으로 나눈다. 원본 `hashline/input.ts`.

use std::path::Path;

use super::{
    ABORT_MARKER, BEGIN_PATCH_MARKER, END_PATCH_MARKER, HL_FILE_PREFIX, HL_OP_INSERT_AFTER, HL_OP_INSERT_BEFORE, HL_OP_REPLACE, js_trim,
    js_trim_end, json_string, slice_utf16_prefix,
};

/// 한 파일에 대한 패치 섹션.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub path: String,
    pub diff: String,
}

/// JS `split(/\r?\n/)`.
pub(crate) fn split_lines(s: &str) -> Vec<&str> {
    s.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

fn unquote(p: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = p.strip_prefix(q).and_then(|r| r.strip_suffix(q)) {
            return inner;
        }
    }
    p
}

/// 따옴표를 벗기고, cwd 안의 절대 경로는 상대 경로로 바꾼다.
fn normalize_path(raw: &str, cwd: Option<&Path>) -> String {
    let unquoted = unquote(js_trim(raw));
    let Some(cwd) = cwd else { return unquoted.to_string() };
    let p = Path::new(unquoted);
    if !p.is_absolute() {
        return unquoted.to_string();
    }
    match p.strip_prefix(cwd) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => unquoted.to_string(),
    }
}

fn empty_header_error() -> String {
    format!("Input header \"{HL_FILE_PREFIX}\" is empty; provide a file path.")
}

/// 머리 줄이면 경로, 아니면 `None`. 빈 머리는 오류.
fn parse_header_line(line: &str, cwd: Option<&Path>) -> Result<Option<String>, String> {
    let trimmed = js_trim_end(line);
    if !trimmed.starts_with(HL_FILE_PREFIX) {
        return Ok(None);
    }
    // `§§PATH` 같은 표식 반복도 같은 파일로 보낸다.
    let rest = trimmed.trim_start_matches(HL_FILE_PREFIX);
    if js_trim(rest).is_empty() {
        return Err(empty_header_error());
    }
    let parsed = normalize_path(rest, cwd);
    if parsed.is_empty() {
        return Err(empty_header_error());
    }
    Ok(Some(parsed))
}

fn is_patch_envelope_marker(line: &str) -> bool {
    let t = js_trim_end(line);
    t == BEGIN_PATCH_MARKER || t == END_PATCH_MARKER
}

fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

fn strip_leading_blank_lines(input: &str) -> String {
    let stripped = strip_bom(input);
    let lines: Vec<&str> = stripped.split('\n').collect();
    let mut start = 0usize;
    while let Some(raw) = lines.get(start) {
        let head = raw.strip_suffix('\r').unwrap_or(raw);
        if js_trim(head).is_empty() || js_trim_end(head) == BEGIN_PATCH_MARKER {
            start += 1;
            continue;
        }
        break;
    }
    lines.get(start..).unwrap_or_default().join("\n")
}

/// 입력에 `«`, `»`, `≔`로 시작하는 줄이 있는지.
pub fn contains_recognizable_hashlines(input: &str) -> bool {
    split_lines(input).iter().any(|l| l.starts_with([HL_OP_INSERT_BEFORE, HL_OP_INSERT_AFTER, HL_OP_REPLACE]))
}

fn normalize_fallback_input(input: &str, cwd: Option<&Path>, path: Option<&str>) -> Result<String, String> {
    let stripped = strip_bom(input);
    for l in split_lines(stripped) {
        if parse_header_line(l, cwd)?.is_some() {
            return Ok(input.to_string());
        }
    }
    let Some(path) = path.filter(|p| !p.is_empty()) else { return Ok(input.to_string()) };
    if !contains_recognizable_hashlines(input) {
        return Ok(input.to_string());
    }
    let fallback = normalize_path(path, cwd);
    if fallback.is_empty() {
        return Ok(input.to_string());
    }
    Ok(format!("{HL_FILE_PREFIX}{fallback}\n{input}"))
}

/// 입력을 파일 섹션으로 나눈다(원본 `splitHashlineInputs`). `path`는 머리가 없을 때 쓰는 대체 경로다.
pub fn split_hashline_inputs(input: &str, cwd: Option<&Path>, path: Option<&str>) -> Result<Vec<Section>, String> {
    let stripped = strip_leading_blank_lines(&normalize_fallback_input(input, cwd, path)?);
    let lines = split_lines(&stripped);
    let first_line = lines.first().copied().unwrap_or("");
    if parse_header_line(first_line, cwd)?.is_none() {
        let preview = json_string(slice_utf16_prefix(first_line, 120));
        return Err(format!(
            "input must begin with \"{HL_FILE_PREFIX}PATH\" on the first non-blank line; got: {preview}. Example: \"{HL_FILE_PREFIX}src/foo.ts\" then edit ops."
        ));
    }

    let mut sections: Vec<Section> = Vec::new();
    let mut current_path = String::new();
    let mut current_lines: Vec<&str> = Vec::new();

    fn flush(sections: &mut Vec<Section>, current_path: &str, current_lines: &mut Vec<&str>) {
        if current_path.is_empty() {
            return;
        }
        if current_lines.iter().any(|l| !js_trim(l).is_empty()) {
            sections.push(Section { path: current_path.to_string(), diff: current_lines.join("\n") });
        }
        current_lines.clear();
    }

    for line in lines {
        let t = js_trim_end(line);
        if t == END_PATCH_MARKER || t == ABORT_MARKER {
            break;
        }
        if is_patch_envelope_marker(line) {
            continue;
        }
        match parse_header_line(line, cwd)? {
            Some(header) => {
                flush(&mut sections, &current_path, &mut current_lines);
                current_path = header;
                current_lines.clear();
            }
            None => current_lines.push(line),
        }
    }
    flush(&mut sections, &current_path, &mut current_lines);
    Ok(sections)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(input: &str) -> Result<Vec<Section>, String> {
        split_hashline_inputs(input, None, None)
    }

    #[test]
    fn splits_sections_and_merges_nothing_itself() {
        let s = split("\n§a.txt\n≔1ab\nx\n§\"b c.txt\"\n»2cd\ny\n").unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!((s[0].path.as_str(), s[0].diff.as_str()), ("a.txt", "≔1ab\nx"));
        assert_eq!(s[1].path, "b c.txt");
    }

    #[test]
    fn missing_header_is_rejected_with_preview() {
        let e = split("≔1ab\nx").unwrap_err();
        assert_eq!(e, "input must begin with \"§PATH\" on the first non-blank line; got: \"≔1ab\". Example: \"§src/foo.ts\" then edit ops.");
        assert_eq!(split("§\n").unwrap_err(), "Input header \"§\" is empty; provide a file path.");
    }

    #[test]
    fn fallback_path_is_used_when_header_missing() {
        let s = split_hashline_inputs("≔1ab\nx", None, Some("f.txt")).unwrap();
        assert_eq!(s, vec![Section { path: "f.txt".into(), diff: "≔1ab\nx".into() }]);
    }

    #[test]
    fn envelope_markers_and_abort_end_input() {
        let s = split("*** Begin Patch\n§a\n≔1ab\nx\n*** End Patch\n§b\n≔1ab").unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].diff, "≔1ab\nx");
    }

    #[test]
    fn absolute_path_inside_cwd_becomes_relative() {
        let s = split_hashline_inputs("§/w/src/a.rs\n≔1ab", Some(Path::new("/w")), None).unwrap();
        assert_eq!(s[0].path, "src/a.rs");
        let s = split_hashline_inputs("§/other/a.rs\n≔1ab", Some(Path::new("/w")), None).unwrap();
        assert_eq!(s[0].path, "/other/a.rs");
    }
}
