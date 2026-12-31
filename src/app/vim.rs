use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime};

use crate::app::config::{AppConfig, ExpressKeyAction, ThemeMode};
use crate::app::recent::{FolderSearchHit, QuickSwitcherFileItem};
use crate::app::signatures::{make_date_vector_strokes, today_iso_date, SavedSignature};
use crate::app::stamps::{StampIcon, StampTemplate};
use crate::engine::grammar::CheckLanguage;
use crate::engine::media::{is_supported_image_path, DecodedMedia};
use crate::model::{
    eval_pressure_curve, is_scratch_out_gesture, polygon_bbox, recognize_or_smooth, Document,
    FieldId, FieldSource, FieldType, FillableField, GeometrySnapLock, GeometryToolKind,
    GeometryToolState, MarginExpansion, McpPolicy, PageCrop, PageGuide, PageKind, PageState,
    PlacedImage, Point, ProposalKind, RecognizedDrawing, Rect, Shape, SideCanvasSide, Stroke,
    StrokePoint, StrokeStyle, StrokeTool, UndoAction, PRESSURE_CURVE_FIRM, PRESSURE_CURVE_LINEAR,
    PRESSURE_CURVE_SOFT,
};
use crate::model::shape::QuickShapeTool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
    Normal,
    Navigate,
    Insert,
    Pen,
    Visual,
    Command,
}

impl AppMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Navigate => "NAV",
            Self::Insert => "INSERT",
            Self::Pen => "PEN",
            Self::Visual => "VISUAL",
            Self::Command => "COMMAND",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PenToolKind {
    Cursor,
    Pen,
    Highlighter,
    Eraser,
    Pan,
    TextField,
    Shape(QuickShapeTool),
    Select,
    Geometry,
    Laser,
}

impl PenToolKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Cursor => "Cursor",
            Self::Pen => "Pen",
            Self::Highlighter => "Highlight",
            Self::Eraser => "Eraser",
            Self::Pan => "Pan / Camera",
            Self::TextField => "Add Field",
            Self::Shape(s) => s.label(),
            Self::Select => "Select / Snip",
            Self::Geometry => "Geometry",
            Self::Laser => "Laser",
        }
    }

    /// Short hover tooltip with tool/shape name and direct hotkey.
    pub fn tooltip(self) -> &'static str {
        match self {
            Self::Cursor => "Cursor [v]",
            Self::Pen => "Pen [d]",
            Self::Highlighter => "Highlighter [h]",
            Self::Eraser => "Eraser [e]",
            Self::Pan => "Pan / Camera [g]",
            Self::TextField => "Add Text Field [f]",
            Self::Select => "Select / Snip [s]",
            Self::Geometry => "Geometry Tools [j]",
            Self::Laser => "Laser Pointer [k]",
            Self::Shape(QuickShapeTool::Line) => "Line [l]",
            Self::Shape(QuickShapeTool::Arrow) => "Arrow [a]",
            Self::Shape(QuickShapeTool::Rectangle) => "Rectangle [r]",
            Self::Shape(QuickShapeTool::RoundedRect) => "Rounded Rectangle",
            Self::Shape(QuickShapeTool::Ellipse) => "Ellipse [o]",
            Self::Shape(QuickShapeTool::Triangle) => "Triangle [t]",
            Self::Shape(QuickShapeTool::RightTriangle) => "Right Triangle",
            Self::Shape(QuickShapeTool::Diamond) => "Diamond / Rhombus",
            Self::Shape(QuickShapeTool::Pentagon) => "Pentagon",
            Self::Shape(QuickShapeTool::Hexagon) => "Hexagon",
            Self::Shape(QuickShapeTool::Star) => "Star",
            Self::Shape(QuickShapeTool::CoordinateAxes) => "Axes [x]",
        }
    }
}

/// Active selection gesture mode when `PenToolKind::Select` is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SelectMode {
    #[default]
    Rect,
    Lasso,
}

/// Active tab in the Fuzzy Quick Switcher / Cross-Document Search modal (`Ctrl+P` / `Ctrl+Shift+F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickSwitcherTab {
    Files,
    FolderSearch,
}

/// Interactive transform handle on a selected strokes/shapes/placed-image bounding box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionHandle {
    TopLeft,
    TopRight,
    BottomRight,
    BottomLeft,
    Rotate,
    CropTop,
    CropRight,
    CropBottom,
    CropLeft,
}

/// Computes the 5 interactive transform handle rects in page coordinates for a selection `bbox`.
/// Shared between pointer hit-testing and canvas rendering so visuals & hit targets align identically.
pub fn selection_handle_rects(bbox: Rect, zoom: f32) -> [(SelectionHandle, Rect); 5] {
    let inv_z = 1.0 / zoom.max(0.35);
    let hs = 8.0 * inv_z;
    let half = hs * 0.5;
    let stem = 22.0 * inv_z;
    let cx = bbox.x + bbox.w * 0.5;
    [
        (
            SelectionHandle::TopLeft,
            Rect::new(bbox.x - half, bbox.y - half, hs, hs),
        ),
        (
            SelectionHandle::TopRight,
            Rect::new(bbox.right() - half, bbox.y - half, hs, hs),
        ),
        (
            SelectionHandle::BottomRight,
            Rect::new(bbox.right() - half, bbox.bottom() - half, hs, hs),
        ),
        (
            SelectionHandle::BottomLeft,
            Rect::new(bbox.x - half, bbox.bottom() - half, hs, hs),
        ),
        (
            SelectionHandle::Rotate,
            Rect::new(cx - half, bbox.y - stem - half, hs, hs),
        ),
    ]
}

/// Computes the 4 interactive edge-crop bar rects in page coordinates when image crop mode is active.
pub fn image_crop_handle_rects(bbox: Rect, zoom: f32) -> [(SelectionHandle, Rect); 4] {
    let inv_z = 1.0 / zoom.max(0.35);
    let bar_len = (22.0 * inv_z).min(bbox.w * 0.45).max(8.0 * inv_z);
    let bar_len_v = (22.0 * inv_z).min(bbox.h * 0.45).max(8.0 * inv_z);
    let thick = 5.0 * inv_z;
    let half_t = thick * 0.5;
    let cx = bbox.x + bbox.w * 0.5;
    let cy = bbox.y + bbox.h * 0.5;
    [
        (
            SelectionHandle::CropTop,
            Rect::new(cx - bar_len * 0.5, bbox.y - half_t, bar_len, thick),
        ),
        (
            SelectionHandle::CropRight,
            Rect::new(bbox.right() - half_t, cy - bar_len_v * 0.5, thick, bar_len_v),
        ),
        (
            SelectionHandle::CropBottom,
            Rect::new(cx - bar_len * 0.5, bbox.bottom() - half_t, bar_len, thick),
        ),
        (
            SelectionHandle::CropLeft,
            Rect::new(bbox.x - half_t, cy - bar_len_v * 0.5, thick, bar_len_v),
        ),
    ]
}

/// Live drag state while scaling, rotating, or cropping selected strokes, shapes & placed images.
#[derive(Debug, Clone)]
pub struct SelectionTransformState {
    pub handle: SelectionHandle,
    pub orig_bbox: Rect,
    pub center: Point,
    pub start_page: Point,
    pub orig_strokes: Vec<Stroke>,
    pub orig_shapes: Vec<Shape>,
    pub orig_images: Vec<PlacedImage>,
    pub current_angle_deg: f32,
}

/// Internal clipboard for selected vector strokes & shapes (works across pages and open document tabs).
#[derive(Debug, Clone)]
pub struct ObjectClipboard {
    pub strokes: Vec<Stroke>,
    pub shapes: Vec<Shape>,
    pub center: Point,
}

/// Ephemeral laser pointer trail rendered only in dynamic overlays (never saved/exported).
#[derive(Debug, Clone)]
pub struct LaserTrail {
    pub page_index: usize,
    pub points: Vec<Point>,
}

#[derive(Debug, Clone, Copy)]
enum GeometryDragKind {
    Move { start_center: Point, start_page: Point },
    Rotate { start_angle_deg: f32, start_ptr_angle: f32 },
}

/// Interactive button actions for the floating Pen mode palette.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PaletteHit {
    Tool(PenToolKind),
    ColorIndex(usize),
    WidthIndex(usize),
    WidthValue(f32),
    ToggleFold,
    OpenColorPicker,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyInput {
    Char(char),
    Escape,
    Enter,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TabletInputEvent {
    ProximityIn { is_eraser_end: bool },
    ProximityOut,
    Motion { page_pos: Point, pressure: f32, tilt_x: f32, tilt_y: f32 },
    Down { page_pos: Point, pressure: f32, tilt_x: f32, tilt_y: f32, is_eraser_end: bool },
    Up,
    PadButton { index: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarginEdge {
    Top,
    Right,
    Bottom,
    Left,
}

/// Side-effect commands returned to the outer shell (Wayland loop / CLI) to execute asynchronously.
#[derive(Debug, Clone, PartialEq)]
pub enum AppCommand {
    None,
    Redraw,
    Save { force: bool },
    Export {
        path: PathBuf,
        page_range: Option<Vec<usize>>,
        clean_copy: bool,
    },
    Quit { force: bool },
    SaveAndQuit,
    CloseApp { save_pdf: bool, save_sidecar: bool },
    TriggerRescan { page_index: Option<usize> },
    PageChanged { page_index: usize },
    JumpToPageY {
        page_index: usize,
        y_pt: Option<f32>,
    },
    OpenExternalUri {
        uri: String,
    },
    SaveSession,
    PanChanged,
    FitPageWidth,
    RunAsk { pages: Vec<usize>, prompt: String },
    CopyToClipboard { text: String },
    RequestPaste,
    ReloadTheme,
    RevertLastSave,
    RevertToOriginal,
    CaptureSnip { page_index: usize, rect: Rect },
    ConvertSelectionInk { as_math: bool },
    CalculateSelectionInk,
    PlotSelectionInk,
    RevertFieldToInk { page_index: usize, field_id: FieldId },
    CalculateMathField { page_index: usize, field_id: FieldId },
    SolveMathField { page_index: usize, field_id: FieldId },
    ToggleFieldPlot { page_index: usize, field_id: FieldId },
    ZoomFieldPlot { page_index: usize, field_id: FieldId, factor: f64 },
    ToggleSplit { path: Option<PathBuf> },
    SwitchSplitPane,
    CloseSplit,
    OpenDocumentTab { path: PathBuf },
    SwitchTabDelta { delta: isize },
    SwitchTabIndex { index: usize },
    SwitchTabMatch { query: String },
    CloseTab { force: bool },
    ListTabs,
    MergePdf { path: PathBuf },
    SplitPdf { pages: Vec<usize>, dest: PathBuf },
    SaveSelectionAsStamp { name: String, icon: StampIcon },
    UpdateStamp { index: usize, name: String, icon: StampIcon },
    DeleteStamp { index: usize },
    PlaceStamp { page_index: usize, center: Point, stamp: StampTemplate },
    ToggleSmartSpread,
    CreateNewNote {
        guide: PageGuide,
        size: crate::storage::NotebookPageSize,
        name: Option<String>,
    },
    ToggleLayersPanel,
    InsertImageFile { path: PathBuf },
    OpenQuickSwitcher {
        tab: QuickSwitcherTab,
        initial_query: Option<String>,
    },
    StartFolderSearch { query: String },
    OpenFileAtLocation {
        path: PathBuf,
        page_index: Option<usize>,
        rect: Option<Rect>,
    },
    OpenDiff { path: PathBuf },
    CloseDiff,
    OpenSignaturePad,
    SaveSignature {
        name: String,
        strokes: Vec<Stroke>,
    },
    DeleteSignature { index: usize },
    PlaceSignature {
        page_index: usize,
        center: Point,
        signature: SavedSignature,
    },
    PlaceTodayDate {
        page_index: usize,
        center: Point,
    },
}

/// Active browser-style text selection over PDF/OCR text in Normal mode.
#[derive(Debug, Clone, PartialEq)]
pub struct TextSelection {
    pub page_index: usize,
    pub anchor: Point,
    pub head: Point,
    pub rects: Vec<Rect>,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub page_index: usize,
    /// Union bounding box of this match (used for scrolling into view).
    pub rect: Rect,
    /// Exact character-level sub-rect(s) covering ONLY the matched characters
    /// (single sub-word rect for `"p"` inside `"part"`, or per-line rects for wrapped phrases).
    pub rects: Vec<Rect>,
    pub field_id: Option<FieldId>,
    pub snippet: String,
}

/// Metadata for a single `:` command used for live auto-suggestions and `:help`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
}

/// Complete registry of supported `:` commands, shown immediately when typing `:`.
pub const COMMAND_SPECS: &[CommandSpec] = &[
    CommandSpec {
        name: "w",
        args: "",
        description: "Save & bake shareable PDF + sidecar",
    },
    CommandSpec {
        name: "w!",
        args: "",
        description: "Force overwrite PDF even if edited externally",
    },
    CommandSpec {
        name: "q",
        args: "",
        description: "Quit (blocks if unsaved changes)",
    },
    CommandSpec {
        name: "q!",
        args: "",
        description: "Quit without saving PDF",
    },
    CommandSpec {
        name: "wq",
        args: "",
        description: "Save shareable PDF and quit",
    },
    CommandSpec {
        name: "export",
        args: "<path.pdf>",
        description: "Export shareable PDF to custom path",
    },
    CommandSpec {
        name: "help",
        args: "",
        description: "Open interactive help & keybindings guide",
    },
    CommandSpec {
        name: "settings",
        args: "",
        description: "Open interactive settings menu",
    },
    CommandSpec {
        name: "expand",
        args: "[side] <pt>",
        description: "Expand current page margins (top|right|bottom|left|all)",
    },
    CommandSpec {
        name: "export",
        args: "[pages] [--clean] <out.pdf>",
        description: "Export PDF (optional 1-5,8 page range & --clean unannotated copy)",
    },
    CommandSpec {
        name: "mksession",
        args: "",
        description: "Save open tabs & viewport positions for session restore",
    },
    CommandSpec {
        name: "s/old/new/g",
        args: "",
        description: "Substitute in focused text box (:s/a/b/g or :%s/a/b/gi)",
    },
    CommandSpec {
        name: "expand-all",
        args: "[side] <pt>",
        description: "Expand margins on every page",
    },
    CommandSpec {
        name: "new-page",
        args: "[HxW] [guide]",
        description: "Insert blank page after current (blank|dots|ruled|graph)",
    },
    CommandSpec {
        name: "new-page-before",
        args: "[HxW] [guide]",
        description: "Insert blank page before current",
    },
    CommandSpec {
        name: "move-page",
        args: "<page>",
        description: "Move current inserted blank page to page N",
    },
    CommandSpec {
        name: "del-page",
        args: "",
        description: "Delete current inserted blank page",
    },
    CommandSpec {
        name: "rescan",
        args: "[page]",
        description: "Re-run OCR/field scan (preserves manual fields)",
    },
    CommandSpec {
        name: "copen",
        args: "",
        description: "Open AI proposal review quickfix list",
    },
    CommandSpec {
        name: "cclose",
        args: "",
        description: "Close AI proposal review list",
    },
    CommandSpec {
        name: "mcp",
        args: "<never|this_document|always>",
        description: "Set local MCP server permission policy",
    },
    CommandSpec {
        name: "side-canvas",
        args: "<left|right|off> [pt]",
        description: "Toggle double-page side margin canvas",
    },
    CommandSpec {
        name: "auto-expand",
        args: "<on|off>",
        description: "Auto-expand margins when manual boxes grow",
    },
    CommandSpec {
        name: "export-guides",
        args: "<on|off>",
        description: "Include blank-page dot/ruled/graph guides in PDF",
    },
    CommandSpec {
        name: "ask",
        args: "<pages|.> <prompt>",
        description: "Ask configured AI for proposed fills/shapes",
    },
    CommandSpec {
        name: "theme",
        args: "<auto|dark|light>",
        description: "Switch UI theme (Auto GTK / Default Dark / Default Light)",
    },
    CommandSpec {
        name: "invert",
        args: "[on|off]",
        description: "Toggle dark reading Invert-Paper mode (view only, never exported)",
    },
    CommandSpec {
        name: "toc",
        args: "",
        description: "Toggle right-side PDF Outline / TOC & Marks sidebar",
    },
    CommandSpec {
        name: "snip",
        args: "",
        description: "Capture region screenshot (Copy PNG / Place Right / Ask AI)",
    },
    CommandSpec {
        name: "pages",
        args: "",
        description: "Open Page Organizer modal (rotate, insert, reorder, delete)",
    },
    CommandSpec {
        name: "spread",
        args: "",
        description: "Toggle smart size-aware multi-page spread layout",
    },
    CommandSpec {
        name: "new-note",
        args: "[guide] [size]",
        description: "Create & open a standalone notebook (blank/ruled/dots/graph/cornell/hex/iso/mm)",
    },
    CommandSpec {
        name: "layers",
        args: "",
        description: "Toggle floating Multi-Layer Annotations panel",
    },
    CommandSpec {
        name: "layer",
        args: "<name>",
        description: "Add or switch to a named annotation layer",
    },
    CommandSpec {
        name: "guide",
        args: "<kind>",
        description: "Set page/margin guide (blank/dots/ruled/graph/cornell/hex/iso/mm)",
    },
    CommandSpec {
        name: "rotate",
        args: "[90|-90|180|0]",
        description: "Rotate current page by angle (default +90 deg)",
    },
    CommandSpec {
        name: "merge",
        args: "<other.pdf>",
        description: "Merge another PDF into this document",
    },
    CommandSpec {
        name: "split",
        args: "<pages> <out.pdf>",
        description: "Export selected pages (e.g. 1-3,5) into a new PDF",
    },
    CommandSpec {
        name: "nav",
        args: "",
        description: "Enter Vim Document Navigation mode (hjkl, 5j, J/K, {/})",
    },
    CommandSpec {
        name: "fit",
        args: "",
        description: "Fit current page width (including expanded margins) to window",
    },
    CommandSpec {
        name: "vsplit",
        args: "[other.pdf]",
        description: "Open split-pane side-by-side view (same or other PDF)",
    },
    CommandSpec {
        name: "unsplit",
        args: "",
        description: "Close split-pane side-by-side view",
    },
    CommandSpec {
        name: "diff",
        args: "<other.pdf>",
        description: "Compare current PDF visually & textually against another PDF",
    },
    CommandSpec {
        name: "diffoff",
        args: "",
        description: "Exit PDF Diff comparison mode",
    },
    CommandSpec {
        name: "recent",
        args: "",
        description: "Open fuzzy Recent Files switcher (Ctrl+P)",
    },
    CommandSpec {
        name: "grep",
        args: "[query]",
        description: "Cross-document search across folder PDFs & sidecars (Ctrl+Shift+F)",
    },
    CommandSpec {
        name: "image",
        args: "<path>",
        description: "Place a PNG, JPEG, WebP, BMP, or SVG image on the current page",
    },
    CommandSpec {
        name: "sign",
        args: "",
        description: "Open vector Signing Pad & reusable signature library",
    },
    CommandSpec {
        name: "e",
        args: "<file.pdf>",
        description: "Open another PDF in a new Waybar-style tab",
    },
    CommandSpec {
        name: "tabnew",
        args: "<file.pdf>",
        description: "Open a PDF in a new document tab",
    },
    CommandSpec {
        name: "bn",
        args: "",
        description: "Switch to next open document buffer/tab (gt / Ctrl+Tab)",
    },
    CommandSpec {
        name: "bp",
        args: "",
        description: "Switch to previous open document buffer/tab (gT / Ctrl+Shift+Tab)",
    },
    CommandSpec {
        name: "b",
        args: "<n|name>",
        description: "Jump to open document buffer by number or name",
    },
    CommandSpec {
        name: "bd",
        args: "",
        description: "Close current document buffer/tab (:bd! to force)",
    },
    CommandSpec {
        name: "ls",
        args: "",
        description: "List all open document buffers/tabs",
    },
    CommandSpec {
        name: "stamps",
        args: "",
        description: "Open Reusable Stamps & Signatures picker",
    },
    CommandSpec {
        name: "stamp-save",
        args: "<name>",
        description: "Save selected strokes/shapes as a reusable stamp",
    },
    CommandSpec {
        name: "lang",
        args: "<en|de|it|fr|es|pt|nl|pl|off>",
        description: "Set per-document spell & grammar check language",
    },
    CommandSpec {
        name: "math",
        args: "",
        description: "Toggle LaTeX math display mode on focused field",
    },
    CommandSpec {
        name: "revert",
        args: "",
        description: "Undo all changes since last save (requires confirmation)",
    },
    CommandSpec {
        name: "revert-original",
        args: "",
        description: "Reset entire document back to original untouched PDF",
    },
];

/// Saved viewport position in the Vim Jump List (`Ctrl+O` back / `Ctrl+I` forward).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JumpEntry {
    pub page_index: usize,
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
}

/// Recorded repeatable Text-Box Normal edit for Vim `.` (dot-repeat).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LastTextEdit {
    LineOp {
        op: char,
        count: usize,
        inserted: String,
    },
    MotionOp {
        op: char,
        motion: KeyInput,
        count: usize,
        inserted: String,
    },
    TextObjectOp {
        op: char,
        around: bool,
        obj: char,
        inserted: String,
    },
    CharFindOp {
        op: char,
        kind: char,
        target: char,
        count: usize,
        inserted: String,
    },
    DeleteToEol {
        change: bool,
        inserted: String,
    },
    DeleteChar {
        count: usize,
        backward: bool,
        change: bool,
        inserted: String,
    },
    ReplaceChar {
        count: usize,
        ch: char,
    },
    ToggleCase {
        count: usize,
    },
    JoinLines {
        count: usize,
    },
    InsertText {
        entry: char,
        inserted: String,
    },
    Paste {
        before: bool,
        count: usize,
        text: String,
    },
}

pub struct AppController {
    pub mode: AppMode,
    pub page_index: usize,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub focused_field: Option<FieldId>,
    pub insert_cursor: usize,
    /// Anchor char index for text selection inside the focused Insert / Vim Visual text field.
    pub insert_selection_anchor: Option<usize>,
    /// True when Vim Visual mode inside a text box is line-wise (`V`).
    pub visual_linewise: bool,
    pub insert_text_dragging: bool,
    insert_original_value: Option<(FieldId, String, bool)>,

    // Normal mode chord state
    pending_count: Option<usize>,
    pending_chord: Option<char>,
    pub hint_mode: bool,
    pub hint_buffer: String,
    pub hint_labels: Vec<(FieldId, String)>,

    // Search state
    pub search_input_active: bool,
    pub search_query: String,
    pub search_hits: Vec<SearchHit>,
    pub search_hit_idx: usize,

    // Command bar state
    pub command_buffer: String,
    pub command_suggest_selected: usize,
    pub status_toast: Option<String>,
    pub scan_status: String,

    // :copen quickfix proposal review menu
    pub copen_open: bool,
    pub copen_selected: usize,

    // :settings interactive modal menu
    pub settings_open: bool,
    pub settings_selected: usize,

    // :help interactive documentation modal
    pub help_open: bool,
    pub help_scroll: usize,

    // Right-side PDF Outline / TOC & Vim local marks (`ma`..`mz`, `'a`..`'z`)
    pub toc_open: bool,
    pub toc_scroll: usize,
    pub marks: Vec<(char, usize)>,

    // :pages Page Organizer modal (rotate, reorder, insert, delete)
    pub pages_open: bool,
    pub pages_selected: usize,

    // :stamps Reusable Stamps & Signatures + inline Stamp Editor (add/edit with outline icon picker)
    pub stamps_open: bool,
    pub stamps_selected: usize,
    pub active_stamp: Option<StampTemplate>,
    pub stamp_editor_open: bool,
    pub stamp_editor_index: Option<usize>,
    pub stamp_editor_name: String,
    pub stamp_editor_icon: StampIcon,

    // Close-application confirmation dialog ("Would you like to save before closing?")
    pub close_confirm_open: bool,
    pub close_confirm_selected: usize,

    // Non-Vim Bookmark rename / add editor modal
    pub bookmark_editor_open: bool,
    pub bookmark_editor_index: Option<usize>,
    pub bookmark_editor_name: String,

    // Photoshop-style docked / pop-out Right Inspector panel state
    pub right_panel_folded: bool,
    pub right_panel_width: f32,
    pub right_panel_popped_out: bool,
    pub right_panel_float_size: (f32, f32),
    /// Relative vertical height weights for the 7 stacked Right Inspector sections:
    /// `[Shapes, Colors, Width, Text, Stamps, Pages, Bookmarks]`.
    pub right_section_weights: [f32; 7],
    pub pages_scroll: usize,
    /// Cached defaults for newly created manual text boxes (synced with `AppConfig`).
    pub default_font_family: Option<String>,
    pub default_font_size_pt: f32,

    // Region Snip state (`PenToolKind::Snip` / `:snip` / `Ctrl+Shift+S`)
    pub snip_start: Option<Point>,
    pub snip_draft_rect: Option<Rect>,
    pub pending_snip: Option<(usize, Rect)>,

    // Manual text field creation drag in Pen mode (`PenToolKind::TextField`)
    pub draft_field_start: Option<Point>,
    pub draft_field_rect: Option<Rect>,

    // Two-step confirmation guards for reverting changes
    pub revert_save_armed: bool,
    pub revert_orig_armed: bool,

    // Split-pane Ctrl+W chord state
    pending_ctrl_w: bool,

    // Mode & view toggles synced with AppConfig
    pub vim_mode: bool,
    pub invert_paper: bool,

    // Pinned expanded-field popover (opened by clicking a field's `...` overflow pill)
    pub pinned_popover_field: Option<(usize, FieldId)>,

    // Browser-style drag text selection over PDF/OCR text in Normal mode
    pub text_selection: Option<TextSelection>,
    text_selection_dragging: bool,

    // Live Wayland IME preedit composition string (e.g. Chinese Pinyin)
    pub ime_preedit: Option<String>,

    // Pen & drawing state
    pub pen_tool: PenToolKind,
    prev_non_eraser_tool: PenToolKind,
    pub pen_color_idx: usize,
    pub pen_width_idx: usize,
    pub hl_color_idx: usize,
    pub hl_width_idx: usize,
    pub eraser_radius_idx: usize,
    /// Continuous custom width overrides set by the toolbar width slider or `[`/`]`.
    pub pen_width_override: Option<f32>,
    pub hl_width_override: Option<f32>,
    pub eraser_radius_override: Option<f32>,
    /// Resizable & foldable left Pen toolbar state.
    pub toolbar_folded: bool,
    pub toolbar_cols: usize,
    pub toolbar_color_rows: usize,
    pub toolbar_y_offset: f32,
    /// Inline HSV color picker popover (live-previews on selected slot; Save persists, Cancel rolls back).
    pub color_picker_open: bool,
    pub picker_hue: f32,
    pub picker_sat: f32,
    pub picker_val: f32,
    picker_original_color: Option<(bool, usize, [u8; 4])>,
    /// Two-step confirmation guard for resetting custom colors in `:settings`.
    pub reset_colors_armed: bool,
    pub active_stroke: Option<Stroke>,
    pub draft_shape_start: Option<Point>,
    pub draft_shape: Option<Shape>,
    pub selection_start: Option<Point>,
    pub selection_rect: Option<Rect>,
    /// Active selection mode (`Rect` or freeform `Lasso`) when `PenToolKind::Select` is active.
    pub select_mode: SelectMode,
    /// Page-space polygon vertices collected during an active freeform lasso drag.
    pub lasso_points: Vec<Point>,
    pub selected_strokes: Vec<u64>,
    pub selected_shapes: Vec<String>,
    pub selected_fields: Vec<FieldId>,
    pub selected_placed_images: Vec<String>,
    /// True when edge-crop handles are active on a single selected `PlacedImage` (#12).
    pub image_crop_mode: bool,
    /// Fuzzy Recent-Files Switcher & Cross-Document Folder Search modal state (#15).
    pub quick_switcher_open: bool,
    pub quick_switcher_tab: QuickSwitcherTab,
    pub quick_switcher_query: String,
    pub quick_switcher_selected: usize,
    pub quick_switcher_scroll: usize,
    pub quick_switcher_files: Vec<QuickSwitcherFileItem>,
    pub folder_search_hits: Vec<FolderSearchHit>,
    pub folder_search_in_progress: bool,
    pub folder_search_seq: u64,
    /// Vector Signature Pad modal & armed signature state (#20).
    pub signature_pad_open: bool,
    pub signature_pad_strokes: Vec<Stroke>,
    pub signature_pad_active_stroke: Option<Stroke>,
    pub signature_pad_color: [u8; 4],
    pub signature_pad_name: String,
    pub signature_pad_name_focused: bool,
    pub active_signature: Option<SavedSignature>,
    /// Active interactive scale / rotate handle drag on selected strokes & shapes.
    pub active_transform: Option<SelectionTransformState>,
    /// Internal vector clipboard for selected strokes/shapes (persists across pages & tabs).
    pub object_clipboard: Option<ObjectClipboard>,
    /// Active stroke style for Pen, Highlighter, and Shapes (`Solid`, `Dashed`, `Dotted`, `Calligraphy`).
    pub active_stroke_style: StrokeStyle,
    /// Whether newly drawn shapes include translucent fill (and batch-toggle target for selected shapes).
    pub shape_filled: bool,
    /// Synced from `AppConfig::stylus_gestures` (scratch-out erase & hold-to-snap).
    pub stylus_gestures: bool,
    /// Anchor position for event-driven 450 ms hold-to-snap shape detection.
    pub hold_snap_anchor: Option<Point>,
    pub hold_snap_triggered: bool,
    /// Running smoothed point for live Pen & Highlighter stabilizer.
    stabilizer_pos: Option<Point>,
    /// Interactive Pressure Curve modal popup state (opened from `:settings`).
    pub pressure_curve_open: bool,
    pub pressure_curve_dragging: Option<usize>,
    /// Interactive editor-only Geometry Tool overlay (Ruler / Set Square / Protractor; never exported).
    pub geometry_tool: Option<GeometryToolState>,
    dragging_geometry: Option<GeometryDragKind>,
    geometry_snap_lock: Option<GeometrySnapLock>,
    pub geometry_snap_readout: Option<String>,
    /// Ephemeral Laser Pointer trails rendered in dynamic overlays only (2s idle fade, never saved/exported).
    pub laser_trails: Vec<LaserTrail>,
    pub laser_drawing: bool,
    pub laser_fade_alpha: f32,
    pub laser_last_activity: Option<Instant>,
    drag_move_anchor: Option<Point>,
    drag_move_total: Point,
    eraser_session_active: bool,

    // Margin / manual crop drag handle state
    dragging_margin: Option<MarginDragState>,
    /// Inline Restore-vs-Expand choice popover shown after releasing an outward drag on a cropped edge:
    /// `(page_index, edge, outward_delta_pt)`.
    pub pending_crop_choice: Option<(usize, MarginEdge, f32)>,
    /// Multi-Layer Annotations floating panel state.
    pub layers_panel_open: bool,
    pub renaming_layer_id: Option<u32>,
    pub renaming_layer_text: String,
    /// Inter-page click-to-insert note page state (`Some(after_page_idx)` when waiting for first typed char).
    pub pending_gap_insert_after: Option<usize>,

    // Focused text-field move & corner resize drag state (top-left or bottom-right)
    dragging_field_move: Option<(FieldId, Rect, Point)>,
    dragging_field_resize: Option<(FieldId, Rect, FieldType, bool, Point)>,

    // Hover state
    pub hover_page_index: usize,
    pub hover_page_pos: Option<Point>,
    pub hover_screen_pos: Option<Point>,
    last_hover_sig: (usize, u8, Option<usize>),
    pub stylus_eraser_active: bool,
    /// True while stylus primary barrel button or Pan tool camera-drag is active.
    pub pan_grab_active: bool,
    /// True if `Ctrl` was held when starting or finishing the current Pen stroke (triggers shape recognition).
    pub shape_snap_active: bool,
    /// True when in Text-Box Normal mode (inside a focused text box, distinct from Document Normal mode).
    pub text_box_normal: bool,
    text_op: Option<char>,
    text_op_count: Option<usize>,
    text_motion_chord: Option<char>,
    last_char_find: Option<(char, char)>,
    pending_paste_before: bool,
    pending_paste_count: usize,
    /// Last repeatable edit in Text-Box Normal mode (replayed by `.`).
    pub last_text_edit: Option<LastTextEdit>,
    /// Active Insert/Change edit being recorded so pressing `Esc` captures typed text for `.`.
    recording_text_edit: Option<(LastTextEdit, usize, String)>,
    /// Vim Jump List (`Ctrl+O` backward / `Ctrl+I` forward).
    pub jump_list: Vec<JumpEntry>,
    pub jump_cursor: usize,
}

impl AppController {
    pub fn new(config: &AppConfig) -> Self {
        let initial_mode = if config.vim_mode {
            AppMode::Normal
        } else {
            AppMode::Pen
        };
        let initial_tool = if config.vim_mode {
            PenToolKind::Pen
        } else {
            PenToolKind::Cursor
        };
        Self {
            mode: initial_mode,
            page_index: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            focused_field: None,
            insert_cursor: 0,
            insert_selection_anchor: None,
            visual_linewise: false,
            insert_text_dragging: false,
            insert_original_value: None,
            pending_count: None,
            pending_chord: None,
            hint_mode: false,
            hint_buffer: String::new(),
            hint_labels: Vec::new(),
            search_input_active: false,
            search_query: String::new(),
            search_hits: Vec::new(),
            search_hit_idx: 0,
            command_buffer: String::new(),
            command_suggest_selected: 0,
            status_toast: None,
            scan_status: "Scanning...".to_string(),
            copen_open: false,
            copen_selected: 0,
            settings_open: false,
            settings_selected: 0,
            help_open: false,
            help_scroll: 0,
            toc_open: false,
            toc_scroll: 0,
            marks: Vec::new(),
            pages_open: false,
            pages_selected: 0,
            stamps_open: false,
            stamps_selected: 0,
            active_stamp: None,
            stamp_editor_open: false,
            stamp_editor_index: None,
            stamp_editor_name: String::new(),
            stamp_editor_icon: StampIcon::Star,
            close_confirm_open: false,
            close_confirm_selected: 0,
            bookmark_editor_open: false,
            bookmark_editor_index: None,
            bookmark_editor_name: String::new(),
            right_panel_folded: !config.show_right_bar,
            right_panel_width: 228.0,
            right_panel_popped_out: false,
            right_panel_float_size: (248.0, 560.0),
            right_section_weights: [0.11, 0.22, 0.12, 0.12, 0.11, 0.16, 0.16],
            pages_scroll: 0,
            default_font_family: config.default_font_family.clone(),
            default_font_size_pt: config.default_font_size_pt.clamp(6.0, 72.0),
            snip_start: None,
            snip_draft_rect: None,
            pending_snip: None,
            draft_field_start: None,
            draft_field_rect: None,
            revert_save_armed: false,
            revert_orig_armed: false,
            pending_ctrl_w: false,
            vim_mode: config.vim_mode,
            invert_paper: config.invert_paper,
            pinned_popover_field: None,
            text_selection: None,
            text_selection_dragging: false,
            ime_preedit: None,
            pen_tool: initial_tool,
            prev_non_eraser_tool: initial_tool,
            pen_color_idx: 0,
            pen_width_idx: 1,
            hl_color_idx: 0,
            hl_width_idx: 1,
            eraser_radius_idx: 1,
            pen_width_override: None,
            hl_width_override: None,
            eraser_radius_override: None,
            toolbar_folded: false,
            toolbar_cols: (config.toolbar_default_cols as usize).clamp(3, 9),
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            color_picker_open: false,
            picker_hue: 0.0,
            picker_sat: 0.0,
            picker_val: 0.12,
            picker_original_color: None,
            reset_colors_armed: false,
            active_stroke: None,
            draft_shape_start: None,
            draft_shape: None,
            selection_start: None,
            selection_rect: None,
            select_mode: SelectMode::Rect,
            lasso_points: Vec::new(),
            selected_strokes: Vec::new(),
            selected_shapes: Vec::new(),
            selected_fields: Vec::new(),
            selected_placed_images: Vec::new(),
            image_crop_mode: false,
            quick_switcher_open: false,
            quick_switcher_tab: QuickSwitcherTab::Files,
            quick_switcher_query: String::new(),
            quick_switcher_selected: 0,
            quick_switcher_scroll: 0,
            quick_switcher_files: Vec::new(),
            folder_search_hits: Vec::new(),
            folder_search_in_progress: false,
            folder_search_seq: 0,
            signature_pad_open: false,
            signature_pad_strokes: Vec::new(),
            signature_pad_active_stroke: None,
            signature_pad_color: [20, 22, 26, 255],
            signature_pad_name: String::new(),
            signature_pad_name_focused: false,
            active_signature: None,
            active_transform: None,
            object_clipboard: None,
            active_stroke_style: StrokeStyle::Solid,
            shape_filled: false,
            stylus_gestures: config.stylus_gestures,
            hold_snap_anchor: None,
            hold_snap_triggered: false,
            stabilizer_pos: None,
            pressure_curve_open: false,
            pressure_curve_dragging: None,
            geometry_tool: None,
            dragging_geometry: None,
            geometry_snap_lock: None,
            geometry_snap_readout: None,
            laser_trails: Vec::new(),
            laser_drawing: false,
            laser_fade_alpha: 1.0,
            laser_last_activity: None,
            drag_move_anchor: None,
            drag_move_total: Point::new(0.0, 0.0),
            eraser_session_active: false,
            dragging_margin: None,
            pending_crop_choice: None,
            layers_panel_open: false,
            renaming_layer_id: None,
            renaming_layer_text: String::new(),
            pending_gap_insert_after: None,
            dragging_field_move: None,
            dragging_field_resize: None,
            hover_page_index: 0,
            hover_page_pos: None,
            hover_screen_pos: None,
            last_hover_sig: (usize::MAX, 0, None),
            stylus_eraser_active: false,
            pan_grab_active: false,
            shape_snap_active: false,
            text_box_normal: false,
            text_op: None,
            text_op_count: None,
            text_motion_chord: None,
            last_char_find: None,
            pending_paste_before: false,
            pending_paste_count: 1,
            last_text_edit: None,
            recording_text_edit: None,
            jump_list: Vec::new(),
            jump_cursor: 0,
        }
    }

    /// Pushes the current `(page_index, pan_x, pan_y, zoom)` onto the Vim Jump List (`Ctrl+O`/`Ctrl+I`).
    pub fn push_jump(&mut self) {
        let entry = JumpEntry {
            page_index: self.page_index,
            pan_x: self.pan_x,
            pan_y: self.pan_y,
            zoom: self.zoom,
        };
        if self.jump_cursor < self.jump_list.len() {
            self.jump_list.truncate(self.jump_cursor);
        }
        if let Some(last) = self.jump_list.last() {
            if last.page_index == entry.page_index && (last.pan_y - entry.pan_y).abs() < 24.0 {
                self.jump_cursor = self.jump_list.len();
                return;
            }
        }
        self.jump_list.push(entry);
        if self.jump_list.len() > 64 {
            let excess = self.jump_list.len() - 64;
            self.jump_list.drain(0..excess);
        }
        self.jump_cursor = self.jump_list.len();
    }

    /// Vim `Ctrl+O`: jumps backward in the Jump List. Returns `true` if a jump occurred.
    pub fn jump_back(&mut self, doc: &Document) -> bool {
        if self.jump_cursor == 0 || self.jump_list.is_empty() {
            return false;
        }
        let cur = JumpEntry {
            page_index: self.page_index,
            pan_x: self.pan_x,
            pan_y: self.pan_y,
            zoom: self.zoom,
        };
        if self.jump_cursor == self.jump_list.len() {
            // Remember current spot so `Ctrl+I` can return here!
            let same_as_tail = self.jump_list.last().is_some_and(|l| {
                l.page_index == cur.page_index && (l.pan_y - cur.pan_y).abs() < 24.0
            });
            if !same_as_tail {
                self.jump_list.push(cur);
            }
        }
        self.jump_cursor = self.jump_cursor.saturating_sub(1);
        if let Some(&target) = self.jump_list.get(self.jump_cursor) {
            let max_p = doc.page_count().saturating_sub(1);
            self.page_index = target.page_index.min(max_p);
            self.pan_x = target.pan_x;
            self.pan_y = target.pan_y;
            self.zoom = target.zoom.clamp(0.25, 6.0);
            self.set_toast(format!("Jump back -> page {}", self.page_index + 1));
            return true;
        }
        false
    }

    /// Vim `Ctrl+I`: jumps forward in the Jump List. Returns `true` if a jump occurred.
    pub fn jump_forward(&mut self, doc: &Document) -> bool {
        if self.jump_cursor + 1 >= self.jump_list.len() {
            return false;
        }
        self.jump_cursor += 1;
        if let Some(&target) = self.jump_list.get(self.jump_cursor) {
            let max_p = doc.page_count().saturating_sub(1);
            self.page_index = target.page_index.min(max_p);
            self.pan_x = target.pan_x;
            self.pan_y = target.pan_y;
            self.zoom = target.zoom.clamp(0.25, 6.0);
            self.set_toast(format!("Jump forward -> page {}", self.page_index + 1));
            return true;
        }
        false
    }

    /// Navigates to an interactive PDF link target, recording the current spot in the Jump List.
    pub fn activate_pdf_link(
        &mut self,
        doc: &Document,
        target: &crate::model::PdfLinkTarget,
    ) -> AppCommand {
        match target {
            crate::model::PdfLinkTarget::InternalPage { page_index, y_pt } => {
                // Map original PDF page index -> current document page index (accounting for inserted pages!)
                let doc_page_idx = doc
                    .pages
                    .iter()
                    .position(|p| {
                        matches!(
                            p.kind,
                            crate::model::PageKind::Original { orig_page_index }
                            if orig_page_index == *page_index
                        )
                    })
                    .unwrap_or((*page_index).min(doc.page_count().saturating_sub(1)));
                self.push_jump();
                self.page_index = doc_page_idx;
                self.focused_field = None;
                self.set_toast(format!("Link -> page {}", doc_page_idx + 1));
                AppCommand::JumpToPageY {
                    page_index: doc_page_idx,
                    y_pt: *y_pt,
                }
            }
            crate::model::PdfLinkTarget::ExternalUri(uri) => {
                self.set_toast(format!("Opening {uri}"));
                AppCommand::OpenExternalUri { uri: uri.clone() }
            }
        }
    }

    /// Returns the effective active pen tool, honoring stylus eraser end / barrel button.
    pub fn effective_pen_tool(&self) -> PenToolKind {
        if self.stylus_eraser_active {
            PenToolKind::Eraser
        } else {
            self.pen_tool
        }
    }

    pub fn active_pen_color(&self, config: &AppConfig) -> [u8; 4] {
        config
            .pen_colors
            .get(self.pen_color_idx)
            .copied()
            .unwrap_or([20, 24, 34, 255])
    }

    pub fn active_pen_width(&self, config: &AppConfig) -> f32 {
        self.pen_width_override.unwrap_or_else(|| {
            config
                .pen_widths
                .get(self.pen_width_idx)
                .copied()
                .unwrap_or(2.5)
        })
    }

    pub fn active_hl_color(&self, config: &AppConfig) -> [u8; 4] {
        config
            .highlighter_colors
            .get(self.hl_color_idx)
            .copied()
            .unwrap_or([255, 232, 72, 110])
    }

    pub fn active_hl_width(&self, config: &AppConfig) -> f32 {
        self.hl_width_override.unwrap_or_else(|| {
            config
                .highlighter_widths
                .get(self.hl_width_idx)
                .copied()
                .unwrap_or(16.0)
        })
    }

    pub fn active_eraser_radius(&self, config: &AppConfig) -> f32 {
        self.eraser_radius_override.unwrap_or_else(|| {
            config
                .eraser_radii
                .get(self.eraser_radius_idx)
                .copied()
                .unwrap_or(10.0)
        })
    }

    pub fn active_width_range(&self) -> (f32, f32) {
        match self.effective_pen_tool() {
            PenToolKind::Highlighter => (4.0, 36.0),
            PenToolKind::Eraser => (4.0, 40.0),
            _ => (0.5, 14.0),
        }
    }

    pub fn set_active_width_continuous(&mut self, value: f32) {
        let (lo, hi) = self.active_width_range();
        let clamped = (value.clamp(lo, hi) * 10.0).round() / 10.0;
        match self.effective_pen_tool() {
            PenToolKind::Highlighter => self.hl_width_override = Some(clamped),
            PenToolKind::Eraser => self.eraser_radius_override = Some(clamped),
            _ => self.pen_width_override = Some(clamped),
        }
    }

    /// Returns the sorted non-empty `(start_char, end_char)` selection range in the focused Insert field.
    pub fn insert_selection_range(&self) -> Option<(usize, usize)> {
        let a = self.insert_selection_anchor?;
        let b = self.insert_cursor;
        if a == b {
            None
        } else {
            Some((a.min(b), a.max(b)))
        }
    }

    /// Returns ordered `(start_char, end_char)` selection range for rendering/editing in BOTH
    /// Insert mode and Vim text-box Visual mode (charwise inclusive or linewise `V`).
    pub fn active_field_selection_range(&self, doc: &Document) -> Option<(usize, usize)> {
        if self.mode != AppMode::Visual {
            return self.insert_selection_range();
        }
        let fid = self.focused_field.as_ref()?;
        let val = &doc.pages.get(self.page_index)?.find_field(fid)?.value;
        let len = val.chars().count();
        if len == 0 {
            return None;
        }
        let anchor = self
            .insert_selection_anchor
            .unwrap_or(self.insert_cursor)
            .min(len.saturating_sub(1));
        let cursor = self.insert_cursor.min(len.saturating_sub(1));
        let lo = anchor.min(cursor);
        let hi = anchor.max(cursor);
        if self.visual_linewise {
            let chars: Vec<char> = val.chars().collect();
            let mut start = lo;
            while start > 0 && chars[start - 1] != '\n' {
                start -= 1;
            }
            let mut end = hi;
            while end < len && chars[end] != '\n' {
                end += 1;
            }
            if end < len && chars[end] == '\n' {
                end += 1;
            }
            Some((start, end.min(len)))
        } else {
            Some((lo, (hi + 1).min(len)))
        }
    }

    /// Positions the Insert-mode caret at `char_idx` (and starts/extends text selection on click/drag).
    pub fn set_insert_click_pos(&mut self, char_idx: usize, extend: bool) {
        if extend {
            if self.insert_selection_anchor.is_none() {
                self.insert_selection_anchor = Some(self.insert_cursor);
            }
            self.insert_cursor = char_idx;
        } else {
            self.insert_selection_anchor = Some(char_idx);
            self.insert_cursor = char_idx;
        }
        self.insert_text_dragging = true;
    }

    /// Updates Insert-mode drag selection head to `char_idx`.
    pub fn drag_insert_selection_to(&mut self, char_idx: usize) {
        if self.insert_text_dragging {
            if self.insert_selection_anchor.is_none() {
                self.insert_selection_anchor = Some(self.insert_cursor);
            }
            self.insert_cursor = char_idx;
        }
    }

    /// Finishes an Insert-mode mouse/stylus text selection drag.
    pub fn finish_insert_text_drag(&mut self) {
        self.insert_text_dragging = false;
        if self.insert_selection_anchor == Some(self.insert_cursor) {
            self.insert_selection_anchor = None;
        }
    }

    /// Deletes the currently selected char range inside the focused Insert field. Returns true if anything was deleted.
    fn delete_insert_selection(&mut self, doc: &mut Document, fid: &FieldId) -> bool {
        let Some((lo, hi)) = self.insert_selection_range() else {
            self.insert_selection_anchor = None;
            return false;
        };
        let mut deleted = false;
        if let Some(page) = doc.pages.get_mut(self.page_index) {
            if let Some(f) = page.find_field_mut(fid) {
                let (b0, lo_c) = char_to_byte_and_clamped(&f.value, lo);
                let (b1, hi_c) = char_to_byte_and_clamped(&f.value, hi);
                if lo_c < hi_c && b0 < b1 {
                    f.value.drain(b0..b1);
                    f.user_modified = true;
                    self.insert_cursor = lo_c;
                    deleted = true;
                }
            }
            if deleted {
                if page.is_dynamic_note {
                    page.sync_dynamic_note_layout();
                }
                doc.dirty = true;
                doc.bump_revision();
            }
        }
        self.insert_selection_anchor = None;
        deleted
    }

    /// Returns the currently selected substring of `fid` in Insert mode, or its full value if non-empty.
    pub fn focused_field_copy_text(&self, doc: &Document) -> Option<String> {
        let fid = self.focused_field.as_ref()?;
        let f = doc.pages.get(self.page_index)?.find_field(fid)?;
        if f.value.is_empty() {
            return None;
        }
        if let Some((lo, hi)) = self.insert_selection_range() {
            let sub: String = f.value.chars().skip(lo).take(hi.saturating_sub(lo)).collect();
            if !sub.is_empty() {
                return Some(sub);
            }
        }
        Some(f.value.clone())
    }

    /// Cuts the currently selected substring (or entire value) of the focused field in Insert mode.
    pub fn cut_focused_field_selection(&mut self, doc: &mut Document) -> Option<String> {
        let fid = self.focused_field.clone()?;
        let copied = self.focused_field_copy_text(doc)?;
        if self.insert_selection_range().is_some() {
            self.delete_insert_selection(doc, &fid);
        } else if let Some(f) = doc
            .pages
            .get_mut(self.page_index)
            .and_then(|p| p.find_field_mut(&fid))
        {
            f.value.clear();
            f.user_modified = true;
            self.insert_cursor = 0;
            doc.dirty = true;
            doc.bump_revision();
        }
        self.set_toast(format!("Cut {} chars to clipboard", copied.chars().count()));
        Some(copied)
    }

    /// Directly highlights `rects` on `page_index` using the user's last-selected highlighter color
    /// as a single undoable action.
    pub fn highlight_rects(
        &mut self,
        doc: &mut Document,
        config: &AppConfig,
        page_index: usize,
        rects: &[Rect],
    ) -> bool {
        if rects.is_empty() || page_index >= doc.pages.len() {
            return false;
        }
        let color = self.active_hl_color(config);
        let mut actions = Vec::with_capacity(rects.len());
        for r in rects {
            if r.w < 1.0 || r.h < 1.0 {
                continue;
            }
            let id = doc.alloc_id();
            let mid_y = r.y + r.h * 0.5;
            let width = r.h.clamp(8.0, 48.0);
            let stroke = Stroke {
                id,
                page_index,
                tool: StrokeTool::Highlighter,
                style: StrokeStyle::Solid,
                color,
                base_width: width,
                points: vec![
                    StrokePoint::new(r.x, mid_y, 1.0, 0.0, 0.0),
                    StrokePoint::new(r.right(), mid_y, 1.0, 0.0, 0.0),
                ],
                layer_id: doc.active_layer_id,
            };
            actions.push(UndoAction::AddStroke { page_index, stroke });
        }
        if actions.is_empty() {
            return false;
        }
        if actions.len() == 1 {
            doc.execute(actions.pop().unwrap());
        } else {
            doc.execute(UndoAction::Batch(actions));
        }
        self.set_toast("Highlighted with active highlighter color");
        true
    }

    /// Highlights the active PDF/OCR text selection using the last-selected highlighter color.
    pub fn highlight_active_text_selection(
        &mut self,
        doc: &mut Document,
        config: &AppConfig,
    ) -> bool {
        let Some(sel) = self.text_selection.clone() else {
            return false;
        };
        if sel.rects.is_empty() {
            return false;
        }
        let ok = self.highlight_rects(doc, config, sel.page_index, &sel.rects);
        if ok {
            self.text_selection = None;
        }
        ok
    }

    /// Opens `:` command mode pre-filled with `:ask <page> ...` referencing `snippet`.
    pub fn prepare_ask_ai_for_snippet(&mut self, page_index: usize, snippet: &str) {
        let clean: String = snippet
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(120)
            .collect();
        self.mode = AppMode::Command;
        self.command_suggest_selected = 0;
        self.command_buffer = if clean.is_empty() {
            format!("ask {} ", page_index + 1)
        } else {
            format!("ask {} Explain \"{}\" ", page_index + 1, clean)
        };
        self.set_toast("Press Enter to run :ask or edit prompt");
    }

    pub fn open_color_picker(&mut self, config: &AppConfig) {
        let is_hl = self.pen_tool == PenToolKind::Highlighter;
        let (slot_idx, cur) = if is_hl {
            (self.hl_color_idx, self.active_hl_color(config))
        } else {
            (self.pen_color_idx, self.active_pen_color(config))
        };
        let (h, s, v) = rgb_to_hsv(cur[0], cur[1], cur[2]);
        self.picker_hue = h;
        self.picker_sat = s;
        self.picker_val = v;
        if !self.color_picker_open {
            self.picker_original_color = Some((is_hl, slot_idx, cur));
        }
        self.color_picker_open = true;
    }

    /// Permanently keeps the previewed HSV color and saves `config.toml`.
    pub fn commit_color_picker(&mut self, config: &AppConfig) {
        self.picker_original_color = None;
        self.color_picker_open = false;
        let _ = config.save_default();
        self.set_toast("Saved custom color to config");
    }

    /// Cancels the HSV color picker and rolls back the live-previewed color slot to its original value.
    pub fn cancel_color_picker(&mut self, config: &mut AppConfig) {
        if let Some((is_hl, slot_idx, orig)) = self.picker_original_color.take() {
            if is_hl {
                if let Some(slot) = config.highlighter_colors.get_mut(slot_idx) {
                    *slot = orig;
                }
            } else if let Some(slot) = config.pen_colors.get_mut(slot_idx) {
                *slot = orig;
            }
        }
        self.color_picker_open = false;
    }

    /// Replaces the currently selected color slot in `config` with the HSV color and returns it.
    pub fn apply_picker_hsv(
        &mut self,
        config: &mut AppConfig,
        h: f32,
        s: f32,
        v: f32,
    ) -> [u8; 4] {
        self.picker_hue = h.clamp(0.0, 360.0);
        self.picker_sat = s.clamp(0.0, 1.0);
        self.picker_val = v.clamp(0.0, 1.0);
        let (r, g, b) = hsv_to_rgb(self.picker_hue, self.picker_sat, self.picker_val);
        match self.pen_tool {
            PenToolKind::Highlighter => {
                let col = [r, g, b, 110];
                if let Some(slot) = config.highlighter_colors.get_mut(self.hl_color_idx) {
                    *slot = col;
                }
                col
            }
            _ => {
                let col = [r, g, b, 255];
                if let Some(slot) = config.pen_colors.get_mut(self.pen_color_idx) {
                    *slot = col;
                }
                col
            }
        }
    }

    pub fn active_margin_drag(&self) -> Option<(usize, MarginEdge)> {
        self.dragging_margin.map(|st| (st.page_index, st.edge))
    }

    /// Pending outward drag preview on an already-cropped edge `(page_index, edge_code, delta_pt)`.
    pub fn pending_crop_outward_preview(&self) -> Option<(usize, u8, f32)> {
        self.dragging_margin.and_then(|st| {
            (st.pending_outward_delta > 0.5)
                .then_some((st.page_index, edge_to_u8(st.edge), st.pending_outward_delta))
        })
    }

    /// Pending Restore-vs-Expand choice popover `(page_index, edge_code, delta_pt)`.
    pub fn crop_choice_popover_state(&self) -> Option<(usize, u8, f32)> {
        self.pending_crop_choice
            .map(|(pidx, edge, delta)| (pidx, edge_to_u8(edge), delta))
    }

    /// Returns true while dragging a page margin edge.
    pub fn is_dragging_margin(&self) -> bool {
        self.dragging_margin.is_some()
    }

    /// Starts a screen-space margin/crop edge drag locked to `page_index` so dragging upward across
    /// a page above NEVER loses its page lock or feedback-loops!
    pub fn begin_margin_drag_screen(
        &mut self,
        doc: &mut Document,
        config: &AppConfig,
        page_index: usize,
        edge: MarginEdge,
        screen_pt: Point,
    ) -> bool {
        self.unfocus_text_field(doc);
        self.pending_gap_insert_after = None;
        self.pending_crop_choice = None;
        if let Some(pg) = doc.pages.get_mut(page_index) {
            let orig_guide = pg.margin_guide;
            if pg.margins == MarginExpansion::ZERO && pg.margin_guide == PageGuide::Blank {
                pg.margin_guide = config.default_margin_guide;
            }
            self.page_index = page_index;
            self.dragging_margin = Some(MarginDragState {
                page_index,
                edge,
                orig_margins: pg.margins,
                orig_crop: pg.crop,
                orig_guide,
                start_pt: screen_pt,
                is_screen_space: true,
                pending_outward_delta: 0.0,
            });
            true
        } else {
            false
        }
    }

    /// Updates a screen-space margin/crop edge drag using pure screen-pixel deltas (`delta / zoom`):
    /// - Dragging inward shrinks `margins.<edge>` to `0`, then smoothly increases `crop.<edge>`.
    /// - Dragging an already-cropped edge (`crop > 0.5 && margins == 0`) outward previews the
    ///   outward delta and opens the `Restore PDF` vs `Expand` choice popover on release.
    /// - Dragging an uncropped edge outward expands `margins.<edge>` immediately (zero popup!).
    pub fn update_margin_drag_screen(&mut self, doc: &mut Document, screen_pt: Point) -> bool {
        let Some(mut st) = self.dragging_margin else {
            return false;
        };
        if !st.is_screen_space {
            return false;
        }
        let z = self.zoom.max(0.25);
        let dx_pt = (screen_pt.x - st.start_pt.x) / z;
        let dy_pt = (screen_pt.y - st.start_pt.y) / z;
        let outward_delta = match st.edge {
            MarginEdge::Left => -dx_pt,
            MarginEdge::Right => dx_pt,
            MarginEdge::Top => -dy_pt,
            MarginEdge::Bottom => dy_pt,
        };
        if let Some(pg) = doc.pages.get_mut(st.page_index) {
            let prev_top_offset = pg.margins.top - pg.crop.top;
            let (orig_m_edge, orig_c_edge) = match st.edge {
                MarginEdge::Left => (st.orig_margins.left, st.orig_crop.left),
                MarginEdge::Right => (st.orig_margins.right, st.orig_crop.right),
                MarginEdge::Top => (st.orig_margins.top, st.orig_crop.top),
                MarginEdge::Bottom => (st.orig_margins.bottom, st.orig_crop.bottom),
            };
            let mut m = st.orig_margins;
            let mut c = st.orig_crop;
            if orig_c_edge > 0.5 && orig_m_edge <= 0.5 && outward_delta > 0.0 {
                st.pending_outward_delta = outward_delta;
            } else {
                st.pending_outward_delta = 0.0;
                let net = orig_m_edge + outward_delta;
                if net >= 0.0 {
                    match st.edge {
                        MarginEdge::Left => m.left = net,
                        MarginEdge::Right => m.right = net,
                        MarginEdge::Top => m.top = net,
                        MarginEdge::Bottom => m.bottom = net,
                    }
                } else {
                    let extra_crop = -net;
                    match st.edge {
                        MarginEdge::Left => {
                            m.left = 0.0;
                            c.left = orig_c_edge + extra_crop;
                        }
                        MarginEdge::Right => {
                            m.right = 0.0;
                            c.right = orig_c_edge + extra_crop;
                        }
                        MarginEdge::Top => {
                            m.top = 0.0;
                            c.top = orig_c_edge + extra_crop;
                        }
                        MarginEdge::Bottom => {
                            m.bottom = 0.0;
                            c.bottom = orig_c_edge + extra_crop;
                        }
                    }
                    c.clamp_for_base(pg.effective_base_width(), pg.effective_base_height());
                }
            }
            pg.margins = m;
            pg.crop = c;
            if st.edge == MarginEdge::Top {
                let new_top_offset = pg.margins.top - pg.crop.top;
                let d_top = new_top_offset - prev_top_offset;
                if d_top.abs() > 1e-4 {
                    self.pan_y -= d_top * z;
                }
            }
            if pg.is_dynamic_note {
                pg.sync_dynamic_note_layout();
            }
            self.dragging_margin = Some(st);
            doc.bump_revision();
            return true;
        }
        false
    }

    /// Commits a choice from the cropped-edge Restore-vs-Expand popover as ONE undoable step.
    pub fn apply_crop_choice(
        &mut self,
        doc: &mut Document,
        choice: crate::render::CropChoiceHit,
    ) -> bool {
        let Some((pidx, edge, delta)) = self.pending_crop_choice.take() else {
            return false;
        };
        if choice == crate::render::CropChoiceHit::Cancel {
            return true;
        }
        let Some(pg) = doc.pages.get(pidx) else {
            return false;
        };
        let old_margins = pg.margins;
        let old_crop = pg.crop;
        let old_guide = pg.margin_guide;
        let mut new_margins = old_margins;
        let mut new_crop = old_crop;
        let mut new_guide = old_guide;
        let z = self.zoom.max(0.25);

        match choice {
            crate::render::CropChoiceHit::RestorePdf => {
                match edge {
                    MarginEdge::Left => {
                        let rem = old_crop.left - delta;
                        if rem >= 0.0 {
                            new_crop.left = rem;
                        } else {
                            new_crop.left = 0.0;
                            new_margins.left = -rem;
                        }
                    }
                    MarginEdge::Right => {
                        let rem = old_crop.right - delta;
                        if rem >= 0.0 {
                            new_crop.right = rem;
                        } else {
                            new_crop.right = 0.0;
                            new_margins.right = -rem;
                        }
                    }
                    MarginEdge::Top => {
                        let rem = old_crop.top - delta;
                        if rem >= 0.0 {
                            new_crop.top = rem;
                        } else {
                            new_crop.top = 0.0;
                            new_margins.top = -rem;
                        }
                    }
                    MarginEdge::Bottom => {
                        let rem = old_crop.bottom - delta;
                        if rem >= 0.0 {
                            new_crop.bottom = rem;
                        } else {
                            new_crop.bottom = 0.0;
                            new_margins.bottom = -rem;
                        }
                    }
                }
                self.set_toast("Restored cropped PDF region");
            }
            crate::render::CropChoiceHit::ExpandGuide(g) => {
                match edge {
                    MarginEdge::Left => new_margins.left += delta,
                    MarginEdge::Right => new_margins.right += delta,
                    MarginEdge::Top => new_margins.top += delta,
                    MarginEdge::Bottom => new_margins.bottom += delta,
                }
                new_guide = g;
                self.set_toast(format!("Expanded cropped edge ({})", g.label()));
            }
            crate::render::CropChoiceHit::Cancel => return true,
        }

        if edge == MarginEdge::Top {
            let old_off = old_margins.top - old_crop.top;
            let new_off = new_margins.top - new_crop.top;
            self.pan_y -= (new_off - old_off) * z;
        }
        doc.execute(UndoAction::SetPageMarginsAndCrop {
            page_index: pidx,
            old_margins,
            new_margins,
            old_crop,
            new_crop,
            old_guide,
            new_guide,
        });
        true
    }

    pub fn cancel_crop_choice(&mut self) -> bool {
        self.pending_crop_choice.take().is_some()
    }

    /// Handles a click on the floating `LAYERS` panel cleanly with undoable layer operations.
    pub fn handle_layers_panel_hit(
        &mut self,
        doc: &mut Document,
        hit: crate::render::LayersPanelHit,
    ) -> AppCommand {
        use crate::render::LayersPanelHit;
        match hit {
            LayersPanelHit::Close => {
                self.layers_panel_open = false;
                self.renaming_layer_id = None;
                self.renaming_layer_text.clear();
            }
            LayersPanelHit::AddLayer => {
                let id = doc.add_layer(String::new());
                let name = doc
                    .layer_by_id(id)
                    .map(|l| l.name.clone())
                    .unwrap_or_else(|| format!("Layer {id}"));
                self.set_toast(format!("Added layer '{name}'"));
            }
            LayersPanelHit::SelectLayer(id) => {
                if doc.set_active_layer(id) {
                    let name = doc.active_layer().name.clone();
                    self.set_toast(format!("Active layer: {name}"));
                }
            }
            LayersPanelHit::ToggleVisible(id) => {
                doc.toggle_layer_visible(id);
                if let Some(l) = doc.layer_by_id(id) {
                    self.set_toast(format!(
                        "Layer '{}': {}",
                        l.name,
                        if l.visible { "Visible" } else { "Hidden" }
                    ));
                }
            }
            LayersPanelHit::ToggleLocked(id) => {
                doc.toggle_layer_locked(id);
                if let Some(l) = doc.layer_by_id(id) {
                    self.set_toast(format!(
                        "Layer '{}': {}",
                        l.name,
                        if l.locked { "Locked" } else { "Unlocked" }
                    ));
                }
            }
            LayersPanelHit::ToggleExport(id) => {
                doc.toggle_layer_export(id);
                if let Some(l) = doc.layer_by_id(id) {
                    self.set_toast(format!(
                        "Layer '{}': {}",
                        l.name,
                        if l.export { "Included in export" } else { "Excluded from export" }
                    ));
                }
            }
            LayersPanelHit::RenameLayer(id) => {
                if let Some(l) = doc.layer_by_id(id) {
                    self.renaming_layer_id = Some(id);
                    self.renaming_layer_text = l.name.clone();
                }
            }
            LayersPanelHit::DeleteLayer(id) => match doc.delete_layer(id) {
                Ok(()) => self.set_toast("Deleted layer (Ctrl+Z to undo)"),
                Err(e) => self.set_toast(e),
            },
        }
        AppCommand::Redraw
    }

    /// Checks whether the active annotation layer can be drawn/edited on; sets a clear toast if blocked.
    fn check_active_layer_editable(&mut self, doc: &Document) -> bool {
        let layer = doc.active_layer();
        if !layer.visible {
            self.set_toast(format!("Layer '{}' is hidden — unhide or switch layer", layer.name));
            return false;
        }
        if layer.locked {
            self.set_toast(format!("Layer '{}' is locked — unlock or switch layer", layer.name));
            return false;
        }
        true
    }

    /// Commits a pending inter-page click-to-insert note page by inserting a compact (~1 line tall)
    /// Obsidian-style Markdown note page right after `after_idx` that grows dynamically as you type
    /// and expands its note box alongside any manual margin drag.
    pub fn materialize_gap_note_page(
        &mut self,
        doc: &mut Document,
        config: &AppConfig,
        after_idx: usize,
    ) -> Option<FieldId> {
        let prev_pg = doc.pages.get(after_idx)?;
        let pw = prev_pg.effective_base_width();
        let new_idx = (after_idx + 1).min(doc.pages.len());
        let blank_page = PageState::new_dynamic_note(pw, config.default_margin_guide);
        let note_rect = blank_page.dynamic_note_field_rect();
        let mut note_field = FillableField::new(
            new_idx,
            note_rect,
            FieldType::MultiLineText,
            FieldSource::Manual,
        );
        let mut fh = crate::model::FontHint::new(
            crate::model::FontFamilyHint::Sans,
            self.default_font_size_pt.clamp(11.0, 24.0).max(12.5),
            None,
        );
        if let Some(fam) = self.default_font_family.as_deref().filter(|s| !s.is_empty()) {
            match fam {
                "Sans" => fh.family = crate::model::FontFamilyHint::Sans,
                "Serif" => fh.family = crate::model::FontFamilyHint::Serif,
                "Monospace" => fh.family = crate::model::FontFamilyHint::Monospace,
                other => {
                    fh.family = crate::model::FontFamilyHint::from_pdf_font_name(other);
                    fh.custom_family = Some(other.to_string());
                }
            }
        }
        note_field.font_hint = Some(fh);
        let fid = note_field.id.clone();

        doc.execute(UndoAction::Batch(vec![
            UndoAction::InsertBlankPage {
                page_index: new_idx,
                page: blank_page,
            },
            UndoAction::AddField {
                page_index: new_idx,
                field: note_field,
            },
        ]));
        self.pending_gap_insert_after = None;
        self.page_index = new_idx;
        self.pen_tool = PenToolKind::Cursor;
        self.focused_field = Some(fid.clone());
        self.text_box_normal = false;
        let _ = self.enter_insert_mode(doc, true, false);
        self.set_toast(format!("Inserted note page {}", new_idx + 1));
        Some(fid)
    }

    pub fn is_dragging_field(&self) -> bool {
        self.dragging_field_move.is_some() || self.dragging_field_resize.is_some()
    }

    pub fn is_erasing(&self) -> bool {
        self.eraser_session_active
    }

    /// Soft-deletes the currently focused field (undoable via `Ctrl+Z`) and clears focus.
    pub fn delete_focused_field(&mut self, doc: &mut Document) -> bool {
        let Some(fid) = self.focused_field.clone() else {
            return false;
        };
        let exists = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(&fid))
            .map(|f| (f.deleted, f.layer_id));
        let Some((old_deleted, layer_id)) = exists else {
            return false;
        };
        if !doc.is_layer_editable(layer_id) {
            self.set_toast("Cannot delete field on hidden or locked layer");
            return false;
        }
        if self.mode == AppMode::Insert {
            self.commit_insert_undo(doc);
            self.exit_to_idle();
        }
        doc.execute(UndoAction::DeleteField {
            page_index: self.page_index,
            field_id: fid,
            old_deleted,
        });
        self.focused_field = None;
        self.pinned_popover_field = None;
        self.insert_selection_anchor = None;
        self.insert_text_dragging = false;
        self.set_toast("Deleted text field (Ctrl+Z to undo)");
        true
    }

    pub fn set_page_margin_guide(&mut self, doc: &mut Document, page_idx: usize, guide: PageGuide) {
        if let Some(pg) = doc.pages.get_mut(page_idx) {
            pg.margin_guide = guide;
            doc.dirty = true;
            doc.bump_revision();
            self.set_toast(format!("Margin guide: {}", margin_guide_label(guide)));
        }
    }

    pub fn search_rects_on_current_page(&self) -> Vec<Rect> {
        let mut out = Vec::new();
        for h in &self.search_hits {
            if h.page_index == self.page_index {
                if h.rects.is_empty() {
                    out.push(h.rect);
                } else {
                    out.extend_from_slice(&h.rects);
                }
            }
        }
        out
    }

    /// Returns exact character-level `(page_index, rect, is_active)` highlight rects for all
    /// search hits on the specified visible pages (O(visible hits) via binary search).
    pub fn search_matches_for_pages(&self, visible_pages: &[usize]) -> Vec<(usize, Rect, bool)> {
        if self.search_hits.is_empty() || visible_pages.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let active_idx = self.search_hit_idx;
        for &pidx in visible_pages {
            let start = self.search_hits.partition_point(|h| h.page_index < pidx);
            for (idx, h) in self.search_hits[start..].iter().enumerate() {
                if h.page_index != pidx {
                    break;
                }
                let is_active = start + idx == active_idx;
                if h.rects.is_empty() {
                    out.push((pidx, h.rect, is_active));
                } else {
                    for &r in &h.rects {
                        out.push((pidx, r, is_active));
                    }
                }
            }
        }
        out
    }

    /// Returns `(page_index, rect)` of the currently active search match for smooth scrolling.
    pub fn active_search_hit_rect(&self) -> Option<(usize, Rect)> {
        self.search_hits
            .get(self.search_hit_idx)
            .map(|h| (h.page_index, h.rect))
    }

    /// Selects the first search hit on or after the current page (falling back to index 0).
    pub fn pick_nearest_search_hit(&mut self) {
        if self.search_hits.is_empty() {
            self.search_hit_idx = 0;
            return;
        }
        let pos = self
            .search_hits
            .partition_point(|h| h.page_index < self.page_index);
        self.search_hit_idx = if pos < self.search_hits.len() { pos } else { 0 };
    }

    /// Returns a readable context snippet for search hit `idx` (reconstructed on demand if
    /// beyond the eager snippet cache so all 10,000+ matches display snippets cleanly).
    pub fn search_hit_snippet(&self, doc: &Document, idx: usize) -> String {
        let Some(hit) = self.search_hits.get(idx) else {
            return String::new();
        };
        if !hit.snippet.is_empty() {
            return hit.snippet.clone();
        }
        let Some(pg) = doc.pages.get(hit.page_index) else {
            return String::new();
        };
        if let Some(fid) = &hit.field_id {
            if let Some(f) = pg.find_field(fid) {
                if !f.value.is_empty() {
                    return f.value.clone();
                }
                if let Some(lbl) = &f.label {
                    return lbl.clone();
                }
            }
        }
        // Gather nearby OCR words on the same line around hit.rect
        let cy = hit.rect.center().y;
        let tol = (hit.rect.h * 0.75).max(8.0);
        let mut line_words: Vec<&crate::model::OcrWord> = pg
            .ocr_words
            .iter()
            .filter(|w| (w.rect.center().y - cy).abs() <= tol)
            .collect();
        line_words.sort_by(|a, b| a.rect.x.total_cmp(&b.rect.x));
        if line_words.is_empty() {
            return self.search_query.clone();
        }
        let anchor = line_words
            .iter()
            .position(|w| w.rect.right() >= hit.rect.x)
            .unwrap_or(0);
        let lo = anchor.saturating_sub(2);
        let hi = (anchor + 5).min(line_words.len());
        let mut s = String::new();
        for (k, w) in line_words[lo..hi].iter().enumerate() {
            if k > 0 {
                s.push(' ');
            }
            s.push_str(&w.text);
        }
        s
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.status_toast = Some(msg.into());
    }

    pub fn default_idle_mode(&self) -> AppMode {
        if self.vim_mode {
            AppMode::Normal
        } else {
            AppMode::Pen
        }
    }

    pub fn exit_to_idle(&mut self) {
        self.mode = self.default_idle_mode();
        if !self.vim_mode {
            self.pen_tool = PenToolKind::Cursor;
        }
    }

    /// Cleanly commits any active text edit, exits Insert/Visual mode, and unfocuses the text field.
    /// Called whenever the user interacts with the document (margin expansion, clicking away,
    /// drawing, switching tools, etc.) — NOT when using font/color/text-formatting controls.
    pub fn unfocus_text_field(&mut self, doc: &mut Document) {
        if self.mode == AppMode::Insert {
            self.ime_preedit = None;
            self.insert_selection_anchor = None;
            self.insert_text_dragging = false;
            self.commit_insert_undo(doc);
            self.exit_to_idle();
        } else if self.mode == AppMode::Visual {
            self.insert_selection_anchor = None;
            self.insert_text_dragging = false;
            self.exit_to_idle();
        }
        self.text_box_normal = false;
        self.clear_text_vim_pending();
        self.focused_field = None;
        self.pinned_popover_field = None;
    }

    pub fn clear_text_vim_pending(&mut self) {
        self.text_op = None;
        self.text_op_count = None;
        self.text_motion_chord = None;
        self.pending_count = None;
        self.pending_chord = None;
    }

    /// Returns a compact display string for any pending Vim count/operator/chord (e.g. `2d`, `ci`).
    pub fn pending_vim_cmd_display(&self) -> String {
        let mut s = String::new();
        if let Some(c) = self.text_op_count {
            s.push_str(&c.to_string());
        }
        if let Some(op) = self.text_op {
            s.push(op);
        }
        if let Some(c) = self.pending_count {
            s.push_str(&c.to_string());
        }
        if let Some(ch) = self.text_motion_chord.or(self.pending_chord) {
            s.push(ch);
        }
        s
    }

    /// Clears every active selection (text, strokes, shapes, fields, placed images, snip, stamp).
    pub fn clear_all_selections(&mut self) {
        self.text_selection = None;
        self.text_selection_dragging = false;
        self.selected_strokes.clear();
        self.selected_shapes.clear();
        self.selected_fields.clear();
        self.selected_placed_images.clear();
        self.image_crop_mode = false;
        self.selection_start = None;
        self.selection_rect = None;
        self.lasso_points.clear();
        self.active_transform = None;
        self.insert_selection_anchor = None;
        self.insert_text_dragging = false;
        self.pending_snip = None;
        self.snip_start = None;
        self.snip_draft_rect = None;
        self.draft_field_start = None;
        self.draft_field_rect = None;
        self.active_stamp = None;
        self.active_signature = None;
    }

    pub fn effective_language(&self, doc: &Document, config: &AppConfig) -> CheckLanguage {
        doc.language
            .as_deref()
            .and_then(CheckLanguage::parse)
            .or_else(|| CheckLanguage::parse(&config.default_language))
            .unwrap_or(CheckLanguage::English)
    }

    pub fn set_mark(&mut self, ch: char, page_index: usize) {
        if let Some(slot) = self.marks.iter_mut().find(|(c, _)| *c == ch) {
            slot.1 = page_index;
        } else {
            self.marks.push((ch, page_index));
            self.marks.sort_by_key(|(c, _)| *c);
        }
        self.set_toast(format!("Set mark '{}' -> page {}", ch, page_index + 1));
    }

    pub fn jump_mark(&mut self, doc: &Document, ch: char) -> AppCommand {
        if let Some((_, pidx)) = self.marks.iter().find(|(c, _)| *c == ch).copied() {
            self.goto_page(doc, pidx)
        } else {
            self.set_toast(format!("Mark '{}' not set", ch));
            AppCommand::Redraw
        }
    }

    pub fn rotate_current_page(&mut self, doc: &mut Document, delta_deg: i32) {
        if let Some(pg) = doc.pages.get(self.page_index) {
            let old_deg = pg.rotation_deg;
            let new_deg = ((old_deg as i32 + delta_deg).rem_euclid(360) / 90 * 90) as u16;
            doc.execute(UndoAction::RotatePage {
                page_index: self.page_index,
                old_deg,
                new_deg,
            });
            self.set_toast(format!(
                "Page {} rotated to {} deg",
                self.page_index + 1,
                new_deg
            ));
        }
    }

    /// Processes a keyboard event in the active Vim or Casual mode.
    pub fn handle_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        // Clear stale transient toast on keypress
        self.status_toast = None;

        // Inline layer rename input inside the floating LAYERS panel
        if let Some(lid) = self.renaming_layer_id {
            match key {
                KeyInput::Escape => {
                    self.renaming_layer_id = None;
                    self.renaming_layer_text.clear();
                    return AppCommand::Redraw;
                }
                KeyInput::Enter => {
                    let new_name = self.renaming_layer_text.trim().to_string();
                    self.renaming_layer_id = None;
                    self.renaming_layer_text.clear();
                    if !new_name.is_empty() && doc.rename_layer(lid, new_name.clone()) {
                        self.set_toast(format!("Renamed layer to '{new_name}'"));
                    }
                    return AppCommand::Redraw;
                }
                KeyInput::Backspace => {
                    self.renaming_layer_text.pop();
                    return AppCommand::Redraw;
                }
                KeyInput::Char(ch) if !mods.ctrl && !mods.alt && !ch.is_control() => {
                    if self.renaming_layer_text.chars().count() < 32 {
                        self.renaming_layer_text.push(ch);
                    }
                    return AppCommand::Redraw;
                }
                _ => return AppCommand::None,
            }
        }

        // Inline Cropped-Edge Restore-vs-Expand choice popover: Escape cancels cleanly
        if self.pending_crop_choice.is_some() && key == KeyInput::Escape {
            self.pending_crop_choice = None;
            return AppCommand::Redraw;
        }

        // Close confirmation dialog takes highest priority while open
        if self.close_confirm_open {
            return self.handle_close_confirm_key(key);
        }

        // Bookmark rename / add modal takes priority while open
        if self.bookmark_editor_open {
            return self.handle_bookmark_editor_key(doc, key);
        }

        // :help modal takes priority while open
        if self.help_open {
            return self.handle_help_key(key);
        }

        // Interactive Pressure Curve modal popup takes priority over :settings while open
        if self.pressure_curve_open {
            return match key {
                KeyInput::Escape | KeyInput::Enter => {
                    self.pressure_curve_open = false;
                    self.pressure_curve_dragging = None;
                    let _ = config.save_default();
                    AppCommand::Redraw
                }
                KeyInput::Char('1') => {
                    config.pressure_curve = PRESSURE_CURVE_SOFT;
                    let _ = config.save_default();
                    AppCommand::Redraw
                }
                KeyInput::Char('2') => {
                    config.pressure_curve = PRESSURE_CURVE_LINEAR;
                    let _ = config.save_default();
                    AppCommand::Redraw
                }
                KeyInput::Char('3') => {
                    config.pressure_curve = PRESSURE_CURVE_FIRM;
                    let _ = config.save_default();
                    AppCommand::Redraw
                }
                _ => AppCommand::None,
            };
        }

        // :settings modal menu takes priority while open
        if self.settings_open {
            return self.handle_settings_key(doc, config, key);
        }

        // :pages Page Organizer modal
        if self.pages_open {
            return self.handle_pages_key(doc, key);
        }

        // Fuzzy Quick Switcher / Cross-Document Folder Search modal (#15)
        if self.quick_switcher_open {
            return self.handle_quick_switcher_key(key, mods);
        }

        // Vector Signing Pad modal (#20)
        if self.signature_pad_open {
            return self.handle_signature_pad_key(key, mods);
        }

        // Inline Stamp Creator / Editor modal
        if self.stamp_editor_open {
            return self.handle_stamp_editor_key(key);
        }

        // :stamps Reusable Stamps picker
        if self.stamps_open {
            return self.handle_stamps_key(key);
        }

        // :copen quickfix review menu takes priority while open
        if self.copen_open && self.mode != AppMode::Insert && self.mode != AppMode::Command {
            return self.handle_copen_key(doc, key);
        }

        // Vimium-style `f` hint jump mode
        if self.hint_mode {
            return self.handle_hint_key(doc, key);
        }

        // `/` search prompt input
        if self.search_input_active {
            return self.handle_search_input_key(doc, key, mods);
        }

        // Ctrl+W split-pane chord (v: split, h/l/w: switch focus, c: close)
        if self.pending_ctrl_w {
            self.pending_ctrl_w = false;
            return match key {
                KeyInput::Char('v') | KeyInput::Char('V') => AppCommand::ToggleSplit { path: None },
                KeyInput::Char('h')
                | KeyInput::Char('l')
                | KeyInput::Char('w')
                | KeyInput::Left
                | KeyInput::Right => AppCommand::SwitchSplitPane,
                KeyInput::Char('c') | KeyInput::Char('q') => AppCommand::CloseSplit,
                _ => AppCommand::Redraw,
            };
        }

        // Inter-page click-to-insert note page: typing ANY printable char or Enter materializes
        // the new note page right between pages and inserts the first char! Esc cancels cleanly.
        if let Some(after_idx) = self.pending_gap_insert_after {
            match key {
                KeyInput::Escape => {
                    self.pending_gap_insert_after = None;
                    self.set_toast("Cancelled note page insert");
                    return AppCommand::Redraw;
                }
                KeyInput::Char(ch) if !mods.ctrl && !mods.alt => {
                    if let Some(fid) = self.materialize_gap_note_page(doc, config, after_idx) {
                        self.insert_char_in_field(doc, &fid, ch);
                    }
                    return AppCommand::Redraw;
                }
                KeyInput::Enter => {
                    let _ = self.materialize_gap_note_page(doc, config, after_idx);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('v') | KeyInput::Char('V') if mods.ctrl => {
                    return AppCommand::RequestPaste;
                }
                _ => {
                    self.pending_gap_insert_after = None;
                }
            }
        }

        // Ctrl+Tab / Ctrl+Shift+Tab cycles document tabs in every mode
        if mods.ctrl && key == KeyInput::Tab {
            return AppCommand::SwitchTabDelta { delta: 1 };
        }
        if mods.ctrl && key == KeyInput::BackTab {
            return AppCommand::SwitchTabDelta { delta: -1 };
        }

        // Universal shortcuts that work cleanly in both Casual and Vim modes (when not typing text)
        if mods.ctrl && self.mode != AppMode::Command {
            match &key {
                KeyInput::Char('s') if !mods.shift => {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                    }
                    return AppCommand::Save { force: false };
                }
                KeyInput::Char('s') | KeyInput::Char('S') if mods.shift => {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                    }
                    self.mode = AppMode::Pen;
                    self.set_pen_tool(PenToolKind::Select);
                    self.set_toast("Select / Snip: drag a region on the page");
                    return AppCommand::Redraw;
                }
                KeyInput::Char('o') | KeyInput::Char('O') if self.mode != AppMode::Insert => {
                    if self.jump_back(doc) {
                        return AppCommand::PanChanged;
                    }
                    if !self.vim_mode {
                        self.right_panel_folded = false;
                        self.toc_open = !self.toc_open;
                        self.set_toast("Bookmarks & Outline in Right Inspector");
                    } else {
                        self.set_toast("Jump list empty");
                    }
                    return AppCommand::Redraw;
                }
                KeyInput::Char('i') | KeyInput::Char('I')
                    if self.mode != AppMode::Insert && !self.text_box_normal =>
                {
                    if self.jump_forward(doc) {
                        return AppCommand::PanChanged;
                    }
                    return AppCommand::Redraw;
                }
                KeyInput::Char('b') | KeyInput::Char('B') if self.mode != AppMode::Insert => {
                    self.add_quick_bookmark(doc);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('p') | KeyInput::Char('P') if !mods.shift => {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                        self.exit_to_idle();
                    }
                    return AppCommand::OpenQuickSwitcher {
                        tab: QuickSwitcherTab::Files,
                        initial_query: None,
                    };
                }
                KeyInput::Char('f') | KeyInput::Char('F') if mods.shift => {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                        self.exit_to_idle();
                    }
                    return AppCommand::OpenQuickSwitcher {
                        tab: QuickSwitcherTab::FolderSearch,
                        initial_query: None,
                    };
                }
                KeyInput::Char('f') | KeyInput::Char('F') => {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                        self.exit_to_idle();
                    }
                    self.search_input_active = true;
                    self.search_query.clear();
                    self.search_hits.clear();
                    self.search_hit_idx = 0;
                    return AppCommand::Redraw;
                }
                KeyInput::Char('w') | KeyInput::Char('W') if self.mode != AppMode::Insert => {
                    self.pending_ctrl_w = true;
                    self.set_toast("Split: v=open, h/l=switch, c=close");
                    return AppCommand::Redraw;
                }
                KeyInput::Char('+') | KeyInput::Char('=') => {
                    self.zoom = (self.zoom * 1.15).min(5.0);
                    self.set_toast(format!("Zoom {}%", (self.zoom * 100.0).round() as i32));
                    return AppCommand::PanChanged;
                }
                KeyInput::Char('-') => {
                    self.zoom = (self.zoom / 1.15).max(0.35);
                    self.set_toast(format!("Zoom {}%", (self.zoom * 100.0).round() as i32));
                    return AppCommand::PanChanged;
                }
                KeyInput::Char('0') => {
                    self.zoom = 1.0;
                    self.pan_x = 0.0;
                    self.set_toast("Zoom 100%");
                    return AppCommand::PanChanged;
                }
                KeyInput::Char('1') => {
                    return AppCommand::FitPageWidth;
                }
                _ => {}
            }
        }

        match self.mode {
            AppMode::Normal => self.handle_normal_key(doc, config, key, mods),
            AppMode::Navigate => self.handle_navigate_key(doc, config, key, mods),
            AppMode::Insert => self.handle_insert_key(doc, config, key, mods),
            AppMode::Pen => self.handle_pen_key(doc, config, key, mods),
            AppMode::Visual => self.handle_visual_key(doc, key, mods),
            AppMode::Command => self.handle_command_key(doc, config, key, mods),
        }
    }

    /// Returns filtered command suggestions for the current `:` command buffer.
    /// When the buffer is empty, returns all commands in `COMMAND_SPECS`.
    pub fn command_suggestions(&self) -> Vec<&'static CommandSpec> {
        let trimmed = self.command_buffer.trim_start();
        if trimmed.is_empty() {
            return COMMAND_SPECS.iter().collect();
        }
        let first_tok = trimmed.split_whitespace().next().unwrap_or("");
        let has_space = trimmed.contains(' ');
        let q = first_tok.to_ascii_lowercase();

        if has_space {
            return COMMAND_SPECS
                .iter()
                .filter(|c| c.name.eq_ignore_ascii_case(&q))
                .collect();
        }

        let mut out: Vec<&'static CommandSpec> = COMMAND_SPECS
            .iter()
            .filter(|c| c.name.to_ascii_lowercase().starts_with(&q))
            .collect();
        for spec in COMMAND_SPECS {
            if !out.iter().any(|existing| existing.name == spec.name)
                && (spec.name.to_ascii_lowercase().contains(&q)
                    || spec.description.to_ascii_lowercase().contains(&q))
            {
                out.push(spec);
            }
        }
        out
    }

    /// Returns the inline ghost-text autofill suffix for the currently selected `:` command.
    pub fn command_autofill_suffix(&self) -> Option<String> {
        let trimmed = self.command_buffer.trim_start();
        if trimmed.is_empty() || trimmed.contains(' ') {
            return None;
        }
        let suggestions = self.command_suggestions();
        if suggestions.is_empty() {
            return None;
        }
        let idx = self.command_suggest_selected.min(suggestions.len() - 1);
        let spec = suggestions[idx];
        let q = trimmed.to_ascii_lowercase();
        let name_lower = spec.name.to_ascii_lowercase();
        if name_lower.starts_with(&q) && spec.name.len() > trimmed.len() {
            Some(spec.name[trimmed.len()..].to_string())
        } else {
            None
        }
    }

    /// Applies the `idx`-th suggestion from `command_suggestions()` into `command_buffer`.
    pub fn apply_command_suggestion(&mut self, idx: usize) -> bool {
        let suggestions = self.command_suggestions();
        let Some(spec) = suggestions.get(idx).copied() else {
            return false;
        };
        let mut next = spec.name.to_string();
        if !spec.args.is_empty() {
            next.push(' ');
        }
        self.command_buffer = next;
        self.command_suggest_selected = 0;
        true
    }

    /// Context-aware command suggestions including live `.pdf` sibling files in the current PDF's
    /// folder whenever typing `:vsplit <query>` or `:merge <query>`!
    pub fn command_suggestions_for_doc(&self, doc: &Document) -> Vec<(String, String, String)> {
        let trimmed = self.command_buffer.trim_start();
        if let Some((cmd_raw, arg_raw)) = trimmed.split_once(' ') {
            let cmd = cmd_raw.to_ascii_lowercase();
            if matches!(cmd.as_str(), "vsplit" | "diff" | "merge" | "e" | "edit" | "open" | "tabe" | "tabnew" | "badd") {
                let pdfs = list_sibling_pdfs(&doc.pdf_path, arg_raw.trim());
                if !pdfs.is_empty() {
                    return pdfs
                        .into_iter()
                        .map(|(fname, _path)| {
                            (
                                format!("{cmd} {fname}"),
                                "[PDF]".to_string(),
                                format!("Open '{}' from same folder", fname),
                            )
                        })
                        .collect();
                }
            }
            if cmd == "image" {
                let imgs = list_sibling_images(&doc.pdf_path, arg_raw.trim());
                if !imgs.is_empty() {
                    return imgs
                        .into_iter()
                        .map(|(fname, _path)| {
                            (
                                format!("image {fname}"),
                                "[IMG]".to_string(),
                                format!("Place '{}' onto current page", fname),
                            )
                        })
                        .collect();
                }
            }
        }
        self.command_suggestions()
            .into_iter()
            .map(|spec| {
                (
                    spec.name.to_string(),
                    spec.args.to_string(),
                    spec.description.to_string(),
                )
            })
            .collect()
    }

    /// Context-aware inline ghost-text autofill suffix (supports both command names AND sibling PDFs).
    pub fn command_autofill_suffix_for_doc(&self, doc: &Document) -> Option<String> {
        let trimmed = self.command_buffer.trim_start();
        if trimmed.is_empty() {
            return None;
        }
        if !trimmed.contains(' ') {
            return self.command_autofill_suffix();
        }
        let suggestions = self.command_suggestions_for_doc(doc);
        if suggestions.is_empty() {
            return None;
        }
        let idx = self.command_suggest_selected.min(suggestions.len() - 1);
        let full = &suggestions[idx].0;
        if full
            .to_ascii_lowercase()
            .starts_with(&trimmed.to_ascii_lowercase())
            && full.len() > trimmed.len()
        {
            Some(full[trimmed.len()..].to_string())
        } else {
            None
        }
    }

    /// Applies the `idx`-th suggestion from `command_suggestions_for_doc(doc)` into `command_buffer`.
    pub fn apply_command_suggestion_for_doc(&mut self, doc: &Document, idx: usize) -> bool {
        let suggestions = self.command_suggestions_for_doc(doc);
        let Some((name, args, _)) = suggestions.get(idx) else {
            return false;
        };
        let mut next = name.clone();
        if args != "[PDF]" && !args.is_empty() && !next.contains(' ') {
            next.push(' ');
        }
        self.command_buffer = next;
        self.command_suggest_selected = 0;
        true
    }

    /// Structured help lines `(is_section_header, key_or_cmd, description)` for `:help`.
    pub fn help_lines() -> Vec<(bool, &'static str, &'static str)> {
        vec![
            (true, "NAVIGATION & FIELDS", ""),
            (false, "j / k  (Down / Up)", "Move down/up to the leftmost field on the next/prev row"),
            (false, "h / l  (Left / Right)", "Move left/right between fields on the same row"),
            (false, "Tab / Shift-Tab", "Step through fields in reading order across pages"),
            (false, "J / K  (PgDn / PgUp)", "Jump to next / previous page"),
            (false, "gg / G / :N", "Jump to first page, last page, or page N"),
            (false, "b  or  gn  or  :nav", "Document Navigation mode (hjkl/5j scroll, J/K half-page, {/} para)"),
            (false, "v / V  (on text box)", "Vim Visual mode inside text box (hjkl/wbe, y yank, d delete, c change)"),
            (false, "Ctrl+0 / Ctrl+1 / Ctrl+/-", "Reset 100%, Fit Page Width, or Zoom In/Out in any mode"),
            (false, "f", "Show Vimium-style letter hints on every field to jump"),
            (false, "/  then  n / N", "Search OCR text & fields; jump next / previous match"),
            (false, "i / a / Enter", "Edit focused field (Space toggles focused checkbox)"),
            (false, "Ctrl+Backspace", "Delete entire previous word in text field (Ctrl+Del next)"),
            (false, "Drag PDF text + Ctrl+C", "Select & copy PDF/OCR text in Normal mode (or press y)"),
            (false, "Alt+Shift / IME", "Switch keyboard layout & type Chinese Pinyin via Fcitx5/IBus"),
            (false, "o", "Create a new manual fillable field at cursor"),
            (false, "Click '...' badge", "Open/pin the Expanded Field View for overflowed text"),
            (true, "UNDO, ZOOM & CANVAS", ""),
            (false, "Ctrl+Z  or  u", "Undo last edit, stroke, shape, erase, or margin change"),
            (false, "Ctrl+Shift+Z / Ctrl+Y / Ctrl+R", "Redo last undone action"),
            (false, "+ / - / 0", "Zoom in, zoom out, or reset zoom & pan"),
            (false, "Pinch / Ctrl+Scroll", "Smooth two-finger trackpad pinch-to-zoom around cursor"),
            (false, "Drag page edge handle", "Expand/shrink margin on any edge (1-4 sets Blank/Grid/Lines/Dots)"),
            (true, "PEN MODE & HOTKEYS (SEPARATE FROM NORMAL)", ""),
            (false, "p  (or click '>' tab)", "Enter Pen mode (foldable, drag-resizable left toolbar)"),
            (false, "d / h / e / v / g / s", "Draw (Pen), Highlighter, Eraser, Cursor, Pan/Grab, Select"),
            (false, "l / a / r / o / t / x", "Shapes: Line, Arrow, Rect, Ellipse, Triangle, Axes"),
            (false, "1 .. 9", "Select palette colors 1–9 directly (drag bar wider for 36 colors)"),
            (false, "[ / ]  or slider", "Decrease/increase stroke or eraser width continuously"),
            (false, "\\", "Fold or unfold the left tool rail"),
            (false, "Ctrl + Draw (Pen)", "Auto-recognize & snap lines, circles, triangles & rectangles"),
            (false, "Stylus Btn 1 / Btn 2", "Primary barrel = 1:1 Pan; Secondary / Flip = Eraser"),
            (false, "Tablet 4 Pad Buttons", "Remappable ExpressKeys (configure in :settings)"),
            (false, "Esc  or  p", "Exit Pen mode back to Normal navigation mode"),
            (true, "VISUAL MODE & AI PROPOSALS", ""),
            (false, "v", "Enter Visual mode to select/edit fields, strokes & shapes"),
            (false, "d / x  (Visual)", "Delete selected fields, strokes, or shapes"),
            (false, "r / s / m  (Visual)", "Retype field, split field in two, or merge with next"),
            (false, "hjkl / Shift+hjkl", "Move or resize focused field in Visual mode"),
            (false, "]p / [p  &  ga / gr", "Jump between AI proposals; accept (ga) or reject (gr)"),
            (false, ":copen / :cclose", "Open or close the AI proposal quickfix review panel"),
            (true, "COMMANDS (:)", ""),
            (false, ":w / :w! / :wq", "Save shareable PDF (with overflow PDF notes) & sidecar"),
            (false, ":q / :q!", "Quit (or force quit without saving PDF)"),
            (false, ":export <path.pdf>", "Export shareable PDF to a new file path"),
            (false, ":settings", "Open interactive settings (min font size, margins, Wacom, MCP)"),
            (false, ":help  (or  ?)", "Open this interactive help guide"),
            (false, ":expand [side] <pt>", "Add white margin to current page (:expand-all for all)"),
            (false, ":new-page [HxW] [guide]", "Insert blank/dots/ruled/graph page (:del-page / :move-page)"),
            (false, ":rescan [page]", "Re-run hybrid OCR/field scan while preserving manual fields"),
            (false, ":side-canvas <dir> [pt]", "Enable left/right double-page white margin canvas"),
            (false, ":mcp <policy>", "Set local MCP access: never, this_document, or always"),
            (false, ":ask <pages|.> <prompt>", "Ask configured AI for proposed fills/shapes"),
        ]
    }

    pub fn scroll_help(&mut self, delta: isize) {
        let max_scroll = Self::help_lines().len().saturating_sub(12);
        let next = (self.help_scroll as isize + delta).clamp(0, max_scroll as isize);
        self.help_scroll = next as usize;
    }

    fn handle_help_key(&mut self, key: KeyInput) -> AppCommand {
        match key {
            KeyInput::Escape | KeyInput::Char('q') | KeyInput::Char('?') => {
                self.help_open = false;
                AppCommand::Redraw
            }
            KeyInput::Char('j') | KeyInput::Down => {
                self.scroll_help(1);
                AppCommand::Redraw
            }
            KeyInput::Char('k') | KeyInput::Up => {
                self.scroll_help(-1);
                AppCommand::Redraw
            }
            KeyInput::PageDown | KeyInput::Char(' ') => {
                self.scroll_help(8);
                AppCommand::Redraw
            }
            KeyInput::PageUp => {
                self.scroll_help(-8);
                AppCommand::Redraw
            }
            KeyInput::Char('g') | KeyInput::Home => {
                self.help_scroll = 0;
                AppCommand::Redraw
            }
            KeyInput::Char('G') | KeyInput::End => {
                self.help_scroll = Self::help_lines().len().saturating_sub(12);
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    /// Toggles pinning the Expanded Field View popover for a field (triggered by clicking `...`).
    pub fn toggle_pin_popover(&mut self, page_index: usize, field_id: FieldId) {
        if self
            .pinned_popover_field
            .as_ref()
            .is_some_and(|(p, id)| *p == page_index && id == &field_id)
        {
            self.pinned_popover_field = None;
        } else {
            self.page_index = page_index;
            self.focused_field = Some(field_id.clone());
            self.pinned_popover_field = Some((page_index, field_id));
        }
    }

    /// Helper: returns true if the key+modifiers represent Ctrl+Z (Undo) or Ctrl+Shift+Z / Ctrl+Y / Ctrl+R (Redo).
    fn check_ctrl_undo_redo(key: &KeyInput, mods: Modifiers) -> Option<bool> {
        if !mods.ctrl {
            return None;
        }
        match key {
            KeyInput::Char('z') if !mods.shift => Some(false), // Undo
            KeyInput::Char('z') | KeyInput::Char('Z') => Some(true), // Redo (Ctrl+Shift+Z)
            KeyInput::Char('y') | KeyInput::Char('Y') => Some(true), // Redo (Ctrl+Y)
            KeyInput::Char('r') | KeyInput::Char('R') => Some(true), // Redo (Ctrl+R)
            _ => None,
        }
    }

    pub const SETTINGS_ROW_COUNT: usize = 28;

    pub fn pressure_curve_preset_name(curve: [f32; 4]) -> &'static str {
        let eq = |a: [f32; 4], b: [f32; 4]| {
            (0..4).all(|i| (a[i] - b[i]).abs() < 0.025)
        };
        if eq(curve, PRESSURE_CURVE_LINEAR) {
            "Linear"
        } else if eq(curve, PRESSURE_CURVE_SOFT) {
            "Soft"
        } else if eq(curve, PRESSURE_CURVE_FIRM) {
            "Firm"
        } else {
            "Custom"
        }
    }

    /// Returns `(label, value, hint)` rows for the interactive `:settings` menu.
    pub fn settings_rows(&self, doc: &Document, config: &AppConfig) -> Vec<(String, String, String)> {
        let side_canvas_val = if doc.side_canvas.enabled {
            match doc.side_canvas.side {
                SideCanvasSide::Left => "Left".to_string(),
                SideCanvasSide::Right => "Right".to_string(),
            }
        } else {
            "Off".to_string()
        };
        let eff_lang = self.effective_language(doc, config);
        vec![
            (
                "Input mode".into(),
                if config.vim_mode { "Vim" } else { "Casual (Default)" }.into(),
                "Casual = Pen bar + Cursor + Right action bar; Vim = modal hjkl".into(),
            ),
            (
                "Right action bar".into(),
                if config.show_right_bar { "On" } else { "Off" }.into(),
                "Show clickable right-side command bar (Save, TOC, Split, Snip...)".into(),
            ),
            (
                "UI Theme".into(),
                config.theme_mode.label().into(),
                "Auto (GTK) / Default Dark / Default Light".into(),
            ),
            (
                "Dark paper (Invert)".into(),
                if self.invert_paper { "On" } else { "Off" }.into(),
                "Invert PDF paper & ink onto dark bg (enable 'Export with dark invert' below to bake)".into(),
            ),
            (
                "Spell/Grammar language".into(),
                format!("{} ({})", eff_lang.label(), eff_lang.code()),
                "Global default saved to config.toml (:lang <code> for per-doc)".into(),
            ),
            (
                "MCP Policy".into(),
                doc.mcp_policy.as_str().into(),
                "Local AI access: never / this_document / always".into(),
            ),
            (
                "Auto-expand margins".into(),
                if doc.auto_expand { "On" } else { "Off" }.into(),
                "Grow white canvas when manual text boxes overflow".into(),
            ),
            (
                "Side-canvas mode".into(),
                side_canvas_val,
                "Reserve double-page white margin (Off / Right / Left)".into(),
            ),
            (
                "Side-canvas width".into(),
                format!("{} pt", doc.side_canvas.width_pt.round() as i32),
                "Left/Right arrows or click to adjust width".into(),
            ),
            (
                "Export blank-page guides".into(),
                if doc.export_guides { "On" } else { "Off" }.into(),
                "Include dot/ruled/graph guides on blank pages (expanded margins always export)".into(),
            ),
            (
                "Export with dark invert".into(),
                if config.export_inverted { "On" } else { "Off" }.into(),
                "Bake dark-inverted paper & ink into exported PDF when Dark Invert is active".into(),
            ),
            (
                "Force default font".into(),
                if config.force_default_font { "On" } else { "Off" }.into(),
                "Override surrounding PDF font matching".into(),
            ),
            (
                "Min field font size".into(),
                format!("{:.1} pt", config.min_font_size_pt),
                "Floor before opening expanded text popover on hover/edit".into(),
            ),
            (
                "Background opacity".into(),
                format!("{}%", (config.background_alpha.clamp(0.0, 1.0) * 100.0).round() as i32),
                "Translucent Wayland canvas background (100% opaque in fullscreen)".into(),
            ),
            (
                "Toolbar default width".into(),
                format!("{} cols", config.toolbar_default_cols.clamp(3, 9)),
                "Default columns shown in Pen bar (drag bar edge to resize)".into(),
            ),
            (
                "Expanded margin guide".into(),
                margin_guide_label(config.default_margin_guide).into(),
                "Default background pattern when dragging out page margins".into(),
            ),
            (
                "Grid / Dot spacing".into(),
                format!(
                    "{:.0} pt ({:.1} mm)",
                    config.guide_spacing_pt.clamp(8.0, 48.0),
                    config.guide_spacing_pt.clamp(8.0, 48.0) * 0.3528
                ),
                if config.default_margin_guide == PageGuide::Blank {
                    "Distance between grid/dot/ruled lines (enable Grid/Dots above to preview)".into()
                } else {
                    "Left/Right arrows or click to adjust spacing between grid/dot lines".into()
                },
            ),
            (
                "Pen pressure gamma".into(),
                format!("{:.2}", config.pressure_gamma),
                "Lower = heavier strokes at light pressure".into(),
            ),
            (
                "Stylus gestures (scratch/hold)".into(),
                if config.stylus_gestures { "On" } else { "Off" }.into(),
                "Scratch-out scribble to erase & 450 ms hold-to-snap shapes".into(),
            ),
            (
                "Pen stabilizer".into(),
                format!("{}%", (config.pen_stabilizer.clamp(0.0, 1.0) * 100.0).round() as i32),
                "Smooths live Pen & Highlighter strokes (0% = off, 100% = max)".into(),
            ),
            (
                "Edit pressure curve".into(),
                format!("{} [Edit]", Self::pressure_curve_preset_name(config.pressure_curve)),
                "Click or press Enter to open interactive Bézier pressure curve graph".into(),
            ),
            (
                "Smart multi-page spread".into(),
                if config.smart_spread { "On" } else { "Off" }.into(),
                "Smart 2-up & compact-page packing based on default page size (:spread)".into(),
            ),
            (
                "Wacom ExpressKey 1".into(),
                config.express_keys[0].label().into(),
                "Click or Enter to cycle pad button 1 action".into(),
            ),
            (
                "Wacom ExpressKey 2".into(),
                config.express_keys[1].label().into(),
                "Click or Enter to cycle pad button 2 action".into(),
            ),
            (
                "Wacom ExpressKey 3".into(),
                config.express_keys[2].label().into(),
                "Click or Enter to cycle pad button 3 action".into(),
            ),
            (
                "Wacom ExpressKey 4".into(),
                config.express_keys[3].label().into(),
                "Click or Enter to cycle pad button 4 action".into(),
            ),
            (
                "Reset pen colors".into(),
                if self.reset_colors_armed {
                    "CONFIRM RESET!".into()
                } else {
                    "Reset".into()
                },
                if self.reset_colors_armed {
                    "WARNING: click or press Enter again — resets all saved custom colors!".into()
                } else {
                    "Restore default 36-color Pen & Highlighter palette (asks confirmation)".into()
                },
            ),
            (
                "Undo changes since save".into(),
                if self.revert_save_armed {
                    "CONFIRM REVERT!".into()
                } else {
                    "Revert".into()
                },
                if self.revert_save_armed {
                    "WARNING: discards all unsaved edits since last save — confirm!".into()
                } else {
                    "Reload last saved state of this PDF (:revert)".into()
                },
            ),
            (
                "Back to original PDF".into(),
                if self.revert_orig_armed {
                    "CONFIRM ORIGINAL!".into()
                } else {
                    "Reset PDF".into()
                },
                if self.revert_orig_armed {
                    "WARNING: erases ALL edits & reverts to untouched backup PDF!".into()
                } else {
                    "Restore untouched .covalence/<name>.orig.pdf (:revert-original)".into()
                },
            ),
        ]
    }

    pub fn apply_settings_row(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        row: usize,
        delta: i32,
    ) -> AppCommand {
        let dir = if delta < 0 { -1 } else { 1 };
        if row != 26 {
            self.reset_colors_armed = false;
        }
        if row != 27 {
            self.revert_save_armed = false;
        }
        if row != 28 {
            self.revert_orig_armed = false;
        }
        match row {
            0 => {
                config.vim_mode = !config.vim_mode;
                self.vim_mode = config.vim_mode;
                if config.vim_mode {
                    self.mode = AppMode::Normal;
                } else {
                    self.mode = AppMode::Pen;
                    self.pen_tool = PenToolKind::Cursor;
                }
                let _ = config.save_default();
            }
            1 => {
                config.show_right_bar = !config.show_right_bar;
                let _ = config.save_default();
            }
            2 => {
                config.theme_mode = if dir > 0 {
                    config.theme_mode.next_cycle()
                } else {
                    config.theme_mode.prev_cycle()
                };
                let _ = config.save_default();
                return AppCommand::ReloadTheme;
            }
            3 => {
                self.invert_paper = !self.invert_paper;
                config.invert_paper = self.invert_paper;
                let _ = config.save_default();
            }
            4 => {
                let cur = self.effective_language(doc, config);
                let next = if dir > 0 {
                    cur.next_cycle()
                } else {
                    cur.prev_cycle()
                };
                config.default_language = next.code().to_string();
                doc.language = Some(next.code().to_string());
                doc.dirty = true;
                doc.bump_revision();
                let _ = config.save_default();
            }
            5 => {
                doc.mcp_policy = match (doc.mcp_policy, dir > 0) {
                    (McpPolicy::Never, true) => McpPolicy::ThisDocument,
                    (McpPolicy::ThisDocument, true) => McpPolicy::Always,
                    (McpPolicy::Always, true) => McpPolicy::Never,
                    (McpPolicy::Never, false) => McpPolicy::Always,
                    (McpPolicy::ThisDocument, false) => McpPolicy::Never,
                    (McpPolicy::Always, false) => McpPolicy::ThisDocument,
                };
                config.mcp_policy = doc.mcp_policy;
                doc.dirty = true;
            }
            6 => {
                doc.auto_expand = !doc.auto_expand;
                config.auto_expand = doc.auto_expand;
                doc.dirty = true;
            }
            7 => {
                let next = match (doc.side_canvas.enabled, doc.side_canvas.side) {
                    (false, _) => (true, SideCanvasSide::Right),
                    (true, SideCanvasSide::Right) => (true, SideCanvasSide::Left),
                    (true, SideCanvasSide::Left) => (false, SideCanvasSide::Right),
                };
                doc.side_canvas.enabled = next.0;
                doc.side_canvas.side = next.1;
                config.side_canvas = doc.side_canvas;
                if doc.side_canvas.enabled {
                    doc.apply_side_canvas_defaults();
                }
                doc.dirty = true;
            }
            8 => {
                let step = if dir > 0 { 40.0 } else { -40.0 };
                doc.side_canvas.width_pt = (doc.side_canvas.width_pt + step).clamp(80.0, 600.0);
                config.side_canvas.width_pt = doc.side_canvas.width_pt;
                if doc.side_canvas.enabled {
                    doc.apply_side_canvas_defaults();
                }
                doc.dirty = true;
            }
            9 => {
                doc.export_guides = !doc.export_guides;
                config.export_guides = doc.export_guides;
                doc.dirty = true;
            }
            10 => {
                config.export_inverted = !config.export_inverted;
                let _ = config.save_default();
            }
            11 => {
                config.force_default_font = !config.force_default_font;
            }
            12 => {
                let step = if dir > 0 { 0.5 } else { -0.5 };
                let next = config.min_font_size_pt + step;
                config.min_font_size_pt = if next > 14.2 {
                    4.5
                } else if next < 4.3 {
                    14.0
                } else {
                    (next * 2.0).round() / 2.0
                };
            }
            13 => {
                let step = if dir > 0 { 0.10 } else { -0.10 };
                let next = config.background_alpha + step;
                config.background_alpha = if next > 1.04 {
                    0.10
                } else if next < 0.06 {
                    1.00
                } else {
                    (next * 10.0).round() / 10.0
                };
            }
            14 => {
                let cur = config.toolbar_default_cols as i32 + dir;
                let next = if cur > 9 {
                    3
                } else if cur < 3 {
                    9
                } else {
                    cur
                } as u8;
                config.toolbar_default_cols = next;
                self.toolbar_cols = next as usize;
            }
            15 => {
                config.default_margin_guide = cycle_page_guide(config.default_margin_guide, dir > 0);
                let _ = config.save_default();
            }
            16 => {
                let step = if dir > 0 { 2.0 } else { -2.0 };
                let next = config.guide_spacing_pt + step;
                config.guide_spacing_pt = if next > 48.5 {
                    8.0
                } else if next < 7.5 {
                    48.0
                } else {
                    next.round()
                };
                doc.guide_spacing_pt = config.guide_spacing_pt;
                doc.bump_revision();
                let _ = config.save_default();
            }
            17 => {
                let step = if dir > 0 { 0.05 } else { -0.05 };
                let next = config.pressure_gamma + step;
                config.pressure_gamma = if next > 1.55 {
                    0.50
                } else if next < 0.45 {
                    1.50
                } else {
                    (next * 20.0).round() / 20.0
                };
            }
            18 => {
                config.stylus_gestures = !config.stylus_gestures;
                self.stylus_gestures = config.stylus_gestures;
                let _ = config.save_default();
            }
            19 => {
                let step = if dir > 0 { 0.10 } else { -0.10 };
                let next = config.pen_stabilizer + step;
                config.pen_stabilizer = if next > 1.04 {
                    0.0
                } else if next < -0.04 {
                    1.0
                } else {
                    (next * 10.0).round() / 10.0
                };
                let _ = config.save_default();
            }
            20 => {
                self.pressure_curve_open = true;
                self.pressure_curve_dragging = None;
            }
            21 => {
                config.smart_spread = !config.smart_spread;
                let _ = config.save_default();
                self.set_toast(if config.smart_spread {
                    "Smart multi-page spread enabled"
                } else {
                    "Single-column continuous layout enabled"
                });
            }
            22..=25 => {
                let idx = row - 22;
                config.express_keys[idx] = if dir < 0 {
                    config.express_keys[idx].prev_cycle()
                } else {
                    config.express_keys[idx].next_cycle()
                };
            }
            26 => {
                if !self.reset_colors_armed {
                    self.reset_colors_armed = true;
                    self.set_toast(
                        "WARNING: This will reset all custom colors — click/Enter again to confirm",
                    );
                } else {
                    self.reset_colors_armed = false;
                    config.reset_colors();
                    let _ = config.save_default();
                    self.set_toast("Reset all pen & highlighter colors to defaults");
                }
            }
            27 => {
                if !self.revert_save_armed {
                    self.revert_save_armed = true;
                    self.set_toast("WARNING: Discards unsaved changes — click/Enter again to confirm");
                } else {
                    self.revert_save_armed = false;
                    self.settings_open = false;
                    return AppCommand::RevertLastSave;
                }
            }
            28 => {
                if !self.revert_orig_armed {
                    self.revert_orig_armed = true;
                    self.set_toast(
                        "WARNING: Erases ALL edits back to original PDF — click/Enter again to confirm",
                    );
                } else {
                    self.revert_orig_armed = false;
                    self.settings_open = false;
                    return AppCommand::RevertToOriginal;
                }
            }
            _ => {}
        }
        AppCommand::Redraw
    }

    fn handle_pages_key(&mut self, doc: &mut Document, key: KeyInput) -> AppCommand {
        let count = doc.page_count().max(1);
        if self.pages_selected >= count {
            self.pages_selected = count - 1;
        }
        match key {
            KeyInput::Escape | KeyInput::Char('q') => {
                self.pages_open = false;
                AppCommand::Redraw
            }
            KeyInput::Char('j') | KeyInput::Down => {
                self.pages_selected = (self.pages_selected + 1) % count;
                AppCommand::Redraw
            }
            KeyInput::Char('k') | KeyInput::Up => {
                self.pages_selected = if self.pages_selected == 0 {
                    count - 1
                } else {
                    self.pages_selected - 1
                };
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                let target = self.pages_selected;
                self.pages_open = false;
                self.goto_page(doc, target)
            }
            KeyInput::Char('r') => {
                let idx = self.pages_selected;
                if let Some(pg) = doc.pages.get(idx) {
                    let old_deg = pg.rotation_deg;
                    let new_deg = (old_deg + 90) % 360;
                    doc.execute(UndoAction::RotatePage {
                        page_index: idx,
                        old_deg,
                        new_deg,
                    });
                    self.set_toast(format!("Page {} rotated to {} deg", idx + 1, new_deg));
                }
                AppCommand::Redraw
            }
            KeyInput::Char('R') => {
                let idx = self.pages_selected;
                if let Some(pg) = doc.pages.get(idx) {
                    let old_deg = pg.rotation_deg;
                    let new_deg = (old_deg + 270) % 360;
                    doc.execute(UndoAction::RotatePage {
                        page_index: idx,
                        old_deg,
                        new_deg,
                    });
                    self.set_toast(format!("Page {} rotated to {} deg", idx + 1, new_deg));
                }
                AppCommand::Redraw
            }
            KeyInput::Char('a') | KeyInput::Char('n') => {
                let new_idx = doc.insert_blank_page(
                    (self.pages_selected + 1).min(doc.page_count()),
                    None,
                    None,
                    PageGuide::Blank,
                );
                self.pages_selected = new_idx;
                self.set_toast(format!("Inserted blank page {}", new_idx + 1));
                AppCommand::Redraw
            }
            KeyInput::Char('d') | KeyInput::Delete => {
                let idx = self.pages_selected;
                match doc.delete_blank_page(idx) {
                    Ok(()) => {
                        if self.pages_selected >= doc.page_count() && doc.page_count() > 0 {
                            self.pages_selected = doc.page_count() - 1;
                        }
                        if self.page_index >= doc.page_count() && doc.page_count() > 0 {
                            self.page_index = doc.page_count() - 1;
                        }
                        self.set_toast("Deleted blank page");
                    }
                    Err(e) => self.set_toast(e),
                }
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    fn handle_stamps_key(&mut self, key: KeyInput) -> AppCommand {
        match key {
            KeyInput::Escape | KeyInput::Char('q') => {
                self.stamps_open = false;
                AppCommand::Redraw
            }
            KeyInput::Char('j') | KeyInput::Down => {
                self.stamps_selected = self.stamps_selected.saturating_add(1);
                AppCommand::Redraw
            }
            KeyInput::Char('k') | KeyInput::Up => {
                self.stamps_selected = self.stamps_selected.saturating_sub(1);
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    pub fn save_settings_to_disk(&mut self, config: &AppConfig) -> AppCommand {
        match config.save_default() {
            Ok(path) => self.set_toast(format!("Saved settings to {}", path.display())),
            Err(e) => self.set_toast(format!("Failed saving settings: {e}")),
        }
        AppCommand::Redraw
    }

    fn handle_settings_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        key: KeyInput,
    ) -> AppCommand {
        match key {
            KeyInput::Escape | KeyInput::Char('q') => {
                self.settings_open = false;
                AppCommand::Redraw
            }
            KeyInput::Char('j') | KeyInput::Down => {
                self.settings_selected = (self.settings_selected + 1) % Self::SETTINGS_ROW_COUNT;
                AppCommand::Redraw
            }
            KeyInput::Char('k') | KeyInput::Up => {
                self.settings_selected = if self.settings_selected == 0 {
                    Self::SETTINGS_ROW_COUNT - 1
                } else {
                    self.settings_selected - 1
                };
                AppCommand::Redraw
            }
            KeyInput::Enter | KeyInput::Char(' ') | KeyInput::Char('l') | KeyInput::Right => {
                let row = self.settings_selected;
                self.apply_settings_row(doc, config, row, 1)
            }
            KeyInput::Char('h') | KeyInput::Left => {
                let row = self.settings_selected;
                self.apply_settings_row(doc, config, row, -1)
            }
            KeyInput::Char('s') => self.save_settings_to_disk(config),
            _ => AppCommand::None,
        }
    }

    fn handle_copen_key(&mut self, doc: &mut Document, key: KeyInput) -> AppCommand {
        let proposals = doc.all_proposals();
        if proposals.is_empty() {
            self.copen_open = false;
            return AppCommand::Redraw;
        }
        if self.copen_selected >= proposals.len() {
            self.copen_selected = proposals.len() - 1;
        }
        match key {
            KeyInput::Escape | KeyInput::Char('q') => {
                self.copen_open = false;
                AppCommand::Redraw
            }
            KeyInput::Char('j') | KeyInput::Down => {
                self.copen_selected = (self.copen_selected + 1) % proposals.len();
                AppCommand::Redraw
            }
            KeyInput::Char('k') | KeyInput::Up => {
                self.copen_selected = if self.copen_selected == 0 {
                    proposals.len() - 1
                } else {
                    self.copen_selected - 1
                };
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                let item = &proposals[self.copen_selected];
                self.page_index = item.page_index;
                if let ProposalKind::Fill { field_id, .. } = &item.kind {
                    self.focused_field = Some(field_id.clone());
                }
                self.copen_open = false;
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            KeyInput::Char('a') => {
                let item = proposals[self.copen_selected].clone();
                let res = match item.kind {
                    ProposalKind::Fill { field_id, .. } => doc.accept_fill_proposal(&field_id),
                    ProposalKind::Shape { shape_id } => {
                        doc.accept_shape_proposal(item.page_index, &shape_id)
                    }
                };
                match res {
                    Ok(()) => self.set_toast("Accepted proposal"),
                    Err(e) => self.set_toast(e),
                }
                if doc.pending_proposal_count() == 0 {
                    self.copen_open = false;
                }
                AppCommand::Redraw
            }
            KeyInput::Char('r') | KeyInput::Char('d') => {
                let item = proposals[self.copen_selected].clone();
                let res = match item.kind {
                    ProposalKind::Fill { field_id, .. } => doc.reject_fill_proposal(&field_id),
                    ProposalKind::Shape { shape_id } => {
                        doc.reject_shape_proposal(item.page_index, &shape_id)
                    }
                };
                match res {
                    Ok(()) => self.set_toast("Rejected proposal"),
                    Err(e) => self.set_toast(e),
                }
                if doc.pending_proposal_count() == 0 {
                    self.copen_open = false;
                }
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    fn handle_hint_key(&mut self, doc: &mut Document, key: KeyInput) -> AppCommand {
        match key {
            KeyInput::Escape => {
                self.clear_hint_mode();
                if self.pen_tool == PenToolKind::TextField {
                    self.pen_tool = PenToolKind::Cursor;
                }
                AppCommand::Redraw
            }
            KeyInput::Backspace => {
                self.hint_buffer.pop();
                AppCommand::Redraw
            }
            KeyInput::Char(ch) if ch.is_ascii_alphabetic() => {
                self.hint_buffer.push(ch.to_ascii_lowercase());
                if let Some((fid, _)) = self
                    .hint_labels
                    .iter()
                    .find(|(_, lbl)| lbl == &self.hint_buffer)
                {
                    let target = fid.clone();
                    self.focused_field = Some(target.clone());
                    self.clear_hint_mode();
                    if self.pen_tool == PenToolKind::TextField {
                        self.pen_tool = PenToolKind::Cursor;
                    }
                    // In Casual mode, jumping to a text field opens Insert mode immediately;
                    // in Vim Normal mode, focus it ready for `i` or `Space`.
                    if !self.vim_mode {
                        return self.enter_insert_mode(doc, true, true);
                    }
                    return AppCommand::Redraw;
                }
                let any_prefix = self
                    .hint_labels
                    .iter()
                    .any(|(_, lbl)| lbl.starts_with(&self.hint_buffer));
                if !any_prefix {
                    self.clear_hint_mode();
                    if self.pen_tool == PenToolKind::TextField {
                        self.pen_tool = PenToolKind::Cursor;
                    }
                }
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    fn clear_hint_mode(&mut self) {
        self.hint_mode = false;
        self.hint_buffer.clear();
        self.hint_labels.clear();
    }

    fn handle_stamp_editor_key(&mut self, key: KeyInput) -> AppCommand {
        match key {
            KeyInput::Escape => {
                self.stamp_editor_open = false;
                AppCommand::Redraw
            }
            KeyInput::Backspace => {
                self.stamp_editor_name.pop();
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                let name = if self.stamp_editor_name.trim().is_empty() {
                    "Stamp".to_string()
                } else {
                    self.stamp_editor_name.trim().to_string()
                };
                let icon = self.stamp_editor_icon;
                let edit_idx = self.stamp_editor_index;
                self.stamp_editor_open = false;
                if let Some(index) = edit_idx {
                    AppCommand::UpdateStamp { index, name, icon }
                } else {
                    AppCommand::SaveSelectionAsStamp { name, icon }
                }
            }
            KeyInput::Char(c) => {
                if self.stamp_editor_name.chars().count() < 28 {
                    self.stamp_editor_name.push(c);
                }
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    pub fn open_new_stamp_editor(&mut self, default_name: String) {
        self.stamp_editor_open = true;
        self.stamp_editor_index = None;
        self.stamp_editor_name = default_name;
        self.stamp_editor_icon = StampIcon::Star;
    }

    pub fn open_edit_stamp_editor(&mut self, index: usize, name: String, icon: StampIcon) {
        self.stamp_editor_open = true;
        self.stamp_editor_index = Some(index);
        self.stamp_editor_name = name;
        self.stamp_editor_icon = icon;
    }

    /// Adds a non-Vim bookmark for the current page (unfolding the Right Inspector so it's visible).
    pub fn add_quick_bookmark(&mut self, doc: &mut Document) {
        let p = self.page_index;
        let existing_on_page = doc.bookmarks.iter().filter(|b| b.page_index == p).count();
        let label = if existing_on_page == 0 {
            format!("Page {}", p + 1)
        } else {
            format!("Page {} ({})", p + 1, existing_on_page + 1)
        };
        doc.add_bookmark(p, label.clone());
        self.right_panel_folded = false;
        self.set_toast(format!("Bookmarked {} (click pencil to rename)", label));
    }

    pub fn open_bookmark_rename(&mut self, index: usize, current_label: String) {
        self.bookmark_editor_open = true;
        self.bookmark_editor_index = Some(index);
        self.bookmark_editor_name = current_label;
    }

    fn handle_bookmark_editor_key(&mut self, doc: &mut Document, key: KeyInput) -> AppCommand {
        match key {
            KeyInput::Escape => {
                self.bookmark_editor_open = false;
                self.bookmark_editor_index = None;
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                let name = self.bookmark_editor_name.trim().to_string();
                let edit_idx = self.bookmark_editor_index.take();
                self.bookmark_editor_open = false;
                if let Some(idx) = edit_idx {
                    if !name.is_empty() && doc.rename_bookmark(idx, name.clone()) {
                        self.set_toast(format!("Renamed bookmark to '{}'", name));
                    }
                } else {
                    let lbl = if name.is_empty() {
                        format!("Page {}", self.page_index + 1)
                    } else {
                        name
                    };
                    doc.add_bookmark(self.page_index, lbl.clone());
                    self.set_toast(format!("Added bookmark '{}'", lbl));
                }
                AppCommand::Redraw
            }
            KeyInput::Backspace => {
                self.bookmark_editor_name.pop();
                AppCommand::Redraw
            }
            KeyInput::Char(ch) if !ch.is_control() => {
                if self.bookmark_editor_name.chars().count() < 40 {
                    self.bookmark_editor_name.push(ch);
                }
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    fn handle_close_confirm_key(&mut self, key: KeyInput) -> AppCommand {
        match key {
            KeyInput::Escape | KeyInput::Char('c') | KeyInput::Char('C') => {
                self.close_confirm_open = false;
                AppCommand::Redraw
            }
            KeyInput::Char('s') | KeyInput::Char('S') => {
                self.close_confirm_open = false;
                AppCommand::CloseApp {
                    save_pdf: true,
                    save_sidecar: true,
                }
            }
            KeyInput::Char('d') | KeyInput::Char('D') => {
                self.close_confirm_open = false;
                AppCommand::CloseApp {
                    save_pdf: false,
                    save_sidecar: false,
                }
            }
            KeyInput::Left | KeyInput::Char('h') | KeyInput::BackTab => {
                self.close_confirm_selected = (self.close_confirm_selected + 3) % 4;
                AppCommand::Redraw
            }
            KeyInput::Right | KeyInput::Char('l') | KeyInput::Tab => {
                self.close_confirm_selected = (self.close_confirm_selected + 1) % 4;
                AppCommand::Redraw
            }
            KeyInput::Enter | KeyInput::Char(' ') => {
                self.close_confirm_open = false;
                match self.close_confirm_selected {
                    0 => AppCommand::CloseApp {
                        save_pdf: true,
                        save_sidecar: true,
                    },
                    1 => AppCommand::CloseApp {
                        save_pdf: false,
                        save_sidecar: true,
                    },
                    2 => AppCommand::CloseApp {
                        save_pdf: false,
                        save_sidecar: false,
                    },
                    _ => AppCommand::Redraw,
                }
            }
            _ => AppCommand::None,
        }
    }

    pub fn jump_to_search_index(&mut self, idx: usize) -> AppCommand {
        let Some(hit) = self.search_hits.get(idx) else {
            return AppCommand::Redraw;
        };
        self.search_hit_idx = idx;
        self.page_index = hit.page_index;
        if let Some(fid) = &hit.field_id {
            self.focused_field = Some(fid.clone());
        } else {
            self.focused_field = None;
        }
        AppCommand::PageChanged {
            page_index: self.page_index,
        }
    }

    fn handle_search_input_key(
        &mut self,
        doc: &mut Document,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        match key {
            KeyInput::Escape => {
                self.search_input_active = false;
                self.search_query.clear();
                self.search_hits.clear();
                self.search_hit_idx = 0;
                self.ime_preedit = None;
                AppCommand::Redraw
            }
            KeyInput::Backspace => {
                if mods.ctrl {
                    let mut cur = self.search_query.chars().count();
                    delete_prev_word(&mut self.search_query, &mut cur);
                } else {
                    self.search_query.pop();
                }
                self.run_search(doc);
                self.pick_nearest_search_hit();
                if !self.search_hits.is_empty() {
                    return self.jump_to_search_index(self.search_hit_idx);
                }
                AppCommand::Redraw
            }
            KeyInput::Down => {
                if !self.search_hits.is_empty() {
                    let next = (self.search_hit_idx + 1) % self.search_hits.len();
                    return self.jump_to_search_index(next);
                }
                AppCommand::Redraw
            }
            KeyInput::Up => {
                if !self.search_hits.is_empty() {
                    let prev = if self.search_hit_idx == 0 {
                        self.search_hits.len() - 1
                    } else {
                        self.search_hit_idx - 1
                    };
                    return self.jump_to_search_index(prev);
                }
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                if self.search_hits.is_empty() && !self.search_query.trim().is_empty() {
                    self.run_search(doc);
                    self.pick_nearest_search_hit();
                    if !self.search_hits.is_empty() {
                        return self.jump_to_search_index(self.search_hit_idx);
                    }
                    self.set_toast(format!("No matches for '{}'", self.search_query));
                    return AppCommand::Redraw;
                }
                if self.search_hits.is_empty() {
                    return AppCommand::Redraw;
                }
                // Browser-style Find: Enter steps to the next match, Shift+Enter steps to previous,
                // keeping the Find bar open so you can step smoothly 1 -> 2 -> 3 -> ...!
                let next = if mods.shift {
                    if self.search_hit_idx == 0 {
                        self.search_hits.len() - 1
                    } else {
                        self.search_hit_idx - 1
                    }
                } else {
                    (self.search_hit_idx + 1) % self.search_hits.len()
                };
                self.jump_to_search_index(next)
            }
            KeyInput::Char('g') | KeyInput::Char('G') if mods.ctrl => {
                if self.search_hits.is_empty() {
                    return AppCommand::Redraw;
                }
                let next = if mods.shift {
                    if self.search_hit_idx == 0 {
                        self.search_hits.len() - 1
                    } else {
                        self.search_hit_idx - 1
                    }
                } else {
                    (self.search_hit_idx + 1) % self.search_hits.len()
                };
                self.jump_to_search_index(next)
            }
            KeyInput::Char('f') | KeyInput::Char('F') if mods.ctrl => {
                // Already open — keep Find bar focused
                AppCommand::Redraw
            }
            KeyInput::Char(c) => {
                if !mods.ctrl && !mods.alt {
                    self.search_query.push(c);
                    self.run_search(doc);
                    self.pick_nearest_search_hit();
                    if !self.search_hits.is_empty() {
                        return self.jump_to_search_index(self.search_hit_idx);
                    }
                }
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    fn handle_normal_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        // While dragging a page margin edge, 1..4 live-switches Blank / Grid / Ruled / Dots
        if self.dragging_margin.is_some() {
            match key {
                KeyInput::Char('1') => {
                    self.set_page_margin_guide(doc, self.page_index, PageGuide::Blank);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('2') => {
                    self.set_page_margin_guide(doc, self.page_index, PageGuide::Graph);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('3') => {
                    self.set_page_margin_guide(doc, self.page_index, PageGuide::Ruled);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('4') => {
                    self.set_page_margin_guide(doc, self.page_index, PageGuide::DotGrid);
                    return AppCommand::Redraw;
                }
                _ => {}
            }
        }

        // Two-tier Normal Mode: when inside a focused text box (`text_box_normal == true`),
        // route to the dedicated full-grammar Text-Box Normal handler (`d`, `dd`, `d$`, `3w`,
        // `10l`, `ciw`, `y`, `yy`, `p`/`P` OS clipboard paste, `Esc` to exit box to Document Normal)!
        if self.text_box_normal {
            if let Some(fid) = self.focused_field.clone() {
                let valid = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(&fid))
                    .is_some_and(|f| f.field_type != FieldType::Checkbox);
                if valid {
                    return self.handle_text_box_normal_key(doc, config, fid, key, mods);
                }
            }
            self.text_box_normal = false;
            self.clear_text_vim_pending();
        }
        // Ctrl+Z (Undo) / Ctrl+Shift+Z / Ctrl+Y / Ctrl+R (Redo)
        if let Some(is_redo) = Self::check_ctrl_undo_redo(&key, mods) {
            if is_redo {
                if doc.redo() {
                    self.set_toast("Redo");
                } else {
                    self.set_toast("Already at newest change");
                }
            } else if doc.undo() {
                self.set_toast("Undo");
            } else {
                self.set_toast("Already at oldest change");
            }
            return AppCommand::Redraw;
        }

        // Ctrl+D deletes the focused text box cleanly (single Undo step)
        if mods.ctrl && matches!(key, KeyInput::Char('d') | KeyInput::Char('D')) {
            if self.delete_focused_field(doc) {
                self.set_toast("Deleted text box (Ctrl+Z to undo)");
                return AppCommand::Redraw;
            }
        }

        // Ctrl+C copies active browser-style PDF/OCR text selection (or focused field value)
        if mods.ctrl && matches!(key, KeyInput::Char('c') | KeyInput::Char('C')) {
            if let Some(sel) = &self.text_selection {
                if !sel.text.is_empty() {
                    let copied = sel.text.clone();
                    self.set_toast(format!("Copied {} chars to clipboard", copied.chars().count()));
                    return AppCommand::CopyToClipboard { text: copied };
                }
            }
            if let Some(fid) = &self.focused_field {
                if let Some(val) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(fid))
                    .map(|f| f.value.clone())
                    .filter(|v| !v.is_empty())
                {
                    self.set_toast(format!("Copied {} chars to clipboard", val.chars().count()));
                    return AppCommand::CopyToClipboard { text: val };
                }
            }
            return AppCommand::None;
        }

        // Numeric count prefix (e.g. `3G`, `2j`)
        if let KeyInput::Char(c) = key {
            if c.is_ascii_digit() && !(c == '0' && self.pending_count.is_none()) && self.pending_chord.is_none() {
                let d = (c as u8 - b'0') as usize;
                self.pending_count = Some(self.pending_count.unwrap_or(0).saturating_mul(10) + d);
                return AppCommand::Redraw;
            }
        }

        // Two-key chords: `gg`, `ga`, `gr`, `]p`, `[p`, `m<a-z>`, `'<a-z>`
        if let Some(prefix) = self.pending_chord.take() {
            let count = self.pending_count.take();
            match (prefix, key) {
                ('g', KeyInput::Char('g')) => {
                    let target = count.map(|n| n.saturating_sub(1)).unwrap_or(0);
                    return self.goto_page(doc, target);
                }
                ('g', KeyInput::Char('a')) => {
                    return self.accept_current_proposal(doc);
                }
                ('g', KeyInput::Char('r')) => {
                    return self.reject_current_proposal(doc);
                }
                ('g', KeyInput::Char('n')) => {
                    self.mode = AppMode::Navigate;
                    self.pending_count = None;
                    self.set_toast("NAV mode — hjkl/5j:pan  J/K:half-page  {/}:para  gg/G:top/end  Esc:Normal");
                    return AppCommand::Redraw;
                }
                ('g', KeyInput::Char('t')) => {
                    return if let Some(n) = count {
                        AppCommand::SwitchTabIndex {
                            index: n.saturating_sub(1),
                        }
                    } else {
                        AppCommand::SwitchTabDelta { delta: 1 }
                    };
                }
                ('g', KeyInput::Char('T')) => {
                    return AppCommand::SwitchTabDelta { delta: -1 };
                }
                (']', KeyInput::Char('p')) => {
                    return self.jump_proposal(doc, true);
                }
                ('[', KeyInput::Char('p')) => {
                    return self.jump_proposal(doc, false);
                }
                ('m', KeyInput::Char(ch)) if ch.is_ascii_lowercase() => {
                    self.set_mark(ch, self.page_index);
                    return AppCommand::Redraw;
                }
                ('\'', KeyInput::Char(ch)) if ch.is_ascii_lowercase() => {
                    return self.jump_mark(doc, ch);
                }
                _ => {
                    return AppCommand::Redraw;
                }
            }
        }

        let count = self.pending_count.take();
        match key {
            KeyInput::Delete => {
                if self.delete_focused_field(doc) {
                    return AppCommand::Redraw;
                }
                AppCommand::None
            }
            KeyInput::Escape => {
                self.selected_strokes.clear();
                self.selected_shapes.clear();
                self.selected_fields.clear();
                self.search_hits.clear();
                self.pinned_popover_field = None;
                self.text_selection = None;
                self.text_selection_dragging = false;
                self.focused_field = None;
                self.text_box_normal = false;
                AppCommand::Redraw
            }
            KeyInput::Char('y') => {
                if let Some(sel) = &self.text_selection {
                    if !sel.text.is_empty() {
                        let copied = sel.text.clone();
                        self.set_toast(format!(
                            "Copied {} chars to clipboard",
                            copied.chars().count()
                        ));
                        return AppCommand::CopyToClipboard { text: copied };
                    }
                }
                AppCommand::None
            }
            KeyInput::Char('?') => {
                self.copen_open = false;
                self.settings_open = false;
                self.help_open = true;
                self.help_scroll = 0;
                AppCommand::Redraw
            }
            KeyInput::Char('g') => {
                self.pending_count = count;
                self.pending_chord = Some('g');
                AppCommand::Redraw
            }
            KeyInput::Char('m') => {
                self.pending_chord = Some('m');
                AppCommand::Redraw
            }
            KeyInput::Char('\'') => {
                self.pending_chord = Some('\'');
                AppCommand::Redraw
            }
            KeyInput::Char('I') => {
                self.invert_paper = !self.invert_paper;
                config.invert_paper = self.invert_paper;
                self.set_toast(if self.invert_paper {
                    "Dark paper (Invert) ON"
                } else {
                    "Dark paper (Invert) OFF"
                });
                AppCommand::Redraw
            }
            KeyInput::Char(']') => {
                self.pending_chord = Some(']');
                AppCommand::Redraw
            }
            KeyInput::Char('[') => {
                self.pending_chord = Some('[');
                AppCommand::Redraw
            }
            // Page navigation: J / K / G / PageDown / PageUp
            KeyInput::Char('J') | KeyInput::PageDown => {
                let step = count.unwrap_or(1);
                self.goto_page(doc, self.page_index.saturating_add(step))
            }
            KeyInput::Char('K') | KeyInput::PageUp => {
                let step = count.unwrap_or(1);
                self.goto_page(doc, self.page_index.saturating_sub(step))
            }
            KeyInput::Char('G') => {
                let target = match count {
                    Some(n) => n.saturating_sub(1),
                    None => doc.page_count().saturating_sub(1),
                };
                self.goto_page(doc, target)
            }
            // True 2D spatial vertical navigation: j / k (and Down / Up) go strictly down/up!
            KeyInput::Char('j') | KeyInput::Down => {
                let step = count.unwrap_or(1);
                for _ in 0..step {
                    self.move_field_vertical(doc, 1);
                }
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            KeyInput::Char('k') | KeyInput::Up => {
                let step = count.unwrap_or(1);
                for _ in 0..step {
                    self.move_field_vertical(doc, -1);
                }
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            // Sequential reading-order navigation: Tab / Shift-Tab
            KeyInput::Tab => {
                let step = count.unwrap_or(1);
                for _ in 0..step {
                    self.move_field_reading_order(doc, 1);
                }
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            KeyInput::BackTab => {
                let step = count.unwrap_or(1);
                for _ in 0..step {
                    self.move_field_reading_order(doc, -1);
                }
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            // True 2D spatial horizontal navigation: h / l (and Left / Right)
            KeyInput::Char('h') | KeyInput::Left => {
                let step = count.unwrap_or(1);
                for _ in 0..step {
                    self.move_field_horizontal(doc, -1);
                }
                AppCommand::Redraw
            }
            // Shift+H highlights the active PDF/OCR text selection using the last-selected highlighter color!
            KeyInput::Char('H') => {
                if self.highlight_active_text_selection(doc, config) {
                    AppCommand::Redraw
                } else {
                    AppCommand::None
                }
            }
            KeyInput::Char('l') | KeyInput::Right => {
                let step = count.unwrap_or(1);
                for _ in 0..step {
                    self.move_field_horizontal(doc, 1);
                }
                AppCommand::Redraw
            }
            // Insert / edit focused field or toggle checkbox
            KeyInput::Char('i') | KeyInput::Char('a') | KeyInput::Enter => self
                .enter_insert_mode(
                    doc,
                    matches!(key, KeyInput::Char('a') | KeyInput::Enter),
                    true,
                ),
            KeyInput::Char(' ') => {
                if let Some(fid) = self.focused_field.clone() {
                    if let Some(f) = doc
                        .pages
                        .get(self.page_index)
                        .and_then(|p| p.find_field(&fid))
                        .cloned()
                    {
                        if f.field_type == FieldType::Checkbox {
                            doc.execute(UndoAction::SetFieldChecked {
                                page_index: self.page_index,
                                field_id: fid,
                                old_checked: f.checked,
                                new_checked: !f.checked,
                                old_user_modified: f.user_modified,
                            });
                            return AppCommand::Redraw;
                        }
                    }
                }
                AppCommand::None
            }
            // Mode transitions
            KeyInput::Char('b') => {
                self.mode = AppMode::Navigate;
                self.pending_count = None;
                self.pending_chord = None;
                self.set_toast("NAV mode — hjkl/5j:pan  J/K:half-page  {/}:para  gg/G:top/end  Esc:Normal");
                AppCommand::Redraw
            }
            KeyInput::Char('p') => {
                // If focused on a non-checkbox text field in Normal mode, paste from OS clipboard
                // instead of entering Pen mode!
                let on_text_field = self
                    .focused_field
                    .as_ref()
                    .and_then(|fid| doc.pages.get(self.page_index)?.find_field(fid))
                    .is_some_and(|f| f.field_type != FieldType::Checkbox);
                if on_text_field {
                    self.text_box_normal = true;
                    self.pending_paste_before = false;
                    self.pending_paste_count = count.unwrap_or(1);
                    return AppCommand::RequestPaste;
                }
                self.clear_all_selections();
                self.mode = AppMode::Pen;
                AppCommand::Redraw
            }
            KeyInput::Char('P') => {
                let on_text_field = self
                    .focused_field
                    .as_ref()
                    .and_then(|fid| doc.pages.get(self.page_index)?.find_field(fid))
                    .is_some_and(|f| f.field_type != FieldType::Checkbox);
                if on_text_field {
                    self.text_box_normal = true;
                    self.pending_paste_before = true;
                    self.pending_paste_count = count.unwrap_or(1);
                    return AppCommand::RequestPaste;
                }
                AppCommand::None
            }
            KeyInput::Char('v') | KeyInput::Char('V') => {
                let linewise = matches!(key, KeyInput::Char('V'));
                let can_visual = self
                    .focused_field
                    .as_ref()
                    .and_then(|fid| doc.pages.get(self.page_index)?.find_field(fid))
                    .is_some_and(|f| f.field_type != FieldType::Checkbox);
                if can_visual {
                    let len = self
                        .focused_field
                        .as_ref()
                        .and_then(|fid| doc.pages.get(self.page_index)?.find_field(fid))
                        .map_or(0, |f| f.value.chars().count());
                    let cur = if len == 0 {
                        0
                    } else {
                        self.insert_cursor.min(len - 1)
                    };
                    self.insert_cursor = cur;
                    self.insert_selection_anchor = Some(cur);
                    self.visual_linewise = linewise;
                    self.pending_count = None;
                    self.pending_chord = None;
                    self.mode = AppMode::Visual;
                    self.set_toast(if linewise {
                        "-- VISUAL LINE --  hjkl/wbe:select  y:yank  d:delete  c:change  Esc:exit"
                    } else {
                        "-- VISUAL --  hjkl/wbe/0$:select  y:yank  d:delete  c:change  Esc:exit"
                    });
                } else {
                    self.set_toast("Focus a text box first to enter Vim Visual mode");
                }
                AppCommand::Redraw
            }
            KeyInput::Char(':') => {
                self.mode = AppMode::Command;
                self.command_buffer.clear();
                self.command_suggest_selected = 0;
                AppCommand::Redraw
            }
            // Vimium-style `f` hints + live cursor text-box placement
            KeyInput::Char('f') => {
                self.activate_f_hints_and_textbox(doc);
                AppCommand::Redraw
            }
            // `/` Search OCR & labels
            KeyInput::Char('/') => {
                self.search_input_active = true;
                self.search_query.clear();
                AppCommand::Redraw
            }
            KeyInput::Char('n') => self.jump_search_hit(true),
            KeyInput::Char('N') => self.jump_search_hit(false),
            // Zoom controls: `+` / `-` / `=`
            KeyInput::Char('+') => {
                self.zoom = (self.zoom * 1.15).min(4.0);
                AppCommand::Redraw
            }
            KeyInput::Char('-') => {
                self.zoom = (self.zoom / 1.15).max(0.35);
                AppCommand::Redraw
            }
            KeyInput::Char('=') | KeyInput::Char('0') => {
                self.zoom = 1.0;
                self.pan_x = 0.0;
                self.pan_y = 0.0;
                AppCommand::Redraw
            }
            // Unified Undo
            KeyInput::Char('u') => {
                if doc.undo() {
                    self.set_toast("Undo");
                } else {
                    self.set_toast("Already at oldest change");
                }
                AppCommand::Redraw
            }
            // Manual field creation (`o`)
            KeyInput::Char('o') => {
                let rect = self
                    .hover_page_pos
                    .map(|p| Rect::new(p.x, p.y, 160.0, 20.0))
                    .unwrap_or_else(|| Rect::new(72.0, 120.0, 180.0, 20.0));
                let field = FillableField::new(
                    self.page_index,
                    rect,
                    FieldType::SingleLineText,
                    FieldSource::Manual,
                );
                let fid = field.id.clone();
                doc.execute(UndoAction::AddField {
                    page_index: self.page_index,
                    field,
                });
                self.focused_field = Some(fid);
                self.set_toast("Added manual Fillable Field");
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    /// Dedicated **Text-Box Normal Mode** with full composable Vim grammar:
    /// - `[count][operator][count][motion | text-object]` (`d`, `c`, `y`, `dd`, `cc`, `yy`,
    ///   `dw`, `d3w`, `2d3w`, `d$`, `d0`, `d^`, `db`, `de`, `df<ch>`, `dt<ch>`, `dj`, `dk`,
    ///   `dG`, `dgg`, `d%`, `ciw`, `di"`, `da(`, `yi[`, `ca{`, ...)
    /// - Shortcuts: `D`, `C`, `Y`, `S`, `x`, `X`, `s`, `r<ch>`, `~`, `J`, `i`/`a`/`I`/`A`/`o`/`O`,
    ///   `v`/`V`, `u`/`Ctrl+R`, `p`/`P` (OS clipboard paste!), `:` (Command mode)
    /// - `Esc`: cancels pending operator/count, OR exits the text box completely to Document Normal mode!
    fn handle_text_box_normal_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        fid: FieldId,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        // Undo/Redo
        if let Some(is_redo) = Self::check_ctrl_undo_redo(&key, mods) {
            self.clear_text_vim_pending();
            if is_redo {
                if doc.redo() {
                    self.set_toast("Redo");
                }
            } else if doc.undo() {
                self.set_toast("Undo");
            }
            if let Some(len) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
                .map(|f| f.value.chars().count())
            {
                self.insert_cursor = self.insert_cursor.min(len.saturating_sub(1));
            }
            return AppCommand::Redraw;
        }
        // Ctrl+D deletes the focused text box cleanly
        if mods.ctrl && matches!(key, KeyInput::Char('d') | KeyInput::Char('D')) {
            self.clear_text_vim_pending();
            self.text_box_normal = false;
            if self.delete_focused_field(doc) {
                self.exit_to_idle();
                self.set_toast("Deleted text box (Ctrl+Z to undo)");
            }
            return AppCommand::Redraw;
        }
        // Ctrl+C copies focused field value
        if mods.ctrl && matches!(key, KeyInput::Char('c') | KeyInput::Char('C')) {
            if let Some(val) = self.focused_field_copy_text(doc) {
                self.set_toast(format!("Copied {} chars", val.chars().count()));
                return AppCommand::CopyToClipboard { text: val };
            }
            return AppCommand::None;
        }
        // Ctrl+V pastes from OS clipboard
        if mods.ctrl && matches!(key, KeyInput::Char('v') | KeyInput::Char('V')) {
            self.pending_paste_before = false;
            self.pending_paste_count = 1;
            return AppCommand::RequestPaste;
        }
        // Rich text formatting shortcuts even in Text-Box Normal mode
        if mods.ctrl && matches!(key, KeyInput::Char('b') | KeyInput::Char('B')) {
            self.toggle_text_bold(doc, config);
            return AppCommand::Redraw;
        }
        if mods.ctrl && matches!(key, KeyInput::Char('i') | KeyInput::Char('I')) {
            self.toggle_text_italic(doc, config);
            return AppCommand::Redraw;
        }
        if mods.ctrl && matches!(key, KeyInput::Char('u') | KeyInput::Char('U')) {
            self.toggle_text_underline(doc, config);
            return AppCommand::Redraw;
        }

        let Some((field_val, old_mod, is_multiline)) = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(&fid))
            .map(|f| {
                (
                    f.value.clone(),
                    f.user_modified,
                    matches!(
                        f.field_type,
                        FieldType::MultiLineText | FieldType::TableCell | FieldType::DrawingMathBox
                    ) || f.source == FieldSource::Manual,
                )
            })
        else {
            self.text_box_normal = false;
            self.clear_text_vim_pending();
            return AppCommand::Redraw;
        };

        let chars: Vec<char> = field_val.chars().collect();
        let len = chars.len();
        let max_idx = len.saturating_sub(1);
        let cur = if len == 0 { 0 } else { self.insert_cursor.min(max_idx) };
        self.insert_cursor = cur;

        // 1. Escape: cancel pending operator/count/chord first, OR leave text box completely!
        if key == KeyInput::Escape {
            if self.text_op.is_some()
                || self.pending_count.is_some()
                || self.text_motion_chord.is_some()
            {
                self.clear_text_vim_pending();
                return AppCommand::Redraw;
            }
            self.text_box_normal = false;
            self.clear_text_vim_pending();
            self.focused_field = None;
            self.pinned_popover_field = None;
            if self.vim_mode {
                self.mode = AppMode::Normal;
            } else {
                self.exit_to_idle();
            }
            return AppCommand::Redraw;
        }

        // 2. Complete pending motion/replace/text-object chord (`r<ch>`, `f/F/t/T<ch>`, `g<ch>`, `i/a<obj>`)
        if let Some(chord) = self.text_motion_chord.take() {
            let op = self.text_op.take();
            let total_count = self
                .text_op_count
                .take()
                .unwrap_or(1)
                .saturating_mul(self.pending_count.take().unwrap_or(1))
                .max(1);
            match chord {
                'r' => {
                    if let KeyInput::Char(rep) = key {
                        if len > 0 && cur < len {
                            let end = (cur + total_count).min(len);
                            let mut next = chars.clone();
                            for c in &mut next[cur..end] {
                                if *c != '\n' {
                                    *c = rep;
                                }
                            }
                            let new_val: String = next.into_iter().collect();
                            doc.execute(UndoAction::SetFieldValue {
                                page_index: self.page_index,
                                field_id: fid,
                                old_value: field_val,
                                new_value: new_val,
                                old_user_modified: old_mod,
                            });
                            self.last_text_edit = Some(LastTextEdit::ReplaceChar {
                                count: total_count,
                                ch: rep,
                            });
                            self.insert_cursor = end.saturating_sub(1);
                        }
                    }
                    return AppCommand::Redraw;
                }
                'f' | 'F' | 't' | 'T' => {
                    if let KeyInput::Char(target) = key {
                        self.last_char_find = Some((chord, target));
                        if let Some(dest) =
                            vim_find_char_on_line(&chars, cur, chord, target, total_count)
                        {
                            if let Some(op_c) = op {
                                let (lo, hi) = if dest >= cur {
                                    (cur, (dest + 1).min(len))
                                } else {
                                    (dest, cur)
                                };
                                let rec = LastTextEdit::CharFindOp {
                                    op: op_c,
                                    kind: chord,
                                    target,
                                    count: total_count,
                                    inserted: String::new(),
                                };
                                return self.apply_text_operator_recorded(
                                    doc, &fid, &field_val, old_mod, op_c, lo, hi, false, Some(rec),
                                );
                            } else {
                                self.insert_cursor = dest;
                            }
                        }
                    }
                    return AppCommand::Redraw;
                }
                'g' => {
                    if key == KeyInput::Char('g') {
                        let target_line = if total_count > 1 { total_count - 1 } else { 0 };
                        let dest = vim_line_start_by_index(&chars, target_line);
                        if let Some(op_c) = op {
                            let (lo, hi) = vim_linewise_range(&chars, cur, dest);
                            return self.apply_text_operator(
                                doc, &fid, &field_val, old_mod, op_c, lo, hi, true,
                            );
                        } else {
                            self.insert_cursor = dest;
                        }
                    }
                    return AppCommand::Redraw;
                }
                'i' | 'a' => {
                    if let (Some(op_c), KeyInput::Char(obj)) = (op, key) {
                        if let Some((lo, hi)) =
                            vim_text_object_range(&chars, cur, chord == 'a', obj)
                        {
                            let rec = LastTextEdit::TextObjectOp {
                                op: op_c,
                                around: chord == 'a',
                                obj,
                                inserted: String::new(),
                            };
                            return self.apply_text_operator_recorded(
                                doc, &fid, &field_val, old_mod, op_c, lo, hi, false, Some(rec),
                            );
                        }
                    }
                    return AppCommand::Redraw;
                }
                _ => return AppCommand::Redraw,
            }
        }

        // 3. Accumulate numeric count prefix (`1`–`9`, or `0` after a digit)
        if let KeyInput::Char(c) = key {
            if c.is_ascii_digit() && !(c == '0' && self.pending_count.is_none()) {
                let d = (c as u8 - b'0') as usize;
                self.pending_count = Some(
                    self.pending_count
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(d)
                        .min(9999),
                );
                return AppCommand::Redraw;
            }
        }

        // 4. Operator-pending state (`d`, `c`, `y`)!
        if let Some(op_c) = self.text_op {
            // Text-object prefix (`diw`, `ci"`, `da(`, `yi[`, ...)
            if matches!(key, KeyInput::Char('i') | KeyInput::Char('a')) {
                self.text_motion_chord = match key {
                    KeyInput::Char('i') => Some('i'),
                    _ => Some('a'),
                };
                return AppCommand::Redraw;
            }
            // Chorded motion after operator (`df`, `dt`, `dgg`, ...)
            if let KeyInput::Char(ch @ ('g' | 'f' | 'F' | 't' | 'T')) = key {
                self.text_motion_chord = Some(ch);
                return AppCommand::Redraw;
            }

            let op = self.text_op.take().unwrap();
            let count = self
                .text_op_count
                .take()
                .unwrap_or(1)
                .saturating_mul(self.pending_count.take().unwrap_or(1))
                .max(1);

            // Doubled operator: `dd`, `cc`, `yy` -> operate on `count` whole lines!
            if key == KeyInput::Char(op) {
                let (lo, hi) = vim_count_lines_range(&chars, cur, count);
                let rec = LastTextEdit::LineOp {
                    op,
                    count,
                    inserted: String::new(),
                };
                return self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, op, lo, hi, true, Some(rec),
                );
            }

            // Operator + direct motion (`dw`, `d3w`, `d$`, `d0`, `d^`, `db`, `de`, `dj`, `dk`, `dG`, `d%`, ...)
            if let Some((lo, hi, linewise)) =
                vim_operator_motion_range(&chars, cur, key.clone(), count, op == 'c', self.last_char_find)
            {
                let rec = LastTextEdit::MotionOp {
                    op,
                    motion: key,
                    count,
                    inserted: String::new(),
                };
                return self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, op, lo, hi, linewise, Some(rec),
                );
            }
            let _ = op_c;
            return AppCommand::Redraw;
        }

        // 5. Normal (non-operator-pending) commands inside the text box
        let raw_count = self.pending_count.take();
        let count = raw_count.unwrap_or(1).max(1);
        match key {
            // Start composable operators: `d`, `c`, `y`
            KeyInput::Char(op @ ('d' | 'c' | 'y')) => {
                self.text_op = Some(op);
                self.text_op_count = raw_count;
                AppCommand::Redraw
            }
            // Start motion / replace chords: `g`, `f`, `F`, `t`, `T`, `r`
            KeyInput::Char(ch @ ('g' | 'f' | 'F' | 't' | 'T' | 'r')) => {
                self.text_op_count = raw_count;
                self.text_motion_chord = Some(ch);
                AppCommand::Redraw
            }
            // Repeat char find (`;` / `,`)
            KeyInput::Char(';') | KeyInput::Char(',') => {
                if let Some((kind, target)) = self.last_char_find {
                    let eff = if key == KeyInput::Char(',') {
                        match kind {
                            'f' => 'F',
                            'F' => 'f',
                            't' => 'T',
                            _ => 't',
                        }
                    } else {
                        kind
                    };
                    if let Some(dest) = vim_find_char_on_line(&chars, cur, eff, target, count) {
                        self.insert_cursor = dest;
                    }
                }
                AppCommand::Redraw
            }
            // Motions inside text box
            KeyInput::Char('h') | KeyInput::Left => {
                let (lstart, _) = vim_line_bounds(&chars, cur);
                self.insert_cursor = cur.saturating_sub(count).max(lstart);
                AppCommand::Redraw
            }
            KeyInput::Char('l') | KeyInput::Right => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                let line_max = lend.saturating_sub(1).max(vim_line_bounds(&chars, cur).0);
                self.insert_cursor = (cur + count).min(line_max).min(max_idx);
                AppCommand::Redraw
            }
            KeyInput::Char('j') | KeyInput::Down => {
                let mut pos = cur;
                for _ in 0..count {
                    pos = move_cursor_vertical_line(&field_val, pos, 1);
                }
                self.insert_cursor = pos.min(max_idx);
                AppCommand::Redraw
            }
            KeyInput::Char('k') | KeyInput::Up => {
                let mut pos = cur;
                for _ in 0..count {
                    pos = move_cursor_vertical_line(&field_val, pos, -1);
                }
                self.insert_cursor = pos.min(max_idx);
                AppCommand::Redraw
            }
            KeyInput::Char('w') | KeyInput::Char('W') => {
                let big = key == KeyInput::Char('W');
                let mut pos = cur;
                for _ in 0..count {
                    pos = vim_next_word_start(&chars, pos, big);
                }
                self.insert_cursor = pos.min(max_idx);
                AppCommand::Redraw
            }
            KeyInput::Char('b') | KeyInput::Char('B') => {
                let big = key == KeyInput::Char('B');
                let mut pos = cur;
                for _ in 0..count {
                    pos = vim_prev_word_start(&chars, pos, big);
                }
                self.insert_cursor = pos;
                AppCommand::Redraw
            }
            KeyInput::Char('e') | KeyInput::Char('E') => {
                let big = key == KeyInput::Char('E');
                let mut pos = cur;
                for _ in 0..count {
                    pos = vim_word_end(&chars, pos, big);
                }
                self.insert_cursor = pos.min(max_idx);
                AppCommand::Redraw
            }
            KeyInput::Char('0') | KeyInput::Home => {
                self.insert_cursor = vim_line_bounds(&chars, cur).0;
                AppCommand::Redraw
            }
            KeyInput::Char('^') => {
                self.insert_cursor = vim_first_non_blank(&chars, cur);
                AppCommand::Redraw
            }
            KeyInput::Char('$') | KeyInput::End => {
                let (lstart, lend) = vim_line_bounds(&chars, cur);
                self.insert_cursor = lend.saturating_sub(1).max(lstart).min(max_idx);
                AppCommand::Redraw
            }
            KeyInput::Char('G') => {
                if let Some(n) = raw_count {
                    self.insert_cursor = vim_line_start_by_index(&chars, n.saturating_sub(1));
                } else {
                    self.insert_cursor = max_idx;
                }
                AppCommand::Redraw
            }
            KeyInput::Char('%') => {
                if let Some(dest) = vim_matching_bracket(&chars, cur) {
                    self.insert_cursor = dest;
                }
                AppCommand::Redraw
            }
            KeyInput::Char('{') => {
                let mut pos = cur;
                for _ in 0..count {
                    pos = vim_paragraph_motion(&chars, pos, false);
                }
                self.insert_cursor = pos;
                AppCommand::Redraw
            }
            KeyInput::Char('}') => {
                let mut pos = cur;
                for _ in 0..count {
                    pos = vim_paragraph_motion(&chars, pos, true);
                }
                self.insert_cursor = pos.min(max_idx);
                AppCommand::Redraw
            }
            // Dot-repeat (`.`): replays the last Text-Box Normal edit (with optional count override!)
            KeyInput::Char('.') => {
                return self.replay_last_text_edit(doc, &fid, raw_count);
            }
            // Shortcuts: `D` (`d$`), `C` (`c$`), `Y` (`yy`), `S` (`cc`)
            KeyInput::Char('D') => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                let rec = LastTextEdit::DeleteToEol {
                    change: false,
                    inserted: String::new(),
                };
                self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, 'd', cur, lend, false, Some(rec),
                )
            }
            KeyInput::Char('C') => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                let rec = LastTextEdit::DeleteToEol {
                    change: true,
                    inserted: String::new(),
                };
                self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, 'c', cur, lend, false, Some(rec),
                )
            }
            KeyInput::Char('Y') => {
                let (lo, hi) = vim_count_lines_range(&chars, cur, count);
                self.apply_text_operator(doc, &fid, &field_val, old_mod, 'y', lo, hi, true)
            }
            KeyInput::Char('S') => {
                let (lo, hi) = vim_count_lines_range(&chars, cur, count);
                let rec = LastTextEdit::LineOp {
                    op: 'c',
                    count,
                    inserted: String::new(),
                };
                self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, 'c', lo, hi, true, Some(rec),
                )
            }
            // Char edits: `x`, `X`, `s`, `~`, `J`
            KeyInput::Char('x') | KeyInput::Delete => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                let hi = (cur + count).min(lend);
                let rec = LastTextEdit::DeleteChar {
                    count,
                    backward: false,
                    change: false,
                    inserted: String::new(),
                };
                self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, 'd', cur, hi, false, Some(rec),
                )
            }
            KeyInput::Char('X') | KeyInput::Backspace => {
                let (lstart, _) = vim_line_bounds(&chars, cur);
                let lo = cur.saturating_sub(count).max(lstart);
                let rec = LastTextEdit::DeleteChar {
                    count,
                    backward: true,
                    change: false,
                    inserted: String::new(),
                };
                self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, 'd', lo, cur, false, Some(rec),
                )
            }
            KeyInput::Char('s') => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                let hi = (cur + count).min(lend);
                let rec = LastTextEdit::DeleteChar {
                    count,
                    backward: false,
                    change: true,
                    inserted: String::new(),
                };
                self.apply_text_operator_recorded(
                    doc, &fid, &field_val, old_mod, 'c', cur, hi, false, Some(rec),
                )
            }
            KeyInput::Char('~') => {
                if len > 0 && cur < len {
                    let (_, lend) = vim_line_bounds(&chars, cur);
                    let hi = (cur + count).min(lend);
                    let mut next = chars.clone();
                    for c in &mut next[cur..hi] {
                        if c.is_lowercase() {
                            if let Some(u) = c.to_uppercase().next() {
                                *c = u;
                            }
                        } else if c.is_uppercase() {
                            if let Some(l) = c.to_lowercase().next() {
                                *c = l;
                            }
                        }
                    }
                    let new_val: String = next.into_iter().collect();
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid,
                        old_value: field_val,
                        new_value: new_val,
                        old_user_modified: old_mod,
                    });
                    self.last_text_edit = Some(LastTextEdit::ToggleCase { count });
                    self.insert_cursor = hi.min(lend.saturating_sub(1));
                }
                AppCommand::Redraw
            }
            KeyInput::Char('J') => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                if lend < len && chars[lend] == '\n' {
                    let mut skip = lend + 1;
                    while skip < len && (chars[skip] == ' ' || chars[skip] == '\t') {
                        skip += 1;
                    }
                    let mut new_val = String::with_capacity(field_val.len());
                    for &c in &chars[..lend] {
                        new_val.push(c);
                    }
                    if lend > 0 && chars[lend - 1] != ' ' {
                        new_val.push(' ');
                    }
                    for &c in &chars[skip..] {
                        new_val.push(c);
                    }
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid,
                        old_value: field_val,
                        new_value: new_val,
                        old_user_modified: old_mod,
                    });
                    self.last_text_edit = Some(LastTextEdit::JoinLines { count });
                    self.insert_cursor = lend;
                }
                AppCommand::Redraw
            }
            // OS Clipboard Paste (`p` after cursor, `P` before cursor) — NEVER enters Pen mode!
            KeyInput::Char('p') => {
                self.pending_paste_before = false;
                self.pending_paste_count = count;
                AppCommand::RequestPaste
            }
            KeyInput::Char('P') => {
                self.pending_paste_before = true;
                self.pending_paste_count = count;
                AppCommand::RequestPaste
            }
            // Enter Insert Mode at cursor (`i`), after (`a`), line start (`I`), line end (`A`),
            // new line below (`o`), new line above (`O`)
            KeyInput::Char('i') => {
                let cmd = self.enter_insert_mode(doc, false, false);
                self.insert_cursor = cur;
                self.text_box_normal = false;
                self.start_recording_insert(
                    LastTextEdit::InsertText {
                        entry: 'i',
                        inserted: String::new(),
                    },
                    cur,
                    field_val,
                );
                cmd
            }
            KeyInput::Char('a') => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                let after = if len == 0 || cur >= lend { cur } else { cur + 1 };
                let cmd = self.enter_insert_mode(doc, false, false);
                self.insert_cursor = after.min(len);
                self.text_box_normal = false;
                self.start_recording_insert(
                    LastTextEdit::InsertText {
                        entry: 'a',
                        inserted: String::new(),
                    },
                    self.insert_cursor,
                    field_val,
                );
                cmd
            }
            KeyInput::Char('I') => {
                let pos = vim_first_non_blank(&chars, cur);
                let cmd = self.enter_insert_mode(doc, false, false);
                self.insert_cursor = pos;
                self.text_box_normal = false;
                self.start_recording_insert(
                    LastTextEdit::InsertText {
                        entry: 'I',
                        inserted: String::new(),
                    },
                    pos,
                    field_val,
                );
                cmd
            }
            KeyInput::Char('A') => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                let cmd = self.enter_insert_mode(doc, false, false);
                self.insert_cursor = lend;
                self.text_box_normal = false;
                self.start_recording_insert(
                    LastTextEdit::InsertText {
                        entry: 'A',
                        inserted: String::new(),
                    },
                    lend,
                    field_val,
                );
                cmd
            }
            KeyInput::Char('o') => {
                if is_multiline {
                    let (_, lend) = vim_line_bounds(&chars, cur);
                    let mut new_val = String::with_capacity(field_val.len() + 1);
                    for &c in &chars[..lend] {
                        new_val.push(c);
                    }
                    new_val.push('\n');
                    for &c in &chars[lend..] {
                        new_val.push(c);
                    }
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid,
                        old_value: field_val,
                        new_value: new_val.clone(),
                        old_user_modified: old_mod,
                    });
                    let cmd = self.enter_insert_mode(doc, false, false);
                    self.insert_cursor = lend + 1;
                    self.text_box_normal = false;
                    self.start_recording_insert(
                        LastTextEdit::InsertText {
                            entry: 'o',
                            inserted: String::new(),
                        },
                        lend + 1,
                        new_val,
                    );
                    cmd
                } else {
                    let cmd = self.enter_insert_mode(doc, true, false);
                    self.text_box_normal = false;
                    cmd
                }
            }
            KeyInput::Char('O') => {
                if is_multiline {
                    let (lstart, _) = vim_line_bounds(&chars, cur);
                    let mut new_val = String::with_capacity(field_val.len() + 1);
                    for &c in &chars[..lstart] {
                        new_val.push(c);
                    }
                    new_val.push('\n');
                    for &c in &chars[lstart..] {
                        new_val.push(c);
                    }
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid,
                        old_value: field_val,
                        new_value: new_val.clone(),
                        old_user_modified: old_mod,
                    });
                    let cmd = self.enter_insert_mode(doc, false, false);
                    self.insert_cursor = lstart;
                    self.text_box_normal = false;
                    self.start_recording_insert(
                        LastTextEdit::InsertText {
                            entry: 'O',
                            inserted: String::new(),
                        },
                        lstart,
                        new_val,
                    );
                    cmd
                } else {
                    let cmd = self.enter_insert_mode(doc, false, false);
                    self.insert_cursor = 0;
                    self.text_box_normal = false;
                    cmd
                }
            }
            // Visual mode inside text box
            KeyInput::Char('v') | KeyInput::Char('V') => {
                self.insert_selection_anchor = Some(cur);
                self.visual_linewise = key == KeyInput::Char('V');
                self.mode = AppMode::Visual;
                self.set_toast(if self.visual_linewise {
                    "-- VISUAL LINE --  hjkl/wbe:select  y:yank  d:delete  c:change  p:paste  Esc:Normal"
                } else {
                    "-- VISUAL --  hjkl/wbe/0$:select  y:yank  d:delete  c:change  p:paste  Esc:Normal"
                });
                AppCommand::Redraw
            }
            // Undo inside Text-Box Normal mode
            KeyInput::Char('u') => {
                if doc.undo() {
                    self.set_toast("Undo");
                } else {
                    self.set_toast("Already at oldest change");
                }
                if let Some(nlen) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(&fid))
                    .map(|f| f.value.chars().count())
                {
                    self.insert_cursor = self.insert_cursor.min(nlen.saturating_sub(1));
                }
                AppCommand::Redraw
            }
            // Command mode (`:w`, `:q`, etc.) directly from Text-Box Normal mode
            KeyInput::Char(':') => {
                self.mode = AppMode::Command;
                self.command_buffer.clear();
                self.command_suggest_selected = 0;
                AppCommand::Redraw
            }
            // Tab / Shift+Tab jumps cleanly to the next/prev field
            KeyInput::Tab => {
                self.text_box_normal = false;
                let prev_page = self.page_index;
                self.move_field_reading_order(doc, 1);
                if self.page_index != prev_page {
                    AppCommand::PageChanged {
                        page_index: self.page_index,
                    }
                } else {
                    AppCommand::Redraw
                }
            }
            KeyInput::BackTab => {
                self.text_box_normal = false;
                let prev_page = self.page_index;
                self.move_field_reading_order(doc, -1);
                if self.page_index != prev_page {
                    AppCommand::PageChanged {
                        page_index: self.page_index,
                    }
                } else {
                    AppCommand::Redraw
                }
            }
            _ => AppCommand::None,
        }
    }

    fn start_recording_insert(&mut self, template: LastTextEdit, start_cursor: usize, base_val: String) {
        self.recording_text_edit = Some((template, start_cursor, base_val));
    }

    fn finish_recording_insert(&mut self, final_val: &str, final_cursor: usize) {
        let Some((mut edit, start_cursor, base_val)) = self.recording_text_edit.take() else {
            return;
        };
        let base_chars: Vec<char> = base_val.chars().collect();
        let final_chars: Vec<char> = final_val.chars().collect();
        let inserted = if final_cursor >= start_cursor && final_cursor <= final_chars.len() {
            final_chars[start_cursor..final_cursor].iter().collect()
        } else if final_chars.len() > base_chars.len() && start_cursor <= final_chars.len() {
            let delta = final_chars.len() - base_chars.len();
            let end = (start_cursor + delta).min(final_chars.len());
            final_chars[start_cursor..end].iter().collect()
        } else {
            String::new()
        };
        match &mut edit {
            LastTextEdit::LineOp { inserted: ins, .. }
            | LastTextEdit::MotionOp { inserted: ins, .. }
            | LastTextEdit::TextObjectOp { inserted: ins, .. }
            | LastTextEdit::CharFindOp { inserted: ins, .. }
            | LastTextEdit::DeleteToEol { inserted: ins, .. }
            | LastTextEdit::DeleteChar { inserted: ins, .. }
            | LastTextEdit::InsertText { inserted: ins, .. } => {
                *ins = inserted;
            }
            _ => {}
        }
        self.last_text_edit = Some(edit);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_text_operator(
        &mut self,
        doc: &mut Document,
        fid: &FieldId,
        field_val: &str,
        old_mod: bool,
        op: char,
        lo: usize,
        hi: usize,
        linewise: bool,
    ) -> AppCommand {
        self.apply_text_operator_recorded(doc, fid, field_val, old_mod, op, lo, hi, linewise, None)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_text_operator_recorded(
        &mut self,
        doc: &mut Document,
        fid: &FieldId,
        field_val: &str,
        old_mod: bool,
        op: char,
        lo: usize,
        hi: usize,
        linewise: bool,
        recorded: Option<LastTextEdit>,
    ) -> AppCommand {
        let chars: Vec<char> = field_val.chars().collect();
        let len = chars.len();
        let lo = lo.min(len);
        let hi = hi.min(len);
        if hi <= lo {
            if op == 'c' {
                let cmd = self.enter_insert_mode(doc, false, false);
                self.insert_cursor = lo;
                self.text_box_normal = false;
                if let Some(rec) = recorded {
                    self.start_recording_insert(rec, lo, field_val.to_string());
                }
                return cmd;
            }
            return AppCommand::Redraw;
        }
        let mut extracted: String = chars[lo..hi].iter().collect();
        if linewise && !extracted.ends_with('\n') {
            extracted.push('\n');
        }
        if op == 'y' {
            self.set_toast(format!("Yanked {} chars", extracted.chars().count()));
            return AppCommand::CopyToClipboard { text: extracted };
        }
        // Delete (`d`) or Change (`c`)
        let (del_lo, del_hi) = if op == 'c' && linewise {
            // `cc` keeps the line's newline so the user types directly on that line!
            let trim_hi = if hi > lo && chars[hi - 1] == '\n' {
                hi - 1
            } else {
                hi
            };
            (lo, trim_hi)
        } else if linewise && hi == len && lo > 0 && chars[lo - 1] == '\n' {
            // Deleting the last line also strips the preceding newline cleanly
            (lo - 1, hi)
        } else {
            (lo, hi)
        };
        let mut new_val = String::with_capacity(field_val.len());
        for &c in &chars[..del_lo] {
            new_val.push(c);
        }
        for &c in &chars[del_hi..] {
            new_val.push(c);
        }
        let new_len = new_val.chars().count();
        doc.execute(UndoAction::SetFieldValue {
            page_index: self.page_index,
            field_id: fid.clone(),
            old_value: field_val.to_string(),
            new_value: new_val.clone(),
            old_user_modified: old_mod,
        });
        if op == 'c' {
            let cmd = self.enter_insert_mode(doc, false, false);
            self.insert_cursor = del_lo.min(new_len);
            self.text_box_normal = false;
            if let Some(rec) = recorded {
                self.start_recording_insert(rec, self.insert_cursor, new_val);
            }
            let _ = cmd;
            return AppCommand::CopyToClipboard { text: extracted };
        }
        if let Some(rec) = recorded {
            self.last_text_edit = Some(rec);
        }
        self.insert_cursor = if new_len == 0 {
            0
        } else {
            del_lo.min(new_len - 1)
        };
        self.set_toast(format!("Deleted {} chars", extracted.chars().count()));
        AppCommand::CopyToClipboard { text: extracted }
    }

    /// Replays `self.last_text_edit` (Vim `.` dot-repeat) cleanly as a single undoable step.
    fn replay_last_text_edit(
        &mut self,
        doc: &mut Document,
        fid: &FieldId,
        count_override: Option<usize>,
    ) -> AppCommand {
        let Some(edit) = self.last_text_edit.clone() else {
            return AppCommand::None;
        };
        let Some((field_val, old_mod)) = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(fid))
            .map(|f| (f.value.clone(), f.user_modified))
        else {
            return AppCommand::None;
        };
        let chars: Vec<char> = field_val.chars().collect();
        let len = chars.len();
        let cur = if len == 0 { 0 } else { self.insert_cursor.min(len - 1) };

        let apply_replace = |this: &mut Self,
                             doc: &mut Document,
                             del_lo: usize,
                             del_hi: usize,
                             ins: &str,
                             linewise: bool,
                             is_change: bool| {
            let (dlo, dhi) = if is_change && linewise {
                let trim_hi = if del_hi > del_lo && chars[del_hi - 1] == '\n' {
                    del_hi - 1
                } else {
                    del_hi
                };
                (del_lo, trim_hi)
            } else if linewise && del_hi == len && del_lo > 0 && chars[del_lo - 1] == '\n' {
                (del_lo - 1, del_hi)
            } else {
                (del_lo, del_hi)
            };
            let mut next = String::with_capacity(field_val.len() + ins.len());
            for &c in &chars[..dlo.min(len)] {
                next.push(c);
            }
            next.push_str(ins);
            for &c in &chars[dhi.min(len)..] {
                next.push(c);
            }
            let nlen = next.chars().count();
            doc.execute(UndoAction::SetFieldValue {
                page_index: this.page_index,
                field_id: fid.clone(),
                old_value: field_val.clone(),
                new_value: next,
                old_user_modified: old_mod,
            });
            let end_pos = dlo + ins.chars().count();
            this.insert_cursor = if nlen == 0 {
                0
            } else if is_change && !ins.is_empty() {
                end_pos.saturating_sub(1).min(nlen - 1)
            } else {
                dlo.min(nlen - 1)
            };
        };

        match edit {
            LastTextEdit::LineOp { op, count, inserted } => {
                let c = count_override.unwrap_or(count).max(1);
                let (lo, hi) = vim_count_lines_range(&chars, cur, c);
                apply_replace(self, doc, lo, hi, if op == 'c' { &inserted } else { "" }, true, op == 'c');
            }
            LastTextEdit::MotionOp {
                op,
                motion,
                count,
                inserted,
            } => {
                let c = count_override.unwrap_or(count).max(1);
                if let Some((lo, hi, lw)) =
                    vim_operator_motion_range(&chars, cur, motion, c, op == 'c', self.last_char_find)
                {
                    apply_replace(self, doc, lo, hi, if op == 'c' { &inserted } else { "" }, lw, op == 'c');
                }
            }
            LastTextEdit::TextObjectOp {
                op,
                around,
                obj,
                inserted,
            } => {
                if let Some((lo, hi)) = vim_text_object_range(&chars, cur, around, obj) {
                    apply_replace(self, doc, lo, hi, if op == 'c' { &inserted } else { "" }, false, op == 'c');
                }
            }
            LastTextEdit::CharFindOp {
                op,
                kind,
                target,
                count,
                inserted,
            } => {
                let c = count_override.unwrap_or(count).max(1);
                if let Some(dest) = vim_find_char_on_line(&chars, cur, kind, target, c) {
                    let (lo, hi) = if dest >= cur {
                        (cur, (dest + 1).min(len))
                    } else {
                        (dest, cur)
                    };
                    apply_replace(self, doc, lo, hi, if op == 'c' { &inserted } else { "" }, false, op == 'c');
                }
            }
            LastTextEdit::DeleteToEol { change, inserted } => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                apply_replace(self, doc, cur, lend, if change { &inserted } else { "" }, false, change);
            }
            LastTextEdit::DeleteChar {
                count,
                backward,
                change,
                inserted,
            } => {
                let c = count_override.unwrap_or(count).max(1);
                let (lstart, lend) = vim_line_bounds(&chars, cur);
                let (lo, hi) = if backward {
                    (cur.saturating_sub(c).max(lstart), cur)
                } else {
                    (cur, (cur + c).min(lend))
                };
                apply_replace(self, doc, lo, hi, if change { &inserted } else { "" }, false, change);
            }
            LastTextEdit::ReplaceChar { count, ch } => {
                if len > 0 && cur < len {
                    let c = count_override.unwrap_or(count).max(1);
                    let end = (cur + c).min(len);
                    let mut next = chars.clone();
                    for x in &mut next[cur..end] {
                        if *x != '\n' {
                            *x = ch;
                        }
                    }
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid.clone(),
                        old_value: field_val,
                        new_value: next.into_iter().collect(),
                        old_user_modified: old_mod,
                    });
                    self.insert_cursor = end.saturating_sub(1);
                }
            }
            LastTextEdit::ToggleCase { count } => {
                if len > 0 && cur < len {
                    let c = count_override.unwrap_or(count).max(1);
                    let (_, lend) = vim_line_bounds(&chars, cur);
                    let hi = (cur + c).min(lend);
                    let mut next = chars.clone();
                    for x in &mut next[cur..hi] {
                        if x.is_lowercase() {
                            if let Some(u) = x.to_uppercase().next() {
                                *x = u;
                            }
                        } else if x.is_uppercase() {
                            if let Some(l) = x.to_lowercase().next() {
                                *x = l;
                            }
                        }
                    }
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid.clone(),
                        old_value: field_val,
                        new_value: next.into_iter().collect(),
                        old_user_modified: old_mod,
                    });
                    self.insert_cursor = hi.min(lend.saturating_sub(1));
                }
            }
            LastTextEdit::JoinLines { .. } => {
                let (_, lend) = vim_line_bounds(&chars, cur);
                if lend < len && chars[lend] == '\n' {
                    let mut skip = lend + 1;
                    while skip < len && (chars[skip] == ' ' || chars[skip] == '\t') {
                        skip += 1;
                    }
                    let mut next = String::with_capacity(field_val.len());
                    for &c in &chars[..lend] {
                        next.push(c);
                    }
                    if lend > 0 && chars[lend - 1] != ' ' {
                        next.push(' ');
                    }
                    for &c in &chars[skip..] {
                        next.push(c);
                    }
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid.clone(),
                        old_value: field_val,
                        new_value: next,
                        old_user_modified: old_mod,
                    });
                    self.insert_cursor = lend;
                }
            }
            LastTextEdit::InsertText { entry, inserted } => {
                let (lstart, lend) = vim_line_bounds(&chars, cur);
                let (pos, payload) = match entry {
                    'a' => (if len == 0 || cur >= lend { cur } else { cur + 1 }, inserted),
                    'I' => (vim_first_non_blank(&chars, cur), inserted),
                    'A' => (lend, inserted),
                    'o' => (lend, format!("\n{inserted}")),
                    'O' => (lstart, format!("{inserted}\n")),
                    _ => (cur, inserted),
                };
                apply_replace(self, doc, pos, pos, &payload, false, true);
            }
            LastTextEdit::Paste {
                before,
                count,
                text,
            } => {
                let c = count_override.unwrap_or(count).max(1);
                let repeated = text.repeat(c);
                let (_, lend) = vim_line_bounds(&chars, cur);
                let pos = if before {
                    cur
                } else if len == 0 || cur >= lend {
                    cur
                } else {
                    cur + 1
                };
                apply_replace(self, doc, pos, pos, &repeated, false, true);
            }
        }
        AppCommand::Redraw
    }

    fn handle_insert_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        let Some(fid) = self.focused_field.clone() else {
            self.exit_to_idle();
            return AppCommand::Redraw;
        };

        // Ctrl+Z (Undo) / Ctrl+Shift+Z / Ctrl+Y / Ctrl+R (Redo) inside Insert mode
        if let Some(is_redo) = Self::check_ctrl_undo_redo(&key, mods) {
            self.commit_insert_undo(doc);
            if is_redo {
                if doc.redo() {
                    self.set_toast("Redo");
                } else {
                    self.set_toast("Already at newest change");
                }
            } else if doc.undo() {
                self.set_toast("Undo");
            } else {
                self.set_toast("Already at oldest change");
            }
            if let Some(f) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
            {
                self.insert_cursor = f.value.chars().count();
                self.insert_original_value = Some((fid, f.value.clone(), f.user_modified));
            }
            return AppCommand::Redraw;
        }

        // Ctrl+A selects all text inside the focused text field
        if mods.ctrl && matches!(key, KeyInput::Char('a') | KeyInput::Char('A')) {
            if let Some(len) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
                .map(|f| f.value.chars().count())
            {
                self.insert_selection_anchor = Some(0);
                self.insert_cursor = len;
            }
            return AppCommand::Redraw;
        }

        // Ctrl+C copies selected substring (or whole focused field); Ctrl+X cuts; Ctrl+V pastes
        if mods.ctrl && matches!(key, KeyInput::Char('c') | KeyInput::Char('C')) {
            if let Some(val) = self.focused_field_copy_text(doc) {
                self.set_toast(format!("Copied {} chars to clipboard", val.chars().count()));
                return AppCommand::CopyToClipboard { text: val };
            }
            return AppCommand::None;
        }
        if mods.ctrl && matches!(key, KeyInput::Char('x') | KeyInput::Char('X')) {
            if let Some(val) = self.cut_focused_field_selection(doc) {
                return AppCommand::CopyToClipboard { text: val };
            }
            return AppCommand::None;
        }
        if mods.ctrl && matches!(key, KeyInput::Char('v') | KeyInput::Char('V')) {
            return AppCommand::RequestPaste;
        }
        // Ctrl+D deletes the focused text box cleanly (single Undo step)
        if mods.ctrl && matches!(key, KeyInput::Char('d') | KeyInput::Char('D')) {
            self.ime_preedit = None;
            self.insert_selection_anchor = None;
            self.insert_text_dragging = false;
            if self.delete_focused_field(doc) {
                self.set_toast("Deleted text box (Ctrl+Z to undo)");
            }
            return AppCommand::Redraw;
        }
        // Rich text formatting shortcuts while editing a text box: Ctrl+B (Bold), Ctrl+I (Italic), Ctrl+U (Underline)
        if mods.ctrl && matches!(key, KeyInput::Char('b') | KeyInput::Char('B')) {
            self.toggle_text_bold(doc, config);
            return AppCommand::Redraw;
        }
        if mods.ctrl && matches!(key, KeyInput::Char('i') | KeyInput::Char('I')) {
            self.toggle_text_italic(doc, config);
            return AppCommand::Redraw;
        }
        if mods.ctrl && matches!(key, KeyInput::Char('u') | KeyInput::Char('U')) {
            self.toggle_text_underline(doc, config);
            return AppCommand::Redraw;
        }

        // Do not insert literal characters when Ctrl or Alt is held
        if (mods.ctrl || mods.alt) && matches!(key, KeyInput::Char(_)) {
            return AppCommand::None;
        }

        match key {
            KeyInput::Escape => {
                self.ime_preedit = None;
                self.insert_selection_anchor = None;
                self.insert_text_dragging = false;
                self.commit_insert_undo(doc);
                self.clear_text_vim_pending();
                if let Some(f) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(&fid))
                {
                    let val_snap = f.value.clone();
                    let cur_before = self.insert_cursor;
                    self.finish_recording_insert(&val_snap, cur_before);
                    if self.insert_cursor > 0 {
                        // Classic Vim: Esc moves cursor 1 char left onto the last typed char (if not at line start)
                        let chars: Vec<char> = val_snap.chars().collect();
                        if self.insert_cursor <= chars.len()
                            && chars[self.insert_cursor - 1] != '\n'
                        {
                            self.insert_cursor -= 1;
                        }
                    }
                }
                // Enter Text-Box Normal mode (first Esc); pressing Esc again exits to Document Normal!
                self.mode = AppMode::Normal;
                self.text_box_normal = true;
                AppCommand::Redraw
            }
            KeyInput::Tab => {
                self.ime_preedit = None;
                self.insert_selection_anchor = None;
                self.insert_text_dragging = false;
                self.commit_insert_undo(doc);
                let prev_page = self.page_index;
                self.move_field_reading_order(doc, 1);
                // Tab NEVER auto-checks checkboxes!
                let cmd = self.enter_insert_mode(doc, true, false);
                if self.page_index != prev_page {
                    AppCommand::PageChanged {
                        page_index: self.page_index,
                    }
                } else {
                    cmd
                }
            }
            KeyInput::BackTab => {
                self.ime_preedit = None;
                self.insert_selection_anchor = None;
                self.insert_text_dragging = false;
                self.commit_insert_undo(doc);
                let prev_page = self.page_index;
                self.move_field_reading_order(doc, -1);
                // Shift+Tab NEVER auto-checks checkboxes!
                let cmd = self.enter_insert_mode(doc, true, false);
                if self.page_index != prev_page {
                    AppCommand::PageChanged {
                        page_index: self.page_index,
                    }
                } else {
                    cmd
                }
            }
            KeyInput::Enter => {
                let (is_multiline, is_manual) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(&fid))
                    .map_or((false, false), |f| {
                        (
                            matches!(
                                f.field_type,
                                FieldType::MultiLineText
                                    | FieldType::TableCell
                                    | FieldType::DrawingMathBox
                            ),
                            f.source == FieldSource::Manual,
                        )
                    });
                if is_multiline || is_manual {
                    self.delete_insert_selection(doc, &fid);
                    self.insert_char_in_field(doc, &fid, '\n');
                    AppCommand::Redraw
                } else {
                    self.ime_preedit = None;
                    self.insert_selection_anchor = None;
                    self.insert_text_dragging = false;
                    self.commit_insert_undo(doc);
                    self.exit_to_idle();
                    AppCommand::Redraw
                }
            }
            KeyInput::Backspace => {
                if self.delete_insert_selection(doc, &fid) {
                    return AppCommand::Redraw;
                }
                if let Some(page) = doc.pages.get_mut(self.page_index) {
                    let mut changed = false;
                    if let Some(f) = page.find_field_mut(&fid) {
                        if self.insert_cursor > 0 {
                            if mods.ctrl {
                                let mut cur = self.insert_cursor;
                                if delete_prev_word(&mut f.value, &mut cur) {
                                    f.user_modified = true;
                                    self.insert_cursor = cur;
                                    changed = true;
                                }
                            } else {
                                let mut prev_byte = None;
                                let mut count = 0usize;
                                for (b, _) in f.value.char_indices() {
                                    if count < self.insert_cursor {
                                        prev_byte = Some((count, b));
                                    } else {
                                        break;
                                    }
                                    count += 1;
                                }
                                if let Some((new_pos, b)) = prev_byte {
                                    f.value.remove(b);
                                    f.user_modified = true;
                                    self.insert_cursor = new_pos;
                                    changed = true;
                                }
                            }
                        }
                    }
                    if changed {
                        if page.is_dynamic_note {
                            page.sync_dynamic_note_layout();
                        }
                        doc.dirty = true;
                        doc.bump_revision();
                    }
                }
                AppCommand::Redraw
            }
            KeyInput::Delete => {
                if self.delete_insert_selection(doc, &fid) {
                    return AppCommand::Redraw;
                }
                if let Some(page) = doc.pages.get_mut(self.page_index) {
                    let mut changed = false;
                    if let Some(f) = page.find_field_mut(&fid) {
                        if mods.ctrl {
                            if delete_next_word(&mut f.value, self.insert_cursor) {
                                f.user_modified = true;
                                changed = true;
                            }
                        } else if let Some((b, _)) = f.value.char_indices().nth(self.insert_cursor) {
                            f.value.remove(b);
                            f.user_modified = true;
                            changed = true;
                        }
                    }
                    if changed {
                        if page.is_dynamic_note {
                            page.sync_dynamic_note_layout();
                        }
                        doc.dirty = true;
                        doc.bump_revision();
                    }
                }
                AppCommand::Redraw
            }
            KeyInput::Left => {
                if mods.shift {
                    if self.insert_selection_anchor.is_none() {
                        self.insert_selection_anchor = Some(self.insert_cursor);
                    }
                } else if let Some((lo, _)) = self.insert_selection_range() {
                    self.insert_cursor = lo;
                    self.insert_selection_anchor = None;
                    return AppCommand::Redraw;
                } else {
                    self.insert_selection_anchor = None;
                }
                if mods.ctrl {
                    if let Some(f) = doc
                        .pages
                        .get(self.page_index)
                        .and_then(|p| p.find_field(&fid))
                    {
                        self.insert_cursor = prev_word_boundary(&f.value, self.insert_cursor);
                    }
                } else {
                    self.insert_cursor = self.insert_cursor.saturating_sub(1);
                }
                if self.insert_selection_anchor == Some(self.insert_cursor) {
                    self.insert_selection_anchor = None;
                }
                AppCommand::Redraw
            }
            KeyInput::Right => {
                if mods.shift {
                    if self.insert_selection_anchor.is_none() {
                        self.insert_selection_anchor = Some(self.insert_cursor);
                    }
                } else if let Some((_, hi)) = self.insert_selection_range() {
                    self.insert_cursor = hi;
                    self.insert_selection_anchor = None;
                    return AppCommand::Redraw;
                } else {
                    self.insert_selection_anchor = None;
                }
                if let Some(f) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(&fid))
                {
                    if mods.ctrl {
                        self.insert_cursor = next_word_boundary(&f.value, self.insert_cursor);
                    } else {
                        let len = f.value.chars().count();
                        self.insert_cursor = (self.insert_cursor + 1).min(len);
                    }
                }
                if self.insert_selection_anchor == Some(self.insert_cursor) {
                    self.insert_selection_anchor = None;
                }
                AppCommand::Redraw
            }
            KeyInput::Home => {
                if mods.shift {
                    if self.insert_selection_anchor.is_none() {
                        self.insert_selection_anchor = Some(self.insert_cursor);
                    }
                } else {
                    self.insert_selection_anchor = None;
                }
                self.insert_cursor = 0;
                AppCommand::Redraw
            }
            KeyInput::End => {
                if mods.shift {
                    if self.insert_selection_anchor.is_none() {
                        self.insert_selection_anchor = Some(self.insert_cursor);
                    }
                } else {
                    self.insert_selection_anchor = None;
                }
                self.insert_cursor = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(&fid))
                    .map_or(0, |f| f.value.chars().count());
                AppCommand::Redraw
            }
            KeyInput::Char(ch) => {
                self.delete_insert_selection(doc, &fid);
                self.insert_char_in_field(doc, &fid, ch);
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    fn insert_char_in_field(&mut self, doc: &mut Document, fid: &FieldId, ch: char) {
        let auto_expand_margins = doc.auto_expand;
        let mut expanded_change = None;
        if let Some(page) = doc.pages.get_mut(self.page_index) {
            let is_dyn_note = page.is_dynamic_note;
            let page_right_limit = page.effective_base_width() + page.margins.right - 12.0;
            if let Some(f) = page.find_field_mut(fid) {
                let mut pos = 0usize;
                let mut byte_idx = f.value.len();
                for (b, _) in f.value.char_indices() {
                    if pos == self.insert_cursor {
                        byte_idx = b;
                        break;
                    }
                    pos += 1;
                }
                f.value.insert(byte_idx, ch);
                f.user_modified = true;
                self.insert_cursor = pos + 1;

                // By default, ONLY user-placed (`FieldSource::Manual`) text boxes auto-expand
                // smoothly with their text so typing never clips or shrinks! PDF-detected fields
                // keep their exact form bounding boxes.
                if !is_dyn_note && f.source == FieldSource::Manual && f.field_type != FieldType::Checkbox {
                    auto_expand_manual_field_rect(f, page_right_limit);
                    if auto_expand_margins {
                        let rect = f.rect;
                        let old_m = page.margins;
                        if let Some(new_m) = page.expand_to_fit(rect, 24.0) {
                            expanded_change = Some((old_m, new_m));
                        }
                    }
                }
            }
            if is_dyn_note {
                page.sync_dynamic_note_layout();
            }
        }
        if let Some((old_m, new_m)) = expanded_change {
            doc.undo_stack.push(UndoAction::SetMargins {
                changes: vec![(self.page_index, old_m, new_m)],
            });
        }
        doc.dirty = true;
        doc.bump_revision();
    }

    fn handle_pen_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        if let Some(is_redo) = Self::check_ctrl_undo_redo(&key, mods) {
            if is_redo {
                if doc.redo() {
                    self.set_toast("Redo");
                }
            } else if doc.undo() {
                self.set_toast("Undo");
            }
            return AppCommand::Redraw;
        }
        // While actively dragging a page margin edge, keys 1..4 switch expanded margin guide live
        if let Some(st) = self.dragging_margin {
            let drag_page = st.page_index;
            match key {
                KeyInput::Char('1') => {
                    self.set_page_margin_guide(doc, drag_page, PageGuide::Blank);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('2') => {
                    self.set_page_margin_guide(doc, drag_page, PageGuide::Graph);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('3') => {
                    self.set_page_margin_guide(doc, drag_page, PageGuide::Ruled);
                    return AppCommand::Redraw;
                }
                KeyInput::Char('4') => {
                    self.set_page_margin_guide(doc, drag_page, PageGuide::DotGrid);
                    return AppCommand::Redraw;
                }
                _ => {}
            }
        }
        // Casual (non-Vim) Mode Cursor convenience: when a non-checkbox text field is focused,
        // typing any printable character (or Backspace) immediately enters Insert & types straight into it!
        if !self.vim_mode && self.pen_tool == PenToolKind::Cursor && !mods.ctrl && !mods.alt {
            let focused_is_text = self
                .focused_field
                .as_ref()
                .and_then(|fid| doc.pages.get(self.page_index)?.find_field(fid))
                .is_some_and(|f| f.field_type != FieldType::Checkbox);
            if focused_is_text && matches!(key, KeyInput::Char(_) | KeyInput::Backspace) {
                let _ = self.enter_insert_mode(doc, true, false);
                return self.handle_insert_key(doc, config, key, mods);
            }
        }

        // Ctrl+D duplicates selected strokes/shapes when objects are selected,
        // or deletes the focused text box cleanly when a field is focused in Pen/Casual mode.
        if mods.ctrl && matches!(key, KeyInput::Char('d') | KeyInput::Char('D')) {
            if !self.selected_strokes.is_empty() || !self.selected_shapes.is_empty() {
                if self.duplicate_selected_objects(doc) {
                    return AppCommand::Redraw;
                }
            }
            if self.delete_focused_field(doc) {
                self.set_toast("Deleted text box (Ctrl+Z to undo)");
                return AppCommand::Redraw;
            }
        }

        // Ctrl+C copies selected strokes/shapes (internal vector clipboard), or active text selection / field
        if mods.ctrl && matches!(key, KeyInput::Char('c') | KeyInput::Char('C')) {
            if !self.selected_strokes.is_empty() || !self.selected_shapes.is_empty() {
                if self.copy_selected_objects(doc) {
                    return AppCommand::Redraw;
                }
            }
            if let Some(sel) = &self.text_selection {
                if !sel.text.is_empty() {
                    let copied = sel.text.clone();
                    self.set_toast(format!("Copied {} chars to clipboard", copied.chars().count()));
                    return AppCommand::CopyToClipboard { text: copied };
                }
            }
            if let Some(fid) = &self.focused_field {
                if let Some(val) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(fid))
                    .map(|f| f.value.clone())
                    .filter(|v| !v.is_empty())
                {
                    self.set_toast(format!("Copied {} chars to clipboard", val.chars().count()));
                    return AppCommand::CopyToClipboard { text: val };
                }
            }
            return AppCommand::None;
        }

        // Ctrl+V pastes internal copied strokes/shapes onto the current page when not editing text
        if mods.ctrl && matches!(key, KeyInput::Char('v') | KeyInput::Char('V')) {
            if self.focused_field.is_none() && self.object_clipboard.is_some() {
                if self.paste_selected_objects(doc) {
                    return AppCommand::Redraw;
                }
            }
        }
        match key {
            KeyInput::Escape => {
                if self.color_picker_open {
                    self.cancel_color_picker(config);
                    return AppCommand::Redraw;
                }
                if self.pending_snip.is_some() || self.active_stamp.is_some() {
                    self.pending_snip = None;
                    self.active_stamp = None;
                    return AppCommand::Redraw;
                }
                self.active_stroke = None;
                self.draft_shape = None;
                self.draft_field_start = None;
                self.draft_field_rect = None;
                self.snip_start = None;
                self.snip_draft_rect = None;
                self.clear_all_selections();
                if self.vim_mode {
                    self.mode = AppMode::Normal;
                } else {
                    self.pen_tool = PenToolKind::Cursor;
                }
                AppCommand::Redraw
            }
            KeyInput::Char('p') if self.vim_mode => {
                if self.color_picker_open {
                    self.cancel_color_picker(config);
                }
                self.active_stroke = None;
                self.draft_shape = None;
                self.mode = AppMode::Normal;
                AppCommand::Redraw
            }
            KeyInput::Char(':') => {
                self.mode = AppMode::Command;
                self.command_buffer.clear();
                self.command_suggest_selected = 0;
                AppCommand::Redraw
            }
            KeyInput::Char('?') => {
                self.help_open = true;
                self.help_scroll = 0;
                AppCommand::Redraw
            }
            KeyInput::Char(' ') => {
                // Space toggles a focused Checkbox in Cursor/Casual mode
                if let Some(fid) = self.focused_field.clone() {
                    if let Some(f) = doc
                        .pages
                        .get(self.page_index)
                        .and_then(|p| p.find_field(&fid))
                        .cloned()
                    {
                        if f.field_type == FieldType::Checkbox {
                            doc.execute(UndoAction::SetFieldChecked {
                                page_index: self.page_index,
                                field_id: fid,
                                old_checked: f.checked,
                                new_checked: !f.checked,
                                old_user_modified: f.user_modified,
                            });
                            return AppCommand::Redraw;
                        }
                    }
                }
                AppCommand::None
            }
            KeyInput::Enter => {
                // Enter edits focused text field or toggles focused checkbox
                if self.focused_field.is_some() {
                    return self.enter_insert_mode(doc, true, true);
                }
                AppCommand::None
            }
            KeyInput::Delete => {
                if !self.selected_strokes.is_empty()
                    || !self.selected_shapes.is_empty()
                    || !self.selected_fields.is_empty()
                    || self.pending_snip.is_some()
                {
                    self.delete_selection(doc);
                    return AppCommand::Redraw;
                }
                if self.delete_focused_field(doc) {
                    return AppCommand::Redraw;
                }
                AppCommand::None
            }
            KeyInput::PageDown => self.goto_page(doc, self.page_index.saturating_add(1)),
            KeyInput::PageUp => self.goto_page(doc, self.page_index.saturating_sub(1)),
            KeyInput::Char('+') => {
                self.zoom = (self.zoom * 1.15).min(4.0);
                AppCommand::Redraw
            }
            KeyInput::Char('-') => {
                self.zoom = (self.zoom / 1.15).max(0.35);
                AppCommand::Redraw
            }
            KeyInput::Char('=') | KeyInput::Char('0') => {
                self.zoom = 1.0;
                self.pan_x = 0.0;
                self.pan_y = 0.0;
                AppCommand::Redraw
            }
            KeyInput::Char('u') => {
                doc.undo();
                AppCommand::Redraw
            }
            // Ergonomic Pen mode tool hotkeys
            KeyInput::Char('v') | KeyInput::Char('c') => {
                self.set_pen_tool(PenToolKind::Cursor);
                self.set_toast("Tool: Cursor");
                AppCommand::Redraw
            }
            KeyInput::Char('g') | KeyInput::Char('m') => {
                self.set_pen_tool(PenToolKind::Pan);
                self.set_toast("Tool: Pan / Camera");
                AppCommand::Redraw
            }
            KeyInput::Char('d') | KeyInput::Char('b') => {
                self.set_pen_tool(PenToolKind::Pen);
                self.set_toast("Tool: Pen");
                AppCommand::Redraw
            }
            KeyInput::Char('h') => {
                self.set_pen_tool(PenToolKind::Highlighter);
                self.set_toast("Tool: Highlighter");
                AppCommand::Redraw
            }
            KeyInput::Char('H') => {
                if self.highlight_active_text_selection(doc, config) {
                    AppCommand::Redraw
                } else {
                    AppCommand::None
                }
            }
            KeyInput::Char('e') => {
                self.toggle_eraser();
                self.set_toast(format!("Tool: {}", self.pen_tool.label()));
                AppCommand::Redraw
            }
            KeyInput::Char('f') => {
                self.activate_f_hints_and_textbox(doc);
                AppCommand::Redraw
            }
            KeyInput::Char('s') => {
                self.set_pen_tool(PenToolKind::Select);
                self.set_toast("Tool: Select / Snip (drag to select or snip)");
                AppCommand::Redraw
            }
            KeyInput::Char('j') if !self.vim_mode => {
                self.set_pen_tool(PenToolKind::Geometry);
                if self.geometry_tool.is_none() {
                    self.activate_geometry_tool(doc, GeometryToolKind::Ruler);
                }
                self.set_toast("Tool: Geometry Tools");
                AppCommand::Redraw
            }
            KeyInput::Char('k') if !self.vim_mode => {
                self.set_pen_tool(PenToolKind::Laser);
                self.set_toast("Tool: Laser Pointer");
                AppCommand::Redraw
            }
            // Quick shape hotkeys
            KeyInput::Char('l') => {
                self.set_pen_tool(PenToolKind::Shape(QuickShapeTool::Line));
                self.set_toast("Shape: Line");
                AppCommand::Redraw
            }
            KeyInput::Char('a') => {
                self.set_pen_tool(PenToolKind::Shape(QuickShapeTool::Arrow));
                self.set_toast("Shape: Arrow");
                AppCommand::Redraw
            }
            KeyInput::Char('r') => {
                self.set_pen_tool(PenToolKind::Shape(QuickShapeTool::Rectangle));
                self.set_toast("Shape: Rectangle");
                AppCommand::Redraw
            }
            KeyInput::Char('o') => {
                self.set_pen_tool(PenToolKind::Shape(QuickShapeTool::Ellipse));
                self.set_toast("Shape: Ellipse");
                AppCommand::Redraw
            }
            KeyInput::Char('t') => {
                self.set_pen_tool(PenToolKind::Shape(QuickShapeTool::Triangle));
                self.set_toast("Shape: Triangle");
                AppCommand::Redraw
            }
            KeyInput::Char('x') => {
                self.set_pen_tool(PenToolKind::Shape(QuickShapeTool::CoordinateAxes));
                self.set_toast("Shape: Axes");
                AppCommand::Redraw
            }
            // Digits 1..9 directly pick the first 9 palette colors!
            KeyInput::Char(ch @ '1'..='9') => {
                let idx = (ch as u8 - b'1') as usize;
                self.handle_palette_hit(config, PaletteHit::ColorIndex(idx))
            }
            KeyInput::Char('[') => {
                if self.geometry_tool.is_some()
                    && (self.pen_tool == PenToolKind::Geometry || mods.shift)
                {
                    let step = if mods.shift { -15.0 } else { -5.0 };
                    self.rotate_geometry_tool(step, mods.shift);
                } else {
                    self.step_width(config, -1);
                }
                AppCommand::Redraw
            }
            KeyInput::Char(']') => {
                if self.geometry_tool.is_some()
                    && (self.pen_tool == PenToolKind::Geometry || mods.shift)
                {
                    let step = if mods.shift { 15.0 } else { 5.0 };
                    self.rotate_geometry_tool(step, mods.shift);
                } else {
                    self.step_width(config, 1);
                }
                AppCommand::Redraw
            }
            KeyInput::Char('\\') => {
                self.toolbar_folded = !self.toolbar_folded;
                if self.toolbar_folded && self.color_picker_open {
                    self.cancel_color_picker(config);
                }
                AppCommand::Redraw
            }
            KeyInput::Tab => {
                // Tab NEVER folds the left tool rail — always step cleanly through fields
                // (text boxes, checkboxes, table cells, drawing boxes) in reading order!
                let prev_page = self.page_index;
                self.move_field_reading_order(doc, 1);
                if !self.vim_mode {
                    self.pen_tool = PenToolKind::Cursor;
                    let cmd = self.enter_insert_mode(doc, true, false);
                    if self.page_index != prev_page {
                        return AppCommand::PageChanged {
                            page_index: self.page_index,
                        };
                    }
                    return cmd;
                }
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            KeyInput::BackTab => {
                let prev_page = self.page_index;
                self.move_field_reading_order(doc, -1);
                if !self.vim_mode {
                    self.pen_tool = PenToolKind::Cursor;
                    let cmd = self.enter_insert_mode(doc, true, false);
                    if self.page_index != prev_page {
                        return AppCommand::PageChanged {
                            page_index: self.page_index,
                        };
                    }
                    return cmd;
                }
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            _ => AppCommand::None,
        }
    }

    /// Vim Document Navigation Mode (`NAV`): pan & scroll smoothly across the PDF canvas with
    /// `hjkl`, counts (`5j`, `10k`, `3h`), half-page `J`/`K`, paragraph `{`/`}`, `gg`/`G`, `0`/`$`/`zz`!
    fn handle_navigate_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        if let Some(is_redo) = Self::check_ctrl_undo_redo(&key, mods) {
            if is_redo {
                if doc.redo() {
                    self.set_toast("Redo");
                }
            } else if doc.undo() {
                self.set_toast("Undo");
            }
            return AppCommand::Redraw;
        }
        // Numeric count prefix (`5j`, `12k`, `3G`, `2}`)
        if let KeyInput::Char(c) = key {
            if c.is_ascii_digit()
                && !(c == '0' && self.pending_count.is_none())
                && self.pending_chord.is_none()
            {
                let d = (c as u8 - b'0') as usize;
                self.pending_count = Some(self.pending_count.unwrap_or(0).saturating_mul(10) + d);
                return AppCommand::Redraw;
            }
        }
        // Two-key chords: `gg`, `zz`, `m<a-z>`, `'<a-z>`
        if let Some(prefix) = self.pending_chord.take() {
            let count = self.pending_count.take();
            match (prefix, key) {
                ('g', KeyInput::Char('g')) => {
                    let target = count.map(|n| n.saturating_sub(1)).unwrap_or(0);
                    if target == 0 {
                        self.pan_y = 0.0;
                    }
                    return self.goto_page(doc, target);
                }
                ('z', KeyInput::Char('z')) => {
                    self.pan_x = 0.0;
                    return AppCommand::PanChanged;
                }
                ('m', KeyInput::Char(ch)) if ch.is_ascii_lowercase() => {
                    self.set_mark(ch, self.page_index);
                    return AppCommand::Redraw;
                }
                ('\'', KeyInput::Char(ch)) if ch.is_ascii_lowercase() => {
                    return self.jump_mark(doc, ch);
                }
                _ => return AppCommand::Redraw,
            }
        }

        let count = self.pending_count.take();
        let n = count.unwrap_or(1) as f32;
        let step_px = 48.0 * n;
        let half_page_px = 300.0 * n;
        let para_px = 160.0 * n;

        if mods.ctrl {
            match key {
                KeyInput::Char('d') | KeyInput::Char('D') => {
                    self.pan_y -= half_page_px;
                    return AppCommand::PanChanged;
                }
                KeyInput::Char('u') | KeyInput::Char('U') => {
                    self.pan_y += half_page_px;
                    return AppCommand::PanChanged;
                }
                KeyInput::Char('p') | KeyInput::Char('P') if !mods.shift => {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                        self.exit_to_idle();
                    }
                    return AppCommand::OpenQuickSwitcher {
                        tab: QuickSwitcherTab::Files,
                        initial_query: None,
                    };
                }
                KeyInput::Char('f') | KeyInput::Char('F') if mods.shift => {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                        self.exit_to_idle();
                    }
                    return AppCommand::OpenQuickSwitcher {
                        tab: QuickSwitcherTab::FolderSearch,
                        initial_query: None,
                    };
                }
                KeyInput::Char('f') | KeyInput::Char('F') => {
                    return self.goto_page(doc, self.page_index.saturating_add(count.unwrap_or(1)));
                }
                _ => {}
            }
        }

        match key {
            KeyInput::Escape | KeyInput::Char('b') | KeyInput::Char('i') => {
                self.mode = AppMode::Normal;
                self.set_toast("NORMAL mode (field navigation)");
                AppCommand::Redraw
            }
            KeyInput::Tab => {
                self.mode = AppMode::Normal;
                self.move_field_reading_order(doc, 1);
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            KeyInput::BackTab => {
                self.mode = AppMode::Normal;
                self.move_field_reading_order(doc, -1);
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            KeyInput::Char('j') | KeyInput::Down => {
                self.pan_y -= step_px;
                AppCommand::PanChanged
            }
            KeyInput::Char('k') | KeyInput::Up => {
                self.pan_y += step_px;
                AppCommand::PanChanged
            }
            KeyInput::Char('h') | KeyInput::Left => {
                self.pan_x += step_px;
                AppCommand::PanChanged
            }
            KeyInput::Char('l') | KeyInput::Right => {
                self.pan_x -= step_px;
                AppCommand::PanChanged
            }
            KeyInput::Char('J') => {
                self.pan_y -= half_page_px;
                AppCommand::PanChanged
            }
            KeyInput::Char('K') => {
                self.pan_y += half_page_px;
                AppCommand::PanChanged
            }
            KeyInput::Char('}') | KeyInput::Char(']') => {
                self.pan_y -= para_px;
                AppCommand::PanChanged
            }
            KeyInput::Char('{') | KeyInput::Char('[') => {
                self.pan_y += para_px;
                AppCommand::PanChanged
            }
            KeyInput::PageDown => {
                self.goto_page(doc, self.page_index.saturating_add(count.unwrap_or(1)))
            }
            KeyInput::PageUp => {
                self.goto_page(doc, self.page_index.saturating_sub(count.unwrap_or(1)))
            }
            KeyInput::Char('G') => {
                let target = match count {
                    Some(c) => c.saturating_sub(1),
                    None => doc.page_count().saturating_sub(1),
                };
                self.goto_page(doc, target)
            }
            KeyInput::Char('g') => {
                self.pending_count = count;
                self.pending_chord = Some('g');
                AppCommand::Redraw
            }
            KeyInput::Char('z') => {
                self.pending_chord = Some('z');
                AppCommand::Redraw
            }
            KeyInput::Char('m') => {
                self.pending_chord = Some('m');
                AppCommand::Redraw
            }
            KeyInput::Char('\'') => {
                self.pending_chord = Some('\'');
                AppCommand::Redraw
            }
            KeyInput::Char('0') | KeyInput::Char('^') | KeyInput::Home => {
                self.pan_x = 0.0;
                AppCommand::PanChanged
            }
            KeyInput::Char('$') | KeyInput::End => {
                self.pan_x = -240.0 * self.zoom;
                AppCommand::PanChanged
            }
            KeyInput::Char('+') => {
                self.zoom = (self.zoom * 1.15).min(5.0);
                AppCommand::PanChanged
            }
            KeyInput::Char('-') => {
                self.zoom = (self.zoom / 1.15).max(0.35);
                AppCommand::PanChanged
            }
            KeyInput::Char('=') => {
                self.zoom = 1.0;
                self.pan_x = 0.0;
                AppCommand::PanChanged
            }
            KeyInput::Char('I') => {
                self.invert_paper = !self.invert_paper;
                config.invert_paper = self.invert_paper;
                self.set_toast(if self.invert_paper {
                    "Dark paper + ink invert ON"
                } else {
                    "Dark paper + ink invert OFF"
                });
                AppCommand::Redraw
            }
            KeyInput::Char('f') => {
                self.mode = AppMode::Normal;
                self.activate_f_hints_and_textbox(doc);
                AppCommand::Redraw
            }
            KeyInput::Char('p') => {
                self.mode = AppMode::Pen;
                AppCommand::Redraw
            }
            KeyInput::Char(':') => {
                self.mode = AppMode::Command;
                self.command_buffer.clear();
                self.command_suggest_selected = 0;
                AppCommand::Redraw
            }
            KeyInput::Char('/') => {
                self.search_input_active = true;
                self.search_query.clear();
                AppCommand::Redraw
            }
            KeyInput::Char('n') => self.jump_search_hit(true),
            KeyInput::Char('N') => self.jump_search_hit(false),
            KeyInput::Char('?') => {
                self.help_open = true;
                self.help_scroll = 0;
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    /// True Vim Visual Mode inside the focused text box (`v` charwise / `V` linewise):
    /// supports `hjkl`, `w`/`b`/`e`, `0`/`$`, `gg`/`G`, `o`, counts, and operators `y`/`d`/`x`/`c`!
    fn handle_visual_key(
        &mut self,
        doc: &mut Document,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        if let Some(is_redo) = Self::check_ctrl_undo_redo(&key, mods) {
            if is_redo {
                if doc.redo() {
                    self.set_toast("Redo");
                }
            } else if doc.undo() {
                self.set_toast("Undo");
            }
            return AppCommand::Redraw;
        }
        let Some(fid) = self.focused_field.clone() else {
            self.visual_linewise = false;
            self.insert_selection_anchor = None;
            self.mode = AppMode::Normal;
            return AppCommand::Redraw;
        };
        let Some(field_val) = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(&fid))
            .map(|f| f.value.clone())
        else {
            self.visual_linewise = false;
            self.insert_selection_anchor = None;
            self.mode = AppMode::Normal;
            return AppCommand::Redraw;
        };
        let len = field_val.chars().count();
        let max_idx = len.saturating_sub(1);

        // Ctrl+D deletes the focused text box cleanly (single Undo step)
        if mods.ctrl && matches!(key, KeyInput::Char('d') | KeyInput::Char('D')) {
            self.visual_linewise = false;
            self.insert_selection_anchor = None;
            if self.delete_focused_field(doc) {
                self.exit_to_idle();
                self.set_toast("Deleted text box (Ctrl+Z to undo)");
            }
            return AppCommand::Redraw;
        }
        // Ctrl+A selects all text inside the focused text box
        if mods.ctrl && matches!(key, KeyInput::Char('a') | KeyInput::Char('A')) {
            self.visual_linewise = false;
            self.insert_selection_anchor = Some(0);
            self.insert_cursor = max_idx;
            return AppCommand::Redraw;
        }
        if mods.ctrl && matches!(key, KeyInput::Char('c') | KeyInput::Char('C')) {
            if let Some((lo, hi)) = self.active_field_selection_range(doc) {
                let copied: String = field_val.chars().skip(lo).take(hi - lo).collect();
                self.insert_selection_anchor = None;
                self.visual_linewise = false;
                self.mode = AppMode::Normal;
                self.set_toast(format!("Yanked {} chars", copied.chars().count()));
                return AppCommand::CopyToClipboard { text: copied };
            }
            return AppCommand::Redraw;
        }

        // Numeric count prefix (`5l`, `3w`, `2j`)
        if let KeyInput::Char(c) = key {
            if c.is_ascii_digit()
                && !(c == '0' && self.pending_count.is_none())
                && self.pending_chord.is_none()
            {
                let d = (c as u8 - b'0') as usize;
                self.pending_count = Some(self.pending_count.unwrap_or(0).saturating_mul(10) + d);
                return AppCommand::Redraw;
            }
        }
        if let Some(prefix) = self.pending_chord.take() {
            let _ = self.pending_count.take();
            if prefix == 'g' && key == KeyInput::Char('g') {
                self.insert_cursor = 0;
            }
            return AppCommand::Redraw;
        }

        let count = self.pending_count.take().unwrap_or(1);
        match key {
            KeyInput::Escape => {
                self.insert_selection_anchor = None;
                self.visual_linewise = false;
                self.mode = AppMode::Normal;
                self.text_box_normal = true;
                AppCommand::Redraw
            }
            KeyInput::Char('p') | KeyInput::Char('P') => {
                self.pending_paste_before = matches!(key, KeyInput::Char('P'));
                self.pending_paste_count = count;
                return AppCommand::RequestPaste;
            }
            KeyInput::Char('v') => {
                if self.visual_linewise {
                    self.visual_linewise = false;
                    self.set_toast("-- VISUAL --");
                } else {
                    self.insert_selection_anchor = None;
                    self.mode = AppMode::Normal;
                }
                AppCommand::Redraw
            }
            KeyInput::Char('V') => {
                if !self.visual_linewise {
                    self.visual_linewise = true;
                    self.set_toast("-- VISUAL LINE --");
                } else {
                    self.visual_linewise = false;
                    self.insert_selection_anchor = None;
                    self.mode = AppMode::Normal;
                }
                AppCommand::Redraw
            }
            KeyInput::Char('o') => {
                if let Some(anc) = self.insert_selection_anchor {
                    self.insert_selection_anchor = Some(self.insert_cursor);
                    self.insert_cursor = anc;
                }
                AppCommand::Redraw
            }
            KeyInput::Char('h') | KeyInput::Left => {
                self.insert_cursor = self.insert_cursor.saturating_sub(count);
                AppCommand::Redraw
            }
            KeyInput::Char('l') | KeyInput::Right => {
                self.insert_cursor = (self.insert_cursor + count).min(max_idx);
                AppCommand::Redraw
            }
            KeyInput::Char('j') | KeyInput::Down => {
                for _ in 0..count {
                    self.insert_cursor = move_cursor_vertical_line(&field_val, self.insert_cursor, 1);
                }
                AppCommand::Redraw
            }
            KeyInput::Char('k') | KeyInput::Up => {
                for _ in 0..count {
                    self.insert_cursor = move_cursor_vertical_line(&field_val, self.insert_cursor, -1);
                }
                AppCommand::Redraw
            }
            KeyInput::Char('w') | KeyInput::Char('e') => {
                for _ in 0..count {
                    self.insert_cursor = next_word_boundary(&field_val, self.insert_cursor).min(max_idx);
                }
                AppCommand::Redraw
            }
            KeyInput::Char('b') => {
                for _ in 0..count {
                    self.insert_cursor = prev_word_boundary(&field_val, self.insert_cursor);
                }
                AppCommand::Redraw
            }
            KeyInput::Char('0') | KeyInput::Char('^') | KeyInput::Home => {
                let chars: Vec<char> = field_val.chars().collect();
                let mut p = self.insert_cursor.min(len);
                while p > 0 && chars[p - 1] != '\n' {
                    p -= 1;
                }
                self.insert_cursor = p;
                AppCommand::Redraw
            }
            KeyInput::Char('$') | KeyInput::End => {
                let chars: Vec<char> = field_val.chars().collect();
                let mut p = self.insert_cursor.min(max_idx);
                while p < max_idx && chars[p] != '\n' {
                    p += 1;
                }
                self.insert_cursor = p;
                AppCommand::Redraw
            }
            KeyInput::Char('g') => {
                self.pending_chord = Some('g');
                AppCommand::Redraw
            }
            KeyInput::Char('G') => {
                self.insert_cursor = max_idx;
                AppCommand::Redraw
            }
            // Yank (`y`): copy selected text to OS clipboard & exit Visual to Text-Box Normal
            KeyInput::Char('y') => {
                if let Some((lo, hi)) = self.active_field_selection_range(doc) {
                    let copied: String = field_val.chars().skip(lo).take(hi - lo).collect();
                    self.insert_selection_anchor = None;
                    self.visual_linewise = false;
                    self.mode = AppMode::Normal;
                    self.text_box_normal = true;
                    self.set_toast(format!("Yanked {} chars", copied.chars().count()));
                    return AppCommand::CopyToClipboard { text: copied };
                }
                self.insert_selection_anchor = None;
                self.visual_linewise = false;
                self.mode = AppMode::Normal;
                self.text_box_normal = true;
                AppCommand::Redraw
            }
            // Delete (`d`/`x`) or Change (`c`): delete selected substring with single Undo step!
            KeyInput::Char('d')
            | KeyInput::Char('x')
            | KeyInput::Char('c')
            | KeyInput::Delete
            | KeyInput::Backspace => {
                let enter_ins = matches!(key, KeyInput::Char('c'));
                if let Some((lo, hi)) = self.active_field_selection_range(doc) {
                    let deleted: String = field_val.chars().skip(lo).take(hi - lo).collect();
                    let new_val: String = field_val
                        .chars()
                        .enumerate()
                        .filter(|(i, _)| *i < lo || *i >= hi)
                        .map(|(_, ch)| ch)
                        .collect();
                    let old_mod = doc
                        .pages
                        .get(self.page_index)
                        .and_then(|p| p.find_field(&fid))
                        .map_or(false, |f| f.user_modified);
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid.clone(),
                        old_value: field_val,
                        new_value: new_val,
                        old_user_modified: old_mod,
                    });
                    self.insert_cursor = lo;
                    self.insert_selection_anchor = None;
                    self.visual_linewise = false;
                    if enter_ins {
                        let cmd = self.enter_insert_mode(doc, false, false);
                        self.insert_cursor = lo;
                        return cmd;
                    }
                    self.mode = AppMode::Normal;
                    self.text_box_normal = true;
                    self.set_toast(format!("Deleted {} chars", deleted.chars().count()));
                    return AppCommand::CopyToClipboard { text: deleted };
                }
                self.insert_selection_anchor = None;
                self.visual_linewise = false;
                self.mode = if enter_ins {
                    AppMode::Insert
                } else {
                    self.text_box_normal = true;
                    AppMode::Normal
                };
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    fn handle_command_key(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        key: KeyInput,
        mods: Modifiers,
    ) -> AppCommand {
        match key {
            KeyInput::Escape => {
                self.command_buffer.clear();
                self.command_suggest_selected = 0;
                self.ime_preedit = None;
                self.exit_to_idle();
                AppCommand::Redraw
            }
            KeyInput::Backspace => {
                self.command_suggest_selected = 0;
                if mods.ctrl {
                    let mut cur = self.command_buffer.chars().count();
                    delete_prev_word(&mut self.command_buffer, &mut cur);
                } else if self.command_buffer.pop().is_none() {
                    self.exit_to_idle();
                }
                AppCommand::Redraw
            }
            KeyInput::Down => {
                let len = self.command_suggestions_for_doc(doc).len();
                if len > 0 {
                    self.command_suggest_selected = (self.command_suggest_selected + 1) % len;
                }
                AppCommand::Redraw
            }
            KeyInput::Up => {
                let len = self.command_suggestions_for_doc(doc).len();
                if len > 0 {
                    self.command_suggest_selected = if self.command_suggest_selected == 0 {
                        len - 1
                    } else {
                        self.command_suggest_selected - 1
                    };
                }
                AppCommand::Redraw
            }
            KeyInput::Tab | KeyInput::Right => {
                let suggestions = self.command_suggestions_for_doc(doc);
                if !suggestions.is_empty() {
                    let idx = self.command_suggest_selected.min(suggestions.len() - 1);
                    self.apply_command_suggestion_for_doc(doc, idx);
                }
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                let cmd_line = std::mem::take(&mut self.command_buffer);
                self.command_suggest_selected = 0;
                self.exit_to_idle();
                self.execute_command_line_with_config(doc, config, &cmd_line)
            }
            KeyInput::Char(c) => {
                self.command_buffer.push(c);
                self.command_suggest_selected = 0;
                AppCommand::Redraw
            }
            _ => AppCommand::None,
        }
    }

    /// Executes Vim `:s/old/new/[gi]` (current line) or `:%s/old/new/[gi]` (entire focused text box)
    /// substitution cleanly as a single undoable step. Returns `None` if `line` is not a substitute command.
    fn try_execute_text_substitute(&mut self, doc: &mut Document, line: &str) -> Option<AppCommand> {
        let (whole_field, rest) = if let Some(r) = line.strip_prefix("%s") {
            (true, r)
        } else if let Some(r) = line.strip_prefix('s') {
            (false, r)
        } else {
            return None;
        };
        let delim = rest.chars().next()?;
        if !matches!(delim, '/' | '#' | '|' | ':') {
            return None;
        }
        let body = &rest[delim.len_utf8()..];
        let mut parts: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    if next == delim {
                        cur.push(delim);
                    } else if next == 'n' {
                        cur.push('\n');
                    } else {
                        cur.push('\\');
                        cur.push(next);
                    }
                } else {
                    cur.push('\\');
                }
            } else if c == delim {
                parts.push(std::mem::take(&mut cur));
            } else {
                cur.push(c);
            }
        }
        parts.push(cur);
        if parts.len() < 2 || parts[0].is_empty() {
            self.set_toast("Usage: :s/old/new/g or :%s/old/new/gi");
            return Some(AppCommand::Redraw);
        }
        let pat = &parts[0];
        let repl = &parts[1];
        let flags = parts.get(2).map(String::as_str).unwrap_or("");
        let global = flags.contains('g');
        let ignore_case = flags.contains('i');

        let Some(fid) = self.focused_field.clone() else {
            self.set_toast("Focus a text box first to run :s/old/new/");
            return Some(AppCommand::Redraw);
        };
        let Some((old_val, old_mod)) = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(&fid))
            .map(|f| (f.value.clone(), f.user_modified))
        else {
            return Some(AppCommand::Redraw);
        };

        let replace_in_str = |src: &str| -> (String, usize) {
            if !ignore_case {
                if global {
                    let count = src.matches(pat.as_str()).count();
                    (src.replace(pat.as_str(), repl.as_str()), count)
                } else if let Some(idx) = src.find(pat.as_str()) {
                    let mut out = String::with_capacity(src.len() + repl.len());
                    out.push_str(&src[..idx]);
                    out.push_str(repl);
                    out.push_str(&src[idx + pat.len()..]);
                    (out, 1)
                } else {
                    (src.to_string(), 0)
                }
            } else {
                // Case-insensitive char-level search & replace
                let src_chars: Vec<char> = src.chars().collect();
                let pat_lower: Vec<char> = pat.chars().flat_map(|c| c.to_lowercase()).collect();
                if pat_lower.is_empty() {
                    return (src.to_string(), 0);
                }
                let src_lower: Vec<char> = src_chars
                    .iter()
                    .map(|c| c.to_lowercase().next().unwrap_or(*c))
                    .collect();
                let plen = pat_lower.len();
                let mut out = String::with_capacity(src.len());
                let mut i = 0usize;
                let mut count = 0usize;
                while i < src_chars.len() {
                    if (global || count == 0)
                        && i + plen <= src_lower.len()
                        && src_lower[i..i + plen] == pat_lower[..]
                    {
                        out.push_str(repl);
                        i += plen;
                        count += 1;
                    } else {
                        out.push(src_chars[i]);
                        i += 1;
                    }
                }
                (out, count)
            }
        };

        let (new_val, total_replaced) = if whole_field {
            replace_in_str(&old_val)
        } else {
            let chars: Vec<char> = old_val.chars().collect();
            let (lstart, lend) = vim_line_bounds(&chars, self.insert_cursor.min(chars.len()));
            let prefix: String = chars[..lstart].iter().collect();
            let line_str: String = chars[lstart..lend].iter().collect();
            let suffix: String = chars[lend..].iter().collect();
            let (rep_line, cnt) = replace_in_str(&line_str);
            (format!("{prefix}{rep_line}{suffix}"), cnt)
        };

        if total_replaced == 0 {
            self.set_toast(format!("Pattern not found: {pat}"));
        } else {
            let nlen = new_val.chars().count();
            doc.execute(UndoAction::SetFieldValue {
                page_index: self.page_index,
                field_id: fid,
                old_value: old_val,
                new_value: new_val,
                old_user_modified: old_mod,
            });
            self.insert_cursor = self.insert_cursor.min(nlen.saturating_sub(1));
            self.text_box_normal = true;
            self.set_toast(format!("Substituted {total_replaced} occurrence(s)"));
        }
        Some(AppCommand::Redraw)
    }

    /// Executes a Vim `:` command line (also directly callable from unit tests!).
    pub fn execute_command_line(&mut self, doc: &mut Document, raw: &str) -> AppCommand {
        let mut cfg = AppConfig::default();
        self.execute_command_line_with_config(doc, &mut cfg, raw)
    }

    /// Executes a Vim `:` command line with mutable access to `AppConfig`.
    pub fn execute_command_line_with_config(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        raw: &str,
    ) -> AppCommand {
        let line = raw.trim();
        if line.is_empty() {
            return AppCommand::Redraw;
        }
        // Vim `:s/old/new/[gi]` and `:%s/old/new/[gi]` substitution inside the focused text box!
        if let Some(sub_res) = self.try_execute_text_substitute(doc, line) {
            return sub_res;
        }
        let mut parts = line.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();

        match cmd {
            "w" | "write" => AppCommand::Save { force: false },
            "w!" | "write!" => AppCommand::Save { force: true },
            "q" | "quit" => AppCommand::Quit { force: false },
            "q!" | "quit!" => AppCommand::Quit { force: true },
            "wq" | "x" => AppCommand::SaveAndQuit,
            "mksession" | "mks" => AppCommand::SaveSession,
            "bn" | "bnext" | "tabn" | "tabnext" => AppCommand::SwitchTabDelta { delta: 1 },
            "bp" | "bprev" | "bprevious" | "tabp" | "tabprev" => {
                AppCommand::SwitchTabDelta { delta: -1 }
            }
            "b" | "buffer" => {
                let arg = rest.join(" ");
                let trimmed = arg.trim();
                if trimmed.is_empty() {
                    AppCommand::ListTabs
                } else if let Ok(n) = trimmed.parse::<usize>() {
                    AppCommand::SwitchTabIndex {
                        index: n.saturating_sub(1),
                    }
                } else {
                    AppCommand::SwitchTabMatch {
                        query: trimmed.to_string(),
                    }
                }
            }
            "bd" | "bdelete" | "tabc" | "tabclose" => AppCommand::CloseTab { force: false },
            "bd!" | "bdelete!" | "tabc!" | "tabclose!" => AppCommand::CloseTab { force: true },
            "ls" | "buffers" | "tabs" => AppCommand::ListTabs,
            "e" | "edit" | "open" | "tabe" | "tabnew" | "badd" => {
                let raw_arg = rest.join(" ");
                let trimmed = raw_arg.trim();
                if trimmed.is_empty() {
                    self.set_toast("Usage: :e <file.pdf> or :tabnew <file.pdf>");
                    AppCommand::Redraw
                } else {
                    let candidate = PathBuf::from(trimmed);
                    let resolved = if candidate.exists() {
                        candidate
                    } else if let Some(parent) = doc.pdf_path.parent() {
                        let sibling = parent.join(trimmed);
                        if sibling.exists() {
                            sibling
                        } else {
                            list_sibling_pdfs(&doc.pdf_path, trimmed)
                                .into_iter()
                                .next()
                                .map(|(_, p)| p)
                                .unwrap_or(candidate)
                        }
                    } else {
                        candidate
                    };
                    AppCommand::OpenDocumentTab { path: resolved }
                }
            }
            "export" => {
                // Supports:
                //   :export out.pdf
                //   :export 1-5,8 out.pdf
                //   :export --clean out.pdf
                //   :export 1-5,8 --clean out.pdf
                let mut clean_copy = false;
                let mut positional: Vec<&str> = Vec::new();
                for &tok in &rest {
                    if tok == "--clean" || tok == "clean" {
                        clean_copy = true;
                    } else {
                        positional.push(tok);
                    }
                }
                match positional.as_slice() {
                    [out_path] => AppCommand::Export {
                        path: PathBuf::from(out_path),
                        page_range: None,
                        clean_copy,
                    },
                    [range_spec, out_path] => {
                        match crate::storage::parse_export_page_range(range_spec, doc.page_count()) {
                            Ok(indices) => AppCommand::Export {
                                path: PathBuf::from(out_path),
                                page_range: Some(indices),
                                clean_copy,
                            },
                            Err(e) => {
                                self.set_toast(format!("Invalid page range: {e}"));
                                AppCommand::Redraw
                            }
                        }
                    }
                    _ => {
                        self.set_toast("Usage: :export [1-5,8] [--clean] <path.pdf>");
                        AppCommand::Redraw
                    }
                }
            }
            "expand" => {
                self.cmd_expand(doc, &rest, false);
                AppCommand::Redraw
            }
            "expand-all" => {
                self.cmd_expand(doc, &rest, true);
                AppCommand::Redraw
            }
            "new-page" | "new-page-before" => {
                let before = cmd == "new-page-before";
                let (w, h, guide) = parse_new_page_args(&rest);
                let insert_at = if before {
                    self.page_index
                } else {
                    (self.page_index + 1).min(doc.page_count())
                };
                let new_idx = doc.insert_blank_page(insert_at, w, h, guide);
                self.page_index = new_idx;
                self.focused_field = None;
                self.set_toast(format!("Inserted blank page {}", new_idx + 1));
                AppCommand::PageChanged {
                    page_index: self.page_index,
                }
            }
            "del-page" => {
                match doc.delete_blank_page(self.page_index) {
                    Ok(()) => {
                        if self.page_index >= doc.page_count() && doc.page_count() > 0 {
                            self.page_index = doc.page_count() - 1;
                        }
                        self.focused_field = None;
                        self.set_toast("Deleted inserted blank page");
                        AppCommand::PageChanged {
                            page_index: self.page_index,
                        }
                    }
                    Err(e) => {
                        self.set_toast(e);
                        AppCommand::Redraw
                    }
                }
            }
            "move-page" => {
                if let Some(dest_str) = rest.first() {
                    if let Ok(dest_1) = dest_str.parse::<usize>() {
                        let dest_0 = dest_1.saturating_sub(1);
                        match doc.move_blank_page(self.page_index, dest_0) {
                            Ok(()) => {
                                self.page_index = dest_0.min(doc.page_count().saturating_sub(1));
                                self.set_toast(format!("Moved blank page to {}", self.page_index + 1));
                                return AppCommand::PageChanged {
                                    page_index: self.page_index,
                                };
                            }
                            Err(e) => self.set_toast(e),
                        }
                    } else {
                        self.set_toast("Usage: :move-page <page_number>");
                    }
                } else {
                    self.set_toast("Usage: :move-page <page_number>");
                }
                AppCommand::Redraw
            }
            "rescan" => {
                let target = rest
                    .first()
                    .and_then(|s| s.parse::<usize>().ok())
                    .map(|p| p.saturating_sub(1));
                self.scan_status = "Rescanning...".to_string();
                self.set_toast("Re-scanning (preserving manual fields)");
                AppCommand::TriggerRescan { page_index: target }
            }
            "copen" => {
                if doc.pending_proposal_count() == 0 {
                    self.set_toast("No pending AI proposals");
                } else {
                    self.copen_open = true;
                    self.copen_selected = 0;
                }
                AppCommand::Redraw
            }
            "cclose" => {
                self.copen_open = false;
                AppCommand::Redraw
            }
            "settings" | "set" | "config" => {
                self.copen_open = false;
                self.help_open = false;
                self.settings_open = !self.settings_open;
                self.settings_selected = 0;
                AppCommand::Redraw
            }
            "help" | "h" => {
                self.copen_open = false;
                self.settings_open = false;
                self.help_open = true;
                self.help_scroll = 0;
                AppCommand::Redraw
            }
            "mcp" => {
                if let Some(val) = rest.first().and_then(|s| McpPolicy::parse(s)) {
                    doc.mcp_policy = val;
                    doc.dirty = true;
                    self.set_toast(format!("MCP policy -> {}", val.as_str()));
                } else {
                    self.set_toast(format!(
                        "MCP policy is '{}' (usage: :mcp never|this_document|always)",
                        doc.mcp_policy.as_str()
                    ));
                }
                AppCommand::Redraw
            }
            "side-canvas" => {
                match rest.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                    Some("off") | Some("false") => {
                        doc.side_canvas.enabled = false;
                        self.set_toast("Side-canvas mode disabled");
                    }
                    Some("left") => {
                        doc.side_canvas.enabled = true;
                        doc.side_canvas.side = SideCanvasSide::Left;
                        if let Some(w) = rest.get(1).and_then(|s| s.parse::<f32>().ok()) {
                            doc.side_canvas.width_pt = w.max(20.0);
                        }
                        doc.apply_side_canvas_defaults();
                        self.set_toast(format!(
                            "Side-canvas: left {}pt",
                            doc.side_canvas.width_pt as i32
                        ));
                    }
                    Some("right") => {
                        doc.side_canvas.enabled = true;
                        doc.side_canvas.side = SideCanvasSide::Right;
                        if let Some(w) = rest.get(1).and_then(|s| s.parse::<f32>().ok()) {
                            doc.side_canvas.width_pt = w.max(20.0);
                        }
                        doc.apply_side_canvas_defaults();
                        self.set_toast(format!(
                            "Side-canvas: right {}pt",
                            doc.side_canvas.width_pt as i32
                        ));
                    }
                    _ => self.set_toast("Usage: :side-canvas <left|right|off> [width_pt]"),
                }
                AppCommand::Redraw
            }
            "auto-expand" => {
                match rest.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                    Some("on") | Some("true") | Some("1") => {
                        doc.auto_expand = true;
                        self.set_toast("Auto-expand enabled");
                    }
                    Some("off") | Some("false") | Some("0") => {
                        doc.auto_expand = false;
                        self.set_toast("Auto-expand disabled");
                    }
                    _ => self.set_toast(format!(
                        "auto-expand is {} (usage: :auto-expand on|off)",
                        if doc.auto_expand { "on" } else { "off" }
                    )),
                }
                AppCommand::Redraw
            }
            "export-guides" => {
                match rest.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                    Some("on") | Some("true") | Some("1") => {
                        doc.export_guides = true;
                        self.set_toast("Exporting blank-page guides enabled");
                    }
                    Some("off") | Some("false") | Some("0") => {
                        doc.export_guides = false;
                        self.set_toast("Exporting blank-page guides disabled");
                    }
                    _ => self.set_toast(format!(
                        "export-guides is {} (usage: :export-guides on|off)",
                        if doc.export_guides { "on" } else { "off" }
                    )),
                }
                AppCommand::Redraw
            }
            "ask" => {
                if rest.len() < 2 {
                    self.set_toast("Usage: :ask <pages|.> <prompt>");
                    return AppCommand::Redraw;
                }
                let page_spec = rest[0];
                let prompt = rest[1..].join(" ");
                let pages = crate::app::ask::parse_page_spec(
                    page_spec,
                    self.page_index,
                    doc.page_count(),
                );
                self.set_toast(format!("Asking AI for {} page(s)...", pages.len()));
                AppCommand::RunAsk { pages, prompt }
            }
            "theme" => {
                match rest.first().and_then(|s| ThemeMode::parse(s)) {
                    Some(m) => {
                        config.theme_mode = m;
                        let _ = config.save_default();
                        self.set_toast(format!("Theme -> {}", m.label()));
                        AppCommand::ReloadTheme
                    }
                    None => {
                        self.set_toast(format!(
                            "Theme is {} (usage: :theme auto|dark|light)",
                            config.theme_mode.label()
                        ));
                        AppCommand::Redraw
                    }
                }
            }
            "invert" => {
                let next = match rest.first().map(|s| s.to_ascii_lowercase()).as_deref() {
                    Some("on") | Some("true") | Some("1") => true,
                    Some("off") | Some("false") | Some("0") => false,
                    _ => !self.invert_paper,
                };
                self.invert_paper = next;
                config.invert_paper = next;
                let _ = config.save_default();
                self.set_toast(if next {
                    "Dark paper (Invert) ON"
                } else {
                    "Dark paper (Invert) OFF"
                });
                AppCommand::Redraw
            }
            "toc" | "outline" => {
                self.toc_open = !self.toc_open;
                self.set_toast(if self.toc_open {
                    "Outline & Marks sidebar opened"
                } else {
                    "Outline & Marks sidebar closed"
                });
                AppCommand::Redraw
            }
            "snip" => {
                self.mode = AppMode::Pen;
                self.set_pen_tool(PenToolKind::Select);
                self.set_toast("Select / Snip: drag a region on the page");
                AppCommand::Redraw
            }
            "pages" => {
                self.settings_open = false;
                self.help_open = false;
                self.stamps_open = false;
                self.pages_open = !self.pages_open;
                self.pages_selected = self.page_index;
                AppCommand::Redraw
            }
            "spread" => AppCommand::ToggleSmartSpread,
            "new-note" | "newnote" | "notebook" => {
                let mut guide = PageGuide::Ruled;
                let mut size = crate::storage::NotebookPageSize::A4;
                let mut name: Option<String> = None;
                for arg in rest {
                    if let Some(g) = PageGuide::from_str_opt(arg) {
                        guide = g;
                    } else if let Some(s) = crate::storage::NotebookPageSize::from_str_opt(arg) {
                        size = s;
                    } else {
                        name = Some(arg.to_string());
                    }
                }
                AppCommand::CreateNewNote { guide, size, name }
            }
            "layers" => AppCommand::ToggleLayersPanel,
            "layer" => {
                let arg = rest.join(" ").trim().to_string();
                if arg.is_empty() {
                    AppCommand::ToggleLayersPanel
                } else if let Some(existing) = doc
                    .layers
                    .iter()
                    .find(|l| l.name.eq_ignore_ascii_case(&arg))
                    .map(|l| (l.id, l.name.clone()))
                {
                    doc.set_active_layer(existing.0);
                    self.set_toast(format!("Switched to layer '{}'", existing.1));
                    AppCommand::Redraw
                } else {
                    doc.add_layer(arg.clone());
                    self.set_toast(format!("Created & activated layer '{arg}'"));
                    AppCommand::Redraw
                }
            }
            "guide" => {
                if let Some(arg) = rest.first() {
                    if let Some(g) = PageGuide::from_str_opt(arg) {
                        self.set_page_margin_guide(doc, self.page_index, g);
                        if let Some(pg) = doc.pages.get_mut(self.page_index) {
                            if let PageKind::BlankInserted { ref mut guide } = pg.kind {
                                *guide = g;
                            }
                            doc.bump_revision();
                        }
                        self.set_toast(format!("Page guide set to {}", g.label()));
                    } else {
                        self.set_toast(
                            "Unknown guide (use: blank, dots, ruled, graph, cornell, hex, iso, mm)",
                        );
                    }
                } else {
                    self.set_toast("Usage: :guide blank|dots|ruled|graph|cornell|hex|iso|mm");
                }
                AppCommand::Redraw
            }
            "rotate" => {
                let delta = rest
                    .first()
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(90);
                if delta == 0 {
                    if let Some(pg) = doc.pages.get(self.page_index) {
                        let old_deg = pg.rotation_deg;
                        doc.execute(UndoAction::RotatePage {
                            page_index: self.page_index,
                            old_deg,
                            new_deg: 0,
                        });
                        self.set_toast(format!("Page {} rotation reset to 0 deg", self.page_index + 1));
                    }
                } else {
                    self.rotate_current_page(doc, delta);
                }
                AppCommand::Redraw
            }
            "merge" => {
                if let Some(path) = rest.first() {
                    AppCommand::MergePdf {
                        path: PathBuf::from(path),
                    }
                } else {
                    self.set_toast("Usage: :merge <other.pdf>");
                    AppCommand::Redraw
                }
            }
            "split" => {
                if rest.len() >= 2 {
                    let pages = crate::app::ask::parse_page_spec(
                        rest[0],
                        self.page_index,
                        doc.page_count(),
                    );
                    if pages.is_empty() {
                        self.set_toast("Invalid page range (e.g. :split 1-3,5 out.pdf)");
                        AppCommand::Redraw
                    } else {
                        AppCommand::SplitPdf {
                            pages,
                            dest: PathBuf::from(rest[1]),
                        }
                    }
                } else {
                    self.set_toast("Usage: :split <1-3,5> <out.pdf>");
                    AppCommand::Redraw
                }
            }
            "nav" | "navigate" => {
                self.mode = AppMode::Navigate;
                self.set_toast("NAV mode — hjkl/5j:pan  J/K:half-page  {/}:para  gg/G:top/end  Esc:Normal");
                AppCommand::Redraw
            }
            "fit" => AppCommand::FitPageWidth,
            "vsplit" => {
                if rest.is_empty() {
                    AppCommand::ToggleSplit { path: None }
                } else {
                    let arg = rest.join(" ");
                    if let Some(resolved) = resolve_pdf_in_same_folder(&doc.pdf_path, &arg) {
                        AppCommand::ToggleSplit {
                            path: Some(resolved),
                        }
                    } else {
                        self.set_toast(format!("No matching PDF for '{}' in folder", arg));
                        AppCommand::Redraw
                    }
                }
            }
            "unsplit" => AppCommand::CloseSplit,
            "diff" => {
                if rest.is_empty() {
                    self.set_toast("Usage: :diff <other.pdf>");
                    AppCommand::Redraw
                } else {
                    let arg = rest.join(" ");
                    let direct = PathBuf::from(&arg);
                    if direct.is_file() {
                        AppCommand::OpenDiff { path: direct }
                    } else if let Some(resolved) = resolve_pdf_in_same_folder(&doc.pdf_path, &arg) {
                        AppCommand::OpenDiff { path: resolved }
                    } else {
                        self.set_toast(format!("No matching PDF for '{}' in folder", arg));
                        AppCommand::Redraw
                    }
                }
            }
            "diffoff" => AppCommand::CloseDiff,
            "recent" => AppCommand::OpenQuickSwitcher {
                tab: QuickSwitcherTab::Files,
                initial_query: None,
            },
            "grep" => {
                let q = rest.join(" ").trim().to_string();
                AppCommand::OpenQuickSwitcher {
                    tab: QuickSwitcherTab::FolderSearch,
                    initial_query: if q.is_empty() { None } else { Some(q) },
                }
            }
            "image" => {
                if rest.is_empty() {
                    self.set_toast("Usage: :image <path.png|jpg|svg|webp|bmp>");
                    AppCommand::Redraw
                } else {
                    let arg = rest.join(" ");
                    let direct = PathBuf::from(&arg);
                    if direct.is_file() {
                        AppCommand::InsertImageFile { path: direct }
                    } else if let Some(resolved) = resolve_image_in_same_folder(&doc.pdf_path, &arg) {
                        AppCommand::InsertImageFile { path: resolved }
                    } else {
                        self.set_toast(format!("Image not found: '{}'", arg));
                        AppCommand::Redraw
                    }
                }
            }
            "sign" | "signature" | "signatures" => AppCommand::OpenSignaturePad,
            "stamps" | "stamp" => {
                self.settings_open = false;
                self.help_open = false;
                self.pages_open = false;
                self.stamps_open = !self.stamps_open;
                self.stamps_selected = 0;
                AppCommand::Redraw
            }
            "stamp-save" => {
                let name = if rest.is_empty() {
                    "Custom Stamp".to_string()
                } else {
                    rest.join(" ")
                };
                AppCommand::SaveSelectionAsStamp {
                    name,
                    icon: StampIcon::Star,
                }
            }
            "lang" | "language" => {
                if let Some(arg) = rest.first() {
                    if let Some(lang) = CheckLanguage::parse(arg) {
                        doc.language = Some(lang.code().to_string());
                        doc.dirty = true;
                        doc.bump_revision();
                        self.set_toast(format!(
                            "Document language -> {} ({})",
                            lang.label(),
                            lang.code()
                        ));
                    } else {
                        self.set_toast(
                            "Unknown language (use en|de|it|fr|es|pt|nl|pl|off)",
                        );
                    }
                } else {
                    let cur = self.effective_language(doc, config);
                    self.set_toast(format!(
                        "Language: {} ({}) — usage: :lang en|de|it|fr|es|pt|nl|pl|off",
                        cur.label(),
                        cur.code()
                    ));
                }
                AppCommand::Redraw
            }
            "math" => {
                if let Some(fid) = self.focused_field.clone() {
                    let toggled = doc
                        .pages
                        .get_mut(self.page_index)
                        .and_then(|p| p.find_field_mut(&fid))
                        .map(|f| {
                            f.is_math = !f.is_math;
                            f.user_modified = true;
                            f.is_math
                        });
                    if let Some(now_math) = toggled {
                        doc.dirty = true;
                        doc.bump_revision();
                        self.set_toast(if now_math {
                            "LaTeX Math display ON for focused field"
                        } else {
                            "LaTeX Math display OFF for focused field"
                        });
                    }
                } else {
                    self.set_toast("Focus a text field first to toggle LaTeX math mode");
                }
                AppCommand::Redraw
            }
            "revert" => {
                if !self.revert_save_armed {
                    self.revert_save_armed = true;
                    self.revert_orig_armed = false;
                    self.set_toast("Run :revert again to discard all changes since last save");
                    AppCommand::Redraw
                } else {
                    self.revert_save_armed = false;
                    AppCommand::RevertLastSave
                }
            }
            "revert!" => {
                self.revert_save_armed = false;
                AppCommand::RevertLastSave
            }
            "revert-original" => {
                if !self.revert_orig_armed {
                    self.revert_orig_armed = true;
                    self.revert_save_armed = false;
                    self.set_toast(
                        "Run :revert-original again to erase ALL edits and restore untouched PDF",
                    );
                    AppCommand::Redraw
                } else {
                    self.revert_orig_armed = false;
                    AppCommand::RevertToOriginal
                }
            }
            "revert-original!" => {
                self.revert_orig_armed = false;
                AppCommand::RevertToOriginal
            }
            _ => {
                // Allow `:N` to jump directly to 1-indexed page N like Vim
                if let Ok(page_1) = cmd.parse::<usize>() {
                    return self.goto_page(doc, page_1.saturating_sub(1));
                }
                self.set_toast(format!("Unknown command: :{}", cmd));
                AppCommand::Redraw
            }
        }
    }

    fn cmd_expand(&mut self, doc: &mut Document, args: &[&str], all_pages: bool) {
        let (side, delta) = match args {
            [amt] => match amt.parse::<f32>() {
                Ok(v) => ("all", v),
                Err(_) => {
                    self.set_toast("Usage: :expand [top|right|bottom|left|all] <pt>");
                    return;
                }
            },
            [side, amt] => match amt.parse::<f32>() {
                Ok(v) => (*side, v),
                Err(_) => {
                    self.set_toast("Usage: :expand [top|right|bottom|left|all] <pt>");
                    return;
                }
            },
            _ => {
                self.set_toast("Usage: :expand [top|right|bottom|left|all] <pt>");
                return;
            }
        };

        let indices: Vec<usize> = if all_pages {
            (0..doc.page_count()).collect()
        } else {
            vec![self.page_index]
        };

        let mut changes = Vec::new();
        for idx in indices {
            if let Some(pg) = doc.pages.get(idx) {
                let old_m = pg.margins;
                let mut new_m = old_m;
                match side.to_ascii_lowercase().as_str() {
                    "top" | "t" => new_m.top += delta,
                    "right" | "r" => new_m.right += delta,
                    "bottom" | "b" => new_m.bottom += delta,
                    "left" | "l" => new_m.left += delta,
                    "all" => {
                        new_m.top += delta;
                        new_m.right += delta;
                        new_m.bottom += delta;
                        new_m.left += delta;
                    }
                    _ => {
                        self.set_toast("Unknown side (use top|right|bottom|left|all)");
                        return;
                    }
                }
                new_m.clamp_non_negative();
                changes.push((idx, old_m, new_m));
            }
        }
        if !changes.is_empty() {
            doc.execute(UndoAction::SetMargins { changes });
            self.set_toast(format!(
                "Expanded {} margin by {}pt{}",
                side,
                delta,
                if all_pages { " (all pages)" } else { "" }
            ));
        }
    }

    /// Handles Wacom stylus & pad ExpressKey events (Spec §7).
    pub fn handle_tablet(
        &mut self,
        doc: &mut Document,
        config: &AppConfig,
        ev: TabletInputEvent,
    ) -> AppCommand {
        match ev {
            TabletInputEvent::ProximityIn { is_eraser_end } => {
                self.stylus_eraser_active = is_eraser_end;
                AppCommand::Redraw
            }
            TabletInputEvent::ProximityOut => {
                self.stylus_eraser_active = false;
                self.hover_page_pos = None;
                AppCommand::Redraw
            }
            TabletInputEvent::Motion {
                page_pos,
                pressure,
                tilt_x,
                tilt_y,
            } => {
                self.hover_page_pos = Some(page_pos);
                self.stylus_gestures = config.stylus_gestures;
                let effective_tool = if self.stylus_eraser_active {
                    PenToolKind::Eraser
                } else {
                    self.pen_tool
                };
                if self.dragging_margin.is_some()
                    || self.text_selection_dragging
                    || self.active_transform.is_some()
                    || self.dragging_geometry.is_some()
                    || self.drag_move_anchor.is_some()
                {
                    return self.handle_pointer_motion(
                        doc,
                        config,
                        page_pos,
                        pressure > 0.01,
                        Modifiers::default(),
                    );
                }
                if self.laser_drawing {
                    self.append_laser_point(page_pos);
                    return AppCommand::Redraw;
                }
                if self.active_stroke.is_some() {
                    let curved_p = eval_pressure_curve(pressure, config.pressure_curve);
                    let pos = self.filter_stroke_motion_point(page_pos, config.pen_stabilizer);
                    if let Some(stroke) = &mut self.active_stroke {
                        let eff_p = if stroke.tool == StrokeTool::Highlighter {
                            1.0
                        } else {
                            curved_p
                        };
                        let last = stroke.points.last().copied();
                        if last.map_or(true, |l| l.pos().dist(pos) >= 0.6) {
                            stroke
                                .points
                                .push(StrokePoint::new(pos.x, pos.y, eff_p, tilt_x, tilt_y));
                        }
                    }
                    return AppCommand::Redraw;
                }
                if matches!(effective_tool, PenToolKind::Eraser) && pressure > 0.02 {
                    if !self.eraser_session_active {
                        doc.begin_erase_session(self.page_index);
                        self.eraser_session_active = true;
                    }
                    let r = self.active_eraser_radius(config);
                    doc.erase_at_live(self.page_index, page_pos, r);
                    return AppCommand::Redraw;
                }
                if let Some(start) = self.draft_shape_start {
                    if let PenToolKind::Shape(stool) = effective_tool {
                        let id = format!("sh_{}", doc.alloc_id());
                        self.draft_shape = Some(Shape::snap_from_drag_styled(
                            id,
                            self.page_index,
                            stool,
                            start,
                            page_pos,
                            false,
                            self.active_pen_color(config),
                            self.active_pen_width(config),
                            self.active_stroke_style,
                            self.shape_filled,
                        ));
                        return AppCommand::Redraw;
                    }
                }
                if !self.lasso_points.is_empty() && pressure > 0.01 {
                    if self.lasso_points.last().map_or(true, |l| l.dist(page_pos) >= 2.0) {
                        self.lasso_points.push(page_pos);
                    }
                    return AppCommand::Redraw;
                }
                if let Some(start) = self.selection_start {
                    self.selection_rect = Some(Rect::from_points(start, page_pos));
                    return AppCommand::Redraw;
                }
                if let Some(start) = self.draft_field_start {
                    self.draft_field_rect = Some(Rect::from_points(start, page_pos));
                    return AppCommand::Redraw;
                }
                if let Some(start) = self.snip_start {
                    self.snip_draft_rect = Some(Rect::from_points(start, page_pos));
                    return AppCommand::Redraw;
                }
                AppCommand::Redraw
            }
            TabletInputEvent::Down {
                page_pos,
                pressure,
                tilt_x,
                tilt_y,
                is_eraser_end,
            } => {
                // Spec §7: Stylus tip down auto-enters Pen mode!
                self.stylus_gestures = config.stylus_gestures;
                let effective_tool = if is_eraser_end {
                    PenToolKind::Eraser
                } else {
                    self.pen_tool
                };
                if effective_tool != PenToolKind::Cursor {
                    self.unfocus_text_field(doc);
                } else if self.mode != AppMode::Pen {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                    }
                }
                self.mode = AppMode::Pen;
                self.stylus_eraser_active = is_eraser_end;
                self.hover_page_pos = Some(page_pos);

                // Always allow grabbing page margin handles, geometry tool (when Geometry active),
                // or selection handles directly with stylus too
                if self.hit_test_margin_edge(doc, page_pos).is_some()
                    || effective_tool == PenToolKind::Cursor
                    || effective_tool == PenToolKind::Select
                    || effective_tool == PenToolKind::Geometry
                {
                    return self.handle_pointer_down(
                        doc,
                        config,
                        page_pos,
                        PointerButton::Left,
                        Modifiers::default(),
                    );
                }

                match effective_tool {
                    PenToolKind::Cursor | PenToolKind::Select | PenToolKind::Geometry => {}
                    PenToolKind::Pen => {
                        if !self.check_active_layer_editable(doc) {
                            return AppCommand::Redraw;
                        }
                        let start_pt = self.begin_stroke_snapping(page_pos);
                        let curved_p = eval_pressure_curve(pressure, config.pressure_curve);
                        let id = doc.alloc_id();
                        self.hold_snap_anchor = Some(start_pt);
                        self.hold_snap_triggered = false;
                        self.active_stroke = Some(Stroke {
                            id,
                            page_index: self.page_index,
                            tool: StrokeTool::Pen,
                            style: self.active_stroke_style,
                            color: self.active_pen_color(config),
                            base_width: self.active_pen_width(config),
                            points: vec![StrokePoint::new(
                                start_pt.x, start_pt.y, curved_p, tilt_x, tilt_y,
                            )],
                            layer_id: doc.active_layer_id,
                        });
                    }
                    PenToolKind::Highlighter => {
                        if !self.check_active_layer_editable(doc) {
                            return AppCommand::Redraw;
                        }
                        let start_pt = self.begin_stroke_snapping(page_pos);
                        let id = doc.alloc_id();
                        self.active_stroke = Some(Stroke {
                            id,
                            page_index: self.page_index,
                            tool: StrokeTool::Highlighter,
                            style: self.active_stroke_style,
                            color: self.active_hl_color(config),
                            base_width: self.active_hl_width(config),
                            points: vec![StrokePoint::new(
                                start_pt.x, start_pt.y, 1.0, tilt_x, tilt_y,
                            )],
                            layer_id: doc.active_layer_id,
                        });
                    }
                    PenToolKind::Eraser => {
                        doc.begin_erase_session(self.page_index);
                        self.eraser_session_active = true;
                        let r = self.active_eraser_radius(config);
                        doc.erase_at_live(self.page_index, page_pos, r);
                    }
                    PenToolKind::Pan => {}
                    PenToolKind::TextField => {
                        if !self.check_active_layer_editable(doc) {
                            return AppCommand::Redraw;
                        }
                        self.draft_field_start = Some(page_pos);
                        self.draft_field_rect = Some(Rect::new(page_pos.x, page_pos.y, 0.0, 0.0));
                    }
                    PenToolKind::Shape(_) => {
                        if !self.check_active_layer_editable(doc) {
                            return AppCommand::Redraw;
                        }
                        self.draft_shape_start = Some(page_pos);
                    }
                    PenToolKind::Laser => {
                        self.start_laser_stroke(page_pos);
                    }
                }
                AppCommand::Redraw
            }
            TabletInputEvent::Up => {
                if self.dragging_margin.is_some()
                    || self.text_selection_dragging
                    || self.active_transform.is_some()
                    || self.dragging_geometry.is_some()
                    || self.drag_move_anchor.is_some()
                    || self.laser_drawing
                {
                    self.handle_pointer_up(doc)
                } else {
                    self.finish_pen_gesture(doc)
                }
            }
            TabletInputEvent::PadButton { index } => {
                let action = config
                    .express_keys
                    .get(index)
                    .copied()
                    .unwrap_or(ExpressKeyAction::Undo);
                self.execute_express_key(doc, action)
            }
        }
    }

    pub fn execute_express_key(
        &mut self,
        doc: &mut Document,
        action: ExpressKeyAction,
    ) -> AppCommand {
        match action {
            ExpressKeyAction::Undo => {
                if doc.undo() {
                    self.set_toast("Pad: Undo");
                } else {
                    self.set_toast("Pad: Nothing to undo");
                }
                AppCommand::Redraw
            }
            ExpressKeyAction::Redo => {
                if doc.redo() {
                    self.set_toast("Pad: Redo");
                } else {
                    self.set_toast("Pad: Nothing to redo");
                }
                AppCommand::Redraw
            }
            ExpressKeyAction::ToggleEraser => {
                if self.mode != AppMode::Pen {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                    }
                    self.mode = AppMode::Pen;
                    self.set_pen_tool(PenToolKind::Eraser);
                } else {
                    self.toggle_eraser();
                }
                self.set_toast(format!("Pad: {}", self.pen_tool.label()));
                AppCommand::Redraw
            }
            ExpressKeyAction::PanCamera => {
                if self.mode != AppMode::Pen {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                    }
                    self.mode = AppMode::Pen;
                }
                if self.pen_tool == PenToolKind::Pan {
                    self.pen_tool = self.prev_non_eraser_tool;
                } else {
                    if self.pen_tool != PenToolKind::Eraser {
                        self.prev_non_eraser_tool = self.pen_tool;
                    }
                    self.pen_tool = PenToolKind::Pan;
                }
                self.set_toast(format!("Pad: {}", self.pen_tool.label()));
                AppCommand::Redraw
            }
            ExpressKeyAction::ShapePicker => {
                let next = match self.pen_tool {
                    PenToolKind::Shape(s) => s.next(),
                    _ => QuickShapeTool::Line,
                };
                self.mode = AppMode::Pen;
                self.set_pen_tool(PenToolKind::Shape(next));
                self.set_toast(format!("Pad: Shape {}", next.label()));
                AppCommand::Redraw
            }
            ExpressKeyAction::TogglePenMode => {
                if self.mode == AppMode::Pen {
                    self.mode = AppMode::Normal;
                } else {
                    if self.mode == AppMode::Insert {
                        self.commit_insert_undo(doc);
                    }
                    self.mode = AppMode::Pen;
                }
                self.set_toast(format!("Pad: {} mode", self.mode.label()));
                AppCommand::Redraw
            }
            ExpressKeyAction::Highlighter => {
                self.mode = AppMode::Pen;
                self.set_pen_tool(PenToolKind::Highlighter);
                self.set_toast("Pad: Highlighter");
                AppCommand::Redraw
            }
            ExpressKeyAction::ZoomIn => {
                self.zoom = (self.zoom * 1.15).min(5.0);
                self.set_toast(format!("Pad: Zoom {}%", (self.zoom * 100.0).round() as i32));
                AppCommand::Redraw
            }
            ExpressKeyAction::ZoomOut => {
                self.zoom = (self.zoom / 1.15).max(0.35);
                self.set_toast(format!("Pad: Zoom {}%", (self.zoom * 100.0).round() as i32));
                AppCommand::Redraw
            }
            ExpressKeyAction::NextPage => self.goto_page(doc, self.page_index + 1),
            ExpressKeyAction::PrevPage => self.goto_page(doc, self.page_index.saturating_sub(1)),
            ExpressKeyAction::SavePdf => AppCommand::Save { force: false },
        }
    }

    pub fn handle_palette_hit(&mut self, config: &mut AppConfig, hit: PaletteHit) -> AppCommand {
        match hit {
            PaletteHit::Tool(t) => {
                if self.color_picker_open {
                    self.cancel_color_picker(config);
                }
                self.set_pen_tool(t);
                self.set_toast(format!("Tool: {}", t.label()));
            }
            PaletteHit::ColorIndex(idx) => {
                if self.color_picker_open {
                    self.cancel_color_picker(config);
                }
                match self.pen_tool {
                    PenToolKind::Highlighter => {
                        while config.highlighter_colors.len() <= idx {
                            config.highlighter_colors.push([255, 255, 255, 110]);
                        }
                        self.hl_color_idx = idx;
                    }
                    _ => {
                        while config.pen_colors.len() <= idx {
                            config.pen_colors.push([255, 255, 255, 255]);
                        }
                        self.pen_color_idx = idx;
                    }
                }
            }
            PaletteHit::WidthIndex(idx) => match self.pen_tool {
                PenToolKind::Highlighter => {
                    if idx < config.highlighter_widths.len() {
                        self.hl_width_idx = idx;
                        self.hl_width_override = None;
                    }
                }
                PenToolKind::Eraser => {
                    if idx < config.eraser_radii.len() {
                        self.eraser_radius_idx = idx;
                        self.eraser_radius_override = None;
                    }
                }
                _ => {
                    if idx < config.pen_widths.len() {
                        self.pen_width_idx = idx;
                        self.pen_width_override = None;
                    }
                }
            },
            PaletteHit::WidthValue(val) => {
                self.set_active_width_continuous(val);
            }
            PaletteHit::ToggleFold => {
                self.toolbar_folded = !self.toolbar_folded;
                if self.toolbar_folded && self.color_picker_open {
                    self.cancel_color_picker(config);
                }
            }
            PaletteHit::OpenColorPicker => {
                if self.color_picker_open {
                    self.cancel_color_picker(config);
                } else {
                    self.open_color_picker(config);
                }
            }
        }
        AppCommand::Redraw
    }

    /// Handles mouse pointer down in page coordinates.
    pub fn handle_pointer_down(
        &mut self,
        doc: &mut Document,
        config: &AppConfig,
        page_pos: Point,
        button: PointerButton,
        mods: Modifiers,
    ) -> AppCommand {
        if button != PointerButton::Left {
            return AppCommand::None;
        }
        self.hover_page_pos = Some(page_pos);

        // If a saved vector signature is armed, clicking places it and auto-selects its strokes!
        if let Some(sig) = self.active_signature.clone() {
            self.unfocus_text_field(doc);
            if !mods.shift {
                self.active_signature = None;
            }
            return AppCommand::PlaceSignature {
                page_index: self.page_index,
                center: page_pos,
                signature: sig,
            };
        }

        // If a reusable stamp is armed, clicking places it directly at page_pos!
        if let Some(stamp) = self.active_stamp.clone() {
            self.unfocus_text_field(doc);
            if !mods.shift {
                self.active_stamp = None;
            }
            return AppCommand::PlaceStamp {
                page_index: self.page_index,
                center: page_pos,
                stamp,
            };
        }

        // Check if grabbing one of the 4 always-visible page margin edge handles
        if let Some(edge) = self.hit_test_margin_edge(doc, page_pos) {
            self.unfocus_text_field(doc);
            self.pending_crop_choice = None;
            if let Some(pg) = doc.pages.get_mut(self.page_index) {
                let orig_guide = pg.margin_guide;
                if pg.margins == MarginExpansion::ZERO && pg.margin_guide == PageGuide::Blank {
                    pg.margin_guide = config.default_margin_guide;
                }
                self.dragging_margin = Some(MarginDragState {
                    page_index: self.page_index,
                    edge,
                    orig_margins: pg.margins,
                    orig_crop: pg.crop,
                    orig_guide,
                    start_pt: page_pos,
                    is_screen_space: false,
                    pending_outward_delta: 0.0,
                });
                return AppCommand::Redraw;
            }
        }

        // If `f` hint + cursor text-box placement is active (in ANY mode, including Normal),
        // clicking or dragging places the new text box right at the cursor and dismisses all hints!
        if self.pen_tool == PenToolKind::TextField && (self.hint_mode || self.mode == AppMode::Pen)
        {
            if !self.check_active_layer_editable(doc) {
                return AppCommand::Redraw;
            }
            self.unfocus_text_field(doc);
            self.draft_field_start = Some(page_pos);
            self.draft_field_rect = Some(Rect::new(page_pos.x, page_pos.y, 0.0, 0.0));
            return AppCommand::Redraw;
        }

        if self.mode == AppMode::Pen && self.pen_tool != PenToolKind::Cursor {
            self.stylus_gestures = config.stylus_gestures;
            self.focused_field = None;
            self.pinned_popover_field = None;
            match self.pen_tool {
                PenToolKind::Cursor => {}
                PenToolKind::Pen => {
                    if !self.check_active_layer_editable(doc) {
                        return AppCommand::Redraw;
                    }
                    let start_pt = self.begin_stroke_snapping(page_pos);
                    let id = doc.alloc_id();
                    self.shape_snap_active = mods.ctrl;
                    self.hold_snap_anchor = Some(start_pt);
                    self.hold_snap_triggered = false;
                    self.active_stroke = Some(Stroke {
                        id,
                        page_index: self.page_index,
                        tool: StrokeTool::Pen,
                        style: self.active_stroke_style,
                        color: self.active_pen_color(config),
                        base_width: self.active_pen_width(config),
                        points: vec![StrokePoint::new(start_pt.x, start_pt.y, 0.55, 0.0, 0.0)],
                        layer_id: doc.active_layer_id,
                    });
                }
                PenToolKind::Highlighter => {
                    if !self.check_active_layer_editable(doc) {
                        return AppCommand::Redraw;
                    }
                    let start_pt = self.begin_stroke_snapping(page_pos);
                    let id = doc.alloc_id();
                    self.active_stroke = Some(Stroke {
                        id,
                        page_index: self.page_index,
                        tool: StrokeTool::Highlighter,
                        style: self.active_stroke_style,
                        color: self.active_hl_color(config),
                        base_width: self.active_hl_width(config),
                        points: vec![StrokePoint::new(start_pt.x, start_pt.y, 1.0, 0.0, 0.0)],
                        layer_id: doc.active_layer_id,
                    });
                }
                PenToolKind::Eraser => {
                    doc.begin_erase_session(self.page_index);
                    self.eraser_session_active = true;
                    let r = self.active_eraser_radius(config);
                    doc.erase_at_live(self.page_index, page_pos, r);
                }
                PenToolKind::Pan => {}
                PenToolKind::TextField => {
                    if !self.check_active_layer_editable(doc) {
                        return AppCommand::Redraw;
                    }
                    self.draft_field_start = Some(page_pos);
                    self.draft_field_rect = Some(Rect::new(page_pos.x, page_pos.y, 0.0, 0.0));
                }
                PenToolKind::Shape(_) => {
                    self.draft_shape_start = Some(page_pos);
                }
                PenToolKind::Geometry => {
                    if let Some(gt) = self.geometry_tool {
                        if gt.page_index == self.page_index {
                            let hit_r = (14.0 / self.zoom.max(0.35)).max(10.0);
                            if gt.hit_test_rotate_handle(page_pos, hit_r) {
                                let ptr_ang = (page_pos.y - gt.center.y)
                                    .atan2(page_pos.x - gt.center.x)
                                    .to_degrees();
                                self.dragging_geometry = Some(GeometryDragKind::Rotate {
                                    start_angle_deg: gt.angle_deg,
                                    start_ptr_angle: ptr_ang,
                                });
                                return AppCommand::Redraw;
                            }
                            if gt.hit_test_body(page_pos) {
                                self.dragging_geometry = Some(GeometryDragKind::Move {
                                    start_center: gt.center,
                                    start_page: page_pos,
                                });
                                return AppCommand::Redraw;
                            }
                        }
                    }
                    // Clicking anywhere on page while Geometry tool is active repositions it there
                    if let Some(gt) = &mut self.geometry_tool {
                        gt.page_index = self.page_index;
                        gt.center = page_pos;
                        self.dragging_geometry = Some(GeometryDragKind::Move {
                            start_center: page_pos,
                            start_page: page_pos,
                        });
                    } else {
                        self.geometry_tool = Some(GeometryToolState::new(
                            GeometryToolKind::Ruler,
                            self.page_index,
                            page_pos,
                        ));
                    }
                }
                PenToolKind::Laser => {
                    self.start_laser_stroke(page_pos);
                }
                PenToolKind::Select => {
                    // 0. Check edge crop handles FIRST when image crop mode is active on a selected image
                    if self.image_crop_mode
                        && self.selected_placed_images.len() == 1
                        && self.selected_strokes.is_empty()
                        && self.selected_shapes.is_empty()
                        && self.focused_field.is_none()
                    {
                        if let Some(sel_box) = self.selected_objects_bbox(doc) {
                            let hit_pad = (6.0 / self.zoom.max(0.35)).max(5.0);
                            for (handle, hrect) in image_crop_handle_rects(sel_box, self.zoom) {
                                if hrect.inflate(hit_pad).contains_point(page_pos) {
                                    self.begin_selection_transform(doc, handle, sel_box, page_pos);
                                    return AppCommand::Redraw;
                                }
                            }
                        }
                    }
                    // 1. Check interactive scale / rotate handles FIRST when strokes, shapes, or images are selected
                    if (!self.selected_strokes.is_empty()
                        || !self.selected_shapes.is_empty()
                        || !self.selected_placed_images.is_empty())
                        && self.focused_field.is_none()
                    {
                        if let Some(sel_box) = self.selected_objects_bbox(doc) {
                            let hit_pad = (5.0 / self.zoom.max(0.35)).max(4.0);
                            for (handle, hrect) in selection_handle_rects(sel_box, self.zoom) {
                                if hrect.inflate(hit_pad).contains_point(page_pos) {
                                    self.begin_selection_transform(doc, handle, sel_box, page_pos);
                                    return AppCommand::Redraw;
                                }
                            }
                        }
                    }
                    // 2. Drag inside existing selection bbox to move selected objects
                    if let Some(sel_box) = self.selected_objects_bbox(doc) {
                        let pad = (8.0 / self.zoom.max(0.35)).max(6.0);
                        if sel_box.inflate(pad).contains_point(page_pos) {
                            self.pending_snip = None;
                            self.drag_move_anchor = Some(page_pos);
                            self.drag_move_total = Point::new(0.0, 0.0);
                            return AppCommand::Redraw;
                        }
                    }
                    // 2b. Direct click on a PlacedImage selects it immediately for move/scale/rotate/crop!
                    if let Some(hit_img_id) = doc.pages.get(self.page_index).and_then(|pg| {
                        pg.placed_images
                            .iter()
                            .rev()
                            .find(|im| {
                                doc.is_layer_editable(im.layer_id)
                                    && im.rect.contains_point(page_pos)
                            })
                            .map(|im| im.id.clone())
                    }) {
                        self.selected_strokes.clear();
                        self.selected_shapes.clear();
                        self.selected_fields.clear();
                        self.selected_placed_images = vec![hit_img_id];
                        self.image_crop_mode = false;
                        self.pending_snip = None;
                        self.lasso_points.clear();
                        self.drag_move_anchor = Some(page_pos);
                        self.drag_move_total = Point::new(0.0, 0.0);
                        return AppCommand::Redraw;
                    }
                    self.selected_strokes.clear();
                    self.selected_shapes.clear();
                    self.selected_fields.clear();
                    self.selected_placed_images.clear();
                    self.image_crop_mode = false;
                    self.pending_snip = None;
                    self.lasso_points.clear();
                    match self.select_mode {
                        SelectMode::Rect => {
                            self.selection_start = Some(page_pos);
                            self.selection_rect =
                                Some(Rect::new(page_pos.x, page_pos.y, 0.0, 0.0));
                        }
                        SelectMode::Lasso => {
                            self.selection_start = None;
                            self.selection_rect = None;
                            self.lasso_points.push(page_pos);
                        }
                    }
                }
            }
            return AppCommand::Redraw;
        }

        if self.mode == AppMode::Visual {
            self.selection_start = Some(page_pos);
            self.selection_rect = Some(Rect::new(page_pos.x, page_pos.y, 0.0, 0.0));
            return AppCommand::Redraw;
        }

        // Check focused text-field interactive handles FIRST:
        // Delete (`x`), Bottom-Right Resize, Top-Left Resize, Top-Middle Move Tab / Border!
        if let Some(fid) = self.focused_field.clone() {
            if let Some(focused) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
                .cloned()
            {
                if focused.field_type != FieldType::Checkbox {
                    let (move_tab, del_btn, rsz_tl, rsz_br) =
                        crate::model::field_control_rects_full(focused.rect, self.zoom);
                    let inv_z = 1.0 / self.zoom.max(0.35);
                    let rsz_br_hit = Rect::new(
                        rsz_br.x - 3.0 * inv_z,
                        rsz_br.y - 3.0 * inv_z,
                        rsz_br.w + 6.0 * inv_z,
                        rsz_br.h + 6.0 * inv_z,
                    );
                    let rsz_tl_hit = Rect::new(
                        rsz_tl.x - 3.0 * inv_z,
                        rsz_tl.y - 3.0 * inv_z,
                        rsz_tl.w + 6.0 * inv_z,
                        rsz_tl.h + 6.0 * inv_z,
                    );
                    if del_btn.contains_point(page_pos) {
                        self.delete_focused_field(doc);
                        return AppCommand::Redraw;
                    }
                    if rsz_br_hit.contains_point(page_pos) {
                        if self.mode == AppMode::Insert {
                            self.commit_insert_undo(doc);
                        }
                        self.dragging_field_resize =
                            Some((fid, focused.rect, focused.field_type, false, page_pos));
                        return AppCommand::Redraw;
                    }
                    if rsz_tl_hit.contains_point(page_pos) {
                        if self.mode == AppMode::Insert {
                            self.commit_insert_undo(doc);
                        }
                        self.dragging_field_resize =
                            Some((fid, focused.rect, focused.field_type, true, page_pos));
                        return AppCommand::Redraw;
                    }
                    let edge_tol = 4.0 * inv_z;
                    let outer = Rect::new(
                        focused.rect.x - 2.0 * inv_z,
                        focused.rect.y - 2.0 * inv_z,
                        focused.rect.w + 4.0 * inv_z,
                        focused.rect.h + 4.0 * inv_z,
                    );
                    let inner = Rect::new(
                        focused.rect.x + edge_tol,
                        focused.rect.y + edge_tol,
                        (focused.rect.w - edge_tol * 2.0).max(0.0),
                        (focused.rect.h - edge_tol * 2.0).max(0.0),
                    );
                    let on_border = outer.contains_point(page_pos) && !inner.contains_point(page_pos);
                    if move_tab.contains_point(page_pos) || on_border {
                        if self.mode == AppMode::Insert {
                            self.commit_insert_undo(doc);
                        }
                        self.dragging_field_move = Some((fid, focused.rect, page_pos));
                        return AppCommand::Redraw;
                    }
                }
            }
        }

        // Normal/Insert mode: click on a Fillable Field focuses it (toggles checkbox or enters insert)
        if let Some(page) = doc.pages.get(self.page_index) {
            if let Some(hit) = page
                .active_fields()
                .into_iter()
                .find(|f| doc.is_layer_editable(f.layer_id) && f.rect.contains_point(page_pos))
                .cloned()
            {
                self.text_selection = None;
                self.text_selection_dragging = false;
                if self.mode == AppMode::Insert {
                    self.commit_insert_undo(doc);
                }
                self.focused_field = Some(hit.id.clone());
                if hit.field_type == FieldType::Checkbox {
                    doc.execute(UndoAction::SetFieldChecked {
                        page_index: self.page_index,
                        field_id: hit.id,
                        old_checked: hit.checked,
                        new_checked: !hit.checked,
                        old_user_modified: hit.user_modified,
                    });
                } else {
                    self.enter_insert_mode(doc, true, true);
                }
                return AppCommand::Redraw;
            }
        }

        // Clicking empty space outside any text field ALWAYS unfocuses the text field & exits Insert!
        if self.mode == AppMode::Insert {
            self.ime_preedit = None;
            self.insert_selection_anchor = None;
            self.insert_text_dragging = false;
            self.commit_insert_undo(doc);
            self.exit_to_idle();
        }
        self.focused_field = None;
        self.pinned_popover_field = None;

        // Normal mode (or Pen mode with Cursor tool): if clicking a PlacedImage (or its handles),
        // select it directly in Select tool so move/scale/rotate/crop/opacity work effortlessly!
        if self.mode == AppMode::Normal
            || (self.mode == AppMode::Pen && self.pen_tool == PenToolKind::Cursor)
        {
            if let Some(hit_img_id) = doc.pages.get(self.page_index).and_then(|pg| {
                pg.placed_images
                    .iter()
                    .rev()
                    .find(|im| {
                        doc.is_layer_editable(im.layer_id) && im.rect.contains_point(page_pos)
                    })
                    .map(|im| im.id.clone())
            }) {
                self.mode = AppMode::Pen;
                self.set_pen_tool(PenToolKind::Select);
                self.selected_strokes.clear();
                self.selected_shapes.clear();
                self.selected_fields.clear();
                self.selected_placed_images = vec![hit_img_id];
                self.image_crop_mode = false;
                self.text_selection = None;
                self.text_selection_dragging = false;
                self.drag_move_anchor = Some(page_pos);
                self.drag_move_total = Point::new(0.0, 0.0);
                return AppCommand::Redraw;
            }
            self.selected_strokes.clear();
            self.selected_shapes.clear();
            self.selected_fields.clear();
            self.selected_placed_images.clear();
            self.image_crop_mode = false;
            self.pending_snip = None;
            self.selection_start = None;
            self.selection_rect = None;
            self.text_selection_dragging = true;
            self.text_selection = Some(TextSelection {
                page_index: self.page_index,
                anchor: page_pos,
                head: page_pos,
                rects: Vec::new(),
                text: String::new(),
            });
            return AppCommand::Redraw;
        }
        AppCommand::None
    }

    pub fn selected_objects_bbox(&self, doc: &Document) -> Option<Rect> {
        if self.selected_strokes.is_empty()
            && self.selected_shapes.is_empty()
            && self.selected_fields.is_empty()
            && self.selected_placed_images.is_empty()
        {
            return None;
        }
        let pg = doc.pages.get(self.page_index)?;
        let mut acc: Option<Rect> = None;
        for s in &pg.strokes {
            if self.selected_strokes.contains(&s.id) {
                if let Some(b) = s.bounding_box() {
                    acc = Some(match acc {
                        Some(a) => a.union(&b),
                        None => b,
                    });
                }
            }
        }
        for sh in &pg.shapes {
            if self.selected_shapes.contains(&sh.id) {
                let b = sh.bounding_box();
                acc = Some(match acc {
                    Some(a) => a.union(&b),
                    None => b,
                });
            }
        }
        for f in &pg.fields {
            if !f.deleted && self.selected_fields.contains(&f.id) {
                acc = Some(match acc {
                    Some(a) => a.union(&f.rect),
                    None => f.rect,
                });
            }
        }
        for im in &pg.placed_images {
            if self.selected_placed_images.contains(&im.id) {
                acc = Some(match acc {
                    Some(a) => a.union(&im.rect),
                    None => im.rect,
                });
            }
        }
        acc
    }

    /// Snaps the starting point of a Pen/Highlighter stroke onto a visible Geometry Tool's
    /// straight edge or protractor arc if within 14 pt, initializing `stabilizer_pos`.
    fn begin_stroke_snapping(&mut self, page_pos: Point) -> Point {
        self.geometry_snap_lock = None;
        self.geometry_snap_readout = None;
        let mut start = page_pos;
        if let Some(gt) = self.geometry_tool {
            if gt.page_index == self.page_index {
                let snap_dist = (14.0 / self.zoom.max(0.45)).clamp(10.0, 22.0);
                if let Some((snapped, lock)) = gt.try_snap_start(page_pos, snap_dist) {
                    start = snapped;
                    self.geometry_snap_lock = Some(lock);
                    let (_, readout) = GeometryToolState::snap_motion(lock, snapped);
                    self.geometry_snap_readout = Some(readout);
                }
            }
        }
        self.stabilizer_pos = Some(start);
        start
    }

    /// Filters a live Pen/Highlighter motion point through active Geometry Tool snapping (if locked)
    /// and/or exponential/pulled-string Pen Stabilizer (`stabilizer` in `0.0..=1.0`).
    fn filter_stroke_motion_point(&mut self, raw_pos: Point, stabilizer: f32) -> Point {
        if let Some(lock) = self.geometry_snap_lock {
            let (snapped, readout) = GeometryToolState::snap_motion(lock, raw_pos);
            self.geometry_snap_readout = Some(readout);
            self.stabilizer_pos = Some(snapped);
            return snapped;
        }
        let s = stabilizer.clamp(0.0, 1.0);
        if s <= 0.01 {
            self.stabilizer_pos = Some(raw_pos);
            return raw_pos;
        }
        let prev = self.stabilizer_pos.unwrap_or(raw_pos);
        // Smooth exponential + pulled-string blend: s=0 -> alpha=1.0 (raw), s=1.0 -> alpha=0.14 (silky)
        let alpha = (1.0 - s * 0.86).clamp(0.14, 1.0);
        let smoothed = Point::new(
            prev.x + (raw_pos.x - prev.x) * alpha,
            prev.y + (raw_pos.y - prev.y) * alpha,
        );
        self.stabilizer_pos = Some(smoothed);
        smoothed
    }

    /// Attempts to hold-snap the active Pen stroke into a recognized geometric `Shape`
    /// when the stylus/pointer has been held stationary for ~450 ms (Feature #3).
    /// Returns `true` if the active stroke was snapped into a live geometric `draft_shape`.
    pub fn try_hold_snap_active_stroke(&mut self, doc: &mut Document) -> bool {
        if !self.stylus_gestures || self.hold_snap_triggered {
            return false;
        }
        let Some(stroke) = self.active_stroke.as_ref() else {
            return false;
        };
        if stroke.tool != StrokeTool::Pen || stroke.points.len() < 4 {
            return false;
        }
        let mut arc_len = 0.0_f32;
        for w in stroke.points.windows(2) {
            arc_len += w[0].pos().dist(w[1].pos());
        }
        if arc_len < 22.0 {
            return false;
        }
        let sh_id = format!("sh_{}", doc.alloc_id());
        match recognize_or_smooth(stroke, sh_id) {
            RecognizedDrawing::Shape { mut shape, name } => {
                if self.shape_filled {
                    shape.set_fill_enabled(true);
                }
                self.active_stroke = None;
                self.draft_shape = Some(shape);
                self.hold_snap_triggered = true;
                self.set_toast(format!("Hold-snapped {}", name));
                true
            }
            RecognizedDrawing::SmoothedStroke(_) => false,
        }
    }

    /// Begins an interactive corner-scale, rotation, or image-crop drag on selected objects.
    fn begin_selection_transform(
        &mut self,
        doc: &Document,
        handle: SelectionHandle,
        orig_bbox: Rect,
        start_page: Point,
    ) {
        let Some(pg) = doc.pages.get(self.page_index) else {
            return;
        };
        let orig_strokes: Vec<Stroke> = pg
            .strokes
            .iter()
            .filter(|s| self.selected_strokes.contains(&s.id))
            .cloned()
            .collect();
        let orig_shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        let orig_images: Vec<PlacedImage> = pg
            .placed_images
            .iter()
            .filter(|im| self.selected_placed_images.contains(&im.id))
            .cloned()
            .collect();
        if orig_strokes.is_empty() && orig_shapes.is_empty() && orig_images.is_empty() {
            return;
        }
        self.pending_snip = None;
        self.active_transform = Some(SelectionTransformState {
            handle,
            orig_bbox,
            center: orig_bbox.center(),
            start_page,
            orig_strokes,
            orig_shapes,
            orig_images,
            current_angle_deg: 0.0,
        });
    }

    /// Updates live preview of selected strokes, shapes & placed images during handle drag.
    fn update_selection_transform(
        &mut self,
        doc: &mut Document,
        page_pos: Point,
        shift_held: bool,
    ) {
        let Some(tf) = self.active_transform.as_mut() else {
            return;
        };
        let Some(pg) = doc.pages.get_mut(self.page_index) else {
            return;
        };

        match tf.handle {
            SelectionHandle::Rotate => {
                let a0 = (tf.start_page.y - tf.center.y).atan2(tf.start_page.x - tf.center.x);
                let a1 = (page_pos.y - tf.center.y).atan2(page_pos.x - tf.center.x);
                let mut deg = (a1 - a0).to_degrees();
                if shift_held {
                    deg = (deg / 15.0).round() * 15.0;
                }
                tf.current_angle_deg = deg;
                let rad = deg.to_radians();
                for orig in &tf.orig_strokes {
                    if let Some(slot) = pg.strokes.iter_mut().find(|s| s.id == orig.id) {
                        *slot = orig.clone();
                        slot.rotate_about(tf.center, rad);
                    }
                }
                for orig in &tf.orig_shapes {
                    if let Some(slot) = pg.shapes.iter_mut().find(|sh| sh.id == orig.id) {
                        *slot = orig.clone();
                        slot.rotate_about(tf.center, rad);
                    }
                }
                for orig in &tf.orig_images {
                    if let Some(slot) = pg.placed_images.iter_mut().find(|im| im.id == orig.id) {
                        *slot = orig.clone();
                        let mut next_deg = (orig.rotation_deg + deg) % 360.0;
                        if next_deg > 180.0 {
                            next_deg -= 360.0;
                        } else if next_deg < -180.0 {
                            next_deg += 360.0;
                        }
                        slot.rotation_deg = next_deg;
                    }
                }
            }
            SelectionHandle::TopLeft
            | SelectionHandle::TopRight
            | SelectionHandle::BottomRight
            | SelectionHandle::BottomLeft => {
                let b = tf.orig_bbox;
                let (anchor, orig_dx, orig_dy) = match tf.handle {
                    SelectionHandle::TopLeft => {
                        (Point::new(b.right(), b.bottom()), -b.w, -b.h)
                    }
                    SelectionHandle::TopRight => {
                        (Point::new(b.x, b.bottom()), b.w, -b.h)
                    }
                    SelectionHandle::BottomRight => (Point::new(b.x, b.y), b.w, b.h),
                    SelectionHandle::BottomLeft => {
                        (Point::new(b.right(), b.y), -b.w, b.h)
                    }
                    _ => unreachable!(),
                };
                let raw_sx = if orig_dx.abs() > 1.0 {
                    (page_pos.x - anchor.x) / orig_dx
                } else {
                    1.0
                };
                let raw_sy = if orig_dy.abs() > 1.0 {
                    (page_pos.y - anchor.y) / orig_dy
                } else {
                    1.0
                };
                let (sx, sy) = if shift_held {
                    // Shift allows free non-uniform scaling
                    (raw_sx.clamp(0.1, 8.0), raw_sy.clamp(0.1, 8.0))
                } else {
                    // Proportional scaling by default
                    let uni = if raw_sx.abs() >= raw_sy.abs() {
                        raw_sx
                    } else {
                        raw_sy
                    }
                    .clamp(0.1, 8.0);
                    (uni, uni)
                };
                for orig in &tf.orig_strokes {
                    if let Some(slot) = pg.strokes.iter_mut().find(|s| s.id == orig.id) {
                        *slot = orig.clone();
                        slot.scale_about(anchor, sx, sy);
                    }
                }
                for orig in &tf.orig_shapes {
                    if let Some(slot) = pg.shapes.iter_mut().find(|sh| sh.id == orig.id) {
                        *slot = orig.clone();
                        slot.scale_about(anchor, sx, sy);
                    }
                }
                for orig in &tf.orig_images {
                    if let Some(slot) = pg.placed_images.iter_mut().find(|im| im.id == orig.id) {
                        *slot = orig.clone();
                        let nx = anchor.x + (orig.rect.x - anchor.x) * sx;
                        let ny = anchor.y + (orig.rect.y - anchor.y) * sy;
                        let nw = (orig.rect.w * sx).max(12.0);
                        let nh = (orig.rect.h * sy).max(12.0);
                        slot.rect = Rect::new(nx, ny, nw, nh);
                    }
                }
            }
            SelectionHandle::CropTop
            | SelectionHandle::CropRight
            | SelectionHandle::CropBottom
            | SelectionHandle::CropLeft => {
                let dx = page_pos.x - tf.start_page.x;
                let dy = page_pos.y - tf.start_page.y;
                for orig in &tf.orig_images {
                    if let Some(slot) = pg.placed_images.iter_mut().find(|im| im.id == orig.id) {
                        *slot = orig.clone();
                        let [u0, v0, u1, v1] = orig.normalized_crop_uv();
                        let uv_w = (u1 - u0).max(0.05);
                        let uv_h = (v1 - v0).max(0.05);
                        let full_w = orig.rect.w / uv_w;
                        let full_h = orig.rect.h / uv_h;
                        let min_uv = 0.08_f32;
                        let mut nu0 = u0;
                        let mut nv0 = v0;
                        let mut nu1 = u1;
                        let mut nv1 = v1;
                        match tf.handle {
                            SelectionHandle::CropLeft => {
                                nu0 = (u0 + dx / full_w.max(1.0)).clamp(0.0, u1 - min_uv);
                            }
                            SelectionHandle::CropRight => {
                                nu1 = (u1 + dx / full_w.max(1.0)).clamp(u0 + min_uv, 1.0);
                            }
                            SelectionHandle::CropTop => {
                                nv0 = (v0 + dy / full_h.max(1.0)).clamp(0.0, v1 - min_uv);
                            }
                            SelectionHandle::CropBottom => {
                                nv1 = (v1 + dy / full_h.max(1.0)).clamp(v0 + min_uv, 1.0);
                            }
                            _ => {}
                        }
                        let full_x0 = orig.rect.x - u0 * full_w;
                        let full_y0 = orig.rect.y - v0 * full_h;
                        slot.crop_uv = [nu0, nv0, nu1, nv1];
                        slot.rect = Rect::new(
                            full_x0 + nu0 * full_w,
                            full_y0 + nv0 * full_h,
                            ((nu1 - nu0) * full_w).max(12.0),
                            ((nv1 - nv0) * full_h).max(12.0),
                        );
                    }
                }
            }
        }
        doc.bump_revision();
    }

    /// Commits an active scale/rotate/crop handle drag as a single undoable step.
    fn commit_selection_transform(&mut self, doc: &mut Document) {
        let Some(tf) = self.active_transform.take() else {
            return;
        };
        let Some(pg) = doc.pages.get(self.page_index) else {
            return;
        };
        let mut actions = Vec::new();
        if !tf.orig_strokes.is_empty() {
            let new_strokes: Vec<Stroke> = tf
                .orig_strokes
                .iter()
                .filter_map(|o| pg.strokes.iter().find(|s| s.id == o.id).cloned())
                .collect();
            if new_strokes != tf.orig_strokes {
                actions.push(UndoAction::ReplaceStrokes {
                    page_index: self.page_index,
                    old_strokes: tf.orig_strokes,
                    new_strokes,
                });
            }
        }
        if !tf.orig_shapes.is_empty() {
            let new_shapes: Vec<Shape> = tf
                .orig_shapes
                .iter()
                .filter_map(|o| pg.shapes.iter().find(|sh| sh.id == o.id).cloned())
                .collect();
            if new_shapes != tf.orig_shapes {
                actions.push(UndoAction::ReplaceShapes {
                    page_index: self.page_index,
                    old_shapes: tf.orig_shapes,
                    new_shapes,
                });
            }
        }
        if !tf.orig_images.is_empty() {
            let new_images: Vec<PlacedImage> = tf
                .orig_images
                .iter()
                .filter_map(|o| pg.placed_images.iter().find(|im| im.id == o.id).cloned())
                .collect();
            if new_images != tf.orig_images {
                actions.push(UndoAction::ReplacePlacedImages {
                    page_index: self.page_index,
                    old_images: tf.orig_images,
                    new_images,
                });
            }
        }
        if actions.len() == 1 {
            doc.undo_stack.push(actions.pop().unwrap());
            doc.dirty = true;
        } else if !actions.is_empty() {
            doc.undo_stack.push(UndoAction::Batch(actions));
            doc.dirty = true;
        }
    }

    /// Flips all selected strokes & shapes horizontally (`horizontal = true`) or vertically in 1 undo step.
    pub fn flip_selected_objects(&mut self, doc: &mut Document, horizontal: bool) -> bool {
        let Some(bbox) = self.selected_objects_bbox(doc) else {
            return false;
        };
        let center = bbox.center();
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let old_strokes: Vec<Stroke> = pg
            .strokes
            .iter()
            .filter(|s| self.selected_strokes.contains(&s.id))
            .cloned()
            .collect();
        let old_shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        if old_strokes.is_empty() && old_shapes.is_empty() {
            return false;
        }
        let mut new_strokes = old_strokes.clone();
        for s in &mut new_strokes {
            if horizontal {
                s.flip_h(center.x);
            } else {
                s.flip_v(center.y);
            }
        }
        let mut new_shapes = old_shapes.clone();
        for sh in &mut new_shapes {
            if horizontal {
                sh.flip_h(center.x);
            } else {
                sh.flip_v(center.y);
            }
        }
        let mut actions = Vec::new();
        if !old_strokes.is_empty() {
            actions.push(UndoAction::ReplaceStrokes {
                page_index: self.page_index,
                old_strokes,
                new_strokes,
            });
        }
        if !old_shapes.is_empty() {
            actions.push(UndoAction::ReplaceShapes {
                page_index: self.page_index,
                old_shapes,
                new_shapes,
            });
        }
        let action = if actions.len() == 1 {
            actions.pop().unwrap()
        } else {
            UndoAction::Batch(actions)
        };
        doc.execute(action);
        self.set_toast(if horizontal {
            "Flipped selection horizontally"
        } else {
            "Flipped selection vertically"
        });
        true
    }

    /// Duplicates all selected strokes & shapes offset by `(+16, +16) pt` in 1 undoable step,
    /// shifting selection onto the newly created duplicates.
    pub fn duplicate_selected_objects(&mut self, doc: &mut Document) -> bool {
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let src_strokes: Vec<Stroke> = pg
            .strokes
            .iter()
            .filter(|s| self.selected_strokes.contains(&s.id))
            .cloned()
            .collect();
        let src_shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        if src_strokes.is_empty() && src_shapes.is_empty() {
            return false;
        }
        let mut actions = Vec::with_capacity(src_strokes.len() + src_shapes.len());
        let mut new_s_ids = Vec::with_capacity(src_strokes.len());
        let mut new_sh_ids = Vec::with_capacity(src_shapes.len());
        for mut s in src_strokes {
            s.id = doc.alloc_id();
            s.page_index = self.page_index;
            s.translate(16.0, 16.0);
            new_s_ids.push(s.id);
            actions.push(UndoAction::AddStroke {
                page_index: self.page_index,
                stroke: s,
            });
        }
        for mut sh in src_shapes {
            sh.id = format!("sh_{}", doc.alloc_id());
            sh.page_index = self.page_index;
            sh.translate(16.0, 16.0);
            new_sh_ids.push(sh.id.clone());
            actions.push(UndoAction::AddShape {
                page_index: self.page_index,
                shape: sh,
            });
        }
        let action = if actions.len() == 1 {
            actions.pop().unwrap()
        } else {
            UndoAction::Batch(actions)
        };
        doc.execute(action);
        self.selected_strokes = new_s_ids;
        self.selected_shapes = new_sh_ids;
        self.pending_snip = None;
        self.set_toast("Duplicated selection (Ctrl+Z to undo)");
        true
    }

    /// Copies selected strokes & shapes into the internal cross-page / cross-tab vector clipboard.
    pub fn copy_selected_objects(&mut self, doc: &Document) -> bool {
        let Some(bbox) = self.selected_objects_bbox(doc) else {
            return false;
        };
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let strokes: Vec<Stroke> = pg
            .strokes
            .iter()
            .filter(|s| self.selected_strokes.contains(&s.id))
            .cloned()
            .collect();
        let shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        if strokes.is_empty() && shapes.is_empty() {
            return false;
        }
        let total = strokes.len() + shapes.len();
        self.object_clipboard = Some(ObjectClipboard {
            strokes,
            shapes,
            center: bbox.center(),
        });
        self.set_toast(format!("Copied {} object(s) to clipboard", total));
        true
    }

    /// Pastes strokes & shapes from the internal vector clipboard onto the current page in 1 undo step.
    pub fn paste_selected_objects(&mut self, doc: &mut Document) -> bool {
        let Some(clip) = self.object_clipboard.clone() else {
            return false;
        };
        if clip.strokes.is_empty() && clip.shapes.is_empty() {
            return false;
        }
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        // If pasting onto a different page where original center is out of bounds, center on page;
        // otherwise offset gently by (+18, +18) pt so the pasted copy is immediately visible!
        let total = pg.total_rect();
        let (dx, dy) = if total.contains_point(clip.center) {
            (18.0, 18.0)
        } else {
            let tc = total.center();
            (tc.x - clip.center.x, tc.y - clip.center.y)
        };
        let mut actions = Vec::with_capacity(clip.strokes.len() + clip.shapes.len());
        let mut new_s_ids = Vec::with_capacity(clip.strokes.len());
        let mut new_sh_ids = Vec::with_capacity(clip.shapes.len());
        for mut s in clip.strokes {
            s.id = doc.alloc_id();
            s.page_index = self.page_index;
            s.translate(dx, dy);
            new_s_ids.push(s.id);
            actions.push(UndoAction::AddStroke {
                page_index: self.page_index,
                stroke: s,
            });
        }
        for mut sh in clip.shapes {
            sh.id = format!("sh_{}", doc.alloc_id());
            sh.page_index = self.page_index;
            sh.translate(dx, dy);
            new_sh_ids.push(sh.id.clone());
            actions.push(UndoAction::AddShape {
                page_index: self.page_index,
                shape: sh,
            });
        }
        let action = if actions.len() == 1 {
            actions.pop().unwrap()
        } else {
            UndoAction::Batch(actions)
        };
        doc.execute(action);
        self.selected_strokes = new_s_ids;
        self.selected_shapes = new_sh_ids;
        self.selected_fields.clear();
        self.selected_placed_images.clear();
        self.pending_snip = None;
        self.set_toast("Pasted objects onto page");
        true
    }

    /// Batch-recolors all currently selected strokes & shapes in 1 undoable step.
    pub fn batch_recolor_selected(&mut self, doc: &mut Document, color: [u8; 4]) -> bool {
        if self.selected_strokes.is_empty() && self.selected_shapes.is_empty() {
            return false;
        }
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let old_strokes: Vec<Stroke> = pg
            .strokes
            .iter()
            .filter(|s| self.selected_strokes.contains(&s.id))
            .cloned()
            .collect();
        let old_shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        if old_strokes.is_empty() && old_shapes.is_empty() {
            return false;
        }
        let mut new_strokes = old_strokes.clone();
        for s in &mut new_strokes {
            let alpha = if s.tool == StrokeTool::Highlighter {
                s.color[3].min(130).max(90)
            } else {
                255
            };
            s.color = [color[0], color[1], color[2], alpha];
        }
        let mut new_shapes = old_shapes.clone();
        for sh in &mut new_shapes {
            sh.set_color([color[0], color[1], color[2], 255]);
        }
        let mut actions = Vec::new();
        if !old_strokes.is_empty() {
            actions.push(UndoAction::ReplaceStrokes {
                page_index: self.page_index,
                old_strokes,
                new_strokes,
            });
        }
        if !old_shapes.is_empty() {
            actions.push(UndoAction::ReplaceShapes {
                page_index: self.page_index,
                old_shapes,
                new_shapes,
            });
        }
        doc.execute(if actions.len() == 1 {
            actions.pop().unwrap()
        } else {
            UndoAction::Batch(actions)
        });
        true
    }

    /// Batch-updates stroke width on all currently selected strokes & shapes in 1 undoable step.
    pub fn batch_rewidth_selected(&mut self, doc: &mut Document, width: f32) -> bool {
        if self.selected_strokes.is_empty() && self.selected_shapes.is_empty() {
            return false;
        }
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let old_strokes: Vec<Stroke> = pg
            .strokes
            .iter()
            .filter(|s| self.selected_strokes.contains(&s.id))
            .cloned()
            .collect();
        let old_shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        if old_strokes.is_empty() && old_shapes.is_empty() {
            return false;
        }
        let w = width.clamp(0.4, 48.0);
        let mut new_strokes = old_strokes.clone();
        for s in &mut new_strokes {
            s.base_width = w;
        }
        let mut new_shapes = old_shapes.clone();
        for sh in &mut new_shapes {
            sh.stroke_width = w;
        }
        let mut actions = Vec::new();
        if !old_strokes.is_empty() {
            actions.push(UndoAction::ReplaceStrokes {
                page_index: self.page_index,
                old_strokes,
                new_strokes,
            });
        }
        if !old_shapes.is_empty() {
            actions.push(UndoAction::ReplaceShapes {
                page_index: self.page_index,
                old_shapes,
                new_shapes,
            });
        }
        doc.execute(if actions.len() == 1 {
            actions.pop().unwrap()
        } else {
            UndoAction::Batch(actions)
        });
        true
    }

    /// Batch-updates `StrokeStyle` on all currently selected strokes & shapes in 1 undoable step.
    pub fn batch_restyle_selected(&mut self, doc: &mut Document, style: StrokeStyle) -> bool {
        if self.selected_strokes.is_empty() && self.selected_shapes.is_empty() {
            return false;
        }
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let old_strokes: Vec<Stroke> = pg
            .strokes
            .iter()
            .filter(|s| self.selected_strokes.contains(&s.id))
            .cloned()
            .collect();
        let old_shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        if old_strokes.is_empty() && old_shapes.is_empty() {
            return false;
        }
        let mut new_strokes = old_strokes.clone();
        for s in &mut new_strokes {
            s.style = style;
        }
        let mut new_shapes = old_shapes.clone();
        for sh in &mut new_shapes {
            sh.stroke_style = style.for_shape();
        }
        let mut actions = Vec::new();
        if !old_strokes.is_empty() {
            actions.push(UndoAction::ReplaceStrokes {
                page_index: self.page_index,
                old_strokes,
                new_strokes,
            });
        }
        if !old_shapes.is_empty() {
            actions.push(UndoAction::ReplaceShapes {
                page_index: self.page_index,
                old_shapes,
                new_shapes,
            });
        }
        doc.execute(if actions.len() == 1 {
            actions.pop().unwrap()
        } else {
            UndoAction::Batch(actions)
        });
        true
    }

    /// Batch-toggles translucent fill on all currently selected fillable shapes in 1 undoable step.
    pub fn batch_toggle_shape_fill_selected(&mut self, doc: &mut Document, filled: bool) -> bool {
        if self.selected_shapes.is_empty() {
            return false;
        }
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let old_shapes: Vec<Shape> = pg
            .shapes
            .iter()
            .filter(|sh| self.selected_shapes.contains(&sh.id))
            .cloned()
            .collect();
        if old_shapes.is_empty() {
            return false;
        }
        let mut new_shapes = old_shapes.clone();
        for sh in &mut new_shapes {
            sh.set_fill_enabled(filled);
        }
        doc.execute(UndoAction::ReplaceShapes {
            page_index: self.page_index,
            old_shapes,
            new_shapes,
        });
        true
    }

    /// Activates (or switches) the interactive Geometry Tool overlay centered on the current page.
    pub fn activate_geometry_tool(&mut self, doc: &Document, kind: GeometryToolKind) {
        let center = if let Some(prev) = self.geometry_tool {
            if prev.page_index == self.page_index {
                prev.center
            } else {
                doc.pages
                    .get(self.page_index)
                    .map(|p| p.total_rect().center())
                    .unwrap_or(Point::new(300.0, 400.0))
            }
        } else {
            doc.pages
                .get(self.page_index)
                .map(|p| p.total_rect().center())
                .unwrap_or(Point::new(300.0, 400.0))
        };
        self.geometry_tool = Some(GeometryToolState::new(kind, self.page_index, center));
        self.set_toast(format!(
            "{} active — drag to position, rotate handle or [/] to angle, draw with Pen/Highlighter to snap",
            kind.label()
        ));
    }

    /// Hides any active Geometry Tool overlay.
    pub fn hide_geometry_tool(&mut self) {
        self.geometry_tool = None;
        self.dragging_geometry = None;
        self.geometry_snap_lock = None;
        self.geometry_snap_readout = None;
    }

    /// Rotates the active Geometry Tool overlay by `delta_deg` degrees (snapping to 15° when `snap_15`).
    pub fn rotate_geometry_tool(&mut self, delta_deg: f32, snap_15: bool) -> bool {
        let Some(gt) = self.geometry_tool.as_mut() else {
            return false;
        };
        gt.angle_deg = GeometryToolState::snap_angle(gt.angle_deg + delta_deg, snap_15);
        let msg = format!("{} {:.1}°", gt.kind.label(), gt.angle_deg);
        self.set_toast(msg);
        true
    }

    /// Starts a new ephemeral Laser Pointer trail on the current page (never mutates `Document`).
    pub fn start_laser_stroke(&mut self, page_pos: Point) {
        self.laser_drawing = true;
        self.laser_fade_alpha = 1.0;
        self.laser_last_activity = Some(Instant::now());
        self.laser_trails.push(LaserTrail {
            page_index: self.page_index,
            points: vec![page_pos],
        });
    }

    /// Appends a point to the active ephemeral Laser Pointer trail.
    pub fn append_laser_point(&mut self, page_pos: Point) {
        self.laser_fade_alpha = 1.0;
        self.laser_last_activity = Some(Instant::now());
        if let Some(trail) = self.laser_trails.last_mut() {
            if trail.points.last().map_or(true, |l| l.dist(page_pos) >= 1.2) {
                trail.points.push(page_pos);
            }
        }
    }

    /// Finishes the active Laser Pointer stroke and records the idle start timestamp for the 2-second fade.
    pub fn finish_laser_stroke(&mut self) {
        self.laser_drawing = false;
        self.laser_last_activity = Some(Instant::now());
    }

    /// Evaluates the 2-second idle hold + 500 ms smooth fade for active Laser Pointer trails.
    /// Returns `(still_animating, changed)`:
    /// - While drawing or < 2.0 s idle: `(false, false)` (caller waits on one-shot 2s timer).
    /// - Between 2.0 s and 2.5 s idle: smoothly updates `laser_fade_alpha` and returns `(true, true)`.
    /// - At >= 2.5 s idle: clears `laser_trails`, resets `laser_fade_alpha = 0.0`, returns `(false, true)`.
    pub fn tick_laser_fade(&mut self, now: Instant) -> (bool, bool) {
        if self.laser_trails.is_empty() || self.laser_drawing {
            return (false, false);
        }
        let Some(last) = self.laser_last_activity else {
            self.laser_trails.clear();
            self.laser_fade_alpha = 0.0;
            return (false, true);
        };
        let elapsed = now.saturating_duration_since(last).as_secs_f32();
        if elapsed < 2.0 {
            let changed = (self.laser_fade_alpha - 1.0).abs() > 1e-3;
            self.laser_fade_alpha = 1.0;
            return (false, changed);
        }
        let fade_t = ((elapsed - 2.0) / 0.5).clamp(0.0, 1.0);
        if fade_t >= 1.0 {
            self.laser_trails.clear();
            self.laser_fade_alpha = 0.0;
            self.laser_last_activity = None;
            return (false, true);
        }
        self.laser_fade_alpha = 1.0 - fade_t;
        (true, true)
    }

    pub fn clear_laser_trails(&mut self) {
        self.laser_trails.clear();
        self.laser_drawing = false;
        self.laser_fade_alpha = 1.0;
        self.laser_last_activity = None;
    }

    pub fn handle_pointer_motion(
        &mut self,
        doc: &mut Document,
        config: &AppConfig,
        page_pos: Point,
        left_down: bool,
        mods: Modifiers,
    ) -> AppCommand {
        self.hover_page_pos = Some(page_pos);

        if let Some(mut st) = self.dragging_margin {
            if left_down && !st.is_screen_space {
                let outward_delta = match st.edge {
                    MarginEdge::Left => st.start_pt.x - page_pos.x,
                    MarginEdge::Right => page_pos.x - st.start_pt.x,
                    MarginEdge::Top => st.start_pt.y - page_pos.y,
                    MarginEdge::Bottom => page_pos.y - st.start_pt.y,
                };
                if let Some(pg) = doc.pages.get_mut(st.page_index) {
                    let (orig_m_edge, orig_c_edge) = match st.edge {
                        MarginEdge::Left => (st.orig_margins.left, st.orig_crop.left),
                        MarginEdge::Right => (st.orig_margins.right, st.orig_crop.right),
                        MarginEdge::Top => (st.orig_margins.top, st.orig_crop.top),
                        MarginEdge::Bottom => (st.orig_margins.bottom, st.orig_crop.bottom),
                    };
                    let mut m = st.orig_margins;
                    let mut c = st.orig_crop;
                    if orig_c_edge > 0.5 && orig_m_edge <= 0.5 && outward_delta > 0.0 {
                        st.pending_outward_delta = outward_delta;
                    } else {
                        st.pending_outward_delta = 0.0;
                        let net = orig_m_edge + outward_delta;
                        if net >= 0.0 {
                            match st.edge {
                                MarginEdge::Left => m.left = net,
                                MarginEdge::Right => m.right = net,
                                MarginEdge::Top => m.top = net,
                                MarginEdge::Bottom => m.bottom = net,
                            }
                        } else {
                            let extra_crop = -net;
                            match st.edge {
                                MarginEdge::Left => {
                                    m.left = 0.0;
                                    c.left = orig_c_edge + extra_crop;
                                }
                                MarginEdge::Right => {
                                    m.right = 0.0;
                                    c.right = orig_c_edge + extra_crop;
                                }
                                MarginEdge::Top => {
                                    m.top = 0.0;
                                    c.top = orig_c_edge + extra_crop;
                                }
                                MarginEdge::Bottom => {
                                    m.bottom = 0.0;
                                    c.bottom = orig_c_edge + extra_crop;
                                }
                            }
                            c.clamp_for_base(pg.effective_base_width(), pg.effective_base_height());
                        }
                    }
                    pg.margins = m;
                    pg.crop = c;
                    self.dragging_margin = Some(st);
                    doc.bump_revision();
                }
                return AppCommand::Redraw;
            }
        }

        if let Some((fid, orig_rect, start_pt)) = self.dragging_field_move.clone() {
            if left_down {
                let dx = page_pos.x - start_pt.x;
                let dy = page_pos.y - start_pt.y;
                if let Some(f) = doc
                    .pages
                    .get_mut(self.page_index)
                    .and_then(|p| p.find_field_mut(&fid))
                {
                    f.rect = orig_rect.translate(dx, dy);
                    f.user_modified = true;
                    doc.bump_revision();
                }
                return AppCommand::Redraw;
            }
        }

        if let Some((fid, orig_rect, _orig_type, is_top_left, start_pt)) =
            self.dragging_field_resize.clone()
        {
            if left_down {
                let dx = page_pos.x - start_pt.x;
                let dy = page_pos.y - start_pt.y;
                if let Some(f) = doc
                    .pages
                    .get_mut(self.page_index)
                    .and_then(|p| p.find_field_mut(&fid))
                {
                    if is_top_left {
                        let orig_right = orig_rect.right();
                        let orig_bottom = orig_rect.bottom();
                        let new_w = (orig_rect.w - dx).max(32.0);
                        let new_h = (orig_rect.h - dy).max(16.0);
                        f.rect.x = orig_right - new_w;
                        f.rect.y = orig_bottom - new_h;
                        f.rect.w = new_w;
                        f.rect.h = new_h;
                    } else {
                        f.rect.w = (orig_rect.w + dx).max(32.0);
                        f.rect.h = (orig_rect.h + dy).max(16.0);
                    }
                    if f.rect.h >= 34.0 && f.field_type == FieldType::SingleLineText {
                        f.field_type = FieldType::MultiLineText;
                    }
                    f.user_modified = true;
                    doc.bump_revision();
                }
                return AppCommand::Redraw;
            }
        }

        if !left_down {
            // Avoid 125-1000 Hz idle redraws when moving the mouse over empty PDF area!
            // Redraw only if hover target (margin handle or interactive field) changed or
            // an interactive modal/overlay/stamp preview is active.
            if self.active_stamp.is_some()
                || self.active_signature.is_some()
                || self.quick_switcher_open
                || self.signature_pad_open
                || self.settings_open
                || self.pressure_curve_open
                || self.help_open
                || self.copen_open
                || self.color_picker_open
                || self.pages_open
                || self.stamps_open
                || self.toc_open
                || self.close_confirm_open
                || self.bookmark_editor_open
                || self.stamp_editor_open
                || self.search_input_active
                || self.mode == AppMode::Command
            {
                return AppCommand::Redraw;
            }
            let hp = self.hover_page_index;
            let (hovered_edge, hovered_field) = if let Some(pg) = doc.pages.get(hp) {
                let tr = pg.total_rect();
                let thresh = 30.0 / self.zoom.max(0.25);
                let edge = if (page_pos.y - tr.y).abs() < thresh
                    && page_pos.x >= tr.x - thresh
                    && page_pos.x <= tr.right() + thresh
                {
                    1u8
                } else if (page_pos.x - tr.right()).abs() < thresh
                    && page_pos.y >= tr.y - thresh
                    && page_pos.y <= tr.bottom() + thresh
                {
                    2u8
                } else if (page_pos.y - tr.bottom()).abs() < thresh
                    && page_pos.x >= tr.x - thresh
                    && page_pos.x <= tr.right() + thresh
                {
                    3u8
                } else if (page_pos.x - tr.x).abs() < thresh
                    && page_pos.y >= tr.y - thresh
                    && page_pos.y <= tr.bottom() + thresh
                {
                    4u8
                } else {
                    0u8
                };
                let field_idx = pg
                    .fields
                    .iter()
                    .position(|f| !f.deleted && f.rect.contains_point(page_pos));
                (edge, field_idx)
            } else {
                (0u8, None)
            };
            let next_sig = (hp, hovered_edge, hovered_field);
            if next_sig != self.last_hover_sig {
                self.last_hover_sig = next_sig;
                return AppCommand::Redraw;
            }
            return AppCommand::None;
        }

        if self.laser_drawing {
            self.append_laser_point(page_pos);
            return AppCommand::Redraw;
        }

        if let Some(gdrag) = self.dragging_geometry {
            if let Some(gt) = &mut self.geometry_tool {
                match gdrag {
                    GeometryDragKind::Move {
                        start_center,
                        start_page,
                    } => {
                        gt.center = Point::new(
                            start_center.x + (page_pos.x - start_page.x),
                            start_center.y + (page_pos.y - start_page.y),
                        );
                    }
                    GeometryDragKind::Rotate {
                        start_angle_deg,
                        start_ptr_angle,
                    } => {
                        let ptr_ang = (page_pos.y - gt.center.y)
                            .atan2(page_pos.x - gt.center.x)
                            .to_degrees();
                        let raw = start_angle_deg + (ptr_ang - start_ptr_angle);
                        gt.angle_deg = GeometryToolState::snap_angle(raw, mods.shift);
                    }
                }
            }
            return AppCommand::Redraw;
        }

        if self.active_transform.is_some() {
            self.update_selection_transform(doc, page_pos, mods.shift);
            return AppCommand::Redraw;
        }

        if self.active_stroke.is_some() {
            if mods.ctrl {
                self.shape_snap_active = true;
            }
            let pos = self.filter_stroke_motion_point(page_pos, config.pen_stabilizer);
            if let Some(stroke) = &mut self.active_stroke {
                if stroke.points.last().map_or(true, |l| l.pos().dist(pos) >= 0.8) {
                    let eff_p = if stroke.tool == StrokeTool::Highlighter {
                        1.0
                    } else {
                        0.55
                    };
                    stroke
                        .points
                        .push(StrokePoint::new(pos.x, pos.y, eff_p, 0.0, 0.0));
                }
            }
            return AppCommand::Redraw;
        }

        if self.text_selection_dragging {
            if let Some(sel) = &mut self.text_selection {
                sel.head = page_pos;
                let (rects, text) = compute_text_selection(doc, sel.page_index, sel.anchor, sel.head);
                sel.rects = rects;
                sel.text = text;
            }
            return AppCommand::Redraw;
        }

        if self.mode == AppMode::Pen && self.pen_tool == PenToolKind::Eraser {
            if !self.eraser_session_active {
                doc.begin_erase_session(self.page_index);
                self.eraser_session_active = true;
            }
            let r = self.active_eraser_radius(config);
            doc.erase_at_live(self.page_index, page_pos, r);
            return AppCommand::Redraw;
        }

        if let Some(start) = self.draft_shape_start {
            if let PenToolKind::Shape(stool) = self.pen_tool {
                let id = format!("sh_draft");
                self.draft_shape = Some(Shape::snap_from_drag_styled(
                    id,
                    self.page_index,
                    stool,
                    start,
                    page_pos,
                    mods.shift,
                    self.active_pen_color(config),
                    self.active_pen_width(config),
                    self.active_stroke_style,
                    self.shape_filled,
                ));
                return AppCommand::Redraw;
            }
        }

        if let Some(anchor) = self.drag_move_anchor {
            let dx = page_pos.x - anchor.x;
            let dy = page_pos.y - anchor.y;
            self.drag_move_anchor = Some(page_pos);
            self.drag_move_total.x += dx;
            self.drag_move_total.y += dy;
            if let Some(pg) = doc.pages.get_mut(self.page_index) {
                for s in &mut pg.strokes {
                    if self.selected_strokes.contains(&s.id) {
                        s.translate(dx, dy);
                    }
                }
                for sh in &mut pg.shapes {
                    if self.selected_shapes.contains(&sh.id) {
                        sh.translate(dx, dy);
                    }
                }
                for f in &mut pg.fields {
                    if !f.deleted && self.selected_fields.contains(&f.id) {
                        f.rect = f.rect.translate(dx, dy);
                        f.user_modified = true;
                    }
                }
                for im in &mut pg.placed_images {
                    if self.selected_placed_images.contains(&im.id) {
                        im.rect = im.rect.translate(dx, dy);
                    }
                }
            }
            doc.bump_revision();
            return AppCommand::Redraw;
        }

        if !self.lasso_points.is_empty() {
            if self.lasso_points.last().map_or(true, |l| l.dist(page_pos) >= 2.0) {
                self.lasso_points.push(page_pos);
            }
            return AppCommand::Redraw;
        }

        if let Some(start) = self.selection_start {
            self.selection_rect = Some(Rect::from_points(start, page_pos));
            return AppCommand::Redraw;
        }

        if let Some(start) = self.draft_field_start {
            self.draft_field_rect = Some(Rect::from_points(start, page_pos));
            return AppCommand::Redraw;
        }

        if let Some(start) = self.snip_start {
            self.snip_draft_rect = Some(Rect::from_points(start, page_pos));
            return AppCommand::Redraw;
        }

        AppCommand::Redraw
    }

    pub fn handle_pointer_up(&mut self, doc: &mut Document) -> AppCommand {
        if self.text_selection_dragging {
            self.text_selection_dragging = false;
            if let Some(sel) = &self.text_selection {
                if sel.text.is_empty() {
                    self.text_selection = None;
                }
            }
            return AppCommand::Redraw;
        }

        if let Some(st) = self.dragging_margin.take() {
            if st.pending_outward_delta >= 4.0 {
                self.pending_crop_choice = Some((st.page_index, st.edge, st.pending_outward_delta));
            } else if let Some(pg) = doc.pages.get(st.page_index) {
                let final_m = pg.margins;
                let final_c = pg.crop;
                let final_g = pg.margin_guide;
                if final_m != st.orig_margins || final_c != st.orig_crop {
                    doc.undo_stack.push(UndoAction::SetPageMarginsAndCrop {
                        page_index: st.page_index,
                        old_margins: st.orig_margins,
                        new_margins: final_m,
                        old_crop: st.orig_crop,
                        new_crop: final_c,
                        old_guide: st.orig_guide,
                        new_guide: final_g,
                    });
                    doc.dirty = true;
                }
            }
            return AppCommand::Redraw;
        }

        if let Some((fid, orig_rect, _)) = self.dragging_field_move.take() {
            if let Some(f) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
            {
                if f.rect != orig_rect {
                    doc.undo_stack.push(UndoAction::ModifyFieldGeometry {
                        page_index: self.page_index,
                        field_id: fid,
                        old_rect: orig_rect,
                        new_rect: f.rect,
                        old_type: f.field_type,
                        new_type: f.field_type,
                        old_user_modified: true,
                    });
                    doc.dirty = true;
                }
            }
            return AppCommand::Redraw;
        }

        if let Some((fid, orig_rect, orig_type, _, _)) = self.dragging_field_resize.take() {
            if let Some(f) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
            {
                if f.rect != orig_rect || f.field_type != orig_type {
                    doc.undo_stack.push(UndoAction::ModifyFieldGeometry {
                        page_index: self.page_index,
                        field_id: fid,
                        old_rect: orig_rect,
                        new_rect: f.rect,
                        old_type: orig_type,
                        new_type: f.field_type,
                        old_user_modified: true,
                    });
                    doc.dirty = true;
                }
            }
            return AppCommand::Redraw;
        }

        if self.laser_drawing {
            self.finish_laser_stroke();
            return AppCommand::Redraw;
        }

        if self.dragging_geometry.take().is_some() {
            return AppCommand::Redraw;
        }

        if self.active_transform.is_some() {
            self.commit_selection_transform(doc);
            return AppCommand::Redraw;
        }

        if self.drag_move_anchor.take().is_some() {
            let total = self.drag_move_total;
            self.drag_move_total = Point::new(0.0, 0.0);
            if total.x.abs() > 0.1 || total.y.abs() > 0.1 {
                let mut actions = Vec::new();
                if !self.selected_strokes.is_empty()
                    || !self.selected_shapes.is_empty()
                    || !self.selected_fields.is_empty()
                {
                    actions.push(UndoAction::MoveObjects {
                        page_index: self.page_index,
                        stroke_ids: self.selected_strokes.clone(),
                        shape_ids: self.selected_shapes.clone(),
                        field_ids: self.selected_fields.clone(),
                        dx: total.x,
                        dy: total.y,
                    });
                }
                if !self.selected_placed_images.is_empty() {
                    actions.push(UndoAction::MovePlacedImages {
                        page_index: self.page_index,
                        image_ids: self.selected_placed_images.clone(),
                        dx: total.x,
                        dy: total.y,
                    });
                }
                if actions.len() == 1 {
                    doc.undo_stack.push(actions.pop().unwrap());
                } else if !actions.is_empty() {
                    doc.undo_stack.push(UndoAction::Batch(actions));
                }
                doc.dirty = true;
            }
            return AppCommand::Redraw;
        }

        self.finish_pen_gesture(doc)
    }

    fn finish_pen_gesture(&mut self, doc: &mut Document) -> AppCommand {
        self.stabilizer_pos = None;
        self.geometry_snap_lock = None;
        self.geometry_snap_readout = None;
        self.hold_snap_anchor = None;
        self.hold_snap_triggered = false;

        if self.eraser_session_active {
            self.eraser_session_active = false;
            doc.commit_erase_session();
            return AppCommand::Redraw;
        }
        let do_shape_snap = self.shape_snap_active;
        self.shape_snap_active = false;
        if let Some(stroke) = self.active_stroke.take() {
            // Stylus/Pen Gesture #3: Scratch-out scribble to erase overlapped strokes & shapes!
            if self.stylus_gestures
                && !do_shape_snap
                && stroke.tool == StrokeTool::Pen
                && is_scratch_out_gesture(&stroke)
                && doc.erase_overlapping_scratch_out(stroke.page_index, &stroke)
            {
                self.set_toast("Scratch-out erased (Ctrl+Z to undo)");
                return AppCommand::Redraw;
            }
            if do_shape_snap && stroke.tool == StrokeTool::Pen {
                let sh_id = format!("sh_{}", doc.alloc_id());
                match recognize_or_smooth(&stroke, sh_id) {
                    RecognizedDrawing::Shape { mut shape, name } => {
                        if self.shape_filled {
                            shape.set_fill_enabled(true);
                        }
                        doc.execute(UndoAction::AddShape {
                            page_index: stroke.page_index,
                            shape,
                        });
                        self.set_toast(format!("Recognized {}", name));
                    }
                    RecognizedDrawing::SmoothedStroke(smoothed) => {
                        doc.execute(UndoAction::AddStroke {
                            page_index: stroke.page_index,
                            stroke: smoothed,
                        });
                        self.set_toast("Smoothed stroke");
                    }
                }
            } else {
                doc.execute(UndoAction::AddStroke {
                    page_index: stroke.page_index,
                    stroke,
                });
            }
            return AppCommand::Redraw;
        }

        self.draft_shape_start = None;
        if let Some(mut shape) = self.draft_shape.take() {
            shape.id = format!("sh_{}", doc.alloc_id());
            shape.layer_id = doc.active_layer_id;
            doc.execute(UndoAction::AddShape {
                page_index: self.page_index,
                shape,
            });
            return AppCommand::Redraw;
        }

        self.draft_field_start = None;
        if let Some(r) = self.draft_field_rect.take() {
            let rect = if r.w < 12.0 && r.h < 8.0 {
                Rect::new(r.x, (r.y - 11.0).max(0.0), 180.0, 22.0)
            } else {
                Rect::new(r.x, r.y, r.w.max(36.0), r.h.max(18.0))
            };
            let ftype = if rect.h >= 36.0 {
                FieldType::MultiLineText
            } else {
                FieldType::SingleLineText
            };
            let mut field = FillableField::new(self.page_index, rect, ftype, FieldSource::Manual);
            field.layer_id = doc.active_layer_id;
            let mut fh = crate::model::FontHint::new(
                crate::model::FontFamilyHint::Sans,
                self.default_font_size_pt.clamp(6.0, 72.0),
                None,
            );
            if let Some(fam) = self.default_font_family.as_deref().filter(|s| !s.is_empty()) {
                match fam {
                    "Sans" => fh.family = crate::model::FontFamilyHint::Sans,
                    "Serif" => fh.family = crate::model::FontFamilyHint::Serif,
                    "Monospace" => fh.family = crate::model::FontFamilyHint::Monospace,
                    other => {
                        fh.family = crate::model::FontFamilyHint::from_pdf_font_name(other);
                        fh.custom_family = Some(other.to_string());
                    }
                }
            }
            field.font_hint = Some(fh);
            let fid = field.id.clone();
            doc.execute(UndoAction::AddField {
                page_index: self.page_index,
                field,
            });
            // Switch cleanly back to Cursor tool, dismiss any `f` hint badges, and enter Insert mode!
            self.clear_hint_mode();
            self.pen_tool = PenToolKind::Cursor;
            self.focused_field = Some(fid);
            self.set_toast("Added Text Field — start typing");
            return self.enter_insert_mode(doc, true, false);
        }

        self.snip_start = None;
        let _ = self.snip_draft_rect.take();

        // Freeform Lasso selection release!
        if !self.lasso_points.is_empty() {
            let poly = std::mem::take(&mut self.lasso_points);
            if poly.len() >= 3 {
                if let Some(sel_bb) = polygon_bbox(&poly) {
                    if sel_bb.w > 2.0 || sel_bb.h > 2.0 {
                        let (s_ids, sh_ids, f_ids, im_ids) =
                            doc.select_objects_in_lasso(self.page_index, &poly);
                        self.selected_strokes = s_ids;
                        self.selected_shapes = sh_ids;
                        self.selected_fields = f_ids;
                        self.selected_placed_images = im_ids;
                        if !self.selected_strokes.is_empty() || !self.selected_shapes.is_empty() {
                            self.text_selection = None;
                        }
                        if sel_bb.w >= 8.0 && sel_bb.h >= 8.0 {
                            self.pending_snip = Some((self.page_index, sel_bb));
                            return AppCommand::CaptureSnip {
                                page_index: self.page_index,
                                rect: sel_bb,
                            };
                        }
                        if !self.selected_strokes.is_empty() || !self.selected_shapes.is_empty() {
                            self.set_toast(format!(
                                "Lasso selected {} stroke(s), {} shape(s)",
                                self.selected_strokes.len(),
                                self.selected_shapes.len()
                            ));
                        }
                    }
                }
            }
            return AppCommand::Redraw;
        }

        self.selection_start = None;
        if let Some(sel) = self.selection_rect.take() {
            if sel.w > 2.0 || sel.h > 2.0 {
                let (s_ids, sh_ids) = doc.select_objects_in_rect(self.page_index, sel);
                self.selected_strokes = s_ids;
                self.selected_shapes = sh_ids;
                if let Some(pg) = doc.pages.get(self.page_index) {
                    self.selected_fields = pg
                        .active_fields()
                        .into_iter()
                        .filter(|f| {
                            doc.is_layer_editable(f.layer_id)
                                && f.rect.containment_in(&sel) >= 0.90
                        })
                        .map(|f| f.id.clone())
                        .collect();
                    self.selected_placed_images = pg
                        .placed_images
                        .iter()
                        .filter(|im| {
                            doc.is_layer_editable(im.layer_id)
                                && im.rect.containment_in(&sel) >= 0.90
                        })
                        .map(|im| im.id.clone())
                        .collect();
                }
                // If user selected ink/shapes, prefer ink quick actions ([To Text | To Math | +Stamp])
                // over underlying PDF text highlight; otherwise keep extracted PDF text selection!
                if !self.selected_strokes.is_empty() || !self.selected_shapes.is_empty() {
                    self.text_selection = None;
                }
                // Any >= 8x8 marquee captures a crisp PNG for [Copy PNG | Place Right | Ask AI]
                // alongside [To Text | To Math | +Stamp] / [Copy | Highlight]!
                if sel.w >= 8.0 && sel.h >= 8.0 {
                    self.pending_snip = Some((self.page_index, sel));
                    return AppCommand::CaptureSnip {
                        page_index: self.page_index,
                        rect: sel,
                    };
                }
                if !self.selected_strokes.is_empty() || !self.selected_shapes.is_empty() {
                    self.set_toast(format!(
                        "Selected {} stroke(s), {} shape(s)",
                        self.selected_strokes.len(),
                        self.selected_shapes.len()
                    ));
                }
            } else {
                self.text_selection = None;
            }
            return AppCommand::Redraw;
        }

        AppCommand::None
    }

    fn hit_test_margin_edge(&self, doc: &Document, p: Point) -> Option<MarginEdge> {
        let pg = doc.pages.get(self.page_index)?;
        let r = pg.total_rect();
        let z = self.zoom.max(0.35);
        // Generous hit box on the visible rectangular edge tabs (and subtle strip along each edge)
        let tab_len = 24.0 / z;
        let tab_depth = 20.0 / z;
        let edge_tol = 8.0 / z;
        let cx = r.x + r.w * 0.5;
        let cy = r.y + r.h * 0.5;

        // Visible edge tab hits (extending slightly outside the page border)
        if p.x >= r.x - tab_depth && p.x <= r.x + edge_tol && (p.y - cy).abs() <= tab_len {
            return Some(MarginEdge::Left);
        }
        if p.x >= r.right() - edge_tol && p.x <= r.right() + tab_depth && (p.y - cy).abs() <= tab_len {
            return Some(MarginEdge::Right);
        }
        if p.y >= r.y - tab_depth && p.y <= r.y + edge_tol && (p.x - cx).abs() <= tab_len {
            return Some(MarginEdge::Top);
        }
        if p.y >= r.bottom() - edge_tol && p.y <= r.bottom() + tab_depth && (p.x - cx).abs() <= tab_len {
            return Some(MarginEdge::Bottom);
        }

        if (p.x - r.x).abs() <= edge_tol && p.y >= r.y && p.y <= r.bottom() {
            Some(MarginEdge::Left)
        } else if (p.x - r.right()).abs() <= edge_tol && p.y >= r.y && p.y <= r.bottom() {
            Some(MarginEdge::Right)
        } else if (p.y - r.y).abs() <= edge_tol && p.x >= r.x && p.x <= r.right() {
            Some(MarginEdge::Top)
        } else if (p.y - r.bottom()).abs() <= edge_tol && p.x >= r.x && p.x <= r.right() {
            Some(MarginEdge::Bottom)
        } else {
            None
        }
    }

    /// Commits UTF-8 text from the Wayland Input Method (`zwp_text_input_v3`, e.g. Fcitx5 Chinese Pinyin)
    /// or clipboard paste into the active text target (`Insert` field, `:` command bar, or `/` search).
    pub fn handle_ime_commit(&mut self, doc: &mut Document, text: &str) -> AppCommand {
        self.ime_preedit = None;
        if text.is_empty() {
            return AppCommand::Redraw;
        }
        if self.bookmark_editor_open {
            for ch in text.chars() {
                if !ch.is_control() && self.bookmark_editor_name.chars().count() < 40 {
                    self.bookmark_editor_name.push(ch);
                }
            }
            return AppCommand::Redraw;
        }
        // Fuzzy Quick Switcher / Cross-Document Folder Search modal (#15)
        if self.quick_switcher_open {
            for ch in text.chars() {
                if !ch.is_control() {
                    self.quick_switcher_query.push(ch);
                }
            }
            self.quick_switcher_selected = 0;
            self.quick_switcher_scroll = 0;
            if self.quick_switcher_tab == QuickSwitcherTab::FolderSearch
                && self.quick_switcher_query.trim().len() >= 2
            {
                return AppCommand::StartFolderSearch {
                    query: self.quick_switcher_query.clone(),
                };
            }
            return AppCommand::Redraw;
        }

        // Vector Signing Pad modal (#20)
        if self.signature_pad_open {
            for ch in text.chars() {
                if !ch.is_control() && self.signature_pad_name.chars().count() < 40 {
                    self.signature_pad_name.push(ch);
                }
            }
            return AppCommand::Redraw;
        }

        if self.stamp_editor_open {
            for ch in text.chars() {
                if !ch.is_control() && self.stamp_editor_name.chars().count() < 28 {
                    self.stamp_editor_name.push(ch);
                }
            }
            return AppCommand::Redraw;
        }
        if self.search_input_active {
            self.search_query.push_str(text);
            self.run_search(doc);
            self.pick_nearest_search_hit();
            if !self.search_hits.is_empty() {
                return self.jump_to_search_index(self.search_hit_idx);
            }
            return AppCommand::Redraw;
        }
        if self.mode == AppMode::Command {
            self.command_buffer.push_str(text);
            self.command_suggest_selected = 0;
            return AppCommand::Redraw;
        }
        if let Some(after_idx) = self.pending_gap_insert_after {
            let cfg = AppConfig::default();
            if let Some(fid) = self.materialize_gap_note_page(doc, &cfg, after_idx) {
                for ch in text.chars() {
                    if ch != '\r' {
                        self.insert_char_in_field(doc, &fid, ch);
                    }
                }
                return AppCommand::Redraw;
            }
        }
        if self.mode == AppMode::Insert {
            if let Some(fid) = self.focused_field.clone() {
                self.delete_insert_selection(doc, &fid);
                for ch in text.chars() {
                    if ch != '\r' {
                        self.insert_char_in_field(doc, &fid, ch);
                    }
                }
                return AppCommand::Redraw;
            }
        }
        // OS clipboard paste into Visual selection inside a focused text box (`p` / `P`)
        if self.mode == AppMode::Visual {
            if let Some(fid) = self.focused_field.clone() {
                let clean: String = text.chars().filter(|&c| c != '\r').collect();
                if let Some((lo, hi)) = self.active_field_selection_range(doc) {
                    if let Some((old_val, old_mod)) = doc
                        .pages
                        .get(self.page_index)
                        .and_then(|p| p.find_field(&fid))
                        .map(|f| (f.value.clone(), f.user_modified))
                    {
                        let chars: Vec<char> = old_val.chars().collect();
                        let mut new_val = String::with_capacity(old_val.len() + clean.len());
                        for &c in &chars[..lo.min(chars.len())] {
                            new_val.push(c);
                        }
                        new_val.push_str(&clean);
                        let after_pos = lo + clean.chars().count();
                        for &c in &chars[hi.min(chars.len())..] {
                            new_val.push(c);
                        }
                        doc.execute(UndoAction::SetFieldValue {
                            page_index: self.page_index,
                            field_id: fid,
                            old_value: old_val,
                            new_value: new_val,
                            old_user_modified: old_mod,
                        });
                        self.insert_cursor = after_pos.saturating_sub(1);
                        self.insert_selection_anchor = None;
                        self.visual_linewise = false;
                        self.mode = AppMode::Normal;
                        self.text_box_normal = true;
                        self.set_toast(format!("Pasted {} chars", clean.chars().count()));
                        return AppCommand::Redraw;
                    }
                }
            }
        }
        // OS clipboard paste into Text-Box Normal mode (`p` after cursor / `P` before cursor)
        if self.mode == AppMode::Normal {
            if let Some(fid) = self.focused_field.clone() {
                let clean: String = text.chars().filter(|&c| c != '\r').collect();
                let before = self.pending_paste_before;
                let repeat = self.pending_paste_count.max(1).min(100);
                self.pending_paste_before = false;
                self.pending_paste_count = 1;
                if let Some((old_val, old_mod, is_multiline)) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(&fid))
                    .map(|f| {
                        (
                            f.value.clone(),
                            f.user_modified,
                            matches!(
                                f.field_type,
                                FieldType::MultiLineText
                                    | FieldType::TableCell
                                    | FieldType::DrawingMathBox
                            ) || f.source == FieldSource::Manual,
                        )
                    })
                {
                    let chars: Vec<char> = old_val.chars().collect();
                    let len = chars.len();
                    let cur = self.insert_cursor.min(len);
                    let linewise = is_multiline && clean.ends_with('\n');
                    let mut pasted_block = String::with_capacity(clean.len() * repeat);
                    for _ in 0..repeat {
                        pasted_block.push_str(&clean);
                    }
                    let (new_val, new_cursor) = if linewise {
                        let body = pasted_block.trim_end_matches('\n');
                        let (lstart, lend) = vim_line_bounds(&chars, cur);
                        if before {
                            let mut s = String::with_capacity(old_val.len() + body.len() + 1);
                            for &c in &chars[..lstart] {
                                s.push(c);
                            }
                            s.push_str(body);
                            s.push('\n');
                            for &c in &chars[lstart..] {
                                s.push(c);
                            }
                            (s, lstart)
                        } else {
                            let mut s = String::with_capacity(old_val.len() + body.len() + 1);
                            for &c in &chars[..lend] {
                                s.push(c);
                            }
                            s.push('\n');
                            let pos = lend + 1;
                            s.push_str(body);
                            for &c in &chars[lend..] {
                                s.push(c);
                            }
                            (s, pos)
                        }
                    } else {
                        let insert_at = if before || len == 0 {
                            cur
                        } else if cur < len && chars[cur] != '\n' {
                            (cur + 1).min(len)
                        } else {
                            cur
                        };
                        let mut s = String::with_capacity(old_val.len() + pasted_block.len());
                        for &c in &chars[..insert_at] {
                            s.push(c);
                        }
                        s.push_str(&pasted_block);
                        let end_pos = insert_at + pasted_block.chars().count();
                        for &c in &chars[insert_at..] {
                            s.push(c);
                        }
                        (s, end_pos.saturating_sub(1))
                    };
                    doc.execute(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid,
                        old_value: old_val,
                        new_value: new_val,
                        old_user_modified: old_mod,
                    });
                    self.last_text_edit = Some(LastTextEdit::Paste {
                        before,
                        count: repeat,
                        text: clean,
                    });
                    self.insert_cursor = new_cursor;
                    self.set_toast(format!("Pasted {} chars", pasted_block.chars().count()));
                    return AppCommand::Redraw;
                }
            }
        }
        AppCommand::None
    }

    /// Handles `zwp_text_input_v3::Event::DeleteSurroundingText` (byte offsets around caret).
    pub fn handle_ime_delete_surrounding(
        &mut self,
        doc: &mut Document,
        before_bytes: u32,
        after_bytes: u32,
    ) -> AppCommand {
        if before_bytes == 0 && after_bytes == 0 {
            return AppCommand::None;
        }
        if self.mode != AppMode::Insert {
            return AppCommand::None;
        }
        let Some(fid) = self.focused_field.clone() else {
            return AppCommand::None;
        };
        if let Some(f) = doc
            .pages
            .get_mut(self.page_index)
            .and_then(|p| p.find_field_mut(&fid))
        {
            let chars: Vec<char> = f.value.chars().collect();
            let cur_char = self.insert_cursor.min(chars.len());
            let byte_pos: usize = chars[..cur_char].iter().map(|c| c.len_utf8()).sum();
            let mut start_b = byte_pos.saturating_sub(before_bytes as usize);
            while start_b > 0 && !f.value.is_char_boundary(start_b) {
                start_b -= 1;
            }
            let mut end_b = (byte_pos + after_bytes as usize).min(f.value.len());
            while end_b < f.value.len() && !f.value.is_char_boundary(end_b) {
                end_b += 1;
            }
            if start_b < end_b {
                f.value.replace_range(start_b..end_b, "");
                self.insert_cursor = f.value[..start_b].chars().count();
                f.user_modified = true;
                doc.dirty = true;
                doc.bump_revision();
                return AppCommand::Redraw;
            }
        }
        AppCommand::None
    }

    /// Returns `(surrounding_text, cursor_byte_offset)` for `zwp_text_input_v3::set_surrounding_text`.
    pub fn active_surrounding_text(&self, doc: &Document) -> Option<(String, i32)> {
        if self.search_input_active {
            let len = self.search_query.len() as i32;
            return Some((self.search_query.clone(), len));
        }
        if self.mode == AppMode::Command {
            let len = self.command_buffer.len() as i32;
            return Some((self.command_buffer.clone(), len));
        }
        if self.mode == AppMode::Insert {
            if let Some(fid) = &self.focused_field {
                if let Some(f) = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.find_field(fid))
                {
                    let byte_off: usize = f
                        .value
                        .chars()
                        .take(self.insert_cursor)
                        .map(|c| c.len_utf8())
                        .sum();
                    return Some((f.value.clone(), byte_off as i32));
                }
            }
        }
        None
    }

    /// Whether the Wayland Input Method (`zwp_text_input_v3`) should be enabled right now.
    pub fn wants_text_input(&self) -> bool {
        !self.settings_open
            && !self.help_open
            && !self.close_confirm_open
            && (self.mode == AppMode::Insert
                || self.mode == AppMode::Command
                || self.search_input_active
                || self.stamp_editor_open
                || self.bookmark_editor_open
                || self.quick_switcher_open
                || self.signature_pad_open
                || self.pending_gap_insert_after.is_some())
    }

    pub fn set_pen_tool(&mut self, tool: PenToolKind) {
        if tool != PenToolKind::TextField && self.hint_mode {
            self.clear_hint_mode();
        }
        if self.pen_tool != tool && matches!(self.pen_tool, PenToolKind::Cursor | PenToolKind::Select) {
            self.clear_all_selections();
        }
        if self.pen_tool != tool {
            self.focused_field = None;
            self.pinned_popover_field = None;
        }
        if tool != PenToolKind::Eraser && tool != PenToolKind::Pan {
            self.prev_non_eraser_tool = tool;
        }
        self.pen_tool = tool;
    }

    fn toggle_eraser(&mut self) {
        if self.pen_tool == PenToolKind::Eraser {
            self.pen_tool = self.prev_non_eraser_tool;
        } else {
            self.prev_non_eraser_tool = self.pen_tool;
            self.pen_tool = PenToolKind::Eraser;
        }
    }

    fn step_width(&mut self, config: &AppConfig, delta: isize) {
        let cur = match self.effective_pen_tool() {
            PenToolKind::Highlighter => self.active_hl_width(config),
            PenToolKind::Eraser => self.active_eraser_radius(config),
            _ => self.active_pen_width(config),
        };
        let step = match self.effective_pen_tool() {
            PenToolKind::Highlighter => 2.0,
            PenToolKind::Eraser => 2.0,
            _ => 0.5,
        };
        self.set_active_width_continuous(cur + delta as f32 * step);
    }

    #[allow(dead_code)]
    fn cycle_color(&mut self, config: &AppConfig) {
        match self.pen_tool {
            PenToolKind::Highlighter if !config.highlighter_colors.is_empty() => {
                self.hl_color_idx = (self.hl_color_idx + 1) % config.highlighter_colors.len();
            }
            _ if !config.pen_colors.is_empty() => {
                self.pen_color_idx = (self.pen_color_idx + 1) % config.pen_colors.len();
            }
            _ => {}
        }
    }

    fn goto_page(&mut self, doc: &Document, target: usize) -> AppCommand {
        if doc.page_count() == 0 {
            return AppCommand::None;
        }
        let clamped = target.min(doc.page_count() - 1);
        self.page_index = clamped;
        self.focused_field = doc
            .pages
            .get(clamped)
            .and_then(|p| p.active_fields().first().map(|f| f.id.clone()));
        AppCommand::PageChanged {
            page_index: self.page_index,
        }
    }

    fn move_field_reading_order(&mut self, doc: &Document, dir: i32) {
        let Some(page) = doc.pages.get(self.page_index) else {
            return;
        };
        let fields = page.active_fields();
        if fields.is_empty() {
            // Move to adjacent page if current page has no fields
            if dir > 0 && self.page_index + 1 < doc.page_count() {
                self.page_index += 1;
                self.focused_field = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.active_fields().first().map(|f| f.id.clone()));
            } else if dir < 0 && self.page_index > 0 {
                self.page_index -= 1;
                self.focused_field = doc
                    .pages
                    .get(self.page_index)
                    .and_then(|p| p.active_fields().last().map(|f| f.id.clone()));
            }
            return;
        }
        let cur_idx = self
            .focused_field
            .as_ref()
            .and_then(|fid| fields.iter().position(|f| &f.id == fid));

        match cur_idx {
            None => {
                self.focused_field = if dir >= 0 {
                    Some(fields[0].id.clone())
                } else {
                    Some(fields[fields.len() - 1].id.clone())
                };
            }
            Some(i) => {
                if dir > 0 {
                    if i + 1 < fields.len() {
                        self.focused_field = Some(fields[i + 1].id.clone());
                    } else if self.page_index + 1 < doc.page_count() {
                        self.page_index += 1;
                        self.focused_field = doc
                            .pages
                            .get(self.page_index)
                            .and_then(|p| p.active_fields().first().map(|f| f.id.clone()));
                    }
                } else if i > 0 {
                    self.focused_field = Some(fields[i - 1].id.clone());
                } else if self.page_index > 0 {
                    self.page_index -= 1;
                    self.focused_field = doc
                        .pages
                        .get(self.page_index)
                        .and_then(|p| p.active_fields().last().map(|f| f.id.clone()));
                }
            }
        }
    }

    /// Vertical spatial navigation (`j` = down, `k` = up).
    /// Always moves to the **leftmost** field in the next row down (`j`) or previous row up (`k`),
    /// including when advancing to the next or previous page.
    fn move_field_vertical(&mut self, doc: &Document, dir: i32) {
        let leftmost_in_row = |fields: &[&FillableField], anchor_y: f32, anchor_rect: Rect| -> Option<FieldId> {
            const ROW_BAND_PT: f32 = 12.0;
            fields
                .iter()
                .filter(|f| {
                    let cy = f.rect.center().y;
                    let vert_overlap = f.rect.y < anchor_rect.bottom() && f.rect.bottom() > anchor_rect.y;
                    (cy - anchor_y).abs() <= ROW_BAND_PT || vert_overlap
                })
                .min_by(|a, b| {
                    a.rect
                        .x
                        .partial_cmp(&b.rect.x)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| {
                            a.rect
                                .y
                                .partial_cmp(&b.rect.y)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                })
                .map(|f| f.id.clone())
        };

        let Some(page) = doc.pages.get(self.page_index) else {
            return;
        };
        let fields = page.active_fields();
        if fields.is_empty() {
            if dir > 0 && self.page_index + 1 < doc.page_count() {
                self.page_index += 1;
                if let Some(next_pg) = doc.pages.get(self.page_index) {
                    let nf = next_pg.active_fields();
                    if let Some(top) = nf.iter().min_by(|a, b| {
                        a.rect
                            .center()
                            .y
                            .partial_cmp(&b.rect.center().y)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    }) {
                        self.focused_field = leftmost_in_row(&nf, top.rect.center().y, top.rect);
                    }
                }
            } else if dir < 0 && self.page_index > 0 {
                self.page_index -= 1;
                if let Some(prev_pg) = doc.pages.get(self.page_index) {
                    let pf = prev_pg.active_fields();
                    if let Some(bot) = pf.iter().max_by(|a, b| {
                        a.rect
                            .center()
                            .y
                            .partial_cmp(&b.rect.center().y)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    }) {
                        self.focused_field = leftmost_in_row(&pf, bot.rect.center().y, bot.rect);
                    }
                }
            }
            return;
        }

        let Some(fid) = &self.focused_field else {
            if dir >= 0 {
                if let Some(top) = fields.iter().min_by(|a, b| {
                    a.rect
                        .center()
                        .y
                        .partial_cmp(&b.rect.center().y)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }) {
                    self.focused_field = leftmost_in_row(&fields, top.rect.center().y, top.rect);
                }
            } else if let Some(bot) = fields.iter().max_by(|a, b| {
                a.rect
                    .center()
                    .y
                    .partial_cmp(&b.rect.center().y)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }) {
                self.focused_field = leftmost_in_row(&fields, bot.rect.center().y, bot.rect);
            }
            return;
        };
        let Some(cur) = fields.iter().find(|f| &f.id == fid) else {
            self.focused_field = Some(fields[0].id.clone());
            return;
        };

        let cy = cur.rect.center().y;
        const ROW_SEP_PT: f32 = 8.0;

        // Find the nearest row strictly below (`dir > 0`) or above (`dir < 0`), then always
        // pick the leftmost field in that row!
        let anchor = if dir > 0 {
            fields
                .iter()
                .filter(|f| &f.id != fid && f.rect.center().y > cy + ROW_SEP_PT)
                .min_by(|a, b| {
                    a.rect
                        .center()
                        .y
                        .partial_cmp(&b.rect.center().y)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        } else {
            fields
                .iter()
                .filter(|f| &f.id != fid && f.rect.center().y < cy - ROW_SEP_PT)
                .max_by(|a, b| {
                    a.rect
                        .center()
                        .y
                        .partial_cmp(&b.rect.center().y)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        };

        if let Some(row_anchor) = anchor {
            // Exception for Tables: when moving vertically from a TableCell into a row that also
            // contains TableCells, stay in the same column instead of jumping to the leftmost slot!
            if cur.field_type == FieldType::TableCell {
                const ROW_BAND_PT: f32 = 12.0;
                let anchor_y = row_anchor.rect.center().y;
                let anchor_rect = row_anchor.rect;
                let cur_cx = cur.rect.center().x;
                let same_col = fields
                    .iter()
                    .filter(|f| {
                        f.field_type == FieldType::TableCell && {
                            let cy = f.rect.center().y;
                            let vert_overlap =
                                f.rect.y < anchor_rect.bottom() && f.rect.bottom() > anchor_rect.y;
                            (cy - anchor_y).abs() <= ROW_BAND_PT || vert_overlap
                        }
                    })
                    .filter(|f| {
                        let horiz_overlap = f.rect.x < cur.rect.right() && f.rect.right() > cur.rect.x;
                        let tol = cur.rect.w.max(f.rect.w) * 0.75;
                        horiz_overlap || (f.rect.center().x - cur_cx).abs() <= tol
                    })
                    .min_by(|a, b| {
                        (a.rect.center().x - cur_cx)
                            .abs()
                            .partial_cmp(&(b.rect.center().x - cur_cx).abs())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    });
                if let Some(cell) = same_col {
                    self.focused_field = Some(cell.id.clone());
                    return;
                }
            }
            if let Some(target_id) =
                leftmost_in_row(&fields, row_anchor.rect.center().y, row_anchor.rect)
            {
                self.focused_field = Some(target_id);
            }
        } else if dir > 0 && self.page_index + 1 < doc.page_count() {
            // Advance to leftmost field of topmost row on next page
            self.page_index += 1;
            if let Some(next_pg) = doc.pages.get(self.page_index) {
                let next_fields = next_pg.active_fields();
                if let Some(top) = next_fields.iter().min_by(|a, b| {
                    a.rect
                        .center()
                        .y
                        .partial_cmp(&b.rect.center().y)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }) {
                    self.focused_field =
                        leftmost_in_row(&next_fields, top.rect.center().y, top.rect);
                }
            }
        } else if dir < 0 && self.page_index > 0 {
            // Move to leftmost field of bottommost row on previous page
            self.page_index -= 1;
            if let Some(prev_pg) = doc.pages.get(self.page_index) {
                let prev_fields = prev_pg.active_fields();
                if let Some(bot) = prev_fields.iter().max_by(|a, b| {
                    a.rect
                        .center()
                        .y
                        .partial_cmp(&b.rect.center().y)
                        .unwrap_or(std::cmp::Ordering::Equal)
                }) {
                    self.focused_field =
                        leftmost_in_row(&prev_fields, bot.rect.center().y, bot.rect);
                }
            }
        }
    }

    fn move_field_horizontal(&mut self, doc: &Document, dir: i32) {
        let Some(page) = doc.pages.get(self.page_index) else {
            return;
        };
        let fields = page.active_fields();
        let Some(fid) = &self.focused_field else {
            self.focused_field = fields.first().map(|f| f.id.clone());
            return;
        };
        let Some(cur) = fields.iter().find(|f| &f.id == fid) else {
            return;
        };
        let cy = cur.rect.center().y;
        let cx = cur.rect.center().x;

        // First look on the same row (within 24pt vertically)
        let same_row = fields
            .iter()
            .filter(|f| &f.id != fid && (f.rect.center().y - cy).abs() <= 24.0)
            .filter(|f| {
                if dir > 0 {
                    f.rect.center().x > cx + 2.0
                } else {
                    f.rect.center().x < cx - 2.0
                }
            })
            .min_by(|a, b| {
                (a.rect.center().x - cx)
                    .abs()
                    .partial_cmp(&(b.rect.center().x - cx).abs())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

        if let Some(target) = same_row {
            self.focused_field = Some(target.id.clone());
            return;
        }

        // Fallback: nearest field strictly to the right/left even if slightly offset vertically
        let fallback = fields
            .iter()
            .filter(|f| &f.id != fid)
            .filter(|f| {
                if dir > 0 {
                    f.rect.center().x > cx + 8.0
                } else {
                    f.rect.center().x < cx - 8.0
                }
            })
            .min_by(|a, b| {
                let score = |f: &&FillableField| {
                    (f.rect.center().x - cx).abs() + (f.rect.center().y - cy).abs() * 2.5
                };
                score(a)
                    .partial_cmp(&score(b))
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

        if let Some(target) = fallback {
            self.focused_field = Some(target.id.clone());
        }
    }

    fn enter_insert_mode(
        &mut self,
        doc: &mut Document,
        at_end: bool,
        toggle_checkbox: bool,
    ) -> AppCommand {
        let Some(fid) = self.focused_field.clone().or_else(|| {
            doc.pages
                .get(self.page_index)
                .and_then(|p| p.active_fields().first().map(|f| f.id.clone()))
        }) else {
            self.set_toast("No Fillable Field on this page (press 'o' to add one)");
            return AppCommand::Redraw;
        };
        self.focused_field = Some(fid.clone());

        let Some(field) = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(&fid))
            .cloned()
        else {
            return AppCommand::None;
        };

        if field.field_type == FieldType::Checkbox {
            if toggle_checkbox {
                doc.execute(UndoAction::SetFieldChecked {
                    page_index: self.page_index,
                    field_id: fid,
                    old_checked: field.checked,
                    new_checked: !field.checked,
                    old_user_modified: field.user_modified,
                });
            } else {
                // Focused via Tab/Shift+Tab: NEVER auto-toggle! Exit Insert so Space/Enter toggles.
                self.exit_to_idle();
            }
            return AppCommand::Redraw;
        }

        // If this field has a pending AI ProposedFill and is currently empty, pre-fill it for editing
        if field.value.is_empty() {
            if let Some(prop) = doc.proposal_for_field(&fid).cloned() {
                let _ = doc.accept_fill_proposal(&prop.field_id);
            }
        }

        let updated = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(&fid))
            .cloned()
            .unwrap_or(field);

        self.insert_original_value = Some((fid, updated.value.clone(), updated.user_modified));
        self.insert_selection_anchor = None;
        self.insert_text_dragging = false;
        self.insert_cursor = if at_end {
            updated.value.chars().count()
        } else {
            0
        };
        self.mode = AppMode::Insert;
        AppCommand::Redraw
    }

    fn commit_insert_undo(&mut self, doc: &mut Document) {
        if let Some((fid, old_val, old_mod)) = self.insert_original_value.take() {
            if let Some(f) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
            {
                if f.value != old_val {
                    doc.undo_stack.push(UndoAction::SetFieldValue {
                        page_index: self.page_index,
                        field_id: fid,
                        old_value: old_val,
                        new_value: f.value.clone(),
                        old_user_modified: old_mod,
                    });
                }
            }
        }
    }

    /// Activates Vimium-style `f` field jump hints AND arms a live text box at the cursor
    /// ready for click/drag placement (placing the text box dismisses all hint badges).
    fn activate_f_hints_and_textbox(&mut self, doc: &Document) {
        self.set_pen_tool(PenToolKind::TextField);
        self.activate_hints(doc);
        if self.hint_mode {
            self.set_toast("Type hint key to jump, or click/drag to place text box (Esc to cancel)");
        } else {
            self.set_toast("Click or drag to place text box (Esc to cancel)");
        }
    }

    fn activate_hints(&mut self, doc: &Document) {
        let Some(page) = doc.pages.get(self.page_index) else {
            return;
        };
        let fields = page.active_fields();
        if fields.is_empty() {
            self.set_toast("No fields on this page");
            return;
        }
        const KEYS: &[u8] = b"asdfghjklqwertyuiopzxcvbnm";
        let single_char = fields.len() <= KEYS.len();
        self.hint_labels.clear();
        for (i, f) in fields.iter().enumerate() {
            let label = if single_char {
                (KEYS[i] as char).to_string()
            } else {
                let a = KEYS[(i / KEYS.len()) % KEYS.len()] as char;
                let b = KEYS[i % KEYS.len()] as char;
                format!("{a}{b}")
            };
            self.hint_labels.push((f.id.clone(), label));
        }
        self.hint_buffer.clear();
        self.hint_mode = true;
    }

    pub fn run_search(&mut self, doc: &Document) {
        const MAX_SEARCH_HITS: usize = 20_000;
        const EAGER_SNIPPET_LIMIT: usize = 64;
        self.search_hits.clear();
        if self.search_query.trim().is_empty() {
            return;
        }
        // Normalize query to lowercase, collapsing runs of whitespace into a single space
        // while keeping intentional leading/trailing spaces if the user typed them.
        let mut norm_q = String::with_capacity(self.search_query.len());
        let mut prev_ws = false;
        for ch in self.search_query.chars() {
            if ch.is_whitespace() {
                if !prev_ws {
                    norm_q.push(' ');
                    prev_ws = true;
                }
            } else {
                prev_ws = false;
                for lc in ch.to_lowercase() {
                    norm_q.push(lc);
                }
            }
        }
        if norm_q.trim().is_empty() {
            return;
        }

        // Reusable per-page scratch buffers (zero churn across pages)
        let mut page_norm = String::with_capacity(4096);
        let mut word_spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(512);

        'pages: for (pidx, pg) in doc.pages.iter().enumerate() {
            let page_hits_start = self.search_hits.len();

            // 1. Browser-style exact character & multi-word search across OCR / digital PDF words
            if !pg.ocr_words.is_empty() {
                let ordered = order_words_into_lines(&pg.ocr_words);
                page_norm.clear();
                word_spans.clear();
                for &(line_idx, word_idx) in &ordered {
                    let text = pg.ocr_words[word_idx].text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    if !page_norm.is_empty() && !page_norm.ends_with(' ') {
                        page_norm.push(' ');
                    }
                    let w_start = page_norm.len();
                    let mut inner_ws = false;
                    for ch in text.chars() {
                        if ch.is_whitespace() {
                            if !inner_ws {
                                page_norm.push(' ');
                                inner_ws = true;
                            }
                        } else {
                            inner_ws = false;
                            for lc in ch.to_lowercase() {
                                page_norm.push(lc);
                            }
                        }
                    }
                    let w_end = page_norm.len();
                    if w_end > w_start {
                        word_spans.push((word_idx, line_idx, w_start, w_end));
                    }
                }

                let mut cursor = 0usize;
                while cursor <= page_norm.len().saturating_sub(norm_q.len()) {
                    let Some(rel) = page_norm[cursor..].find(&norm_q) else {
                        break;
                    };
                    let m_start = cursor + rel;
                    let m_end = m_start + norm_q.len();
                    cursor = m_end.max(m_start + 1);

                    let first_span = word_spans.partition_point(|&(_, _, _, w_end)| w_end <= m_start);
                    let mut hit_rects: Vec<Rect> = Vec::with_capacity(2);
                    let mut last_line: Option<usize> = None;
                    let mut last_span = first_span;

                    for (si, &(word_idx, line_idx, w_start, w_end)) in
                        word_spans[first_span..].iter().enumerate()
                    {
                        if w_start >= m_end {
                            break;
                        }
                        last_span = first_span + si;
                        let local_lo = m_start.saturating_sub(w_start);
                        let local_hi = m_end.min(w_end).saturating_sub(w_start);
                        if local_lo < local_hi {
                            let w = &pg.ocr_words[word_idx];
                            let sub = slice_word_rect_for_norm_range(
                                w.text.trim(),
                                w.rect,
                                local_lo,
                                local_hi,
                            );
                            if last_line == Some(line_idx) {
                                if let Some(prev) = hit_rects.last_mut() {
                                    *prev = prev.union(&sub);
                                }
                            } else {
                                hit_rects.push(sub);
                                last_line = Some(line_idx);
                            }
                        }
                    }

                    if !hit_rects.is_empty() {
                        let union_rect = hit_rects
                            .iter()
                            .copied()
                            .reduce(|a, b| a.union(&b))
                            .unwrap();
                        let snippet = if self.search_hits.len() < EAGER_SNIPPET_LIMIT {
                            let lo = first_span.saturating_sub(2);
                            let hi = (last_span + 4).min(word_spans.len());
                            let mut s = String::new();
                            for (k, &(widx, _, _, _)) in word_spans[lo..hi].iter().enumerate() {
                                if k > 0 {
                                    s.push(' ');
                                }
                                s.push_str(pg.ocr_words[widx].text.trim());
                            }
                            s
                        } else {
                            String::new()
                        };
                        self.search_hits.push(SearchHit {
                            page_index: pidx,
                            rect: union_rect,
                            rects: hit_rects,
                            field_id: None,
                            snippet,
                        });
                        if self.search_hits.len() >= MAX_SEARCH_HITS {
                            break 'pages;
                        }
                    }
                }
            }

            // 2. Also search user-typed text inside active FillableFields (exact substring slice
            //    for single-line fields; fallback to label/prompt only on pages without OCR words).
            let allow_label_fallback = pg.ocr_words.is_empty();
            for f in &pg.fields {
                if f.deleted {
                    continue;
                }
                if !f.value.is_empty() {
                    let val_norm: String = f.value.to_lowercase();
                    let mut fcur = 0usize;
                    let mut found_in_value = false;
                    while fcur <= val_norm.len().saturating_sub(norm_q.len()) {
                        let Some(rel) = val_norm[fcur..].find(&norm_q) else {
                            break;
                        };
                        found_in_value = true;
                        let m_start = fcur + rel;
                        let m_end = m_start + norm_q.len();
                        fcur = m_end.max(m_start + 1);

                        let sub_rect = if f.field_type == FieldType::SingleLineText
                            && !f.value.contains('\n')
                        {
                            let est_font = f
                                .font_hint
                                .as_ref()
                                .map(|fh| fh.size_pt)
                                .unwrap_or(11.0)
                                .clamp(6.0, 24.0);
                            let total_rel: f32 = f
                                .value
                                .chars()
                                .map(char_rel_width)
                                .sum::<f32>()
                                .max(0.5);
                            let text_w =
                                (total_rel * est_font * 0.54).min((f.rect.w - 4.0).max(4.0));
                            let text_box = Rect::new(
                                f.rect.x + 2.0,
                                f.rect.y,
                                text_w.max(4.0),
                                f.rect.h,
                            );
                            slice_word_rect_for_norm_range(&f.value, text_box, m_start, m_end)
                        } else {
                            f.rect
                        };
                        let snippet = if self.search_hits.len() < EAGER_SNIPPET_LIMIT {
                            f.value.clone()
                        } else {
                            String::new()
                        };
                        self.search_hits.push(SearchHit {
                            page_index: pidx,
                            rect: sub_rect,
                            rects: vec![sub_rect],
                            field_id: Some(f.id.clone()),
                            snippet,
                        });
                        if self.search_hits.len() >= MAX_SEARCH_HITS {
                            break 'pages;
                        }
                    }
                    if found_in_value {
                        continue;
                    }
                }
                if allow_label_fallback {
                    let hit_label = f
                        .label
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(&norm_q))
                        || f.prompt
                            .as_deref()
                            .is_some_and(|s| s.to_lowercase().contains(&norm_q));
                    if hit_label {
                        let snippet = if self.search_hits.len() < EAGER_SNIPPET_LIMIT {
                            f.label
                                .clone()
                                .or_else(|| f.prompt.clone())
                                .unwrap_or_else(|| "Field".to_string())
                        } else {
                            String::new()
                        };
                        self.search_hits.push(SearchHit {
                            page_index: pidx,
                            rect: f.rect,
                            rects: vec![f.rect],
                            field_id: Some(f.id.clone()),
                            snippet,
                        });
                        if self.search_hits.len() >= MAX_SEARCH_HITS {
                            break 'pages;
                        }
                    }
                }
            }

            // Sort this page's combined OCR + Field hits into natural reading order (top->bottom, left->right)
            if self.search_hits.len() > page_hits_start + 1 {
                self.search_hits[page_hits_start..].sort_by(|a, b| {
                    let ya = (a.rect.center().y / 6.0).round() as i32;
                    let yb = (b.rect.center().y / 6.0).round() as i32;
                    ya.cmp(&yb).then_with(|| a.rect.x.total_cmp(&b.rect.x))
                });
            }
        }
    }

    fn jump_search_hit(&mut self, forward: bool) -> AppCommand {
        if self.search_hits.is_empty() {
            self.set_toast("No search matches");
            return AppCommand::Redraw;
        }
        self.search_hit_idx = if forward {
            (self.search_hit_idx + 1) % self.search_hits.len()
        } else if self.search_hit_idx == 0 {
            self.search_hits.len() - 1
        } else {
            self.search_hit_idx - 1
        };
        let hit = &self.search_hits[self.search_hit_idx];
        self.page_index = hit.page_index;
        if let Some(fid) = &hit.field_id {
            self.focused_field = Some(fid.clone());
        }
        self.set_toast(format!(
            "Match {}/{}",
            self.search_hit_idx + 1,
            self.search_hits.len()
        ));
        AppCommand::PageChanged {
            page_index: self.page_index,
        }
    }

    fn jump_proposal(&mut self, doc: &Document, forward: bool) -> AppCommand {
        let list = doc.all_proposals();
        if list.is_empty() {
            self.set_toast("No pending AI proposals");
            return AppCommand::Redraw;
        }
        let cur = self.focused_field.as_ref().and_then(|fid| {
            list.iter().position(|item| match &item.kind {
                ProposalKind::Fill { field_id, .. } => field_id == fid,
                _ => false,
            })
        });
        let next_idx = match cur {
            Some(i) if forward => (i + 1) % list.len(),
            Some(0) => list.len() - 1,
            Some(i) => i - 1,
            None if forward => 0,
            None => list.len() - 1,
        };
        let target = &list[next_idx];
        self.page_index = target.page_index;
        if let ProposalKind::Fill { field_id, .. } = &target.kind {
            self.focused_field = Some(field_id.clone());
        }
        self.copen_selected = next_idx;
        self.set_toast(format!(
            "Proposal {}/{}: {}",
            next_idx + 1,
            list.len(),
            target.preview
        ));
        AppCommand::PageChanged {
            page_index: self.page_index,
        }
    }

    fn accept_current_proposal(&mut self, doc: &mut Document) -> AppCommand {
        if let Some(fid) = self.focused_field.clone() {
            if doc.proposal_for_field(&fid).is_some() {
                if let Err(e) = doc.accept_fill_proposal(&fid) {
                    self.set_toast(e);
                } else {
                    self.set_toast("Accepted Proposed Fill");
                }
                return AppCommand::Redraw;
            }
        }
        // Otherwise accept first proposed shape on current page
        let shape_id = doc.pages.get(self.page_index).and_then(|p| {
            p.shapes
                .iter()
                .find(|s| s.proposed)
                .map(|s| s.id.clone())
        });
        if let Some(sid) = shape_id {
            let _ = doc.accept_shape_proposal(self.page_index, &sid);
            self.set_toast("Accepted Proposed Shape");
        } else {
            self.set_toast("No pending proposal here");
        }
        AppCommand::Redraw
    }

    fn reject_current_proposal(&mut self, doc: &mut Document) -> AppCommand {
        if let Some(fid) = self.focused_field.clone() {
            if doc.proposal_for_field(&fid).is_some() {
                let _ = doc.reject_fill_proposal(&fid);
                self.set_toast("Rejected Proposed Fill");
                return AppCommand::Redraw;
            }
        }
        let shape_id = doc.pages.get(self.page_index).and_then(|p| {
            p.shapes
                .iter()
                .find(|s| s.proposed)
                .map(|s| s.id.clone())
        });
        if let Some(sid) = shape_id {
            let _ = doc.reject_shape_proposal(self.page_index, &sid);
            self.set_toast("Rejected Proposed Shape");
        } else {
            self.set_toast("No pending proposal here");
        }
        AppCommand::Redraw
    }

    pub fn delete_selection(&mut self, doc: &mut Document) {
        let mut actions = Vec::new();
        if let Some(pg) = doc.pages.get(self.page_index) {
            if !self.selected_strokes.is_empty() {
                let removed: Vec<Stroke> = pg
                    .strokes
                    .iter()
                    .filter(|s| {
                        doc.is_layer_editable(s.layer_id) && self.selected_strokes.contains(&s.id)
                    })
                    .cloned()
                    .collect();
                if !removed.is_empty() {
                    actions.push(UndoAction::RemoveStrokes {
                        page_index: self.page_index,
                        strokes: removed,
                    });
                }
            }
            if !self.selected_shapes.is_empty() {
                let removed: Vec<Shape> = pg
                    .shapes
                    .iter()
                    .filter(|s| {
                        doc.is_layer_editable(s.layer_id) && self.selected_shapes.contains(&s.id)
                    })
                    .cloned()
                    .collect();
                if !removed.is_empty() {
                    actions.push(UndoAction::RemoveShapes {
                        page_index: self.page_index,
                        shapes: removed,
                    });
                }
            }
            let target_fields: Vec<FieldId> = if !self.selected_fields.is_empty() {
                self.selected_fields.clone()
            } else if let Some(fid) = &self.focused_field {
                vec![fid.clone()]
            } else {
                Vec::new()
            };
            for fid in target_fields {
                if let Some(f) = pg.find_field(&fid) {
                    if doc.is_layer_editable(f.layer_id) {
                        actions.push(UndoAction::DeleteField {
                            page_index: self.page_index,
                            field_id: fid,
                            old_deleted: f.deleted,
                        });
                    }
                }
            }
            // Also delete explicitly selected PlacedImages (e.g. pasted/dropped image or SVG)
            for img in &pg.placed_images {
                if self.selected_placed_images.contains(&img.id)
                    && doc.is_layer_editable(img.layer_id)
                {
                    actions.push(UndoAction::RemovePlacedImage {
                        page_index: self.page_index,
                        image: img.clone(),
                    });
                }
            }
            // If an active Select marquee overlaps placed snip images, Delete also removes them (undoable!)
            if let Some((sp_idx, sel_r)) = self.pending_snip {
                if sp_idx == self.page_index {
                    for img in &pg.placed_images {
                        if doc.is_layer_editable(img.layer_id)
                            && !self.selected_placed_images.contains(&img.id)
                            && img.rect.containment_in(&sel_r) >= 0.50
                        {
                            actions.push(UndoAction::RemovePlacedImage {
                                page_index: self.page_index,
                                image: img.clone(),
                            });
                        }
                    }
                }
            }
        }
        if !actions.is_empty() {
            let focused_deleted = self.focused_field.as_ref().is_some_and(|ff| {
                actions.iter().any(|a| {
                    matches!(a, UndoAction::DeleteField { field_id, .. } if field_id == ff)
                })
            });
            doc.execute(UndoAction::Batch(actions));
            if focused_deleted {
                self.focused_field = None;
                self.pinned_popover_field = None;
            }
            self.pending_snip = None;
            self.selected_strokes.clear();
            self.selected_shapes.clear();
            self.selected_fields.clear();
            self.selected_placed_images.clear();
            self.image_crop_mode = false;
            self.set_toast("Deleted selection");
        }
    }

    // ------------------------------------------------------------------------
    // Phase 4 Helpers: #12 Placed Images, #15 Quick Switcher, #20 Signatures
    // ------------------------------------------------------------------------

    /// Returns the currently selected `PlacedImage` when exactly one placed image is selected
    /// (with no strokes/shapes mixed in), used for image Quick Actions & Crop mode.
    pub fn single_selected_placed_image<'a>(&self, doc: &'a Document) -> Option<&'a PlacedImage> {
        if self.selected_placed_images.len() != 1
            || !self.selected_strokes.is_empty()
            || !self.selected_shapes.is_empty()
            || self.focused_field.is_some()
        {
            return None;
        }
        let id = &self.selected_placed_images[0];
        doc.pages
            .get(self.page_index)?
            .placed_images
            .iter()
            .find(|im| &im.id == id)
    }

    /// Places a decoded PNG/JPEG/WebP/BMP/SVG image centered at `center_pt` on `active_layer_id`
    /// (scaled cleanly to fit ~42% of the page width if oversized) and IMMEDIATELY auto-selects it
    /// in `Select` tool with transform handles ready!
    pub fn place_decoded_image(
        &mut self,
        doc: &mut Document,
        page_index: usize,
        center_pt: Point,
        media: DecodedMedia,
    ) -> Option<String> {
        if !self.check_active_layer_editable(doc) {
            return None;
        }
        let pg = doc.pages.get(page_index)?;
        let max_w = (pg.effective_base_width() * 0.48).clamp(160.0, 420.0);
        let max_h = (pg.effective_base_height() * 0.48).clamp(140.0, 420.0);
        let aspect = media.height_px.max(1) as f32 / media.width_px.max(1) as f32;
        let mut w = (media.width_px as f32 * 0.5).clamp(72.0, max_w);
        let mut h = w * aspect;
        if h > max_h {
            h = max_h;
            w = (h / aspect.max(0.05)).max(36.0);
        }
        let rect = Rect::new(center_pt.x - w * 0.5, center_pt.y - h * 0.5, w, h);
        let id = format!("img_{}", doc.alloc_id());
        let placed = PlacedImage::new(
            id.clone(),
            rect,
            media.width_px,
            media.height_px,
            media.png_bytes,
            doc.active_layer_id,
        );
        doc.execute(UndoAction::AddPlacedImage {
            page_index,
            image: placed,
        });
        self.unfocus_text_field(doc);
        self.page_index = page_index;
        self.mode = AppMode::Pen;
        self.set_pen_tool(PenToolKind::Select);
        self.clear_all_selections();
        self.selected_placed_images.push(id.clone());
        self.image_crop_mode = false;
        self.set_toast(format!(
            "Placed image ({}x{} px) — drag handles to scale/rotate/crop",
            media.width_px, media.height_px
        ));
        Some(id)
    }

    /// Adjusts opacity of selected placed image(s) by `delta` (`0.05..=1.0`) in 1 undoable step.
    pub fn adjust_selected_image_opacity(&mut self, doc: &mut Document, delta: f32) -> bool {
        if self.selected_placed_images.is_empty() {
            return false;
        }
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let old_images: Vec<PlacedImage> = pg
            .placed_images
            .iter()
            .filter(|im| {
                self.selected_placed_images.contains(&im.id)
                    && doc.is_layer_editable(im.layer_id)
            })
            .cloned()
            .collect();
        if old_images.is_empty() {
            return false;
        }
        let mut new_images = old_images.clone();
        let mut last_pct = 100i32;
        for im in &mut new_images {
            im.opacity = ((im.opacity + delta) * 20.0).round() / 20.0;
            im.opacity = im.opacity.clamp(0.05, 1.0);
            last_pct = (im.opacity * 100.0).round() as i32;
        }
        if new_images == old_images {
            return false;
        }
        doc.execute(UndoAction::ReplacePlacedImages {
            page_index: self.page_index,
            old_images,
            new_images,
        });
        self.set_toast(format!("Image opacity: {last_pct}%"));
        true
    }

    /// Resets `crop_uv` of selected placed image(s) to `[0, 0, 1, 1]` and restores full uncropped rect in 1 undoable step.
    pub fn reset_selected_image_crop(&mut self, doc: &mut Document) -> bool {
        if self.selected_placed_images.is_empty() {
            return false;
        }
        let Some(pg) = doc.pages.get(self.page_index) else {
            return false;
        };
        let old_images: Vec<PlacedImage> = pg
            .placed_images
            .iter()
            .filter(|im| {
                self.selected_placed_images.contains(&im.id)
                    && doc.is_layer_editable(im.layer_id)
                    && im.is_cropped()
            })
            .cloned()
            .collect();
        if old_images.is_empty() {
            return false;
        }
        let mut new_images = old_images.clone();
        for im in &mut new_images {
            let [u0, v0, u1, v1] = im.normalized_crop_uv();
            let full_w = im.rect.w / (u1 - u0).max(0.05);
            let full_h = im.rect.h / (v1 - v0).max(0.05);
            im.rect = Rect::new(
                im.rect.x - u0 * full_w,
                im.rect.y - v0 * full_h,
                full_w,
                full_h,
            );
            im.crop_uv = [0.0, 0.0, 1.0, 1.0];
        }
        doc.execute(UndoAction::ReplacePlacedImages {
            page_index: self.page_index,
            old_images,
            new_images,
        });
        self.image_crop_mode = false;
        self.set_toast("Reset image crop");
        true
    }

    /// Places a saved vector signature on `active_layer_id` in 1 undoable batch AND immediately
    /// auto-selects all placed strokes in `Select` tool with full #2 transform handles!
    pub fn place_signature_strokes(
        &mut self,
        doc: &mut Document,
        page_index: usize,
        center: Point,
        sig: &SavedSignature,
    ) -> Vec<u64> {
        if !self.check_active_layer_editable(doc) {
            return Vec::new();
        }
        let layer_id = doc.active_layer_id;
        let strokes = sig.instantiate_at(page_index, center, layer_id, || doc.alloc_id());
        if strokes.is_empty() {
            return Vec::new();
        }
        let ids: Vec<u64> = strokes.iter().map(|s| s.id).collect();
        let actions: Vec<UndoAction> = strokes
            .into_iter()
            .map(|stroke| UndoAction::AddStroke { page_index, stroke })
            .collect();
        doc.execute(UndoAction::Batch(actions));
        self.unfocus_text_field(doc);
        self.page_index = page_index;
        self.mode = AppMode::Pen;
        self.set_pen_tool(PenToolKind::Select);
        self.clear_all_selections();
        self.selected_strokes = ids.clone();
        self.set_toast(format!(
            "Placed signature '{}' — drag handles to resize/rotate",
            sig.name
        ));
        ids
    }

    /// Places today's local date (`YYYY-MM-DD`) as crisp vector strokes on `active_layer_id`
    /// and auto-selects them with full #2 transform handles!
    pub fn place_today_date_strokes(
        &mut self,
        doc: &mut Document,
        page_index: usize,
        center: Point,
        color: [u8; 4],
    ) -> Vec<u64> {
        if !self.check_active_layer_editable(doc) {
            return Vec::new();
        }
        let date_str = today_iso_date();
        let layer_id = doc.active_layer_id;
        let strokes =
            make_date_vector_strokes(&date_str, page_index, center, color, layer_id, || {
                doc.alloc_id()
            });
        if strokes.is_empty() {
            return Vec::new();
        }
        let ids: Vec<u64> = strokes.iter().map(|s| s.id).collect();
        let actions: Vec<UndoAction> = strokes
            .into_iter()
            .map(|stroke| UndoAction::AddStroke { page_index, stroke })
            .collect();
        doc.execute(UndoAction::Batch(actions));
        self.unfocus_text_field(doc);
        self.page_index = page_index;
        self.mode = AppMode::Pen;
        self.set_pen_tool(PenToolKind::Select);
        self.clear_all_selections();
        self.selected_strokes = ids.clone();
        self.set_toast(format!("Placed date {date_str} — drag handles to resize"));
        ids
    }

    fn handle_quick_switcher_key(&mut self, key: KeyInput, mods: Modifiers) -> AppCommand {
        match key {
            KeyInput::Escape => {
                self.quick_switcher_open = false;
                AppCommand::Redraw
            }
            KeyInput::Tab | KeyInput::BackTab => {
                self.quick_switcher_tab = match self.quick_switcher_tab {
                    QuickSwitcherTab::Files => QuickSwitcherTab::FolderSearch,
                    QuickSwitcherTab::FolderSearch => QuickSwitcherTab::Files,
                };
                self.quick_switcher_selected = 0;
                self.quick_switcher_scroll = 0;
                if self.quick_switcher_tab == QuickSwitcherTab::FolderSearch
                    && !self.quick_switcher_query.trim().is_empty()
                {
                    return AppCommand::StartFolderSearch {
                        query: self.quick_switcher_query.clone(),
                    };
                }
                AppCommand::Redraw
            }
            KeyInput::Up => {
                self.quick_switcher_selected = self.quick_switcher_selected.saturating_sub(1);
                AppCommand::Redraw
            }
            KeyInput::Down => {
                let max_len = match self.quick_switcher_tab {
                    QuickSwitcherTab::Files => crate::app::recent::filter_quick_switcher_files(
                        &self.quick_switcher_files,
                        &self.quick_switcher_query,
                    )
                    .len(),
                    QuickSwitcherTab::FolderSearch => self.folder_search_hits.len(),
                };
                if max_len > 0 {
                    self.quick_switcher_selected =
                        (self.quick_switcher_selected + 1).min(max_len - 1);
                }
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                match self.quick_switcher_tab {
                    QuickSwitcherTab::Files => {
                        let filtered = crate::app::recent::filter_quick_switcher_files(
                            &self.quick_switcher_files,
                            &self.quick_switcher_query,
                        );
                        if let Some(item) = filtered.get(self.quick_switcher_selected) {
                            let path = item.path.clone();
                            self.quick_switcher_open = false;
                            return AppCommand::OpenFileAtLocation {
                                path,
                                page_index: None,
                                rect: None,
                            };
                        }
                    }
                    QuickSwitcherTab::FolderSearch => {
                        if let Some(hit) = self.folder_search_hits.get(self.quick_switcher_selected)
                        {
                            let path = hit.path.clone();
                            let page_index = Some(hit.page_index);
                            let rect = hit.rect;
                            self.quick_switcher_open = false;
                            return AppCommand::OpenFileAtLocation {
                                path,
                                page_index,
                                rect,
                            };
                        } else if !self.quick_switcher_query.trim().is_empty() {
                            return AppCommand::StartFolderSearch {
                                query: self.quick_switcher_query.clone(),
                            };
                        }
                    }
                }
                AppCommand::Redraw
            }
            KeyInput::Backspace => {
                self.quick_switcher_query.pop();
                self.quick_switcher_selected = 0;
                self.quick_switcher_scroll = 0;
                if self.quick_switcher_tab == QuickSwitcherTab::FolderSearch {
                    if self.quick_switcher_query.trim().is_empty() {
                        self.folder_search_hits.clear();
                        self.folder_search_in_progress = false;
                    } else {
                        return AppCommand::StartFolderSearch {
                            query: self.quick_switcher_query.clone(),
                        };
                    }
                }
                AppCommand::Redraw
            }
            KeyInput::Char('p') | KeyInput::Char('P') if mods.ctrl => {
                self.quick_switcher_open = false;
                AppCommand::Redraw
            }
            KeyInput::Char('n') if mods.ctrl => {
                self.handle_quick_switcher_key(KeyInput::Down, Modifiers::default())
            }
            KeyInput::Char('k') if mods.ctrl => {
                self.handle_quick_switcher_key(KeyInput::Up, Modifiers::default())
            }
            KeyInput::Char(ch) if !mods.ctrl && !mods.alt => {
                self.quick_switcher_query.push(ch);
                self.quick_switcher_selected = 0;
                self.quick_switcher_scroll = 0;
                if self.quick_switcher_tab == QuickSwitcherTab::FolderSearch
                    && self.quick_switcher_query.trim().len() >= 2
                {
                    return AppCommand::StartFolderSearch {
                        query: self.quick_switcher_query.clone(),
                    };
                }
                AppCommand::Redraw
            }
            _ => AppCommand::Redraw,
        }
    }

    fn handle_signature_pad_key(&mut self, key: KeyInput, mods: Modifiers) -> AppCommand {
        match key {
            KeyInput::Escape => {
                self.signature_pad_open = false;
                self.signature_pad_active_stroke = None;
                self.signature_pad_name_focused = false;
                AppCommand::Redraw
            }
            KeyInput::Backspace => {
                if self.signature_pad_name_focused || !self.signature_pad_name.is_empty() {
                    self.signature_pad_name.pop();
                } else {
                    self.signature_pad_strokes.pop();
                }
                AppCommand::Redraw
            }
            KeyInput::Enter => {
                if !self.signature_pad_strokes.is_empty() {
                    let name = if self.signature_pad_name.trim().is_empty() {
                        "Signature".to_string()
                    } else {
                        self.signature_pad_name.trim().to_string()
                    };
                    let strokes = std::mem::take(&mut self.signature_pad_strokes);
                    self.signature_pad_name.clear();
                    return AppCommand::SaveSignature { name, strokes };
                }
                AppCommand::Redraw
            }
            KeyInput::Char(ch) if !mods.ctrl && !mods.alt => {
                self.signature_pad_name_focused = true;
                if self.signature_pad_name.len() < 40 {
                    self.signature_pad_name.push(ch);
                }
                AppCommand::Redraw
            }
            _ => AppCommand::Redraw,
        }
    }

    /// Returns `(family_name, size_pt, bold, italic, underline, strikethrough)` for the currently
    /// selected text span, focused text field, or default config.
    pub fn active_text_style(
        &self,
        doc: &Document,
        config: &AppConfig,
    ) -> (String, f32, bool, bool, bool, bool) {
        let def_fam = config
            .default_font_family
            .clone()
            .unwrap_or_else(|| "Sans".to_string());
        let def_sz = config.default_font_size_pt.clamp(6.0, 72.0);
        let Some(fid) = &self.focused_field else {
            return (def_fam, def_sz, false, false, false, false);
        };
        let Some(field) = doc
            .pages
            .get(self.page_index)
            .and_then(|p| p.find_field(fid))
        else {
            return (def_fam, def_sz, false, false, false, false);
        };
        let base_sz = field
            .font_hint
            .as_ref()
            .map(|h| h.size_pt)
            .unwrap_or(def_sz);
        if let Some((lo, hi)) = self.active_field_selection_range(doc) {
            if hi > lo {
                let st = field.style_at_char(
                    lo,
                    crate::model::FontFamilyHint::Sans,
                    base_sz,
                    [20, 24, 32, 255],
                );
                let fam = st.custom_family.unwrap_or_else(|| match st.family {
                    crate::model::FontFamilyHint::Sans => "Sans".into(),
                    crate::model::FontFamilyHint::Serif => "Serif".into(),
                    crate::model::FontFamilyHint::Monospace => "Monospace".into(),
                });
                return (fam, st.size_pt, st.bold, st.italic, st.underline, st.strikethrough);
            }
        }
        if let Some(fh) = &field.font_hint {
            return (
                fh.display_family_name().to_string(),
                fh.size_pt,
                fh.bold,
                fh.italic,
                fh.underline,
                fh.strikethrough,
            );
        }
        (def_fam, base_sz, false, false, false, false)
    }

    /// Applies `patch` to the active text selection inside the focused field (if any),
    /// otherwise to the entire focused text field (1-step undoable), or updates default text config
    /// when no text field is focused.
    pub fn apply_text_style_patch(
        &mut self,
        doc: &mut Document,
        config: &mut AppConfig,
        patch: crate::model::TextStylePatch,
    ) {
        let sel = self.active_field_selection_range(doc);
        if let Some(fid) = self.focused_field.clone() {
            if let Some(orig) = doc
                .pages
                .get(self.page_index)
                .and_then(|p| p.find_field(&fid))
                .cloned()
            {
                if orig.field_type != FieldType::Checkbox {
                    let mut updated = orig.clone();
                    if let Some((lo, hi)) = sel {
                        if hi > lo {
                            updated.apply_style_to_range(lo, hi, &patch);
                        } else {
                            updated.apply_style_to_field(&patch, config.default_font_size_pt);
                        }
                    } else {
                        updated.apply_style_to_field(&patch, config.default_font_size_pt);
                    }
                    doc.execute(UndoAction::ModifyFieldStyle {
                        page_index: self.page_index,
                        field_id: fid,
                        old_font_hint: orig.font_hint,
                        new_font_hint: updated.font_hint,
                        old_spans: orig.style_spans,
                        new_spans: updated.style_spans,
                        old_user_modified: orig.user_modified,
                    });
                    return;
                }
            }
        }
        if let Some(fam) = patch.font_family {
            let opt = if fam == "Sans" { None } else { Some(fam) };
            config.default_font_family = opt.clone();
            self.default_font_family = opt;
        }
        if let Some(sz) = patch.size_pt {
            let clamped = sz.clamp(6.0, 72.0);
            config.default_font_size_pt = clamped;
            self.default_font_size_pt = clamped;
        }
        let _ = config.save_default();
    }

    pub fn toggle_text_bold(&mut self, doc: &mut Document, config: &mut AppConfig) {
        let (_, _, bold, _, _, _) = self.active_text_style(doc, config);
        self.apply_text_style_patch(
            doc,
            config,
            crate::model::TextStylePatch {
                bold: Some(!bold),
                ..Default::default()
            },
        );
    }

    pub fn toggle_text_italic(&mut self, doc: &mut Document, config: &mut AppConfig) {
        let (_, _, _, italic, _, _) = self.active_text_style(doc, config);
        self.apply_text_style_patch(
            doc,
            config,
            crate::model::TextStylePatch {
                italic: Some(!italic),
                ..Default::default()
            },
        );
    }

    pub fn toggle_text_underline(&mut self, doc: &mut Document, config: &mut AppConfig) {
        let (_, _, _, _, underline, _) = self.active_text_style(doc, config);
        self.apply_text_style_patch(
            doc,
            config,
            crate::model::TextStylePatch {
                underline: Some(!underline),
                ..Default::default()
            },
        );
    }

    pub fn toggle_text_strikethrough(&mut self, doc: &mut Document, config: &mut AppConfig) {
        let (_, _, _, _, _, strike) = self.active_text_style(doc, config);
        self.apply_text_style_patch(
            doc,
            config,
            crate::model::TextStylePatch {
                strikethrough: Some(!strike),
                ..Default::default()
            },
        );
    }

    pub fn step_text_font_size(&mut self, doc: &mut Document, config: &mut AppConfig, delta: f32) {
        let (_, cur_sz, _, _, _, _) = self.active_text_style(doc, config);
        let next = (cur_sz + delta).clamp(6.0, 72.0);
        self.apply_text_style_patch(
            doc,
            config,
            crate::model::TextStylePatch {
                size_pt: Some(next),
                ..Default::default()
            },
        );
    }

    pub fn set_text_font_family(&mut self, doc: &mut Document, config: &mut AppConfig, family: String) {
        self.apply_text_style_patch(
            doc,
            config,
            crate::model::TextStylePatch {
                font_family: Some(family),
                ..Default::default()
            },
        );
    }

    /// Sets the text color of the active highlighted text range inside the focused field
    /// (or the entire focused text field if no range is highlighted), as a single undoable action.
    pub fn set_text_color(&mut self, doc: &mut Document, config: &mut AppConfig, color: [u8; 4]) {
        self.apply_text_style_patch(
            doc,
            config,
            crate::model::TextStylePatch {
                color: Some([color[0], color[1], color[2], 255]),
                ..Default::default()
            },
        );
    }

    /// Returns the explicit text color at the start of the active selection (or focused field), if any.
    pub fn active_text_color(&self, doc: &Document) -> Option<[u8; 4]> {
        let fid = self.focused_field.as_ref()?;
        let field = doc.pages.get(self.page_index)?.find_field(fid)?;
        if let Some((lo, _hi)) = self.active_field_selection_range(doc) {
            for sp in field.style_spans.iter().rev() {
                if lo >= sp.start_char && lo < sp.end_char {
                    if let Some(c) = sp.color {
                        return Some(c);
                    }
                }
            }
        }
        field.font_hint.as_ref().and_then(|h| h.color)
    }
}

/// Finds the previous word boundary (char index) before `cursor` for `Ctrl+Backspace` / `Ctrl+Left`.
fn prev_word_boundary(text: &str, cursor: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let mut pos = cursor.min(chars.len());
    if pos == 0 {
        return 0;
    }
    // 1. Skip any whitespace immediately before the cursor
    while pos > 0 && chars[pos - 1].is_whitespace() {
        pos -= 1;
    }
    if pos == 0 {
        return 0;
    }
    // 2. Delete contiguous word chars OR contiguous punctuation run
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    if is_word(chars[pos - 1]) {
        while pos > 0 && is_word(chars[pos - 1]) {
            pos -= 1;
        }
    } else {
        while pos > 0 && !chars[pos - 1].is_whitespace() && !is_word(chars[pos - 1]) {
            pos -= 1;
        }
    }
    pos
}

/// Finds the next word boundary (char index) after `cursor` for `Ctrl+Delete` / `Ctrl+Right`.
fn next_word_boundary(text: &str, cursor: usize) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut pos = cursor.min(len);
    if pos >= len {
        return len;
    }
    while pos < len && chars[pos].is_whitespace() {
        pos += 1;
    }
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    if pos < len {
        if is_word(chars[pos]) {
            while pos < len && is_word(chars[pos]) {
                pos += 1;
            }
        } else {
            while pos < len && !chars[pos].is_whitespace() && !is_word(chars[pos]) {
                pos += 1;
            }
        }
    }
    pos
}

/// Deletes the entire word before `*cursor` (`Ctrl+Backspace`). Returns true if text changed.
/// Moves a char-index cursor up (`dir < 0`) or down (`dir > 0`) one `\n`-delimited line inside
/// a multiline text box, preserving column offset (used by Vim Visual mode `j`/`k`).
fn move_cursor_vertical_line(text: &str, cursor: usize, dir: i32) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    if len == 0 {
        return 0;
    }
    let cur = cursor.min(len.saturating_sub(1));
    let mut line_starts = vec![0usize];
    for (i, &c) in chars.iter().enumerate() {
        if c == '\n' && i + 1 <= len {
            line_starts.push(i + 1);
        }
    }
    let line_idx = line_starts
        .iter()
        .rposition(|&s| s <= cur)
        .unwrap_or(0);
    let col = cur - line_starts[line_idx];
    let target_line = (line_idx as isize + dir as isize).clamp(0, line_starts.len() as isize - 1) as usize;
    let start = line_starts[target_line];
    let end = if target_line + 1 < line_starts.len() {
        line_starts[target_line + 1].saturating_sub(1)
    } else {
        len.saturating_sub(1)
    };
    (start + col).min(end).min(len.saturating_sub(1))
}

/// Proportional relative character advance weight used to slice an `OcrWord` bounding box
/// into exact per-character / substring highlights (so searching `"p"` in `"part"` highlights
/// ONLY the `'p'`, not the whole word `"part"`).
#[inline]
fn char_rel_width(ch: char) -> f32 {
    match ch {
        'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' => 0.40,
        '1' | 'j' | 't' | 'f' | 'r' | '(' | ')' | '[' | ']' | '{' | '}' | '/' | '\\' | '-' => 0.58,
        ' ' => 0.52,
        'm' | 'w' | 'M' | 'W' | '@' | '%' | '—' | '–' => 1.42,
        'A'..='Z' => 1.12,
        c if (c as u32) >= 0x2E80 => 1.80, // CJK / fullwidth glyphs
        _ => 1.0,
    }
}

/// Slices `word_rect` horizontally to cover ONLY the byte span `[norm_start..norm_end)` within
/// the lowercase-normalized `word_text`.
fn slice_word_rect_for_norm_range(
    word_text: &str,
    word_rect: Rect,
    norm_start: usize,
    norm_end: usize,
) -> Rect {
    if word_text.is_empty() || word_rect.w <= 0.0 || norm_start >= norm_end {
        return word_rect;
    }
    let mut total_w = 0.0_f32;
    let mut x0_w = 0.0_f32;
    let mut x1_w = 0.0_f32;
    let mut norm_pos = 0usize;
    let mut inner_ws = false;

    for ch in word_text.chars() {
        let adv_bytes = if ch.is_whitespace() {
            if inner_ws {
                continue;
            }
            inner_ws = true;
            1usize
        } else {
            inner_ws = false;
            ch.to_lowercase().map(|lc| lc.len_utf8()).sum::<usize>()
        };
        let cw = char_rel_width(ch);
        let ch_start = norm_pos;
        let ch_end = norm_pos + adv_bytes;
        if ch_end <= norm_start {
            x0_w += cw;
            x1_w += cw;
        } else if ch_start < norm_end {
            if ch_start < norm_start && adv_bytes > 0 {
                let frac = (norm_start - ch_start) as f32 / adv_bytes as f32;
                x0_w += cw * frac;
            }
            let covered_end = ch_end.min(norm_end);
            let frac_end = if adv_bytes > 0 {
                (covered_end - ch_start) as f32 / adv_bytes as f32
            } else {
                1.0
            };
            x1_w = total_w + cw * frac_end;
        }
        total_w += cw;
        norm_pos = ch_end;
    }

    if total_w <= 1e-4 {
        return word_rect;
    }
    let f0 = (x0_w / total_w).clamp(0.0, 1.0);
    let f1 = (x1_w / total_w).clamp(f0, 1.0);
    let x0 = word_rect.x + word_rect.w * f0;
    let w = (word_rect.w * (f1 - f0)).max(2.0).min((word_rect.right() - x0).max(2.0));
    Rect::new(x0, word_rect.y, w, word_rect.h)
}

/// Groups a page's `OcrWord`s into visual reading-order lines (top-to-bottom, left-to-right),
/// returning `(line_idx, word_idx)` pairs.
fn order_words_into_lines(words: &[crate::model::OcrWord]) -> Vec<(usize, usize)> {
    if words.is_empty() {
        return Vec::new();
    }
    let mut by_y: Vec<usize> = (0..words.len()).collect();
    by_y.sort_by(|&a, &b| {
        words[a]
            .rect
            .center()
            .y
            .total_cmp(&words[b].rect.center().y)
            .then_with(|| words[a].rect.x.total_cmp(&words[b].rect.x))
    });

    struct LineBuf {
        avg_y: f32,
        avg_h: f32,
        words: Vec<usize>,
    }
    let mut lines: Vec<LineBuf> = Vec::with_capacity((words.len() / 6).max(8));
    for wi in by_y {
        let r = words[wi].rect;
        let cy = r.center().y;
        let placed = if let Some(last) = lines.last_mut() {
            let tol = (last.avg_h.max(r.h) * 0.55).max(3.5);
            if (cy - last.avg_y).abs() <= tol {
                let n = last.words.len() as f32;
                last.avg_y = (last.avg_y * n + cy) / (n + 1.0);
                last.avg_h = (last.avg_h * n + r.h.max(4.0)) / (n + 1.0);
                last.words.push(wi);
                true
            } else {
                false
            }
        } else {
            false
        };
        if !placed {
            lines.push(LineBuf {
                avg_y: cy,
                avg_h: r.h.max(4.0),
                words: vec![wi],
            });
        }
    }
    let mut out = Vec::with_capacity(words.len());
    for (line_idx, mut line) in lines.into_iter().enumerate() {
        line.words
            .sort_by(|&a, &b| words[a].rect.x.total_cmp(&words[b].rect.x));
        for wi in line.words {
            out.push((line_idx, wi));
        }
    }
    out
}

/// Zero-allocation ASCII case-insensitive substring check (`needle_lower` must be pre-lowercased).
#[allow(dead_code)]
#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &[u8]) -> bool {
    let hb = haystack.as_bytes();
    let nlen = needle_lower.len();
    if nlen == 0 {
        return true;
    }
    if hb.len() < nlen {
        return false;
    }
    let first = needle_lower[0];
    let is_alpha = first.is_ascii_lowercase();
    if nlen == 1 {
        return if is_alpha {
            hb.iter().any(|&b| (b | 0x20) == first)
        } else {
            hb.contains(&first)
        };
    }
    let rest = &needle_lower[1..];
    let limit = hb.len() - nlen;
    if is_alpha {
        for i in 0..=limit {
            if (hb[i] | 0x20) == first && hb[i + 1..i + nlen].eq_ignore_ascii_case(rest) {
                return true;
            }
        }
    } else {
        for i in 0..=limit {
            if hb[i] == first && hb[i + 1..i + nlen].eq_ignore_ascii_case(rest) {
                return true;
            }
        }
    }
    false
}

/// Maps a char index into `(byte_offset, clamped_char_index)` in a single pass with zero allocations.
#[inline]
fn char_to_byte_and_clamped(s: &str, char_idx: usize) -> (usize, usize) {
    let mut count = 0usize;
    for (b, _) in s.char_indices() {
        if count == char_idx {
            return (b, count);
        }
        count += 1;
    }
    (s.len(), count)
}

fn delete_prev_word(text: &mut String, cursor: &mut usize) -> bool {
    let (b_end, pos) = char_to_byte_and_clamped(text, *cursor);
    let new_pos = prev_word_boundary(text, pos);
    if new_pos >= pos {
        return false;
    }
    let (b_start, _) = char_to_byte_and_clamped(text, new_pos);
    text.drain(b_start..b_end);
    *cursor = new_pos;
    true
}

/// Deletes the entire word after `cursor` (`Ctrl+Delete`). Returns true if text changed.
fn delete_next_word(text: &mut String, cursor: usize) -> bool {
    let (b_start, pos) = char_to_byte_and_clamped(text, cursor);
    let end = next_word_boundary(text, pos);
    if end <= pos {
        return false;
    }
    let (b_end, _) = char_to_byte_and_clamped(text, end);
    text.drain(b_start..b_end);
    true
}

struct TextSelLineCache {
    pdf_path: PathBuf,
    page_index: usize,
    revision: u64,
    word_count: usize,
    lines: Vec<(f32, f32, Vec<usize>)>,
}

/// Computes browser-style reading-order text selection over `page.ocr_words` between `anchor` and `head`.
/// Returns `(highlight_rects, selected_text)` with spaces between words on the same line and
/// newlines between visual lines.
pub fn compute_text_selection(
    doc: &Document,
    page_index: usize,
    anchor: Point,
    head: Point,
) -> (Vec<Rect>, String) {
    if anchor.dist(head) < 3.0 {
        return (Vec::new(), String::new());
    }
    let Some(page) = doc.pages.get(page_index) else {
        return (Vec::new(), String::new());
    };
    if page.ocr_words.is_empty() {
        return (Vec::new(), String::new());
    }

    static LINE_CACHE: OnceLock<Mutex<Option<TextSelLineCache>>> = OnceLock::new();
    let cache_mutex = LINE_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());
    let cache_hit = guard.as_ref().is_some_and(|c| {
        c.page_index == page_index
            && c.revision == doc.revision
            && c.word_count == page.ocr_words.len()
            && c.pdf_path == doc.pdf_path
    });
    if !cache_hit {
        // Group words into visual lines (sorted top-to-bottom, left-to-right within each line)
        let mut indexed: Vec<usize> = (0..page.ocr_words.len()).collect();
        indexed.sort_by(|&a, &b| {
            let ra = page.ocr_words[a].rect;
            let rb = page.ocr_words[b].rect;
            ra.center()
                .y
                .partial_cmp(&rb.center().y)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    ra.x.partial_cmp(&rb.x)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        let mut lines: Vec<(f32, f32, Vec<usize>)> = Vec::new();
        for idx in indexed {
            let r = page.ocr_words[idx].rect;
            let cy = r.center().y;
            let tol = (r.h * 0.65).clamp(5.0, 14.0);
            if let Some(last) = lines.last_mut() {
                let line_mid = (last.0 + last.1) * 0.5;
                if (cy - line_mid).abs() <= tol || (r.y < last.1 && r.bottom() > last.0) {
                    last.0 = last.0.min(r.y);
                    last.1 = last.1.max(r.bottom());
                    last.2.push(idx);
                    continue;
                }
            }
            lines.push((r.y, r.bottom(), vec![idx]));
        }
        for (_, _, words) in &mut lines {
            words.sort_by(|&a, &b| {
                page.ocr_words[a]
                    .rect
                    .x
                    .partial_cmp(&page.ocr_words[b].rect.x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        *guard = Some(TextSelLineCache {
            pdf_path: doc.pdf_path.clone(),
            page_index,
            revision: doc.revision,
            word_count: page.ocr_words.len(),
            lines,
        });
    }
    let lines = &guard.as_ref().unwrap().lines;

    // Map a page point to its nearest visual line & x coordinate
    let locate = |pt: Point| -> (usize, f32) {
        let mut best_line = 0usize;
        let mut best_dist = f32::MAX;
        for (li, (ly0, ly1, _)) in lines.iter().enumerate() {
            let d = if pt.y < *ly0 {
                ly0 - pt.y
            } else if pt.y > *ly1 {
                pt.y - ly1
            } else {
                0.0
            };
            if d < best_dist {
                best_dist = d;
                best_line = li;
            }
        }
        (best_line, pt.x)
    };

    let (a_line, a_x) = locate(anchor);
    let (h_line, h_x) = locate(head);
    let ((start_line, start_x), (end_line, end_x)) =
        if a_line < h_line || (a_line == h_line && a_x <= h_x) {
            ((a_line, a_x), (h_line, h_x))
        } else {
            ((h_line, h_x), (a_line, a_x))
        };

    // Only select if drag actually spans near text lines (avoid grabbing text far away when dragging blank margin)
    let drag_rect = Rect::from_points(anchor, head).inflate(10.0);
    let mut rects = Vec::new();
    let mut out_text = String::new();

    for li in start_line..=end_line {
        let (_, _, ref w_indices) = lines[li];
        let mut line_has_word = false;
        for &wi in w_indices {
            let w = &page.ocr_words[wi];
            let r = w.rect;
            let selected = if start_line == end_line {
                // Single-line drag: word must intersect [start_x, end_x] AND be near drag Y
                r.right() >= start_x && r.x <= end_x && r.intersects(&drag_rect)
            } else if li == start_line {
                r.right() >= start_x
            } else if li == end_line {
                r.x <= end_x
            } else {
                true
            };
            if selected {
                let trim_left = li == start_line && start_x > r.x + 2.0 && start_x < r.right() - 2.0 && r.w > 1.0;
                let trim_right = li == end_line && end_x > r.x + 2.0 && end_x < r.right() - 2.0 && r.w > 1.0;
                let slice: &str = if !trim_left && !trim_right {
                    rects.push(r);
                    &w.text
                } else {
                    let n = w.text.chars().count().max(1);
                    let c0 = if trim_left {
                        (((start_x - r.x) / r.w) * n as f32).floor().clamp(0.0, (n - 1) as f32) as usize
                    } else {
                        0
                    };
                    let c1 = if trim_right {
                        (((end_x - r.x) / r.w) * n as f32).ceil().clamp((c0 + 1) as f32, n as f32) as usize
                    } else {
                        n
                    };
                    if c0 >= c1 {
                        continue;
                    }
                    let rx0 = r.x + r.w * (c0 as f32 / n as f32);
                    let rx1 = r.x + r.w * (c1 as f32 / n as f32);
                    rects.push(Rect::from_ltrb(rx0, r.y, rx1, r.bottom()));
                    let (b0, _) = char_to_byte_and_clamped(&w.text, c0);
                    let (b1, _) = char_to_byte_and_clamped(&w.text, c1);
                    &w.text[b0..b1]
                };
                if !line_has_word {
                    if !out_text.is_empty() {
                        out_text.push('\n');
                    }
                    line_has_word = true;
                } else {
                    out_text.push(' ');
                }
                out_text.push_str(slice);
            }
        }
    }

    (rects, out_text)
}

/// Parses `:new-page [HxW] [guide]` arguments (Spec §8).
fn parse_new_page_args(args: &[&str]) -> (Option<f32>, Option<f32>, PageGuide) {
    let mut width = None;
    let mut height = None;
    let mut guide = PageGuide::Blank;
    for arg in args {
        if let Some(g) = PageGuide::from_str_opt(arg) {
            guide = g;
            continue;
        }
        if let Some((h_str, w_str)) = arg.split_once('x').or_else(|| arg.split_once('X')) {
            if let (Ok(h), Ok(w)) = (h_str.parse::<f32>(), w_str.parse::<f32>()) {
                if h >= 50.0 && w >= 50.0 {
                    height = Some(h);
                    width = Some(w);
                }
            }
        }
    }
    (width, height, guide)
}

/// Auto-expands a user-placed (`FieldSource::Manual`) text box so its bounds grow smoothly
/// with typed text (horizontally up to the page's right edge, then wrapping & growing vertically).
fn auto_expand_manual_field_rect(f: &mut FillableField, page_right_limit: f32) {
    if f.source != FieldSource::Manual || f.field_type == FieldType::Checkbox {
        return;
    }
    let font_pt = f
        .font_hint
        .as_ref()
        .map(|h| h.size_pt)
        .unwrap_or(11.5)
        .clamp(9.0, 14.0);
    let est_char_w = |ch: char| -> f32 {
        if ch.is_ascii() {
            match ch {
                'i' | 'l' | 'I' | '1' | '.' | ',' | ':' | ';' | '\'' | '!' | '|' => font_pt * 0.34,
                'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' => font_pt * 0.42,
                'm' | 'w' | 'M' | 'W' | '@' | '%' => font_pt * 0.84,
                ' ' => font_pt * 0.34,
                _ => font_pt * 0.60,
            }
        } else {
            font_pt * 1.0
        }
    };
    let est_line_w = |line: &str| -> f32 { line.chars().map(est_char_w).sum::<f32>() };

    let pad_x = 14.0_f32;
    let max_w_on_page = (page_right_limit - f.rect.x).max(f.rect.w);

    if f.field_type == FieldType::SingleLineText && !f.value.contains('\n') {
        let needed_w = est_line_w(&f.value) + pad_x;
        if needed_w > f.rect.w {
            if needed_w <= max_w_on_page {
                f.rect.w = needed_w;
                return;
            } else {
                f.rect.w = max_w_on_page;
                f.field_type = FieldType::MultiLineText;
            }
        } else {
            return;
        }
    }

    if f.value.contains('\n') && f.field_type == FieldType::SingleLineText {
        f.field_type = FieldType::MultiLineText;
    }

    let inner_w = (f.rect.w - pad_x).max(28.0);
    let mut total_lines = 0usize;
    for raw_line in f.value.split('\n') {
        if raw_line.is_empty() {
            total_lines += 1;
            continue;
        }
        let mut cur_w = 0.0_f32;
        let mut lines_here = 1usize;
        for ch in raw_line.chars() {
            let cw = est_char_w(ch);
            if cur_w + cw > inner_w && cur_w > 0.0 {
                lines_here += 1;
                cur_w = cw;
            } else {
                cur_w += cw;
            }
        }
        total_lines += lines_here;
    }
    let line_h = font_pt * 1.38;
    let needed_h = (total_lines.max(1) as f32 * line_h + 10.0).max(22.0);
    if needed_h > f.rect.h {
        f.rect.h = needed_h;
    }
}

/// Pins a snipped question PNG at the top of a dedicated right-side expanded column WITHOUT
/// encroaching on any previously placed right-side snips/answer boxes, expands `page.margins.right`
/// accordingly, and automatically creates a large editable answer text box filling the entire
/// column directly underneath the snip down to the bottom of the page.
pub fn place_snip_right_with_answer_box(
    doc: &mut Document,
    page_index: usize,
    snip_rect: Rect,
    png_bytes: Vec<u8>,
    px_w: u32,
    px_h: u32,
) -> Option<FieldId> {
    let pg = doc.pages.get(page_index)?;
    let base_w = pg.effective_base_width();
    let base_h = pg.effective_base_height();
    let img_w = snip_rect.w.clamp(160.0, 360.0);
    let img_h = (img_w * (px_h as f32 / px_w.max(1) as f32)).clamp(36.0, base_h * 0.45);
    let col_w = img_w.max(200.0);
    let gap = 16.0_f32;
    let col_gap = 20.0_f32;
    let pad = 18.0_f32;

    // Find the rightmost edge of any existing right-side snips or right-margin fields so each
    // subsequent "Place Right" opens a brand-new column without influencing prior columns!
    let mut occupied_right: Option<f32> = None;
    for existing in &pg.placed_images {
        if existing.rect.x >= base_w - 4.0 {
            occupied_right = Some(occupied_right.map_or(existing.rect.right(), |m| m.max(existing.rect.right())));
        }
    }
    for f in &pg.fields {
        if !f.deleted && f.rect.x >= base_w - 4.0 {
            occupied_right = Some(occupied_right.map_or(f.rect.right(), |m| m.max(f.rect.right())));
        }
    }

    let dest_x = match occupied_right {
        Some(right_edge) => right_edge + col_gap,
        None => base_w + gap,
    };
    let dest_y = 16.0_f32;
    let dest_rect = Rect::new(dest_x, dest_y, img_w, img_h);

    let old_m = pg.margins;
    let mut new_m = old_m;
    let needed_right = (dest_x + col_w + pad) - base_w;
    if needed_right > new_m.right {
        new_m.right = needed_right;
    }

    // Create a large editable answer text box directly underneath the pinned question snip,
    // filling this column all the way down to the bottom of the page!
    let tb_y = dest_rect.bottom() + 10.0;
    let page_bottom = base_h + new_m.bottom;
    let tb_h = (page_bottom - 16.0 - tb_y).max(120.0);
    let tb_rect = Rect::new(dest_x, tb_y, col_w, tb_h);
    let mut answer_field = FillableField::new(
        page_index,
        tb_rect,
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    answer_field.font_hint = Some(crate::model::FontHint::new(
        crate::model::FontFamilyHint::Sans,
        11.5,
        None,
    ));
    let answer_id = answer_field.id.clone();

    let img_id = doc.alloc_id();
    let placed = crate::model::PlacedImage::new(
        format!("img_{}", img_id),
        dest_rect,
        px_w,
        px_h,
        png_bytes,
        doc.active_layer_id,
    );

    let mut batch = Vec::with_capacity(3);
    if new_m != old_m {
        batch.push(UndoAction::SetMargins {
            changes: vec![(page_index, old_m, new_m)],
        });
    }
    batch.push(UndoAction::AddPlacedImage {
        page_index,
        image: placed,
    });
    batch.push(UndoAction::AddField {
        page_index,
        field: answer_field,
    });
    doc.execute(UndoAction::Batch(batch));
    Some(answer_id)
}

/// Inserts a new expandable ~1/3-height blank note page directly below `page_index` (matching
/// the normal PDF page width), places the snipped PNG in the top-left corner, and creates an
/// editable answer text field right underneath it.
pub fn place_snip_new_page_with_answer_box(
    doc: &mut Document,
    page_index: usize,
    snip_rect: Rect,
    png_bytes: Vec<u8>,
    px_w: u32,
    px_h: u32,
    guide: PageGuide,
) -> Option<(usize, FieldId)> {
    let pg = doc.pages.get(page_index)?;
    let page_w = pg.effective_base_width();
    let normal_h = pg.effective_base_height();
    let pad = 16.0_f32;
    let max_img_w = (page_w - pad * 2.0).max(120.0);
    let img_w = snip_rect.w.clamp(80.0, max_img_w);
    let aspect = px_h as f32 / px_w.max(1) as f32;
    let img_h = (img_w * aspect).clamp(28.0, normal_h * 0.50);

    // ~1/3 of a normal PDF page height, guaranteed enough writing room under the snip & expandable!
    let page_h = (normal_h / 3.0).max(img_h + 110.0);
    let new_idx = (page_index + 1).min(doc.pages.len());
    let new_page = PageState::new_blank(page_w, page_h, guide);

    let dest_rect = Rect::new(pad, pad, img_w, img_h);
    let tb_y = dest_rect.bottom() + 10.0;
    let tb_h = (page_h - pad - tb_y).max(76.0);
    let tb_rect = Rect::new(pad, tb_y, (page_w - pad * 2.0).max(120.0), tb_h);
    let mut answer_field = FillableField::new(
        new_idx,
        tb_rect,
        FieldType::MultiLineText,
        FieldSource::Manual,
    );
    answer_field.font_hint = Some(crate::model::FontHint::new(
        crate::model::FontFamilyHint::Sans,
        11.5,
        None,
    ));
    let answer_id = answer_field.id.clone();

    let img_id = doc.alloc_id();
    let placed = crate::model::PlacedImage::new(
        format!("img_{}", img_id),
        dest_rect,
        px_w,
        px_h,
        png_bytes,
        doc.active_layer_id,
    );

    doc.execute(UndoAction::Batch(vec![
        UndoAction::InsertBlankPage {
            page_index: new_idx,
            page: new_page,
        },
        UndoAction::AddPlacedImage {
            page_index: new_idx,
            image: placed,
        },
        UndoAction::AddField {
            page_index: new_idx,
            field: answer_field,
        },
    ]));
    Some((new_idx, answer_id))
}

struct CachedPdfEntry {
    fname: String,
    low: String,
    stem_low: String,
    path: PathBuf,
}

struct SiblingPdfCache {
    dir: PathBuf,
    mtime: SystemTime,
    entries: Vec<CachedPdfEntry>,
}

/// Lists `.pdf` files in the same folder as `current_pdf` matching `query` (exact -> prefix ->
/// substring -> ordered fuzzy subsequence), sorted with best matches first.
pub fn list_sibling_pdfs(current_pdf: &std::path::Path, query: &str) -> Vec<(String, PathBuf)> {
    let Some(dir) = current_pdf.parent() else {
        return Vec::new();
    };
    let dir_mtime = dir.metadata().ok().and_then(|m| m.modified().ok());
    let cur_name = current_pdf
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let q = query.trim().to_ascii_lowercase();

    static SIBLING_CACHE: OnceLock<Mutex<Option<SiblingPdfCache>>> = OnceLock::new();
    let cache_mutex = SIBLING_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache_mutex.lock().unwrap_or_else(|e| e.into_inner());

    let use_cached = dir_mtime.is_some()
        && guard
            .as_ref()
            .is_some_and(|c| c.dir == dir && Some(c.mtime) == dir_mtime);

    let fallback_entries: Vec<CachedPdfEntry>;
    let entries_slice: &[CachedPdfEntry] = if use_cached {
        &guard.as_ref().unwrap().entries
    } else {
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut fresh = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !ext.eq_ignore_ascii_case("pdf") {
                continue;
            }
            let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if fname.starts_with('.') {
                continue;
            }
            let low = fname.to_ascii_lowercase();
            let stem_low = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            fresh.push(CachedPdfEntry {
                fname: fname.to_string(),
                low,
                stem_low,
                path,
            });
        }
        if let Some(mtime) = dir_mtime {
            *guard = Some(SiblingPdfCache {
                dir: dir.to_path_buf(),
                mtime,
                entries: fresh,
            });
            &guard.as_ref().unwrap().entries
        } else {
            fallback_entries = fresh;
            &fallback_entries
        }
    };

    let mut scored: Vec<(u8, bool, usize)> = Vec::new();
    for (idx, e) in entries_slice.iter().enumerate() {
        let tier = if q.is_empty() {
            0
        } else if e.low == q || e.stem_low == q {
            0
        } else if e.low.starts_with(&q) || e.stem_low.starts_with(&q) {
            1
        } else if e.low.contains(&q) {
            2
        } else if is_fuzzy_subseq(&q, &e.low) {
            3
        } else {
            continue;
        };
        let is_current = e.fname == cur_name;
        scored.push((tier, is_current, idx));
    }
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| entries_slice[a.2].low.cmp(&entries_slice[b.2].low))
    });
    scored
        .into_iter()
        .map(|(_, _, idx)| {
            let e = &entries_slice[idx];
            (e.fname.clone(), e.path.clone())
        })
        .collect()
}

/// Resolves a PDF argument for `:vsplit` / `:merge` with built-in folder redundancy:
/// accepts exact paths, relative paths in the current PDF's folder, or unique/best substring
/// & fuzzy matches (e.g. `:vsplit 01` automatically resolves `01_Worksheet.pdf`).
pub fn resolve_pdf_in_same_folder(current_pdf: &std::path::Path, query: &str) -> Option<PathBuf> {
    let trimmed = query.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }
    let direct = PathBuf::from(trimmed);
    if direct.is_file() {
        return Some(direct);
    }
    if let Some(dir) = current_pdf.parent() {
        let rel = dir.join(trimmed);
        if rel.is_file() {
            return Some(rel);
        }
        let rel_pdf = dir.join(format!("{trimmed}.pdf"));
        if rel_pdf.is_file() {
            return Some(rel_pdf);
        }
    }
    let matches = list_sibling_pdfs(current_pdf, trimmed);
    matches.into_iter().next().map(|(_, p)| p)
}

/// Lists supported image/SVG files in the same folder as `current_pdf` matching `query`.
pub fn list_sibling_images(current_pdf: &std::path::Path, query: &str) -> Vec<(String, PathBuf)> {
    let dir = current_pdf
        .parent()
        .filter(|d| !d.as_os_str().is_empty() && d.is_dir())
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let q = query.trim().to_ascii_lowercase();
    let mut scored: Vec<(u8, String, PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.is_file() || !is_supported_image_path(&p) {
            continue;
        }
        let Some(fname) = p.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        let low = fname.to_ascii_lowercase();
        let rank = if q.is_empty() {
            1
        } else if low == q {
            0
        } else if low.starts_with(&q) {
            1
        } else if low.contains(&q) {
            2
        } else if is_fuzzy_subseq(&q, &low) {
            3
        } else {
            continue;
        };
        scored.push((rank, fname, p));
    }
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(12)
        .map(|(_, f, p)| (f, p))
        .collect()
}

pub fn resolve_image_in_same_folder(current_pdf: &std::path::Path, query: &str) -> Option<PathBuf> {
    let trimmed = query.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }
    let direct = PathBuf::from(trimmed);
    if direct.is_file() {
        return Some(direct);
    }
    if let Some(dir) = current_pdf.parent() {
        let rel = dir.join(trimmed);
        if rel.is_file() {
            return Some(rel);
        }
    }
    list_sibling_images(current_pdf, trimmed)
        .into_iter()
        .next()
        .map(|(_, p)| p)
}

fn is_fuzzy_subseq(needle: &str, haystack: &str) -> bool {
    let mut h_chars = haystack.chars();
    for nc in needle.chars() {
        if nc.is_whitespace() {
            continue;
        }
        if !h_chars.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

pub fn margin_guide_label(g: PageGuide) -> &'static str {
    g.label()
}

fn cycle_page_guide(g: PageGuide, forward: bool) -> PageGuide {
    if forward {
        g.next_cycle()
    } else {
        g.prev_cycle()
    }
}

#[derive(Debug, Clone, Copy)]
struct MarginDragState {
    page_index: usize,
    edge: MarginEdge,
    orig_margins: MarginExpansion,
    orig_crop: PageCrop,
    orig_guide: PageGuide,
    start_pt: Point,
    is_screen_space: bool,
    pending_outward_delta: f32,
}

#[inline]
fn edge_to_u8(edge: MarginEdge) -> u8 {
    match edge {
        MarginEdge::Top => 0,
        MarginEdge::Right => 1,
        MarginEdge::Bottom => 2,
        MarginEdge::Left => 3,
    }
}

pub fn rgb_to_hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let d = max - min;
    let h = if d < 1e-5 {
        0.0
    } else if (max - rf).abs() < 1e-5 {
        60.0 * (((gf - bf) / d).rem_euclid(6.0))
    } else if (max - gf).abs() < 1e-5 {
        60.0 * (((bf - rf) / d) + 2.0)
    } else {
        60.0 * (((rf - gf) / d) + 4.0)
    };
    let s = if max < 1e-5 { 0.0 } else { d / max };
    (h.clamp(0.0, 360.0), s.clamp(0.0, 1.0), max.clamp(0.0, 1.0))
}

pub fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((g1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
        ((b1 + m) * 255.0).round().clamp(0.0, 255.0) as u8,
    )
}

// ---------------------------------------------------------------------------
// Text-Box Vim Grammar Motion & Text-Object Helpers
// ---------------------------------------------------------------------------

#[inline]
fn vim_char_class(c: char, big_word: bool) -> u8 {
    if c.is_whitespace() {
        0
    } else if big_word || c.is_alphanumeric() || c == '_' {
        1
    } else {
        2
    }
}

/// Returns `(line_start, line_end_before_newline)` for char index `idx`.
fn vim_line_bounds(chars: &[char], idx: usize) -> (usize, usize) {
    let len = chars.len();
    let p = idx.min(len);
    let mut start = p;
    while start > 0 && chars[start - 1] != '\n' {
        start -= 1;
    }
    let mut end = p;
    while end < len && chars[end] != '\n' {
        end += 1;
    }
    (start, end)
}

fn vim_first_non_blank(chars: &[char], idx: usize) -> usize {
    let (start, end) = vim_line_bounds(chars, idx);
    let mut p = start;
    while p < end && (chars[p] == ' ' || chars[p] == '\t') {
        p += 1;
    }
    p
}

fn vim_next_word_start(chars: &[char], idx: usize, big_word: bool) -> usize {
    let len = chars.len();
    if len == 0 || idx >= len {
        return len;
    }
    let mut p = idx;
    let cls = vim_char_class(chars[p], big_word);
    if cls != 0 {
        while p < len && vim_char_class(chars[p], big_word) == cls {
            p += 1;
        }
    }
    while p < len && chars[p].is_whitespace() {
        p += 1;
    }
    p
}

fn vim_prev_word_start(chars: &[char], idx: usize, big_word: bool) -> usize {
    if chars.is_empty() || idx == 0 {
        return 0;
    }
    let mut p = idx.min(chars.len());
    while p > 0 && chars[p - 1].is_whitespace() {
        p -= 1;
    }
    if p == 0 {
        return 0;
    }
    let cls = vim_char_class(chars[p - 1], big_word);
    while p > 0 && vim_char_class(chars[p - 1], big_word) == cls {
        p -= 1;
    }
    p
}

fn vim_word_end(chars: &[char], idx: usize, big_word: bool) -> usize {
    let len = chars.len();
    if len == 0 {
        return 0;
    }
    let mut p = (idx + 1).min(len);
    while p < len && chars[p].is_whitespace() {
        p += 1;
    }
    if p >= len {
        return len.saturating_sub(1);
    }
    let cls = vim_char_class(chars[p], big_word);
    while p + 1 < len && vim_char_class(chars[p + 1], big_word) == cls {
        p += 1;
    }
    p
}

fn vim_find_char_on_line(
    chars: &[char],
    idx: usize,
    kind: char,
    target: char,
    count: usize,
) -> Option<usize> {
    let (lstart, lend) = vim_line_bounds(chars, idx);
    let mut rem = count.max(1);
    match kind {
        'f' | 't' => {
            for p in (idx + 1)..lend {
                if chars[p] == target {
                    rem -= 1;
                    if rem == 0 {
                        return Some(if kind == 't' { p.saturating_sub(1) } else { p });
                    }
                }
            }
            None
        }
        'F' | 'T' => {
            for p in (lstart..idx).rev() {
                if chars[p] == target {
                    rem -= 1;
                    if rem == 0 {
                        return Some(if kind == 'T' { (p + 1).min(lend) } else { p });
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn vim_matching_bracket(chars: &[char], idx: usize) -> Option<usize> {
    if chars.is_empty() {
        return None;
    }
    let (_, lend) = vim_line_bounds(chars, idx);
    let mut start = idx.min(chars.len() - 1);
    let is_delim = |c: char| matches!(c, '(' | ')' | '[' | ']' | '{' | '}');
    if !is_delim(chars[start]) {
        // Vim `%` scans forward on current line for the first bracket
        let mut found = None;
        for p in start..lend {
            if is_delim(chars[p]) {
                found = Some(p);
                break;
            }
        }
        start = found?;
    }
    let (open, close, forward) = match chars[start] {
        '(' => ('(', ')', true),
        '[' => ('[', ']', true),
        '{' => ('{', '}', true),
        ')' => ('(', ')', false),
        ']' => ('[', ']', false),
        '}' => ('{', '}', false),
        _ => return None,
    };
    let mut depth = 0i32;
    if forward {
        for p in start..chars.len() {
            if chars[p] == open {
                depth += 1;
            } else if chars[p] == close {
                depth -= 1;
                if depth == 0 {
                    return Some(p);
                }
            }
        }
    } else {
        for p in (0..=start).rev() {
            if chars[p] == close {
                depth += 1;
            } else if chars[p] == open {
                depth -= 1;
                if depth == 0 {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn vim_paragraph_motion(chars: &[char], idx: usize, forward: bool) -> usize {
    let len = chars.len();
    if len == 0 {
        return 0;
    }
    if forward {
        let mut p = idx.min(len - 1);
        while p + 1 < len {
            if chars[p] == '\n' && chars[p + 1] == '\n' {
                return (p + 1).min(len - 1);
            }
            p += 1;
        }
        len - 1
    } else {
        let mut p = idx.min(len - 1);
        while p > 1 {
            p -= 1;
            if chars[p] == '\n' && chars[p - 1] == '\n' {
                return p;
            }
        }
        0
    }
}

fn vim_line_start_by_index(chars: &[char], line_no: usize) -> usize {
    if line_no == 0 {
        return 0;
    }
    let mut cur_line = 0usize;
    for (i, &c) in chars.iter().enumerate() {
        if c == '\n' {
            cur_line += 1;
            if cur_line == line_no {
                return (i + 1).min(chars.len());
            }
        }
    }
    vim_line_bounds(chars, chars.len().saturating_sub(1)).0
}

fn vim_linewise_range(chars: &[char], a: usize, b: usize) -> (usize, usize) {
    let (lo_i, hi_i) = if a <= b { (a, b) } else { (b, a) };
    let (lo, _) = vim_line_bounds(chars, lo_i);
    let (_, hi_end) = vim_line_bounds(chars, hi_i);
    let hi = if hi_end < chars.len() && chars[hi_end] == '\n' {
        hi_end + 1
    } else {
        hi_end
    };
    (lo, hi)
}

fn vim_count_lines_range(chars: &[char], cur: usize, count: usize) -> (usize, usize) {
    let (lo, mut hi) = vim_line_bounds(chars, cur);
    let mut lines_left = count.max(1);
    loop {
        if hi < chars.len() && chars[hi] == '\n' {
            hi += 1;
        }
        lines_left -= 1;
        if lines_left == 0 || hi >= chars.len() {
            break;
        }
        while hi < chars.len() && chars[hi] != '\n' {
            hi += 1;
        }
    }
    (lo, hi)
}

fn vim_text_object_range(
    chars: &[char],
    cur: usize,
    around: bool,
    obj: char,
) -> Option<(usize, usize)> {
    let len = chars.len();
    if len == 0 {
        return None;
    }
    let cur = cur.min(len - 1);
    match obj {
        'w' | 'W' => {
            let big = obj == 'W';
            let cls = vim_char_class(chars[cur], big);
            let mut lo = cur;
            while lo > 0 && vim_char_class(chars[lo - 1], big) == cls {
                lo -= 1;
            }
            let mut hi = cur + 1;
            while hi < len && vim_char_class(chars[hi], big) == cls {
                hi += 1;
            }
            if around && cls != 0 {
                let mut hi2 = hi;
                while hi2 < len && (chars[hi2] == ' ' || chars[hi2] == '\t') {
                    hi2 += 1;
                }
                if hi2 > hi {
                    hi = hi2;
                } else {
                    while lo > 0 && (chars[lo - 1] == ' ' || chars[lo - 1] == '\t') {
                        lo -= 1;
                    }
                }
            }
            Some((lo, hi))
        }
        '"' | '\'' | '`' => {
            let (lstart, lend) = vim_line_bounds(chars, cur);
            let quotes: Vec<usize> = (lstart..lend).filter(|&i| chars[i] == obj).collect();
            for pair in quotes.chunks_exact(2) {
                if cur <= pair[1] {
                    let (lo, hi) = if around {
                        (pair[0], pair[1] + 1)
                    } else {
                        (pair[0] + 1, pair[1])
                    };
                    return Some((lo, hi));
                }
            }
            None
        }
        '(' | ')' | 'b' | '[' | ']' | '{' | '}' | 'B' | '<' | '>' => {
            let (open, close) = match obj {
                '(' | ')' | 'b' => ('(', ')'),
                '[' | ']' => ('[', ']'),
                '{' | '}' | 'B' => ('{', '}'),
                _ => ('<', '>'),
            };
            // Search backward for unmatched `open`
            let mut depth = 0i32;
            let mut open_idx = None;
            for p in (0..=cur).rev() {
                if chars[p] == close && p != cur {
                    depth += 1;
                } else if chars[p] == open {
                    if depth == 0 {
                        open_idx = Some(p);
                        break;
                    }
                    depth -= 1;
                }
            }
            let oi = open_idx?;
            let mut d2 = 0i32;
            for p in oi..len {
                if chars[p] == open {
                    d2 += 1;
                } else if chars[p] == close {
                    d2 -= 1;
                    if d2 == 0 {
                        return Some(if around { (oi, p + 1) } else { (oi + 1, p) });
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn vim_operator_motion_range(
    chars: &[char],
    cur: usize,
    key: KeyInput,
    count: usize,
    is_change: bool,
    last_find: Option<(char, char)>,
) -> Option<(usize, usize, bool)> {
    let len = chars.len();
    let max_idx = len.saturating_sub(1);
    match key {
        KeyInput::Char('h') | KeyInput::Left => {
            let (lstart, _) = vim_line_bounds(chars, cur);
            Some((cur.saturating_sub(count).max(lstart), cur, false))
        }
        KeyInput::Char('l') | KeyInput::Right => {
            let (_, lend) = vim_line_bounds(chars, cur);
            Some((cur, (cur + count).min(lend), false))
        }
        KeyInput::Char('j') | KeyInput::Down => {
            let (lo, hi) = vim_count_lines_range(chars, cur, count + 1);
            Some((lo, hi, true))
        }
        KeyInput::Char('k') | KeyInput::Up => {
            let mut pos = cur;
            let s: String = chars.iter().collect();
            for _ in 0..count {
                pos = move_cursor_vertical_line(&s, pos, -1);
            }
            let (lo, hi) = vim_linewise_range(chars, pos, cur);
            Some((lo, hi, true))
        }
        KeyInput::Char('w') | KeyInput::Char('W') => {
            let big = key == KeyInput::Char('W');
            let mut pos = cur;
            if is_change && count == 1 && cur < len && !chars[cur].is_whitespace() {
                // Classic Vim `cw` acts like `ce` (preserves trailing whitespace)!
                let end = vim_word_end(chars, cur, big);
                return Some((cur, (end + 1).min(len), false));
            }
            for _ in 0..count {
                pos = vim_next_word_start(chars, pos, big);
            }
            Some((cur, pos.min(len), false))
        }
        KeyInput::Char('b') | KeyInput::Char('B') => {
            let big = key == KeyInput::Char('B');
            let mut pos = cur;
            for _ in 0..count {
                pos = vim_prev_word_start(chars, pos, big);
            }
            Some((pos, cur, false))
        }
        KeyInput::Char('e') | KeyInput::Char('E') => {
            let big = key == KeyInput::Char('E');
            let mut pos = cur;
            for _ in 0..count {
                pos = vim_word_end(chars, pos, big);
            }
            Some((cur, (pos + 1).min(len), false))
        }
        KeyInput::Char('0') | KeyInput::Home => {
            let (lstart, _) = vim_line_bounds(chars, cur);
            Some((lstart, cur, false))
        }
        KeyInput::Char('^') => {
            let pos = vim_first_non_blank(chars, cur);
            if pos <= cur {
                Some((pos, cur, false))
            } else {
                Some((cur, pos, false))
            }
        }
        KeyInput::Char('$') | KeyInput::End => {
            let (_, lend) = vim_line_bounds(chars, cur);
            Some((cur, lend, false))
        }
        KeyInput::Char('G') => {
            let (lo, hi) = vim_linewise_range(chars, cur, max_idx);
            Some((lo, hi, true))
        }
        KeyInput::Char('%') => {
            let dest = vim_matching_bracket(chars, cur)?;
            if dest >= cur {
                Some((cur, (dest + 1).min(len), false))
            } else {
                Some((dest, (cur + 1).min(len), false))
            }
        }
        KeyInput::Char('{') => {
            let mut pos = cur;
            for _ in 0..count {
                pos = vim_paragraph_motion(chars, pos, false);
            }
            Some((pos, cur, false))
        }
        KeyInput::Char('}') => {
            let mut pos = cur;
            for _ in 0..count {
                pos = vim_paragraph_motion(chars, pos, true);
            }
            Some((cur, (pos + 1).min(len), false))
        }
        KeyInput::Char(';') | KeyInput::Char(',') => {
            let (kind, target) = last_find?;
            let eff = if key == KeyInput::Char(',') {
                match kind {
                    'f' => 'F',
                    'F' => 'f',
                    't' => 'T',
                    _ => 't',
                }
            } else {
                kind
            };
            let dest = vim_find_char_on_line(chars, cur, eff, target, count)?;
            if dest >= cur {
                Some((cur, (dest + 1).min(len), false))
            } else {
                Some((dest, cur, false))
            }
        }
        _ => None,
    }
}
