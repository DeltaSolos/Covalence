//! Recent documents store, pure-Rust fuzzy matcher, and cross-document folder search (#15).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::engine::pdf::{PdfEngine, PdfiumEngine};
use crate::model::{PageKind, Rect};
use crate::storage::{load_sidecar, DocumentPaths};

const MAX_RECENT_ENTRIES: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentDocEntry {
    pub path: PathBuf,
    pub title: String,
    pub last_opened_unix: u64,
    #[serde(default)]
    pub page_count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentFilesStore {
    #[serde(default)]
    pub entries: Vec<RecentDocEntry>,
}

impl RecentFilesStore {
    pub fn default_path() -> PathBuf {
        dirs::state_dir()
            .or_else(dirs::config_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("covalence")
            .join("recent.toml")
    }

    pub fn load_default() -> Self {
        Self::load_from(&Self::default_path())
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut store: Self = toml::from_str(&raw).unwrap_or_default();
        store.entries.retain(|e| e.path.is_file());
        store
            .entries
            .sort_by(|a, b| b.last_opened_unix.cmp(&a.last_opened_unix));
        store.entries.truncate(MAX_RECENT_ENTRIES);
        store
    }

    pub fn save_default(&self) -> Result<(), String> {
        self.save_to(&Self::default_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create recent dir: {e}"))?;
        }
        let body =
            toml::to_string_pretty(self).map_err(|e| format!("serialize recent.toml: {e}"))?;
        let tmp = path.with_extension("toml.covtmp");
        fs::write(&tmp, body).map_err(|e| format!("write recent.toml: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("rename recent.toml: {e}"))?;
        Ok(())
    }

    /// Records a document open/create, deduplicating by canonical path and capping at 50 entries.
    pub fn record_open(&mut self, pdf_path: &Path, title: Option<&str>, page_count: usize) {
        if pdf_path.as_os_str().is_empty() {
            return;
        }
        let canon = fs::canonicalize(pdf_path).unwrap_or_else(|_| pdf_path.to_path_buf());
        let display_title = title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                canon
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Document")
                    .to_string()
            });
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.entries.retain(|e| {
            let ec = fs::canonicalize(&e.path).unwrap_or_else(|_| e.path.clone());
            ec != canon
        });
        self.entries.insert(
            0,
            RecentDocEntry {
                path: canon,
                title: display_title,
                last_opened_unix: now,
                page_count,
            },
        );
        self.entries.truncate(MAX_RECENT_ENTRIES);
    }
}

/// Pure-Rust case-insensitive fuzzy subsequence matcher (fzf/Sublime-style scoring).
/// Returns `Some(score)` if every non-space character in `query` appears in order in `candidate`,
/// favoring prefix matches, word-boundary starts (`/`, `_`, `-`, ` `, `.`), and consecutive runs.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q = query.trim();
    if q.is_empty() {
        return Some(0);
    }
    let q_chars: Vec<char> = q
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if q_chars.is_empty() {
        return Some(0);
    }
    let c_chars: Vec<char> = candidate.chars().collect();
    let c_lower: Vec<char> = c_chars.iter().map(|c| c.to_ascii_lowercase()).collect();

    // Greedy forward pass + boundary preference
    let mut score = 0i32;
    let mut qi = 0usize;
    let mut prev_match: Option<usize> = None;
    let mut consecutive_run = 0i32;
    let last_slash = c_chars.iter().rposition(|&c| c == '/' || c == '\\');
    let q_str: String = q_chars.iter().collect();
    let c_low_str: String = c_lower.iter().collect();
    if c_low_str.contains(&q_str) {
        score += 36;
    }

    for (ci, &ch) in c_lower.iter().enumerate() {
        if qi < q_chars.len() && ch == q_chars[qi] {
            score += 10;
            if let Some(pm) = prev_match {
                if ci == pm + 1 {
                    consecutive_run += 1;
                    score += 24 + (consecutive_run * 4).min(24);
                } else {
                    consecutive_run = 0;
                    score -= ((ci - pm - 1).min(12) as i32) * 3;
                }
            }
            if ci == 0 {
                score += 20;
            } else {
                let prev = c_chars[ci - 1];
                if matches!(prev, '/' | '\\' | '_' | '-' | ' ' | '.') {
                    score += 14;
                } else if c_chars[ci].is_ascii_uppercase() && prev.is_ascii_lowercase() {
                    score += 12; // camelCase boundary
                }
            }
            if last_slash.is_some_and(|s| ci > s) {
                score += 8; // filename match bonus over parent path
            }
            prev_match = Some(ci);
            qi += 1;
        }
    }

    if qi == q_chars.len() {
        // Mildly prefer shorter filenames on ties
        score -= (c_chars.len().min(120) as i32) / 6;
        Some(score)
    } else {
        None
    }
}

/// One candidate document entry displayed in the Quick Switcher (`Ctrl+P` / `:recent`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickSwitcherFileItem {
    pub path: PathBuf,
    pub file_name: String,
    pub parent_hint: String,
    pub page_count: usize,
    pub is_open_tab: bool,
    pub is_recent: bool,
}

/// One search match returned by Cross-Document Folder Search (`Ctrl+Shift+F` / `:grep`).
#[derive(Debug, Clone, PartialEq)]
pub struct FolderSearchHit {
    pub path: PathBuf,
    pub file_name: String,
    pub page_index: usize,
    pub snippet: String,
    pub rect: Option<Rect>,
}

/// Collects deduplicated candidate PDFs from recent documents + current directory siblings.
pub fn build_quick_switcher_files(
    recent: &RecentFilesStore,
    current_dir: Option<&Path>,
    open_paths: &[PathBuf],
) -> Vec<QuickSwitcherFileItem> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let open_canon: HashSet<PathBuf> = open_paths
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let mut out = Vec::new();

    for e in &recent.entries {
        if !e.path.is_file() {
            continue;
        }
        let canon = fs::canonicalize(&e.path).unwrap_or_else(|_| e.path.clone());
        if !seen.insert(canon.clone()) {
            continue;
        }
        let file_name = canon
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&e.title)
            .to_string();
        let parent_hint = canon
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        out.push(QuickSwitcherFileItem {
            is_open_tab: open_canon.contains(&canon),
            path: canon,
            file_name,
            parent_hint,
            page_count: e.page_count,
            is_recent: true,
        });
    }

    if let Some(dir) = current_dir.filter(|d| d.is_dir()) {
        if let Ok(rd) = fs::read_dir(dir) {
            let mut siblings: Vec<PathBuf> = rd
                .flatten()
                .map(|ent| ent.path())
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                })
                .collect();
            siblings.sort();
            for p in siblings {
                let canon = fs::canonicalize(&p).unwrap_or(p);
                if !seen.insert(canon.clone()) {
                    continue;
                }
                let file_name = canon
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Document.pdf")
                    .to_string();
                let parent_hint = canon
                    .parent()
                    .and_then(|d| d.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                out.push(QuickSwitcherFileItem {
                    is_open_tab: open_canon.contains(&canon),
                    path: canon,
                    file_name,
                    parent_hint,
                    page_count: 0,
                    is_recent: false,
                });
            }
        }
    }

    out
}

/// Filters and ranks `QuickSwitcherFileItem`s by `fuzzy_score` (preserving recent/open order on empty query).
pub fn filter_quick_switcher_files(
    items: &[QuickSwitcherFileItem],
    query: &str,
) -> Vec<QuickSwitcherFileItem> {
    if query.trim().is_empty() {
        return items.to_vec();
    }
    let mut scored: Vec<(i32, usize, &QuickSwitcherFileItem)> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let cand = if item.parent_hint.is_empty() {
                item.file_name.clone()
            } else {
                format!("{}/{}", item.parent_hint, item.file_name)
            };
            let mut s = fuzzy_score(query, &cand)?;
            if item.is_open_tab {
                s += 12;
            }
            if item.is_recent {
                s += 6;
            }
            Some((s, idx, item))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, it)| it.clone()).collect()
}

/// Searches PDFs in `root_dir` and 1-level subdirectories (reading `.covalence/*.covalence` sidecars
/// for OCR words + manual fields + dynamic notes, with fast PDFium digital text fallback for unscanned PDFs).
pub fn search_folder_documents(
    root_dir: &Path,
    query: &str,
    max_files: usize,
    max_hits: usize,
) -> Vec<FolderSearchHit> {
    let q_trim = query.trim();
    if q_trim.is_empty() || !root_dir.is_dir() {
        return Vec::new();
    }
    let q_lower = q_trim.to_ascii_lowercase();
    let pdfs = collect_folder_pdfs(root_dir, max_files.clamp(1, 300));
    let mut hits = Vec::new();

    for pdf_path in pdfs {
        if hits.len() >= max_hits {
            break;
        }
        let file_name = pdf_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Document.pdf")
            .to_string();

        let mut scanned_pages: HashSet<usize> = HashSet::new();
        let mut orig_map: Vec<(usize, usize)> = Vec::new(); // (doc_page_idx, orig_page_idx)
        let mut sidecar_loaded = false;

        if let Ok(paths) = DocumentPaths::for_pdf(&pdf_path) {
            if paths.sidecar.is_file() {
                if let Ok(sc) = load_sidecar(&paths.sidecar) {
                    sidecar_loaded = true;
                    for (pidx, pg) in sc.pages.iter().enumerate() {
                        if hits.len() >= max_hits {
                            break;
                        }
                        if pg.scanned || !pg.ocr_words.is_empty() {
                            scanned_pages.insert(pidx);
                        }
                        if let PageKind::Original { orig_page_index } = pg.kind {
                            orig_map.push((pidx, orig_page_index));
                        }
                        // 1. Search manual / filled fields & dynamic Markdown notes
                        for f in &pg.fields {
                            if f.deleted || hits.len() >= max_hits {
                                continue;
                            }
                            if let Some(snip) = find_snippet_ci(&f.value, &q_lower) {
                                hits.push(FolderSearchHit {
                                    path: pdf_path.clone(),
                                    file_name: file_name.clone(),
                                    page_index: pidx,
                                    snippet: snip,
                                    rect: Some(f.rect),
                                });
                            }
                        }
                        // 2. Search OCR words grouped into reading-order text
                        if !pg.ocr_words.is_empty() && hits.len() < max_hits {
                            search_ocr_words_in_page(
                                &pdf_path,
                                &file_name,
                                pidx,
                                &pg.ocr_words,
                                &q_lower,
                                max_hits,
                                &mut hits,
                            );
                        }
                    }
                }
            }
        }

        if hits.len() >= max_hits {
            break;
        }

        // Fast PDFium digital text fallback for PDFs without a sidecar or with unscanned original pages
        let need_pdfium = !sidecar_loaded
            || orig_map
                .iter()
                .any(|(pidx, _)| !scanned_pages.contains(pidx));
        if need_pdfium {
            if let Ok(engine) = PdfiumEngine::open(&pdf_path) {
                let page_pairs: Vec<(usize, usize)> = if sidecar_loaded {
                    orig_map
                        .into_iter()
                        .filter(|(pidx, _)| !scanned_pages.contains(pidx))
                        .collect()
                } else {
                    (0..engine.page_count().min(80)).map(|i| (i, i)).collect()
                };
                for (doc_pidx, orig_pidx) in page_pairs {
                    if hits.len() >= max_hits {
                        break;
                    }
                    if let Ok(digital) = engine.extract_digital(orig_pidx) {
                        if digital.chars.is_empty() {
                            continue;
                        }
                        let mut text = String::with_capacity(digital.chars.len() + 64);
                        let mut char_rects: Vec<Rect> = Vec::with_capacity(digital.chars.len());
                        let mut prev_right: Option<f32> = None;
                        let mut prev_y: Option<f32> = None;
                        for ch in &digital.chars {
                            if let (Some(pr), Some(py)) = (prev_right, prev_y) {
                                if (ch.rect.y - py).abs() > ch.font_size.max(8.0) * 0.6 {
                                    text.push('\n');
                                    char_rects.push(ch.rect);
                                } else if ch.rect.x - pr > ch.font_size.max(6.0) * 0.22 {
                                    text.push(' ');
                                    char_rects.push(ch.rect);
                                }
                            }
                            text.push(ch.ch);
                            char_rects.push(ch.rect);
                            prev_right = Some(ch.rect.right());
                            prev_y = Some(ch.rect.y);
                        }
                        let lower = text.to_ascii_lowercase();
                        let mut offset = 0usize;
                        let mut page_hits = 0usize;
                        while page_hits < 3 && hits.len() < max_hits {
                            let Some(rel) = lower[offset..].find(&q_lower) else {
                                break;
                            };
                            let byte_pos = offset + rel;
                            let char_idx = text[..byte_pos].chars().count();
                            let q_chars = q_lower.chars().count();
                            let mut hit_rect: Option<Rect> = None;
                            for r in char_rects
                                .iter()
                                .skip(char_idx)
                                .take(q_chars.max(1))
                            {
                                hit_rect = Some(match hit_rect {
                                    Some(acc) => acc.union(r),
                                    None => *r,
                                });
                            }
                            let snip = extract_snippet_around(&text, byte_pos, q_lower.len());
                            hits.push(FolderSearchHit {
                                path: pdf_path.clone(),
                                file_name: file_name.clone(),
                                page_index: doc_pidx,
                                snippet: snip,
                                rect: hit_rect,
                            });
                            page_hits += 1;
                            offset = byte_pos + q_lower.len().max(1);
                        }
                    }
                }
            }
        }
    }

    hits
}

fn collect_folder_pdfs(root_dir: &Path, max_files: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut subdirs = Vec::new();
    if let Ok(rd) = fs::read_dir(root_dir) {
        for ent in rd.flatten() {
            let p = ent.path();
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name.starts_with('.') {
                continue;
            }
            if p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            {
                out.push(p);
            } else if p.is_dir() {
                subdirs.push(p);
            }
        }
    }
    subdirs.sort();
    for sd in subdirs {
        if out.len() >= max_files {
            break;
        }
        if let Ok(rd) = fs::read_dir(sd) {
            for ent in rd.flatten() {
                if out.len() >= max_files {
                    break;
                }
                let p = ent.path();
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if name.starts_with('.') {
                    continue;
                }
                if p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
                {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out.truncate(max_files);
    out
}

fn search_ocr_words_in_page(
    pdf_path: &Path,
    file_name: &str,
    page_index: usize,
    words: &[crate::model::OcrWord],
    q_lower: &str,
    max_hits: usize,
    out: &mut Vec<FolderSearchHit>,
) {
    // Build space-joined page text tracking each word's byte span
    let mut joined = String::with_capacity(words.len() * 7);
    let mut spans: Vec<(usize, usize, Rect)> = Vec::with_capacity(words.len());
    for w in words {
        if !joined.is_empty() {
            joined.push(' ');
        }
        let start = joined.len();
        joined.push_str(&w.text);
        let end = joined.len();
        spans.push((start, end, w.rect));
    }
    let lower = joined.to_ascii_lowercase();
    let mut offset = 0usize;
    let mut page_hits = 0usize;
    while page_hits < 3 && out.len() < max_hits {
        let Some(rel) = lower[offset..].find(q_lower) else {
            break;
        };
        let pos = offset + rel;
        let end_pos = pos + q_lower.len();
        let mut rect: Option<Rect> = None;
        for &(s, e, r) in &spans {
            if e > pos && s < end_pos {
                rect = Some(match rect {
                    Some(acc) => acc.union(&r),
                    None => r,
                });
            }
        }
        out.push(FolderSearchHit {
            path: pdf_path.to_path_buf(),
            file_name: file_name.to_string(),
            page_index,
            snippet: extract_snippet_around(&joined, pos, q_lower.len()),
            rect,
        });
        page_hits += 1;
        offset = end_pos.max(pos + 1);
    }
}

fn find_snippet_ci(text: &str, q_lower: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let pos = lower.find(q_lower)?;
    Some(extract_snippet_around(text, pos, q_lower.len()))
}

fn extract_snippet_around(text: &str, byte_pos: usize, match_len: usize) -> String {
    let mut start = byte_pos.saturating_sub(28);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (byte_pos + match_len + 44).min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    let raw = text[start..end].replace(['\n', '\r'], " ");
    let trimmed = raw.trim();
    let prefix = if start > 0 { "..." } else { "" };
    let suffix = if end < text.len() { "..." } else { "" };
    format!("{prefix}{trimmed}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Document, FieldSource, FieldType, FillableField, OcrWord, PageGuide, PageState};
    use crate::storage::{create_blank_notebook_pdf, save_sidecar};
    use tempfile::TempDir;

    #[test]
    fn fuzzy_score_ranks_boundaries_and_consecutive_matches_higher() {
        let s_exact = fuzzy_score("thermo", "notes/thermodynamics_ch1.pdf").unwrap();
        let s_spread = fuzzy_score("thermo", "t_h_e_r_m_o_random.pdf").unwrap();
        assert!(s_exact > s_spread, "exact consecutive ({s_exact}) should beat scattered ({s_spread})");
        assert!(fuzzy_score("xyz", "notes/calculus.pdf").is_none());
        assert_eq!(fuzzy_score("", "anything.pdf"), Some(0));
    }

    #[test]
    fn recent_store_persists_deduplicates_and_caps_50() {
        let tmp = TempDir::new().unwrap();
        let store_path = tmp.path().join("recent.toml");
        let pdf_a = tmp.path().join("alpha.pdf");
        let pdf_b = tmp.path().join("beta.pdf");
        create_blank_notebook_pdf(&pdf_a, 595.0, 842.0, PageGuide::Blank).unwrap();
        create_blank_notebook_pdf(&pdf_b, 595.0, 842.0, PageGuide::Ruled).unwrap();

        let mut store = RecentFilesStore::default();
        store.record_open(&pdf_a, Some("Alpha Notes"), 3);
        store.record_open(&pdf_b, None, 5);
        store.record_open(&pdf_a, Some("Alpha Notes"), 4);
        assert_eq!(store.entries.len(), 2);
        assert_eq!(store.entries[0].title, "Alpha Notes");
        assert_eq!(store.entries[0].page_count, 4);

        store.save_to(&store_path).unwrap();
        let loaded = RecentFilesStore::load_from(&store_path);
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.entries[0].page_count, 4);
    }

    #[test]
    fn folder_search_finds_sidecar_ocr_and_manual_fields_across_subdirs() {
        let tmp = TempDir::new().unwrap();
        let sub = tmp.path().join("physics");
        fs::create_dir_all(&sub).unwrap();
        let pdf1 = tmp.path().join("lecture1.pdf");
        let pdf2 = sub.join("lab_notes.pdf");
        create_blank_notebook_pdf(&pdf1, 595.0, 842.0, PageGuide::Blank).unwrap();
        create_blank_notebook_pdf(&pdf2, 595.0, 842.0, PageGuide::Ruled).unwrap();

        // Populate sidecars with OCR words & manual fields
        let p1 = DocumentPaths::for_pdf(&pdf1).unwrap();
        let mut pg1 = PageState::new_original(0, 595.0, 842.0);
        pg1.scanned = true;
        pg1.ocr_words.push(OcrWord {
            text: "Schrodinger".into(),
            rect: Rect::new(40.0, 60.0, 80.0, 14.0),
            confidence: 95.0,
            font_size: Some(12.0),
            font_name: None,
        });
        pg1.ocr_words.push(OcrWord {
            text: "wavefunction".into(),
            rect: Rect::new(125.0, 60.0, 90.0, 14.0),
            confidence: 95.0,
            font_size: Some(12.0),
            font_name: None,
        });
        let doc1 = Document::new(pdf1.clone(), p1.orig_backup, p1.sidecar, vec![pg1], [1u8; 32]);
        save_sidecar(&doc1, true).unwrap();

        let p2 = DocumentPaths::for_pdf(&pdf2).unwrap();
        let mut pg2 = PageState::new_original(0, 595.0, 842.0);
        pg2.scanned = true;
        let mut fld = FillableField::new(
            0,
            Rect::new(50.0, 100.0, 220.0, 24.0),
            FieldType::MultiLineText,
            FieldSource::Manual,
        );
        fld.value = "Normalized wavefunction integral = 1".into();
        pg2.fields.push(fld);
        let doc2 = Document::new(pdf2.clone(), p2.orig_backup, p2.sidecar, vec![pg2], [2u8; 32]);
        save_sidecar(&doc2, true).unwrap();

        let hits = search_folder_documents(tmp.path(), "wavefunction", 50, 20);
        assert_eq!(hits.len(), 2, "expected 2 hits across root + subdir, got {hits:?}");
        assert!(hits.iter().any(|h| h.file_name == "lecture1.pdf"));
        assert!(hits.iter().any(|h| h.file_name == "lab_notes.pdf"));
    }
}
