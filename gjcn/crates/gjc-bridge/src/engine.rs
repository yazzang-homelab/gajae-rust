//! 채팅 창 하나와 gjc 세션 하나를 잇는 상태 기계. 전송 계층(디스코드, 텔레그램)은 [`Chat`]을 구현하고 받은 것을 [`Bridge`]에 넘긴다.
//!
//! 전송 계층이 맡는 일: 연결과 인증, 보낸 사람이 허용된 사용자인지 확인, 받은 입력을 글·명령·버튼으로 가르기, 카드를 그 창의 모양으로 그리기.
//! 엔진이 맡는 일: 세션 묶기, 어떤 글을 채팅 창에 보낼지, 질문(ask), 명령 실행.
//!
//! - 채팅 글은 세션에 넣고, 그 턴의 최종 assistant 글을 채팅 창에 보낸다. `all_turns`면 터미널에서 시작한 턴의 답과 질문도 보낸다.
//!   답을 어디서 얻는지는 [`Feed`]가 정한다.
//! - 세션이 질문을 띄우면 카드와 버튼으로 보여 준다. 버튼을 누르거나 번호·글로 답하면 `ask.answer`로 넣는다.
//! - `/new`·`/resume`·`/exit`는 세션 호스트가 받지 않는 일이라 tmux 창에서 gjc를 직접 띄우고 끝낸다([`crate::launch`]).
//!
//! # 본 루프는 세션 호스트를 기다리지 않는다
//!
//! 세션 호스트에 보내는 요청은 모두 따로 스레드에서 하고, 결과는 [`Signal::Done`]으로 본 루프에 돌아와 반영된다([`Bridge::background`]).
//! 호스트가 늦게 답해도 다른 명령·글·버튼은 제때 처리된다. 명령에는 먼저 "처리 중"으로 답해 둔다([`Chat::defer`]).
//!
//! # 세션이 작업 중일 때
//!
//! 원본 호스트는 순서 있는(`ordered`) 제어를 세션마다 한 줄로 처리한다(원본 `sdk/host/control/dispatch.ts:470-481,630-635`).
//! 턴이 도는 동안 보낸 `turn.prompt`와 `model.set`은 그 턴이 끝날 때까지 답하지 않고, 그 뒤에 온 순서 있는 제어(`ask.answer` 포함)를 전부 막는다.
//! 실측: 질문이 떠 있을 때 `model.set`을 보내면 그 뒤의 `ask.answer`가 영영 들어가지 않는다(`appclone/bench/host-ask-deadlock-original.json`).
//! 그래서 작업 중에는 줄을 막는 제어를 보내지 않는다:
//!
//! - 글은 `turn.steer`로 넣는다(줄을 거치지 않는다. TUI에서 작업 중에 Enter를 누른 것과 같다).
//! - `/model 이름`은 기억해 두었다가 턴이 끝나면 바꾼다.
//! - `/skill`·`/retry`·`/compact`·`/clear`는 거절하고 끝난 뒤 다시 하라고 안내한다.
//! - `/stop`(`turn.abort`), 질문의 답, `/effort`, 조회는 작업 중에도 바로 된다.
//!
//! # 스트림을 받지 않을 때([`Feed::Ring`], 기본)의 한계
//!
//! 턴마다 마지막 assistant 글 하나만 보낸다. 답이 나오는 도중에 넣은 글 때문에 턴이 이어지면 앞의 답은 보내지 못한다.
//! 도구 실행과 중간 글은 로그에 남지 않는다. 자세한 것은 [`crate::answer`].
//!
//! # 세션이 만든 이미지와 파일
//!
//! 채팅 창에 답을 보내는 턴이 끝나면, 답에 `![설명](경로)`로 적힌 작업 폴더 안의 파일과 그 턴에 도구가 돌려준 이미지를 붙여 보낸다([`crate::outgoing`]).
//! 파일을 읽는 일도 따로 스레드에서 한다.
//!
//! # 도구 실행 허락
//!
//! `/approve on`으로 켜면 세션이 명령을 실행하기 전에 채팅 창에 묻는다([`crate::permit`]). 요청이 떴다는 이벤트가 없어서
//! 턴이 도는 동안 2초마다 묻는다. 세션 전체의 권한 모드가 바뀌므로(터미널에서 시작한 작업도 허락을 기다린다) 스스로 켜지 않는다.
//! 켜 둔 세션에 다시 붙으면(봇을 다시 띄웠을 때) 이어서 요청을 받는다. 다른 세션으로 옮길 때(`/new`, `/resume`)는 떠나는 세션의 허락 받기를 끈다
//! (켠 채로 두면 그 세션의 명령은 답할 사람 없이 1분 뒤 취소된다). 끄지 못했으면 옮긴 뒤에 알린다.
//!
//! # 계획 모드
//!
//! `/plan on`으로 켜면 세션은 읽기만 하며 계획을 세우고 `resolve` 도구로 승인을 구한다. 원본은 그때 턴을 끊고 터미널에 검토 창을 띄우는데,
//! 그 창은 세션 호스트에 보이지 않고 호스트 조작으로 답할 수도 없다(실측 `appclone/bench/host-plan-original.txt`).
//! 그래서 채팅으로 시킨 턴이 끊겨 끝날 때마다 세션 파일을 보고, 승인을 기다리는 계획이 있으면 계획 글과 승인 카드를 올린다([`crate::plan`]).
//! 승인은 흉내 낸다: 계획 모드를 끄고 원본의 승인 글을 넣어 턴을 시작한다. 원본과 다른 점은 [`crate::plan`]에 있다.
//! 터미널에서 시작한 턴의 계획은 올리지 않는다(검토 창이 그 터미널에 떠 있다). `/plan`으로 볼 수는 있다.
//!
//! 검토를 채팅 창에서 하게 되면 터미널의 검토 창은 닫는다([`ReviewCloser`], 실제로는 세션이 도는 tmux 창에 Esc를 보낸다).
//! 그 창이 떠 있는 동안에는 다음 계획이 승인을 구해도 턴이 끊기지 않고 창 뒤에 밀려, 세션 파일로도 승인 대기를 알 수 없기 때문이다.
//! 닫는 때는 계획을 올릴 때, 승인할 때(턴을 시작하기 전), `/plan off`일 때다. 닫지 못하면 카드에 그 까닭을 적는다.
//!
//! # 목표
//!
//! `/goal`은 원본 TUI의 `/goal`과 같은 말을 받는다(보기·정하기·멈추기·잇기·버리기, `mode.goal.operate`).
//! 원본과 다른 점:
//! - 원본 TUI는 `/goal resume` 뒤에 안에서 만든 이어가기 알림으로 일을 다시 시작한다. 호스트에는 그 조작이 없고
//!   `resume`만으로는 모델을 부르지 않는다(실측 `appclone/bench/host-goal-plan-original.txt`). 그래서 글 한 줄([`GOAL_RESUME_TEXT`])을 넣어 턴을 시작한다.
//! - 원본 TUI는 목표가 진행 중일 때 `/goal set`으로 목표를 바꾼다(`replaceGoal`). 호스트에 바꾸기 조작이 없어 버린 뒤 새로 정하라고 알린다.
//! - 턴이 도는 중에는 목표를 정하거나 잇지 않는다(끝난 뒤 다시 하라고 알린다). 보기·멈추기·버리기는 턴 도중에도 된다.
//! - 목표가 있으면 호스트는 턴이 끝날 때마다 재촉 글을 넣고 턴을 이어 붙인다(`session/agent-session.ts:26039-26076`). 이 반복에는 상한이 없어서
//!   도구 없이 글만 답하는 모델이면 끝없이 돈다(실측 `appclone/bench/host-goal-ring-original.txt`: 10초에 222턴).
//!   채팅으로 시작한 턴에서 이어 붙은 턴이 도구 없이 [`IDLE_TURNS`]번 잇달아 끝나면 목표를 멈추고 알린다.
//!   원본 TUI도 도구 없이 끝난 이어가기 턴 뒤에는 다음 이어가기를 건너뛰려 한다(`goal-mode-controller.ts:230`).
//!
//! # 이어 붙는 턴
//!
//! 호스트가 턴 끝에 스스로 다음 턴을 이어 붙이면(목표 재촉, 알림 글 등) 앞 턴이 끝났다는 이벤트보다 먼저
//! 식별자(`commandId`) 없는 `agent_start`가 온다(원본이 `agent_end`를 미뤄 내보낸다, `session/agent-session.ts:26239`).
//! 그 뒤는 이렇다(실측 `appclone/bench/host-goal-ring-original.txt`).
//!
//! - 목표 재촉: 곧바로 앞 턴의 `agent_end`가 오고, 이어 붙은 턴은 나중에 제 `agent_end`(식별자 없음)로 끝난다.
//! - 명령으로 넣은 턴(`commandId` 있음)의 `agent_start`·`agent_end`는 호스트가 저장한 뒤에 낸다. 그래서 그 턴의 `agent_start`가
//!   첫 모델 호출의 끝보다, 더 늦으면 이어 붙은 턴의 `agent_start`보다도 뒤에 온다. 그때는 늦게 온 시작을 앞 턴의 것으로 보고 그 턴의 끝을 기다린다.
//!   `agent_start` 없이 `agent_end`만 온 턴은 그 끝에서 끝낸다.
//! - 알림 글(뒤로 넘긴 명령의 `<system-notice>` 등): `agent_end`는 앞 턴의 것 하나뿐이다. 이어 붙은 턴의 모델 호출이 끝난 뒤에 오기도 하고 그 전에 오기도 한다.
//!   먼저 오면 목표 재촉과 순서가 같은데 뒤에 끝 이벤트가 더 오지 않는다.
//!
//! 그래서 겹쳐 시작한 턴이 모델 호출을 하나도 끝내기 전에 `agent_end`가 오면 그 끝은 앞 턴의 것이고 이어 붙은 턴이 돌고 있다고 본다.
//! 모델 호출이 먼저 끝나면 같은 턴으로 합쳐진 것으로 본다. 이어 붙은 턴이 도는 동안에는 호스트에 아직 도는지 묻는다
//! ([`CHECK_FIRST`] 뒤, 그다음은 [`CHECK_EVERY`]마다 `Q03`의 `isStreaming`). 끝 이벤트 없이 끝났으면 그때 끝난 것으로 한다.
//!
//! - 이어 붙은 턴은 앞 턴을 잇는다: 앞 턴이 채팅 것이었으면 그 답도 채팅 창에 보낸다.
//! - 스트림을 받지 않을 때 이어 붙은 턴의 답은 `session.last_assistant`로만 얻으므로, 그 턴이 글 없이 끝나 앞 턴과 같은 글이 나오면 보내지 않는다.
//! - 호스트는 이어 붙은 턴을 어느 연결에게도 끊게 해 주지 않는다(시작한 연결만 끊을 수 있는데 그 턴에는 시작한 연결이 없다,
//!   `sdk/host/session-runtime.ts:4890-4912`). 채팅으로 시작한 턴에 이어 붙은 턴이면 `/stop`은 목표를 멈춰 그 턴 뒤로 더 이어가지 않게 한다.
//!
//! 이 추정은 틀릴 수 있다. 도는 턴을 끝난 것으로 보는 경우가 셋이다.
//!
//! - 모델이 몇 ms 안에 답하면(모의 프로바이더) 목표 재촉에서도 모델 호출이 앞 턴의 끝보다 먼저 끝나 합쳐진 턴으로 본다.
//! - 이어 붙는 턴 사이에는 호스트가 잠깐 "돌지 않는다"고 답한다(목표로 이어지는 10초 동안 602번 물어 5번,
//!   `parity/goal_ring_probe.py`의 `GOAL_SAMPLE`). 그래서 한 번 더 물어([`CHECK_AGAIN`] 뒤) 그대로일 때만 끝난 것으로 본다.
//! - 이벤트를 놓치면 그 뒤의 식별자 없는 시작을 새 턴으로 보므로, 뒤이어 오는 앞 턴의 끝에 그 턴을 끝낸다.
//!
//! 어느 경우든 호스트는 곧 다음 턴을 이어 붙인다. 그래서 턴을 끝난 것으로 본 뒤 [`TAIL`] 안에 식별자 없는 `agent_start`가 오면
//! 끝난 턴에 이어 붙은 턴으로 본다: 누구의 턴인지와 도구 없이 이어진 횟수를 잇고, 그 턴의 모델 호출이 하나도 끝나기 전에 오는 `agent_end`는 먼저 끝낸 앞 턴의 것으로 보아
//! 그 턴을 끝내지 않는다(호스트는 앞 턴의 끝을 이어 붙인 턴의 첫 모델 호출이 도는 동안 낸다). 그 끝이 사실은 그 턴의 끝이었으면 호스트에 물어 끝낸다.
//!
//! - 잘못 끝낸 것으로 본 때에는 그 턴의 답과 목표 카드가 한 번 더 올라올 수 있다.
//! - 채팅 턴이 끝난 뒤 [`TAIL`] 안에 터미널에서 친 턴은 채팅 턴에 이어 붙은 것으로 보여 그 답이 채팅 창에도 간다
//!   (터미널에서 친 턴과 호스트가 이어 붙인 턴의 `agent_start`는 둘 다 식별자가 없다).
//!
//! `GJC_BRIDGE_TRACE`를 주면 받은 이벤트마다 종류와 그때의 상태를 로그에 적는다.
//!
//! # 작업 폴더
//!
//! 브리지는 한 번에 한 폴더를 본다. `/cd`로 옮기면([`crate::folder`]) 붙어 있던 세션을 놓고, 그 폴더에서 도는 세션이 하나면 거기에 붙는다.
//! 떠난 세션은 그대로 돌고, 켜 둔 허락 받기는 `/new`·`/resume`으로 옮길 때처럼 끈다. 떠날 때 돌던 턴의 답은 채팅 창에 오지 않는다.
//! 고른 폴더는 적어 두어 브리지를 다시 띄워도 거기서 이어 간다([`crate::folder::Memo`]).
//!
//! 세션 자체를 옮기는 것은 다른 일이다(`/move`, 원본의 `session.cwd.move`. 터미널의 `/move`나 모델의 `move_session` 도구로도 옮겨진다).
//! 옮겨진 세션은 세션 파일과 도구가 도는 폴더만 바뀌고 endpoint 파일은 띄운 폴더에 남는다(실측 `appclone/bench/host-move-original.txt`).
//! 그래서 브리지는 띄운 폴더를 계속 보고, 세션이 지금 일하는 폴더([`Bridge::session_root`], 세션 파일 헤더의 `cwd`)는 따로 읽어
//! 답에 적힌 파일 찾기·상태 표시·`/move`의 상대 경로에 쓴다. 그 세션의 프로세스가 끝나면 세션이 옮겨 가 있던 폴더를 보기 시작한다:
//! 그 세션은 옮긴 폴더에서만 이어 띄울 수 있다(띄운 폴더에서 이어 띄우면 원본이 `Fork into current directory? [y/N]`를 묻고 멈춘다, 실측).
//!
//! 옮겨진 세션은 다시 띄우기 전까지 이벤트가 줄어든다(원본 0.20.0의 결함, 실측 같은 파일과 종단 시험): 모델 호출의 시작·끝(`turn_start`·`turn_end`)과
//! 스트림이 오지 않고 명령으로 넣은 턴의 `agent_start`·`agent_end`만 온다. 원본은 세션 호스트의 상태를 세션 id와 세션 파일 경로로 찾는데
//! (`sdk/host/session-runtime.ts`의 `sessionIdentity`), 옮기면 파일 경로가 바뀌어 그 뒤의 이벤트가 주인을 찾지 못하고 버려진다(소스에서 읽은 것, inferred).
//! 그래서 옮겨진 세션에서는:
//!
//! - 스트림을 받는 방식이어도 턴이 끝나면 답을 물어본다([`Feed::Ring`]처럼).
//! - 진행 카드의 모델 호출 수가 늘지 않는다.
//! - 호스트가 스스로 돌리는 턴(뒤로 넘긴 명령이 끝났다는 알림)을 알아채지 못해 그 답이 채팅 창에 오지 않는다.
//!
//! 세션을 끝내고 옮긴 폴더에서 이어 띄우면 돌아온다. `/move` 답 카드의 **다시 띄우기** 버튼이 그 일을 한 번에 한다([`Bridge::restart_session`]):
//! 턴이 돌지 않을 때만 받고, 호스트의 기억에만 있던 것(뒤에서 도는 작업, 켜 둔 허락 받기)은 사라진다. `/exit` 뒤 `/resume`으로 해도 같다.
//!
//! `/resume`으로 고른 세션이 다른 폴더에서 돌고 있으면 그 폴더를 보고 붙고([`outgoing::hosted_in`]), 돌고 있지 않은 다른 폴더의 세션이면 그 폴더에서 띄우고 그 폴더를 본다.
//!
//! 미구현: 여러 폴더를 한꺼번에 보기, `/plan`, `/compact`의 지침 글.
//! 턴 도중의 글은 진행 카드([`crate::progress`])의 "최근 글"로만 보인다. 도는 도구는 이름과 받은 것 하나(명령, 경로 등)만 보이고 출력은 보이지 않는다.

use crate::card::{Card, Tone};
use crate::commands::{self, Command, Goal, GoalStart};
use crate::host::{self, Host, HostError};
use crate::files::Store;
use crate::folder::{self, Memo};
use crate::image::{self, Attachment, Fetch};
use crate::launch::{self, Launcher, Past};
use crate::outgoing::{self, Outgoing, Reference, TurnLog};
use crate::progress;
use crate::side::{self, Side};
use crate::answer::{self, Ended};
use crate::permit::{self, Switch};
use crate::{ask, log, plan, text};
use gjc_sdk::CAP_TURN_STREAM;
use gjc_sdk::follow::{Follower, Item};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const NO_SESSION: &str = "연결된 세션이 없습니다. `/new`로 새로 시작하거나 `/resume`으로 이어서 하세요.";
const BUSY: &str = "세션이 작업 중입니다. 끝난 뒤 다시 하거나 `/stop`으로 멈추세요.";
/// 끝난 턴의 결과가 아직 기록되지 않았을 때 다시 물어보는 간격.
const ANSWER_POLL: Duration = Duration::from_millis(100);
/// 제안용 목록(모델, 스킬)을 다시 받는 간격.
const CACHE_AGE: Duration = Duration::from_secs(30);

/// 채팅 창. 실패는 구현이 로그에 남기고 삼킨다(채팅 창에 운영 기록을 보내지 않는다). 새 메시지 id가 필요한 [`Chat::post_card`]만 결과를 돌려준다.
pub trait Chat: 'static {
    /// 명령이나 버튼 한 번에 답을 돌려줄 곳(디스코드: 인터랙션, 텔레그램: 명령 메시지나 콜백).
    type Origin: Send + 'static;

    /// 글 한 통의 길이 한도(글자 수).
    fn text_limit(&self) -> usize;
    /// 글 한 통을 보낸다. 한도 안으로 나누는 것은 엔진이 한다.
    fn send_text(&self, text: &str) -> Result<(), String>;
    /// 카드를 새 메시지로 올리고 그 메시지 id를 돌려준다.
    fn post_card(&self, card: &Card) -> Result<String, String>;
    /// 올렸던 카드를 고친다.
    fn revise_card(&self, message_id: &str, card: &Card) -> Result<(), String>;
    /// "입력 중" 표시를 켠다(몇 초 뒤 저절로 꺼진다).
    fn typing(&self);
    /// 명령에 새 카드로 바로 답한다.
    fn reply(&self, to: &Self::Origin, card: &Card);
    /// 버튼이 달려 있던 메시지를 이 카드로 바로 바꿔 답한다.
    fn update(&self, to: &Self::Origin, card: &Card);
    /// 세션 호스트에 다녀와야 하는 일: 먼저 "처리 중"으로 답해 둔다. `button`이면 원래 메시지를 그대로 둔다. 끝나면 [`Chat::finish`]를 부른다.
    fn defer(&self, to: &Self::Origin, button: bool);
    /// [`Chat::defer`]로 미뤄 둔 답을 채운다. 버튼이었으면 버튼이 달려 있던 메시지를 이 카드로 바꾼다.
    fn finish(&self, to: &Self::Origin, card: &Card);
    /// 올릴 수 있는 파일 한 개의 크기 한도(바이트).
    fn file_limit(&self) -> u64;
    /// 파일을 올린다. 한 메시지에 담을 수 있는 만큼씩 나누는 것은 구현이 한다([`crate::outgoing::batches`]).
    /// 올리다 실패한 것은 구현이 채팅 창에 알린다(사용자가 기다리는 파일이다).
    fn send_files(&self, files: Vec<Outgoing>) -> Result<(), String>;
}

/// 세션에서 무엇을 받아 답을 만드는가.
///
/// 원본 호스트는 `turn_stream` 능력으로 붙은 연결마다, 글 조각이 올 때마다 그때까지의 메시지 전체를 다시 보낸다
/// (원본 `sdk/host/session-runtime.ts:5830-5858,6888-6932`). 붙은 연결 수와 메시지 길이만큼 TUI가 일을 더 한다
/// (실측 `appclone/tui-sdk-findings.md` F3·F4, `appclone/bench/MEASUREMENT.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    /// 링 이벤트(턴의 시작과 끝)만 받는다. 턴이 끝나면 그 턴의 결과를 물어봐 답을 보낸다([`crate::answer`]).
    /// TUI에 주는 부담이 없다. 도구 실행과 중간 글은 로그에 남지 않는다.
    Ring,
    /// `turn_stream`도 받는다. 끝난 assistant 메시지마다 바로 답을 보내고, 도구 실행과 중간 글을 로그에 남긴다.
    Stream,
}

impl Feed {
    /// 시작 로그에 적는 이름.
    pub fn label(self) -> &'static str {
        match self {
            Feed::Ring => "턴이 끝나면 답을 조회(ring)",
            Feed::Stream => "세션 스트림을 받음(stream)",
        }
    }
}

/// 본 루프로 들어오는 것. 세션 항목 앞의 수는 묶음 번호다(세션을 바꾼 뒤 늦게 온 옛 항목을 버린다).
pub enum Signal<C: Chat> {
    Session(u64, Item),
    /// 따라가던 세션의 호스트 프로세스가 사라졌다.
    HostGone(u64),
    /// 따로 돌린 작업이 끝났다. 본 루프에서 결과를 반영한다.
    Done(Apply<C>),
}

/// 따로 돌린 작업의 결과를 본 루프에서 브리지에 반영하는 함수.
pub type Apply<C> = Box<dyn FnOnce(&mut Bridge<C>) + Send>;

/// [`Signal`]을 전송 계층의 본 루프로 넣는 함수. 받는 쪽이 사라졌으면 `false`를 돌려준다.
pub type Emit<C> = Arc<dyn Fn(Signal<C>) -> bool + Send + Sync>;

/// 최근에 처리한 메시지 id. 전송 계층이 이어받으며 같은 메시지를 다시 줘도 한 번만 넣는다.
struct Seen {
    ids: VecDeque<String>,
}

impl Seen {
    fn first_time(&mut self, id: &str) -> bool {
        if self.ids.iter().any(|x| x == id) {
            return false;
        }
        if self.ids.len() >= 256 {
            self.ids.pop_front();
        }
        self.ids.push_back(id.to_string());
        true
    }
}

/// 지금 붙어 있는 세션과 그 따라가기 스레드를 멈추는 표식.
struct Bound {
    host: Host,
    stop: Arc<AtomicBool>,
}

/// 채팅 창에 보여 준(또는 보여 주지 않고 알고만 있는) 대기 질문.
struct ShownAsk {
    request: Value,
    /// 채팅 창에 올린 메시지 id. 터미널 턴의 질문이라 올리지 않았으면 `None`.
    message_id: Option<String>,
    /// 이 창에서 답해 메시지를 이미 닫힌 모양으로 고쳤는지.
    settled: bool,
    /// 답을 넣는 중인지. 그동안 온 다른 답은 받지 않는다.
    answering: bool,
}

/// 세션에서 받아 둔 목록(모델, 스킬). 입력 중 제안은 3초 안에 답해야 해서 받아 둔 것으로만 만든다.
#[derive(Default)]
struct Cached {
    at: Option<Instant>,
    items: Vec<Value>,
    loading: bool,
}

impl Cached {
    fn fresh(&self) -> bool {
        self.at.is_some_and(|at| at.elapsed() < CACHE_AGE)
    }

    fn store(&mut self, items: Vec<Value>) {
        self.at = Some(Instant::now());
        self.items = items;
    }
}

pub struct Setup<C: Chat> {
    /// 정규화된 작업 폴더. `/cd`로 옮길 수 있다.
    pub cwd: PathBuf,
    /// 옮긴 작업 폴더를 적어 둘 자리. 없으면 다시 띄웠을 때 처음 폴더로 돌아간다.
    pub memo: Option<Memo>,
    pub all_turns: bool,
    pub feed: Feed,
    /// 지난 세션 목록을 읽을 저장 위치. 없으면 `/resume` 목록이 빈다.
    pub paths: Option<gjc_session::Paths>,
    pub launcher: Launcher,
    pub emit: Emit<C>,
    /// 멱등 키와 로그에 쓰는 전송 계층 이름(`discord`, `telegram`).
    pub origin: &'static str,
    /// 메시지에 붙어 온 파일의 내용을 받는 함수.
    pub fetch: Fetch,
    /// 이미지가 아닌 첨부를 저장할 폴더([`crate::files::default_dir`]). 없으면 그런 첨부는 넣지 못한다.
    pub files_dir: Option<PathBuf>,
    /// 긴 턴의 진행 카드를 올리고 고치는 간격([`crate::progress`]). `None`이면 올리지 않는다.
    pub progress_every: Option<Duration>,
    /// 세션의 터미널에 떠 있는 계획 검토 창을 닫는 함수([`terminal_review_closer`]). 시험에서는 가짜를 넣는다.
    pub close_review: ReviewCloser,
}

/// 도는 턴의 진행 카드 상태.
struct Progress {
    /// 턴이 시작된 때. 따로 돌린 조회가 끝났을 때 같은 턴인지 가리는 데도 쓴다.
    started: Instant,
    /// 이 턴에서 끝난 모델 호출 수(세션 이벤트 `turn_end` 수). 도는 중인 호출은 [`Bridge::round_open`]으로 더한다.
    rounds: u32,
    /// 올려 둔 카드의 메시지 id. 아직 올리지 않았으면 `None`.
    message: Option<String>,
    /// 다음에 카드를 올리거나 고칠 때.
    next_at: Instant,
    /// 조회가 돌고 있는지. 느린 조회가 겹쳐 쌓이지 않게 한다.
    refreshing: bool,
}

pub struct Bridge<C: Chat> {
    chat: C,
    all_turns: bool,
    feed: Feed,
    cwd: PathBuf,
    memo: Option<Memo>,
    paths: Option<gjc_session::Paths>,
    launcher: Launcher,
    emit: Emit<C>,
    origin: &'static str,
    fetch: Fetch,
    /// 이미지가 아닌 첨부를 저장하는 곳. 준비하지 못했으면 그 이유.
    store: Arc<Result<Store, String>>,
    bound: Option<Bound>,
    epoch: u64,
    session_up: bool,
    /// 세션에서 턴이 도는 중인지(세션 이벤트로만 바꾼다).
    busy: bool,
    /// 채팅으로 시작한 턴이 도는 중인지. 그 턴의 답과 질문만 채팅 창에 보낸다(`all_turns`면 전부).
    mine: bool,
    /// 세션에 넣는 중인(아직 답을 못 받은) 채팅 글 수.
    sending: u32,
    /// 붙은 직후 재생되는 지난 이벤트를 받는 중인지. 그동안은 상태만 맞추고 기록하지 않는다.
    catching_up: bool,
    /// "입력 중" 표시는 8초마다 갱신한다.
    typing_at: Instant,
    shown_ask: Option<ShownAsk>,
    /// 턴이 도는 동안 2초마다 질문 목록을 다시 본다.
    ask_poll_at: Instant,
    ask_polling: bool,
    seen: Seen,
    models: Cached,
    skills: Cached,
    /// 작업 중에 받은 `/model 이름`. 턴이 끝나면 바꾼다.
    wish_model: Option<String>,
    /// 지금 도는 턴이 시작됐을 때의 세션 파일 크기. 그 뒤에 덧붙은 줄이 이 턴의 기록이다. 턴의 시작을 보지 못했으면 `None`.
    turn_from: Option<u64>,
    /// 이번 턴의 답에 적혀 있어 턴이 끝나면 보낼 파일(스트림을 받을 때 쌓인다).
    planned: Vec<Reference>,
    progress_every: Option<Duration>,
    /// 지금 도는 턴의 진행 카드 상태. 턴의 시작을 본 경우에만 있다.
    progress: Option<Progress>,
    /// 모델 호출 하나가 도는 중인지(`turn_start`와 `turn_end` 사이). 원본 0.20.0은 턴의 첫 `turn_start`를 `agent_start`보다 먼저 낸다
    /// (실측 `appclone/bench/host-images-original.txt`: `turn_start`, `agent_start`, `turn_end`, `turn_start`, `turn_end`, `agent_end`).
    /// 그래서 순서에 기대지 않고 끝난 호출 수에 도는 호출을 더해 센다.
    round_open: bool,
    /// 붙어 있는 세션과 나눈 곁대화(`/btw`). 세션을 옮기거나 대화를 비우면 잊는다.
    side: Side,
    chain: Chain,
    /// 채팅으로 정했거나 이은 목표가 돌고 있는지. 턴의 이어짐이 끝나면 목표가 어떻게 됐는지 알린다.
    goal_watch: bool,
    /// 스트림을 받지 않을 때 마지막으로 보낸 턴의 답. 글 없이 끝난 이어 붙은 턴이 같은 글을 다시 내놓는 것을 거른다.
    last_reply: Option<String>,
    serials: u64,
    /// 이 세션이 도구를 돌리기 전에 허락을 구하게 돼 있는지(외부 권한 채널, [`crate::permit`]).
    approvals: bool,
    permit_poll_at: Instant,
    permit_polling: bool,
    /// 채팅 창에 올려 둔 허락 요청 `(요청, 메시지 id)`.
    shown_permits: Vec<(Value, Option<String>)>,
    /// 세션에서 계획 모드의 상태와 승인을 기다리는 계획을 읽는 곳([`crate::plan`]). 시험에서는 가짜로 바꾼다.
    plan_reader: PlanReader,
    /// 채팅 창에 올려 둔 계획 검토 카드 `(제목, 메시지 id)`.
    plan_shown: Option<(String, Option<String>)>,
    close_review: ReviewCloser,
    /// 받은 이벤트를 로그에 적는지(`GJC_BRIDGE_TRACE`).
    trace: bool,
    /// 대기 중에 온 `turn_start`. 보통 턴인지 시작 이벤트 없는 턴인지 아직 모른다.
    bare: Option<Bare>,
    /// 마지막으로 끝난 턴이 채팅 것이었는지. 호스트가 그 뒤에 스스로 돌린 턴을 누구 것으로 볼지 정한다.
    last_mine: bool,
    /// 방금 끝난 것으로 본 턴. 곧바로 식별자 없는 `agent_start`가 오면 호스트가 그 턴에 이어 붙인 턴이다.
    tail: Option<Tail>,
}

/// 끝난 턴에서 글 말고 더 보낼 것을 찾는 데 필요한 것.
struct Extras {
    /// 작업 폴더. 답에 적힌 파일은 이 안의 것만 보낸다.
    root: PathBuf,
    /// 파일 한 개의 크기 한도.
    limit: u64,
    planned: Vec<Reference>,
    /// 턴의 기록. 세션 저장 위치를 모르거나 턴의 시작을 보지 못했으면 `None`(도구 결과의 이미지는 찾지 않는다).
    log: Option<TurnLog>,
}

/// 답에 적힌 파일과 도구 결과의 이미지를 읽는다. `(보낼 파일, 채팅 창에 알릴 글)`을 돌려준다.
fn gather(extras: Extras) -> (Vec<Outgoing>, Vec<String>) {
    let exclude: Vec<PathBuf> = extras.planned.iter().map(|r| r.path.clone()).collect();
    let (mut files, mut failed) = outgoing::load(extras.planned, extras.limit);
    let mut dropped = 0;
    if let Some(turn) = &extras.log {
        match outgoing::tool_images(turn, &exclude, outgoing::MAX_FILES.saturating_sub(files.len()), extras.limit) {
            Ok(found) => {
                dropped = found.dropped;
                failed.extend(found.failed);
                let mut total: u64 = files.iter().map(|f| f.bytes.len() as u64).sum();
                for image in found.files {
                    total += image.bytes.len() as u64;
                    if total > outgoing::MAX_TOTAL {
                        dropped += 1;
                    } else {
                        files.push(image);
                    }
                }
            }
            Err(e) => log("오류", &format!("도구 결과의 이미지를 찾지 못했습니다: {e}")),
        }
    }
    let mut notes = Vec::new();
    if !failed.is_empty() {
        notes.push(format!("첨부하지 못했습니다: {}", failed.join(", ")));
    }
    if dropped > 0 {
        notes.push(format!("(이미지가 많아 {dropped}장은 보내지 않았습니다.)"));
    }
    outgoing::unique_names(&mut files);
    (files, notes)
}

/// 턴을 시작하는 제어 하나와 그 결과로 보여 줄 카드.
struct TurnStart {
    operation: &'static str,
    input: Value,
    /// 멱등 키.
    key: Option<String>,
    /// 실패했을 때 카드 제목.
    title: &'static str,
    accepted: Card,
    /// 이 오류 코드면 실패가 아니라 이 카드로 답한다.
    nothing: Option<(&'static str, Card)>,
}

fn short(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

/// 진행 중인 턴을 멈추고 결과를 한 줄로 돌려준다. `turn.abort`는 순서 줄을 거치지 않아 작업 중에도 바로 된다.
/// 호스트는 턴을 시작한 연결에게만 멈춤을 허용하므로, 다른 곳(터미널 등)에서 시작한 턴은 여기서 멈출 수 없다.
///
/// `continued`는 채팅으로 시작한 턴에 호스트가 이어 붙인 턴이 도는 중이라는 뜻이다. 그 턴은 어느 연결의 것도 아니어서 끊을 수 없다
/// (원본 `sdk/host/session-runtime.ts:4890-4912`). 대신 목표를 멈춰 그 턴 뒤로 더 이어가지 않게 한다. 멈춘 목표가 있으면 `true`를 같이 돌려준다.
fn stop_reply(host: &Host, busy: bool, continued: bool) -> (String, bool) {
    let line = match host.turn_control("turn.abort", json!({}), None) {
        Ok(result) if result.get("aborted").and_then(Value::as_bool) == Some(true) => "멈췄습니다.".to_string(),
        Ok(_) if continued && goal_operate(host, "pause", None).is_ok_and(|state| commands::goal_status(&state) == Some("paused")) => {
            return ("지금 도는 턴은 세션이 스스로 이어 붙인 것이라 여기서 끊을 수 없습니다. 목표를 멈춰 두었으니 이 턴이 끝나면 더 이어가지 않습니다. 이으려면 `/goal resume`.".to_string(), true);
        }
        Ok(_) if busy => "이 창에서 시작한 작업이 아니어서 멈추지 못했습니다. 시작한 곳(터미널 등)에서 멈춰 주세요.".to_string(),
        Ok(_) => "진행 중인 작업이 없습니다.".to_string(),
        Err(e) => format!("멈추지 못했습니다: {e}"),
    };
    (line, false)
}

/// 쓸 수 있는 모델 목록: 전체 카탈로그(Q10)를 쓸 수 있는 공급자(Q29)로 거른다.
fn load_models(host: &Host) -> Result<Vec<Value>, HostError> {
    let catalog = host.query("Q10")?;
    match host.query("Q29") {
        Ok(rows) => {
            let active: Vec<String> = rows.iter().filter_map(|r| r.get("provider").and_then(Value::as_str)).map(str::to_string).collect();
            Ok(commands::usable_models(catalog, &active))
        }
        // 쓸 수 있는 공급자를 모르면 거르지 않는다(이 조회가 없는 옛 호스트).
        Err(e) => {
            log("오류", &format!("쓸 수 있는 공급자 조회 실패, 전체 모델을 보여 줍니다: {e}"));
            Ok(catalog)
        }
    }
}

/// `/goal resume` 뒤에 턴을 시작하려고 세션에 넣는 글. 세션 기록에 사람 글로 남는다.
const GOAL_RESUME_TEXT: &str = "멈췄던 목표를 이어서 진행해 주세요.";

fn goal_operate(host: &Host, op: &str, objective: Option<&str>) -> Result<Value, HostError> {
    let mut input = json!({"op": op});
    if let Some(objective) = objective {
        input["objective"] = json!(objective);
    }
    host.control("mode.goal.operate", input, None)
}

/// 목표를 정하거나(`objective`가 있을 때) 멈춘 목표를 잇고, 그 목표로 턴을 시작한다.
/// 호스트의 `create`·`resume`은 목표의 상태만 바꾸고 모델을 부르지 않는다. 원본 TUI는 목표를 정한 뒤 그 글을 프롬프트로 넣는다
/// (`modes/controllers/goal-mode-controller.ts:579-583`). 여기서도 그렇게 한다.
fn begin_goal(host: &Host, objective: Option<&str>, key: &str) -> GoalStart {
    let (state, text) = match objective {
        Some(objective) => {
            // 목표가 이미 있으면 호스트가 만들기를 거절한다. 무엇이 있는지 보여 주려고 먼저 묻는다.
            match goal_operate(host, "get", None) {
                Ok(state) if matches!(commands::goal_status(&state), Some("active" | "paused")) => return GoalStart::Exists(state),
                Ok(_) => {}
                Err(e) => return GoalStart::Failed(e.to_string()),
            }
            match goal_operate(host, "create", Some(objective)) {
                Ok(state) => (state, objective),
                Err(e) => return GoalStart::Failed(e.to_string()),
            }
        }
        None => match goal_operate(host, "resume", None) {
            Ok(state) => (state, GOAL_RESUME_TEXT),
            // 멈춘 목표가 없으면 호스트는 `invalid_input: No paused goal.`로 거절한다.
            Err(e) if e.code() == Some("invalid_input") => return GoalStart::NothingPaused,
            Err(e) => return GoalStart::Failed(e.to_string()),
        },
    };
    match host.turn_control("turn.prompt", json!({"text": text, "clientRef": key}), Some(key)) {
        Ok(_) => GoalStart::Started { resumed: objective.is_none(), state },
        Err(e) => {
            // 턴을 시작하지 못했으면 되돌린다: 새로 정한 목표는 버리고, 이은 목표는 다시 멈춘다(원본 `goal-mode-controller.ts:383-399`).
            let undo = if objective.is_some() { "drop" } else { "pause" };
            match goal_operate(host, undo, None) {
                Ok(_) => GoalStart::Failed(e.to_string()),
                Err(undo_error) => GoalStart::Failed(format!("{e}\n목표를 되돌리지 못했습니다({undo_error}). `/goal`로 상태를 확인해 주세요.")),
            }
        }
    }
}

/// 채팅으로 시작한 턴에서 이어 붙은 턴이 도구 없이 이만큼 잇달아 끝나면 목표를 멈춘다.
const IDLE_TURNS: u32 = 3;
/// 앞 턴이 끝난 뒤 이어 붙은 턴이 아직 도는지 처음 묻기까지의 시간과, 그 뒤로 다시 묻는 간격.
const CHECK_FIRST: Duration = Duration::from_secs(2);
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// 시작 이벤트 없는 턴에서 모델 호출 하나가 끝난 뒤 턴이 끝났는지 묻기까지의 시간.
const CHECK_BARE: Duration = Duration::from_millis(700);
/// 대기 중에 온 `turn_start` 뒤로 이만큼 `agent_start`가 오지 않으면 시작 이벤트 없는 턴으로 본다.
const BARE_AFTER: Duration = Duration::from_millis(1500);
/// 그 모델 호출이 먼저 끝났으면 이만큼만 더 기다린다.
const BARE_SETTLE: Duration = Duration::from_millis(400);

/// 진행 카드에 도는 도구를 보이려고 세션 파일의 끝에서 읽는 양. 도구를 부른 모델 메시지가 이보다 크면(큰 파일을 쓰는 도구) 그 도구는 보이지 않는다.
const PROGRESS_BYTES: u64 = 1024 * 1024;
/// 턴이 끝난 것으로 본 뒤 이만큼 안에 식별자 없는 `agent_start`가 오면 그 턴에 이어 붙은 턴으로 본다.
const TAIL: Duration = Duration::from_millis(1500);
/// 호스트가 "돌지 않는다"고 답했을 때 한 번 더 묻기까지의 시간. 이어 붙는 턴 사이에는 잠깐 돌지 않는 것으로 보인다.
const CHECK_AGAIN: Duration = Duration::from_millis(150);

/// 방금 끝난 것으로 본 턴에서 다음 턴으로 넘길 것.
struct Tail {
    /// 이때까지 온 식별자 없는 `agent_start`만 이어 붙은 턴으로 본다.
    until: Instant,
    /// 그때까지 도구 없이 끝난 이어 붙은 턴이 잇달아 몇 번이었는지([`Chain::idle`]).
    idle: u32,
}

/// 대기 중에 온 `turn_start`. `agent_start`가 뒤따르면 보통 턴의 시작이고, 아니면 호스트가 이벤트 없이 돌린 턴이다.
/// 호스트는 보통 턴의 `agent_start`를 첫 `turn_start` 뒤에 내는데, 모델이 금방 답하면 그 호출의 `turn_end`보다도 늦게 낸다
/// (모의 프로바이더로 한 종단 시험에서 관측). 그래서 `turn_end`가 와도 조금 더 기다린다.
struct Bare {
    /// 그사이 끝난 모델 호출 수.
    rounds: u32,
    /// 그때의 세션 파일 크기.
    from: Option<u64>,
    /// 이때까지 `agent_start`가 없으면 턴으로 본다.
    at: Instant,
    /// 그 전에 다음 턴이 누구 것으로 돼 있었는지. `agent_start`가 오면 되돌린다.
    mine: bool,
}

/// 도는 턴이 앞 턴에 어떻게 이어 붙었는지.
#[derive(Default)]
struct Chain {
    /// 앞 턴의 `agent_end`가 아직 오지 않았는데 다음 턴이 시작됐는지(호스트가 이어 붙인 턴이 돌고 있다).
    overlap: bool,
    /// 지금 도는 턴이 호스트가 이어 붙인 턴인지.
    continued: bool,
    /// 이어 붙은 턴이 시작됐을 때의 세션 파일 크기.
    next_from: Option<u64>,
    /// 지금 도는 턴에서 끝난 모델 호출 수.
    rounds: u32,
    /// 이어 붙은 턴이 시작되기 전에 앞 턴에서 끝난 모델 호출 수.
    closed_rounds: u32,
    /// 모델을 한 번만 부르고(도구 없이) 끝난 이어 붙은 턴이 잇달아 몇 번인지.
    idle: u32,
    /// 이벤트를 놓친 직후인지. 그러면 다음 시작을 겹친 것으로 보지 않는다(놓친 `agent_end` 때문에 계속 작업 중으로 남지 않게).
    resync: bool,
    /// 이어 붙은 턴이 아직 도는지 세션 호스트에 물을 때. 이어 붙은 턴이 도는 동안에만 있다.
    check_at: Option<Instant>,
    checking: bool,
    /// 이어 붙은 턴마다 다른 번호. 늦게 온 확인 결과가 다른 턴에 반영되지 않게 한다.
    serial: u64,
    /// 시작·끝 이벤트 없이 도는 턴인지. 끝은 호스트에 물어서만 안다.
    bare: bool,
    /// 시작 이벤트 없는 턴으로 보기 전에 다음 턴이 누구 것으로 돼 있었는지. 늦은 `agent_start`가 오면 되돌린다.
    bare_mine: bool,
    /// 앞 턴을 그 `agent_end`보다 먼저 끝낸 것으로 봤는지. 그러면 이 턴의 모델 호출이 하나도 끝나기 전에 오는 `agent_end`는 앞 턴의 것이라 이 턴을 끝내지 않는다.
    owed: bool,
    /// 호스트가 "돌지 않는다"고 한 번 답했는지. 다시 물어도 같으면 끝난 것으로 본다.
    doubted: bool,
    /// 식별자 없는 `agent_start`로 시작한 턴인데 그 앞에 시작을 보지 못한 모델 호출이 있었으면 `(그 호출 수, 그때의 세션 파일 크기)`.
    /// 그 호출이 명령으로 넣은 턴의 것이면 그 턴의 `agent_start`가 뒤늦게 온다.
    early: Option<(u32, Option<u64>)>,
}

/// 이벤트에 호스트가 붙인 명령 식별자가 있는지. SDK로 넣은 턴의 시작과 끝에만 있다.
fn has_command(frame: &Value) -> bool {
    frame.pointer("/payload/commandId").and_then(Value::as_str).is_some_and(|id| !id.is_empty())
}

/// 글을 세션에 넣는다. 작업 중이면 `turn.steer`, 아니면 `turn.prompt`. 그 사이에 턴이 끝났으면(`turn_not_active`) `turn.prompt`로 다시 넣는다.
/// `staged`는 미리 올려 둔 이미지의 id다. `turn.steer`는 이미지를 받지 않으므로 작업 중(`busy`)에는 비워서 부른다.
/// 그 사이에 턴이 끝나 `turn.prompt`로 다시 넣을 때도 이미지는 없다(작업 중이라고 보고 올리지 않았다).
fn deliver(host: &Host, busy: bool, content: &str, key: &str, staged: &[String]) -> Result<Value, HostError> {
    let input = || json!({"text": content, "clientRef": key});
    if busy {
        match host.turn_control("turn.steer", input(), None) {
            Err(e) if e.code() == Some("turn_not_active") => {}
            other => return other,
        }
    }
    let mut prompt = input();
    if !staged.is_empty() {
        prompt["stagedImages"] = staged.iter().map(|id| json!({"id": id})).collect();
    }
    host.turn_control("turn.prompt", prompt, Some(key))
}

/// 이미지가 아닌 첨부를 저장할 곳을 준비한다. 못 하면 로그에 남기고, 그런 첨부가 올 때 이유를 알린다.
fn open_store(dir: Option<&Path>) -> Result<Store, String> {
    let opened = match dir {
        Some(dir) => Store::open(dir),
        None => Err("홈 폴더를 알 수 없습니다".to_string()),
    };
    if let Err(e) = &opened {
        log("오류", &format!("첨부 파일을 저장할 곳을 준비하지 못했습니다: {e}"));
    }
    opened
}

/// 채팅 글 한 통을 세션에 넣은 결과.
struct Delivered {
    /// 세션의 답. 넣을 것이 없었으면(글 없이 온 첨부를 하나도 넣지 못함) `None`.
    result: Option<Result<Value, HostError>>,
    /// 함께 넣은 이미지 수와 파일 수.
    images: usize,
    files: usize,
    /// 넣지 못한 첨부: `이름 (이유)`.
    skipped: Vec<String>,
}

/// 붙어 온 것을 준비한 뒤(이미지는 올리고 그 밖의 파일은 저장) 글과 함께 세션에 넣는다. 저장한 파일의 경로는 글 뒤에 줄을 바꿔 붙인다
/// (원본 `sdk/bus/telegram-daemon.ts:12574`). 작업 중(`busy`)이면 이미지는 넣지 않는다. 세션이 받지 않으면 올려 둔 이미지를 버리게 한다.
fn deliver_with_files(host: &Host, store: &Result<Store, String>, fetch: &Fetch, busy: bool, content: &str, key: &str, attached: &[Attachment]) -> Delivered {
    let prepared = image::prepare(host, store, fetch, attached, key, !busy);
    let text = std::iter::once(content).chain(prepared.notes.iter().map(String::as_str)).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n");
    let (images, files) = (prepared.ids.len(), prepared.notes.len());
    if images == 0 && text.is_empty() {
        return Delivered { result: None, images, files, skipped: prepared.skipped };
    }
    let result = deliver(host, busy, &text, key, &prepared.ids);
    if !matches!(&result, Ok(v) if v.get("accepted").and_then(Value::as_bool) != Some(false)) {
        image::discard(host, &prepared.ids);
    }
    Delivered { result: Some(result), images, files, skipped: prepared.skipped }
}

/// 넣지 못한 첨부를 알리는 글.
fn skipped_note(skipped: &[String]) -> String {
    format!("첨부 {}개는 넣지 못했습니다:\n{}", skipped.len(), skipped.iter().map(|s| format!("- {s}")).collect::<Vec<_>>().join("\n"))
}

/// 승인을 구한 턴이 끊긴 뒤 터미널에 검토 창이 뜨기를 기다리는 시간.
const REVIEW_APPEARS: Duration = Duration::from_secs(2);

/// 세션 id를 받아 그 세션의 계획 모드 상태와 승인을 기다리는 계획을 읽는 함수.
type PlanReader = Arc<dyn Fn(&str) -> Result<plan::Found, String> + Send + Sync>;

/// 세션의 터미널에 떠 있는 계획 검토 창을 닫는 함수. 둘째 인자는 창이 뜨기를 기다릴 시간이다.
/// 닫았으면 `Ok(true)`, 떠 있지 않았으면 `Ok(false)`.
pub type ReviewCloser = Arc<dyn Fn(&Host, Duration) -> Result<bool, String> + Send + Sync>;

/// 실제 터미널(tmux 창)의 검토 창을 닫는 [`ReviewCloser`]. 세션이 턴을 돌리는 중이면(`Q03`의 `isStreaming`) 닫지 않는다.
pub fn terminal_review_closer() -> ReviewCloser {
    Arc::new(|host, appear| {
        let endpoint = host.endpoint().ok_or("세션 호스트를 찾지 못했습니다")?;
        let idle = || host.query("Q03").ok().and_then(|items| items.first().and_then(|c| c.get("isStreaming")).and_then(Value::as_bool)) == Some(false);
        launch::dismiss_review(&endpoint, appear, idle)
    })
}

/// 대화를 HTML로 내보내고(`session.export_html`) 그 파일을 읽어 올릴 것으로 만든다.
///
/// 원본은 `gjc-session-<시작 시각>_<세션 id>.html`이라는 이름만 돌려주고 호스트 프로세스의 현재 폴더에 쓴다. 0.20.0은 `path` 입력을 받지 않는다
/// (줘도 같은 곳에 쓴다, 실측 `appclone/bench/host-ops2-original.txt`). 그래서 내보내기 전에 그 파일이 없었으면 읽은 뒤 지운다
/// (채팅으로 받으려던 것이지 작업 폴더에 두려던 것이 아니다). 전부터 있던 파일은 원본이 덮어쓴 그대로 둔다.
///
/// 호스트 프로세스의 현재 폴더는 보통 띄운 폴더다. `session.cwd.move`로 옮긴 세션도 그렇다: 세션이 일하는 폴더만 바뀌고
/// 프로세스의 폴더는 그대로여서 파일은 띄운 폴더에 생긴다(실측, 종단 시험 `/export: 옮긴 세션의 대화…`).
/// 터미널의 `/move`는 프로세스의 폴더도 옮긴다(실측 `appclone/bench/host-move-original.txt`). 그때 파일이 옮긴 폴더에 생기는지는 확인하지 않았다(추정).
/// 그래서 `/proc/<pid>/cwd`를 읽어 그 폴더에서 찾고, 읽지 못하면 띄운 폴더에서 찾는다.
fn export_session(host: &Host, limit: u64) -> Result<Outgoing, String> {
    let root = host.endpoint().and_then(|endpoint| std::fs::read_link(format!("/proc/{}/cwd", endpoint.pid)).ok()).unwrap_or_else(|| host.cwd.clone());
    let root = root.as_path();
    let mine = |name: &str| commands::export_name(name, &host.session_id).is_some();
    let had = std::fs::read_dir(root).map_err(|e| format!("작업 폴더를 읽지 못했습니다: {e}"))?.flatten().any(|entry| entry.file_name().to_str().is_some_and(mine));
    let result = host.control("session.export_html", json!({}), None).map_err(|e| e.to_string())?;
    let name = result.get("path").and_then(Value::as_str).and_then(|path| commands::export_name(path, &host.session_id)).ok_or("세션이 내보낸 파일의 이름을 알아보지 못했습니다")?;
    take_export(root, name, !had, limit)
}

/// 작업 폴더(`dir`)에 내보내진 파일을 읽어 올릴 것으로 만든다. `fresh`면(내보내기 전에 없던 파일) 읽은 뒤 지운다.
/// 올릴 수 없으면(너무 큼, 읽지 못함) 지우지 않고 그 자리에 둔다. 사용자가 받을 길이 그것뿐이다.
fn take_export(dir: &Path, name: &str, fresh: bool, limit: u64) -> Result<Outgoing, String> {
    let path = dir.join(name);
    let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("내보낸 파일을 찾지 못했습니다: {e}"))?;
    if !meta.is_file() {
        return Err("내보낸 파일이 보통 파일이 아닙니다".to_string());
    }
    if meta.len() > limit {
        return Err(format!("대화 파일이 너무 커서({}) 올리지 못했습니다(한도 {}). 세션의 작업 폴더에 두었습니다: `{name}`", commands::size_text(meta.len()), commands::size_text(limit)));
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("내보낸 파일을 읽지 못했습니다: {e}"))?;
    if fresh && let Err(e) = std::fs::remove_file(&path) {
        log("오류", &format!("내보낸 파일을 지우지 못했습니다({name}): {e}"));
    }
    Ok(Outgoing { name: name.to_string(), mime: Some("text/html; charset=utf-8"), caption: None, bytes })
}

/// 닫으려 한 결과에서 사용자에게 알릴 까닭만 남긴다. 닫았거나 떠 있지 않았으면 `None`.
fn review_trouble(closed: Result<bool, String>) -> Option<String> {
    match closed {
        Ok(true) => {
            log("계획", "터미널의 검토 창을 닫았습니다");
            None
        }
        Ok(false) => None,
        Err(e) => {
            log("계획", &format!("터미널의 검토 창을 닫지 못했습니다: {e}"));
            Some(e)
        }
    }
}

/// 계획을 승인한다: 누른 카드의 계획이 지금도 승인을 기다리는지 확인하고, 터미널의 검토 창을 닫고, 계획 모드를 끈 뒤 승인 글을 넣어 턴을 시작한다.
/// 원본의 승인을 흉내 낸 것이다([`crate::plan`]의 "원본과 다른 점"). 승인한 계획과, 검토 창을 닫지 못했으면 그 까닭을 돌려준다.
fn approve_plan(host: &Host, read: &PlanReader, close: &ReviewCloser, token: &str, key: &str) -> Result<(plan::Review, Option<String>), String> {
    let review = match read(&host.session_id)? {
        plan::Found::Waiting(review) if review.token() == token => review,
        plan::Found::Waiting(_) => return Err("계획이 바뀌었습니다. `/plan`으로 지금 계획을 다시 받아 확인하세요.".to_string()),
        plan::Found::Unreadable(e) => return Err(e),
        plan::Found::Idle(_) => return Err("이미 닫힌 검토입니다.".to_string()),
    };
    // 턴을 시작하기 전에 닫는다. 턴 도중의 Esc는 그 턴을 끊는다.
    let trouble = review_trouble(close(host, Duration::ZERO));
    host.control("mode.plan.set", json!({"on": false}), None).map_err(|e| format!("계획 모드를 끄지 못했습니다: {e}"))?;
    host.turn_control("turn.prompt", json!({"text": plan::approved_text(&review), "clientRef": key}), Some(key))
        .map_err(|e| format!("계획 모드는 껐지만 실행을 시작하지 못했습니다: {e}\n할 일을 글로 다시 보내세요."))?;
    Ok((review, trouble))
}

/// 다른 세션으로 옮겨 붙은 결과.
struct Moved {
    session_id: String,
    /// 떠난 세션에 켜 둔 허락 받기를 껐는지. 켜 두지 않았으면 `None`, 끄지 못했으면 그 까닭.
    left: Option<Result<(), String>>,
}

/// 허락 받기를 끈다. 채널만 끄면 권한 모드가 `prompt`로 남아 그 뒤의 명령이 모두 거절되므로 모드도 되돌린다([`crate::permit`]).
fn approvals_off(host: &Host) -> Result<Value, HostError> {
    host.control("permission.channel.set", json!({"enabled": false}), None).and_then(|_| host.control("permission_mode.set", json!({"mode": "allow"}), None))
}

/// 옮긴 폴더를 적어 두지 못했을 때 답 카드에 덧붙이는 글.
const MEMO_TROUBLE: &str = "\n\n옮긴 폴더를 적어 두지 못했습니다. 브리지를 다시 띄우면 처음 폴더로 돌아갑니다.";

/// `cwd`의 세션에서 승인을 기다리는 계획을 읽는 함수.
fn plan_reader_in(paths: Option<gjc_session::Paths>, cwd: PathBuf) -> PlanReader {
    let temp = std::env::temp_dir();
    Arc::new(move |session_id: &str| plan::read(paths.as_ref(), &cwd, &temp, session_id))
}

/// 떠난 세션의 허락 받기를 끈 결과(`left`)를 로그에 남기고, 답 카드에 덧붙일 글과 카드의 분위기를 돌려준다. 켜 두지 않았으면 `None`.
fn left_note(left: Option<Result<(), String>>) -> Option<(String, Tone)> {
    match left? {
        Ok(()) => {
            log("허락", "떠난 세션의 허락 받기를 껐습니다");
            Some(("떠난 세션의 허락 받기를 껐습니다. 이 세션에서도 쓰려면 `/approve on`으로 켭니다.".to_string(), Tone::Good))
        }
        Err(e) => {
            log("오류", &format!("떠난 세션의 허락 받기를 끄지 못함: {e}"));
            Some((format!("떠난 세션의 허락 받기를 끄지 못했습니다: {e}\n그 세션은 명령마다 허락을 기다리다 1분 뒤 취소합니다. 돌아가서 `/approve off`를 해야 합니다."), Tone::Warn))
        }
    }
}

/// 세션을 띄운 뒤, 떠나는 세션(`left`)에 켜 둔 허락 받기를 끈다. 켠 채로 두면 그 세션의 명령은 답할 사람 없이 1분 뒤 취소된다.
/// 띄우지 못했으면 옮기지 않으므로 끄지 않는다.
fn moved(left: Option<Host>, launched: Result<String, String>) -> Result<Moved, String> {
    let session_id = launched?;
    let left = left.filter(|host| host.session_id != session_id).map(|host| approvals_off(&host).map(|_| ()).map_err(|e| e.to_string()));
    Ok(Moved { session_id, left })
}

impl<C: Chat> Bridge<C> {
    pub fn new(chat: C, setup: Setup<C>) -> Bridge<C> {
        Bridge {
            chat,
            all_turns: setup.all_turns,
            feed: setup.feed,
            plan_reader: plan_reader_in(setup.paths.clone(), setup.cwd.clone()),
            plan_shown: None,
            close_review: setup.close_review,
            trace: std::env::var_os("GJC_BRIDGE_TRACE").is_some_and(|v| !v.is_empty()),
            cwd: setup.cwd,
            memo: setup.memo,
            paths: setup.paths,
            launcher: setup.launcher,
            emit: setup.emit,
            origin: setup.origin,
            fetch: setup.fetch,
            store: Arc::new(open_store(setup.files_dir.as_deref())),
            bound: None,
            epoch: 0,
            session_up: false,
            busy: false,
            mine: false,
            sending: 0,
            catching_up: false,
            typing_at: Instant::now(),
            shown_ask: None,
            ask_poll_at: Instant::now(),
            ask_polling: false,
            seen: Seen { ids: VecDeque::new() },
            models: Cached::default(),
            skills: Cached::default(),
            wish_model: None,
            turn_from: None,
            planned: Vec::new(),
            progress_every: setup.progress_every,
            progress: None,
            round_open: false,
            side: Side::default(),
            chain: Chain::default(),
            goal_watch: false,
            last_reply: None,
            serials: 0,
            approvals: false,
            permit_poll_at: Instant::now(),
            permit_polling: false,
            shown_permits: Vec::new(),
            bare: None,
            last_mine: false,
            tail: None,
        }
    }

    pub fn chat(&self) -> &C {
        &self.chat
    }

    /// 처음 붙을 세션을 고른다: 지정한 것, 아니면 살아 있는 세션이 하나일 때 그것.
    pub fn start(&mut self, session: Option<&str>) {
        let alive = self.live_sessions();
        match (session, alive.as_slice()) {
            (Some(id), _) if alive.iter().any(|a| a == id) => self.bind(id),
            (Some(id), _) => log("세션", &format!("{id}의 호스트가 살아 있지 않습니다. /resume 으로 이어서 하세요")),
            (None, [only]) => self.bind(only),
            (None, []) => log("세션", "살아 있는 세션이 없습니다. /new 나 /resume 을 기다립니다"),
            (None, many) => log("세션", &format!("살아 있는 세션이 {}개입니다. /resume 으로 고르세요", many.len())),
        }
    }

    /// `job`을 따로 스레드에서 돌리고, 끝나면 본 루프에서 `then`으로 결과를 반영한다. 세션 호스트에 다녀오는 일은 모두 이렇게 한다.
    fn background<R: Send + 'static>(&self, job: impl FnOnce() -> R + Send + 'static, then: impl FnOnce(&mut Bridge<C>, R) + Send + 'static) {
        let emit = self.emit.clone();
        std::thread::spawn(move || {
            let result = job();
            let _ = emit(Signal::Done(Box::new(move |bridge| then(bridge, result))));
        });
    }

    fn relay(&self) -> bool {
        self.all_turns || self.mine
    }

    fn next_serial(&mut self) -> u64 {
        self.serials += 1;
        self.serials
    }

    fn host(&self) -> Option<Host> {
        self.bound.as_ref().map(|b| b.host.clone())
    }

    /// 지금 이 세션에 붙어 있는지. 따로 돌린 작업이 끝났을 때 그 사이 세션이 바뀌지 않았는지 본다.
    fn bound_to(&self, session_id: &str) -> bool {
        self.bound.as_ref().is_some_and(|b| b.host.session_id == session_id)
    }

    /// 세션에서 턴이 도는 중인지.
    fn working(&self) -> bool {
        self.session_up && self.busy
    }

    /// 글을 채팅 창으로 보낸다(길면 나눈다).
    fn say(&self, content: &str) {
        for part in text::split_message(content, self.chat.text_limit()) {
            if let Err(e) = self.chat.send_text(&part) {
                log("오류", &format!("전송 실패: {e}"));
                return;
            }
        }
        log("보냄", &text::preview(content, 80));
    }

    /// 세션을 따라가기 시작한다. 이미 붙어 있던 세션은 놓는다.
    fn bind(&mut self, session_id: &str) {
        self.unbind();
        let stop = Arc::new(AtomicBool::new(false));
        let host = Host::new(&self.cwd, session_id);
        let (epoch, emit, flag, cwd, id) = (self.epoch, self.emit.clone(), stop.clone(), self.cwd.clone(), session_id.to_string());
        let capabilities: &'static [&'static str] = match self.feed {
            Feed::Ring => &[],
            Feed::Stream => &[CAP_TURN_STREAM],
        };
        std::thread::spawn(move || {
            let mut follower = Follower::new(&cwd, &id, capabilities);
            let mut connected = false;
            while !flag.load(Ordering::Relaxed) {
                match follower.next(Duration::from_millis(500)) {
                    Ok(Some(item)) => {
                        match item {
                            Item::Connected { .. } => connected = true,
                            Item::Disconnected => connected = false,
                            _ => {}
                        }
                        if !emit(Signal::Session(epoch, item)) {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
                if !connected && follower.host_gone() {
                    let _ = emit(Signal::HostGone(epoch));
                    return;
                }
            }
        });
        self.bound = Some(Bound { host, stop });
        log("세션", &format!("{session_id}에 붙음"));
    }

    /// 붙어 있던 세션을 놓는다. 묶음 번호를 올려 늦게 오는 옛 항목을 버리게 한다.
    fn unbind(&mut self) {
        if let Some(bound) = self.bound.take() {
            bound.stop.store(true, Ordering::Relaxed);
            log("세션", &format!("{}에서 떨어짐", bound.host.session_id));
        }
        self.close_shown_ask("(세션과의 연결이 끝났습니다)");
        self.close_permits("세션과의 연결이 끝났습니다");
        (self.approvals, self.permit_polling) = (false, false);
        self.close_plan("세션과의 연결이 끝났습니다");
        self.close_progress("세션에서 떠남");
        self.epoch += 1;
        self.session_up = false;
        self.busy = false;
        self.mine = false;
        self.sending = 0;
        self.catching_up = false;
        self.ask_polling = false;
        self.models = Cached::default();
        self.skills = Cached::default();
        self.wish_model = None;
        self.turn_from = None;
        self.planned.clear();
        self.side.clear();
        self.chain = Chain::default();
        (self.bare, self.last_mine, self.tail) = (None, false, None);
        self.goal_watch = false;
        self.last_reply = None;
    }

    /// 제안용 목록(모델, 스킬)을 뒤에서 다시 받는다. 이미 받는 중이면 아무것도 하지 않는다.
    fn refresh_lists(&mut self) {
        let Some(host) = self.host() else { return };
        if !self.models.loading {
            self.models.loading = true;
            let (h, id) = (host.clone(), host.session_id.clone());
            self.background(
                move || load_models(&h),
                move |b, result| {
                    if b.bound_to(&id) {
                        b.models.loading = false;
                        match result {
                            Ok(models) => b.models.store(models),
                            Err(e) => log("오류", &format!("모델 목록 조회 실패: {e}")),
                        }
                    }
                },
            );
        }
        if !self.skills.loading {
            self.skills.loading = true;
            let id = host.session_id.clone();
            self.background(
                move || host.query("Q11"),
                move |b, result| {
                    if b.bound_to(&id) {
                        b.skills.loading = false;
                        match result {
                            Ok(skills) => b.skills.store(skills),
                            Err(e) => log("오류", &format!("스킬 목록 조회 실패: {e}")),
                        }
                    }
                },
            );
        }
    }

    /// 보여 주던 질문을 닫는다. 이 창에서 답한 것이 아니면 채팅 창 메시지의 버튼을 떼고 `outcome`을 붙인다.
    fn close_shown_ask(&mut self, outcome: &str) {
        let Some(shown) = self.shown_ask.take() else { return };
        if let (Some(message_id), false) = (&shown.message_id, shown.settled)
            && let Err(e) = self.chat.revise_card(message_id, &ask::closed(&shown.request, outcome))
        {
            log("오류", &format!("질문 메시지를 고치지 못했습니다: {e}"));
        }
    }

    /// 허락 요청 목록을 뒤에서 다시 받아 채팅 창에 맞춘다. 채널이 켜져 있는지도 여기서 안다.
    fn poll_permits(&mut self) {
        self.permit_poll_at = Instant::now() + Duration::from_secs(2);
        let Some(host) = self.host() else { return };
        if self.permit_polling {
            return;
        }
        self.permit_polling = true;
        let id = host.session_id.clone();
        self.background(
            move || host.lookup("permission.requests.list", json!({})),
            move |b, result| {
                if !b.bound_to(&id) {
                    return;
                }
                b.permit_polling = false;
                match result {
                    Ok(listed) => b.show_permits(&listed),
                    // 외부 권한이 없는 세션(`unavailable`)은 꺼진 것으로 본다.
                    Err(e) if b.approvals => log("오류", &format!("허락 요청 조회 실패: {e}")),
                    Err(_) => {}
                }
            },
        );
    }

    /// 지금 대기 중인 허락 요청에 채팅 창을 맞춘다: 새 요청은 올리고, 사라진 요청은 닫는다.
    /// 요청은 누구의 턴이든 올린다(허락할 사람이 이 창에만 있다).
    fn show_permits(&mut self, listed: &Value) {
        let on = permit::enabled(listed);
        if on != self.approvals {
            log("허락", if on { "이 세션은 허락 받기가 켜져 있습니다" } else { "허락 받기가 꺼졌습니다" });
            self.approvals = on;
        }
        let waiting = permit::requests(listed);
        let (kept, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut self.shown_permits).into_iter().partition(|(shown, _)| waiting.iter().any(|w| permit::id_of(w) == permit::id_of(shown)));
        self.shown_permits = kept;
        for (request, message_id) in gone {
            self.revise_permit(&request, message_id.as_deref(), "답하지 않았거나 다른 곳에서 답해 닫혔습니다");
        }
        for request in waiting {
            if self.shown_permits.iter().any(|(shown, _)| permit::id_of(shown) == permit::id_of(&request)) {
                continue;
            }
            log("허락", &format!("요청: {}", text::preview(request.pointer("/toolCall/title").and_then(Value::as_str).unwrap_or_default(), 80)));
            let message_id = self.chat.post_card(&permit::card(&request)).map_err(|e| log("오류", &format!("허락 요청 전송 실패: {e}"))).ok();
            self.shown_permits.push((request, message_id));
        }
    }

    fn revise_permit(&self, request: &Value, message_id: Option<&str>, outcome: &str) {
        if let Some(message_id) = message_id
            && let Err(e) = self.chat.revise_card(message_id, &permit::closed(request, outcome, Tone::Muted))
        {
            log("오류", &format!("허락 요청 메시지를 고치지 못했습니다: {e}"));
        }
    }

    /// 올려 둔 허락 요청을 모두 닫는다.
    fn close_permits(&mut self, outcome: &str) {
        for (request, message_id) in std::mem::take(&mut self.shown_permits) {
            self.revise_permit(&request, message_id.as_deref(), outcome);
        }
    }

    /// 허락 요청의 버튼. 답을 넣고 그 카드를 결과로 고친다.
    fn answer_permit(&mut self, to: C::Origin, tail: &str) {
        let found = permit::target(tail).and_then(|(id, index)| {
            let at = self.shown_permits.iter().position(|(shown, _)| permit::id_of(shown) == id)?;
            let (option_id, done, allowed) = permit::choice(&self.shown_permits.get(at)?.0, index)?;
            Some((at, option_id, done, allowed))
        });
        let (Some(host), Some((at, option_id, done, allowed))) = (self.host(), found) else {
            self.chat.update(&to, &commands::note("허락 요청", "이미 닫힌 요청입니다.", Tone::Muted));
            return;
        };
        // 답하는 동안 주기 조회가 이 카드를 "닫힘"으로 고치지 않게 목록에서 뺀다.
        let (request, _) = self.shown_permits.remove(at);
        let input = json!({"sessionId": host.session_id, "id": permit::id_of(&request), "optionId": option_id});
        self.deferred(
            to,
            true,
            move || host.control("permission.respond", input, None),
            move |_, result| match result {
                Ok(_) => {
                    log("허락", &done);
                    permit::closed(&request, &done, if allowed { Tone::Good } else { Tone::Muted })
                }
                // 이미 만료됐거나 다른 곳에서 답했다(`invalid_input`, `resource_gone`).
                Err(e) => permit::closed(&request, &format!("답하지 못했습니다: {e}"), Tone::Bad),
            },
        );
    }

    /// 턴이 끊겨 끝났다: 계획 모드에서 모델이 승인을 구한 것이면 계획과 승인 카드를 올린다.
    fn check_plan(&mut self) {
        let Some(host) = self.host() else { return };
        let (id, read, close) = (host.session_id.clone(), self.plan_reader.clone(), self.close_review.clone());
        self.background(
            move || {
                // 턴이 끝났다는 이벤트가 세션 파일에 마지막 항목이 적히는 것보다 조금 앞설 수 있다. 계획 모드일 때만 잠깐 다시 본다.
                let mut found = read(&host.session_id);
                for _ in 0..2 {
                    if !matches!(&found, Ok(plan::Found::Idle(state)) if state.on) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                    found = read(&host.session_id);
                }
                // 검토는 이 창에서 한다. 터미널의 검토 창은 닫아 둔다(떠 있는 동안에는 다음 계획이 승인을 구하지 못한다).
                let trouble = match &found {
                    Ok(plan::Found::Waiting(_) | plan::Found::Unreadable(_)) => review_trouble(close(&host, REVIEW_APPEARS)),
                    _ => None,
                };
                (found, trouble)
            },
            move |b, (found, trouble)| {
                if !b.bound_to(&id) {
                    return;
                }
                match found {
                    Ok(plan::Found::Waiting(review)) => b.post_review(review, trouble.as_deref()),
                    Ok(plan::Found::Unreadable(e)) => b.post(&commands::note("계획 검토", &format!("세션이 계획의 승인을 기다리지만 계획을 읽지 못했습니다: {e}\n터미널에서 검토하세요."), Tone::Bad)),
                    Ok(plan::Found::Idle(_)) => {}
                    Err(e) => log("계획", &format!("승인을 기다리는지 확인하지 못했습니다: {e}")),
                }
            },
        );
    }

    /// 승인을 기다리는 계획을 채팅 창에 올린다: 계획 글을 보통 글로 보내고, 승인 버튼이 달린 카드를 올린다.
    fn post_review(&mut self, review: plan::Review, trouble: Option<&str>) {
        self.close_plan("계획을 다시 올려 닫혔습니다");
        log("계획", &format!("승인을 구함: {}", text::preview(&review.waiting.title, 60)));
        self.say(&review.content);
        let card = plan::review_card(&review, trouble);
        let message_id = self.chat.post_card(&card).map_err(|e| log("오류", &format!("계획 검토 전송 실패: {e}"))).ok();
        self.plan_shown = Some((card.title, message_id));
    }

    /// 올려 둔 계획 검토 카드의 버튼을 떼고 `outcome`을 적는다.
    fn close_plan(&mut self, outcome: &str) {
        if let Some((title, Some(message_id))) = self.plan_shown.take()
            && let Err(e) = self.chat.revise_card(&message_id, &plan::closed(&title, outcome, Tone::Muted))
        {
            log("오류", &format!("계획 검토 고치기 실패: {e}"));
        }
    }

    /// `/plan`: 계획 모드를 보거나 켜고 끈다. `button`이면 검토 카드의 "계획 모드 끄기"다.
    fn plan(&mut self, to: C::Origin, button: bool, host: Host, switch: Switch) {
        match switch {
            Switch::Unknown => self.chat.reply(&to, &plan::usage()),
            Switch::Show => {
                let read = self.plan_reader.clone();
                self.deferred(
                    to,
                    button,
                    move || read(&host.session_id),
                    |b, found| match found {
                        Ok(plan::Found::Waiting(review)) => {
                            // 이 답을 먼저 채우고 그 아래에 계획을 올린다.
                            b.background(|| (), move |b, ()| b.post_review(review, None));
                            commands::note("계획 모드: 승인 대기", "세션이 계획의 승인을 기다립니다. 계획과 승인 버튼을 아래에 다시 올립니다.", Tone::Warn)
                        }
                        Ok(plan::Found::Unreadable(e)) => commands::note("계획 모드: 승인 대기", &format!("세션이 계획의 승인을 기다리지만 계획을 읽지 못했습니다: {e}"), Tone::Bad),
                        Ok(plan::Found::Idle(state)) => plan::status(state.on),
                        Err(e) => commands::note("계획 모드", &e, Tone::Bad),
                    },
                );
            }
            Switch::On | Switch::Off => {
                if self.refuse_if_working(&to, button, "계획 모드") {
                    return;
                }
                let (on, close) = (switch == Switch::On, self.close_review.clone());
                self.deferred(
                    to,
                    button,
                    move || {
                        // 끌 때는 터미널에 떠 있는 검토 창도 닫는다(계획 모드만 끄면 그 창은 남는다).
                        let trouble = if on { None } else { review_trouble(close(&host, Duration::ZERO)) };
                        host.control("mode.plan.set", json!({"on": on}), None).map(|result| (result, trouble))
                    },
                    move |b, result| match result {
                        Ok((result, _)) if on => {
                            log("계획", "계획 모드를 켰습니다");
                            plan::turned_on(&result)
                        }
                        Ok((_, trouble)) => {
                            log("계획", "계획 모드를 껐습니다");
                            b.close_plan("계획 모드를 꺼서 닫혔습니다");
                            plan::turned_off(trouble.as_deref())
                        }
                        Err(e) => commands::note("계획 모드", &e.to_string(), Tone::Bad),
                    },
                );
            }
        }
    }

    /// 계획 검토 카드의 버튼. `tail`은 `go:<계획 지문>`(승인)이나 `off`(계획 모드 끄기)다.
    fn plan_button(&mut self, to: C::Origin, request_id: &str, tail: &str) {
        let Some(host) = self.host() else {
            self.chat.update(&to, &commands::note("세션 없음", NO_SESSION, Tone::Muted));
            return;
        };
        let token = match tail.split_once(':') {
            Some(("go", token)) => token.to_string(),
            None if tail == "off" => {
                // 누른 카드는 이 명령의 답으로 바뀐다. 따로 고치지 않는다.
                self.plan_shown = None;
                self.plan(to, true, host, Switch::Off);
                return;
            }
            _ => {
                self.chat.update(&to, &commands::note("계획 검토", "이미 닫힌 검토입니다.", Tone::Muted));
                return;
            }
        };
        if self.refuse_if_working(&to, true, "계획 검토") {
            return;
        }
        let (was_mine, id, read, close) = (self.mine, host.session_id.clone(), self.plan_reader.clone(), self.close_review.clone());
        self.mine = true;
        self.sending += 1;
        self.plan_shown = None;
        let key = format!("{}-p-{request_id}", self.origin);
        self.deferred(
            to,
            true,
            move || approve_plan(&host, &read, &close, &token, &key),
            move |b, outcome| {
                if b.bound_to(&id) {
                    b.sending = b.sending.saturating_sub(1);
                    if outcome.is_err() && b.sending == 0 && !b.busy {
                        b.mine = was_mine;
                    }
                }
                match outcome {
                    Ok((review, trouble)) => {
                        log("계획", "승인함");
                        plan::approved(&review, trouble.as_deref())
                    }
                    Err(e) => commands::note("계획 검토", &e, Tone::Muted),
                }
            },
        );
    }

    /// 허락 받기를 켜 둔 세션. 다른 세션으로 옮길 때 이 세션의 허락 받기를 끈다([`moved`]).
    fn asking_host(&self) -> Option<Host> {
        self.host().filter(|_| self.approvals)
    }

    /// `/approve`: 허락 받기를 보거나 켜고 끈다.
    fn approve(&mut self, to: C::Origin, host: Host, switch: Switch) {
        match switch {
            Switch::Unknown => self.chat.reply(&to, &permit::usage()),
            Switch::Show => self.deferred(
                to,
                false,
                move || host.lookup("permission.requests.list", json!({})),
                |b, result| match result {
                    Ok(listed) => {
                        b.show_permits(&listed);
                        permit::status(permit::enabled(&listed), permit::requests(&listed).len())
                    }
                    Err(e) => commands::note("허락 받기", &e.to_string(), Tone::Bad),
                },
            ),
            Switch::On => self.deferred(
                to,
                false,
                move || host.control("permission.channel.set", json!({"enabled": true}), None),
                |b, result| match result {
                    Ok(_) => {
                        log("허락", "허락 받기를 켰습니다");
                        b.approvals = true;
                        b.permit_poll_at = Instant::now();
                        permit::turned_on()
                    }
                    Err(e) => commands::note("허락 받기", &e.to_string(), Tone::Bad),
                },
            ),
            Switch::Off => self.deferred(
                to,
                false,
                move || approvals_off(&host),
                |b, result| match result {
                    Ok(_) => {
                        log("허락", "허락 받기를 껐습니다");
                        b.approvals = false;
                        b.close_permits("허락 받기를 꺼서 취소됐습니다");
                        permit::turned_off()
                    }
                    Err(e) => commands::note("허락 받기", &e.to_string(), Tone::Bad),
                },
            ),
        }
    }

    /// 대기 질문 목록을 뒤에서 다시 받아, 바뀌었으면 채팅 창과 로그에 반영한다.
    fn poll_asks(&mut self) {
        self.ask_poll_at = Instant::now() + Duration::from_secs(2);
        let Some(host) = self.host() else { return };
        if self.ask_polling {
            return;
        }
        self.ask_polling = true;
        let id = host.session_id.clone();
        self.background(
            move || host.query("ask.requests.list"),
            move |b, result| {
                if !b.bound_to(&id) {
                    return;
                }
                b.ask_polling = false;
                match result {
                    Ok(asks) => b.show_ask(asks.into_iter().next()),
                    Err(e) => log("오류", &format!("질문 조회 실패: {e}")),
                }
            },
        );
    }

    /// 지금 대기 중인 질문(`current`)에 채팅 창을 맞춘다.
    fn show_ask(&mut self, current: Option<Value>) {
        if current.as_ref() == self.shown_ask.as_ref().map(|s| &s.request) {
            return;
        }
        self.close_shown_ask("(닫힘)");
        match current {
            Some(request) => {
                log("질문", &text::preview(request.get("question").and_then(Value::as_str).unwrap_or_default(), 80));
                let message_id = if self.relay() {
                    match self.chat.post_card(&ask::card(&request)) {
                        Ok(id) => Some(id),
                        Err(e) => {
                            log("오류", &format!("질문 전송 실패: {e}"));
                            None
                        }
                    }
                } else {
                    None
                };
                self.shown_ask = Some(ShownAsk { request, message_id, settled: false, answering: false });
            }
            None => log("질문", "닫힘"),
        }
    }

    /// 떠 있는 질문에 답을 넣는다. `to`가 있으면(버튼) 그곳에, 없으면(글) 질문 메시지를 고쳐 결과를 보여 준다.
    fn submit_answer(&mut self, answer: Value, to: Option<C::Origin>) {
        let (Some(host), Some(shown)) = (self.host(), self.shown_ask.as_mut()) else { return };
        if shown.answering {
            if let Some(to) = &to {
                self.chat.update(to, &ask::card(&shown.request).footer("앞의 답을 넣는 중입니다"));
            }
            return;
        }
        shown.answering = true;
        let request = shown.request.clone();
        let ask_id = request.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        if let Some(to) = &to {
            self.chat.defer(to, true);
        }
        let sent = answer.clone();
        self.background(
            move || host.control("ask.answer", json!({"id": ask_id, "answer": sent}), None),
            move |b, result| {
                // 답한 뒤 상태(다음 질문, 다중 선택 표시)는 바로 다시 본다.
                b.ask_poll_at = Instant::now();
                let same = b.shown_ask.as_mut().filter(|s| s.request == request);
                match result {
                    Ok(_) => {
                        log("질문", "답을 넣음");
                        let closed = ask::closed(&request, &format!("답: {}", ask::answer_label(&request, &answer)));
                        let message_id = same.and_then(|s| {
                            s.settled = true;
                            s.answering = false;
                            s.message_id.clone()
                        });
                        match (&to, message_id) {
                            (Some(to), _) => b.chat.finish(to, &closed),
                            (None, Some(id)) => {
                                if let Err(e) = b.chat.revise_card(&id, &closed) {
                                    log("오류", &format!("질문 메시지를 고치지 못했습니다: {e}"));
                                }
                            }
                            (None, None) => {}
                        }
                    }
                    Err(e) => {
                        log("오류", &format!("답을 넣지 못했습니다: {e}"));
                        if let Some(s) = same {
                            s.answering = false;
                        }
                        match &to {
                            // 질문은 아직 열려 있다. 버튼을 그대로 두고 이유만 붙인다.
                            Some(to) => b.chat.finish(to, &ask::card(&request).footer(&format!("답을 넣지 못했습니다: {e}"))),
                            None => b.say(&format!("답을 넣지 못했습니다: {e}")),
                        }
                    }
                }
            },
        );
    }

    /// 주기적으로(1초 안팎) 부른다: 질문 목록 확인과 "입력 중" 표시 갱신.
    pub fn tick(&mut self) {
        if self.session_up && (self.busy || self.shown_ask.is_some()) && Instant::now() >= self.ask_poll_at {
            self.poll_asks();
        }
        if self.session_up && self.approvals && (self.busy || !self.shown_permits.is_empty()) && Instant::now() >= self.permit_poll_at {
            self.poll_permits();
        }
        if self.session_up && !self.busy && self.bare.as_ref().is_some_and(|bare| Instant::now() >= bare.at) {
            self.bare_start();
        }
        if self.session_up && self.busy && self.chain.continued && !self.chain.checking && self.chain.check_at.is_some_and(|at| Instant::now() >= at) {
            self.verify_running();
        }
        if (self.busy || self.sending > 0) && self.relay() && Instant::now() >= self.typing_at {
            self.chat.typing();
            self.typing_at = Instant::now() + Duration::from_secs(8);
        }
        // 질문에 답을 기다리는 동안은 진행 카드를 고치지 않는다(멈춰 있는 것은 세션이 아니라 사람이다).
        if self.working() && self.relay() && self.shown_ask.is_none() && self.progress.as_ref().is_some_and(|p| !p.refreshing && Instant::now() >= p.next_at) {
            self.refresh_progress();
        }
    }

    /// 진행 카드에 넣을 것을 세션 호스트에 물어 카드를 올리거나 고친다.
    fn refresh_progress(&mut self) {
        let (Some(host), Some(every), Some(progress)) = (self.host(), self.progress_every, self.progress.as_mut()) else { return };
        progress.refreshing = true;
        progress.next_at = Instant::now() + every;
        let (started, id) = (progress.started, host.session_id.clone());
        // 도는 도구는 세션 파일에서 읽는다. 턴의 시작을 보지 못했거나 세션 저장 위치를 모르면 보여 주지 않는다.
        let turn = match (&self.paths, self.turn_from) {
            (Some(paths), Some(from)) => outgoing::session_file(paths, &self.cwd, &id).map(|file| TurnLog { file, from, blobs: paths.blobs_dir() }),
            _ => None,
        };
        self.background(
            move || {
                let todos = host.query("todo.list").map_err(|e| log("오류", &format!("진행 카드: 할 일 조회 실패: {e}"))).ok();
                let last = host.query("session.last_assistant").map_err(|e| log("오류", &format!("진행 카드: 최근 글 조회 실패: {e}"))).ok();
                let messages = turn.map(|turn| outgoing::recent_messages(&turn, PROGRESS_BYTES)).transpose().map_err(|e| log("오류", &format!("진행 카드: {e}")));
                let tools = progress::running_tools(&messages.ok().flatten().unwrap_or_default());
                progress::Snapshot { todos, last: last.and_then(|items| items.first().and_then(Value::as_str).map(str::to_string)), tools }
            },
            move |b, snapshot| {
                // 그 사이 턴이 끝났거나 다른 턴이 시작됐으면 버린다.
                let open = u32::from(b.round_open);
                let Some((rounds, message)) = b.progress.as_mut().filter(|p| p.started == started).map(|p| {
                    p.refreshing = false;
                    (p.rounds + open, p.message.clone())
                }) else {
                    return;
                };
                if !b.working() || !b.bound_to(&id) {
                    return;
                }
                let card = progress::running(started.elapsed(), rounds, &snapshot);
                let outcome = match &message {
                    Some(message_id) => b.chat.revise_card(message_id, &card).map(|()| None),
                    None => b.chat.post_card(&card).map(Some),
                };
                match outcome {
                    Ok(Some(message_id)) => {
                        log("진행", &format!("카드를 올림 ({})", progress::elapsed(started.elapsed())));
                        if let Some(p) = b.progress.as_mut() {
                            p.message = Some(message_id);
                        }
                    }
                    Ok(None) => {}
                    Err(e) => log("오류", &format!("진행 카드 전송 실패: {e}")),
                }
            },
        );
    }

    /// 진행 카드를 닫는다: 올려 둔 카드가 있으면 `how`와 걸린 시간만 남긴 카드로 고친다.
    fn close_progress(&mut self, how: &str) {
        let Some(progress) = self.progress.take() else { return };
        if let Some(message_id) = progress.message
            && let Err(e) = self.chat.revise_card(&message_id, &progress::closed(how, progress.started.elapsed(), progress.rounds + u32::from(self.round_open)))
        {
            log("오류", &format!("진행 카드 전송 실패: {e}"));
        }
    }

    /// 허용한 사용자가 채팅 창에 쓴 글. `message_id`는 그 창에서 유일한 메시지 id다. `files`는 그 글에 붙어 온 파일이다.
    /// 이미지는 글과 함께 세션에 넣고, 그 밖의 파일은 저장한 뒤 경로를 글에 적는다(글 없이 첨부만 와도 넣는다).
    /// 작업 중인 턴에는 이미지를 넣을 수 없어 글과 파일만 넣는다.
    pub fn on_text(&mut self, message_id: &str, content: &str, files: Vec<Attachment>) {
        if !self.seen.first_time(message_id) {
            return;
        }
        let content = content.trim();
        log("받음", &if files.is_empty() { text::preview(content, 80) } else { format!("{} [첨부 {}개]", text::preview(content, 80), files.len()) });
        let Some(host) = self.host() else {
            self.say(NO_SESSION);
            return;
        };
        match content {
            "!stop" => {
                let (busy, continued) = (self.working(), self.chain.continued && self.mine);
                self.background(
                    move || stop_reply(&host, busy, continued),
                    |b, (line, paused)| {
                        b.goal_watch &= !paused;
                        b.say(&line);
                    },
                );
            }
            "!status" => self.say(if !self.session_up {
                "세션과 연결이 끊겨 다시 붙는 중입니다."
            } else if self.busy {
                "작업 중입니다."
            } else {
                "대기 중입니다."
            }),
            "" if files.is_empty() => self.say("빈 메시지는 전달하지 않습니다."),
            // 질문이 떠 있으면 이 글은 그 질문의 답이다(터미널에서 시작한 턴의 질문이어도 받는다).
            _ if self.shown_ask.is_some() => {
                if !files.is_empty() {
                    self.say("질문에 답하는 중에는 첨부를 넣을 수 없습니다. 답한 뒤에 다시 보내 주세요.");
                }
                if content.is_empty() {
                    return;
                }
                let parsed = self.shown_ask.as_ref().map(|s| ask::parse_answer(&s.request, content));
                match parsed {
                    Some(Ok(answer)) => self.submit_answer(answer, None),
                    Some(Err(guide)) => self.say(&guide),
                    None => {}
                }
            }
            _ => {
                let key = format!("{}-{message_id}", self.origin);
                let (busy, was_mine, text, id) = (self.working(), self.mine, content.to_string(), host.session_id.clone());
                let (fetch, store) = (self.fetch.clone(), self.store.clone());
                // 답이 오기 전에 턴이 시작될 수 있으니 이 턴이 채팅에서 온 것임을 먼저 적어 둔다.
                self.mine = true;
                self.sending += 1;
                self.typing_at = Instant::now();
                self.background(
                    move || {
                        if files.is_empty() {
                            Delivered { result: Some(deliver(&host, busy, &text, &key, &[])), images: 0, files: 0, skipped: Vec::new() }
                        } else {
                            deliver_with_files(&host, &store, &fetch, busy, &text, &key, &files)
                        }
                    },
                    move |b, delivered| {
                        if !b.bound_to(&id) {
                            return;
                        }
                        b.sending = b.sending.saturating_sub(1);
                        let refused = |b: &mut Bridge<C>, line: &str| {
                            if b.sending == 0 && !b.busy {
                                b.mine = was_mine;
                            }
                            b.say(line);
                        };
                        match delivered.result {
                            None => refused(b, &skipped_note(&delivered.skipped)),
                            Some(Ok(v)) if v.get("accepted").and_then(Value::as_bool) == Some(false) => refused(b, "세션이 이 글을 받지 않았습니다."),
                            Some(Ok(v)) => {
                                let how = if busy { "진행 중인 턴에 넣음" } else { "전달됨" };
                                let with = match (delivered.images, delivered.files) {
                                    (0, 0) => String::new(),
                                    (images, files) => format!(" 이미지 {images}개 파일 {files}개"),
                                };
                                log("턴", &format!("{how} turnId={}{with}", v.get("turnId").and_then(Value::as_str).unwrap_or("?")));
                                if !delivered.skipped.is_empty() {
                                    b.say(&skipped_note(&delivered.skipped));
                                }
                            }
                            // 답을 못 받았을 뿐 세션이 나중에 받을 수 있다. 그 턴의 답을 받도록 표시는 그대로 둔다.
                            Some(Err(HostError::Unreachable(e))) => b.say(&format!("세션이 아직 받지 않았습니다({e}). 세션이 받으면 답이 여기로 옵니다.")),
                            Some(Err(e)) => refused(b, &format!("전달하지 못했습니다: {e}")),
                        }
                    },
                );
            }
        }
    }

    /// 본 루프로 들어온 것을 처리한다.
    pub fn on_signal(&mut self, signal: Signal<C>) {
        match signal {
            Signal::Session(epoch, item) if epoch == self.epoch => self.on_session(item),
            Signal::HostGone(epoch) if epoch == self.epoch => {
                log("세션", "호스트 프로세스가 끝났습니다");
                let (mine, moved) = (self.mine, self.session_moved_to());
                self.unbind();
                // 옮겨져 있던 세션은 옮긴 폴더에서만 이어 띄울 수 있다. 그 폴더를 본다.
                let followed = moved.map(|dir| self.enter_folder(dir, None));
                if mine {
                    match followed {
                        None => self.say("세션이 끝났습니다. `/resume`으로 이어서 하거나 `/new`로 새로 시작하세요."),
                        Some(card) => self.say(&format!("세션이 끝났습니다. 그 세션이 옮겨 가 있던 폴더를 봅니다.\n\n{}", card.body)),
                    }
                }
            }
            // 세션을 바꾼 뒤 늦게 온 옛 세션의 항목.
            Signal::Session(..) | Signal::HostGone(_) => {}
            Signal::Done(apply) => apply(self),
        }
    }

    fn on_session(&mut self, item: Item) {
        match item {
            Item::Connected { .. } => {
                log("연결", "세션 호스트");
                self.session_up = true;
                self.catching_up = true;
                self.busy = false;
                self.chain = Chain::default();
                // 붙기 전에 시작된 턴은 어디서부터가 그 턴의 기록인지 모른다.
                self.turn_from = None;
                self.planned.clear();
            }
            Item::CaughtUp => {
                self.catching_up = false;
                if self.busy {
                    log("턴", "진행 중인 턴이 있습니다");
                }
                self.refresh_lists();
                // 허락 받기가 켜진 세션에 다시 붙었으면(봇을 다시 띄웠을 때) 이어서 요청을 받는다.
                self.poll_permits();
            }
            Item::Disconnected => {
                if self.session_up {
                    log("끊김", "세션 호스트");
                }
                if self.mine {
                    self.say("세션과 연결이 끊겼습니다. 진행 중이던 작업의 답을 받지 못할 수 있습니다.");
                }
                self.close_shown_ask("(세션과의 연결이 끊겼습니다)");
                self.close_permits("세션과의 연결이 끊겼습니다");
                self.close_progress("연결 끊김");
                self.session_up = false;
                self.busy = false;
                self.mine = false;
                self.chain = Chain::default();
                (self.bare, self.last_mine, self.tail) = (None, false, None);
                self.goal_watch = false;
            }
            Item::Gap { .. } => {
                log("끊김", "이벤트 일부를 놓쳤습니다");
                self.chain.overlap = false;
                self.chain.resync = true;
            }
            Item::Ring { frame, .. } if self.trace && !self.catching_up && { self.trace_event(&frame); false } => {}
            Item::Ring { frame, .. } => match frame.get("kind").and_then(Value::as_str) {
                // 재생 중인 지난 이벤트는 "지금 턴이 도는가"만 맞춘다.
                Some("agent_start") if self.catching_up => {
                    self.chain.overlap = self.busy && !has_command(&frame);
                    self.busy = true;
                }
                Some("agent_end") if self.catching_up => {
                    if !std::mem::take(&mut self.chain.overlap) {
                        self.busy = false;
                    }
                }
                // 앞 턴이 끝났다는 이벤트보다 먼저 온 식별자 없는 시작: 호스트가 앞 턴에 이어 붙인 턴이다. 앞 턴의 것은 그 턴이 끝날 때까지 둔다.
                // 식별자가 있는 시작은 호스트가 새로 받아들인 턴이다. 도는 턴이 있으면 호스트는 새 턴을 시작하지 않는다.
                Some("agent_start") if self.busy && !self.chain.resync && !has_command(&frame) => {
                    log("턴", "이어 붙은 턴 시작");
                    self.chain.overlap = true;
                    self.chain.next_from = self.turn_start();
                    self.chain.closed_rounds = std::mem::take(&mut self.chain.rounds);
                }
                // 명령으로 넣은 턴의 시작이 그 턴에 이어 붙은 턴의 시작보다 늦게 왔다. 호스트는 식별자 있는 시작을 저장한 뒤에 내서
                // 식별자 없는 시작에 추월당한다(종단 시험의 브리지 로그: `turn_start` `turn_end` `agent_start` `turn_start` `agent_start(명령)` `agent_end(명령)`).
                // 지금 도는 것은 이어 붙은 턴이고, 명령으로 넣은 턴의 끝이 따로 온다.
                Some("agent_start") if self.busy && has_command(&frame) && !self.chain.resync && !self.chain.overlap && self.chain.early.is_some() => {
                    log("턴", "시작(이어 붙은 턴이 먼저 시작됨)");
                    let (rounds, from) = self.chain.early.take().unwrap_or_default();
                    self.chain.overlap = true;
                    self.chain.next_from = from;
                    self.chain.closed_rounds = rounds;
                    self.chain.rounds = self.chain.rounds.saturating_sub(rounds);
                    // 끝난 턴에 이어 붙은 것으로 봤더라도 앞 턴은 이 명령의 턴이다.
                    (self.chain.continued, self.chain.owed, self.chain.check_at) = (false, false, None);
                }
                // 같은 일인데 시작이 더 늦어, 그 턴을 시작 이벤트 없는 턴으로 본 뒤다. 보통 턴으로 되돌리되 이어 붙은 턴이 도는 것은 그대로 둔다.
                Some("agent_start") if self.busy && has_command(&frame) && !self.chain.resync && self.chain.overlap && self.chain.bare => {
                    log("턴", "시작(이어 붙은 턴이 먼저 시작됨)");
                    self.mine = self.chain.bare_mine || self.sending > 0;
                    (self.chain.bare, self.chain.continued, self.chain.check_at) = (false, false, None);
                }
                Some("agent_start") => {
                    // 이 턴의 `turn_start`를 먼저 봤으면 그때 해 둔 것을 되돌리고, 그사이 끝난 모델 호출을 이 턴의 것으로 센다.
                    let early = match self.bare.take() {
                        Some(bare) => Some((bare.mine, bare.rounds, bare.from)),
                        None if self.busy && self.chain.bare => Some((self.chain.bare_mine, self.chain.rounds, self.turn_from)),
                        None => None,
                    };
                    if let Some((mine, _, _)) = early {
                        self.mine = mine || self.sending > 0;
                    }
                    // 끝난 것으로 본 턴 바로 뒤에 온 식별자 없는 시작: 호스트가 그 턴에 이어 붙인 턴이다. 누구의 턴인지도 잇는다.
                    // 호스트는 이어 붙인 턴의 시작을 앞 턴의 끝보다 먼저 내므로, 여기서는 앞 턴을 제 끝보다 먼저 끝낸 것이다
                    // (끝을 놓쳤거나, 턴 사이에 호스트가 돌지 않는다고 답했다). 앞 턴의 끝이 아직 올 수 있다.
                    let tail = self.tail.take().filter(|tail| !self.busy && !has_command(&frame) && Instant::now() < tail.until);
                    if tail.is_some() {
                        self.mine = self.last_mine || self.sending > 0;
                    }
                    log(
                        "턴",
                        match (tail.is_some(), self.mine) {
                            (true, true) => "시작(끝난 채팅 턴에 이어 붙음)",
                            (true, false) => "시작(끝난 터미널 턴에 이어 붙음)",
                            (false, true) => "시작(채팅)",
                            (false, false) => "시작(터미널)",
                        },
                    );
                    // 고칠 점을 보냈거나 다른 곳에서 턴을 시작했다: 올려 둔 계획은 더 승인을 기다리지 않는다.
                    self.close_plan("새 턴이 시작돼 닫혔습니다");
                    self.busy = true;
                    self.chain = Chain { rounds: early.map_or(0, |(_, rounds, _)| rounds), ..Chain::default() };
                    if !has_command(&frame) && let Some((_, rounds, _)) = early {
                        self.chain.early = Some((rounds, self.turn_start()));
                    }
                    if let Some(tail) = tail {
                        let (serial, check_at) = (self.next_serial(), Some(Instant::now() + CHECK_FIRST));
                        self.chain = Chain { continued: true, owed: true, idle: tail.idle, serial, check_at, ..std::mem::take(&mut self.chain) };
                    }
                    self.typing_at = Instant::now();
                    self.turn_from = early.map_or_else(|| self.turn_start(), |(_, _, from)| from);
                    self.planned.clear();
                    self.open_progress(self.chain.rounds);
                }
                Some("turn_start") => {
                    self.round_open = true;
                    if self.busy && self.chain.bare {
                        self.chain.check_at = Some(Instant::now() + CHECK_EVERY);
                    } else if !self.busy && !self.catching_up {
                        // 대기 중에 모델 호출이 시작됐다. 곧 `agent_start`가 오면 보통 턴이다. 오지 않으면 호스트가 스스로 돌린 턴이다
                        // (뒤로 넘긴 명령이 끝났다는 알림 글 등). 그 턴은 마지막으로 끝난 턴을 잇는 것으로 본다.
                        self.bare = Some(Bare { rounds: 0, from: self.turn_start(), at: Instant::now() + BARE_AFTER, mine: self.mine });
                        self.mine |= self.last_mine;
                    }
                }
                Some("turn_end") => {
                    self.round_open = false;
                    if self.busy && self.chain.bare {
                        self.chain.check_at = Some(Instant::now() + CHECK_BARE);
                    } else if !self.busy && let Some(bare) = self.bare.as_mut() {
                        bare.rounds += 1;
                        bare.at = bare.at.min(Instant::now() + BARE_SETTLE);
                        return;
                    }
                    // 앞 턴의 끝보다 이어 붙은 턴의 모델 호출이 먼저 끝났다: 호스트가 둘을 한 턴으로 끝낸다.
                    if std::mem::take(&mut self.chain.overlap) {
                        self.chain.rounds += self.chain.closed_rounds;
                        self.chain.next_from = None;
                    }
                    if !self.catching_up {
                        self.chain.rounds += 1;
                        if let Some(progress) = self.progress.as_mut() {
                            progress.rounds += 1;
                        }
                    }
                }
                Some("agent_end") if !self.busy => match self.bare.take() {
                    // 모델 호출은 봤는데 `agent_start`가 오지 않은 턴의 끝이다. 그 턴을 지금 끝낸다.
                    Some(bare) => {
                        log("턴", "시작을 보지 못한 턴의 끝");
                        if has_command(&frame) {
                            self.mine = bare.mine || self.sending > 0;
                        }
                        self.busy = true;
                        self.chain = Chain { rounds: bare.rounds, ..Chain::default() };
                        self.turn_from = bare.from;
                        self.run_ended(&frame);
                    }
                    // 도는 턴이 없다: 이미 끝난 것으로 본 턴의 끝이다.
                    None => log("턴", "끝(이미 끝난 것으로 본 턴)"),
                },
                // 먼저 끝낸 것으로 본 앞 턴의 끝이다: 이 턴은 아직 모델 호출을 하나도 끝내지 않았다(호스트는 앞 턴의 끝을 이어 붙인 턴의
                // 첫 모델 호출이 도는 동안 낸다). 모델 호출이 끝난 뒤에 온 끝은 이 턴의 것으로 본다(`/retry`로 다시 돌린 턴, 터미널에서 친 턴).
                Some("agent_end") if std::mem::take(&mut self.chain.owed) && self.chain.rounds == 0 => {
                    // 모델을 부르기 전에 끊긴 이 턴의 끝이었을 수도 있으니 호스트에 곧 묻는다.
                    log("턴", "앞 턴의 끝(이어 붙은 턴이 돌고 있음)");
                    self.chain.check_at = Some(Instant::now() + CHECK_BARE);
                }
                Some("agent_end") => self.run_ended(&frame),
                _ => {}
            },
            Item::Stream { frame } => match frame.get("kind").and_then(Value::as_str) {
                Some("tool_execution_start") => log("도구", frame.pointer("/payload/event/toolName").and_then(Value::as_str).unwrap_or("?")),
                Some("message_end") => {
                    let Some(reply) = text::assistant_text(&frame) else { return };
                    if text::calls_tools(&frame) {
                        log("중간", &text::preview(&reply, 80));
                    } else if self.relay() {
                        // 답에 적힌 파일은 턴이 끝나면 보낸다. 여기서는 어떤 파일인지만 정한다(내용은 읽지 않는다).
                        let shown = outgoing::plan(&reply, &self.session_root(), self.chat.file_limit(), &mut self.planned);
                        self.say(&shown);
                    } else {
                        log("답", &format!("(터미널 턴, 보내지 않음) {}", text::preview(&reply, 60)));
                    }
                }
                _ => {}
            },
        }
    }

    /// 받은 이벤트의 종류와 그때의 상태를 로그에 적는다(`GJC_BRIDGE_TRACE`를 줬을 때만). 턴의 시작·끝을 잘못 짚었을 때 순서를 보려는 것이다.
    fn trace_event(&self, frame: &Value) {
        let kind = frame.get("kind").and_then(Value::as_str).unwrap_or("?");
        let command = if has_command(frame) { "명령" } else { "-" };
        log("이벤트", &format!("{kind} {command} (작업 중 {}, 내 턴 {}, 겹침 {}, 이어 붙음 {}, 끝 남음 {}, 호출 {})", self.busy, self.mine, self.chain.overlap, self.chain.continued, self.chain.owed, self.chain.rounds));
    }

    /// 턴이 끝났다는 이벤트(`agent_end`)를 반영한다. 이어 붙은 턴이 끝 이벤트 없이 끝난 것을 알았을 때도 부른다(식별자 없는 끝으로).
    fn run_ended(&mut self, frame: &Value) {
        let relay = self.relay();
        // 이어 붙은 턴이 이미 돌고 있으면 이 끝은 앞 턴의 것이다.
        let continuing = std::mem::take(&mut self.chain.overlap);
        let (continued, rounds) = (self.chain.continued, if continuing { self.chain.closed_rounds } else { self.chain.rounds });
        log("턴", if continuing { "끝(이어 붙은 턴이 돌고 있음)" } else { "끝" });
        self.close_progress("작업 끝");
        if continued && rounds == 1 {
            self.chain.idle += 1;
        } else if continued {
            self.chain.idle = 0;
        }
        let extras = self.turn_extras(relay);
        if continuing {
            // 도는 턴은 끝난 턴을 잇는다: 누구의 턴인지(`mine`)도 그대로 잇는다.
            self.chain.continued = true;
            self.chain.serial = self.next_serial();
            self.chain.checking = false;
            self.chain.check_at = Some(Instant::now() + CHECK_FIRST);
            self.turn_from = self.chain.next_from.take();
            self.open_progress(self.chain.rounds);
            if relay && self.chain.idle >= IDLE_TURNS {
                self.pause_idle_goal();
            }
        } else {
            self.busy = false;
            self.tail = Some(Tail { until: Instant::now() + TAIL, idle: self.chain.idle });
            self.chain = Chain::default();
            self.last_mine = self.mine;
            // 넣는 중인 글이 있으면 다음 턴이 그 글의 턴이다.
            self.mine = self.sending > 0;
            self.apply_wish();
            if relay && self.goal_watch {
                self.report_goal();
            }
            // 계획 모드에서 모델이 승인을 구하면 원본은 턴을 끊는다. 끊겨 끝난 턴마다 그것인지 본다.
            if relay && Ended::from_frame(frame).reason.as_deref() == Some("cancelled") {
                self.check_plan();
            }
        }
        match self.feed {
            Feed::Ring => self.report_turn(Ended::from_frame(frame), relay, continued, extras),
            // 옮겨진 세션의 턴에서는 모델 호출 이벤트도 스트림도 오지 않는다(모듈 문서 "작업 폴더"). 스트림으로 받은 답이 없으니 물어본다.
            Feed::Stream if rounds == 0 && self.session_moved_to().is_some() => self.report_turn(Ended::from_frame(frame), relay, continued, extras),
            Feed::Stream if relay => self.send_extras(extras),
            Feed::Stream => {}
        }
    }

    /// 대기 중에 시작된 모델 호출에 `agent_start`가 따라오지 않았다: 호스트가 시작·끝 이벤트 없이 돌리는 턴으로 본다.
    /// 뒤로 넘긴 명령이 끝나면 호스트는 알림 글로 모델을 부르는데, 그때 도는 턴이 없으면 `turn_start`·`turn_end`만 낸다
    /// (실측 `appclone/bench/host-notice-ring-original.txt`). 끝은 [`Self::verify_running`]으로 안다.
    fn bare_start(&mut self) {
        let Some(bare) = self.bare.take() else { return };
        self.tail = None;
        log("턴", if self.mine { "시작(세션이 스스로 돌림, 채팅 턴을 이음)" } else { "시작(세션이 스스로 돌림)" });
        self.busy = true;
        let check_at = Some(Instant::now() + if self.round_open { CHECK_EVERY } else { Duration::ZERO });
        self.chain = Chain { continued: true, bare: true, bare_mine: bare.mine, rounds: bare.rounds, serial: self.next_serial(), check_at, ..Chain::default() };
        self.typing_at = Instant::now();
        self.turn_from = bare.from;
        self.planned.clear();
        self.open_progress(bare.rounds);
    }

    /// 이어 붙은 턴이 아직 도는지 세션 호스트에 묻는다(`Q03`의 `isStreaming`).
    /// 호스트는 알림 글로 이어 붙인 턴에는 끝 이벤트를 따로 내지 않는다. 앞 턴의 끝이 그 턴의 모델 호출보다 먼저 오면
    /// 이벤트만으로는 목표 재촉으로 이어 붙은 턴(제 끝이 온다)과 가릴 수 없다.
    fn verify_running(&mut self) {
        let Some(host) = self.host() else { return };
        self.chain.checking = true;
        let (id, serial) = (host.session_id.clone(), self.chain.serial);
        self.background(
            move || host.query("Q03").map(|items| items.first().and_then(|c| c.get("isStreaming")).and_then(Value::as_bool)),
            move |b, result| {
                if b.bound_to(&id) {
                    b.settle_check(serial, result.map_err(|e| e.to_string()));
                }
            },
        );
    }

    /// [`Self::verify_running`]의 결과를 반영한다. 그 사이 다른 턴으로 넘어갔으면(`serial`이 다르면) 버린다.
    fn settle_check(&mut self, serial: u64, streaming: Result<Option<bool>, String>) {
        if serial != self.chain.serial || !self.busy || !self.chain.continued {
            return;
        }
        self.chain.checking = false;
        match streaming {
            // 이어 붙는 턴 사이에는 호스트가 잠깐 돌지 않는다고 답한다(목표로 이어지는 동안 602번 물어 5번,
            // `parity/goal_ring_probe.py`의 `GOAL_SAMPLE`). 한 번 더 물어 그대로일 때만 끝난 것으로 본다.
            Ok(Some(false)) if !std::mem::replace(&mut self.chain.doubted, true) => self.chain.check_at = Some(Instant::now() + CHECK_AGAIN),
            Ok(Some(false)) => {
                log("턴", if self.chain.bare { "세션이 스스로 돌린 턴이 끝났습니다" } else { "이어 붙은 턴이 끝 이벤트 없이 끝났습니다" });
                self.chain.overlap = false;
                self.run_ended(&json!({"kind": "agent_end", "payload": {}}));
            }
            // 시작 이벤트 없는 턴에서 모델 호출이 끝나 있으면 곧 끝날 것이니 금방 다시 묻는다.
            Ok(Some(true)) => {
                self.chain.doubted = false;
                self.chain.check_at = Some(Instant::now() + if self.chain.bare && !self.round_open { CHECK_BARE } else { CHECK_EVERY });
            }
            Ok(None) => log("턴", "세션이 도는 중인지 알 수 없습니다(isStreaming 없음)"),
            Err(e) => {
                log("오류", &format!("세션 상태 조회 실패: {e}"));
                self.chain.check_at = Some(Instant::now() + CHECK_EVERY);
            }
        }
    }

    /// 지금의 세션 파일 크기. 파일이 아직 없으면(새 세션) 0, 세션 저장 위치를 모르면 `None`.
    fn turn_start(&self) -> Option<u64> {
        let (paths, bound) = (self.paths.as_ref()?, self.bound.as_ref()?);
        Some(outgoing::session_file(paths, &self.cwd, &bound.host.session_id).and_then(|file| std::fs::metadata(file).ok()).map_or(0, |m| m.len()))
    }

    /// 끝난 턴에서 더 보낼 것을 찾을 준비. 턴 동안 모아 둔 것을 가져간다.
    fn turn_extras(&mut self, relay: bool) -> Extras {
        let planned = std::mem::take(&mut self.planned);
        let from = self.turn_from.take();
        if relay && from.is_none() && self.paths.is_some() {
            log("이미지", "턴의 시작을 보지 못해 도구 결과의 이미지는 찾지 않습니다");
        }
        let log = match (&self.paths, &self.bound, from) {
            (Some(paths), Some(bound), Some(from)) => outgoing::session_file(paths, &self.cwd, &bound.host.session_id).map(|file| TurnLog { file, from, blobs: paths.blobs_dir() }),
            _ => None,
        };
        Extras { root: self.session_root(), limit: self.chat.file_limit(), planned, log }
    }

    /// 파일과 알릴 글을 채팅 창으로 보낸다.
    fn hand_over(&self, files: Vec<Outgoing>, notes: &[String]) {
        if !files.is_empty() {
            let names = files.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ");
            log("보냄", &format!("파일 {}개: {}", files.len(), text::preview(&names, 120)));
            if let Err(e) = self.chat.send_files(files) {
                log("오류", &format!("전송 실패: {e}"));
            }
        }
        if !notes.is_empty() {
            self.say(&notes.join("\n"));
        }
    }

    /// 스트림을 받을 때: 답은 이미 보냈다. 턴이 끝난 지금 답에 적힌 파일과 도구 결과의 이미지를 보낸다.
    fn send_extras(&mut self, extras: Extras) {
        if extras.planned.is_empty() && extras.log.is_none() {
            return;
        }
        let Some(id) = self.bound.as_ref().map(|b| b.host.session_id.clone()) else { return };
        self.background(
            move || gather(extras),
            move |b, (files, notes)| {
                if b.bound_to(&id) {
                    b.hand_over(files, &notes);
                }
            },
        );
    }

    /// 스트림을 받지 않을 때: 끝난 턴의 답을 세션 호스트에 물어봐 채팅 창에 보낸다. 보내지 않는 턴(터미널 턴)은 끝난 모양만 로그에 남긴다.
    /// `continued`면 호스트가 이어 붙인 턴이다. 그 턴의 답은 `session.last_assistant`로만 얻으므로 앞서 보낸 글과 같으면 보내지 않는다.
    fn report_turn(&mut self, ended: Ended, relay: bool, continued: bool, mut extras: Extras) {
        if !relay {
            let how = match &ended.failure {
                Some((code, message, _)) => format!("실패 {code}: {message}"),
                None => ended.reason.clone().unwrap_or_default(),
            };
            log("답", &format!("(터미널 턴, 보내지 않음) {how}"));
            return;
        }
        let Some(host) = self.host() else { return };
        let id = host.session_id.clone();
        let source = answer::Live { host, paths: self.paths.clone() };
        self.background(
            move || {
                // 답에 적힌 파일을 정하고 글의 표기를 바꾼다. 이어서 그 파일과 도구 결과의 이미지를 읽는다.
                let reply = answer::fetch(&source, &ended, ANSWER_POLL).map(|reply| reply.map(|text| outgoing::plan(&text, &extras.root, extras.limit, &mut extras.planned)));
                let (files, notes) = gather(extras);
                (reply, files, notes)
            },
            move |b, (reply, files, notes)| {
                if !b.bound_to(&id) {
                    return;
                }
                match reply {
                    Ok(Some(reply)) => b.say_turn(reply, continued),
                    Ok(None) => log("답", "(보낼 글 없이 끝남)"),
                    Err(e) => b.say(&format!("턴은 끝났지만 답을 가져오지 못했습니다({e}). 터미널에서 확인하세요.")),
                }
                b.hand_over(files, &notes);
            },
        );
    }

    /// 도는 턴의 진행 카드를 준비한다. `rounds`는 그 턴에서 이미 끝난 모델 호출 수다.
    fn open_progress(&mut self, rounds: u32) {
        let now = Instant::now();
        self.progress = self.progress_every.map(|every| Progress { started: now, rounds, message: None, next_at: now + every, refreshing: false });
    }

    /// 도구 없이 글만 답하는 턴이 잇달아 이어 붙었다: 목표를 멈추고 알린다. 멈출 목표가 없으면(다른 까닭으로 이어 붙은 턴) 로그만 남긴다.
    fn pause_idle_goal(&mut self) {
        let Some(host) = self.host() else { return };
        log("목표", &format!("도구 없이 끝난 이어 붙은 턴이 {}번 이어져 목표를 멈춥니다", self.chain.idle));
        // 멈추면 이어짐이 끝난다. 그때 목표를 또 알리지 않는다.
        self.chain.idle = 0;
        self.goal_watch = false;
        self.background(
            move || goal_operate(&host, "pause", None),
            |b, result| match result {
                Ok(state) => match commands::goal_stalled(&state, IDLE_TURNS) {
                    Some(card) => b.post(&card),
                    None => log("목표", "멈출 목표가 없습니다"),
                },
                Err(e) => log("목표", &format!("멈추지 못했습니다: {e}")),
            },
        );
    }

    /// 채팅으로 정한 목표의 턴이 더 이어지지 않는다: 목표가 어떻게 됐는지 알린다.
    fn report_goal(&mut self) {
        let Some(host) = self.host() else { return };
        let id = host.session_id.clone();
        self.background(
            move || goal_operate(&host, "get", None),
            move |b, result| {
                if !b.bound_to(&id) {
                    return;
                }
                match result {
                    Ok(state) => {
                        // 아직 진행 중이면(턴을 멈췄거나 턴이 실패했다) 다음 턴이 끝날 때 다시 본다.
                        b.goal_watch = b.goal_watch && commands::goal_status(&state) == Some("active");
                        b.post(&commands::goal_settled(&state));
                    }
                    Err(e) => log("목표", &format!("상태를 보지 못했습니다: {e}")),
                }
            },
        );
    }

    /// 스트림을 받지 않을 때 턴의 답을 보낸다. 이어 붙은 턴이 앞서 보낸 글을 그대로 내놓으면(새 글 없이 끝났다) 보내지 않는다.
    fn say_turn(&mut self, reply: String, continued: bool) {
        if continued && self.last_reply.as_deref() == Some(reply.as_str()) {
            log("답", "(이어 붙은 턴이 새 글 없이 끝남)");
            return;
        }
        self.say(&reply);
        self.last_reply = Some(reply);
    }

    fn post(&self, card: &Card) {
        if let Err(e) = self.chat.post_card(card) {
            log("오류", &format!("전송 실패: {e}"));
        }
    }

    /// 작업 중에 받아 둔 모델 바꾸기를 턴이 끝난 지금 한다. 결과는 새 메시지로 알린다(명령에 대한 답은 이미 했다).
    fn apply_wish(&mut self) {
        let (Some(host), Some(selector)) = (self.host(), self.wish_model.take()) else { return };
        log("명령", &format!("미뤄 둔 모델 바꾸기 {selector}"));
        let id = host.session_id.clone();
        self.background(
            move || host.control("model.set", json!({"id": selector}), None).and_then(|_| load_models(&host)),
            move |b, result| {
                let card = match result {
                    Ok(models) => {
                        let card = commands::model_changed(&models);
                        if b.bound_to(&id) {
                            b.models.store(models);
                        }
                        card
                    }
                    Err(e) => commands::note("모델", &e.to_string(), Tone::Bad),
                };
                if let Err(e) = b.chat.post_card(&card) {
                    log("오류", &format!("전송 실패: {e}"));
                }
            },
        );
    }

    fn past_sessions(&self) -> Vec<Past> {
        self.paths.as_ref().map(|p| launch::past_sessions(p, &self.cwd, commands::MENU_LIMIT)).unwrap_or_default()
    }

    /// 명령 옵션에 넣을 후보 `(보이는 글, 값)`. 친 글로 거른 것이며, 개수와 길이 한도는 전송 계층이 맞춘다.
    /// 세션 호스트를 기다리지 않는다: 받아 둔 목록으로 답하고, 오래됐으면 뒤에서 다시 받는다.
    pub fn suggest(&mut self, command: &str, option: &str, typed: &str) -> Vec<(String, String)> {
        if matches!(command, "model" | "effort" | "skill") && !(self.models.fresh() && self.skills.fresh()) {
            self.refresh_lists();
        }
        if matches!((command, option), ("cd", "path") | ("move", "path")) {
            // 경로를 적는 중이면 그 아래 폴더를, 아니면 세션이 있는 폴더 가운데 친 글이 든 것을 보인다.
            // 상대 경로는 `/cd`면 보는 폴더에서, `/move`면 세션이 일하는 폴더에서 본다.
            if folder::path_like(typed) {
                let base = if command == "move" { self.session_root() } else { self.cwd.clone() };
                return folder::complete(&base, folder::home().as_deref(), typed, commands::MENU_LIMIT);
            }
            let known = self.known_folders(usize::MAX).into_iter().filter_map(|f| {
                let path = f.path.to_str()?.to_string();
                Some((format!("{path} — {}", f.when), path))
            });
            return commands::filter_suggestions(known.collect(), typed);
        }
        let candidates: Vec<(String, String)> = match (command, option) {
            ("resume", "session") => self.past_sessions().into_iter().map(|s| (format!("{} {}", s.when, s.label), s.id)).collect(),
            ("model", "name") => self
                .models
                .items
                .iter()
                .filter_map(|m| {
                    let selector = commands::model_selector(m)?;
                    Some((format!("{selector} — {}", m.get("name").and_then(Value::as_str).unwrap_or_default()), selector))
                })
                .collect(),
            ("effort", "level") => commands::valid_levels(&self.models.items).into_iter().map(|l| (l.clone(), l)).collect(),
            ("goal", "goal") => commands::goal_suggestions(),
            ("approve", "mode") => commands::approve_suggestions(),
            ("plan", "mode") => commands::plan_suggestions(),
            ("skill", "name") => self
                .skills
                .items
                .iter()
                .filter_map(|s| {
                    let name = s.get("name")?.as_str()?;
                    Some((format!("{name} — {}", text::preview(s.get("description").and_then(Value::as_str).unwrap_or_default(), 60)), name.to_string()))
                })
                .collect(),
            _ => Vec::new(),
        };
        commands::filter_suggestions(candidates, typed)
    }

    /// 세션 호스트에 다녀오는 명령의 공통 틀: "처리 중"으로 답해 두고, `job`을 따로 돌린 뒤, `then`이 만든 카드로 답을 채운다.
    fn deferred<R: Send + 'static>(&self, to: C::Origin, button: bool, job: impl FnOnce() -> R + Send + 'static, then: impl FnOnce(&mut Bridge<C>, R) -> Card + Send + 'static) {
        self.chat.defer(&to, button);
        self.background(job, move |b, result| {
            let card = then(b, result);
            b.chat.finish(&to, &card);
        });
    }

    /// 모델 목록을 새로 받아 `show`가 만든 카드로 답한다.
    fn with_models(&self, to: C::Origin, button: bool, host: Host, title: &'static str, show: impl FnOnce(&Bridge<C>, &[Value]) -> Card + Send + 'static) {
        let id = host.session_id.clone();
        self.deferred(
            to,
            button,
            move || load_models(&host),
            move |b, result| match result {
                Ok(models) => {
                    let card = show(b, &models);
                    if b.bound_to(&id) {
                        b.models.store(models);
                    }
                    card
                }
                Err(e) => commands::note(title, &e.to_string(), Tone::Bad),
            },
        );
    }

    fn set_model(&mut self, to: C::Origin, button: bool, host: Host, selector: String) {
        if self.working() {
            // 지금 보내면 턴이 끝날 때까지 호스트의 순서 줄을 막는다. 기억해 두었다가 턴이 끝나면 바꾼다.
            let card = commands::note("모델", &format!("세션이 작업 중입니다. 이 턴이 끝나면 `{selector}`로 바꿉니다."), Tone::Info);
            self.wish_model = Some(selector);
            if button { self.chat.update(&to, &card) } else { self.chat.reply(&to, &card) }
            return;
        }
        let id = host.session_id.clone();
        self.deferred(
            to,
            button,
            move || host.control("model.set", json!({"id": selector}), None).and_then(|_| load_models(&host)),
            move |b, result| match result {
                Ok(models) => {
                    let card = commands::model_changed(&models);
                    if b.bound_to(&id) {
                        b.models.store(models);
                    }
                    card
                }
                Err(e) => commands::note("모델", &e.to_string(), Tone::Bad),
            },
        );
    }

    /// 추론 강도는 작업 중에도 바로 바뀐다(실측: 도구 실행 중 33 ms).
    fn set_effort(&mut self, to: C::Origin, button: bool, host: Host, level: String) {
        let id = host.session_id.clone();
        self.deferred(
            to,
            button,
            move || host.control("thinking.set", json!({"level": level}), None).and_then(|_| load_models(&host)),
            move |b, result| match result {
                Ok(models) => {
                    let card = commands::note("추론 강도를 바꿨습니다", &format!("지금 `{}`", commands::model_line(&models).1), Tone::Good);
                    if b.bound_to(&id) {
                        b.models.store(models);
                    }
                    card
                }
                Err(e) => commands::note("추론 강도", &e.to_string(), Tone::Bad),
            },
        );
    }

    /// 작업 중이면 거절 카드로 답하고 `true`를 돌려준다. 턴이 끝나야 답하는 제어를 보내 순서 줄을 막지 않기 위해서다.
    fn refuse_if_working(&self, to: &C::Origin, button: bool, title: &str) -> bool {
        if !self.working() {
            return false;
        }
        let card = commands::note(title, BUSY, Tone::Muted);
        if button { self.chat.update(to, &card) } else { self.chat.reply(to, &card) }
        true
    }

    /// 턴을 시작하는 제어(`skill.invoke`, `retry.last`)를 보낸다. 받아들여지면 그 턴의 답을 채팅 창에 보낸다.
    fn start_turn(&mut self, to: C::Origin, button: bool, host: Host, turn: TurnStart) {
        if self.refuse_if_working(&to, button, turn.title) {
            return;
        }
        let (was_mine, id) = (self.mine, host.session_id.clone());
        self.mine = true;
        self.sending += 1;
        let TurnStart { operation, input, key, title, accepted, nothing } = turn;
        self.deferred(
            to,
            button,
            move || host.turn_control(operation, input, key.as_deref()),
            move |b, result| {
                if b.bound_to(&id) {
                    b.sending = b.sending.saturating_sub(1);
                    if result.is_err() && b.sending == 0 && !b.busy {
                        b.mine = was_mine;
                    }
                }
                match (result, nothing) {
                    (Ok(_), _) => accepted,
                    (Err(e), Some((code, card))) if e.code() == Some(code) => card,
                    (Err(e), _) => commands::note(title, &e.to_string(), Tone::Bad),
                }
            },
        );
    }

    /// 목표를 정하거나(`objective`가 있을 때) 멈춘 목표를 잇고 턴을 시작한다. 받아들여지면 그 턴의 답을 채팅 창에 보낸다.
    fn start_goal(&mut self, to: C::Origin, host: Host, request_id: &str, objective: Option<String>) {
        if self.refuse_if_working(&to, false, "목표") {
            return;
        }
        let (was_mine, id) = (self.mine, host.session_id.clone());
        self.mine = true;
        self.sending += 1;
        let key = format!("{}-g-{request_id}", self.origin);
        self.deferred(
            to,
            false,
            move || begin_goal(&host, objective.as_deref(), &key),
            move |b, outcome| {
                if b.bound_to(&id) {
                    b.sending = b.sending.saturating_sub(1);
                    if matches!(outcome, GoalStart::Started { .. }) {
                        b.goal_watch = true;
                    } else if b.sending == 0 && !b.busy {
                        b.mine = was_mine;
                    }
                }
                commands::goal_started(&outcome)
            },
        );
    }

    fn invoke_skill(&mut self, to: C::Origin, button: bool, host: Host, request_id: &str, name: &str, args: Option<&str>) {
        let key = format!("{}-i-{request_id}", self.origin);
        let mut input = json!({"name": name, "clientRef": key});
        if let Some(args) = args {
            input["args"] = json!(args);
        }
        let accepted = commands::note("스킬을 실행합니다", &format!("`{name}` {}", args.unwrap_or_default()), Tone::Good);
        self.start_turn(to, button, host, TurnStart { operation: "skill.invoke", input, key: Some(key), title: "스킬", accepted, nothing: None });
    }

    /// 명령을 실행하고 `to`에 답한다. `request_id`는 이 요청의 유일한 id로, 세션에 넣는 멱등 키에 쓴다.
    pub fn on_command(&mut self, to: C::Origin, request_id: &str, command: Command) {
        log("명령", &format!("{command:?}"));
        // 세션이 없어도 되는 명령.
        match &command {
            Command::New => {
                let (launcher, cwd, left) = (self.launcher.clone(), self.cwd.clone(), self.asking_host());
                self.deferred(to, false, move || moved(left, launcher.start_new(&cwd).map(|e| e.session_id)), |b, outcome| b.attach(outcome, "새 세션"));
                return;
            }
            Command::Resume(None) => {
                let live = self.live_sessions();
                let bound = self.bound.as_ref().map(|b| b.host.session_id.clone());
                self.chat.reply(&to, &commands::resume_menu(&self.past_sessions(), &live, bound.as_deref()));
                return;
            }
            Command::Resume(Some(id)) => {
                self.resume(to, false, id);
                return;
            }
            Command::Cd(None) => {
                self.chat.reply(&to, &commands::folder_menu(&self.cwd, self.live_sessions().len(), &self.known_folders(commands::MENU_LIMIT + 1)));
                return;
            }
            Command::Cd(Some(path)) => {
                match folder::resolve(&self.cwd, folder::home().as_deref(), path) {
                    Ok(dir) => self.change_folder(to, false, dir),
                    Err(e) => self.chat.reply(&to, &commands::note("작업 폴더", &e, Tone::Bad)),
                }
                return;
            }
            _ => {}
        }
        let Some(host) = self.host() else {
            self.chat.reply(&to, &commands::note("세션 없음", NO_SESSION, Tone::Muted));
            return;
        };
        match command {
            Command::New | Command::Resume(_) | Command::Cd(_) => {}
            Command::Move(None) => self.chat.reply(&to, &commands::session_moved(None)),
            Command::Move(Some(path)) => self.move_session(to, host, &path),
            Command::Status => {
                let (h, root) = (host.clone(), self.session_root());
                self.deferred(
                    to,
                    false,
                    move || (load_models(&h), h.query("Q03").ok().and_then(|items| items.into_iter().next()).and_then(|c| c.get("usage").cloned())),
                    move |b, (models, usage)| match models {
                        Ok(models) => {
                            let card = commands::status(&host.session_id, &root.to_string_lossy(), &models, usage.as_ref(), b.busy, b.shown_ask.is_some());
                            if b.bound_to(&host.session_id) {
                                b.models.store(models);
                            }
                            card
                        }
                        Err(e) => commands::note("세션 상태", &e.to_string(), Tone::Bad),
                    },
                );
            }
            Command::Model(Some(selector)) => self.set_model(to, false, host, selector),
            Command::Model(None) => self.with_models(to, false, host, "모델", |b, models| {
                let card = commands::model_menu(models, "");
                match &b.wish_model {
                    Some(wish) => card.footer(&format!("이 턴이 끝나면 {wish}로 바꿉니다")),
                    None => card,
                }
            }),
            Command::Effort(Some(level)) => self.set_effort(to, false, host, level),
            Command::Effort(None) => self.with_models(to, false, host, "추론 강도", |_, models| commands::effort_menu(models)),
            Command::Skills => {
                let id = host.session_id.clone();
                self.deferred(
                    to,
                    false,
                    move || host.query("Q11"),
                    move |b, result| match result {
                        Ok(items) => {
                            let card = commands::skills(&items);
                            if b.bound_to(&id) {
                                b.skills.store(items);
                            }
                            card
                        }
                        Err(e) => commands::note("스킬", &e.to_string(), Tone::Bad),
                    },
                );
            }
            Command::Skill { name, args } => self.invoke_skill(to, false, host, request_id, &name, args.as_deref()),
            Command::Usage => {
                self.deferred(
                    to,
                    false,
                    move || host.query("usage.get"),
                    |_, result| match result {
                        Ok(items) => commands::usage(items.first()),
                        Err(e) => commands::note("사용량", &e.to_string(), Tone::Bad),
                    },
                );
            }
            Command::Todo => {
                self.deferred(
                    to,
                    false,
                    move || host.query("todo.list"),
                    |_, result| match result {
                        Ok(phases) => commands::todos(&phases),
                        Err(e) => commands::note("할 일", &e.to_string(), Tone::Bad),
                    },
                );
            }
            Command::Diff(filter) => {
                let id = host.session_id.clone();
                self.chat.defer(&to, false);
                self.background(
                    move || host.query("diff.list_files"),
                    move |b, result| {
                        let items = match result {
                            Ok(items) => items,
                            Err(e) => {
                                b.chat.finish(&to, &commands::note("바뀐 파일", &e.to_string(), Tone::Bad));
                                return;
                            }
                        };
                        let files = commands::changed_files(&items, filter.as_deref());
                        let card = commands::diff_summary(&files, items.len(), filter.as_deref());
                        let diff = commands::diff_text(&files);
                        // 그 사이 다른 세션으로 옮겼으면 내용은 보내지 않는다(카드는 명령의 답이라 보낸다).
                        if diff.is_empty() || !b.bound_to(&id) {
                            b.chat.finish(&to, &card);
                            return;
                        }
                        match commands::diff_inline(&diff) {
                            Some(text) => {
                                b.chat.finish(&to, &card);
                                b.say(&text);
                            }
                            None if diff.len() as u64 <= b.chat.file_limit() => {
                                b.chat.finish(&to, &card);
                                b.hand_over(vec![Outgoing { name: "changes.diff".to_string(), mime: Some("text/plain; charset=utf-8"), caption: None, bytes: diff.into_bytes() }], &[]);
                            }
                            None => b.chat.finish(&to, &card.footer("바뀐 내용이 너무 커서 보내지 못했습니다. 파일을 골라 다시 보세요: /diff 경로")),
                        }
                    },
                );
            }
            Command::Last => {
                let id = host.session_id.clone();
                self.chat.defer(&to, false);
                self.background(
                    move || host.query("session.last_assistant"),
                    move |b, result| match result {
                        Ok(items) => {
                            let said = items.first().and_then(Value::as_str).map(str::trim).filter(|said| !said.is_empty());
                            b.chat.finish(&to, &commands::last(said.is_some()));
                            // 그 사이 다른 세션으로 옮겼으면 글은 보내지 않는다.
                            if let Some(said) = said.filter(|_| b.bound_to(&id)) {
                                b.say(said);
                            }
                        }
                        Err(e) => b.chat.finish(&to, &commands::note("마지막 답", &e.to_string(), Tone::Bad)),
                    },
                );
            }
            Command::Jobs => {
                self.deferred(
                    to,
                    false,
                    move || host.query("runtime.jobs.list"),
                    |_, result| match result {
                        Ok(items) => commands::jobs(items.first(), SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)),
                        Err(e) => commands::note("뒤에서 도는 작업", &e.to_string(), Tone::Bad),
                    },
                );
            }
            Command::Export => {
                let (id, limit) = (host.session_id.clone(), self.chat.file_limit());
                self.chat.defer(&to, false);
                self.background(
                    move || export_session(&host, limit),
                    move |b, result| match result {
                        Ok(file) if b.bound_to(&id) => {
                            b.chat.finish(&to, &commands::exported(&file.name, file.bytes.len() as u64));
                            b.hand_over(vec![file], &[]);
                        }
                        Ok(_) => b.chat.finish(&to, &commands::note("대화 내보내기", "그 사이 다른 세션으로 옮겨서 파일을 보내지 않았습니다.", Tone::Muted)),
                        Err(e) => b.chat.finish(&to, &commands::note("대화 내보내기", &e, Tone::Bad)),
                    },
                );
            }
            Command::Rename(None) => self.chat.reply(&to, &commands::renamed("", None)),
            Command::Rename(Some(name)) => {
                let shown = name.clone();
                self.deferred(
                    to,
                    false,
                    move || host.control("session.rename", json!({"name": name}), None),
                    move |_, result| match result {
                        Ok(value) => commands::renamed(&shown, Some(value.get("renamed").and_then(Value::as_bool) == Some(true))),
                        Err(e) => commands::note("세션 이름", &e.to_string(), Tone::Bad),
                    },
                );
            }
            Command::Btw(None) => self.chat.reply(&to, &commands::side_usage(false)),
            Command::Btw(Some(question)) if question.len() > side::MAX_QUESTION_BYTES => self.chat.reply(&to, &commands::side_usage(true)),
            Command::Btw(Some(question)) => {
                // 턴이 도는 중에도 받는다. 호스트가 순서 줄 밖에서 바로 답한다.
                let (id, input) = (host.session_id.clone(), self.side.input(&question));
                self.chat.defer(&to, false);
                self.background(
                    // 호스트는 답을 최대 120초 기다린다(원본 `session/btw-contract.ts:11`).
                    move || host.control_slow("btw.ask", input),
                    move |b, result| match result {
                        Ok(value) => {
                            let reply = value.get("reply").and_then(Value::as_str).unwrap_or_default().trim().to_string();
                            // 그 사이 세션을 옮겼으면 답은 보여 주되(명령의 답이다) 새 세션의 곁대화로 기억하지는 않는다.
                            if !reply.is_empty() && b.bound_to(&id) {
                                b.side.remember(&question, &reply);
                            }
                            let (card, more) = commands::side_reply(&question, &reply);
                            b.chat.finish(&to, &card);
                            if let Some(text) = more {
                                b.say(&text);
                            }
                        }
                        Err(e) => b.chat.finish(&to, &commands::side_refused(e.code(), &e.to_string())),
                    },
                );
            }
            Command::Goal(Goal::Show) => self.deferred(
                to,
                false,
                move || goal_operate(&host, "get", None),
                |_, result| match result {
                    Ok(state) => commands::goal_shown(&state),
                    Err(e) => commands::note("목표", &e.to_string(), Tone::Bad),
                },
            ),
            Command::Goal(Goal::Set(objective)) if objective.is_empty() => self.chat.reply(&to, &commands::goal_usage()),
            Command::Goal(Goal::Set(objective)) => self.start_goal(to, host, request_id, Some(objective)),
            Command::Goal(Goal::Resume) => self.start_goal(to, host, request_id, None),
            // 멈추기는 턴 도중에도 받는다(호스트가 바로 답한다). 도는 턴은 그대로 끝나고, 그 뒤로 이어가지 않는다.
            Command::Goal(Goal::Pause) => self.deferred(
                to,
                false,
                move || goal_operate(&host, "pause", None),
                |b, result| match result {
                    Ok(state) => {
                        b.goal_watch = false;
                        commands::goal_paused(&state)
                    }
                    Err(e) => commands::note("목표", &e.to_string(), Tone::Bad),
                },
            ),
            Command::Goal(Goal::Drop) => self.chat.reply(
                &to,
                &commands::confirm("goaldrop", &host.session_id, "목표 버리기", "이 세션의 목표를 버립니다. 쓴 토큰과 시간의 기록은 세션 로그에 남습니다.", "버리기"),
            ),
            Command::Retry => {
                let nothing = commands::note("다시 시도할 턴이 없습니다", "실패했거나 중단된 턴이 있을 때만 쓸 수 있습니다.", Tone::Muted);
                let accepted = commands::note("다시 시도합니다", "마지막 턴을 다시 돌립니다.", Tone::Good);
                self.start_turn(to, false, host, TurnStart { operation: "retry.last", input: json!({}), key: None, title: "다시 시도", accepted, nothing: Some(("nothing_to_retry", nothing)) });
            }
            Command::Approve(switch) => self.approve(to, host, switch),
            Command::Plan(switch) => self.plan(to, false, host, switch),
            Command::Stop => {
                let (busy, continued) = (self.working(), self.chain.continued && self.mine);
                self.deferred(
                    to,
                    false,
                    move || stop_reply(&host, busy, continued),
                    |b, (line, paused)| {
                        // 여기서 멈춘 목표는 이어짐이 끝날 때 또 알리지 않는다.
                        b.goal_watch &= !paused;
                        commands::note("멈춤", &line, Tone::Muted)
                    },
                );
            }
            Command::Compact => {
                if self.refuse_if_working(&to, false, "요약") {
                    return;
                }
                self.deferred(
                    to,
                    false,
                    move || host.control_slow("compaction.run", json!({})),
                    |_, result| match result {
                        Ok(_) => commands::note("요약했습니다", "대화를 요약해 컨텍스트를 줄였습니다.", Tone::Good),
                        Err(e) => commands::note("요약", &e.to_string(), Tone::Bad),
                    },
                );
            }
            Command::Clear => {
                if !self.refuse_if_working(&to, false, "대화 비우기") {
                    self.chat.reply(&to, &commands::confirm("clear", &host.session_id, "대화 비우기", "이 세션의 대화 내용을 비웁니다. 되돌릴 수 없습니다.", "비우기"));
                }
            }
            Command::Exit => {
                let description = format!("세션 `{}`의 gjc를 끝냅니다. 나중에 `/resume`으로 이어서 할 수 있습니다.", short(&host.session_id));
                self.chat.reply(&to, &commands::confirm("exit", &host.session_id, "세션 끝내기", &description, "끝내기"));
            }
        }
    }

    /// 띄우거나 찾은 세션에 붙고 답 카드를 만든다.
    fn attach(&mut self, outcome: Result<Moved, String>, title: &str) -> Card {
        match outcome {
            Ok(Moved { session_id, left }) => {
                self.bind(&session_id);
                let connected = format!("세션 `{session_id}`에 연결했습니다. 여기에 쓰면 이 세션에 전달합니다.");
                match left_note(left) {
                    None => commands::note(title, &connected, Tone::Good),
                    Some((more, tone)) => commands::note(title, &format!("{connected}\n\n{more}"), tone),
                }
            }
            Err(e) => {
                log("오류", &e);
                commands::note(title, &e, Tone::Bad)
            }
        }
    }

    /// 붙어 있는 세션이 지금 일하는 폴더. 세션이 옮겨졌으면(모듈 문서 "작업 폴더") 이 add-on이 보는 폴더와 다르다.
    /// 세션 파일이 아직 없거나 헤더를 읽지 못하면 보는 폴더로 본다.
    fn session_root(&self) -> PathBuf {
        let folder = match (&self.paths, &self.bound) {
            (Some(paths), Some(bound)) => outgoing::session_file(paths, &self.cwd, &bound.host.session_id).and_then(|file| outgoing::session_folder(&file)),
            _ => None,
        };
        folder.unwrap_or_else(|| self.cwd.clone())
    }

    /// 붙어 있는 세션이 다른 폴더로 옮겨져 있으면 그 폴더.
    fn session_moved_to(&self) -> Option<PathBuf> {
        Some(self.session_root()).filter(|root| *root != self.cwd)
    }

    /// `/move`: 붙어 있는 세션을 `path`로 옮긴다. 상대 경로는 세션이 지금 일하는 폴더에서 본다.
    fn move_session(&mut self, to: C::Origin, host: Host, path: &str) {
        if self.refuse_if_working(&to, false, "세션 옮기기") {
            return;
        }
        let from = self.session_root();
        let dir = match folder::resolve(&from, folder::home().as_deref(), path) {
            Ok(dir) if dir == from => return self.chat.reply(&to, &commands::note("세션 옮기기", "세션이 이미 그 폴더에서 일합니다.", Tone::Muted)),
            Ok(dir) => dir,
            Err(e) => return self.chat.reply(&to, &commands::session_moved(Some(Err(&e)))),
        };
        let Some(target) = dir.to_str().map(str::to_string) else {
            return self.chat.reply(&to, &commands::session_moved(Some(Err("경로에 UTF-8이 아닌 글자가 있어 옮기지 못했습니다."))));
        };
        let id = host.session_id.clone();
        self.deferred(
            to,
            false,
            move || host.control("session.cwd.move", json!({"path": target}), None),
            move |b, result| match result {
                Ok(_) => {
                    log("세션", &format!("{id}를 {}(으)로 옮김", dir.display()));
                    // 폴더에 딸린 스킬이 달라질 수 있다.
                    if b.bound_to(&id) {
                        b.skills = Cached::default();
                    }
                    commands::session_moved(Some(Ok((&dir, &id))))
                }
                // 원본은 옮기지 못한 까닭을 알려 주지 않는다(`internal: Control operation failed.`, 실측).
                Err(e) => commands::session_moved(Some(Err(&format!("세션 호스트가 옮기기를 거절했습니다: {e}\n그 폴더에 쓸 수 있는지 확인하세요.")))),
            },
        );
    }

    /// 붙어 있는 세션을 끝내고 그 세션이 일하는 폴더에서 이어 띄운 뒤 다시 붙는다(`/move` 답 카드의 버튼).
    /// 옮겨진 세션이 잃은 이벤트(모듈 문서 "작업 폴더")가 돌아오고 endpoint가 그 폴더로 온다. 호스트의 기억에만 있던 것(뒤에서 도는 작업, 허락 받기)은 사라진다.
    fn restart_session(&mut self, to: C::Origin, host: Host) {
        const TITLE: &str = "세션 다시 띄우기";
        if self.refuse_if_working(&to, true, TITLE) {
            return;
        }
        let (id, folder, launcher) = (host.session_id.clone(), self.session_root(), self.launcher.clone());
        // 먼저 떨어진다. 붙은 채로 끝내면 끝난 것을 알아챈 쪽([`Signal::HostGone`])이 채팅 창에 "세션이 끝났습니다"를 따로 쓴다.
        self.unbind();
        let from = folder.clone();
        self.deferred(
            to,
            true,
            // 실패의 앞 값은 세션이 끝나 있는지다.
            move || {
                let Some(endpoint) = host.endpoint() else {
                    return Err((true, "세션 호스트가 이미 끝났습니다. `/resume`으로 이어서 하세요.".to_string()));
                };
                launch::terminate(&endpoint).map_err(|e| (false, e))?;
                launcher.resume(&from, &host.session_id).map(|e| e.session_id).map_err(|e| (true, format!("세션은 끝냈지만 다시 띄우지 못했습니다: {e}\n`/resume`으로 이어서 하세요.")))
            },
            move |b, outcome| {
                let place = commands::coded(&folder);
                // 기다리는 사이 다른 명령으로 다른 세션에 붙었으면 그대로 둔다.
                if b.bound.is_some() {
                    return match outcome {
                        Ok(_) => commands::note(TITLE, &format!("세션 `{id}`를 {place}에서 다시 띄웠습니다. 지금은 다른 세션에 붙어 있습니다."), Tone::Good),
                        Err((_, e)) => commands::note(TITLE, &e, Tone::Bad),
                    };
                }
                // 끝난 세션은 그 세션이 일하던 폴더에서만 이어 띄울 수 있다. 끝내지 못했으면 보던 곳에서 그대로 붙어 있는다.
                let ended = !matches!(outcome, Err((false, _)));
                let saved = if ended && b.cwd != folder { b.watch_folder(folder.clone()) } else { Ok(()) };
                let mut card = match outcome {
                    Ok(session_id) => {
                        b.bind(&session_id);
                        commands::note(TITLE, &format!("세션 `{session_id}`를 {place}에서 다시 띄워 연결했습니다. 여기에 쓰면 이 세션에 전달합니다."), Tone::Good)
                    }
                    Err((_, e)) => {
                        log("오류", &e);
                        if !ended {
                            b.bind(&id);
                        }
                        commands::note(TITLE, &e, Tone::Bad)
                    }
                };
                if saved.is_err() {
                    card.body.push_str(MEMO_TROUBLE);
                    if card.tone == Tone::Good {
                        card.tone = Tone::Warn;
                    }
                }
                card
            },
        );
    }

    /// 지금 폴더에서 도는 세션들의 id.
    fn live_sessions(&self) -> Vec<String> {
        host::live_endpoints(&self.cwd).into_iter().map(|e| e.session_id).collect()
    }

    /// 세션이 있는 폴더들(최근에 쓴 것부터).
    fn known_folders(&self, limit: usize) -> Vec<folder::Folder> {
        self.paths.as_ref().map(|p| folder::known(p, limit)).unwrap_or_default()
    }

    /// 작업 폴더를 `dir`(정규화된 경로)로 옮긴다. 허락 받기를 켜 둔 세션을 떠나면 먼저 끈다(호스트에 다녀오므로 따로 돌린다).
    fn change_folder(&mut self, to: C::Origin, button: bool, dir: PathBuf) {
        if dir == self.cwd {
            let card = commands::note("작업 폴더", "이미 이 폴더입니다.", Tone::Muted);
            if button { self.chat.update(&to, &card) } else { self.chat.reply(&to, &card) }
            return;
        }
        let left = self.asking_host();
        self.deferred(to, button, move || left.map(|host| approvals_off(&host).map(|_| ()).map_err(|e| e.to_string())), move |b, left| b.enter_folder(dir, left));
    }

    /// 붙어 있던 세션을 놓고 `dir`을 보기 시작한다. 옮긴 폴더를 적어 두지 못했으면 `Err`(까닭은 로그에 남긴다).
    fn watch_folder(&mut self, dir: PathBuf) -> Result<(), ()> {
        self.unbind();
        log("폴더", &format!("{}(으)로 옮김", dir.display()));
        self.cwd = dir;
        self.plan_reader = plan_reader_in(self.paths.clone(), self.cwd.clone());
        match self.memo.as_ref().map(|memo| memo.save(&self.cwd)) {
            Some(Err(e)) => {
                log("오류", &format!("옮긴 폴더를 적어 두지 못함: {e}"));
                Err(())
            }
            _ => Ok(()),
        }
    }

    /// 붙어 있던 세션을 놓고 `dir`을 보기 시작한다. 거기서 도는 세션이 하나면 붙는다.
    fn enter_folder(&mut self, dir: PathBuf, left: Option<Result<(), String>>) -> Card {
        let saved = self.watch_folder(dir);
        let mut more = left_note(left);
        // 떠난 세션에 대한 안내가 이미 문제를 알리고 있으면 그쪽을 남긴다(그건 사용자가 손써야 하는 일이다).
        if saved.is_err() && !more.as_ref().is_some_and(|(_, tone)| *tone == Tone::Warn) {
            let kept = more.map(|(text, _)| text).unwrap_or_default();
            more = Some((format!("{kept}{MEMO_TROUBLE}").trim_start().to_string(), Tone::Warn));
        }
        let live = self.live_sessions();
        if let [only] = live.as_slice() {
            self.bind(only);
        }
        commands::folder_changed(&self.cwd, &live, !self.past_sessions().is_empty(), more)
    }

    /// 세션을 이어 띄워 붙는다(이미 떠 있으면 그대로 붙는다). 띄우는 데 수십 초가 걸릴 수 있어 따로 돌린다.
    fn resume(&mut self, to: C::Origin, button: bool, session_id: &str) {
        if self.bound_to(session_id) {
            let card = commands::note("이어하기", "이미 이 세션에 연결돼 있습니다.", Tone::Muted);
            if button { self.chat.update(&to, &card) } else { self.chat.reply(&to, &card) }
            return;
        }
        // 지금 폴더에서 돌고 있는 세션은 파일이 어디에 있든 그대로 붙는다(옮겨진 세션의 endpoint는 띄운 폴더에 남는다).
        // 다른 폴더에서 돌고 있으면 그 폴더를 보고 붙는다. 세션 파일이 지금 폴더에 있어도 그렇다:
        // 다른 폴더에서 띄워 이 폴더로 옮겨 온 세션을 여기서 또 띄우면 한 세션을 두 프로세스가 돌리게 된다.
        // 돌고 있지 않은 다른 폴더의 세션이면(옮겨졌던 세션, 다른 폴더에서 쓰던 세션) 그 폴더에서 띄우고 그 폴더를 본다.
        let alive_here = self.live_sessions().iter().any(|id| id == session_id);
        let away = match &self.paths {
            Some(paths) if !alive_here && launch::valid_session_id(session_id) => outgoing::hosted_in(paths, session_id)
                .or_else(|| outgoing::session_file(paths, &self.cwd, session_id).and_then(|file| outgoing::session_folder(&file)))
                .filter(|dir| *dir != self.cwd),
            _ => None,
        };
        let (launcher, cwd, id, left) = (self.launcher.clone(), away.clone().unwrap_or_else(|| self.cwd.clone()), session_id.to_string(), self.asking_host());
        self.deferred(to, button, move || moved(left, launcher.resume(&cwd, &id).map(|e| e.session_id)), move |b, outcome| {
            // 띄웠을 때만 폴더를 옮긴다.
            let entered = match (&outcome, away) {
                (Ok(_), Some(dir)) => {
                    let saved = b.watch_folder(dir.clone());
                    Some((dir, saved))
                }
                _ => None,
            };
            let mut card = b.attach(outcome, "이어하기");
            if let Some((dir, saved)) = entered {
                card.body.push_str(&format!("\n\n이 세션의 폴더 `{}`를 봅니다.", dir.to_string_lossy().replace('`', "'")));
                if saved.is_err() {
                    card.body.push_str(MEMO_TROUBLE);
                    card.tone = Tone::Warn;
                }
            }
            card
        });
    }

    /// 버튼이나 메뉴 선택. `id`는 카드에 단 버튼·메뉴 id이고 `values`는 메뉴에서 고른 값이다.
    /// 메뉴가 없어 버튼으로 그린 전송 계층은 `"<메뉴 id>:<값>"`을 `id`로 준다. `request_id`는 [`Bridge::on_command`]와 같다.
    pub fn on_button(&mut self, to: C::Origin, request_id: &str, id: &str, values: &[String]) {
        let (action, target) = id.split_once(':').unwrap_or((id, ""));
        log("명령", &format!("버튼 {action}"));
        // 메뉴에서 고른 값. 메뉴를 버튼으로 그린 전송 계층은 id 뒤에 붙여 준다.
        let chosen = values.first().cloned().or_else(|| (!target.is_empty()).then(|| target.to_string()));
        match action {
            "cancel" => self.chat.update(&to, &commands::note("취소했습니다", "아무것도 바꾸지 않았습니다.", Tone::Muted)),
            "model" | "modelgroup" | "effort" | "skill" => {
                let (Some(host), Some(value)) = (self.host(), chosen) else {
                    self.chat.update(&to, &commands::note("세션 없음", NO_SESSION, Tone::Muted));
                    return;
                };
                match action {
                    "model" => self.set_model(to, true, host, value),
                    "effort" => self.set_effort(to, true, host, value),
                    "skill" => self.invoke_skill(to, true, host, request_id, &value, None),
                    // 받아 둔 목록이 있으면 바로 다음 묶음을 보여 준다.
                    _ if self.models.at.is_some() => self.chat.update(&to, &commands::model_menu(&self.models.items, &value)),
                    _ => self.with_models(to, true, host, "모델", move |_, models| commands::model_menu(models, &value)),
                }
            }
            "resume" => {
                let Some(session_id) = chosen else { return };
                self.resume(to, true, &session_id);
            }
            "cd" => {
                let Some(key) = chosen else { return };
                // 메뉴에는 경로의 지문만 실려 있다. 지금 아는 폴더에서 다시 찾는다.
                match self.known_folders(usize::MAX).into_iter().find(|f| f.key == key) {
                    Some(found) => self.change_folder(to, true, found.path),
                    None => self.chat.update(&to, &commands::note("작업 폴더", "그 폴더를 더 이상 찾지 못했습니다. `/cd`로 목록을 다시 여세요.", Tone::Muted)),
                }
            }
            permit::ACTION => self.answer_permit(to, target),
            plan::ACTION => self.plan_button(to, request_id, target),
            "ask" | "askctl" => match self.shown_ask.as_ref().and_then(|s| ask::component_answer(&s.request, id)) {
                Some(answer) => self.submit_answer(answer, Some(to)),
                None => self.chat.update(&to, &commands::note("질문", "이미 닫힌 질문입니다.", Tone::Muted)),
            },
            commands::RESTART => match self.host().filter(|h| h.session_id == target) {
                Some(host) => self.restart_session(to, host),
                None => self.chat.update(&to, &commands::note("취소했습니다", "그 세션에는 더 이상 연결돼 있지 않습니다.", Tone::Muted)),
            },
            "exit" | "clear" | "goaldrop" => {
                let Some(host) = self.host().filter(|h| h.session_id == target) else {
                    self.chat.update(&to, &commands::note("취소했습니다", "그 세션에는 더 이상 연결돼 있지 않습니다.", Tone::Muted));
                    return;
                };
                if action == "goaldrop" {
                    self.deferred(
                        to,
                        true,
                        move || goal_operate(&host, "drop", None),
                        |b, result| match result {
                            Ok(goal) => {
                                b.goal_watch = false;
                                commands::goal_dropped(&goal)
                            }
                            Err(e) => commands::note("목표", &e.to_string(), Tone::Bad),
                        },
                    );
                    return;
                }
                if action == "clear" {
                    if self.refuse_if_working(&to, true, "대화 비우기") {
                        return;
                    }
                    self.deferred(
                        to,
                        true,
                        move || host.control_confirmed("context.clear", json!({})),
                        |b, result| match result {
                            Ok(_) => {
                                b.side.clear();
                                commands::note("대화를 비웠습니다", "이 세션은 빈 대화로 이어집니다.", Tone::Good)
                            }
                            Err(e) => commands::note("대화 비우기", &e.to_string(), Tone::Bad),
                        },
                    );
                    return;
                }
                let session_id = host.session_id.clone();
                // 옮겨져 있던 세션은 옮긴 폴더에서만 이어 띄울 수 있다. 끝낸 뒤 그 폴더를 본다.
                let moved = if self.bound_to(&session_id) { self.session_moved_to() } else { None };
                self.deferred(
                    to,
                    true,
                    move || host.endpoint().ok_or_else(|| "세션 호스트가 이미 끝났습니다".to_string()).and_then(|e| launch::terminate(&e)),
                    move |b, outcome| match outcome {
                        Ok(()) => {
                            let ended = format!("세션 `{}`를 끝냈습니다.", short(&session_id));
                            let still = b.bound_to(&session_id);
                            if still {
                                b.unbind();
                            }
                            // 프로세스가 끝난 것을 먼저 알아채 이미 그 폴더로 옮겨 가 있을 수 있다([`Signal::HostGone`]).
                            let followed = match moved {
                                Some(dir) if still => Some(b.enter_folder(dir, None)),
                                Some(dir) if b.cwd == dir => Some(commands::note("", &format!("작업 폴더를 {}로 옮겼습니다.", commands::coded(&dir)), Tone::Good)),
                                _ => None,
                            };
                            match followed {
                                None => commands::note("세션을 끝냈습니다", &format!("{ended} `/resume`으로 이어서 하거나 `/new`로 새로 시작하세요."), Tone::Good),
                                Some(card) => commands::note("세션을 끝냈습니다", &format!("{ended} 그 세션이 옮겨 가 있던 폴더를 봅니다.\n\n{}", card.body), card.tone),
                            }
                        }
                        Err(e) => commands::note("세션 끝내기", &e, Tone::Bad),
                    },
                );
            }
            _ => self.chat.update(&to, &commands::note("모르는 버튼", "이 버튼은 처리할 수 없습니다.", Tone::Bad)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, channel};

    /// 보낸 것을 적어 두기만 하는 채팅 창.
    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn note(&self, line: String) {
            self.sent.lock().unwrap().push(line);
        }
    }

    impl Chat for Recorder {
        type Origin = ();
        fn text_limit(&self) -> usize {
            10
        }
        fn send_text(&self, text: &str) -> Result<(), String> {
            self.note(format!("text:{text}"));
            Ok(())
        }
        fn post_card(&self, card: &Card) -> Result<String, String> {
            self.note(format!("post:{}", card.title));
            Ok("m1".into())
        }
        fn revise_card(&self, message_id: &str, card: &Card) -> Result<(), String> {
            self.note(format!("revise:{message_id}:{}", card.title));
            Ok(())
        }
        fn typing(&self) {}
        fn reply(&self, _: &(), card: &Card) {
            self.note(format!("reply:{}", card.title));
        }
        fn update(&self, _: &(), card: &Card) {
            self.note(format!("update:{}", card.title));
        }
        fn defer(&self, _: &(), button: bool) {
            self.note(format!("defer:{button}"));
        }
        fn finish(&self, _: &(), card: &Card) {
            self.note(format!("finish:{}", card.title));
        }
        fn file_limit(&self) -> u64 {
            1024
        }
        fn send_files(&self, files: Vec<Outgoing>) -> Result<(), String> {
            let listed: Vec<String> = files.iter().map(|f| format!("{}({}바이트{})", f.name, f.bytes.len(), f.caption.as_ref().map(|c| format!(", {c}")).unwrap_or_default())).collect();
            self.note(format!("files:{}", listed.join("+")));
            Ok(())
        }
    }

    fn bridge() -> (Bridge<Recorder>, Receiver<Signal<Recorder>>) {
        let cwd = std::env::temp_dir().join(format!("gjc-bridge-engine-{}", std::process::id()));
        let (tx, rx) = channel();
        let setup = Setup { cwd, memo: None, all_turns: false, feed: Feed::Stream, paths: None, launcher: Launcher { command: "false".into(), tmux_session: "none".into(), append_prompt: None }, emit: Arc::new(move |s| tx.send(s).is_ok()), origin: "test", fetch: Arc::new(|file: &Attachment| match file.source.as_str() {
            "없음" => Err("HTTP 404".to_string()),
            "메모.txt" => Ok(b"hello".to_vec()),
            _ => Ok(b"\x89PNG\r\n\x1a\n-test".to_vec()),
        }), files_dir: Some(std::env::temp_dir().join(format!("gjc-bridge-engine-files-{}", std::process::id()))), progress_every: None, close_review: Arc::new(|_, _| Ok(false)) };
        (Bridge::new(Recorder::default(), setup), rx)
    }

    /// 없는 세션에 붙은 것처럼 꾸민다(호스트 요청은 닿지 못해 곧바로 실패한다).
    fn fake_bind(b: &mut Bridge<Recorder>) {
        b.bound = Some(Bound { host: Host::new(&b.cwd, "s1"), stop: Arc::new(AtomicBool::new(false)) });
        b.session_up = true;
    }

    /// 따로 돌린 작업 `n`개가 끝나기를 기다려 결과를 반영한다.
    fn pump(b: &mut Bridge<Recorder>, rx: &Receiver<Signal<Recorder>>, n: usize) {
        for _ in 0..n {
            let signal = rx.recv_timeout(Duration::from_secs(10)).expect("따로 돌린 작업이 끝나지 않았다");
            b.on_signal(signal);
        }
    }

    fn sent(bridge: &Bridge<Recorder>) -> Vec<String> {
        bridge.chat().sent.lock().unwrap().clone()
    }

    #[test]
    fn 같은_메시지는_한_번만_처리한다() {
        let mut seen = Seen { ids: VecDeque::new() };
        assert!(seen.first_time("a"));
        assert!(!seen.first_time("a"));
        for i in 0..300 {
            assert!(seen.first_time(&i.to_string()));
        }
        assert_eq!(seen.ids.len(), 256);
        assert!(seen.first_time("a"), "오래된 id는 밀려난다");
    }

    #[test]
    fn 세션이_없으면_안내만_한다() {
        let (mut b, _rx) = bridge();
        b.on_text("1", "안녕", Vec::new());
        b.on_text("1", "안녕", Vec::new());
        // 글 한도(10자)에 맞춰 나눠 보내고, 같은 메시지는 다시 처리하지 않는다.
        let texts = sent(&b);
        assert!(texts.len() > 1 && texts.iter().all(|t| t.chars().count() <= "text:".len() + 10), "{texts:?}");
        assert_eq!(texts.iter().map(|t| t.trim_start_matches("text:")).collect::<String>().replace(['\n', ' '], ""), NO_SESSION.replace(' ', ""));

        let (mut b, _rx) = bridge();
        b.on_command((), "r1", Command::Status);
        b.on_command((), "r2", Command::Resume(None));
        b.on_button((), "r", "cancel", &[]);
        b.on_button((), "r", "ask:a1:0", &[]);
        b.on_button((), "r", "exit:s1", &[]);
        b.on_button((), "r", "model:x/y", &[]);
        b.on_button((), "r", "뭔가", &[]);
        assert_eq!(sent(&b), ["reply:세션 없음", "reply:이어서 할 세션", "update:취소했습니다", "update:질문", "update:취소했습니다", "update:세션 없음", "update:모르는 버튼"]);
        assert!(b.suggest("model", "name", "").is_empty());
        assert!(b.suggest("nope", "x", "").is_empty());
    }

    #[test]
    fn 옮겨진_세션은_옮긴_폴더에서_일하는_것으로_본다() {
        let root = std::env::temp_dir().join(format!("gjc-bridge-engine-move-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["start", "away", "state"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let root = std::fs::canonicalize(&root).unwrap();
        let (start, away) = (root.join("start"), root.join("away"));
        let (mut b, rx) = bridge();
        b.cwd = start.clone();
        let paths = gjc_session::Paths::with_agent_dir(root.join(".gjc/agent"));
        // 옮겨진 세션: 세션 파일은 옮긴 폴더(`away`)의 세션 폴더에 있고 헤더의 `cwd`도 그 폴더다. 브리지는 띄운 폴더(`start`)를 본다.
        let sessions = paths.session_dir(&away);
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("2026-11-12T00-00-00-000Z_s1.jsonl"), format!("{}\n", json!({"type": "session", "version": 5, "id": "s1", "cwd": away.to_str().unwrap()}))).unwrap();
        b.paths = Some(paths);
        b.memo = Some(Memo { file: root.join("state/folder.json"), base: start.clone() });
        assert_eq!((b.session_root(), b.session_moved_to()), (start.clone(), None), "붙은 세션이 없으면 보는 폴더");
        fake_bind(&mut b);
        assert_eq!((b.session_root(), b.session_moved_to()), (away.clone(), Some(away.clone())));

        // 옮겨진 세션에는 원본이 스트림을 보내지 않는다: 스트림을 받는 방식이어도 턴이 끝나면 답을 물어본다(여기서는 호스트에 닿지 못한다).
        (b.busy, b.mine) = (true, true);
        b.on_signal(Signal::Session(b.epoch, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": "agent_end", "payload": {"commandId": "c", "turnId": "t"}}) }));
        pump(&mut b, &rx, 1);
        assert!(sent(&b).concat().replace("text:", "").replace(['\n', ' '], "").starts_with("턴은끝났지만답을가져오지못했습니다"), "{:?}", sent(&b));
        b.chat().sent.lock().unwrap().clear();
        assert_eq!(b.suggest("move", "path", "../star"), [(format!("{}/../start", away.display()), format!("{}/../start", away.display()))], "상대 경로는 세션이 일하는 폴더에서 본다");

        // 폴더를 안 적으면 쓰는 법을 알려 주고, 없는 폴더와 이미 일하는 폴더는 호스트에 묻지 않고 답한다.
        b.on_command((), "r1", Command::Move(None));
        b.on_command((), "r2", Command::Move(Some("없는 폴더".into())));
        b.on_command((), "r3", Command::Move(Some("../away".into())));
        assert_eq!(sent(&b), ["reply:세션 옮기기", "reply:세션 옮기기", "reply:세션 옮기기"]);
        // 호스트가 옮기지 못하면(여기서는 닿지 못한다) 그렇게 답하고, 보는 폴더는 그대로다.
        b.on_command((), "r4", Command::Move(Some("../start".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b)[3..], ["defer:false", "finish:세션 옮기기"]);
        assert_eq!(b.cwd, start);
        assert!(b.memo.as_ref().unwrap().load().is_none(), "보는 폴더를 옮기지 않았으면 적지 않는다");
        // 다시 띄우기 버튼: 다른 세션의 것은 받지 않는다. 세션이 이미 끝나 있으면(여기서는 호스트를 찾지 못한다) 그렇게 답하고,
        // 그 세션을 이어 띄울 수 있는 폴더(세션이 옮겨 가 있던 폴더)를 본다.
        b.on_button((), "r4a", "restart:다른세션", &[]);
        assert!(b.bound.is_some() && b.cwd == start);
        b.on_button((), "r4b", "restart:s1", &[]);
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b)[5..], ["update:취소했습니다", "defer:true", "finish:세션 다시 띄우기"]);
        assert!(b.bound.is_none() && b.cwd == away, "{:?}", b.cwd);
        assert_eq!(b.memo.as_ref().unwrap().load(), Some(away.clone()));
        std::fs::remove_file(root.join("state/folder.json")).unwrap();
        b.cwd = start.clone();
        fake_bind(&mut b);

        // 그 세션의 프로세스가 끝나면 세션이 옮겨 가 있던 폴더를 본다(거기서만 이어 띄울 수 있다).
        let epoch = b.epoch;
        b.mine = true;
        b.on_signal(Signal::HostGone(epoch));
        assert!(b.bound.is_none() && b.cwd == away, "{:?}", b.cwd);
        assert_eq!(b.memo.as_ref().unwrap().load(), Some(away.clone()));
        let said = sent(&b).last().unwrap().clone();
        assert!(said.starts_with("text:"), "{said}");

        // 옮겨지지 않은 세션이 끝나면 보는 폴더는 그대로다.
        std::fs::remove_file(sessions.join("2026-11-12T00-00-00-000Z_s1.jsonl")).unwrap();
        fake_bind(&mut b);
        let epoch = b.epoch;
        b.on_signal(Signal::HostGone(epoch));
        assert!(b.bound.is_none() && b.cwd == away);

        // 다른 폴더(`start`)에서 띄워 이 폴더로 옮겨 온 세션이 돌고 있으면, 여기서 또 띄우지 않고 그 폴더를 보고 붙는다.
        let id = "01a1cc85-d33a-778a-8d76-e5ed8f96ca4e";
        let paths = b.paths.clone().unwrap();
        std::fs::write(sessions.join(format!("2026-11-12T00-00-00-000Z_{id}.jsonl")), format!("{}\n", json!({"type": "session", "version": 5, "id": id, "cwd": away.to_str().unwrap()}))).unwrap();
        assert_eq!(outgoing::hosted_in(&paths, id), None, "도는 곳이 없다");
        let launched = paths.session_dir(&start);
        std::fs::create_dir_all(&launched).unwrap();
        std::fs::write(launched.join(".gjc-managed-session-scope.v2.json"), json!({"schemaVersion": 1, "canonicalPath": start.to_str().unwrap()}).to_string()).unwrap();
        assert_eq!(outgoing::hosted_in(&paths, id), None, "그 폴더에 endpoint가 없다");
        std::fs::create_dir_all(start.join(".gjc/state/sdk")).unwrap();
        std::fs::write(start.join(format!(".gjc/state/sdk/{id}.json")), json!({"pid": std::process::id(), "sessionId": id, "token": "t", "url": "ws://127.0.0.1:9/", "version": 1}).to_string()).unwrap();
        assert_eq!(outgoing::hosted_in(&paths, id), Some(start.clone()));
        let before = sent(&b).len();
        b.on_command((), "r5", Command::Resume(Some(id.into())));
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b)[before..], ["defer:false", "finish:이어하기"]);
        assert_eq!(b.cwd, start, "그 세션이 도는 폴더를 본다");
        assert_eq!(b.bound.as_ref().map(|bound| bound.host.session_id.as_str()), Some(id));
        assert_eq!(b.session_root(), away, "세션이 일하는 폴더는 옮겨 온 폴더다");
        b.unbind();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 작업_폴더를_옮기면_세션을_놓고_그_폴더를_본다() {
        let root = std::env::temp_dir().join(format!("gjc-bridge-engine-cd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["start", "next/inner", "used", "state"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let root = std::fs::canonicalize(&root).unwrap();
        let (mut b, rx) = bridge();
        b.cwd = root.join("start");
        let paths = gjc_session::Paths::with_agent_dir(root.join(".gjc/agent"));
        // 세션이 있는 폴더 하나(`used`).
        let sessions = paths.session_dir(&root.join("used"));
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("s.jsonl"), format!("{}\n", json!({"type": "session", "version": 5, "id": "01a1", "cwd": root.join("used").to_str().unwrap()}))).unwrap();
        b.paths = Some(paths);
        b.memo = Some(Memo { file: root.join("state/folder.json"), base: root.join("start") });

        // 폴더를 안 적으면 목록을 보이고, 없는 폴더와 지금 폴더로는 옮기지 않는다.
        b.on_command((), "r1", Command::Cd(None));
        b.on_command((), "r2", Command::Cd(Some("없는 폴더".into())));
        b.on_command((), "r3", Command::Cd(Some(".".into())));
        assert_eq!(sent(&b), ["reply:작업 폴더", "reply:작업 폴더", "reply:작업 폴더"]);
        assert_eq!(b.cwd, root.join("start"));
        assert!(!root.join("state/folder.json").exists(), "옮기지 않았으면 적지 않는다");

        // 상대 경로로 옮긴다: 붙어 있던 세션을 놓고, 옮긴 폴더를 적어 둔다.
        fake_bind(&mut b);
        let epoch = b.epoch;
        b.on_command((), "r4", Command::Cd(Some("../next/inner/".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b)[3..], ["defer:false", "finish:작업 폴더"]);
        assert_eq!(b.cwd, root.join("next/inner"));
        assert!(b.bound.is_none() && !b.session_up && b.epoch == epoch + 1, "떠난 폴더의 세션에서 떨어진다");
        assert_eq!(b.memo.as_ref().unwrap().load(), Some(root.join("next/inner")));
        b.on_text("m1", "안녕", Vec::new());
        assert!(sent(&b).last().unwrap().starts_with("text:"), "옮긴 폴더에 도는 세션이 없으면 세션 없음 안내");

        // 메뉴에서 고른 폴더(값은 경로의 지문)로 옮긴다. 모르는 지문은 거절한다.
        let before = sent(&b).len();
        b.on_button((), "r5", "cd", &[folder::key(&root.join("used"))]);
        pump(&mut b, &rx, 1);
        b.on_button((), "r6", &format!("cd:{}", folder::key(&root.join("start"))), &[]);
        b.on_button((), "r7", "cd", &[folder::key(&root.join("used"))]);
        assert_eq!(sent(&b)[before..], ["defer:true", "finish:작업 폴더", "update:작업 폴더", "update:작업 폴더"]);
        assert_eq!(b.cwd, root.join("used"), "세션이 없는 폴더의 지문과 지금 폴더는 옮기지 않는다");

        // 입력 중 제안: 경로를 적는 중이면 그 아래 폴더, 아니면 세션이 있는 폴더.
        let used = root.join("used").to_str().unwrap().to_string();
        assert_eq!(b.suggest("cd", "path", "../ne"), [(format!("{used}/../next"), format!("{used}/../next"))]);
        let known = b.suggest("cd", "path", "");
        assert!(known.len() == 1 && known[0].1 == used && known[0].0.starts_with(&format!("{used} — ")), "{known:?}");
        assert!(b.suggest("cd", "path", "없는글").is_empty());

        // 답 카드: 그 폴더의 지난 세션 유무, 떠난 세션의 허락 받기, 적어 두지 못한 경우.
        let card = b.enter_folder(root.join("start"), None);
        assert_eq!((card.tone, card.body.as_str()), (Tone::Good, format!("작업 폴더를 `{}`로 옮겼습니다.\n\n이 폴더에는 세션이 없습니다. `/new`로 시작하세요.", root.join("start").display()).as_str()));
        let card = b.enter_folder(root.join("used"), Some(Ok(())));
        assert!(card.tone == Tone::Good && card.body.contains("`/resume`으로 지난 세션을 이어서 하세요") && card.body.ends_with("이 세션에서도 쓰려면 `/approve on`으로 켭니다."), "{}", card.body);
        b.memo = Some(Memo { file: root.join("start/folder.json/x"), base: root.join("start") });
        std::fs::write(root.join("start/folder.json"), "파일").unwrap();
        let card = b.enter_folder(root.join("next"), Some(Ok(())));
        assert!(card.tone == Tone::Warn && card.body.contains("허락 받기를 껐습니다") && card.body.ends_with("브리지를 다시 띄우면 처음 폴더로 돌아갑니다."), "{}", card.body);
        let card = b.enter_folder(root.join("used"), Some(Err("닿지 않음".into())));
        assert!(card.tone == Tone::Warn && card.body.contains("끄지 못했습니다: 닿지 않음") && !card.body.contains("적어 두지"), "{}", card.body);

        // 허락 받기를 켜 둔 세션을 떠나면 끄려고 한다(여기서는 호스트가 없어 실패한다).
        fake_bind(&mut b);
        b.approvals = true;
        let before = sent(&b).len();
        b.on_command((), "r8", Command::Cd(Some(root.join("start").to_str().unwrap().into())));
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b)[before..], ["defer:false", "finish:작업 폴더"]);
        assert!(b.cwd == root.join("start") && !b.approvals);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn 옛_세션의_신호는_버린다() {
        let (mut b, _rx) = bridge();
        b.on_signal(Signal::Session(7, Item::Connected { connection_id: "c".into() }));
        assert!(!b.session_up, "묶음 번호가 다른 항목은 상태를 바꾸지 않는다");
        b.on_signal(Signal::Session(0, Item::Connected { connection_id: "c".into() }));
        assert!(b.session_up && b.catching_up);
        b.on_signal(Signal::Session(0, Item::CaughtUp));
        assert!(!b.catching_up);
    }

    #[test]
    fn 명령은_먼저_답해_두고_결과를_나중에_채운다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        b.on_command((), "r1", Command::Skills);
        // 호스트에 다녀오기 전에 이미 "처리 중"으로 답했다. 본 루프는 기다리지 않는다.
        assert_eq!(sent(&b), ["defer:false"]);
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b), ["defer:false", "finish:스킬"], "닿지 못한 호스트의 실패도 답으로 채운다");
    }

    #[test]
    fn 작업_중에는_줄을_막는_제어를_보내지_않는다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        b.busy = true;
        b.on_command((), "r1", Command::Model(Some("oci/x".into())));
        b.on_command((), "r2", Command::Skill { name: "ralplan".into(), args: None });
        b.on_command((), "r3", Command::Retry);
        b.on_command((), "r4", Command::Compact);
        b.on_command((), "r5", Command::Clear);
        b.on_button((), "r6", "model:oci/y", &[]);
        b.on_button((), "r7", "clear:s1", &[]);
        b.on_button((), "r8", "skill:ralplan", &[]);
        // 어느 것도 호스트에 가지 않았다(따로 돌린 작업이 없다). 모델은 기억해 두고 나머지는 거절한다.
        assert_eq!(sent(&b), ["reply:모델", "reply:스킬", "reply:다시 시도", "reply:요약", "reply:대화 비우기", "update:모델", "update:대화 비우기", "update:스킬"]);
        assert!(rx.try_recv().is_err());
        assert_eq!(b.wish_model.as_deref(), Some("oci/y"), "나중 것이 앞의 것을 덮는다");

        // 턴이 끝나면 미뤄 둔 모델 바꾸기를 하고 결과를 새 메시지로 알린다.
        b.on_signal(Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": "agent_end"}) }));
        assert!(b.wish_model.is_none() && !b.busy);
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b).last().map(String::as_str), Some("post:모델"));

        // 작업 중이 아니면 확인 카드를 보여 준다.
        b.on_command((), "r9", Command::Clear);
        assert_eq!(sent(&b).last().map(String::as_str), Some("reply:대화 비우기"));
    }

    #[test]
    fn 스트림을_받지_않으면_턴이_끝난_뒤_답을_물어본다() {
        let end = || Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": "agent_end", "payload": {"commandId": "c", "turnId": "t"}}) });
        let (mut b, rx) = bridge();
        b.feed = Feed::Ring;
        fake_bind(&mut b);

        // 터미널에서 시작한 턴: 호스트에 묻지 않는다.
        b.busy = true;
        b.on_signal(end());
        assert!(!b.busy && rx.try_recv().is_err() && sent(&b).is_empty());

        // 채팅으로 시작한 턴: 따로 물어보고, 닿지 못하면 그 사실을 알린다.
        (b.busy, b.mine) = (true, true);
        b.on_signal(end());
        assert!(!b.busy && !b.mine && sent(&b).is_empty(), "본 루프는 호스트를 기다리지 않는다");
        pump(&mut b, &rx, 1);
        assert!(sent(&b).concat().replace("text:", "").replace(['\n', ' '], "").starts_with("턴은끝났지만답을가져오지못했습니다"), "{:?}", sent(&b));

        // 재생 중인 지난 턴의 끝에는 묻지 않는다.
        b.catching_up = true;
        (b.busy, b.mine) = (true, true);
        b.on_signal(end());
        assert!(rx.try_recv().is_err());

        // 스트림을 받을 때는 끝난 메시지로 답하므로 묻지 않는다.
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        (b.busy, b.mine) = (true, true);
        b.on_signal(end());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn 긴_턴에는_진행_카드를_올리고_고치다가_끝나면_닫는다() {
        let ring = |kind: &str| Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": kind, "payload": {}}) });
        let (mut b, rx) = bridge();
        b.feed = Feed::Ring;
        b.progress_every = Some(Duration::from_millis(30));
        // 이 시험에서는 질문 목록 확인(따로 도는 작업)이 섞이지 않게 미뤄 둔다.
        b.ask_poll_at = Instant::now() + Duration::from_secs(3600);
        fake_bind(&mut b);

        // 터미널에서 시작한 턴에는 올리지 않는다.
        b.on_signal(ring("agent_start"));
        std::thread::sleep(Duration::from_millis(40));
        b.tick();
        b.on_signal(ring("agent_end"));
        assert!(rx.try_recv().is_err() && sent(&b).is_empty(), "{:?}", sent(&b));

        // 채팅으로 시작한 턴: 간격이 지나기 전에는 올리지 않는다.
        b.mine = true;
        // 원본은 턴의 첫 `turn_start`를 `agent_start`보다 먼저 낸다.
        b.on_signal(ring("turn_start"));
        b.on_signal(begin());
        b.tick();
        assert!(rx.try_recv().is_err(), "간격이 지나기 전");
        std::thread::sleep(Duration::from_millis(40));
        b.tick();
        // 조회가 도는 동안에는 겹쳐 묻지 않는다.
        b.tick();
        pump(&mut b, &rx, 1);
        assert!(rx.try_recv().is_err(), "조회는 한 번만 나갔다");
        // 호스트에 닿지 못해도(할 일·최근 글 없음) 걸린 시간과 모델 호출 수로 카드를 올린다.
        assert_eq!(sent(&b), ["post:작업 중 · 0초"]);
        assert_eq!(b.progress.as_ref().and_then(|p| p.message.as_deref()), Some("m1"));

        assert_eq!((b.progress.as_ref().map(|p| p.rounds), b.round_open), (Some(0), true), "첫 호출이 도는 중이다");

        // 다음 간격에는 새로 올리지 않고 그 카드를 고친다.
        b.on_signal(ring("turn_end"));
        b.on_signal(ring("turn_start"));
        std::thread::sleep(Duration::from_millis(40));
        b.tick();
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b), ["post:작업 중 · 0초", "revise:m1:작업 중 · 0초"]);
        assert_eq!((b.progress.as_ref().map(|p| p.rounds), b.round_open), (Some(1), true), "한 번 끝났고 두 번째가 도는 중이다");

        // 질문에 답을 기다리는 동안은 고치지 않는다.
        b.shown_ask = Some(ShownAsk { request: json!({}), message_id: Some("q".into()), settled: false, answering: false });
        std::thread::sleep(Duration::from_millis(40));
        b.tick();
        assert!(rx.try_recv().is_err());
        b.shown_ask = None;

        // 조회가 도는 사이 턴이 끝나면 그 결과는 버리고, 카드는 끝난 모양으로 한 번만 고친다.
        b.tick();
        b.on_signal(ring("agent_end"));
        assert!(b.progress.is_none());
        // 끝난 턴의 답 조회와 진행 조회, 두 작업이 돌아온다.
        pump(&mut b, &rx, 2);
        let cards: Vec<String> = sent(&b).into_iter().filter(|line| !line.starts_with("text:")).collect();
        assert_eq!(cards, ["post:작업 중 · 0초", "revise:m1:작업 중 · 0초", "revise:m1:작업 끝 · 0초"]);

        // 카드를 올리기 전에 끝난 짧은 턴은 아무 카드도 남기지 않는다.
        let (mut b, rx) = bridge();
        b.progress_every = Some(Duration::from_secs(60));
        b.ask_poll_at = Instant::now() + Duration::from_secs(3600);
        fake_bind(&mut b);
        b.mine = true;
        b.on_signal(begin());
        b.tick();
        b.on_signal(ring("agent_end"));
        assert!(rx.try_recv().is_err() && sent(&b).is_empty(), "{:?}", sent(&b));

        // 끄면(간격 없음) 상태도 두지 않는다.
        let (mut b, _rx) = bridge();
        fake_bind(&mut b);
        b.mine = true;
        b.on_signal(begin());
        assert!(b.progress.is_none());
    }

    #[test]
    fn 답에_적힌_파일과_도구_결과의_이미지를_턴이_끝나면_보낸다() {
        use base64::Engine as _;
        let ring = |kind: &str| Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": kind, "payload": {}}) });
        let answer = |text: &str| Signal::Session(0, Item::Stream { frame: json!({"kind": "message_end", "payload": {"event": {"message": {"role": "assistant", "content": [{"type": "text", "text": text}]}}}}) });
        let (mut b, rx) = bridge();
        let home = std::env::temp_dir().join(format!("gjc-bridge-engine-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("work")).unwrap();
        b.cwd = std::fs::canonicalize(home.join("work")).unwrap();
        std::fs::write(b.cwd.join("chart.png"), b"\x89PNG\r\n\x1a\n-chart").unwrap();
        let paths = gjc_session::Paths::with_agent_dir(home.join("agent"));
        let dir = paths.session_dir(&b.cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("2026-01-01T00-00-00-000Z_s1.jsonl");
        let before = format!("{}\n", json!({"type": "session", "id": "s1"}));
        std::fs::write(&file, &before).unwrap();
        b.paths = Some(paths);
        fake_bind(&mut b);

        // 터미널에서 시작한 턴: 표기가 있어도 아무것도 보내지 않는다.
        b.on_signal(ring("agent_start"));
        b.on_signal(answer("![](chart.png)"));
        b.on_signal(ring("agent_end"));
        assert!(rx.try_recv().is_err() && sent(&b).is_empty(), "{:?}", sent(&b));

        // 채팅으로 시작한 턴: 글의 표기를 바꿔 바로 보내고, 파일은 턴이 끝난 뒤 따로 읽어 보낸다.
        b.mine = true;
        b.on_signal(begin());
        assert_eq!(b.turn_from, Some(before.len() as u64));
        let image = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n-tool");
        let turn = [json!({"role": "toolResult", "content": [{"type": "image", "data": image, "mimeType": "image/png"}]}), json!({"role": "assistant", "content": []})];
        let appended: String = turn.iter().map(|m| format!("{}\n", json!({"type": "message", "message": m}))).collect();
        std::fs::write(&file, format!("{before}{appended}")).unwrap();
        b.on_signal(answer("끝 ![매출](chart.png)"));
        assert_eq!(said(&b), "끝[첨부:chart.png]");
        assert_eq!(b.planned.len(), 1);
        b.on_signal(ring("agent_end"));
        assert!(b.planned.is_empty() && b.turn_from.is_none());
        assert_eq!(sent(&b).iter().filter(|line| line.starts_with("files:")).count(), 0, "본 루프는 파일을 읽지 않는다");
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b).last().map(String::as_str), Some("files:chart.png(14바이트, 매출)+image-1.png(13바이트)"));

        // 못 보내는 파일은 글에서 알리고, 보낼 것이 없으면 따로 하는 일도 없다.
        b.paths = None;
        b.mine = true;
        b.on_signal(begin());
        b.on_signal(answer("![](../밖.png)"));
        assert!(said(&b).ends_with("[첨부실패:밖.png(파일없음)]"), "{}", said(&b));
        b.on_signal(ring("agent_end"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn 글은_답을_기다리는_동안에도_채팅_턴으로_표시한다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        b.on_text("1", "안녕", Vec::new());
        assert!(b.mine && b.sending == 1, "턴이 답보다 먼저 시작돼도 그 턴의 답을 보낸다");
        assert!(sent(&b).is_empty(), "본 루프는 호스트를 기다리지 않는다");
        pump(&mut b, &rx, 1);
        // 호스트에 닿지 못했다: 세션이 나중에 받을 수 있으니 표시는 그대로 두고 알린다.
        assert_eq!(b.sending, 0);
        assert!(b.mine);
        assert!(sent(&b).concat().replace("text:", "").replace(['\n', ' '], "").starts_with("세션이아직받지않았습니다"));
    }

    /// 요청을 기록하는 가짜 호스트에 붙인다. `refuse`와 같은 operation은 거절한다.
    fn bind_recording(b: &mut Bridge<Recorder>, name: &str, refuse: Option<&'static str>) -> Arc<Mutex<Vec<Value>>> {
        use crate::host::testing::{Serve, fake_host, reply};
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        let serve: Arc<Serve> = Arc::new(move |request, ws, _| {
            let mut record = record.lock().unwrap();
            let n = record.iter().filter(|r: &&Value| r["operation"] == "turn.image.begin").count();
            record.push(request.clone());
            let operation = request["operation"].as_str().unwrap_or_default();
            if refuse == Some(operation) {
                reply(ws, request, json!({"ok": false, "error": {"code": "operation_prohibited", "message": "Image uploads are unavailable."}}));
                return true;
            }
            if operation == "mode.goal.operate" {
                let answer = match fake_goal(&record) {
                    Ok(result) => json!({"ok": true, "result": result}),
                    Err(message) => json!({"ok": false, "error": {"code": "invalid_input", "message": message}}),
                };
                reply(ws, request, answer);
                return true;
            }
            let result = match operation {
                "turn.image.begin" => json!({"id": format!("img-{n}")}),
                "turn.prompt" | "turn.steer" => json!({"accepted": true, "turnId": "t1"}),
                // 질문에 "말없이"가 있으면 글 없는 답(모델이 도구만 부르려 한 경우)을 흉내 낸다.
                "btw.ask" => match request["input"]["question"].as_str().unwrap_or_default() {
                    q if q.contains("말없이") => json!({"reply": ""}),
                    q => json!({"reply": format!("  답: {q}\n")}),
                },
                // 실측 `appclone/bench/host-plan-original.txt`.
                "mode.plan.set" if request["input"]["on"] == true => json!({"enabled": true, "planFilePath": "local://PLAN.md", "workflow": "parallel", "reentry": false}),
                "mode.plan.set" => Value::Null,
                _ => json!({}),
            };
            reply(ws, request, json!({"ok": true, "result": result}));
            true
        });
        let (host, _) = fake_host(name, serve);
        b.bound = Some(Bound { host, stop: Arc::new(AtomicBool::new(false)) });
        b.session_up = true;
        seen
    }

    /// 원본 호스트의 목표 조작을 흉내 낸다(실측 `appclone/bench/host-goal-plan-original.txt`).
    /// 지금까지 받은 요청을 차례로 되짚어 목표의 상태를 만들고, 마지막 요청의 답을 돌려준다.
    fn fake_goal(history: &[Value]) -> Result<Value, &'static str> {
        let mut goal: Option<(String, &'static str)> = None;
        let mut last = Ok(Value::Null);
        let shown = |objective: &str, status: &str| json!({"objective": objective, "status": status, "tokensUsed": 0, "timeUsedSeconds": 0});
        for request in history.iter().filter(|r| r["operation"] == "mode.goal.operate") {
            let input = &request["input"];
            let status = goal.as_ref().map(|g| g.1);
            let next = match (input["op"].as_str().unwrap_or_default(), status) {
                ("get", _) => Ok(goal.clone()),
                ("create", Some(_)) => Err("cannot create a new goal because this session already has a goal"),
                ("create", None) => Ok(Some((input["objective"].as_str().unwrap_or_default().to_string(), "active"))),
                ("pause", Some("active")) => Ok(goal.clone().map(|(objective, _)| (objective, "paused"))),
                ("pause", Some(_)) => Err("cannot pause a goal that is not active (current status: paused)"),
                ("resume", Some("paused")) => Ok(goal.clone().map(|(objective, _)| (objective, "active"))),
                ("resume", _) => Err("No paused goal."),
                ("drop", _) => {
                    // 버리기는 상태가 아니라 버린 목표 그 자체를 돌려준다.
                    last = Ok(goal.take().map_or(Value::Null, |(objective, _)| shown(&objective, "dropped")));
                    continue;
                }
                _ => Ok(goal.clone()),
            };
            last = match next {
                Ok(now) => {
                    goal = now;
                    Ok(goal.as_ref().map_or(Value::Null, |(objective, status)| json!({"enabled": *status == "active", "mode": "active", "goal": shown(objective, status)})))
                }
                Err(message) => Err(message),
            };
        }
        last
    }

    fn goal_ops(seen: &Mutex<Vec<Value>>) -> Vec<String> {
        seen.lock().unwrap().iter().map(|r| if r["operation"] == "mode.goal.operate" { format!("goal:{}", r["input"]["op"].as_str().unwrap_or_default()) } else { r["operation"].as_str().unwrap_or_default().to_string() }).collect()
    }

    #[test]
    fn 목표를_정하면_만들고_그_글로_턴을_시작한다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-goal-set", None);
        b.on_command((), "c1", Command::Goal(Goal::Set("README를 한국어로 옮기기".into())));
        assert!(b.mine && b.sending == 1, "턴을 시작하는 중이다");
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen), ["goal:get", "goal:create", "turn.prompt"]);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(seen[1]["input"], json!({"op": "create", "objective": "README를 한국어로 옮기기"}));
            assert_eq!(seen[2]["input"]["text"], "README를 한국어로 옮기기", "원본 TUI처럼 목표를 프롬프트로 넣는다");
            assert!(seen[2]["input"]["clientRef"].as_str().unwrap().ends_with("-g-c1"));
        }
        assert_eq!(sent(&b), ["defer:false", "finish:목표를 정했습니다"]);
        assert!(b.mine && b.sending == 0, "그 턴의 답은 채팅 창으로 간다");

        // 목표가 있으면 새로 정하지 않고, 턴도 시작하지 않는다.
        b.mine = false;
        b.on_command((), "c2", Command::Goal(Goal::Set("다른 목표".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen)[3..], ["goal:get"]);
        assert_eq!(sent(&b)[2..], ["defer:false", "finish:목표"]);
        assert!(!b.mine, "시작하지 못했으면 표시를 되돌린다");
    }

    #[test]
    fn 멈춘_목표를_이으면_글_한_줄로_턴을_시작한다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-goal-resume", None);
        b.on_command((), "c1", Command::Goal(Goal::Resume));
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen), ["goal:resume"], "이을 목표가 없으면 턴을 시작하지 않는다");
        assert_eq!(sent(&b), ["defer:false", "finish:목표"]);
        assert!(!b.mine);

        b.on_command((), "c2", Command::Goal(Goal::Set("목표".into())));
        pump(&mut b, &rx, 1);
        b.on_command((), "c3", Command::Goal(Goal::Pause));
        pump(&mut b, &rx, 1);
        b.on_command((), "c4", Command::Goal(Goal::Resume));
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen)[1..], ["goal:get", "goal:create", "turn.prompt", "goal:pause", "goal:resume", "turn.prompt"]);
        assert_eq!(seen.lock().unwrap().last().unwrap()["input"]["text"], GOAL_RESUME_TEXT);
        assert_eq!(sent(&b)[2..], ["defer:false", "finish:목표를 정했습니다", "defer:false", "finish:목표를 멈췄습니다", "defer:false", "finish:목표를 이어서 합니다"]);
    }

    #[test]
    fn 턴을_시작하지_못하면_정한_목표를_되돌린다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-goal-undo", Some("turn.prompt"));
        b.on_command((), "c1", Command::Goal(Goal::Set("목표".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen), ["goal:get", "goal:create", "turn.prompt", "goal:drop"], "새로 정한 목표는 버린다");
        assert_eq!(sent(&b), ["defer:false", "finish:목표"]);
        assert!(!b.mine && b.sending == 0);
        b.on_command((), "c2", Command::Goal(Goal::Show));
        pump(&mut b, &rx, 1);
        assert_eq!(fake_goal(&seen.lock().unwrap()), Ok(Value::Null), "목표가 남지 않았다");
    }

    #[test]
    fn 턴_도중에는_목표를_정하지_않지만_보고_멈출_수는_있다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-goal-busy", None);
        b.busy = true;
        b.on_command((), "c1", Command::Goal(Goal::Set("목표".into())));
        b.on_command((), "c2", Command::Goal(Goal::Resume));
        b.on_command((), "c3", Command::Goal(Goal::Set(String::new())));
        assert!(goal_ops(&seen).is_empty(), "세션에 아무것도 보내지 않았다");
        assert_eq!(sent(&b), ["reply:목표", "reply:목표", "reply:목표"]);
        b.on_command((), "c4", Command::Goal(Goal::Show));
        pump(&mut b, &rx, 1);
        b.on_command((), "c5", Command::Goal(Goal::Pause));
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen), ["goal:get", "goal:pause"]);
        assert_eq!(sent(&b)[3..], ["defer:false", "finish:목표", "defer:false", "finish:목표"], "목표가 없어서 둘 다 없다고 답한다");
        assert!(b.busy && !b.mine, "목표 명령은 턴의 상태를 바꾸지 않는다");
    }

    #[test]
    fn 이어_붙은_턴은_끊지_못하니_목표를_멈춘다() {
        use crate::host::testing::{Serve, fake_host, reply};
        let (mut b, rx) = bridge();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        // 원본 호스트처럼: 이 연결이 시작한 턴이 아니면 멈춤을 받아들이지 않는다.
        let serve: Arc<Serve> = Arc::new(move |request, ws, _| {
            let mut record = record.lock().unwrap();
            record.push(request.clone());
            let result = match request["operation"].as_str().unwrap_or_default() {
                "turn.abort" => json!({"aborted": false, "turn": "no_active_turn"}),
                "mode.goal.operate" => fake_goal(&record).unwrap_or(Value::Null),
                _ => json!({"accepted": true}),
            };
            reply(ws, request, json!({"ok": true, "result": result}));
            true
        });
        let (host, _) = fake_host("engine-goal-stop", serve);
        b.bound = Some(Bound { host, stop: Arc::new(AtomicBool::new(false)) });
        b.session_up = true;
        b.on_command((), "c1", Command::Goal(Goal::Set("목표".into())));
        pump(&mut b, &rx, 1);
        chained(&mut b, 2, 1);
        assert!(b.chain.continued && b.mine && b.goal_watch);
        b.on_command((), "c2", Command::Stop);
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen)[3..], ["turn.abort", "goal:pause"]);
        assert_eq!(sent(&b).last().map(String::as_str), Some("finish:멈춤"));
        assert!(!b.goal_watch, "여기서 멈춘 목표는 또 알리지 않는다");

        // 터미널에서 시작한 턴에 이어 붙은 턴이면 남의 목표를 건드리지 않는다.
        b.on_signal(ring("agent_end"));
        chained(&mut b, 2, 1);
        assert!(b.chain.continued && !b.mine);
        b.on_command((), "c3", Command::Stop);
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen)[5..], ["turn.abort"]);
    }

    #[test]
    fn 계획_모드에서_승인을_구하면_계획과_카드를_올리고_버튼으로_승인한다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-plan", None);
        let ops = |seen: &Mutex<Vec<Value>>| seen.lock().unwrap().iter().map(|r| r["operation"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>();
        let found = Arc::new(Mutex::new(plan::Found::Idle(plan::State::default())));
        let shared = found.clone();
        b.plan_reader = Arc::new(move |_| Ok(shared.lock().unwrap().clone()));
        // 터미널의 검토 창을 닫으려 한 기록(창이 뜨기를 기다린 시간).
        let closes = Arc::new(Mutex::new(Vec::new()));
        let record = closes.clone();
        b.close_review = Arc::new(move |_, appear| {
            record.lock().unwrap().push(appear);
            Ok(true)
        });
        let review = |content: &str| plan::Review { waiting: plan::Waiting { file: "local://PLAN.md".into(), title: "probe-plan".into() }, content: content.into() };
        // 원본은 승인을 구한 턴을 끊는다(실측: `stopped`·`cancelled`·`client_cancel`).
        let cut = || Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": "agent_end", "payload": {"outcome": {"kind": "stopped", "reason": "cancelled", "provenance": "client_cancel"}}}) });
        let last = |b: &Bridge<Recorder>| sent(b).last().cloned().unwrap_or_default();

        b.on_command((), "c1", Command::Plan(Switch::Show));
        pump(&mut b, &rx, 1);
        assert_eq!(last(&b), "finish:계획 모드: 꺼짐");
        b.on_command((), "c2", Command::Plan(Switch::Unknown));
        assert_eq!(last(&b), "reply:계획 모드");
        b.on_command((), "c3", Command::Plan(Switch::On));
        pump(&mut b, &rx, 1);
        assert_eq!((last(&b).as_str(), ops(&seen).as_slice()), ("finish:계획 모드를 켰습니다", ["mode.plan.set".to_string()].as_slice()));
        assert_eq!(seen.lock().unwrap()[0]["input"], json!({"on": true}));

        // 채팅으로 시킨 턴이 끊겨 끝났고 세션이 승인을 기다린다: 계획 글과 승인 카드를 올린다.
        b.mine = true;
        b.on_signal(begin());
        *found.lock().unwrap() = plan::Found::Waiting(review("# 계획\n\n1. 첫 단계"));
        b.on_signal(cut());
        pump(&mut b, &rx, 1);
        // 계획 글은 보통 글로(길면 나눠) 보내고, 그 뒤에 카드를 올린다.
        let said: String = sent(&b).iter().filter_map(|line| line.strip_prefix("text:")).flat_map(|part| part.chars().filter(|c| !c.is_whitespace())).collect();
        assert!(said.ends_with("#계획1.첫단계"), "{said}");
        assert_eq!(last(&b), "post:계획 검토 · probe-plan");
        assert_eq!(*closes.lock().unwrap(), [REVIEW_APPEARS], "검토는 채팅 창에서 하므로 터미널의 검토 창은 닫는다");
        assert!(b.plan_shown.is_some());

        // 고칠 점을 보내 새 턴이 시작되면 올려 둔 카드는 닫는다. 끊긴 턴이 아니면(보통으로 끝난 턴) 세션 파일을 보지 않는다.
        b.mine = true;
        b.on_signal(begin());
        assert!(last(&b).starts_with("revise:") && b.plan_shown.is_none(), "{}", last(&b));
        *found.lock().unwrap() = plan::Found::Idle(plan::State { on: true, waiting: None });
        b.on_signal(ring("agent_end"));
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "보통으로 끝난 턴에서는 확인하지 않는다");

        // 고친 계획이 올라온 뒤 옛 카드의 버튼을 누르면 승인하지 않는다.
        let old = plan::review_card(&review("# 계획\n\n1. 첫 단계"), None).buttons[0].id.clone();
        let fresh = review("# 계획\n\n1. 고친 단계");
        *found.lock().unwrap() = plan::Found::Waiting(fresh.clone());
        b.mine = true;
        b.on_signal(begin());
        b.on_signal(cut());
        pump(&mut b, &rx, 1);
        let asked = ops(&seen).len();
        b.on_button((), "b1", &old, &[]);
        pump(&mut b, &rx, 1);
        assert_eq!((last(&b).as_str(), ops(&seen).len()), ("finish:계획 검토", asked), "바뀐 계획은 옛 버튼으로 승인하지 않는다");
        assert_eq!(closes.lock().unwrap().len(), 2, "승인하지 않았으면 창도 건드리지 않는다");

        // 승인: 계획 모드를 끄고 원본의 승인 글을 넣어 턴을 시작한다. 그 턴의 답은 채팅 창에 보낸다.
        b.plan_shown = Some(("계획 검토 · probe-plan".into(), Some("m9".into())));
        b.on_button((), "b2", &plan::review_card(&fresh, None).buttons[0].id, &[]);
        pump(&mut b, &rx, 1);
        assert_eq!(ops(&seen)[asked..], ["mode.plan.set", "turn.prompt"]);
        let requests = seen.lock().unwrap()[asked..].to_vec();
        assert_eq!(requests[0]["input"], json!({"on": false}));
        let text = requests[1]["input"]["text"].as_str().unwrap_or_default().to_string();
        assert!(text.starts_with("<critical>\nPlan approved. You MUST execute it now.") && text.contains("1. 고친 단계"), "{text}");
        assert_eq!(last(&b), "finish:계획 검토 · probe-plan");
        assert!(b.mine && b.plan_shown.is_none());
        assert_eq!(closes.lock().unwrap()[2..], [Duration::ZERO], "턴을 시작하기 전에 닫는다");

        // 이미 닫힌 검토의 버튼, 모르는 버튼.
        *found.lock().unwrap() = plan::Found::Idle(plan::State::default());
        b.on_button((), "b3", &plan::review_card(&fresh, None).buttons[0].id, &[]);
        pump(&mut b, &rx, 1);
        assert_eq!(last(&b), "finish:계획 검토");
        b.on_button((), "b4", "plan:모름", &[]);
        assert_eq!(last(&b), "update:계획 검토");

        // 카드의 "계획 모드 끄기"와 `/plan off`.
        let asked = ops(&seen).len();
        b.on_button((), "b5", "plan:off", &[]);
        pump(&mut b, &rx, 1);
        assert_eq!((last(&b).as_str(), &seen.lock().unwrap()[asked]["input"]), ("finish:계획 모드를 껐습니다", &json!({"on": false})));
        assert_eq!(closes.lock().unwrap()[3..], [Duration::ZERO], "끌 때도 닫는다");

        // 승인을 기다리는데 계획을 읽지 못하면 알린다(조용히 넘기지 않는다).
        *found.lock().unwrap() = plan::Found::Unreadable("계획 파일을 읽지 못했습니다".into());
        b.mine = true;
        b.on_signal(begin());
        b.on_signal(cut());
        pump(&mut b, &rx, 1);
        assert_eq!(last(&b), "post:계획 검토");
        // 작업 중에는 켜고 끄지 않는다.
        b.mine = true;
        b.on_signal(begin());
        b.on_command((), "c9", Command::Plan(Switch::Off));
        assert_eq!(last(&b), "reply:계획 모드");
    }

    #[test]
    fn 내보낸_파일은_올릴_수_있을_때만_읽고_새로_생긴_것만_지운다() {
        let dir = std::env::temp_dir().join(format!("gjc-bridge-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = "gjc-session-2026_s1.html";
        let path = dir.join(name);
        let put = || std::fs::write(&path, "<html>대화</html>").unwrap();

        put();
        let file = take_export(&dir, name, true, 1000).unwrap();
        assert_eq!((file.name.as_str(), file.mime, file.bytes.as_slice()), (name, Some("text/html; charset=utf-8"), "<html>대화</html>".as_bytes()));
        assert!(!path.exists(), "내보내기 전에 없던 파일은 올린 뒤 지운다");

        put();
        assert!(take_export(&dir, name, false, 1000).is_ok() && path.exists(), "전부터 있던 파일은 그대로 둔다");

        let big = take_export(&dir, name, true, 5).unwrap_err();
        assert!(big.contains("너무 커서") && big.contains(name) && path.exists(), "올리지 못한 파일은 지우지 않고 어디 있는지 알린다: {big}");

        std::fs::remove_file(&path).unwrap();
        assert!(take_export(&dir, name, true, 1000).unwrap_err().contains("찾지 못했습니다"));
        std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
        assert!(take_export(&dir, name, true, 1000).unwrap_err().contains("보통 파일이 아닙니다") && path.is_symlink(), "링크는 따라가지도 지우지도 않는다");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn 다른_세션으로_옮기면_떠나는_세션의_허락_받기를_끈다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-leave", None);
        let ops = |seen: &Mutex<Vec<Value>>| seen.lock().unwrap().iter().map(|r| r["operation"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>();
        assert!(b.asking_host().is_none(), "켜 두지 않았으면 끌 것이 없다");
        b.on_command((), "c1", Command::Approve(Switch::On));
        pump(&mut b, &rx, 1);
        let left = b.asking_host();
        assert_eq!(left.as_ref().map(|h| h.session_id.as_str()), Some("s1"));

        // 띄우지 못했으면 옮기지 않으므로 끄지 않는다.
        assert!(moved(left.clone(), Err("띄우지 못함".into())).is_err());
        // 같은 세션에 다시 붙는 것은 옮기는 것이 아니다.
        assert!(moved(left.clone(), Ok("s1".into())).is_ok_and(|m| m.left.is_none()));
        assert_eq!(ops(&seen), ["permission.channel.set"]);

        let outcome = moved(left, Ok("s2".into()));
        assert!(outcome.as_ref().is_ok_and(|m| m.session_id == "s2" && m.left == Some(Ok(()))));
        assert_eq!(ops(&seen)[1..], ["permission.channel.set", "permission_mode.set"]);
        let last = seen.lock().unwrap()[1..].iter().map(|r| r["input"].clone()).collect::<Vec<_>>();
        assert_eq!(last, [json!({"enabled": false}), json!({"mode": "allow"})]);

        let card = b.attach(outcome, "새 세션");
        assert!(card.body.contains("세션 `s2`에 연결했습니다") && card.body.contains("떠난 세션의 허락 받기를 껐습니다"), "{}", card.body);
        assert!(!b.approvals && b.asking_host().is_none(), "새 세션에서는 꺼진 채로 시작한다");

        // 끄지 못하면 연결은 하되 알린다.
        let gone = Host::new(&b.cwd, "없는-세션");
        let outcome = moved(Some(gone), Ok("s3".into()));
        let card = b.attach(outcome, "이어하기");
        assert!(card.body.contains("세션 `s3`에 연결했습니다") && card.body.contains("떠난 세션의 허락 받기를 끄지 못했습니다"), "{}", card.body);
    }

    #[test]
    fn 허락_받기를_켜면_요청을_카드로_올리고_버튼으로_답한다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-permit", None);
        let ops = |seen: &Mutex<Vec<Value>>| seen.lock().unwrap().iter().map(|r| r["operation"].as_str().unwrap_or_default().to_string()).collect::<Vec<_>>();
        b.on_command((), "c1", Command::Approve(Switch::On));
        pump(&mut b, &rx, 1);
        assert!(b.approvals && ops(&seen) == ["permission.channel.set"] && seen.lock().unwrap()[0]["input"] == json!({"enabled": true}));
        assert_eq!(sent(&b).last().map(String::as_str), Some("finish:허락 받기를 켰습니다"));

        let request = |id: &str| {
            json!({"id": id, "sessionId": "s1", "toolCall": {"toolName": "bash", "title": "rm -rf build"},
                   "options": [{"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"}, {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}]})
        };
        // 터미널에서 시작한 턴의 요청도 올린다(허락할 사람이 이 창에만 있다).
        assert!(!b.relay());
        b.show_permits(&json!({"sessionId": "s1", "enabled": true, "requests": [request("r1"), request("r2")]}));
        assert_eq!(sent(&b).iter().filter(|line| line.as_str() == "post:허락을 구합니다 · bash").count(), 2);
        b.show_permits(&json!({"sessionId": "s1", "enabled": true, "requests": [request("r1"), request("r2")]}));
        assert_eq!(sent(&b).iter().filter(|line| line.as_str() == "post:허락을 구합니다 · bash").count(), 2, "같은 요청을 또 올리지 않는다");

        b.on_button((), "b1", "permit:r1:1", &[]);
        pump(&mut b, &rx, 1);
        let last = seen.lock().unwrap().last().cloned().unwrap_or_default();
        assert_eq!((last["operation"].as_str(), &last["input"]), (Some("permission.respond"), &json!({"sessionId": "s1", "id": "r1", "optionId": "reject_once"})));
        assert_eq!(b.shown_permits.len(), 1, "답한 요청은 목록에서 빠진다");
        b.on_button((), "b2", "permit:r1:0", &[]);
        assert_eq!(sent(&b).last().map(String::as_str), Some("update:허락 요청"), "이미 답한 요청의 버튼");
        b.on_button((), "b3", "permit:r2:7", &[]);
        assert_eq!(sent(&b).last().map(String::as_str), Some("update:허락 요청"), "없는 선택지");

        // 답하지 않고 사라진 요청(만료, 다른 곳에서 답함)은 닫는다.
        let before = sent(&b).len();
        b.show_permits(&json!({"sessionId": "s1", "enabled": true, "requests": []}));
        assert!(b.shown_permits.is_empty() && sent(&b)[before..].iter().any(|line| line.starts_with("revise:")), "{:?}", &sent(&b)[before..]);

        // 끌 때는 권한 모드도 되돌린다(채널만 끄면 그 뒤의 명령이 모두 거절된다).
        b.on_command((), "c2", Command::Approve(Switch::Off));
        pump(&mut b, &rx, 1);
        assert!(!b.approvals);
        assert_eq!(ops(&seen)[2..], ["permission.channel.set", "permission_mode.set"]);
        assert_eq!(seen.lock().unwrap().last().map(|r| r["input"].clone()), Some(json!({"mode": "allow"})));
        b.on_command((), "c3", Command::Approve(Switch::Unknown));
        assert_eq!(sent(&b).last().map(String::as_str), Some("reply:허락 받기"));
    }

    #[test]
    fn 목표_버리기는_확인을_받는다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-goal-drop", None);
        let session = b.bound.as_ref().unwrap().host.session_id.clone();
        b.on_command((), "c1", Command::Goal(Goal::Set("목표".into())));
        pump(&mut b, &rx, 1);
        b.on_command((), "c2", Command::Goal(Goal::Drop));
        assert_eq!(goal_ops(&seen), ["goal:get", "goal:create", "turn.prompt"], "확인 전에는 버리지 않는다");
        assert_eq!(sent(&b).last().map(String::as_str), Some("reply:목표 버리기"));
        b.on_button((), "c3", "goaldrop:다른-세션", &[]);
        assert_eq!(sent(&b).last().map(String::as_str), Some("update:취소했습니다"), "다른 세션에 단 버튼은 듣지 않는다");
        b.on_button((), "c4", &format!("goaldrop:{session}"), &[]);
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen).last().map(String::as_str), Some("goal:drop"));
        assert_eq!(sent(&b)[sent(&b).len() - 2..], ["defer:true", "finish:목표를 버렸습니다"]);
        assert_eq!(b.suggest("goal", "goal", "dr"), [("drop — 목표 버리기".to_string(), "drop".to_string())]);
    }

    fn ring(kind: &str) -> Signal<Recorder> {
        Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": kind, "payload": {}}) })
    }

    /// 명령으로 넣은 턴의 시작. 호스트가 그 명령의 식별자를 붙인다.
    fn begin() -> Signal<Recorder> {
        Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": "agent_start", "payload": {"commandId": "c1"}}) })
    }

    /// 호스트가 "돌지 않는다"고 두 번 답했다: 이어 붙은 턴을 끝난 것으로 본다.
    fn host_says_ended(b: &mut Bridge<Recorder>) {
        let serial = b.chain.serial;
        b.settle_check(serial, Ok(Some(false)));
        assert!(b.busy && b.chain.check_at.is_some_and(|at| at <= Instant::now() + CHECK_AGAIN), "한 번 답으로는 끝내지 않고 곧 다시 묻는다");
        b.settle_check(serial, Ok(Some(false)));
    }

    /// 호스트가 턴을 이어 붙일 때의 이벤트 순서(실측 `appclone/bench/host-goal-ring-original.txt`)로 턴 `runs`개를 흘린다.
    /// 첫 턴 뒤의 턴은 모델을 `rounds`번 부른다. 마지막 턴의 `agent_end`는 보내지 않는다.
    fn chained(b: &mut Bridge<Recorder>, runs: usize, rounds: usize) {
        // 앞 턴이 끝난 지 한참 뒤에 시작한 턴이다.
        b.tail = None;
        for kind in ["turn_start", "agent_start", "turn_end"] {
            b.on_signal(ring(kind));
        }
        for _ in 1..runs {
            for kind in ["agent_start", "turn_start", "agent_end", "turn_end"] {
                b.on_signal(ring(kind));
            }
            for _ in 1..rounds {
                b.on_signal(ring("turn_start"));
                b.on_signal(ring("turn_end"));
            }
        }
    }

    #[test]
    fn 이어_붙은_턴은_앞_턴을_잇는다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        b.mine = true;
        chained(&mut b, 2, 2);
        // 첫 턴이 끝났다는 이벤트가 왔지만 이어 붙은 턴이 돌고 있다.
        assert!(b.busy && b.mine && b.chain.continued && !b.chain.overlap, "작업 중이고, 그 턴의 답도 채팅 창으로 간다");
        assert_eq!(b.chain.rounds, 2);
        b.wish_model = Some("oci/x".into());
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && !b.mine && !b.chain.continued);
        pump(&mut b, &rx, 1);
        assert_eq!(sent(&b), ["post:모델"], "미뤄 둔 모델 바꾸기는 이어짐이 다 끝난 뒤에 한다");

        // 터미널에서 시작한 턴에 이어 붙은 턴은 터미널 것이다.
        chained(&mut b, 3, 1);
        assert!(b.busy && !b.mine);
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && rx.try_recv().is_err(), "도구 없이 이어졌어도 남의 목표는 건드리지 않는다");
    }

    #[test]
    fn 앞_턴에_합쳐진_턴은_끝_하나로_끝난다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        b.mine = true;
        b.progress_every = Some(Duration::from_secs(3600));
        // 알림 글로 이어 붙은 턴: 그 턴의 모델 호출이 끝난 뒤에 끝이 하나만 온다(실측 순서).
        for kind in ["turn_start", "agent_start", "turn_end", "turn_start", "turn_end", "agent_start", "turn_start", "turn_end"] {
            b.on_signal(ring(kind));
        }
        assert!(b.busy && !b.chain.overlap && !b.chain.continued);
        assert_eq!((b.chain.rounds, b.progress.as_ref().map(|p| p.rounds)), (3, Some(3)), "같은 턴의 모델 호출로 센다");
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && !b.mine && rx.try_recv().is_err(), "끝이 하나뿐이어도 작업 중으로 남지 않는다");

        // 식별자가 있는 시작은 새로 받아들인 턴이다. 앞 턴의 끝을 놓쳤더라도 겹친 것으로 보지 않는다.
        b.busy = true;
        b.on_signal(Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": "agent_start", "payload": {"commandId": "c", "turnId": "t"}}) }));
        assert!(b.busy && !b.chain.overlap);
        b.on_signal(ring("agent_end"));
        assert!(!b.busy);
    }

    #[test]
    fn 시작_이벤트_없이_도는_턴은_앞_턴을_잇고_호스트에_물어_끝낸다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        // 채팅 턴이 끝난 뒤(뒤로 넘긴 명령이 끝나) 호스트가 알림 글로 모델을 부른다: turn_start·turn_end만 온다.
        b.mine = true;
        for kind in ["turn_start", "agent_start", "turn_end", "agent_end"] {
            b.on_signal(ring(kind));
        }
        assert!(!b.busy && !b.mine && b.last_mine && b.bare.is_none());
        b.on_signal(ring("turn_start"));
        assert!(!b.busy && b.mine, "아직 턴으로 보지 않지만, 그사이의 답을 놓치지 않게 채팅 턴을 잇는 것으로 해 둔다");
        b.tick();
        assert!(!b.busy, "agent_start를 기다리는 동안은 그대로");
        if let Some(bare) = b.bare.as_mut() {
            bare.at = Instant::now();
        }
        b.tick();
        assert!(b.busy && b.mine && b.chain.bare && b.chain.continued, "agent_start가 오지 않으면 도는 턴으로 본다");
        let serial = b.chain.serial;
        b.on_signal(ring("turn_end"));
        b.settle_check(serial, Ok(Some(true)));
        assert!(b.busy, "호스트가 아직 돈다고 하면 그대로");
        host_says_ended(&mut b);
        assert!(!b.busy && !b.mine && b.last_mine && rx.try_recv().is_err(), "호스트가 끝났다고 하면 끝난 것으로 한다");

        // 모델이 금방 답해 턴으로 보기 전에 호출이 끝나도 같다. 다만 늦은 agent_start를 조금 더 기다린다.
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("turn_end"));
        assert!(!b.busy && b.mine && b.bare.as_ref().is_some_and(|bare| bare.rounds == 1 && bare.at <= Instant::now() + BARE_SETTLE));
        if let Some(bare) = b.bare.as_mut() {
            bare.at = Instant::now();
        }
        b.tick();
        assert!(b.busy && b.mine && b.chain.bare && b.chain.rounds == 1);
        host_says_ended(&mut b);
        assert!(!b.busy);
        // 끝난 지 한참 뒤.
        b.tail = None;

        // 보통 턴은 turn_start 바로 뒤에 agent_start가 온다. 터미널에서 시작한 턴을 채팅 것으로 삼지 않는다.
        b.on_signal(ring("turn_start"));
        assert!(b.mine);
        b.on_signal(ring("agent_start"));
        assert!(b.busy && !b.mine && !b.chain.bare && b.bare.is_none());
        b.on_signal(ring("turn_end"));
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && !b.last_mine);
        // 터미널 턴 뒤에 호스트가 스스로 돌린 턴은 채팅 것이 아니다.
        b.on_signal(ring("turn_start"));
        if let Some(bare) = b.bare.as_mut() {
            bare.at = Instant::now();
        }
        b.tick();
        assert!(b.busy && !b.mine && b.chain.bare);
    }

    #[test]
    fn 모델이_금방_답하면_agent_start가_turn_end보다_늦게_온다() {
        let (mut b, _rx) = bridge();
        fake_bind(&mut b);
        let start = || Signal::Session(0, Item::Ring { cursor: gjc_sdk::follow::Cursor { generation: 1, seq: 1 }, frame: json!({"kind": "agent_start", "payload": {"commandId": "c1"}}) });
        b.mine = true;
        for kind in ["turn_start", "agent_start", "turn_end", "agent_end"] {
            b.on_signal(ring(kind));
        }
        assert!(b.last_mine);
        // 다른 클라이언트가 넣은 턴: 시작보다 첫 모델 호출의 끝이 먼저 온다. 채팅 턴을 잇는 것으로 삼지 않는다.
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("turn_end"));
        b.on_signal(start());
        assert!(b.busy && !b.mine && !b.chain.bare && b.chain.rounds == 1, "끝난 호출은 이 턴의 것으로 센다");
        b.on_signal(ring("agent_end"));
        assert!(!b.busy);
        b.last_mine = true;
        // 시작이 더 늦어 이미 스스로 돌린 턴으로 본 뒤에 와도 되돌린다.
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("turn_end"));
        if let Some(bare) = b.bare.as_mut() {
            bare.at = Instant::now();
        }
        b.tick();
        assert!(b.busy && b.mine && b.chain.bare);
        b.on_signal(start());
        assert!(b.busy && !b.mine && !b.chain.bare && !b.chain.continued && b.chain.rounds == 1);
    }

    #[test]
    fn 끝_이벤트_없이_끝난_이어_붙은_턴은_호스트에_물어_끝낸다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        // 알림 글로 이어 붙은 턴인데 앞 턴의 끝이 먼저 왔다. 뒤에 끝 이벤트는 더 오지 않는다.
        for kind in ["turn_start", "agent_start", "turn_end", "agent_start", "agent_end", "turn_start", "turn_end"] {
            b.on_signal(ring(kind));
        }
        assert!(b.busy && b.chain.continued && b.chain.check_at.is_some(), "도는 것으로 보고, 곧 호스트에 묻는다");
        let serial = b.chain.serial;
        b.settle_check(serial, Ok(Some(true)));
        assert!(b.busy && !b.chain.checking, "아직 돌고 있으면 그대로 두고 나중에 다시 묻는다");
        b.settle_check(serial, Err("닿지 못함".into()));
        assert!(b.busy);
        host_says_ended(&mut b);
        assert!(!b.busy && !b.chain.continued && rx.try_recv().is_err(), "호스트가 끝났다고 하면 끝난 것으로 한다");

        // 늦게 온 결과는 다른 턴에 반영하지 않는다.
        chained(&mut b, 2, 1);
        assert!(b.busy && b.chain.continued && b.chain.serial != serial);
        b.settle_check(serial, Ok(Some(false)));
        assert!(b.busy);
        b.on_signal(ring("agent_end"));
        b.settle_check(b.chain.serial, Ok(Some(false)));
        assert!(!b.busy);
    }

    #[test]
    fn 먼저_끝낸_턴에_이어_붙은_턴은_그_턴을_잇고_앞_턴의_끝에_끝나지_않는다() {
        let (mut b, rx) = bridge();
        fake_bind(&mut b);
        let gap = || Signal::Session(0, Item::Gap { reason: gjc_sdk::follow::GapReason::SequenceGap, before: None, after: gjc_sdk::follow::Cursor { generation: 1, seq: 9 } });
        // 이어 붙은 턴 하나가 제 차례대로 돈다: 시작, 모델 호출 시작, 앞 턴의 끝, 모델 호출 끝.
        let turn = |b: &mut Bridge<Recorder>| {
            for kind in ["agent_start", "turn_start", "agent_end", "turn_end"] {
                b.on_signal(ring(kind));
            }
        };

        // (1) 목표로 이어지는 턴 사이에 호스트가 "돌지 않는다"고 두 번 답했다. 끝난 것으로 봤지만 다음 턴이 곧 시작된다.
        b.mine = true;
        chained(&mut b, 2, 1);
        host_says_ended(&mut b);
        assert!(!b.busy && !b.mine && b.last_mine && b.tail.as_ref().is_some_and(|tail| tail.idle == 1));
        b.on_signal(ring("agent_start"));
        assert!(b.busy && b.mine && b.chain.continued && b.chain.owed && b.chain.idle == 1, "채팅 턴을 잇고, 도구 없이 이어진 횟수도 잇는다");
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("agent_end"));
        assert!(b.busy && b.mine && !b.chain.owed, "앞 턴의 끝이다. 도는 턴은 그대로다");
        assert!(b.chain.check_at.is_some_and(|at| at <= Instant::now() + CHECK_BARE), "이 턴의 끝이었을 수도 있으니 곧 호스트에 묻는다");
        b.on_signal(ring("turn_end"));
        turn(&mut b);
        assert!(b.busy && b.mine && b.chain.continued && !b.chain.overlap && b.chain.idle == 2, "그 뒤로는 제 차례대로 센다");
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && rx.try_recv().is_err());

        // (2) 이어 붙은 턴의 모델 호출이 앞 턴의 끝보다 먼저 끝났는데 호스트가 턴을 더 이어 붙였다.
        b.tail = None;
        b.mine = true;
        for kind in ["turn_start", "agent_start", "turn_end", "agent_start", "turn_start", "turn_end", "agent_end"] {
            b.on_signal(ring(kind));
        }
        assert!(!b.busy && b.last_mine, "두 턴이 함께 끝난 것으로 본다");
        b.on_signal(ring("agent_start"));
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("agent_end"));
        b.on_signal(ring("turn_end"));
        assert!(b.busy && b.mine && b.chain.continued && b.chain.rounds == 1, "끝난 턴에 이어 붙은 턴이다. 뒤늦은 앞 턴의 끝에 끝나지 않는다");
        turn(&mut b);
        assert!(b.busy && b.mine && b.chain.idle == 1);
        b.on_signal(ring("agent_end"));
        assert!(!b.busy);

        // (3) 이벤트를 놓쳐 도는 턴을 새 턴으로 봤다. 앞 턴의 끝에 끝난 것으로 보지만 다음 시작에서 다시 잇는다.
        b.tail = None;
        b.mine = true;
        chained(&mut b, 2, 1);
        b.on_signal(gap());
        b.on_signal(ring("agent_start"));
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && b.last_mine);
        b.on_signal(ring("turn_end"));
        b.on_signal(ring("agent_start"));
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("agent_end"));
        assert!(b.busy && b.mine && b.chain.continued && !b.chain.owed);
        b.on_signal(ring("turn_end"));
        turn(&mut b);
        assert!(b.busy && b.mine && b.chain.idle == 1);
        b.on_signal(ring("agent_end"));
        assert!(!b.busy);

        // 끝난 것으로 본 턴의 끝이 뒤늦게 와도 누구의 턴이었는지는 그대로다.
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && b.last_mine && b.tail.is_some());
        // 삼킨 끝이 사실은 그 턴의 끝이었으면(터미널에서 바로 이어 친 턴) 호스트에 물어 끝낸다.
        b.on_signal(ring("agent_start"));
        b.on_signal(ring("agent_end"));
        assert!(b.busy && b.chain.continued);
        host_says_ended(&mut b);
        assert!(!b.busy);
        // 모델 호출이 끝난 뒤에 온 끝은 그 턴의 것이다(`/retry`로 다시 돌린 턴이 그렇게 온다).
        for kind in ["agent_start", "turn_start", "turn_end", "agent_end"] {
            b.on_signal(ring(kind));
        }
        assert!(!b.busy);

        // 끝난 지 한참 뒤에 온 식별자 없는 시작은 터미널에서 친 턴이다.
        if let Some(tail) = b.tail.as_mut() {
            tail.until = Instant::now();
        }
        b.on_signal(ring("agent_start"));
        assert!(b.busy && !b.mine && !b.chain.continued && !b.chain.owed);
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && !b.last_mine);
        // 명령으로 넣은 턴은 끝난 직후에 시작해도 새 턴이다.
        b.on_signal(begin());
        assert!(b.busy && !b.chain.continued && !b.chain.owed);
    }

    #[test]
    fn 명령으로_넣은_턴의_시작이_이어_붙은_턴의_시작보다_늦게_와도_이어_붙은_턴은_돈다() {
        let (mut b, _rx) = bridge();
        fake_bind(&mut b);
        // 종단 시험에서 본 순서: 첫 모델 호출, 이어 붙은 턴의 시작, 그 모델 호출의 시작, 명령으로 넣은 턴의 시작과 끝.
        b.mine = true;
        for kind in ["turn_start", "turn_end", "agent_start", "turn_start"] {
            b.on_signal(ring(kind));
        }
        assert!(b.busy && b.mine && b.chain.early.is_some_and(|(rounds, _)| rounds == 1));
        b.on_signal(begin());
        assert!(b.busy && b.mine && b.chain.overlap && b.chain.closed_rounds == 1 && b.chain.rounds == 0 && b.chain.early.is_none());
        b.on_signal(ring("agent_end"));
        assert!(b.busy && b.mine && b.chain.continued && !b.chain.overlap, "명령으로 넣은 턴은 끝났지만 이어 붙은 턴이 돌고 있다");
        b.on_signal(ring("turn_end"));
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && b.last_mine);

        // 시작이 더 늦어, 시작 이벤트 없는 턴으로 본 뒤에 와도 같다.
        b.tail = None;
        b.mine = true;
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("turn_end"));
        if let Some(bare) = b.bare.as_mut() {
            bare.at = Instant::now();
        }
        b.tick();
        assert!(b.busy && b.chain.bare);
        b.on_signal(ring("agent_start"));
        b.on_signal(ring("turn_start"));
        assert!(b.chain.overlap && b.chain.bare);
        b.on_signal(begin());
        assert!(b.busy && b.mine && b.chain.overlap && !b.chain.bare && !b.chain.continued && b.chain.check_at.is_none());
        b.on_signal(ring("agent_end"));
        assert!(b.busy && b.mine && b.chain.continued);
        b.on_signal(ring("turn_end"));
        b.on_signal(ring("agent_end"));
        assert!(!b.busy);

        // 끝난 턴 바로 뒤에 넣은 턴이어도(이어 붙은 턴의 시작이 끝난 턴에 이어 붙은 것처럼 보인다) 같다.
        b.mine = true;
        for kind in ["turn_start", "turn_end", "agent_start", "turn_start"] {
            b.on_signal(ring(kind));
        }
        assert!(b.busy && b.chain.continued && b.chain.owed && b.chain.early.is_some());
        b.on_signal(begin());
        assert!(b.chain.overlap && !b.chain.continued && !b.chain.owed);
        b.on_signal(ring("agent_end"));
        assert!(b.busy && b.chain.continued);
        b.on_signal(ring("agent_end"));
        assert!(!b.busy);
    }

    #[test]
    fn 시작을_보지_못한_턴은_끝_이벤트에서_끝낸다() {
        let (mut b, _rx) = bridge();
        fake_bind(&mut b);
        b.mine = true;
        b.on_signal(ring("turn_start"));
        b.on_signal(ring("turn_end"));
        assert!(!b.busy && b.bare.is_some());
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && b.bare.is_none() && !b.mine && b.last_mine, "끝난 것으로 하고, 시작 이벤트 없는 턴으로 다시 보지 않는다");
        b.tick();
        assert!(!b.busy);
        // 도는 턴도 기다리는 모델 호출도 없을 때의 끝은 버린다.
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && b.last_mine);
    }

    #[test]
    fn 이벤트를_놓친_뒤의_시작은_겹친_것으로_보지_않는다() {
        let (mut b, _rx) = bridge();
        fake_bind(&mut b);
        b.on_signal(ring("agent_start"));
        // 끝났다는 이벤트를 놓쳤다.
        b.on_signal(Signal::Session(0, Item::Gap { reason: gjc_sdk::follow::GapReason::SequenceGap, before: None, after: gjc_sdk::follow::Cursor { generation: 1, seq: 9 } }));
        b.on_signal(ring("agent_start"));
        assert!(b.busy && !b.chain.overlap);
        b.on_signal(ring("agent_end"));
        assert!(!b.busy, "놓친 끝 때문에 계속 작업 중으로 남지 않는다");

        // 붙은 직후 재생되는 지난 이벤트도 같은 순서로 온다.
        b.on_signal(Signal::Session(0, Item::Connected { connection_id: "c".into() }));
        for kind in ["agent_start", "agent_start", "agent_end"] {
            b.on_signal(ring(kind));
        }
        b.on_signal(Signal::Session(0, Item::CaughtUp));
        assert!(b.busy, "이어 붙은 턴이 돌고 있다");
        b.on_signal(ring("agent_end"));
        assert!(!b.busy);
    }

    #[test]
    fn 도구_없이_이어지기만_하면_목표를_멈춘다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-goal-idle", None);
        b.on_command((), "c1", Command::Goal(Goal::Set("끝나지 않는 목표".into())));
        pump(&mut b, &rx, 1);
        assert!(b.goal_watch);
        // 첫 턴과 도구를 쓴 이어 붙은 턴 둘: 멈추지 않는다.
        chained(&mut b, 3, 2);
        b.on_signal(ring("agent_end"));
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen)[3..], ["goal:get"], "이어짐이 끝나면 목표가 어떻게 됐는지 본다");
        assert_eq!(sent(&b).last().map(String::as_str), Some("post:목표가 아직 남아 있습니다"));
        assert!(b.goal_watch, "아직 진행 중이면 다음에 또 본다");

        // 도구 없이 글만 답하는 턴이 이어진다. 세 번째가 끝났을 때 멈춘다(네 번째가 이미 돌고 있다).
        b.mine = true;
        chained(&mut b, 4, 1);
        assert_eq!(b.chain.idle, 2);
        assert_eq!(goal_ops(&seen).len(), 4, "아직 멈추지 않았다");
        for kind in ["agent_start", "turn_start", "agent_end", "turn_end"] {
            b.on_signal(ring(kind));
        }
        pump(&mut b, &rx, 1);
        assert_eq!(goal_ops(&seen)[4..], ["goal:pause"]);
        assert_eq!(sent(&b).last().map(String::as_str), Some("post:목표를 멈췄습니다"));
        // 멈춘 뒤 이어짐이 끝난다. 이미 알렸으니 또 알리지 않는다.
        b.on_signal(ring("agent_end"));
        assert!(!b.busy && !b.goal_watch && rx.try_recv().is_err());
    }

    #[test]
    fn 이어_붙은_턴이_새_글_없이_끝나면_같은_글을_다시_보내지_않는다() {
        let (mut b, _rx) = bridge();
        b.say_turn("답 하나".into(), false);
        b.say_turn("답 하나".into(), true);
        assert_eq!(said(&b), "답하나", "이어 붙은 턴이 내놓은 같은 글은 앞 턴의 글이다");
        b.say_turn("답 하나".into(), false);
        b.say_turn("다른 답".into(), true);
        assert_eq!(said(&b), "답하나답하나다른답", "사람이 시작한 턴의 답은 같아도 보낸다");
    }

    fn picture(name: &str) -> Attachment {
        Attachment { name: name.into(), mime: Some("image/png".into()), size: None, source: name.into() }
    }

    fn operations(seen: &Mutex<Vec<Value>>) -> Vec<String> {
        seen.lock().unwrap().iter().map(|r| r["operation"].as_str().unwrap_or_default().to_string()).collect()
    }

    fn said(b: &Bridge<Recorder>) -> String {
        sent(b).concat().replace("text:", "").replace(['\n', ' '], "")
    }

    #[test]
    fn 곁질문은_턴_도중에도_보내고_앞선_곁대화를_같이_보낸다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-btw", None);
        b.busy = true;
        b.on_command((), "c1", Command::Btw(Some("어디까지 했어?".into())));
        pump(&mut b, &rx, 1);
        b.on_command((), "c2", Command::Btw(Some("그다음은?".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(operations(&seen), ["btw.ask", "btw.ask"], "턴이 도는 중이어도 거절하지 않고, 턴에 글을 넣지도 않는다");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0]["input"], json!({"question": "어디까지 했어?"}));
        assert_eq!(seen[1]["input"], json!({"question": "그다음은?", "exchanges": [{"question": "어디까지 했어?", "reply": "답: 어디까지 했어?"}]}), "답은 앞뒤 공백을 떼고 기억한다");
        assert_eq!(sent(&b), ["defer:false", "finish:곁질문 · 어디까지 했어?", "defer:false", "finish:곁질문 · 그다음은?"]);
        assert!(b.busy && !b.mine, "곁질문은 턴의 상태를 바꾸지 않는다");
    }

    #[test]
    fn 글_없는_곁질문_답은_기억하지_않는다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-btw-empty", None);
        b.on_command((), "c1", Command::Btw(Some("말없이 답해".into())));
        pump(&mut b, &rx, 1);
        assert!(b.side.is_empty());
        b.on_command((), "c2", Command::Btw(Some("다시".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(seen.lock().unwrap()[1]["input"], json!({"question": "다시"}));
        assert_eq!(b.side.len(), 1);
    }

    #[test]
    fn 곁질문이_거절되면_알리고_기억하지_않는다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-btw-refused", Some("btw.ask"));
        b.on_command((), "c1", Command::Btw(Some("지금?".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(operations(&seen), ["btw.ask"]);
        assert_eq!(sent(&b), ["defer:false", "finish:곁질문"]);
        assert!(b.side.is_empty());
    }

    #[test]
    fn 질문_없는_곁질문과_너무_긴_곁질문은_세션에_보내지_않는다() {
        let (mut b, _rx) = bridge();
        let seen = bind_recording(&mut b, "engine-btw-usage", None);
        b.on_command((), "c1", Command::Btw(None));
        b.on_command((), "c2", Command::Btw(Some("가".repeat(side::MAX_QUESTION_BYTES / 3 + 1))));
        assert!(operations(&seen).is_empty());
        assert_eq!(sent(&b), ["reply:곁질문", "reply:곁질문"]);
    }

    #[test]
    fn 세션에서_떨어지면_곁대화를_잊는다() {
        let (mut b, rx) = bridge();
        let _seen = bind_recording(&mut b, "engine-btw-unbind", None);
        b.on_command((), "c1", Command::Btw(Some("하나".into())));
        pump(&mut b, &rx, 1);
        assert_eq!(b.side.len(), 1);
        b.unbind();
        assert!(b.side.is_empty(), "다른 세션에 앞 세션의 곁대화를 보내면 안 된다");
    }

    #[test]
    fn 붙어_온_이미지를_올린_뒤_글과_함께_넣는다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-img", None);
        b.on_text("m1", "이 화면 봐 줘", vec![picture("a.png"), picture("b.png")]);
        pump(&mut b, &rx, 1);
        assert_eq!(operations(&seen), ["turn.image.begin", "turn.image.append", "turn.image.finish", "turn.image.begin", "turn.image.append", "turn.image.finish", "turn.prompt"]);
        let seen = seen.lock().unwrap();
        let prompt = seen.last().unwrap();
        assert_eq!(prompt["input"], json!({"text": "이 화면 봐 줘", "clientRef": "test-m1", "stagedImages": [{"id": "img-0"}, {"id": "img-1"}]}));
        assert_eq!(prompt["idempotencyKey"], "test-m1");
        assert_eq!(seen[0]["input"]["batchId"], "test-m1");
        assert!(b.mine && sent(&b).is_empty(), "다 넣었으면 따로 알리지 않는다: {:?}", sent(&b));
    }

    #[test]
    fn 글_없이_이미지만_와도_넣는다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-img-only", None);
        b.on_text("m1", "", vec![picture("a.png"), picture("없음")]);
        pump(&mut b, &rx, 1);
        assert_eq!(seen.lock().unwrap().last().unwrap()["input"], json!({"text": "", "clientRef": "test-m1", "stagedImages": [{"id": "img-0"}]}));
        assert_eq!(said(&b), "첨부1개는넣지못했습니다:-없음(받지못함:HTTP404)");
    }

    #[test]
    fn 넣을_것이_없으면_세션에_보내지_않고_채팅_턴_표시를_되돌린다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-img-none", None);
        b.on_text("m1", "", vec![picture("없음")]);
        assert!(b.mine);
        pump(&mut b, &rx, 1);
        assert!(operations(&seen).is_empty());
        assert!(!b.mine && b.sending == 0);
        assert_eq!(said(&b), "첨부1개는넣지못했습니다:-없음(받지못함:HTTP404)");
    }

    #[test]
    fn 작업_중에는_이미지를_빼고_알린다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-img-busy", None);
        b.busy = true;
        b.on_text("m1", "", vec![picture("a.png")]);
        pump(&mut b, &rx, 1);
        assert!(operations(&seen).is_empty(), "넣을 것이 없으면 세션에 아무것도 보내지 않는다");
        assert_eq!(said(&b), "첨부1개는넣지못했습니다:-a.png(작업중에는이미지를넣을수없음.끝난뒤다시보내주세요)");
        b.on_text("m2", "이것도", vec![picture("a.png")]);
        pump(&mut b, &rx, 1);
        assert_eq!(operations(&seen), ["turn.steer"]);
        assert_eq!(seen.lock().unwrap().last().unwrap()["input"], json!({"text": "이것도", "clientRef": "test-m2"}));
        assert!(said(&b).ends_with("-a.png(작업중에는이미지를넣을수없음.끝난뒤다시보내주세요)"), "{}", said(&b));
    }

    #[test]
    fn 이미지가_아닌_파일은_저장하고_경로를_글에_적는다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-file", None);
        let memo = Attachment { name: "메모.txt".into(), mime: Some("text/plain".into()), size: Some(5), source: "메모.txt".into() };
        b.on_text("m1", "이 파일 봐 줘", vec![memo.clone(), picture("a.png")]);
        pump(&mut b, &rx, 1);
        assert_eq!(operations(&seen), ["turn.image.begin", "turn.image.append", "turn.image.finish", "turn.prompt"]);
        let text = seen.lock().unwrap().last().unwrap()["input"]["text"].as_str().unwrap().to_string();
        let (first, note) = text.split_once('\n').unwrap();
        assert_eq!(first, "이 파일 봐 줘");
        let path = note.strip_prefix("[user attached a file, saved to ").and_then(|rest| rest.strip_suffix(" (text/plain)]")).unwrap();
        assert!(path.ends_with("-메모.txt"), "{path}");
        assert_eq!(std::fs::read(path).unwrap(), b"hello");
        assert!(sent(&b).is_empty(), "다 넣었으면 따로 알리지 않는다");

        // 작업 중에도 파일은 넣는다(글과 같이 진행 중인 턴에 들어간다). 글이 없으면 경로만 넣는다.
        b.busy = true;
        b.on_text("m2", "", vec![memo]);
        pump(&mut b, &rx, 1);
        let seen = seen.lock().unwrap();
        let last = seen.last().unwrap();
        assert_eq!(last["operation"], "turn.steer");
        assert!(last["input"]["text"].as_str().unwrap().starts_with("[user attached a file, saved to "), "{last}");
    }

    #[test]
    fn 세션이_글을_받지_않으면_올려_둔_이미지를_버린다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-img-refused", Some("turn.prompt"));
        b.on_text("m1", "봐 줘", vec![picture("a.png")]);
        pump(&mut b, &rx, 1);
        assert_eq!(operations(&seen), ["turn.image.begin", "turn.image.append", "turn.image.finish", "turn.prompt", "turn.image.discard"]);
        assert!(!b.mine);
        assert!(said(&b).starts_with("전달하지못했습니다:"), "{}", said(&b));
    }

    #[test]
    fn 세션이_이미지_올리기를_받지_않으면_글만_넣고_이유를_알린다() {
        let (mut b, rx) = bridge();
        let seen = bind_recording(&mut b, "engine-img-unavailable", Some("turn.image.begin"));
        b.on_text("m1", "봐 줘", vec![picture("a.png")]);
        pump(&mut b, &rx, 1);
        assert_eq!(operations(&seen), ["turn.image.begin", "turn.prompt"]);
        assert_eq!(seen.lock().unwrap().last().unwrap()["input"], json!({"text": "봐 줘", "clientRef": "test-m1"}));
        assert_eq!(said(&b), "첨부1개는넣지못했습니다:-a.png(세션이받지않음:Imageuploadsareunavailable.)");
    }
}
