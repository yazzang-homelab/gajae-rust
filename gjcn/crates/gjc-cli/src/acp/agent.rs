//! ACP 메서드 처리. 원본 `AcpAgent`(`acp-agent.ts` 1905~2330)의 이식이다.

use super::{
    broker::{self, Broker, BrokerError},
    invalid_params,
    link::{self, Endpoint, HostError, HostLink, Inbound},
    mapper, prompt,
    rpc::{Out, RpcError},
    session::{Lifecycle, Session, Terminal, failure_wire, iso_now},
    state,
};
use crate::args::Args;
use gjc_session::Paths;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{mpsc::UnboundedReceiver, oneshot};

/// 응답을 쓴 뒤에 이어서 낼 일.
pub enum After {
    /// 새·불러온 세션: 쓸 수 있는 명령 목록과 쉬는 중 알림(원본 `#scheduleBootstrap`).
    Bootstrap(String),
    /// 프롬프트가 끝났다. 참이면 정상 종료(원본 `#emitEndOfTurnUpdates`), 거짓이면 쉬는 중만 알린다.
    TurnEnd(String, bool),
}

pub struct Agent {
    out: Arc<Out>,
    paths: Paths,
    /// 호스트 자식에 넘기는 인자(모델 등 시작 옵션).
    extra: Vec<String>,
    /// 브로커 길을 쓰지 않는가. 브로커가 호스트에 못 넘기는 시작 옵션(`--session-dir`)이 있으면 참이다.
    direct_only: bool,
    broker: Broker,
    caps: Mutex<Value>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

/// 이식 대상 원본(gajae-code TS)의 버전. 호스트 모드와 같은 값을 알린다.
const ORIGINAL_VERSION: &str = "0.20.0";
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(60);

/// 원본 `MAX_PROMPT_FRAME_BYTES`(`acp-agent.ts` 116)·`PROMPT_FRAME_ID_PLACEHOLDER`(122)·`MAX_STAGED_PROMPT_IMAGES`(`utils/image-limits.ts`)·
/// `MAX_IMAGE_INPUT_BYTES`·`MAX_PROMPT_IMAGE_CHUNK_BYTES`.
const MAX_PROMPT_FRAME_BYTES: usize = 256 * 1024;
const PROMPT_FRAME_ID_PLACEHOLDER: &str = "00000000-0000-4000-8000-000000000000";
const MAX_STAGED_PROMPT_IMAGES: usize = 16;
const MAX_IMAGE_INPUT_BYTES: usize = 20 * 1024 * 1024;
const MAX_PROMPT_IMAGE_CHUNK_BYTES: usize = 96 * 1024;

fn images_json(images: &[(String, String)]) -> Vec<Value> {
    images.iter().map(|(data, mime)| json!({"data": data, "mimeType": mime})).collect()
}

/// 원본 `promptFrameBytes`: 호스트가 실제로 받는 프레임(`{type, operation, input + clientRef, id}`, 스킬이면 `confirm:false`도)의 바이트.
fn prompt_frame_bytes(input: &Value, client_ref: &str, skill: bool) -> usize {
    let mut input = input.clone();
    input["clientRef"] = json!(client_ref);
    let mut frame = json!({"type": "control_request", "operation": if skill { "skill.invoke" } else { "turn.prompt" }, "input": input});
    if skill {
        frame["confirm"] = json!(false);
    }
    frame["id"] = json!(PROMPT_FRAME_ID_PLACEHOLDER);
    serde_json::to_string(&frame).map_or(0, |text| text.len())
}

/// 원본 `AcpSdkAdapter.stagePromptImage`(`sdk/acp/adapter.ts` 488–530): `turn.image.begin` → 96 KiB씩 `append` → `finish`. 올린 id를 돌려준다.
async fn stage_image(session: &Arc<Session>, data: &str, mime: &str, batch_id: &str) -> Result<String, RpcError> {
    use base64::Engine;
    use sha2::{Digest, Sha256};
    // 풀지 않고 크기를 어림한다(Node `Buffer.byteLength(_, "base64")`: 길이 × 3 / 4에서 채움 문자를 뺀다).
    let padding = data.bytes().rev().take(2).take_while(|b| *b == b'=').count();
    if (data.len() * 3 / 4).saturating_sub(padding) > MAX_IMAGE_INPUT_BYTES {
        return Err(RpcError::adapter("invalid_input", format!("Image exceeds the {} MiB size limit.", MAX_IMAGE_INPUT_BYTES / 1024 / 1024)));
    }
    // Node의 `Buffer.from(_, "base64")`처럼 느슨하게 푼다(모르는 글자는 건너뛰고 채움은 선택).
    let cleaned: String = data.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/')).collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD.decode(cleaned.trim_end_matches('=')).unwrap_or_default();
    let digest = Sha256::digest(&bytes).iter().fold(String::new(), |mut acc, b| {
        acc.push_str(&format!("{b:02x}"));
        acc
    });
    let begun = session.link.control("turn.image.begin", json!({"mimeType": mime, "byteLength": bytes.len(), "sha256": digest, "batchId": batch_id})).await.map_err(host_error)?;
    let Some(image_id) = begun.get("id").and_then(Value::as_str).filter(|i| !i.is_empty()).map(str::to_string) else {
        return Err(RpcError::adapter("invalid_response", "SDK turn.image.begin returned no upload ID."));
    };
    let uploaded = async {
        for (sequence, chunk) in bytes.chunks(MAX_PROMPT_IMAGE_CHUNK_BYTES).enumerate() {
            session.link.control("turn.image.append", json!({"id": image_id, "sequence": sequence, "data": base64::engine::general_purpose::STANDARD.encode(chunk)})).await?;
        }
        session.link.control("turn.image.finish", json!({"id": image_id})).await
    }
    .await;
    if let Err(error) = uploaded {
        discard_images(session, std::slice::from_ref(&image_id)).await;
        return Err(host_error(error));
    }
    Ok(image_id)
}

/// 원본 `discardPromptImage`: 올리다 만 것과 올려 둔 것을 버린다(이미 쓴 id는 아무 일도 없다).
async fn discard_images(session: &Arc<Session>, ids: &[String]) {
    for image_id in ids {
        let _ = session.link.control("turn.image.discard", json!({"id": image_id})).await;
    }
}

/// 원본 `acpProviderRegistrations`의 `fs` 항목: 클라이언트가 알린 방법만 정의로 싣는다(`readTextFile`·`writeTextFile`은 따로 고를 수 있다).
fn fs_definitions(caps: &Value) -> Option<Value> {
    let mut definitions = Vec::new();
    if caps.pointer("/fs/readTextFile") == Some(&Value::Bool(true)) {
        definitions.push(json!({"name": "fs.readTextFile"}));
    }
    if caps.pointer("/fs/writeTextFile") == Some(&Value::Bool(true)) {
        definitions.push(json!({"name": "fs.writeTextFile"}));
    }
    (!definitions.is_empty()).then(|| Value::Array(definitions))
}

/// 임대 하트비트 간격(원본 `REVERSE_HEARTBEAT_MS`).
const HEARTBEAT: Duration = Duration::from_secs(5);

/// 세션이 닫힐 때까지 임대를 늘린다(호스트 임대 수명 15초).
async fn heartbeat_loop(session: Arc<Session>, lease_id: String) {
    loop {
        tokio::time::sleep(HEARTBEAT).await;
        if session.lock().closed || !session.link.heartbeat(&lease_id) {
            return;
        }
    }
}

fn host_error(error: HostError) -> RpcError {
    let code = match error.code.as_str() {
        "invalid_input" => "invalid_input",
        "not_found" => "not_found",
        "unsupported" => "unsupported",
        "operation_prohibited" => "operation_prohibited",
        _ => "internal",
    };
    RpcError::adapter(code, error.message)
}

/// 브로커가 거절한 요청은 코드를 그대로 싣는다(원본 `AcpSdkAdapterError(failure.code, …)`, `acp-agent.ts` 447).
fn broker_rpc(error: BrokerError) -> RpcError {
    let error = error.into_host_error();
    RpcError::adapter(&error.code, error.message)
}

fn param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Agent {
    pub fn new(out: Arc<Out>, args: &Args, paths: Paths) -> Arc<Agent> {
        let mut extra = Vec::new();
        if let Some(model) = &args.model {
            extra.extend(["--model".to_string(), model.clone()]);
        }
        if let Some(dir) = &args.session_dir {
            extra.extend(["--session-dir".to_string(), dir.clone()]);
        }
        let broker = Broker::new(paths.agent_dir().to_path_buf());
        Arc::new(Agent { out, paths, extra, direct_only: args.session_dir.is_some(), broker, caps: Mutex::new(Value::Null), sessions: Mutex::new(HashMap::new()) })
    }

    /// 클라이언트가 끊었다: 직접 띄운 호스트는 끝낸다. 브로커가 띄운 호스트와 터미널 호스트는 그대로 둔다(원본 `#dispose`의 `closeRemote=false`).
    pub fn shutdown(&self) {
        let sessions: Vec<_> = lock(&self.sessions).drain().map(|(_, s)| s).collect();
        for session in sessions {
            session.lock().closed = true;
            if let Some(mut child) = lock(&session.child).take() {
                link::terminate(&mut child);
            }
        }
    }

    fn session(&self, id: &str) -> Result<Arc<Session>, RpcError> {
        lock(&self.sessions).get(id).cloned().ok_or_else(|| RpcError::adapter("not_found", format!("Unknown session, not found: {id}")))
    }

    fn session_id(params: &Value) -> Result<&str, RpcError> {
        param(params, "sessionId").ok_or_else(|| invalid_params("sessionId is required."))
    }

    /// 허락 처리 방식(원본 `resolveAcpPermissionMode`): 클라이언트 메타가 먼저, 없으면 환경 변수, 그 밖은 prompt.
    fn permission_prompt(&self) -> bool {
        let caps = lock(&self.caps);
        let raw = match caps.get("_meta").and_then(|m| m.get("gjc")).filter(|g| g.get("permissionHandling").is_some()) {
            Some(gjc) => gjc["permissionHandling"].as_str().map(str::to_string),
            None => std::env::var("GJC_ACP_PERMISSION_MODE").ok(),
        };
        !matches!(raw.as_deref(), Some("auto" | "always-allow"))
    }

    pub async fn handle_request(self: &Arc<Self>, method: &str, params: Value) -> (Result<Value, RpcError>, Option<After>) {
        match method {
            "initialize" => (Ok(self.initialize(&params)), None),
            "authenticate" => {
                let terminal = lock(&self.caps).pointer("/auth/terminal") == Some(&Value::Bool(true));
                let id = param(&params, "methodId").unwrap_or("");
                if id == "agent" || (terminal && id == "terminal") {
                    (Ok(json!({})), None)
                } else {
                    (Err(RpcError::plain(format!("Unknown ACP auth method: {id}"))), None)
                }
            }
            "session/new" => self.bootstrap_result(self.new_session(&params).await),
            "session/load" => self.bootstrap_result(self.load_session(&params, true).await),
            "session/resume" => self.bootstrap_result(self.load_session(&params, false).await),
            "session/prompt" => self.prompt(&params).await,
            "session/close" => (self.close_session(&params).await, None),
            "session/list" => (self.list_sessions(&params).await, None),
            "session/delete" => (self.delete_session(&params).await, None),
            "session/fork" => self.bootstrap_result(self.fork_session(&params).await),
            "session/set_mode" => (self.set_mode(&params).await, None),
            "session/set_model" => (self.set_config(&json!({"sessionId": param(&params, "sessionId"), "configId": state::MODEL_ID, "value": param(&params, "modelId")})).await.map(|_| json!({})), None),
            "session/set_config_option" => (self.set_config(&params).await, None),
            "_gjc/sdk/query" => (self.sdk_passthrough(&params, false).await, None),
            "_gjc/sdk/control" => (self.sdk_passthrough(&params, true).await, None),
            other => (Err(RpcError::method_not_found(other)), None),
        }
    }

    /// 원본 `_gjc/sdk/query|control`: ACP에서 금지된 연산은 막고 나머지는 호스트의 응답 봉투를 그대로 돌려준다.
    async fn sdk_passthrough(&self, params: &Value, control: bool) -> Result<Value, RpcError> {
        let session = self.session(Self::session_id(params)?)?;
        let (kind, key) = if control { ("control", "operation") } else { ("query", "query") };
        let name = param(params, key).ok_or_else(|| invalid_params(&format!("{key} is required.")))?;
        // 금지된 연산은 오류 응답이 아니라 `{ok:false, error}` 결과로 돌아간다(원본 실측).
        if let Some((code, message)) = state::disposition_error(kind, name) {
            return Ok(json!({"ok": false, "error": {"code": code, "message": message}}));
        }
        let input = params.get("input").cloned().unwrap_or_else(|| json!({}));
        let response = if control {
            let extra = params.get("confirm").map(|c| ("confirm", c.clone()));
            // 제어는 성공하면 `result`만, 실패하면 봉투 그대로 돌려준다(원본 실측: `permission_mode.set` → `{changed, mode}`).
            return session.link.control_raw(name, input, extra).await.map_err(host_error).map(|envelope| match envelope.get("result") {
                Some(result) if envelope.get("ok") != Some(&Value::Bool(false)) => result.clone(),
                _ => envelope,
            });
        } else {
            session.link.query_raw(name, input, param(params, "cursor")).await
        };
        // 실패한 조회는 `{error, ok:false}`만 돌려준다: 어댑터가 호스트 봉투의 `id`·`type`을 떼고 낸다(원본 실측).
        response.map_err(host_error).map(|mut envelope| {
            if envelope.get("ok") == Some(&Value::Bool(false))
                && let Some(object) = envelope.as_object_mut()
            {
                object.remove("id");
                object.remove("type");
            }
            envelope
        })
    }

    fn bootstrap_result(&self, result: Result<(String, Value), RpcError>) -> (Result<Value, RpcError>, Option<After>) {
        match result {
            Ok((id, value)) => (Ok(value), Some(After::Bootstrap(id))),
            Err(e) => (Err(e), None),
        }
    }

    pub async fn handle_notification(self: &Arc<Self>, method: &str, params: Value) {
        if method == "session/cancel"
            && let Some(id) = param(&params, "sessionId")
            && let Ok(session) = self.session(id)
        {
            self.cancel(&session).await;
        }
    }

    fn initialize(&self, params: &Value) -> Value {
        let caps = params.get("clientCapabilities").cloned().unwrap_or(Value::Null);
        let terminal = caps.pointer("/auth/terminal") == Some(&Value::Bool(true));
        *lock(&self.caps) = caps;
        let mut methods = vec![json!({"id": "agent", "name": "Use existing local credentials", "description": "Authenticate via the provider keys/OAuth state already configured under ~/.gjc."})];
        if terminal {
            methods.push(json!({"type": "terminal", "id": "terminal", "name": "Set up Gajae Code in terminal", "description": "Launch the gjc TUI to add provider keys and select models.", "args": ["--acp-terminal-auth"]}));
        }
        json!({
            "protocolVersion": 1,
            "_meta": {"gjc": {"ephemeralSessions": true}},
            "agentInfo": {"name": "gajae-code", "title": "Gajae Code", "version": ORIGINAL_VERSION},
            "authMethods": methods,
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {"embeddedContext": true, "image": true},
                "mcpCapabilities": {"http": true},
                "sessionCapabilities": {"list": {}, "fork": {}, "resume": {}, "close": {}, "delete": {}},
            },
        })
    }

    /// 새·불러오기 공통 입력 검사(원본 `#assertAbsoluteCwd`·`#assertNoAdditionalDirectories`·`#mcpServers`).
    fn check_location(params: &Value) -> Result<PathBuf, RpcError> {
        let cwd = param(params, "cwd").unwrap_or("");
        if !Path::new(cwd).is_absolute() {
            return Err(RpcError::plain(format!("ACP cwd must be an absolute path: {cwd}")));
        }
        if params.get("additionalDirectories").and_then(Value::as_array).is_some_and(|d| !d.is_empty()) {
            return Err(RpcError::adapter("unsupported", "ACP additional directories are not supported."));
        }
        if params.get("mcpServers").and_then(Value::as_array).is_some_and(|d| !d.is_empty()) {
            return Err(RpcError::adapter("unsupported", "ACP MCP servers are not supported by the headless core."));
        }
        Ok(PathBuf::from(cwd))
    }

    /// 세션 호스트를 띄우거나 되살려 붙이고 등록한다. 브로커가 있으면 브로커가 띄운다(원본 `#launchSessionWithMcp`). 브로커를 쓸 수 없을 때만
    /// 이 프로세스가 직접 자식 호스트를 띄운다(운영 agent-dir에서는 Rust 브로커를 띄우지 않는다, 세대 정책 G1).
    async fn attach(self: &Arc<Self>, cwd: &Path, resume: Option<&str>, fork: Option<&str>, ephemeral: bool) -> Result<Arc<Session>, RpcError> {
        // 임시 세션은 브로커가 아직 지원하지 않고(`ephemeral_unsupported`), `--session-dir`은 브로커가 호스트에 넘기지 못한다.
        if !ephemeral && !self.direct_only && let Some(endpoint) = self.launch_via_broker(cwd, resume, fork).await? {
            return self.register(cwd, endpoint, None, false).await;
        }
        // 브로커를 쓸 수 없어 직접 띄우는 길(원본에는 없다)만 기록 저장소를 직접 읽는다.
        let source = resume.or(fork);
        if let Some(id) = source
            && gjc_session::session::list(&self.paths, cwd).iter().all(|s| s.id != id)
        {
            return Err(RpcError::adapter("not_found", format!("Saved ACP session does not exist: {id}")));
        }
        let (mut child, endpoint) = link::spawn_host(cwd, resume, fork, &self.extra, READY_TIMEOUT).await.map_err(host_error)?;
        match HostLink::connect(&endpoint).await {
            Ok(pair) => self.register_connected(cwd, &endpoint, pair, Some(child), ephemeral).await,
            Err(e) => {
                link::terminate(&mut child);
                Err(host_error(e))
            }
        }
    }

    /// 브로커로 새로 만들거나(`session.create`)·이어받거나(`session.resume`)·갈라(`session.fork`) endpoint를 받는다. 브로커를 쓸 수 없으면 `None`.
    async fn launch_via_broker(&self, cwd: &Path, resume: Option<&str>, fork: Option<&str>) -> Result<Option<Endpoint>, RpcError> {
        let cwd_text = cwd.to_string_lossy().into_owned();
        let mut input = json!({"cwd": cwd_text, "target": {"path": cwd_text}});
        if let Some(model) = self.extra.iter().position(|a| a == "--model").and_then(|i| self.extra.get(i + 1)) {
            input["modelId"] = json!(model);
        }
        let operation = match (resume, fork) {
            (None, None) => "session.create",
            (Some(id), _) | (None, Some(id)) => {
                // 원본 `#resolveSavedSession`(`acp-agent.ts` 4667): 브로커 `session.list`의 `savedSession`으로 기록 경로를 얻는다.
                let path = match self.broker.saved_path(id, &cwd_text).await {
                    Ok(Some(path)) => path,
                    Ok(None) => return Err(RpcError::adapter("not_found", format!("Saved ACP session does not exist: {id}"))),
                    Err(BrokerError::Unavailable(_)) => return Ok(None),
                    Err(e) => return Err(broker_rpc(e)),
                };
                if resume.is_some() {
                    input["sessionId"] = json!(id);
                    input["sessionPath"] = json!(path);
                    "session.resume"
                } else {
                    input["sourceSessionId"] = json!(id);
                    input["sourceSessionPath"] = json!(path);
                    "session.fork"
                }
            }
        };
        match self.broker.launch(operation, input).await {
            Ok(launched) => Ok(Some(launched.endpoint)),
            Err(BrokerError::Unavailable(_)) => Ok(None),
            Err(e) => Err(broker_rpc(e)),
        }
    }

    /// 이미 떠 있는 호스트를 브로커 색인으로 찾는다(원본 `#scopedBrokerSession`). 살아 있으면 그 endpoint에 붙고(호스트를 다시 띄우지 않는다),
    /// 없거나 죽었으면 `None`. 브로커를 쓸 수 없어도 `None`이다.
    async fn attach_live(self: &Arc<Self>, cwd: &Path, id: &str) -> Result<Option<Arc<Session>>, RpcError> {
        let canonical = broker::canonical_cwd(&cwd.to_string_lossy());
        let listed = match self.broker.list().await {
            Ok(listed) => listed,
            Err(BrokerError::Unavailable(_)) => return Ok(None),
            Err(e) => return Err(broker_rpc(e)),
        };
        let mut matches = listed.iter().filter(|row| row.get("sessionId").and_then(Value::as_str) == Some(id));
        let Some(row) = matches.next() else { return Ok(None) };
        if matches.next().is_some() {
            return Err(RpcError::adapter("conflict", format!("Broker returned duplicate session id: {id}")));
        }
        if row.pointer("/locator/cwd").and_then(Value::as_str) != Some(canonical.as_str()) {
            return Err(RpcError::adapter("conflict", format!("Broker returned conflicting session scope for {id}.")));
        }
        if row.get("live") != Some(&Value::Bool(true)) {
            return Ok(None);
        }
        // 색인이 살아 있다고 해도 endpoint 신원이 바뀌었으면(`endpoint_stale`·`resource_gone`) 이어받기로 넘어간다(원본 3567-3575).
        let endpoint = match self.broker.endpoint(id, row).await {
            Ok(endpoint) => endpoint,
            Err(_) => return Ok(None),
        };
        self.register(cwd, endpoint, None, false).await.map(Some)
    }

    /// 끝점에 붙어 세션을 등록한다. `child`가 있으면 직접 띄운 호스트다.
    async fn register(self: &Arc<Self>, cwd: &Path, endpoint: Endpoint, child: Option<std::process::Child>, ephemeral: bool) -> Result<Arc<Session>, RpcError> {
        let pair = HostLink::connect(&endpoint).await.map_err(host_error)?;
        self.register_connected(cwd, &endpoint, pair, child, ephemeral).await
    }

    /// 호스트의 시작 제어 출처(원본 `resolveStartupProvenance`, `startup-provenance.ts`): `sdk`면 이 ACP가 수명을 쥐고, `cli`면 터미널 호스트가 쥔다.
    async fn control_surface(link: &HostLink, id: &str) -> Result<Lifecycle, RpcError> {
        let response = link.query("runtime.capabilities", json!({}), None).await.map_err(|e| RpcError::adapter("unavailable", format!("ACP session {id} did not answer runtime.capabilities, so its startup control provenance is unknown ({}).", e.message)))?;
        let caps = state::page_items(&response).first().cloned().unwrap_or(response);
        match (caps.get("promptTerminalOutcomeVersion").and_then(Value::as_u64), caps.get("primaryControlSurface").and_then(Value::as_str)) {
            (Some(1), Some("sdk")) => Ok(Lifecycle::Broker),
            (Some(1), Some("cli")) => Ok(Lifecycle::Foreign),
            _ => Err(RpcError::adapter("unavailable", format!("ACP session {id} is served by a live GJC host that predates startup control provenance. Upgrading the client does not upgrade that already-running host: stop it, then reopen the session so the current build resumes it from its stored record."))),
        }
    }

    async fn register_connected(self: &Arc<Self>, cwd: &Path, endpoint: &Endpoint, pair: (Arc<HostLink>, UnboundedReceiver<Inbound>), child: Option<std::process::Child>, ephemeral: bool) -> Result<Arc<Session>, RpcError> {
        let (link, inbound) = pair;
        let id = endpoint.session_id.clone();
        let lifecycle = if child.is_some() { Lifecycle::Direct } else { Self::control_surface(&link, &id).await? };
        let session = Session::new(id.clone(), cwd.to_path_buf(), link, child, ephemeral, lifecycle, self.out.clone());
        // 터미널 호스트는 허락·역방향 임대의 권한을 스스로 쥐므로 건드리지 않는다(원본 3693: `primaryControlSurface === "sdk"`일 때만).
        if lifecycle == Lifecycle::Foreign {
            return Ok(self.publish(session, inbound));
        }
        // 허락 처리: prompt면 채널을 켜고(모드도 prompt가 된다) 아니면 늘 허락한다(원본 `applyAcpPermissionMode`).
        let prompt_mode = self.permission_prompt();
        let applied = if prompt_mode {
            session.link.control("permission.channel.set", json!({"enabled": true})).await
        } else {
            session.link.control("permission_mode.set", json!({"mode": "allow"})).await
        };
        if let Err(e) = applied {
            self.discard(&session);
            return Err(host_error(e));
        }
        // 클라이언트가 파일 읽기·쓰기를 알렸으면 그 능력의 역방향 임대를 잡는다(원본 `acpProviderRegistrations`의 `fs`; 알린 방법만 정의로 싣는다).
        // 터미널(`terminal`)은 원본 세션 호스트가 연결하지 않는 능력이라 도구 실행은 그대로 로컬이다.
        if let Some(definitions) = self.fs_definitions() {
            match session.link.register_provider("fs", definitions).await {
                Ok(lease_id) => {
                    tokio::spawn(heartbeat_loop(session.clone(), lease_id));
                }
                Err(e) => {
                    self.discard(&session);
                    return Err(host_error(e));
                }
            }
        }
        Ok(self.publish(session, inbound))
    }

    /// 세션을 등록하고 호스트 프레임 펌프와 허락 루프를 돌린다.
    fn publish(self: &Arc<Self>, session: Arc<Session>, inbound: UnboundedReceiver<Inbound>) -> Arc<Session> {
        lock(&self.sessions).insert(session.id.clone(), session.clone());
        let agent = self.clone();
        tokio::spawn(session.clone().pump(inbound, move |id| {
            lock(&agent.sessions).remove(id);
        }));
        tokio::spawn(self.clone().permission_loop(session.clone()));
        session
    }

    /// 클라이언트가 알린 파일 능력의 정의 목록. 둘 다 없으면 `None`.
    fn fs_definitions(&self) -> Option<Value> {
        fs_definitions(&lock(&self.caps))
    }

    fn discard(&self, session: &Arc<Session>) {
        lock(&self.sessions).remove(&session.id);
        session.lock().closed = true;
        if let Some(mut child) = lock(&session.child).take() {
            link::terminate(&mut child);
        }
        // 이 ACP가 띄운 브로커 호스트는 버릴 때 브로커로 닫는다(원본 `#discardNewSession`).
        if session.lifecycle == Lifecycle::Broker {
            let (broker, id) = (self.broker.clone(), session.id.clone());
            tokio::spawn(async move {
                let _ = broker.close(&id).await;
            });
        }
    }

    async fn new_session(self: &Arc<Self>, params: &Value) -> Result<(String, Value), RpcError> {
        let ephemeral = match params.pointer("/_meta/gjc/ephemeral") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(RpcError::adapter("invalid_input", "ACP _meta.gjc.ephemeral must be a boolean.")),
        };
        let cwd = Self::check_location(params)?;
        let session = self.attach(&cwd, None, None, ephemeral).await?;
        match self.session_state(&session).await {
            Ok(state) => Ok((session.id.clone(), with_id(&session.id, state))),
            Err(e) => {
                self.discard(&session);
                Err(e)
            }
        }
    }

    /// `session/fork`(원본 `unstable_forkSession`, `acp-agent.ts` 2041): 저장된 세션을 찾아(없으면 `not_found`) 그 기록을 옮긴 새 세션을
    /// 호스트 자식으로 띄운다. 응답은 `session/resume`처럼 새 세션의 상태이고 재생은 없다.
    async fn fork_session(self: &Arc<Self>, params: &Value) -> Result<(String, Value), RpcError> {
        let source = Self::session_id(params)?.to_string();
        let cwd = Self::check_location(params)?;
        let session = self.attach(&cwd, None, Some(&source), false).await?;
        match self.session_state(&session).await {
            Ok(state) => Ok((session.id.clone(), with_id(&session.id, state))),
            Err(e) => {
                self.discard(&session);
                Err(e)
            }
        }
    }

    async fn load_session(self: &Arc<Self>, params: &Value, replay: bool) -> Result<(String, Value), RpcError> {
        let id = Self::session_id(params)?.to_string();
        let cwd = Self::check_location(params)?;
        if lock(&self.sessions).get(&id).is_some_and(|s| s.ephemeral) {
            return Err(RpcError::adapter("operation_prohibited", format!("ACP temporary session {id} cannot be loaded or resumed.")));
        }
        // 이미 붙어 있으면 그대로 쓴다.
        let existing = lock(&self.sessions).get(&id).cloned();
        let session = match existing {
            Some(s) => s,
            // 색인이 살아 있다고 하는 호스트에는 붙기만 하고, 아니면 이어받아 띄운다(원본 `#resolveExistingAttachment`).
            None if !self.direct_only => match self.attach_live(&cwd, &id).await? {
                Some(session) => session,
                None => self.attach(&cwd, Some(&id), None, false).await?,
            },
            None => self.attach(&cwd, Some(&id), None, false).await?,
        };
        if replay && let Err(e) = self.replay(&session).await {
            self.discard(&session);
            return Err(e);
        }
        let state = self.session_state(&session).await?;
        Ok((session.id.clone(), state))
    }

    /// 쓸 수 있는 명령과 쉬는 중 알림(응답 뒤).
    async fn bootstrap(&self, id: &str) {
        let Ok(session) = self.session(id) else { return };
        let skills = session.link.query("skill.list/state", json!({}), None).await.ok();
        session.update(json!({"sessionUpdate": "available_commands_update", "availableCommands": available_commands(skills.as_ref())}));
        session.publish_phase(false, false);
    }

    pub async fn after_response(&self, after: After) {
        match after {
            After::Bootstrap(id) => self.bootstrap(&id).await,
            After::TurnEnd(id, ok) => {
                let Ok(session) = self.session(&id) else { return };
                if !ok {
                    session.publish_phase(false, false);
                    return;
                }
                let usage = session.link.query("context.get", json!({}), None).await.ok().and_then(|r| r.get("usage").cloned());
                let title = session.link.query("session.metadata", json!({}), None).await.ok().and_then(|r| state::page_items(&r).first().and_then(|i| i.get("name")?.as_str().map(str::to_string)));
                if session.lock().active.is_some() {
                    return;
                }
                if let Some(usage) = usage
                    && let (Some(used), Some(size)) = (usage.get("tokens").and_then(Value::as_f64), usage.get("contextWindow").and_then(Value::as_f64))
                {
                    session.update(json!({"sessionUpdate": "usage_update", "size": size, "used": used}));
                }
                let mut update = json!({"sessionUpdate": "session_info_update"});
                if let Some(title) = title.filter(|t| !t.is_empty()) {
                    update["title"] = json!(title);
                }
                update["updatedAt"] = json!(iso_now());
                update["_meta"] = json!({"gjcPhase": "idle", "running": false, "gjcRunning": false});
                session.update(update);
            }
        }
    }

    async fn session_state(&self, session: &Arc<Session>) -> Result<Value, RpcError> {
        let config = session.link.query("config.list/get", json!({}), None).await.map_err(host_error)?;
        let catalog = json!({"page": {"items": collect_items(&session.link, "models.list/current").await?}});
        // 쓸 수 있는 공급자만 고른다(원본 `collectActiveProviderIds`). 호스트가 이 조회를 모르면 전체 목록을 쓴다.
        let active = match collect_items(&session.link, "providers.list/active").await {
            Ok(items) => Some(items.iter().filter_map(|i| i.get("provider").and_then(Value::as_str).map(str::to_string)).collect::<HashSet<_>>()),
            Err(_) => None,
        };
        Ok(state::session_state(&config, &catalog, active.as_ref()))
    }

    async fn close_session(&self, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?;
        let session = lock(&self.sessions).remove(id);
        if let Some(session) = session {
            self.release(&session).await?;
        }
        Ok(json!({}))
    }

    /// 호스트를 끝내고(임시 세션이면 파일도 지운다). 브로커가 띄운 호스트는 브로커 `session.close`로 닫고, 터미널 호스트는 붙임만 푼다(원본 `#closeOwnedSession`).
    async fn release(&self, session: &Arc<Session>) -> Result<(), RpcError> {
        let tx = {
            let mut st = session.lock();
            st.closed = true;
            st.active.take().and_then(|mut a| a.tx.take())
        };
        if let Some(tx) = tx {
            let _ = tx.send(Terminal::Closed("session closed".into()));
        }
        let child = lock(&session.child).take();
        if let Some(mut child) = child {
            let _ = tokio::task::spawn_blocking(move || link::terminate(&mut child)).await;
        }
        if session.ephemeral {
            self.remove_files(&session.id, &session.cwd);
        }
        if session.lifecycle == Lifecycle::Broker {
            match self.broker.close(&session.id).await {
                // 이미 사라진 호스트는 닫힌 것이다(원본 `#isAlreadyGone`).
                Ok(()) => {}
                Err(BrokerError::Failed(e)) if matches!(e.code.as_str(), "resource_gone" | "not_found") => {}
                Err(e) => return Err(RpcError::adapter("terminal_uncertain", format!("ACP session cleanup is uncertain: {}", e.into_host_error().message))),
            }
        }
        Ok(())
    }

    fn remove_files(&self, id: &str, cwd: &Path) {
        for info in gjc_session::session::list(&self.paths, cwd) {
            if info.id == id {
                let _ = std::fs::remove_file(&info.path);
            }
        }
    }

    async fn delete_session(&self, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?;
        // 터미널 호스트가 쥔 세션을 지운다고 하면 하지도 않은 삭제를 했다고 답하지 않고 거절한다(원본 `deleteSession`).
        if lock(&self.sessions).get(id).is_some_and(|s| s.lifecycle == Lifecycle::Foreign) {
            return Err(RpcError::adapter("operation_prohibited", format!("ACP session {id} is owned by its terminal host; delete it from that session instead.")));
        }
        let live = lock(&self.sessions).remove(id);
        if let Some(session) = live {
            let cwd = session.cwd.clone();
            self.release(&session).await?;
            // 브로커가 띄운 세션의 기록은 브로커 `session.delete`로 지운다. 브로커를 쓸 수 없으면 직접 지운다.
            if session.lifecycle == Lifecycle::Broker {
                let cwd_text = cwd.to_string_lossy().into_owned();
                match self.broker.saved_path(id, &cwd_text).await {
                    Ok(Some(path)) => match self.broker.delete(id, &path, &cwd_text).await {
                        Ok(()) => return Ok(json!({})),
                        Err(BrokerError::Unavailable(_)) => {}
                        Err(e) => return Err(broker_rpc(e)),
                    },
                    Ok(None) => return Ok(json!({})),
                    Err(BrokerError::Unavailable(_)) => {}
                    Err(e) => return Err(broker_rpc(e)),
                }
            }
            self.remove_files(id, &cwd);
            return Ok(json!({}));
        }
        // 알 수 없는 세션은 아무 일도 하지 않는다(원본 `deleteSession`).
        let root = self.paths.sessions_root();
        if let Ok(dirs) = std::fs::read_dir(root) {
            for dir in dirs.flatten() {
                for info in gjc_session::session::list_dir(&dir.path()) {
                    if info.id == id {
                        let _ = std::fs::remove_file(&info.path);
                    }
                }
            }
        }
        Ok(json!({}))
    }

    /// `session/list`(원본 `listSessions`·`paginateAcpSessions`·`#cursor`, `acp-agent.ts` 482–522·2077·6386): 브로커 색인의 세션을 cwd로 좁혀 한 쪽 50건, 커서는 건너뛸 개수를 적은 글이다.
    /// 브로커를 쓸 수 없을 때만 저장된 기록 폴더를 훑는다.
    async fn list_sessions(&self, params: &Value) -> Result<Value, RpcError> {
        let offset = list_cursor(params.get("cursor"))?;
        let cwd = param(params, "cwd").filter(|c| !c.is_empty());
        if let Some(cwd) = cwd
            && !Path::new(cwd).is_absolute()
        {
            return Err(RpcError::plain(format!("ACP cwd must be an absolute path: {cwd}")));
        }
        let ephemeral: Vec<String> = lock(&self.sessions).values().filter(|s| s.ephemeral).map(|s| s.id.clone()).collect();
        if !self.direct_only {
            match self.broker.list().await {
                Ok(rows) => {
                    let rows: Vec<Value> = rows.into_iter().filter(|r| r.get("sessionId").and_then(Value::as_str).is_none_or(|id| !ephemeral.contains(&id.to_string()))).collect();
                    let (page, total) = broker::paginate(&rows, cwd, offset, SESSION_PAGE_SIZE);
                    return Ok(list_page(page, offset, total));
                }
                Err(BrokerError::Unavailable(_)) => {}
                Err(e) => return Err(broker_rpc(e)),
            }
        }
        let infos = match cwd {
            Some(cwd) => gjc_session::session::list(&self.paths, Path::new(cwd)),
            None => {
                let mut all = Vec::new();
                if let Ok(dirs) = std::fs::read_dir(self.paths.sessions_root()) {
                    for dir in dirs.flatten() {
                        all.extend(gjc_session::session::list_dir(&dir.path()));
                    }
                }
                all.sort_by_key(|s| std::cmp::Reverse(s.modified));
                all
            }
        };
        // 원본은 브로커 색인의 등록 차례(`indexSeq` 오름차순)대로 낸다(실측: 만든 차례, 포크는 원본 뒤). 만든 때(헤더 시각) 오름차순이 가장 가깝다.
        let mut infos = infos;
        infos.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.path.cmp(&b.path)));
        let sessions: Vec<Value> = infos
            .into_iter()
            .filter(|i| !ephemeral.contains(&i.id))
            .map(|i| {
                let updated = chrono::DateTime::<chrono::Utc>::from(i.modified).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
                json!({"sessionId": i.id, "cwd": i.cwd.clone().unwrap_or_default(), "title": i.title.clone().unwrap_or_else(|| i.id.clone()), "updatedAt": updated})
            })
            .collect();
        let total = sessions.len();
        let page: Vec<Value> = sessions.into_iter().skip(offset).take(SESSION_PAGE_SIZE).collect();
        Ok(list_page(page, offset, total))
    }

    async fn set_mode(&self, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?;
        let mode = param(params, "modeId").unwrap_or("");
        if mode != state::DEFAULT_MODE && mode != state::PLAN_MODE {
            return Err(RpcError::plain(format!("Unsupported ACP mode: {mode}")));
        }
        if mode == state::PLAN_MODE {
            return Err(RpcError::adapter("unsupported", "ACP plan mode is not available because this ACP session has no host plan-mode lifecycle."));
        }
        let session = self.session(id)?;
        session.update(json!({"sessionUpdate": "current_mode_update", "currentModeId": state::DEFAULT_MODE}));
        Ok(json!({}))
    }

    async fn set_config(&self, params: &Value) -> Result<Value, RpcError> {
        let id = Self::session_id(params)?;
        let session = self.session(id)?;
        let config_id = param(params, "configId").unwrap_or("");
        let Some(value) = param(params, "value") else {
            return Err(RpcError::plain(format!("Unsupported boolean ACP config option: {config_id}")));
        };
        match config_id {
            state::MODE_ID => {
                self.set_mode(&json!({"sessionId": id, "modeId": value})).await?;
            }
            state::MODEL_ID => {
                session.link.control("model.set", json!({"id": value})).await.map_err(host_error)?;
            }
            state::THINKING_ID => {
                let before = self.session_state(&session).await?;
                let allowed = before["configOptions"].as_array().and_then(|o| o.iter().find(|o| o["id"] == state::THINKING_ID)).is_some_and(|o| o["options"].as_array().is_some_and(|l| l.iter().any(|l| l["value"] == value)));
                if !allowed {
                    return Err(RpcError::plain(format!("Unsupported thinking level: {value}")));
                }
                session.link.control("thinking.set", json!({"level": value})).await.map_err(host_error)?;
            }
            other => {
                let Some(operation) = state::config_control(other) else {
                    return Err(RpcError::plain(format!("Unknown ACP config option: {other}")));
                };
                session.link.control(operation, json!({"mode": value})).await.map_err(host_error)?;
            }
        }
        let options = self.session_state(&session).await?["configOptions"].clone();
        session.update(json!({"sessionUpdate": "config_option_update", "configOptions": options}));
        Ok(json!({"configOptions": options}))
    }

    /// `session/cancel`: 호스트에 중단을 알린다(원본 `cancel`).
    async fn cancel(&self, session: &Arc<Session>) {
        {
            let mut st = session.lock();
            match st.active.as_mut() {
                Some(active) => active.cancel_requested = true,
                None => return,
            }
        }
        let _ = session.link.control("turn.abort", json!({})).await;
    }

    /// 허락 요청을 호스트에서 길어 올려 클라이언트에 묻는다(원본은 호스트가 역방향 요청을 보낸다).
    async fn permission_loop(self: Arc<Self>, session: Arc<Session>) {
        loop {
            tokio::time::sleep(POLL).await;
            let (closed, active) = {
                let st = session.lock();
                (st.closed, st.active.is_some())
            };
            if closed {
                return;
            }
            if !active {
                continue;
            }
            if let Ok(asks) = session.link.query("ask.requests.list", json!({}), None).await {
                for request in state::page_items(&asks) {
                    let Some(request_id) = request.get("id").and_then(Value::as_str).map(str::to_string) else { continue };
                    // 같은 요청 id는 한 번만 묻는다(여러 질문이면 요청마다 새 id가 붙는다).
                    if !session.lock().perm_seen.insert(request_id.clone()) {
                        continue;
                    }
                    tokio::spawn(self.clone().ask_question(session.clone(), request_id, request));
                }
            }
            let Ok(listed) = session.link.query("permission.requests.list", json!({}), None).await else { continue };
            for request in listed.get("requests").and_then(Value::as_array).cloned().unwrap_or_default() {
                let Some(request_id) = request.get("id").and_then(Value::as_str).map(str::to_string) else { continue };
                if !session.lock().perm_seen.insert(request_id.clone()) {
                    continue;
                }
                tokio::spawn(self.clone().ask_client(session.clone(), request_id, request));
            }
        }
    }

    /// 대기 중인 `ask` 질문을 허락 요청의 선택지로 바꿔 클라이언트에 묻는다(원본 `createSdkPermissionAskAnswerSource`, `sdk/bus/index.ts` 2262).
    /// 고르는 질문만 다룬다. 글로 답하는 질문은 선택지로 나타낼 수 없어 답 없이 둔다.
    async fn ask_question(self: Arc<Self>, session: Arc<Session>, request_id: String, request: Value) {
        // 클라이언트가 `elicitation.form`을 알리면 허락 요청 대신 폼 청구가 답 원천이다(원본 `createSdkUiAskAnswerSource`, `sdk/bus/index.ts` 2176).
        if self.elicits() {
            return self.ask_elicit(session, request_id, request).await;
        }
        // 선택지로 나타낼 수 없는 질문(글 입력)과 보낼 선택지가 없는 질문은 원본 답 원천이 `undefined`를 돌려줘 질문이 취소로 끝난다.
        if request["interaction"] != "selector" {
            self.cancel_ask(&session, &request_id).await;
            return;
        }
        let all: Vec<String> = request["options"].as_array().map(|o| o.iter().filter_map(|l| l.as_str().map(str::to_string)).collect()).unwrap_or_default();
        let transitions = request["transitionCount"].as_u64().filter(|n| *n > 0).map(|n| (n as usize).min(all.len())).unwrap_or(0);
        let bridged = &all[..all.len() - transitions];
        let controls: Vec<&Value> = request["controls"].as_array().map(|c| c.iter().filter(|c| c["enabled"] == true).collect()).unwrap_or_default();
        if bridged.is_empty() && controls.is_empty() {
            self.cancel_ask(&session, &request_id).await;
            return;
        }
        let recommended = request["recommendedIndex"].as_u64().and_then(|i| bridged.get(i as usize));
        let selected: Vec<&str> = request["selectedOptions"].as_array().map(|s| s.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let mark = !selected.is_empty();
        let mut options: Vec<Value> = Vec::new();
        let mut answers: HashMap<String, Value> = HashMap::new();
        for (index, label) in bridged.iter().enumerate() {
            let id = format!("option:{index}");
            answers.insert(id.clone(), json!({"kind": "value", "value": label}));
            let name = if mark { format!("{}{label}", if selected.contains(&label.as_str()) { "[x] " } else { "[ ] " }) } else { label.clone() };
            let name = if Some(label) == recommended { format!("{name} (Recommended)") } else { name };
            options.push(json!({"optionId": id, "name": name, "kind": "allow_once"}));
        }
        for control in controls {
            let id = format!("control:{}", control["id"].as_str().unwrap_or(""));
            answers.insert(id.clone(), json!({"kind": "control", "controlId": control["id"]}));
            options.push(json!({"optionId": id, "name": control["label"], "kind": "allow_once"}));
        }
        let question = request["question"].clone();
        let params = json!({"sessionId": session.id, "toolCall": {"toolCallId": uuid::Uuid::new_v4().to_string(), "toolName": "ask", "title": question, "rawInput": {"question": question}}, "options": options});
        let answer = self.out.request("session/request_permission", params).await;
        let chosen = answer.ok().and_then(|r| {
            let decision = r.get("outcome").filter(|o| o.is_object()).cloned().unwrap_or(r);
            if decision.get("outcome").and_then(Value::as_str) != Some("selected") {
                return None;
            }
            answers.get(decision.get("optionId").and_then(Value::as_str)?).cloned()
        });
        match chosen {
            Some(answer) => {
                let _ = session.link.control("ask.answer", json!({"id": request_id, "answer": answer})).await;
            }
            // 취소·모르는 선택: 원본 답 원천이 `undefined`를 돌려주고 질문 도구가 실행을 멈추며 중단으로 끝난다.
            None => self.cancel_ask(&session, &request_id).await,
        }
    }

    /// 클라이언트가 폼 청구(`elicitation.form`)를 알렸는가.
    fn elicits(&self) -> bool {
        lock(&self.caps).pointer("/elicitation/form").is_some_and(|f| !f.is_null())
    }

    /// 질문을 `elicitation/create` 폼으로 묻는다. 고르는 질문은 `oneOf` 선택지(`option:<i>`·`control:<id>`), 글 질문은 선택지 없는 문자열이다.
    /// 수락하지 않았거나 값이 없거나 모르는 선택이면 답 없이 닫는다(원본은 `undefined`를 돌려준다).
    async fn ask_elicit(self: Arc<Self>, session: Arc<Session>, request_id: String, request: Value) {
        let selector = request["interaction"] == "selector";
        let mut choices: HashMap<String, Value> = HashMap::new();
        let mut one_of: Vec<Value> = Vec::new();
        if selector {
            for (index, label) in request["options"].as_array().into_iter().flatten().filter_map(Value::as_str).enumerate() {
                let value = format!("option:{index}");
                choices.insert(value.clone(), json!({"kind": "value", "value": label}));
                one_of.push(json!({"const": value, "title": label}));
            }
            for control in request["controls"].as_array().into_iter().flatten().filter(|c| c["enabled"] == true) {
                let value = format!("control:{}", control["id"].as_str().unwrap_or(""));
                choices.insert(value.clone(), json!({"kind": "control", "controlId": control["id"]}));
                one_of.push(json!({"const": value, "title": control["label"]}));
            }
        }
        let mut value_schema = json!({"type": "string"});
        if !one_of.is_empty() {
            value_schema["oneOf"] = Value::Array(one_of);
        }
        let params = json!({
            "sessionId": session.id, "mode": "form", "message": request["question"],
            "requestedSchema": {"type": "object", "properties": {"value": value_schema}, "required": ["value"]},
        });
        let response = match self.out.request("elicitation/create", params).await {
            Ok(response) => Some(response),
            // 청구가 오류로 끝나면 답 원천이 던진 오류가 `ask` 도구의 실행 오류가 된다(원본, 실측).
            Err(error) => {
                let message = error["message"].as_str().unwrap_or("ACP reverse request failed.");
                let _ = session.link.control("ask.answer", json!({"id": request_id, "outcome": "failed", "message": message})).await;
                return;
            }
        };
        let value = response.as_ref().filter(|r| r["action"] == "accept").and_then(|r| r["content"]["value"].as_str());
        let answer = match value {
            Some(v) if selector => choices.get(v).cloned(),
            Some(v) => Some(json!({"kind": "value", "value": v})),
            None => None,
        };
        match answer {
            Some(answer) => {
                let _ = session.link.control("ask.answer", json!({"id": request_id, "answer": answer})).await;
            }
            None => self.cancel_ask(&session, &request_id).await,
        }
    }

    /// 질문을 답 없이 닫는다: 호스트의 질문 도구가 실행을 멈추고 중단 결과로 끝난다(`ask.answer`의 `outcome:"cancelled"`).
    async fn cancel_ask(&self, session: &Arc<Session>, request_id: &str) {
        let _ = session.link.control("ask.answer", json!({"id": request_id, "outcome": "cancelled"})).await;
    }

    async fn ask_client(self: Arc<Self>, session: Arc<Session>, request_id: String, request: Value) {
        let params = json!({"sessionId": session.id, "toolCall": request["toolCall"], "options": request["options"]});
        let answer = self.out.request("session/request_permission", params).await;
        let selected = answer.ok().and_then(|r| {
            let decision = r.get("outcome").filter(|o| o.is_object()).cloned().unwrap_or(r);
            (decision.get("outcome").and_then(Value::as_str) == Some("selected")).then(|| decision.get("optionId").and_then(Value::as_str).map(str::to_string)).flatten()
        });
        match selected {
            Some(option) => {
                let _ = session.link.control("permission.respond", json!({"sessionId": session.id, "id": request_id, "optionId": option})).await;
            }
            // 취소: 원본 공급자는 `{outcome:"cancelled"}`를 돌려준다(`acp-client-bridge.ts` 149). 호스트의 `permission.respond`가
            // 받는 같은 뜻의 입력으로 이 요청 하나만 cancelled로 끝낸다.
            None => {
                let _ = session.link.control("permission.respond", json!({"sessionId": session.id, "id": request_id, "outcome": "cancelled"})).await;
            }
        }
    }

    async fn prompt(self: &Arc<Self>, params: &Value) -> (Result<Value, RpcError>, Option<After>) {
        let id = match Self::session_id(params) {
            Ok(id) => id.to_string(),
            Err(e) => return (Err(e), None),
        };
        let session = match self.session(&id) {
            Ok(s) => s,
            Err(e) => return (Err(e), None),
        };
        let blocks: Vec<Value> = params.get("prompt").and_then(Value::as_array).cloned().unwrap_or_default();
        if prompt::is_progress(&blocks) {
            return (self.progress(&session).await, None);
        }
        let payload = match prompt::payload(&blocks) {
            Ok(p) => p,
            Err(r) => return (Err(RpcError::adapter(r.code, r.message)), None),
        };
        if prompt::is_unavailable_slash(&payload.text) {
            return (Err(RpcError::adapter("unsupported", "/import-session is not available in ACP sessions.")), None);
        }
        let client_ref = uuid::Uuid::new_v4().to_string();
        let skill = prompt::skill_invocation(&blocks);
        // 한 요청 프레임은 256 KiB를 넘을 수 없다(원본 `acp-agent.ts` 2597–2641). 넘는 이미지는 `turn.image.*` 업로드로 올려 한 번 쓰는 id로 가리킨다.
        let stage_images = skill.is_none() && !payload.images.is_empty() && prompt_frame_bytes(&json!({"text": payload.text, "images": images_json(&payload.images)}), &client_ref, false) > MAX_PROMPT_FRAME_BYTES;
        let dispatch_bytes = match &skill {
            Some((name, args)) => prompt_frame_bytes(&json!({"name": name, "args": args}), &client_ref, true),
            None if stage_images => {
                let placeholders: Vec<Value> = payload.images.iter().map(|_| json!({"id": PROMPT_FRAME_ID_PLACEHOLDER})).collect();
                prompt_frame_bytes(&json!({"text": payload.text, "stagedImages": placeholders}), &client_ref, false)
            }
            None => prompt_frame_bytes(&json!({"text": payload.text, "images": images_json(&payload.images)}), &client_ref, false),
        };
        if dispatch_bytes > MAX_PROMPT_FRAME_BYTES {
            return (Err(RpcError::adapter("invalid_input", format!("ACP prompt text is {} KiB, over the {} KiB transport limit. Shorten the prompt text.", dispatch_bytes.div_ceil(1024), MAX_PROMPT_FRAME_BYTES / 1024))), None);
        }
        if stage_images && payload.images.len() > MAX_STAGED_PROMPT_IMAGES {
            return (Err(RpcError::adapter("invalid_input", format!("ACP prompt carries {} images; at most {MAX_STAGED_PROMPT_IMAGES} fit when they exceed the inline transport limit.", payload.images.len()))), None);
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut st = session.lock();
            if st.active.is_some() {
                return (Err(RpcError::adapter("conflict", "ACP session already has an active prompt.")), None);
            }
            st.active = Some(super::session::Active {
                corr: None,
                deferred: Vec::new(),
                emitted: String::new(),
                progress: mapper::Progress::default(),
                cancel_requested: false,
                started: false,
                tx: Some(tx),
            });
        }
        // 큰 이미지는 보내기 전에 올려 둔다(원본 `AcpPromptImageStaging.stage`, 되울림보다 앞선다). 실패하면 올린 것을 모두 버린다.
        let mut staged: Vec<String> = Vec::new();
        if stage_images {
            for (data, mime) in &payload.images {
                match stage_image(&session, data, mime, &client_ref).await {
                    Ok(image_id) => staged.push(image_id),
                    Err(error) => {
                        discard_images(&session, &staged).await;
                        session.lock().active = None;
                        return (Err(error), Some(After::TurnEnd(id, false)));
                    }
                }
            }
        }
        // 사용자 메시지를 되울리고, 일하는 중임을 알린다(원본 `#submitPrompt`).
        for block in blocks.iter().filter(|b| match b["type"].as_str() {
            Some("text") => b["text"].as_str().is_some_and(|t| !t.is_empty()),
            Some("image") => true,
            _ => false,
        }) {
            session.update(json!({"sessionUpdate": "user_message_chunk", "content": block}));
        }
        session.lock().pending_working = 1;
        let submitted = match skill {
            Some((name, args)) => session.link.control("skill.invoke", json!({"name": name, "args": args, "clientRef": client_ref})).await,
            None => {
                let mut input = json!({"text": payload.text, "clientRef": client_ref});
                if stage_images {
                    input["stagedImages"] = json!(staged.iter().map(|image_id| json!({"id": image_id})).collect::<Vec<_>>());
                } else if !payload.images.is_empty() {
                    input["images"] = json!(images_json(&payload.images));
                }
                let sent = session.link.control("turn.prompt", input).await;
                // 확실히 거절된 제출이면 올린 것을 버린다(불확실하게 끝난 것은 호스트가 알아서 쓴다: `isUncertainAfterSend`).
                if sent.is_err() && !staged.is_empty() {
                    discard_images(&session, &staged).await;
                }
                sent
            }
        };
        match submitted {
            Ok(ack) => {
                let ids = (ack.get("commandId").and_then(Value::as_str), ack.get("turnId").and_then(Value::as_str));
                if let (Some(command), Some(turn)) = ids {
                    session.acknowledge(command.to_string(), turn.to_string());
                }
            }
            Err(e) => {
                {
                    let mut st = session.lock();
                    st.active = None;
                    st.pending_working = 0;
                }
                return (Err(host_error(e)), Some(After::TurnEnd(id, false)));
            }
        }
        match rx.await {
            Ok(Terminal::Stopped(reason)) => (Ok(json!({"stopReason": reason})), Some(After::TurnEnd(id, true))),
            Ok(Terminal::Failed(outcome)) => {
                let observed = outcome.get("__observed").and_then(Value::as_bool).unwrap_or(false);
                let (message, data) = failure_wire(&outcome, observed);
                let code = data["code"].as_str().unwrap_or("prompt_failed").to_string();
                let mut error = RpcError::adapter(&code, message);
                error.code = super::rpc::INTERNAL_ERROR;
                error.message = format!("Internal error: {}", data["details"].as_str().unwrap_or(""));
                error.data = Some(data);
                (Err(error), Some(After::TurnEnd(id, false)))
            }
            Ok(Terminal::Closed(reason)) => (Err(RpcError::adapter("connection_closed", reason)), None),
            Err(_) => (Err(RpcError::adapter("connection_closed", "ACP prompt was dropped.")), None),
        }
    }

    /// `/progress`: 호스트의 진행 질의를 글로 풀어 낸다(원본 `renderProgressSnapshot`).
    async fn progress(&self, session: &Arc<Session>) -> Result<Value, RpcError> {
        let snapshot = session.link.query("session.progress", json!({}), None).await.map_err(host_error)?;
        let Some(text) = super::progress_render::report_text(&snapshot) else {
            return Err(RpcError::adapter("unavailable", "SDK session.progress response omitted the progress snapshot."));
        };
        session.update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}));
        Ok(json!({"stopReason": "end_turn"}))
    }

    /// 불러온 세션의 이력을 `session/update`로 되살린다(원본 `#replayTranscriptPages`).
    async fn replay(&self, session: &Arc<Session>) -> Result<(), RpcError> {
        let mut cursor: Option<String> = None;
        let mut tools: HashMap<String, (String, Value)> = HashMap::new();
        let mut boundary_reported = false;
        for _ in 0..200 {
            let response = session.link.query_raw("transcript.list", json!({}), cursor.as_deref()).await.map_err(host_error)?;
            let result = response.get("result").filter(|r| r.is_object()).unwrap_or(&response);
            let page = result.get("page").cloned().unwrap_or(Value::Null);
            for item in page.get("items").and_then(Value::as_array).cloned().unwrap_or_default() {
                // 옛 기록에는 이미지 바이트가 없어, 재생이 그 한계를 한 번 알린다(원본 `gjcTranscriptImageReplay`).
                if !boundary_reported && item.get("body").is_some_and(Value::is_string) {
                    boundary_reported = true;
                    session.update(json!({"sessionUpdate": "session_info_update", "_meta": {"gjcTranscriptImageReplay": {"available": false, "reason": "historical_transcript_images_unavailable"}}}));
                }
                self.replay_item(session, &item, &mut tools);
            }
            cursor = page.get("continuationCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(())
    }

    fn replay_item(&self, session: &Arc<Session>, item: &Value, tools: &mut HashMap<String, (String, Value)>) {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        let message_id = item.get("id").and_then(Value::as_str);
        let with_id = |mut update: Value| {
            if let Some(id) = message_id {
                update["messageId"] = json!(id);
            }
            update
        };
        let blocks = item.get("content").and_then(Value::as_array).cloned();
        if role == "user" || role == "assistant" {
            let blocks = blocks.unwrap_or_else(|| item.get("body").and_then(Value::as_str).map(|b| vec![json!({"type": "text", "text": b})]).unwrap_or_default());
            let kind = if role == "user" { "user_message_chunk" } else { "agent_message_chunk" };
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                            session.update(with_id(json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})));
                        }
                    }
                    Some("thinking") if role == "assistant" => {
                        if let Some(text) = block["thinking"].as_str().filter(|t| !t.is_empty()) {
                            session.update(with_id(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}})));
                        }
                    }
                    Some("toolCall") if role == "assistant" => {
                        if let (Some(id), Some(name)) = (block["id"].as_str(), block["name"].as_str()) {
                            let args = block.get("arguments").cloned().unwrap_or_else(|| json!({}));
                            session.update(mapper::tool_call_start(id, name, &args, None, &session.cwd, "pending"));
                            tools.insert(id.to_string(), (name.to_string(), args));
                        }
                    }
                    _ => {}
                }
            }
            return;
        }
        if role == "toolResult"
            && let Some(call_id) = item.get("toolCallId").and_then(Value::as_str)
            && let Some((start_name, args)) = tools.remove(call_id)
        {
            let name = item.get("toolName").and_then(Value::as_str).filter(|n| !n.is_empty()).map(str::to_string).unwrap_or(start_name);
            let content: Vec<Value> = blocks.unwrap_or_default().into_iter().filter(|b| b["type"] == "text").collect();
            let event = json!({"type": "tool_execution_end", "toolCallId": call_id, "toolName": name, "result": {"content": content}, "isError": item.get("isError") == Some(&Value::Bool(true))});
            let lookup = |_: &str| Some(args.clone());
            let mut progress = mapper::Progress::default();
            let mut ctx = mapper::Ctx { cwd: &session.cwd, tool_args: &lookup, progress: &mut progress };
            for update in mapper::map_event(&event, &mut ctx) {
                session.update(update);
            }
        }
    }
}

/// 조회의 쪽을 끝까지 읽어 항목을 모은다(원본 `collectModelCatalogContinuation`).
async fn collect_items(link: &HostLink, query: &str) -> Result<Vec<Value>, RpcError> {
    let mut items = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..100 {
        let response = link.query_raw(query, json!({}), cursor.as_deref()).await.map_err(host_error)?;
        let response = link::unwrap_response(response).map_err(host_error)?;
        let page = response.get("page").cloned().unwrap_or(Value::Null);
        items.extend(page.get("items").and_then(Value::as_array).cloned().unwrap_or_default());
        match page.get("continuationCursor").and_then(Value::as_str) {
            Some(next) if page.get("complete") != Some(&Value::Bool(true)) => cursor = Some(next.to_string()),
            _ => return Ok(items),
        }
    }
    Err(RpcError::adapter("protocol_error", format!("{query} exceeded the page budget.")))
}

/// 원본 `SESSION_PAGE_SIZE`.
const SESSION_PAGE_SIZE: usize = 50;

/// `session/list` 응답: 쪽 뒤에도 남았으면 다음 커서를 싣는다.
fn list_page(page: Vec<Value>, offset: usize, total: usize) -> Value {
    let next = offset + page.len();
    let mut out = json!({"sessions": page});
    if next < total {
        out["nextCursor"] = json!(next.to_string());
    }
    out
}

/// 원본 `#cursor`: 없거나 빈 글이면 0, 아니면 `parseInt`가 읽은 0 이상의 안전한 정수(앞의 숫자만 읽는다). 아니면 오류.
fn list_cursor(cursor: Option<&Value>) -> Result<usize, RpcError> {
    let raw = match cursor {
        None | Some(Value::Null) => return Ok(0),
        Some(Value::String(s)) if s.is_empty() => return Ok(0),
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Ok(0),
    };
    let trimmed = raw.trim_start();
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    match digits.parse::<u64>() {
        Ok(value) if value <= 9_007_199_254_740_991 => Ok(value as usize),
        _ => Err(RpcError::plain(format!("Invalid ACP session cursor: {raw}"))),
    }
}

fn with_id(id: &str, mut state: Value) -> Value {
    let mut out = json!({"sessionId": id});
    if let (Some(target), Some(source)) = (out.as_object_mut(), state.as_object_mut()) {
        target.append(source);
    }
    out
}

/// 원본 `acpAvailableCommandsFromSkills`: `progress`와 켜진 스킬(`skill:<이름>`).
fn available_commands(skills: Option<&Value>) -> Value {
    let mut commands = vec![json!({"name": "progress", "description": "Show read-only project progress overview"})];
    if let Some(skills) = skills {
        for item in state::page_items(skills) {
            let Some(name) = item.get("name").and_then(Value::as_str).filter(|n| !n.is_empty()) else { continue };
            if commands.iter().any(|c| c["name"] == format!("skill:{name}")) {
                continue;
            }
            let description = item.get("description").and_then(Value::as_str).filter(|d| !d.is_empty()).map(str::to_string).unwrap_or_else(|| format!("Run the {name} skill"));
            commands.push(json!({"name": format!("skill:{name}"), "description": description, "input": {"hint": "[request]"}}));
        }
    }
    Value::Array(commands)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 파일_위임은_클라이언트가_알린_방법만_정의로_싣는다() {
        assert_eq!(fs_definitions(&json!({"fs": {"readTextFile": true, "writeTextFile": true}})), Some(json!([{"name": "fs.readTextFile"}, {"name": "fs.writeTextFile"}])));
        assert_eq!(fs_definitions(&json!({"fs": {"readTextFile": true, "writeTextFile": false}})), Some(json!([{"name": "fs.readTextFile"}])));
        assert_eq!(fs_definitions(&json!({"fs": {"writeTextFile": true}})), Some(json!([{"name": "fs.writeTextFile"}])));
        assert_eq!(fs_definitions(&json!({"fs": {"readTextFile": false}, "terminal": true})), None, "터미널은 위임하지 않는다");
        assert_eq!(fs_definitions(&Value::Null), None);
    }

    #[test]
    fn 목록_커서는_개수를_읽고_잘못된_값은_원본_문구로_거절한다() {
        assert_eq!(list_cursor(None).unwrap(), 0);
        assert_eq!(list_cursor(Some(&json!(""))).unwrap(), 0, "빈 글은 처음부터입니다");
        assert_eq!(list_cursor(Some(&json!("50"))).unwrap(), 50);
        assert_eq!(list_cursor(Some(&json!("12abc"))).unwrap(), 12, "parseInt처럼 앞의 숫자만 읽습니다");
        for bad in ["abc", "-1", "99999999999999999999"] {
            let e = list_cursor(Some(&json!(bad))).unwrap_err();
            assert!(format!("{e:?}").contains(&format!("Invalid ACP session cursor: {bad}")), "{bad}: {e:?}");
        }
    }

    #[test]
    fn 프롬프트_프레임_크기는_호스트가_받는_모양으로_잰다() {
        let plain = prompt_frame_bytes(&json!({"text": "가"}), "ref", false);
        let expected = format!(r#"{{"type":"control_request","operation":"turn.prompt","input":{{"text":"가","clientRef":"ref"}},"id":"{PROMPT_FRAME_ID_PLACEHOLDER}"}}"#);
        assert_eq!(plain, expected.len(), "글자가 아니라 바이트로 센다");
        let skill = prompt_frame_bytes(&json!({"name": "ralplan", "args": ""}), "ref", true);
        assert!(skill > plain - 20 && prompt_frame_bytes(&json!({"name": "ralplan", "args": ""}), "ref", false) + 17 == skill, "스킬은 operation 이름과 confirm:false가 더 붙는다");
    }

    #[test]
    fn 이미지_목록은_크기_한도를_넘는_프레임만_올림_대상이다() {
        let small = vec![("QUJD".to_string(), "image/png".to_string())];
        assert!(prompt_frame_bytes(&json!({"text": "t", "images": images_json(&small)}), "r", false) < MAX_PROMPT_FRAME_BYTES);
        let big = vec![("A".repeat(MAX_PROMPT_FRAME_BYTES), "image/png".to_string())];
        assert!(prompt_frame_bytes(&json!({"text": "t", "images": images_json(&big)}), "r", false) > MAX_PROMPT_FRAME_BYTES);
    }
}
