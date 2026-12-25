use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{McpPolicy, PageGuide, SideCanvasConfig};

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
    /// Optional `:ask` OpenAI-compatible HTTP endpoint configuration (Spec §9).
    #[serde(default)]
    pub ask: AskConfig,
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

/// 36 curated user-customizable ink swatches (first 9 map directly to Pen hotkeys 1..9).
const CURATED_PEN_COLORS: [[u8; 4]; 36] = [
    // Row 1 (classic note-taking inks — 1..9 hotkeys)
    [22, 24, 28, 255],    // 1. Ink Black
    [28, 113, 216, 255],  // 2. Royal Blue
    [224, 27, 36, 255],   // 3. Crimson Red
    [38, 162, 105, 255],  // 4. Forest Green
    [230, 97, 0, 255],    // 5. Vivid Orange
    [145, 65, 172, 255],  // 6. Purple
    [0, 152, 166, 255],   // 7. Teal
    [198, 146, 0, 255],   // 8. Ochre Gold
    [108, 114, 128, 255], // 9. Slate Gray
    // Row 2 (extended vivid inks)
    [62, 66, 76, 255],    // 10. Charcoal
    [16, 68, 160, 255],   // 11. Navy Blue
    [64, 160, 255, 255],  // 12. Sky Blue
    [165, 29, 45, 255],   // 13. Dark Burgundy
    [246, 97, 81, 255],   // 14. Coral Red
    [214, 51, 132, 255],  // 15. Magenta Rose
    [26, 115, 64, 255],   // 16. Pine Green
    [94, 198, 120, 255],  // 17. Mint Green
    [134, 168, 46, 255],  // 18. Olive Lime
    // Row 3 (warm & cool creative inks)
    [245, 194, 17, 255],  // 19. Amber Yellow
    [181, 131, 90, 255],  // 20. Warm Brown
    [134, 94, 60, 255],   // 21. Espresso
    [98, 60, 180, 255],   // 22. Indigo
    [192, 97, 203, 255],  // 23. Orchid
    [38, 198, 218, 255],  // 24. Cyan
    // Row 4 (Kanagawa Dragon & muted editorial palette)
    [196, 178, 138, 255], // 25. Dragon Yellow
    [196, 116, 110, 255], // 26. Dragon Red
    [138, 154, 123, 255], // 27. Dragon Green
    [139, 164, 176, 255], // 28. Dragon Blue
    [162, 146, 163, 255], // 29. Dragon Magenta
    [142, 164, 162, 255], // 30. Dragon Cyan
    [228, 104, 118, 255], // 31. Bright Dragon Red
    [230, 195, 132, 255], // 32. Bright Dragon Gold
    [127, 180, 202, 255], // 33. Bright Dragon Sky
    [147, 138, 169, 255], // 34. Muted Lavender
    [166, 166, 156, 255], // 35. Warm Stone
    [242, 240, 236, 255], // 36. Chalk White
];

const CURATED_HL_COLORS: [[u8; 4]; 12] = [
    [255, 232, 72, 110],  // Yellow
    [120, 235, 140, 110], // Green
    [125, 200, 255, 110], // Cyan
    [255, 155, 190, 110], // Pink
    [255, 190, 110, 110], // Peach
    [195, 160, 255, 110], // Lavender
    [196, 178, 138, 110], // Kanagawa Gold
    [138, 154, 123, 110], // Sage
    [142, 164, 162, 110], // Seafoam
    [246, 130, 130, 110], // Coral
    [180, 230, 100, 110], // Lime
    [160, 180, 210, 110], // Periwinkle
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
