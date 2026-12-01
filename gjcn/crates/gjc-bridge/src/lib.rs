//! gjc 세션과 채팅 창(디스코드, 텔레그램)을 잇는 공통 코어.
//!
//! 원본 gjc는 고치지 않는다. 세션 호스트의 endpoint 파일(`<cwd>/.gjc/state/sdk/<sessionId>.json`)을 읽어 클라이언트로 붙는다.
//!
//! - [`engine::Bridge`]: 세션 묶기, 어떤 글을 채팅 창에 보낼지, 질문(ask), 명령 실행. 전송 계층은 [`engine::Chat`]만 구현한다.
//! - [`card`]: 채팅 창에 올리는 구조화된 메시지의 전송 중립 모델.
//! - [`commands`]: 명령 명세와 답 카드. [`ask`]: 질문 카드와 답 풀기. [`folder`]: 작업 폴더 옮기기(`/cd`).
//! - [`answer`]: 스트림 없이 끝난 턴의 답 얻기. [`host`]: 세션 호스트 요청. [`image`]: 채팅 창에서 온 첨부를 세션에 넣기. [`outgoing`]: 세션이 만든 이미지·파일을 채팅 창으로 보내기. [`multipart`]: 파일 올리기 본문. [`files`]: 이미지가 아닌 첨부 저장. [`resize`]: 올리기 전에 이미지 줄이기. [`launch`]: tmux 창에서 gjc를 띄우고 끝내기. [`text`]: 글 나누기와 프레임에서 글 꺼내기.
//!
//! 채팅 창은 사람과 대화하는 곳이다. 거기에는 채팅으로 시작한 턴의 최종 답, 세션의 질문, 명령에 대한 답만 보낸다.
//! 연결 상태, 터미널에서 시작한 턴, 전송 실패 같은 운영 기록은 표준 오류(로그 콘솔)에만 남긴다([`log`]).
//! 도구 실행과 중간 글은 세션 스트림을 받을 때(`--feed stream`)만 로그에 남는다.

pub mod answer;
pub mod ask;
pub mod permit;
pub mod plan;
pub mod card;
pub mod commands;
pub mod config;
pub mod engine;
pub mod files;
pub mod folder;
pub mod host;
pub mod image;
pub mod resize;
pub mod late;
pub mod launch;
pub mod multipart;
pub mod outbox;
pub mod outgoing;
pub mod progress;
pub mod side;
pub mod text;

/// 로그 콘솔에 한 줄 남긴다: `시각 분류 내용`. 분류는 폭을 맞춰 눈으로 훑기 쉽게 한다.
pub fn log(kind: &str, message: &str) {
    // 한글은 화면에서 두 칸을 차지한다. 분류를 6칸에 맞춘다.
    let cells: usize = kind.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
    eprintln!("{} {kind}{} {message}", jiff::Zoned::now().strftime("%H:%M:%S"), " ".repeat(6usize.saturating_sub(cells)));
}
