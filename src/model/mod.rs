pub mod document;
pub mod field;
pub mod geometry;
pub mod page;
pub mod proposal;
pub mod shape;
pub mod shape_recognize;
pub mod stroke;
pub mod undo;

pub use document::{AnnotationLayer, Bookmark, Document, McpPolicy, SideCanvasConfig, SideCanvasSide};
pub use field::{
    cmp_reading_order, field_control_rects, field_control_rects_full, FieldId, FieldSource,
    FieldType, FillableField, FontFamilyHint, FontHint, MathPlotSpec, ResolvedCharStyle,
    TextStylePatch, TextStyleSpan,
};
pub use geometry::{
    point_in_polygon, polygon_bbox, GeometrySnapLock, GeometryToolKind, GeometryToolState,
    MarginExpansion, PageCrop, Point, Rect, PT_PER_CM, PT_PER_MM,
};
pub use page::{
    DetectedImage, OcrWord, PageGuide, PageKind, PageState, PdfLink, PdfLinkTarget, PlacedImage,
};
pub use proposal::{ProposalKind, ProposalSummary, ProposedFill};
pub use shape::{QuickShapeTool, Shape, ShapeKind};
pub use shape_recognize::{
    is_scratch_out_gesture, recognize_or_smooth, smooth_stroke, RecognizedDrawing,
};
pub use stroke::{
    eval_pressure_curve, pressure_to_width, Stroke, StrokePoint, StrokeStyle, StrokeTool,
    PRESSURE_CURVE_FIRM, PRESSURE_CURVE_LINEAR, PRESSURE_CURVE_SOFT,
};
pub use undo::{UndoAction, UndoStack};
