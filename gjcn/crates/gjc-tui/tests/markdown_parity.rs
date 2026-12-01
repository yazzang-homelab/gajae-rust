//! 마크다운 대조: marked 토큰화(`marked::lex`)와 Markdown 컴포넌트 렌더 줄을 원본(bun) 결과와 견준다.
mod common;
use common::{Tally, fixture, s};
use gjc_tui::marked::{Token, Ty, lex};
use serde_json::{Value, json};

fn dump_list(t: &Option<gjc_tui::marked::TokVec>) -> Value {
    match t {
        Some(v) => Value::Array(v.borrow().iter().map(dump).collect()),
        None => Value::Null,
    }
}

fn dump_blocks(v: &[Token]) -> Value {
    Value::Array(v.iter().map(dump).collect())
}

fn dump(t: &Token) -> Value {
    match t.ty {
        Ty::Space | Ty::Hr | Ty::Br => json!([t.ty.name(), t.raw]),
        Ty::Code => json!([t.ty.name(), t.raw, t.text, t.lang]),
        Ty::Heading => json!([t.ty.name(), t.raw, t.text, t.depth, dump_list(&t.tokens)]),
        Ty::Blockquote => json!([t.ty.name(), t.raw, t.text, dump_blocks(&t.children)]),
        Ty::List => json!([
            t.ty.name(),
            t.raw,
            t.ordered,
            t.start,
            t.loose,
            t.items.iter().map(|i| json!(["list_item", i.raw, i.text, i.task, i.checked, i.loose, dump_blocks(&i.children)])).collect::<Vec<_>>()
        ]),
        Ty::Html => json!([t.ty.name(), t.raw, t.block, t.pre, t.text]),
        Ty::Def => json!([t.ty.name(), t.tag, t.raw, t.href, t.title]),
        Ty::Table => json!([
            t.ty.name(),
            t.raw,
            t.header.iter().map(|c| json!([c.text, dump_list(&Some(c.tokens.clone()))])).collect::<Vec<_>>(),
            t.rows.iter().map(|r| r.iter().map(|c| json!([c.text, dump_list(&Some(c.tokens.clone()))])).collect::<Vec<_>>()).collect::<Vec<_>>()
        ]),
        Ty::Paragraph | Ty::Text => json!([t.ty.name(), t.raw, t.text, dump_list(&t.tokens)]),
        Ty::Escape | Ty::Codespan => json!([t.ty.name(), t.raw, t.text]),
        Ty::Link | Ty::Image => json!([t.ty.name(), t.raw, t.text, t.href, dump_list(&t.tokens)]),
        Ty::Strong | Ty::Em | Ty::Del => json!([t.ty.name(), t.raw, t.text, dump_list(&t.tokens)]),
        Ty::Checkbox => json!([t.ty.name(), t.raw, t.checked]),
        Ty::ListItem => json!(["?list_item", t.raw]),
    }
}

#[test]
fn 마크다운_토큰화() {
    let mut t = Tally::default();
    for (i, c) in fixture("md_tokens").as_array().unwrap().iter().enumerate() {
        let doc = s(&c[0]);
        let got: Value = Value::Array(lex(doc, true).iter().map(dump).collect());
        t.check(|| format!("tokens#{i} {doc:?}"), c[1].clone(), got);
        let got2: Value = Value::Array(lex(doc, false).iter().map(dump).collect());
        t.check(|| format!("tokens(기본 취소선)#{i} {doc:?}"), c[2].clone(), got2);
    }
    t.finish("marked 토큰화");
}

// ── 렌더 대조 ──
use gjc_tui::component::Component;
use gjc_tui::components::{DefaultTextStyle, LinkContext, Markdown, MarkdownTheme, StyleFn, render_inline_markdown};
use gjc_tui::symbols::{BoxRoundSymbols, BoxSymbols, SymbolTheme};
use gjc_tui::terminal_capabilities::{TerminalId, TerminalInfo, known_terminal};
use std::cell::Cell;
use std::rc::Rc;

const E: &str = "\x1b";

fn sgr(a: u32, b: u32) -> StyleFn {
    Rc::new(move |t: &str| format!("{E}[{a}m{t}{E}[{b}m"))
}

fn symbols() -> SymbolTheme {
    let b = |s: &str| s.to_string();
    let sharp = BoxSymbols {
        top_left: b("┌"),
        top_right: b("┐"),
        bottom_left: b("└"),
        bottom_right: b("┘"),
        horizontal: b("─"),
        vertical: b("│"),
        tee_down: b("┬"),
        tee_up: b("┴"),
        tee_left: b("┤"),
        tee_right: b("├"),
        cross: b("┼"),
    };
    SymbolTheme {
        cursor: b(">"),
        input_cursor: b("|"),
        box_round: BoxRoundSymbols { top_left: b("╭"), top_right: b("╮"), bottom_left: b("╰"), bottom_right: b("╯"), horizontal: b("─"), vertical: b("│") },
        box_sharp: sharp.clone(),
        table: sharp,
        quote_border: b("│"),
        hr_char: b("─"),
        spinner_frames: vec![b("-")],
    }
}

fn theme_a(highlight: bool, mermaid: bool) -> MarkdownTheme {
    MarkdownTheme {
        heading: sgr(36, 39),
        link: sgr(34, 39),
        link_url: sgr(90, 39),
        code: sgr(33, 39),
        code_block: sgr(32, 39),
        code_block_border: sgr(90, 39),
        quote: sgr(2, 22),
        quote_border: sgr(90, 39),
        hr: sgr(90, 39),
        list_bullet: sgr(36, 39),
        bold: sgr(1, 22),
        italic: sgr(3, 23),
        strikethrough: sgr(9, 29),
        underline: sgr(4, 24),
        highlight_code: highlight.then(|| -> gjc_tui::components::HighlightFn {
            Rc::new(|code: &str, lang: Option<&str>| code.split('\n').map(|l| if lang.is_some() { format!("{E}[35m{l}{E}[39m") } else { l.to_string() }).collect())
        }),
        resolve_mermaid_ascii: mermaid.then(|| -> gjc_tui::components::MermaidResolveFn {
            Rc::new(|src: &str| if src.contains("graph") { Some(format!("{E}[31mA --> B{E}[0m\n  |\n  C")) } else { None })
        }),
        symbols: symbols(),
    }
}

fn theme_b() -> MarkdownTheme {
    let z = |a: u32| -> StyleFn { Rc::new(move |t: &str| format!("{E}[{a}m{t}{E}[0m")) };
    MarkdownTheme {
        heading: z(35),
        link: z(34),
        link_url: z(90),
        code: z(33),
        code_block: z(32),
        code_block_border: z(90),
        quote: z(32),
        quote_border: z(90),
        hr: z(90),
        list_bullet: z(36),
        bold: z(1),
        italic: z(3),
        strikethrough: z(9),
        underline: z(4),
        highlight_code: Some(Rc::new(|code: &str, lang: Option<&str>| {
            code.split('\n').map(|l| if lang == Some("rust") { format!("{E}[1m{l}{E}[0m") } else { l.to_string() }).collect()
        })),
        resolve_mermaid_ascii: None,
        symbols: symbols(),
    }
}

fn terminal(links: bool) -> TerminalInfo {
    let base = known_terminal(TerminalId::Base);
    TerminalInfo::new(base.id, None, false, links, base.notify_protocol)
}

fn link_ctx() -> LinkContext {
    LinkContext { cwd: "/tmp/tuiref".into(), home: "/tmp/tuiref/home".into() }
}

fn lines(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

#[test]
fn 마크다운_렌더() {
    let mut t = Tally::default();
    for (i, c) in fixture("md_render").as_array().unwrap().iter().enumerate() {
        let cfg = &c[1];
        let th = if s(&cfg[0]) == "A" { theme_a(cfg[5].as_bool().unwrap(), cfg[7].as_bool().unwrap()) } else { theme_b() };
        let dts = cfg[4].as_object().map(|o| DefaultTextStyle {
            color: o["color"].as_bool().unwrap().then(|| sgr(37, 39)),
            bg_color: o["bg"].as_bool().unwrap().then(|| sgr(44, 49)),
            bold: o["bold"].as_bool().unwrap(),
            italic: o["italic"].as_bool().unwrap(),
            strikethrough: o["strike"].as_bool().unwrap(),
            underline: o["underline"].as_bool().unwrap(),
        });
        let mut m = Markdown::new(s(&c[0]), cfg[1].as_u64().unwrap() as usize, cfg[2].as_u64().unwrap() as usize, th, dts, cfg[3].as_u64().unwrap() as usize);
        m.set_terminal_info(terminal(cfg[6].as_bool().unwrap()));
        m.set_link_context(link_ctx());
        let w = c[2].as_u64().unwrap() as usize;
        t.check(|| format!("render#{i} w={w} cfg={cfg} {:?}", c[0]), lines(&c[3]), m.render(w));
    }
    t.finish("Markdown 렌더");
}

#[test]
fn 인라인_마크다운() {
    let mut t = Tally::default();
    for (i, c) in fixture("md_inline").as_array().unwrap().iter().enumerate() {
        let th = theme_a(true, false);
        t.check(|| format!("inline#{i} {:?}", c[0]), s(&c[1]).to_string(), render_inline_markdown(s(&c[0]), &th, None));
        t.check(|| format!("inline(색)#{i} {:?}", c[0]), s(&c[2]).to_string(), render_inline_markdown(s(&c[0]), &th, Some(sgr(37, 39))));
    }
    t.finish("renderInlineMarkdown");
}

#[test]
fn 마크다운_스트리밍() {
    let mut t = Tally::default();
    for (i, c) in fixture("md_stream").as_array().unwrap().iter().enumerate() {
        let now = Rc::new(Cell::new(1000.0f64));
        let mut m = Markdown::new("", 1, 0, theme_a(true, false), None, 2);
        let n2 = now.clone();
        m.set_clock(Rc::new(move || n2.get()));
        m.set_terminal_info(terminal(false));
        m.set_link_context(link_ctx());
        m.set_streaming(true);
        let w = c[2].as_u64().unwrap() as usize;
        for (j, op) in c[0].as_array().unwrap().iter().enumerate() {
            match s(&op[0]) {
                "text" => m.set_text_streaming(s(&op[1]), true),
                "tick" => now.set(now.get() + op[1].as_f64().unwrap()),
                "render" => {
                    let got = m.render(w);
                    t.check(|| format!("stream#{i} op{j}"), lines(&c[1][j]), got);
                }
                "finish" => m.set_streaming(false),
                _ => unreachable!(),
            }
        }
    }
    t.finish("Markdown 스트리밍");
}

/// 스트리밍 증분 렌더(확정 블록 줄 재사용)는 같은 글을 처음부터 한 번에 렌더한 결과와 줄마다 같아야 한다.
/// 코퍼스는 원본 렌더 픽스처의 문서들(목록·표·코드·인용·setext·html·링크 정의 등)을 이어 붙인 긴 글이고, 청크 크기를 바꿔 가며 덧붙인다.
#[test]
fn 마크다운_증분_렌더는_전체_렌더와_같다() {
    let mut docs: Vec<String> = fixture("md_render").as_array().unwrap().iter().map(|c| s(&c[0]).to_string()).filter(|d| d.len() < 500).collect();
    docs.sort();
    docs.dedup();
    let mut seed: u64 = 0x9e3779b97f4a7c15;
    let mut rnd = |n: usize| -> usize {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 33) as usize) % n.max(1)
    };
    let mut t = Tally::default();
    let (mut used, mut compared) = (0usize, 0usize);
    for round in 0..8 {
        let count = 15 + rnd(15);
        let mut corpus = String::new();
        for _ in 0..count {
            corpus.push_str(&docs[rnd(docs.len())]);
            corpus.push_str(["\n\n", "\n", "\n\n\n", ""][rnd(4)]);
        }
        let width = [40, 100][round % 2];
        let step = [3, 17, 61, 150][round % 4];
        let bg = round % 3 == 0;
        let dts = || bg.then(|| DefaultTextStyle { bg_color: Some(sgr(44, 49)), ..Default::default() });
        let now = Rc::new(Cell::new(1000.0f64));
        let mut inc = Markdown::new("", 1, round % 2, theme_a(true, false), dts(), 2);
        let n2 = now.clone();
        inc.set_clock(Rc::new(move || n2.get()));
        inc.set_terminal_info(terminal(true));
        inc.set_link_context(link_ctx());
        inc.set_streaming(true);
        let mut pos = 0;
        let mut k = 0;
        while pos < corpus.len() {
            pos = (pos + 1 + rnd(step * 2)).min(corpus.len());
            while !corpus.is_char_boundary(pos) {
                pos += 1;
            }
            let text = &corpus[..pos];
            inc.set_text_streaming(text, true);
            now.set(now.get() + 100.0);
            let got = inc.render(width);
            assert_eq!(inc.rendered_rows(width), got.len(), "줄 수 세기는 렌더 줄 수와 같아야 한다 pos={pos}");
            if inc.incremental_prefix_rows() > 0 {
                used += 1;
            }
            k += 1;
            if k % 8 == 0 || pos == corpus.len() {
                let mut full = Markdown::new(text, 1, round % 2, theme_a(true, false), dts(), 2);
                full.set_terminal_info(terminal(true));
                full.set_link_context(link_ctx());
                compared += 1;
                t.check(|| format!("증분#{round} w={width} pos={pos}/{}", corpus.len()), full.render(width), got);
            }
        }
        // 스트리밍이 끝난 뒤의 마지막 렌더(앞쪽 줄을 이어 쓴다)도 처음부터 렌더한 것과 같다.
        inc.set_streaming(false);
        let mut full = Markdown::new(&corpus, 1, round % 2, theme_a(true, false), dts(), 2);
        full.set_terminal_info(terminal(true));
        full.set_link_context(link_ctx());
        t.check(|| format!("증분#{round} 마지막 렌더"), full.render(width), inc.render(width));
    }
    assert!(used > 100, "증분 렌더가 거의 쓰이지 않았다: {used}");
    t.finish(&format!("Markdown 증분 렌더({compared}회 비교, 증분 사용 {used}회)"));
}

/// 닫히지 않은 마지막 표·코드 블록 증분(`tail.rs`): 모든 접두 길이에서 같은 글을 처음부터 렌더한 것과 같아야 한다.
/// `every`는 처음부터 렌더해 비교하는 간격(큰 글은 듬성듬성), `from`~`to` 접두 바이트 범위는 간격과 무관하게 모두 비교한다.
struct TailCfg {
    width: usize,
    padding_y: usize,
    bg: bool,
    step: usize,
    every: usize,
    dense: Option<(usize, usize)>,
}

fn check_tail_stream(label: &str, corpus: &str, cfg: TailCfg) -> usize {
    let TailCfg { width, padding_y, bg, step, every, dense } = cfg;
    let dts = || bg.then(|| DefaultTextStyle { bg_color: Some(sgr(44, 49)), ..Default::default() });
    let now = Rc::new(Cell::new(1000.0f64));
    let mut inc = Markdown::new("", 1, padding_y, theme_a(true, false), dts(), 2);
    let n2 = now.clone();
    inc.set_clock(Rc::new(move || n2.get()));
    inc.set_terminal_info(terminal(true));
    inc.set_link_context(link_ctx());
    inc.set_streaming(true);
    let (mut pos, mut k, mut tail_used) = (0usize, 0usize, 0usize);
    while pos < corpus.len() {
        pos = (pos + step).min(corpus.len());
        while !corpus.is_char_boundary(pos) {
            pos += 1;
        }
        let text = &corpus[..pos];
        inc.set_text_streaming(text, true);
        now.set(now.get() + 100.0);
        let got = inc.render(width);
        if inc.incremental_tail_active() {
            tail_used += 1;
        }
        k += 1;
        let dense_hit = dense.is_some_and(|(a, b)| pos >= a && pos <= b);
        if k % every == 0 || dense_hit || pos == corpus.len() {
            let mut full = Markdown::new(text, 1, padding_y, theme_a(true, false), dts(), 2);
            full.set_terminal_info(terminal(true));
            full.set_link_context(link_ctx());
            let want = full.render(width);
            assert!(want == got, "{label} w={width} pos={pos}/{} 증분과 전체 렌더가 다르다\n전체 {} 줄 증분 {} 줄", corpus.len(), want.len(), got.len());
        }
    }
    inc.set_streaming(false);
    let mut full = Markdown::new(corpus, 1, padding_y, theme_a(true, false), dts(), 2);
    full.set_terminal_info(terminal(true));
    full.set_link_context(link_ctx());
    assert!(full.render(width) == inc.render(width), "{label} 마지막 렌더");
    tail_used
}

#[test]
fn 마크다운_표_꼬리_증분은_전체_렌더와_같다() {
    let mut used = 0;
    // 열 너비가 늘었다 줄었다 하는 행, 정렬 표시, 줄바꿈되는 긴 셀, 짧은 행(칸 부족)·긴 행(칸 초과), 이스케이프 파이프, 인라인 서식, 한글 전각.
    let rows = [
        "| a | b | c |",
        "| 긴 이름입니다 | 1 | x |",
        "| z | 12345678901234567890 | `코드` |",
        "| **굵게** | [링크](http://e.x) | 끝 |",
        "| 짧음 |",
        "| 1 | 2 | 3 | 4 | 5 |",
        "| a\\|b | c | d |",
        "|---|---|---|",
        "| 문장이 아주 길어서 좁은 폭에서는 여러 줄로 줄바꿈되어야 하는 셀입니다 반복 반복 반복 | q | r |",
        "no pipes at all",
        "| ~~취소~~ | _기울임_ | 😀 이모지 |",
    ];
    let mut body = String::new();
    for i in 0..40 {
        body.push_str(rows[(i * 7 + i / 3) % rows.len()]);
        body.push('\n');
    }
    for (head, pre) in [("| H1 | H2 | H3 |\n| :-- | :-: | --: |\n", ""), ("|a|b|c|\n|-|-|-|\n", "앞 문단입니다.\n\n"), ("| 머리 | 둘 | 셋 |\n|---|---|---|\n", "# 제목\n\n앞 문단\n\n")] {
        let corpus = format!("{pre}{head}{body}");
        for (width, bg, py) in [(100, false, 0), (40, true, 1), (24, false, 0)] {
            used += check_tail_stream("표", &corpus, TailCfg { width, padding_y: py, bg, step: 1, every: 1, dense: None });
        }
    }
    // 블록이 닫히는 순간: 빈 줄·문단·인용·제목·코드·목록이 이어 붙는다.
    for tailtext in ["\n\n뒤 문단", "\n\n\n뒤 문단\n", "\n> 인용\n", "\n# 제목\n", "\n```\n코드\n```\n", "\n- 목록\n- 둘\n", "\n---\n뒤", "\n    들여쓴\n", "\n   \n", "\n\t\n"] {
        let corpus = format!("앞\n\n| a | b |\n|---|---|\n| 1 | 2 |\n| 33333 | 4 |{tailtext}");
        for (width, bg, py) in [(100, false, 0), (30, true, 1)] {
            used += check_tail_stream("표 닫힘", &corpus, TailCfg { width, padding_y: py, bg, step: 1, every: 1, dense: None });
        }
    }
    assert!(used > 200, "표 꼬리 증분이 거의 쓰이지 않았다: {used}");
    eprintln!("표 꼬리 증분 사용 {used}회");
}

#[test]
fn 마크다운_코드_꼬리_증분은_전체_렌더와_같다() {
    let mut used = 0;
    let code_lines = ["let a = 1;", "", "  들여쓴 줄 // 한글 주석", "fn main() {}", "```x", "``", "`` `", "~~~", "    ", "\t탭", "last"];
    let mut body = String::new();
    for i in 0..30 {
        body.push_str(code_lines[(i * 5 + i / 4) % code_lines.len()]);
        body.push('\n');
    }
    for open in ["```rust\n", "```\n", "````rust extra\n", "~~~py\n", "```c++ x\n"] {
        for pre in ["", "앞 문단\n\n"] {
            let corpus = format!("{pre}{open}{body}");
            for (width, bg, py) in [(100, false, 0), (30, true, 1)] {
                used += check_tail_stream("코드", &corpus, TailCfg { width, padding_y: py, bg, step: 1, every: 1, dense: None });
            }
        }
    }
    // 블록이 닫히는 순간과 그 뒤에 이어지는 글.
    for close in ["```", "```\n", "```\n\n뒤 문단", "```   \n뒤", "  ```\n", "````\n", "```\n\n\n표\n"] {
        let corpus = format!("앞\n\n```rust\nlet x = 1;\n\nlet y = \"s\";\n{close}");
        for (width, bg, py) in [(100, false, 0), (20, true, 1)] {
            used += check_tail_stream("코드 닫힘", &corpus, TailCfg { width, padding_y: py, bg, step: 1, every: 1, dense: None });
        }
    }
    // 강조 상한(2000줄)을 넘는 순간 안내 줄과 코드 색 줄로 바뀐다.
    let mut big = String::from("```rust\n");
    for i in 0..2100 {
        big.push_str(&format!("let v{i} = {i};\n"));
    }
    let at = "```rust\n".len() + (0..1995).map(|i| format!("let v{i} = {i};\n").len()).sum::<usize>();
    used += check_tail_stream("코드 상한", &big, TailCfg { width: 60, padding_y: 0, bg: false, step: 40, every: 20, dense: Some((at, at + 400)) });
    assert!(used > 200, "코드 꼬리 증분이 거의 쓰이지 않았다: {used}");
    eprintln!("코드 꼬리 증분 사용 {used}회");
}
