//! `/tutorial`의 프리크션리스 온보딩 선택기(원본 `modes/components/frictionless-onboarding-selector.ts`).
//!
//! 두 컴포넌트를 그대로 옮겼다:
//! - `InterfaceLanguageSelectorComponent` → `InterfaceLanguageSelector`: 언어 네 개를 고르는 목록
//!   (Ctrl+D는 `app.exit` 바이트라 부모 편집기가 쓰므로 여기서 취소로 돌린다).
//! - `FrictionlessOnboardingSelectorComponent` → `FrictionlessOnboardingSelector`: 단계(`disclosure`·`manual`·`preview`)마다
//!   다른 선택지·요약·생략 경고를 그리고 위/아래(처음↔끝 되돌아감)·Enter·취소 키를 둔다.
//!
//! 원본은 컨테이너 자식으로 렌더한다; 여기서는 `render`가 같은 줄을 직접 만든다(공백 줄·커서·색은 같은 테마 호출).
//! 단계별 문구(`TEXT`)는 원본 표를 전부 옮겼고, 알 수 없는 언어는 원본처럼 영어로 돌린다.

use gjc_tui::component::Component;
use gjc_tui::components::select_list::SelectListLayout;
use gjc_tui::components::{SelectItem, SelectList, Spacer, TruncatedText};
use gjc_tui::key_input::matches_key;

use super::dynamic_border::DynamicBorder;
use super::keybinding_matchers::matches_select_cancel;
use crate::theme_keys::ThemeColor;
use crate::theme_state::theme;
use crate::theme_tui::get_select_list_theme;

/// 원본 `UI_LANGUAGE_CHOICES`: (언어 코드, 자기 이름 표기).
pub const UI_LANGUAGE_CHOICES: [(&str, &str); 4] = [("en", "English"), ("ko", "한국어"), ("zh", "简体中文"), ("ja", "日本語")];

/// 원본 `InterfaceLanguageSelectorComponent`.
pub struct InterfaceLanguageSelector {
    list: SelectList,
}

impl InterfaceLanguageSelector {
    pub fn new(mut on_select: Box<dyn FnMut(&str)>, on_cancel: Box<dyn FnMut()>) -> Self {
        let items: Vec<SelectItem> = UI_LANGUAGE_CHOICES.iter().map(|(value, label)| SelectItem { value: (*value).to_string(), label: (*label).to_string(), ..Default::default() }).collect();
        let n = items.len();
        let mut list = SelectList::new(items, n, std::rc::Rc::new(get_select_list_theme), SelectListLayout::default());
        list.on_select = Some(Box::new(move |item| {
            if UI_LANGUAGE_CHOICES.iter().any(|(v, _)| *v == item.value) {
                on_select(&item.value);
            }
        }));
        list.on_cancel = Some(on_cancel);
        Self { list }
    }
}

impl Component for InterfaceLanguageSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let width = width.max(1);
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(Spacer::new(1).render(width));
        out.extend(TruncatedText::new(t.bold("Choose your interface language / 언어를 선택하세요 / 选择界面语言 / インターフェース言語を選択"), 0, 0).render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(self.list.render(width));
        out.extend(Spacer::new(1).render(width));
        out.extend(TruncatedText::new(t.fg(ThemeColor::Dim, "↑/↓ select · Enter choose · Esc use English"), 0, 0).render(width));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        // 원본: `app.exit` 동작은 부모 편집기 몫이라 TUI 선택기 키 id가 아니다. Ctrl+D는 입력창이 빌 때의 기본 바이트다.
        if data == "\x04" {
            if let Some(f) = self.list.on_cancel.as_mut() {
                f();
            }
            return true;
        }
        self.list.handle_input(data)
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "InterfaceLanguageSelectorComponent"
    }
}

/// 원본 `FrictionlessOnboardingStage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Disclosure,
    Manual,
    Preview,
}

/// 원본 `FrictionlessOnboardingAction`(문자열로 넘긴다: `manual-migration`·`manual-learn` 포함).
pub type Action = &'static str;

struct Option_ {
    label: String,
    description: String,
    action: Action,
}

/// 원본 `FrictionlessOnboardingCopy`.
pub struct Copy {
    pub title: &'static str,
    pub disclosure: &'static str,
    pub analyze: &'static str,
    pub manual: &'static str,
    pub skip: &'static str,
    pub later: &'static str,
    pub apply: &'static str,
    pub preview: &'static str,
    pub migration: &'static str,
    pub learn: &'static str,
    pub no_changes: &'static str,
    pub controls: &'static str,
    pub confirm_title: &'static str,
    pub completed: &'static str,
    pub skipped: &'static str,
    pub persist_failed: &'static str,
}

const EN: Copy = Copy {
    title: "Frictionless onboarding",
    disclosure: "GJC checks Codex, Claude, OpenCode, OMP, and OMO directory metadata. Supported session content is analyzed only after Analyze; only the derived profile and completion state are retained.",
    analyze: "Analyze supported local evidence",
    manual: "Which GJC workflow do you want help with?",
    skip: "I'm experienced with GJC",
    later: "Later",
    apply: "Confirm this guided action",
    preview: "Preview — nothing has been applied",
    migration: "Map my existing workflow to GJC",
    learn: "Open the GJC command guide",
    no_changes: "No configuration changes selected",
    controls: "↑/↓ select · Enter choose · Esc cancel",
    confirm_title: "Apply the previewed onboarding action?",
    completed: "Onboarding action completed",
    skipped: "Onboarding skipped",
    persist_failed: "Onboarding state could not be saved; onboarding remains unresolved.",
};

const KO: Copy = Copy {
    title: "간편 온보딩",
    disclosure: "GJC는 Codex, Claude, OpenCode, OMP, OMO 디렉터리 메타데이터를 확인합니다. 지원되는 세션 내용은 분석을 선택한 뒤에만 처리하며, 파생된 프로필과 완료 상태만 저장합니다.",
    analyze: "지원되는 로컬 증거 분석",
    manual: "어떤 GJC 워크플로에 도움이 필요하신가요?",
    skip: "GJC에 익숙합니다",
    later: "나중에",
    apply: "이 안내 작업 확인",
    preview: "미리보기 — 아직 적용되지 않음",
    migration: "기존 워크플로를 GJC에 매핑",
    learn: "GJC 명령 안내 열기",
    no_changes: "선택된 설정 변경 없음",
    controls: "↑/↓ 선택 · Enter 확인 · Esc 취소",
    confirm_title: "미리 본 온보딩 작업을 적용할까요?",
    completed: "온보딩 작업 완료",
    skipped: "온보딩 건너뜀",
    persist_failed: "온보딩 상태를 저장하지 못했습니다. 온보딩은 미완료 상태로 유지됩니다.",
};

const JA: Copy = Copy {
    title: "簡単オンボーディング",
    disclosure: "GJCはCodex、Claude、OpenCode、OMP、OMOのディレクトリメタデータを確認します。対応セッションの内容は分析を選んだ後だけ処理し、派生プロフィールと完了状態だけを保存します。",
    analyze: "対応するローカル情報を分析",
    manual: "どのGJCワークフローを案内しますか？",
    skip: "GJCを使い慣れています",
    later: "後で",
    apply: "この案内操作を確認",
    preview: "プレビュー — まだ適用されていません",
    migration: "既存ワークフローをGJCに対応付ける",
    learn: "GJCコマンドガイドを開く",
    no_changes: "選択された設定変更はありません",
    controls: "↑/↓選択 · Enter決定 · Escキャンセル",
    confirm_title: "プレビューしたオンボーディング操作を適用しますか？",
    completed: "オンボーディング操作が完了しました",
    skipped: "オンボーディングをスキップしました",
    persist_failed: "オンボーディング状態を保存できませんでした。未完了のままです。",
};

const ZH: Copy = Copy {
    title: "轻松入门",
    disclosure: "GJC 会检查 Codex、Claude、OpenCode、OMP 和 OMO 的目录元数据。仅在选择分析后处理受支持的会话内容，并且只保留派生配置和完成状态。",
    analyze: "分析支持的本地信息",
    manual: "您希望获得哪种 GJC 工作流帮助？",
    skip: "我熟悉 GJC",
    later: "稍后",
    apply: "确认此引导操作",
    preview: "预览 — 尚未应用",
    migration: "将现有工作流映射到 GJC",
    learn: "打开 GJC 命令指南",
    no_changes: "未选择配置更改",
    controls: "↑/↓选择 · Enter确认 · Esc取消",
    confirm_title: "应用预览的入门操作？",
    completed: "入门操作已完成",
    skipped: "已跳过入门",
    persist_failed: "无法保存入门状态；入门仍未完成。",
};

const ES: Copy = Copy {
    title: "Incorporación sencilla",
    disclosure: "GJC revisa metadatos de directorios de Codex, Claude, OpenCode, OMP y OMO. Solo analiza sesiones compatibles después de elegir Analizar y conserva únicamente el perfil derivado y el estado de finalización.",
    analyze: "Analizar evidencia local compatible",
    manual: "¿Con qué flujo de GJC necesitas ayuda?",
    skip: "Tengo experiencia con GJC",
    later: "Más tarde",
    apply: "Confirmar esta acción guiada",
    preview: "Vista previa — aún no aplicada",
    migration: "Adaptar mi flujo existente a GJC",
    learn: "Abrir la guía de comandos de GJC",
    no_changes: "No hay cambios de configuración seleccionados",
    controls: "↑/↓ elegir · Enter confirmar · Esc cancelar",
    confirm_title: "¿Aplicar la acción de incorporación mostrada?",
    completed: "Acción de incorporación completada",
    skipped: "Incorporación omitida",
    persist_failed: "No se pudo guardar el estado; la incorporación sigue pendiente.",
};

const FR: Copy = Copy {
    title: "Configuration rapide",
    disclosure: "GJC vérifie les métadonnées des répertoires Codex, Claude, OpenCode, OMP et OMO. Le contenu des sessions compatibles n'est analysé qu'après votre choix, et seuls le profil dérivé et l'état d'achèvement sont conservés.",
    analyze: "Analyser les éléments locaux compatibles",
    manual: "Pour quel workflow GJC souhaitez-vous de l'aide ?",
    skip: "Je connais GJC",
    later: "Plus tard",
    apply: "Confirmer cette action guidée",
    preview: "Aperçu — rien n'est encore appliqué",
    migration: "Adapter mon workflow existant à GJC",
    learn: "Ouvrir le guide des commandes GJC",
    no_changes: "Aucune modification sélectionnée",
    controls: "↑/↓ choisir · Enter confirmer · Esc annuler",
    confirm_title: "Appliquer l'action d'accueil affichée ?",
    completed: "Action d'accueil terminée",
    skipped: "Accueil ignoré",
    persist_failed: "Impossible d'enregistrer l'état ; l'accueil reste inachevé.",
};

const DE: Copy = Copy {
    title: "Reibungsloser Einstieg",
    disclosure: "GJC prüft Verzeichnismetadaten von Codex, Claude, OpenCode, OMP und OMO. Unterstützte Sitzungsinhalte werden erst nach Analysieren verarbeitet; gespeichert werden nur das abgeleitete Profil und der Abschlussstatus.",
    analyze: "Unterstützte lokale Hinweise analysieren",
    manual: "Bei welchem GJC-Workflow benötigen Sie Hilfe?",
    skip: "Ich kenne GJC",
    later: "Später",
    apply: "Diese geführte Aktion bestätigen",
    preview: "Vorschau — noch nichts angewendet",
    migration: "Meinen bestehenden Workflow auf GJC abbilden",
    learn: "GJC-Befehlsübersicht öffnen",
    no_changes: "Keine Konfigurationsänderungen ausgewählt",
    controls: "↑/↓ wählen · Enter bestätigen · Esc abbrechen",
    confirm_title: "Die angezeigte Onboarding-Aktion anwenden?",
    completed: "Onboarding-Aktion abgeschlossen",
    skipped: "Onboarding übersprungen",
    persist_failed: "Onboarding-Status konnte nicht gespeichert werden; er bleibt offen.",
};

/// 원본 `getFrictionlessOnboardingCopy`: 없는 언어는 영어.
pub fn copy(language: &str) -> &'static Copy {
    match language {
        "ko" => &KO,
        "ja" => &JA,
        "zh" => &ZH,
        "es" => &ES,
        "fr" => &FR,
        "de" => &DE,
        _ => &EN,
    }
}

/// 원본 `FrictionlessOnboardingSelectorComponent`. `migration_map`·`omissions`는 `OnboardingProfile`의 같은 이름 필드다.
pub struct FrictionlessOnboardingSelector {
    selected: usize,
    options: Vec<Option_>,
    title: String,
    summary: String,
    omissions: Vec<String>,
    controls: String,
    on_select: Box<dyn FnMut(Action)>,
    on_cancel: Box<dyn FnMut()>,
}

impl FrictionlessOnboardingSelector {
    pub fn new(stage: Stage, language: &str, migration_map: &[String], omissions: &[String], on_select: Box<dyn FnMut(Action)>, on_cancel: Box<dyn FnMut()>) -> Self {
        let text = copy(language);
        let options: Vec<Option_> = match stage {
            Stage::Disclosure => vec![
                Option_ { label: text.analyze.into(), description: text.disclosure.into(), action: "analyze" },
                Option_ { label: text.manual.into(), description: String::new(), action: "manual" },
                Option_ { label: text.skip.into(), description: String::new(), action: "skip" },
                Option_ { label: text.later.into(), description: String::new(), action: "later" },
            ],
            Stage::Manual => vec![
                Option_ { label: text.migration.into(), description: String::new(), action: "manual-migration" },
                Option_ { label: text.learn.into(), description: String::new(), action: "manual-learn" },
                Option_ { label: text.later.into(), description: String::new(), action: "later" },
            ],
            Stage::Preview => vec![
                Option_ { label: text.apply.into(), description: text.preview.into(), action: "apply" },
                Option_ { label: text.manual.into(), description: String::new(), action: "manual" },
                Option_ { label: text.skip.into(), description: String::new(), action: "skip" },
                Option_ { label: text.later.into(), description: String::new(), action: "later" },
            ],
        };
        let summary = match stage {
            Stage::Disclosure => text.disclosure.to_string(),
            Stage::Manual => text.manual.to_string(),
            Stage::Preview => {
                let joined = migration_map.join(", ");
                format!("{}: {}", text.preview, if joined.is_empty() { text.no_changes } else { &joined })
            }
        };
        Self { selected: 0, options, title: text.title.to_string(), summary, omissions: if stage == Stage::Disclosure { Vec::new() } else { omissions.to_vec() }, controls: text.controls.to_string(), on_select, on_cancel }
    }
}

impl Component for FrictionlessOnboardingSelector {
    fn render(&mut self, width: usize) -> Vec<String> {
        let t = theme();
        let width = width.max(1);
        let line = |text: String| TruncatedText::new(text, 0, 0).render(width);
        let mut out = DynamicBorder::new(None).render(width);
        out.extend(Spacer::new(1).render(width));
        out.extend(line(t.bold(&self.title)));
        out.extend(line(t.fg(ThemeColor::Muted, &self.summary)));
        for omission in &self.omissions {
            out.extend(line(t.fg(ThemeColor::Warning, &format!("  {omission}"))));
        }
        out.extend(Spacer::new(1).render(width));
        for (i, option) in self.options.iter().enumerate() {
            let selected = i == self.selected;
            let prefix = if selected { t.fg(ThemeColor::Accent, &format!("{} ", t.nav().cursor)) } else { "  ".to_string() };
            let label = if selected { t.fg(ThemeColor::Accent, &option.label) } else { option.label.clone() };
            out.extend(line(format!("{prefix}{label}")));
            if !option.description.is_empty() {
                out.extend(line(t.fg(ThemeColor::Muted, &format!("    {}", option.description))));
            }
        }
        out.extend(Spacer::new(1).render(width));
        out.extend(line(t.fg(ThemeColor::Dim, &self.controls)));
        out.extend(DynamicBorder::new(None).render(width));
        out
    }

    fn handle_input(&mut self, data: &str) -> bool {
        let n = self.options.len();
        if n == 0 {
            if matches_select_cancel(data) {
                (self.on_cancel)();
            }
            return true;
        }
        if matches_key(data, "up") {
            self.selected = (self.selected + n - 1) % n;
        } else if matches_key(data, "down") {
            self.selected = (self.selected + 1) % n;
        } else if matches_key(data, "enter") {
            (self.on_select)(self.options[self.selected].action);
        } else if matches_select_cancel(data) {
            (self.on_cancel)();
        }
        true
    }

    fn invalidate(&mut self) {}

    fn name(&self) -> &'static str {
        "FrictionlessOnboardingSelectorComponent"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn test_theme() {
        crate::theme_state::configure("/nonexistent-themes", crate::theme_state::ThemeEnv { get: Rc::new(|_| None), is_macos: false });
        crate::theme_state::init_theme(false, None, Some(false), Some("red-claw"), Some("blue-crab"), false);
    }

    fn actions(s: &FrictionlessOnboardingSelector) -> Vec<String> {
        s.options.iter().map(|o| o.action.to_string()).collect()
    }

    #[test]
    fn 단계별_선택지가_원본과_같다() {
        test_theme();
        let none = Vec::new();
        let s = FrictionlessOnboardingSelector::new(Stage::Disclosure, "en", &none, &none, Box::new(|_| {}), Box::new(|| {}));
        assert_eq!(actions(&s), ["analyze", "manual", "skip", "later"]);
        let s = FrictionlessOnboardingSelector::new(Stage::Manual, "en", &none, &none, Box::new(|_| {}), Box::new(|| {}));
        assert_eq!(actions(&s), ["manual-migration", "manual-learn", "later"]);
        let s = FrictionlessOnboardingSelector::new(Stage::Preview, "en", &none, &none, Box::new(|_| {}), Box::new(|| {}));
        assert_eq!(actions(&s), ["apply", "manual", "skip", "later"]);
    }

    #[test]
    fn 위아래는_되돌아가고_엔터는_동작을_넘긴다() {
        test_theme();
        let got = Rc::new(RefCell::new(Vec::<String>::new()));
        let g = got.clone();
        let mut s = FrictionlessOnboardingSelector::new(Stage::Disclosure, "en", &[], &[], Box::new(move |a| g.borrow_mut().push(a.to_string())), Box::new(|| {}));
        s.handle_input("\x1b[A"); // 처음에서 위 → 마지막(later)
        s.handle_input("\r");
        s.handle_input("\x1b[B"); // 맨 앞으로(analyze)
        s.handle_input("\r");
        assert_eq!(*got.borrow(), ["later", "analyze"]);
    }

    #[test]
    fn 미리보기_요약과_생략_경고가_그려진다() {
        test_theme();
        let map = vec!["manual → Open the GJC command guide".to_string()];
        let mut s = FrictionlessOnboardingSelector::new(Stage::Preview, "en", &map, &[], Box::new(|_| {}), Box::new(|| {}));
        let plain: Vec<String> = s.render(80).iter().map(|l| gjc_core::sanitize::strip_ansi(l)).collect();
        assert!(plain.iter().any(|l| l.contains("Preview — nothing has been applied: manual → Open the GJC command guide")));
        let mut s = FrictionlessOnboardingSelector::new(Stage::Preview, "en", &[], &["codex: source unavailable.".to_string()], Box::new(|_| {}), Box::new(|| {}));
        let plain: Vec<String> = s.render(80).iter().map(|l| gjc_core::sanitize::strip_ansi(l)).collect();
        assert!(plain.iter().any(|l| l.contains("No configuration changes selected")));
        assert!(plain.iter().any(|l| l == "  codex: source unavailable."));
    }

    #[test]
    fn 언어_선택기는_엔터가_코드를_넘기고_ctrl_d가_취소다() {
        test_theme();
        let picked = Rc::new(RefCell::new(Vec::<String>::new()));
        let cancelled = Rc::new(RefCell::new(false));
        let (p, c) = (picked.clone(), cancelled.clone());
        let mut s = InterfaceLanguageSelector::new(Box::new(move |v| p.borrow_mut().push(v.to_string())), Box::new(move || *c.borrow_mut() = true));
        s.handle_input("\x1b[B");
        s.handle_input("\r");
        assert_eq!(*picked.borrow(), ["ko"]);
        s.handle_input("\x04");
        assert!(*cancelled.borrow());
    }
}
