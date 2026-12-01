//! UI 언어 문자열(원본 `modes/ui-language.ts`). `parity/tui/gen_settings_defs.ts`가 표를 생성한다. 손으로 고치지 않는다.

pub const UI_LANGUAGES: [&str; 4] = ["en", "ko", "zh", "ja"];

/// `/language`와 언어 하위 메뉴가 보이는 자국어 이름.
pub fn ui_language_label(code: &str) -> &'static str {
    match code {
        "ko" => "한국어",
        "zh" => "简体中文",
        "ja" => "日本語",
        _ => "English",
    }
}

/// 원본 `resolveUiLanguage`: 모르는 값은 영어.
pub fn resolve_ui_language(value: Option<&str>) -> &'static str {
    match value {
        Some("ko") => "ko",
        Some("zh") => "zh",
        Some("ja") => "ja",
        _ => "en",
    }
}

/// 원본 `parseUiLanguage`(별칭·`ko-KR` 같은 접두 허용).
pub fn parse_ui_language(value: &str) -> Option<&'static str> {
    let normalized = value.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    let lookup = |k: &str| -> Option<&'static str> {
        Some(match k {
            "en" | "eng" | "english" => "en",
            "ko" | "kr" | "kor" | "korean" | "한국어" => "ko",
            "zh" | "中文" | "简体中文" | "chinese" => "zh",
            "ja" | "jp" | "jpn" | "japanese" | "日本語" => "ja",
            _ => return None,
        })
    };
    lookup(&normalized).or_else(|| lookup(normalized.split(['-', '_']).next().unwrap_or("")))
}

/// 원본 `uiString`.
pub fn ui_string(language: Option<&str>, key: &str) -> &'static str {
    let table: &[(&str, &str)] = match resolve_ui_language(language) {
        "ko" => KO_STRINGS,
        "zh" => ZH_STRINGS,
        "ja" => JA_STRINGS,
        _ => EN_STRINGS,
    };
    table.iter().find(|(k, _)| *k == key).map_or("", |(_, v)| v)
}

const EN_STRINGS: &[(&str, &str)] = &[
    ("settings.title", "Settings"),
    ("settings.navigationHint", "(tab to cycle)"),
    ("settings.selectHint", "  Enter to select · Esc to go back"),
    ("settings.preview", "Preview:"),
    ("settings.tab.appearance", "Appearance"),
    ("settings.tab.model", "Model"),
    ("settings.tab.interaction", "Interaction"),
    ("settings.tab.context", "Context"),
    ("settings.tab.memory", "Memory"),
    ("settings.tab.editing", "Editing"),
    ("settings.tab.tools", "Tools"),
    ("settings.tab.tasks", "Tasks"),
    ("settings.tab.providers", "Providers"),
    ("settings.tab.notifications", "Notifications"),
    ("settings.tab.plugins", "Plugins"),
    ("settings.tab.gjcBundles", "GJC Bundles"),
    ("settings.language.label", "Language"),
    ("settings.language.description", "Language for human-facing interactive UI text"),
    ("settings.language.english", "English"),
    ("settings.language.korean", "Korean (한국어)"),
    ("settings.language.chinese", "Chinese (简体中文)"),
    ("settings.language.japanese", "Japanese (日本語)"),
    ("language.current", "Current UI language:"),
    ("language.changed", "UI language changed to"),
    ("language.unknown", "Unknown language"),
];

const KO_STRINGS: &[(&str, &str)] = &[
    ("settings.title", "설정"),
    ("settings.navigationHint", "(Tab 키로 전환)"),
    ("settings.selectHint", "  Enter: 선택 · Esc: 뒤로"),
    ("settings.preview", "미리보기:"),
    ("settings.tab.appearance", "화면"),
    ("settings.tab.model", "모델"),
    ("settings.tab.interaction", "상호작용"),
    ("settings.tab.context", "컨텍스트"),
    ("settings.tab.memory", "메모리"),
    ("settings.tab.editing", "편집"),
    ("settings.tab.tools", "도구"),
    ("settings.tab.tasks", "작업"),
    ("settings.tab.providers", "공급자"),
    ("settings.tab.notifications", "알림"),
    ("settings.tab.plugins", "플러그인"),
    ("settings.tab.gjcBundles", "GJC 번들"),
    ("settings.language.label", "언어"),
    ("settings.language.description", "사람이 읽는 대화형 UI 텍스트의 언어"),
    ("settings.language.english", "English"),
    ("settings.language.korean", "한국어"),
    ("settings.language.chinese", "简体中文"),
    ("settings.language.japanese", "日本語"),
    ("language.current", "현재 UI 언어:"),
    ("language.changed", "UI 언어를 다음으로 변경했습니다:"),
    ("language.unknown", "알 수 없는 언어"),
];

const ZH_STRINGS: &[(&str, &str)] = &[
    ("settings.title", "设置"),
    ("settings.navigationHint", "（按 Tab 切换）"),
    ("settings.selectHint", "  Enter：选择 · Esc：返回"),
    ("settings.preview", "预览："),
    ("settings.tab.appearance", "外观"),
    ("settings.tab.model", "模型"),
    ("settings.tab.interaction", "交互"),
    ("settings.tab.context", "上下文"),
    ("settings.tab.memory", "记忆"),
    ("settings.tab.editing", "编辑"),
    ("settings.tab.tools", "工具"),
    ("settings.tab.tasks", "任务"),
    ("settings.tab.providers", "提供商"),
    ("settings.tab.notifications", "通知"),
    ("settings.tab.plugins", "插件"),
    ("settings.tab.gjcBundles", "GJC 捆绑包"),
    ("settings.language.label", "语言"),
    ("settings.language.description", "面向用户的交互式界面文字所使用的语言"),
    ("settings.language.english", "English"),
    ("settings.language.korean", "한국어"),
    ("settings.language.chinese", "简体中文"),
    ("settings.language.japanese", "日本語"),
    ("language.current", "当前界面语言："),
    ("language.changed", "界面语言已更改为"),
    ("language.unknown", "未知语言"),
];

const JA_STRINGS: &[(&str, &str)] = &[
    ("settings.title", "設定"),
    ("settings.navigationHint", "(Tab キーで切り替え)"),
    ("settings.selectHint", "  Enter: 選択 · Esc: 戻る"),
    ("settings.preview", "プレビュー:"),
    ("settings.tab.appearance", "外観"),
    ("settings.tab.model", "モデル"),
    ("settings.tab.interaction", "操作"),
    ("settings.tab.context", "コンテキスト"),
    ("settings.tab.memory", "メモリ"),
    ("settings.tab.editing", "編集"),
    ("settings.tab.tools", "ツール"),
    ("settings.tab.tasks", "タスク"),
    ("settings.tab.providers", "プロバイダー"),
    ("settings.tab.notifications", "通知"),
    ("settings.tab.plugins", "プラグイン"),
    ("settings.tab.gjcBundles", "GJC バンドル"),
    ("settings.language.label", "言語"),
    ("settings.language.description", "対話型 UI テキストに使う言語"),
    ("settings.language.english", "English"),
    ("settings.language.korean", "한국어"),
    ("settings.language.chinese", "简体中文"),
    ("settings.language.japanese", "日本語"),
    ("language.current", "現在の UI 言語:"),
    ("language.changed", "UI 言語を次に変更しました:"),
    ("language.unknown", "不明な言語"),
];
