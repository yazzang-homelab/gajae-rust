//! 원본 `PROVIDER_DESCRIPTORS` 중 자체 목록 형식을 쓰는 공급자(google)의 동적 모델 조회기.
//! 계약은 `descriptor_routers`와 같다: 맡지 않은 공급자면 `None`, 맡았지만 동적 조회가 없으면 `Some(None)`.

use crate::model_json::{ModelObj, num};
use crate::model_manager::{Http, ModelFetcher, UNK_CONTEXT_WINDOW, UNK_MAX_TOKENS, cost_obj, locale_compare, obj, st};
use crate::model_policy::bundled_models;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 이 파일이 맡은 공급자 id.
pub(crate) const PROVIDERS: &[&str] = &["google"];

pub(crate) fn fetcher<'a>(http: Arc<dyn Http>, provider: &str, api_key: Option<String>, base_url: Option<String>) -> Option<Option<ModelFetcher<'a>>> {
    match provider {
        // 원본 `googleModelManagerOptions`(`provider-models/google.ts:28`): 키가 있을 때만 `fetchGeminiModels`.
        "google" => Some(api_key.map(|key| {
            let f: ModelFetcher<'a> = Box::new(move || fetch_gemini_models(http.as_ref(), &key, base_url.as_deref()));
            f
        })),
        _ => None,
    }
}

const GOOGLE_GENERATIVE_AI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const GEMINI_PAGE_SIZE: u32 = 100;
const GEMINI_MAX_PAGES: usize = 25;
/// 원본 `AbortSignal.timeout(5_000)`: 모든 쪽 요청이 한 기한을 나눠 쓴다.
const GEMINI_TIMEOUT: Duration = Duration::from_secs(5);

/// 원본 `fetchGeminiModels`(`utils/discovery/gemini.ts`): `<base>/models?key=…&pageSize=100[&pageToken=…]`를 최대 25쪽 따라가며
/// `generateContent`를 지원하는 모델만 모은다. 전송·형식 실패는 `None`, 쓸 모델이 없으면 `Some(빈 목록)`.
pub(crate) fn fetch_gemini_models(http: &dyn Http, api_key: &str, base_url: Option<&str>) -> Option<Vec<ModelObj>> {
    if api_key.trim().is_empty() {
        return None;
    }
    let base = match base_url.unwrap_or(GOOGLE_GENERATIVE_AI_BASE_URL).trim() {
        "" => GOOGLE_GENERATIVE_AI_BASE_URL.to_string(),
        v => v.trim_end_matches('/').to_string(),
    };
    let bundled: HashMap<String, ModelObj> = bundled_models("google").into_iter().map(|m| (st(&m, "id").to_string(), m)).collect();
    let deadline = Instant::now() + GEMINI_TIMEOUT;
    let mut by_id: Vec<ModelObj> = Vec::new();
    let mut seen_tokens: Vec<String> = Vec::new();
    let mut page_token: Option<String> = None;
    for _ in 0..GEMINI_MAX_PAGES {
        let mut url = reqwest::Url::parse(&format!("{base}/models")).ok()?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("key", api_key);
            q.append_pair("pageSize", &GEMINI_PAGE_SIZE.to_string());
            if let Some(t) = &page_token {
                q.append_pair("pageToken", t);
            }
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        let resp = http.get(url.as_str(), &[], remaining, None).ok()?;
        if !(200..300).contains(&resp.status) {
            return None;
        }
        let payload: Value = serde_json::from_slice(&resp.body).ok()?;
        let payload = payload.as_object()?;
        // zod `models: z.array(z.unknown()).optional()`: 없으면 빈 목록, 배열이 아니면 전체 실패.
        let items = match payload.get("models") {
            None => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return None,
        };
        for item in &items {
            if let Some(model) = normalize_gemini_model(item, &base, &bundled) {
                let id = st(&model, "id").to_string();
                match by_id.iter().position(|m| st(m, "id") == id) {
                    Some(i) => by_id[i] = model,
                    None => by_id.push(model),
                }
            }
        }
        let token = payload.get("nextPageToken").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
        let Some(token) = token else { break };
        if seen_tokens.contains(&token) {
            break;
        }
        seen_tokens.push(token.clone());
        page_token = Some(token);
    }
    by_id.sort_by(|l, r| locale_compare(st(l, "id"), st(r, "id")));
    Some(by_id)
}

/// 원본 `normalizePositiveInt`: 유한한 양수면 내림, 아니면 대체값.
fn positive_int(value: Option<f64>, fallback: f64) -> f64 {
    match value {
        Some(v) if v.is_finite() && v > 0.0 && v.floor() > 0.0 => v.floor(),
        _ => fallback,
    }
}

/// 원본 `normalizeModel`(gemini). 항목 스키마: `name`·`displayName`·`inputTokenLimit`·`outputTokenLimit`은 형식이 틀리면 없는 것으로,
/// `supportedGenerationMethods`는 문자열 배열이 아니면 항목 전체를 버린다(zod `.catch` 유무).
fn normalize_gemini_model(item: &Value, base: &str, bundled: &HashMap<String, ModelObj>) -> Option<ModelObj> {
    let item = item.as_object()?;
    let methods = match item.get("supportedGenerationMethods") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.iter().map(|v| v.as_str().map(str::to_string)).collect::<Option<Vec<_>>>()?,
        Some(_) => return None,
    };
    let raw_name = item.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let id = raw_name.strip_prefix("models/").unwrap_or(raw_name);
    if !methods.iter().any(|m| m == "generateContent") {
        return None;
    }
    let reference = bundled.get(id);
    let limit = |k: &str| item.get(k).and_then(Value::as_f64);
    let ref_num = |k: &str, fallback: f64| reference.and_then(|r| r.get(k)).and_then(Value::as_f64).unwrap_or(fallback);
    let context_window = positive_int(limit("inputTokenLimit"), ref_num("contextWindow", UNK_CONTEXT_WINDOW));
    let max_tokens = positive_int(limit("outputTokenLimit"), ref_num("maxTokens", UNK_MAX_TOKENS));
    let name = match item.get("displayName").and_then(Value::as_str).map(str::trim) {
        Some(n) if !n.is_empty() => n.to_string(),
        _ => reference.map_or(id, |r| st(r, "name")).to_string(),
    };
    if let Some(reference) = reference {
        let mut m = reference.clone();
        m.insert("id".into(), Value::from(id));
        m.insert("name".into(), Value::from(name));
        m.insert("baseUrl".into(), Value::from(base));
        m.insert("contextWindow".into(), num(context_window));
        m.insert("maxTokens".into(), num(max_tokens));
        return Some(m);
    }
    let lower = id.to_lowercase();
    let reasoning = lower.contains("thinking") || lower.contains("pro") || lower.contains("2.5");
    let input = if lower.contains("vision") || lower.contains("image") || lower.contains("gemini") { serde_json::json!(["text", "image"]) } else { serde_json::json!(["text"]) };
    Some(obj(vec![
        ("id", Value::from(id)),
        ("name", Value::from(name)),
        ("api", Value::from("google-generative-ai")),
        ("provider", Value::from("google")),
        ("baseUrl", Value::from(base)),
        ("reasoning", Value::Bool(reasoning)),
        ("input", input),
        ("cost", cost_obj(0.0, 0.0, 0.0, 0.0)),
        ("contextWindow", num(context_window)),
        ("maxTokens", num(max_tokens)),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_manager::HttpResponse;
    use std::sync::Mutex;

    struct FakeHttp {
        seen: Mutex<Vec<String>>,
        pages: Vec<(u16, &'static str)>,
    }

    impl Http for FakeHttp {
        fn get(&self, url: &str, _: &[(String, String)], _: Duration, _: Option<usize>) -> Result<HttpResponse, String> {
            let mut seen = self.seen.lock().unwrap();
            let (status, body) = self.pages[seen.len().min(self.pages.len() - 1)];
            seen.push(url.to_string());
            Ok(HttpResponse::new(status, body.as_bytes().to_vec()))
        }
    }

    #[test]
    fn gemini_목록은_쪽을_따라가고_생성_모델만_모은다() {
        let fake = FakeHttp {
            seen: Mutex::new(Vec::new()),
            pages: vec![
                (
                    200,
                    r#"{"models":[{"name":"models/zz-pro-x","supportedGenerationMethods":["generateContent"],"inputTokenLimit":1000.7},
                        {"name":"models/embed","supportedGenerationMethods":["embedContent"]},
                        {"name":"models/bad","supportedGenerationMethods":"generateContent"},
                        {"name":"models/plain-vision","displayName":" V ","supportedGenerationMethods":["generateContent"],"outputTokenLimit":"9"}],
                       "nextPageToken":" t 1 "}"#,
                ),
                (200, r#"{"models":[{"name":"aa-thinking","supportedGenerationMethods":["generateContent"]}],"nextPageToken":"t 1"}"#),
            ],
        };
        let models = fetch_gemini_models(&fake, "k&1", Some("http://g/v1beta/")).unwrap();
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(seen, ["http://g/v1beta/models?key=k%261&pageSize=100", "http://g/v1beta/models?key=k%261&pageSize=100&pageToken=t+1"]);
        let ids: Vec<&str> = models.iter().map(|m| st(m, "id")).collect();
        assert_eq!(ids, ["aa-thinking", "plain-vision", "zz-pro-x"]);
        assert_eq!(models[0]["reasoning"], Value::Bool(true));
        assert_eq!(models[0]["input"], serde_json::json!(["text"]));
        assert_eq!((st(&models[1], "name"), models[1]["input"].clone(), models[1]["maxTokens"].as_f64()), ("V", serde_json::json!(["text", "image"]), Some(UNK_MAX_TOKENS)));
        assert_eq!((models[2]["contextWindow"].as_f64(), models[2]["reasoning"].clone()), (Some(1000.0), Value::Bool(true)));
        assert_eq!(st(&models[2], "baseUrl"), "http://g/v1beta");
    }

    #[test]
    fn gemini_목록_형식이_틀리면_실패다() {
        let fake = FakeHttp { seen: Mutex::new(Vec::new()), pages: vec![(200, r#"{"models":{}}"#)] };
        assert_eq!(fetch_gemini_models(&fake, "k", None), None);
        let fake = FakeHttp { seen: Mutex::new(Vec::new()), pages: vec![(200, r#"{}"#)] };
        assert_eq!(fetch_gemini_models(&fake, "k", None), Some(Vec::new()));
        assert_eq!(fetch_gemini_models(&fake, " ", None), None);
    }
}
