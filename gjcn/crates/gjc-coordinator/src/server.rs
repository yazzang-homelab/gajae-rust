//! 도구 처리와 JSON-RPC. 원본 `server.ts` `callTool`(8560-)·`handleJsonRpc`(11793-11836)·`coordinatorToolResult`(11847-11854).
//!
//! S1이 다루는 길만 구현하고, 나머지는 원본 공개 오류 모양(`unavailable`)으로 명시 거절한다. 거절 이유는 stderr에 한 줄로 남긴다.
//! 이 길들은 원본에서 WAL 복구·재조정을 거치며 상태를 쓰므로 흉내 내지 않는다.

use std::path::PathBuf;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gjc_sdk_state::js::js_json;
use serde_json::{Map, Value, json};

use crate::artifact::read_artifact;
use crate::broker_read::{BrokerAccess, broker_liveness, broker_session_id, list_sessions, public_broker_session};
use crate::contract::{MutationClass, PROTOCOL_VERSION, SERVER_NAME, TOOL_NAMES};
use crate::errors::{Failure, public_error};
use crate::policy::{Config, require_mutation};
use crate::reads::{ReadCtx, list_questions, read_coordination_status, read_turn, watch_events};
use crate::lifecycle;
use crate::projection::{Ctx, recover_namespace_projections};
use crate::reports;
use crate::send;
use crate::{populated, reap, register, stop};
use crate::turn_read;
use crate::session_read::{read_status_session, read_tail, unported_reason};
use crate::schema::tools_list;
use crate::state::{StatePaths, initialize_namespace, nonempty_reason, registered_session_ids, state_paths};
use crate::util::{js_to_string, valid_session_id};

/// 원본 `VERSION`(측정: initialize의 `serverInfo.version`).
pub const SERVER_VERSION: &str = "0.20.0";

/// S1이 거절하는 변경 도구와 게이트 등급·들어올 슬라이스. 12개(계획 §4 S1 ②).
pub const MUTATING_TOOLS: [(&str, MutationClass, &str); 12] = [
    ("gjc_coordinator_register_session", MutationClass::Sessions, "S2b"),
    ("gjc_coordinator_start_session", MutationClass::Sessions, "S3"),
    ("gjc_coordinator_retire_start_session", MutationClass::Sessions, "S3"),
    ("gjc_coordinator_activate_session", MutationClass::Sessions, "S3"),
    ("gjc_coordinator_stop_session", MutationClass::Sessions, "S3"),
    ("gjc_coordinator_send_prompt", MutationClass::Sessions, "S3"),
    ("gjc_coordinator_submit_question_answer", MutationClass::Questions, "S2b"),
    ("gjc_coordinator_report_status", MutationClass::Reports, "S2a"),
    ("gjc_coordinator_register_codex_handoff", MutationClass::Sessions, "S4"),
    ("gjc_coordinator_ack_codex_handoff", MutationClass::Sessions, "S4"),
    ("gjc_delegate_plan", MutationClass::Sessions, "S3"),
    ("gjc_delegate_execute", MutationClass::Sessions, "S3"),
];

/// 아직 거절하는 읽기 도구(S4).
pub const REFUSED_READ_TOOLS: [(&str, &str); 1] = [("gjc_coordinator_read_codex_handoff", "S4")];

/// 거절 진단을 받는 쪽. 서버는 stderr에 쓰고, 시험은 모아서 본다.
pub type Diagnostics = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Server {
    config: Config,
    paths: StatePaths,
    access: Arc<dyn BrokerAccess>,
    process_cwd: PathBuf,
    /// 설치 호스트 id를 만드는 설정 루트(`~/.gjc`). 상태 파일 잠금 소유자 기록에 쓰인다.
    config_root: PathBuf,
    host_id: Mutex<Option<String>>,
    diagnostics: Diagnostics,
    /// 원본 `questionStateReady`: 처음 결과를 기억한다(실패도 그대로 되풀이한다).
    initialized: Mutex<Option<Result<(), Failure>>>,
    /// 사이드카 서명 개인키(key_id → PKCS8 base64). 프로세스 메모리에만 있다(원본 `sidecarSigningKeys`).
    sidecar_keys: Mutex<HashMap<String, String>>,
}

fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// 원본 `safeExternalId("session", value)`.
fn safe_session_id(value: Option<&Value>) -> Result<&str, Failure> {
    match value {
        Some(Value::String(id)) if valid_session_id(id) => Ok(id),
        _ => Err(Failure::message("invalid_session_id")),
    }
}

impl Server {
    pub fn new(config: Config, access: Arc<dyn BrokerAccess>, process_cwd: PathBuf, config_root: PathBuf, diagnostics: Diagnostics) -> Server {
        let paths = state_paths(&config);
        Server { config, paths, access, process_cwd, config_root, host_id: Mutex::new(None), diagnostics, initialized: Mutex::new(None), sidecar_keys: Mutex::new(HashMap::new()) }
    }

    /// 원본 `loadInstallationHostId`(처음 한 번만 만들고 기억한다).
    fn host_id(&self) -> Result<String, Failure> {
        let mut slot = self.host_id.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = slot.as_ref() {
            return Ok(id.clone());
        }
        let id = gjc_sdk_state::host_identity::installation_host_id(&self.config_root).map_err(|_| Failure::message("coordinator_state_unreadable"))?;
        *slot = Some(id.clone());
        Ok(id)
    }

    fn read_ctx(&self) -> ReadCtx<'_> {
        ReadCtx { config: &self.config, paths: &self.paths, access: self.access.as_ref(), cwd: &self.process_cwd }
    }

    fn session_ctx<'a>(&'a self, host_id: &'a str) -> Ctx<'a> {
        Ctx { config: &self.config, paths: &self.paths, access: self.access.as_ref(), process_cwd: &self.process_cwd, host_id, keys: &self.sidecar_keys, diagnostics: &*self.diagnostics }
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    fn ensure_state_ready(&self) -> Result<(), Failure> {
        let mut slot = self.initialized.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert_with(|| initialize_namespace(&self.paths)).clone()
    }

    /// 원본의 공개 오류 모양으로 거절하고 진단 한 줄을 남긴다.
    fn refuse(&self, tool: &str, reason: &str, slice: &str) -> Value {
        (self.diagnostics)(&format!("gjcn: coordinator {tool}: {reason} is not ported yet ({slice})"));
        public_error(&Failure::message("not_ported"))
    }

    /// 원본 `callTool`. `name`은 `params.name ?? ""` 그대로, `args`는 `params.arguments ?? {}` 그대로다.
    pub fn call_tool(&self, name: &Value, args: &Value) -> Value {
        if let Err(failure) = self.ensure_state_ready() {
            return public_error(&failure);
        }
        let tool_label = js_to_string(name);
        if let Some(reason) = unported_reason(&self.paths) {
            return self.refuse(&tool_label, &format!("a non-empty canonical namespace ({reason})"), "S2");
        }
        let args = if args.is_object() { args } else { &Value::Null };
        let Some(name_text) = name.as_str() else { return json!({"ok": false, "reason": "unknown_tool", "tool": name}) };
        match self.dispatch(name_text, args) {
            Ok(payload) => payload,
            Err(failure) => public_error(&failure),
        }
    }

    fn dispatch(&self, name: &str, args: &Value) -> Result<Value, Failure> {
        match name {
            "gjc_coordinator_list_sessions" => {
                let registered = registered_session_ids(&self.paths);
                let sessions = list_sessions(self.access.as_ref(), &self.config, None, &self.process_cwd)?;
                let rows: Vec<Value> = sessions
                    .iter()
                    .map(|session| {
                        let mut row = public_broker_session(session);
                        row.insert("registered".into(), json!(broker_session_id(session).is_some_and(|id| registered.contains(id))));
                        Value::Object(row)
                    })
                    .collect();
                Ok(json!({"ok": true, "sessions": rows}))
            }
            "gjc_coordinator_read_status" => self.read_status(args),
            "gjc_coordinator_read_tail" => {
                let session_id = safe_session_id(args.get("session_id"))?;
                let host_id = self.host_id()?;
                read_tail(&self.session_ctx(&host_id), session_id, args.get("lines"))
            }
            "gjc_coordinator_list_artifacts" => {
                let roots: Vec<String> = self.config.allowed_roots.iter().map(|root| root.display().to_string()).collect();
                Ok(json!({"ok": true, "roots": roots}))
            }
            "gjc_coordinator_read_artifact" => Ok(read_artifact(&self.config, args.get("path"), &self.process_cwd)),
            "gjc_coordinator_watch_events" | "gjc_coordinator_list_questions" | "gjc_coordinator_read_coordination_status" if nonempty_reason(&self.paths).is_some() => {
                if unported_reason(&self.paths).is_some() {
                    return Ok(self.refuse(name, "reading a namespace that holds registered sessions", "S2b"));
                }
                let host_id = self.host_id()?;
                let ctx = self.session_ctx(&host_id);
                match name {
                    "gjc_coordinator_watch_events" => populated::watch_events(&ctx, args),
                    "gjc_coordinator_list_questions" => populated::list_questions(&ctx, args),
                    _ => populated::read_coordination_status(&ctx, args),
                }
            }
            "gjc_coordinator_read_turn" | "gjc_coordinator_await_turn" if nonempty_reason(&self.paths).is_some() => {
                let host_id = self.host_id()?;
                let ctx = self.session_ctx(&host_id);
                if name == "gjc_coordinator_read_turn" {
                    turn_read::read_turn_payload(&ctx, args.get("turn_id"), args.get("session_id"))
                } else {
                    turn_read::await_turn_payload(&ctx, args.get("turn_id"), args.get("session_id"), args.get("timeout_ms"), args.get("poll_interval_ms"))
                }
            }
            "gjc_coordinator_watch_events" => watch_events(&self.read_ctx(), args),
            "gjc_coordinator_list_questions" => list_questions(args),
            "gjc_coordinator_read_coordination_status" => read_coordination_status(&self.read_ctx(), args),
            "gjc_coordinator_read_turn" | "gjc_coordinator_await_turn" => match read_turn(&self.read_ctx(), args)? {
                Some(payload) => Ok(payload),
                None => Ok(self.refuse(name, "a turn projection", "S2b")),
            },
            _ => {
                if let Some((_, class, slice)) = MUTATING_TOOLS.iter().find(|(tool, _, _)| *tool == name) {
                    require_mutation(&self.config, *class, args)?;
                    if name == lifecycle::START_TOOL {
                        let host_id = self.host_id()?;
                        return lifecycle::start_session(&self.session_ctx(&host_id), args);
                    }
                    if name == register::TOOL {
                        let host_id = self.host_id()?;
                        return register::register_session(&self.session_ctx(&host_id), args);
                    }
                    if name == stop::TOOL {
                        let host_id = self.host_id()?;
                        return reap::stop_session(&self.session_ctx(&host_id), args);
                    }
                    if name == crate::answer::TOOL {
                        let host_id = self.host_id()?;
                        return crate::answer::submit_question_answer(&self.session_ctx(&host_id), args);
                    }
                    if name == send::TOOL {
                        let host_id = self.host_id()?;
                        return send::send_prompt(&self.session_ctx(&host_id), args);
                    }
                    if name == reports::TOOL {
                        let host_id = self.host_id()?;
                        let ctx = reports::Context { config: &self.config, projections: &self.paths.projections, cwd: &self.process_cwd, host_id: &host_id };
                        let session = self.session_ctx(&host_id);
                        return match reports::report_status(&ctx, Some(&session), args)? {
                            reports::Outcome::Done(payload) => Ok(payload),
                            reports::Outcome::Unported(reason) => Ok(self.refuse(name, reason, "S2b")),
                        };
                    }
                    return Ok(self.refuse(name, "a gate-passing mutation", slice));
                }
                if let Some((_, slice)) = REFUSED_READ_TOOLS.iter().find(|(tool, _)| *tool == name) {
                    return Ok(self.refuse(name, "this read tool", slice));
                }
                Ok(json!({"ok": false, "reason": "unknown_tool", "tool": name}))
            }
        }
    }

    fn read_status(&self, args: &Value) -> Result<Value, Failure> {
        let host_id = self.host_id()?;
        let ctx = self.session_ctx(&host_id);
        // 원본 `recoverCanonicalNamespaceProjections()`: 목록 모드에서도 먼저 돈다.
        recover_namespace_projections(&ctx, None)?;
        let session_arg = args.get("session_id");
        if js_truthy(session_arg) {
            let session_id = safe_session_id(session_arg)?;
            return read_status_session(&ctx, session_id);
        }
        let sessions = list_sessions(self.access.as_ref(), &self.config, None, &self.process_cwd)?;
        let public: Vec<Value> = sessions.iter().map(|s| Value::Object(public_broker_session(s))).collect();
        let statuses: Vec<Value> = sessions.iter().zip(&public).map(|(session, public)| json!({"session": public, "status": broker_liveness(Some(session))})).collect();
        Ok(json!({"ok": true, "sessions": public, "statuses": statuses}))
    }

    /// 원본 `handleJsonRpc`. `request`는 id가 있는 객체다(펌프가 걸러 준다).
    pub fn handle_json_rpc(&self, request: &Map<String, Value>) -> Value {
        let id = request.get("id").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null);
        let method = request.get("method");
        let result = |value: Value| json!({"jsonrpc": "2.0", "id": id, "result": value});
        match method.and_then(Value::as_str) {
            Some("initialize") => result(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {}, "prompts": {}, "resources": {}},
                "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION},
            })),
            Some("ping") => result(json!({})),
            Some("tools/list") => result(json!({"tools": tools_list()})),
            Some("prompts/list") => result(json!({"prompts": []})),
            Some("resources/list") => result(json!({"resources": []})),
            Some("tools/call") => {
                let params = request.get("params").filter(|v| !v.is_null());
                let params_object = params.and_then(Value::as_object);
                let name = params_object.and_then(|p| p.get("name")).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!(""));
                let args = params_object.and_then(|p| p.get("arguments")).filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!({}));
                result(tool_result(&self.call_tool(&name, &args)))
            }
            _ => {
                let shown = method.map_or_else(|| "undefined".to_string(), js_to_string);
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("unknown_method:{shown}")}})
            }
        }
    }
}

/// 서버를 컨트롤러의 부수 효과 공급자로 쓴다(원본 `createSessionReaper` 배선).
struct ServerReaper(Arc<Server>);

impl crate::reaper::ReaperDeps for ServerReaper {
    fn list_sessions(&self) -> Result<Vec<crate::reaper::Reapable>, Failure> {
        let server = &self.0;
        // 아직 세션 투영이 없으면 이름공간을 만들지 않고 돌아간다(원본은 빈 폴더를 읽고 끝난다).
        if !std::fs::read_dir(server.paths.projections.join("sessions")).is_ok_and(|mut read| read.next().is_some()) {
            return Ok(vec![]);
        }
        server.ensure_state_ready()?;
        let host_id = server.host_id()?;
        crate::reaper::list_reapable(&server.session_ctx(&host_id))
    }
    fn reap_session(&self, session_id: &str) -> Result<(), String> {
        let server = &self.0;
        server.ensure_state_ready().map_err(|e| format!("{e:?}"))?;
        let host_id = server.host_id().map_err(|e| format!("{e:?}"))?;
        crate::reaper::reap_for_reaper(&server.session_ctx(&host_id), session_id)
    }
    fn mark_session_dead(&self, session_id: &str) -> Result<(), String> {
        let server = &self.0;
        let host_id = server.host_id().map_err(|e| format!("{e:?}"))?;
        crate::reaper::mark_session_dead(&server.session_ctx(&host_id), session_id).map_err(|e| format!("{e:?}"))
    }
    fn now(&self) -> i64 {
        crate::wal::now_ms()
    }
    fn warn(&self, message: &str) {
        (self.0.diagnostics)(&format!("gjcn: coordinator: {message}"));
    }
}

/// 원본 `server.sessionReaper.start()`: 점검 주기마다 한 번씩 훑는 분리된 스레드를 띄운다(프로세스를 붙잡지 않는다).
pub fn start_reaper(server: Arc<Server>) {
    let reaper = crate::reaper::Reaper::new(server.config.session_idle_ttl_ms, server.config.session_sweep_interval_ms);
    let interval = reaper.sweep_interval();
    let deps = ServerReaper(server);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(interval);
            if let Err(error) = reaper.sweep_once(&deps) {
                crate::reaper::ReaperDeps::warn(&deps, &format!("session-reaper: sweep refused: {error:?}"));
            }
        }
    });
}

/// 원본 `coordinatorToolResult`: `ok:false`이면 `isError`. 관측 창이 끝난 응답(`wait_expired`)은 오류로 치지 않는다.
pub fn tool_result(payload: &Value) -> Value {
    let observation_expired = payload.get("wait_expired") == Some(&json!(true)) && payload.get("reason") == Some(&json!("timeout")) && !js_truthy(payload.get("error"));
    let failed = payload.get("ok") == Some(&json!(false)) && !observation_expired;
    json!({"content": [{"type": "text", "text": js_json(payload, None)}], "isError": failed})
}

/// 도구 이름이 계약에 있는지(시험용).
pub fn is_known_tool(name: &str) -> bool {
    TOOL_NAMES.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::MutationClass as Class;
    use crate::policy::Namespace;
    use gjc_sdk::broker::BrokerDiscovery;
    use std::collections::HashSet;

    struct NoBroker;
    impl BrokerAccess for NoBroker {
        fn discovery(&self) -> Result<BrokerDiscovery, Failure> {
            Err(Failure::coded("broker_unavailable", "SDK broker is unavailable."))
        }
    }

    struct Fixture {
        server: Server,
        diagnostics: Arc<Mutex<Vec<String>>>,
        state: tempfile::TempDir,
        root: tempfile::TempDir,
        _config_root: tempfile::TempDir,
    }

    fn fixture(classes: &[Class], with_root: bool) -> Fixture {
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let config_root = tempfile::tempdir().unwrap();
        let config = Config {
            allowed_roots: if with_root { vec![std::fs::canonicalize(root.path()).unwrap()] } else { vec![] },
            mutation_classes: classes.iter().copied().collect::<HashSet<_>>(),
            artifact_byte_cap: 65536,
            namespace: Namespace { profile: Some("p".into()), repo: Some("r".into()), identity: "ns1_test".into() },
            state_root: state.path().to_path_buf(),
            session_command: None,
            managed_worktree_roots: vec![], require_worktree: false, force_stop_enabled: false, session_idle_ttl_ms: 1_800_000, session_sweep_interval_ms: 300_000,
        };
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&diagnostics);
        let server = Server::new(config, Arc::new(NoBroker), PathBuf::from("/"), config_root.path().to_path_buf(), Arc::new(move |line| sink.lock().unwrap().push(line.to_string())));
        Fixture { server, diagnostics, state, root, _config_root: config_root }
    }

    const UNAVAILABLE: &str = r#"{"ok":false,"error":{"code":"unavailable","message":"Coordinator service is unavailable."}}"#;

    fn call(server: &Server, name: &str, args: Value) -> Value {
        server.call_tool(&json!(name), &args)
    }

    #[test]
    fn gate_passing_mutations_are_refused_with_one_diagnostic() {
        let all = [Class::Sessions, Class::Questions, Class::Reports];
        let f = fixture(&all, true);
        assert_eq!(MUTATING_TOOLS.len(), 12);
        for (tool, _, slice) in MUTATING_TOOLS.into_iter().filter(|(tool, _, _)| *tool != reports::TOOL && *tool != lifecycle::START_TOOL && *tool != send::TOOL && *tool != register::TOOL && *tool != stop::TOOL && *tool != crate::answer::TOOL) {
            let before = f.diagnostics.lock().unwrap().len();
            let payload = call(&f.server, tool, json!({"allow_mutation": true}));
            assert_eq!(payload.to_string(), UNAVAILABLE, "{tool}");
            let lines = f.diagnostics.lock().unwrap().clone();
            assert_eq!(lines.len(), before + 1, "{tool}");
            assert_eq!(lines.last().unwrap(), &format!("gjcn: coordinator {tool}: a gate-passing mutation is not ported yet ({slice})"));
        }
    }

    #[test]
    fn submit_question_answer_validates_before_any_mutation() {
        let f = fixture(&[Class::Questions], true);
        let submit = |args: Value| call(&f.server, crate::answer::TOOL, args).pointer("/error/code").cloned();
        assert_eq!(submit(json!({"allow_mutation": true})), Some(json!("invalid_request")));
        assert_eq!(submit(json!({"allow_mutation": true, "idempotency_key": "k"})), Some(json!("invalid_session_id")));
        assert_eq!(submit(json!({"allow_mutation": true, "idempotency_key": "k", "session_id": "s1", "turn_id": "x"})), Some(json!("invalid_turn_id")));
        assert!(f.diagnostics.lock().unwrap().is_empty());
    }

    #[test]
    fn send_prompt_validates_before_any_mutation() {
        let f = fixture(&[Class::Sessions], true);
        let send = |args: Value| call(&f.server, send::TOOL, args);
        assert_eq!(send(json!({"allow_mutation": true, "prompt": " "})), json!({"ok": false, "error": {"code": "invalid_input", "message": "Prompt must not be empty."}}));
    }

    #[test]
    fn start_session_validates_before_any_mutation() {
        let f = fixture(&[Class::Sessions], true);
        let start = |args: Value| call(&f.server, lifecycle::START_TOOL, args);
        assert_eq!(start(json!({"allow_mutation": true, "prompt": " "})), json!({"ok": false, "error": {"code": "invalid_input", "message": "Prompt must not be empty."}}));
        assert_eq!(start(json!({"allow_mutation": true})).pointer("/error/code"), Some(&json!("invalid_request")));
        assert_eq!(start(json!({"allow_mutation": true, "idempotency_key": "k"})).pointer("/error/code"), Some(&json!("unavailable")), "cwd 없음(coordinator_workdir_required는 공개 코드가 아니다)");
        assert!(f.diagnostics.lock().unwrap().is_empty());
    }

    #[test]
    fn mutation_gate_rejections_precede_the_refusal() {
        let f = fixture(&[Class::Sessions], true);
        for (tool, class, _) in MUTATING_TOOLS {
            let payload = call(&f.server, tool, json!({}));
            if class == Class::Sessions {
                assert_eq!(payload, json!({"ok": false, "reason": "coordinator_mutation_call_not_allowed:sessions"}), "{tool}");
                assert_eq!(call(&f.server, tool, json!({"allow_mutation": "true"})), payload, "{tool}: 정확히 true만 통과");
            } else {
                assert_eq!(payload.to_string(), UNAVAILABLE, "{tool}: 꺼진 등급은 unavailable");
            }
        }
        assert!(f.diagnostics.lock().unwrap().is_empty(), "게이트 거절은 진단을 내지 않는다");
    }

    #[test]
    fn s2_and_later_read_tools_are_refused() {
        let f = fixture(&[], true);
        for (tool, slice) in REFUSED_READ_TOOLS {
            assert_eq!(call(&f.server, tool, json!({})).to_string(), UNAVAILABLE, "{tool}");
            assert_eq!(f.diagnostics.lock().unwrap().last().unwrap(), &format!("gjcn: coordinator {tool}: this read tool is not ported yet ({slice})"));
        }
        assert_eq!(f.diagnostics.lock().unwrap().len(), 1);
    }

    #[test]
    fn nonempty_namespace_refuses_every_call_including_unknown_tools() {
        let f = fixture(&[], true);
        let paths = state_paths(f.server.config());
        initialize_namespace(&paths).unwrap();
        std::fs::create_dir(paths.sessions.join("abc")).unwrap();
        for tool in ["gjc_coordinator_list_artifacts", "gjc_coordinator_read_status", "no_such_tool"] {
            assert_eq!(call(&f.server, tool, json!({})).to_string(), UNAVAILABLE, "{tool}");
            assert_eq!(f.diagnostics.lock().unwrap().last().unwrap(), &format!("gjcn: coordinator {tool}: a non-empty canonical namespace (canonical session state) is not ported yet (S2)"));
        }
    }

    #[test]
    fn empty_namespace_read_tools_follow_the_original_shapes() {
        let f = fixture(&[], true);
        let root = std::fs::canonicalize(f.root.path()).unwrap();
        assert_eq!(call(&f.server, "gjc_coordinator_list_artifacts", json!({})), json!({"ok": true, "roots": [root.display().to_string()]}));
        assert_eq!(call(&f.server, "nope", json!({})), json!({"ok": false, "reason": "unknown_tool", "tool": "nope"}));
        assert_eq!(f.server.call_tool(&json!(5), &json!({})), json!({"ok": false, "reason": "unknown_tool", "tool": 5}));
        let invalid = json!({"ok": false, "error": {"code": "invalid_session_id", "message": "Coordinator session id is invalid."}});
        for bad in [json!("../x"), json!(5), json!(true), json!("a b")] {
            assert_eq!(call(&f.server, "gjc_coordinator_read_status", json!({"session_id": bad})), invalid);
        }
        assert_eq!(call(&f.server, "gjc_coordinator_read_tail", json!({})), invalid);
        let missing = json!({"ok": false, "error": {"code": "not_found", "message": "Coordinator session not found: abc"}});
        assert_eq!(call(&f.server, "gjc_coordinator_read_status", json!({"session_id": "abc"})), missing);
        assert_eq!(call(&f.server, "gjc_coordinator_read_tail", json!({"session_id": "abc"})), missing);
        // 목록 모드는 브로커가 없으면 공개 오류다. 루트가 비면 브로커에 묻지 않고 빈 목록이다.
        let unavailable = json!({"ok": false, "error": {"code": "broker_unavailable", "message": "SDK broker is unavailable."}});
        assert_eq!(call(&f.server, "gjc_coordinator_list_sessions", json!({})), unavailable);
        assert_eq!(call(&f.server, "gjc_coordinator_read_status", json!({})), unavailable);
        let none = fixture(&[], false);
        assert_eq!(call(&none.server, "gjc_coordinator_list_sessions", json!({})), json!({"ok": true, "sessions": []}));
        assert_eq!(call(&none.server, "gjc_coordinator_read_status", json!({"session_id": ""})), json!({"ok": true, "sessions": [], "statuses": []}));
        assert!(f.diagnostics.lock().unwrap().is_empty());
        assert!(f.state.path().join("v1/ns1_test/namespace-registry.v1.json").exists());
    }

    #[test]
    fn json_rpc_envelopes() {
        let f = fixture(&[], false);
        let rpc = |value: Value| f.server.handle_json_rpc(value.as_object().unwrap());
        assert_eq!(rpc(json!({"id": 1})), json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "unknown_method:undefined"}}));
        assert_eq!(rpc(json!({"id": "a", "method": "notifications/initialized"}))["error"]["message"], "unknown_method:notifications/initialized");
        assert_eq!(rpc(json!({"id": 1, "method": 5}))["error"]["message"], "unknown_method:5");
        assert_eq!(rpc(json!({"id": 2, "method": "ping"})), json!({"jsonrpc": "2.0", "id": 2, "result": {}}));
        assert_eq!(rpc(json!({"id": 2, "method": "prompts/list"}))["result"], json!({"prompts": []}));
        assert_eq!(rpc(json!({"id": 2, "method": "resources/list"}))["result"], json!({"resources": []}));
        let init = rpc(json!({"id": 3, "method": "initialize"}));
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init["result"]["serverInfo"], json!({"name": "gjc-coordinator-mcp", "version": "0.20.0"}));
        assert_eq!(rpc(json!({"id": 4, "method": "tools/list"}))["result"]["tools"].as_array().unwrap().len(), 23);
        let call = rpc(json!({"id": 5, "method": "tools/call", "params": {"name": "gjc_coordinator_list_artifacts"}}));
        assert_eq!(call["result"], json!({"content": [{"type": "text", "text": r#"{"ok":true,"roots":[]}"#}], "isError": false}));
        let unknown = rpc(json!({"id": 6, "method": "tools/call"}));
        assert_eq!(unknown["result"]["isError"], true);
        assert_eq!(unknown["result"]["content"][0]["text"], r#"{"ok":false,"reason":"unknown_tool","tool":""}"#);
        let null_args = rpc(json!({"id": 7, "method": "tools/call", "params": {"name": "gjc_coordinator_list_artifacts", "arguments": null}}));
        assert_eq!(null_args["result"]["isError"], false);
    }
}
