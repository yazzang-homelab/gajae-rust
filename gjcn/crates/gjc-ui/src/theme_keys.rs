//! 자동 생성 파일: parity/tui/gen_ui_symbols.ts (원본 THEME_COLOR_KEYS·ThemeColor·ThemeBg). 직접 고치지 않는다.

/// 테마 JSON의 색 키 전체(원본 `THEME_COLOR_KEYS` 순서, 배경 키 포함).
pub const THEME_COLOR_KEYS: [&str; 66] = [
    "accent",
    "border",
    "borderAccent",
    "borderMuted",
    "success",
    "error",
    "warning",
    "muted",
    "dim",
    "text",
    "thinkingText",
    "selectedBg",
    "userMessageBg",
    "userMessageText",
    "customMessageBg",
    "customMessageText",
    "customMessageLabel",
    "toolPendingBg",
    "toolSuccessBg",
    "toolErrorBg",
    "toolTitle",
    "toolOutput",
    "mdHeading",
    "mdLink",
    "mdLinkUrl",
    "mdCode",
    "mdCodeBlock",
    "mdCodeBlockBorder",
    "mdQuote",
    "mdQuoteBorder",
    "mdHr",
    "mdListBullet",
    "toolDiffAdded",
    "toolDiffRemoved",
    "toolDiffContext",
    "syntaxComment",
    "syntaxKeyword",
    "syntaxFunction",
    "syntaxVariable",
    "syntaxString",
    "syntaxNumber",
    "syntaxType",
    "syntaxOperator",
    "syntaxPunctuation",
    "thinkingOff",
    "thinkingMinimal",
    "thinkingLow",
    "thinkingMedium",
    "thinkingHigh",
    "thinkingXhigh",
    "bashMode",
    "pythonMode",
    "statusLineBg",
    "statusLineSep",
    "statusLineModel",
    "statusLinePath",
    "statusLineGitClean",
    "statusLineGitDirty",
    "statusLineContext",
    "statusLineSpend",
    "statusLineStaged",
    "statusLineDirty",
    "statusLineUntracked",
    "statusLineOutput",
    "statusLineCost",
    "statusLineSubagents",
];

/// 전경색 키(원본 `ThemeColor`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThemeColor {
    Accent,
    Border,
    BorderAccent,
    BorderMuted,
    Success,
    Error,
    Warning,
    Muted,
    Dim,
    Text,
    ThinkingText,
    UserMessageText,
    CustomMessageText,
    CustomMessageLabel,
    ToolTitle,
    ToolOutput,
    MdHeading,
    MdLink,
    MdLinkUrl,
    MdCode,
    MdCodeBlock,
    MdCodeBlockBorder,
    MdQuote,
    MdQuoteBorder,
    MdHr,
    MdListBullet,
    ToolDiffAdded,
    ToolDiffRemoved,
    ToolDiffContext,
    SyntaxComment,
    SyntaxKeyword,
    SyntaxFunction,
    SyntaxVariable,
    SyntaxString,
    SyntaxNumber,
    SyntaxType,
    SyntaxOperator,
    SyntaxPunctuation,
    ThinkingOff,
    ThinkingMinimal,
    ThinkingLow,
    ThinkingMedium,
    ThinkingHigh,
    ThinkingXhigh,
    BashMode,
    PythonMode,
    StatusLineSep,
    StatusLineModel,
    StatusLinePath,
    StatusLineGitClean,
    StatusLineGitDirty,
    StatusLineContext,
    StatusLineSpend,
    StatusLineStaged,
    StatusLineDirty,
    StatusLineUntracked,
    StatusLineOutput,
    StatusLineCost,
    StatusLineSubagents,
}

impl ThemeColor {
    pub const ALL: [ThemeColor; 59] = [ThemeColor::Accent, ThemeColor::Border, ThemeColor::BorderAccent, ThemeColor::BorderMuted, ThemeColor::Success, ThemeColor::Error, ThemeColor::Warning, ThemeColor::Muted, ThemeColor::Dim, ThemeColor::Text, ThemeColor::ThinkingText, ThemeColor::UserMessageText, ThemeColor::CustomMessageText, ThemeColor::CustomMessageLabel, ThemeColor::ToolTitle, ThemeColor::ToolOutput, ThemeColor::MdHeading, ThemeColor::MdLink, ThemeColor::MdLinkUrl, ThemeColor::MdCode, ThemeColor::MdCodeBlock, ThemeColor::MdCodeBlockBorder, ThemeColor::MdQuote, ThemeColor::MdQuoteBorder, ThemeColor::MdHr, ThemeColor::MdListBullet, ThemeColor::ToolDiffAdded, ThemeColor::ToolDiffRemoved, ThemeColor::ToolDiffContext, ThemeColor::SyntaxComment, ThemeColor::SyntaxKeyword, ThemeColor::SyntaxFunction, ThemeColor::SyntaxVariable, ThemeColor::SyntaxString, ThemeColor::SyntaxNumber, ThemeColor::SyntaxType, ThemeColor::SyntaxOperator, ThemeColor::SyntaxPunctuation, ThemeColor::ThinkingOff, ThemeColor::ThinkingMinimal, ThemeColor::ThinkingLow, ThemeColor::ThinkingMedium, ThemeColor::ThinkingHigh, ThemeColor::ThinkingXhigh, ThemeColor::BashMode, ThemeColor::PythonMode, ThemeColor::StatusLineSep, ThemeColor::StatusLineModel, ThemeColor::StatusLinePath, ThemeColor::StatusLineGitClean, ThemeColor::StatusLineGitDirty, ThemeColor::StatusLineContext, ThemeColor::StatusLineSpend, ThemeColor::StatusLineStaged, ThemeColor::StatusLineDirty, ThemeColor::StatusLineUntracked, ThemeColor::StatusLineOutput, ThemeColor::StatusLineCost, ThemeColor::StatusLineSubagents];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeColor::Accent => "accent",
            ThemeColor::Border => "border",
            ThemeColor::BorderAccent => "borderAccent",
            ThemeColor::BorderMuted => "borderMuted",
            ThemeColor::Success => "success",
            ThemeColor::Error => "error",
            ThemeColor::Warning => "warning",
            ThemeColor::Muted => "muted",
            ThemeColor::Dim => "dim",
            ThemeColor::Text => "text",
            ThemeColor::ThinkingText => "thinkingText",
            ThemeColor::UserMessageText => "userMessageText",
            ThemeColor::CustomMessageText => "customMessageText",
            ThemeColor::CustomMessageLabel => "customMessageLabel",
            ThemeColor::ToolTitle => "toolTitle",
            ThemeColor::ToolOutput => "toolOutput",
            ThemeColor::MdHeading => "mdHeading",
            ThemeColor::MdLink => "mdLink",
            ThemeColor::MdLinkUrl => "mdLinkUrl",
            ThemeColor::MdCode => "mdCode",
            ThemeColor::MdCodeBlock => "mdCodeBlock",
            ThemeColor::MdCodeBlockBorder => "mdCodeBlockBorder",
            ThemeColor::MdQuote => "mdQuote",
            ThemeColor::MdQuoteBorder => "mdQuoteBorder",
            ThemeColor::MdHr => "mdHr",
            ThemeColor::MdListBullet => "mdListBullet",
            ThemeColor::ToolDiffAdded => "toolDiffAdded",
            ThemeColor::ToolDiffRemoved => "toolDiffRemoved",
            ThemeColor::ToolDiffContext => "toolDiffContext",
            ThemeColor::SyntaxComment => "syntaxComment",
            ThemeColor::SyntaxKeyword => "syntaxKeyword",
            ThemeColor::SyntaxFunction => "syntaxFunction",
            ThemeColor::SyntaxVariable => "syntaxVariable",
            ThemeColor::SyntaxString => "syntaxString",
            ThemeColor::SyntaxNumber => "syntaxNumber",
            ThemeColor::SyntaxType => "syntaxType",
            ThemeColor::SyntaxOperator => "syntaxOperator",
            ThemeColor::SyntaxPunctuation => "syntaxPunctuation",
            ThemeColor::ThinkingOff => "thinkingOff",
            ThemeColor::ThinkingMinimal => "thinkingMinimal",
            ThemeColor::ThinkingLow => "thinkingLow",
            ThemeColor::ThinkingMedium => "thinkingMedium",
            ThemeColor::ThinkingHigh => "thinkingHigh",
            ThemeColor::ThinkingXhigh => "thinkingXhigh",
            ThemeColor::BashMode => "bashMode",
            ThemeColor::PythonMode => "pythonMode",
            ThemeColor::StatusLineSep => "statusLineSep",
            ThemeColor::StatusLineModel => "statusLineModel",
            ThemeColor::StatusLinePath => "statusLinePath",
            ThemeColor::StatusLineGitClean => "statusLineGitClean",
            ThemeColor::StatusLineGitDirty => "statusLineGitDirty",
            ThemeColor::StatusLineContext => "statusLineContext",
            ThemeColor::StatusLineSpend => "statusLineSpend",
            ThemeColor::StatusLineStaged => "statusLineStaged",
            ThemeColor::StatusLineDirty => "statusLineDirty",
            ThemeColor::StatusLineUntracked => "statusLineUntracked",
            ThemeColor::StatusLineOutput => "statusLineOutput",
            ThemeColor::StatusLineCost => "statusLineCost",
            ThemeColor::StatusLineSubagents => "statusLineSubagents",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == s)
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

/// 배경색 키(원본 `ThemeBg`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThemeBg {
    SelectedBg,
    UserMessageBg,
    CustomMessageBg,
    ToolPendingBg,
    ToolSuccessBg,
    ToolErrorBg,
    StatusLineBg,
}

impl ThemeBg {
    pub const ALL: [ThemeBg; 7] = [ThemeBg::SelectedBg, ThemeBg::UserMessageBg, ThemeBg::CustomMessageBg, ThemeBg::ToolPendingBg, ThemeBg::ToolSuccessBg, ThemeBg::ToolErrorBg, ThemeBg::StatusLineBg];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeBg::SelectedBg => "selectedBg",
            ThemeBg::UserMessageBg => "userMessageBg",
            ThemeBg::CustomMessageBg => "customMessageBg",
            ThemeBg::ToolPendingBg => "toolPendingBg",
            ThemeBg::ToolSuccessBg => "toolSuccessBg",
            ThemeBg::ToolErrorBg => "toolErrorBg",
            ThemeBg::StatusLineBg => "statusLineBg",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == s)
    }

    pub fn index(self) -> usize {
        self as usize
    }
}

