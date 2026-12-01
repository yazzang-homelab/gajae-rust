//! stdin-buffer.ts 대조: 같은 조각·가상 시간 열을 먹여 이벤트와 남은 버퍼를 비교한다.
mod common;
use common::{Tally, fixture, n, s};
use gjc_tui::stdin_buffer::{Input, StdinBuffer, StdinEvent};

#[test]
fn 입력_분리_타임아웃_붙여넣기() {
    let mut t = Tally::default();
    let f = fixture("stdin");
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
        for (si, st) in steps.iter().enumerate() {
            match s(&st[0]) {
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
            t.check(|| format!("시나리오 {idx} 단계 {si} {:?}", steps[..=si].iter().map(|x| x.to_string()).collect::<Vec<_>>()), want, (events.len(), sb.get_buffer().to_string()));
        }
        push(sb.advance_to(now), &mut events);
        sb.destroy();
        let want: Vec<(String, String)> = want_events.iter().map(|e| (s(&e[0]).to_string(), s(&e[1]).to_string())).collect();
        t.check(|| format!("시나리오 {idx} 이벤트 {:?}", steps.iter().map(|x| x.to_string()).collect::<Vec<_>>()), want, events);
    }
    t.finish("StdinBuffer");
}
