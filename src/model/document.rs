use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::model::field::{cmp_reading_order, FieldId};
use crate::model::geometry::{point_in_polygon, polygon_bbox, Point, Rect};
use crate::model::page::{PageGuide, PageState};
use crate::model::proposal::{ProposalKind, ProposalSummary, ProposedFill};
use crate::model::shape::Shape;
use crate::model::stroke::Stroke;
use crate::model::undo::{UndoAction, UndoStack};

/// Local-only MCP permission policy (Spec §9: default is `Never`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpPolicy {
    #[default]
    Never,
    ThisDocument,
    Always,
}

impl McpPolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "never" | "off" | "deny" => Some(Self::Never),
            "this_document" | "this-document" | "doc" | "current" => Some(Self::ThisDocument),
            "always" | "allow" | "on" => Some(Self::Always),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::ThisDocument => "this_document",
            Self::Always => "always",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideCanvasSide {
    Left,
    #[default]
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SideCanvasConfig {
    pub enabled: bool,
    pub side: SideCanvasSide,
    pub width_pt: f32,
}

impl Default for SideCanvasConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            side: SideCanvasSide::Right,
            width_pt: 280.0,
        }
    }
}

#[derive(Debug, Clone)]
struct EraseSession {
    page_index: usize,
    /// Every fragment generated during this session strictly has `id >= first_new_id`;
    /// every original stroke present at session start strictly has `id < first_new_id`.
    first_new_id: u64,
    /// Cached tight `[min_x, min_y, max_x, max_y]` per stroke for O(1) L1-cache culling.
    stroke_bboxes: Vec<[f32; 4]>,
    /// Cached `[min_x, min_y, max_x, max_y]` (inflated by half stroke width) per shape.
    shape_bboxes: Vec<[f32; 4]>,
    /// Original strokes lazily moved here on first modification (zero clone on pen-down).
    removed_orig_strokes: Vec<Stroke>,
    /// Original shapes lazily moved here when erased.
    removed_orig_shapes: Vec<Shape>,
    /// Reusable fragment buffer for `Stroke::erase_circle_into_unchecked`.
    scratch_fragments: Vec<Stroke>,
    modified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub page_index: usize,
    pub label: String,
}

/// Logical annotation layer controlling visibility, lock protection, and selective PDF export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationLayer {
    pub id: u32,
    pub name: String,
    pub visible: bool,
    pub locked: bool,
    pub export: bool,
}

impl AnnotationLayer {
    pub fn default_main() -> Self {
        Self {
            id: 0,
            name: "Main".to_string(),
            visible: true,
            locked: false,
            export: true,
        }
    }
}

#[derive(Debug)]
pub struct Document {
    pub pdf_path: PathBuf,
    pub orig_backup_path: PathBuf,
    pub sidecar_path: PathBuf,
    pub pages: Vec<PageState>,
    pub proposals: Vec<ProposedFill>,
    pub bookmarks: Vec<Bookmark>,
    pub layers: Vec<AnnotationLayer>,
    pub active_layer_id: u32,
    pub orig_sha256: [u8; 32],
    pub last_export_sha256: Option<[u8; 32]>,
    pub external_edit_warning: bool,
    pub dirty: bool,
    pub export_guides: bool,
    pub guide_spacing_pt: f32,
    pub auto_expand: bool,
    pub side_canvas: SideCanvasConfig,
    pub mcp_policy: McpPolicy,
    /// Optional per-document spell/grammar checker language (`en`, `de`, `it`, `fr`, `es`, `pt`, `nl`, `pl`, `off`).
    pub language: Option<String>,
    pub undo_stack: UndoStack,
    /// Monotonically incremented on any non-ink / full document scene mutation (fields, margins,
    /// pages, proposals, undo/redo) so the renderer's static page-scene cache invalidates in O(1).
    pub revision: u64,
    /// Monotonically incremented on every ink/shape mutation (and on full `bump_revision()`).
    pub ink_revision: u64,
    /// Bounded log of recent ink-only localized mutations `(ink_revision, page_index, dirty_page_rect)`
    /// enabling sub-millisecond localized eraser & stroke-commit repaints.
    ink_dirty_log: VecDeque<(u64, usize, Rect)>,
    erase_session: Option<EraseSession>,
    next_id_counter: u64,
}

impl Document {
    /// Creates an isolated snapshot suitable for non-blocking background PDF export & sidecar saving.
    pub fn snapshot_for_export(&self) -> Self {
        Self {
            pdf_path: self.pdf_path.clone(),
            orig_backup_path: self.orig_backup_path.clone(),
            sidecar_path: self.sidecar_path.clone(),
            pages: self.pages.clone(),
            proposals: self.proposals.clone(),
            bookmarks: self.bookmarks.clone(),
            layers: self.layers.clone(),
            active_layer_id: self.active_layer_id,
            orig_sha256: self.orig_sha256,
            last_export_sha256: self.last_export_sha256,
            external_edit_warning: self.external_edit_warning,
            dirty: self.dirty,
            export_guides: self.export_guides,
            guide_spacing_pt: self.guide_spacing_pt,
            auto_expand: self.auto_expand,
            side_canvas: self.side_canvas,
            mcp_policy: self.mcp_policy,
            language: self.language.clone(),
            undo_stack: UndoStack::new(1),
            revision: self.revision,
            ink_revision: self.ink_revision,
            ink_dirty_log: VecDeque::new(),
            erase_session: None,
            next_id_counter: self.next_id_counter,
        }
    }
    pub fn new(
        pdf_path: PathBuf,
        orig_backup_path: PathBuf,
        sidecar_path: PathBuf,
        pages: Vec<PageState>,
        orig_sha256: [u8; 32],
    ) -> Self {
        Self {
            pdf_path,
            orig_backup_path,
            sidecar_path,
            pages,
            proposals: Vec::new(),
            bookmarks: Vec::new(),
            layers: vec![AnnotationLayer::default_main()],
            active_layer_id: 0,
            orig_sha256,
            last_export_sha256: None,
            external_edit_warning: false,
            dirty: false,
            export_guides: false,
            guide_spacing_pt: 18.0,
            auto_expand: false,
            side_canvas: SideCanvasConfig::default(),
            mcp_policy: McpPolicy::Never,
            language: None,
            undo_stack: UndoStack::new(512),
            revision: 1,
            ink_revision: 1,
            ink_dirty_log: VecDeque::with_capacity(24),
            erase_session: None,
            next_id_counter: 1,
        }
    }

    #[inline]
    pub fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.ink_revision = self.ink_revision.wrapping_add(1);
        self.ink_dirty_log.clear();
    }

    /// Bumps ONLY `ink_revision` and records a tight dirty `Rect` in page coordinates so the
    /// renderer can repaint just the erased/drawn patch in < 0.5 ms without rebuilding the screen.
    #[inline]
    pub fn bump_ink_only(&mut self, page_index: usize, dirty_rect: Rect) {
        self.ink_revision = self.ink_revision.wrapping_add(1);
        if self.ink_dirty_log.len() >= 24 {
            self.ink_dirty_log.pop_front();
        }
        self.ink_dirty_log
            .push_back((self.ink_revision, page_index, dirty_rect));
    }

    /// If every ink mutation strictly after `since_ink_rev` up to `self.ink_revision` is present
    /// in `ink_dirty_log` on the same page, returns `Some((page_index, union_rect))` for localized
    /// repainting; otherwise returns `None` (caller falls back to full ink redraw).
    pub fn ink_dirty_since(&self, since_ink_rev: u64) -> Option<(usize, Rect)> {
        if self.ink_revision == since_ink_rev || self.ink_dirty_log.is_empty() {
            return None;
        }
        if self.ink_dirty_log.back()?.0 != self.ink_revision {
            return None;
        }
        let expected_first = since_ink_rev.wrapping_add(1);
        let first_idx = self
            .ink_dirty_log
            .iter()
            .position(|(rev, _, _)| *rev == expected_first)?;
        let mut iter = self.ink_dirty_log.iter().skip(first_idx);
        let &(_, target_page, mut union) = iter.next()?;
        let mut expect = expected_first.wrapping_add(1);
        for &(rev, pidx, r) in iter {
            if rev != expect || pidx != target_page {
                return None;
            }
            union = union.union(&r);
            expect = expect.wrapping_add(1);
        }
        Some((target_page, union))
    }

    pub fn alloc_id(&mut self) -> u64 {
        let id = self.next_id_counter;
        self.next_id_counter += 1;
        id
    }

    pub fn sync_id_counter(&mut self) {
        let mut max_id = 0_u64;
        for p in &self.pages {
            for s in &p.strokes {
                max_id = max_id.max(s.id);
            }
        }
        self.next_id_counter = max_id + 1;
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn ensure_default_layer(&mut self) {
        if self.layers.is_empty() {
            self.layers.push(AnnotationLayer::default_main());
        }
        if !self.layers.iter().any(|l| l.id == self.active_layer_id) {
            self.active_layer_id = self.layers[0].id;
        }
    }

    #[inline]
    pub fn layer_by_id(&self, id: u32) -> Option<&AnnotationLayer> {
        self.layers.iter().find(|l| l.id == id)
    }

    #[inline]
    pub fn active_layer(&self) -> &AnnotationLayer {
        self.layer_by_id(self.active_layer_id)
            .or_else(|| self.layers.first())
            .expect("document always has at least one layer")
    }

    #[inline]
    pub fn is_layer_visible(&self, id: u32) -> bool {
        self.layer_by_id(id).map_or(true, |l| l.visible)
    }

    #[inline]
    pub fn is_layer_locked(&self, id: u32) -> bool {
        self.layer_by_id(id).map_or(false, |l| l.locked)
    }

    #[inline]
    pub fn is_layer_editable(&self, id: u32) -> bool {
        self.layer_by_id(id)
            .map_or(true, |l| l.visible && !l.locked)
    }

    #[inline]
    pub fn is_layer_exported(&self, id: u32) -> bool {
        self.layer_by_id(id).map_or(true, |l| l.export)
    }

    /// Compact hash of all layer visibility flags for page-scene / tile cache invalidation.
    #[inline]
    pub fn layer_visibility_hash(&self) -> u64 {
        let mut h = 0x9e37_79b9_7f4a_7c15_u64 ^ (self.layers.len() as u64);
        for l in &self.layers {
            let bits = ((l.id as u64) << 3)
                | ((l.visible as u64) << 0)
                | ((l.locked as u64) << 1)
                | ((l.export as u64) << 2);
            h = h.rotate_left(7) ^ bits.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        }
        h
    }

    pub fn next_layer_id(&self) -> u32 {
        self.layers
            .iter()
            .map(|l| l.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }

    pub fn add_layer(&mut self, name: String) -> u32 {
        let id = self.next_layer_id();
        let clean = if name.trim().is_empty() {
            format!("Layer {}", self.layers.len() + 1)
        } else {
            name.trim().to_string()
        };
        let layer = AnnotationLayer {
            id,
            name: clean,
            visible: true,
            locked: false,
            export: true,
        };
        let prev_active_id = self.active_layer_id;
        self.execute(UndoAction::AddLayer {
            layer,
            prev_active_id,
        });
        id
    }

    pub fn set_active_layer(&mut self, id: u32) -> bool {
        if self.layers.iter().any(|l| l.id == id) {
            self.active_layer_id = id;
            true
        } else {
            false
        }
    }

    pub fn toggle_layer_visible(&mut self, id: u32) -> bool {
        let Some(old_layer) = self.layer_by_id(id).cloned() else {
            return false;
        };
        let mut new_layer = old_layer.clone();
        new_layer.visible = !new_layer.visible;
        self.execute(UndoAction::UpdateLayer {
            old_layer,
            new_layer,
        });
        true
    }

    pub fn toggle_layer_locked(&mut self, id: u32) -> bool {
        let Some(old_layer) = self.layer_by_id(id).cloned() else {
            return false;
        };
        let mut new_layer = old_layer.clone();
        new_layer.locked = !new_layer.locked;
        self.execute(UndoAction::UpdateLayer {
            old_layer,
            new_layer,
        });
        true
    }

    pub fn toggle_layer_export(&mut self, id: u32) -> bool {
        let Some(old_layer) = self.layer_by_id(id).cloned() else {
            return false;
        };
        let mut new_layer = old_layer.clone();
        new_layer.export = !new_layer.export;
        self.execute(UndoAction::UpdateLayer {
            old_layer,
            new_layer,
        });
        true
    }

    pub fn rename_layer(&mut self, id: u32, new_name: String) -> bool {
        let clean = new_name.trim();
        if clean.is_empty() {
            return false;
        }
        let Some(old_layer) = self.layer_by_id(id).cloned() else {
            return false;
        };
        if old_layer.name == clean {
            return false;
        }
        let mut new_layer = old_layer.clone();
        new_layer.name = clean.to_string();
        self.execute(UndoAction::UpdateLayer {
            old_layer,
            new_layer,
        });
        true
    }

    pub fn delete_layer(&mut self, id: u32) -> Result<(), String> {
        if id == 0 {
            return Err("cannot delete the default Main layer".to_string());
        }
        let Some(index) = self.layers.iter().position(|l| l.id == id) else {
            return Err("layer not found".to_string());
        };
        let layer = self.layers[index].clone();
        let prev_active_id = self.active_layer_id;
        let mut removed_strokes = Vec::new();
        let mut removed_shapes = Vec::new();
        let mut removed_fields = Vec::new();
        let mut removed_images = Vec::new();
        for (pidx, pg) in self.pages.iter().enumerate() {
            for s in &pg.strokes {
                if s.layer_id == id {
                    removed_strokes.push((pidx, s.clone()));
                }
            }
            for sh in &pg.shapes {
                if sh.layer_id == id {
                    removed_shapes.push((pidx, sh.clone()));
                }
            }
            for f in &pg.fields {
                if f.layer_id == id {
                    removed_fields.push((pidx, f.clone()));
                }
            }
            for im in &pg.placed_images {
                if im.layer_id == id {
                    removed_images.push((pidx, im.clone()));
                }
            }
        }
        self.execute(UndoAction::DeleteLayer {
            index,
            layer,
            prev_active_id,
            removed_strokes,
            removed_shapes,
            removed_fields,
            removed_images,
        });
        Ok(())
    }

    /// Adds a user bookmark (works without Vim mode) sorted by page index and marks doc dirty.
    pub fn add_bookmark(&mut self, page_index: usize, label: String) -> usize {
        let clamped = page_index.min(self.pages.len().saturating_sub(1));
        let clean = if label.trim().is_empty() {
            format!("Page {}", clamped + 1)
        } else {
            label.trim().to_string()
        };
        let bm = Bookmark {
            page_index: clamped,
            label: clean,
        };
        self.bookmarks.push(bm.clone());
        self.bookmarks.sort_by_key(|b| b.page_index);
        self.dirty = true;
        self.bump_revision();
        self.bookmarks
            .iter()
            .rposition(|b| b.page_index == bm.page_index && b.label == bm.label)
            .unwrap_or(0)
    }

    pub fn remove_bookmark(&mut self, index: usize) -> bool {
        if index < self.bookmarks.len() {
            self.bookmarks.remove(index);
            self.dirty = true;
            self.bump_revision();
            true
        } else {
            false
        }
    }

    pub fn rename_bookmark(&mut self, index: usize, new_label: String) -> bool {
        if let Some(bm) = self.bookmarks.get_mut(index) {
            let clean = new_label.trim();
            if !clean.is_empty() {
                bm.label = clean.to_string();
                self.dirty = true;
                self.bump_revision();
                return true;
            }
        }
        false
    }

    pub fn apply_side_canvas_defaults(&mut self) {
        if !self.side_canvas.enabled || self.side_canvas.width_pt <= 0.0 {
            return;
        }
        for page in &mut self.pages {
            match self.side_canvas.side {
                SideCanvasSide::Left => {
                    if page.margins.left < self.side_canvas.width_pt {
                        page.margins.left = self.side_canvas.width_pt;
                    }
                }
                SideCanvasSide::Right => {
                    if page.margins.right < self.side_canvas.width_pt {
                        page.margins.right = self.side_canvas.width_pt;
                    }
                }
            }
        }
    }

    /// Lists all pending AI proposals (both Proposed Fills and Proposed Shapes) in page order.
    pub fn all_proposals(&self) -> Vec<ProposalSummary> {
        let mut out = Vec::new();
        for p in &self.proposals {
            let label = self
                .pages
                .get(p.page_index)
                .and_then(|pg| pg.find_field(&p.field_id))
                .and_then(|f| f.label.clone())
                .unwrap_or_else(|| p.field_id.0.clone());
            let preview = if let Some(chk) = p.checked {
                if chk { "[x]".to_string() } else { "[ ]".to_string() }
            } else {
                p.value.clone()
            };
            out.push(ProposalSummary {
                page_index: p.page_index,
                kind: ProposalKind::Fill {
                    proposal_id: p.id.clone(),
                    field_id: p.field_id.clone(),
                },
                label,
                preview,
                rationale: p.rationale.clone(),
            });
        }
        for (page_index, pg) in self.pages.iter().enumerate() {
            for shape in &pg.shapes {
                if shape.proposed {
                    let preview = match &shape.kind {
                        crate::model::shape::ShapeKind::Rectangle { label, .. } => {
                            format!("Box {}", label.as_deref().unwrap_or(""))
                        }
                        crate::model::shape::ShapeKind::Ellipse { label, .. } => {
                            format!("Ellipse {}", label.as_deref().unwrap_or(""))
                        }
                        crate::model::shape::ShapeKind::Arrow { label, from_id, to_id, .. } => {
                            format!(
                                "Arrow {}->{} {}",
                                from_id.as_deref().unwrap_or("?"),
                                to_id.as_deref().unwrap_or("?"),
                                label.as_deref().unwrap_or("")
                            )
                        }
                        crate::model::shape::ShapeKind::Line { .. } => "Line".to_string(),
                        crate::model::shape::ShapeKind::CoordinateAxes { .. } => {
                            "Coordinate Axes".to_string()
                        }
                        crate::model::shape::ShapeKind::Highlight { .. } => "Highlight".to_string(),
                        crate::model::shape::ShapeKind::Polygon { points, .. } => {
                            if points.len() == 3 {
                                "Triangle".to_string()
                            } else {
                                format!("Polygon ({} pts)", points.len())
                            }
                        }
                    };
                    out.push(ProposalSummary {
                        page_index,
                        kind: ProposalKind::Shape {
                            shape_id: shape.id.clone(),
                        },
                        label: shape.id.clone(),
                        preview: preview.trim().to_string(),
                        rationale: shape.rationale.clone(),
                    });
                }
            }
        }
        out.sort_by_key(|item| item.page_index);
        out
    }

    pub fn pending_proposal_count(&self) -> usize {
        let shape_count: usize = self
            .pages
            .iter()
            .map(|p| p.shapes.iter().filter(|s| s.proposed).count())
            .sum();
        self.proposals.len() + shape_count
    }

    pub fn proposal_for_field(&self, field_id: &FieldId) -> Option<&ProposedFill> {
        self.proposals.iter().find(|p| &p.field_id == field_id)
    }

    /// Adds or replaces a ProposedFill for a field (called by MCP / `:ask`).
    pub fn upsert_proposed_fill(&mut self, proposal: ProposedFill) {
        self.proposals.retain(|p| p.field_id != proposal.field_id);
        self.proposals.push(proposal);
        self.dirty = true;
        self.bump_revision();
    }

    /// Adds an AI-proposed shape (marked `proposed = true`, never baked until accepted).
    pub fn add_proposed_shape(&mut self, mut shape: Shape) -> Result<(), String> {
        let page = self
            .pages
            .get_mut(shape.page_index)
            .ok_or_else(|| format!("invalid page_index {}", shape.page_index))?;
        shape.proposed = true;
        // Resolve connector endpoints if from_id/to_id refer to existing shapes on this page
        if let crate::model::shape::ShapeKind::Arrow {
            ref mut x1,
            ref mut y1,
            ref mut x2,
            ref mut y2,
            ref from_id,
            ref to_id,
            ..
        } = shape.kind
        {
            let from_shape = from_id
                .as_ref()
                .and_then(|id| page.shapes.iter().find(|s| &s.id == id))
                .cloned();
            let to_shape = to_id
                .as_ref()
                .and_then(|id| page.shapes.iter().find(|s| &s.id == id))
                .cloned();
            if let (Some(fs), Some(ts)) = (from_shape, to_shape) {
                let a = fs.anchor_toward(ts.bounding_box().center());
                let b = ts.anchor_toward(fs.bounding_box().center());
                *x1 = a.x;
                *y1 = a.y;
                *x2 = b.x;
                *y2 = b.y;
            }
        }
        page.shapes.retain(|s| s.id != shape.id);
        page.shapes.push(shape);
        self.dirty = true;
        self.bump_revision();
        Ok(())
    }

    /// Executes a command, records it on the unified undo stack, and marks the document dirty.
    pub fn execute(&mut self, action: UndoAction) {
        let ink_only_dirty = match &action {
            UndoAction::AddStroke { page_index, stroke } => stroke
                .bounding_box()
                .map(|r| (*page_index, r.inflate(stroke.base_width + 4.0))),
            UndoAction::AddShape { page_index, shape } => {
                Some((*page_index, shape.bounding_box().inflate(shape.stroke_width + 6.0)))
            }
            _ => None,
        };
        self.apply_forward(&action);
        self.undo_stack.push(action);
        self.dirty = true;
        if let Some((pidx, rect)) = ink_only_dirty {
            self.bump_ink_only(pidx, rect);
        } else {
            self.bump_revision();
        }
    }

    pub fn undo(&mut self) -> bool {
        if let Some(action) = self.undo_stack.pop_undo() {
            self.apply_inverse(&action);
            self.undo_stack.push_redo(action);
            self.dirty = true;
            self.bump_revision();
            true
        } else {
            false
        }
    }

    pub fn redo(&mut self) -> bool {
        if let Some(action) = self.undo_stack.pop_redo() {
            self.apply_forward(&action);
            self.undo_stack.push_undo_without_clearing_redo(action);
            self.dirty = true;
            self.bump_revision();
            true
        } else {
            false
        }
    }

    /// Starts a batched interactive eraser drag session on `page_index`.
    /// Precomputes compact L1-friendly bounding boxes without cloning any strokes or shapes,
    /// lazily snapshots only touched originals during 200 Hz drag motion, and commits ONE
    /// unified `UndoAction` on `commit_erase_session()`.
    pub fn begin_erase_session(&mut self, page_index: usize) {
        if self.erase_session.is_some() {
            self.commit_erase_session();
        }
        if let Some(page) = self.pages.get(page_index) {
            let mut max_id = 0_u64;
            let mut stroke_bboxes = Vec::with_capacity(page.strokes.len());
            for s in &page.strokes {
                max_id = max_id.max(s.id);
                stroke_bboxes.push(s.bounding_ltrb());
            }
            if self.next_id_counter <= max_id {
                self.next_id_counter = max_id.saturating_add(1);
            }
            let shape_bboxes = page.shapes.iter().map(Shape::eraser_cull_ltrb).collect();
            self.erase_session = Some(EraseSession {
                page_index,
                first_new_id: self.next_id_counter,
                stroke_bboxes,
                shape_bboxes,
                removed_orig_strokes: Vec::new(),
                removed_orig_shapes: Vec::new(),
                scratch_fragments: Vec::new(),
                modified: false,
            });
        }
    }

    /// Commits any in-progress eraser drag session as a single undoable step.
    pub fn commit_erase_session(&mut self) {
        let Some(sess) = self.erase_session.take() else {
            return;
        };
        if !sess.modified {
            return;
        }
        let Some(page) = self.pages.get(sess.page_index) else {
            return;
        };
        let mut actions = Vec::new();
        let removed_strokes = sess.removed_orig_strokes;
        let added_strokes: Vec<Stroke> = page
            .strokes
            .iter()
            .filter(|s| s.id >= sess.first_new_id)
            .cloned()
            .collect();
        if !removed_strokes.is_empty() || !added_strokes.is_empty() {
            actions.push(UndoAction::EraseStrokeSplit {
                page_index: sess.page_index,
                removed: removed_strokes,
                added: added_strokes,
            });
        }
        let removed_shapes = sess.removed_orig_shapes;
        if !removed_shapes.is_empty() {
            actions.push(UndoAction::RemoveShapes {
                page_index: sess.page_index,
                shapes: removed_shapes,
            });
        }
        if actions.len() == 1 {
            self.undo_stack.push(actions.pop().unwrap());
        } else if !actions.is_empty() {
            self.undo_stack.push(UndoAction::Batch(actions));
        }
    }

    /// Fast interactive eraser step: if an erase session is active on `page_index`, uses cached
    /// per-stroke/shape bboxes for O(1) culling, mutates strokes & shapes in-place with ZERO
    /// cloning of untouched objects, and emits a tight localized `bump_ink_only` dirty rect.
    pub fn erase_at_live(&mut self, page_index: usize, center: Point, radius: f32) -> bool {
        let has_matching_session = self
            .erase_session
            .as_ref()
            .is_some_and(|s| s.page_index == page_index);
        if !has_matching_session {
            return self.erase_at(page_index, center, radius);
        }

        let editable_layers: Vec<u32> = self
            .layers
            .iter()
            .filter(|l| l.visible && !l.locked)
            .map(|l| l.id)
            .collect();
        let is_editable = |lid: u32| -> bool { editable_layers.contains(&lid) };

        let Some(page) = self.pages.get_mut(page_index) else {
            return false;
        };
        let sess = self.erase_session.as_mut().unwrap();

        // Resync cached bboxes only if an external mutation changed lengths mid-session.
        if sess.stroke_bboxes.len() != page.strokes.len() {
            sess.stroke_bboxes.clear();
            sess.stroke_bboxes
                .extend(page.strokes.iter().map(Stroke::bounding_ltrb));
        }
        if sess.shape_bboxes.len() != page.shapes.len() {
            sess.shape_bboxes.clear();
            sess.shape_bboxes
                .extend(page.shapes.iter().map(Shape::eraser_cull_ltrb));
        }

        let mut next_counter = self.next_id_counter;
        let mut id_gen = || {
            let id = next_counter;
            next_counter += 1;
            id
        };

        let ex0 = center.x - radius;
        let ey0 = center.y - radius;
        let ex1 = center.x + radius;
        let ey1 = center.y + radius;

        let mut any_changed = false;
        let mut max_stroke_pad = 4.0_f32;
        let mut dirty_rect = Rect::new(
            center.x - radius - 4.0,
            center.y - radius - 4.0,
            (radius + 4.0) * 2.0,
            (radius + 4.0) * 2.0,
        );

        let first_new_id = sess.first_new_id;
        let mut i = 0usize;
        let mut structural_ops = 0usize;
        let mut need_linear_rebuild_from: Option<usize> = None;

        while i < page.strokes.len() {
            let b = sess.stroke_bboxes[i];
            if !is_editable(page.strokes[i].layer_id)
                || !(b[0] < ex1 && b[2] > ex0 && b[1] < ey1 && b[3] > ey0)
            {
                i += 1;
                continue;
            }
            sess.scratch_fragments.clear();
            if page.strokes[i].erase_circle_into_unchecked(
                center,
                radius,
                &mut id_gen,
                &mut sess.scratch_fragments,
            ) {
                any_changed = true;
                max_stroke_pad = max_stroke_pad.max(page.strokes[i].base_width * 1.5 + 4.0);
                match sess.scratch_fragments.len() {
                    0 => {
                        if structural_ops < 16 {
                            let old = page.strokes.remove(i);
                            sess.stroke_bboxes.remove(i);
                            if old.id < first_new_id {
                                sess.removed_orig_strokes.push(old);
                            }
                            structural_ops += 1;
                        } else {
                            need_linear_rebuild_from = Some(i);
                            break;
                        }
                    }
                    1 => {
                        let frag = sess.scratch_fragments.pop().unwrap();
                        let fb = frag.bounding_ltrb();
                        let old = std::mem::replace(&mut page.strokes[i], frag);
                        sess.stroke_bboxes[i] = fb;
                        if old.id < first_new_id {
                            sess.removed_orig_strokes.push(old);
                        }
                        i += 1;
                    }
                    _ => {
                        if structural_ops < 16 {
                            let mut iter = sess.scratch_fragments.drain(..);
                            let first = iter.next().unwrap();
                            let first_b = first.bounding_ltrb();
                            let old = std::mem::replace(&mut page.strokes[i], first);
                            sess.stroke_bboxes[i] = first_b;
                            if old.id < first_new_id {
                                sess.removed_orig_strokes.push(old);
                            }
                            let mut ins = i + 1;
                            for frag in iter {
                                let fb = frag.bounding_ltrb();
                                page.strokes.insert(ins, frag);
                                sess.stroke_bboxes.insert(ins, fb);
                                ins += 1;
                            }
                            i = ins;
                            structural_ops += 1;
                        } else {
                            need_linear_rebuild_from = Some(i);
                            break;
                        }
                    }
                }
            } else {
                i += 1;
            }
        }

        // O(N) zero-clone move fallback when a single tick structurally modifies >= 4 strokes.
        if let Some(split_idx) = need_linear_rebuild_from {
            let old_strokes = std::mem::take(&mut page.strokes);
            let old_bboxes = std::mem::take(&mut sess.stroke_bboxes);
            let mut new_strokes = Vec::with_capacity(old_strokes.len() + 8);
            let mut new_bboxes = Vec::with_capacity(old_bboxes.len() + 8);

            let mut s_iter = old_strokes.into_iter();
            let mut b_iter = old_bboxes.into_iter();
            for _ in 0..split_idx {
                new_strokes.push(s_iter.next().unwrap());
                new_bboxes.push(b_iter.next().unwrap());
            }

            // Apply already-computed fragments for `split_idx`.
            if let Some(old) = s_iter.next() {
                let _ = b_iter.next();
                if old.id < first_new_id {
                    sess.removed_orig_strokes.push(old);
                }
                for frag in sess.scratch_fragments.drain(..) {
                    new_bboxes.push(frag.bounding_ltrb());
                    new_strokes.push(frag);
                }
            }

            for (stroke, b) in s_iter.zip(b_iter) {
                if !is_editable(stroke.layer_id)
                    || !(b[0] < ex1 && b[2] > ex0 && b[1] < ey1 && b[3] > ey0)
                {
                    new_strokes.push(stroke);
                    new_bboxes.push(b);
                    continue;
                }
                sess.scratch_fragments.clear();
                if stroke.erase_circle_into_unchecked(
                    center,
                    radius,
                    &mut id_gen,
                    &mut sess.scratch_fragments,
                ) {
                    max_stroke_pad = max_stroke_pad.max(stroke.base_width * 1.5 + 4.0);
                    if stroke.id < first_new_id {
                        sess.removed_orig_strokes.push(stroke);
                    }
                    for frag in sess.scratch_fragments.drain(..) {
                        new_bboxes.push(frag.bounding_ltrb());
                        new_strokes.push(frag);
                    }
                } else {
                    new_strokes.push(stroke);
                    new_bboxes.push(b);
                }
            }

            page.strokes = new_strokes;
            sess.stroke_bboxes = new_bboxes;
        }

        if any_changed {
            let pad = radius + max_stroke_pad;
            dirty_rect = dirty_rect.union(&Rect::new(
                center.x - pad,
                center.y - pad,
                pad * 2.0,
                pad * 2.0,
            ));
        }

        let mut si = 0;
        while si < page.shapes.len() {
            let sb = sess.shape_bboxes[si];
            if !is_editable(page.shapes[si].layer_id)
                || !(sb[0] < ex1 && sb[2] > ex0 && sb[1] < ey1 && sb[3] > ey0)
            {
                si += 1;
                continue;
            }
            if page.shapes[si].intersects_circle(center, radius) {
                let removed = page.shapes.remove(si);
                sess.shape_bboxes.remove(si);
                dirty_rect = dirty_rect.union(
                    &removed
                        .bounding_box()
                        .inflate(removed.stroke_width + 8.0),
                );
                sess.removed_orig_shapes.push(removed);
                any_changed = true;
            } else {
                si += 1;
            }
        }

        if !any_changed {
            return false;
        }

        self.next_id_counter = next_counter;
        sess.modified = true;
        self.dirty = true;
        self.bump_ink_only(page_index, dirty_rect);
        true
    }

    /// Convenience: erase on `page_index` at `center` with `radius`.
    /// - Freehand `Stroke`s are **partially** erased (split cleanly around the eraser circle).
    /// - Geometric `Shape`s / figures intersected by the eraser are **fully** erased as whole figures!
    /// Returns true if any stroke or shape was modified/removed.
    pub fn erase_at(&mut self, page_index: usize, center: Point, radius: f32) -> bool {
        let Some(page) = self.pages.get(page_index) else {
            return false;
        };
        let mut removed_strokes = Vec::new();
        let mut added_strokes = Vec::new();
        let mut next_counter = self.next_id_counter;
        let mut id_gen = || {
            let id = next_counter;
            next_counter += 1;
            id
        };
        let mut max_stroke_pad = 4.0_f32;

        for stroke in &page.strokes {
            if !self.is_layer_editable(stroke.layer_id) {
                continue;
            }
            if let Some(fragments) = stroke.erase_circle(center, radius, &mut id_gen) {
                max_stroke_pad = max_stroke_pad.max(stroke.base_width * 1.5 + 4.0);
                removed_strokes.push(stroke.clone());
                added_strokes.extend(fragments);
            }
        }

        let removed_shapes: Vec<Shape> = page
            .shapes
            .iter()
            .filter(|sh| self.is_layer_editable(sh.layer_id) && sh.intersects_circle(center, radius))
            .cloned()
            .collect();

        if removed_strokes.is_empty() && removed_shapes.is_empty() {
            return false;
        }
        self.next_id_counter = next_counter;

        let pad = radius + max_stroke_pad;
        let mut dirty_rect = Rect::new(center.x - pad, center.y - pad, pad * 2.0, pad * 2.0);
        for sh in &removed_shapes {
            dirty_rect = dirty_rect.union(&sh.bounding_box().inflate(sh.stroke_width + 8.0));
        }

        let action = match (!removed_strokes.is_empty(), !removed_shapes.is_empty()) {
            (true, true) => UndoAction::Batch(vec![
                UndoAction::EraseStrokeSplit {
                    page_index,
                    removed: removed_strokes,
                    added: added_strokes,
                },
                UndoAction::RemoveShapes {
                    page_index,
                    shapes: removed_shapes,
                },
            ]),
            (true, false) => UndoAction::EraseStrokeSplit {
                page_index,
                removed: removed_strokes,
                added: added_strokes,
            },
            (false, true) => UndoAction::RemoveShapes {
                page_index,
                shapes: removed_shapes,
            },
            (false, false) => return false,
        };
        self.apply_forward(&action);
        self.undo_stack.push(action);
        self.dirty = true;
        self.bump_ink_only(page_index, dirty_rect);
        true
    }

    /// Convenience: insert a blank canvas page after `after_page` (or before if `before == true`),
    /// defaulting to adjacent page dimensions.
    pub fn insert_blank_page(
        &mut self,
        insert_at: usize,
        width: Option<f32>,
        height: Option<f32>,
        guide: PageGuide,
    ) -> usize {
        let clamped_idx = insert_at.min(self.pages.len());
        let ref_page = if clamped_idx > 0 {
            self.pages.get(clamped_idx - 1)
        } else {
            self.pages.first()
        };
        let w = width.unwrap_or_else(|| ref_page.map_or(595.0, |p| p.base_width));
        let h = height.unwrap_or_else(|| ref_page.map_or(842.0, |p| p.base_height));
        let mut page = PageState::new_blank(w, h, guide);
        if self.side_canvas.enabled && self.side_canvas.width_pt > 0.0 {
            match self.side_canvas.side {
                SideCanvasSide::Left => page.margins.left = self.side_canvas.width_pt,
                SideCanvasSide::Right => page.margins.right = self.side_canvas.width_pt,
            }
        }
        self.execute(UndoAction::InsertBlankPage {
            page_index: clamped_idx,
            page,
        });
        clamped_idx
    }

    /// Safely deletes an inserted blank page; refuses to delete protected original PDF pages (Spec §8).
    pub fn delete_blank_page(&mut self, page_index: usize) -> Result<(), String> {
        let page = self
            .pages
            .get(page_index)
            .ok_or_else(|| format!("page {} out of range", page_index + 1))?;
        if page.kind.is_original() {
            return Err("cannot delete an original PDF page (protected)".to_string());
        }
        let cloned = page.clone();
        self.execute(UndoAction::DeleteBlankPage {
            page_index,
            page: cloned,
        });
        Ok(())
    }

    /// Safely moves an inserted blank page; refuses to move protected original PDF pages.
    pub fn move_blank_page(&mut self, from_index: usize, to_index: usize) -> Result<(), String> {
        let page = self
            .pages
            .get(from_index)
            .ok_or_else(|| format!("page {} out of range", from_index + 1))?;
        if page.kind.is_original() {
            return Err("cannot reorder an original PDF page (protected)".to_string());
        }
        let clamped_to = to_index.min(self.pages.len().saturating_sub(1));
        if clamped_to == from_index {
            return Ok(());
        }
        self.execute(UndoAction::MoveBlankPage {
            from_index,
            to_index: clamped_to,
        });
        Ok(())
    }

    /// Accepts a fill proposal by `field_id`, copying its value/check into the field and recording undo.
    pub fn accept_fill_proposal(&mut self, field_id: &FieldId) -> Result<(), String> {
        let pos = self
            .proposals
            .iter()
            .position(|p| &p.field_id == field_id)
            .ok_or_else(|| format!("no pending proposal for field {}", field_id))?;
        let proposal = self.proposals[pos].clone();
        let page = self
            .pages
            .get(proposal.page_index)
            .ok_or_else(|| "proposal page out of range".to_string())?;
        let field = page
            .find_field(&proposal.field_id)
            .ok_or_else(|| "target field not found".to_string())?;
        let old_value = field.value.clone();
        let old_checked = field.checked;
        let old_user_modified = field.user_modified;
        self.execute(UndoAction::AcceptFillProposal {
            proposal,
            old_value,
            old_checked,
            old_user_modified,
        });
        Ok(())
    }

    pub fn reject_fill_proposal(&mut self, field_id: &FieldId) -> Result<(), String> {
        let pos = self
            .proposals
            .iter()
            .position(|p| &p.field_id == field_id)
            .ok_or_else(|| format!("no pending proposal for field {}", field_id))?;
        let proposal = self.proposals[pos].clone();
        self.execute(UndoAction::RejectFillProposal { proposal });
        Ok(())
    }

    pub fn accept_shape_proposal(&mut self, page_index: usize, shape_id: &str) -> Result<(), String> {
        let page = self
            .pages
            .get(page_index)
            .ok_or_else(|| "page out of range".to_string())?;
        let exists = page
            .shapes
            .iter()
            .any(|s| s.id == shape_id && s.proposed);
        if !exists {
            return Err(format!("proposed shape {} not found", shape_id));
        }
        self.execute(UndoAction::AcceptShapeProposal {
            page_index,
            shape_id: shape_id.to_string(),
        });
        Ok(())
    }

    pub fn reject_shape_proposal(&mut self, page_index: usize, shape_id: &str) -> Result<(), String> {
        let page = self
            .pages
            .get(page_index)
            .ok_or_else(|| "page out of range".to_string())?;
        let shape = page
            .shapes
            .iter()
            .find(|s| s.id == shape_id && s.proposed)
            .cloned()
            .ok_or_else(|| format!("proposed shape {} not found", shape_id))?;
        self.execute(UndoAction::RejectShapeProposal { page_index, shape });
        Ok(())
    }

    /// Selects strokes and shapes on `page_index` with >= 90% containment inside `sel` (Spec §7).
    pub fn select_objects_in_rect(&self, page_index: usize, sel: Rect) -> (Vec<u64>, Vec<String>) {
        const THRESHOLD: f32 = 0.90;
        let Some(page) = self.pages.get(page_index) else {
            return (Vec::new(), Vec::new());
        };
        let stroke_ids = page
            .strokes
            .iter()
            .filter(|s| self.is_layer_editable(s.layer_id) && s.containment_in(&sel) >= THRESHOLD)
            .map(|s| s.id)
            .collect();
        let shape_ids = page
            .shapes
            .iter()
            .filter(|s| self.is_layer_editable(s.layer_id) && s.containment_in(&sel) >= THRESHOLD)
            .map(|s| s.id.clone())
            .collect();
        (stroke_ids, shape_ids)
    }

    /// Freeform lasso selection on `page_index`:
    /// - strokes with >= 90% arc-length inside `poly`
    /// - shapes matching `poly` (center or >= 50% vertices/bbox inside)
    /// - active fields whose center lies inside `poly` (or bbox mostly inside)
    /// - placed snippet images whose center lies inside `poly`
    pub fn select_objects_in_lasso(
        &self,
        page_index: usize,
        poly: &[Point],
    ) -> (Vec<u64>, Vec<String>, Vec<FieldId>, Vec<String>) {
        const STROKE_THRESHOLD: f32 = 0.90;
        let Some(page) = self.pages.get(page_index) else {
            return (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        };
        let Some(poly_bb) = polygon_bbox(poly) else {
            return (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        };
        let stroke_ids = page
            .strokes
            .iter()
            .filter(|s| {
                self.is_layer_editable(s.layer_id)
                    && s.containment_in_polygon(poly) >= STROKE_THRESHOLD
            })
            .map(|s| s.id)
            .collect();
        let shape_ids = page
            .shapes
            .iter()
            .filter(|sh| self.is_layer_editable(sh.layer_id) && sh.matches_lasso(poly))
            .map(|sh| sh.id.clone())
            .collect();
        let field_ids = page
            .active_fields()
            .into_iter()
            .filter(|f| {
                self.is_layer_editable(f.layer_id)
                    && f.rect.intersects(&poly_bb)
                    && (point_in_polygon(f.rect.center(), poly)
                        || f.rect.containment_in(&poly_bb) >= 0.90)
            })
            .map(|f| f.id.clone())
            .collect();
        let image_ids = page
            .placed_images
            .iter()
            .filter(|im| {
                self.is_layer_editable(im.layer_id)
                    && im.rect.intersects(&poly_bb)
                    && point_in_polygon(im.rect.center(), poly)
            })
            .map(|im| im.id.clone())
            .collect();
        (stroke_ids, shape_ids, field_ids, image_ids)
    }

    /// Erases every existing stroke & shape on `page_index` overlapped by a scratch-out scribble
    /// stroke in a single undoable step. Returns `true` if at least one existing object was erased.
    pub fn erase_overlapping_scratch_out(&mut self, page_index: usize, scratch: &Stroke) -> bool {
        let Some(scratch_bb) = scratch.bounding_box() else {
            return false;
        };
        let pad_bb = scratch_bb.inflate(4.0);
        let Some(page) = self.pages.get(page_index) else {
            return false;
        };

        // Check actual proximity between scratch points and existing strokes/shapes
        let mut hit_strokes: Vec<Stroke> = Vec::new();
        for s in &page.strokes {
            if !self.is_layer_editable(s.layer_id) {
                continue;
            }
            if let Some(sb) = s.bounding_box() {
                if !sb.intersects(&pad_bb) {
                    continue;
                }
                let hit_r = (s.base_width + scratch.base_width + 6.0).max(8.0);
                let hit_r2 = hit_r * hit_r;
                let touches = scratch.points.iter().step_by(2).any(|sp| {
                    s.points.iter().any(|ep| {
                        let dx = sp.x - ep.x;
                        let dy = sp.y - ep.y;
                        dx * dx + dy * dy <= hit_r2
                    })
                });
                if touches {
                    hit_strokes.push(s.clone());
                }
            }
        }

        let mut hit_shapes: Vec<Shape> = Vec::new();
        for sh in &page.shapes {
            if !self.is_layer_editable(sh.layer_id) {
                continue;
            }
            if !sh.bounding_box().intersects(&pad_bb) {
                continue;
            }
            let hit_r = (scratch.base_width + 6.0).max(8.0);
            if scratch
                .points
                .iter()
                .step_by(2)
                .any(|sp| sh.intersects_circle(sp.pos(), hit_r))
            {
                hit_shapes.push(sh.clone());
            }
        }

        if hit_strokes.is_empty() && hit_shapes.is_empty() {
            return false;
        }

        let mut actions = Vec::new();
        if !hit_strokes.is_empty() {
            actions.push(UndoAction::RemoveStrokes {
                page_index,
                strokes: hit_strokes,
            });
        }
        if !hit_shapes.is_empty() {
            actions.push(UndoAction::RemoveShapes {
                page_index,
                shapes: hit_shapes,
            });
        }
        let action = if actions.len() == 1 {
            actions.pop().unwrap()
        } else {
            UndoAction::Batch(actions)
        };
        self.execute(action);
        true
    }

    fn reindex_page_refs(&mut self) {
        for (idx, pg) in self.pages.iter_mut().enumerate() {
            for f in &mut pg.fields {
                f.page_index = idx;
            }
            for s in &mut pg.strokes {
                s.page_index = idx;
            }
            for sh in &mut pg.shapes {
                sh.page_index = idx;
            }
        }
        // Keep proposal page_index synced to where their field lives
        for prop in &mut self.proposals {
            if let Some((idx, _)) = self
                .pages
                .iter()
                .enumerate()
                .find(|(_, pg)| pg.fields.iter().any(|f| f.id == prop.field_id))
            {
                prop.page_index = idx;
            }
        }
    }

    fn apply_forward(&mut self, action: &UndoAction) {
        match action {
            UndoAction::SetFieldValue {
                page_index,
                field_id,
                new_value,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if let Some(f) = p.find_field_mut(field_id) {
                        f.value = new_value.clone();
                        f.user_modified = true;
                    }
                    if p.is_dynamic_note {
                        p.sync_dynamic_note_layout();
                    }
                }
            }
            UndoAction::SetFieldChecked {
                page_index,
                field_id,
                new_checked,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.checked = *new_checked;
                    f.user_modified = true;
                }
            }
            UndoAction::AddField { page_index, field } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.fields.push(field.clone());
                    p.fields.sort_by(cmp_reading_order);
                }
            }
            UndoAction::DeleteField {
                page_index,
                field_id,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.fields.iter_mut().find(|f| &f.id == field_id))
                {
                    f.deleted = true;
                    f.user_modified = true;
                }
            }
            UndoAction::ModifyFieldGeometry {
                page_index,
                field_id,
                new_rect,
                new_type,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.rect = *new_rect;
                    f.field_type = *new_type;
                    f.user_modified = true;
                }
            }
            UndoAction::ModifyFieldStyle {
                page_index,
                field_id,
                new_font_hint,
                new_spans,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.font_hint = new_font_hint.clone();
                    f.style_spans = new_spans.clone();
                    f.user_modified = true;
                }
            }
            UndoAction::ReplaceFields {
                page_index,
                removed,
                added,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for rem in removed {
                        if let Some(f) = p.fields.iter_mut().find(|f| f.id == rem.id) {
                            f.deleted = true;
                            f.user_modified = true;
                        }
                    }
                    for add in added {
                        p.fields.push(add.clone());
                    }
                    p.fields.sort_by(cmp_reading_order);
                }
            }
            UndoAction::AddStroke { page_index, stroke } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.strokes.push(stroke.clone());
                }
            }
            UndoAction::RemoveStrokes {
                page_index,
                strokes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if strokes.len() > 8 {
                        let ids: HashSet<u64> = strokes.iter().map(|r| r.id).collect();
                        p.strokes.retain(|s| !ids.contains(&s.id));
                    } else {
                        p.strokes.retain(|s| !strokes.iter().any(|r| r.id == s.id));
                    }
                }
            }
            UndoAction::EraseStrokeSplit {
                page_index,
                removed,
                added,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if removed.len() > 8 {
                        let ids: HashSet<u64> = removed.iter().map(|r| r.id).collect();
                        p.strokes.retain(|s| !ids.contains(&s.id));
                    } else if !removed.is_empty() {
                        p.strokes.retain(|s| !removed.iter().any(|r| r.id == s.id));
                    }
                    p.strokes.extend(added.iter().cloned());
                }
            }
            UndoAction::MoveObjects {
                page_index,
                stroke_ids,
                shape_ids,
                field_ids,
                dx,
                dy,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if stroke_ids.len() > 8 {
                        let set: HashSet<u64> = stroke_ids.iter().copied().collect();
                        for s in &mut p.strokes {
                            if set.contains(&s.id) {
                                s.translate(*dx, *dy);
                            }
                        }
                    } else if !stroke_ids.is_empty() {
                        for s in &mut p.strokes {
                            if stroke_ids.contains(&s.id) {
                                s.translate(*dx, *dy);
                            }
                        }
                    }
                    if shape_ids.len() > 8 {
                        let set: HashSet<&str> = shape_ids.iter().map(String::as_str).collect();
                        for sh in &mut p.shapes {
                            if set.contains(sh.id.as_str()) {
                                sh.translate(*dx, *dy);
                            }
                        }
                    } else if !shape_ids.is_empty() {
                        for sh in &mut p.shapes {
                            if shape_ids.contains(&sh.id) {
                                sh.translate(*dx, *dy);
                            }
                        }
                    }
                    if field_ids.len() > 8 {
                        let set: HashSet<&FieldId> = field_ids.iter().collect();
                        for f in &mut p.fields {
                            if set.contains(&f.id) {
                                f.rect = f.rect.translate(*dx, *dy);
                                f.user_modified = true;
                            }
                        }
                    } else if !field_ids.is_empty() {
                        for f in &mut p.fields {
                            if field_ids.contains(&f.id) {
                                f.rect = f.rect.translate(*dx, *dy);
                                f.user_modified = true;
                            }
                        }
                    }
                }
            }
            UndoAction::AddShape { page_index, shape } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.shapes.push(shape.clone());
                }
            }
            UndoAction::RemoveShapes { page_index, shapes } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if shapes.len() > 8 {
                        let ids: HashSet<&str> = shapes.iter().map(|r| r.id.as_str()).collect();
                        p.shapes.retain(|s| !ids.contains(s.id.as_str()));
                    } else {
                        p.shapes.retain(|s| !shapes.iter().any(|r| r.id == s.id));
                    }
                }
            }
            UndoAction::ReplaceStrokes {
                page_index,
                old_strokes,
                new_strokes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for (old, new_s) in old_strokes.iter().zip(new_strokes.iter()) {
                        if let Some(slot) = p.strokes.iter_mut().find(|s| s.id == old.id) {
                            *slot = new_s.clone();
                        }
                    }
                }
            }
            UndoAction::ReplaceShapes {
                page_index,
                old_shapes,
                new_shapes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for (old, new_sh) in old_shapes.iter().zip(new_shapes.iter()) {
                        if let Some(slot) = p.shapes.iter_mut().find(|s| s.id == old.id) {
                            *slot = new_sh.clone();
                        }
                    }
                }
            }
            UndoAction::MovePlacedImages {
                page_index,
                image_ids,
                dx,
                dy,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for im in &mut p.placed_images {
                        if image_ids.contains(&im.id) {
                            im.rect = im.rect.translate(*dx, *dy);
                        }
                    }
                }
            }
            UndoAction::ReplacePlacedImages {
                page_index,
                new_images,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for new_im in new_images {
                        if let Some(slot) = p.placed_images.iter_mut().find(|im| im.id == new_im.id)
                        {
                            *slot = new_im.clone();
                        }
                    }
                }
            }
            UndoAction::SetMargins { changes } => {
                for (idx, _old, new_m) in changes {
                    if let Some(p) = self.pages.get_mut(*idx) {
                        p.margins = *new_m;
                        if p.is_dynamic_note {
                            p.sync_dynamic_note_layout();
                        }
                    }
                }
            }
            UndoAction::SetPageMarginsAndCrop {
                page_index,
                new_margins,
                new_crop,
                new_guide,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.margins = *new_margins;
                    p.crop = *new_crop;
                    p.margin_guide = *new_guide;
                    if p.is_dynamic_note {
                        p.sync_dynamic_note_layout();
                    }
                }
            }
            UndoAction::AddLayer { layer, .. } => {
                if !self.layers.iter().any(|l| l.id == layer.id) {
                    self.layers.push(layer.clone());
                }
                self.active_layer_id = layer.id;
            }
            UndoAction::DeleteLayer { layer, .. } => {
                let lid = layer.id;
                self.layers.retain(|l| l.id != lid);
                for p in &mut self.pages {
                    p.strokes.retain(|s| s.layer_id != lid);
                    p.shapes.retain(|sh| sh.layer_id != lid);
                    p.fields.retain(|f| f.layer_id != lid);
                    p.placed_images.retain(|im| im.layer_id != lid);
                }
                self.ensure_default_layer();
            }
            UndoAction::UpdateLayer { new_layer, .. } => {
                if let Some(slot) = self.layers.iter_mut().find(|l| l.id == new_layer.id) {
                    *slot = new_layer.clone();
                }
            }
            UndoAction::InsertBlankPage { page_index, page } => {
                let idx = (*page_index).min(self.pages.len());
                self.pages.insert(idx, page.clone());
                self.reindex_page_refs();
            }
            UndoAction::DeleteBlankPage { page_index, .. } => {
                if *page_index < self.pages.len() {
                    self.pages.remove(*page_index);
                    self.reindex_page_refs();
                }
            }
            UndoAction::MoveBlankPage {
                from_index,
                to_index,
            } => {
                if *from_index < self.pages.len() && *to_index < self.pages.len() {
                    let pg = self.pages.remove(*from_index);
                    self.pages.insert(*to_index, pg);
                    self.reindex_page_refs();
                }
            }
            UndoAction::AcceptFillProposal { proposal, .. } => {
                self.proposals.retain(|p| p.id != proposal.id);
                if let Some(f) = self
                    .pages
                    .get_mut(proposal.page_index)
                    .and_then(|p| p.find_field_mut(&proposal.field_id))
                {
                    if let Some(chk) = proposal.checked {
                        f.checked = chk;
                    } else {
                        f.value = proposal.value.clone();
                    }
                    f.user_modified = true;
                }
            }
            UndoAction::RejectFillProposal { proposal } => {
                self.proposals.retain(|p| p.id != proposal.id);
            }
            UndoAction::AcceptShapeProposal {
                page_index,
                shape_id,
            } => {
                if let Some(sh) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.shapes.iter_mut().find(|s| s.id == *shape_id))
                {
                    sh.proposed = false;
                }
            }
            UndoAction::RejectShapeProposal { page_index, shape } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.shapes.retain(|s| s.id != shape.id);
                }
            }
            UndoAction::RotatePage {
                page_index,
                new_deg,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.rotation_deg = *new_deg % 360;
                }
            }
            UndoAction::AddPlacedImage { page_index, image } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.placed_images.push(image.clone());
                }
            }
            UndoAction::RemovePlacedImage { page_index, image } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.placed_images.retain(|im| im.id != image.id);
                }
            }
            UndoAction::ConvertInkToField {
                page_index,
                removed_strokes,
                added_field,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if removed_strokes.len() > 8 {
                        let ids: HashSet<u64> = removed_strokes.iter().map(|r| r.id).collect();
                        p.strokes.retain(|s| !ids.contains(&s.id));
                    } else if !removed_strokes.is_empty() {
                        p.strokes
                            .retain(|s| !removed_strokes.iter().any(|r| r.id == s.id));
                    }
                    p.fields.push(added_field.clone());
                    p.fields.sort_by(cmp_reading_order);
                }
            }
            UndoAction::RevertFieldToInk {
                page_index,
                removed_field,
                restored_strokes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.fields.retain(|f| f.id != removed_field.id);
                    p.strokes.extend(restored_strokes.iter().cloned());
                }
            }
            UndoAction::SetFieldPlot {
                page_index,
                field_id,
                new_plot,
                new_is_math,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.plot = new_plot.clone();
                    f.is_math = *new_is_math;
                    f.user_modified = true;
                }
            }
            UndoAction::Batch(items) => {
                for item in items {
                    self.apply_forward(item);
                }
            }
        }
    }

    fn apply_inverse(&mut self, action: &UndoAction) {
        match action {
            UndoAction::SetFieldValue {
                page_index,
                field_id,
                old_value,
                old_user_modified,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if let Some(f) = p.find_field_mut(field_id) {
                        f.value = old_value.clone();
                        f.user_modified = *old_user_modified;
                    }
                    if p.is_dynamic_note {
                        p.sync_dynamic_note_layout();
                    }
                }
            }
            UndoAction::SetFieldChecked {
                page_index,
                field_id,
                old_checked,
                old_user_modified,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.checked = *old_checked;
                    f.user_modified = *old_user_modified;
                }
            }
            UndoAction::AddField { page_index, field } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.fields.retain(|f| f.id != field.id);
                }
            }
            UndoAction::DeleteField {
                page_index,
                field_id,
                old_deleted,
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.fields.iter_mut().find(|f| &f.id == field_id))
                {
                    f.deleted = *old_deleted;
                }
            }
            UndoAction::ModifyFieldGeometry {
                page_index,
                field_id,
                old_rect,
                old_type,
                old_user_modified,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.rect = *old_rect;
                    f.field_type = *old_type;
                    f.user_modified = *old_user_modified;
                }
            }
            UndoAction::ModifyFieldStyle {
                page_index,
                field_id,
                old_font_hint,
                old_spans,
                old_user_modified,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.font_hint = old_font_hint.clone();
                    f.style_spans = old_spans.clone();
                    f.user_modified = *old_user_modified;
                }
            }
            UndoAction::ReplaceFields {
                page_index,
                removed,
                added,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if added.len() > 8 {
                        let ids: HashSet<&FieldId> = added.iter().map(|a| &a.id).collect();
                        p.fields.retain(|f| !ids.contains(&f.id));
                    } else if !added.is_empty() {
                        p.fields
                            .retain(|f| !added.iter().any(|a| a.id == f.id));
                    }
                    for rem in removed {
                        if let Some(f) = p.fields.iter_mut().find(|f| f.id == rem.id) {
                            *f = rem.clone();
                        } else {
                            p.fields.push(rem.clone());
                        }
                    }
                    p.fields.sort_by(cmp_reading_order);
                }
            }
            UndoAction::AddStroke { page_index, stroke } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.strokes.retain(|s| s.id != stroke.id);
                }
            }
            UndoAction::RemoveStrokes {
                page_index,
                strokes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.strokes.extend(strokes.iter().cloned());
                }
            }
            UndoAction::EraseStrokeSplit {
                page_index,
                removed,
                added,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if added.len() > 8 {
                        let ids: HashSet<u64> = added.iter().map(|a| a.id).collect();
                        p.strokes.retain(|s| !ids.contains(&s.id));
                    } else if !added.is_empty() {
                        p.strokes.retain(|s| !added.iter().any(|a| a.id == s.id));
                    }
                    p.strokes.extend(removed.iter().cloned());
                }
            }
            UndoAction::MoveObjects {
                page_index,
                stroke_ids,
                shape_ids,
                field_ids,
                dx,
                dy,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if stroke_ids.len() > 8 {
                        let set: HashSet<u64> = stroke_ids.iter().copied().collect();
                        for s in &mut p.strokes {
                            if set.contains(&s.id) {
                                s.translate(-*dx, -*dy);
                            }
                        }
                    } else if !stroke_ids.is_empty() {
                        for s in &mut p.strokes {
                            if stroke_ids.contains(&s.id) {
                                s.translate(-*dx, -*dy);
                            }
                        }
                    }
                    if shape_ids.len() > 8 {
                        let set: HashSet<&str> = shape_ids.iter().map(String::as_str).collect();
                        for sh in &mut p.shapes {
                            if set.contains(sh.id.as_str()) {
                                sh.translate(-*dx, -*dy);
                            }
                        }
                    } else if !shape_ids.is_empty() {
                        for sh in &mut p.shapes {
                            if shape_ids.contains(&sh.id) {
                                sh.translate(-*dx, -*dy);
                            }
                        }
                    }
                    if field_ids.len() > 8 {
                        let set: HashSet<&FieldId> = field_ids.iter().collect();
                        for f in &mut p.fields {
                            if set.contains(&f.id) {
                                f.rect = f.rect.translate(-*dx, -*dy);
                            }
                        }
                    } else if !field_ids.is_empty() {
                        for f in &mut p.fields {
                            if field_ids.contains(&f.id) {
                                f.rect = f.rect.translate(-*dx, -*dy);
                            }
                        }
                    }
                }
            }
            UndoAction::AddShape { page_index, shape } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.shapes.retain(|s| s.id != shape.id);
                }
            }
            UndoAction::RemoveShapes { page_index, shapes } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.shapes.extend(shapes.iter().cloned());
                }
            }
            UndoAction::ReplaceStrokes {
                page_index,
                old_strokes,
                new_strokes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for (old, new_s) in old_strokes.iter().zip(new_strokes.iter()) {
                        if let Some(slot) = p.strokes.iter_mut().find(|s| s.id == new_s.id) {
                            *slot = old.clone();
                        }
                    }
                }
            }
            UndoAction::ReplaceShapes {
                page_index,
                old_shapes,
                new_shapes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for (old, new_sh) in old_shapes.iter().zip(new_shapes.iter()) {
                        if let Some(slot) = p.shapes.iter_mut().find(|s| s.id == new_sh.id) {
                            *slot = old.clone();
                        }
                    }
                }
            }
            UndoAction::MovePlacedImages {
                page_index,
                image_ids,
                dx,
                dy,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for im in &mut p.placed_images {
                        if image_ids.contains(&im.id) {
                            im.rect = im.rect.translate(-*dx, -*dy);
                        }
                    }
                }
            }
            UndoAction::ReplacePlacedImages {
                page_index,
                old_images,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    for old_im in old_images {
                        if let Some(slot) = p.placed_images.iter_mut().find(|im| im.id == old_im.id)
                        {
                            *slot = old_im.clone();
                        }
                    }
                }
            }
            UndoAction::SetMargins { changes } => {
                for (idx, old_m, _new_m) in changes {
                    if let Some(p) = self.pages.get_mut(*idx) {
                        p.margins = *old_m;
                        if p.is_dynamic_note {
                            p.sync_dynamic_note_layout();
                        }
                    }
                }
            }
            UndoAction::SetPageMarginsAndCrop {
                page_index,
                old_margins,
                old_crop,
                old_guide,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.margins = *old_margins;
                    p.crop = *old_crop;
                    p.margin_guide = *old_guide;
                    if p.is_dynamic_note {
                        p.sync_dynamic_note_layout();
                    }
                }
            }
            UndoAction::AddLayer {
                layer,
                prev_active_id,
            } => {
                self.layers.retain(|l| l.id != layer.id);
                self.active_layer_id = *prev_active_id;
                self.ensure_default_layer();
            }
            UndoAction::DeleteLayer {
                index,
                layer,
                prev_active_id,
                removed_strokes,
                removed_shapes,
                removed_fields,
                removed_images,
            } => {
                let idx = (*index).min(self.layers.len());
                if !self.layers.iter().any(|l| l.id == layer.id) {
                    self.layers.insert(idx, layer.clone());
                }
                for (pidx, s) in removed_strokes {
                    if let Some(p) = self.pages.get_mut(*pidx) {
                        p.strokes.push(s.clone());
                    }
                }
                for (pidx, sh) in removed_shapes {
                    if let Some(p) = self.pages.get_mut(*pidx) {
                        p.shapes.push(sh.clone());
                    }
                }
                for (pidx, f) in removed_fields {
                    if let Some(p) = self.pages.get_mut(*pidx) {
                        p.fields.push(f.clone());
                        p.fields.sort_by(cmp_reading_order);
                    }
                }
                for (pidx, im) in removed_images {
                    if let Some(p) = self.pages.get_mut(*pidx) {
                        p.placed_images.push(im.clone());
                    }
                }
                self.active_layer_id = *prev_active_id;
                self.ensure_default_layer();
            }
            UndoAction::UpdateLayer { old_layer, .. } => {
                if let Some(slot) = self.layers.iter_mut().find(|l| l.id == old_layer.id) {
                    *slot = old_layer.clone();
                }
            }
            UndoAction::InsertBlankPage { page_index, .. } => {
                if *page_index < self.pages.len() {
                    self.pages.remove(*page_index);
                    self.reindex_page_refs();
                }
            }
            UndoAction::DeleteBlankPage { page_index, page } => {
                let idx = (*page_index).min(self.pages.len());
                self.pages.insert(idx, page.clone());
                self.reindex_page_refs();
            }
            UndoAction::MoveBlankPage {
                from_index,
                to_index,
            } => {
                if *to_index < self.pages.len() && *from_index < self.pages.len() {
                    let pg = self.pages.remove(*to_index);
                    self.pages.insert(*from_index, pg);
                    self.reindex_page_refs();
                }
            }
            UndoAction::AcceptFillProposal {
                proposal,
                old_value,
                old_checked,
                old_user_modified,
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(proposal.page_index)
                    .and_then(|p| p.find_field_mut(&proposal.field_id))
                {
                    f.value = old_value.clone();
                    f.checked = *old_checked;
                    f.user_modified = *old_user_modified;
                }
                self.proposals.push(proposal.clone());
            }
            UndoAction::RejectFillProposal { proposal } => {
                self.proposals.push(proposal.clone());
            }
            UndoAction::AcceptShapeProposal {
                page_index,
                shape_id,
            } => {
                if let Some(sh) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.shapes.iter_mut().find(|s| s.id == *shape_id))
                {
                    sh.proposed = true;
                }
            }
            UndoAction::RejectShapeProposal { page_index, shape } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.shapes.push(shape.clone());
                }
            }
            UndoAction::RotatePage {
                page_index,
                old_deg,
                ..
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.rotation_deg = *old_deg % 360;
                }
            }
            UndoAction::AddPlacedImage { page_index, image } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.placed_images.retain(|im| im.id != image.id);
                }
            }
            UndoAction::RemovePlacedImage { page_index, image } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.placed_images.push(image.clone());
                }
            }
            UndoAction::ConvertInkToField {
                page_index,
                removed_strokes,
                added_field,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    p.fields.retain(|f| f.id != added_field.id);
                    p.strokes.extend(removed_strokes.iter().cloned());
                }
            }
            UndoAction::RevertFieldToInk {
                page_index,
                removed_field,
                restored_strokes,
            } => {
                if let Some(p) = self.pages.get_mut(*page_index) {
                    if restored_strokes.len() > 8 {
                        let ids: HashSet<u64> = restored_strokes.iter().map(|r| r.id).collect();
                        p.strokes.retain(|s| !ids.contains(&s.id));
                    } else if !restored_strokes.is_empty() {
                        p.strokes
                            .retain(|s| !restored_strokes.iter().any(|r| r.id == s.id));
                    }
                    p.fields.push(removed_field.clone());
                    p.fields.sort_by(cmp_reading_order);
                }
            }
            UndoAction::SetFieldPlot {
                page_index,
                field_id,
                old_plot,
                old_is_math,
                old_user_modified,
                ..
            } => {
                if let Some(f) = self
                    .pages
                    .get_mut(*page_index)
                    .and_then(|p| p.find_field_mut(field_id))
                {
                    f.plot = old_plot.clone();
                    f.is_math = *old_is_math;
                    f.user_modified = *old_user_modified;
                }
            }
            UndoAction::Batch(items) => {
                for item in items.iter().rev() {
                    self.apply_inverse(item);
                }
            }
        }
    }
}
