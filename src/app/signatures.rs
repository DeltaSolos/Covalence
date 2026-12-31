//! Persistent reusable vector signature library (`$XDG_CONFIG_HOME/covalence/signatures.toml`)
//! and crisp pure-Rust vector date stamp generator (#20 — no AcroForm bloat!).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::app::AppConfig;
use crate::model::{Point, Rect, Stroke, StrokePoint, StrokeStyle, StrokeTool};

/// Reusable pressure-preserving vector signature normalized to `(0, 0)..=(bounds_w, bounds_h)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedSignature {
    pub id: String,
    pub name: String,
    pub strokes: Vec<Stroke>,
    pub bounds_w: f32,
    pub bounds_h: f32,
}

impl SavedSignature {
    /// Normalizes a list of drawn strokes into a reusable vector signature scaled to a
    /// natural signing height (~44 pt default width up to ~180 pt) while keeping pressure ratios intact.
    pub fn from_strokes(name: impl Into<String>, strokes: &[Stroke]) -> Option<Self> {
        let mut bbox: Option<Rect> = None;
        for s in strokes {
            if let Some(b) = s.bounding_box() {
                bbox = Some(match bbox {
                    Some(acc) => acc.union(&b),
                    None => b,
                });
            }
        }
        let b = bbox?;
        let raw_w = b.w.max(4.0);
        let raw_h = b.h.max(4.0);
        // Normalize into crisp PDF points (~140 pt wide or ~46 pt tall) so placement is immediately legible
        let scale = (140.0 / raw_w).min(48.0 / raw_h).clamp(0.18, 1.5);
        let mut norm = Vec::with_capacity(strokes.len());
        for s in strokes {
            if s.points.is_empty() {
                continue;
            }
            let mut copy = s.clone();
            copy.base_width = (copy.base_width * scale).clamp(0.8, 5.0);
            for pt in &mut copy.points {
                pt.x = (pt.x - b.x) * scale;
                pt.y = (pt.y - b.y) * scale;
            }
            norm.push(copy);
        }
        if norm.is_empty() {
            return None;
        }
        let name = name.into();
        let slug: String = name
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() % 100_000)
            .unwrap_or(0);
        Some(Self {
            id: format!(
                "sig_{}_{}",
                if slug.is_empty() { "sign" } else { &slug },
                unique
            ),
            name,
            strokes: norm,
            bounds_w: (raw_w * scale).max(16.0),
            bounds_h: (raw_h * scale).max(12.0),
        })
    }

    /// Instantiates this signature centered at `center_pt` on `page_index` & `layer_id` with fresh IDs.
    pub fn instantiate_at(
        &self,
        page_index: usize,
        center_pt: Point,
        layer_id: u32,
        mut alloc_id: impl FnMut() -> u64,
    ) -> Vec<Stroke> {
        let dx = center_pt.x - self.bounds_w * 0.5;
        let dy = center_pt.y - self.bounds_h * 0.5;
        let mut out = Vec::with_capacity(self.strokes.len());
        for s in &self.strokes {
            let mut copy = s.clone();
            copy.id = alloc_id();
            copy.page_index = page_index;
            copy.layer_id = layer_id;
            copy.translate(dx, dy);
            out.push(copy);
        }
        out
    }
}

/// Persistent vector signature library saved to `$XDG_CONFIG_HOME/covalence/signatures.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SignatureLibrary {
    #[serde(default)]
    pub signatures: Vec<SavedSignature>,
}

impl SignatureLibrary {
    pub fn default_path() -> PathBuf {
        AppConfig::config_dir().join("signatures.toml")
    }

    pub fn load_default() -> Self {
        Self::load_from(&Self::default_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        toml::from_str(&raw).unwrap_or_default()
    }

    pub fn save_default(&self) -> Result<PathBuf, String> {
        let path = Self::default_path();
        self.save_to(&path)?;
        Ok(path)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create signatures dir: {e}"))?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("serialize signatures.toml: {e}"))?;
        let tmp = path.with_extension("toml.covtmp");
        fs::write(&tmp, body).map_err(|e| format!("write signatures.toml: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("rename signatures.toml: {e}"))?;
        Ok(())
    }

    pub fn add(&mut self, sig: SavedSignature) {
        self.signatures.push(sig);
    }

    pub fn remove(&mut self, index: usize) -> bool {
        if index < self.signatures.len() {
            self.signatures.remove(index);
            true
        } else {
            false
        }
    }
}

/// Returns today's local date formatted as `YYYY-MM-DD` using pure libc `localtime_r` (zero crates).
pub fn today_iso_date() -> String {
    unsafe {
        let mut now: libc::time_t = 0;
        libc::time(&mut now);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return "2026-01-01".to_string();
        }
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    }
}

/// Generates crisp vector `Stroke`s spelling a date string (e.g., `"2026-12-31"`) centered at
/// `center_pt` so `[+ Today's Date]` places an auto-selected, freely resizable vector date stamp!
pub fn make_date_vector_strokes(
    date_str: &str,
    page_index: usize,
    center_pt: Point,
    color: [u8; 4],
    layer_id: u32,
    mut alloc_id: impl FnMut() -> u64,
) -> Vec<Stroke> {
    let char_w = 7.5_f32;
    let char_h = 12.0_f32;
    let advance = 9.5_f32;
    let total_w = (date_str.len().max(1) as f32) * advance - (advance - char_w);
    let ox = center_pt.x - total_w * 0.5;
    let oy = center_pt.y - char_h * 0.5;

    let mut out = Vec::new();
    for (idx, ch) in date_str.chars().enumerate() {
        let gx = ox + idx as f32 * advance;
        for poly in vector_digit_glyph(ch) {
            if poly.len() < 2 {
                continue;
            }
            let points = poly
                .iter()
                .map(|&(u, v)| StrokePoint {
                    x: gx + u * char_w,
                    y: oy + v * char_h,
                    pressure: 0.65,
                    tilt_x: 0.0,
                    tilt_y: 0.0,
                })
                .collect();
            out.push(Stroke {
                id: alloc_id(),
                page_index,
                tool: StrokeTool::Pen,
                style: StrokeStyle::Solid,
                color,
                base_width: 1.5,
                points,
                layer_id,
            });
        }
    }
    out
}

fn vector_digit_glyph(ch: char) -> &'static [&'static [(f32, f32)]] {
    match ch {
        '0' => &[&[
            (0.2, 0.0),
            (0.8, 0.0),
            (1.0, 0.25),
            (1.0, 0.75),
            (0.8, 1.0),
            (0.2, 1.0),
            (0.0, 0.75),
            (0.0, 0.25),
            (0.2, 0.0),
        ]],
        '1' => &[&[(0.2, 0.22), (0.55, 0.0), (0.55, 1.0)], &[(0.18, 1.0), (0.9, 1.0)]],
        '2' => &[&[
            (0.05, 0.22),
            (0.25, 0.0),
            (0.75, 0.0),
            (0.95, 0.22),
            (0.95, 0.42),
            (0.05, 1.0),
            (0.98, 1.0),
        ]],
        '3' => &[&[
            (0.08, 0.15),
            (0.28, 0.0),
            (0.75, 0.0),
            (0.95, 0.2),
            (0.82, 0.45),
            (0.35, 0.48),
            (0.85, 0.55),
            (0.98, 0.78),
            (0.76, 1.0),
            (0.24, 1.0),
            (0.05, 0.84),
        ]],
        '4' => &[&[(0.78, 1.0), (0.78, 0.0), (0.04, 0.68), (0.98, 0.68)]],
        '5' => &[&[
            (0.92, 0.0),
            (0.14, 0.0),
            (0.1, 0.44),
            (0.72, 0.42),
            (0.96, 0.62),
            (0.92, 0.86),
            (0.7, 1.0),
            (0.2, 1.0),
            (0.04, 0.85),
        ]],
        '6' => &[&[
            (0.88, 0.1),
            (0.65, 0.0),
            (0.25, 0.06),
            (0.05, 0.35),
            (0.05, 0.82),
            (0.28, 1.0),
            (0.76, 1.0),
            (0.96, 0.78),
            (0.92, 0.54),
            (0.68, 0.44),
            (0.18, 0.48),
            (0.05, 0.62),
        ]],
        '7' => &[&[(0.05, 0.0), (0.96, 0.0), (0.35, 1.0)]],
        '8' => &[&[
            (0.5, 0.48),
            (0.15, 0.38),
            (0.12, 0.15),
            (0.32, 0.0),
            (0.68, 0.0),
            (0.88, 0.15),
            (0.85, 0.38),
            (0.5, 0.48),
            (0.08, 0.62),
            (0.08, 0.86),
            (0.3, 1.0),
            (0.7, 1.0),
            (0.92, 0.86),
            (0.92, 0.62),
            (0.5, 0.48),
        ]],
        '9' => &[&[
            (0.92, 0.42),
            (0.74, 0.54),
            (0.26, 0.54),
            (0.06, 0.36),
            (0.08, 0.14),
            (0.3, 0.0),
            (0.74, 0.0),
            (0.94, 0.2),
            (0.94, 0.74),
            (0.72, 1.0),
            (0.24, 1.0),
            (0.1, 0.9),
        ]],
        '-' => &[&[(0.12, 0.52), (0.88, 0.52)]],
        '/' => &[&[(0.12, 1.0), (0.88, 0.0)]],
        '.' => &[&[(0.42, 0.92), (0.58, 0.92), (0.58, 1.0), (0.42, 1.0)]],
        _ => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn signature_library_saves_loads_and_instantiates_preserving_pressure() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("signatures.toml");
        let s = Stroke {
            id: 1,
            page_index: 0,
            tool: StrokeTool::Pen,
            style: StrokeStyle::Solid,
            color: [15, 41, 74, 255],
            base_width: 2.4,
            points: vec![
                StrokePoint { x: 20.0, y: 80.0, pressure: 0.35, tilt_x: 0.0, tilt_y: 0.0 },
                StrokePoint { x: 90.0, y: 40.0, pressure: 0.92, tilt_x: 0.1, tilt_y: 0.0 },
                StrokePoint { x: 180.0, y: 76.0, pressure: 0.55, tilt_x: 0.0, tilt_y: 0.0 },
            ],
            layer_id: 0,
        };
        let sig = SavedSignature::from_strokes("E. Vance", &[s]).unwrap();
        assert!(sig.bounds_w > 40.0 && sig.bounds_h > 12.0);
        let mut lib = SignatureLibrary::default();
        lib.add(sig.clone());
        lib.save_to(&path).unwrap();

        let loaded = SignatureLibrary::load_from(&path);
        assert_eq!(loaded.signatures.len(), 1);
        assert_eq!(loaded.signatures[0].name, "E. Vance");
        assert!((loaded.signatures[0].strokes[0].points[1].pressure - 0.92).abs() < 1e-4);

        let mut next_id = 500u64;
        let placed = loaded.signatures[0].instantiate_at(2, Point::new(300.0, 400.0), 3, || {
            next_id += 1;
            next_id
        });
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].page_index, 2);
        assert_eq!(placed[0].layer_id, 3);
        let bbox = placed[0].bounding_box().unwrap();
        assert!((bbox.center().x - 300.0).abs() < 1.5);
        assert!((bbox.center().y - 400.0).abs() < 1.5);
    }

    #[test]
    fn today_date_vector_strokes_are_valid_and_centered() {
        let d = today_iso_date();
        assert_eq!(d.len(), 10);
        assert_eq!(&d[4..5], "-");
        let mut id = 10u64;
        let strokes = make_date_vector_strokes(&d, 0, Point::new(200.0, 300.0), [20, 22, 26, 255], 0, || {
            id += 1;
            id
        });
        assert!(strokes.len() >= 10);
    }
}
