//! 그림·설정 목록·탭 막대·비밀 입력 대조(원본 bun 시나리오 픽스처).
mod common;
use common::{Tally, b, fixture, n, s};
use gjc_tui::component::Component;
use gjc_tui::components::image::*;
use gjc_tui::components::{
    Image, ImageOptions, ImageTheme, SecretInput, SettingItem, SettingsList, SettingsListTheme, SubmenuDone, SubmenuFactory, Tab, TabBar, TabBarTheme,
};
use gjc_tui::terminal_capabilities::{ImageProtocol, TerminalId, TerminalInfo, known_terminal, with_terminal_graphics_fallback};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::rc::Rc;

const E: &str = "\x1b";

fn lines(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|x| s(x).to_string()).collect()
}

fn opt_u32(v: &Value) -> Option<u32> {
    v.as_u64().map(|x| x as u32)
}

fn dims_json(d: Option<ImageDimensions>) -> Value {
    match d {
        Some(d) => json!({"widthPx": d.width_px, "heightPx": d.height_px}),
        None => Value::Null,
    }
}

#[test]
fn 그림_크기() {
    let mut t = Tally::default();
    for (i, c) in fixture("img_dims").as_array().unwrap().iter().enumerate() {
        t.check(|| format!("dims#{i}"), c[2].clone(), dims_json(get_image_dimensions(s(&c[1]), s(&c[0]))));
    }
    t.finish("그림 크기 읽기");
}

fn res_json(r: Result<String, String>) -> Value {
    match r {
        Ok(v) => json!({"ok": v}),
        Err(_) => json!({"err": "Invalid RFC 4648 base64"}),
    }
}

#[test]
fn 그림_부호화() {
    let mut t = Tally::default();
    for (i, c) in fixture("img_enc").as_array().unwrap().iter().enumerate() {
        let ctx = || format!("enc#{i} {}", c.to_string().chars().take(80).collect::<String>());
        match s(&c[0]) {
            "id" => t.check(ctx, c[2].clone(), json!(kitty_image_id(s(&c[1])))),
            "trans" => t.check(ctx, c[3].clone(), res_json(encode_kitty_transmission(s(&c[1]), s(&c[2])))),
            "kitty" => {
                let o = &c[2];
                let opts = KittyOptions { columns: opt_u32(&o["columns"]), rows: opt_u32(&o["rows"]), image_id: opt_u32(&o["imageId"]), placement_id: opt_u32(&o["placementId"]) };
                t.check(ctx, c[3].clone(), res_json(encode_kitty(s(&c[1]), opts)));
            }
            "transmit" => t.check(ctx, c[3].clone(), res_json(encode_kitty_transmit(s(&c[1]), c[2].as_u64().unwrap() as u32))),
            "iterm2" => {
                let o = &c[2];
                let st = |v: &Value| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|x| x.to_string()));
                let opts = ITerm2Options { width: st(&o["width"]), height: st(&o["height"]), name: o["name"].as_str().map(str::to_string), preserve_aspect_ratio: o["preserveAspectRatio"].as_bool(), inline: o["inline"].as_bool() };
                t.check(ctx, c[3].clone(), res_json(encode_iterm2(s(&c[1]), &opts)));
            }
            "place" => t.check(ctx, c[1].clone(), json!(encode_kitty_placement(1, 2, 3, 4))),
            "rows" => {
                let v = |k: usize| c[k].as_u64().unwrap() as u32;
                t.check(
                    ctx,
                    c[6].clone(),
                    json!(calculate_image_rows(ImageDimensions { width_px: v(1), height_px: v(2) }, v(3), CellDimensions { width_px: v(4), height_px: v(5) })),
                );
            }
            other => panic!("{other}"),
        }
    }
    t.finish("그림 부호화");
}

#[test]
fn 그림_컴포넌트() {
    let mut t = Tally::default();
    // 배치 번호는 프로세스(스레드) 안 생성 순서로 정해지므로 시나리오를 한 시험에서 픽스처 순서대로 돌린다.
    for (i, sc) in fixture("img_scen").as_array().unwrap().iter().enumerate() {
        let cfg = &sc[0];
        let proto = |name: &str| -> TerminalInfo {
            let base = known_terminal(TerminalId::Base);
            let p = match name {
                "kitty" => Some(ImageProtocol::Kitty),
                "iterm2" => Some(ImageProtocol::Iterm2),
                "sixel" => Some(ImageProtocol::Sixel),
                _ => None,
            };
            TerminalInfo::new(base.id, p, false, false, base.notify_protocol)
        };
        let mut term = proto(s(&cfg["proto"]));
        reset_kitty_transmissions();
        set_cell_dimensions(CellDimensions { width_px: n(&cfg["cell"]["widthPx"]) as u32, height_px: n(&cfg["cell"]["heightPx"]) as u32 });
        let data = s(&cfg["data"]).to_string();
        let explicit = cfg["explicitDims"].as_object().map(|o| ImageDimensions { width_px: o["widthPx"].as_u64().unwrap() as u32, height_px: o["heightPx"].as_u64().unwrap() as u32 });
        let o = &cfg["opts"];
        let refetch_data = data.clone();
        let opts = ImageOptions {
            max_width_cells: o["maxWidthCells"].as_f64(),
            max_height_cells: o["maxHeightCells"].as_f64(),
            filename: o["filename"].as_str().map(str::to_string),
            refetch: b(&o["refetch"]).then(|| -> Rc<dyn Fn() -> String> { Rc::new(move || refetch_data.clone()) }),
        };
        let transmitted = Rc::new(RefCell::new(Vec::<String>::new()));
        let tr = transmitted.clone();
        set_kitty_transmit_writer(Rc::new(move |s: &str| tr.borrow_mut().push(s.to_string())));
        let mut img = Image::new(&data, s(&cfg["mime"]), ImageTheme { fallback_color: Rc::new(|s: &str| format!("{E}[33m{s}{E}[39m")) }, opts, explicit);
        img.set_terminal_info(term);
        let scope = n(&cfg["fallbackScope"]);
        for (j, st) in sc[1].as_array().unwrap().iter().enumerate() {
            match s(&st[0]) {
                "invalidate" => img.invalidate(),
                "proto" => {
                    term = proto(s(&st[1]));
                    img.set_terminal_info(term);
                }
                "render" => {
                    let w = n(&st[1]);
                    transmitted.borrow_mut().clear();
                    let got = if scope == 0 { img.render(w) } else { with_terminal_graphics_fallback(scope == 2, || img.render(w)) };
                    let ctx = || format!("image#{i}.{j} w={w} cfg={cfg}");
                    t.check(ctx, lines(&st[2]), got);
                    t.check(ctx, lines(&st[3]), transmitted.borrow().clone());
                    t.check(ctx, b(&st[4]), img.retained_base64_data().is_none());
                }
                other => panic!("{other}"),
            }
        }
    }
    t.finish("Image 컴포넌트");
}

// ── 설정 목록 ──
struct Sub {
    cur: String,
    stored: String,
    done: SubmenuDone,
    log: Rc<RefCell<Vec<String>>>,
}

impl Component for Sub {
    fn render(&mut self, width: usize) -> Vec<String> {
        vec![format!("sub:{}:{}:{width}", json!(self.cur), json!(self.stored))]
    }
    fn handle_input(&mut self, d: &str) -> bool {
        self.log.borrow_mut().push(d.to_string());
        match d {
            "y" => (self.done)(Some("picked".into()), None),
            "k" => (self.done)(Some("ignored".into()), Some(false)),
            "n" => (self.done)(None, None),
            "z" => (self.done)(Some("z".into()), Some(true)),
            _ => {}
        }
        true
    }
    fn invalidate(&mut self) {
        self.log.borrow_mut().push("inv".into());
    }
}

fn build_item(sp: &Value, log: &Rc<RefCell<Vec<String>>>) -> SettingItem {
    let log = log.clone();
    SettingItem {
        id: s(&sp["id"]).to_string(),
        label: s(&sp["label"]).to_string(),
        current_value: s(&sp["currentValue"]).to_string(),
        description: sp["description"].as_str().map(str::to_string),
        values: sp["values"].as_array().map(|a| a.iter().map(|v| s(v).to_string()).collect()),
        submenu: sp["submenu"].as_bool().unwrap_or(false).then(|| -> SubmenuFactory {
            Rc::new(move |cur: &str, done: SubmenuDone, stored: &str| Box::new(Sub { cur: cur.to_string(), stored: stored.to_string(), done, log: log.clone() }) as Box<dyn Component>)
        }),
    }
}

#[test]
fn 설정_목록() {
    let mut t = Tally::default();
    for (i, sc) in fixture("wid_settings").as_array().unwrap().iter().enumerate() {
        let spec = &sc[0];
        let events = Rc::new(RefCell::new(Vec::<String>::new()));
        let sub_log = Rc::new(RefCell::new(Vec::<String>::new()));
        let items: Vec<SettingItem> = spec["specs"].as_array().unwrap().iter().map(|x| build_item(x, &sub_log)).collect();
        let theme = SettingsListTheme {
            label: Rc::new(|t, sel| format!("{E}[{}m{t}{E}[0m", if sel { 1 } else { 2 })),
            value: Rc::new(|t, sel| format!("{E}[{}m{t}{E}[0m", if sel { 36 } else { 90 })),
            description: Rc::new(|t| format!("{E}[3m{t}{E}[23m")),
            cursor: "→ ".into(),
            hint: Rc::new(|t| format!("{E}[2m{t}{E}[22m")),
        };
        let (e1, e2, e3) = (events.clone(), events.clone(), events.clone());
        let mut sl = SettingsList::new(
            items,
            n(&spec["maxVisible"]),
            theme,
            Box::new(move |id, v| e1.borrow_mut().push(format!("change:{id}={}", json!(v)))),
            Box::new(move || e2.borrow_mut().push("cancel".into())),
            Some(Box::new(move |it| e3.borrow_mut().push(format!("sel:{}", it.map_or("-", |i| i.id.as_str()))))),
            n(&spec["descRows"]),
        );
        for (j, st) in sc[1].as_array().unwrap().iter().enumerate() {
            let ctx = || format!("settings#{i}.{j} {}", st[0]);
            if st[0].as_str() == Some("init") {
                t.check(ctx, lines(&st[2]), sl.render(n(&st[1])));
                t.check(ctx, lines(&st[3]), events.borrow().clone());
                events.borrow_mut().clear();
                continue;
            }
            let op = &st[0];
            match s(&op[0]) {
                "setItems" => sl.set_items(op[1].as_array().unwrap().iter().map(|x| build_item(x, &sub_log)).collect()),
                "update" => sl.update_value(s(&op[1]), s(&op[2])),
                "invalidate" => sl.invalidate(),
                "key" => {
                    sl.handle_input(s(&op[1]));
                }
                other => panic!("{other}"),
            }
            let w = n(&st[4]);
            t.check(ctx, lines(&st[1]), sl.render(w));
            t.check(ctx, lines(&st[2]), events.borrow().clone());
            t.check(ctx, lines(&st[3]), sub_log.borrow().clone());
            events.borrow_mut().clear();
            sub_log.borrow_mut().clear();
        }
    }
    t.finish("SettingsList");
}

// ── 탭 막대 ──
#[test]
fn 탭_막대() {
    let mut t = Tally::default();
    for (i, sc) in fixture("wid_tabbar").as_array().unwrap().iter().enumerate() {
        let spec = &sc[0];
        let tabs: Vec<Tab> = spec["tl"].as_array().unwrap().iter().map(|x| Tab { id: s(&x["id"]).into(), label: s(&x["label"]).into() }).collect();
        let theme = TabBarTheme {
            label: Rc::new(|t| format!("{E}[1m{t}{E}[22m")),
            active_tab: Rc::new(|t| format!("{E}[7m{t}{E}[27m")),
            inactive_tab: Rc::new(|t| format!("{E}[2m{t}{E}[22m")),
            hint: Rc::new(|t| format!("{E}[90m{t}{E}[39m")),
        };
        let mut tb = TabBar::new(s(&spec["label"]), tabs, theme, spec["init"].as_i64().unwrap(), spec["hint"].as_str());
        let events = Rc::new(RefCell::new(Vec::<String>::new()));
        let e = events.clone();
        tb.on_tab_change = Some(Box::new(move |tab, idx| e.borrow_mut().push(format!("{}@{idx}", tab.id))));
        t.check(|| format!("tabbar#{i} init"), lines(&sc[1]), tb.render(20));
        for (j, st) in sc[2].as_array().unwrap().iter().enumerate() {
            let desc = &st[0];
            let mut handled = Value::Null;
            match s(&desc[0]) {
                "set" => tb.set_active_index(desc[1].as_i64().unwrap()),
                "next" => tb.next_tab(),
                "prev" => tb.prev_tab(),
                "key" => handled = json!(tb.handle_input(s(&desc[1]))),
                other => panic!("{other}"),
            }
            let ctx = || format!("tabbar#{i}.{j} {desc}");
            t.check(ctx, st[1].clone(), handled);
            t.check(ctx, st[2].as_i64().unwrap(), tb.active_index());
            t.check(ctx, st[3].clone(), tb.active_tab().map_or(Value::Null, |t| json!(t.id)));
            t.check(ctx, lines(&st[5]), events.borrow().clone());
            events.borrow_mut().clear();
        }
    }
    t.finish("TabBar");
}

// ── 비밀 입력 ──
#[test]
fn 비밀_입력() {
    let mut t = Tally::default();
    for (i, sc) in fixture("wid_secret").as_array().unwrap().iter().enumerate() {
        let mut si = SecretInput::new(sc[0].as_str());
        let events = Rc::new(RefCell::new(Vec::<String>::new()));
        let e = events.clone();
        si.on_submit = Some(Box::new(move |mut v| {
            let a = v.consume();
            let b = v.consume();
            e.borrow_mut().push(format!("submit:{}:{}", json!(a), json!(b)));
        }));
        let e = events.clone();
        si.on_escape = Some(Box::new(move || e.borrow_mut().push("escape".into())));
        let w = n(&sc[2]);
        for (j, st) in sc[3].as_array().unwrap().iter().enumerate() {
            match st[0].as_array().map(|a| s(&a[0])) {
                Some("clear") => si.clear(),
                Some("dispose") => si.dispose(),
                _ => {
                    si.handle_input(s(&st[0]));
                }
            }
            si.focused = true;
            let f = si.render(w);
            si.focused = false;
            let u = si.render(w);
            let ctx = || format!("secret#{i}.{j} {}", st[0]);
            t.check(ctx, lines(&st[1]), f);
            t.check(ctx, lines(&st[2]), u);
            t.check(ctx, lines(&st[3]), events.borrow().clone());
            events.borrow_mut().clear();
        }
    }
    t.finish("SecretInput");
}
