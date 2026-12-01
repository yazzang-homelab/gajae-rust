//! 의미 기반 뷰포트 앵커(원본 `packages/tui/src/tui.ts`의 `ViewportAnchor*`·`revealViewportAnchor`·
//! `#resolveManualAnchor`·`#resolvePreparedManualAnchor`·`scrollViewportBy`의 핀 선택).
//!
//! 앵커는 대화 컴포넌트의 어느 렌더 줄이 어느 의미(예: 사용자 턴 하나)에 속하는지를 나타낸다.
//! 수동 뷰포트는 이 앵커로 잡은 내용이 폭 변화(다시 감기)나 새 출력에도 같은 화면 자리에 머물게 한다.
//! 이 파일은 계산만 한다(원본의 순수 부분). 상태 소유·그리기는 `tui.rs`가 맡는다.

/// 의미 앵커의 내구 식별자(원본 `ViewportAnchorId`). 사용자 턴은 `user:entry:<엔트리 id>` 또는 `user:local:occurrence:<n>`.
pub type ViewportAnchorId = String;

/// 렌더 줄 하나에 붙는 앵커(원본 `ViewportAnchorRow`): 이 줄이 덮는 원문 그래핌·셀 구간.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewportAnchorRow {
    pub id: ViewportAnchorId,
    pub grapheme_start: usize,
    pub grapheme_end: usize,
    pub cell_start: usize,
    pub cell_end: usize,
}

/// 앵커를 아는 렌더 결과(원본 `ViewportAnchorRender`): 줄과 평행한 앵커 배열(줄 수가 같아야 한다).
#[derive(Clone, Debug, Default)]
pub struct ViewportAnchorRender {
    pub lines: Vec<String>,
    pub anchors: Vec<Option<ViewportAnchorRow>>,
}

/// 한 프레임에서 앵커 원천 컴포넌트가 차지하는 위치(원본 `ViewportAnchorFrame`):
/// `anchors`는 그 컴포넌트의 줄과 평행하고, 프레임의 절대 줄은 `start_row + row`다.
#[derive(Clone, Debug)]
pub struct ViewportAnchorFrame {
    pub start_row: usize,
    pub anchors: Vec<Option<ViewportAnchorRow>>,
}

/// 원본 `revealViewportAnchor`의 `alignment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorAlignment {
    Top,
    Center,
    Bottom,
}

/// 수동 뷰포트가 잡은 의미 하나(원본 `ManualViewportAnchor`): 이 앵커의 이 그래핌·셀 자리가 화면의 `desired_screen_row`에 와야 한다.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManualViewportAnchor {
    pub id: ViewportAnchorId,
    pub grapheme_index: usize,
    pub cell_offset: usize,
    pub desired_screen_row: usize,
}

/// `revealViewportAnchor`의 계산 결과: 잡을 앵커와 대체 앵커들(가까운 순).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevealPlan {
    /// 계산상의 목표 뷰포트 맨 윗줄(대체 앵커 후보를 고를 때 쓴다; 실제 위치는 해법이 정한다).
    pub target_top: usize,
    pub anchor: ManualViewportAnchor,
    pub fallbacks: Vec<ManualViewportAnchor>,
}

/// 정렬에 따른 원하는 화면 줄(원본: top=0, center=floor(capacity/2), bottom=capacity-1).
pub fn desired_row_for(alignment: AnchorAlignment, capacity: usize) -> usize {
    match alignment {
        AnchorAlignment::Top => 0,
        AnchorAlignment::Center => capacity / 2,
        AnchorAlignment::Bottom => capacity.saturating_sub(1),
    }
}

/// 프레임에서 이 id의 앵커 줄(원본: 첫 번째, bottom 정렬이면 마지막).
pub fn find_anchor_row(frame: &ViewportAnchorFrame, id: &str, alignment: AnchorAlignment) -> Option<usize> {
    if alignment == AnchorAlignment::Bottom {
        frame.anchors.iter().rposition(|a| a.as_ref().is_some_and(|a| a.id == id))
    } else {
        frame.anchors.iter().position(|a| a.as_ref().is_some_and(|a| a.id == id))
    }
}

/// 원본 `revealViewportAnchor`의 순수 계산 부분(1726~1790): 프레임에서 앵커를 찾아 잡을 앵커와 대체 앵커를 정한다.
/// 앵커가 없으면 `None`(호출자는 아무 일도 하지 않는다).
pub fn plan_reveal(frame: &ViewportAnchorFrame, id: &str, alignment: AnchorAlignment, capacity: usize) -> Option<RevealPlan> {
    let selected_row = find_anchor_row(frame, id, alignment)?;
    let selected = frame.anchors[selected_row].as_ref()?;
    let desired_screen_row = desired_row_for(alignment, capacity);
    let target_top = (frame.start_row + selected_row).saturating_sub(desired_screen_row);
    let anchor = ManualViewportAnchor {
        id: selected.id.clone(),
        grapheme_index: if alignment == AnchorAlignment::Bottom { selected.grapheme_start.max(selected.grapheme_end.saturating_sub(1)) } else { selected.grapheme_start },
        cell_offset: if alignment == AnchorAlignment::Bottom { selected.cell_start.max(selected.cell_end.saturating_sub(1)) } else { selected.cell_start },
        desired_screen_row,
    };
    let first_candidate = target_top.saturating_sub(frame.start_row);
    let last_candidate = (target_top + capacity).saturating_sub(frame.start_row).min(frame.anchors.len());
    let mut fallbacks: Vec<ManualViewportAnchor> = Vec::new();
    for row in first_candidate..last_candidate {
        let Some(a) = frame.anchors.get(row).and_then(Option::as_ref) else { continue };
        if row == selected_row {
            continue;
        }
        fallbacks.push(ManualViewportAnchor {
            id: a.id.clone(),
            grapheme_index: a.grapheme_start,
            cell_offset: a.cell_start,
            desired_screen_row: (row + frame.start_row).saturating_sub(target_top),
        });
    }
    fallbacks.sort_by_key(|f| f.desired_screen_row.abs_diff(anchor.desired_screen_row));
    Some(RevealPlan { target_top, anchor, fallbacks })
}

/// 원본 `#resolveManualAnchor`: 새 프레임에서 잡은 앵커(같은 id·그래핌·셀 자리를 덮는 줄)를 찾아
/// 그 줄이 `desired_screen_row`에 오도록 하는 뷰포트 맨 윗줄. 없으면 `None`.
pub fn resolve_anchor(frame: &ViewportAnchorFrame, anchor: &ManualViewportAnchor) -> Option<usize> {
    let row = frame.anchors.iter().position(|c| {
        c.as_ref().is_some_and(|c| {
            c.id == anchor.id && c.grapheme_start <= anchor.grapheme_index && anchor.grapheme_index < c.grapheme_end && c.cell_start <= anchor.cell_offset && anchor.cell_offset < c.cell_end
        })
    })?;
    Some((frame.start_row + row).saturating_sub(anchor.desired_screen_row))
}

/// 원본 `#resolvePreparedManualAnchor`: 대체 앵커를 차례로 시험하고, 그래도 없으면 마지막 수동 위치에서
/// 가장 가까운 앵커 줄을 새로 잡는다. 돌려주는 앵커로 소유를 갈아끼워야 한다. 그마저 없으면 `None`.
pub fn resolve_prepared(
    frame: &ViewportAnchorFrame,
    previous: Option<&ManualViewportAnchor>,
    fallbacks: &[ManualViewportAnchor],
    manual_top: usize,
) -> Option<(usize, ManualViewportAnchor)> {
    for fallback in fallbacks {
        if let Some(top) = resolve_anchor(frame, fallback) {
            return Some((top, fallback.clone()));
        }
    }
    if frame.anchors.is_empty() {
        return None;
    }
    let desired = previous.map_or(0, |p| p.desired_screen_row);
    let target_row = (manual_top + desired).saturating_sub(frame.start_row).min(frame.anchors.len() - 1);
    let mut selected_row: Option<usize> = None;
    for distance in 0..frame.anchors.len() {
        for row in [target_row.checked_sub(distance), Some(target_row + distance)].into_iter().flatten() {
            if row < frame.anchors.len() && frame.anchors[row].is_some() {
                selected_row = Some(row);
                break;
            }
        }
        if selected_row.is_some() {
            break;
        }
    }
    let selected = frame.anchors[selected_row?].as_ref()?;
    let anchor = ManualViewportAnchor { id: selected.id.clone(), grapheme_index: selected.grapheme_start, cell_offset: selected.cell_start, desired_screen_row: desired };
    let top = resolve_anchor(frame, &anchor)?;
    Some((top, anchor))
}

/// 수동 스크롤의 핀 종류(원본 `scrollViewportBy`의 `pin` 옵션): `Edge`는 PageUp/PageDown(가장자리),
/// `Stable`은 미세한 바퀴 움직임(가운데·유지).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollPin {
    Edge,
    Stable,
}

/// 원본 `scrollViewportBy`의 핀 선택(1835~1905): 목표 뷰포트에서 앵커가 있는 줄 가운데 원하는 화면 줄에
/// 가장 가까운 것을 잡고(같은 거리면 스크롤 방향쪽), 나머지를 대체 앵커로 둔다. 앵커가 하나도 없으면
/// `None`(수치 소유로 돌아간다 — 원본 주석: 도구 출력 같은 비의미 줄뿐인 쪽지).
#[allow(clippy::too_many_arguments)]
pub fn select_scroll_pin(
    frame: &ViewportAnchorFrame,
    target_top: usize,
    capacity: usize,
    direction: i64,
    pin: ScrollPin,
    current_desired_row: Option<usize>,
) -> Option<(ManualViewportAnchor, Vec<ManualViewportAnchor>)> {
    let desired_screen_row = current_desired_row.unwrap_or(match pin {
        ScrollPin::Edge if direction < 0 => 0,
        ScrollPin::Edge => capacity.saturating_sub(1),
        ScrollPin::Stable => capacity / 2,
    });
    // signed로 계산한다: targetRow·후보가 프레임 범위 밖으로 나갈 수 있다.
    let target_row = target_top as i64 + desired_screen_row as i64 - frame.start_row as i64;
    let first_candidate = (target_top as i64 - frame.start_row as i64).max(0) as usize;
    let last_candidate = ((target_top + capacity) as i64 - frame.start_row as i64).max(0).min(frame.anchors.len() as i64) as usize;
    let mut selected: Option<usize> = None;
    for row in first_candidate..last_candidate {
        if frame.anchors[row].is_none() {
            continue;
        }
        let better = match selected {
            None => true,
            Some(cur) => {
                let (d_new, d_cur) = ((row as i64 - target_row).abs(), (cur as i64 - target_row).abs());
                d_new < d_cur || (d_new == d_cur && if direction < 0 { row < cur } else { row > cur })
            }
        };
        if better {
            selected = Some(row);
        }
    }
    let selected_row = selected?;
    // 원본은 첫 핀·대체 모두 같은 규칙으로 그래핌·셀을 잡는다: 올릴 때는 구간 앞, 내릴 때는 구간 끝.
    let anchor_at = |row: usize| {
        let a = frame.anchors[row].as_ref().unwrap();
        ManualViewportAnchor {
            id: a.id.clone(),
            grapheme_index: if direction < 0 { a.grapheme_start } else { a.grapheme_start.max(a.grapheme_end.saturating_sub(1)) },
            cell_offset: if direction < 0 { a.cell_start } else { a.cell_start.max(a.cell_end.saturating_sub(1)) },
            desired_screen_row: (row + frame.start_row).saturating_sub(target_top),
        }
    };
    let primary = anchor_at(selected_row);
    let mut fallbacks: Vec<ManualViewportAnchor> = Vec::new();
    for row in first_candidate..last_candidate {
        if row == selected_row || frame.anchors[row].is_none() {
            continue;
        }
        fallbacks.push(anchor_at(row));
    }
    fallbacks.sort_by_key(|f| f.desired_screen_row.abs_diff(primary.desired_screen_row));
    Some((primary, fallbacks))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, gs: usize, ge: usize) -> Option<ViewportAnchorRow> {
        Some(ViewportAnchorRow { id: id.to_string(), grapheme_start: gs, grapheme_end: ge, cell_start: gs, cell_end: ge })
    }

    /// 사용자 메시지 세 통이 있는 프레임: 각 메시지는 줄마다 떨어진 그래핌 구간을 갖는다.
    fn frame() -> ViewportAnchorFrame {
        ViewportAnchorFrame {
            start_row: 2,
            anchors: vec![
                None,       // "user" 라벨
                row("u1", 0, 1),
                row("u1", 1, 2),
                None,
                row("u2", 0, 1),
                None,
                row("u3", 0, 1),
            ],
        }
    }

    #[test]
    fn top_정렬은_앵커_첫_줄을_맨_위로() {
        let plan = plan_reveal(&frame(), "u2", AnchorAlignment::Top, 10).unwrap();
        assert_eq!(plan.anchor.desired_screen_row, 0);
        assert_eq!(plan.target_top, 2 + 4);
        // 해결된 맨 윗줄은 앵커 줄 그 자리다.
        assert_eq!(resolve_anchor(&frame(), &plan.anchor), Some(6));
    }

    #[test]
    fn center_정렬은_용량의_가운데() {
        let plan = plan_reveal(&frame(), "u1", AnchorAlignment::Center, 10).unwrap();
        assert_eq!(plan.anchor.desired_screen_row, 5);
        assert_eq!(plan.target_top, 0); // 절대 3 - 5는 음수라 0에 고정
        assert_eq!(resolve_anchor(&frame(), &plan.anchor), Some(0));
    }

    #[test]
    fn bottom_정렬은_마지막_줄과_끝_그래핌() {
        let plan = plan_reveal(&frame(), "u1", AnchorAlignment::Bottom, 10).unwrap();
        assert_eq!(plan.anchor.desired_screen_row, 9);
        // bottom은 같은 id의 마지막 줄(줄 2)을 고르고, 그래핌은 구간 끝을 향한다.
        assert_eq!(plan.anchor.grapheme_index, 1);
        // 절대 줄 2+2=4에서 화면 9를 빼면 음수 → 0으로 고정(끝 경계).
        assert_eq!(resolve_anchor(&frame(), &plan.anchor), Some(0));
    }

    #[test]
    fn bottom_정렬의_끝_경계는_0에_고정() {
        // 용량보다 위에 있는 앵커는 target_top이 0에 고정된다.
        let plan = plan_reveal(&frame(), "u1", AnchorAlignment::Top, 3).unwrap();
        assert_eq!(plan.target_top, 3); // 2+1-0
        let bottom = plan_reveal(&frame(), "u1", AnchorAlignment::Bottom, 40).unwrap();
        assert_eq!(bottom.target_top, 0); // 2+2-39 < 0
    }

    #[test]
    fn 없는_앵커는_계획을_내지_않는다() {
        assert!(plan_reveal(&frame(), "u9", AnchorAlignment::Top, 10).is_none());
    }

    #[test]
    fn 대체_앵커는_범위_안의_다른_앵커를_가까운_순으로() {
        let plan = plan_reveal(&frame(), "u2", AnchorAlignment::Top, 10).unwrap();
        // target_top=6, capacity 10 → 후보 줄 4..9(끝은 앵커 수 7): u2(4, 선택됨)·u3(6).
        assert_eq!(plan.fallbacks.len(), 1);
        assert_eq!(plan.fallbacks[0].id, "u3");
        assert_eq!(plan.fallbacks[0].desired_screen_row, 2); // (6+2)-6
    }

    #[test]
    fn 해법은_다시_감긴_프레임에서_같은_그래핌을_찾는다() {
        // 폭이 줄어 u1이 세 줄로 감겼다: 그래핌 1은 이제 줄 2에 있다.
        let reflowed = ViewportAnchorFrame {
            start_row: 2,
            anchors: vec![None, row("u1", 0, 1), row("u1", 1, 2), row("u1", 2, 3), None, row("u2", 0, 1)],
        };
        let anchor = ManualViewportAnchor { id: "u1".into(), grapheme_index: 1, cell_offset: 1, desired_screen_row: 0 };
        assert_eq!(resolve_anchor(&reflowed, &anchor), Some(2 + 2));
        // 다른 그래핌(구간 밖)은 첫 구간에 걸리지 않는다.
        let zero = ManualViewportAnchor { id: "u1".into(), grapheme_index: 0, cell_offset: 0, desired_screen_row: 0 };
        assert_eq!(resolve_anchor(&reflowed, &zero), Some(2 + 1));
    }

    #[test]
    fn 준비_해법은_대체_앵커를_먼저_시험한다() {
        let f = frame();
        let fallback = ManualViewportAnchor { id: "u3".into(), grapheme_index: 0, cell_offset: 0, desired_screen_row: 2 };
        let previous = ManualViewportAnchor { id: "gone".into(), grapheme_index: 0, cell_offset: 0, desired_screen_row: 0 };
        let (top, won) = resolve_prepared(&f, Some(&previous), std::slice::from_ref(&fallback), 4).unwrap();
        assert_eq!(won.id, "u3");
        assert_eq!(top, (2 + 6) - 2);
    }

    #[test]
    fn 준비_해법은_가장_가까운_앵커를_새로_잡는다() {
        let f = frame();
        let previous = ManualViewportAnchor { id: "gone".into(), grapheme_index: 0, cell_offset: 0, desired_screen_row: 1 };
        // manual_top 5 + desired 1 = 절대 6 → 프레임 줄 4(u2)가 가장 가깝다.
        let (top, won) = resolve_prepared(&f, Some(&previous), &[], 5).unwrap();
        assert_eq!(won.id, "u2");
        assert_eq!(won.desired_screen_row, 1);
        assert_eq!(top, (2 + 4) - 1);
    }

    #[test]
    fn 준비_해법은_앵커가_없으면_없다() {
        let f = ViewportAnchorFrame { start_row: 0, anchors: vec![None, None] };
        assert!(resolve_prepared(&f, None, &[], 0).is_none());
    }

    #[test]
    fn 페이지_핀은_올릴_때_맨_윗줄에_가까운_앵커를_잡는다() {
        // 위로 한 페이지: edge·direction<0 → 원하는 화면 줄 0.
        let (pin, fallbacks) = select_scroll_pin(&frame(), 0, 10, -1, ScrollPin::Edge, None).unwrap();
        // target_top=0 → 후보 프레임 줄 0..7 중 targetRow=0-2=-2에 가장 가까운 앵커는 줄 1(u1).
        assert_eq!(pin.id, "u1");
        assert_eq!(pin.desired_screen_row, 2 + 1); // 절대 3 - 0
        assert_eq!(pin.grapheme_index, 0); // 올릴 때는 구간 앞
        assert!(!fallbacks.is_empty());
    }

    #[test]
    fn 페이지_핀은_내릴_때_구간_끝을_잡는다() {
        // 넓은 구간(그래핌 0..5) 하나만 있는 프레임: 내릴 때는 끝(5-1=4)을 잡아야 한다.
        let f = ViewportAnchorFrame { start_row: 1, anchors: vec![row("u1", 0, 5)] };
        let (pin, _) = select_scroll_pin(&f, 0, 4, 1, ScrollPin::Edge, None).unwrap();
        assert_eq!(pin.id, "u1");
        assert_eq!(pin.grapheme_index, 4);
        assert_eq!(pin.cell_offset, 4);
        assert_eq!(pin.desired_screen_row, 1); // 절대 줄 1+0 - target 0
        // 올릴 때는 구간 앞(0)을 잡는다.
        let (up, _) = select_scroll_pin(&f, 0, 4, -1, ScrollPin::Edge, None).unwrap();
        assert_eq!(up.grapheme_index, 0);
    }

    #[test]
    fn 비의미_줄뿐인_쪽지는_핀이_없다() {
        let f = ViewportAnchorFrame { start_row: 0, anchors: vec![None, None, None] };
        assert!(select_scroll_pin(&f, 0, 3, -1, ScrollPin::Edge, None).is_none());
    }

    #[test]
    fn 안정_핀은_가운데를_쓰고_현재_행을_이으면_그것을_쓴다() {
        let (pin, _) = select_scroll_pin(&frame(), 0, 10, 1, ScrollPin::Stable, Some(0)).unwrap();
        // current 0 → targetRow=0+0-2=-2, 가장 가까운 앵커 줄 1.
        assert_eq!(pin.id, "u1");
    }
}
