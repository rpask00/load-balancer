use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Position, Rect};
use crate::load_balancer::strategy::LoadBalancingPolicy;
use super::{ComponentAction, HandleEvent};

const OPTIONS_COUNT: usize = 4;
const AUTO_INDEX: usize = 3;

pub struct ModeSelectMenu {
    pub selection_index: usize,
    pub menu_area: Option<Rect>,
    /// Description of the mode active when the menu was opened.
    pub current_label: String,
}

impl ModeSelectMenu {
    pub fn new(current_mode: &LoadBalancingPolicy, auto: bool) -> Self {
        let selection_index = if auto {
            AUTO_INDEX
        } else {
            match current_mode {
                LoadBalancingPolicy::RoundRobin => 0,
                LoadBalancingPolicy::LeastConnections => 1,
                LoadBalancingPolicy::LeastLoad => 2,
            }
        };
        let current_label = if auto {
            format!("Auto ({current_mode})")
        } else {
            current_mode.to_string()
        };
        Self {
            selection_index,
            menu_area: None,
            current_label,
        }
    }

    /// Returns the chosen policy, or `None` when "Auto" is selected.
    pub fn selected(&self) -> Option<LoadBalancingPolicy> {
        match self.selection_index {
            0 => Some(LoadBalancingPolicy::RoundRobin),
            1 => Some(LoadBalancingPolicy::LeastConnections),
            2 => Some(LoadBalancingPolicy::LeastLoad),
            _ => None,
        }
    }
}

impl HandleEvent for ModeSelectMenu {
    fn handle_key(&mut self, key: KeyEvent) -> ComponentAction {
        match key.code {
            KeyCode::Esc => ComponentAction::Cancel,
            KeyCode::Enter => ComponentAction::Confirm,
            KeyCode::Down | KeyCode::Char('j') => {
                self.selection_index = (self.selection_index + 1) % OPTIONS_COUNT;
                ComponentAction::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.selection_index = if self.selection_index == 0 { OPTIONS_COUNT - 1 } else { self.selection_index - 1 };
                ComponentAction::Continue
            }
            _ => ComponentAction::Continue,
        }
    }

    fn handle_mouse(&mut self, pos: Position) -> ComponentAction {
        if let Some(area) = self.menu_area {
            if area.contains(pos) {
                let relative_y = pos.y.saturating_sub(area.y + 4);
                if relative_y == 2 {
                    self.selection_index = 0;
                    return ComponentAction::Confirm;
                } else if relative_y == 5 {
                    self.selection_index = 1;
                    return ComponentAction::Confirm;
                } else if relative_y == 8 {
                    self.selection_index = 2;
                    return ComponentAction::Confirm;
                } else if relative_y == 11 {
                    self.selection_index = AUTO_INDEX;
                    return ComponentAction::Confirm;
                }
            } else {
                return ComponentAction::Cancel;
            }
        }
        ComponentAction::Continue
    }
}
