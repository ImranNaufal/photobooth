use chrono::Utc;
use slint::Rgb8Pixel;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex as TokioMutex, RwLock};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::controllers::PrintController;
use crate::models::{AppConfig, EventConfig, PhotoSession, SessionModel, TemplateConfig};
use crate::services::{AudioService, CameraProvider, CompositorService, QrService, WebService};
use crate::{AppState, AppWindow};

#[derive(Clone)]
struct ActiveSessionData {
    session_id: String,
    composite_path: PathBuf,
    is_strip_2x6: bool,
    customer_name: String,
    customer_phone: String,
}

struct SessionStartGuard {
    is_running: Arc<AtomicBool>,
    is_transitioning: Arc<AtomicBool>,
    window: slint::Weak<AppWindow>,
    armed: bool,
}

impl Drop for SessionStartGuard {
    fn drop(&mut self) {
        if self.armed {
            self.is_running.store(false, Ordering::SeqCst);
            self.is_transitioning.store(false, Ordering::SeqCst);
            let win = self.window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = win.upgrade() {
                    w.set_flash_active(false);
                    w.set_is_session_transitioning(false);
                }
            });
        }
    }
}

struct SessionTransitionGuard {
    is_transitioning: Arc<AtomicBool>,
    window: slint::Weak<AppWindow>,
    armed: bool,
}

impl Drop for SessionTransitionGuard {
    fn drop(&mut self) {
        if self.armed {
            self.is_transitioning.store(false, Ordering::SeqCst);
            let win = self.window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_session_transitioning(false);
                }
            });
        }
    }
}

struct PrintBusyGuard {
    flag: Arc<AtomicBool>,
    window: slint::Weak<AppWindow>,
}

impl Drop for PrintBusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        let win = self.window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                w.set_is_printing_busy(false);
            }
        });
    }
}

#[cfg(test)]
struct SeqGate {
    reached: tokio::sync::Notify,
    proceed: tokio::sync::Notify,
}

#[cfg(test)]
impl SeqGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: tokio::sync::Notify::new(),
            proceed: tokio::sync::Notify::new(),
        })
    }

    async fn notify_reached_and_wait(&self) {
        self.reached.notify_one();
        self.proceed.notified().await;
    }
}

pub struct BoothController {
    window: slint::Weak<AppWindow>,
    config: Arc<RwLock<AppConfig>>,
    session_model: Arc<SessionModel>,
    camera_provider: Arc<RwLock<Box<dyn CameraProvider>>>,
    print_controller: Arc<PrintController>,
    templates: Arc<RwLock<Vec<TemplateConfig>>>,
    events: Arc<RwLock<Vec<EventConfig>>>,
    web_service: Arc<WebService>,
    active_session: Arc<TokioMutex<Option<ActiveSessionData>>>,
    is_session_running: Arc<AtomicBool>,
    is_session_transitioning: Arc<AtomicBool>,
    cancel_session_flag: Arc<AtomicBool>,
    is_reviewing: Arc<AtomicBool>,
    is_printing_busy: Arc<AtomicBool>,
    pending_template_id: Arc<std::sync::Mutex<Option<String>>>,
    select_template_seq: Arc<AtomicU64>,
    config_save_lock: Arc<TokioMutex<()>>,
    needs_template_save: Arc<AtomicBool>,
    idle_last_activity_secs: Arc<AtomicU64>,
    capture_moment_active: Arc<AtomicBool>,
    live_moment_frames: Arc<TokioMutex<Vec<image::RgbImage>>>,
    #[cfg(test)]
    select_seq_gates: Arc<std::sync::Mutex<std::collections::HashMap<u64, Arc<SeqGate>>>>,
    #[allow(dead_code)]
    finish_exec_count: Arc<AtomicUsize>,
}

fn current_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl BoothController {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        window: slint::Weak<AppWindow>,
        config: Arc<RwLock<AppConfig>>,
        session_model: Arc<SessionModel>,
        camera_provider: Arc<RwLock<Box<dyn CameraProvider>>>,
        print_controller: Arc<PrintController>,
        templates: Arc<RwLock<Vec<TemplateConfig>>>,
        events: Arc<RwLock<Vec<EventConfig>>>,
        web_service: Arc<WebService>,
    ) -> Self {
        Self {
            window,
            config,
            session_model,
            camera_provider,
            print_controller,
            templates,
            events,
            web_service,
            active_session: Arc::new(TokioMutex::new(None)),
            is_session_running: Arc::new(AtomicBool::new(false)),
            is_session_transitioning: Arc::new(AtomicBool::new(false)),
            cancel_session_flag: Arc::new(AtomicBool::new(false)),
            is_reviewing: Arc::new(AtomicBool::new(false)),
            is_printing_busy: Arc::new(AtomicBool::new(false)),
            pending_template_id: Arc::new(std::sync::Mutex::new(None)),
            select_template_seq: Arc::new(AtomicU64::new(0)),
            config_save_lock: Arc::new(TokioMutex::new(())),
            needs_template_save: Arc::new(AtomicBool::new(false)),
            idle_last_activity_secs: Arc::new(AtomicU64::new(current_unix_secs())),
            capture_moment_active: Arc::new(AtomicBool::new(false)),
            live_moment_frames: Arc::new(TokioMutex::new(Vec::with_capacity(16))),
            #[cfg(test)]
            select_seq_gates: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            finish_exec_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Persists template layout chosen by guest on Idle screen so backend uses the exact selection
    pub fn handle_select_template(&self, template_id: String) {
        let seq = self.select_template_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let seq_flag = self.select_template_seq.clone();
        if let Ok(mut pending) = self.pending_template_id.lock() {
            *pending = Some(template_id.clone());
        }
        let config_lock = self.config.clone();
        let config_save_lock = self.config_save_lock.clone();
        let needs_template_save = self.needs_template_save.clone();
        #[cfg(test)]
        let gate = self
            .select_seq_gates
            .lock()
            .ok()
            .and_then(|mut m| m.remove(&seq));

        tokio::spawn(async move {
            if seq_flag.load(Ordering::SeqCst) != seq {
                return;
            }
            {
                let mut cfg = config_lock.write().await;
                if seq_flag.load(Ordering::SeqCst) != seq {
                    return;
                }
                if cfg.active_template_id != template_id {
                    info!("Guest selected template layout: {}", template_id);
                    cfg.active_template_id = template_id;
                    needs_template_save.store(true, Ordering::SeqCst);
                }
            }

            #[cfg(test)]
            if let Some(g) = gate {
                g.notify_reached_and_wait().await;
            }

            let _save_guard = config_save_lock.lock().await;
            if seq_flag.load(Ordering::SeqCst) != seq {
                return;
            }
            if !needs_template_save.swap(false, Ordering::SeqCst) {
                return;
            }
            let cfg_snapshot = config_lock.read().await.clone();
            let save_res = tokio::task::spawn_blocking(move || cfg_snapshot.save()).await;
            if !matches!(save_res, Ok(Ok(()))) {
                needs_template_save.store(true, Ordering::SeqCst);
            }
        });
    }

    /// Spawns a background task that streams camera frames to Slint UI (~30 fps) when in Capture state
    pub fn start_live_view_loop(&self) {
        let window_weak = self.window.clone();
        let camera_provider = self.camera_provider.clone();
        let is_reviewing = self.is_reviewing.clone();
        let capture_moment_active = self.capture_moment_active.clone();
        let live_moment_frames = self.live_moment_frames.clone();

        tokio::spawn(async move {
            info!("Live View background loop started");
            let mut was_streaming = false;
            loop {
                // If currently reviewing a captured photo, hold that photo on screen and do not overwrite with live feed
                if is_reviewing.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }

                // Query the window state safely from UI thread
                let (should_stream, unmirror_monitor) = {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let window_weak = window_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = window_weak.upgrade() {
                            let st = w.get_current_state();
                            let admin_live = st == AppState::Admin && w.get_admin_show_live_camera();
                            let _ = tx.send((st == AppState::Capture || admin_live, admin_live));
                        } else {
                            let _ = tx.send((false, false));
                        }
                    });
                    match rx.await {
                        Ok(res) => res,
                        Err(_) => (false, false),
                    }
                };

                if should_stream {
                    was_streaming = true;
                    let cam_lock = camera_provider.clone();
                    let record_moment =
                        !unmirror_monitor && capture_moment_active.load(Ordering::Relaxed);
                    let frame_res = tokio::task::spawn_blocking(move || {
                        let cam = cam_lock.blocking_read();
                        cam.fetch_live_view_frame().map(|(raw_bytes, width, height)| {
                            let need_unmirrored = unmirror_monitor || record_moment;
                            let unmirrored_img = if need_unmirrored {
                                image::RgbImage::from_raw(width, height, raw_bytes.clone())
                                    .map(|img| image::imageops::flip_horizontal(&img))
                            } else {
                                None
                            };
                            let display_bytes = if unmirror_monitor {
                                unmirrored_img
                                    .as_ref()
                                    .map(|i| i.as_raw().clone())
                                    .unwrap_or(raw_bytes)
                            } else {
                                raw_bytes
                            };
                            let moment_frame = if record_moment { unmirrored_img } else { None };
                            (display_bytes, moment_frame, width, height)
                        })
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("Live view task panicked: {}", e)));

                    match frame_res {
                        Ok((display_bytes, moment_frame_opt, width, height)) => {
                            if let Some(m_frame) = moment_frame_opt {
                                if capture_moment_active.load(Ordering::Relaxed)
                                    && !is_reviewing.load(Ordering::Relaxed)
                                {
                                    let mut ring = live_moment_frames.lock().await;
                                    if ring.len() >= 16 {
                                        ring.remove(0);
                                    }
                                    ring.push(m_frame);
                                }
                            }
                            let window_weak = window_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = window_weak.upgrade() {
                                    let mut pixel_buffer =
                                        slint::SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
                                    let dest_slice = pixel_buffer.make_mut_bytes();
                                    if dest_slice.len() == display_bytes.len() {
                                        dest_slice.copy_from_slice(&display_bytes);
                                        let img = slint::Image::from_rgb8(pixel_buffer);
                                        w.set_live_view_image(img);
                                    }
                                }
                            });
                        }
                        Err(e) => {
                            warn!("Live view frame fetch error: {:?}", e);
                        }
                    }
                    let delay_ms = if unmirror_monitor { 250 } else { 33 };
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                } else {
                    if was_streaming {
                        was_streaming = false;
                        let cam_lock = camera_provider.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            cam_lock.blocking_read().stop_live_view();
                        })
                        .await;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
        });
    }

    pub fn handle_idle_activity(&self) {
        self.idle_last_activity_secs
            .store(current_unix_secs(), Ordering::Relaxed);
    }

    pub fn should_activate_backdrop(elapsed_secs: u64, timeout_secs: u32) -> bool {
        timeout_secs > 0 && elapsed_secs >= timeout_secs as u64
    }

    /// Returns Idle screen to the Event Backdrop Poster after prolonged menu inactivity.
    pub fn start_idle_backdrop_loop(&self) {
        let window_weak = self.window.clone();
        let last_activity = self.idle_last_activity_secs.clone();
        let is_running = self.is_session_running.clone();
        let is_transitioning = self.is_session_transitioning.clone();

        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                if is_running.load(Ordering::Relaxed) || is_transitioning.load(Ordering::Relaxed) {
                    last_activity.store(current_unix_secs(), Ordering::Relaxed);
                    continue;
                }
                let last_secs = last_activity.load(Ordering::Relaxed);
                let elapsed = current_unix_secs().saturating_sub(last_secs);
                let win = window_weak.clone();
                let last_act_reset = last_activity.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = win.upgrade() {
                        if w.get_current_state() == AppState::Idle
                            && w.get_idle_backdrop_has_image()
                            && !w.get_idle_backdrop_active()
                            && !w.get_is_session_transitioning()
                        {
                            let timeout = w.get_backdrop_idle_seconds().max(0) as u32;
                            if Self::should_activate_backdrop(elapsed, timeout) {
                                w.set_idle_backdrop_active(true);
                                w.set_customer_name("".into());
                                w.set_customer_phone("".into());
                                w.set_show_customer_name_error(false);
                                w.set_status_message("".into());
                                last_act_reset.store(current_unix_secs(), Ordering::Relaxed);
                            }
                        } else {
                            last_act_reset.store(current_unix_secs(), Ordering::Relaxed);
                        }
                    }
                });
            }
        });
    }

    /// Immediately cancels an active capture session and returns to Idle screen.
    pub fn handle_cancel_session(&self) {
        self.cancel_session_flag.store(true, Ordering::SeqCst);
        self.is_reviewing.store(false, Ordering::SeqCst);
        self.handle_idle_activity();
        let window_weak = self.window.clone();
        let cam_lock = self.camera_provider.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = window_weak.upgrade() {
                w.set_flash_active(false);
                w.set_countdown_value(0);
                w.set_is_session_transitioning(false);
                w.set_customer_name("".into());
                w.set_customer_phone("".into());
                w.set_show_customer_name_error(false);
                if w.get_idle_backdrop_has_image() {
                    w.set_idle_backdrop_active(true);
                }
                w.set_status_message("Session cancelled.".into());
                w.set_current_state(AppState::Idle);
            }
        });
        tokio::spawn(async move {
            let _ = tokio::task::spawn_blocking(move || {
                cam_lock.blocking_read().stop_live_view();
            })
            .await;
        });
    }

    /// Dispatches a full photo booth session
    pub fn handle_start_session(&self, customer_name: String, customer_phone: String) {
        let clean_name = customer_name.trim().to_string();
        let clean_phone = customer_phone.trim().to_string();
        if clean_name.is_empty() {
            let window_weak = self.window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_show_customer_name_error(true);
                    w.set_is_session_transitioning(false);
                    w.set_status_message("Please enter your name first.".into());
                }
            });
            return;
        }
        self.handle_idle_activity();
        // Prevent concurrent session triggers
        if self
            .is_session_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            warn!("Session already running. Ignoring duplicate start request.");
            if !self.is_session_transitioning.load(Ordering::SeqCst) {
                let is_transitioning_flag = self.is_session_transitioning.clone();
                let window_weak = self.window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if !is_transitioning_flag.load(Ordering::SeqCst) {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_is_session_transitioning(false);
                        }
                    }
                });
            }
            return;
        }

        self.cancel_session_flag.store(false, Ordering::SeqCst);
        self.is_session_transitioning.store(true, Ordering::SeqCst);
        let window_weak = self.window.clone();
        let _ = slint::invoke_from_event_loop({
            let window_weak = window_weak.clone();
            move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_is_session_transitioning(true);
                    w.set_status_message("".into());
                }
            }
        });

        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let events_lock = self.events.clone();
        let camera_provider = self.camera_provider.clone();
        let session_model = self.session_model.clone();
        let active_session = self.active_session.clone();
        let is_running_flag = self.is_session_running.clone();
        let is_transitioning_flag = self.is_session_transitioning.clone();
        let cancel_flag = self.cancel_session_flag.clone();
        let needs_template_save = self.needs_template_save.clone();
        let is_reviewing = self.is_reviewing.clone();
        let capture_moment_active = self.capture_moment_active.clone();
        let live_moment_frames = self.live_moment_frames.clone();
        let web_service = self.web_service.clone();
        let pending_tmpl = self
            .pending_template_id
            .lock()
            .ok()
            .and_then(|mut g| g.take());

        tokio::spawn(async move {
            let mut session_guard = SessionStartGuard {
                is_running: is_running_flag.clone(),
                is_transitioning: is_transitioning_flag.clone(),
                window: window_weak.clone(),
                armed: true,
            };

            // Fast pre-capture camera health check in Hardware Mode (fail-fast <300ms before entering CaptureView)
            let is_hw = config_lock.read().await.hardware_mode;
            if is_hw {
                let cam_check = camera_provider.clone();
                let cam_ok = tokio::task::spawn_blocking(move || {
                    cam_check.blocking_read().is_healthy()
                })
                .await
                .unwrap_or(false);
                if !cam_ok {
                    warn!("Pre-capture camera health check failed. Aborting session before entering CaptureView.");
                    let win = window_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = win.upgrade() {
                            w.set_status_message(
                                "Camera not detected! Check USB cable / Camera power.".into(),
                            );
                            w.set_current_state(AppState::Idle);
                        }
                    });
                    return;
                }
            }

            let session_id = Uuid::new_v4().to_string();
            info!("Starting new Photobooth Session: {}", session_id);

            // Fetch active event, template, and settings (honoring any just-picked guest template)
            let (template, countdown_seconds, active_event, high_dpi_600) = {
                if let Some(ref chosen_id) = pending_tmpl {
                    let mut cfg = config_lock.write().await;
                    if cfg.active_template_id != *chosen_id {
                        cfg.active_template_id = chosen_id.clone();
                        needs_template_save.store(true, Ordering::SeqCst);
                    }
                }
                let cfg = config_lock.read().await;
                let tmpl_list = templates_lock.read().await;
                let ev_list = events_lock.read().await;
                let ev = ev_list
                    .iter()
                    .find(|e| e.id == cfg.active_event_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        ev_list.first().cloned().unwrap_or_else(|| {
                            EventConfig::new("Default Event", "4R", "Landscape", &cfg.active_template_id)
                        })
                    });

                let chosen_tmpl_id = pending_tmpl.as_deref().unwrap_or(&cfg.active_template_id);
                let tmpl = tmpl_list
                    .iter()
                    .find(|t| t.id == chosen_tmpl_id)
                    .cloned()
                    .or_else(|| tmpl_list.first().cloned())
                    .unwrap_or_else(|| {
                        TemplateConfig::default_templates()
                            .into_iter()
                            .next()
                            .expect("default templates should not be empty")
                    });
                (tmpl, cfg.countdown_seconds, ev, cfg.print_high_quality)
            };
            let dpi_scale: u32 = if high_dpi_600 { 2 } else { 1 };

            let ev_for_dirs = active_event.clone();
            let _ = tokio::task::spawn_blocking(move || ev_for_dirs.ensure_dirs()).await;

            let raw_dir = active_event.raw_dir();
            let composites_dir = active_event.composites_dir();
            let event_id = active_event.id.clone();

            let total_shots = 3u8;
            let slot_aspect = |idx: u8| -> f32 {
                let target_photo_idx = idx.saturating_sub(1) as usize;
                template
                    .slots
                    .iter()
                    .find(|s| s.effective_photo_index() == target_photo_idx && s.height > 0)
                    .or_else(|| template.slots.get(target_photo_idx).filter(|s| s.height > 0))
                    .map(|s| s.width as f32 / s.height as f32)
                    .unwrap_or(1.5)
            };
            let first_aspect = slot_aspect(1);

            // Switch UI state to Capture
            is_transitioning_flag.store(false, Ordering::SeqCst);
            let _ = slint::invoke_from_event_loop({
                let window_weak = window_weak.clone();
                move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_is_session_transitioning(false);
                        w.set_current_state(AppState::Capture);
                        w.set_current_shot(1);
                        w.set_total_shots(total_shots as i32);
                        w.set_active_slot_aspect(first_aspect);
                        w.set_countdown_value(countdown_seconds as i32);
                        w.set_status_message("GET READY!".into());
                    }
                }
            });

            // Brief pause before countdown starts (cancel-responsive in 100ms slices)
            for _ in 0..10 {
                if cancel_flag.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }

            let mut pose_prep_tasks: Vec<tokio::task::JoinHandle<Vec<(usize, Option<image::RgbaImage>)>>> =
                Vec::with_capacity(total_shots as usize);
            let mut session_aborted = false;
            let mut abort_reason: Option<String> = None;

            for shot_idx in 1..=total_shots {
                if cancel_flag.load(Ordering::SeqCst) {
                    session_aborted = true;
                    break;
                }
                live_moment_frames.lock().await.clear();
                is_reviewing.store(false, Ordering::SeqCst);
                capture_moment_active.store(true, Ordering::SeqCst);
                let current_aspect = slot_aspect(shot_idx);
                let _ = slint::invoke_from_event_loop({
                    let window_weak = window_weak.clone();
                    move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_current_shot(shot_idx as i32);
                            w.set_active_slot_aspect(current_aspect);
                        }
                    }
                });

                // Countdown loop with Audio Beep cues (cancel-responsive in 100ms slices)
                for sec in (1..=countdown_seconds).rev() {
                    if cancel_flag.load(Ordering::SeqCst) {
                        session_aborted = true;
                        break;
                    }
                    AudioService::play_countdown_beep();
                    let _ = slint::invoke_from_event_loop({
                        let window_weak = window_weak.clone();
                        move || {
                            if let Some(w) = window_weak.upgrade() {
                                w.set_countdown_value(sec as i32);
                            }
                        }
                    });
                    for _ in 0..10 {
                        if cancel_flag.load(Ordering::SeqCst) {
                            session_aborted = true;
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    if session_aborted {
                        break;
                    }
                }
                if session_aborted {
                    break;
                }

                // Pause background LiveView polling & drain pre-snap moment ring buffer before shutter
                capture_moment_active.store(false, Ordering::SeqCst);
                is_reviewing.store(true, Ordering::SeqCst);
                let pose_live_frames = {
                    let mut ring = live_moment_frames.lock().await;
                    std::mem::take(&mut *ring)
                };

                // Signal guest to hold pose while camera focuses and snaps
                let _ = slint::invoke_from_event_loop({
                    let window_weak = window_weak.clone();
                    move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_countdown_value(0);
                            w.set_status_message("HOLD STILL & SMILE!".into());
                        }
                    }
                });

                let shot_dest = raw_dir.join(format!("session_{}_pose_{}.jpg", session_id, shot_idx));

                // Capture photo from DSLR / Camera (with 1 automatic retry on transient failure)
                let mut capture_res = {
                    let cam_lock = camera_provider.clone();
                    let dest = shot_dest.clone();
                    tokio::task::spawn_blocking(move || {
                        let cam = cam_lock.blocking_read();
                        cam.capture_photo(&dest, shot_idx)
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("Capture task panicked: {}", e)))
                };

                if cancel_flag.load(Ordering::SeqCst) {
                    session_aborted = true;
                    break;
                }

                if let Err(ref first_err) = capture_res {
                    warn!("Pose #{} capture failed ({:?}), retrying once...", shot_idx, first_err);
                    let _ = slint::invoke_from_event_loop({
                        let window_weak = window_weak.clone();
                        move || {
                            if let Some(w) = window_weak.upgrade() {
                                w.set_status_message("Retrying shot...".into());
                            }
                        }
                    });
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    if cancel_flag.load(Ordering::SeqCst) {
                        session_aborted = true;
                        break;
                    }
                    capture_res = {
                        let cam_lock = camera_provider.clone();
                        let dest = shot_dest.clone();
                        tokio::task::spawn_blocking(move || {
                            let cam = cam_lock.blocking_read();
                            cam.capture_photo(&dest, shot_idx)
                        })
                        .await
                        .unwrap_or_else(|e| Err(anyhow::anyhow!("Capture retry panicked: {}", e)))
                    };
                }

                if cancel_flag.load(Ordering::SeqCst) {
                    session_aborted = true;
                    break;
                }

                match capture_res {
                    Ok(path) => {
                        // Fire shutter sound & flash right as the real snap completes
                        AudioService::play_shutter_click();
                        is_reviewing.store(true, Ordering::SeqCst);

                        let target_photo_idx = shot_idx.saturating_sub(1) as usize;
                        let matching_slots: Vec<(usize, u32, u32)> = template
                            .slots
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| s.effective_photo_index() == target_photo_idx)
                            .map(|(slot_pos, s)| (slot_pos, s.width * dpi_scale, s.height * dpi_scale))
                            .collect();

                        // Spawn non-blocking per-pose Moment GIF generation right around this snap
                        let gif_dslr_path = path.clone();
                        let gif_out_path = composites_dir
                            .join(format!("session_{}_pose_{}.gif", session_id, shot_idx));
                        tokio::task::spawn_blocking(move || {
                            if let Err(e) = CompositorService::generate_pose_moment_gif(
                                &pose_live_frames,
                                &gif_dslr_path,
                                &gif_out_path,
                            ) {
                                warn!("Pose #{} Moment GIF skipped: {:?}", shot_idx, e);
                            }
                        });

                        // Decode once in blocking pool: produce mirrored freeze preview + queue slot prep
                        let path_for_preview = path.clone();
                        let (preview_tx, preview_rx) = tokio::sync::oneshot::channel();
                        let prep_handle = tokio::task::spawn_blocking(move || {
                            if let Ok(dyn_img) = image::open(&path_for_preview) {
                                let preview_img =
                                    dyn_img.resize(1280, 853, image::imageops::FilterType::Triangle);
                                let mirrored = image::imageops::flip_horizontal(&preview_img.to_rgb8());
                                let (w_img, h_img) = mirrored.dimensions();
                                let _ = preview_tx.send(Some((mirrored.into_raw(), w_img, h_img)));
                                let mut dim_cache: std::collections::HashMap<(u32, u32), Option<image::RgbaImage>> =
                                    std::collections::HashMap::new();
                                matching_slots
                                    .into_iter()
                                    .map(|(slot_pos, sw, sh)| {
                                        let img = dim_cache
                                            .entry((sw, sh))
                                            .or_insert_with(|| {
                                                CompositorService::prepare_slot_from_dynamic(
                                                    &dyn_img, sw, sh,
                                                )
                                                .ok()
                                            })
                                            .clone();
                                        (slot_pos, img)
                                    })
                                    .collect()
                            } else {
                                let _ = preview_tx.send(None);
                                Vec::new()
                            }
                        });
                        pose_prep_tasks.push(prep_handle);

                        if let Ok(Some((raw_bytes, w_img, h_img))) = preview_rx.await {
                            let _ = slint::invoke_from_event_loop({
                                let window_weak = window_weak.clone();
                                move || {
                                    if let Some(w) = window_weak.upgrade() {
                                        let mut pixel_buffer =
                                            slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(
                                                w_img, h_img,
                                            );
                                        pixel_buffer.make_mut_bytes().copy_from_slice(&raw_bytes);
                                        let slint_img = slint::Image::from_rgb8(pixel_buffer);
                                        w.set_live_view_image(slint_img);
                                        w.set_flash_active(true);
                                        w.set_status_message("GREAT SHOT!".into());
                                    }
                                }
                            });
                        } else {
                            let _ = slint::invoke_from_event_loop({
                                let window_weak = window_weak.clone();
                                move || {
                                    if let Some(w) = window_weak.upgrade() {
                                        w.set_flash_active(true);
                                    }
                                }
                            });
                        }
                    }
                    Err(e) => {
                        error!("Failed to capture pose #{} after retry: {:?}", shot_idx, e);
                        let err_msg = e.to_string();
                        let short = if err_msg.contains("Battery Low") {
                            "Camera Battery Low! Charge/replace battery or power OFF->ON.".to_string()
                        } else if err_msg.contains("Camera Busy") || err_msg.contains("500") {
                            "Camera Busy! Check Menu/Screen/Battery & switch OFF->ON.".to_string()
                        } else {
                            "Camera not responding! Check USB / power & try again.".to_string()
                        };
                        abort_reason = Some(short);
                        session_aborted = true;
                        break;
                    }
                }

                // Wait 300ms for flash animation fade
                tokio::time::sleep(Duration::from_millis(300)).await;
                let _ = slint::invoke_from_event_loop({
                    let window_weak = window_weak.clone();
                    move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_flash_active(false);
                        }
                    }
                });

                // Review pose freeze for 1800ms so user clearly sees their face
                tokio::time::sleep(Duration::from_millis(1800)).await;
            }

            capture_moment_active.store(false, Ordering::SeqCst);
            is_reviewing.store(false, Ordering::SeqCst);

            // Rest DSLR mirror / Live View while processing & printing (must run in spawn_blocking for reqwest::blocking)
            {
                let cam_lock = camera_provider.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let cam = cam_lock.blocking_read();
                    cam.stop_live_view();
                })
                .await;
            }

            if session_aborted {
                is_transitioning_flag.store(false, Ordering::SeqCst);
                let final_msg = if cancel_flag.load(Ordering::SeqCst) {
                    "Session cancelled.".to_string()
                } else {
                    abort_reason.unwrap_or_else(|| {
                        "Camera error. Please check DSLR & try again.".to_string()
                    })
                };
                let _ = slint::invoke_from_event_loop({
                    let window_weak = window_weak.clone();
                    move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_flash_active(false);
                            w.set_is_session_transitioning(false);
                            w.set_current_state(AppState::Idle);
                            w.set_status_message(final_msg.into());
                        }
                    }
                });
                is_running_flag.store(false, Ordering::SeqCst);
                return;
            }

            // Switch to Processing State
            let status_render = if high_dpi_600 {
                "Rendering 600 DPI ultra-sharp composite..."
            } else {
                "Rendering 300 DPI high-res composite..."
            };
            let _ = slint::invoke_from_event_loop({
                let window_weak = window_weak.clone();
                move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_current_state(AppState::Processing);
                        w.set_status_message(status_render.into());
                    }
                }
            });

            // Collect pre-resized slots (poses 1 & 2 are already done; pose 3 finishes fast)
            let mut prepared_slots: Vec<Option<image::RgbaImage>> =
                vec![None; template.slots.len()];
            for handle in pose_prep_tasks {
                if let Ok(entries) = handle.await {
                    for (slot_pos, img) in entries {
                        if slot_pos < prepared_slots.len() {
                            prepared_slots[slot_pos] = img;
                        }
                    }
                }
            }

            // Run final overlay + JPEG encode in blocking thread pool
            let session_id_clone = session_id.clone();
            let template_clone = template.clone();
            let composites_dir_clone = composites_dir.clone();
            let compose_res = tokio::task::spawn_blocking(move || {
                CompositorService::compose_prepared_to_dir_with_dpi(
                    &prepared_slots,
                    &template_clone,
                    &session_id_clone,
                    &composites_dir_clone,
                    high_dpi_600,
                )
            })
            .await;

            match compose_res {
                Ok(Ok((composite_path, raw_rgb, comp_w, comp_h))) => {
                    info!(
                        "Composite created: {:?} ({}x{})",
                        composite_path, comp_w, comp_h
                    );

                    // Generate Real Mobile Download URL & QR Code + record session in SQLite
                    let share_url = web_service.get_share_url(&session_id);
                    let qr_is_public = web_service.is_public_tunnel_active();
                    info!("Guest download share URL (public={}): {}", qr_is_public, share_url);

                    let tmpl_clean_name = TemplateConfig::normalize_base_name(&template.name);
                    let tmpl_paper = template.effective_paper_size().to_string();
                    let new_session = PhotoSession {
                        id: session_id.clone(),
                        created_at: Utc::now().to_rfc3339(),
                        template_id: template.id.clone(),
                        composite_path: composite_path.to_string_lossy().to_string(),
                        share_url: share_url.clone(),
                        upload_status: "PENDING".to_string(),
                        printed_copies: 0,
                        event_id: event_id.clone(),
                        customer_name: clean_name.clone(),
                        customer_phone: clean_phone.clone(),
                        template_name: tmpl_clean_name,
                        template_paper: tmpl_paper,
                    };

                    let share_url_for_qr = share_url.clone();
                    let sm_for_db = session_model.clone();
                    web_service.spawn_cloud_upload(
                        session_id.clone(),
                        composite_path.clone(),
                        clean_name.clone(),
                    );
                    let qr_res = tokio::task::spawn_blocking(move || {
                        let qr = QrService::generate_qr_rgb8(&share_url_for_qr, 320);
                        if let Err(e) = sm_for_db.create_session(&new_session) {
                            error!("Failed to persist session to database: {:?}", e);
                        }
                        qr
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("QR/DB task panicked: {}", e)));

                    // Update Active Session state
                    {
                        let mut act = active_session.lock().await;
                        *act = Some(ActiveSessionData {
                            session_id: session_id.clone(),
                            composite_path: composite_path.clone(),
                            is_strip_2x6: template.is_strip_2x6,
                            customer_name: clean_name.clone(),
                            customer_phone: clean_phone.clone(),
                        });
                    }

                    // Keep is_session_running = true while guest views ResultView until finish/retake
                    session_guard.armed = false;

                    // Update UI with Result and QR code
                    let _ = slint::invoke_from_event_loop({
                        let window_weak = window_weak.clone();
                        let raw_rgb = raw_rgb.clone();
                        let qr_opt = qr_res.ok();

                        move || {
                            if let Some(w) = window_weak.upgrade() {
                                // Composite Image
                                let mut comp_buffer =
                                    slint::SharedPixelBuffer::<Rgb8Pixel>::new(comp_w, comp_h);
                                let dest = comp_buffer.make_mut_bytes();
                                if dest.len() == raw_rgb.len() {
                                    dest.copy_from_slice(&raw_rgb);
                                    w.set_composite_result_image(slint::Image::from_rgb8(
                                        comp_buffer,
                                    ));
                                }

                                // QR Code Image
                                if let Some((qr_bytes, qr_w, qr_h)) = qr_opt {
                                    let mut qr_buffer =
                                        slint::SharedPixelBuffer::<Rgb8Pixel>::new(qr_w, qr_h);
                                    let qr_dest = qr_buffer.make_mut_bytes();
                                    if qr_dest.len() == qr_bytes.len() {
                                        qr_dest.copy_from_slice(&qr_bytes);
                                        w.set_qr_code_image(slint::Image::from_rgb8(qr_buffer));
                                    }
                                }

                                w.set_qr_is_public(qr_is_public);
                                w.set_current_state(AppState::Result);
                                w.set_status_message("".into());
                                w.set_auto_print_enabled(false);
                                w.set_is_printing_busy(false);
                                w.set_result_copies_text("1".into());
                                w.set_auto_return_seconds(0);
                            }
                        }
                    });
                }
                _ => {
                    error!("Composition task failed!");
                    is_transitioning_flag.store(false, Ordering::SeqCst);
                    let _ = slint::invoke_from_event_loop({
                        let window_weak = window_weak.clone();
                        move || {
                            if let Some(w) = window_weak.upgrade() {
                                w.set_is_session_transitioning(false);
                                w.set_current_state(AppState::Idle);
                                w.set_status_message(
                                    "Error rendering photo. Please try again.".into(),
                                );
                            }
                        }
                    });
                    is_running_flag.store(false, Ordering::SeqCst);
                }
            }
        });
    }

    pub fn handle_print_current(&self, copies: i32) {
        if self
            .is_printing_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate print tap while printer is busy.");
            return;
        }

        let safe_copies = copies.clamp(1, 99) as u8;
        let active_session = self.active_session.clone();
        let print_controller = self.print_controller.clone();
        let window_weak = self.window.clone();
        let is_printing_busy = self.is_printing_busy.clone();

        tokio::spawn(async move {
            let _print_guard = PrintBusyGuard {
                flag: is_printing_busy.clone(),
                window: window_weak.clone(),
            };

            let session_data = {
                let act = active_session.lock().await;
                act.clone()
            };

            if let Some(data) = session_data {
                let sending_msg = if safe_copies == 1 {
                    "Sending photo to printer...".to_string()
                } else {
                    format!("Sending {} copies to printer...", safe_copies)
                };
                let _ = slint::invoke_from_event_loop({
                    let window_weak = window_weak.clone();
                    move || {
                        if let Some(w) = window_weak.upgrade() {
                            w.set_is_printing_busy(true);
                            if w.get_current_state() == AppState::Result {
                                w.set_status_message(sending_msg.into());
                            }
                        }
                    }
                });

                let res = print_controller
                    .print_session(
                        data.session_id,
                        data.composite_path,
                        data.is_strip_2x6,
                        safe_copies,
                    )
                    .await;

                let is_ok = res.is_ok();
                let msg = match &res {
                    Ok(_) => {
                        if safe_copies == 1 {
                            "Print sent to printer!".to_string()
                        } else {
                            format!("{} copies sent to printer!", safe_copies)
                        }
                    }
                    Err(e) => {
                        error!("Print error: {:?}", e);
                        format!("Print failed: {}", e)
                    }
                };

                let _ = slint::invoke_from_event_loop({
                    let window_weak = window_weak.clone();
                    move || {
                        if let Some(w) = window_weak.upgrade() {
                            if w.get_current_state() == AppState::Result {
                                w.set_status_message(msg.into());
                            }
                        }
                    }
                });

                if is_ok {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            } else {
                warn!("Print requested with no active session data.");
                let _ = slint::invoke_from_event_loop({
                    let window_weak = window_weak.clone();
                    move || {
                        if let Some(w) = window_weak.upgrade() {
                            if w.get_current_state() == AppState::Result {
                                w.set_status_message("No active photo to print.".into());
                            }
                        }
                    }
                });
            }
        });
    }

    pub fn handle_finish_session(&self) {
        if self
            .is_session_transitioning
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate finish request while session is transitioning.");
            return;
        }

        let active_session = self.active_session.clone();
        let is_running_flag = self.is_session_running.clone();
        let is_transitioning_flag = self.is_session_transitioning.clone();
        let finish_exec_count = self.finish_exec_count.clone();
        let window_weak = self.window.clone();

        let _ = slint::invoke_from_event_loop({
            let window_weak = window_weak.clone();
            move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_is_session_transitioning(true);
                    w.set_status_message("".into());
                }
            }
        });

        tokio::spawn(async move {
            let mut transition_guard = SessionTransitionGuard {
                is_transitioning: is_transitioning_flag.clone(),
                window: window_weak.clone(),
                armed: true,
            };
            finish_exec_count.fetch_add(1, Ordering::SeqCst);
            {
                let mut act = active_session.lock().await;
                *act = None;
            }
            is_running_flag.store(false, Ordering::SeqCst);
            is_transitioning_flag.store(false, Ordering::SeqCst);
            transition_guard.armed = false;

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_is_session_transitioning(false);
                    w.set_customer_name("".into());
                    w.set_customer_phone("".into());
                    w.set_show_customer_name_error(false);
                    if w.get_idle_backdrop_has_image() {
                        w.set_idle_backdrop_active(true);
                    }
                    w.set_current_state(AppState::Idle);
                    w.set_status_message("".into());
                }
            });
        });
    }

    pub fn handle_retake_session(self: &Arc<Self>) {
        if self
            .is_session_transitioning
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate retake request while session is transitioning.");
            return;
        }

        info!("Guest requested Retake Session");
        let active_session = self.active_session.clone();
        let is_running_flag = self.is_session_running.clone();
        let is_transitioning_flag = self.is_session_transitioning.clone();
        let window_weak = self.window.clone();
        let self_clone = self.clone();

        let _ = slint::invoke_from_event_loop({
            let window_weak = window_weak.clone();
            move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_is_session_transitioning(true);
                    w.set_status_message("".into());
                }
            }
        });

        tokio::spawn(async move {
            let mut transition_guard = SessionTransitionGuard {
                is_transitioning: is_transitioning_flag,
                window: window_weak,
                armed: true,
            };
            let (saved_name, saved_phone) = {
                let mut act = active_session.lock().await;
                let info = act
                    .as_ref()
                    .map(|a| (a.customer_name.clone(), a.customer_phone.clone()))
                    .unwrap_or_else(|| ("Guest".to_string(), String::new()));
                *act = None;
                info
            };
            is_running_flag.store(false, Ordering::SeqCst);

            // Disarm before handing off to handle_start_session, which takes ownership of the flags/guards
            transition_guard.armed = false;
            let name_for_start = if saved_name.is_empty() {
                "Guest".to_string()
            } else {
                saved_name
            };
            self_clone.handle_start_session(name_for_start, saved_phone);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{MockCamera, MockPrinter, PrinterProvider};

    fn make_test_booth_with(
        templates: Vec<TemplateConfig>,
        cam: Box<dyn CameraProvider>,
        prn: Box<dyn PrinterProvider>,
    ) -> (Arc<BoothController>, Arc<RwLock<AppConfig>>, PathBuf) {
        let test_dir = std::env::temp_dir().join(format!("pb_test_{}", Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&test_dir);
        let mut cfg = AppConfig::default();
        cfg.config_path = Some(test_dir.join("config.json"));
        let shared_cfg = Arc::new(RwLock::new(cfg));
        let session_model = Arc::new(SessionModel::open(":memory:").unwrap());
        let shared_cam = Arc::new(RwLock::new(cam));
        let shared_prn = Arc::new(RwLock::new(prn));
        let print_ctrl = Arc::new(PrintController::new(
            shared_prn,
            session_model.clone(),
            shared_cfg.clone(),
        ));
        let shared_tmpls = Arc::new(RwLock::new(templates));
        let mut ev = EventConfig::new("Test Event", "4R", "Landscape", "default-4r-3pose");
        ev.events_dir_override = Some(test_dir.join("events"));
        let shared_events = Arc::new(RwLock::new(vec![ev]));
        let web = Arc::new(WebService::new(0, session_model.clone()));
        let bc = Arc::new(BoothController::new(
            slint::Weak::default(),
            shared_cfg.clone(),
            session_model,
            shared_cam,
            print_ctrl,
            shared_tmpls,
            shared_events,
            web,
        ));
        (bc, shared_cfg, test_dir)
    }

    fn make_test_booth(
        templates: Vec<TemplateConfig>,
    ) -> (Arc<BoothController>, Arc<RwLock<AppConfig>>, PathBuf) {
        make_test_booth_with(
            templates,
            Box::new(MockCamera::new()),
            Box::new(MockPrinter::new()),
        )
    }

    struct CountingAbortCamera {
        stop_calls: Arc<AtomicUsize>,
    }

    impl CameraProvider for CountingAbortCamera {
        fn fetch_live_view_frame(&self) -> anyhow::Result<(Vec<u8>, u32, u32)> {
            Ok((vec![0; 12], 2, 2))
        }

        fn capture_photo(&self, _dest_path: &std::path::Path, _shot_index: u8) -> anyhow::Result<PathBuf> {
            Err(anyhow::anyhow!("simulated fast abort"))
        }

        fn stop_live_view(&self) {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct SlowTestPrinter {
        calls: Arc<AtomicUsize>,
        delay_ms: u64,
    }

    impl PrinterProvider for SlowTestPrinter {
        fn print_image(
            &self,
            _image_path: &std::path::Path,
            _is_strip_2x6: bool,
            _copies: u8,
        ) -> anyhow::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_retake_session_double_tap_guard() {
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let cam = Box::new(CountingAbortCamera {
            stop_calls: stop_calls.clone(),
        });
        let (bc, cfg, test_dir) = make_test_booth_with(
            TemplateConfig::default_templates(),
            cam,
            Box::new(MockPrinter::new()),
        );
        cfg.write().await.countdown_seconds = 0;
        bc.is_session_running.store(true, Ordering::SeqCst);
        {
            let mut act = bc.active_session.lock().await;
            *act = Some(ActiveSessionData {
                session_id: "s1".into(),
                composite_path: PathBuf::from("nonexistent.jpg"),
                is_strip_2x6: false,
                customer_name: "Ali".into(),
                customer_phone: "012-345".into(),
            });
        }

        // Simulate two rapid taps on RETAKE
        bc.handle_retake_session();
        assert!(
            bc.is_session_transitioning.load(Ordering::SeqCst),
            "First retake tap must acquire transition guard immediately"
        );
        // Second tap must be ignored while transitioning
        bc.handle_retake_session();

        // Give the spawned retake -> start_session task time to enter Capture
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            !bc.is_session_transitioning.load(Ordering::SeqCst),
            "is_session_transitioning must reset once new session enters Capture"
        );
        assert!(
            bc.is_session_running.load(Ordering::SeqCst),
            "Exactly one new session should be running after double-tap retake"
        );
        // Active session from previous run was cleared
        assert!(bc.active_session.lock().await.is_none());

        // Wait until the single spawned session finishes before asserting launch count & cleaning up test_dir
        for _ in 0..80 {
            if !bc.is_session_running.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            !bc.is_session_running.load(Ordering::SeqCst),
            "Session guard must reset after session finishes/aborts"
        );
        assert_eq!(
            stop_calls.load(Ordering::SeqCst),
            1,
            "Exactly 1 session must have launched from double-tap retake"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_finish_session_clears_state_and_guards_double_tap() {
        let (bc, _, test_dir) = make_test_booth(TemplateConfig::default_templates());
        bc.is_session_running.store(true, Ordering::SeqCst);
        {
            let mut act = bc.active_session.lock().await;
            *act = Some(ActiveSessionData {
                session_id: "s2".into(),
                composite_path: PathBuf::from("nonexistent.jpg"),
                is_strip_2x6: false,
                customer_name: "Bob".into(),
                customer_phone: "".into(),
            });
        }

        bc.handle_finish_session();
        assert!(bc.is_session_transitioning.load(Ordering::SeqCst));
        bc.handle_finish_session();

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            bc.finish_exec_count.load(Ordering::SeqCst),
            1,
            "Duplicate finish_session tap must be suppressed"
        );
        assert!(!bc.is_session_running.load(Ordering::SeqCst));
        assert!(!bc.is_session_transitioning.load(Ordering::SeqCst));
        assert!(bc.active_session.lock().await.is_none());
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_select_template_and_start_session_no_race_and_empty_templates_safe() {
        let (bc, cfg, test_dir) = make_test_booth(Vec::new());
        // Select a template immediately before starting session (even with empty template list)
        bc.handle_select_template("custom-strip-id".to_string());
        bc.handle_start_session("Alice".to_string(), "012345".to_string());

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            bc.is_session_running.load(Ordering::SeqCst),
            "Session should start safely without panicking even when templates list is empty"
        );
        assert_eq!(cfg.read().await.active_template_id, "custom-strip-id");
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_select_template_sequencing_discards_stale_selection() {
        let (bc, cfg, test_dir) = make_test_booth(TemplateConfig::default_templates());

        // Case 1: Out-of-order seq=1 paused right before config_save_lock while seq=2 completes
        let gate_1 = SeqGate::new();
        bc.select_seq_gates
            .lock()
            .unwrap()
            .insert(1, gate_1.clone());

        bc.handle_select_template("stale-template-1".to_string());
        gate_1.reached.notified().await;

        bc.handle_select_template("latest-template-2".to_string());
        let cfg_path = test_dir.join("config.json");
        for _ in 0..80 {
            let persisted = AppConfig::load_or_default(cfg_path.to_str().unwrap());
            if persisted.active_template_id == "latest-template-2" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            AppConfig::load_or_default(cfg_path.to_str().unwrap()).active_template_id,
            "latest-template-2"
        );

        // Release stale seq=1; it must NOT overwrite config.json or in-memory state
        gate_1.proceed.notify_one();
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            cfg.read().await.active_template_id,
            "latest-template-2",
            "Latest template selection must win over earlier overlapping selections"
        );
        let persisted = AppConfig::load_or_default(cfg_path.to_str().unwrap());
        assert_eq!(persisted.active_template_id, "latest-template-2");

        // Case 2: Double-tap "latest-template-2" -> "tmpl-b" -> "tmpl-b" while seq=3 is gated before save
        let seq_3 = bc.select_template_seq.load(Ordering::SeqCst) + 1;
        let gate_3 = SeqGate::new();
        bc.select_seq_gates
            .lock()
            .unwrap()
            .insert(seq_3, gate_3.clone());

        bc.handle_select_template("tmpl-b".to_string());
        gate_3.reached.notified().await;
        bc.handle_select_template("tmpl-b".to_string());
        gate_3.proceed.notify_one();

        for _ in 0..80 {
            let persisted = AppConfig::load_or_default(cfg_path.to_str().unwrap());
            if persisted.active_template_id == "tmpl-b" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            AppConfig::load_or_default(cfg_path.to_str().unwrap()).active_template_id,
            "tmpl-b",
            "Double-tapping same new template must still persist it to disk"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_start_session_duplicate_call_preserves_active_transition() {
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let cam = Box::new(CountingAbortCamera {
            stop_calls: stop_calls.clone(),
        });
        let (bc, cfg, test_dir) =
            make_test_booth_with(TemplateConfig::default_templates(), cam, Box::new(MockPrinter::new()));
        cfg.write().await.countdown_seconds = 0;

        // Empty customer name must be rejected cleanly without starting session
        bc.handle_start_session("   ".to_string(), "012".to_string());
        assert!(!bc.is_session_running.load(Ordering::SeqCst));
        assert!(!bc.is_session_transitioning.load(Ordering::SeqCst));

        // Hold config write lock so Task 1 stays blocked before transitioning to Capture
        let cfg_guard = cfg.write().await;
        bc.handle_start_session("Bob".to_string(), "".to_string());
        assert!(bc.is_session_running.load(Ordering::SeqCst));
        assert!(bc.is_session_transitioning.load(Ordering::SeqCst));

        tokio::task::yield_now().await;

        // Duplicate start call (failed CAS) must NOT clear in-flight is_session_transitioning
        bc.handle_start_session("Bob".to_string(), "".to_string());
        assert!(
            bc.is_session_transitioning.load(Ordering::SeqCst),
            "Duplicate start_session must preserve active is_session_transitioning flag"
        );
        assert!(BoothController::should_activate_backdrop(300, 300));
        assert!(!BoothController::should_activate_backdrop(299, 300));
        assert!(!BoothController::should_activate_backdrop(999, 0));

        drop(cfg_guard);
        for _ in 0..80 {
            if !bc.is_session_running.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!bc.is_session_running.load(Ordering::SeqCst));
        assert!(!bc.is_session_transitioning.load(Ordering::SeqCst));
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_print_current_without_active_session_resets_busy() {
        let (bc, _, test_dir) = make_test_booth(TemplateConfig::default_templates());
        bc.handle_print_current(1);
        assert!(bc.is_printing_busy.load(Ordering::SeqCst));

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !bc.is_printing_busy.load(Ordering::SeqCst),
            "is_printing_busy must reset promptly when no active session exists"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_print_current_double_tap_with_active_session_and_slow_printer() {
        let calls = Arc::new(AtomicUsize::new(0));
        let prn = Box::new(SlowTestPrinter {
            calls: calls.clone(),
            delay_ms: 140,
        });
        let (bc, _, test_dir) =
            make_test_booth_with(TemplateConfig::default_templates(), Box::new(MockCamera::new()), prn);
        {
            let mut act = bc.active_session.lock().await;
            *act = Some(ActiveSessionData {
                session_id: "sess-active-print".into(),
                composite_path: test_dir.join("comp.jpg"),
                is_strip_2x6: false,
                customer_name: "Test".into(),
                customer_phone: String::new(),
            });
        }

        bc.handle_print_current(1);
        assert!(bc.is_printing_busy.load(Ordering::SeqCst));
        // Second tap while printing is in-flight must be ignored
        bc.handle_print_current(1);

        for _ in 0..80 {
            if !bc.is_printing_busy.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "Double-tapping PRINT PHOTO must only dispatch 1 print job"
        );
        assert!(
            !bc.is_printing_busy.load(Ordering::SeqCst),
            "is_printing_busy must reset after active session print finishes"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }
}
