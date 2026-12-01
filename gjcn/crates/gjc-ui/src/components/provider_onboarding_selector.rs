//! `/provider` 온보딩 선택기(원본 `components/provider-onboarding-selector.ts`의 `ProviderOnboardingSelectorComponent`).
//!
//! 머리말(제목·안내)·선택지 네 개(이름 줄 + 설명 줄)·안내문(`formatModelOnboardingGuidance`, 호출 쪽이 넘긴다)·위/아래(처음↔끝 되돌아감)·Enter·취소 키를 그대로 옮겼다.

use gjc_tui::component::Component;
use gjc_tui::components::{Spacer, TruncatedText};
use gjc_tui::key_input::matches_key;

use super::dynamic_border::DynamicBorder;
use super::keybinding_matchers::matches_select_cancel;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;

/// 원본 `PROVIDER_ONBOARDING_OPTIONS`: (동작, 이름, 설명).
pub const PROVIDER_ONBOARDING_OPTIONS: [(&str, &str, &str); 4] = [
    ("custom-provider-wizard", "Add custom provider", "Configure an OpenAI- or Anthropic-compatible API provider interactively."),
    ("oauth-login", "Login with OAuth/subscription", "Open the interactive OAuth provider selector."),
    ("api-guide", "Add API-compatible provider", "Show the /provider add and gjc setup provider commands."),
    (
        "import-credentials",
        "Import existing credentials",
        "Detect and import Claude Code / Codex CLI / Kiro CLI logins already on this machine.",
    ),
];

pub struct ProviderOnboardingSelector {
    selected: usize,
    guidance: String,
    on_select: Box<dyn FnMut(&str)>,
    on_cancel: Box<dyn FnMut()>,
}

impl ProviderOnboardingSelector {
    pub fn new(guidance: String, on_select: Box<dyn FnMut(&str)>, on_cancel: Box<dyn FnMut()>) -> Self {
        Self { selected: 0, guidance, on_select, on_cancel }
    }
}

impl Component for ProviderOnboardingSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let width = width.max(1);
        let line = |text: String| TruncatedText::new(text, 0, 0).render(width);
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(Spacer::new(1).render(width));
        out.extend(line(t.bold("Provider onboarding")));
        out.extend(line(t.fg(ThemeColor::Muted, "  Choose how to configure models for this session.")));
        out.extend(Spacer::new(1).render(width));
        for (i, (_, label, description)) in PROVIDER_ONBOARDING_OPTIONS.iter().enumerate() {
            let selected = i == self.selected;
            let prefix = if selected { t.fg(ThemeColor::Accent, &format!("{} ", t.nav().cursor)) } else { "  ".to_string() };
            let label = if selected { t.fg(ThemeColor::Accent, label) } else { (*label).to_string() };
            out.extend(line(format!("{prefix}{label}")));
            out.extend(line(t.fg(ThemeColor::Muted, &format!("    {description}"))));
        }
        out.extend(Spacer::new(1).render(width));
        for guide in self.guidance.split('\n') {
            out.extend(line(t.fg(ThemeColor::Dim, &format!("  {guide}"))));
        }
        out.extend(Spacer::new(1).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        let n = PROVIDER_ONBOARDING_OPTIONS.len();
        if matches_key(data, "up") {
            self.selected = if self.selected == 0 { n - 1 } else { self.selected - 1 };
        } else if matches_key(data, "down") {
            self.selected = (self.selected + 1) % n;
        } else if matches_key(data, "enter") {
            (self.on_select)(PROVIDER_ONBOARDING_OPTIONS[self.selected].0);
        } else if matches_select_cancel(data) {
            (self.on_cancel)();
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "ProviderOnboardingSelectorComponent"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn 위아래는_되돌아가고_엔터는_동작을_넘긴다() {
        crate::theme_state::configure("/nonexistent-themes", crate::theme_state::ThemeEnv { get: Rc::new(|_| None), is_macos: false });
        crate::theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
        let got = Rc::new(RefCell::new(Vec::<String>::new()));
        let g = got.clone();
        let mut s = ProviderOnboardingSelector::new("a\nb".into(), Box::new(move |v| g.borrow_mut().push(v.into())), Box::new(|| {}));
        s.handle_input("\x1b[A");
        s.handle_input("\r");
        s.handle_input("\x1b[B");
        s.handle_input("\x1b[B");
        s.handle_input("\r");
        assert_eq!(*got.borrow(), vec!["import-credentials".to_string(), "oauth-login".to_string()]);
        let plain: Vec<String> = s.render(80).iter().map(|l| gjc_core::sanitize::strip_ansi(l)).collect();
        assert!(plain.iter().any(|l| l.ends_with("Login with OAuth/subscription") && l.contains(' ')));
        assert!(plain.iter().any(|l| l == "  b"));
    }
}
