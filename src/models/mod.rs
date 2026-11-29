pub mod config_model;
pub mod event_model;
pub mod session_model;
pub mod template_model;

pub use config_model::{AppConfig, APP_VERSION, CONFIG_FILE_PATH};
pub use event_model::{EventConfig, EVENTS_FILE_PATH};
pub use session_model::{PhotoSession, SessionModel, DEFAULT_DB_PATH};
pub use template_model::TemplateConfig;
