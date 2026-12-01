//! 살아 있는 세션에 `/model`이 보여 줄 카드를 찍는다: `models <cwd> [묶음]`.
//! 세션을 바꾸지 않는다(조회 Q10·Q29만 한다).

use gjc_bridge::commands;
use gjc_bridge::host::{Host, live_endpoints};
use serde_json::Value;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let Some(cwd) = args.next().map(PathBuf::from) else {
        eprintln!("사용법: models <cwd> [묶음]");
        return ExitCode::from(2);
    };
    let provider = args.next();
    let Some(endpoint) = live_endpoints(&cwd).into_iter().next() else {
        eprintln!("살아 있는 세션이 없습니다");
        return ExitCode::FAILURE;
    };
    let host = Host::new(&cwd, &endpoint.session_id);
    let (catalog, active) = match (host.query("Q10"), host.query("Q29")) {
        (Ok(c), Ok(a)) => (c, a),
        (c, a) => {
            eprintln!("조회 실패: Q10 {:?} / Q29 {:?}", c.err().map(|e| e.to_string()), a.err().map(|e| e.to_string()));
            return ExitCode::FAILURE;
        }
    };
    let active: Vec<String> = active.iter().filter_map(|r| r.get("provider").and_then(Value::as_str)).map(str::to_string).collect();
    let total = catalog.len();
    let models = commands::usable_models(catalog, &active);
    println!("전체 카탈로그 {total}개, 쓸 수 있는 공급자 {active:?}, 쓸 수 있는 모델 {}개", models.len());
    let card = commands::model_menu(&models, provider.as_deref().unwrap_or_default());
    println!("[{}]\n{}", card.title, card.body);
    for menu in &card.menus {
        println!("메뉴 {} ({}개): {}", menu.id, menu.options.len(), menu.options.iter().map(|o| o.value.as_str()).collect::<Vec<_>>().join(", "));
    }
    if let Some(footer) = &card.footer {
        println!("바닥글: {footer}");
    }
    ExitCode::SUCCESS
}
