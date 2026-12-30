#![windows_subsystem = "windows"]

mod controllers;
mod models;
mod services;

use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

use controllers::{AdminController, BoothController, EventController, PrintController};
use models::{
    AppConfig, EventConfig, SessionModel, TemplateConfig, CONFIG_FILE_PATH, DEFAULT_DB_PATH,
    EVENTS_FILE_PATH,
};
use services::{
    BootstrapService, CameraProvider, Canon700dCamera, DnpRx1hsPrinter, LaptopWebcamCamera,
    MockPrinter, PrinterProvider, WebService,
};

// Include generated Slint modules
slint::include_modules!();

fn main() -> anyhow::Result<()> {
    // 0. Enforce current working directory to the folder containing the executable
    // This prevents relative paths from resolving to C:\Windows\System32 when launched via Task Scheduler or shortcuts
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let _ = std::env::set_current_dir(exe_dir);
        }
    }

    // 1. Initialize dual logging (local rolling file in logs/photobooth.log + in-memory ring buffer)
    let make_writer = services::LoggerService::init();
    tracing_subscriber::fmt()
        .with_writer(make_writer)
        .with_ansi(false)
        .init();

    info!("Starting Photobooth-RS Kiosk System (with persistent & remote web logging)...");

    // 2. Initialize Tokio Runtime for background hardware, web server, and heavy computation
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let _rt_guard = rt.enter();

    // 3. Bootstrap directories and sample assets
    BootstrapService::ensure_directories_and_assets()?;

    // 4. Load Models & Persistence
    let mut config = AppConfig::load_or_default(CONFIG_FILE_PATH);
    let session_model = Arc::new(SessionModel::open(DEFAULT_DB_PATH)?);
    let templates = TemplateConfig::load_from_file("assets/templates/templates.json")
        .unwrap_or_else(|_| TemplateConfig::default_templates());
    let events = EventConfig::load_all(EVENTS_FILE_PATH);
    if config.active_event_id.is_empty() || !events.iter().any(|e| e.id == config.active_event_id) {
        if let Some(first) = events.first() {
            config.active_event_id = first.id.clone();
            config.active_template_id = first.active_template_id.clone();
            let _ = config.save();
        }
    }

    // 5. Initialize Embedded Local Web Server (Port 8080) for Real Guest Mobile Downloads
    let web_service = Arc::new(WebService::new(8080, session_model.clone()));
    web_service.configure_cloud(config.cloud_qr_url.clone(), config.cloud_qr_key.clone());
    web_service.clone().start_background_server();

    // 6. Initialize Hardware / Mock / Laptop Webcam Providers
    let camera_provider: Box<dyn CameraProvider> = if config.hardware_mode {
        info!("Hardware Mode Active: Initializing Canon 700D Camera Provider");
        Box::new(Canon700dCamera::new(config.digicam_url.clone()))
    } else {
        info!("Test/Dev Mode: Initializing Laptop Webcam Camera Provider");
        Box::new(LaptopWebcamCamera::new())
    };

    let printer_provider: Box<dyn PrinterProvider> = if config.hardware_mode {
        info!("Hardware Mode Active: Initializing DNP DS-RX1HS Printer Provider");
        let p_primary = config.printer_name.clone();
        let p_strip = config.printer_strip_preset_name.clone();
        std::thread::spawn(move || {
            DnpRx1hsPrinter::purge_stale_jobs(&p_primary, &p_strip);
        });
        Box::new(DnpRx1hsPrinter::with_quality(
            config.printer_name.clone(),
            config.printer_strip_preset_name.clone(),
            Arc::new(std::sync::atomic::AtomicBool::new(config.print_high_quality)),
        ))
    } else {
        info!("Mock Mode Active: Initializing Mock Disk Spool Printer Provider");
        Box::new(MockPrinter::new())
    };

    // Shared thread-safe state wrappers
    let shared_config = Arc::new(RwLock::new(config.clone()));
    let shared_session_model = session_model;
    let shared_camera = Arc::new(RwLock::new(camera_provider));
    let shared_printer = Arc::new(RwLock::new(printer_provider));
    let shared_templates = Arc::new(RwLock::new(templates));
    let shared_events = Arc::new(RwLock::new(events));

    // 7. Initialize Slint Window (auto-launch in true borderless fullscreen for kiosk display)
    let window = AppWindow::new()?;
    let weak_window = window.as_weak();
    window.window().set_fullscreen(true);
    window.set_is_fullscreen(true);

    // Set initial window properties from configuration
    window.set_is_hardware_mode(config.hardware_mode);
    window.set_active_template_id(config.active_template_id.clone().into());
    window.set_printer_name(config.printer_name.clone().into());
    window.set_countdown_seconds_setting(config.countdown_seconds as i32);
    window.set_allow_guest_layout_choice(config.allow_guest_layout_choice);
    window.set_print_high_quality(config.print_high_quality);
    window.set_auto_print_enabled(false);
    window.set_auto_return_seconds(0);
    window.set_app_version(format!("v{}", models::APP_VERSION).into());
    window.set_current_state(AppState::EventHub);

    // 8. Instantiate Controllers
    let print_controller = Arc::new(PrintController::new(
        shared_printer.clone(),
        shared_session_model.clone(),
        shared_config.clone(),
    ));

    let booth_controller = Arc::new(BoothController::new(
        weak_window.clone(),
        shared_config.clone(),
        shared_session_model.clone(),
        shared_camera.clone(),
        print_controller.clone(),
        shared_templates.clone(),
        shared_events.clone(),
        web_service.clone(),
    ));

    let admin_controller = Arc::new(AdminController::new(
        weak_window.clone(),
        shared_config.clone(),
        shared_camera.clone(),
        shared_printer.clone(),
        shared_templates.clone(),
        shared_events.clone(),
    ));

    let event_controller = Arc::new(EventController::new(
        weak_window.clone(),
        shared_config.clone(),
        shared_events.clone(),
        shared_templates.clone(),
        shared_session_model.clone(),
        shared_camera.clone(),
        shared_printer.clone(),
        web_service.clone(),
    ));
    event_controller.refresh_event_hub();

    // 9. Wire Slint Callbacks to Controllers
    {
        let win = window.as_weak();
        window.on_toggle_fullscreen(move || {
            if let Some(w) = win.upgrade() {
                let next = !w.window().is_fullscreen();
                w.window().set_fullscreen(next);
                w.set_is_fullscreen(next);
            }
        });
    }
    {
        let bc = booth_controller.clone();
        window.on_start_session(move |cname, cphone| {
            bc.handle_start_session(cname.to_string(), cphone.to_string());
        });
    }
    {
        let bc = booth_controller.clone();
        window.on_idle_activity(move || {
            bc.handle_idle_activity();
        });
    }
    {
        let win = window.as_weak();
        window.on_customer_key_input(move |is_phone, text| {
            if let Some(w) = win.upgrade() {
                if is_phone {
                    let mut cur = w.get_customer_phone().to_string();
                    for ch in text.chars() {
                        if cur.chars().count() >= 20 {
                            break;
                        }
                        if ch.is_ascii_digit() || ch == '+' || ch == '-' {
                            cur.push(ch);
                        }
                    }
                    w.set_customer_phone(cur.into());
                } else {
                    let mut cur = w.get_customer_name().to_string();
                    for ch in text.chars() {
                        if cur.chars().count() >= 40 {
                            break;
                        }
                        if !ch.is_control() {
                            cur.push(ch);
                        }
                    }
                    w.set_customer_name(cur.into());
                    w.set_show_customer_name_error(false);
                }
            }
        });
    }
    {
        let win = window.as_weak();
        window.on_customer_backspace(move |is_phone| {
            if let Some(w) = win.upgrade() {
                if is_phone {
                    let mut cur = w.get_customer_phone().to_string();
                    cur.pop();
                    w.set_customer_phone(cur.into());
                } else {
                    let mut cur = w.get_customer_name().to_string();
                    cur.pop();
                    w.set_customer_name(cur.into());
                }
            }
        });
    }
    {
        let win = window.as_weak();
        let ec = event_controller.clone();
        window.on_kb_input(move |target, text| {
            let Some(w) = win.upgrade() else { return; };
            let append_text = |mut cur: String, max_len: usize, digits_only: bool| -> String {
                for ch in text.chars() {
                    if cur.chars().count() >= max_len {
                        break;
                    }
                    if digits_only {
                        if ch.is_ascii_digit() {
                            cur.push(ch);
                        }
                    } else if !ch.is_control() {
                        cur.push(ch);
                    }
                }
                cur
            };
            match target.as_str() {
                "event_search" => {
                    let next = append_text(w.get_event_search_query().to_string(), 60, false);
                    w.set_event_search_query(next.clone().into());
                    ec.handle_filter_events(next, w.get_event_show_archived_tab(), 0);
                }
                "new_event_name" => {
                    let next = append_text(w.get_new_event_name().to_string(), 60, false);
                    if !next.is_empty() {
                        w.set_show_new_event_name_error(false);
                    }
                    w.set_new_event_name(next.into());
                }
                "history_search" => {
                    let next = append_text(w.get_history_search_query().to_string(), 60, false);
                    w.set_history_search_query(next.clone().into());
                    ec.handle_filter_history(next);
                }
                "template_name" => {
                    let next = append_text(w.get_edit_template_name_text().to_string(), 60, false);
                    w.set_edit_template_name_text(next.into());
                }
                "box_w" => {
                    let next = append_text(w.get_template_edit_w_text().to_string(), 4, true);
                    w.set_template_edit_w_text(next.into());
                }
                "box_h" => {
                    let next = append_text(w.get_template_edit_h_text().to_string(), 4, true);
                    w.set_template_edit_h_text(next.into());
                }
                "result_copies" => {
                    let next = append_text(w.get_result_copies_text().to_string(), 2, true);
                    w.set_result_copies_text(next.into());
                }
                "history_copies" => {
                    let next = append_text(w.get_history_copies_text().to_string(), 2, true);
                    w.set_history_copies_text(next.into());
                }
                _ => {}
            }
        });
    }
    {
        let win = window.as_weak();
        let ec = event_controller.clone();
        window.on_kb_backspace(move |target| {
            let Some(w) = win.upgrade() else { return; };
            match target.as_str() {
                "event_search" => {
                    let mut cur = w.get_event_search_query().to_string();
                    cur.pop();
                    w.set_event_search_query(cur.clone().into());
                    ec.handle_filter_events(cur, w.get_event_show_archived_tab(), 0);
                }
                "new_event_name" => {
                    let mut cur = w.get_new_event_name().to_string();
                    cur.pop();
                    w.set_new_event_name(cur.into());
                }
                "history_search" => {
                    let mut cur = w.get_history_search_query().to_string();
                    cur.pop();
                    w.set_history_search_query(cur.clone().into());
                    ec.handle_filter_history(cur);
                }
                "template_name" => {
                    let mut cur = w.get_edit_template_name_text().to_string();
                    cur.pop();
                    w.set_edit_template_name_text(cur.into());
                }
                "box_w" => {
                    let mut cur = w.get_template_edit_w_text().to_string();
                    cur.pop();
                    w.set_template_edit_w_text(cur.into());
                }
                "box_h" => {
                    let mut cur = w.get_template_edit_h_text().to_string();
                    cur.pop();
                    w.set_template_edit_h_text(cur.into());
                }
                "result_copies" => {
                    let mut cur = w.get_result_copies_text().to_string();
                    cur.pop();
                    w.set_result_copies_text(cur.into());
                }
                "history_copies" => {
                    let mut cur = w.get_history_copies_text().to_string();
                    cur.pop();
                    w.set_history_copies_text(cur.into());
                }
                _ => {}
            }
        });
    }
    {
        let win = window.as_weak();
        let ec = event_controller.clone();
        window.on_kb_clear(move |target| {
            let Some(w) = win.upgrade() else { return; };
            match target.as_str() {
                "event_search" => {
                    w.set_event_search_query("".into());
                    ec.handle_filter_events(String::new(), w.get_event_show_archived_tab(), 0);
                }
                "new_event_name" => w.set_new_event_name("".into()),
                "history_search" => {
                    w.set_history_search_query("".into());
                    ec.handle_filter_history(String::new());
                }
                "template_name" => w.set_edit_template_name_text("".into()),
                "box_w" => w.set_template_edit_w_text("".into()),
                "box_h" => w.set_template_edit_h_text("".into()),
                "result_copies" => w.set_result_copies_text("".into()),
                "history_copies" => w.set_history_copies_text("".into()),
                _ => {}
            }
        });
    }
    {
        let win = window.as_weak();
        let ac = admin_controller.clone();
        window.on_kb_done(move |target| {
            let Some(w) = win.upgrade() else { return; };
            match target.as_str() {
                "template_name" => {
                    let name = w.get_edit_template_name_text().to_string();
                    if !name.trim().is_empty() {
                        ac.handle_rename_template(name);
                    }
                }
                "result_copies" => {
                    let val = w.get_result_copies_text().parse::<i32>().unwrap_or(1).clamp(1, 99);
                    w.set_result_copies_text(val.to_string().into());
                }
                "history_copies" => {
                    let val = w.get_history_copies_text().parse::<i32>().unwrap_or(1).clamp(1, 99);
                    w.set_history_copies_text(val.to_string().into());
                }
                _ => {}
            }
            w.set_kb_target("".into());
        });
    }
    {
        let bc = booth_controller.clone();
        window.on_cancel_session(move || {
            bc.handle_cancel_session();
        });
    }

    {
        let bc = booth_controller.clone();
        window.on_print_current_session(move |copies| {
            bc.handle_print_current(copies);
        });
    }

    {
        let bc = booth_controller.clone();
        window.on_finish_session(move || {
            bc.handle_finish_session();
        });
    }

    {
        let bc = booth_controller.clone();
        window.on_retake_session(move || {
            bc.handle_retake_session();
        });
    }

    {
        let bc = booth_controller.clone();
        window.on_select_template_live(move |tmpl_id| {
            bc.handle_select_template(tmpl_id.to_string());
        });
    }

    {
        let ac = admin_controller.clone();
        window.on_admin_unlock(move |pin| {
            ac.handle_unlock(pin.as_str());
        });
    }

    {
        let ac = admin_controller.clone();
        window.on_save_settings(move |is_hw, tmpl_id, prn_name, countdown_sec, allow_guest, auto_print, print_hq| {
            ac.handle_save_settings(
                is_hw,
                tmpl_id.to_string(),
                prn_name.to_string(),
                countdown_sec,
                allow_guest,
                auto_print,
                print_hq,
            );
        });
    }

    {
        let ac = admin_controller.clone();
        window.on_apply_camera_preset(move |preset| {
            ac.handle_apply_camera_preset(preset.to_string());
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_test_camera(move || {
            ac.handle_test_camera();
        });
    }

    {
        let ac = admin_controller.clone();
        window.on_test_printer(move || {
            ac.handle_test_printer();
        });
    }

    {
        let ac = admin_controller.clone();
        window.on_check_for_updates(move || {
            ac.handle_check_for_updates();
        });
    }

    {
        let ac = admin_controller.clone();
        window.on_apply_update(move || {
            ac.handle_apply_update();
        });
    }

    // Event Hub & Template Editor Callbacks
    {
        let ec = event_controller.clone();
        window.on_create_event(move |name, paper, orient| {
            ec.handle_create_event(name.to_string(), paper.to_string(), orient.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_select_event(move |id| {
            ec.handle_select_event(id.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_launch_event(move |id| {
            ec.handle_launch_event(id.to_string(), false);
        });
    }
    {
        let ec = event_controller.clone();
        window.on_force_launch_event(move |id| {
            ec.handle_launch_event(id.to_string(), true);
        });
    }
    {
        let ec = event_controller.clone();
        window.on_toggle_archive_event(move |id| {
            ec.handle_toggle_archive_event(id.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_delete_event(move |id| {
            ec.handle_delete_event(id.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_filter_events(move |query, show_archived, page| {
            ec.handle_filter_events(query.to_string(), show_archived, page);
        });
    }
    {
        let ec = event_controller.clone();
        window.on_return_to_event_hub(move || {
            ec.handle_return_to_event_hub();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_set_paper_and_orientation(move |paper, orient| {
            ac.handle_set_paper_and_orientation(paper.to_string(), orient.to_string());
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_open_template_editor(move || {
            ac.refresh_template_editor(0);
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_import_template_png(move || {
            ac.handle_import_template_png();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_cut_template_holes(move || {
            ac.handle_cut_template_holes();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_set_box_photo(move |box_idx, photo_num| {
            ac.handle_set_box_photo(box_idx, photo_num);
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_update_box_rect(move |box_idx, x, y, w, h| {
            ac.handle_update_box_rect(box_idx, x, y, w, h);
        });
    }
    {
        let w_weak = window.as_weak();
        window.on_preview_drag_box(
            move |box_idx, raw_x, raw_y, raw_w, raw_h, is_resize, snap_enabled| {
                if let Some(w) = w_weak.upgrade() {
                    use slint::Model;
                    let cw = w.get_template_canvas_width().max(1);
                    let ch = w.get_template_canvas_height().max(1);
                    let model = w.get_template_slots();
                    let slots: Vec<TemplateSlotItem> = model.iter().collect();
                    return AdminController::compute_snap_preview(
                        &slots,
                        cw,
                        ch,
                        box_idx,
                        raw_x,
                        raw_y,
                        raw_w,
                        raw_h,
                        is_resize,
                        snap_enabled,
                    );
                }
                SnapGuideResult::default()
            },
        );
    }
    {
        let ac = admin_controller.clone();
        window.on_duplicate_box_set(move || {
            ac.handle_duplicate_box_set();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_sync_boxes_from_first(move || {
            ac.handle_sync_boxes_from_first();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_reset_template_preset(move || {
            ac.handle_reset_template_preset();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_rename_template(move |name| {
            ac.handle_rename_template(name.to_string());
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_undo_template(move || {
            ac.handle_undo_template();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_redo_template(move || {
            ac.handle_redo_template();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_upload_event_backdrop(move || {
            ac.handle_upload_event_backdrop();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_clear_event_backdrop(move || {
            ac.handle_clear_event_backdrop();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_set_backdrop_timeout(move |secs| {
            ac.handle_set_backdrop_timeout(secs);
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_create_event_template(move || {
            ac.handle_create_event_template();
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_select_event_template(move |id| {
            ac.handle_select_event_template(id.to_string());
        });
    }
    {
        let ac = admin_controller.clone();
        window.on_delete_event_template(move |id| {
            ac.handle_delete_event_template(id.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_load_event_history(move |id| {
            ec.handle_load_event_history(id.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_select_history_session(move |comp, url| {
            ec.handle_select_history_session(comp.to_string(), url.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_open_event_folder(move |id| {
            ec.handle_open_event_folder(id.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_open_file_in_viewer(move |p| {
            ec.handle_open_file_in_viewer(p.to_string());
        });
    }
    {
        let ec = event_controller.clone();
        window.on_reprint_history_item(move |p, is_strip, copies| {
            ec.handle_reprint_history_item(p.to_string(), is_strip, copies);
        });
    }
    {
        let ec = event_controller.clone();
        window.on_filter_history(move |q| {
            ec.handle_filter_history(q.to_string());
        });
    }

    // Silent background check for updates on startup if enabled
    if config.auto_check_update {
        admin_controller.check_quiet_update();
    }

    // 10. Start background Live View & idle backdrop loops
    booth_controller.start_live_view_loop();
    booth_controller.start_idle_backdrop_loop();

    info!("Photobooth MVC initialized. Running Slint window event loop...");

    // 11. Run main UI loop
    window.run()?;

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", "cloudflared.exe"])
            .creation_flags(0x08000000)
            .status();
    }

    info!("Photobooth application terminated normally.");
    Ok(())
}
