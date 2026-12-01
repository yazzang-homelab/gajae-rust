//! 어디까지 받았는지를 기억하고, 듣지 못한 동안 온 DM을 가려낸다.
//!
//! 게이트웨이는 붙어 있는 동안의 일만 보내 준다. 브리지를 다시 띄우거나(몇 초), 연결이 끊겨 이어받지 못하면 그 사이에 온 DM은 오지 않는다.
//! 그래서 마지막으로 본 메시지 id를 파일에 적어 두고, 붙을 때마다 그 뒤의 메시지를 REST로 물어 못 받은 것을 넘긴다.
//! 오래된 것을 어떻게 할지는 [`gjc_bridge::late`]에 있다.
//!
//! - 받은 메시지는 처리하기 **전에** 적는다. 처리하다 죽어도 같은 지시를 두 번 실행하지 않는다(대신 그 글 하나는 잃을 수 있다).
//! - 기록이 없으면(처음 띄울 때) 지난 글을 넘기지 않고 지금부터 본다.
//! - 슬래시 명령과 버튼(인터랙션)은 메시지가 아니라서 여기서 다루지 않는다. 디스코드가 누른 사람에게 실패를 보여 준다.

use crate::gateway::{self, Inbound};
use gjc_bridge::{late, log};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;

/// 디스코드 id(snowflake)의 기준 시각(2015-01-01, 유닉스 밀리초). id의 위쪽 42비트가 여기서부터의 밀리초다.
const EPOCH_MS: u64 = 1_420_070_400_000;
/// 같은 메시지를 두 번 넘기지 않으려고 기억해 두는 최근 id의 수.
const RECENT: usize = 256;
/// 사람이 쓴 글의 종류: 0 = 보통 글, 19 = 답글. 그 밖(고정 알림 등)은 넘기지 않는다.
const WRITTEN: [u64; 2] = [0, 19];

/// 메시지 id가 만들어진 시각(유닉스 밀리초).
pub fn sent_ms(id: u64) -> u64 {
    (id >> 22) + EPOCH_MS
}

fn id_of(message: &Value) -> Option<u64> {
    message.get("id").and_then(Value::as_str)?.parse().ok()
}

/// 마지막으로 본 메시지 id(파일에 적어 둔다)와 최근에 넘긴 메시지들.
pub struct Seen {
    path: Option<PathBuf>,
    last: Option<u64>,
    recent: VecDeque<u64>,
}

impl Seen {
    /// `path`의 기록을 읽는다. 파일이 없으면 기록이 없는 것이다. 읽을 수 없는 내용이면 로그에 남기고 기록이 없는 것으로 본다.
    /// `path`가 없으면(홈 폴더를 모를 때) 기억만 하고 적지 않는다.
    pub fn open(path: Option<PathBuf>) -> Seen {
        let last = path.as_ref().and_then(|p| match std::fs::read_to_string(p) {
            Ok(text) => text.trim().parse().map_err(|_| log("오류", "마지막으로 본 DM의 기록을 읽을 수 없습니다. 지금부터 봅니다")).ok(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                log("오류", &format!("마지막으로 본 DM의 기록을 읽지 못했습니다({:?}). 지금부터 봅니다", e.kind()));
                None
            }
        });
        Seen { path, last, recent: VecDeque::new() }
    }

    pub fn last(&self) -> Option<u64> {
        self.last
    }

    /// 이 메시지를 처음 보는지. 처음이면 봤다고 적는다. id가 수가 아니면 가릴 수 없으므로 처음으로 본다.
    pub fn first_time(&mut self, message_id: &str) -> bool {
        let Ok(id) = message_id.parse::<u64>() else { return true };
        if self.recent.contains(&id) {
            return false;
        }
        if self.recent.len() == RECENT {
            self.recent.pop_front();
        }
        self.recent.push_back(id);
        self.reached(id);
        true
    }

    /// 여기까지 봤다고 적는다. 뒤로 가지는 않는다.
    pub fn reached(&mut self, id: u64) {
        if self.last.is_some_and(|last| last >= id) {
            return;
        }
        self.last = Some(id);
        let Some(path) = &self.path else { return };
        let written = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
            // 쓰다가 죽어도 반쯤 쓴 파일이 남지 않게 옆에 쓰고 이름을 바꾼다.
            let beside = path.with_extension("tmp");
            std::fs::write(&beside, id.to_string()).and_then(|()| std::fs::rename(&beside, path))
        });
        if let Err(e) = written {
            log("오류", &format!("마지막으로 본 DM을 적지 못했습니다({:?}). 다시 띄우면 그 사이의 DM을 못 받을 수 있습니다", e.kind()));
        }
    }
}

/// 듣지 못한 동안 온 메시지를 가른 결과.
#[derive(Debug, PartialEq, Eq)]
pub struct Missed {
    /// 세션에 넘길 것(보낸 순서).
    pub deliver: Vec<Inbound>,
    /// 너무 오래돼서 넘기지 않는 것의 수.
    pub late: usize,
    /// 받은 것 가운데 가장 뒤의 id(봇이 쓴 것도 센다).
    pub newest: Option<u64>,
}

/// REST로 받은 메시지들(순서는 상관없다)에서 `user_id`가 쓴 글을 골라 보낸 순서로 놓는다.
pub fn sort_missed(messages: &[Value], user_id: &str, now_ms: u64) -> Missed {
    let mut written: Vec<(u64, Inbound)> = messages
        .iter()
        .filter(|m| m.get("type").and_then(Value::as_u64).is_none_or(|t| WRITTEN.contains(&t)))
        .filter_map(|m| Some((id_of(m)?, gateway::inbound(m)?)))
        .filter(|(_, m)| m.author_id == user_id)
        .collect();
    written.sort_by_key(|(id, _)| *id);
    written.dedup_by_key(|(id, _)| *id);
    let (late, fresh): (Vec<_>, Vec<_>) = written.into_iter().partition(|(id, _)| late::is_late(sent_ms(*id), now_ms));
    Missed { deliver: fresh.into_iter().map(|(_, m)| m).collect(), late: late.len(), newest: messages.iter().filter_map(id_of).max() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `ms`에 만들어진 id. 아래 22비트는 같은 밀리초 안의 순번이다.
    fn id_at(ms: u64, n: u64) -> u64 {
        ((ms - EPOCH_MS) << 22) | n
    }

    fn message(id: u64, author: &str, content: &str) -> Value {
        json!({"id": id.to_string(), "type": 0, "channel_id": "c1", "author": {"id": author}, "content": content, "attachments": []})
    }

    #[test]
    fn id에서_보낸_시각을_읽는다() {
        // 디스코드 문서의 예: 175928847299117063 → 2016-04-30 11:18:25.796 UTC.
        assert_eq!(sent_ms(175_928_847_299_117_063), 1_462_015_105_796);
        assert_eq!(sent_ms(id_at(1_800_000_000_123, 7)), 1_800_000_000_123);
    }

    #[test]
    fn 사용자가_쓴_글만_보낸_순서로_넘기고_오래된_것은_센다() {
        let now = 1_800_000_000_000;
        let (old, a, b, bot) = (id_at(now - 700_000, 0), id_at(now - 30_000, 0), id_at(now - 20_000, 0), id_at(now - 10_000, 0));
        let mut pinned = message(id_at(now - 5_000, 0), "u1", "");
        pinned["type"] = json!(6);
        let mut reply = message(id_at(now - 4_000, 0), "u1", "답글");
        reply["type"] = json!(19);
        // 디스코드는 최근 것부터 준다.
        let page = [reply.clone(), pinned, message(bot, "bot1", "봇의 답"), message(b, "u1", "둘째"), message(a, "u1", "첫째"), message(a, "u1", "첫째"), message(old, "u1", "한참 전"), message(id_at(now - 1_000, 0), "u2", "남의 글")];
        let missed = sort_missed(&page, "u1", now);
        assert_eq!(missed.deliver.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["첫째", "둘째", "답글"]);
        assert_eq!(missed.late, 1);
        assert_eq!(missed.newest, Some(id_at(now - 1_000, 0)));
        assert_eq!(sort_missed(&[], "u1", now), Missed { deliver: vec![], late: 0, newest: None });
    }

    #[test]
    fn 본_곳을_파일에_적고_다시_열면_이어_간다() {
        let dir = std::env::temp_dir().join(format!("gjc-discord-seen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state").join("last-dm");
        let mut seen = Seen::open(Some(path.clone()));
        assert_eq!(seen.last(), None, "파일이 없으면 기록이 없다");
        assert!(seen.first_time("105"));
        assert!(!seen.first_time("105"), "같은 메시지는 한 번만");
        assert!(seen.first_time("103"), "늦게 온 앞 번호도 처음이면 넘긴다");
        assert_eq!(seen.last(), Some(105), "본 곳은 뒤로 가지 않는다");
        seen.reached(200);
        seen.reached(150);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "200");
        assert!(seen.first_time("dm7"), "수가 아닌 id는 가릴 수 없으니 넘긴다");
        assert_eq!(Seen::open(Some(path.clone())).last(), Some(200));

        std::fs::write(&path, "깨진 내용").unwrap();
        assert_eq!(Seen::open(Some(path)).last(), None);
        let mut unsaved = Seen::open(None);
        assert!(unsaved.first_time("9") && !unsaved.first_time("9"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 최근_것만_기억한다() {
        let mut seen = Seen::open(None);
        for id in 1..=(RECENT as u64 + 1) {
            assert!(seen.first_time(&id.to_string()));
        }
        assert!(!seen.first_time("2"));
        assert!(seen.first_time("1"), "가장 오래된 하나는 잊었다");
    }
}
