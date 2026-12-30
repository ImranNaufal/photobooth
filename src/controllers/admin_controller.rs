use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{Mutex as TokioMutex, RwLock};
use tracing::{error, info, warn};

use crate::models::{AppConfig, EventConfig, TemplateConfig, EVENTS_FILE_PATH};
use crate::services::{
    CameraProvider, Canon700dCamera, DnpRx1hsPrinter, LaptopWebcamCamera, MockCamera, MockPrinter,
    PrinterProvider, UpdaterService, VersionInfo,
};
use crate::{AppState, AppWindow, EventTemplateItem, SnapGuideResult, TemplateSlotItem};

#[derive(Clone, Copy)]
enum AdminUiFlag {
    SavingSettings,
    TestingCamera,
    TestingPrinter,
    CheckingUpdate,
    ApplyingUpdate,
    ImportingTemplate,
    CreatingTemplate,
    DeletingTemplate,
    UploadingBackdrop,
}

struct AdminBusyGuard {
    flag: Arc<AtomicBool>,
    window: slint::Weak<AppWindow>,
    ui_flag: AdminUiFlag,
}

impl Drop for AdminBusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        let win = self.window.clone();
        let ui_flag = self.ui_flag;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                match ui_flag {
                    AdminUiFlag::SavingSettings => w.set_is_saving_settings(false),
                    AdminUiFlag::TestingCamera => w.set_is_testing_camera(false),
                    AdminUiFlag::TestingPrinter => w.set_is_testing_printer(false),
                    AdminUiFlag::CheckingUpdate => w.set_is_checking_update(false),
                    AdminUiFlag::ApplyingUpdate => w.set_is_applying_update(false),
                    AdminUiFlag::ImportingTemplate => w.set_is_importing_template(false),
                    AdminUiFlag::CreatingTemplate => w.set_is_creating_template(false),
                    AdminUiFlag::DeletingTemplate => w.set_is_deleting_template(false),
                    AdminUiFlag::UploadingBackdrop => w.set_is_uploading_backdrop(false),
                }
            }
        });
    }
}

const MAX_TEMPLATE_UNDO_STEPS: usize = 30;

/// Captures a reversible snapshot of a template and any linked event paper/orientation metadata.
#[derive(Debug, Clone)]
struct TemplateSnapshot {
    template: TemplateConfig,
    event_paper_orient: Option<(String, String)>,
    selected_box: usize,
    action_label: String,
}

#[derive(Debug, Default)]
struct TemplateUndoStack {
    undo: Vec<TemplateSnapshot>,
    redo: Vec<TemplateSnapshot>,
}

/// Manages bounded per-template undo/redo stacks in memory.
#[derive(Debug, Default)]
struct TemplateHistoryStore {
    stacks: HashMap<String, TemplateUndoStack>,
}

impl TemplateHistoryStore {
    fn record_if_changed(
        &mut self,
        template_id: &str,
        before: TemplateSnapshot,
        after_tmpl: &TemplateConfig,
        after_event_po: Option<&(String, String)>,
    ) -> bool {
        if &before.template == after_tmpl && before.event_paper_orient.as_ref() == after_event_po {
            return false;
        }
        let stack = self.stacks.entry(template_id.to_string()).or_default();
        stack.undo.push(before);
        if stack.undo.len() > MAX_TEMPLATE_UNDO_STEPS {
            let overflow = stack.undo.len() - MAX_TEMPLATE_UNDO_STEPS;
            stack.undo.drain(0..overflow);
        }
        stack.redo.clear();
        true
    }

    fn undo(&mut self, template_id: &str, mut current: TemplateSnapshot) -> Option<TemplateSnapshot> {
        let stack = self.stacks.get_mut(template_id)?;
        let target = stack.undo.pop()?;
        current.action_label = target.action_label.clone();
        stack.redo.push(current);
        if stack.redo.len() > MAX_TEMPLATE_UNDO_STEPS {
            let overflow = stack.redo.len() - MAX_TEMPLATE_UNDO_STEPS;
            stack.redo.drain(0..overflow);
        }
        Some(target)
    }

    fn redo(&mut self, template_id: &str, mut current: TemplateSnapshot) -> Option<TemplateSnapshot> {
        let stack = self.stacks.get_mut(template_id)?;
        let target = stack.redo.pop()?;
        current.action_label = target.action_label.clone();
        stack.undo.push(current);
        if stack.undo.len() > MAX_TEMPLATE_UNDO_STEPS {
            let overflow = stack.undo.len() - MAX_TEMPLATE_UNDO_STEPS;
            stack.undo.drain(0..overflow);
        }
        Some(target)
    }

    fn counts(&self, template_id: &str) -> (i32, i32) {
        self.stacks
            .get(template_id)
            .map(|s| (s.undo.len() as i32, s.redo.len() as i32))
            .unwrap_or((0, 0))
    }

    fn remove(&mut self, template_id: &str) {
        self.stacks.remove(template_id);
    }
}

pub struct AdminController {
    window: slint::Weak<AppWindow>,
    config: Arc<RwLock<AppConfig>>,
    camera_provider: Arc<RwLock<Box<dyn CameraProvider>>>,
    printer_provider: Arc<RwLock<Box<dyn PrinterProvider>>>,
    templates: Arc<RwLock<Vec<TemplateConfig>>>,
    events: Arc<RwLock<Vec<EventConfig>>>,
    pending_update: Arc<TokioMutex<Option<VersionInfo>>>,
    template_history: Arc<TokioMutex<TemplateHistoryStore>>,
    is_testing_camera: Arc<AtomicBool>,
    is_testing_printer: Arc<AtomicBool>,
    is_checking_update: Arc<AtomicBool>,
    is_applying_update: Arc<AtomicBool>,
    is_importing_template: Arc<AtomicBool>,
    is_saving_settings: Arc<AtomicBool>,
    is_creating_template: Arc<AtomicBool>,
    is_deleting_template: Arc<AtomicBool>,
    is_uploading_backdrop: Arc<AtomicBool>,
}

impl AdminController {
    pub fn new(
        window: slint::Weak<AppWindow>,
        config: Arc<RwLock<AppConfig>>,
        camera_provider: Arc<RwLock<Box<dyn CameraProvider>>>,
        printer_provider: Arc<RwLock<Box<dyn PrinterProvider>>>,
        templates: Arc<RwLock<Vec<TemplateConfig>>>,
        events: Arc<RwLock<Vec<EventConfig>>>,
    ) -> Self {
        Self {
            window,
            config,
            camera_provider,
            printer_provider,
            templates,
            events,
            pending_update: Arc::new(TokioMutex::new(None)),
            template_history: Arc::new(TokioMutex::new(TemplateHistoryStore::default())),
            is_testing_camera: Arc::new(AtomicBool::new(false)),
            is_testing_printer: Arc::new(AtomicBool::new(false)),
            is_checking_update: Arc::new(AtomicBool::new(false)),
            is_applying_update: Arc::new(AtomicBool::new(false)),
            is_importing_template: Arc::new(AtomicBool::new(false)),
            is_saving_settings: Arc::new(AtomicBool::new(false)),
            is_creating_template: Arc::new(AtomicBool::new(false)),
            is_deleting_template: Arc::new(AtomicBool::new(false)),
            is_uploading_backdrop: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn handle_unlock(&self, entered_pin: &str) {
        let config_clone = self.config.clone();
        let window_weak = self.window.clone();
        let pin = entered_pin.to_string();

        tokio::spawn(async move {
            let correct_pin = {
                let cfg = config_clone.read().await;
                cfg.admin_pin.clone()
            };

            let is_match = pin == correct_pin;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    if is_match {
                        w.set_admin_unlocked(true);
                        w.set_status_message("Admin unlocked successfully".into());
                    } else {
                        w.set_admin_unlocked(false);
                        w.set_status_message("Incorrect PIN! Try again.".into());
                    }
                }
            });
        });
    }

    pub fn handle_save_settings(
        &self,
        is_hardware_mode: bool,
        template_id: String,
        printer_name: String,
        countdown_sec: i32,
        allow_guest_layout_choice: bool,
        _auto_print: bool,
        print_high_quality: bool,
    ) {
        if self
            .is_saving_settings
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate save settings tap while saving.");
            return;
        }

        let is_saving_flag = self.is_saving_settings.clone();
        let config_clone = self.config.clone();
        let camera_provider = self.camera_provider.clone();
        let printer_provider = self.printer_provider.clone();
        let templates_lock = self.templates.clone();
        let events_lock = self.events.clone();
        let window_weak = self.window.clone();

        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_saving_settings(true);
                    w.set_status_message("Saving settings & reloading hardware...".into());
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_saving_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::SavingSettings,
            };

            let cfg_to_save = {
                let mut cfg = config_clone.write().await;
                cfg.hardware_mode = is_hardware_mode;
                cfg.active_template_id = template_id.clone();
                cfg.printer_name = printer_name.clone();
                cfg.countdown_seconds = countdown_sec.clamp(1, 10) as u8;
                cfg.allow_guest_layout_choice = allow_guest_layout_choice;
                cfg.print_high_quality = print_high_quality;
                cfg.auto_print = false;
                cfg.result_timeout_seconds = 0;
                cfg.clone()
            };

            let save_res = tokio::task::spawn_blocking(move || cfg_to_save.save())
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("Config save task panicked: {}", e)));

            if let Err(e) = save_res {
                error!("Failed to save config: {:?}", e);
                drop(_guard);
                let msg = format!("Failed to save settings: {}", e);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message(msg.into());
                    }
                });
                return;
            }

            let (digicam_url, strip_preset) = {
                let cfg = config_clone.read().await;
                (
                    cfg.digicam_url.clone(),
                    cfg.printer_strip_preset_name.clone(),
                )
            };

            // Hot-swap camera provider AND drop previous provider in spawn_blocking
            // (Canon700dCamera owns reqwest::blocking::Client, which panics if built/used/dropped on Tokio async worker)
            let cam_lock = camera_provider.clone();
            if let Err(e) = tokio::task::spawn_blocking(move || {
                let new_cam: Box<dyn CameraProvider> = if is_hardware_mode {
                    info!(
                        "Hot-swapping CameraProvider to Canon700dCamera ({})",
                        digicam_url
                    );
                    Box::new(Canon700dCamera::new(digicam_url))
                } else {
                    info!("Hot-swapping CameraProvider to LaptopWebcamCamera");
                    Box::new(LaptopWebcamCamera::new())
                };
                let mut cam = cam_lock.blocking_write();
                let old_cam = std::mem::replace(&mut *cam, new_cam);
                drop(cam);
                drop(old_cam);
            })
            .await
            {
                error!("Camera hot-swap task panicked: {:?}", e);
            }

            // Hot-swap printer provider AND drop previous provider in spawn_blocking
            let prn_lock = printer_provider.clone();
            let prn_name_clone = printer_name.clone();
            let hq_flag = Arc::new(AtomicBool::new(print_high_quality));
            if let Err(e) = tokio::task::spawn_blocking(move || {
                let new_prn: Box<dyn PrinterProvider> = if is_hardware_mode {
                    info!(
                        "Hot-swapping PrinterProvider to DnpRx1hsPrinter ({}, hq={})",
                        prn_name_clone, print_high_quality
                    );
                    Box::new(DnpRx1hsPrinter::with_quality(prn_name_clone, strip_preset, hq_flag))
                } else {
                    info!("Hot-swapping PrinterProvider to MockPrinter");
                    Box::new(MockPrinter::new())
                };
                let mut prn = prn_lock.blocking_write();
                let old_prn = std::mem::replace(&mut *prn, new_prn);
                drop(prn);
                drop(old_prn);
            })
            .await
            {
                error!("Printer hot-swap task panicked: {:?}", e);
            }

            let win_for_tmpls = window_weak.clone();
            drop(_guard);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_is_hardware_mode(is_hardware_mode);
                    w.set_active_template_id(template_id.into());
                    w.set_countdown_seconds_setting(countdown_sec);
                    w.set_allow_guest_layout_choice(allow_guest_layout_choice);
                    w.set_print_high_quality(print_high_quality);
                    w.set_auto_print_enabled(false);
                    w.set_admin_show_template_editor(false);
                    w.set_current_state(AppState::EventHub);
                    w.set_status_message("Settings saved & hardware reloaded!".into());
                }
            });
            Self::sync_event_templates_ui(&win_for_tmpls, &config_clone, &events_lock, &templates_lock)
                .await;
        });
    }

    pub fn handle_apply_camera_preset(&self, preset: String) {
        let camera_provider = self.camera_provider.clone();
        let window_weak = self.window.clone();
        let preset_for_ui = preset.clone();
        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_status_message("Applying camera preset...".into());
                }
            }
        });
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                camera_provider.blocking_read().apply_camera_preset(&preset)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Preset task error: {}", e)));
            let ok = res.is_ok();
            let msg = match res {
                Ok(ok_msg) => ok_msg,
                Err(e) => format!("Camera preset error: {}", e),
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    if ok {
                        w.set_active_camera_preset(preset_for_ui.into());
                    }
                    w.set_status_message(msg.into());
                }
            });
        });
    }

    pub fn handle_test_camera(&self) {
        if self
            .is_testing_camera
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate Test Camera tap while test is running.");
            return;
        }

        let is_testing_flag = self.is_testing_camera.clone();
        let camera_provider = self.camera_provider.clone();
        let window_weak = self.window.clone();

        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_testing_camera(true);
                    w.set_status_message("Testing camera...".into());
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_testing_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::TestingCamera,
            };

            let test_path = PathBuf::from("output").join("raw").join("test_capture.jpg");
            let cam_lock = camera_provider.clone();
            let res = tokio::task::spawn_blocking(move || {
                let cam = cam_lock.blocking_read();
                let healthy = cam.is_healthy();
                cam.capture_photo(&test_path, 1).map(|p| (p, healthy))
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Camera test task panicked: {}", e)));

            drop(_guard);
            match res {
                Ok((path, healthy)) => {
                    info!("Camera test captured to {:?}, healthy: {}", path, healthy);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            let msg = if healthy {
                                "Camera capture test succeeded (Live Hardware/Webcam)".to_string()
                            } else {
                                "Simulated test photo captured (Hardware/Webcam not connected)".to_string()
                            };
                            w.set_status_message(msg.into());
                        }
                    });
                }
                Err(e) => {
                    error!("Camera test failed: {:?}", e);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_status_message(format!("Camera test failed: {}", e).into());
                        }
                    });
                }
            }
        });
    }

    pub fn handle_test_printer(&self) {
        if self
            .is_testing_printer
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate Test Printer tap while test is running.");
            return;
        }

        let is_testing_flag = self.is_testing_printer.clone();
        let config_lock = self.config.clone();
        let printer_provider = self.printer_provider.clone();
        let window_weak = self.window.clone();

        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_testing_printer(true);
                    w.set_status_message("Sending test print...".into());
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_testing_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::TestingPrinter,
            };

            let target_label = {
                let cfg = config_lock.read().await;
                if cfg.hardware_mode {
                    cfg.printer_name.clone()
                } else {
                    "Mock Printer".to_string()
                }
            };

            let prn_lock = printer_provider.clone();
            let res = tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
                let mut test_path = PathBuf::from("output").join("raw").join("test_capture.jpg");
                let search_dirs = [
                    PathBuf::from("output").join("raw"),
                    PathBuf::from("output").join("composites"),
                ];
                let mut recent_files = Vec::new();

                for dir in &search_dirs {
                    if let Ok(entries) = std::fs::read_dir(dir) {
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.is_file() {
                                if let Some(ext) = path.extension() {
                                    if ext.eq_ignore_ascii_case("jpg")
                                        || ext.eq_ignore_ascii_case("png")
                                    {
                                        if let Ok(meta) = entry.metadata() {
                                            if let Ok(mod_time) = meta.modified() {
                                                recent_files.push((mod_time, path));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some((_, latest_path)) =
                    recent_files.iter().max_by_key(|(time, _)| *time)
                {
                    test_path = latest_path.clone();
                    info!(
                        "Selected latest captured image for test print: {:?}",
                        test_path
                    );
                }

                if !test_path.exists() {
                    if let Some(parent) = test_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let mock = MockCamera::new();
                    let _ = mock.capture_photo(&test_path, 1);
                }

                let filename = test_path
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| "photo.jpg".into());

                let prn = prn_lock.blocking_read();
                prn.print_image(&test_path, false, 1)?;
                Ok(filename)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Printer test task panicked: {}", e)));

            drop(_guard);
            match res {
                Ok(filename) => {
                    info!("Printer test dispatched successfully: {}", filename);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_status_message(
                                format!(
                                    "Print OK! Dispatched 1 sheet ({}) to {}",
                                    filename, target_label
                                )
                                .into(),
                            );
                        }
                    });
                }
                Err(e) => {
                    error!("Printer test failed: {:?}", e);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_status_message(format!("Printer test error: {}", e).into());
                        }
                    });
                }
            }
        });
    }

    /// User explicitly clicked "Check for Updates" in Admin panel
    pub fn handle_check_for_updates(&self) {
        if self
            .is_checking_update
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate Check Updates tap while check is in progress.");
            return;
        }

        let is_checking_flag = self.is_checking_update.clone();
        let config_clone = self.config.clone();
        let window_weak = self.window.clone();
        let pending_update = self.pending_update.clone();

        let _ = slint::invoke_from_event_loop({
            let w = window_weak.clone();
            move || {
                if let Some(w) = w.upgrade() {
                    w.set_is_checking_update(true);
                    w.set_update_status_text("Checking internet for updates...".into());
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_checking_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::CheckingUpdate,
            };

            let (app_ver, update_url) = {
                let cfg = config_clone.read().await;
                (crate::models::APP_VERSION.to_string(), cfg.update_check_url.clone())
            };

            match UpdaterService::check_for_updates(&app_ver, &update_url).await {
                Ok(Some(info)) => {
                    let mut lock = pending_update.lock().await;
                    *lock = Some(info.clone());
                    drop(lock);
                    drop(_guard);

                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_update_available(true);
                            w.set_update_version_string(format!("v{}", info.version).into());
                            w.set_update_status_text(
                                format!("v{} ready to install", info.version).into(),
                            );
                        }
                    });
                }
                Ok(None) => {
                    let mut lock = pending_update.lock().await;
                    *lock = None;
                    drop(lock);
                    drop(_guard);

                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_update_available(false);
                            w.set_update_status_text("Your system is running the latest version.".into());
                        }
                    });
                }
                Err(e) => {
                    warn!("Check for updates encountered error: {:?}", e);
                    drop(_guard);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_update_status_text("Offline or server unreachable.".into());
                        }
                    });
                }
            }
        });
    }

    /// Quiet background check on application startup
    pub fn check_quiet_update(&self) {
        let config_clone = self.config.clone();
        let window_weak = self.window.clone();
        let pending_update = self.pending_update.clone();

        tokio::spawn(async move {
            // Wait 2 seconds after boot so UI opens first
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;

            let (app_ver, update_url) = {
                let cfg = config_clone.read().await;
                (crate::models::APP_VERSION.to_string(), cfg.update_check_url.clone())
            };

            if let Ok(Some(info)) = UpdaterService::check_for_updates(&app_ver, &update_url).await {
                let mut lock = pending_update.lock().await;
                *lock = Some(info.clone());

                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_update_available(true);
                        w.set_update_version_string(format!("v{}", info.version).into());
                        w.set_update_status_text(
                            format!("v{} ready to install", info.version).into(),
                        );
                    }
                });
            }
        });
    }

    /// User clicked "UPDATE & RESTART"
    pub fn handle_apply_update(&self) {
        if self
            .is_applying_update
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate Apply Update tap while download is in progress.");
            return;
        }

        let is_applying_flag = self.is_applying_update.clone();
        let window_weak = self.window.clone();
        let pending_update = self.pending_update.clone();

        let _ = slint::invoke_from_event_loop({
            let w = window_weak.clone();
            move || {
                if let Some(w) = w.upgrade() {
                    w.set_is_applying_update(true);
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_applying_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::ApplyingUpdate,
            };

            let update_info = {
                let lock = pending_update.lock().await;
                lock.clone()
            };

            if let Some(info) = update_info {
                let win = window_weak.clone();
                let progress_cb = move |progress: f32| {
                    let win = win.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = win.upgrade() {
                            w.set_update_progress(progress);
                        }
                    });
                };

                if let Err(e) =
                    UpdaterService::download_and_install(&info.download_url, progress_cb).await
                {
                    error!("Failed to download and install update: {:?}", e);
                    drop(_guard);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_update_progress(0.0);
                            w.set_update_status_text(format!("Update failed: {}", e).into());
                        }
                    });
                }
            } else {
                drop(_guard);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_update_progress(0.0);
                        w.set_update_status_text("No update pending. Check for updates first.".into());
                    }
                });
            }
        });
    }

    fn templates_file_for(cfg: &AppConfig) -> PathBuf {
        cfg.config_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|dir| dir.join("templates.json"))
            .unwrap_or_else(|| PathBuf::from("assets/templates/templates.json"))
    }

    fn events_file_for(cfg: &AppConfig) -> PathBuf {
        cfg.config_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(|dir| dir.join("events.json"))
            .unwrap_or_else(|| PathBuf::from(EVENTS_FILE_PATH))
    }

    async fn push_undo_redo_counts_ui(
        window_weak: &slint::Weak<AppWindow>,
        history_lock: &Arc<TokioMutex<TemplateHistoryStore>>,
        template_id: &str,
    ) {
        let (undo_n, redo_n) = history_lock.lock().await.counts(template_id);
        let win = window_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                w.set_template_undo_count(undo_n);
                w.set_template_redo_count(redo_n);
            }
        });
    }

    /// Reverts the active template to its previous snapshot.
    pub fn handle_undo_template(&self) {
        self.apply_template_history_step(false);
    }

    /// Re-applies the next snapshot on the active template's redo stack.
    pub fn handle_redo_template(&self) {
        self.apply_template_history_step(true);
    }

    fn apply_template_history_step(&self, is_redo: bool) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();

        tokio::spawn(async move {
            let (active_id, active_event_id, tmpls_path, evs_path) = {
                let cfg = config_lock.read().await;
                (
                    cfg.active_template_id.clone(),
                    cfg.active_event_id.clone(),
                    Self::templates_file_for(&cfg),
                    Self::events_file_for(&cfg),
                )
            };

            let curr_tmpl = {
                let tmpls = templates_lock.read().await;
                tmpls.iter().find(|t| t.id == active_id).cloned()
            };
            let Some(curr_tmpl) = curr_tmpl else { return };

            let curr_ev_po = {
                let evs = events_lock.read().await;
                evs.iter()
                    .find(|e| e.id == active_event_id)
                    .map(|e| (e.paper_size.clone(), e.orientation.clone()))
            };

            let step = {
                let mut hist = history_lock.lock().await;
                let curr_snap = TemplateSnapshot {
                    template: curr_tmpl,
                    event_paper_orient: curr_ev_po.clone(),
                    selected_box: 0,
                    action_label: String::new(),
                };
                if is_redo {
                    hist.redo(&active_id, curr_snap)
                } else {
                    hist.undo(&active_id, curr_snap)
                }
            };

            let Some(target) = step else {
                let msg = if is_redo {
                    "Nothing to redo."
                } else {
                    "Nothing to undo."
                };
                let (undo_n, redo_n) = history_lock.lock().await.counts(&active_id);
                let win = window_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = win.upgrade() {
                        w.set_template_undo_count(undo_n);
                        w.set_template_redo_count(redo_n);
                        w.set_status_message(msg.into());
                    }
                });
                return;
            };

            let restored_box = target.selected_box;
            let verb = if is_redo { "Redid" } else { "Undid" };
            let status_msg = if target.action_label.is_empty() {
                format!("{} last change", verb)
            } else {
                format!("{}: {}", verb, target.action_label)
            };

            let tmpls_snapshot = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_id) {
                    *tmpl = target.template;
                    Some(tmpls.clone())
                } else {
                    None
                }
            };
            if let Some(tmpls_to_save) = tmpls_snapshot {
                let path = tmpls_path;
                let _ = tokio::task::spawn_blocking(move || {
                    TemplateConfig::save_to_file(&tmpls_to_save, path)
                })
                .await;
            }

            if let Some((ref ev_paper, ref ev_orient)) = target.event_paper_orient {
                if curr_ev_po.as_ref() != Some(&(ev_paper.clone(), ev_orient.clone())) {
                    let evs_snapshot = {
                        let mut evs = events_lock.write().await;
                        if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                            ev.paper_size = ev_paper.clone();
                            ev.orientation = ev_orient.clone();
                            Some(evs.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(evs_to_save) = evs_snapshot {
                        let path = evs_path;
                        let _ = tokio::task::spawn_blocking(move || {
                            EventConfig::save_all(&evs_to_save, path)
                        })
                        .await;
                    }
                }
            }

            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                restored_box,
                Some(status_msg),
            )
            .await;
            Self::sync_event_templates_ui(&window_weak, &config_lock, &events_lock, &templates_lock)
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    /// Updates paper size ("4R" / "2R") and orientation ("Portrait" / "Landscape") for the active template.
    /// Updates the active template's editable base name, keeping 2R/4R type labels auto-computed.
    pub fn handle_rename_template(&self, new_name: String) {
        let clean_name = TemplateConfig::normalize_base_name(&new_name);
        if clean_name.is_empty() {
            let win = self.window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = win.upgrade() {
                    w.set_status_message("Template name cannot be empty.".into());
                }
            });
            return;
        }

        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();
        let window_weak = self.window.clone();

        tokio::spawn(async move {
            let (active_tmpl_id, tmpls_path) = {
                let cfg = config_lock.read().await;
                (cfg.active_template_id.clone(), Self::templates_file_for(&cfg))
            };
            let (before_opt, after_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_tmpl_id) {
                    let before = tmpl.clone();
                    tmpl.name = clean_name.clone();
                    let after = tmpl.clone();
                    (Some(before), Some(after), Some(tmpls.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let (Some(before), Some(after), Some(tmpls_to_save)) =
                (before_opt, after_opt, tmpls_snapshot)
            {
                let snap = TemplateSnapshot {
                    template: before,
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: format!("Rename template '{}'", clean_name),
                };
                if history_lock
                    .lock()
                    .await
                    .record_if_changed(&active_tmpl_id, snap, &after, None)
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                    })
                    .await;
                }
            }

            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                0,
                Some(format!("Renamed template to '{}'.", clean_name)),
            )
            .await;
            Self::sync_event_templates_ui(&window_weak, &config_lock, &events_lock, &templates_lock)
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_tmpl_id).await;
        });
    }

    /// Opens a Windows file picker for the given image dialog title.
    async fn pick_image_file(title: &'static str) -> Option<PathBuf> {
        tokio::task::spawn_blocking(move || {
            let safe_title = title.replace('"', "'");
            let ps = format!(
                r#"
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.OpenFileDialog
$dlg.Title = "{}"
$dlg.Filter = "Image Files (*.png;*.jpg;*.jpeg;*.webp)|*.png;*.jpg;*.jpeg;*.webp|All Files (*.*)|*.*"
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {{
    Write-Output $dlg.FileName
}}
"#,
                safe_title
            );
            let mut cmd = std::process::Command::new("powershell");
            cmd.args(["-NoProfile", "-STA", "-Command", &ps]);
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x08000000);
            }
            cmd.output().ok().and_then(|o| {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if s.is_empty() { None } else { Some(PathBuf::from(s)) }
            })
        })
        .await
        .ok()
        .flatten()
    }

    /// Loads the active event's backdrop poster into Slint state and optionally shows it immediately.
    pub async fn sync_event_backdrop_ui(
        window_weak: &slint::Weak<AppWindow>,
        event: &EventConfig,
        show_now: bool,
    ) {
        let path_str = event.backdrop_path.trim().to_string();
        let idle_secs = event.backdrop_idle_seconds as i32;
        let exists = !path_str.is_empty() && Path::new(&path_str).exists();
        let filename = if exists {
            Path::new(&path_str)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "Custom Poster".to_string())
        } else {
            String::new()
        };

        let decoded_img = if exists {
            let path_clone = PathBuf::from(&path_str);
            tokio::task::spawn_blocking(move || {
                let img = image::ImageReader::open(&path_clone)
                    .ok()?
                    .with_guessed_format()
                    .ok()?
                    .decode()
                    .ok()?;
                let (w, h) = (img.width().max(1), img.height().max(1));
                let resized = if w > 1920 || h > 1080 {
                    let scale = (1920.0 / w as f32).min(1080.0 / h as f32);
                    let nw = ((w as f32 * scale).round() as u32).max(1);
                    let nh = ((h as f32 * scale).round() as u32).max(1);
                    image::imageops::resize(
                        &img.to_rgba8(),
                        nw,
                        nh,
                        image::imageops::FilterType::Triangle,
                    )
                } else {
                    img.to_rgba8()
                };
                let rw = resized.width();
                let rh = resized.height();
                Some((resized.into_raw(), rw, rh))
            })
            .await
            .ok()
            .flatten()
        } else {
            None
        };

        let has_image = decoded_img.is_some();
        let win = window_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                w.set_idle_backdrop_has_image(has_image);
                w.set_backdrop_idle_seconds(idle_secs);
                if has_image {
                    w.set_backdrop_filename(filename.into());
                    if let Some((raw, iw, ih)) = decoded_img {
                        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(iw, ih);
                        if buf.make_mut_bytes().len() == raw.len() {
                            buf.make_mut_bytes().copy_from_slice(&raw);
                            w.set_idle_backdrop_image(slint::Image::from_rgba8(buf));
                        }
                    }
                    if show_now {
                        w.set_idle_backdrop_active(true);
                    }
                } else {
                    w.set_backdrop_filename("None".into());
                    w.set_idle_backdrop_image(slint::Image::default());
                    w.set_idle_backdrop_active(false);
                }
            }
        });
    }

    /// Opens a file picker to attach a custom idle backdrop poster to the active event.
    pub fn handle_upload_event_backdrop(&self) {
        if self
            .is_uploading_backdrop
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate upload backdrop tap while dialog is open.");
            return;
        }

        let is_uploading_flag = self.is_uploading_backdrop.clone();
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let window_weak = self.window.clone();

        tokio::spawn(async move {
            let win_busy = window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = win_busy.upgrade() {
                    w.set_is_uploading_backdrop(true);
                }
            });
            let _guard = AdminBusyGuard {
                flag: is_uploading_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::UploadingBackdrop,
            };

            let picked =
                Self::pick_image_file("Select Backdrop Poster (PNG / JPG / WEBP)").await;
            let Some(src_path) = picked else {
                return;
            };
            if !src_path.exists() {
                drop(_guard);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message("Selected backdrop image was not found.".into());
                    }
                });
                return;
            }

            let active_event_id = config_lock.read().await.active_event_id.clone();
            let ext = src_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("png")
                .to_lowercase();
            let dest_rel = format!("assets/events/{}_backdrop.{}", active_event_id, ext);
            let dest_clone = dest_rel.clone();

            let copy_res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                let events_dir = Path::new("assets/events");
                if !events_dir.exists() {
                    std::fs::create_dir_all(events_dir)?;
                }
                std::fs::copy(&src_path, &dest_clone)?;
                let _decoded = image::ImageReader::open(&dest_clone)?
                    .with_guessed_format()?
                    .decode()?;
                Ok(())
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Backdrop upload panicked: {}", e)));

            if let Err(e) = copy_res {
                error!("Failed to load backdrop image: {:?}", e);
                drop(_guard);
                let msg = format!("Failed to load backdrop poster: {}", e);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message(msg.into());
                    }
                });
                return;
            }

            let (updated_ev, evs_snapshot) = {
                let mut evs = events_lock.write().await;
                let updated = if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                    ev.backdrop_path = dest_rel.clone();
                    Some(ev.clone())
                } else {
                    None
                };
                (updated, evs.clone())
            };
            let _ = tokio::task::spawn_blocking(move || {
                EventConfig::save_all(&evs_snapshot, "assets/events/events.json")
            })
            .await;

            if let Some(ev) = updated_ev {
                Self::sync_event_backdrop_ui(&window_weak, &ev, false).await;
            }
            drop(_guard);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_status_message("Backdrop poster updated!".into());
                }
            });
        });
    }

    /// Removes the custom backdrop poster from the active event.
    pub fn handle_clear_event_backdrop(&self) {
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let window_weak = self.window.clone();

        tokio::spawn(async move {
            let active_event_id = config_lock.read().await.active_event_id.clone();
            let mut old_path = String::new();
            let (updated_ev, evs_snapshot) = {
                let mut evs = events_lock.write().await;
                let updated = if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                    old_path = ev.backdrop_path.clone();
                    ev.backdrop_path.clear();
                    Some(ev.clone())
                } else {
                    None
                };
                (updated, evs.clone())
            };

            if !old_path.is_empty() && old_path.starts_with("assets/events/") {
                let _ = tokio::fs::remove_file(&old_path).await;
            }

            let _ = tokio::task::spawn_blocking(move || {
                EventConfig::save_all(&evs_snapshot, "assets/events/events.json")
            })
            .await;

            if let Some(ev) = updated_ev {
                Self::sync_event_backdrop_ui(&window_weak, &ev, false).await;
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_status_message("Backdrop poster cleared.".into());
                }
            });
        });
    }

    /// Sets the idle backdrop auto-return timeout (seconds, 0 = Off) for the active event.
    pub fn handle_set_backdrop_timeout(&self, seconds: i32) {
        let secs = seconds.max(0) as u32;
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let window_weak = self.window.clone();

        tokio::spawn(async move {
            let active_event_id = config_lock.read().await.active_event_id.clone();
            let evs_snapshot = {
                let mut evs = events_lock.write().await;
                if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                    ev.backdrop_idle_seconds = secs;
                }
                evs.clone()
            };
            let _ = tokio::task::spawn_blocking(move || {
                EventConfig::save_all(&evs_snapshot, "assets/events/events.json")
            })
            .await;

            let msg = if secs == 0 {
                "Backdrop auto-idle set to Off.".to_string()
            } else {
                format!("Backdrop auto-idle set to {}m.", secs / 60)
            };
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_backdrop_idle_seconds(secs as i32);
                    w.set_status_message(msg.into());
                }
            });
        });
    }

    pub fn handle_set_paper_and_orientation(&self, paper_size: String, orientation: String) {
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();
        let window_weak = self.window.clone();

        tokio::spawn(async move {
            let (active_tmpl_id, tmpls_path) = {
                let cfg = config_lock.read().await;
                (cfg.active_template_id.clone(), Self::templates_file_for(&cfg))
            };

            let (before_opt, after_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_tmpl_id) {
                    let before = tmpl.clone();
                    let (cw, ch, is_strip, slots) =
                        TemplateConfig::preset_slots(&paper_size, &orientation);
                    tmpl.paper_size = paper_size.clone();
                    tmpl.orientation = orientation.clone();
                    tmpl.canvas_width = cw;
                    tmpl.canvas_height = ch;
                    tmpl.is_strip_2x6 = is_strip;
                    tmpl.slots = slots;
                    let after = tmpl.clone();
                    (Some(before), Some(after), Some(tmpls.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let (Some(before), Some(after), Some(tmpls_to_save)) =
                (before_opt, after_opt, tmpls_snapshot)
            {
                let snap = TemplateSnapshot {
                    template: before,
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: format!("Switch to {} {}", paper_size, orientation),
                };
                if history_lock
                    .lock()
                    .await
                    .record_if_changed(&active_tmpl_id, snap, &after, None)
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                    })
                    .await;
                }
            }

            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                0,
                Some(format!("Set template to {} {}", paper_size, orientation)),
            )
            .await;
            Self::sync_event_templates_ui(&window_weak, &config_lock, &events_lock, &templates_lock)
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_tmpl_id).await;
        });
    }

    /// Creates a new custom template attached to the active Event.
    pub fn handle_create_event_template(&self) {
        if self
            .is_creating_template
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate Create Template tap while creating.");
            return;
        }

        let is_creating_flag = self.is_creating_template.clone();
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let window_weak = self.window.clone();

        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_creating_template(true);
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_creating_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::CreatingTemplate,
            };

            let new_id = format!("custom-{}", chrono::Utc::now().timestamp_millis());
            let (cw, ch, is_strip, slots) = TemplateConfig::preset_slots("4R", "Landscape");
            let count = templates_lock.read().await.len() + 1;
            let new_tmpl = TemplateConfig {
                id: new_id.clone(),
                name: format!("Custom Template {}", count),
                canvas_width: cw,
                canvas_height: ch,
                overlay_png: String::new(),
                is_strip_2x6: is_strip,
                paper_size: "4R".to_string(),
                orientation: "Landscape".to_string(),
                slots,
            };

            let tmpls_snapshot = {
                let mut tmpls = templates_lock.write().await;
                tmpls.push(new_tmpl);
                tmpls.clone()
            };
            let _ = tokio::task::spawn_blocking(move || {
                TemplateConfig::save_to_file(&tmpls_snapshot, "assets/templates/templates.json")
            })
            .await;

            let (active_event_id, cfg_snapshot) = {
                let mut cfg = config_lock.write().await;
                cfg.active_template_id = new_id.clone();
                (cfg.active_event_id.clone(), cfg.clone())
            };
            let _ = tokio::task::spawn_blocking(move || cfg_snapshot.save()).await;

            let evs_snapshot = {
                let mut evs = events_lock.write().await;
                if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                    let mut ids = ev.effective_template_ids();
                    if !ids.contains(&new_id) {
                        ids.push(new_id.clone());
                    }
                    ev.template_ids = ids;
                    ev.active_template_id = new_id.clone();
                    Some(evs.clone())
                } else {
                    None
                }
            };
            if let Some(evs_to_save) = evs_snapshot {
                let _ = tokio::task::spawn_blocking(move || {
                    EventConfig::save_all(&evs_to_save, EVENTS_FILE_PATH)
                })
                .await;
            }

            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                0,
                Some("New template added to event!".to_string()),
            )
            .await;
            Self::sync_event_templates_ui(&window_weak, &config_lock, &events_lock, &templates_lock)
                .await;
        });
    }

    pub fn handle_select_event_template(&self, template_id: String) {
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();
        let window_weak = self.window.clone();

        tokio::spawn(async move {
            let (active_event_id, cfg_snapshot) = {
                let mut cfg = config_lock.write().await;
                cfg.active_template_id = template_id.clone();
                (cfg.active_event_id.clone(), cfg.clone())
            };
            let _ = tokio::task::spawn_blocking(move || cfg_snapshot.save()).await;

            let evs_snapshot = {
                let mut evs = events_lock.write().await;
                if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                    ev.active_template_id = template_id.clone();
                    Some(evs.clone())
                } else {
                    None
                }
            };
            if let Some(evs_to_save) = evs_snapshot {
                let _ = tokio::task::spawn_blocking(move || {
                    EventConfig::save_all(&evs_to_save, EVENTS_FILE_PATH)
                })
                .await;
            }
            Self::push_template_editor_to_ui(&window_weak, &config_lock, &templates_lock, 0, None)
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &template_id).await;
        });
    }

    pub fn handle_delete_event_template(&self, template_id: String) {
        if self
            .is_deleting_template
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate Delete Template tap while deleting.");
            return;
        }

        let is_deleting_flag = self.is_deleting_template.clone();
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();
        let window_weak = self.window.clone();

        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_deleting_template(true);
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_deleting_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::DeletingTemplate,
            };

            let active_event_id = config_lock.read().await.active_event_id.clone();
            let mut next_active = None;
            let mut removed = false;
            let evs_snapshot = {
                let mut evs = events_lock.write().await;
                let mut changed = false;
                if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                    let mut ids = ev.effective_template_ids();
                    if ids.len() > 1 {
                        let before_len = ids.len();
                        ids.retain(|id| id != &template_id);
                        if ids.len() < before_len {
                            removed = true;
                            next_active = ids.first().cloned();
                            ev.template_ids = ids;
                            if let Some(ref na) = next_active {
                                ev.active_template_id = na.clone();
                            }
                            changed = true;
                        }
                    }
                }
                if changed {
                    Some(evs.clone())
                } else {
                    None
                }
            };
            if removed {
                history_lock.lock().await.remove(&template_id);
            }
            if let Some(evs_to_save) = evs_snapshot {
                let _ = tokio::task::spawn_blocking(move || {
                    EventConfig::save_all(&evs_to_save, EVENTS_FILE_PATH)
                })
                .await;
            }
            if let Some(na) = next_active {
                let cfg_snapshot = {
                    let mut cfg = config_lock.write().await;
                    cfg.active_template_id = na;
                    cfg.clone()
                };
                let _ = tokio::task::spawn_blocking(move || cfg_snapshot.save()).await;
            }
            let status_msg = if removed {
                "Template removed from event".to_string()
            } else {
                "At least one template is required for an event.".to_string()
            };
            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                0,
                Some(status_msg),
            )
            .await;
            Self::sync_event_templates_ui(&window_weak, &config_lock, &events_lock, &templates_lock)
                .await;
            let active_tmpl = config_lock.read().await.active_template_id.clone();
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_tmpl).await;
        });
    }

    /// Syncs the active Event's template list (with thumbnails) to Slint UI for IdleView & Template Editor.
    pub async fn sync_event_templates_ui(
        window_weak: &slint::Weak<AppWindow>,
        config_lock: &Arc<RwLock<AppConfig>>,
        events_lock: &Arc<RwLock<Vec<EventConfig>>>,
        templates_lock: &Arc<RwLock<Vec<TemplateConfig>>>,
    ) {
        let cfg = config_lock.read().await.clone();
        let evs = events_lock.read().await.clone();
        let tmpls = templates_lock.read().await.clone();

        let ev = evs
            .iter()
            .find(|e| e.id == cfg.active_event_id)
            .cloned()
            .or_else(|| evs.first().cloned());
        let Some(ev) = ev else { return };

        let ids = ev.effective_template_ids();
        let selected_tmpls: Vec<TemplateConfig> = ids
            .iter()
            .filter_map(|id| tmpls.iter().find(|t| &t.id == id).cloned())
            .collect();

        let rendered: Vec<(String, String, String, String, Vec<u8>, u32, u32)> =
            tokio::task::spawn_blocking(move || {
                selected_tmpls
                    .into_iter()
                    .map(|t| {
                        let (raw, w, h) = Self::render_template_preview_rgba(&t);
                        (
                            t.id.clone(),
                            TemplateConfig::normalize_base_name(&t.name),
                            t.effective_paper_size().to_string(),
                            t.effective_orientation().to_string(),
                            raw,
                            w,
                            h,
                        )
                    })
                    .collect()
            })
            .await
            .unwrap_or_default();

        let count = rendered.len() as i32;
        let win = window_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                let ui_items: Vec<EventTemplateItem> = rendered
                    .into_iter()
                    .map(|(id, name, paper, orient, raw, tw, th)| {
                        let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(tw, th);
                        if buf.make_mut_bytes().len() == raw.len() {
                            buf.make_mut_bytes().copy_from_slice(&raw);
                        }
                        EventTemplateItem {
                            id: id.into(),
                            name: name.into(),
                            paper_size: paper.into(),
                            orientation: orient.into(),
                            thumbnail: slint::Image::from_rgba8(buf),
                        }
                    })
                    .collect();
                w.set_event_templates(Rc::new(slint::VecModel::from(ui_items)).into());
                w.set_active_template_count(count);
            }
        });
    }

    pub fn refresh_template_editor(&self, selected_box: i32) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();
        tokio::spawn(async move {
            let active_id = config_lock.read().await.active_template_id.clone();
            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                selected_box.max(0) as usize,
                None,
            )
            .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    /// Opens native Windows file dialog to import a custom template image (PNG, JPG, JPEG, WEBP).
    pub fn handle_import_template_png(&self) {
        if self
            .is_importing_template
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate template import tap while import is active.");
            return;
        }

        let is_importing_flag = self.is_importing_template.clone();
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let events_lock = self.events.clone();
        let history_lock = self.template_history.clone();

        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_importing_template(true);
                }
            }
        });

        tokio::spawn(async move {
            let _guard = AdminBusyGuard {
                flag: is_importing_flag,
                window: window_weak.clone(),
                ui_flag: AdminUiFlag::ImportingTemplate,
            };

            let picked =
                Self::pick_image_file("Select Template Image (PNG / JPG / WEBP)").await;

            let Some(src_path) = picked else {
                return;
            };
            if !src_path.exists() {
                drop(_guard);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message("Selected template image was not found.".into());
                    }
                });
                return;
            }

            let ext = src_path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .filter(|s| matches!(s.as_str(), "png" | "jpg" | "jpeg" | "webp"))
                .unwrap_or_else(|| "png".to_string());
            let ts = chrono::Utc::now().timestamp();
            let dest_rel = format!("assets/templates/custom_{}.{}", ts, ext);

            // Copy & decode + auto-detect boxes in blocking thread pool
            let dest_clone = dest_rel.clone();
            let copy_and_detect = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                std::fs::copy(&src_path, &dest_clone)?;
                let decoded = image::ImageReader::open(&dest_clone)
                    .ok()
                    .and_then(|r| r.with_guessed_format().ok())
                    .and_then(|r| r.decode().ok());
                if let Some(img) = decoded {
                    let (orient, cw, ch) = if img.height() > img.width() {
                        ("Portrait".to_string(), 1200u32, 1800u32)
                    } else {
                        ("Landscape".to_string(), 1800u32, 1200u32)
                    };
                    let transparent_slots = Self::detect_transparent_photo_slots(&img, cw, ch);
                    let opaque_slots = if transparent_slots.is_none() {
                        Self::detect_opaque_frame_slots(&img, cw, ch)
                    } else {
                        None
                    };
                    Ok(Some((orient, cw, ch, transparent_slots, opaque_slots)))
                } else {
                    Ok(None)
                }
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Template import panicked: {}", e)));

            let detection = match copy_and_detect {
                Ok(det) => det,
                Err(e) => {
                    error!("Failed to copy/import template image: {:?}", e);
                    drop(_guard);
                    let msg = format!("Failed to import template image: {}", e);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_status_message(msg.into());
                        }
                    });
                    return;
                }
            };

            let (active_id, active_event_id, tmpls_path, evs_path) = {
                let cfg = config_lock.read().await;
                (
                    cfg.active_template_id.clone(),
                    cfg.active_event_id.clone(),
                    Self::templates_file_for(&cfg),
                    Self::events_file_for(&cfg),
                )
            };
            let mut import_status = "Template imported! Adjust Box 1 & tap Sync All.".to_string();
            let (before_tmpl_opt, after_tmpl_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_id) {
                    let before = tmpl.clone();
                    tmpl.overlay_png = dest_rel.clone();
                    if let Some((orient, cw, ch, transparent_slots, opaque_slots)) = detection {
                        let prev_orient = tmpl.effective_orientation().to_string();
                        tmpl.orientation = orient;
                        tmpl.canvas_width = cw;
                        tmpl.canvas_height = ch;
                        if let Some(detected) = transparent_slots {
                            let n = detected.len();
                            tmpl.slots = detected;
                            import_status = format!("Auto-detected {} photo boxes from PNG!", n);
                        } else if let Some(detected) = opaque_slots {
                            let n = detected.len();
                            tmpl.slots = detected;
                            import_status = format!("Auto-detected {} photo frames from image!", n);
                        } else if prev_orient != tmpl.orientation {
                            let paper = tmpl.effective_paper_size().to_string();
                            let (_, _, is_strip, preset) =
                                TemplateConfig::preset_slots(&paper, &tmpl.orientation);
                            tmpl.is_strip_2x6 = is_strip;
                            tmpl.slots = preset;
                        }
                    }
                    let after = tmpl.clone();
                    (Some(before), Some(after), Some(tmpls.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let Some(tmpls_to_save) = tmpls_snapshot {
                let path = tmpls_path;
                let _ = tokio::task::spawn_blocking(move || {
                    TemplateConfig::save_to_file(&tmpls_to_save, path)
                })
                .await;
            }

            // Sync event orientation if PNG changed it
            let (tmpl_orient, tmpl_paper) = after_tmpl_opt
                .as_ref()
                .map(|x| {
                    (
                        x.effective_orientation().to_string(),
                        x.effective_paper_size().to_string(),
                    )
                })
                .unwrap_or_default();
            let (before_ev_po, after_ev_po, evs_snapshot) = {
                let mut evs = events_lock.write().await;
                if let Some(ev) = evs.iter_mut().find(|e| e.id == active_event_id) {
                    let before_po = (ev.paper_size.clone(), ev.orientation.clone());
                    if !tmpl_orient.is_empty() {
                        ev.orientation = tmpl_orient;
                    }
                    if !tmpl_paper.is_empty() {
                        ev.paper_size = tmpl_paper;
                    }
                    let after_po = (ev.paper_size.clone(), ev.orientation.clone());
                    (Some(before_po), Some(after_po), Some(evs.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let Some(evs_to_save) = evs_snapshot {
                let path = evs_path;
                let _ = tokio::task::spawn_blocking(move || EventConfig::save_all(&evs_to_save, path))
                    .await;
            }

            if let (Some(before_tmpl), Some(after_tmpl)) = (before_tmpl_opt, after_tmpl_opt) {
                let snap = TemplateSnapshot {
                    template: before_tmpl,
                    event_paper_orient: before_ev_po,
                    selected_box: 0,
                    action_label: "Import template overlay".to_string(),
                };
                history_lock.lock().await.record_if_changed(
                    &active_id,
                    snap,
                    &after_tmpl,
                    after_ev_po.as_ref(),
                );
            }

            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                0,
                Some(import_status),
            )
            .await;
            Self::sync_event_templates_ui(&window_weak, &config_lock, &events_lock, &templates_lock)
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    pub fn handle_set_box_photo(&self, box_index: i32, photo_number: i32) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();

        tokio::spawn(async move {
            let (active_id, tmpls_path) = {
                let cfg = config_lock.read().await;
                (cfg.active_template_id.clone(), Self::templates_file_for(&cfg))
            };
            let b_idx = box_index.max(0) as usize;
            let p_num = photo_number.clamp(1, 3) as usize;

            let (before_opt, after_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_id) {
                    let before = tmpl.clone();
                    if let Some(slot) = tmpl.slots.get_mut(b_idx) {
                        slot.photo_number = p_num;
                    }
                    let after = tmpl.clone();
                    (Some(before), Some(after), Some(tmpls.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let (Some(before), Some(after), Some(tmpls_to_save)) =
                (before_opt, after_opt, tmpls_snapshot)
            {
                let snap = TemplateSnapshot {
                    template: before,
                    event_paper_orient: None,
                    selected_box: b_idx,
                    action_label: format!("Box {} -> Photo #{}", b_idx + 1, p_num),
                };
                if history_lock
                    .lock()
                    .await
                    .record_if_changed(&active_id, snap, &after, None)
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                    })
                    .await;
                }
            }

            Self::push_slots_only_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                b_idx,
                Some(format!("Box {} assigned to Photo #{}", b_idx + 1, p_num)),
            )
            .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    /// Canva-style 60fps magnetic snapping + smart guides + live gap measurements (runs in <5µs on UI thread).
    #[allow(clippy::too_many_arguments)]
    pub fn compute_snap_preview(
        slots: &[TemplateSlotItem],
        cw: i32,
        ch: i32,
        box_idx: i32,
        raw_x: i32,
        raw_y: i32,
        raw_w: i32,
        raw_h: i32,
        is_resize: bool,
        snap_enabled: bool,
    ) -> SnapGuideResult {
        const SNAP_T: i32 = 18; // ~6-8px on screen: smooth Canva magnetic hold & breakaway

        let mut sx = raw_x.clamp(0, (cw - raw_w).max(0));
        let mut sy = raw_y.clamp(0, (ch - raw_h).max(0));
        let mut sw = raw_w.clamp(100, cw - sx);
        let mut sh = raw_h.clamp(100, ch - sy);

        let mut has_v_guide = false;
        let mut v_guide_x = 0;
        let mut has_h_guide = false;
        let mut h_guide_y = 0;
        let mut size_snapped = false;

        let others: Vec<&TemplateSlotItem> = slots
            .iter()
            .filter(|s| s.box_index != box_idx)
            .collect();

        if snap_enabled {
            if !is_resize {
                // --- MOVE SNAPPING (X axis) ---
                let mut best_dx = SNAP_T + 1;
                let mut try_snap_x = |cand_x: i32, guide_x: i32| {
                    let d = (raw_x - cand_x).abs();
                    if d < best_dx {
                        best_dx = d;
                        sx = cand_x.clamp(0, (cw - sw).max(0));
                        has_v_guide = true;
                        v_guide_x = guide_x;
                    }
                };

                // Canvas center line (vertical split for 2x strip)
                try_snap_x(cw / 2 - sw / 2, cw / 2);
                try_snap_x(cw / 2, cw / 2);
                try_snap_x(cw / 2 - sw, cw / 2);

                for o in &others {
                    // Left-to-left, right-to-right, center-to-center, left-to-right, right-to-left
                    try_snap_x(o.x, o.x);
                    try_snap_x(o.x + o.width - sw, o.x + o.width);
                    try_snap_x(o.x + o.width / 2 - sw / 2, o.x + o.width / 2);
                    try_snap_x(o.x + o.width, o.x + o.width);
                    try_snap_x(o.x - sw, o.x);
                }

                // Equal horizontal gap snap
                let mut h_gaps: Vec<i32> = Vec::new();
                for i in 0..others.len() {
                    for j in 0..others.len() {
                        if i == j {
                            continue;
                        }
                        let a = others[i];
                        let b = others[j];
                        if (a.y - b.y).abs() < 80 {
                            let g = b.x - (a.x + a.width);
                            if (4..=220).contains(&g) {
                                h_gaps.push(g);
                            }
                        }
                    }
                }
                for o in &others {
                    if (o.y - sy).abs() < 120 {
                        for &g in &h_gaps {
                            let cand_r = o.x + o.width + g;
                            if (raw_x - cand_r).abs() < best_dx {
                                best_dx = (raw_x - cand_r).abs();
                                sx = cand_r.clamp(0, (cw - sw).max(0));
                                has_v_guide = true;
                                v_guide_x = sx;
                            }
                            let cand_l = o.x - sw - g;
                            if (raw_x - cand_l).abs() < best_dx {
                                best_dx = (raw_x - cand_l).abs();
                                sx = cand_l.clamp(0, (cw - sw).max(0));
                                has_v_guide = true;
                                v_guide_x = sx + sw;
                            }
                        }
                    }
                }

                // --- MOVE SNAPPING (Y axis) ---
                let mut best_dy = SNAP_T + 1;
                let mut try_snap_y = |cand_y: i32, guide_y: i32| {
                    let d = (raw_y - cand_y).abs();
                    if d < best_dy {
                        best_dy = d;
                        sy = cand_y.clamp(0, (ch - sh).max(0));
                        has_h_guide = true;
                        h_guide_y = guide_y;
                    }
                };

                // Canvas horizontal center
                try_snap_y(ch / 2 - sh / 2, ch / 2);

                for o in &others {
                    // Top-to-top, bottom-to-bottom, center-to-center, top-to-bottom, bottom-to-top
                    try_snap_y(o.y, o.y);
                    try_snap_y(o.y + o.height - sh, o.y + o.height);
                    try_snap_y(o.y + o.height / 2 - sh / 2, o.y + o.height / 2);
                    try_snap_y(o.y + o.height, o.y + o.height);
                    try_snap_y(o.y - sh, o.y);
                }

                // Equal vertical gap snap (e.g. Box 1->2 gap applied when dragging Box 3)
                let mut v_gaps: Vec<i32> = Vec::new();
                for i in 0..others.len() {
                    for j in 0..others.len() {
                        if i == j {
                            continue;
                        }
                        let a = others[i];
                        let b = others[j];
                        if (a.x - b.x).abs() < 80 {
                            let g = b.y - (a.y + a.height);
                            if (4..=220).contains(&g) {
                                v_gaps.push(g);
                            }
                        }
                    }
                }
                for o in &others {
                    if (o.x - sx).abs() < 120 {
                        for &g in &v_gaps {
                            let cand_b = o.y + o.height + g;
                            if (raw_y - cand_b).abs() < best_dy {
                                best_dy = (raw_y - cand_b).abs();
                                sy = cand_b.clamp(0, (ch - sh).max(0));
                                has_h_guide = true;
                                h_guide_y = sy;
                            }
                            let cand_t = o.y - sh - g;
                            if (raw_y - cand_t).abs() < best_dy {
                                best_dy = (raw_y - cand_t).abs();
                                sy = cand_t.clamp(0, (ch - sh).max(0));
                                has_h_guide = true;
                                h_guide_y = sy + sh;
                            }
                        }
                    }
                }
            } else {
                // --- RESIZE SNAPPING (Same W/H + Edge Alignment) ---
                let mut best_dw = SNAP_T + 1;
                for o in &others {
                    // Match another box's exact width
                    let dw_same = (raw_w - o.width).abs();
                    if dw_same < best_dw {
                        best_dw = dw_same;
                        sw = o.width.clamp(100, cw - sx);
                        size_snapped = true;
                        has_v_guide = true;
                        v_guide_x = sx + sw;
                    }
                    // Align right edge with another box's right edge
                    let edge_w = (o.x + o.width) - sx;
                    let dw_edge = (raw_w - edge_w).abs();
                    if edge_w >= 100 && dw_edge < best_dw {
                        best_dw = dw_edge;
                        sw = edge_w.clamp(100, cw - sx);
                        has_v_guide = true;
                        v_guide_x = o.x + o.width;
                    }
                }
                // Align right edge with canvas center
                let center_w = cw / 2 - sx;
                if center_w >= 100 && (raw_w - center_w).abs() < best_dw {
                    sw = center_w.clamp(100, cw - sx);
                    has_v_guide = true;
                    v_guide_x = cw / 2;
                }

                let mut best_dh = SNAP_T + 1;
                for o in &others {
                    // Match another box's exact height
                    let dh_same = (raw_h - o.height).abs();
                    if dh_same < best_dh {
                        best_dh = dh_same;
                        sh = o.height.clamp(100, ch - sy);
                        size_snapped = true;
                        has_h_guide = true;
                        h_guide_y = sy + sh;
                    }
                    // Align bottom edge with another box's bottom edge
                    let edge_h = (o.y + o.height) - sy;
                    let dh_edge = (raw_h - edge_h).abs();
                    if edge_h >= 100 && dh_edge < best_dh {
                        best_dh = dh_edge;
                        sh = edge_h.clamp(100, ch - sy);
                        has_h_guide = true;
                        h_guide_y = o.y + o.height;
                    }
                }
            }
        }

        // --- LIVE GAP MEASUREMENTS (always computed so user sees exact px between boxes) ---
        let mut has_v_gap = false;
        let mut v_gap_x = 0;
        let mut v_gap_y1 = 0;
        let mut v_gap_y2 = 0;
        let mut v_gap_px = i32::MAX;

        let mut has_h_gap = false;
        let mut h_gap_y = 0;
        let mut h_gap_x1 = 0;
        let mut h_gap_x2 = 0;
        let mut h_gap_px = i32::MAX;

        for o in &others {
            // Vertical gap (neighbor above or below with horizontal overlap)
            let ov_x1 = sx.max(o.x);
            let ov_x2 = (sx + sw).min(o.x + o.width);
            if ov_x2 > ov_x1 {
                if o.y + o.height <= sy {
                    let g = sy - (o.y + o.height);
                    if g <= 320 && g < v_gap_px {
                        v_gap_px = g;
                        has_v_gap = true;
                        v_gap_x = (ov_x1 + ov_x2) / 2;
                        v_gap_y1 = o.y + o.height;
                        v_gap_y2 = sy;
                    }
                } else if sy + sh <= o.y {
                    let g = o.y - (sy + sh);
                    if g <= 320 && g < v_gap_px {
                        v_gap_px = g;
                        has_v_gap = true;
                        v_gap_x = (ov_x1 + ov_x2) / 2;
                        v_gap_y1 = sy + sh;
                        v_gap_y2 = o.y;
                    }
                }
            }

            // Horizontal gap (neighbor left or right with vertical overlap)
            let ov_y1 = sy.max(o.y);
            let ov_y2 = (sy + sh).min(o.y + o.height);
            if ov_y2 > ov_y1 {
                if o.x + o.width <= sx {
                    let g = sx - (o.x + o.width);
                    if g <= 320 && g < h_gap_px {
                        h_gap_px = g;
                        has_h_gap = true;
                        h_gap_y = (ov_y1 + ov_y2) / 2;
                        h_gap_x1 = o.x + o.width;
                        h_gap_x2 = sx;
                    }
                } else if sx + sw <= o.x {
                    let g = o.x - (sx + sw);
                    if g <= 320 && g < h_gap_px {
                        h_gap_px = g;
                        has_h_gap = true;
                        h_gap_y = (ov_y1 + ov_y2) / 2;
                        h_gap_x1 = sx + sw;
                        h_gap_x2 = o.x;
                    }
                }
            }
        }

        if !has_v_gap {
            v_gap_px = 0;
        }
        if !has_h_gap {
            h_gap_px = 0;
        }

        SnapGuideResult {
            x: sx,
            y: sy,
            width: sw,
            height: sh,
            has_v_guide,
            v_guide_x,
            has_h_guide,
            h_guide_y,
            has_v_gap,
            v_gap_x,
            v_gap_y1,
            v_gap_y2,
            v_gap_px,
            has_h_gap,
            h_gap_y,
            h_gap_x1,
            h_gap_x2,
            h_gap_px,
            size_snapped,
        }
    }

    /// Persists dragged/resized or manually edited box coordinates instantly without re-rendering background.
    pub fn handle_update_box_rect(&self, box_index: i32, x: i32, y: i32, w: i32, h: i32) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();

        tokio::spawn(async move {
            let (active_id, tmpls_path) = {
                let cfg = config_lock.read().await;
                (cfg.active_template_id.clone(), Self::templates_file_for(&cfg))
            };
            let b_idx = box_index.max(0) as usize;

            let (before_opt, after_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_id) {
                    let before = tmpl.clone();
                    let cw = tmpl.canvas_width as i32;
                    let ch = tmpl.canvas_height as i32;
                    if let Some(slot) = tmpl.slots.get_mut(b_idx) {
                        let new_w = w.clamp(100, cw) as u32;
                        let new_h = h.clamp(100, ch) as u32;
                        let new_x = x.clamp(0, (cw - new_w as i32).max(0)) as u32;
                        let new_y = y.clamp(0, (ch - new_h as i32).max(0)) as u32;
                        slot.x = new_x;
                        slot.y = new_y;
                        slot.width = new_w;
                        slot.height = new_h;
                    }
                    let after = tmpl.clone();
                    (Some(before), Some(after), Some(tmpls.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let (Some(before), Some(after), Some(tmpls_to_save)) =
                (before_opt, after_opt, tmpls_snapshot)
            {
                let snap = TemplateSnapshot {
                    template: before,
                    event_paper_orient: None,
                    selected_box: b_idx,
                    action_label: format!("Adjust Box {}", b_idx + 1),
                };
                if history_lock
                    .lock()
                    .await
                    .record_if_changed(&active_id, snap, &after, None)
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                    })
                    .await;
                }
            }

            Self::push_slots_only_to_ui(&window_weak, &config_lock, &templates_lock, b_idx, None)
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    /// Automatically detects transparent cutout windows in an uploaded PNG template (in <10ms).
    /// Returns `Some(slots)` if 1..=8 clean rectangular photo cutouts are found, otherwise `None`.
    fn detect_transparent_photo_slots(
        img: &image::DynamicImage,
        canvas_w: u32,
        canvas_h: u32,
    ) -> Option<Vec<crate::models::template_model::SlotCoordinate>> {
        let rgba = img.to_rgba8();
        let (iw, ih) = rgba.dimensions();
        if iw < 40 || ih < 40 {
            return None;
        }

        let step = (iw.max(ih) / 300).max(1) as usize;
        let gw = (iw as usize + step - 1) / step;
        let gh = (ih as usize + step - 1) / step;
        let mut mask = vec![false; gw * gh];
        let mut transparent_count = 0usize;

        for gy in 0..gh {
            let py = ((gy * step) as u32).min(ih - 1);
            for gx in 0..gw {
                let px = ((gx * step) as u32).min(iw - 1);
                if rgba.get_pixel(px, py)[3] < 128 {
                    mask[gy * gw + gx] = true;
                    transparent_count += 1;
                }
            }
        }

        let total_cells = gw * gh;
        if transparent_count < total_cells / 40 || transparent_count > (total_cells * 85) / 100 {
            return None;
        }

        let mut visited = vec![false; total_cells];
        let mut queue = std::collections::VecDeque::new();
        let mut rects: Vec<(u32, u32, u32, u32)> = Vec::new();
        let min_box_area = (total_cells as f64 * 0.03) as usize;
        let max_box_area = (total_cells as f64 * 0.80) as usize;

        for sy in 0..gh {
            for sx in 0..gw {
                let start = sy * gw + sx;
                if !mask[start] || visited[start] {
                    continue;
                }
                visited[start] = true;
                queue.clear();
                queue.push_back((sx, sy));

                let mut min_x = sx;
                let mut max_x = sx;
                let mut min_y = sy;
                let mut max_y = sy;
                let mut cells = 0usize;

                while let Some((cx, cy)) = queue.pop_front() {
                    cells += 1;
                    min_x = min_x.min(cx);
                    max_x = max_x.max(cx);
                    min_y = min_y.min(cy);
                    max_y = max_y.max(cy);

                    let neighbors = [
                        (cx.wrapping_sub(1), cy),
                        (cx + 1, cy),
                        (cx, cy.wrapping_sub(1)),
                        (cx, cy + 1),
                    ];
                    for (nx, ny) in neighbors {
                        if nx < gw && ny < gh {
                            let ni = ny * gw + nx;
                            if mask[ni] && !visited[ni] {
                                visited[ni] = true;
                                queue.push_back((nx, ny));
                            }
                        }
                    }
                }

                let bw = max_x - min_x + 1;
                let bh = max_y - min_y + 1;
                let bbox_area = bw * bh;
                if bbox_area < min_box_area || bbox_area > max_box_area {
                    continue;
                }
                let fill_ratio = cells as f64 / bbox_area as f64;
                let aspect = bw as f64 / bh as f64;
                if fill_ratio < 0.55 || !(0.30..=3.50).contains(&aspect) {
                    continue;
                }

                // Map downsampled bounding box to canvas coordinates with +2px bleed under frame
                let x_f = ((min_x * step) as f64 / iw as f64) * canvas_w as f64;
                let y_f = ((min_y * step) as f64 / ih as f64) * canvas_h as f64;
                let w_f = (((bw * step) as f64) / iw as f64) * canvas_w as f64;
                let h_f = (((bh * step) as f64) / ih as f64) * canvas_h as f64;

                let x = (x_f.round() as i32 - 2).max(0) as u32;
                let y = (y_f.round() as i32 - 2).max(0) as u32;
                let w = ((w_f.round() as u32) + 4).min(canvas_w.saturating_sub(x)).max(100);
                let h = ((h_f.round() as u32) + 4).min(canvas_h.saturating_sub(y)).max(100);
                rects.push((x, y, w, h));
            }
        }

        if rects.is_empty() || rects.len() > 8 {
            return None;
        }

        // Smart sorting: if Portrait 2-column layout (e.g. 2x3 strip), sort left column top-to-bottom then right column top-to-bottom
        let half_w = canvas_w / 2;
        let has_left = rects.iter().any(|r| r.0 + r.2 / 2 < half_w);
        let has_right = rects.iter().any(|r| r.0 + r.2 / 2 >= half_w);

        if canvas_h >= canvas_w && rects.len() >= 4 && has_left && has_right {
            rects.sort_by_key(|r| {
                let col = if r.0 + r.2 / 2 < half_w { 0u32 } else { 1u32 };
                (col, r.1)
            });
        } else {
            let row_tol = (rects.iter().map(|r| r.3).min().unwrap_or(100) / 2).max(40);
            rects.sort_by_key(|r| (r.1 / row_tol, r.0));
        }

        let slots = rects
            .into_iter()
            .enumerate()
            .map(|(i, (x, y, width, height))| crate::models::template_model::SlotCoordinate {
                index: i,
                x,
                y,
                width,
                height,
                photo_number: (i % 3) + 1,
            })
            .collect();

        Some(slots)
    }

    /// Fallback auto-detector for opaque JPG / flat PNG templates with bordered rectangular photo frames.
    /// Uses block-level color-variance walls so even 1px borders on high-res JPGs stay solid, then
    /// extracts enclosed high-rectangularity interior boxes (rejecting page background & logos).
    fn detect_opaque_frame_slots(
        img: &image::DynamicImage,
        canvas_w: u32,
        canvas_h: u32,
    ) -> Option<Vec<crate::models::template_model::SlotCoordinate>> {
        let rgb = img.to_rgb8();
        let (iw, ih) = rgb.dimensions();
        if iw < 80 || ih < 80 {
            return None;
        }

        let step = (iw.max(ih) / 300).max(1) as usize;
        let gw = (iw as usize) / step;
        let gh = (ih as usize) / step;
        if gw < 20 || gh < 20 {
            return None;
        }

        let total_cells = gw * gh;
        let mut is_flat = vec![false; total_cells];
        let mut avg_rgb = vec![[0u8; 3]; total_cells];

        for gy in 0..gh {
            let py0 = (gy * step) as u32;
            let py1 = ((gy + 1) * step).min(ih as usize) as u32;
            for gx in 0..gw {
                let px0 = (gx * step) as u32;
                let px1 = ((gx + 1) * step).min(iw as usize) as u32;

                let mut min_r = 255u8;
                let mut max_r = 0u8;
                let mut min_g = 255u8;
                let mut max_g = 0u8;
                let mut min_b = 255u8;
                let mut max_b = 0u8;
                let mut sum_r = 0u32;
                let mut sum_g = 0u32;
                let mut sum_b = 0u32;
                let mut cnt = 0u32;

                for py in py0..py1 {
                    for px in px0..px1 {
                        let p = rgb.get_pixel(px, py);
                        min_r = min_r.min(p[0]);
                        max_r = max_r.max(p[0]);
                        min_g = min_g.min(p[1]);
                        max_g = max_g.max(p[1]);
                        min_b = min_b.min(p[2]);
                        max_b = max_b.max(p[2]);
                        sum_r += p[0] as u32;
                        sum_g += p[1] as u32;
                        sum_b += p[2] as u32;
                        cnt += 1;
                    }
                }

                let idx = gy * gw + gx;
                if cnt > 0 {
                    avg_rgb[idx] = [
                        (sum_r / cnt) as u8,
                        (sum_g / cnt) as u8,
                        (sum_b / cnt) as u8,
                    ];
                    let spread = (max_r - min_r) as i32
                        + (max_g - min_g) as i32
                        + (max_b - min_b) as i32;
                    // Smooth interior cell (tolerates mild JPEG artifacts, blocks any border line)
                    if spread <= 36 {
                        is_flat[idx] = true;
                    }
                }
            }
        }

        let mut visited = vec![false; total_cells];
        let mut queue = std::collections::VecDeque::new();
        let mut rects: Vec<(u32, u32, u32, u32)> = Vec::new();
        let min_box_area = (total_cells as f64 * 0.03) as usize;
        let max_box_area = (total_cells as f64 * 0.48) as usize;

        for sy in 1..(gh - 1) {
            for sx in 1..(gw - 1) {
                let start = sy * gw + sx;
                if !is_flat[start] || visited[start] {
                    continue;
                }
                let seed_col = avg_rgb[start];
                visited[start] = true;
                queue.clear();
                queue.push_back((sx, sy));

                let mut min_x = sx;
                let mut max_x = sx;
                let mut min_y = sy;
                let mut max_y = sy;
                let mut cells = 0usize;
                let mut touches_outer_edge = false;

                while let Some((cx, cy)) = queue.pop_front() {
                    cells += 1;
                    min_x = min_x.min(cx);
                    max_x = max_x.max(cx);
                    min_y = min_y.min(cy);
                    max_y = max_y.max(cy);
                    if cx == 0 || cy == 0 || cx + 1 == gw || cy + 1 == gh {
                        touches_outer_edge = true;
                    }

                    let neighbors = [
                        (cx.wrapping_sub(1), cy),
                        (cx + 1, cy),
                        (cx, cy.wrapping_sub(1)),
                        (cx, cy + 1),
                    ];
                    for (nx, ny) in neighbors {
                        if nx < gw && ny < gh {
                            let ni = ny * gw + nx;
                            if is_flat[ni] && !visited[ni] {
                                let nc = avg_rgb[ni];
                                let dist = (nc[0] as i32 - seed_col[0] as i32).abs()
                                    + (nc[1] as i32 - seed_col[1] as i32).abs()
                                    + (nc[2] as i32 - seed_col[2] as i32).abs();
                                if dist <= 24 {
                                    visited[ni] = true;
                                    queue.push_back((nx, ny));
                                }
                            }
                        }
                    }
                }

                // Reject page background that touches the outer canvas edge
                if touches_outer_edge {
                    continue;
                }

                let bw = max_x - min_x + 1;
                let bh = max_y - min_y + 1;
                let bbox_area = bw * bh;
                if bbox_area < min_box_area || bbox_area > max_box_area {
                    continue;
                }

                let fill_ratio = cells as f64 / bbox_area as f64;
                let aspect = bw as f64 / bh as f64;
                // Enclosed photo frames are crisp rectangles (very high fill ratio)
                if fill_ratio < 0.85 || !(0.35..=3.20).contains(&aspect) {
                    continue;
                }

                let pad = (step as f64 / 2.0) / iw as f64 * canvas_w as f64;
                let x_f = ((min_x * step) as f64 / iw as f64) * canvas_w as f64 - pad;
                let y_f = ((min_y * step) as f64 / ih as f64) * canvas_h as f64 - pad;
                let w_f = (((bw * step) as f64) / iw as f64) * canvas_w as f64 + pad * 2.0;
                let h_f = (((bh * step) as f64) / ih as f64) * canvas_h as f64 + pad * 2.0;

                let x = (x_f.round() as i32).max(0) as u32;
                let y = (y_f.round() as i32).max(0) as u32;
                let w = (w_f.round() as u32).min(canvas_w.saturating_sub(x)).max(100);
                let h = (h_f.round() as u32).min(canvas_h.saturating_sub(y)).max(100);
                rects.push((x, y, w, h));
            }
        }

        if rects.is_empty() || rects.len() > 8 {
            return None;
        }

        let half_w = canvas_w / 2;
        let has_left = rects.iter().any(|r| r.0 + r.2 / 2 < half_w);
        let has_right = rects.iter().any(|r| r.0 + r.2 / 2 >= half_w);

        if canvas_h >= canvas_w && rects.len() >= 4 && has_left && has_right {
            rects.sort_by_key(|r| {
                let col = if r.0 + r.2 / 2 < half_w { 0u32 } else { 1u32 };
                (col, r.1)
            });
        } else {
            let row_tol = (rects.iter().map(|r| r.3).min().unwrap_or(100) / 2).max(40);
            rects.sort_by_key(|r| (r.1 / row_tol, r.0));
        }

        let slots = rects
            .into_iter()
            .enumerate()
            .map(|(i, (x, y, width, height))| crate::models::template_model::SlotCoordinate {
                index: i,
                x,
                y,
                width,
                height,
                photo_number: (i % 3) + 1,
            })
            .collect();

        Some(slots)
    }

    /// Syncs all boxes to match Box 1's exact size & alignment, and mirrors Box 4–6 to the right half in 2x Set mode.
    pub fn handle_sync_boxes_from_first(&self) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();

        tokio::spawn(async move {
            let (active_id, tmpls_path) = {
                let cfg = config_lock.read().await;
                (cfg.active_template_id.clone(), Self::templates_file_for(&cfg))
            };
            let mut msg = "Synced all boxes to match Box 1!".to_string();

            let (before_opt, after_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_id) {
                    if !tmpl.slots.is_empty() {
                        let before = tmpl.clone();
                        let cw = tmpl.canvas_width;
                        let ch = tmpl.canvas_height;
                        let b0 = tmpl.slots[0].clone();
                        let count = tmpl.slots.len();

                        let is_horizontal_row =
                            cw > ch && count <= 3 && b0.width * 2 < cw && tmpl.slots.get(1).map(|s| s.x > b0.x + b0.width / 2).unwrap_or(false);

                        if is_horizontal_row {
                            let gap_x = tmpl
                                .slots
                                .get(1)
                                .and_then(|s| s.x.checked_sub(b0.x + b0.width))
                                .filter(|&g| (4..=120).contains(&g))
                                .unwrap_or(24);
                            for i in 1..count {
                                let nx = (b0.x + (i as u32) * (b0.width + gap_x))
                                    .min(cw.saturating_sub(b0.width));
                                tmpl.slots[i].x = nx;
                                tmpl.slots[i].y = b0.y;
                                tmpl.slots[i].width = b0.width;
                                tmpl.slots[i].height = b0.height;
                            }
                        } else {
                            // Vertical stack (Portrait 3-pose or 2x6 dual strip)
                            let gap_y = tmpl
                                .slots
                                .get(1)
                                .and_then(|s| s.y.checked_sub(b0.y + b0.height))
                                .filter(|&g| (4..=120).contains(&g))
                                .unwrap_or(20);
                            let left_count = count.min(3);
                            for i in 1..left_count {
                                let ny = (b0.y + (i as u32) * (b0.height + gap_y))
                                    .min(ch.saturating_sub(b0.height));
                                tmpl.slots[i].x = b0.x;
                                tmpl.slots[i].y = ny;
                                tmpl.slots[i].width = b0.width;
                                tmpl.slots[i].height = b0.height;
                            }

                            // Mirror right strip (Boxes 4–6) cleanly to the opposite half
                            if count > 3 {
                                let x_right = (b0.x + cw / 2).min(cw.saturating_sub(b0.width));
                                for i in 0..(count - 3).min(3) {
                                    let src = tmpl.slots[i].clone();
                                    let dst = &mut tmpl.slots[3 + i];
                                    dst.x = x_right;
                                    dst.y = src.y;
                                    dst.width = src.width;
                                    dst.height = src.height;
                                    dst.photo_number = src.effective_photo_number();
                                }
                                msg = "Synced all 6 boxes & mirrored right strip!".to_string();
                            }
                        }
                        let after = tmpl.clone();
                        (Some(before), Some(after), Some(tmpls.clone()))
                    } else {
                        (None, None, None)
                    }
                } else {
                    (None, None, None)
                }
            };
            if let (Some(before), Some(after), Some(tmpls_to_save)) =
                (before_opt, after_opt, tmpls_snapshot)
            {
                let snap = TemplateSnapshot {
                    template: before,
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: "Sync All boxes".to_string(),
                };
                if history_lock
                    .lock()
                    .await
                    .record_if_changed(&active_id, snap, &after, None)
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                    })
                    .await;
                }
            }

            Self::push_slots_only_to_ui(&window_weak, &config_lock, &templates_lock, 0, Some(msg))
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    /// Duplicates Boxes 1–3 onto the opposite half of the canvas (creating a 2x set of 6 boxes).
    pub fn handle_duplicate_box_set(&self) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();

        tokio::spawn(async move {
            let (active_id, tmpls_path) = {
                let cfg = config_lock.read().await;
                (cfg.active_template_id.clone(), Self::templates_file_for(&cfg))
            };
            let mut msg = "Duplicated set (2x6 boxes)".to_string();
            let mut label = "2x Set (6 boxes)";

            let (before_opt, after_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_id) {
                    let before = tmpl.clone();
                    if tmpl.slots.len() > 3 {
                        tmpl.slots.truncate(3);
                        msg = "Removed duplicate set (back to 3 boxes)".to_string();
                        label = "1x Set (3 boxes)";
                    } else {
                        let cw = tmpl.canvas_width;
                        let ch = tmpl.canvas_height;
                        let base: Vec<_> = tmpl.slots.iter().take(3).cloned().collect();
                        for (offset_i, b) in base.into_iter().enumerate() {
                            let mut clone = b.clone();
                            clone.index = 3 + offset_i;
                            clone.photo_number = b.effective_photo_number();
                            if ch >= cw {
                                clone.x = (b.x + cw / 2).min(cw.saturating_sub(b.width));
                            } else {
                                clone.y = (b.y + ch / 2).min(ch.saturating_sub(b.height));
                            }
                            tmpl.slots.push(clone);
                        }
                    }
                    let after = tmpl.clone();
                    (Some(before), Some(after), Some(tmpls.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let (Some(before), Some(after), Some(tmpls_to_save)) =
                (before_opt, after_opt, tmpls_snapshot)
            {
                let snap = TemplateSnapshot {
                    template: before,
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: label.to_string(),
                };
                if history_lock
                    .lock()
                    .await
                    .record_if_changed(&active_id, snap, &after, None)
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                    })
                    .await;
                }
            }

            Self::push_slots_only_to_ui(&window_weak, &config_lock, &templates_lock, 0, Some(msg))
                .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    async fn push_slots_only_to_ui(
        window_weak: &slint::Weak<AppWindow>,
        config_lock: &Arc<RwLock<AppConfig>>,
        templates_lock: &Arc<RwLock<Vec<TemplateConfig>>>,
        selected_box: usize,
        status_msg: Option<String>,
    ) {
        let active_id = config_lock.read().await.active_template_id.clone();
        let tmpl = {
            let tmpls = templates_lock.read().await;
            tmpls.iter().find(|t| t.id == active_id).cloned()
        };
        let Some(tmpl) = tmpl else { return };
        let slot_items: Vec<TemplateSlotItem> = tmpl
            .slots
            .iter()
            .enumerate()
            .map(|(i, s)| TemplateSlotItem {
                box_index: i as i32,
                photo_number: s.effective_photo_number() as i32,
                x: s.x as i32,
                y: s.y as i32,
                width: s.width as i32,
                height: s.height as i32,
            })
            .collect();
        let win = window_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                w.set_template_slots(Rc::new(slint::VecModel::from(slot_items)).into());
                w.set_selected_template_box(selected_box as i32);
                if let Some(m) = status_msg {
                    w.set_status_message(m.into());
                }
            }
        });
    }

    pub fn handle_reset_template_preset(&self) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();

        tokio::spawn(async move {
            let (active_id, tmpls_path) = {
                let cfg = config_lock.read().await;
                (cfg.active_template_id.clone(), Self::templates_file_for(&cfg))
            };
            let (before_opt, after_opt, tmpls_snapshot) = {
                let mut tmpls = templates_lock.write().await;
                if let Some(tmpl) = tmpls.iter_mut().find(|t| t.id == active_id) {
                    let before = tmpl.clone();
                    let paper = tmpl.effective_paper_size().to_string();
                    let orient = tmpl.effective_orientation().to_string();
                    let (cw, ch, is_strip, slots) = TemplateConfig::preset_slots(&paper, &orient);
                    tmpl.canvas_width = cw;
                    tmpl.canvas_height = ch;
                    tmpl.is_strip_2x6 = is_strip;
                    tmpl.slots = slots;
                    let after = tmpl.clone();
                    (Some(before), Some(after), Some(tmpls.clone()))
                } else {
                    (None, None, None)
                }
            };
            if let (Some(before), Some(after), Some(tmpls_to_save)) =
                (before_opt, after_opt, tmpls_snapshot)
            {
                let snap = TemplateSnapshot {
                    template: before,
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: "Reset preset grid".to_string(),
                };
                if history_lock
                    .lock()
                    .await
                    .record_if_changed(&active_id, snap, &after, None)
                {
                    let _ = tokio::task::spawn_blocking(move || {
                        TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                    })
                    .await;
                }
            }

            Self::push_template_editor_to_ui(
                &window_weak,
                &config_lock,
                &templates_lock,
                0,
                Some("Reset boxes to preset grid".to_string()),
            )
            .await;
            Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
        });
    }

    async fn push_template_editor_to_ui(
        window_weak: &slint::Weak<AppWindow>,
        config_lock: &Arc<RwLock<AppConfig>>,
        templates_lock: &Arc<RwLock<Vec<TemplateConfig>>>,
        selected_box: usize,
        status_msg: Option<String>,
    ) {
        let active_id = config_lock.read().await.active_template_id.clone();
        let tmpl = {
            let tmpls = templates_lock.read().await;
            tmpls
                .iter()
                .find(|t| t.id == active_id)
                .cloned()
                .or_else(|| tmpls.first().cloned())
        };
        let Some(tmpl) = tmpl else { return };

        let paper = tmpl.effective_paper_size().to_string();
        let orient = tmpl.effective_orientation().to_string();
        let base_name = TemplateConfig::normalize_base_name(&tmpl.name);
        let display_name = tmpl.display_name_with_type();
        let overlay_name = Path::new(&tmpl.overlay_png)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "None".to_string());

        let slot_items: Vec<TemplateSlotItem> = tmpl
            .slots
            .iter()
            .enumerate()
            .map(|(i, s)| TemplateSlotItem {
                box_index: i as i32,
                photo_number: s.effective_photo_number() as i32,
                x: s.x as i32,
                y: s.y as i32,
                width: s.width as i32,
                height: s.height as i32,
            })
            .collect();

        let tmpl_for_render = tmpl.clone();
        let preview_res = tokio::task::spawn_blocking(move || {
            Self::render_template_preview_rgba(&tmpl_for_render)
        })
        .await
        .ok();

        let cw_i32 = tmpl.canvas_width as i32;
        let ch_i32 = tmpl.canvas_height as i32;
        let win = window_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                w.set_active_template_id(tmpl.id.into());
                w.set_active_paper_size(paper.into());
                w.set_active_orientation(orient.into());
                w.set_active_template_name(display_name.into());
                w.set_edit_template_name_text(base_name.into());
                w.set_active_template_overlay(overlay_name.into());
                w.set_template_canvas_width(cw_i32);
                w.set_template_canvas_height(ch_i32);
                w.set_template_slots(Rc::new(slint::VecModel::from(slot_items)).into());
                w.set_selected_template_box(selected_box as i32);
                if let Some((raw, pw, ph)) = preview_res {
                    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(pw, ph);
                    if buf.make_mut_bytes().len() == raw.len() {
                        buf.make_mut_bytes().copy_from_slice(&raw);
                        w.set_template_preview_image(slint::Image::from_rgba8(buf));
                    }
                }
                if let Some(msg) = status_msg {
                    w.set_status_message(msg.into());
                }
            }
        });
    }

    /// Cuts transparent photo holes inside each box of the active template image while preserving borders/decorations.
    pub fn handle_cut_template_holes(&self) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let history_lock = self.template_history.clone();

        tokio::spawn(async move {
            let (active_id, tmpls_path, out_dir) = {
                let cfg = config_lock.read().await;
                let tpath = Self::templates_file_for(&cfg);
                let dir = tpath
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("assets/templates"));
                (cfg.active_template_id.clone(), tpath, dir)
            };

            let tmpl_opt = {
                let tmpls = templates_lock.read().await;
                tmpls.iter().find(|t| t.id == active_id).cloned()
            };
            let Some(tmpl) = tmpl_opt else { return };

            let overlay_path = PathBuf::from(&tmpl.overlay_png);
            if tmpl.overlay_png.trim().is_empty() || !overlay_path.exists() {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message("Upload a template image first before cutting holes.".into());
                    }
                });
                return;
            }
            if tmpl.slots.is_empty() {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message("No photo boxes to cut.".into());
                    }
                });
                return;
            }

            let tmpl_for_cut = tmpl.clone();
            let ts = chrono::Utc::now().timestamp_millis();
            let dest_path = out_dir.join(format!("cut_{}.png", ts));
            let dest_for_bg = dest_path.clone();

            let cut_res = tokio::task::spawn_blocking(move || -> anyhow::Result<usize> {
                let img = image::ImageReader::open(&overlay_path)?
                    .with_guessed_format()?
                    .decode()?
                    .to_rgba8();
                let (cut_img, cut_px) = Self::cut_frame_holes_rgba(&img, &tmpl_for_cut);
                if cut_px < 100 {
                    return Ok(0);
                }
                if let Some(parent) = dest_for_bg.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                cut_img.save_with_format(&dest_for_bg, image::ImageFormat::Png)?;
                Ok(cut_px)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Cut holes task panicked: {}", e)));

            match cut_res {
                Ok(0) => {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_status_message(
                                "Boxes are already transparent or no solid interior detected.".into(),
                            );
                        }
                    });
                }
                Ok(_) => {
                    let dest_rel = dest_path.to_string_lossy().replace('\\', "/");
                    let (before_opt, after_opt, tmpls_snapshot) = {
                        let mut tmpls = templates_lock.write().await;
                        if let Some(t) = tmpls.iter_mut().find(|t| t.id == active_id) {
                            let before = t.clone();
                            t.overlay_png = dest_rel;
                            let after = t.clone();
                            (Some(before), Some(after), Some(tmpls.clone()))
                        } else {
                            (None, None, None)
                        }
                    };
                    if let (Some(before), Some(after), Some(tmpls_to_save)) =
                        (before_opt, after_opt, tmpls_snapshot)
                    {
                        let snap = TemplateSnapshot {
                            template: before,
                            event_paper_orient: None,
                            selected_box: 0,
                            action_label: "Cut frame holes".to_string(),
                        };
                        if history_lock
                            .lock()
                            .await
                            .record_if_changed(&active_id, snap, &after, None)
                        {
                            let _ = tokio::task::spawn_blocking(move || {
                                TemplateConfig::save_to_file(&tmpls_to_save, tmpls_path)
                            })
                            .await;
                        }
                    }

                    Self::push_template_editor_to_ui(
                        &window_weak,
                        &config_lock,
                        &templates_lock,
                        0,
                        Some("Cut transparent holes inside boxes! Use Undo to revert.".into()),
                    )
                    .await;
                    Self::sync_event_templates_ui(
                        &window_weak,
                        &config_lock,
                        &events_lock,
                        &templates_lock,
                    )
                    .await;
                    Self::push_undo_redo_counts_ui(&window_weak, &history_lock, &active_id).await;
                }
                Err(e) => {
                    error!("Failed to cut template frame holes: {:?}", e);
                    let msg = format!("Cut holes failed: {}", e);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_status_message(msg.into());
                        }
                    });
                }
            }
        });
    }

    /// Adaptive per-slot flood-fill cutout: samples each box's interior color/texture spread and
    /// cuts transparent holes strictly bounded inside each box while preserving borders, flowers & ribbons.
    fn cut_frame_holes_rgba(
        img: &image::RgbaImage,
        template: &TemplateConfig,
    ) -> (image::RgbaImage, usize) {
        let (iw, ih) = img.dimensions();
        if iw < 16 || ih < 16 {
            return (img.clone(), 0);
        }
        let cw = template.canvas_width.max(1) as f32;
        let ch = template.canvas_height.max(1) as f32;
        let iw_us = iw as usize;
        let ih_us = ih as usize;
        let mut cut_mask = vec![false; iw_us * ih_us];
        let mut total_cut = 0usize;

        for slot in &template.slots {
            let bx0 = ((slot.x as f32 / cw) * iw as f32).floor().max(0.0) as usize;
            let by0 = ((slot.y as f32 / ch) * ih as f32).floor().max(0.0) as usize;
            let bx1 = (((slot.x + slot.width) as f32 / cw) * iw as f32)
                .ceil()
                .min(iw as f32) as usize;
            let by1 = (((slot.y + slot.height) as f32 / ch) * ih as f32)
                .ceil()
                .min(ih as f32) as usize;
            if bx1 <= bx0 + 8 || by1 <= by0 + 8 {
                continue;
            }
            let bw = bx1 - bx0;
            let bh = by1 - by0;

            // Sample central 40% patch to determine mean interior color & natural texture variance
            let sx0 = bx0 + bw * 3 / 10;
            let sx1 = (bx0 + bw * 7 / 10).max(sx0 + 1);
            let sy0 = by0 + bh * 3 / 10;
            let sy1 = (by0 + bh * 7 / 10).max(sy0 + 1);
            let mut sum_r = 0u64;
            let mut sum_g = 0u64;
            let mut sum_b = 0u64;
            let mut sample_rgb: Vec<[f32; 3]> = Vec::new();
            let mut y = sy0;
            while y < sy1 {
                let mut x = sx0;
                while x < sx1 {
                    let p = img.get_pixel(x as u32, y as u32);
                    if p[3] >= 200 {
                        sum_r += p[0] as u64;
                        sum_g += p[1] as u64;
                        sum_b += p[2] as u64;
                        sample_rgb.push([p[0] as f32, p[1] as f32, p[2] as f32]);
                    }
                    x += 2;
                }
                y += 2;
            }
            if sample_rgb.is_empty() {
                continue;
            }
            let n = sample_rgb.len() as f32;
            let mr = sum_r as f32 / n;
            let mg = sum_g as f32 / n;
            let mb = sum_b as f32 / n;

            let mut dists: Vec<f32> = sample_rgb
                .iter()
                .map(|c| {
                    let dr = c[0] - mr;
                    let dg = c[1] - mg;
                    let db = c[2] - mb;
                    (dr * dr + dg * dg + db * db).sqrt()
                })
                .collect();
            dists.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let p95 = dists[(dists.len() * 95 / 100).min(dists.len() - 1)];
            let tol = (p95 * 1.85 + 20.0).clamp(28.0, 74.0);
            let tol_sq = tol * tol;

            let matches_interior = |px: usize, py: usize| -> bool {
                let p = img.get_pixel(px as u32, py as u32);
                if p[3] < 200 {
                    return true;
                }
                let dr = p[0] as f32 - mr;
                let dg = p[1] as f32 - mg;
                let db = p[2] as f32 - mb;
                (dr * dr + dg * dg + db * db) <= tol_sq
            };

            // 4-connected BFS flood-fill from 3x3 center seeds, clamped strictly inside box bounds
            let mut local_cut = vec![false; bw * bh];
            let mut queue = std::collections::VecDeque::new();
            for gy in [4usize, 5, 6] {
                for gx in [4usize, 5, 6] {
                    let sx = bx0 + bw * gx / 10;
                    let sy = by0 + bh * gy / 10;
                    let li = (sy - by0) * bw + (sx - bx0);
                    if !local_cut[li] && matches_interior(sx, sy) {
                        local_cut[li] = true;
                        queue.push_back((sx, sy));
                    }
                }
            }

            while let Some((cx, cy)) = queue.pop_front() {
                if cx > bx0 {
                    let nx = cx - 1;
                    let li = (cy - by0) * bw + (nx - bx0);
                    if !local_cut[li] && matches_interior(nx, cy) {
                        local_cut[li] = true;
                        queue.push_back((nx, cy));
                    }
                }
                if cx + 1 < bx1 {
                    let nx = cx + 1;
                    let li = (cy - by0) * bw + (nx - bx0);
                    if !local_cut[li] && matches_interior(nx, cy) {
                        local_cut[li] = true;
                        queue.push_back((nx, cy));
                    }
                }
                if cy > by0 {
                    let ny = cy - 1;
                    let li = (ny - by0) * bw + (cx - bx0);
                    if !local_cut[li] && matches_interior(cx, ny) {
                        local_cut[li] = true;
                        queue.push_back((cx, ny));
                    }
                }
                if cy + 1 < by1 {
                    let ny = cy + 1;
                    let li = (ny - by0) * bw + (cx - bx0);
                    if !local_cut[li] && matches_interior(cx, ny) {
                        local_cut[li] = true;
                        queue.push_back((cx, ny));
                    }
                }
            }

            // Fill tiny isolated interior specks (<= 180px) that do not touch the box boundary
            let mut visited_island = vec![false; bw * bh];
            for ly in 1..(bh.saturating_sub(1)) {
                for lx in 1..(bw.saturating_sub(1)) {
                    let start = ly * bw + lx;
                    if local_cut[start] || visited_island[start] {
                        continue;
                    }
                    visited_island[start] = true;
                    let mut comp = vec![(lx, ly)];
                    let mut touches_edge = false;
                    let mut head = 0usize;
                    while head < comp.len() {
                        let (ix, iy) = comp[head];
                        head += 1;
                        if ix == 0 || iy == 0 || ix + 1 == bw || iy + 1 == bh {
                            touches_edge = true;
                        }
                        for (nx, ny) in [
                            (ix.wrapping_sub(1), iy),
                            (ix + 1, iy),
                            (ix, iy.wrapping_sub(1)),
                            (ix, iy + 1),
                        ] {
                            if nx < bw && ny < bh {
                                let ni = ny * bw + nx;
                                if !local_cut[ni] && !visited_island[ni] {
                                    visited_island[ni] = true;
                                    comp.push((nx, ny));
                                }
                            }
                        }
                    }
                    if !touches_edge && comp.len() <= 180 {
                        for (ix, iy) in comp {
                            local_cut[iy * bw + ix] = true;
                        }
                    }
                }
            }

            for ly in 0..bh {
                for lx in 0..bw {
                    if local_cut[ly * bw + lx] {
                        let gi = (by0 + ly) * iw_us + (bx0 + lx);
                        if !cut_mask[gi] {
                            cut_mask[gi] = true;
                            total_cut += 1;
                        }
                    }
                }
            }
        }

        let mut out = img.clone();
        for y in 0..ih_us {
            for x in 0..iw_us {
                let gi = y * iw_us + x;
                if cut_mask[gi] {
                    out.get_pixel_mut(x as u32, y as u32)[3] = 0;
                } else {
                    let touches_cut = (x > 0 && cut_mask[gi - 1])
                        || (x + 1 < iw_us && cut_mask[gi + 1])
                        || (y > 0 && cut_mask[gi - iw_us])
                        || (y + 1 < ih_us && cut_mask[gi + iw_us]);
                    if touches_cut {
                        let px = out.get_pixel_mut(x as u32, y as u32);
                        px[3] = ((px[3] as u16 * 145) / 255) as u8;
                    }
                }
            }
        }

        (out, total_cut)
    }

    /// Renders the clean template background/overlay image scaled for the interactive canvas editor.
    fn render_template_preview_rgba(template: &TemplateConfig) -> (Vec<u8>, u32, u32) {
        let cw = template.canvas_width.max(1);
        let ch = template.canvas_height.max(1);
        let scale = 540.0f32 / (cw.max(ch) as f32);
        let pw = ((cw as f32 * scale).round() as u32).max(100);
        let ph = ((ch as f32 * scale).round() as u32).max(100);

        // Subtle Photoshop-style checkerboard so transparent cutouts are immediately visible
        let mut canvas: image::RgbaImage = image::ImageBuffer::from_fn(pw, ph, |x, y| {
            if ((x / 10) + (y / 10)) % 2 == 0 {
                image::Rgba([241, 245, 249, 255])
            } else {
                image::Rgba([203, 213, 225, 255])
            }
        });

        let overlay_path = Path::new(&template.overlay_png);
        if !template.overlay_png.is_empty() && overlay_path.exists() {
            let decoded = image::ImageReader::open(overlay_path)
                .ok()
                .and_then(|r| r.with_guessed_format().ok())
                .and_then(|r| r.decode().ok());
            if let Some(ov) = decoded {
                let resized_ov = image::imageops::resize(
                    &ov.to_rgba8(),
                    pw,
                    ph,
                    image::imageops::FilterType::Triangle,
                );
                image::imageops::overlay(&mut canvas, &resized_ov, 0, 0);
            }
        }

        (canvas.into_raw(), pw, ph)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use uuid::Uuid;

    struct CountingSlowCamera {
        calls: Arc<AtomicUsize>,
        delay_ms: u64,
    }

    impl CameraProvider for CountingSlowCamera {
        fn capture_photo(&self, dest_path: &Path, _shot_index: u8) -> anyhow::Result<PathBuf> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            Ok(dest_path.to_path_buf())
        }

        fn fetch_live_view_frame(&self) -> anyhow::Result<(Vec<u8>, u32, u32)> {
            Ok((vec![0; 12], 2, 2))
        }

        fn is_healthy(&self) -> bool {
            true
        }
    }

    struct CountingSlowPrinter {
        calls: Arc<AtomicUsize>,
        delay_ms: u64,
    }

    impl PrinterProvider for CountingSlowPrinter {
        fn print_image(&self, _image_path: &Path, _is_strip_2x6: bool, _copies: u8) -> anyhow::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            Ok(())
        }
    }

    fn make_test_admin(
        cam: Box<dyn CameraProvider>,
        prn: Box<dyn PrinterProvider>,
    ) -> (AdminController, PathBuf) {
        let test_dir = std::env::temp_dir().join(format!("pb_admin_test_{}", Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&test_dir);
        let mut cfg = AppConfig::default();
        cfg.hardware_mode = false;
        cfg.config_path = Some(test_dir.join("config.json"));
        cfg.update_check_url = "http://127.0.0.1:9/version.json".to_string();

        let shared_cfg = Arc::new(RwLock::new(cfg));
        let shared_cam = Arc::new(RwLock::new(cam));
        let shared_prn = Arc::new(RwLock::new(prn));
        let shared_tmpls = Arc::new(RwLock::new(TemplateConfig::default_templates()));
        let mut ev = EventConfig::new("Admin Test", "4R", "Landscape", "default-4r-3pose");
        ev.events_dir_override = Some(test_dir.join("events"));
        let shared_events = Arc::new(RwLock::new(vec![ev]));

        let ac = AdminController::new(
            slint::Weak::default(),
            shared_cfg,
            shared_cam,
            shared_prn,
            shared_tmpls,
            shared_events,
        );
        (ac, test_dir)
    }

    #[tokio::test]
    async fn test_admin_test_camera_busy_guard() {
        let cam_calls = Arc::new(AtomicUsize::new(0));
        let cam = Box::new(CountingSlowCamera {
            calls: cam_calls.clone(),
            delay_ms: 140,
        });
        let prn = Box::new(MockPrinter::new());
        let (ac, test_dir) = make_test_admin(cam, prn);

        ac.handle_test_camera();
        assert!(ac.is_testing_camera.load(Ordering::SeqCst));
        ac.handle_test_camera();

        tokio::time::sleep(Duration::from_millis(240)).await;
        assert_eq!(cam_calls.load(Ordering::SeqCst), 1);
        assert!(!ac.is_testing_camera.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_admin_test_printer_busy_guard() {
        let prn_calls = Arc::new(AtomicUsize::new(0));
        let cam = Box::new(MockCamera::new());
        let prn = Box::new(CountingSlowPrinter {
            calls: prn_calls.clone(),
            delay_ms: 140,
        });
        let (ac, test_dir) = make_test_admin(cam, prn);

        ac.handle_test_printer();
        assert!(ac.is_testing_printer.load(Ordering::SeqCst));
        ac.handle_test_printer();

        tokio::time::sleep(Duration::from_millis(260)).await;
        assert_eq!(prn_calls.load(Ordering::SeqCst), 1);
        assert!(!ac.is_testing_printer.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_updater_check_returns_err_when_offline_and_busy_guard_works() {
        // Spin up a local server that returns HTTP 500 immediately (avoids Windows 2s SYN timeout)
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for stream in listener.incoming().take(2) {
                if let Ok(mut s) = stream {
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    std::thread::sleep(Duration::from_millis(120));
                    let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
                }
            }
        });
        let url = format!("http://127.0.0.1:{}/version.json", port);

        // Server error / offline must return Err, NOT Ok(None)
        let res = UpdaterService::check_for_updates("0.2.10", &url).await;
        assert!(
            res.is_err(),
            "Failed update check must return Err so UI reports offline/error instead of up-to-date"
        );

        let (ac, test_dir) = make_test_admin(Box::new(MockCamera::new()), Box::new(MockPrinter::new()));
        {
            let mut cfg = ac.config.write().await;
            cfg.update_check_url = url;
        }
        ac.handle_check_for_updates();
        assert!(ac.is_checking_update.load(Ordering::SeqCst));
        // Second call while check is in-flight is ignored
        ac.handle_check_for_updates();

        for _ in 0..40 {
            if !ac.is_checking_update.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!ac.is_checking_update.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_admin_apply_update_busy_guard_and_empty_pending_resets() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf);
                std::thread::sleep(Duration::from_millis(120));
                let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
            }
        });

        let (ac, test_dir) = make_test_admin(Box::new(MockCamera::new()), Box::new(MockPrinter::new()));
        // Calling apply_update with no pending update should cleanly reset flag
        ac.handle_apply_update();
        for _ in 0..20 {
            if !ac.is_applying_update.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!ac.is_applying_update.load(Ordering::SeqCst));

        // Calling apply_update with a failing download URL must fail cleanly and reset guard
        {
            let mut lock = ac.pending_update.lock().await;
            *lock = Some(VersionInfo {
                version: "9.9.9".into(),
                release_notes: "".into(),
                download_url: format!("http://127.0.0.1:{}/Photobooth-RS.exe", port),
                sha256: None,
                published_at: "".into(),
            });
        }
        ac.handle_apply_update();
        assert!(ac.is_applying_update.load(Ordering::SeqCst));
        ac.handle_apply_update();

        for _ in 0..40 {
            if !ac.is_applying_update.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!ac.is_applying_update.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_admin_save_settings_error_resets_guard_without_panicking() {
        let (ac, test_dir) = make_test_admin(Box::new(MockCamera::new()), Box::new(MockPrinter::new()));
        // Point config_path inside a non-existent directory so cfg.save() fails cleanly
        {
            let mut cfg = ac.config.write().await;
            cfg.config_path = Some(test_dir.join("missing_dir").join("config.json"));
        }
        ac.handle_save_settings(false, "default-4r-3pose".into(), "DS-RX1".into(), 5, true, false, true);
        assert!(ac.is_saving_settings.load(Ordering::SeqCst));
        // Duplicate call while saving is ignored
        ac.handle_save_settings(false, "default-4r-3pose".into(), "DS-RX1".into(), 5, true, false, true);

        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !ac.is_saving_settings.load(Ordering::SeqCst),
            "is_saving_settings must reset when cfg.save() returns Err"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_admin_save_settings_hardware_mode_no_tokio_panic_and_resets_guard() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            for stream in listener.incoming().take(6) {
                if let Ok(mut s) = stream {
                    let mut buf = [0u8; 512];
                    if let Ok(n) = s.read(&mut buf) {
                        if n > 0 {
                            let _ = s.write_all(
                                b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 19\r\n\r\n{\"connected\":false}",
                            );
                            let _ = s.flush();
                        }
                    }
                }
            }
        });

        let (ac, test_dir) =
            make_test_admin(Box::new(MockCamera::new()), Box::new(MockPrinter::new()));
        {
            let mut cfg = ac.config.write().await;
            cfg.digicam_url = format!("http://127.0.0.1:{}", port);
        }

        // Switch into Hardware Mode (constructs Canon700dCamera + reqwest::blocking::Client)
        ac.handle_save_settings(
            true,
            "default-4r-3pose".into(),
            "DS-RX1".into(),
            3,
            true,
            false,
            true,
        );
        assert!(ac.is_saving_settings.load(Ordering::SeqCst));

        for _ in 0..200 {
            if !ac.is_saving_settings.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !ac.is_saving_settings.load(Ordering::SeqCst),
            "is_saving_settings must reset cleanly after Hardware Mode swap"
        );
        assert!(ac.config.read().await.hardware_mode);

        // Exercise a real reqwest::blocking::Client HTTP request against the local test server
        let cam_lock = ac.camera_provider.clone();
        let _ = tokio::task::spawn_blocking(move || cam_lock.blocking_read().is_healthy())
            .await
            .unwrap();

        // Switch back out of Hardware Mode (drops Canon700dCamera inside spawn_blocking, must not panic)
        ac.handle_save_settings(
            false,
            "default-4r-3pose".into(),
            "DS-RX1".into(),
            3,
            true,
            false,
            true,
        );
        for _ in 0..200 {
            if !ac.is_saving_settings.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!ac.is_saving_settings.load(Ordering::SeqCst));
        assert!(!ac.config.read().await.hardware_mode);

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_template_history_store_undo_redo_and_cap() {
        let mut store = TemplateHistoryStore::default();
        let base = TemplateConfig::default_templates()[0].clone();
        let id = base.id.clone();

        // Identical state does not record
        let no_op_snap = TemplateSnapshot {
            template: base.clone(),
            event_paper_orient: None,
            selected_box: 0,
            action_label: "Noop".into(),
        };
        assert!(!store.record_if_changed(&id, no_op_snap, &base, None));
        assert_eq!(store.counts(&id), (0, 0));

        // Record 35 edits -> capped at 30
        let mut current = base.clone();
        for step in 1..=35 {
            let before = current.clone();
            current.slots[0].x += 10;
            let snap = TemplateSnapshot {
                template: before,
                event_paper_orient: None,
                selected_box: 0,
                action_label: format!("Move {}", step),
            };
            assert!(store.record_if_changed(&id, snap, &current, None));
        }
        assert_eq!(store.counts(&id), (30, 0));

        // Undo moves current to redo
        let undone = store
            .undo(
                &id,
                TemplateSnapshot {
                    template: current.clone(),
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: String::new(),
                },
            )
            .unwrap();
        assert_eq!(undone.template.slots[0].x, base.slots[0].x + 340);
        assert_eq!(store.counts(&id), (29, 1));

        // Redo restores step 35
        let redone = store
            .redo(
                &id,
                TemplateSnapshot {
                    template: undone.template.clone(),
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: String::new(),
                },
            )
            .unwrap();
        assert_eq!(redone.template.slots[0].x, base.slots[0].x + 350);
        assert_eq!(store.counts(&id), (30, 0));

        // New edit after an undo clears redo branch
        let undone_again = store
            .undo(
                &id,
                TemplateSnapshot {
                    template: redone.template.clone(),
                    event_paper_orient: None,
                    selected_box: 0,
                    action_label: String::new(),
                },
            )
            .unwrap();
        let mut branched = undone_again.template.clone();
        branched.name = "Branched Name".into();
        assert!(store.record_if_changed(
            &id,
            TemplateSnapshot {
                template: undone_again.template,
                event_paper_orient: None,
                selected_box: 0,
                action_label: "Rename".into(),
            },
            &branched,
            None,
        ));
        assert_eq!(store.counts(&id), (30, 0));
    }

    #[tokio::test]
    async fn test_template_undo_redo_end_to_end_across_handlers() {
        let (ac, test_dir) =
            make_test_admin(Box::new(MockCamera::new()), Box::new(MockPrinter::new()));
        let tmpl_a = {
            let tmpls = ac.templates.read().await;
            tmpls[0].clone()
        };
        let tmpl_b = {
            let tmpls = ac.templates.read().await;
            tmpls[1].clone()
        };
        let orig_x = tmpl_a.slots[0].x;
        let orig_name = tmpl_a.name.clone();

        // 1. No-op update on box 0 -> must NOT add undo step
        ac.handle_update_box_rect(
            0,
            tmpl_a.slots[0].x as i32,
            tmpl_a.slots[0].y as i32,
            tmpl_a.slots[0].width as i32,
            tmpl_a.slots[0].height as i32,
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(ac.template_history.lock().await.counts(&tmpl_a.id), (0, 0));

        // 2. Rename template A -> undo count = 1
        ac.handle_rename_template("Wedding Gold".into());
        tokio::time::sleep(Duration::from_millis(80)).await;
        // 3. Move box 0 -> undo count = 2
        ac.handle_update_box_rect(0, (orig_x + 40) as i32, 120, 420, 420);
        tokio::time::sleep(Duration::from_millis(80)).await;
        // 4. Switch to 2R Portrait -> undo count = 3
        ac.handle_set_paper_and_orientation("2R".into(), "Portrait".into());
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(ac.template_history.lock().await.counts(&tmpl_a.id), (3, 0));
        // Template B still has isolated empty history
        assert_eq!(ac.template_history.lock().await.counts(&tmpl_b.id), (0, 0));

        // Undo 2R switch -> back to 4R moved state
        ac.handle_undo_template();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(ac.template_history.lock().await.counts(&tmpl_a.id), (2, 1));
        {
            let tmpls = ac.templates.read().await;
            let cur = tmpls.iter().find(|t| t.id == tmpl_a.id).unwrap();
            assert_eq!(cur.effective_paper_size(), "4R");
            assert_eq!(cur.slots[0].x, orig_x + 40);
            assert_eq!(cur.name, "Wedding Gold");
        }

        // Undo box move + rename -> back to original name and position
        ac.handle_undo_template();
        tokio::time::sleep(Duration::from_millis(80)).await;
        ac.handle_undo_template();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(ac.template_history.lock().await.counts(&tmpl_a.id), (0, 3));
        {
            let tmpls = ac.templates.read().await;
            let cur = tmpls.iter().find(|t| t.id == tmpl_a.id).unwrap();
            assert_eq!(cur.name, orig_name);
            assert_eq!(cur.slots[0].x, orig_x);
        }

        // Redo 3 steps -> restores 2R Portrait + Wedding Gold + test_dir/templates.json
        ac.handle_redo_template();
        tokio::time::sleep(Duration::from_millis(80)).await;
        ac.handle_redo_template();
        tokio::time::sleep(Duration::from_millis(80)).await;
        ac.handle_redo_template();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(ac.template_history.lock().await.counts(&tmpl_a.id), (3, 0));
        {
            let tmpls = ac.templates.read().await;
            let cur = tmpls.iter().find(|t| t.id == tmpl_a.id).unwrap();
            assert_eq!(cur.effective_paper_size(), "2R");
            assert_eq!(cur.name, "Wedding Gold");
        }
        assert!(test_dir.join("templates.json").exists());

        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_cut_frame_holes_preserves_border_and_supports_undo() {
        let (ac, test_dir) =
            make_test_admin(Box::new(MockCamera::new()), Box::new(MockPrinter::new()));
        // Build a synthetic emerald-green template with a gold border around slot 0
        let mut img: image::RgbaImage =
            image::ImageBuffer::from_pixel(300, 200, image::Rgba([14, 72, 66, 255]));
        // Draw gold border box (x: 40..140, y: 40..140)
        for x in 40..140u32 {
            for t in 0..4u32 {
                img.put_pixel(x, 40 + t, image::Rgba([218, 185, 88, 255]));
                img.put_pixel(x, 136 + t, image::Rgba([218, 185, 88, 255]));
            }
        }
        for y in 40..140u32 {
            for t in 0..4u32 {
                img.put_pixel(40 + t, y, image::Rgba([218, 185, 88, 255]));
                img.put_pixel(136 + t, y, image::Rgba([218, 185, 88, 255]));
            }
        }

        let src_jpg = test_dir.join("orig_emerald.png");
        img.save(&src_jpg).unwrap();

        let active_id = ac.config.read().await.active_template_id.clone();
        {
            let mut tmpls = ac.templates.write().await;
            let t = tmpls.iter_mut().find(|t| t.id == active_id).unwrap();
            t.canvas_width = 300;
            t.canvas_height = 200;
            t.overlay_png = src_jpg.to_string_lossy().to_string();
            t.slots = vec![crate::models::template_model::SlotCoordinate {
                index: 0,
                photo_number: 1,
                x: 36,
                y: 36,
                width: 108,
                height: 108,
            }];
        }

        ac.handle_cut_template_holes();
        tokio::time::sleep(Duration::from_millis(150)).await;

        let cut_path = {
            let tmpls = ac.templates.read().await;
            PathBuf::from(&tmpls.iter().find(|t| t.id == active_id).unwrap().overlay_png)
        };
        assert_ne!(cut_path, src_jpg);
        assert!(cut_path.exists());
        let decoded = image::open(&cut_path).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(90, 90)[3], 0, "Center inside gold frame must be transparent");
        assert_eq!(decoded.get_pixel(41, 41)[3], 255, "Gold border must stay opaque");
        assert_eq!(decoded.get_pixel(10, 10)[3], 255, "Outer emerald background must stay opaque");

        // Undo reverts overlay_png back to original file cleanly
        assert_eq!(ac.template_history.lock().await.counts(&active_id), (1, 0));
        ac.handle_undo_template();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let restored_path = {
            let tmpls = ac.templates.read().await;
            PathBuf::from(&tmpls.iter().find(|t| t.id == active_id).unwrap().overlay_png)
        };
        assert_eq!(restored_path, src_jpg);

        let _ = std::fs::remove_dir_all(&test_dir);
    }
}
