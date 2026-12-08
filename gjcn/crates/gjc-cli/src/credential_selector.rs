//! `--credential`·`--prefer-credential`(원본 `runtime-credential-selector.ts`와 `ai/src/auth-storage.ts`의 선택자 처리).
//!
//! 선택자는 `email:이름@도메인`·`id:<행 번호>`·`account:<id>`·`project:<id>`·`org:<조직 id 또는 이름>`(이메일은 `email:` 생략 가능)이고,
//! 앞에 `공급자/`를 붙일 수 있다.
//! - `--credential`은 그 행에 세션을 고정한다(`setSessionCredentialSelector`): 행이 없으면 오류이고, 이후 키 해석은 그 행만 쓴다.
//!   고정은 `gjc_session::auth_store::pins()`가 들고 `ModelRegistry::api_key`·OAuth 갱신이 읽는다.
//! - `--prefer-credential`은 OAuth 행 하나를 소프트 선호로 정한다(`setRuntimePreferredCredentialSelector`): 쿼터 소진 등으로 그 행이
//!   못 쓰이면 같은 공급자의 나머지 행으로 넘어간다(`auth_store::preferences()`).
//!
//! - 전역 `auth.credentialPins`(원본 `sdk/session.ts` 2238)는 `--credential`이 정하지 않은 공급자에 같은 방식으로 고정한다.
//!   숫자 행 고정은 `auth.credentialPinStoreIdentity`가 지금 저장소 신원과 같을 때만 쓰고, 맞는 행이 없으면 시작 오류다.
//!
//! 원본과 다른 점: 원본은 세션별 범위(`credentialSessionId`)를 따지고 요청 시점에 고정 행이 못 쓰이면
//! `Selected credential … is unavailable`로 막는다. 이 구현은 프로세스 하나가 세션 하나를 도는 구조라 범위가 프로세스이고,
//! 고정 행이 못 쓰이면 키가 풀리지 않아 모델 호출이 인증 오류로 끝난다.

use gjc_session::ModelRegistry;
use gjc_session::sqlite_ro::StoredCredential;
use serde_json::Value;

/// 원본 `AuthCredentialSelector`.
#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    pub kind: &'static str,
    pub value: String,
}

impl Selector {
    /// 원본 `#formatCredentialSelector`.
    fn show(&self) -> String {
        format!("{}:{}", self.kind, self.value)
    }
}

/// 원본 `CliCredentialSelector`.
#[derive(Debug, Clone, PartialEq)]
pub struct CliSelector {
    pub provider: Option<String>,
    pub selector: Selector,
}

/// 원본 `parseSelectorBody`.
fn parse_body(body: &str) -> Option<Selector> {
    let Some((raw_kind, rest)) = body.split_once(':') else {
        return body.contains('@').then(|| Selector { kind: "email", value: body.to_string() });
    };
    let value = rest.trim();
    let kind = ["id", "email", "account", "project", "org"].into_iter().find(|k| *k == raw_kind)?;
    (!value.is_empty()).then(|| Selector { kind, value: value.to_string() })
}

/// 원본 `parseCliCredentialSelector`.
pub fn parse(raw: &str) -> Result<CliSelector, String> {
    let trimmed = raw.trim();
    let slash = trimmed.find('/');
    let provider = slash.map(|i| trimmed[..i].trim().to_string());
    let body = slash.map_or(trimmed, |i| trimmed[i + 1..].trim());
    match (parse_body(body), provider) {
        (Some(selector), provider) if provider.as_deref() != Some("") => Ok(CliSelector { provider, selector }),
        _ => Err(format!(
            "Invalid --credential selector \"{raw}\". Use email:name@example.com, id:123, account:<id>, project:<id>, org:<organization id or name>, or provider/email:name@example.com."
        )),
    }
}

fn data(row: &StoredCredential) -> Value {
    serde_json::from_str(&row.data).unwrap_or(Value::Null)
}

/// 원본 `oauthCredentialMatchesOrganization`.
fn org_matches(cred: &Value, wanted: &str) -> bool {
    let wanted = wanted.trim().to_lowercase();
    !wanted.is_empty()
        && ["organizationId", "organizationName"].iter().any(|k| cred.get(*k).and_then(Value::as_str).is_some_and(|v| v.trim().to_lowercase() == wanted))
}

/// 원본 `#credentialMatchesSelector`(조직은 `#entriesDesignatedBySelector`가 따로 다룬다).
fn matches(row: &StoredCredential, selector: &Selector) -> bool {
    let cred = data(row);
    let oauth = row.kind == "oauth";
    let field = |k: &str| cred.get(k).and_then(Value::as_str);
    match selector.kind {
        "id" => row.id.to_string() == selector.value,
        "email" => oauth && field("email").is_some_and(|e| e.to_lowercase() == selector.value.to_lowercase()),
        "account" => oauth && field("accountId") == Some(selector.value.as_str()),
        "project" => oauth && field("projectId") == Some(selector.value.as_str()),
        _ => oauth && org_matches(&cred, &selector.value),
    }
}

/// 원본 `#entriesDesignatedBySelector`: 조직 선택자는 조직 id가 정확히 같은 행이 있으면 그것만(이름은 유일하지 않다).
pub(crate) fn designated<'a>(rows: &[&'a StoredCredential], selector: &Selector) -> Vec<&'a StoredCredential> {
    let found: Vec<&StoredCredential> = rows.iter().copied().filter(|r| matches(r, selector)).collect();
    if selector.kind != "org" {
        return found;
    }
    let wanted = selector.value.trim().to_lowercase();
    let exact: Vec<&StoredCredential> = found.iter().copied().filter(|r| data(r).get("organizationId").and_then(Value::as_str).is_some_and(|v| v.trim().to_lowercase() == wanted)).collect();
    if exact.is_empty() { found } else { exact }
}

/// 원본 `#findCredentialBySelector`: 조직 선택자가 여러 행을 가리키면 모호하다고 거절하고, 나머지는 첫 행이다.
fn find<'a>(registry: &'a ModelRegistry, provider: &str, selector: &Selector) -> Result<Option<&'a StoredCredential>, String> {
    let rows: Vec<&StoredCredential> = registry.stored_credentials().iter().filter(|c| c.provider == provider).collect();
    let found = designated(&rows, selector);
    if selector.kind == "org" && found.len() > 1 {
        let ids: Vec<String> = found.iter().map(|r| r.id.to_string()).collect();
        return Err(format!("Selector {} matches multiple stored credentials for {provider} (ids: {}); choose one with id:<row-id>", selector.show(), ids.join(", ")));
    }
    Ok(found.first().copied())
}

/// 원본 `resolveOAuthStorageProvider`의 이 구현 몫: 기기 코드 변형은 저장 공급자가 같다.
pub(crate) fn storage_provider(provider: &str) -> &str {
    if provider == "openai-codex-device" { "openai-codex" } else { provider }
}

/// `--credential`을 적용한다(원본 `setSessionCredentialSelector`의 `#assertCredentialSelectorUsable` 뒤 고정).
/// `model_provider`는 선택자에 공급자 접두가 없을 때 쓰는 해석된 모델의 공급자다(없으면 원본 `sdk/session.ts` 4829의 오류).
pub fn apply_credential(registry: &ModelRegistry, selector: &CliSelector, raw: &str, model_provider: Option<&str>) -> Result<(), String> {
    let Some(provider) = selector.provider.as_deref().or(model_provider) else {
        return Err(format!("--credential {raw} requires a resolved model or an explicit provider prefix"));
    };
    let storage = storage_provider(provider);
    let selected = find(registry, storage, &selector.selector)?;
    if let Some(env_sourced) = registry.config_key_override(storage)
        && !(env_sourced && selected.is_some_and(|r| r.kind == "api_key"))
    {
        return Err(format!("Credential selector {} cannot be used for {storage} while a config API key override is active", selector.selector.show()));
    }
    let selected = selected.ok_or_else(|| format!("No credential found for {storage} matching {}", selector.selector.show()))?;
    gjc_session::auth_store::clear_unavailable_pin(storage);
    gjc_session::auth_store::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(storage.to_string(), selected.id);
    Ok(())
}

/// 원본 처리 안 된 예외의 첫 줄(스택·`gjc-crash.log`는 Bun 런타임 몫이라 내지 않는다).
pub fn uncaught(message: impl std::fmt::Display) -> String {
    format!("\n[Uncaught Exception] {message}")
}

/// 원본 `main.ts` 2228 `resolveStartupAuthConfig` + `discoverAuthStorage`의 선호 중복 검사: 루트 실행에서 한 번 풀어 이 프로세스에 건다.
/// 이미 걸었으면 그것을 돌려준다. 오류는 원본처럼 처리 안 된 예외 문구다.
pub fn ensure_startup_auth(paths: &gjc_session::Paths) -> Result<gjc_session::startup_auth::StartupAuth, String> {
    use gjc_session::startup_auth;
    if let Some(current) = startup_auth::current() {
        return Ok(current);
    }
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map_or_else(|| paths.home().to_path_buf(), std::path::PathBuf::from);
    let config = paths.config_yml();
    let snapshot = startup_auth::resolve(&config, &paths.agent_db(), &paths.config_root().join("auth-broker.token"), &home).map_err(uncaught)?;
    if !snapshot.preferences.is_empty() {
        let rows = gjc_session::sqlite_ro::active_credentials(&paths.agent_db());
        snapshot.check_duplicate_preferences(&rows, &startup_auth::shorten_path(&config, &home), |p| storage_provider(p).to_string()).map_err(uncaught)?;
    }
    if snapshot.broker_url.is_some() {
        return Err(format!("{}: auth broker (GJC_AUTH_BROKER_URL, auth.broker.url) is not supported yet", crate::APP_NAME));
    }
    startup_auth::install(snapshot.clone(), |p| storage_provider(p).to_string());
    Ok(snapshot)
}

/// 전역 `auth.credentialPins`를 세션에 건다(원본 `sdk/session.ts` 2238, #8012/#8013 `2cb9b47fcf`):
/// `--credential`이 이미 고정한 공급자는 건너뛰고, 숫자 행 고정은 고정 저장소 신원이 지금 저장소와 같을 때만 쓴다.
/// 지정 계정이 삭제·비활성되었거나 덮어쓰기와 충돌해도 세션 시작을 중단하지 않고, 그 공급자만 fail-closed
/// (`auth_store::mark_pin_unavailable`)로 표시하여 다른 공급자를 쓰는 세션이 정상 시작하도록 한다.
pub fn apply_configured_pins(registry: &ModelRegistry, startup: &gjc_session::startup_auth::StartupAuth) -> Result<(), String> {
    for (provider, raw) in &startup.pins {
        let storage = storage_provider(provider);
        if gjc_session::auth_store::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(storage) {
            continue;
        }
        let Some(parsed) = gjc_session::startup_auth::parse_persisted_selector(raw) else { continue };
        if parsed.kind == "id" && !startup.pin_store_matches() {
            continue;
        }
        let selector = CliSelector { provider: Some(provider.clone()), selector: Selector { kind: parsed.kind, value: parsed.value } };
        if apply_credential(registry, &selector, raw, None).is_err() {
            gjc_session::auth_store::mark_pin_unavailable(storage, &selector.selector.show());
        }
    }
    Ok(())
}

/// `--prefer-credential`이 가리키는 공급자(원본 `resolveRuntimePreferredCredentialSelectorProvider`).
/// 공급자 접두가 없으면 선택자에 맞는 OAuth 행을 가진 공급자가 정확히 하나여야 한다.
pub fn preference_provider(registry: &ModelRegistry, selector: &CliSelector) -> Result<String, String> {
    match &selector.provider {
        Some(p) => Ok(p.clone()),
        None => {
            let mut providers: Vec<&str> = Vec::new();
            for row in registry.stored_credentials() {
                if row.kind == "oauth" && matches(row, &selector.selector) && !providers.contains(&row.provider.as_str()) {
                    providers.push(&row.provider);
                }
            }
            match providers.as_slice() {
                [] => Err(format!("No active credential found matching {}", selector.selector.show())),
                [one] => Ok((*one).to_string()),
                _ => Err(format!("Preferred credential selector {0} matches multiple providers; use provider/{0}", selector.selector.show())),
            }
        }
    }
}

/// `--prefer-credential`을 적용한다(원본 `setRuntimePreferredCredentialSelector`).
pub fn apply_preference(registry: &ModelRegistry, selector: &CliSelector) -> Result<(), String> {
    let provider = preference_provider(registry, selector)?;
    let storage = storage_provider(&provider);
    if registry.config_key_override(storage).is_some() {
        return Err(format!("Preferred credential selector {} cannot be used for {storage} while an API key override is active", selector.selector.show()));
    }
    match find(registry, storage, &selector.selector)? {
        Some(row) if row.kind == "oauth" => {
            gjc_session::auth_store::preferences().lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(storage.to_string(), row.id);
            Ok(())
        }
        _ => Err(format!("No active credential found for {storage} matching {}", selector.selector.show())),
    }
}

/// 원본 `formatOAuthIdentityLabel`.
fn identity_label(cred: &Value) -> Option<String> {
    let field = |k: &str| cred.get(k).and_then(Value::as_str);
    let base = field("email").or_else(|| field("accountId")).or_else(|| field("projectId"));
    let org = field("organizationName").map(str::trim).filter(|o| !o.is_empty());
    match (base, org) {
        (base, None) => base.map(str::to_string),
        (Some(b), Some(o)) => Some(format!("{b} ({o})")),
        (None, Some(o)) => Some(o.to_string()),
    }
}

/// 원본 `describeCredentialRow`.
fn describe_row(row: &StoredCredential) -> String {
    if row.kind != "oauth" {
        return format!("id:{} (api key)", row.id);
    }
    let label = identity_label(&data(row)).unwrap_or_else(|| format!("row {}", row.id));
    format!("id:{} — {label}", row.id)
}

/// 원본 `formatProviderName`: `-`·`_`로 나눠 조각마다 첫 글자를 대문자로 해 빈칸으로 잇는다.
fn provider_name(provider: &str) -> String {
    provider
        .split(['-', '_'])
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |c| c.to_uppercase().chain(chars).collect())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn session_row(storage: &str) -> Option<i64> {
    gjc_session::auth_store::session_rows().lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(storage).copied()
}

/// 원본 `buildCredentialListText`.
pub fn list_text(registry: &ModelRegistry) -> String {
    let oauth: Vec<&StoredCredential> = registry.stored_credentials().iter().filter(|r| r.kind == "oauth").collect();
    if oauth.is_empty() {
        return "No stored OAuth credentials. Use /login <provider> to add one.".into();
    }
    let mut providers: Vec<&str> = Vec::new();
    for row in &oauth {
        if !providers.contains(&row.provider.as_str()) {
            providers.push(&row.provider);
        }
    }
    providers.sort_unstable();
    let mut lines = vec!["Stored accounts (/credential <selector> to switch this session):".to_string()];
    for provider in providers {
        lines.push(String::new());
        lines.push(provider_name(provider));
        let active = session_row(provider);
        for row in oauth.iter().filter(|r| r.provider == provider) {
            let mark = if Some(row.id) == active { " (active this session)" } else { "" };
            lines.push(format!("- {}{mark}", describe_row(row)));
        }
    }
    lines.join("\n")
}

/// 원본 `inferProvider`: 현재 모델 공급자에 맞는 OAuth 행이 있으면 그 공급자, 아니면 맞는 행을 가진 공급자가 하나여야 한다.
fn infer_provider(oauth: &[&StoredCredential], current: Option<&str>, selector: &Selector, raw: &str) -> Result<String, String> {
    if let Some(current) = current
        && oauth.iter().any(|r| r.provider == current && matches(r, selector))
    {
        return Ok(current.to_string());
    }
    let mut providers: Vec<&str> = Vec::new();
    for row in oauth.iter().filter(|r| matches(r, selector)) {
        if !providers.contains(&row.provider.as_str()) {
            providers.push(&row.provider);
        }
    }
    if let [one] = providers.as_slice() {
        return Ok((*one).to_string());
    }
    if oauth.is_empty() {
        return Err("No provider has any stored OAuth credentials to switch between.".into());
    }
    if providers.is_empty() {
        return Err(format!("No stored OAuth credential matches {}.", selector.show()));
    }
    Err(format!("\"{raw}\" is ambiguous across providers ({}). Use provider/{raw}.", providers.join(", ")))
}

/// 원본 `switchSessionCredentialCommand`: 인자가 없으면 목록, 있으면 이 세션이 쓸 저장 OAuth 행을 바꾼다(쿼터 상태와 무관).
/// `current`는 현재 모델의 공급자, `runtime_key_provider`는 `--api-key`가 걸린 공급자다. 오류도 글로 돌려준다.
pub fn session_command(registry: &ModelRegistry, args: &str, current: Option<&str>, runtime_key_provider: Option<&str>) -> String {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return list_text(registry);
    }
    let Ok(parsed) = parse(trimmed) else {
        return format!(
            "Invalid selector \"{trimmed}\". Use email:name@example.com, id:15, account:<id>, project:<id>, org:<organization id or name>, or provider/<selector>."
        );
    };
    let oauth: Vec<&StoredCredential> = registry.stored_credentials().iter().filter(|r| r.kind == "oauth").collect();
    let provider = match parsed.provider.clone() {
        Some(p) => p,
        None => match infer_provider(&oauth, current, &parsed.selector, trimmed) {
            Ok(p) => p,
            Err(e) => return e,
        },
    };
    // 원본 `switchSessionCredential`의 거절 순서.
    let storage = storage_provider(&provider);
    if runtime_key_provider.is_some_and(|p| storage_provider(p) == storage) {
        return format!("Cannot switch credential for {provider}: a runtime API key override (--api-key) is active and always wins");
    }
    if registry.config_key_override(storage).is_some() {
        return format!("Cannot switch credential for {provider}: a config API key override (models.yml) is active and always wins");
    }
    if gjc_session::auth_store::pins().lock().unwrap_or_else(std::sync::PoisonError::into_inner).contains_key(storage) {
        return format!("Cannot switch credential for {provider}: --credential already pins this session to one stored row");
    }
    let matched = match find(registry, storage, &parsed.selector) {
        Ok(m) => m,
        Err(e) => return e,
    };
    let Some(row) = matched.filter(|r| r.kind == "oauth") else {
        return format!("No active OAuth credential found for {provider} matching {}", parsed.selector.show());
    };
    gjc_session::auth_store::record_session_row(storage, row.id);
    let label = oauth.iter().find(|r| Some(r.id) == session_row(storage)).map_or_else(|| format!("{provider} ({trimmed})"), |r| describe_row(r));
    format!("Switched this session to {label}. Takes effect on the next request to {}.", provider_name(&provider))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, provider: &str, kind: &str, data: &str) -> StoredCredential {
        StoredCredential { id, provider: provider.into(), kind: kind.into(), data: data.into() }
    }

    #[test]
    fn 계정_목록_표기와_공급자_추론은_원본과_같다() {
        assert_eq!(provider_name("openai-codex"), "Openai Codex");
        assert_eq!(provider_name("google_gemini-cli"), "Google Gemini Cli");
        assert_eq!(describe_row(&row(3, "p", "oauth", r#"{"accountId":"acc","organizationName":" Team "}"#)), "id:3 — acc (Team)");
        assert_eq!(describe_row(&row(4, "p", "oauth", r#"{"organizationName":"Org"}"#)), "id:4 — Org");
        assert_eq!(describe_row(&row(5, "p", "oauth", "{}")), "id:5 — row 5");
        assert_eq!(describe_row(&row(6, "p", "api_key", "{}")), "id:6 (api key)");
        let a = row(1, "p", "oauth", r#"{"email":"a@b.c"}"#);
        let b = row(2, "q", "oauth", r#"{"email":"a@b.c"}"#);
        let rows = [&a, &b];
        let email = Selector { kind: "email", value: "A@B.C".into() };
        assert_eq!(infer_provider(&rows, Some("q"), &email, "a@b.c").unwrap(), "q");
        assert_eq!(infer_provider(&rows, None, &email, "a@b.c").unwrap_err(), "\"a@b.c\" is ambiguous across providers (p, q). Use provider/a@b.c.");
        assert_eq!(infer_provider(&rows, None, &Selector { kind: "id", value: "2".into() }, "id:2").unwrap(), "q");
        assert_eq!(infer_provider(&rows, None, &Selector { kind: "id", value: "9".into() }, "id:9").unwrap_err(), "No stored OAuth credential matches id:9.");
        assert_eq!(infer_provider(&[], None, &email, "x").unwrap_err(), "No provider has any stored OAuth credentials to switch between.");
    }

    #[test]
    fn 선택자_문법은_원본과_같다() {
        let ok = parse(" openai-codex/email:A@b.c ").unwrap();
        assert_eq!(ok.provider.as_deref(), Some("openai-codex"));
        assert_eq!(ok.selector, Selector { kind: "email", value: "A@b.c".into() });
        assert_eq!(parse("a@b.c").unwrap().selector.kind, "email");
        assert_eq!(parse("id:7").unwrap().provider, None);
        for bad in ["", "foo", "id:", "bogus:1", "/id:1", "x/ ", "x/foo"] {
            assert!(parse(bad).unwrap_err().starts_with(&format!("Invalid --credential selector \"{bad}\".")), "{bad}");
        }
    }

    #[test]
    fn 조직_선택자는_id가_이름보다_먼저고_여럿이면_모호하다() {
        let a = row(1, "p", "oauth", r#"{"organizationId":"o1","organizationName":"Acme"}"#);
        let b = row(2, "p", "oauth", r#"{"organizationId":"o2","organizationName":"Acme"}"#);
        let c = row(3, "p", "oauth", r#"{"organizationId":"Acme","organizationName":"Other"}"#);
        let sel = |v: &str| Selector { kind: "org", value: v.into() };
        assert_eq!(designated(&[&a, &b], &sel("acme")).len(), 2);
        assert_eq!(designated(&[&a, &b, &c], &sel("acme")).iter().map(|r| r.id).collect::<Vec<_>>(), [3], "조직 id가 정확히 같은 행이 이긴다");
        assert_eq!(designated(&[&a, &b], &sel("O2")).iter().map(|r| r.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn 오래된_전역_핀은_시작을_중단하지_않고_해당_공급자만_사용불가_표시한다() {
        let dir = tempfile::tempdir().unwrap();
        let paths = gjc_session::Paths::with_agent_dir(dir.path().join("agent"));
        let env = gjc_session::CredentialEnv::from_map(std::collections::HashMap::new());
        let registry = ModelRegistry::load_with_env(&paths, env).unwrap();
        let mut startup = gjc_session::startup_auth::StartupAuth::default();
        startup
            .pins
            .push(("stale-pin-provider".to_string(), "email:deleted@example.com".to_string()));
        assert!(apply_configured_pins(&registry, &startup).is_ok());
        assert_eq!(
            gjc_session::auth_store::unavailable_pin("stale-pin-provider").as_deref(),
            Some("email:deleted@example.com")
        );
        gjc_session::auth_store::clear_unavailable_pin("stale-pin-provider");
    }

    #[test]
    fn 이메일과_계정_선택자는_oauth_행만_맞고_id는_아무_행이나_맞는다() {
        let key = row(5, "p", "api_key", r#"{"key":"k","email":"a@b.c"}"#);
        let oauth = row(6, "p", "oauth", r#"{"email":"A@B.C","accountId":"acc","projectId":"pr"}"#);
        let s = |kind, v: &str| Selector { kind, value: v.into() };
        assert!(matches(&key, &s("id", "5")));
        assert!(!matches(&key, &s("email", "a@b.c")));
        assert!(matches(&oauth, &s("email", "a@b.c")));
        assert!(matches(&oauth, &s("account", "acc")) && matches(&oauth, &s("project", "pr")));
        assert!(!matches(&oauth, &s("account", "ACC")));
    }
}
