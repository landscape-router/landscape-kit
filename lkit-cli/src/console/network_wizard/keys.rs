use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::super::{ConsoleAction, ConsoleApp, Notice};
use super::{WanMode, WizardStep};

impl ConsoleApp {
    pub(crate) fn handle_network_wizard_key(&mut self, key: KeyEvent) -> Option<ConsoleAction> {
        let wizard = self.network_wizard.as_mut()?;
        if wizard.cancel_confirming {
            match key.code {
                KeyCode::Enter => {
                    self.network_wizard = None;
                    self.reinit.wizard = false;
                    self.reinit.step = super::super::reinit::ReinitStep::Overview;
                    self.notice = Notice::Ready;
                }
                KeyCode::Esc => wizard.cancel_confirming = false,
                _ => {}
            }
            return None;
        }
        if key.code == KeyCode::Esc {
            if wizard.step == WizardStep::Wan {
                wizard.cancel_confirming = true;
            } else {
                wizard.back();
            }
            return None;
        }
        if wizard.editing {
            match key.code {
                KeyCode::Up | KeyCode::Down => {
                    wizard.move_focus(key.code == KeyCode::Up);
                }
                KeyCode::Backspace => {
                    wizard.error = None;
                    wizard.value_mut().map(String::pop);
                }
                KeyCode::Char(character) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    wizard.error = None;
                    if let Some(value) = wizard.value_mut()
                        && value.chars().count() < 128
                    {
                        value.push(character);
                    }
                }
                KeyCode::Enter => {
                    wizard.editing = false;
                    wizard.error = None;
                    if let Err(error) = wizard.advance_after_edit() {
                        wizard.error = Some(error.clone());
                        self.notice = Notice::Error(error);
                        wizard.editing = true;
                    }
                }
                _ => {}
            }
            return None;
        }
        match wizard.step {
            WizardStep::Wan => match key.code {
                KeyCode::Up => wizard.set_wan(wizard.wan.saturating_sub(1)),
                KeyCode::Down => {
                    // 与下方 LAN 光标同构:空列表时不动,避免 len()-1 下溢。
                    if !wizard.interfaces.is_empty() {
                        wizard.set_wan((wizard.wan + 1).min(wizard.interfaces.len() - 1));
                    }
                }
                KeyCode::Enter => {
                    wizard.apply_wan_selection();
                    wizard.step = WizardStep::WanConfig;
                    wizard.focus = 0;
                }
                _ => {}
            },
            WizardStep::WanConfig => match key.code {
                KeyCode::Up | KeyCode::Down => wizard.move_focus(key.code == KeyCode::Up),
                KeyCode::Left | KeyCode::Right if wizard.focus == 0 => {
                    wizard.error = None;
                    wizard.wan_mode = wizard.wan_mode.toggle();
                }
                KeyCode::Enter if wizard.focus == 0 => wizard.move_focus(false),
                KeyCode::Enter if wizard.focus == wizard.focus_max() => {
                    wizard.error = None;
                    if wizard.wan_mode == WanMode::Static
                        && let Err(error) = wizard.validate_wan_static()
                    {
                        wizard.error = Some(error.clone());
                        self.notice = Notice::Error(error);
                        return None;
                    }
                    wizard.step = WizardStep::Lan;
                    wizard.focus = 0;
                }
                _ => {}
            },
            WizardStep::Lan => match key.code {
                KeyCode::Up => {
                    wizard.error = None;
                    wizard.lan_cursor = wizard.lan_cursor.saturating_sub(1);
                }
                KeyCode::Down => {
                    wizard.error = None;
                    if !wizard.lan_candidates.is_empty() {
                        wizard.lan_cursor =
                            (wizard.lan_cursor + 1).min(wizard.lan_candidates.len() - 1);
                    }
                }
                KeyCode::Char(' ') => {
                    wizard.error = None;
                    if let Some(selected) = wizard.lan_selected.get_mut(wizard.lan_cursor) {
                        *selected = !*selected;
                    }
                }
                KeyCode::Enter => {
                    wizard.error = None;
                    if wizard.lan_selected.iter().any(|selected| *selected) {
                        wizard.enter_lan_dhcp();
                    } else {
                        wizard.step = WizardStep::Confirm;
                        wizard.editing = false;
                    }
                }
                _ => {}
            },
            WizardStep::LanDhcp => match key.code {
                KeyCode::Up | KeyCode::Down => wizard.move_focus(key.code == KeyCode::Up),
                KeyCode::Enter if wizard.focus == wizard.focus_max() => {
                    wizard.error = None;
                    if let Err(error) = wizard.validate_lan_dhcp() {
                        wizard.error = Some(error.clone());
                        self.notice = Notice::Error(error);
                        return None;
                    }
                    wizard.step = WizardStep::Confirm;
                    wizard.focus = 0;
                }
                _ => {}
            },
            WizardStep::Confirm => {
                if key.code == KeyCode::Enter {
                    wizard.error = None;
                    let plan = match wizard.plan() {
                        Ok(plan) => plan,
                        Err(error) => {
                            wizard.error = Some(error.clone());
                            self.notice = Notice::Error(error);
                            return None;
                        }
                    };
                    if self.reinit.wizard {
                        self.network_wizard = None;
                        self.reinit.wizard = false;
                        self.reinit.plan = Some(plan);
                        self.reinit.step = super::super::reinit::ReinitStep::Credentials;
                        self.reinit.selected = super::super::reinit::ReinitField::AdminUser;
                        self.reinit.editing = false;
                        self.notice =
                            Notice::Info(crate::tr!(crate::keys::CONSOLE_REINIT_ENTER_CREDENTIALS));
                        return None;
                    }
                    match self.install.command_with_network_plan(Some(plan)) {
                        Ok(action) => {
                            self.network_wizard = None;
                            return Some(action);
                        }
                        Err(error) => {
                            if let Some(wizard) = self.network_wizard.as_mut() {
                                wizard.error = Some(error.clone());
                            }
                            self.notice = Notice::Error(error);
                        }
                    }
                }
            }
        }
        None
    }
}
