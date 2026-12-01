//! `/pet` 선택기 항목(원본 `modes/components/pet-selector.ts`·`pet-capability.ts`의
//! `PET_OPTIONS`·`createPetSelectItems`와 경고 문구).
//!
//! 원본의 `isPetAvailable()`은 언제나 `true`를 돌려준다("The text pet works on every terminal") —
//! 이 재구현은 문자 셀 펫만 그리므로 `available`은 항상 `true`다. 그렇다 해도 항목 생성 규칙은
//! 원본 그대로 둔다(비가용 플래그는 미래의 그래픽 경로를 위한 것이다).

use gjc_tui::components::SelectItem;

use super::pet_data::{PET_SKIN_IDS, PetMode, pet_skin};

/// 원본 `PET_UNAVAILABLE_WARNING`.
pub const PET_UNAVAILABLE_WARNING: &str = "⚠ Pets aren't available in this terminal — the composer overlay needs Kitty, Ghostty, WezTerm, or a terminal with compatible Sixel support.";
/// 원본 `PET_MULTIPLEXER_UNAVAILABLE_WARNING`.
pub const PET_MULTIPLEXER_UNAVAILABLE_WARNING: &str = "⚠ Pets aren't available inside terminal multiplexers — the composer overlay needs Kitty, Ghostty, WezTerm, or a terminal with compatible Sixel support.";

/// 원본 `PET_UNAVAILABLE_DESCRIPTION`(비가용일 때 모두에게).
pub const PET_UNAVAILABLE_DESCRIPTION: &str = "Unavailable";
/// 원본 `PET_SAVED_UNAVAILABLE_DESCRIPTION`(비가용인데 저장된 모드일 때).
pub const PET_SAVED_UNAVAILABLE_DESCRIPTION: &str = "Saved, unavailable — requires compatible Kitty or Sixel overlay rendering";

/// 원본 `isPetAvailable`: 문자 펫은 모든 터미널에서 된다.
pub fn is_pet_available() -> bool {
    true
}

/// 원본 `PET_OPTIONS` 한 항목의 (value, label, description).
pub type PetOption = (&'static str, &'static str, &'static str);

/// 원본 `PET_OPTIONS`: "off" + 스킨 메뉴 차례.
pub fn pet_options() -> Vec<PetOption> {
    let mut out: Vec<PetOption> = vec![("off", "Off", "No pet")];
    for id in PET_SKIN_IDS {
        let s = pet_skin(id);
        out.push((id, s.label, s.description));
    }
    out
}

/// 원본 `createPetSelectItems`.
pub fn create_pet_select_items(options: &[PetOption], current_value: &str, available: bool) -> Vec<SelectItem> {
    options
        .iter()
        .map(|(value, label, description)| {
            let disabled = !available && *value != "off";
            let current = *value == current_value;
            let saved_unavailable = disabled && current;
            SelectItem {
                value: value.to_string(),
                label: if saved_unavailable { format!("{label} (saved)") } else { label.to_string() },
                description: Some(if disabled {
                    (if saved_unavailable { PET_SAVED_UNAVAILABLE_DESCRIPTION } else { PET_UNAVAILABLE_DESCRIPTION }).to_string()
                } else {
                    format!("{description}{}", if current { " (current)" } else { "" })
                }),
                hint: None,
                disabled,
            }
        })
        .collect()
}

/// `/pet` 선택기의 항목 목록(원본 `showPetSelector`의 `createPetSelectItems(PET_OPTIONS, current, available)`).
pub fn pet_select_items(current: PetMode) -> Vec<SelectItem> {
    create_pet_select_items(&pet_options(), current, is_pet_available())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 항목은_원본_순서와_문구를_따른다() {
        let items = pet_select_items("off");
        assert_eq!(items.len(), 4);
        assert_eq!((items[0].value.as_str(), items[0].label.as_str(), items[0].description.as_deref()), ("off", "Off", Some("No pet (current)")));
        assert_eq!(items[1].value.as_str(), "red");
        assert_eq!(items[1].label.as_str(), "RedGajae");
        assert_eq!(items[1].description.as_deref(), Some("The Red Crab, who likes to work-out."));
        assert_eq!(items[2].label.as_str(), "BlueGajae");
        assert_eq!(items[3].label.as_str(), "Ouroboros");
        // red가 저장 모드면 그쪽에만 (current)가 붙는다.
        let items = pet_select_items("red");
        assert_eq!(items[0].description.as_deref(), Some("No pet"));
        assert_eq!(items[1].description.as_deref(), Some("The Red Crab, who likes to work-out. (current)"));
    }

    #[test]
    fn 비가용이면_off를_빼고_막고_저장_모드에는_saved를_단다() {
        let items = create_pet_select_items(&pet_options(), "blue", false);
        assert!(!items[0].disabled);
        assert!(items[1].disabled && items[2].disabled && items[3].disabled);
        assert_eq!(items[2].label.as_str(), "BlueGajae (saved)");
        assert_eq!(items[2].description.as_deref(), Some(PET_SAVED_UNAVAILABLE_DESCRIPTION));
        assert_eq!(items[1].description.as_deref(), Some(PET_UNAVAILABLE_DESCRIPTION));
    }
}
