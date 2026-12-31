use std::fmt::Write as FmtWrite;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use lopdf::{dictionary, Document as PdfDoc, Object, Stream};

use crate::model::{Document, PageGuide, PageState};
use crate::storage::exporter::write_page_guide;
use crate::storage::{ensure_original_backup, save_sidecar, sha256_file, DocumentPaths};

/// Standard page size presets for creating standalone Covalence notebooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotebookPageSize {
    A4,
    Letter,
    A5,
    LandscapeA4,
}

impl NotebookPageSize {
    pub const ALL: [Self; 4] = [Self::A4, Self::Letter, Self::A5, Self::LandscapeA4];

    /// Page dimensions `(width_pt, height_pt)` in standard 72 DPI PDF points.
    pub const fn dimensions_pt(self) -> (f32, f32) {
        match self {
            Self::A4 => (595.28, 841.89),
            Self::Letter => (612.0, 792.0),
            Self::A5 => (419.53, 595.28),
            Self::LandscapeA4 => (841.89, 595.28),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::A4 => "A4",
            Self::Letter => "Letter",
            Self::A5 => "A5",
            Self::LandscapeA4 => "Landscape A4",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "a4" => Some(Self::A4),
            "letter" | "us-letter" | "us_letter" => Some(Self::Letter),
            "a5" => Some(Self::A5),
            "landscape" | "landscape-a4" | "landscape_a4" | "a4-landscape" => {
                Some(Self::LandscapeA4)
            }
            _ => None,
        }
    }
}

/// Generates a non-colliding default notebook file path in `dir` (e.g. `Note-1735650000.pdf`).
pub fn default_notebook_path(dir: &Path, stem: Option<&str>) -> PathBuf {
    let base_stem = stem
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.strip_suffix(".pdf").unwrap_or(s))
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            format!("Note-{secs}")
        });
    let mut candidate = dir.join(format!("{base_stem}.pdf"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 2..=9999 {
        candidate = dir.join(format!("{base_stem}-{n}.pdf"));
        if !candidate.exists() {
            return candidate;
        }
    }
    candidate
}

/// Pure-Rust minimal valid PDF generator for standalone Covalence notebooks.
///
/// Produces a standard 1-page PDF at `path` with the requested page size and paper template
/// (`Blank`, `DotGrid`, `Ruled`, `Graph`, `Cornell`, `HexGrid`, `Isometric`, `Millimeter`),
/// plus initialized `.covalence/` original backup and Sidecar v5 so every Covalence feature
/// (ink, math, crop, layers, tabs, export) works 100% natively from the first frame!
pub fn create_blank_notebook_pdf(
    path: &Path,
    width_pt: f32,
    height_pt: f32,
    guide: PageGuide,
) -> Result<PathBuf, String> {
    let w = width_pt.clamp(144.0, 4000.0);
    let h = height_pt.clamp(144.0, 4000.0);

    let dest = if path.extension().is_none() {
        path.with_extension("pdf")
    } else {
        path.to_path_buf()
    };
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create notebook directory: {e}"))?;
        }
    }

    let mut pdf = PdfDoc::with_version("1.5");
    let pages_id = pdf.new_object_id();

    let mut content = String::with_capacity(4096);
    let _ = writeln!(content, "q 1 1 1 rg 0 0 {:.2} {:.2} re f Q", w, h);
    if guide != PageGuide::Blank {
        write_page_guide(&mut content, guide, w, h, 18.0, false, None);
    }
    let mut stream = Stream::new(dictionary! {}, content.into_bytes());
    if stream.content.len() > 64 {
        let _ = stream.compress();
    }
    let content_id = pdf.add_object(stream);

    let resources_id = pdf.add_object(dictionary! {});
    let box_arr = Object::Array(vec![
        Object::Real(0.0),
        Object::Real(0.0),
        Object::Real(w),
        Object::Real(h),
    ]);
    let page_id = pdf.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => Object::Reference(pages_id),
        "MediaBox" => box_arr.clone(),
        "CropBox" => box_arr,
        "Resources" => Object::Reference(resources_id),
        "Contents" => Object::Reference(content_id),
    });

    pdf.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![Object::Reference(page_id)],
            "Count" => 1_i64,
        }),
    );

    let catalog_id = pdf.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => Object::Reference(pages_id),
    });
    pdf.trailer.set("Root", Object::Reference(catalog_id));

    let tmp_path = dest.with_extension("pdf.covtmp");
    pdf.save(&tmp_path)
        .map_err(|e| format!("failed to save notebook PDF: {e}"))?;
    fs::rename(&tmp_path, &dest)
        .map_err(|e| format!("failed to move notebook PDF into place: {e}"))?;

    // Initialize `.covalence/` original backup + Sidecar v5 with matching margin_guide & scanned=true
    let paths = DocumentPaths::for_pdf(&dest)
        .map_err(|e| format!("failed to resolve notebook paths: {e}"))?;
    ensure_original_backup(&paths)
        .map_err(|e| format!("failed to initialize notebook backup: {e}"))?;
    let orig_sha =
        sha256_file(&paths.orig_backup).map_err(|e| format!("failed to hash notebook: {e}"))?;

    let mut page0 = PageState::new_original(0, w, h);
    page0.margin_guide = guide;
    page0.scanned = true;
    let mut doc = Document::new(
        dest.clone(),
        paths.orig_backup,
        paths.sidecar,
        vec![page0],
        orig_sha,
    );
    doc.export_guides = guide != PageGuide::Blank;
    save_sidecar(&doc, true).map_err(|e| format!("failed to initialize notebook sidecar: {e}"))?;

    Ok(dest)
}
