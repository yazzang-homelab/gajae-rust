//! `gjc accounts [ACTION] [PROVIDER] [SELECTOR...]`. 원본 `commands/accounts.ts`·`cli/accounts-cli.ts`.
//!
//! - `list`: 저장 자격·API 키 출처의 비밀 없는 인벤토리(`account_inventory::build_inventory`).
//! - `check`: 출처를 차례로 조회해 건강을 판정한다(`account_inventory::check_inventory`). 실패가 하나라도 있으면 종료 1.
//! - `pin`: 전역 `auth.credentialPins`에 `id:<행>` 고정을 쓴다(`--persistent` 필수).
//! - `prefer`: 전역 `auth.credentialPreferences`에 이식 가능한 계정(이메일·`account:`) 차례를 쓴다.
//! - `logout`: 로컬 저장 행을 지우고, 지운 행을 가리키던 전역 고정을 함께 지운다.
//!
//! 원본과 다른 점: 인증 브로커(`auth.broker.url`)가 설정되어 있으면 이 구현은 브로커 저장소를 쓰지 못하므로 처리 안 된 오류로 멈춘다
//! (`logout`은 원본과 같은 안내 오류).

use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

use super::config::{js_json_pretty, persist, read_raw_global};
use super::quick_lane::js_trim;
use super::{ArgDef, CliParseError, CommandDef, FlagDef, Io, parse, render_command_help};
use crate::account_inventory::{self, InventoryInput, env_api_key};
use crate::credential_selector::{Selector, designated, storage_provider};
use gjc_session::Paths;
use gjc_session::auth_store::{AuthDb, InventoryRow};
use gjc_session::models::{CredentialEnv, ModelRegistry};
use gjc_session::startup_auth::{self, StartupAuth, StartupAuthError};
use gjc_session::usage_rank::RankingMode;

const ACTIONS: [&str; 5] = ["list", "check", "pin", "prefer", "logout"];

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("accounts", "List, check, pin, prefer, and remove stored OAuth accounts");
    d.args = vec![
        ArgDef::new("action", "Account action").options(&ACTIONS),
        ArgDef::new("provider", "Provider id"),
        ArgDef::new(
            "selector",
            "Account selector (bare email, id:, email:, account:, or org:); prefer takes several in order, each optionally =<max used percent>",
        )
        .multiple(),
    ];
    d.flags = vec![
        FlagDef::boolean("json", "Output safe machine-readable JSON"),
        FlagDef::boolean("persistent", "Required for persistent pin changes"),
        FlagDef::boolean("clear", "Clear the persistent pin or preferred accounts"),
        FlagDef::string("account", "Logout one account by row id, email, or org:<organization id or name>"),
        FlagDef::boolean("all", "Logout every OAuth account for the provider"),
    ];
    d.examples = vec![
        "gjc accounts list",
        "gjc accounts list --json",
        "gjc accounts check",
        "gjc accounts check anthropic --json",
        "gjc accounts pin anthropic me@example.com --persistent",
        "gjc accounts pin anthropic id:42 --persistent",
        "gjc accounts pin anthropic 'org:Acme Team' --persistent",
        "gjc accounts pin anthropic --clear --persistent",
        "gjc accounts prefer anthropic cheap@example.com shared@example.com=75",
        "gjc accounts prefer anthropic --clear",
        "gjc accounts logout anthropic --account me@example.com",
        "gjc accounts logout anthropic --all",
    ];
    d
}

/// 실패. `Accounts`는 원본 `AccountsCommandError`(사용자 안내), `Internal`은 그 밖의 예외(텍스트 모드에서는 처리 안 된 예외로 끝난다).
enum Fail {
    Accounts(String),
    /// `display`: 처리 안 된 예외 줄(`이름: 메시지`), `message`: `error.message`.
    Internal { display: String, message: String },
}

impl Fail {
    fn internal(message: impl Into<String>) -> Fail {
        let message = message.into();
        Fail::Internal { display: format!("Error: {message}"), message }
    }
}

impl From<StartupAuthError> for Fail {
    fn from(e: StartupAuthError) -> Fail {
        let message = match &e {
            StartupAuthError::Config { kind, display_path } => format!("Startup auth config {display_path}: {}.", kind.as_str()),
            StartupAuthError::Plain(m) => m.clone(),
        };
        Fail::Internal { display: e.to_string(), message }
    }
}

struct Flags {
    json: bool,
    persistent: bool,
    clear: bool,
    account: Option<String>,
    all: bool,
}

/// 실행 재료: 경로·자격 환경.
struct Ctx {
    paths: Paths,
    env: CredentialEnv,
}

impl Ctx {
    fn home(&self) -> std::path::PathBuf {
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map_or_else(|| self.paths.home().to_path_buf(), std::path::PathBuf::from)
    }

    /// 원본 `resolveStartupAuthConfig` + `discoverAuthStorage`(선호 목록의 같은 행 중복 검사 포함).
    fn startup(&self) -> Result<StartupAuth, Fail> {
        let home = self.home();
        let config = self.paths.config_yml();
        let snapshot = startup_auth::resolve(&config, &self.paths.agent_db(), &self.paths.config_root().join("auth-broker.token"), &home)?;
        if !snapshot.preferences.is_empty() {
            let rows = gjc_session::sqlite_ro::active_credentials(&self.paths.agent_db());
            snapshot.check_duplicate_preferences(&rows, &startup_auth::shorten_path(&config, &home), |p| storage_provider(p).to_string())?;
        }
        Ok(snapshot)
    }

    /// 원본 `withAuthStorageAndModels`: 시작 인증 설정을 풀고 오프라인 모델 레지스트리를 만든다.
    fn storage_and_models(&self) -> Result<(StartupAuth, ModelRegistry), Fail> {
        let startup = self.startup()?;
        if startup.broker_url.is_some() {
            return Err(Fail::internal(format!("{}: auth broker (GJC_AUTH_BROKER_URL, auth.broker.url) is not supported yet", crate::APP_NAME)));
        }
        let registry = ModelRegistry::load(&self.paths).map_err(Fail::internal)?;
        Ok((startup, registry))
    }

    fn inventory_rows(&self, provider: &str) -> Vec<InventoryRow> {
        if !self.paths.agent_db().is_file() {
            return Vec::new();
        }
        AuthDb::new(&self.paths.agent_db()).list_all(provider).unwrap_or_default()
    }
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    let parsed = parse(def, argv)?;
    let Some(action) = parsed.arg("action") else {
        io.print(&render_command_help(crate::APP_NAME, "accounts", def));
        return Ok(());
    };
    let flags = Flags {
        json: parsed.flag_bool("json") == Some(true),
        persistent: parsed.flag_bool("persistent") == Some(true),
        clear: parsed.flag_bool("clear") == Some(true),
        account: parsed.flag_str("account").map(str::to_string),
        all: parsed.flag_bool("all") == Some(true),
    };
    let provider = parsed.arg("provider");
    let selectors: Vec<String> = parsed.arg_all("selector").cloned().unwrap_or_default();
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            io.eprintln(&e);
            io.code = 1;
            return Ok(());
        }
    };
    let ctx = Ctx { env: CredentialEnv::from_paths(&paths), paths };
    let result = match action {
        "list" => run_list(&ctx, &flags, io),
        "check" => run_check(&ctx, provider, &flags, io),
        "pin" if selectors.len() > 1 => Err(Fail::Accounts("Pin takes one selector; use `gjc accounts prefer` for an ordered list.".into())),
        "pin" => run_pin(&ctx, provider, selectors.first().map(String::as_str), &flags, io),
        "prefer" => run_prefer(&ctx, provider, &selectors, &flags, io),
        _ => run_logout(&ctx, provider, &flags, io),
    };
    match result {
        Ok(()) => {}
        Err(fail) if flags.json => {
            io.code = 1;
            let (code, message) = match fail {
                Fail::Accounts(m) => ("accounts-error", clean_reason(&m).unwrap_or_else(|| "Command failed.".into())),
                Fail::Internal { message, .. } => {
                    io.eprintln(&format!("accounts command failed: {}", clean_reason(&message).unwrap_or_else(|| "Command failed.".into())));
                    ("internal-error", "Accounts command failed; see stderr for diagnostics.".to_string())
                }
            };
            write_json(io, &serde_json::json!({ "ok": false, "error": { "code": code, "message": message } }));
        }
        Err(Fail::Accounts(m)) => {
            io.eprintln(&m);
            io.code = 1;
        }
        Err(Fail::Internal { display, .. }) => {
            io.eprintln(&crate::credential_selector::uncaught(display));
            io.code = 1;
        }
    }
    Ok(())
}

fn write_json(io: &mut Io, value: &Value) {
    io.println(&js_json_pretty(value));
}

fn write_text(io: &mut Io, lines: &[String]) {
    io.println(&lines.join("\n"));
}

static BEARER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)bearer\s+[^\s,;]+").expect("정규식"));
static SECRET_KV: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(api[_-]?key|token|secret|authorization)[=:]\s*[^\s,;]+").expect("정규식"));
static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\r\n\t ]+").expect("정규식"));

/// 원본 `cleanReason`.
fn clean_reason(value: &str) -> Option<String> {
    let reason = BEARER.replace_all(value, "Bearer [redacted]");
    let reason = SECRET_KV.replace_all(&reason, "${1}=[redacted]");
    let reason = WS.replace_all(&reason, " ");
    let mut reason = js_trim(&reason).to_string();
    if reason.encode_utf16().count() > 256 {
        reason = format!("{}...", String::from_utf16_lossy(&reason.encode_utf16().take(253).collect::<Vec<u16>>()));
    }
    (!reason.is_empty()).then_some(reason)
}

/// 원본 `canonicalProvider`.
fn canonical_provider(provider: Option<&str>) -> Result<String, Fail> {
    let value = provider.map(js_trim).unwrap_or_default();
    if value.is_empty() {
        return Err(Fail::Accounts("A provider is required.".into()));
    }
    if value.chars().any(|c| (c as u32) < 0x20 || c as u32 == 0x7f) {
        return Err(Fail::Accounts("Provider contains invalid control characters.".into()));
    }
    Ok(storage_provider(value).to_string())
}

static SEL_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^id:[1-9]\d*$").expect("정규식"));
static SEL_EMAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^email:[^@\s]+@[^@\s]+$").expect("정규식"));
static SEL_ACCOUNT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^account:\S+$").expect("정규식"));
static SEL_ORG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^org:\S").expect("정규식"));
static SEL_BARE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[^@\s]+@[^@\s]+$").expect("정규식"));

/// 원본 `selectorFromInput`.
fn selector_from_input(raw: &str) -> Result<Selector, Fail> {
    let value = js_trim(raw);
    let sel = |kind: &'static str, v: &str| Selector { kind, value: v.to_string() };
    if SEL_ID.is_match(value) {
        return Ok(sel("id", &value[3..]));
    }
    if SEL_EMAIL.is_match(value) {
        return Ok(sel("email", &value[6..]));
    }
    if SEL_ACCOUNT.is_match(value) {
        return Ok(sel("account", &value[8..]));
    }
    if SEL_ORG.is_match(value) {
        return Ok(sel("org", js_trim(&value[4..])));
    }
    if SEL_BARE.is_match(value) {
        return Ok(sel("email", value));
    }
    Err(Fail::Accounts(
        "Pin target must be a bare email or an id:<row-id>, email:<email>, account:<account-id>, or org:<organization id or name> selector.".into(),
    ))
}

// ─────────────────────────────── 인벤토리 행 ───────────────────────────────

fn field<'a>(row: &'a InventoryRow, key: &str) -> Option<&'a str> {
    if row.kind != "oauth" {
        return None;
    }
    row.data.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// 원본 `formatOAuthIdentityLabel`(OAuth 행만).
fn identity_label(row: &InventoryRow) -> Option<String> {
    if row.kind != "oauth" {
        return None;
    }
    let base = field(row, "email").or_else(|| field(row, "accountId")).or_else(|| field(row, "projectId"));
    let org = field(row, "organizationName").map(js_trim).filter(|o| !o.is_empty());
    match (base, org) {
        (base, None) => base.map(str::to_string),
        (Some(b), Some(o)) => Some(format!("{b} ({o})")),
        (None, Some(o)) => Some(o.to_string()),
    }
}

/// 원본 `formatCandidate`.
fn format_candidate(row: &InventoryRow) -> String {
    format!("  id={} {}{}", row.id, identity_label(row).unwrap_or_else(|| "(no identity)".into()), if row.disabled_cause.is_some() { " [disabled]" } else { "" })
}

fn org_matches(row: &InventoryRow, wanted: &str) -> bool {
    let wanted = js_trim(wanted).to_lowercase();
    !wanted.is_empty() && ["organizationId", "organizationName"].iter().any(|k| field(row, k).is_some_and(|v| js_trim(v).to_lowercase() == wanted))
}

/// 원본 `selectOrganizationMatches`: 조직 id가 정확히 같은 행이 있으면 그것만.
fn select_organization_matches<'a>(rows: &[&'a InventoryRow], value: &str) -> Vec<&'a InventoryRow> {
    let wanted = js_trim(value).to_lowercase();
    let matches: Vec<&InventoryRow> = rows.iter().copied().filter(|r| org_matches(r, &wanted)).collect();
    let exact: Vec<&InventoryRow> = matches.iter().copied().filter(|r| field(r, "organizationId").is_some_and(|v| js_trim(v).to_lowercase() == wanted)).collect();
    if exact.is_empty() { matches } else { exact }
}

/// 원본 `resolveOAuthPinTarget`: 활성 OAuth 행 하나로 좁히고 그 행 id를 돌려준다.
fn resolve_pin_target(ctx: &Ctx, registry: &ModelRegistry, provider: &str, selector: &Selector) -> Result<i64, Fail> {
    let shown = format!("{}:{}", selector.kind, selector.value);
    if registry.config_key_override(provider).is_some() || env_api_key(provider, &ctx.env, &ctx.home()).is_some() {
        return Err(Fail::Accounts(format!(
            "Credential selector {shown} cannot be used for {provider} while an API-key override is active; remove the override or choose AUTO"
        )));
    }
    let all_rows = ctx.inventory_rows(provider);
    let stored: Vec<_> = registry.stored_credentials().iter().filter(|c| c.provider == provider).collect();
    let matching: Vec<i64> = designated(&stored, selector).iter().map(|c| c.id).collect();
    let rows: Vec<&InventoryRow> = all_rows.iter().filter(|r| matching.contains(&r.id) && r.disabled_cause.is_none() && r.kind == "oauth").collect();
    match rows.as_slice() {
        [] => {
            if selector.kind == "id" && all_rows.iter().any(|r| r.id.to_string() == selector.value && r.kind == "api_key") {
                return Err(Fail::Accounts(format!("Credential {} is an API-key row and cannot be pinned; choose an OAuth account", selector.value)));
            }
            if !all_rows.is_empty() && all_rows.iter().all(|r| r.kind == "api_key") {
                return Err(Fail::Accounts(format!("Provider {provider} has no OAuth credentials to pin")));
            }
            Err(Fail::Accounts(format!("No active OAuth credential found for {provider} matching {shown}; run /login {provider} or choose AUTO")))
        }
        [one] => Ok(one.id),
        many => {
            let ids: Vec<String> = many.iter().map(|r| r.id.to_string()).collect();
            Err(Fail::Accounts(format!("Selector {shown} matches multiple OAuth credentials (ids: {}); choose one with id:<row-id>", ids.join(", "))))
        }
    }
}

// ─────────────────────────────── 설정 쓰기 ───────────────────────────────

fn as_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

/// 원본 `Settings.init()` + `commitAtomicBatchWithCurrent`: 지금 전역 층을 보고 패치를 만든다.
/// 밀린 버전 표지는 패치가 없어도 쓴다(원본은 읽기만 해도 마이그레이션해 저장한다).
fn commit_with_current(paths: &Paths, build: impl FnOnce(&Value) -> Result<Vec<(String, Option<Value>)>, Fail>) -> Result<(), Fail> {
    let (current, pending) = read_raw_global(paths).map_err(Fail::internal)?;
    let mut patches = Vec::new();
    if pending {
        patches.push(("configSchemaVersion".to_string(), Some(Value::from(gjc_session::settings_migrate::CONFIG_SCHEMA_VERSION))));
    }
    match build(&current) {
        Ok(more) => patches.extend(more),
        Err(fail) => {
            // 원본 `Settings.init()`은 묶음이 거절되어도 이미 마이그레이션한 버전 표지를 저장한다.
            let _ = persist(paths, &patches);
            return Err(fail);
        }
    }
    persist(paths, &patches).map_err(|e| Fail::internal(format!("Failed to persist settings: {e}")))
}

/// 원본 `pinsFromCurrent`.
fn pins_from_current(current: &Value) -> Result<Map<String, Value>, Fail> {
    let Some(auth) = current.get("auth") else { return Ok(Map::new()) };
    let Some(auth) = auth.as_object() else {
        return Err(Fail::Accounts("Global auth configuration is malformed; no pin was written.".into()));
    };
    let Some(raw) = auth.get("credentialPins") else { return Ok(Map::new()) };
    match raw.as_object() {
        Some(pins) if pins.values().all(Value::is_string) => Ok(pins.iter().map(|(k, v)| (k.clone(), Value::from(js_trim(v.as_str().unwrap_or_default())))).collect()),
        _ => Err(Fail::Accounts("Global auth.credentialPins is malformed; no pin was written.".into())),
    }
}

fn is_id_pin(v: &Value) -> bool {
    v.as_str().is_some_and(|s| s.starts_with("id:"))
}

/// 원본 `writePersistentPin`.
fn write_persistent_pin(paths: &Paths, provider: &str, selector: Option<&str>, clear: bool, store_identity: Option<&str>) -> Result<(), Fail> {
    commit_with_current(paths, |current| {
        let mut pins = pins_from_current(current)?;
        let existing = as_record(current.get("auth")).and_then(|a| a.get("credentialPinStoreIdentity")).and_then(Value::as_str).map(js_trim);
        if pins.values().any(is_id_pin)
            && let Some(identity) = store_identity
            && existing != Some(identity)
        {
            pins.retain(|_, v| !is_id_pin(v));
        }
        if clear {
            pins.shift_remove(provider);
        } else if let Some(selector) = selector {
            pins.insert(provider.to_string(), Value::from(selector));
        }
        let has_numeric = pins.values().any(is_id_pin);
        let mut patches = vec![("auth.credentialPins".to_string(), Some(Value::Object(pins)))];
        if has_numeric {
            match store_identity {
                Some(identity) if existing.is_none_or(|e| e == identity) => {
                    patches.push(("auth.credentialPinStoreIdentity".to_string(), Some(Value::from(identity))));
                }
                _ if !clear => return Err(Fail::Accounts("Numeric persistent pins require a credential-store identity; no pin was written.".into())),
                _ => {}
            }
        } else {
            patches.push(("auth.credentialPinStoreIdentity".to_string(), None));
        }
        Ok(patches)
    })
}

/// 원본 `writePersistentPreferences`.
fn write_persistent_preferences(paths: &Paths, provider: &str, entries: Option<Vec<Value>>) -> Result<(), Fail> {
    commit_with_current(paths, |current| {
        let empty = Map::new();
        let auth = match current.get("auth") {
            None => Some(&empty),
            Some(a) => a.as_object(),
        };
        let preferences = auth.and_then(|a| match a.get("credentialPreferences") {
            None => Some(&empty),
            Some(p) => p.as_object(),
        });
        let (Some(_), Some(preferences)) = (auth, preferences) else {
            return Err(Fail::Accounts("Global auth.credentialPreferences is malformed; no preference was written.".into()));
        };
        let mut next = preferences.clone();
        match entries {
            Some(entries) => {
                next.insert(provider.to_string(), Value::Array(entries));
            }
            None => {
                next.shift_remove(provider);
            }
        }
        Ok(vec![("auth.credentialPreferences".to_string(), Some(Value::Object(next)))])
    })
}

/// 원본 `selectorMatchesRemovedRow`.
fn selector_matches_removed_row(selector: &str, provider: &str, inventory: &[InventoryRow], removed: &[i64]) -> bool {
    let Some(parsed) = startup_auth::parse_persisted_selector(selector) else { return false };
    if parsed.kind == "id" {
        return parsed.value.parse::<i64>().is_ok_and(|id| removed.contains(&id));
    }
    inventory.iter().any(|row| {
        row.provider == provider
            && removed.contains(&row.id)
            && match parsed.kind {
                "email" => field(row, "email").is_some_and(|e| js_trim(e).to_lowercase() == js_trim(&parsed.value).to_lowercase()),
                "account" => field(row, "accountId") == Some(parsed.value.as_str()),
                "org" => field(row, "organizationId").is_some_and(|o| js_trim(o).to_lowercase() == js_trim(&parsed.value).to_lowercase()),
                _ => field(row, "projectId") == Some(parsed.value.as_str()),
            }
    })
}

/// 원본 `clearPersistentPinForRemovedRows`: 지운 행을 가리키던 전역 고정만 지운다.
pub(crate) fn clear_persistent_pin_for_removed_rows(paths: &Paths, provider: &str, inventory: &[InventoryRow], removed: &[i64]) -> Result<(), String> {
    if removed.is_empty() {
        return Ok(());
    }
    let result = commit_with_current(paths, |current| {
        let Some(pins) = as_record(as_record(current.get("auth")).and_then(|a| a.get("credentialPins"))) else { return Ok(Vec::new()) };
        let Some(selector) = pins.get(provider).and_then(Value::as_str) else { return Ok(Vec::new()) };
        if !selector_matches_removed_row(selector, provider, inventory, removed) {
            return Ok(Vec::new());
        }
        let mut next = pins.clone();
        next.shift_remove(provider);
        let numeric = next.values().any(is_id_pin);
        let mut patches = vec![("auth.credentialPins".to_string(), Some(Value::Object(next)))];
        if !numeric {
            patches.push(("auth.credentialPinStoreIdentity".to_string(), None));
        }
        Ok(patches)
    });
    result.map_err(|f| match f {
        Fail::Accounts(m) | Fail::Internal { message: m, .. } => m,
    })
}

// ─────────────────────────────── 동작 ───────────────────────────────

fn inventory_input<'a>(ctx: &'a Ctx, registry: &'a ModelRegistry, agent_db: &'a std::path::Path, home: &'a std::path::Path, provider: Option<&'a str>) -> InventoryInput<'a> {
    InventoryInput { agent_db, registry, env: &ctx.env, home, runtime_key_provider: None, provider, now_ms: None }
}

/// 원본 `runList`.
fn run_list(ctx: &Ctx, flags: &Flags, io: &mut Io) -> Result<(), Fail> {
    let (_, registry) = ctx.storage_and_models()?;
    let (agent_db, home) = (ctx.paths.agent_db(), ctx.home());
    let snapshot = account_inventory::build_inventory(&inventory_input(ctx, &registry, &agent_db, &home, None));
    if flags.json {
        let accounts: Vec<Value> = snapshot.rows.iter().map(account_inventory::row_json).collect();
        let generated_at = snapshot.generated_at.floor() as i64;
        write_json(io, &serde_json::json!({ "ok": true, "generatedAt": generated_at, "generation": snapshot.generation, "accounts": accounts }));
        return Ok(());
    }
    if snapshot.rows.is_empty() {
        write_text(io, &["No stored accounts or configured API-key sources.".to_string()]);
        return Ok(());
    }
    let lines: Vec<String> = snapshot
        .rows
        .iter()
        .map(|a| {
            format!(
                "{}\tid={}\t{}\t{}\t{}\t{}\thealth={}\tusage={}",
                a.provider,
                a.id,
                a.credential_kind,
                a.identity_label.as_deref().unwrap_or("(no identity)"),
                a.source,
                if a.disabled { "disabled" } else { "active" },
                a.health.status,
                a.usage.as_ref().map_or("unknown", |u| u.freshness)
            )
        })
        .collect();
    write_text(io, &lines);
    Ok(())
}

/// 원본 `runCheck`.
fn run_check(ctx: &Ctx, provider_arg: Option<&str>, flags: &Flags, io: &mut Io) -> Result<(), Fail> {
    let provider = match provider_arg {
        Some(p) => Some(canonical_provider(Some(p))?),
        None => None,
    };
    let (_, registry) = ctx.storage_and_models()?;
    let (agent_db, home) = (ctx.paths.agent_db(), ctx.home());
    let snapshot = account_inventory::check_inventory(&inventory_input(ctx, &registry, &agent_db, &home, provider.as_deref()));
    let mut checks: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    let mut failed = false;
    for row in snapshot.rows.iter().filter(|r| provider.as_deref().is_none_or(|p| r.provider == p)) {
        let (ok, status) = match row.health.status {
            "ok" => (Value::Bool(true), "ok"),
            "failed" => (Value::Bool(false), "failed"),
            _ => (Value::Null, "unknown"),
        };
        failed |= ok == Value::Bool(false);
        let reason = row.health.reason.as_deref().and_then(clean_reason);
        let mut m = Map::new();
        m.insert("id".into(), Value::from(row.id.as_str()));
        m.insert("provider".into(), Value::from(row.provider.as_str()));
        m.insert("kind".into(), Value::from(row.credential_kind));
        m.insert("source".into(), Value::from(row.source));
        if let Some(identity) = &row.identity_label {
            m.insert("identity".into(), Value::from(identity.as_str()));
        }
        m.insert("ok".into(), ok);
        m.insert("status".into(), Value::from(status));
        if let Some(reason) = &reason {
            m.insert("reason".into(), Value::from(reason.as_str()));
        }
        checks.push(Value::Object(m));
        lines.push(format!(
            "{}\tid={}\t{}\t{}\t{}\t{status}{}",
            row.provider,
            row.id,
            row.credential_kind,
            row.source,
            row.identity_label.as_deref().unwrap_or("(no identity)"),
            reason.map(|r| format!(" — {r}")).unwrap_or_default()
        ));
    }
    if flags.json {
        let mut out = Map::new();
        out.insert("ok".into(), Value::Bool(true));
        if let Some(p) = &provider {
            out.insert("provider".into(), Value::from(p.as_str()));
        }
        out.insert("checks".into(), Value::Array(checks));
        write_json(io, &Value::Object(out));
    } else if lines.is_empty() {
        write_text(io, &[provider.map_or_else(|| "No account sources.".to_string(), |p| format!("No account sources for {p}."))]);
    } else {
        write_text(io, &lines);
    }
    if failed {
        io.code = 1;
    }
    Ok(())
}

fn ensure_configured(registry: &ModelRegistry, provider: &str, what: &str) -> Result<(), Fail> {
    if registry.knows_provider(provider) {
        Ok(())
    } else {
        Err(Fail::Accounts(format!("Provider {provider} is not configured; no {what} was written.")))
    }
}

/// 원본 `runPin`.
fn run_pin(ctx: &Ctx, provider_arg: Option<&str>, selector_arg: Option<&str>, flags: &Flags, io: &mut Io) -> Result<(), Fail> {
    if !flags.persistent {
        return Err(Fail::Accounts("Persistent account pinning requires --persistent.".into()));
    }
    let provider = canonical_provider(provider_arg)?;
    if flags.clear && selector_arg.is_some() {
        return Err(Fail::Accounts("Use either a pin selector or --clear, not both.".into()));
    }
    let Some(selector_arg) = selector_arg.filter(|_| !flags.clear) else {
        if !flags.clear {
            return Err(Fail::Accounts("Pin requires a selector, or use --clear to remove the persistent pin.".into()));
        }
        write_persistent_pin(&ctx.paths, &provider, None, true, None)?;
        if flags.json {
            write_json(io, &serde_json::json!({ "ok": true, "provider": provider, "cleared": true }));
        } else {
            write_text(io, &[format!("Cleared persistent account pin for {provider}.")]);
        }
        return Ok(());
    };
    let selector = selector_from_input(selector_arg)?;
    let (startup, registry) = ctx.storage_and_models()?;
    ensure_configured(&registry, &provider, "pin")?;
    let id = resolve_pin_target(ctx, &registry, &provider, &selector)?;
    let canonical = format!("id:{id}");
    write_persistent_pin(&ctx.paths, &provider, Some(&canonical), false, Some(&startup.credential_store_identity))?;
    if flags.json {
        write_json(io, &serde_json::json!({ "ok": true, "provider": provider, "selector": canonical }));
    } else {
        write_text(io, &[format!("Pinned {provider} to {canonical}.")]);
    }
    Ok(())
}

static CAP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+(\.\d+)?$").expect("정규식"));

/// 원본 `parsePreferArgument`: 마지막 `=`가 마지막 `@` 뒤에 있고 숫자로 시작하면 사용 상한이다.
fn parse_prefer_argument(raw: &str) -> Result<(String, Option<f64>), Fail> {
    let separator = raw.rfind('=');
    let at = raw.rfind('@');
    let raw_cap = match separator {
        Some(s) if at.is_none_or(|a| s >= a) => js_trim(&raw[s + 1..]),
        _ => "",
    };
    if !raw_cap.starts_with(|c: char| c.is_ascii_digit()) {
        return Ok((js_trim(raw).to_string(), None));
    }
    let cap = if CAP.is_match(raw_cap) { raw_cap.parse::<f64>().unwrap_or(f64::NAN) } else { f64::NAN };
    if !(cap.is_finite() && cap > 0.0 && cap <= 100.0) {
        return Err(Fail::Accounts(format!(
            "Usage cap in {} must be a percent above 0 and at most 100, e.g. me@example.com=75; no preference was written.",
            serde_json::to_string(raw).unwrap_or_default()
        )));
    }
    let separator = separator.unwrap_or_default();
    Ok((js_trim(&raw[..separator]).to_string(), Some(cap)))
}

/// 원본 `readsBackAs`.
fn reads_back_as(text: &str, kind: &str, value: &str) -> bool {
    startup_auth::parse_preference_account(text).is_some_and(|p| p.kind == kind && p.value == value)
}

/// 원본 `portablePreferenceAccount`(`f8db01fc6f` + `21d7af04ab`):
/// 다른 OAuth 행과 겹치지 않는 이메일 → 계정 id → 활성 OAuth 행 중 유일한 조직 id(`org:<id>`).
/// 이메일·계정 id는 비활성 행까지 포함해 유일성을 검사하고, 조직 id는 활성 행만 센다(`21d7af04ab`).
/// 숫자 행 id는 영속 선호로 쓰지 않는다.
fn portable_preference_account(row: &InventoryRow, provider_rows: &[InventoryRow]) -> Option<String> {
    let oauth: Vec<&InventoryRow> = provider_rows.iter().filter(|r| r.kind == "oauth").collect();
    if let Some(email) = field(row, "email") {
        let lower = js_trim(email).to_lowercase();
        if oauth.iter().filter(|o| field(o, "email").is_some_and(|e| js_trim(e).to_lowercase() == lower)).count() == 1 {
            let value = js_trim(email);
            if let Some(written) = [value.to_string(), format!("email:{value}")].into_iter().find(|t| reads_back_as(t, "email", value)) {
                return Some(written);
            }
        }
    }
    if let Some(account) = field(row, "accountId").map(js_trim).filter(|a| !a.is_empty())
        && oauth.iter().filter(|o| field(o, "accountId").map(js_trim) == Some(account)).count() == 1
    {
        let written = format!("account:{account}");
        if reads_back_as(&written, "account", account) {
            return Some(written);
        }
    }
    if let Some(org_raw) = field(row, "organizationId").map(js_trim).filter(|o| !o.is_empty()) {
        let lower = org_raw.to_lowercase();
        let active_matches = oauth
            .iter()
            .filter(|o| o.disabled_cause.is_none() && field(o, "organizationId").is_some_and(|v| js_trim(v).to_lowercase() == lower))
            .count();
        if active_matches == 1 {
            let written = format!("org:{org_raw}");
            if reads_back_as(&written, "org", org_raw) {
                return Some(written);
            }
        }
    }
    None
}

/// JS 수 표기(정수면 정수).
fn js_num(v: f64) -> Value {
    if v.fract() == 0.0 { Value::from(v as i64) } else { Value::from(v) }
}

fn js_num_text(v: f64) -> String {
    match js_num(v) {
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// 원본 `runPrefer`.
fn run_prefer(ctx: &Ctx, provider_arg: Option<&str>, accounts: &[String], flags: &Flags, io: &mut Io) -> Result<(), Fail> {
    let provider = canonical_provider(provider_arg)?;
    if flags.clear && !accounts.is_empty() {
        return Err(Fail::Accounts("Use either preferred accounts or --clear, not both.".into()));
    }
    if !flags.clear && accounts.is_empty() {
        return Err(Fail::Accounts("Prefer requires one or more accounts in order (e.g. me@example.com shared@example.com=75), or --clear.".into()));
    }
    if flags.clear {
        write_persistent_preferences(&ctx.paths, &provider, None)?;
        if flags.json {
            write_json(io, &serde_json::json!({ "ok": true, "provider": provider, "cleared": true }));
        } else {
            write_text(io, &[format!("Cleared preferred accounts for {provider}; selection uses normal ranking.")]);
        }
        return Ok(());
    }
    let requested = accounts.iter().map(|a| parse_prefer_argument(a)).collect::<Result<Vec<_>, _>>()?;
    let (startup, registry) = ctx.storage_and_models()?;
    ensure_configured(&registry, &provider, "preference")?;
    let provider_rows = ctx.inventory_rows(&provider);
    let mut seen: Vec<i64> = Vec::new();
    let mut resolved: Vec<(String, Option<f64>)> = Vec::new();
    for (account, cap) in requested {
        let id = resolve_pin_target(ctx, &registry, &provider, &selector_from_input(&account)?)?;
        if seen.contains(&id) {
            return Err(Fail::Accounts(format!("{account} is listed more than once; no preference was written.")));
        }
        seen.push(id);
        let portable = provider_rows.iter().find(|r| r.id == id).and_then(|row| portable_preference_account(row, &provider_rows));
        let Some(portable) = portable else {
            return Err(Fail::Accounts(format!("{account} has no unique email, account id, or organization id to store as a preference; no preference was written.")));
        };
        resolved.push((portable, cap.filter(|c| *c != 100.0)));
    }
    let entries: Vec<Value> = resolved
        .iter()
        .map(|(account, cap)| match cap {
            None => Value::from(account.as_str()),
            Some(c) => {
                let mut m = Map::new();
                m.insert(account.clone(), js_num(*c));
                Value::Object(m)
            }
        })
        .collect();
    write_persistent_preferences(&ctx.paths, &provider, Some(entries.clone()))?;
    if flags.json {
        write_json(io, &serde_json::json!({ "ok": true, "provider": provider, "preferences": entries }));
        return Ok(());
    }
    let mode = match startup.ranking_mode {
        RankingMode::Balanced => "balanced",
        RankingMode::EarliestReset => "earliest-reset",
    };
    let mut lines = vec![format!("Preferred accounts for {provider}, tried in order:")];
    for (i, (account, cap)) in resolved.iter().enumerate() {
        let until = cap.map_or_else(|| " (until rate-limited)".to_string(), |c| format!(" (until {}% used)", js_num_text(c)));
        lines.push(format!("  {}. {account}{until}", i + 1));
    }
    lines.push(format!("Then: remaining accounts by {mode} ranking. Takes effect for new sessions."));
    write_text(io, &lines);
    Ok(())
}

static ROW_NUM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[1-9]\d*$").expect("정규식"));
static ROW_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^id:[1-9]\d*$").expect("정규식"));
static ORG_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^org:").expect("정규식"));

/// 원본 `accountMatches`.
fn account_matches(row: &InventoryRow, raw: &str) -> bool {
    let value = js_trim(raw);
    if value.is_empty() {
        return false;
    }
    if ROW_NUM.is_match(value) && value.parse::<i64>().ok() == Some(row.id) {
        return true;
    }
    if ROW_ID.is_match(value) && value[3..].parse::<i64>().ok() == Some(row.id) {
        return true;
    }
    let lower = value.to_lowercase();
    if field(row, "email").is_some_and(|e| e.to_lowercase() == lower) {
        return true;
    }
    identity_label(row).is_some_and(|i| i.to_lowercase() == lower)
}

/// 원본 `runLogout`.
fn run_logout(ctx: &Ctx, provider_arg: Option<&str>, flags: &Flags, io: &mut Io) -> Result<(), Fail> {
    let provider = canonical_provider(provider_arg)?;
    if usize::from(flags.all) + usize::from(flags.account.is_some()) != 1 {
        return Err(Fail::Accounts("Logout requires exactly one of --account <id|email> or --all.".into()));
    }
    let startup = ctx.startup()?;
    if startup.broker_url.is_some() {
        return Err(Fail::Accounts(
            "`gjc accounts logout` only mutates local credentials. A broker/gateway is configured; run logout on the broker host with `gjc auth-broker` or unset the broker configuration. No credentials were removed.".into(),
        ));
    }
    let inventory = ctx.inventory_rows(&provider);
    let targets: Vec<&InventoryRow> = inventory.iter().collect();
    let selected: Vec<&InventoryRow> = if flags.all {
        targets.clone()
    } else {
        let value = js_trim(flags.account.as_deref().unwrap_or_default());
        if ORG_PREFIX.is_match(value) { select_organization_matches(&targets, &value[4..]) } else { targets.iter().copied().filter(|r| account_matches(r, value)).collect() }
    };
    if (selected.len() != 1 && !flags.all) || selected.is_empty() {
        let lines: Vec<String> = if targets.is_empty() {
            vec!["No removable credentials found.".to_string()]
        } else {
            std::iter::once("Safe candidates:".to_string()).chain(targets.iter().map(|r| format_candidate(r))).collect()
        };
        let prefix = match &flags.account {
            Some(account) => format!("Account {} for {provider} was missing or ambiguous.", serde_json::to_string(account).unwrap_or_default()),
            None => format!("No removable stored credentials found for {provider}."),
        };
        return Err(Fail::Accounts(format!("{prefix} No credentials were removed.\n{}", lines.join("\n"))));
    }
    let pairs: Vec<(i64, i64)> = selected.iter().map(|r| (r.id, r.revision)).collect();
    let db = AuthDb::new(&ctx.paths.agent_db());
    // 원본 저장소는 열 때 표를 보장한다(`#initializeSchema`): 지우기가 임대·캐시 표도 만진다.
    db.ensure_schema().map_err(Fail::internal)?;
    let removed = match db.remove_hard(&provider, &pairs).map_err(Fail::internal)? {
        Some(ids) => ids,
        None => {
            let current = ctx.inventory_rows(&provider);
            let changed: Vec<String> = pairs.iter().filter(|(id, rev)| !current.iter().any(|r| r.id == *id && r.revision == *rev)).map(|(id, _)| id.to_string()).collect();
            let ids = if changed.is_empty() { "none".to_string() } else { changed.join(", ") };
            return Err(Fail::Accounts(format!(
                "Account inventory changed before logout; no credentials were removed. Retry and choose from current candidates (ids: {ids})."
            )));
        }
    };
    clear_persistent_pin_for_removed_rows(&ctx.paths, &provider, &inventory, &removed).map_err(Fail::internal)?;
    if flags.json {
        write_json(io, &serde_json::json!({ "ok": true, "provider": provider, "removedIds": removed }));
    } else {
        write_text(io, &[format!("Removed {} stored credential{} from {provider}.", removed.len(), if removed.len() == 1 { "" } else { "s" })]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 선호_인수는_마지막_골뱅이_뒤의_숫자만_상한으로_읽는다() {
        let ok = |raw: &str| match parse_prefer_argument(raw) {
            Ok(v) => v,
            Err(_) => panic!("{raw}"),
        };
        assert_eq!(ok("me@example.com=75"), ("me@example.com".into(), Some(75.0)));
        assert_eq!(ok("user=2@example.com"), ("user=2@example.com".into(), None));
        assert_eq!(ok("account:abc="), ("account:abc=".into(), None));
        assert_eq!(ok("a@b.c=7.5"), ("a@b.c".into(), Some(7.5)));
        assert!(parse_prefer_argument("a@b.c=0").is_err());
        assert!(parse_prefer_argument("a@b.c=101").is_err());
        assert!(parse_prefer_argument("a@b.c=7x").is_err());
    }

    #[test]
    fn 고정_선택자_입력은_원본_정규식을_따른다() {
        let kind = |raw: &str| selector_from_input(raw).ok().map(|s| (s.kind, s.value));
        assert_eq!(kind(" id:42 "), Some(("id", "42".into())));
        assert_eq!(kind("id:0"), None);
        assert_eq!(kind("email:a@b.c"), Some(("email", "a@b.c".into())));
        assert_eq!(kind("org: Acme"), None);
        assert_eq!(kind("org:Acme Team"), Some(("org", "Acme Team".into())));
        assert_eq!(kind("a@b.c"), Some(("email", "a@b.c".into())));
        assert_eq!(kind("bad"), None);
    }

    #[test]
    fn 이유는_비밀을_가리고_자른다() {
        assert_eq!(clean_reason("Bearer abc token=xyz\n ok").as_deref(), Some("Bearer [redacted] token=[redacted] ok"));
        assert_eq!(clean_reason(" \n").as_deref(), None);
        assert_eq!(clean_reason(&"x".repeat(300)).map(|s| s.len()), Some(256));
    }

    #[test]
    fn 워크스페이스_다중_계정은_활성_조직_id로_이식_선호를_저장한다() {
        let row1 = InventoryRow {
            id: 1,
            provider: "openai-codex".into(),
            kind: "oauth".into(),
            data: serde_json::json!({"email": "me@x.io", "accountId": "ws-1", "organizationId": "ws-1", "organizationName": "Personal"}),
            disabled_cause: None,
            revision: 1,
        };
        let row2 = InventoryRow {
            id: 2,
            provider: "openai-codex".into(),
            kind: "oauth".into(),
            data: serde_json::json!({"email": "me@x.io", "accountId": "ws-1", "organizationId": "ws-2", "organizationName": "Team"}),
            disabled_cause: None,
            revision: 1,
        };
        // Disabled sibling sharing ws-2 must NOT prevent storing org:ws-2 (21d7af04ab).
        let row3_disabled = InventoryRow {
            id: 3,
            provider: "openai-codex".into(),
            kind: "oauth".into(),
            data: serde_json::json!({"email": "me@x.io", "accountId": "ws-1", "organizationId": "ws-2", "organizationName": "Team"}),
            disabled_cause: Some("replaced by newer credential".into()),
            revision: 1,
        };
        let all = vec![row1, row2.clone(), row3_disabled];
        assert_eq!(portable_preference_account(&row2, &all).as_deref(), Some("org:ws-2"));
    }
}
