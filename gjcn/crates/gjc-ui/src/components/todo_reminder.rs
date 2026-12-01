//! 할 일 완료 알림(원본 `components/todo-reminder.ts`). 에이전트가 미완료 todo를 두고 멈췄을 때 보인다.

use std::rc::Rc;

use gjc_tui::component::{Component, Container, component_ref};
use gjc_tui::components::{Box as TuiBox, Spacer, Text};

use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

pub struct TodoReminderComponent {
    container: Container,
}

impl TodoReminderComponent {
    /// `todos`는 각 todo의 `content`.
    pub fn new(todos: &[String], attempt: usize, max_attempts: usize) -> Self {
        let mut container = Container::new();
        container.add_child(component_ref(Spacer::new(1)));
        let mut bx = TuiBox::new(1, 1, Some(Rc::new(|t| theme().inverse(&theme().fg(ThemeColor::Warning, t)))));
        let t = theme();
        let count = todos.len();
        let label = if count == 1 { "todo" } else { "todos" };
        let header = format!("{} {count} incomplete {label} - reminder {attempt}/{max_attempts}", t.icon().warning);
        bx.add_child(component_ref(Text::new(header, 0, 0, None)));
        bx.add_child(component_ref(Spacer::new(1)));
        let list = todos.iter().map(|c| format!("  {} {c}", t.checkbox().unchecked)).collect::<Vec<_>>().join("\n");
        bx.add_child(component_ref(Text::new(t.italic(&list), 0, 0, None)));
        container.add_child(component_ref(bx));
        Self { container }
    }
}

impl Component for TodoReminderComponent {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.container.render(width)
    }
    fn invalidate(&mut self) {
        self.container.invalidate_all();
    }
    fn dispose(&mut self) {
        self.container.dispose_all();
    }
    fn name(&self) -> &'static str {
        "TodoReminderComponent"
    }
}
