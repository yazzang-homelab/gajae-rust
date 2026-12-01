//! `gjc-telegram`: gjc 세션과 텔레그램 개인 대화를 잇는다.
//!
//! 원본 gjc는 고치지 않는다. 세션 호스트의 endpoint 파일(`<cwd>/.gjc/state/sdk/<sessionId>.json`)을 읽어 클라이언트로 붙는다.
//! 세션과 명령의 동작은 `gjc-bridge`에 있고(디스코드와 공유), 여기에는 텔레그램 연결과 그리기만 있다.
//!
//! - 허용한 사용자 한 명과의 개인 대화만 받는다. 글은 세션에 넣고, 그 턴의 최종 답을 돌려준다(4096자 단위로 나눔).
//! - 명령은 글로 받는다: `/status`, `/model [이름]`, `/effort [값]`, `/skills`, `/skill 이름 [글]`, `/retry`, `/stop`, `/compact`, `/clear`, `/cd [폴더]`, `/new`, `/resume [세션]`, `/exit`.
//!   이 목록에 없는 `/…`(예: `/skill:이름`)는 세션에 그대로 넘긴다.
//! - 고르는 것(모델, 추론 강도, 스킬, 세션, 질문의 선택지, 확인)은 메시지 아래 버튼으로 보여 준다.
//!
//! 새 소식은 `getUpdates` 긴 대기로 받는다. 같은 봇 토큰을 다른 프로그램이 `getUpdates`로 읽고 있으면 텔레그램이 409로 거절하므로,
//! 이 add-on 전용 봇을 쓴다(원본의 텔레그램 알림 데몬과 봇을 같이 쓸 수 없다).
//!
//! 설정은 환경 변수나 설정 파일(`KEY=VALUE` 줄, 기본 `~/.config/gjc-telegram/env`)에서 읽는다. 토큰은 명령줄 인자로 받지 않는다.
//!
//! 사진·이미지 파일은 글(캡션)과 함께 세션에 넣고, 그 밖의 파일(문서·음성·영상 등)은 저장한 뒤 경로를 글에 적는다([`gjc_bridge::image`]).
//! 텔레그램 Bot API는 20 MB까지만 내려받게 해 준다. 여러 장을 한 번에 보내면 텔레그램은 한 장씩 메시지 여러 통으로
//! 나눠 보내므로, 같은 묶음(`media_group_id`)을 잠깐([`ALBUM_WAIT`]) 모았다가 한 통으로 넘긴다. 그 시간이 지난 뒤에 도착한 장은
//! 따로 온 글로 다룬다(앞 장으로 턴이 이미 시작됐으면 "작업 중" 안내를 받는다).
//!
//! 답에 `![설명](경로)`로 적힌 작업 폴더 안의 파일과 그 턴에 도구가 돌려준 이미지를 대화에 올린다([`gjc_bridge::outgoing`]).
//! JPEG·PNG는 사진으로, 그 밖의 것은 파일로 올린다. 한 개에 50 MB까지.
//!
//! 꺼져 있던 동안 온 글은 텔레그램이 보관했다가 다시 붙을 때 준다. 온 지 10분이 넘은 글은 세션에 넘기지 않고 몇 개였는지 알린다([`gjc_bridge::late`]).
//! 버튼 누름에는 누른 시각이 없어서 그대로 처리한다.
//!
//! 미구현: 그룹 대화와 주제(topic), 웹훅 수신. 그 밖의 미구현 목록은 [`gjc_bridge::engine`]에 있다.

mod api;
mod render;

use api::Api;
use gjc_bridge::card::{Card, Tone};
use gjc_bridge::commands;
use gjc_bridge::config::{self, Options, Settings};
use gjc_bridge::engine::{Bridge, Chat, Setup, Signal};
use gjc_bridge::folder::Memo;
use gjc_bridge::image::Attachment;
use gjc_bridge::{late, log};
use gjc_bridge::outbox::Outbox;
use gjc_bridge::outgoing::{self, Outgoing};
use render::Update;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

const USAGE_HEAD: &str = "사용법: gjc-telegram [--cwd DIR] [--session ID] [--env FILE] [--all-turns] [--feed ring|stream]\n\n";
const USAGE_TAIL: &str = "\n\n설정 파일 기본 위치: ~/.config/gjc-telegram/env\n설정 키: TELEGRAM_BOT_TOKEN, TELEGRAM_USER_ID (필수)\n         GJC_PROGRESS_SECS (긴 턴의 진행 카드를 올리고 고치는 간격, 초. 기본 60, 0이면 올리지 않음)";

/// 텔레그램 글 한 통의 한도(UTF-16 단위 4096)보다 조금 작게 잡는다. 엔진이 글을 나눌 때도 UTF-16 단위로 센다.
const TEXT_LIMIT: usize = 4000;
/// 줄여 둔 버튼 값을 기억하는 개수.
const ALIAS_LIMIT: usize = 2000;
const OUTBOX_GONE: &str = "보내기 줄이 끝났습니다";
/// 한 번에 보낸 여러 장의 다음 장을 기다리는 시간. 마지막 장이 온 뒤 이만큼 조용하면 모은 것을 넘긴다.
const ALBUM_WAIT: Duration = Duration::from_millis(700);

/// 모으는 중인 묶음(여러 장을 한 번에 보낸 것).
#[derive(Debug, PartialEq)]
struct Album {
    group: String,
    /// 첫 장의 메시지 id. 묶음 전체의 id로 쓴다.
    message_id: i64,
    /// 글(캡션). 텔레그램은 한 장에만 붙여 보낸다.
    text: String,
    files: Vec<Attachment>,
    due: Instant,
}

/// 글 한 통을 받았을 때 할 일을 정한다. 돌려주는 것은 지금 세션에 넘길 글들(차례대로)이다.
/// 묶음의 한 장이면 모으기만 하고, 다른 글이 오면 모으던 것을 먼저 넘긴다(차례를 지킨다).
fn collect(pending: &mut Option<Album>, now: Instant, message_id: i64, text: String, files: Vec<Attachment>, album: Option<String>) -> Vec<(i64, String, Vec<Attachment>)> {
    let mut out = Vec::new();
    match (album, pending.as_mut()) {
        (Some(group), Some(open)) if open.group == group => {
            open.files.extend(files);
            if open.text.is_empty() {
                open.text = text;
            }
            open.due = now + ALBUM_WAIT;
        }
        (album, _) => {
            out.extend(pending.take().map(|a| (a.message_id, a.text, a.files)));
            match album {
                Some(group) => *pending = Some(Album { group, message_id, text, files, due: now + ALBUM_WAIT }),
                None => out.push((message_id, text, files)),
            }
        }
    }
    out
}

enum Incoming {
    Update(serde_json::Value),
    /// 새 소식 받기가 복구할 수 없게 실패했다.
    Fatal(String),
    Bridge(Signal<Private>),
}

/// 64바이트를 넘는 버튼 값을 짧은 표식(`~번호`)으로 바꿔 기억한다. 다시 시작하면 잊는다.
struct Aliases {
    next: u64,
    known: VecDeque<(String, String)>,
}

impl Aliases {
    fn shorten(&mut self, full: &str) -> String {
        if let Some((token, _)) = self.known.iter().find(|(_, f)| f == full) {
            return token.clone();
        }
        self.next += 1;
        let token = format!("~{}", self.next);
        if self.known.len() >= ALIAS_LIMIT {
            self.known.pop_front();
        }
        self.known.push_back((token.clone(), full.to_string()));
        token
    }

    /// 버튼 값을 원래 값으로 되돌린다. 줄인 값인데 기억에 없으면 `None`.
    fn resolve(&self, data: &str) -> Option<String> {
        if !data.starts_with('~') {
            return Some(data.to_string());
        }
        self.known.iter().find(|(token, _)| token == data).map(|(_, full)| full.clone())
    }
}

/// 명령이나 버튼 누름 하나에 답을 돌려줄 곳.
struct Origin {
    /// 버튼 누름이면 그 콜백 id. 한 번만 답한다.
    callback: Option<String>,
    answered: Cell<bool>,
    /// 버튼 누름이면 그 버튼이 달린 메시지. 답은 이 메시지를 고쳐서 보여 준다.
    message_id: Option<i64>,
}

impl Origin {
    fn text() -> Origin {
        Origin { callback: None, answered: Cell::new(false), message_id: None }
    }

    fn button(callback_id: &str, message_id: i64) -> Origin {
        Origin { callback: Some(callback_id.to_string()), answered: Cell::new(false), message_id: Some(message_id) }
    }
}

/// 허용한 사용자와의 개인 대화.
///
/// 메시지 보내기·고치기는 보내기 줄([`Outbox`])로 내보낸다. 텔레그램이 속도 제한(429)으로 몇 초씩 기다리게 해도 본 루프는 막히지 않는다.
/// 버튼 누름에 대한 답(`answerCallbackQuery`)은 누른 사람의 "불러오는 중" 표시를 바로 꺼야 해서 줄을 거치지 않는다.
struct Private {
    api: Arc<Api>,
    chat: i64,
    aliases: RefCell<Aliases>,
    outbox: Outbox,
}

impl Private {
    fn body(&self, card: &Card) -> serde_json::Value {
        let mut aliases = self.aliases.borrow_mut();
        render::message(card, &mut |id| aliases.shorten(id))
    }

    /// 카드를 새 메시지로 보낸다(줄에 넣고 바로 돌아온다).
    fn send_card(&self, card: &Card) {
        let (api, chat, body) = (self.api.clone(), self.chat, self.body(card));
        self.outbox.push(move || {
            if let Err(e) = api.send(chat, &body) {
                log("오류", &e.to_string());
            }
        });
    }

    /// 보낸 메시지를 카드로 고친다(줄에 넣고 바로 돌아온다).
    fn edit_card(&self, message_id: i64, card: &Card) {
        let (api, chat, body) = (self.api.clone(), self.chat, self.body(card));
        self.outbox.push(move || {
            if let Err(e) = api.edit(chat, message_id, &body) {
                log("오류", &e.to_string());
            }
        });
    }

    /// 버튼 누름에 한 번만 답한다(누른 사람의 "불러오는 중" 표시를 끈다).
    fn answer(&self, to: &Origin, note: Option<&str>) {
        if let Some(id) = &to.callback
            && !to.answered.replace(true)
            && let Err(e) = self.api.answer_callback(id, note)
        {
            log("오류", &e.to_string());
        }
    }

    /// 고칠 메시지가 있으면 고치고, 없으면 새로 보낸다.
    fn put(&self, to: &Origin, card: &Card) {
        match to.message_id {
            Some(id) => self.edit_card(id, card),
            None => self.send_card(card),
        }
    }
}

impl Chat for Private {
    type Origin = Origin;

    fn text_limit(&self) -> usize {
        TEXT_LIMIT
    }

    fn send_text(&self, text: &str) -> Result<(), String> {
        let (api, chat, text) = (self.api.clone(), self.chat, text.to_string());
        let queued = self.outbox.push(move || {
            let sent = match api.send(chat, &render::text_body(&text)) {
                // 서식을 텔레그램이 받지 않으면 글자 그대로 보낸다.
                Err(e) if e.code == 400 => {
                    log("오류", &format!("서식 있는 글이 거절돼 그대로 보냅니다: {e}"));
                    api.send(chat, &render::plain_body(&text))
                }
                other => other,
            };
            if let Err(e) = sent {
                log("오류", &format!("전송 실패: {e}"));
            }
        });
        if queued { Ok(()) } else { Err(OUTBOX_GONE.to_string()) }
    }

    /// 새 메시지 id가 있어야 해서 올라갈 때까지 기다린다. 앞서 넣은 글이 다 나간 뒤에 올라간다.
    fn post_card(&self, card: &Card) -> Result<String, String> {
        let (api, chat, body) = (self.api.clone(), self.chat, self.body(card));
        match self.outbox.call(move || api.send(chat, &body)) {
            Some(sent) => sent.map(|id| id.to_string()).map_err(|e| e.to_string()),
            None => Err(OUTBOX_GONE.to_string()),
        }
    }

    fn revise_card(&self, message_id: &str, card: &Card) -> Result<(), String> {
        let id: i64 = message_id.parse().map_err(|_| format!("메시지 id가 수가 아닙니다: {message_id}"))?;
        self.edit_card(id, card);
        Ok(())
    }

    fn typing(&self) {
        let (api, chat) = (self.api.clone(), self.chat);
        self.outbox.push(move || {
            let _ = api.typing(chat);
        });
    }

    fn reply(&self, to: &Origin, card: &Card) {
        self.answer(to, None);
        self.send_card(card);
    }

    fn update(&self, to: &Origin, card: &Card) {
        self.answer(to, None);
        self.put(to, card);
    }

    fn defer(&self, to: &Origin, _button: bool) {
        // 버튼이면 누른 사람에게 잠깐 뜨는 알림으로, 글로 친 명령이면 "입력 중" 표시로 처리 중임을 알린다.
        match &to.callback {
            Some(_) => self.answer(to, Some("처리 중…")),
            None => self.typing(),
        }
    }

    fn finish(&self, to: &Origin, card: &Card) {
        self.put(to, card);
    }

    fn file_limit(&self) -> u64 {
        api::FILE_LIMIT
    }

    /// 한 개씩 올린다. 앞서 넣은 글이 다 나간 뒤에 올라간다.
    fn send_files(&self, files: Vec<Outgoing>) -> Result<(), String> {
        let (api, chat) = (self.api.clone(), self.chat);
        let queued = self.outbox.push(move || {
            for file in files {
                if let Err(e) = api.send_file(chat, &file) {
                    log("오류", &format!("파일 전송 실패: {e}"));
                    if let Err(e) = api.send(chat, &render::plain_body(&format!("파일을 올리지 못했습니다: {}", file.name))) {
                        log("오류", &format!("전송 실패: {e}"));
                    }
                }
            }
        });
        if queued { Ok(()) } else { Err(OUTBOX_GONE.to_string()) }
    }
}

/// 모으던 묶음을 세션에 넘긴다.
fn flush(bridge: &mut Bridge<Private>, pending: &mut Option<Album>) {
    if let Some(album) = pending.take() {
        bridge.on_text(&album.message_id.to_string(), &album.text, album.files);
    }
}

/// 오래돼서 세션에 넘기지 않은 글. 꺼져 있던 동안의 글은 한꺼번에 밀려 오므로, 잠잠해지면([`LATE_SETTLE`]) 한 번만 알린다.
struct Late {
    count: usize,
    at: Instant,
}

const LATE_SETTLE: Duration = Duration::from_secs(1);

/// 보낸 시각(`date`, 유닉스 초)이 [`late::WINDOW`]보다 오래됐는지.
fn too_old(sent: i64, now_ms: u64) -> bool {
    late::is_late(u64::try_from(sent).unwrap_or(0).saturating_mul(1000), now_ms)
}

fn on_update(bridge: &mut Bridge<Private>, pending: &mut Option<Album>, stale: &mut Option<Late>, user_id: i64, update: &serde_json::Value) {
    let Some((update_id, parsed)) = render::parse_update(update) else { return };
    match parsed {
        Update::Other => {}
        Update::Text { chat, from, .. } | Update::Button { chat, from, .. } if from != user_id || chat != bridge.chat().chat => {
            log("무시", &format!("허용하지 않은 사용자 {from}의 글"));
        }
        // 텔레그램은 받아 가지 않은 글을 24시간까지 두었다가 준다. 꺼져 있던 동안의 오래된 지시는 실행하지 않는다([`gjc_bridge::late`]).
        Update::Text { sent: Some(sent), .. } if too_old(sent, late::now_ms()) => {
            let count = stale.as_ref().map_or(0, |l| l.count) + 1;
            *stale = Some(Late { count, at: Instant::now() });
        }
        Update::Text { message_id, text: content, attachments, album, .. } => {
            let trimmed = content.trim();
            let head = trimmed.split_whitespace().next().unwrap_or_default();
            let name = head.split('@').next().unwrap_or(head);
            let command = if name == "/start" || name == "/help" { None } else { commands::parse_text(trimmed) };
            if name == "/start" || name == "/help" || command.is_some() {
                flush(bridge, pending);
            }
            if name == "/start" || name == "/help" {
                log("명령", "도움말");
                bridge.chat().reply(&Origin::text(), &commands::note("gjc", &render::help_text(), Tone::Info));
            } else if let Some(command) = command {
                bridge.on_command(Origin::text(), &update_id.to_string(), command);
            } else {
                for (message_id, text, files) in collect(pending, Instant::now(), message_id, content, attachments, album) {
                    bridge.on_text(&message_id.to_string(), &text, files);
                }
            }
        }
        Update::Button { callback_id, message_id, data, .. } => {
            flush(bridge, pending);
            let origin = Origin::button(&callback_id, message_id);
            let resolved = bridge.chat().aliases.borrow().resolve(&data);
            match resolved {
                Some(id) => bridge.on_button(origin, &update_id.to_string(), &id, &[]),
                None => {
                    log("명령", "만료된 버튼");
                    bridge.chat().update(&origin, &commands::note("만료된 버튼", "이 버튼은 더 이상 쓸 수 없습니다. 명령을 다시 실행하세요.", Tone::Muted));
                }
            }
        }
    }
}

/// 새 소식을 계속 받아 본 루프로 넘긴다. 일시적 실패는 쉬었다 다시 하고, 다른 프로그램과 겹치면(409) 알리고 끝낸다.
fn poll(api: &Api, tx: &mpsc::Sender<Incoming>) {
    let mut offset = 0i64;
    let mut failures = 0u32;
    loop {
        match api.updates(offset) {
            Ok(updates) => {
                if failures > 0 {
                    log("연결", "텔레그램(다시 붙음)");
                }
                failures = 0;
                for update in updates {
                    if let Some(id) = update.get("update_id").and_then(serde_json::Value::as_i64) {
                        offset = offset.max(id + 1);
                    }
                    if tx.send(Incoming::Update(update)).is_err() {
                        return;
                    }
                }
            }
            Err(e) if e.code == 409 || e.code == 401 || e.code == 404 => {
                let why = match e.code {
                    409 => "같은 봇을 다른 프로그램이 읽고 있거나 웹훅이 걸려 있습니다. 이 add-on 전용 봇 토큰을 쓰세요",
                    _ => "봇 토큰이 맞지 않습니다",
                };
                let _ = tx.send(Incoming::Fatal(format!("{e} — {why}")));
                return;
            }
            Err(e) => {
                if failures == 0 {
                    log("끊김", &format!("텔레그램: {e}"));
                }
                failures += 1;
                std::thread::sleep(Duration::from_secs(u64::from(failures.min(6)) * 2));
            }
        }
    }
}

fn run(options: &Options) -> Result<(), String> {
    let settings = Settings::load(options.env_file.as_deref(), "gjc-telegram")?;
    let token = settings.required("TELEGRAM_BOT_TOKEN")?;
    let user_id: i64 = settings.required("TELEGRAM_USER_ID")?.parse().map_err(|_| "TELEGRAM_USER_ID는 수여야 합니다".to_string())?;
    // 텔레그램 API 주소는 시험에서 가짜 서버를 가리킬 때만 바꾼다.
    let api_base = settings.get("TELEGRAM_API_BASE").unwrap_or_else(|| api::API.to_string());
    let base = std::fs::canonicalize(&options.cwd).map_err(|e| format!("{}: {e}", options.cwd.display()))?;
    // `/cd`로 옮겨 둔 폴더가 있으면 거기서 이어 간다.
    let memo = gjc_bridge::files::state_dir("telegram").map(|dir| Memo { file: dir.join("folder.json"), base: base.clone() });
    let cwd = match memo.as_ref().and_then(Memo::load) {
        Some(moved) if moved != base => {
            log("시작", &format!("/cd로 옮겨 둔 폴더에서 이어 갑니다(--cwd는 {})", base.display()));
            moved
        }
        _ => base,
    };

    let api = Api::new(&token, &api_base);
    let bot = api.me().map_err(|e| e.to_string())?;
    // 개인 대화의 대화 id는 상대 사용자 id와 같다.
    log("시작", &format!("작업 폴더 {}, 봇 @{bot}, {}, {}", cwd.display(), if options.all_turns { "모든 턴 전달" } else { "채팅으로 시작한 턴만 전달" }, options.feed.label()));
    match api.set_commands(&render::command_list()) {
        Ok(()) => log("시작", &format!("명령 {}개 등록", commands::SPECS.len())),
        Err(e) => log("오류", &format!("명령을 등록하지 못했습니다: {e}")),
    }
    let paths = gjc_session::Paths::from_env().map_err(|e| log("오류", &format!("세션 저장 위치를 알 수 없어 /resume 목록이 비어 있습니다: {e}"))).ok();

    let (tx, rx) = mpsc::channel::<Incoming>();
    {
        let (tx, api) = (tx.clone(), Api::new(&token, &api_base));
        std::thread::spawn(move || poll(&api, &tx));
    }
    log("연결", "텔레그램");

    let emit = Arc::new(move |signal| tx.send(Incoming::Bridge(signal)).is_ok());
    let api = Arc::new(api);
    let fetch = {
        let api = api.clone();
        Arc::new(move |file: &Attachment| api.download(&file.source))
    };
    let setup = Setup { cwd, memo, all_turns: options.all_turns, feed: options.feed, paths, launcher: settings.launcher("gjc-telegram", outgoing::hint("Telegram", api::FILE_LIMIT)), emit, origin: "telegram", fetch, files_dir: gjc_bridge::files::default_dir("telegram"), progress_every: settings.progress_every()?, close_review: gjc_bridge::engine::terminal_review_closer() };
    let chat = Private { api, chat: user_id, aliases: RefCell::new(Aliases { next: 0, known: VecDeque::new() }), outbox: Outbox::new() };
    let mut bridge = Bridge::new(chat, setup);
    bridge.start(options.session.as_deref());

    let mut pending: Option<Album> = None;
    let mut stale: Option<Late> = None;
    loop {
        bridge.tick();
        if let Some(count) = stale.as_ref().filter(|l| l.at.elapsed() >= LATE_SETTLE).map(|l| l.count) {
            stale = None;
            log("받음", &format!("꺼져 있는 동안 온 글 {count}개는 오래돼서 넘기지 않았습니다"));
            if let Err(e) = bridge.chat().send_text(&late::notice(count)) {
                log("오류", &format!("전송 실패: {e}"));
            }
        }
        let now = Instant::now();
        if pending.as_ref().is_some_and(|a| a.due <= now) {
            flush(&mut bridge, &mut pending);
        }
        // 모으는 묶음이 있으면 그 기한까지만 기다린다.
        let wait = pending.as_ref().map_or(Duration::from_secs(1), |a| a.due.saturating_duration_since(now).min(Duration::from_secs(1)));
        let incoming = match rx.recv_timeout(wait) {
            Ok(i) => i,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Err("내부 스레드가 끝났습니다".to_string()),
        };
        match incoming {
            Incoming::Fatal(message) => return Err(message),
            Incoming::Update(update) => on_update(&mut bridge, &mut pending, &mut stale, user_id, &update),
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
            eprintln!("gjc-telegram: {e}\n\n{usage}");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 한_번에_보낸_여러_장은_모아서_한_통으로_넘긴다() {
        let file = |id: &str| Attachment { name: "사진".into(), mime: None, size: None, source: id.into() };
        let (mut pending, t0) = (None, Instant::now());
        let group = || Some("g1".to_string());
        assert!(collect(&mut pending, t0, 10, String::new(), vec![file("a")], group()).is_empty(), "묶음의 첫 장은 모으기만 한다");
        assert!(collect(&mut pending, t0 + Duration::from_millis(100), 11, "이거 봐".into(), vec![file("b")], group()).is_empty());
        assert!(collect(&mut pending, t0 + Duration::from_millis(200), 12, String::new(), vec![file("c")], group()).is_empty());
        let open = pending.as_ref().unwrap();
        assert_eq!((open.message_id, open.text.as_str(), open.files.len()), (10, "이거 봐", 3), "첫 장의 id, 글이 붙은 장의 글");
        assert_eq!(open.due, t0 + Duration::from_millis(200) + ALBUM_WAIT, "장이 올 때마다 기한을 미룬다");
        // 다른 글이 오면 모으던 것을 먼저 넘기고 그 글을 넘긴다.
        let out = collect(&mut pending, t0 + Duration::from_millis(300), 13, "다음 글".into(), vec![], None);
        assert_eq!(out, [(10, "이거 봐".to_string(), vec![file("a"), file("b"), file("c")]), (13, "다음 글".to_string(), vec![])]);
        assert_eq!(pending, None);
        // 다른 묶음이 오면 앞 묶음을 넘기고 새로 모은다.
        assert!(collect(&mut pending, t0, 20, String::new(), vec![file("x")], Some("g2".into())).is_empty());
        let out = collect(&mut pending, t0, 21, String::new(), vec![file("y")], Some("g3".into()));
        assert_eq!(out, [(20, String::new(), vec![file("x")])]);
        assert_eq!(pending.as_ref().map(|a| a.group.as_str()), Some("g3"));
    }

    #[test]
    fn 긴_버튼_값은_표식으로_줄이고_되돌린다() {
        let mut aliases = Aliases { next: 0, known: VecDeque::new() };
        let a = aliases.shorten("model:oci-opencodex/openrouter/아주/긴/선택자");
        assert_eq!(a, "~1");
        assert_eq!(aliases.shorten("model:oci-opencodex/openrouter/아주/긴/선택자"), "~1", "같은 값은 같은 표식");
        assert_eq!(aliases.shorten("model:다른/것"), "~2");
        assert_eq!(aliases.resolve("~1").as_deref(), Some("model:oci-opencodex/openrouter/아주/긴/선택자"));
        assert_eq!(aliases.resolve("exit:s1").as_deref(), Some("exit:s1"), "줄이지 않은 값은 그대로");
        assert_eq!(aliases.resolve("~99"), None, "기억에 없는 표식(다시 시작 전의 버튼)");
        for i in 0..ALIAS_LIMIT {
            aliases.shorten(&format!("x:{i}"));
        }
        assert_eq!(aliases.known.len(), ALIAS_LIMIT);
        assert_eq!(aliases.resolve("~1"), None, "오래된 것은 밀려난다");
    }
}
