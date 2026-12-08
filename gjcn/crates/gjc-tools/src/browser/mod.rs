//! `browser` 도구(원본 `tools/browser.ts`, `tools/browser/*`): 헤드리스 Chromium 탭을 CDP로 직접 몰아 `open`·`close`·`act`를 한다.
//!
//! # 구현한 것
//! `open`(이름 붙은 탭, 이미 있으면 재사용·이동), `close`(이름·`all`), `act`의 verb 전부 중 `navigate`·`click`·`type`·`fill`·`select`·`press`·`scroll`·
//! `back`·`wait`·`observe`·`screenshot`. 선택자는 CSS·`text/`·`xpath/`, 관찰 번호(`id`)는 접근성 트리(puppeteer 가지치기 규칙)에서 만든다.
//!
//! # 구현하지 않은 것(호출하면 그 사실을 알리고 실패한다)
//! `run`(puppeteer를 쥔 JS 실행기), `extract`(Mozilla Readability), `app`(spawned·Chrome 프로필·CDP 붙이기), `diagnostics`, 스텔스 패치,
//! 선택자 처리기 `aria/`·`pierce/`, 스크린샷의 WebP 후보(원본 이미지 변환기가 만드는 WebP는 없다).

mod act;
mod ax;
mod cdp;
mod input;
mod shot;
mod tab;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use gjc_core::{AgentTool, ToolContext, ToolError, ToolResult, UserContentBlock};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::prompt_text::wrap_untrusted_content;
use cdp::Cdp;
use tab::{R, Tab};

const DESCRIPTION: &str = include_str!("../../prompts/browser.md");
const SCHEMA: &str = include_str!("../../prompts/browser.schema.json");
const DEFAULT_TAB: &str = "main";
const PROFILE_CLEANUP_MAX_RETRIES: usize = 10;
const PROFILE_CLEANUP_RETRY_DELAY: Duration = Duration::from_millis(50);

/// 원본 `deferred-profile-cleanup.ts`: EBUSY로 지우지 못한 임시 프로필 디렉터리를 보관하고 다음 acquire 때 재시도한다.
static DEFERRED_PROFILE_DIRS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

pub fn defer_profile_dir_cleanup(dir: PathBuf) {
    DEFERRED_PROFILE_DIRS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(dir);
}

pub fn deferred_profile_dir_snapshot() -> Vec<PathBuf> {
    DEFERRED_PROFILE_DIRS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().cloned().collect()
}

pub fn forget_deferred_profile_dir(dir: &Path) {
    DEFERRED_PROFILE_DIRS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(dir);
}

fn is_ebusy(err: &std::io::Error) -> bool {
    #[cfg(unix)]
    if err.raw_os_error() == Some(libc::EBUSY) {
        return true;
    }
    err.kind() == std::io::ErrorKind::ResourceBusy || err.to_string().contains("EBUSY")
}

/// 원본 `cleanupProfileDirWithRetry` 반환값.
#[derive(Debug)]
pub enum ProfileCleanupOutcome {
    Removed,
    NonTransient(std::io::Error),
    BusyAfterRetries(std::io::Error),
}

async fn cleanup_profile_dir_with_remover<F>(dir: &Path, max_retries: usize, delay: Duration, mut remover: F) -> ProfileCleanupOutcome
where
    F: FnMut(&Path) -> std::io::Result<()>,
{
    let mut last_err = None;
    for attempt in 0..=max_retries {
        match remover(dir) {
            Ok(()) => return ProfileCleanupOutcome::Removed,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ProfileCleanupOutcome::Removed,
            Err(err) => {
                if !is_ebusy(&err) {
                    return ProfileCleanupOutcome::NonTransient(err);
                }
                if attempt == max_retries {
                    return ProfileCleanupOutcome::BusyAfterRetries(err);
                }
                last_err = Some(err);
                tokio::time::sleep(delay).await;
            }
        }
    }
    ProfileCleanupOutcome::NonTransient(last_err.unwrap_or_else(|| std::io::Error::other("Cleanup failed with unknown error")))
}

/// 원본 `cleanupProfileDirWithRetry`: 일시적 `EBUSY`를 제한 횟수만큼 재시도해 임시 프로필 디렉터리를 지운다.
pub async fn cleanup_profile_dir_with_retry(dir: &Path, max_retries: usize, delay: Duration) -> ProfileCleanupOutcome {
    cleanup_profile_dir_with_remover(dir, max_retries, delay, |p| std::fs::remove_dir_all(p)).await
}

/// 원본 `processDeferredCleanup`: 미뤄 둔 프로필 디렉터리를 기회적으로 정리하고, 실제로 지워진 항목만 목록에서 뺀다.
pub async fn process_deferred_cleanup() {
    for dir in deferred_profile_dir_snapshot() {
        if matches!(cleanup_profile_dir_with_retry(&dir, PROFILE_CLEANUP_MAX_RETRIES, PROFILE_CLEANUP_RETRY_DELAY).await, ProfileCleanupOutcome::Removed) {
            forget_deferred_profile_dir(&dir);
        }
    }
}

async fn cleanup_or_defer_profile(dir: PathBuf) {
    if matches!(cleanup_profile_dir_with_retry(&dir, PROFILE_CLEANUP_MAX_RETRIES, PROFILE_CLEANUP_RETRY_DELAY).await, ProfileCleanupOutcome::BusyAfterRetries(_)) {
        defer_profile_dir_cleanup(dir);
    }
}

struct Browser {
    cdp: Arc<Cdp>,
    child: tokio::process::Child,
    profile: std::path::PathBuf,
}

#[derive(Default)]
struct State {
    browser: Option<Browser>,
    tabs: BTreeMap<String, Tab>,
}

fn state() -> &'static tokio::sync::Mutex<State> {
    static S: OnceLock<tokio::sync::Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
}

pub struct BrowserTool {
    headless: bool,
}

impl BrowserTool {
    pub fn shared(headless: bool) -> Arc<Self> {
        Arc::new(Self { headless })
    }
}

fn find_chromium() -> Option<std::path::PathBuf> {
    ["chromium", "chromium-browser", "google-chrome", "google-chrome-stable"]
        .iter()
        .find_map(|n| std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join(n)).find(|f| f.is_file())))
}

async fn launch(headless: bool, viewport: &Value) -> R<Browser> {
    let exe = find_chromium().ok_or("Chromium executable not found")?;
    let profile = std::env::temp_dir().join(format!(
        "gjc-headless-profile-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&profile).map_err(|e| e.to_string())?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args([
        "--allow-pre-commit-input", "--disable-background-networking", "--disable-background-timer-throttling", "--disable-backgrounding-occluded-windows",
        "--disable-breakpad", "--disable-client-side-phishing-detection", "--disable-crash-reporter", "--disable-dev-shm-usage", "--disable-hang-monitor",
        "--disable-infobars", "--disable-ipc-flooding-protection", "--disable-popup-blocking", "--disable-prompt-on-repost", "--disable-renderer-backgrounding",
        "--force-color-profile=srgb", "--metrics-recording-only", "--no-first-run", "--password-store=basic", "--use-mock-keychain",
        "--no-sandbox", "--disable-setuid-sandbox", "--disable-blink-features=AutomationControlled", "--force-webrtc-ip-handling-policy=default_public_interface_only",
    ]);
    cmd.arg(format!("--window-size={},{}", viewport["width"], viewport["height"]));
    cmd.arg(format!("--user-data-dir={}", profile.display()));
    cmd.arg("--remote-debugging-port=0");
    if headless {
        cmd.arg("--headless");
    }
    cmd.arg("about:blank").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            cleanup_or_defer_profile(profile).await;
            return Err(e.to_string());
        }
    };
    let startup: R<Arc<Cdp>> = async {
        let mut lines = BufReader::new(child.stderr.take().ok_or("no stderr")?).lines();
        let ws = tokio::time::timeout(Duration::from_secs(30), async {
            while let Ok(Some(l)) = lines.next_line().await {
                if let Some(i) = l.find("DevTools listening on ") {
                    return Some(l[i + 22..].trim().to_string());
                }
            }
            None
        })
        .await
        .ok()
        .flatten()
        .ok_or("Chromium did not report a DevTools endpoint")?;
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        Ok(Arc::new(Cdp::connect(&ws).await?))
    }
    .await;
    match startup {
        Ok(cdp) => Ok(Browser { cdp, child, profile }),
        Err(err) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            cleanup_or_defer_profile(profile).await;
            Err(err)
        }
    }
}

impl Browser {
    async fn dispose(mut self) {
        let _ = self.cdp.send("Browser.close", json!({}), None).await;
        if tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await.is_err() {
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        }
        cleanup_or_defer_profile(self.profile).await;
    }
}

fn num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 1e15 { json!(v as i64) } else { json!(v) }
}

/// 새 탭을 열어 빈 문서에서 시작한다(원본 `#init`의 headless 분기).
async fn new_tab(browser: &Browser, viewport: &Value, timeout: Duration) -> R<Tab> {
    let cdp = &browser.cdp;
    let created = cdp.send("Target.createTarget", json!({"url": "about:blank"}), None).await?;
    let target_id = created["targetId"].as_str().ok_or("no targetId")?.to_string();
    let attached = cdp.send("Target.attachToTarget", json!({"targetId": target_id, "flatten": true}), None).await?;
    let session = attached["sessionId"].as_str().ok_or("no sessionId")?.to_string();
    let tab = Tab::new(cdp.clone(), target_id, session, viewport.clone(), timeout);
    for m in ["Page.enable", "Runtime.enable", "DOM.enable", "Accessibility.enable"] {
        tab.cmd(m, json!({})).await?;
    }
    tab.cmd("Page.setLifecycleEventsEnabled", json!({"enabled": true})).await?;
    tab.cmd("Emulation.setDeviceMetricsOverride", json!({"width": viewport["width"], "height": viewport["height"], "deviceScaleFactor": viewport["deviceScaleFactor"], "mobile": false})).await?;
    Ok(tab)
}

/// 대화상자 자동 처리(원본 `#applyDialogPolicy`).
fn spawn_dialog_handler(tab: &Tab, policy: String) {
    let (cdp, session) = (tab.cdp.clone(), tab.session.clone());
    let mut rx = cdp.subscribe();
    tokio::spawn(async move {
        while let Ok(e) = rx.recv().await {
            if e.session_id.as_deref() == Some(&session) && e.method == "Page.javascriptDialogOpening" {
                let _ = cdp.send("Page.handleJavaScriptDialog", json!({"accept": policy == "accept"}), Some(&session)).await;
            }
        }
    });
}

impl BrowserTool {
    fn viewport(args: &Value) -> Value {
        let vp = &args["viewport"];
        if vp.is_object() {
            json!({"width": vp["width"], "height": vp["height"], "deviceScaleFactor": vp.get("scale").filter(|v| !v.is_null()).cloned().unwrap_or(json!(1.25))})
        } else {
            json!({"width": 1365, "height": 768, "deviceScaleFactor": 1.25})
        }
    }

    async fn open(&self, name: &str, args: &Value, details: &mut Map<String, Value>, timeout: Duration) -> Result<ToolResult, ToolError> {
        if args.get("app").is_some_and(|a| !a.is_null()) {
            return Err(ToolError::new("browser 'app' (spawned browser, Chrome profile, CDP attach) is not supported by gjcn; omit it to use headless Chromium."));
        }
        if args["diagnostics"] == true {
            return Err(ToolError::new("browser 'diagnostics' is not supported by gjcn."));
        }
        details.insert("browser".into(), json!("headless"));
        let url = args["url"].as_str().filter(|u| !u.is_empty());
        let wait = args["wait_until"].as_str();
        let mut st = state().lock().await;
        let created;
        if st.tabs.contains_key(name) && st.browser.is_some() {
            created = false;
            let policy_changed = args["dialogs"].as_str().is_some_and(|d| st.tabs[name].dialogs.as_deref() != Some(d));
            if !policy_changed {
                if let Some(u) = url {
                    let t = st.tabs.get_mut(name).unwrap();
                    t.timeout = timeout;
                    tokio::time::timeout(timeout, t.goto(u, wait.unwrap_or("networkidle2"))).await.map_err(|_| ToolError::new(format!("Browser code execution timed out after {}ms", timeout.as_millis())))?.map_err(ToolError::new)?;
                    t.refresh_info().await;
                }
            } else {
                drop(st);
                self.close_one(name).await;
                return Box::pin(self.open(name, args, details, timeout)).await;
            }
        } else {
            created = true;
            let viewport = Self::viewport(args);
            if st.browser.as_ref().is_some_and(|b| b.cdp.is_closed()) {
                st.tabs.clear();
                if let Some(b) = st.browser.take() {
                    b.dispose().await;
                }
            }
            if st.browser.is_none() {
                process_deferred_cleanup().await;
                st.browser = Some(launch(self.headless, &viewport).await.map_err(|_| startup_error())?);
            }
            let browser = st.browser.as_ref().unwrap();
            let init = async {
                let mut tab = new_tab(browser, &viewport, timeout).await?;
                if let Some(p) = args["dialogs"].as_str() {
                    tab.dialogs = Some(p.to_string());
                    spawn_dialog_handler(&tab, p.to_string());
                }
                if let Some(u) = url {
                    tab.goto(u, wait.unwrap_or("load")).await?;
                }
                tab.refresh_info().await;
                R::Ok(tab)
            };
            let tab = match tokio::time::timeout(timeout, init).await {
                Ok(Ok(t)) => t,
                _ => {
                    if st.tabs.is_empty()
                        && let Some(b) = st.browser.take() {
                            b.dispose().await;
                        }
                    return Err(startup_error());
                }
            };
            st.tabs.insert(name.to_string(), tab);
        }
        let tab = &st.tabs[name];
        details.insert("url".into(), json!(tab.url));
        details.insert("viewport".into(), tab.viewport.clone());
        let mut lines = vec![format!("{} tab {} on headless browser ({})", if created { "Opened" } else { "Reused" }, json!(name), if self.headless { "hidden" } else { "visible" }), format!("URL: {}", wrap_untrusted_content(&tab.url))];
        if !tab.title.is_empty() {
            lines.push(format!("Title: {}", wrap_untrusted_content(&tab.title)));
        }
        let text = lines.join("\n");
        details.insert("result".into(), json!(text));
        Ok(ToolResult::text(text))
    }

    async fn close_one(&self, name: &str) -> bool {
        let mut st = state().lock().await;
        let Some(tab) = st.tabs.remove(name) else { return false };
        let _ = tab.cdp.send("Target.closeTarget", json!({"targetId": tab.target_id}), None).await;
        if st.tabs.is_empty()
            && let Some(b) = st.browser.take() {
                b.dispose().await;
            }
        true
    }

    async fn close(&self, name: &str, args: &Value, details: &mut Map<String, Value>) -> Result<ToolResult, ToolError> {
        let text = if args["all"] == true {
            let names: Vec<String> = state().lock().await.tabs.keys().cloned().collect();
            for n in &names {
                self.close_one(n).await;
            }
            format!("Closed {} tab(s)", names.len())
        } else if self.close_one(name).await {
            format!("Closed tab {}", json!(name))
        } else {
            format!("No tab named {}", json!(name))
        };
        details.insert("result".into(), json!(text));
        Ok(ToolResult::text(text))
    }
}

fn startup_error() -> ToolError {
    ToolError::new("Tab worker startup failed (stage=init, mode=native-free, platform=linux).")
}


impl AgentTool for BrowserTool {
    fn name(&self) -> &str {
        "browser"
    }

    fn description(&self) -> &str {
        DESCRIPTION
    }

    fn parameters(&self) -> Value {
        serde_json::from_str(SCHEMA).unwrap_or(Value::Null)
    }

    fn execute<'a>(&'a self, _tool_call_id: &'a str, args: Value, ctx: ToolContext) -> BoxFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let secs = args["timeout"].as_f64().unwrap_or(30.0).clamp(1.0, 300.0);
            let timeout = Duration::from_millis((secs * 1000.0) as u64);
            let name = args["name"].as_str().unwrap_or(DEFAULT_TAB).to_string();
            let action = args["action"].as_str().unwrap_or("").to_string();
            let mut details = Map::new();
            details.insert("action".into(), json!(action));
            details.insert("name".into(), json!(name));
            let res = match action.as_str() {
                "open" => self.open(&name, &args, &mut details, timeout).await,
                "close" => self.close(&name, &args, &mut details).await,
                "run" => self.run(&name, &args, &mut details).await,
                "act" => self.act(&name, &args, &mut details, timeout, &ctx).await,
                other => Err(ToolError::new(format!("Unsupported action: {other}"))),
            }?;
            Ok(res.with_details(Value::Object(details)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_cleanup_retries_ebusy_and_defers_when_exhausted() {
        let mut attempts = 0usize;
        let outcome = cleanup_profile_dir_with_remover(Path::new("/fake/profile"), 3, Duration::from_millis(1), |_| {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::from_raw_os_error(libc::EBUSY))
            } else {
                Ok(())
            }
        })
        .await;
        assert!(matches!(outcome, ProfileCleanupOutcome::Removed));
        assert_eq!(attempts, 3);

        // 재시도를 모두 소진한 EBUSY는 BusyAfterRetries를 돌려주고 미뤄 둔다.
        let mut attempts2 = 0usize;
        let outcome2 = cleanup_profile_dir_with_remover(Path::new("/fake/busy"), 2, Duration::from_millis(1), |_| {
            attempts2 += 1;
            Err(std::io::Error::from_raw_os_error(libc::EBUSY))
        })
        .await;
        assert!(matches!(outcome2, ProfileCleanupOutcome::BusyAfterRetries(_)));
        assert_eq!(attempts2, 3);

        // 비일시 오류(EACCES 등)는 재시도하지 않고 NonTransient를 돌려준다.
        let mut attempts3 = 0usize;
        let outcome3 = cleanup_profile_dir_with_remover(Path::new("/fake/perm"), 5, Duration::from_millis(1), |_| {
            attempts3 += 1;
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"))
        })
        .await;
        assert!(matches!(outcome3, ProfileCleanupOutcome::NonTransient(_)));
        assert_eq!(attempts3, 1);

        // 실제 임시 디렉터리를 deferred 목록에 올리고 process_deferred_cleanup이 비워 내는지 확인.
        let d = tempfile::tempdir().unwrap();
        let leaked = d.path().join("gjc-headless-profile-test");
        std::fs::create_dir_all(&leaked).unwrap();
        std::fs::write(leaked.join("lock"), "x").unwrap();
        defer_profile_dir_cleanup(leaked.clone());
        assert!(deferred_profile_dir_snapshot().contains(&leaked));
        process_deferred_cleanup().await;
        assert!(!leaked.exists());
        assert!(!deferred_profile_dir_snapshot().contains(&leaked));
    }
}
