//! GLM ZCode(`glm-zcode`) 전용 끝점·출처 헤더. 원본 `providers/anthropic.ts`의 `buildZCodeSourceHeaders`(254)·
//! `resolveGlmZcodeAnthropicBaseUrl`(1281)과 `utils/oauth/glm-zcode.ts`의 `GLM_ZCODE_ANTHROPIC_BASE_URL`.
//! 런타임 요청(`anthropic.rs`)과 모델 디스커버리(`gjc-session` 모델 관리자)가 같은 값을 쓴다.

/// 원본 `GLM_ZCODE_ANTHROPIC_BASE_URL`.
pub const GLM_ZCODE_ANTHROPIC_BASE_URL: &str = "https://api.z.ai/api/anthropic";
const DEFAULT_APP_VERSION: &str = "3.1.2";
const DEFAULT_RELEASE_CHANNEL: &str = "production";

/// 원본 `resolveGlmZcodeAnthropicBaseUrl`: `ZCODE_PLAN_ANTHROPIC_BASE_URL`이 사용자 정보·질의·조각 없는 https 주소일 때만 쓰고
/// (`normalizeAnthropicBaseUrl`: 끝 `/`·`/v1` 제거), 아니면 고정 주소다.
pub fn resolve_base_url() -> String {
    resolve_base_url_from(std::env::var("ZCODE_PLAN_ANTHROPIC_BASE_URL").ok().as_deref())
}

fn resolve_base_url_from(configured: Option<&str>) -> String {
    let Some(configured) = configured.map(str::trim).filter(|c| !c.is_empty()) else {
        return GLM_ZCODE_ANTHROPIC_BASE_URL.to_string();
    };
    if configured.chars().any(|c| c.is_control()) {
        return GLM_ZCODE_ANTHROPIC_BASE_URL.to_string();
    }
    let Ok(parsed) = reqwest::Url::parse(configured) else {
        return GLM_ZCODE_ANTHROPIC_BASE_URL.to_string();
    };
    if parsed.scheme() != "https"
        || parsed.host_str().is_none_or(str::is_empty)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return GLM_ZCODE_ANTHROPIC_BASE_URL.to_string();
    }
    // `new URL(...).toString()`은 경로 없는 주소에 `/`를 붙인다. 정규화가 다시 떼어 낸다.
    let text = parsed.to_string();
    let trimmed = text.trim_end_matches('/');
    let trimmed = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    if trimmed.is_empty() { GLM_ZCODE_ANTHROPIC_BASE_URL.to_string() } else { trimmed.to_string() }
}

/// 원본 `normalizePrintableHeaderValue`: 앞뒤 공백을 뗀 값이 출력 가능한 ASCII로만 되어 있으면 쓴다.
fn printable(value: Option<String>) -> Option<String> {
    let trimmed = value?.trim().to_string();
    (!trimmed.is_empty() && trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b))).then_some(trimmed)
}

/// Bun `Intl.DateTimeFormat().resolvedOptions().timeZone`(실측, gjc-0.20.0): `TZ`가 없으면 `/etc/localtime`이 가리키는 영역,
/// 비었거나 모르는 영역이면 `UTC`, 앞의 `:`는 뗀다. 영역 이름 확인은 `/usr/share/zoneinfo`의 파일로 근사한다.
fn timezone() -> Option<String> {
    let zoneinfo = std::path::Path::new("/usr/share/zoneinfo");
    let known = |name: &str| !name.is_empty() && !name.contains("..") && zoneinfo.join(name).is_file();
    match std::env::var("TZ") {
        Ok(tz) => {
            let name = tz.strip_prefix(':').unwrap_or(&tz);
            Some(if known(name) { name.to_string() } else { "UTC".to_string() })
        }
        Err(_) => {
            let target = std::fs::read_link("/etc/localtime").ok()?;
            let text = target.to_string_lossy();
            let name = text.split_once("zoneinfo/").map(|(_, rest)| rest.to_string())?;
            Some(if known(&name) { name } else { "UTC".to_string() })
        }
    }
}

/// 원본 `buildZCodeSourceHeaders`. 플랫폼·아키텍처는 Node 표기(`linux`·`x64`·`arm64`)다. 로캘은 원본(Bun 컴파일본)이 환경과
/// 무관하게 `en-US`를 낸다(실측: `LANG`·`LC_ALL`을 바꿔도 같다). OS 판은 `os.version()`(= `uname -v`)이다.
pub fn source_headers() -> Vec<(String, String)> {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    };
    let os_category = match platform {
        "darwin" => "macos",
        "win32" => "windows",
        _ => "linux",
    };
    let app_version = printable(Some(std::env::var("ZCODE_APP_VERSION").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_APP_VERSION.to_string())));
    let release_channel = printable(Some(std::env::var("ZCODE_RELEASE_CHANNEL").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).unwrap_or_else(|| DEFAULT_RELEASE_CHANNEL.to_string())));
    let os_version = printable(std::fs::read_to_string("/proc/sys/kernel/version").ok());
    let mut headers = vec![
        ("User-Agent".to_string(), format!("ZCode/{}", app_version.as_deref().unwrap_or("unknown"))),
        ("HTTP-Referer".to_string(), "https://zcode.z.ai".to_string()),
        ("X-Title".to_string(), "Z Code@electron".to_string()),
        ("X-Platform".to_string(), format!("{platform}-{arch}")),
        ("X-Client-Language".to_string(), "en-US".to_string()),
        ("X-Client-Timezone".to_string(), printable(timezone()).unwrap_or_else(|| "unknown".to_string())),
        ("X-Os-Category".to_string(), os_category.to_string()),
        ("X-ZCode-Agent".to_string(), "glm".to_string()),
    ];
    if let Some(v) = app_version {
        headers.push(("X-ZCode-App-Version".to_string(), v));
    }
    if let Some(v) = release_channel {
        headers.push(("X-Release-Channel".to_string(), v));
    }
    if let Some(v) = os_version {
        headers.push(("X-Os-Version".to_string(), v));
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 끝점은_https만_받고_정규화한다() {
        assert_eq!(resolve_base_url_from(None), GLM_ZCODE_ANTHROPIC_BASE_URL);
        assert_eq!(resolve_base_url_from(Some("  ")), GLM_ZCODE_ANTHROPIC_BASE_URL);
        assert_eq!(resolve_base_url_from(Some("http://127.0.0.1:9/x")), GLM_ZCODE_ANTHROPIC_BASE_URL);
        assert_eq!(resolve_base_url_from(Some("https://u:p@h.example/x")), GLM_ZCODE_ANTHROPIC_BASE_URL);
        assert_eq!(resolve_base_url_from(Some("https://h.example/x?q=1")), GLM_ZCODE_ANTHROPIC_BASE_URL);
        assert_eq!(resolve_base_url_from(Some("https://h.example/api/anthropic/v1/")), "https://h.example/api/anthropic");
        assert_eq!(resolve_base_url_from(Some("https://h.example")), "https://h.example");
        assert_eq!(resolve_base_url_from(Some("https://127.0.0.1:8443/a")), "https://127.0.0.1:8443/a");
    }

    #[test]
    fn 출처_헤더_순서와_고정값() {
        let h = source_headers();
        let names: Vec<&str> = h.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(&names[..8], ["User-Agent", "HTTP-Referer", "X-Title", "X-Platform", "X-Client-Language", "X-Client-Timezone", "X-Os-Category", "X-ZCode-Agent"]);
        assert!(h.iter().any(|(k, v)| k == "X-ZCode-Agent" && v == "glm"));
        assert!(printable(Some("한글".into())).is_none());
        assert_eq!(printable(Some(" a b ".into())).as_deref(), Some("a b"));
    }
}
