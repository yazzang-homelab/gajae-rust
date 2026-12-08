//! `gjcn login [공급자] [--manual]` · `gjcn logout [공급자]`: 원본 `/login`·`/logout` 슬래시 명령(`builtin-registry.ts:2184`, `selector-controller.ts`의
//! `#handleOAuthLogin`·`#handleLogout`)의 헤드리스 판. 원본은 TUI가 URL을 보여 주고 붙여넣기 입력창을 띄우지만 여기서는 표준 출력·입력으로 한다.
//!
//! 구현한 로그인: `anthropic`(로컬 콜백 서버 54545 + 붙여넣기, `--manual`이면 `platform.claude.com` 코드 붙여넣기), `openai-codex`(로컬 콜백 1455 + 붙여넣기),
//! `openai-codex-device`(기기 코드), `github-copilot`(기기 코드 + 모델 정책 활성화),
//! `xai`·`grok-build`(발견 문서 + 127.0.0.1:56121 콜백 서버 + 붙여넣기; `grok-build`는 인증 주소에 `plan=generic`·`referrer=gjc-grok-cli`를 더한다).
//! 자격은 원본 `AuthStorage.login`처럼 `{type:"oauth", …}`를 신원 키로 upsert한다(`agent.db`).
//!
//! # 미구현(원본에 있음)
//! 위에 없는 공급자의 로그인(google-gemini-cli·google-antigravity·gitlab-duo·kimi-code·kiro·cursor·glm-zcode·opencodex, API 키 붙여넣기 공급자 전부),
//! 로그인 뒤 모델 프로필 추천(`#handlePostLoginModelProfileRecommendation`)과 브라우저 자동 열기, 로그인 중 다른 터미널의 `/login <URL>` 붙여넣기 전달,
//! 계정 선택기·핀(`setCredentialPin`).

use base64::Engine;
use gjc_ai::oauth::{self, login as ai_login};
use gjc_session::Paths;
use gjc_session::auth_store::{AuthDb, identity_key};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// 원본 `DEFAULT_TIMEOUT`(콜백·붙여넣기 대기 5분).
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const OAUTH_HTML: &str = include_str!("../data/oauth.html");

/// 원본 `generatePKCE`(`pkce.ts`): 96바이트 verifier(base64url) + SHA-256 challenge.
pub fn generate_pkce() -> (String, String) {
    use rand::RngCore;
    let mut b = [0u8; 96];
    rand::rng().fill_bytes(&mut b);
    let url = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let verifier = url.encode(b);
    let challenge = url.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// 원본 `generateState`: 16바이트 소문자 16진.
pub fn generate_state() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() => {
                out.push((((b[i + 1] as char).to_digit(16).unwrap_or(0)) * 16 + (b[i + 2] as char).to_digit(16).unwrap_or(0)) as u8);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `URLSearchParams` 해석: `(키, 값)` 목록.
fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').map_or((percent_decode(p), String::new()), |(k, v)| (percent_decode(k), percent_decode(v)))).collect()
}

fn query_get<'a>(q: &'a [(String, String)], k: &str) -> Option<&'a str> {
    q.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str())
}

/// 원본 `parseCallbackInput`(`callback-server.ts:343`): 리디렉션 URL·쿼리 문자열·`코드#상태` 모두 받는다.
pub fn parse_callback_input(input: &str) -> (Option<String>, Option<String>) {
    let value = input.trim();
    if value.is_empty() {
        return (None, None);
    }
    // 절대 URL(`scheme://…`)이면 쿼리에서 뽑는다.
    if let Some(scheme_end) = value.find("://") {
        let scheme = &value[..scheme_end];
        if !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) {
            let after = &value[scheme_end + 3..];
            let q = after.split_once('?').map_or("", |(_, q)| q.split('#').next().unwrap_or(""));
            let params = parse_query(q);
            return (query_get(&params, "code").map(str::to_string), query_get(&params, "state").map(str::to_string));
        }
    }
    if value.contains("code=") {
        let params = parse_query(value.trim_start_matches(['?', '#']));
        return (query_get(&params, "code").map(str::to_string), query_get(&params, "state").map(str::to_string));
    }
    // 원본 `value.split("#", 2)`: 앞 두 조각(JS의 limit 2는 나머지를 버린다).
    let mut it = value.split('#');
    (it.next().map(str::to_string), it.next().map(str::to_string))
}

/// 콜백 서버가 받은 한 요청의 판정(원본 `#handleCallback`). `Err((상태코드, 본문))`은 로그인을 계속 기다린다.
#[derive(Debug, PartialEq)]
pub enum CallbackOutcome {
    NotFound,
    StateMismatch,
    Ok { code: String, state: String },
    Failed(String),
}

pub fn judge_callback(path_and_query: &str, callback_path: &str, expected_state: &str) -> CallbackOutcome {
    let (path, query) = path_and_query.split_once('?').unwrap_or((path_and_query, ""));
    if path != callback_path {
        return CallbackOutcome::NotFound;
    }
    let q = parse_query(query);
    let code = query_get(&q, "code").filter(|c| !c.is_empty());
    let state = query_get(&q, "state").unwrap_or("");
    let error = query_get(&q, "error").unwrap_or("");
    let desc = query_get(&q, "error_description").filter(|d| !d.is_empty()).unwrap_or(error);
    if !expected_state.is_empty() && state != expected_state {
        return CallbackOutcome::StateMismatch;
    }
    if !error.is_empty() {
        return CallbackOutcome::Failed(format!("Authorization failed: {desc}"));
    }
    match code {
        None => CallbackOutcome::Failed("Missing authorization code".into()),
        Some(c) => CallbackOutcome::Ok { code: c.to_string(), state: state.to_string() },
    }
}

/// 원본 `serializeScriptData`.
fn serialize_script_data(v: &Value) -> String {
    v.to_string().replace('<', "\\u003c").replace('\u{2028}', "\\u2028").replace('\u{2029}', "\\u2029")
}

fn callback_response(outcome: &CallbackOutcome) -> (u16, &'static str, String) {
    match outcome {
        CallbackOutcome::NotFound => (404, "text/plain;charset=utf-8", "Not Found".into()),
        CallbackOutcome::StateMismatch => (400, "text/plain;charset=utf-8", "State mismatch".into()),
        CallbackOutcome::Ok { code, state } => (200, "text/html", OAUTH_HTML.replace("__OAUTH_STATE__", &serialize_script_data(&serde_json::json!({"ok": true, "code": code, "state": state})))),
        CallbackOutcome::Failed(e) => (500, "text/html", OAUTH_HTML.replace("__OAUTH_STATE__", &serialize_script_data(&serde_json::json!({"ok": false, "error": e})))),
    }
}

pub type CallbackResult = Result<(String, String), String>;

/// 로컬 콜백 서버. 원본은 `localhost`에 바인드한다. 선호 포트가 막혔고 `fixed_redirect`가 없으면 임의 포트로 물러선다.
pub struct CallbackServer {
    pub redirect_uri: String,
    rx: tokio::sync::mpsc::UnboundedReceiver<CallbackResult>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for CallbackServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl CallbackServer {
    pub async fn start(port: u16, path: &str, fixed_redirect: Option<&str>, state: &str, on_progress: &mut dyn FnMut(&str)) -> Result<CallbackServer, String> {
        let (listener, redirect_uri) = match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => (l, fixed_redirect.map_or_else(|| format!("http://localhost:{port}{path}"), str::to_string)),
            Err(_) => {
                if fixed_redirect.is_some() {
                    return Err(format!("OAuth callback port {port} unavailable; cannot fall back to a random port when oauth.redirectUri is set"));
                }
                let l = TcpListener::bind(("127.0.0.1", 0)).await.map_err(|e| format!("cannot start OAuth callback server: {e}"))?;
                let actual = l.local_addr().map_err(|e| e.to_string())?.port();
                on_progress(&format!("Preferred port {port} unavailable, using port {actual}"));
                (l, format!("http://localhost:{actual}{path}"))
            }
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (path, state) = (path.to_string(), state.to_string());
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { continue };
                let (tx, path, state) = (tx.clone(), path.clone(), state.clone());
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 65536 {
                        match sock.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf);
                    let target = head.lines().next().and_then(|l| l.split(' ').nth(1)).unwrap_or("/").to_string();
                    let outcome = judge_callback(&target, &path, &state);
                    let (status, ctype, body) = callback_response(&outcome);
                    let reason = match status { 200 => "OK", 400 => "Bad Request", 404 => "Not Found", _ => "Internal Server Error" };
                    let resp = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                    match outcome {
                        CallbackOutcome::Ok { code, state } => {
                            let _ = tx.send(Ok((code, state)));
                        }
                        CallbackOutcome::Failed(e) => {
                            let _ = tx.send(Err(e));
                        }
                        _ => {}
                    }
                });
            }
        });
        Ok(CallbackServer { redirect_uri, rx, task })
    }
}

/// 표준 입력에서 한 줄(붙여넣기 입력). 입력이 끝났거나 터미널이 아닌 빈 입력이면 영원히 기다리지 않고 `None`.
async fn read_line(stdin: &mut BufReader<tokio::io::Stdin>) -> Option<String> {
    let mut line = String::new();
    match stdin.read_line(&mut line).await {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\r', '\n']).to_string()),
    }
}

/// 붙여넣기 창구가 낸 한 번의 일.
pub enum Paste {
    Line(String),
    /// 입력이 닫혔다(이후로는 콜백 서버만 기다린다).
    Closed,
    /// 사용자가 로그인을 끊었다(헤드리스는 Ctrl+C).
    Interrupted,
}

/// 로그인 제어기(원본 `OAuthController`): 안내·진행을 보이고 붙여넣기·한 줄 입력을 받는 쪽. 헤드리스는 표준 입출력, 대화형은 TUI다.
pub trait LoginUi {
    fn on_auth(&mut self, url: &str, instructions: Option<&str>);
    fn on_progress(&mut self, msg: &str);
    async fn prompt(&mut self, message: &str, placeholder: Option<&str>) -> Result<String, String>;
    /// 다음 붙여넣기(원본 `onManualCodeInput`).
    async fn next_paste(&mut self) -> Paste;
}

/// 원본 `#waitForCallback`: 콜백 서버와 붙여넣기 입력 중 먼저 오는 것. 붙여넣기는 상태가 다르면 무시하고 다시 묻는다.
pub async fn wait_for_code<U: LoginUi>(server: Option<&mut CallbackServer>, expected_state: &str, ui: &mut U) -> Result<(String, String), String> {
    let deadline = tokio::time::sleep(CALLBACK_TIMEOUT);
    tokio::pin!(deadline);
    let mut server = server;
    let mut paste_open = true;
    loop {
        tokio::select! {
            _ = &mut deadline => return Err(format!("OAuth callback cancelled: {}", "TimeoutError: The operation timed out.")),
            r = async { match server.as_deref_mut() { Some(s) => s.rx.recv().await, None => std::future::pending().await } } => {
                match r { Some(Ok(v)) => return Ok(v), Some(Err(e)) => return Err(e), None => return Err("OAuth callback server stopped".into()) }
            }
            paste = async { if paste_open { ui.next_paste().await } else { std::future::pending().await } } => {
                match paste {
                    Paste::Interrupted => return Err("OAuth callback cancelled: aborted".into()),
                    Paste::Closed => paste_open = false,
                    Paste::Line(l) => {
                        let (code, state) = parse_callback_input(&l);
                        let Some(code) = code.filter(|c| !c.is_empty()) else { continue };
                        if !expected_state.is_empty() && state.as_deref().is_some_and(|s| !s.is_empty() && s != expected_state) {
                            continue;
                        }
                        return Ok((code, state.unwrap_or_default()));
                    }
                }
            }
        }
    }
}
/// 원본 `getOAuthProviders()`(내장 목록, 모두 `available`).
pub const PROVIDERS: &[(&str, &str)] = &[
    ("anthropic", "Anthropic (Claude Pro/Max)"),
    ("alibaba-token-plan", "Alibaba Token Plan"),
    ("openai-codex", "ChatGPT Plus/Pro (Codex Subscription)"),
    ("opencodex", "OpenCodex (local proxy status)"),
    ("openai-codex-device", "ChatGPT Plus/Pro (Codex, headless/device)"),
    ("gitlab-duo", "GitLab Duo"),
    ("kimi-code", "Kimi Code"),
    ("kilo", "Kilo Gateway"),
    ("kagi", "Kagi"),
    ("cerebras", "Cerebras"),
    ("deepseek", "DeepSeek"),
    ("deepinfra", "DeepInfra"),
    ("xai", "xAI"),
    ("fireworks", "Fireworks"),
    ("firepass", "Fire Pass (Fireworks Kimi K2.6 Turbo subscription)"),
    ("fugu", "Sakana Fugu (API key)"),
    ("github-copilot", "GitHub Copilot"),
    ("cursor", "Cursor (Claude, GPT, etc.)"),
    ("litellm", "LiteLLM"),
    ("lm-studio", "LM Studio (Local OpenAI-compatible)"),
    ("ollama", "Ollama (Local OpenAI-compatible)"),
    ("ollama-cloud", "Ollama Cloud"),
    ("huggingface", "Hugging Face Inference"),
    ("synthetic", "Synthetic"),
    ("tavily", "Tavily"),
    ("together", "Together"),
    ("xiaomi", "Xiaomi MiMo"),
    ("xiaomi-token-plan-sgp", "Xiaomi Token Plan (Singapore)"),
    ("xiaomi-token-plan-ams", "Xiaomi Token Plan (Europe)"),
    ("xiaomi-token-plan-cn", "Xiaomi Token Plan (China)"),
    ("opencode-zen", "OpenCode Zen"),
    ("opencode-go", "OpenCode Go"),
    ("commandcode-goat", "Command Code GOAT"),
    ("openrouter", "OpenRouter"),
    ("zai", "Z.AI (GLM Coding Plan)"),
    ("glm-zcode", "GLM ZCode OAuth (unofficial, opt-in)"),
    ("minimax-code", "MiniMax Coding Plan (International)"),
    ("minimax-code-cn", "MiniMax Coding Plan (China)"),
    ("moonshot", "Moonshot (Kimi API)"),
    ("nanogpt", "NanoGPT"),
    ("parallel", "Parallel"),
    ("perplexity", "Perplexity (Pro/Max)"),
    ("nvidia", "NVIDIA"),
    ("qwen-portal", "Qwen Portal"),
    ("qianfan", "Qianfan"),
    ("venice", "Venice"),
    ("zenmux", "ZenMux"),
    ("bizrouter", "BizRouter"),
    ("mara", "Mara Cloud"),
    ("opengateway", "OpenGateway by Sionic AI"),
    ("vllm", "vLLM (Local OpenAI-compatible)"),
    ("sglang", "SGLang (Local OpenAI-compatible)"),
    ("cloudflare-ai-gateway", "Cloudflare AI Gateway"),
    ("vercel-ai-gateway", "Vercel AI Gateway"),
    ("kiro", "Kiro (Amazon Q Developer / CodeWhisperer)"),
];

/// 헤드리스 로그인 제어기: 표준 출력으로 알리고 표준 입력으로 붙여넣기를 받는다.
struct Ctrl {
    stdin: BufReader<tokio::io::Stdin>,
}

impl LoginUi for Ctrl {
    fn on_auth(&mut self, url: &str, instructions: Option<&str>) {
        println!("\n{url}");
        if let Some(i) = instructions {
            println!("\n{i}");
        }
    }
    fn on_progress(&mut self, msg: &str) {
        println!("{msg}");
    }
    async fn prompt(&mut self, message: &str, placeholder: Option<&str>) -> Result<String, String> {
        println!("\n{message}");
        if let Some(p) = placeholder {
            println!("{p}");
        }
        read_line(&mut self.stdin).await.ok_or_else(|| "Login cancelled".to_string())
    }
    async fn next_paste(&mut self) -> Paste {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => Paste::Interrupted,
            line = read_line(&mut self.stdin) => line.map_or(Paste::Closed, Paste::Line),
        }
    }
}

pub fn save_oauth(paths: &Paths, provider: &str, creds: oauth::Refreshed) -> Result<(), String> {
    let map: Map<String, Value> = oauth::credentials_map(creds.into_iter().map(|(k, v)| (k.to_string(), v)).collect());
    let ik = identity_key(provider, &map);
    AuthDb::new(&paths.agent_db()).upsert(provider, "oauth", &Value::Object(map).to_string(), ik.as_deref())?;
    Ok(())
}

/// 원본 `#handleOAuthLogin`의 `credentialsToRemoveAfterLogin`(#7851):
/// 새 로그인이 성공해 upsert된 뒤에만 이전 비활성 자격 행을 정리한다.
/// 같은 신원 재로그인으로 `upsert`가 이미 비활성 행을 지워 `Ok(None)`(conflict)가 나와도 정상 정리로 본다.
#[allow(dead_code)]
pub fn save_oauth_removing_disabled(paths: &Paths, provider: &str, creds: oauth::Refreshed, disabled_targets: &[(i64, i64)]) -> Result<(), String> {
    save_oauth(paths, provider, creds)?;
    if !disabled_targets.is_empty() {
        let db = AuthDb::new(&paths.agent_db());
        let _ = db.remove_hard(provider, disabled_targets)?;
    }
    Ok(())
}

/// 로컬 콜백 서버를 쓰는 PKCE 흐름의 공통 뼈대(원본 `OAuthCallbackFlow.login`).
struct CallbackSpec<'a> {
    port: u16,
    path: &'a str,
    fixed_redirect: Option<&'a str>,
    skip_server: bool,
}

async fn callback_login<U: LoginUi, B, X, Fut>(ctrl: &mut U, spec: CallbackSpec<'_>, build_url: B, exchange: X) -> Result<oauth::Refreshed, String>
where
    B: FnOnce(&str, &str) -> (String, Option<String>),
    X: FnOnce(String, String, String) -> Fut,
    Fut: std::future::Future<Output = Result<oauth::Refreshed, String>>,
{
    let state = generate_state();
    let mut server = if spec.skip_server {
        None
    } else {
        Some(CallbackServer::start(spec.port, spec.path, spec.fixed_redirect, &state, &mut |m| ctrl.on_progress(m)).await?)
    };
    let redirect = match (&server, spec.fixed_redirect) {
        (Some(s), _) => s.redirect_uri.clone(),
        (None, Some(r)) => r.to_string(),
        (None, None) => return Err("OAuth flow skips the local callback server but no redirect URI was configured".into()),
    };
    let (url, instructions) = build_url(&state, &redirect);
    ctrl.on_auth(&url, instructions.as_deref());
    ctrl.on_progress(if spec.skip_server { "Waiting for the authorization code..." } else { "Waiting for browser authentication..." });
    let (code, _) = wait_for_code(server.as_mut(), &state, ctrl).await?;
    ctrl.on_progress("Exchanging authorization code for tokens...");
    exchange(code, state, redirect).await
}

async fn login_anthropic<U: LoginUi>(ctrl: &mut U, manual: bool) -> Result<oauth::Refreshed, String> {
    let (verifier, challenge) = generate_pkce();
    let spec = CallbackSpec { port: ai_login::ANTHROPIC_CALLBACK_PORT, path: ai_login::ANTHROPIC_CALLBACK_PATH, fixed_redirect: manual.then_some(ai_login::ANTHROPIC_MANUAL_REDIRECT_URI), skip_server: manual };
    callback_login(
        ctrl,
        spec,
        |state, redirect| (ai_login::anthropic_auth_url(state, redirect, &challenge), Some(ai_login::anthropic_instructions(manual).to_string())),
        |code, state, redirect| async move { ai_login::anthropic_exchange(&code, &state, &redirect, &verifier).await },
    )
    .await
}

async fn login_codex<U: LoginUi>(ctrl: &mut U) -> Result<oauth::Refreshed, String> {
    let (verifier, challenge) = generate_pkce();
    let fixed = format!("http://localhost:{}{}", ai_login::CODEX_CALLBACK_PORT, ai_login::CODEX_CALLBACK_PATH);
    let spec = CallbackSpec { port: ai_login::CODEX_CALLBACK_PORT, path: ai_login::CODEX_CALLBACK_PATH, fixed_redirect: Some(&fixed), skip_server: false };
    callback_login(
        ctrl,
        spec,
        |state, redirect| (ai_login::codex_auth_url(state, redirect, &challenge, ai_login::CODEX_ORIGINATOR), Some("A browser window should open. Complete login to finish.".into())),
        |code, _state, redirect| async move { ai_login::codex_exchange(&code, &verifier, &redirect).await },
    )
    .await
}

/// 원본 `loginXai(ctrl, {extraAuthorizeParams})`(`xai.ts` `XaiOAuthFlow`): 발견 문서 → 127.0.0.1:56121 콜백 서버(고정 리다이렉트) → 코드 교환.
async fn login_xai<U: LoginUi>(ctrl: &mut U, extra: &[(&str, &str)]) -> Result<oauth::Refreshed, String> {
    let (verifier, challenge) = generate_pkce();
    let (authorization_endpoint, token_endpoint) = oauth::discover_xai_at(oauth::XAI_DISCOVERY_URL, true).await?;
    let spec = CallbackSpec { port: oauth::XAI_CALLBACK_PORT, path: oauth::XAI_CALLBACK_PATH, fixed_redirect: Some(oauth::XAI_REDIRECT_URI), skip_server: false };
    callback_login(
        ctrl,
        spec,
        |state, redirect| (oauth::xai_auth_url(&authorization_endpoint, redirect, &challenge, state, &oauth::random_uuid(), extra), Some(oauth::XAI_LOGIN_INSTRUCTIONS.to_string())),
        |code, _state, redirect| async move { oauth::xai_exchange_at(&token_endpoint, &code, &redirect, &verifier).await },
    )
    .await
}

async fn login_codex_device<U: LoginUi>(ctrl: &mut U) -> Result<oauth::Refreshed, String> {
    ctrl.on_progress("Initiating device authorization…");
    let dev = ai_login::codex_device_start_at(ai_login::CODEX_DEVICE_USERCODE_URL).await?;
    ctrl.on_auth(ai_login::CODEX_DEVICE_AUTH_URL, Some(&format!("Enter code: {}", dev.user_code)));
    ctrl.on_progress(&format!("Waiting for browser authorization (code: {})…", dev.user_code));
    ai_login::codex_device_poll_at(ai_login::CODEX_DEVICE_TOKEN_URL, oauth::CODEX_TOKEN_URL, &dev, 1.0, &|| false).await
}

async fn login_copilot<U: LoginUi>(ctrl: &mut U) -> Result<oauth::Refreshed, String> {
    let input = ctrl.prompt("GitHub Enterprise URL/domain (blank for github.com)", Some("company.ghe.com")).await?;
    let trimmed = input.trim();
    let normalized = ai_login::normalize_domain(&input);
    if !trimmed.is_empty() && normalized.is_none() {
        return Err("Invalid GitHub Enterprise URL/domain".into());
    }
    let enterprise = ai_login::normalize_enterprise_domain(normalized.as_deref());
    let domain = normalized.clone().filter(|d| !matches!(d.as_str(), "api.github.com" | "github.com" | "www.github.com")).unwrap_or_else(|| "github.com".into());
    let base = format!("https://{domain}");
    let dev = ai_login::copilot_device_start_at(&base).await?;
    ctrl.on_auth(&dev.verification_uri, Some(&format!("Enter code: {}", dev.user_code)));
    let token = ai_login::copilot_poll_at(&base, &dev, 1000.0, 1000.0, &|| false).await?;
    let creds = ai_login::copilot_credentials(&token, enterprise.as_deref());
    ctrl.on_progress("Enabling models...");
    let ids: Vec<String> = gjc_session::catalog::bundled().iter().filter(|m| m.provider == "github-copilot").map(|m| m.id.clone()).collect();
    for batch in ids.chunks(5) {
        futures::future::join_all(batch.iter().map(|id| ai_login::copilot_enable_model(&token, id, enterprise.as_deref()))).await;
    }
    Ok(creds)
}

/// 번들 확장 `grok-build`(`registerOAuthProvider`)가 더하는 로그인 공급자(`register.ts:62` 이름 "Grok Build").
pub const GROK_BUILD: (&str, &str) = ("grok-build", gjc_ai::grok_build::OAUTH_NAME);

pub fn provider_known(id: &str) -> bool {
    PROVIDERS.iter().any(|(p, _)| *p == id) || id == GROK_BUILD.0
}

fn print_providers() {
    println!("Available providers:");
    for (id, name) in PROVIDERS.iter().chain(std::iter::once(&GROK_BUILD)) {
        println!("  {id}  {name}");
    }
}

/// 원본 `MANUAL_CODE_PROVIDERS`.
pub const MANUAL_CODE_PROVIDERS: [&str; 1] = ["anthropic"];

/// 자격을 얻는다(원본 `AuthStorage.login`의 공급자 분기). 돌려주는 둘째 값은 저장 공급자 이름(기기 코드 흐름은 `openai-codex` 아래).
pub async fn acquire<U: LoginUi>(ui: &mut U, provider: &str, manual: bool) -> Result<(oauth::Refreshed, &'static str), String> {
    Ok(match provider {
        "anthropic" => (login_anthropic(ui, manual).await?, "anthropic"),
        "openai-codex" => (login_codex(ui).await?, "openai-codex"),
        "openai-codex-device" => (login_codex_device(ui).await?, "openai-codex"),
        "github-copilot" => (login_copilot(ui).await?, "github-copilot"),
        "xai" => (login_xai(ui, &[]).await?, "xai"),
        "grok-build" => (login_xai(ui, &gjc_ai::grok_build::AUTHORIZE_PARAMS).await?, "grok-build"),
        other => return Err(format!("Login for {other} is not implemented in this build")),
    })
}

async fn login(paths: &Paths, provider: &str, manual: bool) -> Result<(), String> {
    if manual && !MANUAL_CODE_PROVIDERS.contains(&provider) {
        return Err(format!("{provider} has no paste-a-code login. Supported: {}.", MANUAL_CODE_PROVIDERS.join(", ")));
    }
    if !provider_known(provider) {
        return Err(format!("Unknown OAuth provider: {provider}"));
    }
    println!("Logging in to {provider}…");
    let mut ctrl = Ctrl { stdin: BufReader::new(tokio::io::stdin()) };
    let (creds, storage) = acquire(&mut ctrl, provider, manual).await?;
    save_oauth(paths, storage, creds)?;
    println!("\n✓ Successfully logged in to {provider}");
    println!("Credentials saved to {}", paths.agent_db().display());
    Ok(())
}

fn logout(paths: &Paths, provider: &str) -> Result<(), String> {
    let storage = if provider == "openai-codex-device" { "openai-codex" } else { provider };
    if !provider_known(storage) {
        return Err(format!("Unknown OAuth provider: {storage}"));
    }
    let removed = AuthDb::new(&paths.agent_db()).hard_remove_provider(storage).map_err(|e| format!("Logout failed: {e}"))?;
    if removed.is_empty() {
        return Err(format!("No stored credentials to remove for {storage}."));
    }
    println!("Successfully removed {} stored credential{} from {storage}.", removed.len(), if removed.len() == 1 { "" } else { "s" });
    Ok(())
}

/// `gjcn login|logout …`. 종료 코드: 성공 0, 실패 1, 사용법 2.
pub fn run_cli(argv: &[String]) -> u8 {
    let is_login = matches!(argv[0].as_str(), "login" | "/login");
    let manual = argv[1..].iter().any(|a| a == "--manual");
    let rest: Vec<&String> = argv[1..].iter().filter(|a| *a != "--manual").collect();
    let paths = match Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let Some(provider) = rest.first().map(|s| s.as_str()) else {
        eprintln!("Usage: gjcn {} <provider>{}", if is_login { "login" } else { "logout" }, if is_login { " [--manual]" } else { "" });
        print_providers();
        return 2;
    };
    if rest.len() > 1 || provider.starts_with('-') {
        eprintln!("Usage: gjcn {} <provider>{}", if is_login { "login" } else { "logout" }, if is_login { " [--manual]" } else { "" });
        return 2;
    }
    let result = if is_login {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() else {
            eprintln!("cannot start runtime");
            return 1;
        };
        rt.block_on(login(&paths, provider, manual)).map_err(|e| format!("Login failed: {e}"))
    } else {
        logout(&paths, provider)
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn pkce와_상태는_원본_길이와_알파벳이다() {
        let (v, c) = generate_pkce();
        assert_eq!(v.len(), 128);
        assert!(v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_eq!(c.len(), 43);
        let want = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes()));
        assert_eq!(c, want);
        let s = generate_state();
        assert_eq!(s.len(), 32);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn 붙여넣은_입력은_url_쿼리_코드_상태_조각_모두_받는다() {
        let p = |s: &str| parse_callback_input(s);
        assert_eq!(p("http://localhost:1455/auth/callback?code=abc%20d&state=st"), (Some("abc d".into()), Some("st".into())));
        assert_eq!(p("https://platform.claude.com/oauth/code/callback?code=C"), (Some("C".into()), None));
        assert_eq!(p("?code=C&state=S"), (Some("C".into()), Some("S".into())));
        assert_eq!(p("code=C#frag"), (Some("C#frag".into()), None)); // URLSearchParams는 `#`를 가르지 않는다
        assert_eq!(p("RAWCODE#STATE"), (Some("RAWCODE".into()), Some("STATE".into())));
        assert_eq!(p("  RAW  "), (Some("RAW".into()), None));
        assert_eq!(p("   "), (None, None));
        assert_eq!(p("a#b#c"), (Some("a".into()), Some("b".into())));
    }

    #[test]
    fn 콜백_판정은_경로_상태_오류_코드_차례로_가른다() {
        let j = |p: &str| judge_callback(p, "/auth/callback", "S");
        assert_eq!(j("/other?code=C&state=S"), CallbackOutcome::NotFound);
        assert_eq!(j("/auth/callback?code=C&state=X"), CallbackOutcome::StateMismatch);
        assert_eq!(j("/auth/callback?code=C"), CallbackOutcome::StateMismatch);
        assert_eq!(j("/auth/callback?error=access_denied&state=S"), CallbackOutcome::Failed("Authorization failed: access_denied".into()));
        assert_eq!(j("/auth/callback?error=e&error_description=why+not&state=S"), CallbackOutcome::Failed("Authorization failed: why not".into()));
        assert_eq!(j("/auth/callback?state=S"), CallbackOutcome::Failed("Missing authorization code".into()));
        assert_eq!(j("/auth/callback?code=C&state=S"), CallbackOutcome::Ok { code: "C".into(), state: "S".into() });
        let (status, ctype, body) = callback_response(&j("/auth/callback?code=<C>&state=S"));
        assert_eq!((status, ctype), (200, "text/html"));
        assert!(body.contains(r#"{"ok":true,"code":"\u003cC>","state":"S"}"#) && !body.contains("__OAUTH_STATE__"));
        assert_eq!(callback_response(&CallbackOutcome::StateMismatch).0, 400);
    }

    async fn http_get(port: u16, target: &str) -> (u16, String) {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        let status = out.split(' ').nth(1).unwrap().parse().unwrap();
        (status, out.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
    }

    #[tokio::test]
    async fn 콜백_서버는_상태가_맞는_첫_코드만_넘기고_포트가_막히면_임의_포트로_물러선다() {
        let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_port = busy.local_addr().unwrap().port();
        let notes = std::sync::Mutex::new(Vec::new());
        let mut srv = CallbackServer::start(busy_port, "/callback", None, "ST", &mut |m| notes.lock().unwrap().push(m.to_string())).await.unwrap();
        assert!(notes.lock().unwrap()[0].starts_with(&format!("Preferred port {busy_port} unavailable, using port ")));
        let port: u16 = srv.redirect_uri.rsplit(':').next().unwrap().split('/').next().unwrap().parse().unwrap();
        assert_ne!(port, busy_port);
        assert!(srv.redirect_uri.ends_with("/callback") && srv.redirect_uri.starts_with("http://localhost:"));
        assert_eq!(http_get(port, "/nope").await, (404, "Not Found".into()));
        assert_eq!(http_get(port, "/callback?code=X&state=BAD").await, (400, "State mismatch".into()));
        assert_eq!(http_get(port, "/callback?code=THE%2BCODE&state=ST").await.0, 200);
        assert_eq!(srv.rx.recv().await, Some(Ok(("THE+CODE".into(), "ST".into()))));
        // 고정 리디렉션이 있으면 포트가 막혔을 때 물러서지 않고 실패한다.
        let e = CallbackServer::start(busy_port, "/auth/callback", Some("http://localhost:1455/auth/callback"), "S", &mut |_| {}).await.err().unwrap();
        assert_eq!(e, format!("OAuth callback port {busy_port} unavailable; cannot fall back to a random port when oauth.redirectUri is set"));
    }
}
