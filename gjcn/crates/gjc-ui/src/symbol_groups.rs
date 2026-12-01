//! 자동 생성 파일: parity/tui/gen_ui_symbols.ts (원본 Theme의 범주별 기호 접근자). 직접 고치지 않는다.

use crate::theme::Theme;

/// `theme.status` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct StatusSymbols<'a> {
    pub success: &'a str,
    pub error: &'a str,
    pub warning: &'a str,
    pub info: &'a str,
    pub pending: &'a str,
    pub disabled: &'a str,
    pub enabled: &'a str,
    pub running: &'a str,
    pub shadowed: &'a str,
    pub aborted: &'a str,
}

impl Theme {
    pub fn status(&self) -> StatusSymbols<'_> {
        StatusSymbols {
            success: self.symbol("status.success"),
            error: self.symbol("status.error"),
            warning: self.symbol("status.warning"),
            info: self.symbol("status.info"),
            pending: self.symbol("status.pending"),
            disabled: self.symbol("status.disabled"),
            enabled: self.symbol("status.enabled"),
            running: self.symbol("status.running"),
            shadowed: self.symbol("status.shadowed"),
            aborted: self.symbol("status.aborted"),
        }
    }
}

/// `theme.nav` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct NavSymbols<'a> {
    pub cursor: &'a str,
    pub selected: &'a str,
    pub expand: &'a str,
    pub collapse: &'a str,
    pub back: &'a str,
}

impl Theme {
    pub fn nav(&self) -> NavSymbols<'_> {
        NavSymbols {
            cursor: self.symbol("nav.cursor"),
            selected: self.symbol("nav.selected"),
            expand: self.symbol("nav.expand"),
            collapse: self.symbol("nav.collapse"),
            back: self.symbol("nav.back"),
        }
    }
}

/// `theme.tree` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct TreeSymbols<'a> {
    pub branch: &'a str,
    pub last: &'a str,
    pub vertical: &'a str,
    pub horizontal: &'a str,
    pub hook: &'a str,
}

impl Theme {
    pub fn tree(&self) -> TreeSymbols<'_> {
        TreeSymbols {
            branch: self.symbol("tree.branch"),
            last: self.symbol("tree.last"),
            vertical: self.symbol("tree.vertical"),
            horizontal: self.symbol("tree.horizontal"),
            hook: self.symbol("tree.hook"),
        }
    }
}

/// `theme.boxRound` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct BoxRoundSymbols<'a> {
    pub top_left: &'a str,
    pub top_right: &'a str,
    pub bottom_left: &'a str,
    pub bottom_right: &'a str,
    pub horizontal: &'a str,
    pub vertical: &'a str,
}

impl Theme {
    pub fn box_round(&self) -> BoxRoundSymbols<'_> {
        BoxRoundSymbols {
            top_left: self.symbol("boxRound.topLeft"),
            top_right: self.symbol("boxRound.topRight"),
            bottom_left: self.symbol("boxRound.bottomLeft"),
            bottom_right: self.symbol("boxRound.bottomRight"),
            horizontal: self.symbol("boxRound.horizontal"),
            vertical: self.symbol("boxRound.vertical"),
        }
    }
}

/// `theme.boxSharp` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct BoxSharpSymbols<'a> {
    pub top_left: &'a str,
    pub top_right: &'a str,
    pub bottom_left: &'a str,
    pub bottom_right: &'a str,
    pub horizontal: &'a str,
    pub vertical: &'a str,
    pub cross: &'a str,
    pub tee_down: &'a str,
    pub tee_up: &'a str,
    pub tee_right: &'a str,
    pub tee_left: &'a str,
}

impl Theme {
    pub fn box_sharp(&self) -> BoxSharpSymbols<'_> {
        BoxSharpSymbols {
            top_left: self.symbol("boxSharp.topLeft"),
            top_right: self.symbol("boxSharp.topRight"),
            bottom_left: self.symbol("boxSharp.bottomLeft"),
            bottom_right: self.symbol("boxSharp.bottomRight"),
            horizontal: self.symbol("boxSharp.horizontal"),
            vertical: self.symbol("boxSharp.vertical"),
            cross: self.symbol("boxSharp.cross"),
            tee_down: self.symbol("boxSharp.teeDown"),
            tee_up: self.symbol("boxSharp.teeUp"),
            tee_right: self.symbol("boxSharp.teeRight"),
            tee_left: self.symbol("boxSharp.teeLeft"),
        }
    }
}

/// `theme.sep` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct SepSymbols<'a> {
    pub powerline: &'a str,
    pub powerline_thin: &'a str,
    pub powerline_left: &'a str,
    pub powerline_right: &'a str,
    pub powerline_thin_left: &'a str,
    pub powerline_thin_right: &'a str,
    pub block: &'a str,
    pub space: &'a str,
    pub ascii_left: &'a str,
    pub ascii_right: &'a str,
    pub dot: &'a str,
    pub slash: &'a str,
    pub pipe: &'a str,
}

impl Theme {
    pub fn sep(&self) -> SepSymbols<'_> {
        SepSymbols {
            powerline: self.symbol("sep.powerline"),
            powerline_thin: self.symbol("sep.powerlineThin"),
            powerline_left: self.symbol("sep.powerlineLeft"),
            powerline_right: self.symbol("sep.powerlineRight"),
            powerline_thin_left: self.symbol("sep.powerlineThinLeft"),
            powerline_thin_right: self.symbol("sep.powerlineThinRight"),
            block: self.symbol("sep.block"),
            space: self.symbol("sep.space"),
            ascii_left: self.symbol("sep.asciiLeft"),
            ascii_right: self.symbol("sep.asciiRight"),
            dot: self.symbol("sep.dot"),
            slash: self.symbol("sep.slash"),
            pipe: self.symbol("sep.pipe"),
        }
    }
}

/// `theme.icon` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct IconSymbols<'a> {
    pub model: &'a str,
    pub plan: &'a str,
    pub goal: &'a str,
    pub pause: &'a str,
    pub folder: &'a str,
    pub scratch_folder: &'a str,
    pub file: &'a str,
    pub git: &'a str,
    pub branch: &'a str,
    pub pr: &'a str,
    pub tokens: &'a str,
    pub context: &'a str,
    pub cost: &'a str,
    pub time: &'a str,
    pub pi: &'a str,
    pub agents: &'a str,
    pub cache: &'a str,
    pub input: &'a str,
    pub output: &'a str,
    pub host: &'a str,
    pub session: &'a str,
    pub star: &'a str,
    pub package: &'a str,
    pub warning: &'a str,
    pub rewind: &'a str,
    pub auto: &'a str,
    pub fast: &'a str,
    pub extension_skill: &'a str,
    pub extension_tool: &'a str,
    pub extension_slash_command: &'a str,
    pub extension_mcp: &'a str,
    pub extension_rule: &'a str,
    pub extension_hook: &'a str,
    pub extension_prompt: &'a str,
    pub extension_context_file: &'a str,
    pub extension_instruction: &'a str,
    pub mic: &'a str,
}

impl Theme {
    pub fn icon(&self) -> IconSymbols<'_> {
        IconSymbols {
            model: self.symbol("icon.model"),
            plan: self.symbol("icon.plan"),
            goal: self.symbol("icon.goal"),
            pause: self.symbol("icon.pause"),
            folder: self.symbol("icon.folder"),
            scratch_folder: self.symbol("icon.scratchFolder"),
            file: self.symbol("icon.file"),
            git: self.symbol("icon.git"),
            branch: self.symbol("icon.branch"),
            pr: self.symbol("icon.pr"),
            tokens: self.symbol("icon.tokens"),
            context: self.symbol("icon.context"),
            cost: self.symbol("icon.cost"),
            time: self.symbol("icon.time"),
            pi: self.symbol("icon.pi"),
            agents: self.symbol("icon.agents"),
            cache: self.symbol("icon.cache"),
            input: self.symbol("icon.input"),
            output: self.symbol("icon.output"),
            host: self.symbol("icon.host"),
            session: self.symbol("icon.session"),
            star: self.symbol("icon.star"),
            package: self.symbol("icon.package"),
            warning: self.symbol("icon.warning"),
            rewind: self.symbol("icon.rewind"),
            auto: self.symbol("icon.auto"),
            fast: self.symbol("icon.fast"),
            extension_skill: self.symbol("icon.extensionSkill"),
            extension_tool: self.symbol("icon.extensionTool"),
            extension_slash_command: self.symbol("icon.extensionSlashCommand"),
            extension_mcp: self.symbol("icon.extensionMcp"),
            extension_rule: self.symbol("icon.extensionRule"),
            extension_hook: self.symbol("icon.extensionHook"),
            extension_prompt: self.symbol("icon.extensionPrompt"),
            extension_context_file: self.symbol("icon.extensionContextFile"),
            extension_instruction: self.symbol("icon.extensionInstruction"),
            mic: self.symbol("icon.mic"),
        }
    }
}

/// `theme.thinking` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct ThinkingSymbols<'a> {
    pub minimal: &'a str,
    pub low: &'a str,
    pub medium: &'a str,
    pub high: &'a str,
    pub xhigh: &'a str,
    pub max: &'a str,
}

impl Theme {
    pub fn thinking(&self) -> ThinkingSymbols<'_> {
        ThinkingSymbols {
            minimal: self.symbol("thinking.minimal"),
            low: self.symbol("thinking.low"),
            medium: self.symbol("thinking.medium"),
            high: self.symbol("thinking.high"),
            xhigh: self.symbol("thinking.xhigh"),
            max: self.symbol("thinking.max"),
        }
    }
}

/// `theme.checkbox` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct CheckboxSymbols<'a> {
    pub checked: &'a str,
    pub unchecked: &'a str,
}

impl Theme {
    pub fn checkbox(&self) -> CheckboxSymbols<'_> {
        CheckboxSymbols {
            checked: self.symbol("checkbox.checked"),
            unchecked: self.symbol("checkbox.unchecked"),
        }
    }
}

/// `theme.format` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct FormatSymbols<'a> {
    pub bullet: &'a str,
    pub dash: &'a str,
    pub bracket_left: &'a str,
    pub bracket_right: &'a str,
}

impl Theme {
    pub fn format(&self) -> FormatSymbols<'_> {
        FormatSymbols {
            bullet: self.symbol("format.bullet"),
            dash: self.symbol("format.dash"),
            bracket_left: self.symbol("format.bracketLeft"),
            bracket_right: self.symbol("format.bracketRight"),
        }
    }
}

/// `theme.md` 범주의 기호.
#[derive(Clone, Copy, Debug)]
pub struct MdSymbols<'a> {
    pub quote_border: &'a str,
    pub hr_char: &'a str,
    pub bullet: &'a str,
}

impl Theme {
    pub fn md(&self) -> MdSymbols<'_> {
        MdSymbols {
            quote_border: self.symbol("md.quoteBorder"),
            hr_char: self.symbol("md.hrChar"),
            bullet: self.symbol("md.bullet"),
        }
    }
}

