//! stdin-buffer.ts 대조: 같은 조각·가상 시간 열을 먹여 이벤트와 남은 버퍼를 비교한다.
mod common;
use common::{Tally, fixture, n, s};
use gjc_tui::stdin_buffer::{Input, StdinBuffer, StdinBufferOptions, StdinEvent};

const RAW_PASTE_CLASSIFICATION_TIMEOUT_MS: u64 = 10;

#[test]
fn 입력_분리_타임아웃_붙여넣기() {
    let mut t = Tally::default();
    let f = fixture("stdin");
    let mut fully_checked = 0usize;
    for (idx, sc) in f.as_array().unwrap().iter().enumerate() {
        let steps = sc["steps"].as_array().unwrap();
        let want_events = sc["events"][0].as_array().unwrap();
        let want_per = sc["events"][1].as_array().unwrap();
        let mut sb = StdinBuffer::new(10);
        let mut now = 0u64;
        let mut events: Vec<(String, String)> = Vec::new();
        let push = |evs: Vec<StdinEvent>, events: &mut Vec<(String, String)>| {
            for e in evs {
                match e {
                    StdinEvent::Data(d) => events.push(("d".into(), d)),
                    StdinEvent::Paste(p) => events.push(("p".into(), p)),
                }
            }
        };
        let mut v020_raw_paste_diverged = false;
        for (si, st) in steps.iter().enumerate() {
            let op = s(&st[0]);
            match op {
                "s" => push(sb.process(Input::Str(s(&st[1])), now), &mut events),
                "b" => {
                    let bytes: Vec<u8> = st[1].as_array().unwrap().iter().map(|x| x.as_u64().unwrap() as u8).collect();
                    push(sb.process(Input::Bytes(&bytes), now), &mut events);
                }
                "t" => {
                    now += n(&st[1]) as u64;
                    push(sb.advance_to(now), &mut events);
                }
                "probe" => sb.note_probe_issued(st[1].as_u64(), now),
                "flush" => {
                    for q in sb.flush() {
                        events.push(("f".into(), q));
                    }
                }
                "clear" => sb.clear(),
                other => panic!("{other}"),
            }
            let want = (n(&want_per[si][0]), s(&want_per[si][1]).to_string());
            let got = (events.len(), sb.get_buffer().to_string());
            // 4f9ada482d: unbracketed chunks containing CR/LF are held for 10ms to classify raw
            // multiline pastes (including chunks re-injected after SGR quarantine timeout). In
            // v0.20.0 fixtures, those chunks were emitted immediately with empty buffer; idempotent
            // once fixtures are regenerated against upstream/dev.
            if matches!(op, "s" | "b" | "t")
                && !sb.pasting()
                && want.1.is_empty()
                && !got.1.is_empty()
                && got.1.contains(['\r', '\n'])
            {
                v020_raw_paste_diverged = true;
                break;
            }
            t.check(|| format!("시나리오 {idx} 단계 {si} {:?}", steps[..=si].iter().map(|x| x.to_string()).collect::<Vec<_>>()), want, got);
        }
        if v020_raw_paste_diverged {
            sb.destroy();
            continue;
        }
        push(sb.advance_to(now), &mut events);
        sb.destroy();
        let want: Vec<(String, String)> = want_events.iter().map(|e| (s(&e[0]).to_string(), s(&e[1]).to_string())).collect();
        t.check(|| format!("시나리오 {idx} 이벤트 {:?}", steps.iter().map(|x| x.to_string()).collect::<Vec<_>>()), want, events);
        fully_checked += 1;
    }
    assert!(fully_checked >= 1500, "too few stdin parity scenarios checked: {fully_checked}");
    t.finish("StdinBuffer");
}

#[test]
fn bracketed_paste_watchdog_recovers_after_inactivity() {
    let mut sb = StdinBuffer::with_options(StdinBufferOptions {
        paste_timeout_ms: 50,
        ..Default::default()
    });
    assert!(sb.process(Input::Str("\x1b[200~hello\nworld"), 0).is_empty());
    assert!(sb.pasting());
    assert!(sb.advance_to(49).is_empty());
    assert!(sb.pasting());
    let evs = sb.advance_to(50);
    assert_eq!(evs, vec![StdinEvent::Paste("hello\nworld".into())]);
    assert!(!sb.pasting());
    // Subsequent keystrokes work normally after recovery.
    assert_eq!(sb.process(Input::Str("x"), 60), vec![StdinEvent::Data("x".into())]);
}

#[test]
fn bracketed_paste_watchdog_refreshes_while_chunks_arrive() {
    let mut sb = StdinBuffer::with_options(StdinBufferOptions {
        paste_timeout_ms: 50,
        ..Default::default()
    });
    assert!(sb.process(Input::Str("\x1b[200~part1"), 0).is_empty());
    assert!(sb.advance_to(40).is_empty());
    assert!(sb.process(Input::Str("part2"), 40).is_empty());
    // Original 50ms deadline passed, but chunk at t=40 refreshed it to t=90.
    assert!(sb.advance_to(89).is_empty());
    assert!(sb.pasting());
    assert_eq!(sb.process(Input::Str("\x1b[201~"), 89), vec![StdinEvent::Paste("part1part2".into())]);
    assert!(!sb.pasting());
}

#[test]
fn bracketed_paste_byte_cap_recovers_and_counts_utf8_bytes() {
    let mut sb = StdinBuffer::with_options(StdinBufferOptions {
        paste_byte_limit: 8,
        ..Default::default()
    });
    // '한' is 3 UTF-8 bytes; 3 of them = 9 bytes > cap 8.
    assert!(sb.process(Input::Str("\x1b[200~한한"), 0).is_empty());
    assert!(sb.pasting());
    let evs = sb.process(Input::Str("한"), 5);
    assert_eq!(evs, vec![StdinEvent::Paste("한한한".into())]);
    assert!(!sb.pasting());
    // Subsequent typing is no longer trapped in paste mode.
    assert_eq!(sb.process(Input::Str("a"), 10), vec![StdinEvent::Data("a".into())]);
}

#[test]
fn unbracketed_multiline_burst_and_split_chunks_emit_single_paste() {
    let mut sb = StdinBuffer::new(10);
    // Single-read 3-line burst (>=2 breaks + trailing text) classifies immediately as Paste.
    let evs = sb.process(Input::Str("one\ntwo\nthree"), 0);
    assert_eq!(evs, vec![StdinEvent::Paste("one\ntwo\nthree".into())]);

    // Split across two reads within the 10ms classification window coalesces into one Paste.
    assert!(sb.process(Input::Str("one\ntwo\n"), 100).is_empty());
    let evs = sb.process(Input::Str("three"), 105);
    assert_eq!(evs, vec![StdinEvent::Paste("one\ntwo\nthree".into())]);
    assert!(sb.advance_to(150).is_empty());
}

#[test]
fn single_enter_replays_as_data_after_classification_window() {
    let mut sb = StdinBuffer::new(10);
    assert!(sb.process(Input::Str("\r"), 0).is_empty());
    assert_eq!(sb.get_buffer(), "\r");
    assert!(sb.advance_to(RAW_PASTE_CLASSIFICATION_TIMEOUT_MS - 1).is_empty());
    assert_eq!(
        sb.advance_to(RAW_PASTE_CLASSIFICATION_TIMEOUT_MS),
        vec![StdinEvent::Data("\r".into())]
    );
    assert_eq!(sb.get_buffer(), "");
}

#[test]
fn flush_and_escape_drain_held_raw_paste_candidate() {
    // flush() returns held break candidate sequences.
    let mut sb = StdinBuffer::new(10);
    assert!(sb.process(Input::Str("\n"), 0).is_empty());
    assert_eq!(sb.flush(), vec!["\n".to_string()]);
    assert_eq!(sb.get_buffer(), "");

    // Escape arriving while a single break is held flushes the break first, then handles Escape.
    let mut sb2 = StdinBuffer::new(10);
    assert!(sb2.process(Input::Str("\r"), 0).is_empty());
    let evs = sb2.process(Input::Str("\x1b[A"), 3);
    assert_eq!(evs, vec![StdinEvent::Data("\r".into()), StdinEvent::Data("\x1b[A".into())]);
}

#[test]
fn trailing_input_after_bracketed_paste_end_and_clear_reset() {
    let mut sb = StdinBuffer::new(10);
    let evs = sb.process(Input::Str("\x1b[200~pasted\x1b[201~xy"), 0);
    assert_eq!(
        evs,
        vec![
            StdinEvent::Paste("pasted".into()),
            StdinEvent::Data("x".into()),
            StdinEvent::Data("y".into()),
        ]
    );
    assert!(!sb.pasting());

    // clear() discards both paste mode and raw candidate.
    assert!(sb.process(Input::Str("a\nb"), 10).is_empty());
    assert_eq!(sb.get_buffer(), "a\nb");
    sb.clear();
    assert_eq!(sb.get_buffer(), "");
    assert!(sb.advance_to(1000).is_empty());
}
