//! 원본 `session-import/redact.ts`: 가져오는 내용의 fail-closed 비밀값 마스킹.
//! 패턴은 보수적이다 — 오탐은 `[REDACTED]` 한 구간이지만 미탐은 새 세션에 자격 증명이 샌다.

use regex::Regex;
use std::sync::LazyLock;

pub const IMPORT_REDACTED_PLACEHOLDER: &str = "[REDACTED]";
/// 패턴이 바뀔 때 올린다. import provenance에 남는다.
pub const IMPORT_SANITIZER_VERSION: u64 = 2;

/// 원본 `UNSAFE_CONTROL` 문자류.
fn unsafe_control(c: char) -> bool {
    matches!(c as u32,
        0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f | 0x7f..=0x9f
        | 0x200b..=0x200f | 0x202a..=0x202e | 0x2060 | 0x2066..=0x2069 | 0xfeff)
}

static HEADER_CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\b(?:authorization|cookie|set-cookie)\b[ \t]*:[ \t]*)([^\r\n]*)").expect("regex")
});
static JSON_AUTHORIZATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)((?:\\?")authorization(?:\\?")\s*:\s*(?:\\?")?)([^",}\r\n]+)"#).expect("regex")
});
/// 원본 `secret-assignment` 대체가 매치 안에서 다시 찾는 구분자.
static SECRET_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(["']?\s*[:=]\s*)"#).expect("regex"));
static BEARER_HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)bearer\s+").expect("regex"));

struct Rule {
    id: &'static str,
    pattern: Regex,
}

/// 원본 `REDACTION_RULES`: ordered first-match-wins, 각 규칙은 매치 전체를 치환한다.
static RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let rule = |id: &'static str, pat: &str| Rule { id, pattern: Regex::new(pat).expect("regex") };
    vec![
        // PEM 개인키 블록(헤더~푸터).
        rule("pem-private-key", r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----"),
        // AWS access key id.
        rule("aws-access-key", r"(?:AKIA|ASIA|ABIA|ACCA)[0-9A-Z]{16}"),
        // GitHub 토큰(PAT, OAuth, server-to-server, refresh, fine-grained).
        rule("github-token", r"(?:ghp|gho|ghu|ghs|ghr|github_pat)_[A-Za-z0-9_]{20,}"),
        // Anthropic API 키.
        rule("anthropic-key", r"sk-ant-[A-Za-z0-9_-]{20,}"),
        // OpenAI 계열 키(project, service account, 레거시 sk-).
        rule("openai-key", r"sk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9]{20,}"),
        // Slack 토큰.
        rule("slack-token", r"xox[baprs]-[A-Za-z0-9-]{10,}"),
        // `crash/upstream/envelope.ts`가 credential-like로 거부하는 네 형태.
        rule("npm-token", r"npm_[A-Za-z0-9]{20,}"),
        rule("gitlab-token", r"glpat-[A-Za-z0-9_-]{20,}"),
        rule("stripe-key", r"(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}"),
        rule("huggingface-token", r"hf_[A-Za-z0-9]{20,}"),
        // Google API 키.
        rule("google-api-key", r"AIza[0-9A-Za-z_-]{35}"),
        // Authorization 텍스트 안의 Bearer 토큰.
        rule("bearer-token", r#"(?i)(authorization["'\s]*[:=]["'\s]*bearer\s+|bearer\s+)[A-Za-z0-9._~+/=-]{12,}"#),
        // JWT(base64url 세 구간, 가운데 구간 비무의미 아님).
        rule("jwt", r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}"),
        // 긴 hex 비밀값(64+ hex: 웹훅 시크릿·서명 키).
        rule("hex-secret", r"\b[0-9a-fA-F]{64,}\b"),
        // URL 안 basic-auth 자격(https://user:pass@host).
        rule("url-credential", r"(?i)([a-z][a-z0-9+.-]{0,15}://)[^/\s:@]{1,256}:[^/\s@]{1,256}@"),
        // 민감한 env/KEY 대입: OPENAI_API_KEY=..., token: ..., password = ...
        rule(
            "secret-assignment",
            r#"(?i)\b(?:[A-Za-z_][A-Za-z0-9_]*)?(?:api[_-]?key|secret|token|password|passwd|credential|client[_-]?secret|private[_-]?key|access[_-]?key|refresh[_-]?token|session[_-]?key)[A-Za-z0-9_]*\b(["']?\s*[:=]\s*)("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'|[^\s,;}&)]{4,})"#,
        ),
    ]
});

/// CSI 시퀀스 끝(원본 `csiSequenceEnd`). `j`는 `ESC [` 다음 바이트 위치.
fn csi_end(b: &[u8], mut j: usize) -> Option<usize> {
    while j < b.len() && (0x30..=0x3f).contains(&b[j]) {
        j += 1;
    }
    while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
        j += 1;
    }
    if j < b.len() && (0x40..=0x7e).contains(&b[j]) { Some(j + 1) } else { None }
}

/// OSC 시퀀스 끝(원본 `oscSequenceEnd`): BEL 또는 `ESC \`.
fn osc_end(b: &[u8], index: usize) -> Option<usize> {
    for j in index..b.len() {
        if b[j] == 0x07 {
            return Some(j + 1);
        }
        if b[j] == 0x1b && j + 1 < b.len() && b[j + 1] == 0x5c {
            return Some(j + 2);
        }
    }
    None
}

/// 원본 `stripImportedAnsiEscapes`: 선형 CSI/OSC 제거.
/// 지우는 구간은 모두 ASCII라 바이트 인덱스로 잘라도 UTF-8 경계가 안전하다.
fn strip_ansi_escapes(input: &str) -> String {
    if !input.contains('\u{1b}') {
        return input.to_string();
    }
    let b = input.as_bytes();
    let n = b.len();
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut from = 0usize;
    let mut i = 0usize;
    let mut osc_live = true;
    while i < n {
        let Some(esc) = b[i..].iter().position(|&c| c == 0x1b).map(|p| i + p) else { break };
        if esc + 1 >= n {
            break;
        }
        let kind = b[esc + 1];
        let mut end = None;
        if kind == 0x5b {
            end = csi_end(b, esc + 2);
        } else if kind == 0x5d && osc_live {
            end = osc_end(b, esc + 2);
        }
        // 이 접두부 뒤로 BEL·ST가 전혀 없으면 이후 OSC도 끝나지 않는다.
        if kind == 0x5d && end.is_none() {
            osc_live = false;
        }
        let Some(end) = end else {
            i = esc + 1;
            continue;
        };
        if esc > from {
            parts.push(&b[from..esc]);
        }
        from = end;
        i = end;
    }
    if from == 0 {
        return input.to_string();
    }
    let mut out = Vec::with_capacity(n);
    for p in parts {
        out.extend_from_slice(p);
    }
    if from < n {
        out.extend_from_slice(&b[from..]);
    }
    // 잘라낸 구간은 ASCII 이스케이프뿐이라 남은 바이트는 온전한 UTF-8이다.
    String::from_utf8_lossy(&out).into_owned()
}

/// 원본 `ImportRedactionResult`.
pub struct RedactionResult {
    pub value: String,
    pub redacted: usize,
    pub kinds: Vec<String>,
}

/// 원본 `redactImportedText`: 모든 자격 형태를 같은 자리표시자로 지운다.
pub fn redact_imported_text(input: &str) -> RedactionResult {
    let mut value = strip_ansi_escapes(input);
    value = value.chars().filter(|&c| !unsafe_control(c)).collect();
    let mut redacted = 0usize;
    let mut kinds = std::collections::BTreeSet::new();

    value = HEADER_CREDENTIAL
        .replace_all(&value, |caps: &regex::Captures| {
            let raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if raw.trim().is_empty() {
                return caps.get(0).map(|m| m.as_str().to_string()).unwrap_or_default();
            }
            redacted += 1;
            kinds.insert("credential-header".to_string());
            format!("{}{IMPORT_REDACTED_PLACEHOLDER}", &caps[1])
        })
        .into_owned();
    value = JSON_AUTHORIZATION
        .replace_all(&value, |caps: &regex::Captures| {
            let raw = caps.get(2).map(|m| m.as_str()).unwrap_or("");
            if raw.trim().is_empty() {
                return caps.get(0).map(|m| m.as_str().to_string()).unwrap_or_default();
            }
            redacted += 1;
            kinds.insert("authorization-json".to_string());
            format!("{}{IMPORT_REDACTED_PLACEHOLDER}", &caps[1])
        })
        .into_owned();

    for rule in RULES.iter() {
        value = rule
            .pattern
            .replace_all(&value, |caps: &regex::Captures| {
                let m = caps.get(0).map(|x| x.as_str()).unwrap_or("");
                redacted += 1;
                kinds.insert(rule.id.to_string());
                match rule.id {
                    // 스킴은 남긴다; 매치는 `@`에서 끝나므로 호스트는 산다.
                    "url-credential" => match m.find("://") {
                        Some(i) => format!("{}{}@", &m[..i + 3], IMPORT_REDACTED_PLACEHOLDER),
                        None => IMPORT_REDACTED_PLACEHOLDER.to_string(),
                    },
                    "secret-assignment" => match SECRET_SEP.find(m) {
                        Some(sep) => format!("{}{}", &m[..sep.end()], IMPORT_REDACTED_PLACEHOLDER),
                        None => IMPORT_REDACTED_PLACEHOLDER.to_string(),
                    },
                    "bearer-token" => match BEARER_HEAD.find(m) {
                        Some(b) => format!("{}{}", &m[..b.end()], IMPORT_REDACTED_PLACEHOLDER),
                        None => IMPORT_REDACTED_PLACEHOLDER.to_string(),
                    },
                    _ => IMPORT_REDACTED_PLACEHOLDER.to_string(),
                }
            })
            .into_owned();
    }
    RedactionResult { value, redacted, kinds: kinds.into_iter().collect() }
}
