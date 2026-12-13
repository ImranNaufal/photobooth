use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::controllers::AdminController;
use crate::models::session_model::PrintStatsSummary;
use crate::models::{AppConfig, EventConfig, SessionModel, TemplateConfig, EVENTS_FILE_PATH};
use crate::services::{CameraProvider, PrinterProvider, QrService, WebService};
use crate::{AppState, AppWindow, EventHistoryItem, EventListItem};

#[derive(Clone, Copy)]
enum UiBusyFlag {
    LaunchingBooth,
    PrintingBusy,
}

struct BusyFlagGuard {
    flag: Arc<AtomicBool>,
    window: slint::Weak<AppWindow>,
    ui_flag: UiBusyFlag,
}

impl Drop for BusyFlagGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
        let win = self.window.clone();
        let ui_flag = self.ui_flag;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = win.upgrade() {
                match ui_flag {
                    UiBusyFlag::LaunchingBooth => w.set_is_launching_booth(false),
                    UiBusyFlag::PrintingBusy => w.set_is_printing_busy(false),
                }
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

pub struct EventController {
    window: slint::Weak<AppWindow>,
    config: Arc<RwLock<AppConfig>>,
    events: Arc<RwLock<Vec<EventConfig>>>,
    templates: Arc<RwLock<Vec<TemplateConfig>>>,
    session_model: Arc<SessionModel>,
    camera_provider: Arc<RwLock<Box<dyn CameraProvider>>>,
    printer_provider: Arc<RwLock<Box<dyn PrinterProvider>>>,
    web_service: Arc<WebService>,
    filter_query: Arc<RwLock<String>>,
    filter_archived: Arc<RwLock<bool>>,
    filter_page: Arc<RwLock<usize>>,
    history_cache: Arc<RwLock<Vec<EventHistoryItem>>>,
    is_launching: Arc<AtomicBool>,
    is_reprinting: Arc<AtomicBool>,
    filter_seq: Arc<AtomicU64>,
    history_seq: Arc<AtomicU64>,
    history_load_seq: Arc<AtomicU64>,
    #[cfg(test)]
    filter_start_gates: Arc<std::sync::Mutex<std::collections::HashMap<u64, Arc<SeqGate>>>>,
    #[cfg(test)]
    filter_pre_commit_gates: Arc<std::sync::Mutex<std::collections::HashMap<u64, Arc<SeqGate>>>>,
}

impl EventController {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        window: slint::Weak<AppWindow>,
        config: Arc<RwLock<AppConfig>>,
        events: Arc<RwLock<Vec<EventConfig>>>,
        templates: Arc<RwLock<Vec<TemplateConfig>>>,
        session_model: Arc<SessionModel>,
        camera_provider: Arc<RwLock<Box<dyn CameraProvider>>>,
        printer_provider: Arc<RwLock<Box<dyn PrinterProvider>>>,
        web_service: Arc<WebService>,
    ) -> Self {
        Self {
            window,
            config,
            events,
            templates,
            session_model,
            camera_provider,
            printer_provider,
            web_service,
            filter_query: Arc::new(RwLock::new(String::new())),
            filter_archived: Arc::new(RwLock::new(false)),
            filter_page: Arc::new(RwLock::new(0)),
            history_cache: Arc::new(RwLock::new(Vec::new())),
            is_launching: Arc::new(AtomicBool::new(false)),
            is_reprinting: Arc::new(AtomicBool::new(false)),
            filter_seq: Arc::new(AtomicU64::new(0)),
            history_seq: Arc::new(AtomicU64::new(0)),
            history_load_seq: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            filter_start_gates: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            #[cfg(test)]
            filter_pre_commit_gates: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    fn collect_print_stats(
        sm: &SessionModel,
        existing_events: &[EventConfig],
        event_id: &str,
    ) -> (PrintStatsSummary, i32, i32) {
        let existing_ids: Vec<String> = existing_events.iter().map(|e| e.id.clone()).collect();
        let global = sm.global_print_stats_for_events(&existing_ids);
        let (ev_sessions, ev_prints) = if event_id.is_empty() {
            (0, 0)
        } else {
            sm.count_event_stats(event_id)
        };
        (global, ev_sessions as i32, ev_prints as i32)
    }

    fn apply_print_stats(w: &AppWindow, global: PrintStatsSummary, ev_sessions: i32, ev_prints: i32) {
        w.set_total_prints_all(global.total_prints_all as i32);
        w.set_total_prints_today(global.total_prints_today as i32);
        w.set_active_event_sessions(ev_sessions);
        w.set_active_event_prints(ev_prints);
    }

    fn build_filtered_page(
        ev_list: &[EventConfig],
        tmpl_list: &[TemplateConfig],
        session_model: &SessionModel,
        query: &str,
        show_archived: bool,
        requested_page: usize,
    ) -> (Vec<EventListItem>, i32, i32, i32) {
        const PAGE_SIZE: usize = 5;
        let q = query.trim().to_ascii_lowercase();
        let filtered: Vec<&EventConfig> = ev_list
            .iter()
            .filter(|ev| ev.archived == show_archived)
            .filter(|ev| {
                q.is_empty()
                    || ev.name.to_ascii_lowercase().contains(&q)
                    || ev.folder_name.to_ascii_lowercase().contains(&q)
            })
            .collect();

        let total_filtered = filtered.len();
        let total_pages = ((total_filtered + PAGE_SIZE - 1) / PAGE_SIZE).max(1);
        let page = requested_page.min(total_pages - 1);
        let start = page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(total_filtered);

        let items = filtered[start..end]
            .iter()
            .map(|ev| {
                let (session_count, printed_count) = session_model.count_event_stats(&ev.id);
                let tmpl_name = tmpl_list
                    .iter()
                    .find(|t| t.id == ev.active_template_id)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| ev.active_template_id.clone());
                let short_date = ev.created_at.get(0..10).unwrap_or("").to_string();
                EventListItem {
                    id: ev.id.clone().into(),
                    name: ev.name.clone().into(),
                    folder_name: ev.folder_name.clone().into(),
                    paper_size: ev.paper_size.clone().into(),
                    orientation: ev.orientation.clone().into(),
                    template_name: tmpl_name.into(),
                    template_count: ev.effective_template_ids().len() as i32,
                    session_count: session_count as i32,
                    printed_count: printed_count as i32,
                    created_date: short_date.into(),
                    archived: ev.archived,
                }
            })
            .collect();

        (items, page as i32, total_pages as i32, total_filtered as i32)
    }

    pub fn handle_filter_events(&self, query: String, show_archived: bool, page: i32) {
        let seq = self.filter_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let filter_seq = self.filter_seq.clone();
        let fq = self.filter_query.clone();
        let fa = self.filter_archived.clone();
        let fp = self.filter_page.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let session_model = self.session_model.clone();
        let window_weak = self.window.clone();
        #[cfg(test)]
        let start_gate = self
            .filter_start_gates
            .lock()
            .ok()
            .and_then(|mut m| m.remove(&seq));
        #[cfg(test)]
        let pre_commit_gate = self
            .filter_pre_commit_gates
            .lock()
            .ok()
            .and_then(|mut m| m.remove(&seq));

        tokio::spawn(async move {
            #[cfg(test)]
            if let Some(g) = start_gate {
                g.notify_reached_and_wait().await;
            }

            if filter_seq.load(Ordering::SeqCst) != seq {
                return;
            }
            let req_page = page.max(0) as usize;

            let ev_list = events_lock.read().await.clone();
            let tmpl_list = templates_lock.read().await.clone();
            if filter_seq.load(Ordering::SeqCst) != seq {
                return;
            }

            let sm = session_model.clone();
            let query_clone = query.clone();
            let (ui_items, actual_page, total_pages, total_count) =
                tokio::task::spawn_blocking(move || {
                    Self::build_filtered_page(
                        &ev_list,
                        &tmpl_list,
                        &sm,
                        &query_clone,
                        show_archived,
                        req_page,
                    )
                })
                .await
                .unwrap_or_default();

            #[cfg(test)]
            if let Some(g) = pre_commit_gate {
                g.notify_reached_and_wait().await;
            }

            {
                let mut fq_w = fq.write().await;
                let mut fa_w = fa.write().await;
                let mut fp_w = fp.write().await;
                if filter_seq.load(Ordering::SeqCst) != seq {
                    return;
                }
                *fq_w = query;
                *fa_w = show_archived;
                *fp_w = actual_page as usize;
            }

            let _ = slint::invoke_from_event_loop(move || {
                if filter_seq.load(Ordering::SeqCst) != seq {
                    return;
                }
                if let Some(w) = window_weak.upgrade() {
                    w.set_event_list(Rc::new(slint::VecModel::from(ui_items)).into());
                    w.set_event_page(actual_page);
                    w.set_event_total_pages(total_pages);
                    w.set_event_total_filtered(total_count);
                }
            });
        });
    }

    /// Syncs the Event Hub list and active event metadata to Slint UI.
    pub fn refresh_event_hub(&self) {
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let session_model = self.session_model.clone();
        let fq = self.filter_query.clone();
        let fa = self.filter_archived.clone();
        let fp = self.filter_page.clone();

        tokio::spawn(async move {
            let cfg = config_lock.read().await.clone();
            let ev_list = events_lock.read().await.clone();
            let tmpl_list = templates_lock.read().await.clone();
            let query = fq.read().await.clone();
            let show_archived = *fa.read().await;
            let req_page = *fp.read().await;

            let active_id = if ev_list.iter().any(|e| e.id == cfg.active_event_id) {
                cfg.active_event_id.clone()
            } else {
                ev_list.first().map(|e| e.id.clone()).unwrap_or_default()
            };

            let active_ev = ev_list.iter().find(|e| e.id == active_id).cloned();

            let ev_list_bg = ev_list;
            let tmpl_list_bg = tmpl_list;
            let sm_bg = session_model.clone();
            let active_id_for_stats = active_id.clone();
            let (ui_items, actual_page, total_pages, total_count, global_stats, active_shots, active_prints) =
                tokio::task::spawn_blocking(move || {
                    let (items, pg, tp, tc) = Self::build_filtered_page(
                        &ev_list_bg,
                        &tmpl_list_bg,
                        &sm_bg,
                        &query,
                        show_archived,
                        req_page,
                    );
                    let (g, s, p) = Self::collect_print_stats(&sm_bg, &ev_list_bg, &active_id_for_stats);
                    (items, pg, tp, tc, g, s, p)
                })
                .await
                .unwrap_or_default();

            let win_for_tmpls = window_weak.clone();
            let active_ev_backdrop = active_ev.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    let model = Rc::new(slint::VecModel::from(ui_items));
                    w.set_event_list(model.into());
                    w.set_event_page(actual_page);
                    w.set_event_total_pages(total_pages);
                    w.set_event_total_filtered(total_count);
                    Self::apply_print_stats(&w, global_stats, active_shots, active_prints);
                    w.set_selected_event_id(active_id.into());
                    if let Some(ev) = active_ev {
                        w.set_active_event_name(ev.name.into());
                        w.set_active_event_folder(ev.folder_name.into());
                        w.set_active_paper_size(ev.paper_size.into());
                        w.set_active_orientation(ev.orientation.into());
                        w.set_active_template_id(ev.active_template_id.into());
                        w.set_active_event_archived(ev.archived);
                    }
                }
            });
            if let Some(ev_backdrop) = active_ev_backdrop {
                AdminController::sync_event_backdrop_ui(&win_for_tmpls, &ev_backdrop, false)
                    .await;
            }
            AdminController::sync_event_templates_ui(
                &win_for_tmpls,
                &config_lock,
                &events_lock,
                &templates_lock,
            )
            .await;
        });
    }

    pub fn handle_create_event(&self, name: String, paper_size: String, orientation: String) {
        if name.trim().is_empty() {
            let win = self.window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = win.upgrade() {
                    w.set_new_event_name("".into());
                    w.set_show_new_event_name_error(true);
                    w.set_status_message("Please enter an event name first.".into());
                }
            });
            return;
        }
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let session_model = self.session_model.clone();
        let window_weak = self.window.clone();
        let fq = self.filter_query.clone();
        let fa = self.filter_archived.clone();
        let fp = self.filter_page.clone();
        let filter_seq = self.filter_seq.clone();

        tokio::spawn(async move {
            let tmpl_id = {
                let tmpls = templates_lock.read().await;
                tmpls
                    .iter()
                    .find(|t| {
                        t.effective_paper_size().eq_ignore_ascii_case(&paper_size)
                            && t.effective_orientation().eq_ignore_ascii_case(&orientation)
                    })
                    .or_else(|| {
                        tmpls.iter().find(|t| {
                            t.effective_paper_size().eq_ignore_ascii_case(&paper_size)
                        })
                    })
                    .or_else(|| tmpls.first())
                    .map(|t| t.id.clone())
                    .unwrap_or_else(|| "default-4r-3pose".to_string())
            };

            let new_ev = EventConfig::new(&name, &paper_size, &orientation, &tmpl_id);
            let ev_for_dirs = new_ev.clone();
            if let Ok(Err(e)) = tokio::task::spawn_blocking(move || ev_for_dirs.ensure_dirs()).await {
                error!("Failed to create event directories: {:?}", e);
            }
            info!("Created new event '{}' -> {:?}", new_ev.name, new_ev.base_dir());

            let new_id = new_ev.id.clone();
            let evs_snapshot = {
                let mut ev_list = events_lock.write().await;
                ev_list.insert(0, new_ev.clone());
                ev_list.clone()
            };
            if let Ok(Err(e)) = tokio::task::spawn_blocking(move || {
                EventConfig::save_all(&evs_snapshot, EVENTS_FILE_PATH)
            })
            .await
            {
                error!("Failed to save events.json: {:?}", e);
            }

            let cfg_snapshot = {
                let mut cfg = config_lock.write().await;
                cfg.active_event_id = new_id.clone();
                cfg.active_template_id = tmpl_id;
                cfg.clone()
            };
            let _ = tokio::task::spawn_blocking(move || cfg_snapshot.save()).await;

            // Reset filter state only after valid event creation succeeds
            {
                let mut fq_w = fq.write().await;
                let mut fa_w = fa.write().await;
                let mut fp_w = fp.write().await;
                filter_seq.fetch_add(1, Ordering::SeqCst);
                *fq_w = String::new();
                *fa_w = false;
                *fp_w = 0;
            }

            // Refresh UI list using current filter (reset to Active page 0 so newly created event is at top)
            let ev_list = events_lock.read().await.clone();
            let tmpl_list = templates_lock.read().await.clone();
            let sm_bg = session_model.clone();
            let new_id_for_stats = new_id.clone();
            let (ui_items, actual_page, total_pages, total_count, global_stats, active_shots, active_prints) =
                tokio::task::spawn_blocking(move || {
                    let (items, pg, tp, tc) =
                        Self::build_filtered_page(&ev_list, &tmpl_list, &sm_bg, "", false, 0);
                    let (g, s, p) = Self::collect_print_stats(&sm_bg, &ev_list, &new_id_for_stats);
                    (items, pg, tp, tc, g, s, p)
                })
                .await
                .unwrap_or_default();

            let win_for_tmpls = window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    let model = Rc::new(slint::VecModel::from(ui_items));
                    w.set_event_list(model.into());
                    w.set_event_page(actual_page);
                    w.set_event_total_pages(total_pages);
                    w.set_event_total_filtered(total_count);
                    Self::apply_print_stats(&w, global_stats, active_shots, active_prints);
                    w.set_selected_event_id(new_id.into());
                    w.set_active_event_name(new_ev.name.into());
                    w.set_active_event_folder(new_ev.folder_name.into());
                    w.set_active_paper_size(new_ev.paper_size.into());
                    w.set_active_orientation(new_ev.orientation.into());
                    w.set_active_template_id(new_ev.active_template_id.into());
                    w.set_active_event_archived(false);
                    w.set_event_search_query("".into());
                    w.set_event_show_archived_tab(false);
                    w.set_new_event_name("".into());
                    w.set_show_new_event_name_error(false);
                    w.set_status_message("Event created!".into());
                }
            });
            AdminController::sync_event_templates_ui(
                &win_for_tmpls,
                &config_lock,
                &events_lock,
                &templates_lock,
            )
            .await;
        });
    }

    pub fn handle_select_event(&self, event_id: String) {
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let session_model = self.session_model.clone();
        let window_weak = self.window.clone();

        tokio::spawn(async move {
            let (selected, ev_list_snapshot) = {
                let ev_list = events_lock.read().await;
                (ev_list.iter().find(|e| e.id == event_id).cloned(), ev_list.clone())
            };

            if let Some(ev) = selected {
                let cfg_snapshot = {
                    let mut cfg = config_lock.write().await;
                    cfg.active_event_id = ev.id.clone();
                    cfg.active_template_id = ev.active_template_id.clone();
                    cfg.clone()
                };
                let ev_id_stats = ev.id.clone();
                let (global_stats, active_shots, active_prints) =
                    tokio::task::spawn_blocking(move || {
                        let _ = cfg_snapshot.save();
                        Self::collect_print_stats(&session_model, &ev_list_snapshot, &ev_id_stats)
                    })
                    .await
                    .unwrap_or_default();

                let win_for_tmpls = window_weak.clone();
                let ev_for_backdrop = ev.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_selected_event_id(ev.id.into());
                        w.set_active_event_name(ev.name.into());
                        w.set_active_event_folder(ev.folder_name.into());
                        w.set_active_paper_size(ev.paper_size.into());
                        w.set_active_orientation(ev.orientation.into());
                        w.set_active_template_id(ev.active_template_id.into());
                        w.set_active_event_archived(ev.archived);
                        Self::apply_print_stats(&w, global_stats, active_shots, active_prints);
                    }
                });
                AdminController::sync_event_backdrop_ui(&win_for_tmpls, &ev_for_backdrop, false)
                    .await;
                AdminController::sync_event_templates_ui(
                    &win_for_tmpls,
                    &config_lock,
                    &events_lock,
                    &templates_lock,
                )
                .await;
            }
        });
    }

    pub fn handle_launch_event(&self, event_id: String, force_continue: bool) {
        if self
            .is_launching
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            warn!("Booth launch already in progress. Ignoring duplicate tap.");
            return;
        }

        let is_launching = self.is_launching.clone();
        let config_lock = self.config.clone();
        let events_lock = self.events.clone();
        let camera_provider = self.camera_provider.clone();
        let printer_provider = self.printer_provider.clone();
        let window_weak = self.window.clone();

        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_launching_booth(true);
                    w.set_status_message("Checking hardware...".into());
                }
            }
        });

        tokio::spawn(async move {
            let _guard = BusyFlagGuard {
                flag: is_launching.clone(),
                window: window_weak.clone(),
                ui_flag: UiBusyFlag::LaunchingBooth,
            };

            let (is_hw, printer_name) = {
                let cfg = config_lock.read().await;
                (cfg.hardware_mode, cfg.printer_name.clone())
            };

            if is_hw && !force_continue {
                let cam_lock = camera_provider.clone();
                let prn_lock = printer_provider.clone();
                let (cam_ok, prn_ok, prn_status) = tokio::task::spawn_blocking(move || {
                    let cam_ok = cam_lock.blocking_read().is_healthy();
                    let prn_res = prn_lock.blocking_read().check_status(false);
                    match prn_res {
                        Ok(s) => {
                            let ok = s.to_ascii_lowercase().starts_with("ready");
                            (cam_ok, ok, s)
                        }
                        Err(e) => (cam_ok, false, format!("{}", e)),
                    }
                })
                .await
                .unwrap_or((false, false, "Check failed".to_string()));

                if !cam_ok || !prn_ok {
                    let cam_text = if cam_ok {
                        "Connected (Canon EOS 700D)".to_string()
                    } else {
                        "NOT DETECTED — Check USB cable / Camera power".to_string()
                    };
                    let prn_text = if prn_ok {
                        format!("Ready ({})", printer_name)
                    } else {
                        format!("NOT READY ({}) — {}", printer_name, prn_status)
                    };
                    drop(_guard);
                    let win = window_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = win.upgrade() {
                            w.set_hw_camera_ok(cam_ok);
                            w.set_hw_camera_text(cam_text.into());
                            w.set_hw_printer_ok(prn_ok);
                            w.set_hw_printer_text(prn_text.into());
                            w.set_hw_warning_visible(true);
                            w.set_status_message("".into());
                        }
                    });
                    return;
                }
            }

            let selected = {
                let ev_list = events_lock.read().await;
                ev_list
                    .iter()
                    .find(|e| e.id == event_id)
                    .cloned()
                    .or_else(|| ev_list.first().cloned())
            };

            if let Some(ev) = selected {
                let ev_for_dir = ev.clone();
                let _ = tokio::task::spawn_blocking(move || ev_for_dir.ensure_dirs()).await;
                let cfg_to_save = {
                    let mut cfg = config_lock.write().await;
                    cfg.active_event_id = ev.id.clone();
                    cfg.active_template_id = ev.active_template_id.clone();
                    cfg.clone()
                };
                let _ = tokio::task::spawn_blocking(move || cfg_to_save.save()).await;

                let ev_for_backdrop = ev.clone();
                AdminController::sync_event_backdrop_ui(&window_weak, &ev_for_backdrop, true).await;

                info!("Launching booth for event '{}' ({})", ev.name, ev.folder_name);
                drop(_guard);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_hw_warning_visible(false);
                        w.set_selected_event_id(ev.id.into());
                        w.set_active_event_name(ev.name.into());
                        w.set_active_event_folder(ev.folder_name.into());
                        w.set_active_paper_size(ev.paper_size.into());
                        w.set_active_orientation(ev.orientation.into());
                        w.set_active_template_id(ev.active_template_id.into());
                        w.set_customer_name("".into());
                        w.set_customer_phone("".into());
                        w.set_show_customer_name_error(false);
                        w.set_status_message("".into());
                        w.set_current_state(AppState::Idle);
                    }
                });
            } else {
                drop(_guard);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message("No event selected to launch.".into());
                    }
                });
            }
        });
    }

    pub fn handle_return_to_event_hub(&self) {
        self.refresh_event_hub();
        let window_weak = self.window.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = window_weak.upgrade() {
                w.set_status_message("".into());
                w.set_current_state(AppState::EventHub);
            }
        });
    }

    pub fn handle_load_event_history(&self, event_id: String) {
        let load_seq = self.history_load_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let preview_seq = self.history_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let history_load_seq = self.history_load_seq.clone();
        let history_seq = self.history_seq.clone();
        let history_cache = self.history_cache.clone();
        let window_weak = self.window.clone();
        let events_lock = self.events.clone();
        let templates_lock = self.templates.clone();
        let session_model = self.session_model.clone();
        let web_service = self.web_service.clone();

        // Clear any stale list, selection, preview, and QR from a previously viewed event immediately
        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_selected_history_index(-1);
                    w.set_history_search_query("".into());
                    w.set_event_history_items(slint::ModelRc::default());
                    w.set_history_total_prints(0);
                    w.set_history_copies_text("1".into());
                    w.set_history_preview_image(slint::Image::default());
                    w.set_history_qr_image(slint::Image::default());
                }
            }
        });

        tokio::spawn(async move {
            let ev = {
                let evs = events_lock.read().await;
                evs.iter().find(|e| e.id == event_id).cloned()
            };
            let raw_dir = ev.as_ref().map(|e| e.raw_dir()).unwrap_or_else(|| PathBuf::from("output/raw"));
            let tmpls = templates_lock.read().await.clone();
            let sm = session_model.clone();
            let ws = web_service.clone();
            let ev_id_clone = event_id.clone();

            let items: Vec<EventHistoryItem> = tokio::task::spawn_blocking(move || {
                let sessions = sm.list_by_event(&ev_id_clone).unwrap_or_default();
                sessions
                    .iter()
                    .map(|s| {
                        let tmpl_opt = tmpls.iter().find(|t| t.id == s.template_id);
                        let tmpl_name = if !s.template_name.trim().is_empty() {
                            TemplateConfig::normalize_base_name(&s.template_name)
                        } else {
                            tmpl_opt
                                .map(|t| TemplateConfig::normalize_base_name(&t.name))
                                .unwrap_or_else(|| "Custom Template".to_string())
                        };
                        let tmpl_paper = if !s.template_paper.trim().is_empty() {
                            s.template_paper.clone()
                        } else {
                            tmpl_opt
                                .map(|t| t.effective_paper_size().to_string())
                                .unwrap_or_else(|| "4R".to_string())
                        };
                        let is_strip = tmpl_paper.eq_ignore_ascii_case("2R")
                            || tmpl_opt.map(|t| t.is_strip_2x6).unwrap_or(false);
                        let r1 = raw_dir.join(format!("session_{}_pose_1.jpg", s.id));
                        let r2 = raw_dir.join(format!("session_{}_pose_2.jpg", s.id));
                        let r3 = raw_dir.join(format!("session_{}_pose_3.jpg", s.id));
                        let share = ws.get_share_url(&s.id);
                        let short_ts = s.created_at.get(0..19).unwrap_or(&s.created_at).replace('T', " ");
                        EventHistoryItem {
                            session_id: s.id.clone().into(),
                            created_at: short_ts.into(),
                            customer_name: s.customer_name.clone().into(),
                            customer_phone: s.customer_phone.clone().into(),
                            template_name: tmpl_name.into(),
                            template_paper: tmpl_paper.into(),
                            composite_path: s.composite_path.clone().into(),
                            raw_pose_1: if r1.exists() { r1.to_string_lossy().to_string() } else { String::new() }.into(),
                            raw_pose_2: if r2.exists() { r2.to_string_lossy().to_string() } else { String::new() }.into(),
                            raw_pose_3: if r3.exists() { r3.to_string_lossy().to_string() } else { String::new() }.into(),
                            share_url: share.into(),
                            printed_copies: s.printed_copies as i32,
                            is_strip,
                        }
                    })
                    .collect()
            })
            .await
            .unwrap_or_default();

            if history_load_seq.load(Ordering::SeqCst) != load_seq {
                return;
            }

            {
                let mut cache = history_cache.write().await;
                *cache = items.clone();
            }

            let first_comp = items.first().map(|i| i.composite_path.to_string());
            let first_url = items.first().map(|i| i.share_url.to_string());

            let history_total_prints: i32 = items.iter().map(|i| i.printed_copies).sum();
            let has_items = !items.is_empty();
            let win_for_preview = window_weak.clone();
            let load_seq_check = history_load_seq.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if load_seq_check.load(Ordering::SeqCst) != load_seq {
                    return;
                }
                if let Some(w) = window_weak.upgrade() {
                    w.set_event_history_items(Rc::new(slint::VecModel::from(items)).into());
                    w.set_history_total_prints(history_total_prints);
                    w.set_selected_history_index(if has_items { 0 } else { -1 });
                    if !has_items {
                        w.set_history_preview_image(slint::Image::default());
                        w.set_history_qr_image(slint::Image::default());
                    }
                }
            });

            if let (Some(comp), Some(url)) = (first_comp, first_url) {
                Self::push_history_preview(&win_for_preview, comp, url, &history_seq, preview_seq)
                    .await;
            }
        });
    }

    /// Filters cached event history items by customer name, phone, template name, or paper type.
    pub fn filter_history_items(all: &[EventHistoryItem], query: &str) -> Vec<EventHistoryItem> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return all.to_vec();
        }
        all.iter()
            .filter(|item| {
                item.customer_name.to_lowercase().contains(&q)
                    || item.customer_phone.to_lowercase().contains(&q)
                    || item.template_name.to_lowercase().contains(&q)
                    || item.template_paper.to_lowercase().contains(&q)
                    || item.created_at.to_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }

    pub fn handle_filter_history(&self, query: String) {
        let history_cache = self.history_cache.clone();
        let history_seq = self.history_seq.clone();
        let window_weak = self.window.clone();
        let preview_seq = self.history_seq.fetch_add(1, Ordering::SeqCst) + 1;

        tokio::spawn(async move {
            let filtered = {
                let cache = history_cache.read().await;
                Self::filter_history_items(&cache, &query)
            };
            let first_comp = filtered.first().map(|i| i.composite_path.to_string());
            let first_url = filtered.first().map(|i| i.share_url.to_string());
            let has_items = !filtered.is_empty();
            let win_for_preview = window_weak.clone();

            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_event_history_items(Rc::new(slint::VecModel::from(filtered)).into());
                    w.set_selected_history_index(if has_items { 0 } else { -1 });
                    if !has_items {
                        w.set_history_preview_image(slint::Image::default());
                        w.set_history_qr_image(slint::Image::default());
                    }
                }
            });

            if let (Some(comp), Some(url)) = (first_comp, first_url) {
                Self::push_history_preview(&win_for_preview, comp, url, &history_seq, preview_seq)
                    .await;
            }
        });
    }

    pub fn handle_select_history_session(&self, composite_path: String, share_url: String) {
        let seq = self.history_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let history_seq = self.history_seq.clone();
        let window_weak = self.window.clone();
        tokio::spawn(async move {
            Self::push_history_preview(&window_weak, composite_path, share_url, &history_seq, seq)
                .await;
        });
    }

    async fn push_history_preview(
        window_weak: &slint::Weak<AppWindow>,
        composite_path: String,
        share_url: String,
        history_seq: &Arc<AtomicU64>,
        seq: u64,
    ) {
        let preview_res = tokio::task::spawn_blocking(move || {
            let p = PathBuf::from(&composite_path);
            let img_opt = image::open(&p).ok().map(|dyn_img| {
                let resized = dyn_img.resize(480, 480, image::imageops::FilterType::Triangle);
                let rgb = resized.to_rgb8();
                let (w, h) = rgb.dimensions();
                (rgb.into_raw(), w, h)
            });
            let qr_opt = QrService::generate_qr_rgb8(&share_url, 220).ok();
            (img_opt, qr_opt)
        })
        .await
        .ok();

        if history_seq.load(Ordering::SeqCst) != seq {
            return;
        }

        let win = window_weak.clone();
        let seq_flag = history_seq.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if seq_flag.load(Ordering::SeqCst) != seq {
                return;
            }
            if let Some(w) = win.upgrade() {
                if let Some((img_opt, qr_opt)) = preview_res {
                    if let Some((raw, iw, ih)) = img_opt {
                        let mut buf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(iw, ih);
                        if buf.make_mut_bytes().len() == raw.len() {
                            buf.make_mut_bytes().copy_from_slice(&raw);
                            w.set_history_preview_image(slint::Image::from_rgb8(buf));
                        }
                    } else {
                        w.set_history_preview_image(slint::Image::default());
                    }
                    if let Some((qr_raw, qw, qh)) = qr_opt {
                        let mut qbuf = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(qw, qh);
                        if qbuf.make_mut_bytes().len() == qr_raw.len() {
                            qbuf.make_mut_bytes().copy_from_slice(&qr_raw);
                            w.set_history_qr_image(slint::Image::from_rgb8(qbuf));
                        }
                    } else {
                        w.set_history_qr_image(slint::Image::default());
                    }
                } else {
                    w.set_history_preview_image(slint::Image::default());
                    w.set_history_qr_image(slint::Image::default());
                }
            }
        });
    }

    pub fn handle_open_event_folder(&self, event_id: String) {
        let events_lock = self.events.clone();
        let window_weak = self.window.clone();
        tokio::spawn(async move {
            let dir = {
                let evs = events_lock.read().await;
                evs.iter()
                    .find(|e| e.id == event_id)
                    .map(|e| e.base_dir())
                    .unwrap_or_else(|| PathBuf::from("output/events"))
            };
            let res = tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                std::fs::create_dir_all(&dir)?;
                std::process::Command::new("explorer.exe").arg(&dir).spawn()?;
                Ok(())
            })
            .await;

            if !matches!(res, Ok(Ok(()))) {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = window_weak.upgrade() {
                        w.set_status_message("Could not open event folder.".into());
                    }
                });
            }
        });
    }

    pub fn handle_open_file_in_viewer(&self, file_path: String) {
        if file_path.trim().is_empty() {
            let win = self.window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = win.upgrade() {
                    w.set_status_message("No file available to open.".into());
                }
            });
            return;
        }
        let win = self.window.clone();
        tokio::task::spawn_blocking(move || {
            let clean = file_path.replace('/', "\\");
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::process::CommandExt;
                if let Err(e) = std::process::Command::new("cmd")
                    .args(["/C", "start", "", &clean])
                    .creation_flags(0x08000000)
                    .spawn()
                {
                    let msg = format!("Failed to open file viewer: {}", e);
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = win.upgrade() {
                            w.set_status_message(msg.into());
                        }
                    });
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = (win, clean);
            }
        });
    }

    pub fn handle_reprint_history_item(&self, composite_path: String, is_strip: bool, copies: i32) {
        if self
            .is_reprinting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            info!("Ignored duplicate history reprint tap while printer is busy.");
            return;
        }

        let safe_copies = copies.clamp(1, 99);
        let is_reprinting = self.is_reprinting.clone();
        let printer_provider = self.printer_provider.clone();
        let session_model = self.session_model.clone();
        let events_lock = self.events.clone();
        let history_cache = self.history_cache.clone();
        let window_weak = self.window.clone();

        if composite_path.trim().is_empty() {
            is_reprinting.store(false, Ordering::SeqCst);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_is_printing_busy(false);
                    w.set_status_message("No edited photo available to reprint.".into());
                }
            });
            return;
        }

        let sending_msg = if safe_copies == 1 {
            "Sending reprint to printer...".to_string()
        } else {
            format!("Sending {} reprint copies to printer...", safe_copies)
        };
        let _ = slint::invoke_from_event_loop({
            let win = window_weak.clone();
            move || {
                if let Some(w) = win.upgrade() {
                    w.set_is_printing_busy(true);
                    w.set_status_message(sending_msg.into());
                }
            }
        });

        tokio::spawn(async move {
            let _guard = BusyFlagGuard {
                flag: is_reprinting.clone(),
                window: window_weak.clone(),
                ui_flag: UiBusyFlag::PrintingBusy,
            };

            let p = PathBuf::from(&composite_path);
            let prn_lock = printer_provider.clone();
            let print_res = tokio::task::spawn_blocking(move || {
                let prn = prn_lock.blocking_read();
                prn.print_image(&p, is_strip, safe_copies as u8)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("Reprint task panicked: {}", e)));

            let printed_ok = print_res.is_ok();
            let msg = match &print_res {
                Ok(_) => {
                    if safe_copies == 1 {
                        "Reprint sent to printer!".to_string()
                    } else {
                        format!("{} reprint copies sent to printer!", safe_copies)
                    }
                }
                Err(e) => format!("Reprint failed: {}", e),
            };

            let global_stats_opt = if printed_ok {
                let sm = session_model.clone();
                let comp_clone = composite_path.clone();
                let existing_ids: Vec<String> = events_lock
                    .read()
                    .await
                    .iter()
                    .map(|e| e.id.clone())
                    .collect();
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = sm.add_printed_copies_by_composite(&comp_clone, safe_copies as u32) {
                        error!("Failed to increment reprinted copies in DB: {:?}", e);
                    }
                    sm.global_print_stats_for_events(&existing_ids)
                })
                .await
                .ok()
            } else {
                None
            };

            let cached_hist_total = if printed_ok {
                let mut cache = history_cache.write().await;
                for item in cache.iter_mut() {
                    if item.composite_path.as_str() == composite_path {
                        item.printed_copies += safe_copies;
                    }
                }
                Some(cache.iter().map(|i| i.printed_copies).sum::<i32>())
            } else {
                None
            };

            drop(_guard);
            let comp_for_ui = composite_path.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_status_message(msg.into());
                    if printed_ok {
                        use slint::Model;
                        let model = w.get_event_history_items();
                        let mut updated: Vec<EventHistoryItem> = model.iter().collect();
                        for item in &mut updated {
                            if item.composite_path.as_str() == comp_for_ui {
                                item.printed_copies += safe_copies;
                            }
                        }
                        let new_hist_total: i32 = cached_hist_total
                            .unwrap_or_else(|| updated.iter().map(|i| i.printed_copies).sum());
                        w.set_event_history_items(Rc::new(slint::VecModel::from(updated)).into());
                        w.set_history_total_prints(new_hist_total);

                        if let Some(gs) = global_stats_opt {
                            w.set_total_prints_all(gs.total_prints_all as i32);
                            w.set_total_prints_today(gs.total_prints_today as i32);
                        }
                        w.set_active_event_prints(w.get_active_event_prints() + safe_copies);

                        let selected_id = w.get_selected_event_id().to_string();
                        if !selected_id.is_empty() {
                            let ev_model = w.get_event_list();
                            let mut ev_updated: Vec<EventListItem> = ev_model.iter().collect();
                            for ev in &mut ev_updated {
                                if ev.id.as_str() == selected_id {
                                    ev.printed_count += safe_copies;
                                }
                            }
                            w.set_event_list(Rc::new(slint::VecModel::from(ev_updated)).into());
                        }
                    }
                }
            });
        });
    }

    pub fn handle_toggle_archive_event(&self, event_id: String) {
        let events_lock = self.events.clone();
        let window_weak = self.window.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let session_model = self.session_model.clone();
        let fq = self.filter_query.clone();
        let fa = self.filter_archived.clone();
        let fp = self.filter_page.clone();

        tokio::spawn(async move {
            let mut found = false;
            let mut new_archived = false;
            let evs_snapshot = {
                let mut evs = events_lock.write().await;
                if let Some(ev) = evs.iter_mut().find(|e| e.id == event_id) {
                    ev.archived = !ev.archived;
                    new_archived = ev.archived;
                    found = true;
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

            let ev_list = events_lock.read().await.clone();
            let tmpl_list = templates_lock.read().await.clone();
            let query = fq.read().await.clone();
            let show_archived = *fa.read().await;
            let req_page = *fp.read().await;
            let sm_bg = session_model.clone();
            let (ui_items, actual_page, total_pages, total_count) =
                tokio::task::spawn_blocking(move || {
                    Self::build_filtered_page(
                        &ev_list,
                        &tmpl_list,
                        &sm_bg,
                        &query,
                        show_archived,
                        req_page,
                    )
                })
                .await
                .unwrap_or_default();

            let msg = if !found {
                "Event not found."
            } else if new_archived {
                "Event moved to Archived."
            } else {
                "Event restored to Active."
            };
            let win_for_tmpls = window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_event_list(Rc::new(slint::VecModel::from(ui_items)).into());
                    w.set_event_page(actual_page);
                    w.set_event_total_pages(total_pages);
                    w.set_event_total_filtered(total_count);
                    w.set_active_event_archived(new_archived);
                    w.set_status_message(msg.into());
                }
            });
            AdminController::sync_event_templates_ui(
                &win_for_tmpls,
                &config_lock,
                &events_lock,
                &templates_lock,
            )
            .await;
        });
    }

    pub fn handle_delete_event(&self, event_id: String) {
        let events_lock = self.events.clone();
        let config_lock = self.config.clone();
        let templates_lock = self.templates.clone();
        let session_model = self.session_model.clone();
        let window_weak = self.window.clone();
        let fq = self.filter_query.clone();
        let fa = self.filter_archived.clone();
        let fp = self.filter_page.clone();

        tokio::spawn(async move {
            let mut created_default: Option<EventConfig> = None;
            let (next_active, evs_snapshot) = {
                let mut evs = events_lock.write().await;
                evs.retain(|e| e.id != event_id);
                if evs.is_empty() {
                    let def = EventConfig::new("Default Event", "4R", "Landscape", "default-4r-3pose");
                    created_default = Some(def.clone());
                    evs.push(def);
                }
                let next = evs
                    .iter()
                    .find(|e| !e.archived)
                    .cloned()
                    .or_else(|| evs.first().cloned());
                (next, evs.clone())
            };
            let sm_del = session_model.clone();
            let deleted_event_id = event_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(e) = sm_del.delete_by_event(&deleted_event_id) {
                    error!("Failed to delete sessions for event {}: {:?}", deleted_event_id, e);
                }
                if let Some(def) = created_default {
                    let _ = def.ensure_dirs();
                }
                let _ = EventConfig::save_all(&evs_snapshot, EVENTS_FILE_PATH);
            })
            .await;

            if let Some(ref ev) = next_active {
                let cfg_snapshot = {
                    let mut cfg = config_lock.write().await;
                    cfg.active_event_id = ev.id.clone();
                    cfg.active_template_id = ev.active_template_id.clone();
                    cfg.clone()
                };
                let _ = tokio::task::spawn_blocking(move || cfg_snapshot.save()).await;
            }

            let ev_list = events_lock.read().await.clone();
            let tmpl_list = templates_lock.read().await.clone();
            let query = fq.read().await.clone();
            let show_archived = *fa.read().await;
            let req_page = *fp.read().await;
            let sm_bg = session_model.clone();
            let next_id_stats = next_active.as_ref().map(|e| e.id.clone()).unwrap_or_default();
            let (ui_items, actual_page, total_pages, total_count, global_stats, active_shots, active_prints) =
                tokio::task::spawn_blocking(move || {
                    let (items, pg, tp, tc) = Self::build_filtered_page(
                        &ev_list,
                        &tmpl_list,
                        &sm_bg,
                        &query,
                        show_archived,
                        req_page,
                    );
                    let (g, s, p) = Self::collect_print_stats(&sm_bg, &ev_list, &next_id_stats);
                    (items, pg, tp, tc, g, s, p)
                })
                .await
                .unwrap_or_default();

            let win_for_tmpls = window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = window_weak.upgrade() {
                    w.set_event_list(Rc::new(slint::VecModel::from(ui_items)).into());
                    w.set_event_page(actual_page);
                    w.set_event_total_pages(total_pages);
                    w.set_event_total_filtered(total_count);
                    Self::apply_print_stats(&w, global_stats, active_shots, active_prints);
                    if let Some(ev) = next_active {
                        w.set_selected_event_id(ev.id.into());
                        w.set_active_event_name(ev.name.into());
                        w.set_active_event_folder(ev.folder_name.into());
                        w.set_active_paper_size(ev.paper_size.into());
                        w.set_active_orientation(ev.orientation.into());
                        w.set_active_template_id(ev.active_template_id.into());
                        w.set_active_event_archived(ev.archived);
                    }
                    w.set_status_message("Event removed from list (photos kept in folder).".into());
                }
            });
            AdminController::sync_event_templates_ui(
                &win_for_tmpls,
                &config_lock,
                &events_lock,
                &templates_lock,
            )
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::PhotoSession;
    use crate::services::MockCamera;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use uuid::Uuid;

    struct SlowPrinter {
        calls: Arc<AtomicUsize>,
        delay_ms: u64,
    }

    impl PrinterProvider for SlowPrinter {
        fn print_image(&self, _image_path: &Path, _is_strip_2x6: bool, _copies: u8) -> anyhow::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            Ok(())
        }

        fn check_status(&self, _is_strip_2x6: bool) -> anyhow::Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(self.delay_ms));
            Ok("Ready".to_string())
        }
    }

    fn make_test_event_ctrl(
        printer: Box<dyn PrinterProvider>,
        hardware_mode: bool,
    ) -> (EventController, Arc<SessionModel>, EventConfig, PathBuf) {
        let test_dir = std::env::temp_dir().join(format!("pb_ev_test_{}", Uuid::new_v4()));
        let _ = std::fs::create_dir_all(&test_dir);
        let mut cfg = AppConfig::default();
        cfg.hardware_mode = hardware_mode;
        cfg.config_path = Some(test_dir.join("config.json"));
        let mut ev = EventConfig::new("Launch Event", "4R", "Landscape", "default-4r-3pose");
        ev.events_dir_override = Some(test_dir.join("events"));
        cfg.active_event_id = ev.id.clone();

        let shared_cfg = Arc::new(RwLock::new(cfg));
        let shared_events = Arc::new(RwLock::new(vec![ev.clone()]));
        let shared_tmpls = Arc::new(RwLock::new(TemplateConfig::default_templates()));
        let session_model = Arc::new(SessionModel::open(":memory:").unwrap());
        let cam: Box<dyn CameraProvider> = Box::new(MockCamera::new());
        let shared_cam = Arc::new(RwLock::new(cam));
        let shared_prn = Arc::new(RwLock::new(printer));
        let web = Arc::new(WebService::new(0, session_model.clone()));

        let ec = EventController::new(
            slint::Weak::default(),
            shared_cfg,
            shared_events,
            shared_tmpls,
            session_model.clone(),
            shared_cam,
            shared_prn,
            web,
        );
        (ec, session_model, ev, test_dir)
    }

    #[tokio::test]
    async fn test_launch_event_busy_guard_blocks_duplicate_checks() {
        let calls = Arc::new(AtomicUsize::new(0));
        let prn = Box::new(SlowPrinter {
            calls: calls.clone(),
            delay_ms: 150,
        });
        let (ec, _, ev, test_dir) = make_test_event_ctrl(prn, true);

        ec.handle_launch_event(ev.id.clone(), false);
        assert!(ec.is_launching.load(Ordering::SeqCst));
        // Second rapid tap while hardware check is in-flight must be ignored
        ec.handle_launch_event(ev.id.clone(), false);

        tokio::time::sleep(Duration::from_millis(260)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "Only one hardware check should execute when launch_event is double-clicked"
        );
        assert!(
            !ec.is_launching.load(Ordering::SeqCst),
            "is_launching must reset after launch completes"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_reprint_history_item_busy_guard_and_db_increment() {
        let calls = Arc::new(AtomicUsize::new(0));
        let prn = Box::new(SlowPrinter {
            calls: calls.clone(),
            delay_ms: 150,
        });
        let (ec, sm, ev, test_dir) = make_test_event_ctrl(prn, false);
        let comp_path = test_dir.join("comp.jpg").to_string_lossy().to_string();

        sm.create_session(&PhotoSession {
            id: "sess-reprint-1".into(),
            created_at: "2026-11-28T12:00:00Z".into(),
            template_id: "default-4r-3pose".into(),
            composite_path: comp_path.clone(),
            share_url: "http://127.0.0.1/s/1".into(),
            upload_status: "PENDING".into(),
            printed_copies: 0,
            event_id: ev.id.clone(),
            customer_name: "Alice".into(),
            customer_phone: "012-3456".into(),
            template_name: "Classic 3 Pose".into(),
            template_paper: "4R".into(),
        })
        .unwrap();

        ec.handle_reprint_history_item(comp_path.clone(), false, 3);
        assert!(ec.is_reprinting.load(Ordering::SeqCst));
        // Second rapid tap must be dropped
        ec.handle_reprint_history_item(comp_path.clone(), false, 1);

        tokio::time::sleep(Duration::from_millis(260)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "Only one reprint job should dispatch on rapid double-click"
        );
        assert!(!ec.is_reprinting.load(Ordering::SeqCst));

        let updated = sm.get_session("sess-reprint-1").unwrap().unwrap();
        assert_eq!(
            updated.printed_copies, 3,
            "Reprint must add requested copies to printed_copies in SQLite"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_reprint_empty_path_resets_guard_immediately() {
        let calls = Arc::new(AtomicUsize::new(0));
        let prn = Box::new(SlowPrinter {
            calls: calls.clone(),
            delay_ms: 50,
        });
        let (ec, _, _, test_dir) = make_test_event_ctrl(prn, false);

        ec.handle_reprint_history_item("   ".to_string(), false, 2);
        assert!(!ec.is_reprinting.load(Ordering::SeqCst));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_create_event_whitespace_rejected() {
        let calls = Arc::new(AtomicUsize::new(0));
        let prn = Box::new(SlowPrinter {
            calls,
            delay_ms: 10,
        });
        let (ec, _, _, test_dir) = make_test_event_ctrl(prn, false);
        let before = ec.events.read().await.len();

        ec.handle_create_event("   \t ".to_string(), "4R".into(), "Landscape".into());
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(ec.events.read().await.len(), before);
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_sequence_tokens_increment_monotonically() {
        let calls = Arc::new(AtomicUsize::new(0));
        let prn = Box::new(SlowPrinter {
            calls,
            delay_ms: 10,
        });
        let (ec, _, ev, test_dir) = make_test_event_ctrl(prn, false);

        ec.handle_filter_events("a".into(), false, 0);
        ec.handle_filter_events("ab".into(), false, 0);
        assert_eq!(ec.filter_seq.load(Ordering::SeqCst), 2);

        ec.handle_select_history_session("p1.jpg".into(), "http://a".into());
        ec.handle_select_history_session("p2.jpg".into(), "http://b".into());
        assert_eq!(ec.history_seq.load(Ordering::SeqCst), 2);

        ec.handle_load_event_history(ev.id.clone());
        assert_eq!(ec.history_load_seq.load(Ordering::SeqCst), 1);
        assert_eq!(ec.history_seq.load(Ordering::SeqCst), 3);

        tokio::time::sleep(Duration::from_millis(60)).await;
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[tokio::test]
    async fn test_sequence_tokens_discard_stale_out_of_order_results() {
        let calls = Arc::new(AtomicUsize::new(0));
        let prn = Box::new(SlowPrinter {
            calls,
            delay_ms: 10,
        });
        let (ec, _, _, test_dir) = make_test_event_ctrl(prn, false);
        {
            let mut evs = ec.events.write().await;
            for i in 1..=7 {
                let mut e = EventConfig::new(
                    &format!("Event {}", i),
                    "4R",
                    "Landscape",
                    "default-4r-3pose",
                );
                e.events_dir_override = Some(test_dir.join("events"));
                evs.push(e);
            }
        }

        // Sub-case A: Out-of-order task start (seq=1 paused at top of tokio::spawn while seq=2 finishes)
        let start_gate_1 = SeqGate::new();
        ec.filter_start_gates
            .lock()
            .unwrap()
            .insert(1, start_gate_1.clone());

        ec.handle_filter_events("stale-query".into(), true, 1);
        start_gate_1.reached.notified().await;

        ec.handle_filter_events("Event 7".into(), false, 0);
        for _ in 0..80 {
            if *ec.filter_query.read().await == "Event 7" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(*ec.filter_query.read().await, "Event 7");

        start_gate_1.proceed.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*ec.filter_query.read().await, "Event 7");
        assert!(!*ec.filter_archived.read().await);
        assert_eq!(*ec.filter_page.read().await, 0);

        // Sub-case B: Out-of-order post-build_filtered_page commit (seq=3 paused before lock commit while seq=4 finishes)
        let pre_commit_gate_3 = SeqGate::new();
        ec.filter_pre_commit_gates
            .lock()
            .unwrap()
            .insert(3, pre_commit_gate_3.clone());

        ec.handle_filter_events("".into(), false, 1);
        pre_commit_gate_3.reached.notified().await;

        ec.handle_filter_events("Event 5".into(), false, 0);
        assert_eq!(ec.filter_seq.load(Ordering::SeqCst), 4);
        for _ in 0..80 {
            if *ec.filter_query.read().await == "Event 5" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert_eq!(*ec.filter_query.read().await, "Event 5");

        pre_commit_gate_3.proceed.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*ec.filter_query.read().await, "Event 5");
        assert!(!*ec.filter_archived.read().await);
        assert_eq!(
            *ec.filter_page.read().await,
            0,
            "Stale page-1 filter completion must not overwrite latest page-0 query"
        );
        let _ = std::fs::remove_dir_all(&test_dir);
    }

    #[test]
    fn test_filter_history_items_matches_customer_phone_and_template() {
        let items = vec![
            EventHistoryItem {
                session_id: "s1".into(),
                created_at: "2026-12-06 10:00:00".into(),
                customer_name: "Siti Nurhaliza".into(),
                customer_phone: "012-9988776".into(),
                template_name: "Nikah Minimalist".into(),
                template_paper: "2R".into(),
                composite_path: "c1.jpg".into(),
                raw_pose_1: "".into(),
                raw_pose_2: "".into(),
                raw_pose_3: "".into(),
                share_url: "".into(),
                printed_copies: 2,
                is_strip: true,
            },
            EventHistoryItem {
                session_id: "s2".into(),
                created_at: "2026-12-06 10:05:00".into(),
                customer_name: "Amir Hakim".into(),
                customer_phone: "".into(),
                template_name: "Bold Black".into(),
                template_paper: "4R".into(),
                composite_path: "c2.jpg".into(),
                raw_pose_1: "".into(),
                raw_pose_2: "".into(),
                raw_pose_3: "".into(),
                share_url: "".into(),
                printed_copies: 1,
                is_strip: false,
            },
        ];

        assert_eq!(EventController::filter_history_items(&items, "").len(), 2);
        assert_eq!(
            EventController::filter_history_items(&items, "siti")[0].session_id,
            "s1"
        );
        assert_eq!(
            EventController::filter_history_items(&items, "9988776")[0].session_id,
            "s1"
        );
        assert_eq!(
            EventController::filter_history_items(&items, "bold black")[0].session_id,
            "s2"
        );
        assert_eq!(
            EventController::filter_history_items(&items, "2R")[0].session_id,
            "s1"
        );
        assert!(EventController::filter_history_items(&items, "nonexistent").is_empty());
    }
}
