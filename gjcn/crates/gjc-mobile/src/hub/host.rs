//! 터미널(TUI)이 호스트하는 세션에 얽힌 허브의 일: 에코 붙잡기, tmux 세션의 승인 채널, 터미널 ask, 걸린 턴 풀기, 끼어들기.
//! 역할 모델(`config.yml`) 읽기·쓰기도 여기 있다. 원본은 모두 `bridge/src/hub.ts`.
//!
//! 원본과 다른 점:
//! - `ask.requests.list`를 읽으려는데 ACP 프로세스를 얻지 못하면 로그만 남기고 그친다. 원본은 그 예외를 아무도 받지 않는다
//!   (`hub.ts:931`의 `await this.agent()`가 `try/finally` 안에 있고 `catch`가 없다).
//! - 원본이 `console.error`로 쓰는 두 줄(`hub.ts:941`, `hub.ts:1016`)도 허브의 로그로 보낸다.

use super::*;

use crate::host_asks::{RemoteAskCard, TAIL_BYTES, host_ask_settled, host_ask_tool_call, remote_ask_card, remote_ask_requests, scan_transcript_asks};

/// 세션 호스트가 자기에 대해 말한 것. `hub.ts:1382`.
pub(super) struct HostState {
    /// 터미널이 호스트한다(`primaryControlSurface`가 `cli`).
    pub terminal: bool,
    /// 할 일이 남지 않았다.
    pub idle: bool,
}

impl Hub {
    // ── 에코 붙잡기 ──────────────────────────────────────────────────────────

    /// TUI 턴 뒤에 줄 선 폰 프롬프트의 에코를 gjc가 모델에 넘길 때까지 붙잡는다. gjc는 프롬프트를 받자마자 글·이미지
    /// 블록을 `user_message_chunk`로 되돌려 주고, 그 뒤에야 대기열에 세운다(2026-11-07 pve3, gjc 0.19.3에서 측정).
    /// 바로 보이면 메시지가 TUI 턴의 출력 한가운데에 놓인다. `hub.ts:524-531`.
    pub(super) fn hold_echo(&self, sess: &Sess, update: &Value) -> bool {
        let mut s = sess.borrow_mut();
        let Some(hold) = s.echo_hold.as_mut() else { return false };
        if update.get("sessionUpdate").and_then(Value::as_str) != Some("user_message_chunk") || !same_block(hold.blocks.front(), update.get("content")) {
            return false;
        }
        hold.blocks.pop_front();
        hold.updates.push(update.clone());
        if hold.blocks.is_empty() {
            hold.echoed_at = Some(now_ms());
        }
        true
    }

    /// gjc는 단계 경계(도구가 끝날 때, 모델의 답이 이어질 때)에서 대기 메시지를 넘긴다. 도구가 끝나면 바로, 스트리밍 중에는
    /// [`ECHO_LOOK_MS`]마다 대기열을 본다. 이미 돌고 있는 읽기는 넘기기 전의 것일 수 있어 그 뒤에 시작한다. `hub.ts:538-546`.
    pub(super) fn look_for_hand_over(&self, sess: &Sess, update: &Value) {
        let in_flight = {
            let mut s = sess.borrow_mut();
            let Some(hold) = s.echo_hold.as_mut().filter(|hold| hold.queue_id.is_some()) else { return };
            let now = now_ms();
            let tool_ended = matches!(update.get("status").and_then(Value::as_str), Some("completed" | "failed"));
            if !tool_ended && now.saturating_sub(hold.looked_at.unwrap_or(0)) < ECHO_LOOK_MS {
                return;
            }
            hold.looked_at = Some(now);
            s.queue_sample.clone()
        };
        let (hub, sess) = (self.clone(), sess.clone());
        spawn_local(async move {
            if let Some(in_flight) = in_flight {
                in_flight.get().await;
            }
            let _ = hub.sample_queue(&sess);
        });
    }

    /// gjc의 대기열(`sampled_at`에 읽은 것)에서 프롬프트가 빠졌으면 붙잡은 에코를 푼다. `hub.ts:549-569`.
    pub(super) fn settle_echo_hold(&self, sess: &Sess, queue: &[QueuedMessage], sampled_at: u64) {
        {
            let mut s = sess.borrow_mut();
            let Some(hold) = s.echo_hold.as_mut() else { return };
            let Some(echoed_at) = hold.echoed_at else { return };
            match &hold.queue_id {
                None => {
                    // gjc는 그것을 steer로, 앞에 기다리는 것이 있으면 follow-up으로 올린다. 글로만 맞춘다.
                    if let Some(listed) = queue.iter().find(|m| !hold.before.contains(&m.id) && m.text.trim() == hold.text) {
                        hold.queue_id = Some(listed.id.clone());
                        return;
                    }
                    // 한 번도 오르지 않았다: 곧바로 가져간 것이다. 에코 직후에 시작한 읽기는 대기열에 오르기 전의 것일 수 있다.
                    if sampled_at < echoed_at + ECHO_QUEUE_GRACE_MS {
                        return;
                    }
                }
                Some(queue_id) => {
                    if queue.iter().any(|m| &m.id == queue_id) {
                        return;
                    }
                }
            }
        }
        self.release_echo(sess);
    }

    /// `hub.ts:571-575`.
    pub(super) fn release_echo(&self, sess: &Sess) {
        let hold = sess.borrow_mut().echo_hold.take();
        for update in hold.map(|hold| hold.updates).unwrap_or_default() {
            self.append(sess, update);
        }
    }

    // ── tmux 세션의 승인 채널 ────────────────────────────────────────────────

    /// gjc가 tmux 창에서 호스트하는 세션의 승인 채널을 켠다. gjc는 TUI 호스트의 도구 승인을 어떤 ACP 클라이언트에도 보내지
    /// 않고, 0.19.3은 ACP로 그 채널을 켜는 것을 막으므로 세션 CLI로 켠다. 실패하면 채널 없이 두고 로그를 남긴다. `hub.ts:586-593`.
    pub(super) async fn enable_channel(&self, sess: &Sess) {
        let Some(cli) = &self.inner.sdk_cli else { return };
        let (session_id, cwd) = {
            let s = sess.borrow();
            if s.channel.is_some() {
                return;
            }
            (s.session_id.clone(), s.cwd.clone())
        };
        match cli.control(&session_id, &cwd, "permission.channel.set", &json!({"enabled": true})).await {
            Ok(_) => {
                sess.borrow_mut().channel = Some(Channel { requests: IndexMap::new(), waiting_tools: HashSet::new(), settled: HashSet::new(), run: Rc::new(ChannelRun::default()) });
            }
            Err(error) => self.log(&format!("permission channel not enabled for {session_id}: {}", error.message)),
        }
    }

    /// gjc는 채널 요청을 어떤 흐름으로도 알리지 않지만, 그것이 지키는 도구는 먼저 ACP로 pending 도구 호출로 온다(목록에
    /// 오르기 약 1.4초 전으로 측정). 그때 채널을 읽고, 그런 호출이 오르지 않은 채 pending인 동안 다시 읽고, 끝난 호출의
    /// 카드는 내린다. `hub.ts:600-619`.
    pub(super) fn watch_channel(&self, sess: &Sess, update: &Value) {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        if !matches!(kind, Some("tool_call" | "tool_call_update")) {
            return;
        }
        let Some(tool_call_id) = update.get("toolCallId").and_then(Value::as_str) else { return };
        let status = update.get("status");
        let status_text = status.and_then(Value::as_str);
        let pending = status_text == Some("pending") || (kind == Some("tool_call") && status.is_none());
        let dropped: Vec<String> = {
            let mut s = sess.borrow_mut();
            // gjc는 모든 도구 호출을 pending으로 시작한다. prompt 모드의 지킴 도구만 채널에서 기다리고, ask는 아니다.
            if pending && (s.permission_mode != PermissionMode::Prompt || update.get("rawInput").and_then(|raw| raw.get("questions")).is_some()) {
                return;
            }
            let Some(channel) = s.channel.as_mut() else { return };
            if pending {
                channel.waiting_tools.insert(tool_call_id.to_string());
                drop(s);
                self.read_channel(sess);
                return;
            }
            if status.is_none() {
                return;
            }
            channel.waiting_tools.remove(tool_call_id);
            if !matches!(status_text, Some("completed" | "failed")) {
                return;
            }
            channel.requests.iter().filter(|(_, shown)| shown.tool_call_id == tool_call_id).map(|(id, _)| id.clone()).collect()
        };
        for id in dropped {
            self.drop_channel_request(sess, &id);
        }
    }

    /// 채널의 요청을 폰의 승인 카드로 올린다. 한 번에 하나만 읽고, 그 사이의 요청은 뒤에 한 번 더 읽는다. `hub.ts:622-665`.
    pub(super) fn read_channel(&self, sess: &Sess) {
        if self.inner.sdk_cli.is_none() {
            return;
        }
        let run = {
            let s = sess.borrow();
            let Some(channel) = &s.channel else { return };
            if channel.run.reading.get() {
                channel.run.again.set(true);
                return;
            }
            channel.run.reading.set(true);
            channel.run.clone()
        };
        let (hub, sess) = (self.clone(), sess.clone());
        spawn_local(async move {
            hub.read_channel_now(&sess, &run).await;
            run.reading.set(false);
            if run.again.get() {
                hub.read_channel(&sess);
            }
        });
    }

    async fn read_channel_now(&self, sess: &Sess, run: &Rc<ChannelRun>) {
        let Some(cli) = &self.inner.sdk_cli else { return };
        let current = |sess: &Sess| sess.borrow().channel.as_ref().is_some_and(|channel| Rc::ptr_eq(&channel.run, run));
        for _attempt in 0..CHANNEL_READS {
            run.again.set(false);
            let (session_id, cwd) = {
                let s = sess.borrow();
                (s.session_id.clone(), s.cwd.clone())
            };
            let (enabled, requests) = match cli.query(&session_id, &cwd, "permission.requests.list").await {
                Ok(result) => channel_requests(&result),
                Err(error) => {
                    self.log(&format!("permission.requests.list failed for {session_id}: {}", error.message));
                    return;
                }
            };
            if !current(sess) {
                return;
            }
            if !enabled {
                // 호스트가 채널을 잃었다(같은 id로 TUI가 다시 떴다). 다시 켠다.
                let shown: Vec<String> = sess.borrow().channel.as_ref().map(|channel| channel.requests.keys().cloned().collect()).unwrap_or_default();
                for id in shown {
                    self.drop_channel_request(sess, &id);
                }
                sess.borrow_mut().channel = None;
                self.enable_channel(sess).await;
                self.announce_shown_mode(sess);
                return;
            }
            let (gone, fresh): (Vec<String>, Vec<ChannelRequest>) = {
                let mut s = sess.borrow_mut();
                let Some(channel) = s.channel.as_mut() else { return };
                let listed: Vec<ChannelRequest> = requests.into_iter().filter(|request| !channel.settled.contains(&request.id)).collect();
                let gone = channel.requests.keys().filter(|id| !listed.iter().any(|request| &request.id == *id)).cloned().collect();
                let mut fresh = Vec::new();
                for request in listed {
                    channel.waiting_tools.remove(&request.tool_call_id);
                    if !channel.requests.contains_key(&request.id) {
                        fresh.push(request);
                    }
                }
                (gone, fresh)
            };
            for id in gone {
                self.drop_channel_request(sess, &id);
            }
            for request in fresh {
                self.show_channel_request(sess, request);
            }
            // 지켜지는 호출은 여기 도착하고 조금 뒤에 채널에 오른다. 끝내 오르지 않는 것은 지켜지지 않은 것이다.
            let waiting = sess.borrow().channel.as_ref().is_some_and(|channel| !channel.waiting_tools.is_empty());
            if !run.again.get() && !waiting {
                return;
            }
            if !run.again.get() {
                tokio::time::sleep(Duration::from_millis(CHANNEL_RETRY_MS)).await;
            }
        }
    }

    /// `hub.ts:667-681`.
    fn show_channel_request(&self, sess: &Sess, request: ChannelRequest) {
        let session_id = sess.borrow().session_id.clone();
        let (id, tool_call_id) = (request.id.clone(), request.tool_call_id.clone());
        let (tool_call, options) = (request.tool_call.clone(), request.options.clone());
        let request_id = self.show_permission(Some(Value::String(session_id.clone())), session_id, Some(tool_call), options, false, true, Resolver::Channel { sess: sess.clone(), request });
        if let Some(channel) = sess.borrow_mut().channel.as_mut() {
            channel.requests.insert(id, ChannelShown { request_id, tool_call_id });
        }
    }

    /// 보일 승인 모드가 바뀌었으면 폰에 알린다(예: 채널을 잃은 TUI 호스트는 `allow`). `hub.ts:684-689`.
    pub(super) fn announce_shown_mode(&self, sess: &Sess) {
        let shown = {
            let mut s = sess.borrow_mut();
            let shown = s.shown_permission_mode();
            if shown == s.shown_mode.unwrap_or(s.permission_mode) {
                return;
            }
            s.shown_mode = Some(shown);
            shown
        };
        self.append(sess, json!({"sessionUpdate": PERMISSION_MODE_UPDATE, "mode": shown.as_str()}));
    }

    /// 요청의 카드를 답하지 않고 폰에서 내린다(gjc가 다른 길로 끝냈다). `hub.ts:692-701`.
    pub(super) fn drop_channel_request(&self, sess: &Sess, id: &str) {
        let (request_id, session_id) = {
            let mut s = sess.borrow_mut();
            let session_id = s.session_id.clone();
            let Some(channel) = s.channel.as_mut() else { return };
            let Some(shown) = channel.requests.shift_remove(id) else { return };
            // gjc가 끝내기 전에 시작한 읽기는 아직 그것을 실을 수 있다: 다시 보이지 않는다.
            channel.settled.insert(id.to_string());
            (shown.request_id, session_id)
        };
        self.inner.state.borrow_mut().permissions.shift_remove(&request_id);
        self.broadcast_resolved(&request_id, &session_id);
        self.recycle_soon();
    }

    /// 폰의 답: 고른 옵션으로 `permission.respond`, 닫기는 제시된 거절로. 카드는 그 자리에서 내리고, 세션 CLI로 답하는
    /// 나머지 일을 미래값으로 돌려준다. `hub.ts:704-718`.
    pub(super) fn answer_channel(&self, sess: &Sess, request: &ChannelRequest, outcome: PermissionOutcome) -> Option<crate::acp::LocalFuture<()>> {
        if !sess.borrow().channel.as_ref().is_some_and(|channel| channel.requests.contains_key(&request.id)) {
            return None;
        }
        self.drop_channel_request(sess, &request.id);
        let option_id = match outcome {
            PermissionOutcome::Selected(option_id) => option_id,
            // 거절할 옵션이 없다: 만료되면 gjc가 닫힌 쪽으로 실패시킨다.
            PermissionOutcome::Cancelled => option_of_kind(&request.options, &["reject_once", "reject_always"])?.to_string(),
        };
        if option_id.is_empty() {
            return None;
        }
        let (hub, sess, id) = (self.clone(), sess.clone(), request.id.clone());
        Some(Box::pin(async move {
            let Some(cli) = &hub.inner.sdk_cli else { return };
            let (session_id, cwd) = {
                let s = sess.borrow();
                (s.session_id.clone(), s.cwd.clone())
            };
            let input = json!({"sessionId": session_id, "id": id, "optionId": option_id});
            if let Err(error) = cli.control(&session_id, &cwd, "permission.respond", &input).await {
                hub.log(&format!("permission.respond failed for {session_id}: {}", error.message));
                // 아직 기다리고 있다(gjc가 아니라 CLI가 실패했다): 다시 보인다.
                if let Some(channel) = sess.borrow_mut().channel.as_mut() {
                    channel.settled.remove(&id);
                }
                hub.read_channel(&sess);
            }
        }))
    }

    // ── 터미널 ask ───────────────────────────────────────────────────────────

    /// TUI에서 친 턴이 기다리는 ask를 폰에 보인다. gjc는 그것을 ACP로 보내지 않는다(`host_asks` 참고): 트랜스크립트의
    /// 대기 중인 `ask`는 gjc 자신의 재생이 쓰는 id의 `tool_call`이 되고, 그 `toolResult`(터미널에서 고른 답)가 그것을 끝낸다.
    /// 이 브리지가 시작한 턴의 ask는 ACP로 오므로 건너뛴다. `final_`은 턴이 쉬게 됐을 때 한 번 돌고, 답 없이 남은 ask를
    /// 실패로 끝낸다. `hub.ts:883-915`.
    pub(super) fn sample_host_asks(&self, sess: &Sess, final_: bool) {
        let (file, changed) = {
            let mut s = sess.borrow_mut();
            if !s.loaded {
                return;
            }
            if final_ {
                if s.host_asks.is_empty() {
                    return;
                }
            } else if s.running || !s.host_running {
                return;
            }
            let Some(file) = s.host_ask_scan.as_ref().map(|scan| scan.file.clone()).or_else(|| self.inner.saved.transcript(&s.session_id)) else { return };
            let Ok(meta) = std::fs::metadata(&file) else {
                s.host_ask_scan = None;
                return;
            };
            let (size, mtime) = (meta.len(), meta.modified().ok());
            let changed = !s.host_ask_scan.as_ref().is_some_and(|last| last.file == file && last.size == size && last.mtime == mtime);
            s.host_ask_scan = Some(HostAskScan { file: file.clone(), size, mtime });
            (file, changed)
        };
        if !changed && !final_ {
            return;
        }
        let Some(scan) = scan_transcript_asks(&file, TAIL_BYTES) else { return };
        if !final_ {
            for ask in &scan.pending {
                if !sess.borrow_mut().host_asks.insert(ask.tool_call_id.clone()) {
                    continue;
                }
                self.append(sess, host_ask_tool_call(ask));
            }
        }
        let shown: Vec<String> = sess.borrow().host_asks.iter().cloned().collect();
        for id in shown {
            let result = scan.results.get(&id);
            if result.is_none() && !final_ {
                continue;
            }
            sess.borrow_mut().host_asks.shift_remove(&id);
            self.append(sess, host_ask_settled(&id, result));
        }
        if sess.borrow().host_asks.is_empty() {
            self.drop_remote_asks(sess);
        }
    }

    /// 세션 호스트가 대기 중인 ask를 알려 주는 곳(`ask.requests.list`, gjc 0.19.3보다 새것)에서는 TUI의 ask를 폰에서 답할 수
    /// 있게 한다: 선택기 질문마다 승인 카드가 되고, 고른 것은 `ask.answer`로 돌아간다. 고를 때마다(복수 선택의 토글, 다음
    /// 질문) 요청 id가 바뀌므로, 트랜스크립트에 답 없는 ask가 있는 동안 상태 박자마다 돈다. `hub.ts:923-968`.
    pub(super) fn sync_remote_asks(&self, sess: &Sess) {
        let again = {
            let mut s = sess.borrow_mut();
            if s.remote_asks_unsupported || !s.loaded || s.host_asks.is_empty() {
                return;
            }
            if let Some(sync) = &s.remote_ask_sync {
                sync.set(true);
                return;
            }
            let again = Rc::new(std::cell::Cell::new(false));
            s.remote_ask_sync = Some(again.clone());
            again
        };
        let (hub, sess) = (self.clone(), sess.clone());
        spawn_local(async move {
            loop {
                again.set(false);
                if !hub.sync_remote_asks_once(&sess).await || !again.get() {
                    break;
                }
            }
            sess.borrow_mut().remote_ask_sync = None;
        });
    }

    /// 한 번 읽어 맞춘다. 돌려주는 값은 "끝까지 갔다"(원본의 `return`으로 그친 경우는 거짓).
    async fn sync_remote_asks_once(&self, sess: &Sess) -> bool {
        let session_id = sess.borrow().session_id.clone();
        let acp = match self.agent().await {
            Ok(acp) => acp,
            Err(error) => {
                self.log(&format!("ask.requests.list failed for {session_id}: {}", error.message));
                return false;
            }
        };
        let listed = match self.sdk_request(&acp, sess, true, "ask.requests.list", json!({}), false).await {
            Ok(result) => remote_ask_requests(&result),
            Err(error) => {
                let unsupported = error.acp && error.kind() == Some("host_outdated");
                let repeated = {
                    let mut s = sess.borrow_mut();
                    if unsupported {
                        s.remote_asks_unsupported = true;
                    }
                    let repeated = s.remote_ask_error.as_deref() == Some(error.message.as_str());
                    s.remote_ask_error = Some(error.message.clone());
                    repeated
                };
                if !unsupported && !repeated {
                    self.log(&format!("ask.requests.list failed for {session_id}: {}", error.message));
                }
                return false;
            }
        };
        {
            let mut s = sess.borrow_mut();
            s.remote_ask_error = None;
            if s.host_asks.is_empty() {
                return false;
            }
        }
        let mut live: HashSet<&str> = HashSet::new();
        for request in &listed {
            let shown = {
                let s = sess.borrow();
                if request.session_id.as_deref().is_some_and(|id| id != session_id) || s.remote_asks_done.contains(&request.id) {
                    continue;
                }
                if request.question_id.as_ref().is_some_and(|question_id| s.remote_asks_dismissed.contains(question_id)) {
                    continue;
                }
                s.remote_asks.contains_key(&request.id)
            };
            let Some(card) = remote_ask_card(request) else { continue };
            live.insert(&request.id);
            if !shown {
                self.show_remote_ask(sess, &request.id, request.question_id.as_deref(), &request.question, card);
            }
        }
        let gone: Vec<String> = sess.borrow().remote_asks.keys().filter(|id| !live.contains(id.as_str())).cloned().collect();
        for id in gone {
            self.drop_remote_ask(sess, &id);
        }
        // 호스트가 더는 싣지 않는 닫힌 질문은 끝난 것이다.
        let listed_questions: HashSet<&str> = listed.iter().filter_map(|request| request.question_id.as_deref()).collect();
        sess.borrow_mut().remote_asks_dismissed.retain(|question_id| listed_questions.contains(question_id.as_str()));
        true
    }

    /// `hub.ts:970-992`.
    fn show_remote_ask(&self, sess: &Sess, id: &str, question_id: Option<&str>, question: &str, card: RemoteAskCard) {
        let (session_id, tool_call_id) = {
            let s = sess.borrow();
            // 폰의 ask 줄은 트랜스크립트의 도구 호출 id를 싣는다. 여럿이 기다리면 카드는 혼자 선다.
            let tool_call_id = match (s.host_asks.len(), s.host_asks.first()) {
                (1, Some(only)) => only.clone(),
                _ => format!("ask-{id}"),
            };
            (s.session_id.clone(), tool_call_id)
        };
        // rawInput이 없다: 질문이 제목이고, 위의 ask 줄이 이미 선택지와 함께 그것을 보인다.
        let tool_call = json!({"toolCallId": tool_call_id, "toolName": "ask", "title": question, "kind": "other", "status": "pending"});
        let options = card.options.iter().map(crate::host_asks::RemoteAskOption::to_json).collect();
        let resolver = Resolver::HostAsk { sess: sess.clone(), id: id.to_string(), question_id: question_id.map(str::to_string), answers: card.answers };
        let request_id = self.show_permission(Some(Value::String(session_id.clone())), session_id, Some(tool_call), options, true, false, resolver);
        sess.borrow_mut().remote_asks.insert(id.to_string(), request_id);
    }

    /// `hub.ts:994-1002`.
    fn drop_remote_ask(&self, sess: &Sess, id: &str) {
        let (request_id, session_id) = {
            let mut s = sess.borrow_mut();
            let Some(request_id) = s.remote_asks.shift_remove(id) else { return };
            s.remote_asks_done.insert(id.to_string());
            (request_id, s.session_id.clone())
        };
        self.inner.state.borrow_mut().permissions.shift_remove(&request_id);
        self.broadcast_resolved(&request_id, &session_id);
        self.recycle_soon();
    }

    /// `hub.ts:1004-1006`.
    pub(super) fn drop_remote_asks(&self, sess: &Sess) {
        let shown: Vec<String> = sess.borrow().remote_asks.keys().cloned().collect();
        for id in shown {
            self.drop_remote_ask(sess, &id);
        }
    }

    /// 터미널 ask 카드에 답했다. 카드를 닫기만 하면 그 질문은 터미널에 남는다. `hub.ts:982-988`.
    pub(super) fn answer_host_ask(&self, sess: &Sess, id: &str, question_id: Option<&str>, answers: &HashMap<String, RemoteAskAnswer>, outcome: &PermissionOutcome) {
        let answer = match outcome {
            PermissionOutcome::Selected(option_id) => answers.get(option_id).cloned(),
            PermissionOutcome::Cancelled => None,
        };
        {
            let mut s = sess.borrow_mut();
            match (&answer, question_id) {
                (None, Some(question_id)) => {
                    s.remote_asks_dismissed.insert(question_id.to_string());
                }
                (Some(_), _) => s.remote_ask_answers += 1,
                (None, None) => {}
            }
        }
        self.drop_remote_ask(sess, id);
        if let Some(answer) = answer {
            let (hub, sess, id) = (self.clone(), sess.clone(), id.to_string());
            spawn_local(async move { hub.answer_remote_ask(&sess, &id, &answer).await });
        }
    }

    /// `hub.ts:1008-1023`.
    async fn answer_remote_ask(&self, sess: &Sess, id: &str, answer: &RemoteAskAnswer) {
        let answer = match answer {
            RemoteAskAnswer::Value(value) => json!({"kind": "value", "value": value}),
            RemoteAskAnswer::Control(control_id) => json!({"kind": "control", "controlId": control_id}),
        };
        let sent = async {
            let acp = self.agent().await?;
            self.sdk_request(&acp, sess, false, "ask.answer", json!({"id": id, "answer": answer}), false).await
        }
        .await;
        // 터미널의 답이 먼저였거나 질문이 넘어가면 id가 낡는다: 다음 목록이 남은 것을 보인다.
        // 그 밖의 것은 질문에 닿지 못했다: 아직 목록에 있으면 카드를 다시 보인다.
        if let Err(error) = sent.filter_stale() {
            let session_id = {
                let mut s = sess.borrow_mut();
                s.remote_asks_done.remove(id);
                s.session_id.clone()
            };
            self.log(&format!("ask.answer failed for {session_id}: {}", error.message));
        }
        {
            let mut s = sess.borrow_mut();
            s.remote_ask_answers = s.remote_ask_answers.saturating_sub(1);
        }
        self.sync_remote_asks(sess);
        self.recycle_soon();
    }

    // ── 걸린 턴 ──────────────────────────────────────────────────────────────

    /// 세션 호스트가 자기에 대해 말하는 것(gjc 0.19.3). ACP의 단계 표시는 기다리는 프롬프트 때문에 일하는 중으로 남으므로
    /// 그것과 따로 본다: 터미널이 호스트하는가(`runtime.capabilities`의 `primaryControlSurface`가 `cli`), 할 일이 남지
    /// 않았는가(`context.get`의 `isStreaming`이 거짓이고 대기열이 비었고, 압축이나 재시도 중이 아니다). 말하지 못하면 `None`.
    /// `hub.ts:1382-1397`.
    pub(super) async fn host_state(&self, sess: &Sess) -> Option<HostState> {
        let acp = self.agent().await.ok()?;
        let (capabilities, context) = tokio::join!(
            self.sdk_request(&acp, sess, true, "runtime.capabilities", json!({}), false),
            self.sdk_request(&acp, sess, true, "context.get", json!({}), false),
        );
        let (capabilities, context) = (capabilities.ok()?, context.ok()?);
        let surface = first_item(&capabilities).and_then(|item| item.get("primaryControlSurface")).and_then(Value::as_str);
        let item = first_item(&context)?;
        let streaming = item.get("isStreaming")?.as_bool()?;
        if !matches!(surface, Some("cli" | "sdk")) {
            return None;
        }
        let waiting = |key: &str| item.get(key).is_some_and(js_truthy);
        let busy_phase = sess.borrow().host_phase.as_deref().is_some_and(host_busy_phase);
        let idle = !streaming && !waiting("steeringQueueDepth") && !waiting("followupQueueDepth") && !busy_phase;
        Some(HostState { terminal: surface == Some("cli"), idle })
    }

    /// gjc ACP가 더는 끝내지 않는 폰 턴을 끝낸다. 2026-11-08 pve3(gjc 0.19.3)에서 본 것: 폰 프롬프트가 TUI 턴 뒤에 들어가
    /// 터미널의 Esc까지 이어 돌았고, TUI는 쉬게 됐지만 `session/prompt`는 한 시간 넘게 답이 없어 폰은 턴이 도는 것으로 보고
    /// 새 메시지를 모두 거절했다(-32003). ACP attachment를 닫으면 기다리던 프롬프트가 (cancelled로) 끝나고 TUI 호스트는
    /// 그대로다. 세션은 곧바로 다시 올린다. gjc의 close는 자기가 활성으로 아는 프롬프트만 끝내므로,
    /// [`RELEASE_SETTLE_TIMEOUT_MS`] 뒤에도 답이 없으면(또는 close가 실패하면) 여기서 cancelled로 끝낸다. `hub.ts:1407-1433`.
    pub(super) fn release_turn(&self, sess: &Sess) -> Promise<Result<(), RpcError>> {
        let releasing = {
            let mut s = sess.borrow_mut();
            if let Some(releasing) = &s.releasing {
                return releasing.clone();
            }
            let releasing = Promise::new();
            s.releasing = Some(releasing.clone());
            releasing
        };
        let (hub, sess, done) = (self.clone(), sess.clone(), releasing.clone());
        spawn_local(async move {
            let outcome = hub.release_turn_now(&sess).await;
            sess.borrow_mut().releasing = None;
            done.resolve(outcome);
        });
        releasing
    }

    async fn release_turn_now(&self, sess: &Sess) -> Result<(), RpcError> {
        let acp = self.agent().await?;
        let (session_id, turn) = {
            let mut s = sess.borrow_mut();
            // 닫히는 attachment로는 더 아무것도 가지 않는다.
            s.loaded = false;
            (s.session_id.clone(), s.turn.as_ref().map(|turn| (turn.token, turn.done.clone())))
        };
        self.log(&format!("releasing a turn of {session_id}: its host is idle, but gjc ACP never ended it"));
        if let Err(error) = acp.request("session/close", json!({"sessionId": session_id})).await {
            self.log(&format!("closing {session_id} to release its turn failed: {}", error.message));
        }
        if let Some((token, done)) = turn {
            let settled = tokio::time::timeout(Duration::from_millis(RELEASE_SETTLE_TIMEOUT_MS), done.get()).await.is_ok();
            let same_turn = sess.borrow().turn.as_ref().is_some_and(|turn| turn.token == token);
            if !settled && same_turn {
                sess.borrow_mut().echo_hold = None;
                self.end_turn(sess, json!({"sessionUpdate": TURN_END, "stopReason": "cancelled"}));
            }
        }
        // 턴은 어느 쪽이든 끝났다. 올리기가 실패하면 세션은 닫힌 채 남고, 폰의 다음 요청(-32002)이 다시 연다.
        if let Err(error) = self.load(sess, true).get().await {
            self.log(&format!("loading {session_id} again after releasing its turn failed: {}", error.message));
        }
        Ok(())
    }

    /// 멈춤을 기다리지 않고 `release_turn`이 필요한 턴을 알아챈다. TUI 턴 뒤에 들어간 폰 프롬프트가 기다리는 동안
    /// `stuck_turn_check_ms`마다 호스트에 묻고, 그 사이 업데이트 없이 두 번 잇달아 쉬고 있으면 푼다. 폰 자신의 턴은 멈춤에
    /// 맡긴다(그 실행과 함께 끝난다, 측정). `hub.ts:1440-1462`.
    pub(super) fn watch_stuck_turn(&self, sess: &Sess) {
        let (token, seq) = {
            let mut s = sess.borrow_mut();
            if !s.running || !s.turn_behind_host || !s.loaded || s.releasing.is_some() {
                return;
            }
            let seq = s.seq;
            let Some(check) = s.stuck_check.as_mut().filter(|check| !check.asking) else { return };
            if now_ms().saturating_sub(check.at) < self.inner.options.stuck_turn_check_ms {
                return;
            }
            check.asking = true;
            (check.token, seq)
        };
        let (hub, sess) = (self.clone(), sess.clone());
        spawn_local(async move {
            let host = hub.host_state(&sess).await;
            let release = {
                let mut s = sess.borrow_mut();
                let now_seq = s.seq;
                // 그 사이 턴이 끝났으면(다른 턴의 검사가 됐으면) 원본처럼 옛 검사만 고치고 그친다.
                let Some(check) = s.stuck_check.as_mut().filter(|check| check.token == token) else { return };
                check.asking = false;
                check.at = now_ms();
                if !host.is_some_and(|host| host.terminal && host.idle) || now_seq != seq {
                    check.idle_seq = None;
                    false
                } else if check.idle_seq != Some(seq) {
                    check.idle_seq = Some(seq);
                    false
                } else {
                    true
                }
            };
            if release
                && let Err(error) = hub.release_turn(&sess).get().await {
                    let session_id = sess.borrow().session_id.clone();
                    hub.log(&format!("releasing a turn of {session_id} failed: {}", error.message));
                }
        });
    }

    // ── 끼어들기 ─────────────────────────────────────────────────────────────

    /// 폰의 "끼어들기": 바쁜 턴에서 아직 기다리는 steer가 있을 때(TUI에서 대기 steer를 두고 Esc를 누르는 것) 턴을 지금
    /// 멈추고 기다리던 steer로 새 턴을 시작한다. gjc 자신의 대기열(`queue.messages.list`)이 기준이다: 모델이 이미 가져간
    /// steer는 거기서 빠졌으므로 두 번 보내지 않는다.
    ///
    /// 측정(gjc dev 2026-10-23, 스트리밍 중 대기 steer): `session/cancel`은 약 0.1초에 턴을 `cancelled`로 끝내고 대기열에서
    /// steer를 버리며, 새 `session/prompt`가 한 번 답한다. 턴이 취소보다 먼저 자기 단계 경계에 닿으면 gjc가 steer를 모델에
    /// 넘기고, 그 steer는 버려진 것과 같은 모양으로 대기열에서 빠진다: 취소 뒤 사용자 메시지로 나타난 steer는 전달된 것이라
    /// 다시 보내지 않는다.
    ///
    /// 이 브리지가 시작하지 않은 턴(TUI에서 친 것)은 여기서 멈출 수 없다(gjc는 클라이언트가 자기 것인 실행만 멈추게 한다).
    /// 그런 턴 도중에 들어간 브리지의 프롬프트도 같다: `session/cancel`은 TUI 턴을 두고 대기 프롬프트만 지워
    /// "Prompt submission failed."로 실패시킨다(2026-11-06 pve3, gjc 0.19.3: 폰의 사진+글이 그렇게 사라졌다). 둘 다 거절한다.
    /// `hub.ts:1492-1519`.
    pub async fn interrupt(&self, session_id: &str) -> RpcResult {
        let sess = self.loaded_session(session_id)?;
        let steers = self.queued_steers(session_id).await?;
        if steers.is_empty() {
            return Err(no_pending_steer());
        }
        let mark = {
            let mut s = sess.borrow_mut();
            let own_prompt_queued = s.running && (s.turn_behind_host || s.turn_attachment_text.as_ref().is_some_and(|text| steers.iter().any(|steer| steer.text.trim() == text)));
            if !s.running && s.host_running {
                return Err(RpcError::with_data(-32004, "터미널에서 시작한 턴은 앱에서 멈출 수 없습니다. 지시는 대기열에 있고 턴의 다음 단계에서 전달됩니다.", json!({"code": "host_turn"})));
            }
            if own_prompt_queued {
                return Err(RpcError::with_data(
                    -32004,
                    "보낸 메시지가 터미널에서 시작한 턴 뒤에서 기다리고 있어 끼어들 수 없습니다. 메시지는 첨부와 함께 그 턴에 전달됩니다.",
                    json!({"code": "host_turn"}),
                ));
            }
            if s.interrupting {
                return Err(RpcError::new(-32003, "끼어들기가 이미 진행 중입니다."));
            }
            s.interrupting = true;
            s.seq
        };
        let outcome = self.interrupt_and_resend(&sess, &steers, mark).await;
        sess.borrow_mut().interrupting = false;
        outcome
    }

    /// `hub.ts:1521-1546`.
    async fn interrupt_and_resend(&self, sess: &Sess, steers: &[QueuedMessage], mark: u64) -> RpcResult {
        let session_id = sess.borrow().session_id.clone();
        if sess.borrow().is_active() {
            self.cancel_turn(&session_id).await?;
            if !self.settled(sess, INTERRUPT_SETTLE_TIMEOUT_MS).await {
                return Err(RpcError::new(-32004, "진행 중인 턴이 중단되지 않았습니다. 잠시 후 다시 시도하세요."));
            }
        }
        // gjc가 취소를 넘겨 steer를 간직했다면 새 턴에도 다시 들어간다. 빼 둔다.
        for left in self.queued_steers(&session_id).await? {
            if steers.iter().any(|steer| steer.id == left.id) {
                self.sdk(SdkCall { session_id: &session_id, kind: "control", op: "queue.message.remove", input: Some(json!({"id": left.id})), confirm: false, internal: false }).await?;
            }
        }
        let delivered: Vec<String> = sess
            .borrow()
            .buffer
            .iter()
            .filter(|entry| entry.seq > mark)
            .filter_map(|entry| serde_json::from_str::<Value>(&entry.text).ok())
            .filter(|update| update.get("sessionUpdate").and_then(Value::as_str) == Some("user_message_chunk"))
            .filter_map(|update| update.get("content").and_then(|content| content.get("text")).and_then(Value::as_str).map(str::to_string))
            .collect();
        let delivered = delivered.join("\n");
        let waiting: Vec<&str> = steers.iter().map(|steer| steer.text.as_str()).filter(|text| !delivered.contains(text)).collect();
        if waiting.is_empty() {
            return Err(no_pending_steer());
        }
        let text = waiting.join("\n\n");
        self.prompt(&session_id, &json!([{"type": "text", "text": text}]), true).await?;
        Ok(json!({"accepted": true, "text": text}))
    }

    /// `hub.ts:1548-1551`.
    async fn queued_steers(&self, session_id: &str) -> RpcResult<Vec<QueuedMessage>> {
        let result = self.sdk(SdkCall { session_id, kind: "query", op: "queue.messages.list", input: None, confirm: false, internal: false }).await?;
        Ok(queued_messages(&result).into_iter().filter(|message| message.mode == "steer" && !message.text.is_empty()).collect())
    }

    /// 브리지 자신의 턴이 끝나고 gjc의 단계가 쉬게 되기를(호스트에서 시작한 턴) 기다린다. `hub.ts:1554-1565`.
    async fn settled(&self, sess: &Sess, timeout_ms: u64) -> bool {
        let deadline = now_ms() + timeout_ms;
        let turn = {
            let s = sess.borrow();
            if s.running { s.turn.as_ref().map(|turn| turn.done.clone()) } else { None }
        };
        if let Some(done) = turn
            && tokio::time::timeout(Duration::from_millis(timeout_ms), done.get()).await.is_err() {
                return false;
            }
        while sess.borrow().is_active() {
            if now_ms() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }

    // ── 역할 모델 ────────────────────────────────────────────────────────────

    /// 역할별 모델 지정. gjc의 `/model`이 쓰는 대로다: 메인 에이전트는 `modelRoles.<role>`, 서브에이전트는
    /// `task.agentModelOverrides.<role>`. 값은 gjc 모델 선택자(`provider/model[:thinking]`). 에이전트의 전역 config.yml에서
    /// 읽는다(ACP에는 설정 조회가 없다). `hub.ts:1610-1620`.
    pub fn model_roles(&self) -> RpcResult {
        let config = read_agent_config(Path::new(&self.inner.options.agent_dir))?;
        let roles: Vec<Value> = MODEL_ROLE_TARGETS
            .iter()
            .map(|(id, name, settings_path)| {
                let mut role = Map::new();
                role.insert("id".into(), json!(id));
                role.insert("name".into(), json!(name));
                if let Some(value) = role_table(&config, settings_path).and_then(|table| table.get(*id)).and_then(Value::as_str).filter(|value| !value.is_empty()) {
                    role.insert("value".into(), json!(value));
                }
                Value::Object(role)
            })
            .collect();
        let mut out = Map::new();
        out.insert("roles".into(), Value::Array(roles));
        if let Some(profile) = active_model_profile(&config) {
            out.insert("profile".into(), Value::String(profile));
        }
        Ok(Value::Object(out))
    }

    /// gjc 자신의 `config.patch`로 역할을 지정한다(config.yml에 저장되고 돌고 있는 gjc에 적용된다). `value`가 `null`이면
    /// 지정을 지워 gjc의 기본값으로 돌아간다. `value`가 없으면(`None`) 원본처럼 잘못된 선택자로 거절한다.
    ///
    /// gjc는 `config.patch`를 그것을 실은 세션의 턴이 끝날 때까지 기다리게 한다(바쁜 세션에서는 약 40초 뒤
    /// `uncertain_after_send`). 설정은 프로세스 전역이므로 쉬고 있는 열린 세션에 실어 보낸다. `hub.ts:1632-1660`.
    pub async fn set_model_role(&self, session_id: &str, role: Option<&Value>, value: Option<&Value>) -> RpcResult {
        let shown = |value: Option<&Value>| value.map_or_else(|| "undefined".to_string(), js_string);
        let Some((id, _, settings_path)) = role.and_then(Value::as_str).and_then(|role| MODEL_ROLE_TARGETS.iter().find(|(id, _, _)| *id == role)) else {
            return Err(RpcError::new(-32602, format!("unknown model role {}", shown(role))));
        };
        let wanted = match value {
            Some(Value::Null) => None,
            Some(Value::String(selector)) if is_model_selector(selector) => Some(selector.as_str()),
            other => return Err(RpcError::new(-32602, format!("invalid model selector {}", shown(other)))),
        };
        let config = read_agent_config(Path::new(&self.inner.options.agent_dir))?;
        // 모델 프로필이 켜져 있으면 gjc의 `/model`은 프로필에 쓰는데, config.patch는 거기 닿지 못한다.
        // 전역에 쓰면 프로필의 지정에 가려 아무 일도 일어나지 않는다.
        if let Some(profile) = active_model_profile(&config) {
            return Err(RpcError::with_data(-32020, format!("모델 프로필 '{profile}'이 켜져 있어 역할 모델은 호스트의 /model에서 바꿔야 합니다."), json!({"code": "profile_active"})));
        }
        let mut current = role_table(&config, settings_path).cloned().unwrap_or_default();
        match wanted {
            Some(selector) => {
                current.insert((*id).to_string(), Value::String(selector.to_string()));
            }
            None => {
                current.shift_remove(*id);
            }
        }
        let carrier = self.idle_carrier(session_id)?;
        let mut patch = Map::new();
        patch.insert((*settings_path).to_string(), Value::Object(current));
        self.sdk(SdkCall { session_id: &carrier, kind: "control", op: "config.patch", input: Some(json!({"patch": patch})), confirm: false, internal: true }).await?;
        // gjc는 미뤄 둔 저장이 config.yml에 닿기 전에 config.patch에 답한다(측정: 다음 읽기에 옛 값이 있었다).
        // 쓰기를 기다려, 답과 다음 set_model_role의 병합 바탕에 이 변경이 들게 한다.
        let deadline = now_ms() + CONFIG_FLUSH_TIMEOUT_MS;
        loop {
            let roles = self.model_roles()?;
            let saved = roles.get("roles").and_then(Value::as_array).and_then(|roles| roles.iter().find(|role| role.get("id").and_then(Value::as_str) == Some(*id))).and_then(|role| role.get("value")).and_then(Value::as_str);
            if saved == wanted {
                return Ok(roles);
            }
            if now_ms() > deadline {
                return Err(RpcError::with_data(-32020, "gjc가 설정을 받았지만 config.yml에 아직 저장하지 않았습니다. 잠시 후 다시 확인하세요.", json!({"code": "config_not_flushed"})));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// 요청한 세션이 쉬고 있으면 그것, 아니면 열려 있고 쉬는 다른 세션. 모두 바쁘면 바로 실패한다. `hub.ts:1663-1673`.
    fn idle_carrier(&self, session_id: &str) -> RpcResult<String> {
        let own = self.loaded_session(session_id)?;
        if !own.borrow().is_active() {
            return Ok(session_id.to_string());
        }
        for sess in self.sessions() {
            let s = sess.borrow();
            if s.loaded && !s.is_active() {
                return Ok(s.session_id.clone());
            }
        }
        Err(RpcError::with_data(-32020, "gjc가 작업 중이라 지금은 역할 모델을 바꿀 수 없습니다. 턴이 끝난 뒤 다시 시도하세요.", json!({"code": "session_busy"})))
    }
}

/// `ask.answer`의 실패 가운데 `stale_request`는 실패로 치지 않는다.
trait FilterStale {
    fn filter_stale(self) -> Result<(), RpcError>;
}

impl FilterStale for RpcResult {
    fn filter_stale(self) -> Result<(), RpcError> {
        match self {
            Ok(_) => Ok(()),
            Err(error) if error.acp && error.kind() == Some("stale_request") => Ok(()),
            Err(error) => Err(error),
        }
    }
}
