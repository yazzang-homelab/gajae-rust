//! `/debug`의 디버그 도구 선택기(원본 `debug/index.ts`의 `DebugSelectorComponent`):
//! DynamicBorder + 굵은 accent 제목(`Text(…, 1, 0)`) + `Spacer(1)` + 최대 7행 `SelectList` + DynamicBorder.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::{ComponentRef, Container, component_ref};
use gjc_tui::components::{SelectItem, SelectList, Spacer, Text};
use gjc_tui::components::select_list::SelectListLayout;

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_select_list_theme;

use super::chrome::SelectItemHandler;
use super::dynamic_border::DynamicBorder;

/// 원본 `DEBUG_MENU_ITEMS`(값, 라벨, 설명). 순서가 화면 순서다.
pub const DEBUG_MENU_ITEMS: &[(&str, &str, &str)] = &[
    ("open-artifacts", "Open: artifact folder", "Open session artifacts in file manager"),
    ("performance", "Report: performance issue", "Profile CPU, reproduce, then bundle"),
    ("work", "Profile: work scheduling", "Open flamegraph of last 30s"),
    ("dump", "Report: dump session", "Create report bundle immediately"),
    ("memory", "Report: memory issue", "Heap snapshot + bundle"),
    ("logs", "View: recent logs", "Show last 50 log entries"),
    ("system", "View: system info", "Show environment details"),
    ("raw-sse", "View: raw SSE stream", "Show live provider SSE frames"),
    ("transcript", "Export: TUI transcript", "Write visible TUI conversation to a temp txt"),
    ("clear-cache", "Clear: artifact cache", "Remove old session artifacts"),
];

pub struct DebugSelector {
    pub container: ComponentRef,
    pub select_list: Rc<RefCell<SelectList>>,
}

/// 원본 `DebugSelectorComponent` 생성자의 레이아웃(`SelectList`는 최대 7행).
pub fn debug_selector(on_select: SelectItemHandler, on_cancel: Box<dyn FnMut()>) -> DebugSelector {
    let items: Vec<SelectItem> = DEBUG_MENU_ITEMS
        .iter()
        .map(|(value, label, description)| SelectItem { value: value.to_string(), label: label.to_string(), description: Some(description.to_string()), ..Default::default() })
        .collect();
    let mut container = Container::new();
    container.add_child(component_ref(DynamicBorder::new(None)));
    container.add_child(component_ref(Text::new(theme().bold(&theme().fg(ThemeColor::Accent, "Debug Tools")), 1, 0, None)));
    container.add_child(component_ref(Spacer::new(1)));
    let select_list = Rc::new(RefCell::new(SelectList::new(items, 7, Rc::new(get_select_list_theme), SelectListLayout::default())));
    {
        let mut sl = select_list.borrow_mut();
        sl.on_select = Some(on_select);
        sl.on_cancel = Some(on_cancel);
    }
    let list_ref: ComponentRef = select_list.clone();
    container.add_child(list_ref);
    container.add_child(component_ref(DynamicBorder::new(None)));
    DebugSelector { container: component_ref(container), select_list }
}
