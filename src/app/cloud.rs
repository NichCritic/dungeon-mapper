//! Encapsulated Google Drive cloud sync state machine and UI.
//!
//! Keeping all cloud fields private inside [`CloudSyncController`] guarantees that
//! campaign replacement (Open / New) resets `drive_file_id` and `synced_version`
//! atomically, preventing accidental overwrites of another campaign on Drive.

use std::sync::mpsc::{self, TryRecvError};

use crate::io::cloud_sync::{self, CloudSyncState, DriveFile, LoginResult, SyncResult};
use crate::model::Campaign;
use crate::ui::status_bar::CloudState;

enum CloudSyncOp {
    Login(LoginResult),
    SyncDone(SyncResult, CloudSyncState),
    FileList(Result<Vec<DriveFile>, String>, CloudSyncState),
    Opened(Result<String, String>, CloudSyncState),
}

enum CloudStatus {
    Ok,
    Error(String),
}

pub struct CloudSyncController {
    state: CloudSyncState,
    enabled: bool,
    pending: Option<mpsc::Receiver<CloudSyncOp>>,
    status: Option<CloudStatus>,
    drive_file_list: Option<Vec<DriveFile>>,
}

impl CloudSyncController {
    pub fn load() -> Self {
        Self {
            state: cloud_sync::load_state(),
            enabled: false,
            pending: None,
            status: None,
            drive_file_list: None,
        }
    }

    /// Clear per-campaign Drive file binding when opening or creating a different campaign,
    /// so saving it cannot overwrite the previous campaign's Drive file.
    pub fn reset_campaign_binding(&mut self) {
        self.state.drive_file_id = None;
        self.state.synced_version = 0;
        self.enabled = false;
        self.status = None;
    }

    pub fn set_ok_status(&mut self, _msg: impl Into<String>) {
        self.status = Some(CloudStatus::Ok);
    }

    pub fn set_err_status(&mut self, msg: impl Into<String>) {
        self.status = Some(CloudStatus::Error(msg.into()));
    }

    /// Auto-push to Drive on a background thread if sync is enabled, logged in, and idle.
    /// Serialization happens on the worker thread so large campaigns don't stall the UI.
    pub fn trigger_push_if_enabled(&mut self, campaign: &Campaign) {
        if !self.enabled || !self.state.is_logged_in() || self.pending.is_some() {
            return;
        }
        let mut state = self.state.clone();
        let campaign = campaign.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = match crate::io::save_load::serialize_campaign_json(&campaign) {
                Ok(json) => cloud_sync::sync_push(&mut state, &json, &campaign.name, campaign.version),
                Err(e) => SyncResult::Error(format!("Sync serialize error: {}", e)),
            };
            let _ = tx.send(CloudSyncOp::SyncDone(result, state));
        });
        self.pending = Some(rx);
    }

    /// Poll any in-flight cloud operation. Returns `Some((json, success_msg))` when a
    /// campaign was downloaded or opened from Drive and should replace the active campaign.
    pub fn poll(&mut self) -> Option<(String, &'static str)> {
        let rx = self.pending.as_ref()?;
        match rx.try_recv() {
            Ok(op) => {
                self.pending = None;
                match op {
                    CloudSyncOp::Login(LoginResult::Success(tokens)) => {
                        self.state.tokens = Some(tokens);
                        cloud_sync::save_state(&self.state);
                        self.set_ok_status("Logged in to Google Drive");
                        None
                    }
                    CloudSyncOp::Login(LoginResult::Error(e)) => {
                        self.set_err_status(format!("Login failed: {}", e));
                        None
                    }
                    CloudSyncOp::SyncDone(result, new_state) => {
                        self.state = new_state;
                        match result {
                            SyncResult::Uploaded => {
                                self.set_ok_status("Synced to Drive");
                                None
                            }
                            SyncResult::Downloaded(json) => {
                                Some((json, "Downloaded newer version from Drive"))
                            }
                            SyncResult::Conflict { local_version, remote_version } => {
                                self.set_err_status(format!(
                                    "Conflict! Local v{} vs remote v{}. Pull to get remote version, or force push to overwrite.",
                                    local_version, remote_version
                                ));
                                None
                            }
                            SyncResult::NotLoggedIn => {
                                self.enabled = false;
                                self.set_err_status("Not logged in");
                                None
                            }
                            SyncResult::Error(e) => {
                                self.set_err_status(format!("Sync error: {}", e));
                                None
                            }
                        }
                    }
                    CloudSyncOp::FileList(Ok(files), new_state) => {
                        self.state = new_state;
                        self.drive_file_list = Some(files);
                        None
                    }
                    CloudSyncOp::FileList(Err(e), new_state) => {
                        self.state = new_state;
                        self.set_err_status(format!("Failed to list Drive files: {}", e));
                        None
                    }
                    CloudSyncOp::Opened(Ok(json), new_state) => {
                        self.state = new_state;
                        self.enabled = true;
                        Some((json, "Opened from Drive"))
                    }
                    CloudSyncOp::Opened(Err(e), new_state) => {
                        self.state = new_state;
                        self.set_err_status(format!("Failed to open from Drive: {}", e));
                        None
                    }
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.set_err_status("Cloud sync operation terminated unexpectedly");
                None
            }
            Err(TryRecvError::Empty) => None,
        }
    }

    pub fn status_bar_state(&self) -> CloudState<'_> {
        if !self.enabled || !self.state.is_logged_in() {
            CloudState::Disabled
        } else if self.pending.is_some() {
            CloudState::Syncing
        } else {
            match &self.status {
                Some(CloudStatus::Error(msg)) => CloudState::Error(msg.as_str()),
                Some(CloudStatus::Ok) | None => CloudState::Synced,
            }
        }
    }

    /// Cloud sync entries in the File menu.
    pub fn draw_file_menu(&mut self, ui: &mut egui::Ui, campaign_version: u64) {
        if !cloud_sync::is_available() {
            return;
        }
        ui.separator();
        if self.state.is_logged_in() {
            ui.checkbox(&mut self.enabled, "Cloud Sync");
            if self.pending.is_none() {
                if ui.button("Open from Drive...").clicked() {
                    let mut state = self.state.clone();
                    let (tx, rx) = mpsc::channel();
                    std::thread::spawn(move || {
                        let result = cloud_sync::list_drive_files(&mut state);
                        let _ = tx.send(CloudSyncOp::FileList(result, state));
                    });
                    self.pending = Some(rx);
                    ui.close_menu();
                }
                if self.enabled && self.state.drive_file_id.is_some() {
                    if ui.button("Pull from Drive").clicked() {
                        let mut state = self.state.clone();
                        let (tx, rx) = mpsc::channel();
                        std::thread::spawn(move || {
                            let result = cloud_sync::sync_pull(&mut state, campaign_version);
                            let _ = tx.send(CloudSyncOp::SyncDone(result, state));
                        });
                        self.pending = Some(rx);
                        ui.close_menu();
                    }
                }
                if ui.button("Logout").clicked() {
                    self.state.logout();
                    self.enabled = false;
                    self.set_ok_status("Logged out");
                    ui.close_menu();
                }
            }
        } else if self.pending.is_none() {
            if ui.button("Login to Google Drive").clicked() {
                let inner = cloud_sync::login_async();
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    if let Ok(result) = inner.recv() {
                        let _ = tx.send(CloudSyncOp::Login(result));
                    }
                });
                self.pending = Some(rx);
                ui.close_menu();
            }
        } else {
            ui.label("Working...");
        }
    }

    /// Modal Drive file picker window, when open.
    pub fn draw_drive_picker(&mut self, ctx: &egui::Context) {
        if self.drive_file_list.is_none() {
            return;
        }
        let mut close_dialog = false;
        let mut open_file_id = None;
        egui::Window::new("Open from Drive")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let files = self.drive_file_list.as_ref().unwrap();
                if files.is_empty() {
                    ui.label("No campaigns found in Drive.");
                } else {
                    for file in files {
                        if ui.button(&file.name).clicked() {
                            open_file_id = Some(file.id.clone());
                        }
                    }
                }
                ui.separator();
                if ui.button("Cancel").clicked() {
                    close_dialog = true;
                }
            });
        if let Some(file_id) = open_file_id {
            self.drive_file_list = None;
            let mut state = self.state.clone();
            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let result = cloud_sync::open_from_drive(&mut state, &file_id);
                let _ = tx.send(CloudSyncOp::Opened(result, state));
            });
            self.pending = Some(rx);
        } else if close_dialog {
            self.drive_file_list = None;
        }
    }
}
