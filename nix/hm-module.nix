{ config, lib, pkgs, ... }:

let
  cfg = config.programs.covalence;
  tomlFormat = pkgs.formats.toml { };

  tesseractPkg = pkgs.tesseract.override {
    enableLanguages = cfg.ocrLanguages;
  };

  finalPackage = cfg.package.override {
    tesseract = tesseractPkg;
  };

  configData = lib.filterAttrs (_: v: v != null) {
    default_font = cfg.defaultFont;
    force_default_font = cfg.forceDefaultFont;
    min_font_size_pt = cfg.minFontSizePt;
    background_alpha = cfg.backgroundAlpha;
    toolbar_default_cols = cfg.toolbarDefaultCols;
    default_margin_guide = cfg.defaultMarginGuide;
    theme_mode = cfg.themeMode;
    invert_paper = cfg.invertPaper;
    vim_mode = cfg.vimMode;
    show_right_bar = cfg.showRightBar;
    default_language = cfg.defaultLanguage;
    mcp_policy = cfg.mcpPolicy;
    ocr_languages = cfg.ocrLanguages;
    auto_expand = cfg.autoExpand;
    export_guides = cfg.exportGuides;
    express_keys = cfg.expressKeys;
    pressure_gamma = cfg.pressureGamma;
    side_canvas = {
      enabled = cfg.sideCanvas.enable;
      side = cfg.sideCanvas.side;
      width_pt = cfg.sideCanvas.widthPt;
    };
    ask = {
      endpoint_url = cfg.ask.endpointUrl;
      model = cfg.ask.model;
      api_key_env = cfg.ask.apiKeyEnv;
    };
  };
in
{
  options.programs.covalence = {
    enable = lib.mkEnableOption "Covalence minimal-dependency Wayland PDF editor";

    package = lib.mkOption {
      type = lib.types.package;
      description = "The Covalence package to install.";
    };

    finalPackage = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      description = "The final wrapped Covalence package with configured ocrLanguages.";
    };

    ocrLanguages = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ "eng" ];
      example = [ "eng" "deu" ];
      description = "Tesseract OCR language models to bundle (minimal closure by default).";
    };

    mcpPolicy = lib.mkOption {
      type = lib.types.enum [ "never" "this_document" "always" ];
      default = "never";
      description = "Default local-only MCP permission policy.";
    };

    defaultFont = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "Optional path to a default TTF/OTF font for Fillable Field text.";
    };

    forceDefaultFont = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Always use defaultFont instead of matching the surrounding PDF font.";
    };

    minFontSizePt = lib.mkOption {
      type = lib.types.float;
      default = 7.0;
      description = "Minimum font size (pt) for Fillable Field auto-shrink before showing the expanded text popover.";
    };

    backgroundAlpha = lib.mkOption {
      type = lib.types.float;
      default = 0.5;
      description = "Translucent Wayland canvas background opacity (0.0 = transparent, 1.0 = opaque; 0.5 matches foot).";
    };

    toolbarDefaultCols = lib.mkOption {
      type = lib.types.ints.between 3 9;
      default = 3;
      description = "Default column width of the foldable/resizable left Pen toolbar.";
    };

    defaultMarginGuide = lib.mkOption {
      type = lib.types.enum [ "blank" "dot_grid" "ruled" "graph" ];
      default = "blank";
      description = "Default guide pattern rendered inside dragged-out expanded page margins.";
    };

    themeMode = lib.mkOption {
      type = lib.types.enum [ "auto_gtk" "dark" "light" ];
      default = "auto_gtk";
      description = "UI theme mode: auto_gtk (follows GTK4/3 CSS), dark, or light.";
    };

    invertPaper = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Enable dark-reading paper inversion (never affects exported PDFs).";
    };

    vimMode = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Enable Vim modal keybindings (false = Casual mode default).";
    };

    showRightBar = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Show the clickable right-side command/action bar.";
    };

    defaultLanguage = lib.mkOption {
      type = lib.types.str;
      default = "en";
      description = "Default offline spell & grammar checker language (en, de, it, fr, es, pt, nl, pl, off).";
    };

    autoExpand = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Automatically expand white margins when a manually created text box extends past the page edge.";
    };

    exportGuides = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = "Bake dot/ruled/graph guides on inserted blank pages into exported PDFs.";
    };

    pressureGamma = lib.mkOption {
      type = lib.types.float;
      default = 0.85;
      description = "Stylus pressure curve gamma.";
    };

    expressKeys = lib.mkOption {
      type = lib.types.listOf (lib.types.enum [
        "undo"
        "redo"
        "toggle_eraser"
        "pan_camera"
        "shape_picker"
        "toggle_pen_mode"
        "highlighter"
        "zoom_in"
        "zoom_out"
        "next_page"
        "prev_page"
        "save_pdf"
      ]);
      default = [
        "undo"
        "toggle_eraser"
        "shape_picker"
        "toggle_pen_mode"
      ];
      description = "Action mapping for the 4 Wacom Intuos S Pad ExpressKeys.";
    };

    sideCanvas = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = "Enable side-canvas (double-page) white drawing margin on every page.";
      };
      side = lib.mkOption {
        type = lib.types.enum [ "left" "right" ];
        default = "right";
        description = "Which side to reserve blank side-canvas space on.";
      };
      widthPt = lib.mkOption {
        type = lib.types.float;
        default = 280.0;
        description = "Width of the side-canvas margin in PDF points.";
      };
    };

    ask = {
      endpointUrl = lib.mkOption {
        type = lib.types.str;
        default = "";
        example = "https://api.openai.com/v1/chat/completions";
        description = "Optional OpenAI-compatible HTTP endpoint URL for :ask.";
      };
      model = lib.mkOption {
        type = lib.types.str;
        default = "gpt-4o-mini";
        description = "Model name sent to the :ask OpenAI-compatible endpoint.";
      };
      apiKeyEnv = lib.mkOption {
        type = lib.types.str;
        default = "OPENAI_API_KEY";
        description = "Environment variable holding the API key for :ask.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    programs.covalence.finalPackage = finalPackage;
    home.packages = [ finalPackage ];

    # Keep Nix-generated defaults read-only in defaults.toml, and seed a real WRITABLE
    # `~/.config/covalence/config.toml` so in-app :settings & color picker saves always work!
    xdg.configFile."covalence/defaults.toml".source =
      tomlFormat.generate "covalence-defaults.toml" configData;

    home.activation.covalenceWritableConfig = lib.hm.dag.entryAfter [ "writeBoundary" ] ''
      cfg_dir="${config.xdg.configHome}/covalence"
      cfg_file="$cfg_dir/config.toml"
      defaults_file="$cfg_dir/defaults.toml"
      mkdir -p "$cfg_dir"
      if [ -L "$cfg_file" ]; then
        rm -f "$cfg_file"
      fi
      if [ ! -e "$cfg_file" ] && [ -e "$defaults_file" ]; then
        cp "$defaults_file" "$cfg_file"
        chmod 644 "$cfg_file"
      fi
    '';
  };
}
