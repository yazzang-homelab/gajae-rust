//! 기호 모음 계약(원본 `packages/tui/src/symbols.ts`).

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoxSymbols {
    pub top_left: String,
    pub top_right: String,
    pub bottom_left: String,
    pub bottom_right: String,
    pub horizontal: String,
    pub vertical: String,
    pub tee_down: String,
    pub tee_up: String,
    pub tee_left: String,
    pub tee_right: String,
    pub cross: String,
}

/// 둥근 상자 기호(원본 `Omit<BoxSymbols, "teeDown"|"teeUp"|"teeLeft"|"teeRight"|"cross">`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoxRoundSymbols {
    pub top_left: String,
    pub top_right: String,
    pub bottom_left: String,
    pub bottom_right: String,
    pub horizontal: String,
    pub vertical: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SymbolTheme {
    pub cursor: String,
    pub input_cursor: String,
    pub box_round: BoxRoundSymbols,
    pub box_sharp: BoxSymbols,
    pub table: BoxSymbols,
    pub quote_border: String,
    pub hr_char: String,
    pub spinner_frames: Vec<String>,
}
