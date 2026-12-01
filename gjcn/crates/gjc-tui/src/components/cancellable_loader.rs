//! Esc로 취소할 수 있는 로더(원본 `components/cancellable-loader.ts`).
//! `AbortSignal` 대신 `aborted()` 플래그와 `on_abort` 콜백을 둔다.

use super::loader::Loader;
use crate::component::Component;
use crate::keybindings::with_keybindings;

pub struct CancellableLoader {
    pub loader: Loader,
    aborted: bool,
    pub on_abort: Option<Box<dyn FnMut()>>,
}

impl CancellableLoader {
    pub fn new(loader: Loader) -> Self {
        Self { loader, aborted: false, on_abort: None }
    }
    pub fn aborted(&self) -> bool {
        self.aborted
    }
}

impl Component for CancellableLoader {
    fn render(&mut self, width: usize) -> Vec<String> {
        self.loader.render(width)
    }
    fn handle_input(&mut self, data: &str) -> bool {
        if with_keybindings(|kb| kb.matches(data, "tui.select.cancel")) {
            self.aborted = true;
            if let Some(f) = self.on_abort.as_mut() {
                f();
            }
        }
        true
    }
    fn invalidate(&mut self) {
        self.loader.invalidate();
    }
    fn dispose(&mut self) {
        self.loader.stop();
    }
    fn name(&self) -> &'static str {
        "CancellableLoader"
    }
}
