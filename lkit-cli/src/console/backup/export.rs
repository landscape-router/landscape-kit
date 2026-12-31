use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::oneshot;

use super::{BackupOps, BackupPanel, Notice};
use crate::keys;

pub(crate) enum ExportOutcome {
    Saved,
    Cancelled,
}

pub(super) type ExportResult = Result<ExportOutcome, String>;

struct Transfer {
    cancel: Option<oneshot::Sender<()>>,
    result: Receiver<ExportResult>,
}

impl Transfer {
    fn cancel(&mut self) {
        if let Some(sender) = self.cancel.take() {
            let _ = sender.send(());
        }
    }
}

pub(crate) struct ExportDialog {
    pub(super) id: String,
    pub(super) path: String,
    pub(super) error: Option<String>,
    transfer: Option<Transfer>,
}

impl Drop for ExportDialog {
    fn drop(&mut self) {
        // The TUI can exit while a worker owns the partial file. Let the
        // download future drop it before process exit, even on terminal errors.
        if let Some(run) = &mut self.transfer {
            run.cancel();
            let _ = run.result.recv_timeout(Duration::from_secs(2));
        }
    }
}

impl ExportDialog {
    pub(crate) fn running(&self) -> bool {
        self.transfer.is_some()
    }

    pub(crate) fn paste(&mut self, value: &str) {
        if self.running() {
            return;
        }
        let value = value.trim_end_matches(['\r', '\n']);
        if value.chars().any(char::is_control) {
            self.error = Some(crate::tr!(keys::CONSOLE_BACKUP_EXPORT_INVALID_PATH));
            return;
        }
        self.path.push_str(value);
        self.error = None;
    }

    // Return true only when closing the dialog.
    pub(super) fn key(&mut self, key: KeyEvent, ops: &dyn BackupOps) -> bool {
        if let Some(run) = &mut self.transfer {
            if key.code == KeyCode::Esc {
                run.cancel();
            }
            return false;
        }
        match key.code {
            KeyCode::Esc => return true,
            KeyCode::Enter if self.path.trim().is_empty() => {
                self.error = Some(crate::tr!(keys::CONSOLE_BACKUP_EXPORT_INVALID_PATH));
            }
            KeyCode::Enter => {
                let (cancel, stop) = oneshot::channel();
                self.error = None;
                self.transfer = Some(Transfer {
                    cancel: Some(cancel),
                    result: ops.export(self.id.clone(), self.path.clone().into(), stop),
                });
            }
            KeyCode::Backspace => {
                self.path.pop();
                self.error = None;
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.path.clear();
                self.error = None;
            }
            KeyCode::Char(c)
                if !c.is_control() && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.path.push(c);
                self.error = None;
            }
            _ => {}
        }
        false
    }
}

impl BackupPanel {
    pub(super) fn open_export(&mut self, notice: &mut Notice) {
        let Some(metadata) = self
            .details_entry()
            .or_else(|| self.selected_entry())
            .and_then(|entry| entry.metadata.as_ref())
        else {
            *notice = Notice::Info(crate::tr!(keys::CONSOLE_BACKUP_SELECT_TO_EXPORT));
            return;
        };
        self.export = Some(ExportDialog {
            id: metadata.backup_id.clone(),
            path: String::new(),
            error: None,
            transfer: None,
        });
    }

    pub(super) fn poll_export(&mut self, notice: &mut Notice) {
        let Some(dialog) = &mut self.export else {
            return;
        };
        let Some(run) = &dialog.transfer else { return };
        let result = match run.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(crate::tr!(keys::CONSOLE_BACKUP_EXPORT_STOPPED)),
        };
        dialog.transfer = None;
        *notice = match result {
            Ok(ExportOutcome::Saved) => Notice::Success(crate::tr!(
                keys::BACKUP_EXPORTED,
                backup_id = dialog.id,
                path = dialog.path
            )),
            Ok(ExportOutcome::Cancelled) => {
                Notice::Info(crate::tr!(keys::CONSOLE_BACKUP_EXPORT_CANCELLED))
            }
            Err(message) => {
                dialog.error = Some(message);
                return;
            }
        };
        self.export = None;
    }
}
