use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{McpPolicy, PageGuide, SideCanvasConfig, PRESSURE_CURVE_LINEAR};

/// UI color scheme selection (`auto_gtk` reads GTK4/3 CSS with automatic dark/light fallback;
/// `dark` and `light` force the built-in default themes regardless of GTK).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    AutoGtk,
    Dark,
    Light,
}

impl ThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::AutoGtk => "Auto (GTK)",
            Self::Dark => "Default Dark",
            Self::Light => "Default Light",
        }
    }

    pub fn next_cycle(self) -> Self {
        match self {
            Self::AutoGtk => Self::Dark,
            Self::Dark => Self::Light,
            Self::Light => Self::AutoGtk,
        }
    }

    pub fn prev_cycle(self) -> Self {
        match self {
            Self::AutoGtk => Self::Light,
            Self::Dark => Self::AutoGtk,
            Self::Light => Self::Dark,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "gtk" | "auto_gtk" | "system" => Some(Self::AutoGtk),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

/// Remappable Wacom Intuos S ExpressKey actions (Spec §7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressKeyAction {
    Undo,
    Redo,
    ToggleEraser,
    PanCamera,
    ShapePicker,
    TogglePenMode,
    Highlighter,
    ZoomIn,
    ZoomOut,
    NextPage,
    PrevPage,
    SavePdf,
}

impl ExpressKeyAction {
    pub fn next_cycle(self) -> Self {
        match self {
            Self::Undo => Self::Redo,
            Self::Redo => Self::ToggleEraser,
            Self::ToggleEraser => Self::PanCamera,
            Self::PanCamera => Self::ShapePicker,
            Self::ShapePicker => Self::TogglePenMode,
            Self::TogglePenMode => Self::Highlighter,
            Self::Highlighter => Self::ZoomIn,
            Self::ZoomIn => Self::ZoomOut,
            Self::ZoomOut => Self::NextPage,
            Self::NextPage => Self::PrevPage,
            Self::PrevPage => Self::SavePdf,
            Self::SavePdf => Self::Undo,
        }
    }

    pub fn prev_cycle(self) -> Self {
        match self {
            Self::Undo => Self::SavePdf,
            Self::Redo => Self::Undo,
            Self::ToggleEraser => Self::Redo,
            Self::PanCamera => Self::ToggleEraser,
            Self::ShapePicker => Self::PanCamera,
            Self::TogglePenMode => Self::ShapePicker,
            Self::Highlighter => Self::TogglePenMode,
            Self::ZoomIn => Self::Highlighter,
            Self::ZoomOut => Self::ZoomIn,
            Self::NextPage => Self::ZoomOut,
            Self::PrevPage => Self::NextPage,
            Self::SavePdf => Self::PrevPage,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Undo => "Undo",
            Self::Redo => "Redo",
            Self::ToggleEraser => "Pen <-> Eraser",
            Self::PanCamera => "Pan / Camera",
            Self::ShapePicker => "Shape Picker",
            Self::TogglePenMode => "Normal <-> Pen",
            Self::Highlighter => "Highlighter",
            Self::ZoomIn => "Zoom In",
            Self::ZoomOut => "Zoom Out",
            Self::NextPage => "Next Page",
            Self::PrevPage => "Prev Page",
            Self::SavePdf => "Save PDF",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AskConfig {
    #[serde(default)]
    pub endpoint_url: String,
    #[serde(default = "default_ask_model")]
    pub model: String,
    #[serde(default = "default_ask_api_key_env")]
    pub api_key_env: String,
}

fn default_ask_model() -> String {
    "gpt-4o-mini".to_string()
}

fn default_ask_api_key_env() -> String {
    "OPENAI_API_KEY".to_string()
}

impl Default for AskConfig {
    fn default() -> Self {
        Self {
            endpoint_url: String::new(),
            model: default_ask_model(),
            api_key_env: default_ask_api_key_env(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    /// Optional fixed default font path or name.
    #[serde(default)]
    pub default_font: Option<String>,
    /// When true, ignores surrounding PDF font matching and always uses `default_font` (Spec §5).
    #[serde(default)]
    pub force_default_font: bool,
    /// Minimum font size (in pt) for auto-shrinking Fillable Field text before opening the expanded popover.
    #[serde(default = "default_min_font_size_pt")]
    pub min_font_size_pt: f32,
    /// Wayland canvas background opacity (`0.0` = fully transparent, `1.0` = opaque; default `0.5` like foot).
    #[serde(default = "default_background_alpha")]
    pub background_alpha: f32,
    /// Default column count for the resizable left Pen toolbar (`3..=9`, default `3`).
    #[serde(default = "default_toolbar_cols")]
    pub toolbar_default_cols: u8,
    /// Default background guide style applied when dragging out expanded page margins.
    #[serde(default = "default_margin_guide")]
    pub default_margin_guide: PageGuide,
    /// Spacing (in PDF points) between dots/grid/ruled lines in page guides (default 18.0 pt).
    #[serde(default = "default_guide_spacing_pt")]
    pub guide_spacing_pt: f32,
    /// Color theme mode (`auto_gtk`, `dark`, `light`).
    #[serde(default)]
    pub theme_mode: ThemeMode,
    /// Smart dark-reading mode: inverts white PDF paper to active dark theme surface (never exported).
    #[serde(default)]
    pub invert_paper: bool,
    /// Modal Vim keybindings mode (`false` = Casual Mode default; `true` = Vim modal navigation).
    #[serde(default)]
    pub vim_mode: bool,
    /// Show the clickable right-side command/action bar (default `true`, toggleable in `:settings`).
    #[serde(default = "default_show_right_bar")]
    pub show_right_bar: bool,
    /// Default spell & grammar checking language (`en`, `de`, `it`, `fr`, `es`, `pt`, `nl`, `pl`, `off`).
    #[serde(default = "default_language")]
    pub default_language: String,
    /// Local-only MCP policy: `never` (default), `this_document`, or `always` (Spec §9).
    #[serde(default)]
    pub mcp_policy: McpPolicy,
    /// Tesseract OCR languages (e.g. ["eng"]).
    #[serde(default = "default_ocr_languages")]
    pub ocr_languages: Vec<String>,
    /// Auto-expand white page margins when a user text box spans past page edge (Spec §8).
    #[serde(default)]
    pub auto_expand: bool,
    /// Side-canvas ("double page") margin configuration (Spec §8).
    #[serde(default)]
    pub side_canvas: SideCanvasConfig,
    /// Whether inserted blank-page guides are baked on PDF export (default false).
    #[serde(default)]
    pub export_guides: bool,
    /// Whether dark Invert-Paper mode is baked into exported shareable PDFs (default false).
    #[serde(default)]
    pub export_inverted: bool,
    /// Optional preferred native installed font family name for newly created text boxes.
    #[serde(default)]
    pub default_font_family: Option<String>,
    /// Default font size in points for newly created text boxes.
    #[serde(default = "default_text_font_size_pt")]
    pub default_font_size_pt: f32,
    /// Wacom Intuos S 4 ExpressKeys (defaults: Undo, Pen<->Eraser, ShapePicker, Normal<->Pen).
    #[serde(default = "default_express_keys")]
    pub express_keys: [ExpressKeyAction; 4],
    /// Pen color presets (RGBA).
    #[serde(
        default = "default_pen_colors",
        serialize_with = "serialize_pen_colors",
        skip_serializing_if = "is_default_pen_colors"
    )]
    pub pen_colors: Vec<[u8; 4]>,
    /// Pen width presets (pt).
    #[serde(default = "default_pen_widths")]
    pub pen_widths: Vec<f32>,
    /// Highlighter color presets (RGBA).
    #[serde(
        default = "default_highlighter_colors",
        serialize_with = "serialize_highlighter_colors",
        skip_serializing_if = "is_default_highlighter_colors"
    )]
    pub highlighter_colors: Vec<[u8; 4]>,
    /// Highlighter width presets (pt).
    #[serde(default = "default_highlighter_widths")]
    pub highlighter_widths: Vec<f32>,
    /// Partial/segment eraser radius presets (pt, width-only per Spec §7).
    #[serde(default = "default_eraser_radii")]
    pub eraser_radii: Vec<f32>,
    /// Pressure sensitivity gamma curve (1.0 = linear).
    #[serde(default = "default_pressure_gamma")]
    pub pressure_gamma: f32,
    /// Enable stylus/pen gestures: scratch-out to erase & hold-to-snap shapes (default `true`).
    #[serde(default = "default_stylus_gestures")]
    pub stylus_gestures: bool,
    /// Live Pen & Highlighter stroke stabilizer amount in `0.0..=1.0` (default `0.0`).
    #[serde(default)]
    pub pen_stabilizer: f32,
    /// Cubic Bézier stylus pressure curve control points `[x1, y1, x2, y2]` (default linear).
    #[serde(default = "default_pressure_curve")]
    pub pressure_curve: [f32; 4],
    /// Automatically restore previously open document tabs & viewport positions on relaunch.
    #[serde(default)]
    pub restore_session: bool,
    /// Smart size-aware multi-page spread layout (default `false` = single-column vertical scroll).
    #[serde(default)]
    pub smart_spread: bool,
    /// Optional `:ask` OpenAI-compatible HTTP endpoint configuration (Spec §9).
    #[serde(default)]
    pub ask: AskConfig,
}

/// Persisted open-tab entry for crash-safe session restore (`:mksession` / `restore_session`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionTab {
    pub pdf_path: PathBuf,
    #[serde(default)]
    pub page_index: usize,
    #[serde(default = "default_session_zoom")]
    pub zoom: f32,
    #[serde(default)]
    pub pan_x: f32,
    #[serde(default)]
    pub pan_y: f32,
}

fn default_session_zoom() -> f32 {
    1.0
}

/// Persisted multi-tab workspace session stored in `$XDG_STATE_HOME/covalence/session.toml`
/// (fallback `$XDG_CONFIG_HOME/covalence/session.toml`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(default)]
    pub active_tab: usize,
    #[serde(default)]
    pub tabs: Vec<SessionTab>,
}

impl SessionState {
    pub fn default_path() -> PathBuf {
        dirs::state_dir()
            .or_else(dirs::config_dir)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("covalence")
            .join("session.toml")
    }

    pub fn load_default() -> Option<Self> {
        Self::load_from(&Self::default_path())
    }

    pub fn load_from(path: &Path) -> Option<Self> {
        let content = fs::read_to_string(path).ok()?;
        let mut s: Self = toml::from_str(&content).ok()?;
        s.tabs.retain(|t| t.pdf_path.exists());
        if s.tabs.is_empty() {
            return None;
        }
        s.active_tab = s.active_tab.min(s.tabs.len() - 1);
        Some(s)
    }

    pub fn save_default(&self) -> Result<(), String> {
        self.save_to(&Self::default_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("failed to create session dir: {e}"))?;
        }
        let body = toml::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize session: {e}"))?;
        let tmp = path.with_extension("toml.tmp");
        fs::write(&tmp, body).map_err(|e| format!("failed to write session: {e}"))?;
        fs::rename(&tmp, path).map_err(|e| format!("failed to rename session: {e}"))?;
        Ok(())
    }
}

fn default_ocr_languages() -> Vec<String> {
    vec!["eng".to_string()]
}

fn default_text_font_size_pt() -> f32 {
    12.0
}

fn default_express_keys() -> [ExpressKeyAction; 4] {
    [
        ExpressKeyAction::Undo,
        ExpressKeyAction::ToggleEraser,
        ExpressKeyAction::ShapePicker,
        ExpressKeyAction::TogglePenMode,
    ]
}

const PALETTE_SLOTS: usize = 144;
const PEN_WHITE_PAD: [u8; 4] = [255, 255, 255, 255];
const HL_WHITE_PAD: [u8; 4] = [255, 255, 255, 110];

/// 50 curated annotation & PDF-appending ink swatches (first 9 map directly to Pen hotkeys 1..9).
/// Chosen for crisp legibility on both white paper and dark-inverted paper: ink neutrals, fountain
/// blues, editorial reds, botanical greens, warm earths, and muted study accents. Slots 51..144
/// remain blank white (`PEN_WHITE_PAD`) for the user to customize freely.
const CURATED_PEN_COLORS: [[u8; 4]; 50] = [
    // 1..9 — Core daily annotation inks (Pen hotkeys 1..9)
    [20, 22, 26, 255],    // 1. Deep Ink Black
    [29, 78, 216, 255],   // 2. Classic Fountain Blue
    [198, 40, 40, 255],   // 3. Editorial Correction Red
    [27, 127, 75, 255],   // 4. Study Forest Green
    [217, 95, 2, 255],    // 5. Warm Rust Orange
    [124, 58, 173, 255],  // 6. Deep Plum Purple
    [13, 126, 138, 255],  // 7. Deep Ocean Teal
    [161, 98, 7, 255],    // 8. Rich Ochre Gold
    [82, 90, 102, 255],   // 9. Graphite Gray
    // 10..17 — Neutrals, pencil tones & archival browns (notes, sketching, margin labels)
    [46, 52, 64, 255],    // 10. Polar Charcoal
    [113, 121, 134, 255], // 11. Cool Pencil Gray
    [156, 163, 175, 255], // 12. Silver Lead
    [92, 64, 51, 255],    // 13. Sepia Espresso
    [138, 90, 68, 255],   // 14. Chestnut Brown
    [176, 125, 86, 255],  // 15. Warm Sienna
    [107, 102, 91, 255],  // 16. Warm Taupe
    [236, 234, 228, 255], // 17. Chalk Off-White (for dark figures)
    // 18..25 — Academic blues & indigos (equations, derivations, references)
    [18, 43, 94, 255],    // 18. Midnight Navy
    [37, 99, 235, 255],   // 19. Ballpoint Blue
    [2, 119, 189, 255],   // 20. Cerulean Blue
    [56, 146, 212, 255],  // 21. Blueprint Sky
    [55, 48, 163, 255],   // 22. Deep Indigo
    [79, 70, 229, 255],   // 23. Royal Periwinkle
    [68, 108, 140, 255],  // 24. Steel Slate Blue
    [14, 154, 167, 255],  // 25. Cyan Ink
    // 26..33 — Reds, terracottas & berries (grading, warnings, key definitions)
    [136, 19, 55, 255],   // 26. Deep Bordeaux
    [185, 28, 28, 255],   // 27. Cardinal Red
    [225, 73, 62, 255],   // 28. Vermilion Coral
    [180, 68, 52, 255],   // 29. Terracotta Brick
    [190, 24, 93, 255],   // 30. Berry Crimson
    [219, 68, 128, 255],  // 31. Dusty Rose
    [147, 51, 134, 255],  // 32. Mulberry
    [159, 86, 114, 255],  // 33. Muted Mauve
    // 34..41 — Greens, olives & jades (theorems, verified steps, diagrams)
    [20, 83, 45, 255],    // 34. Deep Pine
    [21, 128, 61, 255],   // 35. Emerald Ink
    [46, 158, 92, 255],   // 36. Viridian Green
    [77, 124, 15, 255],   // 37. Moss Olive
    [107, 142, 35, 255],  // 38. Sage Olive
    [15, 118, 110, 255],  // 39. Spruce Teal
    [45, 138, 124, 255],  // 40. Jade Ink
    [96, 130, 110, 255],  // 41. Muted Eucalyptus
    // 42..50 — Ambers, violets & editorial accents (callouts, categories)
    [194, 65, 12, 255],   // 42. Burnt Orange
    [234, 120, 24, 255],  // 43. Marigold Amber
    [202, 138, 4, 255],   // 44. Mustard Gold
    [180, 148, 88, 255],  // 45. Antique Brass
    [88, 28, 135, 255],   // 46. Imperial Violet
    [139, 92, 206, 255],  // 47. Soft Amethyst
    [118, 108, 156, 255], // 48. Dusty Lavender
    [114, 148, 166, 255], // 49. Nordic Slate Cyan
    [196, 116, 110, 255], // 50. Editorial Rose Clay
];

/// 50 curated soft translucent highlighter tints (designed not to obscure underlying PDF text).
const CURATED_HL_COLORS: [[u8; 4]; 50] = [
    // Classic study highlighters (1..9)
    [255, 235, 92, 110],  // 1. Classic Lemon Yellow
    [134, 239, 172, 110], // 2. Mint Green
    [125, 211, 252, 110], // 3. Sky Blue
    [251, 182, 206, 110], // 4. Soft Pink
    [253, 186, 116, 110], // 5. Warm Peach
    [216, 180, 254, 110], // 6. Soft Lavender
    [94, 234, 212, 110],  // 7. Aqua Teal
    [252, 211, 77, 110],  // 8. Honey Amber
    [203, 213, 225, 110], // 9. Cool Mist Gray
    // Warm yellows, creams & golds (10..17)
    [254, 240, 138, 110], // 10. Buttercup
    [253, 224, 71, 110],  // 11. Sunflower
    [245, 208, 122, 110], // 12. Warm Sand
    [232, 213, 163, 110], // 13. Parchment Gold
    [254, 215, 170, 110], // 14. Apricot Cream
    [251, 146, 60, 105],  // 15. Tangerine Tint
    [235, 188, 142, 110], // 16. Soft Caramel
    [224, 204, 184, 110], // 17. Warm Linen
    // Soft greens & botanicals (18..25)
    [187, 247, 208, 110], // 18. Pale Mint
    [167, 243, 208, 110], // 19. Seafoam
    [190, 242, 100, 105], // 20. Spring Lime
    [217, 249, 157, 110], // 21. Pastel Pear
    [163, 217, 165, 110], // 22. Soft Sage
    [153, 213, 198, 110], // 23. Eucalyptus
    [134, 212, 196, 110], // 24. Pale Jade
    [186, 218, 181, 110], // 25. Pistachio
    // Blues, cyans & periwinkles (26..33)
    [186, 230, 253, 110], // 26. Ice Blue
    [165, 243, 252, 110], // 27. Pale Cyan
    [147, 197, 253, 110], // 28. Cornflower
    [165, 180, 252, 110], // 29. Periwinkle
    [156, 194, 219, 110], // 30. Dusty Steel Blue
    [148, 188, 204, 110], // 31. Nordic Mist
    [174, 214, 220, 110], // 32. Glacier Teal
    [191, 219, 254, 110], // 33. Powder Blue
    // Pinks, corals & roses (34..41)
    [254, 202, 202, 110], // 34. Blush Red
    [252, 165, 165, 110], // 35. Soft Coral
    [253, 164, 175, 110], // 36. Rose Quartz
    [249, 168, 212, 110], // 37. Blossom Pink
    [245, 194, 203, 110], // 38. Dusty Rose
    [240, 171, 252, 105], // 39. Orchid Mist
    [232, 180, 184, 110], // 40. Muted Clay Pink
    [254, 205, 211, 110], // 41. Sakura
    // Violets, lilacs & neutrals (42..50)
    [221, 214, 254, 110], // 42. Pale Lilac
    [196, 181, 253, 110], // 43. Wisteria
    [233, 213, 255, 110], // 44. Soft Violet
    [206, 190, 218, 110], // 45. Muted Mauve
    [196, 178, 138, 110], // 46. Editorial Gold
    [176, 190, 197, 110], // 47. Blue Gray
    [214, 211, 209, 110], // 48. Warm Stone
    [186, 194, 204, 110], // 49. Slate Mist
    [226, 232, 240, 110], // 50. Cloud Silver
];

fn is_default_palette(colors: &[[u8; 4]], curated: &[[u8; 4]], pad: [u8; 4]) -> bool {
    if colors.len() != PALETTE_SLOTS {
        return false;
    }
    colors[..curated.len()] == *curated && colors[curated.len()..].iter().all(|&c| c == pad)
}

fn is_default_pen_colors(colors: &Vec<[u8; 4]>) -> bool {
    is_default_palette(colors, &CURATED_PEN_COLORS, PEN_WHITE_PAD)
}

fn is_default_highlighter_colors(colors: &Vec<[u8; 4]>) -> bool {
    is_default_palette(colors, &CURATED_HL_COLORS, HL_WHITE_PAD)
}

fn serialize_trimmed_colors<S>(
    colors: &[[u8; 4]],
    min_len: usize,
    pad: [u8; 4],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let mut len = colors.len();
    while len > min_len && colors[len - 1] == pad {
        len -= 1;
    }
    colors[..len].serialize(serializer)
}

fn serialize_pen_colors<S>(colors: &Vec<[u8; 4]>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serialize_trimmed_colors(colors, CURATED_PEN_COLORS.len(), PEN_WHITE_PAD, serializer)
}

fn serialize_highlighter_colors<S>(colors: &Vec<[u8; 4]>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serialize_trimmed_colors(colors, CURATED_HL_COLORS.len(), HL_WHITE_PAD, serializer)
}

pub fn default_pen_colors() -> Vec<[u8; 4]> {
    // 36 curated user-customizable ink swatches + customizable white slots up to 144.
    let mut colors = Vec::with_capacity(PALETTE_SLOTS);
    colors.extend_from_slice(&CURATED_PEN_COLORS);
    colors.resize(PALETTE_SLOTS, PEN_WHITE_PAD);
    colors
}

fn default_pen_widths() -> Vec<f32> {
    vec![1.0, 1.8, 2.8, 4.5, 7.0]
}

pub fn default_highlighter_colors() -> Vec<[u8; 4]> {
    let mut colors = Vec::with_capacity(PALETTE_SLOTS);
    colors.extend_from_slice(&CURATED_HL_COLORS);
    colors.resize(PALETTE_SLOTS, HL_WHITE_PAD);
    colors
}

fn default_highlighter_widths() -> Vec<f32> {
    vec![8.0, 12.0, 16.0, 22.0, 30.0]
}

fn default_eraser_radii() -> Vec<f32> {
    vec![5.0, 9.0, 14.0, 22.0, 32.0]
}

fn default_pressure_gamma() -> f32 {
    0.85
}

fn default_stylus_gestures() -> bool {
    true
}

fn default_pressure_curve() -> [f32; 4] {
    PRESSURE_CURVE_LINEAR
}

fn default_min_font_size_pt() -> f32 {
    7.0
}

fn default_background_alpha() -> f32 {
    0.5
}

fn default_toolbar_cols() -> u8 {
    3
}

fn default_margin_guide() -> PageGuide {
    PageGuide::Blank
}

fn default_guide_spacing_pt() -> f32 {
    18.0
}

fn default_show_right_bar() -> bool {
    true
}

fn default_language() -> String {
    "en".to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            default_font: None,
            force_default_font: false,
            min_font_size_pt: default_min_font_size_pt(),
            background_alpha: default_background_alpha(),
            toolbar_default_cols: default_toolbar_cols(),
            default_margin_guide: default_margin_guide(),
            guide_spacing_pt: default_guide_spacing_pt(),
            theme_mode: ThemeMode::AutoGtk,
            invert_paper: false,
            vim_mode: false,
            show_right_bar: default_show_right_bar(),
            default_language: default_language(),
            mcp_policy: McpPolicy::Never,
            ocr_languages: default_ocr_languages(),
            auto_expand: false,
            side_canvas: SideCanvasConfig::default(),
            export_guides: false,
            export_inverted: false,
            default_font_family: None,
            default_font_size_pt: default_text_font_size_pt(),
            express_keys: default_express_keys(),
            pen_colors: default_pen_colors(),
            pen_widths: default_pen_widths(),
            highlighter_colors: default_highlighter_colors(),
            highlighter_widths: default_highlighter_widths(),
            eraser_radii: default_eraser_radii(),
            pressure_gamma: default_pressure_gamma(),
            stylus_gestures: default_stylus_gestures(),
            pen_stabilizer: 0.0,
            pressure_curve: default_pressure_curve(),
            restore_session: false,
            smart_spread: false,
            ask: AskConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("covalence")
    }

    pub fn default_config_path() -> PathBuf {
        Self::config_dir().join("config.toml")
    }

    /// Secondary writable overlay path used if `config.toml` itself resides on a read-only mount.
    pub fn user_override_path() -> PathBuf {
        Self::config_dir().join("user.toml")
    }

    /// Optional read-only Nix / Home-Manager seed defaults file (`defaults.toml`).
    pub fn nix_defaults_path() -> PathBuf {
        Self::config_dir().join("defaults.toml")
    }

    pub fn load_default() -> Self {
        let user_path = Self::user_override_path();
        if user_path.exists() {
            if let Ok(cfg) = Self::load_from(&user_path) {
                return cfg;
            }
        }
        let path = Self::default_config_path();
        if path.exists() {
            if let Ok(cfg) = Self::load_from(&path) {
                return cfg;
            }
        }
        let defaults_path = Self::nix_defaults_path();
        if defaults_path.exists() {
            if let Ok(cfg) = Self::load_from(&defaults_path) {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path).map_err(|e| format!("read config: {e}"))?;
        let mut cfg: Self = toml::from_str(&raw).map_err(|e| format!("parse config: {e}"))?;
        cfg.normalize();
        Ok(cfg)
    }

    /// Ensures user configs from earlier versions retain their custom colors while still
    /// exposing the full 36-color expandable Pen palette and valid toolbar bounds.
    pub fn normalize(&mut self) {
        self.toolbar_default_cols = self.toolbar_default_cols.clamp(3, 9);
        self.guide_spacing_pt = self.guide_spacing_pt.clamp(8.0, 48.0);
        self.pen_stabilizer = self.pen_stabilizer.clamp(0.0, 1.0);
        for c in &mut self.pressure_curve {
            *c = c.clamp(0.0, 1.0);
        }
        if self.default_language.trim().is_empty() {
            self.default_language = "en".to_string();
        }
        if self.pen_colors.len() < PALETTE_SLOTS {
            self.pen_colors.reserve(PALETTE_SLOTS - self.pen_colors.len());
            if self.pen_colors.len() < CURATED_PEN_COLORS.len() {
                let start = self.pen_colors.len();
                self.pen_colors
                    .extend_from_slice(&CURATED_PEN_COLORS[start..]);
            }
            if self.pen_colors.len() < PALETTE_SLOTS {
                self.pen_colors.resize(PALETTE_SLOTS, PEN_WHITE_PAD);
            }
        }
        if self.highlighter_colors.len() < PALETTE_SLOTS {
            self.highlighter_colors
                .reserve(PALETTE_SLOTS - self.highlighter_colors.len());
            if self.highlighter_colors.len() < CURATED_HL_COLORS.len() {
                let start = self.highlighter_colors.len();
                self.highlighter_colors
                    .extend_from_slice(&CURATED_HL_COLORS[start..]);
            }
            if self.highlighter_colors.len() < PALETTE_SLOTS {
                self.highlighter_colors.resize(PALETTE_SLOTS, HL_WHITE_PAD);
            }
        }
        // Upgrade legacy 3-preset width configs to the 5-preset default scale
        if self.pen_widths.len() < 5 {
            self.pen_widths = default_pen_widths();
        }
        if self.highlighter_widths.len() < 5 {
            self.highlighter_widths = default_highlighter_widths();
        }
        if self.eraser_radii.len() < 5 {
            self.eraser_radii = default_eraser_radii();
        }
    }

    /// Resets custom pen & highlighter color palettes back to factory defaults.
    pub fn reset_colors(&mut self) {
        self.pen_colors = default_pen_colors();
        self.highlighter_colors = default_highlighter_colors();
    }

    /// Saves user preferences to a guaranteed-writable path.
    /// If `~/.config/covalence/config.toml` is a read-only symlink (e.g., legacy Nix Home Manager),
    /// atomically replaces the symlink with a real writable regular file (or falls back to `user.toml`).
    pub fn save_default(&self) -> Result<PathBuf, String> {
        let path = Self::default_config_path();
        if self.save_to(&path).is_ok() {
            // Remove any stale fallback overlay so `config.toml` stays the single source of truth
            let _ = fs::remove_file(Self::user_override_path());
            return Ok(path);
        }
        let fallback = Self::user_override_path();
        self.save_to(&fallback)?;
        Ok(fallback)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| format!("create config dir: {e}"))?;
            }
        }
        let body = toml::to_string(self).map_err(|e| format!("serialize config: {e}"))?;
        // If `path` is a symlink (e.g., pointing into read-only `/nix/store`), unlink it first or
        // atomically replace via temp file in the writable parent directory so we never try to write
        // through a read-only symlink target!
        let tmp = path.with_extension("toml.covtmp");
        if fs::write(&tmp, &body).is_ok() {
            if fs::rename(&tmp, path).is_ok() {
                return Ok(());
            }
            let _ = fs::remove_file(&tmp);
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                let _ = fs::remove_file(path);
            }
        }
        fs::write(path, body).map_err(|e| format!("write config: {e}"))
    }

    pub fn tesseract_lang_string(&self) -> String {
        if self.ocr_languages.is_empty() {
            "eng".to_string()
        } else {
            self.ocr_languages.join("+")
        }
    }
}
