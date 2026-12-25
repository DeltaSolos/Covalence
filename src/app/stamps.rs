use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::app::AppConfig;
use crate::model::{Point, Rect, Shape, Stroke};

/// Monochrome GTK4 wireframe outline icon selectable when creating or editing a user stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum StampIcon {
    #[default]
    Star,
    Check,
    Cross,
    Bookmark,
    Flag,
    Heart,
    Bolt,
    Circle,
    Triangle,
    Square,
    Diamond,
    Arrow,
    Sigma,
    Pi,
    Infinity,
    Pen,
}

impl StampIcon {
    pub const ALL: &'static [StampIcon] = &[
        Self::Star,
        Self::Check,
        Self::Cross,
        Self::Bookmark,
        Self::Flag,
        Self::Heart,
        Self::Bolt,
        Self::Circle,
        Self::Triangle,
        Self::Square,
        Self::Diamond,
        Self::Arrow,
        Self::Sigma,
        Self::Pi,
        Self::Infinity,
        Self::Pen,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Star => "Star",
            Self::Check => "Check",
            Self::Cross => "Cross",
            Self::Bookmark => "Bookmark",
            Self::Flag => "Flag",
            Self::Heart => "Heart",
            Self::Bolt => "Bolt",
            Self::Circle => "Circle",
            Self::Triangle => "Triangle",
            Self::Square => "Square",
            Self::Diamond => "Diamond",
            Self::Arrow => "Arrow",
            Self::Sigma => "Sigma",
            Self::Pi => "Pi",
            Self::Infinity => "Infinity",
            Self::Pen => "Signature",
        }
    }

    pub fn next_cycle(self) -> Self {
        let idx = Self::ALL.iter().position(|&x| x == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }
}

/// Reusable vector stamp or saved signature template (normalized to origin `(0, 0)`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StampTemplate {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon: StampIcon,
    pub width: f32,
    pub height: f32,
    pub strokes: Vec<Stroke>,
    pub shapes: Vec<Shape>,
}

impl StampTemplate {
    /// Captures a selection of strokes & shapes from a page as a normalized reusable stamp.
    pub fn from_selection(
        name: impl Into<String>,
        icon: StampIcon,
        strokes: &[Stroke],
        shapes: &[Shape],
    ) -> Option<Self> {
        let mut bbox: Option<Rect> = None;
        for s in strokes {
            if let Some(b) = s.bounding_box() {
                bbox = Some(match bbox {
                    Some(acc) => acc.union(&b),
                    None => b,
                });
            }
        }
        for sh in shapes {
            let b = sh.bounding_box();
            bbox = Some(match bbox {
                Some(acc) => acc.union(&b),
                None => b,
            });
        }
        let b = bbox?;
        let mut norm_strokes: Vec<Stroke> = strokes.to_vec();
        for s in &mut norm_strokes {
            s.translate(-b.x, -b.y);
        }
        let mut norm_shapes: Vec<Shape> = shapes.to_vec();
        for sh in &mut norm_shapes {
            sh.translate(-b.x, -b.y);
            sh.proposed = false;
        }
        let name = name.into();
        let slug: String = name
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        Some(Self {
            id: format!("stamp_{}", if slug.is_empty() { "custom" } else { &slug }),
            name,
            icon,
            width: b.w.max(12.0),
            height: b.h.max(12.0),
            strokes: norm_strokes,
            shapes: norm_shapes,
        })
    }

    /// Instantiates this stamp centered at `center_pt` on `page_index` with fresh IDs.
    pub fn instantiate_at(
        &self,
        page_index: usize,
        center_pt: Point,
        mut alloc_id: impl FnMut() -> u64,
    ) -> (Vec<Stroke>, Vec<Shape>) {
        let dx = center_pt.x - self.width * 0.5;
        let dy = center_pt.y - self.height * 0.5;
        let mut out_strokes = Vec::with_capacity(self.strokes.len());
        for s in &self.strokes {
            let mut copy = s.clone();
            copy.id = alloc_id();
            copy.page_index = page_index;
            copy.translate(dx, dy);
            out_strokes.push(copy);
        }
        let mut out_shapes = Vec::with_capacity(self.shapes.len());
        for sh in &self.shapes {
            let mut copy = sh.clone();
            copy.id = format!("sh_{}", alloc_id());
            copy.page_index = page_index;
            copy.proposed = false;
            copy.translate(dx, dy);
            out_shapes.push(copy);
        }
        (out_strokes, out_shapes)
    }
}

/// Persistent user stamp library stored in `~/.config/covalence/stamps.json` (no bloat built-ins).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StampLibrary {
    pub custom: Vec<StampTemplate>,
}

impl StampLibrary {
    pub fn default_path() -> PathBuf {
        AppConfig::config_dir().join("stamps.json")
    }

    pub fn load_default() -> Self {
        let path = Self::default_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(lib) = serde_json::from_str::<Self>(&raw) {
                return lib;
            }
        }
        Self::default()
    }

    pub fn save_default(&self) -> Result<PathBuf, String> {
        let path = Self::default_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body =
            serde_json::to_string_pretty(self).map_err(|e| format!("serialize stamps: {e}"))?;
        let tmp = path.with_extension("json.covtmp");
        fs::write(&tmp, &body).map_err(|e| format!("write stamps: {e}"))?;
        fs::rename(&tmp, &path).map_err(|e| format!("rename stamps: {e}"))?;
        Ok(path)
    }

    pub fn all_stamps(&self) -> &[StampTemplate] {
        &self.custom
    }

    pub fn add_custom(&mut self, tpl: StampTemplate) {
        self.custom.push(tpl);
    }

    pub fn update_stamp(&mut self, index: usize, name: String, icon: StampIcon) -> bool {
        if let Some(st) = self.custom.get_mut(index) {
            if !name.trim().is_empty() {
                st.name = name.trim().to_string();
            }
            st.icon = icon;
            true
        } else {
            false
        }
    }

    pub fn remove_stamp(&mut self, index: usize) -> bool {
        if index < self.custom.len() {
            self.custom.remove(index);
            true
        } else {
            false
        }
    }
}
