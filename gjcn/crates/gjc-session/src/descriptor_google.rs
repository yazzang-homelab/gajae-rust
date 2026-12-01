//! 원본 `utils/discovery/antigravity.ts`의 `fetchAntigravityDiscoveryModels`와 `provider-models/google.ts`의
//! `googleAntigravityModelManagerOptions`·`googleGeminiCliModelManagerOptions`(특수 공급자 google-antigravity·google-gemini-cli 발견).
//! 레지스트리 쪽 키·프로젝트 풀이(`extractGoogleOAuthToken`·`resolveGoogleOAuthProjectId`)도 여기 둔다.

use crate::catalog;
use crate::model_json::{ModelObj, num};
use crate::model_manager::{Http, cost_obj, locale_compare, obj, st};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::time::{Duration, Instant};

pub const PROVIDERS: [&str; 2] = ["google-antigravity", "google-gemini-cli"];

const DEFAULT_ANTIGRAVITY_DISCOVERY_ENDPOINTS: [&str; 2] = ["https://daily-cloudcode-pa.googleapis.com", "https://daily-cloudcode-pa.sandbox.googleapis.com"];
const FETCH_AVAILABLE_MODELS_PATH: &str = "/v1internal:fetchAvailableModels";
/// 원본 `CLOUD_CODE_ASSIST_ENDPOINT`(google-gemini-cli 발견 기본 주소).
const CLOUD_CODE_ASSIST_ENDPOINT: &str = "https://cloudcode-pa.googleapis.com";
const DEFAULT_CONTEXT_WINDOW: i64 = 200_000;
const DEFAULT_MAX_TOKENS: i64 = 64_000;
const DENYLIST: [&str; 5] = ["chat_20706", "chat_23310", "gemini-2.5-flash-thinking", "gemini-3-pro-low", "gemini-2.5-pro"];
/// 원본 `AbortSignal.timeout(5_000)`: 모든 끝점 시도가 한 기한을 나눠 쓴다.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// 원본 `getAntigravityUserAgent`(요청에 싣는 UA, `discoveryUserAgent`).
pub fn antigravity_user_agent() -> String {
    crate::usage_fetch::antigravity_user_agent()
}

/// 원본 `getAntigravityDiscoveryUserAgent`: 출처 지문의 `discoveryIdentity`. 환경 재정의가 있으면 Antigravity UA, 없으면 Gemini CLI UA.
pub fn discovery_identity() -> String {
    if std::env::var("PI_AI_ANTIGRAVITY_USER_AGENT").is_ok_and(|v| !v.is_empty()) { antigravity_user_agent() } else { crate::usage_fetch::gemini_cli_user_agent() }
}

/// 원본 `extractGoogleOAuthToken`: 저장 OAuth 값(JSON `{"token":…}`)의 토큰. `token` 키가 있는데 문자열이 아니거나 비면 없음,
/// JSON이 아니거나 `token` 키가 없으면 값 그대로.
pub fn extract_oauth_token(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(value)
        && let Some(token) = parsed.get("token")
    {
        let token = token.as_str()?.trim();
        return (!token.is_empty()).then(|| token.to_string());
    }
    Some(value.to_string())
}

/// 원본 `extractGoogleOAuthProjectId`: 값의 `token`이 고른 토큰과 같을 때만 `projectId`(없으면 `project_id`).
fn configured_project_id(value: &str, token: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(value).ok()?;
    if parsed.get("token").and_then(Value::as_str).map(str::trim) != Some(token) {
        return None;
    }
    let project = match parsed.get("projectId") {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => parsed.get("project_id").and_then(Value::as_str),
    }?;
    let project = project.trim();
    (!project.is_empty()).then(|| project.to_string())
}

/// 원본 `resolveGoogleOAuthProjectId`. `oauth_rows`는 공급자의 OAuth 저장 행 자료(`access`·`projectId`), `effective_oauth`는
/// 실효 자격이 OAuth인지다. 세션 고정 선택(`resolveEffectiveCredentialSelector`)은 고른 행의 토큰이 곧 엿본 토큰이므로,
/// 같은 토큰을 가진 행들로 판단하는 아래 갈래와 결과가 같다(같은 토큰의 행이 프로젝트를 달리 가질 때만 다르다).
pub fn resolve_project_id(raw_value: &str, token: &str, effective_oauth: bool, oauth_rows: &[&Value]) -> Option<String> {
    let configured = configured_project_id(raw_value, token);
    if !effective_oauth {
        return configured;
    }
    let matching: Vec<&&Value> = oauth_rows.iter().filter(|c| c.get("access").and_then(Value::as_str) == Some(token)).collect();
    if matching.is_empty() {
        return configured;
    }
    let project_of = |c: &Value| c.get("projectId").and_then(Value::as_str).map(str::trim).unwrap_or_default().to_string();
    let first = project_of(matching[0]);
    if matching.iter().any(|c| project_of(c) != first) {
        return configured;
    }
    if first.is_empty() { configured } else { Some(first) }
}

fn trim_trailing_slashes(v: &str) -> &str {
    v.trim_end_matches('/')
}

/// 원본 `toPositiveNumber`: 유한한 양수만, 아니면 기본값.
fn positive(v: Option<&Value>, fallback: i64) -> Value {
    match v {
        Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite() && f > 0.0) => num(n.as_f64().unwrap_or_default()),
        _ => Value::from(fallback),
    }
}

/// 원본 zod 스키마의 `preprocess`: 형이 맞지 않는 필드는 없는 것으로 본다.
fn field<'a>(m: &'a Map<String, Value>, k: &str, want: fn(&Value) -> bool) -> Option<&'a Value> {
    m.get(k).filter(|v| want(v))
}

/// 응답의 모델 항목(id, 필드)과 `agentModelSorts`가 노출한 id.
type ParsedResponse = (Vec<(String, Map<String, Value>)>, Vec<String>);

/// 원본 `parseAntigravityDiscoveryResponse` → 모델 맵과 노출 id 집합. 본문이 객체가 아니면 실패.
fn parse_response(payload: &Value) -> Option<ParsedResponse> {
    let root = payload.as_object()?;
    let models = match root.get("models") {
        Some(Value::Object(m)) => m.iter().filter_map(|(id, v)| v.as_object().map(|o| (id.clone(), o.clone()))).collect(),
        _ => Vec::new(),
    };
    let mut surfaced = Vec::new();
    if let Some(Value::Array(sorts)) = root.get("agentModelSorts") {
        for sort in sorts.iter().filter_map(Value::as_object) {
            let Some(Value::Array(groups)) = sort.get("groups") else { continue };
            for group in groups.iter().filter_map(Value::as_object) {
                let Some(Value::Array(ids)) = group.get("modelIds") else { continue };
                surfaced.extend(ids.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
    }
    Some((models, surfaced))
}

/// 원본 `fetchAntigravityDiscoveryModels`. 끝점마다 POST하고, 실패·비정상 상태·잘못된 본문은 다음 끝점으로 넘어간다.
/// 모든 끝점이 실패하면 `None`, 응답은 됐지만 쓸 모델이 없으면 빈 목록이다.
pub fn fetch_discovery_models(http: &dyn Http, token: &str, endpoint: Option<&str>, project: Option<&str>, user_agent: &str, target_provider: &str) -> Option<Vec<ModelObj>> {
    let endpoints: Vec<String> = match endpoint {
        Some(e) => vec![trim_trailing_slashes(e).to_string()],
        None => DEFAULT_ANTIGRAVITY_DISCOVERY_ENDPOINTS.iter().map(|e| trim_trailing_slashes(e).to_string()).collect(),
    };
    let mut body = Map::new();
    if let Some(p) = project.filter(|p| !p.is_empty()) {
        body.insert("project".into(), Value::from(p));
    }
    let body = Value::Object(body).to_string();
    let headers = [("Authorization".to_string(), format!("Bearer {token}")), ("Content-Type".to_string(), "application/json".to_string()), ("User-Agent".to_string(), user_agent.to_string())];
    let deadline = Instant::now() + DISCOVERY_TIMEOUT;
    for endpoint in endpoints {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            continue;
        }
        let Ok(resp) = http.post(&format!("{endpoint}{FETCH_AVAILABLE_MODELS_PATH}"), &headers, body.as_bytes(), remaining, None) else { continue };
        if !(200..300).contains(&resp.status) {
            continue;
        }
        let Ok(payload) = serde_json::from_slice::<Value>(&resp.body) else { continue };
        let Some((entries, surfaced)) = parse_response(&payload) else { continue };
        let mut models: Vec<ModelObj> = Vec::new();
        for (id, model) in &entries {
            let flag = |k: &str| field(model, k, Value::is_boolean).and_then(Value::as_bool);
            let dropped = DENYLIST.contains(&id.as_str())
                || catalog::is_retired(target_provider, id)
                || flag("disabled") == Some(true)
                || (flag("isInternal") == Some(true) && !surfaced.contains(id));
            if dropped {
                continue;
            }
            let display = field(model, "displayName", Value::is_string).and_then(Value::as_str).filter(|n| !n.is_empty());
            let input: Vec<&str> = if flag("supportsImages") == Some(true) { vec!["text", "image"] } else { vec!["text"] };
            models.push(obj(vec![
                ("id", Value::from(id.as_str())),
                ("name", Value::from(display.map_or_else(|| id.clone(), |n| format!("{n} (Antigravity)")))),
                ("api", Value::from("google-gemini-cli")),
                ("provider", Value::from("google-antigravity")),
                ("baseUrl", Value::from(endpoint.as_str())),
                ("reasoning", Value::Bool(flag("supportsThinking") == Some(true))),
                ("input", serde_json::json!(input)),
                ("cost", cost_obj(0.0, 0.0, 0.0, 0.0)),
                ("contextWindow", positive(field(model, "maxTokens", Value::is_number), DEFAULT_CONTEXT_WINDOW)),
                ("maxTokens", positive(field(model, "maxOutputTokens", Value::is_number), DEFAULT_MAX_TOKENS)),
            ]));
        }
        models.sort_by(|a, b| match locale_compare(st(a, "name"), st(b, "name")) {
            Ordering::Equal => locale_compare(st(a, "id"), st(b, "id")),
            o => o,
        });
        return Some(models);
    }
    None
}

/// 원본 `googleAntigravityModelManagerOptions`/`googleGeminiCliModelManagerOptions`의 `fetchDynamicModels`.
/// gemini-cli는 주소가 없으면 Cloud Code Assist 기본 주소를 쓰고, 찾은 모델을 자기 공급자·그 주소(다듬지 않은 값)로 바꾼다.
pub fn fetch_models(http: &dyn Http, provider: &str, token: &str, endpoint: Option<&str>, project: Option<&str>) -> Option<Vec<ModelObj>> {
    let ua = antigravity_user_agent();
    if provider == "google-gemini-cli" {
        let endpoint = endpoint.unwrap_or(CLOUD_CODE_ASSIST_ENDPOINT);
        let models = fetch_discovery_models(http, token, Some(endpoint), project, &ua, "google-gemini-cli")?;
        return Some(
            models
                .into_iter()
                .map(|mut m| {
                    m.insert("provider".into(), Value::from("google-gemini-cli"));
                    m.insert("baseUrl".into(), Value::from(endpoint));
                    m
                })
                .collect(),
        );
    }
    fetch_discovery_models(http, token, endpoint, project, &ua, "google-antigravity")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_manager::HttpResponse;
    use std::sync::Mutex;

    struct Mock {
        calls: Mutex<Vec<(String, String)>>,
        replies: Mutex<Vec<Result<HttpResponse, String>>>,
    }

    impl Http for Mock {
        fn get(&self, _: &str, _: &[(String, String)], _: Duration, _: Option<usize>) -> Result<HttpResponse, String> {
            Err("get".into())
        }
        fn post(&self, url: &str, _: &[(String, String)], body: &[u8], _: Duration, _: Option<usize>) -> Result<HttpResponse, String> {
            self.calls.lock().unwrap().push((url.to_string(), String::from_utf8_lossy(body).into_owned()));
            self.replies.lock().unwrap().remove(0)
        }
    }

    fn mock(replies: Vec<Result<HttpResponse, String>>) -> Mock {
        Mock { calls: Mutex::new(Vec::new()), replies: Mutex::new(replies) }
    }

    #[test]
    fn 토큰은_json_token을_다듬어_쓰고_json이_아니면_값_그대로다() {
        assert_eq!(extract_oauth_token(r#"{"token":" t1 ","projectId":"p"}"#).as_deref(), Some("t1"));
        assert_eq!(extract_oauth_token(r#"{"token":"  "}"#), None);
        assert_eq!(extract_oauth_token(r#"{"token":5}"#), None);
        assert_eq!(extract_oauth_token(r#"{"projectId":"p"}"#).as_deref(), Some(r#"{"projectId":"p"}"#));
        assert_eq!(extract_oauth_token("raw-token").as_deref(), Some("raw-token"));
        assert_eq!(extract_oauth_token(""), None);
    }

    #[test]
    fn 프로젝트는_같은_토큰의_행이_한결같을_때만_행_값을_쓴다() {
        let raw = r#"{"token":"a","projectId":"conf"}"#;
        let a1 = serde_json::json!({"access":"a","projectId":"p1"});
        let a2 = serde_json::json!({"access":"a","projectId":"p2"});
        let b = serde_json::json!({"access":"b","projectId":"pb"});
        assert_eq!(resolve_project_id(raw, "a", true, &[&a1, &b]).as_deref(), Some("p1"));
        assert_eq!(resolve_project_id(raw, "a", true, &[&a1, &a2]).as_deref(), Some("conf"));
        assert_eq!(resolve_project_id(raw, "a", false, &[&a1]).as_deref(), Some("conf"));
        assert_eq!(resolve_project_id(raw, "z", true, &[&a1]), None);
        let none = serde_json::json!({"access":"a"});
        assert_eq!(resolve_project_id(r#"{"token":"a","project_id":" q "}"#, "a", true, &[&none]).as_deref(), Some("q"));
    }

    #[test]
    fn 발견은_거부목록_은퇴_비활성_비노출_내부를_빼고_이름순으로_정렬한다() {
        let payload = serde_json::json!({
            "models": {
                "zeta": {"displayName": "Alpha", "supportsImages": true, "supportsThinking": true, "maxTokens": 1000, "maxOutputTokens": -1},
                "beta": {"displayName": "", "maxTokens": "x"},
                "gemini-2.5-pro": {},
                "off": {"disabled": true},
                "hidden": {"isInternal": true},
                "shown": {"isInternal": true, "displayName": "Shown"},
                "bad": 3
            },
            "agentModelSorts": [{"groups": [{"modelIds": ["shown", 7]}, 4]}, "x"]
        });
        let m = mock(vec![Err("down".into()), Ok(HttpResponse::new(200, payload.to_string().into_bytes()))]);
        let got = fetch_discovery_models(&m, "tok", None, Some("proj"), "ua", "google-antigravity").unwrap();
        let ids: Vec<&str> = got.iter().map(|m| st(m, "id")).collect();
        assert_eq!(ids, ["zeta", "beta", "shown"]);
        assert_eq!(got[0].get("name"), Some(&Value::from("Alpha (Antigravity)")));
        assert_eq!(got[0].get("input"), Some(&serde_json::json!(["text", "image"])));
        assert_eq!((got[0].get("contextWindow"), got[0].get("maxTokens")), (Some(&Value::from(1000)), Some(&Value::from(64_000))));
        assert_eq!(got[1].get("contextWindow"), Some(&Value::from(200_000)));
        assert_eq!(got[0].get("baseUrl"), Some(&Value::from("https://daily-cloudcode-pa.sandbox.googleapis.com")));
        let calls = m.calls.lock().unwrap();
        assert_eq!(calls[0], ("https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels".to_string(), r#"{"project":"proj"}"#.to_string()));
    }

    #[test]
    fn 모든_끝점이_실패하거나_본문이_객체가_아니면_없음이다() {
        let m = mock(vec![Ok(HttpResponse::new(500, Vec::new()))]);
        assert!(fetch_discovery_models(&m, "t", Some("https://e/"), None, "ua", "google-antigravity").is_none());
        assert_eq!(m.calls.lock().unwrap()[0], ("https://e/v1internal:fetchAvailableModels".to_string(), "{}".to_string()));
        let m = mock(vec![Ok(HttpResponse::new(200, b"[1]".to_vec()))]);
        assert!(fetch_discovery_models(&m, "t", Some("https://e"), None, "ua", "google-antigravity").is_none());
        let m = mock(vec![Ok(HttpResponse::new(200, b"{}".to_vec()))]);
        assert_eq!(fetch_discovery_models(&m, "t", Some("https://e"), None, "ua", "google-antigravity").map(|v| v.len()), Some(0));
    }

    #[test]
    fn gemini_cli는_자기_공급자와_다듬지_않은_주소로_바꾼다() {
        let payload = serde_json::json!({"models": {"g": {"displayName": "G"}}});
        let m = mock(vec![Ok(HttpResponse::new(200, payload.to_string().into_bytes()))]);
        let got = fetch_models(&m, "google-gemini-cli", "t", Some("https://e/"), None).unwrap();
        assert_eq!((st(&got[0], "provider"), st(&got[0], "baseUrl")), ("google-gemini-cli", "https://e/"));
        let m = mock(vec![Ok(HttpResponse::new(200, payload.to_string().into_bytes()))]);
        fetch_models(&m, "google-gemini-cli", "t", None, None).unwrap();
        assert_eq!(m.calls.lock().unwrap()[0].0, "https://cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels");
    }
}
