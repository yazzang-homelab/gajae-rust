//! `/tutorial`(원본 `slash-commands/builtin-registry.ts`의 `tutorial` 항목이 부르는
//! `selector-controller.ts`의 `showFrictionlessOnboarding`와 `setup/frictionless-onboarding.ts` 이식).
//!
//! 흐름: `ui.language` 기호가 없으면 언어 선택기(`InterfaceLanguageSelector`)를 먼저 열고, 고른 값(취소는 `en`)을
//! `config.yml`에 쓴 뒤 `~/.codex`·`~/.claude`·`~/.opencode`·`~/.omp`·`~/.omo` 루트 존재를 읽어 disclosure 선택기를 연다.
//! 선택지: `analyze`는 지원 세션을 읽어 파생 프로필을 만들어 preview(증거 있음) 또는 manual(증거 없음)로 간다.
//! `manual`은 수동 두 선택지로, `manual-migration`·`manual-learn`은 수동 프로필로 preview로 간다.
//! preview의 `apply`는 hook 확인 뒤 `handleHelpCommand`를 열고 `onboarding/frictionless.json`에
//! `{version:1,decision:"completed",profile}`을, `skip`은 `{version:1,decision:"skipped"}`를 쓴다.
//! `later`·Esc는 쓰기 없이 닫는다.
//!
//! 시작 시 자동 제안(`main.ts`의 `shouldOfferAutomaticOnboarding`+`shouldOfferOnboarding`): CI·GJC_AUTOMATION이
//! 없고 시작 입력·이어가기도 없는 일반 대화형일 때, 결정이 없으면 같은 흐름을 첫 큐 명령으로 연다.
//!
//! 이식하지 않은 것(이유): 원본 `Promise.withResolvers` 기다림 모양(여기는 이벤트+`Cmd` 큐로 푼다),
//! `ctx.onStop` 해제 콜백(종료 시 언어 미결은 `flush_pending_language`가 `en`으로 덮는다).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gjc_session::settings_write::set_global;
use gjc_session::{Paths, Settings};
use gjc_tui::component::ComponentRef;
use gjc_ui::components::frictionless_onboarding::{FrictionlessOnboardingSelector, InterfaceLanguageSelector, Stage, copy};
use gjc_ui::ui_language::{parse_ui_language, resolve_ui_language};
use serde_json::{Map, Value, json};

use super::commands::Cmd;
use super::driver::App;
use super::panels;
use super::selector::SelectorEvent;
use crate::runtime::Runtime;
use crate::session_import::{ImportRequest, ProviderId, Role, prepare_import};

// ─────────────────────────────────────────────────────────────────────────────
// 원본 `frictionless-onboarding.ts`의 자료형·상수
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `OnboardingDecision`+"completed"/"skipped".
#[derive(Debug, Clone, PartialEq)]
pub struct OnboardingProfile {
    pub language: String,
    pub sources: Vec<String>,
    pub workflow: Vec<String>,
    pub migration_map: Vec<String>,
    pub omissions: Vec<String>,
    pub evidence_count: u64,
    /// 원본 `OnboardingOperation`은 "learn-commands"뿐이다.
    pub operations: Vec<String>,
}

impl OnboardingProfile {
    /// 원본 `projectOnboardingState`의 profile 키 차례.
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("language".into(), json!(self.language));
        m.insert("sources".into(), json!(self.sources));
        m.insert("workflow".into(), json!(self.workflow));
        m.insert("migrationMap".into(), json!(self.migration_map));
        m.insert("omissions".into(), json!(self.omissions));
        m.insert("evidenceCount".into(), json!(self.evidence_count));
        m.insert("operations".into(), json!(self.operations));
        Value::Object(m)
    }
}

/// 원본 `FrictionlessOnboardingState`.
#[derive(Debug, Default)]
pub struct OnboardingState {
    pub decision: Option<String>,
    /// 읽은 뒤 프로필 자체는 지금 쓰지 않지만(원본도 decision만 본다) 같은 모양으로 읽어 둔다.
    #[allow(dead_code)]
    pub profile: Option<OnboardingProfile>,
}

/// 원본 `SessionImportSourceIdentity`(dev·ino·size·mtime·ctime, ns 단위).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SourceIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

/// 원본 `OnboardingRootPresence`.
#[derive(Debug, Clone)]
pub struct RootPresence {
    pub provider: &'static str,
    pub present: bool,
    pub unsupported: bool,
    pub activity_at: f64,
    pub root_path: Option<PathBuf>,
    pub root_real_path: Option<PathBuf>,
    pub installed_cli_activity_at: f64,
    pub root_identity: Option<SourceIdentity>,
}

/// 원본 `OnboardingEvidence`.
#[derive(Debug, Clone, Default)]
pub struct Evidence {
    pub provider: String,
    pub activity_at: f64,
    pub signals: Vec<String>,
    pub user_messages: Option<Vec<String>>,
    /// 원본 필드 그대로 둔다(파생에는 있음·없음만 필요하고 수는 읽지 않는다).
    #[allow(dead_code)]
    pub session_count: Option<u64>,
    pub omitted_sessions: Option<u64>,
    pub workflow_categories: Option<Vec<String>>,
}

const ROOTS: [&str; 5] = ["codex", "claude", "opencode", "omp", "omo"];
const NINETY_DAYS: f64 = 90.0 * 24.0 * 60.0 * 60.0 * 1000.0;
const MAX_ARRAY_ITEMS: usize = 16;
const MAX_STATE_BYTES: u64 = 64 * 1024;
const MAX_DISCOVERY_ENTRIES: usize = 512;
const MAX_SESSION_CANDIDATES: usize = 4;
const MAX_STRING_UNITS: usize = 500;
/// 원본 `LANGUAGE_EVIDENCE_MINIMUM`.
const LANGUAGE_EVIDENCE_MINIMUM: i64 = 2;

/// 원본 `WORD_LANGUAGES`(공백 언어의 기능어: 토큰 경계에서만 본다).
const WORD_LANGUAGES: [(&str, &[&str]); 4] = [
    ("en", &["the", "and", "please", "file", "change", "help"]),
    ("es", &["el", "la", "por", "favor", "archivo", "cambio"]),
    ("fr", &["le", "la", "fichier", "merci", "modifier"]),
    ("de", &["der", "die", "datei", "bitte", "ändern"]),
];

/// 원본 `SCRIPT_LANGUAGES`(문자로 알아내는 언어).
const SCRIPT_LANGUAGES: [(&str, &[(u32, u32)]); 3] = [
    ("ko", &[(0x1100, 0x11ff), (0x3130, 0x318f), (0xac00, 0xd7af)]),
    ("ja", &[(0x3040, 0x30ff)]),
    ("zh", &[(0x3400, 0x4dbf), (0x4e00, 0x9fff)]),
];

const SUPPORTED_LANGUAGES: [&str; 7] = ["en", "es", "fr", "de", "ko", "ja", "zh"];

// ─────────────────────────────────────────────────────────────────────────────
// 상태 파일(`onboarding/frictionless.json`)
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `onboardingStatePath`.
fn state_path(agent_dir: &Path) -> PathBuf {
    agent_dir.join("onboarding").join("frictionless.json")
}

/// 원본 `boundedStringArray`: 배열 길이 ≤16, 각 글 ≤500 UTF-16 단위.
fn bounded_array(v: Option<&Value>) -> Option<Vec<String>> {
    let items = v?.as_array()?;
    if items.len() > MAX_ARRAY_ITEMS {
        return None;
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let s = item.as_str()?;
        if utf16_len(s) > MAX_STRING_UNITS {
            return None;
        }
        out.push(s.to_string());
    }
    Some(out)
}

/// 원본 `validProfile`.
fn valid_profile(v: Option<&Value>) -> Option<OnboardingProfile> {
    let p = v?.as_object()?;
    let language = p.get("language")?.as_str()?;
    if utf16_len(language) > 16 {
        return None;
    }
    let sources = bounded_array(p.get("sources"))?;
    let workflow = bounded_array(p.get("workflow"))?;
    let migration_map = bounded_array(p.get("migrationMap"))?;
    let omissions = bounded_array(p.get("omissions"))?;
    let operations = match p.get("operations") {
        None => Vec::new(),
        Some(v) => {
            let ops = bounded_array(Some(v))?;
            if !ops.iter().all(|o| o == "learn-commands") {
                return None;
            }
            ops
        }
    };
    let count = p.get("evidenceCount")?.as_i64()?;
    if count < 0 || count > MAX_ARRAY_ITEMS as i64 {
        return None;
    }
    Some(OnboardingProfile { language: language.to_string(), sources, workflow, migration_map, omissions, evidence_count: count as u64, operations })
}

/// 원본 `projectOnboardingState`(쓸 JSON도 같은 형태로 만든다).
fn project_state(input: &Value) -> Value {
    let mut out = Map::new();
    out.insert("version".into(), json!(1));
    let decision = input.get("decision").and_then(Value::as_str).filter(|d| *d == "completed" || *d == "skipped");
    if let Some(d) = decision {
        out.insert("decision".into(), json!(d));
    }
    if let Some(profile) = valid_profile(input.get("profile")) {
        out.insert("profile".into(), profile.to_json());
    }
    Value::Object(out)
}

/// 원본 `readOnboardingState`: 파일이 없거나 크거나 심볼릭 링크거나 JSON이 아니면 빈 상태.
pub fn read_onboarding_state(agent_dir: &Path) -> OnboardingState {
    let path = state_path(agent_dir);
    let empty = OnboardingState::default();
    let read = (|| {
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_STATE_BYTES {
            return None;
        }
        let text = std::fs::read_to_string(&path).ok()?;
        serde_json::from_str::<Value>(&text).ok()
    })();
    let Some(value) = read else { return empty };
    let projected = project_state(&value);
    let obj = projected.as_object().expect("객체");
    OnboardingState { decision: obj.get("decision").and_then(Value::as_str).map(str::to_string), profile: valid_profile(obj.get("profile")) }
}

/// 원본 `writeOnboardingState`: 디렉터리 0700, 잠금 안에서 임시 파일(0600) → 기록 → rename → 0600.
fn write_onboarding_state(value: &Value, agent_dir: &Path) -> bool {
    let target = state_path(agent_dir);
    let tmp = PathBuf::from(format!("{}.{}.{}.{}.tmp", target.display(), std::process::id(), now_ms() as u64, rand36()));
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        use std::io::Write;
        writeln!(f, "{}", serde_json::to_string(&project_state(value)).map_err(|_| std::io::Error::other("json"))?)?;
        drop(f);
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, &target)?;
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
    };
    let result = (|| -> std::io::Result<()> {
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(target.parent().ok_or_else(|| std::io::Error::other("parent"))?)?;
        gjc_sdk_state::file_lock::with_file_lock(&target, &gjc_sdk_state::file_lock::FileLockOptions::default(), write).map_err(|e| std::io::Error::other(e.to_string()))?
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.is_ok()
}

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// 원본 `Math.random().toString(36).slice(2)` 모양의 임시 파일 꼬리.
fn rand36() -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut n: u64 = rand::random();
    let mut out = String::new();
    for _ in 0..12 {
        out.push(DIGITS[(n % 36) as usize] as char);
        n /= 36;
    }
    out
}

/// 원본 `text.encode_utf16` 길이.
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// 원본 `text.slice(0, units)`(UTF-16 단위; 경계의 BMP 밖 문자는 버린다).
fn utf16_head(s: &str, units: usize) -> String {
    let mut taken = 0usize;
    let mut end = s.len();
    for (i, c) in s.char_indices() {
        let u = c.len_utf16();
        if taken + u > units {
            end = i;
            break;
        }
        taken += u;
    }
    s[..end].to_string()
}

// ─────────────────────────────────────────────────────────────────────────────
// 언어 탐지(원본 `detectOnboardingLanguage` 계열)
// ─────────────────────────────────────────────────────────────────────────────

/// 원본 `localeLanguage`: 로캘 접두가 지원 언어면 그것, 아니면 "en".
fn locale_language(locale: &str) -> &'static str {
    let code = locale.split(['-', '_']).next().unwrap_or("").to_lowercase();
    SUPPORTED_LANGUAGES.iter().copied().find(|l| *l == code).unwrap_or("en")
}

fn add_score(scores: &mut HashMap<&'static str, i64>, language: &'static str, amount: i64) {
    if amount <= 0 {
        return;
    }
    *scores.entry(language).or_insert(0) += amount;
}

/// 원본 `scriptScores`: Hangul은 증거 최소치 이상이고 kana 이상일 때만 한국어를 주장한다.
fn script_scores(text: &str) -> HashMap<&'static str, i64> {
    let count = |language: &str| -> i64 {
        let ranges = SCRIPT_LANGUAGES.iter().find(|(l, _)| *l == language).map(|(_, r)| *r).unwrap_or(&[]);
        text.chars().filter(|c| ranges.iter().any(|(lo, hi)| *lo <= *c as u32 && *c as u32 <= *hi)).count() as i64
    };
    let (hangul, kana, han) = (count("ko"), count("ja"), count("zh"));
    let mut scores = HashMap::new();
    let korean_claims = hangul >= kana && hangul >= LANGUAGE_EVIDENCE_MINIMUM;
    let japanese_claims = kana > hangul && kana >= LANGUAGE_EVIDENCE_MINIMUM;
    if hangul > 0 && hangul >= kana {
        add_score(&mut scores, "ko", hangul);
    }
    if kana > hangul {
        add_score(&mut scores, "ja", kana + han);
    } else if (hangul == 0 && kana == 0) || (!korean_claims && !japanese_claims) {
        add_score(&mut scores, "zh", han);
    }
    scores
}

/// 원본 `wordScores`: `[^\p{L}\p{N}]+`로 자른 토큰과 기능어 목록의 교집합.
fn word_scores(text: &str) -> HashMap<&'static str, i64> {
    let mut scores = HashMap::new();
    for token in text.split(|c: char| !(c.is_alphabetic() || c.is_numeric())) {
        if token.is_empty() {
            continue;
        }
        for (language, words) in WORD_LANGUAGES {
            if words.contains(&token) {
                add_score(&mut scores, language, 1);
            }
        }
    }
    scores
}

/// 원본 `leadingLanguage`: 단독 선두(최소 2점)만 이긴다.
fn leading_language(scores: &HashMap<&'static str, i64>) -> Option<&'static str> {
    let mut ranked: Vec<(&'static str, i64)> = scores.iter().map(|(l, s)| (*l, *s)).collect();
    ranked.sort_by_key(|r| std::cmp::Reverse(r.1));
    let winner = ranked.first()?;
    if winner.1 < LANGUAGE_EVIDENCE_MINIMUM || ranked.get(1).is_some_and(|r| r.1 == winner.1) {
        return None;
    }
    Some(winner.0)
}

/// 원본 `detectOnboardingLanguage`: 명시 기호 > 메시지 증거(단독 선두) > OS 로캘.
pub fn detect_onboarding_language(messages: &[String], os_locale: Option<&str>, preferred_language: Option<&str>) -> &'static str {
    if let Some(p) = preferred_language
        && SUPPORTED_LANGUAGES.contains(&p)
    {
        return SUPPORTED_LANGUAGES.iter().copied().find(|l| *l == p).unwrap_or("en");
    }
    let sample = messages.iter().rev().take(MAX_ARRAY_ITEMS).rev().cloned().collect::<Vec<_>>().join("\n").to_lowercase();
    let mut scores = word_scores(&sample);
    for (language, amount) in script_scores(&sample) {
        add_score(&mut scores, language, amount);
    }
    leading_language(&scores).unwrap_or_else(|| locale_language(os_locale.unwrap_or("en")))
}

// ─────────────────────────────────────────────────────────────────────────────
// 루트 존재·세션 증거(원본 `discoverOnboardingRootPresence`·`analyzeOnboardingEvidence`)
// ─────────────────────────────────────────────────────────────────────────────

fn identity(meta: &std::fs::Metadata) -> SourceIdentity {
    SourceIdentity { dev: meta.dev(), ino: meta.ino(), size: meta.size(), mtime_ns: meta.mtime_nsec(), ctime_ns: meta.ctime_nsec() }
}

fn mtime_ms(meta: &std::fs::Metadata) -> f64 {
    meta.mtime() as f64 * 1000.0 + meta.mtime_nsec() as f64 / 1_000_000.0
}

/// 원본 `installedCliActivityAt`: `Bun.which(provider)`가 찾는 실행 파일의 mtime.
fn installed_cli_activity_at(provider: &str) -> f64 {
    let Some(path) = which(provider) else { return 0.0 };
    std::fs::metadata(&path).map(|m| mtime_ms(&m)).unwrap_or(0.0)
}

/// `Bun.which`: PATH에서 실행 가능한 파일을 찾는다.
fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && meta.permissions().mode() & 0o111 != 0
        {
            return Some(candidate);
        }
    }
    None
}

/// 원본 `isWithinRoot`: realpath가 루트 아래인가.
fn within_root(candidate: &Path, root: &Path) -> bool {
    candidate.strip_prefix(root).is_ok()
}

/// 원본 `discoverOnboardingRootPresence`: `~/.<provider>` 디렉터리의 안전한 존재.
pub fn discover_root_presence(home: &Path) -> Vec<RootPresence> {
    let mut out = Vec::new();
    for provider in ROOTS {
        let root_path = home.join(format!(".{provider}"));
        let cli_at = installed_cli_activity_at(provider);
        let probe = (|| {
            let before = std::fs::symlink_metadata(&root_path).ok()?;
            let real = std::fs::canonicalize(&root_path).ok()?;
            let after = std::fs::symlink_metadata(&root_path).ok()?;
            let safe = before.is_dir() && !before.file_type().is_symlink() && identity(&before) == identity(&after);
            Some((before, real, after, safe))
        })();
        match probe {
            Some((_, real, after, true)) => out.push(RootPresence {
                provider,
                present: true,
                unsupported: provider != "codex" && provider != "claude",
                activity_at: mtime_ms(&after),
                root_path: Some(root_path),
                root_real_path: Some(real),
                installed_cli_activity_at: cli_at,
                root_identity: Some(identity(&after)),
            }),
            Some((_, _, _, false)) => out.push(RootPresence { provider, present: false, unsupported: false, activity_at: 0.0, root_path: None, root_real_path: None, installed_cli_activity_at: cli_at, root_identity: None }),
            None => out.push(RootPresence { provider, present: false, unsupported: false, activity_at: 0.0, root_path: None, root_real_path: None, installed_cli_activity_at: cli_at, root_identity: None }),
        }
    }
    out
}

struct Candidate {
    path: PathBuf,
    mtime_ms: f64,
    identity: SourceIdentity,
}

/// 원본 `collectSessionCandidates`: BFS로 `sessions/`(codex)·`projects/`(claude) 아래 `.jsonl`을 모은다.
fn collect_session_candidates(root_path: &Path, root_real_path: &Path, provider: &str) -> (Vec<Candidate>, u64) {
    let start = root_path.join(if provider == "codex" { "sessions" } else { "projects" });
    let max_depth = if provider == "codex" { 5 } else { 3 };
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::from([(start, 0)]);
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut inspected = 0usize;
    let mut omitted = 0u64;
    while let Some((dir_path, depth)) = queue.pop_front() {
        if inspected >= MAX_DISCOVERY_ENTRIES {
            break;
        }
        // 원본: 디렉터리 노드는 lstat→realpath→lstat을 다시 확인하고, 열기 실패는 `shouldCountOnboardingDirectoryFailure`(깊이 0의 ENOENT는 안 센다).
        let before = match std::fs::symlink_metadata(&dir_path) {
            Ok(m) => m,
            Err(e) => {
                if depth > 0 || e.raw_os_error() != Some(libc::ENOENT) {
                    omitted += 1;
                }
                continue;
            }
        };
        let real = match std::fs::canonicalize(&dir_path) {
            Ok(r) => r,
            Err(e) => {
                if depth > 0 || e.raw_os_error() != Some(libc::ENOENT) {
                    omitted += 1;
                }
                continue;
            }
        };
        let after = match std::fs::symlink_metadata(&dir_path) {
            Ok(m) => m,
            Err(e) => {
                if depth > 0 || e.raw_os_error() != Some(libc::ENOENT) {
                    omitted += 1;
                }
                continue;
            }
        };
        if !before.is_dir() || before.file_type().is_symlink() || identity(&before) != identity(&after) || !within_root(&real, root_real_path) {
            omitted += 1;
            continue;
        }
        let entries = match std::fs::read_dir(&dir_path) {
            Ok(e) => e,
            Err(e) => {
                if depth > 0 || e.raw_os_error() != Some(libc::ENOENT) {
                    omitted += 1;
                }
                continue;
            }
        };
        for entry in entries {
            inspected += 1;
            if inspected > MAX_DISCOVERY_ENTRIES {
                omitted += 1;
                break;
            }
            let Ok(entry) = entry else {
                omitted += 1;
                continue;
            };
            let entry_path = entry.path();
            let probe = (|| {
                let before = std::fs::symlink_metadata(&entry_path).ok()?;
                let real = std::fs::canonicalize(&entry_path).ok()?;
                let after = std::fs::symlink_metadata(&entry_path).ok()?;
                if before.file_type().is_symlink() || identity(&before) != identity(&after) || !within_root(&real, root_real_path) {
                    return Some(None);
                }
                Some(Some((after, entry.file_name().to_string_lossy().into_owned())))
            })();
            match probe {
                Some(Some((after, name))) => {
                    if after.is_dir() && depth < max_depth {
                        queue.push_back((entry_path, depth + 1));
                    } else if after.is_file() && name.ends_with(".jsonl") {
                        candidates.push(Candidate { path: entry_path, mtime_ms: mtime_ms(&after), identity: identity(&after) });
                    }
                }
                Some(None) => omitted += 1,
                None => omitted += 1,
            }
        }
    }
    candidates.sort_by(|a, b| b.mtime_ms.total_cmp(&a.mtime_ms));
    candidates.truncate(MAX_SESSION_CANDIDATES);
    (candidates, omitted)
}

/// 원본 `classifyWorkflow`: `\b<단어>\b`(ASCII 경계) 카테고리 표.
fn classify_workflow(text: &str) -> Vec<&'static str> {
    let normalized = text.to_lowercase();
    let tokens: Vec<&str> = normalized.split(|c: char| !matches!(c, 'a'..='z' | '0'..='9' | '_')).filter(|t| !t.is_empty()).collect();
    let has = |words: &[&str]| tokens.iter().any(|t| words.contains(t));
    let mut categories = Vec::new();
    if has(&["test", "tests", "spec", "coverage", "verify", "qa"]) {
        categories.push("testing");
    }
    if has(&["bug", "fix", "error", "failure", "debug", "crash"]) {
        categories.push("debugging");
    }
    if has(&["refactor", "cleanup", "simplify", "rename", "extract"]) {
        categories.push("refactoring");
    }
    if has(&["git", "commit", "branch", "pr", "review"]) || tokens.windows(2).any(|w| w == ["pull", "request"]) {
        categories.push("version-control");
    }
    if has(&["doc", "docs", "readme", "documentation"]) {
        categories.push("documentation");
    }
    if has(&["model", "provider", "config", "configure", "setup", "install"]) {
        categories.push("configuration");
    }
    categories
}

/// JS `Date.parse`(ISO 계열) 대응: 읽을 수 없으면 `None`(NaN).
fn parse_ms(ts: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(ts).ok().map(|d| d.timestamp_millis() as f64)
}

/// 원본 `analyzeOnboardingEvidence`.
fn analyze_evidence(presence: &[RootPresence], now: f64, paths: &Paths, cwd: &Path) -> Vec<Evidence> {
    let mut evidence = Vec::new();
    for root in presence {
        let mut push = |ev: Evidence| evidence.push(ev);
        if !root.present {
            push(Evidence { provider: root.provider.to_string(), signals: vec!["missing".into()], ..Default::default() });
            continue;
        }
        if root.unsupported {
            push(Evidence { provider: root.provider.to_string(), activity_at: root.activity_at, signals: vec!["unsupported".into()], ..Default::default() });
            continue;
        }
        let (Some(root_path), Some(root_real), Some(root_identity)) = (&root.root_path, &root.root_real_path, &root.root_identity) else {
            push(Evidence { provider: root.provider.to_string(), activity_at: root.activity_at, signals: vec!["unavailable".into()], ..Default::default() });
            continue;
        };
        let verified = (|| {
            let before = std::fs::symlink_metadata(root_path).ok()?;
            let real = std::fs::canonicalize(root_path).ok()?;
            let after = std::fs::symlink_metadata(root_path).ok()?;
            (before.is_dir() && !before.file_type().is_symlink() && identity(&before) == identity(&after) && identity(&after) == *root_identity && real == *root_real).then_some(())
        })();
        if verified.is_none() {
            push(Evidence { provider: root.provider.to_string(), activity_at: root.activity_at, signals: vec!["unavailable".into()], ..Default::default() });
            continue;
        }
        let (candidates, mut omitted_sessions) = collect_session_candidates(root_path, root_real, root.provider);
        let mut user_messages: VecDeque<String> = VecDeque::new();
        let mut categories: Vec<String> = Vec::new();
        let mut session_count = 0u64;
        let mut activity_at = 0.0f64;
        for candidate in &candidates {
            // 원본 `expectedIdentity`: 발견 당시와 같은 파일인지 다시 확인한다.
            let same = std::fs::symlink_metadata(&candidate.path).map(|m| identity(&m) == candidate.identity).unwrap_or(false);
            if !same {
                omitted_sessions += 1;
                continue;
            }
            let request = ImportRequest { source_path: candidate.path.to_str().unwrap_or_default(), provider: ProviderId::parse(root.provider), cwd, paths };
            let Ok(prepared) = prepare_import(&request) else {
                omitted_sessions += 1;
                continue;
            };
            session_count += 1;
            let last_ts = prepared.conversation.messages.last().and_then(|m| m.timestamp.as_deref()).and_then(parse_ms).unwrap_or(0.0);
            activity_at = activity_at.max(last_ts);
            for message in prepared.conversation.messages.iter().rev() {
                if message.role != Role::User {
                    continue;
                }
                for category in classify_workflow(&message.text) {
                    if !categories.iter().any(|c| c == category) {
                        categories.push(category.to_string());
                    }
                }
                let fresh = message.timestamp.as_deref().and_then(parse_ms).is_some_and(|ts| now - ts >= 0.0 && now - ts <= NINETY_DAYS);
                if fresh && user_messages.len() < MAX_ARRAY_ITEMS {
                    user_messages.push_front(utf16_head(&message.text, MAX_STRING_UNITS));
                }
            }
        }
        if session_count > 0 {
            push(Evidence {
                provider: root.provider.to_string(),
                activity_at,
                signals: vec!["supported-session".into()],
                session_count: Some(session_count),
                omitted_sessions: (omitted_sessions > 0).then_some(omitted_sessions),
                workflow_categories: (!categories.is_empty()).then(|| categories.iter().take(MAX_ARRAY_ITEMS).cloned().collect()),
                user_messages: (!user_messages.is_empty()).then(|| user_messages.into_iter().collect()),
            });
        } else if !candidates.is_empty() || omitted_sessions > 0 {
            push(Evidence { provider: root.provider.to_string(), activity_at: root.activity_at, signals: vec!["unavailable".into()], omitted_sessions: Some(omitted_sessions), ..Default::default() });
        } else {
            let root_age = now - root.activity_at;
            let cli_age = now - root.installed_cli_activity_at;
            if (0.0..=NINETY_DAYS).contains(&root_age) {
                let mut signals = vec!["agent-root".to_string()];
                if (0.0..=NINETY_DAYS).contains(&cli_age) {
                    signals.push("installed-cli".to_string());
                }
                push(Evidence { provider: root.provider.to_string(), activity_at: root.activity_at, signals, ..Default::default() });
            } else {
                push(Evidence { provider: root.provider.to_string(), activity_at: root.activity_at, signals: vec!["stale".into()], ..Default::default() });
            }
        }
    }
    evidence
}

// ─────────────────────────────────────────────────────────────────────────────
// 프로필 파생(원본 `deriveOnboardingProfile`·`createManualOnboardingProfile`·PROFILE_TEXT)
// ─────────────────────────────────────────────────────────────────────────────

struct ProfileText {
    categories: [(&'static str, &'static str); 7],
    mapping: &'static str,
    missing: &'static str,
    unsupported: &'static str,
    stale: &'static str,
    unavailable: &'static str,
    partial: &'static str,
    manual_migration: &'static str,
    manual_commands: &'static str,
}

fn profile_text(language: &str) -> &'static ProfileText {
    static EN: ProfileText = ProfileText {
        categories: [
            ("testing", "Testing and verification"),
            ("debugging", "Debugging and fixes"),
            ("refactoring", "Refactoring and cleanup"),
            ("version-control", "Git and code review"),
            ("documentation", "Documentation"),
            ("configuration", "Provider and project configuration"),
            ("general", "General coding assistance"),
        ],
        mapping: "use GJC's matching commands, tools, and review flow",
        missing: "source unavailable",
        unsupported: "source is present but unsupported",
        stale: "source is stale",
        unavailable: "analysis unavailable",
        partial: "session files were safely omitted",
        manual_migration: "Map my existing workflow to GJC",
        manual_commands: "Open the GJC command guide",
    };
    static KO: ProfileText = ProfileText {
        categories: [
            ("testing", "테스트 및 검증"),
            ("debugging", "디버깅 및 수정"),
            ("refactoring", "리팩터링 및 정리"),
            ("version-control", "Git 및 코드 리뷰"),
            ("documentation", "문서화"),
            ("configuration", "프로바이더 및 프로젝트 설정"),
            ("general", "일반 코딩 지원"),
        ],
        mapping: "GJC의 관련 명령, 도구 및 리뷰 흐름 사용",
        missing: "소스를 찾을 수 없음",
        unsupported: "소스가 있지만 지원되지 않음",
        stale: "소스가 오래됨",
        unavailable: "분석할 수 없음",
        partial: "세션 파일을 안전하게 제외함",
        manual_migration: "기존 워크플로를 GJC에 매핑",
        manual_commands: "GJC 명령 안내 열기",
    };
    static JA: ProfileText = ProfileText {
        categories: [
            ("testing", "テストと検証"),
            ("debugging", "デバッグと修正"),
            ("refactoring", "リファクタリングと整理"),
            ("version-control", "Gitとコードレビュー"),
            ("documentation", "ドキュメント"),
            ("configuration", "プロバイダーとプロジェクト設定"),
            ("general", "一般的なコーディング支援"),
        ],
        mapping: "対応するGJCコマンド、ツール、レビューフローを使う",
        missing: "ソースがありません",
        unsupported: "ソースは存在しますが未対応です",
        stale: "ソースが古すぎます",
        unavailable: "分析できません",
        partial: "セッションファイルを安全に除外しました",
        manual_migration: "既存ワークフローをGJCに対応付ける",
        manual_commands: "GJCコマンドガイドを開く",
    };
    static ZH: ProfileText = ProfileText {
        categories: [
            ("testing", "测试与验证"),
            ("debugging", "调试与修复"),
            ("refactoring", "重构与清理"),
            ("version-control", "Git 与代码审查"),
            ("documentation", "文档"),
            ("configuration", "提供商与项目配置"),
            ("general", "通用编码协助"),
        ],
        mapping: "使用 GJC 中对应的命令、工具和审查流程",
        missing: "来源不可用",
        unsupported: "来源存在但不受支持",
        stale: "来源已过期",
        unavailable: "无法分析",
        partial: "已安全省略会话文件",
        manual_migration: "将现有工作流映射到 GJC",
        manual_commands: "打开 GJC 命令指南",
    };
    static ES: ProfileText = ProfileText {
        categories: [
            ("testing", "Pruebas y verificación"),
            ("debugging", "Depuración y correcciones"),
            ("refactoring", "Refactorización y limpieza"),
            ("version-control", "Git y revisión de código"),
            ("documentation", "Documentación"),
            ("configuration", "Configuración de proveedores y proyectos"),
            ("general", "Asistencia general de código"),
        ],
        mapping: "usar los comandos, herramientas y revisiones equivalentes de GJC",
        missing: "fuente no disponible",
        unsupported: "fuente presente pero no compatible",
        stale: "fuente obsoleta",
        unavailable: "análisis no disponible",
        partial: "archivos de sesión omitidos de forma segura",
        manual_migration: "Adaptar mi flujo existente a GJC",
        manual_commands: "Abrir la guía de comandos de GJC",
    };
    static FR: ProfileText = ProfileText {
        categories: [
            ("testing", "Tests et vérification"),
            ("debugging", "Débogage et corrections"),
            ("refactoring", "Refactorisation et nettoyage"),
            ("version-control", "Git et revue de code"),
            ("documentation", "Documentation"),
            ("configuration", "Configuration des fournisseurs et projets"),
            ("general", "Assistance générale au code"),
        ],
        mapping: "utiliser les commandes, outils et revues GJC correspondants",
        missing: "source indisponible",
        unsupported: "source présente mais non prise en charge",
        stale: "source trop ancienne",
        unavailable: "analyse indisponible",
        partial: "fichiers de session omis en toute sécurité",
        manual_migration: "Adapter mon workflow existant à GJC",
        manual_commands: "Ouvrir le guide des commandes GJC",
    };
    static DE: ProfileText = ProfileText {
        categories: [
            ("testing", "Tests und Verifikation"),
            ("debugging", "Debugging und Fehlerbehebung"),
            ("refactoring", "Refactoring und Bereinigung"),
            ("version-control", "Git und Code-Review"),
            ("documentation", "Dokumentation"),
            ("configuration", "Provider- und Projektkonfiguration"),
            ("general", "Allgemeine Coding-Unterstützung"),
        ],
        mapping: "passende GJC-Befehle, Werkzeuge und Review-Abläufe nutzen",
        missing: "Quelle nicht verfügbar",
        unsupported: "Quelle vorhanden, aber nicht unterstützt",
        stale: "Quelle ist veraltet",
        unavailable: "Analyse nicht verfügbar",
        partial: "Sitzungsdateien sicher ausgelassen",
        manual_migration: "Meinen bestehenden Workflow auf GJC abbilden",
        manual_commands: "GJC-Befehlsübersicht öffnen",
    };
    match language {
        "ko" => &KO,
        "ja" => &JA,
        "zh" => &ZH,
        "es" => &ES,
        "fr" => &FR,
        "de" => &DE,
        _ => &EN,
    }
}

impl ProfileText {
    fn category(&self, key: &str) -> &'static str {
        self.categories.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or_else(|| self.category_general())
    }
    fn category_general(&self) -> &'static str {
        self.categories.iter().find(|(k, _)| *k == "general").map(|(_, v)| *v).unwrap_or("General coding assistance")
    }
}

/// 원본 `hasCorroboratedRecentEvidence`: 최근(90일) agent-root 증거가 둘 이상 출처 + 설치 CLI 신호.
fn corroborated_recent(evidence: &[Evidence], now: f64) -> bool {
    let recent: Vec<&Evidence> = evidence.iter().filter(|e| now - e.activity_at >= 0.0 && now - e.activity_at <= NINETY_DAYS && e.signals.iter().any(|s| s == "agent-root")).collect();
    let providers: HashSet<&str> = recent.iter().map(|e| e.provider.as_str()).collect();
    let families: HashSet<&str> = recent.iter().flat_map(|e| e.signals.iter().map(String::as_str)).collect();
    providers.len() >= 2 && families.contains("agent-root") && families.contains("installed-cli")
}

/// 원본 `deriveOnboardingProfile`.
fn derive_profile(evidence: &[Evidence], now: f64, os_locale: &str, preferred: &str) -> OnboardingProfile {
    let has = |e: &Evidence, sig: &str| e.signals.iter().any(|s| s == sig);
    let session_idx: Vec<usize> = evidence.iter().enumerate().filter(|(_, e)| has(e, "supported-session")).map(|(i, _)| i).collect();
    let fallback_idx: Vec<usize> = evidence.iter().enumerate().filter(|(_, e)| now - e.activity_at >= 0.0 && now - e.activity_at <= NINETY_DAYS && has(e, "agent-root")).map(|(i, _)| i).collect();
    let usable: Vec<usize> = if !session_idx.is_empty() {
        session_idx.clone()
    } else if corroborated_recent(evidence, now) {
        fallback_idx.clone()
    } else {
        Vec::new()
    };
    let messages: Vec<String> = session_idx.iter().flat_map(|i| evidence[*i].user_messages.clone().unwrap_or_default()).collect();
    let language = detect_onboarding_language(&messages, Some(os_locale), Some(preferred)).to_string();
    let text = profile_text(&language);
    let mut omissions: Vec<String> = Vec::new();
    for (i, item) in evidence.iter().enumerate() {
        if usable.contains(&i) {
            continue;
        }
        let reason = if has(item, "missing") {
            text.missing
        } else if has(item, "unsupported") {
            text.unsupported
        } else if has(item, "stale") {
            text.stale
        } else {
            text.unavailable
        };
        omissions.push(format!("{}: {reason}.", item.provider));
    }
    for i in &usable {
        let item = &evidence[*i];
        if let Some(n) = item.omitted_sessions.filter(|n| *n > 0) {
            omissions.push(format!("{}: {n} {}.", item.provider, text.partial));
        }
    }
    let sources: Vec<String> = usable.iter().map(|i| evidence[*i].provider.clone()).collect();
    let mut categories: Vec<String> = Vec::new();
    for i in &usable {
        for c in evidence[*i].workflow_categories.clone().unwrap_or_default() {
            if !categories.contains(&c) {
                categories.push(c);
            }
        }
    }
    if !sources.is_empty() && categories.is_empty() {
        categories.push("general".to_string());
    }
    let workflow: Vec<String> = categories.iter().map(|c| text.category(c).to_string()).collect();
    let mut migration_map: Vec<String> = Vec::new();
    for source in &sources {
        for w in &workflow {
            migration_map.push(format!("{source}: {w} → {}", text.mapping));
        }
    }
    migration_map.truncate(MAX_ARRAY_ITEMS);
    OnboardingProfile { language, sources: sources.clone(), workflow, migration_map, omissions, evidence_count: sources.len() as u64, operations: if sources.is_empty() { Vec::new() } else { vec!["learn-commands".to_string()] } }
}

/// 원본 `createManualOnboardingProfile`.
fn manual_profile(language: &str, intent: &str) -> OnboardingProfile {
    let text = profile_text(language);
    let label = if intent == "migration" { text.manual_migration } else { text.manual_commands };
    OnboardingProfile {
        language: language.to_string(),
        sources: vec!["manual".to_string()],
        workflow: vec![label.to_string()],
        migration_map: vec![format!("manual → {label}")],
        omissions: Vec::new(),
        evidence_count: 1,
        operations: vec!["learn-commands".to_string()],
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 흐름 연결(원본 `showFrictionlessOnboarding`의 selector 호스트 부분)
// ─────────────────────────────────────────────────────────────────────────────

/// 언어 선택기가 열린 채 종료되면 원본 `onStop`처럼 `en`을 저장한다.
static LANGUAGE_PENDING: AtomicBool = AtomicBool::new(false);

/// 원본 `canPersistDurableConfig`: 전역 `config.yml`이 읽히고 YAML 객체/빈 파일이면 쓸 수 있다.
fn can_persist_durable(paths: &Paths) -> bool {
    match std::fs::read_to_string(paths.config_yml()) {
        Ok(text) => matches!(serde_yaml_ng::from_str::<Value>(&text), Ok(Value::Object(_)) | Ok(Value::Null)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// 원본 `resolveExplicitUiLanguage`: 설정 값이 있으면 그쪽, 없으면 `GJC_UI_LANGUAGE`.
fn explicit_language(configured: Option<&Value>, env_value: Option<&str>) -> (&'static str, bool) {
    if let Some(v) = configured {
        return (resolve_ui_language(v.as_str()), true);
    }
    match env_value {
        None => ("en", false),
        Some(v) => (parse_ui_language(v).unwrap_or("en"), true),
    }
}

/// 원본 `Intl.DateTimeFormat().resolvedOptions().locale` 대응: LC_ALL→LC_MESSAGES→LANG의 첫 비어있지 않은 값.
fn os_locale() -> String {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(key)
            && !v.is_empty()
        {
            return v.split('.').next().unwrap_or("").to_string();
        }
    }
    "en".to_string()
}

/// `/tutorial`의 `handleTui` + `showFrictionlessOnboarding`의 언어 기호 확인까지.
pub async fn tutorial(app: &mut App, _rt: &mut Runtime) {
    app.editor.borrow_mut().inner.set_text("");
    let settings = Settings::load(&app.paths, &app.cwd);
    let (language, has_preference) = explicit_language(settings.get("ui.language"), std::env::var("GJC_UI_LANGUAGE").ok().as_deref());
    if !has_preference && can_persist_durable(&app.paths) {
        open_language_selector(app);
        return;
    }
    if !has_preference {
        app.shared.chat.borrow_mut().show_error("Cannot save the interface language; continuing in English.");
    }
    begin(app, language).await;
}

/// 원본 언어 선택기(`InterfaceLanguageSelectorComponent`): 고른 언어를 저장하고 이어 간다.
fn open_language_selector(app: &mut App) {
    LANGUAGE_PENDING.store(true, Ordering::Relaxed);
    let events = app.selector_events();
    let (e_sel, e_cancel) = (events.clone(), events);
    let selector = InterfaceLanguageSelector::new(
        Box::new(move |v| e_sel.borrow_mut().push_back(SelectorEvent::Select(v.to_string()))),
        Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
    );
    let component: ComponentRef = Rc::new(RefCell::new(selector));
    app.open_selector(
        component.clone(),
        component,
        Box::new(|app, ev| {
            LANGUAGE_PENDING.store(false, Ordering::Relaxed);
            let language = match ev {
                SelectorEvent::Select(v) => v,
                _ => "en".to_string(),
            };
            app.close_selector();
            app.cmds.push_back(Cmd::TutorialLanguage(language));
        }),
    );
}

/// 언어 선택기가 열린 채 나갈 때의 원본 `onStop` → `finish(undefined)` → `en` 저장.
pub fn flush_pending_language(paths: &Paths) {
    if LANGUAGE_PENDING.swap(false, Ordering::Relaxed) {
        let _ = set_global(paths, "ui.language", json!("en"));
    }
}

/// `Cmd::TutorialLanguage`: 결정된 언어를 `config.yml`에 쓰고(실패하면 영어로) disclosure까지 간다.
pub async fn after_language(app: &mut App, _rt: &mut Runtime, language: &str) {
    let mut selected = language.to_string();
    if let Err(e) = set_global(&app.paths, "ui.language", json!(selected)) {
        app.shared.chat.borrow_mut().show_error(&format!("{e}; continuing in English."));
        selected = "en".to_string();
    }
    begin(app, &selected).await;
}

/// 원본 `showFrictionlessOnboarding`의 뒷부분: 루트 존재를 읽고 빈 증거 프로필로 disclosure를 연다.
async fn begin(app: &mut App, language: &str) {
    let roots = Rc::new(discover_root_presence(app.paths.home()));
    let os_locale = Rc::from(os_locale().as_str());
    let preferred = Rc::from(language);
    let profile = derive_profile(&[], now_ms(), &os_locale, &preferred);
    open(app, profile, Stage::Disclosure, roots, os_locale, preferred);
}

/// 원본 `open(profile, stage)`: 단계 선택기를 연다(열린 선택기를 바꿔 끼운다).
fn open(app: &mut App, profile: OnboardingProfile, stage: Stage, roots: Rc<Vec<RootPresence>>, os_locale: Rc<str>, preferred: Rc<str>) {
    let events = app.selector_events();
    let (e_sel, e_cancel) = (events.clone(), events);
    let selector = FrictionlessOnboardingSelector::new(
        stage,
        &profile.language,
        &profile.migration_map,
        &profile.omissions,
        Box::new(move |a| e_sel.borrow_mut().push_back(SelectorEvent::Select(a.to_string()))),
        Box::new(move || e_cancel.borrow_mut().push_back(SelectorEvent::Cancel)),
    );
    let component: ComponentRef = Rc::new(RefCell::new(selector));
    app.open_selector(
        component.clone(),
        component,
        Box::new(move |app, ev| match ev {
            SelectorEvent::Select(action) => match action.as_str() {
                "analyze" => {
                    let preferred_lang = preferred.clone();
                    app.cmds.push_back(Cmd::TutorialAnalyze { roots: roots.clone(), os_locale: os_locale.clone(), preferred: preferred_lang });
                }
                "manual" => open(app, profile.clone(), Stage::Manual, roots.clone(), os_locale.clone(), preferred.clone()),
                "manual-migration" => open(app, manual_profile(&profile.language, "migration"), Stage::Preview, roots.clone(), os_locale.clone(), preferred.clone()),
                "manual-learn" => open(app, manual_profile(&profile.language, "commands"), Stage::Preview, roots.clone(), os_locale.clone(), preferred.clone()),
                "apply" => app.cmds.push_back(Cmd::TutorialApply { profile: profile.clone(), os_locale: os_locale.clone(), preferred: preferred.clone() }),
                "skip" => app.cmds.push_back(Cmd::TutorialSkip(profile.language.clone())),
                _ => app.close_selector(),
            },
            SelectorEvent::Cancel => app.close_selector(),
            SelectorEvent::Preview(_) => {}
        }),
    );
}

/// `Cmd::TutorialAnalyze`: 원본 `analyze` 동작 — 증거를 읽고 프로필을 파생해 preview/manual로 간다.
pub async fn analyze(app: &mut App, _rt: &mut Runtime, roots: Rc<Vec<RootPresence>>, os_locale: Rc<str>, preferred: Rc<str>) {
    let (paths, cwd) = (app.paths.clone(), app.cwd.clone());
    // 블로킹 풀에는 Send인 소유 Vec만 넘긴다(Rc는 Send가 아니다).
    let presence = roots.as_slice().to_vec();
    let evidence = tokio::task::spawn_blocking(move || analyze_evidence(presence.as_slice(), now_ms(), &paths, &cwd)).await.unwrap_or_default();
    let analyzed = derive_profile(&evidence, now_ms(), &os_locale, &preferred);
    let stage = if analyzed.operations.is_empty() { Stage::Manual } else { Stage::Preview };
    open(app, analyzed, stage, roots, os_locale, preferred);
}

/// `Cmd::TutorialApply`: 원본 `apply` — hook 확인 뒤 도움말을 열고 완료 상태를 쓴다.
pub async fn apply(app: &mut App, _rt: &mut Runtime, profile: OnboardingProfile, os_locale: Rc<str>, preferred: Rc<str>) {
    let text = copy(&profile.language);
    let body = if profile.migration_map.is_empty() { text.no_changes.to_string() } else { profile.migration_map.join("\n") };
    let confirmed = app.hook_confirm(text.confirm_title, &body).await;
    if !(confirmed && !profile.operations.is_empty()) {
        open(app, profile, Stage::Preview, Rc::new(Vec::new()), os_locale, preferred);
        return;
    }
    // 원본: `handleHelpCommand`가 먼저이고 그다음 상태 기록.
    panels::show_markdown_panel(&mut app.shared.chat.borrow_mut(), "GJC Help", &panels::build_help_markdown());
    let saved = write_onboarding_state(&json!({"version": 1, "decision": "completed", "profile": profile.to_json()}), app.paths.agent_dir());
    if saved {
        app.shared.chat.borrow_mut().show_status(text.completed);
    } else {
        app.shared.chat.borrow_mut().show_error(text.persist_failed);
    }
}

/// `Cmd::TutorialSkip`: 원본 `skip` — `{version:1,decision:"skipped"}`를 쓰고 성공할 때만 닫는다.
pub async fn skip(app: &mut App, _rt: &mut Runtime, language: &str) {
    let text = copy(language);
    let saved = write_onboarding_state(&json!({"version": 1, "decision": "skipped"}), app.paths.agent_dir());
    if saved {
        app.close_selector();
        app.shared.chat.borrow_mut().show_status(text.skipped);
    } else {
        app.shared.chat.borrow_mut().show_error(text.persist_failed);
    }
}

/// 원본 `shouldOfferAutomaticOnboarding` + `shouldOfferOnboarding`의 시작 제안:
/// 자동화·시작 입력·이어가기가 없는 일반 대화형이고 결정이 없으면 `/tutorial`과 같은 흐름을 연다.
pub fn maybe_offer(app: &mut App, backlog_empty: bool, resumed: bool) {
    let automation = std::env::var("CI").is_ok_and(|v| truthy_env(&v)) || std::env::var("GJC_AUTOMATION").is_ok_and(|v| truthy_env(&v));
    if automation || !backlog_empty || resumed {
        return;
    }
    if read_onboarding_state(app.paths.agent_dir()).decision.is_none() {
        app.cmds.push_back(Cmd::Tutorial);
    }
}

/// 원본 `isTruthy` 환경 판정(`^(?:1|true|yes|on)$`, 대소문자 무시).
fn truthy_env(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(provider: &str, signals: &[&str]) -> Evidence {
        Evidence { provider: provider.to_string(), activity_at: 0.0, signals: signals.iter().map(|s| s.to_string()).collect(), ..Default::default() }
    }

    #[test]
    fn 상태_투영은_키_차례와_내용을_지킨다() {
        let projected = project_state(&json!({"version": 9, "decision": "skipped", "junk": 1}));
        assert_eq!(serde_json::to_string(&projected).unwrap(), r#"{"version":1,"decision":"skipped"}"#);
        let completed = project_state(&json!({
            "version": 1,
            "decision": "completed",
            "profile": {"language": "en", "sources": ["manual"], "workflow": ["w"], "migrationMap": ["m"], "omissions": [], "evidenceCount": 1, "operations": ["learn-commands"]},
        }));
        assert_eq!(
            serde_json::to_string(&completed).unwrap(),
            r#"{"version":1,"decision":"completed","profile":{"language":"en","sources":["manual"],"workflow":["w"],"migrationMap":["m"],"omissions":[],"evidenceCount":1,"operations":["learn-commands"]}}"#
        );
    }

    #[test]
    fn 상태_파일을_쓰고_읽는다() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("agent");
        assert!(write_onboarding_state(&json!({"version": 1, "decision": "skipped"}), &dir));
        let text = std::fs::read_to_string(dir.join("onboarding/frictionless.json")).unwrap();
        assert_eq!(text, "{\"version\":1,\"decision\":\"skipped\"}\n");
        let mode = std::fs::metadata(dir.join("onboarding/frictionless.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let state = read_onboarding_state(&dir);
        assert_eq!(state.decision.as_deref(), Some("skipped"));
    }

    #[test]
    fn derive_빈_증거와_수동_프로필() {
        let p = derive_profile(&[], 0.0, "en-US", "en");
        assert!((p.language == "en" && p.sources.is_empty() && p.operations.is_empty()));
        let m = manual_profile("ko", "commands");
        assert_eq!(m.sources, ["manual"]);
        assert_eq!(m.workflow, ["GJC 명령 안내 열기"]);
        assert_eq!(m.migration_map, ["manual → GJC 명령 안내 열기"]);
        assert_eq!(m.operations, ["learn-commands"]);
    }

    #[test]
    fn derive_생략_이유와_분류() {
        let now = 1000.0;
        let mut e = vec![ev("codex", &["supported-session"]), ev("claude", &["missing"]), ev("opencode", &["unsupported"]), ev("omp", &["stale"]), ev("omo", &["unavailable"])];
        e[0].session_count = Some(1);
        e[0].workflow_categories = Some(vec!["testing".to_string()]);
        let p = derive_profile(&e, now, "en-US", "en");
        assert_eq!(p.sources, ["codex"]);
        assert_eq!(p.workflow, ["Testing and verification"]);
        assert_eq!(p.migration_map, ["codex: Testing and verification → use GJC's matching commands, tools, and review flow"]);
        assert_eq!(p.omissions, ["claude: source unavailable.", "opencode: source is present but unsupported.", "omp: source is stale.", "omo: analysis unavailable."]);
        assert_eq!(p.operations, ["learn-commands"]);
    }

    #[test]
    fn 워크플로_분류는_ascii_토큰_경계다() {
        assert_eq!(classify_workflow("please test and fix the bug"), ["testing", "debugging"]);
        assert_eq!(classify_workflow("latest contest"), Vec::<&'static str>::new()); // test는 토큰 경계에서만
        assert_eq!(classify_workflow("open a pull request and review"), ["version-control"]);
        assert_eq!(classify_workflow("hello codex"), Vec::<&'static str>::new());
    }

    #[test]
    fn 언어_탐지_우선순위() {
        assert_eq!(detect_onboarding_language(&[], Some("ko-KR"), Some("en")), "en"); // 명시 기호가 이긴다
        assert_eq!(detect_onboarding_language(&["안녕하세요 도와주세요".into()], Some("en-US"), None), "ko");
        assert_eq!(detect_onboarding_language(&["the file and please".into()], Some("ko-KR"), None), "en"); // 영어 단어 증거
        assert_eq!(detect_onboarding_language(&["ab".into()], Some("ko-KR"), None), "ko"); // 증거 부족 → 로캘
    }

    #[test]
    fn script_scores_한일_혼용() {
        // 한글 1글자 + 한자 다수: 한국어 주장이 미달이라 한자는 중국어 점수가 된다(원본 규칙).
        let s = script_scores("가漢漢漢");
        assert_eq!(s.get("ko"), Some(&1));
        assert_eq!(s.get("zh"), Some(&3));
        assert!(!s.contains_key("ja"));
    }
}
