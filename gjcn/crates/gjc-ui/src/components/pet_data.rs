//! 가재 펫 스킨·프레임·팔레트·애니메이션 자료와 문자 셀 그림 렌더.
//!
//! 원본 `packages/tui/src/components/gajae-pet.ts`(스킨 표·16×16 그리드·스텝)와 `ouroboros-pet.ts`
//! (우로보로스 프레임·스텝), 그리고 `modes/components/gajae-pet-widget.ts`의 `textPetFrame`·
//! `dominantColor`·`nearestAnsi256`·`sgr`를 옮겼다.
//!
//! 이식하지 않은 것(이유): 픽셀 프로토콜 경로(SIXEL·kitty·iTerm2의 GIF/PNG 인코딩과 절대 좌표
//! 오버레이 방출) — 이 재구현은 어떤 터미널에서도 문자 셀 펫만 그리는 원본 폴백("text" 프로토콜)만
//! 둔다. tmux 등 멀티플렉서 안의 원본이 실제로 그리는 것도 이 경로다.

use std::collections::BTreeMap;
use std::sync::OnceLock;

/// RGB 삼중.
pub type Rgb = [u8; 3];

/// 스킨 id.
pub type PetSkinId = &'static str;
/// 펫 모드("off" + 스킨 id).
pub type PetMode = &'static str;
/// 논리 프레임 이름(원본 `PetFrameName`).
pub type PetFrameName = &'static str;

/// 원본 `PET_SKIN_IDS`(메뉴 차례).
pub const PET_SKIN_IDS: [PetSkinId; 3] = ["red", "blue", "ouroboros"];
/// 원본 `PET_MODE_IDS`: "off" + 스킨.
pub const PET_MODE_IDS: [PetMode; 4] = ["off", "red", "blue", "ouroboros"];

/// 원본 `isPetMode`.
pub fn is_pet_mode(value: &str) -> bool {
    PET_MODE_IDS.contains(&value)
}

/// `is_pet_mode`를 만족하는 값을 정적 `PetMode`로 돌려준다(위젯·명령 인자 해석용).
pub fn pet_mode(value: &str) -> Option<PetMode> {
    PET_MODE_IDS.iter().copied().find(|m| *m == value)
}

/// 원본 `resolvePetMode`: 남은 스킨 이름이면 그대로, 아니면 "red"("off"는 그대로 "off").
pub fn resolve_pet_mode(value: &str) -> PetMode {
    PET_MODE_IDS.iter().copied().find(|m| *m == value).unwrap_or("red")
}

/// 스킨의 애니메이션 버스트: 앞부분은 순서대로 한 번, 꼬리는 주기 반복.
#[derive(Clone, Copy)]
pub struct PetBurst {
    pub intro: &'static [(PetFrameName, u64)],
    /// (프레임들, 프레임 간격 ms, 지속 ms)
    pub tail: Option<(&'static [PetFrameName], u64, u64)>,
}

/// 문자 키 → RGB(`None`은 투명).
type Palette = &'static [(char, Option<Rgb>)];

fn pal_lookup(palette: Palette, key: char) -> Option<Rgb> {
    palette.iter().find(|(k, _)| *k == key).map(|(_, v)| *v).unwrap_or(None)
}

/// 스킨 정의(원본 `PetSkin`).
pub struct PetSkin {
    pub id: PetSkinId,
    pub label: &'static str,
    pub description: &'static str,
    pub palette: Palette,
    /// 프레임 이름 → 16줄 그리드.
    pub frames: &'static BTreeMap<PetFrameName, Vec<String>>,
    pub base_frame: PetFrameName,
    pub idle: &'static [(PetFrameName, u64)],
    pub work_enter: &'static [(PetFrameName, u64)],
    pub work: &'static [(PetFrameName, u64)],
    pub work_exit: &'static [(PetFrameName, u64)],
    pub burst: PetBurst,
    pub work_bursts: &'static [PetBurst],
}

// ---------------------------------------------------------------------------
// 팔레트(원본 RED_PALETTE·BLUE_PALETTE·OUROBOROS_PALETTE)
// ---------------------------------------------------------------------------

const RED_PALETTE: Palette = &[
    ('.', None),
    ('K', Some([74, 20, 8])),
    ('R', Some([229, 72, 46])),
    ('r', Some([255, 122, 82])),
    ('V', Some([14, 22, 14])),
    ('G', Some([61, 245, 146])),
    ('H', Some([232, 180, 90])),
    ('h', Some([169, 117, 47])),
    ('b', Some([216, 154, 74])),
    ('A', Some([196, 60, 30])),
    ('w', Some([200, 230, 255])),
];

const BLUE_PALETTE: Palette = &[
    ('.', None),
    ('K', Some([7, 38, 74])),
    ('R', Some([47, 155, 255])),
    ('r', Some([94, 200, 255])),
    ('V', Some([14, 22, 14])),
    ('G', Some([61, 245, 146])),
    ('H', Some([232, 180, 90])),
    ('h', Some([169, 117, 47])),
    ('b', Some([125, 211, 252])),
    ('A', Some([37, 120, 200])),
    ('w', Some([230, 247, 255])),
];

const OUROBOROS_PALETTE: Palette = &[
    ('.', None),
    ('D', Some([20, 100, 48])),
    ('R', Some([174, 232, 14])),
    ('r', Some([112, 146, 190])),
    ('G', Some([255, 231, 134])),
    ('A', Some([255, 137, 180])),
    ('w', Some([190, 231, 255])),
];

// ---------------------------------------------------------------------------
// 가재 16×16 그리드(원본 F0와 그 파생 — 바뀌는 줄만 덮어쓴다)
// ---------------------------------------------------------------------------

const F0: [&str; 16] = [
    "..A.........A...",
    "...A..HHHH..A...",
    "....AHHHHHHA....",
    ".HHHHHHHHHHHHHH.",
    ".hhhhhhhhhhhhhh.",
    "....KRRRRRRK....",
    ".KK.KGGVVGGK.KK.",
    "KRRKKVVVVVVKKRRK",
    "KRrRKRRRRRRKRrRK",
    ".KRRKKRbbRKKRRK.",
    ".....KRbbRK.....",
    ".....KRbbRK.....",
    ".....KRRRRK.....",
    "....KRRRRRRK....",
    "...KRrK..KrRK...",
    "...K......K.....",
];

const FX: [&str; 16] = [
    "..A.........A...",
    "...A..HHHH..A...",
    "....AHHHHHHA....",
    ".HHHHHHHHHHHHHH.",
    ".hhhhhhhhhhhhhh.",
    ".KK.KRRRRRRK.KK.",
    "KRRKKVGVVGVKKRRK",
    "KRrRKGVGGVGKRrRK",
    ".KRRKVVVVVVKRRK.",
    "....KKRbbRKK....",
    ".....KRbbRK.....",
    ".....KRbbRK.....",
    ".....KRRRRK.....",
    "....KRRRRRRK....",
    "...KRrK..KrRK...",
    "...K......K.....",
];

/// `F0`의 일부 줄을 바꾼 그리드(원본 `F0.map` 파생).
fn f0_with(overrides: &[(usize, &str)]) -> Vec<String> {
    let mut out: Vec<String> = F0.iter().map(|s| s.to_string()).collect();
    for (i, row) in overrides {
        out[*i] = row.to_string();
    }
    out
}

/// 명시 그리드도 같은 형태로 옮긴다.
fn grid(rows: &[&'static str]) -> Vec<String> {
    rows.iter().map(|s| s.to_string()).collect()
}

fn gajae_frames() -> &'static BTreeMap<PetFrameName, Vec<String>> {
    static FRAMES: OnceLock<BTreeMap<PetFrameName, Vec<String>>> = OnceLock::new();
    FRAMES.get_or_init(|| {
        let mut m: BTreeMap<PetFrameName, Vec<String>> = BTreeMap::new();
        m.insert("base", grid(&F0));
        // 시선·깜빡임·춤·울음은 F0의 일부 줄만 바뀐다(원본의 map 덮어쓰기 그대로).
        m.insert("gazeL", f0_with(&[(6, ".KK.KGGVGGVK.KK.")]));
        m.insert("gazeR", f0_with(&[(6, ".KK.KVGGVGGK.KK.")]));
        m.insert("flicker", f0_with(&[(6, ".KK.KVVVVVVK.KK."), (7, "KRRKKVGVVGVKKRRK")]));
        m.insert("flex", grid(&FX));
        m.insert(
            "danceL",
            f0_with(&[
                (5, ".KK.KRRRRRRK...."),
                (6, "KRRKKGVVVGVK.KK."),
                (7, "KRrRKVGVGVVKKRRK"),
                (8, ".KRRKGVVVGVKRrRK"),
                (9, "....KKRbbRKKRRK."),
                (13, "...KRRRRRRK....."),
                (14, "..KRrK..KrRK...."),
                (15, "..K......K......"),
            ]),
        );
        m.insert(
            "danceR",
            f0_with(&[
                (5, "....KRRRRRRK.KK."),
                (6, ".KK.KVGVVGVKKRRK"),
                (7, "KRRKKGVGGVGKRrRK"),
                (8, "KRrRKVVVVVVKRRK."),
                (9, ".KRRKKRbbRKK...."),
                (13, ".....KRRRRRRK..."),
                (14, "....KRrK..KrRK.."),
                (15, "....K......K...."),
            ]),
        );
        let cry_face: &[(usize, &str)] = &[(6, ".KK.KGVVVGVK.KK."), (7, "KRRKKVGVGVVKKRRK"), (8, "KRrRKGVVVGVKRrRK")];
        let mut cry1: Vec<(usize, &str)> = cry_face.to_vec();
        cry1.push((10, "....wKRbbRKw...."));
        m.insert("cry1", f0_with(&cry1));
        let mut cry2: Vec<(usize, &str)> = cry_face.to_vec();
        cry2.push((11, "...w.KRbbRK.w..."));
        m.insert("cry2", f0_with(&cry2));
        let mut cry3: Vec<(usize, &str)> = cry_face.to_vec();
        cry3.push((12, "..w..KRRRRK..w.."));
        m.insert("cry3", f0_with(&cry3));
        m
    })
}

fn ouroboros_frames() -> &'static BTreeMap<PetFrameName, Vec<String>> {
    static FRAMES: OnceLock<BTreeMap<PetFrameName, Vec<String>>> = OnceLock::new();
    FRAMES.get_or_init(|| {
        let parsed: BTreeMap<String, Vec<String>> = serde_json::from_str(include_str!("ouroboros_pet_frames.json")).expect("ouroboros frames");
        parsed.into_iter().map(|(k, v)| (Box::leak(k.into_boxed_str()) as &'static str, v)).collect()
    })
}

// ---------------------------------------------------------------------------
// 스텝(원본 PARA_PARA_STEPS·GAJAE_IDLE_STEPS·OUROBOROS_*_STEPS)
// ---------------------------------------------------------------------------

/// 원본 `PARA_PARA_STEPS`(일할 때의 춤 반복과 각 스킨 버스트의 "work-in" 인트로).
pub const PARA_PARA_STEPS: &[(PetFrameName, u64)] = &[("danceL", 300), ("danceR", 300), ("base", 260), ("flex", 480), ("base", 260)];

/// 원본 `GAJAE_IDLE_STEPS`.
pub const GAJAE_IDLE_STEPS: &[(PetFrameName, u64)] =
    &[("base", 1100), ("gazeL", 350), ("base", 500), ("gazeR", 350), ("base", 800), ("flicker", 150)];

const OUROBOROS_IDLE_STEPS: &[(PetFrameName, u64)] = &[
    ("idle", 1400),
    ("blink", 120),
    ("idle", 500),
    ("tongue-1", 110),
    ("tongue-2", 150),
    ("tongue-1", 90),
    ("idle", 1600),
    ("tongue-1", 110),
    ("tongue-2", 150),
    ("tongue-1", 90),
    ("idle", 2200),
    ("blink", 120),
    ("idle", 900),
    ("tongue-1", 110),
    ("tongue-2", 150),
    ("tongue-1", 90),
    ("idle", 1800),
    ("cry-1", 180),
    ("cry-2", 180),
    ("cry-3", 320),
    ("cry-2", 180),
    ("cry-3", 320),
    ("cry-2", 180),
    ("cry-3", 420),
    ("idle", 1600),
];


const OUROBOROS_HEART_STEPS: &[(PetFrameName, u64)] = &[
    ("heart-turn-0", 100),
    ("heart-turn-1", 110),
    ("heart-turn-3", 110),
    ("heart-turn-4", 110),
    ("heart-turn-5", 110),
    ("heart-turn-6", 110),
    ("heart-turn-10", 110),
    ("heart-turn-11", 110),
    ("heart", 300),
    ("heart-accent", 160),
    ("heart", 110),
    ("heart-accent", 160),
    ("heart", 350),
    ("heart-turn-11", 100),
    ("heart-turn-10", 100),
    ("heart-turn-6", 100),
    ("heart-turn-5", 100),
    ("heart-turn-4", 100),
    ("heart-turn-3", 100),
    ("heart-turn-1", 100),
    ("heart-turn-0", 100),
    ("idle", 500),
];

const OUROBOROS_WORK_ENTER_STEPS: &[(PetFrameName, u64)] = &[("enter-1", 120), ("enter-2", 120)];

const OUROBOROS_WORK_EXIT_STEPS: &[(PetFrameName, u64)] = &[("enter-2", 110), ("enter-1", 120), ("idle", 160)];

const OUROBOROS_WORK_STEPS: &[(PetFrameName, u64)] = &[
    ("spin-1", 220),
    ("spin-2", 220),
    ("spin-3", 220),
    ("spin-4", 220),
    ("spin-5", 220),
    ("spin-6", 220),
    ("spin-7", 220),
    ("spin-8", 220),
];

/// 원본 `OUROBOROS_WORK_HEART_STEPS`: enter-2, enter-1, HEART 전체, enter-1, enter-2.
const OUROBOROS_WORK_HEART_STEPS: &[(PetFrameName, u64)] = &[
    ("enter-2", 110),
    ("enter-1", 120),
    ("heart-turn-0", 100),
    ("heart-turn-1", 110),
    ("heart-turn-3", 110),
    ("heart-turn-4", 110),
    ("heart-turn-5", 110),
    ("heart-turn-6", 110),
    ("heart-turn-10", 110),
    ("heart-turn-11", 110),
    ("heart", 300),
    ("heart-accent", 160),
    ("heart", 110),
    ("heart-accent", 160),
    ("heart", 350),
    ("heart-turn-11", 100),
    ("heart-turn-10", 100),
    ("heart-turn-6", 100),
    ("heart-turn-5", 100),
    ("heart-turn-4", 100),
    ("heart-turn-3", 100),
    ("heart-turn-1", 100),
    ("heart-turn-0", 100),
    ("idle", 500),
    ("enter-1", 120),
    ("enter-2", 140),
];

/// 원본 `OUROBOROS_WORK_CRY_STEPS`: enter-2, enter-1, idle, CRY 전체, idle, enter-1, enter-2.
const OUROBOROS_WORK_CRY_STEPS: &[(PetFrameName, u64)] = &[
    ("enter-2", 110),
    ("enter-1", 120),
    ("idle", 120),
    ("cry-1", 180),
    ("cry-2", 180),
    ("cry-3", 320),
    ("cry-2", 180),
    ("cry-3", 320),
    ("cry-2", 180),
    ("cry-3", 420),
    ("idle", 220),
    ("enter-1", 120),
    ("enter-2", 140),
];

/// 원본 `PET_SKINS`에서 id로 스킨 하나를 찾는다.
pub fn pet_skin(id: PetSkinId) -> &'static PetSkin {
    static SKINS: OnceLock<Vec<PetSkin>> = OnceLock::new();
    let skins = SKINS.get_or_init(|| {
        vec![
            PetSkin {
                id: "red",
                label: "RedGajae",
                description: "The Red Crab, who likes to work-out.",
                palette: RED_PALETTE,
                frames: gajae_frames(),
                base_frame: "base",
                idle: GAJAE_IDLE_STEPS,
                work_enter: &[],
                work: PARA_PARA_STEPS,
                work_exit: &[],
                burst: PetBurst { intro: PARA_PARA_STEPS, tail: Some((&["flex", "base"], 200, 1000)) },
                work_bursts: &[],
            },
            PetSkin {
                id: "blue",
                label: "BlueGajae",
                description: "The Blue Crab, who wants to rest.",
                palette: BLUE_PALETTE,
                frames: gajae_frames(),
                base_frame: "base",
                idle: GAJAE_IDLE_STEPS,
                work_enter: &[],
                work: PARA_PARA_STEPS,
                work_exit: &[],
                burst: PetBurst { intro: PARA_PARA_STEPS, tail: Some((&["cry1", "cry2", "cry3"], 110, 990)) },
                work_bursts: &[],
            },
            PetSkin {
                id: "ouroboros",
                label: "Ouroboros",
                description: "The little snake who keeps going.",
                palette: OUROBOROS_PALETTE,
                frames: ouroboros_frames(),
                base_frame: "idle",
                idle: OUROBOROS_IDLE_STEPS,
                work_enter: OUROBOROS_WORK_ENTER_STEPS,
                work: OUROBOROS_WORK_STEPS,
                work_exit: OUROBOROS_WORK_EXIT_STEPS,
                burst: PetBurst { intro: OUROBOROS_HEART_STEPS, tail: None },
                work_bursts: &[
                    PetBurst { intro: OUROBOROS_WORK_HEART_STEPS, tail: None },
                    PetBurst { intro: OUROBOROS_WORK_CRY_STEPS, tail: None },
                ],
            },
        ]
    });
    &skins[PET_SKIN_IDS.iter().position(|s| *s == id).unwrap_or(0)]
}

/// 원본 `petBurstDurationMs`: 인트로 합 + 꼬리 지속.
pub fn pet_burst_duration_ms(burst: &PetBurst) -> u64 {
    let intro: u64 = burst.intro.iter().map(|(_, ms)| *ms).sum();
    intro + burst.tail.map(|(_, _, ms)| ms).unwrap_or(0)
}

/// 원본 `petBurstFrame`: `elapsed`가 인트로를 지나면 꼬리 프레임을 `now`로 돌린다.
pub fn pet_burst_frame(burst: &PetBurst, mut elapsed: u64, now: u64) -> PetFrameName {
    for (name, delay) in burst.intro {
        if elapsed < *delay {
            return name;
        }
        elapsed -= delay;
    }
    let Some((frames, step_ms, _)) = burst.tail else {
        return burst.intro.last().map(|(n, _)| *n).unwrap_or("base");
    };
    if frames.is_empty() {
        return burst.intro.last().map(|(n, _)| *n).unwrap_or("base");
    }
    frames[(now / step_ms) as usize % frames.len()]
}

/// 원본 `animationDuration`.
pub fn animation_duration(steps: &[(PetFrameName, u64)]) -> u64 {
    steps.iter().map(|(_, ms)| *ms).sum()
}

/// 원본 `animationFrameAt`: 절대 시계 `now % 총 길이`로 현재 프레임을 고른다.
pub fn animation_frame_at(steps: &[(PetFrameName, u64)], now: u64, fallback: PetFrameName) -> PetFrameName {
    let total = animation_duration(steps);
    if total == 0 {
        return fallback;
    }
    let mut elapsed = now % total;
    for (frame, ms) in steps {
        if elapsed < *ms {
            return frame;
        }
        elapsed -= ms;
    }
    fallback
}

/// 원본 `animationFrameAtElapsed`.
pub fn animation_frame_at_elapsed(steps: &[(PetFrameName, u64)], mut elapsed: u64, fallback: PetFrameName) -> PetFrameName {
    for (frame, ms) in steps {
        if elapsed < *ms {
            return frame;
        }
        elapsed -= ms;
    }
    fallback
}

// ---------------------------------------------------------------------------
// 문자 셀 그림(원본 `textPetFrame`·`dominantColor`·`nearestAnsi256`·`sgr`)
// ---------------------------------------------------------------------------

/// 문자 셀 펫의 너비(원본 `TEXT_PET_COLUMNS`).
pub const TEXT_PET_COLUMNS: usize = 8;

/// 원본 `nearestAnsi256`.
fn nearest_ansi256([r, g, b]: Rgb) -> u8 {
    if r == g && g == b {
        return if r < 8 { 16 } else if r > 248 { 231 } else { (232 + ((r as u16 - 8) * 46 + 247) / 494) as u8 };
    }
    (16 + 36 * ((r as u16 * 10 + 255) / 510) + 6 * ((g as u16 * 10 + 255) / 510) + (b as u16 * 10 + 255) / 510) as u8
}

/// 원본 `sgr`: truecolor면 RGB 시퀀스, 아니면 256색 시퀀스.
fn sgr(color: Rgb, background: bool, true_color: bool) -> String {
    let ch = if background { 48 } else { 38 };
    if true_color { format!("\x1b[{ch};2;{};{};{}m", color[0], color[1], color[2]) } else { format!("\x1b[{ch};5;{}m", nearest_ansi256(color)) }
}

/// 원본 `dominantColor`: 2×4 구역에서 투명이 아닌 팔레트 글자를 세어 최다 색을 돌려준다(동률은 먼저 본 색).
fn dominant_color(grid: &[String], palette: Palette, x: usize, y: usize) -> Option<Rgb> {
    let mut counts: Vec<(char, u32)> = Vec::new();
    for row in y..y + 4 {
        for column in x..x + 2 {
            let key = grid.get(row).and_then(|r| r.chars().nth(column)).unwrap_or('.');
            if pal_lookup(palette, key).is_some() {
                match counts.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, n)) => *n += 1,
                    None => counts.push((key, 1)),
                }
            }
        }
    }
    let mut selected: Option<char> = None;
    let mut count = 0;
    for (key, n) in counts {
        if n > count {
            selected = Some(key);
            count = n;
        }
    }
    selected.and_then(|k| pal_lookup(palette, k))
}

/// 원본 `textPetFrame`: 2줄×8셀 — 한 셀이 그리드 2×4(위쪽 4줄·아래쪽 4줄)의 지배 색을
/// ▀(위·아래 색)·▄(아래만)·공백으로 합성한다. 터미널 그래픽 이스케이프는 쓰지 않는다.
pub fn text_pet_frame(mode: PetSkinId, frame: PetFrameName, true_color: bool) -> Vec<String> {
    let skin = pet_skin(mode);
    let grid = skin.frames.get(frame).or_else(|| skin.frames.get(skin.base_frame)).cloned().unwrap_or_else(|| grid(&F0));
    [0usize, 8]
        .iter()
        .map(|&y| {
            let mut line = String::new();
            for x in (0..16).step_by(2) {
                let upper = dominant_color(&grid, skin.palette, x, y);
                let lower = dominant_color(&grid, skin.palette, x, y + 4);
                match (upper, lower) {
                    (None, None) => line.push(' '),
                    (Some(u), Some(l)) => {
                        line.push_str(&sgr(u, false, true_color));
                        line.push_str(&sgr(l, true, true_color));
                        line.push('▀');
                    }
                    (Some(u), None) => {
                        line.push_str(&sgr(u, false, true_color));
                        line.push('▀');
                    }
                    (None, Some(l)) => {
                        line.push_str(&sgr(l, false, true_color));
                        line.push('▄');
                    }
                }
            }
            format!("{line}\x1b[0m")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gjc_core::sanitize::strip_ansi;

    #[test]
    fn 모드_해석은_원본_규칙을_따른다() {
        assert!(is_pet_mode("off"));
        assert!(is_pet_mode("red"));
        assert!(is_pet_mode("blue"));
        assert!(is_pet_mode("ouroboros"));
        assert!(!is_pet_mode("junk"));
        assert_eq!(resolve_pet_mode("off"), "off");
        assert_eq!(resolve_pet_mode("blue"), "blue");
        // 원본: 사라진 스킨 이름은 "red"로 돌린다("off"는 명시적이면 유지).
        assert_eq!(resolve_pet_mode("junk"), "red");
        assert_eq!(resolve_pet_mode(""), "red");
    }

    #[test]
    fn 스텝_산수는_원본과_같다() {
        assert_eq!(animation_frame_at(GAJAE_IDLE_STEPS, 0, "base"), "base");
        assert_eq!(animation_frame_at(GAJAE_IDLE_STEPS, 1100, "base"), "gazeL");
        assert_eq!(animation_frame_at(GAJAE_IDLE_STEPS, 1450, "base"), "base");
        assert_eq!(animation_frame_at(GAJAE_IDLE_STEPS, 1950, "base"), "gazeR");
        assert_eq!(animation_frame_at(GAJAE_IDLE_STEPS, 2300, "base"), "base");
        assert_eq!(animation_frame_at(GAJAE_IDLE_STEPS, 3100, "base"), "flicker");
        assert_eq!(animation_frame_at_elapsed(PARA_PARA_STEPS, 600, "base"), "base");
        assert_eq!(animation_frame_at_elapsed(PARA_PARA_STEPS, 860, "base"), "flex");
        // red: 인트로 1600 + 꼬리 1000, blue: 인트로 1600 + 꼬리 990.
        assert_eq!(pet_burst_duration_ms(&pet_skin("red").burst), 2600);
        assert_eq!(pet_burst_duration_ms(&pet_skin("blue").burst), 2590);
        let b = pet_skin("red").burst;
        assert_eq!(pet_burst_frame(&b, 0, 0), "danceL");
        assert_eq!(pet_burst_frame(&b, 1600, 0), "flex");
        assert_eq!(pet_burst_frame(&b, 1600, 200), "base");
        let o = pet_skin("ouroboros").burst;
        assert_eq!(pet_burst_frame(&o, pet_burst_duration_ms(&o) + 50, 0), "idle");
    }

    #[test]
    fn 문자_그림은_2줄_8셀이고_지배색_합성을_따른다() {
        let art = text_pet_frame("red", "base", false);
        assert_eq!(art.len(), 2);
        for line in &art {
            // 줄 끝은 리셋, 셀 문자는 ▀·▄·공백뿐이다.
            assert!(line.ends_with("\x1b[0m"));
            let stripped = strip_ansi(line);
            assert_eq!(stripped.chars().count(), TEXT_PET_COLUMNS);
            assert!(stripped.chars().all(|c| matches!(c, '▀' | '▄' | ' ')));
        }
        // 256색 경로는 38;5·48;5만 쓰고, truecolor 경로는 38;2·48;2를 쓴다.
        assert!(art.join("").contains(";5;") && !art.join("").contains(";2;"));
        let tc = text_pet_frame("red", "base", true);
        assert!(tc.join("").contains(";2;"));
        // 알 수 없는 프레임 이름은 base로 돌아간다(원본 `skin.frames[frame] ?? frames[baseFrame]`).
        assert_eq!(text_pet_frame("red", "nonexistent", false), text_pet_frame("red", "base", false));
    }

    #[test]
    fn 스킨과_프레임이_모두_있다() {
        for id in PET_SKIN_IDS {
            let s = pet_skin(id);
            assert!(s.frames.contains_key(s.base_frame), "{id}");
            for (name, _) in s.idle.iter().chain(s.work) {
                assert!(s.frames.contains_key(name), "{id} {name}");
            }
        }
        // ouroboros 전이·버스트 프레임도 모두 찾을 수 있다.
        let s = pet_skin("ouroboros");
        for (name, _) in s.work_enter.iter().chain(s.work_exit).chain(s.burst.intro) {
            assert!(s.frames.contains_key(name), "ouroboros {name}");
        }
        for b in s.work_bursts {
            for (name, _) in b.intro {
                assert!(s.frames.contains_key(name), "ouroboros work burst {name}");
            }
        }
    }
}
