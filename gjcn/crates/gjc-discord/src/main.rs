//! `gjc-discord`: gjc 세션과 디스코드 개인 DM을 잇는다.
//!
//! 원본 gjc는 고치지 않는다. 세션 호스트의 endpoint 파일(`<cwd>/.gjc/state/sdk/<sessionId>.json`)을 읽어 클라이언트로 붙는다.
//!
//! DM은 사람과 대화하는 창이다. 거기에는 사용자가 DM으로 시작한 턴의 최종 답, 세션의 질문, 명령에 대한 답만 보낸다.
//! 연결 상태, 터미널에서 시작한 턴, 전송 실패 같은 운영 기록은 표준 오류(로그 콘솔)에만 남긴다.
//! 도구 실행과 중간 글은 세션 스트림을 받을 때(`--feed stream`)만 로그에 남는다. 기본은 스트림을 받지 않는다(TUI에 부담을 주지 않으려고).
//!
//! - 허용한 사용자 한 명만 쓴다. DM 글은 `turn.prompt`로 세션에 넣는다.
//! - DM에 붙어 온 이미지(PNG·JPEG·WebP·GIF)는 글과 함께 세션에 넣는다. 그 밖의 파일은 저장하고 경로를 글에 적는다([`gjc_bridge::image`]).
//!   첨부는 디스코드 CDN 주소에서만 받는다([`rest::Rest::download`]).
//! - 답에 `![설명](경로)`로 적힌 작업 폴더 안의 파일과 그 턴에 도구가 돌려준 이미지를 DM에 붙여 보낸다([`gjc_bridge::outgoing`]). 한 개에 20 MiB까지.
//! - 그 턴의 최종 assistant 글을 DM으로 보낸다(2000자 단위로 나눔). `--all-turns`를 주면 터미널에서 시작한 턴의 답과 질문도 보낸다.
//! - 세션이 질문(ask)을 띄우면 임베드와 버튼으로 보여 준다. 버튼을 누르거나 DM에 번호·글로 답하면 `ask.answer`로 넣는다.
//! - 슬래시 명령: `/status` `/model` `/effort` `/skills` `/skill` `/usage` `/todo` `/diff` `/last` `/jobs` `/export` `/rename` `/btw` `/goal` `/approve` `/plan` `/retry` `/stop` `/compact` `/clear` `/cd` `/new` `/resume` `/exit`.
//!   `/new`·`/resume`·`/exit`는 세션 호스트가 받지 않는 일이라 이 add-on이 tmux 창에서 gjc를 직접 띄우고 끝낸다([`launch`]).
//!   `/cd`는 이 add-on이 보는 작업 폴더를 옮긴다(`gjc_bridge::folder`). 옮긴 폴더는 적어 두어 다시 띄워도 거기서 이어 간다.
//!
//! - 듣지 못한 동안(다시 띄우는 사이, 게이트웨이가 끊겨 이어받지 못한 사이) 온 DM은 붙을 때 REST로 물어 넘긴다([`seen`]).
//!   온 지 10분이 넘은 것은 넘기지 않고 몇 개였는지 알린다([`gjc_bridge::late`]).
//!
//! 설정은 환경 변수나 설정 파일(`KEY=VALUE` 줄, 기본 `~/.config/gjc-discord/env`)에서 읽는다. 토큰은 명령줄 인자로 받지 않는다.
//!
//! 세션과 명령의 동작은 `gjc-bridge`에 있고(텔레그램과 공유), 여기에는 디스코드 연결과 그리기만 있다.
//!
//! 미구현: 서버 채널. 그 밖의 미구현 목록은 [`gjc_bridge::engine`]에 있다.

mod gateway;
mod render;
mod rest;
mod seen;

use gjc_bridge::card::{Card, Tone};
use gjc_bridge::commands;
use gjc_bridge::config::{self, Options, Settings};
use gjc_bridge::engine::{Bridge, Chat, Setup, Signal};
use gjc_bridge::outbox::Outbox;
use gjc_bridge::outgoing::{self, Outgoing};
use gjc_bridge::folder::Memo;
use gjc_bridge::{late, log, text};
use render::{Interaction, Kind};
use serde_json::{Value, json};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

const USAGE_HEAD: &str = "사용법: gjc-discord [--cwd DIR] [--session ID] [--env FILE] [--all-turns] [--feed ring|stream]\n\n";
const USAGE_TAIL: &str = "\n\n설정 파일 기본 위치: ~/.config/gjc-discord/env\n설정 키: DISCORD_BOT_TOKEN, DISCORD_USER_ID (필수)\n         GJC_PROGRESS_SECS (긴 턴의 진행 카드를 올리고 고치는 간격, 초. 기본 60, 0이면 올리지 않음)";

enum Incoming {
    Gateway(gateway::Event),
    Bridge(Signal<Dm>),
    /// 듣지 못한 동안 온 메시지를 물은 결과.
    Missed(Result<Vec<Value>, String>),
}

/// 못 받은 DM을 묻는 쪽 수의 상한. 봇이 쓴 글도 세므로 넉넉히 둔다(100개씩).
const MISSED_PAGES: usize = 20;

/// 마지막으로 본 메시지 뒤에 온 것을 끝까지 받는다. 기록이 없으면 가장 최근 것 하나만 받는다(거기서부터 보려고).
fn fetch_missed(rest: &rest::Rest, channel: &str, last: Option<u64>) -> Result<Vec<Value>, String> {
    let Some(mut after) = last else { return rest.messages_after(channel, None) };
    let mut all = Vec::new();
    for _ in 0..MISSED_PAGES {
        let page = rest.messages_after(channel, Some(after))?;
        let full = page.len() >= rest::PAGE;
        let newest = page.iter().filter_map(|m| m.get("id").and_then(Value::as_str)?.parse::<u64>().ok()).max();
        all.extend(page);
        match newest {
            Some(id) if full && id > after => after = id,
            _ => break,
        }
    }
    Ok(all)
}

/// 게이트웨이로 온 DM과, 듣지 못한 동안 온 DM을 한 줄로 세운다.
struct Inbox {
    seen: seen::Seen,
    /// 못 받은 것을 묻는 중인지. 그동안 게이트웨이로 온 DM은 `held`에 두었다가 못 받은 것 뒤에 넘긴다(보낸 순서를 지키려고).
    asking: bool,
    held: Vec<gateway::Inbound>,
}

impl Inbox {
    /// 게이트웨이에 붙었다: 못 받은 DM을 뒤에서 묻는다. 답은 [`Incoming::Missed`]로 온다.
    fn on_ready(&mut self, bridge: &Bridge<Dm>, tx: &mpsc::Sender<Incoming>) {
        if self.asking {
            return;
        }
        self.asking = true;
        let (rest, channel, last, tx) = (bridge.chat().rest.clone(), bridge.chat().channel.clone(), self.seen.last(), tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Incoming::Missed(fetch_missed(&rest, &channel, last)));
        });
    }

    fn on_message(&mut self, bridge: &mut Bridge<Dm>, bot_id: &str, user_id: &str, m: gateway::Inbound) {
        if self.asking {
            self.held.push(m);
        } else if self.seen.first_time(&m.message_id) {
            on_dm(bridge, bot_id, user_id, &m);
        }
    }

    fn on_missed(&mut self, bridge: &mut Bridge<Dm>, bot_id: &str, user_id: &str, fetched: Result<Vec<Value>, String>) {
        self.asking = false;
        match fetched {
            Err(e) => log("오류", &format!("듣지 못한 동안 온 DM을 확인하지 못했습니다: {e}")),
            // 기록이 없었다: 지난 글은 넘기지 않고 여기서부터 본다.
            Ok(messages) if self.seen.last().is_none() => {
                if let Some(newest) = seen::sort_missed(&messages, user_id, late::now_ms()).newest {
                    self.seen.reached(newest);
                }
            }
            Ok(messages) => {
                let missed = seen::sort_missed(&messages, user_id, late::now_ms());
                let fresh: Vec<_> = missed.deliver.into_iter().filter(|m| self.seen.first_time(&m.message_id)).collect();
                if !fresh.is_empty() || missed.late > 0 {
                    log("받음", &format!("듣지 못한 동안 온 DM {}개를 넘깁니다(오래돼서 넘기지 않는 것 {}개)", fresh.len(), missed.late));
                }
                for m in &fresh {
                    on_dm(bridge, bot_id, user_id, m);
                }
                if let Some(newest) = missed.newest {
                    self.seen.reached(newest);
                }
                if missed.late > 0
                    && let Err(e) = bridge.chat().send_text(&late::notice(missed.late))
                {
                    log("오류", &format!("전송 실패: {e}"));
                }
            }
        }
        for m in std::mem::take(&mut self.held) {
            if self.seen.first_time(&m.message_id) {
                on_dm(bridge, bot_id, user_id, &m);
            }
        }
    }
}

/// 허용한 사용자와의 DM 채널.
///
/// 대화 창에 올리는 글과 카드는 보내기 줄([`Outbox`])로 내보낸다. 속도 제한(429)에 걸려 몇 초씩 기다려도 본 루프는 막히지 않는다.
/// 인터랙션 응답은 3초 안에 가야 하고 속도 제한도 따로라서 줄을 거치지 않고 바로 보낸다.
struct Dm {
    rest: Arc<rest::Rest>,
    channel: String,
    app_id: String,
    outbox: Outbox,
}

const OUTBOX_GONE: &str = "보내기 줄이 끝났습니다";

impl Dm {
    /// 인터랙션에 바로 답한다. 콜백 종류: 4 = 새 메시지, 5 = 나중에 답함, 6 = 원래 메시지를 둔 채 나중에 고침, 7 = 컴포넌트가 달린 메시지 고치기, 8 = 자동 완성.
    fn callback(&self, i: &Interaction, body: &Value) {
        if let Err(e) = self.rest.interaction_respond(&i.id, &i.token, body) {
            log("오류", &e);
        }
    }
}

impl Chat for Dm {
    type Origin = Interaction;

    fn text_limit(&self) -> usize {
        text::MESSAGE_LIMIT
    }

    fn send_text(&self, text: &str) -> Result<(), String> {
        let (rest, channel, text) = (self.rest.clone(), self.channel.clone(), text.to_string());
        let queued = self.outbox.push(move || {
            if let Err(e) = rest.send(&channel, &text) {
                log("오류", &format!("전송 실패: {e}"));
            }
        });
        if queued { Ok(()) } else { Err(OUTBOX_GONE.to_string()) }
    }

    /// 새 메시지 id가 있어야 해서 올라갈 때까지 기다린다. 앞서 넣은 글이 다 나간 뒤에 올라간다.
    fn post_card(&self, card: &Card) -> Result<String, String> {
        let (rest, channel, body) = (self.rest.clone(), self.channel.clone(), render::message(card));
        self.outbox.call(move || rest.send_body(&channel, &body)).unwrap_or_else(|| Err(OUTBOX_GONE.to_string()))
    }

    fn revise_card(&self, message_id: &str, card: &Card) -> Result<(), String> {
        let (rest, channel, id, body) = (self.rest.clone(), self.channel.clone(), message_id.to_string(), render::message(card));
        let queued = self.outbox.push(move || {
            if let Err(e) = rest.edit_message(&channel, &id, &body) {
                log("오류", &format!("메시지를 고치지 못했습니다: {e}"));
            }
        });
        if queued { Ok(()) } else { Err(OUTBOX_GONE.to_string()) }
    }

    fn typing(&self) {
        let (rest, channel) = (self.rest.clone(), self.channel.clone());
        self.outbox.push(move || {
            let _ = rest.typing(&channel);
        });
    }

    fn reply(&self, to: &Interaction, card: &Card) {
        self.callback(to, &json!({"type": 4, "data": render::message(card)}));
    }

    fn update(&self, to: &Interaction, card: &Card) {
        self.callback(to, &json!({"type": 7, "data": render::message(card)}));
    }

    fn defer(&self, to: &Interaction, button: bool) {
        self.callback(to, &json!({"type": if button { 6 } else { 5 }}));
    }

    fn finish(&self, to: &Interaction, card: &Card) {
        if let Err(e) = self.rest.interaction_edit(&self.app_id, &to.token, &render::message(card)) {
            log("오류", &e);
        }
    }

    fn file_limit(&self) -> u64 {
        rest::FILE_LIMIT
    }

    /// 메시지 하나에 담을 수 있는 만큼씩 묶어 올린다. 앞서 넣은 글이 다 나간 뒤에 올라간다.
    fn send_files(&self, files: Vec<Outgoing>) -> Result<(), String> {
        let (rest, channel) = (self.rest.clone(), self.channel.clone());
        let queued = self.outbox.push(move || {
            for batch in outgoing::batches(files, rest::FILES_PER_MESSAGE, rest::FILE_LIMIT) {
                if let Err(e) = rest.send_files(&channel, &batch) {
                    log("오류", &format!("파일 전송 실패: {e}"));
                    let names = batch.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(", ");
                    if let Err(e) = rest.send(&channel, &text::preview(&format!("파일을 올리지 못했습니다: {names}"), 1500)) {
                        log("오류", &format!("전송 실패: {e}"));
                    }
                }
            }
        });
        if queued { Ok(()) } else { Err(OUTBOX_GONE.to_string()) }
    }
}

/// 받은 DM: 허용한 사용자의, 그 사용자와의 DM 채널 글만 넘긴다.
fn on_dm(bridge: &mut Bridge<Dm>, bot_id: &str, user_id: &str, m: &gateway::Inbound) {
    if m.author_id == bot_id {
        return;
    }
    if m.author_id != user_id || m.channel_id != bridge.chat().channel {
        log("무시", &format!("허용하지 않은 사용자 {}의 DM", m.author_id));
        return;
    }
    bridge.on_text(&m.message_id, &m.content, m.attachments.clone());
}

fn on_interaction(bridge: &mut Bridge<Dm>, user_id: &str, d: &Value) {
    let Some(i) = render::parse(d) else { return };
    if i.user_id != user_id {
        log("무시", &format!("허용하지 않은 사용자 {}의 명령", i.user_id));
        // 64 = 보낸 사람에게만 보인다.
        bridge.chat().callback(&i, &json!({"type": 4, "data": {"content": "이 봇은 주인만 쓸 수 있습니다.", "flags": 64}}));
        return;
    }
    match &i.kind {
        // 자동 완성은 3초 안에 답해야 하고 미룰 수 없다. 엔진은 받아 둔 목록으로만 답한다.
        Kind::Autocomplete { command, option, typed } => {
            let body = render::choices(&bridge.suggest(command, option, typed));
            bridge.chat().callback(&i, &body);
        }
        Kind::Command(command) => {
            let (id, command) = (i.id.clone(), command.clone());
            bridge.on_command(i, &id, command);
        }
        Kind::Component { custom_id, values } => {
            let (id, custom_id, values) = (i.id.clone(), custom_id.clone(), values.clone());
            bridge.on_button(i, &id, &custom_id, &values);
        }
        Kind::Unknown => bridge.chat().reply(&i, &commands::note("모르는 명령", "이 명령은 처리할 수 없습니다.", Tone::Bad)),
    }
}

fn run(options: &Options) -> Result<(), String> {
    let settings = Settings::load(options.env_file.as_deref(), "gjc-discord")?;
    let token = settings.required("DISCORD_BOT_TOKEN")?;
    let user_id = settings.required("DISCORD_USER_ID")?;
    // 디스코드 API 주소는 시험에서 가짜 서버를 가리킬 때만 바꾼다.
    let api_base = settings.get("DISCORD_API_BASE").unwrap_or_else(|| rest::API.to_string());
    let base = std::fs::canonicalize(&options.cwd).map_err(|e| format!("{}: {e}", options.cwd.display()))?;
    // `/cd`로 옮겨 둔 폴더가 있으면 거기서 이어 간다.
    let memo = gjc_bridge::files::state_dir("discord").map(|dir| Memo { file: dir.join("folder.json"), base: base.clone() });
    let cwd = match memo.as_ref().and_then(Memo::load) {
        Some(moved) if moved != base => {
            log("시작", &format!("/cd로 옮겨 둔 폴더에서 이어 갑니다(--cwd는 {})", base.display()));
            moved
        }
        _ => base,
    };

    let rest = rest::Rest::new(&token, &api_base);
    let bot_id = rest.bot_user_id()?;
    let app_id = rest.application_id()?;
    let channel = rest.dm_channel(&user_id)?;
    let gateway_url = rest.gateway_url()?;
    log("시작", &format!("작업 폴더 {}, DM 채널 {channel}, {}, {}", cwd.display(), if options.all_turns { "모든 턴 전달" } else { "DM으로 시작한 턴만 전달" }, options.feed.label()));
    match rest.put_commands(&app_id, &render::definitions()) {
        Ok(n) => log("시작", &format!("슬래시 명령 {n}개 등록")),
        Err(e) => log("오류", &format!("슬래시 명령을 등록하지 못했습니다: {e}")),
    }
    let paths = gjc_session::Paths::from_env().map_err(|e| log("오류", &format!("세션 저장 위치를 알 수 없어 /resume 목록이 비어 있습니다: {e}"))).ok();

    let (tx, rx) = mpsc::channel::<Incoming>();
    {
        let (gtx, grx) = mpsc::channel::<gateway::Event>();
        std::thread::spawn(move || gateway::run(&gateway_url, &token, &gtx));
        let tx = tx.clone();
        std::thread::spawn(move || {
            for event in grx {
                if tx.send(Incoming::Gateway(event)).is_err() {
                    return;
                }
            }
        });
    }

    let emit = {
        let tx = tx.clone();
        Arc::new(move |signal| tx.send(Incoming::Bridge(signal)).is_ok())
    };
    let rest = Arc::new(rest);
    let fetch = {
        let rest = rest.clone();
        Arc::new(move |file: &gjc_bridge::image::Attachment| rest.download(&file.source))
    };
    let setup = Setup { cwd, memo, all_turns: options.all_turns, feed: options.feed, paths, launcher: settings.launcher("gjc-discord", outgoing::hint("Discord", rest::FILE_LIMIT)), emit, origin: "discord", fetch, files_dir: gjc_bridge::files::default_dir("discord"), progress_every: settings.progress_every()?, close_review: gjc_bridge::engine::terminal_review_closer() };
    let mut bridge = Bridge::new(Dm { rest, channel, app_id, outbox: Outbox::new() }, setup);
    bridge.start(options.session.as_deref());
    // DM 채널마다 따로 적는다(봇이나 사용자를 바꾸면 채널이 달라진다).
    let mut inbox = Inbox { seen: seen::Seen::open(gjc_bridge::files::state_dir("discord").map(|dir| dir.join(format!("last-dm-{}", bridge.chat().channel)))), asking: false, held: Vec::new() };

    loop {
        bridge.tick();
        let incoming = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(i) => i,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err("내부 스레드가 끝났습니다".to_string()),
        };
        match incoming {
            Incoming::Gateway(gateway::Event::Fatal(message)) => return Err(message),
            Incoming::Gateway(gateway::Event::Ready { resumed }) => {
                log("연결", if resumed { "디스코드 게이트웨이(끊겼던 연결을 이어받음)" } else { "디스코드 게이트웨이" });
                inbox.on_ready(&bridge, &tx);
            }
            Incoming::Gateway(gateway::Event::Dropped { why, resume }) => log("끊김", &format!("디스코드 게이트웨이: {why}. {}", if resume { "이어받습니다" } else { "새로 붙습니다" })),
            Incoming::Gateway(gateway::Event::Message(m)) => inbox.on_message(&mut bridge, &bot_id, &user_id, m),
            Incoming::Missed(fetched) => inbox.on_missed(&mut bridge, &bot_id, &user_id, fetched),
            Incoming::Gateway(gateway::Event::Interaction(d)) => on_interaction(&mut bridge, &user_id, &d),
            Incoming::Bridge(signal) => bridge.on_signal(signal),
        }
    }
}

fn main() -> ExitCode {
    let usage = format!("{USAGE_HEAD}{}{USAGE_TAIL}", config::ARGS_HELP);
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{usage}");
        return ExitCode::SUCCESS;
    }
    let options = match config::parse_args(&args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("gjc-discord: {e}\n\n{usage}");
            return ExitCode::from(2);
        }
    };
    match run(&options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            log("오류", &e);
            ExitCode::FAILURE
        }
    }
}
