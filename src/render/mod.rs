pub mod canvas;
pub mod math;
pub mod plot;
pub mod text;
pub mod theme;

pub use canvas::{
    bookmark_editor_hit_rects, close_confirm_hit_rects, color_picker_hit_rects,
    color_picker_hit_rects_full, command_suggest_hit_rects, compute_smart_spread_layout,
    crop_choice_popover_hit_rects, diff_toolbar_hit_rects, draw_rich_field_content,
    draw_split_divider_bgra, draw_statusline_full_width_bgra, find_bar_hit_rects,
    fit_wrapped_field_text, folded_toolbar_tab_rect, folded_toolbar_tab_rect_at,
    font_dropdown_hit_rects, handwritten_source_preview_rect, help_close_hit_rect,
    hit_test_field_char_index, invert_ink_color_for_dark_theme, invert_pixmap_for_dark_theme,
    layers_panel_hit_rects, left_rail_hit_rects, left_rail_panel_and_tab_rects,
    margin_guide_strip_hit_rects, page_hover_thumbnail_rect, page_org_hit_rects, page_to_screen,
    palette_hit_rects, palette_hit_rects_ext, palette_hit_rects_full,
    pressure_curve_modal_hit_rects, quick_action_bar_hit_rects, quick_switcher_hit_rects,
    right_bar_hit_rects, right_inspector_color_picker_hit_rects, right_inspector_hit_rects,
    right_inspector_hit_rects_for_tool, right_inspector_panel_and_tab_rects, screen_to_page,
    settings_hit_rects, signature_pad_modal_hit_rects, snip_menu_hit_rects,
    split_divider_handle_rect, stamp_editor_hit_rects, stamp_popover_hit_rects,
    statusline_tab_hit_rects, toc_sidebar_hit_rects, toolbar_cols_for_drag_x,
    toolbar_rows_for_drag_y, welcome_launcher_hit_rects, BookmarkEditorHit,
    BookmarkEditorHitRect, Canvas, CloseConfirmHit, CloseConfirmHitRect, ColorPickerHit,
    ColorPickerHitRect, CommandSuggestHit, CommandSuggestHitRect, CommandSuggestion,
    CropChoiceHit, CropChoiceHitRect, DamageRect, DiffRenderInput, DiffToolbarHit,
    DiffToolbarHitRect, DocTabDisplay, FindBarHit, FindBarHitRect, FontDropdownHit,
    FontDropdownHitRect, HelpDisplayLine, LayersPanelHit, LayersPanelHitRect, LeftRailAction,
    LeftRailHitRect, MarginGuideHitRect, OutlineDisplayEntry, PageLayoutRect, PageOrgHit,
    PageOrgHitRect, PaletteButtonRect, PaletteHit, PenToolKind, PressureCurveHit,
    PressureCurveHitRect, QuickActionHitRect, QuickActionKind, QuickSwitcherHit,
    QuickSwitcherHitRect, RenderExtras, RenderMode, RenderState, RightBarAction, RightBarHitRect,
    RightInspectorHit, RightInspectorHitRect, SearchHitDisplay, SettingsDisplayRow,
    SettingsHitAction, SettingsHitRect, SignaturePadHit, SignaturePadHitRect, SnipMenuHit,
    SnipMenuHitRect, StampDisplayItem, StampEditorHit, StampEditorHitRect, StampHit, StampHitRect,
    StatusTabHitRect, TinySkiaCanvas, TocHit, TocHitRect, ViewportTransform, WelcomeHit,
    WelcomeHitRect, PAGE_GAP_PT, PAGE_TOP_PAD_PT, SIGNATURE_PAD_COLORS, STATUSLINE_HEIGHT,
};
pub use text::{draw_text_rgba, fit_font_size, measure_text_width, wrap_lines, FontAtlas};
pub use theme::Theme;
