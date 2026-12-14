//! Encapsulated self-update state machine and dialogs.
//!
//! Keeps all background polling, error reporting, and restart-prompt state behind
//! one boundary with no dependency on `Dungeon` or `Campaign`.

use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

use crate::ui::status_bar::UpdateState;
use crate::updater::{self, ApplyStatus, UpdateInfo, UpdateStatus};

const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(3600);

pub struct UpdateController {
    pending_check: Option<mpsc::Receiver<UpdateStatus>>,
    available: Option<UpdateInfo>,
    pending_apply: Option<mpsc::Receiver<ApplyStatus>>,
    ready_to_restart: bool,
    error: Option<String>,
    show_dialog: bool,
    last_check: Instant,
}

impl UpdateController {
    pub fn new() -> Self {
        Self {
            pending_check: updater::check_for_update(),
            available: None,
            pending_apply: None,
            ready_to_restart: false,
            error: None,
            show_dialog: false,
            last_check: Instant::now(),
        }
    }

    pub fn ready_to_restart(&self) -> bool {
        self.ready_to_restart
    }

    pub fn open_dialog(&mut self) {
        self.show_dialog = true;
    }

    pub fn set_restart_error(&mut self, err: String) {
        self.error = Some(err);
        self.ready_to_restart = false;
    }

    /// Poll background update check/apply jobs. Returns `true` if the update finished
    /// with no unsaved work and the caller should flush & restart immediately.
    pub fn poll(&mut self, has_unsaved: bool) -> bool {
        if let Some(rx) = &self.pending_check {
            match rx.try_recv() {
                Ok(status) => {
                    self.last_check = Instant::now();
                    match status {
                        UpdateStatus::Available(info) => self.available = Some(info),
                        UpdateStatus::Error(e) => eprintln!("Update check error: {}", e),
                        UpdateStatus::NoUpdate => {}
                    }
                    self.pending_check = None;
                }
                Err(TryRecvError::Disconnected) => {
                    self.last_check = Instant::now();
                    self.pending_check = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        } else if self.available.is_none()
            && !self.ready_to_restart
            && self.last_check.elapsed() >= UPDATE_POLL_INTERVAL
        {
            self.pending_check = updater::check_for_update();
        }

        if let Some(rx) = &self.pending_apply {
            match rx.try_recv() {
                Ok(status) => {
                    self.pending_apply = None;
                    match status {
                        ApplyStatus::Success => {
                            if has_unsaved {
                                self.ready_to_restart = true;
                            } else {
                                return true;
                            }
                        }
                        ApplyStatus::Error(e) => self.error = Some(e),
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.error = Some("Update installer terminated unexpectedly".into());
                    self.pending_apply = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        false
    }

    pub fn status_bar_state(&self) -> UpdateState<'_> {
        if self.ready_to_restart {
            UpdateState::Applied
        } else if self.pending_apply.is_some() {
            UpdateState::Applying
        } else if let Some(ref e) = self.error {
            UpdateState::Error(e)
        } else if let Some(ref info) = self.available {
            UpdateState::Available(&info.version)
        } else {
            UpdateState::None
        }
    }

    /// Draw the update confirmation and restart prompt dialogs.
    /// Returns `true` if the user clicked "Save and Restart".
    pub fn draw_dialogs(&mut self, ctx: &egui::Context, can_save: bool) -> bool {
        if self.show_dialog {
            if let Some(info) = &self.available {
                let mut open = true;
                let version = info.version.clone();
                let notes = info.release_notes.clone();
                let download_url = info.download_url.clone();
                let sig_url = info.sig_url.clone();
                egui::Window::new(format!("Update to v{}", version))
                    .id(egui::Id::new("update_dialog"))
                    .open(&mut open)
                    .collapsible(false)
                    .default_size([400.0, 300.0])
                    .show(ctx, |ui| {
                        ui.label(format!("A new version is available: v{}", version));
                        ui.label(format!("Current version: v{}", env!("CARGO_PKG_VERSION")));
                        if !notes.is_empty() {
                            ui.add_space(8.0);
                            ui.label("Release notes:");
                            egui::ScrollArea::vertical().max_height(200.0).show(ui, |ui| {
                                ui.label(&notes);
                            });
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            if ui.button("Update Now").clicked() {
                                self.pending_apply = Some(updater::download_and_apply(
                                    download_url.clone(),
                                    sig_url.clone(),
                                ));
                                self.show_dialog = false;
                            }
                            if ui.button("Later").clicked() {
                                self.show_dialog = false;
                            }
                        });
                    });
                if !open {
                    self.show_dialog = false;
                }
            } else {
                self.show_dialog = false;
            }
        }

        let mut save_and_restart = false;
        if self.ready_to_restart {
            egui::Window::new("Update Ready")
                .id(egui::Id::new("update_restart_dialog"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("An update has been installed. You have unsaved changes.");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(can_save, egui::Button::new("Save and Restart"))
                            .clicked()
                        {
                            save_and_restart = true;
                        }
                        if ui.button("Restart Later").clicked() {
                            self.ready_to_restart = false;
                        }
                    });
                });
        }
        save_and_restart
    }
}
