use crate::load_balancer::load_balancer::LoadBalancer;
use crate::load_balancer::state::{Command, CommandResponse};
use crate::raft::proposer::Proposer;
use crate::raft::status::ClusterStatus;
use crate::tui::component::{
    add_item_menu::AddItemMenu, main_menu::MainMenu, mode_select_menu::ModeSelectMenu,
    ComponentAction, HandleEvent,
};
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    layout::{Position, Rect},
    widgets::TableState,
};
use std::sync::{Arc, RwLock};
use tokio::runtime::Handle;

pub struct App {
    // app state vars
    pub table_state: TableState,
    pub load_balancer: Arc<RwLock<LoadBalancer>>,
    /// Every change goes through Raft; `runtime` runs the proposal from this
    /// (non-async) UI thread.
    proposer: Proposer,
    runtime: Handle,
    pub should_quit: bool,
    /// Shown in the header, e.g. "node 1 @ 127.0.0.1:1337".
    pub node_label: String,
    // sub-components
    pub main_menu: MainMenu,
    pub add_item_menu: Option<AddItemMenu>,
    pub options_menu: Option<Rect>,
    pub mode_selector_menu: Option<ModeSelectMenu>,
}

impl App {
    pub fn new(
        load_balancer: Arc<RwLock<LoadBalancer>>,
        proposer: Proposer,
        runtime: Handle,
        node_label: String,
    ) -> Self {
        Self {
            proposer,
            runtime,
            node_label,
            table_state: TableState::default().with_selected(Some(0)),
            should_quit: false,
            load_balancer,
            main_menu: MainMenu::new(),
            add_item_menu: None,
            options_menu: None,
            mode_selector_menu: None,
        }
    }

    pub fn start_adding(&mut self) {
        self.add_item_menu = Some(AddItemMenu::new());
    }

    pub fn cancel_adding(&mut self) {
        self.add_item_menu = None;
    }

    /// Proposes a change and waits until the cluster applied it. Blocks the
    /// UI for that time (normally milliseconds; during an election up to the
    /// proposal timeout). The load balancer lock must not be held here.
    /// The cluster as this node sees it right now.
    pub fn cluster_status(&self) -> ClusterStatus {
        ClusterStatus::of(self.proposer.raft())
    }

    fn propose(&self, command: Command) -> color_eyre::Result<CommandResponse> {
        self.runtime.block_on(self.proposer.propose(command))
    }

    pub fn submit_adding(&mut self) {
        let Some(menu) = &mut self.add_item_menu else {
            return;
        };

        let command = {
            let load_balancer = self
                .load_balancer
                .read()
                .expect("Failed to lock load balancer for reading");
            menu.command(&load_balancer)
        };
        let Some(command) = command else {
            return;
        };

        match self.runtime.block_on(self.proposer.propose(command)) {
            Ok(CommandResponse::WorkerAdded { id, .. }) => {
                let row = self
                    .load_balancer
                    .read()
                    .ok()
                    .and_then(|lb| lb.workers.iter().position(|w| w.id == id));
                self.table_state.select(row);
                self.cancel_adding();
            }
            Ok(_) => self.cancel_adding(),
            Err(e) => menu.fail(e.to_string()),
        }
    }

    pub fn delete_at(&mut self, index: usize) {
        let id = self
            .load_balancer
            .read()
            .ok()
            .and_then(|lb| lb.workers.get(index).map(|w| w.id));

        if let Some(id) = id {
            if let Err(e) = self.propose(Command::CloseWorker(id)) {
                log::error!("Failed to close worker {id}: {e}");
            }
        }
    }

    pub fn delete_selected(&mut self) {
        if let Some(i) = self.table_state.selected() {
            self.delete_at(i);
        }
    }

    pub fn toggle_options_menu(&mut self) {
        if self.options_menu.is_some() {
            self.options_menu = None;
        } else {
            self.options_menu = Some(Rect::default());
        }
    }

    pub fn open_mode_select(&mut self) {
        let menu = match self.load_balancer.read() {
            Ok(lb) => ModeSelectMenu::new(&lb.state().policy, lb.state().auto_strategy),
            Err(_) => return,
        };
        self.mode_selector_menu = Some(menu);
    }

    pub fn confirm_mode_selection(&mut self) {
        if let Some(menu) = self.mode_selector_menu.take() {
            let command = match menu.selected() {
                Some(policy) => Command::SetStrategy(policy),
                None => Command::EnableAutoStrategy,
            };
            if let Err(e) = self.propose(command) {
                log::error!("Failed to change strategy: {e}");
            }
        }
    }

    pub fn cancel_mode_selection(&mut self) {
        self.mode_selector_menu = None;
    }

    pub fn handle_event(&mut self, event: Event) -> bool {
        match event {
            Event::Key(key) if key.kind == KeyEventKind::Press => self.handle_key_event(key),
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
                self.handle_mouse_event(mouse)
            }
            _ => false,
        }
    }

    fn handle_key_event(&mut self, key: KeyEvent) -> bool {
        if self.mode_selector_menu.is_some() {
            self.handle_key_mode_selector(key);
            return true;
        }
        if self.options_menu.is_some() {
            self.handle_key_options_menu(key);
            return true;
        }
        if self.add_item_menu.is_some() {
            self.handle_key_add_menu(key);
            return true;
        }

        let action = self.main_menu.handle_key(key);
        self.apply_action(action);
        true
    }

    fn handle_mouse_event(&mut self, mouse: MouseEvent) -> bool {
        let pos = Position::new(mouse.column, mouse.row);

        if self.mode_selector_menu.is_some() {
            self.handle_mouse_mode_selector(pos);
            return true;
        }
        if self.add_item_menu.is_some() {
            self.handle_mouse_add_menu(pos);
            return true;
        }
        if self.options_menu.is_some() {
            self.handle_mouse_options_menu(pos);
            return true;
        }

        let action = self.main_menu.handle_mouse(pos);
        self.apply_action(action);
        true
    }

    fn apply_action(&mut self, action: ComponentAction) {
        match action {
            ComponentAction::Quit => self.should_quit = true,
            ComponentAction::DeleteSelected => self.delete_selected(),
            ComponentAction::StartAdding => self.start_adding(),
            ComponentAction::ToggleOptions => self.toggle_options_menu(),
            ComponentAction::TableSelectNext => self.table_state.select_next(),
            ComponentAction::TableSelectPrevious => self.table_state.select_previous(),
            ComponentAction::SelectTableRow(row_idx) => self.table_state.select(Some(row_idx)),
            _ => {}
        }
    }

    fn handle_key_mode_selector(&mut self, key: KeyEvent) {
        if let Some(menu) = &mut self.mode_selector_menu {
            let action = menu.handle_key(key);
            match action {
                ComponentAction::Cancel => self.cancel_mode_selection(),
                ComponentAction::Confirm => self.confirm_mode_selection(),
                _ => {}
            }
        }
    }

    fn handle_key_add_menu(&mut self, key: KeyEvent) {
        if let Some(menu) = &mut self.add_item_menu {
            let action = menu.handle_key(key);
            match action {
                ComponentAction::Cancel => self.cancel_adding(),
                ComponentAction::Submit => self.submit_adding(),
                _ => {}
            }
        }
    }

    fn handle_mouse_mode_selector(&mut self, pos: Position) {
        if let Some(menu) = &mut self.mode_selector_menu {
            let action = menu.handle_mouse(pos);
            match action {
                ComponentAction::Cancel => self.cancel_mode_selection(),
                ComponentAction::Confirm => self.confirm_mode_selection(),
                _ => {}
            }
        }
    }

    fn handle_mouse_add_menu(&mut self, pos: Position) {
        if let Some(menu) = &mut self.add_item_menu {
            let action = menu.handle_mouse(pos);
            match action {
                ComponentAction::Cancel => self.cancel_adding(),
                ComponentAction::Submit => self.submit_adding(),
                _ => {}
            }
        }
    }

    fn handle_key_options_menu(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.options_menu = None;
        }
    }

    fn handle_mouse_options_menu(&mut self, pos: Position) {
        if let Some(area) = self.options_menu {
            if area.contains(pos) {
                let rel_y = pos.y.saturating_sub(area.y + 1);
                if rel_y == 0 {
                    self.options_menu = None;
                    self.open_mode_select();
                } else if rel_y == 1 {
                    self.should_quit = true;
                }
            } else {
                self.options_menu = None;
            }
        }
    }
}
