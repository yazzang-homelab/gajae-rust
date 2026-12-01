//! `/pet`(원본 `builtin-registry.ts`의 `pet.handleTui` + `pet-selector.ts` + `pet-capability.ts`)와
//! 펫 위젯 상태기(원본 `gajae-pet-widget.ts`의 문자 셀 경로 — `#tick`·`#pickFrame`·
//! `#syncWorkingState`·버스트 스케줄링·`#applyMode`·`#mountEditor`·`#previewMode`·
//! `#commitPreviewMode`).
//!
//! 이식하지 않은 것(이유): 픽셀 프로토콜(SIXEL·kitty·iTerm2) 인코딩·래스터 임차·바닥 컨테이너
//! 방출·`iterm-pet-transport.ts` — 이 재구현은 문자 셀 펫("text")만 그린다(원본의 모든 터미널
//! 폴백). `isPetAvailable()`은 원본도 항상 `true`라 비가용 경고 분기는 여기서도 죽은 코드가
//! 되므로 함수 형태만 남긴다.

use std::cell::RefCell;
use std::rc::Rc;

use gjc_session::Settings;
use gjc_session::settings_write::set_global;
use gjc_tui::animation_scheduler::AnimationCadence;
use gjc_tui::component::{ComponentRef, Container};
use gjc_tui::terminal::Terminal;
use gjc_ui::components::pet_data::{
    PetBurst, PetFrameName, PetMode, animation_duration, animation_frame_at, animation_frame_at_elapsed, is_pet_mode, pet_burst_duration_ms, pet_burst_frame,
    pet_mode, pet_skin, resolve_pet_mode,
};
use gjc_ui::components::pet_framed_editor::{PetArtState, PetFramedEditor};
use gjc_ui::components::pet_selector::{is_pet_available, pet_select_items};
use serde_json::json;

use super::driver::App;
use super::selector::SelectorEvent;

/// 원본 `PET_COMMAND_HINT`.
const PET_COMMAND_HINT: &str = "[off|RedGajae|BlueGajae|Ouroboros]";

/// 원본 `PET_SIDE_MARGIN`: 펫 오른쪽의 한 칸 여백.
const PET_SIDE_MARGIN: usize = 1;
/// 원본 `AUTO_FLEX_MIN_GAP_MS`·`AUTO_FLEX_MAX_GAP_MS`.
const AUTO_FLEX_MIN_GAP_MS: u64 = 12_000;
const AUTO_FLEX_MAX_GAP_MS: u64 = 40_000;
/// 원본 `OUROBOROS_WORK_BURST_MIN_GAP_MS`·`OUROBOROS_WORK_BURST_MAX_GAP_MS`.
const OUROBOROS_WORK_BURST_MIN_GAP_MS: u64 = 14_000;
const OUROBOROS_WORK_BURST_MAX_GAP_MS: u64 = 30_000;
/// 원본 `PREVIEW_INTRO_MS`.
const PREVIEW_INTRO_MS: u64 = 2_300;

/// 원본 `PET_COMMAND_DEPRECATED_INPUTS`.
fn deprecated_mode(raw: &str) -> Option<PetMode> {
    match raw {
        "on" => Some("red"),
        "red" => Some("red"),
        "blue" => Some("blue"),
        _ => None,
    }
}

/// 원본 `PET_COMMAND_OPTIONS`의 이름들(라벨을 소문자로 — `/pet redgajae` 등).
fn option_mode(raw: &str) -> Option<PetMode> {
    match raw {
        "off" => Some("off"),
        "redgajae" => Some("red"),
        "bluegajae" => Some("blue"),
        "ouroboros" => Some("ouroboros"),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlexSource {
    Preview,
    Working,
}

/// 펫 위젯의 애니메이션 상태(원본 `GajaePetWidget`의 비픽셀 필드들).
pub struct PetWidget {
    /// 편집기를 감싼 프레임 컴포넌트(활성일 때 컴포저 자리에 걸린다).
    framed: ComponentRef,
    /// 같은 컴포넌트의 타입을 유지한 손잡이(`set_reserve`·`can_fit`용).
    pet_editor: Rc<RefCell<PetFramedEditor>>,
    /// `PetFramedEditor`가 렌더 때 읽는 (스킨, 프레임).
    art: PetArtState,
    /// 안쪽 컴포저(모드가 "off"일 때 돌려놓는 것).
    editor: ComponentRef,
    mode: PetMode,
    frame: PetFrameName,
    working: bool,
    /// (시작 시각, 전이 스텝) — 원본 `workTransition`.
    work_transition: Option<(u64, &'static [(PetFrameName, u64)])>,
    active_burst: Option<PetBurst>,
    flex_until: u64,
    flex_source: Option<FlexSource>,
    preview_flex_at: u64,
    next_auto_flex_at: u64,
    next_work_burst_at: u64,
    work_burst_index: usize,
    /// 스케줄러 등록 id(활성일 때만).
    animation: Option<u64>,
    /// 원본 `options.isWorking`(여기서는 `loadingAnimation !== undefined` 몫).
    is_working: Rc<dyn Fn() -> bool>,
}

impl PetWidget {
    /// `pet_editor`는 `inner` 편집기를 감싼 `PetFramedEditor`(아직 걸지 않은 상태)고 `framed`는 그걸 `ComponentRef`로 눌러 담은 것, `art`는 그 안의 그림 칸이다.
    pub fn new(pet_editor: Rc<RefCell<PetFramedEditor>>, framed: ComponentRef, art: PetArtState, editor: ComponentRef, is_working: Rc<dyn Fn() -> bool>) -> Self {
        Self {
            framed,
            pet_editor,
            art,
            editor,
            mode: "off",
            frame: "base",
            working: false,
            work_transition: None,
            active_burst: None,
            flex_until: 0,
            flex_source: None,
            preview_flex_at: 0,
            next_auto_flex_at: 0,
            next_work_burst_at: 0,
            work_burst_index: 0,
            animation: None,
            is_working,
        }
    }

    /// 원본 `remountComposer`: 선택기가 걷힐 때 되돌릴 컴포저 컴포넌트(모드가 "off"면 편집기, 아니면 프레임).
    pub fn composer_component(&self) -> ComponentRef {
        if self.mode == "off" { self.editor.clone() } else { self.framed.clone() }
    }

    /// 원본 `#applyMode`(마운트·애니메이션은 부르는 쪽이 맡는다): 상태·그림·예비폭을 갱신한다.
    /// `mount`(원본 `mountComposer`)가 참일 때만 `#mountEditor`로 입력창 자리를 건다 —
    /// 미리보기(`previewMode` → `mountComposer=false`)는 위젯 상태만 바꿔 선택기가 자리를 지킨다.
    /// 반환값: 지금 이 위젯에 80ms 애니메이션이 걸려 있어야 하는가.
    fn apply(&mut self, mode: PetMode, mount: bool, container: &RefCell<Container>, columns: usize) -> bool {
        if mode == self.mode {
            if mode == "off" {
                return false;
            }
            if self.framed_can_fit(columns) {
                self.set_mounted(container, true);
            }
            return self.animation.is_none();
        }
        if mode == "off" {
            self.mode = mode;
            self.frame = "base";
            self.work_transition = None;
            self.active_burst = None;
            self.flex_until = 0;
            self.flex_source = None;
            self.next_auto_flex_at = 0;
            self.preview_flex_at = 0;
            self.pet_editor.borrow_mut().set_reserve(0);
            *self.art.borrow_mut() = None;
            if mount {
                self.set_mounted(container, false);
            }
            return false;
        }
        self.mode = mode;
        let skin = pet_skin(mode);
        self.frame = skin.base_frame;
        self.flex_until = 0;
        self.active_burst = None;
        self.flex_source = None;
        self.working = (self.is_working)();
        self.work_transition = None;
        self.next_work_burst_at = 0;
        self.work_burst_index = 0;
        self.preview_flex_at = 0;
        self.next_auto_flex_at = 0;
            self.pet_editor.borrow_mut().set_reserve(gjc_ui::components::pet_data::TEXT_PET_COLUMNS + PET_SIDE_MARGIN);
        *self.art.borrow_mut() = Some((mode, self.frame));
        if mount {
            self.set_mounted(container, true);
        }
        self.animation.is_none()
    }

    /// 원본 `#mountEditor`: `framed`가 참이면 프레임 에디터, 아니면 안쪽 편집기를 입력창 자리에 둔다.
    fn set_mounted(&mut self, container: &RefCell<Container>, framed: bool) {
        let mut c = container.borrow_mut();
        c.detach_all();
        c.add_child(if framed { self.framed.clone() } else { self.editor.clone() });
    }

    /// 원본 `PetFramedEditor.canFit`(예비폭이 있고 `width > reserve + 8`일 때).
    fn framed_can_fit(&self, columns: usize) -> bool {
        self.pet_editor.borrow().can_fit(columns)
    }

    /// 원본 `#syncWorkingState`: working이 바뀌면 진행 중 버스트를 지우고 전이 스텝을 단다.
    fn sync_working_state(&mut self, now: u64) {
        if self.mode == "off" {
            return;
        }
        let skin = pet_skin(self.mode);
        let working = (self.is_working)();
        if working != self.working {
            self.working = working;
            self.flex_until = 0;
            self.active_burst = None;
            self.next_work_burst_at = 0;
            let steps = if working { skin.work_enter } else { skin.work_exit };
            self.work_transition = if steps.is_empty() { None } else { Some((now, steps)) };
        }
    }

    /// 원본 `#scheduleAutoFlex`.
    fn schedule_auto_flex(&mut self, now: u64) {
        self.next_auto_flex_at = now + AUTO_FLEX_MIN_GAP_MS + (rand::random::<f64>() * (AUTO_FLEX_MAX_GAP_MS - AUTO_FLEX_MIN_GAP_MS) as f64) as u64;
    }

    /// 원본 `#scheduleWorkBurst`.
    fn schedule_work_burst(&mut self, now: u64) {
        self.next_work_burst_at = now + OUROBOROS_WORK_BURST_MIN_GAP_MS + (rand::random::<f64>() * (OUROBOROS_WORK_BURST_MAX_GAP_MS - OUROBOROS_WORK_BURST_MIN_GAP_MS) as f64) as u64;
    }

    /// 원본 `#tick`의 문자 경로: 버스트 스케줄을 돌리고, 프레임이 바뀌면 참(렌더 요청).
    pub fn tick(&mut self, now: u64) -> bool {
        if self.mode == "off" {
            return false;
        }
        self.sync_working_state(now);
        let working = (self.is_working)();
        if !working {
            self.next_auto_flex_at = 0;
            if self.flex_source == Some(FlexSource::Working) {
                self.flex_until = 0;
                self.flex_source = None;
            }
        }
        if now >= self.flex_until {
            self.flex_until = 0;
            self.flex_source = None;
            if self.preview_flex_at != 0 && now >= self.preview_flex_at {
                let burst = pet_skin(self.mode).burst;
                self.active_burst = Some(burst);
                self.flex_until = now + pet_burst_duration_ms(&burst);
                self.flex_source = Some(FlexSource::Preview);
                self.preview_flex_at = 0;
            } else if working && pet_skin(self.mode).work_bursts.is_empty() {
                // 원본 `autoFlexGapMs`가 비지 않고 스킨에 workBursts가 없는 스킨(red·blue)의 자동 버스트.
                if self.next_auto_flex_at == 0 {
                    self.schedule_auto_flex(now);
                } else if now >= self.next_auto_flex_at {
                    let burst = pet_skin(self.mode).burst;
                    self.active_burst = Some(burst);
                    let burst_ms = pet_burst_duration_ms(&burst);
                    self.flex_until = now + burst_ms;
                    self.flex_source = Some(FlexSource::Working);
                    self.schedule_auto_flex(now + burst_ms);
                }
            }
        }
        if working && !pet_skin(self.mode).work_bursts.is_empty() && self.work_transition.is_none() && now >= self.flex_until {
            if self.next_work_burst_at == 0 {
                self.schedule_work_burst(now);
            } else if now >= self.next_work_burst_at {
                let skin = pet_skin(self.mode);
                let burst = skin.work_bursts[self.work_burst_index % skin.work_bursts.len()];
                self.work_burst_index += 1;
                self.active_burst = Some(burst);
                self.flex_until = now + pet_burst_duration_ms(&burst);
                self.flex_source = Some(FlexSource::Working);
                self.schedule_work_burst(self.flex_until);
            }
        }
        let frame = self.pick_frame(now);
        if frame != self.frame {
            self.frame = frame;
            *self.art.borrow_mut() = Some((self.mode, frame));
            return true;
        }
        false
    }

    /// 원본 `#pickFrame`: 전이 → 버스트 → work → idle 차례.
    fn pick_frame(&mut self, now: u64) -> PetFrameName {
        if self.mode == "off" {
            return "base";
        }
        let skin = pet_skin(self.mode);
        if let Some((started, steps)) = self.work_transition {
            let elapsed = now.saturating_sub(started);
            if elapsed < animation_duration(steps) {
                return animation_frame_at_elapsed(steps, elapsed, skin.base_frame);
            }
            self.work_transition = None;
        }
        if now < self.flex_until {
            let burst = self.active_burst.unwrap_or(skin.burst);
            let elapsed = now - (self.flex_until - pet_burst_duration_ms(&burst));
            return pet_burst_frame(&burst, elapsed, now);
        }
        if self.working {
            return animation_frame_at(skin.work, now, skin.base_frame);
        }
        animation_frame_at(skin.idle, now, skin.base_frame)
    }
}

// ---------------------------------------------------------------------------
// 앱 연결(`App.pet`을 쓰는 진입점)
// ---------------------------------------------------------------------------

impl App {
    /// 원본 `#applyMode`: 위젯 상태를 갱신하고 필요하면 프레임 에디터를 걸며 애니메이션을 붙인다·뗀다.
    pub(crate) fn apply_pet_mode(&mut self, mode: PetMode, mount: bool) {
        if !is_pet_mode(mode) {
            return;
        }
        let container = self.sel.editor_container.clone();
        let columns = self.term.columns();
        let pet = self.pet.clone();
        let now = self.now_ms();
        let need = {
            let mut w = pet.borrow_mut();
            w.apply(mode, mount, &container, columns)
        };
        if need {
            let (scheduler, widget, request) = (self.shared.scheduler.clone(), pet.clone(), self.shared.request.clone());
            let id = scheduler.borrow_mut().register(
                Box::new(move |now_ms| {
                    if widget.borrow_mut().tick(now_ms as u64) {
                        (request)();
                    }
                }),
                AnimationCadence::Ms80,
                now,
            );
            pet.borrow_mut().animation = Some(id);
        }
        if pet.borrow().mode == "off"
            && let Some(id) = pet.borrow_mut().animation.take()
        {
            self.shared.scheduler.borrow_mut().unregister(id);
        }
        self.dirty.set(true);
    }

    /// 원본 `previewPetMode`(=`petWidget.previewMode`): 화면에는 안 걸고 위젯 상태만 바꾼 뒤
    /// 미리보기 버스트를 예약한다(선택기 미리보기·취소 복원·`/settings`의 `pet.mode` 변경 모두 이 길이다).
    pub(crate) fn preview_pet_mode(&mut self, mode: &str) {
        let Some(mode) = pet_mode(mode) else { return };
        self.apply_pet_mode(mode, false);
        self.pet.borrow_mut().preview_flex_at = self.now_ms() + PREVIEW_INTRO_MS;
    }

    /// 원본 `setPetMode`: `pet.mode`를 전역 설정에 쓰고 위젯에 적용한다. 성공하면 참.
    pub(crate) fn set_pet_mode(&mut self, mode: &str) -> bool {
        if !is_pet_available() {
            self.shared.chat.borrow_mut().show_warning("Pets aren't available in this terminal — the composer overlay needs Kitty, Ghostty, WezTerm, or a terminal with compatible Sixel support.");
            return false;
        }
        let Some(mode) = pet_mode(mode) else { return false };
        if let Err(e) = set_global(&self.paths, "pet.mode", json!(mode)) {
            self.shared.chat.borrow_mut().show_error(&e);
            return false;
        }
        self.apply_pet_mode(mode, true);
        true
    }
}

/// 원본 `showPetSelector`: 현재 모드를 선택해 둔 FramedSelect — 선택 변경은 미리보기, Enter는 확정, Esc는 되돌림.
fn show_pet_selector(app: &mut App) {
    let settings = Settings::load(&app.paths, &app.cwd);
    let initial = resolve_pet_mode(settings.get_str("pet.mode").unwrap_or("off"));
    let items = pet_select_items(initial);
    app.open_framed_select(None, &items, 10, Some(initial), {
        Box::new(move |app, event| match event {
            SelectorEvent::Preview(value) => app.preview_pet_mode(&value),
            SelectorEvent::Select(value) => {
                if app.set_pet_mode(&value) {
                    app.close_selector();
                }
            }
            SelectorEvent::Cancel => {
                app.preview_pet_mode(initial);
                app.close_selector();
            }
        })
    });
}

/// `/pet`(원본 `pet.handleTui`).
pub fn pet(app: &mut App, args: &str) {
    let raw = args.trim().to_lowercase();
    if raw.is_empty() {
        show_pet_selector(app);
        return;
    }
    let mode = option_mode(&raw).or_else(|| deprecated_mode(&raw));
    match mode {
        Some(mode) => {
            if app.set_pet_mode(mode) {
                let name = if mode == "off" { "Gajae pet hidden".to_string() } else { format!("{} is here", pet_skin(mode).label) };
                app.shared.chat.borrow_mut().show_status(&name);
            }
        }
        None => app.shared.chat.borrow_mut().show_status(&format!("Usage: /pet {PET_COMMAND_HINT}")),
    }
}
