//! 세션 호스트의 사용자 bash 제어 `bash.execute`·`bash.abort`.
//!
//! 원본 근거
//! - 입력 검사: `sdk/host/control/dispatch.ts` 546(입력이 객체가 아니면 `Control input must be an object.`) → `modes/runtime-init.ts` 339
//!   (`cmd`가 문자열이 아니거나 공백뿐이면 `invalid_input` `bash.execute requires a command.`).
//! - 실행: `session.executeBash(cmd, undefined, {excludeFromContext: true})`. SDK에서는 늘 컨텍스트에서 뺀다. 스트리밍 출력 이벤트는 없다(`onChunk` 없음).
//!   응답 `result`는 `{exitCode, signal, cancelled, output, truncated}`(없는 칸은 JSON에서 빠진다)이고 명령이 끝났을 때 간다.
//! - 기록: 끝난 결과는 `bashExecution` 메시지로 세션 엔트리가 된다(`recordBashResult`). 에이전트 실행이 도는 중이면 그 실행이 끝날 때(`agent_end`) 적는다
//!   (`#pendingBashMessages`; 여기서는 `RuntimeOp`가 실행이 끝난 뒤에 적용된다). 쉴 때는 바로 적는다.
//! - 중단: `bash.abort`는 도는 사용자 명령이 있으면 모두 끊고 `{aborted:true}`, 없으면 `{aborted:false}`다. 끊긴 명령은 제 응답을 따로 보낸다
//!   (`{cancelled:true, output:"[Command cancelled]\n…"}`). 줄에서 기다리던 명령이 먼저, 도는 명령이 나중에 응답한다(원본 실측 순서).
//! - 두 제어 모두 직렬 사슬을 타지 않는다(`operation-registry.ts`의 C25 `fast_lane`, C26): 실행이 도는 중에도 바로 처리된다.
//!
//! 원본과 다른 점: `user_bash.rs` 머리 주석(brush 셸이 아니라 시스템 `bash -c`, 셸 접두사·확장 훅 없음).

use super::*;
use crate::user_bash::{self, BashHandle, BashMsg, BashResult, Collector};

/// 도는 사용자 명령의 장부.
#[derive(Default)]
pub(super) struct BashHost {
    /// 끝난 명령의 결과를 호스트 루프에 돌려주는 통로(`Incoming::Bash`). 없으면(시험) 결과를 돌려주지 못한다.
    pub tx: Option<UnboundedSender<Incoming>>,
    /// 도는 명령(시작한 차례 순): `(번호, 손잡이)`.
    jobs: Vec<(u64, BashHandle)>,
    next: u64,
    /// 에이전트 실행 중에 끝나 아직 기록 번호에 세지 않은 명령 수(원본 `#pendingBashMessages`: 실행이 끝날 때 한꺼번에 기록한다).
    pub pending: u64,
}

impl BashHost {
    pub(super) fn is_running(&self) -> bool {
        !self.jobs.is_empty()
    }
}

impl State {
    /// `bash.execute`·`bash.abort`.
    pub(super) fn bash_control(&mut self, conn: &str, id: &str, operation: &str, input: Option<&Map<String, Value>>) {
        // 원본 dispatch: 입력이 객체가 아니면 제어 본문에 닿기 전에 거절한다.
        let Some(input) = input else {
            return self.send(conn, &control_err(id, "invalid_input", "Control input must be an object."));
        };
        if operation == "bash.abort" {
            return self.bash_abort(conn, id);
        }
        let command = match input.get("cmd") {
            Some(Value::String(cmd)) if !cmd.trim().is_empty() => cmd.clone(),
            _ => return self.send(conn, &control_err(id, "invalid_input", "bash.execute requires a command.")),
        };
        let job = user_bash::spawn(&command, Path::new(&self.session_cwd), Some(&self.session_id));
        let handle = job.handle();
        let key = self.meta.bash.next;
        self.meta.bash.next += 1;
        self.meta.bash.jobs.push((key, handle));
        let tx = self.meta.bash.tx.clone();
        let (conn, request_id) = (conn.to_string(), id.to_string());
        // 결과는 끝났을 때 한 번에 호스트 루프로 간다(원본은 `onChunk` 없이 끝난 뒤 돌려준다).
        std::thread::spawn(move || {
            let mut collector = Collector::new();
            while let Ok(msg) = job.rx.recv() {
                match msg {
                    BashMsg::Chunk(chunk) => collector.push(&chunk),
                    BashMsg::Done { exit_code, signal, cancelled, timed_out } => {
                        let result = collector.finish(exit_code, signal, cancelled, timed_out);
                        if let Some(tx) = tx {
                            let _ = tx.send(Incoming::Bash { key, conn, request_id, command, result: Box::new(result) });
                        }
                        return;
                    }
                }
            }
        });
    }

    fn bash_abort(&mut self, conn: &str, id: &str) {
        if self.meta.bash.jobs.is_empty() {
            return self.send(conn, &control_ok(id, json!({"aborted": false})));
        }
        // 줄에서 기다리던 명령은 바로 끝나고, 도는 명령은 프로세스를 거두느라 늦게 끝난다(원본 실측: 줄의 명령이 먼저 응답한다).
        let (queued, running): (Vec<_>, Vec<_>) = self.meta.bash.jobs.iter().map(|(_, h)| h.clone()).partition(BashHandle::is_queued);
        queued.iter().for_each(BashHandle::cancel);
        if !queued.is_empty() && !running.is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        running.iter().for_each(BashHandle::cancel);
        self.send(conn, &control_ok(id, json!({"aborted": true})));
    }

    /// 끝난 사용자 명령: 결과를 `bashExecution`으로 실행기에 넘기고(실행 중이면 실행이 끝난 뒤 적힌다) 요청에 답한다.
    pub(super) fn bash_done(&mut self, key: u64, conn: &str, request_id: &str, command: &str, result: &BashResult) {
        self.meta.bash.jobs.retain(|(k, _)| *k != key);
        // SDK의 `bash.execute`는 늘 컨텍스트에서 뺀다(`excludeFromContext: true`).
        let message = user_bash::execution_message(command, result, true, now_ms());
        self.runtime_ops.push(RuntimeOp::BashExecution(message));
        // 기록 번호(원본 `getTranscript().length`)는 bashExecution도 센다. 실행 중이면 `agent_end` 앞에서 센다.
        if self.active.is_some() {
            self.meta.bash.pending += 1;
        } else {
            self.revision += 1;
        }
        self.send(conn, &control_ok(request_id, result.control_result()));
    }
}
