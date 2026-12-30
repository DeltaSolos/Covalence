pub mod document;
pub mod field;
pub mod geometry;
pub mod page;
pub mod proposal;
pub mod shape;
pub mod shape_recognize;
pub mod stroke;
pub mod undo;

pub use document::{Bookmark, Document, McpPolicy, SideCanvasConfig, SideCanvasSide};
pub use field::{
    cmp_reading_order, field_control_rects, field_control_rects_full, FieldId, FieldSource,
    FieldType, FillableField, FontFamilyHint, FontHint, ResolvedCharStyle, TextStylePatch,
    TextStyleSpan,
};
pub use geometry::{MarginExpansion, Point, Rect};
pub use page::{
    DetectedImage, OcrWord, PageGuide, PageKind, PageState, PdfLink, PdfLinkTarget, PlacedImage,
};
pub use proposal::{ProposalKind, ProposalSummary, ProposedFill};
pub use shape::{QuickShapeTool, Shape, ShapeKind};
pub use shape_recognize::{recognize_or_smooth, smooth_stroke, RecognizedDrawing};
pub use stroke::{Stroke, StrokePoint, StrokeTool};
pub use undo::{UndoAction, UndoStack};
