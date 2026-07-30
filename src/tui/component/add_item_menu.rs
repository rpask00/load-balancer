use super::{ComponentAction, HandleEvent};
use crate::load_balancer::load_balancer::LoadBalancer;
use crate::load_balancer::state::{Command, WorkerKind};
use crate::tui::models::InputField;
use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Position, Rect};
use std::net::SocketAddr;

pub struct AddItemMenu {
    pub name: String,
    pub port_str: String,
    pub focused: InputField,
    pub port_error: bool,
    /// Why the last submit failed, shown next to the port field.
    pub error: Option<String>,
    pub popup_area: Option<Rect>,
    pub name_input_area: Option<Rect>,
    pub port_input_area: Option<Rect>,
}

impl Default for AddItemMenu {
    fn default() -> Self {
        Self {
            name: String::new(),
            port_str: String::new(),
            focused: InputField::Name,
            port_error: false,
            error: None,
            popup_area: None,
            name_input_area: None,
            port_input_area: None,
        }
    }
}

impl AddItemMenu {
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds the command from the form, or records why it can't.
    /// "3005" -> worker process run by this node, "10.0.0.5:8080" -> external
    /// endpoint.
    pub fn command(&mut self, load_balancer: &LoadBalancer) -> Option<Command> {
        let target = match (self.port_str.parse::<u16>(), self.port_str.parse::<SocketAddr>()) {
            (Ok(port), _) => Ok(port),
            (_, Ok(addr)) => Err(addr),
            _ => {
                self.fail("expected a port or ip:port");
                return None;
            }
        };

        if self.name.is_empty() {
            // Keep the popup open until a name is entered.
            self.fail("name is required");
            return None;
        }

        let command = match target {
            Ok(port) => load_balancer.add_managed_worker(self.name.clone(), 1, Some(port)),
            Err(addr) => Command::AddWorker {
                name: self.name.clone(),
                num_threads: 1,
                kind: WorkerKind::External,
                host: addr.ip(),
                port: Some(addr.port()),
            },
        };

        Some(command)
    }

    pub fn fail(&mut self, message: impl Into<String>) {
        self.port_error = true;
        self.error = Some(message.into());
    }
}

impl HandleEvent for AddItemMenu {
    fn handle_key(&mut self, key: KeyEvent) -> ComponentAction {
        match key.code {
            KeyCode::Esc => ComponentAction::Cancel,
            KeyCode::Enter => ComponentAction::Submit,
            KeyCode::Tab => {
                self.focused = match self.focused {
                    InputField::Name => InputField::Port,
                    InputField::Port => InputField::Name,
                };
                ComponentAction::Continue
            }
            KeyCode::Backspace => {
                match self.focused {
                    InputField::Name => {
                        let _ = self.name.pop();
                    }
                    InputField::Port => {
                        let _ = self.port_str.pop();
                        self.port_error = false;
                    }
                }
                ComponentAction::Continue
            }
            KeyCode::Char(c) => {
                match self.focused {
                    InputField::Name => self.name.push(c),
                    InputField::Port if c.is_ascii_digit() || c == '.' || c == ':' => {
                        self.port_str.push(c);
                        self.port_error = false;
                    }
                    _ => {}
                }
                ComponentAction::Continue
            }
            _ => ComponentAction::Continue,
        }
    }

    fn handle_mouse(&mut self, pos: Position) -> ComponentAction {
        if let (Some(popup_area), Some(name_area), Some(port_area)) =
            (self.popup_area, self.name_input_area, self.port_input_area)
        {
            if popup_area.contains(pos) {
                if name_area.contains(pos) {
                    self.focused = InputField::Name;
                } else if port_area.contains(pos) {
                    self.focused = InputField::Port;
                    self.port_error = false;
                }
                ComponentAction::Continue
            } else {
                ComponentAction::Cancel
            }
        } else {
            ComponentAction::Continue
        }
    }
}
