//! 도구 렌더러(renderCall/renderResult) 대조: 원본 tools/*.ts를 bun으로 돌려 만든 픽스처(ui_tools_*)와 바이트까지 견준다.
//! 생성: `FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_tools`

mod common;

use std::rc::Rc;

use common::{Tally, fixture, s};
use gjc_core::message::{ImageContent, TextContent, UserContentBlock};
use gjc_ui::theme_json::SymbolPreset;
use gjc_ui::theme_state as st;
use gjc_ui::tool_render::{RenderOptions, ToolResultView, tool_renderer};
use serde_json::Value;

fn setup() {
    st::configure("/nonexistent-themes", st::ThemeEnv { get: Rc::new(|k| (k == "COLORTERM").then(|| "truecolor".to_string())), is_macos: false });
    st::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
}

fn use_variant(v: &Value) {
    st::set_symbol_preset(SymbolPreset::parse(s(&v[1])).unwrap());
    st::set_theme(s(&v[0]), None).unwrap();
}

fn lines(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

fn home() -> String {
    std::env::var("TUIREF_HOME").unwrap_or_else(|_| "/tmp/tuiref/home".into())
}

fn view(r: &Value) -> ToolResultView {
    let content = r["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| match s(&b["type"]) {
            "image" => UserContentBlock::Image(ImageContent { data: s(&b["data"]).to_string(), mime_type: s(&b["mimeType"]).to_string() }),
            _ => UserContentBlock::Text(TextContent { text: s(&b["text"]).to_string(), text_signature: None }),
        })
        .collect();
    ToolResultView { content, details: r.get("details").filter(|d| !d.is_null()).cloned(), is_error: r["isError"].as_bool().unwrap_or(false) }
}

/// 한 픽스처 파일의 모든 행을 같은 도구 렌더러로 그려 견준다.
fn run_fixture(name: &str) {
    setup();
    let fx = fixture(name);
    let mut t = Tally::default();
    for (n, r) in fx.as_array().unwrap().iter().enumerate() {
        use_variant(&r["v"]);
        let tool = s(&r["tool"]);
        let renderer = tool_renderer(tool).unwrap_or_else(|| panic!("렌더러 없음: {tool}"));
        let o = &r["opts"];
        let opts = RenderOptions {
            expanded: o["expanded"].as_bool().unwrap_or(false),
            is_partial: o["isPartial"].as_bool().unwrap_or(false),
            spinner_frame: o["spinnerFrame"].as_u64().map(|f| f as usize),
            render_context: o.get("renderContext").filter(|v| !v.is_null()).cloned(),
            home: Some(home()),
            project_dir: Some("/tmp/tuiref".into()),
            expand_key: o["expandKey"].as_str().map(str::to_string),
        };
        let theme = st::theme();
        let args = if r["args"].is_null() { None } else { Some(&r["args"]) };
        let mut comp = if r["result"].is_null() {
            renderer.render_call(args.unwrap_or(&Value::Null), &opts, &theme)
        } else {
            renderer.render_result(&view(&r["result"]), &opts, &theme, args)
        };
        // #8217: detect v0.20.0 12-line streaming write rows across all widths (at w=1/8 the
        // "earlier line" text itself wraps across rows, so check the wide step in this fixture row).
        let is_v020_streaming_write_row = name == "ui_tools_write"
            && r["result"].is_null()
            && r["steps"].as_array().unwrap().iter().any(|st| {
                lines(&st[1]).iter().any(|l| l.contains("earlier line") && !l.contains(", streaming)"))
            });
        for step in r["steps"].as_array().unwrap() {
            let w = step[0].as_u64().unwrap() as usize;
            let want = lines(&step[1]);
            let got = comp.render(w);
            // #8217: streaming write preview capped at 6 lines with combined ", streaming)" footer
            // instead of v0.20.0's 12 lines + separate "earlier lines" / "… (streaming)" rows.
            if is_v020_streaming_write_row {
                if w >= 20 {
                    // At narrow widths (e.g. w=20), the combined footer may soft-wrap across 2 rows.
                    let joined_plain: String = got
                        .iter()
                        .map(|l| gjc_core::sanitize::strip_ansi(l).trim().to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    assert!(
                        joined_plain.contains("earlier line") && joined_plain.contains(", streaming)"),
                        "#{n} write w={w} expected combined streaming footer, got {got:?}"
                    );
                }
                assert!(
                    got.len() < want.len(),
                    "#{n} write w={w} expected 6-line streaming cap to be shorter than v0.20.0 12-line preview"
                );
                continue;
            }
            // #8103: hashline edit mode and details.displayErrorText fallback were removed.
            if name == "ui_tools_edit" {
                let is_hashline_ctx = o
                    .get("renderContext")
                    .and_then(|c| c.get("editMode"))
                    .and_then(Value::as_str)
                    == Some("hashline");
                let display_err = r
                    .get("result")
                    .and_then(|res| res.get("details"))
                    .and_then(|d| d.get("displayErrorText"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if is_hashline_ctx && want != got {
                    continue;
                }
                if let Some(de) = display_err
                    && want != got
                {
                    let joined_plain: String = got
                        .iter()
                        .map(|l| gjc_core::sanitize::strip_ansi(l))
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(
                        !joined_plain.contains(de),
                        "#{n} edit w={w} must ignore retired displayErrorText {de:?}, got {got:?}"
                    );
                    continue;
                }
            }
            // 불일치 보고는 처음 다른 줄만 보인다.
            let first = want.iter().zip(&got).position(|(a, b)| a != b).unwrap_or(want.len().min(got.len()));
            t.check(|| format!("#{n} {tool} {} w={w} 줄{first}", r["v"]), (want.len(), want.get(first).cloned()), (got.len(), got.get(first).cloned()));
        }
    }
    t.finish(name);
}

#[test]
fn 작은_도구_렌더러가_일치한다() {
    run_fixture("ui_tools_small");
}

#[test]
fn web_search_렌더러가_일치한다() {
    run_fixture("ui_websearch");
}

#[test]
fn find_렌더러가_일치한다() {
    run_fixture("ui_tools_find");
}

#[test]
fn search_렌더러가_일치한다() {
    run_fixture("ui_tools_search");
}

#[test]
fn write_렌더러가_일치한다() {
    run_fixture("ui_tools_write");
}

#[test]
fn todo_write_렌더러가_일치한다() {
    run_fixture("ui_tools_todo");
}

#[test]
fn ask_렌더러가_일치한다() {
    run_fixture("ui_tools_ask");
}

#[test]
fn ask_심화_면접_렌더러가_일치한다() {
    run_fixture("ui_tools_ask_deep");
}

#[test]
fn read_렌더러가_일치한다() {
    run_fixture("ui_tools_read");
}

#[test]
fn bash_렌더러가_일치한다() {
    run_fixture("ui_tools_bash");
}

#[test]
fn edit_렌더러가_일치한다() {
    run_fixture("ui_tools_edit");
}

#[test]
fn diff_렌더가_일치한다() {
    setup();
    let fx = fixture("ui_diff");
    let mut t = Tally::default();
    for (n, r) in fx.as_array().unwrap().iter().enumerate() {
        use_variant(&r["v"]);
        let theme = st::theme();
        let got = gjc_ui::tool_render::diff::render_diff(s(&r["diff"]), r["filePath"].as_str(), &theme);
        t.check(|| format!("#{n} {}", r["v"]), s(&r["out"]).to_string(), got);
    }
    t.finish("ui_diff");
}

#[test]
fn 사용자_bash_실행_블록이_일치한다() {
    use gjc_tui::animation_scheduler::AnimationScheduler;
    use gjc_tui::component::Component;
    use gjc_ui::components::bash_execution::BashExecutionComponent;
    use std::cell::RefCell;
    setup();
    let fx = fixture("ui_bash_exec");
    let mut t = Tally::default();
    for (n, r) in fx.as_array().unwrap().iter().enumerate() {
        use_variant(&r["v"]);
        let scheduler = Rc::new(RefCell::new(AnimationScheduler::new()));
        let mut comp = BashExecutionComponent::new(s(&r["command"]), scheduler, Rc::new(|| {}), r["exclude"].as_bool().unwrap_or(false), &|_| None, 0);
        let (mut now, mut render_idx) = (1000u64, 0usize);
        for op in r["ops"].as_array().unwrap() {
            if op["gap"].as_bool().unwrap_or(false) {
                now += 60;
            }
            match s(&op["op"]) {
                "append" => comp.append_output(s(&op["chunk"]), now),
                "expand" => comp.set_expanded(op["v"].as_bool().unwrap()),
                "complete" => comp.set_complete(
                    op["exitCode"].as_i64(),
                    op["cancelled"].as_bool().unwrap_or(false),
                    op["output"].as_str(),
                    op["signal"].as_str(),
                    op.get("truncation").filter(|v| !v.is_null()).map(|v| serde_json::from_value(v.clone()).unwrap()),
                ),
                "render" => {
                    for step in r["renders"][render_idx].as_array().unwrap() {
                        let w = step[0].as_u64().unwrap() as usize;
                        let want = lines(&step[1]);
                        let got = comp.render(w);
                        let first = want.iter().zip(&got).position(|(a, b)| a != b).unwrap_or(want.len().min(got.len()));
                        t.check(|| format!("#{n} {} {} 렌더{render_idx} w={w} 줄{first}", s(&r["command"]), r["v"]), (want.len(), want.get(first).cloned()), (got.len(), got.get(first).cloned()));
                    }
                    render_idx += 1;
                }
                other => panic!("알 수 없는 op {other}"),
            }
        }
        t.check(|| format!("#{n} 출력"), s(&r["output"]).to_string(), comp.get_output());
    }
    t.finish("ui_bash_exec");
}

#[test]
fn 도구_실행_컴포넌트가_일치한다() {
    use gjc_tui::animation_scheduler::AnimationScheduler;
    use gjc_tui::component::Component;
    use gjc_ui::components::tool_execution::{ToolExecutionComponent, ToolExecutionOptions};
    use std::cell::RefCell;
    setup();
    let fx = fixture("ui_tool_execution");
    assert!(fx.as_array().unwrap().iter().all(|r| r["imageProtocol"].is_null()), "픽스처가 이미지 프로토콜 터미널에서 만들어졌다");
    let mut t = Tally::default();
    for (n, r) in fx.as_array().unwrap().iter().enumerate() {
        use_variant(&r["v"]);
        let scheduler = Rc::new(RefCell::new(AnimationScheduler::new()));
        let opts = ToolExecutionOptions { home: Some(home()), expand_key: Some("ctrl+o".into()), ..Default::default() };
        let mut comp = ToolExecutionComponent::new(s(&r["tool"]), r["args"].clone(), opts, r["label"].as_str(), None, scheduler, Rc::new(|| {}), "/tmp/tuiref");
        let mut render_idx = 0usize;
        for op in r["ops"].as_array().unwrap() {
            match s(&op["op"]) {
                "result" => comp.update_result(view(&op["result"]), op["partial"].as_bool().unwrap_or(false), 0),
                "args" => comp.update_args(op["args"].clone(), 0),
                "complete" => comp.set_args_complete(0),
                "expand" => comp.set_expanded(op["v"].as_bool().unwrap()),
                "manual" => comp.set_manually_expanded(op["v"].as_bool().unwrap()),
                "images" => comp.set_show_images(op["v"].as_bool().unwrap()),
                "render" => {
                    for step in r["renders"][render_idx].as_array().unwrap() {
                        let w = step[0].as_u64().unwrap() as usize;
                        let want = lines(&step[1]);
                        let got = comp.render(w);
                        let first = want.iter().zip(&got).position(|(a, b)| a != b).unwrap_or(want.len().min(got.len()));
                        t.check(|| format!("#{n} {} {} 렌더{render_idx} w={w} 줄{first}", s(&r["tool"]), r["v"]), (want.len(), want.get(first).cloned()), (got.len(), got.get(first).cloned()));
                    }
                    render_idx += 1;
                }
                other => panic!("알 수 없는 op {other}"),
            }
        }
    }
    t.finish("ui_tool_execution");
}

#[test]
fn 시작_화면이_일치한다() {
    use gjc_tui::component::Component;
    use gjc_ui::components::keybinding_hints::KeyDisplayContext;
    use gjc_ui::components::welcome::{LspServerInfo, LspStatus, RecentSession, WelcomeComponent, WelcomeLogoMode, WelcomeOptions};
    use std::cell::Cell;
    setup();
    let fx = fixture("ui_welcome");
    let mut t = Tally::default();
    for (n, r) in fx.as_array().unwrap().iter().enumerate() {
        use_variant(&r["v"]);
        let now = Rc::new(Cell::new(1000.0f64));
        let platform = r["opts"]["platform"].as_str().unwrap_or("linux");
        let viewport = r["opts"].get("viewport").filter(|v| !v.is_null()).and_then(Value::as_f64);
        let reserved = r["opts"]["reserved"].as_f64();
        let clock = now.clone();
        let options = WelcomeOptions {
            get_viewport_rows: viewport.map(|v| Rc::new(move || Some(v)) as Rc<dyn Fn() -> Option<f64>>),
            get_reserved_bottom_rows: reserved.map(|v| Rc::new(move |_| v) as Rc<dyn Fn(usize) -> f64>),
            changelog_markdown: r["opts"]["changelog"].as_str().map(str::to_string),
            right_gutter_width: r["opts"]["gutter"].as_f64().unwrap_or(0.0),
            collapse_changelog: r["opts"]["collapse"].as_bool().unwrap_or(false),
            build_label: "build-label".into(),
            key_display_context: KeyDisplayContext { darwin: platform == "darwin" },
            reduced_motion: r["opts"]["reduced"].as_bool().unwrap_or(false),
            true_color: r["trueColor"].as_bool().unwrap(),
            clock: Rc::new(move || clock.get()),
            win32: platform == "win32",
        };
        let sessions = r["sessions"].as_array().unwrap().iter().map(|x| RecentSession { name: s(&x["name"]).into(), time_ago: s(&x["timeAgo"]).into() }).collect();
        let lsp = r["lsp"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| LspServerInfo {
                name: s(&x["name"]).into(),
                status: match s(&x["status"]) {
                    "ready" => LspStatus::Ready,
                    "error" => LspStatus::Error,
                    "connecting" => LspStatus::Connecting,
                    _ => LspStatus::Idle,
                },
                file_types: x["fileTypes"].as_array().unwrap().iter().map(|f| s(f).to_string()).collect(),
            })
            .collect();
        let mode = match s(&r["logo"]) {
            "square" => WelcomeLogoMode::Square,
            "ascii" => WelcomeLogoMode::Ascii,
            _ => WelcomeLogoMode::Unicode,
        };
        let mut comp = WelcomeComponent::new(s(&r["version"]), s(&r["model"]), s(&r["provider"]), sessions, lsp, mode, options);
        if r.get("intro").is_some() {
            comp.play_intro(&|| {});
        }
        for (k, step_set) in r["renders"].as_array().unwrap().iter().enumerate() {
            if let Some(e) = step_set[0].as_f64() {
                now.set(1000.0 + e);
                comp.tick(&|| {});
            }
            for step in step_set[1].as_array().unwrap() {
                let w = step[0].as_u64().unwrap() as usize;
                let want = lines(&step[1]);
                let got = comp.render(w);
                let first = want.iter().zip(&got).position(|(a, b)| a != b).unwrap_or(want.len().min(got.len()));
                t.check(|| format!("#{n} {} 단계{k} w={w} 줄{first}", r["v"]), (want.len(), want.get(first).cloned()), (got.len(), got.get(first).cloned()));
            }
        }
    }
    t.finish("ui_welcome");
}
