use std::fs;
use std::path::{Path, PathBuf};

use crate::app::config::SessionState;
use crate::app::recent::RecentFilesStore;
use crate::model::PageGuide;
use crate::storage::{create_blank_notebook_pdf, default_notebook_path, NotebookPageSize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherView {
    Home,
    OpenPdf,
    CreateNote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LauncherEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

/// Pure-Rust native Wayland empty-launch Welcome Launcher state ("Open PDF" / "Create Note").
#[derive(Debug, Clone)]
pub struct LauncherState {
    pub view: LauncherView,
    pub current_dir: PathBuf,
    pub entries: Vec<LauncherEntry>,
    pub search_query: String,
    pub scroll: usize,
    pub selected: usize,
    pub recent_pdfs: Vec<PathBuf>,
    pub note_guide: PageGuide,
    pub note_size: NotebookPageSize,
    pub note_name: String,
    pub note_dir: PathBuf,
    pub status_error: Option<String>,
}

impl LauncherState {
    pub fn new() -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let docs_dir = dirs::document_dir()
            .filter(|d| d.is_dir())
            .unwrap_or_else(|| cwd.clone());
        let mut recent_pdfs: Vec<PathBuf> = RecentFilesStore::load_default()
            .entries
            .into_iter()
            .map(|e| e.path)
            .filter(|p| p.is_file())
            .take(6)
            .collect();
        if recent_pdfs.is_empty() {
            recent_pdfs = SessionState::load_default()
                .map(|s| {
                    s.tabs
                        .into_iter()
                        .map(|t| t.pdf_path)
                        .filter(|p| p.is_file())
                        .take(6)
                        .collect()
                })
                .unwrap_or_default();
        }
        let mut st = Self {
            view: LauncherView::Home,
            current_dir: docs_dir.clone(),
            entries: Vec::new(),
            search_query: String::new(),
            scroll: 0,
            selected: 0,
            recent_pdfs,
            note_guide: PageGuide::Ruled,
            note_size: NotebookPageSize::A4,
            note_name: String::new(),
            note_dir: docs_dir,
            status_error: None,
        };
        st.refresh_dir();
        st
    }

    pub fn new_in_dir(dir: PathBuf) -> Self {
        let mut st = Self::new();
        st.current_dir = dir.clone();
        st.note_dir = dir;
        st.refresh_dir();
        st
    }

    pub fn open_pdf_browser(&mut self) {
        self.view = LauncherView::OpenPdf;
        self.status_error = None;
        self.search_query.clear();
        self.scroll = 0;
        self.selected = 0;
        self.refresh_dir();
    }

    pub fn open_create_note(&mut self) {
        self.view = LauncherView::CreateNote;
        self.status_error = None;
    }

    pub fn back_home(&mut self) {
        self.view = LauncherView::Home;
        self.status_error = None;
    }

    pub fn refresh_dir(&mut self) {
        self.entries.clear();
        let Ok(rd) = fs::read_dir(&self.current_dir) else {
            return;
        };
        let mut dirs_vec = Vec::new();
        let mut pdfs_vec = Vec::new();
        for ent in rd.flatten() {
            let path = ent.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                dirs_vec.push(LauncherEntry {
                    path,
                    name,
                    is_dir: true,
                });
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            {
                pdfs_vec.push(LauncherEntry {
                    path,
                    name,
                    is_dir: false,
                });
            }
        }
        dirs_vec.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
        pdfs_vec.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
        self.entries.extend(dirs_vec);
        self.entries.extend(pdfs_vec);
        self.scroll = 0;
        self.selected = 0;
    }

    pub fn navigate_dir(&mut self, dir: PathBuf) {
        if dir.is_dir() {
            self.current_dir = dir;
            self.search_query.clear();
            self.status_error = None;
            self.refresh_dir();
        }
    }

    pub fn navigate_up(&mut self) {
        if let Some(parent) = self.current_dir.parent().map(Path::to_path_buf) {
            self.navigate_dir(parent);
        }
    }

    pub fn filtered_entries(&self) -> Vec<&LauncherEntry> {
        let q = self.search_query.trim().to_ascii_lowercase();
        if q.is_empty() {
            self.entries.iter().collect()
        } else {
            self.entries
                .iter()
                .filter(|e| e.name.to_ascii_lowercase().contains(&q))
                .collect()
        }
    }

    /// Creates the configured standalone notebook PDF + sidecar and returns its path.
    pub fn create_notebook(&mut self) -> Result<PathBuf, String> {
        let (w, h) = self.note_size.dimensions_pt();
        let stem = self.note_name.trim();
        let path = default_notebook_path(
            &self.note_dir,
            if stem.is_empty() { None } else { Some(stem) },
        );
        match create_blank_notebook_pdf(&path, w, h, self.note_guide) {
            Ok(created) => {
                self.status_error = None;
                Ok(created)
            }
            Err(e) => {
                self.status_error = Some(e.clone());
                Err(e)
            }
        }
    }
}

impl Default for LauncherState {
    fn default() -> Self {
        Self::new()
    }
}
