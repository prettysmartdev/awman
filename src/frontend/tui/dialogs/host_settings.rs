//! UI-only cursor and scroll state for the two typed recovery tables.
use crate::data::{dialog::DialogResponse, host_settings_recovery::*};
use std::cell::Cell;

pub enum HostSettingsView {
    Sizes(SizesView),
    Exclusions(ExclusionsView),
}

pub struct HostSettingsState {
    pub view: HostSettingsView,
    pub selected: usize,
    pub scroll: Cell<usize>,
    pub max_scroll: Cell<usize>,
    pub viewport: Cell<(u16, u16)>,
    pub reveal_selected: Cell<bool>,
}

impl HostSettingsState {
    pub fn new(view: HostSettingsView, selected: usize) -> Self {
        let mut state = Self {
            view,
            selected,
            scroll: Cell::new(0),
            max_scroll: Cell::new(0),
            viewport: Cell::new((0, 0)),
            reveal_selected: Cell::new(true),
        };
        state.selected = selected.min(state.len().saturating_sub(1));
        state
    }
    pub fn key(&self) -> String {
        match &self.view {
            HostSettingsView::Sizes(v) => format!("sizes:{}", v.inventory.path),
            HostSettingsView::Exclusions(_) => "exclusions".into(),
        }
    }
    pub fn len(&self) -> usize {
        match &self.view {
            HostSettingsView::Sizes(v) => v.inventory.rows.len(),
            HostSettingsView::Exclusions(v) => v.entries.len(),
        }
    }
    pub fn move_selection(&mut self, direction: i32) {
        self.selected = self
            .selected
            .saturating_add_signed(direction as isize)
            .min(self.len().saturating_sub(1));
        self.reveal_selected.set(true);
    }
    /// Page keys scroll the whole report, including the largest-files section.
    pub fn page(&self, direction: i32) {
        self.scroll.set(
            self.scroll
                .get()
                .saturating_add_signed(direction as isize)
                .min(self.max_scroll.get()),
        );
        self.reveal_selected.set(false);
    }
    pub fn submit(&self) -> Option<DialogResponse> {
        match &self.view {
            HostSettingsView::Sizes(v)
                if v.actions
                    .iter()
                    .any(|(_, _, k)| *k == SizesActionKind::Open) =>
            {
                self.open()
            }
            _ => None,
        }
    }
    fn open(&self) -> Option<DialogResponse> {
        match &self.view {
            HostSettingsView::Sizes(v) if v.open_rows.contains(&self.selected) => Some(
                DialogResponse::HostSettingsSizes(SizesAction::Open(self.selected)),
            ),
            _ => None,
        }
    }
    pub fn answer(&self, key: char) -> Option<DialogResponse> {
        match &self.view {
            HostSettingsView::Sizes(v) => {
                let kind = v.actions.iter().find(|(k, _, _)| *k == key)?.2;
                Some(DialogResponse::HostSettingsSizes(match kind {
                    SizesActionKind::Open => return self.open(),
                    SizesActionKind::ToggleExclude if self.selected < self.len() => {
                        SizesAction::ToggleExclude(self.selected)
                    }
                    SizesActionKind::Up if v.can_go_up => SizesAction::Up,
                    SizesActionKind::Done => SizesAction::Done,
                    _ => return None,
                }))
            }
            HostSettingsView::Exclusions(v) => {
                let kind = v.actions.iter().find(|(k, _, _)| *k == key)?.2;
                Some(DialogResponse::HostSettingsExclusions(match kind {
                    ExclusionsActionKind::Add => ExclusionsAction::Add,
                    ExclusionsActionKind::Remove if self.selected < self.len() => {
                        ExclusionsAction::Remove(self.selected)
                    }
                    ExclusionsActionKind::Done => ExclusionsAction::Done,
                    _ => return None,
                }))
            }
        }
    }
}
