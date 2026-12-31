use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::Path;

use tiny_skia::{
    BlendMode, Color, FillRule, FilterQuality, LineCap, LineJoin, Paint, Path as SkiaPath,
    PathBuilder, Pixmap, PixmapPaint, PixmapRef, Rect as SkiaRect, Shader, Stroke as SkiaStroke,
    StrokeDash, Transform,
};

use crate::app::recent::{FolderSearchHit, QuickSwitcherFileItem};
use crate::app::signatures::SavedSignature;
use crate::app::stamps::StampIcon;
use crate::app::{
    image_crop_handle_rects, selection_handle_rects, LaserTrail, QuickSwitcherTab, SelectMode,
    SelectionHandle,
};
use crate::engine::diff::{DiffChangeKind, DiffViewMode, PageTextDiff, VisualPageDiff};
use crate::engine::grammar::{check_text, CheckLanguage, IssueKind};
use crate::model::{
    eval_pressure_curve, Document, FieldId, FieldType, FillableField, FontFamilyHint,
    GeometryToolKind, GeometryToolState, PageGuide, PageKind, PageState, Point, ProposalKind,
    QuickShapeTool, Rect, Shape, ShapeKind, Stroke, StrokePoint, StrokeStyle, StrokeTool,
    PRESSURE_CURVE_LINEAR, PT_PER_MM,
};
use crate::render::math::draw_latex_field_rendered_styled;
use crate::render::text::{
    draw_styled_char_rgba, draw_text_rgba, fit_font_size, measure_styled_char_width,
    measure_text_width, wrap_lines, FontAtlas,
};
use crate::render::theme::{contrast_text, mix_rgb, with_alpha, Theme};

/// Height of the bottom statusline / command bar in logical pixels.
pub const STATUSLINE_HEIGHT: f32 = 26.0;

/// Vertical gap between consecutive pages in continuous multi-page layout (PDF points).
pub const PAGE_GAP_PT: f32 = 38.0;

/// Top (and bottom) padding around the continuous document stack (PDF points).
pub const PAGE_TOP_PAD_PT: f32 = 24.0;

/// Preset ink colors displayed in the floating Pen mode palette.
pub const PEN_PALETTE_COLORS: [[u8; 4]; 6] = [
    [22, 24, 28, 255],    // Ink Black
    [28, 113, 216, 255],  // Blue
    [224, 27, 36, 255],   // Red
    [38, 162, 105, 255],  // Green
    [230, 97, 0, 255],    // Orange
    [145, 65, 172, 255],  // Purple
];

/// Preset base widths (in PDF points) displayed in the floating Pen mode palette.
pub const PEN_PALETTE_WIDTHS: [f32; 5] = [1.0, 1.8, 2.8, 4.5, 7.0];

/// Damaged pixel rectangle returned by `Canvas::render_frame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DamageRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl DamageRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn empty() -> Self {
        Self {
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        }
    }

    pub const fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            w: width as i32,
            h: height as i32,
        }
    }

    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn union(&self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return *self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = (self.x + self.w).max(other.x + other.w);
        let y1 = (self.y + self.h).max(other.y + other.h);
        Self {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderMode {
    Normal,
    Navigate,
    Insert,
    Pen,
    Visual,
    Command,
}

impl RenderMode {
    pub const fn label(self) -> &'static str {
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
    pub const fn tooltip(self) -> &'static str {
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

/// Hit-testable action attached to each button inside the foldable/resizable left Pen toolbar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PaletteHit {
    Tool(PenToolKind),
    ColorIndex(usize),
    Width(f32),
    WidthSlider,
    ToggleFold,
    OpenColorPicker,
    OpenStamps,
    MoveHandle,
    ResizeHandle,
    ResizeBottomHandle,
    Close,
}

/// Action offered in the floating quick-action bar above a text selection, ink selection, or hovered field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickActionKind {
    Copy,
    Cut,
    Paste,
    Highlight,
    AskAi,
    ToText,
    ToMath,
    Calculate,
    Solve,
    Plot,
    PlotZoomOut,
    PlotZoomIn,
    HidePlot,
    RevertInk,
    SaveStamp,
    FontDropdown,
    FontSizeDec,
    FontSizeInc,
    FormatBold,
    FormatItalic,
    FormatUnderline,
    FormatStrike,
    TextColor(usize),
    ImageOpacityDec,
    ImageOpacityLabel,
    ImageOpacityInc,
    ImageCropToggle,
    ImageCropReset,
    ImageDelete,
}

impl QuickActionKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Copy => "Copy",
            Self::Cut => "Cut",
            Self::Paste => "Paste",
            Self::Highlight => "Highlight",
            Self::AskAi => "Ask AI",
            Self::ToText => "To Text",
            Self::ToMath => "To Math",
            Self::Calculate => "= Calculate",
            Self::Solve => "= Solve",
            Self::Plot => "= Plot",
            Self::PlotZoomOut => "Zoom -",
            Self::PlotZoomIn => "Zoom +",
            Self::HidePlot => "Hide Plot",
            Self::RevertInk => "Revert Ink",
            Self::SaveStamp => "+Stamp",
            Self::FontDropdown => "Font v",
            Self::FontSizeDec => "A-",
            Self::FontSizeInc => "A+",
            Self::FormatBold => "B",
            Self::FormatItalic => "I",
            Self::FormatUnderline => "U",
            Self::FormatStrike => "S",
            Self::TextColor(_) => "",
            Self::ImageOpacityDec => "-",
            Self::ImageOpacityLabel => "100%",
            Self::ImageOpacityInc => "+",
            Self::ImageCropToggle => "Crop",
            Self::ImageCropReset => "Reset Crop",
            Self::ImageDelete => "Delete",
        }
    }

    pub const fn is_format_action(self) -> bool {
        matches!(
            self,
            Self::FontDropdown
                | Self::FontSizeDec
                | Self::FontSizeInc
                | Self::FormatBold
                | Self::FormatItalic
                | Self::FormatUnderline
                | Self::FormatStrike
        )
    }

    pub const fn is_color_action(self) -> bool {
        matches!(self, Self::TextColor(_))
    }
}

/// Clickable button actions on the Right-Side Action Bar (for casual/non-Vim users and quick access).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RightBarAction {
    Save,
    Undo,
    Redo,
    Search,
    Toc,
    Snip,
    Pages,
    Stamps,
    Split,
    InvertPaper,
    Rotate,
    Revert,
    Settings,
    Help,
}

impl RightBarAction {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Save => "Save",
            Self::Undo => "Undo",
            Self::Redo => "Redo",
            Self::Search => "Find",
            Self::Toc => "TOC",
            Self::Snip => "Snip",
            Self::Pages => "Pages",
            Self::Stamps => "Stamp",
            Self::Split => "Split",
            Self::InvertPaper => "Dark",
            Self::Rotate => "Rot90",
            Self::Revert => "Revrt",
            Self::Settings => "Set",
            Self::Help => "Help",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RightBarHitRect {
    pub rect: Rect,
    pub action: RightBarAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OutlineDisplayEntry {
    pub title: String,
    pub page_index: usize,
    pub depth: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TocHit {
    OutlinePage(usize),
    MarkPage(usize),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TocHitRect {
    pub rect: Rect,
    pub action: TocHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageOrgHit {
    Jump(usize),
    RotateCcw(usize),
    RotateCw(usize),
    InsertAfter(usize),
    Delete(usize),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageOrgHitRect {
    pub rect: Rect,
    pub action: PageOrgHit,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StampDisplayItem {
    pub name: String,
    pub icon: StampIcon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftRailAction {
    Tool(PenToolKind),
    Save,
    Undo,
    Redo,
    Find,
    Split,
    InvertPaper,
    Rotate,
    Layers,
    Revert,
    Settings,
    Help,
    ToggleFold,
}

impl LeftRailAction {
    pub const fn tooltip(self) -> &'static str {
        match self {
            Self::Tool(t) => t.tooltip(),
            Self::Save => "Save PDF [Ctrl+S]",
            Self::Undo => "Undo [Ctrl+Z]",
            Self::Redo => "Redo [Ctrl+Y]",
            Self::Find => "Find in OCR & Fields [Ctrl+F]",
            Self::Split => "Split Pane [Ctrl+W v]",
            Self::InvertPaper => "Dark Paper Invert [I]",
            Self::Rotate => "Rotate Page +90 deg",
            Self::Layers => "Annotation Layers (:layers)",
            Self::Revert => "Revert Changes (:revert)",
            Self::Settings => "Settings (:settings)",
            Self::Help => "Help & Keybindings [?]",
            Self::ToggleFold => "Collapse / Expand Left Rail [\\]",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LeftRailHitRect {
    pub rect: Rect,
    pub action: LeftRailAction,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RightInspectorHit {
    ToggleFold,
    TogglePopOut,
    CloseApp,
    ResizeLeftEdge,
    ResizeCorner,
    SectionSplitter(usize),
    Shape(QuickShapeTool),
    ToggleShapeFill,
    GeometryTool(GeometryToolKind),
    GeometryHide,
    ColorIndex(usize),
    OpenColorPicker,
    Width(f32),
    WidthSlider,
    StrokeStyle(StrokeStyle),
    SelectMode(SelectMode),
    SelectFlipH,
    SelectFlipV,
    SelectDuplicate,
    FontDropdownToggle,
    FormatBold,
    FormatItalic,
    FormatUnderline,
    FormatStrikethrough,
    FontSizeDec,
    FontSizeInc,
    StampPick(usize),
    StampAdd,
    SignatureOpen,
    StampEdit(usize),
    StampDelete(usize),
    PageJump(usize),
    PageRotateCcw(usize),
    PageRotateCw(usize),
    PageInsertAfter(usize),
    PageDelete(usize),
    BookmarkAdd,
    BookmarkJump(usize),
    BookmarkEdit(usize),
    BookmarkDelete(usize),
    TocPage(usize),
    MarkPage(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseConfirmHit {
    SavePdf,
    SaveDraft,
    DontSave,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CloseConfirmHitRect {
    pub rect: Rect,
    pub action: CloseConfirmHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookmarkEditorHit {
    Save,
    Delete,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BookmarkEditorHitRect {
    pub rect: Rect,
    pub action: BookmarkEditorHit,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RightInspectorHitRect {
    pub rect: Rect,
    pub action: RightInspectorHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontDropdownHit {
    PickFamily(usize),
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FontDropdownHitRect {
    pub rect: Rect,
    pub action: FontDropdownHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampEditorHit {
    Icon(StampIcon),
    Save,
    Delete,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StampEditorHitRect {
    pub rect: Rect,
    pub action: StampEditorHit,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SearchHitDisplay {
    pub page_index: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindBarHit {
    Prev,
    Next,
    Close,
    Result(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FindBarHitRect {
    pub rect: Rect,
    pub action: FindBarHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampHit {
    Pick(usize),
    SaveCurrent,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StampHitRect {
    pub rect: Rect,
    pub action: StampHit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnipMenuHit {
    CopyPng,
    PlaceRight,
    NewPageWith,
    AskAi,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnipMenuHitRect {
    pub rect: Rect,
    pub action: SnipMenuHit,
}

/// Display entry for a Waybar-style open document tab/buffer in the bottom statusline.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DocTabDisplay {
    pub index: usize,
    pub title: String,
    pub active: bool,
    pub dirty: bool,
}

/// Clickable logical screen-space rectangle for one document tab in the bottom statusline.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StatusTabHitRect {
    pub rect: Rect,
    pub tab_index: usize,
}

/// Optional extended UI & document rendering state (defaults cleanly for headless/unit tests).
#[derive(Debug, Clone)]
pub struct RenderExtras<'a> {
    pub invert_paper: bool,
    pub show_right_bar: bool,
    pub vim_mode: bool,
    pub toc_open: bool,
    pub toc_scroll: usize,
    pub outline: &'a [OutlineDisplayEntry],
    pub marks: &'a [(char, usize)],
    pub pages_open: bool,
    pub pages_selected: usize,
    pub pages_scroll: usize,
    pub stamps_open: bool,
    pub stamps_selected: usize,
    pub stamps: &'a [StampDisplayItem],
    pub active_stamp_name: Option<&'a str>,
    pub stamp_editor_open: bool,
    pub stamp_editor_is_edit: bool,
    pub stamp_editor_name: &'a str,
    pub stamp_editor_icon: StampIcon,
    pub snip_draft_rect: Option<Rect>,
    pub pending_snip: Option<(usize, Rect)>,
    pub draft_field_rect: Option<Rect>,
    pub check_language: CheckLanguage,
    pub split_active: bool,
    pub is_active_pane: bool,
    /// True ONLY when a Wacom stylus (`zwp_tablet_tool_v2`) is active; false for mouse/trackpad (uses real OS cursor!).
    pub using_stylus: bool,
    /// Hide chrome on secondary split pane so Left Rail sits on far left & Right Inspector sits on far right!
    pub show_left_rail: bool,
    pub right_panel_folded: bool,
    pub right_panel_width: f32,
    pub right_panel_popped_out: bool,
    pub right_panel_float_size: (f32, f32),
    pub right_section_weights: [f32; 7],
    /// Active text formatting state shown in the Right Inspector `TEXT` section & selection popup.
    pub active_text_family: &'a str,
    pub active_text_size_pt: f32,
    pub active_text_bold: bool,
    pub active_text_italic: bool,
    pub active_text_underline: bool,
    pub active_text_strikethrough: bool,
    /// Native installed font family popdown overlay state.
    pub font_dropdown_open: bool,
    pub font_dropdown_anchor: Option<Rect>,
    pub font_dropdown_families: &'a [String],
    pub font_dropdown_scroll: usize,
    /// Top floating Find bar state (`Ctrl+F` / Find icon / `/`).
    pub search_bar_open: bool,
    pub search_query: &'a str,
    pub search_results: &'a [SearchHitDisplay],
    pub search_selected: usize,
    /// True document-wide match count (not truncated to the Find bar preview rows).
    pub search_total_hits: usize,
    /// 0-based global index of the currently active match across the document.
    pub search_active_index: usize,
    /// Exact character-level search match highlights across visible pages: `(page_index, rect, is_active)`.
    pub search_page_matches: &'a [(usize, Rect, bool)],
    /// Close-application save confirmation modal state.
    pub close_confirm_open: bool,
    pub close_confirm_selected: usize,
    /// Non-Vim Bookmark rename / editor modal state.
    pub bookmark_editor_open: bool,
    pub bookmark_editor_name: &'a str,
    /// Whether the docked Right Inspector (Photoshop layout) is active instead of the legacy floating bar.
    pub use_docked_chrome: bool,
    /// True when focused inside a text box in Text-Box Normal mode (shows block caret + `TEXT NORMAL` badge).
    pub text_box_normal: bool,
    /// Pending Vim operator/count/motion chord (e.g. `2d`, `ci`, `3`) shown in the statusline.
    pub pending_vim_cmd: &'a str,
    /// Pending inter-page gap note insertion (user clicked gap after page `i`; typing creates a new note page).
    pub pending_gap_insert_after: Option<usize>,
    /// Inter-page gap currently hovered by the pointer (`Some(after_page_idx)`).
    pub hovered_gap_after: Option<usize>,
    /// Persistent background save status shown on the left of the bottom statusline (`""`, `"Saving..."`, `"Saved"`).
    pub save_status: &'a str,
    /// Open document tabs / buffers rendered in Waybar workspace style on the bottom statusline.
    pub doc_tabs: &'a [DocTabDisplay],
    /// Interactive PDF hyperlink currently hovered (`(page_index, link_index)`).
    pub hovered_link: Option<(usize, usize)>,
    /// Active selection mode (`Rect` or freeform `Lasso`) when `Select` tool is active.
    pub select_mode: SelectMode,
    /// Page-space polygon vertices of an active freeform lasso drag.
    pub lasso_points: &'a [Point],
    /// Union bounding box of currently selected strokes/shapes (renders transform handles when `Some`).
    pub selected_objects_bbox: Option<Rect>,
    /// Active rotation angle in degrees when dragging the rotation knob.
    pub active_transform_angle_deg: Option<f32>,
    /// Active stroke style (`Solid`, `Dashed`, `Dotted`, `Calligraphy`).
    pub active_stroke_style: StrokeStyle,
    /// Whether shape fill toggle is enabled in Right Inspector.
    pub shape_filled: bool,
    /// Interactive Pressure Curve modal popup state.
    pub pressure_curve_open: bool,
    pub pressure_curve: [f32; 4],
    /// Interactive editor-only Geometry Tool overlay (Ruler / Set Square / Protractor).
    pub geometry_tool: Option<GeometryToolState>,
    /// Live measurement readout shown while snapping a stroke along a Geometry Tool edge/arc.
    pub geometry_snap_readout: Option<&'a str>,
    /// Ephemeral Laser Pointer trails (never saved or exported).
    pub laser_trails: &'a [LaserTrail],
    pub laser_fade_alpha: f32,
    /// Smart size-aware multi-page spread layout toggle (`AppConfig::smart_spread`).
    pub smart_spread: bool,
    /// Pending outward drag preview on an already-cropped edge: `(page_index, edge_code, delta_pt)`.
    pub pending_crop_outward_preview: Option<(usize, u8, f32)>,
    /// Open inline choice popover after releasing an outward drag on a cropped edge:
    /// `(page_index, edge_code, delta_pt)`.
    pub crop_choice_popover: Option<(usize, u8, f32)>,
    /// Hovered page row in the Right Inspector `PAGES` section: `(page_index, row_rect_logical)`.
    pub hovered_inspector_page: Option<(usize, Rect)>,
    /// Multi-Layer Annotations floating panel open state & optional inline rename state.
    pub layers_panel_open: bool,
    pub renaming_layer_id: Option<u32>,
    pub renaming_layer_text: &'a str,
    /// Placed image selection state (#12): crop mode & opacity % label for Quick Actions.
    pub image_crop_mode: bool,
    pub selected_image_opacity_pct: u8,
    /// Fuzzy Recent-Files Switcher & Cross-Document Folder Search modal (#15).
    pub quick_switcher_open: bool,
    pub quick_switcher_tab: QuickSwitcherTab,
    pub quick_switcher_query: &'a str,
    pub quick_switcher_selected: usize,
    pub quick_switcher_scroll: usize,
    pub quick_switcher_files: &'a [QuickSwitcherFileItem],
    pub folder_search_hits: &'a [FolderSearchHit],
    pub folder_search_in_progress: bool,
    /// Vector Signing Pad modal & saved signatures library (#20).
    pub signature_pad_open: bool,
    pub signature_pad_strokes: &'a [Stroke],
    pub signature_pad_active_stroke: Option<&'a Stroke>,
    pub signature_pad_color: [u8; 4],
    pub signature_pad_name: &'a str,
    pub saved_signatures: &'a [SavedSignature],
}

impl Default for RenderExtras<'_> {
    fn default() -> Self {
        Self {
            invert_paper: false,
            show_right_bar: false,
            vim_mode: true,
            toc_open: false,
            toc_scroll: 0,
            outline: &[],
            marks: &[],
            pages_open: false,
            pages_selected: 0,
            pages_scroll: 0,
            stamps_open: false,
            stamps_selected: 0,
            stamps: &[],
            active_stamp_name: None,
            stamp_editor_open: false,
            stamp_editor_is_edit: false,
            stamp_editor_name: "",
            stamp_editor_icon: StampIcon::Star,
            snip_draft_rect: None,
            pending_snip: None,
            draft_field_rect: None,
            check_language: CheckLanguage::Off,
            split_active: false,
            is_active_pane: true,
            using_stylus: false,
            show_left_rail: true,
            right_panel_folded: false,
            right_panel_width: 228.0,
            right_panel_popped_out: false,
            right_panel_float_size: (248.0, 560.0),
            right_section_weights: [0.10, 0.26, 0.08, 0.12, 0.12, 0.16, 0.16],
            active_text_family: "Sans",
            active_text_size_pt: 12.0,
            active_text_bold: false,
            active_text_italic: false,
            active_text_underline: false,
            active_text_strikethrough: false,
            font_dropdown_open: false,
            font_dropdown_anchor: None,
            font_dropdown_families: &[],
            font_dropdown_scroll: 0,
            search_bar_open: false,
            search_query: "",
            search_results: &[],
            search_selected: 0,
            search_total_hits: 0,
            search_active_index: 0,
            search_page_matches: &[],
            close_confirm_open: false,
            close_confirm_selected: 0,
            bookmark_editor_open: false,
            bookmark_editor_name: "",
            use_docked_chrome: false,
            text_box_normal: false,
            pending_vim_cmd: "",
            pending_gap_insert_after: None,
            hovered_gap_after: None,
            save_status: "",
            doc_tabs: &[],
            hovered_link: None,
            select_mode: SelectMode::Rect,
            lasso_points: &[],
            selected_objects_bbox: None,
            active_transform_angle_deg: None,
            active_stroke_style: StrokeStyle::Solid,
            shape_filled: false,
            pressure_curve_open: false,
            pressure_curve: PRESSURE_CURVE_LINEAR,
            geometry_tool: None,
            geometry_snap_readout: None,
            laser_trails: &[],
            laser_fade_alpha: 1.0,
            smart_spread: false,
            pending_crop_outward_preview: None,
            crop_choice_popover: None,
            hovered_inspector_page: None,
            layers_panel_open: false,
            renaming_layer_id: None,
            renaming_layer_text: "",
            image_crop_mode: false,
            selected_image_opacity_pct: 100,
            quick_switcher_open: false,
            quick_switcher_tab: QuickSwitcherTab::Files,
            quick_switcher_query: "",
            quick_switcher_selected: 0,
            quick_switcher_scroll: 0,
            quick_switcher_files: &[],
            folder_search_hits: &[],
            folder_search_in_progress: false,
            signature_pad_open: false,
            signature_pad_strokes: &[],
            signature_pad_active_stroke: None,
            signature_pad_color: [20, 22, 26, 255],
            signature_pad_name: "",
            saved_signatures: &[],
        }
    }
}

/// Interactive hit actions inside the Pressure Curve modal popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureCurveHit {
    Graph,
    ControlPoint(usize),
    PresetSoft,
    PresetLinear,
    PresetFirm,
    Done,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressureCurveHitRect {
    pub rect: Rect,
    pub action: PressureCurveHit,
}

/// Logical screen-space hit rect for one button inside the floating quick-action bar.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuickActionHitRect {
    pub rect: Rect,
    pub action: QuickActionKind,
}

/// Hit-testable action inside the inline HSV Color Picker popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorPickerHit {
    SvSquare,
    HueBar,
    Apply,
    Close,
}

/// Logical screen-space rectangle and corresponding action inside the inline HSV Color Picker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorPickerHitRect {
    pub rect: Rect,
    pub action: ColorPickerHit,
}

/// Logical screen-space rectangle and guide choice in the inline margin-drag guide strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MarginGuideHitRect {
    pub rect: Rect,
    pub guide: PageGuide,
}

/// Screen-space rectangle and corresponding action for a button in the floating Pen palette.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaletteButtonRect {
    pub rect: Rect,
    pub action: PaletteHit,
}

/// One row displayed in the interactive `:settings` modal overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsDisplayRow {
    pub label: String,
    pub value: String,
    pub hint: String,
}

/// Hit-testable action inside the `:settings` modal overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsHitAction {
    Row(usize),
    Save,
    Close,
}

/// Logical screen-space rectangle and corresponding action in the `:settings` modal overlay.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SettingsHitRect {
    pub rect: Rect,
    pub action: SettingsHitAction,
}

/// One entry displayed in the `:` command auto-suggestion popup.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CommandSuggestion {
    pub name: String,
    pub usage: String,
    pub description: String,
}

/// Hit-testable action inside the `:` command auto-suggestion popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandSuggestHit {
    Item(usize),
}

/// Logical screen-space rectangle and corresponding action in the `:` command auto-suggestion popup.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CommandSuggestHitRect {
    pub rect: Rect,
    pub action: CommandSuggestHit,
}

/// One line displayed in the scrollable `:help` modal overlay.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HelpDisplayLine {
    pub is_heading: bool,
    pub keys: String,
    pub description: String,
}

/// Hit-testable action inside the inline cropped-edge Restore-vs-Expand choice popover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropChoiceHit {
    RestorePdf,
    ExpandGuide(PageGuide),
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropChoiceHitRect {
    pub rect: Rect,
    pub action: CropChoiceHit,
}

/// Hit-testable action inside the floating `LAYERS` panel anchored beside the Left Tool Rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayersPanelHit {
    SelectLayer(u32),
    ToggleVisible(u32),
    ToggleLocked(u32),
    ToggleExport(u32),
    RenameLayer(u32),
    DeleteLayer(u32),
    AddLayer,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayersPanelHitRect {
    pub rect: Rect,
    pub action: LayersPanelHit,
}

/// Hit-testable action inside the empty-launch Welcome Launcher screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WelcomeHit {
    OpenPdfCard,
    CreateNoteCard,
    RecentPdf(usize),
    BackHome,
    DirUp,
    DirEntry(usize),
    NoteGuide(PageGuide),
    NoteSize(crate::storage::NotebookPageSize),
    NoteCreateConfirm,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WelcomeHitRect {
    pub rect: Rect,
    pub action: WelcomeHit,
}

/// Logical document-space placement rectangle of one page (used by Smart Multi-Page Spread layout).
/// `x` is centered around `0.0` (so `screen_x = vp.width * 0.5 + layout.x * s + vp.pan_x`);
/// `y` is measured downward from document top (`>= PAGE_TOP_PAD_PT`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageLayoutRect {
    pub page_index: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

const SPREAD_COL_GAP_PT: f32 = 24.0;
const SPREAD_SUB_GAP_PT: f32 = 16.0;

/// Computes the smart size-aware 2D page layout in document points (`O(P)`).
///
/// - Determines the document's reference ("default") page size `(ref_w, ref_h)` from the median
///   standard non-dynamic page dimensions (defaulting to `595 × 842 pt`).
/// - Standard pages sit cleanly side-by-side (`[P1] [P2]`).
/// - Smaller/compact pages (e.g., ~1/3-height Snip pages or dynamic note cards) stack vertically
///   within a half-column beside a full-height page up to `~ref_h`, while narrow pages
///   (`w <= 0.65 * ref_w`) pack multiple cards horizontally across one spread row.
/// - Extra-wide landscape or heavily margin-expanded pages (`w > 1.35 * ref_w`) get their own
///   centered full row so neighbors never overlap.
pub fn compute_smart_spread_layout(doc: &Document) -> Vec<PageLayoutRect> {
    let n = doc.pages.len();
    if n == 0 {
        return Vec::new();
    }

    // 1. Compute reference default page size (median of standard non-dynamic pages).
    let max_h = doc
        .pages
        .iter()
        .map(|p| p.effective_base_height())
        .fold(0.0_f32, f32::max);
    let mut std_ws: Vec<f32> = Vec::with_capacity(n);
    let mut std_hs: Vec<f32> = Vec::with_capacity(n);
    for p in &doc.pages {
        if !p.is_dynamic_note && p.effective_base_height() >= max_h * 0.55 {
            std_ws.push(p.effective_base_width());
            std_hs.push(p.effective_base_height());
        }
    }
    if std_ws.is_empty() {
        for p in &doc.pages {
            std_ws.push(p.total_width());
            std_hs.push(p.total_height());
        }
    }
    std_ws.sort_by(f32::total_cmp);
    std_hs.sort_by(f32::total_cmp);
    let ref_w = std_ws
        .get(std_ws.len() / 2)
        .copied()
        .unwrap_or(595.0)
        .max(144.0);
    let ref_h = std_hs
        .get(std_hs.len() / 2)
        .copied()
        .unwrap_or(842.0)
        .max(144.0);

    let row_target_w = ref_w * 2.0 + SPREAD_COL_GAP_PT;
    let wide_thresh = ref_w * 1.35;
    let narrow_thresh = ref_w * 0.65;

    let mut out: Vec<PageLayoutRect> = Vec::with_capacity(n);
    let mut cur_y = PAGE_TOP_PAD_PT;
    let mut i = 0usize;

    while i < n {
        let pw = doc.pages[i].total_width();
        let ph = doc.pages[i].total_height();

        // Case A: Extra-wide landscape / heavily expanded page gets its own centered row
        if pw > wide_thresh {
            out.push(PageLayoutRect {
                page_index: i,
                x: -pw * 0.5,
                y: cur_y,
                w: pw,
                h: ph,
            });
            cur_y += ph + PAGE_GAP_PT;
            i += 1;
            continue;
        }

        // Case B: Consecutive narrow cards (<= 0.65 * ref_w) pack horizontally across one row
        if pw <= narrow_thresh {
            let start = i;
            let mut row_w = pw;
            let mut row_h = ph;
            let mut end = i + 1;
            while end < n {
                let nw = doc.pages[end].total_width();
                let nh = doc.pages[end].total_height();
                if nw <= narrow_thresh && row_w + SPREAD_COL_GAP_PT + nw <= row_target_w + 1.0 {
                    row_w += SPREAD_COL_GAP_PT + nw;
                    row_h = row_h.max(nh);
                    end += 1;
                } else {
                    break;
                }
            }
            let mut cx = -row_w * 0.5;
            for idx in start..end {
                let cw = doc.pages[idx].total_width();
                let ch = doc.pages[idx].total_height();
                out.push(PageLayoutRect {
                    page_index: idx,
                    x: cx,
                    y: cur_y + (row_h - ch) * 0.5,
                    w: cw,
                    h: ch,
                });
                cx += cw + SPREAD_COL_GAP_PT;
            }
            cur_y += row_h + PAGE_GAP_PT;
            i = end;
            continue;
        }

        // Case C: Smart 2-column spread row with vertical sub-column stacking of short/compact pages
        let mut left_col: Vec<(usize, f32, f32)> = vec![(i, pw, ph)];
        let mut left_w = pw;
        let mut left_h = ph;
        i += 1;

        // If the first page in left_col is short (<= 0.65 * ref_h), stack subsequent short pages in left_col
        if ph <= ref_h * 0.65 {
            while i < n {
                let nw = doc.pages[i].total_width();
                let nh = doc.pages[i].total_height();
                if nw <= ref_w * 1.15
                    && nh <= ref_h * 0.65
                    && left_h + SPREAD_SUB_GAP_PT + nh <= ref_h * 1.08
                {
                    left_col.push((i, nw, nh));
                    left_w = left_w.max(nw);
                    left_h += SPREAD_SUB_GAP_PT + nh;
                    i += 1;
                } else {
                    break;
                }
            }
        }

        // Build right_col if the next page fits beside left_col
        let mut right_col: Vec<(usize, f32, f32)> = Vec::new();
        let mut right_w = 0.0_f32;
        let mut right_h = 0.0_f32;
        if i < n {
            let nw = doc.pages[i].total_width();
            let nh = doc.pages[i].total_height();
            if nw <= wide_thresh && left_w + SPREAD_COL_GAP_PT + nw <= row_target_w * 1.18 {
                right_col.push((i, nw, nh));
                right_w = nw;
                right_h = nh;
                i += 1;

                // Stack additional compact pages vertically inside right_col up to ~max(left_h, ref_h)
                let col_h_cap = left_h.max(ref_h) * 1.08;
                let short_thresh = left_h.max(ref_h) * 0.65;
                if right_h <= short_thresh {
                    while i < n {
                        let fw = doc.pages[i].total_width();
                        let fh = doc.pages[i].total_height();
                        if fw <= ref_w * 1.15
                            && fh <= short_thresh
                            && right_h + SPREAD_SUB_GAP_PT + fh <= col_h_cap
                        {
                            right_col.push((i, fw, fh));
                            right_w = right_w.max(fw);
                            right_h += SPREAD_SUB_GAP_PT + fh;
                            i += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
        }

        let row_h = left_h.max(right_h);
        let total_row_w = if right_col.is_empty() {
            left_w
        } else {
            left_w + SPREAD_COL_GAP_PT + right_w
        };
        let left_x = -total_row_w * 0.5;
        let mut ly = cur_y + (row_h - left_h) * 0.5;
        for (pidx, cw, ch) in left_col {
            out.push(PageLayoutRect {
                page_index: pidx,
                x: left_x + (left_w - cw) * 0.5,
                y: ly,
                w: cw,
                h: ch,
            });
            ly += ch + SPREAD_SUB_GAP_PT;
        }
        if !right_col.is_empty() {
            let right_x = left_x + left_w + SPREAD_COL_GAP_PT;
            let mut ry = cur_y + (row_h - right_h) * 0.5;
            for (pidx, cw, ch) in right_col {
                out.push(PageLayoutRect {
                    page_index: pidx,
                    x: right_x + (right_w - cw) * 0.5,
                    y: ry,
                    w: cw,
                    h: ch,
                });
                ry += ch + SPREAD_SUB_GAP_PT;
            }
        }
        cur_y += row_h + PAGE_GAP_PT;
    }

    out
}

/// Exact logical viewport mapping shared between rendering and mouse/stylus/hit-testing code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportTransform {
    pub width: f32,
    pub height: f32,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub smart_spread: bool,
}

impl ViewportTransform {
    pub const fn new(width: u32, height: u32, zoom: f32, pan_x: f32, pan_y: f32) -> Self {
        Self {
            width: width as f32,
            height: height as f32,
            zoom,
            pan_x,
            pan_y,
            smart_spread: false,
        }
    }

    pub const fn new_logical(width: f32, height: f32, zoom: f32, pan_x: f32, pan_y: f32) -> Self {
        Self {
            width,
            height,
            zoom,
            pan_x,
            pan_y,
            smart_spread: false,
        }
    }

    #[inline]
    pub const fn with_smart_spread(mut self, smart_spread: bool) -> Self {
        self.smart_spread = smart_spread;
        self
    }

    #[inline]
    pub fn scale(&self) -> f32 {
        self.zoom.max(0.05)
    }

    #[inline]
    fn usable_height(&self) -> f32 {
        (self.height - STATUSLINE_HEIGHT).max(1.0)
    }

    /// Screen position of a single standalone PDF page's `(0, 0)` top-left corner.
    pub fn pdf_origin(&self, page: &PageState) -> Point {
        let total = page.total_rect();
        let s = self.scale();
        let usable_h = self.usable_height();
        let total_left = (self.width - total.w * s) * 0.5 + self.pan_x;
        let total_top = (usable_h - total.h * s) * 0.5 + self.pan_y;
        Point::new(
            total_left - total.x * s,
            total_top - total.y * s,
        )
    }

    pub fn page_to_screen(&self, pt: Point, page: &PageState) -> Point {
        let origin = self.pdf_origin(page);
        let s = self.scale();
        Point::new(origin.x + pt.x * s, origin.y + pt.y * s)
    }

    pub fn screen_to_page(&self, pt: Point, page: &PageState) -> Point {
        let origin = self.pdf_origin(page);
        let s = self.scale();
        Point::new((pt.x - origin.x) / s, (pt.y - origin.y) / s)
    }

    pub fn page_rect_to_screen(&self, rect: Rect, page: &PageState) -> Rect {
        let tl = self.page_to_screen(Point::new(rect.x, rect.y), page);
        let s = self.scale();
        Rect::new(tl.x, tl.y, rect.w * s, rect.h * s)
    }

    /// Vertical offset (in PDF points) of the top of `page_index`'s full canvas inside the
    /// continuous single-column multi-page document stack.
    pub fn page_y_offset_pt(doc: &Document, page_index: usize) -> f32 {
        let mut y = PAGE_TOP_PAD_PT;
        for page in doc.pages.iter().take(page_index) {
            y += page.total_height() + PAGE_GAP_PT;
        }
        y
    }

    /// Total height (in PDF points) of the entire continuous single-column document stack,
    /// including top/bottom padding and inter-page gaps.
    pub fn total_doc_height_pt(doc: &Document) -> f32 {
        if doc.pages.is_empty() {
            return 0.0;
        }
        let pages_h: f32 = doc.pages.iter().map(|p| p.total_height()).sum();
        let gaps_h = PAGE_GAP_PT * doc.pages.len().saturating_sub(1) as f32;
        PAGE_TOP_PAD_PT * 2.0 + pages_h + gaps_h
    }

    /// Total document height in PDF points respecting `smart_spread` layout mode.
    pub fn total_doc_height_pt_for(doc: &Document, smart_spread: bool) -> f32 {
        if !smart_spread {
            return Self::total_doc_height_pt(doc);
        }
        let layout = compute_smart_spread_layout(doc);
        let max_bot = layout
            .iter()
            .map(|r| r.y + r.h)
            .fold(0.0_f32, f32::max);
        if max_bot <= 0.0 {
            0.0
        } else {
            max_bot + PAGE_TOP_PAD_PT
        }
    }

    /// Logical screen rectangle of the full white expanded canvas for `page_index`.
    pub fn page_total_screen_rect(&self, doc: &Document, page_index: usize) -> Rect {
        let Some(page) = doc.pages.get(page_index) else {
            return Rect::default();
        };
        let s = self.scale();
        if self.smart_spread {
            let layout = compute_smart_spread_layout(doc);
            if let Some(lr) = layout.get(page_index) {
                return Rect::new(
                    self.width * 0.5 + lr.x * s + self.pan_x,
                    lr.y * s + self.pan_y,
                    lr.w * s,
                    lr.h * s,
                );
            }
        }
        let total_w = page.total_width() * s;
        let total_h = page.total_height() * s;
        let x = (self.width - total_w) * 0.5 + self.pan_x;
        let y = Self::page_y_offset_pt(doc, page_index) * s + self.pan_y;
        Rect::new(x, y, total_w, total_h)
    }

    /// Logical screen position of original PDF `(0, 0)` on `page_index` in continuous or spread layout.
    pub fn pdf_origin_in_doc(&self, doc: &Document, page_index: usize) -> Point {
        let Some(page) = doc.pages.get(page_index) else {
            return Point::new(0.0, 0.0);
        };
        let total_rect = self.page_total_screen_rect(doc, page_index);
        let total_page = page.total_rect();
        let s = self.scale();
        Point::new(
            total_rect.x - total_page.x * s,
            total_rect.y - total_page.y * s,
        )
    }

    /// Converts a page-space point on `page_index` to logical screen coordinates.
    pub fn page_to_screen_in_doc(&self, doc: &Document, page_index: usize, pt: Point) -> Point {
        let origin = self.pdf_origin_in_doc(doc, page_index);
        let s = self.scale();
        Point::new(origin.x + pt.x * s, origin.y + pt.y * s)
    }

    /// Converts a logical screen point to page-space coordinates on `page_index`.
    pub fn screen_to_page_in_doc(&self, doc: &Document, page_index: usize, screen_pt: Point) -> Point {
        let origin = self.pdf_origin_in_doc(doc, page_index);
        let s = self.scale();
        Point::new((screen_pt.x - origin.x) / s, (screen_pt.y - origin.y) / s)
    }

    /// Maps a logical screen point to the page directly under it (or the closest page
    /// if the point lies in a gap), returning `(page_index, page_space_point)`.
    pub fn screen_to_page_hit(&self, doc: &Document, screen_pt: Point) -> Option<(usize, Point)> {
        if doc.pages.is_empty() {
            return None;
        }
        let s = self.scale();
        if self.smart_spread {
            let layout = compute_smart_spread_layout(doc);
            let mut best_idx = 0usize;
            let mut best_d2 = f32::INFINITY;
            let mut best_rect = Rect::default();
            for lr in &layout {
                let r = Rect::new(
                    self.width * 0.5 + lr.x * s + self.pan_x,
                    lr.y * s + self.pan_y,
                    lr.w * s,
                    lr.h * s,
                );
                let dx = if screen_pt.x < r.x {
                    r.x - screen_pt.x
                } else if screen_pt.x > r.right() {
                    screen_pt.x - r.right()
                } else {
                    0.0
                };
                let dy = if screen_pt.y < r.y {
                    r.y - screen_pt.y
                } else if screen_pt.y > r.bottom() {
                    screen_pt.y - r.bottom()
                } else {
                    0.0
                };
                let d2 = dx * dx + dy * dy;
                if d2 < best_d2 {
                    best_d2 = d2;
                    best_idx = lr.page_index;
                    best_rect = r;
                    if d2 == 0.0 {
                        break;
                    }
                }
            }
            let page = &doc.pages[best_idx];
            let tp = page.total_rect();
            let ox = best_rect.x - tp.x * s;
            let oy = best_rect.y - tp.y * s;
            return Some((
                best_idx,
                Point::new((screen_pt.x - ox) / s, (screen_pt.y - oy) / s),
            ));
        }

        let mut best_idx = 0usize;
        let mut best_dist = f32::INFINITY;
        let mut best_y_pt = PAGE_TOP_PAD_PT;
        let mut y_pt = PAGE_TOP_PAD_PT;
        for (i, page) in doc.pages.iter().enumerate() {
            let total_h_pt = page.total_height();
            let y = y_pt * s + self.pan_y;
            let bottom = y + total_h_pt * s;
            let dist = if screen_pt.y < y {
                y - screen_pt.y
            } else if screen_pt.y > bottom {
                screen_pt.y - bottom
            } else {
                best_idx = i;
                best_y_pt = y_pt;
                break;
            };
            if dist < best_dist {
                best_dist = dist;
                best_idx = i;
                best_y_pt = y_pt;
            } else if y > screen_pt.y && dist > best_dist {
                break;
            }
            y_pt += total_h_pt + PAGE_GAP_PT;
        }
        let page = &doc.pages[best_idx];
        let total_w = page.total_width() * s;
        let rect_x = (self.width - total_w) * 0.5 + self.pan_x;
        let rect_y = best_y_pt * s + self.pan_y;
        let tp = page.total_rect();
        let origin_x = rect_x - tp.x * s;
        let origin_y = rect_y - tp.y * s;
        Some((
            best_idx,
            Point::new((screen_pt.x - origin_x) / s, (screen_pt.y - origin_y) / s),
        ))
    }

    /// Directly hit-tests ALL visible pages' outer margin edges in logical screen space so dragging
    /// `MarginEdge::Top` on any page `> 0` locks onto the intended page without colliding with the page above.
    pub fn hit_test_margin_edge_screen(
        &self,
        doc: &Document,
        screen_pt: Point,
        tol_px: f32,
    ) -> Option<(usize, crate::app::MarginEdge)> {
        use crate::app::MarginEdge;
        let mut best: Option<(f32, usize, MarginEdge)> = None;
        let mut check_rect = |i: usize, r: Rect| {
            let candidates = [
                (
                    MarginEdge::Top,
                    (screen_pt.y - r.y).abs(),
                    screen_pt.x >= r.x - tol_px && screen_pt.x <= r.right() + tol_px,
                ),
                (
                    MarginEdge::Bottom,
                    (screen_pt.y - r.bottom()).abs(),
                    screen_pt.x >= r.x - tol_px && screen_pt.x <= r.right() + tol_px,
                ),
                (
                    MarginEdge::Left,
                    (screen_pt.x - r.x).abs(),
                    screen_pt.y >= r.y - tol_px && screen_pt.y <= r.bottom() + tol_px,
                ),
                (
                    MarginEdge::Right,
                    (screen_pt.x - r.right()).abs(),
                    screen_pt.y >= r.y - tol_px && screen_pt.y <= r.bottom() + tol_px,
                ),
            ];
            for (edge, dist, in_span) in candidates {
                if in_span && dist <= tol_px {
                    if best.map_or(true, |(bd, _, _)| dist < bd) {
                        best = Some((dist, i, edge));
                    }
                }
            }
        };

        let s = self.scale();
        if self.smart_spread {
            for lr in compute_smart_spread_layout(doc) {
                let r = Rect::new(
                    self.width * 0.5 + lr.x * s + self.pan_x,
                    lr.y * s + self.pan_y,
                    lr.w * s,
                    lr.h * s,
                );
                check_rect(lr.page_index, r);
            }
        } else {
            let mut y_pt = PAGE_TOP_PAD_PT;
            for (i, page) in doc.pages.iter().enumerate() {
                let total_w = page.total_width() * s;
                let total_h = page.total_height() * s;
                let x = (self.width - total_w) * 0.5 + self.pan_x;
                let y = y_pt * s + self.pan_y;
                check_rect(i, Rect::new(x, y, total_w, total_h));
                y_pt += page.total_height() + PAGE_GAP_PT;
            }
        }
        best.map(|(_, idx, edge)| (idx, edge))
    }

    /// Returns the logical screen rectangle of the gap directly below `after_page_index`
    /// (works both between consecutive pages AND directly after the final page!).
    pub fn page_gap_screen_rect(&self, doc: &Document, after_page_index: usize) -> Option<Rect> {
        let page_a = doc.pages.get(after_page_index)?;
        let s = self.scale();
        if self.smart_spread {
            let r = self.page_total_screen_rect(doc, after_page_index);
            return Some(Rect::new(r.x, r.bottom(), r.w, PAGE_GAP_PT * s));
        }
        let y_a_bot = (Self::page_y_offset_pt(doc, after_page_index) + page_a.total_height()) * s
            + self.pan_y;
        let gap_h = PAGE_GAP_PT * s;
        let w = if let Some(page_b) = doc.pages.get(after_page_index + 1) {
            page_a.total_width().max(page_b.total_width()) * s
        } else {
            page_a.total_width() * s
        };
        let x = (self.width - w) * 0.5 + self.pan_x;
        Some(Rect::new(x, y_a_bot, w, gap_h))
    }

    /// Hit-tests the center band of every inter-page gap AND the post-page gap directly below
    /// the last page (leaving a safe margin near each page's top/bottom edge so margin dragging
    /// never collides with gap clicking).
    pub fn hit_test_page_gap(&self, doc: &Document, screen_pt: Point) -> Option<usize> {
        if doc.pages.is_empty() {
            return None;
        }
        let s = self.scale();
        let gap_px = PAGE_GAP_PT * s;
        if gap_px < 10.0 {
            return None;
        }
        let edge_pad = (gap_px * 0.24).clamp(4.0, 9.0);
        if self.smart_spread {
            let layout = compute_smart_spread_layout(doc);
            for lr in &layout {
                let r = Rect::new(
                    self.width * 0.5 + lr.x * s + self.pan_x,
                    lr.y * s + self.pan_y,
                    lr.w * s,
                    lr.h * s,
                );
                let is_last = lr.page_index + 1 >= doc.pages.len();
                let bot_limit = if is_last {
                    r.bottom() + gap_px + edge_pad
                } else {
                    r.bottom() + gap_px - edge_pad
                };
                if screen_pt.x >= r.x
                    && screen_pt.x <= r.right()
                    && screen_pt.y >= r.bottom() + edge_pad
                    && screen_pt.y <= bot_limit
                {
                    return Some(lr.page_index);
                }
            }
            return None;
        }

        let mut y_pt = PAGE_TOP_PAD_PT;
        for i in 0..doc.pages.len() {
            let page_a = &doc.pages[i];
            let is_last = i + 1 >= doc.pages.len();
            let bot_y = (y_pt + page_a.total_height()) * s + self.pan_y;
            let next_top = bot_y + gap_px;
            let bot_limit = if is_last {
                next_top + edge_pad
            } else {
                next_top - edge_pad
            };
            if screen_pt.y >= bot_y + edge_pad && screen_pt.y <= bot_limit {
                let w = if let Some(page_b) = doc.pages.get(i + 1) {
                    page_a.total_width().max(page_b.total_width()) * s
                } else {
                    page_a.total_width() * s
                };
                let x = (self.width - w) * 0.5 + self.pan_x;
                if screen_pt.x >= x && screen_pt.x <= x + w {
                    return Some(i);
                }
            }
            y_pt += page_a.total_height() + PAGE_GAP_PT;
        }
        None
    }

    /// Returns the index of the page containing or closest to the center of the viewport.
    pub fn closest_page_to_center(&self, doc: &Document) -> usize {
        if doc.pages.is_empty() {
            return 0;
        }
        let center_y = self.usable_height() * 0.5;
        let s = self.scale();
        if self.smart_spread {
            let center_x = self.width * 0.5;
            let mut best_idx = 0usize;
            let mut best_d2 = f32::INFINITY;
            for lr in compute_smart_spread_layout(doc) {
                let rx = self.width * 0.5 + lr.x * s + self.pan_x;
                let ry = lr.y * s + self.pan_y;
                let rw = lr.w * s;
                let rh = lr.h * s;
                let cy = ry + rh * 0.5;
                let cx = rx + rw * 0.5;
                let dy = cy - center_y;
                let dx = (cx - center_x) * 0.25;
                let d2 = dy * dy + dx * dx;
                if d2 < best_d2 {
                    best_d2 = d2;
                    best_idx = lr.page_index;
                }
            }
            return best_idx;
        }

        let mut best_idx = 0usize;
        let mut best_dist = f32::INFINITY;
        let mut best_center_dist = f32::INFINITY;
        let mut y_pt = PAGE_TOP_PAD_PT;
        for (i, page) in doc.pages.iter().enumerate() {
            let total_h_pt = page.total_height();
            let y = y_pt * s + self.pan_y;
            let bottom = y + total_h_pt * s;
            let dist = if center_y < y {
                y - center_y
            } else if center_y > bottom {
                center_y - bottom
            } else {
                0.0
            };
            let c_dist = ((y + bottom) * 0.5 - center_y).abs();
            if dist < best_dist || (dist == best_dist && c_dist < best_center_dist) {
                best_dist = dist;
                best_center_dist = c_dist;
                best_idx = i;
            } else if y > center_y && dist > best_dist {
                break;
            }
            y_pt += total_h_pt + PAGE_GAP_PT;
        }
        best_idx
    }

    /// Returns the `pan_y` value that places the top of `page_index` neatly at the top of the
    /// viewport (with `PAGE_TOP_PAD_PT * zoom` padding; equals `0.0` for page 0).
    pub fn pan_y_for_page(&self, doc: &Document, page_index: usize) -> f32 {
        let clamped = page_index.min(doc.pages.len().saturating_sub(1));
        if self.smart_spread {
            let layout = compute_smart_spread_layout(doc);
            if let Some(lr) = layout.get(clamped) {
                return -(lr.y - PAGE_TOP_PAD_PT) * self.scale();
            }
        }
        -(Self::page_y_offset_pt(doc, clamped) - PAGE_TOP_PAD_PT) * self.scale()
    }

    /// Returns indices of all pages intersecting the visible vertical range `[0, usable_h]`.
    pub fn visible_pages(&self, doc: &Document) -> Vec<usize> {
        let usable_h = self.usable_height();
        let s = self.scale();
        if self.smart_spread {
            return compute_smart_spread_layout(doc)
                .into_iter()
                .filter_map(|lr| {
                    let y = lr.y * s + self.pan_y;
                    let bottom = y + lr.h * s;
                    (bottom > 0.0 && y < usable_h).then_some(lr.page_index)
                })
                .collect();
        }
        let mut out = Vec::new();
        let mut y_pt = PAGE_TOP_PAD_PT;
        for (i, page) in doc.pages.iter().enumerate() {
            let total_h_pt = page.total_height();
            let y = y_pt * s + self.pan_y;
            let bottom = y + total_h_pt * s;
            if bottom > 0.0 && y < usable_h {
                out.push(i);
            } else if y >= usable_h {
                break;
            }
            y_pt += total_h_pt + PAGE_GAP_PT;
        }
        out
    }

    /// Single-pass `O(P)` helper returning `(page_index, total_screen_rect)` for all visible pages.
    pub fn visible_pages_with_rects(&self, doc: &Document) -> Vec<(usize, Rect)> {
        let usable_h = self.usable_height();
        let s = self.scale();
        if self.smart_spread {
            return compute_smart_spread_layout(doc)
                .into_iter()
                .filter_map(|lr| {
                    let y = lr.y * s + self.pan_y;
                    let total_h = lr.h * s;
                    let bottom = y + total_h;
                    if bottom > 0.0 && y < usable_h {
                        let x = self.width * 0.5 + lr.x * s + self.pan_x;
                        Some((lr.page_index, Rect::new(x, y, lr.w * s, total_h)))
                    } else {
                        None
                    }
                })
                .collect();
        }
        let mut out = Vec::new();
        let mut y_pt = PAGE_TOP_PAD_PT;
        for (i, page) in doc.pages.iter().enumerate() {
            let total_h_pt = page.total_height();
            let y = y_pt * s + self.pan_y;
            let total_h = total_h_pt * s;
            let bottom = y + total_h;
            if bottom > 0.0 && y < usable_h {
                let total_w = page.total_width() * s;
                let x = (self.width - total_w) * 0.5 + self.pan_x;
                out.push((i, Rect::new(x, y, total_w, total_h)));
            } else if y >= usable_h {
                break;
            }
            y_pt += total_h_pt + PAGE_GAP_PT;
        }
        out
    }
}

/// Converts page coordinates (origin at original PDF top-left) to screen coordinates.
pub fn page_to_screen(pt: Point, page: &PageState, viewport: ViewportTransform) -> Point {
    viewport.page_to_screen(pt, page)
}

/// Converts screen coordinates to page coordinates (origin at original PDF top-left).
pub fn screen_to_page(pt: Point, page: &PageState, viewport: ViewportTransform) -> Point {
    viewport.screen_to_page(pt, page)
}

/// Projects page-space coordinates for a specific page directly into physical HiDPI pixels.
#[derive(Debug, Clone, Copy)]
struct PageProjector {
    origin_px: Point,
    scale_px: f32,
    sf: f32,
}

impl PageProjector {
    fn for_page(vp: ViewportTransform, doc: &Document, page_index: usize, sf: f32) -> Self {
        let s_px = vp.scale() * sf;
        if let Some(page) = doc.pages.get(page_index) {
            // Snap total page top-left to the exact integer physical pixel used by
            // `render_pan_fast_path` so pan frames and settled frames share identical sub-pixel phase
            // (eliminating 0.5–1px PDF shaking when zoomed in!).
            let ts = vp.page_total_screen_rect(doc, page_index);
            let tp = page.total_rect();
            Self {
                origin_px: Point::new(
                    (ts.x * sf).round() - tp.x * s_px,
                    (ts.y * sf).round() - tp.y * s_px,
                ),
                scale_px: s_px,
                sf,
            }
        } else {
            let origin_logical = vp.pdf_origin_in_doc(doc, page_index);
            Self {
                origin_px: Point::new(
                    (origin_logical.x * sf).round(),
                    (origin_logical.y * sf).round(),
                ),
                scale_px: s_px,
                sf,
            }
        }
    }

    #[inline]
    fn shifted(self, dx: f32, dy: f32) -> Self {
        Self {
            origin_px: Point::new(self.origin_px.x + dx, self.origin_px.y + dy),
            scale_px: self.scale_px,
            sf: self.sf,
        }
    }

    #[inline]
    fn scale(&self) -> f32 {
        self.scale_px
    }

    #[inline]
    fn pt(&self, p: Point) -> Point {
        Point::new(
            self.origin_px.x + p.x * self.scale_px,
            self.origin_px.y + p.y * self.scale_px,
        )
    }

    #[inline]
    fn rect(&self, r: Rect) -> Rect {
        Rect::new(
            self.origin_px.x + r.x * self.scale_px,
            self.origin_px.y + r.y * self.scale_px,
            r.w * self.scale_px,
            r.h * self.scale_px,
        )
    }
}

#[inline]
fn inflate_rect(r: Rect, pad: f32) -> Rect {
    Rect::from_ltrb(r.x - pad, r.y - pad, r.right() + pad, r.bottom() + pad)
}

#[inline]
fn scale_rect(r: Rect, sf: f32) -> Rect {
    Rect::new(r.x * sf, r.y * sf, r.w * sf, r.h * sf)
}

/// Borrowed frame snapshot passed to `Canvas::render_frame`.
/// Geometric overlays (`selection_rect`, `hover_pos`, `search_matches`, `active_stroke`,
/// `draft_shape`) are all expressed in **page coordinates**.
pub struct RenderState<'a> {
    pub doc: &'a Document,
    pub page_index: usize,
    pub hover_page_index: usize,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub scale_factor: f32,
    pub page_tiles: &'a [(usize, &'a [u8], u32, u32)],
    pub mode: RenderMode,
    pub focused_field: Option<&'a FieldId>,
    pub insert_cursor_char: usize,
    pub insert_selection: Option<(usize, usize)>,
    pub pen_tool: PenToolKind,
    pub pen_color: [u8; 4],
    pub pen_width: f32,
    pub highlighter_color: [u8; 4],
    pub highlighter_width: f32,
    pub eraser_radius: f32,
    pub pressure_gamma: f32,
    pub active_stroke: Option<&'a Stroke>,
    pub draft_shape: Option<&'a Shape>,
    pub selection_rect: Option<Rect>,
    pub selected_strokes: &'a [u64],
    pub selected_shapes: &'a [String],
    pub hover_pos: Option<Point>,
    pub hover_screen_pos: Option<Point>,
    pub hint_labels: &'a [(FieldId, String)],
    pub search_matches: &'a [Rect],
    pub command_line: Option<&'a str>,
    pub command_suggestions: &'a [CommandSuggestion],
    pub command_suggest_selected: usize,
    pub command_autofill: Option<&'a str>,
    pub status_toast: Option<&'a str>,
    pub scan_status: &'a str,
    pub copen_open: bool,
    pub copen_selected: usize,
    pub settings_open: bool,
    pub settings_selected: usize,
    pub settings_rows: &'a [SettingsDisplayRow],
    pub help_open: bool,
    pub help_scroll: usize,
    pub help_lines: &'a [HelpDisplayLine],
    pub pinned_popover_field: Option<(usize, &'a FieldId)>,
    pub text_selection_page: Option<usize>,
    pub text_selection_rects: &'a [Rect],
    pub ime_preedit: Option<&'a str>,
    pub pan_grab_active: bool,
    pub palette_colors: &'a [[u8; 4]],
    pub active_color_idx: usize,
    pub toolbar_folded: bool,
    pub toolbar_cols: usize,
    pub toolbar_color_rows: usize,
    pub toolbar_y_offset: f32,
    pub color_picker_open: bool,
    pub picker_hsv: (f32, f32, f32),
    /// Active margin drag `(page_index, edge_code: 0=Top, 1=Right, 2=Bottom, 3=Left)`.
    pub active_margin_drag: Option<(usize, u8)>,
    /// Floating quick-action bar anchor rect (logical screen coords) & actions (`Copy`, `Highlight`, `Ask AI`, ...).
    pub quick_actions_anchor: Option<Rect>,
    pub quick_actions: &'a [QuickActionKind],
    pub min_font_size_pt: f32,
    pub force_default_font: bool,
    pub theme: &'a Theme,
    pub extras: RenderExtras<'a>,
}

/// Abstract canvas rendering backend (ADR-0002).
pub trait Canvas {
    /// Renders a frame into `buf` (physical pixel dimensions `width` x `height`) in
    /// little-endian Wayland `wl_shm::Format::Argb8888` (`[B, G, R, A]` premultiplied bytes)
    /// and returns the damaged pixel region.
    fn render_frame(
        &mut self,
        buf: &mut [u8],
        width: u32,
        height: u32,
        state: &RenderState<'_>,
    ) -> DamageRect;
}

struct PenPaletteLayout {
    panel: Rect,
    header: Rect,
    move_grip: Rect,
    resize_strip: Rect,
    resize_bottom_strip: Rect,
    buttons: Vec<PaletteButtonRect>,
    dividers_y: Vec<f32>,
    folded: bool,
}

/// Folded minimal tab docked at the left-middle edge (shown in Normal mode or when Pen bar is folded).
pub fn folded_toolbar_tab_rect(height: u32) -> Rect {
    folded_toolbar_tab_rect_at(height, 0.0)
}

/// Folded minimal tab docked at the left edge with vertical offset `y_offset` clamped inside the viewport.
pub fn folded_toolbar_tab_rect_at(height: u32, y_offset: f32) -> Rect {
    let tab_w = 22.0_f32;
    let tab_h = 54.0_f32;
    let usable_h = (height as f32 - STATUSLINE_HEIGHT).max(tab_h + 16.0);
    let max_y = (usable_h - tab_h - 8.0).max(8.0);
    let y = ((usable_h - tab_h) * 0.5 + y_offset).clamp(8.0, max_y);
    Rect::new(0.0, y, tab_w, tab_h)
}

fn compute_pen_palette_layout_full(
    _width: u32,
    height: u32,
    cols: usize,
    color_rows: usize,
    y_offset: f32,
    folded: bool,
    color_count: usize,
) -> PenPaletteLayout {
    if folded {
        let tab = folded_toolbar_tab_rect_at(height, y_offset);
        return PenPaletteLayout {
            panel: tab,
            header: tab,
            move_grip: Rect::default(),
            resize_strip: Rect::default(),
            resize_bottom_strip: Rect::default(),
            buttons: vec![PaletteButtonRect {
                rect: tab,
                action: PaletteHit::ToggleFold,
            }],
            dividers_y: Vec::new(),
            folded: true,
        };
    }

    let cols = cols.clamp(3, 9);
    let pad = 6.0_f32;
    let gap = 4.0_f32;
    let sep = 9.0_f32;
    let resize_w = 6.0_f32;
    let resize_bottom_h = 6.0_f32;

    let cell_w = 26.0_f32;
    let min_tool_inner = 34.0 * 3.0 + gap * 2.0; // 110.0 for 3-col tools/shapes
    let color_inner = cols as f32 * cell_w + (cols - 1) as f32 * gap;
    let inner_w = min_tool_inner.max(color_inner);
    let panel_w = inner_w + pad * 2.0 + resize_w;

    let header_h = 22.0_f32;

    // Section 1: 7 Core Tools + Stamps button (3 cols x 3 rows, legacy Pen palette)
    let tools: [PaletteHit; 8] = [
        PaletteHit::Tool(PenToolKind::Cursor),
        PaletteHit::Tool(PenToolKind::Pan),
        PaletteHit::Tool(PenToolKind::Pen),
        PaletteHit::Tool(PenToolKind::Highlighter),
        PaletteHit::Tool(PenToolKind::Eraser),
        PaletteHit::Tool(PenToolKind::Select),
        PaletteHit::Tool(PenToolKind::TextField),
        PaletteHit::OpenStamps,
    ];
    let tool_w = (inner_w - gap * 2.0) / 3.0;
    let tool_h = 26.0_f32;
    let tools_h = tool_h * 3.0 + gap * 2.0;

    // Section 2: 6 Shapes (3 cols x 2 rows)
    let shapes: [QuickShapeTool; 6] = [
        QuickShapeTool::Line,
        QuickShapeTool::Arrow,
        QuickShapeTool::Rectangle,
        QuickShapeTool::Ellipse,
        QuickShapeTool::Triangle,
        QuickShapeTool::CoordinateAxes,
    ];
    let shapes_h = tool_h * 2.0 + gap;

    // Section 4 + Footer fixed heights so we can cap color_rows cleanly to fit viewport height
    let width_h = 22.0_f32;
    let slider_h = 24.0_f32;
    let widths_total_h = width_h + gap + slider_h;
    let close_h = 24.0_f32;
    let swatch_h = 20.0_f32;

    let fixed_h = pad * 2.0
        + header_h
        + gap
        + tools_h
        + sep
        + shapes_h
        + sep
        + sep
        + widths_total_h
        + sep
        + close_h
        + resize_bottom_h;
    let usable_h = (height as f32 - STATUSLINE_HEIGHT).max(200.0);
    let max_rows_for_vp = (((usable_h - 16.0 - fixed_h + gap) / (swatch_h + gap)).floor() as isize)
        .clamp(2, 12) as usize;
    let color_rows = color_rows.clamp(2, 12).min(max_rows_for_vp);

    // Section 3: Expandable Color Grid (`cols` x `color_rows`, last bottom-right slot = Color Picker button)
    let max_slots = cols * color_rows;
    let swatch_slots = max_slots.saturating_sub(1).min(color_count.max(1));
    let swatch_w = (inner_w - gap * (cols - 1) as f32) / cols as f32;
    let colors_h = color_rows as f32 * swatch_h + (color_rows - 1) as f32 * gap;

    let total_h = fixed_h + colors_h;

    // Always docked to the left edge; vertically repositionable via top-middle MoveHandle!
    let panel_x = 10.0_f32;
    let max_y = (usable_h - total_h - 8.0).max(8.0);
    let panel_y = ((usable_h - total_h) * 0.5 + y_offset).clamp(8.0, max_y);
    let panel = Rect::new(panel_x, panel_y, panel_w, total_h);
    let header = Rect::new(panel_x, panel_y, panel_w - resize_w, header_h + pad);
    let resize_strip = Rect::new(
        panel.right() - resize_w,
        panel_y,
        resize_w,
        (total_h - resize_bottom_h).max(12.0),
    );
    let resize_bottom_strip = Rect::new(
        panel_x,
        panel.bottom() - resize_bottom_h,
        panel_w,
        resize_bottom_h,
    );

    let inner_x = panel_x + pad;
    let mut cy = panel_y + pad;
    let mut buttons = Vec::with_capacity(64);
    let mut dividers_y = Vec::with_capacity(5);

    // Top-middle drag-move grip (between "PEN" label on left and `<` fold button on right)
    let move_grip_x = inner_x + 30.0;
    let move_grip_w = (inner_w - 30.0 - 24.0).max(24.0);
    let move_grip = Rect::new(move_grip_x, cy, move_grip_w, header_h);
    buttons.push(PaletteButtonRect {
        rect: move_grip,
        action: PaletteHit::MoveHandle,
    });

    // Header fold `<` button (top-right inside header)
    let fold_btn = Rect::new(inner_x + inner_w - 22.0, cy, 22.0, header_h);
    buttons.push(PaletteButtonRect {
        rect: fold_btn,
        action: PaletteHit::ToggleFold,
    });
    cy += header_h + gap;

    // Section 1: Core Tools + Stamps
    for (idx, action) in tools.iter().enumerate() {
        let row = idx / 3;
        let col = idx % 3;
        buttons.push(PaletteButtonRect {
            rect: Rect::new(
                inner_x + col as f32 * (tool_w + gap),
                cy + row as f32 * (tool_h + gap),
                tool_w,
                tool_h,
            ),
            action: *action,
        });
    }
    cy += tools_h;
    dividers_y.push(cy + sep * 0.5);
    cy += sep;

    // Section 2: Shapes
    for (idx, sh) in shapes.iter().enumerate() {
        let row = idx / 3;
        let col = idx % 3;
        buttons.push(PaletteButtonRect {
            rect: Rect::new(
                inner_x + col as f32 * (tool_w + gap),
                cy + row as f32 * (tool_h + gap),
                tool_w,
                tool_h,
            ),
            action: PaletteHit::Tool(PenToolKind::Shape(*sh)),
        });
    }
    cy += shapes_h;
    dividers_y.push(cy + sep * 0.5);
    cy += sep;

    // Section 3: Color Swatches + corner Color Picker button
    for idx in 0..swatch_slots {
        let row = idx / cols;
        let col = idx % cols;
        buttons.push(PaletteButtonRect {
            rect: Rect::new(
                inner_x + col as f32 * (swatch_w + gap),
                cy + row as f32 * (swatch_h + gap),
                swatch_w,
                swatch_h,
            ),
            action: PaletteHit::ColorIndex(idx),
        });
    }
    // Bottom-right corner of the color section: Eyedropper Color Picker button
    let picker_btn = Rect::new(
        inner_x + (cols - 1) as f32 * (swatch_w + gap),
        cy + (color_rows - 1) as f32 * (swatch_h + gap),
        swatch_w,
        swatch_h,
    );
    buttons.push(PaletteButtonRect {
        rect: picker_btn,
        action: PaletteHit::OpenColorPicker,
    });
    cy += colors_h;
    dividers_y.push(cy + sep * 0.5);
    cy += sep;

    // Section 4: 3 Preset Widths + Continuous Width Slider
    let width_cols = PEN_PALETTE_WIDTHS.len().max(1);
    let width_w = (inner_w - gap * (width_cols - 1) as f32) / width_cols as f32;
    for (idx, width_pt) in PEN_PALETTE_WIDTHS.iter().enumerate() {
        buttons.push(PaletteButtonRect {
            rect: Rect::new(inner_x + idx as f32 * (width_w + gap), cy, width_w, width_h),
            action: PaletteHit::Width(*width_pt),
        });
    }
    cy += width_h + gap;
    let slider_track = Rect::new(inner_x, cy, inner_w, slider_h);
    buttons.push(PaletteButtonRect {
        rect: slider_track,
        action: PaletteHit::WidthSlider,
    });
    cy += slider_h;
    dividers_y.push(cy + sep * 0.5);
    cy += sep;

    // Footer Close / Done button
    buttons.push(PaletteButtonRect {
        rect: Rect::new(inner_x, cy, inner_w, close_h),
        action: PaletteHit::Close,
    });

    // Right-edge drag-resize strip (columns) & bottom-edge drag-resize strip (color rows)
    buttons.push(PaletteButtonRect {
        rect: resize_strip,
        action: PaletteHit::ResizeHandle,
    });
    buttons.push(PaletteButtonRect {
        rect: resize_bottom_strip,
        action: PaletteHit::ResizeBottomHandle,
    });

    PenPaletteLayout {
        panel,
        header,
        move_grip,
        resize_strip,
        resize_bottom_strip,
        buttons,
        dividers_y,
        folded: false,
    }
}

/// Computes the toolbar column count (`3..=9`) for a target screen X while dragging the right edge.
pub fn toolbar_cols_for_drag_x(screen_x: f32) -> usize {
    let desired_inner = (screen_x - 10.0 - 18.0).max(90.0);
    // inner = cols * 26 + (cols - 1) * 4 = cols * 30 - 4
    let cols = ((desired_inner + 4.0) / 30.0).round() as isize;
    cols.clamp(3, 9) as usize
}

/// Computes the toolbar color row count (`2..=12`) while dragging the bottom edge vertically.
pub fn toolbar_rows_for_drag_y(start_rows: usize, delta_y: f32) -> usize {
    // Each color row is 20px + 4px gap = 24px
    let delta_rows = (delta_y / 24.0).round() as isize;
    (start_rows as isize + delta_rows).clamp(2, 12) as usize
}

/// Computes the exact logical button hit rects for the default 3-column, 4-row Pen mode toolbar.
pub fn palette_hit_rects(width: u32, height: u32) -> Vec<PaletteButtonRect> {
    compute_pen_palette_layout_full(width, height, 3, 4, 0.0, false, 36).buttons
}

/// Computes the exact logical button hit rects for the Pen toolbar at a given column count & fold state.
pub fn palette_hit_rects_ext(
    width: u32,
    height: u32,
    cols: usize,
    folded: bool,
    color_count: usize,
) -> Vec<PaletteButtonRect> {
    compute_pen_palette_layout_full(width, height, cols, 4, 0.0, folded, color_count).buttons
}

/// Computes the exact logical button hit rects for the Pen toolbar with full columns, color rows, and vertical offset.
pub fn palette_hit_rects_full(
    width: u32,
    height: u32,
    cols: usize,
    color_rows: usize,
    y_offset: f32,
    folded: bool,
    color_count: usize,
) -> Vec<PaletteButtonRect> {
    compute_pen_palette_layout_full(width, height, cols, color_rows, y_offset, folded, color_count)
        .buttons
}

/// Computes the logical panel bounding rect of the inline HSV Color Picker docked beside the toolbar.
pub fn color_picker_hit_rects(
    width: u32,
    height: u32,
    toolbar_cols: usize,
    color_count: usize,
) -> (Rect, Vec<ColorPickerHitRect>) {
    color_picker_hit_rects_full(width, height, toolbar_cols, 4, 0.0, color_count)
}

/// Computes the logical panel bounding rect of the inline HSV Color Picker docked beside a repositioned/resized toolbar.
pub fn color_picker_hit_rects_full(
    width: u32,
    height: u32,
    toolbar_cols: usize,
    toolbar_rows: usize,
    toolbar_y_offset: f32,
    color_count: usize,
) -> (Rect, Vec<ColorPickerHitRect>) {
    let layout = compute_pen_palette_layout_full(
        width,
        height,
        toolbar_cols,
        toolbar_rows,
        toolbar_y_offset,
        false,
        color_count,
    );
    let pad = 10.0_f32;
    let sv_size = 148.0_f32;
    let hue_w = 20.0_f32;
    let gap = 8.0_f32;
    let hdr_h = 24.0_f32;
    let ftr_h = 30.0_f32;
    let panel_w = pad * 2.0 + sv_size + gap + hue_w;
    let panel_h = pad * 2.0 + hdr_h + gap + sv_size + gap + ftr_h;

    let px = (layout.panel.right() + 8.0).min((width as f32 - panel_w - 8.0).max(8.0));
    let py = (layout.panel.y + layout.panel.h * 0.35)
        .clamp(8.0, (height as f32 - STATUSLINE_HEIGHT - panel_h - 8.0).max(8.0));
    let panel = Rect::new(px, py, panel_w, panel_h);

    let sv_rect = Rect::new(px + pad, py + pad + hdr_h + gap, sv_size, sv_size);
    let hue_rect = Rect::new(sv_rect.right() + gap, sv_rect.y, hue_w, sv_size);

    let btn_y = sv_rect.bottom() + gap;
    let btn_w = (panel_w - pad * 2.0 - gap) * 0.5;
    let apply_rect = Rect::new(px + pad, btn_y, btn_w, ftr_h - 4.0);
    let close_rect = Rect::new(apply_rect.right() + gap, btn_y, btn_w, ftr_h - 4.0);

    (
        panel,
        vec![
            ColorPickerHitRect {
                rect: sv_rect,
                action: ColorPickerHit::SvSquare,
            },
            ColorPickerHitRect {
                rect: hue_rect,
                action: ColorPickerHit::HueBar,
            },
            ColorPickerHitRect {
                rect: apply_rect,
                action: ColorPickerHit::Apply,
            },
            ColorPickerHitRect {
                rect: close_rect,
                action: ColorPickerHit::Close,
            },
        ],
    )
}

/// Computes the exact logical screen-space panel & button hit rects for the floating Quick Action Bar
/// (`Copy`, `Cut`, `Paste`, `Highlight`, `Ask AI`, plus inline text formatting controls when selecting text).
pub fn quick_action_bar_hit_rects(
    logical_w: f32,
    logical_h: f32,
    anchor: Rect,
    actions: &[QuickActionKind],
) -> Option<(Rect, Vec<QuickActionHitRect>)> {
    if actions.is_empty() {
        return None;
    }
    let pad = 4.0_f32;
    let gap = 3.0_f32;
    let btn_h = 22.0_f32;
    let btn_w = |a: QuickActionKind| -> f32 {
        match a {
            QuickActionKind::Copy => 44.0,
            QuickActionKind::Cut => 36.0,
            QuickActionKind::Paste => 48.0,
            QuickActionKind::Highlight => 70.0,
            QuickActionKind::AskAi => 54.0,
            QuickActionKind::ToText => 58.0,
            QuickActionKind::ToMath => 60.0,
            QuickActionKind::Calculate => 76.0,
            QuickActionKind::Solve => 62.0,
            QuickActionKind::Plot => 54.0,
            QuickActionKind::PlotZoomOut => 52.0,
            QuickActionKind::PlotZoomIn => 52.0,
            QuickActionKind::HidePlot => 64.0,
            QuickActionKind::RevertInk => 72.0,
            QuickActionKind::SaveStamp => 58.0,
            QuickActionKind::FontDropdown => 86.0,
            QuickActionKind::FontSizeDec => 26.0,
            QuickActionKind::FontSizeInc => 26.0,
            QuickActionKind::FormatBold => 22.0,
            QuickActionKind::FormatItalic => 22.0,
            QuickActionKind::FormatUnderline => 22.0,
            QuickActionKind::FormatStrike => 22.0,
            QuickActionKind::TextColor(_) => 18.0,
            QuickActionKind::ImageOpacityDec => 22.0,
            QuickActionKind::ImageOpacityLabel => 42.0,
            QuickActionKind::ImageOpacityInc => 22.0,
            QuickActionKind::ImageCropToggle => 44.0,
            QuickActionKind::ImageCropReset => 72.0,
            QuickActionKind::ImageDelete => 50.0,
        }
    };

    let fmt_acts: Vec<QuickActionKind> = actions
        .iter()
        .copied()
        .filter(|a| a.is_format_action())
        .collect();
    let color_acts: Vec<QuickActionKind> = actions
        .iter()
        .copied()
        .filter(|a| a.is_color_action())
        .collect();
    let other_acts: Vec<QuickActionKind> = actions
        .iter()
        .copied()
        .filter(|a| !a.is_format_action() && !a.is_color_action())
        .collect();

    let mut rows: Vec<(Vec<QuickActionKind>, f32)> = Vec::with_capacity(3);
    if !fmt_acts.is_empty() {
        rows.push((fmt_acts, btn_h));
    }
    if !color_acts.is_empty() {
        rows.push((color_acts, 18.0));
    }
    if !other_acts.is_empty() {
        rows.push((other_acts, btn_h));
    }
    if rows.is_empty() {
        return None;
    }

    let row_width = |row: &[QuickActionKind]| -> f32 {
        row.iter().map(|a| btn_w(*a)).sum::<f32>()
            + gap * row.len().saturating_sub(1) as f32
    };
    let max_row_w = rows
        .iter()
        .map(|(r, _)| row_width(r))
        .fold(0.0_f32, f32::max);
    let bar_w = pad * 2.0 + max_row_w;
    let bar_h = pad * 2.0
        + rows.iter().map(|(_, h)| *h).sum::<f32>()
        + gap * rows.len().saturating_sub(1) as f32;

    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(bar_h + 16.0);
    // Give focused text/math field Quick Action Bars extra clearance above `anchor.y` so they
    // NEVER cover the top-middle Move grip (12px) or top-right `x` delete button (13px).
    let is_field_anchored = actions.iter().any(|a| {
        matches!(
            a,
            QuickActionKind::Calculate
                | QuickActionKind::Solve
                | QuickActionKind::Plot
                | QuickActionKind::PlotZoomOut
                | QuickActionKind::PlotZoomIn
                | QuickActionKind::HidePlot
                | QuickActionKind::RevertInk
                | QuickActionKind::FontDropdown
                | QuickActionKind::FormatBold
                | QuickActionKind::FormatItalic
                | QuickActionKind::FormatUnderline
                | QuickActionKind::FormatStrike
                | QuickActionKind::TextColor(_)
        )
    }) && !actions.contains(&QuickActionKind::ToText)
        && !actions.contains(&QuickActionKind::ToMath);
    let top_clearance = if is_field_anchored { 19.0 } else { 6.0 };
    let bot_clearance = if is_field_anchored { 10.0 } else { 6.0 };
    let mut bx = (anchor.x + (anchor.w - bar_w) * 0.5)
        .clamp(8.0, (logical_w - bar_w - 8.0).max(8.0));
    let mut by = anchor.y - bar_h - top_clearance;
    if by < 8.0 {
        by = (anchor.bottom() + bot_clearance).min((usable_h - bar_h - 8.0).max(8.0));
    }
    bx = bx.clamp(8.0, (logical_w - bar_w - 8.0).max(8.0));

    let panel = Rect::new(bx, by, bar_w, bar_h);
    let mut hits = Vec::with_capacity(actions.len());
    let mut cur_y = by + pad;
    for (row, rh) in &rows {
        let mut cx = bx + pad;
        for act in row {
            let w = btn_w(*act);
            hits.push(QuickActionHitRect {
                rect: Rect::new(cx, cur_y, w, *rh),
                action: *act,
            });
            cx += w + gap;
        }
        cur_y += *rh + gap;
    }
    Some((panel, hits))
}

/// Computes the exact logical screen-space panel & row hit rects for the native installed font
/// family popdown menu anchored to either the Right Inspector `TEXT` section or Quick Action Bar.
pub fn font_dropdown_hit_rects(
    logical_w: f32,
    logical_h: f32,
    anchor: Rect,
    families: &[String],
    scroll: usize,
) -> (Rect, Vec<FontDropdownHitRect>) {
    let row_h = 22.0_f32;
    let pad = 4.0_f32;
    let hdr_h = 20.0_f32;
    let max_visible = 10usize.min(families.len().max(1));
    let w = anchor.w.max(196.0).min((logical_w - 16.0).max(140.0));
    let h = hdr_h + pad * 2.0 + max_visible as f32 * row_h;
    let usable_h = (logical_h - STATUSLINE_HEIGHT - 8.0).max(h + 8.0);
    let mut x = anchor.x;
    if x + w > logical_w - 8.0 {
        x = (logical_w - w - 8.0).max(8.0);
    }
    let mut y = anchor.bottom() + 3.0;
    if y + h > usable_h {
        y = (anchor.y - h - 3.0).max(8.0);
    }
    let panel = Rect::new(x, y, w, h);
    let mut hits = Vec::with_capacity(max_visible + 1);
    hits.push(FontDropdownHitRect {
        rect: Rect::new(panel.right() - 20.0, panel.y + 2.0, 18.0, 16.0),
        action: FontDropdownHit::Close,
    });
    let max_scroll = families.len().saturating_sub(max_visible);
    let start = scroll.min(max_scroll);
    let mut cy = panel.y + hdr_h + pad;
    for idx in start..(start + max_visible).min(families.len()) {
        hits.push(FontDropdownHitRect {
            rect: Rect::new(panel.x + pad, cy, panel.w - pad * 2.0 - 6.0, row_h),
            action: FontDropdownHit::PickFamily(idx),
        });
        cy += row_h;
    }
    (panel, hits)
}

/// Computes the exact character index inside a `FillableField` corresponding to a page-space click/drag
/// point `page_pos`, using the exact same font metrics and wrapping as `draw_fields`.
pub fn hit_test_field_char_index(
    font_atlas: &FontAtlas,
    field: &crate::model::FillableField,
    page_pos: Point,
    min_font_size_pt: f32,
    force_default_font: bool,
) -> usize {
    if field.value.is_empty() {
        return 0;
    }
    let family = if force_default_font {
        FontFamilyHint::Sans
    } else {
        field
            .font_hint
            .as_ref()
            .map(|h| h.family)
            .unwrap_or(FontFamilyHint::Sans)
    };
    let base_pt = field
        .font_hint
        .as_ref()
        .map(|h| h.size_pt)
        .unwrap_or_else(|| (field.rect.h * 0.65).clamp(8.0, 14.0));
    let min_pt = if min_font_size_pt.is_finite() {
        min_font_size_pt.clamp(4.0, 24.0)
    } else {
        7.0
    };
    let pad_x = 2.5_f32.clamp(1.5, 6.0);
    let max_text_w = (field.rect.w - pad_x * 2.0).max(2.0);
    let inner_h = (field.rect.h - 4.0).max(1.0);
    let rel_x = (page_pos.x - (field.rect.x + pad_x)).max(0.0);

    let is_multiline = matches!(
        field.field_type,
        FieldType::MultiLineText | FieldType::DrawingMathBox
    ) || (field.field_type == FieldType::TableCell
        && (field.value.contains('\n')
            || measure_text_width(font_atlas, family, &field.value, base_pt) > max_text_w
                && field.rect.h >= base_pt * 1.9));

    if !is_multiline {
        let fitted = fit_font_size(
            font_atlas.font(family),
            &field.value,
            max_text_w,
            base_pt.max(5.0),
            min_pt.max(1.0),
        );
        return nearest_char_index_in_line(font_atlas, family, &field.value, fitted, rel_x);
    }

    let (fitted_pt, _) = fit_wrapped_field_text(
        font_atlas,
        family,
        &field.value,
        max_text_w,
        inner_h,
        base_pt.max(5.0),
        min_pt.max(1.0),
        1.0,
    );
    let (_asc, _desc, line_h) = font_atlas.line_metrics(family, fitted_pt);
    let target_row = (((page_pos.y - (field.rect.y + 2.0)) / line_h.max(1.0)).floor()).max(0.0) as usize;
    let wrapped = wrap_lines(font_atlas.font(family), &field.value, fitted_pt, max_text_w);
    if wrapped.is_empty() {
        return 0;
    }
    let clamped_row = target_row.min(wrapped.len() - 1);
    let chars: Vec<char> = field.value.chars().collect();
    // Map wrapped rows back to char offsets in `field.value`
    let mut cursor = 0usize;
    for (r_idx, line) in wrapped.iter().enumerate() {
        let line_len = line.chars().count();
        if r_idx == clamped_row {
            let col = nearest_char_index_in_line(font_atlas, family, line, fitted_pt, rel_x);
            return (cursor + col).min(chars.len());
        }
        cursor = (cursor + line_len).min(chars.len());
        // Advance past separator newline or space consumed by wrapping
        if cursor < chars.len() && (chars[cursor] == '\n' || chars[cursor] == ' ') {
            cursor += 1;
        }
    }
    chars.len()
}

fn nearest_char_index_in_line(
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    line: &str,
    font_px: f32,
    rel_x: f32,
) -> usize {
    let size = font_px.max(1.0);
    let mut prev_w = 0.0_f32;
    let mut count = 0usize;
    match font_atlas.font(family) {
        Some(f) => {
            let mut ch_buf = [0u8; 4];
            for (idx, ch) in line.chars().enumerate() {
                let adv = if f.lookup_glyph_index(ch) != 0 || ch == ' ' {
                    f.metrics(ch, size).advance_width
                } else {
                    measure_text_width(font_atlas, family, ch.encode_utf8(&mut ch_buf), size)
                };
                let w = prev_w + adv;
                if rel_x <= (prev_w + w) * 0.5 {
                    return idx;
                }
                prev_w = w;
                count = idx + 1;
            }
        }
        None => {
            let adv = 6.0 * (size / 7.0).max(1.0);
            for (idx, _ch) in line.chars().enumerate() {
                let w = prev_w + adv;
                if rel_x <= (prev_w + w) * 0.5 {
                    return idx;
                }
                prev_w = w;
                count = idx + 1;
            }
        }
    }
    count
}

/// Computes logical hit rects for the inline `[Blank | Grid | Lines | Dots]` guide strip shown
/// beside a page edge while dragging out expanded margins (or clicking to change margin guide).
pub fn margin_guide_strip_hit_rects(
    vp: ViewportTransform,
    doc: &Document,
    page_index: usize,
    edge_code: u8,
) -> Option<(Rect, Vec<MarginGuideHitRect>)> {
    if page_index >= doc.pages.len() {
        return None;
    }
    let total = vp.page_total_screen_rect(doc, page_index);
    let guides = [
        PageGuide::Blank,
        PageGuide::Graph,
        PageGuide::Ruled,
        PageGuide::DotGrid,
    ];
    let btn_w = 50.0_f32;
    let btn_h = 22.0_f32;
    let gap = 3.0_f32;
    let pad = 4.0_f32;
    let strip_w = pad * 2.0 + btn_w * 4.0 + gap * 3.0;
    let strip_h = pad * 2.0 + btn_h;

    let (sx, sy) = match edge_code {
        0 => (total.x + (total.w - strip_w) * 0.5, total.y - strip_h - 20.0),
        1 => (total.right() + 20.0, total.y + (total.h - strip_h) * 0.5),
        2 => (total.x + (total.w - strip_w) * 0.5, total.bottom() + 20.0),
        _ => (total.x - strip_w - 20.0, total.y + (total.h - strip_h) * 0.5),
    };
    let sx = sx.clamp(8.0, (vp.width - strip_w - 8.0).max(8.0));
    let sy = sy.clamp(8.0, (vp.height - STATUSLINE_HEIGHT - strip_h - 8.0).max(8.0));
    let panel = Rect::new(sx, sy, strip_w, strip_h);
    let mut hits = Vec::with_capacity(4);
    for (i, g) in guides.iter().enumerate() {
        hits.push(MarginGuideHitRect {
            rect: Rect::new(sx + pad + i as f32 * (btn_w + gap), sy + pad, btn_w, btn_h),
            guide: *g,
        });
    }
    Some((panel, hits))
}

fn palette_panel_rect(buttons: &[PaletteButtonRect]) -> Option<Rect> {
    let first = buttons.first()?;
    let mut u = first.rect;
    for b in &buttons[1..] {
        u = u.union(&b.rect);
    }
    Some(Rect::new(u.x - 6.0, u.y - 6.0, u.w + 12.0, u.h + 12.0))
}

struct SettingsLayout {
    panel: Rect,
    header: Rect,
    row_rects: Vec<Rect>,
    save_btn: Rect,
    close_btn: Rect,
}

fn compute_settings_layout(
    logical_width: f32,
    logical_height: f32,
    row_count: usize,
) -> SettingsLayout {
    let usable_h = (logical_height - STATUSLINE_HEIGHT).max(120.0);
    let panel_w = (logical_width - 48.0).clamp(300.0, 560.0);
    let header_h = 44.0_f32;
    let row_h = 42.0_f32;
    let row_gap = 4.0_f32;
    let pad_x = 16.0_f32;
    let body_pad_y = 10.0_f32;
    let footer_h = 52.0_f32;

    let rows_total_h = if row_count == 0 {
        36.0
    } else {
        row_count as f32 * row_h + row_count.saturating_sub(1) as f32 * row_gap
    };
    let desired_h = header_h + body_pad_y * 2.0 + rows_total_h + footer_h;
    let max_h = (usable_h - 32.0).max(header_h + footer_h + 40.0);
    let panel_h = desired_h.min(max_h);

    let panel_x = ((logical_width - panel_w) * 0.5).max(8.0);
    let panel_y = ((usable_h - panel_h) * 0.5).max(8.0);
    let panel = Rect::new(panel_x, panel_y, panel_w, panel_h);
    let header = Rect::new(panel_x, panel_y, panel_w, header_h);

    let avail_rows_h = (panel_h - header_h - body_pad_y * 2.0 - footer_h).max(20.0);
    let effective_row_h = if row_count > 0 && rows_total_h > avail_rows_h {
        ((avail_rows_h - row_count.saturating_sub(1) as f32 * row_gap) / row_count as f32).max(20.0)
    } else {
        row_h
    };

    let mut row_rects = Vec::with_capacity(row_count);
    let mut ry = panel_y + header_h + body_pad_y;
    for _ in 0..row_count {
        row_rects.push(Rect::new(
            panel_x + pad_x,
            ry,
            panel_w - pad_x * 2.0,
            effective_row_h,
        ));
        ry += effective_row_h + row_gap;
    }

    let btn_h = 30.0_f32;
    let btn_y = panel.bottom() - footer_h + (footer_h - btn_h) * 0.5;
    let close_w = 112.0_f32;
    let save_w = 168.0_f32;
    let close_btn = Rect::new(panel.right() - pad_x - close_w, btn_y, close_w, btn_h);
    let save_btn = Rect::new(close_btn.x - 10.0 - save_w, btn_y, save_w, btn_h);

    SettingsLayout {
        panel,
        header,
        row_rects,
        save_btn,
        close_btn,
    }
}

/// Computes the exact logical hit rects for the centered `:settings` modal overlay.
/// Shared verbatim between rendering and input hit-testing.
pub fn settings_hit_rects(
    logical_width: f32,
    logical_height: f32,
    row_count: usize,
) -> Vec<SettingsHitRect> {
    let layout = compute_settings_layout(logical_width, logical_height, row_count);
    let mut out = Vec::with_capacity(row_count + 2);
    for (i, r) in layout.row_rects.into_iter().enumerate() {
        out.push(SettingsHitRect {
            rect: r,
            action: SettingsHitAction::Row(i),
        });
    }
    out.push(SettingsHitRect {
        rect: layout.save_btn,
        action: SettingsHitAction::Save,
    });
    out.push(SettingsHitRect {
        rect: layout.close_btn,
        action: SettingsHitAction::Close,
    });
    out
}

const MAX_SCALED_TILES: usize = 3;
const MAX_SCALED_TILE_BYTES: usize = 24 * 1024 * 1024;
const MAX_PLACED_IMAGES: usize = 8;
const MAX_PLACED_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const CMD_SUGGEST_MAX_VISIBLE: usize = 10;
const CMD_SUGGEST_HEADER_H: f32 = 22.0;
const CMD_SUGGEST_ROW_H: f32 = 24.0;
const CMD_SUGGEST_PAD_Y: f32 = 4.0;
const HELP_HEADER_H: f32 = 46.0;
const HELP_FOOTER_H: f32 = 50.0;
const HELP_BODY_PAD_X: f32 = 18.0;
const HELP_BODY_PAD_Y: f32 = 10.0;
const HELP_ROW_H: f32 = 24.0;

struct CommandSuggestLayout {
    panel: Rect,
    header: Rect,
    row_rects: Vec<Rect>,
}

fn compute_command_suggest_layout(
    logical_width: f32,
    logical_height: f32,
    count: usize,
) -> CommandSuggestLayout {
    let visible = count.min(CMD_SUGGEST_MAX_VISIBLE);
    if visible == 0 {
        return CommandSuggestLayout {
            panel: Rect::default(),
            header: Rect::default(),
            row_rects: Vec::new(),
        };
    }
    let panel_w = (logical_width - 16.0).min(640.0).max(220.0_f32.min(logical_width.max(1.0)));
    let panel_x = 8.0_f32.min((logical_width - panel_w).max(0.0));
    let panel_h = CMD_SUGGEST_HEADER_H + CMD_SUGGEST_PAD_Y * 2.0 + visible as f32 * CMD_SUGGEST_ROW_H;
    let panel_y = (logical_height - STATUSLINE_HEIGHT - panel_h).max(4.0);
    let panel = Rect::new(panel_x, panel_y, panel_w, panel_h);
    let header = Rect::new(panel_x, panel_y, panel_w, CMD_SUGGEST_HEADER_H);
    let mut row_rects = Vec::with_capacity(visible);
    let mut ry = panel_y + CMD_SUGGEST_HEADER_H + CMD_SUGGEST_PAD_Y;
    for _ in 0..visible {
        row_rects.push(Rect::new(panel_x + 4.0, ry, (panel_w - 8.0).max(1.0), CMD_SUGGEST_ROW_H));
        ry += CMD_SUGGEST_ROW_H;
    }
    CommandSuggestLayout {
        panel,
        header,
        row_rects,
    }
}

/// Computes the exact logical hit rects for the `:` command auto-suggestion popup
/// positioned cleanly directly above the bottom statusline/command bar (up to 10 visible items).
/// Shared verbatim between rendering and input hit-testing.
pub fn command_suggest_hit_rects(
    logical_width: f32,
    logical_height: f32,
    count: usize,
) -> Vec<CommandSuggestHitRect> {
    let layout = compute_command_suggest_layout(logical_width, logical_height, count);
    layout
        .row_rects
        .into_iter()
        .enumerate()
        .map(|(i, rect)| CommandSuggestHitRect {
            rect,
            action: CommandSuggestHit::Item(i),
        })
        .collect()
}

struct HelpLayout {
    panel: Rect,
    header: Rect,
    body: Rect,
    close_btn: Rect,
}

fn compute_help_layout(logical_width: f32, logical_height: f32) -> HelpLayout {
    let usable_h = (logical_height - STATUSLINE_HEIGHT).max(120.0);
    let panel_w = (logical_width - 48.0)
        .min(720.0)
        .max(240.0_f32.min(logical_width.max(1.0)));
    let panel_h = (logical_height - 64.0)
        .min(620.0)
        .min((usable_h - 16.0).max(120.0))
        .max(160.0_f32.min(usable_h.max(1.0)));

    let panel_x = ((logical_width - panel_w) * 0.5).max(8.0);
    let panel_y = ((usable_h - panel_h) * 0.5).max(8.0);
    let panel = Rect::new(panel_x, panel_y, panel_w, panel_h);
    let header = Rect::new(panel_x, panel_y, panel_w, HELP_HEADER_H);
    let body_y = panel_y + HELP_HEADER_H + HELP_BODY_PAD_Y;
    let body_h = (panel_h - HELP_HEADER_H - HELP_FOOTER_H - HELP_BODY_PAD_Y * 2.0).max(HELP_ROW_H);
    let body = Rect::new(
        panel_x + HELP_BODY_PAD_X,
        body_y,
        (panel_w - HELP_BODY_PAD_X * 2.0).max(40.0),
        body_h,
    );
    let btn_h = 30.0_f32;
    let close_w = 120.0_f32.min((panel_w - HELP_BODY_PAD_X * 2.0).max(60.0));
    let btn_y = panel.bottom() - HELP_FOOTER_H + (HELP_FOOTER_H - btn_h) * 0.5;
    let close_btn = Rect::new(panel.right() - HELP_BODY_PAD_X - close_w, btn_y, close_w, btn_h);

    HelpLayout {
        panel,
        header,
        body,
        close_btn,
    }
}

/// Returns the logical hit rect of the `[Close (Esc)]` button inside the centered `:help` modal.
pub fn help_close_hit_rect(logical_width: f32, logical_height: f32) -> Rect {
    compute_help_layout(logical_width, logical_height).close_btn
}

#[inline]
fn right_bar_panel_rect(logical_width: f32, logical_height: f32, show: bool) -> Option<Rect> {
    if !show || logical_width < 220.0 || logical_height < 120.0 {
        return None;
    }
    const ACTION_COUNT: usize = 14;
    let bar_w = 56.0_f32;
    let pad = 4.0_f32;
    let gap = 3.0_f32;
    let usable_h = (logical_height - STATUSLINE_HEIGHT - 16.0).max(80.0);
    let btn_h = ((usable_h - pad * 2.0 - gap * (ACTION_COUNT - 1) as f32) / ACTION_COUNT as f32)
        .clamp(16.0, 26.0);
    let total_h = pad * 2.0 + btn_h * ACTION_COUNT as f32 + gap * (ACTION_COUNT - 1) as f32;
    let bx = (logical_width - bar_w - 6.0).max(4.0);
    let by = (((logical_height - STATUSLINE_HEIGHT) - total_h) * 0.5).max(8.0);
    Some(Rect::new(bx, by, bar_w, total_h))
}

/// Computes the exact logical panel & button hit rects for the docked Right-Side Action Bar
/// (shown by default in Casual Mode, toggleable in `:settings`).
pub fn right_bar_hit_rects(
    logical_width: f32,
    logical_height: f32,
    show: bool,
) -> Option<(Rect, Vec<RightBarHitRect>)> {
    let panel = right_bar_panel_rect(logical_width, logical_height, show)?;
    const ACTIONS: [RightBarAction; 14] = [
        RightBarAction::Save,
        RightBarAction::Undo,
        RightBarAction::Redo,
        RightBarAction::Search,
        RightBarAction::Toc,
        RightBarAction::Snip,
        RightBarAction::Pages,
        RightBarAction::Stamps,
        RightBarAction::Split,
        RightBarAction::InvertPaper,
        RightBarAction::Rotate,
        RightBarAction::Revert,
        RightBarAction::Settings,
        RightBarAction::Help,
    ];
    let bar_w = panel.w;
    let pad = 4.0_f32;
    let gap = 3.0_f32;
    let usable_h = (logical_height - STATUSLINE_HEIGHT - 16.0).max(80.0);
    let btn_h = ((usable_h - pad * 2.0 - gap * (ACTIONS.len() - 1) as f32) / ACTIONS.len() as f32)
        .clamp(16.0, 26.0);
    let bx = panel.x;
    let by = panel.y;
    let mut hits = Vec::with_capacity(ACTIONS.len());
    for (i, act) in ACTIONS.iter().enumerate() {
        hits.push(RightBarHitRect {
            rect: Rect::new(
                bx + pad,
                by + pad + i as f32 * (btn_h + gap),
                bar_w - pad * 2.0,
                btn_h,
            ),
            action: *act,
        });
    }
    Some((panel, hits))
}

/// Computes the logical panel & item hit rects for the right-side PDF Outline / TOC & Marks sidebar.
pub fn toc_sidebar_hit_rects(
    logical_width: f32,
    logical_height: f32,
    show_right_bar: bool,
    outline: &[OutlineDisplayEntry],
    marks: &[(char, usize)],
    scroll: usize,
) -> (Rect, Vec<TocHitRect>) {
    let right_margin = if show_right_bar { 68.0 } else { 8.0 };
    let panel_w = 246.0_f32.min((logical_width - right_margin - 20.0).max(140.0));
    let usable_h = (logical_height - STATUSLINE_HEIGHT - 16.0).max(120.0);
    let px = (logical_width - right_margin - panel_w).max(8.0);
    let py = 8.0_f32;
    let panel = Rect::new(px, py, panel_w, usable_h);

    let mut hits = Vec::new();
    let close_rect = Rect::new(panel.right() - 28.0, py + 6.0, 22.0, 22.0);
    hits.push(TocHitRect {
        rect: close_rect,
        action: TocHit::Close,
    });

    let mut cy = py + 36.0;
    let row_h = 22.0_f32;
    if !marks.is_empty() {
        cy += 18.0; // "MARKS" section header
        for &(_ch, pidx) in marks.iter().take(6) {
            if cy + row_h > panel.bottom() - 8.0 {
                break;
            }
            hits.push(TocHitRect {
                rect: Rect::new(px + 6.0, cy, panel_w - 12.0, row_h),
                action: TocHit::MarkPage(pidx),
            });
            cy += row_h + 2.0;
        }
        cy += 6.0;
    }
    cy += 18.0; // "OUTLINE" section header
    for entry in outline.iter().skip(scroll) {
        if cy + row_h > panel.bottom() - 8.0 {
            break;
        }
        hits.push(TocHitRect {
            rect: Rect::new(px + 6.0, cy, panel_w - 12.0, row_h),
            action: TocHit::OutlinePage(entry.page_index),
        });
        cy += row_h + 2.0;
    }
    (panel, hits)
}

/// Computes the logical panel & button hit rects for the `:pages` Page Organizer modal.
pub fn page_org_hit_rects(
    logical_width: f32,
    logical_height: f32,
    page_count: usize,
) -> (Rect, Vec<PageOrgHitRect>) {
    let usable_h = (logical_height - STATUSLINE_HEIGHT).max(160.0);
    let panel_w = (logical_width - 48.0).clamp(360.0, 580.0);
    let hdr_h = 40.0_f32;
    let ftr_h = 44.0_f32;
    let row_h = 30.0_f32;
    let gap = 4.0_f32;
    let max_visible = (((usable_h - 48.0 - hdr_h - ftr_h) / (row_h + gap)).floor() as usize).clamp(1, 14);
    let shown = page_count.min(max_visible).max(1);
    let panel_h = hdr_h + 16.0 + shown as f32 * (row_h + gap) + ftr_h;
    let px = ((logical_width - panel_w) * 0.5).max(8.0);
    let py = ((usable_h - panel_h) * 0.5).max(8.0);
    let panel = Rect::new(px, py, panel_w, panel_h);

    let mut hits = Vec::new();
    let mut cy = py + hdr_h + 8.0;
    for i in 0..page_count.min(max_visible) {
        let rx = px + 12.0;
        let rw = panel_w - 24.0;
        let del_w = 40.0_f32;
        let add_w = 50.0_f32;
        let rot_w = 46.0_f32;
        let btn_gap = 4.0_f32;
        let del_x = rx + rw - del_w;
        let add_x = del_x - btn_gap - add_w;
        let rcw_x = add_x - btn_gap - rot_w;
        let rccw_x = rcw_x - btn_gap - rot_w;
        let jump_w = (rccw_x - btn_gap - rx).max(60.0);

        hits.push(PageOrgHitRect {
            rect: Rect::new(rx, cy, jump_w, row_h),
            action: PageOrgHit::Jump(i),
        });
        hits.push(PageOrgHitRect {
            rect: Rect::new(rccw_x, cy + 2.0, rot_w, row_h - 4.0),
            action: PageOrgHit::RotateCcw(i),
        });
        hits.push(PageOrgHitRect {
            rect: Rect::new(rcw_x, cy + 2.0, rot_w, row_h - 4.0),
            action: PageOrgHit::RotateCw(i),
        });
        hits.push(PageOrgHitRect {
            rect: Rect::new(add_x, cy + 2.0, add_w, row_h - 4.0),
            action: PageOrgHit::InsertAfter(i),
        });
        hits.push(PageOrgHitRect {
            rect: Rect::new(del_x, cy + 2.0, del_w, row_h - 4.0),
            action: PageOrgHit::Delete(i),
        });
        cy += row_h + gap;
    }

    let close_rect = Rect::new(panel.right() - 112.0, panel.bottom() - 36.0, 100.0, 26.0);
    hits.push(PageOrgHitRect {
        rect: close_rect,
        action: PageOrgHit::Close,
    });
    (panel, hits)
}

/// Computes the logical panel & button hit rects for the `:stamps` Reusable Stamps & Signatures picker.
pub fn stamp_popover_hit_rects(
    logical_width: f32,
    logical_height: f32,
    stamp_count: usize,
) -> (Rect, Vec<StampHitRect>) {
    let usable_h = (logical_height - STATUSLINE_HEIGHT).max(160.0);
    let panel_w = 264.0_f32.min((logical_width - 32.0).max(180.0));
    let hdr_h = 34.0_f32;
    let row_h = 26.0_f32;
    let gap = 4.0_f32;
    let ftr_h = 38.0_f32;
    let visible = stamp_count.min(10).max(1);
    let panel_h = hdr_h + 12.0 + visible as f32 * (row_h + gap) + ftr_h;
    let px = ((logical_width - panel_w) * 0.5).max(8.0);
    let py = ((usable_h - panel_h) * 0.5).max(8.0);
    let panel = Rect::new(px, py, panel_w, panel_h);

    let mut hits = Vec::new();
    hits.push(StampHitRect {
        rect: Rect::new(panel.right() - 28.0, py + 6.0, 22.0, 22.0),
        action: StampHit::Close,
    });
    let mut cy = py + hdr_h + 6.0;
    for i in 0..stamp_count.min(10) {
        hits.push(StampHitRect {
            rect: Rect::new(px + 10.0, cy, panel_w - 20.0, row_h),
            action: StampHit::Pick(i),
        });
        cy += row_h + gap;
    }
    hits.push(StampHitRect {
        rect: Rect::new(px + 10.0, panel.bottom() - 32.0, panel_w - 20.0, 24.0),
        action: StampHit::SaveCurrent,
    });
    (panel, hits)
}

/// Computes the floating `[Copy PNG | Place Right | Ask AI | X]` action bar right below a snipped region.
pub fn snip_menu_hit_rects(
    vp: ViewportTransform,
    doc: &Document,
    page_index: usize,
    snip_rect_page: Rect,
) -> Option<(Rect, Vec<SnipMenuHitRect>)> {
    if page_index >= doc.pages.len() {
        return None;
    }
    let tl = vp.page_to_screen_in_doc(doc, page_index, Point::new(snip_rect_page.x, snip_rect_page.y));
    let br = vp.page_to_screen_in_doc(
        doc,
        page_index,
        Point::new(snip_rect_page.right(), snip_rect_page.bottom()),
    );
    let sr = Rect::from_ltrb(tl.x, tl.y, br.x, br.y);

    let btns: [(SnipMenuHit, f32); 5] = [
        (SnipMenuHit::CopyPng, 66.0),
        (SnipMenuHit::PlaceRight, 76.0),
        (SnipMenuHit::NewPageWith, 72.0),
        (SnipMenuHit::AskAi, 54.0),
        (SnipMenuHit::Cancel, 24.0),
    ];
    let pad = 4.0_f32;
    let gap = 3.0_f32;
    let btn_h = 24.0_f32;
    let bar_w = pad * 2.0
        + btns.iter().map(|(_, w)| *w).sum::<f32>()
        + gap * (btns.len() - 1) as f32;
    let bar_h = pad * 2.0 + btn_h;
    let bx = (sr.x + (sr.w - bar_w) * 0.5).clamp(8.0, (vp.width - bar_w - 8.0).max(8.0));
    let mut by = sr.bottom() + 6.0;
    if by + bar_h > vp.height - STATUSLINE_HEIGHT - 8.0 {
        by = (sr.y - bar_h - 6.0).max(8.0);
    }
    let panel = Rect::new(bx, by, bar_w, bar_h);
    let mut hits = Vec::with_capacity(btns.len());
    let mut cx = bx + pad;
    for (act, bw) in btns {
        hits.push(SnipMenuHitRect {
            rect: Rect::new(cx, by + pad, bw, btn_h),
            action: act,
        });
        cx += bw + gap;
    }
    Some((panel, hits))
}

/// CPU-rendered `tiny-skia` implementation of `Canvas` using a two-layer static cache + dynamic overlay:
/// - `page_scene_pixmap`: cached page scene without committed ink/shapes or UI chrome (background, drop shadow,
///   PDF tiles via `scaled_tiles`, guides, text selection highlights, fields & text, search matches, hints)
/// - `base_pixmap`: `page_scene_pixmap` + committed strokes/shapes + UI chrome (Pen palette, `:copen`, `:settings`,
///   `:help`, `:` suggestions, statusline); supports sub-millisecond localized ink/eraser patch repaints
/// - `composited_pixmap`: working framebuffer (`base_pixmap` + dynamic overlays)
const MAX_CACHED_PAGES_BGRA: usize = 4;
const MAX_PAGE_BGRA_BYTES: usize = 28 * 1024 * 1024;
const PAGE_TILE_PX: u32 = 512;
const MAX_CACHED_TILE_CHUNKS: usize = 48;
const MAX_TILE_CHUNK_BYTES: usize = 48 * 1024 * 1024;

struct CachedPageBgra {
    page_index: usize,
    content_key: u64,
    base_content_key: u64,
    scale_px: f32,
    width: u32,
    height: u32,
    pad_px: i32,
    bgra: Vec<u8>,
}

struct CachedPageTileBgra {
    page_index: usize,
    content_key: u64,
    tile_x: u32,
    tile_y: u32,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

struct CachedStripBgra {
    key: u64,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

/// - `patch_pixmap`: reusable scratch sub-pixmap for localized ink/eraser patch compositing
/// - `scaled_tiles`: bounded LRU cache of pre-scaled opaque PDF page bitmaps for 120+ FPS scrolling
/// - `page_bgra_cache`: pre-composited per-page BGRA cache for 500–2,000+ FPS panning & live zooming
/// - `page_tile_bgra_cache`: 512x512 tiled BGRA cache for 500–2,000+ FPS zoomed-in scrolling/panning
/// - `bgra_cache`: full pre-converted premultiplied BGRA buffer for fast Wayland `wl_shm` slot fills
pub struct TinySkiaCanvas {
    page_scene_pixmap: Option<Pixmap>,
    base_pixmap: Option<Pixmap>,
    composited_pixmap: Option<Pixmap>,
    patch_pixmap: Option<Pixmap>,
    scaled_tiles: Vec<((usize, u32, u32, usize, u16, bool), Pixmap)>,
    decoded_placed_images: Vec<((usize, String), Pixmap)>,
    page_bgra_cache: Vec<CachedPageBgra>,
    page_tile_bgra_cache: Vec<CachedPageTileBgra>,
    /// Bounded LRU cache (cap 16) for Right Inspector `PAGES` hover miniature thumbnails.
    page_thumb_cache: Vec<((usize, u64), Pixmap)>,
    toolbar_bgra_cache: Option<CachedStripBgra>,
    right_bar_bgra_cache: Option<CachedStripBgra>,
    statusline_bgra_cache: Option<CachedStripBgra>,
    cursor_patch_pixmap: Option<Pixmap>,
    scratch_tile_pixmap: Option<Pixmap>,
    scale_x_lut: Vec<usize>,
    bgra_cache: Vec<u8>,
    last_scene_key: Option<u64>,
    last_chrome_key: Option<u64>,
    last_pan_pos: Option<(f32, f32)>,
    last_zoom: Option<f32>,
    last_pan_doc_rev: Option<u64>,
    last_ink_revision: u64,
    last_doc_dirty: bool,
    prev_dynamic_damage: Option<DamageRect>,
    overflowed_fields: Vec<(usize, FieldId)>,
    pub font_atlas: FontAtlas,
}

impl Default for TinySkiaCanvas {
    fn default() -> Self {
        Self::new()
    }
}

impl TinySkiaCanvas {
    pub fn new() -> Self {
        Self::with_font_atlas(FontAtlas::new(None))
    }

    pub fn with_default_font_path(path: Option<&Path>) -> Self {
        Self::with_font_atlas(FontAtlas::new(path))
    }

    /// Clears all document/page/tile render caches when switching tabs while keeping `font_atlas`
    /// and scratch buffers hot.
    pub fn clear_document_caches(&mut self) {
        self.scaled_tiles.clear();
        self.decoded_placed_images.clear();
        self.page_bgra_cache.clear();
        self.page_tile_bgra_cache.clear();
        self.page_thumb_cache.clear();
        self.toolbar_bgra_cache = None;
        self.right_bar_bgra_cache = None;
        self.statusline_bgra_cache = None;
        self.last_scene_key = None;
        self.last_chrome_key = None;
        self.last_pan_pos = None;
        self.last_zoom = None;
        self.last_pan_doc_rev = None;
        self.last_ink_revision = 0;
        self.prev_dynamic_damage = None;
        self.overflowed_fields.clear();
    }

    pub fn with_font_atlas(font_atlas: FontAtlas) -> Self {
        Self {
            page_scene_pixmap: None,
            base_pixmap: None,
            composited_pixmap: None,
            patch_pixmap: None,
            scaled_tiles: Vec::new(),
            decoded_placed_images: Vec::new(),
            page_bgra_cache: Vec::new(),
            page_tile_bgra_cache: Vec::new(),
            page_thumb_cache: Vec::new(),
            toolbar_bgra_cache: None,
            right_bar_bgra_cache: None,
            statusline_bgra_cache: None,
            cursor_patch_pixmap: None,
            scratch_tile_pixmap: None,
            scale_x_lut: Vec::new(),
            bgra_cache: Vec::new(),
            last_scene_key: None,
            last_chrome_key: None,
            last_pan_pos: None,
            last_zoom: None,
            last_pan_doc_rev: None,
            last_ink_revision: 0,
            last_doc_dirty: false,
            prev_dynamic_damage: None,
            overflowed_fields: Vec::new(),
            font_atlas,
        }
    }

    pub fn palette_hit_rects(width: u32, height: u32) -> Vec<PaletteButtonRect> {
        palette_hit_rects(width, height)
    }

    pub fn settings_hit_rects(
        logical_width: f32,
        logical_height: f32,
        row_count: usize,
    ) -> Vec<SettingsHitRect> {
        settings_hit_rects(logical_width, logical_height, row_count)
    }

    pub fn command_suggest_hit_rects(
        logical_width: f32,
        logical_height: f32,
        count: usize,
    ) -> Vec<CommandSuggestHitRect> {
        command_suggest_hit_rects(logical_width, logical_height, count)
    }

    pub fn help_close_hit_rect(logical_width: f32, logical_height: f32) -> Rect {
        help_close_hit_rect(logical_width, logical_height)
    }
}

impl Canvas for TinySkiaCanvas {
    fn render_frame(
        &mut self,
        buf: &mut [u8],
        phys_w: u32,
        phys_h: u32,
        state: &RenderState<'_>,
    ) -> DamageRect {
        let needed_bytes = (phys_w as usize)
            .saturating_mul(phys_h as usize)
            .saturating_mul(4);
        if phys_w == 0 || phys_h == 0 || buf.len() < needed_bytes {
            return DamageRect::empty();
        }

        let sf = if state.scale_factor.is_finite() {
            state.scale_factor.max(1.0)
        } else {
            1.0
        };
        let logical_w = phys_w as f32 / sf;
        let logical_h = phys_h as f32 / sf;
        let vp = ViewportTransform::new_logical(
            logical_w,
            logical_h,
            state.zoom,
            state.pan_x,
            state.pan_y,
        )
        .with_smart_spread(state.extras.smart_spread);

        let scene_key = compute_scene_key(phys_w, phys_h, sf, state);
        let chrome_key = compute_chrome_key(phys_w, phys_h, sf, state);
        let size_matches = self
            .page_scene_pixmap
            .as_ref()
            .is_some_and(|pm| pm.width() == phys_w && pm.height() == phys_h)
            && self
                .base_pixmap
                .as_ref()
                .is_some_and(|pm| pm.width() == phys_w && pm.height() == phys_h)
            && self
                .composited_pixmap
                .as_ref()
                .is_some_and(|pm| pm.width() == phys_w && pm.height() == phys_h)
            && self.bgra_cache.len() == needed_bytes;

        let scene_hit = size_matches && self.last_scene_key == Some(scene_key);
        let chrome_hit = scene_hit && self.last_chrome_key == Some(chrome_key);
        let ink_matches = chrome_hit && self.last_ink_revision == state.doc.ink_revision;
        let pan_changed = self
            .last_pan_pos
            .is_some_and(|(px, py)| (px - state.pan_x).abs() > 1e-4 || (py - state.pan_y).abs() > 1e-4);
        let zoom_changed = self
            .last_zoom
            .is_some_and(|z| (z - state.zoom).abs() > 1e-4);

        let no_blocking_overlays = !state.settings_open
            && !state.help_open
            && !state.copen_open
            && !state.color_picker_open
            && !state.extras.toc_open
            && !state.extras.pages_open
            && !state.extras.stamps_open
            && !state.extras.stamp_editor_open
            && !state.extras.search_bar_open
            && !state.extras.close_confirm_open
            && !state.extras.bookmark_editor_open
            && !state.extras.layers_panel_open
            && !state.extras.quick_switcher_open
            && !state.extras.signature_pad_open
            && state.extras.crop_choice_popover.is_none()
            && state.extras.pending_crop_outward_preview.is_none()
            && state.extras.hovered_inspector_page.is_none()
            && state.extras.pending_snip.is_none()
            && state.extras.snip_draft_rect.is_none()
            && state.extras.draft_field_rect.is_none()
            && state.extras.active_stamp_name.is_none()
            && state.active_margin_drag.is_none()
            && state.active_stroke.is_none()
            && state.draft_shape.is_none()
            && state.selection_rect.is_none()
            && state.pinned_popover_field.is_none()
            && state.quick_actions_anchor.is_none()
            && !(state.mode == RenderMode::Command && !state.command_suggestions.is_empty());

        // Fast Path Z: 500–2,000+ FPS Live Pinch / Ctrl+Scroll Zoom Engine!
        // Scales cached per-page BGRA bitmaps with an integer fixed-point viewport-clipped blitter
        // + cached UI chrome strips so live zooming NEVER re-rasterizes tiny-skia or allocates huge
        // scaled pixmaps on intermediate zoom frames!
        let zoom_fast_eligible = !ink_matches
            && zoom_changed
            && self.last_pan_doc_rev == Some(state.doc.revision)
            && size_matches
            && no_blocking_overlays;

        if zoom_fast_eligible {
            if let Some(dmg) = self.render_zoom_fast_path(
                buf, phys_w, phys_h, logical_w, logical_h, sf, vp, state,
            ) {
                self.last_pan_pos = Some((state.pan_x, state.pan_y));
                self.last_zoom = Some(state.zoom);
                self.last_pan_doc_rev = Some(state.doc.revision);
                self.last_scene_key = None;
                self.last_chrome_key = None;
                self.prev_dynamic_damage = None;
                return dmg;
            }
        }

        // Fast Path P: 500–3,000+ FPS Zero-Re-Rasterization Pan / Scroll Engine (at ANY zoom!).
        // Uses whole-page BGRA cache at normal zoom and 512x512 viewport-culled tiled BGRA cache
        // when zoomed in so scrolling/panning at 2x–5x zoom stays >= 500–2,000+ FPS!
        let pan_fast_eligible = !ink_matches
            && !zoom_changed
            && pan_changed
            && self.last_pan_doc_rev == Some(state.doc.revision)
            && size_matches
            && no_blocking_overlays;

        if pan_fast_eligible {
            if let Some(dmg) = self.render_pan_fast_path(
                buf, phys_w, phys_h, logical_w, logical_h, sf, vp, state,
            ) {
                self.last_pan_pos = Some((state.pan_x, state.pan_y));
                self.last_zoom = Some(state.zoom);
                self.last_pan_doc_rev = Some(state.doc.revision);
                // Mark full-scene cache stale so the first non-pan frame cleanly syncs base_pixmap
                self.last_scene_key = None;
                self.last_chrome_key = None;
                self.prev_dynamic_damage = None;
                return dmg;
            }
        }

        if !size_matches {
            self.page_scene_pixmap = Pixmap::new(phys_w, phys_h);
            self.base_pixmap = Pixmap::new(phys_w, phys_h);
            self.composited_pixmap = Pixmap::new(phys_w, phys_h);
            self.bgra_cache.resize(needed_bytes, 0);
            self.last_scene_key = None;
            self.last_chrome_key = None;
            self.last_pan_pos = None;
            self.last_zoom = None;
            self.last_pan_doc_rev = None;
            self.last_ink_revision = 0;
            self.last_doc_dirty = false;
            self.prev_dynamic_damage = None;
        }

        let (Some(page_scene_pixmap), Some(base_pixmap), Some(composited_pixmap)) = (
            self.page_scene_pixmap.as_mut(),
            self.base_pixmap.as_mut(),
            self.composited_pixmap.as_mut(),
        ) else {
            return DamageRect::empty();
        };

        let font_atlas = &self.font_atlas;
        let scaled_tiles = &mut self.scaled_tiles;
        let decoded_placed_images = &mut self.decoded_placed_images;
        let page_thumb_cache = &mut self.page_thumb_cache;
        let usable_h_px = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf)
            .ceil()
            .clamp(0.0, phys_h as f32) as u32;

        // Fast Path A: Static scene + chrome + committed ink completely unchanged.
        if ink_matches {
            let prev_dmg = self
                .prev_dynamic_damage
                .map(|d| clamp_damage(d, phys_w, phys_h))
                .unwrap_or_else(DamageRect::empty);
            if !prev_dmg.is_empty() {
                restore_damage_region(composited_pixmap, base_pixmap, prev_dmg);
            }

            let mut extra_dmg = DamageRect::empty();
            if self.last_doc_dirty != state.doc.dirty {
                let status_dmg = redraw_statusline_region(
                    base_pixmap,
                    composited_pixmap,
                    font_atlas,
                    logical_w,
                    logical_h,
                    sf,
                    phys_w,
                    phys_h,
                    state,
                );
                extra_dmg = extra_dmg.union(status_dmg);
                self.last_doc_dirty = state.doc.dirty;
            }

            let cur_dmg = draw_dynamic_overlays(
                composited_pixmap,
                base_pixmap,
                font_atlas,
                page_thumb_cache,
                vp,
                phys_w,
                phys_h,
                logical_w,
                logical_h,
                sf,
                state,
                &self.overflowed_fields,
            );
            let total_dmg = clamp_damage(prev_dmg.union(extra_dmg).union(cur_dmg), phys_w, phys_h);

            if !total_dmg.is_empty() {
                convert_rgba_to_bgra_region(
                    &mut self.bgra_cache,
                    composited_pixmap.data(),
                    phys_w,
                    phys_h,
                    total_dmg,
                );
            }
            buf[..needed_bytes].copy_from_slice(&self.bgra_cache[..needed_bytes]);
            self.prev_dynamic_damage = Some(cur_dmg);
            return total_dmg;
        }

        // Fast Path B: Only committed ink/shapes changed on a single page -> localized patch repaint!
        if scene_hit && chrome_hit {
            if let Some((dirty_page, mut dirty_page_rect)) =
                state.doc.ink_dirty_since(self.last_ink_revision)
            {
                let modals_blocking = state.settings_open
                    || state.help_open
                    || (state.mode == RenderMode::Command && !state.command_suggestions.is_empty());

                if !modals_blocking {
                    let prev_dmg = self
                        .prev_dynamic_damage
                        .map(|d| clamp_damage(d, phys_w, phys_h))
                        .unwrap_or_else(DamageRect::empty);

                    let visible = vp.visible_pages(state.doc);
                    let mut ink_dmg = DamageRect::empty();
                    let mut fallback_full_ink = false;

                    if visible.contains(&dirty_page) {
                        if let Some(page) = state.doc.pages.get(dirty_page) {
                            let proj = PageProjector::for_page(vp, state.doc, dirty_page, sf);
                            let inflate_px = (4.0 * sf).ceil();
                            let mut dirty_px = rect_to_damage(
                                proj.rect(dirty_page_rect),
                                inflate_px,
                                phys_w,
                                usable_h_px,
                            );

                            // If the dirty patch touches `:copen`, fall back to full ink+chrome rebuild
                            // so panel compositing remains pixel-exact.
                            if state.copen_open && !dirty_px.is_empty() {
                                let copen_top =
                                    ((logical_h - STATUSLINE_HEIGHT) * 0.58).max(0.0) * sf;
                                if (dirty_px.y + dirty_px.h) as f32 > copen_top {
                                    fallback_full_ink = true;
                                }
                            }

                            if !fallback_full_ink && !dirty_px.is_empty() {
                                let mut need_redraw_legacy_palette = false;
                                let mut need_redraw_left_rail = false;
                                let mut need_redraw_right_inspector = false;

                                if state.extras.use_docked_chrome {
                                    if state.extras.show_left_rail {
                                        let (lr_panel, lr_tab) = left_rail_panel_and_tab_rects(
                                            logical_w,
                                            logical_h,
                                            state.toolbar_folded,
                                        );
                                        let lp_px =
                                            rect_to_clip_damage(lr_panel, sf, phys_w, usable_h_px);
                                        let lt_px =
                                            rect_to_clip_damage(lr_tab, sf, phys_w, usable_h_px);
                                        if damage_intersects(dirty_px, lp_px)
                                            || damage_intersects(dirty_px, lt_px)
                                        {
                                            need_redraw_left_rail = true;
                                        }
                                    }
                                    if state.extras.show_right_bar {
                                        let (rp_panel, rp_tab) = right_inspector_panel_and_tab_rects(
                                            logical_w,
                                            logical_h,
                                            state.extras.right_panel_folded,
                                            state.extras.right_panel_width,
                                            state.extras.right_panel_popped_out,
                                            state.extras.right_panel_float_size,
                                        );
                                        let rp_px =
                                            rect_to_clip_damage(rp_panel, sf, phys_w, usable_h_px);
                                        let rt_px =
                                            rect_to_clip_damage(rp_tab, sf, phys_w, usable_h_px);
                                        if damage_intersects(dirty_px, rp_px)
                                            || damage_intersects(dirty_px, rt_px)
                                        {
                                            need_redraw_right_inspector = true;
                                        }
                                        if state.color_picker_open
                                            && !state.extras.right_panel_folded
                                        {
                                            fallback_full_ink = true;
                                        }
                                    }
                                } else {
                                    let eff_folded =
                                        state.mode != RenderMode::Pen || state.toolbar_folded;
                                    let layout = compute_pen_palette_layout_full(
                                        logical_w.round().max(1.0) as u32,
                                        logical_h.round().max(1.0) as u32,
                                        state.toolbar_cols,
                                        state.toolbar_color_rows,
                                        state.toolbar_y_offset,
                                        eff_folded,
                                        state.palette_colors.len(),
                                    );
                                    let pal_px = rect_to_damage(
                                        scale_rect(layout.panel, sf),
                                        6.0 * sf,
                                        phys_w,
                                        usable_h_px,
                                    );
                                    if damage_intersects(dirty_px, pal_px) {
                                        dirty_px = clamp_damage(
                                            dirty_px.union(pal_px),
                                            phys_w,
                                            usable_h_px,
                                        );
                                        need_redraw_legacy_palette = true;
                                        // Expand page-space intersection query to cover the palette area.
                                        let tl = vp.screen_to_page_in_doc(
                                            state.doc,
                                            dirty_page,
                                            Point::new(
                                                dirty_px.x as f32 / sf,
                                                dirty_px.y as f32 / sf,
                                            ),
                                        );
                                        let br = vp.screen_to_page_in_doc(
                                            state.doc,
                                            dirty_page,
                                            Point::new(
                                                (dirty_px.x + dirty_px.w) as f32 / sf,
                                                (dirty_px.y + dirty_px.h) as f32 / sf,
                                            ),
                                        );
                                        dirty_page_rect =
                                            dirty_page_rect.union(&Rect::from_points(tl, br));
                                    }
                                }

                                if !fallback_full_ink {
                                    let pw = dirty_px.w as u32;
                                    let ph = dirty_px.h as u32;
                                    let reuse = self
                                        .patch_pixmap
                                        .as_ref()
                                        .is_some_and(|pm| pm.width() == pw && pm.height() == ph);
                                    if !reuse {
                                        self.patch_pixmap = Pixmap::new(pw, ph);
                                    }

                                    if let Some(patch_pm) = self.patch_pixmap.as_mut() {
                                        // 1. Restore old dynamic overlay region before mutating base_pixmap.
                                        if !prev_dmg.is_empty() {
                                            restore_damage_region(
                                                composited_pixmap,
                                                base_pixmap,
                                                prev_dmg,
                                            );
                                        }

                                        // 2. Copy ONLY dirty_px from page_scene_pixmap into scratch patch.
                                        copy_rect_between_pixmaps(
                                            patch_pm,
                                            0,
                                            0,
                                            page_scene_pixmap,
                                            dirty_px.x,
                                            dirty_px.y,
                                            dirty_px.w,
                                            dirty_px.h,
                                        );

                                        // 3. Draw ONLY intersecting strokes & shapes onto scratch patch.
                                        let patch_proj =
                                            proj.shifted(-(dirty_px.x as f32), -(dirty_px.y as f32));
                                        let is_active_page = dirty_page == state.page_index;
                                        let is_hover_page = dirty_page == state.hover_page_index;
                                        draw_page_ink_filtered(
                                            patch_pm,
                                            font_atlas,
                                            page,
                                            patch_proj,
                                            is_active_page,
                                            is_hover_page,
                                            state,
                                            Some(dirty_page_rect),
                                        );

                                        // 4. Copy scratch patch row-by-row back into base_pixmap.
                                        copy_rect_between_pixmaps(
                                            base_pixmap,
                                            dirty_px.x,
                                            dirty_px.y,
                                            patch_pm,
                                            0,
                                            0,
                                            dirty_px.w,
                                            dirty_px.h,
                                        );

                                        // 5. Restore docked Left Tool Rail / Right Inspector cleanly on top
                                        //    (NEVER draw the old deleted floating Pen palette in docked mode!).
                                        if need_redraw_left_rail {
                                            let (lr_panel, lr_tab) = left_rail_panel_and_tab_rects(
                                                logical_w,
                                                logical_h,
                                                state.toolbar_folded,
                                            );
                                            if let Some(tb) = &self.toolbar_bgra_cache {
                                                let lp_px = rect_to_clip_damage(
                                                    lr_panel,
                                                    sf,
                                                    phys_w,
                                                    usable_h_px,
                                                );
                                                let lt_px = rect_to_clip_damage(
                                                    lr_tab,
                                                    sf,
                                                    phys_w,
                                                    usable_h_px,
                                                );
                                                let r1 = intersect_damage(dirty_px, lp_px);
                                                let r2 = intersect_damage(dirty_px, lt_px);
                                                blit_bgra_buf_replace_rect_rgba_pixmap(
                                                    base_pixmap,
                                                    &tb.bgra,
                                                    tb.width,
                                                    tb.height,
                                                    tb.x,
                                                    tb.y,
                                                    r1,
                                                );
                                                blit_bgra_buf_replace_rect_rgba_pixmap(
                                                    base_pixmap,
                                                    &tb.bgra,
                                                    tb.width,
                                                    tb.height,
                                                    tb.x,
                                                    tb.y,
                                                    r2,
                                                );
                                            }
                                        }
                                        if need_redraw_right_inspector {
                                            let (rp_panel, rp_tab) =
                                                right_inspector_panel_and_tab_rects(
                                                    logical_w,
                                                    logical_h,
                                                    state.extras.right_panel_folded,
                                                    state.extras.right_panel_width,
                                                    state.extras.right_panel_popped_out,
                                                    state.extras.right_panel_float_size,
                                                );
                                            if let Some(rb) = &self.right_bar_bgra_cache {
                                                let rp_px = rect_to_clip_damage(
                                                    rp_panel,
                                                    sf,
                                                    phys_w,
                                                    usable_h_px,
                                                );
                                                let rt_px = rect_to_clip_damage(
                                                    rp_tab,
                                                    sf,
                                                    phys_w,
                                                    usable_h_px,
                                                );
                                                let r1 = intersect_damage(dirty_px, rp_px);
                                                let r2 = intersect_damage(dirty_px, rt_px);
                                                blit_bgra_buf_replace_rect_rgba_pixmap(
                                                    base_pixmap,
                                                    &rb.bgra,
                                                    rb.width,
                                                    rb.height,
                                                    rb.x,
                                                    rb.y,
                                                    r1,
                                                );
                                                blit_bgra_buf_replace_rect_rgba_pixmap(
                                                    base_pixmap,
                                                    &rb.bgra,
                                                    rb.width,
                                                    rb.height,
                                                    rb.x,
                                                    rb.y,
                                                    r2,
                                                );
                                            }
                                        }
                                        if need_redraw_legacy_palette {
                                            draw_pen_palette(
                                                base_pixmap,
                                                font_atlas,
                                                logical_w,
                                                logical_h,
                                                sf,
                                                state,
                                            );
                                        }

                                        // 6. Copy ONLY dirty_px into composited_pixmap.
                                        restore_damage_region(
                                            composited_pixmap,
                                            base_pixmap,
                                            dirty_px,
                                        );
                                        ink_dmg = dirty_px;
                                    } else {
                                        fallback_full_ink = true;
                                    }
                                }
                            }
                        }
                    } else if !prev_dmg.is_empty() {
                        restore_damage_region(composited_pixmap, base_pixmap, prev_dmg);
                    }

                    if !fallback_full_ink {
                        if self.last_doc_dirty != state.doc.dirty {
                            let status_dmg = redraw_statusline_region(
                                base_pixmap,
                                composited_pixmap,
                                font_atlas,
                                logical_w,
                                logical_h,
                                sf,
                                phys_w,
                                phys_h,
                                state,
                            );
                            ink_dmg = ink_dmg.union(status_dmg);
                            self.last_doc_dirty = state.doc.dirty;
                        }

                        let cur_dmg = draw_dynamic_overlays(
                            composited_pixmap,
                            base_pixmap,
                            font_atlas,
                            page_thumb_cache,
                            vp,
                            phys_w,
                            phys_h,
                            logical_w,
                            logical_h,
                            sf,
                            state,
                            &self.overflowed_fields,
                        );
                        let total_dmg =
                            clamp_damage(prev_dmg.union(ink_dmg).union(cur_dmg), phys_w, phys_h);

                        if !total_dmg.is_empty() {
                            convert_rgba_to_bgra_region(
                                &mut self.bgra_cache,
                                composited_pixmap.data(),
                                phys_w,
                                phys_h,
                                total_dmg,
                            );
                        }
                        buf[..needed_bytes].copy_from_slice(&self.bgra_cache[..needed_bytes]);
                        self.last_ink_revision = state.doc.ink_revision;
                        self.prev_dynamic_damage = Some(cur_dmg);
                        return total_dmg;
                    }
                }
            }
        }

        let visible_pages = vp.visible_pages(state.doc);

        // Rebuild Layer 1 (`page_scene_pixmap`) ONLY when `scene_key` changed (skips on ink/chrome edits!).
        if !scene_hit {
            self.overflowed_fields.clear();
            let theme = state.theme;

            // 1. Window / canvas background
            page_scene_pixmap.fill(to_color(theme.canvas_bg));

            // 2. Render ALL visible pages vertically (WITHOUT committed strokes/shapes or UI chrome)
            for &page_idx in &visible_pages {
                let Some(page) = state.doc.pages.get(page_idx) else {
                    continue;
                };
                let proj = PageProjector::for_page(vp, state.doc, page_idx, sf);
                let total_screen = proj.rect(page.total_rect());
                let pdf_rect = page.visible_pdf_rect();
                let pdf_screen = proj.rect(pdf_rect);

                // Drop shadow (skip heavy white-paper shadow on seamless GTK dynamic note pages)
                if !page.is_dynamic_note {
                    draw_drop_shadow(page_scene_pixmap, total_screen, theme.page_shadow, sf);
                }

                // Seamless paper surface (GTK window background for dynamic inter-/post-page notes)
                if page.is_dynamic_note {
                    fill_rect_replace(page_scene_pixmap, total_screen, theme.canvas_bg);
                    draw_obsidian_note_page_chrome(page_scene_pixmap, font_atlas, total_screen, theme, sf);
                } else {
                    let paper_bg = if state.extras.invert_paper {
                        theme.paper_dark_bg()
                    } else {
                        [255, 255, 255, 255]
                    };
                    fill_rect(page_scene_pixmap, total_screen, paper_bg);
                }

                // Optional page guides on BlankInserted pages, OR expanded-margin guides on Original pages
                let guide_dark = state.extras.invert_paper || (page.is_dynamic_note && theme.is_dark());
                match page.kind {
                    PageKind::BlankInserted { guide } => {
                        draw_page_guides(
                            page_scene_pixmap,
                            page,
                            proj,
                            guide,
                            state.doc.guide_spacing_pt,
                            guide_dark,
                            None,
                            None,
                        );
                    }
                    PageKind::Original { .. } => {
                        if page.margin_guide != PageGuide::Blank
                            && page.margins != crate::model::MarginExpansion::ZERO
                        {
                            let pdf_exclude = state
                                .page_tiles
                                .iter()
                                .any(|(idx, _, tw, th)| *idx == page_idx && *tw > 0 && *th > 0)
                                .then_some(pdf_rect);
                            draw_page_guides(
                                page_scene_pixmap,
                                page,
                                proj,
                                page.margin_guide,
                                state.doc.guide_spacing_pt,
                                state.extras.invert_paper,
                                None,
                                pdf_exclude,
                            );
                        }
                    }
                }

                // Cached PDF page bitmap (supports crop_uv, single-page rotation & Invert-Paper dark reading!)
                draw_page_tile(
                    page_scene_pixmap,
                    scaled_tiles,
                    page_idx,
                    pdf_screen,
                    page.crop_uv(),
                    page.rotation_deg,
                    state.extras.invert_paper,
                    theme,
                    state.page_tiles,
                );

                // Embedded Snip / Placed PNG/JPEG/SVG images on the page (rotation, crop_uv, opacity & Dark Invert!)
                draw_placed_images(
                    page_scene_pixmap,
                    decoded_placed_images,
                    state.doc,
                    page_idx,
                    page,
                    proj,
                    None,
                    state.extras.invert_paper,
                    theme,
                );

                // Browser-style translucent text selection highlight (over PDF tile so text stays crisp)
                if state.text_selection_page == Some(page_idx)
                    && !state.text_selection_rects.is_empty()
                {
                    let sel_col = with_alpha(theme.accent, 88);
                    for sel_r in state.text_selection_rects {
                        let sr = proj.rect(*sel_r);
                        fill_rect(page_scene_pixmap, sr, sel_col);
                    }
                }

                // Fillable Fields (always highlighted!) & pending ProposedFill overlays
                draw_fields(
                    page_scene_pixmap,
                    font_atlas,
                    page_idx,
                    page,
                    proj,
                    state,
                    &mut self.overflowed_fields,
                    None,
                );

                // Always-visible crisp GTK4 page-margin drag handles (75% at rest; 100% accent on hover/drag)
                draw_margin_handle_tabs(page_scene_pixmap, total_screen, theme, sf, None);

                // Browser-style exact character search match highlights (all visible pages; active = orange!)
                draw_page_search_matches(page_scene_pixmap, page_idx, proj, sf, state, None);
                draw_hint_badges(page_scene_pixmap, font_atlas, page, proj, state);
            }
        }

        // Rebuild Layer 2 (`base_pixmap`): copy cached `page_scene_pixmap` + draw committed ink + UI chrome.
        base_pixmap
            .data_mut()
            .copy_from_slice(page_scene_pixmap.data());

        for &page_idx in &visible_pages {
            let Some(page) = state.doc.pages.get(page_idx) else {
                continue;
            };
            let proj = PageProjector::for_page(vp, state.doc, page_idx, sf);
            let is_active_page = page_idx == state.page_index;
            let is_hover_page = page_idx == state.hover_page_index;
            draw_page_ink_filtered(
                base_pixmap,
                font_atlas,
                page,
                proj,
                is_active_page,
                is_hover_page,
                state,
                None,
            );
        }

        // 3. Docked Photoshop-style Left Tool Rail + Right Inspector (or legacy floating Pen bar in unit tests)
        if state.extras.use_docked_chrome {
            if state.extras.show_left_rail {
                let (lr_panel, lr_tab) =
                    left_rail_panel_and_tab_rects(logical_w, logical_h, state.toolbar_folded);
                let union_l = lr_panel.union(&lr_tab);
                let px_r = scale_rect(union_l, sf);
                let lx = px_r.x.floor().max(0.0) as i32;
                let ly = px_r.y.floor().max(0.0) as i32;
                let lw = (px_r.right().ceil() as i32 - lx + 2).max(1) as u32;
                let lh = (px_r.bottom().ceil() as i32 - ly + 2).max(1) as u32;
                let tb_key = compute_toolbar_strip_key(phys_w, phys_h, sf, state);
                let tb_hit = self
                    .toolbar_bgra_cache
                    .as_ref()
                    .is_some_and(|c| c.key == tb_key && c.width == lw && c.height == lh);
                if !tb_hit {
                    if let Some(mut pm) = Pixmap::new(lw, lh) {
                        draw_left_tool_rail_at(
                            &mut pm,
                            font_atlas,
                            logical_w,
                            logical_h,
                            sf,
                            state,
                            -(lx as f32),
                            -(ly as f32),
                        );
                        let mut bgra = vec![0u8; (lw as usize) * (lh as usize) * 4];
                        rgba_to_bgra_slice(&mut bgra, pm.data());
                        self.toolbar_bgra_cache = Some(CachedStripBgra {
                            key: tb_key,
                            x: lx,
                            y: ly,
                            width: lw,
                            height: lh,
                            bgra,
                        });
                    }
                }
                if let Some(tb) = &self.toolbar_bgra_cache {
                    let lp_px = rect_to_clip_damage(lr_panel, sf, phys_w, usable_h_px);
                    let lt_px = rect_to_clip_damage(lr_tab, sf, phys_w, usable_h_px);
                    blit_bgra_buf_replace_rect_rgba_pixmap(
                        base_pixmap, &tb.bgra, tb.width, tb.height, tb.x, tb.y, lp_px,
                    );
                    blit_bgra_buf_replace_rect_rgba_pixmap(
                        base_pixmap, &tb.bgra, tb.width, tb.height, tb.x, tb.y, lt_px,
                    );
                }
            }
            if state.extras.show_right_bar {
                let (rp_panel, rp_tab) = right_inspector_panel_and_tab_rects(
                    logical_w,
                    logical_h,
                    state.extras.right_panel_folded,
                    state.extras.right_panel_width,
                    state.extras.right_panel_popped_out,
                    state.extras.right_panel_float_size,
                );
                let union_r = if rp_panel.w > 0.0 {
                    rp_panel.union(&rp_tab)
                } else {
                    rp_tab
                };
                let rp_px = scale_rect(union_r, sf);
                let rx = rp_px.x.floor().max(0.0) as i32;
                let ry = rp_px.y.floor().max(0.0) as i32;
                let rw = (rp_px.right().ceil() as i32 - rx + 2).max(1) as u32;
                let rh = (rp_px.bottom().ceil() as i32 - ry + 2).max(1) as u32;
                let rb_key = compute_right_bar_strip_key(phys_w, phys_h, sf, state);
                let rb_hit = self
                    .right_bar_bgra_cache
                    .as_ref()
                    .is_some_and(|c| c.key == rb_key && c.width == rw && c.height == rh);
                if !rb_hit {
                    if let Some(mut pm) = Pixmap::new(rw, rh) {
                        draw_right_inspector_at(
                            &mut pm,
                            font_atlas,
                            logical_w,
                            logical_h,
                            sf,
                            state,
                            -(rx as f32),
                            -(ry as f32),
                        );
                        let mut bgra = vec![0u8; (rw as usize) * (rh as usize) * 4];
                        rgba_to_bgra_slice(&mut bgra, pm.data());
                        self.right_bar_bgra_cache = Some(CachedStripBgra {
                            key: rb_key,
                            x: rx,
                            y: ry,
                            width: rw,
                            height: rh,
                            bgra,
                        });
                    }
                }
                if let Some(rb) = &self.right_bar_bgra_cache {
                    let rp_dmg = rect_to_clip_damage(rp_panel, sf, phys_w, usable_h_px);
                    let rt_dmg = rect_to_clip_damage(rp_tab, sf, phys_w, usable_h_px);
                    blit_bgra_buf_replace_rect_rgba_pixmap(
                        base_pixmap, &rb.bgra, rb.width, rb.height, rb.x, rb.y, rp_dmg,
                    );
                    blit_bgra_buf_replace_rect_rgba_pixmap(
                        base_pixmap, &rb.bgra, rb.width, rb.height, rb.x, rb.y, rt_dmg,
                    );
                }
            }
            if state.color_picker_open && !state.extras.right_panel_folded {
                draw_color_picker_for_inspector(
                    base_pixmap,
                    font_atlas,
                    logical_w,
                    logical_h,
                    sf,
                    state,
                );
            }
        } else {
            draw_pen_palette(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
            if state.mode == RenderMode::Pen && !state.toolbar_folded && state.color_picker_open {
                draw_color_picker_popover(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
            }
            if state.extras.show_right_bar {
                draw_right_action_bar_at(
                    base_pixmap,
                    font_atlas,
                    logical_w,
                    logical_h,
                    sf,
                    state,
                    0.0,
                    0.0,
                );
            }
            if state.extras.toc_open {
                draw_toc_sidebar(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
            }
        }

        // 3e. Top floating Find bar (`Ctrl+F` / Find button / `/`) with live OCR & field results
        if state.extras.search_bar_open {
            draw_find_bar(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 4. `:copen` proposal review panel
        if state.copen_open {
            draw_copen_panel(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 4b. `:` command auto-suggestion popup
        if state.mode == RenderMode::Command && !state.command_suggestions.is_empty() {
            draw_command_suggestions(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 5. Statusline / command bar
        draw_statusline(base_pixmap, font_atlas, logical_w, logical_h, sf, state);

        // 6. Centered interactive `:settings` modal overlay
        if state.settings_open {
            draw_settings_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6a. Interactive Pressure Curve modal popup (renders cleanly above `:settings`)
        if state.extras.pressure_curve_open {
            draw_pressure_curve_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6b. Centered `:pages` Page Organizer modal
        if state.extras.pages_open {
            draw_pages_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6c. Centered `:stamps` Reusable Stamps & Signatures popover
        if state.extras.stamps_open {
            draw_stamps_popover(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6d. Centered Stamp Creator / Editor modal (outline icon selector + name)
        if state.extras.stamp_editor_open {
            draw_stamp_editor_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6e. Centered Bookmark Rename / Add modal
        if state.extras.bookmark_editor_open {
            draw_bookmark_editor_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6f. Centered Close / Save confirmation modal
        if state.extras.close_confirm_open {
            draw_close_confirm_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6g. Floating Multi-Layer Annotations panel (anchored cleanly right of Left Rail)
        if state.extras.layers_panel_open {
            draw_layers_panel(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6h. Centered Fuzzy Quick Switcher & Cross-Document Folder Search modal (#15)
        if state.extras.quick_switcher_open {
            draw_quick_switcher_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 6i. Centered Vector Signing Pad & Saved Signatures modal (#20)
        if state.extras.signature_pad_open {
            draw_signature_pad_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // 7. Centered scrollable `:help` modal overlay
        if state.help_open {
            draw_help_modal(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
        }

        // Copy static base layer into working framebuffer
        composited_pixmap
            .data_mut()
            .copy_from_slice(base_pixmap.data());

        // Paint dynamic overlays (active_stroke, draft_shape, selection_rect, popover, cursor LAST)
        let cur_dmg = draw_dynamic_overlays(
            composited_pixmap,
            base_pixmap,
            font_atlas,
            page_thumb_cache,
            vp,
            phys_w,
            phys_h,
            logical_w,
            logical_h,
            sf,
            state,
            &self.overflowed_fields,
        );

        // Convert full premultiplied RGBA -> little-endian Wayland Argb8888 ([B, G, R, A])
        let full_dmg = DamageRect::full(phys_w, phys_h);
        convert_rgba_to_bgra_region(
            &mut self.bgra_cache,
            composited_pixmap.data(),
            phys_w,
            phys_h,
            full_dmg,
        );
        buf[..needed_bytes].copy_from_slice(&self.bgra_cache[..needed_bytes]);

        self.last_scene_key = Some(scene_key);
        self.last_chrome_key = Some(chrome_key);
        self.last_pan_pos = Some((state.pan_x, state.pan_y));
        self.last_zoom = Some(state.zoom);
        self.last_pan_doc_rev = Some(state.doc.revision);
        self.last_ink_revision = state.doc.ink_revision;
        self.last_doc_dirty = state.doc.dirty;
        self.prev_dynamic_damage = Some(cur_dmg);
        full_dmg
    }
}

impl TinySkiaCanvas {
    /// Renders a page (or a 512x512 sub-tile of a zoomed-in page) into a `Pixmap` using `proj`.
    #[allow(clippy::too_many_arguments)]
    fn render_page_into_pixmap(
        &mut self,
        pm: &mut Pixmap,
        page_idx: usize,
        page: &PageState,
        proj: PageProjector,
        sf: f32,
        state: &RenderState<'_>,
        clip_page_rect: Option<Rect>,
    ) {
        let total_page = page.total_rect();
        let total_screen = proj.rect(total_page);
        let pdf_rect = page.visible_pdf_rect();
        let pdf_screen = proj.rect(pdf_rect);
        let theme = state.theme;
        let pm_rect = Rect::new(0.0, 0.0, pm.width() as f32, pm.height() as f32);
        let has_pdf_tile = state
            .page_tiles
            .iter()
            .any(|(idx, _, tw, th)| *idx == page_idx && *tw > 0 && *th > 0);
        let pdf_covers_tile = has_pdf_tile
            && pdf_screen.x <= 0.0
            && pdf_screen.y <= 0.0
            && pdf_screen.right() >= pm_rect.w
            && pdf_screen.bottom() >= pm_rect.h;

        // Skip border shadow, paper fill, and margin guides when an opaque PDF tile covers 100% of this tile!
        let touches_border = total_screen.x >= -2.0 * sf
            || total_screen.y >= -2.0 * sf
            || total_screen.right() <= pm_rect.w + 2.0 * sf
            || total_screen.bottom() <= pm_rect.h + 2.0 * sf;
        if !pdf_covers_tile {
            if touches_border && !page.is_dynamic_note {
                draw_drop_shadow(pm, total_screen, theme.page_shadow, sf);
            }
            if page.is_dynamic_note {
                fill_rect_replace(pm, total_screen, theme.canvas_bg);
                draw_obsidian_note_page_chrome(pm, &self.font_atlas, total_screen, theme, sf);
            } else {
                let paper_bg = if state.extras.invert_paper {
                    theme.paper_dark_bg()
                } else {
                    [255, 255, 255, 255]
                };
                if total_screen.x <= 0.0
                    && total_screen.y <= 0.0
                    && total_screen.right() >= pm_rect.w
                    && total_screen.bottom() >= pm_rect.h
                {
                    pm.fill(to_color(paper_bg));
                } else {
                    fill_rect(pm, total_screen, paper_bg);
                }
            }
            let guide_dark = state.extras.invert_paper || (page.is_dynamic_note && theme.is_dark());
            match page.kind {
                PageKind::BlankInserted { guide } => draw_page_guides(
                    pm,
                    page,
                    proj,
                    guide,
                    state.doc.guide_spacing_pt,
                    guide_dark,
                    clip_page_rect,
                    None,
                ),
                PageKind::Original { .. } => {
                    if page.margin_guide != PageGuide::Blank
                        && page.margins != crate::model::MarginExpansion::ZERO
                    {
                        draw_page_guides(
                            pm,
                            page,
                            proj,
                            page.margin_guide,
                            state.doc.guide_spacing_pt,
                            state.extras.invert_paper,
                            clip_page_rect,
                            has_pdf_tile.then_some(pdf_rect),
                        );
                    }
                }
            }
        }
        draw_page_tile(
            pm,
            &mut self.scaled_tiles,
            page_idx,
            pdf_screen,
            page.crop_uv(),
            page.rotation_deg,
            state.extras.invert_paper,
            theme,
            state.page_tiles,
        );
        draw_placed_images(
            pm,
            &mut self.decoded_placed_images,
            state.doc,
            page_idx,
            page,
            proj,
            clip_page_rect,
            state.extras.invert_paper,
            theme,
        );
        if state.text_selection_page == Some(page_idx) && !state.text_selection_rects.is_empty() {
            let sel_col = with_alpha(theme.accent, 88);
            for sel_r in state.text_selection_rects {
                if let Some(cr) = clip_page_rect {
                    if !sel_r.intersects(&cr) {
                        continue;
                    }
                }
                fill_rect(pm, proj.rect(*sel_r), sel_col);
            }
        }
        let mut dummy_overflow: Vec<(usize, FieldId)> = Vec::new();
        draw_fields(
            pm,
            &self.font_atlas,
            page_idx,
            page,
            proj,
            state,
            &mut dummy_overflow,
            clip_page_rect,
        );
        if touches_border {
            draw_margin_handle_tabs(pm, total_screen, theme, sf, None);
        }
        draw_page_search_matches(pm, page_idx, proj, sf, state, clip_page_rect);
        draw_hint_badges(pm, &self.font_atlas, page, proj, state);
        draw_page_ink_filtered(
            pm,
            &self.font_atlas,
            page,
            proj,
            page_idx == state.page_index,
            page_idx == state.hover_page_index,
            state,
            clip_page_rect,
        );
    }

    /// Inserts or replaces a cached whole-page BGRA entry in-place for `page_idx`,
    /// evicting oldest entries if either count or byte budget is exceeded.
    #[allow(clippy::too_many_arguments)]
    fn store_page_bgra_entry(
        &mut self,
        page_index: usize,
        content_key: u64,
        base_content_key: u64,
        scale_px: f32,
        width: u32,
        height: u32,
        pad_px: i32,
        rgba_src: &[u8],
    ) -> usize {
        let needed = (width as usize) * (height as usize) * 4;
        if let Some(pos) = self
            .page_bgra_cache
            .iter()
            .position(|c| c.page_index == page_index)
        {
            let mut entry = self.page_bgra_cache.remove(pos);
            entry.content_key = content_key;
            entry.base_content_key = base_content_key;
            entry.scale_px = scale_px;
            entry.width = width;
            entry.height = height;
            entry.pad_px = pad_px;
            entry.bgra.resize(needed, 0);
            rgba_to_bgra_slice(&mut entry.bgra, rgba_src);
            // Evict oldest other pages if over byte budget
            while !self.page_bgra_cache.is_empty()
                && (self.page_bgra_cache.len() >= MAX_CACHED_PAGES_BGRA
                    || self
                        .page_bgra_cache
                        .iter()
                        .map(|c| c.bgra.len())
                        .sum::<usize>()
                        + needed
                        > MAX_PAGE_BGRA_BYTES)
            {
                self.page_bgra_cache.remove(0);
            }
            self.page_bgra_cache.push(entry);
            return self.page_bgra_cache.len() - 1;
        }
        while !self.page_bgra_cache.is_empty()
            && (self.page_bgra_cache.len() >= MAX_CACHED_PAGES_BGRA
                || self
                    .page_bgra_cache
                    .iter()
                    .map(|c| c.bgra.len())
                    .sum::<usize>()
                    + needed
                    > MAX_PAGE_BGRA_BYTES)
        {
            self.page_bgra_cache.remove(0);
        }
        let mut bgra = vec![0u8; needed];
        rgba_to_bgra_slice(&mut bgra, rgba_src);
        self.page_bgra_cache.push(CachedPageBgra {
            page_index,
            content_key,
            base_content_key,
            scale_px,
            width,
            height,
            pad_px,
            bgra,
        });
        self.page_bgra_cache.len() - 1
    }

    /// Inserts or replaces a cached 512x512 tile entry in-place for `(page_index, tile_x, tile_y)`,
    /// pruning stale content revisions for that page and enforcing count + byte caps.
    #[allow(clippy::too_many_arguments)]
    fn store_page_tile_bgra_entry(
        &mut self,
        page_index: usize,
        content_key: u64,
        tile_x: u32,
        tile_y: u32,
        width: u32,
        height: u32,
        rgba_src: &[u8],
    ) -> usize {
        let needed = (width as usize) * (height as usize) * 4;
        // Reuse existing buffer for the exact `(page_index, tile_x, tile_y)` slot if present.
        let existing = self.page_tile_bgra_cache.iter().position(|t| {
            t.page_index == page_index && t.tile_x == tile_x && t.tile_y == tile_y
        });
        let mut reused_buf = existing.map(|pos| self.page_tile_bgra_cache.remove(pos).bgra);
        // Drop any other stale tiles for this page from older revisions/zoom scales.
        self.page_tile_bgra_cache
            .retain(|t| t.page_index != page_index || t.content_key == content_key);

        while !self.page_tile_bgra_cache.is_empty()
            && (self.page_tile_bgra_cache.len() >= MAX_CACHED_TILE_CHUNKS
                || self
                    .page_tile_bgra_cache
                    .iter()
                    .map(|t| t.bgra.len())
                    .sum::<usize>()
                    + needed
                    > MAX_TILE_CHUNK_BYTES)
        {
            self.page_tile_bgra_cache.remove(0);
        }

        let mut bgra = reused_buf.take().unwrap_or_default();
        bgra.resize(needed, 0);
        rgba_to_bgra_slice(&mut bgra, rgba_src);
        self.page_tile_bgra_cache.push(CachedPageTileBgra {
            page_index,
            content_key,
            tile_x,
            tile_y,
            width,
            height,
            bgra,
        });
        self.page_tile_bgra_cache.len() - 1
    }

    /// 500–2,000+ FPS Live Zoom Fast Path.
    /// Scales pre-rendered per-page BGRA bitmaps directly into `buf` with an integer fixed-point
    /// viewport-clipped blitter + cached chrome strips so live pinch/scroll zooming never stalls!
    #[allow(clippy::too_many_arguments)]
    fn render_zoom_fast_path(
        &mut self,
        buf: &mut [u8],
        phys_w: u32,
        phys_h: u32,
        logical_w: f32,
        logical_h: f32,
        sf: f32,
        vp: ViewportTransform,
        state: &RenderState<'_>,
    ) -> Option<DamageRect> {
        let usable_h_px = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf)
            .ceil()
            .clamp(0.0, phys_h as f32) as u32;
        let visible_pages = vp.visible_pages_with_rects(state.doc);

        // Fill usable canvas area with premultiplied canvas_bg BGRA u32 ONLY if not fully
        // covered by an opaque zoomed-in page (eliminates 8 MB redundant overdraw at 1080p!).
        let pm_bg = to_color(state.theme.canvas_bg).premultiply().to_color_u8();
        let bg_u32 = u32::from_ne_bytes([pm_bg.blue(), pm_bg.green(), pm_bg.red(), pm_bg.alpha()]);
        let usable_bytes = (phys_w as usize) * (usable_h_px as usize) * 4;
        let fully_covered = visible_pages.iter().any(|&(_, ts)| {
            ts.x * sf <= 0.0
                && ts.y * sf <= 0.0
                && ts.right() * sf >= phys_w as f32
                && ts.bottom() * sf >= usable_h_px as f32
        });
        if !fully_covered {
            fill_bgra_u32(&mut buf[..usable_bytes], bg_u32);
        }

        let pad_px = (18.0 * sf).ceil() as i32;
        for &(page_idx, total_screen) in &visible_pages {
            let page = state.doc.pages.get(page_idx)?;
            let base_key = compute_page_base_key(page_idx, sf, state);

            // Prefer the highest-resolution cached BGRA bitmap for this page's current content.
            let cached_pos = self
                .page_bgra_cache
                .iter()
                .enumerate()
                .filter(|(_, c)| c.page_index == page_idx && c.base_content_key == base_key)
                .max_by(|(_, a), (_, b)| {
                    a.scale_px
                        .partial_cmp(&b.scale_px)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(i, _)| i);

            let idx = if let Some(pos) = cached_pos {
                pos
            } else {
                // Build ONE crisp preview bitmap capped at <= 1600px on the long edge (reused across all zoom frames!).
                let max_dim = page.total_width().max(page.total_height()).max(1.0);
                let ideal_s_px = vp.scale() * sf;
                let preview_s_px = ideal_s_px.min(1600.0 / max_dim).max(0.25);
                let total_w_px = (page.total_width() * preview_s_px).ceil().max(1.0) as u32;
                let total_h_px = (page.total_height() * preview_s_px).ceil().max(1.0) as u32;
                let cw = total_w_px + (pad_px as u32) * 2;
                let ch = total_h_px + (pad_px as u32) * 2;
                let mut pm = Pixmap::new(cw, ch)?;
                pm.fill(to_color(state.theme.canvas_bg));
                let tp = page.total_rect();
                let proj = PageProjector {
                    origin_px: Point::new(
                        pad_px as f32 - tp.x * preview_s_px,
                        pad_px as f32 - tp.y * preview_s_px,
                    ),
                    scale_px: preview_s_px,
                    sf,
                };
                self.render_page_into_pixmap(&mut pm, page_idx, page, proj, sf, state, None);
                let content_key =
                    compute_page_bgra_key(page_idx, preview_s_px / sf.max(1.0), sf, state);
                self.store_page_bgra_entry(
                    page_idx,
                    content_key,
                    base_key,
                    preview_s_px,
                    cw,
                    ch,
                    pad_px,
                    pm.data(),
                )
            };

            let cached = &self.page_bgra_cache[idx];
            let s_px = vp.scale() * sf;
            let ratio = s_px / cached.scale_px.max(1e-4);
            let scaled_pad = cached.pad_px as f32 * ratio;
            let dst_x = (total_screen.x * sf - scaled_pad).round() as i32;
            let dst_y = (total_screen.y * sf - scaled_pad).round() as i32;
            let dst_w = ((cached.width as f32) * ratio).round().max(1.0) as u32;
            let dst_h = ((cached.height as f32) * ratio).round().max(1.0) as u32;

            blit_bgra_buf_scaled_clipped(
                buf,
                phys_w,
                usable_h_px,
                &cached.bgra,
                cached.width,
                cached.height,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                &mut self.scale_x_lut,
            );
        }

        self.render_chrome_and_cursor_fast_path(
            buf,
            phys_w,
            phys_h,
            usable_h_px,
            logical_w,
            logical_h,
            sf,
            vp,
            state,
        );
        Some(DamageRect::full(phys_w, phys_h))
    }

    /// 500–3,000+ FPS Zero-Re-Rasterization Pan / Scroll Fast Path (works at ANY zoom level!).
    /// Uses monolithic per-page BGRA cache at normal zoom (`<= 1600px`) and 512x512 viewport-culled
    /// tiled BGRA chunks when zoomed in so 2x–5x scrolling/panning stays >= 500–2,000+ FPS!
    #[allow(clippy::too_many_arguments)]
    fn render_pan_fast_path(
        &mut self,
        buf: &mut [u8],
        phys_w: u32,
        phys_h: u32,
        logical_w: f32,
        logical_h: f32,
        sf: f32,
        vp: ViewportTransform,
        state: &RenderState<'_>,
    ) -> Option<DamageRect> {
        let usable_h_px = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf)
            .ceil()
            .clamp(0.0, phys_h as f32) as u32;
        let visible_pages = vp.visible_pages_with_rects(state.doc);

        // 1. Fill usable canvas area with premultiplied canvas_bg BGRA u32 ONLY if not fully
        // covered by an opaque zoomed-in page (eliminates 8 MB redundant overdraw at 1080p!).
        let pm_bg = to_color(state.theme.canvas_bg).premultiply().to_color_u8();
        let bg_u32 = u32::from_ne_bytes([pm_bg.blue(), pm_bg.green(), pm_bg.red(), pm_bg.alpha()]);
        let usable_bytes = (phys_w as usize) * (usable_h_px as usize) * 4;
        let fully_covered = visible_pages.iter().any(|&(_, ts)| {
            ts.x * sf <= 0.0
                && ts.y * sf <= 0.0
                && ts.right() * sf >= phys_w as f32
                && ts.bottom() * sf >= usable_h_px as f32
        });
        if !fully_covered {
            fill_bgra_u32(&mut buf[..usable_bytes], bg_u32);
        }

        // 2. Blit each visible page (monolithic BGRA cache <= 1600px; 512x512 tiled BGRA cache when zoomed in!)
        let pad_px = (18.0 * sf).ceil() as i32;
        let s_px = vp.scale() * sf;
        for &(page_idx, total_screen) in &visible_pages {
            let page = state.doc.pages.get(page_idx)?;
            let content_key = compute_page_bgra_key(page_idx, vp.scale(), sf, state);
            let total_w_px = (page.total_width() * s_px).ceil().max(1.0) as u32;
            let total_h_px = (page.total_height() * s_px).ceil().max(1.0) as u32;
            let cw = total_w_px + (pad_px as u32) * 2;
            let ch = total_h_px + (pad_px as u32) * 2;
            let page_dst_x = (total_screen.x * sf).round() as i32 - pad_px;
            let page_dst_y = (total_screen.y * sf).round() as i32 - pad_px;

            if cw <= 1600 && ch <= 1600 {
                let cached_pos = self
                    .page_bgra_cache
                    .iter()
                    .position(|c| c.page_index == page_idx && c.content_key == content_key);

                let idx = if let Some(pos) = cached_pos {
                    pos
                } else {
                    let mut pm = Pixmap::new(cw, ch)?;
                    pm.fill(to_color(state.theme.canvas_bg));
                    let tp = page.total_rect();
                    let proj = PageProjector {
                        origin_px: Point::new(
                            pad_px as f32 - tp.x * s_px,
                            pad_px as f32 - tp.y * s_px,
                        ),
                        scale_px: s_px,
                        sf,
                    };
                    self.render_page_into_pixmap(&mut pm, page_idx, page, proj, sf, state, None);
                    let base_key = compute_page_base_key(page_idx, sf, state);
                    self.store_page_bgra_entry(
                        page_idx,
                        content_key,
                        base_key,
                        s_px,
                        cw,
                        ch,
                        pad_px,
                        pm.data(),
                    )
                };
                let cached = &self.page_bgra_cache[idx];
                blit_bgra_buf_clipped(
                    buf,
                    phys_w,
                    usable_h_px,
                    &cached.bgra,
                    cached.width,
                    cached.height,
                    page_dst_x,
                    page_dst_y,
                );
            } else {
                // High-zoom viewport-culled 512x512 tiled BGRA cache!
                let vis_x0 = (-page_dst_x).max(0) as u32;
                let vis_y0 = (-page_dst_y).max(0) as u32;
                let vis_x1 = (phys_w as i32 - page_dst_x).clamp(0, cw as i32) as u32;
                let vis_y1 = (usable_h_px as i32 - page_dst_y).clamp(0, ch as i32) as u32;
                if vis_x0 >= vis_x1 || vis_y0 >= vis_y1 {
                    continue;
                }
                let tx0 = vis_x0 / PAGE_TILE_PX;
                let tx1 = (vis_x1 - 1) / PAGE_TILE_PX;
                let ty0 = vis_y0 / PAGE_TILE_PX;
                let ty1 = (vis_y1 - 1) / PAGE_TILE_PX;
                let inv_s = 1.0 / s_px.max(1e-4);

                for ty in ty0..=ty1 {
                    for tx in tx0..=tx1 {
                        let tile_ox = tx * PAGE_TILE_PX;
                        let tile_oy = ty * PAGE_TILE_PX;
                        let tile_w = (cw - tile_ox).min(PAGE_TILE_PX);
                        let tile_h = (ch - tile_oy).min(PAGE_TILE_PX);
                        let cached_pos = self.page_tile_bgra_cache.iter().position(|t| {
                            t.page_index == page_idx
                                && t.content_key == content_key
                                && t.tile_x == tx
                                && t.tile_y == ty
                        });
                        let idx = if let Some(pos) = cached_pos {
                            // Touch LRU position
                            let last = self.page_tile_bgra_cache.len() - 1;
                            if pos != last {
                                let entry = self.page_tile_bgra_cache.remove(pos);
                                self.page_tile_bgra_cache.push(entry);
                            }
                            self.page_tile_bgra_cache.len() - 1
                        } else {
                            // Reuse scratch tile Pixmap when dimensions match (avoids 1 MiB alloc+free per tile!).
                            let mut pm = match self.scratch_tile_pixmap.take() {
                                Some(existing)
                                    if existing.width() == tile_w
                                        && existing.height() == tile_h =>
                                {
                                    existing
                                }
                                _ => Pixmap::new(tile_w, tile_h)?,
                            };
                            // Only fill canvas_bg if tile touches the outside margin padding (saves 1 MiB fill on interior tiles!)
                            let tile_inside_page = tile_ox >= pad_px as u32
                                && tile_oy >= pad_px as u32
                                && tile_ox + tile_w <= pad_px as u32 + total_w_px
                                && tile_oy + tile_h <= pad_px as u32 + total_h_px;
                            if !tile_inside_page {
                                pm.fill(to_color(state.theme.canvas_bg));
                            }
                            let tp = page.total_rect();
                            let proj = PageProjector {
                                origin_px: Point::new(
                                    pad_px as f32 - tp.x * s_px - tile_ox as f32,
                                    pad_px as f32 - tp.y * s_px - tile_oy as f32,
                                ),
                                scale_px: s_px,
                                sf,
                            };
                            let tile_page_rect = Rect::new(
                                (tile_ox as f32 - pad_px as f32) * inv_s + tp.x - 8.0,
                                (tile_oy as f32 - pad_px as f32) * inv_s + tp.y - 8.0,
                                (tile_w as f32) * inv_s + 16.0,
                                (tile_h as f32) * inv_s + 16.0,
                            );
                            self.render_page_into_pixmap(
                                &mut pm,
                                page_idx,
                                page,
                                proj,
                                sf,
                                state,
                                Some(tile_page_rect),
                            );
                            let idx = self.store_page_tile_bgra_entry(
                                page_idx,
                                content_key,
                                tx,
                                ty,
                                tile_w,
                                tile_h,
                                pm.data(),
                            );
                            if tile_w == PAGE_TILE_PX && tile_h == PAGE_TILE_PX {
                                self.scratch_tile_pixmap = Some(pm);
                            }
                            idx
                        };
                        let tile = &self.page_tile_bgra_cache[idx];
                        blit_bgra_buf_clipped(
                            buf,
                            phys_w,
                            usable_h_px,
                            &tile.bgra,
                            tile.width,
                            tile.height,
                            page_dst_x + tile_ox as i32,
                            page_dst_y + tile_oy as i32,
                        );
                    }
                }
            }
        }

        self.render_chrome_and_cursor_fast_path(
            buf,
            phys_w,
            phys_h,
            usable_h_px,
            logical_w,
            logical_h,
            sf,
            vp,
            state,
        );
        Some(DamageRect::full(phys_w, phys_h))
    }

    /// Blits cached Left Tool Rail, Right Inspector, Statusline, and localized cursor patch
    /// directly onto `buf` (shared by `render_pan_fast_path` and `render_zoom_fast_path`).
    #[allow(clippy::too_many_arguments)]
    fn render_chrome_and_cursor_fast_path(
        &mut self,
        buf: &mut [u8],
        phys_w: u32,
        phys_h: u32,
        usable_h_px: u32,
        logical_w: f32,
        logical_h: f32,
        sf: f32,
        vp: ViewportTransform,
        state: &RenderState<'_>,
    ) {
        // 3. Blit cached left chrome (slim Left Tool Rail in docked mode, or legacy Pen toolbar)
        if state.extras.use_docked_chrome {
            if state.extras.show_left_rail {
                let (lr_panel, lr_tab) =
                    left_rail_panel_and_tab_rects(logical_w, logical_h, state.toolbar_folded);
                let union_l = lr_panel.union(&lr_tab);
                let px_r = scale_rect(union_l, sf);
                let lx = px_r.x.floor().max(0.0) as i32;
                let ly = px_r.y.floor().max(0.0) as i32;
                let lw = (px_r.right().ceil() as i32 - lx + 2).max(1) as u32;
                let lh = (px_r.bottom().ceil() as i32 - ly + 2).max(1) as u32;
                let tb_key = compute_toolbar_strip_key(phys_w, phys_h, sf, state);
                let tb_hit = self
                    .toolbar_bgra_cache
                    .as_ref()
                    .is_some_and(|c| c.key == tb_key && c.width == lw && c.height == lh);
                if !tb_hit {
                    if let Some(mut pm) = Pixmap::new(lw, lh) {
                        draw_left_tool_rail_at(
                            &mut pm,
                            &self.font_atlas,
                            logical_w,
                            logical_h,
                            sf,
                            state,
                            -(lx as f32),
                            -(ly as f32),
                        );
                        let mut bgra = vec![0u8; (lw as usize) * (lh as usize) * 4];
                        rgba_to_bgra_slice(&mut bgra, pm.data());
                        self.toolbar_bgra_cache = Some(CachedStripBgra {
                            key: tb_key,
                            x: lx,
                            y: ly,
                            width: lw,
                            height: lh,
                            bgra,
                        });
                    }
                }
                if let Some(tb) = &self.toolbar_bgra_cache {
                    let lp_px = rect_to_clip_damage(lr_panel, sf, phys_w, usable_h_px);
                    let lt_px = rect_to_clip_damage(lr_tab, sf, phys_w, usable_h_px);
                    blit_bgra_buf_replace_rect(
                        buf, phys_w, usable_h_px, &tb.bgra, tb.width, tb.height, tb.x, tb.y, lp_px,
                    );
                    blit_bgra_buf_replace_rect(
                        buf, phys_w, usable_h_px, &tb.bgra, tb.width, tb.height, tb.x, tb.y, lt_px,
                    );
                }
            }
            if state.extras.show_right_bar {
                let (rp_panel, rp_tab) = right_inspector_panel_and_tab_rects(
                    logical_w,
                    logical_h,
                    state.extras.right_panel_folded,
                    state.extras.right_panel_width,
                    state.extras.right_panel_popped_out,
                    state.extras.right_panel_float_size,
                );
                let union_r = if rp_panel.w > 0.0 {
                    rp_panel.union(&rp_tab)
                } else {
                    rp_tab
                };
                let rp_px = scale_rect(union_r, sf);
                let rx = rp_px.x.floor().max(0.0) as i32;
                let ry = rp_px.y.floor().max(0.0) as i32;
                let rw = (rp_px.right().ceil() as i32 - rx + 2).max(1) as u32;
                let rh = (rp_px.bottom().ceil() as i32 - ry + 2).max(1) as u32;
                let rb_key = compute_right_bar_strip_key(phys_w, phys_h, sf, state);
                let rb_hit = self
                    .right_bar_bgra_cache
                    .as_ref()
                    .is_some_and(|c| c.key == rb_key && c.width == rw && c.height == rh);
                if !rb_hit {
                    if let Some(mut pm) = Pixmap::new(rw, rh) {
                        draw_right_inspector_at(
                            &mut pm,
                            &self.font_atlas,
                            logical_w,
                            logical_h,
                            sf,
                            state,
                            -(rx as f32),
                            -(ry as f32),
                        );
                        let mut bgra = vec![0u8; (rw as usize) * (rh as usize) * 4];
                        rgba_to_bgra_slice(&mut bgra, pm.data());
                        self.right_bar_bgra_cache = Some(CachedStripBgra {
                            key: rb_key,
                            x: rx,
                            y: ry,
                            width: rw,
                            height: rh,
                            bgra,
                        });
                    }
                }
                if let Some(rb) = &self.right_bar_bgra_cache {
                    let rp_dmg = rect_to_clip_damage(rp_panel, sf, phys_w, usable_h_px);
                    let rt_dmg = rect_to_clip_damage(rp_tab, sf, phys_w, usable_h_px);
                    blit_bgra_buf_replace_rect(
                        buf, phys_w, usable_h_px, &rb.bgra, rb.width, rb.height, rb.x, rb.y, rp_dmg,
                    );
                    blit_bgra_buf_replace_rect(
                        buf, phys_w, usable_h_px, &rb.bgra, rb.width, rb.height, rb.x, rb.y, rt_dmg,
                    );
                }
            }
        } else {
            let eff_folded = state.mode != RenderMode::Pen || state.toolbar_folded;
            let pal_layout = compute_pen_palette_layout_full(
                logical_w.round().max(1.0) as u32,
                logical_h.round().max(1.0) as u32,
                state.toolbar_cols,
                state.toolbar_color_rows,
                state.toolbar_y_offset,
                eff_folded,
                state.palette_colors.len(),
            );
            let pal_px = scale_rect(pal_layout.panel, sf);
            let pal_x = pal_px.x.floor() as i32;
            let pal_y = pal_px.y.floor() as i32;
            let pal_w = (pal_px.right().ceil() as i32 - pal_x + 2).max(1) as u32;
            let pal_h = (pal_px.bottom().ceil() as i32 - pal_y + 2).max(1) as u32;
            let tb_key = compute_toolbar_strip_key(phys_w, phys_h, sf, state);
            let tb_hit = self
                .toolbar_bgra_cache
                .as_ref()
                .is_some_and(|c| c.key == tb_key && c.width == pal_w && c.height == pal_h);
            if !tb_hit {
                if let Some(mut pm) = Pixmap::new(pal_w, pal_h) {
                    draw_pen_palette_at(
                        &mut pm,
                        &self.font_atlas,
                        logical_w,
                        logical_h,
                        sf,
                        state,
                        -(pal_x as f32),
                        -(pal_y as f32),
                    );
                    let mut bgra = vec![0u8; (pal_w as usize) * (pal_h as usize) * 4];
                    rgba_to_bgra_slice(&mut bgra, pm.data());
                    self.toolbar_bgra_cache = Some(CachedStripBgra {
                        key: tb_key,
                        x: pal_x,
                        y: pal_y,
                        width: pal_w,
                        height: pal_h,
                        bgra,
                    });
                }
            }
            if let Some(tb) = &self.toolbar_bgra_cache {
                blit_bgra_buf_premul_over(
                    buf, phys_w, usable_h_px, &tb.bgra, tb.width, tb.height, tb.x, tb.y,
                );
            }

            if state.extras.show_right_bar {
                if let Some(rb_panel) = right_bar_panel_rect(logical_w, logical_h, true) {
                    let rb_px = scale_rect(rb_panel, sf);
                    let rb_x = rb_px.x.floor() as i32;
                    let rb_y = rb_px.y.floor() as i32;
                    let rb_w = (rb_px.right().ceil() as i32 - rb_x + 2).max(1) as u32;
                    let rb_h = (rb_px.bottom().ceil() as i32 - rb_y + 2).max(1) as u32;
                    let rb_key = compute_right_bar_strip_key(phys_w, phys_h, sf, state);
                    let rb_hit = self
                        .right_bar_bgra_cache
                        .as_ref()
                        .is_some_and(|c| c.key == rb_key && c.width == rb_w && c.height == rb_h);
                    if !rb_hit {
                        if let Some(mut pm) = Pixmap::new(rb_w, rb_h) {
                            draw_right_action_bar_at(
                                &mut pm,
                                &self.font_atlas,
                                logical_w,
                                logical_h,
                                sf,
                                state,
                                -(rb_x as f32),
                                -(rb_y as f32),
                            );
                            let mut bgra = vec![0u8; (rb_w as usize) * (rb_h as usize) * 4];
                            rgba_to_bgra_slice(&mut bgra, pm.data());
                            self.right_bar_bgra_cache = Some(CachedStripBgra {
                                key: rb_key,
                                x: rb_x,
                                y: rb_y,
                                width: rb_w,
                                height: rb_h,
                                bgra,
                            });
                        }
                    }
                    if let Some(rb) = &self.right_bar_bgra_cache {
                        blit_bgra_buf_premul_over(
                            buf, phys_w, usable_h_px, &rb.bgra, rb.width, rb.height, rb.x, rb.y,
                        );
                    }
                }
            }
        }

        // 4. Blit cached statusline strip directly into bottom of `buf`
        let sb_y = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf).floor() as i32;
        let sb_h = (phys_h as i32 - sb_y).max(1) as u32;
        let sb_key = compute_statusline_strip_key(phys_w, phys_h, sf, state);
        let sb_hit = self
            .statusline_bgra_cache
            .as_ref()
            .is_some_and(|c| c.key == sb_key && c.width == phys_w && c.height == sb_h);
        if !sb_hit {
            if let Some(mut pm) = Pixmap::new(phys_w, sb_h) {
                draw_statusline_at(&mut pm, &self.font_atlas, logical_w, logical_h, sf, state, -(sb_y as f32));
                let mut bgra = vec![0u8; (phys_w as usize) * (sb_h as usize) * 4];
                rgba_to_bgra_slice(&mut bgra, pm.data());
                self.statusline_bgra_cache = Some(CachedStripBgra {
                    key: sb_key,
                    x: 0,
                    y: sb_y,
                    width: phys_w,
                    height: sb_h,
                    bgra,
                });
            }
        }
        if let Some(sb) = &self.statusline_bgra_cache {
            blit_bgra_buf_clipped(buf, phys_w, phys_h, &sb.bgra, sb.width, sb.height, 0, sb.y);
        }

        // 5. Render ONLY the tiny hover/pan cursor into a small scratch patch and blend straight into `buf`
        let cursor_screen_pos = state.hover_screen_pos.or_else(|| {
            let hpos = state.hover_pos?;
            state.doc.pages.get(state.hover_page_index)?;
            Some(vp.page_to_screen_in_doc(state.doc, state.hover_page_index, hpos))
        });
        if let Some(cp) = cursor_screen_pos {
            let over_bars = cp.y >= (logical_h - STATUSLINE_HEIGHT).max(0.0)
                || (state.extras.use_docked_chrome
                    && state.extras.show_left_rail
                    && {
                        let (lp, lt) = left_rail_panel_and_tab_rects(
                            logical_w,
                            logical_h,
                            state.toolbar_folded,
                        );
                        lp.contains_point(cp) || lt.contains_point(cp)
                    })
                || (state.extras.use_docked_chrome
                    && state.extras.show_right_bar
                    && {
                        let (rp, rt) = right_inspector_panel_and_tab_rects(
                            logical_w,
                            logical_h,
                            state.extras.right_panel_folded,
                            state.extras.right_panel_width,
                            state.extras.right_panel_popped_out,
                            state.extras.right_panel_float_size,
                        );
                        rp.contains_point(cp) || rt.contains_point(cp)
                    });
            let draw_tool_cursor = state.extras.using_stylus
                || !state.extras.use_docked_chrome
                || matches!(
                    state.pen_tool,
                    PenToolKind::Pen
                        | PenToolKind::Highlighter
                        | PenToolKind::Eraser
                        | PenToolKind::Pan
                        | PenToolKind::Shape(_)
                );
            let want_custom = if state.pan_grab_active {
                !over_bars || state.extras.using_stylus
            } else if over_bars {
                state.extras.using_stylus
            } else {
                (state.mode == RenderMode::Pen || state.pen_tool == PenToolKind::Eraser)
                    && draw_tool_cursor
            };
            if want_custom {
                let sp = Point::new(cp.x * sf, cp.y * sf);
                let half = ((state.eraser_radius * vp.scale() * sf).max(24.0 * sf) + 12.0 * sf)
                    .ceil()
                    .min(128.0) as i32;
                let patch_side = (half * 2) as u32;
                let reuse = self
                    .cursor_patch_pixmap
                    .as_ref()
                    .is_some_and(|pm| pm.width() == patch_side && pm.height() == patch_side);
                if !reuse {
                    self.cursor_patch_pixmap = Pixmap::new(patch_side, patch_side);
                }
                if let Some(cpm) = self.cursor_patch_pixmap.as_mut() {
                    cpm.data_mut().fill(0);
                    let local_sp = Point::new(half as f32, half as f32);
                    if state.pan_grab_active {
                        let _ = draw_pan_grab_cursor(
                            cpm,
                            local_sp,
                            sf,
                            state.theme,
                            patch_side,
                            patch_side,
                        );
                    } else if over_bars {
                        let _ = draw_ui_pointer_cursor(cpm, local_sp, sf, patch_side, patch_side);
                    } else {
                        let _ = draw_pen_cursor_preview(
                            cpm,
                            local_sp,
                            vp.scale() * sf,
                            sf,
                            state,
                            patch_side,
                            patch_side,
                        );
                    }
                    let ox = sp.x.round() as i32 - half;
                    let oy = sp.y.round() as i32 - half;
                    blit_rgba_pixmap_premul_over_bgra_buf(buf, phys_w, phys_h, cpm, ox, oy);
                }
            }
        }
    }
}

#[inline]
fn fill_bgra_u32(dst: &mut [u8], pixel: u32) {
    // Fast SIMD-friendly aligned u32 fill (3x faster than byte-chunk loop at 1080p/4K).
    let (prefix, middle, suffix) = unsafe { dst.align_to_mut::<u32>() };
    if prefix.is_empty() && suffix.is_empty() {
        middle.fill(pixel);
    } else {
        let bytes = pixel.to_ne_bytes();
        for chunk in dst.chunks_exact_mut(4) {
            chunk.copy_from_slice(&bytes);
        }
    }
}

/// Ultra-fast viewport-clipped fixed-point scaled BGRA blitter for 1,000+ FPS live zooming.
#[allow(clippy::too_many_arguments)]
fn blit_bgra_buf_scaled_clipped(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
    scaled_w: u32,
    scaled_h: u32,
    x_lut: &mut Vec<usize>,
) {
    if src_w == 0 || src_h == 0 || scaled_w == 0 || scaled_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    let dx0 = dst_x.max(0) as i64;
    let dy0 = dst_y.max(0) as i64;
    let dx1 = (dst_x as i64 + scaled_w as i64).min(dst_w as i64);
    let dy1 = (dst_y as i64 + scaled_h as i64).min(dst_h as i64);
    if dx0 >= dx1 || dy0 >= dy1 {
        return;
    }

    let step_x: u64 = ((src_w as u64) << 16) / (scaled_w as u64);
    let step_y: u64 = ((src_h as u64) << 16) / (scaled_h as u64);
    let start_fx: u64 = ((dx0 - dst_x as i64) as u64) * step_x;
    let start_fy: u64 = ((dy0 - dst_y as i64) as u64) * step_y;
    let max_sx = (src_w - 1) as usize;
    let max_sy = (src_h - 1) as usize;
    let cw = (dx1 - dx0) as usize;
    let ch = (dy1 - dy0) as usize;

    let (dp, dst_u32, ds) = unsafe { dst.align_to_mut::<u32>() };
    let (sp, src_u32, ss) = unsafe { src.align_to::<u32>() };
    if dp.is_empty() && ds.is_empty() && sp.is_empty() && ss.is_empty() {
        let d_stride = dst_w as usize;
        let s_stride = src_w as usize;
        let dx0_u = dx0 as usize;
        let dy0_u = dy0 as usize;
        // Reuse caller's scratch x_lut buffer across zoom frames (zero heap allocations!).
        x_lut.clear();
        if x_lut.capacity() < cw {
            x_lut.reserve(cw - x_lut.capacity());
        }
        let mut fx = start_fx;
        for _ in 0..cw {
            x_lut.push(((fx >> 16) as usize).min(max_sx));
            fx += step_x;
        }
        let mut fy = start_fy;
        let mut prev_sy = usize::MAX;
        let mut prev_d_start = 0usize;
        for row in 0..ch {
            let sy = ((fy >> 16) as usize).min(max_sy);
            fy += step_y;
            let d_start = (dy0_u + row) * d_stride + dx0_u;
            if sy == prev_sy {
                let (before, after) = dst_u32.split_at_mut(d_start);
                after[..cw].copy_from_slice(&before[prev_d_start..prev_d_start + cw]);
            } else {
                let s_row = &src_u32[sy * s_stride..(sy + 1) * s_stride];
                let d_row = &mut dst_u32[d_start..d_start + cw];
                for (dst_px, &sx) in d_row.iter_mut().zip(x_lut.iter()) {
                    *dst_px = unsafe { *s_row.get_unchecked(sx) };
                }
                prev_sy = sy;
                prev_d_start = d_start;
            }
        }
    } else {
        let d_stride = dst_w as usize * 4;
        let s_stride = src_w as usize * 4;
        let dx0_b = dx0 as usize * 4;
        let dy0_u = dy0 as usize;
        let mut fy = start_fy;
        for row in 0..ch {
            let sy = ((fy >> 16) as usize).min(max_sy);
            fy += step_y;
            let s_off = sy * s_stride;
            let d_off = (dy0_u + row) * d_stride + dx0_b;
            let mut fx = start_fx;
            for col in 0..cw {
                let sx = ((fx >> 16) as usize).min(max_sx) * 4;
                let di = d_off + col * 4;
                dst[di..di + 4].copy_from_slice(&src[s_off + sx..s_off + sx + 4]);
                fx += step_x;
            }
        }
    }
}

fn blit_bgra_buf_clipped(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
) {
    let dw = dst_w as i64;
    let dh = dst_h as i64;
    let sw = src_w as i64;
    let sh = src_h as i64;

    let sx0 = (-(dst_x as i64)).max(0);
    let sy0 = (-(dst_y as i64)).max(0);
    let dx0 = (dst_x as i64).max(0);
    let dy0 = (dst_y as i64).max(0);

    let cw = (sw - sx0).min(dw - dx0);
    let ch = (sh - sy0).min(dh - dy0);
    if cw <= 0 || ch <= 0 {
        return;
    }

    let copy_bytes = cw as usize * 4;
    let s_stride = sw as usize * 4;
    let d_stride = dw as usize * 4;
    let sx_b = sx0 as usize * 4;
    let dx_b = dx0 as usize * 4;
    for row in 0..ch as usize {
        let s_off = (sy0 as usize + row) * s_stride + sx_b;
        let d_off = (dy0 as usize + row) * d_stride + dx_b;
        dst[d_off..d_off + copy_bytes].copy_from_slice(&src[s_off..s_off + copy_bytes]);
    }
}

#[inline(always)]
fn div255_u32(x: u32) -> u32 {
    ((x + 128) * 257) >> 16
}

/// SWAR u32 premultiplied-alpha Porter-Duff SourceOver (`s_px` over `d_px`, same channel layout).
#[inline(always)]
fn premul_over_u32(d_px: u32, s_px: u32) -> u32 {
    let sa = s_px >> 24;
    if sa == 0 {
        return d_px;
    }
    if sa == 255 {
        return s_px;
    }
    let inv = 255 - sa;
    let d_rb = d_px & 0x00FF_00FF;
    let d_ga = (d_px >> 8) & 0x00FF_00FF;
    let t_rb = d_rb * inv + 0x0080_0080;
    let t_ga = d_ga * inv + 0x0080_0080;
    let out_rb = ((t_rb + ((t_rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let out_ga = ((t_ga + ((t_ga >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let s_rb = s_px & 0x00FF_00FF;
    let s_ga = (s_px >> 8) & 0x00FF_00FF;
    (s_rb + out_rb) | ((s_ga + out_ga) << 8)
}

#[inline]
fn intersect_damage(a: DamageRect, b: DamageRect) -> DamageRect {
    if a.is_empty() || b.is_empty() {
        return DamageRect::empty();
    }
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    if x1 <= x0 || y1 <= y0 {
        DamageRect::empty()
    } else {
        DamageRect::new(x0, y0, x1 - x0, y1 - y0)
    }
}

#[inline]
fn rect_to_clip_damage(r: Rect, sf: f32, max_w: u32, max_h: u32) -> DamageRect {
    if r.w <= 0.0 || r.h <= 0.0 {
        return DamageRect::empty();
    }
    let sr = scale_rect(r, sf);
    let x0 = sr.x.floor() as i32;
    let y0 = sr.y.floor() as i32;
    let x1 = sr.right().ceil() as i32;
    let y1 = sr.bottom().ceil() as i32;
    clamp_damage(DamageRect::new(x0, y0, x1 - x0, y1 - y0), max_w, max_h)
}

/// Replaces pixels inside `target_px` directly from a premultiplied BGRA strip into a BGRA
/// destination buffer (preserving exact system-wide Wayland alpha regardless of PDF content below).
#[allow(clippy::too_many_arguments)]
fn blit_bgra_buf_replace_rect(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    strip_x: i32,
    strip_y: i32,
    target_px: DamageRect,
) {
    if target_px.is_empty() || src_w == 0 || src_h == 0 {
        return;
    }
    let strip_bounds = DamageRect::new(strip_x, strip_y, src_w as i32, src_h as i32);
    let clip = clamp_damage(intersect_damage(target_px, strip_bounds), dst_w, dst_h);
    if clip.is_empty() {
        return;
    }
    let sx0 = (clip.x - strip_x) as usize;
    let sy0 = (clip.y - strip_y) as usize;
    let dx0 = clip.x as usize;
    let dy0 = clip.y as usize;
    let cw_bytes = clip.w as usize * 4;
    let s_stride = src_w as usize * 4;
    let d_stride = dst_w as usize * 4;
    for row in 0..clip.h as usize {
        let s_off = (sy0 + row) * s_stride + sx0 * 4;
        let d_off = (dy0 + row) * d_stride + dx0 * 4;
        dst[d_off..d_off + cw_bytes].copy_from_slice(&src_bgra[s_off..s_off + cw_bytes]);
    }
}

/// Replaces pixels inside `target_px` directly from a premultiplied BGRA strip into an RGBA
/// `Pixmap` (swapping R/B channels and preserving exact Wayland system-wide alpha).
#[allow(clippy::too_many_arguments)]
fn blit_bgra_buf_replace_rect_rgba_pixmap(
    dst: &mut Pixmap,
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    strip_x: i32,
    strip_y: i32,
    target_px: DamageRect,
) {
    if target_px.is_empty() || src_w == 0 || src_h == 0 {
        return;
    }
    let dw = dst.width();
    let dh = dst.height();
    let strip_bounds = DamageRect::new(strip_x, strip_y, src_w as i32, src_h as i32);
    let clip = clamp_damage(intersect_damage(target_px, strip_bounds), dw, dh);
    if clip.is_empty() {
        return;
    }
    let sx0 = (clip.x - strip_x) as usize;
    let sy0 = (clip.y - strip_y) as usize;
    let dx0 = clip.x as usize;
    let dy0 = clip.y as usize;
    let cw = clip.w as usize;
    let ddata = dst.data_mut();
    let (dp, dst_u32, ds) = unsafe { ddata.align_to_mut::<u32>() };
    let (sp, src_u32, ss) = unsafe { src_bgra.align_to::<u32>() };
    if dp.is_empty() && ds.is_empty() && sp.is_empty() && ss.is_empty() {
        let s_stride = src_w as usize;
        let d_stride = dw as usize;
        for row in 0..clip.h as usize {
            let s_off = (sy0 + row) * s_stride + sx0;
            let d_off = (dy0 + row) * d_stride + dx0;
            let s_row = &src_u32[s_off..s_off + cw];
            let d_row = &mut dst_u32[d_off..d_off + cw];
            for (d, &s) in d_row.iter_mut().zip(s_row.iter()) {
                *d = swap_rb_u32(s);
            }
        }
        return;
    }
    let s_stride = src_w as usize * 4;
    let d_stride = dw as usize * 4;
    for row in 0..clip.h as usize {
        let s_off = (sy0 + row) * s_stride + sx0 * 4;
        let d_off = (dy0 + row) * d_stride + dx0 * 4;
        for (d, s) in ddata[d_off..d_off + cw * 4]
            .chunks_exact_mut(4)
            .zip(src_bgra[s_off..s_off + cw * 4].chunks_exact(4))
        {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
}

#[inline(always)]
fn swap_rb_u32(px: u32) -> u32 {
    (px & 0xFF00_FF00) | ((px & 0x00FF_0000) >> 16) | ((px & 0x0000_00FF) << 16)
}

fn blit_bgra_buf_premul_over(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: i32,
    dst_y: i32,
) {
    let dw = dst_w as i64;
    let dh = dst_h as i64;
    let sw = src_w as i64;
    let sh = src_h as i64;
    let sx0 = (-(dst_x as i64)).max(0);
    let sy0 = (-(dst_y as i64)).max(0);
    let dx0 = (dst_x as i64).max(0);
    let dy0 = (dst_y as i64).max(0);
    let cw = (sw - sx0).min(dw - dx0);
    let ch = (sh - sy0).min(dh - dy0);
    if cw <= 0 || ch <= 0 {
        return;
    }
    let cw_u = cw as usize;
    let (dp, dst_u32, ds) = unsafe { dst.align_to_mut::<u32>() };
    let (sp, src_u32, ss) = unsafe { src.align_to::<u32>() };
    if dp.is_empty() && ds.is_empty() && sp.is_empty() && ss.is_empty() {
        let s_stride = sw as usize;
        let d_stride = dw as usize;
        let sx0_u = sx0 as usize;
        let dx0_u = dx0 as usize;
        for row in 0..ch as usize {
            let s_off = (sy0 as usize + row) * s_stride + sx0_u;
            let d_off = (dy0 as usize + row) * d_stride + dx0_u;
            let s_row = &src_u32[s_off..s_off + cw_u];
            let d_row = &mut dst_u32[d_off..d_off + cw_u];
            for (d, &s) in d_row.iter_mut().zip(s_row.iter()) {
                let sa = s >> 24;
                if sa == 255 {
                    *d = s;
                } else if sa != 0 {
                    *d = premul_over_u32(*d, s);
                }
            }
        }
        return;
    }
    let s_stride = sw as usize * 4;
    let d_stride = dw as usize * 4;
    let sx0_b = sx0 as usize * 4;
    let dx0_b = dx0 as usize * 4;
    for row in 0..ch as usize {
        let s_row = (sy0 as usize + row) * s_stride + sx0_b;
        let d_row = (dy0 as usize + row) * d_stride + dx0_b;
        let s_slice = &src[s_row..s_row + cw_u * 4];
        let d_slice = &mut dst[d_row..d_row + cw_u * 4];
        for (d, s) in d_slice.chunks_exact_mut(4).zip(s_slice.chunks_exact(4)) {
            let sa = s[3] as u32;
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                d.copy_from_slice(s);
            } else {
                let inv = 255 - sa;
                d[0] = (s[0] as u32 + div255_u32(d[0] as u32 * inv)).min(255) as u8;
                d[1] = (s[1] as u32 + div255_u32(d[1] as u32 * inv)).min(255) as u8;
                d[2] = (s[2] as u32 + div255_u32(d[2] as u32 * inv)).min(255) as u8;
                d[3] = (sa + div255_u32(d[3] as u32 * inv)).min(255) as u8;
            }
        }
    }
}

fn blit_rgba_pixmap_premul_over_bgra_buf(
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
    src: &Pixmap,
    dst_x: i32,
    dst_y: i32,
) {
    let dw = dst_w as i64;
    let dh = dst_h as i64;
    let sw = src.width() as i64;
    let sh = src.height() as i64;
    let sx0 = (-(dst_x as i64)).max(0);
    let sy0 = (-(dst_y as i64)).max(0);
    let dx0 = (dst_x as i64).max(0);
    let dy0 = (dst_y as i64).max(0);
    let cw = (sw - sx0).min(dw - dx0);
    let ch = (sh - sy0).min(dh - dy0);
    if cw <= 0 || ch <= 0 {
        return;
    }
    let sdata = src.data();
    let cw_u = cw as usize;
    let (dp, dst_u32, ds) = unsafe { dst.align_to_mut::<u32>() };
    let (sp, src_u32, ss) = unsafe { sdata.align_to::<u32>() };
    if dp.is_empty() && ds.is_empty() && sp.is_empty() && ss.is_empty() {
        let s_stride = sw as usize;
        let d_stride = dw as usize;
        let sx0_u = sx0 as usize;
        let dx0_u = dx0 as usize;
        for row in 0..ch as usize {
            let s_off = (sy0 as usize + row) * s_stride + sx0_u;
            let d_off = (dy0 as usize + row) * d_stride + dx0_u;
            let s_row = &src_u32[s_off..s_off + cw_u];
            let d_row = &mut dst_u32[d_off..d_off + cw_u];
            for (d, &s) in d_row.iter_mut().zip(s_row.iter()) {
                let sa = s >> 24;
                if sa == 0 {
                    continue;
                }
                let s_bgra = swap_rb_u32(s);
                if sa == 255 {
                    *d = s_bgra;
                } else {
                    *d = premul_over_u32(*d, s_bgra);
                }
            }
        }
        return;
    }
    let s_stride = sw as usize * 4;
    let d_stride = dw as usize * 4;
    let sx0_b = sx0 as usize * 4;
    let dx0_b = dx0 as usize * 4;
    for row in 0..ch as usize {
        let s_row = (sy0 as usize + row) * s_stride + sx0_b;
        let d_row = (dy0 as usize + row) * d_stride + dx0_b;
        let s_slice = &sdata[s_row..s_row + cw_u * 4];
        let d_slice = &mut dst[d_row..d_row + cw_u * 4];
        for (d, s) in d_slice.chunks_exact_mut(4).zip(s_slice.chunks_exact(4)) {
            let sa = s[3] as u32;
            if sa == 0 {
                continue;
            }
            if sa == 255 {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            } else {
                let inv = 255 - sa;
                d[0] = (s[2] as u32 + div255_u32(d[0] as u32 * inv)).min(255) as u8;
                d[1] = (s[1] as u32 + div255_u32(d[1] as u32 * inv)).min(255) as u8;
                d[2] = (s[0] as u32 + div255_u32(d[2] as u32 * inv)).min(255) as u8;
                d[3] = (sa + div255_u32(d[3] as u32 * inv)).min(255) as u8;
            }
        }
    }
}

fn compute_page_base_key(page_idx: usize, sf: f32, state: &RenderState<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    page_idx.hash(&mut h);
    sf.to_bits().hash(&mut h);
    state.doc.revision.hash(&mut h);
    state.doc.ink_revision.hash(&mut h);
    state.doc.layer_visibility_hash().hash(&mut h);
    state.focused_field.hash(&mut h);
    state.insert_cursor_char.hash(&mut h);
    state.insert_selection.hash(&mut h);
    state.ime_preedit.hash(&mut h);
    state.pressure_gamma.to_bits().hash(&mut h);
    state.min_font_size_pt.to_bits().hash(&mut h);
    state.force_default_font.hash(&mut h);
    state.extras.invert_paper.hash(&mut h);
    (state.extras.check_language as u8).hash(&mut h);
    if let Some(pg) = state.doc.pages.get(page_idx) {
        pg.rotation_deg.hash(&mut h);
        pg.placed_images.len().hash(&mut h);
        for im in &pg.placed_images {
            im.id.hash(&mut h);
            im.rect.x.to_bits().hash(&mut h);
            im.rect.y.to_bits().hash(&mut h);
            im.rect.w.to_bits().hash(&mut h);
            im.rect.h.to_bits().hash(&mut h);
            im.rotation_deg.to_bits().hash(&mut h);
            im.opacity.to_bits().hash(&mut h);
            for uv in im.crop_uv {
                uv.to_bits().hash(&mut h);
            }
            im.layer_id.hash(&mut h);
        }
        pg.crop.left.to_bits().hash(&mut h);
        pg.crop.right.to_bits().hash(&mut h);
        pg.crop.top.to_bits().hash(&mut h);
        pg.crop.bottom.to_bits().hash(&mut h);
    }
    state.selected_strokes.hash(&mut h);
    state.selected_shapes.hash(&mut h);
    if state.text_selection_page == Some(page_idx) {
        state.text_selection_rects.len().hash(&mut h);
    }
    state.hint_labels.len().hash(&mut h);
    if !state.extras.search_page_matches.is_empty() {
        for &(pidx, r, is_active) in state.extras.search_page_matches {
            if pidx == page_idx {
                r.x.to_bits().hash(&mut h);
                r.y.to_bits().hash(&mut h);
                r.w.to_bits().hash(&mut h);
                r.h.to_bits().hash(&mut h);
                is_active.hash(&mut h);
            }
        }
    } else if page_idx == state.page_index {
        state.search_matches.len().hash(&mut h);
    }
    hash_theme(&mut h, state.theme);
    h.finish()
}

fn compute_page_bgra_key(page_idx: usize, scale: f32, sf: f32, state: &RenderState<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    compute_page_base_key(page_idx, sf, state).hash(&mut h);
    scale.to_bits().hash(&mut h);
    if let Some((_, bytes, w, th)) = state.page_tiles.iter().find(|(i, _, _, _)| *i == page_idx) {
        w.hash(&mut h);
        th.hash(&mut h);
        (bytes.as_ptr() as usize).hash(&mut h);
    }
    h.finish()
}

fn compute_toolbar_strip_key(phys_w: u32, phys_h: u32, sf: f32, state: &RenderState<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    phys_w.hash(&mut h);
    phys_h.hash(&mut h);
    sf.to_bits().hash(&mut h);
    (state.mode as u8).hash(&mut h);
    state.toolbar_folded.hash(&mut h);
    state.toolbar_cols.hash(&mut h);
    state.toolbar_color_rows.hash(&mut h);
    state.toolbar_y_offset.to_bits().hash(&mut h);
    state.active_color_idx.hash(&mut h);
    state.palette_colors.hash(&mut h);
    state.pen_width.to_bits().hash(&mut h);
    state.highlighter_width.to_bits().hash(&mut h);
    state.eraser_radius.to_bits().hash(&mut h);
    state.color_picker_open.hash(&mut h);
    match state.pen_tool {
        PenToolKind::Cursor => 6u8.hash(&mut h),
        PenToolKind::Pen => 0u8.hash(&mut h),
        PenToolKind::Highlighter => 1u8.hash(&mut h),
        PenToolKind::Eraser => 2u8.hash(&mut h),
        PenToolKind::Select => 3u8.hash(&mut h),
        PenToolKind::Shape(q) => {
            4u8.hash(&mut h);
            (q as u8).hash(&mut h);
        }
        PenToolKind::Pan => 5u8.hash(&mut h),
        PenToolKind::TextField => 7u8.hash(&mut h),
        PenToolKind::Geometry => 8u8.hash(&mut h),
        PenToolKind::Laser => 9u8.hash(&mut h),
    }
    state.extras.stamps_open.hash(&mut h);
    state.extras.use_docked_chrome.hash(&mut h);
    state.extras.show_left_rail.hash(&mut h);
    state.extras.invert_paper.hash(&mut h);
    state.extras.split_active.hash(&mut h);
    state.extras.search_bar_open.hash(&mut h);
    state.extras.layers_panel_open.hash(&mut h);
    hash_theme(&mut h, state.theme);
    h.finish()
}

fn compute_right_bar_strip_key(phys_w: u32, phys_h: u32, sf: f32, state: &RenderState<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    phys_w.hash(&mut h);
    phys_h.hash(&mut h);
    sf.to_bits().hash(&mut h);
    state.extras.use_docked_chrome.hash(&mut h);
    state.extras.right_panel_folded.hash(&mut h);
    state.extras.right_panel_width.to_bits().hash(&mut h);
    state.extras.right_panel_popped_out.hash(&mut h);
    state.extras.right_panel_float_size.0.to_bits().hash(&mut h);
    state.extras.right_panel_float_size.1.to_bits().hash(&mut h);
    for w in state.extras.right_section_weights {
        w.to_bits().hash(&mut h);
    }
    state.active_color_idx.hash(&mut h);
    state.palette_colors.hash(&mut h);
    state.pen_width.to_bits().hash(&mut h);
    state.highlighter_width.to_bits().hash(&mut h);
    state.eraser_radius.to_bits().hash(&mut h);
    match state.pen_tool {
        PenToolKind::Cursor => 6u8.hash(&mut h),
        PenToolKind::Pen => 0u8.hash(&mut h),
        PenToolKind::Highlighter => 1u8.hash(&mut h),
        PenToolKind::Eraser => 2u8.hash(&mut h),
        PenToolKind::Select => 3u8.hash(&mut h),
        PenToolKind::Shape(q) => {
            4u8.hash(&mut h);
            (q as u8).hash(&mut h);
        }
        PenToolKind::Pan => 5u8.hash(&mut h),
        PenToolKind::TextField => 7u8.hash(&mut h),
        PenToolKind::Geometry => 8u8.hash(&mut h),
        PenToolKind::Laser => 9u8.hash(&mut h),
    }
    (state.extras.select_mode as u8).hash(&mut h);
    state.extras.active_stroke_style.to_u8().hash(&mut h);
    state.extras.shape_filled.hash(&mut h);
    state.extras.geometry_tool.map(|g| g.kind).hash(&mut h);
    state.extras.selected_objects_bbox.is_some().hash(&mut h);
    state.page_index.hash(&mut h);
    state.doc.page_count().hash(&mut h);
    for pg in state
        .doc
        .pages
        .iter()
        .skip(state.extras.pages_scroll)
        .take(16)
    {
        (pg.total_width().round() as i32).hash(&mut h);
        (pg.total_height().round() as i32).hash(&mut h);
        pg.rotation_deg.hash(&mut h);
    }
    state.extras.toc_open.hash(&mut h);
    state.extras.toc_scroll.hash(&mut h);
    state.extras.pages_scroll.hash(&mut h);
    state.extras.invert_paper.hash(&mut h);
    state.extras.split_active.hash(&mut h);
    state.extras.pages_open.hash(&mut h);
    state.extras.stamps_open.hash(&mut h);
    state.extras.stamps.hash(&mut h);
    state.extras.outline.len().hash(&mut h);
    state.extras.marks.hash(&mut h);
    state.extras.active_text_family.hash(&mut h);
    state.extras.active_text_size_pt.to_bits().hash(&mut h);
    state.extras.active_text_bold.hash(&mut h);
    state.extras.active_text_italic.hash(&mut h);
    state.extras.active_text_underline.hash(&mut h);
    state.extras.active_text_strikethrough.hash(&mut h);
    state.extras.font_dropdown_open.hash(&mut h);
    state.extras.font_dropdown_scroll.hash(&mut h);
    state.doc.bookmarks.len().hash(&mut h);
    for bm in &state.doc.bookmarks {
        bm.page_index.hash(&mut h);
        bm.label.hash(&mut h);
    }
    hash_theme(&mut h, state.theme);
    h.finish()
}

fn compute_statusline_strip_key(phys_w: u32, phys_h: u32, sf: f32, state: &RenderState<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    phys_w.hash(&mut h);
    phys_h.hash(&mut h);
    sf.to_bits().hash(&mut h);
    (state.mode as u8).hash(&mut h);
    state.page_index.hash(&mut h);
    state.doc.page_count().hash(&mut h);
    state.doc.dirty.hash(&mut h);
    state.doc.active_layer_id.hash(&mut h);
    state.doc.layers.len().hash(&mut h);
    state.doc.active_layer().name.hash(&mut h);
    state.doc.pending_proposal_count().hash(&mut h);
    state.zoom.to_bits().hash(&mut h);
    state.command_line.hash(&mut h);
    state.command_autofill.hash(&mut h);
    state.status_toast.hash(&mut h);
    state.scan_status.hash(&mut h);
    hash_theme(&mut h, state.theme);
    h.finish()
}

fn hash_theme(h: &mut DefaultHasher, t: &Theme) {
    t.window_bg.hash(h);
    t.canvas_bg.hash(h);
    t.page_shadow.hash(h);
    t.fg.hash(h);
    t.fg_muted.hash(h);
    t.surface.hash(h);
    t.accent.hash(h);
    t.accent_tint.hash(h);
    t.border.hash(h);
    t.statusline_bg.hash(h);
    t.statusline_fg.hash(h);
    t.warning.hash(h);
    t.error.hash(h);
    t.field_focus_bg.hash(h);
    t.field_focus_border.hash(h);
    t.proposal_tint.hash(h);
    t.proposal_underline.hash(h);
    t.selection_fill.hash(h);
    t.selection_border.hash(h);
}

fn compute_scene_key(phys_w: u32, phys_h: u32, sf: f32, state: &RenderState<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    phys_w.hash(&mut h);
    phys_h.hash(&mut h);
    sf.to_bits().hash(&mut h);
    state.doc.revision.hash(&mut h);
    state.doc.layer_visibility_hash().hash(&mut h);
    state.extras.smart_spread.hash(&mut h);
    state.page_index.hash(&mut h);
    state.zoom.to_bits().hash(&mut h);
    state.pan_x.to_bits().hash(&mut h);
    state.pan_y.to_bits().hash(&mut h);
    (state.mode as u8).hash(&mut h);
    state.extras.text_box_normal.hash(&mut h);
    state.focused_field.hash(&mut h);
    state.insert_cursor_char.hash(&mut h);
    state.insert_selection.hash(&mut h);
    state.ime_preedit.hash(&mut h);

    state.text_selection_page.hash(&mut h);
    state.text_selection_rects.len().hash(&mut h);
    for r in state.text_selection_rects {
        r.x.to_bits().hash(&mut h);
        r.y.to_bits().hash(&mut h);
        r.w.to_bits().hash(&mut h);
        r.h.to_bits().hash(&mut h);
    }

    state.hint_labels.len().hash(&mut h);
    for (fid, lbl) in state.hint_labels {
        fid.hash(&mut h);
        lbl.hash(&mut h);
    }

    state.search_matches.len().hash(&mut h);
    for r in state.search_matches {
        r.x.to_bits().hash(&mut h);
        r.y.to_bits().hash(&mut h);
        r.w.to_bits().hash(&mut h);
        r.h.to_bits().hash(&mut h);
    }
    state.extras.search_page_matches.len().hash(&mut h);
    for &(pidx, r, is_active) in state.extras.search_page_matches {
        pidx.hash(&mut h);
        r.x.to_bits().hash(&mut h);
        r.y.to_bits().hash(&mut h);
        r.w.to_bits().hash(&mut h);
        r.h.to_bits().hash(&mut h);
        is_active.hash(&mut h);
    }

    state.min_font_size_pt.to_bits().hash(&mut h);
    state.force_default_font.hash(&mut h);
    state.extras.invert_paper.hash(&mut h);
    (state.extras.check_language as u8).hash(&mut h);

    state.page_tiles.len().hash(&mut h);
    for (idx, bytes, w, th) in state.page_tiles {
        idx.hash(&mut h);
        w.hash(&mut h);
        th.hash(&mut h);
        bytes.len().hash(&mut h);
        (bytes.as_ptr() as usize).hash(&mut h);
    }

    hash_theme(&mut h, state.theme);
    h.finish()
}

fn compute_chrome_key(phys_w: u32, phys_h: u32, sf: f32, state: &RenderState<'_>) -> u64 {
    let mut h = DefaultHasher::new();
    phys_w.hash(&mut h);
    phys_h.hash(&mut h);
    sf.to_bits().hash(&mut h);
    (state.mode as u8).hash(&mut h);
    match state.pen_tool {
        PenToolKind::Cursor => 6u8.hash(&mut h),
        PenToolKind::Pen => 0u8.hash(&mut h),
        PenToolKind::Highlighter => 1u8.hash(&mut h),
        PenToolKind::Eraser => 2u8.hash(&mut h),
        PenToolKind::Select => 3u8.hash(&mut h),
        PenToolKind::Shape(q) => {
            4u8.hash(&mut h);
            (q as u8).hash(&mut h);
        }
        PenToolKind::Pan => 5u8.hash(&mut h),
        PenToolKind::TextField => 7u8.hash(&mut h),
        PenToolKind::Geometry => 8u8.hash(&mut h),
        PenToolKind::Laser => 9u8.hash(&mut h),
    }
    state.pen_color.hash(&mut h);
    state.extras.use_docked_chrome.hash(&mut h);
    state.extras.show_left_rail.hash(&mut h);
    state.extras.show_right_bar.hash(&mut h);
    state.extras.right_panel_folded.hash(&mut h);
    state.extras.right_panel_width.to_bits().hash(&mut h);
    state.extras.right_panel_popped_out.hash(&mut h);
    state.extras.right_panel_float_size.0.to_bits().hash(&mut h);
    state.extras.right_panel_float_size.1.to_bits().hash(&mut h);
    for w in state.extras.right_section_weights {
        w.to_bits().hash(&mut h);
    }
    state.extras.search_bar_open.hash(&mut h);
    if state.extras.search_bar_open {
        state.extras.search_query.hash(&mut h);
        state.extras.search_results.len().hash(&mut h);
        state.extras.search_selected.hash(&mut h);
        state.extras.search_total_hits.hash(&mut h);
        state.extras.search_active_index.hash(&mut h);
    }
    state.extras.stamp_editor_open.hash(&mut h);
    state.extras.pressure_curve_open.hash(&mut h);
    if state.extras.pressure_curve_open {
        for c in state.extras.pressure_curve {
            c.to_bits().hash(&mut h);
        }
    }
    (state.extras.select_mode as u8).hash(&mut h);
    state.extras.active_stroke_style.to_u8().hash(&mut h);
    state.extras.shape_filled.hash(&mut h);
    state.extras.geometry_tool.map(|g| g.kind).hash(&mut h);
    state.extras.selected_objects_bbox.is_some().hash(&mut h);
    if state.extras.stamp_editor_open {
        state.extras.stamp_editor_name.hash(&mut h);
        state.extras.stamp_editor_icon.hash(&mut h);
    }
    state.extras.close_confirm_open.hash(&mut h);
    if state.extras.close_confirm_open {
        state.extras.close_confirm_selected.hash(&mut h);
    }
    state.extras.bookmark_editor_open.hash(&mut h);
    if state.extras.bookmark_editor_open {
        state.extras.bookmark_editor_name.hash(&mut h);
    }
    state.extras.active_text_family.hash(&mut h);
    state.extras.active_text_size_pt.to_bits().hash(&mut h);
    state.extras.active_text_bold.hash(&mut h);
    state.extras.active_text_italic.hash(&mut h);
    state.extras.active_text_underline.hash(&mut h);
    state.extras.active_text_strikethrough.hash(&mut h);
    state.extras.font_dropdown_open.hash(&mut h);
    state.extras.font_dropdown_scroll.hash(&mut h);
    state.doc.bookmarks.len().hash(&mut h);
    for bm in &state.doc.bookmarks {
        bm.page_index.hash(&mut h);
        bm.label.hash(&mut h);
    }
    state.extras.pages_scroll.hash(&mut h);
    state.extras.vim_mode.hash(&mut h);
    state.extras.invert_paper.hash(&mut h);
    state.extras.toc_open.hash(&mut h);
    state.extras.toc_scroll.hash(&mut h);
    state.extras.outline.len().hash(&mut h);
    state.extras.marks.hash(&mut h);
    state.extras.pages_open.hash(&mut h);
    state.extras.pages_selected.hash(&mut h);
    state.extras.stamps_open.hash(&mut h);
    state.extras.stamps_selected.hash(&mut h);
    state.extras.stamps.len().hash(&mut h);
    state.extras.split_active.hash(&mut h);
    state.extras.is_active_pane.hash(&mut h);
    state.extras.text_box_normal.hash(&mut h);
    state.extras.pending_vim_cmd.hash(&mut h);
    state.extras.save_status.hash(&mut h);
    state.extras.doc_tabs.hash(&mut h);
    state.pen_width.to_bits().hash(&mut h);
    state.highlighter_color.hash(&mut h);
    state.highlighter_width.to_bits().hash(&mut h);
    state.eraser_radius.to_bits().hash(&mut h);
    state.pressure_gamma.to_bits().hash(&mut h);
    state.toolbar_folded.hash(&mut h);
    state.toolbar_cols.hash(&mut h);
    state.toolbar_color_rows.hash(&mut h);
    state.toolbar_y_offset.to_bits().hash(&mut h);
    state.active_color_idx.hash(&mut h);
    state.palette_colors.hash(&mut h);
    state.color_picker_open.hash(&mut h);
    if state.color_picker_open {
        state.picker_hsv.0.to_bits().hash(&mut h);
        state.picker_hsv.1.to_bits().hash(&mut h);
        state.picker_hsv.2.to_bits().hash(&mut h);
    }
    state.active_margin_drag.hash(&mut h);
    state.extras.layers_panel_open.hash(&mut h);
    if state.extras.layers_panel_open {
        state.doc.active_layer_id.hash(&mut h);
        state.doc.layers.len().hash(&mut h);
        for l in &state.doc.layers {
            l.id.hash(&mut h);
            l.name.hash(&mut h);
            l.visible.hash(&mut h);
            l.locked.hash(&mut h);
            l.export.hash(&mut h);
        }
        state.extras.renaming_layer_id.hash(&mut h);
        state.extras.renaming_layer_text.hash(&mut h);
    }
    state.extras.quick_switcher_open.hash(&mut h);
    if state.extras.quick_switcher_open {
        state.extras.quick_switcher_tab.hash(&mut h);
        state.extras.quick_switcher_query.hash(&mut h);
        state.extras.quick_switcher_selected.hash(&mut h);
        state.extras.quick_switcher_scroll.hash(&mut h);
        state.extras.quick_switcher_files.len().hash(&mut h);
        state.extras.folder_search_hits.len().hash(&mut h);
        state.extras.folder_search_in_progress.hash(&mut h);
    }
    state.extras.signature_pad_open.hash(&mut h);
    if state.extras.signature_pad_open {
        state.extras.signature_pad_strokes.len().hash(&mut h);
        state
            .extras
            .signature_pad_active_stroke
            .map(|s| s.points.len())
            .hash(&mut h);
        state.extras.signature_pad_color.hash(&mut h);
        state.extras.signature_pad_name.hash(&mut h);
        state.extras.saved_signatures.len().hash(&mut h);
    }

    state.selected_strokes.hash(&mut h);
    if !state.selected_strokes.is_empty() {
        state.hover_page_index.hash(&mut h);
    }
    state.selected_shapes.hash(&mut h);

    state.command_line.hash(&mut h);
    if state.mode == RenderMode::Command {
        state.command_suggestions.hash(&mut h);
        state.command_suggest_selected.hash(&mut h);
        state.command_autofill.hash(&mut h);
    }
    state.status_toast.hash(&mut h);
    state.scan_status.hash(&mut h);
    state.copen_open.hash(&mut h);
    if state.copen_open {
        state.copen_selected.hash(&mut h);
    }
    state.settings_open.hash(&mut h);
    if state.settings_open {
        state.settings_selected.hash(&mut h);
        state.settings_rows.len().hash(&mut h);
        for row in state.settings_rows {
            row.label.hash(&mut h);
            row.value.hash(&mut h);
            row.hint.hash(&mut h);
        }
    }
    state.help_open.hash(&mut h);
    if state.help_open {
        state.help_scroll.hash(&mut h);
        state.help_lines.hash(&mut h);
    }
    state.pinned_popover_field.hash(&mut h);

    hash_theme(&mut h, state.theme);
    h.finish()
}

#[inline]
fn damage_intersects(a: DamageRect, b: DamageRect) -> bool {
    !a.is_empty()
        && !b.is_empty()
        && a.x < b.x + b.w
        && a.x + a.w > b.x
        && a.y < b.y + b.h
        && a.y + a.h > b.y
}

fn copy_rect_between_pixmaps(
    dst: &mut Pixmap,
    dst_x: i32,
    dst_y: i32,
    src: &Pixmap,
    src_x: i32,
    src_y: i32,
    w: i32,
    h: i32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let dw = dst.width() as i32;
    let dh = dst.height() as i32;
    let sw = src.width() as i32;
    let sh = src.height() as i32;

    let mut dx = dst_x;
    let mut dy = dst_y;
    let mut sx = src_x;
    let mut sy = src_y;
    let mut cw = w;
    let mut ch = h;

    if dx < 0 {
        sx -= dx;
        cw += dx;
        dx = 0;
    }
    if dy < 0 {
        sy -= dy;
        ch += dy;
        dy = 0;
    }
    if sx < 0 {
        dx -= sx;
        cw += sx;
        sx = 0;
    }
    if sy < 0 {
        dy -= sy;
        ch += sy;
        sy = 0;
    }
    cw = cw.min(dw - dx).min(sw - sx);
    ch = ch.min(dh - dy).min(sh - sy);
    if cw <= 0 || ch <= 0 {
        return;
    }

    let copy_bytes = cw as usize * 4;
    let src_stride = sw as usize * 4;
    let dst_stride = dw as usize * 4;
    let sx_b = sx as usize * 4;
    let dx_b = dx as usize * 4;
    let src_data = src.data();
    let dst_data = dst.data_mut();

    for row in 0..ch as usize {
        let s_off = (sy as usize + row) * src_stride + sx_b;
        let d_off = (dy as usize + row) * dst_stride + dx_b;
        dst_data[d_off..d_off + copy_bytes]
            .copy_from_slice(&src_data[s_off..s_off + copy_bytes]);
    }
}

fn stroke_intersects_page_rect(
    stroke: &Stroke,
    rect: &Rect,
    pressure_gamma: f32,
    selected: bool,
) -> bool {
    let Some(bbox) = stroke.bounding_box() else {
        return false;
    };
    let mut extra = stroke.base_width * 0.5 + 3.0;
    if stroke.tool == StrokeTool::Pen {
        let _ = pressure_gamma;
        extra = stroke.base_width * 0.85 + 4.0;
    }
    if selected {
        extra += 6.0;
    }
    inflate_rect(bbox, extra).intersects(rect)
}

fn shape_intersects_page_rect(shape: &Shape, rect: &Rect, selected: bool) -> bool {
    let extra = shape.stroke_width + 16.0 + if selected { 6.0 } else { 0.0 };
    inflate_rect(shape.bounding_box(), extra).intersects(rect)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InkColorMode {
    Normal,
    DarkPaper,
    LightDynamicNote,
}

impl InkColorMode {
    #[inline]
    fn for_page(is_dynamic_note: bool, invert_paper: bool, theme: &Theme) -> Self {
        if is_dynamic_note {
            if theme.is_dark() {
                Self::Normal
            } else {
                Self::LightDynamicNote
            }
        } else if invert_paper {
            Self::DarkPaper
        } else {
            Self::Normal
        }
    }

    #[inline]
    fn map_color(self, raw: [u8; 4], theme: &Theme) -> [u8; 4] {
        match self {
            Self::Normal => raw,
            Self::DarkPaper => invert_ink_color_for_dark_theme(raw, theme),
            Self::LightDynamicNote => {
                crate::storage::exporter::invert_light_ink_for_white_export(raw)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_page_ink_filtered(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    page: &PageState,
    proj: PageProjector,
    is_active_page: bool,
    is_hover_page: bool,
    state: &RenderState<'_>,
    filter_rect: Option<Rect>,
) {
    let theme = state.theme;
    // Dynamic note pages render natively in the user's GTK theme; under Light GTK, white and
    // light-gray ink (e.g. drawn in Dark GTK) auto-inverts to crisp dark ink just like PDF export!
    let invert_hl = state.extras.invert_paper && !page.is_dynamic_note;
    let ink_mode = InkColorMode::for_page(page.is_dynamic_note, state.extras.invert_paper, theme);

    // 1. Translucent completed highlighter strokes
    for stroke in &page.strokes {
        if !state.doc.is_layer_visible(stroke.layer_id) {
            continue;
        }
        if stroke.tool == StrokeTool::Highlighter {
            let selected =
                (is_active_page || is_hover_page) && state.selected_strokes.contains(&stroke.id);
            if let Some(fr) = filter_rect {
                if !stroke_intersects_page_rect(stroke, &fr, state.pressure_gamma, selected) {
                    continue;
                }
            }
            draw_highlighter_stroke(pixmap, stroke, proj, selected, invert_hl, theme);
        }
    }

    // 2. Completed pen strokes (pressure-sensitive variable-width)
    for stroke in &page.strokes {
        if !state.doc.is_layer_visible(stroke.layer_id) {
            continue;
        }
        if stroke.tool == StrokeTool::Pen {
            let selected =
                (is_active_page || is_hover_page) && state.selected_strokes.contains(&stroke.id);
            if let Some(fr) = filter_rect {
                if !stroke_intersects_page_rect(stroke, &fr, state.pressure_gamma, selected) {
                    continue;
                }
            }
            draw_pen_stroke(pixmap, stroke, proj, state.pressure_gamma, selected, ink_mode, theme);
        }
    }

    // 3. Completed shapes
    for shape in &page.shapes {
        if !state.doc.is_layer_visible(shape.layer_id) {
            continue;
        }
        let selected = is_active_page && state.selected_shapes.contains(&shape.id);
        if let Some(fr) = filter_rect {
            if !shape_intersects_page_rect(shape, &fr, selected) {
                continue;
            }
        }
        draw_shape(pixmap, font_atlas, shape, proj, selected, ink_mode, theme);
    }
}

#[allow(clippy::too_many_arguments)]
fn redraw_statusline_region(
    base_pixmap: &mut Pixmap,
    composited_pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
    state: &RenderState<'_>,
) -> DamageRect {
    let y_px = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf).floor() as i32;
    let bar_dmg = clamp_damage(
        DamageRect::new(0, y_px, phys_w as i32, phys_h as i32 - y_px),
        phys_w,
        phys_h,
    );
    draw_statusline(base_pixmap, font_atlas, logical_w, logical_h, sf, state);
    if !bar_dmg.is_empty() {
        restore_damage_region(composited_pixmap, base_pixmap, bar_dmg);
    }
    bar_dmg
}

#[inline]
fn clamp_damage(dmg: DamageRect, phys_w: u32, phys_h: u32) -> DamageRect {
    if dmg.is_empty() {
        return DamageRect::empty();
    }
    let max_w = phys_w as i32;
    let max_h = phys_h as i32;
    let x0 = dmg.x.clamp(0, max_w);
    let y0 = dmg.y.clamp(0, max_h);
    let x1 = (dmg.x + dmg.w).clamp(0, max_w);
    let y1 = (dmg.y + dmg.h).clamp(0, max_h);
    if x1 <= x0 || y1 <= y0 {
        DamageRect::empty()
    } else {
        DamageRect::new(x0, y0, x1 - x0, y1 - y0)
    }
}

#[inline]
fn rect_to_damage(rect: Rect, pad: f32, phys_w: u32, phys_h: u32) -> DamageRect {
    let x0 = (rect.x - pad).floor() as i32;
    let y0 = (rect.y - pad).floor() as i32;
    let x1 = (rect.right() + pad).ceil() as i32;
    let y1 = (rect.bottom() + pad).ceil() as i32;
    clamp_damage(DamageRect::new(x0, y0, x1 - x0, y1 - y0), phys_w, phys_h)
}

fn restore_damage_region(dst: &mut Pixmap, src: &Pixmap, dmg: DamageRect) {
    let pw = src.width() as usize;
    let ph = src.height() as usize;
    let clamped = clamp_damage(dmg, pw as u32, ph as u32);
    if clamped.is_empty() {
        return;
    }
    let src_data = src.data();
    let dst_data = dst.data_mut();
    let x_start = clamped.x as usize * 4;
    let x_end = (clamped.x + clamped.w) as usize * 4;
    let row_stride = pw * 4;
    for row in clamped.y..(clamped.y + clamped.h) {
        let base = row as usize * row_stride;
        dst_data[base + x_start..base + x_end]
            .copy_from_slice(&src_data[base + x_start..base + x_end]);
    }
}

#[inline]
fn rgba_to_bgra_slice(dst: &mut [u8], src: &[u8]) {
    let (dp, dst_u32, ds) = unsafe { dst.align_to_mut::<u32>() };
    let (sp, src_u32, ss) = unsafe { src.align_to::<u32>() };
    if dp.is_empty() && ds.is_empty() && sp.is_empty() && ss.is_empty() {
        for (d, &px) in dst_u32.iter_mut().zip(src_u32.iter()) {
            *d = (px & 0xFF00_FF00) | ((px & 0x00FF_0000) >> 16) | ((px & 0x0000_00FF) << 16);
        }
    } else {
        for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }
}

fn convert_rgba_to_bgra_region(
    dst: &mut [u8],
    src: &[u8],
    phys_w: u32,
    phys_h: u32,
    dmg: DamageRect,
) {
    let clamped = clamp_damage(dmg, phys_w, phys_h);
    if clamped.is_empty() {
        return;
    }
    let pw = phys_w as usize;
    if clamped.x == 0 && clamped.y == 0 && clamped.w == phys_w as i32 && clamped.h == phys_h as i32
    {
        let needed = pw * phys_h as usize * 4;
        rgba_to_bgra_slice(&mut dst[..needed], &src[..needed]);
        return;
    }
    let row_stride = pw * 4;
    let x_start = clamped.x as usize * 4;
    let x_end = (clamped.x + clamped.w) as usize * 4;
    for row in clamped.y..(clamped.y + clamped.h) {
        let base = row as usize * row_stride;
        rgba_to_bgra_slice(
            &mut dst[base + x_start..base + x_end],
            &src[base + x_start..base + x_end],
        );
    }
}

fn blit_opaque_pixmap_clipped(
    dst: &mut Pixmap,
    src: &Pixmap,
    dst_x: i32,
    dst_y: i32,
) {
    let phys_w = dst.width() as i64;
    let phys_h = dst.height() as i64;
    let src_w = src.width() as i64;
    let src_h = src.height() as i64;

    let src_x0 = (-(dst_x as i64)).max(0);
    let src_y0 = (-(dst_y as i64)).max(0);
    let dst_x0 = (dst_x as i64).max(0);
    let dst_y0 = (dst_y as i64).max(0);

    let copy_w = (src_w - src_x0).min(phys_w - dst_x0);
    let copy_h = (src_h - src_y0).min(phys_h - dst_y0);
    if copy_w <= 0 || copy_h <= 0 {
        return;
    }

    let copy_bytes = copy_w as usize * 4;
    let src_stride = src_w as usize * 4;
    let dst_stride = phys_w as usize * 4;
    let src_data = src.data();
    let dst_data = dst.data_mut();
    let sx0_b = src_x0 as usize * 4;
    let dx0_b = dst_x0 as usize * 4;

    for row in 0..copy_h as usize {
        let s_off = (src_y0 as usize + row) * src_stride + sx0_b;
        let d_off = (dst_y0 as usize + row) * dst_stride + dx0_b;
        dst_data[d_off..d_off + copy_bytes]
            .copy_from_slice(&src_data[s_off..s_off + copy_bytes]);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_page_tile(
    pixmap: &mut Pixmap,
    scaled_tiles: &mut Vec<((usize, u32, u32, usize, u16, bool), Pixmap)>,
    page_idx: usize,
    pdf_screen: Rect,
    crop_uv: Option<[f32; 4]>,
    rotation_deg: u16,
    invert_paper: bool,
    theme: &Theme,
    page_tiles: &[(usize, &[u8], u32, u32)],
) {
    let Some((_, tile_bytes, tile_w, tile_h)) =
        page_tiles.iter().find(|(idx, _, _, _)| *idx == page_idx)
    else {
        return;
    };
    let tw = *tile_w;
    let th = *tile_h;
    let expected = (tw as usize).saturating_mul(th as usize).saturating_mul(4);
    if tw == 0 || th == 0 || tile_bytes.len() < expected || pdf_screen.w < 1.0 || pdf_screen.h < 1.0
    {
        return;
    }

    let dst_x = pdf_screen.x.round() as i32;
    let dst_y = pdf_screen.y.round() as i32;
    let target_w = pdf_screen.w.round().max(1.0) as u32;
    let target_h = pdf_screen.h.round().max(1.0) as u32;

    // Skip work if completely outside the destination framebuffer.
    let phys_w = pixmap.width() as i64;
    let phys_h = pixmap.height() as i64;
    if dst_x as i64 >= phys_w
        || dst_y as i64 >= phys_h
        || dst_x as i64 + target_w as i64 <= 0
        || dst_y as i64 + target_h as i64 <= 0
    {
        return;
    }

    let rot = (rotation_deg / 90 * 90) % 360;
    let Some(src) = PixmapRef::from_bytes(&tile_bytes[..expected], tw, th) else {
        return;
    };

    // Cache pre-scaled full-page tiles only when uncropped and <= 1800px; for cropped or
    // zoomed-in views (> 1800px), sample ONLY the visible clipped viewport directly!
    if crop_uv.is_none() && target_w <= 1800 && target_h <= 1800 {
        let key = (
            page_idx,
            target_w,
            target_h,
            tile_bytes.as_ptr() as usize,
            rot,
            invert_paper,
        );
        let cache_idx = if let Some(pos) = scaled_tiles.iter().position(|(k, _)| *k == key) {
            let last = scaled_tiles.len() - 1;
            if pos != last {
                let entry = scaled_tiles.remove(pos);
                scaled_tiles.push(entry);
            }
            Some(last)
        } else if let Some(mut pm) = Pixmap::new(target_w, target_h) {
            if rot == 0 && tw == target_w && th == target_h {
                pm.data_mut().copy_from_slice(&tile_bytes[..expected]);
            } else {
                let paint = PixmapPaint {
                    opacity: 1.0,
                    quality: FilterQuality::Bilinear,
                    blend_mode: BlendMode::Source,
                };
                let xf = match rot {
                    90 => {
                        let sx = target_h as f32 / tw as f32;
                        let sy = target_w as f32 / th as f32;
                        Transform::from_scale(sx, sy)
                            .post_rotate(90.0)
                            .post_translate(target_w as f32, 0.0)
                    }
                    180 => {
                        let sx = target_w as f32 / tw as f32;
                        let sy = target_h as f32 / th as f32;
                        Transform::from_scale(sx, sy)
                            .post_rotate(180.0)
                            .post_translate(target_w as f32, target_h as f32)
                    }
                    270 => {
                        let sx = target_h as f32 / tw as f32;
                        let sy = target_w as f32 / th as f32;
                        Transform::from_scale(sx, sy)
                            .post_rotate(270.0)
                            .post_translate(0.0, target_h as f32)
                    }
                    _ => {
                        let sx = target_w as f32 / tw as f32;
                        let sy = target_h as f32 / th as f32;
                        Transform::from_scale(sx, sy)
                    }
                };
                pm.draw_pixmap(0, 0, src, &paint, xf, None);
            }
            if invert_paper {
                invert_pixmap_for_dark_theme(&mut pm, theme.paper_dark_bg(), theme.paper_dark_fg());
            }
            // Replace any stale cached entry for the same page_idx so zoom/rotation/theme toggles never bloat RAM.
            scaled_tiles.retain(|(k, _)| k.0 != page_idx);
            let pm_bytes = pm.data().len();
            while !scaled_tiles.is_empty()
                && (scaled_tiles.len() >= MAX_SCALED_TILES
                    || scaled_tiles
                        .iter()
                        .map(|(_, p)| p.data().len())
                        .sum::<usize>()
                        + pm_bytes
                        > MAX_SCALED_TILE_BYTES)
            {
                scaled_tiles.remove(0);
            }
            scaled_tiles.push((key, pm));
            Some(scaled_tiles.len() - 1)
        } else {
            None
        };

        if let Some(idx) = cache_idx {
            blit_opaque_pixmap_clipped(pixmap, &scaled_tiles[idx].1, dst_x, dst_y);
            return;
        }
    }

    // Fast zero-allocation viewport-clipped tile sampler for cropped or zoomed-in views (supports 0/90/180/270 + dark mode!)
    blit_pdf_tile_clipped_scaled(
        pixmap,
        &tile_bytes[..expected],
        tw,
        th,
        pdf_screen,
        crop_uv,
        rot,
        invert_paper,
        theme,
    );
}

#[inline]
fn build_dark_gray_lut(dark_bg: [u8; 4], dark_fg: [u8; 4]) -> [[u8; 3]; 256] {
    let br = dark_bg[0] as f32;
    let bg = dark_bg[1] as f32;
    let bb = dark_bg[2] as f32;
    let dr = dark_fg[0] as f32 - br;
    let dg = dark_fg[1] as f32 - bg;
    let db = dark_fg[2] as f32 - bb;
    let mut lut = [[0u8; 3]; 256];
    for (l, entry) in lut.iter_mut().enumerate() {
        let inv = (255 - l) as f32 * (1.0 / 255.0);
        entry[0] = (br + dr * inv).clamp(0.0, 255.0) as u8;
        entry[1] = (bg + dg * inv).clamp(0.0, 255.0) as u8;
        entry[2] = (bb + db * inv).clamp(0.0, 255.0) as u8;
    }
    lut
}

#[inline(always)]
fn bilerp_rgba_u32(p00: u32, p10: u32, p01: u32, p11: u32, wx: u32, wy: u32) -> u32 {
    let ix = 256 - wx;
    let iy = 256 - wy;
    let w00 = (ix * iy) >> 8;
    let w10 = (wx * iy) >> 8;
    let w01 = (ix * wy) >> 8;
    let w11 = 256u32.saturating_sub(w00 + w10 + w01);

    let rb = (p00 & 0x00FF_00FF) * w00
        + (p10 & 0x00FF_00FF) * w10
        + (p01 & 0x00FF_00FF) * w01
        + (p11 & 0x00FF_00FF) * w11;
    let ga = ((p00 >> 8) & 0x00FF_00FF) * w00
        + ((p10 >> 8) & 0x00FF_00FF) * w10
        + ((p01 >> 8) & 0x00FF_00FF) * w01
        + ((p11 >> 8) & 0x00FF_00FF) * w11;
    (((rb + 0x0080_0080) >> 8) & 0x00FF_00FF) | ((ga + 0x0080_0080) & 0xFF00_FF00)
}

#[allow(clippy::too_many_arguments)]
fn blit_pdf_tile_clipped_scaled(
    dst: &mut Pixmap,
    src_rgba: &[u8],
    src_w: u32,
    src_h: u32,
    pdf_screen: Rect,
    crop_uv: Option<[f32; 4]>,
    rot: u16,
    invert_paper: bool,
    theme: &Theme,
) {
    let dst_w = dst.width() as i32;
    let dst_h = dst.height() as i32;
    let dx0 = (pdf_screen.x.floor() as i32).clamp(0, dst_w) as usize;
    let dy0 = (pdf_screen.y.floor() as i32).clamp(0, dst_h) as usize;
    let dx1 = (pdf_screen.right().ceil() as i32).clamp(0, dst_w) as usize;
    let dy1 = (pdf_screen.bottom().ceil() as i32).clamp(0, dst_h) as usize;
    if dx0 >= dx1 || dy0 >= dy1 || src_w == 0 || src_h == 0 {
        return;
    }

    let (cu0, cv0, cu1, cv1) = crop_uv.map_or((0.0_f64, 0.0_f64, 1.0_f64, 1.0_f64), |c| {
        (c[0] as f64, c[1] as f64, c[2] as f64, c[3] as f64)
    });
    let cu_span = (cu1 - cu0).max(1e-5);
    let cv_span = (cv1 - cv0).max(1e-5);

    let dark_bg = theme.paper_dark_bg();
    let dark_fg = theme.paper_dark_fg();
    let d_stride = dst.width() as usize * 4;
    let s_stride = src_w as usize * 4;
    let dst_data = dst.data_mut();
    let max_sx = (src_w - 1) as usize;
    let max_sy = (src_h - 1) as usize;
    let cw = dx1 - dx0;

    if rot == 0 && !invert_paper {
        // High-precision pixel-center-aligned 2x2 SWAR bilinear sampler (eliminates nearest-neighbor
        // shimmer & 1px stem shaking when zoomed in 2x–5x, strictly clipped to `crop_uv`!).
        let scale_x = (src_w as f64 * cu_span) / (pdf_screen.w as f64).max(1.0);
        let scale_y = (src_h as f64 * cv_span) / (pdf_screen.h as f64).max(1.0);
        let base_u = cu0 * src_w as f64;
        let base_v = cv0 * src_h as f64;
        let max_fx_f = max_sx as f64;
        let max_fy_f = max_sy as f64;
        let (dp, dst_u32, ds) = unsafe { dst_data.align_to_mut::<u32>() };
        let (sp, src_u32, ss) = unsafe { src_rgba.align_to::<u32>() };
        if dp.is_empty() && ds.is_empty() && sp.is_empty() && ss.is_empty() {
            let d_w = dst_w as usize;
            let s_w = src_w as usize;
            let mut x_coords: Vec<(usize, usize, u32)> = Vec::with_capacity(cw);
            for dx in dx0..dx1 {
                let u = (base_u + (dx as f64 + 0.5 - pdf_screen.x as f64) * scale_x - 0.5)
                    .clamp(0.0, max_fx_f);
                let fx = (u * 256.0 + 0.5) as usize;
                let sx0 = (fx >> 8).min(max_sx);
                let sx1 = (sx0 + 1).min(max_sx);
                let wx = (fx & 0xFF) as u32;
                x_coords.push((sx0, sx1, wx));
            }
            for dy in dy0..dy1 {
                let v = (base_v + (dy as f64 + 0.5 - pdf_screen.y as f64) * scale_y - 0.5)
                    .clamp(0.0, max_fy_f);
                let fy = (v * 256.0 + 0.5) as usize;
                let sy0 = (fy >> 8).min(max_sy);
                let sy1 = (sy0 + 1).min(max_sy);
                let wy = (fy & 0xFF) as u32;
                let s_row0 = &src_u32[sy0 * s_w..(sy0 + 1) * s_w];
                let s_row1 = &src_u32[sy1 * s_w..(sy1 + 1) * s_w];
                let d_row = &mut dst_u32[dy * d_w + dx0..dy * d_w + dx1];
                for (px, &(sx0, sx1, wx)) in d_row.iter_mut().zip(x_coords.iter()) {
                    unsafe {
                        let p00 = *s_row0.get_unchecked(sx0);
                        let p10 = *s_row0.get_unchecked(sx1);
                        let p01 = *s_row1.get_unchecked(sx0);
                        let p11 = *s_row1.get_unchecked(sx1);
                        *px = bilerp_rgba_u32(p00, p10, p01, p11, wx, wy);
                    }
                }
            }
            return;
        }
    }

    let gray_lut = if invert_paper {
        build_dark_gray_lut(dark_bg, dark_fg)
    } else {
        [[0u8; 3]; 256]
    };
    let bg_floor_r = (dark_bg[0] as u32 * 218) >> 8;
    let bg_floor_g = (dark_bg[1] as u32 * 218) >> 8;
    let bg_floor_b = (dark_bg[2] as u32 * 218) >> 8;

    #[inline(always)]
    fn invert_rgb_fast(
        r: u8,
        g: u8,
        b: u8,
        gray_lut: &[[u8; 3]; 256],
        bg_floor_r: u32,
        bg_floor_g: u32,
        bg_floor_b: u32,
    ) -> (u8, u8, u8) {
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        if max_c == min_c {
            let out = gray_lut[r as usize];
            return (out[0], out[1], out[2]);
        }
        let luma = (77 * r as u32 + 150 * g as u32 + 29 * b as u32 + 128) >> 8;
        if (max_c as u32 - min_c as u32) * 100 < (max_c as u32) * 18 {
            let out = gray_lut[luma as usize];
            (out[0], out[1], out[2])
        } else {
            // boost = 0.45 + 0.55 * (1 - 0.6 * lum) = 1.0 - 0.33 * lum
            let boost_fp = 256 - ((84 * luma + 128) >> 8);
            let nr = ((r as u32 * boost_fp) >> 8).max(bg_floor_r).min(255) as u8;
            let ng = ((g as u32 * boost_fp) >> 8).max(bg_floor_g).min(255) as u8;
            let nb = ((b as u32 * boost_fp) >> 8).max(bg_floor_b).min(255) as u8;
            (nr, ng, nb)
        }
    }

    // Smooth 2x2 bilinear + LUT dark inversion for unrotated zoomed/cropped tiles
    if rot == 0 && invert_paper {
        let scale_x = (src_w as f64 * cu_span) / (pdf_screen.w as f64).max(1.0);
        let scale_y = (src_h as f64 * cv_span) / (pdf_screen.h as f64).max(1.0);
        let base_u = cu0 * src_w as f64;
        let base_v = cv0 * src_h as f64;
        let max_fx_f = max_sx as f64;
        let max_fy_f = max_sy as f64;
        let (sp, src_u32, ss) = unsafe { src_rgba.align_to::<u32>() };
        if sp.is_empty() && ss.is_empty() {
            let s_w = src_w as usize;
            let mut x_coords: Vec<(usize, usize, u32)> = Vec::with_capacity(cw);
            for dx in dx0..dx1 {
                let u = (base_u + (dx as f64 + 0.5 - pdf_screen.x as f64) * scale_x - 0.5)
                    .clamp(0.0, max_fx_f);
                let fx = (u * 256.0 + 0.5) as usize;
                let sx0 = (fx >> 8).min(max_sx);
                let sx1 = (sx0 + 1).min(max_sx);
                let wx = (fx & 0xFF) as u32;
                x_coords.push((sx0, sx1, wx));
            }
            for dy in dy0..dy1 {
                let v = (base_v + (dy as f64 + 0.5 - pdf_screen.y as f64) * scale_y - 0.5)
                    .clamp(0.0, max_fy_f);
                let fy = (v * 256.0 + 0.5) as usize;
                let sy0 = (fy >> 8).min(max_sy);
                let sy1 = (sy0 + 1).min(max_sy);
                let wy = (fy & 0xFF) as u32;
                let s_row0 = &src_u32[sy0 * s_w..(sy0 + 1) * s_w];
                let s_row1 = &src_u32[sy1 * s_w..(sy1 + 1) * s_w];
                let d_off = dy * d_stride + dx0 * 4;
                let d_row = &mut dst_data[d_off..d_off + cw * 4];
                for (dpx, &(sx0, sx1, wx)) in d_row.chunks_exact_mut(4).zip(x_coords.iter()) {
                    let bilerped = unsafe {
                        bilerp_rgba_u32(
                            *s_row0.get_unchecked(sx0),
                            *s_row0.get_unchecked(sx1),
                            *s_row1.get_unchecked(sx0),
                            *s_row1.get_unchecked(sx1),
                            wx,
                            wy,
                        )
                    };
                    let rgba = bilerped.to_ne_bytes();
                    if rgba[3] > 0 {
                        let (nr, ng, nb) = invert_rgb_fast(
                            rgba[0],
                            rgba[1],
                            rgba[2],
                            &gray_lut,
                            bg_floor_r,
                            bg_floor_g,
                            bg_floor_b,
                        );
                        dpx[0] = nr;
                        dpx[1] = ng;
                        dpx[2] = nb;
                        dpx[3] = rgba[3];
                    } else {
                        dpx.copy_from_slice(&rgba);
                    }
                }
            }
            return;
        }
    }

    // General rotated (90/180/270) path using fixed-point stepping + LUT inversion
    let inv_w = 1.0 / pdf_screen.w.max(1.0);
    let inv_h = 1.0 / pdf_screen.h.max(1.0);
    let sw_f = src_w as f32;
    let sh_f = src_h as f32;
    let cu0_f = cu0 as f32;
    let cv0_f = cv0 as f32;
    let cu_span_f = cu_span as f32;
    let cv_span_f = cv_span as f32;
    for dy in dy0..dy1 {
        let nv = ((dy as f32 + 0.5 - pdf_screen.y) * inv_h).clamp(0.0, 0.999_99);
        let v = (cv0_f + nv * cv_span_f).clamp(0.0, 0.999_99);
        let d_row = dy * d_stride;
        for dx in dx0..dx1 {
            let nu = ((dx as f32 + 0.5 - pdf_screen.x) * inv_w).clamp(0.0, 0.999_99);
            let u = (cu0_f + nu * cu_span_f).clamp(0.0, 0.999_99);
            let (su, sv) = match rot {
                90 => (v, 1.0 - u),
                180 => (1.0 - u, 1.0 - v),
                270 => (1.0 - v, u),
                _ => (u, v),
            };
            let sx = ((su * sw_f) as usize).min(max_sx);
            let sy = ((sv * sh_f) as usize).min(max_sy);
            let si = sy * s_stride + sx * 4;
            let di = d_row + dx * 4;
            let mut r = src_rgba[si];
            let mut g = src_rgba[si + 1];
            let mut b = src_rgba[si + 2];
            let a = src_rgba[si + 3];
            if invert_paper && a > 0 {
                (r, g, b) = invert_rgb_fast(
                    r, g, b, &gray_lut, bg_floor_r, bg_floor_g, bg_floor_b,
                );
            }
            dst_data[di] = r;
            dst_data[di + 1] = g;
            dst_data[di + 2] = b;
            dst_data[di + 3] = a;
        }
    }
}

/// Hue-preserving smart luminance inversion for Dark Reading Mode:
/// maps pure white paper -> `dark_bg` (the active dark GTK/theme surface) and pure black text -> `dark_fg`,
/// while preserving chromatic hues (blue headings, green diagrams, red annotations, colored photos)!
pub fn invert_pixmap_for_dark_theme(pm: &mut Pixmap, dark_bg: [u8; 4], dark_fg: [u8; 4]) {
    let gray_lut = build_dark_gray_lut(dark_bg, dark_fg);
    let bg_avg = (dark_bg[0] as f32 + dark_bg[1] as f32 + dark_bg[2] as f32) * (1.0 / 3.0);
    // Fixed-point (x256): shift = (255 * 0.86 + bg_avg * 0.14) - 0.93 * (max_c + min_c)
    let base_term = ((255.0 * 0.86 + bg_avg * 0.14) * 256.0).round() as i32;

    for px in pm.data_mut().chunks_exact_mut(4) {
        let r = px[0];
        let g = px[1];
        let b = px[2];
        let max_c = r.max(g).max(b);
        let min_c = r.min(g).min(b);
        if max_c == min_c {
            let out = gray_lut[r as usize];
            px[0] = out[0];
            px[1] = out[1];
            px[2] = out[2];
        } else if max_c - min_c < 14 {
            let luma = ((77 * r as u32 + 150 * g as u32 + 29 * b as u32 + 128) >> 8) as usize;
            let out = gray_lut[luma];
            px[0] = out[0];
            px[1] = out[1];
            px[2] = out[2];
        } else {
            let mid2 = max_c as i32 + min_c as i32;
            let shift = (base_term - 238 * mid2 + 128) >> 8;
            px[0] = (r as i32 + shift).clamp(0, 255) as u8;
            px[1] = (g as i32 + shift).clamp(0, 255) as u8;
            px[2] = (b as i32 + shift).clamp(0, 255) as u8;
        }
    }
}

/// Renders placed images (PNG/JPEG/WebP/BMP/SVG) on the page with rotation, `crop_uv`,
/// `opacity`, and Dark Invert support using a bounded decode cache.
#[allow(clippy::too_many_arguments)]
fn draw_placed_images(
    pixmap: &mut Pixmap,
    cache: &mut Vec<((usize, String), Pixmap)>,
    doc: &Document,
    page_idx: usize,
    page: &PageState,
    proj: PageProjector,
    clip_page_rect: Option<Rect>,
    invert_paper: bool,
    theme: &Theme,
) {
    if page.placed_images.is_empty() {
        return;
    }
    let pm_rect = Rect::new(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32);
    for img in &page.placed_images {
        if !doc.is_layer_visible(img.layer_id) {
            continue;
        }
        if let Some(cr) = clip_page_rect {
            let expand = if img.rotation_deg.abs() > 0.01 {
                img.rect.w.max(img.rect.h) * 0.5
            } else {
                0.0
            };
            if !img.rect.inflate(expand).intersects(&cr) {
                continue;
            }
        }
        let sr = proj.rect(img.rect);
        if sr.w < 1.0 || sr.h < 1.0 {
            continue;
        }
        let pad_rot = if img.rotation_deg.abs() > 0.01 {
            sr.w.max(sr.h) * 0.5
        } else {
            0.0
        };
        if !sr.inflate(pad_rot).intersects(&pm_rect) {
            continue;
        }
        let pos = if let Some(p) = cache
            .iter()
            .position(|(k, _)| k.0 == page_idx && k.1 == img.id)
        {
            Some(p)
        } else {
            decode_png_to_pixmap(&img.png_bytes).map(|pm| {
                let pm_bytes = pm.data().len();
                while !cache.is_empty()
                    && (cache.len() >= MAX_PLACED_IMAGES
                        || cache.iter().map(|(_, p)| p.data().len()).sum::<usize>() + pm_bytes
                            > MAX_PLACED_IMAGE_BYTES)
                {
                    cache.remove(0);
                }
                cache.push(((page_idx, img.id.clone()), pm));
                cache.len() - 1
            })
        };
        if let Some(idx) = pos {
            let src_full = &cache[idx].1;
            let cuv = img.normalized_crop_uv();
            let cropped_buf: Option<Pixmap> = if img.is_cropped() {
                crop_pixmap_by_uv(src_full, cuv)
            } else {
                None
            };
            let base_ref: &Pixmap = cropped_buf.as_ref().unwrap_or(src_full);
            let dark_buf: Option<Pixmap> = if invert_paper {
                let mut inv = base_ref.clone();
                invert_pixmap_for_dark_theme(&mut inv, theme.window_bg, theme.fg);
                Some(inv)
            } else {
                None
            };
            let draw_src: &Pixmap = dark_buf.as_ref().unwrap_or(base_ref);
            let sx = sr.w / draw_src.width().max(1) as f32;
            let sy = sr.h / draw_src.height().max(1) as f32;
            let paint = PixmapPaint {
                opacity: img.opacity.clamp(0.05, 1.0),
                quality: FilterQuality::Bilinear,
                blend_mode: BlendMode::SourceOver,
            };
            let mut xf = Transform::from_scale(sx, sy).post_translate(sr.x, sr.y);
            if img.rotation_deg.abs() > 0.01 {
                let c = sr.center();
                xf = xf.post_rotate_at(img.rotation_deg, c.x, c.y);
            }
            pixmap.draw_pixmap(0, 0, draw_src.as_ref(), &paint, xf, None);
            if img.rotation_deg.abs() <= 0.01 {
                stroke_rect(
                    pixmap,
                    sr,
                    [
                        120,
                        130,
                        145,
                        (110.0 * img.opacity.clamp(0.05, 1.0)).round() as u8,
                    ],
                    0.8 * proj.sf,
                    None,
                );
            }
        }
    }
}

fn crop_pixmap_by_uv(pm: &Pixmap, cuv: [f32; 4]) -> Option<Pixmap> {
    let pw = pm.width();
    let ph = pm.height();
    let x0 = ((cuv[0] * pw as f32).floor() as u32).min(pw.saturating_sub(1));
    let y0 = ((cuv[1] * ph as f32).floor() as u32).min(ph.saturating_sub(1));
    let x1 = ((cuv[2] * pw as f32).ceil() as u32).clamp(x0 + 1, pw);
    let y1 = ((cuv[3] * ph as f32).ceil() as u32).clamp(y0 + 1, ph);
    let cw = x1 - x0;
    let ch = y1 - y0;
    let mut out = Pixmap::new(cw, ch)?;
    let src = pm.data();
    let dst = out.data_mut();
    let src_stride = (pw as usize) * 4;
    let dst_stride = (cw as usize) * 4;
    let x_off = (x0 as usize) * 4;
    for y in 0..ch as usize {
        let s0 = (y0 as usize + y) * src_stride + x_off;
        let d0 = y * dst_stride;
        dst[d0..d0 + dst_stride].copy_from_slice(&src[s0..s0 + dst_stride]);
    }
    Some(out)
}

fn decode_png_to_pixmap(bytes: &[u8]) -> Option<Pixmap> {
    Pixmap::decode_png(bytes).ok()
}

#[allow(clippy::too_many_arguments)]
fn draw_dynamic_overlays(
    pixmap: &mut Pixmap,
    base_pixmap: &Pixmap,
    font_atlas: &FontAtlas,
    page_thumb_cache: &mut Vec<((usize, u64), Pixmap)>,
    vp: ViewportTransform,
    phys_w: u32,
    phys_h: u32,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
    overflowed_fields: &[(usize, FieldId)],
) -> DamageRect {
    let mut dmg = DamageRect::empty();
    let theme = state.theme;

    // Resolve screen-space cursor coordinate for UI hit-testing & topmost cursor drawing.
    let cursor_screen_pos = state.hover_screen_pos.or_else(|| {
        let hpos = state.hover_pos?;
        state.doc.pages.get(state.hover_page_index)?;
        Some(vp.page_to_screen_in_doc(state.doc, state.hover_page_index, hpos))
    });

    let modals_open = state.settings_open
        || state.help_open
        || state.extras.pressure_curve_open
        || state.extras.quick_switcher_open
        || state.extras.signature_pad_open;
    let any_popup_open = modals_open
        || state.extras.pages_open
        || state.extras.stamps_open
        || state.extras.stamp_editor_open
        || state.extras.toc_open
        || state.extras.close_confirm_open
        || state.extras.bookmark_editor_open
        || state.extras.font_dropdown_open
        || state.extras.layers_panel_open
        || state.extras.crop_choice_popover.is_some()
        || state.color_picker_open
        || state.copen_open;

    // Legacy floating Pen toolbar / HSV picker hit rects ONLY when `!use_docked_chrome`!
    let (palette_buttons, palette_panel, picker_panel) =
        if !modals_open && !state.extras.use_docked_chrome {
            let eff_folded = state.mode != RenderMode::Pen || state.toolbar_folded;
            let btns = palette_hit_rects_full(
                logical_w.round().max(1.0) as u32,
                logical_h.round().max(1.0) as u32,
                state.toolbar_cols,
                state.toolbar_color_rows,
                state.toolbar_y_offset,
                eff_folded,
                state.palette_colors.len(),
            );
            let p_panel = palette_panel_rect(&btns);
            let pk_panel = if state.mode == RenderMode::Pen
                && !state.toolbar_folded
                && state.color_picker_open
            {
                Some(
                    color_picker_hit_rects_full(
                        logical_w.round().max(1.0) as u32,
                        logical_h.round().max(1.0) as u32,
                        state.toolbar_cols,
                        state.toolbar_color_rows,
                        state.toolbar_y_offset,
                        state.palette_colors.len(),
                    )
                    .0,
                )
            } else {
                None
            };
            (btns, p_panel, pk_panel)
        } else {
            (Vec::new(), None, None)
        };
    let hovering_palette = palette_panel
        .zip(cursor_screen_pos)
        .is_some_and(|(panel, cp)| panel.contains_point(cp))
        || picker_panel
            .zip(cursor_screen_pos)
            .is_some_and(|(panel, cp)| panel.contains_point(cp));
    let hovered_palette_btn = if hovering_palette {
        cursor_screen_pos.and_then(|cp| palette_buttons.iter().find(|b| b.rect.contains_point(cp)))
    } else {
        None
    };

    let settings_panel = if state.settings_open {
        Some(compute_settings_layout(logical_w, logical_h, state.settings_rows.len()).panel)
    } else {
        None
    };
    let hovering_settings = settings_panel
        .zip(cursor_screen_pos)
        .is_some_and(|(panel, cp)| panel.contains_point(cp));
    let help_panel = if state.help_open {
        Some(compute_help_layout(logical_w, logical_h).panel)
    } else {
        None
    };
    let hovering_help = help_panel
        .zip(cursor_screen_pos)
        .is_some_and(|(panel, cp)| panel.contains_point(cp));
    let hovering_cmd_suggest = if !modals_open
        && state.mode == RenderMode::Command
        && !state.command_suggestions.is_empty()
    {
        let panel =
            compute_command_suggest_layout(logical_w, logical_h, state.command_suggestions.len())
                .panel;
        cursor_screen_pos.is_some_and(|cp| panel.contains_point(cp))
    } else {
        false
    };
    let hovering_statusline = cursor_screen_pos
        .is_some_and(|cp| cp.y >= (logical_h - STATUSLINE_HEIGHT).max(0.0));

    if !modals_open {
        // a. Active stroke
        if let Some(active) = state.active_stroke {
            let pidx = if active.page_index < state.doc.pages.len() {
                active.page_index
            } else {
                state.hover_page_index
            };
            if pidx < state.doc.pages.len() {
                let is_dyn = state.doc.pages[pidx].is_dynamic_note;
                let ink_mode = InkColorMode::for_page(is_dyn, state.extras.invert_paper, theme);
                let proj = PageProjector::for_page(vp, state.doc, pidx, sf);
                match active.tool {
                    StrokeTool::Highlighter => {
                        draw_highlighter_stroke(
                            pixmap,
                            active,
                            proj,
                            false,
                            state.extras.invert_paper && !is_dyn,
                            theme,
                        );
                    }
                    StrokeTool::Pen => {
                        draw_pen_stroke(
                            pixmap,
                            active,
                            proj,
                            state.pressure_gamma,
                            false,
                            ink_mode,
                            theme,
                        );
                    }
                }
                dmg = dmg.union(compute_stroke_damage(
                    active,
                    proj,
                    state.pressure_gamma,
                    phys_w,
                    phys_h,
                ));
            }
        }

        // b. Draft shape
        if let Some(draft) = state.draft_shape {
            let pidx = if draft.page_index < state.doc.pages.len() {
                draft.page_index
            } else {
                state.hover_page_index
            };
            if pidx < state.doc.pages.len() {
                let is_dyn = state.doc.pages[pidx].is_dynamic_note;
                let ink_mode = InkColorMode::for_page(is_dyn, state.extras.invert_paper, theme);
                let proj = PageProjector::for_page(vp, state.doc, pidx, sf);
                draw_shape(
                    pixmap,
                    font_atlas,
                    draft,
                    proj,
                    false,
                    ink_mode,
                    theme,
                );
                dmg = dmg.union(compute_shape_damage(draft, proj, sf, phys_w, phys_h));
            }
        }

        // c. Drag-selection rectangle OR freeform lasso polygon contour
        if let Some(sel_rect) = state.selection_rect {
            if state.hover_page_index < state.doc.pages.len() {
                let proj = PageProjector::for_page(vp, state.doc, state.hover_page_index, sf);
                let sr = proj.rect(sel_rect);
                fill_rect(pixmap, sr, theme.selection_fill);
                stroke_rect(pixmap, sr, theme.selection_border, 1.5 * sf, None);
                dmg = dmg.union(rect_to_damage(sr, 4.0 * sf, phys_w, phys_h));
            }
        }
        if state.extras.lasso_points.len() >= 2 && state.page_index < state.doc.pages.len() {
            let proj = PageProjector::for_page(vp, state.doc, state.page_index, sf);
            let mut pb = PathBuilder::new();
            let p0 = proj.pt(state.extras.lasso_points[0]);
            pb.move_to(p0.x, p0.y);
            let mut min_x = p0.x;
            let mut max_x = p0.x;
            let mut min_y = p0.y;
            let mut max_y = p0.y;
            for &lp in &state.extras.lasso_points[1..] {
                let sp = proj.pt(lp);
                pb.line_to(sp.x, sp.y);
                min_x = min_x.min(sp.x);
                max_x = max_x.max(sp.x);
                min_y = min_y.min(sp.y);
                max_y = max_y.max(sp.y);
            }
            pb.close();
            if let Some(path) = pb.finish() {
                let fill_paint = solid_paint(theme.selection_fill);
                pixmap.fill_path(&path, &fill_paint, FillRule::Winding, Transform::identity(), None);
                let stroke_paint = solid_paint(theme.selection_border);
                let st = SkiaStroke {
                    width: 1.6 * sf,
                    line_cap: LineCap::Butt,
                    line_join: LineJoin::Miter,
                    dash: StrokeDash::new(vec![5.0 * sf, 3.5 * sf], 0.0),
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &stroke_paint, &st, Transform::identity(), None);
                let bb = Rect::from_ltrb(min_x, min_y, max_x, max_y);
                dmg = dmg.union(rect_to_damage(bb, 6.0 * sf, phys_w, phys_h));
            }
        }

        // c1b. Selection Transform Bounding Box + 4 Corner Scale Handles + Top-Center Rotation Knob
        if !any_popup_open && state.focused_field.is_none() {
            if let Some(sel_bb) = state.extras.selected_objects_bbox {
                if state.page_index < state.doc.pages.len() {
                    let proj = PageProjector::for_page(vp, state.doc, state.page_index, sf);
                    let sbb = proj.rect(sel_bb);
                    stroke_rect(
                        pixmap,
                        sbb,
                        theme.accent,
                        1.35 * sf,
                        StrokeDash::new(vec![5.0 * sf, 3.5 * sf], 0.0),
                    );
                    let handles = selection_handle_rects(sel_bb, state.zoom);
                    // Vertical stem from top-center of bbox up to rotation knob
                    let top_mid = Point::new(sbb.x + sbb.w * 0.5, sbb.y);
                    let rot_hr = proj.rect(handles[4].1);
                    let rot_mid = Point::new(rot_hr.x + rot_hr.w * 0.5, rot_hr.y + rot_hr.h * 0.5);
                    draw_sharp_line(
                        pixmap,
                        top_mid,
                        Point::new(rot_mid.x, rot_hr.bottom()),
                        theme.accent,
                        1.3 * sf,
                    );
                    for (kind, hr_page) in handles {
                        let hr = proj.rect(hr_page);
                        if kind == SelectionHandle::Rotate {
                            // Crisp 0px diamond/square rotation knob
                            fill_rect(pixmap, hr, theme.window_bg);
                            stroke_rect(pixmap, hr, theme.accent, 1.5 * sf, None);
                            let dot = Rect::new(
                                hr.x + hr.w * 0.32,
                                hr.y + hr.h * 0.32,
                                (hr.w * 0.36).max(2.0 * sf),
                                (hr.h * 0.36).max(2.0 * sf),
                            );
                            fill_rect(pixmap, dot, theme.accent);
                        } else {
                            fill_rect(pixmap, hr, theme.window_bg);
                            stroke_rect(pixmap, hr, theme.accent, 1.4 * sf, None);
                        }
                    }
                    // 4 crisp edge crop bars when image crop mode is active (#12)
                    if state.extras.image_crop_mode {
                        for (_ckind, chr_page) in image_crop_handle_rects(sel_bb, state.zoom) {
                            let chr = proj.rect(chr_page);
                            fill_rect(pixmap, chr, theme.accent);
                            stroke_rect(pixmap, chr, theme.window_bg, 1.0 * sf, None);
                        }
                    }
                    // Live rotation angle badge while dragging the rotation knob
                    if let Some(ang) = state.extras.active_transform_angle_deg {
                        let txt = format!("{ang:.0}°");
                        let px = 9.0 * sf;
                        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &txt, px);
                        let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, px);
                        let bw = tw + 10.0 * sf;
                        let bh = 16.0 * sf;
                        let badge = Rect::new(rot_mid.x + 10.0 * sf, rot_mid.y - bh * 0.5, bw, bh);
                        fill_rect(pixmap, badge, with_alpha(theme.window_bg, 245));
                        stroke_rect(pixmap, badge, theme.accent, 1.1 * sf, None);
                        let mut pm = pixmap.as_mut();
                        draw_text_rgba(
                            &mut pm,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &txt,
                            badge.x + 5.0 * sf,
                            badge.y + (badge.h + asc) * 0.5 - sf,
                            px,
                            theme.accent,
                        );
                    }
                    let full_bb = Rect::new(
                        sbb.x - 10.0 * sf,
                        rot_hr.y - 16.0 * sf,
                        sbb.w + 80.0 * sf,
                        (sbb.bottom() - rot_hr.y) + 28.0 * sf,
                    );
                    dmg = dmg.union(rect_to_damage(full_bb, 4.0 * sf, phys_w, phys_h));
                }
            }
        }

        // c1c. Interactive Editor-Only Geometry Tool Overlay (Ruler / Set Square / Protractor)
        if let Some(gt) = state.extras.geometry_tool {
            if gt.page_index < state.doc.pages.len() {
                let proj = PageProjector::for_page(vp, state.doc, gt.page_index, sf);
                if let Some(gt_dmg) = draw_geometry_tool_overlay(
                    pixmap,
                    font_atlas,
                    gt,
                    state.extras.geometry_snap_readout,
                    cursor_screen_pos,
                    proj,
                    theme,
                    sf,
                    phys_w,
                    phys_h,
                ) {
                    dmg = dmg.union(gt_dmg);
                }
            }
        }

        // c1d. Ephemeral Laser Pointer Trails (never saved/exported; 2s idle fade)
        if !state.extras.laser_trails.is_empty() && state.extras.laser_fade_alpha > 0.005 {
            if let Some(l_dmg) = draw_laser_trails(
                pixmap,
                vp,
                state.doc,
                state.extras.laser_trails,
                state.extras.laser_fade_alpha,
                theme,
                sf,
                phys_w,
                phys_h,
            ) {
                dmg = dmg.union(l_dmg);
            }
        }

        // c2. Live Add Text Field draft rect preview (drag OR ghost text box at cursor ready to place!)
        if let Some(df_rect) = state.extras.draft_field_rect {
            if state.page_index < state.doc.pages.len() {
                let proj = PageProjector::for_page(vp, state.doc, state.page_index, sf);
                let sr = proj.rect(df_rect);
                fill_rect(pixmap, sr, with_alpha(theme.accent, 42));
                stroke_rect(
                    pixmap,
                    sr,
                    theme.accent,
                    1.5 * sf,
                    StrokeDash::new(vec![4.0 * sf, 3.0 * sf], 0.0),
                );
                dmg = dmg.union(rect_to_damage(sr, 4.0 * sf, phys_w, phys_h));
            }
        } else if state.pen_tool == PenToolKind::TextField
            && !state.extras.stamp_editor_open
            && !state.extras.close_confirm_open
            && !state.extras.bookmark_editor_open
            && !state.extras.pages_open
            && !state.extras.stamps_open
            && !state.color_picker_open
            && !state.extras.font_dropdown_open
        {
            if let (Some(hpos), Some(cp)) = (state.hover_pos, cursor_screen_pos) {
                let over_bar = cp.y >= (logical_h - STATUSLINE_HEIGHT).max(0.0)
                    || (state.extras.use_docked_chrome
                        && state.extras.show_left_rail
                        && {
                            let (lp, lt) = left_rail_panel_and_tab_rects(
                                logical_w,
                                logical_h,
                                state.toolbar_folded,
                            );
                            lp.contains_point(cp) || lt.contains_point(cp)
                        })
                    || (state.extras.use_docked_chrome
                        && state.extras.show_right_bar
                        && {
                            let (rp, rt) = right_inspector_panel_and_tab_rects(
                                logical_w,
                                logical_h,
                                state.extras.right_panel_folded,
                                state.extras.right_panel_width,
                                state.extras.right_panel_popped_out,
                                state.extras.right_panel_float_size,
                            );
                            rp.contains_point(cp) || rt.contains_point(cp)
                        });
                if !over_bar && state.hover_page_index < state.doc.pages.len() {
                    let proj = PageProjector::for_page(vp, state.doc, state.hover_page_index, sf);
                    let ghost_rect = Rect::new(hpos.x, (hpos.y - 11.0).max(0.0), 180.0, 22.0);
                    let sr = proj.rect(ghost_rect);
                    fill_rect(pixmap, sr, with_alpha(theme.accent, 28));
                    stroke_rect(
                        pixmap,
                        sr,
                        theme.accent,
                        1.3 * sf,
                        StrokeDash::new(vec![4.0 * sf, 3.0 * sf], 0.0),
                    );
                    // Crisp I-beam caret & subtle placeholder cue inside the ghost text box
                    let cx = sr.x + 6.0 * sf;
                    draw_line(
                        pixmap,
                        Point::new(cx, sr.y + 4.0 * sf),
                        Point::new(cx, sr.bottom() - 4.0 * sf),
                        theme.accent,
                        1.4 * sf,
                        None,
                    );
                    let lbl_px = (10.5 * sf).min((sr.h * 0.62).max(7.0 * sf));
                    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, lbl_px);
                    let avail = (sr.w - 14.0 * sf).max(0.0);
                    if avail >= 28.0 * sf {
                        let txt = truncate_text_to_width(
                            font_atlas,
                            FontFamilyHint::Sans,
                            "Click to place text box",
                            lbl_px,
                            avail,
                        );
                        let mut pm = pixmap.as_mut();
                        draw_text_rgba(
                            &mut pm,
                            font_atlas,
                            FontFamilyHint::Sans,
                            txt,
                            cx + 4.0 * sf,
                            sr.y + (sr.h + asc) * 0.5 - sf,
                            lbl_px,
                            with_alpha(theme.accent, 210),
                        );
                    }
                    dmg = dmg.union(rect_to_damage(sr, 4.0 * sf, phys_w, phys_h));
                }
            }
        }

        // c3. Live Region Snip marquee + Floating `[Copy PNG | Place Right | Ask AI | X]` action bar
        if let Some(snip_r) = state.extras.snip_draft_rect {
            if state.page_index < state.doc.pages.len() {
                let proj = PageProjector::for_page(vp, state.doc, state.page_index, sf);
                let sr = proj.rect(snip_r);
                fill_rect(pixmap, sr, with_alpha(theme.accent, 34));
                stroke_rect(
                    pixmap,
                    sr,
                    theme.accent,
                    1.8 * sf,
                    StrokeDash::new(vec![6.0 * sf, 3.0 * sf], 0.0),
                );
                dmg = dmg.union(rect_to_damage(sr, 6.0 * sf, phys_w, phys_h));
            }
        }
        if let Some((sp_idx, sp_rect)) = state.extras.pending_snip {
            if sp_idx < state.doc.pages.len()
                && !state.extras.pages_open
                && !state.extras.stamps_open
            {
                let proj = PageProjector::for_page(vp, state.doc, sp_idx, sf);
                let sr = proj.rect(sp_rect);
                fill_rect(pixmap, sr, with_alpha(theme.accent, 24));
                stroke_rect(pixmap, sr, theme.accent, 2.0 * sf, None);
                dmg = dmg.union(rect_to_damage(sr, 6.0 * sf, phys_w, phys_h));
                if let Some(sm_dmg) = draw_snip_menu(
                    pixmap,
                    font_atlas,
                    vp,
                    state.doc,
                    sp_idx,
                    sp_rect,
                    cursor_screen_pos,
                    theme,
                    sf,
                    phys_w,
                    phys_h,
                ) {
                    dmg = dmg.union(sm_dmg);
                }
            }
        }

        // Mask any live canvas overlay (active_stroke / draft_shape / selection_rect / draft_field / snip)
        // so it NEVER punches through or draws on top of the docked Left Rail, Right Inspector, or Statusline!
        if !dmg.is_empty() {
            let usable_h_px = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf)
                .ceil()
                .clamp(0.0, phys_h as f32) as u32;
            let status_px = DamageRect::new(
                0,
                usable_h_px as i32,
                phys_w as i32,
                (phys_h.saturating_sub(usable_h_px)) as i32,
            );
            let st_ov = intersect_damage(dmg, status_px);
            if !st_ov.is_empty() {
                restore_damage_region(pixmap, base_pixmap, st_ov);
            }
            if state.extras.use_docked_chrome {
                if state.extras.show_left_rail {
                    let (lr_panel, lr_tab) =
                        left_rail_panel_and_tab_rects(logical_w, logical_h, state.toolbar_folded);
                    for r in [lr_panel, lr_tab] {
                        let ov = intersect_damage(dmg, rect_to_clip_damage(r, sf, phys_w, usable_h_px));
                        if !ov.is_empty() {
                            restore_damage_region(pixmap, base_pixmap, ov);
                        }
                    }
                }
                if state.extras.show_right_bar {
                    let (rp_panel, rp_tab) = right_inspector_panel_and_tab_rects(
                        logical_w,
                        logical_h,
                        state.extras.right_panel_folded,
                        state.extras.right_panel_width,
                        state.extras.right_panel_popped_out,
                        state.extras.right_panel_float_size,
                    );
                    for r in [rp_panel, rp_tab] {
                        let ov = intersect_damage(dmg, rect_to_clip_damage(r, sf, phys_w, usable_h_px));
                        if !ov.is_empty() {
                            restore_damage_region(pixmap, base_pixmap, ov);
                        }
                    }
                }
            }
        }

        // Hover/active highlight on always-visible page margin handles + inline guide strip while dragging
        if let Some((drag_page, edge_code)) = state.active_margin_drag {
            if let Some(page) = state.doc.pages.get(drag_page) {
                let proj = PageProjector::for_page(vp, state.doc, drag_page, sf);
                let total_screen = proj.rect(page.total_rect());
                draw_margin_handle_tabs(pixmap, total_screen, theme, sf, Some(edge_code));
                dmg = dmg.union(rect_to_damage(total_screen, 18.0 * sf, phys_w, phys_h));
                if let Some((p_idx, p_edge, p_delta)) = state.extras.pending_crop_outward_preview {
                    if p_idx == drag_page && p_edge == edge_code && p_delta > 0.5 {
                        if let Some(prev_dmg) = draw_crop_outward_preview(
                            pixmap, font_atlas, vp, state.doc, p_idx, p_edge, p_delta, theme, sf,
                            phys_w, phys_h,
                        ) {
                            dmg = dmg.union(prev_dmg);
                        }
                    }
                } else if let Some(strip_dmg) = draw_margin_guide_strip(
                    pixmap, font_atlas, vp, state.doc, drag_page, edge_code, theme, sf, phys_w, phys_h,
                ) {
                    dmg = dmg.union(strip_dmg);
                }
            }
        } else if let Some((c_page, c_edge, c_delta)) = state.extras.crop_choice_popover {
            if let Some(cp_dmg) = draw_crop_choice_popover(
                pixmap,
                font_atlas,
                vp,
                state.doc,
                c_page,
                c_edge,
                c_delta,
                logical_w,
                logical_h,
                state.toolbar_folded,
                state.extras.show_left_rail,
                state.extras.show_right_bar,
                state.extras.right_panel_folded,
                state.extras.right_panel_width,
                state.extras.right_panel_popped_out,
                state.extras.right_panel_float_size,
                cursor_screen_pos,
                theme,
                sf,
                phys_w,
                phys_h,
            ) {
                dmg = dmg.union(cp_dmg);
            }
        } else if !hovering_palette && !any_popup_open {
            if let Some(cp) = cursor_screen_pos {
                if let Some((hit_page, hit_edge)) = vp.hit_test_margin_edge_screen(state.doc, cp, 24.0) {
                    if let Some(page) = state.doc.pages.get(hit_page) {
                        let proj = PageProjector::for_page(vp, state.doc, hit_page, sf);
                        let total_screen = proj.rect(page.total_rect());
                        let edge_code = match hit_edge {
                            crate::app::MarginEdge::Top => 0u8,
                            crate::app::MarginEdge::Right => 1u8,
                            crate::app::MarginEdge::Bottom => 2u8,
                            crate::app::MarginEdge::Left => 3u8,
                        };
                        draw_margin_handle_tabs(pixmap, total_screen, theme, sf, Some(edge_code));
                        dmg = dmg.union(rect_to_damage(total_screen, 18.0 * sf, phys_w, phys_h));
                    }
                }
            }
        }

        // Interactive PDF hyperlink hover underline + sharp 0px destination tooltip
        if !any_popup_open {
            if let Some((lpidx, lidx)) = state.extras.hovered_link {
                if let Some(link) = state.doc.pages.get(lpidx).and_then(|p| p.links.get(lidx)) {
                    let proj = PageProjector::for_page(vp, state.doc, lpidx, sf);
                    let lr = proj.rect(link.rect);
                    fill_rect(pixmap, lr, with_alpha(theme.accent, 34));
                    draw_line(
                        pixmap,
                        Point::new(lr.x, lr.bottom()),
                        Point::new(lr.right(), lr.bottom()),
                        theme.accent,
                        1.4 * sf,
                        None,
                    );
                    dmg = dmg.union(rect_to_damage(lr, 4.0 * sf, phys_w, phys_h));
                    let tip = match &link.target {
                        crate::model::PdfLinkTarget::InternalPage { page_index, .. } => {
                            format!("-> Page {}", page_index + 1)
                        }
                        crate::model::PdfLinkTarget::ExternalUri(uri) => {
                            if uri.chars().count() > 48 {
                                let short: String = uri.chars().take(46).collect();
                                format!("↗ {short}..")
                            } else {
                                format!("↗ {uri}")
                            }
                        }
                    };
                    let tpx = 9.0 * sf;
                    let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &tip, tpx);
                    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, tpx);
                    let bw = tw + 12.0 * sf;
                    let bh = 18.0 * sf;
                    let bx = lr.x.clamp(6.0 * sf, (phys_w as f32 - bw - 6.0 * sf).max(6.0 * sf));
                    let mut by = lr.y - bh - 4.0 * sf;
                    if by < 4.0 * sf {
                        by = lr.bottom() + 4.0 * sf;
                    }
                    let pill = Rect::new(bx, by, bw, bh);
                    fill_rect(pixmap, pill, with_alpha(theme.window_bg, 248));
                    stroke_rect(pixmap, pill, theme.accent, 1.1 * sf, None);
                    {
                        let mut pm = pixmap.as_mut();
                        draw_text_rgba(
                            &mut pm,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &tip,
                            pill.x + 6.0 * sf,
                            pill.y + (pill.h + asc) * 0.5 - sf,
                            tpx,
                            theme.accent,
                        );
                    }
                    dmg = dmg.union(rect_to_damage(pill, 4.0 * sf, phys_w, phys_h));
                }
            }
        }

        // Inter-page gap click-to-insert note page pill (masked whenever any modal/popup is open)
        if !any_popup_open && state.active_margin_drag.is_none() {
            let active_gap = state.extras.pending_gap_insert_after;
            let show_gap = active_gap.or(state.extras.hovered_gap_after);
            if let Some(after_idx) = show_gap {
                if let Some(gap_l) = vp.page_gap_screen_rect(state.doc, after_idx) {
                    let is_armed = active_gap == Some(after_idx);
                    let is_last_gap = after_idx + 1 >= state.doc.pages.len();
                    let gap_px = scale_rect(gap_l, sf);
                    let mid_y = gap_px.y + gap_px.h * 0.5 + if is_last_gap { 5.0 * sf } else { 0.0 };
                    let line_col = if is_armed {
                        theme.accent
                    } else {
                        with_alpha(theme.accent, 145)
                    };
                    draw_line(
                        pixmap,
                        Point::new(gap_px.x + 12.0 * sf, mid_y),
                        Point::new(gap_px.right() - 12.0 * sf, mid_y),
                        line_col,
                        if is_armed { 1.6 * sf } else { 1.0 * sf },
                        None,
                    );
                    let label = if is_armed {
                        "INSERT NOTE PAGE — start typing (Esc cancel)"
                    } else {
                        "+ Click to type note page"
                    };
                    let lpx = 9.5 * sf;
                    let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, label, lpx);
                    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
                    let pill_w = tw + 16.0 * sf;
                    let pill_h = 18.0 * sf;
                    let pill = Rect::new(
                        gap_px.x + (gap_px.w - pill_w) * 0.5,
                        mid_y - pill_h * 0.5,
                        pill_w,
                        pill_h,
                    );
                    let pill_bg = if is_armed {
                        theme.accent
                    } else {
                        with_alpha(theme.window_bg, 242)
                    };
                    let pill_fg = if is_armed {
                        contrast_text(theme.accent)
                    } else {
                        theme.accent
                    };
                    fill_rect(pixmap, pill, pill_bg);
                    stroke_rect(pixmap, pill, theme.accent, 1.2 * sf, None);
                    {
                        let mut pm = pixmap.as_mut();
                        draw_text_rgba(
                            &mut pm,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            label,
                            pill.x + 8.0 * sf,
                            pill.y + (pill.h + asc) * 0.5 - sf,
                            lpx,
                            pill_fg,
                        );
                    }
                    dmg = dmg.union(rect_to_damage(gap_px, 12.0 * sf, phys_w, phys_h));
                }
            }
        }

        // d. Expanded Text Field Popover (above page overlays, below cursor!)
        if !any_popup_open {
        if let Some((pidx, fid)) =
            find_active_overflow_popover(overflowed_fields, state, hovering_palette)
        {
            if let Some(pop_dmg) = draw_expanded_field_popover(
                pixmap,
                font_atlas,
                vp,
                pidx,
                fid,
                phys_w,
                phys_h,
                logical_w,
                logical_h,
                sf,
                palette_panel,
                state,
            ) {
                dmg = dmg.union(pop_dmg);
            }
        }
        }
        let active_qa_panel = if !any_popup_open
            && !state.quick_actions.is_empty()
            && !state.color_picker_open
        {
            state.quick_actions_anchor.and_then(|anchor| {
                quick_action_bar_hit_rects(logical_w, logical_h, anchor, state.quick_actions)
                    .map(|(panel, _)| panel)
            })
        } else {
            None
        };

        // d1.5. Original Handwriting / Detected Math Preview Card (drawn BEFORE Quick Action Bar
        // and positioned via collision-free geometry so it NEVER covers `[= Calculate]` or handles!)
        if !any_popup_open && !state.extras.pages_open && !state.extras.stamps_open {
            if let Some(hw_dmg) = draw_handwritten_source_preview(
                pixmap,
                font_atlas,
                vp,
                logical_w,
                logical_h,
                sf,
                state,
                hovering_palette,
                active_qa_panel,
                phys_w,
                phys_h,
            ) {
                dmg = dmg.union(hw_dmg);
            }
        }

        // d2. Floating Quick Action Bar (`Copy`, `Cut`, `Paste`, `Highlight`, `To Text`, `To Math`, `= Calculate`, `Revert Ink`, inline font controls)
        if !any_popup_open {
        if let Some(anchor) = state.quick_actions_anchor {
            if !state.quick_actions.is_empty() && !state.color_picker_open {
                if let Some(qa_dmg) = draw_quick_action_bar(
                    pixmap,
                    font_atlas,
                    logical_w,
                    logical_h,
                    anchor,
                    state.quick_actions,
                    cursor_screen_pos,
                    state.highlighter_color,
                    state,
                    theme,
                    sf,
                    phys_w,
                    phys_h,
                ) {
                    dmg = dmg.union(qa_dmg);
                }
            }
        }
        }

        // d2c. Right Inspector `PAGES` hover live miniature page thumbnail preview card
        if !modals_open && state.extras.show_right_bar && !state.extras.right_panel_folded {
            if let Some((thumb_page_idx, row_rect)) = state.extras.hovered_inspector_page {
                if let Some(th_dmg) = draw_hovered_inspector_page_thumbnail(
                    pixmap,
                    font_atlas,
                    page_thumb_cache,
                    state,
                    thumb_page_idx,
                    row_rect,
                    logical_w,
                    logical_h,
                    sf,
                    phys_w,
                    phys_h,
                ) {
                    dmg = dmg.union(th_dmg);
                }
            }
        }

        // d2b. Native Installed Font Family Popdown Menu (from Right Inspector `TEXT` or Selection Popup)
        if state.extras.font_dropdown_open {
            if let Some(anchor) = state.extras.font_dropdown_anchor {
                if let Some(fd_dmg) = draw_font_dropdown(
                    pixmap,
                    font_atlas,
                    logical_w,
                    logical_h,
                    anchor,
                    state.extras.font_dropdown_families,
                    state.extras.font_dropdown_scroll,
                    state.extras.active_text_family,
                    cursor_screen_pos,
                    theme,
                    sf,
                    phys_w,
                    phys_h,
                ) {
                    dmg = dmg.union(fd_dmg);
                }
            }
        }
    }

    let hovering_quick_actions = if !modals_open
        && !state.quick_actions.is_empty()
        && cursor_screen_pos.is_some()
    {
        state
            .quick_actions_anchor
            .and_then(|a| quick_action_bar_hit_rects(logical_w, logical_h, a, state.quick_actions))
            .zip(cursor_screen_pos)
            .is_some_and(|((panel, _), cp)| panel.contains_point(cp))
    } else {
        false
    };
    let hovering_right_bar = !state.extras.use_docked_chrome
        && state.extras.show_right_bar
        && cursor_screen_pos.is_some_and(|cp| {
            right_bar_panel_rect(logical_w, logical_h, true)
                .is_some_and(|panel| panel.contains_point(cp))
        });
    let hovering_toc = !state.extras.use_docked_chrome
        && state.extras.toc_open
        && cursor_screen_pos.is_some_and(|cp| {
            toc_sidebar_hit_rects(
                logical_w,
                logical_h,
                state.extras.show_right_bar,
                state.extras.outline,
                state.extras.marks,
                state.extras.toc_scroll,
            )
            .0
            .contains_point(cp)
        });
    let hovering_pages_or_stamps = state.extras.pages_open || state.extras.stamps_open;
    let hovering_snip_menu = cursor_screen_pos.is_some()
        && state
            .extras
            .pending_snip
            .and_then(|(pidx, r)| snip_menu_hit_rects(vp, state.doc, pidx, r))
            .zip(cursor_screen_pos)
            .is_some_and(|((panel, _), cp)| panel.contains_point(cp));

    // Hover tooltips & highlight rings for the Photoshop-style Left Tool Rail & Right Inspector!
    // Check panel/tab bounding boxes FIRST so we allocate zero hit rects when cursor is over canvas!
    let mut hovering_docked_ui = false;
    if !modals_open && state.extras.use_docked_chrome {
        if let Some(cp) = cursor_screen_pos {
            if state.extras.show_left_rail {
                let (lr_panel, lr_tab) =
                    left_rail_panel_and_tab_rects(logical_w, logical_h, state.toolbar_folded);
                if lr_panel.contains_point(cp) || lr_tab.contains_point(cp) {
                    hovering_docked_ui = true;
                    let (_, _, lr_hits) =
                        left_rail_hit_rects(logical_w, logical_h, state.toolbar_folded);
                    if let Some(hit) = lr_hits.iter().find(|h| h.rect.contains_point(cp)) {
                        let br = scale_rect(hit.rect, sf);
                        dmg = dmg.union(draw_palette_hover_highlight(
                            pixmap, br, false, theme, sf, phys_w, phys_h,
                        ));
                        dmg = dmg.union(draw_palette_tooltip(
                            pixmap,
                            font_atlas,
                            hit.rect,
                            hit.action.tooltip(),
                            logical_w,
                            logical_h,
                            theme,
                            sf,
                            phys_w,
                            phys_h,
                        ));
                    }
                }
            }
            if state.extras.show_right_bar {
                let (rp_panel, rp_tab) = right_inspector_panel_and_tab_rects(
                    logical_w,
                    logical_h,
                    state.extras.right_panel_folded,
                    state.extras.right_panel_width,
                    state.extras.right_panel_popped_out,
                    state.extras.right_panel_float_size,
                );
                if rp_panel.contains_point(cp) || rp_tab.contains_point(cp) {
                    hovering_docked_ui = true;
                    let (_, _, rp_hits) = right_inspector_hit_rects_for_tool(
                        logical_w,
                        logical_h,
                        state.extras.right_panel_folded,
                        state.extras.right_panel_width,
                        state.extras.right_panel_popped_out,
                        state.extras.right_panel_float_size,
                        state.extras.right_section_weights,
                        state.palette_colors.len(),
                        state.extras.stamps.len(),
                        state.doc.page_count(),
                        state.extras.pages_scroll,
                        state.doc.bookmarks.len(),
                        state.extras.outline,
                        state.extras.marks,
                        state.extras.toc_scroll,
                        state.pen_tool,
                    );
                    if let Some(hit) = rp_hits.iter().find(|h| h.rect.contains_point(cp)) {
                        if !matches!(
                            hit.action,
                            RightInspectorHit::ResizeLeftEdge
                                | RightInspectorHit::ResizeCorner
                                | RightInspectorHit::SectionSplitter(_)
                                | RightInspectorHit::WidthSlider
                        ) {
                            let br = scale_rect(hit.rect, sf);
                            dmg = dmg.union(draw_palette_hover_highlight(
                                pixmap, br, false, theme, sf, phys_w, phys_h,
                            ));
                        }
                        if let Some(tip) = right_inspector_tooltip(
                            hit.action,
                            state.palette_colors,
                            state.extras.stamps,
                            &state.doc.bookmarks,
                            state.extras.right_panel_popped_out,
                        ) {
                            dmg = dmg.union(draw_tooltip_smart(
                                pixmap,
                                font_atlas,
                                hit.rect,
                                &tip,
                                logical_w,
                                logical_h,
                                true,
                                theme,
                                sf,
                                phys_w,
                                phys_h,
                            ));
                        }
                    }
                }
            }
            if state.color_picker_open && !state.extras.right_panel_folded {
                let (cp_panel, _) = right_inspector_color_picker_hit_rects(
                    logical_w,
                    logical_h,
                    state.extras.right_panel_width,
                    state.extras.right_panel_popped_out,
                    state.extras.right_panel_float_size,
                );
                if cp_panel.contains_point(cp) {
                    hovering_docked_ui = true;
                }
            }
            if state.extras.search_bar_open {
                let (fb_panel, _) = find_bar_hit_rects(
                    logical_w,
                    logical_h,
                    state.extras.search_results.len(),
                );
                if fb_panel.contains_point(cp) {
                    hovering_docked_ui = true;
                }
            }
        }
    }

    // Highlight ring + crisp hotkey/color/shape hover tooltip on legacy floating Pen palette buttons
    if !state.extras.use_docked_chrome {
        if let Some(btn) = hovered_palette_btn {
            if !matches!(
                btn.action,
                PaletteHit::ResizeHandle
                    | PaletteHit::ResizeBottomHandle
                    | PaletteHit::MoveHandle
                    | PaletteHit::WidthSlider
            ) {
                let selected = match btn.action {
                    PaletteHit::Tool(t) => state.pen_tool == t,
                    PaletteHit::ColorIndex(i) => i == state.active_color_idx,
                    PaletteHit::Width(w) => {
                        let active_width = match state.pen_tool {
                            PenToolKind::Highlighter => state.highlighter_width,
                            PenToolKind::Eraser => state.eraser_radius / 4.0,
                            _ => state.pen_width,
                        };
                        (active_width - w).abs() < 0.25
                    }
                    _ => false,
                };
                let btn_px = scale_rect(btn.rect, sf);
                dmg = dmg.union(draw_palette_hover_highlight(
                    pixmap, btn_px, selected, theme, sf, phys_w, phys_h,
                ));
            }
            if let Some(tip) = palette_button_tooltip(btn.action, state.palette_colors) {
                dmg = dmg.union(draw_palette_tooltip(
                    pixmap,
                    font_atlas,
                    btn.rect,
                    &tip,
                    logical_w,
                    logical_h,
                    theme,
                    sf,
                    phys_w,
                    phys_h,
                ));
            }
        }
    }

    // e. Hover cursor ALWAYS drawn LAST:
    //    - When using mouse/trackpad (`!using_stylus`), NEVER draw a fake UI pointer arrow or crosshair
    //      over Select/Cursor/Insert/UI — let the OS native cursor shine cleanly!
    //    - Only draw custom Pen/Highlighter/Eraser tip previews on the canvas (or full stylus cursor when `using_stylus`).
    if let Some(cp) = cursor_screen_pos {
        let sp = Point::new(cp.x * sf, cp.y * sf);
        let over_any_ui = hovering_docked_ui
            || (!state.extras.use_docked_chrome && hovering_palette)
            || hovering_quick_actions
            || (!state.extras.use_docked_chrome && hovering_right_bar)
            || (!state.extras.use_docked_chrome && hovering_toc)
            || hovering_pages_or_stamps
            || state.extras.stamp_editor_open
            || state.extras.font_dropdown_open
            || state.color_picker_open
            || state.extras.close_confirm_open
            || state.extras.bookmark_editor_open
            || (state.extras.search_bar_open && cp.y <= 56.0)
            || hovering_snip_menu
            || hovering_settings
            || hovering_help
            || hovering_cmd_suggest
            || hovering_statusline;

        if state.pan_grab_active && (!over_any_ui || state.extras.using_stylus) {
            dmg = dmg.union(draw_pan_grab_cursor(pixmap, sp, sf, theme, phys_w, phys_h));
        } else if over_any_ui {
            if state.extras.using_stylus || !state.extras.use_docked_chrome {
                dmg = dmg.union(draw_ui_pointer_cursor(pixmap, sp, sf, phys_w, phys_h));
            }
        } else if !modals_open
            && !state.extras.stamp_editor_open
            && (state.mode == RenderMode::Pen || state.pen_tool == PenToolKind::Eraser)
        {
            let draw_tool_cursor = state.extras.using_stylus
                || !state.extras.use_docked_chrome
                || matches!(
                    state.pen_tool,
                    PenToolKind::Pen
                        | PenToolKind::Highlighter
                        | PenToolKind::Eraser
                        | PenToolKind::Pan
                        | PenToolKind::Shape(_)
                );
            if draw_tool_cursor {
                dmg = dmg.union(draw_pen_cursor_preview(
                    pixmap,
                    sp,
                    vp.scale() * sf,
                    sf,
                    state,
                    phys_w,
                    phys_h,
                ));
            }
        }
    }

    dmg
}

fn compute_stroke_damage(
    stroke: &Stroke,
    proj: PageProjector,
    pressure_gamma: f32,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    let Some(bbox) = stroke.bounding_box() else {
        return DamageRect::empty();
    };
    let mut max_w = stroke.base_width;
    if stroke.tool == StrokeTool::Pen {
        for p in &stroke.points {
            max_w = max_w.max(stroke.width_at(*p, pressure_gamma));
        }
    }
    let sr = proj.rect(bbox);
    let pad = (max_w * proj.scale() * 0.75 + 6.0 * proj.sf).max(6.0 * proj.sf);
    rect_to_damage(sr, pad, phys_w, phys_h)
}

fn compute_shape_damage(
    shape: &Shape,
    proj: PageProjector,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    let bbox = shape.bounding_box();
    let sr = proj.rect(bbox);
    let pad = (shape.stroke_width * proj.scale() + 18.0 * sf).max(16.0 * sf);
    rect_to_damage(sr, pad, phys_w, phys_h)
}

fn draw_drop_shadow(pixmap: &mut Pixmap, rect: Rect, base_shadow: [u8; 4], sf: f32) {
    // Mango-rice sharp flat aesthetic (shadows = 0, border_radius = 0): crisp 1px rectangular frame
    // instead of soft blurred/rounded drop shadows (also faster and cleaner over 50% translucent bg).
    let border_col = [base_shadow[0], base_shadow[1], base_shadow[2], 145];
    let frame = Rect::new(
        rect.x - 0.5 * sf,
        rect.y - 0.5 * sf,
        rect.w + sf,
        rect.h + sf,
    );
    stroke_rect(pixmap, frame, border_col, 1.0 * sf, None);
}

#[inline]
fn intersect_rects(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    if x1 <= x0 || y1 <= y0 {
        Rect::new(x0, y0, 0.0, 0.0)
    } else {
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_page_guides(
    pixmap: &mut Pixmap,
    page: &PageState,
    proj: PageProjector,
    guide: PageGuide,
    spacing_pt: f32,
    invert_paper: bool,
    clip_page_rect: Option<Rect>,
    exclude_pdf_rect: Option<Rect>,
) {
    if guide == PageGuide::Blank {
        return;
    }
    let total = page.total_rect();
    let s = proj.scale();
    let sf = proj.sf;
    let step = spacing_pt.clamp(8.0, 48.0);
    if step * s < 4.0 * sf {
        return;
    }

    // Clip strictly to the intersection of the page, the target pixmap bounds, and optional clip_page_rect.
    let inv_s = 1.0 / s.max(1e-5);
    let pad_pt = 4.0 * inv_s * sf;
    let pm_page = Rect::new(
        -proj.origin_px.x * inv_s - pad_pt,
        -proj.origin_px.y * inv_s - pad_pt,
        pixmap.width() as f32 * inv_s + pad_pt * 2.0,
        pixmap.height() as f32 * inv_s + pad_pt * 2.0,
    );
    let mut vis = intersect_rects(total, pm_page);
    if let Some(cr) = clip_page_rect {
        vis = intersect_rects(vis, cr);
    }
    if vis.w <= 0.0 || vis.h <= 0.0 {
        return;
    }
    // If the entire visible area is strictly covered by an opaque original PDF page tile, skip all guides!
    if let Some(ex) = exclude_pdf_rect {
        if vis.x >= ex.x + 2.0
            && vis.y >= ex.y + 2.0
            && vis.right() <= ex.right() - 2.0
            && vis.bottom() <= ex.bottom() - 2.0
        {
            return;
        }
    }

    match guide {
        PageGuide::Blank => {}
        PageGuide::DotGrid => {
            // Direct zero-allocation analytical AA circle stamping into pixmap RGBA buffer!
            let r = (1.1 * s).clamp(0.8 * sf, 2.2 * sf);
            let outer_r = r + 0.5;
            let outer_r2 = outer_r * outer_r;
            let inner_r = (r - 0.5).max(0.0);
            let inner_r2 = inner_r * inner_r;
            let dot_col = if invert_paper {
                [88u8, 96, 112, 255]
            } else {
                [182u8, 192, 206, 255]
            };
            let cr = dot_col[0] as u32;
            let cg = dot_col[1] as u32;
            let cb = dot_col[2] as u32;
            let pm_w = pixmap.width() as i32;
            let pm_h = pixmap.height() as i32;
            let stride = pm_w as usize * 4;
            let data = pixmap.data_mut();

            let x_start = (vis.x.max(total.x) / step).ceil() * step;
            let x_end = vis.right().min(total.right());
            let y_start = (vis.y.max(total.y) / step).ceil() * step;
            let y_end = vis.bottom().min(total.bottom());
            if x_start >= x_end || y_start >= y_end {
                return;
            }

            let step_px = step * s;
            let mut y = y_start;
            while y < y_end {
                let y_in_pdf = exclude_pdf_rect
                    .is_some_and(|ex| y > ex.y + 2.0 && y < ex.bottom() - 2.0);
                let cy = proj.origin_px.y + y * s;
                let py0 = (cy - outer_r).floor().max(0.0) as i32;
                let py1 = (cy + outer_r).ceil().min((pm_h - 1) as f32) as i32;
                if py0 <= py1 {
                    let mut x = x_start;
                    let mut cx = proj.origin_px.x + x * s;
                    while x < x_end {
                        if y_in_pdf {
                            if let Some(ex) = exclude_pdf_rect {
                                if x > ex.x + 2.0 && x < ex.right() - 2.0 {
                                    // Jump straight past the opaque PDF page interior!
                                    let next_x = ((ex.right() - 2.0) / step).ceil() * step;
                                    if next_x > x {
                                        x = next_x;
                                        cx = proj.origin_px.x + x * s;
                                        continue;
                                    }
                                }
                            }
                        }
                        let px0 = (cx - outer_r).floor().max(0.0) as i32;
                        let px1 = (cx + outer_r).ceil().min((pm_w - 1) as f32) as i32;
                        if px0 <= px1 {
                            for py in py0..=py1 {
                                let dy = (py as f32 + 0.5) - cy;
                                let dy2 = dy * dy;
                                if dy2 >= outer_r2 {
                                    continue;
                                }
                                let row_off = py as usize * stride;
                                for px in px0..=px1 {
                                    let dx = (px as f32 + 0.5) - cx;
                                    let d2 = dx * dx + dy2;
                                    if d2 >= outer_r2 {
                                        continue;
                                    }
                                    let off = row_off + px as usize * 4;
                                    if d2 <= inner_r2 {
                                        data[off] = dot_col[0];
                                        data[off + 1] = dot_col[1];
                                        data[off + 2] = dot_col[2];
                                        data[off + 3] = 255;
                                    } else {
                                        let cov = (outer_r - d2.sqrt()).clamp(0.0, 1.0);
                                        let a = (cov * 255.0 + 0.5) as u32;
                                        if a == 255 {
                                            data[off] = dot_col[0];
                                            data[off + 1] = dot_col[1];
                                            data[off + 2] = dot_col[2];
                                            data[off + 3] = 255;
                                        } else if a > 0 {
                                            let inv = 255 - a;
                                            data[off] = div255_u32(cr * a + data[off] as u32 * inv) as u8;
                                            data[off + 1] =
                                                div255_u32(cg * a + data[off + 1] as u32 * inv) as u8;
                                            data[off + 2] =
                                                div255_u32(cb * a + data[off + 2] as u32 * inv) as u8;
                                            data[off + 3] =
                                                (a + div255_u32(data[off + 3] as u32 * inv)).min(255) as u8;
                                        }
                                    }
                                }
                            }
                        }
                        x += step;
                        cx += step_px;
                    }
                }
                y += step;
            }
        }
        PageGuide::Ruled => {
            let line_col = if invert_paper {
                [68, 76, 90, 255]
            } else {
                [202, 216, 232, 255]
            };
            let x0 = (total.x + 12.0).max(vis.x - 2.0);
            let x1 = (total.right() - 12.0).min(vis.right() + 2.0);
            if x0 >= x1 {
                return;
            }
            let y_start = (vis.y.max(total.y) / step).ceil() * step;
            let y_end = vis.bottom().min(total.bottom());
            let mut pb = PathBuilder::new();
            let sx0 = proj.origin_px.x + x0 * s;
            let sx1 = proj.origin_px.x + x1 * s;
            let mut y = y_start;
            while y < y_end {
                let sy = proj.origin_px.y + y * s;
                pb.move_to(sx0, sy);
                pb.line_to(sx1, sy);
                y += step;
            }
            if let Some(path) = pb.finish() {
                let paint = solid_paint(line_col);
                let st = SkiaStroke {
                    width: (0.8 * s).clamp(0.75 * sf, 1.5 * sf),
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
        }
        PageGuide::Graph => {
            let minor = if invert_paper {
                [56, 62, 74, 255]
            } else {
                [218, 226, 236, 255]
            };
            let major = if invert_paper {
                [84, 92, 108, 255]
            } else {
                [184, 200, 218, 255]
            };

            let mut pb_minor = PathBuilder::new();
            let mut pb_major = PathBuilder::new();

            let vx0 = vis.x.max(total.x);
            let vx1 = vis.right().min(total.right());
            let vy0 = vis.y.max(total.y);
            let vy1 = vis.bottom().min(total.bottom());
            let svx0 = proj.origin_px.x + vx0 * s;
            let svx1 = proj.origin_px.x + vx1 * s;
            let svy0 = proj.origin_px.y + vy0 * s;
            let svy1 = proj.origin_px.y + vy1 * s;

            let min_ix = (vx0 / step).ceil() as i32;
            let max_ix = (vx1 / step).floor() as i32;
            for ix in min_ix..=max_ix {
                let sx = proj.origin_px.x + (ix as f32 * step) * s;
                let pb = if ix % 5 == 0 {
                    &mut pb_major
                } else {
                    &mut pb_minor
                };
                pb.move_to(sx, svy0);
                pb.line_to(sx, svy1);
            }

            let min_iy = (vy0 / step).ceil() as i32;
            let max_iy = (vy1 / step).floor() as i32;
            for iy in min_iy..=max_iy {
                let sy = proj.origin_px.y + (iy as f32 * step) * s;
                let pb = if iy % 5 == 0 {
                    &mut pb_major
                } else {
                    &mut pb_minor
                };
                pb.move_to(svx0, sy);
                pb.line_to(svx1, sy);
            }

            if let Some(path) = pb_minor.finish() {
                let paint = solid_paint(minor);
                let st = SkiaStroke {
                    width: 0.75 * sf,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
            if let Some(path) = pb_major.finish() {
                let paint = solid_paint(major);
                let st = SkiaStroke {
                    width: 1.1 * sf,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
        }
        PageGuide::Cornell => {
            let line_col = if invert_paper {
                [64, 72, 86, 255]
            } else {
                [202, 216, 232, 255]
            };
            let div_col = if invert_paper {
                [108, 120, 144, 255]
            } else {
                [142, 162, 192, 255]
            };
            let header_h = (total.h * 0.095).clamp(48.0, 84.0);
            let summary_h = (total.h * 0.16).clamp(64.0, 148.0);
            let cue_x = total.x + (total.w * 0.28).clamp(80.0, 220.0);
            let pad_x = 18.0_f32;
            let header_y = total.y + header_h;
            let summary_y = total.bottom() - summary_h;

            // Ruled lines inside the right notes column
            let mut pb_lines = PathBuilder::new();
            let lx0 = (cue_x + 8.0).max(vis.x);
            let lx1 = (total.right() - pad_x).min(vis.right());
            if lx0 < lx1 {
                let sx0 = proj.origin_px.x + lx0 * s;
                let sx1 = proj.origin_px.x + lx1 * s;
                let mut y = header_y + step;
                while y < summary_y - 4.0 {
                    if y >= vis.y - 2.0 && y <= vis.bottom() + 2.0 {
                        let sy = proj.origin_px.y + y * s;
                        pb_lines.move_to(sx0, sy);
                        pb_lines.line_to(sx1, sy);
                    }
                    y += step;
                }
            }
            if let Some(path) = pb_lines.finish() {
                let paint = solid_paint(line_col);
                let st = SkiaStroke {
                    width: (0.75 * s).clamp(0.7 * sf, 1.4 * sf),
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }

            // Crisp Cornell structural divider rules (header, cue column, summary)
            let mut pb_div = PathBuilder::new();
            let dx0 = (total.x + pad_x).max(vis.x);
            let dx1 = (total.right() - pad_x).min(vis.right());
            if dx0 < dx1 {
                let sdx0 = proj.origin_px.x + dx0 * s;
                let sdx1 = proj.origin_px.x + dx1 * s;
                if header_y >= vis.y - 2.0 && header_y <= vis.bottom() + 2.0 {
                    let sy = proj.origin_px.y + header_y * s;
                    pb_div.move_to(sdx0, sy);
                    pb_div.line_to(sdx1, sy);
                }
                if summary_y >= vis.y - 2.0 && summary_y <= vis.bottom() + 2.0 {
                    let sy = proj.origin_px.y + summary_y * s;
                    pb_div.move_to(sdx0, sy);
                    pb_div.line_to(sdx1, sy);
                }
            }
            if cue_x >= vis.x - 2.0 && cue_x <= vis.right() + 2.0 {
                let cy0 = header_y.max(vis.y);
                let cy1 = summary_y.min(vis.bottom());
                if cy0 < cy1 {
                    let scx = proj.origin_px.x + cue_x * s;
                    pb_div.move_to(scx, proj.origin_px.y + cy0 * s);
                    pb_div.line_to(scx, proj.origin_px.y + cy1 * s);
                }
            }
            if let Some(path) = pb_div.finish() {
                let paint = solid_paint(div_col);
                let st = SkiaStroke {
                    width: (1.15 * s).clamp(1.0 * sf, 2.0 * sf),
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
        }
        PageGuide::HexGrid => {
            let col = if invert_paper {
                [74, 82, 98, 255]
            } else {
                [188, 200, 218, 255]
            };
            let r = (step * 0.78).clamp(8.0, 32.0);
            let hex_w = r * 3.0_f32.sqrt();
            let row_dy = r * 1.5;
            let row_min = (((vis.y - total.y - r) / row_dy).floor() as i32).max(-1);
            let row_max = (((vis.bottom() - total.y + r) / row_dy).ceil() as i32) + 1;
            let col_min = (((vis.x - total.x - hex_w) / hex_w).floor() as i32) - 1;
            let col_max = (((vis.right() - total.x + hex_w) / hex_w).ceil() as i32) + 1;
            let mut pb = PathBuilder::new();
            let half_w = hex_w * 0.5;
            let half_r = r * 0.5;
            let vx0 = vis.x.max(total.x);
            let vx1 = vis.right().min(total.right());
            let vy0 = vis.y.max(total.y);
            let vy1 = vis.bottom().min(total.bottom());
            if vx0 >= vx1 || vy0 >= vy1 {
                return;
            }
            let push_clipped_seg = |pb: &mut PathBuilder, x0: f32, y0: f32, x1: f32, y1: f32| {
                // Zero-alloc Liang-Barsky clip against [vx0..vx1] x [vy0..vy1]
                let dx = x1 - x0;
                let dy = y1 - y0;
                let mut t0 = 0.0_f32;
                let mut t1 = 1.0_f32;
                for (p, q) in [
                    (-dx, x0 - vx0),
                    (dx, vx1 - x0),
                    (-dy, y0 - vy0),
                    (dy, vy1 - y0),
                ] {
                    if p.abs() < 1e-6 {
                        if q < 0.0 {
                            return;
                        }
                    } else {
                        let t = q / p;
                        if p < 0.0 {
                            if t > t1 {
                                return;
                            }
                            if t > t0 {
                                t0 = t;
                            }
                        } else {
                            if t < t0 {
                                return;
                            }
                            if t < t1 {
                                t1 = t;
                            }
                        }
                    }
                }
                if t1 > t0 + 1e-4 {
                    let cx0 = x0 + dx * t0;
                    let cy0 = y0 + dy * t0;
                    let cx1 = x0 + dx * t1;
                    let cy1 = y0 + dy * t1;
                    pb.move_to(proj.origin_px.x + cx0 * s, proj.origin_px.y + cy0 * s);
                    pb.line_to(proj.origin_px.x + cx1 * s, proj.origin_px.y + cy1 * s);
                }
            };
            for row in row_min..=row_max {
                let cy = total.y + row as f32 * row_dy;
                let x_off = if row.rem_euclid(2) == 1 { half_w } else { 0.0 };
                for c in col_min..=col_max {
                    let cx = total.x + c as f32 * hex_w + x_off;
                    if cx + hex_w < vx0 || cx - hex_w > vx1 || cy + r < vy0 || cy - r > vy1 {
                        continue;
                    }
                    let x5 = cx - half_w;
                    let y5 = cy - half_r;
                    let x0 = cx;
                    let y0 = cy - r;
                    let x1 = cx + half_w;
                    let y1 = y5;
                    let y2 = cy + half_r;
                    push_clipped_seg(&mut pb, x5, y5, x0, y0);
                    push_clipped_seg(&mut pb, x0, y0, x1, y1);
                    push_clipped_seg(&mut pb, x1, y1, x1, y2);
                }
            }
            if let Some(path) = pb.finish() {
                let paint = solid_paint(col);
                let st = SkiaStroke {
                    width: (0.75 * s).clamp(0.7 * sf, 1.4 * sf),
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
        }
        PageGuide::Isometric => {
            let col = if invert_paper {
                [72, 80, 96, 255]
            } else {
                [192, 204, 222, 255]
            };
            let dx = (step * 0.866_025_4).clamp(7.0, 42.0);
            let dy = (dx / 3.0_f32.sqrt()).max(4.0);
            let slope = 1.0_f32 / 3.0_f32.sqrt(); // tan(30°)
            let vx0 = vis.x.max(total.x);
            let vx1 = vis.right().min(total.right());
            let vy0 = vis.y.max(total.y);
            let vy1 = vis.bottom().min(total.bottom());
            if vx0 >= vx1 || vy0 >= vy1 {
                return;
            }
            let mut pb = PathBuilder::new();
            // Vertical lines
            let min_ix = ((vx0 - total.x) / dx).ceil() as i32;
            let max_ix = ((vx1 - total.x) / dx).floor() as i32;
            let svy0 = proj.origin_px.y + vy0 * s;
            let svy1 = proj.origin_px.y + vy1 * s;
            for ix in min_ix..=max_ix {
                let sx = proj.origin_px.x + (total.x + ix as f32 * dx) * s;
                pb.move_to(sx, svy0);
                pb.line_to(sx, svy1);
            }
            // Clip helper for sloped line y = c + m*(x - total.x) against [vx0..vx1] x [vy0..vy1]
            let step_y = dy * 2.0;
            let push_clipped_diag = |pb: &mut PathBuilder, m: f32| {
                let c_vals = [
                    vy0 - m * (vx0 - total.x),
                    vy0 - m * (vx1 - total.x),
                    vy1 - m * (vx0 - total.x),
                    vy1 - m * (vx1 - total.x),
                ];
                let c_min = c_vals.into_iter().fold(f32::INFINITY, f32::min);
                let c_max = c_vals.into_iter().fold(f32::NEG_INFINITY, f32::max);
                let k0 = ((c_min - total.y) / step_y).floor() as i32;
                let k1 = ((c_max - total.y) / step_y).ceil() as i32;
                for k in k0..=k1 {
                    let c = total.y + k as f32 * step_y;
                    // Intersect y = c + m*(x - total.x) with [vx0, vx1] x [vy0, vy1]
                    let mut x_lo = vx0;
                    let mut x_hi = vx1;
                    let xa = total.x + (vy0 - c) / m;
                    let xb = total.x + (vy1 - c) / m;
                    let (ym_lo, ym_hi) = if xa <= xb { (xa, xb) } else { (xb, xa) };
                    x_lo = x_lo.max(ym_lo);
                    x_hi = x_hi.min(ym_hi);
                    if x_hi > x_lo + 0.1 {
                        let y_lo = c + m * (x_lo - total.x);
                        let y_hi = c + m * (x_hi - total.x);
                        pb.move_to(proj.origin_px.x + x_lo * s, proj.origin_px.y + y_lo * s);
                        pb.line_to(proj.origin_px.x + x_hi * s, proj.origin_px.y + y_hi * s);
                    }
                }
            };
            push_clipped_diag(&mut pb, slope);
            push_clipped_diag(&mut pb, -slope);

            if let Some(path) = pb.finish() {
                let paint = solid_paint(col);
                let st = SkiaStroke {
                    width: (0.7 * s).clamp(0.65 * sf, 1.3 * sf),
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
        }
        PageGuide::Millimeter => {
            let mm = crate::model::PT_PER_MM;
            let fine_col = if invert_paper {
                [50, 58, 66, 255]
            } else {
                [224, 235, 229, 255]
            };
            let med_col = if invert_paper {
                [68, 79, 88, 255]
            } else {
                [194, 215, 204, 255]
            };
            let maj_col = if invert_paper {
                [92, 108, 118, 255]
            } else {
                [154, 188, 172, 255]
            };
            let vx0 = vis.x.max(total.x);
            let vx1 = vis.right().min(total.right());
            let vy0 = vis.y.max(total.y);
            let vy1 = vis.bottom().min(total.bottom());
            if vx0 >= vx1 || vy0 >= vy1 {
                return;
            }
            let svx0 = proj.origin_px.x + vx0 * s;
            let svx1 = proj.origin_px.x + vx1 * s;
            let svy0 = proj.origin_px.y + vy0 * s;
            let svy1 = proj.origin_px.y + vy1 * s;

            let draw_fine = mm * s >= 2.2 * sf;
            let mut pb_fine = PathBuilder::new();
            let mut pb_med = PathBuilder::new();
            let mut pb_maj = PathBuilder::new();

            let min_ix = ((vx0 - total.x) / mm).ceil() as i32;
            let max_ix = ((vx1 - total.x) / mm).floor() as i32;
            for ix in min_ix..=max_ix {
                let is_maj = ix % 10 == 0;
                let is_med = ix % 5 == 0;
                if !is_maj && !is_med && !draw_fine {
                    continue;
                }
                let sx = proj.origin_px.x + (total.x + ix as f32 * mm) * s;
                let pb = if is_maj {
                    &mut pb_maj
                } else if is_med {
                    &mut pb_med
                } else {
                    &mut pb_fine
                };
                pb.move_to(sx, svy0);
                pb.line_to(sx, svy1);
            }
            let min_iy = ((vy0 - total.y) / mm).ceil() as i32;
            let max_iy = ((vy1 - total.y) / mm).floor() as i32;
            for iy in min_iy..=max_iy {
                let is_maj = iy % 10 == 0;
                let is_med = iy % 5 == 0;
                if !is_maj && !is_med && !draw_fine {
                    continue;
                }
                let sy = proj.origin_px.y + (total.y + iy as f32 * mm) * s;
                let pb = if is_maj {
                    &mut pb_maj
                } else if is_med {
                    &mut pb_med
                } else {
                    &mut pb_fine
                };
                pb.move_to(svx0, sy);
                pb.line_to(svx1, sy);
            }
            if let Some(path) = pb_fine.finish() {
                let paint = solid_paint(fine_col);
                let st = SkiaStroke { width: 0.55 * sf, ..Default::default() };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
            if let Some(path) = pb_med.finish() {
                let paint = solid_paint(med_col);
                let st = SkiaStroke { width: 0.78 * sf, ..Default::default() };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
            if let Some(path) = pb_maj.finish() {
                let paint = solid_paint(maj_col);
                let st = SkiaStroke { width: 1.15 * sf, ..Default::default() };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
        }
    }
}

#[inline]
#[allow(dead_code)]
fn obsidian_note_bg(theme: &Theme, _invert_paper: bool) -> [u8; 4] {
    theme.canvas_bg
}

/// Renders sharp 0px seamless GTK-themed note chrome (3px left accent stripe + subtle border + `MD` tag).
fn draw_obsidian_note_page_chrome(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    total_screen: Rect,
    theme: &Theme,
    sf: f32,
) {
    // 3px sharp left accent bar (Obsidian callout / note marker)
    fill_rect(
        pixmap,
        Rect::new(total_screen.x, total_screen.y, 3.0 * sf, total_screen.h),
        theme.accent,
    );
    stroke_rect(
        pixmap,
        total_screen,
        with_alpha(theme.border, 130),
        1.0 * sf,
        None,
    );
    let tag = "MD";
    let tpx = 8.0 * sf;
    let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, tag, tpx);
    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, tpx);
    if total_screen.w > tw + 20.0 * sf && total_screen.h > asc + 8.0 * sf {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            tag,
            total_screen.right() - tw - 8.0 * sf,
            total_screen.y + 4.0 * sf + asc,
            tpx,
            with_alpha(theme.fg_muted, 175),
        );
    }
}

/// Renders an Obsidian Live-Preview Markdown note field cleanly inside a dynamic note page:
/// - Unfocused / non-active lines render `#`/`##`/`###` headings, `> ` quotes, `- `/`•` lists,
///   `- [ ]`/`- [x]` tasks, `---` dividers, and inline `**bold**` / `*italic*` / `` `code` ``.
/// - The actively edited line displays exact raw Markdown characters with syntax tinting,
///   selection highlights, and Insert line caret or Text-Box Normal block caret.
/// - Uses the user's GTK theme colors (`theme.fg`, `theme.fg_muted`, `theme.accent`, `theme.surface`)
///   seamlessly on screen, while PDF export defaults to crisp black text on white paper!
#[allow(clippy::too_many_arguments)]
pub fn draw_obsidian_markdown_note(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    field: &FillableField,
    rect: Rect,
    s: f32,
    sf: f32,
    theme: &Theme,
    _invert_paper: bool,
    is_live: bool,
    is_tb_norm: bool,
    cursor_char: usize,
    sel_range: Option<(usize, usize)>,
    ime_preedit: Option<&str>,
) {
    let body_pt = field
        .font_hint
        .as_ref()
        .map(|h| h.size_pt)
        .unwrap_or(12.5)
        .clamp(10.0, 28.0);
    let body_px = (body_pt * s).max(7.0 * sf);
    let base_family = field
        .font_hint
        .as_ref()
        .map(|h| h.family)
        .unwrap_or(FontFamilyHint::Sans);
    let custom_fam = field
        .font_hint
        .as_ref()
        .and_then(|h| h.custom_family.as_deref());
    let fg = theme.fg;
    let muted_fg = theme.fg_muted;
    let accent_fg = theme.accent;
    let code_bg = with_alpha(theme.surface, 200);

    let composed: String;
    let (text, eff_cursor) = if let Some(pre) = ime_preedit.filter(|p| !p.is_empty()) {
        let (c, _ps, pe) = compose_with_preedit(&field.value, cursor_char, Some(pre));
        composed = c;
        (composed.as_str(), pe)
    } else {
        (field.value.as_str(), cursor_char.min(field.value.chars().count()))
    };

    // Subtle placeholder when empty
    if text.is_empty() && !is_live {
        let (asc, _, _) = font_atlas.line_metrics(base_family, body_px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            base_family,
            "# Markdown note...",
            rect.x,
            rect.y + asc,
            body_px,
            muted_fg,
        );
        return;
    }

    let max_w = rect.w.max(20.0 * sf);
    let mut y = rect.y;
    let mut global_char = 0usize;

    for raw_line in text.split('\n') {
        let line_chars: Vec<char> = raw_line.chars().collect();
        let line_start = global_char;
        let line_end = global_char + line_chars.len();
        let is_active_line = is_live && eff_cursor >= line_start && eff_cursor <= line_end;

        // Detect Markdown block prefix
        let (heading_level, is_quote, is_hr, task_state, is_bullet, prefix_chars) =
            if raw_line.starts_with("### ") {
                (3u8, false, false, None, false, 4usize)
            } else if raw_line.starts_with("## ") {
                (2u8, false, false, None, false, 3usize)
            } else if raw_line.starts_with("# ") {
                (1u8, false, false, None, false, 2usize)
            } else if raw_line.starts_with("> ") {
                (0u8, true, false, None, false, 2usize)
            } else if raw_line.starts_with("- [ ] ") || raw_line.starts_with("* [ ] ") {
                (0u8, false, false, Some(false), false, 6usize)
            } else if raw_line.starts_with("- [x] ")
                || raw_line.starts_with("- [X] ")
                || raw_line.starts_with("* [x] ")
                || raw_line.starts_with("* [X] ")
            {
                (0u8, false, false, Some(true), false, 6usize)
            } else if raw_line.starts_with("- ") || raw_line.starts_with("* ") {
                (0u8, false, false, None, true, 2usize)
            } else if !is_active_line
                && (raw_line.trim() == "---" || raw_line.trim() == "***")
            {
                (0u8, false, true, None, false, 0usize)
            } else {
                (0u8, false, false, None, false, 0usize)
            };

        let scale = match heading_level {
            1 => 1.45_f32,
            2 => 1.28_f32,
            3 => 1.15_f32,
            _ => 1.0_f32,
        };
        let line_px = body_px * scale;
        let (ascent, _desc, base_lh) = font_atlas.line_metrics(base_family, line_px);
        let line_h = (line_px * 1.48).max(base_lh);

        if is_hr {
            let hr_y = y + line_h * 0.5;
            draw_line(
                pixmap,
                Point::new(rect.x, hr_y),
                Point::new(rect.right(), hr_y),
                with_alpha(theme.border, 220),
                1.2 * sf,
                None,
            );
            y += line_h;
            global_char = line_end + 1;
            continue;
        }

        if is_active_line {
            // Obsidian Live Preview on active line: render exact editable characters with wrapped rows
            // so caret & selection positions are 100% exact!
            let mut x = rect.x;
            let mut row_y = y;
            let bold_line = heading_level > 0;
            let mut caret_pos: Option<(f32, f32)> = None;
            let local_cursor = eff_cursor.saturating_sub(line_start);

            for (ci, &ch) in line_chars.iter().enumerate() {
                let cw = measure_styled_char_width(
                    font_atlas,
                    base_family,
                    custom_fam,
                    bold_line,
                    is_quote,
                    ch,
                    line_px,
                );
                if x > rect.x && x + cw > rect.x + max_w {
                    x = rect.x;
                    row_y += line_h;
                }
                if ci == local_cursor {
                    caret_pos = Some((x, row_y));
                }
                let gidx = line_start + ci;
                if let Some((slo, shi)) = sel_range {
                    if gidx >= slo && gidx < shi {
                        fill_rect(
                            pixmap,
                            Rect::new(x, row_y, cw.max(3.0 * sf), line_h),
                            with_alpha(theme.accent, 130),
                        );
                    }
                }
                let is_md_syntax = (ci < prefix_chars && prefix_chars > 0)
                    || matches!(ch, '*' | '`' | '~');
                let col = if is_md_syntax {
                    accent_fg
                } else if is_quote {
                    muted_fg
                } else {
                    fg
                };
                {
                    let mut pm = pixmap.as_mut();
                    draw_styled_char_rgba(
                        &mut pm,
                        font_atlas,
                        base_family,
                        custom_fam,
                        bold_line,
                        is_quote,
                        ch,
                        x,
                        row_y + ascent,
                        line_px,
                        col,
                    );
                }
                x += cw;
            }
            if local_cursor >= line_chars.len() {
                caret_pos = Some((x, row_y));
            }
            if let Some((cx, cy)) = caret_pos {
                let cy0 = cy.max(rect.y);
                let cy1 = (cy + ascent + 3.0 * sf).min(rect.bottom() + 4.0 * sf);
                if is_tb_norm {
                    let bw = (ascent * 0.58).clamp(5.0 * sf, 10.0 * sf);
                    fill_rect(
                        pixmap,
                        Rect::new(cx, cy0, bw, (cy1 - cy0).max(2.0 * sf)),
                        with_alpha(theme.accent, 160),
                    );
                    stroke_rect(
                        pixmap,
                        Rect::new(cx, cy0, bw, (cy1 - cy0).max(2.0 * sf)),
                        theme.accent,
                        1.0 * sf,
                        None,
                    );
                } else {
                    draw_line(
                        pixmap,
                        Point::new(cx, cy0),
                        Point::new(cx, cy1),
                        theme.accent,
                        1.6 * sf,
                        None,
                    );
                }
            }
            if heading_level == 1 {
                let rule_y = row_y + line_h + 1.0 * sf;
                draw_line(
                    pixmap,
                    Point::new(rect.x, rule_y),
                    Point::new(rect.right(), rule_y),
                    with_alpha(theme.border, 175),
                    1.0 * sf,
                    None,
                );
                row_y += 6.0 * s;
            }
            y = row_y + line_h;
        } else {
            // Obsidian rendered view for unfocused / non-active Markdown lines!
            let mut indent_x = 0.0_f32;
            let content_slice: &[char] = if prefix_chars > 0 && prefix_chars <= line_chars.len() {
                &line_chars[prefix_chars..]
            } else {
                &line_chars[..]
            };

            if is_quote {
                indent_x = 14.0 * s;
                fill_rect(
                    pixmap,
                    Rect::new(rect.x + 2.0 * s, y + 2.0 * sf, 2.5 * sf, line_h - 4.0 * sf),
                    theme.accent,
                );
            } else if let Some(checked) = task_state {
                indent_x = 18.0 * s;
                let cb_sz = (line_px * 0.82).clamp(8.0 * sf, 16.0 * sf);
                let cb_r = Rect::new(
                    rect.x + 2.0 * s,
                    y + (line_h - cb_sz) * 0.5,
                    cb_sz,
                    cb_sz,
                );
                stroke_rect(pixmap, cb_r, accent_fg, 1.1 * sf, None);
                if checked {
                    fill_rect(pixmap, cb_r, with_alpha(theme.accent, 65));
                    draw_line(
                        pixmap,
                        Point::new(cb_r.x + cb_r.w * 0.2, cb_r.y + cb_r.h * 0.55),
                        Point::new(cb_r.x + cb_r.w * 0.45, cb_r.y + cb_r.h * 0.8),
                        accent_fg,
                        1.4 * sf,
                        None,
                    );
                    draw_line(
                        pixmap,
                        Point::new(cb_r.x + cb_r.w * 0.45, cb_r.y + cb_r.h * 0.8),
                        Point::new(cb_r.x + cb_r.w * 0.82, cb_r.y + cb_r.h * 0.22),
                        accent_fg,
                        1.4 * sf,
                        None,
                    );
                }
            } else if is_bullet {
                indent_x = 15.0 * s;
                let dot = (3.4 * s).clamp(2.5 * sf, 6.0 * sf);
                fill_rect(
                    pixmap,
                    Rect::new(
                        rect.x + 4.0 * s,
                        y + ascent * 0.62,
                        dot,
                        dot,
                    ),
                    accent_fg,
                );
            }

            let mut x = rect.x + indent_x;
            let mut row_y = y;
            let mut bold = heading_level > 0;
            let mut italic = is_quote;
            let mut in_code = false;
            let strike_line = task_state == Some(true);
            let mut i = 0usize;
            while i < content_slice.len() {
                if !in_code
                    && i + 1 < content_slice.len()
                    && content_slice[i] == '*'
                    && content_slice[i + 1] == '*'
                {
                    bold = !bold;
                    i += 2;
                    continue;
                }
                if !in_code && content_slice[i] == '*' {
                    italic = !italic;
                    i += 1;
                    continue;
                }
                if content_slice[i] == '`' {
                    in_code = !in_code;
                    i += 1;
                    continue;
                }
                let ch = content_slice[i];
                let fam = if in_code {
                    FontFamilyHint::Monospace
                } else {
                    base_family
                };
                let draw_px = if in_code { line_px * 0.92 } else { line_px };
                let cw = measure_styled_char_width(
                    font_atlas,
                    fam,
                    if in_code { None } else { custom_fam },
                    bold,
                    italic,
                    ch,
                    draw_px,
                );
                if x > rect.x + indent_x && x + cw > rect.x + max_w {
                    x = rect.x + indent_x;
                    row_y += line_h;
                    if is_quote {
                        fill_rect(
                            pixmap,
                            Rect::new(rect.x + 2.0 * s, row_y, 2.5 * sf, line_h - 2.0 * sf),
                            theme.accent,
                        );
                    }
                }
                if in_code {
                    fill_rect(
                        pixmap,
                        Rect::new(x - 1.0 * sf, row_y + 1.0 * sf, cw + 2.0 * sf, line_h - 3.0 * sf),
                        code_bg,
                    );
                }
                let col = if in_code {
                    accent_fg
                } else if strike_line || is_quote {
                    muted_fg
                } else if heading_level == 1 {
                    accent_fg
                } else {
                    fg
                };
                {
                    let mut pm = pixmap.as_mut();
                    draw_styled_char_rgba(
                        &mut pm,
                        font_atlas,
                        fam,
                        if in_code { None } else { custom_fam },
                        bold,
                        italic,
                        ch,
                        x,
                        row_y + ascent,
                        draw_px,
                        col,
                    );
                }
                if strike_line {
                    let sy = row_y + ascent * 0.65;
                    draw_line(
                        pixmap,
                        Point::new(x, sy),
                        Point::new(x + cw, sy),
                        muted_fg,
                        1.0 * sf,
                        None,
                    );
                }
                x += cw;
                i += 1;
            }
            if heading_level == 1 {
                let rule_y = row_y + line_h + 1.0 * sf;
                draw_line(
                    pixmap,
                    Point::new(rect.x, rule_y),
                    Point::new(rect.right(), rule_y),
                    with_alpha(theme.border, 175),
                    1.0 * sf,
                    None,
                );
                row_y += 6.0 * s;
            }
            y = row_y + line_h;
        }
        global_char = line_end + 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_fields(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    page_index: usize,
    page: &PageState,
    proj: PageProjector,
    state: &RenderState<'_>,
    overflowed_fields: &mut Vec<(usize, FieldId)>,
    clip_page_rect: Option<Rect>,
) {
    let theme = state.theme;
    let s = proj.scale();
    let sf = proj.sf;
    let min_font_pt = if state.min_font_size_pt.is_finite() {
        state.min_font_size_pt.clamp(4.0, 24.0)
    } else {
        7.0
    };
    let min_px = (min_font_pt * s).max(1.0);
    // Darken proposal accent slightly on white paper so proposed text stays readable.
    let prop_text_color = mix_rgb(theme.proposal_underline, [10, 20, 40, 255], 0.25);
    let pm_rect = Rect::new(
        -16.0 * sf,
        -16.0 * sf,
        pixmap.width() as f32 + 32.0 * sf,
        pixmap.height() as f32 + 32.0 * sf,
    );

    let primary_note_id = if page.is_dynamic_note {
        page.fields.iter().find(|f| !f.deleted).map(|f| &f.id)
    } else {
        None
    };

    for field in &page.fields {
        if field.deleted || !state.doc.is_layer_visible(field.layer_id) {
            continue;
        }
        if let Some(cr) = clip_page_rect {
            if !inflate_rect(field.rect, 16.0).intersects(&cr) {
                continue;
            }
        }
        let rect = proj.rect(field.rect);
        if rect.w < 1.0 || rect.h < 1.0 {
            continue;
        }
        if clip_page_rect.is_some() && !rect.intersects(&pm_rect) {
            continue;
        }
        let is_focused = state.focused_field == Some(&field.id);
        let proposal = state.doc.proposal_for_field(&field.id);

        // Obsidian-style Live-Preview Markdown rendering for dynamic inter-page note pages!
        if primary_note_id == Some(&field.id) && proposal.is_none() {
            let is_tb_norm = is_focused
                && state.mode == RenderMode::Normal
                && state.extras.text_box_normal;
            let is_live = is_focused
                && (matches!(state.mode, RenderMode::Insert | RenderMode::Visual) || is_tb_norm);
            draw_obsidian_markdown_note(
                pixmap,
                font_atlas,
                field,
                rect,
                s,
                sf,
                theme,
                state.extras.invert_paper,
                is_live,
                is_tb_norm,
                state.insert_cursor_char,
                if is_live { state.insert_selection } else { None },
                if is_live { state.ime_preedit } else { None },
            );
            continue;
        }

        if proposal.is_some() {
            fill_rect(pixmap, rect, theme.proposal_tint);
            let dash = StrokeDash::new(vec![5.0 * sf, 3.0 * sf], 0.0);
            draw_line(
                pixmap,
                Point::new(rect.x, rect.bottom()),
                Point::new(rect.right(), rect.bottom()),
                theme.proposal_underline,
                (1.6 * s).clamp(1.2 * sf, 2.5 * sf),
                dash,
            );
            if is_focused {
                fill_rect(pixmap, rect, theme.field_focus_bg);
                stroke_rect(pixmap, rect, theme.field_focus_border, 2.0 * sf, None);
            }
        } else if is_focused {
            fill_rect(pixmap, rect, theme.field_focus_bg);
            stroke_rect(pixmap, rect, theme.field_focus_border, 2.0 * sf, None);
        } else if !(field.is_handwritten_math_style()
            && field
                .prompt
                .as_deref()
                .is_some_and(|p| p.starts_with("detected_math:")))
        {
            let tint_alpha = if field.field_type == FieldType::DrawingMathBox {
                16
            } else {
                28
            };
            fill_rect(pixmap, rect, with_alpha(theme.accent, tint_alpha));
            stroke_rect(pixmap, rect, with_alpha(theme.accent, 115), 1.0 * sf, None);
        }

        let family = if state.force_default_font {
            FontFamilyHint::Sans
        } else {
            field
                .font_hint
                .as_ref()
                .map(|h| h.family)
                .unwrap_or(FontFamilyHint::Sans)
        };
        let outer_rect = rect;
        let (rect, maybe_plot_rect) = if field.plot.is_some() {
            let (hdr, plt) = crate::render::plot::unified_plot_rects(outer_rect);
            (hdr, Some(plt))
        } else {
            (outer_rect, None)
        };
        let base_pt = field
            .font_hint
            .as_ref()
            .map(|h| h.size_pt)
            .unwrap_or_else(|| (rect.h / s.max(0.01) * 0.65).clamp(8.0, 14.0));
        let is_text_box_normal = is_focused
            && state.mode == RenderMode::Normal
            && state.extras.text_box_normal
            && proposal.is_none();
        let is_focused_edit = is_focused
            && (matches!(state.mode, RenderMode::Insert | RenderMode::Visual) || is_text_box_normal)
            && proposal.is_none();
        // When typing raw LaTeX in a large math box, keep editing text compact & small;
        // when unfocused, `draw_latex_field_rendered` renders the math expression at a larger, readable scale!
        let effective_base_pt = if is_focused_edit && field.has_math_content() {
            base_pt.min(10.5)
        } else {
            base_pt
        };
        let initial_px = (effective_base_pt * s).max(5.0 * sf);
        let pad_x = (2.5 * s).clamp(1.5 * sf, 6.0 * sf);
        let max_text_w = (rect.w - pad_x * 2.0).max(2.0 * sf);
        let inner_h = (rect.h - 4.0 * sf).max(1.0);

        let is_editing_live = is_focused_edit;
        let active_preedit = if is_editing_live {
            state.ime_preedit.filter(|p| !p.is_empty())
        } else {
            None
        };
        let default_ink = if page.is_dynamic_note {
            theme.fg
        } else if state.extras.invert_paper {
            theme.paper_dark_fg()
        } else {
            [20, 24, 32, 255]
        };
        let composed_value: String;
        let (display_value, display_checked, text_color, pre_range) =
            if let Some(prop) = proposal {
                (
                    prop.value.as_str(),
                    prop.checked.unwrap_or(field.checked),
                    prop_text_color,
                    None,
                )
            } else if let Some(pre) = active_preedit {
                let (c, ps, pe) = compose_with_preedit(&field.value, state.insert_cursor_char, Some(pre));
                composed_value = c;
                (
                    composed_value.as_str(),
                    field.checked,
                    default_ink,
                    Some((ps, pe)),
                )
            } else {
                (field.value.as_str(), field.checked, default_ink, None)
            };

        let mut overflowed = false;

        // Rendered LaTeX Math display when NOT actively editing raw LaTeX!
        if field.field_type != FieldType::Checkbox
            && !is_editing_live
            && !display_value.is_empty()
            && field.has_math_content()
        {
            let math_col = if let Some(custom_c) = field.font_hint.as_ref().and_then(|h| h.color) {
                InkColorMode::for_page(page.is_dynamic_note, state.extras.invert_paper, theme)
                    .map_color(custom_c, theme)
            } else {
                text_color
            };
            draw_latex_field_rendered_styled(
                pixmap,
                font_atlas,
                display_value,
                rect,
                pad_x,
                initial_px,
                min_px,
                math_col,
                field.is_handwritten_math_style(),
            );
        } else if field.field_type != FieldType::Checkbox
            && field.has_rich_formatting()
            && proposal.is_none()
            && pre_range.is_none()
        {
            let sel_range = if is_editing_live {
                state.insert_selection
            } else {
                None
            };
            let caret_idx = if is_editing_live {
                Some(state.insert_cursor_char.min(field.value.chars().count()))
            } else {
                None
            };
            let (did_overflow, caret_geom) = draw_rich_field_content(
                pixmap,
                font_atlas,
                field,
                rect,
                pad_x,
                inner_h,
                s,
                sf,
                family,
                effective_base_pt,
                min_px / s.max(0.01),
                default_ink,
                state.extras.invert_paper,
                theme,
                sel_range,
                caret_idx,
            );
            overflowed = did_overflow;
            if let Some((caret_x, baseline_y, ascent)) = caret_geom {
                let y0 = (baseline_y - ascent).max(rect.y);
                let y1 = (baseline_y + 2.0 * sf).min(rect.bottom());
                if is_text_box_normal {
                    let bw = (ascent * 0.58).clamp(5.0 * sf, 10.0 * sf);
                    fill_rect(
                        pixmap,
                        Rect::new(caret_x, y0, bw, (y1 - y0).max(2.0 * sf)),
                        with_alpha(theme.field_focus_border, 150),
                    );
                    stroke_rect(
                        pixmap,
                        Rect::new(caret_x, y0, bw, (y1 - y0).max(2.0 * sf)),
                        theme.field_focus_border,
                        1.0 * sf,
                        None,
                    );
                } else {
                    draw_line(
                        pixmap,
                        Point::new(caret_x, y0),
                        Point::new(caret_x, y1),
                        theme.field_focus_border,
                        1.5 * sf,
                        None,
                    );
                }
            }
        } else {
        match field.field_type {
            FieldType::Checkbox => {
                if display_checked {
                    let p0 = Point::new(rect.x + rect.w * 0.2, rect.y + rect.h * 0.54);
                    let p1 = Point::new(rect.x + rect.w * 0.42, rect.y + rect.h * 0.78);
                    let p2 = Point::new(rect.x + rect.w * 0.82, rect.y + rect.h * 0.22);
                    let sw = (rect.w.min(rect.h) * 0.16).clamp(1.5 * sf, 4.0 * sf);
                    draw_line(pixmap, p0, p1, text_color, sw, None);
                    draw_line(pixmap, p1, p2, text_color, sw, None);
                }
            }
            FieldType::SingleLineText | FieldType::TableCell => {
                let is_multiline_cell = field.field_type == FieldType::TableCell
                    && (display_value.contains('\n')
                        || measure_text_width(font_atlas, family, display_value, initial_px)
                            > max_text_w
                            && rect.h >= initial_px * 1.9);
                if is_multiline_cell {
                    let (fitted_px, did_overflow) = fit_wrapped_field_text(
                        font_atlas,
                        family,
                        display_value,
                        max_text_w,
                        inner_h,
                        initial_px,
                        min_px,
                        s,
                    );
                    overflowed = did_overflow;
                    if is_editing_live && pre_range.is_none() {
                        if let Some((sel_lo, sel_hi)) = state.insert_selection {
                            draw_wrapped_selection_highlight(
                                pixmap,
                                font_atlas,
                                family,
                                display_value,
                                sel_lo,
                                sel_hi,
                                rect,
                                pad_x,
                                inner_h,
                                fitted_px,
                                with_alpha(theme.accent, 142),
                                sf,
                            );
                        }
                    }
                    draw_wrapped_field_text_clipped(
                        pixmap,
                        font_atlas,
                        family,
                        display_value,
                        rect,
                        pad_x,
                        inner_h,
                        fitted_px,
                        text_color,
                        sf,
                    );
                    if is_editing_live {
                        let (ascent, _desc, line_h) = font_atlas.line_metrics(family, fitted_px);
                        let top_y = rect.y + 2.0 * sf;
                        let max_bottom = top_y + inner_h;
                        if let Some((ps, pe)) = pre_range {
                            draw_preedit_underline_wrapped(
                                pixmap,
                                font_atlas,
                                family,
                                display_value,
                                ps,
                                pe,
                                fitted_px,
                                rect.x + pad_x,
                                max_text_w,
                                top_y + ascent,
                                line_h,
                                max_bottom,
                                theme.accent,
                                1.6 * sf,
                            );
                        }
                        let caret_chars = pre_range
                            .map(|(_, pe)| pe)
                            .unwrap_or_else(|| state.insert_cursor_char.min(display_value.chars().count()));
                        let prefix: String = display_value.chars().take(caret_chars).collect();
                        let wrapped =
                            wrap_lines(font_atlas.font(family), &prefix, fitted_px, max_text_w);
                        let row = wrapped.len().saturating_sub(1);
                        let last = wrapped.last().map(String::as_str).unwrap_or("");
                        let caret_x = (rect.x
                            + pad_x
                            + measure_text_width(font_atlas, family, last, fitted_px))
                        .min((rect.right() - pad_x).max(rect.x + pad_x));
                        let baseline_y =
                            (top_y + ascent + row as f32 * line_h).min(rect.bottom() - sf);
                        let cy0 = (baseline_y - ascent).max(rect.y);
                        let cy1 = (baseline_y + 2.0 * sf).min(rect.bottom());
                        if is_text_box_normal {
                            let bw = (ascent * 0.58).clamp(5.0 * sf, 10.0 * sf);
                            fill_rect(
                                pixmap,
                                Rect::new(caret_x, cy0, bw, (cy1 - cy0).max(2.0 * sf)),
                                with_alpha(theme.field_focus_border, 150),
                            );
                        } else {
                            draw_line(
                                pixmap,
                                Point::new(caret_x, cy0),
                                Point::new(caret_x, cy1),
                                theme.field_focus_border,
                                1.5 * sf,
                                None,
                            );
                        }
                    }
                } else {
                    let fitted = fit_font_size(
                        font_atlas.font(family),
                        display_value,
                        max_text_w,
                        initial_px,
                        min_px,
                    );
                    let full_w = measure_text_width(font_atlas, family, display_value, fitted);
                    overflowed = !display_value.is_empty() && full_w > max_text_w + 0.5 * sf;
                    let visible_text = if overflowed {
                        truncate_text_to_width(font_atlas, family, display_value, fitted, max_text_w)
                    } else {
                        display_value
                    };
                    let (ascent, _descent, _lh) = font_atlas.line_metrics(family, fitted);
                    let baseline_y = rect.bottom() - ((rect.h - ascent) * 0.42).max(1.5 * sf);
                    if is_editing_live && pre_range.is_none() {
                        if let Some((sel_lo, sel_hi)) = state.insert_selection {
                            let vchars = visible_text.chars().count();
                            let lo = sel_lo.min(vchars);
                            let hi = sel_hi.min(vchars);
                            if hi > lo {
                                let p_lo: String = visible_text.chars().take(lo).collect();
                                let p_hi: String = visible_text.chars().take(hi).collect();
                                let max_x = (rect.right() - pad_x).max(rect.x + pad_x);
                                let sx0 = (rect.x + pad_x + measure_text_width(font_atlas, family, &p_lo, fitted)).min(max_x);
                                let sx1 = (rect.x + pad_x + measure_text_width(font_atlas, family, &p_hi, fitted)).min(max_x);
                                if sx1 > sx0 + 0.5 {
                                    let sy0 = (baseline_y - ascent).max(rect.y + 1.0);
                                    let sy1 = (baseline_y + 2.5 * sf).min(rect.bottom() - 1.0);
                                    fill_rect(
                                        pixmap,
                                        Rect::new(sx0, sy0, sx1 - sx0, (sy1 - sy0).max(2.0)),
                                        with_alpha(theme.accent, 142),
                                    );
                                }
                            }
                        }
                    }
                    if !visible_text.is_empty() {
                        let mut pm = pixmap.as_mut();
                        draw_text_rgba(
                            &mut pm,
                            font_atlas,
                            family,
                            visible_text,
                            rect.x + pad_x,
                            baseline_y,
                            fitted,
                            text_color,
                        );
                    }
                    if is_editing_live {
                        let max_caret_x = (rect.right() - pad_x).max(rect.x + pad_x);
                        if let Some((ps, pe)) = pre_range {
                            let pre_before: String = display_value.chars().take(ps).collect();
                            let pre_end_str: String = display_value.chars().take(pe).collect();
                            let ux0 = (rect.x
                                + pad_x
                                + measure_text_width(font_atlas, family, &pre_before, fitted))
                            .min(max_caret_x);
                            let ux1 = (rect.x
                                + pad_x
                                + measure_text_width(font_atlas, family, &pre_end_str, fitted))
                            .min(max_caret_x);
                            if ux1 > ux0 + 0.5 {
                                let uy = (baseline_y + 1.5 * sf).min(rect.bottom() - 0.5 * sf);
                                draw_line(
                                    pixmap,
                                    Point::new(ux0, uy),
                                    Point::new(ux1, uy),
                                    theme.accent,
                                    1.6 * sf,
                                    None,
                                );
                            }
                            draw_line(
                                pixmap,
                                Point::new(ux1, (baseline_y - ascent).max(rect.y)),
                                Point::new(ux1, (baseline_y + 2.0 * sf).min(rect.bottom())),
                                theme.field_focus_border,
                                1.5 * sf,
                                None,
                            );
                        } else {
                            let char_count =
                                state.insert_cursor_char.min(field.value.chars().count());
                            let prefix: String = field.value.chars().take(char_count).collect();
                            let caret_x = (rect.x
                                + pad_x
                                + measure_text_width(font_atlas, family, &prefix, fitted))
                            .min(max_caret_x);
                            let cy0 = (baseline_y - ascent).max(rect.y);
                            let cy1 = (baseline_y + 2.0 * sf).min(rect.bottom());
                            if is_text_box_normal {
                                let bw = (ascent * 0.58).clamp(5.0 * sf, 10.0 * sf);
                                fill_rect(
                                    pixmap,
                                    Rect::new(caret_x, cy0, bw, (cy1 - cy0).max(2.0 * sf)),
                                    with_alpha(theme.field_focus_border, 150),
                                );
                            } else {
                                draw_line(
                                    pixmap,
                                    Point::new(caret_x, cy0),
                                    Point::new(caret_x, cy1),
                                    theme.field_focus_border,
                                    1.5 * sf,
                                    None,
                                );
                            }
                        }
                    }
                }
            }
            FieldType::MultiLineText | FieldType::DrawingMathBox => {
                let (fitted_px, did_overflow) = fit_wrapped_field_text(
                    font_atlas,
                    family,
                    display_value,
                    max_text_w,
                    inner_h,
                    initial_px,
                    min_px,
                    s,
                );
                overflowed = did_overflow;
                if is_editing_live && pre_range.is_none() {
                    if let Some((sel_lo, sel_hi)) = state.insert_selection {
                        draw_wrapped_selection_highlight(
                            pixmap,
                            font_atlas,
                            family,
                            display_value,
                            sel_lo,
                            sel_hi,
                            rect,
                            pad_x,
                            inner_h,
                            fitted_px,
                            with_alpha(theme.accent, 142),
                            sf,
                        );
                    }
                }
                draw_wrapped_field_text_clipped(
                    pixmap,
                    font_atlas,
                    family,
                    display_value,
                    rect,
                    pad_x,
                    inner_h,
                    fitted_px,
                    text_color,
                    sf,
                );
                if is_editing_live {
                    let (ascent, _desc, line_h) = font_atlas.line_metrics(family, fitted_px);
                    let top_y = rect.y + 2.0 * sf;
                    let max_bottom = top_y + inner_h;
                    if let Some((ps, pe)) = pre_range {
                        draw_preedit_underline_wrapped(
                            pixmap,
                            font_atlas,
                            family,
                            display_value,
                            ps,
                            pe,
                            fitted_px,
                            rect.x + pad_x,
                            max_text_w,
                            top_y + ascent,
                            line_h,
                            max_bottom,
                            theme.accent,
                            1.6 * sf,
                        );
                    }
                    let char_count = pre_range
                        .map(|(_, pe)| pe)
                        .unwrap_or_else(|| state.insert_cursor_char.min(field.value.chars().count()));
                    let prefix: String = display_value.chars().take(char_count).collect();
                    let wrapped =
                        wrap_lines(font_atlas.font(family), &prefix, fitted_px, max_text_w);
                    let row = wrapped.len().saturating_sub(1);
                    let last = wrapped.last().map(String::as_str).unwrap_or("");
                    let caret_x = (rect.x
                        + pad_x
                        + measure_text_width(font_atlas, family, last, fitted_px))
                    .min((rect.right() - pad_x).max(rect.x + pad_x));
                    let baseline_y =
                        (rect.y + 2.5 * sf + ascent + row as f32 * line_h).min(rect.bottom() - sf);
                    let cy0 = (baseline_y - ascent).max(rect.y);
                    let cy1 = (baseline_y + 2.0 * sf).min(rect.bottom());
                    if is_text_box_normal {
                        let bw = (ascent * 0.58).clamp(5.0 * sf, 10.0 * sf);
                        fill_rect(
                            pixmap,
                            Rect::new(caret_x, cy0, bw, (cy1 - cy0).max(2.0 * sf)),
                            with_alpha(theme.field_focus_border, 150),
                        );
                    } else {
                        draw_line(
                            pixmap,
                            Point::new(caret_x, cy0),
                            Point::new(caret_x, cy1),
                            theme.field_focus_border,
                            1.5 * sf,
                            None,
                        );
                    }
                }
            }
        }
        }

        // Embedded 2D vector plot rendered directly below the LaTeX equation header as ONE unified
        // object (updates live even while editing the LaTeX equation in Insert mode!).
        if let (Some(plot_spec), Some(plot_rect)) = (field.plot.as_ref(), maybe_plot_rect) {
            let dark_plot = state.extras.invert_paper || (page.is_dynamic_note && theme.is_dark());
            crate::render::plot::draw_math_plot_2d(
                pixmap,
                font_atlas,
                display_value,
                plot_spec,
                plot_rect,
                s,
                sf,
                dark_plot,
                theme,
            );
            // Re-stroke crisp 0px outer frame around the entire unified equation+plot box
            if is_focused {
                stroke_rect(pixmap, outer_rect, theme.field_focus_border, 2.0 * sf, None);
            } else {
                stroke_rect(
                    pixmap,
                    outer_rect,
                    with_alpha(theme.accent, 130),
                    1.0 * sf,
                    None,
                );
            }
        }

        if field.field_type != FieldType::Checkbox
            && !display_value.is_empty()
            && !field.has_math_content()
            && state.extras.check_language != CheckLanguage::Off
        {
            draw_field_grammar_underlines(
                pixmap,
                font_atlas,
                family,
                display_value,
                rect,
                pad_x,
                initial_px.min(rect.h * 0.72),
                state.extras.check_language,
                sf,
            );
        }

        if overflowed && maybe_plot_rect.is_none() {
            overflowed_fields.push((page_index, field.id.clone()));
            draw_overflow_indicator(pixmap, outer_rect, theme, sf);
        }

        // Crisp 0px Mango-rice interactive handles on the focused non-Checkbox text field:
        // top-middle move grip tab, top-right delete (`x`) button, and top-left + bottom-right corner resize boxes!
        if is_focused && field.field_type != FieldType::Checkbox {
            let (move_tab_p, del_btn_p, rsz_tl_p, rsz_br_p) =
                crate::model::field_control_rects_full(field.rect, state.zoom);
            let move_r = proj.rect(move_tab_p);
            let del_r = proj.rect(del_btn_p);
            let rsz_tl_r = proj.rect(rsz_tl_p);
            let rsz_br_r = proj.rect(rsz_br_p);

            // Top-middle move grip tab (6 subtle crisp pixel-aligned grip dots)
            fill_rect(pixmap, move_r, theme.window_bg);
            stroke_rect(pixmap, move_r, theme.field_focus_border, 1.0 * sf, None);
            let dot_s = (2.0 * sf).round().max(2.0);
            for row in 0..2 {
                for col in 0..3 {
                    let dx = (move_r.x + (5.0 + col as f32 * 5.5) * sf).round();
                    let dy = (move_r.y + (3.5 + row as f32 * 4.0) * sf).round();
                    fill_rect(pixmap, Rect::new(dx, dy, dot_s, dot_s), theme.fg_muted);
                }
            }

            // Top-right delete (`x`) button
            fill_rect(pixmap, del_r, theme.window_bg);
            stroke_rect(pixmap, del_r, theme.field_focus_border, 1.0 * sf, None);
            let cx = del_r.x + del_r.w * 0.5;
            let cy = del_r.y + del_r.h * 0.5;
            let xr = (del_r.w.min(del_r.h) * 0.28).max(2.2 * sf);
            draw_sharp_line(
                pixmap,
                Point::new(cx - xr, cy - xr),
                Point::new(cx + xr, cy + xr),
                theme.fg,
                1.25 * sf,
            );
            draw_sharp_line(
                pixmap,
                Point::new(cx + xr, cy - xr),
                Point::new(cx - xr, cy + xr),
                theme.fg,
                1.25 * sf,
            );

            // Top-left corner resize handle
            fill_rect(pixmap, rsz_tl_r, theme.field_focus_border);
            stroke_rect(pixmap, rsz_tl_r, theme.window_bg, 0.9 * sf, None);

            // Bottom-right corner resize handle
            fill_rect(pixmap, rsz_br_r, theme.field_focus_border);
            stroke_rect(pixmap, rsz_br_r, theme.window_bg, 0.9 * sf, None);
        }
    }
}

fn compose_with_preedit(
    value: &str,
    cursor_char: usize,
    preedit: Option<&str>,
) -> (String, usize, usize) {
    let clamped = cursor_char.min(value.chars().count());
    let Some(pre) = preedit.filter(|p| !p.is_empty()) else {
        return (value.to_string(), clamped, clamped);
    };
    let mut out = String::with_capacity(value.len() + pre.len());
    for (i, ch) in value.chars().enumerate() {
        if i == clamped {
            out.push_str(pre);
        }
        out.push(ch);
    }
    if clamped >= value.chars().count() {
        out.push_str(pre);
    }
    let pre_chars = pre.chars().count();
    (out, clamped, clamped + pre_chars)
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped_selection_highlight(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &str,
    sel_start: usize,
    sel_end: usize,
    rect: Rect,
    pad_x: f32,
    inner_h: f32,
    font_px: f32,
    color: [u8; 4],
    sf: f32,
) {
    if sel_end <= sel_start || text.is_empty() {
        return;
    }
    let font = font_atlas.font(family);
    let max_w = (rect.w - pad_x * 2.0).max(2.0 * sf);
    let (ascent, _desc, line_h) = font_atlas.line_metrics(family, font_px);
    let top_y = rect.y + 2.0 * sf;
    let max_bottom = top_y + inner_h;
    let origin_x = rect.x + pad_x;
    let right_limit = origin_x + max_w;

    let full_lines = wrap_lines(font, text, font_px, max_w);
    let before: String = text.chars().take(sel_start).collect();
    let upto_end: String = text.chars().take(sel_end).collect();
    let start_lines = wrap_lines(font, &before, font_px, max_w);
    let end_lines = wrap_lines(font, &upto_end, font_px, max_w);

    let row_start = start_lines.len().saturating_sub(1);
    let row_end = end_lines.len().saturating_sub(1);
    let x_start = origin_x
        + measure_text_width(
            font_atlas,
            family,
            start_lines.last().map(String::as_str).unwrap_or(""),
            font_px,
        );
    let x_end = origin_x
        + measure_text_width(
            font_atlas,
            family,
            end_lines.last().map(String::as_str).unwrap_or(""),
            font_px,
        );

    for row in row_start..=row_end {
        let baseline_y = top_y + ascent + row as f32 * line_h;
        if row > 0 && baseline_y > max_bottom + 2.0 {
            break;
        }
        let lx0 = if row == row_start { x_start } else { origin_x };
        let lx1 = if row == row_end {
            x_end
        } else {
            let line_txt = full_lines.get(row).map(String::as_str).unwrap_or("");
            origin_x + measure_text_width(font_atlas, family, line_txt, font_px)
        };
        let cx0 = lx0.min(right_limit);
        let cx1 = lx1.min(right_limit);
        if cx1 > cx0 + 0.5 {
            let sy0 = (baseline_y - ascent).max(rect.y + 1.0);
            let sy1 = (baseline_y + 2.0 * sf).min(rect.bottom() - 1.0);
            fill_rect(
                pixmap,
                Rect::new(cx0, sy0, cx1 - cx0, (sy1 - sy0).max(2.0)),
                color,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_quick_action_bar(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    anchor: Rect,
    actions: &[QuickActionKind],
    cursor_screen_pos: Option<Point>,
    highlighter_color: [u8; 4],
    state: &RenderState<'_>,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let (panel_l, hits) = quick_action_bar_hit_rects(logical_w, logical_h, anchor, actions)?;
    let panel = scale_rect(panel_l, sf);
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 246));
    stroke_rect(pixmap, panel, theme.accent, 1.3 * sf, None);

    let px = 9.8 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, px);

    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        let hovered = cursor_screen_pos.is_some_and(|cp| hit.rect.contains_point(cp));
        if let QuickActionKind::TextColor(idx) = hit.action {
            let raw_col = state
                .palette_colors
                .get(idx)
                .copied()
                .unwrap_or([255, 255, 255, 255]);
            let disp_col = if state.extras.invert_paper {
                invert_ink_color_for_dark_theme(raw_col, theme)
            } else {
                raw_col
            };
            let active = idx == state.active_color_idx;
            fill_rect(
                pixmap,
                br,
                [disp_col[0], disp_col[1], disp_col[2], 255],
            );
            if hovered || active {
                stroke_rect(pixmap, br, theme.accent, 1.5 * sf, None);
            } else {
                stroke_rect(pixmap, br, with_alpha(theme.border, 200), 0.8 * sf, None);
            }
            continue;
        }
        let is_ai = matches!(
            hit.action,
            QuickActionKind::AskAi
                | QuickActionKind::Calculate
                | QuickActionKind::Solve
                | QuickActionKind::Plot
        );
        let is_active_fmt = match hit.action {
            QuickActionKind::FormatBold => state.extras.active_text_bold,
            QuickActionKind::FormatItalic => state.extras.active_text_italic,
            QuickActionKind::FormatUnderline => state.extras.active_text_underline,
            QuickActionKind::FormatStrike => state.extras.active_text_strikethrough,
            QuickActionKind::FontDropdown => state.extras.font_dropdown_open,
            QuickActionKind::ImageCropToggle => state.extras.image_crop_mode,
            _ => false,
        };
        let is_danger = hit.action == QuickActionKind::ImageDelete;
        if hovered || is_active_fmt {
            fill_rect(pixmap, br, if is_danger { theme.error } else { theme.accent });
        } else if is_danger {
            fill_rect(pixmap, br, with_alpha(theme.error, 36));
            stroke_rect(pixmap, br, with_alpha(theme.error, 180), 0.9 * sf, None);
        } else if is_ai {
            fill_rect(pixmap, br, with_alpha(theme.accent, 42));
            stroke_rect(pixmap, br, with_alpha(theme.accent, 180), 0.9 * sf, None);
        } else {
            fill_rect(pixmap, br, with_alpha(theme.surface, 220));
            stroke_rect(pixmap, br, with_alpha(theme.border, 175), 0.8 * sf, None);
        }
        let fg = if hovered || is_active_fmt {
            contrast_text(if is_danger { theme.error } else { theme.accent })
        } else if is_danger {
            theme.error
        } else if is_ai {
            theme.accent
        } else {
            theme.fg
        };

        let dyn_lbl;
        let lbl: &str = if hit.action == QuickActionKind::FontDropdown {
            let short = truncate_text_to_width(
                font_atlas,
                FontFamilyHint::Sans,
                state.extras.active_text_family,
                px,
                (br.w - 16.0 * sf).max(14.0 * sf),
            );
            dyn_lbl = format!("{short} v");
            &dyn_lbl
        } else if hit.action == QuickActionKind::ImageOpacityLabel {
            dyn_lbl = format!("{}%", state.extras.selected_image_opacity_pct);
            &dyn_lbl
        } else {
            hit.action.label()
        };
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
        if hit.action == QuickActionKind::Highlight {
            // Tiny crisp swatch of the user's last-selected highlighter color right next to "Highlight"
            let sw = 6.0 * sf;
            let sh = 10.0 * sf;
            let gap = 4.0 * sf;
            let total_w = sw + gap + tw;
            let x0 = br.x + (br.w - total_w) * 0.5;
            fill_rect(
                pixmap,
                Rect::new(x0, br.y + (br.h - sh) * 0.5, sw, sh),
                [highlighter_color[0], highlighter_color[1], highlighter_color[2], 255],
            );
            stroke_rect(
                pixmap,
                Rect::new(x0, br.y + (br.h - sh) * 0.5, sw, sh),
                with_alpha(theme.border, 200),
                0.7 * sf,
                None,
            );
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Sans,
                lbl,
                x0 + sw + gap,
                br.y + (br.h + asc) * 0.5 - sf,
                px,
                fg,
            );
        } else {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Sans,
                lbl,
                br.x + (br.w - tw) * 0.5,
                br.y + (br.h + asc) * 0.5 - sf,
                px,
                fg,
            );
        }
    }

    Some(rect_to_damage(panel, 4.0 * sf, phys_w, phys_h))
}

#[allow(clippy::too_many_arguments)]
fn draw_preedit_underline_wrapped(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    composed_text: &str,
    pre_start: usize,
    pre_end: usize,
    font_px: f32,
    origin_x: f32,
    max_w: f32,
    first_baseline_y: f32,
    line_h: f32,
    max_bottom_y: f32,
    color: [u8; 4],
    stroke_w: f32,
) {
    if pre_end <= pre_start || composed_text.is_empty() {
        return;
    }
    let font = font_atlas.font(family);
    let full_lines = wrap_lines(font, composed_text, font_px, max_w);
    let before: String = composed_text.chars().take(pre_start).collect();
    let upto_end: String = composed_text.chars().take(pre_end).collect();
    let start_lines = wrap_lines(font, &before, font_px, max_w);
    let end_lines = wrap_lines(font, &upto_end, font_px, max_w);

    let row_start = start_lines.len().saturating_sub(1);
    let row_end = end_lines.len().saturating_sub(1);
    let x_start = origin_x
        + measure_text_width(
            font_atlas,
            family,
            start_lines.last().map(String::as_str).unwrap_or(""),
            font_px,
        );
    let x_end = origin_x
        + measure_text_width(
            font_atlas,
            family,
            end_lines.last().map(String::as_str).unwrap_or(""),
            font_px,
        );

    let right_limit = origin_x + max_w;
    for row in row_start..=row_end {
        let baseline_y = first_baseline_y + row as f32 * line_h;
        if row > 0 && baseline_y > max_bottom_y + 2.0 {
            break;
        }
        let uy = (baseline_y + 1.8).min(max_bottom_y);
        let (lx0, lx1) = if row_start == row_end {
            (x_start.min(right_limit), x_end.min(right_limit))
        } else if row == row_start {
            let line_w = full_lines
                .get(row)
                .map(|l| measure_text_width(font_atlas, family, l, font_px))
                .unwrap_or(0.0);
            (x_start.min(right_limit), (origin_x + line_w).min(right_limit))
        } else if row == row_end {
            (origin_x, x_end.min(right_limit))
        } else {
            let line_w = full_lines
                .get(row)
                .map(|l| measure_text_width(font_atlas, family, l, font_px))
                .unwrap_or(0.0);
            (origin_x, (origin_x + line_w).min(right_limit))
        };
        if lx1 > lx0 + 0.5 {
            draw_line(
                pixmap,
                Point::new(lx0, uy),
                Point::new(lx1, uy),
                color,
                stroke_w,
                None,
            );
        }
    }
}

fn truncate_text_to_width<'a>(
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &'a str,
    font_px: f32,
    max_w: f32,
) -> &'a str {
    if text.is_empty() || max_w <= 1.0 {
        return "";
    }
    let font = font_atlas.font(family);
    let mut width = 0.0_f32;
    let mut last_end = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_w = match font {
            Some(f) => f.metrics(ch, font_px.max(1.0)).advance_width,
            None => 6.0 * (font_px.max(1.0) / 7.0).max(1.0),
        };
        if width + ch_w > max_w {
            break;
        }
        width += ch_w;
        last_end = idx + ch.len_utf8();
    }
    &text[..last_end]
}

#[allow(clippy::too_many_arguments)]
pub fn draw_rich_field_content(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    field: &FillableField,
    rect: Rect,
    pad_x: f32,
    inner_h: f32,
    scale_px: f32,
    sf: f32,
    default_family: FontFamilyHint,
    default_size_pt: f32,
    min_size_pt: f32,
    default_ink: [u8; 4],
    invert_paper: bool,
    theme: &Theme,
    sel_range: Option<(usize, usize)>,
    caret_idx: Option<usize>,
) -> (bool, Option<(f32, f32, f32)>) {
    let text = field.value.as_str();
    let max_w = (rect.w - pad_x * 2.0).max(2.0 * sf);
    let top_y = rect.y + 2.0 * sf;
    let max_bottom = top_y + inner_h;

    if text.is_empty() {
        let base_st = field.style_at_char_ref(0, default_family, default_size_pt, default_ink);
        let px = (base_st.size_pt * scale_px).max(5.0 * sf);
        let (asc, _d, _lh) = font_atlas.styled_line_metrics(
            base_st.family,
            base_st.custom_family,
            base_st.bold,
            base_st.italic,
            px,
        );
        let caret = caret_idx.map(|_| (rect.x + pad_x, (top_y + asc).min(rect.bottom() - sf), asc));
        return (false, caret);
    }

    #[derive(Clone, Copy)]
    struct RichCell {
        char_idx: usize,
        ch: char,
        width: f32,
        size_px: f32,
        ascent: f32,
        descent: f32,
        line_h: f32,
    }

    let chars: Vec<char> = text.chars().collect();
    let base_styles: Vec<crate::model::field::ResolvedCharStyleRef<'_>> = (0..chars.len())
        .map(|i| field.style_at_char_ref(i, default_family, default_size_pt, default_ink))
        .collect();

    let build_lines = |shrink_ratio: f32| -> Vec<(Vec<RichCell>, f32, f32, f32)> {
        let mut lines: Vec<(Vec<RichCell>, f32, f32, f32)> = Vec::new();
        let mut cur_cells: Vec<RichCell> = Vec::new();
        let mut cur_w = 0.0_f32;

        let flush_line = |cells: &mut Vec<RichCell>,
                          out: &mut Vec<(Vec<RichCell>, f32, f32, f32)>| {
            let mut max_asc = 6.0 * sf;
            let mut max_desc = 2.0 * sf;
            let mut max_lh = 10.0 * sf;
            for c in cells.iter() {
                max_asc = max_asc.max(c.ascent);
                max_desc = max_desc.max(c.descent);
                max_lh = max_lh.max(c.line_h);
            }
            out.push((std::mem::take(cells), max_asc, max_desc, max_lh));
        };

        let mut i = 0usize;
        while i < chars.len() {
            if chars[i] == '\n' {
                let st = base_styles[i];
                let px = (st.size_pt * shrink_ratio).max(min_size_pt) * scale_px;
                let (asc, desc, lh) = font_atlas.styled_line_metrics(
                    st.family,
                    st.custom_family,
                    st.bold,
                    st.italic,
                    px,
                );
                if cur_cells.is_empty() {
                    lines.push((Vec::new(), asc, desc, lh));
                } else {
                    flush_line(&mut cur_cells, &mut lines);
                }
                cur_w = 0.0;
                i += 1;
                continue;
            }
            let is_ws = chars[i] == ' ' || chars[i] == '\t';
            let start = i;
            while i < chars.len()
                && chars[i] != '\n'
                && (chars[i] == ' ' || chars[i] == '\t') == is_ws
            {
                i += 1;
            }
            let mut tok_cells = Vec::with_capacity(i - start);
            let mut tok_w = 0.0_f32;
            for ci in start..i {
                let st = base_styles[ci];
                let pt = (st.size_pt * shrink_ratio).max(min_size_pt);
                let px = (pt * scale_px).max(4.0);
                let (asc, desc, lh) = font_atlas.styled_line_metrics(
                    st.family,
                    st.custom_family,
                    st.bold,
                    st.italic,
                    px,
                );
                let w = measure_styled_char_width(
                    font_atlas,
                    st.family,
                    st.custom_family,
                    st.bold,
                    st.italic,
                    chars[ci],
                    px,
                );
                tok_w += w;
                tok_cells.push(RichCell {
                    char_idx: ci,
                    ch: chars[ci],
                    width: w,
                    size_px: px,
                    ascent: asc,
                    descent: desc,
                    line_h: lh,
                });
            }
            let allow_wrap = field.field_type != FieldType::SingleLineText;
            if !allow_wrap || cur_w + tok_w <= max_w {
                cur_cells.extend(tok_cells);
                cur_w += tok_w;
            } else if is_ws {
                if !cur_cells.is_empty() {
                    flush_line(&mut cur_cells, &mut lines);
                    cur_w = 0.0;
                }
            } else {
                if !cur_cells.is_empty() {
                    flush_line(&mut cur_cells, &mut lines);
                    cur_w = 0.0;
                }
                if tok_w <= max_w {
                    cur_cells.extend(tok_cells);
                    cur_w = tok_w;
                } else {
                    for cell in tok_cells {
                        if !cur_cells.is_empty() && cur_w + cell.width > max_w {
                            flush_line(&mut cur_cells, &mut lines);
                            cur_w = 0.0;
                        }
                        cur_w += cell.width;
                        cur_cells.push(cell);
                    }
                }
            }
        }
        if !cur_cells.is_empty() || chars.last() == Some(&'\n') || lines.is_empty() {
            if cur_cells.is_empty() {
                let st = *base_styles.last().unwrap();
                let px = (st.size_pt * shrink_ratio).max(min_size_pt) * scale_px;
                let (asc, desc, lh) = font_atlas.styled_line_metrics(
                    st.family,
                    st.custom_family,
                    st.bold,
                    st.italic,
                    px,
                );
                lines.push((Vec::new(), asc, desc, lh));
            } else {
                flush_line(&mut cur_cells, &mut lines);
            }
        }
        lines
    };

    let mut shrink = 1.0_f32;
    let mut lines = build_lines(shrink);
    if field.field_type == FieldType::SingleLineText {
        let line_w: f32 = lines
            .first()
            .map(|(cells, ..)| cells.iter().map(|c| c.width).sum())
            .unwrap_or(0.0);
        if line_w > max_w && line_w > 1.0 {
            let min_ratio = (min_size_pt / default_size_pt.max(1.0)).clamp(0.25, 1.0);
            shrink = (max_w / line_w).clamp(min_ratio, 1.0);
            lines = build_lines(shrink);
        }
    } else if lines.iter().map(|(_, _, _, lh)| *lh).sum::<f32>() > inner_h {
        let min_ratio = (min_size_pt / default_size_pt.max(1.0)).clamp(0.25, 1.0);
        let min_lines = build_lines(min_ratio);
        if min_lines.iter().map(|(_, _, _, lh)| *lh).sum::<f32>() > inner_h {
            lines = min_lines;
        } else {
            let mut lo = min_ratio;
            let mut hi = 1.0_f32;
            let mut best = min_lines;
            for _ in 0..5 {
                let mid = 0.5 * (lo + hi);
                let cand = build_lines(mid);
                if cand.iter().map(|(_, _, _, lh)| *lh).sum::<f32>() <= inner_h {
                    best = cand;
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            lines = best;
        }
    }

    let total_h: f32 = lines.iter().map(|(_, _, _, lh)| *lh).sum();
    let overflowed = if field.field_type == FieldType::SingleLineText {
        let line_w: f32 = lines
            .first()
            .map(|(cells, ..)| cells.iter().map(|c| c.width).sum())
            .unwrap_or(0.0);
        line_w > max_w + 0.5 * sf
    } else {
        total_h > inner_h + 0.5
    };

    let mut caret_pos: Option<(f32, f32, f32)> = None;
    let sel_color = with_alpha(theme.accent, 142);
    let origin_x = rect.x + pad_x;
    let right_limit = origin_x + max_w;

    let mut y_cursor = top_y;
    for (row, (cells, line_asc, line_desc, line_h)) in lines.iter().enumerate() {
        let baseline_y = if field.field_type == FieldType::SingleLineText && lines.len() == 1 {
            rect.bottom() - ((rect.h - *line_asc) * 0.42).max(1.5 * sf)
        } else {
            y_cursor + *line_asc
        };
        if row > 0 && baseline_y + *line_desc > max_bottom + 0.5 * sf {
            break;
        }
        if baseline_y - *line_asc >= rect.bottom() {
            break;
        }

        // 1. Draw crisp selection highlight rectangles behind selected characters
        if let Some((sel_lo, sel_hi)) = sel_range {
            if sel_hi > sel_lo {
                let mut pen_x = origin_x;
                let mut run_x0: Option<f32> = None;
                let mut run_x1 = origin_x;
                for c in cells {
                    if pen_x >= right_limit {
                        break;
                    }
                    let nx = (pen_x + c.width).min(right_limit);
                    if c.char_idx >= sel_lo && c.char_idx < sel_hi {
                        if run_x0.is_none() {
                            run_x0 = Some(pen_x);
                        }
                        run_x1 = nx;
                    } else if let Some(x0) = run_x0.take() {
                        let sy0 = (baseline_y - *line_asc).max(rect.y + 1.0);
                        let sy1 = (baseline_y + 2.5 * sf).min(rect.bottom() - 1.0);
                        fill_rect(
                            pixmap,
                            Rect::new(x0, sy0, (run_x1 - x0).max(1.0), (sy1 - sy0).max(2.0)),
                            sel_color,
                        );
                    }
                    pen_x += c.width;
                }
                if let Some(x0) = run_x0 {
                    let sy0 = (baseline_y - *line_asc).max(rect.y + 1.0);
                    let sy1 = (baseline_y + 2.5 * sf).min(rect.bottom() - 1.0);
                    fill_rect(
                        pixmap,
                        Rect::new(x0, sy0, (run_x1 - x0).max(1.0), (sy1 - sy0).max(2.0)),
                        sel_color,
                    );
                }
            }
        }

        // 2. Draw glyphs + underline + strikethrough + track caret
        let mut pen_x = origin_x;
        for c in cells {
            if let Some(ci) = caret_idx {
                if ci == c.char_idx && caret_pos.is_none() {
                    caret_pos = Some((pen_x.min(right_limit), baseline_y, *line_asc));
                }
            }
            if pen_x >= right_limit {
                break;
            }
            let st = base_styles[c.char_idx];
            let glyph_col = if invert_paper && st.color != default_ink {
                invert_ink_color_for_dark_theme(st.color, theme)
            } else {
                st.color
            };
            {
                let mut pm = pixmap.as_mut();
                draw_styled_char_rgba(
                    &mut pm,
                    font_atlas,
                    st.family,
                    st.custom_family,
                    st.bold,
                    st.italic,
                    c.ch,
                    pen_x,
                    baseline_y,
                    c.size_px,
                    glyph_col,
                );
            }
            let seg_x1 = (pen_x + c.width).min(right_limit);
            let dec_w = (c.size_px * 0.07).clamp(0.9 * sf, 2.5 * sf);
            if st.underline {
                let uy = (baseline_y + (c.size_px * 0.14).max(1.2 * sf)).min(rect.bottom() - 0.5);
                draw_line(
                    pixmap,
                    Point::new(pen_x, uy),
                    Point::new(seg_x1, uy),
                    glyph_col,
                    dec_w,
                    None,
                );
            }
            if st.strikethrough {
                let sy = (baseline_y - c.ascent * 0.34).max(rect.y + 0.5);
                draw_line(
                    pixmap,
                    Point::new(pen_x, sy),
                    Point::new(seg_x1, sy),
                    glyph_col,
                    dec_w,
                    None,
                );
            }
            pen_x += c.width;
        }
        if let Some(ci) = caret_idx {
            if caret_pos.is_none() {
                if let Some(last_c) = cells.last() {
                    if ci == last_c.char_idx + 1 {
                        caret_pos = Some((pen_x.min(right_limit), baseline_y, *line_asc));
                    }
                } else if row + 1 == lines.len() {
                    caret_pos = Some((origin_x, baseline_y, *line_asc));
                }
            }
        }
        y_cursor += *line_h;
    }

    if let Some(_ci) = caret_idx {
        if caret_pos.is_none() {
            if let Some((cells, line_asc, _, _)) = lines.last() {
                let w: f32 = cells.iter().map(|c| c.width).sum();
                let by = (y_cursor - lines.last().unwrap().3 + *line_asc).min(rect.bottom() - sf);
                caret_pos = Some(((origin_x + w).min(right_limit), by, *line_asc));
            }
        }
    }

    (overflowed, caret_pos)
}

#[allow(clippy::too_many_arguments)]
pub fn fit_wrapped_field_text(
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &str,
    max_w: f32,
    inner_h: f32,
    initial_px: f32,
    min_px: f32,
    scale_px: f32,
) -> (f32, bool) {
    if text.is_empty() {
        return (initial_px, false);
    }
    let font = font_atlas.font(family);
    let step = (0.5 * scale_px).max(0.5);

    let total_h = |sz: f32| -> f32 {
        let lines = wrap_lines(font, text, sz, max_w);
        (lines.len() as f32) * font_atlas.line_metrics(family, sz).2
    };

    // Fast path 1: initial size already fits (or cannot shrink further).
    let init_h = total_h(initial_px);
    if init_h <= inner_h || initial_px <= min_px {
        return (initial_px, init_h > inner_h + 0.5);
    }

    // Fast path 2: even min_px overflows -> return immediately in 2 calls instead of 30!
    let min_h = total_h(min_px);
    if min_h > inner_h {
        return (min_px, min_h > inner_h + 0.5);
    }

    // Binary search over discrete `step` grid so result matches linear step-down in O(log K) calls.
    let max_steps = ((initial_px - min_px) / step).ceil().max(1.0) as usize;
    let mut lo = 1usize;
    let mut hi = max_steps;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let sz = (initial_px - mid as f32 * step).max(min_px);
        if total_h(sz) <= inner_h {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let best_px = (initial_px - lo as f32 * step).max(min_px);
    (best_px, false)
}

#[allow(clippy::too_many_arguments)]
fn draw_wrapped_field_text_clipped(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &str,
    rect: Rect,
    pad_x: f32,
    inner_h: f32,
    font_px: f32,
    color: [u8; 4],
    sf: f32,
) {
    if text.is_empty() {
        return;
    }
    let max_w = (rect.w - pad_x * 2.0).max(2.0 * sf);
    let lines = wrap_lines(font_atlas.font(family), text, font_px, max_w);
    let (ascent, descent, line_h) = font_atlas.line_metrics(family, font_px);
    let top_y = rect.y + 2.0 * sf;
    let max_bottom = top_y + inner_h;
    let mut baseline_y = top_y + ascent;
    let mut pm = pixmap.as_mut();
    for (row, line) in lines.iter().enumerate() {
        if row > 0 && baseline_y + descent > max_bottom + 0.5 * sf {
            break;
        }
        if baseline_y - ascent >= rect.bottom() {
            break;
        }
        let clipped = truncate_text_to_width(font_atlas, family, line, font_px, max_w);
        draw_text_rgba(
            &mut pm,
            font_atlas,
            family,
            clipped,
            rect.x + pad_x,
            baseline_y,
            font_px,
            color,
        );
        baseline_y += line_h;
    }
}

fn draw_overflow_indicator(pixmap: &mut Pixmap, rect: Rect, theme: &Theme, sf: f32) {
    let pill_w = (26.0 * sf).min((rect.w * 0.65).max(18.0 * sf));
    let pill_h = (14.0 * sf).min((rect.h * 0.90).max(11.0 * sf));
    if pill_w < 8.0 * sf || pill_h < 6.0 * sf {
        return;
    }
    let badge = Rect::new(
        rect.right() - pill_w - 2.0 * sf,
        rect.bottom() - pill_h - 1.5 * sf,
        pill_w,
        pill_h,
    );
    fill_rect(pixmap, badge, theme.accent);
    let dot_col = contrast_text(theme.accent);
    stroke_rect(pixmap, badge, with_alpha(dot_col, 210), 1.0 * sf, None);
    let sq = (2.8 * sf).max(2.0).min(pill_h * 0.36);
    let cy = badge.y + (badge.h - sq) * 0.5;
    let spacing = (pill_w * 0.25).max(sq * 1.7);
    for i in 0..3 {
        let dx = (i as f32 - 1.0) * spacing;
        fill_rect(
            pixmap,
            Rect::new(badge.x + (badge.w - sq) * 0.5 + dx, cy, sq, sq),
            dot_col,
        );
    }
}

fn find_active_overflow_popover<'a>(
    overflowed: &'a [(usize, FieldId)],
    state: &RenderState<'_>,
    hovering_palette: bool,
) -> Option<(usize, &'a FieldId)> {
    if overflowed.is_empty() {
        return None;
    }
    // Priority 1: Explicitly pinned overflowed field (e.g. toggled via clicking the `...` pill).
    if let Some((pin_page, pin_id)) = state.pinned_popover_field {
        if let Some((pidx, fid)) = overflowed
            .iter()
            .find(|(p, id)| *p == pin_page && id == pin_id)
        {
            return Some((*pidx, fid));
        }
    }
    // Priority 2: Focused overflowed field while editing in Insert mode.
    if state.mode == RenderMode::Insert {
        if let Some(focused) = state.focused_field {
            if let Some((pidx, fid)) = overflowed.iter().find(|(_, id)| id == focused) {
                return Some((*pidx, fid));
            }
        }
    }
    // Priority 3: Hovered overflowed field (unless cursor is over the floating Pen palette).
    if !hovering_palette {
        if let Some(hpos) = state.hover_pos {
            let hp = state.hover_page_index;
            if let Some(page) = state.doc.pages.get(hp) {
                for (pidx, fid) in overflowed {
                    if *pidx == hp {
                        if let Some(field) = page.find_field(fid) {
                            if field.rect.contains_point(hpos) {
                                return Some((*pidx, fid));
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn draw_expanded_field_popover(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    vp: ViewportTransform,
    page_index: usize,
    field_id: &FieldId,
    phys_w: u32,
    phys_h: u32,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    palette_panel: Option<Rect>,
    state: &RenderState<'_>,
) -> Option<DamageRect> {
    let page = state.doc.pages.get(page_index)?;
    let field = page.find_field(field_id)?;
    let proj = PageProjector::for_page(vp, state.doc, page_index, sf);
    let field_px = proj.rect(field.rect);
    let usable_bottom_px = (logical_h - STATUSLINE_HEIGHT).max(80.0) * sf;
    if field_px.bottom() < 0.0 || field_px.y > usable_bottom_px {
        return None;
    }
    let theme = state.theme;

    let proposal = state.doc.proposal_for_field(&field.id);
    let is_focused = state.focused_field == Some(&field.id);
    let active_preedit = if is_focused && state.mode == RenderMode::Insert && proposal.is_none() {
        state.ime_preedit.filter(|p| !p.is_empty())
    } else {
        None
    };
    let composed_text: String;
    let (display_text, pre_range) = if let Some(p) = proposal {
        (p.value.as_str(), None)
    } else if let Some(pre) = active_preedit {
        let (c, ps, pe) = compose_with_preedit(&field.value, state.insert_cursor_char, Some(pre));
        composed_text = c;
        (composed_text.as_str(), Some((ps, pe)))
    } else {
        (field.value.as_str(), None)
    };
    let text_color = if proposal.is_some() {
        mix_rgb(theme.proposal_underline, theme.fg, 0.25)
    } else {
        theme.fg
    };

    let family = if state.force_default_font {
        FontFamilyHint::Sans
    } else {
        field
            .font_hint
            .as_ref()
            .map(|h| h.family)
            .unwrap_or(FontFamilyHint::Sans)
    };

    let pop_w = field_px
        .w
        .max(360.0 * sf)
        .min(((logical_w - 32.0).max(120.0)) * sf);
    let pop_font_px = 13.0 * sf;
    let header_h = 24.0 * sf;
    let pad_x = 12.0 * sf;
    let pad_y = 10.0 * sf;
    let inner_w = (pop_w - pad_x * 2.0).max(20.0 * sf);

    let lines = wrap_lines(font_atlas.font(family), display_text, pop_font_px, inner_w);
    let (ascent, _desc, line_h) = font_atlas.line_metrics(family, pop_font_px);
    let max_body_h = ((logical_h - STATUSLINE_HEIGHT) * 0.45).max(60.0) * sf;
    let body_h = (lines.len().max(1) as f32 * line_h + pad_y * 2.0).min(max_body_h);
    let pop_h = header_h + body_h;

    let min_top_px = palette_panel
        .map(|p| (p.bottom() + 6.0) * sf)
        .unwrap_or(8.0 * sf);

    let pop_x = field_px
        .x
        .clamp(16.0 * sf, (phys_w as f32 - pop_w - 16.0 * sf).max(16.0 * sf));
    let above_y = field_px.y - pop_h - 8.0 * sf;
    let below_y = field_px.bottom() + 8.0 * sf;
    let pop_y = if above_y >= min_top_px {
        above_y
    } else if below_y + pop_h <= usable_bottom_px - 8.0 * sf {
        below_y
    } else {
        above_y.clamp(8.0 * sf, (usable_bottom_px - pop_h - 8.0 * sf).max(8.0 * sf))
    };

    let card = Rect::new(pop_x, pop_y, pop_w, pop_h);

    // Sharp flat card surface (0px radius, no rounded shadow)
    fill_rect(pixmap, card, with_alpha(theme.surface, 248));

    // Sharp header bar
    let header_rect = Rect::new(card.x, card.y, card.w, header_h);
    fill_rect(pixmap, header_rect, with_alpha(theme.window_bg, 244));
    draw_line(
        pixmap,
        Point::new(card.x, header_rect.bottom()),
        Point::new(card.right(), header_rect.bottom()),
        theme.border,
        sf,
        None,
    );

    let hdr_px = 10.0 * sf;
    let (hdr_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, hdr_px);
    let hdr_baseline = header_rect.y + (header_h + hdr_asc) * 0.5 - sf;
    let title = field
        .label
        .as_deref()
        .filter(|l| !l.trim().is_empty())
        .unwrap_or("Expanded Field View");
    let hint = "(scaled to fit box)";
    let hint_w = measure_text_width(font_atlas, FontFamilyHint::Sans, hint, hdr_px);
    let title_max_w = (card.w - pad_x * 2.0 - hint_w - 12.0 * sf).max(32.0 * sf);
    let title_clipped =
        truncate_text_to_width(font_atlas, FontFamilyHint::Sans, title, hdr_px, title_max_w);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            title_clipped,
            card.x + pad_x,
            hdr_baseline,
            hdr_px,
            theme.fg,
        );
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            hint,
            card.right() - pad_x - hint_w,
            hdr_baseline,
            hdr_px,
            theme.fg_muted,
        );
    }

    // Body word-wrapped text
    let body_top = header_rect.bottom() + pad_y;
    let body_bottom = card.bottom() - pad_y * 0.5;
    let mut baseline_y = body_top + ascent;
    {
        let mut pm = pixmap.as_mut();
        for (row, line) in lines.iter().enumerate() {
            if row > 0 && baseline_y > body_bottom + 2.0 * sf {
                break;
            }
            draw_text_rgba(
                &mut pm,
                font_atlas,
                family,
                line,
                card.x + pad_x,
                baseline_y,
                pop_font_px,
                text_color,
            );
            baseline_y += line_h;
        }
    }

    // Live caret & IME preedit underline when focused in Insert mode
    if is_focused && state.mode == RenderMode::Insert {
        if let Some((ps, pe)) = pre_range {
            draw_preedit_underline_wrapped(
                pixmap,
                font_atlas,
                family,
                display_text,
                ps,
                pe,
                pop_font_px,
                card.x + pad_x,
                inner_w,
                body_top + ascent,
                line_h,
                body_bottom,
                theme.accent,
                1.8 * sf,
            );
        }
        let char_count = pre_range
            .map(|(_, pe)| pe)
            .unwrap_or_else(|| state.insert_cursor_char.min(field.value.chars().count()));
        let prefix: String = display_text.chars().take(char_count).collect();
        let wrapped = wrap_lines(font_atlas.font(family), &prefix, pop_font_px, inner_w);
        let row = wrapped.len().saturating_sub(1);
        let last = wrapped.last().map(String::as_str).unwrap_or("");
        let caret_x = (card.x
            + pad_x
            + measure_text_width(font_atlas, family, last, pop_font_px))
        .min(card.right() - pad_x);
        let c_baseline = (body_top + ascent + row as f32 * line_h).min(body_bottom);
        draw_line(
            pixmap,
            Point::new(caret_x, (c_baseline - ascent).max(header_rect.bottom() + 2.0 * sf)),
            Point::new(caret_x, (c_baseline + 3.0 * sf).min(card.bottom() - 2.0 * sf)),
            theme.accent,
            1.8 * sf,
            None,
        );
    }

    // Crisp sharp accent border
    stroke_rect(pixmap, card, theme.accent, 1.5 * sf, None);

    Some(rect_to_damage(card, 4.0 * sf, phys_w, phys_h))
}

/// Hue-preserving smart luminance inversion for user ink & shapes in Dark Reading Mode
/// (view-only; NEVER modifies stored stroke/shape colors or exported shareable PDFs!).
/// - Neutral/dark inks (black, charcoal, gray) invert smoothly onto `theme.paper_dark_fg()`,
///   while white chalk maps onto `theme.paper_dark_bg()`.
/// - Chromatic inks (blue, red, green, purple, etc.) keep their exact hue while lifting dark
///   tones so colored annotations stay vibrant and readable on dark paper!
pub fn invert_ink_color_for_dark_theme(color: [u8; 4], theme: &Theme) -> [u8; 4] {
    let [r, g, b, a] = color;
    if a == 0 {
        return color;
    }
    let dark_bg = theme.paper_dark_bg();
    let dark_fg = theme.paper_dark_fg();
    let lum = (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0;
    let max_c = r.max(g).max(b) as f32;
    let min_c = r.min(g).min(b) as f32;
    let sat = if max_c > 1.0 {
        (max_c - min_c) / max_c
    } else {
        0.0
    };
    if (max_c - min_c) < 28.0 || sat < 0.22 {
        let t = 1.0 - lum;
        let nr = (dark_bg[0] as f32 + (dark_fg[0] as f32 - dark_bg[0] as f32) * t)
            .clamp(0.0, 255.0) as u8;
        let ng = (dark_bg[1] as f32 + (dark_fg[1] as f32 - dark_bg[1] as f32) * t)
            .clamp(0.0, 255.0) as u8;
        let nb = (dark_bg[2] as f32 + (dark_fg[2] as f32 - dark_bg[2] as f32) * t)
            .clamp(0.0, 255.0) as u8;
        [nr, ng, nb, a]
    } else {
        // Lift dark saturated inks (e.g. navy/burgundy/forest) toward luminous pastels while
        // preserving exact hue on dark paper.
        let target_lum = (1.0 - lum * 0.45).clamp(0.55, 0.90);
        let boost = (target_lum / lum.max(0.18)).clamp(1.0, 2.2);
        let lift = ((1.0 - lum) * 48.0).clamp(0.0, 44.0);
        let nr = (r as f32 * boost + lift).clamp(0.0, 255.0) as u8;
        let ng = (g as f32 * boost + lift).clamp(0.0, 255.0) as u8;
        let nb = (b as f32 * boost + lift).clamp(0.0, 255.0) as u8;
        [nr, ng, nb, a]
    }
}

fn draw_highlighter_stroke(
    pixmap: &mut Pixmap,
    stroke: &Stroke,
    proj: PageProjector,
    selected: bool,
    invert_paper: bool,
    theme: &Theme,
) {
    if stroke.points.is_empty() {
        return;
    }
    let s = proj.scale();
    let sf = proj.sf;
    let w = (stroke.base_width * s).max(2.0 * sf);
    let alpha = if stroke.color[3] >= 250 {
        110
    } else {
        stroke.color[3]
    };
    let base_col = [stroke.color[0], stroke.color[1], stroke.color[2], alpha];
    let col = if invert_paper {
        let inv = invert_ink_color_for_dark_theme(base_col, theme);
        [inv[0], inv[1], inv[2], (alpha as f32 * 0.78).round() as u8]
    } else {
        base_col
    };

    if selected {
        draw_polyline_stroke(pixmap, stroke, proj, w + 4.0 * sf, theme.selection_border);
    }
    if stroke.points.len() == 1 {
        let p = proj.pt(stroke.points[0].pos());
        fill_circle(pixmap, p.x, p.y, w * 0.5, col);
        return;
    }
    match stroke.style {
        StrokeStyle::Solid => draw_polyline_stroke(pixmap, stroke, proj, w, col),
        StrokeStyle::Dashed => draw_dashed_stroke(pixmap, stroke, proj, w, col, sf),
        StrokeStyle::Dotted => draw_dotted_stroke(pixmap, stroke, proj, w, col, sf),
        StrokeStyle::Calligraphy => draw_calligraphy_stroke(pixmap, stroke, proj, 1.0, s, 0.0, col),
    }
}

fn draw_polyline_stroke(
    pixmap: &mut Pixmap,
    stroke: &Stroke,
    proj: PageProjector,
    width_px: f32,
    color: [u8; 4],
) {
    let mut pb = PathBuilder::new();
    let first = proj.pt(stroke.points[0].pos());
    pb.move_to(first.x, first.y);
    for pt in &stroke.points[1..] {
        let sp = proj.pt(pt.pos());
        pb.line_to(sp.x, sp.y);
    }
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        let st = SkiaStroke {
            width: width_px,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

fn draw_dashed_stroke(
    pixmap: &mut Pixmap,
    stroke: &Stroke,
    proj: PageProjector,
    width_px: f32,
    color: [u8; 4],
    sf: f32,
) {
    let mut pb = PathBuilder::new();
    let first = proj.pt(stroke.points[0].pos());
    pb.move_to(first.x, first.y);
    for pt in &stroke.points[1..] {
        let sp = proj.pt(pt.pos());
        pb.line_to(sp.x, sp.y);
    }
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        let dash_on = (width_px * 3.5).max(4.5 * sf);
        let dash_off = (width_px * 2.2).max(3.0 * sf);
        let st = SkiaStroke {
            width: width_px,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            dash: StrokeDash::new(vec![dash_on, dash_off], 0.0),
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

fn draw_dotted_stroke(
    pixmap: &mut Pixmap,
    stroke: &Stroke,
    proj: PageProjector,
    width_px: f32,
    color: [u8; 4],
    sf: f32,
) {
    let r = (width_px * 0.5).max(0.8 * sf);
    let spacing = (width_px * 2.2).max(3.5 * sf);
    let mut pb = PathBuilder::new();
    let first = proj.pt(stroke.points[0].pos());
    pb.push_circle(first.x, first.y, r);
    let mut prev = first;
    let mut carry = 0.0_f32;
    for pt in &stroke.points[1..] {
        let cur = proj.pt(pt.pos());
        let dx = cur.x - prev.x;
        let dy = cur.y - prev.y;
        let seg_len = dx.hypot(dy);
        if seg_len < 1e-4 {
            continue;
        }
        let mut d = spacing - carry;
        while d <= seg_len {
            let t = d / seg_len;
            pb.push_circle(prev.x + dx * t, prev.y + dy * t, r);
            d += spacing;
        }
        carry = seg_len - (d - spacing);
        prev = cur;
    }
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

/// Sweeps a flat 38° angled calligraphy nib along `stroke` for expressive thick/thin pen & highlighter strokes.
#[allow(clippy::too_many_arguments)]
fn draw_calligraphy_stroke(
    pixmap: &mut Pixmap,
    stroke: &Stroke,
    proj: PageProjector,
    pressure_gamma: f32,
    scale_px: f32,
    extra_radius: f32,
    color: [u8; 4],
) {
    if stroke.points.is_empty() {
        return;
    }
    // 38° angled flat nib in screen Y-down coordinates (slanting up-right)
    const NIB_COS: f32 = 0.788_010_8;
    const NIB_SIN: f32 = -0.615_661_5;
    let paint = solid_paint(color);
    let mut pb = PathBuilder::new();

    let pt_hw = |sp: StrokePoint| -> (f32, f32, f32) {
        let p = proj.pt(sp.pos());
        let hw = (stroke.width_at(sp, pressure_gamma) * 0.68 * scale_px + extra_radius).max(0.8);
        (p.x, p.y, hw)
    };

    if stroke.points.len() == 1 {
        let (x, y, hw) = pt_hw(stroke.points[0]);
        let nx = NIB_COS * hw;
        let ny = NIB_SIN * hw;
        let px = -NIB_SIN * (hw * 0.22);
        let py = NIB_COS * (hw * 0.22);
        pb.move_to(x + nx + px, y + ny + py);
        pb.line_to(x - nx + px, y - ny + py);
        pb.line_to(x - nx - px, y - ny - py);
        pb.line_to(x + nx - px, y + ny - py);
        pb.close();
        if let Some(path) = pb.finish() {
            pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
        return;
    }

    let mut prev = pt_hw(stroke.points[0]);
    for &sp in &stroke.points[1..] {
        let cur = pt_hw(sp);
        let nx0 = NIB_COS * prev.2;
        let ny0 = NIB_SIN * prev.2;
        let nx1 = NIB_COS * cur.2;
        let ny1 = NIB_SIN * cur.2;
        pb.move_to(prev.0 + nx0, prev.1 + ny0);
        pb.line_to(cur.0 + nx1, cur.1 + ny1);
        pb.line_to(cur.0 - nx1, cur.1 - ny1);
        pb.line_to(prev.0 - nx0, prev.1 - ny0);
        pb.close();
        prev = cur;
    }
    if let Some(path) = pb.finish() {
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn draw_pen_stroke(
    pixmap: &mut Pixmap,
    stroke: &Stroke,
    proj: PageProjector,
    pressure_gamma: f32,
    selected: bool,
    ink_mode: InkColorMode,
    theme: &Theme,
) {
    if stroke.points.is_empty() {
        return;
    }
    let s = proj.scale();
    let sf = proj.sf;
    let col = ink_mode.map_color(stroke.color, theme);
    let base_px = (stroke.base_width * s).max(0.8 * sf);

    match stroke.style {
        StrokeStyle::Solid => {
            if selected {
                draw_pen_ribbon(
                    pixmap,
                    stroke,
                    proj,
                    pressure_gamma,
                    s,
                    4.0 * sf,
                    theme.selection_border,
                );
            }
            draw_pen_ribbon(pixmap, stroke, proj, pressure_gamma, s, 0.0, col);
        }
        StrokeStyle::Dashed => {
            if selected {
                draw_dashed_stroke(pixmap, stroke, proj, base_px + 5.0 * sf, theme.selection_border, sf);
            }
            draw_dashed_stroke(pixmap, stroke, proj, base_px, col, sf);
        }
        StrokeStyle::Dotted => {
            if selected {
                draw_dotted_stroke(pixmap, stroke, proj, base_px + 5.0 * sf, theme.selection_border, sf);
            }
            draw_dotted_stroke(pixmap, stroke, proj, base_px, col, sf);
        }
        StrokeStyle::Calligraphy => {
            if selected {
                draw_calligraphy_stroke(
                    pixmap,
                    stroke,
                    proj,
                    pressure_gamma,
                    s,
                    3.0 * sf,
                    theme.selection_border,
                );
            }
            draw_calligraphy_stroke(pixmap, stroke, proj, pressure_gamma, s, 0.0, col);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pen_ribbon(
    pixmap: &mut Pixmap,
    stroke: &Stroke,
    proj: PageProjector,
    pressure_gamma: f32,
    scale_px: f32,
    extra_radius: f32,
    color: [u8; 4],
) {
    if stroke.points.is_empty() {
        return;
    }
    let paint = solid_paint(color);
    let pm_w = pixmap.width() as f32;
    let pm_h = pixmap.height() as f32;

    if stroke.points.len() == 1 {
        let p = proj.pt(stroke.points[0].pos());
        let r = (stroke.width_at(stroke.points[0], pressure_gamma) * 0.5 * scale_px + extra_radius)
            .max(0.5);
        if p.x + r < 0.0 || p.x - r > pm_w || p.y + r < 0.0 || p.y - r > pm_h {
            return;
        }
        if let Some(c) = PathBuilder::from_circle(p.x, p.y, r) {
            pixmap.fill_path(&c, &paint, FillRule::Winding, Transform::identity(), None);
        }
        return;
    }

    // Collect deduplicated projected (x, y, r) points, using stack storage for typical strokes (<= 384 pts).
    const STACK_CAP: usize = 384;
    let mut stack_pts = [(0.0_f32, 0.0_f32, 0.0_f32); STACK_CAP];
    let mut stack_len = 0usize;
    let mut heap_pts: Vec<(f32, f32, f32)> = Vec::new();
    let use_heap = stroke.points.len() > STACK_CAP;
    if use_heap {
        heap_pts.reserve(stroke.points.len());
    }

    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut min_r = f32::INFINITY;
    let mut max_r = 0.0_f32;
    let last_idx = stroke.points.len() - 1;

    for (idx, &sp_raw) in stroke.points.iter().enumerate() {
        let p = proj.pt(sp_raw.pos());
        let r = (stroke.width_at(sp_raw, pressure_gamma) * 0.5 * scale_px + extra_radius).max(0.4);
        let prev = if use_heap {
            heap_pts.last().copied()
        } else if stack_len > 0 {
            Some(stack_pts[stack_len - 1])
        } else {
            None
        };
        if let Some((px, py, _)) = prev {
            let dx = p.x - px;
            let dy = p.y - py;
            if dx * dx + dy * dy < 0.04 && idx != last_idx {
                continue;
            }
            if dx * dx + dy * dy < 1e-6 {
                continue;
            }
        }
        min_x = min_x.min(p.x);
        min_y = min_y.min(p.y);
        max_x = max_x.max(p.x);
        max_y = max_y.max(p.y);
        min_r = min_r.min(r);
        max_r = max_r.max(r);
        if use_heap {
            heap_pts.push((p.x, p.y, r));
        } else {
            stack_pts[stack_len] = (p.x, p.y, r);
            stack_len += 1;
        }
    }

    let pts: &[(f32, f32, f32)] = if use_heap {
        &heap_pts
    } else {
        &stack_pts[..stack_len]
    };
    if pts.is_empty() {
        return;
    }
    // Viewport cull
    if max_x + max_r + 1.0 < 0.0
        || min_x - max_r - 1.0 > pm_w
        || max_y + max_r + 1.0 < 0.0
        || min_y - max_r - 1.0 > pm_h
    {
        return;
    }
    if pts.len() == 1 {
        let (x, y, _) = pts[0];
        if let Some(c) = PathBuilder::from_circle(x, y, max_r.max(0.5)) {
            pixmap.fill_path(&c, &paint, FillRule::Winding, Transform::identity(), None);
        }
        return;
    }

    // Fast path 1: constant / near-constant width -> single polyline stroke_path with Round caps & joins!
    if (max_r - min_r) <= 0.15 {
        let mut pb = PathBuilder::new();
        pb.move_to(pts[0].0, pts[0].1);
        for &(x, y, _) in &pts[1..] {
            pb.line_to(x, y);
        }
        if let Some(path) = pb.finish() {
            let st = SkiaStroke {
                width: (min_r + max_r).max(0.8),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
        }
        return;
    }

    // Fast path 2: variable-width pressure ribbon -> SINGLE combined closed polygon contour (1 fill_path!).
    let n = pts.len();
    let mut pb = PathBuilder::new();
    const RIGHT_STACK: usize = 448;
    let mut right_stack = [(0.0_f32, 0.0_f32); RIGHT_STACK];
    let mut right_stack_len = 0usize;
    let mut right_heap: Vec<(f32, f32)> = Vec::new();
    let mut push_right = |rx: f32, ry: f32| {
        if right_heap.is_empty() && right_stack_len < RIGHT_STACK {
            right_stack[right_stack_len] = (rx, ry);
            right_stack_len += 1;
        } else {
            if right_heap.is_empty() {
                right_heap.reserve(n * 2);
                right_heap.extend_from_slice(&right_stack[..right_stack_len]);
            }
            right_heap.push((rx, ry));
        }
    };

    #[inline(always)]
    fn unit_dir(a: (f32, f32, f32), b: (f32, f32, f32)) -> (f32, f32) {
        let dx = b.0 - a.0;
        let dy = b.1 - a.1;
        let len = (dx * dx + dy * dy).sqrt();
        if len > 1e-5 {
            (dx / len, dy / len)
        } else {
            (1.0, 0.0)
        }
    }

    let u_first = unit_dir(pts[0], pts[1]);
    let n_first = (-u_first.1, u_first.0);
    pb.move_to(pts[0].0 + n_first.0 * pts[0].2, pts[0].1 + n_first.1 * pts[0].2);
    push_right(pts[0].0 - n_first.0 * pts[0].2, pts[0].1 - n_first.1 * pts[0].2);

    let mut u_prev = u_first;
    for i in 1..(n - 1) {
        let (x, y, r) = pts[i];
        let u_next = unit_dir(pts[i], pts[i + 1]);
        let n0 = (-u_prev.1, u_prev.0);
        let n1 = (-u_next.1, u_next.0);
        let dot = u_prev.0 * u_next.0 + u_prev.1 * u_next.1;
        if dot > 0.25 {
            let nx = n0.0 + n1.0;
            let ny = n0.1 + n1.1;
            let nlen = (nx * nx + ny * ny).sqrt();
            let (ux, uy) = if nlen > 1e-4 {
                (nx / nlen, ny / nlen)
            } else {
                n0
            };
            pb.line_to(x + ux * r, y + uy * r);
            push_right(x - ux * r, y - uy * r);
        } else {
            pb.line_to(x + n0.0 * r, y + n0.1 * r);
            push_right(x - n0.0 * r, y - n0.1 * r);
            let mx = n0.0 + n1.0;
            let my = n0.1 + n1.1;
            let mlen = (mx * mx + my * my).sqrt();
            if mlen > 1e-4 {
                let mnx = mx / mlen;
                let mny = my / mlen;
                let cross = u_prev.0 * u_next.1 - u_prev.1 * u_next.0;
                if cross < 0.0 {
                    pb.line_to(x + mnx * r, y + mny * r);
                } else {
                    push_right(x - mnx * r, y - mny * r);
                }
            }
            pb.line_to(x + n1.0 * r, y + n1.1 * r);
            push_right(x - n1.0 * r, y - n1.1 * r);
        }
        u_prev = u_next;
    }

    let (lx, ly, lr) = pts[n - 1];
    let n_last = (-u_prev.1, u_prev.0);
    pb.line_to(lx + n_last.0 * lr, ly + n_last.1 * lr);
    // 3-segment semicircular end cap (+n_last -> +u_prev -> -n_last)
    const D45: f32 = std::f32::consts::FRAC_1_SQRT_2;
    pb.line_to(
        lx + (n_last.0 * D45 + u_prev.0 * D45) * lr,
        ly + (n_last.1 * D45 + u_prev.1 * D45) * lr,
    );
    pb.line_to(lx + u_prev.0 * lr, ly + u_prev.1 * lr);
    pb.line_to(
        lx + (-n_last.0 * D45 + u_prev.0 * D45) * lr,
        ly + (-n_last.1 * D45 + u_prev.1 * D45) * lr,
    );
    pb.line_to(lx - n_last.0 * lr, ly - n_last.1 * lr);

    // Right edge backward
    let right_slice: &[(f32, f32)] = if right_heap.is_empty() {
        &right_stack[..right_stack_len]
    } else {
        &right_heap
    };
    for &(rx, ry) in right_slice.iter().rev() {
        pb.line_to(rx, ry);
    }

    // 3-segment semicircular start cap (-n_first -> -u_first -> +n_first)
    let (sx, sy, sr) = pts[0];
    pb.line_to(
        sx + (-n_first.0 * D45 - u_first.0 * D45) * sr,
        sy + (-n_first.1 * D45 - u_first.1 * D45) * sr,
    );
    pb.line_to(sx - u_first.0 * sr, sy - u_first.1 * sr);
    pb.line_to(
        sx + (n_first.0 * D45 - u_first.0 * D45) * sr,
        sy + (n_first.1 * D45 - u_first.1 * D45) * sr,
    );
    pb.close();

    if let Some(path) = pb.finish() {
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_shape(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    shape: &Shape,
    proj: PageProjector,
    selected: bool,
    ink_mode: InkColorMode,
    theme: &Theme,
) {
    let s = proj.scale();
    let sf = proj.sf;
    let color = if shape.proposed {
        theme.proposal_underline
    } else {
        ink_mode.map_color(shape.stroke_color, theme)
    };
    let map_fill = |fc: [u8; 4]| -> [u8; 4] { ink_mode.map_color(fc, theme) };
    let width = (shape.stroke_width * s).max(1.0 * sf);
    let dash = if shape.proposed {
        StrokeDash::new(vec![6.0 * sf, 4.0 * sf], 0.0)
    } else {
        match shape.stroke_style.for_shape() {
            StrokeStyle::Dashed => {
                StrokeDash::new(vec![(width * 3.5).max(5.0 * sf), (width * 2.2).max(3.5 * sf)], 0.0)
            }
            StrokeStyle::Dotted => {
                StrokeDash::new(vec![(0.6 * sf).max(0.5), (width * 2.2).max(3.5 * sf)], 0.0)
            }
            StrokeStyle::Solid | StrokeStyle::Calligraphy => None,
        }
    };

    match &shape.kind {
        ShapeKind::Line { x1, y1, x2, y2 } => {
            let a = proj.pt(Point::new(*x1, *y1));
            let b = proj.pt(Point::new(*x2, *y2));
            draw_line(pixmap, a, b, color, width, dash);
        }
        ShapeKind::Arrow {
            x1,
            y1,
            x2,
            y2,
            label,
            ..
        } => {
            let a = proj.pt(Point::new(*x1, *y1));
            let b = proj.pt(Point::new(*x2, *y2));
            draw_line(pixmap, a, b, color, width, dash);
            draw_arrowhead(pixmap, a, b, (9.0 * s).clamp(6.0 * sf, 18.0 * sf), color);
            if let Some(lbl) = label.as_deref() {
                if !lbl.is_empty() {
                    let mid = Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
                    draw_shape_label_pill(
                        pixmap,
                        font_atlas,
                        lbl,
                        mid,
                        (10.5 * s).clamp(8.0 * sf, 14.0 * sf),
                        color,
                        sf,
                    );
                }
            }
        }
        ShapeKind::Rectangle {
            rect,
            label,
            fill,
            rounded,
        } => {
            let sr = proj.rect(*rect);
            let radius = if *rounded {
                (6.0 * s).min(sr.w.min(sr.h) * 0.4)
            } else {
                0.0
            };
            if shape.proposed {
                fill_rounded_rect(pixmap, sr, radius, theme.proposal_tint);
            } else if let Some(fc) = fill {
                fill_rounded_rect(pixmap, sr, radius, map_fill(*fc));
            }
            if radius > 0.5 {
                stroke_rounded_rect(pixmap, sr, radius, color, width, dash);
            } else {
                stroke_rect(pixmap, sr, color, width, dash);
            }
            if let Some(lbl) = label.as_deref() {
                if !lbl.is_empty() {
                    draw_centered_shape_label(
                        pixmap,
                        font_atlas,
                        lbl,
                        sr,
                        (11.0 * s).clamp(7.0 * sf, 16.0 * sf),
                        color,
                        sf,
                    );
                }
            }
        }
        ShapeKind::Ellipse { rect, label, fill } => {
            let sr = proj.rect(*rect);
            if let Some(path) = ellipse_path(sr) {
                if shape.proposed {
                    let paint = solid_paint(theme.proposal_tint);
                    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                } else if let Some(fc) = fill {
                    let paint = solid_paint(map_fill(*fc));
                    pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                }
                let paint = solid_paint(color);
                let st = SkiaStroke {
                    width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    dash,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
            if let Some(lbl) = label.as_deref() {
                if !lbl.is_empty() {
                    draw_centered_shape_label(
                        pixmap,
                        font_atlas,
                        lbl,
                        sr,
                        (11.0 * s).clamp(7.0 * sf, 16.0 * sf),
                        color,
                        sf,
                    );
                }
            }
        }
        ShapeKind::CoordinateAxes {
            rect,
            x_min,
            x_max,
            y_min,
            y_max,
            grid_step,
            x_label,
            y_label,
        } => {
            draw_coordinate_axes(
                pixmap,
                font_atlas,
                proj.rect(*rect),
                *x_min,
                *x_max,
                *y_min,
                *y_max,
                *grid_step,
                x_label.as_deref(),
                y_label.as_deref(),
                color,
                width,
                s,
                sf,
                dash,
            );
        }
        ShapeKind::Highlight { rect } => {
            let sr = proj.rect(*rect);
            let alpha = if shape.proposed {
                55
            } else if color[3] >= 250 {
                85
            } else {
                color[3]
            };
            fill_rect(pixmap, sr, [color[0], color[1], color[2], alpha]);
            if shape.proposed {
                stroke_rect(pixmap, sr, color, 1.2 * sf, dash);
            }
        }
        ShapeKind::Polygon {
            points,
            closed,
            fill,
        } => {
            if points.is_empty() {
                // Nothing to draw.
            } else if points.len() == 1 {
                let p = proj.pt(points[0]);
                let fill_col = if shape.proposed {
                    theme.proposal_tint
                } else {
                    fill.unwrap_or(color)
                };
                fill_circle(pixmap, p.x, p.y, (width * 0.5).max(1.0 * sf), fill_col);
            } else {
                let mut pb = PathBuilder::new();
                let first = proj.pt(points[0]);
                pb.move_to(first.x, first.y);
                for pt in &points[1..] {
                    let sp = proj.pt(*pt);
                    pb.line_to(sp.x, sp.y);
                }
                if *closed {
                    pb.close();
                }
                if let Some(path) = pb.finish() {
                    if *closed {
                        if shape.proposed {
                            let paint = solid_paint(theme.proposal_tint);
                            pixmap.fill_path(
                                &path,
                                &paint,
                                FillRule::Winding,
                                Transform::identity(),
                                None,
                            );
                        } else if let Some(fc) = fill {
                            let paint = solid_paint(map_fill(*fc));
                            pixmap.fill_path(
                                &path,
                                &paint,
                                FillRule::Winding,
                                Transform::identity(),
                                None,
                            );
                        }
                    }
                    let paint = solid_paint(color);
                    let st = SkiaStroke {
                        width,
                        line_cap: LineCap::Round,
                        line_join: LineJoin::Round,
                        dash,
                        ..Default::default()
                    };
                    pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
                }
            }
        }
    }

    if selected {
        let bbox = proj.rect(shape.bounding_box());
        let pad = 3.0 * sf;
        let padded = Rect::new(
            bbox.x - pad,
            bbox.y - pad,
            bbox.w + pad * 2.0,
            bbox.h + pad * 2.0,
        );
        stroke_rect(
            pixmap,
            padded,
            theme.selection_border,
            1.4 * sf,
            StrokeDash::new(vec![4.0 * sf, 3.0 * sf], 0.0),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_coordinate_axes(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    sr: Rect,
    x_min: f32,
    x_max: f32,
    y_min: f32,
    y_max: f32,
    grid_step: f32,
    x_label: Option<&str>,
    y_label: Option<&str>,
    color: [u8; 4],
    width: f32,
    scale_px: f32,
    sf: f32,
    dash: Option<StrokeDash>,
) {
    if sr.w < 8.0 * sf || sr.h < 8.0 * sf {
        return;
    }
    let x_span = (x_max - x_min).max(1e-3);
    let y_span = (y_max - y_min).max(1e-3);
    let map_x = |vx: f32| sr.x + ((vx - x_min) / x_span) * sr.w;
    let map_y = |vy: f32| sr.bottom() - ((vy - y_min) / y_span) * sr.h;

    let step = grid_step.max(0.01);
    let grid_col = [color[0], color[1], color[2], 42];
    let mut gx = (x_min / step).ceil() * step;
    let mut guard = 0;
    while gx <= x_max + 1e-4 && guard < 120 {
        let sx = map_x(gx);
        draw_line(
            pixmap,
            Point::new(sx, sr.y),
            Point::new(sx, sr.bottom()),
            grid_col,
            0.75 * sf,
            None,
        );
        gx += step;
        guard += 1;
    }
    let mut gy = (y_min / step).ceil() * step;
    guard = 0;
    while gy <= y_max + 1e-4 && guard < 120 {
        let sy = map_y(gy);
        draw_line(
            pixmap,
            Point::new(sr.x, sy),
            Point::new(sr.right(), sy),
            grid_col,
            0.75 * sf,
            None,
        );
        gy += step;
        guard += 1;
    }

    let axis_y = if y_min <= 0.0 && y_max >= 0.0 {
        map_y(0.0)
    } else {
        sr.y + sr.h * 0.5
    };
    let axis_x = if x_min <= 0.0 && x_max >= 0.0 {
        map_x(0.0)
    } else {
        sr.x + sr.w * 0.5
    };

    // Main axes
    let x0 = Point::new(sr.x, axis_y);
    let x1 = Point::new(sr.right(), axis_y);
    let y0 = Point::new(axis_x, sr.bottom());
    let y1 = Point::new(axis_x, sr.y);
    draw_line(pixmap, x0, x1, color, width, dash.clone());
    draw_line(pixmap, y0, y1, color, width, dash);

    let arrow_sz = (7.0 * scale_px).clamp(4.5 * sf, 11.0 * sf);
    draw_arrowhead(pixmap, x0, x1, arrow_sz, color);
    draw_arrowhead(pixmap, y0, y1, arrow_sz, color);

    // Tick marks
    let tick = (3.5 * scale_px).clamp(2.0 * sf, 6.0 * sf);
    let mut tx = (x_min / step).ceil() * step;
    guard = 0;
    while tx < x_max - 1e-4 && guard < 120 {
        if tx.abs() > 1e-4 {
            let sx = map_x(tx);
            draw_line(
                pixmap,
                Point::new(sx, axis_y - tick),
                Point::new(sx, axis_y + tick),
                color,
                (width * 0.75).max(0.75 * sf),
                None,
            );
        }
        tx += step;
        guard += 1;
    }
    let mut ty = (y_min / step).ceil() * step;
    guard = 0;
    while ty < y_max - 1e-4 && guard < 120 {
        if ty.abs() > 1e-4 {
            let sy = map_y(ty);
            draw_line(
                pixmap,
                Point::new(axis_x - tick, sy),
                Point::new(axis_x + tick, sy),
                color,
                (width * 0.75).max(0.75 * sf),
                None,
            );
        }
        ty += step;
        guard += 1;
    }

    let lbl_px = (10.0 * scale_px).clamp(7.0 * sf, 14.0 * sf);
    let mut pm = pixmap.as_mut();
    if let Some(xl) = x_label {
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            xl,
            sr.right() + 4.0 * sf,
            axis_y + lbl_px * 0.35,
            lbl_px,
            color,
        );
    }
    if let Some(yl) = y_label {
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            yl,
            axis_x + 5.0 * sf,
            sr.y + lbl_px * 0.75,
            lbl_px,
            color,
        );
    }
}

fn draw_arrowhead(pixmap: &mut Pixmap, from: Point, to: Point, size: f32, color: [u8; 4]) {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 1e-3 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    let px = -uy;
    let py = ux;
    let half_w = size * 0.42;
    let base_x = to.x - ux * size;
    let base_y = to.y - uy * size;

    let mut pb = PathBuilder::new();
    pb.move_to(to.x, to.y);
    pb.line_to(base_x + px * half_w, base_y + py * half_w);
    pb.line_to(base_x - px * half_w, base_y - py * half_w);
    pb.close();
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_centered_shape_label(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    label: &str,
    rect: Rect,
    size_px: f32,
    color: [u8; 4],
    sf: f32,
) {
    let max_w = (rect.w - 8.0 * sf).max(4.0 * sf);
    let fitted = fit_font_size(
        font_atlas.font(FontFamilyHint::Sans),
        label,
        max_w,
        size_px,
        6.0 * sf,
    );
    let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, label, fitted);
    let (ascent, _desc, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, fitted);
    let tx = rect.x + (rect.w - tw) * 0.5;
    let ty = rect.y + (rect.h + ascent) * 0.5 - sf;
    let mut pm = pixmap.as_mut();
    draw_text_rgba(
        &mut pm,
        font_atlas,
        FontFamilyHint::Sans,
        label,
        tx,
        ty,
        fitted,
        color,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_shape_label_pill(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    label: &str,
    center: Point,
    size_px: f32,
    color: [u8; 4],
    sf: f32,
) {
    let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, label, size_px);
    let (ascent, _desc, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, size_px);
    let pill = Rect::new(
        center.x - tw * 0.5 - 4.0 * sf,
        center.y - ascent * 0.5 - 3.0 * sf,
        tw + 8.0 * sf,
        ascent + 6.0 * sf,
    );
    fill_rect(pixmap, pill, [255, 255, 255, 230]);
    let mut pm = pixmap.as_mut();
    draw_text_rgba(
        &mut pm,
        font_atlas,
        FontFamilyHint::Sans,
        label,
        center.x - tw * 0.5,
        center.y + ascent * 0.4,
        size_px,
        color,
    );
}

/// Always-visible crisp GTK4-themed rectangular page-margin drag handles with outward arrows.
/// Drawn at ~78% opacity at rest so users can clearly spot and grab them, and boosted to 100%
/// with `theme.accent` highlight when hovering near an edge or actively dragging.
fn draw_margin_handle_tabs(
    pixmap: &mut Pixmap,
    total_screen: Rect,
    theme: &Theme,
    sf: f32,
    highlighted_edge: Option<u8>,
) {
    let cx = total_screen.x + total_screen.w * 0.5;
    let cy = total_screen.y + total_screen.h * 0.5;
    let long = 30.0 * sf;
    let thick = 13.0 * sf;
    let ah = 3.2 * sf;

    // 0=Top, 1=Right, 2=Bottom, 3=Left (extending outward from the page border)
    let specs: [(u8, Rect); 4] = [
        (0, Rect::new(cx - long * 0.5, total_screen.y - thick, long, thick)),
        (1, Rect::new(total_screen.right(), cy - long * 0.5, thick, long)),
        (2, Rect::new(cx - long * 0.5, total_screen.bottom(), long, thick)),
        (3, Rect::new(total_screen.x - thick, cy - long * 0.5, thick, long)),
    ];

    for (code, tab) in specs {
        let is_hot = highlighted_edge == Some(code);
        let alpha = if is_hot { 255u8 } else { 200u8 };
        let bg = with_alpha(theme.surface, alpha);
        let border = if is_hot {
            theme.accent
        } else {
            with_alpha(theme.border, alpha)
        };
        let arrow_col = if is_hot {
            theme.accent
        } else {
            with_alpha(theme.fg, alpha)
        };
        fill_rect(pixmap, tab, bg);
        stroke_rect(pixmap, tab, border, (if is_hot { 1.4 } else { 1.0 }) * sf, None);

        let mx = tab.x + tab.w * 0.5;
        let my = tab.y + tab.h * 0.5;
        let sw = (if is_hot { 1.5 } else { 1.25 }) * sf;
        match code {
            0 => stroke_sharp_poly(
                pixmap,
                &[(mx - ah, my + ah * 0.45), (mx, my - ah * 0.65), (mx + ah, my + ah * 0.45)],
                false,
                arrow_col,
                sw,
            ),
            1 => stroke_sharp_poly(
                pixmap,
                &[(mx - ah * 0.45, my - ah), (mx + ah * 0.65, my), (mx - ah * 0.45, my + ah)],
                false,
                arrow_col,
                sw,
            ),
            2 => stroke_sharp_poly(
                pixmap,
                &[(mx - ah, my - ah * 0.45), (mx, my + ah * 0.65), (mx + ah, my - ah * 0.45)],
                false,
                arrow_col,
                sw,
            ),
            _ => stroke_sharp_poly(
                pixmap,
                &[(mx + ah * 0.45, my - ah), (mx - ah * 0.65, my), (mx + ah * 0.45, my + ah)],
                false,
                arrow_col,
                sw,
            ),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_margin_guide_strip(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    vp: ViewportTransform,
    doc: &Document,
    page_index: usize,
    edge_code: u8,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let page = doc.pages.get(page_index)?;
    let (panel_l, hits) = margin_guide_strip_hit_rects(vp, doc, page_index, edge_code)?;
    let panel = scale_rect(panel_l, sf);
    fill_rect(pixmap, panel, theme.window_bg);
    stroke_rect(pixmap, panel, theme.accent, 1.4 * sf, None);

    let size_px = 9.5 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, size_px);
    for (i, hit) in hits.iter().enumerate() {
        let br = scale_rect(hit.rect, sf);
        let active = page.margin_guide == hit.guide;
        if active {
            fill_rect(pixmap, br, theme.accent);
        } else {
            fill_rect(pixmap, br, theme.surface);
            stroke_rect(pixmap, br, theme.border, 0.8 * sf, None);
        }
        let lbl = match hit.guide {
            PageGuide::Blank => "1 Blank",
            PageGuide::Graph => "2 Grid",
            PageGuide::Ruled => "3 Lines",
            PageGuide::DotGrid => "4 Dots",
            other => other.short_label(),
        };
        let _ = i;
        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, size_px);
        let fg = if active {
            contrast_text(theme.accent)
        } else {
            theme.fg
        };
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            lbl,
            br.x + (br.w - tw) * 0.5,
            br.y + (br.h + asc) * 0.5 - sf,
            size_px,
            fg,
        );
    }
    Some(rect_to_damage(panel, 4.0 * sf, phys_w, phys_h))
}

fn draw_hint_badges(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    page: &PageState,
    proj: PageProjector,
    state: &RenderState<'_>,
) {
    if state.hint_labels.is_empty() {
        return;
    }
    let sf = proj.sf;
    let theme = state.theme;
    let fg = contrast_text(theme.accent);
    let size_px = 11.0 * sf;
    let pm_rect = Rect::new(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32);

    for (field_id, label) in state.hint_labels {
        let Some(field) = page.find_field(field_id) else {
            continue;
        };
        let fr = proj.rect(field.rect);
        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, label, size_px);
        // Position strictly in page-projected coordinates (NEVER `.max(2.0)` clamped per-tile!)
        // so dragging/panning/zooming across 512x512 tiles NEVER duplicates a hint badge!
        let badge = Rect::new(
            fr.x - 2.0 * sf,
            fr.y - 16.0 * sf,
            tw + 8.0 * sf,
            15.0 * sf,
        );
        if !badge.intersects(&pm_rect) {
            continue;
        }
        fill_rect(pixmap, badge, theme.accent);
        stroke_rect(pixmap, badge, theme.border, sf, None);
        let (ascent, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, size_px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            label,
            badge.x + 4.0 * sf,
            badge.y + (badge.h + ascent) * 0.5 - sf,
            size_px,
            fg,
        );
    }
}

fn draw_palette_hover_highlight(
    pixmap: &mut Pixmap,
    btn_rect_px: Rect,
    selected: bool,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    let ring = Rect::new(
        btn_rect_px.x - 1.0 * sf,
        btn_rect_px.y - 1.0 * sf,
        btn_rect_px.w + 2.0 * sf,
        btn_rect_px.h + 2.0 * sf,
    );
    let ring_col = if selected {
        with_alpha(theme.fg, 230)
    } else {
        with_alpha(theme.accent, 230)
    };
    stroke_rect(pixmap, ring, ring_col, 1.5 * sf, None);
    rect_to_damage(ring, 3.0 * sf, phys_w, phys_h)
}

fn draw_ui_pointer_cursor(
    pixmap: &mut Pixmap,
    sp: Point,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    // Crisp high-contrast arrow pointer with exact tip at `sp` (visible over all UI panels).
    let pts = [
        (0.0_f32, 0.0_f32),
        (0.0, 14.0),
        (3.8, 10.6),
        (6.4, 15.8),
        (8.6, 14.8),
        (6.0, 9.6),
        (10.5, 9.6),
    ];
    let mut pb = PathBuilder::new();
    pb.move_to(sp.x + pts[0].0 * sf, sp.y + pts[0].1 * sf);
    for &(dx, dy) in &pts[1..] {
        pb.line_to(sp.x + dx * sf, sp.y + dy * sf);
    }
    pb.close();
    if let Some(path) = pb.finish() {
        // Dark outer outline for contrast on light buttons
        let outline_paint = solid_paint([20, 22, 28, 245]);
        let st = SkiaStroke {
            width: 2.2 * sf,
            line_join: LineJoin::Round,
            line_cap: LineCap::Round,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &outline_paint, &st, Transform::identity(), None);
        // Bright white fill for contrast on dark surfaces
        let fill_paint = solid_paint([255, 255, 255, 252]);
        pixmap.fill_path(&path, &fill_paint, FillRule::Winding, Transform::identity(), None);
    }
    // Pinpoint center dot at exact click tip
    fill_circle(pixmap, sp.x, sp.y, 1.8 * sf, [20, 22, 28, 245]);
    fill_circle(pixmap, sp.x, sp.y, 0.9 * sf, [255, 255, 255, 255]);

    rect_to_damage(
        Rect::new(sp.x - 3.0 * sf, sp.y - 3.0 * sf, 15.0 * sf, 20.0 * sf),
        3.0 * sf,
        phys_w,
        phys_h,
    )
}

fn draw_pan_grab_cursor(
    pixmap: &mut Pixmap,
    sp: Point,
    sf: f32,
    theme: &Theme,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    let arm = 10.5 * sf;
    let tip = 14.0 * sf;
    let arrow_sz = 4.6 * sf;
    let dirs = [(1.0_f32, 0.0_f32), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)];

    // High-contrast white halo shafts
    for (dx, dy) in dirs {
        draw_line(
            pixmap,
            sp,
            Point::new(sp.x + dx * arm, sp.y + dy * arm),
            [255, 255, 255, 240],
            3.4 * sf,
            None,
        );
    }
    // Crisp dark shafts + arrowheads
    for (dx, dy) in dirs {
        let end_base = Point::new(sp.x + dx * (tip - arrow_sz * 0.6), sp.y + dy * (tip - arrow_sz * 0.6));
        let end_tip = Point::new(sp.x + dx * tip, sp.y + dy * tip);
        draw_line(pixmap, sp, end_base, [24, 26, 32, 245], 1.6 * sf, None);
        draw_arrowhead(pixmap, sp, end_tip, arrow_sz + 2.0 * sf, [255, 255, 255, 240]);
        draw_arrowhead(pixmap, sp, end_tip, arrow_sz, [24, 26, 32, 245]);
    }
    // Central grab pivot dot
    fill_circle(pixmap, sp.x, sp.y, 3.6 * sf, [255, 255, 255, 245]);
    fill_circle(pixmap, sp.x, sp.y, 2.3 * sf, theme.accent);
    stroke_circle(pixmap, sp.x, sp.y, 2.3 * sf, [24, 26, 32, 235], 0.9 * sf, None);

    let extent = tip + 4.0 * sf;
    rect_to_damage(
        Rect::new(sp.x - extent, sp.y - extent, extent * 2.0, extent * 2.0),
        2.0,
        phys_w,
        phys_h,
    )
}

fn draw_pen_cursor_preview(
    pixmap: &mut Pixmap,
    sp: Point,
    s: f32,
    sf: f32,
    state: &RenderState<'_>,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    let extent = match state.pen_tool {
        PenToolKind::Pen => {
            let r = (state.pen_width * 0.5 * s).max(2.5 * sf);
            fill_circle(pixmap, sp.x, sp.y, r, with_alpha(state.pen_color, 210));
            stroke_circle(
                pixmap,
                sp.x,
                sp.y,
                r + sf,
                [255, 255, 255, 230],
                1.2 * sf,
                None,
            );
            stroke_circle(
                pixmap,
                sp.x,
                sp.y,
                r + 2.0 * sf,
                [24, 24, 28, 180],
                1.0 * sf,
                None,
            );
            r + 4.0 * sf
        }
        PenToolKind::Highlighter => {
            let r = (state.highlighter_width * 0.5 * s).max(4.0 * sf);
            fill_circle(
                pixmap,
                sp.x,
                sp.y,
                r,
                with_alpha(state.highlighter_color, 95),
            );
            stroke_circle(pixmap, sp.x, sp.y, r, [24, 24, 28, 140], 1.0 * sf, None);
            r + 3.0 * sf
        }
        PenToolKind::Eraser => {
            // Exact erasure area circle at radius eraser_radius * zoom * scale_factor
            let r = (state.eraser_radius * s).max(1.0);
            fill_circle(pixmap, sp.x, sp.y, r, [220, 60, 60, 32]);
            stroke_circle(pixmap, sp.x, sp.y, r, [24, 24, 28, 220], 1.5 * sf, None);
            if r > 1.8 * sf {
                stroke_circle(
                    pixmap,
                    sp.x,
                    sp.y,
                    r - 1.2 * sf,
                    [255, 255, 255, 235],
                    1.0 * sf,
                    None,
                );
            }
            let arm = (3.5 * sf).min((r * 0.5).max(2.0 * sf));
            draw_line(
                pixmap,
                Point::new(sp.x - arm, sp.y),
                Point::new(sp.x + arm, sp.y),
                [24, 24, 28, 210],
                1.2 * sf,
                None,
            );
            draw_line(
                pixmap,
                Point::new(sp.x, sp.y - arm),
                Point::new(sp.x, sp.y + arm),
                [24, 24, 28, 210],
                1.2 * sf,
                None,
            );
            r + 4.0 * sf
        }
        PenToolKind::Cursor => return draw_ui_pointer_cursor(pixmap, sp, sf, phys_w, phys_h),
        PenToolKind::Pan => return draw_pan_grab_cursor(pixmap, sp, sf, state.theme, phys_w, phys_h),
        PenToolKind::Shape(_)
        | PenToolKind::Select
        | PenToolKind::TextField
        | PenToolKind::Geometry => {
            let arm = 8.0 * sf;
            draw_line(
                pixmap,
                Point::new(sp.x - arm, sp.y),
                Point::new(sp.x + arm, sp.y),
                [255, 255, 255, 230],
                2.6 * sf,
                None,
            );
            draw_line(
                pixmap,
                Point::new(sp.x, sp.y - arm),
                Point::new(sp.x, sp.y + arm),
                [255, 255, 255, 230],
                2.6 * sf,
                None,
            );
            draw_line(
                pixmap,
                Point::new(sp.x - arm, sp.y),
                Point::new(sp.x + arm, sp.y),
                [24, 24, 28, 220],
                1.2 * sf,
                None,
            );
            draw_line(
                pixmap,
                Point::new(sp.x, sp.y - arm),
                Point::new(sp.x, sp.y + arm),
                [24, 24, 28, 220],
                1.2 * sf,
                None,
            );
            arm + 4.0 * sf
        }
        PenToolKind::Laser => {
            let r = 4.5 * sf;
            fill_circle(pixmap, sp.x, sp.y, r * 1.8, [255, 45, 55, 85]);
            fill_circle(pixmap, sp.x, sp.y, r, [255, 45, 55, 220]);
            fill_circle(pixmap, sp.x, sp.y, r * 0.45, [255, 245, 245, 255]);
            r * 2.0 + 3.0 * sf
        }
    };

    rect_to_damage(
        Rect::new(sp.x - extent, sp.y - extent, extent * 2.0, extent * 2.0),
        1.0,
        phys_w,
        phys_h,
    )
}

fn draw_pen_palette(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    draw_pen_palette_at(pixmap, font_atlas, logical_w, logical_h, sf, state, 0.0, 0.0);
}

#[allow(clippy::too_many_arguments)]
fn draw_pen_palette_at(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
    off_x: f32,
    off_y: f32,
) {
    let eff_folded = state.mode != RenderMode::Pen || state.toolbar_folded;
    let layout = compute_pen_palette_layout_full(
        logical_w.round().max(1.0) as u32,
        logical_h.round().max(1.0) as u32,
        state.toolbar_cols,
        state.toolbar_color_rows,
        state.toolbar_y_offset,
        eff_folded,
        state.palette_colors.len(),
    );
    let shift = |r: Rect| Rect::new(r.x + off_x, r.y + off_y, r.w, r.h);
    let panel = shift(scale_rect(layout.panel, sf));
    let theme = state.theme;

    // Folded minimal '>' tab docked at left-middle edge (Normal mode or folded Pen mode)
    if layout.folded {
        fill_rect(pixmap, panel, with_alpha(theme.window_bg, 238));
        stroke_rect(pixmap, panel, theme.border, 1.3 * sf, None);
        // Subtle 2px left accent bar
        fill_rect(
            pixmap,
            Rect::new(panel.x, panel.y, 2.0 * sf, panel.h),
            if state.mode == RenderMode::Pen {
                theme.accent
            } else {
                with_alpha(theme.accent, 175)
            },
        );
        let mx = panel.x + panel.w * 0.55;
        let my = panel.y + panel.h * 0.5;
        let ah = 4.2 * sf;
        stroke_sharp_poly(
            pixmap,
            &[(mx - ah * 0.55, my - ah), (mx + ah * 0.55, my), (mx - ah * 0.55, my + ah)],
            false,
            theme.fg,
            1.5 * sf,
        );
        return;
    }

    // Mango-rice sharp flat vertical toolbar: 0px border-radius, crisp 1.5px border, zero shadow
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 245));
    stroke_rect(pixmap, panel, theme.border, 1.5 * sf, None);

    // Header label ("PEN") + top-middle vertical drag-move grip
    let hdr = shift(scale_rect(layout.header, sf));
    let hdr_px = 9.5 * sf;
    let (hdr_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "PEN",
            hdr.x + 7.0 * sf,
            hdr.y + 6.0 * sf + (22.0 * sf + hdr_asc) * 0.5 - sf,
            hdr_px,
            theme.accent,
        );
    }
    let mg = shift(scale_rect(layout.move_grip, sf));
    let mg_cx = mg.x + mg.w * 0.5;
    let mg_cy = mg.y + mg.h * 0.5;
    let bar_w = (mg.w * 0.58).clamp(12.0 * sf, 28.0 * sf);
    for dy in [-2.5_f32, 2.5] {
        draw_sharp_line(
            pixmap,
            Point::new(mg_cx - bar_w * 0.5, mg_cy + dy * sf),
            Point::new(mg_cx + bar_w * 0.5, mg_cy + dy * sf),
            with_alpha(theme.fg_muted, 195),
            1.3 * sf,
        );
    }

    // Right-edge drag-resize grip strip (horizontal columns)
    let grip = shift(scale_rect(layout.resize_strip, sf));
    fill_rect(pixmap, grip, with_alpha(theme.surface, 185));
    draw_sharp_line(
        pixmap,
        Point::new(grip.x, grip.y + 4.0 * sf),
        Point::new(grip.x, grip.bottom() - 4.0 * sf),
        with_alpha(theme.border, 180),
        0.9 * sf,
    );
    let gx = grip.x + grip.w * 0.5;
    let gcy = grip.y + grip.h * 0.5;
    for dy in [-12.0_f32, 0.0, 12.0] {
        fill_rect(
            pixmap,
            Rect::new(gx - 1.0 * sf, gcy + dy * sf - 2.5 * sf, 2.0 * sf, 5.0 * sf),
            with_alpha(theme.fg_muted, 180),
        );
    }

    // Bottom-edge drag-resize grip strip (vertical color rows)
    let bgrip = shift(scale_rect(layout.resize_bottom_strip, sf));
    fill_rect(pixmap, bgrip, with_alpha(theme.surface, 185));
    draw_sharp_line(
        pixmap,
        Point::new(bgrip.x + 4.0 * sf, bgrip.y),
        Point::new(bgrip.right() - 4.0 * sf, bgrip.y),
        with_alpha(theme.border, 180),
        0.9 * sf,
    );
    let bcx = bgrip.x + bgrip.w * 0.5;
    let bcy = bgrip.y + bgrip.h * 0.5;
    for dx in [-12.0_f32, 0.0, 12.0] {
        fill_rect(
            pixmap,
            Rect::new(bcx + dx * sf - 2.5 * sf, bcy - 1.0 * sf, 5.0 * sf, 2.0 * sf),
            with_alpha(theme.fg_muted, 180),
        );
    }

    // Horizontal section dividers shared verbatim with layout
    let div_x0 = panel.x + 6.0 * sf;
    let div_x1 = grip.x - 4.0 * sf;
    for &div_y in &layout.dividers_y {
        let dy = div_y * sf + off_y;
        draw_sharp_line(
            pixmap,
            Point::new(div_x0, dy),
            Point::new(div_x1, dy),
            theme.border,
            sf,
        );
    }

    let (active_width, slider_lo, slider_hi) = match state.pen_tool {
        PenToolKind::Highlighter => (state.highlighter_width, 4.0_f32, 36.0_f32),
        PenToolKind::Eraser => (state.eraser_radius, 4.0_f32, 40.0_f32),
        _ => (state.pen_width, 0.5_f32, 14.0_f32),
    };

    for btn in &layout.buttons {
        let br = shift(scale_rect(btn.rect, sf));
        match btn.action {
            PaletteHit::ToggleFold => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
                let mx = br.x + br.w * 0.5;
                let my = br.y + br.h * 0.5;
                let ah = 3.6 * sf;
                stroke_sharp_poly(
                    pixmap,
                    &[(mx + ah * 0.5, my - ah), (mx - ah * 0.6, my), (mx + ah * 0.5, my + ah)],
                    false,
                    theme.fg,
                    1.4 * sf,
                );
            }
            PaletteHit::Tool(tool) => {
                let selected = state.pen_tool == tool;
                if selected {
                    fill_rect(pixmap, br, theme.surface);
                    stroke_rect(pixmap, br, theme.accent, 1.2 * sf, None);
                    fill_rect(
                        pixmap,
                        Rect::new(br.x, br.bottom() - 2.0 * sf, br.w, 2.0 * sf),
                        theme.accent,
                    );
                } else {
                    fill_rect(pixmap, br, with_alpha(theme.surface, 165));
                    stroke_rect(pixmap, br, with_alpha(theme.border, 150), 0.8 * sf, None);
                }
                draw_palette_tool_icon(pixmap, tool, br, selected, theme, sf);
            }
            PaletteHit::ColorIndex(idx) => {
                let col = state
                    .palette_colors
                    .get(idx)
                    .copied()
                    .unwrap_or([22, 24, 28, 255]);
                let swatch_col = [col[0], col[1], col[2], 255];
                let selected = idx == state.active_color_idx;
                fill_rect(pixmap, br, swatch_col);
                if selected {
                    let ring = Rect::new(
                        br.x - 1.2 * sf,
                        br.y - 1.2 * sf,
                        br.w + 2.4 * sf,
                        br.h + 2.4 * sf,
                    );
                    stroke_rect(pixmap, ring, theme.accent, 1.8 * sf, None);
                } else {
                    stroke_rect(pixmap, br, with_alpha(theme.border, 200), 0.8 * sf, None);
                }
            }
            PaletteHit::OpenStamps => {
                let open = state.extras.stamps_open;
                fill_rect(pixmap, br, if open { theme.surface } else { with_alpha(theme.surface, 165) });
                stroke_rect(
                    pixmap,
                    br,
                    if open { theme.accent } else { with_alpha(theme.border, 150) },
                    if open { 1.2 * sf } else { 0.8 * sf },
                    None,
                );
                let col = if open { theme.accent } else { theme.fg };
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let u = (br.w.min(br.h) * 0.036).max(0.5);
                let sw = (1.3 * sf).max(1.0);
                // Minimalist rubber stamp monochrome outline icon
                stroke_rect(
                    pixmap,
                    Rect::new(cx - 6.5 * u, cy + 1.5 * u, 13.0 * u, 4.2 * u),
                    col,
                    sw,
                    None,
                );
                draw_sharp_line(
                    pixmap,
                    Point::new(cx - 7.5 * u, cy + 7.2 * u),
                    Point::new(cx + 7.5 * u, cy + 7.2 * u),
                    col,
                    sw,
                );
                let handle = [
                    (cx - 2.2 * u, cy + 1.5 * u),
                    (cx - 1.8 * u, cy - 3.2 * u),
                    (cx - 3.4 * u, cy - 5.2 * u),
                    (cx - 2.0 * u, cy - 7.2 * u),
                    (cx + 2.0 * u, cy - 7.2 * u),
                    (cx + 3.4 * u, cy - 5.2 * u),
                    (cx + 1.8 * u, cy - 3.2 * u),
                    (cx + 2.2 * u, cy + 1.5 * u),
                ];
                stroke_sharp_poly(pixmap, &handle, false, col, sw);
            }
            PaletteHit::OpenColorPicker => {
                let open = state.color_picker_open;
                fill_rect(pixmap, br, if open { theme.accent } else { theme.surface });
                stroke_rect(
                    pixmap,
                    br,
                    if open { theme.accent } else { theme.border },
                    1.0 * sf,
                    None,
                );
                // Lean monochrome GTK4 eyedropper / pipette outline icon (no plus sign!)
                let ic = if open {
                    contrast_text(theme.accent)
                } else {
                    theme.fg
                };
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let u = (br.w.min(br.h) * 0.048).max(0.45);
                let sw = (1.25 * sf).max(1.0);
                let rot45 = |lx: f32, ly: f32| -> (f32, f32) {
                    let c = 0.707_106_77_f32;
                    let rx = lx * c + ly * c;
                    let ry = -lx * c + ly * c;
                    (cx + rx * u, cy + ry * u)
                };
                // Tapered pipette glass barrel + fine tip
                let tube = [
                    rot45(-8.4, 0.0),
                    rot45(-4.8, -1.9),
                    rot45(2.2, -1.9),
                    rot45(2.2, 1.9),
                    rot45(-4.8, 1.9),
                ];
                stroke_sharp_poly(pixmap, &tube, true, ic, sw);
                // Wide collar flange separating tube from squeeze bulb
                let fl0 = rot45(2.2, -3.7);
                let fl1 = rot45(2.2, 3.7);
                draw_sharp_line(pixmap, Point::new(fl0.0, fl0.1), Point::new(fl1.0, fl1.1), ic, sw * 1.1);
                // Squeeze bulb at top-right end
                let bulb = [
                    rot45(2.2, -2.4),
                    rot45(7.6, -2.4),
                    rot45(8.6, 0.0),
                    rot45(7.6, 2.4),
                    rot45(2.2, 2.4),
                ];
                stroke_sharp_poly(pixmap, &bulb, false, ic, sw);
            }
            PaletteHit::Width(w) => {
                let target_w = match state.pen_tool {
                    PenToolKind::Highlighter => (w * 5.0).clamp(8.0, 28.0),
                    PenToolKind::Eraser => (w * 4.0).clamp(5.0, 28.0),
                    _ => w,
                };
                let selected = (active_width - target_w).abs() < 0.35;
                if selected {
                    fill_rect(pixmap, br, theme.surface);
                    stroke_rect(pixmap, br, theme.accent, 1.2 * sf, None);
                } else {
                    fill_rect(pixmap, br, with_alpha(theme.surface, 165));
                    stroke_rect(pixmap, br, with_alpha(theme.border, 150), 0.8 * sf, None);
                }
                let bar_w = (br.w * 0.58).max(6.0 * sf);
                let bar_h = ((w * 0.95 + 0.6) * sf).clamp(1.5 * sf, 5.5 * sf);
                let bar_col = if selected { theme.accent } else { theme.fg };
                fill_rect(
                    pixmap,
                    Rect::new(
                        br.x + (br.w - bar_w) * 0.5,
                        br.y + (br.h - bar_h) * 0.5,
                        bar_w,
                        bar_h,
                    ),
                    bar_col,
                );
            }
            PaletteHit::WidthSlider => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 195));
                stroke_rect(pixmap, br, with_alpha(theme.border, 160), 0.8 * sf, None);
                // Continuous slider track + sharp fill + sharp rectangular thumb + numeric pt label
                let label = format!("{:.1}", active_width);
                let lbl_px = 8.5 * sf;
                let lbl_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &label, lbl_px);
                let track_x0 = br.x + 5.0 * sf;
                let track_x1 = (br.right() - lbl_w - 8.0 * sf).max(track_x0 + 18.0 * sf);
                let track_w = (track_x1 - track_x0).max(8.0 * sf);
                let track_h = 3.0 * sf;
                let ty = br.y + (br.h - track_h) * 0.5;
                fill_rect(pixmap, Rect::new(track_x0, ty, track_w, track_h), theme.border);
                let frac = ((active_width - slider_lo) / (slider_hi - slider_lo).max(0.1)).clamp(0.0, 1.0);
                fill_rect(pixmap, Rect::new(track_x0, ty, track_w * frac, track_h), theme.accent);
                let thumb_w = 5.0 * sf;
                let thumb_h = 12.0 * sf;
                let tx = (track_x0 + track_w * frac - thumb_w * 0.5)
                    .clamp(track_x0, track_x1 - thumb_w);
                fill_rect(
                    pixmap,
                    Rect::new(tx, br.y + (br.h - thumb_h) * 0.5, thumb_w, thumb_h),
                    theme.fg,
                );
                let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, lbl_px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &label,
                    br.right() - lbl_w - 4.0 * sf,
                    br.y + (br.h + asc) * 0.5 - sf,
                    lbl_px,
                    theme.fg_muted,
                );
            }
            PaletteHit::ResizeHandle | PaletteHit::ResizeBottomHandle | PaletteHit::MoveHandle => {}
            PaletteHit::Close => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 220));
                stroke_rect(pixmap, br, theme.border, 1.0 * sf, None);
                let size_px = 10.0 * sf;
                let lbl = "Done";
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, size_px);
                let (ascent, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, size_px);
                let cross_r = 2.8 * sf;
                let gap_x = 5.0 * sf;
                let total_w = cross_r * 2.0 + gap_x + tw;
                let x0 = br.x + (br.w - total_w) * 0.5;
                let cy = br.y + br.h * 0.5;
                let ccx = x0 + cross_r;
                draw_sharp_line(
                    pixmap,
                    Point::new(ccx - cross_r, cy - cross_r),
                    Point::new(ccx + cross_r, cy + cross_r),
                    theme.fg,
                    1.3 * sf,
                );
                draw_sharp_line(
                    pixmap,
                    Point::new(ccx + cross_r, cy - cross_r),
                    Point::new(ccx - cross_r, cy + cross_r),
                    theme.fg,
                    1.3 * sf,
                );
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    x0 + cross_r * 2.0 + gap_x,
                    br.y + (br.h + ascent) * 0.5 - sf,
                    size_px,
                    theme.fg,
                );
            }
        }
    }
}

/// Fast bilinear RGB fill for the HSV SV-square (exact HSV math without per-pixel `hsv_to_rgb_canvas`!).
fn fill_sv_square_fast(pixmap: &mut Pixmap, r: Rect, hue: f32) {
    let x0 = r.x.floor().max(0.0) as u32;
    let y0 = r.y.floor().max(0.0) as u32;
    let x1 = r.right().ceil().min(pixmap.width() as f32) as u32;
    let y1 = r.bottom().ceil().min(pixmap.height() as f32) as u32;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let (hr, hg, hb) = hsv_to_rgb_canvas(hue, 1.0, 1.0);
    let hr_f = hr as f32;
    let hg_f = hg as f32;
    let hb_f = hb as f32;
    let pw = pixmap.width() as usize;
    let inv_w = 1.0 / (x1 - x0).max(1) as f32;
    let inv_h = 1.0 / (y1 - y0).max(1) as f32;
    let data = pixmap.data_mut();
    for py in y0..y1 {
        let v = 1.0 - (py - y0) as f32 * inv_h;
        let base = v * 255.0;
        let dr = v * (hr_f - 255.0) * inv_w;
        let dg = v * (hg_f - 255.0) * inv_w;
        let db = v * (hb_f - 255.0) * inv_w;
        let mut cr = base;
        let mut cg = base;
        let mut cb = base;
        let row_start = (py as usize * pw + x0 as usize) * 4;
        let row_end = (py as usize * pw + x1 as usize) * 4;
        for px in data[row_start..row_end].chunks_exact_mut(4) {
            px[0] = (cr + 0.5) as u8;
            px[1] = (cg + 0.5) as u8;
            px[2] = (cb + 0.5) as u8;
            px[3] = 255;
            cr += dr;
            cg += dg;
            cb += db;
        }
    }
}

/// Fast row-fill for the vertical HSV hue bar.
fn fill_hue_bar_fast(pixmap: &mut Pixmap, r: Rect) {
    let x0 = r.x.floor().max(0.0) as u32;
    let y0 = r.y.floor().max(0.0) as u32;
    let x1 = r.right().ceil().min(pixmap.width() as f32) as u32;
    let y1 = r.bottom().ceil().min(pixmap.height() as f32) as u32;
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let pw = pixmap.width() as usize;
    let inv_h = 360.0 / (y1 - y0).max(1) as f32;
    let data = pixmap.data_mut();
    for py in y0..y1 {
        let (cr, cg, cb) = hsv_to_rgb_canvas((py - y0) as f32 * inv_h, 1.0, 1.0);
        let row_start = (py as usize * pw + x0 as usize) * 4;
        let row_end = (py as usize * pw + x1 as usize) * 4;
        let rgba = [cr, cg, cb, 255];
        for px in data[row_start..row_end].chunks_exact_mut(4) {
            px.copy_from_slice(&rgba);
        }
    }
}

/// Crisp sharp inline HSV Color Picker docked right beside the Pen toolbar.
/// Selecting a color live-replaces the currently active color slot and persists to `config.toml`.
fn draw_color_picker_popover(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = color_picker_hit_rects_full(
        logical_w.round().max(1.0) as u32,
        logical_h.round().max(1.0) as u32,
        state.toolbar_cols,
        state.toolbar_color_rows,
        state.toolbar_y_offset,
        state.palette_colors.len(),
    );
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, theme.window_bg);
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    let (hue, sat, val) = state.picker_hsv;
    let (pr, pg, pb) = hsv_to_rgb_canvas(hue, sat, val);

    // Header: live preview swatch + hex readout
    let pad = 10.0 * sf;
    let sw_rect = Rect::new(panel.x + pad, panel.y + pad, 20.0 * sf, 20.0 * sf);
    fill_rect(pixmap, sw_rect, [pr, pg, pb, 255]);
    stroke_rect(pixmap, sw_rect, theme.border, sf, None);
    let hex_str = format!("#{:02X}{:02X}{:02X}  slot {}", pr, pg, pb, state.active_color_idx + 1);
    let hdr_px = 10.0 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &hex_str,
            sw_rect.right() + 8.0 * sf,
            sw_rect.y + (sw_rect.h + asc) * 0.5 - sf,
            hdr_px,
            theme.fg,
        );
    }

    for hit in &hits {
        let r = scale_rect(hit.rect, sf);
        match hit.action {
            ColorPickerHit::SvSquare => {
                fill_sv_square_fast(pixmap, r, hue);
                stroke_rect(pixmap, r, theme.border, sf, None);
                // Crisp square reticle at (sat, 1 - val)
                let rx = r.x + sat.clamp(0.0, 1.0) * r.w;
                let ry = r.y + (1.0 - val.clamp(0.0, 1.0)) * r.h;
                let ret = Rect::new(rx - 4.0 * sf, ry - 4.0 * sf, 8.0 * sf, 8.0 * sf);
                stroke_rect(pixmap, ret, [255, 255, 255, 255], 1.5 * sf, None);
                stroke_rect(
                    pixmap,
                    Rect::new(ret.x - sf, ret.y - sf, ret.w + 2.0 * sf, ret.h + 2.0 * sf),
                    [0, 0, 0, 220],
                    sf,
                    None,
                );
            }
            ColorPickerHit::HueBar => {
                fill_hue_bar_fast(pixmap, r);
                stroke_rect(pixmap, r, theme.border, sf, None);
                let hy = r.y + (hue.clamp(0.0, 360.0) / 360.0) * r.h;
                let bar = Rect::new(r.x - 1.5 * sf, hy - 2.0 * sf, r.w + 3.0 * sf, 4.0 * sf);
                stroke_rect(pixmap, bar, [255, 255, 255, 255], 1.5 * sf, None);
            }
            ColorPickerHit::Apply => {
                fill_rect(pixmap, r, theme.accent);
                let lbl = "Save";
                let px = 10.0 * sf;
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
                let (b_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    r.x + (r.w - tw) * 0.5,
                    r.y + (r.h + b_asc) * 0.5 - sf,
                    px,
                    contrast_text(theme.accent),
                );
            }
            ColorPickerHit::Close => {
                fill_rect(pixmap, r, theme.surface);
                stroke_rect(pixmap, r, theme.border, sf, None);
                let lbl = "Cancel";
                let px = 10.0 * sf;
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
                let (b_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    r.x + (r.w - tw) * 0.5,
                    r.y + (r.h + b_asc) * 0.5 - sf,
                    px,
                    theme.fg,
                );
            }
        }
    }
}

fn hsv_to_rgb_canvas(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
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

fn draw_sharp_line(pixmap: &mut Pixmap, a: Point, b: Point, color: [u8; 4], width: f32) {
    let mut pb = PathBuilder::new();
    pb.move_to(a.x, a.y);
    pb.line_to(b.x, b.y);
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        let st = SkiaStroke {
            width,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

fn stroke_sharp_poly(pixmap: &mut Pixmap, pts: &[(f32, f32)], closed: bool, color: [u8; 4], width: f32) {
    if pts.len() < 2 {
        return;
    }
    let mut pb = PathBuilder::new();
    pb.move_to(pts[0].0, pts[0].1);
    for &(x, y) in &pts[1..] {
        pb.line_to(x, y);
    }
    if closed {
        pb.close();
    }
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        let st = SkiaStroke {
            width,
            line_join: LineJoin::Miter,
            line_cap: LineCap::Butt,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

/// Draws lean, minimalist single-color wireframe outline icons colored strictly from the
/// user's GTK 4.0 palette (`theme.fg` inactive, `theme.accent` selected). Zero cartoon fills.
fn draw_palette_tool_icon(
    pixmap: &mut Pixmap,
    tool: PenToolKind,
    br: Rect,
    selected: bool,
    theme: &Theme,
    sf: f32,
) {
    let cx = br.x + br.w * 0.5;
    let cy = br.y + br.h * 0.5;
    let u = (br.w.min(br.h) * 0.036).max(0.5);
    let col = if selected { theme.accent } else { theme.fg };
    let sw = (1.3 * sf).max(1.1);

    // Local rotated coordinate helper: -45 deg maps +x along top-right, +y down-right
    let rot45 = |lx: f32, ly: f32| -> (f32, f32) {
        let c = 0.707_106_77_f32;
        let rx = lx * c + ly * c;
        let ry = -lx * c + ly * c;
        (cx + rx * u, cy + ry * u)
    };

    match tool {
        PenToolKind::Cursor => {
            // Lean minimalist outline pointer arrow (Normal-mode cursor inside Pen mode)
            let arrow = [
                (cx - 4.4 * u, cy - 7.4 * u),
                (cx - 4.4 * u, cy + 6.4 * u),
                (cx - 0.6 * u, cy + 2.8 * u),
                (cx + 2.4 * u, cy + 7.4 * u),
                (cx + 4.4 * u, cy + 6.2 * u),
                (cx + 1.4 * u, cy + 1.6 * u),
                (cx + 5.8 * u, cy + 1.6 * u),
            ];
            stroke_sharp_poly(pixmap, &arrow, true, col, sw);
        }
        PenToolKind::Pen => {
            // Lean angled stylus/pen outline (single-color wireframe)
            let outline = [
                rot45(-8.8, 0.0),
                rot45(-4.2, -2.2),
                rot45(8.4, -2.2),
                rot45(8.4, 2.2),
                rot45(-4.2, 2.2),
            ];
            stroke_sharp_poly(pixmap, &outline, true, col, sw);
            let c0 = rot45(-4.2, -2.2);
            let c1 = rot45(-4.2, 2.2);
            draw_sharp_line(pixmap, Point::new(c0.0, c0.1), Point::new(c1.0, c1.1), col, sw * 0.85);
            let t0 = rot45(5.4, -2.2);
            let t1 = rot45(5.4, 2.2);
            draw_sharp_line(pixmap, Point::new(t0.0, t0.1), Point::new(t1.0, t1.1), col, sw * 0.85);
        }
        PenToolKind::Highlighter => {
            // Lean angled chisel marker outline + crisp underline stroke beneath tip
            let outline = [
                rot45(-8.8, 1.8),
                rot45(-7.4, -2.0),
                rot45(-4.2, -2.6),
                rot45(8.0, -2.6),
                rot45(8.0, 2.6),
                rot45(-4.2, 2.6),
            ];
            stroke_sharp_poly(pixmap, &outline, true, col, sw);
            let n0 = rot45(-4.2, -2.6);
            let n1 = rot45(-4.2, 2.6);
            draw_sharp_line(pixmap, Point::new(n0.0, n0.1), Point::new(n1.0, n1.1), col, sw * 0.85);
            draw_sharp_line(
                pixmap,
                Point::new(cx - 7.8 * u, cy + 7.2 * u),
                Point::new(cx + 7.8 * u, cy + 7.2 * u),
                col,
                sw * 1.15,
            );
        }
        PenToolKind::Eraser => {
            // Minimalist angled block outline with dividing seam + flat erase baseline
            let outline = [
                rot45(-7.2, -3.4),
                rot45(7.2, -3.4),
                rot45(7.2, 3.4),
                rot45(-7.2, 3.4),
            ];
            stroke_sharp_poly(pixmap, &outline, true, col, sw);
            let m0 = rot45(-0.5, -3.4);
            let m1 = rot45(-0.5, 3.4);
            draw_sharp_line(pixmap, Point::new(m0.0, m0.1), Point::new(m1.0, m1.1), col, sw * 0.85);
            draw_sharp_line(
                pixmap,
                Point::new(cx - 7.5 * u, cy + 7.2 * u),
                Point::new(cx + 7.5 * u, cy + 7.2 * u),
                col,
                sw * 0.85,
            );
        }
        PenToolKind::Pan => {
            // Lean 4-way directional move crosshair (crisp geometric outline)
            let arm = 7.4 * u;
            let ah = 2.6 * u;
            draw_sharp_line(
                pixmap,
                Point::new(cx - arm, cy),
                Point::new(cx + arm, cy),
                col,
                sw,
            );
            draw_sharp_line(
                pixmap,
                Point::new(cx, cy - arm),
                Point::new(cx, cy + arm),
                col,
                sw,
            );
            stroke_sharp_poly(
                pixmap,
                &[(cx - ah, cy - arm + ah), (cx, cy - arm), (cx + ah, cy - arm + ah)],
                false,
                col,
                sw,
            );
            stroke_sharp_poly(
                pixmap,
                &[(cx - ah, cy + arm - ah), (cx, cy + arm), (cx + ah, cy + arm - ah)],
                false,
                col,
                sw,
            );
            stroke_sharp_poly(
                pixmap,
                &[(cx - arm + ah, cy - ah), (cx - arm, cy), (cx - arm + ah, cy + ah)],
                false,
                col,
                sw,
            );
            stroke_sharp_poly(
                pixmap,
                &[(cx + arm - ah, cy - ah), (cx + arm, cy), (cx + arm - ah, cy + ah)],
                false,
                col,
                sw,
            );
        }
        PenToolKind::Select => {
            // Crisp dashed marquee outline with sharp corner squares
            let r = Rect::new(cx - 7.2 * u, cy - 5.8 * u, 14.4 * u, 11.6 * u);
            stroke_rect(
                pixmap,
                r,
                col,
                sw,
                StrokeDash::new(vec![2.8 * sf, 2.0 * sf], 0.0),
            );
            let hs = 2.6 * sf;
            for (hx, hy) in [
                (r.x, r.y),
                (r.right(), r.y),
                (r.x, r.bottom()),
                (r.right(), r.bottom()),
            ] {
                fill_rect(
                    pixmap,
                    Rect::new(hx - hs * 0.5, hy - hs * 0.5, hs, hs),
                    col,
                );
            }
        }
        PenToolKind::TextField => {
            // Crisp sharp boxed `T` wireframe outline icon (Add Text Field)
            let box_r = Rect::new(cx - 7.4 * u, cy - 6.0 * u, 14.8 * u, 12.0 * u);
            stroke_rect(pixmap, box_r, col, sw, None);
            draw_sharp_line(
                pixmap,
                Point::new(cx - 3.8 * u, cy - 3.0 * u),
                Point::new(cx + 3.8 * u, cy - 3.0 * u),
                col,
                sw * 1.05,
            );
            draw_sharp_line(
                pixmap,
                Point::new(cx, cy - 3.0 * u),
                Point::new(cx, cy + 3.6 * u),
                col,
                sw * 1.05,
            );
        }
        PenToolKind::Geometry => {
            // Crisp monochrome wireframe 45-45-90 Set Square with inner cutout & tick marks
            let outer = [
                (cx - 7.0 * u, cy - 6.8 * u),
                (cx + 7.2 * u, cy + 6.8 * u),
                (cx - 7.0 * u, cy + 6.8 * u),
            ];
            stroke_sharp_poly(pixmap, &outer, true, col, sw);
            let inner = [
                (cx - 4.4 * u, cy - 0.8 * u),
                (cx + 1.2 * u, cy + 4.4 * u),
                (cx - 4.4 * u, cy + 4.4 * u),
            ];
            stroke_sharp_poly(pixmap, &inner, true, col, sw * 0.8);
            for k in 1..=3 {
                let tx = cx - 7.0 * u + k as f32 * 3.1 * u;
                draw_sharp_line(
                    pixmap,
                    Point::new(tx, cy + 6.8 * u),
                    Point::new(tx, cy + 5.0 * u),
                    col,
                    sw * 0.75,
                );
            }
        }
        PenToolKind::Laser => {
            // Angled laser stylus emitting crisp starburst rays at the tip
            let body = [
                rot45(-3.2, -1.6),
                rot45(7.8, -1.6),
                rot45(7.8, 1.6),
                rot45(-3.2, 1.6),
            ];
            stroke_sharp_poly(pixmap, &body, true, col, sw);
            let tip = rot45(-5.8, 0.0);
            for &(rx, ry) in &[(-2.8, 0.0), (-1.8, -2.4), (-1.8, 2.4), (0.0, -2.6), (0.0, 2.6)] {
                let p = rot45(-5.8 + rx, ry);
                draw_sharp_line(pixmap, Point::new(tip.0, tip.1), Point::new(p.0, p.1), col, sw * 0.85);
            }
        }
        PenToolKind::Shape(QuickShapeTool::Line) => {
            let a = Point::new(cx - 6.8 * u, cy + 6.0 * u);
            let b = Point::new(cx + 6.8 * u, cy - 6.0 * u);
            draw_sharp_line(pixmap, a, b, col, sw * 1.05);
            let hs = 2.6 * sf;
            stroke_rect(pixmap, Rect::new(a.x - hs * 0.5, a.y - hs * 0.5, hs, hs), col, sw * 0.9, None);
            stroke_rect(pixmap, Rect::new(b.x - hs * 0.5, b.y - hs * 0.5, hs, hs), col, sw * 0.9, None);
        }
        PenToolKind::Shape(QuickShapeTool::Arrow) => {
            let a = Point::new(cx - 7.0 * u, cy + 6.2 * u);
            let b = Point::new(cx + 7.0 * u, cy - 6.2 * u);
            draw_sharp_line(pixmap, a, b, col, sw * 1.05);
            let dx = b.x - a.x;
            let dy = b.y - a.y;
            let len = (dx * dx + dy * dy).sqrt().max(1.0);
            let ux = dx / len;
            let uy = dy / len;
            let px = -uy;
            let py = ux;
            let ah = 4.8 * sf;
            let aw = 3.2 * sf;
            stroke_sharp_poly(
                pixmap,
                &[
                    (b.x - ux * ah + px * aw, b.y - uy * ah + py * aw),
                    (b.x, b.y),
                    (b.x - ux * ah - px * aw, b.y - uy * ah - py * aw),
                ],
                false,
                col,
                sw * 1.05,
            );
        }
        PenToolKind::Shape(QuickShapeTool::Rectangle) => {
            // Pure sharp hollow rectangle outline (0px radius, zero fill)
            let r = Rect::new(cx - 7.6 * u, cy - 5.4 * u, 15.2 * u, 10.8 * u);
            stroke_rect(pixmap, r, col, sw * 1.05, None);
        }
        PenToolKind::Shape(QuickShapeTool::RoundedRect) => {
            let r = Rect::new(cx - 7.6 * u, cy - 5.4 * u, 15.2 * u, 10.8 * u);
            stroke_rounded_rect(pixmap, r, 3.0 * u, col, sw * 1.05, None);
        }
        PenToolKind::Shape(QuickShapeTool::Ellipse) => {
            // Pure hollow ellipse outline (zero fill)
            let r = Rect::new(cx - 8.0 * u, cy - 5.4 * u, 16.0 * u, 10.8 * u);
            if let Some(path) = ellipse_path(r) {
                let sp = solid_paint(col);
                let st = SkiaStroke {
                    width: sw * 1.05,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &sp, &st, Transform::identity(), None);
            }
        }
        PenToolKind::Shape(QuickShapeTool::Triangle) => {
            // Crisp sharp hollow equilateral triangle outline
            let pts = [
                (cx, cy - 6.4 * u),
                (cx + 7.4 * u, cy + 5.8 * u),
                (cx - 7.4 * u, cy + 5.8 * u),
            ];
            stroke_sharp_poly(pixmap, &pts, true, col, sw * 1.05);
        }
        PenToolKind::Shape(QuickShapeTool::RightTriangle) => {
            let pts = [
                (cx - 6.8 * u, cy - 6.2 * u),
                (cx + 7.2 * u, cy + 5.8 * u),
                (cx - 6.8 * u, cy + 5.8 * u),
            ];
            stroke_sharp_poly(pixmap, &pts, true, col, sw * 1.05);
            // Tiny right-angle square indicator in bottom-left corner
            let sq = 2.8 * u;
            stroke_sharp_poly(
                pixmap,
                &[
                    (cx - 6.8 * u, cy + 5.8 * u - sq),
                    (cx - 6.8 * u + sq, cy + 5.8 * u - sq),
                    (cx - 6.8 * u + sq, cy + 5.8 * u),
                ],
                false,
                col,
                sw * 0.85,
            );
        }
        PenToolKind::Shape(QuickShapeTool::Diamond) => {
            let pts = [
                (cx, cy - 6.8 * u),
                (cx + 7.4 * u, cy),
                (cx, cy + 6.8 * u),
                (cx - 7.4 * u, cy),
            ];
            stroke_sharp_poly(pixmap, &pts, true, col, sw * 1.05);
        }
        PenToolKind::Shape(QuickShapeTool::Pentagon) => {
            let mut pts = [(0.0_f32, 0.0_f32); 5];
            for (i, slot) in pts.iter_mut().enumerate() {
                let ang = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 5.0;
                *slot = (cx + 7.2 * u * ang.cos(), cy + 7.0 * u * ang.sin() + 0.5 * u);
            }
            stroke_sharp_poly(pixmap, &pts, true, col, sw * 1.05);
        }
        PenToolKind::Shape(QuickShapeTool::Hexagon) => {
            let mut pts = [(0.0_f32, 0.0_f32); 6];
            for (i, slot) in pts.iter_mut().enumerate() {
                let ang = (i as f32) * std::f32::consts::TAU / 6.0;
                *slot = (cx + 7.6 * u * ang.cos(), cy + 6.6 * u * ang.sin());
            }
            stroke_sharp_poly(pixmap, &pts, true, col, sw * 1.05);
        }
        PenToolKind::Shape(QuickShapeTool::Star) => {
            let mut pts = [(0.0_f32, 0.0_f32); 10];
            for (i, slot) in pts.iter_mut().enumerate() {
                let ang = -std::f32::consts::FRAC_PI_2 + (i as f32) * std::f32::consts::TAU / 10.0;
                let r = if i % 2 == 0 { 7.4 * u } else { 3.2 * u };
                *slot = (cx + r * ang.cos(), cy + r * ang.sin() + 0.4 * u);
            }
            stroke_sharp_poly(pixmap, &pts, true, col, sw * 1.0);
        }
        PenToolKind::Shape(QuickShapeTool::CoordinateAxes) => {
            // Minimalist monochrome X/Y axes outline with open chevrons
            let y0 = Point::new(cx - 4.4 * u, cy + 7.2 * u);
            let y1 = Point::new(cx - 4.4 * u, cy - 7.4 * u);
            let x0 = Point::new(cx - 7.2 * u, cy + 4.4 * u);
            let x1 = Point::new(cx + 7.8 * u, cy + 4.4 * u);
            let ah = 2.4 * u;
            draw_sharp_line(pixmap, y0, y1, col, sw);
            stroke_sharp_poly(
                pixmap,
                &[(y1.x - ah, y1.y + ah), (y1.x, y1.y), (y1.x + ah, y1.y + ah)],
                false,
                col,
                sw,
            );
            draw_sharp_line(pixmap, x0, x1, col, sw);
            stroke_sharp_poly(
                pixmap,
                &[(x1.x - ah, x1.y - ah), (x1.x, x1.y), (x1.x - ah, x1.y + ah)],
                false,
                col,
                sw,
            );
        }
    }
}

fn draw_copen_panel(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let theme = state.theme;
    let proposals = state.doc.all_proposals();
    let header_h = 24.0_f32;
    let row_h = 22.0_f32;
    let max_panel_h = ((logical_h - STATUSLINE_HEIGHT) * 0.42).clamp(64.0, 240.0);
    let rows_needed = proposals.len().max(1);
    let panel_h = (header_h + rows_needed as f32 * row_h + 6.0).min(max_panel_h);
    let panel_y = (logical_h - STATUSLINE_HEIGHT - panel_h).max(0.0);
    let panel_rect = scale_rect(Rect::new(0.0, panel_y, logical_w, panel_h), sf);

    fill_rect(pixmap, panel_rect, with_alpha(theme.surface, 248));
    draw_line(
        pixmap,
        Point::new(0.0, panel_y * sf),
        Point::new(logical_w * sf, panel_y * sf),
        theme.border,
        1.5 * sf,
        None,
    );

    // Header
    let header_rect = scale_rect(Rect::new(0.0, panel_y, logical_w, header_h), sf);
    fill_rect(pixmap, header_rect, with_alpha(theme.window_bg, 220));
    let header_text = format!(
        "Proposals ({})  [Enter] jump  [a] accept  [x] reject  [q] close",
        proposals.len()
    );
    let size_px = 11.0 * sf;
    let (ascent, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, size_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &header_text,
            10.0 * sf,
            panel_y * sf + (header_h * sf + ascent) * 0.5 - sf,
            size_px,
            theme.fg_muted,
        );
    }

    if proposals.is_empty() {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "  (no pending AI proposals)",
            10.0 * sf,
            (panel_y + header_h) * sf + (row_h * sf + ascent) * 0.5 - sf,
            size_px,
            theme.fg_muted,
        );
        return;
    }

    let max_visible = ((panel_h - header_h - 4.0) / row_h).floor().max(1.0) as usize;
    let selected = state.copen_selected.min(proposals.len().saturating_sub(1));
    let scroll = if selected >= max_visible {
        selected + 1 - max_visible
    } else {
        0
    };

    for (vis_idx, prop) in proposals.iter().skip(scroll).take(max_visible).enumerate() {
        let abs_idx = scroll + vis_idx;
        let ry = panel_y + header_h + 2.0 + vis_idx as f32 * row_h;
        let rr = scale_rect(Rect::new(0.0, ry, logical_w, row_h), sf);
        if abs_idx == selected {
            fill_rect(pixmap, rr, theme.accent_tint);
            fill_rect(pixmap, scale_rect(Rect::new(0.0, ry, 3.0, row_h), sf), theme.accent);
        }
        let kind_tag = match prop.kind {
            ProposalKind::Fill { .. } => "FILL ",
            ProposalKind::Shape { .. } => "SHAPE",
        };
        let rationale_part = prop
            .rationale
            .as_deref()
            .filter(|r| !r.is_empty())
            .map(|r| format!("  -- {r}"))
            .unwrap_or_default();
        let line = format!(
            "p.{:<3} [{}] {}: {}{}",
            prop.page_index + 1,
            kind_tag,
            prop.label,
            prop.preview,
            rationale_part
        );
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &line,
            10.0 * sf,
            ry * sf + (row_h * sf + ascent) * 0.5 - sf,
            size_px,
            if abs_idx == selected {
                theme.fg
            } else {
                theme.fg_muted
            },
        );
    }
}

fn draw_command_suggestions(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let total = state.command_suggestions.len();
    if total == 0 {
        return;
    }
    let layout = compute_command_suggest_layout(logical_w, logical_h, total);
    let panel = scale_rect(layout.panel, sf);
    let header = scale_rect(layout.header, sf);
    let theme = state.theme;

    // Sharp flat GTK-themed command popup (0px border-radius, crisp border)
    fill_rect(pixmap, panel, with_alpha(theme.surface, 248));

    // Header bar
    fill_rect(pixmap, header, with_alpha(theme.window_bg, 245));
    draw_line(
        pixmap,
        Point::new(panel.x, header.bottom()),
        Point::new(panel.right(), header.bottom()),
        theme.border,
        sf,
        None,
    );

    let hdr_px = 9.5 * sf;
    let (hdr_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, hdr_px);
    let hdr_text = "Commands (Tab autofill · ↑/↓ select · Enter run)";
    let hdr_max_w = (header.w - 20.0 * sf).max(20.0 * sf);
    let hdr_clipped =
        truncate_text_to_width(font_atlas, FontFamilyHint::Sans, hdr_text, hdr_px, hdr_max_w);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            hdr_clipped,
            header.x + 10.0 * sf,
            header.y + (header.h + hdr_asc) * 0.5 - sf,
            hdr_px,
            theme.fg_muted,
        );
    }

    let visible = layout.row_rects.len();
    let selected = state.command_suggest_selected.min(total.saturating_sub(1));
    let scroll = if selected >= visible {
        selected + 1 - visible
    } else {
        0
    };

    let name_px = 11.0 * sf;
    let desc_px = 10.0 * sf;
    let (name_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, name_px);
    let (desc_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, desc_px);

    for (vis_idx, (item, row_logical)) in state
        .command_suggestions
        .iter()
        .skip(scroll)
        .take(visible)
        .zip(layout.row_rects.iter())
        .enumerate()
    {
        let abs_idx = scroll + vis_idx;
        let is_sel = abs_idx == selected;
        let rr = scale_rect(*row_logical, sf);
        if is_sel {
            fill_rect(pixmap, rr, theme.accent_tint);
            fill_rect(
                pixmap,
                Rect::new(rr.x, rr.y, 2.5 * sf, rr.h),
                theme.accent,
            );
        }

        let name_label = format!(":{}", item.name);
        let name_x = rr.x + 10.0 * sf;
        let name_baseline = rr.y + (rr.h + name_asc) * 0.5 - sf;
        let name_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &name_label, name_px);
        let usage_x = name_x + name_w + 6.0 * sf;
        let usage_w = if item.usage.is_empty() {
            0.0
        } else {
            measure_text_width(font_atlas, FontFamilyHint::Monospace, &item.usage, name_px)
        };

        let left_end = usage_x + usage_w;
        let desc_avail = (rr.right() - 10.0 * sf - left_end - 14.0 * sf).max(0.0);
        let desc_clipped = if !item.description.is_empty() && desc_avail > 24.0 * sf {
            truncate_text_to_width(
                font_atlas,
                FontFamilyHint::Sans,
                &item.description,
                desc_px,
                desc_avail,
            )
        } else {
            ""
        };
        let desc_w = if desc_clipped.is_empty() {
            0.0
        } else {
            measure_text_width(font_atlas, FontFamilyHint::Sans, desc_clipped, desc_px)
        };

        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &name_label,
            name_x,
            name_baseline,
            name_px,
            if is_sel { theme.accent } else { mix_rgb(theme.accent, theme.fg, 0.25) },
        );
        if !item.usage.is_empty() {
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &item.usage,
                usage_x,
                name_baseline,
                name_px,
                theme.fg_muted,
            );
        }
        if !desc_clipped.is_empty() {
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Sans,
                desc_clipped,
                rr.right() - 10.0 * sf - desc_w,
                rr.y + (rr.h + desc_asc) * 0.5 - sf,
                desc_px,
                if is_sel { theme.fg } else { theme.fg_muted },
            );
        }
    }

    // Crisp sharp outer border
    stroke_rect(pixmap, panel, theme.border, 1.5 * sf, None);
}

fn draw_statusline(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    draw_statusline_at(pixmap, font_atlas, logical_w, logical_h, sf, state, 0.0);
}

fn format_doc_tab_label(tab: &DocTabDisplay) -> String {
    let mut name = tab.title.clone();
    if name.chars().count() > 18 {
        let trunc: String = name.chars().take(16).collect();
        name = format!("{trunc}..");
    }
    let dirty_mark = if tab.dirty { "*" } else { "" };
    format!("{}: {name}{dirty_mark}", tab.index + 1)
}

fn statusline_tab_hit_rects_inner(
    font_atlas: &FontAtlas,
    _logical_w: f32,
    logical_h: f32,
    start_x: f32,
    max_x: f32,
    tabs: &[DocTabDisplay],
) -> Vec<StatusTabHitRect> {
    let y = (logical_h - STATUSLINE_HEIGHT).max(0.0);
    let size_px = 11.5;
    let mut out = Vec::with_capacity(tabs.len());
    let mut x = start_x;
    for tab in tabs {
        let lbl = format_doc_tab_label(tab);
        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &lbl, size_px);
        let w = tw + 16.0;
        if x + w > max_x && !out.is_empty() {
            break;
        }
        out.push(StatusTabHitRect {
            rect: Rect::new(x, y, w, STATUSLINE_HEIGHT),
            tab_index: tab.index,
        });
        x += w + 2.0;
    }
    out
}

/// Computes clickable logical screen-space hit rects for the Waybar-style open document tabs
/// in the bottom statusline.
pub fn statusline_tab_hit_rects(
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    mode: RenderMode,
    text_box_normal: bool,
    save_status: &str,
    tabs: &[DocTabDisplay],
) -> Vec<StatusTabHitRect> {
    if mode == RenderMode::Command || tabs.is_empty() {
        return Vec::new();
    }
    let size_px = 11.5;
    let mode_label = if mode == RenderMode::Normal && text_box_normal {
        "TEXT NORMAL"
    } else {
        mode.label()
    };
    let mut cur_x =
        measure_text_width(font_atlas, FontFamilyHint::Monospace, mode_label, size_px) + 14.0;
    if !save_status.is_empty() {
        let save_txt = format!(" {save_status}");
        let sw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &save_txt, size_px);
        cur_x += sw + 10.0;
    }
    cur_x += 4.0;
    let max_tabs_x = (logical_w * 0.62).max(cur_x + 120.0);
    statusline_tab_hit_rects_inner(font_atlas, logical_w, logical_h, cur_x, max_tabs_x, tabs)
}

#[allow(clippy::too_many_arguments)]
fn draw_statusline_at(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
    y_offset: f32,
) {
    let theme = state.theme;
    let y = (logical_h - STATUSLINE_HEIGHT).max(0.0) * sf + y_offset;
    let bar_h = STATUSLINE_HEIGHT * sf;
    let width_px = logical_w * sf;
    let bar = Rect::new(0.0, y, width_px, bar_h);
    fill_rect_replace(pixmap, bar, chrome_bar_bg(theme));
    draw_line(
        pixmap,
        Point::new(0.0, y),
        Point::new(width_px, y),
        theme.border,
        sf,
        None,
    );

    let size_px = 11.5 * sf;
    let (ascent, _desc, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, size_px);
    let baseline_y = y + (bar_h + ascent) * 0.5 - sf;

    if state.mode == RenderMode::Command {
        let raw = state.command_line.unwrap_or("");
        let cmd = if raw.starts_with(':') || raw.starts_with('/') {
            raw.to_string()
        } else {
            format!(":{raw}")
        };
        let cmd_x = 10.0 * sf;
        let cmd_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &cmd, size_px);
        let caret_x = cmd_x + cmd_w;
        {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &cmd,
                cmd_x,
                baseline_y,
                size_px,
                theme.fg,
            );
            if let Some(ghost) = state.command_autofill.filter(|g| !g.is_empty()) {
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    ghost,
                    caret_x,
                    baseline_y,
                    size_px,
                    theme.fg_muted,
                );
            }
        }
        draw_line(
            pixmap,
            Point::new(caret_x, (baseline_y - ascent).max(y + 2.0 * sf)),
            Point::new(caret_x, (baseline_y + 2.5 * sf).min(y + bar_h - 2.0 * sf)),
            theme.accent,
            1.6 * sf,
            None,
        );
        return;
    }

    // Mode badge
    let is_tb_norm = state.mode == RenderMode::Normal && state.extras.text_box_normal;
    let mode_bg = match state.mode {
        RenderMode::Normal if is_tb_norm => theme.accent,
        RenderMode::Normal => theme.surface,
        RenderMode::Navigate => theme.accent,
        RenderMode::Insert => theme.accent,
        RenderMode::Pen => theme.accent,
        RenderMode::Visual => theme.warning,
        RenderMode::Command => theme.surface,
    };
    let mode_fg = contrast_text(mode_bg);
    let mode_label = if is_tb_norm {
        "TEXT NORMAL"
    } else {
        state.mode.label()
    };
    let badge_w =
        measure_text_width(font_atlas, FontFamilyHint::Monospace, mode_label, size_px) + 14.0 * sf;
    let badge_rect = Rect::new(0.0, y, badge_w, bar_h);
    fill_rect(pixmap, badge_rect, mode_bg);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            mode_label,
            7.0 * sf,
            baseline_y,
            size_px,
            mode_fg,
        );
    }

    let mut cur_x = badge_w;

    // Persistent background save status (`Saving...` / `Saved`) right next to the mode badge (bottom-left)
    if !state.extras.save_status.is_empty() {
        let save_txt = format!(" {}", state.extras.save_status);
        let save_col = if state.extras.save_status.starts_with("Saving") {
            theme.warning
        } else {
            theme.accent
        };
        let sw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &save_txt, size_px);
        {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &save_txt,
                cur_x + 4.0 * sf,
                baseline_y,
                size_px,
                save_col,
            );
        }
        cur_x += sw + 10.0 * sf;
    }

    // Waybar-inspired sharp 0px clickable document tabs / buffers strip
    if !state.extras.doc_tabs.is_empty() {
        cur_x += 4.0 * sf;
        let max_tabs_x = (width_px * 0.62).max(cur_x + 120.0 * sf);
        let tab_hits = statusline_tab_hit_rects_inner(
            font_atlas,
            logical_w,
            logical_h,
            cur_x / sf,
            max_tabs_x / sf,
            state.extras.doc_tabs,
        );
        for (hit, tab) in tab_hits.iter().zip(state.extras.doc_tabs.iter()) {
            let tr = Rect::new(
                hit.rect.x * sf,
                y,
                hit.rect.w * sf,
                bar_h,
            );
            if tab.active {
                fill_rect(pixmap, tr, with_alpha(theme.surface, 225));
                // Waybar signature: sharp 2px bottom accent bar on active tab
                fill_rect(
                    pixmap,
                    Rect::new(tr.x, tr.bottom() - 2.0 * sf, tr.w, 2.0 * sf),
                    theme.accent,
                );
            }
            let lbl = format_doc_tab_label(tab);
            let fg = if tab.active {
                theme.accent
            } else if tab.dirty {
                theme.warning
            } else {
                theme.fg_muted
            };
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &lbl,
                tr.x + 8.0 * sf,
                baseline_y,
                size_px,
                fg,
            );
            cur_x = tr.right() + 2.0 * sf;
        }
        let total_pages = state.doc.page_count().max(1);
        let cur_page = (state.page_index + 1).min(total_pages);
        let zoom_pct = (state.zoom * 100.0).round() as i32;
        let layer_tag = if state.doc.layers.len() > 1 {
            format!("  [L: {}]", state.doc.active_layer().name)
        } else {
            String::new()
        };
        let meta = format!("  {cur_page}/{total_pages}  {zoom_pct}%{layer_tag}");
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &meta,
            cur_x,
            baseline_y,
            size_px,
            theme.fg_muted,
        );
    } else {
        // Fallback single-doc left status info: file name, page X/Y, zoom %, dirty indicator
        let fname = state
            .doc
            .pdf_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("untitled.pdf");
        let total_pages = state.doc.page_count().max(1);
        let cur_page = (state.page_index + 1).min(total_pages);
        let zoom_pct = (state.zoom * 100.0).round() as i32;
        let dirty_tag = if state.doc.dirty { " [+]" } else { "" };
        let layer_tag = if state.doc.layers.len() > 1 {
            format!("  [L: {}]", state.doc.active_layer().name)
        } else {
            String::new()
        };
        let left_info =
            format!("  {fname}{dirty_tag}  {cur_page}/{total_pages}  {zoom_pct}%{layer_tag}");
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &left_info,
            cur_x,
            baseline_y,
            size_px,
            theme.fg,
        );
    }

    // Right status info: pending Vim cmd, toast/warning, pending proposal count, scan status
    let mut right_x = width_px - 10.0 * sf;
    if !state.extras.pending_vim_cmd.is_empty() {
        let tw = measure_text_width(
            font_atlas,
            FontFamilyHint::Monospace,
            state.extras.pending_vim_cmd,
            size_px,
        );
        right_x -= tw;
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            state.extras.pending_vim_cmd,
            right_x,
            baseline_y,
            size_px,
            theme.accent,
        );
        right_x -= 12.0 * sf;
    }
    if state.extras.split_active {
        let txt = "[SPLIT]";
        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, txt, size_px);
        right_x -= tw;
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            txt,
            right_x,
            baseline_y,
            size_px,
            theme.fg_muted,
        );
        right_x -= 12.0 * sf;
    }

    let pending = state.doc.pending_proposal_count();
    if pending > 0 {
        let txt = format!("[{pending} prop]");
        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &txt, size_px);
        right_x -= tw;
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &txt,
            right_x,
            baseline_y,
            size_px,
            theme.accent,
        );
        right_x -= 12.0 * sf;
    }

    if !state.scan_status.is_empty() {
        let tw =
            measure_text_width(font_atlas, FontFamilyHint::Monospace, state.scan_status, size_px);
        right_x -= tw;
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            state.scan_status,
            right_x,
            baseline_y,
            size_px,
            theme.fg_muted,
        );
        right_x -= 12.0 * sf;
    }

    if let Some(toast) = state.status_toast {
        if !toast.is_empty() {
            let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, toast, size_px);
            right_x -= tw;
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                toast,
                right_x.max(badge_w + 180.0 * sf),
                baseline_y,
                size_px,
                theme.warning,
            );
        }
    }
}

/// Renders ONE unified full-width bottom statusline spanning `0..phys_w` directly into a BGRA
/// framebuffer (used in split-screen mode so the bottom bar runs seamlessly from left to right
/// with no seam at the split divider).
#[allow(clippy::too_many_arguments)]
pub fn draw_statusline_full_width_bgra(
    buf: &mut [u8],
    phys_w: u32,
    phys_h: u32,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    font_atlas: &FontAtlas,
    state: &RenderState<'_>,
) {
    let sb_y = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf)
        .floor()
        .clamp(0.0, phys_h.saturating_sub(1) as f32) as i32;
    let sb_h = (phys_h as i32 - sb_y).max(1) as u32;
    let Some(mut pm) = Pixmap::new(phys_w.max(1), sb_h) else {
        return;
    };
    draw_statusline_at(
        &mut pm,
        font_atlas,
        logical_w,
        logical_h,
        sf,
        state,
        -(sb_y as f32),
    );
    let mut bgra = vec![0u8; (phys_w as usize) * (sb_h as usize) * 4];
    rgba_to_bgra_slice(&mut bgra, pm.data());
    let target = clamp_damage(
        DamageRect::new(0, sb_y, phys_w as i32, sb_h as i32),
        phys_w,
        phys_h,
    );
    blit_bgra_buf_replace_rect(buf, phys_w, phys_h, &bgra, phys_w, sb_h, 0, sb_y, target);
}

fn draw_settings_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let theme = state.theme;
    let layout = compute_settings_layout(logical_w, logical_h, state.settings_rows.len());
    let panel = scale_rect(layout.panel, sf);
    let header = scale_rect(layout.header, sf);

    // Dim backdrop
    fill_rect(
        pixmap,
        Rect::new(0.0, 0.0, logical_w * sf, logical_h * sf),
        [0, 0, 0, 128],
    );

    // Sharp flat Mango-rice modal panel (0px border-radius, crisp 1.5px border, zero shadow)
    fill_rect(pixmap, panel, theme.window_bg);
    fill_rect(pixmap, header, theme.statusline_bg);
    stroke_rect(pixmap, panel, theme.border, 1.5 * sf, None);

    // Header
    let title_px = 14.5 * sf;
    let (title_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, title_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "Settings",
            header.x + 16.0 * sf,
            header.y + (header.h + title_asc) * 0.5 - sf,
            title_px,
            theme.fg,
        );
    }
    let hint_hdr = "j/k select  Enter cycle  s save  Esc close";
    let hdr_hint_px = 9.5 * sf;
    let hdr_hint_w = measure_text_width(font_atlas, FontFamilyHint::Sans, hint_hdr, hdr_hint_px);
    let (hh_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, hdr_hint_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            hint_hdr,
            (header.right() - 16.0 * sf - hdr_hint_w).max(header.x + 120.0 * sf),
            header.y + (header.h + hh_asc) * 0.5 - sf,
            hdr_hint_px,
            theme.fg_muted,
        );
    }
    draw_line(
        pixmap,
        Point::new(panel.x, header.bottom()),
        Point::new(panel.right(), header.bottom()),
        theme.border,
        sf,
        None,
    );

    // Selectable rows
    if state.settings_rows.is_empty() {
        let msg_px = 11.5 * sf;
        let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, msg_px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "No configurable settings.",
            panel.x + 16.0 * sf,
            header.bottom() + 26.0 * sf + asc * 0.5,
            msg_px,
            theme.fg_muted,
        );
    } else {
        let selected = state
            .settings_selected
            .min(state.settings_rows.len().saturating_sub(1));
        for (idx, (row, row_logical)) in state
            .settings_rows
            .iter()
            .zip(layout.row_rects.iter())
            .enumerate()
        {
            let rr = scale_rect(*row_logical, sf);
            let is_sel = idx == selected;
            if is_sel {
                fill_rect(pixmap, rr, theme.surface);
                stroke_rect(pixmap, rr, theme.accent, 1.2 * sf, None);
                fill_rect(
                    pixmap,
                    Rect::new(rr.x, rr.y, 3.0 * sf, rr.h),
                    theme.accent,
                );
            } else {
                fill_rect(pixmap, rr, with_alpha(theme.surface, 175));
                stroke_rect(pixmap, rr, with_alpha(theme.border, 120), 0.8 * sf, None);
            }

            // Right-side sharp rectangular value badge
            let val_px = 10.5 * sf;
            let val_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &row.value, val_px);
            let pill_pad_x = 9.0 * sf;
            let pill_w = (val_w + pill_pad_x * 2.0).min(rr.w * 0.45);
            let pill_h = (22.0 * sf).min(rr.h - 6.0 * sf).max(14.0 * sf);
            let pill = Rect::new(
                rr.right() - 10.0 * sf - pill_w,
                rr.y + (rr.h - pill_h) * 0.5,
                pill_w,
                pill_h,
            );
            let pill_bg = if is_sel {
                theme.accent
            } else {
                theme.window_bg
            };
            let pill_fg = if is_sel {
                contrast_text(theme.accent)
            } else {
                theme.fg
            };
            fill_rect(pixmap, pill, pill_bg);
            if !is_sel {
                stroke_rect(pixmap, pill, theme.border, 1.0 * sf, None);
            }
            let val_fitted = fit_font_size(
                font_atlas.font(FontFamilyHint::Monospace),
                &row.value,
                (pill.w - pill_pad_x).max(8.0 * sf),
                val_px,
                7.0 * sf,
            );
            let val_fw =
                measure_text_width(font_atlas, FontFamilyHint::Monospace, &row.value, val_fitted);
            let (val_asc, _d, _lh) =
                font_atlas.line_metrics(FontFamilyHint::Monospace, val_fitted);
            {
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &row.value,
                    pill.x + (pill.w - val_fw) * 0.5,
                    pill.y + (pill.h + val_asc) * 0.5 - sf,
                    val_fitted,
                    pill_fg,
                );
            }

            // Left-side label & hint subtitle
            let text_x = rr.x + 12.0 * sf;
            let text_max_w = (pill.x - text_x - 10.0 * sf).max(20.0 * sf);
            let lbl_px = 11.8 * sf;
            let lbl_fitted = fit_font_size(
                font_atlas.font(FontFamilyHint::Sans),
                &row.label,
                text_max_w,
                lbl_px,
                8.0 * sf,
            );
            let (lbl_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, lbl_fitted);
            let show_hint = !row.hint.is_empty() && rr.h >= 30.0 * sf;
            let lbl_baseline = if show_hint {
                rr.y + 6.0 * sf + lbl_asc
            } else {
                rr.y + (rr.h + lbl_asc) * 0.5 - sf
            };
            {
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    &row.label,
                    text_x,
                    lbl_baseline,
                    lbl_fitted,
                    theme.fg,
                );
            }
            if show_hint {
                let hint_px = 9.6 * sf;
                let hint_fitted = fit_font_size(
                    font_atlas.font(FontFamilyHint::Sans),
                    &row.hint,
                    text_max_w,
                    hint_px,
                    7.0 * sf,
                );
                let (h_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, hint_fitted);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    &row.hint,
                    text_x,
                    (lbl_baseline + 4.0 * sf + h_asc).min(rr.bottom() - 4.0 * sf),
                    hint_fitted,
                    theme.fg_muted,
                );
            }
        }
    }

    // Footer divider + buttons
    let footer_top = (layout.panel.bottom() - 52.0) * sf;
    draw_line(
        pixmap,
        Point::new(panel.x, footer_top),
        Point::new(panel.right(), footer_top),
        theme.border,
        sf,
        None,
    );

    let save_rect = scale_rect(layout.save_btn, sf);
    let close_rect = scale_rect(layout.close_btn, sf);

    fill_rect(pixmap, save_rect, theme.accent);
    stroke_rect(pixmap, save_rect, theme.accent, sf, None);
    let btn_px = 11.0 * sf;
    let save_label = "Save to config.toml";
    let save_tw = measure_text_width(font_atlas, FontFamilyHint::Sans, save_label, btn_px);
    let (btn_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, btn_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            save_label,
            save_rect.x + (save_rect.w - save_tw) * 0.5,
            save_rect.y + (save_rect.h + btn_asc) * 0.5 - sf,
            btn_px,
            contrast_text(theme.accent),
        );
    }

    fill_rect(pixmap, close_rect, theme.surface);
    stroke_rect(pixmap, close_rect, theme.border, sf, None);
    let close_label = "Close (Esc)";
    let close_tw = measure_text_width(font_atlas, FontFamilyHint::Sans, close_label, btn_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            close_label,
            close_rect.x + (close_rect.w - close_tw) * 0.5,
            close_rect.y + (close_rect.h + btn_asc) * 0.5 - sf,
            btn_px,
            theme.fg,
        );
    }
}

fn draw_help_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let theme = state.theme;
    let layout = compute_help_layout(logical_w, logical_h);
    let panel = scale_rect(layout.panel, sf);
    let header = scale_rect(layout.header, sf);
    let body = scale_rect(layout.body, sf);

    // Dim backdrop
    fill_rect(
        pixmap,
        Rect::new(0.0, 0.0, logical_w * sf, logical_h * sf),
        [0, 0, 0, 128],
    );

    // Sharp flat Mango-rice modal panel (0px border-radius, crisp border)
    fill_rect(pixmap, panel, theme.window_bg);
    fill_rect(pixmap, header, theme.statusline_bg);
    stroke_rect(pixmap, panel, theme.border, 1.5 * sf, None);

    // Header
    let title_px = 14.5 * sf;
    let (title_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, title_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "Covalence Help & Keybindings",
            header.x + 18.0 * sf,
            header.y + (header.h + title_asc) * 0.5 - sf,
            title_px,
            theme.fg,
        );
    }
    let hint_hdr = "j/k scroll · Esc/q close";
    let hdr_hint_px = 9.5 * sf;
    let hdr_hint_w = measure_text_width(font_atlas, FontFamilyHint::Sans, hint_hdr, hdr_hint_px);
    let (hh_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, hdr_hint_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            hint_hdr,
            (header.right() - 18.0 * sf - hdr_hint_w).max(header.x + 200.0 * sf),
            header.y + (header.h + hh_asc) * 0.5 - sf,
            hdr_hint_px,
            theme.fg_muted,
        );
    }
    draw_line(
        pixmap,
        Point::new(panel.x, header.bottom()),
        Point::new(panel.right(), header.bottom()),
        theme.border,
        sf,
        None,
    );

    // Scrollable body
    let total = state.help_lines.len();
    let row_h_px = HELP_ROW_H * sf;
    let visible_rows = (body.h / row_h_px).floor().max(1.0) as usize;
    let max_scroll = total.saturating_sub(visible_rows);
    let scroll = state.help_scroll.min(max_scroll);
    let needs_scrollbar = total > visible_rows;
    let content_right = if needs_scrollbar {
        body.right() - 14.0 * sf
    } else {
        body.right()
    };

    if total == 0 {
        let msg_px = 11.5 * sf;
        let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, msg_px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "No help entries available.",
            body.x,
            body.y + row_h_px * 0.5 + asc * 0.5,
            msg_px,
            theme.fg_muted,
        );
    } else {
        let heading_px = 11.5 * sf;
        let key_px = 10.0 * sf;
        let desc_px = 10.8 * sf;
        let (head_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, heading_px);
        let (key_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, key_px);
        let (desc_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, desc_px);
        let key_col_w = ((content_right - body.x) * 0.30).clamp(110.0 * sf, 190.0 * sf);

        for (vis_idx, line) in state
            .help_lines
            .iter()
            .skip(scroll)
            .take(visible_rows)
            .enumerate()
        {
            let ry = body.y + vis_idx as f32 * row_h_px;
            if line.is_heading {
                let heading_text = if !line.keys.trim().is_empty() {
                    line.keys.as_str()
                } else {
                    line.description.as_str()
                };
                {
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        heading_text,
                        body.x,
                        ry + row_h_px - 7.0 * sf - (row_h_px - head_asc) * 0.12,
                        heading_px,
                        theme.accent,
                    );
                }
                draw_line(
                    pixmap,
                    Point::new(body.x, ry + row_h_px - 3.0 * sf),
                    Point::new(content_right, ry + row_h_px - 3.0 * sf),
                    with_alpha(theme.accent, 115),
                    sf,
                    None,
                );
            } else {
                if !line.keys.is_empty() {
                    let pill_max_w = (key_col_w - 10.0 * sf).max(32.0 * sf);
                    let key_text = truncate_text_to_width(
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &line.keys,
                        key_px,
                        pill_max_w - 12.0 * sf,
                    );
                    let kw = measure_text_width(
                        font_atlas,
                        FontFamilyHint::Monospace,
                        key_text,
                        key_px,
                    );
                    let pill_w = (kw + 12.0 * sf).min(pill_max_w);
                    let pill_h = (17.5 * sf).min(row_h_px - 4.0 * sf);
                    let pill = Rect::new(
                        body.x,
                        ry + (row_h_px - pill_h) * 0.5,
                        pill_w,
                        pill_h,
                    );
                    fill_rect(pixmap, pill, with_alpha(theme.surface, 230));
                    stroke_rect(pixmap, pill, with_alpha(theme.accent, 140), 0.9 * sf, None);
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        key_text,
                        pill.x + (pill.w - kw) * 0.5,
                        pill.y + (pill.h + key_asc) * 0.5 - sf,
                        key_px,
                        theme.accent,
                    );
                }

                let desc_x = body.x + key_col_w;
                let desc_max_w = (content_right - desc_x).max(20.0 * sf);
                if !line.description.is_empty() {
                    let desc_clipped = truncate_text_to_width(
                        font_atlas,
                        FontFamilyHint::Sans,
                        &line.description,
                        desc_px,
                        desc_max_w,
                    );
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        desc_clipped,
                        desc_x,
                        ry + (row_h_px + desc_asc) * 0.5 - sf,
                        desc_px,
                        theme.fg,
                    );
                }
            }
        }
    }

    // Sharp rectangular scrollbar indicator
    if needs_scrollbar {
        let track_w = 5.0 * sf;
        let track = Rect::new(body.right() - track_w, body.y, track_w, body.h);
        fill_rect(pixmap, track, with_alpha(theme.border, 95));
        let ratio = visible_rows as f32 / total as f32;
        let thumb_h = (body.h * ratio).clamp(24.0 * sf, body.h);
        let travel = (body.h - thumb_h).max(0.0);
        let frac = if max_scroll > 0 {
            scroll as f32 / max_scroll as f32
        } else {
            0.0
        };
        let thumb = Rect::new(track.x, track.y + travel * frac, track_w, thumb_h);
        fill_rect(pixmap, thumb, with_alpha(theme.accent, 220));
    }

    // Footer divider + [Close (Esc)] button
    let footer_top = (layout.panel.bottom() - HELP_FOOTER_H) * sf;
    draw_line(
        pixmap,
        Point::new(panel.x, footer_top),
        Point::new(panel.right(), footer_top),
        theme.border,
        sf,
        None,
    );

    let close_rect = scale_rect(layout.close_btn, sf);
    fill_rect(pixmap, close_rect, theme.surface);
    stroke_rect(pixmap, close_rect, theme.border, sf, None);
    let btn_px = 11.0 * sf;
    let close_label = "Close (Esc)";
    let close_tw = measure_text_width(font_atlas, FontFamilyHint::Sans, close_label, btn_px);
    let (btn_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, btn_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            close_label,
            close_rect.x + (close_rect.w - close_tw) * 0.5,
            close_rect.y + (close_rect.h + btn_asc) * 0.5 - sf,
            btn_px,
            theme.fg,
        );
    }
}

#[inline]
fn to_color(c: [u8; 4]) -> Color {
    Color::from_rgba8(c[0], c[1], c[2], c[3])
}

#[inline]
fn solid_paint(c: [u8; 4]) -> Paint<'static> {
    Paint {
        shader: Shader::SolidColor(to_color(c)),
        anti_alias: true,
        ..Default::default()
    }
}

#[inline]
fn chrome_bar_bg(theme: &Theme) -> [u8; 4] {
    theme.canvas_bg
}

fn fill_rect(pixmap: &mut Pixmap, rect: Rect, color: [u8; 4]) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    if let Some(sr) = SkiaRect::from_xywh(rect.x, rect.y, rect.w, rect.h) {
        let paint = solid_paint(color);
        pixmap.fill_rect(sr, &paint, Transform::identity(), None);
    }
}

/// Fills a rectangle using `BlendMode::Source` (direct replacement) so system-wide Wayland alpha
/// is preserved verbatim instead of blending over opaque PDF content underneath.
fn fill_rect_replace(pixmap: &mut Pixmap, rect: Rect, color: [u8; 4]) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    if let Some(sr) = SkiaRect::from_xywh(rect.x, rect.y, rect.w, rect.h) {
        let mut paint = solid_paint(color);
        paint.blend_mode = BlendMode::Source;
        pixmap.fill_rect(sr, &paint, Transform::identity(), None);
    }
}

fn stroke_rect(
    pixmap: &mut Pixmap,
    rect: Rect,
    color: [u8; 4],
    width: f32,
    dash: Option<StrokeDash>,
) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    if let Some(sr) = SkiaRect::from_xywh(rect.x, rect.y, rect.w, rect.h) {
        let path = PathBuilder::from_rect(sr);
        let paint = solid_paint(color);
        let st = SkiaStroke {
            width,
            line_join: LineJoin::Miter,
            dash,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

fn rounded_rect_path(rect: Rect, radius: f32) -> Option<SkiaPath> {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return None;
    }
    let r = radius.clamp(0.0, rect.w.min(rect.h) * 0.5);
    if r <= 0.25 {
        return SkiaRect::from_xywh(rect.x, rect.y, rect.w, rect.h).map(PathBuilder::from_rect);
    }
    let k = 0.552_284_8_f32 * r;
    let x0 = rect.x;
    let y0 = rect.y;
    let x1 = rect.right();
    let y1 = rect.bottom();

    let mut pb = PathBuilder::new();
    pb.move_to(x0 + r, y0);
    pb.line_to(x1 - r, y0);
    pb.cubic_to(x1 - r + k, y0, x1, y0 + r - k, x1, y0 + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - r + k, x1 - r + k, y1, x1 - r, y1);
    pb.line_to(x0 + r, y1);
    pb.cubic_to(x0 + r - k, y1, x0, y1 - r + k, x0, y1 - r);
    pb.line_to(x0, y0 + r);
    pb.cubic_to(x0, y0 + r - k, x0 + r - k, y0, x0 + r, y0);
    pb.close();
    pb.finish()
}

fn ellipse_path(rect: Rect) -> Option<SkiaPath> {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return None;
    }
    let cx = rect.x + rect.w * 0.5;
    let cy = rect.y + rect.h * 0.5;
    let rx = rect.w * 0.5;
    let ry = rect.h * 0.5;
    let kx = rx * 0.552_284_8_f32;
    let ky = ry * 0.552_284_8_f32;

    let mut pb = PathBuilder::new();
    pb.move_to(cx, cy - ry);
    pb.cubic_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
    pb.cubic_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
    pb.cubic_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
    pb.cubic_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
    pb.close();
    pb.finish()
}

fn fill_rounded_rect(pixmap: &mut Pixmap, rect: Rect, radius: f32, color: [u8; 4]) {
    if let Some(path) = rounded_rect_path(rect, radius) {
        let paint = solid_paint(color);
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_rounded_rect(
    pixmap: &mut Pixmap,
    rect: Rect,
    radius: f32,
    color: [u8; 4],
    width: f32,
    dash: Option<StrokeDash>,
) {
    if let Some(path) = rounded_rect_path(rect, radius) {
        let paint = solid_paint(color);
        let st = SkiaStroke {
            width,
            line_join: LineJoin::Round,
            dash,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

fn fill_circle(pixmap: &mut Pixmap, cx: f32, cy: f32, r: f32, color: [u8; 4]) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r.max(0.25)) {
        let paint = solid_paint(color);
        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_circle(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    r: f32,
    color: [u8; 4],
    width: f32,
    dash: Option<StrokeDash>,
) {
    if let Some(path) = PathBuilder::from_circle(cx, cy, r.max(0.25)) {
        let paint = solid_paint(color);
        let st = SkiaStroke {
            width,
            dash,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

fn draw_line(
    pixmap: &mut Pixmap,
    a: Point,
    b: Point,
    color: [u8; 4],
    width: f32,
    dash: Option<StrokeDash>,
) {
    let mut pb = PathBuilder::new();
    pb.move_to(a.x, a.y);
    pb.line_to(b.x, b.y);
    if let Some(path) = pb.finish() {
        let paint = solid_paint(color);
        let st = SkiaStroke {
            width,
            line_cap: LineCap::Round,
            dash,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }
}

/// Returns the hover tooltip label for any Pen toolbar button (hotkey, shape name, or `#RRGGBB` color).
fn palette_button_tooltip(action: PaletteHit, colors: &[[u8; 4]]) -> Option<String> {
    match action {
        PaletteHit::Tool(t) => Some(t.tooltip().to_string()),
        PaletteHit::ColorIndex(idx) => {
            let c = colors.get(idx).copied().unwrap_or([22, 24, 28, 255]);
            if idx < 9 {
                Some(format!("Color {} [{}]  #{:02X}{:02X}{:02X}", idx + 1, idx + 1, c[0], c[1], c[2]))
            } else {
                Some(format!("Color {}  #{:02X}{:02X}{:02X}", idx + 1, c[0], c[1], c[2]))
            }
        }
        PaletteHit::Width(w) => Some(format!("Width {:.1}pt  ([ / ])", w)),
        PaletteHit::WidthSlider => Some("Drag width  ([ / ])".to_string()),
        PaletteHit::ToggleFold => Some("Fold / Unfold [\\]".to_string()),
        PaletteHit::OpenColorPicker => Some("Color Picker (HSV)".to_string()),
        PaletteHit::OpenStamps => Some("Stamps & Signatures (:stamps)".to_string()),
        PaletteHit::MoveHandle => Some("Drag vertically to move bar".to_string()),
        PaletteHit::ResizeHandle => Some("Drag right to show more color columns".to_string()),
        PaletteHit::ResizeBottomHandle => Some("Drag down to show more color rows".to_string()),
        PaletteHit::Close => Some("Exit Pen / Reset to Cursor [Esc]".to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_palette_tooltip(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    btn_rect_logical: Rect,
    text: &str,
    logical_w: f32,
    logical_h: f32,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    let px = 9.5 * sf;
    let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, text, px);
    let pad_x = 6.0 * sf;
    let box_w = tw + pad_x * 2.0;
    let box_h = 20.0 * sf;
    let mut bx = (btn_rect_logical.right() + 8.0) * sf;
    let max_x = (logical_w * sf - box_w - 6.0 * sf).max(4.0 * sf);
    if bx > max_x {
        bx = max_x;
    }
    let usable_h_px = (logical_h - STATUSLINE_HEIGHT).max(24.0) * sf;
    let by = ((btn_rect_logical.y + btn_rect_logical.h * 0.5) * sf - box_h * 0.5)
        .clamp(4.0 * sf, (usable_h_px - box_h - 4.0 * sf).max(4.0 * sf));
    let r = Rect::new(bx, by, box_w, box_h);
    fill_rect(pixmap, r, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, r, theme.accent, 1.2 * sf, None);
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            text,
            r.x + pad_x,
            r.y + (r.h + asc) * 0.5 - sf,
            px,
            theme.fg,
        );
    }
    rect_to_damage(r, 3.0 * sf, phys_w, phys_h)
}

/// Draws crisp red (spelling) and amber (grammar) underlines under flagged words in a text field.
#[allow(clippy::too_many_arguments)]
fn draw_field_grammar_underlines(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &str,
    rect: Rect,
    pad_x: f32,
    font_px: f32,
    lang: CheckLanguage,
    sf: f32,
) {
    let issues = check_text(text, lang);
    if issues.is_empty() {
        return;
    }
    let max_text_w = (rect.w - pad_x * 2.0).max(2.0 * sf);
    let (asc, _desc, line_h) = font_atlas.line_metrics(family, font_px);
    let first_line = text.lines().next().unwrap_or(text);
    let baseline_y = if text.contains('\n') || rect.h >= line_h * 2.0 {
        rect.y + 2.5 * sf + asc
    } else {
        rect.bottom() - ((rect.h - asc) * 0.42).max(1.5 * sf)
    };
    let uy = (baseline_y + 1.8 * sf).min(rect.bottom() - sf);
    let first_chars: Vec<char> = first_line.chars().collect();
    for iss in issues.iter().take(12) {
        if iss.start_char >= first_chars.len() {
            continue;
        }
        let end_c = iss.end_char.min(first_chars.len());
        if end_c <= iss.start_char {
            continue;
        }
        let before: String = first_chars[..iss.start_char].iter().collect();
        let upto: String = first_chars[..end_c].iter().collect();
        let x0 = rect.x + pad_x + measure_text_width(font_atlas, family, &before, font_px);
        let x1 = rect.x + pad_x + measure_text_width(font_atlas, family, &upto, font_px);
        let cx0 = x0.min(rect.x + pad_x + max_text_w);
        let cx1 = x1.min(rect.x + pad_x + max_text_w);
        if cx1 > cx0 + 1.0 {
            let col = match iss.kind {
                IssueKind::Spelling => [225, 52, 62, 225],
                IssueKind::Grammar => [232, 162, 24, 225],
            };
            let dash = StrokeDash::new(vec![2.2 * sf, 1.4 * sf], 0.0);
            draw_line(
                pixmap,
                Point::new(cx0, uy),
                Point::new(cx1, uy),
                col,
                1.3 * sf,
                dash,
            );
        }
    }
}

/// Shows a crisp editor-only preview card of the original handwritten strokes whenever hovering
/// or selecting a field converted from handwriting (`handwritten_source.is_some()`).
/// NEVER exported to shareable PDFs.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn draw_font_dropdown(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    anchor: Rect,
    families: &[String],
    scroll: usize,
    active_family: &str,
    cursor_screen_pos: Option<Point>,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let (panel_l, hits) = font_dropdown_hit_rects(logical_w, logical_h, anchor, families, scroll);
    let panel = scale_rect(panel_l, sf);
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, panel, theme.accent, 1.4 * sf, None);

    let hdr_px = 8.8 * sf;
    let (hasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    {
        let title = format!("FONTS ({})", families.len());
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &title,
            panel.x + 6.0 * sf,
            panel.y + 10.0 * sf + hasc * 0.45,
            hdr_px,
            theme.accent,
        );
    }
    draw_sharp_line(
        pixmap,
        Point::new(panel.x + 2.0 * sf, panel.y + 20.0 * sf),
        Point::new(panel.right() - 2.0 * sf, panel.y + 20.0 * sf),
        theme.border,
        0.8 * sf,
    );

    let row_px = 10.0 * sf;
    let (rasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, row_px);
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        let hovered = cursor_screen_pos.is_some_and(|cp| hit.rect.contains_point(cp));
        match hit.action {
            FontDropdownHit::Close => {
                if hovered {
                    fill_rect(pixmap, br, theme.accent);
                }
                let ic = if hovered {
                    contrast_text(theme.accent)
                } else {
                    theme.fg_muted
                };
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let r = 3.0 * sf;
                draw_sharp_line(pixmap, Point::new(cx - r, cy - r), Point::new(cx + r, cy + r), ic, 1.2 * sf);
                draw_sharp_line(pixmap, Point::new(cx + r, cy - r), Point::new(cx - r, cy + r), ic, 1.2 * sf);
            }
            FontDropdownHit::PickFamily(idx) => {
                let Some(fam) = families.get(idx) else {
                    continue;
                };
                let active = fam.eq_ignore_ascii_case(active_family);
                if active {
                    fill_rect(pixmap, br, theme.accent);
                } else if hovered {
                    fill_rect(pixmap, br, with_alpha(theme.accent, 52));
                }
                let fg = if active {
                    contrast_text(theme.accent)
                } else {
                    theme.fg
                };
                let clipped = truncate_text_to_width(
                    font_atlas,
                    FontFamilyHint::Sans,
                    fam,
                    row_px,
                    (br.w - 10.0 * sf).max(16.0 * sf),
                );
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    clipped,
                    br.x + 5.0 * sf,
                    br.y + (br.h + rasc) * 0.5 - sf,
                    row_px,
                    fg,
                );
            }
        }
    }

    // Crisp right-edge scroll track thumb if more fonts exist than fit on screen
    let max_visible = 10usize;
    if families.len() > max_visible {
        let track_x = panel.right() - 4.0 * sf;
        let track_y = panel.y + 24.0 * sf;
        let track_h = (panel.h - 28.0 * sf).max(12.0 * sf);
        let frac = (max_visible as f32 / families.len() as f32).clamp(0.08, 1.0);
        let thumb_h = (track_h * frac).max(12.0 * sf);
        let max_scroll = families.len().saturating_sub(max_visible).max(1);
        let pos_t = (scroll.min(max_scroll) as f32 / max_scroll as f32).clamp(0.0, 1.0);
        let thumb_y = track_y + pos_t * (track_h - thumb_h);
        fill_rect(pixmap, Rect::new(track_x, thumb_y, 2.5 * sf, thumb_h), theme.accent);
    }

    Some(rect_to_damage(panel, 4.0 * sf, phys_w, phys_h))
}

/// Computes a collision-free logical screen rectangle for a floating preview card
/// (such as "Original Handwriting" or "Detected Equation") anchored to `field_logical`,
/// avoiding `field_logical` (including its top move/delete handles), any active Quick Action Bar
/// (`avoid_rects`), and docked UI chrome `[left_bound, right_bound]`.
pub fn handwritten_source_preview_rect(
    logical_w: f32,
    logical_h: f32,
    field_logical: Rect,
    card_w: f32,
    card_h: f32,
    avoid_rects: &[Rect],
    left_bound: f32,
    right_bound: f32,
) -> Rect {
    let min_x = left_bound.max(8.0);
    let max_x = (right_bound.min(logical_w - 8.0) - card_w).max(min_x);
    let min_y = 8.0_f32;
    let usable_h = (logical_h - STATUSLINE_HEIGHT - 8.0).max(min_y + card_h);
    let max_y = (usable_h - card_h).max(min_y);

    // Reserve space for the field itself + its 14px top handles (move grip + delete `x`) + 6px bottom resize
    let field_guard = Rect::from_ltrb(
        field_logical.x - 4.0,
        field_logical.y - 16.0,
        field_logical.right() + 4.0,
        field_logical.bottom() + 6.0,
    );

    let overlap_area = |a: Rect, b: Rect| -> f32 {
        let ox = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
        let oy = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
        ox * oy
    };
    let total_penalty = |cand: Rect| -> f32 {
        let mut pen = overlap_area(cand, field_guard) * 4.0;
        for &ar in avoid_rects {
            // Heavy penalty for overlapping interactive Quick Action buttons!
            pen += overlap_area(cand, ar.inflate(3.0)) * 20.0;
        }
        pen
    };

    let base_x = field_logical.x.clamp(min_x, max_x);
    let highest_top = avoid_rects
        .iter()
        .fold(field_guard.y, |acc, r| acc.min(r.y));
    let lowest_bot = avoid_rects
        .iter()
        .fold(field_guard.bottom(), |acc, r| acc.max(r.bottom()));

    // Candidate order:
    // 1. If there is an avoid rect (e.g., Quick Action Bar) above the field, try BELOW first!
    // 2. Otherwise try ABOVE first, then BELOW.
    // 3. Also consider ABOVE the avoid rect, RIGHT of the field, and LEFT of the field.
    let qa_above = avoid_rects
        .iter()
        .any(|r| r.bottom() <= field_logical.y + 4.0);
    let cand_below = Rect::new(base_x, (field_logical.bottom() + 10.0).clamp(min_y, max_y), card_w, card_h);
    let cand_below_all = Rect::new(base_x, (lowest_bot + 8.0).clamp(min_y, max_y), card_w, card_h);
    let cand_above = Rect::new(base_x, (highest_top - card_h - 8.0).clamp(min_y, max_y), card_w, card_h);
    let cand_right = Rect::new(
        (field_logical.right() + 12.0).clamp(min_x, max_x),
        field_logical.y.clamp(min_y, max_y),
        card_w,
        card_h,
    );
    let cand_left = Rect::new(
        (field_logical.x - card_w - 12.0).clamp(min_x, max_x),
        field_logical.y.clamp(min_y, max_y),
        card_w,
        card_h,
    );

    let candidates = if qa_above {
        [cand_below, cand_below_all, cand_above, cand_right, cand_left]
    } else {
        [cand_above, cand_below, cand_below_all, cand_right, cand_left]
    };

    let mut best = candidates[0];
    let mut best_pen = total_penalty(best);
    if best_pen == 0.0 {
        return best;
    }
    for &c in &candidates[1..] {
        let p = total_penalty(c);
        if p == 0.0 {
            return c;
        }
        if p < best_pen {
            best = c;
            best_pen = p;
        }
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn draw_handwritten_source_preview(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    vp: ViewportTransform,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
    hovering_palette: bool,
    active_qa_panel: Option<Rect>,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    // Prefer focused field, otherwise field currently hovered (when not over palette)
    let has_preview = |f: &FillableField| -> bool {
        f.handwritten_source.as_ref().is_some_and(|s| !s.is_empty())
            || f.prompt
                .as_deref()
                .is_some_and(|p| p.starts_with("detected_math:"))
    };
    let target = state
        .focused_field
        .and_then(|fid| {
            state
                .doc
                .pages
                .get(state.page_index)?
                .find_field(fid)
                .filter(|f| has_preview(f))
                .map(|f| (state.page_index, f))
        })
        .or_else(|| {
            if hovering_palette {
                return None;
            }
            let hpos = state.hover_pos?;
            state
                .doc
                .pages
                .get(state.hover_page_index)?
                .active_fields()
                .into_iter()
                .find(|f| f.rect.contains_point(hpos) && has_preview(f))
                .map(|f| (state.hover_page_index, f))
        })?;

    let (pidx, field) = target;
    let proj = PageProjector::for_page(vp, state.doc, pidx, sf);
    let field_px = proj.rect(field.rect);
    let inv_sf = 1.0 / sf.max(0.5);
    let field_logical = Rect::new(
        field_px.x * inv_sf,
        field_px.y * inv_sf,
        field_px.w * inv_sf,
        field_px.h * inv_sf,
    );

    let (left_bound, right_bound) = if state.extras.use_docked_chrome {
        let (lr, _) = left_rail_panel_and_tab_rects(logical_w, logical_h, state.toolbar_folded);
        let (ri, _) = right_inspector_panel_and_tab_rects(
            logical_w,
            logical_h,
            state.extras.right_panel_folded,
            state.extras.right_panel_width,
            state.extras.right_panel_popped_out,
            state.extras.right_panel_float_size,
        );
        let lb = if state.toolbar_folded {
            16.0
        } else {
            lr.right() + 8.0
        };
        let rb = if state.extras.right_panel_folded || state.extras.right_panel_popped_out {
            logical_w - 16.0
        } else {
            ri.x - 8.0
        };
        (lb, rb)
    } else {
        (8.0, logical_w - 8.0)
    };

    let avoid_slice: [Rect; 1];
    let avoid: &[Rect] = if let Some(qa) = active_qa_panel {
        avoid_slice = [qa];
        &avoid_slice
    } else {
        &[]
    };

    // Case A: Direct-ink calculated answer field showing detected equation cleanly above/below
    if let Some(detected_raw) = field
        .prompt
        .as_deref()
        .and_then(|p| p.strip_prefix("detected_math:"))
    {
        let detected = detected_raw.trim();
        if detected.is_empty() {
            return None;
        }
        let display_eq = detected.trim_matches('$').trim();
        let px_hdr = 8.4 * sf;
        let px_eq = 10.5 * sf;
        let pad_l = 8.0_f32;
        let hdr_txt = "Detected Equation (click answer to edit)";
        let hdr_w_l = measure_text_width(font_atlas, FontFamilyHint::Monospace, hdr_txt, 8.4);
        let eq_w_l = measure_text_width(font_atlas, FontFamilyHint::Sans, display_eq, 10.5);
        let card_w_l = (hdr_w_l.max(eq_w_l) + pad_l * 2.0 + 16.0)
            .clamp(150.0, (logical_w * 0.45).max(160.0));
        let card_h_l = 48.0_f32;
        let card_l = handwritten_source_preview_rect(
            logical_w,
            logical_h,
            field_logical,
            card_w_l,
            card_h_l,
            avoid,
            left_bound,
            right_bound,
        );
        let card = scale_rect(card_l, sf);
        let pad = pad_l * sf;
        let theme = state.theme;
        fill_rect(pixmap, card, with_alpha(theme.window_bg, 248));
        stroke_rect(pixmap, card, theme.accent, 1.3 * sf, None);
        let (asc_h, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, px_hdr);
        {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                hdr_txt,
                card.x + pad,
                card.y + 4.0 * sf + asc_h,
                px_hdr,
                theme.accent,
            );
        }
        let body = Rect::new(
            card.x + pad,
            card.y + 18.0 * sf,
            (card.w - pad * 2.0).max(20.0 * sf),
            (card.h - 23.0 * sf).max(16.0 * sf),
        );
        fill_rect(pixmap, body, with_alpha(theme.surface, 225));
        stroke_rect(pixmap, body, with_alpha(theme.border, 160), 0.8 * sf, None);
        let latex_src = if detected.starts_with('$') {
            detected.to_string()
        } else {
            format!("${detected}$")
        };
        crate::render::math::draw_latex_field_rendered(
            pixmap,
            font_atlas,
            &latex_src,
            body,
            4.0 * sf,
            px_eq,
            7.5 * sf,
            theme.fg,
        );
        return Some(rect_to_damage(card, 3.0 * sf, phys_w, phys_h));
    }

    // Case B: Converted handwriting field showing Original Handwriting strokes
    let strokes = field.handwritten_source.as_ref()?;
    let mut bbox: Option<Rect> = None;
    for s in strokes {
        if let Some(b) = s.bounding_box() {
            bbox = Some(match bbox {
                Some(acc) => acc.union(&b),
                None => b,
            });
        }
    }
    let bbox = bbox?;

    let card_w_l = 220.0_f32.min(logical_w * 0.4);
    let hdr_h_l = 18.0_f32;
    let pad_l = 6.0_f32;
    let aspect = (bbox.h / bbox.w.max(1.0)).clamp(0.25, 0.9);
    let body_h_l = ((card_w_l - pad_l * 2.0) * aspect).clamp(36.0, 92.0);
    let card_h_l = hdr_h_l + body_h_l + pad_l * 2.0;

    let card_l = handwritten_source_preview_rect(
        logical_w,
        logical_h,
        field_logical,
        card_w_l,
        card_h_l,
        avoid,
        left_bound,
        right_bound,
    );
    let card = scale_rect(card_l, sf);
    let card_w = card.w;
    let hdr_h = hdr_h_l * sf;
    let pad = pad_l * sf;
    let body_h = body_h_l * sf;
    let theme = state.theme;
    fill_rect(pixmap, card, with_alpha(theme.window_bg, 248));
    stroke_rect(pixmap, card, theme.accent, 1.3 * sf, None);

    let lbl = if field.has_math_content() {
        "Original Handwriting (Math)"
    } else {
        "Original Handwriting"
    };
    let px = 8.8 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            lbl,
            card.x + pad,
            card.y + (hdr_h + asc) * 0.5,
            px,
            theme.accent,
        );
    }
    let body = Rect::new(card.x + pad, card.y + hdr_h + pad * 0.5, card_w - pad * 2.0, body_h);
    fill_rect(pixmap, body, with_alpha(theme.surface, 220));
    stroke_rect(pixmap, body, with_alpha(theme.border, 160), 0.8 * sf, None);

    let sx = (body.w - 8.0 * sf) / bbox.w.max(1.0);
    let sy = (body.h - 8.0 * sf) / bbox.h.max(1.0);
    let sc = sx.min(sy);
    let ox = body.x + (body.w - bbox.w * sc) * 0.5 - bbox.x * sc;
    let oy = body.y + (body.h - bbox.h * sc) * 0.5 - bbox.y * sc;
    for s in strokes {
        if s.points.len() < 2 {
            continue;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(ox + s.points[0].x * sc, oy + s.points[0].y * sc);
        for pt in &s.points[1..] {
            pb.line_to(ox + pt.x * sc, oy + pt.y * sc);
        }
        if let Some(path) = pb.finish() {
            let paint = solid_paint(theme.fg);
            let st = SkiaStroke {
                width: (s.base_width * sc).clamp(1.1 * sf, 3.0 * sf),
                line_cap: LineCap::Round,
                line_join: LineJoin::Round,
                ..Default::default()
            };
            pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
        }
    }
    Some(rect_to_damage(card, 3.0 * sf, phys_w, phys_h))
}

#[allow(clippy::too_many_arguments)]
fn draw_snip_menu(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    vp: ViewportTransform,
    doc: &Document,
    page_index: usize,
    snip_rect: Rect,
    cursor_screen_pos: Option<Point>,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let (panel_l, hits) = snip_menu_hit_rects(vp, doc, page_index, snip_rect)?;
    let panel = scale_rect(panel_l, sf);
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, panel, theme.accent, 1.4 * sf, None);

    let px = 9.5 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, px);
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        let hovered = cursor_screen_pos.is_some_and(|cp| hit.rect.contains_point(cp));
        let is_primary = hit.action == SnipMenuHit::PlaceRight;
        if hovered {
            fill_rect(pixmap, br, theme.accent);
        } else if is_primary {
            fill_rect(pixmap, br, with_alpha(theme.accent, 48));
            stroke_rect(pixmap, br, theme.accent, 0.9 * sf, None);
        } else {
            fill_rect(pixmap, br, with_alpha(theme.surface, 225));
            stroke_rect(pixmap, br, with_alpha(theme.border, 175), 0.8 * sf, None);
        }
        let fg = if hovered {
            contrast_text(theme.accent)
        } else if is_primary {
            theme.accent
        } else {
            theme.fg
        };
        let lbl = match hit.action {
            SnipMenuHit::CopyPng => "Copy PNG",
            SnipMenuHit::PlaceRight => "Place Right",
            SnipMenuHit::NewPageWith => "New Page",
            SnipMenuHit::AskAi => "Ask AI",
            SnipMenuHit::Cancel => "X",
        };
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            lbl,
            br.x + (br.w - tw) * 0.5,
            br.y + (br.h + asc) * 0.5 - sf,
            px,
            fg,
        );
    }
    Some(rect_to_damage(panel, 4.0 * sf, phys_w, phys_h))
}

/// Renders the sharp 0px Right-Side Action Bar for Casual Mode & quick one-click command access.
#[allow(clippy::too_many_arguments)]
fn draw_right_action_bar_at(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
    off_x: f32,
    off_y: f32,
) {
    let Some((panel_l, hits)) = right_bar_hit_rects(logical_w, logical_h, true) else {
        return;
    };
    let shift = |r: Rect| Rect::new(r.x + off_x, r.y + off_y, r.w, r.h);
    let panel = shift(scale_rect(panel_l, sf));
    let theme = state.theme;

    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 242));
    stroke_rect(pixmap, panel, theme.border, 1.4 * sf, None);

    let px = 9.0 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, px);

    for hit in &hits {
        let br = shift(scale_rect(hit.rect, sf));
        let active = match hit.action {
            RightBarAction::Toc => state.extras.toc_open,
            RightBarAction::InvertPaper => state.extras.invert_paper,
            RightBarAction::Split => state.extras.split_active,
            RightBarAction::Pages => state.extras.pages_open,
            RightBarAction::Stamps => state.extras.stamps_open,
            RightBarAction::Snip => state.pen_tool == PenToolKind::Select,
            RightBarAction::Settings => state.settings_open,
            RightBarAction::Help => state.help_open,
            _ => false,
        };
        if active {
            fill_rect(pixmap, br, with_alpha(theme.accent, 52));
            stroke_rect(pixmap, br, theme.accent, 1.1 * sf, None);
        } else {
            fill_rect(pixmap, br, with_alpha(theme.surface, 180));
            stroke_rect(pixmap, br, with_alpha(theme.border, 145), 0.8 * sf, None);
        }
        let fg = if active { theme.accent } else { theme.fg };
        let lbl = hit.action.label();
        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            lbl,
            br.x + (br.w - tw) * 0.5,
            br.y + (br.h + asc) * 0.5 - sf,
            px,
            fg,
        );
    }
}

/// Renders the collapsible Right-Side PDF Outline / TOC & Vim Local Marks sidebar (`:toc` / `Ctrl+O`).
fn draw_toc_sidebar(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = toc_sidebar_hit_rects(
        logical_w,
        logical_h,
        state.extras.show_right_bar,
        state.extras.outline,
        state.extras.marks,
        state.extras.toc_scroll,
    );
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 248));
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    // Header
    let hdr_px = 10.5 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "OUTLINE & MARKS",
            panel.x + 8.0 * sf,
            panel.y + 20.0 * sf,
            hdr_px,
            theme.accent,
        );
    }
    draw_sharp_line(
        pixmap,
        Point::new(panel.x + 6.0 * sf, panel.y + 30.0 * sf),
        Point::new(panel.right() - 6.0 * sf, panel.y + 30.0 * sf),
        theme.border,
        sf,
    );

    // Close button
    if let Some(close_hit) = hits.iter().find(|h| h.action == TocHit::Close) {
        let cr = scale_rect(close_hit.rect, sf);
        fill_rect(pixmap, cr, theme.surface);
        stroke_rect(pixmap, cr, theme.border, 0.9 * sf, None);
        let xw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "X", hdr_px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "X",
            cr.x + (cr.w - xw) * 0.5,
            cr.y + (cr.h + asc) * 0.5 - sf,
            hdr_px,
            theme.fg,
        );
    }

    let sec_px = 8.8 * sf;
    let row_px = 9.6 * sf;
    let (row_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, row_px);

    let mut cy = panel_l.y + 36.0;
    if !state.extras.marks.is_empty() {
        {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                "MARKS (ma / 'a)",
                (panel_l.x + 8.0) * sf,
                (cy + 12.0) * sf,
                sec_px,
                theme.fg_muted,
            );
        }
        cy += 18.0;
        for &(ch, pidx) in state.extras.marks.iter().take(6) {
            if cy + 22.0 > panel_l.bottom() - 8.0 {
                break;
            }
            let r = scale_rect(Rect::new(panel_l.x + 6.0, cy, panel_l.w - 12.0, 22.0), sf);
            let cur = pidx == state.page_index;
            fill_rect(
                pixmap,
                r,
                if cur {
                    with_alpha(theme.accent, 52)
                } else {
                    with_alpha(theme.surface, 175)
                },
            );
            if cur {
                fill_rect(pixmap, Rect::new(r.x, r.y, 2.5 * sf, r.h), theme.accent);
            }
            let txt = format!("'{}   Page {}", ch, pidx + 1);
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &txt,
                r.x + 8.0 * sf,
                r.y + (r.h + row_asc) * 0.5 - sf,
                row_px,
                theme.fg,
            );
            cy += 24.0;
        }
        cy += 6.0;
    }

    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "BOOKMARKS",
            (panel_l.x + 8.0) * sf,
            (cy + 12.0) * sf,
            sec_px,
            theme.fg_muted,
        );
    }
    cy += 18.0;

    if state.extras.outline.is_empty() {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "No PDF bookmarks (use ma to mark pages)",
            (panel_l.x + 8.0) * sf,
            (cy + 14.0) * sf,
            9.0 * sf,
            theme.fg_muted,
        );
        return;
    }

    for entry in state.extras.outline.iter().skip(state.extras.toc_scroll) {
        if cy + 22.0 > panel_l.bottom() - 8.0 {
            break;
        }
        let r = scale_rect(Rect::new(panel_l.x + 6.0, cy, panel_l.w - 12.0, 22.0), sf);
        let cur = entry.page_index == state.page_index;
        fill_rect(
            pixmap,
            r,
            if cur {
                with_alpha(theme.accent, 52)
            } else {
                with_alpha(theme.surface, 150)
            },
        );
        if cur {
            fill_rect(pixmap, Rect::new(r.x, r.y, 2.5 * sf, r.h), theme.accent);
        }
        let indent = (entry.depth.min(4) as f32) * 10.0 * sf;
        let pg_lbl = format!("p.{}", entry.page_index + 1);
        let pg_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &pg_lbl, 8.8 * sf);
        let avail_w = (r.w - indent - pg_w - 16.0 * sf).max(20.0 * sf);
        let title = truncate_text_to_width(font_atlas, FontFamilyHint::Sans, &entry.title, row_px, avail_w);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            title,
            r.x + 8.0 * sf + indent,
            r.y + (r.h + row_asc) * 0.5 - sf,
            row_px,
            theme.fg,
        );
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &pg_lbl,
            r.right() - pg_w - 5.0 * sf,
            r.y + (r.h + row_asc) * 0.5 - sf,
            8.8 * sf,
            theme.fg_muted,
        );
        cy += 24.0;
    }
}

/// Renders the centered sharp 0px `:pages` Page Organizer modal (rotate, insert blank, delete).
fn draw_pages_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = page_org_hit_rects(logical_w, logical_h, state.doc.page_count());
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    let hdr_px = 11.5 * sf;
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "PAGE ORGANIZER  (r/R rotate, a +blank, d del, Enter jump)",
            panel.x + 12.0 * sf,
            panel.y + 24.0 * sf,
            hdr_px,
            theme.accent,
        );
    }
    draw_sharp_line(
        pixmap,
        Point::new(panel.x + 8.0 * sf, panel.y + 38.0 * sf),
        Point::new(panel.right() - 8.0 * sf, panel.y + 38.0 * sf),
        theme.border,
        sf,
    );

    let row_px = 9.8 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, row_px);

    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        match hit.action {
            PageOrgHit::Jump(i) => {
                let selected = i == state.extras.pages_selected;
                fill_rect(
                    pixmap,
                    br,
                    if selected {
                        with_alpha(theme.accent, 48)
                    } else {
                        with_alpha(theme.surface, 170)
                    },
                );
                if selected {
                    stroke_rect(pixmap, br, theme.accent, 1.1 * sf, None);
                }
                if let Some(pg) = state.doc.pages.get(i) {
                    let kind_lbl = match pg.kind {
                        PageKind::Original { .. } => "PDF",
                        PageKind::BlankInserted { .. } => "Blank",
                    };
                    let txt = format!(
                        "Page {} [{}]  {}x{}  rot:{} deg",
                        i + 1,
                        kind_lbl,
                        pg.total_width().round() as i32,
                        pg.total_height().round() as i32,
                        pg.rotation_deg
                    );
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &txt,
                        br.x + 8.0 * sf,
                        br.y + (br.h + asc) * 0.5 - sf,
                        row_px,
                        if selected { theme.accent } else { theme.fg },
                    );
                }
            }
            PageOrgHit::RotateCcw(_)
            | PageOrgHit::RotateCw(_)
            | PageOrgHit::InsertAfter(_)
            | PageOrgHit::Delete(_)
            | PageOrgHit::Close => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
                let lbl = match hit.action {
                    PageOrgHit::RotateCcw(_) => "-90",
                    PageOrgHit::RotateCw(_) => "+90",
                    PageOrgHit::InsertAfter(_) => "+Blank",
                    PageOrgHit::Delete(_) => "Del",
                    PageOrgHit::Close => "Close (Esc)",
                    _ => "",
                };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, row_px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    row_px,
                    theme.fg,
                );
            }
        }
    }
}

/// Renders the sharp 0px `:stamps` Reusable Stamps & Signatures picker modal.
fn draw_stamps_popover(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = stamp_popover_hit_rects(logical_w, logical_h, state.extras.stamps.len());
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    let hdr_px = 10.5 * sf;
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "STAMPS & SIGNATURES",
            panel.x + 10.0 * sf,
            panel.y + 21.0 * sf,
            hdr_px,
            theme.accent,
        );
    }

    let row_px = 9.8 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, row_px);

    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        match hit.action {
            StampHit::Pick(i) => {
                let selected = i == state.extras.stamps_selected;
                fill_rect(
                    pixmap,
                    br,
                    if selected {
                        with_alpha(theme.accent, 48)
                    } else {
                        with_alpha(theme.surface, 185)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if selected { theme.accent } else { theme.border },
                    0.9 * sf,
                    None,
                );
                if let Some(st) = state.extras.stamps.get(i) {
                    let txt = format!("{}  [{}]", st.name, st.icon.label());
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        &txt,
                        br.x + 8.0 * sf,
                        br.y + (br.h + asc) * 0.5 - sf,
                        row_px,
                        if selected { theme.accent } else { theme.fg },
                    );
                }
            }
            StampHit::SaveCurrent => {
                fill_rect(pixmap, br, with_alpha(theme.accent, 42));
                stroke_rect(pixmap, br, theme.accent, 1.0 * sf, None);
                let lbl = "+ Save Selected Ink as Stamp";
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, row_px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    row_px,
                    theme.accent,
                );
            }
            StampHit::Close => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "X", hdr_px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "X",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    hdr_px,
                    theme.fg,
                );
            }
        }
    }
}

#[inline]
pub fn left_rail_panel_and_tab_rects(logical_w: f32, logical_h: f32, folded: bool) -> (Rect, Rect) {
    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(160.0);
    let tab_w = 16.0_f32;
    let tab_h = 46.0_f32;
    let tab_y = ((usable_h - tab_h) * 0.5).max(8.0);
    if folded || logical_w < 120.0 {
        (
            Rect::new(0.0, 0.0, 0.0, 0.0),
            Rect::new(0.0, tab_y, tab_w, tab_h),
        )
    } else {
        let rail_w = 38.0_f32;
        (
            Rect::new(0.0, 0.0, rail_w, usable_h),
            Rect::new(rail_w, tab_y, tab_w, tab_h),
        )
    }
}

/// Computes the logical `(panel_rect, fold_tab_rect, hits)` for the slim 1-column Photoshop-style
/// Left Tool Rail spanning the full usable height (collapsible via the centered `<`/`>` arrow tab).
pub fn left_rail_hit_rects(
    logical_w: f32,
    logical_h: f32,
    folded: bool,
) -> (Rect, Rect, Vec<LeftRailHitRect>) {
    let (panel, tab) = left_rail_panel_and_tab_rects(logical_w, logical_h, folded);
    if folded || logical_w < 120.0 {
        return (
            panel,
            tab,
            vec![LeftRailHitRect {
                rect: tab,
                action: LeftRailAction::ToggleFold,
            }],
        );
    }

    let usable_h = panel.h;
    let rail_w = panel.w;

    const TOOLS: [LeftRailAction; 9] = [
        LeftRailAction::Tool(PenToolKind::Cursor),
        LeftRailAction::Tool(PenToolKind::Pan),
        LeftRailAction::Tool(PenToolKind::Pen),
        LeftRailAction::Tool(PenToolKind::Highlighter),
        LeftRailAction::Tool(PenToolKind::Eraser),
        LeftRailAction::Tool(PenToolKind::Select),
        LeftRailAction::Tool(PenToolKind::TextField),
        LeftRailAction::Tool(PenToolKind::Geometry),
        LeftRailAction::Tool(PenToolKind::Laser),
    ];
    const ACTIONS: [LeftRailAction; 11] = [
        LeftRailAction::Save,
        LeftRailAction::Undo,
        LeftRailAction::Redo,
        LeftRailAction::Find,
        LeftRailAction::Split,
        LeftRailAction::InvertPaper,
        LeftRailAction::Rotate,
        LeftRailAction::Layers,
        LeftRailAction::Revert,
        LeftRailAction::Settings,
        LeftRailAction::Help,
    ];

    let total_items = TOOLS.len() + ACTIONS.len();
    let pad_x = 4.0_f32;
    let pad_y = 6.0_f32;
    let div_h = 10.0_f32;
    let gap = 3.0_f32;
    let avail_h = (usable_h - pad_y * 2.0 - div_h - gap * (total_items as f32 - 2.0)).max(80.0);
    let btn_h = (avail_h / total_items as f32).clamp(18.0, 30.0);
    let btn_w = rail_w - pad_x * 2.0;

    let mut hits = Vec::with_capacity(total_items + 1);
    hits.push(LeftRailHitRect {
        rect: tab,
        action: LeftRailAction::ToggleFold,
    });

    let mut cy = pad_y;
    for act in TOOLS {
        hits.push(LeftRailHitRect {
            rect: Rect::new(pad_x, cy, btn_w, btn_h),
            action: act,
        });
        cy += btn_h + gap;
    }
    cy += div_h - gap;
    for act in ACTIONS {
        hits.push(LeftRailHitRect {
            rect: Rect::new(pad_x, cy, btn_w, btn_h),
            action: act,
        });
        cy += btn_h + gap;
    }
    (panel, tab, hits)
}

struct RightInspectorSectionBounds {
    header: Rect,
    body: Rect,
    splitter: Option<Rect>,
}

fn compute_right_inspector_sections(
    panel: Rect,
    weights: [f32; 7],
) -> (Rect, [RightInspectorSectionBounds; 7]) {
    let hdr_h = 26.0_f32;
    let header = Rect::new(panel.x, panel.y, panel.w, hdr_h);
    let body_top = panel.y + hdr_h;
    let body_total_h = (panel.h - hdr_h - 4.0).max(140.0);
    let split_h = 6.0_f32;
    let sec_hdr_h = 17.0_f32;
    let avail_for_sections = (body_total_h - split_h * 6.0).max(140.0);

    let sum_w: f32 = weights.iter().map(|w| w.max(0.05)).sum::<f32>().max(0.35);
    let mut heights = [0.0_f32; 7];
    let min_sec_h = 36.0_f32.min(avail_for_sections / 7.0);
    for i in 0..7 {
        heights[i] = (avail_for_sections * (weights[i].max(0.05) / sum_w)).max(min_sec_h);
    }
    let cur_sum: f32 = heights.iter().sum::<f32>().max(1.0);
    let norm = avail_for_sections / cur_sum;
    for h in &mut heights {
        *h *= norm;
    }

    let mut cy = body_top;
    let mut out = Vec::with_capacity(7);
    for (i, &sh) in heights.iter().enumerate() {
        let shdr = Rect::new(panel.x + 6.0, cy, (panel.w - 12.0).max(20.0), sec_hdr_h);
        let sbody = Rect::new(
            panel.x + 6.0,
            cy + sec_hdr_h,
            (panel.w - 12.0).max(20.0),
            (sh - sec_hdr_h - 2.0).max(14.0),
        );
        cy += sh;
        let splitter = if i < 6 {
            let sr = Rect::new(panel.x + 2.0, cy, (panel.w - 4.0).max(20.0), split_h);
            cy += split_h;
            Some(sr)
        } else {
            None
        };
        out.push(RightInspectorSectionBounds {
            header: shdr,
            body: sbody,
            splitter,
        });
    }
    let arr: [RightInspectorSectionBounds; 7] = out.try_into().ok().unwrap();
    (header, arr)
}

#[inline]
pub fn right_inspector_panel_and_tab_rects(
    logical_w: f32,
    logical_h: f32,
    folded: bool,
    docked_width: f32,
    popped_out: bool,
    float_size: (f32, f32),
) -> (Rect, Rect) {
    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(180.0);
    let tab_w = 16.0_f32;
    let tab_h = 46.0_f32;
    let tab_y = ((usable_h - tab_h) * 0.5).max(8.0);

    if folded || logical_w < 220.0 {
        return (
            Rect::new(logical_w, 0.0, 0.0, 0.0),
            Rect::new((logical_w - tab_w).max(0.0), tab_y, tab_w, tab_h),
        );
    }

    let panel = if popped_out {
        let fw = float_size.0.clamp(172.0, (logical_w - 64.0).clamp(172.0, 480.0));
        let fh = float_size.1.clamp(300.0, (usable_h - 16.0).max(300.0));
        Rect::new((logical_w - fw - 8.0).max(46.0), 8.0, fw, fh)
    } else {
        let dw = docked_width.clamp(172.0, (logical_w * 0.42).clamp(172.0, 420.0));
        Rect::new((logical_w - dw).max(46.0), 0.0, dw, usable_h)
    };
    let tab = if popped_out {
        let float_tab_y = (panel.y + (panel.h - tab_h) * 0.5).max(panel.y + 28.0);
        Rect::new((panel.x - tab_w).max(0.0), float_tab_y, tab_w, tab_h)
    } else {
        Rect::new((panel.x - tab_w).max(0.0), tab_y, tab_w, tab_h)
    };
    (panel, tab)
}

/// Logical hit-rect for the centered `<|>` split-pane resize lever straddling `split_x`
/// (styled identically to the Left Tool Rail / Right Inspector collapse tabs).
#[inline]
pub fn split_divider_handle_rect(split_x: f32, logical_h: f32) -> Rect {
    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(160.0);
    let tab_w = 24.0_f32;
    let tab_h = 46.0_f32;
    let tab_y = ((usable_h - tab_h) * 0.5).max(8.0);
    Rect::new((split_x - tab_w * 0.5).max(0.0), tab_y, tab_w, tab_h)
}

/// Draws the crisp vertical split-pane divider line and the centered `<|>` double-arrow grab lever
/// directly into the stitched Wayland BGRA framebuffer.
#[allow(clippy::too_many_arguments)]
pub fn draw_split_divider_bgra(
    buf: &mut [u8],
    phys_w: u32,
    phys_h: u32,
    logical_h: f32,
    split_x: f32,
    sf: f32,
    active: bool,
    theme: &Theme,
) {
    let usable_h_px = ((logical_h - STATUSLINE_HEIGHT).max(0.0) * sf)
        .floor()
        .clamp(0.0, phys_h as f32) as u32;
    let div_col = if active { theme.accent } else { theme.border };
    let div_bgra = [div_col[2], div_col[1], div_col[0], 255];
    let left_w = (split_x * sf).round().clamp(1.0, phys_w.saturating_sub(1) as f32) as usize;
    let dst_stride = phys_w as usize * 4;
    for row in 0..usable_h_px as usize {
        let d_row = row * dst_stride;
        let div_off = d_row + (left_w - 1) * 4;
        if div_off + 4 <= buf.len() {
            buf[div_off..div_off + 4].copy_from_slice(&div_bgra);
        }
        if div_off + 8 <= buf.len() {
            buf[div_off + 4..div_off + 8].copy_from_slice(&div_bgra);
        }
    }

    // Render centered `<|>` grab lever into a tiny Pixmap & replace-copy onto `buf`
    let handle_l = split_divider_handle_rect(split_x, logical_h);
    let handle_px = scale_rect(handle_l, sf);
    let hx = handle_px.x.floor().max(0.0) as i32;
    let hy = handle_px.y.floor().max(0.0) as i32;
    let hw = (handle_px.right().ceil() as i32 - hx).max(1) as u32;
    let hh = (handle_px.bottom().ceil() as i32 - hy).max(1) as u32;
    if let Some(mut pm) = Pixmap::new(hw, hh) {
        let r = Rect::new(0.0, 0.0, hw as f32, hh as f32);
        fill_rect_replace(&mut pm, r, chrome_bar_bg(theme));
        stroke_rect(
            &mut pm,
            Rect::new(0.5 * sf, 0.5 * sf, hw as f32 - sf, hh as f32 - sf),
            if active { theme.accent } else { theme.border },
            1.1 * sf,
            None,
        );
        let cx = hw as f32 * 0.5;
        let cy = hh as f32 * 0.5;
        let ah = 3.8 * sf;
        let arrow_col = if active { theme.accent } else { theme.fg };
        // Left-pointing arrow `<`
        let lx = cx - 5.2 * sf;
        stroke_sharp_poly(
            &mut pm,
            &[(lx + ah * 0.45, cy - ah), (lx - ah * 0.55, cy), (lx + ah * 0.45, cy + ah)],
            false,
            arrow_col,
            1.35 * sf,
        );
        // Subtle vertical center grip bar `|`
        draw_sharp_line(
            &mut pm,
            Point::new(cx, cy - 6.0 * sf),
            Point::new(cx, cy + 6.0 * sf),
            if active { theme.accent } else { theme.fg_muted },
            1.0 * sf,
        );
        // Right-pointing arrow `>`
        let rx = cx + 5.2 * sf;
        stroke_sharp_poly(
            &mut pm,
            &[(rx - ah * 0.45, cy - ah), (rx + ah * 0.55, cy), (rx - ah * 0.45, cy + ah)],
            false,
            arrow_col,
            1.35 * sf,
        );
        let mut bgra = vec![0u8; (hw as usize) * (hh as usize) * 4];
        rgba_to_bgra_slice(&mut bgra, pm.data());
        let target = clamp_damage(DamageRect::new(hx, hy, hw as i32, hh as i32), phys_w, usable_h_px);
        blit_bgra_buf_replace_rect(buf, phys_w, usable_h_px, &bgra, hw, hh, hx, hy, target);
    }
}

/// Computes `(panel_rect, fold_tab_rect, hits)` for the full-height Docked / Pop-Out Right Inspector
/// containing 7 dynamically resizable sections: Shapes, Colors, Width, Text (native fonts + B/I/U/S + size),
/// Stamps, Pages (with expanded resolution), and Bookmarks/Outline!
#[allow(clippy::too_many_arguments)]
pub fn right_inspector_hit_rects(
    logical_w: f32,
    logical_h: f32,
    folded: bool,
    docked_width: f32,
    popped_out: bool,
    float_size: (f32, f32),
    weights: [f32; 7],
    color_count: usize,
    stamp_count: usize,
    page_count: usize,
    pages_scroll: usize,
    bookmark_count: usize,
    outline: &[OutlineDisplayEntry],
    marks: &[(char, usize)],
    toc_scroll: usize,
) -> (Rect, Rect, Vec<RightInspectorHitRect>) {
    right_inspector_hit_rects_for_tool(
        logical_w,
        logical_h,
        folded,
        docked_width,
        popped_out,
        float_size,
        weights,
        color_count,
        stamp_count,
        page_count,
        pages_scroll,
        bookmark_count,
        outline,
        marks,
        toc_scroll,
        PenToolKind::Pen,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn right_inspector_hit_rects_for_tool(
    logical_w: f32,
    logical_h: f32,
    folded: bool,
    docked_width: f32,
    popped_out: bool,
    float_size: (f32, f32),
    weights: [f32; 7],
    color_count: usize,
    stamp_count: usize,
    page_count: usize,
    pages_scroll: usize,
    bookmark_count: usize,
    outline: &[OutlineDisplayEntry],
    marks: &[(char, usize)],
    toc_scroll: usize,
    pen_tool: PenToolKind,
) -> (Rect, Rect, Vec<RightInspectorHitRect>) {
    let (panel, tab) = right_inspector_panel_and_tab_rects(
        logical_w,
        logical_h,
        folded,
        docked_width,
        popped_out,
        float_size,
    );
    if folded || logical_w < 220.0 {
        return (
            panel,
            tab,
            vec![RightInspectorHitRect {
                rect: tab,
                action: RightInspectorHit::ToggleFold,
            }],
        );
    }

    let section_panel = if popped_out {
        Rect::new(panel.x, panel.y, panel.w, (panel.h - 14.0).max(200.0))
    } else {
        panel
    };
    let (hdr, sections) = compute_right_inspector_sections(section_panel, weights);
    let mut hits = Vec::with_capacity(112);

    // Fold tab (`>` on left edge), Pop-Out button in TOP-LEFT of header, Close App (`X`) in TOP-RIGHT!
    hits.push(RightInspectorHitRect {
        rect: tab,
        action: RightInspectorHit::ToggleFold,
    });
    hits.push(RightInspectorHitRect {
        rect: Rect::new(panel.x + 5.0, hdr.y + 4.0, 18.0, 18.0),
        action: RightInspectorHit::TogglePopOut,
    });
    hits.push(RightInspectorHitRect {
        rect: Rect::new(panel.right() - 23.0, hdr.y + 4.0, 18.0, 18.0),
        action: RightInspectorHit::CloseApp,
    });

    // Resize handles: left edge when docked; smooth dynamic BOTTOM-LEFT corner when popped out!
    if popped_out {
        hits.push(RightInspectorHitRect {
            rect: Rect::new(panel.x, panel.bottom() - 16.0, 16.0, 16.0),
            action: RightInspectorHit::ResizeCorner,
        });
    } else {
        hits.push(RightInspectorHitRect {
            rect: Rect::new(panel.x, panel.y, 5.0, panel.h),
            action: RightInspectorHit::ResizeLeftEdge,
        });
    }

    // Section splitters
    for (i, sec) in sections.iter().enumerate() {
        if let Some(sr) = sec.splitter {
            hits.push(RightInspectorHitRect {
                rect: sr,
                action: RightInspectorHit::SectionSplitter(i),
            });
        }
    }

    // Section 0: GEOMETRY TOOLS (when `PenToolKind::Geometry` active) OR SHAPES + [Fill] toggle
    if pen_tool == PenToolKind::Geometry {
        let b = sections[0].body;
        let gap = 3.0_f32;
        let cw = (b.w - gap) * 0.5;
        let ch = ((b.h - gap) * 0.5).clamp(16.0, 28.0);
        let items = [
            RightInspectorHit::GeometryTool(GeometryToolKind::Ruler),
            RightInspectorHit::GeometryTool(GeometryToolKind::SetSquare),
            RightInspectorHit::GeometryTool(GeometryToolKind::Protractor),
            RightInspectorHit::GeometryHide,
        ];
        for (idx, act) in items.into_iter().enumerate() {
            let r = idx / 2;
            let c = idx % 2;
            hits.push(RightInspectorHitRect {
                rect: Rect::new(
                    b.x + c as f32 * (cw + gap),
                    b.y + r as f32 * (ch + gap),
                    cw,
                    ch,
                ),
                action: act,
            });
        }
    } else {
        let sh_hdr = sections[0].header;
        hits.push(RightInspectorHitRect {
            rect: Rect::new(sh_hdr.right() - 34.0, sh_hdr.y + 1.0, 34.0, 15.0),
            action: RightInspectorHit::ToggleShapeFill,
        });
        let b = sections[0].body;
        let shapes = QuickShapeTool::ALL;
        let gap = 3.0_f32;
        let cols = if b.w >= 200.0 { 6 } else { 4 };
        let rows = (shapes.len() + cols - 1) / cols;
        let cw = (b.w - gap * (cols - 1) as f32) / cols as f32;
        let ch = ((b.h - gap * (rows - 1) as f32) / rows as f32).clamp(16.0, 32.0);
        for (idx, sh) in shapes.iter().enumerate() {
            let r = idx / cols;
            let c = idx % cols;
            hits.push(RightInspectorHitRect {
                rect: Rect::new(
                    b.x + c as f32 * (cw + gap),
                    b.y + r as f32 * (ch + gap),
                    cw,
                    ch,
                ),
                action: RightInspectorHit::Shape(*sh),
            });
        }
    }

    // Section 1: COLORS (smoothly scales swatch width & ALWAYS fills every slot with customizable swatches!)
    {
        let _ = color_count;
        let b = sections[1].body;
        let gap = 3.0_f32;
        let cols = (((b.w + gap) / 24.0).floor() as usize).clamp(4, 12);
        let rows = (((b.h + gap) / 18.0).floor() as usize).clamp(3, 14);
        let cw = (b.w - gap * (cols - 1) as f32) / cols as f32;
        let ch = ((b.h - gap * (rows - 1) as f32) / rows as f32).clamp(12.0, 24.0);
        let total_slots = cols * rows;
        let swatch_count = total_slots.saturating_sub(1);
        for idx in 0..swatch_count {
            let r = idx / cols;
            let c = idx % cols;
            hits.push(RightInspectorHitRect {
                rect: Rect::new(
                    b.x + c as f32 * (cw + gap),
                    b.y + r as f32 * (ch + gap),
                    cw,
                    ch,
                ),
                action: RightInspectorHit::ColorIndex(idx),
            });
        }
        // Bottom-right slot = Eyedropper HSV Color Picker
        hits.push(RightInspectorHitRect {
            rect: Rect::new(
                b.x + (cols - 1) as f32 * (cw + gap),
                b.y + (rows - 1) as f32 * (ch + gap),
                cw,
                ch,
            ),
            action: RightInspectorHit::OpenColorPicker,
        });
    }

    // Section 2: SELECT options (when `PenToolKind::Select` active) OR WIDTH + Stroke Styles
    if pen_tool == PenToolKind::Select {
        let b = sections[2].body;
        let gap = 3.0_f32;
        let row_h = ((b.h - gap) * 0.5).clamp(16.0, 24.0);
        let hw = (b.w - gap) * 0.5;
        hits.push(RightInspectorHitRect {
            rect: Rect::new(b.x, b.y, hw, row_h),
            action: RightInspectorHit::SelectMode(SelectMode::Rect),
        });
        hits.push(RightInspectorHitRect {
            rect: Rect::new(b.x + hw + gap, b.y, hw, row_h),
            action: RightInspectorHit::SelectMode(SelectMode::Lasso),
        });
        let row2_y = b.y + row_h + gap;
        let row2_h = (b.bottom() - row2_y).clamp(15.0, 24.0);
        let tw = (b.w - gap * 2.0) / 3.0;
        for (i, act) in [
            RightInspectorHit::SelectFlipH,
            RightInspectorHit::SelectFlipV,
            RightInspectorHit::SelectDuplicate,
        ]
        .into_iter()
        .enumerate()
        {
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x + i as f32 * (tw + gap), row2_y, tw, row2_h),
                action: act,
            });
        }
    } else {
        let b = sections[2].body;
        let gap = 3.0_f32;
        let row_h = ((b.h - gap * 2.0) / 3.0).clamp(13.0, 20.0);
        let n = PEN_PALETTE_WIDTHS.len().max(1);
        let pw = (b.w - gap * (n - 1) as f32) / n as f32;
        for (i, &wpt) in PEN_PALETTE_WIDTHS.iter().enumerate() {
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x + i as f32 * (pw + gap), b.y, pw, row_h),
                action: RightInspectorHit::Width(wpt),
            });
        }
        let slider_y = b.y + row_h + gap;
        hits.push(RightInspectorHitRect {
            rect: Rect::new(b.x, slider_y, b.w, row_h),
            action: RightInspectorHit::WidthSlider,
        });
        let style_y = slider_y + row_h + gap;
        let style_h = (b.bottom() - style_y).clamp(13.0, 20.0);
        let sw = (b.w - gap * 3.0) / 4.0;
        for (i, st) in StrokeStyle::ALL.into_iter().enumerate() {
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x + i as f32 * (sw + gap), style_y, sw, style_h),
                action: RightInspectorHit::StrokeStyle(st),
            });
        }
    }

    // Section 3: TEXT (native installed font popdown + Bold/Italic/Underline/Strikethrough + Size stepper)
    {
        let b = sections[3].body;
        let gap = 3.0_f32;
        let row1_h = (b.h * 0.48).clamp(16.0, 22.0);
        hits.push(RightInspectorHitRect {
            rect: Rect::new(b.x, b.y, b.w, row1_h),
            action: RightInspectorHit::FontDropdownToggle,
        });
        let row2_y = b.y + row1_h + gap;
        let row2_h = (b.bottom() - row2_y).clamp(15.0, 22.0);
        // 4 style buttons (`B`, `I`, `U`, `S`) + `-` / size label / `+`
        let style_w = ((b.w - gap * 6.0) * 0.135).clamp(17.0, 26.0);
        let mut cx = b.x;
        for act in [
            RightInspectorHit::FormatBold,
            RightInspectorHit::FormatItalic,
            RightInspectorHit::FormatUnderline,
            RightInspectorHit::FormatStrikethrough,
        ] {
            hits.push(RightInspectorHitRect {
                rect: Rect::new(cx, row2_y, style_w, row2_h),
                action: act,
            });
            cx += style_w + gap;
        }
        let rem_w = (b.right() - cx).max(36.0);
        let step_w = (rem_w * 0.28).clamp(16.0, 24.0);
        hits.push(RightInspectorHitRect {
            rect: Rect::new(cx, row2_y, step_w, row2_h),
            action: RightInspectorHit::FontSizeDec,
        });
        hits.push(RightInspectorHitRect {
            rect: Rect::new(b.right() - step_w, row2_y, step_w, row2_h),
            action: RightInspectorHit::FontSizeInc,
        });
    }

    // Section 4: STAMPS (header has `[Sign]` + `[+]` buttons; saved signatures + user stamps)
    {
        let sh = sections[4].header;
        hits.push(RightInspectorHitRect {
            rect: Rect::new(sh.right() - 54.0, sh.y + 1.0, 33.0, 16.0),
            action: RightInspectorHit::SignatureOpen,
        });
        hits.push(RightInspectorHitRect {
            rect: Rect::new(sh.right() - 18.0, sh.y + 1.0, 18.0, 16.0),
            action: RightInspectorHit::StampAdd,
        });
        let b = sections[4].body;
        let row_h = 22.0_f32;
        let gap = 2.0_f32;
        let mut cy = b.y;
        for i in 0..stamp_count {
            if cy + row_h > b.bottom() + 1.0 {
                break;
            }
            let del_w = 18.0_f32;
            let edit_w = 18.0_f32;
            let pick_w = (b.w - del_w - edit_w - 4.0).max(32.0);
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x, cy, pick_w, row_h),
                action: RightInspectorHit::StampPick(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x + pick_w + 2.0, cy, edit_w, row_h),
                action: RightInspectorHit::StampEdit(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x + pick_w + edit_w + 4.0, cy, del_w, row_h),
                action: RightInspectorHit::StampDelete(i),
            });
            cy += row_h + gap;
        }
    }

    // Section 5: PAGES (shows expanded dimensions + `-90`, `+90`, `+`, `×` per page)
    {
        let b = sections[5].body;
        let row_h = 21.0_f32;
        let gap = 2.0_f32;
        let mut cy = b.y;
        for i in pages_scroll..page_count {
            if cy + row_h > b.bottom() + 1.0 {
                break;
            }
            let btn_w = 19.0_f32;
            let bgap = 2.0_f32;
            let del_x = b.right() - btn_w;
            let add_x = del_x - bgap - btn_w;
            let cw_x = add_x - bgap - btn_w;
            let ccw_x = cw_x - bgap - btn_w;
            let jump_w = (ccw_x - bgap - b.x).max(36.0);
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x, cy, jump_w, row_h),
                action: RightInspectorHit::PageJump(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(ccw_x, cy, btn_w, row_h),
                action: RightInspectorHit::PageRotateCcw(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(cw_x, cy, btn_w, row_h),
                action: RightInspectorHit::PageRotateCw(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(add_x, cy, btn_w, row_h),
                action: RightInspectorHit::PageInsertAfter(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(del_x, cy, btn_w, row_h),
                action: RightInspectorHit::PageDelete(i),
            });
            cy += row_h + gap;
        }
    }

    // Section 6: BOOKMARKS & OUTLINE (header `[+]` adds bookmark without Vim mode; inline rename & delete!)
    {
        let sh = sections[6].header;
        hits.push(RightInspectorHitRect {
            rect: Rect::new(sh.right() - 18.0, sh.y + 1.0, 18.0, 16.0),
            action: RightInspectorHit::BookmarkAdd,
        });
        let b = sections[6].body;
        let row_h = 20.0_f32;
        let gap = 2.0_f32;
        let mut cy = b.y;
        let del_w = 18.0_f32;
        let edit_w = 18.0_f32;
        let pick_w = (b.w - del_w - edit_w - 4.0).max(32.0);
        for i in 0..bookmark_count {
            if cy + row_h > b.bottom() + 1.0 {
                break;
            }
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x, cy, pick_w, row_h),
                action: RightInspectorHit::BookmarkJump(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x + pick_w + 2.0, cy, edit_w, row_h),
                action: RightInspectorHit::BookmarkEdit(i),
            });
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x + pick_w + edit_w + 4.0, cy, del_w, row_h),
                action: RightInspectorHit::BookmarkDelete(i),
            });
            cy += row_h + gap;
        }
        for &(_ch, pidx) in marks.iter().take(4) {
            if cy + row_h > b.bottom() + 1.0 {
                break;
            }
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x, cy, b.w, row_h),
                action: RightInspectorHit::MarkPage(pidx),
            });
            cy += row_h + gap;
        }
        for entry in outline.iter().skip(toc_scroll) {
            if cy + row_h > b.bottom() + 1.0 {
                break;
            }
            hits.push(RightInspectorHitRect {
                rect: Rect::new(b.x, cy, b.w, row_h),
                action: RightInspectorHit::TocPage(entry.page_index),
            });
            cy += row_h + gap;
        }
    }

    (panel, tab, hits)
}

/// Positions the HSV Color Picker popover cleanly to the LEFT of the Right Inspector!
pub fn right_inspector_color_picker_hit_rects(
    logical_w: f32,
    logical_h: f32,
    docked_width: f32,
    popped_out: bool,
    float_size: (f32, f32),
) -> (Rect, Vec<ColorPickerHitRect>) {
    let right_edge = if popped_out {
        (logical_w - float_size.0.clamp(172.0, 480.0) - 16.0).max(52.0)
    } else {
        (logical_w - docked_width.clamp(172.0, 420.0) - 8.0).max(52.0)
    };
    let pad = 10.0_f32;
    let sv_size = 148.0_f32;
    let hue_w = 20.0_f32;
    let gap = 8.0_f32;
    let hdr_h = 24.0_f32;
    let ftr_h = 30.0_f32;
    let panel_w = pad * 2.0 + sv_size + gap + hue_w;
    let panel_h = pad * 2.0 + hdr_h + gap + sv_size + gap + ftr_h;
    let px = (right_edge - panel_w).max(46.0);
    let py = ((logical_h - STATUSLINE_HEIGHT) * 0.22)
        .clamp(12.0, (logical_h - STATUSLINE_HEIGHT - panel_h - 8.0).max(12.0));
    let panel = Rect::new(px, py, panel_w, panel_h);
    let sv_rect = Rect::new(px + pad, py + pad + hdr_h + gap, sv_size, sv_size);
    let hue_rect = Rect::new(sv_rect.right() + gap, sv_rect.y, hue_w, sv_size);
    let btn_y = sv_rect.bottom() + gap;
    let btn_w = (panel_w - pad * 2.0 - gap) * 0.5;
    let apply_rect = Rect::new(px + pad, btn_y, btn_w, ftr_h - 4.0);
    let close_rect = Rect::new(apply_rect.right() + gap, btn_y, btn_w, ftr_h - 4.0);
    (
        panel,
        vec![
            ColorPickerHitRect { rect: sv_rect, action: ColorPickerHit::SvSquare },
            ColorPickerHitRect { rect: hue_rect, action: ColorPickerHit::HueBar },
            ColorPickerHitRect { rect: apply_rect, action: ColorPickerHit::Apply },
            ColorPickerHitRect { rect: close_rect, action: ColorPickerHit::Close },
        ],
    )
}

/// Computes the centered inline Stamp Creator / Editor modal hit rects (name box + 16 monochrome outline icons).
pub fn stamp_editor_hit_rects(
    logical_w: f32,
    logical_h: f32,
    is_edit: bool,
) -> (Rect, Vec<StampEditorHitRect>) {
    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(200.0);
    let panel_w = 312.0_f32.min((logical_w - 32.0).max(220.0));
    let panel_h = 224.0_f32;
    let px = ((logical_w - panel_w) * 0.5).max(8.0);
    let py = ((usable_h - panel_h) * 0.5).max(8.0);
    let panel = Rect::new(px, py, panel_w, panel_h);

    let mut hits = Vec::with_capacity(20);
    let pad = 12.0_f32;
    let grid_y = py + 78.0;
    let cols = 8usize;
    let gap = 4.0_f32;
    let cell = ((panel_w - pad * 2.0 - gap * (cols - 1) as f32) / cols as f32).clamp(24.0, 34.0);
    for (idx, &ic) in StampIcon::ALL.iter().enumerate() {
        let r = idx / cols;
        let c = idx % cols;
        hits.push(StampEditorHitRect {
            rect: Rect::new(
                px + pad + c as f32 * (cell + gap),
                grid_y + r as f32 * (cell + gap),
                cell,
                cell,
            ),
            action: StampEditorHit::Icon(ic),
        });
    }

    let btn_y = panel.bottom() - 36.0;
    let btn_h = 24.0_f32;
    let cancel_w = 72.0_f32;
    let save_w = 76.0_f32;
    let cancel_x = panel.right() - pad - cancel_w;
    let save_x = cancel_x - 6.0 - save_w;
    hits.push(StampEditorHitRect {
        rect: Rect::new(save_x, btn_y, save_w, btn_h),
        action: StampEditorHit::Save,
    });
    hits.push(StampEditorHitRect {
        rect: Rect::new(cancel_x, btn_y, cancel_w, btn_h),
        action: StampEditorHit::Cancel,
    });
    if is_edit {
        hits.push(StampEditorHitRect {
            rect: Rect::new(px + pad, btn_y, 72.0, btn_h),
            action: StampEditorHit::Delete,
        });
    }
    (panel, hits)
}

/// Computes the compact browser-style floating Find bar (`Ctrl+F` / Find icon) with Prev/Next/Close
/// controls and a slim 3-row contextual match preview strip.
pub fn find_bar_hit_rects(
    logical_w: f32,
    logical_h: f32,
    result_count: usize,
) -> (Rect, Vec<FindBarHitRect>) {
    let bar_w = 380.0_f32.min((logical_w - 108.0).max(220.0));
    let bar_h = 30.0_f32;
    let bx = ((logical_w - bar_w) * 0.5).max(46.0);
    let by = 8.0_f32;

    let visible_rows = result_count.min(3);
    let row_h = 19.0_f32;
    let drop_h = if visible_rows > 0 {
        4.0 + visible_rows as f32 * row_h
    } else {
        0.0
    };
    let usable_h = (logical_h - STATUSLINE_HEIGHT - 16.0).max(bar_h);
    let total_h = (bar_h + drop_h).min(usable_h);
    let panel = Rect::new(bx, by, bar_w, total_h);

    let mut hits = Vec::with_capacity(3 + visible_rows);
    let close_x = bx + bar_w - 26.0;
    let next_x = close_x - 24.0;
    let prev_x = next_x - 24.0;
    hits.push(FindBarHitRect {
        rect: Rect::new(prev_x, by + 4.0, 22.0, 22.0),
        action: FindBarHit::Prev,
    });
    hits.push(FindBarHitRect {
        rect: Rect::new(next_x, by + 4.0, 22.0, 22.0),
        action: FindBarHit::Next,
    });
    hits.push(FindBarHitRect {
        rect: Rect::new(close_x, by + 4.0, 22.0, 22.0),
        action: FindBarHit::Close,
    });
    for i in 0..visible_rows {
        let ry = by + bar_h + 2.0 + i as f32 * row_h;
        if ry + row_h > by + total_h {
            break;
        }
        hits.push(FindBarHitRect {
            rect: Rect::new(bx + 4.0, ry, bar_w - 8.0, row_h),
            action: FindBarHit::Result(i),
        });
    }
    (panel, hits)
}

fn right_inspector_tooltip(
    action: RightInspectorHit,
    colors: &[[u8; 4]],
    stamps: &[StampDisplayItem],
    bookmarks: &[crate::model::Bookmark],
    popped_out: bool,
) -> Option<String> {
    match action {
        RightInspectorHit::ToggleFold => Some("Collapse / Expand Inspector".into()),
        RightInspectorHit::TogglePopOut => Some(if popped_out {
            "Dock Inspector to right edge".into()
        } else {
            "Pop out floating Inspector".into()
        }),
        RightInspectorHit::CloseApp => Some("Close Covalence (asks to save)".into()),
        RightInspectorHit::ResizeLeftEdge => Some("Drag to resize width".into()),
        RightInspectorHit::ResizeCorner => Some("Drag bottom-left corner to scale smoothly".into()),
        RightInspectorHit::SectionSplitter(_) => Some("Drag to resize section height".into()),
        RightInspectorHit::Shape(sh) => Some(PenToolKind::Shape(sh).tooltip().into()),
        RightInspectorHit::ToggleShapeFill => Some("Toggle translucent shape fill".into()),
        RightInspectorHit::GeometryTool(k) => Some(format!("Place {} overlay on page", k.label())),
        RightInspectorHit::GeometryHide => Some("Hide active Geometry Tool overlay".into()),
        RightInspectorHit::StrokeStyle(st) => Some(format!("Stroke Style: {}", st.label())),
        RightInspectorHit::SelectMode(SelectMode::Rect) => Some("Rectangular marquee selection".into()),
        RightInspectorHit::SelectMode(SelectMode::Lasso) => Some("Freeform lasso selection".into()),
        RightInspectorHit::SelectFlipH => Some("Flip selected objects horizontally".into()),
        RightInspectorHit::SelectFlipV => Some("Flip selected objects vertically".into()),
        RightInspectorHit::SelectDuplicate => Some("Duplicate selected objects [Ctrl+D]".into()),
        RightInspectorHit::ColorIndex(idx) => {
            let c = colors.get(idx).copied().unwrap_or([255, 255, 255, 255]);
            if idx < 9 {
                Some(format!("Color {} [{}]  #{:02X}{:02X}{:02X}", idx + 1, idx + 1, c[0], c[1], c[2]))
            } else {
                Some(format!("Color {}  #{:02X}{:02X}{:02X}", idx + 1, c[0], c[1], c[2]))
            }
        }
        RightInspectorHit::OpenColorPicker => Some("Custom Color Picker (HSV)".into()),
        RightInspectorHit::Width(w) => Some(format!("Stroke Width {:.1}pt ([ / ])", w)),
        RightInspectorHit::WidthSlider => Some("Continuous Width Slider ([ / ])".into()),
        RightInspectorHit::FontDropdownToggle => Some("Choose installed native font family".into()),
        RightInspectorHit::FormatBold => Some("Bold (Ctrl+B in text box)".into()),
        RightInspectorHit::FormatItalic => Some("Italic (Ctrl+I in text box)".into()),
        RightInspectorHit::FormatUnderline => Some("Underline (Ctrl+U in text box)".into()),
        RightInspectorHit::FormatStrikethrough => Some("Strikethrough".into()),
        RightInspectorHit::FontSizeDec => Some("Decrease font size (-1 pt)".into()),
        RightInspectorHit::FontSizeInc => Some("Increase font size (+1 pt)".into()),
        RightInspectorHit::StampPick(i) => stamps
            .get(i)
            .map(|s| format!("Place stamp '{}'", s.name)),
        RightInspectorHit::StampAdd => Some("Create New Stamp from selection".into()),
        RightInspectorHit::StampEdit(i) => stamps
            .get(i)
            .map(|s| format!("Edit stamp '{}' (name & icon)", s.name)),
        RightInspectorHit::StampDelete(i) => stamps
            .get(i)
            .map(|s| format!("Delete stamp '{}'", s.name)),
        RightInspectorHit::PageJump(i) => Some(format!("Jump to Page {}", i + 1)),
        RightInspectorHit::PageRotateCcw(i) => Some(format!("Rotate Page {} -90 deg", i + 1)),
        RightInspectorHit::SignatureOpen => Some("Open Signing Pad & saved signatures (:sign)".into()),
        RightInspectorHit::PageRotateCw(i) => Some(format!("Rotate Page {} +90 deg", i + 1)),
        RightInspectorHit::PageInsertAfter(i) => Some(format!("Insert Blank Page after p.{}", i + 1)),
        RightInspectorHit::PageDelete(i) => Some(format!("Delete Blank Page {}", i + 1)),
        RightInspectorHit::BookmarkAdd => Some("Bookmark current page (Ctrl+B)".into()),
        RightInspectorHit::BookmarkJump(i) => bookmarks
            .get(i)
            .map(|b| format!("Jump to '{}' (Page {})", b.label, b.page_index + 1)),
        RightInspectorHit::BookmarkEdit(i) => bookmarks
            .get(i)
            .map(|b| format!("Rename bookmark '{}'", b.label)),
        RightInspectorHit::BookmarkDelete(i) => bookmarks
            .get(i)
            .map(|b| format!("Delete bookmark '{}'", b.label)),
        RightInspectorHit::TocPage(p) | RightInspectorHit::MarkPage(p) => {
            Some(format!("Jump to Page {}", p + 1))
        }
    }
}

/// Computes `(panel, buttons)` for the centered Close-Application Save Confirmation modal.
pub fn close_confirm_hit_rects(logical_w: f32, logical_h: f32) -> (Rect, Vec<CloseConfirmHitRect>) {
    let pw = 456.0_f32.min((logical_w - 32.0).max(280.0));
    let ph = 136.0_f32;
    let px = ((logical_w - pw) * 0.5).max(12.0);
    let py = ((logical_h - STATUSLINE_HEIGHT - ph) * 0.5).max(16.0);
    let panel = Rect::new(px, py, pw, ph);

    let pad = 14.0_f32;
    let gap = 6.0_f32;
    let btn_h = 28.0_f32;
    let btn_y = panel.bottom() - pad - btn_h;
    let bw = ((pw - pad * 2.0 - gap * 3.0) / 4.0).max(48.0);
    let acts = [
        CloseConfirmHit::SavePdf,
        CloseConfirmHit::SaveDraft,
        CloseConfirmHit::DontSave,
        CloseConfirmHit::Cancel,
    ];
    let hits = acts
        .iter()
        .enumerate()
        .map(|(i, &action)| CloseConfirmHitRect {
            rect: Rect::new(px + pad + i as f32 * (bw + gap), btn_y, bw, btn_h),
            action,
        })
        .collect();
    (panel, hits)
}

/// Computes `(panel, buttons)` for the centered Bookmark Rename / Add modal.
pub fn bookmark_editor_hit_rects(
    logical_w: f32,
    logical_h: f32,
) -> (Rect, Vec<BookmarkEditorHitRect>) {
    let pw = 340.0_f32.min((logical_w - 32.0).max(240.0));
    let ph = 122.0_f32;
    let px = ((logical_w - pw) * 0.5).max(12.0);
    let py = ((logical_h - STATUSLINE_HEIGHT - ph) * 0.5).max(16.0);
    let panel = Rect::new(px, py, pw, ph);

    let pad = 14.0_f32;
    let btn_h = 26.0_f32;
    let btn_y = panel.bottom() - pad - btn_h;
    let cancel_w = 72.0_f32;
    let save_w = 76.0_f32;
    let cancel_x = panel.right() - pad - cancel_w;
    let save_x = cancel_x - 6.0 - save_w;
    let hits = vec![
        BookmarkEditorHitRect {
            rect: Rect::new(px + pad, btn_y, 72.0, btn_h),
            action: BookmarkEditorHit::Delete,
        },
        BookmarkEditorHitRect {
            rect: Rect::new(save_x, btn_y, save_w, btn_h),
            action: BookmarkEditorHit::Save,
        },
        BookmarkEditorHitRect {
            rect: Rect::new(cancel_x, btn_y, cancel_w, btn_h),
            action: BookmarkEditorHit::Cancel,
        },
    ];
    (panel, hits)
}

#[allow(clippy::too_many_arguments)]
fn draw_tooltip_smart(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    btn_rect_logical: Rect,
    text: &str,
    logical_w: f32,
    logical_h: f32,
    prefer_left: bool,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> DamageRect {
    let px = 9.5 * sf;
    let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, text, px);
    let pad_x = 6.0 * sf;
    let box_w = tw + pad_x * 2.0;
    let box_h = 20.0 * sf;
    let bx = if prefer_left {
        (btn_rect_logical.x * sf - box_w - 8.0 * sf).max(6.0 * sf)
    } else {
        ((btn_rect_logical.right() + 8.0) * sf).min((logical_w * sf - box_w - 6.0 * sf).max(4.0 * sf))
    };
    let usable_h_px = (logical_h - STATUSLINE_HEIGHT).max(24.0) * sf;
    let by = ((btn_rect_logical.y + btn_rect_logical.h * 0.5) * sf - box_h * 0.5)
        .clamp(4.0 * sf, (usable_h_px - box_h - 4.0 * sf).max(4.0 * sf));
    let r = Rect::new(bx, by, box_w, box_h);
    fill_rect(pixmap, r, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, r, theme.accent, 1.2 * sf, None);
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            text,
            r.x + pad_x,
            r.y + (r.h + asc) * 0.5 - sf,
            px,
            theme.fg,
        );
    }
    rect_to_damage(r, 3.0 * sf, phys_w, phys_h)
}

/// Renders the ultra-slim 1-column Photoshop-style Left Tool Rail with monochrome GTK4 outline icons
/// and centered collapse/expand arrow tab.
#[allow(clippy::too_many_arguments)]
fn draw_left_tool_rail_at(
    pixmap: &mut Pixmap,
    _font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
    off_x: f32,
    off_y: f32,
) {
    let (panel_l, tab_l, hits) = left_rail_hit_rects(logical_w, logical_h, state.toolbar_folded);
    let shift = |r: Rect| Rect::new(r.x + off_x, r.y + off_y, r.w, r.h);
    let theme = state.theme;

    // Centered collapse/expand arrow tab (`<` when open, `>` when folded)
    let tab = shift(scale_rect(tab_l, sf));
    fill_rect_replace(pixmap, tab, chrome_bar_bg(theme));
    stroke_rect(pixmap, tab, theme.border, 1.1 * sf, None);
    let mx = tab.x + tab.w * 0.5;
    let my = tab.y + tab.h * 0.5;
    let ah = 3.8 * sf;
    if state.toolbar_folded {
        stroke_sharp_poly(
            pixmap,
            &[(mx - ah * 0.5, my - ah), (mx + ah * 0.6, my), (mx - ah * 0.5, my + ah)],
            false,
            theme.fg,
            1.4 * sf,
        );
        return;
    } else {
        stroke_sharp_poly(
            pixmap,
            &[(mx + ah * 0.5, my - ah), (mx - ah * 0.6, my), (mx + ah * 0.5, my + ah)],
            false,
            theme.fg,
            1.4 * sf,
        );
    }

    let panel = shift(scale_rect(panel_l, sf));
    fill_rect_replace(pixmap, panel, chrome_bar_bg(theme));
    draw_sharp_line(
        pixmap,
        Point::new(panel.right() - 0.5 * sf, panel.y),
        Point::new(panel.right() - 0.5 * sf, panel.bottom()),
        theme.border,
        1.2 * sf,
    );

    let mut last_tool_bottom: Option<f32> = None;
    for hit in &hits {
        if hit.action == LeftRailAction::ToggleFold {
            continue;
        }
        let br = shift(scale_rect(hit.rect, sf));
        let active = match hit.action {
            LeftRailAction::Tool(t) => state.mode == RenderMode::Pen && state.pen_tool == t,
            LeftRailAction::Find => state.extras.search_bar_open,
            LeftRailAction::Split => state.extras.split_active,
            LeftRailAction::InvertPaper => state.extras.invert_paper,
            LeftRailAction::Layers => state.extras.layers_panel_open,
            LeftRailAction::Settings => state.settings_open,
            LeftRailAction::Help => state.help_open,
            _ => false,
        };
        if active {
            fill_rect(pixmap, br, with_alpha(theme.accent, 64));
            stroke_rect(pixmap, br, theme.accent, 1.1 * sf, None);
            fill_rect(pixmap, Rect::new(br.x, br.y, 2.0 * sf, br.h), theme.accent);
        } else {
            fill_rect(pixmap, br, with_alpha(theme.surface, 95));
            stroke_rect(pixmap, br, with_alpha(theme.border, 120), 0.7 * sf, None);
        }

        match hit.action {
            LeftRailAction::Tool(tool) => {
                draw_palette_tool_icon(pixmap, tool, br, active, theme, sf);
                last_tool_bottom = Some(br.bottom());
            }
            other => draw_rail_action_icon(pixmap, other, br, active, theme, sf),
        }
    }

    // Crisp horizontal divider separating drawing tools from document actions
    if let Some(yb) = last_tool_bottom {
        let dy = yb + 5.0 * sf;
        draw_sharp_line(
            pixmap,
            Point::new(panel.x + 5.0 * sf, dy),
            Point::new(panel.right() - 5.0 * sf, dy),
            theme.border,
            1.0 * sf,
        );
    }
}

/// Lean single-color GTK4 outline icons for the Left Tool Rail document actions (zero text, zero childish emojis).
fn draw_rail_action_icon(
    pixmap: &mut Pixmap,
    action: LeftRailAction,
    br: Rect,
    selected: bool,
    theme: &Theme,
    sf: f32,
) {
    let cx = br.x + br.w * 0.5;
    let cy = br.y + br.h * 0.5;
    let u = (br.w.min(br.h) * 0.036).max(0.48);
    let col = if selected { theme.accent } else { theme.fg };
    let sw = (1.25 * sf).max(1.0);

    match action {
        LeftRailAction::Save => {
            // Floppy disk outline
            let outer = [
                (cx - 6.8 * u, cy - 6.8 * u),
                (cx + 4.2 * u, cy - 6.8 * u),
                (cx + 6.8 * u, cy - 4.2 * u),
                (cx + 6.8 * u, cy + 6.8 * u),
                (cx - 6.8 * u, cy + 6.8 * u),
            ];
            stroke_sharp_poly(pixmap, &outer, true, col, sw);
            stroke_rect(pixmap, Rect::new(cx - 3.6 * u, cy - 6.8 * u, 6.2 * u, 4.4 * u), col, sw * 0.9, None);
            stroke_rect(pixmap, Rect::new(cx - 4.2 * u, cy + 1.0 * u, 8.4 * u, 5.8 * u), col, sw * 0.9, None);
        }
        LeftRailAction::Undo => {
            // Sharp U-turn arrow pointing left
            let pts = [
                (cx - 6.2 * u, cy - 2.4 * u),
                (cx + 3.2 * u, cy - 2.4 * u),
                (cx + 6.4 * u, cy + 0.8 * u),
                (cx + 6.4 * u, cy + 3.6 * u),
                (cx + 3.2 * u, cy + 6.2 * u),
                (cx - 2.4 * u, cy + 6.2 * u),
            ];
            stroke_sharp_poly(pixmap, &pts, false, col, sw);
            stroke_sharp_poly(
                pixmap,
                &[(cx - 2.6 * u, cy - 6.0 * u), (cx - 6.6 * u, cy - 2.4 * u), (cx - 2.6 * u, cy + 1.2 * u)],
                false,
                col,
                sw,
            );
        }
        LeftRailAction::Redo => {
            // Sharp U-turn arrow pointing right
            let pts = [
                (cx + 6.2 * u, cy - 2.4 * u),
                (cx - 3.2 * u, cy - 2.4 * u),
                (cx - 6.4 * u, cy + 0.8 * u),
                (cx - 6.4 * u, cy + 3.6 * u),
                (cx - 3.2 * u, cy + 6.2 * u),
                (cx + 2.4 * u, cy + 6.2 * u),
            ];
            stroke_sharp_poly(pixmap, &pts, false, col, sw);
            stroke_sharp_poly(
                pixmap,
                &[(cx + 2.6 * u, cy - 6.0 * u), (cx + 6.6 * u, cy - 2.4 * u), (cx + 2.6 * u, cy + 1.2 * u)],
                false,
                col,
                sw,
            );
        }
        LeftRailAction::Find => {
            // Magnifying glass outline
            let lr = Rect::new(cx - 6.8 * u, cy - 6.8 * u, 9.6 * u, 9.6 * u);
            if let Some(p) = ellipse_path(lr) {
                let sp = solid_paint(col);
                let st = SkiaStroke { width: sw, ..Default::default() };
                pixmap.stroke_path(&p, &sp, &st, Transform::identity(), None);
            }
            draw_sharp_line(
                pixmap,
                Point::new(cx + 1.6 * u, cy + 1.6 * u),
                Point::new(cx + 7.0 * u, cy + 7.0 * u),
                col,
                sw * 1.15,
            );
        }
        LeftRailAction::Split => {
            // Split two-pane outline
            stroke_rect(pixmap, Rect::new(cx - 7.4 * u, cy - 5.6 * u, 14.8 * u, 11.2 * u), col, sw, None);
            draw_sharp_line(
                pixmap,
                Point::new(cx, cy - 5.6 * u),
                Point::new(cx, cy + 5.6 * u),
                col,
                sw,
            );
        }
        LeftRailAction::InvertPaper => {
            // Half-filled contrast circle outline (Dark Paper toggle)
            let cr = Rect::new(cx - 6.4 * u, cy - 6.4 * u, 12.8 * u, 12.8 * u);
            if let Some(p) = ellipse_path(cr) {
                let sp = solid_paint(col);
                let st = SkiaStroke { width: sw, ..Default::default() };
                pixmap.stroke_path(&p, &sp, &st, Transform::identity(), None);
            }
            draw_sharp_line(pixmap, Point::new(cx, cy - 6.2 * u), Point::new(cx, cy + 6.2 * u), col, sw);
            fill_rect(pixmap, Rect::new(cx, cy - 3.6 * u, 3.6 * u, 7.2 * u), col);
        }
        LeftRailAction::Rotate => {
            // 90-degree clockwise rotate outline
            let arc = [
                (cx - 5.2 * u, cy + 4.8 * u),
                (cx - 5.2 * u, cy - 4.4 * u),
                (cx + 4.4 * u, cy - 4.4 * u),
                (cx + 4.4 * u, cy + 2.6 * u),
            ];
            stroke_sharp_poly(pixmap, &arc, false, col, sw);
            stroke_sharp_poly(
                pixmap,
                &[(cx + 1.4 * u, cy + 0.2 * u), (cx + 4.4 * u, cy + 3.4 * u), (cx + 7.4 * u, cy + 0.2 * u)],
                false,
                col,
                sw,
            );
        }
        LeftRailAction::Layers => {
            // Crisp monochrome stacked isometric layers outline (3 stacked diamonds)
            let top_poly = [
                (cx, cy - 6.6 * u),
                (cx + 6.8 * u, cy - 3.0 * u),
                (cx, cy + 0.6 * u),
                (cx - 6.8 * u, cy - 3.0 * u),
            ];
            stroke_sharp_poly(pixmap, &top_poly, true, col, sw);
            let mid_poly = [
                (cx - 6.4 * u, cy + 0.6 * u),
                (cx, cy + 3.8 * u),
                (cx + 6.4 * u, cy + 0.6 * u),
            ];
            stroke_sharp_poly(pixmap, &mid_poly, false, col, sw * 0.95);
            let bot_poly = [
                (cx - 6.4 * u, cy + 3.8 * u),
                (cx, cy + 7.0 * u),
                (cx + 6.4 * u, cy + 3.8 * u),
            ];
            stroke_sharp_poly(pixmap, &bot_poly, false, col, sw * 0.95);
        }
        LeftRailAction::Revert => {
            // Double-back rewind / revert outline
            let box_pts = [
                (cx - 5.6 * u, cy - 4.2 * u),
                (cx + 5.6 * u, cy - 4.2 * u),
                (cx + 5.6 * u, cy + 5.4 * u),
                (cx - 5.6 * u, cy + 5.4 * u),
                (cx - 5.6 * u, cy + 1.2 * u),
            ];
            stroke_sharp_poly(pixmap, &box_pts, false, col, sw);
            stroke_sharp_poly(
                pixmap,
                &[(cx - 2.4 * u, cy - 7.0 * u), (cx - 6.0 * u, cy - 4.2 * u), (cx - 2.4 * u, cy - 1.4 * u)],
                false,
                col,
                sw,
            );
        }
        LeftRailAction::Settings => {
            // Crisp hexagonal nut + inner hole outline (Settings)
            let hex = [
                (cx - 6.8 * u, cy),
                (cx - 3.4 * u, cy - 6.0 * u),
                (cx + 3.4 * u, cy - 6.0 * u),
                (cx + 6.8 * u, cy),
                (cx + 3.4 * u, cy + 6.0 * u),
                (cx - 3.4 * u, cy + 6.0 * u),
            ];
            stroke_sharp_poly(pixmap, &hex, true, col, sw);
            stroke_rect(pixmap, Rect::new(cx - 2.2 * u, cy - 2.2 * u, 4.4 * u, 4.4 * u), col, sw * 0.9, None);
        }
        LeftRailAction::Help => {
            // Clean wireframe question mark outline
            let q = [
                (cx - 3.6 * u, cy - 3.6 * u),
                (cx - 2.0 * u, cy - 6.2 * u),
                (cx + 2.4 * u, cy - 6.2 * u),
                (cx + 4.0 * u, cy - 3.6 * u),
                (cx + 3.2 * u, cy - 0.8 * u),
                (cx, cy + 1.2 * u),
                (cx, cy + 3.2 * u),
            ];
            stroke_sharp_poly(pixmap, &q, false, col, sw * 1.05);
            fill_rect(pixmap, Rect::new(cx - 1.2 * u, cy + 5.2 * u, 2.4 * u, 2.4 * u), col);
        }
        _ => {}
    }
}

/// Draws any of the 16 lean monochrome GTK4 wireframe outline `StampIcon`s (zero childish emojis!).
fn draw_stamp_icon(
    pixmap: &mut Pixmap,
    icon: StampIcon,
    br: Rect,
    col: [u8; 4],
    sf: f32,
) {
    let cx = br.x + br.w * 0.5;
    let cy = br.y + br.h * 0.5;
    let u = (br.w.min(br.h) * 0.042).max(0.45);
    let sw = (1.2 * sf).max(1.0);

    match icon {
        StampIcon::Star => {
            let mut pts = Vec::with_capacity(10);
            for k in 0..10 {
                let ang = -std::f32::consts::FRAC_PI_2 + k as f32 * std::f32::consts::PI / 5.0;
                let r = if k % 2 == 0 { 7.4 * u } else { 3.2 * u };
                pts.push((cx + ang.cos() * r, cy + ang.sin() * r));
            }
            stroke_sharp_poly(pixmap, &pts, true, col, sw);
        }
        StampIcon::Check => {
            stroke_sharp_poly(
                pixmap,
                &[(cx - 6.2 * u, cy + 0.4 * u), (cx - 1.6 * u, cy + 5.2 * u), (cx + 6.6 * u, cy - 5.2 * u)],
                false,
                col,
                sw * 1.15,
            );
        }
        StampIcon::Cross => {
            draw_sharp_line(pixmap, Point::new(cx - 5.6 * u, cy - 5.6 * u), Point::new(cx + 5.6 * u, cy + 5.6 * u), col, sw * 1.1);
            draw_sharp_line(pixmap, Point::new(cx + 5.6 * u, cy - 5.6 * u), Point::new(cx - 5.6 * u, cy + 5.6 * u), col, sw * 1.1);
        }
        StampIcon::Bookmark => {
            let pts = [
                (cx - 4.8 * u, cy - 6.6 * u),
                (cx + 4.8 * u, cy - 6.6 * u),
                (cx + 4.8 * u, cy + 6.8 * u),
                (cx, cy + 2.8 * u),
                (cx - 4.8 * u, cy + 6.8 * u),
            ];
            stroke_sharp_poly(pixmap, &pts, true, col, sw);
        }
        StampIcon::Flag => {
            draw_sharp_line(pixmap, Point::new(cx - 5.0 * u, cy - 6.8 * u), Point::new(cx - 5.0 * u, cy + 7.0 * u), col, sw);
            let fl = [
                (cx - 5.0 * u, cy - 6.4 * u),
                (cx + 6.0 * u, cy - 3.2 * u),
                (cx - 5.0 * u, cy + 0.6 * u),
            ];
            stroke_sharp_poly(pixmap, &fl, false, col, sw);
        }
        StampIcon::Heart => {
            let pts = [
                (cx, cy + 6.6 * u),
                (cx - 6.8 * u, cy - 0.6 * u),
                (cx - 5.2 * u, cy - 5.4 * u),
                (cx - 1.4 * u, cy - 5.4 * u),
                (cx, cy - 2.8 * u),
                (cx + 1.4 * u, cy - 5.4 * u),
                (cx + 5.2 * u, cy - 5.4 * u),
                (cx + 6.8 * u, cy - 0.6 * u),
            ];
            stroke_sharp_poly(pixmap, &pts, true, col, sw);
        }
        StampIcon::Bolt => {
            let pts = [
                (cx + 1.4 * u, cy - 7.0 * u),
                (cx - 4.8 * u, cy + 0.6 * u),
                (cx + 0.4 * u, cy + 0.6 * u),
                (cx - 1.6 * u, cy + 7.2 * u),
                (cx + 5.0 * u, cy - 0.8 * u),
                (cx - 0.2 * u, cy - 0.8 * u),
            ];
            stroke_sharp_poly(pixmap, &pts, true, col, sw);
        }
        StampIcon::Circle => {
            if let Some(p) = ellipse_path(Rect::new(cx - 6.2 * u, cy - 6.2 * u, 12.4 * u, 12.4 * u)) {
                let sp = solid_paint(col);
                let st = SkiaStroke { width: sw, ..Default::default() };
                pixmap.stroke_path(&p, &sp, &st, Transform::identity(), None);
            }
        }
        StampIcon::Triangle => {
            stroke_sharp_poly(
                pixmap,
                &[(cx, cy - 6.4 * u), (cx + 6.8 * u, cy + 5.6 * u), (cx - 6.8 * u, cy + 5.6 * u)],
                true,
                col,
                sw,
            );
        }
        StampIcon::Square => {
            stroke_rect(pixmap, Rect::new(cx - 5.8 * u, cy - 5.8 * u, 11.6 * u, 11.6 * u), col, sw, None);
        }
        StampIcon::Diamond => {
            stroke_sharp_poly(
                pixmap,
                &[(cx, cy - 6.8 * u), (cx + 6.2 * u, cy), (cx, cy + 6.8 * u), (cx - 6.2 * u, cy)],
                true,
                col,
                sw,
            );
        }
        StampIcon::Arrow => {
            draw_sharp_line(pixmap, Point::new(cx - 6.4 * u, cy), Point::new(cx + 6.4 * u, cy), col, sw);
            stroke_sharp_poly(
                pixmap,
                &[(cx + 2.0 * u, cy - 4.2 * u), (cx + 6.4 * u, cy), (cx + 2.0 * u, cy + 4.2 * u)],
                false,
                col,
                sw,
            );
        }
        StampIcon::Sigma => {
            stroke_sharp_poly(
                pixmap,
                &[
                    (cx + 5.4 * u, cy - 6.0 * u),
                    (cx - 5.4 * u, cy - 6.0 * u),
                    (cx + 1.0 * u, cy),
                    (cx - 5.4 * u, cy + 6.0 * u),
                    (cx + 5.4 * u, cy + 6.0 * u),
                ],
                false,
                col,
                sw,
            );
        }
        StampIcon::Pi => {
            draw_sharp_line(pixmap, Point::new(cx - 6.2 * u, cy - 4.8 * u), Point::new(cx + 6.2 * u, cy - 4.8 * u), col, sw);
            draw_sharp_line(pixmap, Point::new(cx - 2.8 * u, cy - 4.8 * u), Point::new(cx - 2.8 * u, cy + 6.0 * u), col, sw);
            draw_sharp_line(pixmap, Point::new(cx + 2.8 * u, cy - 4.8 * u), Point::new(cx + 2.8 * u, cy + 6.0 * u), col, sw);
        }
        StampIcon::Infinity => {
            stroke_sharp_poly(
                pixmap,
                &[
                    (cx, cy),
                    (cx - 3.6 * u, cy - 3.6 * u),
                    (cx - 6.8 * u, cy),
                    (cx - 3.6 * u, cy + 3.6 * u),
                    (cx, cy),
                    (cx + 3.6 * u, cy - 3.6 * u),
                    (cx + 6.8 * u, cy),
                    (cx + 3.6 * u, cy + 3.6 * u),
                ],
                true,
                col,
                sw,
            );
        }
        StampIcon::Pen => {
            stroke_sharp_poly(
                pixmap,
                &[
                    (cx - 6.2 * u, cy + 6.2 * u),
                    (cx - 3.6 * u, cy + 0.8 * u),
                    (cx + 3.6 * u, cy - 6.4 * u),
                    (cx + 6.4 * u, cy - 3.6 * u),
                    (cx - 0.8 * u, cy + 3.6 * u),
                ],
                true,
                col,
                sw,
            );
        }
    }
}

/// Renders the Photoshop-style Right Inspector (full-height docked OR top-right pop-out floating
/// window with smooth bottom-right corner resize and 6 resizable sections: Shapes, Colors, Width,
/// Stamps, Pages with expanded dimensions, and Outline/Marks!).
#[allow(clippy::too_many_arguments)]
fn draw_right_inspector_at(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
    off_x: f32,
    off_y: f32,
) {
    let (panel_l, tab_l, hits) = right_inspector_hit_rects_for_tool(
        logical_w,
        logical_h,
        state.extras.right_panel_folded,
        state.extras.right_panel_width,
        state.extras.right_panel_popped_out,
        state.extras.right_panel_float_size,
        state.extras.right_section_weights,
        state.palette_colors.len(),
        state.extras.stamps.len(),
        state.doc.page_count(),
        state.extras.pages_scroll,
        state.doc.bookmarks.len(),
        state.extras.outline,
        state.extras.marks,
        state.extras.toc_scroll,
        state.pen_tool,
    );
    let shift = |r: Rect| Rect::new(r.x + off_x, r.y + off_y, r.w, r.h);
    let theme = state.theme;

    // Folded state: minimal `<` tab on right-middle edge
    let tab = shift(scale_rect(tab_l, sf));
    if state.extras.right_panel_folded {
        fill_rect_replace(pixmap, tab, chrome_bar_bg(theme));
        stroke_rect(pixmap, tab, theme.border, 1.1 * sf, None);
        let mx = tab.x + tab.w * 0.5;
        let my = tab.y + tab.h * 0.5;
        let ah = 3.8 * sf;
        stroke_sharp_poly(
            pixmap,
            &[(mx + ah * 0.5, my - ah), (mx - ah * 0.6, my), (mx + ah * 0.5, my + ah)],
            false,
            theme.fg,
            1.4 * sf,
        );
        return;
    }

    let panel = shift(scale_rect(panel_l, sf));
    fill_rect_replace(pixmap, panel, chrome_bar_bg(theme));
    if state.extras.right_panel_popped_out {
        stroke_rect(pixmap, panel, theme.accent, 1.4 * sf, None);
    } else {
        draw_sharp_line(
            pixmap,
            Point::new(panel.x + 0.5 * sf, panel.y),
            Point::new(panel.x + 0.5 * sf, panel.bottom()),
            theme.border,
            1.2 * sf,
        );
    }
    // Middle `>` collapse arrow tab docked on left edge of inspector (both docked & popped-out)
    fill_rect_replace(pixmap, tab, chrome_bar_bg(theme));
    stroke_rect(pixmap, tab, theme.border, 1.1 * sf, None);
    let mx = tab.x + tab.w * 0.5;
    let my = tab.y + tab.h * 0.5;
    let ah = 3.8 * sf;
    stroke_sharp_poly(
        pixmap,
        &[(mx - ah * 0.5, my - ah), (mx + ah * 0.6, my), (mx - ah * 0.5, my + ah)],
        false,
        theme.fg,
        1.4 * sf,
    );

    let section_panel_l = if state.extras.right_panel_popped_out {
        Rect::new(panel_l.x, panel_l.y, panel_l.w, (panel_l.h - 14.0).max(200.0))
    } else {
        panel_l
    };
    let (hdr_l, sections) =
        compute_right_inspector_sections(section_panel_l, state.extras.right_section_weights);
    let hdr = shift(scale_rect(hdr_l, sf));
    let hdr_px = 9.2 * sf;
    let (hdr_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    {
        let title_raw = if state.extras.right_panel_popped_out {
            "INSPECTOR [FLOAT]"
        } else {
            "INSPECTOR"
        };
        let avail_t = (hdr.w - 58.0 * sf).max(24.0 * sf);
        let title = truncate_text_to_width(font_atlas, FontFamilyHint::Monospace, title_raw, hdr_px, avail_t);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            title,
            hdr.x + 28.0 * sf,
            hdr.y + (hdr.h + hdr_asc) * 0.5 - sf,
            hdr_px,
            theme.accent,
        );
    }
    draw_sharp_line(
        pixmap,
        Point::new(panel.x + 4.0 * sf, hdr.bottom()),
        Point::new(panel.right() - 4.0 * sf, hdr.bottom()),
        theme.border,
        0.9 * sf,
    );

    // Draw section headers & horizontal draggable splitter bars
    let titles: [&str; 7] = [
        if state.pen_tool == PenToolKind::Geometry {
            "GEOMETRY"
        } else {
            "SHAPES"
        },
        "COLORS",
        if state.pen_tool == PenToolKind::Select {
            "SELECT"
        } else {
            "WIDTH"
        },
        "TEXT",
        "STAMPS",
        "PAGES",
        "BOOKMARKS",
    ];
    let sec_px = 8.4 * sf;
    let (sec_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, sec_px);
    for (i, sec) in sections.iter().enumerate() {
        let sh = shift(scale_rect(sec.header, sf));
        {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                titles[i],
                sh.x + 2.0 * sf,
                sh.y + (sh.h + sec_asc) * 0.5 - sf,
                sec_px,
                theme.fg_muted,
            );
        }
        if let Some(sp_l) = sec.splitter {
            let sp = shift(scale_rect(sp_l, sf));
            let sy = sp.y + sp.h * 0.5;
            draw_sharp_line(
                pixmap,
                Point::new(sp.x + 4.0 * sf, sy),
                Point::new(sp.right() - 4.0 * sf, sy),
                theme.border,
                0.9 * sf,
            );
            // Tiny centered drag pill indicating resizable section height
            let gx = sp.x + sp.w * 0.5;
            fill_rect(
                pixmap,
                Rect::new(gx - 10.0 * sf, sy - 1.0 * sf, 20.0 * sf, 2.0 * sf),
                with_alpha(theme.fg_muted, 130),
            );
        }
    }

    // Empty hints for Stamps & Outline when empty
    if state.extras.stamps.is_empty() {
        let sb = shift(scale_rect(sections[4].body, sf));
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "Select ink, click [+] to save stamp",
            sb.x + 2.0 * sf,
            sb.y + 13.0 * sf,
            8.5 * sf,
            theme.fg_muted,
        );
    }
    if state.doc.bookmarks.is_empty() && state.extras.outline.is_empty() && state.extras.marks.is_empty() {
        let tb = shift(scale_rect(sections[6].body, sf));
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "Click [+] or Ctrl+B to bookmark",
            tb.x + 2.0 * sf,
            tb.y + 13.0 * sf,
            8.5 * sf,
            theme.fg_muted,
        );
    }

    // Draw live font size readout between `-` and `+` in the `TEXT` section
    {
        let dec_r = hits
            .iter()
            .find(|h| h.action == RightInspectorHit::FontSizeDec)
            .map(|h| shift(scale_rect(h.rect, sf)));
        let inc_r = hits
            .iter()
            .find(|h| h.action == RightInspectorHit::FontSizeInc)
            .map(|h| shift(scale_rect(h.rect, sf)));
        if let (Some(dr), Some(ir)) = (dec_r, inc_r) {
            let mid_x0 = dr.right();
            let mid_w = (ir.x - mid_x0).max(8.0 * sf);
            let sz_str = format!("{:.0}", state.extras.active_text_size_pt.round());
            let sz_px = 9.0 * sf;
            let (sasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, sz_px);
            let sw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &sz_str, sz_px);
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &sz_str,
                mid_x0 + (mid_w - sw) * 0.5,
                dr.y + (dr.h + sasc) * 0.5 - sf,
                sz_px,
                theme.fg,
            );
        }
    }

    let (active_width, slider_lo, slider_hi) = match state.pen_tool {
        PenToolKind::Highlighter => (state.highlighter_width, 4.0_f32, 36.0_f32),
        PenToolKind::Eraser => (state.eraser_radius, 4.0_f32, 40.0_f32),
        _ => (state.pen_width, 0.5_f32, 14.0_f32),
    };
    let row_px = 8.8 * sf;
    let (row_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, row_px);

    let mut toc_row_cursor = state.extras.toc_scroll;
    let mut mark_row_cursor = 0usize;

    for hit in &hits {
        let br = shift(scale_rect(hit.rect, sf));
        match hit.action {
            RightInspectorHit::ToggleFold => {}
            RightInspectorHit::TogglePopOut => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.8 * sf, None);
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let d = 3.6 * sf;
                if state.extras.right_panel_popped_out {
                    // Dock-back inward arrow `↘`
                    draw_sharp_line(pixmap, Point::new(cx - d, cy - d), Point::new(cx + d, cy + d), theme.fg, 1.2 * sf);
                    stroke_sharp_poly(pixmap, &[(cx, cy + d), (cx + d, cy + d), (cx + d, cy)], false, theme.fg, 1.2 * sf);
                } else {
                    // Pop-out outward arrow `↖`
                    draw_sharp_line(pixmap, Point::new(cx + d, cy + d), Point::new(cx - d, cy - d), theme.fg, 1.2 * sf);
                    stroke_sharp_poly(pixmap, &[(cx - d, cy), (cx - d, cy - d), (cx, cy - d)], false, theme.fg, 1.2 * sf);
                }
            }
            RightInspectorHit::CloseApp => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.8 * sf, None);
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let r = 3.3 * sf;
                draw_sharp_line(pixmap, Point::new(cx - r, cy - r), Point::new(cx + r, cy + r), theme.fg, 1.3 * sf);
                draw_sharp_line(pixmap, Point::new(cx + r, cy - r), Point::new(cx - r, cy + r), theme.fg, 1.3 * sf);
            }
            RightInspectorHit::ResizeCorner => {
                // Crisp diagonal bottom-left corner-resize grip lines (`↙`)
                for k in 0..3 {
                    let off = (3.0 + k as f32 * 4.0) * sf;
                    draw_sharp_line(
                        pixmap,
                        Point::new(br.x + 2.0 * sf, br.bottom() - off),
                        Point::new(br.x + off, br.bottom() - 2.0 * sf),
                        theme.accent,
                        1.1 * sf,
                    );
                }
            }
            RightInspectorHit::ResizeLeftEdge | RightInspectorHit::SectionSplitter(_) => {}
            RightInspectorHit::Shape(sh) => {
                let selected = state.pen_tool == PenToolKind::Shape(sh);
                fill_rect(
                    pixmap,
                    br,
                    if selected {
                        with_alpha(theme.accent, 42)
                    } else {
                        with_alpha(theme.surface, 165)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if selected { theme.accent } else { with_alpha(theme.border, 140) },
                    if selected { 1.2 * sf } else { 0.8 * sf },
                    None,
                );
                draw_palette_tool_icon(pixmap, PenToolKind::Shape(sh), br, selected, theme, sf);
            }
            RightInspectorHit::ToggleShapeFill => {
                let active = state.extras.shape_filled;
                fill_rect(
                    pixmap,
                    br,
                    if active {
                        theme.accent
                    } else {
                        with_alpha(theme.surface, 185)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if active { theme.accent } else { theme.border },
                    0.85 * sf,
                    None,
                );
                let fg = if active { contrast_text(theme.accent) } else { theme.fg_muted };
                let lpx = 7.8 * sf;
                let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
                let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "Fill", lpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "Fill",
                    br.x + (br.w - lw) * 0.5,
                    br.y + (br.h + lasc) * 0.5 - sf,
                    lpx,
                    fg,
                );
            }
            RightInspectorHit::GeometryTool(gk) => {
                let active = state.extras.geometry_tool.is_some_and(|g| g.kind == gk);
                fill_rect(
                    pixmap,
                    br,
                    if active {
                        theme.accent
                    } else {
                        with_alpha(theme.surface, 190)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if active { theme.accent } else { theme.border },
                    0.9 * sf,
                    None,
                );
                let fg = if active { contrast_text(theme.accent) } else { theme.fg };
                let lbl = gk.short_label();
                let lpx = 8.6 * sf;
                let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
                let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, lpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - lw) * 0.5,
                    br.y + (br.h + lasc) * 0.5 - sf,
                    lpx,
                    fg,
                );
            }
            RightInspectorHit::GeometryHide => {
                let has_gt = state.extras.geometry_tool.is_some();
                fill_rect(pixmap, br, with_alpha(theme.surface, if has_gt { 195 } else { 110 }));
                stroke_rect(pixmap, br, with_alpha(theme.border, if has_gt { 180 } else { 100 }), 0.85 * sf, None);
                let fg = if has_gt { theme.fg } else { theme.fg_muted };
                let lpx = 8.6 * sf;
                let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
                let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "Hide", lpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "Hide",
                    br.x + (br.w - lw) * 0.5,
                    br.y + (br.h + lasc) * 0.5 - sf,
                    lpx,
                    fg,
                );
            }
            RightInspectorHit::StrokeStyle(st) => {
                let active = state.extras.active_stroke_style == st;
                fill_rect(
                    pixmap,
                    br,
                    if active {
                        theme.accent
                    } else {
                        with_alpha(theme.surface, 185)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if active { theme.accent } else { with_alpha(theme.border, 155) },
                    0.85 * sf,
                    None,
                );
                let fg = if active { contrast_text(theme.accent) } else { theme.fg };
                let lbl = st.label();
                let lpx = 7.8 * sf;
                let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
                let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, lpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - lw) * 0.5,
                    br.y + (br.h + lasc) * 0.5 - sf,
                    lpx,
                    fg,
                );
            }
            RightInspectorHit::SelectMode(sm) => {
                let active = state.extras.select_mode == sm;
                fill_rect(
                    pixmap,
                    br,
                    if active {
                        theme.accent
                    } else {
                        with_alpha(theme.surface, 195)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if active { theme.accent } else { theme.border },
                    0.9 * sf,
                    None,
                );
                let fg = if active { contrast_text(theme.accent) } else { theme.fg };
                let lbl = match sm {
                    SelectMode::Rect => "Rect",
                    SelectMode::Lasso => "Lasso",
                };
                let lpx = 8.6 * sf;
                let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
                let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, lpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - lw) * 0.5,
                    br.y + (br.h + lasc) * 0.5 - sf,
                    lpx,
                    fg,
                );
            }
            RightInspectorHit::SelectFlipH
            | RightInspectorHit::SelectFlipV
            | RightInspectorHit::SelectDuplicate => {
                let has_sel = state.extras.selected_objects_bbox.is_some();
                fill_rect(
                    pixmap,
                    br,
                    with_alpha(theme.surface, if has_sel { 215 } else { 115 }),
                );
                stroke_rect(
                    pixmap,
                    br,
                    if has_sel {
                        theme.border
                    } else {
                        with_alpha(theme.border, 100)
                    },
                    0.85 * sf,
                    None,
                );
                let lbl = match hit.action {
                    RightInspectorHit::SelectFlipH => "Flip H",
                    RightInspectorHit::SelectFlipV => "Flip V",
                    RightInspectorHit::SelectDuplicate => "Dup",
                    _ => "",
                };
                let fg = if has_sel { theme.fg } else { theme.fg_muted };
                let lpx = 8.0 * sf;
                let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
                let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, lpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - lw) * 0.5,
                    br.y + (br.h + lasc) * 0.5 - sf,
                    lpx,
                    fg,
                );
            }
            RightInspectorHit::ColorIndex(idx) => {
                let raw_col = state.palette_colors.get(idx).copied().unwrap_or([255, 255, 255, 255]);
                let col = if state.extras.invert_paper {
                    invert_ink_color_for_dark_theme(raw_col, theme)
                } else {
                    raw_col
                };
                let selected = idx == state.active_color_idx;
                fill_rect(pixmap, br, [col[0], col[1], col[2], 255]);
                if selected {
                    stroke_rect(
                        pixmap,
                        Rect::new(br.x - sf, br.y - sf, br.w + 2.0 * sf, br.h + 2.0 * sf),
                        theme.accent,
                        1.7 * sf,
                        None,
                    );
                } else {
                    stroke_rect(pixmap, br, with_alpha(theme.border, 185), 0.7 * sf, None);
                }
            }
            RightInspectorHit::OpenColorPicker => {
                let open = state.color_picker_open;
                fill_rect(pixmap, br, if open { theme.accent } else { theme.surface });
                stroke_rect(pixmap, br, if open { theme.accent } else { theme.border }, 0.9 * sf, None);
                let ic = if open { contrast_text(theme.accent) } else { theme.fg };
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let u = (br.w.min(br.h) * 0.045).max(0.42);
                let sw = (1.2 * sf).max(1.0);
                let rot45 = |lx: f32, ly: f32| -> (f32, f32) {
                    let c = 0.707_106_77_f32;
                    (cx + (lx * c + ly * c) * u, cy + (-lx * c + ly * c) * u)
                };
                stroke_sharp_poly(
                    pixmap,
                    &[rot45(-8.0, 0.0), rot45(-4.4, -1.8), rot45(2.0, -1.8), rot45(2.0, 1.8), rot45(-4.4, 1.8)],
                    true,
                    ic,
                    sw,
                );
                let fl0 = rot45(2.0, -3.4);
                let fl1 = rot45(2.0, 3.4);
                draw_sharp_line(pixmap, Point::new(fl0.0, fl0.1), Point::new(fl1.0, fl1.1), ic, sw);
                stroke_sharp_poly(
                    pixmap,
                    &[rot45(2.0, -2.2), rot45(7.2, -2.2), rot45(8.2, 0.0), rot45(7.2, 2.2), rot45(2.0, 2.2)],
                    false,
                    ic,
                    sw,
                );
            }
            RightInspectorHit::Width(w) => {
                let slot_idx = PEN_PALETTE_WIDTHS
                    .iter()
                    .position(|pw| (*pw - w).abs() < 0.25)
                    .unwrap_or(0);
                let target_w = match state.pen_tool {
                    PenToolKind::Highlighter => [8.0, 12.0, 16.0, 22.0, 30.0][slot_idx],
                    PenToolKind::Eraser => [5.0, 9.0, 14.0, 22.0, 32.0][slot_idx],
                    _ => w,
                };
                let selected = (active_width - target_w).abs() < 0.35;
                fill_rect(pixmap, br, if selected { theme.surface } else { with_alpha(theme.surface, 160) });
                stroke_rect(
                    pixmap,
                    br,
                    if selected { theme.accent } else { with_alpha(theme.border, 145) },
                    if selected { 1.1 * sf } else { 0.8 * sf },
                    None,
                );
                let bar_w = (br.w * 0.62).max(6.0 * sf);
                let bar_h = ((1.0 + slot_idx as f32 * 1.15) * sf).clamp(1.2 * sf, 6.2 * sf);
                fill_rect(
                    pixmap,
                    Rect::new(br.x + (br.w - bar_w) * 0.5, br.y + (br.h - bar_h) * 0.5, bar_w, bar_h),
                    if selected { theme.accent } else { theme.fg },
                );
            }
            RightInspectorHit::WidthSlider => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 195));
                stroke_rect(pixmap, br, with_alpha(theme.border, 155), 0.8 * sf, None);
                let label = format!("{:.1}", active_width);
                let lbl_px = 8.4 * sf;
                let lbl_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &label, lbl_px);
                let tx0 = br.x + 5.0 * sf;
                let tx1 = (br.right() - lbl_w - 8.0 * sf).max(tx0 + 16.0 * sf);
                let tw = (tx1 - tx0).max(8.0 * sf);
                let ty = br.y + (br.h - 3.0 * sf) * 0.5;
                fill_rect(pixmap, Rect::new(tx0, ty, tw, 3.0 * sf), theme.border);
                let frac = ((active_width - slider_lo) / (slider_hi - slider_lo).max(0.1)).clamp(0.0, 1.0);
                fill_rect(pixmap, Rect::new(tx0, ty, tw * frac, 3.0 * sf), theme.accent);
                let thumb_w = 5.0 * sf;
                let thumb_h = (br.h * 0.65).clamp(8.0 * sf, 12.0 * sf);
                let thumb_x = (tx0 + tw * frac - thumb_w * 0.5).clamp(tx0, tx1 - thumb_w);
                fill_rect(pixmap, Rect::new(thumb_x, br.y + (br.h - thumb_h) * 0.5, thumb_w, thumb_h), theme.fg);
                let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, lbl_px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &label,
                    br.right() - lbl_w - 4.0 * sf,
                    br.y + (br.h + asc) * 0.5 - sf,
                    lbl_px,
                    theme.fg_muted,
                );
            }
            RightInspectorHit::FontDropdownToggle => {
                let open = state.extras.font_dropdown_open;
                fill_rect(
                    pixmap,
                    br,
                    if open {
                        with_alpha(theme.accent, 48)
                    } else {
                        with_alpha(theme.surface, 200)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if open { theme.accent } else { theme.border },
                    0.9 * sf,
                    None,
                );
                let fpx = 9.0 * sf;
                let (fasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, fpx);
                let avail = (br.w - 20.0 * sf).max(16.0 * sf);
                let fam_lbl = truncate_text_to_width(
                    font_atlas,
                    FontFamilyHint::Sans,
                    state.extras.active_text_family,
                    fpx,
                    avail,
                );
                {
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        fam_lbl,
                        br.x + 5.0 * sf,
                        br.y + (br.h + fasc) * 0.5 - sf,
                        fpx,
                        theme.fg,
                    );
                }
                // Crisp monochrome down-chevron `v` on right side
                let cx = br.right() - 8.5 * sf;
                let cy = br.y + br.h * 0.5;
                let aw = 3.0 * sf;
                let ah = 2.0 * sf;
                stroke_sharp_poly(
                    pixmap,
                    &[(cx - aw, cy - ah), (cx, cy + ah), (cx + aw, cy - ah)],
                    false,
                    theme.fg_muted,
                    1.2 * sf,
                );
            }
            RightInspectorHit::FormatBold
            | RightInspectorHit::FormatItalic
            | RightInspectorHit::FormatUnderline
            | RightInspectorHit::FormatStrikethrough
            | RightInspectorHit::FontSizeDec
            | RightInspectorHit::FontSizeInc => {
                let (lbl, active) = match hit.action {
                    RightInspectorHit::FormatBold => ("B", state.extras.active_text_bold),
                    RightInspectorHit::FormatItalic => ("I", state.extras.active_text_italic),
                    RightInspectorHit::FormatUnderline => ("U", state.extras.active_text_underline),
                    RightInspectorHit::FormatStrikethrough => ("S", state.extras.active_text_strikethrough),
                    RightInspectorHit::FontSizeDec => ("-", false),
                    RightInspectorHit::FontSizeInc => ("+", false),
                    _ => ("", false),
                };
                fill_rect(
                    pixmap,
                    br,
                    if active {
                        theme.accent
                    } else {
                        with_alpha(theme.surface, 195)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if active { theme.accent } else { theme.border },
                    0.85 * sf,
                    None,
                );
                let fg = if active {
                    contrast_text(theme.accent)
                } else {
                    theme.fg
                };
                let bpx = 9.2 * sf;
                let (basc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, bpx);
                let bw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - bw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    fg,
                );
            }
            RightInspectorHit::SignatureOpen => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 200));
                stroke_rect(pixmap, br, theme.border, 0.85 * sf, None);
                let lpx = 7.8 * sf;
                let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, lpx);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, "Sign", lpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    "Sign",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + lasc) * 0.5 - sf,
                    lpx,
                    theme.accent,
                );
            }
            RightInspectorHit::StampAdd => {
                fill_rect(pixmap, br, with_alpha(theme.accent, 45));
                stroke_rect(pixmap, br, theme.accent, 0.9 * sf, None);
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let r = 3.5 * sf;
                draw_sharp_line(pixmap, Point::new(cx - r, cy), Point::new(cx + r, cy), theme.accent, 1.2 * sf);
                draw_sharp_line(pixmap, Point::new(cx, cy - r), Point::new(cx, cy + r), theme.accent, 1.2 * sf);
            }
            RightInspectorHit::StampPick(i) => {
                if let Some(st) = state.extras.stamps.get(i) {
                    let armed = state.extras.active_stamp_name == Some(st.name.as_str());
                    fill_rect(
                        pixmap,
                        br,
                        if armed {
                            with_alpha(theme.accent, 52)
                        } else {
                            with_alpha(theme.surface, 175)
                        },
                    );
                    stroke_rect(
                        pixmap,
                        br,
                        if armed { theme.accent } else { with_alpha(theme.border, 130) },
                        0.8 * sf,
                        None,
                    );
                    let icon_r = Rect::new(br.x + 2.0 * sf, br.y + 1.0 * sf, br.h - 2.0 * sf, br.h - 2.0 * sf);
                    draw_stamp_icon(pixmap, st.icon, icon_r, if armed { theme.accent } else { theme.fg }, sf);
                    let avail = (br.w - br.h - 6.0 * sf).max(16.0 * sf);
                    let lbl = truncate_text_to_width(font_atlas, FontFamilyHint::Sans, &st.name, row_px, avail);
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        lbl,
                        icon_r.right() + 3.0 * sf,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        row_px,
                        theme.fg,
                    );
                }
            }
            RightInspectorHit::StampEdit(_) => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 175));
                stroke_rect(pixmap, br, with_alpha(theme.border, 130), 0.7 * sf, None);
                draw_stamp_icon(pixmap, StampIcon::Pen, br, theme.fg_muted, sf);
            }
            RightInspectorHit::StampDelete(_) => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 175));
                stroke_rect(pixmap, br, with_alpha(theme.border, 130), 0.7 * sf, None);
                draw_stamp_icon(pixmap, StampIcon::Cross, br, theme.fg_muted, sf);
            }
            RightInspectorHit::PageJump(i) => {
                let cur = i == state.page_index;
                fill_rect(
                    pixmap,
                    br,
                    if cur {
                        with_alpha(theme.accent, 52)
                    } else {
                        with_alpha(theme.surface, 165)
                    },
                );
                if cur {
                    fill_rect(pixmap, Rect::new(br.x, br.y, 2.5 * sf, br.h), theme.accent);
                }
                if let Some(pg) = state.doc.pages.get(i) {
                    let tw = pg.total_width().round() as i32;
                    let th = pg.total_height().round() as i32;
                    let txt = if pg.rotation_deg != 0 {
                        format!("p.{} {}x{} {}d", i + 1, tw, th, pg.rotation_deg)
                    } else {
                        format!("p.{} {}x{}", i + 1, tw, th)
                    };
                    let lbl = truncate_text_to_width(
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &txt,
                        8.3 * sf,
                        (br.w - 8.0 * sf).max(16.0 * sf),
                    );
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        lbl,
                        br.x + 5.0 * sf,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        8.3 * sf,
                        theme.fg,
                    );
                }
            }
            RightInspectorHit::PageRotateCcw(_)
            | RightInspectorHit::PageRotateCw(_)
            | RightInspectorHit::PageInsertAfter(_)
            | RightInspectorHit::PageDelete(_) => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 185));
                stroke_rect(pixmap, br, with_alpha(theme.border, 135), 0.7 * sf, None);
                let sym = match hit.action {
                    RightInspectorHit::PageRotateCcw(_) => "<",
                    RightInspectorHit::PageRotateCw(_) => ">",
                    RightInspectorHit::PageInsertAfter(_) => "+",
                    RightInspectorHit::PageDelete(_) => "x",
                    _ => "",
                };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, sym, 8.6 * sf);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    sym,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + row_asc) * 0.5 - sf,
                    8.6 * sf,
                    theme.fg,
                );
            }
            RightInspectorHit::BookmarkAdd => {
                fill_rect(pixmap, br, with_alpha(theme.accent, 45));
                stroke_rect(pixmap, br, theme.accent, 0.9 * sf, None);
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let r = 3.5 * sf;
                draw_sharp_line(pixmap, Point::new(cx - r, cy), Point::new(cx + r, cy), theme.accent, 1.2 * sf);
                draw_sharp_line(pixmap, Point::new(cx, cy - r), Point::new(cx, cy + r), theme.accent, 1.2 * sf);
            }
            RightInspectorHit::BookmarkJump(i) => {
                if let Some(bm) = state.doc.bookmarks.get(i) {
                    let cur = bm.page_index == state.page_index;
                    fill_rect(
                        pixmap,
                        br,
                        if cur {
                            with_alpha(theme.accent, 52)
                        } else {
                            with_alpha(theme.surface, 175)
                        },
                    );
                    if cur {
                        fill_rect(pixmap, Rect::new(br.x, br.y, 2.5 * sf, br.h), theme.accent);
                    }
                    // Tiny crisp monochrome ribbon bookmark outline icon
                    let ic_col = if cur { theme.accent } else { theme.fg };
                    let bx = br.x + 5.0 * sf;
                    let by = br.y + 4.0 * sf;
                    let bw = 7.0 * sf;
                    let bh = (br.h - 8.0 * sf).max(8.0 * sf);
                    stroke_sharp_poly(
                        pixmap,
                        &[
                            (bx, by),
                            (bx + bw, by),
                            (bx + bw, by + bh),
                            (bx + bw * 0.5, by + bh - 3.0 * sf),
                            (bx, by + bh),
                        ],
                        true,
                        ic_col,
                        1.1 * sf,
                    );
                    let pg_lbl = format!("p.{}", bm.page_index + 1);
                    let pg_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &pg_lbl, 8.0 * sf);
                    let text_x = bx + bw + 5.0 * sf;
                    let avail = (br.right() - pg_w - text_x - 6.0 * sf).max(16.0 * sf);
                    let lbl = truncate_text_to_width(font_atlas, FontFamilyHint::Sans, &bm.label, 8.5 * sf, avail);
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        lbl,
                        text_x,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        8.5 * sf,
                        theme.fg,
                    );
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &pg_lbl,
                        br.right() - pg_w - 4.0 * sf,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        8.0 * sf,
                        theme.fg_muted,
                    );
                }
            }
            RightInspectorHit::BookmarkEdit(_) => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 175));
                stroke_rect(pixmap, br, with_alpha(theme.border, 130), 0.7 * sf, None);
                draw_stamp_icon(pixmap, StampIcon::Pen, br, theme.fg_muted, sf);
            }
            RightInspectorHit::BookmarkDelete(_) => {
                fill_rect(pixmap, br, with_alpha(theme.surface, 175));
                stroke_rect(pixmap, br, with_alpha(theme.border, 130), 0.7 * sf, None);
                draw_stamp_icon(pixmap, StampIcon::Cross, br, theme.fg_muted, sf);
            }
            RightInspectorHit::MarkPage(pidx) => {
                let ch = state
                    .extras
                    .marks
                    .get(mark_row_cursor)
                    .map(|(c, _)| *c)
                    .unwrap_or('a');
                mark_row_cursor += 1;
                let cur = pidx == state.page_index;
                fill_rect(
                    pixmap,
                    br,
                    if cur { with_alpha(theme.accent, 52) } else { with_alpha(theme.surface, 160) },
                );
                if cur {
                    fill_rect(pixmap, Rect::new(br.x, br.y, 2.5 * sf, br.h), theme.accent);
                }
                let txt = format!("'{}  p.{}", ch, pidx + 1);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &txt,
                    br.x + 6.0 * sf,
                    br.y + (br.h + row_asc) * 0.5 - sf,
                    8.5 * sf,
                    theme.fg,
                );
            }
            RightInspectorHit::TocPage(_) => {
                if let Some(entry) = state.extras.outline.get(toc_row_cursor) {
                    toc_row_cursor += 1;
                    let cur = entry.page_index == state.page_index;
                    fill_rect(
                        pixmap,
                        br,
                        if cur { with_alpha(theme.accent, 52) } else { with_alpha(theme.surface, 150) },
                    );
                    if cur {
                        fill_rect(pixmap, Rect::new(br.x, br.y, 2.5 * sf, br.h), theme.accent);
                    }
                    let indent = (entry.depth.min(3) as f32) * 8.0 * sf;
                    let pg_lbl = format!("p.{}", entry.page_index + 1);
                    let pg_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &pg_lbl, 8.2 * sf);
                    let avail = (br.w - indent - pg_w - 12.0 * sf).max(16.0 * sf);
                    let title = truncate_text_to_width(font_atlas, FontFamilyHint::Sans, &entry.title, 8.8 * sf, avail);
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        title,
                        br.x + 6.0 * sf + indent,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        8.8 * sf,
                        theme.fg,
                    );
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &pg_lbl,
                        br.right() - pg_w - 4.0 * sf,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        8.2 * sf,
                        theme.fg_muted,
                    );
                }
            }
        }
    }
}

/// Renders the HSV Color Picker docked to the LEFT of the Right Inspector!
fn draw_color_picker_for_inspector(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = right_inspector_color_picker_hit_rects(
        logical_w,
        logical_h,
        state.extras.right_panel_width,
        state.extras.right_panel_popped_out,
        state.extras.right_panel_float_size,
    );
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, theme.window_bg);
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    let (hue, sat, val) = state.picker_hsv;
    let (pr, pg, pb) = hsv_to_rgb_canvas(hue, sat, val);
    let preview_col = if state.extras.invert_paper {
        invert_ink_color_for_dark_theme([pr, pg, pb, 255], theme)
    } else {
        [pr, pg, pb, 255]
    };
    let pad = 10.0 * sf;
    let sw_rect = Rect::new(panel.x + pad, panel.y + pad, 20.0 * sf, 20.0 * sf);
    fill_rect(pixmap, sw_rect, preview_col);
    stroke_rect(pixmap, sw_rect, theme.border, sf, None);
    let hex_str = format!("#{:02X}{:02X}{:02X}  slot {}", pr, pg, pb, state.active_color_idx + 1);
    let hdr_px = 10.0 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &hex_str,
            sw_rect.right() + 8.0 * sf,
            sw_rect.y + (sw_rect.h + asc) * 0.5 - sf,
            hdr_px,
            theme.fg,
        );
    }
    for hit in &hits {
        let r = scale_rect(hit.rect, sf);
        match hit.action {
            ColorPickerHit::SvSquare => {
                fill_sv_square_fast(pixmap, r, hue);
                stroke_rect(pixmap, r, theme.border, sf, None);
                let rx = r.x + sat.clamp(0.0, 1.0) * r.w;
                let ry = r.y + (1.0 - val.clamp(0.0, 1.0)) * r.h;
                let ret = Rect::new(rx - 4.0 * sf, ry - 4.0 * sf, 8.0 * sf, 8.0 * sf);
                stroke_rect(pixmap, ret, [255, 255, 255, 255], 1.5 * sf, None);
            }
            ColorPickerHit::HueBar => {
                fill_hue_bar_fast(pixmap, r);
                stroke_rect(pixmap, r, theme.border, sf, None);
                let hy = r.y + (hue / 360.0).clamp(0.0, 1.0) * r.h;
                fill_rect(pixmap, Rect::new(r.x - sf, hy - 1.5 * sf, r.w + 2.0 * sf, 3.0 * sf), [255, 255, 255, 255]);
            }
            ColorPickerHit::Apply | ColorPickerHit::Close => {
                let is_save = hit.action == ColorPickerHit::Apply;
                fill_rect(pixmap, r, if is_save { theme.accent } else { theme.surface });
                stroke_rect(pixmap, r, if is_save { theme.accent } else { theme.border }, sf, None);
                let lbl = if is_save { "Save" } else { "Cancel" };
                let fg = if is_save { contrast_text(theme.accent) } else { theme.fg };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, hdr_px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    r.x + (r.w - tw) * 0.5,
                    r.y + (r.h + asc) * 0.5 - sf,
                    hdr_px,
                    fg,
                );
            }
        }
    }
}

/// Renders the centered Stamp Creator / Editor modal with name input + 16 monochrome outline icons.
fn draw_stamp_editor_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) =
        stamp_editor_hit_rects(logical_w, logical_h, state.extras.stamp_editor_is_edit);
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    let hdr_px = 10.5 * sf;
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            if state.extras.stamp_editor_is_edit {
                "EDIT STAMP (Name & Outline Icon)"
            } else {
                "NEW STAMP (Name & Outline Icon)"
            },
            panel.x + 12.0 * sf,
            panel.y + 22.0 * sf,
            hdr_px,
            theme.accent,
        );
    }

    // Name input box
    let name_box = scale_rect(
        Rect::new(panel_l.x + 12.0, panel_l.y + 34.0, panel_l.w - 24.0, 28.0),
        sf,
    );
    fill_rect(pixmap, name_box, theme.surface);
    stroke_rect(pixmap, name_box, theme.accent, 1.2 * sf, None);
    let txt_px = 10.5 * sf;
    let (asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, txt_px);
    let name_str = state.extras.stamp_editor_name;
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            name_str,
            name_box.x + 7.0 * sf,
            name_box.y + (name_box.h + asc) * 0.5 - sf,
            txt_px,
            theme.fg,
        );
    }
    let cw = measure_text_width(font_atlas, FontFamilyHint::Sans, name_str, txt_px);
    let cx = (name_box.x + 7.0 * sf + cw).min(name_box.right() - 5.0 * sf);
    draw_sharp_line(
        pixmap,
        Point::new(cx, name_box.y + 5.0 * sf),
        Point::new(cx, name_box.bottom() - 5.0 * sf),
        theme.accent,
        1.5 * sf,
    );

    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        match hit.action {
            StampEditorHit::Icon(ic) => {
                let sel = ic == state.extras.stamp_editor_icon;
                fill_rect(
                    pixmap,
                    br,
                    if sel { with_alpha(theme.accent, 54) } else { theme.surface },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if sel { theme.accent } else { theme.border },
                    if sel { 1.3 * sf } else { 0.8 * sf },
                    None,
                );
                draw_stamp_icon(pixmap, ic, br, if sel { theme.accent } else { theme.fg }, sf);
            }
            StampEditorHit::Save | StampEditorHit::Delete | StampEditorHit::Cancel => {
                let (lbl, bg, fg) = match hit.action {
                    StampEditorHit::Save => ("Save", theme.accent, contrast_text(theme.accent)),
                    StampEditorHit::Delete => ("Delete", with_alpha(theme.error, 48), theme.error),
                    _ => ("Cancel", theme.surface, theme.fg),
                };
                fill_rect(pixmap, br, bg);
                stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, txt_px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    txt_px,
                    fg,
                );
            }
        }
    }
}

/// Renders the centered Close-Application Save Confirmation modal.
fn draw_close_confirm_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = close_confirm_hit_rects(logical_w, logical_h);
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    let pad = 14.0 * sf;
    let hdr_px = 11.0 * sf;
    let body_px = 10.0 * sf;
    let btn_px = 9.5 * sf;
    let (h_asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    let (b_asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, body_px);
    let (btn_asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, btn_px);

    let msg = if state.doc.dirty {
        "You have unsaved changes. What would you like to save?"
    } else {
        "Would you like to save before closing Covalence?"
    };
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "CLOSE COVALENCE",
            panel.x + pad,
            panel.y + pad + h_asc,
            hdr_px,
            theme.accent,
        );
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            msg,
            panel.x + pad,
            panel.y + pad + 26.0 * sf + b_asc,
            body_px,
            theme.fg,
        );
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "Save PDF exports final PDF; Save Draft keeps editable sidecar only.",
            panel.x + pad,
            panel.y + pad + 46.0 * sf + b_asc,
            8.5 * sf,
            theme.fg_muted,
        );
    }

    for (idx, hit) in hits.iter().enumerate() {
        let br = scale_rect(hit.rect, sf);
        let selected = idx == state.extras.close_confirm_selected;
        let lbl = match hit.action {
            CloseConfirmHit::SavePdf => "Save PDF",
            CloseConfirmHit::SaveDraft => "Save Draft",
            CloseConfirmHit::DontSave => "Don't Save",
            CloseConfirmHit::Cancel => "Cancel",
        };
        let bg = if selected {
            theme.accent
        } else {
            theme.surface
        };
        let fg = if selected {
            contrast_text(theme.accent)
        } else {
            theme.fg
        };
        fill_rect(pixmap, br, bg);
        stroke_rect(
            pixmap,
            br,
            if selected { theme.accent } else { theme.border },
            1.0 * sf,
            None,
        );
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, btn_px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            lbl,
            br.x + (br.w - tw) * 0.5,
            br.y + (br.h + btn_asc) * 0.5 - sf,
            btn_px,
            fg,
        );
    }
}

/// Renders the centered Bookmark Rename / Add modal.
fn draw_bookmark_editor_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = bookmark_editor_hit_rects(logical_w, logical_h);
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, panel, theme.accent, 1.4 * sf, None);

    let pad = 14.0 * sf;
    let hdr_px = 10.5 * sf;
    let inp_px = 10.5 * sf;
    let btn_px = 9.5 * sf;
    let (h_asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    let (i_asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, inp_px);
    let (b_asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, btn_px);

    let inp_r = Rect::new(
        panel.x + pad,
        panel.y + 38.0 * sf,
        panel.w - pad * 2.0,
        28.0 * sf,
    );
    fill_rect(pixmap, inp_r, theme.surface);
    stroke_rect(pixmap, inp_r, theme.accent, 1.1 * sf, None);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "RENAME BOOKMARK",
            panel.x + pad,
            panel.y + pad + h_asc,
            hdr_px,
            theme.accent,
        );
        let shown = format!("{}|", state.extras.bookmark_editor_name);
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            &shown,
            inp_r.x + 6.0 * sf,
            inp_r.y + (inp_r.h + i_asc) * 0.5 - sf,
            inp_px,
            theme.fg,
        );
    }

    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        let (lbl, bg, fg) = match hit.action {
            BookmarkEditorHit::Save => ("Save", theme.accent, contrast_text(theme.accent)),
            BookmarkEditorHit::Delete => ("Delete", theme.surface, theme.fg_muted),
            BookmarkEditorHit::Cancel => ("Cancel", theme.surface, theme.fg),
        };
        fill_rect(pixmap, br, bg);
        stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, btn_px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            lbl,
            br.x + (br.w - tw) * 0.5,
            br.y + (br.h + b_asc) * 0.5 - sf,
            btn_px,
            fg,
        );
    }
}

/// Draws browser-style exact character search highlights on `page_idx`:
/// all matches in crisp translucent yellow, and the active current match on top in vivid orange.
fn draw_page_search_matches(
    pixmap: &mut Pixmap,
    page_idx: usize,
    proj: PageProjector,
    sf: f32,
    state: &RenderState<'_>,
    clip_page_rect: Option<Rect>,
) {
    if !state.extras.search_page_matches.is_empty() {
        // Pass 1: non-active matches in translucent yellow
        for &(pidx, m, is_active) in state.extras.search_page_matches {
            if pidx != page_idx || is_active {
                continue;
            }
            if let Some(cr) = clip_page_rect {
                if !m.intersects(&cr) {
                    continue;
                }
            }
            let sr = proj.rect(m);
            fill_rect(pixmap, sr, [255, 224, 56, 118]);
            stroke_rect(pixmap, sr, [210, 160, 0, 175], 0.8 * sf, None);
        }
        // Pass 2: active current match on top in vivid browser orange
        for &(pidx, m, is_active) in state.extras.search_page_matches {
            if pidx != page_idx || !is_active {
                continue;
            }
            if let Some(cr) = clip_page_rect {
                if !m.intersects(&cr) {
                    continue;
                }
            }
            let sr = proj.rect(m);
            fill_rect(pixmap, sr, [255, 138, 0, 172]);
            stroke_rect(pixmap, sr, [220, 82, 0, 245], 1.5 * sf, None);
        }
    } else if page_idx == state.page_index {
        for m in state.search_matches {
            if let Some(cr) = clip_page_rect {
                if !m.intersects(&cr) {
                    continue;
                }
            }
            let sr = proj.rect(*m);
            fill_rect(pixmap, sr, [255, 224, 56, 118]);
            stroke_rect(pixmap, sr, [210, 160, 0, 185], 0.9 * sf, None);
        }
    }
}

/// Renders the top floating Find bar (`Ctrl+F` / Find button / `/`) with live OCR & field results!
fn draw_find_bar(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let (panel_l, hits) = find_bar_hit_rects(
        logical_w,
        logical_h,
        state.extras.search_results.len(),
    );
    let panel = scale_rect(panel_l, sf);
    let theme = state.theme;
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, panel, theme.accent, 1.4 * sf, None);

    let bar_h = 30.0 * sf;
    // Magnifying glass icon on left
    let icon_r = Rect::new(panel.x + 4.0 * sf, panel.y + 4.0 * sf, 22.0 * sf, 22.0 * sf);
    draw_rail_action_icon(pixmap, LeftRailAction::Find, icon_r, true, theme, sf);

    // Query text + live caret + accurate document-wide `current/total` counter
    let q_px = 10.5 * sf;
    let (q_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, q_px);
    let q_x = icon_r.right() + 4.0 * sf;
    let total_hits = state
        .extras
        .search_total_hits
        .max(state.extras.search_results.len());
    let cur_hit_idx = if state.extras.search_total_hits > 0 {
        state.extras.search_active_index
    } else {
        state.extras.search_selected
    };
    let count_lbl = if state.extras.search_query.is_empty() {
        String::new()
    } else if total_hits == 0 {
        "0/0".to_string()
    } else {
        format!("{}/{}", (cur_hit_idx + 1).min(total_hits), total_hits)
    };
    let count_color = if !state.extras.search_query.is_empty() && total_hits == 0 {
        theme.warning
    } else {
        theme.fg_muted
    };
    let count_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &count_lbl, 9.0 * sf);
    let right_controls_x = panel.right() - 80.0 * sf;

    if state.extras.search_query.is_empty() {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "Find in document...",
            q_x,
            panel.y + (bar_h + q_asc) * 0.5 - sf,
            q_px,
            theme.fg_muted,
        );
    } else {
        let avail_q = (right_controls_x - count_w - q_x - 10.0 * sf).max(30.0 * sf);
        let q_vis = truncate_text_to_width(
            font_atlas,
            FontFamilyHint::Sans,
            state.extras.search_query,
            q_px,
            avail_q,
        );
        {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Sans,
                q_vis,
                q_x,
                panel.y + (bar_h + q_asc) * 0.5 - sf,
                q_px,
                theme.fg,
            );
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &count_lbl,
                right_controls_x - count_w - 6.0 * sf,
                panel.y + (bar_h + q_asc) * 0.5 - sf,
                9.0 * sf,
                count_color,
            );
        }
        let qw = measure_text_width(font_atlas, FontFamilyHint::Sans, q_vis, q_px);
        let cx = (q_x + qw + 1.0 * sf).min(right_controls_x - count_w - 10.0 * sf);
        draw_sharp_line(
            pixmap,
            Point::new(cx, panel.y + 6.0 * sf),
            Point::new(cx, panel.y + bar_h - 6.0 * sf),
            theme.accent,
            1.5 * sf,
        );
    }

    if !state.extras.search_results.is_empty() {
        draw_sharp_line(
            pixmap,
            Point::new(panel.x + 4.0 * sf, panel.y + bar_h),
            Point::new(panel.right() - 4.0 * sf, panel.y + bar_h),
            theme.border,
            0.9 * sf,
        );
    }

    let row_px = 9.3 * sf;
    let (row_asc, _d, _lh) = font_atlas.line_metrics(FontFamilyHint::Sans, row_px);
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        match hit.action {
            FindBarHit::Prev | FindBarHit::Next | FindBarHit::Close => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.8 * sf, None);
                let sym = match hit.action {
                    FindBarHit::Prev => "^",
                    FindBarHit::Next => "v",
                    FindBarHit::Close => "X",
                    _ => "",
                };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, sym, 9.0 * sf);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    sym,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + row_asc) * 0.5 - sf,
                    9.0 * sf,
                    theme.fg,
                );
            }
            FindBarHit::Result(i) => {
                if let Some(res) = state.extras.search_results.get(i) {
                    let sel = i == state.extras.search_selected;
                    fill_rect(
                        pixmap,
                        br,
                        if sel {
                            with_alpha(theme.accent, 52)
                        } else {
                            with_alpha(theme.surface, 150)
                        },
                    );
                    if sel {
                        fill_rect(pixmap, Rect::new(br.x, br.y, 2.5 * sf, br.h), theme.accent);
                    }
                    let pg_lbl = format!("p.{}", res.page_index + 1);
                    let pg_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &pg_lbl, 8.6 * sf);
                    let avail = (br.w - pg_w - 16.0 * sf).max(30.0 * sf);
                    let snip = truncate_text_to_width(
                        font_atlas,
                        FontFamilyHint::Sans,
                        &res.snippet,
                        row_px,
                        avail,
                    );
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        snip,
                        br.x + 8.0 * sf,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        row_px,
                        theme.fg,
                    );
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &pg_lbl,
                        br.right() - pg_w - 6.0 * sf,
                        br.y + (br.h + row_asc) * 0.5 - sf,
                        8.6 * sf,
                        theme.fg_muted,
                    );
                }
            }
        }
    }
}

/// Computes `(panel_rect, graph_rect, hits)` for the centered interactive Pressure Curve modal popup.
pub fn pressure_curve_modal_hit_rects(
    logical_w: f32,
    logical_h: f32,
    curve: [f32; 4],
) -> (Rect, Rect, Vec<PressureCurveHitRect>) {
    let pw = 368.0_f32.min((logical_w - 32.0).max(260.0));
    let ph = 316.0_f32.min((logical_h - 48.0).max(240.0));
    let px = ((logical_w - pw) * 0.5).max(8.0);
    let py = ((logical_h - STATUSLINE_HEIGHT - ph) * 0.5).max(8.0);
    let panel = Rect::new(px, py, pw, ph);

    let close_rect = Rect::new(panel.right() - 26.0, panel.y + 6.0, 20.0, 20.0);
    let graph = Rect::new(panel.x + 36.0, panel.y + 38.0, panel.w - 56.0, 152.0);

    let cp_screen = |cx: f32, cy: f32| -> Rect {
        let sx = graph.x + cx.clamp(0.0, 1.0) * graph.w;
        let sy = graph.bottom() - cy.clamp(0.0, 1.0) * graph.h;
        Rect::new(sx - 7.0, sy - 7.0, 14.0, 14.0)
    };

    let btn_y = panel.bottom() - 34.0;
    let btn_h = 24.0;
    let gap = 6.0;
    let btn_w = (panel.w - 24.0 - gap * 3.0) / 4.0;

    let hits = vec![
        PressureCurveHitRect {
            rect: close_rect,
            action: PressureCurveHit::Close,
        },
        PressureCurveHitRect {
            rect: cp_screen(curve[0], curve[1]),
            action: PressureCurveHit::ControlPoint(0),
        },
        PressureCurveHitRect {
            rect: cp_screen(curve[2], curve[3]),
            action: PressureCurveHit::ControlPoint(1),
        },
        PressureCurveHitRect {
            rect: graph,
            action: PressureCurveHit::Graph,
        },
        PressureCurveHitRect {
            rect: Rect::new(panel.x + 12.0, btn_y, btn_w, btn_h),
            action: PressureCurveHit::PresetSoft,
        },
        PressureCurveHitRect {
            rect: Rect::new(panel.x + 12.0 + (btn_w + gap), btn_y, btn_w, btn_h),
            action: PressureCurveHit::PresetLinear,
        },
        PressureCurveHitRect {
            rect: Rect::new(panel.x + 12.0 + 2.0 * (btn_w + gap), btn_y, btn_w, btn_h),
            action: PressureCurveHit::PresetFirm,
        },
        PressureCurveHitRect {
            rect: Rect::new(panel.x + 12.0 + 3.0 * (btn_w + gap), btn_y, btn_w, btn_h),
            action: PressureCurveHit::Done,
        },
    ];
    (panel, graph, hits)
}

/// Renders the sharp `0px` interactive Pressure Curve modal popup (graph, draggable control points,
/// quick Soft/Linear/Firm presets, live thickness-preview stroke, and Done/Close).
fn draw_pressure_curve_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let curve = state.extras.pressure_curve;
    let (panel_l, graph_l, hits) = pressure_curve_modal_hit_rects(logical_w, logical_h, curve);
    let panel = scale_rect(panel_l, sf);
    let graph = scale_rect(graph_l, sf);
    let theme = state.theme;

    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, panel, theme.accent, 1.5 * sf, None);

    // Header
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "PRESSURE CURVE",
            panel.x + 12.0 * sf,
            panel.y + 20.0 * sf,
            10.2 * sf,
            theme.accent,
        );
    }

    // Graph background + 4x4 grid + linear diagonal reference
    fill_rect(pixmap, graph, theme.surface);
    stroke_rect(pixmap, graph, theme.border, 1.0 * sf, None);
    for k in 1..4 {
        let f = k as f32 * 0.25;
        let gx = graph.x + graph.w * f;
        let gy = graph.y + graph.h * f;
        draw_sharp_line(
            pixmap,
            Point::new(gx, graph.y),
            Point::new(gx, graph.bottom()),
            with_alpha(theme.border, 95),
            0.7 * sf,
        );
        draw_sharp_line(
            pixmap,
            Point::new(graph.x, gy),
            Point::new(graph.right(), gy),
            with_alpha(theme.border, 95),
            0.7 * sf,
        );
    }
    draw_line(
        pixmap,
        Point::new(graph.x, graph.bottom()),
        Point::new(graph.right(), graph.y),
        with_alpha(theme.fg_muted, 90),
        0.9 * sf,
        StrokeDash::new(vec![4.0 * sf, 3.0 * sf], 0.0),
    );

    // Axis captions
    {
        let lbl_px = 7.8 * sf;
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "1.0",
            panel.x + 8.0 * sf,
            graph.y + 8.0 * sf,
            lbl_px,
            theme.fg_muted,
        );
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "0.0",
            panel.x + 8.0 * sf,
            graph.bottom(),
            lbl_px,
            theme.fg_muted,
        );
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "Input Pressure ->",
            graph.x + graph.w * 0.5 - 42.0 * sf,
            graph.bottom() + 13.0 * sf,
            lbl_px,
            theme.fg_muted,
        );
    }

    // Tangent lines from endpoints to P1 and P2
    let p0 = Point::new(graph.x, graph.bottom());
    let p3 = Point::new(graph.right(), graph.y);
    let p1 = Point::new(
        graph.x + curve[0].clamp(0.0, 1.0) * graph.w,
        graph.bottom() - curve[1].clamp(0.0, 1.0) * graph.h,
    );
    let p2 = Point::new(
        graph.x + curve[2].clamp(0.0, 1.0) * graph.w,
        graph.bottom() - curve[3].clamp(0.0, 1.0) * graph.h,
    );
    draw_line(
        pixmap,
        p0,
        p1,
        with_alpha(theme.accent, 145),
        1.0 * sf,
        StrokeDash::new(vec![3.0 * sf, 2.5 * sf], 0.0),
    );
    draw_line(
        pixmap,
        p3,
        p2,
        with_alpha(theme.accent, 145),
        1.0 * sf,
        StrokeDash::new(vec![3.0 * sf, 2.5 * sf], 0.0),
    );

    // Sampled cubic Bézier pressure curve
    let mut pb = PathBuilder::new();
    pb.move_to(p0.x, p0.y);
    for i in 1..=40 {
        let px_norm = i as f32 / 40.0;
        let py_norm = eval_pressure_curve(px_norm, curve);
        pb.line_to(
            graph.x + px_norm * graph.w,
            graph.bottom() - py_norm * graph.h,
        );
    }
    if let Some(path) = pb.finish() {
        let paint = solid_paint(theme.accent);
        let st = SkiaStroke {
            width: 2.2 * sf,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
    }

    // Live thickness-preview stroke bar beneath graph (pressure 0..1 -> width)
    let prev_rect = scale_rect(
        Rect::new(panel_l.x + 12.0, graph_l.bottom() + 24.0, panel_l.w - 24.0, 38.0),
        sf,
    );
    fill_rect(pixmap, prev_rect, theme.surface);
    stroke_rect(pixmap, prev_rect, theme.border, 0.9 * sf, None);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "LIVE PREVIEW",
            prev_rect.x + 6.0 * sf,
            prev_rect.y + 11.0 * sf,
            7.4 * sf,
            theme.fg_muted,
        );
    }
    let sx0 = prev_rect.x + 14.0 * sf;
    let sx1 = prev_rect.right() - 14.0 * sf;
    let sy = prev_rect.y + prev_rect.h * 0.66;
    let steps = 36usize;
    let preview_col = theme.fg;
    for i in 0..steps {
        let t0 = i as f32 / steps as f32;
        let t1 = (i + 1) as f32 / steps as f32;
        let tm = 0.5 * (t0 + t1);
        let out_p = eval_pressure_curve(tm, curve);
        let w = (1.0 + out_p * 7.5) * sf;
        let x0 = sx0 + (sx1 - sx0) * t0;
        let x1 = sx0 + (sx1 - sx0) * t1;
        draw_line(pixmap, Point::new(x0, sy), Point::new(x1, sy), preview_col, w, None);
    }

    // Control point handles + preset / Done / Close buttons
    let bpx = 9.0 * sf;
    let (basc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, bpx);
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        match hit.action {
            PressureCurveHit::Graph => {}
            PressureCurveHit::ControlPoint(_) => {
                let sq = Rect::new(br.x + 2.0 * sf, br.y + 2.0 * sf, br.w - 4.0 * sf, br.h - 4.0 * sf);
                fill_rect(pixmap, sq, theme.window_bg);
                stroke_rect(pixmap, sq, theme.accent, 1.8 * sf, None);
                fill_rect(
                    pixmap,
                    Rect::new(sq.x + sq.w * 0.3, sq.y + sq.h * 0.3, sq.w * 0.4, sq.h * 0.4),
                    theme.accent,
                );
            }
            PressureCurveHit::Close => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let r = 3.5 * sf;
                draw_sharp_line(pixmap, Point::new(cx - r, cy - r), Point::new(cx + r, cy + r), theme.fg, 1.3 * sf);
                draw_sharp_line(pixmap, Point::new(cx + r, cy - r), Point::new(cx - r, cy + r), theme.fg, 1.3 * sf);
            }
            PressureCurveHit::PresetSoft
            | PressureCurveHit::PresetLinear
            | PressureCurveHit::PresetFirm
            | PressureCurveHit::Done => {
                let is_done = hit.action == PressureCurveHit::Done;
                let lbl = match hit.action {
                    PressureCurveHit::PresetSoft => "Soft",
                    PressureCurveHit::PresetLinear => "Linear",
                    PressureCurveHit::PresetFirm => "Firm",
                    PressureCurveHit::Done => "Done",
                    _ => "",
                };
                fill_rect(pixmap, br, if is_done { theme.accent } else { theme.surface });
                stroke_rect(
                    pixmap,
                    br,
                    if is_done { theme.accent } else { theme.border },
                    1.0 * sf,
                    None,
                );
                let fg = if is_done { contrast_text(theme.accent) } else { theme.fg };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    fg,
                );
            }
        }
    }
}

/// Renders the semi-transparent, `0px` sharp-edged interactive Geometry Tool overlay (Ruler,
/// Set Square, or Protractor) with cm/mm or degree markings, angle badge, rotation knob, and
/// live snap readout pill while drawing with Pen or Highlighter. Never exported to PDF!
#[allow(clippy::too_many_arguments)]
fn draw_geometry_tool_overlay(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    gt: GeometryToolState,
    snap_readout: Option<&str>,
    cursor_screen_pos: Option<Point>,
    proj: PageProjector,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let body_fill = with_alpha(theme.surface, 155);
    let edge_col = theme.accent;
    let tick_col = with_alpha(theme.fg, 220);
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut track = |p: Point| {
        min_x = min_x.min(p.x);
        max_x = max_x.max(p.x);
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    };

    let mut pt = |lx: f32, ly: f32| -> Point {
        let sp = proj.pt(gt.local_to_page(lx, ly));
        track(sp);
        sp
    };

    match gt.kind {
        GeometryToolKind::Ruler => {
            let hw = gt.size_pt * 0.5;
            let hh = gt.ruler_thickness() * 0.5;
            let c0 = pt(-hw, -hh);
            let c1 = pt(hw, -hh);
            let c2 = pt(hw, hh);
            let c3 = pt(-hw, hh);
            let mut pb = PathBuilder::new();
            pb.move_to(c0.x, c0.y);
            pb.line_to(c1.x, c1.y);
            pb.line_to(c2.x, c2.y);
            pb.line_to(c3.x, c3.y);
            pb.close();
            if let Some(path) = pb.finish() {
                let fp = solid_paint(body_fill);
                pixmap.fill_path(&path, &fp, FillRule::Winding, Transform::identity(), None);
                let sp = solid_paint(edge_col);
                let st = SkiaStroke {
                    width: 1.4 * sf,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &sp, &st, Transform::identity(), None);
            }
            // Millimeter & centimeter tick marks along top edge
            let total_mm = (gt.size_pt / PT_PER_MM).floor() as i32;
            let lbl_px = (7.8 * sf).max(6.5 * sf);
            for mm in 0..=total_mm {
                let lx = -hw + mm as f32 * PT_PER_MM;
                let tick_len = if mm % 10 == 0 {
                    12.0
                } else if mm % 5 == 0 {
                    8.0
                } else {
                    4.5
                };
                let a = pt(lx, -hh);
                let b = pt(lx, -hh + tick_len);
                draw_sharp_line(pixmap, a, b, tick_col, if mm % 10 == 0 { 1.1 * sf } else { 0.75 * sf });
                if mm % 10 == 0 && mm < total_mm {
                    let cm_lbl = format!("{}", mm / 10);
                    let lp = pt(lx + 2.5, -hh + 19.0);
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &cm_lbl,
                        lp.x,
                        lp.y,
                        lbl_px,
                        tick_col,
                    );
                }
            }
            // Live angle badge at center of ruler (crisp high-contrast mini pill)
            let ang_txt = format!("{:.1}°", gt.angle_deg);
            let ap = pt(0.0, hh - 10.0);
            let apx = 8.4 * sf;
            let atw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &ang_txt, apx);
            let (aasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, apx);
            let pill = Rect::new(
                ap.x - atw * 0.5 - 4.0 * sf,
                ap.y - 7.0 * sf,
                atw + 8.0 * sf,
                14.0 * sf,
            );
            fill_rect(pixmap, pill, with_alpha(theme.window_bg, 232));
            stroke_rect(pixmap, pill, with_alpha(theme.accent, 190), 0.9 * sf, None);
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                &ang_txt,
                pill.x + 4.0 * sf,
                pill.y + (pill.h + aasc) * 0.5 - sf,
                apx,
                theme.fg,
            );
        }
        GeometryToolKind::SetSquare => {
            let s = gt.size_pt;
            let ox = -s / 3.0;
            let oy = s / 3.0;
            let p0 = pt(ox, oy);
            let p1 = pt(ox + s, oy);
            let p2 = pt(ox, oy - s);
            let mut pb = PathBuilder::new();
            pb.move_to(p0.x, p0.y);
            pb.line_to(p1.x, p1.y);
            pb.line_to(p2.x, p2.y);
            pb.close();
            if let Some(path) = pb.finish() {
                let fp = solid_paint(body_fill);
                pixmap.fill_path(&path, &fp, FillRule::Winding, Transform::identity(), None);
                let sp = solid_paint(edge_col);
                let st = SkiaStroke {
                    width: 1.4 * sf,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &sp, &st, Transform::identity(), None);
            }
            // Inner triangular cutout outline
            let q0 = pt(ox + s * 0.16, oy - s * 0.16);
            let q1 = pt(ox + s * 0.62, oy - s * 0.16);
            let q2 = pt(ox + s * 0.16, oy - s * 0.62);
            stroke_sharp_poly(
                pixmap,
                &[(q0.x, q0.y), (q1.x, q1.y), (q2.x, q2.y)],
                true,
                with_alpha(edge_col, 160),
                1.0 * sf,
            );
            // cm/mm ticks on horizontal & vertical legs
            let total_mm = (s / PT_PER_MM).floor() as i32;
            for mm in 0..=total_mm {
                if mm % 2 != 0 && mm % 5 != 0 {
                    continue;
                }
                let d = mm as f32 * PT_PER_MM;
                let tlen = if mm % 10 == 0 { 9.0 } else if mm % 5 == 0 { 6.0 } else { 3.5 };
                // Horizontal leg
                let p0 = pt(ox + d, oy);
                let p1 = pt(ox + d, oy - tlen);
                draw_sharp_line(pixmap, p0, p1, tick_col, 0.8 * sf);
                // Vertical leg
                let q0 = pt(ox, oy - d);
                let q1 = pt(ox + tlen, oy - d);
                draw_sharp_line(pixmap, q0, q1, tick_col, 0.8 * sf);
            }
            // Degree markings: 90°, 45°, 45° + current angle
            let deg_px = 8.4 * sf;
            let p90 = pt(ox + 12.0, oy - 12.0);
            let p45a = pt(ox + s - 34.0, oy - 12.0);
            let p45b = pt(ox + 10.0, oy - s + 32.0);
            let mut pm = pixmap.as_mut();
            draw_text_rgba(&mut pm, font_atlas, FontFamilyHint::Monospace, "90°", p90.x, p90.y, deg_px, theme.accent);
            draw_text_rgba(&mut pm, font_atlas, FontFamilyHint::Monospace, "45°", p45a.x, p45a.y, deg_px, tick_col);
            draw_text_rgba(&mut pm, font_atlas, FontFamilyHint::Monospace, "45°", p45b.x, p45b.y, deg_px, tick_col);
        }
        GeometryToolKind::Protractor => {
            let r = gt.size_pt;
            let mut pb = PathBuilder::new();
            let start = pt(r, 0.0);
            pb.move_to(start.x, start.y);
            for deg in 1..=180 {
                let rad = (deg as f32).to_radians();
                let ap = pt(r * rad.cos(), -r * rad.sin());
                pb.line_to(ap.x, ap.y);
            }
            pb.close();
            if let Some(path) = pb.finish() {
                let fp = solid_paint(body_fill);
                pixmap.fill_path(&path, &fp, FillRule::Winding, Transform::identity(), None);
                let sp = solid_paint(edge_col);
                let st = SkiaStroke {
                    width: 1.4 * sf,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &sp, &st, Transform::identity(), None);
            }
            // Center crosshair
            let ch0 = pt(-10.0, 0.0);
            let ch1 = pt(10.0, 0.0);
            let cv0 = pt(0.0, -10.0);
            let cv1 = pt(0.0, 6.0);
            draw_sharp_line(pixmap, ch0, ch1, edge_col, 1.1 * sf);
            draw_sharp_line(pixmap, cv0, cv1, edge_col, 1.1 * sf);
            // 5°, 10°, 45°, 90° degree ticks along semicircle
            let lbl_px = 7.8 * sf;
            for deg in (0..=180).step_by(5) {
                let rad = (deg as f32).to_radians();
                let tlen = if deg % 90 == 0 {
                    15.0
                } else if deg % 45 == 0 {
                    12.0
                } else if deg % 10 == 0 {
                    8.5
                } else {
                    4.5
                };
                let outer = pt(r * rad.cos(), -r * rad.sin());
                let inner = pt((r - tlen) * rad.cos(), -(r - tlen) * rad.sin());
                draw_sharp_line(
                    pixmap,
                    outer,
                    inner,
                    if deg % 45 == 0 { edge_col } else { tick_col },
                    if deg % 45 == 0 { 1.1 * sf } else { 0.75 * sf },
                );
                if deg % 45 == 0 {
                    let lbl = format!("{deg}°");
                    let lp = pt((r - 24.0) * rad.cos() - 8.0, -(r - 24.0) * rad.sin() + 3.0);
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &lbl,
                        lp.x,
                        lp.y,
                        lbl_px,
                        tick_col,
                    );
                }
            }
        }
    }

    // Rotation handle knob + short connector line
    let rot_pos = proj.pt(gt.rotate_handle_pos());
    track(rot_pos);
    let hr = 5.5 * sf;
    let rbox = Rect::new(rot_pos.x - hr, rot_pos.y - hr, hr * 2.0, hr * 2.0);
    fill_rect(pixmap, rbox, theme.window_bg);
    stroke_rect(pixmap, rbox, theme.accent, 1.5 * sf, None);
    fill_rect(
        pixmap,
        Rect::new(rot_pos.x - 2.0 * sf, rot_pos.y - 2.0 * sf, 4.0 * sf, 4.0 * sf),
        theme.accent,
    );

    // Live snap readout pill near cursor while drawing along a geometry edge or arc
    if let Some(readout) = snap_readout {
        let anchor = cursor_screen_pos
            .map(|cp| Point::new(cp.x * sf + 14.0 * sf, cp.y * sf - 24.0 * sf))
            .unwrap_or(Point::new(rot_pos.x + 12.0 * sf, rot_pos.y - 16.0 * sf));
        let px = 9.5 * sf;
        let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, readout, px);
        let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, px);
        let bw = tw + 12.0 * sf;
        let bh = 18.0 * sf;
        let pill = Rect::new(
            anchor.x.clamp(6.0 * sf, (phys_w as f32 - bw - 6.0 * sf).max(6.0 * sf)),
            anchor.y.clamp(6.0 * sf, (phys_h as f32 - bh - 6.0 * sf).max(6.0 * sf)),
            bw,
            bh,
        );
        fill_rect(pixmap, pill, with_alpha(theme.window_bg, 248));
        stroke_rect(pixmap, pill, theme.accent, 1.2 * sf, None);
        {
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Monospace,
                readout,
                pill.x + 6.0 * sf,
                pill.y + (pill.h + asc) * 0.5 - sf,
                px,
                theme.accent,
            );
        }
        track(Point::new(pill.x, pill.y));
        track(Point::new(pill.right(), pill.bottom()));
    }

    if min_x.is_finite() && max_x.is_finite() {
        let bb = Rect::from_ltrb(min_x, min_y, max_x, max_y);
        Some(rect_to_damage(bb, 16.0 * sf, phys_w, phys_h))
    } else {
        None
    }
}

/// Renders bright glowing ephemeral Laser Pointer trails in dynamic overlays (2s idle fade).
#[allow(clippy::too_many_arguments)]
fn draw_laser_trails(
    pixmap: &mut Pixmap,
    vp: ViewportTransform,
    doc: &Document,
    trails: &[LaserTrail],
    fade_alpha: f32,
    _theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let a = fade_alpha.clamp(0.0, 1.0);
    if a <= 0.005 {
        return None;
    }
    let outer_col = [255, 36, 48, (64.0 * a).round() as u8];
    let mid_col = [255, 52, 62, (150.0 * a).round() as u8];
    let core_col = [255, 242, 242, (248.0 * a).round() as u8];

    let mut dmg = DamageRect::empty();
    for trail in trails {
        if trail.page_index >= doc.pages.len() || trail.points.is_empty() {
            continue;
        }
        let proj = PageProjector::for_page(vp, doc, trail.page_index, sf);
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut pb = PathBuilder::new();
        let p0 = proj.pt(trail.points[0]);
        pb.move_to(p0.x, p0.y);
        min_x = min_x.min(p0.x);
        max_x = max_x.max(p0.x);
        min_y = min_y.min(p0.y);
        max_y = max_y.max(p0.y);
        let mut last = p0;
        for &pt in &trail.points[1..] {
            let sp = proj.pt(pt);
            pb.line_to(sp.x, sp.y);
            min_x = min_x.min(sp.x);
            max_x = max_x.max(sp.x);
            min_y = min_y.min(sp.y);
            max_y = max_y.max(sp.y);
            last = sp;
        }
        if trail.points.len() == 1 {
            fill_circle(pixmap, p0.x, p0.y, 6.0 * sf, outer_col);
            fill_circle(pixmap, p0.x, p0.y, 3.2 * sf, mid_col);
            fill_circle(pixmap, p0.x, p0.y, 1.5 * sf, core_col);
        } else if let Some(path) = pb.finish() {
            for (col, w) in [
                (outer_col, 11.0 * sf),
                (mid_col, 5.2 * sf),
                (core_col, 2.1 * sf),
            ] {
                let paint = solid_paint(col);
                let st = SkiaStroke {
                    width: w,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Default::default()
                };
                pixmap.stroke_path(&path, &paint, &st, Transform::identity(), None);
            }
            // Bright laser dot at the leading tip
            fill_circle(pixmap, last.x, last.y, 6.5 * sf, outer_col);
            fill_circle(pixmap, last.x, last.y, 2.4 * sf, core_col);
        }
        let bb = Rect::from_ltrb(min_x, min_y, max_x, max_y);
        dmg = dmg.union(rect_to_damage(bb, 14.0 * sf, phys_w, phys_h));
    }
    if dmg.is_empty() {
        None
    } else {
        Some(dmg)
    }
}

/// Computes logical `(panel_rect, hits)` for the inline choice popover shown after releasing an
/// outward drag on a cropped PDF edge (`Restore PDF` vs. `Expand` with `Blank`/`Dots`/`Ruled`/`Graph`).
#[allow(clippy::too_many_arguments)]
pub fn crop_choice_popover_hit_rects(
    vp: ViewportTransform,
    doc: &Document,
    page_index: usize,
    edge_code: u8,
    logical_w: f32,
    logical_h: f32,
    toolbar_folded: bool,
    show_left_rail: bool,
    show_right_bar: bool,
    right_panel_folded: bool,
    right_panel_width: f32,
    right_panel_popped_out: bool,
    right_panel_float_size: (f32, f32),
) -> Option<(Rect, Vec<CropChoiceHitRect>)> {
    if page_index >= doc.pages.len() {
        return None;
    }
    let total = vp.page_total_screen_rect(doc, page_index);
    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(160.0);
    let left_safe = if show_left_rail {
        let (lp, lt) = left_rail_panel_and_tab_rects(logical_w, logical_h, toolbar_folded);
        lp.union(&lt).right() + 8.0
    } else {
        8.0
    };
    let right_safe = if show_right_bar {
        let (rp, rt) = right_inspector_panel_and_tab_rects(
            logical_w,
            logical_h,
            right_panel_folded,
            right_panel_width,
            right_panel_popped_out,
            right_panel_float_size,
        );
        let left_most = if rp.w > 0.0 { rp.x.min(rt.x) } else { rt.x };
        (left_most - 8.0).max(left_safe + 120.0)
    } else {
        (logical_w - 8.0).max(left_safe + 120.0)
    };

    let pad = 6.0_f32;
    let hdr_h = 18.0_f32;
    let row_h = 22.0_f32;
    let gap = 4.0_f32;
    let panel_w = 252.0_f32.min((right_safe - left_safe).max(180.0));
    let panel_h = pad * 2.0 + hdr_h + gap + row_h + gap + row_h + 14.0;

    let (raw_x, raw_y) = match edge_code {
        0 => (total.x + (total.w - panel_w) * 0.5, total.y - panel_h - 14.0),
        1 => (total.right() + 14.0, total.y + (total.h - panel_h) * 0.5),
        2 => (total.x + (total.w - panel_w) * 0.5, total.bottom() + 14.0),
        _ => (total.x - panel_w - 14.0, total.y + (total.h - panel_h) * 0.5),
    };
    let px = raw_x.clamp(left_safe, (right_safe - panel_w).max(left_safe));
    let py = raw_y.clamp(8.0, (usable_h - panel_h - 8.0).max(8.0));
    let panel = Rect::new(px, py, panel_w, panel_h);

    let inner_w = panel_w - pad * 2.0;
    let mut hits = Vec::with_capacity(6);
    hits.push(CropChoiceHitRect {
        rect: Rect::new(panel.right() - pad - 16.0, py + pad, 16.0, 16.0),
        action: CropChoiceHit::Cancel,
    });
    let r1_y = py + pad + hdr_h + gap;
    hits.push(CropChoiceHitRect {
        rect: Rect::new(px + pad, r1_y, inner_w, row_h),
        action: CropChoiceHit::RestorePdf,
    });
    let r2_y = r1_y + row_h + gap + 14.0;
    let guides = PageGuide::CLASSIC;
    let gw = (inner_w - gap * 3.0) / 4.0;
    for (i, g) in guides.into_iter().enumerate() {
        hits.push(CropChoiceHitRect {
            rect: Rect::new(px + pad + i as f32 * (gw + gap), r2_y, gw, row_h),
            action: CropChoiceHit::ExpandGuide(g),
        });
    }
    Some((panel, hits))
}

#[allow(clippy::too_many_arguments)]
fn draw_crop_outward_preview(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    vp: ViewportTransform,
    doc: &Document,
    page_index: usize,
    edge_code: u8,
    delta_pt: f32,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let total = vp.page_total_screen_rect(doc, page_index);
    let d_px = delta_pt * vp.scale();
    let band_l = match edge_code {
        0 => Rect::new(total.x, total.y - d_px, total.w, d_px),
        1 => Rect::new(total.right(), total.y, d_px, total.h),
        2 => Rect::new(total.x, total.bottom(), total.w, d_px),
        _ => Rect::new(total.x - d_px, total.y, d_px, total.h),
    };
    let band = scale_rect(band_l, sf);
    fill_rect(pixmap, band, with_alpha(theme.accent, 32));
    stroke_rect(
        pixmap,
        band,
        theme.accent,
        1.3 * sf,
        StrokeDash::new(vec![5.0 * sf, 4.0 * sf], 0.0),
    );

    let label = format!("+{:.0} pt — release: Restore PDF or Expand", delta_pt.round());
    let lpx = 9.5 * sf;
    let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &label, lpx);
    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lpx);
    let pw = tw + 14.0 * sf;
    let ph = 18.0 * sf;
    let px = (band.x + (band.w - pw) * 0.5).clamp(6.0 * sf, (phys_w as f32 - pw - 6.0 * sf).max(6.0 * sf));
    let py = (band.y + (band.h - ph) * 0.5).clamp(6.0 * sf, (phys_h as f32 - ph - 32.0 * sf).max(6.0 * sf));
    let pill = Rect::new(px, py, pw, ph);
    fill_rect(pixmap, pill, with_alpha(theme.window_bg, 248));
    stroke_rect(pixmap, pill, theme.accent, 1.1 * sf, None);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &label,
            pill.x + 7.0 * sf,
            pill.y + (pill.h + asc) * 0.5 - sf,
            lpx,
            theme.accent,
        );
    }
    Some(rect_to_damage(band.union(&pill), 6.0 * sf, phys_w, phys_h))
}

#[allow(clippy::too_many_arguments)]
fn draw_crop_choice_popover(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    vp: ViewportTransform,
    doc: &Document,
    page_index: usize,
    edge_code: u8,
    delta_pt: f32,
    logical_w: f32,
    logical_h: f32,
    toolbar_folded: bool,
    show_left_rail: bool,
    show_right_bar: bool,
    right_panel_folded: bool,
    right_panel_width: f32,
    right_panel_popped_out: bool,
    right_panel_float_size: (f32, f32),
    cursor_screen_pos: Option<Point>,
    theme: &Theme,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let (panel_l, hits) = crop_choice_popover_hit_rects(
        vp,
        doc,
        page_index,
        edge_code,
        logical_w,
        logical_h,
        toolbar_folded,
        show_left_rail,
        show_right_bar,
        right_panel_folded,
        right_panel_width,
        right_panel_popped_out,
        right_panel_float_size,
    )?;
    let panel = scale_rect(panel_l, sf);
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, panel, theme.accent, 1.4 * sf, None);

    let title = format!("CROPPED EDGE (+{:.0} pt)", delta_pt.round());
    let tpx = 9.0 * sf;
    let (tasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, tpx);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &title,
            panel.x + 6.0 * sf,
            panel.y + 6.0 * sf + tasc,
            tpx,
            theme.accent,
        );
        let sub_y = panel.y + (6.0 + 18.0 + 4.0 + 22.0 + 4.0) * sf + tasc;
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "OR EXPAND MARGIN WITH GUIDE:",
            panel.x + 6.0 * sf,
            sub_y,
            8.2 * sf,
            theme.fg_muted,
        );
    }

    let bpx = 9.5 * sf;
    let (basc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, bpx);
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        let hovered = cursor_screen_pos.is_some_and(|cp| hit.rect.contains_point(cp));
        match hit.action {
            CropChoiceHit::Cancel => {
                if hovered {
                    fill_rect(pixmap, br, theme.surface);
                }
                stroke_rect(pixmap, br, theme.border, 0.8 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "x", bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "x",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    theme.fg_muted,
                );
            }
            CropChoiceHit::RestorePdf => {
                let bg = if hovered {
                    theme.accent
                } else {
                    with_alpha(theme.accent, 215)
                };
                fill_rect(pixmap, br, bg);
                stroke_rect(pixmap, br, theme.accent, 1.0 * sf, None);
                let lbl = "Restore PDF (Uncrop)";
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    contrast_text(theme.accent),
                );
            }
            CropChoiceHit::ExpandGuide(g) => {
                let bg = if hovered { theme.accent } else { theme.surface };
                fill_rect(pixmap, br, bg);
                stroke_rect(
                    pixmap,
                    br,
                    if hovered { theme.accent } else { theme.border },
                    0.9 * sf,
                    None,
                );
                let lbl = g.short_label();
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, bpx);
                let fg = if hovered {
                    contrast_text(theme.accent)
                } else {
                    theme.fg
                };
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    fg,
                );
            }
        }
    }
    Some(rect_to_damage(panel, 4.0 * sf, phys_w, phys_h))
}

/// Computes logical `(panel_rect, hits)` for the floating `LAYERS` panel anchored beside the Left Rail.
#[allow(clippy::too_many_arguments)]
pub fn layers_panel_hit_rects(
    logical_w: f32,
    logical_h: f32,
    toolbar_folded: bool,
    show_left_rail: bool,
    show_right_bar: bool,
    right_panel_folded: bool,
    right_panel_width: f32,
    right_panel_popped_out: bool,
    right_panel_float_size: (f32, f32),
    doc: &Document,
) -> (Rect, Vec<LayersPanelHitRect>) {
    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(160.0);
    let left_x = if show_left_rail {
        let (lp, lt) = left_rail_panel_and_tab_rects(logical_w, logical_h, toolbar_folded);
        lp.union(&lt).right() + 8.0
    } else {
        10.0
    };
    let right_limit = if show_right_bar {
        let (rp, rt) = right_inspector_panel_and_tab_rects(
            logical_w,
            logical_h,
            right_panel_folded,
            right_panel_width,
            right_panel_popped_out,
            right_panel_float_size,
        );
        let lm = if rp.w > 0.0 { rp.x.min(rt.x) } else { rt.x };
        (lm - 8.0).max(left_x + 180.0)
    } else {
        (logical_w - 8.0).max(left_x + 180.0)
    };

    let pad = 8.0_f32;
    let hdr_h = 22.0_f32;
    let row_h = 24.0_f32;
    let gap = 3.0_f32;
    let footer_h = 16.0_f32;
    let panel_w = 268.0_f32.min((right_limit - left_x).max(196.0));
    let rows = doc.layers.len().max(1);
    let max_rows = (((usable_h - 40.0 - hdr_h - footer_h - pad * 2.0) / (row_h + gap)).floor() as usize).max(1);
    let shown_rows = rows.min(max_rows);
    let panel_h = pad * 2.0
        + hdr_h
        + 6.0
        + shown_rows as f32 * row_h
        + shown_rows.saturating_sub(1) as f32 * gap
        + 6.0
        + footer_h;
    let panel_y = 12.0_f32.min((usable_h - panel_h - 8.0).max(4.0));
    let panel = Rect::new(left_x, panel_y, panel_w, panel_h);

    let mut hits = Vec::with_capacity(shown_rows * 6 + 2);
    let close_r = Rect::new(panel.right() - pad - 18.0, panel_y + pad + 1.0, 18.0, 18.0);
    let add_r = Rect::new(close_r.x - 4.0 - 20.0, panel_y + pad + 1.0, 20.0, 18.0);
    hits.push(LayersPanelHitRect {
        rect: add_r,
        action: LayersPanelHit::AddLayer,
    });
    hits.push(LayersPanelHitRect {
        rect: close_r,
        action: LayersPanelHit::Close,
    });

    let mut cy = panel_y + pad + hdr_h + 6.0;
    let btn_w = 20.0_f32;
    let bgap = 2.0_f32;
    for layer in doc.layers.iter().take(shown_rows) {
        let del_x = panel.right() - pad - 18.0;
        let ren_x = del_x - bgap - btn_w;
        let exp_x = ren_x - bgap - btn_w;
        let lock_x = exp_x - bgap - btn_w;
        let vis_x = lock_x - bgap - btn_w;
        let name_w = (vis_x - 4.0 - (panel.x + pad)).max(40.0);
        hits.push(LayersPanelHitRect {
            rect: Rect::new(panel.x + pad, cy, name_w, row_h),
            action: LayersPanelHit::SelectLayer(layer.id),
        });
        hits.push(LayersPanelHitRect {
            rect: Rect::new(vis_x, cy + 2.0, btn_w, row_h - 4.0),
            action: LayersPanelHit::ToggleVisible(layer.id),
        });
        hits.push(LayersPanelHitRect {
            rect: Rect::new(lock_x, cy + 2.0, btn_w, row_h - 4.0),
            action: LayersPanelHit::ToggleLocked(layer.id),
        });
        hits.push(LayersPanelHitRect {
            rect: Rect::new(exp_x, cy + 2.0, btn_w, row_h - 4.0),
            action: LayersPanelHit::ToggleExport(layer.id),
        });
        hits.push(LayersPanelHitRect {
            rect: Rect::new(ren_x, cy + 2.0, btn_w, row_h - 4.0),
            action: LayersPanelHit::RenameLayer(layer.id),
        });
        if layer.id != 0 {
            hits.push(LayersPanelHitRect {
                rect: Rect::new(del_x, cy + 2.0, 18.0, row_h - 4.0),
                action: LayersPanelHit::DeleteLayer(layer.id),
            });
        }
        cy += row_h + gap;
    }

    (panel, hits)
}

fn draw_layers_panel(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let theme = state.theme;
    let (panel_l, hits) = layers_panel_hit_rects(
        logical_w,
        logical_h,
        state.toolbar_folded,
        state.extras.show_left_rail,
        state.extras.show_right_bar,
        state.extras.right_panel_folded,
        state.extras.right_panel_width,
        state.extras.right_panel_popped_out,
        state.extras.right_panel_float_size,
        state.doc,
    );
    let panel = scale_rect(panel_l, sf);
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, panel, theme.border, 1.3 * sf, None);
    // Crisp top accent rule
    fill_rect(pixmap, Rect::new(panel.x, panel.y, panel.w, 2.0 * sf), theme.accent);

    let hdr_px = 10.0 * sf;
    let (hasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, hdr_px);
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "LAYERS",
            panel.x + 8.0 * sf,
            panel.y + 8.0 * sf + hasc + 2.0 * sf,
            hdr_px,
            theme.accent,
        );
    }

    let bpx = 9.0 * sf;
    let (basc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, bpx);
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        match hit.action {
            LayersPanelHit::AddLayer => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.accent, 0.9 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "+", bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "+",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    theme.accent,
                );
            }
            LayersPanelHit::Close => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.8 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "x", bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "x",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    theme.fg_muted,
                );
            }
            LayersPanelHit::SelectLayer(lid) => {
                let Some(layer) = state.doc.layer_by_id(lid) else {
                    continue;
                };
                let is_active = state.doc.active_layer_id == lid;
                let bg = if is_active {
                    with_alpha(theme.accent, 48)
                } else {
                    theme.surface
                };
                fill_rect(pixmap, br, bg);
                stroke_rect(
                    pixmap,
                    br,
                    if is_active { theme.accent } else { theme.border },
                    0.9 * sf,
                    None,
                );
                if is_active {
                    fill_rect(pixmap, Rect::new(br.x, br.y, 2.5 * sf, br.h), theme.accent);
                }
                let raw_name = if state.extras.renaming_layer_id == Some(lid) {
                    format!("{}|", state.extras.renaming_layer_text)
                } else {
                    layer.name.clone()
                };
                let name = truncate_label_to_width(
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &raw_name,
                    bpx,
                    (br.w - 10.0 * sf).max(16.0 * sf),
                );
                let fg = if !layer.visible {
                    theme.fg_muted
                } else if is_active {
                    theme.accent
                } else {
                    theme.fg
                };
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &name,
                    br.x + 6.0 * sf,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    fg,
                );
            }
            LayersPanelHit::ToggleVisible(lid) => {
                let vis = state.doc.is_layer_visible(lid);
                fill_rect(pixmap, br, if vis { with_alpha(theme.accent, 42) } else { theme.surface });
                stroke_rect(
                    pixmap,
                    br,
                    if vis { theme.accent } else { theme.border },
                    0.8 * sf,
                    None,
                );
                let lbl = if vis { "V" } else { "-" };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    if vis { theme.accent } else { theme.fg_muted },
                );
            }
            LayersPanelHit::ToggleLocked(lid) => {
                let locked = state.doc.is_layer_locked(lid);
                fill_rect(
                    pixmap,
                    br,
                    if locked { with_alpha(theme.warning, 56) } else { theme.surface },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if locked { theme.warning } else { theme.border },
                    0.8 * sf,
                    None,
                );
                let lbl = if locked { "L" } else { "u" };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    if locked { theme.warning } else { theme.fg_muted },
                );
            }
            LayersPanelHit::ToggleExport(lid) => {
                let exp = state.doc.is_layer_exported(lid);
                fill_rect(pixmap, br, if exp { with_alpha(theme.accent, 34) } else { theme.surface });
                stroke_rect(
                    pixmap,
                    br,
                    if exp { theme.accent } else { theme.border },
                    0.8 * sf,
                    None,
                );
                let lbl = if exp { "E" } else { "-" };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    if exp { theme.fg } else { theme.fg_muted },
                );
            }
            LayersPanelHit::DeleteLayer(_) => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.8 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "x", bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "x",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    theme.error,
                );
            }
            LayersPanelHit::RenameLayer(lid) => {
                let active_ren = state.extras.renaming_layer_id == Some(lid);
                fill_rect(
                    pixmap,
                    br,
                    if active_ren {
                        with_alpha(theme.accent, 52)
                    } else {
                        theme.surface
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if active_ren { theme.accent } else { theme.border },
                    0.8 * sf,
                    None,
                );
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "R", bpx);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "R",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + basc) * 0.5 - sf,
                    bpx,
                    if active_ren { theme.accent } else { theme.fg_muted },
                );
            }
        }
    }

    // Subtle legend footer (`V:Vis  L:Lock  E:Exp  R:Ren`)
    let foot_px = 8.0 * sf;
    let (fasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, foot_px);
    let mut pm = pixmap.as_mut();
    draw_text_rgba(
        &mut pm,
        font_atlas,
        FontFamilyHint::Monospace,
        "V:Vis  L:Lock  E:Exp  R:Ren",
        panel.x + 8.0 * sf,
        panel.bottom() - 6.0 * sf - (10.0 * sf - fasc).max(0.0) * 0.3,
        foot_px,
        theme.fg_muted,
    );
}

fn truncate_label_to_width(
    font_atlas: &FontAtlas,
    family: FontFamilyHint,
    text: &str,
    size_px: f32,
    max_w: f32,
) -> String {
    if measure_text_width(font_atlas, family, text, size_px) <= max_w {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        out.push(ch);
        if measure_text_width(font_atlas, family, &out, size_px) > max_w - size_px * 0.9 {
            out.pop();
            out.push('~');
            break;
        }
    }
    out
}

/// Computes the collision-free logical rectangle for the Right Inspector `PAGES` hover thumbnail card
/// positioned immediately to the left of the Right Inspector panel.
#[allow(clippy::too_many_arguments)]
pub fn page_hover_thumbnail_rect(
    doc: &Document,
    page_index: usize,
    row_rect: Rect,
    logical_w: f32,
    logical_h: f32,
    toolbar_folded: bool,
    show_left_rail: bool,
    right_panel_folded: bool,
    right_panel_width: f32,
    right_panel_popped_out: bool,
    right_panel_float_size: (f32, f32),
) -> Option<Rect> {
    let page = doc.pages.get(page_index)?;
    let (rp_panel, rp_tab) = right_inspector_panel_and_tab_rects(
        logical_w,
        logical_h,
        right_panel_folded,
        right_panel_width,
        right_panel_popped_out,
        right_panel_float_size,
    );
    if rp_panel.w <= 0.0 {
        return None;
    }
    let left_safe = if show_left_rail {
        let (lp, lt) = left_rail_panel_and_tab_rects(logical_w, logical_h, toolbar_folded);
        lp.union(&lt).right() + 8.0
    } else {
        8.0
    };
    let right_limit = rp_panel.x.min(rp_tab.x) - 8.0;
    let usable_h = (logical_h - STATUSLINE_HEIGHT).max(120.0);

    let pw = page.total_width().max(1.0);
    let ph = page.total_height().max(1.0);
    let pad = 6.0_f32;
    let caption_h = 18.0_f32;
    let max_img_w = 152.0_f32.min((right_limit - left_safe - pad * 2.0).max(64.0));
    let max_img_h = 204.0_f32.min((usable_h - 48.0 - caption_h - pad * 2.0).max(64.0));
    let scale = (max_img_w / pw).min(max_img_h / ph);
    let img_w = (pw * scale).clamp(48.0, max_img_w);
    let img_h = (ph * scale).clamp(28.0, max_img_h);

    let card_w = img_w.max(128.0) + pad * 2.0;
    let card_h = img_h + caption_h + pad * 2.0 + 4.0;
    let card_x = (right_limit - card_w).max(left_safe);
    let desired_y = row_rect.y + row_rect.h * 0.5 - card_h * 0.5;
    let card_y = desired_y.clamp(8.0, (usable_h - card_h - 8.0).max(8.0));
    Some(Rect::new(card_x, card_y, card_w, card_h))
}

#[allow(clippy::too_many_arguments)]
fn draw_hovered_inspector_page_thumbnail(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    thumb_cache: &mut Vec<((usize, u64), Pixmap)>,
    state: &RenderState<'_>,
    page_index: usize,
    row_rect: Rect,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    phys_w: u32,
    phys_h: u32,
) -> Option<DamageRect> {
    let page = state.doc.pages.get(page_index)?;
    let card_l = page_hover_thumbnail_rect(
        state.doc,
        page_index,
        row_rect,
        logical_w,
        logical_h,
        state.toolbar_folded,
        state.extras.show_left_rail,
        state.extras.right_panel_folded,
        state.extras.right_panel_width,
        state.extras.right_panel_popped_out,
        state.extras.right_panel_float_size,
    )?;
    let theme = state.theme;
    let card = scale_rect(card_l, sf);
    fill_rect(pixmap, card, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, card, theme.accent, 1.3 * sf, None);

    let pad = 6.0 * sf;
    let caption_h = 18.0 * sf;
    let avail_w = (card.w - pad * 2.0).max(16.0);
    let avail_h = (card.h - pad * 2.0 - caption_h - 4.0 * sf).max(16.0);
    let pw = page.total_width().max(1.0);
    let ph = page.total_height().max(1.0);
    let thumb_scale = (avail_w / pw).min(avail_h / ph);
    let tw = (pw * thumb_scale).round().max(1.0) as u32;
    let th = (ph * thumb_scale).round().max(1.0) as u32;

    // Cache key for bounded 16-entry thumbnail LRU
    let mut kh = DefaultHasher::new();
    page_index.hash(&mut kh);
    tw.hash(&mut kh);
    th.hash(&mut kh);
    state.doc.revision.hash(&mut kh);
    state.doc.ink_revision.hash(&mut kh);
    state.doc.layer_visibility_hash().hash(&mut kh);
    state.extras.invert_paper.hash(&mut kh);
    if let Some((_, bytes, w, h)) = state.page_tiles.iter().find(|(i, _, _, _)| *i == page_index) {
        w.hash(&mut kh);
        h.hash(&mut kh);
        (bytes.as_ptr() as usize).hash(&mut kh);
    }
    hash_theme(&mut kh, theme);
    let tkey = (page_index, kh.finish());

    let idx = if let Some(pos) = thumb_cache.iter().position(|(k, _)| *k == tkey) {
        let last = thumb_cache.len() - 1;
        if pos != last {
            let e = thumb_cache.remove(pos);
            thumb_cache.push(e);
        }
        thumb_cache.len() - 1
    } else if let Some(mut pm) = Pixmap::new(tw, th) {
        let tp = page.total_rect();
        let proj = PageProjector {
            origin_px: Point::new(-tp.x * thumb_scale, -tp.y * thumb_scale),
            scale_px: thumb_scale,
            sf: (sf * 0.5).max(1.0),
        };
        let total_px = Rect::new(0.0, 0.0, tw as f32, th as f32);
        if page.is_dynamic_note {
            fill_rect(&mut pm, total_px, theme.surface);
            fill_rect(&mut pm, Rect::new(0.0, 0.0, 2.5 * sf, th as f32), theme.accent);
        } else {
            let bg = if state.extras.invert_paper {
                theme.paper_dark_bg()
            } else {
                [255, 255, 255, 255]
            };
            pm.fill(to_color(bg));
        }
        let guide_dark = state.extras.invert_paper || (page.is_dynamic_note && theme.is_dark());
        match page.kind {
            PageKind::BlankInserted { guide } => draw_page_guides(
                &mut pm,
                page,
                proj,
                guide,
                state.doc.guide_spacing_pt,
                guide_dark,
                None,
                None,
            ),
            PageKind::Original { .. } => {
                let pdf_rect = page.visible_pdf_rect();
                if page.margin_guide != PageGuide::Blank
                    && page.margins != crate::model::MarginExpansion::ZERO
                {
                    draw_page_guides(
                        &mut pm,
                        page,
                        proj,
                        page.margin_guide,
                        state.doc.guide_spacing_pt,
                        state.extras.invert_paper,
                        None,
                        Some(pdf_rect),
                    );
                }
                let pdf_px = proj.rect(pdf_rect);
                if let Some((_, bytes, bw, bh)) =
                    state.page_tiles.iter().find(|(i, _, _, _)| *i == page_index)
                {
                    let expected = (*bw as usize).saturating_mul(*bh as usize).saturating_mul(4);
                    if *bw > 0 && *bh > 0 && bytes.len() >= expected {
                        blit_pdf_tile_clipped_scaled(
                            &mut pm,
                            &bytes[..expected],
                            *bw,
                            *bh,
                            pdf_px,
                            page.crop_uv(),
                            (page.rotation_deg / 90 * 90) % 360,
                            state.extras.invert_paper,
                            theme,
                        );
                    }
                } else {
                    // Fallback subtle page placeholder lines if tile hasn't rendered yet
                    let line_col = if state.extras.invert_paper {
                        [72, 78, 90, 255]
                    } else {
                        [215, 220, 228, 255]
                    };
                    let mut ly = pdf_px.y + 8.0 * sf;
                    while ly < pdf_px.bottom() - 6.0 * sf {
                        fill_rect(
                            &mut pm,
                            Rect::new(pdf_px.x + 8.0 * sf, ly, (pdf_px.w - 16.0 * sf).max(4.0), 1.2 * sf),
                            line_col,
                        );
                        ly += 9.0 * sf;
                    }
                }
            }
        }
        let mut dummy_ov = Vec::new();
        draw_fields(&mut pm, font_atlas, page_index, page, proj, state, &mut dummy_ov, None);
        draw_page_ink_filtered(&mut pm, font_atlas, page, proj, false, false, state, None);

        // Replace stale entry for same page_index and enforce cap 16
        thumb_cache.retain(|(k, _)| k.0 != page_index);
        while thumb_cache.len() >= 16 {
            thumb_cache.remove(0);
        }
        thumb_cache.push((tkey, pm));
        thumb_cache.len() - 1
    } else {
        return None;
    };

    let dst_x = (card.x + (card.w - tw as f32) * 0.5).round() as i32;
    let dst_y = (card.y + pad + (avail_h - th as f32) * 0.5).round() as i32;
    blit_opaque_pixmap_clipped(pixmap, &thumb_cache[idx].1, dst_x, dst_y);
    stroke_rect(
        pixmap,
        Rect::new(dst_x as f32, dst_y as f32, tw as f32, th as f32),
        theme.border,
        0.9 * sf,
        None,
    );

    let tag = if page.is_dynamic_note {
        " [note]"
    } else if !page.crop.is_zero() {
        " [crop]"
    } else {
        ""
    };
    let cap = format!(
        "Page {}  {:.0}x{:.0} pt{}",
        page_index + 1,
        page.total_width().round(),
        page.total_height().round(),
        tag
    );
    let cpx = 8.5 * sf;
    let (casc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, cpx);
    let cw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &cap, cpx);
    let mut pm = pixmap.as_mut();
    draw_text_rgba(
        &mut pm,
        font_atlas,
        FontFamilyHint::Monospace,
        &cap,
        card.x + (card.w - cw) * 0.5,
        card.bottom() - pad - (caption_h - casc).max(0.0) * 0.35,
        cpx,
        theme.fg,
    );

    Some(rect_to_damage(card, 4.0 * sf, phys_w, phys_h))
}

/// Computes logical hit-rects for the empty-launch Welcome Launcher screen (`Open PDF` / `Create Note`).
pub fn welcome_launcher_hit_rects(
    logical_w: f32,
    logical_h: f32,
    launcher: &crate::app::LauncherState,
) -> (Rect, Vec<WelcomeHitRect>) {
    use crate::app::LauncherView;
    let panel_w = (logical_w - 64.0).clamp(440.0, 680.0);
    let panel_h = (logical_h - 64.0).clamp(340.0, 520.0);
    let panel = Rect::new(
        (logical_w - panel_w) * 0.5,
        (logical_h - panel_h) * 0.5,
        panel_w,
        panel_h,
    );
    let pad = 20.0_f32;
    let mut hits = Vec::with_capacity(32);

    // Top-right Quit button
    hits.push(WelcomeHitRect {
        rect: Rect::new(panel.right() - pad - 54.0, panel.y + pad, 54.0, 22.0),
        action: WelcomeHit::Quit,
    });

    match launcher.view {
        LauncherView::Home => {
            let cards_y = panel.y + 92.0;
            let gap = 16.0_f32;
            let cw = (panel_w - pad * 2.0 - gap) * 0.5;
            let ch = 158.0_f32;
            hits.push(WelcomeHitRect {
                rect: Rect::new(panel.x + pad, cards_y, cw, ch),
                action: WelcomeHit::OpenPdfCard,
            });
            hits.push(WelcomeHitRect {
                rect: Rect::new(panel.x + pad + cw + gap, cards_y, cw, ch),
                action: WelcomeHit::CreateNoteCard,
            });
            // Recent PDFs (up to 4 compact rows below the 2 cards)
            let mut ry = cards_y + ch + 34.0;
            for idx in 0..launcher.recent_pdfs.len().min(4) {
                if ry + 24.0 > panel.bottom() - 28.0 {
                    break;
                }
                hits.push(WelcomeHitRect {
                    rect: Rect::new(panel.x + pad, ry, panel_w - pad * 2.0, 24.0),
                    action: WelcomeHit::RecentPdf(idx),
                });
                ry += 28.0;
            }
        }
        LauncherView::OpenPdf => {
            hits.push(WelcomeHitRect {
                rect: Rect::new(panel.x + pad, panel.y + pad, 64.0, 22.0),
                action: WelcomeHit::BackHome,
            });
            let path_y = panel.y + 58.0;
            hits.push(WelcomeHitRect {
                rect: Rect::new(panel.right() - pad - 54.0, path_y, 54.0, 24.0),
                action: WelcomeHit::DirUp,
            });
            let list_y = path_y + 62.0;
            let list_h = (panel.bottom() - pad - list_y).max(60.0);
            let row_h = 25.0_f32;
            let gap = 3.0_f32;
            let max_rows = ((list_h / (row_h + gap)).floor() as usize).max(1);
            let filtered = launcher.filtered_entries();
            let mut cy = list_y;
            for (vis_idx, _) in filtered.iter().skip(launcher.scroll).take(max_rows).enumerate() {
                hits.push(WelcomeHitRect {
                    rect: Rect::new(panel.x + pad, cy, panel_w - pad * 2.0, row_h),
                    action: WelcomeHit::DirEntry(launcher.scroll + vis_idx),
                });
                cy += row_h + gap;
            }
        }
        LauncherView::CreateNote => {
            hits.push(WelcomeHitRect {
                rect: Rect::new(panel.x + pad, panel.y + pad, 64.0, 22.0),
                action: WelcomeHit::BackHome,
            });
            // 8 Paper Templates (4 cols x 2 rows)
            let tpl_y = panel.y + 74.0;
            let gap = 10.0_f32;
            let inner_w = panel_w - pad * 2.0;
            let tw = (inner_w - gap * 3.0) / 4.0;
            let th = 86.0_f32;
            for (idx, g) in PageGuide::ALL.into_iter().enumerate() {
                let r = idx / 4;
                let c = idx % 4;
                hits.push(WelcomeHitRect {
                    rect: Rect::new(
                        panel.x + pad + c as f32 * (tw + gap),
                        tpl_y + r as f32 * (th + gap),
                        tw,
                        th,
                    ),
                    action: WelcomeHit::NoteGuide(g),
                });
            }
            // 4 Page Sizes
            let sz_y = tpl_y + th * 2.0 + gap + 34.0;
            let sw = (inner_w - gap * 3.0) / 4.0;
            for (i, sz) in crate::storage::NotebookPageSize::ALL.into_iter().enumerate() {
                hits.push(WelcomeHitRect {
                    rect: Rect::new(panel.x + pad + i as f32 * (sw + gap), sz_y, sw, 26.0),
                    action: WelcomeHit::NoteSize(sz),
                });
            }
            // Bottom-right Create & Open button
            hits.push(WelcomeHitRect {
                rect: Rect::new(panel.right() - pad - 156.0, panel.bottom() - pad - 30.0, 156.0, 30.0),
                action: WelcomeHit::NoteCreateConfirm,
            });
        }
    }

    (panel, hits)
}

/// Draws a miniature schematic wireframe preview of any of the 8 `PageGuide` templates inside a card.
fn draw_guide_mini_preview(pixmap: &mut Pixmap, rect: Rect, guide: PageGuide, theme: &Theme, sf: f32) {
    fill_rect(pixmap, rect, [252, 252, 253, 255]);
    stroke_rect(pixmap, rect, theme.border, 0.9 * sf, None);
    let line_col = [160, 178, 202, 255];
    let accent_col = [110, 140, 180, 255];
    let step = (8.0 * sf).max(5.0);
    match guide {
        PageGuide::Blank => {}
        PageGuide::DotGrid => {
            let mut y = rect.y + step;
            while y < rect.bottom() - 2.0 * sf {
                let mut x = rect.x + step;
                while x < rect.right() - 2.0 * sf {
                    fill_rect(pixmap, Rect::new(x, y, 1.5 * sf, 1.5 * sf), accent_col);
                    x += step;
                }
                y += step;
            }
        }
        PageGuide::Ruled => {
            let mut y = rect.y + step;
            while y < rect.bottom() - 2.0 * sf {
                draw_sharp_line(
                    pixmap,
                    Point::new(rect.x + 3.0 * sf, y),
                    Point::new(rect.right() - 3.0 * sf, y),
                    line_col,
                    0.8 * sf,
                );
                y += step;
            }
        }
        PageGuide::Graph => {
            let mut x = rect.x + step;
            while x < rect.right() - 1.0 * sf {
                draw_sharp_line(pixmap, Point::new(x, rect.y), Point::new(x, rect.bottom()), line_col, 0.7 * sf);
                x += step;
            }
            let mut y = rect.y + step;
            while y < rect.bottom() - 1.0 * sf {
                draw_sharp_line(pixmap, Point::new(rect.x, y), Point::new(rect.right(), y), line_col, 0.7 * sf);
                y += step;
            }
        }
        PageGuide::Cornell => {
            let hy = rect.y + rect.h * 0.22;
            let sy = rect.bottom() - rect.h * 0.22;
            let cx = rect.x + rect.w * 0.30;
            draw_sharp_line(pixmap, Point::new(rect.x + 2.0 * sf, hy), Point::new(rect.right() - 2.0 * sf, hy), accent_col, 1.0 * sf);
            draw_sharp_line(pixmap, Point::new(rect.x + 2.0 * sf, sy), Point::new(rect.right() - 2.0 * sf, sy), accent_col, 1.0 * sf);
            draw_sharp_line(pixmap, Point::new(cx, hy), Point::new(cx, sy), accent_col, 1.0 * sf);
            let mut y = hy + step * 0.8;
            while y < sy - 2.0 * sf {
                draw_sharp_line(pixmap, Point::new(cx + 2.0 * sf, y), Point::new(rect.right() - 2.0 * sf, y), line_col, 0.7 * sf);
                y += step * 0.8;
            }
        }
        PageGuide::HexGrid => {
            let r = (5.5 * sf).max(4.0);
            let hw = r * 1.732;
            let dy = r * 1.5;
            let mut row = 0i32;
            let mut cy = rect.y + r;
            while cy < rect.bottom() - 2.0 * sf {
                let x_off = if row % 2 == 1 { hw * 0.5 } else { 0.0 };
                let mut cx = rect.x + hw * 0.6 + x_off;
                while cx < rect.right() - hw * 0.5 {
                    let pts = [
                        (cx, cy - r),
                        (cx + hw * 0.5, cy - r * 0.5),
                        (cx + hw * 0.5, cy + r * 0.5),
                        (cx, cy + r),
                        (cx - hw * 0.5, cy + r * 0.5),
                        (cx - hw * 0.5, cy - r * 0.5),
                    ];
                    stroke_sharp_poly(pixmap, &pts, true, line_col, 0.75 * sf);
                    cx += hw;
                }
                cy += dy;
                row += 1;
            }
        }
        PageGuide::Isometric => {
            let dx = (9.0 * sf).max(6.0);
            let mut x = rect.x + dx;
            while x < rect.right() - 1.0 * sf {
                draw_sharp_line(pixmap, Point::new(x, rect.y), Point::new(x, rect.bottom()), line_col, 0.65 * sf);
                x += dx;
            }
            let slope = 0.577_35_f32;
            let mut k = -3;
            while k <= 8 {
                let y0 = rect.y + k as f32 * dx * 0.8;
                let y1 = y0 + rect.w * slope;
                let x0 = rect.x;
                let x1 = rect.right();
                if y0.min(y1) < rect.bottom() && y0.max(y1) > rect.y {
                    draw_sharp_line(
                        pixmap,
                        Point::new(x0, y0.clamp(rect.y, rect.bottom())),
                        Point::new(x1, y1.clamp(rect.y, rect.bottom())),
                        line_col,
                        0.65 * sf,
                    );
                }
                let y2 = y0 - rect.w * slope;
                if y0.min(y2) < rect.bottom() && y0.max(y2) > rect.y {
                    draw_sharp_line(
                        pixmap,
                        Point::new(x0, y0.clamp(rect.y, rect.bottom())),
                        Point::new(x1, y2.clamp(rect.y, rect.bottom())),
                        line_col,
                        0.65 * sf,
                    );
                }
                k += 1;
            }
        }
        PageGuide::Millimeter => {
            let fine = (3.5 * sf).max(2.5);
            let mut ix = 1;
            while rect.x + ix as f32 * fine < rect.right() - 1.0 * sf {
                let x = rect.x + ix as f32 * fine;
                let col = if ix % 5 == 0 { [130, 175, 152, 255] } else { [204, 224, 214, 255] };
                draw_sharp_line(pixmap, Point::new(x, rect.y), Point::new(x, rect.bottom()), col, 0.7 * sf);
                ix += 1;
            }
            let mut iy = 1;
            while rect.y + iy as f32 * fine < rect.bottom() - 1.0 * sf {
                let y = rect.y + iy as f32 * fine;
                let col = if iy % 5 == 0 { [130, 175, 152, 255] } else { [204, 224, 214, 255] };
                draw_sharp_line(pixmap, Point::new(rect.x, y), Point::new(rect.right(), y), col, 0.7 * sf);
                iy += 1;
            }
        }
    }
}

impl TinySkiaCanvas {
    /// Renders the full-window GTK-themed empty-launch Welcome Launcher ("Open PDF" / "Create Note")
    /// directly into the Wayland Argb8888 BGRA buffer.
    #[allow(clippy::too_many_arguments)]
    pub fn render_welcome_frame(
        &mut self,
        buf: &mut [u8],
        phys_w: u32,
        phys_h: u32,
        scale_factor: f32,
        launcher: &crate::app::LauncherState,
        hover_screen_pos: Option<Point>,
        theme: &Theme,
    ) -> DamageRect {
        use crate::app::LauncherView;
        let needed = (phys_w as usize).saturating_mul(phys_h as usize).saturating_mul(4);
        if phys_w == 0 || phys_h == 0 || buf.len() < needed {
            return DamageRect::empty();
        }
        let sf = scale_factor.max(1.0);
        let logical_w = phys_w as f32 / sf;
        let logical_h = phys_h as f32 / sf;
        let Some(mut pm) = Pixmap::new(phys_w, phys_h) else {
            return DamageRect::empty();
        };
        pm.fill(to_color(theme.canvas_bg));

        let (panel_l, hits) = welcome_launcher_hit_rects(logical_w, logical_h, launcher);
        let panel = scale_rect(panel_l, sf);
        fill_rect(&mut pm, panel, with_alpha(theme.window_bg, 248));
        stroke_rect(&mut pm, panel, theme.border, 1.3 * sf, None);
        fill_rect(&mut pm, Rect::new(panel.x, panel.y, panel.w, 2.5 * sf), theme.accent);

        let font_atlas = &self.font_atlas;
        let pad = 20.0 * sf;
        let title_px = 18.0 * sf;
        let sub_px = 10.5 * sf;
        let lbl_px = 10.5 * sf;
        let (tasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, title_px);
        let (sasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, sub_px);
        let (lasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, lbl_px);

        match launcher.view {
            LauncherView::Home => {
                {
                    let mut pmut = pm.as_mut();
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        "COVALENCE",
                        panel.x + pad,
                        panel.y + pad + tasc,
                        title_px,
                        theme.accent,
                    );
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        "Native Wayland PDF Editor & STEM Notebook",
                        panel.x + pad,
                        panel.y + pad + tasc + 18.0 * sf,
                        sub_px,
                        theme.fg_muted,
                    );
                }
                if !launcher.recent_pdfs.is_empty() {
                    let rec_y = panel.y + (92.0 + 158.0 + 22.0) * sf;
                    let mut pmut = pm.as_mut();
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        "RECENT DOCUMENTS",
                        panel.x + pad,
                        rec_y,
                        9.0 * sf,
                        theme.fg_muted,
                    );
                }
            }
            LauncherView::OpenPdf => {
                let mut pmut = pm.as_mut();
                draw_text_rgba(
                    &mut pmut,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "OPEN PDF",
                    panel.x + pad + 76.0 * sf,
                    panel.y + pad + 4.0 * sf + lasc,
                    13.0 * sf,
                    theme.accent,
                );
                let dir_str = truncate_label_to_width(
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &launcher.current_dir.to_string_lossy(),
                    sub_px,
                    panel.w - pad * 2.0 - 66.0 * sf,
                );
                let path_box = Rect::new(
                    panel.x + pad,
                    panel.y + 58.0 * sf,
                    panel.w - pad * 2.0 - 60.0 * sf,
                    24.0 * sf,
                );
                drop(pmut);
                fill_rect(&mut pm, path_box, theme.surface);
                stroke_rect(&mut pm, path_box, theme.border, 1.0 * sf, None);
                let filter_box = Rect::new(
                    panel.x + pad,
                    panel.y + 88.0 * sf,
                    panel.w - pad * 2.0,
                    24.0 * sf,
                );
                fill_rect(&mut pm, filter_box, theme.surface);
                stroke_rect(&mut pm, filter_box, theme.accent, 1.0 * sf, None);
                let filter_txt = if launcher.search_query.is_empty() {
                    "Filter PDFs / folders (type to search)...".to_string()
                } else {
                    format!("Filter: {}|", launcher.search_query)
                };
                let mut pmut = pm.as_mut();
                draw_text_rgba(
                    &mut pmut,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &dir_str,
                    path_box.x + 8.0 * sf,
                    path_box.y + (path_box.h + sasc) * 0.5 - sf,
                    sub_px,
                    theme.fg,
                );
                draw_text_rgba(
                    &mut pmut,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &filter_txt,
                    filter_box.x + 8.0 * sf,
                    filter_box.y + (filter_box.h + sasc) * 0.5 - sf,
                    sub_px,
                    if launcher.search_query.is_empty() {
                        theme.fg_muted
                    } else {
                        theme.fg
                    },
                );
            }
            LauncherView::CreateNote => {
                let mut pmut = pm.as_mut();
                draw_text_rgba(
                    &mut pmut,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "CREATE NOTEBOOK",
                    panel.x + pad + 76.0 * sf,
                    panel.y + pad + 4.0 * sf + lasc,
                    13.0 * sf,
                    theme.accent,
                );
                draw_text_rgba(
                    &mut pmut,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "PAPER TEMPLATE",
                    panel.x + pad,
                    panel.y + 64.0 * sf,
                    9.0 * sf,
                    theme.fg_muted,
                );
                draw_text_rgba(
                    &mut pmut,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "PAGE SIZE",
                    panel.x + pad,
                    panel.y + (74.0 + 86.0 * 2.0 + 10.0 + 24.0) * sf,
                    9.0 * sf,
                    theme.fg_muted,
                );
                let name_y = panel.bottom() - pad - 30.0 * sf;
                let name_box = Rect::new(
                    panel.x + pad,
                    name_y,
                    (panel.w - pad * 2.0 - 168.0 * sf).max(120.0 * sf),
                    30.0 * sf,
                );
                drop(pmut);
                fill_rect(&mut pm, name_box, theme.surface);
                stroke_rect(&mut pm, name_box, theme.border, 1.0 * sf, None);
                let name_disp = if launcher.note_name.is_empty() {
                    "Notebook title (auto-named if blank)...".to_string()
                } else {
                    format!("{}.pdf|", launcher.note_name)
                };
                let mut pmut = pm.as_mut();
                draw_text_rgba(
                    &mut pmut,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    &name_disp,
                    name_box.x + 8.0 * sf,
                    name_box.y + (name_box.h + sasc) * 0.5 - sf,
                    sub_px,
                    if launcher.note_name.is_empty() {
                        theme.fg_muted
                    } else {
                        theme.fg
                    },
                );
            }
        }

        // Render interactive buttons/cards
        let filtered_entries = launcher.filtered_entries();
        for hit in &hits {
            let br = scale_rect(hit.rect, sf);
            let hovered = hover_screen_pos.is_some_and(|cp| hit.rect.contains_point(cp));
            match hit.action {
                WelcomeHit::Quit | WelcomeHit::BackHome | WelcomeHit::DirUp => {
                    fill_rect(&mut pm, br, if hovered { with_alpha(theme.accent, 52) } else { theme.surface });
                    stroke_rect(&mut pm, br, if hovered { theme.accent } else { theme.border }, 1.0 * sf, None);
                    let txt = match hit.action {
                        WelcomeHit::Quit => "Quit",
                        WelcomeHit::BackHome => "< Back",
                        WelcomeHit::DirUp => ".. Up",
                        _ => "",
                    };
                    let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, txt, sub_px);
                    let mut pmut = pm.as_mut();
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        txt,
                        br.x + (br.w - tw) * 0.5,
                        br.y + (br.h + sasc) * 0.5 - sf,
                        sub_px,
                        if hovered { theme.accent } else { theme.fg },
                    );
                }
                WelcomeHit::OpenPdfCard | WelcomeHit::CreateNoteCard => {
                    let is_open = hit.action == WelcomeHit::OpenPdfCard;
                    fill_rect(
                        &mut pm,
                        br,
                        if hovered { with_alpha(theme.accent, 38) } else { theme.surface },
                    );
                    stroke_rect(
                        &mut pm,
                        br,
                        if hovered { theme.accent } else { theme.border },
                        if hovered { 1.6 * sf } else { 1.1 * sf },
                        None,
                    );
                    // Monochrome wireframe card icon
                    let cx = br.x + br.w * 0.5;
                    let cy = br.y + br.h * 0.36;
                    let ic = if hovered { theme.accent } else { theme.fg };
                    if is_open {
                        let pts = [
                            (cx - 20.0 * sf, cy - 14.0 * sf),
                            (cx - 5.0 * sf, cy - 14.0 * sf),
                            (cx, cy - 9.0 * sf),
                            (cx + 20.0 * sf, cy - 9.0 * sf),
                            (cx + 20.0 * sf, cy + 14.0 * sf),
                            (cx - 20.0 * sf, cy + 14.0 * sf),
                        ];
                        stroke_sharp_poly(&mut pm, &pts, true, ic, 1.6 * sf);
                    } else {
                        stroke_rect(
                            &mut pm,
                            Rect::new(cx - 16.0 * sf, cy - 18.0 * sf, 32.0 * sf, 36.0 * sf),
                            ic,
                            1.6 * sf,
                            None,
                        );
                        for k in 0..3 {
                            let ly = cy - 8.0 * sf + k as f32 * 8.0 * sf;
                            draw_sharp_line(
                                &mut pm,
                                Point::new(cx - 10.0 * sf, ly),
                                Point::new(cx + 10.0 * sf, ly),
                                ic,
                                1.1 * sf,
                            );
                        }
                    }
                    let heading = if is_open { "Open PDF" } else { "Create Note" };
                    let desc = if is_open {
                        "Browse files & recent PDFs"
                    } else {
                        "Blank, Cornell, Hex, Iso, mm"
                    };
                    let hw = measure_text_width(font_atlas, FontFamilyHint::Monospace, heading, 13.0 * sf);
                    let dw = measure_text_width(font_atlas, FontFamilyHint::Monospace, desc, 9.5 * sf);
                    let mut pmut = pm.as_mut();
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        heading,
                        br.x + (br.w - hw) * 0.5,
                        br.y + br.h * 0.68,
                        13.0 * sf,
                        if hovered { theme.accent } else { theme.fg },
                    );
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        desc,
                        br.x + (br.w - dw) * 0.5,
                        br.y + br.h * 0.83,
                        9.5 * sf,
                        theme.fg_muted,
                    );
                }
                WelcomeHit::RecentPdf(idx) => {
                    if let Some(path) = launcher.recent_pdfs.get(idx) {
                        fill_rect(
                            &mut pm,
                            br,
                            if hovered { with_alpha(theme.accent, 36) } else { theme.surface },
                        );
                        stroke_rect(&mut pm, br, if hovered { theme.accent } else { theme.border }, 0.8 * sf, None);
                        let label = truncate_label_to_width(
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &path.to_string_lossy(),
                            sub_px,
                            br.w - 16.0 * sf,
                        );
                        let mut pmut = pm.as_mut();
                        draw_text_rgba(
                            &mut pmut,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &label,
                            br.x + 8.0 * sf,
                            br.y + (br.h + sasc) * 0.5 - sf,
                            sub_px,
                            if hovered { theme.accent } else { theme.fg },
                        );
                    }
                }
                WelcomeHit::DirEntry(idx) => {
                    if let Some(ent) = filtered_entries.get(idx) {
                        let sel = idx == launcher.selected;
                        fill_rect(
                            &mut pm,
                            br,
                            if hovered || sel {
                                with_alpha(theme.accent, 42)
                            } else {
                                theme.surface
                            },
                        );
                        stroke_rect(
                            &mut pm,
                            br,
                            if hovered || sel { theme.accent } else { theme.border },
                            0.8 * sf,
                            None,
                        );
                        let prefix = if ent.is_dir { "[DIR] " } else { "[PDF] " };
                        let full = format!("{prefix}{}", ent.name);
                        let label = truncate_label_to_width(
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &full,
                            sub_px,
                            br.w - 16.0 * sf,
                        );
                        let mut pmut = pm.as_mut();
                        draw_text_rgba(
                            &mut pmut,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &label,
                            br.x + 8.0 * sf,
                            br.y + (br.h + sasc) * 0.5 - sf,
                            sub_px,
                            if ent.is_dir { theme.accent } else { theme.fg },
                        );
                    }
                }
                WelcomeHit::NoteGuide(g) => {
                    let active = launcher.note_guide == g;
                    fill_rect(
                        &mut pm,
                        br,
                        if active {
                            with_alpha(theme.accent, 52)
                        } else if hovered {
                            with_alpha(theme.accent, 24)
                        } else {
                            theme.surface
                        },
                    );
                    stroke_rect(
                        &mut pm,
                        br,
                        if active || hovered { theme.accent } else { theme.border },
                        if active { 1.5 * sf } else { 0.9 * sf },
                        None,
                    );
                    let prev_r = Rect::new(
                        br.x + 8.0 * sf,
                        br.y + 6.0 * sf,
                        (br.w - 16.0 * sf).max(12.0),
                        (br.h - 28.0 * sf).max(16.0),
                    );
                    draw_guide_mini_preview(&mut pm, prev_r, g, theme, sf);
                    let lbl = g.label();
                    let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, 9.5 * sf);
                    let mut pmut = pm.as_mut();
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        lbl,
                        br.x + (br.w - lw) * 0.5,
                        br.bottom() - 6.0 * sf,
                        9.5 * sf,
                        if active { theme.accent } else { theme.fg },
                    );
                }
                WelcomeHit::NoteSize(sz) => {
                    let active = launcher.note_size == sz;
                    fill_rect(
                        &mut pm,
                        br,
                        if active {
                            theme.accent
                        } else if hovered {
                            with_alpha(theme.accent, 36)
                        } else {
                            theme.surface
                        },
                    );
                    stroke_rect(
                        &mut pm,
                        br,
                        if active || hovered { theme.accent } else { theme.border },
                        1.0 * sf,
                        None,
                    );
                    let lbl = sz.label();
                    let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, sub_px);
                    let mut pmut = pm.as_mut();
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        lbl,
                        br.x + (br.w - lw) * 0.5,
                        br.y + (br.h + sasc) * 0.5 - sf,
                        sub_px,
                        if active {
                            contrast_text(theme.accent)
                        } else {
                            theme.fg
                        },
                    );
                }
                WelcomeHit::NoteCreateConfirm => {
                    fill_rect(
                        &mut pm,
                        br,
                        if hovered { theme.accent } else { with_alpha(theme.accent, 225) },
                    );
                    stroke_rect(&mut pm, br, theme.accent, 1.2 * sf, None);
                    let lbl = "Create & Open";
                    let lw = measure_text_width(font_atlas, FontFamilyHint::Monospace, lbl, lbl_px);
                    let mut pmut = pm.as_mut();
                    draw_text_rgba(
                        &mut pmut,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        lbl,
                        br.x + (br.w - lw) * 0.5,
                        br.y + (br.h + lasc) * 0.5 - sf,
                        lbl_px,
                        contrast_text(theme.accent),
                    );
                }
            }
        }

        if let Some(err) = launcher.status_error.as_deref() {
            let mut pmut = pm.as_mut();
            draw_text_rgba(
                &mut pmut,
                font_atlas,
                FontFamilyHint::Monospace,
                err,
                panel.x + pad,
                panel.bottom() - 6.0 * sf,
                9.0 * sf,
                theme.error,
            );
        }

        rgba_to_bgra_slice(&mut buf[..needed], pm.data());
        DamageRect::full(phys_w, phys_h)
    }

    /// Renders full PDF Diff Mode (#18): crisp 0px top diff toolbar (between Left Rail and Right
    /// Inspector, never overlapping chrome or bottom statusline), paired Side-by-Side / Overlay /
    /// Text Diff viewports with clustered red/green change boxes and translucent word highlights.
    #[allow(clippy::too_many_arguments)]
    pub fn render_diff_frame(
        &mut self,
        buf: &mut [u8],
        phys_w: u32,
        phys_h: u32,
        state: &RenderState<'_>,
        diff_in: &DiffRenderInput<'_>,
    ) -> DamageRect {
        let needed = (phys_w as usize) * (phys_h as usize) * 4;
        if phys_w == 0 || phys_h == 0 || buf.len() < needed {
            return DamageRect::empty();
        }
        let sf = state.scale_factor.max(0.5);
        let logical_w = phys_w as f32 / sf;
        let logical_h = phys_h as f32 / sf;
        let theme = state.theme;

        let Some(mut pm) = Pixmap::new(phys_w, phys_h) else {
            return DamageRect::empty();
        };
        let bg_c = Color::from_rgba8(
            theme.canvas_bg[0],
            theme.canvas_bg[1],
            theme.canvas_bg[2],
            theme.canvas_bg[3],
        );
        pm.fill(bg_c);

        let left_r = if state.extras.use_docked_chrome && state.extras.show_left_rail {
            let (lp, _tab) = left_rail_panel_and_tab_rects(logical_w, logical_h, state.toolbar_folded);
            if state.toolbar_folded { 24.0 } else { lp.right() }
        } else {
            0.0
        };
        let right_l = if state.extras.use_docked_chrome && !state.extras.right_panel_popped_out {
            let (rp, _tab) = right_inspector_panel_and_tab_rects(
                logical_w,
                logical_h,
                state.extras.right_panel_folded,
                state.extras.right_panel_width,
                false,
                state.extras.right_panel_float_size,
            );
            if state.extras.right_panel_folded {
                logical_w - 24.0
            } else {
                rp.x
            }
        } else {
            logical_w
        };

        let (tb_rect, tb_hits) = diff_toolbar_hit_rects(logical_w, left_r, right_l);
        let content_top = tb_rect.bottom() + 8.0;
        let content_bot = (logical_h - STATUSLINE_HEIGHT - 8.0).max(content_top + 60.0);
        let content_x = left_r + 10.0;
        let content_w = (right_l - left_r - 20.0).max(160.0);
        let content_h = (content_bot - content_top).max(100.0);
        let font_atlas = &self.font_atlas;

        // Render diff pages inside [content_x..content_x+content_w, content_top..content_bot]
        if let Some(vd) = diff_in.visual_diff {
            let aspect = vd.height.max(1) as f32 / vd.width.max(1) as f32;
            match diff_in.view_mode {
                DiffViewMode::Overlay => {
                    let hdr_h = 20.0;
                    let avail_h = (content_h - hdr_h - 6.0).max(40.0);
                    let mut pw = (content_w * 0.92 * diff_in.zoom).min(content_w);
                    let mut ph = pw * aspect;
                    if ph > avail_h {
                        ph = avail_h;
                        pw = (ph / aspect).min(content_w);
                    }
                    let px = content_x + (content_w - pw) * 0.5 + diff_in.pan_x;
                    let py = content_top + hdr_h + 4.0 + (avail_h - ph) * 0.5 + diff_in.pan_y;
                    let card_l = Rect::new(px, py, pw, ph);
                    let card = scale_rect(card_l, sf);

                    // Overlay header strip
                    let hdr_l = Rect::new(px, py - hdr_h, pw, hdr_h);
                    let hdr = scale_rect(hdr_l, sf);
                    fill_rect(&mut pm, hdr, with_alpha(theme.surface, 235));
                    stroke_rect(&mut pm, hdr, theme.border, 0.85 * sf, None);
                    let title = format!(
                        "OVERLAY  p.{}/{}   Red: Removed ({})   Green: Added ({})",
                        diff_in.page_index + 1,
                        diff_in.page_count,
                        diff_in.left_name,
                        diff_in.right_name
                    );
                    let tpx = 9.0 * sf;
                    let (tasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, tpx);
                    let tlbl = truncate_text_to_width(
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &title,
                        tpx,
                        (hdr.w - 12.0 * sf).max(20.0),
                    );
                    {
                        let mut pmut = pm.as_mut();
                        draw_text_rgba(
                            &mut pmut,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            tlbl,
                            hdr.x + 6.0 * sf,
                            hdr.y + (hdr.h + tasc) * 0.5 - sf,
                            tpx,
                            theme.fg,
                        );
                    }

                    blit_rgba_scaled_into_pixmap(&mut pm, &vd.overlay_rgba, vd.width, vd.height, card);
                    stroke_rect(&mut pm, card, theme.border, 1.0 * sf, None);
                    draw_diff_change_boxes(&mut pm, card, &vd.change_boxes, sf, true, true);
                }
                DiffViewMode::SideBySide | DiffViewMode::TextDiff => {
                    let gap = 12.0;
                    let hdr_h = 20.0;
                    let pane_w = ((content_w - gap) * 0.5).max(80.0);
                    let avail_h = (content_h - hdr_h - 6.0).max(40.0);
                    let mut pw = pane_w * diff_in.zoom.min(1.5);
                    let mut ph = pw * aspect;
                    if ph > avail_h {
                        ph = avail_h;
                        pw = (ph / aspect).min(pane_w);
                    }
                    let total_pair_w = pw * 2.0 + gap;
                    let start_x = content_x + (content_w - total_pair_w) * 0.5 + diff_in.pan_x;
                    let start_y = content_top + hdr_h + 4.0 + (avail_h - ph) * 0.5 + diff_in.pan_y;

                    let left_card = scale_rect(Rect::new(start_x, start_y, pw, ph), sf);
                    let right_card = scale_rect(Rect::new(start_x + pw + gap, start_y, pw, ph), sf);

                    // Left & Right headers
                    for (is_right, card_l, name, badge_col) in [
                        (
                            false,
                            Rect::new(start_x, start_y - hdr_h, pw, hdr_h),
                            format!("A: {}  (p.{})", diff_in.left_name, diff_in.page_index + 1),
                            [220, 62, 68, 255],
                        ),
                        (
                            true,
                            Rect::new(start_x + pw + gap, start_y - hdr_h, pw, hdr_h),
                            format!("B: {}  (p.{})", diff_in.right_name, diff_in.page_index + 1),
                            [42, 184, 96, 255],
                        ),
                    ] {
                        let hr = scale_rect(card_l, sf);
                        fill_rect(&mut pm, hr, with_alpha(theme.surface, 235));
                        stroke_rect(&mut pm, hr, theme.border, 0.85 * sf, None);
                        fill_rect(&mut pm, Rect::new(hr.x, hr.y, 3.0 * sf, hr.h), badge_col);
                        let tpx = 9.0 * sf;
                        let (tasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, tpx);
                        let suffix = if diff_in.view_mode == DiffViewMode::TextDiff {
                            if let Some(td) = diff_in.text_diff {
                                if is_right {
                                    format!("  +{} words", td.added_words.len())
                                } else {
                                    format!("  -{} words", td.removed_words.len())
                                }
                            } else {
                                String::new()
                            }
                        } else {
                            String::new()
                        };
                        let full_lbl = format!("{name}{suffix}");
                        let lbl = truncate_text_to_width(
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &full_lbl,
                            tpx,
                            (hr.w - 14.0 * sf).max(20.0),
                        );
                        let mut pmut = pm.as_mut();
                        draw_text_rgba(
                            &mut pmut,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            lbl,
                            hr.x + 8.0 * sf,
                            hr.y + (hr.h + tasc) * 0.5 - sf,
                            tpx,
                            theme.fg,
                        );
                    }

                    blit_rgba_scaled_into_pixmap(&mut pm, &vd.left_rgba, vd.width, vd.height, left_card);
                    blit_rgba_scaled_into_pixmap(&mut pm, &vd.right_rgba, vd.width, vd.height, right_card);
                    stroke_rect(&mut pm, left_card, theme.border, 1.0 * sf, None);
                    stroke_rect(&mut pm, right_card, theme.border, 1.0 * sf, None);

                    if diff_in.view_mode == DiffViewMode::SideBySide {
                        draw_diff_change_boxes(&mut pm, left_card, &vd.change_boxes, sf, true, false);
                        draw_diff_change_boxes(&mut pm, right_card, &vd.change_boxes, sf, false, true);
                    } else if let Some(td) = diff_in.text_diff {
                        // Text Diff: translucent red highlights on Left removed words, green on Right added words!
                        let (lw_pt, lh_pt) = diff_in.left_page_size_pt;
                        let (rw_pt, rh_pt) = diff_in.right_page_size_pt;
                        for r in &td.removed_rects {
                            let sr = Rect::new(
                                left_card.x + (r.x / lw_pt.max(1.0)) * left_card.w,
                                left_card.y + (r.y / lh_pt.max(1.0)) * left_card.h,
                                (r.w / lw_pt.max(1.0)) * left_card.w,
                                (r.h / lh_pt.max(1.0)) * left_card.h,
                            );
                            fill_rect(&mut pm, sr, [224, 48, 56, 86]);
                            stroke_rect(&mut pm, sr, [224, 48, 56, 210], 1.0 * sf, None);
                        }
                        for r in &td.added_rects {
                            let sr = Rect::new(
                                right_card.x + (r.x / rw_pt.max(1.0)) * right_card.w,
                                right_card.y + (r.y / rh_pt.max(1.0)) * right_card.h,
                                (r.w / rw_pt.max(1.0)) * right_card.w,
                                (r.h / rh_pt.max(1.0)) * right_card.h,
                            );
                            fill_rect(&mut pm, sr, [34, 178, 86, 86]);
                            stroke_rect(&mut pm, sr, [34, 178, 86, 210], 1.0 * sf, None);
                        }
                    }
                }
            }
        }

        // Draw chrome rails & bottom statusline so Diff Mode matches the app's exact 0px look
        if state.extras.use_docked_chrome && state.extras.show_left_rail {
            draw_left_tool_rail_at(&mut pm, font_atlas, logical_w, logical_h, sf, state, 0.0, 0.0);
        }
        if state.extras.use_docked_chrome {
            draw_right_inspector_at(&mut pm, font_atlas, logical_w, logical_h, sf, state, 0.0, 0.0);
        }
        draw_statusline(&mut pm, font_atlas, logical_w, logical_h, sf, state);

        // Draw top Diff Toolbar cleanly between Left Rail and Right Inspector
        draw_diff_toolbar(
            &mut pm,
            font_atlas,
            tb_rect,
            &tb_hits,
            diff_in,
            state.hover_screen_pos,
            theme,
            sf,
        );

        rgba_to_bgra_slice(&mut buf[..needed], pm.data());
        DamageRect::full(phys_w, phys_h)
    }
}

// ============================================================================
// Phase 4 UI Hit-Rects & Renderers (#15 Quick Switcher, #18 Diff, #20 Sign Pad)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickSwitcherHit {
    TabFiles,
    TabFolderSearch,
    Close,
    Row(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuickSwitcherHitRect {
    pub rect: Rect,
    pub action: QuickSwitcherHit,
}

/// Computes `(modal_rect, hits)` for the centered 0px Quick Switcher / Cross-Document Search modal (#15).
pub fn quick_switcher_hit_rects(
    logical_w: f32,
    logical_h: f32,
    item_count: usize,
    scroll: usize,
    is_folder_search: bool,
) -> (Rect, Vec<QuickSwitcherHitRect>) {
    let mw = (logical_w - 80.0).clamp(380.0, 620.0);
    let mh = (logical_h - STATUSLINE_HEIGHT - 80.0).clamp(260.0, 420.0);
    let mx = ((logical_w - mw) * 0.5).max(8.0);
    let my = ((logical_h - STATUSLINE_HEIGHT - mh) * 0.42).max(16.0);
    let modal = Rect::new(mx, my, mw, mh);

    let mut hits = Vec::new();
    let pad = 12.0_f32;
    let tab_y = my + 10.0;
    let tab_h = 24.0;
    hits.push(QuickSwitcherHitRect {
        rect: Rect::new(mx + pad, tab_y, 78.0, tab_h),
        action: QuickSwitcherHit::TabFiles,
    });
    hits.push(QuickSwitcherHitRect {
        rect: Rect::new(mx + pad + 84.0, tab_y, 122.0, tab_h),
        action: QuickSwitcherHit::TabFolderSearch,
    });
    hits.push(QuickSwitcherHitRect {
        rect: Rect::new(mx + mw - pad - 24.0, tab_y, 24.0, tab_h),
        action: QuickSwitcherHit::Close,
    });

    let list_y = my + 78.0;
    let list_bot = my + mh - 28.0;
    let row_h = if is_folder_search { 40.0 } else { 28.0 };
    let gap = 3.0;
    let mut cy = list_y;
    for idx in scroll..item_count {
        if cy + row_h > list_bot {
            break;
        }
        hits.push(QuickSwitcherHitRect {
            rect: Rect::new(mx + pad, cy, mw - pad * 2.0, row_h),
            action: QuickSwitcherHit::Row(idx),
        });
        cy += row_h + gap;
    }

    (modal, hits)
}

fn draw_quick_switcher_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let theme = state.theme;
    let is_folder = state.extras.quick_switcher_tab == QuickSwitcherTab::FolderSearch;
    let filtered_files = if is_folder {
        Vec::new()
    } else {
        crate::app::recent::filter_quick_switcher_files(
            state.extras.quick_switcher_files,
            state.extras.quick_switcher_query,
        )
    };
    let item_count = if is_folder {
        state.extras.folder_search_hits.len()
    } else {
        filtered_files.len()
    };
    let (modal_l, hits) = quick_switcher_hit_rects(
        logical_w,
        logical_h,
        item_count,
        state.extras.quick_switcher_scroll,
        is_folder,
    );
    let modal = scale_rect(modal_l, sf);

    // Subtle modal scrim + sharp 0px modal surface
    fill_rect(
        pixmap,
        Rect::new(0.0, 0.0, logical_w * sf, (logical_h - STATUSLINE_HEIGHT) * sf),
        [0, 0, 0, 82],
    );
    fill_rect(pixmap, modal, with_alpha(theme.window_bg, 250));
    stroke_rect(pixmap, modal, theme.accent, 1.35 * sf, None);

    let px = 10.0 * sf;
    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, px);
    let mpx = 9.0 * sf;
    let (masc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, mpx);

    // Tabs & close button
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        let hovered = state
            .hover_screen_pos
            .is_some_and(|p| hit.rect.contains_point(p));
        match hit.action {
            QuickSwitcherHit::TabFiles | QuickSwitcherHit::TabFolderSearch => {
                let active = (hit.action == QuickSwitcherHit::TabFiles && !is_folder)
                    || (hit.action == QuickSwitcherHit::TabFolderSearch && is_folder);
                fill_rect(
                    pixmap,
                    br,
                    if active {
                        theme.accent
                    } else if hovered {
                        with_alpha(theme.accent, 38)
                    } else {
                        theme.surface
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if active { theme.accent } else { theme.border },
                    0.9 * sf,
                    None,
                );
                let lbl = if hit.action == QuickSwitcherHit::TabFiles {
                    "Files"
                } else {
                    "Search Folder"
                };
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    px,
                    if active {
                        contrast_text(theme.accent)
                    } else {
                        theme.fg
                    },
                );
            }
            QuickSwitcherHit::Close => {
                fill_rect(
                    pixmap,
                    br,
                    if hovered { theme.error } else { theme.surface },
                );
                stroke_rect(pixmap, br, theme.border, 0.85 * sf, None);
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let r = 3.5 * sf;
                let col = if hovered {
                    contrast_text(theme.error)
                } else {
                    theme.fg
                };
                draw_sharp_line(pixmap, Point::new(cx - r, cy - r), Point::new(cx + r, cy + r), col, 1.3 * sf);
                draw_sharp_line(pixmap, Point::new(cx + r, cy - r), Point::new(cx - r, cy + r), col, 1.3 * sf);
            }
            QuickSwitcherHit::Row(idx) => {
                let selected = idx == state.extras.quick_switcher_selected;
                fill_rect(
                    pixmap,
                    br,
                    if selected {
                        with_alpha(theme.accent, 52)
                    } else if hovered {
                        with_alpha(theme.accent, 26)
                    } else {
                        with_alpha(theme.surface, 175)
                    },
                );
                stroke_rect(
                    pixmap,
                    br,
                    if selected { theme.accent } else { with_alpha(theme.border, 130) },
                    if selected { 1.1 * sf } else { 0.75 * sf },
                    None,
                );
                if selected {
                    fill_rect(pixmap, Rect::new(br.x, br.y, 3.0 * sf, br.h), theme.accent);
                }
                if !is_folder {
                    if let Some(item) = filtered_files.get(idx) {
                        let right_badge = if item.is_open_tab {
                            "[OPEN]".to_string()
                        } else if item.page_count > 0 {
                            format!("{}p", item.page_count)
                        } else {
                            item.parent_hint.clone()
                        };
                        let rw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &right_badge, mpx);
                        let avail = (br.w - rw - 24.0 * sf).max(40.0 * sf);
                        let name = truncate_text_to_width(
                            font_atlas,
                            FontFamilyHint::Sans,
                            &item.file_name,
                            px,
                            avail,
                        );
                        let mut pm = pixmap.as_mut();
                        draw_text_rgba(
                            &mut pm,
                            font_atlas,
                            FontFamilyHint::Sans,
                            name,
                            br.x + 10.0 * sf,
                            br.y + (br.h + asc) * 0.5 - sf,
                            px,
                            if selected { theme.accent } else { theme.fg },
                        );
                        draw_text_rgba(
                            &mut pm,
                            font_atlas,
                            FontFamilyHint::Monospace,
                            &right_badge,
                            br.right() - rw - 8.0 * sf,
                            br.y + (br.h + masc) * 0.5 - sf,
                            mpx,
                            if item.is_open_tab { theme.accent } else { theme.fg_muted },
                        );
                    }
                } else if let Some(hit_item) = state.extras.folder_search_hits.get(idx) {
                    let hdr = format!("{}  p.{}", hit_item.file_name, hit_item.page_index + 1);
                    let hdr_t = truncate_text_to_width(
                        font_atlas,
                        FontFamilyHint::Monospace,
                        &hdr,
                        mpx,
                        (br.w - 18.0 * sf).max(40.0 * sf),
                    );
                    let snip_t = truncate_text_to_width(
                        font_atlas,
                        FontFamilyHint::Sans,
                        &hit_item.snippet,
                        9.2 * sf,
                        (br.w - 18.0 * sf).max(40.0 * sf),
                    );
                    let mut pm = pixmap.as_mut();
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Monospace,
                        hdr_t,
                        br.x + 10.0 * sf,
                        br.y + 14.0 * sf,
                        mpx,
                        theme.accent,
                    );
                    draw_text_rgba(
                        &mut pm,
                        font_atlas,
                        FontFamilyHint::Sans,
                        snip_t,
                        br.x + 10.0 * sf,
                        br.y + 31.0 * sf,
                        9.2 * sf,
                        theme.fg,
                    );
                }
            }
        }
    }

    // Search input box
    let inp_l = Rect::new(modal_l.x + 12.0, modal_l.y + 42.0, modal_l.w - 24.0, 26.0);
    let inp = scale_rect(inp_l, sf);
    fill_rect(pixmap, inp, theme.surface);
    stroke_rect(pixmap, inp, theme.accent, 1.0 * sf, None);

    let placeholder = if is_folder {
        "Search text across PDFs, notes & sidecars in folder..."
    } else {
        "Fuzzy filter recent & folder PDFs..."
    };
    let status_txt = if is_folder && state.extras.folder_search_in_progress {
        "Searching...".to_string()
    } else {
        format!("{item_count} results")
    };
    let st_w = measure_text_width(font_atlas, FontFamilyHint::Monospace, &status_txt, mpx);
    {
        let mut pm = pixmap.as_mut();
        if state.extras.quick_switcher_query.is_empty() {
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Sans,
                placeholder,
                inp.x + 8.0 * sf,
                inp.y + (inp.h + asc) * 0.5 - sf,
                px,
                theme.fg_muted,
            );
        } else {
            let q_disp = format!("{}|", state.extras.quick_switcher_query);
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Sans,
                &q_disp,
                inp.x + 8.0 * sf,
                inp.y + (inp.h + asc) * 0.5 - sf,
                px,
                theme.fg,
            );
        }
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            &status_txt,
            inp.right() - st_w - 8.0 * sf,
            inp.y + (inp.h + masc) * 0.5 - sf,
            mpx,
            theme.fg_muted,
        );
    }

    if item_count == 0 {
        let empty_msg = if is_folder && state.extras.folder_search_in_progress {
            "Scanning folder PDFs & sidecars..."
        } else if is_folder && state.extras.quick_switcher_query.trim().is_empty() {
            "Type a search term to grep across all PDFs in this folder"
        } else {
            "No matching documents found"
        };
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            empty_msg,
            modal.x + 18.0 * sf,
            modal.y + 104.0 * sf,
            px,
            theme.fg_muted,
        );
    }

    // Footer shortcut legend
    let footer = "Tab: Switch view   Up/Down: Select   Enter: Open   Esc: Close";
    let mut pm = pixmap.as_mut();
    draw_text_rgba(
        &mut pm,
        font_atlas,
        FontFamilyHint::Monospace,
        footer,
        modal.x + 12.0 * sf,
        modal.bottom() - 9.0 * sf,
        8.4 * sf,
        theme.fg_muted,
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffToolbarHit {
    ModeSideBySide,
    ModeOverlay,
    ModeTextDiff,
    PrevChange,
    NextChange,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiffToolbarHitRect {
    pub rect: Rect,
    pub action: DiffToolbarHit,
}

/// Rendering inputs for PDF Diff Mode (#18).
pub struct DiffRenderInput<'a> {
    pub view_mode: DiffViewMode,
    pub left_name: &'a str,
    pub right_name: &'a str,
    pub page_index: usize,
    pub page_count: usize,
    pub total_added: usize,
    pub total_removed: usize,
    pub changed_pos: (usize, usize),
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub left_page_size_pt: (f32, f32),
    pub right_page_size_pt: (f32, f32),
    pub visual_diff: Option<&'a VisualPageDiff>,
    pub text_diff: Option<&'a PageTextDiff>,
}

/// Computes `(toolbar_rect, hits)` for the top Diff Mode bar strictly inside `[left_rail_right, right_panel_left]`.
pub fn diff_toolbar_hit_rects(
    logical_w: f32,
    left_rail_right: f32,
    right_panel_left: f32,
) -> (Rect, Vec<DiffToolbarHitRect>) {
    let min_x = left_rail_right + 8.0;
    let max_x = (right_panel_left - 8.0).min(logical_w - 8.0);
    let avail_w = (max_x - min_x).max(320.0);
    let bar_w = avail_w.min(640.0);
    let bar_h = 30.0;
    let bx = min_x + (avail_w - bar_w) * 0.5;
    let by = 8.0;
    let panel = Rect::new(bx, by, bar_w, bar_h);

    let pad = 4.0;
    let gap = 4.0;
    let bh = bar_h - pad * 2.0;
    let mut cx = bx + pad;
    let mut hits = Vec::with_capacity(6);
    for (act, w) in [
        (DiffToolbarHit::ModeSideBySide, 84.0),
        (DiffToolbarHit::ModeOverlay, 60.0),
        (DiffToolbarHit::ModeTextDiff, 68.0),
    ] {
        hits.push(DiffToolbarHitRect {
            rect: Rect::new(cx, by + pad, w, bh),
            action: act,
        });
        cx += w + gap;
    }
    cx += 6.0;
    for (act, w) in [
        (DiffToolbarHit::PrevChange, 44.0),
        (DiffToolbarHit::NextChange, 44.0),
    ] {
        hits.push(DiffToolbarHitRect {
            rect: Rect::new(cx, by + pad, w, bh),
            action: act,
        });
        cx += w + gap;
    }
    let close_w = 50.0;
    hits.push(DiffToolbarHitRect {
        rect: Rect::new(panel.right() - pad - close_w, by + pad, close_w, bh),
        action: DiffToolbarHit::Close,
    });

    (panel, hits)
}

#[allow(clippy::too_many_arguments)]
fn draw_diff_toolbar(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    panel_l: Rect,
    hits: &[DiffToolbarHitRect],
    diff_in: &DiffRenderInput<'_>,
    hover_screen: Option<Point>,
    theme: &Theme,
    sf: f32,
) {
    let panel = scale_rect(panel_l, sf);
    fill_rect(pixmap, panel, with_alpha(theme.window_bg, 246));
    stroke_rect(pixmap, panel, theme.border, 1.0 * sf, None);

    let px = 9.0 * sf;
    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, px);
    let mpx = 8.8 * sf;
    let (masc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, mpx);

    let mut stats_left_x = panel.x + 8.0 * sf;
    let mut stats_right_x = panel.right() - 8.0 * sf;

    for hit in hits {
        let br = scale_rect(hit.rect, sf);
        let hovered = hover_screen.is_some_and(|p| hit.rect.contains_point(p));
        let active = matches!(
            (hit.action, diff_in.view_mode),
            (DiffToolbarHit::ModeSideBySide, DiffViewMode::SideBySide)
                | (DiffToolbarHit::ModeOverlay, DiffViewMode::Overlay)
                | (DiffToolbarHit::ModeTextDiff, DiffViewMode::TextDiff)
        );
        let is_close = hit.action == DiffToolbarHit::Close;
        fill_rect(
            pixmap,
            br,
            if active {
                theme.accent
            } else if hovered {
                if is_close { theme.error } else { with_alpha(theme.accent, 45) }
            } else {
                theme.surface
            },
        );
        stroke_rect(
            pixmap,
            br,
            if active { theme.accent } else { theme.border },
            0.85 * sf,
            None,
        );
        let lbl = match hit.action {
            DiffToolbarHit::ModeSideBySide => "Side-by-Side",
            DiffToolbarHit::ModeOverlay => "Overlay",
            DiffToolbarHit::ModeTextDiff => "Text Diff",
            DiffToolbarHit::PrevChange => "Prev",
            DiffToolbarHit::NextChange => "Next",
            DiffToolbarHit::Close => "Close",
        };
        let fg = if active {
            contrast_text(theme.accent)
        } else if is_close && hovered {
            contrast_text(theme.error)
        } else {
            theme.fg
        };
        let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            lbl,
            br.x + (br.w - tw) * 0.5,
            br.y + (br.h + asc) * 0.5 - sf,
            px,
            fg,
        );
        if hit.action == DiffToolbarHit::NextChange {
            stats_left_x = br.right() + 8.0 * sf;
        } else if hit.action == DiffToolbarHit::Close {
            stats_right_x = br.x - 8.0 * sf;
        }
    }

    let (pos, total_chg) = diff_in.changed_pos;
    let stats = format!(
        "+{} / -{}  {}/{} chg",
        diff_in.total_added, diff_in.total_removed, pos, total_chg
    );
    let avail = (stats_right_x - stats_left_x).max(20.0);
    let stats_t = truncate_text_to_width(font_atlas, FontFamilyHint::Monospace, &stats, mpx, avail);
    let stw = measure_text_width(font_atlas, FontFamilyHint::Monospace, &stats_t, mpx);
    let mut pm = pixmap.as_mut();
    draw_text_rgba(
        &mut pm,
        font_atlas,
        FontFamilyHint::Monospace,
        &stats_t,
        stats_left_x + ((avail - stw) * 0.5).max(0.0),
        panel.y + (panel.h + masc) * 0.5 - sf,
        mpx,
        theme.fg_muted,
    );
}

fn blit_rgba_scaled_into_pixmap(
    dst: &mut Pixmap,
    rgba: &[u8],
    sw: u32,
    sh: u32,
    dest_rect: Rect,
) {
    if sw == 0 || sh == 0 || rgba.len() < (sw as usize) * (sh as usize) * 4 {
        return;
    }
    let Some(mut src_pm) = Pixmap::new(sw, sh) else {
        return;
    };
    // Input is opaque RGBA8 (alpha=255), directly valid as premultiplied RGBA8
    src_pm.data_mut().copy_from_slice(&rgba[..(sw as usize) * (sh as usize) * 4]);
    let sx = dest_rect.w / sw as f32;
    let sy = dest_rect.h / sh as f32;
    let paint = PixmapPaint {
        opacity: 1.0,
        quality: FilterQuality::Bilinear,
        blend_mode: BlendMode::SourceOver,
    };
    let xf = Transform::from_scale(sx, sy).post_translate(dest_rect.x, dest_rect.y);
    dst.draw_pixmap(0, 0, src_pm.as_ref(), &paint, xf, None);
}

fn draw_diff_change_boxes(
    pixmap: &mut Pixmap,
    card: Rect,
    boxes: &[crate::engine::diff::DiffChangeBox],
    sf: f32,
    show_removed: bool,
    show_added: bool,
) {
    for b in boxes {
        let col = match b.kind {
            DiffChangeKind::Removed if show_removed => [224, 48, 56, 220],
            DiffChangeKind::Added if show_added => [32, 182, 88, 220],
            DiffChangeKind::Changed => [220, 120, 36, 220],
            _ => continue,
        };
        let r = Rect::new(
            card.x + b.u0 * card.w,
            card.y + b.v0 * card.h,
            ((b.u1 - b.u0) * card.w).max(6.0 * sf),
            ((b.v1 - b.v0) * card.h).max(6.0 * sf),
        );
        fill_rect(pixmap, r, with_alpha(col, 34));
        stroke_rect(pixmap, r, col, 1.3 * sf, None);
    }
}

/// Curated ink colors in the Signing Pad modal (Black, Classic Blue, Deep Navy).
pub const SIGNATURE_PAD_COLORS: [[u8; 4]; 3] = [
    [20, 22, 26, 255],
    [29, 78, 216, 255],
    [15, 41, 74, 255],
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignaturePadHit {
    Canvas,
    ColorChip(usize),
    Clear,
    NameInput,
    Save,
    PlaceTodayDate,
    Close,
    PlaceSaved(usize),
    DeleteSaved(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SignaturePadHitRect {
    pub rect: Rect,
    pub action: SignaturePadHit,
}

/// Computes `(modal_rect, pad_canvas_rect, hits)` for the centered 0px `SIGNATURES` modal (#20).
pub fn signature_pad_modal_hit_rects(
    logical_w: f32,
    logical_h: f32,
    saved_count: usize,
) -> (Rect, Rect, Vec<SignaturePadHitRect>) {
    let mw = (logical_w - 80.0).clamp(420.0, 540.0);
    let mh = (logical_h - STATUSLINE_HEIGHT - 60.0).clamp(360.0, 470.0);
    let mx = ((logical_w - mw) * 0.5).max(8.0);
    let my = ((logical_h - STATUSLINE_HEIGHT - mh) * 0.45).max(12.0);
    let modal = Rect::new(mx, my, mw, mh);

    let pad = 14.0;
    let canvas_rect = Rect::new(mx + pad, my + 38.0, mw - pad * 2.0, 150.0);
    let mut hits = Vec::new();
    hits.push(SignaturePadHitRect {
        rect: Rect::new(mx + mw - pad - 24.0, my + 8.0, 24.0, 22.0),
        action: SignaturePadHit::Close,
    });
    hits.push(SignaturePadHitRect {
        rect: canvas_rect,
        action: SignaturePadHit::Canvas,
    });

    // Row 1 below signing pad: Ink color chips + Clear + Name input
    let row1_y = canvas_rect.bottom() + 10.0;
    let row_h = 24.0;
    let mut cx = mx + pad;
    for i in 0..SIGNATURE_PAD_COLORS.len() {
        hits.push(SignaturePadHitRect {
            rect: Rect::new(cx, row1_y, 22.0, row_h),
            action: SignaturePadHit::ColorChip(i),
        });
        cx += 26.0;
    }
    cx += 4.0;
    hits.push(SignaturePadHitRect {
        rect: Rect::new(cx, row1_y, 52.0, row_h),
        action: SignaturePadHit::Clear,
    });
    cx += 58.0;
    let name_w = (mx + mw - pad - cx).max(90.0);
    hits.push(SignaturePadHitRect {
        rect: Rect::new(cx, row1_y, name_w, row_h),
        action: SignaturePadHit::NameInput,
    });

    // Row 2: [Save Signature] + [+ Today's Date]
    let row2_y = row1_y + row_h + 8.0;
    let save_w = 132.0;
    let date_w = 128.0;
    hits.push(SignaturePadHitRect {
        rect: Rect::new(mx + pad, row2_y, save_w, row_h),
        action: SignaturePadHit::Save,
    });
    hits.push(SignaturePadHitRect {
        rect: Rect::new(mx + pad + save_w + 8.0, row2_y, date_w, row_h),
        action: SignaturePadHit::PlaceTodayDate,
    });

    // Saved signatures gallery list with live vector previews
    let gal_y = row2_y + row_h + 24.0;
    let gal_bot = modal.bottom() - 12.0;
    let item_h = 46.0;
    let item_gap = 6.0;
    let mut gy = gal_y;
    for idx in 0..saved_count {
        if gy + item_h > gal_bot {
            break;
        }
        let del_w = 24.0;
        let place_w = 56.0;
        let del_x = mx + mw - pad - del_w;
        let place_x = del_x - 6.0 - place_w;
        hits.push(SignaturePadHitRect {
            rect: Rect::new(place_x, gy + (item_h - 24.0) * 0.5, place_w, 24.0),
            action: SignaturePadHit::PlaceSaved(idx),
        });
        hits.push(SignaturePadHitRect {
            rect: Rect::new(del_x, gy + (item_h - 24.0) * 0.5, del_w, 24.0),
            action: SignaturePadHit::DeleteSaved(idx),
        });
        gy += item_h + item_gap;
    }

    (modal, canvas_rect, hits)
}

fn draw_signature_pad_modal(
    pixmap: &mut Pixmap,
    font_atlas: &FontAtlas,
    logical_w: f32,
    logical_h: f32,
    sf: f32,
    state: &RenderState<'_>,
) {
    let theme = state.theme;
    let saved = state.extras.saved_signatures;
    let (modal_l, canvas_l, hits) =
        signature_pad_modal_hit_rects(logical_w, logical_h, saved.len());
    let modal = scale_rect(modal_l, sf);
    let canvas_r = scale_rect(canvas_l, sf);

    fill_rect(
        pixmap,
        Rect::new(0.0, 0.0, logical_w * sf, (logical_h - STATUSLINE_HEIGHT) * sf),
        [0, 0, 0, 88],
    );
    fill_rect(pixmap, modal, with_alpha(theme.window_bg, 252));
    stroke_rect(pixmap, modal, theme.accent, 1.35 * sf, None);

    let px = 9.8 * sf;
    let (asc, _, _) = font_atlas.line_metrics(FontFamilyHint::Sans, px);
    let hpx = 10.2 * sf;
    let (hasc, _, _) = font_atlas.line_metrics(FontFamilyHint::Monospace, hpx);

    // Header title
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "SIGNATURES",
            modal.x + 14.0 * sf,
            modal.y + 18.0 * sf + hasc * 0.35,
            hpx,
            theme.fg,
        );
    }

    // High-contrast crisp white signing pad canvas + baseline guide
    fill_rect(pixmap, canvas_r, [252, 253, 255, 255]);
    stroke_rect(pixmap, canvas_r, theme.border, 1.0 * sf, None);
    let base_y = canvas_r.y + canvas_r.h * 0.74;
    draw_sharp_line(
        pixmap,
        Point::new(canvas_r.x + 26.0 * sf, base_y),
        Point::new(canvas_r.right() - 18.0 * sf, base_y),
        [190, 198, 210, 255],
        1.0 * sf,
    );
    // Subtle `X` sign-here marker
    let xm = canvas_r.x + 16.0 * sf;
    let ym = base_y - 6.0 * sf;
    let xr = 4.0 * sf;
    draw_sharp_line(pixmap, Point::new(xm - xr, ym - xr), Point::new(xm + xr, ym + xr), [155, 165, 180, 255], 1.1 * sf);
    draw_sharp_line(pixmap, Point::new(xm + xr, ym - xr), Point::new(xm - xr, ym + xr), [155, 165, 180, 255], 1.1 * sf);

    if state.extras.signature_pad_strokes.is_empty()
        && state.extras.signature_pad_active_stroke.is_none()
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "Draw signature with stylus or mouse...",
            canvas_r.x + 30.0 * sf,
            base_y - 12.0 * sf,
            9.5 * sf,
            [140, 148, 162, 255],
        );
    }

    // Draw live strokes on the signing pad (coordinates stored in canvas-local logical pixels)
    let pad_proj = PageProjector {
        origin_px: Point::new(canvas_r.x, canvas_r.y),
        scale_px: sf,
        sf,
    };
    for s in state.extras.signature_pad_strokes {
        draw_pen_stroke(pixmap, s, pad_proj, 1.0, false, InkColorMode::Normal, theme);
    }
    if let Some(active) = state.extras.signature_pad_active_stroke {
        draw_pen_stroke(pixmap, active, pad_proj, 1.0, false, InkColorMode::Normal, theme);
    }

    // Controls
    for hit in &hits {
        let br = scale_rect(hit.rect, sf);
        let hovered = state
            .hover_screen_pos
            .is_some_and(|p| hit.rect.contains_point(p));
        match hit.action {
            SignaturePadHit::Canvas => {}
            SignaturePadHit::Close => {
                fill_rect(pixmap, br, if hovered { theme.error } else { theme.surface });
                stroke_rect(pixmap, br, theme.border, 0.85 * sf, None);
                let cx = br.x + br.w * 0.5;
                let cy = br.y + br.h * 0.5;
                let r = 3.5 * sf;
                let col = if hovered { contrast_text(theme.error) } else { theme.fg };
                draw_sharp_line(pixmap, Point::new(cx - r, cy - r), Point::new(cx + r, cy + r), col, 1.3 * sf);
                draw_sharp_line(pixmap, Point::new(cx + r, cy - r), Point::new(cx - r, cy + r), col, 1.3 * sf);
            }
            SignaturePadHit::ColorChip(idx) => {
                let col = SIGNATURE_PAD_COLORS[idx];
                let selected = state.extras.signature_pad_color == col;
                fill_rect(pixmap, br, col);
                stroke_rect(
                    pixmap,
                    br,
                    if selected { theme.accent } else { theme.border },
                    if selected { 2.0 * sf } else { 0.9 * sf },
                    None,
                );
            }
            SignaturePadHit::Clear => {
                fill_rect(pixmap, br, if hovered { with_alpha(theme.accent, 42) } else { theme.surface });
                stroke_rect(pixmap, br, theme.border, 0.85 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, "Clear", px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(&mut pm, font_atlas, FontFamilyHint::Sans, "Clear", br.x + (br.w - tw) * 0.5, br.y + (br.h + asc) * 0.5 - sf, px, theme.fg);
            }
            SignaturePadHit::NameInput => {
                fill_rect(pixmap, br, theme.surface);
                stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
                let empty = state.extras.signature_pad_name.is_empty();
                let txt = if empty { "Signature name..." } else { state.extras.signature_pad_name };
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    txt,
                    br.x + 7.0 * sf,
                    br.y + (br.h + asc) * 0.5 - sf,
                    px,
                    if empty { theme.fg_muted } else { theme.fg },
                );
            }
            SignaturePadHit::Save => {
                let enabled = !state.extras.signature_pad_strokes.is_empty();
                fill_rect(
                    pixmap,
                    br,
                    if enabled {
                        theme.accent
                    } else {
                        with_alpha(theme.surface, 160)
                    },
                );
                stroke_rect(pixmap, br, if enabled { theme.accent } else { theme.border }, 0.9 * sf, None);
                let lbl = "Save Signature";
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    px,
                    if enabled { contrast_text(theme.accent) } else { theme.fg_muted },
                );
            }
            SignaturePadHit::PlaceTodayDate => {
                fill_rect(pixmap, br, if hovered { with_alpha(theme.accent, 44) } else { theme.surface });
                stroke_rect(pixmap, br, theme.border, 0.9 * sf, None);
                let lbl = "+ Today's Date";
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, lbl, px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    lbl,
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    px,
                    theme.fg,
                );
            }
            SignaturePadHit::PlaceSaved(_) => {
                fill_rect(pixmap, br, if hovered { theme.accent } else { with_alpha(theme.accent, 42) });
                stroke_rect(pixmap, br, theme.accent, 0.9 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Sans, "Place", px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Sans,
                    "Place",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    px,
                    if hovered { contrast_text(theme.accent) } else { theme.accent },
                );
            }
            SignaturePadHit::DeleteSaved(_) => {
                fill_rect(pixmap, br, if hovered { theme.error } else { theme.surface });
                stroke_rect(pixmap, br, theme.border, 0.85 * sf, None);
                let tw = measure_text_width(font_atlas, FontFamilyHint::Monospace, "x", px);
                let mut pm = pixmap.as_mut();
                draw_text_rgba(
                    &mut pm,
                    font_atlas,
                    FontFamilyHint::Monospace,
                    "x",
                    br.x + (br.w - tw) * 0.5,
                    br.y + (br.h + asc) * 0.5 - sf,
                    px,
                    if hovered { contrast_text(theme.error) } else { theme.fg_muted },
                );
            }
        }
    }

    // Saved signatures gallery header + live vector preview cards
    let gal_hdr_y = (canvas_l.bottom() + 80.0) * sf;
    {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Monospace,
            "SAVED SIGNATURES",
            modal.x + 14.0 * sf,
            gal_hdr_y,
            8.6 * sf,
            theme.fg_muted,
        );
    }

    let gal_y = canvas_l.bottom() + 74.0 + 16.0;
    let gal_bot = modal_l.bottom() - 12.0;
    let item_h = 46.0;
    let item_gap = 6.0;
    let mut gy = gal_y;
    if saved.is_empty() {
        let mut pm = pixmap.as_mut();
        draw_text_rgba(
            &mut pm,
            font_atlas,
            FontFamilyHint::Sans,
            "No saved signatures yet — draw above and click Save Signature.",
            modal.x + 14.0 * sf,
            (gy + 16.0) * sf,
            9.2 * sf,
            theme.fg_muted,
        );
    } else {
        for sig in saved {
            if gy + item_h > gal_bot {
                break;
            }
            let row_l = Rect::new(modal_l.x + 14.0, gy, modal_l.w - 28.0 - 92.0, item_h);
            let row = scale_rect(row_l, sf);
            fill_rect(pixmap, row, with_alpha(theme.surface, 200));
            stroke_rect(pixmap, row, theme.border, 0.85 * sf, None);

            // Live vector preview thumbnail on left of card
            let thumb_r = Rect::new(row.x + 4.0 * sf, row.y + 4.0 * sf, 132.0 * sf, row.h - 8.0 * sf);
            fill_rect(pixmap, thumb_r, [250, 251, 254, 255]);
            stroke_rect(pixmap, thumb_r, with_alpha(theme.border, 150), 0.7 * sf, None);

            let sx = (thumb_r.w - 10.0 * sf) / sig.bounds_w.max(8.0);
            let sy = (thumb_r.h - 8.0 * sf) / sig.bounds_h.max(8.0);
            let sc = sx.min(sy).clamp(0.1, 4.0);
            let ox = thumb_r.x + (thumb_r.w - sig.bounds_w * sc) * 0.5;
            let oy = thumb_r.y + (thumb_r.h - sig.bounds_h * sc) * 0.5;
            let prev_proj = PageProjector {
                origin_px: Point::new(ox, oy),
                scale_px: sc,
                sf,
            };
            for s in &sig.strokes {
                draw_pen_stroke(pixmap, s, prev_proj, 1.0, false, InkColorMode::Normal, theme);
            }

            let name_avail = (row.right() - thumb_r.right() - 12.0 * sf).max(30.0 * sf);
            let lbl = truncate_text_to_width(font_atlas, FontFamilyHint::Sans, &sig.name, px, name_avail);
            let mut pm = pixmap.as_mut();
            draw_text_rgba(
                &mut pm,
                font_atlas,
                FontFamilyHint::Sans,
                lbl,
                thumb_r.right() + 8.0 * sf,
                row.y + (row.h + asc) * 0.5 - sf,
                px,
                theme.fg,
            );
            gy += item_h + item_gap;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FieldSource, FillableField, MarginExpansion, ProposedFill, StrokePoint};
    use std::path::PathBuf;

    fn sample_doc() -> Document {
        let mut page = PageState::new_original(0, 400.0, 500.0);
        page.margins = MarginExpansion {
            top: 20.0,
            right: 60.0,
            bottom: 20.0,
            left: 40.0,
        };

        let mut field = FillableField::new(
            0,
            Rect::new(40.0, 60.0, 180.0, 22.0),
            FieldType::SingleLineText,
            FieldSource::DetectedDigital,
        );
        field.value = "Accepted Value".to_string();
        let field_id = field.id.clone();

        let mut proposed_field = FillableField::new(
            0,
            Rect::new(40.0, 100.0, 180.0, 22.0),
            FieldType::SingleLineText,
            FieldSource::DetectedDigital,
        );
        proposed_field.label = Some("Name".to_string());
        let prop_field_id = proposed_field.id.clone();

        let mut chk = FillableField::new(
            0,
            Rect::new(40.0, 140.0, 16.0, 16.0),
            FieldType::Checkbox,
            FieldSource::DetectedDigital,
        );
        chk.checked = true;

        page.fields.push(field);
        page.fields.push(proposed_field);
        page.fields.push(chk);

        page.strokes.push(Stroke {
            id: 1,
            page_index: 0,
            tool: StrokeTool::Highlighter,
            style: StrokeStyle::Solid,
            color: [255, 240, 60, 110],
            base_width: 14.0,
            points: vec![
                StrokePoint::new(30.0, 70.0, 0.5, 0.0, 0.0),
                StrokePoint::new(210.0, 70.0, 0.5, 0.0, 0.0),
            ],
            layer_id: 0,
        });
        page.strokes.push(Stroke {
            id: 2,
            page_index: 0,
            tool: StrokeTool::Pen,
            style: StrokeStyle::Solid,
            color: [20, 20, 24, 255],
            base_width: 2.5,
            points: vec![
                StrokePoint::new(260.0, 100.0, 0.25, 0.0, 0.0),
                StrokePoint::new(310.0, 140.0, 0.9, 0.0, 0.0),
                StrokePoint::new(360.0, 120.0, 0.4, 0.0, 0.0),
            ],
            layer_id: 0,
        });

        page.shapes.push(Shape {
            id: "s1".to_string(),
            page_index: 0,
            kind: ShapeKind::Rectangle {
                rect: Rect::new(250.0, 180.0, 110.0, 48.0),
                label: Some("Node".to_string()),
                fill: Some([235, 244, 255, 255]),
                rounded: true,
            },
            stroke_color: [28, 113, 216, 255],
            stroke_width: 1.8,
            stroke_style: StrokeStyle::Solid,
            proposed: false,
            rationale: None,
            layer_id: 0,
        });
        page.shapes.push(Shape {
            id: "s2".to_string(),
            page_index: 0,
            kind: ShapeKind::CoordinateAxes {
                rect: Rect::new(250.0, 260.0, 120.0, 120.0),
                x_min: -5.0,
                x_max: 5.0,
                y_min: -5.0,
                y_max: 5.0,
                grid_step: 2.5,
                x_label: Some("x".to_string()),
                y_label: Some("y".to_string()),
            },
            stroke_color: [30, 30, 35, 255],
            stroke_width: 1.5,
            stroke_style: StrokeStyle::Solid,
            proposed: true,
            rationale: Some("Plot area".to_string()),
            layer_id: 0,
        });

        let _ = field_id;
        let mut doc = Document::new(
            PathBuf::from("test.pdf"),
            PathBuf::from(".covalence/test.orig.pdf"),
            PathBuf::from(".covalence/test.covalence"),
            vec![page],
            [0u8; 32],
        );
        doc.upsert_proposed_fill(ProposedFill {
            id: "prop_1".to_string(),
            field_id: prop_field_id,
            page_index: 0,
            value: "Proposed Answer".to_string(),
            checked: None,
            rationale: Some("From context".to_string()),
            agent: Some("test".to_string()),
        });
        doc
    }

    fn sample_multipage_doc() -> Document {
        let mut p0 = PageState::new_original(0, 400.0, 300.0);
        p0.margins = MarginExpansion {
            top: 10.0,
            right: 20.0,
            bottom: 10.0,
            left: 30.0,
        };
        let p1 = PageState::new_original(1, 400.0, 300.0);
        let p2 = PageState::new_blank(400.0, 300.0, PageGuide::DotGrid);
        Document::new(
            PathBuf::from("multi.pdf"),
            PathBuf::from(".covalence/multi.orig.pdf"),
            PathBuf::from(".covalence/multi.covalence"),
            vec![p0, p1, p2],
            [0u8; 32],
        )
    }

    fn base_state<'a>(doc: &'a Document, theme: &'a Theme) -> RenderState<'a> {
        RenderState {
            doc,
            page_index: 0,
            hover_page_index: 0,
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
            scale_factor: 1.0,
            page_tiles: &[],
            mode: RenderMode::Normal,
            focused_field: None,
            insert_cursor_char: 0,
            insert_selection: None,
            pen_tool: PenToolKind::Pen,
            pen_color: [0, 0, 0, 255],
            pen_width: 2.0,
            highlighter_color: [255, 255, 0, 120],
            highlighter_width: 12.0,
            eraser_radius: 10.0,
            pressure_gamma: 1.0,
            active_stroke: None,
            draft_shape: None,
            selection_rect: None,
            selected_strokes: &[],
            selected_shapes: &[],
            hover_pos: None,
            hover_screen_pos: None,
            hint_labels: &[],
            search_matches: &[],
            command_line: None,
            command_suggestions: &[],
            command_suggest_selected: 0,
            command_autofill: None,
            status_toast: None,
            scan_status: "",
            copen_open: false,
            copen_selected: 0,
            settings_open: false,
            settings_selected: 0,
            settings_rows: &[],
            help_open: false,
            help_scroll: 0,
            help_lines: &[],
            pinned_popover_field: None,
            text_selection_page: None,
            text_selection_rects: &[],
            ime_preedit: None,
            pan_grab_active: false,
            palette_colors: &PEN_PALETTE_COLORS,
            active_color_idx: 0,
            toolbar_folded: false,
            toolbar_cols: 3,
            toolbar_color_rows: 4,
            toolbar_y_offset: 0.0,
            color_picker_open: false,
            picker_hsv: (0.0, 0.0, 0.1),
            active_margin_drag: None,
            quick_actions_anchor: None,
            quick_actions: &[],
            min_font_size_pt: 7.0,
            force_default_font: false,
            theme,
            extras: RenderExtras::default(),
        }
    }

    #[test]
    fn viewport_coordinate_roundtrip() {
        let mut page = PageState::new_original(0, 595.0, 842.0);
        page.margins = MarginExpansion {
            top: 30.0,
            right: 120.0,
            bottom: 45.0,
            left: 80.0,
        };
        let vp = ViewportTransform::new(1280, 900, 1.35, -42.5, 19.25);
        for p in [
            Point::new(0.0, 0.0),
            Point::new(-80.0, -30.0),
            Point::new(297.5, 421.0),
            Point::new(650.0, 870.0),
        ] {
            let sp = page_to_screen(p, &page, vp);
            let back = screen_to_page(sp, &page, vp);
            assert!((p.x - back.x).abs() < 1e-3, "x mismatch: {p:?} vs {back:?}");
            assert!((p.y - back.y).abs() < 1e-3, "y mismatch: {p:?} vs {back:?}");
        }
    }

    #[test]
    fn multipage_continuous_layout_visible_pages_and_hits() {
        let doc = sample_multipage_doc();
        let p0_top = PAGE_TOP_PAD_PT;
        let p0_bot = p0_top + 320.0;
        let p1_top = p0_bot + PAGE_GAP_PT;
        let p2_top = p1_top + 300.0 + PAGE_GAP_PT;
        assert!((ViewportTransform::page_y_offset_pt(&doc, 0) - p0_top).abs() < 1e-3);
        assert!((ViewportTransform::page_y_offset_pt(&doc, 1) - p1_top).abs() < 1e-3);
        assert!((ViewportTransform::page_y_offset_pt(&doc, 2) - p2_top).abs() < 1e-3);
        assert!(
            (ViewportTransform::total_doc_height_pt(&doc)
                - (PAGE_TOP_PAD_PT * 2.0 + 320.0 + 300.0 + 300.0 + PAGE_GAP_PT * 2.0))
                .abs()
                < 1e-3
        );

        let vp = ViewportTransform::new(800, 600, 1.0, 0.0, 0.0);
        assert_eq!(vp.visible_pages(&doc), vec![0, 1]);
        assert_eq!(vp.closest_page_to_center(&doc), 0);

        // Roundtrip on page 0 and page 1
        let p0_pt = Point::new(50.0, 80.0);
        let p0_screen = vp.page_to_screen_in_doc(&doc, 0, p0_pt);
        let (hit_p0, back_p0) = vp.screen_to_page_hit(&doc, p0_screen).unwrap();
        assert_eq!(hit_p0, 0);
        assert!((back_p0.x - p0_pt.x).abs() < 1e-3);
        assert!((back_p0.y - p0_pt.y).abs() < 1e-3);

        // Gap between p0 and p1
        let (near0, _) = vp.screen_to_page_hit(&doc, Point::new(400.0, p0_bot + 6.0)).unwrap();
        let (near1, _) = vp.screen_to_page_hit(&doc, Point::new(400.0, p1_top - 6.0)).unwrap();
        assert_eq!(near0, 0);
        assert_eq!(near1, 1);

        // pan_y_for_page places target page at top of viewport
        let pan1 = vp.pan_y_for_page(&doc, 1);
        let vp1 = ViewportTransform::new(800, 600, 1.0, 0.0, pan1);
        assert!((vp1.page_total_screen_rect(&doc, 1).y - PAGE_TOP_PAD_PT).abs() < 1e-3);
        // p1 sits at PAGE_TOP_PAD_PT (24.0), p0 peeks slightly above, p2 starts below p1
        let vis1 = vp1.visible_pages(&doc);
        assert!(vis1.contains(&1) && vis1.contains(&2));
        assert_eq!(vp1.closest_page_to_center(&doc), 1);

        assert!((vp.pan_y_for_page(&doc, 0)).abs() < 1e-3);
    }

    #[test]
    fn renders_full_frame_with_pen_palette_and_copen_in_bgra() {
        let doc = sample_doc();
        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 800u32;
        let h = 640u32;
        let mut buf = vec![0u8; (w * h * 4) as usize];

        let mut state = base_state(&doc, &theme);
        state.mode = RenderMode::Pen;
        state.focused_field = Some(&doc.pages[0].fields[0].id);
        state.insert_cursor_char = 4;
        state.pen_color = [28, 113, 216, 255];
        state.pen_width = 2.5;
        state.highlighter_color = [255, 240, 60, 120];
        state.highlighter_width = 14.0;
        state.eraser_radius = 12.0;
        state.selection_rect = Some(Rect::new(240.0, 90.0, 130.0, 150.0));
        state.selected_strokes = &[2];
        let selected_shapes = ["s1".to_string()];
        state.selected_shapes = &selected_shapes;
        state.hover_pos = Some(Point::new(150.0, 200.0));
        let hints = [(doc.pages[0].fields[0].id.clone(), "a".to_string())];
        state.hint_labels = &hints;
        let matches = [Rect::new(40.0, 20.0, 80.0, 14.0)];
        state.search_matches = &matches;
        state.status_toast = Some("Saved");
        state.scan_status = "OCR idle";
        state.copen_open = true;

        let dmg = canvas.render_frame(&mut buf, w, h, &state);
        assert_eq!(dmg, DamageRect::full(w, h));

        // Verify background corner pixel is premultiplied BGRA of 50%-transparent theme.canvas_bg
        let pm = to_color(theme.canvas_bg).premultiply().to_color_u8();
        assert_eq!(buf[0], pm.blue());
        assert_eq!(buf[1], pm.green());
        assert_eq!(buf[2], pm.red());
        assert_eq!(buf[3], theme.canvas_bg[3]);
        assert_eq!(theme.canvas_bg[3], 128);

        // Verify center of page is white or painted (not canvas_bg)
        let center_idx = ((h as usize / 2) * w as usize + (w as usize / 2)) * 4;
        assert_ne!(&buf[center_idx..center_idx + 4], &[pm.blue(), pm.green(), pm.red(), pm.alpha()]);

        // Verify floating Pen palette hit rects are non-empty, stylus-friendly, and inside viewport
        let hits = palette_hit_rects(w, h);
        assert!(hits.len() >= 25);
        for btn in &hits {
            assert!(btn.rect.x >= 0.0 && btn.rect.right() <= w as f32);
            assert!(btn.rect.y >= 0.0 && btn.rect.bottom() <= h as f32);
            if !matches!(btn.action, PaletteHit::ResizeBottomHandle) {
                assert!(btn.rect.h >= 20.0);
            }
        }
    }

    #[test]
    fn hidpi_scale_factor_2_renders_full_physical_buffer() {
        let doc = sample_multipage_doc();
        let theme = Theme::light_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let phys_w = 1200u32;
        let phys_h = 900u32;
        let mut buf = vec![0u8; (phys_w * phys_h * 4) as usize];

        let mut state = base_state(&doc, &theme);
        state.scale_factor = 2.0;

        let dmg = canvas.render_frame(&mut buf, phys_w, phys_h, &state);
        assert_eq!(dmg, DamageRect::full(phys_w, phys_h));

        // Logical size is 600x450, so center of page 0 must be white at 2x physical scale
        let px = (phys_w / 2) as usize;
        let py = ((PAGE_TOP_PAD_PT + 160.0) * 2.0) as usize;
        let idx = (py * phys_w as usize + px) * 4;
        assert_eq!(&buf[idx..idx + 4], &[255, 255, 255, 255]);

        // Gap between page 0 and page 1 at 2x physical scale must not be white
        let gap_y = ((PAGE_TOP_PAD_PT + 320.0 + PAGE_GAP_PT * 0.5) * 2.0) as usize;
        let gidx = (gap_y * phys_w as usize + px) * 4;
        assert_ne!(&buf[gidx..gidx + 3], &[255, 255, 255]);
    }

    #[test]
    fn eraser_hover_cursor_renders_visible_ring_even_in_normal_mode() {
        let doc = sample_multipage_doc();
        let theme = Theme::light_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 600u32;
        let h = 500u32;
        let mut without_cursor = vec![0u8; (w * h * 4) as usize];
        let mut with_cursor = vec![0u8; (w * h * 4) as usize];

        let mut state = base_state(&doc, &theme);
        state.mode = RenderMode::Normal;
        state.pen_tool = PenToolKind::Eraser;
        state.eraser_radius = 20.0;
        canvas.render_frame(&mut without_cursor, w, h, &state);

        let hover_pt = Point::new(150.0, 120.0);
        state.hover_pos = Some(hover_pt);
        canvas.render_frame(&mut with_cursor, w, h, &state);

        assert_ne!(without_cursor, with_cursor);

        // Verify the exact circle border pixel (radius 20px to the right of hover center) changed
        let vp = ViewportTransform::new(w, h, 1.0, 0.0, 0.0);
        let sp = vp.page_to_screen_in_doc(&doc, 0, hover_pt);
        let rx = (sp.x + 20.0).round() as usize;
        let ry = sp.y.round() as usize;
        let idx = (ry * w as usize + rx) * 4;
        assert_ne!(&without_cursor[idx..idx + 3], &with_cursor[idx..idx + 3]);
    }

    #[test]
    fn settings_overlay_hit_rects_and_rendering() {
        let rows = vec![
            SettingsDisplayRow {
                label: "Theme".to_string(),
                value: "Dark".to_string(),
                hint: "Follows GTK CSS or override".to_string(),
            },
            SettingsDisplayRow {
                label: "Auto-expand".to_string(),
                value: "On".to_string(),
                hint: "Grow page margins when writing near edge".to_string(),
            },
            SettingsDisplayRow {
                label: "MCP Policy".to_string(),
                value: "Never".to_string(),
                hint: "Permission level for local AI agents".to_string(),
            },
        ];
        let lw = 960.0_f32;
        let lh = 720.0_f32;
        let hits = settings_hit_rects(lw, lh, rows.len());
        assert_eq!(hits.len(), rows.len() + 2);
        assert_eq!(hits[0].action, SettingsHitAction::Row(0));
        assert_eq!(hits[1].action, SettingsHitAction::Row(1));
        assert_eq!(hits[2].action, SettingsHitAction::Row(2));
        assert_eq!(hits[3].action, SettingsHitAction::Save);
        assert_eq!(hits[4].action, SettingsHitAction::Close);

        // Every rect must stay inside viewport and never overlap another hit rect
        for (i, a) in hits.iter().enumerate() {
            assert!(a.rect.x >= 0.0 && a.rect.right() <= lw);
            assert!(a.rect.y >= 0.0 && a.rect.bottom() <= lh - STATUSLINE_HEIGHT);
            for b in hits.iter().skip(i + 1) {
                assert!(
                    !a.rect.intersects(&b.rect),
                    "settings hit rects overlap: {a:?} vs {b:?}"
                );
            }
        }

        // Render with and without settings_open and confirm pixels change
        let doc = sample_doc();
        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 960u32;
        let h = 720u32;
        let mut closed_buf = vec![0u8; (w * h * 4) as usize];
        let mut open_buf = vec![0u8; (w * h * 4) as usize];

        let mut state = base_state(&doc, &theme);
        canvas.render_frame(&mut closed_buf, w, h, &state);
        state.settings_open = true;
        state.settings_selected = 1;
        state.settings_rows = &rows;
        canvas.render_frame(&mut open_buf, w, h, &state);

        assert_ne!(closed_buf, open_buf);
    }

    #[test]
    fn fast_path_cursor_and_active_stroke_damage_is_localized_and_fast() {
        let doc = sample_doc();
        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 800u32;
        let h = 640u32;
        let mut static_buf = vec![0u8; (w * h * 4) as usize];
        let mut buf1 = vec![0u8; (w * h * 4) as usize];
        let mut buf2 = vec![0u8; (w * h * 4) as usize];

        let mut state = base_state(&doc, &theme);
        state.mode = RenderMode::Pen;
        state.pen_tool = PenToolKind::Pen;

        // First render builds static base cache (full damage).
        let dmg0 = canvas.render_frame(&mut static_buf, w, h, &state);
        assert_eq!(dmg0, DamageRect::full(w, h));
        let cached_key = canvas.last_scene_key;

        // Active stroke + cursor move hits fast path with strictly localized damage.
        let active = Stroke {
            id: 99,
            page_index: 0,
            tool: StrokeTool::Pen,
            style: StrokeStyle::Solid,
            color: [224, 27, 36, 255],
            base_width: 3.0,
            points: vec![
                StrokePoint::new(80.0, 220.0, 0.7, 0.0, 0.0),
                StrokePoint::new(110.0, 235.0, 0.8, 0.0, 0.0),
            ],
            layer_id: 0,
        };
        state.active_stroke = Some(&active);
        state.hover_pos = Some(Point::new(110.0, 235.0));

        let t0 = std::time::Instant::now();
        let dmg1 = canvas.render_frame(&mut buf1, w, h, &state);
        let elapsed = t0.elapsed();
        assert_eq!(canvas.last_scene_key, cached_key);
        assert!(!dmg1.is_empty());
        assert!(
            (dmg1.w as u64) * (dmg1.h as u64) < (w as u64 * h as u64) / 4,
            "expected localized damage, got {dmg1:?}"
        );
        assert!(elapsed.as_millis() < 500, "fast path too slow: {elapsed:?}");
        assert_ne!(static_buf, buf1);

        // Moving cursor elsewhere with no active stroke restores old region cleanly.
        state.active_stroke = None;
        state.hover_pos = Some(Point::new(320.0, 320.0));
        let dmg2 = canvas.render_frame(&mut buf2, w, h, &state);
        assert_eq!(canvas.last_scene_key, cached_key);
        assert!(!dmg2.is_empty());
        assert!((dmg2.w as u64) * (dmg2.h as u64) < (w as u64 * h as u64) / 4);

        let vp = ViewportTransform::new(w, h, 1.0, 0.0, 0.0);
        let old_pt = vp.page_to_screen_in_doc(&doc, 0, Point::new(80.0, 220.0));
        let idx = ((old_pt.y.round() as usize) * w as usize + old_pt.x.round() as usize) * 4;
        assert_eq!(&buf2[idx..idx + 4], &static_buf[idx..idx + 4]);
    }

    #[test]
    fn cursor_renders_above_pen_palette() {
        let doc = sample_doc();
        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 800u32;
        let h = 640u32;
        let mut without_cursor = vec![0u8; (w * h * 4) as usize];
        let mut with_cursor = vec![0u8; (w * h * 4) as usize];

        let mut state = base_state(&doc, &theme);
        state.mode = RenderMode::Pen;
        let dmg0 = canvas.render_frame(&mut without_cursor, w, h, &state);
        assert_eq!(dmg0, DamageRect::full(w, h));
        let key0 = canvas.last_scene_key;

        let btns = palette_hit_rects(w, h);
        let target_btn = btns[1]; // Highlighter button
        let btn_center = target_btn.rect.center();
        state.hover_screen_pos = Some(btn_center);

        let dmg1 = canvas.render_frame(&mut with_cursor, w, h, &state);
        assert_eq!(canvas.last_scene_key, key0);
        assert!(!dmg1.is_empty());
        assert!((dmg1.w as u64) * (dmg1.h as u64) < (w as u64 * h as u64) / 8);
        assert_ne!(without_cursor, with_cursor);

        // Exact click tip pixel at btn_center must be painted by the UI pointer cursor.
        let idx = ((btn_center.y.round() as usize) * w as usize + btn_center.x.round() as usize) * 4;
        assert_ne!(&without_cursor[idx..idx + 3], &with_cursor[idx..idx + 3]);
    }

    #[test]
    fn overflowed_field_triggers_expanded_popover_and_polygon_renders() {
        let mut doc = sample_doc();
        let field_rect = Rect::new(20.0, 220.0, 80.0, 16.0);
        let mut narrow_field = FillableField::new(
            0,
            field_rect,
            FieldType::SingleLineText,
            FieldSource::Manual,
        );
        narrow_field.label = Some("Address".to_string());
        narrow_field.value =
            "1234567890 Very Long Overflowing Street Name Apartment 42B Metropolis".to_string();
        let fid = narrow_field.id.clone();
        doc.pages[0].fields.push(narrow_field);

        let theme = Theme::light_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 800u32;
        let h = 640u32;
        let mut without_poly = vec![0u8; (w * h * 4) as usize];
        let mut with_poly = vec![0u8; (w * h * 4) as usize];
        let mut with_popover_hover = vec![0u8; (w * h * 4) as usize];
        let mut with_popover_insert = vec![0u8; (w * h * 4) as usize];

        let state_no_poly = base_state(&doc, &theme);
        canvas.render_frame(&mut without_poly, w, h, &state_no_poly);
        assert!(
            canvas.overflowed_fields.iter().any(|(p, id)| *p == 0 && id == &fid),
            "expected narrow field to be recorded in overflowed_fields"
        );

        // Add filled closed triangle polygon and open polyline polygon
        doc.pages[0].shapes.push(Shape {
            id: "poly_tri".to_string(),
            page_index: 0,
            kind: ShapeKind::Polygon {
                points: vec![
                    Point::new(100.0, 320.0),
                    Point::new(160.0, 320.0),
                    Point::new(130.0, 270.0),
                ],
                closed: true,
                fill: Some([40, 180, 90, 255]),
            },
            stroke_color: [20, 90, 45, 255],
            stroke_width: 2.0,
            stroke_style: StrokeStyle::Solid,
            proposed: false,
            rationale: None,
            layer_id: 0,
        });
        doc.pages[0].shapes.push(Shape {
            id: "poly_open".to_string(),
            page_index: 0,
            kind: ShapeKind::Polygon {
                points: vec![
                    Point::new(170.0, 320.0),
                    Point::new(200.0, 290.0),
                    Point::new(230.0, 320.0),
                ],
                closed: false,
                fill: None,
            },
            stroke_color: [200, 40, 40, 255],
            stroke_width: 2.0,
            stroke_style: StrokeStyle::Solid,
            proposed: true,
            rationale: Some("Open guide".to_string()),
            layer_id: 0,
        });
        doc.bump_revision();

        let mut state = base_state(&doc, &theme);
        state.min_font_size_pt = 7.0;
        let dmg_full = canvas.render_frame(&mut with_poly, w, h, &state);
        assert_eq!(dmg_full, DamageRect::full(w, h));
        assert_ne!(without_poly, with_poly);

        // Confirm centroid of filled triangle renders the green fill [B=90, G=180, R=40]
        let vp = ViewportTransform::new(w, h, 1.0, 0.0, 0.0);
        let tri_center = vp.page_to_screen_in_doc(&doc, 0, Point::new(130.0, 305.0));
        let tidx =
            ((tri_center.y.round() as usize) * w as usize + tri_center.x.round() as usize) * 4;
        assert_eq!(&with_poly[tidx..tidx + 4], &[90, 180, 40, 255]);

        // Hovering the overflowed field triggers the Expanded Field Popover on the fast path
        let key_after_poly = canvas.last_scene_key;
        state.hover_pos = Some(field_rect.center());
        let dmg_pop = canvas.render_frame(&mut with_popover_hover, w, h, &state);
        assert_eq!(canvas.last_scene_key, key_after_poly);
        assert!(!dmg_pop.is_empty());
        assert!(dmg_pop.w >= 360, "popover should expand wider than narrow box: {dmg_pop:?}");
        assert_ne!(with_poly, with_popover_hover);

        // Focusing in Insert mode also shows the popover with live caret
        state.hover_pos = None;
        state.mode = RenderMode::Insert;
        state.focused_field = Some(&fid);
        state.insert_cursor_char = 12;
        canvas.render_frame(&mut with_popover_insert, w, h, &state);
        assert_ne!(with_poly, with_popover_insert);

        // Pinning an overflowed field keeps the popover visible even in Normal mode without hover
        let mut with_popover_pinned = vec![0u8; (w * h * 4) as usize];
        state.mode = RenderMode::Normal;
        state.focused_field = None;
        state.hover_pos = None;
        state.pinned_popover_field = Some((0, &fid));
        let dmg_pin = canvas.render_frame(&mut with_popover_pinned, w, h, &state);
        assert!(!dmg_pin.is_empty());
        assert_ne!(with_poly, with_popover_pinned);

        // Opening :help hides the pinned popover cleanly behind the modal
        let mut with_help_over_pin = vec![0u8; (w * h * 4) as usize];
        state.help_open = true;
        canvas.render_frame(&mut with_help_over_pin, w, h, &state);
        assert_ne!(with_popover_pinned, with_help_over_pin);
    }

    #[test]
    fn scaled_tile_cache_makes_scrolling_fast() {
        let doc = sample_multipage_doc();
        let theme = Theme::light_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 800u32;
        let h = 640u32;
        let mut buf = vec![0u8; (w * h * 4) as usize];

        // Create a synthetic opaque RGBA tile for page 0 at a non-1:1 resolution to exercise scaling.
        let tw = 800u32;
        let th = 600u32;
        let mut tile = vec![255u8; (tw * th * 4) as usize];
        for y in 0..th {
            for x in 0..tw {
                let off = ((y * tw + x) * 4) as usize;
                tile[off] = (x % 255) as u8;
                tile[off + 1] = (y % 255) as u8;
                tile[off + 2] = 200;
                tile[off + 3] = 255;
            }
        }
        let tiles = [(0usize, tile.as_slice(), tw, th)];

        let mut state = base_state(&doc, &theme);
        state.page_tiles = &tiles;
        state.zoom = 1.15;

        // First render populates scaled_tiles cache.
        canvas.render_frame(&mut buf, w, h, &state);
        assert_eq!(canvas.scaled_tiles.len(), 1);
        let first_ptr = canvas.scaled_tiles[0].1.data().as_ptr();

        // Subsequent scroll frames reuse the exact same pre-scaled Pixmap (no reallocation/resampling).
        let t0 = std::time::Instant::now();
        for step in 1..=10 {
            state.pan_y = -(step as f32) * 18.0;
            canvas.render_frame(&mut buf, w, h, &state);
        }
        let elapsed = t0.elapsed();
        assert_eq!(canvas.scaled_tiles.len(), 1);
        assert_eq!(canvas.scaled_tiles[0].1.data().as_ptr(), first_ptr);
        assert!(
            elapsed.as_millis() < 2000,
            "10 scrolled frames with cached scaled tile took too long: {elapsed:?}"
        );

        // Verify RGBA->BGRA swizzle matches expected channel order on a pixel inside page 0.
        let vp = ViewportTransform::new(w, h, state.zoom, state.pan_x, state.pan_y);
        let p_screen = vp.page_to_screen_in_doc(&doc, 0, Point::new(100.0, 100.0));
        let px = p_screen.x.round() as usize;
        let py = p_screen.y.round() as usize;
        let idx = (py * w as usize + px) * 4;
        assert_eq!(buf[idx], 200); // B
        assert_eq!(buf[idx + 3], 255); // A

        // Verify cache stays bounded to MAX_SCALED_TILES (6).
        for i in 0..10 {
            state.zoom = 0.8 + i as f32 * 0.1;
            canvas.render_frame(&mut buf, w, h, &state);
        }
        assert!(canvas.scaled_tiles.len() <= MAX_SCALED_TILES);
    }

    #[test]
    fn command_suggestions_and_help_modal_render_cleanly() {
        let doc = sample_doc();
        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 900u32;
        let h = 700u32;
        let mut baseline = vec![0u8; (w * h * 4) as usize];
        let mut with_cmd = vec![0u8; (w * h * 4) as usize];
        let mut with_help = vec![0u8; (w * h * 4) as usize];
        let mut with_help_scrolled = vec![0u8; (w * h * 4) as usize];

        let state_base = base_state(&doc, &theme);
        canvas.render_frame(&mut baseline, w, h, &state_base);

        // Command suggestion hit rects capped at 10 and placed cleanly above statusline.
        let suggestions: Vec<CommandSuggestion> = (0..14)
            .map(|i| CommandSuggestion {
                name: format!("cmd{i}"),
                usage: "[arg]".to_string(),
                description: format!("Run command number {i}"),
            })
            .collect();
        let hit_rects = command_suggest_hit_rects(w as f32, h as f32, suggestions.len());
        assert_eq!(hit_rects.len(), 10);
        for (i, hr) in hit_rects.iter().enumerate() {
            assert_eq!(hr.action, CommandSuggestHit::Item(i));
            assert!(hr.rect.x >= 0.0 && hr.rect.right() <= w as f32);
            assert!(hr.rect.y >= 0.0 && hr.rect.bottom() <= h as f32 - STATUSLINE_HEIGHT);
        }

        let mut cmd_state = base_state(&doc, &theme);
        cmd_state.mode = RenderMode::Command;
        cmd_state.command_line = Some("ex");
        cmd_state.command_autofill = Some("pand");
        cmd_state.command_suggestions = &suggestions;
        cmd_state.command_suggest_selected = 11;
        cmd_state.hover_screen_pos = Some(hit_rects[0].rect.center());
        canvas.render_frame(&mut with_cmd, w, h, &cmd_state);
        assert_ne!(baseline, with_cmd);

        // Help modal hit rect inside viewport and renders cleanly with scrolling.
        let close_rect = help_close_hit_rect(w as f32, h as f32);
        assert!(close_rect.x >= 0.0 && close_rect.right() <= w as f32);
        assert!(close_rect.y >= 0.0 && close_rect.bottom() <= h as f32 - STATUSLINE_HEIGHT);

        let mut help_lines = vec![HelpDisplayLine {
            is_heading: true,
            keys: "Navigation".to_string(),
            description: String::new(),
        }];
        for i in 0..40 {
            help_lines.push(HelpDisplayLine {
                is_heading: false,
                keys: format!("k{i}"),
                description: format!("Help action number {i}"),
            });
        }

        let mut help_state = base_state(&doc, &theme);
        help_state.help_open = true;
        help_state.help_scroll = 0;
        help_state.help_lines = &help_lines;
        help_state.hover_screen_pos = Some(close_rect.center());
        canvas.render_frame(&mut with_help, w, h, &help_state);
        assert_ne!(baseline, with_help);

        // Scrolling :help invalidates chrome_key and updates rendered output.
        let key_scroll0 = canvas.last_chrome_key;
        help_state.help_scroll = 10;
        canvas.render_frame(&mut with_help_scrolled, w, h, &help_state);
        assert_ne!(canvas.last_chrome_key, key_scroll0);
    }

    #[test]
    fn vertical_pen_palette_docked_left_middle_with_pan_tool() {
        let w = 1024u32;
        let h = 768u32;
        let layout = compute_pen_palette_layout_full(w, h, 3, 4, 0.0, false, 36);
        let hits = palette_hit_rects(w, h);
        // 1 move + 1 fold + 7 tools + 1 stamps + 6 shapes + 11 colors + 1 picker + 5 widths + 1 slider + 1 close + 1 right-resize + 1 bottom-resize = 37
        assert_eq!(hits.len(), 37);
        assert!((layout.panel.x - 10.0).abs() < 1e-3);
        assert!(layout.panel.w <= 150.0 && layout.panel.h <= 520.0);

        let usable_center_y = (h as f32 - STATUSLINE_HEIGHT) * 0.5;
        let panel_center_y = layout.panel.y + layout.panel.h * 0.5;
        assert!(
            (panel_center_y - usable_center_y).abs() < 2.0,
            "palette should be vertically centered: panel={panel_center_y}, usable={usable_center_y}"
        );

        let mut has_pan = false;
        let mut has_cursor = false;
        let mut has_triangle = false;
        let mut has_slider = false;
        let mut has_picker = false;
        let mut has_resize = false;
        let mut has_move = false;
        let mut has_resize_bottom = false;
        for (i, a) in hits.iter().enumerate() {
            assert!(a.rect.x >= 10.0 && a.rect.right() <= layout.panel.right() + 0.5);
            assert!(a.rect.y >= 0.0 && a.rect.bottom() <= h as f32 - STATUSLINE_HEIGHT);
            if !matches!(a.action, PaletteHit::ResizeBottomHandle) {
                assert!(a.rect.h >= 20.0);
            }
            match a.action {
                PaletteHit::Tool(PenToolKind::Pan) => has_pan = true,
                PaletteHit::Tool(PenToolKind::Cursor) => has_cursor = true,
                PaletteHit::Tool(PenToolKind::Shape(QuickShapeTool::Triangle)) => has_triangle = true,
                PaletteHit::WidthSlider => has_slider = true,
                PaletteHit::OpenColorPicker => has_picker = true,
                PaletteHit::ResizeHandle => has_resize = true,
                PaletteHit::MoveHandle => has_move = true,
                PaletteHit::ResizeBottomHandle => has_resize_bottom = true,
                _ => {}
            }
            for b in hits.iter().skip(i + 1) {
                assert!(
                    !a.rect.intersects(&b.rect),
                    "palette buttons overlap: {a:?} vs {b:?}"
                );
            }
        }
        assert!(
            has_pan
                && has_cursor
                && has_triangle
                && has_slider
                && has_picker
                && has_resize
                && has_move
                && has_resize_bottom
        );

        // Dragging wider to 9 columns reveals 35 swatches + picker button!
        let wide_hits = palette_hit_rects_ext(w, h, 9, false, 36);
        let wide_swatches = wide_hits
            .iter()
            .filter(|b| matches!(b.action, PaletteHit::ColorIndex(_)))
            .count();
        assert_eq!(wide_swatches, 35);

        // Dragging bottom edge taller to 10 rows at 3 cols reveals 29 swatches vertically!
        let tall_hits = palette_hit_rects_full(w, h, 3, 10, -40.0, false, 36);
        let tall_swatches = tall_hits
            .iter()
            .filter(|b| matches!(b.action, PaletteHit::ColorIndex(_)))
            .count();
        assert!(tall_swatches >= 20, "vertical resize must reveal more color rows, got {tall_swatches}");

        // Ensure Pen palette renders with all 12 monochrome outline icons + eyedropper + HSV color picker cleanly.
        let doc = sample_doc();
        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut state = base_state(&doc, &theme);
        state.mode = RenderMode::Pen;
        state.pen_tool = PenToolKind::Pan;
        state.color_picker_open = true;
        let dmg = canvas.render_frame(&mut buf, w, h, &state);
        assert_eq!(dmg, DamageRect::full(w, h));
    }

    #[test]
    fn localized_ink_erase_fast_path_updates_bgra_without_rebuilding_scene() {
        let mut doc = sample_doc();
        // Ensure dirty is already true so we specifically test the localized ink patch path.
        doc.dirty = true;
        let theme = Theme::light_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 800u32;
        let h = 640u32;
        let mut before = vec![0u8; (w * h * 4) as usize];
        let mut after = vec![0u8; (w * h * 4) as usize];

        let state = base_state(&doc, &theme);
        let dmg0 = canvas.render_frame(&mut before, w, h, &state);
        assert_eq!(dmg0, DamageRect::full(w, h));
        let scene_key0 = canvas.last_scene_key;
        let chrome_key0 = canvas.last_chrome_key;
        let scene_ptr0 = canvas.page_scene_pixmap.as_ref().unwrap().data().as_ptr();
        let ink_rev0 = canvas.last_ink_revision;

        // Erase part of the pen stroke at (310, 140) on page 0.
        let erased = doc.erase_at(0, Point::new(310.0, 140.0), 16.0);
        assert!(erased, "expected eraser to intersect pen stroke");
        assert_ne!(doc.ink_revision, ink_rev0);

        let state2 = base_state(&doc, &theme);
        let dmg1 = canvas.render_frame(&mut after, w, h, &state2);

        // Must preserve page_scene_pixmap untouched and return strictly localized damage.
        assert_eq!(canvas.last_scene_key, scene_key0);
        assert_eq!(canvas.last_chrome_key, chrome_key0);
        assert_eq!(
            canvas.page_scene_pixmap.as_ref().unwrap().data().as_ptr(),
            scene_ptr0
        );
        assert_eq!(canvas.last_ink_revision, doc.ink_revision);
        assert!(!dmg1.is_empty());
        assert!(
            (dmg1.w as u64) * (dmg1.h as u64) < (w as u64 * h as u64) / 2,
            "expected localized erase damage, got {dmg1:?}"
        );
        assert_ne!(before, after);
    }

    #[test]
    fn text_selection_ime_preedit_and_pan_grab_cursor_render_cleanly() {
        let mut doc = sample_doc();
        let mut ml = FillableField::new(
            0,
            Rect::new(40.0, 260.0, 180.0, 60.0),
            FieldType::MultiLineText,
            FieldSource::Manual,
        );
        ml.value = "Hello ".to_string();
        let ml_id = ml.id.clone();
        let sl_id = doc.pages[0].fields[0].id.clone();
        doc.pages[0].fields.push(ml);

        let theme = Theme::dark_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let w = 800u32;
        let h = 640u32;
        let mut base = vec![0u8; (w * h * 4) as usize];
        let mut with_sel = vec![0u8; (w * h * 4) as usize];
        let mut with_preedit_sl = vec![0u8; (w * h * 4) as usize];
        let mut with_preedit_ml = vec![0u8; (w * h * 4) as usize];
        let mut with_pan = vec![0u8; (w * h * 4) as usize];

        let state_base = base_state(&doc, &theme);
        canvas.render_frame(&mut base, w, h, &state_base);

        // Text selection highlight
        let sel_rects = [Rect::new(30.0, 20.0, 120.0, 14.0), Rect::new(30.0, 38.0, 90.0, 14.0)];
        let mut sel_state = base_state(&doc, &theme);
        sel_state.text_selection_page = Some(0);
        sel_state.text_selection_rects = &sel_rects;
        canvas.render_frame(&mut with_sel, w, h, &sel_state);
        assert_ne!(base, with_sel);

        // Live IME preedit in single-line field
        let mut sl_state = base_state(&doc, &theme);
        sl_state.mode = RenderMode::Insert;
        sl_state.focused_field = Some(&sl_id);
        sl_state.insert_cursor_char = 8;
        sl_state.ime_preedit = Some("nihao");
        canvas.render_frame(&mut with_preedit_sl, w, h, &sl_state);
        assert_ne!(base, with_preedit_sl);

        // Live IME preedit in multi-line field
        let mut ml_state = base_state(&doc, &theme);
        ml_state.mode = RenderMode::Insert;
        ml_state.focused_field = Some(&ml_id);
        ml_state.insert_cursor_char = 6;
        ml_state.ime_preedit = Some("zhongwen");
        canvas.render_frame(&mut with_preedit_ml, w, h, &ml_state);
        assert_ne!(base, with_preedit_ml);

        // Pan-grab 4-way cursor renders cleanly even in Normal mode
        let mut pan_state = base_state(&doc, &theme);
        pan_state.mode = RenderMode::Normal;
        pan_state.pan_grab_active = true;
        pan_state.hover_screen_pos = Some(Point::new(400.0, 300.0));
        let dmg_pan = canvas.render_frame(&mut with_pan, w, h, &pan_state);
        assert!(!dmg_pan.is_empty());
        assert_ne!(base, with_pan);
    }

    #[test]
    fn handles_undersized_buffer_without_panicking() {
        let doc = sample_doc();
        let theme = Theme::light_default();
        let mut canvas = TinySkiaCanvas::with_font_atlas(FontAtlas::empty_fallback());
        let mut tiny_buf = vec![0u8; 16];
        let state = base_state(&doc, &theme);
        assert!(canvas.render_frame(&mut tiny_buf, 100, 100, &state).is_empty());
    }
}
