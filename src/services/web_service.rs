use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, Response, StatusCode},
    response::Html,
    routing::get,
    Router,
};
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path as StdPath, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, RwLock as StdRwLock};
use tokio::fs;
use tracing::{error, info, warn};

use crate::models::SessionModel;
use crate::services::{CompositorService, LoggerService};

#[derive(Clone)]
pub struct WebService {
    local_ip: IpAddr,
    port: u16,
    public_url: Arc<StdRwLock<Option<String>>>,
    cloud_url: Arc<StdRwLock<Option<String>>>,
    cloud_key: Arc<StdRwLock<Option<String>>>,
    session_model: Arc<SessionModel>,
}

impl WebService {
    pub fn new(port: u16, session_model: Arc<SessionModel>) -> Self {
        let local_ip = Self::detect_local_ip();
        info!(
            "WebService initialized with local IP: {}:{}",
            local_ip, port
        );
        Self {
            local_ip,
            port,
            public_url: Arc::new(StdRwLock::new(None)),
            cloud_url: Arc::new(StdRwLock::new(None)),
            cloud_key: Arc::new(StdRwLock::new(None)),
            session_model,
        }
    }

    /// Configures permanent 24/7 Cloudflare R2 Worker gallery (optional).
    pub fn configure_cloud(&self, url: String, key: String) {
        let u = url.trim().trim_end_matches('/').to_string();
        let k = key.trim().to_string();
        if !u.is_empty() && !k.is_empty() {
            info!("Cloud QR Gallery configured (24/7 permanent links): {}", u);
            if let Ok(mut g) = self.cloud_url.write() {
                *g = Some(u);
            }
            if let Ok(mut g) = self.cloud_key.write() {
                *g = Some(k);
            }
        }
    }

    /// Auto-detects primary local network IP (WiFi / Ethernet / Hotspot)
    pub fn detect_local_ip() -> IpAddr {
        if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
            // Connecting to a public IP populates socket local_addr without sending packets
            if socket.connect("8.8.8.8:80").is_ok() {
                if let Ok(addr) = socket.local_addr() {
                    return addr.ip();
                }
            }
        }
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
    }

    pub fn get_share_url(&self, session_id: &str) -> String {
        if let Ok(guard) = self.cloud_url.read() {
            if let Some(ref base) = *guard {
                return format!("{}/s/{}", base.trim_end_matches('/'), session_id);
            }
        }
        if let Ok(guard) = self.public_url.read() {
            if let Some(ref base) = *guard {
                return format!("{}/s/{}", base.trim_end_matches('/'), session_id);
            }
        }
        format!("http://{}:{}/s/{}", self.local_ip, self.port, session_id)
    }

    pub fn is_public_tunnel_active(&self) -> bool {
        if self.cloud_url.read().map(|g| g.is_some()).unwrap_or(false) {
            return true;
        }
        self.public_url
            .read()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    /// Uploads a completed session (collage, thumbnails, raw poses, GIFs, meta.json)
    /// to the permanent Cloudflare R2 Worker gallery in the background.
    pub fn spawn_cloud_upload(
        &self,
        session_id: String,
        composite_path: PathBuf,
        customer_name: String,
    ) {
        let (base_url, upload_key) = match (
            self.cloud_url.read().ok().and_then(|g| g.clone()),
            self.cloud_key.read().ok().and_then(|g| g.clone()),
        ) {
            (Some(u), Some(k)) => (u, k),
            _ => return,
        };

        tokio::task::spawn_blocking(move || {
            let client = match reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
            {
                Ok(c) => c,
                Err(_) => return,
            };

            let put_bytes = |name: &str, content_type: &str, bytes: Vec<u8>| -> bool {
                let url = format!("{}/api/upload/{}/{}", base_url, session_id, name);
                match client
                    .put(&url)
                    .header("X-Upload-Key", &upload_key)
                    .header("Content-Type", content_type)
                    .body(bytes)
                    .send()
                {
                    Ok(r) if r.status().is_success() => true,
                    Ok(r) => {
                        warn!("Cloud QR upload {} returned {}", name, r.status());
                        false
                    }
                    Err(e) => {
                        warn!("Cloud QR upload {} failed: {}", name, e);
                        false
                    }
                }
            };

            let make_thumb = |path: &StdPath, max_dim: u32, q: u8| -> Option<Vec<u8>> {
                let img = image::open(path).ok()?;
                let resized = if img.width() > max_dim || img.height() > max_dim {
                    img.resize(max_dim, max_dim, image::imageops::FilterType::Triangle)
                } else {
                    img
                };
                let mut buf = Vec::new();
                let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, q);
                enc.encode_image(&resized).ok()?;
                Some(buf)
            };

            // 1. Collage + fast preview thumbnail
            let mut has_collage_thumb = false;
            if let Ok(bytes) = std::fs::read(&composite_path) {
                put_bytes("collage.jpg", "image/jpeg", bytes);
            }
            if let Some(thumb) = make_thumb(&composite_path, 960, 82) {
                has_collage_thumb = put_bytes("collage_thumb.jpg", "image/jpeg", thumb);
            }

            // 2. Raw poses + pose thumbnails
            let mut uploaded_raws: Vec<u8> = Vec::new();
            let comp_dir = composite_path.parent().map(|p| p.to_path_buf());
            if let Some(ref cdir) = comp_dir {
                if let Some(event_dir) = cdir.parent() {
                    for pose in 1..=3u8 {
                        let raw_path = event_dir
                            .join("raw")
                            .join(format!("session_{}_pose_{}.jpg", session_id, pose));
                        if raw_path.exists() {
                            if let Some(thumb) = make_thumb(&raw_path, 640, 78) {
                                put_bytes(&format!("pose_thumb_{}.jpg", pose), "image/jpeg", thumb);
                            }
                            if let Ok(bytes) = std::fs::read(&raw_path) {
                                if put_bytes(&format!("pose_{}.jpg", pose), "image/jpeg", bytes) {
                                    uploaded_raws.push(pose);
                                }
                            }
                        }
                    }
                }
            }

            // 3. Moment GIFs (first pass immediately, then retry missing pose #3 GIF after 8s)
            let mut uploaded_gifs: Vec<u8> = Vec::new();
            let upload_meta = |gifs: &[u8], raws: &[u8]| {
                let meta = serde_json::json!({
                    "customer_name": customer_name,
                    "has_collage_thumb": has_collage_thumb,
                    "gifs": gifs,
                    "raws": raws,
                });
                if let Ok(body) = serde_json::to_vec(&meta) {
                    put_bytes("meta.json", "application/json", body);
                }
            };

            if let Some(ref cdir) = comp_dir {
                for pose in 1..=3u8 {
                    let gif_path =
                        cdir.join(format!("session_{}_pose_{}.gif", session_id, pose));
                    if gif_path.exists() {
                        if let Ok(bytes) = std::fs::read(&gif_path) {
                            if put_bytes(&format!("moment_{}.gif", pose), "image/gif", bytes) {
                                uploaded_gifs.push(pose);
                            }
                        }
                    }
                }
            }

            // Publish meta.json right away so guests scanning immediately see collage + raw + ready GIFs
            upload_meta(&uploaded_gifs, &uploaded_raws);
            info!(
                "Cloud QR uploaded session {} (raws={:?}, gifs={:?})",
                session_id, uploaded_raws, uploaded_gifs
            );

            // Second quick pass for pose #3 GIF that finishes encoding slightly after composite
            if uploaded_gifs.len() < 3 {
                std::thread::sleep(std::time::Duration::from_secs(8));
                let mut added = false;
                if let Some(ref cdir) = comp_dir {
                    for pose in 1..=3u8 {
                        if uploaded_gifs.contains(&pose) {
                            continue;
                        }
                        let gif_path =
                            cdir.join(format!("session_{}_pose_{}.gif", session_id, pose));
                        if gif_path.exists() {
                            if let Ok(bytes) = std::fs::read(&gif_path) {
                                if put_bytes(&format!("moment_{}.gif", pose), "image/gif", bytes) {
                                    uploaded_gifs.push(pose);
                                    added = true;
                                }
                            }
                        }
                    }
                }
                if added {
                    uploaded_gifs.sort();
                    upload_meta(&uploaded_gifs, &uploaded_raws);
                    info!(
                        "Cloud QR updated session {} with late GIFs: {:?}",
                        session_id, uploaded_gifs
                    );
                }
            }
        });
    }

    pub fn start_background_server(self: Arc<Self>) {
        let port = self.port;
        let public_url = self.public_url.clone();
        let session_model = self.session_model.clone();

        tokio::spawn(async move {
            let app = Router::new()
                .route("/", get(handle_root))
                .route("/logs", get(handle_logs_page))
                .route("/logs/raw", get(handle_logs_raw))
                .route("/api/logs", get(handle_logs_api))
                .route("/s/:id", get(handle_share_page))
                .route("/photo/:id", get(handle_photo))
                .route("/photo_thumb/:id", get(handle_photo_thumb))
                .route("/download/:id", get(handle_download))
                .route("/download_all/:id", get(handle_download_all))
                .route("/gif/:id", get(handle_gif_photo))
                .route("/gif_download/:id", get(handle_gif_download))
                .route("/gif/:id/:pose", get(handle_gif_pose_photo))
                .route("/gif_download/:id/:pose", get(handle_gif_pose_download))
                .route("/raw/:id/:pose", get(handle_raw_photo))
                .route("/raw_thumb/:id/:pose", get(handle_raw_thumb))
                .route("/raw_download/:id/:pose", get(handle_raw_download))
                .with_state(session_model);

            let addr = SocketAddr::from(([0, 0, 0, 0], port));
            info!("Starting Photobooth Web Server on http://0.0.0.0:{}", port);

            match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => {
                    // Launch Cloudflare Quick Tunnel supervisor so guests on 4G/5G can scan QR seamlessly
                    std::thread::spawn(move || {
                        run_cloudflared_supervisor(port, public_url);
                    });

                    if let Err(e) = axum::serve(listener, app).await {
                        error!("Photobooth Web Server crashed: {:?}", e);
                    }
                }
                Err(e) => {
                    error!(
                        "Failed to bind Photobooth Web Server to port {}: {:?}",
                        port, e
                    );
                }
            }
        });
    }
}

fn find_cloudflared_binary() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join("cloudflared.exe");
            if p.exists() {
                return Some(p);
            }
        }
    }
    let candidates = [
        StdPath::new("cloudflared.exe"),
        StdPath::new("tools/cloudflared/cloudflared.exe"),
        StdPath::new(r"C:\Program Files (x86)\cloudflared\cloudflared.exe"),
        StdPath::new(r"C:\Program Files\cloudflared\cloudflared.exe"),
    ];
    for c in &candidates {
        if c.exists() {
            return Some(c.to_path_buf());
        }
    }
    Some(PathBuf::from("cloudflared.exe"))
}

fn extract_trycloudflare_url(line: &str) -> Option<String> {
    let start = line.find("https://")?;
    let rest = &line[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == ':' || c == '/'))
        .unwrap_or(rest.len());
    let candidate = rest[..end].trim_end_matches('/');
    if candidate.ends_with(".trycloudflare.com") && candidate.len() > "https://.trycloudflare.com".len() {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn run_cloudflared_supervisor(port: u16, public_url: Arc<StdRwLock<Option<String>>>) {
    #[cfg(target_os = "windows")]
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    loop {
        let Some(bin) = find_cloudflared_binary() else {
            return;
        };

        // Kill any orphaned cloudflared.exe from previous sessions
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("taskkill")
                .args(["/F", "/IM", "cloudflared.exe"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }

        let target = format!("http://127.0.0.1:{}", port);
        let mut cmd = Command::new(&bin);
        cmd.args(["tunnel", "--no-autoupdate", "--url", &target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        match cmd.spawn() {
            Ok(mut child) => {
                info!("Spawned cloudflared tunnel process for {}", target);
                if let Some(stderr) = child.stderr.take() {
                    let reader = BufReader::new(stderr);
                    for line_res in reader.lines() {
                        if let Ok(line) = line_res {
                            if let Some(url) = extract_trycloudflare_url(&line) {
                                info!("ðŸŒ Public QR Tunnel ready: {}", url);
                                if let Ok(mut guard) = public_url.write() {
                                    *guard = Some(url);
                                }
                            }
                        }
                    }
                }
                let _ = child.wait();
                warn!("cloudflared tunnel exited; clearing public URL and retrying in 5s...");
                if let Ok(mut guard) = public_url.write() {
                    *guard = None;
                }
            }
            Err(e) => {
                warn!("cloudflared unavailable ({:?}); QR uses local WiFi IP fallback", e);
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(5));
    }
}

async fn handle_root() -> Html<&'static str> {
    Html(
        r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Poketbooth Kiosk</title>
    <style>
        body { font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif; background: #0F172A; color: #F8FAFC; text-align: center; padding: 40px 20px; }
        .card { max-width: 400px; margin: 0 auto; background: #1E293B; border-radius: 24px; padding: 32px; border: 1px solid #334155; }
        h1 { font-size: 24px; margin-bottom: 8px; color: #A5B4FC; }
        p { color: #94A3B8; font-size: 15px; }
    </style>
</head>
<body>
    <div class="card">
        <h1>ðŸ“¸ Poketbooth</h1>
        <p>Your photos will appear here after your session!</p>
    </div>
</body>
</html>"#,
    )
}

fn resolve_composite_path(sm: &SessionModel, sanitized_id: &str) -> PathBuf {
    if let Ok(Some(sess)) = sm.get_session(sanitized_id) {
        let p = PathBuf::from(&sess.composite_path);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("output/composites").join(format!("session_{}.jpg", sanitized_id))
}

fn resolve_raw_path(sm: &SessionModel, sanitized_id: &str, pose: &str) -> PathBuf {
    if let Ok(Some(sess)) = sm.get_session(sanitized_id) {
        let comp = PathBuf::from(&sess.composite_path);
        if let Some(ev_dir) = comp.parent().and_then(|p| p.parent()) {
            let p = ev_dir.join("raw").join(format!("session_{}_pose_{}.jpg", sanitized_id, pose));
            if p.exists() {
                return p;
            }
        }
    }
    PathBuf::from("output/raw").join(format!("session_{}_pose_{}.jpg", sanitized_id, pose))
}

async fn resolve_composite_path_existing(
    sm: Arc<SessionModel>,
    sanitized_id: String,
) -> Result<Option<PathBuf>, StatusCode> {
    tokio::task::spawn_blocking(move || {
        let p = resolve_composite_path(&sm, &sanitized_id);
        p.exists().then_some(p)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn resolve_raw_path_existing(
    sm: Arc<SessionModel>,
    sanitized_id: String,
    pose: String,
) -> Result<Option<PathBuf>, StatusCode> {
    tokio::task::spawn_blocking(move || {
        let p = resolve_raw_path(&sm, &sanitized_id, &pose);
        p.exists().then_some(p)
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn resolve_pose_gif_path(sm: &SessionModel, sanitized_id: &str, pose: &str) -> PathBuf {
    let comp_path = resolve_composite_path(sm, sanitized_id);
    if let Some(comp_dir) = comp_path.parent() {
        return comp_dir.join(format!("session_{}_pose_{}.gif", sanitized_id, pose));
    }
    PathBuf::from("output/composites").join(format!("session_{}_pose_{}.gif", sanitized_id, pose))
}

async fn resolve_or_build_pose_gif(
    sm: Arc<SessionModel>,
    sanitized_id: String,
    pose: String,
) -> Result<Option<PathBuf>, StatusCode> {
    tokio::task::spawn_blocking(move || {
        let pose_gif = resolve_pose_gif_path(&sm, &sanitized_id, &pose);
        if pose_gif.exists() {
            return Some(pose_gif);
        }
        let raw_path = resolve_raw_path(&sm, &sanitized_id, &pose);
        if raw_path.exists() {
            if let Ok(built) = CompositorService::generate_pose_moment_gif(&[], &raw_path, &pose_gif) {
                return Some(built);
            }
        }
        None
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn resolve_or_build_gif(
    sm: Arc<SessionModel>,
    sanitized_id: String,
) -> Result<Option<PathBuf>, StatusCode> {
    tokio::task::spawn_blocking(move || {
        let comp_path = resolve_composite_path(&sm, &sanitized_id);
        let gif_path = comp_path.with_extension("gif");
        if gif_path.exists() {
            return Some(gif_path);
        }
        let p1 = resolve_pose_gif_path(&sm, &sanitized_id, "1");
        if p1.exists() {
            return Some(p1);
        }
        let pose_paths: Vec<PathBuf> = (1..=3u8)
            .map(|p| resolve_raw_path(&sm, &sanitized_id, &p.to_string()))
            .filter(|p| p.exists())
            .collect();
        if pose_paths.len() < 2 {
            return None;
        }
        CompositorService::generate_standalone_gif(&pose_paths, &gif_path).ok()
    })
    .await
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

async fn handle_share_page(
    State(sm): State<Arc<SessionModel>>,
    Path(id): Path<String>,
) -> Html<String> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();

    // Load customer name + available raw poses & moment GIFs off async worker
    let sm_bg = sm.clone();
    let id_bg = sanitized_id.clone();
    let (customer_name, existing_poses, existing_gif_poses) = tokio::task::spawn_blocking(move || {
        let cname = sm_bg
            .get_session(&id_bg)
            .ok()
            .flatten()
            .map(|s| s.customer_name)
            .unwrap_or_default();
        let poses: Vec<u8> = (1..=3u8)
            .filter(|pose| resolve_raw_path(&sm_bg, &id_bg, &pose.to_string()).exists())
            .collect();
        let gif_poses: Vec<u8> = (1..=3u8)
            .filter(|pose| {
                resolve_pose_gif_path(&sm_bg, &id_bg, &pose.to_string()).exists()
                    || resolve_raw_path(&sm_bg, &id_bg, &pose.to_string()).exists()
            })
            .collect();
        (cname, poses, gif_poses)
    })
    .await
    .unwrap_or_default();

    let subtitle = if customer_name.trim().is_empty() {
        "Save your print collage, animated moment GIFs & original DSLR shots below".to_string()
    } else {
        format!("Prepared for <strong>{}</strong> â€” save your photos &amp; GIFs below", html_escape(customer_name.trim()))
    };

    let mut gif_cards = String::new();
    for pose in existing_gif_poses {
        gif_cards.push_str(&format!(
            r#"<div class="raw-card">
                <div class="gif-poster" data-gif="/gif/{id}/{pose}" onclick="playGif(this)">
                    <img src="/raw_thumb/{id}/{pose}" alt="Moment {pose}" loading="lazy">
                    <span class="play-badge">â–¶ Play</span>
                </div>
                <a href="/gif_download/{id}/{pose}" class="btn-sm btn-gif-sm" download="poketbooth_{id}_moment_{pose}.gif">â¬‡ GIF #{pose}</a>
            </div>"#,
            id = sanitized_id,
            pose = pose
        ));
    }

    let gif_section = if gif_cards.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="section-card">
                <div class="section-title">2. Animated Moment GIFs (3 Snaps)</div>
                <div class="raw-grid">{cards}</div>
            </div>"#,
            cards = gif_cards
        )
    };

    let mut raw_cards = String::new();
    for pose in existing_poses {
        raw_cards.push_str(&format!(
            r#"<div class="raw-card">
                <img src="/raw_thumb/{id}/{pose}" alt="Pose {pose}" loading="lazy">
                <a href="/raw_download/{id}/{pose}" class="btn-sm" download="pose_{pose}_{id}.jpg">â¬‡ Pose {pose}</a>
            </div>"#,
            id = sanitized_id,
            pose = pose
        ));
    }

    let raw_section = if raw_cards.is_empty() {
        String::new()
    } else {
        format!(
            r#"<div class="section-card">
                <div class="section-title">3. Individual DSLR Shots</div>
                <div class="raw-grid">{cards}</div>
            </div>"#,
            cards = raw_cards
        )
    };

    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
    <title>Your Poketbooth Memory</title>
    <style>
        * {{ box-sizing: border-box; margin: 0; padding: 0; }}
        body {{
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
            background: #0F172A;
            color: #F8FAFC;
            min-height: 100vh;
            display: flex;
            flex-direction: column;
            align-items: center;
            padding: 20px 14px 36px;
        }}
        .container {{
            width: 100%;
            max-width: 480px;
            display: flex;
            flex-direction: column;
            gap: 16px;
        }}
        .header {{
            text-align: center;
            padding: 8px 4px;
        }}
        .header h1 {{
            font-size: 22px;
            font-weight: 800;
            background: linear-gradient(135deg, #818CF8 0%, #F472B6 100%);
            -webkit-background-clip: text;
            -webkit-text-fill-color: transparent;
        }}
        .header p {{ color: #94A3B8; font-size: 13px; margin-top: 6px; line-height: 1.4; }}
        .header strong {{ color: #F8FAFC; }}
        .section-card {{
            background: #1E293B;
            border-radius: 22px;
            padding: 18px;
            box-shadow: 0 14px 32px rgba(0,0,0,0.35);
            border: 1px solid #334155;
            text-align: center;
        }}
        .section-title {{
            font-size: 12px;
            font-weight: 800;
            text-transform: uppercase;
            letter-spacing: 1px;
            color: #A5B4FC;
            margin-bottom: 12px;
        }}
        .preview-wrapper {{
            border-radius: 14px;
            overflow: hidden;
            background: #0B0F19;
            margin-bottom: 14px;
            border: 1px solid #334155;
        }}
        .preview-wrapper img {{
            width: 100%;
            height: auto;
            display: block;
        }}
        .btn {{
            display: inline-block;
            width: 100%;
            padding: 14px 20px;
            font-size: 15px;
            font-weight: 700;
            color: #ffffff;
            text-decoration: none;
            background: linear-gradient(135deg, #6366F1 0%, #EC4899 100%);
            border-radius: 14px;
            box-shadow: 0 8px 20px rgba(99, 102, 241, 0.35);
            transition: transform 0.15s ease, opacity 0.15s ease;
        }}
        .btn-gif {{
            background: linear-gradient(135deg, #0EA5E9 0%, #6366F1 100%);
            box-shadow: 0 8px 20px rgba(14, 165, 233, 0.3);
        }}
        .btn-zip {{
            background: linear-gradient(135deg, #059669 0%, #10B981 100%);
            box-shadow: 0 8px 20px rgba(16, 185, 129, 0.3);
            margin-top: 10px;
        }}
        .hint {{
            font-size: 11px;
            color: #94A3B8;
            margin-top: 10px;
            line-height: 1.4;
        }}
        .gif-poster {{
            position: relative;
            cursor: pointer;
            border-radius: 8px;
            overflow: hidden;
            margin-bottom: 6px;
        }}
        .gif-poster img {{
            margin-bottom: 0 !important;
        }}
        .play-badge {{
            position: absolute;
            bottom: 6px;
            left: 50%;
            transform: translateX(-50%);
            background: rgba(15, 23, 42, 0.85);
            color: #F8FAFC;
            font-size: 10px;
            font-weight: 800;
            padding: 3px 8px;
            border-radius: 999px;
            border: 1px solid rgba(255,255,255,0.2);
            white-space: nowrap;
        }}
        .btn:active {{ transform: scale(0.98); opacity: 0.9; }}
        .raw-grid {{
            display: grid;
            grid-template-columns: repeat(3, 1fr);
            gap: 10px;
        }}
        .raw-card {{
            background: #0F172A;
            border-radius: 12px;
            padding: 6px;
            border: 1px solid #334155;
            text-align: center;
        }}
        .raw-card img {{
            width: 100%;
            height: 84px;
            object-fit: cover;
            border-radius: 8px;
            margin-bottom: 6px;
            display: block;
        }}
        .btn-sm {{
            display: block;
            padding: 7px 4px;
            font-size: 11px;
            font-weight: 700;
            color: #E2E8F0;
            background: #334155;
            border-radius: 8px;
            text-decoration: none;
        }}
        .btn-gif-sm {{
            background: linear-gradient(135deg, #0284C7 0%, #4F46E5 100%);
            color: #FFFFFF;
        }}
        .footer {{
            margin-top: 4px;
            text-align: center;
            color: #64748B;
            font-size: 12px;
        }}
    </style>
</head>
<body>
    <div class="container">
        <div class="header">
            <h1>âœ¨ YOUR MEMORIES ARE READY! âœ¨</h1>
            <p>{subtitle}</p>
        </div>

        <div class="section-card">
            <div class="section-title">1. Print Collage</div>
            <div class="preview-wrapper">
                <img src="/photo_thumb/{id}" alt="Poketbooth Composite Photo" loading="eager">
            </div>
            <a href="/download/{id}" class="btn" download="poketbooth_{id}.jpg">
                ðŸ“¥ Save Print Collage (HD)
            </a>
            <a href="/download_all/{id}" class="btn btn-zip" download="poketbooth_{id}_all.zip">
                ðŸ“¦ Save All Photos &amp; GIFs (ZIP)
            </a>
            <div class="hint">
                iPhone: tap <strong>Save</strong> â†’ Download, or long-press the photo â†’ <strong>Save to Photos</strong>.<br>
                Tap any GIF card below to preview animation.
            </div>
        </div>

        {gif_section}

        {raw_section}

        <script>
        function playGif(el) {{
            if (el.dataset.playing === '1') return;
            el.dataset.playing = '1';
            var badge = el.querySelector('.play-badge');
            if (badge) badge.textContent = 'Loading...';
            var img = el.querySelector('img');
            var src = el.dataset.gif;
            var loader = new Image();
            loader.onload = function() {{
                img.src = src;
                if (badge) badge.remove();
            }};
            loader.onerror = function() {{
                el.dataset.playing = '0';
                if (badge) badge.textContent = 'Retry â–¶';
            }};
            loader.src = src;
        }}
        </script>

        <div class="footer">
            Poketbooth &bull; Studio Print &amp; Original DSLR Quality
        </div>
    </div>
</body>
</html>"#,
        id = sanitized_id,
        subtitle = subtitle,
        gif_section = gif_section,
        raw_section = raw_section
    );

    Html(html)
}

async fn handle_raw_thumb(
    State(sm): State<Arc<SessionModel>>,
    Path((id, pose)): Path<(String, String)>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if !matches!(pose.as_str(), "1" | "2" | "3") {
        return Err(StatusCode::BAD_REQUEST);
    }

    let thumb_res = tokio::task::spawn_blocking(move || -> Result<Vec<u8>, StatusCode> {
        let path = resolve_raw_path(&sm, &sanitized_id, &pose);
        if !path.exists() {
            return Err(StatusCode::NOT_FOUND);
        }
        let img = image::open(&path).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let resized = img.resize(480, 320, image::imageops::FilterType::Triangle);
        let mut buf = std::io::Cursor::new(Vec::new());
        resized
            .write_to(&mut buf, image::ImageFormat::Jpeg)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(buf.into_inner())
    })
    .await;

    match thumb_res {
        Ok(Ok(data)) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(data))
            .unwrap()),
        Ok(Err(status)) => Err(status),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_raw_photo(
    State(sm): State<Arc<SessionModel>>,
    Path((id, pose)): Path<(String, String)>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if !matches!(pose.as_str(), "1" | "2" | "3") {
        return Err(StatusCode::BAD_REQUEST);
    }

    let path = resolve_raw_path_existing(sm, sanitized_id, pose)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(data))
            .unwrap()),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_raw_download(
    State(sm): State<Arc<SessionModel>>,
    Path((id, pose)): Path<(String, String)>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if !matches!(pose.as_str(), "1" | "2" | "3") {
        return Err(StatusCode::BAD_REQUEST);
    }

    let path = resolve_raw_path_existing(sm, sanitized_id.clone(), pose.clone())
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => {
            let filename = format!("attachment; filename=\"pose_{}_{}.jpg\"", pose, sanitized_id);
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CONTENT_DISPOSITION, filename)
                .body(Body::from(data))
                .unwrap())
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_photo(
    State(sm): State<Arc<SessionModel>>,
    Path(id): Path<String>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();

    let path = resolve_composite_path_existing(sm, sanitized_id)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => {
            let response = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CACHE_CONTROL, "public, max-age=86400")
                .body(Body::from(data))
                .unwrap();
            Ok(response)
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_download(
    State(sm): State<Arc<SessionModel>>,
    Path(id): Path<String>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();

    let path = resolve_composite_path_existing(sm, sanitized_id.clone())
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => {
            let filename = format!("attachment; filename=\"photobooth_{}.jpg\"", sanitized_id);
            let response = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CONTENT_DISPOSITION, filename)
                .body(Body::from(data))
                .unwrap();
            Ok(response)
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_gif_photo(
    State(sm): State<Arc<SessionModel>>,
    Path(id): Path<String>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();

    let path = resolve_or_build_gif(sm, sanitized_id)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/gif")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(data))
            .unwrap()),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_gif_download(
    State(sm): State<Arc<SessionModel>>,
    Path(id): Path<String>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();

    let path = resolve_or_build_gif(sm, sanitized_id.clone())
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => {
            let filename = format!("attachment; filename=\"poketbooth_{}.gif\"", sanitized_id);
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/gif")
                .header(header::CONTENT_DISPOSITION, filename)
                .body(Body::from(data))
                .unwrap())
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_gif_pose_photo(
    State(sm): State<Arc<SessionModel>>,
    Path((id, pose)): Path<(String, String)>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if !matches!(pose.as_str(), "1" | "2" | "3") {
        return Err(StatusCode::BAD_REQUEST);
    }

    let path = resolve_or_build_pose_gif(sm, sanitized_id, pose)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/gif")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(data))
            .unwrap()),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_gif_pose_download(
    State(sm): State<Arc<SessionModel>>,
    Path((id, pose)): Path<(String, String)>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    if !matches!(pose.as_str(), "1" | "2" | "3") {
        return Err(StatusCode::BAD_REQUEST);
    }

    let path = resolve_or_build_pose_gif(sm, sanitized_id.clone(), pose.clone())
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    match fs::read(&path).await {
        Ok(data) => {
            let filename = format!(
                "attachment; filename=\"poketbooth_{}_moment_{}.gif\"",
                sanitized_id, pose
            );
            Ok(Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/gif")
                .header(header::CONTENT_DISPOSITION, filename)
                .body(Body::from(data))
                .unwrap())
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_logs_api() -> Response<Body> {
    let logs = LoggerService::get_recent_logs();
    let json = serde_json::to_string(&logs).unwrap_or_else(|_| "[]".into());
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from(json))
        .unwrap()
}

async fn handle_logs_raw() -> Response<Body> {
    match tokio::task::spawn_blocking(LoggerService::read_full_log_file).await {
        Ok(Ok(content)) => Response::builder()
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CONTENT_DISPOSITION, "attachment; filename=\"photobooth.log\"")
            .body(Body::from(content))
            .unwrap(),
        Ok(Err(_)) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("No log file found on kiosk."))
            .unwrap(),
        Err(_) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("Failed to read log file."))
            .unwrap(),
    }
}

async fn handle_logs_page() -> Html<String> {
    let raw_logs = LoggerService::get_recent_logs();
    let mut log_html = String::new();

    for line in &raw_logs {
        let (color, bg) = if line.contains("ERROR") || line.contains("error") {
            ("#f87171", "rgba(239, 68, 68, 0.15)")
        } else if line.contains("WARN") || line.contains("warn") {
            ("#fbbf24", "rgba(245, 158, 11, 0.12)")
        } else if line.contains("INFO") {
            ("#38bdf8", "transparent")
        } else {
            ("#94a3b8", "transparent")
        };

        let escaped = line
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");

        log_html.push_str(&format!(
            r#"<div style="color: {}; background: {}; padding: 3px 8px; border-radius: 4px; font-family: 'Consolas', 'Courier New', monospace; font-size: 13px; line-height: 1.45; word-break: break-all;">{}</div>"#,
            color, bg, escaped
        ));
    }

    if log_html.is_empty() {
        log_html.push_str(r#"<div style="color: #64748b; padding: 12px; font-style: italic;">No logs recorded yet.</div>"#);
    }

    let html = format!(
        r#"<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Poketbooth - Remote Diagnostics & Logs</title>
    <style>
        body {{
            margin: 0; padding: 20px;
            background: #0B0F19; color: #F1F5F9;
            font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
        }}
        .container {{ max-width: 1000px; margin: 0 auto; }}
        .header {{
            display: flex; justify-content: space-between; align-items: center;
            background: #111827; border: 1px solid #1F2937;
            padding: 18px 24px; border-radius: 16px; margin-bottom: 16px;
        }}
        .title h1 {{ margin: 0; font-size: 20px; font-weight: 800; color: #818CF8; }}
        .title p {{ margin: 4px 0 0; font-size: 13px; color: #94A3B8; }}
        .actions a, .actions button {{
            display: inline-flex; align-items: center; gap: 6px;
            background: #312E81; color: #E0E7FF; text-decoration: none;
            padding: 8px 16px; border-radius: 999px; font-size: 13px; font-weight: 600;
            border: 1px solid #4338CA; cursor: pointer; transition: all 0.2s;
        }}
        .actions a:hover, .actions button:hover {{ background: #4338CA; }}
        .badge {{
            display: inline-block; padding: 2px 8px; border-radius: 12px;
            font-size: 11px; font-weight: 700; background: #064E3B; color: #6EE7B7;
            margin-left: 8px;
        }}
        .log-box {{
            background: #090D16; border: 1px solid #1E293B; border-radius: 16px;
            padding: 16px; min-height: 480px; max-height: 75vh; overflow-y: auto;
            box-shadow: 0 10px 25px -5px rgba(0, 0, 0, 0.5);
        }}
    </style>
</head>
<body>
    <div class="container">
        <div class="header">
            <div class="title">
                <h1>ðŸ“¸ Poketbooth Diagnostics <span class="badge">LIVE</span></h1>
                <p>Real-time terminal stream from remote kiosk â€¢ Auto-refreshes every 3s</p>
            </div>
            <div class="actions">
                <button onclick="location.reload()">ðŸ”„ Refresh</button>
                <a href="/logs/raw">ðŸ“¥ Download .log</a>
            </div>
        </div>
        <div class="log-box" id="logBox">
            {}
        </div>
    </div>
    <script>
        // Auto-scroll to the bottom of the log viewer
        const logBox = document.getElementById('logBox');
        logBox.scrollTop = logBox.scrollHeight;

        // Auto reload log every 3 seconds
        setInterval(async () => {{
            try {{
                const res = await fetch('/api/logs');
                if (res.ok) {{
                    const logs = await res.json();
                    let html = '';
                    for (const line of logs) {{
                        let color = '#94a3b8';
                        let bg = 'transparent';
                        if (line.includes('ERROR') || line.includes('error')) {{
                            color = '#f87171'; bg = 'rgba(239, 68, 68, 0.15)';
                        }} else if (line.includes('WARN') || line.includes('warn')) {{
                            color = '#fbbf24'; bg = 'rgba(245, 158, 11, 0.12)';
                        }} else if (line.includes('INFO')) {{
                            color = '#38bdf8';
                        }}
                        const esc = line.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
                        html += `<div style="color: ${{color}}; background: ${{bg}}; padding: 3px 8px; border-radius: 4px; font-family: monospace; font-size: 13px; line-height: 1.45; word-break: break-all;">${{esc}}</div>`;
                    }}
                    const isAtBottom = (logBox.scrollHeight - logBox.scrollTop - logBox.clientHeight) < 40;
                    logBox.innerHTML = html;
                    if (isAtBottom) {{ logBox.scrollTop = logBox.scrollHeight; }}
                }}
            }} catch (e) {{}}
        }}, 3000);
    </script>
</body>
</html>"#,
        log_html
    );

    Html(html)
}

async fn handle_photo_thumb(
    State(sm): State<Arc<SessionModel>>,
    Path(id): Path<String>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let path = resolve_composite_path_existing(sm, sanitized_id)
        .await?
        .ok_or(StatusCode::NOT_FOUND)?;

    let thumb_bytes = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
        let img = image::open(&path).ok()?;
        let resized = if img.width() > 960 || img.height() > 960 {
            img.resize(960, 960, image::imageops::FilterType::Triangle)
        } else {
            img
        };
        let mut buf = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 82);
        enc.encode_image(&resized).ok()?;
        Some(buf)
    })
    .await
    .ok()
    .flatten();

    match thumb_bytes {
        Some(data) => Ok(Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "image/jpeg")
            .header(header::CACHE_CONTROL, "public, max-age=86400")
            .body(Body::from(data))
            .unwrap()),
        None => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_download_all(
    State(sm): State<Arc<SessionModel>>,
    Path(id): Path<String>,
) -> Result<Response<Body>, StatusCode> {
    let sanitized_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();

    let id_for_bg = sanitized_id.clone();
    let zip_bytes = tokio::task::spawn_blocking(move || -> Option<Vec<u8>> {
        let mut entries: Vec<(String, Vec<u8>)> = Vec::new();

        if let Ok(Some(session)) = sm.get_session(&id_for_bg) {
            let comp = PathBuf::from(&session.composite_path);
            if comp.exists() {
                if let Ok(bytes) = std::fs::read(&comp) {
                    entries.push(("collage.jpg".to_string(), bytes));
                }
            }
            if let Some(comp_dir) = comp.parent() {
                for pose in 1..=3u8 {
                    let gif_path =
                        comp_dir.join(format!("session_{}_pose_{}.gif", id_for_bg, pose));
                    if gif_path.exists() {
                        if let Ok(bytes) = std::fs::read(&gif_path) {
                            entries.push((format!("moment_{}.gif", pose), bytes));
                        }
                    }
                }
                if let Some(event_dir) = comp_dir.parent() {
                    for pose in 1..=3u8 {
                        let raw_path = event_dir
                            .join("raw")
                            .join(format!("session_{}_pose_{}.jpg", id_for_bg, pose));
                        if raw_path.exists() {
                            if let Ok(bytes) = std::fs::read(&raw_path) {
                                entries.push((format!("pose_{}.jpg", pose), bytes));
                            }
                        }
                    }
                }
            }
        }

        if entries.is_empty() {
            return None;
        }
        Some(build_zip_store(&entries))
    })
    .await
    .ok()
    .flatten()
    .ok_or(StatusCode::NOT_FOUND)?;

    let filename = format!(
        "attachment; filename=\"poketbooth_{}_all.zip\"",
        sanitized_id
    );
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_DISPOSITION, filename)
        .body(Body::from(zip_bytes))
        .unwrap())
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// Builds a valid ZIP archive using STORE (method 0) â€” zero CPU overhead for JPEGs & GIFs.
fn build_zip_store(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let offset = out.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;

        // Local file header (30 bytes + filename)
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: STORE
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes()); // compressed size
        out.extend_from_slice(&size.to_le_bytes()); // uncompressed size
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory file header (46 bytes + filename)
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes()); // flags
        central.extend_from_slice(&0u16.to_le_bytes()); // method: STORE
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk number
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central);

    // End of central directory record (22 bytes)
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crc32_and_build_zip_store() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let zip = build_zip_store(&[
            ("collage.jpg".to_string(), b"FAKEJPEG".to_vec()),
            ("moment_1.gif".to_string(), b"GIF89a".to_vec()),
        ]);
        // Starts with local file header signature PK\x03\x04
        assert_eq!(&zip[0..4], &[0x50, 0x4B, 0x03, 0x04]);
        // Ends with EOCD signature PK\x05\x06 at len - 22
        let eocd = &zip[zip.len() - 22..];
        assert_eq!(&eocd[0..4], &[0x50, 0x4B, 0x05, 0x06]);
        assert_eq!(u16::from_le_bytes([eocd[8], eocd[9]]), 2);
        assert_eq!(u16::from_le_bytes([eocd[10], eocd[11]]), 2);
    }
}
