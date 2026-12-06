use chrono::Local;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub const EVENTS_FILE_PATH: &str = "events.json";

fn default_backdrop_idle_seconds() -> u32 {
    300
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventConfig {
    pub id: String,
    pub name: String,
    pub folder_name: String,
    pub created_at: String,
    pub paper_size: String,   // "4R" or "2R"
    pub orientation: String,  // "Portrait" or "Landscape"
    pub active_template_id: String,
    #[serde(default)]
    pub template_ids: Vec<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub backdrop_path: String,
    #[serde(default = "default_backdrop_idle_seconds")]
    pub backdrop_idle_seconds: u32,
    #[serde(skip)]
    pub events_dir_override: Option<PathBuf>,
}

impl EventConfig {
    /// Returns the list of template IDs belonging to this event (backward-compatible).
    pub fn effective_template_ids(&self) -> Vec<String> {
        if !self.template_ids.is_empty() {
            self.template_ids.clone()
        } else if !self.active_template_id.is_empty() {
            vec![self.active_template_id.clone()]
        } else {
            vec!["default-4r-3pose".to_string()]
        }
    }

    /// Creates a new event with a sanitized date-prefixed folder slug and default templates.
    pub fn new(name: &str, paper_size: &str, orientation: &str, template_id: &str) -> Self {
        let trimmed = name.trim();
        let display_name = if trimmed.is_empty() {
            "Untitled Event".to_string()
        } else {
            trimmed.to_string()
        };
        let date_prefix = Local::now().format("%Y-%m-%d").to_string();
        let slug = Self::slugify(&display_name);
        let folder_name = format!("{}_{}", date_prefix, slug);

        let mut initial_templates = vec![template_id.to_string()];
        if !initial_templates.iter().any(|id| id == "default-2x6-strip") {
            initial_templates.push("default-2x6-strip".to_string());
        }

        Self {
            id: Uuid::new_v4().to_string(),
            name: display_name,
            folder_name,
            created_at: Local::now().to_rfc3339(),
            paper_size: if paper_size.eq_ignore_ascii_case("2R") {
                "2R".to_string()
            } else {
                "4R".to_string()
            },
            orientation: if orientation.eq_ignore_ascii_case("Portrait") {
                "Portrait".to_string()
            } else {
                "Landscape".to_string()
            },
            active_template_id: template_id.to_string(),
            template_ids: initial_templates,
            archived: false,
            backdrop_path: String::new(),
            backdrop_idle_seconds: default_backdrop_idle_seconds(),
            events_dir_override: None,
        }
    }

    pub fn slugify(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut prev_dash = false;
        for ch in input.chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch.to_ascii_lowercase());
                prev_dash = false;
            } else if !prev_dash && !out.is_empty() {
                out.push('-');
                prev_dash = true;
            }
        }
        let trimmed = out.trim_matches('-').to_string();
        if trimmed.is_empty() {
            "event".to_string()
        } else {
            trimmed
        }
    }

    pub fn base_dir(&self) -> PathBuf {
        match &self.events_dir_override {
            Some(root) => root.join(&self.folder_name),
            None => PathBuf::from("output").join("events").join(&self.folder_name),
        }
    }

    pub fn raw_dir(&self) -> PathBuf {
        self.base_dir().join("raw")
    }

    pub fn composites_dir(&self) -> PathBuf {
        self.base_dir().join("composites")
    }

    pub fn prints_dir(&self) -> PathBuf {
        self.base_dir().join("prints")
    }

    /// Creates the structured per-event directory hierarchy on disk.
    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        fs::create_dir_all(self.raw_dir())?;
        fs::create_dir_all(self.composites_dir())?;
        fs::create_dir_all(self.prints_dir())?;
        Ok(())
    }

    pub fn load_all<P: AsRef<Path>>(path: P) -> Vec<EventConfig> {
        let path_ref = path.as_ref();
        if path_ref.exists() {
            if let Ok(content) = fs::read_to_string(path_ref) {
                let clean = content.trim_start_matches('\u{feff}');
                if let Ok(events) = serde_json::from_str::<Vec<EventConfig>>(clean) {
                    if !events.is_empty() {
                        return events;
                    }
                }
            }
        }

        let default_event = Self::new("Default Event", "4R", "Landscape", "default-4r-3pose");
        let _ = default_event.ensure_dirs();
        let list = vec![default_event];
        let _ = Self::save_all(&list, path_ref);
        list
    }

    pub fn save_all<P: AsRef<Path>>(events: &[EventConfig], path: P) -> anyhow::Result<()> {
        let json = serde_json::to_string_pretty(events)?;
        fs::write(path, json)?;
        Ok(())
    }
}
