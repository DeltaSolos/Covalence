pub mod diff;
pub mod grammar;
pub mod ink_convert;
mod ink_neural;
pub mod math_cas;
pub mod math_eval;
pub mod media;
pub mod ocr;
pub mod ort;
pub mod pdf;

pub use diff::{
    compute_visual_pixel_diff, compute_word_text_diff, extract_page_words, DiffChangeBox,
    DiffChangeKind, DiffSession, DiffViewMode, PageTextDiff, VisualPageDiff,
};
pub use grammar::{check_text, CheckLanguage, GrammarIssue, IssueKind};
pub use ink_convert::convert_strokes_to_field;
pub use math_eval::{
    evaluate_field_ending_with_equals, evaluate_math_expression, expression_ends_with_equals,
    is_plottable_math_expression, is_solvable_math_equation, parse_plot_expressions,
    sample_plot_curves, solve_field_equation, solve_math_equation, ParsedPlotCurve, ParsedPlotSet,
    SampledPlotCurve,
};
pub use media::{
    decode_image_bytes, decode_image_file, is_supported_image_path, parse_uri_list_paths,
    rasterize_svg_to_pixmap, rasterize_svg_to_png, DecodedMedia,
};
pub use ocr::{HybridOcrBackend, OcrBackend, OcrWorker, PageScanResult, ScanEvent};
pub use pdf::{
    DigitalAnnot, DigitalChar, DigitalPageObjects, DigitalPath, OutlineEntry, PdfEngine,
    PdfiumEngine, RenderedImage, TileCache, TileKey,
};
