use std::collections::VecDeque;

use crate::model::document::AnnotationLayer;
use crate::model::field::{FieldId, FieldType, FillableField, FontHint, MathPlotSpec, TextStyleSpan};
use crate::model::geometry::{MarginExpansion, PageCrop, Rect};
use crate::model::page::{PageGuide, PageState, PlacedImage};
use crate::model::proposal::ProposedFill;
use crate::model::shape::Shape;
use crate::model::stroke::Stroke;

/// Compact inverse-delta actions covering every mutable operation in Covalence (Spec §10).
#[derive(Debug, Clone)]
pub enum UndoAction {
    SetFieldValue {
        page_index: usize,
        field_id: FieldId,
        old_value: String,
        new_value: String,
        old_user_modified: bool,
    },
    SetFieldChecked {
        page_index: usize,
        field_id: FieldId,
        old_checked: bool,
        new_checked: bool,
        old_user_modified: bool,
    },
    AddField {
        page_index: usize,
        field: FillableField,
    },
    DeleteField {
        page_index: usize,
        field_id: FieldId,
        old_deleted: bool,
    },
    ModifyFieldGeometry {
        page_index: usize,
        field_id: FieldId,
        old_rect: Rect,
        new_rect: Rect,
        old_type: FieldType,
        new_type: FieldType,
        old_user_modified: bool,
    },
    ModifyFieldStyle {
        page_index: usize,
        field_id: FieldId,
        old_font_hint: Option<FontHint>,
        new_font_hint: Option<FontHint>,
        old_spans: Vec<TextStyleSpan>,
        new_spans: Vec<TextStyleSpan>,
        old_user_modified: bool,
    },
    SetFieldPlot {
        page_index: usize,
        field_id: FieldId,
        old_plot: Option<MathPlotSpec>,
        new_plot: Option<MathPlotSpec>,
        old_is_math: bool,
        new_is_math: bool,
        old_user_modified: bool,
    },
    ReplaceFields {
        page_index: usize,
        removed: Vec<FillableField>,
        added: Vec<FillableField>,
    },
    AddStroke {
        page_index: usize,
        stroke: Stroke,
    },
    RemoveStrokes {
        page_index: usize,
        strokes: Vec<Stroke>,
    },
    /// Partial/segment eraser split: replaces original touched strokes with resulting sub-strokes.
    EraseStrokeSplit {
        page_index: usize,
        removed: Vec<Stroke>,
        added: Vec<Stroke>,
    },
    MoveObjects {
        page_index: usize,
        stroke_ids: Vec<u64>,
        shape_ids: Vec<String>,
        field_ids: Vec<FieldId>,
        dx: f32,
        dy: f32,
    },
    AddShape {
        page_index: usize,
        shape: Shape,
    },
    RemoveShapes {
        page_index: usize,
        shapes: Vec<Shape>,
    },
    /// Replaces a set of strokes in-place (used for scale, rotate, flip, recolor, re-width, restyle).
    ReplaceStrokes {
        page_index: usize,
        old_strokes: Vec<Stroke>,
        new_strokes: Vec<Stroke>,
    },
    /// Replaces a set of shapes in-place (used for scale, rotate, flip, recolor, re-width, restyle, fill).
    ReplaceShapes {
        page_index: usize,
        old_shapes: Vec<Shape>,
        new_shapes: Vec<Shape>,
    },
    /// Translates placed snippet images on a page.
    MovePlacedImages {
        page_index: usize,
        image_ids: Vec<String>,
        dx: f32,
        dy: f32,
    },
    /// Replaces placed images in-place (used for scale, rotate, crop_uv, opacity, reset crop).
    ReplacePlacedImages {
        page_index: usize,
        old_images: Vec<PlacedImage>,
        new_images: Vec<PlacedImage>,
    },
    SetMargins {
        changes: Vec<(usize, MarginExpansion, MarginExpansion)>,
    },
    SetPageMarginsAndCrop {
        page_index: usize,
        old_margins: MarginExpansion,
        new_margins: MarginExpansion,
        old_crop: PageCrop,
        new_crop: PageCrop,
        old_guide: PageGuide,
        new_guide: PageGuide,
    },
    AddLayer {
        layer: AnnotationLayer,
        prev_active_id: u32,
    },
    DeleteLayer {
        index: usize,
        layer: AnnotationLayer,
        prev_active_id: u32,
        removed_strokes: Vec<(usize, Stroke)>,
        removed_shapes: Vec<(usize, Shape)>,
        removed_fields: Vec<(usize, FillableField)>,
        removed_images: Vec<(usize, PlacedImage)>,
    },
    UpdateLayer {
        old_layer: AnnotationLayer,
        new_layer: AnnotationLayer,
    },
    InsertBlankPage {
        page_index: usize,
        page: PageState,
    },
    DeleteBlankPage {
        page_index: usize,
        page: PageState,
    },
    MoveBlankPage {
        from_index: usize,
        to_index: usize,
    },
    AcceptFillProposal {
        proposal: ProposedFill,
        old_value: String,
        old_checked: bool,
        old_user_modified: bool,
    },
    RejectFillProposal {
        proposal: ProposedFill,
    },
    AcceptShapeProposal {
        page_index: usize,
        shape_id: String,
    },
    RejectShapeProposal {
        page_index: usize,
        shape: Shape,
    },
    RotatePage {
        page_index: usize,
        old_deg: u16,
        new_deg: u16,
    },
    AddPlacedImage {
        page_index: usize,
        image: PlacedImage,
    },
    RemovePlacedImage {
        page_index: usize,
        image: PlacedImage,
    },
    ConvertInkToField {
        page_index: usize,
        removed_strokes: Vec<Stroke>,
        added_field: FillableField,
    },
    RevertFieldToInk {
        page_index: usize,
        removed_field: FillableField,
        restored_strokes: Vec<Stroke>,
    },
    Batch(Vec<UndoAction>),
}

#[derive(Debug, Default)]
pub struct UndoStack {
    undo: VecDeque<UndoAction>,
    redo: Vec<UndoAction>,
    max_depth: usize,
}

impl UndoStack {
    pub fn new(max_depth: usize) -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            max_depth: max_depth.max(16),
        }
    }

    pub fn push(&mut self, action: UndoAction) {
        self.redo.clear();
        if self.undo.len() >= self.max_depth {
            self.undo.pop_front();
        }
        self.undo.push_back(action);
    }

    pub fn pop_undo(&mut self) -> Option<UndoAction> {
        self.undo.pop_back()
    }

    pub fn push_redo(&mut self, action: UndoAction) {
        self.redo.push(action);
    }

    pub fn pop_redo(&mut self) -> Option<UndoAction> {
        self.redo.pop()
    }

    pub fn push_undo_without_clearing_redo(&mut self, action: UndoAction) {
        self.undo.push_back(action);
    }

    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }
}
