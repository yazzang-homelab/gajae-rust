//! 압축형 선택기 공용 테두리·목록 틀(원본 `components/chrome.ts`).

use std::cell::RefCell;
use std::rc::Rc;

use gjc_tui::component::{ComponentRef, Container, component_ref};
use gjc_tui::components::{SelectItem, SelectList};
use gjc_tui::components::select_list::SelectListLayout;

use super::dynamic_border::DynamicBorder;
use super::dynamic_theme_text::DynamicThemeText;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_select_list_theme;

/// 항목을 받는 선택 콜백.
pub type SelectItemHandler = Box<dyn FnMut(&SelectItem)>;

#[derive(Default)]
pub struct FramedSelectOptions {
    pub max_visible: Option<usize>,
    pub selected_value: Option<String>,
    pub on_select: Option<SelectItemHandler>,
    pub on_cancel: Option<Box<dyn FnMut()>>,
    pub on_selection_change: Option<SelectItemHandler>,
}

pub struct FramedSelect {
    pub container: Container,
    pub select_list: Rc<RefCell<SelectList>>,
}

/// 원본 `FramedSelect`.
pub fn framed_select(title: Option<&str>, items: &[SelectItem], opts: FramedSelectOptions) -> FramedSelect {
    let mut container = Container::new();
    container.add_child(component_ref(DynamicBorder::new(None)));
    if let Some(title) = title.filter(|t| !t.is_empty()) {
        let title = title.to_string();
        container.add_child(component_ref(DynamicThemeText::new(move || {
            let t = theme();
            t.bold(&t.fg(ThemeColor::Accent, &title))
        })));
    }
    let max_visible = opts.max_visible.unwrap_or_else(|| items.len().min(10));
    let select_list = Rc::new(RefCell::new(SelectList::new(items.to_vec(), max_visible, Rc::new(get_select_list_theme), SelectListLayout::default())));
    if let Some(v) = &opts.selected_value
        && let Some(i) = items.iter().position(|it| &it.value == v)
    {
        select_list.borrow_mut().set_selected_index(i as i64);
    }
    {
        let mut sl = select_list.borrow_mut();
        let mut on_select = opts.on_select;
        sl.on_select = Some(Box::new(move |item| {
            if let Some(f) = on_select.as_mut() {
                f(item);
            }
        }));
        let mut on_cancel = opts.on_cancel;
        sl.on_cancel = Some(Box::new(move || {
            if let Some(f) = on_cancel.as_mut() {
                f();
            }
        }));
        if opts.on_selection_change.is_some() {
            sl.on_selection_change = opts.on_selection_change;
        }
    }
    let list_ref: ComponentRef = select_list.clone();
    container.add_child(list_ref);
    container.add_child(component_ref(DynamicBorder::new(None)));
    FramedSelect { container, select_list }
}

