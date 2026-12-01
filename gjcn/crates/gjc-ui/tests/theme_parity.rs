//! 테마 대조: 원본 theme.ts를 bun으로 돌려 만든 픽스처(ui_theme*)와 바이트까지 견준다.
//! 생성: `FORCE_COLOR=3 GJC_CODING_AGENT_DIR=/tmp/tuiref/home/.gjc/agent HOME=/tmp/tuiref/home bun parity/tui/gen_fixtures.ts ui_theme`

mod common;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use common::{Tally, fixture, s};
use gjc_ui::color::{ColorMode, color_to_ansi};
use gjc_ui::theme::*;
use gjc_ui::theme_json::{ColorValue, SymbolPreset};
use gjc_ui::theme_keys::{THEME_COLOR_KEYS, ThemeBg, ThemeColor};
use gjc_ui::theme_state as st;
use serde_json::Value;

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| m.get(k).cloned()
}

fn mode_of(v: &str) -> ColorMode {
    if v == "256color" { ColorMode::Color256 } else { ColorMode::Truecolor }
}

fn preset_of(v: &str) -> SymbolPreset {
    SymbolPreset::parse(v).unwrap()
}

fn empty_dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn compare_colors(t: &mut Tally, ctx: &str, theme: &Theme, want: &Value) {
    for (k, v) in want["fg"].as_object().unwrap() {
        let c = ThemeColor::parse(k).unwrap_or_else(|| panic!("fg 키 {k}"));
        t.check(|| format!("{ctx} fg.{k}"), s(v).to_string(), theme.get_fg_ansi(c).to_string());
    }
    for (k, v) in want["bg"].as_object().unwrap() {
        let c = ThemeBg::parse(k).unwrap_or_else(|| panic!("bg 키 {k}"));
        t.check(|| format!("{ctx} bg.{k}"), s(v).to_string(), theme.get_bg_ansi(c).to_string());
    }
    let svg: Vec<(String, String)> = want["svg"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), s(v).to_string())).collect();
    t.check(|| format!("{ctx} svg"), svg, theme.get_svg_palette().to_vec());
    t.check(|| format!("{ctx} mode"), s(&want["mode"]).to_string(), theme.get_color_mode().as_str().to_string());
    t.check(|| format!("{ctx} preset"), s(&want["preset"]).to_string(), theme.get_symbol_preset().as_str().to_string());
}

fn compare_symbols(t: &mut Tally, ctx: &str, theme: &Theme, want: &Value) {
    for (k, v) in want["all"].as_object().unwrap() {
        t.check(|| format!("{ctx} {k}"), s(v).to_string(), theme.symbol(k).to_string());
    }
    let frames = |v: &Value| -> Vec<String> { v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect() };
    t.check(|| format!("{ctx} spinner status"), frames(&want["spinnerStatus"]), theme.get_spinner_frames(SpinnerType::Status));
    t.check(|| format!("{ctx} spinner activity"), frames(&want["spinnerActivity"]), theme.get_spinner_frames(SpinnerType::Activity));
    t.check(|| format!("{ctx} spinner default"), frames(&want["spinnerDefault"]), theme.spinner_frames());
    t.check(|| format!("{ctx} preset"), s(&want["preset"]).to_string(), theme.get_symbol_preset().as_str().to_string());
}

#[test]
fn 색_문자열_변환이_일치한다() {
    let mut t = Tally::default();
    for row in fixture("ui_color").as_array().unwrap() {
        let c = s(&row[0]);
        for (i, mode) in [(1, ColorMode::Truecolor), (2, ColorMode::Color256)] {
            let want = row[i].as_str();
            let got = color_to_ansi(c, mode);
            match (want, got) {
                (Some(w), Ok(g)) => t.check(|| format!("{c:?} {mode:?}"), w.to_string(), g),
                (None, Err(e)) => t.check(|| format!("{c:?} 오류문구"), format!("Invalid color value: {c}"), e),
                (w, g) => t.check(|| format!("{c:?} {mode:?} 성공여부"), format!("{w:?}"), format!("{g:?}")),
            }
        }
    }
    t.finish("ui_color");
}

#[test]
fn 내장_테마_색_해석이_일치한다() {
    let dir = empty_dir();
    let mut t = Tally::default();
    for row in fixture("ui_theme_colors").as_array().unwrap() {
        let (name, mode, blind) = (s(&row[0]), s(&row[1]), row[2].as_bool().unwrap());
        let opts = CreateThemeOptions { mode: Some(mode_of(mode)), symbol_preset_override: None, color_blind_mode: blind };
        let theme = load_theme(name, dir.path(), opts, &env_of(&[])).unwrap();
        compare_colors(&mut t, &format!("{name} {mode} blind={blind}"), &theme, &row[3]);
    }
    t.finish("ui_theme_colors");
}

#[test]
fn 내장_테마_기호가_일치한다() {
    let dir = empty_dir();
    let mut t = Tally::default();
    for row in fixture("ui_theme_symbols").as_array().unwrap() {
        let name = s(&row[0]);
        let preset = row[1].as_str().map(preset_of).or(Some(SymbolPreset::Unicode));
        let opts = CreateThemeOptions { mode: Some(ColorMode::Truecolor), symbol_preset_override: preset, color_blind_mode: false };
        let theme = load_theme(name, dir.path(), opts, &env_of(&[])).unwrap();
        compare_symbols(&mut t, &format!("{name} {:?}", row[1]), &theme, &row[2]);
    }
    t.finish("ui_theme_symbols");
}

fn export_of(json: &Result<gjc_ui::theme_json::ThemeJson, String>) -> Value {
    let Ok(j) = json else { return serde_json::json!({}) };
    let e = get_theme_export_colors(j);
    let mut m = serde_json::Map::new();
    if let Some(v) = e.page_bg {
        m.insert("pageBg".into(), v.into());
    }
    if let Some(v) = e.card_bg {
        m.insert("cardBg".into(), v.into());
    }
    if let Some(v) = e.info_bg {
        m.insert("infoBg".into(), v.into());
    }
    Value::Object(m)
}

#[test]
fn 내장_테마_정보가_일치한다() {
    let dir = empty_dir();
    let mut t = Tally::default();
    for row in fixture("ui_theme_info").as_array().unwrap() {
        let name = s(&row[0]);
        t.check(|| format!("{name} light"), row[1].as_bool().unwrap(), is_light_theme(Some(name), dir.path()));
        let json = load_theme_json(name, dir.path());
        t.check(|| format!("{name} export"), row[2].clone(), export_of(&json));
        let css: Vec<(String, String)> = row[3].as_object().unwrap().iter().map(|(k, v)| (k.clone(), s(v).to_string())).collect();
        t.check(|| format!("{name} css"), css, get_resolved_theme_colors(&json.unwrap()).unwrap());
    }
    t.finish("ui_theme_info");
}

#[test]
fn 사용자_테마_파일이_일치한다() {
    let dir = empty_dir();
    let themes = dir.path().join("themes");
    std::fs::create_dir_all(&themes).unwrap();
    let fx = fixture("ui_theme_custom");
    for f in fx["files"].as_array().unwrap() {
        std::fs::write(themes.join(format!("{}.json", s(&f[0]))), s(&f[1])).unwrap();
    }
    std::fs::write(themes.join("not-json.txt"), "x").unwrap();

    let mut t = Tally::default();
    for row in fx["results"].as_array().unwrap() {
        let name = s(&row[0]);
        for probe in row[1].as_array().unwrap() {
            let p = &probe[0];
            let preset = p.get("preset").and_then(|v| v.as_str()).map(preset_of).unwrap_or(SymbolPreset::Unicode);
            let opts = CreateThemeOptions { mode: Some(mode_of(s(&p["mode"]))), symbol_preset_override: Some(preset), color_blind_mode: p["blind"].as_bool().unwrap() };
            let ctx = format!("{name} {p}");
            let got = load_theme(name, &themes, opts, &env_of(&[]));
            let res = &probe[1];
            if res["success"].as_bool().unwrap() {
                match got {
                    Ok(theme) => {
                        compare_colors(&mut t, &ctx, &theme, &probe[2]);
                        compare_symbols(&mut t, &ctx, &theme, &probe[3]);
                    }
                    Err(e) => t.check(|| format!("{ctx} 성공 기대"), "성공".to_string(), e),
                }
            } else {
                let want = s(&res["error"]);
                match got {
                    Ok(_) => t.check(|| format!("{ctx} 실패 기대"), want.to_string(), "성공".to_string()),
                    // JSON 구문 오류 문구는 파서마다 달라 앞부분만 견준다.
                    Err(e) if want.starts_with("Failed to parse theme") => t.check(|| format!("{ctx} 구문오류 접두"), format!("Failed to parse theme {name}: SyntaxError: "), e.chars().take(want.find("SyntaxError").map(|i| i + "SyntaxError: ".len()).unwrap_or(0)).collect::<String>()),
                    Err(e) => t.check(|| format!("{ctx} 오류문구"), want.to_string(), e),
                }
            }
        }
        t.check(|| format!("{name} light"), row[2].as_bool().unwrap(), is_light_theme(Some(name), &themes));
        let json = load_theme_json(name, &themes);
        t.check(|| format!("{name} export"), row[3].clone(), export_of(&json));
        match (&row[4].get("ok"), &row[4].get("err")) {
            (Some(ok), _) => {
                let want: Vec<(String, String)> = ok.as_object().unwrap().iter().map(|(k, v)| (k.clone(), s(v).to_string())).collect();
                let got = json.as_ref().map_err(|e| e.clone()).and_then(get_resolved_theme_colors);
                t.check(|| format!("{name} css"), format!("{want:?}"), format!("{got:?}").replace("Ok(", "").trim_end_matches(')').to_string());
            }
            (_, Some(err)) => {
                let got = json.as_ref().map_err(|e| e.clone()).and_then(get_resolved_theme_colors);
                let want = s(err);
                match got {
                    Err(e) if want.contains("SyntaxError") => t.check(|| format!("{name} css 구문오류 접두"), want.split("SyntaxError").next().unwrap().to_string(), e.split("SyntaxError").next().unwrap().to_string()),
                    Err(e) if want.starts_with("Error: ") => t.check(|| format!("{name} css 오류"), want.trim_start_matches("Error: ").to_string(), e),
                    Err(e) => t.check(|| format!("{name} css 오류"), want.to_string(), e),
                    Ok(_) => t.check(|| format!("{name} css 오류 기대"), want.to_string(), "성공".to_string()),
                }
            }
            _ => unreachable!(),
        }
    }
    let missing = &fx["missing"];
    t.check(|| "missing".into(), s(&missing["error"]).to_string(), load_theme("does-not-exist", &themes, CreateThemeOptions::default(), &env_of(&[])).err().unwrap());
    let avail: Vec<String> = fx["available"].as_array().unwrap().iter().map(|x| s(x).to_string()).collect();
    t.check(|| "available".into(), avail, get_available_themes(&themes));
    let with_paths: Vec<(String, Option<String>)> = fx["withPaths"].as_array().unwrap().iter().map(|r| (s(&r[0]).to_string(), r[1].as_str().map(str::to_string))).collect();
    let got: Vec<(String, Option<String>)> = get_available_themes_with_paths(&themes).into_iter().map(|i| (i.name, i.path.map(|p| p.to_string_lossy().replace(&themes.to_string_lossy().to_string(), "<AGENT>/themes")))).collect();
    t.check(|| "withPaths".into(), with_paths, got);
    t.finish("ui_theme_custom");
}

fn red_claw() -> Theme {
    load_theme("red-claw", Path::new("/nonexistent"), CreateThemeOptions { mode: Some(ColorMode::Truecolor), ..Default::default() }, &env_of(&[])).unwrap()
}

#[test]
fn 테마_메서드가_일치한다() {
    let fx = fixture("ui_theme_methods");
    let th = red_claw();
    let mut t = Tally::default();
    for row in fx["styled"].as_array().unwrap() {
        let x = s(&row[0]);
        t.check(|| format!("fg {x:?}"), s(&row[1]).to_string(), th.fg(ThemeColor::Accent, x));
        t.check(|| format!("bg {x:?}"), s(&row[2]).to_string(), th.bg(ThemeBg::UserMessageBg, x));
        t.check(|| format!("bold {x:?}"), s(&row[3]).to_string(), th.bold(x));
        t.check(|| format!("italic {x:?}"), s(&row[4]).to_string(), th.italic(x));
        t.check(|| format!("underline {x:?}"), s(&row[5]).to_string(), th.underline(x));
        t.check(|| format!("strike {x:?}"), s(&row[6]).to_string(), th.strikethrough(x));
        t.check(|| format!("inverse {x:?}"), s(&row[7]).to_string(), th.inverse(x));
        t.check(|| "styledSymbol".into(), s(&row[8]).to_string(), th.styled_symbol("status.success", ThemeColor::Success));
    }
    for row in fx["thinking"].as_array().unwrap() {
        let l = s(&row[0]);
        t.check(|| format!("thinking {l:?}"), s(&row[1]).to_string(), th.get_thinking_border_color(l, "T"));
        t.check(|| "bash".into(), s(&row[2]).to_string(), th.get_bash_mode_border_color("B"));
        t.check(|| "python".into(), s(&row[3]).to_string(), th.get_python_mode_border_color("P"));
    }
    for row in fx["langIcons"].as_array().unwrap() {
        t.check(|| format!("lang {:?}", row[0]), s(&row[1]).to_string(), th.get_lang_icon(row[0].as_str()).to_string());
    }
    t.finish("ui_theme_methods");
}

#[test]
fn 전역_상태_기계가_일치한다() {
    let dir = empty_dir();
    let envmap: Rc<RefCell<HashMap<String, String>>> = Rc::new(RefCell::new(HashMap::from([("COLORTERM".to_string(), "truecolor".to_string())])));
    let em = envmap.clone();
    st::configure(dir.path(), st::ThemeEnv { get: Rc::new(move |k| em.borrow().get(k).cloned()), is_macos: false });
    st::init_theme(true, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    st::set_symbol_preset(SymbolPreset::Unicode);
    st::set_theme("red-claw", None).unwrap();

    let mut t = Tally::default();
    for (si, sc) in fixture("ui_theme_state").as_array().unwrap().iter().enumerate() {
        let changes = Rc::new(RefCell::new(0usize));
        let c2 = changes.clone();
        st::on_theme_change(Rc::new(move || *c2.borrow_mut() += 1));
        let demand: Rc<RefCell<Vec<bool>>> = Rc::new(RefCell::new(Vec::new()));
        let d2 = demand.clone();
        st::on_terminal_appearance_demand_change(Rc::new(move |n| d2.borrow_mut().push(n)));
        for (i, step) in sc.as_array().unwrap().iter().enumerate() {
            let op = &step["op"];
            let a = &op["a"];
            let ctx = format!("시나리오{si} 단계{i} {op}");
            let res: Result<(), String> = match s(&op["op"]) {
                "env" => {
                    for (k, v) in a.as_object().unwrap() {
                        envmap.borrow_mut().insert(k.clone(), s(v).to_string());
                    }
                    Ok(())
                }
                "init" => {
                    let arr = a.as_array().unwrap();
                    st::init_theme(true, None, Some(false), arr[0].as_str(), arr[1].as_str(), false);
                    Ok(())
                }
                "resize" => st::reevaluate_auto_theme(),
                "appearance" => st::on_terminal_appearance_change(if s(a) == "light" { st::Appearance::Light } else { st::Appearance::Dark }),
                "mapping" => {
                    let arr = a.as_array().unwrap();
                    st::set_auto_theme_mapping(if s(&arr[0]) == "light" { st::Appearance::Light } else { st::Appearance::Dark }, s(&arr[1]))
                }
                "set" => st::set_theme(s(a), None),
                "preview" => st::preview_theme(s(a)),
                "restore" => st::restore_theme_preview(s(a)),
                "enableAuto" => st::enable_auto_theme(),
                "instance" => {
                    st::set_theme_instance((*st::theme()).clone());
                    Ok(())
                }
                "preset" => {
                    st::set_symbol_preset(preset_of(s(a)));
                    Ok(())
                }
                "blind" => {
                    st::set_color_blind_mode(a.as_bool().unwrap());
                    Ok(())
                }
                other => panic!("모르는 단계 {other}"),
            };
            if let Some(want) = step["res"].as_object() {
                t.check(|| format!("{ctx} res"), want["success"].as_bool().unwrap(), res.is_ok());
                if let Some(e) = want.get("error") {
                    t.check(|| format!("{ctx} res.error"), s(e).to_string(), res.clone().err().unwrap_or_default());
                }
            }
            t.check(|| format!("{ctx} name"), s(&step["name"]).to_string(), st::get_current_theme_name().unwrap());
            t.check(|| format!("{ctx} accent"), s(&step["accent"]).to_string(), st::theme().get_fg_ansi(ThemeColor::Accent).to_string());
            t.check(|| format!("{ctx} settings"), s(&step["settings"]).to_string(), st::get_detected_theme_settings_path().to_string());
            t.check(|| format!("{ctx} changes"), step["changes"].as_u64().unwrap() as usize, *changes.borrow());
            let want_demand: Vec<bool> = step["demand"].as_array().unwrap().iter().map(|x| x.as_bool().unwrap()).collect();
            t.check(|| format!("{ctx} demand"), want_demand, demand.borrow().clone());
            t.check(|| format!("{ctx} preset"), step["preset"].as_str().map(str::to_string), st::get_symbol_preset_override().map(|p| p.as_str().to_string()));
            t.check(|| format!("{ctx} blind"), step["blind"].as_bool().unwrap(), st::get_color_blind_mode());
        }
        st::init_theme(true, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
        st::stop_theme_watcher();
        envmap.borrow_mut().insert("COLORFGBG".into(), String::new());
    }
    t.finish("ui_theme_state");
}

#[test]
fn 테마_키_목록이_원본과_같다() {
    // 생성 파일이 최신인지: 픽스처의 fg+bg 키 수와 THEME_COLOR_KEYS 길이가 같다.
    let row = &fixture("ui_theme_colors")[0][3];
    assert_eq!(row["fg"].as_object().unwrap().len() + row["bg"].as_object().unwrap().len(), THEME_COLOR_KEYS.len());
    let _ = ColorValue::Num(0);
}
