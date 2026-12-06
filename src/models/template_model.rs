use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlotCoordinate {
    pub index: usize,
    #[serde(default)]
    pub photo_number: usize, // 1-based Photo #1/#2/#3 assigned to this box (0 = fallback to index + 1)
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl SlotCoordinate {
    /// Returns the 0-based captured photo index assigned to this box.
    pub fn effective_photo_index(&self) -> usize {
        if self.photo_number > 0 {
            self.photo_number - 1
        } else {
            self.index
        }
    }

    /// Returns the 1-based Photo # label (1, 2, or 3) assigned to this box.
    pub fn effective_photo_number(&self) -> usize {
        if self.photo_number > 0 {
            self.photo_number
        } else {
            self.index + 1
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TemplateConfig {
    pub id: String,
    pub name: String,
    pub canvas_width: u32,
    pub canvas_height: u32,
    pub overlay_png: String,
    pub is_strip_2x6: bool,
    #[serde(default)]
    pub paper_size: String,  // "4R" or "2R"
    #[serde(default)]
    pub orientation: String, // "Portrait" or "Landscape"
    pub slots: Vec<SlotCoordinate>,
}

impl TemplateConfig {
    pub fn effective_paper_size(&self) -> &str {
        if !self.paper_size.is_empty() {
            &self.paper_size
        } else if self.is_strip_2x6 {
            "2R"
        } else {
            "4R"
        }
    }

    pub fn effective_orientation(&self) -> &str {
        if !self.orientation.is_empty() {
            &self.orientation
        } else if self.canvas_height > self.canvas_width {
            "Portrait"
        } else {
            "Landscape"
        }
    }

    /// Strips any existing trailing paper-size suffix so switching 2R/4R never duplicates tags.
    pub fn normalize_base_name(raw: &str) -> String {
        let mut s = raw.trim().to_string();
        loop {
            let lower = s.to_ascii_lowercase();
            let stripped = [
                " • 2r", " • 4r", " - 2r", " - 4r", " (2r)", " (4r)",
                " • 2r portrait", " • 2r landscape", " • 4r portrait", " • 4r landscape",
                " (2r portrait)", " (2r landscape)", " (4r portrait)", " (4r landscape)",
            ]
            .iter()
            .find_map(|sfx| {
                if lower.ends_with(sfx) {
                    Some(s[..s.len() - sfx.len()].trim_end().to_string())
                } else {
                    None
                }
            });
            match stripped {
                Some(next) => s = next,
                None => break,
            }
        }
        s
    }

    pub fn display_name_with_type(&self) -> String {
        let base = Self::normalize_base_name(&self.name);
        let label = if base.is_empty() { "Template" } else { &base };
        format!("{} • {}", label, self.effective_paper_size())
    }

    /// Returns default 3-pose slot coordinates for the given paper size and orientation at 300 DPI.
    pub fn preset_slots(paper_size: &str, orientation: &str) -> (u32, u32, bool, Vec<SlotCoordinate>) {
        let is_2r = paper_size.eq_ignore_ascii_case("2R");
        let is_portrait = orientation.eq_ignore_ascii_case("Portrait");
        match (is_2r, is_portrait) {
            // 4R Landscape (1800x1200)
            (false, false) => (
                1800,
                1200,
                false,
                vec![
                    SlotCoordinate { index: 0, photo_number: 1, x: 60, y: 60, width: 810, height: 1080 },
                    SlotCoordinate { index: 1, photo_number: 2, x: 930, y: 60, width: 810, height: 510 },
                    SlotCoordinate { index: 2, photo_number: 3, x: 930, y: 630, width: 810, height: 510 },
                ],
            ),
            // 4R Portrait (1200x1800)
            (false, true) => (
                1200,
                1800,
                false,
                vec![
                    SlotCoordinate { index: 0, photo_number: 1, x: 60, y: 60, width: 1080, height: 780 },
                    SlotCoordinate { index: 1, photo_number: 2, x: 60, y: 880, width: 520, height: 640 },
                    SlotCoordinate { index: 2, photo_number: 3, x: 620, y: 880, width: 520, height: 640 },
                ],
            ),
            // 2R Strip Portrait (1200x1800, dual 2x6 vertical strips)
            (true, true) => (
                1200,
                1800,
                true,
                vec![
                    SlotCoordinate { index: 0, photo_number: 1, x: 50, y: 60, width: 500, height: 480 },
                    SlotCoordinate { index: 1, photo_number: 2, x: 50, y: 580, width: 500, height: 480 },
                    SlotCoordinate { index: 2, photo_number: 3, x: 50, y: 1100, width: 500, height: 480 },
                ],
            ),
            // 2R Strip Landscape (1800x1200, dual 6x2 horizontal strips stacked)
            (true, false) => (
                1800,
                1200,
                true,
                vec![
                    SlotCoordinate { index: 0, photo_number: 1, x: 50, y: 50, width: 500, height: 480 },
                    SlotCoordinate { index: 1, photo_number: 2, x: 590, y: 50, width: 500, height: 480 },
                    SlotCoordinate { index: 2, photo_number: 3, x: 1130, y: 50, width: 500, height: 480 },
                ],
            ),
        }
    }

    pub fn default_templates() -> Vec<TemplateConfig> {
        let (_, _, _, slots_4r_land) = Self::preset_slots("4R", "Landscape");
        let (_, _, _, slots_2r_port) = Self::preset_slots("2R", "Portrait");
        vec![
            TemplateConfig {
                id: "default-4r-3pose".to_string(),
                name: "4R Postcard (3 Poses)".to_string(),
                canvas_width: 1800,
                canvas_height: 1200,
                overlay_png: "assets/templates/default_4r_overlay.png".to_string(),
                is_strip_2x6: false,
                paper_size: "4R".to_string(),
                orientation: "Landscape".to_string(),
                slots: slots_4r_land,
            },
            TemplateConfig {
                id: "default-2x6-strip".to_string(),
                name: "2R Photo Strip (2x6 Dual Cut)".to_string(),
                canvas_width: 1200,
                canvas_height: 1800,
                overlay_png: "assets/templates/default_strip_overlay.png".to_string(),
                is_strip_2x6: true,
                paper_size: "2R".to_string(),
                orientation: "Portrait".to_string(),
                slots: slots_2r_port,
            },
        ]
    }

    pub fn load_from_file<P: AsRef<Path>>(path: P) -> anyhow::Result<Vec<TemplateConfig>> {
        let content = fs::read_to_string(path)?;
        let templates: Vec<TemplateConfig> = serde_json::from_str(&content)?;
        Ok(templates)
    }

    pub fn save_to_file<P: AsRef<Path>>(
        templates: &[TemplateConfig],
        path: P,
    ) -> anyhow::Result<()> {
        let content = serde_json::to_string_pretty(templates)?;
        fs::write(path, content)?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn find_by_id<'a>(templates: &'a [TemplateConfig], id: &str) -> Option<&'a TemplateConfig> {
        templates.iter().find(|t| t.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_base_name_and_auto_type_label() {
        assert_eq!(TemplateConfig::normalize_base_name("  Majlis Kahwin (2R)  "), "Majlis Kahwin");
        assert_eq!(TemplateConfig::normalize_base_name("Gala Night • 4R"), "Gala Night");
        assert_eq!(TemplateConfig::normalize_base_name("Retro - 2R"), "Retro");

        let (_, _, _, slots) = TemplateConfig::preset_slots("2R", "Portrait");
        let tmpl = TemplateConfig {
            id: "t1".into(),
            name: "Wedding Frame (4R)".into(),
            canvas_width: 1200,
            canvas_height: 1800,
            overlay_png: String::new(),
            is_strip_2x6: true,
            paper_size: "2R".into(),
            orientation: "Portrait".into(),
            slots,
        };
        assert_eq!(tmpl.display_name_with_type(), "Wedding Frame • 2R");
    }
}
