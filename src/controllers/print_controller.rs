use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{error, info};

use crate::models::{AppConfig, SessionModel};
use crate::services::PrinterProvider;

pub struct PrintController {
    printer_provider: Arc<RwLock<Box<dyn PrinterProvider>>>,
    session_model: Arc<SessionModel>,
    _config: Arc<RwLock<AppConfig>>,
}

impl PrintController {
    pub fn new(
        printer_provider: Arc<RwLock<Box<dyn PrinterProvider>>>,
        session_model: Arc<SessionModel>,
        config: Arc<RwLock<AppConfig>>,
    ) -> Self {
        Self {
            printer_provider,
            session_model,
            _config: config,
        }
    }

    pub async fn print_session(
        &self,
        session_id: String,
        image_path: PathBuf,
        is_strip_2x6: bool,
        copies: u8,
    ) -> anyhow::Result<()> {
        info!(
            "Dispatching print for session {} to active printer provider",
            session_id
        );

        let printer_lock = self.printer_provider.clone();
        let path_clone = image_path.clone();
        tokio::task::spawn_blocking(move || {
            let provider = printer_lock.blocking_read();
            provider.print_image(&path_clone, is_strip_2x6, copies)
        })
        .await
        .map_err(|e| anyhow::anyhow!("Print task panicked: {}", e))??;

        let session_model = self.session_model.clone();
        match tokio::task::spawn_blocking(move || session_model.increment_printed_copies(&session_id))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => error!("Failed to increment printed copies in DB: {:?}", e),
            Err(e) => error!("Failed to join DB increment task: {:?}", e),
        }

        Ok(())
    }
}
