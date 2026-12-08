//! 전역 시작 인증 설정(원본 `session/startup-auth-config.ts` `resolveStartupAuthConfig`).
//!
//! 설정이 초기화되기 전에 전역 `config.yml`의 `auth` 절만 엄격하게 읽는다. 프로젝트 설정은 보지 않으므로 프로젝트 쪽 고정이 자격 선택을
//! 바꾸지 못한다. 모양이 틀리면 로컬 권한으로 낮추지 않고 시작을 멈춘다(`StartupAuthConfigError`).
//! - `auth.credentialPins`: 공급자 → 영속 선택자(`id:<양수>`·`email:<주소>`·`account:<id>`). 세션 시작 때 `--credential`처럼 고정한다.
//!   숫자 행 고정은 `auth.credentialPinStoreIdentity`가 지금 저장소 신원과 같을 때만 쓴다.
//! - `auth.credentialPreferences`: 공급자 → 계정 하나 또는 순서 있는 목록. 항목은 계정이거나 `{계정: 상한%}`이다.
//! - `auth.credentialRankingMode`: `balanced`·`earliest-reset`(환경 변수 `GJC_CREDENTIAL_RANKING_MODE`가 앞선다).
//! - `auth.broker`·`auth.gateway`: 모양만 검사한다. 브로커 주소가 실제로 풀리면 부르는 쪽이 지원하지 않는다고 알린다.

use crate::sqlite_ro::StoredCredential;
use crate::usage_rank::RankingMode;
use serde_json::Value;
use serde_yaml_ng::Value as Yaml;
use std::path::{Path, PathBuf};

/// 원본 `StartupAuthConfigErrorKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Unreadable,
    InvalidYaml,
    NonMappingRoot,
    InvalidAuth,
    InvalidBroker,
    InvalidGateway,
    InvalidRankingMode,
    InvalidCredentialPins,
    InvalidCredentialPreferences,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Unreadable => "unreadable",
            Kind::InvalidYaml => "invalid-yaml",
            Kind::NonMappingRoot => "non-mapping-root",
            Kind::InvalidAuth => "invalid-auth",
            Kind::InvalidBroker => "invalid-broker",
            Kind::InvalidGateway => "invalid-gateway",
            Kind::InvalidRankingMode => "invalid-ranking-mode",
            Kind::InvalidCredentialPins => "invalid-credential-pins",
            Kind::InvalidCredentialPreferences => "invalid-credential-preferences",
        }
    }
}

/// 시작을 멈추는 오류. 원본은 처리 안 된 예외라 `[Uncaught Exception] <이름>: <메시지>`로 끝난다.
/// 표시 글은 원본 충돌 보고기가 내는 그대로다: `StartupAuthConfigError`는 스택 뒤에 자기 속성 `{"code":"<종류>"}` 줄이 붙는다.
#[derive(Debug, Clone, PartialEq)]
pub enum StartupAuthError {
    /// 원본 `StartupAuthConfigError`: `Startup auth config <짧은 경로>: <종류>.`
    Config { kind: Kind, display_path: String },
    /// 원본이 일반 `Error`로 던지는 것(옛 점 표기 키, 브로커 주소·토큰).
    Plain(String),
}

impl std::fmt::Display for StartupAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartupAuthError::Config { kind, display_path } => {
                write!(f, "StartupAuthConfigError: Startup auth config {display_path}: {0}.\n{{\"code\":\"{0}\"}}", kind.as_str())
            }
            StartupAuthError::Plain(message) => write!(f, "Error: {message}"),
        }
    }
}

/// 원본 `AuthCredentialSelector` 가운데 영속 설정이 받는 종류.
#[derive(Debug, Clone, PartialEq)]
pub struct Selector {
    pub kind: &'static str,
    pub value: String,
}

impl Selector {
    /// 원본 `#credentialMatchesSelector`(id·email·account).
    pub fn matches(&self, row: &StoredCredential) -> bool {
        let data = serde_json::from_str::<Value>(&row.data).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
        self.matches_data(row.id, row.kind == "oauth", &data)
    }

    /// [`Selector::matches`]를 행 id·OAuth 여부·자격 JSON으로.
    pub fn matches_data(&self, id: i64, oauth: bool, data: &serde_json::Map<String, Value>) -> bool {
        let field = |k: &str| data.get(k).and_then(Value::as_str);
        match self.kind {
            "id" => id.to_string() == self.value,
            "email" => oauth && field("email").is_some_and(|e| e.to_lowercase() == self.value.to_lowercase()),
            // `f8db01fc6f`: `org:` 선호는 조직 id만(대소문자 무시, 표시 이름은 받지 않음) 일치시킨다.
            "org" => {
                let wanted = self.value.trim().to_lowercase();
                oauth && !wanted.is_empty() && field("organizationId").is_some_and(|o| o.trim().to_lowercase() == wanted)
            }
            _ => oauth && field("accountId") == Some(self.value.as_str()),
        }
    }

    /// 원본 `#findPreferredCredential` / `#findCredentialBySelector`:
    /// `org:`는 그 공급자의 활성 OAuth 행 중 정확히 하나만 일치할 때 지정하고(0개나 2개 이상이면 `None`),
    /// 나머지는 처음 맞는 행을 돌려준다(`f8db01fc6f`).
    pub fn designated<'a>(&self, rows: &'a [StoredCredential], provider: &str) -> Option<&'a StoredCredential> {
        if self.kind == "org" {
            let mut matched = rows.iter().filter(|r| r.provider == provider && self.matches(r));
            let first = matched.next()?;
            return matched.next().is_none().then_some(first);
        }
        rows.iter().find(|r| r.provider == provider && self.matches(r))
    }
}

/// 원본 `ConfiguredCredentialPreference`.
#[derive(Debug, Clone, PartialEq)]
pub struct Preference {
    pub selector: Selector,
    /// 이 항목을 더 앞세우지 않는 사용 비율(0, 1]. 없으면 막힐 때만 넘어간다.
    pub max_used_fraction: Option<f64>,
}

/// 원본 `StartupAuthConfigSnapshot`(브로커 연결 정보는 이 구현이 쓰지 않는다).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StartupAuth {
    /// 원본 `credentialStoreIdentity`: `local:<agent.db 절대 경로>`.
    pub credential_store_identity: String,
    pub pin_store_identity: Option<String>,
    pub ranking_mode: RankingMode,
    /// 공급자 → 다듬은 선택자 글(설정 순서).
    pub pins: Vec<(String, String)>,
    pub preferences: Vec<(String, Vec<Preference>)>,
    /// 풀린 브로커 주소(`GJC_AUTH_BROKER_URL` 또는 `auth.broker.url`). 있으면 원본은 브로커 저장소를 쓴다.
    pub broker_url: Option<String>,
}

impl StartupAuth {
    /// 원본 `persistedPinStoreMatches`.
    pub fn pin_store_matches(&self) -> bool {
        self.pin_store_identity.as_deref() == Some(self.credential_store_identity.as_str())
    }

    /// 원본 `rejectDuplicateCredentialPreferences`: 한 목록의 두 항목이 같은 저장 행을 가리키면(같은 로그인의 `email:`과 `account:`)
    /// 불러온 행을 봐야 알 수 있으므로 저장소를 연 뒤 검사하고, 다른 잘못된 목록처럼 시작을 멈춘다.
    pub fn check_duplicate_preferences(&self, rows: &[StoredCredential], config_display: &str, storage_of: impl Fn(&str) -> String) -> Result<(), StartupAuthError> {
        for (provider, prefs) in &self.preferences {
            if duplicate_row(rows, &storage_of(provider), prefs).is_some() {
                return Err(StartupAuthError::Config { kind: Kind::InvalidCredentialPreferences, display_path: config_display.to_string() });
            }
        }
        Ok(())
    }
}

/// 원본 `#duplicateConfiguredPreferenceRow`: 두 항목이 함께 가리키는 첫 저장 행의 id.
pub fn duplicate_row(rows: &[StoredCredential], provider: &str, prefs: &[Preference]) -> Option<i64> {
    let mut seen = std::collections::HashSet::new();
    for p in prefs {
        let Some(row) = p.selector.designated(rows, provider) else { continue };
        if !seen.insert(row.id) {
            return Some(row.id);
        }
    }
    None
}

/// 원본 `shortenConfigPath`: 절대 경로의 제어 문자를 `?`로 바꾸고 홈 아래면 `~`로 줄인다.
pub fn shorten_path(path: &Path, home: &Path) -> String {
    let clean = |s: String| s.chars().map(|c| if (c as u32) < 0x20 || c as u32 == 0x7f { '?' } else { c }).collect::<String>();
    let absolute = clean(absolute(path).to_string_lossy().into_owned());
    let home = absolute_str(home);
    if absolute == home {
        return "~".into();
    }
    match absolute.strip_prefix(&format!("{home}/")) {
        Some(rest) => format!("~/{rest}"),
        None => absolute,
    }
}

fn absolute_str(p: &Path) -> String {
    absolute(p).to_string_lossy().into_owned()
}

/// `path.resolve`: 현재 폴더 기준 절대 경로로 만들고 `.`·`..`를 접는다(심볼릭 링크는 따라가지 않는다).
fn absolute(p: &Path) -> PathBuf {
    let joined = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// 원본 `LEGACY_LITERAL_AUTH_KEYS`.
const LEGACY_LITERAL_AUTH_KEYS: [&str; 5] = ["auth.broker.url", "auth.broker.token", "auth.credentialRankingMode", "auth.credentialPins", "auth.credentialPreferences"];

/// 원본 `throwLegacyLiteralKeyError`의 문구. 원본 충돌 보고기가 출력 전에 `  broker:` 줄과 토큰 자리 값을 `«redacted»`로 가리므로
/// 사용자가 보는 글 그대로 낸다.
fn legacy_key_error(keys: &[String]) -> StartupAuthError {
    StartupAuthError::Plain(format!(
        concat!(
            "Unsupported legacy dotted auth configuration key{}: {}. Rewrite config.yml manually using canonical nested YAML (no automatic migration):\n",
            "auth:\n",
            "  «redacted»\n",
            "    url: <broker-url>\n",
            "    token: «redacted»\n",
            "  credentialRankingMode: balanced\n",
            "  credentialPins:\n",
            "    <provider>: id:<positive-id>\n",
            "  credentialPreferences:\n",
            "    <provider>:\n",
            "      - <email>\n",
            "      - <email>: <max used percent, above 0 and at most 100>\n",
            "Do not copy secret values into command output; rewrite the file by hand."
        ),
        if keys.len() == 1 { "" } else { "s" },
        keys.join(", ")
    ))
}

/// YAML 맵 키를 JS 객체 키 글로 바꾼다(`Object.entries`).
fn key_text(k: &Yaml) -> String {
    match k {
        Yaml::String(s) => s.clone(),
        Yaml::Number(n) => n.to_string(),
        Yaml::Bool(b) => b.to_string(),
        Yaml::Null => "null".into(),
        Yaml::Tagged(t) => key_text(&t.value),
        other => serde_yaml_ng::to_string(other).unwrap_or_default().trim().to_string(),
    }
}

fn untag(v: &Yaml) -> &Yaml {
    match v {
        Yaml::Tagged(t) => untag(&t.value),
        other => other,
    }
}

/// 원본 `asRecord`: 배열이 아닌 객체만.
fn as_record(v: &Yaml) -> Option<Vec<(String, &Yaml)>> {
    match untag(v) {
        Yaml::Mapping(m) => Some(m.iter().map(|(k, v)| (key_text(k), v)).collect()),
        _ => None,
    }
}

fn field<'a>(record: &[(String, &'a Yaml)], key: &str) -> Option<&'a Yaml> {
    record.iter().rev().find(|(k, _)| k == key).map(|(_, v)| *v)
}

fn as_str(v: &Yaml) -> Option<&str> {
    match untag(v) {
        Yaml::String(s) => Some(s),
        _ => None,
    }
}

/// `[^@\s]+@[^@\s]+` 전체 일치.
fn is_email_body(s: &str) -> bool {
    let mut parts = s.split('@');
    let (Some(a), Some(b), None) = (parts.next(), parts.next(), parts.next()) else { return false };
    !a.is_empty() && !b.is_empty() && !s.chars().any(char::is_whitespace)
}

/// 원본 `parsePersistedCredentialSelector`.
pub fn parse_persisted_selector(raw: &str) -> Option<Selector> {
    let t = raw.trim();
    if let Some(id) = t.strip_prefix("id:")
        && id.starts_with(|c: char| ('1'..='9').contains(&c))
        && id.chars().all(|c| c.is_ascii_digit())
    {
        return Some(Selector { kind: "id", value: id.to_string() });
    }
    if let Some(email) = t.strip_prefix("email:")
        && is_email_body(email)
    {
        return Some(Selector { kind: "email", value: email.to_string() });
    }
    if let Some(account) = t.strip_prefix("account:")
        && !account.is_empty()
        && !account.chars().any(char::is_whitespace)
    {
        return Some(Selector { kind: "account", value: account.to_string() });
    }
    None
}

/// 원본 `parsePreferenceAccount`(`f8db01fc6f`): 맨 이메일·`email:`·`account:`·`org:<조직 id>`.
/// 숫자 행 id는 저장소 신원에 묶이므로 받지 않는다.
pub fn parse_preference_account(raw: &str) -> Option<Selector> {
    let t = raw.trim();
    if let Some(s) = parse_persisted_selector(t) {
        return (s.kind != "id").then_some(s);
    }
    if let Some(org) = t.strip_prefix("org:")
        && !org.is_empty()
        && !org.chars().any(char::is_whitespace)
    {
        return Some(Selector { kind: "org", value: org.to_string() });
    }
    (is_email_body(t) && !t.split('@').next().unwrap_or_default().contains(':')).then(|| Selector { kind: "email", value: t.to_string() })
}

fn number(v: &Yaml) -> Option<f64> {
    match untag(v) {
        Yaml::Number(n) => n.as_f64(),
        _ => None,
    }
}

/// 원본 `parseCredentialPreferenceEntry`.
fn parse_preference_entry(v: &Yaml) -> Option<Preference> {
    if let Some(s) = as_str(v) {
        return parse_preference_account(s).map(|selector| Preference { selector, max_used_fraction: None });
    }
    let record = as_record(v)?;
    let [(account, cap)] = record.as_slice() else { return None };
    let selector = parse_preference_account(account)?;
    let cap = number(cap).filter(|c| c.is_finite() && *c > 0.0 && *c <= 100.0)?;
    Some(Preference { selector, max_used_fraction: (cap != 100.0).then_some(cap / 100.0) })
}

/// 원본 `parseCredentialPreferenceList`: 계정 하나 또는 비어 있지 않은 목록. 같은 계정이 두 번 나오면 통째로 거절한다.
pub fn parse_preference_list(v: &Yaml) -> Option<Vec<Preference>> {
    let raw: Vec<&Yaml> = match untag(v) {
        Yaml::Sequence(items) => items.iter().collect(),
        _ => vec![v],
    };
    if raw.is_empty() {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in raw {
        let entry = parse_preference_entry(item)?;
        let case_insensitive = matches!(entry.selector.kind, "email" | "org");
        let key = format!("{}:{}", entry.selector.kind, if case_insensitive { entry.selector.value.to_lowercase() } else { entry.selector.value.clone() });
        if !seen.insert(key) {
            return None;
        }
        out.push(entry);
    }
    Some(out)
}

fn bad_provider(p: &str) -> bool {
    p.is_empty() || p.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f)
}

/// 원본 `resolveRankingMode`.
fn ranking(v: Option<&Yaml>) -> Option<RankingMode> {
    v.and_then(as_str).and_then(RankingMode::parse)
}

/// 원본 `resolveNestedBrokerValue`: `$이름`이면 환경 변수(프로젝트 `.env`는 보지 않는다), 아니면 그 글.
fn nested_value(raw: Option<&str>) -> Option<String> {
    let t = raw?.trim();
    if t.is_empty() {
        return None;
    }
    match t.strip_prefix('$') {
        Some(name) if name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => std::env::var(name).ok(),
        _ => Some(t.to_string()),
    }
}

/// 원본 `canonicalBrokerUrl`.
fn canonical_broker_url(raw: &str) -> Result<String, StartupAuthError> {
    let url = url::Url::parse(raw).map_err(|_| StartupAuthError::Plain("Auth broker URL is invalid.".into()))?;
    if !matches!(url.scheme(), "http" | "https") || !url.username().is_empty() || url.password().is_some() {
        return Err(StartupAuthError::Plain("Auth broker URL must be an HTTP(S) origin without credentials.".into()));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(StartupAuthError::Plain("Auth broker URL must not contain a query or fragment.".into()));
    }
    let mut url = url;
    let path = url.path().trim_end_matches('/').to_string();
    url.set_path(&path);
    Ok(url.to_string().trim_end_matches('/').to_string())
}

/// 원본 `resolveStartupAuthConfig`(`agentDir`의 `config.yml`과 신뢰하는 환경 변수).
/// `agent_db`는 저장소 신원(`local:<절대 경로>`), `token_file`은 브로커 토큰 파일(`<설정 루트>/auth-broker.token`)이다.
pub fn resolve(config_yml: &Path, agent_db: &Path, token_file: &Path, home: &Path) -> Result<StartupAuth, StartupAuthError> {
    let display_path = shorten_path(config_yml, home);
    let err = |kind: Kind| StartupAuthError::Config { kind, display_path: display_path.clone() };
    let mut snapshot = StartupAuth { credential_store_identity: format!("local:{}", absolute_str(agent_db)), ..StartupAuth::default() };
    let raw = match std::fs::read(config_yml) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err(err(Kind::Unreadable)),
    };
    let parsed: Option<Yaml> = if raw.trim().is_empty() { None } else { Some(serde_yaml_ng::from_str(&raw).map_err(|_| err(Kind::InvalidYaml))?) };
    let mut auth_rec: Option<Vec<(String, &Yaml)>> = None;
    if let Some(root) = parsed.as_ref() {
        let root = as_record(root).ok_or_else(|| err(Kind::NonMappingRoot))?;
        let legacy: Vec<String> = root.iter().map(|(k, _)| k.clone()).filter(|k| LEGACY_LITERAL_AUTH_KEYS.contains(&k.as_str())).collect();
        if !legacy.is_empty() {
            return Err(legacy_key_error(&legacy));
        }
        if let Some(auth) = field(&root, "auth") {
            let auth = as_record(auth).ok_or_else(|| err(Kind::InvalidAuth))?;
            for (section, kind) in [("broker", Kind::InvalidBroker), ("gateway", Kind::InvalidGateway)] {
                let Some(v) = field(&auth, section) else { continue };
                let rec = as_record(v).ok_or_else(|| err(kind))?;
                if ["url", "token"].iter().any(|k| field(&rec, k).is_some_and(|v| as_str(v).is_none())) {
                    return Err(err(kind));
                }
            }
            if let Some(v) = field(&auth, "credentialRankingMode")
                && ranking(Some(v)).is_none()
            {
                return Err(err(Kind::InvalidRankingMode));
            }
            if let Some(v) = field(&auth, "credentialPins") {
                let pins = as_record(v).ok_or_else(|| err(Kind::InvalidCredentialPins))?;
                for (provider, selector) in pins {
                    let provider = provider.trim().to_string();
                    let selector = as_str(selector).filter(|s| parse_persisted_selector(s).is_some());
                    match selector {
                        Some(s) if !bad_provider(&provider) => upsert(&mut snapshot.pins, provider, s.trim().to_string()),
                        _ => return Err(err(Kind::InvalidCredentialPins)),
                    }
                }
            }
            if let Some(v) = field(&auth, "credentialPreferences") {
                let prefs = as_record(v).ok_or_else(|| err(Kind::InvalidCredentialPreferences))?;
                for (provider, list) in prefs {
                    let provider = provider.trim().to_string();
                    match parse_preference_list(list) {
                        Some(entries) if !bad_provider(&provider) => upsert(&mut snapshot.preferences, provider, entries),
                        _ => return Err(err(Kind::InvalidCredentialPreferences)),
                    }
                }
            }
            snapshot.pin_store_identity = field(&auth, "credentialPinStoreIdentity").and_then(as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            auth_rec = Some(auth);
        }
    }
    let broker = auth_rec.as_ref().and_then(|a| field(a, "broker")).and_then(as_record);
    let env = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
    let nested_raw = broker.as_ref().and_then(|b| field(b, "url")).and_then(as_str);
    let mut url = env("GJC_AUTH_BROKER_URL");
    if url.is_none() {
        let nested = nested_value(nested_raw);
        if nested_raw.is_some_and(|r| !r.trim().is_empty()) && nested.is_none() {
            return Err(err(Kind::InvalidBroker));
        }
        url = nested;
    }
    if let Some(u) = url {
        let u = canonical_broker_url(&u)?;
        let config_token = nested_value(broker.as_ref().and_then(|b| field(b, "token")).and_then(as_str));
        let file_token = || std::fs::read_to_string(token_file).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty());
        if env("GJC_AUTH_BROKER_TOKEN").or(config_token).or_else(file_token).is_none() {
            return Err(StartupAuthError::Plain(format!(
                "An auth broker URL is configured but no bearer token is available. Set GJC_AUTH_BROKER_TOKEN, the nested `auth.broker.token` config entry, or place one at {}.",
                token_file.display()
            )));
        }
        snapshot.credential_store_identity = format!("broker:{u}");
        snapshot.broker_url = Some(u);
    }
    snapshot.ranking_mode = std::env::var("GJC_CREDENTIAL_RANKING_MODE")
        .ok()
        .and_then(|v| RankingMode::parse(&v))
        .or_else(|| ranking(auth_rec.as_ref().and_then(|a| field(a, "credentialRankingMode"))))
        .unwrap_or_default();
    Ok(snapshot)
}

/// 이 프로세스의 시작 인증 설정(원본은 `main.ts`가 한 번 풀어 세션 생성마다 넘긴다). 루트 실행 입구가 채운다.
fn installed() -> &'static std::sync::Mutex<Option<StartupAuth>> {
    static SNAPSHOT: std::sync::OnceLock<std::sync::Mutex<Option<StartupAuth>>> = std::sync::OnceLock::new();
    SNAPSHOT.get_or_init(Default::default)
}

/// 풀린 설정을 이 프로세스의 것으로 둔다: 순위 방식과 설정한 선호 목록(저장 공급자 이름 기준)을 자격 선택에 건다.
pub fn install(snapshot: StartupAuth, storage_of: impl Fn(&str) -> String) {
    *crate::usage_rank::ranking_mode().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot.ranking_mode;
    let mut prefs = crate::auth_store::configured_preferences().lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    prefs.clear();
    for (provider, list) in &snapshot.preferences {
        prefs.insert(storage_of(provider), list.clone());
    }
    *installed().lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(snapshot);
}

/// 설치한 설정(없으면 `None`: 루트 입구를 거치지 않은 시험 등).
pub fn current() -> Option<StartupAuth> {
    installed().lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// JS 객체 키처럼 같은 키를 다시 쓰면 값만 바뀌고 자리는 처음 자리다.
fn upsert<T>(list: &mut Vec<(String, T)>, key: String, value: T) {
    match list.iter_mut().find(|(k, _)| *k == key) {
        Some(slot) => slot.1 = value,
        None => list.push((key, value)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(cfg: &str) -> Result<StartupAuth, String> {
        let dir = std::env::temp_dir().join(format!("startup-auth-{}-{}", std::process::id(), cfg.len()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yml");
        std::fs::write(&path, cfg).unwrap();
        let out = resolve(&path, &dir.join("agent.db"), &dir.join("auth-broker.token"), Path::new("/nonexistent-home")).map_err(|e| e.to_string());
        std::fs::remove_dir_all(&dir).ok();
        out.map_err(|e| e.lines().next().unwrap_or_default().rsplit(": ").next().unwrap_or_default().to_string())
    }

    #[test]
    fn 영속_선택자_문법() {
        assert_eq!(parse_persisted_selector(" id:12 "), Some(Selector { kind: "id", value: "12".into() }));
        assert_eq!(parse_persisted_selector("id:0"), None);
        assert_eq!(parse_persisted_selector("id:01"), None);
        assert_eq!(parse_persisted_selector("email:a@b"), Some(Selector { kind: "email", value: "a@b".into() }));
        assert_eq!(parse_persisted_selector("email:a@b@c"), None);
        assert_eq!(parse_persisted_selector("account:x y"), None);
        assert_eq!(parse_persisted_selector("a@b.c"), None);
        assert_eq!(parse_preference_account("a@b.c"), Some(Selector { kind: "email", value: "a@b.c".into() }));
        assert_eq!(parse_preference_account("org:ws-123"), Some(Selector { kind: "org", value: "ws-123".into() }));
        assert_eq!(parse_preference_account("org:Acme Team"), None);
        assert_eq!(parse_preference_account("id:3"), None);
        assert_eq!(parse_preference_account("project:p"), None);
        assert_eq!(run("auth:\n  credentialPreferences:\n    openai-codex: [org:WS-1, org:ws-1]\n").unwrap_err(), "invalid-credential-preferences.");
        // `org:` preference designates only when exactly one active OAuth row holds that organizationId.
        let r1 = StoredCredential { id: 1, provider: "openai-codex".into(), kind: "oauth".into(), data: r#"{"email":"a@b.c","organizationId":"ws-1","organizationName":"Personal"}"#.into() };
        let r2 = StoredCredential { id: 2, provider: "openai-codex".into(), kind: "oauth".into(), data: r#"{"email":"a@b.c","organizationId":"ws-2","organizationName":"Team"}"#.into() };
        let r3 = StoredCredential { id: 3, provider: "openai-codex".into(), kind: "oauth".into(), data: r#"{"email":"other@b.c","organizationId":"ws-2"}"#.into() };
        let sel1 = parse_preference_account("org:WS-1").unwrap();
        let sel2 = parse_preference_account("org:ws-2").unwrap();
        let sel_name = parse_preference_account("org:Personal").unwrap();
        assert_eq!(sel1.designated(&[r1.clone(), r2.clone()], "openai-codex").map(|r| r.id), Some(1));
        assert_eq!(sel_name.designated(&[r1.clone(), r2.clone()], "openai-codex"), None, "display name must not match org: preference");
        assert_eq!(sel2.designated(&[r1, r2, r3], "openai-codex"), None, "ambiguous org: must designate nothing");
    }

    #[test]
    fn 설정_모양_오류() {
        assert_eq!(run("auth:\n  credentialPins:\n    cp: bogus\n").unwrap_err(), "invalid-credential-pins.");
        assert_eq!(run("auth:\n  credentialPreferences:\n    cp: [a@b.c, email:A@b.c]\n").unwrap_err(), "invalid-credential-preferences.");
        assert_eq!(run("auth:\n  credentialPreferences:\n    cp:\n      - a@b.c: 0\n").unwrap_err(), "invalid-credential-preferences.");
        assert_eq!(run("auth:\n").unwrap_err(), "invalid-auth.");
        assert_eq!(run("- a\n").unwrap_err(), "non-mapping-root.");
        assert_eq!(run("auth: [\n").unwrap_err(), "invalid-yaml.");
        assert_eq!(run("auth:\n  credentialRankingMode: fast\n").unwrap_err(), "invalid-ranking-mode.");
        assert_eq!(run("auth:\n  gateway:\n    token: [x]\n").unwrap_err(), "invalid-gateway.");
    }

    #[test]
    fn 선호_상한과_고정() {
        let s = run("auth:\n  credentialPins:\n    ' cp ': ' email:c@b.c '\n  credentialPreferences:\n    cp:\n      - c@b.c: 50\n      - b@b.c: 100\n").unwrap();
        assert_eq!(s.pins, vec![("cp".to_string(), "email:c@b.c".to_string())]);
        let prefs = &s.preferences[0].1;
        assert_eq!(prefs[0].max_used_fraction, Some(0.5));
        assert_eq!(prefs[1].max_used_fraction, None);
        assert!(run("   \n").unwrap().pins.is_empty());
    }
}
