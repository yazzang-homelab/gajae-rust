//! `/usage` 명령(원본 `builtin-registry.ts`의 `/usage` spec): 그 밖의 인자는 `Usage: /usage [check]` 오류.
//! 인자 없이 캐시된 사용량 보고가 있으면 그래픽 패널(원본 `handleUsageCommand` → `renderUsageReports`),
//! 아니면 텍스트 보고(원본 `buildUsageReportText`, `runtime.output` = `ctx.showStatus`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::terminal::Terminal;
use gjc_session::{CredentialEnv, ModelRegistry};
use gjc_tui::component::ComponentRef;
use gjc_tui::components::{Spacer, Text};

use crate::account_inventory::{self, InventoryInput};
use crate::runtime::Runtime;
use crate::usage_report::{self, LegacyUsage};

use super::driver::App;

/// 세션 파일의 엔트리 전체에서 사용량을 합산한다(원본 `getUsageStatistics`와 같은 범위).
fn legacy_usage(rt: &Runtime) -> LegacyUsage {
    let mut out = LegacyUsage::default();
    let Some(session) = rt.session.as_ref() else {
        return out;
    };
    for entry in session.entries().iter().filter(|e| e.kind == "message") {
        let Some([input, output, cache_read, cache_write, premium, cost]) = entry.field("message").and_then(crate::host::entry_usage) else {
            continue;
        };
        out.input += input;
        out.output += output;
        out.cache_read += cache_read;
        out.cache_write += cache_write;
        out.premium_requests += premium;
        out.cost += cost;
    }
    out
}

/// 원본 `handleTui`의 `/usage` 본체.
pub fn usage(app: &mut App, rt: &mut Runtime, args: &str) {
    let args = args.trim().to_lowercase();
    if !args.is_empty() && args != "check" {
        app.shared.chat.borrow_mut().show_error("Usage: /usage [check]");
        return;
    }
    let check = args == "check";

    let registry = match ModelRegistry::load(&app.paths) {
        Ok(r) => r,
        Err(e) => {
            app.shared.chat.borrow_mut().show_error(&e.to_string());
            return;
        }
    };
    let env = CredentialEnv::from_paths(&app.paths);
    let now_ms = gjc_core::now_ms() as f64;
    let input = InventoryInput {
        agent_db: &app.paths.agent_db(),
        registry: &registry,
        env: &env,
        home: app.paths.home(),
        runtime_key_provider: rt.runtime_key_provider(),
        provider: None,
        now_ms: Some(now_ms),
    };
    let snapshot = if check { account_inventory::check_inventory(&input) } else { account_inventory::build_inventory(&input) };

    // 원본: 인자 없을 때 캐시 보고서가 하나라도 있으면 그래픽 패널만 보이고 텍스트 보고는 찍지 않는다.
    let cached = if check { Vec::new() } else { usage_report::collect_cached_reports(&snapshot) };
    if !cached.is_empty() {
        let width = (app.term.columns() as i64 - 2).max(40) as usize;
        // 원본 `renderUsageReports(..., Date.now(), ...)`처럼 그리는 시점의 시각을 쓴다.
        let output = usage_report::render_usage_reports(&cached, gjc_core::now_ms() as f64, width);
        let spacer: ComponentRef = Rc::new(RefCell::new(Spacer::new(1)));
        app.shared.chat.borrow_mut().add(spacer);
        let text: ComponentRef = Rc::new(RefCell::new(Text::new(output, 1, 0, None)));
        app.shared.chat.borrow_mut().add(text);
        return;
    }

    let stats = legacy_usage(rt);
    // 원본 `renderAccountRows(snapshot.rows, Date.now(), checked)`: 렌더 시점 시각.
    let text = usage_report::build_usage_report_text(&snapshot, &stats, gjc_core::now_ms() as f64, check);
    app.shared.chat.borrow_mut().show_status(&text);
}
