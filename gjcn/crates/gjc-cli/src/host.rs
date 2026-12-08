//! 세션 호스트 모드(`--mode host`): 터미널 화면 없이 세션 하나를 들고 SDK 클라이언트의 명령을 받는다.
//!
//! 원본에서는 세션 호스트가 TUI 프로세스 안에 있다(`sdk/host/host.ts`, `websocket-transport.ts`, `session-runtime.ts`).
//! 이 모드는 그 와이어를 TUI 없이 낸다. 디스코드·텔레그램·앱 브리지가 원본 세션에 붙을 때와 같은 방법으로 붙는다.
//!
//! 하는 일
//! - endpoint 파일 `<cwd>/.gjc/state/sdk/<세션>.json`(폴더 0700, 파일 0600, 임시 파일 뒤 rename)과 루프백 WebSocket.
//!   `?token=`이 다르면 401로 거절한다.
//! - 인사 `hello`(protocolVersion 3), 능력 협상(`hello`·`event_replay`의 `capabilities`).
//! - 이벤트 링(256개)과 `event_replay`(끊긴 구간·세대 바뀜 알림 포함).
//! - 제어 `turn.prompt`, `turn.abort`, `turn.steer`, `turn.follow_up`, `model.set`, `thinking.set`, `session.rename`.
//!   조회 `turn.result`(별칭 `turn.prompt_status`), `session.last_assistant`, `session.metadata`, `usage.get`, `session.stats`,
//!   `todo.list`(늘 빔). 조회의 `revision`은 자원 내용이 바뀔 때만 오른다.
//! - 이미지 업로드 `turn.image.begin|append|finish|discard`(연결별 소유, 리스 120초, 조각 96 KiB, 한 장 20 MiB, sha256·구조·
//!   애니메이션·디코드 검사; 구현은 `host_image.rs`)와 `turn.prompt`의 `images`·`stagedImages`. 연결이 닫히면 그 연결의 업로드를 버린다.
//! - `turn.steer`: 기록을 남기지 않는다. 도는 중이면 steering 줄에 서되 실행에 붙지 않고, 쉴 때는 상관 id 없는 실행을 연다.
//!   `clientRef`를 주면 결과에 `status`·`acceptedAt`이 붙고 같은 `clientRef`는 앞 결과를 돌려준다.
//! - `turn.follow_up`: 응답이 늘 먼저다. 도는 중이면 follow-up 줄에 서고, 루프가 꺼내 가면 그 실행의 주인이 된다(앞 주인은
//!   그때까지의 답으로 끝나되 `agent_end`는 실행 끝에 먼저 나간다). steer·follow-up이 연 실행에는 휘발 컨텍스트를 싣지 않는다.
//! - `model.set`·`thinking.set`·`session.rename`은 바로 답하고, 실행기와 세션 파일에는 쉴 때 곧장, 도는 중이면 그 실행이
//!   끝난 뒤 반영한다(엔트리 `model_change`+`configured_model_chain`, `thinking_level_change{operatorIntent}`, `header_patch`).
//! - 턴 내용 프레임(`message_update`·`message_end`·`tool_execution_*`): 프롬프트를 낸 연결에는 `commandId`·`turnId`를 붙여,
//!   `turn_stream` 능력을 협상한 다른 연결에는 붙이지 않고 보낸다. 링에 넣지 않으므로 재생되지 않는다(원본과 같음).
//! - 턴이 도는 중에 온 `turn.prompt`는 곧장 받아들였다고 답하고 그 실행의 steering 줄에 넣는다. 루프가 꺼내 가면
//!   그때부터 그 프롬프트에도 내용 프레임을 보내고, 실행이 끝날 때 같이 끝낸다. 꺼내 가지 못한 것은 멈춘 실행이면 같이
//!   끝내고, 아니면 제 실행으로 옮긴다(원본 `attachedInvocations`·`onQueuedPromoted`).
//! - 세션 엔트리: 시작 때 `--model`의 `configured_model_chain` 둘(`runtime.rs`), 프롬프트마다 사용자 메시지 앞의
//!   `custom:workflow-intent-diff`(`workflow_intent.rs`; `turn.prompt`가 연 실행만, steer·follow-up·steering 줄에서 꺼내 간
//!   `turn.prompt`는 적지 않음 — 원본 실측).
//! - 조회 `runtime.jobs.list`(별칭 Q25; 작업 장부의 `{running, recent, delivery}` 한 항목), `diff.list_files`(별칭 Q06; 세션 cwd에서
//!   `git diff --no-ext-diff`), `ask.requests.list`(별칭 Q34; 대기 중인 `ask` 질문). 제어 `ask.answer`와 `session.cwd.move`(세션 파일·아티팩트 폴더를 새 cwd의 세션 폴더로 옮기고 헤더 `cwd`를 고치며, 도구의
//!   cwd를 바꾼다. 응답은 `{moved,cwd}`; 없는 경로는 `internal`).
//! - 도구 허락(`permission.rs`): 제어 `permission_mode.set`·`permission.channel.set`·`permission.respond`와 조회
//!   `permission.requests.list`(별칭 Q33; 판 번호 없이 `{id, ok, result}`). 허락을 묻는 도구(bash·edit의 지우기·옮기기 등)는 모드와
//!   채널에 따라 멈춰 기다리거나 거절 문구로 끝난다. 상태는 도는 도구와 `Arc<Mutex>`로 같이 쓰므로 `RuntimeOp`를 거치지 않고
//!   호스트 스레드에서 바로 처리한다. 요청이 떴다는 이벤트는 없다(원본과 같음). 연결이 닫혀도 채널·대기 요청은 그대로다.
//! - 목표 모드(`goal.rs`): 제어 `mode.goal.operate`(create·get·pause·resume·complete·drop; get·drop·pause가 돌려줄 목표가 없거나 모르는
//!   op이면 `result` 칸 없이 ok, 오류는 모두 `invalid_input`에 원본 문구). `goal` 도구와 상태를 같이 쓰므로 호스트 스레드에서 바로
//!   처리한다. 쉴 때 일어난 전이의 `mode_change` 엔트리는 실행 루프가 적는다. 시작 때 이어받은 세션의 마지막 `mode_change`에서 목표를
//!   되살린다. 실행이 끝났을 때 목표가 활성이면 원본 알림(`<system-reminder>You stopped while a goal is still active…`)을 이력에만 붙이고
//!   프롬프트 없이 실행을 다시 돈다(기록 없는 실행: 상관 id 없는 `agent_start`·`agent_end`; 도구 없이 글만 답해도 계속 이어 붙이는 것은
//!   원본 실측과 같다). 완료한 목표는 실행이 끝난 뒤 `mode_change none`+`custom:goal-completed`로 정리하고(TUI 컨트롤러의 `exit`),
//!   그 전의 `get`은 `{enabled:false, mode:"exiting", reason:"completed"}`다. 목표가 바뀐 첫 `turn.prompt`는 `goal-mode-context`
//!   `custom_message`를 사용자 메시지 앞에 싣는다.
//! - 계획 모드(`plan.rs`): 제어 `mode.plan.set`(on이 불리언이 아니면 `invalid_input`, 목표 모드가 켜졌거나 멈춘 채면 `internal` "Control
//!   operation failed.", 켜기 응답은 `{enabled,planFilePath,workflow,reentry}`, 끄기 응답은 `result` 칸 없음). 켜면 실행 중에는 컨텍스트를 steer로
//!   보내고, 끄면 도는 실행을 끊는다. `plan-mode-context`·`plan-mode-reference` `custom_message`와 `mode_change`(plan/none/plan_paused)
//!   엔트리는 실행 루프가 적고, 시작 때 세션과 `plan.enabled` 설정에서 되살린다. `local://`는 세션별 `<임시폴더>/gjc-local/<id>`로 풀리고
//!   계획 모드의 write·edit는 계획 파일 밖을 거절한다. `resolve` 도구는 계획 승인을 청하며 실행을 끊고, 계획 모드에서 도구 없이 끝난
//!   실행은 알림을 붙여 한 번 더 돈다(`#enforcePlanModeToolDecision`; 계획 모델 역할은 미구현).
//! - 질문(`ask.rs`): 숨은 `ask` 도구(`search_tool_bm25`가 켠다)가 질문을 올리면 조회 `ask.requests.list`가 요청(`question`·`options`·
//!   `interaction`·`controls`·`answerSchema` 등, 요청이 바뀔 때마다 새 `id`)을 내고 제어 `ask.answer`가 `{kind:"value",value}`·
//!   `{kind:"control",controlId}`로 답한다(없는 id `stale_request`, 모양이 틀리면 `invalid_input`, 성공은 `{id,sessionId,settlement}`).
//!   여러 개 고르기 토글·"Other (type your own)"→입력창·여러 질문 차례 넘기기를 원본처럼 정산한다. 도는 실행을 끊거나(`turn.abort`·
//!   `turn.abort_and_prompt`) 도구가 취소되면 대기 요청이 내려가고, 연결이 끊겨도 대기 요청은 그대로다. 질문이 떴다는 이벤트는 따로 없다
//!   (원본은 `tool_execution_start`뿐; 실측). 계획 모드에서 도구 없이 끝난 실행의 빈 실행은 `ask`를 도구 목록 끝에 붙이고
//!   `tool_choice: "required"`를 건다(openai 계열; anthropic 프로바이더는 아직 싣지 않는다).
//! - 흐름 제어(`host_flow.rs`): `turn.abort_and_prompt`(소유 연결은 도는 실행을 끊고 새 프롬프트를 열며, 그 밖은 `abort-and-prompt:` clientRef의
//!   steer로 물러선다), `turn.steer_status`, 조회 `queue.messages.list`, 제어 `queue.message.update|remove|move`·`queue.steering_mode.set`·
//!   `queue.follow_up_mode.set`·`queue.tool_interrupt_policy.set`, `compaction.run`·`compaction.auto.set`·`context.clear`(`confirm:true` 필수),
//!   `retry.now|abort|auto.set`, 조회 `context.get`. 이력 끝이 assistant가 아닌 세션(한 번도 안 돈 세션)의 steer·follow-up은 follow 줄에서
//!   다음 프롬프트까지 기다린다. 큐에서 뺀 기록 있는 항목은 `agent_failed{cancelled}`·`agent_end`로 끝낸다.
//! - HTML 내보내기: 제어 `session.export_html`은 실행기가 쉴 때 메모리의 세션을 `export_html.rs`로 쓴다(프로세스 현재 폴더, 0600).
//! - 대조: `parity/host_probe.py`(기본, `--queue`, `--controls`, `--images`, `--bridge`, `--permission`, `--goal`, `--plan`, `--skill`, `--ask`, `--flow`)를 원본
//!   출력(`parity/out/host/*-orig.txt`)과 견준다. 모든 대본 끝의 "모델 요청 도구" 구획은 원본 호스트에만 있는 도구 4종
//!   (search_tool_bm25·skill_discovery·skill·move_session) 때문에 다르다. 그 밖의 차이는 원본끼리도 갈리는 차례·revision이다.
//!
//! 미구현(원본에 있음)
//! - 자동 재시도 상태기계가 없어 `retry.now`는 늘 `retry_not_pending`이다. 압축·모드 설정은 메모리에만 두고 설정 파일에 쓰지 않는다.
//! - 뒤에서 도는 작업(`gjc-core/src/jobs.rs`의 작업 장부, 원본 `async/job-manager.ts`): bash 명령마다 `bg_<순번>` 작업을 올려 `runtime.jobs.list`가 읽는다.
//!   도는 명령에 사용자 steer가 서면(시작한 지 2초 뒤, `tools/steer-fold.ts`) 명령을 뒤로 넘기고(`bash_folded`) 도구는 "뒤에서 시작했다"는 결과를 낸다.
//!   명령이 끝나면 호스트가 쉴 때 알림 글(`<system-notice>`)로 모델을 한 번 더 부른다(`agent_start`·`agent_end` 없이 `turn_start`·`turn_end`만, 실측
//!   `appclone/bench/host-notice-ring-original.txt`). `bash.background`는 같은 접힘을 `sdk_control` 까닭으로 유예 없이 한다.
//!   다른 점: 원본은 알림에 `job` 도구로 읽으라고 안내하지만 여기는 그 도구가 없어 명령 출력을 알림 글에 싣는다. 도는 실행 중에 끝난 작업은 그 실행이
//!   끝날 때까지 쌓아 둔다. 접힘은 bash만 한다(하위 에이전트·모니터 작업 없음).
//! - 곁질문 `btw.ask`(`host_btw.rs`): 본 대화의 보이는 글 + 앞선 곁대화 + 질문을 도구 없이 모델에 보낸다. 접두사 재사용 최적화는 없다.
//! - `turn.abort`는 요청 연결이 도는 실행의 주인일 때만 끊는다(원본 `session-runtime.ts` 4905). 호스트가 이어 붙인 실행(목표 이어가기·알림·다시 돌기)과
//!   다른 연결의 실행은 `{aborted:false, turn:"no_active_turn"}`이다. `retry.last`는 실패한 응답을 빼고 다시 돈다(`Runtime::retry_last`).
//! - 사용자 bash `bash.execute`·`bash.abort`(`host_bash.rs`, 실행·기록은 `user_bash.rs`): 늘 컨텍스트에서 뺀 `bashExecution` 엔트리를 남긴다
//!   (도는 실행이 있으면 그 실행이 끝난 뒤). 대조: `host_probe.py --bashop`(`out/host/bashop-orig.txt`).
//! - 모델·도구·기록 조회와 제어는 `host_meta.rs` 머리 주석(구현한 연산과 원본 근거, 미구현 목록)을 본다. 거기서도 못 하는 제어
//!   (`skill.invoke`·`auth.login`·`host_tools.register`·
//!   `host_uri.register`·`workflow.gate_answer`·`workflow.plan_approve`)와 조회는 원본이 설치하지 않은 연산에 쓰는
//!   `operation_not_session_owned`로 답한다.
//! - 도는 실행에 줄 세웠다가 꺼내 가지 못해 제 실행을 여는 `turn.prompt`의 `custom:workflow-intent-diff`: 여기서는 그 실행을 열 때
//!   적는다. 원본 소스는 줄 세울 때 적는 길이 있으나(`agent-session.ts` `#queueSteer` 뒤) 꺼내 간 경우 실측에서는 적지 않았고,
//!   승격되는 경우는 재지 않았다.
//! - `tool_activity`·`reasoning_summary`·`awaiting_input` 프레임, 질문의 딥 인터뷰·워크플로 게이트 흐름(`ask.rs` 머리 참고), 권한·질문·터미널 역방향 임대의 실제 연결(임대 프레임과 `fs`는 `host_reverse.rs`),
//!   `session_activate`, 브로커 등록, `idempotencyKey` 캐시, 프롬프트 기한.
//! - 턴 결과의 디스크 보존: 결과 기록은 이 프로세스가 사는 동안만 있다.
//! - 압축 같은 실행 밖 이벤트의 전달.
//!
//! 원본과 다른 점
//! - 목표 이어가기의 프레임 순서: 원본은 이어가기 실행의 내용 프레임을 내지 않는다(여기도 같다). 앞 실행의 `agent_end`는 쥐고 있다가
//!   이어가기의 `agent_start`·첫 `turn_start` 뒤에 낸다(턴 결과의 종료 기록·seq·revision도 그때). 이어가기가 열리지 않거나 첫 턴 전에
//!   끝나면, 줄에 선 프롬프트가 먼저 가면 그 전에 바로 낸다. 압축 뒤 자동 계속 등 다른 이어가기의 같은 미루기는 옮기지 않았다.
//!   시간 초과 가드·사용량 집계 시점 등 나머지 차이는 `goal.rs` 머리 주석.
//! - 이미지 저장소는 만료 타이머 없이 건드릴 때 청소하고, 교환한 이미지의 예산은 메시지를 만들 때 곧 돌려준다. 나머지는
//!   `host_image.rs` 머리 주석. (`finish`가 크기를 줄이지 않는 것은 원본과 같다: 호스트는 `autoResize` 없이 부른다.)
//! - 도구 허락: 설정(`config.yml`)에 기본 모드 키가 원본에 없어(실측·소스 모두 `allow` 고정) 읽지 않는다. `apply_patch` 봉투의
//!   지우기·옮기기 판정은 네이티브 파서 대신 머리줄만 본다. 서브에이전트 승계는 서브에이전트가 없어 없다. 나머지는 `permission.rs`.
//! - 원본에 없는 실행 모드다. 원본은 TUI가 뜰 때만 호스트가 된다.
//! - 실행 중의 `model.set`·`thinking.set`·`session.rename`은 그 실행이 끝난 뒤 반영된다(원본은 바로 반영한다). 그래서 세션
//!   파일에서 이 엔트리가 그 실행의 메시지 뒤에 적힌다. `thinking.set`의 모르는 단계는 원본처럼 적기만 하고 요청은 바꾸지 않는다.
//! - `diff.list_files`: 원본의 쪽 나눔(256 KiB)과 커서가 없다. 한 쪽에 다 싣고 늘 `complete:true`이며, 어떤 `cursor`든 `invalid_cursor`로
//!   거절한다(커서를 내준 적이 없다). 1 MiB를 넘는 출력은 원본처럼 `diff_too_large`(원본은 문자 수, 여기서는 바이트 수로 잰다).
//! - `session.cwd.move`: 원본은 도구가 읽고 있는 cwd가 풀릴 때까지 기다렸다가 옮기고 옮긴 뒤에 답한다. 여기서는 경로 검사 뒤 바로
//!   답하고, 실행기에는 쉴 때 곧장, 도는 중이면 그 실행이 끝난 뒤 반영한다(거절하지 않는 점은 원본과 같다). 시스템 프롬프트는
//!   시작 때 만든 그대로다. endpoint 파일은 옮기지 않는다(원본도 시작 때 정한 경로를 그대로 쓴다). `session.metadata`의 `cwd`와
//!   `diff.list_files`의 cwd는 시작 때의 폴더 그대로다(원본의 `ctx.cwd`가 시작 때 값이다). 터미널 breadcrumb·코디네이터 상태
//!   옮기기는 없다.
//! - 이벤트 세대는 시작 시각(ms)이다. 원본은 세션별로 디스크에 적어 둔 바닥값보다 크게 잡는다.
//! - JSON이 아닌 프레임, 객체가 아닌 프레임은 버린다. 원본이 이때 보내는 오류 프레임은 재지 않았다.
//! - `promptPrefix.hash`는 원본과 값이 다르다(원본은 JS 객체를 `JSON.stringify`한 바이트에 건다). 모양과 나머지 칸은 같다.
//! - `agent_end`가 실패일 때 이벤트의 `phase`는 그 실행의 응답에 내용이나 토큰이 있었는지로 정한다(`promptFailurePhase`의
//!   `hasActivity`). 활동이 없는 실패는 실측과 같고("submission"), 활동이 있은 뒤의 실패는 재지 않았다.

use crate::{
    args::Args,
    goal::{GoalHandle, Status as GoalStatus},
    plan::PlanHandle,
    host_image::{self, ImageStore},
    permission::{GuardedTool, Permissions},
    print::{JsonSink, user_message},
    runtime::{Port, Runtime, Selection},
};
use base64::Engine;
use futures::{FutureExt, SinkExt, StreamExt};
use gjc_core::{AgentEvent, AssistantContent, AssistantMessage, Cancel, ImageContent, Message, StopReason, UserContent, UserContentBlock, UserMessage, now_ms};
use gjc_session::{Paths, Settings};
use serde_json::{Map, Value, json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[path = "host_flow.rs"]
mod flow;
use flow::Flow;
pub(crate) use flow::SteerBox;
#[path = "host_abort.rs"]
mod abort;
#[path = "host_bash.rs"]
mod bash;
#[path = "host_btw.rs"]
pub(crate) mod btw;
#[path = "host_config.rs"]
pub(crate) mod config;
#[path = "host_meta.rs"]
pub(crate) mod meta;
#[path = "host_reverse.rs"]
mod reverse;
#[path = "host_snapshots.rs"]
mod snapshots;
#[path = "host_index.rs"]
mod hostindex;
#[path = "host_lifecycle.rs"]
pub(crate) mod host_lifecycle;
#[path = "host_core.rs"]
pub(crate) mod hostcore;
use hostcore::{HostCore, Idle};
#[path = "host_controls.rs"]
mod controls;
#[allow(unused_imports)]
pub(crate) use controls::sdk_endpoint_attached_clients;

/// 원본 조회 이름 표에 있는 이름인가(ACP 어댑터의 `unknown_operation` 검사).
pub(crate) fn is_sdk_query(name: &str) -> bool {
    meta::is_sdk_query(name)
}
use meta::Meta;
use tokio_tungstenite::tungstenite::{
    Message as WsMessage,
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
};

/// 링에 남기는 이벤트 수(원본 `SessionEventStream`의 `ringSize` 기본값).
const RING_SIZE: usize = 256;
/// 끊긴 구간을 알릴 때 다시 하라고 권하는 조회(원본 `resyncQueryIds` 기본값).
const RESYNC_QUERIES: [&str; 3] = ["Q01", "Q02", "Q03"];
/// 인사에 싣는 능력(원본 `websocket-transport.ts`의 순서, `#8250` `client_ping_pong` 포함).
const HOST_CAPABILITIES: [&str; 5] = [
    "awaiting_input_v1",
    "tool_activity_v2",
    "turn_stream",
    "session_host_observer_v1",
    "client_ping_pong",
];
const TURN_STREAM: &str = "turn_stream";
/// 턴 내용으로 흘려보내는 이벤트(원본 `STREAMED_TURN_EVENT_TYPES`).
const STREAMED: [&str; 5] = ["message_update", "message_end", "tool_execution_start", "tool_execution_update", "tool_execution_end"];
/// 턴 결과에 싣는 글의 상한(원본 `TURN_RESULT_CONTENT_MAX_BYTES`).
const RESULT_CONTENT_MAX: usize = 16_384;
/// `clientRef`의 길이 상한(원본 `PROMPT_CLIENT_REF_MAX_LENGTH`). 원본이 UTF-16 단위로 세므로 그렇게 센다.
const CLIENT_REF_MAX: usize = 128;
const SUBMISSION_FAILED: &str = "Prompt submission failed.";
/// `turn.abort_and_prompt`가 steer로 물러설 때 쓰는 `clientRef` 머리(원본 `ABORT_AND_PROMPT_STEER_CLIENT_REF_PREFIX`). 호출자는 쓸 수 없다.
const ABORT_AND_PROMPT_PREFIX: &str = "abort-and-prompt:";

/// 원본 레지스트리(`gjc_sdk::protocol::OPERATIONS`)의 제어 연산인가(C01..C92).
fn is_known_control(operation: &str) -> bool {
    gjc_sdk::protocol::find_operation(gjc_sdk::protocol::OperationKind::Control, operation).is_some()
}

/// 연결 작업이 호스트에 알리는 것.
enum Incoming {
    Open { conn: String, tx: UnboundedSender<String> },
    Text { conn: String, text: String },
    Closed { conn: String },
    /// 끝난 사용자 명령(`bash.execute`; `host_bash.rs`). 쉬는 호스트 루프를 깨워 결과를 기록하고 답한다.
    Bash { key: u64, conn: String, request_id: String, command: String, result: Box<crate::user_bash::BashResult> },
    /// 워커에서 돌린 `git diff` 조회의 결과(`session.diff`). 실행기 스레드를 git이 막지 않게 늦게 답한다(설계 `tui-host-design.md` 4.2-3, F-3).
    Diff { conn: String, id: String, result: Result<Value, (&'static str, String)> },
    /// 운영자 실행(`operator.execute`)의 스트리밍 출력 조각.
    OperatorChunk { op_id: String, text: String },
    /// 운영자 실행(`operator.execute`) 완료.
    OperatorDone {
        op_id: String,
        output: String,
        exit_code: Option<i64>,
        signal: Option<String>,
        cancelled: bool,
        truncated: bool,
        failed: bool,
    },
    /// 곁대화(`btw.open` / `btw.submit`) 스트리밍 출력 조각.
    SideDelta { conversation_id: String, turn_id: String, text: String },
    /// 곁대화 턴 완료.
    SideDone {
        conversation_id: String,
        turn_id: String,
        question: String,
        reply: Option<String>,
        cancelled: bool,
    },
}

struct Conn {
    tx: UnboundedSender<String>,
    caps: HashSet<String>,
    /// 첫 `hello`를 받았는가(능력은 첫 인사와 `event_replay`에서만 더해진다).
    greeted: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Status {
    Accepted,
    InFlight,
    TerminalOk,
    Failed,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Accepted => "accepted",
            Status::InFlight => "in_flight",
            Status::TerminalOk => "terminal_ok",
            Status::Failed => "failed",
        }
    }
}

/// 받아들인 프롬프트 하나의 기록(`turn.result`가 읽는다).
struct Record {
    /// 원본 `InvocationKind`: `turn.prompt`는 `prompt`, `skill.invoke`는 `skill`(`turn.result`가 이것으로 고른다).
    kind: &'static str,
    /// 받아들였다는 응답에 덧붙는 칸(원본 `acceptedFields`, `skill.invoke`의 `name`·`path`·`lineCount`·`args`).
    accepted_extra: Map<String, Value>,
    command_id: String,
    turn_id: String,
    client_ref: Option<String>,
    status: Status,
    accepted_at: u64,
    started_at: Option<u64>,
    terminal_at: Option<u64>,
    receipt: &'static str,
    outcome: Option<Value>,
    content: Option<Value>,
    error: Option<Value>,
}

/// 줄을 선 프롬프트.
struct Pending {
    conn: String,
    request_id: String,
    message: Message,
    /// 기록 번호. 쉴 때 받은 `turn.steer`는 기록 없이 제 실행을 연다(원본: 상관 id 없는 `agent_start`·`agent_end`).
    record: Option<usize>,
    /// 받아들였다는 응답을 이미 보냈는가(도는 실행에 넣었다가 그 실행이 소비하지 못해 제 실행으로 옮긴 프롬프트).
    responded: bool,
    /// 휘발 컨텍스트를 싣는가. `turn.prompt`만 싣고 steer·follow-up이 연 실행은 싣지 않는다(실측).
    volatile: bool,
}

type Steer = Arc<Mutex<SteerBox>>;

fn lock(steer: &Steer) -> std::sync::MutexGuard<'_, SteerBox> {
    steer.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 도는 턴.
struct Active {
    /// 실행을 연 프롬프트의 기록. 쉴 때 받은 `turn.steer`가 연 실행에는 없다.
    record: Option<usize>,
    conn: String,
    request_id: String,
    /// `turn.prompt`의 응답을 보냈는가.
    responded: bool,
    /// `agent_start`를 냈는가. 그 전의 내용 프레임은 `held`에 모아 둔다(원본 `heldContent`).
    started: bool,
    held: Vec<Value>,
    cancel: Cancel,
    /// 클라이언트가 멈추라고 했는가.
    client_cancel: bool,
    /// `agent_start` 이전에 취소되었는가(`#7853` `preflight_cancelled`).
    preflight_cancelled: bool,
    /// `turn.abort`를 보내고 응답을 기다리는 (연결, 요청 id, 응답 모양).
    abort_waiters: Vec<(String, String, abort::AbortReply)>,
    /// 이 실행의 응답 가운데 내용이나 토큰이 있은 것이 있는가.
    has_activity: bool,
    /// 이 실행에 붙은 프롬프트(연결, 기록 번호). 내용 프레임을 프롬프트마다 제 `commandId`를 붙여 한 번씩 보내고,
    /// 실행이 끝나면 프롬프트마다 `agent_end`를 낸다(원본 `attachedInvocations`).
    attached: Vec<(String, usize)>,
    /// 이 실행에 넣었으나 루프가 아직 꺼내 가지 않은 프롬프트(넣은 차례). 원본은 실행이 steering을 소비할 때 붙인다
    /// (실측: 넣은 뒤에 온 도구 진행 이벤트는 먼저 낸 프롬프트에만 간다). 루프가 꺼낸 만큼 앞에서부터 `attached`로 옮긴다.
    waiting: Vec<(String, usize)>,
    /// 이 실행에 줄 세운 `turn.follow_up`(연결, 기록 번호). 루프가 꺼내 가면 그 follow-up이 실행의 주인이 된다.
    follow_waiting: Vec<(String, usize)>,
    /// follow-up에 주인 자리를 넘긴 프롬프트. 내용은 더 받지 않고 실행이 끝날 때 먼저 `agent_end`를 받는다(실측 순서).
    /// 결과 글은 넘길 때까지의 마지막 응답이다(실측: follow-up 앞 프롬프트의 `turn.result`는 그 앞의 마지막 응답 글).
    retired: Vec<(String, usize, Option<AssistantMessage>)>,
    /// 이 실행의 마지막 assistant 메시지.
    answer: Option<AssistantMessage>,
    /// 기록 없는 실행이 `agent_start`·`agent_end` 프레임을 내지 않는다(계획 모드 빈 실행; 앞 실행이 도구를 돌렸을 때).
    quiet: bool,
    /// 이 실행기의 재시도 백오프 게이트(`retry.now`·`retry.abort`가 건다).
    retry_gate: Arc<gjc_ai::session_retry::RetryGate>,
}

/// 실행 중에는 실행기를 빌려 쓸 수 없어 응답만 먼저 하고 실행기에 반영할 일. 쉴 때는 바로, 도는 중이면 실행이 끝난 뒤 반영한다.
enum RuntimeOp {
    SetModel(Box<gjc_core::Model>),
    /// 계획 모드를 켰다: `modelRoles.plan` 모델로 갈아탄다(원본 `PlanModeController.#applyModel`).
    PlanModelEnter,
    /// 계획 모드를 껐다: 갈아타기 전 모델로 되돌린다(`exit()`의 `previousModelState` 복원).
    PlanModelExit,
    SetThinking(String),
    Rename(String),
    /// `session.cwd.move`: 정규화한 새 작업 폴더.
    MoveCwd(PathBuf),
    /// `compaction.auto.set`.
    AutoCompaction(bool),
    /// `retry.auto.set`(원본 `setAutoRetryEnabled`).
    AutoRetry(bool),
    /// `model.set`에 `thinkingLevel`이 딸린 경우: 모델, 받은 글, 새 모델에 맞춘 단계, 단계가 바뀌었는가.
    SetModelLevel(Box<gjc_core::Model>, String, Option<String>, bool),
    /// `model.profile.set`: 프로필 기본 사슬 원문 선택자, 프로필 이름, 새 모델, 확정한 사고 단계(원본 `activateModelProfileForControl`).
    /// 마지막 값은 프로필이 깔 자식 역할 지정(`task.agentModelOverrides` 세션 덮개).
    SetProfile(Box<gjc_core::Model>, Vec<String>, String, Option<String>, Vec<(String, Vec<String>)>),
    /// `model.cycle`: 옮길 모델과 그 모델에서 정해진 사고 단계(원본 `setDefaultModelSelection`).
    CycleModel(Box<gjc_core::Model>, String),
    /// `service_tier.set`: 세션 파일에 적을 값(`undefined`는 `null`).
    ServiceTier(Value),
    /// `tools.active.set`이 처음 적는 `mcp_tool_selection`(MCP 도구 선택은 늘 빈 목록이다).
    McpToolSelection,
    /// 끝난 사용자 bash의 `bashExecution` 메시지(`bash.execute`; 원본 `recordBashResult`).
    BashExecution(Value),
    /// `session.revise` / `restore_session_view`: 세션 트리 리프 복원(`#7793`).
    RestoreLeaf(Option<String>),
}

/// 아직 내지 않은 실행의 끝(목표 이어가기가 붙으면 이어가기의 첫 `turn_start` 뒤로 미룬다).
struct HeldEnd {
    ownerless: bool,
    quiet: bool,
    ending: Vec<(usize, Option<AssistantMessage>)>,
    failure: Option<(String, Option<String>)>,
    cancelled: bool,
    preflight_cancelled: bool,
    /// 원격 답 쪽이 질문을 닫아 멈춘 실행(재구현 확장; `ask.rs`의 `cancel`).
    remote_cancel: bool,
    has_activity: bool,
    abort_waiters: Vec<(String, String, abort::AbortReply)>,
}

struct Ring {
    generation: u64,
    seq: u64,
    frames: VecDeque<Value>,
}

impl Ring {
    /// 프레임에 `type`·`revision`·`generation`·`seq`를 붙여 링에 넣는다(원본 `SessionEventStream.emit`의 키 순서).
    fn emit(&mut self, mut frame: Map<String, Value>, revision: u64) -> Value {
        self.seq += 1;
        frame.insert("type".into(), json!("event"));
        frame.insert("revision".into(), json!(revision));
        frame.insert("generation".into(), json!(self.generation));
        frame.insert("seq".into(), json!(self.seq));
        let event = Value::Object(frame);
        self.frames.push_back(event.clone());
        if self.frames.len() > RING_SIZE {
            self.frames.pop_front();
        }
        event
    }

    /// `since_seq` 뒤의 이벤트와, 다 돌려주지 못할 때의 알림(원본 `replay`).
    fn replay(&self, since_seq: u64, generation: u64) -> (Vec<Value>, Option<Value>) {
        let seq_of = |f: &Value| f.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let all = || self.frames.iter().cloned().collect::<Vec<_>>();
        if generation != self.generation {
            let gap = json!({"kind": "generation_reset", "fromGeneration": generation, "toGeneration": self.generation, "resyncQueries": RESYNC_QUERIES});
            return (all(), Some(gap));
        }
        let oldest = self.frames.front().map(seq_of).unwrap_or(self.seq + 1);
        let replay_from = since_seq.saturating_add(1);
        if replay_from < oldest {
            let gap = json!({"kind": "sequence_gap", "fromSeq": replay_from, "toSeq": oldest - 1, "resyncQueries": RESYNC_QUERIES});
            return (all(), Some(gap));
        }
        (self.frames.iter().filter(|f| seq_of(f) > since_seq).cloned().collect(), None)
    }
}

struct State {
    session_id: String,
    ring: Ring,
    conns: HashMap<String, Conn>,
    /// 대화 기록의 길이(user·assistant·toolResult 메시지 수). 링 이벤트의 `revision`이다(원본 `eventRevision`).
    revision: u64,
    records: Vec<Record>,
    queue: VecDeque<Pending>,
    active: Option<Active>,
    /// 켜져 있으면 실행의 끝을 바로 내지 않고 `held_end`에 쥔다. 실행 루프가 켜고, 풀 곳은 `flush_held_end`.
    hold_end: bool,
    held_end: Option<HeldEnd>,
    /// 심화 면접 Stop 이어가기(원본 `#scheduleAgentContinue`) 중이다. 앞 프롬프트의 끝은 이어가기가 다 끝날 때까지 쥐고,
    /// 이어가기마다의 끝은 마지막 하나만 `trailing_end`에 남긴다(실측: `agent_start`는 이어가기마다, `agent_end`는 명령 것 하나와
    /// 상관 id 없는 것 하나가 맨 끝에 — `parity/out/host/skill-orig.txt` "진행 중인 스킬에서 다른 스킬로").
    hold_through: bool,
    trailing_end: Option<HeldEnd>,
    /// 이번 실행에 스킬 도구가 skill-prompt를 끼워 넣었다. 실측상 심화 면접 이어가기가 끝을 끝까지 쥐는 것은 이때뿐이다
    /// (`skill-orig.txt`: "진행 중인 스킬을 다시 부르기"는 두 호출이 모두 거절돼 끼운 것이 없고, 앞 명령의 끝이 첫 이어가기의
    /// `turn_start` 뒤에 보통처럼 난다. "진행 중인 스킬에서 다른 스킬로"는 둘 다 끼워 넣었고 끝을 맨 뒤까지 쥔다).
    skill_steered: bool,
    /// follow-up이 두 번 넘게 주인을 넘기면 앞서 넘긴 프롬프트의 `agent_end`는 다음 주인의 `agent_start` 앞에서 난다(실측:
    /// `flow-orig.txt`; 바로 앞 주인의 끝은 실행 끝으로 미뤄진다).
    late_ends: Vec<(usize, Option<AssistantMessage>)>,
    /// 도는 실행에 넣은 프롬프트의 줄. 에이전트 루프의 steering 함수와 함께 쓴다.
    steer: Steer,
    /// 글이 있는 마지막 assistant 메시지의 글(`session.last_assistant`).
    last_assistant: Option<String>,
    /// 조회 자원마다의 판 번호와 그 판의 내용. 내용이 바뀔 때만 판이 오른다(원본 `RevisionStore.#createRevision`).
    revisions: HashMap<&'static str, (u64, Value)>,
    /// `model.set`이 찾는 모델 목록.
    registry: gjc_session::ModelRegistry,
    /// 세션 이름(`session.metadata`의 `name`)과 작업 폴더.
    title: Option<String>,
    /// 시작 때의 작업 폴더. 원본 `ctx.cwd`처럼 `session.cwd.move` 뒤에도 그대로라 `session.metadata`와 `diff.list_files`가 쓴다.
    cwd: String,
    /// 세션의 지금 작업 폴더(`session.cwd.move`가 옮긴 곳; 원본 `sessionManager.getCwd()`).
    session_cwd: String,
    /// 세션에 쌓인 사용량: input, output, cacheRead, cacheWrite, premiumRequests, cost(원본 `getUsageStatistics`).
    usage: [f64; 6],
    /// 실행기에 반영할 일.
    runtime_ops: Vec<RuntimeOp>,
    /// 실행 중의 `session.rename`을 실행기에 바로 넘기는 통로(`Runtime::renames`). 원본은 질문이 떠 있어도 바로 `header_patch`를 적는다.
    renames: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    /// `clientRef`를 준 `turn.steer`의 결과. 같은 `clientRef`로 다시 오면 그대로 돌려준다(원본 `reserveSteer`의 replay).
    steer_results: HashMap<String, Value>,
    /// 연결별로 소유하는 이미지 업로드(`turn.image.*`).
    images: ImageStore,
    /// 역방향 임대(`register_provider`; `host_reverse.rs`).
    reverse: Arc<reverse::Reverse>,
    /// 도구 허락 상태(모드·채널·대기 요청). 도는 도구와 같이 쓴다(`permission.rs`).
    permissions: Arc<Permissions>,
    /// 대기 중인 질문(`ask` 도구와 같이 쓴다; `ask.rs`).
    asks: Arc<crate::ask::PendingAsks>,
    /// 목표 모드 상태. 도는 `goal` 도구와 같이 쓰므로 `RuntimeOp`를 거치지 않고 호스트 스레드에서 바로 처리한다.
    goal: Arc<GoalHandle>,
    /// 계획 모드 상태(`mode.plan.set`).
    plan: Arc<PlanHandle>,
    /// 받은 `session.export_html`(연결, 요청 id). 실행기가 쉴 때 메모리의 세션으로 쓴다(실행 중이면 그 실행이 끝난 뒤).
    exports: Vec<(String, String)>,
    /// 흐름 제어 상태(`host_flow.rs`).
    flow: Flow,
    /// 모델·도구·기록 조회와 제어 상태(`host_meta.rs`).
    meta: Meta,
    /// 마스터 세션의 `master_capability_verify` 검증 상태(권한 기대값·재생 방지; `master.rs`).
    master_verify: Option<crate::master::MasterVerify>,
    /// Wave 2 확장 제어·조회 상태(`host_controls.rs`).
    controls: controls::ControlsState,
    /// 보안 로컬 권한 키(`<agentDir>/sdk/secure-local-authority.key`).
    secure_local_authority: Option<String>,
    /// 보안 로컬 일회용 증명 재전송 울타리(최대 256개).
    secure_local_grants: gjc_sdk::secure_local::SecureLocalGrantReplayFence,
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// 원본 `lastAssistant`: 글 블록을 줄바꿈으로 이은 것. 공백뿐이면 없다고 본다.
fn assistant_text_lines(a: &AssistantMessage) -> Option<String> {
    let text = a.content.iter().filter_map(|c| if let AssistantContent::Text(t) = c { Some(t.text.as_str()) } else { None }).collect::<Vec<_>>().join("\n");
    (!text.trim().is_empty()).then_some(text)
}

/// 원본 `validatePersistedUsageTotals`: 네 토큰 칸이 유한한 음이 아닌 수일 때만 센다. `premiumRequests`·`cost`는 없으면 0이다.
pub(crate) fn usage_totals(usage: &Value) -> Option<[f64; 6]> {
    let usage = usage.as_object()?;
    let number = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 0.0);
    let premium = match usage.get("premiumRequests") {
        None => 0.0,
        some => number(some)?,
    };
    let cost = match usage.get("cost") {
        None => 0.0,
        Some(Value::Object(cost)) => number(cost.get("total"))?,
        Some(_) => return None,
    };
    Some([number(usage.get("input"))?, number(usage.get("output"))?, number(usage.get("cacheRead"))?, number(usage.get("cacheWrite"))?, premium, cost])
}

/// 세션 엔트리 하나가 사용량에 더하는 것(원본 `#accumulateEntryUsage`: assistant 메시지와 `task` 도구 결과의 사용량).
pub(crate) fn entry_usage(message: &Value) -> Option<[f64; 6]> {
    match message.get("role").and_then(Value::as_str) {
        Some("assistant") => usage_totals(message.get("usage")?),
        Some("toolResult") if message.get("toolName").and_then(Value::as_str) == Some("task") => usage_totals(message.get("details")?.get("usage")?),
        _ => None,
    }
}

/// JS 수처럼 적는다: 정수면 소수점 없이.
fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 { json!(n as i64) } else { json!(n) }
}

/// 원본 `SessionManager.#sanitizeName`: 제어 문자를 빈칸으로, 이어진 빈칸을 하나로, 앞뒤를 자르고 1000자까지.
pub(crate) fn sanitize_name(name: &str) -> String {
    let spaced: String = name.chars().map(|c| if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) { ' ' } else { c }).collect();
    let mut out = String::with_capacity(spaced.len());
    for c in spaced.chars() {
        if !(c == ' ' && out.ends_with(' ')) {
            out.push(c);
        }
    }
    // 원본은 UTF-16 단위로 자른다.
    let mut units = 0;
    out.trim().chars().take_while(|c| {
        units += c.len_utf16();
        units <= 1000
    }).collect()
}

/// 원본 `String(value)`.
fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) => "null".into(),
        Some(other) => other.to_string(),
    }
}

/// 원본 `assistantMessageHasPromptActivity`.
fn has_activity(a: &AssistantMessage) -> bool {
    a.usage.total_tokens > 0
        || a.content.iter().any(|c| match c {
            AssistantContent::Text(t) => !t.text.trim().is_empty(),
            AssistantContent::Thinking(t) => !t.thinking.trim().is_empty(),
            AssistantContent::RedactedThinking { data } => !data.trim().is_empty(),
            AssistantContent::ToolCall(t) => !t.id.trim().is_empty() && !t.name.trim().is_empty() && t.arguments.is_object(),
        })
}

/// 원본 `sanitizeTurnResultContent`: 16 KiB를 넘으면 글자 경계에서 자른다.
fn result_content(text: &str) -> Value {
    let truncated = text.len() > RESULT_CONTENT_MAX;
    let mut end = text.len();
    if truncated {
        end = 0;
        for (at, ch) in text.char_indices() {
            if at + ch.len_utf8() > RESULT_CONTENT_MAX {
                break;
            }
            end = at + ch.len_utf8();
        }
    }
    let bounded = text.get(..end).unwrap_or(text);
    json!({"version": 1, "type": "text", "text": bounded, "byteLength": bounded.len(), "truncated": truncated})
}

/// 원본 `isSafePromptFailureCode`: 프로바이더 글이 아니라 분류 토큰일 때만 내보낸다.
fn safe_code(code: &str) -> bool {
    !code.is_empty() && code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// 원본 `promptFailureCategory`(기한 초과는 이 호스트에 없다).
fn failure_category(code: &str) -> &'static str {
    const TRANSPORT: [&str; 8] = [
        "provider_down",
        "provider_unavailable",
        "upstream_stream_interrupted",
        "upstream_error",
        "transport_reset",
        "stream_first_event_timeout",
        "empty_response",
        "server_is_overloaded",
    ];
    const REJECTED: [&str; 3] = ["provider_rejected", "provider_http_402", "provider_http_429"];
    const RUNTIME: [&str; 11] = [
        "agent_failed",
        "internal",
        "local_snapshot_failure",
        "local_buffer_overflow",
        "argument_validation",
        "execution",
        "io_error",
        "skill_runtime",
        "escaped_arguments_discarded",
        "prompt_failed",
        "aborted",
    ];
    let http = |digit: char| code.strip_prefix("provider_http_").is_some_and(|rest| rest.len() == 3 && rest.starts_with(digit) && rest.chars().all(|c| c.is_ascii_digit()));
    if TRANSPORT.contains(&code) || http('5') {
        "provider_transport"
    } else if REJECTED.contains(&code) || http('4') {
        "provider_rejected"
    } else if RUNTIME.contains(&code) {
        "agent_runtime"
    } else {
        "unknown"
    }
}

/// 원본 `failedPromptOutcome`.
fn failed_outcome(provider_code: Option<&str>, post_start: bool) -> Value {
    let category = failure_category(provider_code.unwrap_or("prompt_failed"));
    let message = match (post_start, category) {
        (false, _) => SUBMISSION_FAILED,
        (true, "provider_transport" | "provider_rejected") => "Provider failure after execution started.",
        (true, _) => "Agent run failed after execution started.",
    };
    let mut outcome = object(json!({
        "kind": "failed",
        "code": "prompt_failed",
        "message": message,
        "provenance": "agent_failed",
        "phase": if post_start { "post_start" } else { "submission" },
        "category": category,
    }));
    if let Some(code) = provider_code {
        outcome.insert("providerCode".into(), json!(code));
    }
    Value::Object(outcome)
}

fn control_ok(id: &str, result: Value) -> Value {
    json!({"type": "control_response", "id": id, "ok": true, "result": result})
}

fn control_err(id: &str, code: &str, message: &str) -> Value {
    json!({"type": "control_response", "id": id, "ok": false, "error": {"code": code, "message": message}})
}

fn query_err(id: &str, code: &str, message: &str) -> Value {
    json!({"type": "query_response", "id": id, "ok": false, "error": {"code": code, "message": message}})
}

impl State {
    fn send(&self, conn: &str, frame: &Value) {
        if let Some(c) = self.conns.get(conn) {
            // 받는 쪽이 사라졌으면 곧 `Closed`가 온다.
            let _ = c.tx.send(frame.to_string());
        }
    }

    /// 잠깐 늦춰 보낸다(원본이 몇 번 기다린 뒤 답하는 응답). 런타임 밖(시험)에서는 바로 보낸다.
    fn send_late(&self, conn: &str, frame: &Value) {
        match (self.conns.get(conn), tokio::runtime::Handle::try_current()) {
            (Some(c), Ok(handle)) => {
                let (tx, text) = (c.tx.clone(), frame.to_string());
                handle.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(8)).await;
                    let _ = tx.send(text);
                });
            }
            _ => self.send(conn, frame),
        }
    }

    /// 링 이벤트를 만들고 모든 연결에 보낸다. 이 호스트가 내는 종류에는 능력으로 가리는 것이 없다(원본 `CAP_GATED_FRAME_KINDS`).
    fn publish(&mut self, frame: Map<String, Value>) {
        let event = self.ring.emit(frame, self.revision);
        let text = event.to_string();
        for c in self.conns.values() {
            let _ = c.tx.send(text.clone());
        }
    }

    /// `{kind, payload: {type, sessionId, …}}` 모양의 수명 주기 이벤트.
    fn lifecycle(&mut self, kind: &str, extra: Value) {
        let mut payload = object(json!({"type": kind, "sessionId": self.session_id}));
        payload.extend(object(extra));
        self.publish(object(json!({"kind": kind, "payload": payload})));
    }

    /// 도는 턴의 `commandId`·`turnId`.
    fn correlation(&self) -> Option<(String, String)> {
        let record = self.records.get(self.active.as_ref()?.record?)?;
        Some((record.command_id.clone(), record.turn_id.clone()))
    }

    /// 지금 보낸 내용 프레임을 받을 연결이 있는가(`deliver_content`와 같은 수신자 규칙). 아직 시작하지 않은 실행은 쥐어 둘 뿐이라 늘 참이다.
    fn has_content_listener(&self) -> bool {
        let Some(active) = &self.active else { return false };
        if !active.started {
            return true;
        }
        let owner = active.record.is_some() && self.conns.contains_key(&active.conn);
        owner || active.attached.iter().any(|(conn, _)| self.conns.contains_key(conn)) || self.conns.values().any(|c| c.caps.contains(TURN_STREAM))
    }

    /// 턴 내용 프레임 하나를 보낸다(원본 `publishContentFrames`). 프롬프트를 낸 연결에는 실행에 붙은 프롬프트마다
    /// 그 `commandId`·`turnId`를 붙여 한 번씩 보내고, `turn_stream`을 협상한 다른 연결에는 붙이지 않고 한 번 보낸다.
    fn deliver_content(&self, event: &Value) {
        let Some(active) = &self.active else { return };
        let kind = event.get("type").cloned().unwrap_or(Value::Null);
        // 델타마다 전체 메시지가 실리므로 Value 사본을 만들지 않고 한 번 직렬화한 글에 틀을 덧붙인다(키 차례는 `json!` 때와 같다).
        let (kind_text, event_text) = (kind.to_string(), event.to_string());
        let payload = format!(r#"{{"event_type":{kind_text},"event":{event_text}}}"#);
        let owners = active.record.map(|record| (&active.conn, record)).into_iter().chain(active.attached.iter().map(|(conn, record)| (conn, *record)));
        for (conn, index) in owners {
            if let (Some(record), Some(c)) = (self.records.get(index), self.conns.get(conn)) {
                let (command_id, turn_id) = (Value::from(record.command_id.as_str()), Value::from(record.turn_id.as_str()));
                let _ = c.tx.send(format!(r#"{{"type":"event","kind":{kind_text},"payload":{payload},"commandId":{command_id},"turnId":{turn_id}}}"#));
            }
        }
        let mut plain: Option<String> = None;
        for (id, c) in &self.conns {
            let prompting = (active.record.is_some() && *id == active.conn) || active.attached.iter().any(|(conn, _)| conn == id);
            if !prompting && c.caps.contains(TURN_STREAM) {
                let text = plain.get_or_insert_with(|| format!(r#"{{"type":"event","kind":{kind_text},"payload":{payload}}}"#));
                let _ = c.tx.send(text.clone());
            }
        }
    }

    /// 루프가 steering 줄을 꺼내 갔다: 줄에서 빠진 프롬프트를 넣은 차례대로 실행에 붙인다(`turn.steer`는 기록이 없어 붙지 않는다).
    fn steering_taken(&mut self) {
        let left: HashSet<usize> = lock(&self.steer).queue.iter().filter_map(|item| item.record).collect();
        if let Some(active) = &mut self.active {
            let (taken, still): (Vec<_>, Vec<_>) = active.waiting.drain(..).partition(|(_, record)| !left.contains(record));
            active.waiting = still;
            active.attached.extend(taken);
        }
    }

    /// 루프가 바로 다음에 꺼낼 steering 프롬프트(줄 맨 앞, 이미 꺼냈으면 그것까지)를 미리 실행에 붙인다. 이벤트는 루프보다 늦게 처리돼
    /// 이 시점에 줄이 이미 비었을 수 있다.
    fn attach_next_steering(&mut self) {
        let later = lock(&self.steer).later_steering_records();
        if let Some(active) = &mut self.active {
            let (taken, still): (Vec<_>, Vec<_>) = active.waiting.drain(..).partition(|(_, record)| !later.contains(record));
            active.waiting = still;
            active.attached.extend(taken);
        }
    }

    /// 루프가 follow-up 줄을 꺼내 갔다: 꺼낸 follow-up이 실행의 주인이 되고, 앞의 주인은 내용을 더 받지 않는다. 새 주인의
    /// `agent_start`는 그 메시지가 기록된 뒤에 나간다(실측: `turn_start` 다음, revision은 follow-up을 센 값).
    fn follow_up_taken(&mut self) {
        let left: HashSet<usize> = lock(&self.steer).follow.iter().filter_map(|item| item.record).collect();
        let Some(active) = &mut self.active else { return };
        let (taken, still): (Vec<_>, Vec<_>) = active.follow_waiting.drain(..).partition(|(_, record)| !left.contains(record));
        active.follow_waiting = still;
        let mut taken = taken.into_iter();
        let Some((conn, record)) = taken.next() else { return };
        self.late_ends.extend(active.retired.drain(..).map(|(_, record, answer)| (record, answer)));
        if let Some(previous) = active.record {
            active.retired.push((std::mem::replace(&mut active.conn, conn), previous, active.answer.clone()));
        } else {
            active.conn = conn;
        }
        let attached = std::mem::take(&mut active.attached);
        let answer = active.answer.clone();
        active.retired.extend(attached.into_iter().map(|(conn, record)| (conn, record, answer.clone())));
        active.record = Some(record);
        active.attached = taken.collect();
        active.started = false;
        active.responded = true;
    }

    /// 턴 내용 프레임을 보내거나, `agent_start` 전이면 모아 둔다.
    fn content(&mut self, event: Value) {
        match &mut self.active {
            Some(active) if !active.started => active.held.push(event),
            Some(_) => self.deliver_content(&event),
            None => {}
        }
    }

    /// `turn.prompt`의 응답(받아들임)을 아직 안 보냈으면 보낸다.
    fn respond_accepted(&mut self) {
        let Some(active) = &mut self.active else { return };
        if active.responded {
            return;
        }
        active.responded = true;
        let (conn, request_id, index) = (active.conn.clone(), active.request_id.clone(), active.record);
        if let Some(result) = index.and_then(|index| self.accepted_result(index)) {
            self.send(&conn, &control_ok(&request_id, result));
        }
    }

    /// 원본 `skill.invoke`(`session-runtime.ts` `invokeSkill` → `submit("skill", …)` → `AgentSession.invokeSkill`).
    /// 검사 차례(실측): 인자 형식 → clientRef → 이름(글자가 아니면 내부 오류) → 스킬 찾기 → 도는 실행(내부 오류).
    /// 받아들이면 `skill-prompt` 사용자 custom 메시지로 제 실행을 연다(워크플로 의도 판정 없이 휘발 컨텍스트는 싣는다).
    fn invoke_skill(&mut self, conn: &str, id: &str, input: Option<&Map<String, Value>>) {
        let internal = |st: &mut Self| st.send(conn, &control_err(id, "internal", "Control operation failed."));
        let args = match input.and_then(|i| i.get("args")) {
            None => None,
            Some(Value::String(a)) => Some(a.clone()),
            Some(_) => return self.send(conn, &control_err(id, "invalid_input", "skill.invoke args must be a string.")),
        };
        let client_ref = match input.and_then(|i| i.get("clientRef")).and_then(Value::as_str) {
            None => None,
            Some(r) if r.trim().is_empty() || r.trim().encode_utf16().count() > CLIENT_REF_MAX => {
                return self.send(conn, &control_err(id, "invalid_input", "clientRef must be a non-empty string of at most 128 characters."));
            }
            Some(r) => Some(r.trim().to_string()),
        };
        let Some(name) = input.and_then(|i| i.get("name")).and_then(Value::as_str) else {
            return internal(self);
        };
        let name = name.trim();
        if name.is_empty() {
            return self.send(conn, &control_err(id, "invalid_input", "skill.invoke requires a skill name."));
        }
        let Some(skill) = self.meta.skills.iter().find(|s| s.name == name).cloned() else {
            let mut available: Vec<&str> = self.meta.skills.iter().map(|s| s.name.as_str()).collect();
            available.sort_unstable();
            let hint = if available.is_empty() { String::new() } else { format!(" Available: {}.", available.join(", ")) };
            return self.send(conn, &control_err(id, "invalid_input", &format!("Skill {name} was not found.{hint}")));
        };
        if self.active.is_some() {
            return internal(self);
        }
        let raw_args = args.unwrap_or_default();
        let Ok(prompt) = gjc_tools::skill::invocation_prompt(&skill, &raw_args) else {
            return internal(self);
        };
        let mut extra = Map::new();
        extra.insert("name".into(), json!(skill.name));
        extra.insert("path".into(), json!(skill.file_path));
        if let Some(lines) = prompt.details.get("lineCount") {
            extra.insert("lineCount".into(), lines.clone());
        }
        if !raw_args.is_empty() {
            extra.insert("args".into(), json!(raw_args));
        }
        let record = self.new_record(client_ref);
        self.records[record].kind = "skill";
        self.records[record].accepted_extra = extra;
        let (cmd_id, turn_id, cref) = (
            self.records[record].command_id.clone(),
            self.records[record].turn_id.clone(),
            self.records[record].client_ref.clone(),
        );
        self.controls.preflight.admitted("skill", cref.as_deref(), &cmd_id, &turn_id);
        let message = crate::runtime::skill_prompt_message(prompt, now_ms());
        self.queue.push_back(Pending { conn: conn.to_string(), request_id: id.to_string(), message, record: Some(record), responded: false, volatile: true });
    }

    /// 도는 실행을 연 기록의 종류(`prompt`·`skill`).
    fn active_kind(&self) -> Option<&'static str> {
        self.active.as_ref().and_then(|a| a.record).and_then(|i| self.records.get(i)).map(|r| r.kind)
    }

    /// `turn.prompt`를 받아들였다는 응답의 `result`.
    fn accepted_result(&self, index: usize) -> Option<Value> {
        let record = self.records.get(index)?;
        // 키 순서: TUI 호스트는 accepted가 먼저, 브로커 호스트는 commandId·turnId·accepted 순서다(원본 0.20.0 실측, `parity/out/host/wire-orig.txt`·`s5-wire-orig.txt`).
        let mut result = if self.meta.broker {
            object(json!({"commandId": record.command_id, "turnId": record.turn_id, "accepted": true}))
        } else {
            object(json!({"accepted": true, "commandId": record.command_id, "turnId": record.turn_id}))
        };
        if let Some(client_ref) = &record.client_ref {
            result.insert("clientRef".into(), json!(client_ref));
        }
        result.extend(record.accepted_extra.clone());
        Some(Value::Object(result))
    }

    /// `agent_start`를 내고 모아 둔 내용 프레임을 푼다.
    fn start_agent(&mut self) {
        let Some(active) = &mut self.active else { return };
        if active.started {
            return;
        }
        active.started = true;
        let active_quiet = active.quiet;
        let held = std::mem::take(&mut active.held);
        let index = active.record;
        // 앞서 주인을 넘긴 프롬프트의 끝은 새 주인의 `agent_start` 앞에서 난다.
        let late = std::mem::take(&mut self.late_ends);
        if !late.is_empty() {
            self.publish_end(HeldEnd { ownerless: false, quiet: false, ending: late, failure: None, cancelled: false, preflight_cancelled: false, remote_cancel: false, has_activity: false, abort_waiters: Vec::new() });
        }
        if let Some(record) = index.and_then(|index| self.records.get_mut(index)) {
            record.status = Status::InFlight;
            record.started_at = Some(now_ms());
            let kind = record.kind;
            let cref = record.client_ref.clone();
            self.controls.preflight.accepted(kind, cref.as_deref());
        }
        // 기록 없는 실행(쉴 때의 `turn.steer`)도 시작은 알리되 상관 id가 없다.
        let correlation = self.correlation().map(|(command_id, turn_id)| json!({"commandId": command_id, "turnId": turn_id}));
        if !active_quiet {
            self.lifecycle("agent_start", correlation.unwrap_or_else(|| json!({})));
        }
        for event in &held {
            self.deliver_content(event);
        }
    }

    /// 실행이 끝났다: 결과를 기록하고 `agent_failed`·`agent_end`를 내고, 멈춤을 기다리던 요청에 답한다.
    /// 실행에 붙은 프롬프트도 같은 결과로 끝낸다. 다만 실행이 꺼내 가지 못하고 줄에 남은 것은, 멈춘 실행이면 같이
    /// 끝내고(원본: 멈춘 실행의 steering은 그 끝이 거둔다) 아니면 제 실행으로 옮긴다(원본 `onQueuedPromoted`).
    fn finish(&mut self, last: Option<&AssistantMessage>) {
        self.respond_accepted();
        let Some(active) = self.active.take() else { return };
        self.revision += std::mem::take(&mut self.meta.bash.pending);
        let cancelled = active.client_cancel || active.cancel.is_cancelled();
        let (left, left_follow) = {
            let mut steer = lock(&self.steer);
            let (mut left, mut left_follow) = (std::mem::take(&mut steer.queue), std::mem::take(&mut steer.follow));
            if cancelled && std::mem::take(&mut steer.keep_local_on_cancel) {
                // 대화형 Esc가 steer를 남기고 끊었다: 화면이 직접 세운 기록 없는 항목은 줄에 남아 다음 실행이 이어받는다.
                let (kept, rest): (VecDeque<_>, VecDeque<_>) = left.into_iter().partition(|i| i.record.is_none());
                let (kept_follow, rest_follow): (VecDeque<_>, VecDeque<_>) = left_follow.into_iter().partition(|i| i.record.is_none());
                (steer.queue, steer.follow) = (kept, kept_follow);
                (left, left_follow) = (rest, rest_follow);
            }
            (left, left_follow)
        };
        // 꺼내 가지 못한 것은 넣은 차례대로 제 실행으로 옮긴다: steering 줄이 먼저, 그다음 follow-up.
        // 셋째 값은 휘발 컨텍스트를 싣는가(`turn.prompt`만).
        let promote: Vec<(Message, Option<usize>, bool)> = if cancelled {
            Vec::new()
        } else {
            left.into_iter()
                .map(|item| (item.message, item.record, item.record.is_some()))
                .chain(left_follow.into_iter().map(|item| (item.message, item.record, false)))
                .collect()
        };
        // 원본 `providerFailureFromAgentEnd`: 마지막 응답이 오류로 끝났으면 프로바이더 실패다. 멈춘 턴은 실패가 아니다.
        let failure = last.filter(|a| a.stop_reason == StopReason::Error && !active.client_cancel).map(|a| {
            let code = match a.error_status {
                Some(status @ (402 | 429)) => format!("provider_http_{status}"),
                _ => "provider_rejected".to_string(),
            };
            // 원본 `assistantFailureCode`: 메시지의 `errorCode`, 없으면 전송 사실의 `providerCode`.
            let transport = a.extra.get("transportFailure").and_then(|t| t.get("providerCode")).and_then(Value::as_str).map(str::to_string);
            (code, a.error_code.clone().filter(|c| safe_code(c)).or(transport.filter(|c| safe_code(c))))
        });
        // 꺼내 가지 못한 프롬프트는 멈춘 실행이면 같이 끝나고, 아니면 제 실행으로 옮긴다.
        let ended_waiting: Vec<(String, usize)> = if cancelled { active.waiting.iter().chain(&active.follow_waiting).cloned().collect() } else { Vec::new() };
        // 실측 차례: follow-up에 주인을 넘긴 프롬프트가 먼저 끝나고, 그다음 주인, 붙은 프롬프트.
        let ending: Vec<(usize, Option<AssistantMessage>)> = std::mem::take(&mut self.late_ends)
            .into_iter()
            .chain(active.retired
            .iter()
            .map(|(_, record, answer)| (*record, answer.clone())))
            .chain(active.record.map(|record| (record, last.cloned())))
            .chain(active.attached.iter().chain(&ended_waiting).map(|(_, record)| (*record, last.cloned())))
            .collect();
        let remote_cancel = self.asks.take_remote_cancelled();
        let end = HeldEnd { ownerless: active.record.is_none(), quiet: active.quiet, ending, failure, cancelled, preflight_cancelled: active.preflight_cancelled, remote_cancel, has_activity: active.has_activity, abort_waiters: active.abort_waiters };
        if self.hold_through && end.ownerless {
            // 이어가기 사이의 끝은 버리고 마지막 것만 남긴다(맨 끝에 하나만 나간다).
            self.trailing_end = Some(end);
            self.queue_promoted(&active.waiting, &active.follow_waiting, promote);
            return;
        }
        // 앞 실행이 끝나기 전에 쥐고 있던 것이 있으면 이 끝보다 먼저 낸다(잃지 않기).
        self.flush_held_end();
        // 목표 이어가기가 붙을 수 있으면 원본처럼 이어가기의 첫 `turn_start` 뒤로 미룬다(`hold_end`는 실행 루프가 켠다).
        if self.hold_end {
            self.held_end = Some(end);
        } else {
            self.publish_end(end);
        }
        self.queue_promoted(&active.waiting, &active.follow_waiting, promote);
    }

    /// 꺼내 가지 못한 프롬프트를 제 실행으로 줄에 다시 세운다.
    fn queue_promoted(&mut self, waiting: &[(String, usize)], follow_waiting: &[(String, usize)], promote: Vec<(Message, Option<usize>, bool)>) {
        for (message, record, volatile) in promote {
            let conn = waiting
                .iter()
                .chain(follow_waiting)
                .find(|(_, r)| Some(*r) == record)
                .map(|(conn, _)| conn.clone())
                .unwrap_or_default();
            self.queue.push_back(Pending { conn, request_id: String::new(), message, record, responded: true, volatile });
        }
    }

    /// 쥐고 있던 앞 실행의 끝이 있으면 낸다. 이어가기의 첫 `turn_start` 뒤, 이어가기가 열리지 않거나 첫 턴 전에 끝날 때,
    /// 줄에 선 프롬프트가 먼저 갈 때 모두 여기로 온다(잃지 않기).
    fn flush_held_end(&mut self) {
        self.hold_through = false;
        if let Some(end) = self.held_end.take() {
            self.publish_end(end);
        }
        if let Some(end) = self.trailing_end.take() {
            self.publish_end(end);
        }
    }

    /// 실행의 끝을 낸다: 턴 결과를 종료로 기록하고(기록 시각은 낸 때) `agent_failed`·`agent_end`를 내고 멈춤을 기다리던 요청에 답한다.
    fn publish_end(&mut self, end: HeldEnd) {
        let HeldEnd { ownerless, quiet, ending, failure, cancelled, preflight_cancelled, remote_cancel, has_activity, abort_waiters } = end;
        // 결과 글과 그것을 보고할 수 있는가(공백뿐이면 없다고 본다).
        let content_of = |answer: Option<&AssistantMessage>| {
            let content = answer.map(|a| result_content(&a.text()));
            let reportable = content.as_ref().and_then(|c| c.get("text")).and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty());
            (content.filter(|_| reportable), reportable)
        };
        // terminal 중단이 끊은 실행의 `agent_end`는 `terminal`을 싣는다(`host_abort.rs`).
        let terminal_scope = abort_waiters.iter().find_map(|(_, _, reply)| match reply {
            abort::AbortReply::Terminal { scope, .. } => Some(*scope),
            abort::AbortReply::Plain => None,
        });
        if ownerless && !quiet {
            // 기록 없는 실행의 끝: 상관 id도 결과도 없다(실측).
            self.lifecycle("agent_end", json!({}));
        }
        for (index, answer) in ending {
            let (content, reportable) = content_of(answer.as_ref());
            let Some((command_id, turn_id, started)) = self.records.get(index).map(|r| (r.command_id.clone(), r.turn_id.clone(), r.started_at.is_some())) else { continue };
            let correlation = json!({"commandId": command_id, "turnId": turn_id});
            let (status, event_outcome, record_outcome, error) = match &failure {
                Some((code, provider_code)) => {
                    let provider = provider_code.as_deref().or(Some(code.as_str()));
                    let mut failed = object(correlation.clone());
                    failed.insert("error".into(), json!({"code": code, "message": SUBMISSION_FAILED}));
                    self.lifecycle("agent_failed", Value::Object(failed));
                    // 기록은 시작 시각이 있으므로 "시작한 뒤"로 다시 매긴다(원본 `rephaseFailedOutcome`). 이벤트는 활동 유무만 본다.
                    let recorded = failed_outcome(provider, started || has_activity);
                    let message = recorded.get("message").cloned().unwrap_or(Value::Null);
                    (Status::Failed, failed_outcome(provider, has_activity), recorded, Some(json!({"code": code, "message": message})))
                }
                // 원격이 질문을 닫아 멈춘 실행(원본 `throwRemoteCancellation`의 `context.abort()`): 멈춘 것이 클라이언트의 요청이
                // 아니라 도구의 중단이라 `agent_end`가 `stopped`가 아니라 `agent_failed` 프레임 없는 실패 종료다(실측: ACP `session/prompt`가
                // `prompt_failed`·`agent_runtime`·`post_start`로 끝난다. `session-runtime.ts` 6676–6691의 `EMPTY_PROMPT_FAILURE` 가지).
                None if remote_cancel => {
                    let failed = failed_outcome(None, true);
                    let message = failed.get("message").cloned().unwrap_or(Value::Null);
                    (Status::Failed, failed.clone(), failed, Some(json!({"code": "prompt_failed", "message": message})))
                }
                None => {
                    let outcome = if cancelled && !remote_cancel {
                        let reason = if preflight_cancelled { "preflight_cancelled" } else { "cancelled" };
                        json!({"kind": "stopped", "reason": reason, "provenance": "client_cancel"})
                    } else {
                        json!({"kind": "stopped", "reason": "end_turn", "provenance": "agent"})
                    };
                    (Status::TerminalOk, outcome.clone(), outcome, None)
                }
            };
            if let Some(record) = self.records.get_mut(index) {
                let ended_at = now_ms();
                record.status = status;
                record.terminal_at = Some(ended_at);
                record.receipt = if reportable { "present" } else { "missing" };
                record.outcome = Some(record_outcome);
                record.content = content;
                let failed_before_start = matches!(status, Status::Failed) && !started;
                let fail_code = error
                    .as_ref()
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("prompt_failed")
                    .to_string();
                let (kind, cref) = (record.kind, record.client_ref.clone());
                record.error = error;
                if failed_before_start {
                    self.controls.preflight.rejected(kind, cref.as_deref(), &fail_code, ended_at);
                }
            }
            let mut end = object(correlation);
            end.insert("outcome".into(), event_outcome);
            if let Some(scope) = terminal_scope {
                end.insert("terminal".into(), abort::end_terminal(scope));
            }
            self.lifecycle("agent_end", Value::Object(end));
        }
        for (conn, id, reply) in &abort_waiters {
            self.answer_abort(conn, id, reply);
        }
    }

    fn on_incoming(&mut self, msg: Incoming) {
        match msg {
            Incoming::Open { conn, tx } => {
                let hello = json!({"type": "hello", "protocolVersion": 3, "connectionId": conn, "capabilities": HOST_CAPABILITIES});
                let _ = tx.send(hello.to_string());
                self.reverse.connect(&conn, tx.clone());
                self.conns.insert(conn, Conn { tx, caps: HashSet::new(), greeted: false });
                self.sync_attached_clients();
            }
            Incoming::Closed { conn } => {
                self.conns.remove(&conn);
                self.images.disconnect(&conn);
                self.reverse.disconnect(&conn);
                self.sync_attached_clients();
            }
            Incoming::Text { conn, text } => {
                let sanitized = gjc_sdk::surrogates::replace_lone_surrogate_escapes(text);
                let Ok(Value::Object(frame)) = serde_json::from_str::<Value>(&sanitized) else { return };
                self.on_frame(&conn, &frame);
            }
            Incoming::Bash { key, conn, request_id, command, result } => self.bash_done(key, &conn, &request_id, &command, &result),
            Incoming::Diff { conn, id, result } => {
                let response = match result {
                    Ok(files) => self.page(&id, "diff", files),
                    Err((code, message)) => query_err(&id, code, &message),
                };
                self.send(&conn, &response);
            }
            Incoming::OperatorChunk { op_id, text } => self.controls.operator.on_chunk(&op_id, &text),
            Incoming::OperatorDone { op_id, output, exit_code, signal, cancelled, truncated, failed } => {
                self.controls.operator.on_done(&op_id, output, exit_code, signal, cancelled, truncated, failed);
            }
            Incoming::SideDelta { conversation_id, turn_id, text } => self.on_side_delta(&conversation_id, &turn_id, &text),
            Incoming::SideDone { conversation_id, turn_id, question, reply, cancelled } => {
                self.on_side_done(&conversation_id, &turn_id, &question, reply, cancelled);
            }
        }
    }

    fn on_frame(&mut self, conn: &str, frame: &Map<String, Value>) {
        let kind = frame.get("type").and_then(Value::as_str).unwrap_or("");
        self.negotiate(conn, kind, frame);
        if kind == "query_request" && frame.contains_key("operation") {
            let id = frame.get("id").and_then(Value::as_str).unwrap_or("");
            return self.send(conn, &query_err(id, "invalid_input", "Ambiguous query routing fields."));
        }
        let sensitive = gjc_sdk::secure_local::secure_local_frame_operation(frame).is_some();
        if sensitive {
            let id = frame.get("id").and_then(Value::as_str).unwrap_or("");
            let conn_ok = !conn.is_empty() && frame.get("connectionId").and_then(Value::as_str) == Some(conn);
            let verified = conn_ok
                && self
                    .secure_local_authority
                    .as_deref()
                    .is_some_and(|auth| gjc_sdk::secure_local::verify_secure_local_frame(auth, &self.meta.token, frame));
            let verdict = if verified {
                self.secure_local_grants.consume(frame)
            } else {
                gjc_sdk::secure_local::ReplayVerdict::Rejected
            };
            if verdict != gjc_sdk::secure_local::ReplayVerdict::Accepted {
                let (code, msg) = if verdict == gjc_sdk::secure_local::ReplayVerdict::Capacity {
                    ("unavailable", "Too many recent secure-local SDK requests; retry later.")
                } else {
                    ("operation_prohibited", "This operation requires an exact secure-local SDK grant.")
                };
                let resp = if kind == "query_request" { query_err(id, code, msg) } else { control_err(id, code, msg) };
                return self.send(conn, &resp);
            }
            if kind == "control_request" && frame.get("idempotencyKey").is_some_and(|v| !v.is_null()) {
                return self.send(conn, &control_err(id, "invalid_input", "Authorization controls do not accept idempotency keys."));
            }
        }
        match kind {
            "ping" => match frame.get("nonce").and_then(Value::as_str) {
                Some(nonce) => self.send(conn, &json!({"type": "pong", "nonce": nonce})),
                None => self.send(conn, &Self::invalid_frame(conn, frame, "ping nonce must be a string.")),
            },
            "event_replay" => match self.replay(frame) {
                Ok(result) => self.send(conn, &result),
                Err(message) => self.send(conn, &Self::invalid_frame(conn, frame, &message)),
            },
            "control_request" => match frame.get("id").and_then(Value::as_str) {
                Some(id) => self.control(conn, id, frame),
                None => self.send(conn, &control_err("", "invalid_reverse_frame", "id must be a string.")),
            },
            // 원본 `host.ts` 652-665: 브로커의 spawn 권한 확인. 마스터가 아니거나 검증이 안 되면 `ok:false`다.
            "master_capability_verify" => {
                let id = frame.get("id").and_then(Value::as_str).unwrap_or("");
                let (ok, nonce, epoch) = self.master_verify.as_mut().map(|m| m.verify(frame)).unwrap_or_default();
                self.send(conn, &json!({"type": "master_capability_verify_result", "id": id, "ok": ok, "nonce": nonce, "attestationEpoch": epoch}));
            }
            "query_request" => {
                let id = frame.get("id").and_then(Value::as_str).unwrap_or("");
                self.meta.conn = conn.to_string();
                let response = self.query(id, frame);
                // 늦게 답하는 조회(`git diff`를 워커에서 돌린다): 결과가 `Incoming::Diff`로 돌아와 그때 보낸다.
                if response.is_null() {
                    return;
                }
                // 원본 `#pageSource`는 쪽을 만들며 몇 번 기다리므로, 바로 뒤에 온 같은 조회의 커서 거절(기다리지 않음)이 먼저 나간다(실측:
                // 질문 조회 뒤 `cursor`를 단 조회). 성공한 질문 조회만 잠깐 늦춰 같은 순서를 만든다.
                // 모델 목록(Q10)은 환경의 카탈로그 전체를 싣는 큰 쪽이라 같은 이유로 늦다(실측 `profile-orig.txt` p7·p8: 바로 뒤에 온
                // `runtime.capabilities`가 먼저 나간다).
                let late = response.get("ok") == Some(&json!(true))
                    && (matches!(frame.get("query").and_then(Value::as_str), Some("ask.requests.list" | "Q34")) || meta::query_id(frame.get("query").and_then(Value::as_str).unwrap_or("")).as_deref() == Some("Q10"));
                if late {
                    self.send_late(conn, &response);
                } else {
                    self.send(conn, &response);
                }
            }
            "register_provider" | "provider_heartbeat" | "lease_release" | "reverse_response" => {
                if let Some(reply) = reverse::handle_frame(&self.reverse, conn, kind, frame) {
                    self.send(conn, &reply);
                }
            }
            // 모르는 종류는 조용히 넘긴다(원본의 v3 앞방향 호환 규칙).
            _ => {}
        }
    }

    /// 능력 협상: 첫 `hello`(protocolVersion 3)와 `event_replay`의 `capabilities`를 그 연결의 능력에 더한다.
    fn negotiate(&mut self, conn: &str, kind: &str, frame: &Map<String, Value>) {
        let Some(c) = self.conns.get_mut(conn) else { return };
        let first_hello = kind == "hello" && frame.get("protocolVersion").and_then(Value::as_u64) == Some(3) && !c.greeted;
        if !first_hello && kind != "event_replay" {
            return;
        }
        let listed: Option<Vec<String>> = match frame.get("capabilities") {
            None => Some(Vec::new()),
            Some(Value::Array(items)) => items.iter().map(|v| v.as_str().map(str::to_string)).collect(),
            Some(_) => None,
        };
        let Some(listed) = listed else { return };
        if first_hello {
            c.greeted = true;
        }
        c.caps.extend(listed);
        self.sync_attached_clients();
    }

    /// 알려진 종류의 프레임이 틀렸을 때의 오류 프레임(원본 `errorFrame`: 제어가 아니면 `reverse_response` 모양이다).
    fn invalid_frame(conn: &str, frame: &Map<String, Value>, message: &str) -> Value {
        let text = |key: &str| frame.get(key).and_then(Value::as_str).unwrap_or("").to_string();
        json!({"type": "reverse_response", "id": text("id"), "connectionId": conn, "leaseId": text("leaseId"), "ok": false,
               "error": {"code": "invalid_reverse_frame", "message": message}})
    }

    fn replay(&self, frame: &Map<String, Value>) -> Result<Value, String> {
        let id = frame.get("id").and_then(Value::as_str).ok_or("id must be a string.")?;
        let whole = |key: &str, default: u64| match frame.get(key) {
            None => Ok(default),
            Some(v) => v.as_u64().ok_or(format!("{key} must be a non-negative integer.")),
        };
        let generation = whole("sinceGeneration", self.ring.generation)?;
        let since_seq = whole("sinceSeq", 0)?;
        let (events, gap) = self.ring.replay(since_seq, generation);
        let mut result = object(json!({"type": "event_replay_result", "id": id, "ok": true, "events": events}));
        if let Some(gap) = gap {
            result.insert("gap".into(), gap);
        }
        result.insert("generation".into(), json!(self.ring.generation));
        result.insert("lastSeq".into(), json!(self.ring.seq));
        Ok(Value::Object(result))
    }

    fn control(&mut self, conn: &str, id: &str, frame: &Map<String, Value>) {
        let operation = frame.get("operation").and_then(Value::as_str).unwrap_or("undefined");
        let input = frame.get("input").and_then(Value::as_object);
        if self.defers(operation) {
            self.meta.deferred.push((conn.to_string(), id.to_string(), frame.clone()));
            return;
        }
        if self.controls_control(conn, id, operation, frame) {
            return;
        }
        if let Some(refusal) = self.check_live_session_refusal(id, operation) {
            return self.send(conn, &refusal);
        }
        match operation {
            "turn.prompt" => {
                // 원본 차례: 글·이미지 검사(`validateRequiredPromptText`) → 교환(`redeem`) → 기록.
                let images_field = input.and_then(|i| i.get("images"));
                let staged_field = input.and_then(|i| i.get("stagedImages"));
                let text = input.and_then(|i| i.get("text")).and_then(Value::as_str);
                if let Some((code, message)) = host_image::validate_prompt(text, images_field, staged_field) {
                    return self.send(conn, &control_err(id, code, &message));
                }
                let text = text.unwrap_or("");
                let blocks = match staged_field {
                    Some(staged) => match self.images.redeem(conn, staged) {
                        Ok(redeemed) => {
                            // 원본은 프롬프트가 끝날 때까지 예산을 쥔다. 여기서는 메시지가 만들어지면 곧 돌려준다.
                            self.images.release(redeemed.hold);
                            redeemed.images
                        }
                        Err((code, message)) => return self.send(conn, &control_err(id, code, &message)),
                    },
                    None => host_image::normalize_direct(images_field),
                };
                let blocks: Vec<ImageContent> = blocks.into_iter().map(|(data, mime_type)| ImageContent { data, mime_type }).collect();
                let client_ref = input.and_then(|i| i.get("clientRef")).and_then(Value::as_str).map(str::to_string);
                let record = self.new_record(client_ref);
                let (cmd_id, turn_id, cref) = (
                    self.records[record].command_id.clone(),
                    self.records[record].turn_id.clone(),
                    self.records[record].client_ref.clone(),
                );
                self.controls.preflight.admitted("prompt", cref.as_deref(), &cmd_id, &turn_id);
                let message = user_message(text.to_string(), blocks);
                let Some(active) = self.active.as_mut() else {
                    return self.queue.push_back(Pending { conn: conn.to_string(), request_id: id.to_string(), message, record: Some(record), responded: false, volatile: true });
                };
                // 실행이 도는 중이면 그 실행에 넣고 바로 받아들였다고 답한다(실측: 응답이 곧장 오고 `turn_start`가 없다).
                // 줄에 follow-up이 먼저 서 있으면 steer를 앞지르지 않도록 follow-up 줄로 간다(원본 `followUpAheadAtReservation`).
                let mut steer = lock(&self.steer);
                if steer.follow.is_empty() {
                    active.waiting.push((conn.to_string(), record));
                    steer.push_steer(message, Some(record));
                } else {
                    active.follow_waiting.push((conn.to_string(), record));
                    steer.push_follow_from(conn, message, Some(record));
                }
                drop(steer);
                if let Some(result) = self.accepted_result(record) {
                    self.send(conn, &control_ok(id, result));
                }
            }
            "skill.invoke" => self.invoke_skill(conn, id, input),
            "turn.image.begin" | "turn.image.append" | "turn.image.finish" | "turn.image.discard" => {
                // 원본 dispatch: 입력이 객체가 아니면 저장소에 닿기 전에 거절한다.
                let Some(input) = input else {
                    return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
                };
                let value = Value::Object(input.clone());
                let result = match operation {
                    "turn.image.begin" => self.images.begin(conn, &value),
                    "turn.image.append" => self.images.append(conn, &value),
                    "turn.image.finish" => self.images.finish(conn, &value),
                    _ => self.images.discard(conn, &value),
                };
                match result {
                    Ok(result) => self.send(conn, &control_ok(id, result)),
                    Err((code, message)) => self.send(conn, &control_err(id, code, &message)),
                }
            }
            "turn.steer" => {
                // 원본 차례: 예약된 머리 검사(dispatch) → 글 검사 → clientRef 정리.
                let raw_ref = input.and_then(|i| i.get("clientRef")).and_then(Value::as_str);
                if raw_ref.is_some_and(|r| r.trim().starts_with(ABORT_AND_PROMPT_PREFIX)) {
                    return self.send(conn, &control_err(id, "invalid_input", "The abort-and-prompt: clientRef prefix is reserved for fallback steers."));
                }
                let text = input.and_then(|i| i.get("text")).and_then(Value::as_str).unwrap_or("");
                if text.trim().is_empty() {
                    return self.send(conn, &control_err(id, "invalid_input", "Prompt must not be empty."));
                }
                let client_ref = match raw_ref {
                    None => None,
                    Some(r) if r.trim().is_empty() || r.trim().encode_utf16().count() > CLIENT_REF_MAX => {
                        return self.send(conn, &control_err(id, "invalid_input", "clientRef must be a non-empty string of at most 128 characters."));
                    }
                    Some(r) => Some(r.trim().to_string()),
                };
                if let Some(previous) = client_ref.as_ref().and_then(|r| self.steer_results.get(r)) {
                    return self.send(conn, &control_ok(id, previous.clone()));
                }
                // steer는 기록을 남기지 않는다(`turn.result`가 모른다). 상관 id는 응답에만 있다.
                let mut result = object(json!({"accepted": true, "commandId": uuid::Uuid::new_v4().to_string(), "turnId": uuid::Uuid::new_v4().to_string()}));
                if let Some(r) = &client_ref {
                    result.insert("clientRef".into(), json!(r));
                    result.insert("status".into(), json!("accepted"));
                    result.insert("acceptedAt".into(), json!(now_ms()));
                }
                let result = Value::Object(result);
                if let Some(r) = client_ref {
                    self.steer_results.insert(r, result.clone());
                }
                let message = user_message(text.to_string(), Vec::new());
                // 도는 실행에 끼워 넣는 steer는 원본이 접수를 기록하느라 기다려, 같이 온 다른 제어의 응답이 먼저 나간다(실측).
                if self.active.is_some() {
                    self.send_late(conn, &control_ok(id, result));
                } else {
                    self.send(conn, &control_ok(id, result));
                }
                if self.active.is_some() {
                    lock(&self.steer).push_steer(message, None);
                } else if !self.flow.ready {
                    // 한 번도 돌지 않은 세션에서는 실행을 열지 않고 다음 프롬프트까지 follow-up 줄에서 기다린다(원본 `#queueSteer`).
                    lock(&self.steer).push_follow(message, None);
                } else {
                    // 쉴 때 받은 steer도 순번을 쓴다(실측).
                    lock(&self.steer).next_seq();
                    self.queue.push_back(Pending { conn: conn.to_string(), request_id: String::new(), message, record: None, responded: true, volatile: false });
                }
            }
            "turn.follow_up" => {
                let text = input.and_then(|i| i.get("text")).and_then(Value::as_str).unwrap_or("");
                if text.trim().is_empty() {
                    return self.send(conn, &control_err(id, "invalid_input", "Prompt must not be empty."));
                }
                let record = self.new_record(None);
                let message = user_message(text.to_string(), Vec::new());
                // follow-up은 실행 안에서 바로 시작하지 않으므로 응답이 늘 먼저다(실측: 쉴 때도 `turn_start`보다 앞선다).
                if let Some(result) = self.accepted_result(record) {
                    self.send(conn, &control_ok(id, result));
                }
                match self.active.as_mut() {
                    Some(active) => {
                        active.follow_waiting.push((conn.to_string(), record));
                        lock(&self.steer).push_follow(message, Some(record));
                    }
                    None if !self.flow.ready => lock(&self.steer).push_follow_from(conn, message, Some(record)),
                    None => {
                        lock(&self.steer).next_seq();
                        self.queue.push_back(Pending { conn: conn.to_string(), request_id: id.to_string(), message, record: Some(record), responded: true, volatile: false });
                    }
                }
            }
            "model.set" => {
                // 원본은 `id`가 문자열이 아니면 나누다 던지고, 그것은 분류 없는 실패가 된다.
                let Some(wanted) = input.and_then(|i| i.get("id")).and_then(Value::as_str) else {
                    return self.send(conn, &control_err(id, "internal", "Control operation failed."));
                };
                let found = match wanted.split_once('/') {
                    Some((provider, model)) => self.registry.find(provider, model),
                    None => self.registry.all().iter().find(|m| m.id == wanted),
                };
                let Some(model) = found.cloned() else {
                    return self.send(conn, &control_err(id, "invalid_input", &format!("Model {wanted} was not found.")));
                };
                self.meta.model = Some((model.provider.clone(), model.id.clone()));
                // `thinkingLevel`을 함께 주면 새 모델에 맞춘 단계로 바꾸고, 받은 글을 그대로 체인 항목에 붙인다(실측: "bogus"도 `:bogus`).
                match input.and_then(|i| i.get("thinkingLevel")).and_then(Value::as_str) {
                    Some(raw) => {
                        let resolved = meta::resolve_thinking(Some(&model), raw);
                        let changed = resolved != self.meta.thinking;
                        self.meta.thinking = resolved.clone();
                        self.runtime_ops.push(RuntimeOp::SetModelLevel(Box::new(model), raw.to_string(), resolved, changed));
                    }
                    None => self.runtime_ops.push(RuntimeOp::SetModel(Box::new(model))),
                }
                self.send(conn, &control_ok(id, json!({"changed": true})));
            }
            "model.profile.set" => {
                // 원본 `setDefaultModelProfileForControl`: 이름이 문자열이 아니면 검사 전에 던지고 분류 없는 실패가 된다.
                // 이름이 빠졌을 때는 레지스트리 오류 검사(`validateModelProfileName` 첫 줄)가 먼저 걸린다(실측: `{}` → `invalid_input`, `{"id":5}` → 분류 없는 실패).
                let Some(wanted) = input.and_then(|i| i.get("id")).and_then(Value::as_str) else {
                    if input.and_then(|i| i.get("id")).is_none_or(Value::is_null) && self.registry.preset_registry().error.is_some() {
                        return self.send(conn, &control_err(id, "invalid_input", crate::host_profiles::REGISTRY_ERROR_MESSAGE));
                    }
                    return self.send(conn, &control_err(id, "internal", "Control operation failed."));
                };
                match crate::host_profiles::pick(&self.registry, wanted, &|m, level| meta::resolve_thinking(Some(m), level)) {
                    crate::host_profiles::Pick::Unknown(message) => self.send(conn, &control_err(id, "invalid_input", &message)),
                    crate::host_profiles::Pick::Unusable => self.send(conn, &control_err(id, "internal", "Control operation failed.")),
                    crate::host_profiles::Pick::Ready(ready) => {
                        let ready = *ready;
                        // 원본 `commitPreparedProfileModelSelection`: 사고 단계는 선택자의 단계 → 모델 기본 → 이전 단계 차례로 정해 모델에 맞춘다.
                        let wanted_level = ready.level.clone().or_else(|| ready.model.thinking.as_ref().and_then(|t| t.default_level.clone())).or_else(|| self.meta.thinking.clone());
                        let resolved = wanted_level.as_deref().and_then(|l| meta::resolve_thinking(Some(&ready.model), l));
                        self.meta.model = Some((ready.model.provider.clone(), ready.model.id.clone()));
                        self.meta.thinking = resolved.clone();
                        self.runtime_ops.push(RuntimeOp::SetProfile(Box::new(ready.model), ready.chain, ready.id, resolved, ready.roles));
                        self.send(conn, &control_ok(id, json!(true)));
                    }
                }
            }
            "thinking.set" => {
                // 원본(0.20.0)은 단계를 검사하지 않고 받은 값을 그대로 적는다(실측: "bogus"도 `changed:true`).
                let level = js_string(input.and_then(|i| i.get("level")));
                self.meta.thinking = meta::resolve_thinking(self.current_model(), &level);
                self.runtime_ops.push(RuntimeOp::SetThinking(level));
                self.send(conn, &control_ok(id, json!({"changed": true})));
            }
            "session.rename" => {
                let name = sanitize_name(&js_string(input.and_then(|i| i.get("name"))));
                let renamed = !name.is_empty();
                if renamed {
                    self.title = Some(name.clone());
                    match self.renames.as_ref().filter(|_| self.active.is_some()) {
                        Some(tx) if tx.send(name.clone()).is_ok() => {}
                        _ => self.runtime_ops.push(RuntimeOp::Rename(name)),
                    }
                }
                self.send(conn, &control_ok(id, json!({"renamed": renamed})));
            }
            // 일반·terminal 중단(`host_abort.rs`).
            "turn.abort" => self.turn_abort(conn, id, frame),
            "ask.answer" => {
                // 원본 dispatch(`control/dispatch.ts` 546–547, 297–305): 객체 검사 → id·answer 검사 → `answerPendingAsk`
                // (`tools/pending-asks.ts` 70–77)는 대기 중인 질문을 먼저 찾아 없으면 `stale_request`. answer 모양 검사는 그 뒤라
                // 질문이 없는 여기서는 닿지 않는다.
                let Some(input) = input else {
                    return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
                };
                let id_ok = input.get("id").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty());
                // 재구현 확장: `{id, outcome:"cancelled"}`는 원격 답 쪽이 질문을 답 없이 닫는 것이다(`ask.rs`의 `cancel`).
                if input.len() == 2 && id_ok && input.get("outcome") == Some(&json!("cancelled")) {
                    return match self.asks.cancel(&js_string(input.get("id"))) {
                        Ok(result) => self.send(conn, &control_ok(id, result)),
                        Err(e) => self.send(conn, &control_err(id, e.code, &e.message)),
                    };
                }
                // `{id, outcome:"failed", message}`: 답을 구하다 실패해 질문을 오류로 닫는다(`ask.rs`의 `fail`).
                if input.len() == 3 && id_ok && input.get("outcome") == Some(&json!("failed")) && input.get("message").is_some_and(Value::is_string) {
                    return match self.asks.fail(&js_string(input.get("id")), &js_string(input.get("message"))) {
                        Ok(result) => self.send(conn, &control_ok(id, result)),
                        Err(e) => self.send(conn, &control_err(id, e.code, &e.message)),
                    };
                }
                if input.keys().any(|k| k != "id" && k != "answer") || !id_ok || !input.contains_key("answer") {
                    return self.send(conn, &control_err(id, "invalid_input", "ask.answer requires exactly id and answer."));
                }
                let ask_id = js_string(input.get("id"));
                let answer = input.get("answer").cloned().unwrap_or(Value::Null);
                match self.asks.answer(&ask_id, &answer) {
                    Ok(result) => self.send(conn, &control_ok(id, result)),
                    Err(e) => self.send(conn, &control_err(id, e.code, &e.message)),
                }
            }
            // 원본 `sdk/bus/index.ts`의 `answerGate`·`approvePlan`(게이트 저장소가 있는 브로커 호스트만 설치한다; `ask.rs`의 `gates`).
            gate_op @ ("workflow.gate_answer" | "workflow.plan_approve") if self.asks.gates().is_some() => {
                let Some(input) = input else {
                    return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
                };
                let plan = gate_op == "workflow.plan_approve";
                let answer = input.get(if plan { "choice" } else { "response" }).cloned().unwrap_or(Value::Null);
                let key = frame.get("idempotencyKey").and_then(Value::as_str);
                let result = self.asks.gates().map(|g| g.answer(plan, &js_string(input.get("id")), &answer, input.get("expectedSessionId"), key));
                match result {
                    Some(Ok(resolution)) => self.send(conn, &control_ok(id, resolution)),
                    // 원본 `errorResponse`: 연산 오류표·공용 코드에 있는 코드만 그대로 나가고, 그 밖의 오류는 `internal`로 가려진다.
                    Some(Err(e)) if matches!(e.code, "resource_gone" | "idempotency_conflict" | "terminal_uncertain") => self.send(conn, &control_err(id, e.code, &e.message)),
                    _ => self.send(conn, &control_err(id, "internal", "Control operation failed.")),
                }
            }
            "session.cwd.move" => {
                // 원본 `moveCwd` → `sdkControl("session.cwd.move")`(`modes/runtime-init.ts` 458–460)는 `moveTo(String(input.path))`를
                // 부르고 `{moved:true, cwd: sessionManager.getCwd()}`를 낸다. 어떤 실패든 dispatch의 `errorResponse`가
                // `internal` "Control operation failed."로 바꾼다(실측: 없는 경로 → ENOENT).
                let Some(input) = input else {
                    return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
                };
                match self.resolve_cwd_move(&js_string(input.get("path"))) {
                    Ok(target) => {
                        let target = target.to_string_lossy().into_owned();
                        // `resolvedCwd === this.cwd`이면 아무것도 옮기지 않고 돌아온다.
                        if target != self.session_cwd {
                            self.runtime_ops.push(RuntimeOp::MoveCwd(PathBuf::from(&target)));
                            self.session_cwd = target;
                        }
                        let cwd = self.session_cwd.clone();
                        self.send(conn, &control_ok(id, json!({"moved": true, "cwd": cwd})));
                    }
                    Err(_) => self.send(conn, &control_err(id, "internal", "Control operation failed.")),
                }
            }
            "session.export_html" => {
                // 원본 dispatch(`control/dispatch.ts` 369)는 입력을 보지 않고 `surface.exportHtml()`을 부른다. 쓰기는 실행기가 쉴 때 한다.
                self.exports.push((conn.to_string(), id.to_string()));
            }
            "mode.goal.operate" => {
                // 원본 dispatch(`control/dispatch.ts` 325): 입력이 객체여야 하고 `operateGoal(op, objective)`가 한다. 오류는 모두
                // `invalid_input`에 원본 문구 그대로(`agent-session.ts` 15457). 돌려줄 값이 없으면 `result` 칸이 없다.
                let Some(input) = input else {
                    return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
                };
                match self.goal.operate(input.get("op"), input.get("objective")) {
                    Ok(Some(result)) => self.send(conn, &control_ok(id, result)),
                    Ok(None) => self.send(conn, &json!({"type": "control_response", "id": id, "ok": true})),
                    Err(message) => self.send(conn, &control_err(id, "invalid_input", &message)),
                }
            }
            "mode.plan.set" => {
                // 원본 dispatch: `surface.setPlanMode(input.on as boolean)` → `setSdkPlanMode`(`agent-session.ts` 15427): 불리언이 아니면
                // `invalid_input`. 핸들러(`interactive-mode.ts` 614): 목표 모드가 켜져 있거나 멈춘 채면 켜기를 `conflict`로 거절하는데,
                // 호스트 응답은 공유 오류 코드 밖이라 `internal` "Control operation failed."로 나간다(실측).
                let Some(input) = input else {
                    return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
                };
                let Some(on) = input.get("on").and_then(Value::as_bool) else {
                    return self.send(conn, &control_err(id, "invalid_input", "mode.plan.set requires a boolean on value."));
                };
                if !on {
                    // 끄기는 도는 실행을 끊는다(`exit()`의 `session.abort`). 응답에는 `result` 칸이 없다.
                    if self.plan.exit() {
                        self.runtime_ops.push(RuntimeOp::PlanModelExit);
                        if let Some(active) = &self.active {
                            active.cancel.cancel();
                        }
                    }
                    return self.send(conn, &json!({"type": "control_response", "id": id, "ok": true}));
                }
                let goal_held = self.goal.state().is_some_and(|g| g.enabled || g.goal.status == GoalStatus::Paused);
                if goal_held {
                    return self.send(conn, &control_err(id, "internal", "Control operation failed."));
                }
                let entered = self.plan.enter();
                if entered {
                    self.runtime_ops.push(RuntimeOp::PlanModelEnter);
                }
                if entered
                    && self.active.is_some()
                    && let Some(text) = self.plan.context_for_steer()
                {
                    // 실행 중에 켜면 컨텍스트를 steer로 보낸다(`sendPlanModeContext({deliverAs: "steer"})`).
                    let message = Message::User(UserMessage { provider_payload: None, content: UserContent::Blocks(vec![UserContentBlock::text(text)]), synthetic: None, custom: None, attribution: Some("agent".into()), timestamp: now_ms() });
                    lock(&self.steer).push_hidden(message);
                }
                self.send(conn, &control_ok(id, self.plan.state_json().unwrap_or(Value::Null)));
            }
            "permission_mode.set" | "permission.channel.set" | "permission.respond" => {
                // 원본 dispatch(`control/dispatch.ts` 339–346): 입력이 객체여야 하고, 검사와 동작은 `external-permissions.ts`·
                // `modes/runtime-init.ts` 321이 한다. 호스트 스레드에서 바로 처리해 도는 도구가 곧장 답을 받는다.
                let Some(input) = input else {
                    return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
                };
                let result = match operation {
                    "permission_mode.set" => self.permissions.set_mode(input.get("mode")),
                    "permission.channel.set" => self.permissions.configure_channel(input),
                    _ => self.permissions.respond(&Value::Object(input.clone())),
                };
                match result {
                    Ok(result) => self.send(conn, &control_ok(id, result)),
                    Err(e) => self.send(conn, &control_err(id, e.code, &e.message)),
                }
            }
            "bash.execute" | "bash.abort" => self.bash_control(conn, id, operation, input),
            flow_op if flow::CONTROLS.contains(&flow_op) => self.flow_control(conn, id, flow_op, frame),
            meta_op if meta::CONTROLS.contains(&meta_op) => self.meta_control(conn, id, meta_op, frame),
            known if is_known_control(known) => {
                self.send(conn, &control_err(id, "operation_not_session_owned", &format!("{known} is not installed for this session.")));
            }
            unknown => self.send(conn, &control_err(id, "unknown_operation", &format!("Unknown control operation: {unknown}."))),
        }
    }

    /// 원본 `dispatch`의 직렬 사슬에 태워야 하는 순서 있는 제어를 도는 실행이 쉴 때까지 미뤄야 하는가. 실행 중의 `model.set`이
    /// 사슬을 막고(`withSdkControlMutation`), 이미 막혀 있으면 뒤의 순서 있는 제어가 줄을 선다. 사슬을 타지 않는 것(`turn.abort`·
    /// `turn.steer`·`ask.answer`(`#7757`)·`retry.now`·`fast_lane` 연산·`session.new`·`queue.message.move`·허락 제어)은 늘 바로 간다.
    fn defers(&self, operation: &str) -> bool {
        if self.active.is_none() || !is_known_control(operation) {
            return false;
        }
        // 프로필 선택은 직렬 사슬은 아니지만 `waitForIdle`을 먼저 기다려, 도는 실행이 끝난 뒤에 적용하고 응답한다(실측 p16).
        if operation == "model.profile.set" {
            return true;
        }
        let unchained = matches!(
            operation,
            "turn.abort"
                | "turn.steer"
                | "ask.answer"
                | "retry.now"
                | "bash.execute"
                | "bash.abort"
                | "bash.background"
                | "btw.ask"
                | "session.new"
                | "queue.message.move"
                | "permission.channel.set"
                | "permission.respond"
        ) || gjc_sdk::protocol::is_fast_lane_control(operation);
        !unchained && (operation == "model.set" || !self.meta.deferred.is_empty())
    }

    /// 실행이 끝났다: 미룬 제어를 들어온 차례대로 처리한다(처리 중 실행이 열리면 나머지는 다시 미룬다).
    fn drain_deferred(&mut self) {
        for (conn, id, frame) in std::mem::take(&mut self.meta.deferred) {
            self.control(&conn, &id, &frame);
        }
    }

    /// 받아들인 프롬프트의 기록을 새로 만든다.
    fn new_record(&mut self, client_ref: Option<String>) -> usize {
        self.records.push(Record {
            kind: "prompt",
            accepted_extra: Map::new(),
            command_id: uuid::Uuid::new_v4().to_string(),
            turn_id: uuid::Uuid::new_v4().to_string(),
            client_ref,
            status: Status::Accepted,
            accepted_at: now_ms(),
            started_at: None,
            terminal_at: None,
            receipt: "absent",
            outcome: None,
            content: None,
            error: None,
        });
        self.records.len() - 1
    }

    /// 조회 한 쪽(원본 `#page`): 판 번호는 자원의 내용이 바뀔 때만 오른다.
    fn page(&mut self, id: &str, resource: &'static str, items: Value) -> Value {
        self.meta.snaps.create(resource, "default", snapshots::payload_of(resource, &items));
        let entry = self.revisions.entry(resource).or_insert((0, Value::Null));
        if entry.1 != items {
            entry.0 += 1;
            entry.1 = items.clone();
        }
        json!({"type": "query_response", "id": id, "ok": true, "page": {"items": items, "complete": true, "revision": entry.0.to_string()}})
    }

    fn usage_value(&self) -> Value {
        let [input, output, cache_read, cache_write, premium, cost] = self.usage.map(js_number);
        json!({"input": input, "output": output, "cacheRead": cache_read, "cacheWrite": cache_write, "premiumRequests": premium, "cost": cost})
    }

    fn query(&mut self, id: &str, frame: &Map<String, Value>) -> Value {
        let name = frame.get("query").and_then(Value::as_str).unwrap_or("undefined");
        let empty = Map::new();
        let input = frame.get("input").and_then(Value::as_object).unwrap_or(&empty);
        match name {
            "turn.result" | "Q26" => self.turn_result(id, frame, input),
            "turn.prompt_status" => {
                if input.get("kind").is_some_and(|k| k.as_str() != Some("prompt")) {
                    return query_err(id, "invalid_request", "turn.prompt_status only accepts prompt selectors.");
                }
                let mut with_kind = input.clone();
                with_kind.insert("kind".into(), json!("prompt"));
                self.turn_result(id, frame, &with_kind)
            }
            "session.last_assistant" | "Q17" => {
                let items = json!([self.last_assistant]);
                self.page(id, "lastAssistant", items)
            }
            "turn.steer_status" | "Q31" => self.steer_status(id, frame),
            "usage.get" | "Q09" => {
                let items = json!([self.usage_value()]);
                self.page(id, "usage", items)
            }
            "session.stats" | "Q15" => {
                let items = json!([self.usage_value()]);
                self.page(id, "stats", items)
            }
            "session.metadata" | "Q14" => {
                let mut metadata = object(json!({"sessionId": self.session_id}));
                if let Some(title) = &self.title {
                    metadata.insert("name".into(), json!(title));
                }
                metadata.insert("cwd".into(), json!(self.cwd));
                metadata.insert("kind".into(), json!("main"));
                self.page(id, "metadata", json!([metadata]))
            }
            "runtime.jobs.list" | "Q25" | "diff.list_files" | "Q06" | "ask.requests.list" | "Q34" | "permission.requests.list" | "Q33" | "queue.messages.list" | "Q21" | "context.get" | "Q03" => {
                self.listing_query(id, frame, name)
            }
            meta_query if meta::owns_query(meta_query, self.meta.broker) => self.meta_query(id, frame, meta_query),
            other => {
                if let Some(resp) = self.controls_query(id, frame, other) {
                    return resp;
                }
                query_err(id, "operation_not_session_owned", &format!("{other} is not installed for this session."))
            }
        }
    }

    /// 원본 `QueryHandlers.dispatch`(`query/handlers.ts` 252–312)의 앞 검사와 `#pageSource` 중 이 호스트가 내는 조회 셋:
    /// 빈 `cursor` → `checkpointToken`(Q01·Q30만 허용) → Q34의 빈 입력 검사 → 커서 소비 → 스냅샷.
    fn listing_query(&mut self, id: &str, frame: &Map<String, Value>, name: &str) -> Value {
        let ask = matches!(name, "ask.requests.list" | "Q34");
        let permission = matches!(name, "permission.requests.list" | "Q33");
        // 원본 `session-runtime.ts` 7985: 권한 조회의 입력이 있는데 객체가 아니면 핸들러 앞에서 거절한다.
        if permission && frame.get("input").is_some_and(|i| i.as_object().is_none()) {
            return query_err(id, "invalid_input", "Permission query input must be an empty object.");
        }
        // 원본 `session-runtime.ts` 7985–7999: 입력이 있는데 객체가 아니면(null·배열 포함) 핸들러 앞에서 이 문구로 거절한다.
        if ask && frame.get("input").is_some_and(|i| i.as_object().is_none()) {
            return query_err(id, "invalid_input", "Ask query input must be an empty object.");
        }
        let cursor = frame.get("cursor");
        if cursor.and_then(Value::as_str) == Some("") {
            return query_err(id, "invalid_input", "cursor must be a non-empty string");
        }
        if let Some(token) = frame.get("input").and_then(Value::as_object).and_then(|i| i.get("checkpointToken")) {
            if token.as_str().is_none_or(|t| t.trim().is_empty()) {
                return query_err(id, "invalid_input", "checkpointToken must be a non-empty string");
            }
            return query_err(id, "invalid_input", "checkpointToken is only supported on transcript.list and session.checkpoint");
        }
        if ask && frame.get("input").is_some_and(|i| i.as_object().is_none_or(|o| !o.is_empty())) {
            return query_err(id, "invalid_input", "ask.requests.list accepts only empty input.");
        }
        if permission && cursor.is_some_and(Value::is_string) {
            return query_err(id, "invalid_input", "Permission requests do not support cursors.");
        }
        // 이 호스트는 커서를 내준 적이 없으므로 받은 커서는 서명 검사(`CursorRegistry.consume`)에서 떨어진다.
        match cursor {
            Some(Value::String(_)) => return query_err(id, "invalid_cursor", "invalid_cursor"),
            Some(_) => return query_err(id, "invalid_request", "checkpointToken must be a non-empty string."),
            None => {}
        }
        if permission {
            // 원본 `QueryHandlers.dispatch` Q33: 판 번호 없이 `{id, ok, result}`로 낸다.
            return match self.permissions.list(frame.get("input")) {
                Ok(result) => json!({"type": "query_response", "id": id, "ok": true, "result": result}),
                Err(e) => query_err(id, e.code, &e.message),
            };
        }
        match name {
            // 원본 `AgentSession.getJobs`가 만드는 빈 상태(`async/job-manager.ts` 2997–3030: 키 차례 queued, delivering,
            // [nextRetryAt: 없으면 빠짐], pendingJobIds, deadLettered). 이 호스트에는 백그라운드 작업이 없다.
            "runtime.jobs.list" | "Q25" => {
                let snapshot = self.flow.hub.snapshot();
                self.page(id, "jobs", json!([snapshot]))
            }
            "queue.messages.list" | "Q21" => {
                let items = self.queue_items();
                self.page(id, "queue", items)
            }
            "context.get" | "Q03" => {
                let items = json!([self.context_item()]);
                self.page(id, "context", items)
            }
            // 원본 `listPendingAsks`.
            "ask.requests.list" | "Q34" => {
                let items = Value::Array(self.asks.list());
                self.page(id, "askRequests", items)
            }
            _ => self.diff_files_query(id),
        }
    }

    /// `diff.*` 조회: 실행기와 같은 스레드에서 git을 돌리면 화면이 멈춘다(설계 F-3). 런타임이 있으면 워커로 넘기고 `Value::Null`로 늦게 답함을 알린다.
    pub(super) fn diff_files_query(&mut self, id: &str) -> Value {
        if let (Some(tx), Ok(handle)) = (self.meta.bash.tx.clone(), tokio::runtime::Handle::try_current()) {
            let (conn, request, cwd) = (self.meta.conn.clone(), id.to_string(), self.cwd.clone());
            handle.spawn_blocking(move || {
                let _ = tx.send(Incoming::Diff { conn, id: request, result: git_diff_files(&cwd) });
            });
            return Value::Null;
        }
        match git_diff_files(&self.cwd) {
            Ok(files) => self.page(id, "diff", files),
            Err((code, message)) => query_err(id, code, &message),
        }
    }

    /// 원본 `SessionManager.moveTo`의 경로 검사(12764–12830): 지금 cwd가 폴더여야 하고, 새 경로는 프로세스 cwd 기준 절대 경로로
    /// 풀어(`path.resolve`) 심볼릭 링크를 따라간(`realpath`) 폴더여야 한다. 원본은 세션의 cwd가 아니라 프로세스 cwd로 푼다.
    fn resolve_cwd_move(&self, raw: &str) -> Result<PathBuf, String> {
        if !Path::new(&self.session_cwd).is_dir() {
            return Err(format!("Current cwd is not a directory: {}", self.session_cwd));
        }
        let mut absolute = std::env::current_dir().map_err(|e| e.to_string())?;
        absolute.push(raw);
        // `path.resolve`는 `.`·`..`를 글자로 먼저 접는다(심볼릭 링크를 따라가기 전).
        let mut folded = PathBuf::new();
        for part in absolute.components() {
            match part {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    folded.pop();
                }
                other => folded.push(other.as_os_str()),
            }
        }
        let real = std::fs::canonicalize(&folded).map_err(|e| e.to_string())?;
        if !real.is_dir() {
            return Err(format!("Refusing to rescope: target is not a directory: {}", real.display()));
        }
        Ok(real)
    }

    /// 원본 `#turnResult`와 `lookup`.
    fn turn_result(&self, id: &str, frame: &Map<String, Value>, input: &Map<String, Value>) -> Value {
        let kind = input.get("kind").and_then(Value::as_str);
        let client_ref = input.get("clientRef").and_then(Value::as_str).map(str::trim);
        let pair = match (input.get("commandId").and_then(Value::as_str), input.get("turnId").and_then(Value::as_str)) {
            (Some(command), Some(turn)) => Some((command, turn)),
            _ => None,
        };
        let allowed = input.keys().all(|k| matches!(k.as_str(), "kind" | "clientRef" | "commandId" | "turnId"));
        let client_ok = client_ref.is_none_or(|r| !r.is_empty() && r.encode_utf16().count() <= CLIENT_REF_MAX && input.len() == 2);
        let pair_ok = pair.is_none_or(|(command, turn)| !command.is_empty() && !turn.is_empty() && input.len() == 3);
        if !matches!(kind, Some("prompt" | "skill")) || client_ref.is_some() == pair.is_some() || !allowed || !client_ok || !pair_ok {
            return query_err(id, "invalid_request", "turn.result requires kind and exactly one selector");
        }
        if frame.contains_key("cursor") {
            return query_err(id, "invalid_request", "turn.result does not support cursors.");
        }
        let found = self.records.iter().find(|r| {
            kind == Some(r.kind)
                && match (client_ref, pair) {
                    (Some(wanted), _) => r.client_ref.as_deref() == Some(wanted),
                    (None, Some((command, turn))) => r.command_id == command && r.turn_id == turn,
                    (None, None) => false,
                }
        });
        let Some(record) = found else {
            if let Some(kind_str) = kind
                && let Some(preflight) = self.controls.preflight.lookup(kind_str, client_ref, pair)
            {
                return json!({"type": "query_response", "id": id, "ok": true, "result": preflight});
            }
            return json!({"type": "query_response", "id": id, "ok": true, "result": {"status": "unknown", "receiptState": "unknown"}});
        };
        let mut result = object(json!({"kind": kind, "status": record.status.as_str()}));
        let identity = |result: &mut Map<String, Value>| {
            result.insert("commandId".into(), json!(record.command_id));
            result.insert("turnId".into(), json!(record.turn_id));
            if let Some(client_ref) = &record.client_ref {
                result.insert("clientRef".into(), json!(client_ref));
            }
            result.insert("acceptedAt".into(), json!(record.accepted_at));
        };
        match record.status {
            Status::Accepted | Status::InFlight => {
                result.insert("receiptState".into(), json!("absent"));
                identity(&mut result);
                if record.status == Status::InFlight {
                    result.insert("startedAt".into(), json!(record.started_at));
                }
            }
            Status::TerminalOk | Status::Failed => {
                identity(&mut result);
                if let Some(started) = record.started_at {
                    result.insert("startedAt".into(), json!(started));
                }
                result.insert("terminalAt".into(), json!(record.terminal_at));
                result.insert("receiptState".into(), json!(record.receipt));
                for (key, value) in [("outcome", &record.outcome), ("content", &record.content), ("error", &record.error)] {
                    if let Some(value) = value {
                        result.insert(key.into(), value.clone());
                    }
                }
            }
        }
        json!({"type": "query_response", "id": id, "ok": true, "result": result})
    }
}

/// 실행기의 이벤트를 호스트의 프레임으로 잇는다.
pub(crate) struct HostPort {
    state: Rc<RefCell<State>>,
    sink: JsonSink,
}

impl Port for HostPort {
    fn begin_run(&mut self, injected: Vec<Value>) {
        self.sink.begin_run(injected);
    }

    fn emit(&mut self, event: &AgentEvent) {
        // 내용을 받을 연결이 없으면 델타마다 JSON을 만들지 않는다(설계 F-4). 두 이벤트는 장부·scope 상태를 바꾸지 않는다.
        if matches!(event, AgentEvent::MessageUpdate { .. } | AgentEvent::ToolExecutionUpdate { .. }) && !self.state.borrow().has_content_listener() {
            return;
        }
        let lines = self.sink.render(event);
        let mut state = self.state.borrow_mut();
        // 도구가 명령을 뒤로 넘겼으면 그 도구의 결과 이벤트보다 먼저 `bash_folded`를 낸다(실측 차례).
        state.pump_jobs();
        match event {
            // 실측 순서: `turn_start`가 먼저 나가고 그 뒤에 `turn.prompt`의 응답이 간다.
            AgentEvent::TurnStart => {
                state.lifecycle("turn_start", json!({}));
                // 원본: 앞 실행의 `agent_end`는 이어가기의 `agent_start`와 첫 `turn_start` 뒤에 나간다(심화 면접 이어가기는 다 끝난 뒤).
                if !state.hold_through {
                    state.flush_held_end();
                }
                state.respond_accepted();
            }
            AgentEvent::MessageEnd { message } => {
                // 원본의 custom 메시지(skill-prompt 등)는 기록 번호(revision)를 올리지 않는다(실측: `parity/out/host/skill-orig.txt`).
                if !matches!(message, Message::User(UserMessage { custom: Some(_), .. }))
                    && matches!(message, Message::User(_) | Message::Developer(_) | Message::Assistant(_) | Message::ToolResult(_))
                {
                    state.revision += 1;
                }
                // 세션 사용량(원본은 엔트리를 붙일 때 더한다).
                if let Some(add) = serde_json::to_value(message).ok().and_then(|v| entry_usage(&v)) {
                    for (sum, n) in state.usage.iter_mut().zip(add) {
                        *sum += n;
                    }
                }
                match message {
                    // 프롬프트가 기록에 들어간 뒤에 `agent_start`가 나간다(실측: `agent_start`의 revision은 사용자 메시지를 센 값이다).
                    // `skill.invoke`가 연 실행은 skill-prompt가 그 실행의 프롬프트다(실측: `agent_start`가 이 메시지 앞에 난다).
                    // 도구가 실행 중에 끼운 skill-prompt에서는 이미 시작했으므로 아무 일도 없다.
                    Message::User(UserMessage { custom: Some(meta), .. })
                        if meta.custom_type == gjc_tools::skill::SKILL_PROMPT_MESSAGE_TYPE =>
                    {
                        if state.active_kind() == Some("skill") && !state.active.as_ref().is_some_and(|a| a.started) {
                            state.start_agent();
                        } else {
                            state.skill_steered = true;
                        }
                    }
                    Message::User(UserMessage { custom: Some(_), .. }) => {}
                    Message::User(_) => state.start_agent(),
                    Message::Assistant(a) => {
                        // 도구 없이 끝난 응답의 `message_end` 다음에 루프가 곧바로 steering을 꺼낸다. 원본은 그 꺼냄이 이 프레임이
                        // 나가기 전에 일어나 줄 맨 앞 프롬프트가 이 응답 프레임부터 받는다(실측: 질문 중 steer 뒤 프롬프트).
                        if a.tool_calls().next().is_none() {
                            state.attach_next_steering();
                        }
                        if let Some(active) = &mut state.active {
                            active.answer = Some(a.clone());
                        }
                        if let Some(text) = assistant_text_lines(a) {
                            state.last_assistant = Some(text);
                        }
                        if let Some(active) = &mut state.active {
                            active.has_activity |= has_activity(a);
                        }
                    }
                    _ => {}
                }
            }
            AgentEvent::TurnEnd { .. } => state.lifecycle("turn_end", json!({})),
            AgentEvent::SteeringTaken { .. } => state.steering_taken(),
            AgentEvent::FollowUpTaken { .. } => state.follow_up_taken(),
            AgentEvent::AgentEnd { messages, .. } => {
                // 사용자 메시지가 기록되기 전에 끝난 실행도 시작은 알린다.
                state.start_agent();
                state.finish(crate::print::last_assistant(messages));
            }
            _ => {}
        }
        for line in lines {
            if line.get("type").and_then(Value::as_str).is_some_and(|kind| STREAMED.contains(&kind)) {
                state.content(line);
            }
        }
        // 클라이언트 위임 요청이 이 도구의 시작 이벤트보다 먼저 나가지 않게 알려 둔다(`host_reverse.rs`의 `after_tool_start`).
        match event {
            AgentEvent::ToolExecutionStart { tool_call_id, .. } => state.reverse.tool_started(tool_call_id),
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => state.reverse.tool_ended(tool_call_id),
            _ => {}
        }
    }

    // 실행 밖의 이벤트(압축 등)는 이 호스트가 전하지 않는다(머리 주석의 미구현 목록).
    fn emit_unscoped(&mut self, _event: &AgentEvent) {}
}

/// endpoint 파일을 쓴다: 폴더 0700, 임시 파일(0600, 새로 만들기) 뒤 rename.
/// 원본 `getDiff`(`session-runtime.ts` 2538–2559): 세션 cwd에서 `git diff --no-ext-diff`(색인과 작업 트리의 차이만; 스테이지된 것·추적
/// 안 되는 파일은 나오지 않는다)를 돌려 `^diff --git `에서 갈라 파일마다 `{id, path, body}`를 낸다. 순서는 git의 출력 그대로다.
/// 오류는 (코드, 문구): Git 작업 트리가 아니면 `not_git_repository`, 출력이 1 MiB를 넘으면 `diff_too_large`, 그 밖은 `internal`.
fn git_diff_files(cwd: &str) -> Result<Value, (&'static str, String)> {
    const MAX_BUFFER: usize = 1024 * 1024;
    let output = std::process::Command::new("git").args(["diff", "--no-ext-diff"]).current_dir(cwd).output().map_err(|e| {
        let detail = if e.kind() == std::io::ErrorKind::NotFound { "spawn git ENOENT".to_string() } else { e.to_string() };
        ("internal", detail)
    })?;
    if output.stdout.len() > MAX_BUFFER {
        return Err(("diff_too_large", "diff exceeds the 1 MiB query limit".into()));
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        let detail = format!("Command failed: git diff --no-ext-diff\n{stderr}");
        if detail.to_lowercase().contains("not a git repository") {
            return Err(("not_git_repository", "diff queries require a Git working tree".into()));
        }
        return Err(("internal", detail));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let items: Vec<Value> = split_diff_sections(&stdout)
        .into_iter()
        .map(|section| {
            let header = section.split('\n').next().unwrap_or("");
            let path = diff_header_path(header).unwrap_or(header);
            json!({"id": path, "path": path, "body": format!("diff --git {section}")})
        })
        .collect();
    Ok(Value::Array(items))
}

/// JS `stdout.split(/^diff --git /m).filter(Boolean)`: 줄 머리의 표지로 가르고 빈 조각은 버린다.
fn split_diff_sections(out: &str) -> Vec<&str> {
    const MARK: &str = "diff --git ";
    let mut pieces = Vec::new();
    let (mut prev, mut from) = (0, 0);
    while let Some(off) = out[from..].find(MARK) {
        let at = from + off;
        if at == 0 || out.as_bytes()[at - 1] == b'\n' {
            pieces.push(&out[prev..at]);
            prev = at + MARK.len();
        }
        from = at + 1;
    }
    pieces.push(&out[prev..]);
    pieces.retain(|p| !p.is_empty());
    pieces
}

/// JS `/a\/(.+?) b\/(.+)$/.exec(header)?.[2]`: 가장 왼쪽의 `a/`에서 시작해 `.+?`가 가장 짧게 잡히는 ` b/` 뒤의 나머지.
fn diff_header_path(header: &str) -> Option<&str> {
    for (start, _) in header.char_indices() {
        let Some(rest) = header[start..].strip_prefix("a/") else { continue };
        for (cut, _) in rest.char_indices().skip(1) {
            if let Some(path) = rest[cut..].strip_prefix(" b/").filter(|p| !p.is_empty()) {
                return Some(path);
            }
        }
    }
    None
}

/// endpoint 파일을 쓴다. 형식은 호스트 형태가 정한다(원본 0.20.0 실측, `GJC_NOTIFY=off`):
/// - 브로커가 띄운 호스트(`broker`): 네이티브 `NotificationServer`가 쓰는 `EndpointRecord`의 pretty JSON — 키 순서 `version·sessionId·pid·host·port·url·token·startedAt·updatedAt·stale`,
///   2칸 들여쓰기, 끝 줄바꿈 없음, `url`은 `ws://127.0.0.1:<port>`(`discovery.rs`의 `write_endpoint`).
/// - 터미널 화면 호스트: TS `createSdkWebSocketTransport`가 쓰는 한 줄 JSON `{version·sessionId·url·token·pid}`, `url`은 `ws://127.0.0.1:<port>/`.
fn write_endpoint(file: &Path, session_id: &str, port: u16, token: &str, broker: bool) -> Result<(), String> {
    let dir = file.parent().ok_or("SDK endpoint path has no parent directory")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("SDK endpoint file publication failed: {e}"))?;
    let body = if broker {
        let now = gjc_core::now_ms();
        let record = json!({
            "version": 1, "sessionId": session_id, "pid": std::process::id(), "host": "127.0.0.1", "port": port,
            "url": endpoint_url(port, true), "token": token, "startedAt": now, "updatedAt": now, "stale": false
        });
        serde_json::to_string_pretty(&record).map_err(|e| format!("SDK endpoint file publication failed: {e}"))?
    } else {
        json!({"version": 1, "sessionId": session_id, "url": endpoint_url(port, false), "token": token, "pid": std::process::id()}).to_string()
    };
    let temp = PathBuf::from(format!("{}.{}.tmp", file.display(), uuid::Uuid::new_v4()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, body.as_bytes()))
        .and_then(|()| std::fs::rename(&temp, file));
    written.map_err(|e| {
        let _ = std::fs::remove_file(&temp);
        format!("SDK endpoint file publication failed: {e}")
    })
}

/// 게시하는 `url`: 브로커 호스트(네이티브 서버)는 `ws://127.0.0.1:<port>`, 터미널 화면 호스트(TS 전송)는 뒤에 `/`가 붙는다.
fn endpoint_url(port: u16, broker: bool) -> String {
    if broker { format!("ws://127.0.0.1:{port}") } else { format!("ws://127.0.0.1:{port}/") }
}

/// 연결 하나: 토큰을 보고 WebSocket으로 올린 뒤, 받은 글 프레임을 호스트로 넘기고 호스트가 준 프레임을 보낸다.
async fn serve_connection(stream: tokio::net::TcpStream, token: String, host: UnboundedSender<Incoming>) {
    // 콜백 모양은 tungstenite가 정한다(오류 쪽이 큰 `ErrorResponse`).
    #[allow(clippy::result_large_err)]
    let check = |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
        let presented = request.uri().query().and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("token=")));
        if presented == Some(token.as_str()) {
            return Ok(response);
        }
        let mut denied = ErrorResponse::new(Some("Unauthorized".to_string()));
        *denied.status_mut() = StatusCode::UNAUTHORIZED;
        Err(denied)
    };
    let Ok(socket) = tokio_tungstenite::accept_hdr_async(stream, check).await else { return };
    let conn = uuid::Uuid::new_v4().to_string();
    let (tx, mut outgoing) = unbounded_channel::<String>();
    if host.send(Incoming::Open { conn: conn.clone(), tx }).is_err() {
        return;
    }
    let (mut sink, mut source) = socket.split();
    loop {
        tokio::select! {
            frame = outgoing.recv() => match frame {
                Some(text) => {
                    if sink.send(WsMessage::text(text)).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            message = source.next() => match message {
                Some(Ok(WsMessage::Text(text))) => {
                    if host.send(Incoming::Text { conn: conn.clone(), text: text.to_string() }).is_err() {
                        break;
                    }
                }
                Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                Some(Ok(_)) => {}
            },
        }
    }
    let _ = host.send(Incoming::Closed { conn });
}

/// SIGINT·SIGTERM 가운데 먼저 오는 것을 기다린다.
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// endpoint 토큰의 바탕이 되는 무작위 24바이트.
fn rand_token_seed() -> Vec<u8> {
    let mut seed = Vec::with_capacity(32);
    seed.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    seed.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    seed.truncate(24);
    seed
}

/// 세션 스킬을 설정·작업 폴더에서 찾는다(`skill.list/state`·`skill.invoke`).
pub(crate) fn discover_skills(paths: &Paths, cwd: &Path) -> Vec<gjc_tools::skill::discovery::LoadedSkill> {
    let settings = Settings::load(paths, cwd);
    let policy = gjc_tools::skill::discovery::SkillPolicy::from_settings(settings.raw(), settings.global_layer());
    gjc_tools::skill::discovery::session_skills(cwd, paths.home(), paths.config_dir_name(), paths.agent_dir(), &policy)
}

/// 응답을 먼저 한 제어를 실행기와 세션 파일에 반영한다(원본 엔트리 모양과 키 차례).
fn apply_runtime_ops(rt: &mut Runtime, ops: Vec<RuntimeOp>, api_key: Option<&str>, registry: &gjc_session::ModelRegistry, paths: &Paths) {
    for op in ops {
        let written = match op {
            RuntimeOp::SetModel(model) => {
                let model_ref = format!("{}/{}", model.provider, model.id);
                rt.cfg.options.api_key = api_key.map(str::to_string).or_else(|| registry.api_key(&model));
                // 원본 `setModelTemporary`: 체인 머리는 `formatModelSelectorValue(ref, model.thinking?.defaultLevel ?? this.thinkingLevel)`.
                // 세션 사고 단계는 마지막 `thinking_level_change`가 남긴 값이고 `inherit`·없음이면 접미사를 붙이지 않는다.
                let level = model.thinking.as_ref().and_then(|t| t.default_level.clone()).or_else(|| {
                    rt.session.as_ref().and_then(|s| {
                        s.entries().iter().rev().find(|e| e.kind == "thinking_level_change").and_then(|e| e.field("thinkingLevel")).and_then(|v| v.as_str()).map(str::to_string)
                    })
                });
                let head = match level.as_deref() {
                    Some(l) if l != "inherit" => format!("{model_ref}:{l}"),
                    _ => model_ref.clone(),
                };
                rt.cfg.model = *model;
                rt.sync_edit_mode_after_model_change();
                rt.session.as_mut().map(|s| {
                    s.append_model_change(&model_ref, Some("default")).and_then(|_| {
                        s.append_raw_entry(
                            "configured_model_chain",
                            vec![
                                ("role", json!("default")),
                                ("entries", json!([head])),
                                ("origin", json!("model_selection")),
                                ("explicitHead", json!(true)),
                                ("cleared", json!(false)),
                            ],
                        )
                    })
                })
            }
            RuntimeOp::PlanModelEnter => {
                let settings = Settings::load(paths, rt.cwd());
                let Some((model, level)) = crate::subagent::model::resolve_role_model("plan", registry, &settings, paths, rt.cwd()) else { continue };
                rt.plan.set_previous_model(Some((rt.cfg.model.clone(), rt.cfg.options.reasoning)));
                let same = rt.cfg.model.provider == model.provider && rt.cfg.model.id == model.id;
                let effort = level.as_deref().and_then(|l| meta::resolve_thinking(Some(&model), l)).as_deref().and_then(gjc_core::Effort::parse);
                if level.is_some() {
                    rt.cfg.options.reasoning = effort;
                }
                let model_ref = format!("{}/{}", model.provider, model.id);
                if !same {
                    rt.cfg.options.api_key = api_key.map(str::to_string).or_else(|| registry.api_key(&model));
                    rt.cfg.model = model;
                    rt.sync_edit_mode_after_model_change();
                }
                rt.session.as_mut().map(|s| {
                    let wrote = if same { Ok(String::new()) } else { s.append_model_change(&model_ref, Some("temporary")) };
                    wrote.and_then(|_| match level {
                        Some(raw) => s.append_thinking_level_change(meta::resolve_thinking(Some(&rt.cfg.model), &raw).as_deref()),
                        None => Ok(String::new()),
                    })
                })
            }
            RuntimeOp::PlanModelExit => {
                if let Some((model, reasoning)) = rt.plan.take_previous_model() {
                    if rt.cfg.model.provider != model.provider || rt.cfg.model.id != model.id {
                        rt.cfg.options.api_key = api_key.map(str::to_string).or_else(|| registry.api_key(&model));
                        rt.cfg.model = model;
                        rt.sync_edit_mode_after_model_change();
                    }
                    rt.cfg.options.reasoning = reasoning;
                }
                None
            }
            RuntimeOp::SetModelLevel(model, raw, resolved, changed) => {
                let model_ref = format!("{}/{}", model.provider, model.id);
                rt.cfg.options.api_key = api_key.map(str::to_string).or_else(|| registry.api_key(&model));
                rt.cfg.options.reasoning = resolved.as_deref().and_then(gjc_core::Effort::parse);
                rt.cfg.model = *model;
                rt.sync_edit_mode_after_model_change();
                rt.session.as_mut().map(|s| {
                    s.append_model_change(&model_ref, Some("default"))
                        .and_then(|_| if changed { s.append_thinking_level_change(resolved.as_deref()) } else { Ok(String::new()) })
                        .and_then(|_| {
                            s.append_raw_entry(
                                "configured_model_chain",
                                vec![
                                    ("role", json!("default")),
                                    ("entries", json!([format!("{model_ref}:{raw}")])),
                                    ("origin", json!("model_selection")),
                                    ("explicitHead", json!(true)),
                                    ("cleared", json!(false)),
                                ],
                            )
                        })
                })
            }
            RuntimeOp::SetProfile(model, chain, profile, level, roles) => {
                let key = api_key.map(str::to_string).or_else(|| registry.api_key(&model));
                rt.activate_profile(*model, &chain, profile, level, roles, key)
            }
            RuntimeOp::CycleModel(model, level) => {
                let model_ref = format!("{}/{}", model.provider, model.id);
                rt.cfg.options.api_key = api_key.map(str::to_string).or_else(|| registry.api_key(&model));
                rt.cfg.options.reasoning = gjc_core::Effort::parse(&level);
                rt.cfg.model = *model;
                rt.sync_edit_mode_after_model_change();
                // 원본 `setDefaultModelSelection`의 차례(실측): 임시 모델 → 사고 단계 → 기본 모델 체인 → 기본 모델.
                rt.session.as_mut().map(|s| {
                    s.append_model_change(&model_ref, Some("temporary"))
                        .and_then(|_| s.append_thinking_level_change(Some(&level)))
                        .and_then(|_| {
                            s.append_raw_entry(
                                "configured_model_chain",
                                vec![
                                    ("role", json!("default")),
                                    ("entries", json!([format!("{model_ref}:{level}")])),
                                    ("origin", json!("model_selection")),
                                    ("explicitHead", json!(true)),
                                    ("cleared", json!(false)),
                                ],
                            )
                        })
                        .and_then(|_| s.append_model_change(&model_ref, Some("default")))
                })
            }
            RuntimeOp::McpToolSelection => rt.session.as_mut().map(|s| s.append_raw_entry("mcp_tool_selection", vec![("selectedToolNames", json!([]))])),
            // 원본 `session.setServiceTier`: 요청 등급을 바꾸고 값이 달라질 때만 엔트리를 적는다(priority·claude-only는 자동 해제를 되살린다).
            RuntimeOp::ServiceTier(tier) => {
                rt.set_service_tier(tier.as_str());
                None
            }
            RuntimeOp::SetThinking(level) => {
                match level.as_str() {
                    "off" => rt.cfg.options.reasoning = None,
                    other => {
                        if let Some(effort) = gjc_core::Effort::parse(other) {
                            rt.cfg.options.reasoning = Some(effort);
                        }
                    }
                }
                rt.session.as_mut().map(|s| s.append_raw_entry("thinking_level_change", vec![("thinkingLevel", json!(level)), ("operatorIntent", json!(true))]))
            }
            RuntimeOp::Rename(name) => rt.session.as_mut().map(|s| s.set_title(&name, "user").map(|()| String::new())),
            RuntimeOp::MoveCwd(target) => {
                if let Err(e) = rt.move_cwd(paths, &target) {
                    eprintln!("Warning: failed to move the session cwd: {e}");
                }
                None
            }
            RuntimeOp::AutoCompaction(on) => {
                rt.set_auto_compaction(on);
                None
            }
            RuntimeOp::AutoRetry(on) => {
                rt.set_auto_retry(on);
                None
            }
            RuntimeOp::BashExecution(message) => {
                rt.record_user_bash(message);
                None
            }
            RuntimeOp::RestoreLeaf(leaf) => {
                if let Some(session) = rt.session.as_mut() {
                    match leaf {
                        Some(id) => {
                            let _ = session.branch(&id);
                        }
                        None => session.reset_leaf(),
                    }
                }
                None
            }
        };
        if let Some(Err(e)) = written {
            eprintln!("Warning: failed to persist session entry: {e}");
        }
    }
}

/// `session.export_html`(원본 `modes/runtime-init.ts` 385): 결과는 `{path}`, 실패는 `invalid_request`에 오류 문구 그대로.
/// 테마는 원본 `getCurrentThemeName()`처럼 따로 고르지 않은 기본(자동) 테마다.
fn export_html(rt: &Runtime, requests: &[(String, String)], st: &mut State) {
    let state = crate::export_html::ExportState {
        system_prompt: Some(rt.cfg.system_prompt.join("\n\n")),
        tools: Some(rt.cfg.tools.iter().map(|t| (t.name().to_string(), t.description().to_string())).collect()),
    };
    for (conn, id) in requests {
        let response = match rt.session.as_ref() {
            Some(session) => match crate::export_html::export_session_to_html(session, Some(&state), None) {
                Ok(path) => control_ok(id, json!({"path": path})),
                Err(message) => control_err(id, "invalid_request", &message),
            },
            None => control_err(id, "invalid_request", "Cannot export in-memory session to HTML"),
        };
        st.send(conn, &response);
    }
}

/// 호스트 모드를 돌린다. 신호를 받으면 도는 턴을 멈추고 endpoint 파일을 지운 뒤 끝난다.
/// endpoint·State·쉴 때의 일·실행 전후의 장부는 `HostCore`가 맡고, 여기는 실행 future와 종료 신호를 기다리는 얇은 루프다.
pub async fn run_host_mode(mut args: Args, paths: Paths, cwd: PathBuf) -> Result<u8, String> {
    // 브로커가 띄운 호스트: 발급받은 수명 주기 요청을 검증한다. 준비 마감이 이미 지났으면 시작하지 않는다.
    let lifecycle = host_lifecycle::Lifecycle::from_env(args.host_broker, &cwd, host_lifecycle::now_ms())?;
    if let Some(lifecycle) = &lifecycle {
        lifecycle.check_args(args.resume.as_deref(), args.fork.as_deref())?;
        (args.model, args.mpreset) = lifecycle.model_selection();
        // 준비 마감이 이미 지났으면 세션을 만들지 않고 `pending`으로 끝낸다(원본 `runSessionHost` 742-753).
        if lifecycle.past_ready_deadline(host_lifecycle::now_ms()) {
            let message = "SDK startup did not complete before readiness cutoff.";
            lifecycle.write_failure("pending", message, None);
            return Err(message.into());
        }
    }
    // 시작 실패(원본 `failAfterRollback`): 세션 기록을 남기고 그 증거와 함께 실패 영수증을 쓴다.
    let fail_start = |args: &mut Args, message: String| -> String {
        if let Some(lifecycle) = &lifecycle {
            let transcript = crate::runtime::failed_start_transcript(args, &paths, &cwd).and_then(|path| gjc_broker::startup_failure::transcript_evidence(&path));
            lifecycle.write_failure("failed", &message, transcript);
        }
        message
    };
    // 기존 스레드 준비(`readiness: "deferred"`)는 Slack 알림 대상으로 스레드 결속을 증명해야 시작한다(원본 `sdk/bus/index.ts` 8466).
    // 이 구현에는 Slack 알림 제공자가 없으므로 원본이 설정 없는 환경에서 내는 오류와 같은 문구로 시작을 거절한다.
    if lifecycle.as_ref().is_some_and(host_lifecycle::Lifecycle::deferred) {
        return Err(fail_start(&mut args, "Existing-thread preparation requires a configured Slack notification target for this session to prove the existing-thread binding.".into()));
    }
    gjc_session::ownership::set_session_owner_surface(gjc_session::ownership::SessionOwnerBaseSurface::SdkHost);
    gjc_session::ownership::set_session_owner_gjc_version(crate::VERSION);
    let mut selection = match Selection::resolve(&args, &paths, &cwd) {
        Ok(selection) => selection,
        Err(message) => return Err(fail_start(&mut args, message)),
    };
    if let Some(session) = selection.session.as_mut()
        && !session.is_memory()
    {
        let ownership = gjc_session::claim_set::resolve_session_ownership(
            gjc_session::claim_set::SessionOwnershipDecision::Claim {
                surface: gjc_session::ownership::SessionOwnerBaseSurface::SdkHost.into(),
                mode: None,
            },
        );
        session.set_ownership(ownership);
        let sid = session.session_id().to_string();
        session.claim_set().bind(&sid);
        if let Err(refusal) = session.claim_set().claim(&sid).await {
            let msg = match refusal {
                gjc_session::claim_set::ClaimRefusalError::Held(err) => err.operator_message,
                gjc_session::claim_set::ClaimRefusalError::Ownership(err) => err.operator_message,
            };
            return Err(fail_start(&mut args, msg));
        }
    }
    let registry = gjc_session::ModelRegistry::load(&paths)?;
    // 암묵 로컬 provider(ollama·llama.cpp·lm-studio·omlx)를 기다리지 않고 찾는다(원본 `refreshInBackground("online-if-uncached")`,
    // `main.ts:748`·`sdk/session.ts:767`). 브로커가 띄운 호스트는 시작 중에 찾지 않는다(원본 `startOptionalModelRefresh`의 `deferred`).
    let discovery = (!args.host_broker).then(|| tokio::task::spawn_blocking(registry.local_discovery()));
    let mut rt = Runtime::start(selection, &args, &paths, &cwd, true);
    let Some(session) = rt.session.as_ref() else {
        return Err("--mode host needs a persisted session; remove --no-session.".into());
    };
    // 이어받은 세션의 목표를 되살린다(원본 호스트 컨트롤러의 `restoreFromSession`).
    rt.goal.restore_from_session(session);
    // 이어받은 세션의 계획 모드를 되살린다(원본 `PlanModeController.restoreFromSession`; `plan.enabled` 설정 기본값은 켜짐).
    if let Some(entry) = session.entries().iter().rev().find(|e| e.kind == "mode_change") {
        let mode = entry.field("mode").and_then(Value::as_str).unwrap_or("");
        rt.plan.restore(mode, entry.field("data"), Settings::load(&paths, &cwd).get_bool("plan.enabled").unwrap_or(true));
    }
    if lifecycle.is_some() {
        // 브로커가 띄운 헤드리스 호스트에는 선택창이 없어 질문이 워크플로 게이트가 된다(원본 `canUseWorkflowGate`): Q12·`workflow.gate_answer`.
        // 답 기한(`GJC_ASK_ANSWER_DEADLINE_MS`)도 이 길에만 걸린다. 기록은 세션 상태 폴더의 `workflow-gates.json`(원본 `FileGateStore`).
        let id = session.session_id();
        let file = crate::ask::gates::store_path(&cwd.join(".gjc").join(format!("_session-{}", crate::workflow_state::encode_session(id))).join("state"));
        rt.asks.enable_gates(Arc::new(crate::ask::gates::Gates::open(id, file)?));
    } else {
        // 호스트에서는 `ask.answer`가 답하는 쪽이다(원본은 TUI가 돌아 `hasUI`가 참).
        rt.asks.set_interactive(true);
    }
    // 되살린 계획 모드도 켤 때처럼 계획 모델로 갈아탄다(원본 `restoreFromSession` → `enter()` → `#applyModel`).
    if rt.plan.enabled() {
        apply_runtime_ops(&mut rt, vec![RuntimeOp::PlanModelEnter], args.api_key.as_deref(), &registry, &paths);
    }

    let mut core = HostCore::open(&mut rt, &args, &paths, &cwd, registry, discovery, None).await?;
    // 확장 `session_start`(원본 `runtime-init`의 호스트 세션: 화면이 없다).
    rt.start_extensions(false).await;
    // endpoint·색인 등록·`session_ready`가 모두 선 뒤에 준비·커밋 표지를 올린다(원본 `writeSessionLifecycleReady` + `publishCommit`).
    if let Some(lifecycle) = &lifecycle {
        lifecycle.publish_ready()?;
        if let Err(e) = lifecycle.publish_commit() {
            eprintln!("Warning: lifecycle commit marker publication failed: {e}");
        }
    }
    // 브로커가 10분 없거나 클라이언트가 오래 없으면 SIGTERM과 같은 정리로 끝낸다(원본 `runSessionHost` 끝의 두 감시).
    // `#7998` 활성 작업 임대 중에는 대체 브로커 종료를 면제하며, 옵저버 전용 연결은 `attached_clients()`에서 제외한다(`#8161`).
    let watched = core.state.clone();
    let watched_broker = core.state.clone();
    let agent_dir = paths.agent_dir().to_path_buf();
    let reap = async {
        if lifecycle.is_some() {
            tokio::select! {
                _ = host_lifecycle::broker_gone_with_work_lease(agent_dir, move || {
                    let st = watched_broker.borrow();
                    st.active.is_some() || !st.queue.is_empty() || st.controls.operator.is_running() || st.meta.bash.is_running()
                }) => {}
                _ = host_lifecycle::clients_gone(
                    || Some(watched.borrow().attached_clients()),
                    || {
                        let st = watched.borrow();
                        st.active.is_some() || !st.queue.is_empty() || st.controls.operator.is_running() || st.meta.bash.is_running()
                    },
                ) => {}
            }
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::pin!(reap);
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    let mut stopping = false;
    while !stopping {
        let dispatch = match core.idle_work(&mut rt).await? {
            Idle::Again => continue,
            Idle::Run(dispatch) => *dispatch,
            Idle::Wait => {
                tokio::select! {
                    _ = &mut shutdown => stopping = true,
                    _ = &mut reap => stopping = true,
                    closed = core.inbox.service() => stopping = closed,
                }
                continue;
            }
        };
        let cancel = Cancel::new();
        let (kind, message) = core.begin_run(&rt, dispatch, &cancel);
        {
            let run = HostCore::start(kind, message, &mut rt, &cancel, &mut core.port);
            tokio::pin!(run);
            loop {
                tokio::select! {
                    _ = &mut run => break,
                    _ = &mut shutdown, if !stopping => {
                        stopping = true;
                        cancel.cancel();
                    }
                    _ = &mut reap, if !stopping => {
                        stopping = true;
                        cancel.cancel();
                    }
                    closed = core.inbox.service() => if closed {
                        stopping = true;
                        cancel.cancel();
                    },
                }
            }
        }
        core.end_run(&mut rt, &cancel, stopping);
    }
    rt.shutdown_extensions().await;
    core.close(&mut rt).await;
    if let Some(s) = rt.session.as_mut() {
        s.claim_set().release_all();
    }
    gjc_session::ownership::persist_session_ownership_counters(true, crate::VERSION);
    if let Some(lifecycle) = &lifecycle {
        lifecycle.retract_ready();
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring_with(n: u64) -> Ring {
        let mut ring = Ring { generation: 7, seq: 0, frames: VecDeque::new() };
        for i in 0..n {
            ring.emit(object(json!({"kind": "k", "payload": {"i": i}})), i);
        }
        ring
    }

    #[test]
    fn 링은_원본_키_순서로_찍고_뒤의_이벤트만_재생한다() {
        let mut ring = Ring { generation: 7, seq: 0, frames: VecDeque::new() };
        let ready = ring.emit(object(json!({"name": "session_ready", "sessionId": "s", "generation": 7})), 0);
        assert_eq!(ready.to_string(), r#"{"name":"session_ready","sessionId":"s","generation":7,"type":"event","revision":0,"seq":1}"#, "session_ready 프레임의 키 순서가 원본과 다릅니다");
        let turn = ring.emit(object(json!({"kind": "turn_start", "payload": {"type": "turn_start"}})), 3);
        assert_eq!(turn.to_string(), r#"{"kind":"turn_start","payload":{"type":"turn_start"},"type":"event","revision":3,"generation":7,"seq":2}"#, "수명 주기 프레임의 키 순서가 원본과 다릅니다");
        let (events, gap) = ring.replay(1, 7);
        assert_eq!((events.len(), gap), (1, None), "sinceSeq 뒤의 이벤트만 와야 합니다");
        let (events, gap) = ring.replay(2, 7);
        assert_eq!((events.len(), gap), (0, None), "마지막까지 받은 구독자에게는 빈 목록이 가야 합니다");
    }

    #[test]
    fn endpoint_파일은_호스트_형태마다_원본_모양이다() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sdk").join("s.json");
        write_endpoint(&file, "s", 4242, "tok", false).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), format!(r#"{{"version":1,"sessionId":"s","url":"ws://127.0.0.1:4242/","token":"tok","pid":{}}}"#, std::process::id()));
        write_endpoint(&file, "s", 4242, "tok", true).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("{\n  \"version\": 1,\n  \"sessionId\": \"s\",\n  \"pid\": "), "pretty JSON이어야 합니다: {text}");
        assert!(!text.ends_with('\n'));
        let value: Value = serde_json::from_str(&text).unwrap();
        let keys: Vec<&str> = value.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["version", "sessionId", "pid", "host", "port", "url", "token", "startedAt", "updatedAt", "stale"]);
        assert_eq!((value["url"].as_str(), value["port"].as_u64(), value["stale"].as_bool()), (Some("ws://127.0.0.1:4242"), Some(4242), Some(false)));
    }

    #[test]
    fn 링에서_밀려난_구간과_세대_바뀜은_gap으로_알린다() {
        let ring = ring_with(RING_SIZE as u64 + 10);
        assert_eq!(ring.frames.len(), RING_SIZE, "링은 256개까지만 남겨야 합니다");
        let (events, gap) = ring.replay(3, 7);
        assert_eq!(events.len(), RING_SIZE, "밀려난 구간이 있으면 남은 것을 모두 줘야 합니다");
        assert_eq!(gap, Some(json!({"kind": "sequence_gap", "fromSeq": 4, "toSeq": 10, "resyncQueries": ["Q01", "Q02", "Q03"]})), "밀려난 구간의 범위가 틀렸습니다");
        let (_, gap) = ring.replay(0, 6);
        assert_eq!(gap, Some(json!({"kind": "generation_reset", "fromGeneration": 6, "toGeneration": 7, "resyncQueries": ["Q01", "Q02", "Q03"]})), "세대가 다르면 generation_reset이어야 합니다");
    }

    #[test]
    fn 턴_결과_글은_16kib에서_글자_경계로_자른다() {
        let short = result_content("가나");
        assert_eq!(short, json!({"version": 1, "type": "text", "text": "가나", "byteLength": 6, "truncated": false}), "짧은 글은 그대로여야 합니다");
        let long = "가".repeat(6000);
        let cut = result_content(&long);
        assert_eq!(cut.get("byteLength"), Some(&json!(16_383)), "3바이트 글자는 16383바이트에서 끊겨야 합니다");
        assert_eq!(cut.get("truncated"), Some(&json!(true)), "자른 글에는 truncated가 서야 합니다");
    }

    #[test]
    fn 실패_결과는_원본의_분류와_문구를_따른다() {
        assert_eq!(
            failed_outcome(Some("invalid_request_error"), false),
            json!({"kind": "failed", "code": "prompt_failed", "message": "Prompt submission failed.", "provenance": "agent_failed", "phase": "submission", "category": "unknown", "providerCode": "invalid_request_error"}),
            "실측한 agent_end의 outcome과 달라졌습니다"
        );
        assert_eq!(failed_outcome(Some("invalid_request_error"), true).get("message"), Some(&json!("Agent run failed after execution started.")), "시작한 뒤의 모르는 분류 문구가 틀렸습니다");
        assert_eq!(failed_outcome(Some("provider_http_429"), true).get("message"), Some(&json!("Provider failure after execution started.")), "프로바이더 거절 문구가 틀렸습니다");
        assert_eq!(failure_category("provider_http_503"), "provider_transport", "5xx는 전송 실패입니다");
        assert_eq!(failure_category("provider_http_404"), "provider_rejected", "4xx는 거절입니다");
        assert_eq!(failure_category("aborted"), "agent_runtime", "aborted는 에이전트 쪽 분류입니다");
        assert!(safe_code("invalid_request_error") && !safe_code("모의 거절") && !safe_code(""), "분류 토큰만 통과해야 합니다");
    }

    fn state() -> (State, UnboundedReceiver<String>) {
        let (tx, rx) = unbounded_channel();
        let mut conns = HashMap::new();
        conns.insert("c1".to_string(), Conn { tx, caps: HashSet::new(), greeted: false });
        let st = State {
            session_id: "s".into(),
            ring: Ring { generation: 7, seq: 0, frames: VecDeque::new() },
            conns,
            revision: 0,
            records: Vec::new(),
            queue: VecDeque::new(),
            active: None,
            hold_end: false,
            held_end: None,
        hold_through: false,
        trailing_end: None,
        skill_steered: false,
            late_ends: Vec::new(),
            steer: Steer::default(),
            last_assistant: None,
            revisions: HashMap::new(),
            registry: gjc_session::ModelRegistry::from_yaml(
                "providers:\n  mock:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models: [{id: m}, {id: r}]\n",
                gjc_session::CredentialEnv::from_map(Default::default()),
            )
            .unwrap(),
            title: None,
            cwd: "/w".into(),
            session_cwd: "/w".into(),
            usage: [0.0; 6],
            runtime_ops: Vec::new(),
            renames: None,
            steer_results: HashMap::new(),
            images: ImageStore::default(),
            reverse: Arc::default(),
            permissions: Permissions::new("s"),
            asks: Arc::new(crate::ask::PendingAsks::new("s")),
            goal: GoalHandle::new([0; 4]),
            plan: PlanHandle::new(Arc::new(gjc_core::SessionScope::new("test"))),
            exports: Vec::new(),
            flow: Flow::default(),
            meta: Meta::default(),
            master_verify: None,
            controls: controls::ControlsState::default(),
            secure_local_authority: None,
            secure_local_grants: gjc_sdk::secure_local::SecureLocalGrantReplayFence::new(),
        };
        (st, rx)
    }

    fn frame(text: &str) -> Map<String, Value> {
        object(serde_json::from_str(text).unwrap())
    }

    fn sent(rx: &mut UnboundedReceiver<String>) -> Vec<Value> {
        let mut out = Vec::new();
        while let Ok(text) = rx.try_recv() {
            out.push(serde_json::from_str(&text).unwrap());
        }
        out
    }

    #[test]
    fn 제어는_모르는_것과_설치되지_않은_것을_가려_답한다() {
        let (mut st, mut rx) = state();
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"a","operation":"no.such","input":{}}"#));
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"b","operation":"retry.last","input":{}}"#));
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"c","operation":"turn.abort","input":{}}"#));
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"d","operation":"turn.prompt","input":{"text":"  "}}"#));
        st.on_frame("c1", &frame(r#"{"type":"bogus","id":"e"}"#));
        assert_eq!(
            sent(&mut rx),
            vec![
                json!({"type": "control_response", "id": "a", "ok": false, "error": {"code": "unknown_operation", "message": "Unknown control operation: no.such."}}),
                json!({"type": "control_response", "id": "b", "ok": false, "error": {"code": "nothing_to_retry", "message": "There is no failed or interrupted turn to retry."}}),
                json!({"type": "control_response", "id": "c", "ok": true, "result": {"aborted": false, "turn": "no_active_turn"}}),
                json!({"type": "control_response", "id": "d", "ok": false, "error": {"code": "invalid_input", "message": "Prompt must not be empty."}}),
            ],
            "제어 응답이 실측과 다릅니다(모르는 프레임에는 답하지 않습니다)"
        );
        let control_count = gjc_sdk::protocol::OPERATIONS.iter().filter(|op| op.kind == gjc_sdk::protocol::OperationKind::Control).count();
        assert_eq!(control_count, 89, "원본 v0.22.5 레지스트리의 제어 연산은 89개입니다(C01..C92, C71/C88/C89 공석)");
        assert!(is_known_control("session.revise") && is_known_control("provider.endpoint.set"));
    }

    #[test]
    fn 프롬프트는_줄을_서고_턴_결과는_선택자_하나만_받는다() {
        let (mut st, mut rx) = state();
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"p","operation":"turn.prompt","input":{"text":"안녕","clientRef":"r1"}}"#));
        assert_eq!((st.queue.len(), st.records.len()), (1, 1), "받아들인 프롬프트는 줄과 기록에 하나씩 들어가야 합니다");
        assert!(sent(&mut rx).is_empty(), "턴이 시작되기 전에는 응답하지 않습니다");
        let ask = |st: &mut State, input: &str| st.query("q", &frame(&format!(r#"{{"type":"query_request","id":"q","query":"turn.result","input":{input}}}"#)));
        let accepted = ask(&mut st, r#"{"kind":"prompt","clientRef":"r1"}"#);
        assert_eq!(accepted.pointer("/result/status"), Some(&json!("accepted")), "아직 시작하지 않은 프롬프트는 accepted입니다");
        assert_eq!(accepted.pointer("/result/receiptState"), Some(&json!("absent")), "끝나지 않은 턴의 receiptState는 absent입니다");
        assert_eq!(ask(&mut st, r#"{"kind":"prompt","clientRef":"none"}"#).get("result"), Some(&json!({"status": "unknown", "receiptState": "unknown"})), "모르는 clientRef의 답이 실측과 다릅니다");
        for bad in [r#"{"clientRef":"r1"}"#, r#"{"kind":"prompt"}"#, r#"{"kind":"prompt","clientRef":"r1","commandId":"a","turnId":"b"}"#, r#"{"kind":"prompt","clientRef":"r1","extra":1}"#] {
            assert_eq!(ask(&mut st, bad).pointer("/error/code"), Some(&json!("invalid_request")), "선택자가 틀린 입력을 받아들였습니다: {bad}");
        }
    }

    fn active_of(record: Option<usize>, conn: &str) -> Active {
        Active {
            record,
            conn: conn.to_string(),
            request_id: String::new(),
            responded: true,
            started: false,
            held: Vec::new(),
            cancel: Cancel::new(),
            client_cancel: false,
            preflight_cancelled: false,
            abort_waiters: Vec::new(),
            has_activity: false,
            attached: Vec::new(),
            waiting: Vec::new(),
            follow_waiting: Vec::new(),
            retired: Vec::new(),
            answer: None,
            quiet: false,
            retry_gate: Arc::default(),
        }
    }

    #[test]
    fn 주인이_아닌_연결의_중단은_끊지_못하고_주인의_중단은_끊는다() {
        let (mut st, mut rx) = state();
        // 호스트가 이어 붙인 실행(기록 없음)은 누구의 것도 아니다.
        st.active = Some(active_of(None, ""));
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"a","operation":"turn.abort","input":{}}"#));
        assert_eq!(sent(&mut rx), vec![json!({"type": "control_response", "id": "a", "ok": true, "result": {"aborted": false, "turn": "no_active_turn"}})], "이어 붙인 실행은 끊지 못합니다");
        assert!(!st.active.as_ref().unwrap().cancel.is_cancelled(), "끊지 못한 실행의 취소 신호는 서면 안 됩니다");
        // 다른 연결이 연 실행도 끊지 못한다.
        let record = st.new_record(None);
        st.active = Some(active_of(Some(record), "c2"));
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"b","operation":"turn.abort","input":{}}"#));
        assert_eq!(sent(&mut rx)[0]["result"], json!({"aborted": false, "turn": "no_active_turn"}), "남의 실행은 끊지 못합니다");
        // 주인은 끊는다. 응답은 실행이 끝날 때 나간다.
        st.on_frame("c2", &frame(r#"{"type":"control_request","id":"c","operation":"turn.abort","input":{}}"#));
        assert!(st.active.as_ref().unwrap().cancel.is_cancelled() && st.active.as_ref().unwrap().abort_waiters.len() == 1, "주인의 중단은 실행을 끊고 응답을 기다립니다");
    }

    #[test]
    fn terminal_중단은_입력을_가려_받고_멱등_키로_답을_되돌린다() {
        let (mut st, mut rx) = state();
        let reply = |st: &mut State, rx: &mut UnboundedReceiver<String>, input: &str, extra: &str| control_as(st, rx, "c1", "turn.abort", input, extra);
        let err = |r: &Value| (r["error"]["code"].as_str().unwrap().to_string(), r["error"]["message"].as_str().unwrap().to_string());
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"terminal"}"#, "")), ("invalid_input".into(), "terminal abort requires a nonempty idempotency key.".into()));
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"terminal"}"#, r#","idempotencyKey":5"#)).1, "terminal abort requires a nonempty idempotency key.", "문자열이 아닌 키는 없는 것과 같습니다");
        let long = format!(r#","idempotencyKey":"{}""#, "k".repeat(129));
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"terminal"}"#, &long)).1, "terminal abort idempotency key must be at most 128 UTF-8 bytes.");
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"terminal","bogus":1}"#, r#","idempotencyKey":"k""#)).1, "Terminal turn.abort input is malformed.");
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"terminal","scope":"all"}"#, r#","idempotencyKey":"k""#)).1, "Terminal turn.abort input is malformed.");
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"x"}"#, "")).1, "turn.abort mode must be \"turn\" or \"terminal\".");
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"terminal","operator":true}"#, r#","idempotencyKey":"k""#)), ("operation_prohibited".into(), "Operator terminal aborts are available only through the Broker control route.".into()));
        let idle = reply(&mut st, &mut rx, r#"{"mode":"terminal"}"#, r#","idempotencyKey":"k1""#);
        assert_eq!(idle["result"], json!({"ok": true, "selection": "turn", "turn": "no_active_turn", "terminal": "terminal_no_effect"}));
        assert_eq!(reply(&mut st, &mut rx, r#"{"mode":"terminal"}"#, r#","idempotencyKey":"k1","confirm":true"#)["result"], idle["result"], "같은 키·같은 입력은 저장된 답입니다(confirm은 지문이 아닙니다)");
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{"mode":"terminal","scope":"owned"}"#, r#","idempotencyKey":"k1""#)).0, "idempotency_conflict");
        assert_eq!(err(&reply(&mut st, &mut rx, r#"{}"#, r#","idempotencyKey":"k1""#)).0, "idempotency_conflict", "같은 키의 일반 중단도 다른 입력입니다");
    }

    #[test]
    fn terminal_중단은_도는_실행을_끊고_브로커_호스트는_일반_중단_결과에_disposition을_싣는다() {
        let (mut st, mut rx) = state();
        st.meta.broker = true;
        assert_eq!(control_as(&mut st, &mut rx, "c1", "turn.abort", "{}", "")["result"], json!({"aborted": true, "disposition": "idle"}), "브로커 호스트는 끊을 실행이 없어도 idle로 답합니다");
        let record = st.new_record(None);
        st.active = Some(active_of(Some(record), "c9"));
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"t","operation":"turn.abort","input":{"mode":"terminal","scope":"owned"},"idempotencyKey":"k"}"#));
        assert!(sent(&mut rx).is_empty(), "도는 실행의 terminal 중단은 실행이 끝날 때 답합니다");
        let active = st.active.as_ref().unwrap();
        assert!(active.cancel.is_cancelled() && active.abort_waiters.len() == 1, "주인이 아닌 연결의 terminal 중단도 실행을 끊습니다");
        assert_eq!(super::abort::end_terminal("owned"), json!({"scope": "owned", "turn": "stopped", "ownedWork": "uncertain", "automaticDelivery": "none", "resumeOnOwnedCompletion": false}));
        assert_eq!(super::abort::end_terminal("turn"), json!({"scope": "turn", "turn": "stopped", "ownedWork": "left_running", "automaticDelivery": "enabled", "resumeOnOwnedCompletion": true}));
        let waiter = st.active.as_mut().unwrap().abort_waiters.pop().unwrap();
        st.answer_abort(&waiter.0, &waiter.1, &waiter.2);
        assert_eq!(sent(&mut rx)[0]["result"], json!({"ok": true, "selection": "owned", "turn": "stopped", "ownedWork": "stopped", "automaticDelivery": "none", "resumeOnOwnedCompletion": false}));
        assert_eq!(control_as(&mut st, &mut rx, "c1", "turn.abort", r#"{"mode":"terminal","scope":"owned"}"#, r#","idempotencyKey":"k""#)["result"]["ownedWork"], "stopped", "끝난 뒤의 같은 키는 저장된 답을 되돌립니다");
    }

    #[test]
    fn 뒤로_넘긴_명령이_끝나면_알림_글을_만든다() {
        use gjc_core::jobs::Completed;
        let one = Completed::new("bg_1", "sleep 9", "결과\nlater commands.", 7);
        assert_eq!(crate::notices::notice_text(std::slice::from_ref(&one), None), "<system-notice>\nBackground job bg_1 has completed. Resume your work using the result below.\n결과\nlater commands.\n</system-notice>", "알림 글이 원본 서식과 다릅니다");
        let two = Completed::new("bg_2", "", "둘", 8);
        assert_eq!(crate::notices::notice_text(&[one, two], None), "<system-notice>\n2 background jobs have completed. Resume your work using the results below.\n\n── Job bg_1 (sleep 9) ──\n결과\nlater commands.\n── Job bg_2 ──\n둘\n</system-notice>", "여러 작업의 알림 서식이 틀렸습니다");
    }

    #[test]
    fn 작업_조회와_접기_제어는_장부를_따른다() {
        let (mut st, mut rx) = state();
        let hub = st.flow.hub.clone();
        let job = hub.start("sleep 9");
        let items = query_response(&mut st, "runtime.jobs.list", r#","input":{}"#)["page"]["items"].clone();
        assert_eq!(items[0]["running"][0]["label"], "sleep 9", "도는 명령이 조회에 보여야 합니다");
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"f","operation":"bash.background","input":{}}"#));
        let reply = sent(&mut rx);
        assert_eq!(reply[0]["result"], json!({"backgrounded": true, "jobId": "bg_1"}), "{reply:?}");
        assert!(job.fold_requested().is_cancelled() && job.requested_reason() == "sdk_control", "접으라는 청이 까닭과 함께 서야 합니다");
        job.folded("sdk_control");
        st.pump_jobs();
        let ring: Vec<&Value> = st.ring.frames.iter().filter(|f| f.get("kind") == Some(&json!("bash_folded"))).collect();
        assert_eq!(ring.len(), 1, "접으면 bash_folded가 하나 나갑니다");
        assert_eq!(ring[0]["payload"], json!({"type": "bash_folded", "sessionId": st.session_id, "jobId": "bg_1", "generation": "job:1", "reason": "sdk_control"}));
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"g","operation":"bash.background","input":{}}"#));
        let again = sent(&mut rx);
        assert_eq!(again.iter().find(|f| f["id"] == "g").map(|f| f["error"]["code"].clone()), Some(json!("already_backgrounded")), "이미 뒤로 넘긴 것만 있으면 거절합니다");
    }

    #[test]
    fn 실행_이벤트는_실측한_차례의_프레임이_된다() {
        let (mut st, mut rx) = state();
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"p","operation":"turn.prompt","input":{"text":"안녕","clientRef":"r1"}}"#));
        let pending = st.queue.pop_front().unwrap();
        st.active = Some(Active {
            record: pending.record,
            conn: pending.conn,
            request_id: pending.request_id,
            responded: false,
            started: false,
            held: Vec::new(),
            cancel: Cancel::new(),
            client_cancel: false,
            preflight_cancelled: false,
            abort_waiters: Vec::new(),
            has_activity: false,
            attached: Vec::new(),
            waiting: Vec::new(),
            follow_waiting: Vec::new(),
            retired: Vec::new(),
            answer: None,
            quiet: false,
            retry_gate: Arc::default(),
        });
        let shared = Rc::new(RefCell::new(st));
        let mut port = HostPort { state: shared.clone(), sink: JsonSink::enabled() };
        port.begin_run(vec![json!({"role": "custom", "customType": "volatile-project-context", "content": "x"})]);
        let mut answer = AssistantMessage::empty("a", "p", "m");
        answer.content.push(AssistantContent::Text(gjc_core::TextContent { text: "답".into(), text_signature: None }));
        let user = user_message("안녕".into(), Vec::new());
        for event in [
            AgentEvent::AgentStart,
            AgentEvent::TurnStart,
            AgentEvent::MessageStart { message: user.clone() },
            AgentEvent::MessageEnd { message: user.clone() },
            AgentEvent::MessageEnd { message: Message::Assistant(answer.clone()) },
        ] {
            port.emit(&event);
        }
        port.emit(&AgentEvent::AgentEnd { messages: vec![user, Message::Assistant(answer)], stop_reason: None, maintenance_outcome: None });
        let frames = sent(&mut rx);
        let shape: Vec<String> = frames
            .iter()
            .map(|f| match (f.get("type").and_then(Value::as_str), f.get("seq")) {
                (Some("event"), Some(_)) => format!("ring:{}:{}", f["kind"].as_str().unwrap(), f["revision"]),
                (Some("event"), None) => format!("stream:{}:{}", f["kind"].as_str().unwrap(), f["payload"]["event"]["message"]["role"].as_str().unwrap()),
                (other, _) => other.unwrap_or("?").to_string(),
            })
            .collect();
        assert_eq!(
            shape,
            ["ring:turn_start:0", "control_response", "ring:agent_start:1", "stream:message_end:custom", "stream:message_end:user", "stream:message_end:assistant", "ring:agent_end:2"],
            "프레임의 차례가 실측(parity/out/host/wire-orig.txt의 글 프롬프트)과 다릅니다"
        );
        let stream = frames.iter().find(|f| f.get("seq").is_none() && f.get("type") == Some(&json!("event"))).unwrap();
        assert_eq!(stream.as_object().unwrap().keys().collect::<Vec<_>>(), ["type", "kind", "payload", "commandId", "turnId"], "내용 프레임의 키 순서가 원본과 다릅니다");
        let st = shared.borrow();
        let result = st.query_view(r#"{"kind":"prompt","clientRef":"r1"}"#);
        assert_eq!(result.pointer("/result/status"), Some(&json!("terminal_ok")), "끝난 턴은 terminal_ok여야 합니다");
        assert_eq!(result.pointer("/result/receiptState"), Some(&json!("present")), "글이 있는 답은 receiptState가 present입니다");
        assert_eq!(result.pointer("/result/content/text"), Some(&json!("답")), "턴 결과의 글이 마지막 답과 다릅니다");
        assert_eq!(result.pointer("/result/outcome"), Some(&json!({"kind": "stopped", "reason": "end_turn", "provenance": "agent"})), "정상 종료의 outcome이 실측과 다릅니다");
        assert_eq!(st.last_assistant.as_deref(), Some("답"), "마지막 답이 기억되지 않았습니다");
    }

    /// 첫 프롬프트를 도는 실행으로 올리고 그 실행 중에 둘째 프롬프트를 넣는다.
    fn new_active(record: Option<usize>) -> Active {
        Active {
            record,
            conn: "c1".into(),
            request_id: String::new(),
            responded: true,
            started: false,
            held: Vec::new(),
            cancel: Cancel::new(),
            client_cancel: false,
            preflight_cancelled: false,
            abort_waiters: Vec::new(),
            has_activity: false,
            attached: Vec::new(),
            waiting: Vec::new(),
            follow_waiting: Vec::new(),
            retired: Vec::new(),
            answer: None,
            quiet: false,
            retry_gate: Arc::default(),
        }
    }

    /// 목표 이어가기 시험: 첫 실행(기록 있음)이 `agent_end`까지 간 상태. 끝은 쥐어져 있고 낸 프레임의 종류를 돌려준다.
    fn ended_first_run() -> (Rc<RefCell<State>>, HostPort, UnboundedReceiver<String>, Vec<String>) {
        let (mut st, mut rx) = state();
        st.hold_end = true;
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"p","operation":"turn.prompt","input":{"text":"목표","clientRef":"r1"}}"#));
        let pending = st.queue.pop_front().unwrap();
        st.active = Some(new_active(pending.record));
        let shared = Rc::new(RefCell::new(st));
        let mut port = HostPort { state: shared.clone(), sink: JsonSink::enabled() };
        let mut answer = AssistantMessage::empty("a", "p", "m");
        answer.content.push(AssistantContent::Text(gjc_core::TextContent { text: "답".into(), text_signature: None }));
        let user = user_message("목표".into(), Vec::new());
        for event in [AgentEvent::AgentStart, AgentEvent::TurnStart, AgentEvent::MessageEnd { message: user.clone() }, AgentEvent::MessageEnd { message: Message::Assistant(answer.clone()) }, AgentEvent::TurnEnd { message: Message::Assistant(answer.clone()), tool_results: Vec::new() }] {
            port.emit(&event);
        }
        port.emit(&AgentEvent::AgentEnd { messages: vec![user, Message::Assistant(answer)], stop_reason: None, maintenance_outcome: None });
        let kinds = ring_kinds(&sent(&mut rx));
        (shared, port, rx, kinds)
    }

    fn ring_kinds(frames: &[Value]) -> Vec<String> {
        frames.iter().filter(|f| f.get("seq").is_some()).map(|f| f["kind"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn 목표_이어가기가_붙으면_앞_실행의_agent_end는_이어가기의_첫_turn_start_뒤에_나간다() {
        let (shared, mut port, mut rx, kinds) = ended_first_run();
        assert_eq!(kinds, ["turn_start", "agent_start", "turn_end"], "앞 실행의 agent_end는 쥐고 있어야 합니다");
        assert!(shared.borrow().records[0].terminal_at.is_none(), "턴 결과의 종료는 agent_end를 낼 때 기록합니다");
        // 이어가기: 기록 없는 실행이 `agent_start`를 내고 첫 턴을 연다.
        shared.borrow_mut().active = Some(new_active(None));
        shared.borrow_mut().start_agent();
        assert_eq!(ring_kinds(&sent(&mut rx)), ["agent_start"], "이어가기의 agent_start까지는 앞 실행의 끝이 나가지 않습니다");
        port.emit(&AgentEvent::TurnStart);
        let frames = sent(&mut rx);
        assert_eq!(ring_kinds(&frames), ["turn_start", "agent_end"], "첫 turn_start 바로 뒤에 앞 실행의 agent_end가 나가야 합니다");
        let end = frames.iter().find(|f| f["kind"] == "agent_end").unwrap();
        assert!(end["payload"].get("commandId").is_some(), "앞 실행의 agent_end에는 상관 id가 있어야 합니다");
        assert_eq!(end["seq"], json!(frames[0]["seq"].as_u64().unwrap() + 1), "seq는 낸 차례를 따릅니다");
        let st = shared.borrow();
        assert!(st.records[0].status == Status::TerminalOk);
        assert!(st.records[0].terminal_at.is_some(), "agent_end를 낼 때 종료를 기록해야 합니다");
        assert!(st.held_end.is_none());
    }

    #[test]
    fn 이어가기가_열리지_않거나_첫_턴_전에_끝나도_쥔_agent_end는_잃지_않는다() {
        // 이어가기가 붙지 않음(또는 줄의 프롬프트가 먼저 감): 실행 루프가 바로 푼다.
        let (shared, _port, mut rx, _) = ended_first_run();
        shared.borrow_mut().flush_held_end();
        assert_eq!(ring_kinds(&sent(&mut rx)), ["agent_end"], "쥔 agent_end를 내지 않았습니다");
        assert!(shared.borrow().records[0].status == Status::TerminalOk);
        shared.borrow_mut().flush_held_end();
        assert!(sent(&mut rx).is_empty(), "두 번 내서는 안 됩니다");
        // 이어가기가 첫 turn_start 전에 끝남: 제 끝보다 먼저 앞 실행의 끝이 나간다.
        let (shared, _port, mut rx, _) = ended_first_run();
        shared.borrow_mut().active = Some(new_active(None));
        shared.borrow_mut().start_agent();
        shared.borrow_mut().finish(None);
        let kinds = ring_kinds(&sent(&mut rx));
        assert_eq!(kinds, ["agent_start", "agent_end"], "이어가기의 agent_start 뒤 앞 실행의 agent_end가 나가야 합니다");
        assert!(shared.borrow().records[0].status == Status::TerminalOk);
        assert!(shared.borrow().held_end.is_some(), "이어가기 자신의 끝은 다시 쥡니다");
        shared.borrow_mut().flush_held_end();
        assert_eq!(ring_kinds(&sent(&mut rx)), ["agent_end"]);
    }

    #[test]
    fn 심화_면접_이어가기_중에는_명령의_agent_end를_끝까지_쥐고_상관_id_없는_끝은_마지막_하나만_낸다() {
        // 실측 차례(`skill-orig.txt` "진행 중인 스킬에서 다른 스킬로"): agent_start turn_start turn_end agent_start turn_start turn_end
        // agent_end(명령) agent_end(상관 id 없음).
        let (shared, mut port, mut rx, _) = ended_first_run();
        shared.borrow_mut().hold_through = true;
        let mut kinds = Vec::new();
        for _ in 0..2 {
            shared.borrow_mut().active = Some(new_active(None));
            shared.borrow_mut().start_agent();
            port.emit(&AgentEvent::TurnStart);
            let mut answer = AssistantMessage::empty("a", "p", "m");
            answer.content.push(AssistantContent::Text(gjc_core::TextContent { text: "이어감".into(), text_signature: None }));
            port.emit(&AgentEvent::TurnEnd { message: Message::Assistant(answer.clone()), tool_results: Vec::new() });
            port.emit(&AgentEvent::AgentEnd { messages: vec![Message::Assistant(answer)], stop_reason: None, maintenance_outcome: None });
            kinds.extend(ring_kinds(&sent(&mut rx)));
        }
        assert_eq!(kinds, ["agent_start", "turn_start", "turn_end", "agent_start", "turn_start", "turn_end"], "이어가기 사이에 끝을 내서는 안 됩니다");
        shared.borrow_mut().flush_held_end();
        let frames = sent(&mut rx);
        assert_eq!(ring_kinds(&frames), ["agent_end", "agent_end"]);
        let ends: Vec<&Value> = frames.iter().filter(|f| f.get("seq").is_some()).collect();
        assert!(ends[0]["payload"].get("commandId").is_some(), "명령의 끝이 먼저입니다");
        assert!(ends[1]["payload"].get("commandId").is_none());
        assert!(!shared.borrow().hold_through, "푼 뒤에는 보통 쥐기로 돌아갑니다");
    }

    fn busy_state() -> (State, UnboundedReceiver<String>) {
        let (mut st, rx) = state();
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"a1","operation":"turn.prompt","input":{"text":"실행","clientRef":"s1"}}"#));
        let pending = st.queue.pop_front().unwrap();
        st.active = Some(Active {
            record: pending.record,
            conn: pending.conn,
            request_id: pending.request_id,
            responded: true,
            started: true,
            held: Vec::new(),
            cancel: Cancel::new(),
            client_cancel: false,
            preflight_cancelled: false,
            abort_waiters: Vec::new(),
            has_activity: false,
            attached: Vec::new(),
            waiting: Vec::new(),
            follow_waiting: Vec::new(),
            retired: Vec::new(),
            answer: None,
            quiet: false,
            retry_gate: Arc::default(),
        });
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"a2","operation":"turn.prompt","input":{"text":"안녕","clientRef":"s2"}}"#));
        (st, rx)
    }

    fn agent_ends(frames: &[Value]) -> Vec<(String, Value)> {
        frames
            .iter()
            .filter(|f| f.get("kind") == Some(&json!("agent_end")))
            .map(|f| (f.pointer("/payload/commandId").and_then(Value::as_str).unwrap_or("").to_string(), f.pointer("/payload/outcome").cloned().unwrap_or(Value::Null)))
            .collect()
    }

    #[test]
    fn 도는_실행에_넣은_프롬프트는_곧장_받아들이고_그_실행이_끝날_때_같이_끝난다() {
        let (mut st, mut rx) = busy_state();
        let replies = sent(&mut rx);
        assert_eq!(replies.len(), 1, "바쁠 때 받은 프롬프트에는 곧장 한 번 답해야 합니다: {replies:?}");
        assert_eq!(replies[0].pointer("/id"), Some(&json!("a2")));
        assert_eq!(replies[0].pointer("/result/clientRef"), Some(&json!("s2")));
        assert_eq!(replies[0].pointer("/result/commandId"), Some(&json!(st.records[1].command_id)));
        assert!(st.queue.is_empty(), "도는 실행에 넣은 프롬프트는 제 실행 줄에 서지 않습니다");
        assert_eq!(lock(&st.steer).queue.len(), 1, "steering 줄에 들어가야 합니다");

        // 루프가 꺼내 가기 전의 내용 프레임은 먼저 낸 프롬프트에만 간다(실측: 넣은 뒤의 도구 진행 이벤트).
        st.content(json!({"type": "tool_execution_update"}));
        let tagged: Vec<Value> = sent(&mut rx).iter().map(|f| f.get("commandId").cloned().unwrap_or(Value::Null)).collect();
        assert_eq!(tagged, vec![json!(st.records[0].command_id)], "꺼내 가기 전의 내용 프레임은 붙지 않은 프롬프트에 가지 않습니다");

        // 꺼내 간 뒤의 내용 프레임은 붙은 프롬프트마다 제 commandId로 한 번씩 간다. 루프가 실제로 꺼낸 수보다 많이 붙이지 않는다.
        lock(&st.steer).queue.clear();
        st.steering_taken();
        st.content(json!({"type": "message_end", "message": {"role": "user"}}));
        let tagged: Vec<Value> = sent(&mut rx).iter().map(|f| f.get("commandId").cloned().unwrap_or(Value::Null)).collect();
        assert_eq!(tagged, vec![json!(st.records[0].command_id), json!(st.records[1].command_id)], "내용 프레임의 commandId가 실측 차례와 다릅니다");

        // 실행이 끝나면 프롬프트마다 agent_end가 나간다(먼저 낸 것부터).
        st.finish(None);
        let ended = agent_ends(&sent(&mut rx));
        let end_turn = json!({"kind": "stopped", "reason": "end_turn", "provenance": "agent"});
        assert_eq!(ended, vec![(st.records[0].command_id.clone(), end_turn.clone()), (st.records[1].command_id.clone(), end_turn)], "agent_end의 차례나 결과가 실측과 다릅니다");
        let second = st.query_view(r#"{"kind":"prompt","clientRef":"s2"}"#);
        assert_eq!(second.pointer("/result/status"), Some(&json!("terminal_ok")));
        assert_eq!(second.pointer("/result/startedAt"), None, "제 실행을 시작하지 않은 프롬프트에는 startedAt이 없습니다(실측)");
        assert!(st.queue.is_empty());
    }

    #[test]
    fn 실행이_꺼내_가지_못한_프롬프트는_제_실행으로_옮기고_멈춘_실행이면_같이_끝낸다() {
        let (mut st, mut rx) = busy_state();
        sent(&mut rx);
        st.finish(None);
        assert_eq!(agent_ends(&sent(&mut rx)).len(), 1, "꺼내 가지 않은 프롬프트는 이 실행과 같이 끝나지 않습니다");
        let promoted = st.queue.pop_front().expect("제 실행 줄로 옮겨야 합니다");
        assert!(promoted.responded, "이미 받아들였다고 답했으므로 다시 답하지 않습니다");
        assert_eq!(promoted.record, Some(1));
        assert!(lock(&st.steer).queue.is_empty());

        let (mut st, mut rx) = busy_state();
        sent(&mut rx);
        if let Some(active) = &mut st.active {
            active.client_cancel = true;
        }
        st.finish(None);
        let cancelled = json!({"kind": "stopped", "reason": "cancelled", "provenance": "client_cancel"});
        let ended = agent_ends(&sent(&mut rx));
        assert_eq!(ended.iter().map(|(_, o)| o.clone()).collect::<Vec<_>>(), vec![cancelled.clone(), cancelled], "멈춘 실행에 붙은 프롬프트는 같이 멈춰야 합니다");
        assert!(st.queue.is_empty() && lock(&st.steer).queue.is_empty(), "멈춘 실행의 steering은 버려야 합니다");
    }

    #[test]
    fn 대화형_esc가_steer를_남기고_끊으면_기록_없는_항목은_줄에_남는다() {
        let (mut st, mut rx) = busy_state();
        sent(&mut rx);
        {
            let mut steer = lock(&st.steer);
            steer.push_steer(user_message("로컬".into(), Vec::new()), None);
            steer.push_follow(user_message("로컬 팔로".into(), Vec::new()), None);
            steer.keep_local_on_cancel = true;
        }
        if let Some(active) = &mut st.active {
            active.client_cancel = true;
        }
        st.finish(None);
        let steer = lock(&st.steer);
        assert_eq!(steer.visible_texts(), (vec!["로컬".to_string()], vec!["로컬 팔로".to_string()]), "화면이 직접 세운 항목은 멈춘 뒤에도 줄에 남아야 합니다");
        assert!(!steer.keep_local_on_cancel, "표지는 한 번만 씁니다");
        assert!(steer.queue.iter().chain(&steer.follow).all(|i| i.record.is_none()), "기록이 달린 항목은 멈춘 실행과 같이 끝납니다");
    }

    #[test]
    fn 마지막_답_조회의_판은_내용이_바뀔_때만_오른다() {
        let (mut st, _rx) = state();
        let ask = |st: &mut State| st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"session.last_assistant","input":{}}"#)).pointer("/page/revision").cloned();
        assert_eq!(ask(&mut st), Some(json!("1")));
        assert_eq!(ask(&mut st), Some(json!("1")), "내용이 같으면 같은 판이어야 합니다(실측)");
        st.last_assistant = Some("새 답".into());
        assert_eq!(ask(&mut st), Some(json!("2")));
    }

    fn control(st: &mut State, rx: &mut UnboundedReceiver<String>, operation: &str, input: &str) -> Value {
        st.on_frame("c1", &frame(&format!(r#"{{"type":"control_request","id":"x","operation":"{operation}","input":{input}}}"#)));
        sent(rx).into_iter().find(|f| f.get("type") == Some(&json!("control_response"))).unwrap()
    }

    /// 줄의 항목 id들(원본 `queue.messages.list` 순서).
    fn queue_ids(st: &State) -> Vec<String> {
        st.queue_items().as_array().unwrap().iter().map(|e| e["id"].as_str().unwrap().to_string()).collect()
    }

    /// 연결을 지정하고 프레임에 덧붙일 칸(`extra`, 앞의 쉼표 포함)을 주는 제어.
    fn control_as(st: &mut State, rx: &mut UnboundedReceiver<String>, conn: &str, operation: &str, input: &str, extra: &str) -> Value {
        st.on_frame(conn, &frame(&format!(r#"{{"type":"control_request","id":"x","operation":"{operation}","input":{input}{extra}}}"#)));
        sent(rx).into_iter().find(|f| f.get("type") == Some(&json!("control_response"))).unwrap()
    }

    fn assistant(text: &str) -> AssistantMessage {
        let mut a = AssistantMessage::empty("openai-responses", "mock", "m");
        a.content.push(AssistantContent::Text(gjc_core::TextContent { text: text.into(), text_signature: None }));
        a
    }

    #[test]
    fn 계획_모드_켜기_끄기_재진입과_잘못된_입력() {
        let (mut st, mut rx) = state();
        let r = control(&mut st, &mut rx, "mode.plan.set", r#"{"on":true}"#);
        assert_eq!(r["result"], json!({"enabled": true, "planFilePath": "local:\x2f\x2fPLAN.md", "workflow": "parallel", "reentry": false}));
        let r = control(&mut st, &mut rx, "mode.plan.set", r#"{"on":true}"#);
        assert_eq!(r["result"]["reentry"], json!(false), "켜진 채 다시 켜도 재진입이 아닙니다");
        let r = control(&mut st, &mut rx, "mode.plan.set", r#"{"on":false}"#);
        assert_eq!(r["ok"], json!(true));
        assert!(r.get("result").is_none(), "끄기 응답에는 result 칸이 없습니다");
        let r = control(&mut st, &mut rx, "mode.plan.set", r#"{"on":true}"#);
        assert_eq!(r["result"]["reentry"], json!(true), "껐다 켜면 재진입입니다");
        let r = control(&mut st, &mut rx, "mode.plan.set", r#"{"on":"예"}"#);
        assert_eq!(r["error"]["code"], json!("invalid_input"));
        assert_eq!(r["error"]["message"], json!("mode.plan.set requires a boolean on value."));
    }

    #[test]
    fn 목표_모드가_있으면_계획_모드를_켜지_못한다() {
        let (mut st, mut rx) = state();
        let r = control(&mut st, &mut rx, "mode.goal.operate", r#"{"op":"create","objective":"충돌"}"#);
        assert_eq!(r["ok"], json!(true));
        let r = control(&mut st, &mut rx, "mode.plan.set", r#"{"on":true}"#);
        assert_eq!(r["error"]["code"], json!("internal"));
        assert_eq!(r["error"]["message"], json!("Control operation failed."));
    }

    #[test]
    fn 계획_모드를_끄면_도는_실행이_끊긴다() {
        let (mut st, mut rx) = busy_state();
        sent(&mut rx);
        let cancel = st.active.as_ref().unwrap().cancel.clone();
        control(&mut st, &mut rx, "mode.plan.set", r#"{"on":true}"#);
        assert!(!cancel.is_cancelled());
        control(&mut st, &mut rx, "mode.plan.set", r#"{"on":false}"#);
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn 도는_턴의_follow_up은_꺼내_갈_때_주인이_되고_앞_프롬프트는_그때까지의_답으로_먼저_끝난다() {
        let (mut st, mut rx) = busy_state();
        sent(&mut rx);
        // 앞에서 받은 a2(도는 실행에 넣은 프롬프트)를 루프가 꺼내 간 상태에서 시작한다.
        lock(&st.steer).queue.clear();
        st.steering_taken();
        let response = control(&mut st, &mut rx, "turn.follow_up", r#"{"text":"이어서"}"#);
        let result = response.get("result").unwrap();
        assert_eq!(result.as_object().unwrap().keys().collect::<Vec<_>>(), ["accepted", "commandId", "turnId"], "follow_up 응답 모양이 실측과 다릅니다");
        assert_eq!(lock(&st.steer).follow.len(), 1, "follow-up은 follow 줄에 서야 합니다");
        st.active.as_mut().unwrap().answer = Some(assistant("도구 결과를 받았습니다"));

        lock(&st.steer).follow.clear();
        st.follow_up_taken();
        st.revision += 1;
        st.start_agent();
        st.content(json!({"type": "message_end", "message": {"role": "user"}}));
        let frames = sent(&mut rx);
        let follow_command = st.records[2].command_id.clone();
        assert_eq!(frames[0].pointer("/payload/commandId"), Some(&json!(follow_command)), "follow-up이 주인이 되면 제 agent_start가 나가야 합니다");
        let tagged: Vec<Value> = frames[1..].iter().map(|f| f.get("commandId").cloned().unwrap_or(Value::Null)).collect();
        assert_eq!(tagged, vec![json!(follow_command)], "주인을 넘긴 뒤의 내용은 follow-up에만 가야 합니다");

        st.finish(Some(&assistant("받은 글: 이어서")));
        let ended: Vec<String> = agent_ends(&sent(&mut rx)).into_iter().map(|(command, _)| command).collect();
        let order: Vec<String> = [0, 1, 2].iter().map(|i| st.records[*i].command_id.clone()).collect();
        assert_eq!(ended, order, "agent_end는 넘긴 프롬프트부터 나가야 합니다");
        let text = |i: usize| st.records[i].content.as_ref().and_then(|c| c.get("text")).cloned();
        assert_eq!(text(0), Some(json!("도구 결과를 받았습니다")), "넘긴 프롬프트의 결과 글은 넘길 때까지의 답이어야 합니다");
        assert_eq!(text(2), Some(json!("받은 글: 이어서")));
    }

    #[test]
    fn steer는_기록_없이_줄에_서고_같은_client_ref는_같은_결과를_돌려준다() {
        let (mut st, mut rx) = busy_state();
        sent(&mut rx);
        let records = st.records.len();
        let first = control(&mut st, &mut rx, "turn.steer", r#"{"text":"그만","clientRef":" k3 "}"#);
        let result = first.get("result").unwrap().clone();
        assert_eq!(result.as_object().unwrap().keys().collect::<Vec<_>>(), ["accepted", "commandId", "turnId", "clientRef", "status", "acceptedAt"]);
        assert_eq!(result.get("clientRef"), Some(&json!("k3")), "clientRef는 앞뒤 빈칸을 자른 값이어야 합니다");
        assert_eq!(st.records.len(), records, "steer는 turn.result 기록을 남기지 않습니다");
        let again = control(&mut st, &mut rx, "turn.steer", r#"{"text":"그만","clientRef":"k3"}"#);
        assert_eq!(again.get("result"), Some(&result), "같은 clientRef는 앞 결과를 그대로 돌려줘야 합니다");
        assert_eq!(lock(&st.steer).queue.iter().filter(|item| item.record.is_none()).count(), 1, "다시 온 steer는 줄에 또 서지 않습니다");
        let plain = control(&mut st, &mut rx, "turn.steer", r#"{"text":"둘째"}"#);
        assert_eq!(plain.pointer("/result").and_then(Value::as_object).map(|r| r.len()), Some(3), "clientRef가 없으면 accepted·commandId·turnId만 옵니다");
        let reserved = control(&mut st, &mut rx, "turn.steer", r#"{"clientRef":"abort-and-prompt:x"}"#);
        assert_eq!(reserved.pointer("/error/message"), Some(&json!("The abort-and-prompt: clientRef prefix is reserved for fallback steers.")), "예약 머리 검사가 글 검사보다 먼저입니다");
        let empty = control(&mut st, &mut rx, "turn.steer", "{}");
        assert_eq!(empty.pointer("/error/message"), Some(&json!("Prompt must not be empty.")));

        // 루프가 꺼내 가도 steer는 실행에 붙지 않는다(내용은 실행을 연 프롬프트로만 간다).
        lock(&st.steer).queue.retain(|item| item.record.is_some());
        st.steering_taken();
        lock(&st.steer).queue.clear();
        st.steering_taken();
        assert_eq!(st.active.as_ref().unwrap().attached.len(), 1, "붙는 것은 turn.prompt로 넣은 것뿐이어야 합니다");
    }

    #[test]
    fn 도구_없이_끝난_응답_앞에서_줄_맨_앞_프롬프트가_먼저_붙는다() {
        let (mut st, mut rx) = busy_state();
        sent(&mut rx);
        control(&mut st, &mut rx, "turn.prompt", r#"{"text":"둘째","clientRef":"q1"}"#);
        control(&mut st, &mut rx, "turn.prompt", r#"{"text":"셋째","clientRef":"q2"}"#);
        let before = st.active.as_ref().unwrap().attached.len();
        // 줄 맨 앞 하나만 붙는다(기본은 한 번에 하나를 꺼낸다). 이미 꺼낸 것도 붙는다.
        st.attach_next_steering();
        assert_eq!(st.active.as_ref().unwrap().attached.len(), before + 1, "맨 앞 프롬프트만 붙어야 합니다");
        assert_eq!(st.active.as_ref().unwrap().waiting.len(), 2, "뒤의 둘은 아직 기다립니다");
        lock(&st.steer).queue.clear();
        st.attach_next_steering();
        assert!(st.active.as_ref().unwrap().waiting.is_empty(), "줄에서 이미 빠진 것도 붙습니다");
    }

    #[test]
    fn 쉴_때의_steer는_상관_id_없이_시작과_끝을_알린다() {
        let (mut st, mut rx) = state();
        st.flow.ready = true;
        let response = control(&mut st, &mut rx, "turn.steer", r#"{"text":"쉴 때"}"#);
        assert_eq!(response.get("ok"), Some(&json!(true)));
        let pending = st.queue.pop_front().unwrap();
        assert_eq!(pending.record, None, "쉴 때의 steer는 기록 없이 제 실행을 연다");
        st.active = Some(Active {
            record: None,
            conn: pending.conn,
            request_id: pending.request_id,
            responded: true,
            started: false,
            held: Vec::new(),
            cancel: Cancel::new(),
            client_cancel: false,
            preflight_cancelled: false,
            abort_waiters: Vec::new(),
            has_activity: false,
            attached: Vec::new(),
            waiting: Vec::new(),
            follow_waiting: Vec::new(),
            retired: Vec::new(),
            answer: None,
            quiet: false,
            retry_gate: Arc::default(),
        });
        st.start_agent();
        st.content(json!({"type": "message_end", "message": {"role": "user"}}));
        st.finish(Some(&assistant("답")));
        let frames = sent(&mut rx);
        let kinds: Vec<_> = frames.iter().map(|f| f.get("kind").cloned().unwrap_or(Value::Null)).collect();
        assert_eq!(kinds, vec![json!("agent_start"), json!("agent_end")], "주인 없는 내용은 프롬프트를 낸 연결에 가지 않습니다");
        for f in &frames {
            let payload = f.get("payload").and_then(Value::as_object).unwrap();
            assert_eq!(payload.keys().collect::<Vec<_>>(), ["type", "sessionId"], "상관 id도 outcome도 없어야 합니다: {f}");
        }
    }

    #[test]
    fn 모델_바꾸기는_공급자_id로_찾고_없으면_원본_오류를_낸다() {
        let (mut st, mut rx) = state();
        assert_eq!(control(&mut st, &mut rx, "model.set", r#"{"id":"mock/r"}"#).get("result"), Some(&json!({"changed": true})));
        assert_eq!(control(&mut st, &mut rx, "model.set", r#"{"id":"m"}"#).get("result"), Some(&json!({"changed": true})), "공급자 없는 id는 id로 찾습니다");
        let missing = control(&mut st, &mut rx, "model.set", r#"{"id":"mock/none"}"#);
        assert_eq!(missing.get("error"), Some(&json!({"code": "invalid_input", "message": "Model mock/none was not found."})));
        let bare = control(&mut st, &mut rx, "model.set", "{}");
        assert_eq!(bare.get("error"), Some(&json!({"code": "internal", "message": "Control operation failed."})));
        let chosen: Vec<String> = st.runtime_ops.iter().filter_map(|op| if let RuntimeOp::SetModel(m) = op { Some(format!("{}/{}", m.provider, m.id)) } else { None }).collect();
        assert_eq!(chosen, ["mock/r", "mock/m"], "찾은 모델만 실행기에 반영해야 합니다");
        // 0.20.0은 단계를 검사하지 않는다.
        assert_eq!(control(&mut st, &mut rx, "thinking.set", r#"{"level":"bogus"}"#).get("result"), Some(&json!({"changed": true})));
    }

    #[test]
    fn 프로필_고르기는_검사_차례대로_거절하고_성공하면_원본_엔트리를_적는다() {
        let (mut st, mut rx) = state();
        st.registry = gjc_session::ModelRegistry::from_yaml(
            "providers:\n  mock:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models: [{id: m}, {id: r}]\nprofiles:\n  mp:\n    required_providers: [mock]\n    model_mapping:\n      default: mock/r:high\n  mq:\n    required_providers: [nobody]\n    model_mapping:\n      default: nobody/x\n",
            gjc_session::CredentialEnv::from_map(Default::default()),
        )
        .unwrap();
        let internal = json!({"code": "internal", "message": "Control operation failed."});
        assert_eq!(control(&mut st, &mut rx, "model.profile.set", "{}").get("error"), Some(&internal), "이름이 없으면 분류 없는 실패");
        assert_eq!(control(&mut st, &mut rx, "model.profile.set", r#"{"id":5}"#).get("error"), Some(&internal));
        assert_eq!(control(&mut st, &mut rx, "model.profile.set", r#"{"id":"mq"}"#).get("error"), Some(&internal), "필수 공급자 인증이 없으면 쓸 수 없다");
        assert_eq!(control(&mut st, &mut rx, "model.profile.set", r#"{"id":"astra-default"}"#).get("error"), Some(&internal));
        let unknown = control(&mut st, &mut rx, "model.profile.set", "{\"id\":\"M\\u0000P\"}");
        let message = unknown.pointer("/error/message").and_then(Value::as_str).unwrap();
        assert_eq!(unknown.pointer("/error/code"), Some(&json!("invalid_input")));
        assert!(message.starts_with("Unknown model profile \"M P\". Available profiles: alibaba-token-plan-balanced, "), "{message}");
        assert_eq!(message.len(), 512, "{message}");
        assert!(st.runtime_ops.is_empty(), "거절한 선택은 실행기에 가지 않는다");
        assert_eq!(control(&mut st, &mut rx, "model.profile.set", r#"{"id":"mp"}"#).get("result"), Some(&json!(true)));
        assert_eq!(st.meta.model, Some(("mock".into(), "r".into())));
        match st.runtime_ops.as_slice() {
            [RuntimeOp::SetProfile(model, chain, profile, _, _)] => {
                assert_eq!((model.provider.as_str(), model.id.as_str(), profile.as_str()), ("mock", "r", "mp"));
                assert_eq!(chain, &["mock/r:high".to_string()]);
            }
            _ => panic!("프로필 적용 하나만 있어야 한다"),
        }
    }

    #[test]
    fn 이름_바꾸기는_원본처럼_다듬고_빈_이름은_거절한다() {
        let (mut st, mut rx) = state();
        assert_eq!(sanitize_name("  새\n\t 이름\u{85}  "), "새 이름");
        assert_eq!(sanitize_name(&"가".repeat(1200)).chars().count(), 1000);
        assert_eq!(control(&mut st, &mut rx, "session.rename", r#"{"name":""}"#).get("result"), Some(&json!({"renamed": false})));
        assert!(st.runtime_ops.is_empty(), "거절한 이름은 적지 않습니다");
        assert_eq!(control(&mut st, &mut rx, "session.rename", r#"{"name":" 새 이름 "}"#).get("result"), Some(&json!({"renamed": true})));
        let metadata = st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"session.metadata","input":{}}"#));
        assert_eq!(metadata.pointer("/page/items/0"), Some(&json!({"sessionId": "s", "name": "새 이름", "cwd": "/w", "kind": "main"})));
    }

    #[test]
    fn 사용량은_올바른_기록만_더하고_판은_바뀔_때만_오른다() {
        assert_eq!(usage_totals(&json!({"input": 3, "output": 4, "cacheRead": 0, "cacheWrite": 1, "cost": {"total": 0.5}})), Some([3.0, 4.0, 0.0, 1.0, 0.0, 0.5]));
        assert_eq!(usage_totals(&json!({"input": "3", "output": 4, "cacheRead": 0, "cacheWrite": 1})), None, "문자열 수는 받지 않습니다");
        assert_eq!(usage_totals(&json!({"input": 3, "output": 4, "cacheRead": 0, "cacheWrite": 1, "cost": null})), None, "있는 cost는 total이 있어야 합니다");
        assert_eq!(entry_usage(&json!({"role": "toolResult", "toolName": "task", "details": {"usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0}}})), Some([1.0, 1.0, 0.0, 0.0, 0.0, 0.0]));
        assert_eq!(entry_usage(&json!({"role": "toolResult", "toolName": "bash", "details": {"usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0}}})), None);
        let (mut st, _rx) = state();
        let ask = |st: &mut State| st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"usage.get","input":{}}"#));
        assert_eq!(ask(&mut st).get("page"), Some(&json!({"items": [{"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "premiumRequests": 0, "cost": 0}], "complete": true, "revision": "1"})));
        st.usage[5] = 0.25;
        assert_eq!(ask(&mut st).pointer("/page/revision"), Some(&json!("2")));
        assert_eq!(ask(&mut st).pointer("/page/items/0/cost"), Some(&json!(0.25)));
        assert_eq!(st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"Q05","input":{}}"#)).get("page"), Some(&json!({"items": [], "complete": true, "revision": "1"})));
    }

    #[test]
    fn skill_invoke는_원본_검사_차례를_따르고_skill_기록으로_줄을_선다() {
        // 실측(`parity/out/host/skillinv-orig.txt`): 인자 형식 → clientRef → 이름(글자가 아니면 내부 오류) → 스킬 찾기 → 도는 실행.
        let (mut st, mut rx) = state();
        st.meta.skills = ["ralplan", "autoresearch"]
            .into_iter()
            .map(|name| gjc_tools::skill::discovery::LoadedSkill {
                name: name.into(),
                description: String::new(),
                file_path: format!("embedded:gjc/skills/{name}/SKILL.md"),
                source: gjc_tools::skill::discovery::SkillSource::Bundled("첫 줄\n둘째 줄"),
            })
            .collect();
        let err = |v: Value| (v["error"]["code"].as_str().unwrap().to_string(), v["error"]["message"].as_str().unwrap().to_string());
        let bad_args = control(&mut st, &mut rx, "skill.invoke", r#"{"name":"nope","args":5,"clientRef":""}"#);
        assert_eq!(err(bad_args), ("invalid_input".into(), "skill.invoke args must be a string.".into()));
        let bad_ref = control(&mut st, &mut rx, "skill.invoke", r#"{"name":"nope","clientRef":"  "}"#);
        assert_eq!(err(bad_ref).1, "clientRef must be a non-empty string of at most 128 characters.");
        assert_eq!(err(control(&mut st, &mut rx, "skill.invoke", "{}")), ("internal".into(), "Control operation failed.".into()));
        assert_eq!(err(control(&mut st, &mut rx, "skill.invoke", r#"{"name":"  "}"#)).1, "skill.invoke requires a skill name.");
        assert_eq!(err(control(&mut st, &mut rx, "skill.invoke", r#"{"name":"nope"}"#)).1, "Skill nope was not found. Available: autoresearch, ralplan.");
        assert!(st.queue.is_empty(), "거절한 요청은 줄을 서지 않습니다");
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"k","operation":"skill.invoke","input":{"name":" ralplan ","args":"  할 일  ","clientRef":" r1 "}}"#));
        assert!(sent(&mut rx).iter().all(|f| f.get("type") != Some(&json!("control_response"))), "받아들인 응답은 실행이 열릴 때 나갑니다");
        let pending = st.queue.back().unwrap();
        let record = &st.records[pending.record.unwrap()];
        assert_eq!(record.kind, "skill");
        assert_eq!(record.client_ref.as_deref(), Some("r1"));
        assert_eq!(Value::Object(record.accepted_extra.clone()), json!({"name": "ralplan", "path": "embedded:gjc/skills/ralplan/SKILL.md", "lineCount": 2, "args": "  할 일  "}));
        let Message::User(user) = &pending.message else { panic!("사용자 메시지여야 합니다") };
        assert_eq!(user.attribution.as_deref(), Some("user"));
        assert_eq!(user.custom.as_ref().unwrap().custom_type, "skill-prompt");
        assert!(pending.volatile);
        // turn.result는 종류로 고른다.
        let prompt_kind = st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"turn.result","input":{"kind":"prompt","clientRef":"r1"}}"#));
        assert_eq!(prompt_kind["result"]["status"], "unknown");
        let skill_kind = st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"turn.result","input":{"kind":"skill","clientRef":"r1"}}"#));
        assert_eq!(skill_kind["result"]["kind"], "skill");
    }

    #[test]
    fn 스킬_프로필_진행_조회는_설치_형태와_입력_검사를_따른다() {
        let (mut st, _rx) = state();
        let ask = |st: &mut State, query: &str, input: &str| st.query("q", &frame(&format!(r#"{{"type":"query_request","id":"q","query":"{query}","input":{input}}}"#)));
        st.meta.skills = vec![gjc_tools::skill::discovery::LoadedSkill {
            name: "ralplan".into(),
            description: "계획".into(),
            file_path: "embedded:gjc/skills/ralplan/SKILL.md".into(),
            source: gjc_tools::skill::discovery::SkillSource::Bundled("본문"),
        }];
        let skills = ask(&mut st, "skill.list/state", "{}");
        assert_eq!(skills["page"], json!({"items": [{"name": "ralplan", "description": "계획"}], "complete": true, "revision": "1"}));
        // 프로필: 내장 63종이 id 순이고 자격이 없으면 모두 쓸 수 없다. 입력 칸은 받지 않는다.
        let profiles = ask(&mut st, "models.profiles.list", "{}");
        let items = profiles["page"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 63);
        assert_eq!(items[0]["id"], "alibaba-token-plan-balanced");
        assert!(items.iter().all(|i| i["available"] == json!(false) && i["source"] == "builtin"));
        let bad = ask(&mut st, "models.profiles.list", r#"{"x":1}"#);
        assert_eq!((bad["error"]["code"].clone(), bad["error"]["message"].clone()), (json!("invalid_request"), json!("models.profiles.list does not accept input fields.")));
        // 진행: TUI 호스트에는 설치되지 않고 브로커 호스트에만 있다.
        let tui = ask(&mut st, "session.progress", "{}");
        assert_eq!(tui["error"]["code"], "operation_not_session_owned");
        st.meta.broker = true;
        let broker = ask(&mut st, "session.progress", "{}");
        assert_eq!(broker["page"]["items"][0]["schema"], "gjc.project_progress.v1");
        assert_eq!(broker["page"]["items"][0]["state"], "no-tracked-work");
        let rejected = ask(&mut st, "session.progress", r#"{"x":1}"#);
        assert_eq!(rejected["error"]["message"], "session.progress does not accept input fields.");
    }

    #[test]
    fn 브로커_호스트는_진행_연산과_sdk_제어면을_알린다() {
        let (mut st, _rx) = state();
        let caps = |st: &mut State| st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"runtime.capabilities","input":{}}"#))["page"]["items"][0].clone();
        let tui = caps(&mut st);
        assert_eq!(tui["primaryControlSurface"], "cli");
        assert!(!tui["operations"].as_array().unwrap().iter().any(|o| o == "session.progress"));
        assert!(tui["operations"].as_array().unwrap().iter().any(|o| o == "skill.list/state" || o == "models.profiles.list"));
        st.meta.broker = true;
        let broker = caps(&mut st);
        assert_eq!(broker["primaryControlSurface"], "sdk");
        let ops: Vec<&str> = broker["operations"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        let at = ops.iter().position(|o| *o == "turn.steer_status").unwrap();
        assert_eq!(ops[at + 1], "session.progress", "원본 연산 표 차례에서 turn.steer_status 다음이다");
    }

    impl State {
        fn query_view(&self, input: &str) -> Value {
            let f = frame(&format!(r#"{{"type":"query_request","id":"q","query":"turn.result","input":{input}}}"#));
            self.turn_result("q", &f, f.get("input").and_then(Value::as_object).unwrap())
        }
    }

    fn small_png() -> Vec<u8> {
        let mut out = Vec::new();
        let image = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(12, 8, |x, y| image::Rgb([(x * 9) as u8, (y * 9) as u8, 40])));
        image.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png).unwrap();
        out
    }

    /// 제어 요청 하나를 보내고 그 응답(들)을 돌려준다.
    fn ask(st: &mut State, rx: &mut UnboundedReceiver<String>, conn: &str, id: &str, operation: &str, input: Value) -> Value {
        let text = json!({"type": "control_request", "id": id, "operation": operation, "input": input}).to_string();
        st.on_frame(conn, &frame(&text));
        sent(rx).into_iter().find(|v| v["id"] == json!(id)).unwrap_or(Value::Null)
    }

    /// 올리고 끝낸 업로드의 id.
    fn uploaded(st: &mut State, rx: &mut UnboundedReceiver<String>, conn: &str, bytes: &[u8]) -> String {
        use base64::Engine;
        use sha2::Digest;
        let sha = format!("{:x}", sha2::Sha256::digest(bytes));
        let begun = ask(st, rx, conn, "b", "turn.image.begin", json!({"mimeType": "image/png", "byteLength": bytes.len(), "sha256": sha}));
        let id = begun["result"]["id"].as_str().expect("begin 응답에 id가 있어야 합니다").to_string();
        let data = base64::engine::general_purpose::STANDARD.encode(bytes);
        assert_eq!(ask(st, rx, conn, "a", "turn.image.append", json!({"id": id, "sequence": 0, "data": data}))["ok"], json!(true), "append가 거절됐습니다");
        assert_eq!(ask(st, rx, conn, "f", "turn.image.finish", json!({"id": id}))["ok"], json!(true), "finish가 거절됐습니다");
        id
    }

    #[test]
    fn 올린_이미지는_교환한_프롬프트의_이미지_블록이_된다() {
        let (mut st, mut rx) = state();
        let bytes = small_png();
        let id = uploaded(&mut st, &mut rx, "c1", &bytes);
        st.on_frame("c1", &frame(&json!({"type": "control_request", "id": "p", "operation": "turn.prompt", "input": {"text": "봐", "stagedImages": [{"id": id}]}}).to_string()));
        assert_eq!(st.queue.len(), 1, "교환한 프롬프트는 줄을 서야 합니다");
        let Message::User(user) = &st.queue[0].message else { panic!("사용자 메시지여야 합니다") };
        let gjc_core::UserContent::Blocks(blocks) = &user.content else { panic!("블록 배열이어야 합니다") };
        assert_eq!(blocks.len(), 2, "글 블록 뒤에 이미지 한 장이 붙어야 합니다");
        assert!(matches!(&blocks[1], gjc_core::UserContentBlock::Image(i) if i.mime_type == "image/png"), "둘째 블록은 PNG 이미지여야 합니다");
        let again = ask(&mut st, &mut rx, "c1", "p2", "turn.prompt", json!({"text": "또", "stagedImages": [{"id": id}]}));
        assert_eq!(again["error"], json!({"code": "image_upload_unavailable", "message": "Image upload is unavailable or already consumed."}), "쓴 업로드를 다시 교환했습니다");
    }

    #[test]
    fn 직접_이미지는_빈_글이어도_받고_줄이_서도_이미지가_실린다() {
        let (mut st, _rx) = state();
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"p","operation":"turn.prompt","input":{"text":" ","images":[{"data":"AAAA"}]}}"#));
        assert_eq!(st.queue.len(), 1, "이미지가 있으면 빈 글도 받아야 합니다");
        // 도는 중이면 steering 줄에 서고 이미지가 실려야 한다.
        st.active = Some(Active {
            record: None,
            conn: "c1".into(),
            request_id: String::new(),
            responded: true,
            started: false,
            held: Vec::new(),
            cancel: Cancel::new(),
            client_cancel: false,
            preflight_cancelled: false,
            abort_waiters: Vec::new(),
            has_activity: false,
            attached: Vec::new(),
            waiting: Vec::new(),
            follow_waiting: Vec::new(),
            retired: Vec::new(),
            answer: None,
            quiet: false,
            retry_gate: Arc::default(),
        });
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"q","operation":"turn.prompt","input":{"text":"줄","images":[{"data":"BBBB","mimeType":"image/jpeg"}]}}"#));
        let queued = lock(&st.steer).queue.pop_front().expect("steering 줄에 서야 합니다").message;
        let Message::User(user) = queued else { panic!("사용자 메시지여야 합니다") };
        let gjc_core::UserContent::Blocks(blocks) = user.content else { panic!("블록 배열이어야 합니다") };
        assert!(matches!(blocks.get(1), Some(gjc_core::UserContentBlock::Image(i)) if i.data == "BBBB" && i.mime_type == "image/jpeg"), "줄 선 프롬프트에 이미지가 실려야 합니다");
    }

    #[test]
    fn 섞인_이미지_입력은_거절한다() {
        let (mut st, mut rx) = state();
        let mixed = ask(&mut st, &mut rx, "c1", "m", "turn.prompt", json!({"text": "섞", "images": [{"data": "AAAA"}], "stagedImages": [{"id": "x"}]}));
        assert_eq!(mixed["error"], json!({"code": "invalid_input", "message": "Direct and staged images cannot be mixed."}), "섞은 입력의 오류가 원본과 다릅니다");
        assert!(st.queue.is_empty() && st.records.is_empty(), "거절된 프롬프트가 기록·줄에 남았습니다");
    }

    #[test]
    fn 다른_연결은_올린_이미지를_쓸_수_없다() {
        let (mut st, mut rx) = state();
        let (tx2, mut rx2) = unbounded_channel();
        st.conns.insert("c2".into(), Conn { tx: tx2, caps: HashSet::new(), greeted: false });
        let id = uploaded(&mut st, &mut rx, "c1", &small_png());
        let other = ask(&mut st, &mut rx2, "c2", "x", "turn.image.discard", json!({"id": id}));
        assert_eq!(other["error"], json!({"code": "resource_gone", "message": "Image upload is unavailable."}), "다른 연결이 discard했습니다");
        let staged = ask(&mut st, &mut rx2, "c2", "y", "turn.prompt", json!({"text": "훔침", "stagedImages": [{"id": id}]}));
        assert_eq!(staged["error"]["code"], json!("image_upload_unavailable"), "다른 연결이 교환했습니다");
        assert!(st.queue.is_empty(), "거절된 프롬프트가 줄에 섰습니다");
    }

    #[test]
    fn 버린_업로드와_닫힌_연결의_업로드는_교환할_수_없다() {
        let (mut st, mut rx) = state();
        let discarded = uploaded(&mut st, &mut rx, "c1", &small_png());
        assert_eq!(ask(&mut st, &mut rx, "c1", "d", "turn.image.discard", json!({"id": discarded}))["result"], json!({"discarded": true}), "discard 응답이 원본과 다릅니다");
        let after = ask(&mut st, &mut rx, "c1", "p", "turn.prompt", json!({"text": "버림", "stagedImages": [{"id": discarded}]}));
        assert_eq!(after["error"]["code"], json!("image_upload_unavailable"), "버린 업로드를 교환했습니다");
        let _kept = uploaded(&mut st, &mut rx, "c1", &small_png());
        assert_eq!(st.images.len(), 1, "열린 업로드가 하나여야 합니다");
        st.on_incoming(Incoming::Closed { conn: "c1".into() });
        assert_eq!(st.images.len(), 0, "연결이 닫히면 그 연결의 업로드가 없어져야 합니다");
    }

    #[test]
    fn 이미지_제어의_입력이_객체가_아니면_거절한다() {
        let (mut st, mut rx) = state();
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"a","operation":"turn.image.begin"}"#));
        assert_eq!(sent(&mut rx), vec![json!({"type": "control_response", "id": "a", "ok": false, "error": {"code": "invalid_input", "message": "Control input must be an object."}})], "객체가 아닌 입력의 오류가 원본과 다릅니다");
    }

    fn query_response(st: &mut State, query: &str, extra: &str) -> Value {
        st.query("q", &frame(&format!(r#"{{"type":"query_request","id":"q","query":"{query}"{extra}}}"#)))
    }

    fn git(dir: &Path, args: &[&str]) {
        let done = std::process::Command::new("git").args(["-c", "user.name=probe", "-c", "user.email=probe@example.invalid"]).args(args).current_dir(dir).output().unwrap();
        assert!(done.status.success(), "git {args:?} 실패: {}", String::from_utf8_lossy(&done.stderr));
    }

    #[test]
    fn 작업_조회는_원본의_빈_상태_한_항목을_낸다() {
        let (mut st, _rx) = state();
        let first = query_response(&mut st, "runtime.jobs.list", r#","input":{}"#);
        assert_eq!(first["page"]["complete"], json!(true));
        assert_eq!(first["page"]["revision"], json!("1"));
        let items = first["page"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1, "항목은 한 개여야 합니다");
        assert_eq!(items[0].to_string(), r#"{"running":[],"recent":[],"delivery":{"queued":0,"delivering":false,"pendingJobIds":[],"deadLettered":0}}"#, "키 차례나 값이 원본과 다릅니다");
        let alias = query_response(&mut st, "Q25", r#","input":{}"#);
        assert_eq!(alias["page"], first["page"], "Q25 별칭과 내용이 바뀌지 않았으면 판도 같아야 합니다");
    }

    #[test]
    fn 권한_제어와_조회는_원본_응답과_오류_문구를_낸다() {
        let (mut st, mut rx) = state();
        let err = |v: &Value| (v["error"]["code"].as_str().unwrap_or("").to_string(), v["error"]["message"].as_str().unwrap_or("").to_string());
        let invalid = |m: &str| ("invalid_input".to_string(), m.to_string());
        assert_eq!(control(&mut st, &mut rx, "permission_mode.set", r#"{"mode":"ask"}"#)["error"], json!({"code": "invalid_input", "message": "permission_mode.set requires prompt, allow, or deny."}));
        assert_eq!(control(&mut st, &mut rx, "permission_mode.set", r#"{"mode":"deny"}"#)["result"], json!({"changed": true, "mode": "deny"}));
        assert_eq!(control(&mut st, &mut rx, "permission_mode.set", r#"{"mode":"allow"}"#)["result"], json!({"changed": true, "mode": "allow"}));
        assert_eq!(err(&control(&mut st, &mut rx, "permission.respond", "[]")), invalid("Control input must be an object."));
        assert_eq!(err(&control(&mut st, &mut rx, "permission.channel.set", r#"{"enabled":1}"#)), invalid("configure requires exactly { enabled: boolean }"));
        assert_eq!(err(&control(&mut st, &mut rx, "permission.respond", r#"{"sessionId":"x","id":"y","optionId":"z"}"#)), invalid("Permission response belongs to another session"));
        assert_eq!(err(&control(&mut st, &mut rx, "permission.respond", r#"{"sessionId":"s","id":"y","optionId":"z"}"#)), invalid("Permission request is stale or already answered"));
        assert_eq!(control(&mut st, &mut rx, "permission.channel.set", r#"{"enabled":true}"#)["result"], json!({"enabled": true}));
        assert_eq!(st.permissions.mode(), crate::permission::Mode::Prompt);

        // 조회: 판 번호 없이 `result`, 별칭 Q33, 입력·커서 검사.
        let listed = query_response(&mut st, "permission.requests.list", r#","input":{}"#);
        assert_eq!(listed["result"], json!({"sessionId": "s", "enabled": true, "requests": []}));
        assert!(listed.get("page").is_none());
        assert_eq!(query_response(&mut st, "Q33", "")["result"]["enabled"], json!(true));
        assert_eq!(err(&query_response(&mut st, "Q33", r#","input":[]"#)), invalid("Permission query input must be an empty object."));
        assert_eq!(err(&query_response(&mut st, "Q33", r#","input":null"#)).1, "Permission query input must be an empty object.");
        assert_eq!(err(&query_response(&mut st, "Q33", r#","input":{"x":1}"#)), invalid("list accepts only an empty object or undefined"));
        assert_eq!(err(&query_response(&mut st, "Q33", r#","input":{},"cursor":"c""#)), invalid("Permission requests do not support cursors."));
        assert_eq!(err(&query_response(&mut st, "Q33", r#","input":{},"cursor":"""#)), invalid("cursor must be a non-empty string"));
    }

    #[test]
    fn 질문_조회는_늘_빈_목록이고_입력은_비어_있어야_한다() {
        let (mut st, _rx) = state();
        let listed = query_response(&mut st, "ask.requests.list", r#","input":{}"#);
        assert_eq!(listed["page"], json!({"items": [], "complete": true, "revision": "1"}));
        assert_eq!(query_response(&mut st, "Q34", "")["page"]["items"], json!([]), "입력이 없어도 됩니다");
        let error = |response: Value| (response["error"]["code"].as_str().unwrap().to_string(), response["error"]["message"].as_str().unwrap().to_string());
        assert_eq!(error(query_response(&mut st, "ask.requests.list", r#","input":{"x":1}"#)), ("invalid_input".into(), "ask.requests.list accepts only empty input.".into()));
        assert_eq!(error(query_response(&mut st, "ask.requests.list", r#","input":null"#)), ("invalid_input".into(), "Ask query input must be an empty object.".into()));
        assert_eq!(error(query_response(&mut st, "ask.requests.list", r#","input":{},"cursor":"""#)), ("invalid_input".into(), "cursor must be a non-empty string".into()));
        assert_eq!(error(query_response(&mut st, "ask.requests.list", r#","input":{},"cursor":"x""#)).0, "invalid_cursor");
        assert_eq!(error(query_response(&mut st, "runtime.jobs.list", r#","input":{"checkpointToken":"t"}"#)), ("invalid_input".into(), "checkpointToken is only supported on transcript.list and session.checkpoint".into()));
    }

    #[test]
    fn 질문_답은_입력을_검사한_뒤_대기_질문이_없으면_stale_request다() {
        let (mut st, mut rx) = state();
        let stale = json!({"code": "stale_request", "message": "Ask request is no longer pending in this session."});
        assert_eq!(ask(&mut st, &mut rx, "c1", "a1", "ask.answer", json!({"id": "x1", "answer": "예"}))["error"], stale);
        // answer 모양(문자열이 아닌 값 등)은 대기 질문을 찾은 뒤에야 검사하므로 질문이 없으면 stale이다.
        assert_eq!(ask(&mut st, &mut rx, "c1", "a2", "ask.answer", json!({"id": "x1", "answer": null}))["error"], stale);
        let invalid = json!({"code": "invalid_input", "message": "ask.answer requires exactly id and answer."});
        for (n, input) in [json!({"id": "x1"}), json!({"answer": "예"}), json!({"id": "  ", "answer": "예"}), json!({"id": 3, "answer": "예"}), json!({"id": "x1", "answer": "예", "extra": 1})].into_iter().enumerate() {
            assert_eq!(ask(&mut st, &mut rx, "c1", &format!("b{n}"), "ask.answer", input.clone())["error"], invalid, "{input}");
        }
        assert_eq!(ask(&mut st, &mut rx, "c1", "c", "ask.answer", json!([]))["error"], json!({"code": "invalid_input", "message": "Control input must be an object."}));
    }

    #[test]
    fn 변경_조회는_git_diff를_파일마다_나눠_원본_규칙대로_낸다() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            std::fs::write(dir.join(name), format!("{name} 원본\n")).unwrap();
        }
        git(dir, &["add", "a.txt", "b.txt", "c.txt"]);
        git(dir, &["commit", "-q", "-m", "첫 커밋"]);
        let (mut st, _rx) = state();
        st.cwd = dir.display().to_string();
        let clean = query_response(&mut st, "diff.list_files", r#","input":{}"#);
        assert_eq!(clean["page"], json!({"items": [], "complete": true, "revision": "1"}), "고친 것이 없으면 빈 목록입니다");
        // 수정·삭제·추적 안 함·`add -N`(추가).
        std::fs::write(dir.join("a.txt"), "a.txt 원본\n고침\n").unwrap();
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        std::fs::write(dir.join("d.txt"), "추적 안 함\n").unwrap();
        std::fs::write(dir.join("e.txt"), "새 파일\n").unwrap();
        git(dir, &["add", "-N", "e.txt"]);
        let listed = query_response(&mut st, "Q06", r#","input":{}"#);
        assert_eq!(listed["page"]["revision"], json!("2"), "내용이 바뀌었으니 판이 올라야 합니다");
        let items = listed["page"]["items"].as_array().unwrap();
        let paths: Vec<&str> = items.iter().map(|i| i["path"].as_str().unwrap()).collect();
        assert_eq!(paths, ["a.txt", "b.txt", "e.txt"], "git 순서대로 나오고 추적 안 하는 d.txt는 없어야 합니다");
        for item in items {
            assert_eq!(item["id"], item["path"]);
            assert_eq!(item.as_object().unwrap().keys().collect::<Vec<_>>(), ["id", "path", "body"], "키 차례");
        }
        let body = |n: usize| items[n]["body"].as_str().unwrap();
        assert!(body(0).starts_with("diff --git a/a.txt b/a.txt\n") && body(0).contains("+고침\n"));
        assert!(body(1).contains("deleted file mode"), "삭제: {}", body(1));
        assert!(body(2).starts_with("diff --git a/e.txt b/e.txt\n") && body(2).contains("new file mode") && body(2).contains("+새 파일\n"), "추가: {}", body(2));
    }

    #[test]
    fn 변경_조회는_git_작업_트리가_아니면_원본_오류를_낸다() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut st, _rx) = state();
        st.cwd = tmp.path().display().to_string();
        let response = query_response(&mut st, "diff.list_files", r#","input":{}"#);
        assert_eq!(response, json!({"type": "query_response", "id": "q", "ok": false, "error": {"code": "not_git_repository", "message": "diff queries require a Git working tree"}}));
    }

    #[test]
    fn diff_머리에서_경로를_원본_정규식처럼_뽑는다() {
        assert_eq!(diff_header_path("a/x.txt b/x.txt"), Some("x.txt"));
        assert_eq!(diff_header_path("a/dir/x y.txt b/dir/x y.txt"), Some("dir/x y.txt"));
        assert_eq!(diff_header_path(r#""a/x\ty" "b/x\ty""#), None, "따옴표 머리는 매치하지 않아 머리 전체가 경로가 된다");
        assert_eq!(split_diff_sections("diff --git a/1 b/1\n+x\ndiff --git a/2 b/2\n"), ["a/1 b/1\n+x\n", "a/2 b/2\n"]);
        assert!(split_diff_sections("").is_empty());
    }

    #[test]
    fn 폴더_옮기기는_없는_경로를_internal로_거절하고_성공하면_다음_실행에_반영한다() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let sub = root.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let (mut st, mut rx) = state();
        st.cwd = root.display().to_string();
        st.session_cwd = root.display().to_string();
        let failed = ask(&mut st, &mut rx, "c1", "c1", "session.cwd.move", json!({"path": root.join("nonexistent-dir")}));
        assert_eq!(failed["error"], json!({"code": "internal", "message": "Control operation failed."}));
        assert!(st.runtime_ops.is_empty(), "실패한 옮기기는 반영하지 않습니다");
        // 폴더가 아닌 경로도 같은 오류다.
        std::fs::write(root.join("file.txt"), "x").unwrap();
        assert_eq!(ask(&mut st, &mut rx, "c1", "c2", "session.cwd.move", json!({"path": root.join("file.txt")}))["error"]["code"], json!("internal"));
        let moved = ask(&mut st, &mut rx, "c1", "c3", "session.cwd.move", json!({"path": sub}));
        assert_eq!(moved["result"], json!({"moved": true, "cwd": sub.display().to_string()}));
        assert!(matches!(st.runtime_ops.as_slice(), [RuntimeOp::MoveCwd(target)] if *target == sub));
        // 같은 곳으로 또 옮기면 아무것도 하지 않고 지금 cwd를 돌려준다.
        let again = ask(&mut st, &mut rx, "c1", "c4", "session.cwd.move", json!({"path": sub}));
        assert_eq!(again["result"], json!({"moved": true, "cwd": sub.display().to_string()}));
        assert_eq!(st.runtime_ops.len(), 1);
        // 원본 `session.metadata`의 cwd는 시작 때의 폴더 그대로다(실측).
        let metadata = query_response(&mut st, "session.metadata", r#","input":{}"#);
        assert_eq!(metadata["page"]["items"][0]["cwd"], json!(root.display().to_string()));
        assert_eq!(ask(&mut st, &mut rx, "c1", "c5", "session.cwd.move", json!(null))["error"], json!({"code": "invalid_input", "message": "Control input must be an object."}));
    }

    #[test]
    fn 옮기기를_반영하면_실행기의_cwd와_세션_파일_위치가_바뀐다() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let paths = Paths::with_agent_dir(root.join(".gjc").join("agent"));
        std::fs::create_dir_all(paths.agent_dir()).unwrap();
        std::fs::write(paths.models_yml(), "providers:\n  mock:\n    baseUrl: https://x\n    auth: none\n    api: openai-responses\n    models: [{id: m}]\n").unwrap();
        let (from, to) = (root.join("from"), root.join("to"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let args = Args { model: Some("mock/m".into()), ..Default::default() };
        let selection = crate::runtime::Selection::resolve(&args, &paths, &from).unwrap();
        let mut rt = Runtime::start(selection, &args, &paths, &from, true);
        rt.flush();
        let old_file = rt.session.as_ref().unwrap().file().to_path_buf();
        assert!(old_file.exists(), "시작 엔트리가 디스크에 있어야 합니다");
        let registry = gjc_session::ModelRegistry::load(&paths).unwrap();
        apply_runtime_ops(&mut rt, vec![RuntimeOp::MoveCwd(to.clone())], None, &registry, &paths);
        assert_eq!(rt.cwd(), to, "도구가 쓰는 cwd가 바뀌어야 합니다");
        let new_file = rt.session.as_ref().unwrap().file().to_path_buf();
        assert_eq!(new_file.parent().unwrap(), paths.session_dir(&to), "세션 파일은 새 cwd의 세션 폴더로 갑니다");
        assert!(new_file.exists() && !old_file.exists(), "옮긴 뒤 옛 파일은 없어야 합니다");
        let reopened = gjc_session::SessionManager::open(&new_file).unwrap();
        assert_eq!(reopened.cwd(), Some(to.to_str().unwrap()), "헤더의 cwd가 새 경로로 다시 쓰여야 합니다");
    }

    #[test]
    fn 목표_제어는_원본_응답_모양을_낸다() {
        let (mut st, mut rx) = state();
        let goal = |st: &mut State, rx: &mut UnboundedReceiver<String>, input: &str| control(st, rx, "mode.goal.operate", input);
        // 돌려줄 값이 없으면 result 칸이 아예 없다(원본: `result: undefined`는 JSON에서 빠진다).
        for input in [r#"{"op":"get"}"#, r#"{"op":"pause"}"#, r#"{"op":"drop"}"#, r#"{"op":"bogus"}"#, "{}"] {
            assert_eq!(goal(&mut st, &mut rx, input), json!({"type": "control_response", "id": "x", "ok": true}), "{input}");
        }
        let error = |response: Value| (response["error"]["code"].as_str().unwrap().to_string(), response["error"]["message"].as_str().unwrap().to_string());
        let invalid = |message: &str| ("invalid_input".to_string(), message.to_string());
        assert_eq!(error(goal(&mut st, &mut rx, r#"{"op":"resume"}"#)), invalid("No paused goal."));
        assert_eq!(error(goal(&mut st, &mut rx, r#"{"op":"complete"}"#)), invalid("cannot complete goal because no goal is active"));
        assert_eq!(error(goal(&mut st, &mut rx, r#"{"op":"create"}"#)), invalid("objective is required when op=create"));
        assert_eq!(error(goal(&mut st, &mut rx, r#"{"op":"create","objective":5}"#)), invalid("e.trim is not a function. (In 'e.trim()', 'e.trim' is undefined)"));
        assert_eq!(error(control(&mut st, &mut rx, "mode.goal.operate", "[]")), invalid("Control input must be an object."));

        let created = goal(&mut st, &mut rx, r#"{"op":"create","objective":"  시험 목표  "}"#);
        let result = &created["result"];
        assert_eq!(result.as_object().unwrap().keys().collect::<Vec<_>>(), ["enabled", "mode", "goal"]);
        assert_eq!((&result["enabled"], &result["mode"]), (&json!(true), &json!("active")));
        assert_eq!(result["goal"]["objective"], json!("시험 목표"));
        assert_eq!(result["goal"]["provenance"], json!({"source": "user"}));
        assert_eq!(goal(&mut st, &mut rx, r#"{"op":"get"}"#)["result"], *result);
        assert_eq!(error(goal(&mut st, &mut rx, r#"{"op":"create","objective":"또"}"#)), invalid("cannot create a new goal because this session already has a goal"));
        let paused = goal(&mut st, &mut rx, r#"{"op":"pause"}"#);
        assert_eq!((&paused["result"]["enabled"], &paused["result"]["goal"]["status"]), (&json!(false), &json!("paused")));
        assert_eq!(error(goal(&mut st, &mut rx, r#"{"op":"pause"}"#)), invalid("cannot pause a goal that is not active (current status: paused)"));
        let completed = goal(&mut st, &mut rx, r#"{"op":"complete"}"#);
        assert_eq!(completed["result"]["status"], json!("complete"), "complete는 목표 객체만 돌려줍니다");
        assert!(completed["result"].get("enabled").is_none());
        let dropped = goal(&mut st, &mut rx, r#"{"op":"drop"}"#);
        assert_eq!(dropped["result"]["status"], json!("dropped"), "drop은 목표 객체만 돌려줍니다");
        assert_eq!(goal(&mut st, &mut rx, r#"{"op":"get"}"#), json!({"type": "control_response", "id": "x", "ok": true}));
    }
    #[test]
    fn 한_번도_돌지_않은_세션의_steer는_follow_up_줄에서_다음_프롬프트를_기다린다() {
        let (mut st, mut rx) = state();
        control(&mut st, &mut rx, "turn.steer", r#"{"text":"S0"}"#);
        assert!(st.queue.is_empty(), "이력이 없으면 실행을 열지 않습니다");
        let listed = st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"queue.messages.list","input":{}}"#));
        assert_eq!(listed["page"]["items"], json!([{"id": "followUp:1", "text": "S0", "mode": "followUp", "label": "Queued"}]), "steer는 followUp 항목으로 서야 합니다");
    }

    #[test]
    fn 줄_편집은_기록_있는_항목을_cancelled로_끝내고_update는_줄_끝에_다시_세운다() {
        let (mut st, mut rx) = state();
        st.active = Some(new_active(None));
        control(&mut st, &mut rx, "turn.prompt", r#"{"text":"P1","clientRef":"c1"}"#);
        control(&mut st, &mut rx, "turn.follow_up", r#"{"text":"F1"}"#);
        // 앞에 follow-up이 서 있으면 busy 프롬프트도 follow-up 줄로 간다.
        control(&mut st, &mut rx, "turn.prompt", r#"{"text":"P2"}"#);
        let ids = queue_ids(&st);
        assert_eq!(ids, ["steer:1", "followUp:2", "followUp:3"], "순번을 공유하고 steer가 앞입니다");
        let moved = control(&mut st, &mut rx, "queue.message.move", r#"{"id":"followUp:2","after":"followUp:3"}"#);
        assert_eq!(moved["result"], json!({"moved": true}), "follow-up 둘의 자리를 바꿉니다");
        assert_eq!(control(&mut st, &mut rx, "queue.message.move", r#"{"id":"followUp:2","after":"x"}"#)["error"]["code"], "invalid_position", "끝에서 더 내릴 수 없습니다");
        let removed = control(&mut st, &mut rx, "queue.message.remove", r#"{"id":"steer:1"}"#);
        assert_eq!(removed["result"], json!({"removed": "P1"}), "뺀 항목의 글을 돌려줍니다");
        let c1 = st.records.iter().find(|r| r.client_ref.as_deref() == Some("c1")).unwrap();
        assert!(c1.status == Status::Failed, "줄에서 뺀 프롬프트의 기록은 실패로 끝납니다");
        assert_eq!(c1.outcome.as_ref().unwrap()["providerCode"], "cancelled", "원본은 providerCode cancelled를 적습니다");
        let updated = control(&mut st, &mut rx, "queue.message.update", r#"{"id":"followUp:3","patch":{"text":"새 글"}}"#);
        assert_eq!(updated["result"], json!({"updated": true}), "update는 성공합니다");
        assert_eq!(queue_ids(&st), ["followUp:2", "followUp:4"], "새 글은 새 순번으로 줄 끝에 섭니다");
        let bad = control(&mut st, &mut rx, "queue.message.update", r#"{"id":"followUp:4","patch":{"text":5}}"#);
        assert_eq!(bad["error"]["code"], "invalid_message", "글이 문자열이 아니면 거절합니다");
        assert_eq!(queue_ids(&st), ["followUp:2"], "거절돼도 앞의 항목은 이미 빠졌습니다(원본 순서)");
    }

    #[test]
    fn 모드_설정은_원본_오류_문구를_따른다() {
        let (mut st, mut rx) = state();
        assert_eq!(control(&mut st, &mut rx, "queue.steering_mode.set", r#"{"mode":"all"}"#)["result"], json!({"changed": true}), "all은 받습니다");
        assert_eq!(lock(&st.steer).take_steering().len(), 0, "빈 줄입니다");
        let bad = control(&mut st, &mut rx, "queue.tool_interrupt_policy.set", r#"{"mode":"immediate"}"#);
        assert_eq!(bad["error"], json!({"code": "unavailable", "message": "queue.tool_interrupt_mode.set is unavailable without an installed session seam."}), "원본은 종류 이름으로 적습니다");
        let clear = control(&mut st, &mut rx, "context.clear", "{}");
        assert_eq!(clear["error"], json!({"code": "invalid_input", "message": "confirm: true is required for this destructive operation."}), "확인 없이는 지우지 않습니다");
    }

    #[test]
    fn steer_status는_저장된_결과와_원본_검사_순서를_따른다() {
        let (mut st, mut rx) = state();
        st.flow.ready = true;
        let steered = control(&mut st, &mut rx, "turn.steer", r#"{"text":"s","clientRef":"r1"}"#);
        let status = |st: &mut State, input: &str| st.query("q", &frame(&format!(r#"{{"type":"query_request","id":"q","query":"turn.steer_status","input":{input}}}"#)));
        let known = status(&mut st, r#"{"clientRef":"r1"}"#);
        assert_eq!(known["result"]["status"], "accepted", "받아들인 steer의 상태입니다");
        assert!(known["result"].get("accepted").is_none(), "조회 결과에는 accepted 칸이 없습니다");
        assert_eq!(known["result"]["commandId"], steered["result"]["commandId"], "같은 commandId입니다");
        assert_eq!(status(&mut st, r#"{"clientRef":"nope"}"#)["result"], json!({"status": "unknown"}), "모르는 clientRef는 unknown입니다");
        assert_eq!(status(&mut st, "{}")["error"]["message"], "turn.steer_status requires a commandId/turnId pair or a clientRef.", "선택자가 없으면 거절합니다");
        assert_eq!(status(&mut st, r#"{"commandId":"a"}"#)["error"]["message"], "commandId and turnId must be provided together.", "쌍이 아니면 거절합니다");
        assert_eq!(status(&mut st, r#"{"x":1}"#)["error"]["message"], "turn.steer_status does not accept selector field \"x\".", "다른 필드는 거절합니다");
    }

    #[test]
    fn abort_and_prompt는_주인이_아니면_steer로_물러난다() {
        let (mut st, mut rx) = state();
        let mut active = new_active(None);
        active.record = Some(st.new_record(None));
        active.conn = "owner".into();
        st.active = Some(active);
        let stepped = control_as(&mut st, &mut rx, "c1", "turn.abort_and_prompt", r#"{"text":"교체"}"#, r#","idempotencyKey":"k""#);
        assert_eq!(stepped["result"]["aborted"], false, "주인이 아니면 멈추지 않습니다");
        assert_eq!(stepped["result"]["queuedAs"], "steer", "steer로 물러납니다");
        let again = control_as(&mut st, &mut rx, "c1", "turn.abort_and_prompt", r#"{"text":"교체"}"#, r#","idempotencyKey":"k""#);
        assert_eq!(again["result"]["commandId"], stepped["result"]["commandId"], "같은 키의 재시도는 앞 결과를 돌려줍니다");
        assert_eq!(lock(&st.steer).queue.len(), 1, "steer는 한 번만 섭니다");
        let owner = st.active.as_mut().unwrap();
        owner.conn = "c1".into();
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"y","operation":"turn.abort_and_prompt","input":{"text":"새로"}}"#));
        assert!(sent(&mut rx).is_empty(), "주인이면 새 실행이 시작될 때 답합니다");
        assert!(st.active.as_ref().unwrap().cancel.is_cancelled(), "주인이면 도는 실행을 멈춥니다");
        assert_eq!(st.queue.len(), 1, "새 프롬프트가 줄에 섭니다");
    }

    #[test]
    fn config_patch는_검증을_거쳐_전역_설정에_쓰고_판_번호를_올린다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join("agent"));
        let (mut st, mut rx) = state();
        st.meta.paths = Some(paths.clone());
        let err = |st: &mut State, rx: &mut UnboundedReceiver<String>, patch: Value| -> (Value, Value) {
            let r = ask(st, rx, "c1", "p", "config.patch", json!({"patch": patch}));
            (r["error"]["code"].clone(), r["error"]["message"].clone())
        };
        assert_eq!(err(&mut st, &mut rx, json!({"x": 1})), (json!("invalid_input"), json!("config.patch rejects invalid settings: x (Setting is not recognized by this version.)")));
        assert_eq!(err(&mut st, &mut rx, json!("x")), (json!("invalid_input"), json!("config.patch requires an object.")));
        assert_eq!(err(&mut st, &mut rx, json!({"a": {"apiKey": 1}})).1, json!("config.patch rejects secret fields at the SDK host."));
        assert!(!paths.config_yml().exists(), "거절된 패치는 파일을 만들지 않습니다");
        let empty = ask(&mut st, &mut rx, "c1", "p", "config.patch", json!({"patch": {}}));
        assert_eq!(empty["result"], json!({"patched": [], "revision": "1"}));
        let ok = ask(&mut st, &mut rx, "c1", "p", "config.patch", json!({"patch": {"tasks.todoClearDelay": 5}}));
        assert_eq!(ok["result"], json!({"patched": ["tasks.todoClearDelay"], "revision": "2"}));
        let yml = std::fs::read_to_string(paths.config_yml()).unwrap();
        assert!(yml.contains("tasks:") && yml.contains("todoClearDelay: 5"), "전역 config.yml에 중첩 키로 써야 합니다: {yml}");
        let config = st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"config.list/get","input":{}}"#));
        assert_eq!(config["page"]["items"][0]["tasks.todoClearDelay"], json!(5), "config.list/get은 얹은 값을 덮어 냅니다");
    }

    #[test]
    fn extension_set_enabled는_끄면_목록에_더하고_켜면_뺀다() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join("agent"));
        let (mut st, mut rx) = state();
        st.cwd = tmp.path().join("work").display().to_string();
        st.meta.paths = Some(paths.clone());
        let off = ask(&mut st, &mut rx, "c1", "e", "extension.set_enabled", json!({"id": "x", "on": false}));
        assert_eq!(off["result"], json!({"changed": true, "enabled": false}));
        assert!(std::fs::read_to_string(paths.config_yml()).unwrap().contains("- x"));
        let on = ask(&mut st, &mut rx, "c1", "e", "extension.set_enabled", json!({"id": "x", "on": true}));
        assert_eq!(on["result"], json!({"changed": true, "enabled": true}));
        assert!(!std::fs::read_to_string(paths.config_yml()).unwrap().contains("- x"));
    }

    #[test]
    fn runtime_reload는_답하지_않고_연결을_끊고_새_세대를_연다() {
        let (mut st, mut rx) = state();
        let before = ask(&mut st, &mut rx, "c1", "r", "runtime.reload", json!({"components": ["skills"]}));
        assert_eq!(before, Value::Null, "원본은 응답 없이 호스트를 다시 띄웁니다");
        assert!(st.meta.reload);
        let previous = st.ring.generation;
        st.restart("새토큰".into(), previous + 5);
        assert_eq!(st.ring.generation, previous + 5, "새 세대는 호출한 쪽이 준 값입니다");
        assert!(!st.meta.reload && st.conns.is_empty(), "연결이 모두 끊겨야 합니다");
        assert_eq!(st.meta.token, "새토큰");
        assert_eq!(st.ring.frames.len(), 1, "새 링은 session_ready 하나로 시작합니다");
    }

    #[test]
    fn wave2_ping_pong_ambiguous_query_and_lone_surrogate_sanitization() {
        let (mut st, mut rx) = state();
        assert!(HOST_CAPABILITIES.contains(&"client_ping_pong"));
        st.on_frame("c1", &frame(r#"{"type":"ping","nonce":"n-42"}"#));
        assert_eq!(sent(&mut rx), vec![json!({"type": "pong", "nonce": "n-42"})]);
        st.on_frame("c1", &frame(r#"{"type":"ping","nonce":123}"#));
        assert_eq!(sent(&mut rx)[0]["error"]["message"], json!("ping nonce must be a string."));
        // Ambiguous query_request with "operation" field
        st.on_frame("c1", &frame(r#"{"type":"query_request","id":"q1","query":"Q36","operation":"auth.providers.status"}"#));
        let ambig = sent(&mut rx);
        assert_eq!(ambig[0]["error"], json!({"code": "invalid_input", "message": "Ambiguous query routing fields."}));
        // Lone surrogate escape sanitized on Incoming::Text
        st.on_incoming(Incoming::Text {
            conn: "c1".into(),
            text: r#"{"type":"ping","nonce":"hi\ud800there"}"#.into(),
        });
        let pong = sent(&mut rx);
        assert_eq!(pong[0]["type"], json!("pong"));
        assert_eq!(pong[0]["nonce"], json!("hi\u{fffd}there"));
    }

    #[test]
    fn wave2_secure_local_gate_enforces_hmac_replay_fence_and_no_idempotency_key() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join("agent"));
        let (mut st, mut rx) = state();
        st.meta.paths = Some(paths.clone());
        st.meta.token = "tok-sec".into();
        let authority = gjc_sdk::secure_local::get_secure_local_authority(paths.agent_dir()).unwrap();
        st.secure_local_authority = Some(authority.clone());

        // runtime.capabilities separates secureLocalOperations (17 ops incl. auth.login) from operations
        // and gates mcp.* on mcp_manager_bound (matching upstream session-client-controls.ts:70-80)
        let caps = st.query("q", &frame(r#"{"type":"query_request","id":"q","query":"runtime.capabilities","input":{}}"#));
        let cap_obj = &caps["page"]["items"][0];
        let ops: Vec<&str> = cap_obj["operations"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert!(!ops.contains(&"auth.login"));
        assert!(!ops.contains(&"auth.providers.status"));
        assert!(!ops.contains(&"provider.endpoint.set"));
        assert!(!ops.contains(&"mcp.snapshot"));
        assert!(!ops.contains(&"mcp.suspend"));
        assert!(!ops.contains(&"mcp.resume"));
        assert!(!ops.contains(&"mcp.reconnect"));
        let sec_ops: Vec<&str> = cap_obj["secureLocalOperations"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(sec_ops.len(), 17);
        assert!(sec_ops.contains(&"auth.login"));
        assert!(sec_ops.contains(&"auth.providers.status"));
        assert!(sec_ops.contains(&"provider.endpoint.set"));
        // With MCP manager bound, all 4 mcp.* operations appear
        st.meta.mcp_manager_bound = true;
        let caps_mcp = st.query("q_mcp", &frame(r#"{"type":"query_request","id":"q_mcp","query":"runtime.capabilities","input":{}}"#));
        let ops_mcp: Vec<&str> = caps_mcp["page"]["items"][0]["operations"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(ops_mcp.len(), ops.len() + 4);
        assert!(ops_mcp.contains(&"mcp.snapshot"));
        assert!(ops_mcp.contains(&"mcp.suspend"));
        assert!(ops_mcp.contains(&"mcp.resume"));
        assert!(ops_mcp.contains(&"mcp.reconnect"));
        st.meta.mcp_manager_bound = false;

        // Unsigned secure-local request is rejected
        st.on_frame("c1", &frame(r#"{"type":"query_request","id":"q1","connectionId":"c1","query":"auth.providers.status","input":{}}"#));
        assert_eq!(sent(&mut rx)[0]["error"]["code"], json!("operation_prohibited"));

        // Properly signed query succeeds once, replay is rejected
        let mut qframe = frame(r#"{"type":"query_request","id":"q2","connectionId":"c1","query":"auth.providers.status","input":{}}"#);
        let proof = gjc_sdk::secure_local::sign_secure_local_frame(&authority, "tok-sec", &qframe).unwrap();
        qframe.insert(gjc_sdk::secure_local::SECURE_LOCAL_PROOF_FIELD.into(), json!(proof));
        st.on_frame("c1", &qframe);
        let ok_resp = sent(&mut rx);
        assert_eq!(ok_resp[0]["ok"], json!(true));
        assert!(ok_resp[0]["result"].as_array().is_some_and(|a| !a.is_empty()));
        // Replay rejected
        st.on_frame("c1", &qframe);
        assert_eq!(sent(&mut rx)[0]["error"]["code"], json!("operation_prohibited"));

        // Signed control_request with idempotencyKey is rejected with invalid_input
        let mut cframe = frame(r#"{"type":"control_request","id":"c1","connectionId":"c1","operation":"auth.apiKey.store","idempotencyKey":"k1","input":{"provider":"openai","apiKey":"sk-test"}}"#);
        let proof2 = gjc_sdk::secure_local::sign_secure_local_frame(&authority, "tok-sec", &cframe).unwrap();
        cframe.insert(gjc_sdk::secure_local::SECURE_LOCAL_PROOF_FIELD.into(), json!(proof2));
        st.on_frame("c1", &cframe);
        let idemp_err = sent(&mut rx);
        assert_eq!(idemp_err[0]["error"], json!({"code": "invalid_input", "message": "Authorization controls do not accept idempotency keys."}));
    }

    #[test]
    fn wave2_ask_answer_unchained_and_attached_clients_exclude_observer() {
        let (mut st, mut rx) = state();
        st.active = Some(active_of(None, "c1"));
        // model.set defers behind active turn
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"m1","operation":"model.set","input":{"id":"mock/r"}}"#));
        assert_eq!(st.meta.deferred.len(), 1);
        // ask.answer bypasses deferred chain (#7757)
        st.on_frame("c1", &frame(r#"{"type":"control_request","id":"a1","operation":"ask.answer","input":{"id":"missing","answer":"yes"}}"#));
        assert_eq!(st.meta.deferred.len(), 1);
        assert_eq!(sent(&mut rx)[0]["error"]["code"], json!("stale_request"));

        // Observer capability excluded from attached_clients (#8161)
        assert_eq!(st.attached_clients(), 1);
        st.on_frame("c1", &frame(r#"{"type":"hello","protocolVersion":3,"capabilities":["session_host_observer_v1"]}"#));
        assert_eq!(st.attached_clients(), 0);
    }

    #[test]
    fn wave2_session_close_if_idle_and_live_session_and_revise() {
        let (mut st, mut rx) = state();
        st.meta.close_capability = Some("cap-close".into());
        st.meta.revise_capability = Some("cap-revise".into());
        // Busy session rejects session.close with ifIdle: true
        st.active = Some(active_of(None, "c1"));
        let busy_close = ask(&mut st, &mut rx, "c1", "cl1", "session.close", json!({"__gjcBrokerCloseCapability": "cap-close", "ifIdle": true}));
        assert_eq!(busy_close["error"]["code"], json!("busy"));
        assert!(!st.meta.close_requested);
        st.active = None;
        let ok_close = ask(&mut st, &mut rx, "c1", "cl2", "session.close", json!({"__gjcBrokerCloseCapability": "cap-close", "ifIdle": true}));
        assert_eq!(ok_close["result"], json!({"closing": true}));
        assert!(st.meta.close_requested);

        // live_session refusal on declared live_session control
        st.controls.held_owner = Some(gjc_sdk::client_controls::SessionHolder { surface: "terminal".into(), pid: 4321 });
        let held = ask(&mut st, &mut rx, "c1", "ls1", "thinking.set", json!({"level": "high"}));
        assert_eq!(held["error"]["code"], json!("live_session"));
        assert_eq!(held["error"]["holder"], json!({"surface": "terminal", "pid": 4321}));
        st.controls.held_owner = None;

        // session.revise requires revise capability
        let unauth = ask(&mut st, &mut rx, "c1", "rv0", "session.revise", json!({"sessionId": "s", "entryId": "u1", "action": "select"}));
        assert_eq!(unauth["error"]["code"], json!("operation_prohibited"));
        // Seed entries and select branch without regeneration (#7793)
        {
            let mut entries = st.meta.entries.lock().unwrap();
            entries.push(Arc::new(json!({"type": "message", "id": "u1", "parentId": null, "timestamp": "2026-01-01T00:00:00Z", "message": {"role": "user", "content": "hi"}})));
            entries.push(Arc::new(json!({"type": "message", "id": "a1", "parentId": "u1", "timestamp": "2026-01-01T00:00:01Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "hello"}]}})));
        }
        let sel = ask(&mut st, &mut rx, "c1", "rv1", "session.revise", json!({"__gjcBrokerReviseCapability": "cap-revise", "sessionId": "s", "entryId": "u1", "action": "select"}));
        assert_eq!(sel["result"], json!({"selected": true, "status": "selected", "sessionId": "s", "entryId": "u1", "leafEntryId": "a1"}));
    }

    #[test]
    fn wave2_diff_composer_side_activity_and_preferences_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join("hello.txt"), "one\n").unwrap();
        git(dir, &["add", "hello.txt"]);
        git(dir, &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("hello.txt"), "one\ntwo\n").unwrap();
        std::fs::write(dir.join(".env"), "API_KEY=supersecretvalue123456\n").unwrap();

        let (mut st, mut rx) = state();
        st.session_cwd = dir.display().to_string();
        st.cwd = dir.display().to_string();

        // diff.scopes / diff.summary / diff.file with .env withholding
        let scopes = query_response(&mut st, "diff.scopes", r#","input":{}"#);
        assert_eq!(scopes["result"]["scopes"][0]["id"], json!("working-tree"));
        let summary = query_response(&mut st, "diff.summary", r#","input":{"scope":"working-tree"}"#);
        let files = summary["result"]["files"].as_array().unwrap();
        let env_row = files.iter().find(|f| f["path"] == ".env").unwrap();
        assert_eq!(env_row["withheld"], json!(true));
        let hello_row = files.iter().find(|f| f["path"] == "hello.txt").unwrap();
        let hello_ref = hello_row["ref"].as_str().unwrap();
        let detail = query_response(&mut st, "diff.file", &format!(r#","input":{{"ref":"{hello_ref}"}}"#));
        assert!(detail["result"]["body"].as_str().unwrap().contains("+two"));
        assert_eq!(query_response(&mut st, "diff.file", r#","input":{"ref":"stale"}"#)["error"]["code"], json!("stale_ref"));

        // composer.catalog / composer.complete / session.info
        let cat = query_response(&mut st, "composer.catalog", r#","input":{}"#);
        assert!(cat["result"]["commands"].as_array().is_some_and(|c| !c.is_empty()));
        let comp = query_response(&mut st, "composer.complete", r#","input":{"text":"/mo","cursor":3}"#);
        assert!(comp["result"]["items"].as_array().unwrap().iter().any(|i| i["value"] == "model"));
        let bad_cur = query_response(&mut st, "composer.complete", r#","input":{"text":"a😀b","cursor":2}"#);
        assert_eq!(bad_cur["error"]["code"], json!("invalid_input"));
        let info = query_response(&mut st, "session.info", r#","input":{}"#);
        assert_eq!(info["result"]["sessionId"], json!("s"));
        assert_eq!(info["result"]["run"]["state"], json!("idle"));

        // btw.open / btw.read / btw.close
        let opened = ask(&mut st, &mut rx, "c1", "b1", "btw.open", json!({}));
        let cid = opened["result"]["id"].as_str().unwrap().to_string();
        let read_btw = query_response(&mut st, "btw.read", &format!(r#","input":{{"conversationId":"{cid}"}}"#));
        assert_eq!(read_btw["result"]["id"], json!(cid));
        let closed = ask(&mut st, &mut rx, "c1", "b2", "btw.close", json!({"conversationId": cid}));
        assert_eq!(closed["result"], json!({"closed": true}));

        // activity.snapshot + single-use acknowledge CAS + mcp.snapshot
        let act = query_response(&mut st, "activity.snapshot", r#","input":{}"#);
        let ack_ref = act["result"]["ref"].as_str().unwrap();
        assert_eq!(ask(&mut st, &mut rx, "c1", "ac1", "activity.acknowledge", json!({"ref": ack_ref}))["result"], json!({"acknowledged": true}));
        assert_eq!(ask(&mut st, &mut rx, "c1", "ac2", "activity.acknowledge", json!({"ref": ack_ref}))["error"]["code"], json!("not_found"));
        assert_eq!(query_response(&mut st, "mcp.snapshot", r#","input":{}"#)["result"]["scope"], json!("factory_manager_may_be_shared"));

        // model.roles.get / model.role.set / config.write secret rejection
        let roles = query_response(&mut st, "model.roles.get", r#","input":{}"#);
        assert_eq!(roles["result"]["roles"].as_array().unwrap().len(), 4);
        let set_role = ask(&mut st, &mut rx, "c1", "mr1", "model.role.set", json!({"role": "planner", "modelId": "mock/r"}));
        assert_eq!(set_role["result"]["applied"], json!(true));
        let bad_sec = ask(&mut st, &mut rx, "c1", "cw1", "config.write", json!({"scope": "session", "patch": {"apiKey": "x"}}));
        assert_eq!(bad_sec["error"]["code"], json!("secret_field_forbidden"));
        let bad_own = ask(&mut st, &mut rx, "c1", "cw2", "config.write", json!({"scope": "session", "patch": {"session.ownership": "off"}}));
        assert_eq!(bad_own["error"]["code"], json!("invalid_input"));
    }

    #[test]
    fn wave2_secure_local_auth_and_provider_setup_controls_end_to_end() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::with_agent_dir(tmp.path().join("agent"));
        let (mut st, mut rx) = state();
        st.meta.paths = Some(paths.clone());
        st.meta.token = "tok-p".into();
        let authority = gjc_sdk::secure_local::get_secure_local_authority(paths.agent_dir()).unwrap();
        st.secure_local_authority = Some(authority.clone());

        let sign_and_send = |st: &mut State, rx: &mut UnboundedReceiver<String>, mut f: Map<String, Value>| -> Value {
            let proof = gjc_sdk::secure_local::sign_secure_local_frame(&authority, "tok-p", &f).unwrap();
            f.insert(gjc_sdk::secure_local::SECURE_LOCAL_PROOF_FIELD.into(), json!(proof));
            st.on_frame("c1", &f);
            sent(rx).pop().unwrap()
        };

        // provider.presets.list returns all 18 presets
        let presets = sign_and_send(
            &mut st,
            &mut rx,
            frame(r#"{"type":"query_request","id":"p1","connectionId":"c1","query":"provider.presets.list","input":{}}"#),
        );
        assert_eq!(presets["ok"], json!(true));
        assert_eq!(presets["result"].as_array().unwrap().len(), 18);

        // provider.endpoint.get & set for ollama (keyless local server)
        let ep_get = sign_and_send(
            &mut st,
            &mut rx,
            frame(r#"{"type":"query_request","id":"p2","connectionId":"c1","query":"provider.endpoint.get","input":{"provider":"ollama"}}"#),
        );
        assert_eq!(ep_get["result"]["provider"], json!("ollama"));
        assert_eq!(ep_get["result"]["values"]["baseUrl"], json!("http://127.0.0.1:11434"));

        let ep_set = sign_and_send(
            &mut st,
            &mut rx,
            frame(r#"{"type":"control_request","id":"p3","connectionId":"c1","operation":"provider.endpoint.set","input":{"provider":"ollama","values":{"baseUrl":"http://127.0.0.1:11435"}}}"#),
        );
        assert_eq!(ep_set["result"]["saved"], json!(true));
        let ep_after = sign_and_send(
            &mut st,
            &mut rx,
            frame(r#"{"type":"query_request","id":"p4","connectionId":"c1","query":"provider.endpoint.get","input":{"provider":"ollama"}}"#),
        );
        assert_eq!(ep_after["result"]["values"]["baseUrl"], json!("http://127.0.0.1:11435"));
        assert_eq!(ep_after["result"]["keyless"], json!(true));

        // Remote vllm endpoint without key rejected with credential_required
        let vllm_remote = sign_and_send(
            &mut st,
            &mut rx,
            frame(r#"{"type":"control_request","id":"p5","connectionId":"c1","operation":"provider.endpoint.set","input":{"provider":"vllm","values":{"baseUrl":"https://vllm.example.com/v1"}}}"#),
        );
        assert_eq!(vllm_remote["error"]["code"], json!("credential_required"));

        // auth.apiKey.store rejects !command and non-Latin-1 header keys (#8267)
        let bang = sign_and_send(
            &mut st,
            &mut rx,
            frame(r#"{"type":"control_request","id":"a1","connectionId":"c1","operation":"auth.apiKey.store","input":{"provider":"openai","apiKey":"!echo hi"}}"#),
        );
        assert_eq!(bang["error"]["code"], json!("invalid_input"));
        let non_latin1 = sign_and_send(
            &mut st,
            &mut rx,
            frame(r#"{"type":"control_request","id":"a2","connectionId":"c1","operation":"auth.apiKey.store","input":{"provider":"openai","apiKey":"sk-한글키"}}"#),
        );
        assert_eq!(non_latin1["error"]["code"], json!("invalid_key"));
    }

}
