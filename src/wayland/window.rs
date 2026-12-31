use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use smithay_client_toolkit::reexports::calloop::channel::{
    self as calloop_channel, Sender as LoopSender,
};
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    data_device_manager::{
        data_device::{DataDevice, DataDeviceHandler},
        data_offer::DataOfferHandler,
        data_source::{CopyPasteSource, DataSourceHandler},
        DataDeviceManagerState, WritePipe,
    },
    delegate_compositor, delegate_data_device, delegate_keyboard, delegate_output,
    delegate_pointer, delegate_registry, delegate_seat, delegate_shm, delegate_xdg_shell,
    delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers as SctkModifiers},
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::{
    globals::registry_queue_init,
    protocol::{wl_data_device_manager::DndAction, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface},
    Connection, Dispatch, QueueHandle, WEnum,
};
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{self, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::{
    wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    wp_fractional_scale_v1::{self, WpFractionalScaleV1},
};
use wayland_protocols::wp::pointer_gestures::zv1::client::{
    zwp_pointer_gesture_pinch_v1::{self, ZwpPointerGesturePinchV1},
    zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
};
use wayland_protocols::wp::tablet::zv2::client::{
    zwp_tablet_manager_v2::ZwpTabletManagerV2,
    zwp_tablet_pad_dial_v2::ZwpTabletPadDialV2,
    zwp_tablet_pad_group_v2::{self, ZwpTabletPadGroupV2},
    zwp_tablet_pad_ring_v2::ZwpTabletPadRingV2,
    zwp_tablet_pad_strip_v2::ZwpTabletPadStripV2,
    zwp_tablet_pad_v2::{self, ZwpTabletPadV2},
    zwp_tablet_seat_v2::{self, ZwpTabletSeatV2},
    zwp_tablet_tool_v2::{self, ZwpTabletToolV2},
    zwp_tablet_v2::ZwpTabletV2,
};
use wayland_protocols::wp::text_input::zv3::client::{
    zwp_text_input_manager_v3::ZwpTextInputManagerV3,
    zwp_text_input_v3::{self, ContentHint, ContentPurpose, ZwpTextInputV3},
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use crate::app::recent::{
    build_quick_switcher_files, filter_quick_switcher_files, search_folder_documents,
    FolderSearchHit, RecentFilesStore,
};
use crate::app::signatures::{SavedSignature, SignatureLibrary};
use crate::app::stamps::StampLibrary;
use crate::app::{
    run_ask_command, AppCommand, AppConfig, AppController, AppMode, AskResult, KeyInput,
    LauncherState, LauncherView, MarginEdge, Modifiers, PaletteHit as AppPaletteHit,
    PenToolKind as AppPenTool, PointerButton, QuickSwitcherTab, SessionState, SessionTab,
    TabletInputEvent,
};
use crate::engine::diff::{DiffSession, DiffViewMode};
use crate::engine::ink_convert::convert_strokes_to_field;
use crate::engine::media::{decode_image_bytes, decode_image_file, parse_uri_list_paths};
use crate::engine::{
    HybridOcrBackend, OcrBackend, OcrWorker, PdfEngine, PdfiumEngine, RenderedImage, ScanEvent,
    TileCache, TileKey,
};
use crate::mcp::{default_socket_path, execute_tool_on_doc, IpcResponse, IpcServer};
use crate::model::{
    Document, FieldId, FieldType, McpPolicy, PageGuide, PageKind, PageState, Point, Rect, Stroke,
    StrokePoint, StrokeTool, UndoAction, PRESSURE_CURVE_FIRM, PRESSURE_CURVE_LINEAR,
    PRESSURE_CURVE_SOFT,
};
use crate::render::{
    bookmark_editor_hit_rects, close_confirm_hit_rects, command_suggest_hit_rects,
    crop_choice_popover_hit_rects, diff_toolbar_hit_rects, draw_split_divider_bgra,
    draw_statusline_full_width_bgra, find_bar_hit_rects, font_dropdown_hit_rects,
    help_close_hit_rect, hit_test_field_char_index, layers_panel_hit_rects, left_rail_hit_rects,
    left_rail_panel_and_tab_rects, margin_guide_strip_hit_rects, page_org_hit_rects,
    pressure_curve_modal_hit_rects, quick_action_bar_hit_rects, quick_switcher_hit_rects,
    right_inspector_color_picker_hit_rects, right_inspector_hit_rects_for_tool,
    right_inspector_panel_and_tab_rects, settings_hit_rects, signature_pad_modal_hit_rects,
    snip_menu_hit_rects, split_divider_handle_rect, stamp_editor_hit_rects,
    stamp_popover_hit_rects, statusline_tab_hit_rects, welcome_launcher_hit_rects,
    BookmarkEditorHit, Canvas, CloseConfirmHit, ColorPickerHit, CommandSuggestHit,
    CommandSuggestion, DiffRenderInput, DiffToolbarHit, DocTabDisplay, FindBarHit, FontDropdownHit,
    HelpDisplayLine, LeftRailAction, OutlineDisplayEntry, PageOrgHit, PenToolKind as RenderPenTool,
    PressureCurveHit, QuickActionKind, QuickSwitcherHit, RenderExtras, RenderMode, RenderState,
    RightBarAction, RightInspectorHit, SearchHitDisplay, SettingsDisplayRow, SettingsHitAction,
    SignaturePadHit, SnipMenuHit, StampDisplayItem, StampEditorHit, StampHit, Theme,
    TinySkiaCanvas, ViewportTransform, WelcomeHit, SIGNATURE_PAD_COLORS, STATUSLINE_HEIGHT,
};
use crate::storage::{
    create_blank_notebook_pdf, default_notebook_path, ensure_original_backup,
    export_shareable_pdf_full, load_sidecar, merge_pdf_files, save_sidecar, sha256_file,
    split_pdf_pages, DocumentPaths, ExportOptions,
};

/// Opens a PDF document, ensuring its `.covalence/<name>.orig.pdf` backup exists,
/// loading its cached binary Sidecar Overlay if present, and checking SHA-256 tamper hashes.
pub fn open_document(
    pdf_path: &Path,
    config: &AppConfig,
) -> Result<(Document, Arc<PdfiumEngine>), String> {
    let paths = DocumentPaths::for_pdf(pdf_path).map_err(|e| format!("path error: {e}"))?;
    let orig_sha =
        ensure_original_backup(&paths).map_err(|e| format!("backup creation failed: {e}"))?;

    let pdf_engine = Arc::new(PdfiumEngine::open(&paths.orig_backup)?);

    let mut doc = if paths.sidecar.exists() {
        match load_sidecar(&paths.sidecar) {
            Ok(sc) => {
                let mut d = Document::new(
                    paths.live_pdf.clone(),
                    paths.orig_backup.clone(),
                    paths.sidecar.clone(),
                    sc.pages,
                    sc.orig_sha256,
                );
                d.last_export_sha256 = sc.last_export_sha256;
                d.export_guides = sc.export_guides;
                d.auto_expand = sc.auto_expand;
                d.side_canvas = sc.side_canvas;
                d.mcp_policy = sc.mcp_policy;
                d.language = sc.language;
                d.proposals = sc.proposals;
                d.bookmarks = sc.bookmarks;
                d.layers = sc.layers;
                d.active_layer_id = sc.active_layer_id;
                d.ensure_default_layer();
                d.sync_id_counter();

                // Verify external edit protection (Spec §4), reusing `orig_sha` from
                // `ensure_original_backup` so we never hash `orig_backup` twice!
                if orig_sha != d.orig_sha256 {
                    d.external_edit_warning = true;
                } else if paths.live_pdf.exists() {
                    if let Ok(actual_live) = sha256_file(&paths.live_pdf) {
                        let expected_live = d.last_export_sha256.unwrap_or(d.orig_sha256);
                        if actual_live != expected_live {
                            d.external_edit_warning = true;
                        }
                    }
                }
                d
            }
            Err(_) => build_fresh_document(&paths, &*pdf_engine, orig_sha, config),
        }
    } else {
        build_fresh_document(&paths, &*pdf_engine, orig_sha, config)
    };

    if doc.side_canvas.enabled {
        doc.apply_side_canvas_defaults();
    }
    doc.guide_spacing_pt = config.guide_spacing_pt.clamp(8.0, 48.0);

    Ok((doc, pdf_engine))
}

fn build_fresh_document(
    paths: &DocumentPaths,
    pdf_engine: &PdfiumEngine,
    orig_sha: [u8; 32],
    config: &AppConfig,
) -> Document {
    let sizes = pdf_engine.page_sizes_all().unwrap_or_else(|_| {
        let n = pdf_engine.page_count();
        (0..n)
            .map(|i| pdf_engine.page_size(i).unwrap_or((595.0, 842.0)))
            .collect()
    });
    let mut pages = Vec::with_capacity(sizes.len());
    for (i, (w, h)) in sizes.into_iter().enumerate() {
        pages.push(PageState::new_original(i, w, h));
    }
    let mut doc = Document::new(
        paths.live_pdf.clone(),
        paths.orig_backup.clone(),
        paths.sidecar.clone(),
        pages,
        orig_sha,
    );
    doc.auto_expand = config.auto_expand;
    doc.side_canvas = config.side_canvas;
    doc.export_guides = config.export_guides;
    doc.mcp_policy = config.mcp_policy;
    doc
}

enum BgMessage {
    OcrReady,
    AskCompleted(Result<AskResult, String>),
    ClipboardPasted(String),
    MediaPasted {
        bytes: Vec<u8>,
        mime: String,
        drop_screen_pos: Option<Point>,
    },
    FolderSearchResults {
        seq: u64,
        hits: Vec<FolderSearchHit>,
    },
    TileRendered {
        is_right_split: bool,
        key: TileKey,
        image: RenderedImage,
    },
    ZoomSettled(u64),
    SaveCompleted {
        pdf_path: PathBuf,
        saved_revision: u64,
        result: Result<[u8; 32], String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveStatus {
    Idle,
    Saving,
    Saved,
}

impl SaveStatus {
    const fn label(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Saving => "Saving...",
            Self::Saved => "Saved",
        }
    }
}

struct ParkedDocumentTab {
    doc: Document,
    pdf_engine: Arc<PdfiumEngine>,
    ocr_worker: OcrWorker,
    tile_cache: TileCache,
    outline: Vec<OutlineDisplayEntry>,
    page_index: usize,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    focused_field: Option<FieldId>,
    save_status: SaveStatus,
    scan_status: String,
    marks: Vec<(char, usize)>,
    links_loaded_pages: std::collections::HashSet<usize>,
    last_draft_revision: u64,
}

#[derive(Clone)]
enum QuickActionContext {
    TextSelection {
        page_index: usize,
        rects: Vec<Rect>,
        text: String,
    },
    InsertField {
        page_index: usize,
    },
    FieldActions {
        page_index: usize,
        field_id: FieldId,
    },
    InkSelection,
    PlacedImageSelection,
}

struct SplitPaneState {
    /// When `None`, the right split pane views the same `doc` at an independent page/scroll/zoom.
    /// When `Some`, it displays a second PDF side-by-side!
    doc: Option<Document>,
    pdf_engine: Option<Arc<PdfiumEngine>>,
    tile_cache: TileCache,
    canvas: TinySkiaCanvas,
    page_index: usize,
    zoom: f32,
    pan_x: f32,
    pan_y: f32,
    hover_page_index: usize,
    hover_page_pos: Option<Point>,
    hover_screen_pos: Option<Point>,
    active_stroke: Option<Stroke>,
    eraser_active: bool,
    pan_last: Option<Point>,
    left_down: bool,
}

#[derive(Default)]
struct StylusFrameState {
    in_proximity: bool,
    is_eraser_end: bool,
    barrel_pan: bool,
    barrel_eraser: bool,
    pan_last_screen: Option<Point>,
    tip_down: bool,
    consumed_by_ui: bool,
    down_pending: bool,
    up_pending: bool,
    motion_pending: bool,
    surface_x: f64,
    surface_y: f64,
    pressure: f32,
    tilt_x: f32,
    tilt_y: f32,
}

#[derive(Default)]
struct ImeState {
    entered: bool,
    enabled: bool,
    pending_preedit: Option<String>,
    pending_commit: Option<String>,
    pending_delete: Option<(u32, u32)>,
}

#[derive(Default)]
struct PinchState {
    active: bool,
    target_right: bool,
    base_zoom: f32,
    base_pan_x: f32,
    base_pan_y: f32,
    anchor_screen: Point,
}

struct WaylandApp {
    conn: Connection,
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    _compositor_state: CompositorState,
    shm: Shm,
    _xdg_shell: XdgShell,
    pool: SlotPool,
    window: Window,
    loop_handle: LoopHandle<'static, Self>,

    // HiDPI fractional scale + viewport
    _viewporter: Option<WpViewporter>,
    wp_viewport: Option<WpViewport>,
    _fractional_scale_mgr: Option<WpFractionalScaleManagerV1>,
    _fractional_scale: Option<WpFractionalScaleV1>,
    scale_factor: f32,
    has_fractional_scale: bool,

    // Trackpad pinch gestures & native OS cursor shape control
    pointer_gestures: Option<ZwpPointerGesturesV1>,
    pinch_gesture: Option<ZwpPointerGesturePinchV1>,
    pinch: PinchState,
    cursor_shape_mgr: Option<WpCursorShapeManagerV1>,
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    pointer_enter_serial: Option<u32>,
    os_pointer_hidden: bool,
    os_pointer_col_resize: bool,
    os_pointer_hand: bool,
    last_custom_cursor_shown: bool,

    // Wayland tablet v2 state
    tablet_manager: Option<ZwpTabletManagerV2>,
    tablet_seats: Vec<ZwpTabletSeatV2>,
    tablets: Vec<ZwpTabletV2>,
    tablet_tools: Vec<ZwpTabletToolV2>,
    tablet_pads: Vec<ZwpTabletPadV2>,
    tablet_pad_groups: Vec<ZwpTabletPadGroupV2>,
    pad_button_codes: Vec<u32>,
    stylus: StylusFrameState,

    // Wayland IME (zwp_text_input_v3) for Fcitx5 / IBus (Chinese Pinyin & layout switching)
    text_input_manager: Option<ZwpTextInputManagerV3>,
    text_input: Option<ZwpTextInputV3>,
    ime: ImeState,

    // Native Wayland clipboard (wl_data_device_manager via SCTK)
    data_device_manager: Option<DataDeviceManagerState>,
    data_device: Option<DataDevice>,
    copy_source: Option<CopyPasteSource>,
    clipboard_text: String,
    clipboard_png: Option<Vec<u8>>,
    last_input_serial: u32,

    // Input state
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    modifiers: Modifiers,
    pointer_left_down: bool,
    pointer_pan_last: Option<Point>,
    last_pointer_screen: Point,
    using_stylus: bool,
    dragging_right_width: bool,
    dragging_right_corner: Option<(Point, (f32, f32))>,
    dragging_section_splitter: Option<(usize, f32, [f32; 7])>,
    dragging_width_slider: Option<Rect>,
    dragging_picker: Option<(ColorPickerHit, Rect)>,
    last_hover_in_ui: bool,
    hold_snap_timer: Option<RegistrationToken>,
    laser_fade_timer: Option<RegistrationToken>,
    ocr_pages_since_save: usize,
    font_dropdown_open: bool,
    font_dropdown_anchor: Option<Rect>,
    font_dropdown_families: Vec<String>,
    font_dropdown_scroll: usize,

    // Logical window dimensions & rendering state
    width: u32,
    height: u32,
    is_fullscreen: bool,
    configured: bool,
    frame_in_flight: bool,
    needs_redraw: bool,
    exit: bool,

    // Covalence core
    config: AppConfig,
    theme: Theme,
    doc: Document,
    controller: AppController,
    canvas: TinySkiaCanvas,
    /// `None` only while displaying the empty-launch Welcome Launcher screen.
    pdf_engine: Option<Arc<PdfiumEngine>>,
    ocr_backend: Arc<HybridOcrBackend>,
    ocr_worker: Option<OcrWorker>,
    /// Active empty-launch Welcome Launcher state (`Some` when launched with no PDF args).
    launcher: Option<LauncherState>,
    tile_cache: TileCache,
    pending_tile_renders: std::collections::HashSet<(bool, TileKey)>,
    zoom_seq: u64,
    bg_tx: LoopSender<BgMessage>,
    outline: Vec<OutlineDisplayEntry>,
    stamps: StampLibrary,
    signatures: SignatureLibrary,
    recent_files: RecentFilesStore,
    diff_session: Option<DiffSession>,
    dnd_offer_mime: Option<String>,
    dnd_screen_pos: Option<Point>,
    signing_pad_drawing: bool,
    signing_pad_stabilizer: Option<Point>,
    pending_snip_png: Option<(usize, Rect, Vec<u8>, u32, u32)>,
    split_pane: Option<SplitPaneState>,
    split_focus_right: bool,
    split_ratio: f32,
    dragging_split_divider: bool,
    split_left_buf: Vec<u8>,
    split_right_buf: Vec<u8>,
    // Waybar-style document tabs/buffers + background save + inter-page gap hover
    tabs: Vec<Option<ParkedDocumentTab>>,
    active_tab: usize,
    save_status: SaveStatus,
    in_flight_saves: usize,
    pending_exit_after_save: bool,
    hovered_gap_after: Option<usize>,
    hovered_link: Option<(usize, usize)>,
    hovered_inspector_page: Option<(usize, Rect)>,
    links_loaded_pages: std::collections::HashSet<usize>,
    last_draft_revision: u64,
}

const PRIMARY_TILE_CACHE_BYTES: usize = 144 * 1024 * 1024;
const SPLIT_TILE_CACHE_BYTES: usize = 96 * 1024 * 1024;

/// Picks a quantized DPI bucket that fits ALL simultaneously visible original pages inside
/// `cache_max_bytes` so high-zoom scrolling across page boundaries can NEVER enter a 192<->384
/// DPI eviction-thrashing loop!
fn safe_dpi_bucket_for_visible(
    target_dpi: f32,
    visible: &[usize],
    doc: &Document,
    cache_max_bytes: usize,
) -> u16 {
    let desired = TileCache::quantize_dpi(target_dpi);
    let budget = (cache_max_bytes * 9) / 10;
    for &dpi in &[384u16, 312, 216, 144, 96] {
        if dpi > desired {
            continue;
        }
        let mut total_bytes = 0usize;
        for &pidx in visible {
            if let Some(pg) = doc.pages.get(pidx) {
                if matches!(pg.kind, PageKind::Original { .. }) {
                    let pw = ((pg.base_width * dpi as f32 / 72.0).ceil() as usize).max(1);
                    let ph = ((pg.base_height * dpi as f32 / 72.0).ceil() as usize).max(1);
                    total_bytes = total_bytes.saturating_add(pw * ph * 4);
                }
            }
        }
        if total_bytes <= budget || dpi == 96 {
            return dpi;
        }
    }
    desired
}

impl WaylandApp {
    fn primary_logical_width(&self) -> u32 {
        if self.split_pane.is_some() {
            let total = self.width as f32;
            let min_w = 180.0_f32.min(total * 0.45).max(120.0);
            let max_w = (total - min_w).max(min_w);
            (total * self.split_ratio).clamp(min_w, max_w).round() as u32
        } else {
            self.width
        }
    }

    fn hit_test_split_divider(&self, screen_pt: Point) -> bool {
        if self.split_pane.is_none() {
            return false;
        }
        let split_x = self.primary_logical_width() as f32;
        let lh = self.height as f32;
        if split_divider_handle_rect(split_x, lh)
            .inflate(3.0)
            .contains_point(screen_pt)
        {
            return true;
        }
        (screen_pt.x - split_x).abs() <= 4.0 && screen_pt.y < (lh - STATUSLINE_HEIGHT).max(0.0)
    }

    fn viewport(&self) -> ViewportTransform {
        ViewportTransform::new(
            self.primary_logical_width(),
            self.height,
            self.controller.zoom,
            self.controller.pan_x,
            self.controller.pan_y,
        )
        .with_smart_spread(self.config.smart_spread)
    }

    fn screen_to_page_hit(&self, screen_pt: Point) -> (usize, Point) {
        self.viewport()
            .screen_to_page_hit(&self.doc, screen_pt)
            .unwrap_or((self.controller.page_index, screen_pt))
    }

    fn split_right_logical_width(&self) -> u32 {
        self.width
            .saturating_sub(self.primary_logical_width())
            .max(120)
    }

    fn is_in_right_split(&self, screen_pt: Point) -> bool {
        self.split_pane.is_some() && screen_pt.x >= self.primary_logical_width() as f32
    }

    fn right_split_hit(&self, screen_pt: Point) -> Option<(Point, usize, Point)> {
        let sp = self.split_pane.as_ref()?;
        let split_x = self.primary_logical_width() as f32;
        let local_pt = Point::new(screen_pt.x - split_x, screen_pt.y);
        let right_w = self.split_right_logical_width();
        let vp = ViewportTransform::new(right_w, self.height, sp.zoom, sp.pan_x, sp.pan_y)
            .with_smart_spread(self.config.smart_spread);
        let sp_doc = sp.doc.as_ref().unwrap_or(&self.doc);
        let (page, page_pt) = vp
            .screen_to_page_hit(sp_doc, local_pt)
            .unwrap_or((sp.page_index, local_pt));
        Some((local_pt, page, page_pt))
    }

    fn clamp_right_split_pan(&mut self) {
        let right_w = self.split_right_logical_width();
        let h = self.height;
        let usable_h = (h as f32 - STATUSLINE_HEIGHT).max(100.0);
        let spread = self.config.smart_spread;
        if let Some(sp) = self.split_pane.as_mut() {
            let sp_doc = sp.doc.as_ref().unwrap_or(&self.doc);
            let total_h = ViewportTransform::total_doc_height_pt_for(sp_doc, spread) * sp.zoom;
            let min_pan_y = (usable_h - total_h - 64.0).min(0.0);
            sp.pan_y = sp.pan_y.clamp(min_pan_y, 48.0);
            let vp = ViewportTransform::new(right_w, h, sp.zoom, sp.pan_x, sp.pan_y)
                .with_smart_spread(spread);
            sp.page_index = vp.closest_page_to_center(sp_doc);
        }
    }

    fn request_async_tile(
        &mut self,
        is_right_split: bool,
        key: TileKey,
        eng: Arc<PdfiumEngine>,
    ) {
        if !self.pending_tile_renders.insert((is_right_split, key)) {
            return;
        }
        let tx = self.bg_tx.clone();
        thread::spawn(move || {
            if let Ok(image) = eng.render_page(key.orig_page_index, key.dpi_bucket as f32) {
                let _ = tx.send(BgMessage::TileRendered {
                    is_right_split,
                    key,
                    image,
                });
            }
        });
    }

    fn schedule_zoom_settle(&mut self) {
        self.zoom_seq = self.zoom_seq.wrapping_add(1);
        let seq = self.zoom_seq;
        let tx = self.bg_tx.clone();
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(std::time::Duration::from_millis(130)),
            move |_, _, _| {
                let _ = tx.send(BgMessage::ZoomSettled(seq));
                TimeoutAction::Drop
            },
        );
    }

    fn handle_right_split_press(
        &mut self,
        screen_pt: Point,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        is_eraser_override: bool,
        force_pan: bool,
        qh: &QueueHandle<Self>,
    ) {
        let Some((local_pt, sp_page, page_pt)) = self.right_split_hit(screen_pt) else {
            return;
        };
        self.split_focus_right = true;
        self.controller.hover_screen_pos = None;
        self.controller.hover_page_pos = None;

        let eff_tool = if is_eraser_override {
            AppPenTool::Eraser
        } else {
            self.controller.effective_pen_tool()
        };
        let mode = self.controller.mode;
        let pen_color = self.controller.active_pen_color(&self.config);
        let pen_width = self.controller.active_pen_width(&self.config);
        let hl_color = self.controller.active_hl_color(&self.config);
        let hl_width = self.controller.active_hl_width(&self.config);
        let eraser_r = self.controller.active_eraser_radius(&self.config);

        if force_pan || (mode == AppMode::Pen && eff_tool == AppPenTool::Pan) {
            if let Some(sp) = self.split_pane.as_mut() {
                sp.hover_screen_pos = Some(local_pt);
                sp.hover_page_index = sp_page;
                sp.hover_page_pos = Some(page_pt);
                sp.pan_last = Some(screen_pt);
                sp.left_down = true;
            }
            self.controller.pan_grab_active = true;
            self.request_redraw(qh);
            return;
        }

        if mode == AppMode::Pen && eff_tool == AppPenTool::Eraser {
            if let Some(sp) = self.split_pane.as_mut() {
                sp.hover_screen_pos = Some(local_pt);
                sp.hover_page_index = sp_page;
                sp.hover_page_pos = Some(page_pt);
                sp.left_down = true;
                sp.eraser_active = true;
                let target_doc = sp.doc.as_mut().unwrap_or(&mut self.doc);
                target_doc.begin_erase_session(sp_page);
                target_doc.erase_at_live(sp_page, page_pt, eraser_r);
            }
            self.request_redraw(qh);
            return;
        }

        if mode == AppMode::Pen
            && matches!(eff_tool, AppPenTool::Pen | AppPenTool::Highlighter)
        {
            let (tool, color, base_width) = if eff_tool == AppPenTool::Highlighter {
                (StrokeTool::Highlighter, hl_color, hl_width)
            } else {
                (StrokeTool::Pen, pen_color, pen_width)
            };
            if let Some(sp) = self.split_pane.as_mut() {
                sp.hover_screen_pos = Some(local_pt);
                sp.hover_page_index = sp_page;
                sp.hover_page_pos = Some(page_pt);
                sp.left_down = true;
                let target_doc = sp.doc.as_mut().unwrap_or(&mut self.doc);
                let sid = target_doc.alloc_id();
                let lid = target_doc.active_layer_id;
                sp.active_stroke = Some(Stroke {
                    id: sid,
                    page_index: sp_page,
                    tool,
                    style: self.controller.active_stroke_style,
                    color,
                    base_width,
                    points: vec![StrokePoint::new(
                        page_pt.x,
                        page_pt.y,
                        pressure.max(0.05),
                        tilt_x,
                        tilt_y,
                    )],
                    layer_id: lid,
                });
            }
            self.request_redraw(qh);
            return;
        }

        // Cursor / Normal click in right pane: toggle checkboxes or focus fields on the right doc!
        let mut clicked_same_doc_field: Option<(FieldId, bool)> = None;
        if let Some(sp) = self.split_pane.as_mut() {
            sp.hover_screen_pos = Some(local_pt);
            sp.hover_page_index = sp_page;
            sp.hover_page_pos = Some(page_pt);
            sp.left_down = true;
            let same_doc = sp.doc.is_none();
            let target_doc = sp.doc.as_mut().unwrap_or(&mut self.doc);
            if let Some(pg) = target_doc.pages.get(sp_page) {
                if let Some(field) = pg
                    .active_fields()
                    .into_iter()
                    .find(|f| f.rect.contains_point(page_pt))
                {
                    let fid = field.id.clone();
                    let is_cb = field.field_type == FieldType::Checkbox;
                    if is_cb {
                        let prev = field.checked;
                        let old_um = field.user_modified;
                        target_doc.execute(UndoAction::SetFieldChecked {
                            page_index: sp_page,
                            field_id: fid.clone(),
                            old_checked: prev,
                            new_checked: !prev,
                            old_user_modified: old_um,
                        });
                    }
                    if same_doc {
                        clicked_same_doc_field = Some((fid, is_cb));
                    }
                }
            }
        }
        if let Some((fid, is_cb)) = clicked_same_doc_field {
            self.controller.page_index = sp_page;
            self.controller.focused_field = Some(fid);
            if !is_cb {
                self.controller.mode = AppMode::Insert;
                self.sync_text_input();
            }
        }
        self.request_redraw(qh);
    }

    fn handle_right_split_motion(
        &mut self,
        screen_pt: Point,
        pressure: f32,
        tilt_x: f32,
        tilt_y: f32,
        qh: &QueueHandle<Self>,
    ) {
        let Some((local_pt, sp_page, page_pt)) = self.right_split_hit(screen_pt) else {
            return;
        };
        self.controller.hover_screen_pos = None;
        self.controller.hover_page_pos = None;

        let mut did_pan = false;
        let eraser_r = self.controller.active_eraser_radius(&self.config);
        if let Some(sp) = self.split_pane.as_mut() {
            sp.hover_screen_pos = Some(local_pt);
            sp.hover_page_index = sp_page;
            sp.hover_page_pos = Some(page_pt);

            if let Some(prev) = sp.pan_last {
                sp.pan_x += screen_pt.x - prev.x;
                sp.pan_y += screen_pt.y - prev.y;
                sp.pan_last = Some(screen_pt);
                did_pan = true;
            } else if sp.eraser_active && sp.left_down {
                let target_doc = sp.doc.as_mut().unwrap_or(&mut self.doc);
                target_doc.erase_at_live(sp_page, page_pt, eraser_r);
            } else if let Some(st) = sp.active_stroke.as_mut() {
                if st.page_index == sp_page {
                    let push = st.points.last().map_or(true, |last| {
                        let dx = page_pt.x - last.x;
                        let dy = page_pt.y - last.y;
                        dx * dx + dy * dy >= 0.36
                    });
                    if push {
                        st.points.push(StrokePoint::new(
                            page_pt.x,
                            page_pt.y,
                            pressure.max(0.05),
                            tilt_x,
                            tilt_y,
                        ));
                    }
                }
            }
        }
        if did_pan {
            self.clamp_right_split_pan();
        }
        self.request_redraw(qh);
    }

    fn handle_right_split_release(&mut self, qh: &QueueHandle<Self>) -> bool {
        let mut handled = false;
        if let Some(sp) = self.split_pane.as_mut() {
            if sp.pan_last.take().is_some() {
                self.controller.pan_grab_active = false;
                handled = true;
            }
            if sp.eraser_active {
                sp.eraser_active = false;
                let target_doc = sp.doc.as_mut().unwrap_or(&mut self.doc);
                target_doc.commit_erase_session();
                handled = true;
            }
            if let Some(stroke) = sp.active_stroke.take() {
                let target_doc = sp.doc.as_mut().unwrap_or(&mut self.doc);
                target_doc.execute(UndoAction::AddStroke {
                    page_index: stroke.page_index,
                    stroke,
                });
                handled = true;
            }
            if sp.left_down {
                sp.left_down = false;
                handled = true;
            }
        }
        if handled {
            self.request_redraw(qh);
        }
        handled
    }

    fn right_split_has_active_drag(&self) -> bool {
        self.split_pane.as_ref().is_some_and(|sp| {
            sp.pan_last.is_some()
                || sp.left_down
                || sp.active_stroke.is_some()
                || sp.eraser_active
        })
    }

    fn clamp_pan(&mut self) {
        let total_h = (ViewportTransform::total_doc_height_pt_for(
            &self.doc,
            self.config.smart_spread,
        ) + crate::render::PAGE_GAP_PT)
            * self.controller.zoom;
        let usable_h = (self.height as f32 - STATUSLINE_HEIGHT).max(100.0);
        let min_pan_y = (usable_h - total_h - 64.0).min(0.0);
        self.controller.pan_y = self.controller.pan_y.clamp(min_pan_y, 48.0);
    }

    /// Scrolls smoothly so `page_index` (and active search match or focused field) is comfortably
    /// visible in the viewport (both vertically and horizontally).
    fn scroll_focused_into_view(&mut self) {
        let vp = self.viewport();
        let usable_h = (self.height as f32 - STATUSLINE_HEIGHT).max(80.0);
        let lw = self.primary_logical_width() as f32;

        // Priority 1: active search match rect (exact character bounds!)
        if let Some((hit_pidx, hit_rect)) = self.controller.active_search_hit_rect() {
            if hit_pidx == self.controller.page_index
                && (self.controller.search_input_active || !self.controller.search_query.is_empty())
            {
                let top = vp.page_to_screen_in_doc(
                    &self.doc,
                    hit_pidx,
                    Point::new(hit_rect.x, hit_rect.y),
                );
                let bot = vp.page_to_screen_in_doc(
                    &self.doc,
                    hit_pidx,
                    Point::new(hit_rect.right(), hit_rect.bottom()),
                );
                // Keep generous top clearance so the floating Find bar never hides the active match
                let top_pad = if self.controller.search_input_active { 112.0 } else { 72.0 };
                let bot_pad = 72.0;
                if top.y < top_pad || bot.y > usable_h - bot_pad {
                    let target_y = ((usable_h - top_pad) * 0.42 + top_pad).clamp(top_pad, usable_h - bot_pad);
                    let cur_mid_y = (top.y + bot.y) * 0.5;
                    self.controller.pan_y += target_y - cur_mid_y;
                }
                let left_pad = 64.0;
                let right_pad = if self.controller.right_panel_folded || !self.config.show_right_bar {
                    48.0
                } else {
                    self.controller.right_panel_width + 24.0
                };
                if top.x < left_pad || bot.x > (lw - right_pad).max(left_pad + 40.0) {
                    let vis_mid_x = (left_pad + (lw - right_pad).max(left_pad + 40.0)) * 0.5;
                    let cur_mid_x = (top.x + bot.x) * 0.5;
                    self.controller.pan_x += vis_mid_x - cur_mid_x;
                }
                self.clamp_pan();
                return;
            }
        }

        if let Some(fid) = &self.controller.focused_field {
            if let Some(pg) = self.doc.pages.get(self.controller.page_index) {
                if let Some(f) = pg.find_field(fid) {
                    let top = vp.page_to_screen_in_doc(
                        &self.doc,
                        self.controller.page_index,
                        Point::new(f.rect.x, f.rect.y),
                    );
                    let bot = vp.page_to_screen_in_doc(
                        &self.doc,
                        self.controller.page_index,
                        Point::new(f.rect.right(), f.rect.bottom()),
                    );
                    let pad = 64.0;
                    if top.y < pad {
                        self.controller.pan_y += pad - top.y;
                    } else if bot.y > usable_h - pad {
                        self.controller.pan_y -= bot.y - (usable_h - pad);
                    }
                    self.clamp_pan();
                    return;
                }
            }
        }
        // Fallback: ensure target page is visible
        let pr = vp.page_total_screen_rect(&self.doc, self.controller.page_index);
        if pr.bottom() < 40.0 || pr.y > usable_h - 40.0 {
            self.controller.pan_y = vp.pan_y_for_page(&self.doc, self.controller.page_index);
            self.clamp_pan();
        }
    }

    fn active_palette_color_count(&self) -> usize {
        match self.controller.pen_tool {
            AppPenTool::Highlighter => self.config.highlighter_colors.len(),
            _ => self.config.pen_colors.len(),
        }
    }

    fn build_export_options(&self, force_overwrite: bool) -> ExportOptions {
        ExportOptions {
            force_overwrite,
            pressure_gamma: self.config.pressure_gamma,
            min_font_size_pt: self.config.min_font_size_pt,
            invert_dark: self.controller.invert_paper && self.config.export_inverted,
            dark_paper_bg: self.theme.paper_dark_bg(),
            dark_paper_fg: self.theme.paper_dark_fg(),
            force_default_font: self.config.force_default_font,
            page_range: None,
            clean_copy: false,
        }
    }

    fn toggle_font_dropdown(&mut self, anchor: Rect) {
        if self.font_dropdown_open {
            self.font_dropdown_open = false;
            return;
        }
        if self.font_dropdown_families.is_empty() {
            self.font_dropdown_families = self.canvas.font_atlas.list_system_font_families();
        }
        let (active_fam, _, _, _, _, _) = self.controller.active_text_style(&self.doc, &self.config);
        let cur_idx = self
            .font_dropdown_families
            .iter()
            .position(|f| f.eq_ignore_ascii_case(&active_fam))
            .unwrap_or(0);
        let max_s = self.font_dropdown_families.len().saturating_sub(10);
        self.font_dropdown_scroll = cur_idx.saturating_sub(3).min(max_s);
        self.font_dropdown_anchor = Some(anchor);
        self.font_dropdown_open = true;
    }

    /// Returns true if `screen_pt` lies over the docked Left Tool Rail, Right Inspector (or its
    /// fold tab), or the Bottom Statusline.
    fn point_in_chrome_bars(&self, screen_pt: Point) -> bool {
        let lw = self.width as f32;
        let lh = self.height as f32;
        if screen_pt.y >= (lh - STATUSLINE_HEIGHT).max(0.0) {
            return true;
        }
        let (lr_panel, lr_tab) =
            left_rail_panel_and_tab_rects(lw, lh, self.controller.toolbar_folded);
        if lr_panel.contains_point(screen_pt) || lr_tab.contains_point(screen_pt) {
            return true;
        }
        if self.config.show_right_bar {
            let (rp_panel, rp_tab) = right_inspector_panel_and_tab_rects(
                lw,
                lh,
                self.controller.right_panel_folded,
                self.controller.right_panel_width,
                self.controller.right_panel_popped_out,
                self.controller.right_panel_float_size,
            );
            if rp_panel.contains_point(screen_pt) || rp_tab.contains_point(screen_pt) {
                return true;
            }
        }
        false
    }

    /// Returns true when the pointer is over any UI bar, popup, or modal (so the OS pointer
    /// cursor should be shown and custom canvas tool cursors suppressed).
    fn is_pointer_over_ui(&self, screen_pt: Point) -> bool {
        if self.dragging_split_divider || self.hit_test_split_divider(screen_pt) {
            return true;
        }
        if self.point_in_chrome_bars(screen_pt) {
            return true;
        }
        if self.controller.settings_open
            || self.controller.help_open
            || self.controller.copen_open
            || self.controller.pages_open
            || self.controller.stamps_open
            || self.controller.stamp_editor_open
            || self.controller.close_confirm_open
            || self.controller.bookmark_editor_open
            || self.font_dropdown_open
            || self.controller.color_picker_open
        {
            return true;
        }
        if self.controller.search_input_active {
            let (fb_panel, _) = find_bar_hit_rects(
                self.primary_logical_width() as f32,
                self.height as f32,
                self.controller.search_hits.len().min(3),
            );
            if fb_panel.contains_point(screen_pt) {
                return true;
            }
        }
        if self.controller.mode == AppMode::Command
            && !self
                .controller
                .command_suggestions_for_doc(&self.doc)
                .is_empty()
        {
            return true;
        }
        if let Some((anchor, acts, _)) = self.active_quick_actions() {
            if let Some((panel, _)) =
                quick_action_bar_hit_rects(self.width as f32, self.height as f32, anchor, &acts)
            {
                if panel.contains_point(screen_pt) {
                    return true;
                }
            }
        }
        if let Some((sp_idx, sp_rect)) = self.controller.pending_snip {
            if let Some((panel, _)) =
                snip_menu_hit_rects(self.viewport(), &self.doc, sp_idx, sp_rect)
            {
                if panel.contains_point(screen_pt) {
                    return true;
                }
            }
        }
        false
    }

    /// Exact single-source-of-truth predicate matching `canvas.rs` for whether Covalence is
    /// drawing a custom canvas cursor for the mouse/trackpad at `screen_pt`.
    fn wants_custom_pointer_cursor(&self, screen_pt: Point) -> bool {
        if self.using_stylus || self.launcher.is_some() {
            return false;
        }
        let eff_tool = self.controller.effective_pen_tool();
        let pan_grab = self.controller.pan_grab_active
            || self.pointer_pan_last.is_some()
            || (self.controller.mode == AppMode::Pen && eff_tool == AppPenTool::Pan);
        if pan_grab && !self.is_pointer_over_ui(screen_pt) {
            return true;
        }
        if self.controller.pan_grab_active || self.pointer_pan_last.is_some() {
            return true;
        }
        if self.is_pointer_over_ui(screen_pt) {
            return false;
        }
        (self.controller.mode == AppMode::Pen || eff_tool == AppPenTool::Eraser)
            && matches!(
                eff_tool,
                AppPenTool::Pen
                    | AppPenTool::Highlighter
                    | AppPenTool::Eraser
                    | AppPenTool::Pan
                    | AppPenTool::Shape(_)
                    | AppPenTool::Laser
            )
    }

    /// Hides the OS pointer cursor whenever a custom canvas cursor is rendered, and restores the
    /// native OS cursor (or `ColResize` over the split-pane divider lever) whenever no custom cursor is shown.
    fn sync_os_pointer_cursor(&mut self, screen_pt: Point) {
        let Some(serial) = self.pointer_enter_serial else {
            return;
        };
        let want_col_resize =
            !self.using_stylus && (self.dragging_split_divider || self.hit_test_split_divider(screen_pt));
        if want_col_resize {
            if self.os_pointer_hidden || !self.os_pointer_col_resize {
                if let Some(dev) = &self.cursor_shape_device {
                    dev.set_shape(serial, wp_cursor_shape_device_v1::Shape::ColResize);
                }
                self.os_pointer_hidden = false;
                self.os_pointer_col_resize = true;
                self.os_pointer_hand = false;
            }
            return;
        }
        let want_hand = !self.using_stylus && self.hovered_link.is_some();
        if want_hand {
            if self.os_pointer_hidden || !self.os_pointer_hand {
                if let Some(dev) = &self.cursor_shape_device {
                    dev.set_shape(serial, wp_cursor_shape_device_v1::Shape::Pointer);
                }
                self.os_pointer_hidden = false;
                self.os_pointer_col_resize = false;
                self.os_pointer_hand = true;
            }
            return;
        }
        let want_custom = self.wants_custom_pointer_cursor(screen_pt);
        // Only hide the OS pointer if we have `wp_cursor_shape_device_v1` to cleanly restore it!
        let should_hide = want_custom && self.cursor_shape_device.is_some();
        if should_hide {
            if !self.os_pointer_hidden {
                if let Some(ptr) = &self.pointer {
                    ptr.set_cursor(serial, None, 0, 0);
                    self.os_pointer_hidden = true;
                    self.os_pointer_col_resize = false;
                    self.os_pointer_hand = false;
                }
            }
        } else if self.os_pointer_hidden || self.os_pointer_col_resize || self.os_pointer_hand {
            if let Some(dev) = &self.cursor_shape_device {
                dev.set_shape(serial, wp_cursor_shape_device_v1::Shape::Default);
            }
            self.os_pointer_hidden = false;
            self.os_pointer_col_resize = false;
            self.os_pointer_hand = false;
        }
    }

    /// Fast O(1) bounding-box check for the unfolded Right Inspector panel (avoids allocating the
    /// full 100+ item `right_inspector_hit_rects` vector on every PDF scroll/hover tick!).
    fn right_inspector_panel_bounds(&self) -> Option<Rect> {
        let logical_w = self.width as f32;
        if self.controller.right_panel_folded || logical_w < 220.0 {
            return None;
        }
        let usable_h = (self.height as f32 - STATUSLINE_HEIGHT).max(180.0);
        if self.controller.right_panel_popped_out {
            let fw = self
                .controller
                .right_panel_float_size
                .0
                .clamp(172.0, (logical_w - 64.0).clamp(172.0, 480.0));
            let fh = self
                .controller
                .right_panel_float_size
                .1
                .clamp(300.0, (usable_h - 16.0).max(300.0));
            Some(Rect::new((logical_w - fw - 8.0).max(46.0), 8.0, fw, fh))
        } else {
            let dw = self
                .controller
                .right_panel_width
                .clamp(172.0, (logical_w * 0.42).clamp(172.0, 420.0));
            Some(Rect::new((logical_w - dw).max(46.0), 0.0, dw, usable_h))
        }
    }

    fn cancel_hold_snap_timer(&mut self) {
        if let Some(tok) = self.hold_snap_timer.take() {
            self.loop_handle.remove(tok);
        }
    }

    fn arm_hold_snap_timer(&mut self, qh: &QueueHandle<Self>) {
        self.cancel_hold_snap_timer();
        if !self.config.stylus_gestures || self.controller.hold_snap_triggered {
            return;
        }
        let Some(stroke) = self.controller.active_stroke.as_ref() else {
            return;
        };
        if stroke.tool != StrokeTool::Pen {
            return;
        }
        let qh_clone = qh.clone();
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(450)),
            move |_, _, state| {
                state.hold_snap_timer = None;
                if state.controller.try_hold_snap_active_stroke(&mut state.doc) {
                    state.request_redraw(&qh_clone);
                }
                TimeoutAction::Drop
            },
        ) {
            self.hold_snap_timer = Some(tok);
        }
    }

    fn update_hold_snap_on_motion(&mut self, page_pos: Point, qh: &QueueHandle<Self>) {
        if !self.config.stylus_gestures || self.controller.hold_snap_triggered {
            return;
        }
        let is_pen_active = self
            .controller
            .active_stroke
            .as_ref()
            .is_some_and(|s| s.tool == StrokeTool::Pen);
        if !is_pen_active {
            return;
        }
        let moved_far = self
            .controller
            .hold_snap_anchor
            .map_or(true, |a| a.dist(page_pos) > 4.5);
        if moved_far {
            self.controller.hold_snap_anchor = Some(page_pos);
            self.arm_hold_snap_timer(qh);
        }
    }

    fn cancel_laser_fade_timer(&mut self) {
        if let Some(tok) = self.laser_fade_timer.take() {
            self.loop_handle.remove(tok);
        }
    }

    fn arm_laser_fade_timer(&mut self, qh: &QueueHandle<Self>) {
        self.cancel_laser_fade_timer();
        if self.controller.laser_trails.is_empty() || self.controller.laser_drawing {
            return;
        }
        let qh_clone = qh.clone();
        if let Ok(tok) = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_secs(2)),
            move |_, _, state| {
                let (animating, changed) = state.controller.tick_laser_fade(Instant::now());
                if changed {
                    state.request_redraw(&qh_clone);
                }
                if animating {
                    TimeoutAction::ToDuration(Duration::from_millis(16))
                } else {
                    state.laser_fade_timer = None;
                    TimeoutAction::Drop
                }
            },
        ) {
            self.laser_fade_timer = Some(tok);
        }
    }

    fn apply_width_slider_at(&mut self, slider_rect: Rect, screen_x: f32) -> bool {
        let frac = ((screen_x - slider_rect.x) / slider_rect.w.max(1.0)).clamp(0.0, 1.0);
        let (lo, hi) = self.controller.active_width_range();
        let val = lo + frac * (hi - lo);
        let _ = self
            .controller
            .handle_palette_hit(&mut self.config, AppPaletteHit::WidthValue(val));
        if self.controller.focused_field.is_none()
            && (!self.controller.selected_strokes.is_empty()
                || !self.controller.selected_shapes.is_empty())
        {
            self.controller.batch_rewidth_selected(&mut self.doc, val);
        }
        true
    }

    fn apply_color_picker_drag(&mut self, kind: ColorPickerHit, r: Rect, screen_pt: Point) -> bool {
        match kind {
            ColorPickerHit::SvSquare => {
                let s = ((screen_pt.x - r.x) / r.w.max(1.0)).clamp(0.0, 1.0);
                let v = (1.0 - (screen_pt.y - r.y) / r.h.max(1.0)).clamp(0.0, 1.0);
                self.controller.apply_picker_hsv(
                    &mut self.config,
                    self.controller.picker_hue,
                    s,
                    v,
                );
                true
            }
            ColorPickerHit::HueBar => {
                let h = ((screen_pt.y - r.y) / r.h.max(1.0)).clamp(0.0, 1.0) * 360.0;
                self.controller.apply_picker_hsv(
                    &mut self.config,
                    h,
                    self.controller.picker_sat,
                    self.controller.picker_val,
                );
                true
            }
            _ => false,
        }
    }

    fn handle_active_ui_drag_motion(
        &mut self,
        screen_pt: Point,
        qh: &QueueHandle<Self>,
    ) -> bool {
        if self.signing_pad_drawing && self.controller.signature_pad_open {
            let (_, canvas_r, _) = signature_pad_modal_hit_rects(
                self.width as f32,
                self.height as f32,
                self.signatures.signatures.len(),
            );
            let raw = Point::new(
                (screen_pt.x - canvas_r.x).clamp(0.0, canvas_r.w),
                (screen_pt.y - canvas_r.y).clamp(0.0, canvas_r.h),
            );
            let stab = self.config.pen_stabilizer.clamp(0.0, 1.0);
            let alpha = (1.0 - stab * 0.82).clamp(0.16, 1.0);
            let prev = self.signing_pad_stabilizer.unwrap_or(raw);
            let pt = Point::new(
                prev.x + (raw.x - prev.x) * alpha,
                prev.y + (raw.y - prev.y) * alpha,
            );
            self.signing_pad_stabilizer = Some(pt);
            let raw_p = if self.using_stylus {
                self.stylus.pressure
            } else {
                0.65
            };
            let curved_p =
                crate::model::eval_pressure_curve(raw_p, self.config.pressure_curve);
            if let Some(stroke) = self.controller.signature_pad_active_stroke.as_mut() {
                if stroke
                    .points
                    .last()
                    .is_none_or(|last| last.pos().dist(pt) >= 1.2)
                {
                    stroke.points.push(StrokePoint::new(pt.x, pt.y, curved_p, 0.0, 0.0));
                }
            }
            self.request_redraw(qh);
            return true;
        }
        if let Some(cp_idx) = self.controller.pressure_curve_dragging {
            let (_, graph, _) = pressure_curve_modal_hit_rects(
                self.width as f32,
                self.height as f32,
                self.config.pressure_curve,
            );
            let nx = ((screen_pt.x - graph.x) / graph.w.max(1.0)).clamp(0.0, 1.0);
            let ny = (1.0 - (screen_pt.y - graph.y) / graph.h.max(1.0)).clamp(0.0, 1.0);
            if cp_idx == 0 {
                self.config.pressure_curve[0] = nx;
                self.config.pressure_curve[1] = ny;
            } else {
                self.config.pressure_curve[2] = nx;
                self.config.pressure_curve[3] = ny;
            }
            self.request_redraw(qh);
            return true;
        }
        if self.dragging_split_divider {
            if self.split_pane.is_some() && self.width > 240 {
                let total = self.width as f32;
                let old_left_w = self.primary_logical_width() as f32;
                let old_right_w = self.split_right_logical_width() as f32;
                let min_w = 180.0_f32.min(total * 0.45).max(120.0);
                let new_ratio = (screen_pt.x / total).clamp(min_w / total, 1.0 - min_w / total);
                if (new_ratio - self.split_ratio).abs() > 0.001 {
                    self.split_ratio = new_ratio;
                    let new_left_w = self.primary_logical_width() as f32;
                    let new_right_w = self.split_right_logical_width() as f32;
                    // Smoothly size one pane up and scale the other down proportionally!
                    let left_scale = (new_left_w / old_left_w.max(1.0)).clamp(0.5, 2.0);
                    let right_scale = (new_right_w / old_right_w.max(1.0)).clamp(0.5, 2.0);
                    self.controller.zoom = (self.controller.zoom * left_scale).clamp(0.35, 5.0);
                    self.clamp_pan();
                    if let Some(sp) = self.split_pane.as_mut() {
                        sp.zoom = (sp.zoom * right_scale).clamp(0.35, 5.0);
                    }
                    self.clamp_right_split_pan();
                    self.request_redraw(qh);
                }
            }
            return true;
        }
        if self.dragging_right_width {
            let max_w = (self.width as f32 * 0.42).clamp(172.0, 420.0);
            let next_w = (self.width as f32 - screen_pt.x).clamp(172.0, max_w);
            if (next_w - self.controller.right_panel_width).abs() > 0.5 {
                self.controller.right_panel_width = next_w;
                self.request_redraw(qh);
            }
            return true;
        }
        if let Some((start_pt, (sw, sh))) = self.dragging_right_corner {
            // Smooth dynamic bottom-left corner scaling on the top-right-anchored floating inspector!
            // Dragging LEFT (dx < 0) widens the inspector; dragging DOWN (dy > 0) increases height.
            let dx = screen_pt.x - start_pt.x;
            let dy = screen_pt.y - start_pt.y;
            let max_w = (self.width as f32 - 64.0).clamp(172.0, 480.0);
            let max_h = (self.height as f32 - STATUSLINE_HEIGHT - 16.0).max(300.0);
            let next_w = (sw - dx).clamp(172.0, max_w);
            let next_h = (sh + dy).clamp(300.0, max_h);
            self.controller.right_panel_float_size = (next_w, next_h);
            self.request_redraw(qh);
            return true;
        }
        if let Some((idx, start_y, orig_w)) = self.dragging_section_splitter {
            let panel_h = if self.controller.right_panel_popped_out {
                self.controller.right_panel_float_size.1
            } else {
                (self.height as f32 - STATUSLINE_HEIGHT).max(200.0)
            };
            let dw = (screen_pt.y - start_y) / (panel_h - 60.0).max(120.0);
            let pair_sum = orig_w[idx] + orig_w[idx + 1];
            let min_w = 0.06_f32.min(pair_sum * 0.4);
            let next_a = (orig_w[idx] + dw).clamp(min_w, (pair_sum - min_w).max(min_w));
            let next_b = (pair_sum - next_a).max(min_w);
            self.controller.right_section_weights[idx] = next_a;
            self.controller.right_section_weights[idx + 1] = next_b;
            self.request_redraw(qh);
            return true;
        }
        if let Some(slider_rect) = self.dragging_width_slider {
            if self.apply_width_slider_at(slider_rect, screen_pt.x) {
                self.request_redraw(qh);
            }
            return true;
        }
        if let Some((kind, rect)) = self.dragging_picker {
            if self.apply_color_picker_drag(kind, rect, screen_pt) {
                self.request_redraw(qh);
            }
            return true;
        }
        false
    }

    fn finish_active_ui_drag(&mut self, qh: &QueueHandle<Self>) -> bool {
        let mut was_dragging = false;
        if self.dragging_split_divider {
            self.dragging_split_divider = false;
            self.schedule_zoom_settle();
            was_dragging = true;
        }
        if self.dragging_right_width {
            self.dragging_right_width = false;
            was_dragging = true;
        }
        if self.dragging_right_corner.take().is_some() {
            was_dragging = true;
        }
        if self.dragging_section_splitter.take().is_some() {
            was_dragging = true;
        }
        if self.dragging_width_slider.take().is_some() {
            was_dragging = true;
        }
        if self.dragging_picker.take().is_some() {
            was_dragging = true;
        }
        if self.signing_pad_drawing {
            self.signing_pad_drawing = false;
            self.signing_pad_stabilizer = None;
            if let Some(stroke) = self.controller.signature_pad_active_stroke.take() {
                if stroke.points.len() >= 2 {
                    self.controller.signature_pad_strokes.push(stroke);
                }
            }
            was_dragging = true;
        }
        if self.controller.pressure_curve_dragging.take().is_some() {
            let _ = self.config.save_default();
            was_dragging = true;
        }
        if was_dragging {
            self.request_redraw(qh);
        }
        was_dragging
    }

    /// Resolves the active floating Quick Action Bar `(anchor_screen_rect, actions, context)`
    /// for PDF/OCR text selections, Insert-mode text-field selections, or hovered FillableFields.
    fn active_quick_actions(&self) -> Option<(Rect, Vec<QuickActionKind>, QuickActionContext)> {
        if self.controller.settings_open
            || self.controller.pressure_curve_open
            || self.controller.help_open
            || self.controller.copen_open
            || self.controller.color_picker_open
            || self.controller.mode == AppMode::Command
            || self.controller.search_input_active
            || self.controller.pan_grab_active
            || self.controller.active_margin_drag().is_some()
            || self.controller.active_stroke.is_some()
            || self.controller.draft_shape.is_some()
            || self.controller.selection_rect.is_some()
            || !self.controller.lasso_points.is_empty()
            || self.controller.active_transform.is_some()
        {
            return None;
        }
        let mcp_on = self.doc.mcp_policy != McpPolicy::Never;
        let vp = self.viewport();

        // 1. Active PDF/OCR text selection (after drag finishes)
        if !self.pointer_left_down {
            if let Some(sel) = &self.controller.text_selection {
                if !sel.rects.is_empty() && !sel.text.is_empty() {
                    let mut u: Option<Rect> = None;
                    for r in &sel.rects {
                        let tl = vp.page_to_screen_in_doc(
                            &self.doc,
                            sel.page_index,
                            Point::new(r.x, r.y),
                        );
                        let br = vp.page_to_screen_in_doc(
                            &self.doc,
                            sel.page_index,
                            Point::new(r.right(), r.bottom()),
                        );
                        let sr = Rect::from_points(tl, br);
                        u = Some(match u {
                            Some(acc) => acc.union(&sr),
                            None => sr,
                        });
                    }
                    if let Some(anchor) = u {
                        let mut acts = vec![QuickActionKind::Copy, QuickActionKind::Highlight];
                        if mcp_on {
                            acts.push(QuickActionKind::AskAi);
                        }
                        return Some((
                            anchor,
                            acts,
                            QuickActionContext::TextSelection {
                                page_index: sel.page_index,
                                rects: sel.rects.clone(),
                                text: sel.text.clone(),
                            },
                        ));
                    }
                }
            }
        }

        // 1b. Selected strokes / shapes (Pen Select tool) -> [To Text | To Math | +Stamp]
        if !self.pointer_left_down
            && (!self.controller.selected_strokes.is_empty()
                || !self.controller.selected_shapes.is_empty())
        {
            let pidx = self.controller.page_index;
            if let Some(pg) = self.doc.pages.get(pidx) {
                let mut u: Option<Rect> = None;
                for s in &pg.strokes {
                    if self.controller.selected_strokes.contains(&s.id) {
                        if let Some(b) = s.bounding_box() {
                            u = Some(match u {
                                Some(acc) => acc.union(&b),
                                None => b,
                            });
                        }
                    }
                }
                for sh in &pg.shapes {
                    if self.controller.selected_shapes.contains(&sh.id) {
                        let b = sh.bounding_box();
                        u = Some(match u {
                            Some(acc) => acc.union(&b),
                            None => b,
                        });
                    }
                }
                if let Some(bbox) = u {
                    let tl = vp.page_to_screen_in_doc(&self.doc, pidx, Point::new(bbox.x, bbox.y));
                    let br = vp.page_to_screen_in_doc(
                        &self.doc,
                        pidx,
                        Point::new(bbox.right(), bbox.bottom()),
                    );
                    let mut acts = Vec::new();
                    if !self.controller.selected_strokes.is_empty() {
                        let sel_refs: Vec<&_> = pg
                            .strokes
                            .iter()
                            .filter(|s| self.controller.selected_strokes.contains(&s.id))
                            .collect();
                        if crate::engine::ink_convert::ink_ends_with_equals(&sel_refs) {
                            acts.push(QuickActionKind::Calculate);
                        }
                        acts.push(QuickActionKind::ToText);
                        acts.push(QuickActionKind::ToMath);
                        acts.push(QuickActionKind::Plot);
                    }
                    acts.push(QuickActionKind::SaveStamp);
                    // Reserve 30px vertical clearance above the selection top-center rotation knob
                    // so the Quick Action Bar NEVER collides with the rotation knob!
                    let mut anchor = Rect::from_points(tl, br);
                    anchor.y -= 30.0;
                    anchor.h += 30.0;
                    return Some((anchor, acts, QuickActionContext::InkSelection));
                }
            }
        }

        // 1c. Selected single PlacedImage Quick Action Bar (`-`, `85%`, `+`, `Crop`, `Reset Crop`, `Delete`)
        if !self.pointer_left_down && self.controller.active_transform.is_none() {
            if let Some(img) = self.controller.single_selected_placed_image(&self.doc) {
                let tl = vp.page_to_screen_in_doc(
                    &self.doc,
                    self.controller.page_index,
                    Point::new(img.rect.x, img.rect.y),
                );
                let br = vp.page_to_screen_in_doc(
                    &self.doc,
                    self.controller.page_index,
                    Point::new(img.rect.right(), img.rect.bottom()),
                );
                let mut acts = vec![
                    QuickActionKind::ImageOpacityDec,
                    QuickActionKind::ImageOpacityLabel,
                    QuickActionKind::ImageOpacityInc,
                    QuickActionKind::ImageCropToggle,
                ];
                if img.is_cropped() {
                    acts.push(QuickActionKind::ImageCropReset);
                }
                acts.push(QuickActionKind::ImageDelete);
                let mut anchor = Rect::from_points(tl, br);
                anchor.y -= 30.0;
                anchor.h += 30.0;
                return Some((anchor, acts, QuickActionContext::PlacedImageSelection));
            }
        }

        // 2. Active Insert/Visual text-field selection (inline font formatting + Copy/Cut/Paste!)
        if matches!(self.controller.mode, AppMode::Insert | AppMode::Visual)
            && !self.controller.insert_text_dragging
            && self.controller.active_field_selection_range(&self.doc).is_some()
        {
            if let Some(fid) = &self.controller.focused_field {
                if let Some(f) = self
                    .doc
                    .pages
                    .get(self.controller.page_index)
                    .and_then(|p| p.find_field(fid))
                {
                    let tl = vp.page_to_screen_in_doc(
                        &self.doc,
                        self.controller.page_index,
                        Point::new(f.rect.x, f.rect.y),
                    );
                    let br = vp.page_to_screen_in_doc(
                        &self.doc,
                        self.controller.page_index,
                        Point::new(f.rect.right(), f.rect.bottom()),
                    );
                    let anchor = Rect::from_points(tl, br);
                    let mut acts = vec![
                        QuickActionKind::FontDropdown,
                        QuickActionKind::FontSizeDec,
                        QuickActionKind::FontSizeInc,
                        QuickActionKind::FormatBold,
                        QuickActionKind::FormatItalic,
                        QuickActionKind::FormatUnderline,
                        QuickActionKind::FormatStrike,
                    ];
                    let quick_color_count = self.config.pen_colors.len().min(10);
                    for ci in 0..quick_color_count {
                        acts.push(QuickActionKind::TextColor(ci));
                    }
                    acts.push(QuickActionKind::Copy);
                    acts.push(QuickActionKind::Cut);
                    acts.push(QuickActionKind::Paste);
                    if mcp_on {
                        acts.push(QuickActionKind::AskAi);
                    }
                    return Some((
                        anchor,
                        acts,
                        QuickActionContext::InsertField {
                            page_index: self.controller.page_index,
                        },
                    ));
                }
            }
        }

        // 3. Focused field actions:
        //    - `[= Calculate]` when a math field ends with `=`
        //    - `[Revert Ink]` when a field was created via `To Text` / `To Math` (`handwritten_source.is_some()`)
        if !self.pointer_left_down && !self.controller.is_dragging_field() {
            if let Some(fid) = &self.controller.focused_field {
                if let Some(f) = self
                    .doc
                    .pages
                    .get(self.controller.page_index)
                    .and_then(|p| p.find_field(fid))
                {
                    let mut acts = Vec::new();
                    if f.field_type != FieldType::Checkbox && (f.is_math || f.has_math_content()) {
                        if crate::engine::math_eval::expression_ends_with_equals(&f.value) {
                            acts.push(QuickActionKind::Calculate);
                        } else if crate::engine::math_eval::is_solvable_math_equation(&f.value) {
                            acts.push(QuickActionKind::Solve);
                        }
                        if f.plot.is_some() {
                            acts.push(QuickActionKind::PlotZoomOut);
                            acts.push(QuickActionKind::PlotZoomIn);
                            acts.push(QuickActionKind::HidePlot);
                        } else if crate::engine::math_eval::is_plottable_math_expression(&f.value) {
                            acts.push(QuickActionKind::Plot);
                        }
                    }
                    if f.handwritten_source.as_ref().is_some_and(|s| !s.is_empty()) {
                        acts.push(QuickActionKind::RevertInk);
                    }
                    if !acts.is_empty() {
                        let tl = vp.page_to_screen_in_doc(
                            &self.doc,
                            self.controller.page_index,
                            Point::new(f.rect.x, f.rect.y),
                        );
                        let br = vp.page_to_screen_in_doc(
                            &self.doc,
                            self.controller.page_index,
                            Point::new(f.rect.right(), f.rect.bottom()),
                        );
                        let anchor = Rect::from_points(tl, br);
                        return Some((
                            anchor,
                            acts,
                            QuickActionContext::FieldActions {
                                page_index: self.controller.page_index,
                                field_id: f.id.clone(),
                            },
                        ));
                    }
                }
            }
        }

        // Note: Hovering an unselected text box NEVER shows Highlight/Quick Actions!
        // Quick Action Bar ONLY appears on active text selections, Insert selections, or Select ink marquees.
        None
    }

    /// Attempts to handle a click/tap on modals, top Find bar, Stamp Editor, slim Left Tool Rail,
    /// Right Inspector, HSV color picker, Snip menu, Quick Actions, margin guide strip, or `...` pill.
    /// Returns `true` if the click hit a UI control and should NOT be forwarded to the canvas.
    fn try_handle_ui_click(&mut self, screen_pt: Point, qh: &QueueHandle<Self>) -> bool {
        // 0000-diff. Top PDF Diff Mode toolbar (`Side-by-Side | Overlay | Text Diff | Prev | Next | Close`)
        if self.diff_session.is_some() {
            let left_r = if !self.config.vim_mode && !self.controller.toolbar_folded {
                left_rail_panel_and_tab_rects(self.width as f32, self.height as f32, false)
                    .0
                    .right()
            } else {
                24.0
            };
            let right_l = if !self.config.vim_mode && !self.controller.right_panel_popped_out {
                let (rp, _) = right_inspector_panel_and_tab_rects(
                    self.width as f32,
                    self.height as f32,
                    self.controller.right_panel_folded,
                    self.controller.right_panel_width,
                    false,
                    self.controller.right_panel_float_size,
                );
                if self.controller.right_panel_folded {
                    self.width as f32 - 24.0
                } else {
                    rp.x
                }
            } else {
                self.width as f32
            };
            let (tb_rect, hits) = diff_toolbar_hit_rects(self.width as f32, left_r, right_l);
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    DiffToolbarHit::ModeSideBySide => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.view_mode = DiffViewMode::SideBySide;
                        }
                    }
                    DiffToolbarHit::ModeOverlay => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.view_mode = DiffViewMode::Overlay;
                        }
                    }
                    DiffToolbarHit::ModeTextDiff => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.view_mode = DiffViewMode::TextDiff;
                        }
                    }
                    DiffToolbarHit::PrevChange => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.jump_prev_change();
                        }
                    }
                    DiffToolbarHit::NextChange => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.jump_next_change();
                        }
                    }
                    DiffToolbarHit::Close => {
                        self.apply_command(AppCommand::CloseDiff, qh);
                        return true;
                    }
                }
                self.request_redraw(qh);
                return true;
            }
            if tb_rect.contains_point(screen_pt) {
                return true;
            }
        }

        // 0000-qs. Centered Fuzzy Quick Switcher / Cross-Document Folder Search modal (#15)
        if self.controller.quick_switcher_open {
            let is_folder = self.controller.quick_switcher_tab == QuickSwitcherTab::FolderSearch;
            let filtered_files = if is_folder {
                Vec::new()
            } else {
                filter_quick_switcher_files(
                    &self.controller.quick_switcher_files,
                    &self.controller.quick_switcher_query,
                )
            };
            let item_count = if is_folder {
                self.controller.folder_search_hits.len()
            } else {
                filtered_files.len()
            };
            let (modal, hits) = quick_switcher_hit_rects(
                self.width as f32,
                self.height as f32,
                item_count,
                self.controller.quick_switcher_scroll,
                is_folder,
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    QuickSwitcherHit::TabFiles => {
                        self.controller.quick_switcher_tab = QuickSwitcherTab::Files;
                        self.controller.quick_switcher_selected = 0;
                        self.controller.quick_switcher_scroll = 0;
                    }
                    QuickSwitcherHit::TabFolderSearch => {
                        self.controller.quick_switcher_tab = QuickSwitcherTab::FolderSearch;
                        self.controller.quick_switcher_selected = 0;
                        self.controller.quick_switcher_scroll = 0;
                        if !self.controller.quick_switcher_query.trim().is_empty() {
                            let q = self.controller.quick_switcher_query.clone();
                            self.apply_command(AppCommand::StartFolderSearch { query: q }, qh);
                            return true;
                        }
                    }
                    QuickSwitcherHit::Close => {
                        self.controller.quick_switcher_open = false;
                    }
                    QuickSwitcherHit::Row(idx) => {
                        if is_folder {
                            if let Some(h) = self.controller.folder_search_hits.get(idx).cloned() {
                                self.controller.quick_switcher_open = false;
                                self.apply_command(
                                    AppCommand::OpenFileAtLocation {
                                        path: h.path,
                                        page_index: Some(h.page_index),
                                        rect: h.rect,
                                    },
                                    qh,
                                );
                                return true;
                            }
                        } else if let Some(item) = filtered_files.get(idx) {
                            let path = item.path.clone();
                            self.controller.quick_switcher_open = false;
                            self.apply_command(
                                AppCommand::OpenFileAtLocation {
                                    path,
                                    page_index: None,
                                    rect: None,
                                },
                                qh,
                            );
                            return true;
                        }
                    }
                }
                self.sync_text_input();
                self.request_redraw(qh);
                return true;
            }
            if !modal.contains_point(screen_pt) {
                self.controller.quick_switcher_open = false;
                self.sync_text_input();
                self.request_redraw(qh);
            }
            return true;
        }

        // 0000-sign. Centered Vector Signing Pad & Saved Signatures modal (#20)
        if self.controller.signature_pad_open {
            let (modal, canvas_r, hits) = signature_pad_modal_hit_rects(
                self.width as f32,
                self.height as f32,
                self.signatures.signatures.len(),
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    SignaturePadHit::Canvas => {
                        let local = Point::new(
                            (screen_pt.x - canvas_r.x).clamp(0.0, canvas_r.w),
                            (screen_pt.y - canvas_r.y).clamp(0.0, canvas_r.h),
                        );
                        let raw_p = if self.using_stylus {
                            self.stylus.pressure
                        } else {
                            0.65
                        };
                        let curved_p =
                            crate::model::eval_pressure_curve(raw_p, self.config.pressure_curve);
                        self.signing_pad_drawing = true;
                        self.signing_pad_stabilizer = Some(local);
                        self.controller.signature_pad_name_focused = false;
                        self.controller.signature_pad_active_stroke = Some(Stroke {
                            id: 0,
                            page_index: 0,
                            tool: StrokeTool::Pen,
                            style: crate::model::StrokeStyle::Solid,
                            color: self.controller.signature_pad_color,
                            base_width: 2.3,
                            points: vec![StrokePoint::new(local.x, local.y, curved_p, 0.0, 0.0)],
                            layer_id: 0,
                        });
                    }
                    SignaturePadHit::ColorChip(idx) => {
                        self.controller.signature_pad_color = SIGNATURE_PAD_COLORS[idx];
                    }
                    SignaturePadHit::Clear => {
                        self.controller.signature_pad_strokes.clear();
                        self.controller.signature_pad_active_stroke = None;
                    }
                    SignaturePadHit::NameInput => {
                        self.controller.signature_pad_name_focused = true;
                    }
                    SignaturePadHit::Save => {
                        if !self.controller.signature_pad_strokes.is_empty() {
                            let name = if self.controller.signature_pad_name.trim().is_empty() {
                                format!("Signature {}", self.signatures.signatures.len() + 1)
                            } else {
                                self.controller.signature_pad_name.trim().to_string()
                            };
                            let strokes = std::mem::take(&mut self.controller.signature_pad_strokes);
                            self.controller.signature_pad_name.clear();
                            self.apply_command(AppCommand::SaveSignature { name, strokes }, qh);
                            return true;
                        }
                    }
                    SignaturePadHit::PlaceTodayDate => {
                        self.controller.signature_pad_open = false;
                        let center = self.viewport_center_page_point();
                        self.apply_command(
                            AppCommand::PlaceTodayDate {
                                page_index: self.controller.page_index,
                                center,
                            },
                            qh,
                        );
                        return true;
                    }
                    SignaturePadHit::Close => {
                        self.controller.signature_pad_open = false;
                        self.signing_pad_drawing = false;
                        self.controller.signature_pad_active_stroke = None;
                    }
                    SignaturePadHit::PlaceSaved(idx) => {
                        if let Some(sig) = self.signatures.signatures.get(idx).cloned() {
                            self.controller.signature_pad_open = false;
                            let center = self.viewport_center_page_point();
                            self.apply_command(
                                AppCommand::PlaceSignature {
                                    page_index: self.controller.page_index,
                                    center,
                                    signature: sig,
                                },
                                qh,
                            );
                            return true;
                        }
                    }
                    SignaturePadHit::DeleteSaved(idx) => {
                        self.apply_command(AppCommand::DeleteSignature { index: idx }, qh);
                        return true;
                    }
                }
                self.sync_text_input();
                self.request_redraw(qh);
                return true;
            }
            if !modal.contains_point(screen_pt) {
                self.controller.signature_pad_open = false;
                self.signing_pad_drawing = false;
                self.controller.signature_pad_active_stroke = None;
                self.sync_text_input();
                self.request_redraw(qh);
            }
            return true;
        }

        // 0000. Centered `<|>` Split-Pane Resize Lever / Divider
        if self.hit_test_split_divider(screen_pt) {
            self.dragging_split_divider = true;
            self.sync_os_pointer_cursor(screen_pt);
            self.request_redraw(qh);
            return true;
        }

        // 0000a. Inline Cropped-Edge Restore-vs-Expand choice popover (clicking outside cancels cleanly)
        if let Some((c_page, c_edge, _c_delta)) = self.controller.crop_choice_popover_state() {
            if let Some((_panel, hits)) = crop_choice_popover_hit_rects(
                self.viewport(),
                &self.doc,
                c_page,
                c_edge,
                self.width as f32,
                self.height as f32,
                self.controller.toolbar_folded,
                true,
                self.config.show_right_bar,
                self.controller.right_panel_folded,
                self.controller.right_panel_width,
                self.controller.right_panel_popped_out,
                self.controller.right_panel_float_size,
            ) {
                if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                    self.controller.apply_crop_choice(&mut self.doc, hit.action);
                    self.clamp_pan();
                    self.request_redraw(qh);
                    return true;
                }
            }
            self.controller.cancel_crop_choice();
            self.request_redraw(qh);
            return true;
        }

        // 0000a2. Floating Multi-Layer Annotations panel (`LAYERS`)
        if self.controller.layers_panel_open {
            let (panel, hits) = layers_panel_hit_rects(
                self.width as f32,
                self.height as f32,
                self.controller.toolbar_folded,
                true,
                self.config.show_right_bar,
                self.controller.right_panel_folded,
                self.controller.right_panel_width,
                self.controller.right_panel_popped_out,
                self.controller.right_panel_float_size,
                &self.doc,
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                let cmd = self
                    .controller
                    .handle_layers_panel_hit(&mut self.doc, hit.action);
                self.apply_command(cmd, qh);
                return true;
            }
            if panel.contains_point(screen_pt) {
                return true;
            }
        }

        // 0000b. Waybar-style clickable document tabs in the bottom statusline
        if screen_pt.y >= self.height as f32 - STATUSLINE_HEIGHT && !self.tabs.is_empty() {
            let doc_tabs = self.build_doc_tabs_display();
            let tab_hits = statusline_tab_hit_rects(
                &self.canvas.font_atlas,
                self.width as f32,
                self.height as f32,
                to_render_mode(self.controller.mode),
                self.controller.text_box_normal,
                self.save_status.label(),
                &doc_tabs,
            );
            if let Some(hit) = tab_hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                self.switch_to_tab(hit.tab_index, qh);
                return true;
            }
        }

        // 000. Close-Application Save Confirmation modal
        if self.controller.close_confirm_open {
            let (panel, hits) = close_confirm_hit_rects(self.width as f32, self.height as f32);
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                self.controller.close_confirm_open = false;
                match hit.action {
                    CloseConfirmHit::SavePdf => {
                        self.apply_command(
                            AppCommand::CloseApp {
                                save_pdf: true,
                                save_sidecar: true,
                            },
                            qh,
                        );
                    }
                    CloseConfirmHit::SaveDraft => {
                        self.apply_command(
                            AppCommand::CloseApp {
                                save_pdf: false,
                                save_sidecar: true,
                            },
                            qh,
                        );
                    }
                    CloseConfirmHit::DontSave => {
                        self.apply_command(
                            AppCommand::CloseApp {
                                save_pdf: false,
                                save_sidecar: false,
                            },
                            qh,
                        );
                    }
                    CloseConfirmHit::Cancel => {
                        self.request_redraw(qh);
                    }
                }
                return true;
            }
            if !panel.contains_point(screen_pt) {
                self.controller.close_confirm_open = false;
                self.request_redraw(qh);
            }
            return true;
        }

        // 00a. Interactive Pressure Curve modal popup (opened from `:settings`)
        if self.controller.pressure_curve_open {
            let (panel, graph, hits) = pressure_curve_modal_hit_rects(
                self.width as f32,
                self.height as f32,
                self.config.pressure_curve,
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    PressureCurveHit::ControlPoint(idx) => {
                        self.controller.pressure_curve_dragging = Some(idx);
                    }
                    PressureCurveHit::Graph => {
                        let nx = ((screen_pt.x - graph.x) / graph.w.max(1.0)).clamp(0.0, 1.0);
                        let ny =
                            (1.0 - (screen_pt.y - graph.y) / graph.h.max(1.0)).clamp(0.0, 1.0);
                        let d0 = (nx - self.config.pressure_curve[0])
                            .hypot(ny - self.config.pressure_curve[1]);
                        let d1 = (nx - self.config.pressure_curve[2])
                            .hypot(ny - self.config.pressure_curve[3]);
                        let idx = if d0 <= d1 { 0 } else { 1 };
                        if idx == 0 {
                            self.config.pressure_curve[0] = nx;
                            self.config.pressure_curve[1] = ny;
                        } else {
                            self.config.pressure_curve[2] = nx;
                            self.config.pressure_curve[3] = ny;
                        }
                        self.controller.pressure_curve_dragging = Some(idx);
                    }
                    PressureCurveHit::PresetSoft => {
                        self.config.pressure_curve = PRESSURE_CURVE_SOFT;
                        let _ = self.config.save_default();
                    }
                    PressureCurveHit::PresetLinear => {
                        self.config.pressure_curve = PRESSURE_CURVE_LINEAR;
                        let _ = self.config.save_default();
                    }
                    PressureCurveHit::PresetFirm => {
                        self.config.pressure_curve = PRESSURE_CURVE_FIRM;
                        let _ = self.config.save_default();
                    }
                    PressureCurveHit::Done | PressureCurveHit::Close => {
                        self.controller.pressure_curve_open = false;
                        self.controller.pressure_curve_dragging = None;
                        let _ = self.config.save_default();
                    }
                }
                self.request_redraw(qh);
                return true;
            }
            if !panel.contains_point(screen_pt) {
                self.controller.pressure_curve_open = false;
                self.controller.pressure_curve_dragging = None;
                let _ = self.config.save_default();
                self.request_redraw(qh);
            }
            return true;
        }

        // 00b. Non-Vim Bookmark Rename / Add modal
        if self.controller.bookmark_editor_open {
            let (panel, hits) = bookmark_editor_hit_rects(self.width as f32, self.height as f32);
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    BookmarkEditorHit::Save => {
                        let name = self.controller.bookmark_editor_name.trim().to_string();
                        let edit_idx = self.controller.bookmark_editor_index.take();
                        self.controller.bookmark_editor_open = false;
                        if let Some(idx) = edit_idx {
                            if !name.is_empty() && self.doc.rename_bookmark(idx, name.clone()) {
                                self.controller
                                    .set_toast(format!("Renamed bookmark to '{}'", name));
                            }
                        } else {
                            let lbl = if name.is_empty() {
                                format!("Page {}", self.controller.page_index + 1)
                            } else {
                                name
                            };
                            self.doc.add_bookmark(self.controller.page_index, lbl.clone());
                            self.controller.set_toast(format!("Added bookmark '{}'", lbl));
                        }
                        self.sync_text_input();
                        self.request_redraw(qh);
                    }
                    BookmarkEditorHit::Delete => {
                        let edit_idx = self.controller.bookmark_editor_index.take();
                        self.controller.bookmark_editor_open = false;
                        if let Some(idx) = edit_idx {
                            self.doc.remove_bookmark(idx);
                            self.controller.set_toast("Deleted bookmark");
                        }
                        self.sync_text_input();
                        self.request_redraw(qh);
                    }
                    BookmarkEditorHit::Cancel => {
                        self.controller.bookmark_editor_open = false;
                        self.controller.bookmark_editor_index = None;
                        self.sync_text_input();
                        self.request_redraw(qh);
                    }
                }
                return true;
            }
            if !panel.contains_point(screen_pt) {
                self.controller.bookmark_editor_open = false;
                self.controller.bookmark_editor_index = None;
                self.sync_text_input();
                self.request_redraw(qh);
            }
            return true;
        }

        // 00. Inline Stamp Creator / Editor modal (name + 16 monochrome outline icons)
        if self.controller.stamp_editor_open {
            let (panel, hits) = stamp_editor_hit_rects(
                self.width as f32,
                self.height as f32,
                self.controller.stamp_editor_index.is_some(),
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    StampEditorHit::Icon(ic) => {
                        self.controller.stamp_editor_icon = ic;
                        self.request_redraw(qh);
                    }
                    StampEditorHit::Save => {
                        let name = if self.controller.stamp_editor_name.trim().is_empty() {
                            "Stamp".to_string()
                        } else {
                            self.controller.stamp_editor_name.trim().to_string()
                        };
                        let icon = self.controller.stamp_editor_icon;
                        let edit_idx = self.controller.stamp_editor_index;
                        self.controller.stamp_editor_open = false;
                        if let Some(index) = edit_idx {
                            self.apply_command(AppCommand::UpdateStamp { index, name, icon }, qh);
                        } else {
                            self.apply_command(
                                AppCommand::SaveSelectionAsStamp { name, icon },
                                qh,
                            );
                        }
                    }
                    StampEditorHit::Delete => {
                        if let Some(index) = self.controller.stamp_editor_index {
                            self.controller.stamp_editor_open = false;
                            self.apply_command(AppCommand::DeleteStamp { index }, qh);
                        }
                    }
                    StampEditorHit::Cancel => {
                        self.controller.stamp_editor_open = false;
                        self.sync_text_input();
                        self.request_redraw(qh);
                    }
                }
                return true;
            }
            if !panel.contains_point(screen_pt) {
                self.controller.stamp_editor_open = false;
                self.sync_text_input();
                self.request_redraw(qh);
            }
            return true;
        }

        // 0. Native Installed Font Family Popdown Menu (intercepts clicks cleanly when open)
        if self.font_dropdown_open {
            if let Some(anchor) = self.font_dropdown_anchor {
                let (panel, hits) = font_dropdown_hit_rects(
                    self.width as f32,
                    self.height as f32,
                    anchor,
                    &self.font_dropdown_families,
                    self.font_dropdown_scroll,
                );
                if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                    match hit.action {
                        FontDropdownHit::PickFamily(idx) => {
                            if let Some(fam) = self.font_dropdown_families.get(idx).cloned() {
                                self.controller.set_text_font_family(
                                    &mut self.doc,
                                    &mut self.config,
                                    fam.clone(),
                                );
                                self.controller.set_toast(format!("Font: {fam}"));
                            }
                            self.font_dropdown_open = false;
                            self.request_redraw(qh);
                            return true;
                        }
                        FontDropdownHit::Close => {
                            self.font_dropdown_open = false;
                            self.request_redraw(qh);
                            return true;
                        }
                    }
                }
                if !panel.contains_point(screen_pt) {
                    self.font_dropdown_open = false;
                    self.request_redraw(qh);
                    return true;
                }
                return true;
            } else {
                self.font_dropdown_open = false;
            }
        }

        // 0a. Top Floating Find Bar (`Ctrl+F` / Find button / `/`) with live exact-character results
        if self.controller.search_input_active {
            let total_hits = self.controller.search_hits.len();
            let win_rows = total_hits.min(3);
            let win_start = self
                .controller
                .search_hit_idx
                .saturating_sub(1)
                .min(total_hits.saturating_sub(win_rows));
            let (panel, hits) = find_bar_hit_rects(
                self.primary_logical_width() as f32,
                self.height as f32,
                win_rows,
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    FindBarHit::Prev => {
                        if total_hits > 0 {
                            let prev = if self.controller.search_hit_idx == 0 {
                                total_hits - 1
                            } else {
                                self.controller.search_hit_idx - 1
                            };
                            let cmd = self.controller.jump_to_search_index(prev);
                            self.apply_command(cmd, qh);
                        }
                    }
                    FindBarHit::Next => {
                        if total_hits > 0 {
                            let next = (self.controller.search_hit_idx + 1) % total_hits;
                            let cmd = self.controller.jump_to_search_index(next);
                            self.apply_command(cmd, qh);
                        }
                    }
                    FindBarHit::Close => {
                        self.controller.search_input_active = false;
                        self.controller.search_query.clear();
                        self.controller.search_hits.clear();
                        self.controller.search_hit_idx = 0;
                        self.sync_text_input();
                        self.request_redraw(qh);
                    }
                    FindBarHit::Result(row_idx) => {
                        let cmd = self.controller.jump_to_search_index(win_start + row_idx);
                        self.apply_command(cmd, qh);
                    }
                }
                return true;
            }
            if panel.contains_point(screen_pt) {
                return true;
            }
        }
        // 0. Interactive `:help` modal overlay
        if self.controller.help_open {
            let close_btn = help_close_hit_rect(self.width as f32, self.height as f32);
            if close_btn.contains_point(screen_pt) {
                self.controller.help_open = false;
                self.request_redraw(qh);
                return true;
            }
            // Clicking outside the centered help panel closes it
            let usable_h = (self.height as f32 - STATUSLINE_HEIGHT).max(120.0);
            let panel_w = (self.width as f32 - 48.0).min(720.0).max(240.0);
            let panel_h = (self.height as f32 - 64.0)
                .min(620.0)
                .min((usable_h - 16.0).max(120.0))
                .max(160.0);
            let panel = crate::model::Rect::new(
                ((self.width as f32 - panel_w) * 0.5).max(8.0),
                ((usable_h - panel_h) * 0.5).max(8.0),
                panel_w,
                panel_h,
            );
            if !panel.contains_point(screen_pt) {
                self.controller.help_open = false;
                self.request_redraw(qh);
            }
            return true;
        }

        // 0b. `:pages` Page Organizer modal
        if self.controller.pages_open {
            let (panel, hits) = page_org_hit_rects(
                self.primary_logical_width() as f32,
                self.height as f32,
                self.doc.page_count(),
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    PageOrgHit::Jump(i) => {
                        self.controller.pages_selected = i;
                        self.controller.page_index = i;
                        self.controller.pages_open = false;
                        self.apply_command(AppCommand::PageChanged { page_index: i }, qh);
                    }
                    PageOrgHit::RotateCcw(i) => {
                        self.controller.pages_selected = i;
                        if let Some(pg) = self.doc.pages.get(i) {
                            let old_deg = pg.rotation_deg;
                            let new_deg = (old_deg + 270) % 360;
                            self.doc.execute(UndoAction::RotatePage {
                                page_index: i,
                                old_deg,
                                new_deg,
                            });
                            self.controller
                                .set_toast(format!("Page {} rotated to {} deg", i + 1, new_deg));
                        }
                        self.request_redraw(qh);
                    }
                    PageOrgHit::RotateCw(i) => {
                        self.controller.pages_selected = i;
                        if let Some(pg) = self.doc.pages.get(i) {
                            let old_deg = pg.rotation_deg;
                            let new_deg = (old_deg + 90) % 360;
                            self.doc.execute(UndoAction::RotatePage {
                                page_index: i,
                                old_deg,
                                new_deg,
                            });
                            self.controller
                                .set_toast(format!("Page {} rotated to {} deg", i + 1, new_deg));
                        }
                        self.request_redraw(qh);
                    }
                    PageOrgHit::InsertAfter(i) => {
                        let new_idx = self.doc.insert_blank_page(
                            (i + 1).min(self.doc.page_count()),
                            None,
                            None,
                            crate::model::PageGuide::Blank,
                        );
                        self.controller.pages_selected = new_idx;
                        self.controller
                            .set_toast(format!("Inserted blank page {}", new_idx + 1));
                        self.request_redraw(qh);
                    }
                    PageOrgHit::Delete(i) => {
                        match self.doc.delete_blank_page(i) {
                            Ok(()) => {
                                if self.controller.page_index >= self.doc.page_count()
                                    && self.doc.page_count() > 0
                                {
                                    self.controller.page_index = self.doc.page_count() - 1;
                                }
                                self.controller.set_toast("Deleted blank page");
                            }
                            Err(e) => self.controller.set_toast(e),
                        }
                        self.request_redraw(qh);
                    }
                    PageOrgHit::Close => {
                        self.controller.pages_open = false;
                        self.request_redraw(qh);
                    }
                }
                return true;
            }
            if !panel.contains_point(screen_pt) {
                self.controller.pages_open = false;
                self.request_redraw(qh);
            }
            return true;
        }

        // 0c. `:stamps` Reusable Stamps & Signatures popover
        if self.controller.stamps_open {
            let all_stamps = self.stamps.all_stamps();
            let (panel, hits) = stamp_popover_hit_rects(
                self.primary_logical_width() as f32,
                self.height as f32,
                all_stamps.len(),
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    StampHit::Pick(i) => {
                        if let Some(tpl) = all_stamps.get(i).cloned() {
                            self.controller
                                .set_toast(format!("Click page to place stamp '{}'", tpl.name));
                            self.controller.active_stamp = Some(tpl);
                            self.controller.stamps_open = false;
                        }
                        self.request_redraw(qh);
                    }
                    StampHit::SaveCurrent => {
                        self.controller.stamps_open = false;
                        let name = format!("Stamp {}", self.stamps.custom.len() + 1);
                        self.controller.open_new_stamp_editor(name);
                        self.sync_text_input();
                        self.request_redraw(qh);
                    }
                    StampHit::Close => {
                        self.controller.stamps_open = false;
                        self.request_redraw(qh);
                    }
                }
                return true;
            }
            if !panel.contains_point(screen_pt) {
                self.controller.stamps_open = false;
                self.request_redraw(qh);
            }
            return true;
        }

        // 0d. Floating Snip Action Strip `[Copy PNG | Place Right | Ask AI | X]`
        if let Some((sp_idx, sp_rect)) = self.controller.pending_snip {
            if let Some((_panel, hits)) =
                snip_menu_hit_rects(self.viewport(), &self.doc, sp_idx, sp_rect)
            {
                if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                    match hit.action {
                        SnipMenuHit::CopyPng => {
                            if let Some((_, _, png_bytes, _, _)) = self.pending_snip_png.clone() {
                                self.set_clipboard_png(png_bytes, qh);
                                self.controller.set_toast("Copied snipped PNG to clipboard");
                            }
                            self.controller.pending_snip = None;
                            self.pending_snip_png = None;
                            self.request_redraw(qh);
                        }
                        SnipMenuHit::PlaceRight => {
                            self.place_pending_snip_right();
                            self.controller.pending_snip = None;
                            self.pending_snip_png = None;
                            self.request_redraw(qh);
                        }
                        SnipMenuHit::NewPageWith => {
                            self.place_pending_snip_new_page();
                            self.controller.pending_snip = None;
                            self.pending_snip_png = None;
                            self.sync_text_input();
                            self.request_redraw(qh);
                        }
                        SnipMenuHit::AskAi => {
                            self.controller.pending_snip = None;
                            self.pending_snip_png = None;
                            self.controller.prepare_ask_ai_for_snippet(
                                sp_idx,
                                "Analyze the snipped figure/region on this page",
                            );
                            self.sync_text_input();
                            self.request_redraw(qh);
                        }
                        SnipMenuHit::Cancel => {
                            self.controller.pending_snip = None;
                            self.pending_snip_png = None;
                            self.request_redraw(qh);
                        }
                    }
                    return true;
                }
            }
        }

        // 0e. Slim 1-column Photoshop-style Left Tool Rail (all tools + non-duplicated doc actions)
        {
            let (lr_panel, lr_tab, lr_hits) = left_rail_hit_rects(
                self.width as f32,
                self.height as f32,
                self.controller.toolbar_folded,
            );
            if let Some(hit) = lr_hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    LeftRailAction::ToggleFold => {
                        self.controller.toolbar_folded = !self.controller.toolbar_folded;
                        self.request_redraw(qh);
                    }
                    LeftRailAction::Tool(t) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.controller.mode = AppMode::Pen;
                        let app_tool = from_render_tool(t);
                        let cmd = self.controller.handle_palette_hit(
                            &mut self.config,
                            AppPaletteHit::Tool(app_tool),
                        );
                        if app_tool == AppPenTool::Geometry && self.controller.geometry_tool.is_none() {
                            self.controller
                                .activate_geometry_tool(&self.doc, crate::model::GeometryToolKind::Ruler);
                        }
                        self.sync_text_input();
                        self.apply_command(cmd, qh);
                    }
                    LeftRailAction::Save => {
                        self.handle_right_bar_click(RightBarAction::Save, qh)
                    }
                    LeftRailAction::Undo => {
                        self.handle_right_bar_click(RightBarAction::Undo, qh)
                    }
                    LeftRailAction::Redo => {
                        self.handle_right_bar_click(RightBarAction::Redo, qh)
                    }
                    LeftRailAction::Find => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.handle_right_bar_click(RightBarAction::Search, qh)
                    }
                    LeftRailAction::Split => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        self.handle_right_bar_click(RightBarAction::Split, qh)
                    }
                    LeftRailAction::InvertPaper => {
                        self.handle_right_bar_click(RightBarAction::InvertPaper, qh)
                    }
                    LeftRailAction::Rotate => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        self.handle_right_bar_click(RightBarAction::Rotate, qh)
                    }
                    LeftRailAction::Layers => {
                        self.controller.layers_panel_open = !self.controller.layers_panel_open;
                        self.request_redraw(qh);
                    }
                    LeftRailAction::Revert => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        self.handle_right_bar_click(RightBarAction::Revert, qh)
                    }
                    LeftRailAction::Settings => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        self.handle_right_bar_click(RightBarAction::Settings, qh)
                    }
                    LeftRailAction::Help => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        self.handle_right_bar_click(RightBarAction::Help, qh)
                    }
                }
                return true;
            }
            if lr_panel.contains_point(screen_pt) || lr_tab.contains_point(screen_pt) {
                return true;
            }
        }

        // 0f. Full-Height Docked / Pop-Out Right Inspector (Shapes, Colors, Width, Stamps, Pages, TOC)
        if self.config.show_right_bar {
            let (rp_panel, rp_tab, rp_hits) = right_inspector_hit_rects_for_tool(
                self.width as f32,
                self.height as f32,
                self.controller.right_panel_folded,
                self.controller.right_panel_width,
                self.controller.right_panel_popped_out,
                self.controller.right_panel_float_size,
                self.controller.right_section_weights,
                self.active_palette_color_count(),
                self.signatures.signatures.len() + self.stamps.all_stamps().len(),
                self.doc.page_count(),
                self.controller.pages_scroll,
                self.doc.bookmarks.len(),
                &self.outline,
                &self.controller.marks,
                self.controller.toc_scroll,
                to_render_tool(self.controller.effective_pen_tool()),
            );
            if let Some(hit) = rp_hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    RightInspectorHit::ToggleFold => {
                        self.controller.right_panel_folded = !self.controller.right_panel_folded;
                        if self.controller.right_panel_folded && self.controller.color_picker_open {
                            self.controller.cancel_color_picker(&mut self.config);
                        }
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::TogglePopOut => {
                        self.controller.right_panel_popped_out =
                            !self.controller.right_panel_popped_out;
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::CloseApp => {
                        self.request_app_close(qh);
                    }
                    RightInspectorHit::ResizeLeftEdge => {
                        self.dragging_right_width = true;
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::ResizeCorner => {
                        self.dragging_right_corner =
                            Some((screen_pt, self.controller.right_panel_float_size));
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::SectionSplitter(idx) => {
                        self.dragging_section_splitter =
                            Some((idx, screen_pt.y, self.controller.right_section_weights));
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::Shape(sh) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.controller.mode = AppMode::Pen;
                        let cmd = self.controller.handle_palette_hit(
                            &mut self.config,
                            AppPaletteHit::Tool(AppPenTool::Shape(sh)),
                        );
                        self.sync_text_input();
                        self.apply_command(cmd, qh);
                    }
                    RightInspectorHit::ToggleShapeFill => {
                        self.controller.shape_filled = !self.controller.shape_filled;
                        if !self.controller.selected_shapes.is_empty() {
                            self.controller.batch_toggle_shape_fill_selected(
                                &mut self.doc,
                                self.controller.shape_filled,
                            );
                        }
                        self.controller.set_toast(if self.controller.shape_filled {
                            "Shape Fill: On"
                        } else {
                            "Shape Fill: Off"
                        });
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::GeometryTool(gk) => {
                        self.controller.activate_geometry_tool(&self.doc, gk);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::GeometryHide => {
                        self.controller.hide_geometry_tool();
                        self.controller.set_toast("Hid Geometry Tool");
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::StrokeStyle(st) => {
                        self.controller.active_stroke_style = st;
                        if self.controller.focused_field.is_none()
                            && (!self.controller.selected_strokes.is_empty()
                                || !self.controller.selected_shapes.is_empty())
                        {
                            self.controller.batch_restyle_selected(&mut self.doc, st);
                        }
                        self.controller
                            .set_toast(format!("Stroke Style: {}", st.label()));
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::SelectMode(sm) => {
                        self.controller.select_mode = sm;
                        self.controller.set_toast(match sm {
                            crate::app::SelectMode::Rect => "Select: Rectangle",
                            crate::app::SelectMode::Lasso => "Select: Freeform Lasso",
                        });
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::SelectFlipH => {
                        self.controller.flip_selected_objects(&mut self.doc, true);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::SelectFlipV => {
                        self.controller.flip_selected_objects(&mut self.doc, false);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::SelectDuplicate => {
                        self.controller.duplicate_selected_objects(&mut self.doc);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::ColorIndex(idx) => {
                        let has_text_sel = self
                            .controller
                            .active_field_selection_range(&self.doc)
                            .is_some_and(|(lo, hi)| hi > lo);
                        let editing_text_field = self.controller.focused_field.is_some()
                            && matches!(self.controller.mode, AppMode::Insert | AppMode::Visual);
                        if (has_text_sel || editing_text_field)
                            && self.controller.pen_tool != AppPenTool::Highlighter
                        {
                            while self.config.pen_colors.len() <= idx {
                                self.config.pen_colors.push([255, 255, 255, 255]);
                            }
                            let col = self.config.pen_colors[idx];
                            self.controller.pen_color_idx = idx;
                            self.controller
                                .set_text_color(&mut self.doc, &mut self.config, col);
                            self.request_redraw(qh);
                        } else {
                            let cmd = self
                                .controller
                                .handle_palette_hit(&mut self.config, AppPaletteHit::ColorIndex(idx));
                            if self.controller.focused_field.is_none()
                                && (!self.controller.selected_strokes.is_empty()
                                    || !self.controller.selected_shapes.is_empty())
                            {
                                let col = if self.controller.pen_tool == AppPenTool::Highlighter {
                                    self.controller.active_hl_color(&self.config)
                                } else {
                                    self.controller.active_pen_color(&self.config)
                                };
                                self.controller.batch_recolor_selected(&mut self.doc, col);
                            }
                            self.apply_command(cmd, qh);
                        }
                    }
                    RightInspectorHit::OpenColorPicker => {
                        let cmd = self
                            .controller
                            .handle_palette_hit(&mut self.config, AppPaletteHit::OpenColorPicker);
                        self.apply_command(cmd, qh);
                    }
                    RightInspectorHit::Width(w) => {
                        let slot_idx = crate::render::canvas::PEN_PALETTE_WIDTHS
                            .iter()
                            .position(|pw| (*pw - w).abs() < 0.25)
                            .unwrap_or(1);
                        let max_idx = match self.controller.pen_tool {
                            AppPenTool::Eraser => self.config.eraser_radii.len().saturating_sub(1),
                            AppPenTool::Highlighter => {
                                self.config.highlighter_widths.len().saturating_sub(1)
                            }
                            _ => self.config.pen_widths.len().saturating_sub(1),
                        };
                        let idx = slot_idx.min(max_idx);
                        let cmd = self
                            .controller
                            .handle_palette_hit(&mut self.config, AppPaletteHit::WidthIndex(idx));
                        if self.controller.focused_field.is_none()
                            && (!self.controller.selected_strokes.is_empty()
                                || !self.controller.selected_shapes.is_empty())
                        {
                            let eff_w = self.controller.active_pen_width(&self.config);
                            self.controller.batch_rewidth_selected(&mut self.doc, eff_w);
                        }
                        self.apply_command(cmd, qh);
                    }
                    RightInspectorHit::WidthSlider => {
                        self.dragging_width_slider = Some(hit.rect);
                        self.apply_width_slider_at(hit.rect, screen_pt.x);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::FontDropdownToggle => {
                        self.toggle_font_dropdown(hit.rect);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::FormatBold => {
                        self.controller.toggle_text_bold(&mut self.doc, &mut self.config);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::FormatItalic => {
                        self.controller.toggle_text_italic(&mut self.doc, &mut self.config);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::FormatUnderline => {
                        self.controller.toggle_text_underline(&mut self.doc, &mut self.config);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::FormatStrikethrough => {
                        self.controller.toggle_text_strikethrough(&mut self.doc, &mut self.config);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::FontSizeDec => {
                        self.controller.step_text_font_size(&mut self.doc, &mut self.config, -1.0);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::FontSizeInc => {
                        self.controller.step_text_font_size(&mut self.doc, &mut self.config, 1.0);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::SignatureOpen => {
                        self.apply_command(AppCommand::OpenSignaturePad, qh);
                    }
                    RightInspectorHit::StampAdd => {
                        if self.controller.selected_strokes.is_empty()
                            && self.controller.selected_shapes.is_empty()
                        {
                            self.controller.set_toast(
                                "Select strokes or shapes with Select tool first, then click [+]",
                            );
                        } else {
                            let name = format!("Stamp {}", self.stamps.custom.len() + 1);
                            self.controller.open_new_stamp_editor(name);
                            self.sync_text_input();
                        }
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::StampPick(i) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        let sig_count = self.signatures.signatures.len();
                        if i < sig_count {
                            if let Some(sig) = self.signatures.signatures.get(i).cloned() {
                                self.controller.active_stamp = None;
                                self.controller.active_signature = Some(sig.clone());
                                self.controller.set_toast(format!(
                                    "Click page to place signature '{}' (auto-selects for resize)",
                                    sig.name
                                ));
                            }
                        } else if let Some(tpl) = self.stamps.all_stamps().get(i - sig_count).cloned()
                        {
                            self.controller.active_signature = None;
                            self.controller
                                .set_toast(format!("Click page to place stamp '{}'", tpl.name));
                            self.controller.active_stamp = Some(tpl);
                        }
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::StampEdit(i) => {
                        let sig_count = self.signatures.signatures.len();
                        if i < sig_count {
                            self.apply_command(AppCommand::OpenSignaturePad, qh);
                        } else if let Some(st) =
                            self.stamps.all_stamps().get(i - sig_count).cloned()
                        {
                            self.controller
                                .open_edit_stamp_editor(i - sig_count, st.name, st.icon);
                            self.sync_text_input();
                            self.request_redraw(qh);
                        }
                    }
                    RightInspectorHit::StampDelete(i) => {
                        let sig_count = self.signatures.signatures.len();
                        if i < sig_count {
                            self.apply_command(AppCommand::DeleteSignature { index: i }, qh);
                        } else {
                            self.apply_command(
                                AppCommand::DeleteStamp {
                                    index: i - sig_count,
                                },
                                qh,
                            );
                        }
                    }
                    RightInspectorHit::BookmarkAdd => {
                        self.controller.add_quick_bookmark(&mut self.doc);
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::BookmarkJump(i) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        if let Some(bm) = self.doc.bookmarks.get(i) {
                            let clamped = bm
                                .page_index
                                .min(self.doc.page_count().saturating_sub(1));
                            self.controller.page_index = clamped;
                            self.apply_command(
                                AppCommand::PageChanged {
                                    page_index: clamped,
                                },
                                qh,
                            );
                        }
                    }
                    RightInspectorHit::BookmarkEdit(i) => {
                        if let Some(bm) = self.doc.bookmarks.get(i).cloned() {
                            self.controller.open_bookmark_rename(i, bm.label);
                            self.sync_text_input();
                            self.request_redraw(qh);
                        }
                    }
                    RightInspectorHit::BookmarkDelete(i) => {
                        if self.doc.remove_bookmark(i) {
                            self.controller.set_toast("Deleted bookmark");
                        }
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::PageJump(i)
                    | RightInspectorHit::TocPage(i)
                    | RightInspectorHit::MarkPage(i) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        let clamped = i.min(self.doc.page_count().saturating_sub(1));
                        self.controller.page_index = clamped;
                        self.apply_command(AppCommand::PageChanged { page_index: clamped }, qh);
                    }
                    RightInspectorHit::PageRotateCcw(i) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        if let Some(pg) = self.doc.pages.get(i) {
                            let old_deg = pg.rotation_deg;
                            let new_deg = (old_deg + 270) % 360;
                            self.doc.execute(UndoAction::RotatePage {
                                page_index: i,
                                old_deg,
                                new_deg,
                            });
                            self.controller
                                .set_toast(format!("Page {} rotated to {} deg", i + 1, new_deg));
                        }
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::PageRotateCw(i) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        if let Some(pg) = self.doc.pages.get(i) {
                            let old_deg = pg.rotation_deg;
                            let new_deg = (old_deg + 90) % 360;
                            self.doc.execute(UndoAction::RotatePage {
                                page_index: i,
                                old_deg,
                                new_deg,
                            });
                            self.controller
                                .set_toast(format!("Page {} rotated to {} deg", i + 1, new_deg));
                        }
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::PageInsertAfter(i) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        let new_idx = self.doc.insert_blank_page(
                            (i + 1).min(self.doc.page_count()),
                            None,
                            None,
                            crate::model::PageGuide::Blank,
                        );
                        self.controller
                            .set_toast(format!("Inserted blank page {}", new_idx + 1));
                        self.request_redraw(qh);
                    }
                    RightInspectorHit::PageDelete(i) => {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        match self.doc.delete_blank_page(i) {
                            Ok(()) => {
                                if self.controller.page_index >= self.doc.page_count()
                                    && self.doc.page_count() > 0
                                {
                                    self.controller.page_index = self.doc.page_count() - 1;
                                }
                                self.controller.set_toast("Deleted blank page");
                            }
                            Err(e) => self.controller.set_toast(e),
                        }
                        self.request_redraw(qh);
                    }
                }
                return true;
            }
            if rp_panel.contains_point(screen_pt) || rp_tab.contains_point(screen_pt) {
                return true;
            }
        }

        // 1. Interactive `:settings` modal overlay
        if self.controller.settings_open {
            let hits = settings_hit_rects(
                self.width as f32,
                self.height as f32,
                AppController::SETTINGS_ROW_COUNT,
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    SettingsHitAction::Row(idx) => {
                        self.controller.settings_selected = idx;
                        let cmd = self.controller.apply_settings_row(
                            &mut self.doc,
                            &mut self.config,
                            idx,
                            1,
                        );
                        self.apply_command(cmd, qh);
                    }
                    SettingsHitAction::Save => {
                        let cmd = self.controller.save_settings_to_disk(&self.config);
                        self.apply_command(cmd, qh);
                    }
                    SettingsHitAction::Close => {
                        self.controller.settings_open = false;
                        self.request_redraw(qh);
                    }
                }
            } else {
                // Clicking outside the modal closes it cleanly
                self.controller.settings_open = false;
                self.request_redraw(qh);
            }
            return true;
        }

        // 1b. Interactive `:` command auto-suggestion popup
        if self.controller.mode == AppMode::Command {
            let suggestions = self.controller.command_suggestions_for_doc(&self.doc);
            if !suggestions.is_empty() {
                let hits = command_suggest_hit_rects(
                    self.width as f32,
                    self.height as f32,
                    suggestions.len(),
                );
                let visible = suggestions.len().min(10);
                let sel = self
                    .controller
                    .command_suggest_selected
                    .min(suggestions.len().saturating_sub(1));
                let window_start = if sel >= visible {
                    sel + 1 - visible
                } else {
                    0
                };
                if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                    let CommandSuggestHit::Item(row_idx) = hit.action;
                    let idx = (window_start + row_idx).min(suggestions.len() - 1);
                    let args_str = &suggestions[idx].1;
                    let is_pdf_pick = args_str == "[PDF]";
                    let takes_args = !args_str.is_empty() && !is_pdf_pick;
                    self.controller.apply_command_suggestion_for_doc(&self.doc, idx);
                    if !takes_args {
                        let line = std::mem::take(&mut self.controller.command_buffer);
                        self.controller.exit_to_idle();
                        let cmd = self.controller.execute_command_line_with_config(
                            &mut self.doc,
                            &mut self.config,
                            &line,
                        );
                        self.apply_command(cmd, qh);
                    } else {
                        self.request_redraw(qh);
                    }
                    return true;
                }
            }
        }

        // 1c. Inline margin-guide strip while dragging out page margins
        if let Some((pidx, edge)) = self.controller.active_margin_drag() {
            let edge_code = match edge {
                MarginEdge::Top => 0,
                MarginEdge::Right => 1,
                MarginEdge::Bottom => 2,
                MarginEdge::Left => 3,
            };
            if let Some((_panel, hits)) =
                margin_guide_strip_hit_rects(self.viewport(), &self.doc, pidx, edge_code)
            {
                if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                    self.controller
                        .set_page_margin_guide(&mut self.doc, pidx, hit.guide);
                    self.request_redraw(qh);
                    return true;
                }
            }
        }

        // 1d. Floating Quick Action Bar (`Copy`, `Cut`, `Paste`, `Highlight`, `Ask AI`)
        if let Some((anchor, acts, ctx)) = self.active_quick_actions() {
            if let Some((_bar_panel, hits)) =
                quick_action_bar_hit_rects(self.width as f32, self.height as f32, anchor, &acts)
            {
                if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                    match (hit.action, ctx) {
                        (QuickActionKind::Copy, QuickActionContext::TextSelection { text, .. }) => {
                            let n = text.chars().count();
                            self.set_clipboard_text(text, qh);
                            self.controller
                                .set_toast(format!("Copied {} chars to clipboard", n));
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::Copy, QuickActionContext::InsertField { .. }) => {
                            if let Some(val) = self.controller.focused_field_copy_text(&self.doc) {
                                let n = val.chars().count();
                                self.set_clipboard_text(val, qh);
                                self.controller
                                    .set_toast(format!("Copied {} chars to clipboard", n));
                                self.request_redraw(qh);
                            }
                        }
                        (QuickActionKind::Cut, QuickActionContext::InsertField { .. }) => {
                            if let Some(val) =
                                self.controller.cut_focused_field_selection(&mut self.doc)
                            {
                                self.set_clipboard_text(val, qh);
                                self.request_redraw(qh);
                            }
                        }
                        (QuickActionKind::Paste, QuickActionContext::InsertField { .. }) => {
                            self.apply_command(AppCommand::RequestPaste, qh);
                        }
                        (
                            QuickActionKind::Highlight,
                            QuickActionContext::TextSelection {
                                page_index, rects, ..
                            },
                        ) => {
                            self.controller
                                .highlight_rects(&mut self.doc, &self.config, page_index, &rects);
                            self.controller.text_selection = None;
                            self.request_redraw(qh);
                        }
                        (
                            QuickActionKind::AskAi,
                            QuickActionContext::TextSelection {
                                page_index, text, ..
                            },
                        ) => {
                            self.controller
                                .prepare_ask_ai_for_snippet(page_index, &text);
                            self.sync_text_input();
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::AskAi, QuickActionContext::InsertField { page_index, .. }) => {
                            let snippet = self
                                .controller
                                .focused_field_copy_text(&self.doc)
                                .unwrap_or_default();
                            self.controller
                                .prepare_ask_ai_for_snippet(page_index, &snippet);
                            self.sync_text_input();
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::ToText, QuickActionContext::InkSelection) => {
                            self.apply_command(AppCommand::ConvertSelectionInk { as_math: false }, qh);
                        }
                        (QuickActionKind::ToMath, QuickActionContext::InkSelection) => {
                            self.apply_command(AppCommand::ConvertSelectionInk { as_math: true }, qh);
                        }
                        (QuickActionKind::Calculate, QuickActionContext::InkSelection) => {
                            self.apply_command(AppCommand::CalculateSelectionInk, qh);
                        }
                        (QuickActionKind::Plot, QuickActionContext::InkSelection) => {
                            self.apply_command(AppCommand::PlotSelectionInk, qh);
                        }
                        (QuickActionKind::SaveStamp, QuickActionContext::InkSelection) => {
                            let name = format!("Stamp {}", self.stamps.custom.len() + 1);
                            self.controller.open_new_stamp_editor(name);
                            self.sync_text_input();
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::FontDropdown, QuickActionContext::InsertField { .. }) => {
                            self.toggle_font_dropdown(hit.rect);
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::FontSizeDec, QuickActionContext::InsertField { .. }) => {
                            self.controller.step_text_font_size(&mut self.doc, &mut self.config, -1.0);
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::FontSizeInc, QuickActionContext::InsertField { .. }) => {
                            self.controller.step_text_font_size(&mut self.doc, &mut self.config, 1.0);
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::FormatBold, QuickActionContext::InsertField { .. }) => {
                            self.controller.toggle_text_bold(&mut self.doc, &mut self.config);
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::FormatItalic, QuickActionContext::InsertField { .. }) => {
                            self.controller.toggle_text_italic(&mut self.doc, &mut self.config);
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::FormatUnderline, QuickActionContext::InsertField { .. }) => {
                            self.controller.toggle_text_underline(&mut self.doc, &mut self.config);
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::FormatStrike, QuickActionContext::InsertField { .. }) => {
                            self.controller.toggle_text_strikethrough(&mut self.doc, &mut self.config);
                            self.request_redraw(qh);
                        }
                        (QuickActionKind::TextColor(idx), QuickActionContext::InsertField { .. }) => {
                            while self.config.pen_colors.len() <= idx {
                                self.config.pen_colors.push([255, 255, 255, 255]);
                            }
                            let col = self.config.pen_colors[idx];
                            self.controller.pen_color_idx = idx;
                            self.controller
                                .set_text_color(&mut self.doc, &mut self.config, col);
                            self.request_redraw(qh);
                        }
                        (
                            QuickActionKind::Calculate,
                            QuickActionContext::FieldActions {
                                page_index,
                                field_id,
                            },
                        ) => {
                            self.apply_command(
                                AppCommand::CalculateMathField {
                                    page_index,
                                    field_id,
                                },
                                qh,
                            );
                        }
                        (
                            QuickActionKind::Solve,
                            QuickActionContext::FieldActions {
                                page_index,
                                field_id,
                            },
                        ) => {
                            self.apply_command(
                                AppCommand::SolveMathField {
                                    page_index,
                                    field_id,
                                },
                                qh,
                            );
                        }
                        (
                            QuickActionKind::Plot | QuickActionKind::HidePlot,
                            QuickActionContext::FieldActions {
                                page_index,
                                field_id,
                            },
                        ) => {
                            self.apply_command(
                                AppCommand::ToggleFieldPlot {
                                    page_index,
                                    field_id,
                                },
                                qh,
                            );
                        }
                        (
                            QuickActionKind::PlotZoomOut,
                            QuickActionContext::FieldActions {
                                page_index,
                                field_id,
                            },
                        ) => {
                            self.apply_command(
                                AppCommand::ZoomFieldPlot {
                                    page_index,
                                    field_id,
                                    factor: 1.6,
                                },
                                qh,
                            );
                        }
                        (
                            QuickActionKind::PlotZoomIn,
                            QuickActionContext::FieldActions {
                                page_index,
                                field_id,
                            },
                        ) => {
                            self.apply_command(
                                AppCommand::ZoomFieldPlot {
                                    page_index,
                                    field_id,
                                    factor: 0.625,
                                },
                                qh,
                            );
                        }
                        (
                            QuickActionKind::RevertInk,
                            QuickActionContext::FieldActions {
                                page_index,
                                field_id,
                            },
                        ) => {
                            self.apply_command(
                                AppCommand::RevertFieldToInk {
                                    page_index,
                                    field_id,
                                },
                                qh,
                            );
                        }
                        (
                            QuickActionKind::ImageOpacityDec,
                            QuickActionContext::PlacedImageSelection,
                        ) => {
                            if self.controller.adjust_selected_image_opacity(&mut self.doc, -0.10) {
                                self.request_redraw(qh);
                            }
                        }
                        (
                            QuickActionKind::ImageOpacityInc,
                            QuickActionContext::PlacedImageSelection,
                        ) => {
                            if self.controller.adjust_selected_image_opacity(&mut self.doc, 0.10) {
                                self.request_redraw(qh);
                            }
                        }
                        (
                            QuickActionKind::ImageOpacityLabel,
                            QuickActionContext::PlacedImageSelection,
                        ) => {
                            if self.controller.adjust_selected_image_opacity(&mut self.doc, 1.0) {
                                self.request_redraw(qh);
                            }
                        }
                        (
                            QuickActionKind::ImageCropToggle,
                            QuickActionContext::PlacedImageSelection,
                        ) => {
                            self.controller.image_crop_mode = !self.controller.image_crop_mode;
                            self.controller.set_toast(if self.controller.image_crop_mode {
                                "Image Crop ON — drag any of the 4 edge bars"
                            } else {
                                "Image Crop OFF"
                            });
                            self.request_redraw(qh);
                        }
                        (
                            QuickActionKind::ImageCropReset,
                            QuickActionContext::PlacedImageSelection,
                        ) => {
                            if self.controller.reset_selected_image_crop(&mut self.doc) {
                                self.request_redraw(qh);
                            }
                        }
                        (
                            QuickActionKind::ImageDelete,
                            QuickActionContext::PlacedImageSelection,
                        ) => {
                            self.controller.delete_selection(&mut self.doc);
                            self.request_redraw(qh);
                        }
                        _ => {}
                    }
                    return true;
                }
            }
        }

        // 2a. Inline HSV Color Picker popover (docked left of Right Inspector; Save persists, Cancel rolls back!)
        if !self.controller.right_panel_folded && self.controller.color_picker_open {
            let (panel, hits) = right_inspector_color_picker_hit_rects(
                self.width as f32,
                self.height as f32,
                self.controller.right_panel_width,
                self.controller.right_panel_popped_out,
                self.controller.right_panel_float_size,
            );
            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                match hit.action {
                    ColorPickerHit::SvSquare | ColorPickerHit::HueBar => {
                        self.dragging_picker = Some((hit.action, hit.rect));
                        self.apply_color_picker_drag(hit.action, hit.rect, screen_pt);
                        self.request_redraw(qh);
                    }
                    ColorPickerHit::Apply => {
                        self.controller.commit_color_picker(&self.config);
                        let has_text_sel = self
                            .controller
                            .active_field_selection_range(&self.doc)
                            .is_some_and(|(lo, hi)| hi > lo);
                        let editing_text_field = self.controller.focused_field.is_some()
                            && matches!(self.controller.mode, AppMode::Insert | AppMode::Visual);
                        if (has_text_sel || editing_text_field)
                            && self.controller.pen_tool != AppPenTool::Highlighter
                        {
                            let col = self.controller.active_pen_color(&self.config);
                            self.controller
                                .set_text_color(&mut self.doc, &mut self.config, col);
                        } else if self.controller.focused_field.is_none()
                            && (!self.controller.selected_strokes.is_empty()
                                || !self.controller.selected_shapes.is_empty())
                        {
                            let col = if self.controller.pen_tool == AppPenTool::Highlighter {
                                self.controller.active_hl_color(&self.config)
                            } else {
                                self.controller.active_pen_color(&self.config)
                            };
                            self.controller.batch_recolor_selected(&mut self.doc, col);
                        }
                        self.request_redraw(qh);
                    }
                    ColorPickerHit::Close => {
                        self.controller.cancel_color_picker(&mut self.config);
                        self.request_redraw(qh);
                    }
                }
                return true;
            }
            if panel.contains_point(screen_pt) {
                return true;
            }
            self.controller.cancel_color_picker(&mut self.config);
            self.request_redraw(qh);
            return true;
        }

        // 3. Clicking a field's bottom-right `...` overflow pill pins/toggles the Expanded Field View
        if matches!(self.controller.mode, AppMode::Normal | AppMode::Insert) {
            let vp = self.viewport();
            let (hit_page, _) = self.screen_to_page_hit(screen_pt);
            if let Some(pg) = self.doc.pages.get(hit_page) {
                for f in pg.active_fields() {
                    if f.value.is_empty() {
                        continue;
                    }
                    let tl = vp.page_to_screen_in_doc(
                        &self.doc,
                        hit_page,
                        Point::new(f.rect.x, f.rect.y),
                    );
                    let br = vp.page_to_screen_in_doc(
                        &self.doc,
                        hit_page,
                        Point::new(f.rect.right(), f.rect.bottom()),
                    );
                    let w = (br.x - tl.x).max(1.0);
                    let h = (br.y - tl.y).max(1.0);
                    let pill_w = 28.0_f32.min((w * 0.65).max(18.0));
                    let pill_h = 16.0_f32.min((h * 0.90).max(12.0));
                    let badge_rect = crate::model::Rect::new(
                        br.x - pill_w - 2.0,
                        br.y - pill_h - 2.0,
                        pill_w + 4.0,
                        pill_h + 4.0,
                    );
                    if badge_rect.contains_point(screen_pt) {
                        self.controller.toggle_pin_popover(hit_page, f.id.clone());
                        self.request_redraw(qh);
                        return true;
                    }
                }
            }
            if self.controller.pinned_popover_field.is_some() {
                self.controller.pinned_popover_field = None;
                self.request_redraw(qh);
            }
        }
        if screen_pt.y >= (self.height as f32 - STATUSLINE_HEIGHT).max(0.0) {
            return true;
        }
        false
    }

    fn request_redraw(&mut self, qh: &QueueHandle<Self>) {
        self.needs_redraw = true;
        if self.configured && !self.frame_in_flight {
            self.draw(qh);
        }
    }

    fn draw(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured || self.width == 0 || self.height == 0 {
            return;
        }
        // Fullscreen uses a 100% opaque canvas background; windowed uses configured alpha (default 50%)
        let effective_alpha = if self.is_fullscreen {
            1.0
        } else {
            self.config.background_alpha
        };
        self.theme.set_canvas_alpha(effective_alpha);
        self.sync_os_pointer_cursor(self.last_pointer_screen);

        let sf = self.scale_factor.max(1.0);
        let phys_w = ((self.width as f32 * sf).round() as u32).max(1);
        let phys_h = ((self.height as f32 * sf).round() as u32).max(1);
        let stride = phys_w as i32 * 4;

        // Empty-launch Welcome Launcher screen ("Open PDF" / "Create Note")
        if let Some(ref launcher) = self.launcher {
            let Ok((buffer, canvas_bytes)) = self.pool.create_buffer(
                phys_w as i32,
                phys_h as i32,
                stride,
                wl_shm::Format::Argb8888,
            ) else {
                return;
            };
            let damage = self.canvas.render_welcome_frame(
                canvas_bytes,
                phys_w,
                phys_h,
                sf,
                launcher,
                Some(self.last_pointer_screen),
                &self.theme,
            );
            let surface = self.window.wl_surface();
            if let Some(wp_vp) = &self.wp_viewport {
                surface.set_buffer_scale(1);
                wp_vp.set_destination(self.width as i32, self.height as i32);
            } else {
                surface.set_buffer_scale(sf.round().max(1.0) as i32);
            }
            surface.damage_buffer(damage.x, damage.y, damage.w, damage.h);
            surface.frame(qh, surface.clone());
            let _ = buffer.attach_to(surface);
            surface.commit();
            self.frame_in_flight = true;
            self.needs_redraw = false;
            return;
        }

        // Ensure ALL visible original PDF pages are rendered at crisp high-DPI native resolution
        // (zero-copy Arc sharing so cursor/pen frames NEVER clone 20-40 MB bitmaps!)
        let vp = self.viewport();
        let visible = vp.visible_pages(&self.doc);
        let target_dpi = (72.0 * self.controller.zoom * sf * 1.35).clamp(144.0, 432.0);
        let dpi_bucket =
            safe_dpi_bucket_for_visible(target_dpi, &visible, &self.doc, PRIMARY_TILE_CACHE_BYTES);

        let mut tile_arcs: Vec<(usize, Arc<RenderedImage>)> = Vec::with_capacity(visible.len());
        if let Some(ref pdf_eng) = self.pdf_engine.clone() {
            for &pidx in &visible {
                if let Some(pg) = self.doc.pages.get(pidx) {
                    if let PageKind::Original { orig_page_index } = pg.kind {
                        let key = TileKey {
                            orig_page_index,
                            dpi_bucket,
                        };
                        let arc = if let Some(existing) = self.tile_cache.get(key) {
                            existing
                        } else if let Some((_avail_dpi, fallback)) =
                            self.tile_cache.get_best_available(orig_page_index, dpi_bucket)
                        {
                            if !self.pinch.active {
                                self.request_async_tile(false, key, Arc::clone(pdf_eng));
                            }
                            fallback
                        } else {
                            let init_dpi = dpi_bucket.min(192);
                            let init_key = TileKey {
                                orig_page_index,
                                dpi_bucket: init_dpi,
                            };
                            if let Ok(img) = pdf_eng
                                .render_page(init_key.orig_page_index, init_key.dpi_bucket as f32)
                            {
                                let arc = self.tile_cache.insert(init_key, img);
                                if dpi_bucket > init_dpi && !self.pinch.active {
                                    self.request_async_tile(false, key, Arc::clone(pdf_eng));
                                }
                                arc
                            } else {
                                continue;
                            }
                        };
                        tile_arcs.push((pidx, arc));
                    }
                }
            }
            // Also attach any cached 96-192 DPI tile for the hovered Right Inspector `PAGES` thumbnail!
            if let Some((thumb_pidx, _)) = self.hovered_inspector_page {
                if !tile_arcs.iter().any(|(i, _)| *i == thumb_pidx) {
                    if let Some(pg) = self.doc.pages.get(thumb_pidx) {
                        if let PageKind::Original { orig_page_index } = pg.kind {
                            if let Some((_, existing)) =
                                self.tile_cache.get_best_available(orig_page_index, 96)
                            {
                                tile_arcs.push((thumb_pidx, existing));
                            } else {
                                let tkey = TileKey {
                                    orig_page_index,
                                    dpi_bucket: 96,
                                };
                                self.request_async_tile(false, tkey, Arc::clone(pdf_eng));
                            }
                        }
                    }
                }
            }
        }
        self.ensure_visible_page_links(&visible);
        let page_tiles: Vec<(usize, &[u8], u32, u32)> = tile_arcs
            .iter()
            .map(|(pidx, img)| (*pidx, img.rgba.as_slice(), img.width, img.height))
            .collect();

        let quick_action_data = self.active_quick_actions();
        let quick_actions_anchor = quick_action_data.as_ref().map(|(a, _, _)| *a);
        let quick_actions_slice: &[QuickActionKind] = quick_action_data
            .as_ref()
            .map_or(&[], |(_, acts, _)| acts.as_slice());

        let primary_w = self.primary_logical_width();
        let divider_active =
            self.dragging_split_divider || self.hit_test_split_divider(self.last_pointer_screen);
        // Reset "Saved" badge once subsequent edits make the document dirty again.
        if self.doc.dirty && self.save_status == SaveStatus::Saved {
            self.save_status = SaveStatus::Idle;
        }
        let doc_tabs = self.build_doc_tabs_display();
        let pending_vim_cmd = self.controller.pending_vim_cmd_display();
        let save_status_str = self.save_status.label();

        let (buffer, canvas_bytes) = match self.pool.create_buffer(
            phys_w as i32,
            phys_h as i32,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(pair) => pair,
            Err(_) => return,
        };

        let search_rects = self.controller.search_rects_on_current_page();
        let visible_search_matches = self.controller.search_matches_for_pages(&visible);
        let command_line = if self.controller.mode == AppMode::Command {
            Some(format!(":{}", self.controller.command_buffer))
        } else if self.controller.search_input_active {
            Some(format!("/{}", self.controller.search_query))
        } else {
            None
        };

        let settings_rows: Vec<SettingsDisplayRow> = if self.controller.settings_open {
            self.controller
                .settings_rows(&self.doc, &self.config)
                .into_iter()
                .map(|(label, value, hint)| SettingsDisplayRow { label, value, hint })
                .collect()
        } else {
            Vec::new()
        };

        let command_suggestions: Vec<CommandSuggestion> =
            if self.controller.mode == AppMode::Command {
                self.controller
                    .command_suggestions_for_doc(&self.doc)
                    .into_iter()
                    .map(|(name, usage, description)| CommandSuggestion {
                        name,
                        usage,
                        description,
                    })
                    .collect()
            } else {
                Vec::new()
            };
        let command_autofill: Option<String> = if self.controller.mode == AppMode::Command {
            self.controller.command_autofill_suffix_for_doc(&self.doc)
        } else {
            None
        };
        let help_lines: Vec<HelpDisplayLine> = if self.controller.help_open {
            AppController::help_lines()
                .into_iter()
                .map(|(is_heading, keys, description)| HelpDisplayLine {
                    is_heading,
                    keys: keys.to_string(),
                    description: description.to_string(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let pinned_popover = self
            .controller
            .pinned_popover_field
            .as_ref()
            .map(|(p, id)| (*p, id));
        let text_selection_page = self
            .controller
            .text_selection
            .as_ref()
            .filter(|s| !s.rects.is_empty())
            .map(|s| s.page_index);
        let text_selection_rects: &[crate::model::Rect] = self
            .controller
            .text_selection
            .as_ref()
            .map_or(&[], |s| s.rects.as_slice());

        let effective_tool = self.controller.effective_pen_tool();
        let pan_grab_active = self.controller.pan_grab_active
            || (self.controller.mode == AppMode::Pen && effective_tool == AppPenTool::Pan);
        let (palette_colors, active_color_idx): (&[[u8; 4]], usize) = match self.controller.pen_tool
        {
            AppPenTool::Highlighter => (&self.config.highlighter_colors, self.controller.hl_color_idx),
            _ => (&self.config.pen_colors, self.controller.pen_color_idx),
        };
        let active_margin_drag = self.controller.active_margin_drag().map(|(pidx, edge)| {
            let code = match edge {
                MarginEdge::Top => 0,
                MarginEdge::Right => 1,
                MarginEdge::Bottom => 2,
                MarginEdge::Left => 3,
            };
            (pidx, code)
        });

        let mut stamp_items: Vec<StampDisplayItem> = self
            .signatures
            .signatures
            .iter()
            .map(|sig| StampDisplayItem {
                name: sig.name.clone(),
                icon: crate::app::stamps::StampIcon::Pen,
            })
            .collect();
        stamp_items.extend(self.stamps.all_stamps().iter().map(|s| StampDisplayItem {
            name: s.name.clone(),
            icon: s.icon,
        }));
        let total_search_hits = self.controller.search_hits.len();
        let search_win_rows = total_search_hits.min(3);
        let search_win_start = self
            .controller
            .search_hit_idx
            .saturating_sub(1)
            .min(total_search_hits.saturating_sub(search_win_rows));
        let search_results: Vec<SearchHitDisplay> = if self.controller.search_input_active {
            (search_win_start..(search_win_start + search_win_rows))
                .map(|i| SearchHitDisplay {
                    page_index: self.controller.search_hits[i].page_index,
                    snippet: self.controller.search_hit_snippet(&self.doc, i),
                })
                .collect()
        } else {
            Vec::new()
        };
        let eff_lang = self.controller.effective_language(&self.doc, &self.config);
        let split_active = self.split_pane.is_some();

        let (active_text_fam, active_text_sz, active_bold, active_italic, active_underline, active_strike) =
            self.controller.active_text_style(&self.doc, &self.config);
        let render_state = RenderState {
            doc: &self.doc,
            page_index: self.controller.page_index,
            zoom: self.controller.zoom,
            pan_x: self.controller.pan_x,
            pan_y: self.controller.pan_y,
            scale_factor: sf,
            page_tiles: &page_tiles,
            mode: to_render_mode(self.controller.mode),
            focused_field: self.controller.focused_field.as_ref(),
            insert_cursor_char: self.controller.insert_cursor,
            insert_selection: self.controller.active_field_selection_range(&self.doc),
            pen_tool: to_render_tool(effective_tool),
            pen_color: self.controller.active_pen_color(&self.config),
            pen_width: self.controller.active_pen_width(&self.config),
            highlighter_color: self.controller.active_hl_color(&self.config),
            highlighter_width: self.controller.active_hl_width(&self.config),
            eraser_radius: self.controller.active_eraser_radius(&self.config),
            pressure_gamma: self.config.pressure_gamma,
            active_stroke: self.controller.active_stroke.as_ref(),
            draft_shape: self.controller.draft_shape.as_ref(),
            selection_rect: self.controller.selection_rect,
            selected_strokes: &self.controller.selected_strokes,
            selected_shapes: &self.controller.selected_shapes,
            hover_page_index: self.controller.hover_page_index,
            hover_pos: self.controller.hover_page_pos,
            hover_screen_pos: self.controller.hover_screen_pos,
            min_font_size_pt: self.config.min_font_size_pt,
            hint_labels: if self.controller.hint_mode {
                &self.controller.hint_labels
            } else {
                &[]
            },
            search_matches: &search_rects,
            text_selection_page,
            text_selection_rects,
            ime_preedit: self.controller.ime_preedit.as_deref(),
            pan_grab_active,
            palette_colors,
            active_color_idx,
            toolbar_folded: self.controller.toolbar_folded,
            toolbar_cols: self.controller.toolbar_cols,
            toolbar_color_rows: self.controller.toolbar_color_rows,
            toolbar_y_offset: self.controller.toolbar_y_offset,
            color_picker_open: if split_active {
                false
            } else {
                self.controller.color_picker_open
            },
            picker_hsv: (
                self.controller.picker_hue,
                self.controller.picker_sat,
                self.controller.picker_val,
            ),
            active_margin_drag,
            quick_actions_anchor,
            quick_actions: quick_actions_slice,
            command_line: command_line.as_deref(),
            command_suggestions: &command_suggestions,
            command_suggest_selected: self.controller.command_suggest_selected,
            command_autofill: command_autofill.as_deref(),
            status_toast: self.controller.status_toast.as_deref(),
            scan_status: &self.controller.scan_status,
            copen_open: self.controller.copen_open,
            copen_selected: self.controller.copen_selected,
            settings_open: self.controller.settings_open,
            settings_selected: self.controller.settings_selected,
            settings_rows: &settings_rows,
            help_open: self.controller.help_open,
            help_scroll: self.controller.help_scroll,
            help_lines: &help_lines,
            pinned_popover_field: pinned_popover,
            force_default_font: self.config.force_default_font,
            theme: &self.theme,
            extras: RenderExtras {
                invert_paper: self.controller.invert_paper,
                show_right_bar: !split_active && self.config.show_right_bar,
                vim_mode: self.config.vim_mode,
                toc_open: self.controller.toc_open,
                toc_scroll: self.controller.toc_scroll,
                outline: &self.outline,
                marks: &self.controller.marks,
                pages_open: self.controller.pages_open,
                pages_selected: self.controller.pages_selected,
                pages_scroll: self.controller.pages_scroll,
                stamps_open: self.controller.stamps_open,
                stamps_selected: self.controller.stamps_selected,
                stamps: &stamp_items,
                active_stamp_name: self
                    .controller
                    .active_signature
                    .as_ref()
                    .map(|s| s.name.as_str())
                    .or_else(|| self.controller.active_stamp.as_ref().map(|s| s.name.as_str())),
                stamp_editor_open: self.controller.stamp_editor_open,
                stamp_editor_is_edit: self.controller.stamp_editor_index.is_some(),
                stamp_editor_name: &self.controller.stamp_editor_name,
                stamp_editor_icon: self.controller.stamp_editor_icon,
                snip_draft_rect: self.controller.snip_draft_rect,
                pending_snip: self.controller.pending_snip,
                draft_field_rect: self.controller.draft_field_rect,
                check_language: eff_lang,
                split_active,
                is_active_pane: !self.split_focus_right,
                using_stylus: self.using_stylus,
                show_left_rail: true,
                right_panel_folded: self.controller.right_panel_folded,
                right_panel_width: self.controller.right_panel_width,
                right_panel_popped_out: self.controller.right_panel_popped_out,
                right_panel_float_size: self.controller.right_panel_float_size,
                right_section_weights: self.controller.right_section_weights,
                active_text_family: &active_text_fam,
                active_text_size_pt: active_text_sz,
                active_text_bold: active_bold,
                active_text_italic: active_italic,
                active_text_underline: active_underline,
                active_text_strikethrough: active_strike,
                font_dropdown_open: self.font_dropdown_open,
                font_dropdown_anchor: self.font_dropdown_anchor,
                font_dropdown_families: &self.font_dropdown_families,
                font_dropdown_scroll: self.font_dropdown_scroll,
                search_bar_open: self.controller.search_input_active,
                search_query: &self.controller.search_query,
                search_results: &search_results,
                search_selected: self.controller.search_hit_idx.saturating_sub(search_win_start),
                search_total_hits: total_search_hits,
                search_active_index: self.controller.search_hit_idx,
                search_page_matches: &visible_search_matches,
                close_confirm_open: self.controller.close_confirm_open,
                close_confirm_selected: self.controller.close_confirm_selected,
                bookmark_editor_open: self.controller.bookmark_editor_open,
                bookmark_editor_name: &self.controller.bookmark_editor_name,
                use_docked_chrome: true,
                text_box_normal: self.controller.text_box_normal,
                pending_vim_cmd: &pending_vim_cmd,
                pending_gap_insert_after: self.controller.pending_gap_insert_after,
                hovered_gap_after: self.hovered_gap_after,
                save_status: save_status_str,
                doc_tabs: &doc_tabs,
                hovered_link: self.hovered_link,
                select_mode: self.controller.select_mode,
                lasso_points: &self.controller.lasso_points,
                selected_objects_bbox: if (!self.controller.selected_strokes.is_empty()
                    || !self.controller.selected_shapes.is_empty()
                    || !self.controller.selected_placed_images.is_empty())
                    && self.controller.focused_field.is_none()
                {
                    self.controller.selected_objects_bbox(&self.doc)
                } else {
                    None
                },
                active_transform_angle_deg: self.controller.active_transform.as_ref().and_then(|tf| {
                    if tf.handle == crate::app::SelectionHandle::Rotate {
                        Some(tf.current_angle_deg)
                    } else {
                        None
                    }
                }),
                active_stroke_style: self.controller.active_stroke_style,
                shape_filled: self.controller.shape_filled,
                pressure_curve_open: self.controller.pressure_curve_open,
                pressure_curve: self.config.pressure_curve,
                geometry_tool: self.controller.geometry_tool,
                geometry_snap_readout: self.controller.geometry_snap_readout.as_deref(),
                laser_trails: &self.controller.laser_trails,
                laser_fade_alpha: self.controller.laser_fade_alpha,
                smart_spread: self.config.smart_spread,
                pending_crop_outward_preview: self.controller.pending_crop_outward_preview(),
                crop_choice_popover: self.controller.crop_choice_popover_state(),
                hovered_inspector_page: self.hovered_inspector_page,
                layers_panel_open: self.controller.layers_panel_open,
                renaming_layer_id: self.controller.renaming_layer_id,
                renaming_layer_text: &self.controller.renaming_layer_text,
                image_crop_mode: self.controller.image_crop_mode,
                selected_image_opacity_pct: self
                    .controller
                    .single_selected_placed_image(&self.doc)
                    .map(|im| (im.opacity.clamp(0.05, 1.0) * 100.0).round() as u8)
                    .unwrap_or(100),
                quick_switcher_open: self.controller.quick_switcher_open,
                quick_switcher_tab: self.controller.quick_switcher_tab,
                quick_switcher_query: &self.controller.quick_switcher_query,
                quick_switcher_selected: self.controller.quick_switcher_selected,
                quick_switcher_scroll: self.controller.quick_switcher_scroll,
                quick_switcher_files: &self.controller.quick_switcher_files,
                folder_search_hits: &self.controller.folder_search_hits,
                folder_search_in_progress: self.controller.folder_search_in_progress,
                signature_pad_open: self.controller.signature_pad_open,
                signature_pad_strokes: &self.controller.signature_pad_strokes,
                signature_pad_active_stroke: self.controller.signature_pad_active_stroke.as_ref(),
                signature_pad_color: self.controller.signature_pad_color,
                signature_pad_name: &self.controller.signature_pad_name,
                saved_signatures: &self.signatures.signatures,
            },
        };

        let damage = if let Some(ds) = self.diff_session.as_mut() {
            let p_idx = ds.page_index;
            let _ = ds.ensure_visual_diff(
                &self.doc,
                self.pdf_engine.as_deref(),
                p_idx,
                144.0,
            );
            let left_name = self
                .doc
                .pdf_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("A.pdf");
            let left_sz = self
                .doc
                .pages
                .get(p_idx)
                .map(|p| (p.effective_base_width(), p.effective_base_height()))
                .unwrap_or((595.0, 842.0));
            let right_sz = ds
                .other_doc
                .pages
                .get(p_idx)
                .map(|p| (p.effective_base_width(), p.effective_base_height()))
                .unwrap_or((595.0, 842.0));
            let diff_in = DiffRenderInput {
                view_mode: ds.view_mode,
                left_name,
                right_name: &ds.other_name,
                page_index: ds.page_index,
                page_count: ds.page_count,
                total_added: ds.total_added(),
                total_removed: ds.total_removed(),
                changed_pos: ds.changed_position(),
                zoom: ds.zoom,
                pan_x: ds.pan_x,
                pan_y: ds.pan_y,
                left_page_size_pt: left_sz,
                right_page_size_pt: right_sz,
                visual_diff: ds.get_cached_visual(p_idx),
                text_diff: ds.current_text_diff(),
            };
            self.canvas
                .render_diff_frame(canvas_bytes, phys_w, phys_h, &render_state, &diff_in)
        } else if let Some(sp) = self.split_pane.as_mut() {
            let left_w = ((primary_w as f32 * sf).round() as u32)
                .clamp(1, phys_w.saturating_sub(2).max(1));
            let right_w = phys_w.saturating_sub(left_w).max(1);
            let left_needed = (left_w as usize) * (phys_h as usize) * 4;
            let right_needed = (right_w as usize) * (phys_h as usize) * 4;
            if self.split_left_buf.len() != left_needed {
                self.split_left_buf.resize(left_needed, 0);
            }
            if self.split_right_buf.len() != right_needed {
                self.split_right_buf.resize(right_needed, 0);
            }
            self.canvas
                .render_frame(&mut self.split_left_buf, left_w, phys_h, &render_state);

            // Render right split pane sharing the EXACT active mode/tool/color/width + docked Right Inspector!
            let sp_doc: &Document = sp.doc.as_ref().unwrap_or(&self.doc);
            let sp_eng_opt: Option<Arc<PdfiumEngine>> =
                sp.pdf_engine.as_ref().or(self.pdf_engine.as_ref()).map(Arc::clone);
            let sp_vp = ViewportTransform::new_logical(
                right_w as f32 / sf,
                self.height as f32,
                sp.zoom,
                sp.pan_x,
                sp.pan_y,
            )
            .with_smart_spread(self.config.smart_spread);
            let sp_visible = sp_vp.visible_pages(sp_doc);
            let sp_dpi = safe_dpi_bucket_for_visible(
                (72.0 * sp.zoom * sf * 1.35).clamp(144.0, 432.0),
                &sp_visible,
                sp_doc,
                SPLIT_TILE_CACHE_BYTES,
            );
            let mut sp_arcs: Vec<(usize, Arc<RenderedImage>)> = Vec::new();
            let mut sp_async_keys: Vec<TileKey> = Vec::new();
            if let Some(ref sp_eng_arc) = sp_eng_opt {
                for &pidx in &sp_visible {
                    if let Some(pg) = sp_doc.pages.get(pidx) {
                        if let PageKind::Original { orig_page_index } = pg.kind {
                            let key = TileKey {
                                orig_page_index,
                                dpi_bucket: sp_dpi,
                            };
                            let arc = if let Some(ex) = sp.tile_cache.get(key) {
                                ex
                            } else if let Some((_avail, fallback)) =
                                sp.tile_cache.get_best_available(orig_page_index, sp_dpi)
                            {
                                if !self.pinch.active {
                                    sp_async_keys.push(key);
                                }
                                fallback
                            } else {
                                let init_dpi = sp_dpi.min(192);
                                let init_key = TileKey {
                                    orig_page_index,
                                    dpi_bucket: init_dpi,
                                };
                                if let Ok(img) =
                                    sp_eng_arc.render_page(orig_page_index, init_dpi as f32)
                                {
                                    let arc = sp.tile_cache.insert(init_key, img);
                                    if sp_dpi > init_dpi && !self.pinch.active {
                                        sp_async_keys.push(key);
                                    }
                                    arc
                                } else {
                                    continue;
                                }
                            };
                            sp_arcs.push((pidx, arc));
                        }
                    }
                }
                for key in sp_async_keys {
                    if self.pending_tile_renders.insert((true, key)) {
                        let eng = Arc::clone(sp_eng_arc);
                        let tx = self.bg_tx.clone();
                        std::thread::spawn(move || {
                            if let Ok(image) =
                                eng.render_page(key.orig_page_index, key.dpi_bucket as f32)
                            {
                                let _ = tx.send(BgMessage::TileRendered {
                                    is_right_split: true,
                                    key,
                                    image,
                                });
                            }
                        });
                    }
                }
            }
            let sp_search_matches = if sp.doc.is_none() {
                self.controller.search_matches_for_pages(&sp_visible)
            } else {
                Vec::new()
            };
            let sp_tiles: Vec<(usize, &[u8], u32, u32)> = sp_arcs
                .iter()
                .map(|(i, img)| (*i, img.rgba.as_slice(), img.width, img.height))
                .collect();
            let sp_state = RenderState {
                doc: sp_doc,
                page_index: sp.page_index,
                hover_page_index: sp.hover_page_index,
                zoom: sp.zoom,
                pan_x: sp.pan_x,
                pan_y: sp.pan_y,
                scale_factor: sf,
                page_tiles: &sp_tiles,
                mode: to_render_mode(self.controller.mode),
                focused_field: None,
                insert_cursor_char: 0,
                insert_selection: None,
                pen_tool: to_render_tool(effective_tool),
                pen_color: self.controller.active_pen_color(&self.config),
                pen_width: self.controller.active_pen_width(&self.config),
                highlighter_color: self.controller.active_hl_color(&self.config),
                highlighter_width: self.controller.active_hl_width(&self.config),
                eraser_radius: self.controller.active_eraser_radius(&self.config),
                pressure_gamma: self.config.pressure_gamma,
                active_stroke: sp.active_stroke.as_ref(),
                draft_shape: None,
                selection_rect: None,
                selected_strokes: &[],
                selected_shapes: &[],
                hover_pos: sp.hover_page_pos,
                hover_screen_pos: sp.hover_screen_pos,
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
                pan_grab_active: sp.pan_last.is_some(),
                palette_colors,
                active_color_idx,
                toolbar_folded: true,
                toolbar_cols: 3,
                toolbar_color_rows: 4,
                toolbar_y_offset: 0.0,
                color_picker_open: self.controller.color_picker_open,
                picker_hsv: (
                    self.controller.picker_hue,
                    self.controller.picker_sat,
                    self.controller.picker_val,
                ),
                active_margin_drag: None,
                quick_actions_anchor: None,
                quick_actions: &[],
                min_font_size_pt: self.config.min_font_size_pt,
                force_default_font: self.config.force_default_font,
                theme: &self.theme,
                extras: RenderExtras {
                    invert_paper: self.controller.invert_paper,
                    show_right_bar: self.config.show_right_bar,
                    vim_mode: self.config.vim_mode,
                    toc_open: self.controller.toc_open,
                    toc_scroll: self.controller.toc_scroll,
                    outline: &self.outline,
                    marks: &self.controller.marks,
                    pages_scroll: self.controller.pages_scroll,
                    stamps: &stamp_items,
                    active_stamp_name: self
                    .controller
                    .active_signature
                    .as_ref()
                    .map(|s| s.name.as_str())
                    .or_else(|| self.controller.active_stamp.as_ref().map(|s| s.name.as_str())),
                    check_language: eff_lang,
                    split_active: true,
                    is_active_pane: self.split_focus_right,
                    using_stylus: self.using_stylus,
                    show_left_rail: false,
                    right_panel_folded: self.controller.right_panel_folded,
                    right_panel_width: self.controller.right_panel_width,
                    right_panel_popped_out: self.controller.right_panel_popped_out,
                    right_panel_float_size: self.controller.right_panel_float_size,
                    right_section_weights: self.controller.right_section_weights,
                    active_text_family: &active_text_fam,
                    active_text_size_pt: active_text_sz,
                    active_text_bold: active_bold,
                    active_text_italic: active_italic,
                    active_text_underline: active_underline,
                    active_text_strikethrough: active_strike,
                    search_page_matches: &sp_search_matches,
                    use_docked_chrome: true,
                    smart_spread: self.config.smart_spread,
                    ..RenderExtras::default()
                },
            };
            sp.canvas
                .render_frame(&mut self.split_right_buf, right_w, phys_h, &sp_state);

            // Stitch left + right into Wayland SHM buffer and draw centered `<|>` resize lever!
            let dst_stride = phys_w as usize * 4;
            let l_bytes = left_w as usize * 4;
            let r_bytes = right_w as usize * 4;
            for row in 0..phys_h as usize {
                let d_row = row * dst_stride;
                canvas_bytes[d_row..d_row + l_bytes]
                    .copy_from_slice(&self.split_left_buf[row * l_bytes..(row + 1) * l_bytes]);
                canvas_bytes[d_row + l_bytes..d_row + l_bytes + r_bytes]
                    .copy_from_slice(&self.split_right_buf[row * r_bytes..(row + 1) * r_bytes]);
            }
            draw_split_divider_bgra(
                canvas_bytes,
                phys_w,
                phys_h,
                self.height as f32,
                primary_w as f32,
                sf,
                divider_active,
                &self.theme,
            );
            // Draw ONE unified full-width bottom statusline spanning completely from left to right
            // with zero seam at the split divider!
            let unified_status_state = if self.split_focus_right {
                RenderState {
                    doc: sp_doc,
                    page_index: sp.page_index,
                    zoom: sp.zoom,
                    ..render_state
                }
            } else {
                render_state
            };
            draw_statusline_full_width_bgra(
                canvas_bytes,
                phys_w,
                phys_h,
                self.width as f32,
                self.height as f32,
                sf,
                &self.canvas.font_atlas,
                &unified_status_state,
            );
            crate::render::DamageRect::full(phys_w, phys_h)
        } else {
            self.canvas
                .render_frame(canvas_bytes, phys_w, phys_h, &render_state)
        };

        let surface = self.window.wl_surface();
        if let Some(wp_vp) = &self.wp_viewport {
            surface.set_buffer_scale(1);
            wp_vp.set_destination(self.width as i32, self.height as i32);
        } else {
            surface.set_buffer_scale(sf.round().max(1.0) as i32);
        }
        surface.damage_buffer(damage.x, damage.y, damage.w, damage.h);
        surface.frame(qh, surface.clone());
        let _ = buffer.attach_to(surface);
        surface.commit();

        self.frame_in_flight = true;
        self.needs_redraw = false;
    }

    fn apply_command(&mut self, cmd: AppCommand, qh: &QueueHandle<Self>) {
        match cmd {
            AppCommand::None => {}
            AppCommand::Redraw => {
                self.request_redraw(qh);
            }
            AppCommand::PageChanged { page_index } => {
                if let Some(ref w) = self.ocr_worker {
                    w.prioritize(page_index);
                }
                self.scroll_focused_into_view();
                self.request_redraw(qh);
            }
            AppCommand::PanChanged => {
                self.clamp_pan();
                let active_page = self.viewport().closest_page_to_center(&self.doc);
                if active_page != self.controller.page_index {
                    self.controller.page_index = active_page;
                    self.ensure_scan_window(active_page);
                }
                self.request_redraw(qh);
            }
            AppCommand::FitPageWidth => {
                if let Some(pg) = self.doc.pages.get(self.controller.page_index) {
                    let avail_w = (self.primary_logical_width() as f32
                        - if self.controller.toolbar_folded { 24.0 } else { 52.0 }
                        - if self.controller.right_panel_folded || !self.config.show_right_bar {
                            24.0
                        } else {
                            self.controller.right_panel_width + 20.0
                        })
                    .max(180.0);
                    let page_w_px_at_1 = (pg.total_width() * (96.0 / 72.0)).max(100.0);
                    self.controller.zoom = (avail_w / page_w_px_at_1).clamp(0.35, 3.0);
                    self.controller.pan_x = 0.0;
                    self.clamp_pan();
                    self.controller.set_toast(format!(
                        "Fit page width ({}%)",
                        (self.controller.zoom * 100.0).round() as i32
                    ));
                }
                self.request_redraw(qh);
            }
            AppCommand::Save { force } => {
                self.start_background_save(force, false, qh);
            }
            AppCommand::Export {
                path,
                page_range,
                clean_copy,
            } => {
                let mut opts = self.build_export_options(true);
                opts.page_range = page_range;
                opts.clean_copy = clean_copy;
                match export_shareable_pdf_full(
                    &mut self.doc,
                    &path,
                    &opts,
                    Some(&self.canvas.font_atlas),
                ) {
                    Ok(_) => {
                        let tag = if clean_copy { " (clean copy)" } else { "" };
                        self.controller
                            .set_toast(format!("Exported {}{tag}", path.display()));
                    }
                    Err(e) => self.controller.set_toast(format!("Export failed: {e}")),
                }
                self.request_redraw(qh);
            }
            AppCommand::JumpToPageY { page_index, y_pt } => {
                let clamped = page_index.min(self.doc.page_count().saturating_sub(1));
                self.controller.page_index = clamped;
                let vp = self.viewport();
                let mut pan_y = vp.pan_y_for_page(&self.doc, clamped);
                if let Some(y) = y_pt {
                    let top_margin = self
                        .doc
                        .pages
                        .get(clamped)
                        .map(|p| p.margins.top)
                        .unwrap_or(0.0);
                    pan_y -= ((y + top_margin) * vp.scale() - 48.0).max(0.0);
                }
                self.controller.pan_y = pan_y;
                self.clamp_pan();
                self.ensure_scan_window(clamped);
                self.request_redraw(qh);
            }
            AppCommand::OpenExternalUri { uri } => {
                let lower = uri.to_ascii_lowercase();
                if lower.starts_with("http://")
                    || lower.starts_with("https://")
                    || lower.starts_with("mailto:")
                {
                    let _ = std::process::Command::new("xdg-open")
                        .arg(&uri)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                } else {
                    self.controller
                        .set_toast(format!("Blocked non-HTTP/mailto link: {uri}"));
                }
                self.request_redraw(qh);
            }
            AppCommand::SaveSession => {
                match self.save_session_state() {
                    Ok(()) => self
                        .controller
                        .set_toast(format!("Saved session ({} tab(s))", self.tabs.len())),
                    Err(e) => self.controller.set_toast(format!("Session save failed: {e}")),
                }
                self.request_redraw(qh);
            }
            AppCommand::Quit { force } => {
                if self.any_tab_dirty() && !force {
                    self.controller
                        .set_toast("Unsaved changes! Use :w, :wq, or :q!");
                    self.request_redraw(qh);
                } else if self.in_flight_saves > 0 && !force {
                    self.pending_exit_after_save = true;
                    self.controller
                        .set_toast("Waiting for background save to finish...");
                    self.request_redraw(qh);
                } else {
                    let _ = save_sidecar(&self.doc, true);
                    self.exit = true;
                }
            }
            AppCommand::SaveAndQuit => {
                self.start_background_save(false, true, qh);
            }
            AppCommand::CloseApp {
                save_pdf,
                save_sidecar: do_sidecar,
            } => {
                if save_pdf {
                    self.start_background_save(false, true, qh);
                } else if do_sidecar {
                    let _ = save_sidecar(&self.doc, true);
                    if self.in_flight_saves > 0 {
                        self.pending_exit_after_save = true;
                        self.request_redraw(qh);
                    } else {
                        self.exit = true;
                    }
                } else {
                    self.exit = true;
                }
            }
            AppCommand::TriggerRescan { page_index } => {
                let mut jobs = Vec::new();
                for (idx, pg) in self.doc.pages.iter().enumerate() {
                    if let Some(only) = page_index {
                        if idx != only {
                            continue;
                        }
                    }
                    if let PageKind::Original { orig_page_index } = pg.kind {
                        jobs.push((idx, orig_page_index, pg.base_width, pg.base_height));
                    }
                }
                if let Some(ref w) = self.ocr_worker {
                    w.enqueue_pages(jobs, self.controller.page_index);
                }
                self.request_redraw(qh);
            }
            AppCommand::RunAsk { pages, prompt } => {
                let ask_cfg = self.config.ask.clone();
                let bg_tx = self.bg_tx.clone();
                // Clone ONLY requested pages (keeping lightweight stubs at other indices so
                // 0-based page indices remain 100% identical without cloning 200+ pages!).
                let snapshot_pages: Vec<PageState> = self
                    .doc
                    .pages
                    .iter()
                    .enumerate()
                    .map(|(idx, pg)| {
                        if pages.contains(&idx) {
                            pg.clone()
                        } else {
                            PageState::new_original(0, pg.base_width, pg.base_height)
                        }
                    })
                    .collect();
                let snapshot = Document::new(
                    self.doc.pdf_path.clone(),
                    self.doc.orig_backup_path.clone(),
                    self.doc.sidecar_path.clone(),
                    snapshot_pages,
                    self.doc.orig_sha256,
                );
                thread::spawn(move || {
                    let res = run_ask_command(&ask_cfg, &snapshot, &pages, &prompt);
                    let _ = bg_tx.send(BgMessage::AskCompleted(res));
                });
                self.request_redraw(qh);
            }
            AppCommand::CopyToClipboard { text } => {
                self.set_clipboard_text(text, qh);
                self.sync_text_input();
                self.request_redraw(qh);
            }
            AppCommand::RequestPaste => {
                let in_text_context = self.controller.focused_field.is_some()
                    || self.controller.mode == AppMode::Insert
                    || self.controller.mode == AppMode::Command
                    || self.controller.search_input_active
                    || self.controller.pending_gap_insert_after.is_some();
                if self.copy_source.is_some() {
                    if !in_text_context {
                        if let Some(png) = self.clipboard_png.clone() {
                            self.handle_media_pasted(png, "image/png", None, qh);
                            return;
                        }
                    }
                    if !self.clipboard_text.is_empty() {
                        let pasted = self.clipboard_text.clone();
                        let next = self.controller.handle_ime_commit(&mut self.doc, &pasted);
                        self.apply_command(next, qh);
                    } else {
                        self.request_redraw(qh);
                    }
                } else {
                    self.request_external_clipboard_paste(!in_text_context);
                }
            }
            AppCommand::ReloadTheme => {
                self.theme = Theme::load_for_mode(self.config.theme_mode);
                let alpha = if self.is_fullscreen {
                    1.0
                } else {
                    self.config.background_alpha
                };
                self.theme.set_canvas_alpha(alpha);
                self.doc.bump_revision();
                self.request_redraw(qh);
            }
            AppCommand::RevertLastSave => {
                let path = self.doc.pdf_path.clone();
                match open_document(&path, &self.config) {
                    Ok((new_doc, new_eng)) => {
                        self.doc = new_doc;
                        self.pdf_engine = Some(new_eng);
                        self.tile_cache.clear();
                        self.controller.clear_all_selections();
                        self.controller.focused_field = None;
                        self.controller.page_index =
                            self.controller.page_index.min(self.doc.page_count().saturating_sub(1));
                        self.controller.set_toast("Reverted all changes since last save");
                    }
                    Err(e) => self.controller.set_toast(format!("Revert failed: {e}")),
                }
                self.request_redraw(qh);
            }
            AppCommand::RevertToOriginal => {
                let paths = match DocumentPaths::for_pdf(&self.doc.pdf_path) {
                    Ok(p) => p,
                    Err(e) => {
                        self.controller.set_toast(format!("Revert failed: {e}"));
                        self.request_redraw(qh);
                        return;
                    }
                };
                let Some(ref pdf_eng) = self.pdf_engine else {
                    self.controller.set_toast("No PDF open to revert");
                    self.request_redraw(qh);
                    return;
                };
                let fresh = build_fresh_document(
                    &paths,
                    &**pdf_eng,
                    self.doc.orig_sha256,
                    &self.config,
                );
                self.doc = fresh;
                self.doc.dirty = true;
                self.doc.bump_revision();
                let _ = save_sidecar(&self.doc, true);
                self.tile_cache.clear();
                self.controller.clear_all_selections();
                self.controller.focused_field = None;
                self.controller.page_index = 0;
                self.controller.set_toast("Restored original untouched PDF");
                self.ensure_scan_window(0);
                self.request_redraw(qh);
            }
            AppCommand::CaptureSnip { page_index, rect } => {
                if let Some((png_bytes, pw, ph)) = self.capture_snip_png(page_index, rect) {
                    self.pending_snip_png = Some((page_index, rect, png_bytes, pw, ph));
                    self.controller.set_toast("Snip ready: Copy PNG / Place Right / Ask AI");
                } else {
                    self.controller.pending_snip = None;
                    self.controller.set_toast("Snip region too small or outside page");
                }
                self.request_redraw(qh);
            }
            AppCommand::ConvertSelectionInk { as_math } => {
                let pidx = self.controller.page_index;
                let selected_ids = self.controller.selected_strokes.clone();
                let strokes: Vec<_> = self
                    .doc
                    .pages
                    .get(pidx)
                    .map(|pg| {
                        pg.strokes
                            .iter()
                            .filter(|s| selected_ids.contains(&s.id))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if strokes.is_empty() {
                    self.controller.set_toast("Select handwritten strokes first");
                } else {
                    match convert_strokes_to_field(pidx, &strokes, &*self.ocr_backend, as_math)
                    {
                        Ok(field) => {
                            let fid = field.id.clone();
                            let preview = field.value.clone();
                            self.doc.execute(UndoAction::ConvertInkToField {
                                page_index: pidx,
                                removed_strokes: strokes,
                                added_field: field,
                            });
                            self.controller.clear_all_selections();
                            // Switch back to Cursor tool so all text-box controls (Move, Resize,
                            // Delete, Auto-Expand, Click-to-Edit) are immediately active!
                            self.controller.pen_tool = AppPenTool::Cursor;
                            self.controller.focused_field = Some(fid);
                            self.controller.set_toast(format!(
                                "Converted handwriting -> \"{}\" (original stored)",
                                preview.chars().take(48).collect::<String>()
                            ));
                        }
                        Err(e) => self.controller.set_toast(format!("Conversion failed: {e}")),
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::CalculateSelectionInk => {
                let pidx = self.controller.page_index;
                let selected_ids = self.controller.selected_strokes.clone();
                let strokes: Vec<_> = self
                    .doc
                    .pages
                    .get(pidx)
                    .map(|pg| {
                        pg.strokes
                            .iter()
                            .filter(|s| selected_ids.contains(&s.id))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if strokes.is_empty() {
                    self.controller.set_toast("Select handwritten math ending with '=' first");
                } else {
                    match crate::engine::ink_convert::calculate_handwritten_ink_answer(
                        pidx,
                        &strokes,
                        &*self.ocr_backend,
                    ) {
                        Ok((field, detected_lhs, answer_latex)) => {
                            let fid = field.id.clone();
                            self.doc.execute(UndoAction::AddField {
                                page_index: pidx,
                                field,
                            });
                            self.controller.clear_all_selections();
                            self.controller.pen_tool = AppPenTool::Cursor;
                            self.controller.focused_field = Some(fid);
                            let preview: String =
                                format!("{detected_lhs} = {answer_latex}").chars().take(56).collect();
                            self.controller.set_toast(format!("Calculated: {preview}"));
                        }
                        Err(e) => {
                            self.controller.set_toast(format!("Calculate failed: {e}"));
                        }
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::PlotSelectionInk => {
                let pidx = self.controller.page_index;
                let selected_ids = self.controller.selected_strokes.clone();
                let strokes: Vec<_> = self
                    .doc
                    .pages
                    .get(pidx)
                    .map(|pg| {
                        pg.strokes
                            .iter()
                            .filter(|s| selected_ids.contains(&s.id))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                if strokes.is_empty() {
                    self.controller.set_toast("Select handwritten math strokes first");
                } else {
                    match convert_strokes_to_field(pidx, &strokes, &*self.ocr_backend, true) {
                        Ok(mut field) => {
                            let spec = crate::engine::math_eval::parse_plot_expressions(&field.value)
                                .and_then(|ps| ps.inline_domain)
                                .map(|(lo, hi)| crate::model::MathPlotSpec::with_x_range(lo, hi))
                                .unwrap_or_default();
                            field.plot = Some(spec);
                            field.is_math = true;
                            let page_w = self
                                .doc
                                .pages
                                .get(pidx)
                                .map(|p| p.total_width())
                                .unwrap_or(595.0);
                            let target_w = field.rect.w.max(250.0).min((page_w - 24.0).max(160.0));
                            let target_h = (field.rect.h.max(34.0) + 178.0).max(216.0);
                            let clamped_x = field.rect.x.min((page_w - target_w - 12.0).max(12.0));
                            field.rect = Rect::new(clamped_x, field.rect.y, target_w, target_h);
                            let fid = field.id.clone();
                            let preview = field.value.clone();
                            self.doc.execute(UndoAction::ConvertInkToField {
                                page_index: pidx,
                                removed_strokes: strokes,
                                added_field: field,
                            });
                            self.controller.clear_all_selections();
                            self.controller.pen_tool = AppPenTool::Cursor;
                            self.controller.focused_field = Some(fid);
                            self.controller.set_toast(format!(
                                "Plotted \"{}\" (click Revert Ink or Ctrl+Z to restore strokes)",
                                preview.chars().take(44).collect::<String>()
                            ));
                        }
                        Err(e) => self.controller.set_toast(format!("Plot conversion failed: {e}")),
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::SolveMathField {
                page_index,
                field_id,
            } => {
                let maybe_old = self
                    .doc
                    .pages
                    .get(page_index)
                    .and_then(|p| p.find_field(&field_id))
                    .map(|f| (f.value.clone(), f.user_modified, f.rect, f.field_type));
                if let Some((old_val, old_um, old_rect, ftype)) = maybe_old {
                    match crate::engine::math_eval::solve_field_equation(&old_val) {
                        Ok(new_val) => {
                            if self.controller.mode == AppMode::Insert {
                                self.controller.unfocus_text_field(&mut self.doc);
                                self.sync_text_input();
                            }
                            let mut actions = vec![UndoAction::SetFieldValue {
                                page_index,
                                field_id: field_id.clone(),
                                old_value: old_val.clone(),
                                new_value: new_val.clone(),
                                old_user_modified: old_um,
                            }];
                            let extra_chars = new_val
                                .chars()
                                .count()
                                .saturating_sub(old_val.chars().count());
                            if extra_chars > 0 {
                                let grow_w = (extra_chars as f32 * 8.2).clamp(32.0, 240.0);
                                let new_rect = Rect::new(
                                    old_rect.x,
                                    old_rect.y,
                                    (old_rect.w + grow_w).max(old_rect.w),
                                    old_rect.h,
                                );
                                actions.push(UndoAction::ModifyFieldGeometry {
                                    page_index,
                                    field_id: field_id.clone(),
                                    old_rect,
                                    new_rect,
                                    old_type: ftype,
                                    new_type: ftype,
                                    old_user_modified: old_um,
                                });
                            }
                            self.doc.execute(UndoAction::Batch(actions));
                            self.controller.focused_field = Some(field_id);
                            let preview: String = new_val.chars().take(56).collect();
                            self.controller.set_toast(format!("Solved: {preview}"));
                        }
                        Err(e) => {
                            self.controller.set_toast(format!("Solve failed: {e}"));
                        }
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::ToggleFieldPlot {
                page_index,
                field_id,
            } => {
                let maybe_old = self
                    .doc
                    .pages
                    .get(page_index)
                    .and_then(|p| p.find_field(&field_id))
                    .map(|f| {
                        (
                            f.value.clone(),
                            f.rect,
                            f.field_type,
                            f.plot.clone(),
                            f.is_math,
                            f.user_modified,
                        )
                    });
                if let Some((val, old_rect, ftype, old_plot, old_is_math, old_um)) = maybe_old {
                    if self.controller.mode == AppMode::Insert {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                    }
                    let page_w = self
                        .doc
                        .pages
                        .get(page_index)
                        .map(|p| p.total_width())
                        .unwrap_or(595.0);
                    let (new_plot, new_rect, msg) = if old_plot.is_some() {
                        let (hdr, _) = crate::render::plot::unified_plot_rects(old_rect);
                        let shrunk = Rect::new(
                            old_rect.x,
                            old_rect.y,
                            old_rect.w,
                            hdr.h.clamp(34.0, 56.0),
                        );
                        (None, shrunk, "Hid 2D plot (equation kept)")
                    } else {
                        let spec = crate::engine::math_eval::parse_plot_expressions(&val)
                            .and_then(|ps| ps.inline_domain)
                            .map(|(lo, hi)| crate::model::MathPlotSpec::with_x_range(lo, hi))
                            .unwrap_or_default();
                        let target_w = old_rect.w.max(250.0).min((page_w - 24.0).max(160.0));
                        let target_h = (old_rect.h.max(34.0) + 178.0).max(216.0);
                        let clamped_x = old_rect.x.min((page_w - target_w - 12.0).max(12.0));
                        let expanded = Rect::new(clamped_x, old_rect.y, target_w, target_h);
                        (
                            Some(spec),
                            expanded,
                            "Attached 2D plot (edit LaTeX to update live)",
                        )
                    };
                    self.doc.execute(UndoAction::Batch(vec![
                        UndoAction::SetFieldPlot {
                            page_index,
                            field_id: field_id.clone(),
                            old_plot,
                            new_plot,
                            old_is_math,
                            new_is_math: true,
                            old_user_modified: old_um,
                        },
                        UndoAction::ModifyFieldGeometry {
                            page_index,
                            field_id: field_id.clone(),
                            old_rect,
                            new_rect,
                            old_type: ftype,
                            new_type: ftype,
                            old_user_modified: old_um,
                        },
                    ]));
                    self.controller.focused_field = Some(field_id);
                    self.controller.set_toast(msg);
                }
                self.request_redraw(qh);
            }
            AppCommand::ZoomFieldPlot {
                page_index,
                field_id,
                factor,
            } => {
                let maybe_old = self
                    .doc
                    .pages
                    .get(page_index)
                    .and_then(|p| p.find_field(&field_id))
                    .and_then(|f| {
                        let p = f.plot.clone()?;
                        Some((p, f.is_math, f.user_modified))
                    });
                if let Some((old_spec, old_is_math, old_um)) = maybe_old {
                    let mut new_spec = old_spec.clone();
                    new_spec.zoom_by(factor);
                    self.doc.execute(UndoAction::SetFieldPlot {
                        page_index,
                        field_id: field_id.clone(),
                        old_plot: Some(old_spec),
                        new_plot: Some(new_spec.clone()),
                        old_is_math,
                        new_is_math: old_is_math,
                        old_user_modified: old_um,
                    });
                    self.controller.focused_field = Some(field_id);
                    self.controller.set_toast(format!(
                        "Plot domain: [{:.2}, {:.2}]",
                        new_spec.x_min, new_spec.x_max
                    ));
                }
                self.request_redraw(qh);
            }
            AppCommand::CalculateMathField {
                page_index,
                field_id,
            } => {
                let maybe_old = self
                    .doc
                    .pages
                    .get(page_index)
                    .and_then(|p| p.find_field(&field_id))
                    .map(|f| {
                        (
                            f.value.clone(),
                            f.user_modified,
                            f.rect,
                            f.field_type,
                            f.font_hint.clone(),
                            f.style_spans.clone(),
                            f.handwritten_source.is_some(),
                        )
                    });
                if let Some((old_val, old_um, old_rect, ftype, old_fh, old_spans, from_ink)) =
                    maybe_old
                {
                    match crate::engine::math_eval::evaluate_field_ending_with_equals(&old_val) {
                        Ok(new_val) => {
                            if self.controller.mode == AppMode::Insert {
                                self.controller.unfocus_text_field(&mut self.doc);
                                self.sync_text_input();
                            }
                            let mut actions = vec![UndoAction::SetFieldValue {
                                page_index,
                                field_id: field_id.clone(),
                                old_value: old_val.clone(),
                                new_value: new_val.clone(),
                                old_user_modified: old_um,
                            }];
                            // When calculating a handwritten math equation, render the answer in
                            // our bundled handwritten math font (`Excalifont`)!
                            if from_ink {
                                let mut new_fh = old_fh.clone().unwrap_or_else(|| {
                                    crate::model::FontHint::new(
                                        crate::model::FontFamilyHint::Sans,
                                        13.0,
                                        None,
                                    )
                                });
                                if new_fh.custom_family.is_none() {
                                    new_fh.custom_family = Some("Excalifont".to_string());
                                    actions.push(UndoAction::ModifyFieldStyle {
                                        page_index,
                                        field_id: field_id.clone(),
                                        old_font_hint: old_fh,
                                        new_font_hint: Some(new_fh),
                                        old_spans: old_spans.clone(),
                                        new_spans: old_spans,
                                        old_user_modified: old_um,
                                    });
                                }
                            }
                            // Widen the math box cleanly if the answer made the equation wider
                            let extra_chars = new_val
                                .chars()
                                .count()
                                .saturating_sub(old_val.chars().count());
                            if extra_chars > 0 {
                                let grow_w = (extra_chars as f32 * 8.5).clamp(24.0, 220.0);
                                let new_rect = Rect::new(
                                    old_rect.x,
                                    old_rect.y,
                                    (old_rect.w + grow_w).max(old_rect.w),
                                    old_rect.h,
                                );
                                actions.push(UndoAction::ModifyFieldGeometry {
                                    page_index,
                                    field_id: field_id.clone(),
                                    old_rect,
                                    new_rect,
                                    old_type: ftype,
                                    new_type: ftype,
                                    old_user_modified: old_um,
                                });
                            }
                            self.doc.execute(UndoAction::Batch(actions));
                            self.controller.focused_field = Some(field_id);
                            let preview: String = new_val.chars().take(56).collect();
                            self.controller.set_toast(format!("Calculated: {preview}"));
                        }
                        Err(e) => {
                            self.controller.set_toast(format!("Calculate failed: {e}"));
                        }
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::ToggleSplit { path } => {
                if self.split_pane.is_some() && path.is_none() {
                    self.split_pane = None;
                    self.split_focus_right = false;
                    self.split_ratio = 0.5;
                    self.dragging_split_divider = false;
                    self.split_left_buf.clear();
                    self.split_left_buf.shrink_to_fit();
                    self.split_right_buf.clear();
                    self.split_right_buf.shrink_to_fit();
                    self.controller.set_toast("Closed split pane");
                } else {
                    let (sp_doc, sp_eng) = if let Some(p) = path {
                        match open_document(&p, &self.config) {
                            Ok((d, e)) => (Some(d), Some(e)),
                            Err(e) => {
                                self.controller.set_toast(format!("Split open failed: {e}"));
                                self.request_redraw(qh);
                                return;
                            }
                        }
                    } else {
                        (None, None)
                    };
                    let sp_canvas = TinySkiaCanvas::with_default_font_path(
                        self.config.default_font.as_deref().map(Path::new),
                    );
                    self.split_pane = Some(SplitPaneState {
                        doc: sp_doc,
                        pdf_engine: sp_eng,
                        tile_cache: TileCache::new(SPLIT_TILE_CACHE_BYTES),
                        canvas: sp_canvas,
                        page_index: self.controller.page_index,
                        zoom: self.controller.zoom,
                        pan_x: 0.0,
                        pan_y: self.controller.pan_y,
                        hover_page_index: self.controller.page_index,
                        hover_page_pos: None,
                        hover_screen_pos: None,
                        active_stroke: None,
                        eraser_active: false,
                        pan_last: None,
                        left_down: false,
                    });
                    self.split_ratio = 0.5;
                    self.dragging_split_divider = false;
                    self.split_focus_right = false;
                    self.controller.set_toast("Opened split-pane view (:unsplit to close)");
                }
                self.request_redraw(qh);
            }
            AppCommand::SwitchSplitPane => {
                if self.split_pane.is_some() {
                    self.split_focus_right = !self.split_focus_right;
                    self.controller.set_toast(if self.split_focus_right {
                        "Focused right split pane"
                    } else {
                        "Focused left split pane"
                    });
                    self.request_redraw(qh);
                }
            }
            AppCommand::CloseSplit => {
                self.split_pane = None;
                self.split_focus_right = false;
                self.split_ratio = 0.5;
                self.dragging_split_divider = false;
                self.split_left_buf.clear();
                self.split_left_buf.shrink_to_fit();
                self.split_right_buf.clear();
                self.split_right_buf.shrink_to_fit();
                self.controller.set_toast("Closed split pane");
                self.request_redraw(qh);
            }
            AppCommand::MergePdf { path } => {
                let tmp_out = self.doc.pdf_path.with_extension("merged.pdf");
                match merge_pdf_files(&self.doc.orig_backup_path, &path, &tmp_out) {
                    Ok(total) => {
                        let _ = std::fs::rename(&tmp_out, &self.doc.pdf_path);
                        let _ = std::fs::copy(&self.doc.pdf_path, &self.doc.orig_backup_path);
                        if let Ok(new_eng) = PdfiumEngine::open(&self.doc.orig_backup_path) {
                            let old_n = self.doc.pages.len();
                            for idx in old_n..total {
                                let (w, h) = new_eng.page_size(idx).unwrap_or((595.0, 842.0));
                                self.doc.pages.push(PageState::new_original(idx, w, h));
                            }
                            self.pdf_engine = Some(Arc::new(new_eng));
                            self.tile_cache.clear();
                            self.doc.dirty = true;
                            self.doc.bump_revision();
                            self.controller
                                .set_toast(format!("Merged PDF — document now has {} pages", total));
                        }
                    }
                    Err(e) => self.controller.set_toast(format!("Merge failed: {e}")),
                }
                self.request_redraw(qh);
            }
            AppCommand::SplitPdf { pages, dest } => {
                match split_pdf_pages(&self.doc.orig_backup_path, &pages, &dest) {
                    Ok(n) => self.controller.set_toast(format!(
                        "Exported {} page(s) to {}",
                        n,
                        dest.display()
                    )),
                    Err(e) => self.controller.set_toast(format!("Split failed: {e}")),
                }
                self.request_redraw(qh);
            }
            AppCommand::RevertFieldToInk {
                page_index,
                field_id,
            } => {
                let maybe_revert = self
                    .doc
                    .pages
                    .get(page_index)
                    .and_then(|p| p.find_field(&field_id))
                    .and_then(|f| {
                        let src = f.handwritten_source.as_ref()?;
                        if src.is_empty() {
                            return None;
                        }
                        Some((f.clone(), src.clone()))
                    });
                if let Some((removed_field, restored_strokes)) = maybe_revert {
                    self.controller.unfocus_text_field(&mut self.doc);
                    self.doc.execute(UndoAction::RevertFieldToInk {
                        page_index,
                        removed_field,
                        restored_strokes,
                    });
                    self.controller
                        .set_toast("Reverted converted box back to handwritten ink");
                    self.sync_text_input();
                } else {
                    self.controller
                        .set_toast("No handwritten ink snapshot stored for this field");
                }
                self.request_redraw(qh);
            }
            AppCommand::OpenDocumentTab { path } => {
                let resolved = if path.is_absolute() {
                    path
                } else {
                    self.doc
                        .pdf_path
                        .parent()
                        .map(|d| d.join(&path))
                        .unwrap_or(path)
                };
                self.open_new_tab(&resolved, qh);
            }
            AppCommand::SwitchTabDelta { delta } => {
                if self.tabs.len() > 1 {
                    let len = self.tabs.len() as isize;
                    let target = ((self.active_tab as isize + delta).rem_euclid(len)) as usize;
                    self.switch_to_tab(target, qh);
                } else {
                    self.controller.set_toast("Only 1 open document buffer");
                    self.request_redraw(qh);
                }
            }
            AppCommand::SwitchTabIndex { index } => {
                if index < self.tabs.len() {
                    self.switch_to_tab(index, qh);
                } else {
                    self.controller.set_toast(format!(
                        "Buffer {} not found ({} open)",
                        index + 1,
                        self.tabs.len()
                    ));
                    self.request_redraw(qh);
                }
            }
            AppCommand::SwitchTabMatch { query } => {
                let ql = query.to_ascii_lowercase();
                let tabs_info = self.build_doc_tabs_display();
                if let Some(found) = tabs_info
                    .iter()
                    .find(|t| t.title.to_ascii_lowercase().contains(&ql))
                {
                    self.switch_to_tab(found.index, qh);
                } else {
                    self.controller
                        .set_toast(format!("No open buffer matching '{query}'"));
                    self.request_redraw(qh);
                }
            }
            AppCommand::CloseTab { force } => {
                self.close_current_tab(force, qh);
            }
            AppCommand::ListTabs => {
                let tabs_info = self.build_doc_tabs_display();
                let summary: Vec<String> = tabs_info
                    .iter()
                    .map(|t| {
                        let mark = if t.active { "%" } else { " " };
                        let dirty = if t.dirty { "+" } else { "" };
                        format!("{}{}:{}{}", t.index + 1, mark, t.title, dirty)
                    })
                    .collect();
                self.controller
                    .set_toast(format!("Buffers: {}", summary.join("  ")));
                self.request_redraw(qh);
            }
            AppCommand::SaveSelectionAsStamp { name, icon } => {
                let pidx = self.controller.page_index;
                if let Some(pg) = self.doc.pages.get(pidx) {
                    let sel_s: Vec<_> = pg
                        .strokes
                        .iter()
                        .filter(|s| self.controller.selected_strokes.contains(&s.id))
                        .cloned()
                        .collect();
                    let sel_sh: Vec<_> = pg
                        .shapes
                        .iter()
                        .filter(|sh| self.controller.selected_shapes.contains(&sh.id))
                        .cloned()
                        .collect();
                    if let Some(tpl) = crate::app::stamps::StampTemplate::from_selection(
                        name.clone(),
                        icon,
                        &sel_s,
                        &sel_sh,
                    ) {
                        self.stamps.add_custom(tpl);
                        let _ = self.stamps.save_default();
                        self.controller.set_toast(format!("Saved stamp '{}'", name));
                    } else {
                        self.controller
                            .set_toast("Select strokes or shapes with Select tool first");
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::UpdateStamp { index, name, icon } => {
                if self.stamps.update_stamp(index, name.clone(), icon) {
                    let _ = self.stamps.save_default();
                    self.controller.set_toast(format!("Updated stamp '{}'", name));
                }
                self.request_redraw(qh);
            }
            AppCommand::DeleteStamp { index } => {
                if self.stamps.remove_stamp(index) {
                    let _ = self.stamps.save_default();
                    self.controller.set_toast("Deleted stamp");
                }
                self.request_redraw(qh);
            }
            AppCommand::PlaceStamp {
                page_index,
                center,
                stamp,
            } => {
                let mut actions = Vec::new();
                let (strokes, shapes) =
                    stamp.instantiate_at(page_index, center, || self.doc.alloc_id());
                for stroke in strokes {
                    actions.push(UndoAction::AddStroke { page_index, stroke });
                }
                for shape in shapes {
                    actions.push(UndoAction::AddShape { page_index, shape });
                }
                if !actions.is_empty() {
                    self.doc.execute(UndoAction::Batch(actions));
                    self.controller
                        .set_toast(format!("Placed stamp '{}'", stamp.name));
                }
                self.request_redraw(qh);
            }
            AppCommand::ToggleSmartSpread => {
                self.config.smart_spread = !self.config.smart_spread;
                let _ = self.config.save_default();
                self.doc.bump_revision();
                self.clamp_pan();
                self.controller.set_toast(if self.config.smart_spread {
                    "Smart multi-page spread ON"
                } else {
                    "Smart multi-page spread OFF"
                });
                self.request_redraw(qh);
            }
            AppCommand::CreateNewNote { guide, size, name } => {
                let dir = self
                    .doc
                    .pdf_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
                    .map(Path::to_path_buf)
                    .or_else(|| dirs::document_dir().filter(|d| d.is_dir()))
                    .unwrap_or_else(|| {
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                    });
                let dest = default_notebook_path(&dir, name.as_deref());
                let (w, h) = size.dimensions_pt();
                match create_blank_notebook_pdf(&dest, w, h, guide) {
                    Ok(created) => {
                        if self.launcher.is_some() {
                            self.open_from_launcher(&created, qh);
                        } else {
                            self.open_new_tab(&created, qh);
                        }
                        self.controller.set_toast(format!(
                            "Created {} {} notebook: {}",
                            size.label(),
                            guide.label(),
                            created
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("notebook.pdf")
                        ));
                    }
                    Err(e) => {
                        self.controller
                            .set_toast(format!("Create notebook failed: {e}"));
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::ToggleLayersPanel => {
                self.controller.layers_panel_open = !self.controller.layers_panel_open;
                self.request_redraw(qh);
            }
            AppCommand::InsertImageFile { path } => {
                match decode_image_file(&path) {
                    Ok(media) => {
                        let center = self.viewport_center_page_point();
                        self.controller.place_decoded_image(
                            &mut self.doc,
                            self.controller.page_index,
                            center,
                            media,
                        );
                    }
                    Err(e) => {
                        self.controller
                            .set_toast(format!("Insert image failed: {e}"));
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::OpenQuickSwitcher { tab, initial_query } => {
                self.controller.unfocus_text_field(&mut self.doc);
                self.controller.quick_switcher_open = true;
                self.controller.quick_switcher_tab = tab;
                self.controller.quick_switcher_selected = 0;
                self.controller.quick_switcher_scroll = 0;
                self.controller.quick_switcher_query = initial_query.clone().unwrap_or_default();
                let open_paths: Vec<PathBuf> = self
                    .tabs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, slot)| {
                        if i == self.active_tab {
                            Some(self.doc.pdf_path.clone())
                        } else {
                            slot.as_ref().map(|t| t.doc.pdf_path.clone())
                        }
                    })
                    .collect();
                let cur_dir = self
                    .doc
                    .pdf_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_dir());
                self.controller.quick_switcher_files =
                    build_quick_switcher_files(&self.recent_files, cur_dir, &open_paths);
                if tab == QuickSwitcherTab::FolderSearch {
                    if let Some(q) = initial_query.filter(|s| !s.trim().is_empty()) {
                        self.apply_command(AppCommand::StartFolderSearch { query: q }, qh);
                        return;
                    }
                }
                self.sync_text_input();
                self.request_redraw(qh);
            }
            AppCommand::StartFolderSearch { query } => {
                let q = query.trim().to_string();
                if q.is_empty() {
                    self.controller.folder_search_hits.clear();
                    self.controller.folder_search_in_progress = false;
                    self.request_redraw(qh);
                    return;
                }
                self.controller.folder_search_seq =
                    self.controller.folder_search_seq.wrapping_add(1);
                let seq = self.controller.folder_search_seq;
                self.controller.folder_search_in_progress = true;
                let root = self
                    .doc
                    .pdf_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty() && p.is_dir())
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| {
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                    });
                let tx = self.bg_tx.clone();
                thread::spawn(move || {
                    let hits = search_folder_documents(&root, &q, 120, 80);
                    let _ = tx.send(BgMessage::FolderSearchResults { seq, hits });
                });
                self.request_redraw(qh);
            }
            AppCommand::OpenFileAtLocation {
                path,
                page_index,
                rect,
            } => {
                self.open_new_tab(&path, qh);
                if let Some(pidx) = page_index {
                    let clamped = pidx.min(self.doc.page_count().saturating_sub(1));
                    self.controller.page_index = clamped;
                    let vp = self.viewport();
                    if let Some(r) = rect {
                        let y_off = ViewportTransform::page_y_offset_pt(&self.doc, clamped);
                        let target_y = (y_off + r.y) * vp.scale();
                        self.controller.pan_y = -(target_y - (self.height as f32 * 0.30)).max(0.0);
                        self.clamp_pan();
                    } else {
                        self.controller.pan_y = vp.pan_y_for_page(&self.doc, clamped);
                        self.clamp_pan();
                    }
                    self.ensure_scan_window(clamped);
                }
                self.request_redraw(qh);
            }
            AppCommand::OpenDiff { path } => {
                match open_document(&path, &self.config) {
                    Ok((other_doc, other_eng)) => {
                        self.split_pane = None;
                        self.controller.unfocus_text_field(&mut self.doc);
                        let mut session = DiffSession::new(
                            &self.doc,
                            self.pdf_engine.as_deref(),
                            other_doc,
                            other_eng,
                            path,
                        );
                        let p0 = session.page_index;
                        let _ = session.ensure_visual_diff(
                            &self.doc,
                            self.pdf_engine.as_deref(),
                            p0,
                            144.0,
                        );
                        let summary = format!(
                            "Diff vs '{}' (+{} / -{} words, {} changed page(s)) — Esc or :diffoff to close",
                            session.other_name,
                            session.total_added(),
                            session.total_removed(),
                            session.changed_pages.len()
                        );
                        self.diff_session = Some(session);
                        self.controller.set_toast(summary);
                    }
                    Err(e) => {
                        self.controller.set_toast(format!("Diff open failed: {e}"));
                    }
                }
                self.request_redraw(qh);
            }
            AppCommand::CloseDiff => {
                if let Some(mut ds) = self.diff_session.take() {
                    ds.clear_caches();
                    self.controller.set_toast("Exited PDF Diff Mode");
                }
                self.request_redraw(qh);
            }
            AppCommand::OpenSignaturePad => {
                self.controller.unfocus_text_field(&mut self.doc);
                self.controller.signature_pad_open = true;
                self.controller.signature_pad_strokes.clear();
                self.controller.signature_pad_active_stroke = None;
                self.controller.signature_pad_name.clear();
                self.controller.signature_pad_name_focused = false;
                self.sync_text_input();
                self.request_redraw(qh);
            }
            AppCommand::SaveSignature { name, strokes } => {
                if let Some(sig) = SavedSignature::from_strokes(name.clone(), &strokes) {
                    self.signatures.add(sig);
                    let _ = self.signatures.save_default();
                    self.controller
                        .set_toast(format!("Saved signature '{}'", name));
                } else {
                    self.controller
                        .set_toast("Draw a signature on the pad first");
                }
                self.request_redraw(qh);
            }
            AppCommand::DeleteSignature { index } => {
                if self.signatures.remove(index) {
                    let _ = self.signatures.save_default();
                    self.controller.set_toast("Deleted signature");
                }
                self.request_redraw(qh);
            }
            AppCommand::PlaceSignature {
                page_index,
                center,
                signature,
            } => {
                self.controller.place_signature_strokes(
                    &mut self.doc,
                    page_index,
                    center,
                    &signature,
                );
                self.request_redraw(qh);
            }
            AppCommand::PlaceTodayDate { page_index, center } => {
                self.controller.place_today_date_strokes(
                    &mut self.doc,
                    page_index,
                    center,
                    self.controller.signature_pad_color,
                );
                self.request_redraw(qh);
            }
        }
        self.sync_text_input();
    }

    fn handle_right_bar_click(&mut self, action: RightBarAction, qh: &QueueHandle<Self>) {
        match action {
            RightBarAction::Save => self.apply_command(AppCommand::Save { force: false }, qh),
            RightBarAction::Undo => {
                if self.doc.undo() {
                    self.controller.set_toast("Undo");
                }
                self.request_redraw(qh);
            }
            RightBarAction::Redo => {
                if self.doc.redo() {
                    self.controller.set_toast("Redo");
                }
                self.request_redraw(qh);
            }
            RightBarAction::Search => {
                self.controller.search_input_active = true;
                self.controller.search_query.clear();
                self.sync_text_input();
                self.request_redraw(qh);
            }
            RightBarAction::Toc => {
                self.controller.toc_open = !self.controller.toc_open;
                self.request_redraw(qh);
            }
            RightBarAction::Snip => {
                self.controller.unfocus_text_field(&mut self.doc);
                self.controller.mode = AppMode::Pen;
                self.controller.set_pen_tool(AppPenTool::Select);
                self.sync_text_input();
                self.controller
                    .set_toast("Select / Snip: drag a region on the page");
                self.request_redraw(qh);
            }
            RightBarAction::Pages => {
                self.controller.pages_open = !self.controller.pages_open;
                self.controller.pages_selected = self.controller.page_index;
                self.request_redraw(qh);
            }
            RightBarAction::Stamps => {
                self.controller.stamps_open = !self.controller.stamps_open;
                self.controller.stamps_selected = 0;
                self.request_redraw(qh);
            }
            RightBarAction::Split => {
                self.apply_command(AppCommand::ToggleSplit { path: None }, qh);
            }
            RightBarAction::InvertPaper => {
                self.controller.invert_paper = !self.controller.invert_paper;
                self.config.invert_paper = self.controller.invert_paper;
                let _ = self.config.save_default();
                self.controller.set_toast(if self.controller.invert_paper {
                    "Dark paper (Invert) ON"
                } else {
                    "Dark paper (Invert) OFF"
                });
                self.request_redraw(qh);
            }
            RightBarAction::Rotate => {
                self.controller.rotate_current_page(&mut self.doc, 90);
                self.request_redraw(qh);
            }
            RightBarAction::Revert => {
                let cmd = self.controller.execute_command_line_with_config(
                    &mut self.doc,
                    &mut self.config,
                    "revert",
                );
                self.apply_command(cmd, qh);
            }
            RightBarAction::Settings => {
                self.controller.settings_open = !self.controller.settings_open;
                self.controller.settings_selected = 0;
                self.request_redraw(qh);
            }
            RightBarAction::Help => {
                self.controller.help_open = !self.controller.help_open;
                self.controller.help_scroll = 0;
                self.request_redraw(qh);
            }
        }
    }

    fn capture_snip_png(&self, page_index: usize, rect: Rect) -> Option<(Vec<u8>, u32, u32)> {
        let pg = self.doc.pages.get(page_index)?;
        let dpi = 216.0_f32;
        let scale = dpi / 72.0;
        let base_w = pg.effective_base_width();
        let base_h = pg.effective_base_height();

        let crop_x0 = (rect.x.clamp(0.0, base_w) * scale).floor() as u32;
        let crop_y0 = (rect.y.clamp(0.0, base_h) * scale).floor() as u32;
        let crop_x1 = (rect.right().clamp(0.0, base_w) * scale).ceil() as u32;
        let crop_y1 = (rect.bottom().clamp(0.0, base_h) * scale).ceil() as u32;
        let cw = crop_x1.saturating_sub(crop_x0);
        let ch = crop_y1.saturating_sub(crop_y0);
        if cw < 4 || ch < 4 {
            return None;
        }

        // Render ONLY the snipped crop via `render_tile` (instead of a full-page 216 DPI bitmap!)
        // and adopt its opaque RGBA buffer zero-copy into `tiny_skia::Pixmap`.
        let rgba = if let PageKind::Original { orig_page_index } = pg.kind {
            if let Some(ref eng) = self.pdf_engine {
                match eng.render_tile(
                    orig_page_index,
                    cw,
                    ch,
                    scale,
                    -(crop_x0 as f32),
                    -(crop_y0 as f32),
                ) {
                    Ok(img) if img.rgba.len() == (cw as usize) * (ch as usize) * 4 => img.rgba,
                    _ => vec![255u8; (cw as usize) * (ch as usize) * 4],
                }
            } else {
                vec![255u8; (cw as usize) * (ch as usize) * 4]
            }
        } else {
            vec![255u8; (cw as usize) * (ch as usize) * 4]
        };

        let size = tiny_skia::IntSize::from_wh(cw, ch)?;
        let pm = tiny_skia::Pixmap::from_vec(rgba, size)?;
        let out = pm.encode_png().ok()?;
        Some((out, cw, ch))
    }

    /// Always expands the document's right margin cleanly to a dedicated non-overlapping column,
    /// pins the snipped question at the TOP (`y = 16pt`), and automatically creates a large editable
    /// answer text box directly underneath filling the column all the way down to the page bottom!
    fn place_pending_snip_right(&mut self) {
        let Some((page_index, snip_rect, png_bytes, px_w, px_h)) = self.pending_snip_png.clone()
        else {
            return;
        };
        if let Some(answer_fid) = crate::app::vim::place_snip_right_with_answer_box(
            &mut self.doc,
            page_index,
            snip_rect,
            png_bytes,
            px_w,
            px_h,
        ) {
            self.controller.page_index = page_index;
            self.controller.pen_tool = AppPenTool::Cursor;
            self.controller.focused_field = Some(answer_fid);
            self.controller
                .set_toast("Pinned question right + answer box underneath");
        }
    }

    /// Inserts a compact (~1/3 page height, full page width, expandable) blank page directly below
    /// the current page, places the snipped image in the top-left, and puts an editable answer text
    /// field directly underneath it!
    fn place_pending_snip_new_page(&mut self) {
        let Some((page_index, snip_rect, png_bytes, px_w, px_h)) = self.pending_snip_png.clone()
        else {
            return;
        };
        if let Some((new_page_idx, answer_fid)) = crate::app::vim::place_snip_new_page_with_answer_box(
            &mut self.doc,
            page_index,
            snip_rect,
            png_bytes,
            px_w,
            px_h,
            self.config.default_margin_guide,
        ) {
            self.controller.page_index = new_page_idx;
            self.controller.pen_tool = AppPenTool::Cursor;
            self.controller.focused_field = Some(answer_fid);
            self.controller.mode = AppMode::Insert;
            self.controller.text_box_normal = false;
            self.controller.insert_cursor = 0;
            self.controller.insert_selection_anchor = None;
            let vp = self.viewport();
            self.controller.pan_y = vp.pan_y_for_page(&self.doc, new_page_idx);
            self.clamp_pan();
            self.controller.set_toast(format!(
                "Created compact page {} with snip + answer box",
                new_page_idx + 1
            ));
        }
    }

    fn any_tab_dirty(&self) -> bool {
        self.doc.dirty || self.tabs.iter().flatten().any(|t| t.doc.dirty)
    }

    fn build_doc_tabs_display(&self) -> Vec<DocTabDisplay> {
        let mut out = Vec::with_capacity(self.tabs.len());
        for (i, slot) in self.tabs.iter().enumerate() {
            if i == self.active_tab {
                let title = self
                    .doc
                    .pdf_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("untitled.pdf")
                    .to_string();
                out.push(DocTabDisplay {
                    index: i,
                    title,
                    active: true,
                    dirty: self.doc.dirty,
                });
            } else if let Some(tab) = slot {
                let title = tab
                    .doc
                    .pdf_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("untitled.pdf")
                    .to_string();
                out.push(DocTabDisplay {
                    index: i,
                    title,
                    active: false,
                    dirty: tab.doc.dirty,
                });
            }
        }
        out
    }

    fn update_window_title(&self) {
        let title = format!(
            "Covalence — {}",
            self.doc
                .pdf_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Document")
        );
        self.window.set_title(title);
    }

    fn spawn_ocr_worker_for_doc(
        &self,
        doc: &Document,
        pdf_engine: &Arc<PdfiumEngine>,
    ) -> (OcrWorker, String) {
        let bg_tx_ocr = self.bg_tx.clone();
        let ocr_worker = OcrWorker::spawn(
            Arc::clone(pdf_engine) as Arc<dyn PdfEngine>,
            Arc::clone(&self.ocr_backend) as Arc<dyn OcrBackend>,
            Some(Arc::new(move || {
                let _ = bg_tx_ocr.send(BgMessage::OcrReady);
            })),
        );
        let initial_limit = if doc.pages.len() <= 16 {
            doc.pages.len()
        } else {
            6.min(doc.pages.len())
        };
        let mut scan_jobs = Vec::new();
        for (idx, pg) in doc.pages.iter().enumerate().take(initial_limit) {
            if !pg.scanned {
                if let PageKind::Original { orig_page_index } = pg.kind {
                    scan_jobs.push((idx, orig_page_index, pg.base_width, pg.base_height));
                }
            }
        }
        let all_cached = doc.pages.iter().all(|p| p.scanned);
        if !scan_jobs.is_empty() {
            ocr_worker.enqueue_pages(scan_jobs, 0);
        }
        let scan_status = if all_cached {
            let total_f: usize = doc.pages.iter().map(|p| p.active_fields().len()).sum();
            format!("Cached ({} fields)", total_f)
        } else {
            String::new()
        };
        (ocr_worker, scan_status)
    }

    fn switch_to_tab(&mut self, target_idx: usize, qh: &QueueHandle<Self>) {
        if target_idx == self.active_tab || target_idx >= self.tabs.len() {
            return;
        }
        let Some(target) = self.tabs[target_idx].take() else {
            return;
        };
        self.controller.unfocus_text_field(&mut self.doc);
        self.controller.clear_all_selections();
        self.controller.pending_gap_insert_after = None;
        self.hovered_gap_after = None;
        self.hovered_link = None;
        self.hovered_inspector_page = None;
        self.controller.pending_snip = None;
        self.pending_snip_png = None;
        self.pending_tile_renders.retain(|(is_right, _)| *is_right);

        let cur_doc = std::mem::replace(&mut self.doc, target.doc);
        let cur_eng = std::mem::replace(&mut self.pdf_engine, Some(target.pdf_engine));
        let cur_ocr = std::mem::replace(&mut self.ocr_worker, Some(target.ocr_worker));
        let cur_tc = std::mem::replace(&mut self.tile_cache, target.tile_cache);
        let cur_outline = std::mem::replace(&mut self.outline, target.outline);
        let cur_page = std::mem::replace(&mut self.controller.page_index, target.page_index);
        let cur_zoom = std::mem::replace(&mut self.controller.zoom, target.zoom);
        let cur_px = std::mem::replace(&mut self.controller.pan_x, target.pan_x);
        let cur_py = std::mem::replace(&mut self.controller.pan_y, target.pan_y);
        let cur_ff = std::mem::replace(&mut self.controller.focused_field, target.focused_field);
        let cur_save = std::mem::replace(&mut self.save_status, target.save_status);
        let cur_scan = std::mem::replace(&mut self.controller.scan_status, target.scan_status);
        let cur_marks = std::mem::replace(&mut self.controller.marks, target.marks);
        let cur_links = std::mem::replace(&mut self.links_loaded_pages, target.links_loaded_pages);
        let cur_draft = std::mem::replace(&mut self.last_draft_revision, target.last_draft_revision);

        if let (Some(pdf_engine), Some(ocr_worker)) = (cur_eng, cur_ocr) {
            self.tabs[self.active_tab] = Some(ParkedDocumentTab {
                doc: cur_doc,
                pdf_engine,
                ocr_worker,
                tile_cache: cur_tc,
                outline: cur_outline,
                page_index: cur_page,
                zoom: cur_zoom,
                pan_x: cur_px,
                pan_y: cur_py,
                focused_field: cur_ff,
                save_status: cur_save,
                scan_status: cur_scan,
                marks: cur_marks,
                links_loaded_pages: cur_links,
                last_draft_revision: cur_draft,
            });
        }
        self.active_tab = target_idx;
        self.canvas.clear_document_caches();
        self.update_window_title();
        self.sync_text_input();
        self.request_redraw(qh);
    }

    fn handle_launcher_key(&mut self, key: KeyInput, qh: &QueueHandle<Self>) {
        let mut open_path: Option<PathBuf> = None;
        let mut should_exit = false;
        if let Some(ref mut l) = self.launcher {
            match l.view {
                LauncherView::Home => match key {
                    KeyInput::Escape | KeyInput::Char('q') => should_exit = true,
                    KeyInput::Char('o') | KeyInput::Char('O') => l.open_pdf_browser(),
                    KeyInput::Char('n') | KeyInput::Char('N') => l.open_create_note(),
                    KeyInput::Enter => {
                        if let Some(first) = l.recent_pdfs.first() {
                            open_path = Some(first.clone());
                        } else {
                            l.open_pdf_browser();
                        }
                    }
                    _ => {}
                },
                LauncherView::OpenPdf => match key {
                    KeyInput::Escape => l.back_home(),
                    KeyInput::Up => {
                        l.selected = l.selected.saturating_sub(1);
                        if l.selected < l.scroll {
                            l.scroll = l.selected;
                        }
                    }
                    KeyInput::Down => {
                        let count = l.filtered_entries().len();
                        if count > 0 {
                            l.selected = (l.selected + 1).min(count - 1);
                            if l.selected >= l.scroll + 10 {
                                l.scroll = l.selected.saturating_sub(9);
                            }
                        }
                    }
                    KeyInput::Enter => {
                        let picked = l.filtered_entries().get(l.selected).map(|e| (e.path.clone(), e.is_dir));
                        if let Some((path, is_dir)) = picked {
                            if is_dir {
                                l.navigate_dir(path);
                            } else {
                                open_path = Some(path);
                            }
                        }
                    }
                    KeyInput::Backspace => {
                        if l.search_query.is_empty() {
                            l.navigate_up();
                        } else {
                            l.search_query.pop();
                            l.scroll = 0;
                            l.selected = 0;
                        }
                    }
                    KeyInput::Char(ch) if !self.modifiers.ctrl && !self.modifiers.alt && !ch.is_control() => {
                        l.search_query.push(ch);
                        l.scroll = 0;
                        l.selected = 0;
                    }
                    _ => {}
                },
                LauncherView::CreateNote => match key {
                    KeyInput::Escape => l.back_home(),
                    KeyInput::Enter => {
                        if let Ok(created) = l.create_notebook() {
                            open_path = Some(created);
                        }
                    }
                    KeyInput::Left => {
                        l.note_guide = l.note_guide.prev_cycle();
                    }
                    KeyInput::Right => {
                        l.note_guide = l.note_guide.next_cycle();
                    }
                    KeyInput::Backspace => {
                        l.note_name.pop();
                    }
                    KeyInput::Char(ch) if !self.modifiers.ctrl && !self.modifiers.alt && !ch.is_control() => {
                        if l.note_name.len() < 80 {
                            l.note_name.push(ch);
                        }
                    }
                    _ => {}
                },
            }
        }
        if should_exit {
            self.exit = true;
            return;
        }
        if let Some(p) = open_path {
            self.open_from_launcher(&p, qh);
        } else {
            self.request_redraw(qh);
        }
    }

    fn handle_launcher_pointer(&mut self, events: &[PointerEvent], qh: &QueueHandle<Self>) {
        let mut need_redraw = false;
        let mut open_path: Option<PathBuf> = None;
        let mut should_exit = false;
        for ev in events {
            let screen_pt = Point::new(ev.position.0 as f32, ev.position.1 as f32);
            self.last_pointer_screen = screen_pt;
            match ev.kind {
                PointerEventKind::Enter { serial, .. } => {
                    self.pointer_enter_serial = Some(serial);
                    self.os_pointer_hidden = false;
                    self.sync_os_pointer_cursor(screen_pt);
                    need_redraw = true;
                }
                PointerEventKind::Motion { .. } => {
                    self.sync_os_pointer_cursor(screen_pt);
                    need_redraw = true;
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.last_input_serial = serial;
                    if button == 0x110 {
                        if let Some(ref mut l) = self.launcher {
                            let (_, hits) = welcome_launcher_hit_rects(
                                self.width as f32,
                                self.height as f32,
                                l,
                            );
                            if let Some(hit) = hits.into_iter().find(|h| h.rect.contains_point(screen_pt)) {
                                match hit.action {
                                    WelcomeHit::Quit => should_exit = true,
                                    WelcomeHit::BackHome => l.back_home(),
                                    WelcomeHit::OpenPdfCard => l.open_pdf_browser(),
                                    WelcomeHit::CreateNoteCard => l.open_create_note(),
                                    WelcomeHit::RecentPdf(idx) => {
                                        if let Some(p) = l.recent_pdfs.get(idx) {
                                            open_path = Some(p.clone());
                                        }
                                    }
                                    WelcomeHit::DirUp => l.navigate_up(),
                                    WelcomeHit::DirEntry(idx) => {
                                        let picked = l
                                            .filtered_entries()
                                            .get(idx)
                                            .map(|e| (e.path.clone(), e.is_dir));
                                        if let Some((path, is_dir)) = picked {
                                            if is_dir {
                                                l.navigate_dir(path);
                                            } else {
                                                open_path = Some(path);
                                            }
                                        }
                                    }
                                    WelcomeHit::NoteGuide(g) => l.note_guide = g,
                                    WelcomeHit::NoteSize(sz) => l.note_size = sz,
                                    WelcomeHit::NoteCreateConfirm => {
                                        if let Ok(created) = l.create_notebook() {
                                            open_path = Some(created);
                                        }
                                    }
                                }
                                need_redraw = true;
                            }
                        }
                    }
                }
                PointerEventKind::Axis { vertical, .. } => {
                    if let Some(ref mut l) = self.launcher {
                        if l.view == LauncherView::OpenPdf {
                            let step: isize = if vertical.absolute > 0.0 {
                                2
                            } else if vertical.absolute < 0.0 {
                                -2
                            } else {
                                0
                            };
                            if step != 0 {
                                let max_s = l.filtered_entries().len().saturating_sub(8);
                                l.scroll = (l.scroll as isize + step).clamp(0, max_s as isize) as usize;
                                need_redraw = true;
                            }
                        }
                    }
                }
                PointerEventKind::Leave { .. } => {
                    self.pointer_enter_serial = None;
                    need_redraw = true;
                }
                PointerEventKind::Release { .. } => {}
            }
        }
        if should_exit {
            self.exit = true;
            return;
        }
        if let Some(p) = open_path {
            self.open_from_launcher(&p, qh);
        } else if need_redraw {
            self.request_redraw(qh);
        }
    }

    /// Transitions smoothly from the empty-launch Welcome Launcher into a live opened document.
    fn open_from_launcher(&mut self, pdf_path: &Path, qh: &QueueHandle<Self>) {
        match open_document(pdf_path, &self.config) {
            Ok((new_doc, new_eng)) => {
                let outline: Vec<OutlineDisplayEntry> = new_eng
                    .outline()
                    .into_iter()
                    .map(|e| OutlineDisplayEntry {
                        title: e.title,
                        page_index: e.page_index,
                        depth: e.depth,
                    })
                    .collect();
                let (ocr_worker, scan_status) = self.spawn_ocr_worker_for_doc(&new_doc, &new_eng);
                let init_rev = new_doc.revision;
                let ext_warn = new_doc.external_edit_warning;
                self.doc = new_doc;
                self.pdf_engine = Some(new_eng);
                self.ocr_worker = Some(ocr_worker);
                self.outline = outline;
                self.tile_cache = TileCache::new(PRIMARY_TILE_CACHE_BYTES);
                self.pending_tile_renders.clear();
                self.canvas.clear_document_caches();
                self.controller.page_index = 0;
                self.controller.zoom = 1.0;
                self.controller.pan_x = 0.0;
                self.controller.pan_y = 0.0;
                self.controller.focused_field = None;
                self.controller.scan_status = scan_status;
                self.controller.marks.clear();
                self.links_loaded_pages.clear();
                self.hovered_inspector_page = None;
                self.save_status = SaveStatus::Idle;
                self.last_draft_revision = init_rev;
                self.tabs = vec![None];
                self.active_tab = 0;
                self.launcher = None;
                if ext_warn {
                    self.controller.set_toast(
                        "WARNING: PDF modified externally! Use :w! to overwrite or :export <new.pdf>",
                    );
                }
                self.recent_files.record_open(
                    &self.doc.pdf_path,
                    None,
                    self.doc.page_count(),
                );
                let _ = self.recent_files.save_default();
                self.update_window_title();
                self.sync_text_input();
                self.request_redraw(qh);
            }
            Err(e) => {
                if let Some(ref mut l) = self.launcher {
                    l.status_error = Some(format!("Open failed: {e}"));
                }
                self.request_redraw(qh);
            }
        }
    }

    fn open_new_tab(&mut self, pdf_path: &Path, qh: &QueueHandle<Self>) {
        if self.launcher.is_some() {
            self.open_from_launcher(pdf_path, qh);
            return;
        }
        let canon = std::fs::canonicalize(pdf_path).unwrap_or_else(|_| pdf_path.to_path_buf());
        // If already open in an existing tab, switch straight to it!
        for (i, slot) in self.tabs.iter().enumerate() {
            let p = if i == self.active_tab {
                &self.doc.pdf_path
            } else if let Some(t) = slot {
                &t.doc.pdf_path
            } else {
                continue;
            };
            let pc = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            if pc == canon {
                self.switch_to_tab(i, qh);
                self.controller.set_toast(format!(
                    "Switched to buffer {}",
                    i + 1
                ));
                self.request_redraw(qh);
                return;
            }
        }
        match open_document(pdf_path, &self.config) {
            Ok((new_doc, new_eng)) => {
                let outline: Vec<OutlineDisplayEntry> = new_eng
                    .outline()
                    .into_iter()
                    .map(|e| OutlineDisplayEntry {
                        title: e.title,
                        page_index: e.page_index,
                        depth: e.depth,
                    })
                    .collect();
                let (ocr_worker, scan_status) = self.spawn_ocr_worker_for_doc(&new_doc, &new_eng);
                let new_idx = self.tabs.len();
                let init_rev = new_doc.revision;
                self.tabs.push(Some(ParkedDocumentTab {
                    doc: new_doc,
                    pdf_engine: new_eng,
                    ocr_worker,
                    tile_cache: TileCache::new(PRIMARY_TILE_CACHE_BYTES),
                    outline,
                    page_index: 0,
                    zoom: 1.0,
                    pan_x: 0.0,
                    pan_y: 0.0,
                    focused_field: None,
                    save_status: SaveStatus::Idle,
                    scan_status,
                    marks: Vec::new(),
                    links_loaded_pages: std::collections::HashSet::new(),
                    last_draft_revision: init_rev,
                }));
                self.switch_to_tab(new_idx, qh);
                self.recent_files.record_open(
                    &self.doc.pdf_path,
                    None,
                    self.doc.page_count(),
                );
                let _ = self.recent_files.save_default();
                self.controller.set_toast(format!(
                    "Opened buffer {}: {}",
                    new_idx + 1,
                    self.doc
                        .pdf_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("PDF")
                ));
                self.request_redraw(qh);
            }
            Err(e) => {
                self.controller.set_toast(format!("Open failed: {e}"));
                self.request_redraw(qh);
            }
        }
    }

    fn close_current_tab(&mut self, force: bool, qh: &QueueHandle<Self>) {
        if self.doc.dirty && !force {
            self.controller
                .set_toast("Unsaved changes in buffer! Use :w or :bd!");
            self.request_redraw(qh);
            return;
        }
        let _ = save_sidecar(&self.doc, true);
        if self.tabs.len() <= 1 {
            if self.in_flight_saves > 0 && !force {
                self.pending_exit_after_save = true;
                self.controller
                    .set_toast("Waiting for background save to finish...");
                self.request_redraw(qh);
            } else {
                self.exit = true;
            }
            return;
        }
        let closing = self.active_tab;
        let next = if closing + 1 < self.tabs.len() {
            closing + 1
        } else {
            closing - 1
        };
        self.switch_to_tab(next, qh);
        self.tabs.remove(closing);
        if closing < self.active_tab {
            self.active_tab -= 1;
        }
        self.controller.set_toast("Closed document buffer");
        self.request_redraw(qh);
    }

    fn request_app_close(&mut self, qh: &QueueHandle<Self>) {
        // ONLY show the quit/save confirmation prompt if there are actual unsaved changes!
        if !self.any_tab_dirty() {
            if self.in_flight_saves > 0 {
                self.pending_exit_after_save = true;
                self.controller
                    .set_toast("Waiting for background save to finish...");
                self.request_redraw(qh);
            } else {
                self.exit = true;
            }
            return;
        }
        if !self.controller.close_confirm_open {
            self.controller.close_confirm_open = true;
            self.controller.close_confirm_selected = 0;
            self.sync_text_input();
            self.request_redraw(qh);
        } else {
            self.exit = true;
        }
    }

    /// Launches non-blocking background PDF + sidecar export so large documents never stutter
    /// navigation! Shows `"Saving..."` in the bottom-left statusline and transitions to `"Saved"`
    /// when the background thread completes.
    fn start_background_save(&mut self, force: bool, exit_when_done: bool, qh: &QueueHandle<Self>) {
        let dest = self.doc.pdf_path.clone();
        if self.doc.external_edit_warning && !force && dest == self.doc.pdf_path {
            self.controller.set_toast(
                "Save blocked: PDF modified externally! Use :w! to overwrite or :export <new.pdf>",
            );
            self.request_redraw(qh);
            return;
        }
        let opts = self.build_export_options(force);
        let saved_revision = self.doc.revision;
        let mut snapshot = self.doc.snapshot_for_export();
        let bg_tx = self.bg_tx.clone();
        self.save_status = SaveStatus::Saving;
        self.in_flight_saves += 1;
        if exit_when_done {
            self.pending_exit_after_save = true;
        }
        thread::spawn(move || {
            let res = match export_shareable_pdf_full(&mut snapshot, &dest, &opts, None) {
                Ok(sha) => match save_sidecar(&snapshot, true) {
                    Ok(()) => Ok(sha),
                    Err(e) => Err(format!("PDF saved, sidecar error: {e}")),
                },
                Err(e) => Err(format!("{e}")),
            };
            let _ = bg_tx.send(BgMessage::SaveCompleted {
                pdf_path: dest,
                saved_revision,
                result: res,
            });
        });
        self.request_redraw(qh);
    }

    fn handle_save_completed(
        &mut self,
        pdf_path: PathBuf,
        saved_revision: u64,
        result: Result<[u8; 32], String>,
        qh: &QueueHandle<Self>,
    ) {
        self.in_flight_saves = self.in_flight_saves.saturating_sub(1);
        match result {
            Ok(sha) => {
                if self.doc.pdf_path == pdf_path {
                    self.doc.last_export_sha256 = Some(sha);
                    self.doc.external_edit_warning = false;
                    if self.doc.revision == saved_revision {
                        self.doc.dirty = false;
                        self.save_status = SaveStatus::Saved;
                    } else if self.in_flight_saves == 0 {
                        self.save_status = SaveStatus::Idle;
                    }
                } else {
                    for tab in self.tabs.iter_mut().flatten() {
                        if tab.doc.pdf_path == pdf_path {
                            tab.doc.last_export_sha256 = Some(sha);
                            tab.doc.external_edit_warning = false;
                            if tab.doc.revision == saved_revision {
                                tab.doc.dirty = false;
                                tab.save_status = SaveStatus::Saved;
                            } else {
                                tab.save_status = SaveStatus::Idle;
                            }
                        }
                    }
                }
                if self.pending_exit_after_save && self.in_flight_saves == 0 {
                    self.exit = true;
                    return;
                }
            }
            Err(e) => {
                self.pending_exit_after_save = false;
                if self.doc.pdf_path == pdf_path {
                    self.save_status = SaveStatus::Idle;
                }
                self.controller.set_toast(format!("Save blocked: {e}"));
            }
        }
        self.request_redraw(qh);
    }

    fn ensure_visible_page_links(&mut self, visible: &[usize]) {
        let Some(ref pdf_eng) = self.pdf_engine else {
            return;
        };
        for &pidx in visible {
            if self.links_loaded_pages.contains(&pidx) {
                continue;
            }
            self.links_loaded_pages.insert(pidx);
            if let Some(pg) = self.doc.pages.get_mut(pidx) {
                if let PageKind::Original { orig_page_index } = pg.kind {
                    let links = pdf_eng.extract_links(orig_page_index);
                    if !links.is_empty() {
                        pg.links = links;
                    }
                }
            }
        }
    }

    /// Saves lightweight Zstd sidecar drafts for any dirty open tab (zero PDF re-bake, crash-safe!).
    fn save_dirty_drafts(&mut self) {
        if self.launcher.is_some() {
            return;
        }
        if self.doc.dirty && self.doc.revision != self.last_draft_revision {
            if save_sidecar(&self.doc, true).is_ok() {
                self.last_draft_revision = self.doc.revision;
            }
        }
        for tab in self.tabs.iter_mut().flatten() {
            if tab.doc.dirty && tab.doc.revision != tab.last_draft_revision {
                if save_sidecar(&tab.doc, true).is_ok() {
                    tab.last_draft_revision = tab.doc.revision;
                }
            }
        }
    }

    /// Persists all open tabs and viewport positions to `session.toml` for crash-safe session restore.
    fn save_session_state(&self) -> Result<(), String> {
        if self.launcher.is_some() {
            return Ok(());
        }
        let mut st = SessionState {
            active_tab: self.active_tab,
            tabs: Vec::with_capacity(self.tabs.len()),
        };
        for (i, slot) in self.tabs.iter().enumerate() {
            if i == self.active_tab {
                st.tabs.push(SessionTab {
                    pdf_path: self.doc.pdf_path.clone(),
                    page_index: self.controller.page_index,
                    zoom: self.controller.zoom,
                    pan_x: self.controller.pan_x,
                    pan_y: self.controller.pan_y,
                });
            } else if let Some(t) = slot {
                st.tabs.push(SessionTab {
                    pdf_path: t.doc.pdf_path.clone(),
                    page_index: t.page_index,
                    zoom: t.zoom,
                    pan_x: t.pan_x,
                    pan_y: t.pan_y,
                });
            }
        }
        st.save_default()
    }

    fn has_any_popup_open(&self) -> bool {
        self.controller.settings_open
            || self.controller.pressure_curve_open
            || self.controller.help_open
            || self.controller.pages_open
            || self.controller.stamps_open
            || self.controller.stamp_editor_open
            || self.controller.toc_open
            || self.controller.close_confirm_open
            || self.controller.bookmark_editor_open
            || self.controller.copen_open
            || self.controller.quick_switcher_open
            || self.controller.signature_pad_open
            || self.font_dropdown_open
            || self.controller.color_picker_open
            || self.controller.pending_crop_choice.is_some()
    }

    fn set_clipboard_png(&mut self, png_bytes: Vec<u8>, qh: &QueueHandle<Self>) {
        self.clipboard_png = Some(png_bytes);
        if let (Some(ddm), Some(dd)) = (&self.data_device_manager, &self.data_device) {
            let source = ddm.create_copy_paste_source(qh, ["image/png"]);
            source.set_selection(dd, self.last_input_serial);
            self.copy_source = Some(source);
        }
    }

    fn set_clipboard_text(&mut self, text: String, qh: &QueueHandle<Self>) {
        self.clipboard_text = text;
        if let (Some(ddm), Some(dd)) = (&self.data_device_manager, &self.data_device) {
            let source = ddm.create_copy_paste_source(
                qh,
                ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
            );
            source.set_selection(dd, self.last_input_serial);
            self.copy_source = Some(source);
        }
    }

    /// Reads text or image/SVG/URI-list asynchronously from an external Wayland clipboard owner
    /// after flushing the Wayland socket so `wl_data_offer.receive` never blocks the UI thread!
    fn request_external_clipboard_paste(&self, prefer_media: bool) {
        let Some(dd) = self.data_device.as_ref() else {
            return;
        };
        let Some(offer) = dd.data().selection_offer() else {
            return;
        };
        let media_mimes = [
            "image/svg+xml",
            "image/png",
            "image/jpeg",
            "image/webp",
            "image/bmp",
            "text/uri-list",
        ];
        let text_mimes = ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
        let (mime, is_media) = match offer.with_mime_types(|types| {
            if prefer_media {
                for pref in media_mimes {
                    if types.iter().any(|t| t == pref) {
                        return Some((pref.to_string(), true));
                    }
                }
            }
            for pref in text_mimes {
                if types.iter().any(|t| t == pref) {
                    return Some((pref.to_string(), false));
                }
            }
            for pref in media_mimes {
                if types.iter().any(|t| t == pref) {
                    return Some((pref.to_string(), true));
                }
            }
            types.first().cloned().map(|t| (t, false))
        }) {
            Some(v) => v,
            None => return,
        };
        let Ok(mut pipe) = offer.receive(mime.clone()) else {
            return;
        };
        let _ = self.conn.flush();
        let bg_tx = self.bg_tx.clone();
        thread::spawn(move || {
            if is_media {
                let mut bytes = Vec::new();
                if pipe.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                    let _ = bg_tx.send(BgMessage::MediaPasted {
                        bytes,
                        mime,
                        drop_screen_pos: None,
                    });
                }
            } else {
                let mut buf = String::new();
                if pipe.read_to_string(&mut buf).is_ok() && !buf.is_empty() {
                    let _ = bg_tx.send(BgMessage::ClipboardPasted(buf));
                }
            }
        });
    }

    fn viewport_center_page_point(&self) -> Point {
        let cx = self.primary_logical_width() as f32 * 0.5;
        let cy = (self.height as f32 - STATUSLINE_HEIGHT) * 0.5;
        let (_pidx, pt) = self.screen_to_page_hit(Point::new(cx, cy));
        pt
    }

    fn handle_media_pasted(
        &mut self,
        bytes: Vec<u8>,
        mime: &str,
        drop_screen_pos: Option<Point>,
        qh: &QueueHandle<Self>,
    ) {
        let (target_page, target_pt) = if let Some(sp) = drop_screen_pos {
            self.screen_to_page_hit(sp)
        } else if let Some(sp) = self.controller.hover_screen_pos {
            if !self.point_in_chrome_bars(sp) {
                self.screen_to_page_hit(sp)
            } else {
                (self.controller.page_index, self.viewport_center_page_point())
            }
        } else {
            (self.controller.page_index, self.viewport_center_page_point())
        };

        if mime == "text/uri-list" {
            let Ok(raw) = std::str::from_utf8(&bytes) else {
                return;
            };
            let mut placed_any = false;
            for path in parse_uri_list_paths(raw) {
                if let Ok(media) = decode_image_file(&path) {
                    self.controller
                        .place_decoded_image(&mut self.doc, target_page, target_pt, media);
                    placed_any = true;
                    break;
                }
            }
            if !placed_any {
                self.controller
                    .set_toast("Dropped/pasted URI is not a supported image/SVG");
            }
            self.request_redraw(qh);
            return;
        }

        match decode_image_bytes(&bytes, Some(mime)) {
            Ok(media) => {
                self.controller
                    .place_decoded_image(&mut self.doc, target_page, target_pt, media);
            }
            Err(e) => {
                self.controller
                    .set_toast(format!("Image paste failed: {e}"));
            }
        }
        self.request_redraw(qh);
    }

    /// Synchronizes `zwp_text_input_v3` enable/disable, surrounding text, and caret rectangle
    /// with Fcitx5 / IBus so `Alt+Shift` layout switching and Chinese Pinyin popups work cleanly.
    fn sync_text_input(&mut self) {
        let Some(ti) = self.text_input.as_ref() else {
            return;
        };
        if !self.ime.entered {
            return;
        }
        let want = self.controller.wants_text_input();
        if !want {
            if self.ime.enabled {
                self.ime.enabled = false;
                self.controller.ime_preedit = None;
                ti.disable();
                ti.commit();
            }
            return;
        }

        if !self.ime.enabled {
            self.ime.enabled = true;
            ti.enable();
        }
        ti.set_content_type(ContentHint::None, ContentPurpose::Normal);

        if let Some((text, cursor_bytes)) = self.controller.active_surrounding_text(&self.doc) {
            // Wayland zwp_text_input_v3 caps surrounding_text at 4000 bytes
            let clamped: String = text.chars().take(1000).collect();
            let c_bytes = cursor_bytes.min(clamped.len() as i32).max(0);
            ti.set_surrounding_text(clamped, c_bytes, c_bytes);
        }

        // Compute exact surface-local logical caret rectangle so Fcitx5 positions the Pinyin popup
        // directly underneath the focused field or command bar!
        let (rx, ry, rw, rh) = if self.controller.mode == AppMode::Command
            || self.controller.search_input_active
        {
            (
                24,
                (self.height as f32 - STATUSLINE_HEIGHT).max(0.0) as i32,
                12,
                STATUSLINE_HEIGHT as i32,
            )
        } else if let Some(fid) = &self.controller.focused_field {
            if let Some(f) = self
                .doc
                .pages
                .get(self.controller.page_index)
                .and_then(|p| p.find_field(fid))
            {
                let vp = self.viewport();
                let tl = vp.page_to_screen_in_doc(
                    &self.doc,
                    self.controller.page_index,
                    Point::new(f.rect.x, f.rect.y),
                );
                let br = vp.page_to_screen_in_doc(
                    &self.doc,
                    self.controller.page_index,
                    Point::new(f.rect.right(), f.rect.bottom()),
                );
                (
                    tl.x.round().max(0.0) as i32,
                    tl.y.round().max(0.0) as i32,
                    (br.x - tl.x).round().max(8.0) as i32,
                    (br.y - tl.y).round().max(16.0) as i32,
                )
            } else {
                (20, 40, 12, 20)
            }
        } else {
            (20, 40, 12, 20)
        };
        ti.set_cursor_rectangle(rx, ry, rw, rh);
        ti.commit();
    }

    fn drain_ocr_events(&mut self, qh: &QueueHandle<Self>) {
        let mut events = Vec::new();
        if let Some(ref w) = self.ocr_worker {
            while let Ok(ev) = w.rx.try_recv() {
                events.push(ev);
            }
        }
        if events.is_empty() {
            return;
        }
        let any = true;
        let mut saw_page = false;
        let mut should_save = false;
        for ev in events {
            match ev {
                ScanEvent::PageScanned(res) => {
                    if let Some(pg) = self.doc.pages.get_mut(res.page_index) {
                        pg.merge_scan_results_full(
                            res.ocr_words,
                            res.fields,
                            res.detected_images,
                            res.is_scanned_image_page,
                        );
                    }
                    self.doc.bump_revision();
                    self.ocr_pages_since_save += 1;
                    saw_page = true;
                    if self.ocr_pages_since_save >= 16 {
                        should_save = true;
                    }
                }
                ScanEvent::AllComplete { total_fields } => {
                    self.controller.scan_status = format!("Scanned ({} fields)", total_fields);
                    self.controller
                        .set_toast(format!("PDF scanned — {} fields ready", total_fields));
                    saw_page = false;
                    should_save = true;
                }
            }
        }
        if saw_page {
            let scanned_count = self.doc.pages.iter().filter(|p| p.scanned).count();
            let total_pages = self.doc.pages.len();
            let total_fields: usize = self
                .doc
                .pages
                .iter()
                .map(|p| p.active_fields().len())
                .sum();
            self.controller.scan_status = if scanned_count < total_pages {
                format!("Scanned {scanned_count}/{total_pages} ({total_fields} fields)")
            } else {
                format!("Scanned ({total_fields} fields)")
            };
        }
        if should_save {
            self.ocr_pages_since_save = 0;
            let _ = save_sidecar(&self.doc, true);
        }
        if any {
            self.request_redraw(qh);
        }
    }

    fn handle_ask_result(&mut self, res: Result<AskResult, String>, qh: &QueueHandle<Self>) {
        match res {
            Ok(ask) => {
                let n_fills = ask.proposed_fills.len();
                let n_shapes = ask.proposed_shapes.len();
                for pf in ask.proposed_fills {
                    self.doc.upsert_proposed_fill(pf);
                }
                for sh in ask.proposed_shapes {
                    let _ = self.doc.add_proposed_shape(sh);
                }
                if n_fills + n_shapes > 0 {
                    self.controller.set_toast(format!(
                        ":ask proposed {} fill(s), {} shape(s) — use ]p / :copen",
                        n_fills, n_shapes
                    ));
                } else if !ask.assistant_message.is_empty() {
                    let snippet: String = ask.assistant_message.chars().take(90).collect();
                    self.controller.set_toast(format!(":ask: {}", snippet));
                } else {
                    self.controller.set_toast(":ask returned no proposals");
                }
            }
            Err(e) => self.controller.set_toast(e),
        }
        self.request_redraw(qh);
    }

    fn bind_seat_extensions(&mut self, seat: &wl_seat::WlSeat, qh: &QueueHandle<Self>) {
        if let Some(mgr) = &self.tablet_manager {
            let tseat = mgr.get_tablet_seat(seat, qh, ());
            self.tablet_seats.push(tseat);
        }
        if self.text_input.is_none() {
            if let Some(tim) = &self.text_input_manager {
                self.text_input = Some(tim.get_text_input(seat, qh, ()));
            }
        }
        if self.data_device.is_none() {
            if let Some(ddm) = &self.data_device_manager {
                self.data_device = Some(ddm.get_data_device(qh, seat));
            }
        }
    }

    fn ensure_scan_window(&self, center_page: usize) {
        let total = self.doc.pages.len();
        if total == 0 {
            return;
        }
        // For short/medium documents (<= 16 pages), scan all pages prioritizing `center_page`.
        // For long textbooks/dossiers (> 16 pages), batch a local sliding window `[center-1 .. center+5]`
        // so page 1 finishes immediately and background scanning never stalls or burns CPU on page 300.
        let mut jobs = Vec::new();
        if total <= 16 {
            for (idx, pg) in self.doc.pages.iter().enumerate() {
                if !pg.scanned {
                    if let PageKind::Original { orig_page_index } = pg.kind {
                        jobs.push((idx, orig_page_index, pg.base_width, pg.base_height));
                    }
                }
            }
        } else {
            let start = center_page.saturating_sub(1);
            let end = (center_page + 5).min(total.saturating_sub(1));
            for idx in start..=end {
                let pg = &self.doc.pages[idx];
                if !pg.scanned {
                    if let PageKind::Original { orig_page_index } = pg.kind {
                        jobs.push((idx, orig_page_index, pg.base_width, pg.base_height));
                    }
                }
            }
        }
        if let Some(ref w) = self.ocr_worker {
            if !jobs.is_empty() {
                w.enqueue_pages(jobs, center_page);
            }
            w.prioritize(center_page);
        }
    }

    fn resolve_pad_button_index(&self, raw_button: u32) -> usize {
        if let Some(pos) = self.pad_button_codes.iter().position(|&c| c == raw_button) {
            return pos;
        }
        if (0x100..0x110).contains(&raw_button) {
            return (raw_button - 0x100) as usize;
        }
        if (0x113..0x118).contains(&raw_button) {
            return (raw_button - 0x113) as usize;
        }
        raw_button as usize
    }
}

/// Launches the native Wayland GUI window with Wacom tablet input, trackpad pinch-to-zoom,
/// HiDPI rendering, continuous multi-page scroll, live MCP socket, and background OCR.
pub fn run_gui(pdf_path: &Path, config: AppConfig) -> Result<(), String> {
    run_gui_with_session(&[pdf_path.to_path_buf()], config, false)
}

/// Launches the native Wayland GUI with one or more PDF documents opened as Waybar-style tabs/buffers.
pub fn run_gui_many(pdf_paths: &[PathBuf], config: AppConfig) -> Result<(), String> {
    run_gui_with_session(pdf_paths, config, false)
}

/// Launches the native Wayland GUI directly into Visual & Text PDF Diff Mode (`--diff a.pdf b.pdf`).
pub fn run_gui_diff(left_pdf: &Path, right_pdf: &Path, config: AppConfig) -> Result<(), String> {
    run_gui_with_session_and_diff(&[left_pdf.to_path_buf()], config, false, Some(right_pdf))
}

/// Launches the native Wayland GUI with optional crash-safe session restore (`--restore` or
/// `config.restore_session = true`), auto-draft sidecar saving, and single-instance tab IPC.
pub fn run_gui_with_session(
    cli_pdf_paths: &[PathBuf],
    config: AppConfig,
    force_restore: bool,
) -> Result<(), String> {
    run_gui_with_session_and_diff(cli_pdf_paths, config, force_restore, None)
}

fn run_gui_with_session_and_diff(
    cli_pdf_paths: &[PathBuf],
    config: AppConfig,
    force_restore: bool,
    initial_diff_pdf: Option<&Path>,
) -> Result<(), String> {
    let saved_session = if force_restore || config.restore_session {
        SessionState::load_default()
    } else {
        None
    };

    // Build initial ordered tab list: saved session tabs (if restoring) + any newly passed CLI PDFs.
    let mut initial_entries: Vec<(PathBuf, Option<(usize, f32, f32, f32)>)> = Vec::new();
    let mut target_active_tab: usize = 0;

    if let Some(sess) = &saved_session {
        for t in &sess.tabs {
            initial_entries.push((
                t.pdf_path.clone(),
                Some((t.page_index, t.zoom, t.pan_x, t.pan_y)),
            ));
        }
        target_active_tab = sess.active_tab.min(initial_entries.len().saturating_sub(1));
    }
    for cli_p in cli_pdf_paths {
        let canon = std::fs::canonicalize(cli_p).unwrap_or_else(|_| cli_p.clone());
        if let Some(existing_idx) = initial_entries.iter().position(|(p, _)| {
            std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()) == canon
        }) {
            target_active_tab = existing_idx;
        } else {
            initial_entries.push((cli_p.clone(), None));
            target_active_tab = initial_entries.len() - 1;
        }
    }

    let (doc, pdf_engine, outline, launcher, first_view, window_title) =
        if let Some((first_path, first_view)) = initial_entries.first().cloned() {
            let pdf_path = first_path.as_path();
            let (doc, pdf_engine) = open_document(pdf_path, &config)?;
            let outline: Vec<OutlineDisplayEntry> = pdf_engine
                .outline()
                .into_iter()
                .map(|e| OutlineDisplayEntry {
                    title: e.title,
                    page_index: e.page_index,
                    depth: e.depth,
                })
                .collect();
            let title = format!(
                "Covalence — {}",
                pdf_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Document")
            );
            (doc, Some(pdf_engine), outline, None, first_view, title)
        } else {
            let dummy = Document::new(
                PathBuf::new(),
                PathBuf::new(),
                PathBuf::new(),
                vec![PageState::new_blank(595.28, 841.89, PageGuide::Blank)],
                [0u8; 32],
            );
            (
                dummy,
                None,
                Vec::new(),
                Some(LauncherState::new()),
                None,
                "Covalence".to_string(),
            )
        };
    let mut theme = Theme::load_for_mode(config.theme_mode);
    theme.set_canvas_alpha(config.background_alpha);
    let stamps = StampLibrary::load_default();
    let signatures = SignatureLibrary::load_default();
    let mut recent_files = RecentFilesStore::load_default();
    if launcher.is_none() && !doc.pdf_path.as_os_str().is_empty() {
        recent_files.record_open(&doc.pdf_path, None, doc.page_count());
        let _ = recent_files.save_default();
    }

    let conn =
        Connection::connect_to_env().map_err(|e| format!("failed to connect to Wayland: {e}"))?;
    let (globals, event_queue) =
        registry_queue_init(&conn).map_err(|e| format!("Wayland registry init failed: {e}"))?;
    let qh = event_queue.handle();

    let mut event_loop: EventLoop<WaylandApp> =
        EventLoop::try_new().map_err(|e| format!("calloop init failed: {e}"))?;
    let loop_handle = event_loop.handle();
    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .map_err(|e| format!("failed to attach WaylandSource: {e}"))?;

    let compositor_state =
        CompositorState::bind(&globals, &qh).map_err(|_| "wl_compositor unavailable")?;
    let xdg_shell = XdgShell::bind(&globals, &qh).map_err(|_| "xdg_wm_base unavailable")?;
    let shm = Shm::bind(&globals, &qh).map_err(|_| "wl_shm unavailable")?;
    let tablet_manager: Option<ZwpTabletManagerV2> = globals.bind(&qh, 1..=2, ()).ok();
    let text_input_manager: Option<ZwpTextInputManagerV3> = globals.bind(&qh, 1..=1, ()).ok();
    let data_device_manager = DataDeviceManagerState::bind(&globals, &qh).ok();
    let pointer_gestures: Option<ZwpPointerGesturesV1> = globals.bind(&qh, 1..=3, ()).ok();
    let cursor_shape_mgr: Option<WpCursorShapeManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
    let fractional_scale_mgr: Option<WpFractionalScaleManagerV1> =
        globals.bind(&qh, 1..=1, ()).ok();

    let surface = compositor_state.create_surface(&qh);
    let wp_viewport = viewporter
        .as_ref()
        .map(|vp| vp.get_viewport(&surface, &qh, ()));
    let fractional_scale = if wp_viewport.is_some() {
        fractional_scale_mgr
            .as_ref()
            .map(|mgr| mgr.get_fractional_scale(&surface, &qh, ()))
    } else {
        None
    };

    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title(window_title);
    window.set_app_id("covalence");
    window.set_min_size(Some((480, 360)));
    window.commit();

    // Generous initial pool for HiDPI (automatically grows if window resizes)
    let pool = SlotPool::new(1280 * 800 * 4, &shm)
        .map_err(|e| format!("failed to allocate wl_shm pool: {e}"))?;

    // Background channel for OCR & `:ask` completions (zero busy polling!)
    let (bg_tx, bg_rx) = calloop_channel::channel::<BgMessage>();
    let qh_bg = qh.clone();
    loop_handle
        .insert_source(bg_rx, move |ev, _, app: &mut WaylandApp| {
            if let calloop_channel::Event::Msg(msg) = ev {
                match msg {
                    BgMessage::OcrReady => app.drain_ocr_events(&qh_bg),
                    BgMessage::AskCompleted(res) => app.handle_ask_result(res, &qh_bg),
                    BgMessage::ClipboardPasted(text) => {
                        let cmd = app.controller.handle_ime_commit(&mut app.doc, &text);
                        app.apply_command(cmd, &qh_bg);
                    }
                    BgMessage::MediaPasted {
                        bytes,
                        mime,
                        drop_screen_pos,
                    } => {
                        app.handle_media_pasted(bytes, &mime, drop_screen_pos, &qh_bg);
                    }
                    BgMessage::FolderSearchResults { seq, hits } => {
                        if seq == app.controller.folder_search_seq {
                            app.controller.folder_search_hits = hits;
                            app.controller.folder_search_in_progress = false;
                            app.controller.quick_switcher_selected = 0;
                            app.controller.quick_switcher_scroll = 0;
                            app.request_redraw(&qh_bg);
                        }
                    }
                    BgMessage::TileRendered {
                        is_right_split,
                        key,
                        image,
                    } => {
                        app.pending_tile_renders.remove(&(is_right_split, key));
                        if is_right_split {
                            if let Some(sp) = app.split_pane.as_mut() {
                                sp.tile_cache.insert(key, image);
                            }
                        } else {
                            app.tile_cache.insert(key, image);
                        }
                        app.request_redraw(&qh_bg);
                    }
                    BgMessage::ZoomSettled(seq) => {
                        if seq == app.zoom_seq && !app.pinch.active {
                            app.request_redraw(&qh_bg);
                        }
                    }
                    BgMessage::SaveCompleted {
                        pdf_path,
                        saved_revision,
                        result,
                    } => {
                        app.handle_save_completed(pdf_path, saved_revision, result, &qh_bg);
                    }
                }
            }
        })
        .map_err(|e| format!("failed to insert bg channel: {e}"))?;

    // Local-only Unix domain socket IPC for live MCP server + single-instance tab routing!
    let sock_path = default_socket_path();
    if let Ok(ipc_server) = IpcServer::bind(&sock_path) {
        let qh_ipc = qh.clone();
        let _ = loop_handle.insert_source(
            Generic::new(ipc_server, Interest::READ, Mode::Level),
            move |_readiness, server, app: &mut WaylandApp| {
                let mut mutated = false;
                let _ = server.accept_and_handle(|req| {
                    // Internal single-instance tab forwarding (`covalence other.pdf` -> opens tab!)
                    if req.tool == "covalence/open_tabs" {
                        let mut opened = 0usize;
                        if let Some(arr) = req.args.get("paths").and_then(|v| v.as_array()) {
                            for item in arr {
                                if let Some(p_str) = item.as_str() {
                                    app.open_new_tab(Path::new(p_str), &qh_ipc);
                                    opened += 1;
                                    mutated = true;
                                }
                            }
                        }
                        return IpcResponse::ok(serde_json::json!({ "opened": opened }));
                    }
                    let pdf_ref: Option<&dyn PdfEngine> =
                        app.pdf_engine.as_deref().map(|e| e as &dyn PdfEngine);
                    let ocr_ref: &dyn OcrBackend = &*app.ocr_backend;
                    let rev_before = app.doc.revision;
                    match execute_tool_on_doc(
                        &mut app.doc,
                        pdf_ref,
                        Some(ocr_ref),
                        &req.tool,
                        &req.args,
                    ) {
                        Ok(val) => {
                            if app.doc.revision != rev_before || req.tool == "trigger_scan" {
                                if app.doc.revision == rev_before {
                                    app.doc.bump_revision();
                                }
                                mutated = true;
                                let _ = save_sidecar(&app.doc, true);
                            }
                            IpcResponse::ok(val)
                        }
                        Err(e) => IpcResponse::err(e),
                    }
                });
                if mutated {
                    app.request_redraw(&qh_ipc);
                }
                Ok(PostAction::Continue)
            },
        );
    }

    // Event-driven 30s crash-safe auto-draft sidecar timer (zero busy polling, zero PDF re-bake!)
    let _ = loop_handle.insert_source(
        Timer::from_duration(Duration::from_secs(30)),
        move |_, _, app: &mut WaylandApp| {
            app.save_dirty_drafts();
            TimeoutAction::ToDuration(Duration::from_secs(30))
        },
    );

    let ocr_backend = Arc::new(HybridOcrBackend::new(
        config.tesseract_lang_string(),
        std::env::var("TESSDATA_PREFIX").ok(),
    ));
    let (ocr_worker, all_cached) = if let Some(ref eng) = pdf_engine {
        let bg_tx_ocr = bg_tx.clone();
        let w = OcrWorker::spawn(
            Arc::clone(eng) as Arc<dyn PdfEngine>,
            Arc::clone(&ocr_backend) as Arc<dyn OcrBackend>,
            Some(Arc::new(move || {
                let _ = bg_tx_ocr.send(BgMessage::OcrReady);
            })),
        );
        // Enqueue unscanned original pages: immediate page 1 first, sliding window for long docs (> 16 pages)
        let mut scan_jobs = Vec::new();
        let initial_limit = if doc.pages.len() <= 16 {
            doc.pages.len()
        } else {
            6.min(doc.pages.len())
        };
        for (idx, pg) in doc.pages.iter().enumerate().take(initial_limit) {
            if !pg.scanned {
                if let PageKind::Original { orig_page_index } = pg.kind {
                    scan_jobs.push((idx, orig_page_index, pg.base_width, pg.base_height));
                }
            }
        }
        let all_cached = doc.pages.iter().all(|p| p.scanned);
        if !scan_jobs.is_empty() {
            w.enqueue_pages(scan_jobs, 0);
        }
        (Some(w), all_cached)
    } else {
        (None, false)
    };

    let mut controller = AppController::new(&config);
    if all_cached {
        let total_f: usize = doc.pages.iter().map(|p| p.active_fields().len()).sum();
        controller.scan_status = format!("Cached ({} fields)", total_f);
    }
    if doc.external_edit_warning {
        controller.set_toast(
            "WARNING: PDF modified externally! Use :w! to overwrite or :export <new.pdf>",
        );
    }

    let canvas =
        TinySkiaCanvas::with_default_font_path(config.default_font.as_deref().map(Path::new));

    let mut app = WaylandApp {
        conn,
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        _compositor_state: compositor_state,
        shm,
        _xdg_shell: xdg_shell,
        pool,
        window,
        loop_handle,
        _viewporter: viewporter,
        wp_viewport,
        _fractional_scale_mgr: fractional_scale_mgr,
        _fractional_scale: fractional_scale,
        scale_factor: 1.0,
        has_fractional_scale: false,
        pointer_gestures,
        pinch_gesture: None,
        pinch: PinchState::default(),
        cursor_shape_mgr,
        cursor_shape_device: None,
        pointer_enter_serial: None,
        os_pointer_hidden: false,
        os_pointer_col_resize: false,
        os_pointer_hand: false,
        last_custom_cursor_shown: false,
        tablet_manager,
        tablet_seats: Vec::new(),
        tablets: Vec::new(),
        tablet_tools: Vec::new(),
        tablet_pads: Vec::new(),
        tablet_pad_groups: Vec::new(),
        pad_button_codes: Vec::new(),
        stylus: StylusFrameState::default(),
        text_input_manager,
        text_input: None,
        ime: ImeState::default(),
        data_device_manager,
        data_device: None,
        copy_source: None,
        clipboard_text: String::new(),
        clipboard_png: None,
        last_input_serial: 0,
        keyboard: None,
        pointer: None,
        modifiers: Modifiers::default(),
        pointer_left_down: false,
        pointer_pan_last: None,
        last_pointer_screen: Point::new(0.0, 0.0),
        using_stylus: false,
        dragging_right_width: false,
        dragging_right_corner: None,
        dragging_section_splitter: None,
        dragging_width_slider: None,
        dragging_picker: None,
        last_hover_in_ui: false,
        hold_snap_timer: None,
        laser_fade_timer: None,
        ocr_pages_since_save: 0,
        font_dropdown_open: false,
        font_dropdown_anchor: None,
        font_dropdown_families: Vec::new(),
        font_dropdown_scroll: 0,
        width: 1100,
        height: 850,
        is_fullscreen: false,
        configured: false,
        frame_in_flight: false,
        needs_redraw: true,
        exit: false,
        config,
        theme,
        doc,
        controller,
        canvas,
        pdf_engine,
        ocr_backend,
        ocr_worker,
        launcher,
        tile_cache: TileCache::new(PRIMARY_TILE_CACHE_BYTES),
        pending_tile_renders: std::collections::HashSet::new(),
        zoom_seq: 0,
        bg_tx,
        outline,
        stamps,
        signatures,
        recent_files,
        diff_session: None,
        dnd_offer_mime: None,
        dnd_screen_pos: None,
        signing_pad_drawing: false,
        signing_pad_stabilizer: None,
        pending_snip_png: None,
        split_pane: None,
        split_focus_right: false,
        split_ratio: 0.5,
        dragging_split_divider: false,
        split_left_buf: Vec::new(),
        split_right_buf: Vec::new(),
        tabs: if initial_entries.is_empty() {
            Vec::new()
        } else {
            vec![None]
        },
        active_tab: 0,
        save_status: SaveStatus::Idle,
        in_flight_saves: 0,
        pending_exit_after_save: false,
        hovered_gap_after: None,
        hovered_link: None,
        hovered_inspector_page: None,
        links_loaded_pages: std::collections::HashSet::new(),
        last_draft_revision: 0,
    };

    if let Some((pg, zm, px, py)) = first_view {
        app.controller.page_index = pg.min(app.doc.page_count().saturating_sub(1));
        app.controller.zoom = zm.clamp(0.25, 6.0);
        app.controller.pan_x = px;
        app.controller.pan_y = py;
    }
    app.last_draft_revision = app.doc.revision;

    // Open any additional restored-session or CLI PDFs as background tabs right away
    for (extra_path, view_opt) in initial_entries.iter().skip(1) {
        if let Ok((extra_doc, extra_eng)) = open_document(extra_path, &app.config) {
            let extra_outline: Vec<OutlineDisplayEntry> = extra_eng
                .outline()
                .into_iter()
                .map(|e| OutlineDisplayEntry {
                    title: e.title,
                    page_index: e.page_index,
                    depth: e.depth,
                })
                .collect();
            let (extra_ocr, extra_scan) = app.spawn_ocr_worker_for_doc(&extra_doc, &extra_eng);
            let (pg, zm, px, py) = view_opt.unwrap_or((0, 1.0, 0.0, 0.0));
            let pg = pg.min(extra_doc.page_count().saturating_sub(1));
            let init_rev = extra_doc.revision;
            app.tabs.push(Some(ParkedDocumentTab {
                doc: extra_doc,
                pdf_engine: extra_eng,
                ocr_worker: extra_ocr,
                tile_cache: TileCache::new(PRIMARY_TILE_CACHE_BYTES),
                outline: extra_outline,
                page_index: pg,
                zoom: zm.clamp(0.25, 6.0),
                pan_x: px,
                pan_y: py,
                focused_field: None,
                save_status: SaveStatus::Idle,
                scan_status: extra_scan,
                marks: Vec::new(),
                links_loaded_pages: std::collections::HashSet::new(),
                last_draft_revision: init_rev,
            }));
        }
    }
    if target_active_tab > 0 && target_active_tab < app.tabs.len() {
        app.switch_to_tab(target_active_tab, &qh);
    }

    if let Some(diff_p) = initial_diff_pdf {
        app.apply_command(
            AppCommand::OpenDiff {
                path: diff_p.to_path_buf(),
            },
            &qh,
        );
    }

    // Bind tablet, IME (`zwp_text_input_v3`), and clipboard (`wl_data_device`) for existing seats
    let existing_seats: Vec<wl_seat::WlSeat> = app.seat_state.seats().collect();
    for seat in existing_seats {
        app.bind_seat_extensions(&seat, &qh);
    }

    while !app.exit {
        event_loop
            .dispatch(None, &mut app)
            .map_err(|e| format!("event loop error: {e}"))?;
    }

    // Persist session state on clean exit whenever `restore_session` is enabled
    if app.config.restore_session || force_restore {
        let _ = app.save_session_state();
    }

    Ok(())
}

fn to_render_mode(m: AppMode) -> RenderMode {
    match m {
        AppMode::Normal => RenderMode::Normal,
        AppMode::Navigate => RenderMode::Navigate,
        AppMode::Insert => RenderMode::Insert,
        AppMode::Pen => RenderMode::Pen,
        AppMode::Visual => RenderMode::Visual,
        AppMode::Command => RenderMode::Command,
    }
}

fn to_render_tool(t: AppPenTool) -> RenderPenTool {
    match t {
        AppPenTool::Cursor => RenderPenTool::Cursor,
        AppPenTool::Pen => RenderPenTool::Pen,
        AppPenTool::Highlighter => RenderPenTool::Highlighter,
        AppPenTool::Eraser => RenderPenTool::Eraser,
        AppPenTool::Pan => RenderPenTool::Pan,
        AppPenTool::TextField => RenderPenTool::TextField,
        AppPenTool::Shape(s) => RenderPenTool::Shape(s),
        AppPenTool::Select => RenderPenTool::Select,
        AppPenTool::Geometry => RenderPenTool::Geometry,
        AppPenTool::Laser => RenderPenTool::Laser,
    }
}

fn from_render_tool(t: RenderPenTool) -> AppPenTool {
    match t {
        RenderPenTool::Cursor => AppPenTool::Cursor,
        RenderPenTool::Pen => AppPenTool::Pen,
        RenderPenTool::Highlighter => AppPenTool::Highlighter,
        RenderPenTool::Eraser => AppPenTool::Eraser,
        RenderPenTool::Pan => AppPenTool::Pan,
        RenderPenTool::TextField => AppPenTool::TextField,
        RenderPenTool::Shape(s) => AppPenTool::Shape(s),
        RenderPenTool::Select => AppPenTool::Select,
        RenderPenTool::Geometry => AppPenTool::Geometry,
        RenderPenTool::Laser => AppPenTool::Laser,
    }
}

fn translate_key(ev: &KeyEvent) -> Option<KeyInput> {
    match ev.keysym {
        Keysym::Escape => Some(KeyInput::Escape),
        Keysym::Return | Keysym::KP_Enter => Some(KeyInput::Enter),
        Keysym::Tab => Some(KeyInput::Tab),
        Keysym::ISO_Left_Tab => Some(KeyInput::BackTab),
        Keysym::BackSpace => Some(KeyInput::Backspace),
        Keysym::Delete => Some(KeyInput::Delete),
        // Always register Space reliably regardless of XKB compose / modifier / repeat state
        Keysym::space | Keysym::KP_Space => Some(KeyInput::Char(' ')),
        Keysym::Left => Some(KeyInput::Left),
        Keysym::Right => Some(KeyInput::Right),
        Keysym::Up => Some(KeyInput::Up),
        Keysym::Down => Some(KeyInput::Down),
        Keysym::Home => Some(KeyInput::Home),
        Keysym::End => Some(KeyInput::End),
        Keysym::Page_Up => Some(KeyInput::PageUp),
        Keysym::Page_Down => Some(KeyInput::PageDown),
        _ => {
            if let Some(ch) = ev
                .utf8
                .as_deref()
                .and_then(|s| s.chars().next())
                .filter(|c| !c.is_control())
            {
                Some(KeyInput::Char(ch))
            } else {
                // Fallback for Ctrl+key (e.g., Ctrl-r) or when utf8 is None
                ev.keysym
                    .key_char()
                    .filter(|c| !c.is_control())
                    .map(KeyInput::Char)
            }
        }
    }
}

impl CompositorHandler for WaylandApp {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if !self.has_fractional_scale && new_factor >= 1 {
            self.scale_factor = new_factor as f32;
            self.request_redraw(qh);
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        self.frame_in_flight = false;
        if self.needs_redraw {
            self.draw(qh);
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for WaylandApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for WaylandApp {
    fn request_close(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &Window) {
        self.request_app_close(qh);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        if let Some(w) = configure.new_size.0 {
            self.width = w.get();
        }
        if let Some(h) = configure.new_size.1 {
            self.height = h.get();
        }
        self.is_fullscreen = configure.is_fullscreen();
        self.configured = true;
        self.frame_in_flight = false;
        self.draw(qh);
    }
}

impl SeatHandler for WaylandApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.bind_seat_extensions(&seat, qh);
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            let qh_rep = qh.clone();
            self.keyboard = self
                .seat_state
                .get_keyboard_with_repeat(
                    qh,
                    &seat,
                    None,
                    self.loop_handle.clone(),
                    Box::new(move |app, _kb, ev| {
                        if let Some(key) = translate_key(&ev) {
                            let cmd = app.controller.handle_key(
                                &mut app.doc,
                                &mut app.config,
                                key,
                                app.modifiers,
                            );
                            app.apply_command(cmd, &qh_rep);
                        }
                    }),
                )
                .ok();
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            if let Ok(ptr) = self.seat_state.get_pointer(qh, &seat) {
                if let Some(gestures) = &self.pointer_gestures {
                    self.pinch_gesture = Some(gestures.get_pinch_gesture(&ptr, qh, ()));
                }
                if let Some(csm) = &self.cursor_shape_mgr {
                    self.cursor_shape_device = Some(csm.get_pointer(&ptr, qh, ()));
                }
                self.pointer = Some(ptr);
            }
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Some(kb) = self.keyboard.take() {
                kb.release();
            }
        }
        if capability == Capability::Pointer {
            if let Some(pinch) = self.pinch_gesture.take() {
                pinch.destroy();
            }
            if let Some(dev) = self.cursor_shape_device.take() {
                dev.destroy();
            }
            self.pointer_enter_serial = None;
            self.os_pointer_hidden = false;
            self.os_pointer_col_resize = false;
            if let Some(ptr) = self.pointer.take() {
                ptr.release();
            }
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for WaylandApp {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.last_input_serial = serial;
        if let Some(key) = translate_key(&event) {
            if self.launcher.is_some() {
                self.handle_launcher_key(key, qh);
                return;
            }
            if self.diff_session.is_some() && self.controller.mode != AppMode::Command {
                match key {
                    KeyInput::Escape => {
                        self.apply_command(AppCommand::CloseDiff, qh);
                        return;
                    }
                    KeyInput::Char('n') | KeyInput::Right | KeyInput::PageDown => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.jump_next_change();
                        }
                        self.request_redraw(qh);
                        return;
                    }
                    KeyInput::Char('p') | KeyInput::Left | KeyInput::PageUp => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.jump_prev_change();
                        }
                        self.request_redraw(qh);
                        return;
                    }
                    KeyInput::Char('1') => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.view_mode = DiffViewMode::SideBySide;
                        }
                        self.request_redraw(qh);
                        return;
                    }
                    KeyInput::Char('2') => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.view_mode = DiffViewMode::Overlay;
                        }
                        self.request_redraw(qh);
                        return;
                    }
                    KeyInput::Char('3') => {
                        if let Some(ds) = self.diff_session.as_mut() {
                            ds.view_mode = DiffViewMode::TextDiff;
                        }
                        self.request_redraw(qh);
                        return;
                    }
                    _ => {}
                }
            }
            let cmd = self
                .controller
                .handle_key(&mut self.doc, &mut self.config, key, self.modifiers);
            self.apply_command(cmd, qh);
        }
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        _: KeyEvent,
    ) {
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: SctkModifiers,
        _layout: u32,
    ) {
        self.modifiers = Modifiers {
            ctrl: modifiers.ctrl,
            alt: modifiers.alt,
            shift: modifiers.shift,
        };
    }
}

impl PointerHandler for WaylandApp {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        // Mouse/trackpad events ALWAYS use the real OS cursor (never draw a fake cursor!)
        self.using_stylus = false;
        if self.launcher.is_some() {
            self.handle_launcher_pointer(events, qh);
            return;
        }
        let mut need_redraw = false;
        for ev in events {
            let screen_pt = Point::new(ev.position.0 as f32, ev.position.1 as f32);
            self.last_pointer_screen = screen_pt;
            let in_right = self.is_in_right_split(screen_pt);
            let (hit_page, page_pt) = self.screen_to_page_hit(screen_pt);
            if !in_right && !self.right_split_has_active_drag() {
                self.controller.hover_page_index = hit_page;
                self.controller.hover_screen_pos = Some(screen_pt);
                if let Some(sp) = self.split_pane.as_mut() {
                    sp.hover_screen_pos = None;
                    sp.hover_page_pos = None;
                }
            }

            match ev.kind {
                PointerEventKind::Enter { serial, .. } => {
                    let _ = pointer;
                    self.pointer_enter_serial = Some(serial);
                    // Force a clean initial sync so OS cursor is hidden iff custom cursor is shown.
                    self.os_pointer_hidden = !self.wants_custom_pointer_cursor(screen_pt);
                    self.sync_os_pointer_cursor(screen_pt);
                    need_redraw = true;
                }
                PointerEventKind::Motion { .. } => {
                    self.sync_os_pointer_cursor(screen_pt);
                    if self.handle_active_ui_drag_motion(screen_pt, qh) {
                        continue;
                    }
                    if self.right_split_has_active_drag()
                        || (in_right && !self.pointer_left_down && self.pointer_pan_last.is_none())
                    {
                        self.handle_right_split_motion(screen_pt, 0.7, 0.0, 0.0, qh);
                        continue;
                    }
                    if let Some(prev) = self.pointer_pan_last {
                        let dx = screen_pt.x - prev.x;
                        let dy = screen_pt.y - prev.y;
                        self.pointer_pan_last = Some(screen_pt);
                        self.controller.pan_x += dx;
                        self.controller.pan_y += dy;
                        self.clamp_pan();
                        let active_page = self.viewport().closest_page_to_center(&self.doc);
                        if active_page != self.controller.page_index {
                            self.controller.page_index = active_page;
                            self.ensure_scan_window(active_page);
                        }
                        need_redraw = true;
                        continue;
                    }
                    // Screen-space locked margin drag (supports expanding TOP edge upward even when page_index > 0!)
                    if self.pointer_left_down && self.controller.is_dragging_margin() {
                        if self.controller.update_margin_drag_screen(&mut self.doc, screen_pt) {
                            need_redraw = true;
                        }
                        continue;
                    }
                    // Ignore canvas drawing/erasing when dragging underneath the Left Rail, Right Inspector, or Statusline.
                    if self.pointer_left_down
                        && self.point_in_chrome_bars(screen_pt)
                        && (self.controller.active_stroke.is_some()
                            || self.controller.is_erasing()
                            || self.controller.draft_shape_start.is_some())
                    {
                        need_redraw = true;
                        continue;
                    }
                    // Live click-and-drag character selection inside the focused Insert-mode text field!
                    if self.pointer_left_down && self.controller.insert_text_dragging {
                        if let Some(fid) = self.controller.focused_field.clone() {
                            if let Some(field) = self
                                .doc
                                .pages
                                .get(self.controller.page_index)
                                .and_then(|p| p.find_field(&fid))
                            {
                                let cidx = hit_test_field_char_index(
                                    &self.canvas.font_atlas,
                                    field,
                                    page_pt,
                                    self.config.min_font_size_pt,
                                    self.config.force_default_font,
                                );
                                self.controller.drag_insert_selection_to(cidx);
                                need_redraw = true;
                                continue;
                            }
                        }
                    }
                    let cmd = self.controller.handle_pointer_motion(
                        &mut self.doc,
                        &self.config,
                        page_pt,
                        self.pointer_left_down,
                        self.modifiers,
                    );
                    if self.pointer_left_down {
                        self.update_hold_snap_on_motion(page_pt, qh);
                    }
                    if !self.pointer_left_down {
                        // Track inter-page gap hover (only when no modal/popup or chrome bar is under cursor)
                        let new_gap_hover = if !self.has_any_popup_open()
                            && !self.point_in_chrome_bars(screen_pt)
                            && !self.is_pointer_over_ui(screen_pt)
                            && !in_right
                        {
                            self.viewport().hit_test_page_gap(&self.doc, screen_pt)
                        } else {
                            None
                        };
                        if new_gap_hover != self.hovered_gap_after {
                            self.hovered_gap_after = new_gap_hover;
                            need_redraw = true;
                        }
                        // Track interactive PDF hyperlink hover in Cursor / Normal modes
                        let can_hover_link = !self.has_any_popup_open()
                            && !self.point_in_chrome_bars(screen_pt)
                            && !self.is_pointer_over_ui(screen_pt)
                            && !in_right
                            && matches!(
                                (self.controller.mode, self.controller.effective_pen_tool()),
                                (AppMode::Normal, _)
                                    | (AppMode::Navigate, _)
                                    | (AppMode::Pen, AppPenTool::Cursor)
                            );
                        let new_link_hover = if can_hover_link {
                            self.doc.pages.get(hit_page).and_then(|pg| {
                                pg.links
                                    .iter()
                                    .position(|l| l.rect.inflate(1.5).contains_point(page_pt))
                                    .map(|li| (hit_page, li))
                            })
                        } else {
                            None
                        };
                        if new_link_hover != self.hovered_link {
                            self.hovered_link = new_link_hover;
                            self.sync_os_pointer_cursor(screen_pt);
                            need_redraw = true;
                        }
                        // Track Right Inspector `PAGES` row hover for floating thumbnail preview card
                        let new_insp_page = if !self.has_any_popup_open()
                            && self
                                .right_inspector_panel_bounds()
                                .is_some_and(|r| r.contains_point(screen_pt))
                        {
                            let (_, _, hits) = right_inspector_hit_rects_for_tool(
                                self.width as f32,
                                self.height as f32,
                                self.controller.right_panel_folded,
                                self.controller.right_panel_width,
                                self.controller.right_panel_popped_out,
                                self.controller.right_panel_float_size,
                                self.controller.right_section_weights,
                                self.active_palette_color_count(),
                                self.signatures.signatures.len() + self.stamps.all_stamps().len(),
                                self.doc.page_count(),
                                self.controller.pages_scroll,
                                self.doc.bookmarks.len(),
                                &self.outline,
                                &self.controller.marks,
                                self.controller.toc_scroll,
                                to_render_tool(self.controller.effective_pen_tool()),
                            );
                            hits.into_iter().find_map(|h| {
                                if !h.rect.contains_point(screen_pt) {
                                    return None;
                                }
                                match h.action {
                                    RightInspectorHit::PageJump(idx)
                                    | RightInspectorHit::PageRotateCcw(idx)
                                    | RightInspectorHit::PageRotateCw(idx)
                                    | RightInspectorHit::PageInsertAfter(idx)
                                    | RightInspectorHit::PageDelete(idx) => Some((idx, h.rect)),
                                    _ => None,
                                }
                            })
                        } else {
                            None
                        };
                        if new_insp_page != self.hovered_inspector_page {
                            self.hovered_inspector_page = new_insp_page;
                            need_redraw = true;
                        }
                        // High-FPS cursor tracking whenever showing a custom cursor, ghost text box,
                        // armed stamp, or hovering interactive UI chrome!
                        let in_ui = self.is_pointer_over_ui(screen_pt);
                        let custom_cursor = self.wants_custom_pointer_cursor(screen_pt);
                        let cursor_preview = custom_cursor
                            || self.last_custom_cursor_shown
                            || self.controller.hint_mode
                            || self.controller.pen_tool == AppPenTool::TextField
                            || self.controller.active_stamp.is_some();
                        if in_ui || self.last_hover_in_ui || cursor_preview {
                            need_redraw = true;
                        }
                        self.last_hover_in_ui = in_ui;
                        self.last_custom_cursor_shown = custom_cursor;
                    }
                    if matches!(cmd, AppCommand::Redraw) {
                        need_redraw = true;
                    } else if !matches!(cmd, AppCommand::None) {
                        self.apply_command(cmd, qh);
                    }
                }
                PointerEventKind::Press { button, serial, .. } => {
                    self.last_input_serial = serial;
                    // Fallback for compositors forwarding Wacom tablet pad buttons via wl_pointer
                    if (0x100..=0x103).contains(&button) || (0x113..=0x116).contains(&button) {
                        let idx = self.resolve_pad_button_index(button);
                        let cmd = self.controller.handle_tablet(
                            &mut self.doc,
                            &self.config,
                            TabletInputEvent::PadButton { index: idx },
                        );
                        self.apply_command(cmd, qh);
                        continue;
                    }
                    // Middle mouse button (0x112) grabs camera/pan on whichever pane the cursor is over!
                    if button == 0x112 {
                        self.controller.unfocus_text_field(&mut self.doc);
                        self.sync_text_input();
                        if in_right {
                            self.handle_right_split_press(screen_pt, 0.7, 0.0, 0.0, false, true, qh);
                        } else {
                            self.pointer_pan_last = Some(screen_pt);
                            self.controller.pan_grab_active = true;
                            need_redraw = true;
                        }
                        continue;
                    }
                    // Linux BTN_LEFT == 0x110 (272)
                    if button == 0x110 {
                        // ALWAYS test UI chrome (Left Tool Rail, Right Inspector, Find Bar, modals) first!
                        if self.try_handle_ui_click(screen_pt, qh) {
                            continue;
                        }
                        // Route to right split pane if cursor is on the right half!
                        if in_right {
                            self.controller.unfocus_text_field(&mut self.doc);
                            self.sync_text_input();
                            self.handle_right_split_press(
                                screen_pt, 0.7, 0.0, 0.0, false, false, qh,
                            );
                            continue;
                        }
                        self.split_focus_right = false;
                        // Screen-space margin edge hit-test FIRST so dragging `MarginEdge::Top` upward
                        // on any page `> 0` locks onto that exact page instead of colliding with the page above!
                        if !self.has_any_popup_open() && !self.point_in_chrome_bars(screen_pt) {
                            if let Some((m_page, m_edge)) =
                                self.viewport()
                                    .hit_test_margin_edge_screen(&self.doc, screen_pt, 20.0)
                            {
                                if self.controller.begin_margin_drag_screen(
                                    &mut self.doc,
                                    &self.config,
                                    m_page,
                                    m_edge,
                                    screen_pt,
                                ) {
                                    self.pointer_left_down = true;
                                    self.sync_text_input();
                                    need_redraw = true;
                                    continue;
                                }
                            }
                        }
                        // Click in the center band of an inter-page gap -> arm Vim note-page insertion!
                        if !self.has_any_popup_open()
                            && !self.point_in_chrome_bars(screen_pt)
                        {
                            if let Some(after_idx) =
                                self.viewport().hit_test_page_gap(&self.doc, screen_pt)
                            {
                                self.controller.unfocus_text_field(&mut self.doc);
                                self.controller.clear_all_selections();
                                self.controller.pending_gap_insert_after = Some(after_idx);
                                self.controller.set_toast(
                                    "Type to insert a new note page here (Esc to cancel)",
                                );
                                self.sync_text_input();
                                need_redraw = true;
                                continue;
                            }
                        }
                        if self.controller.pending_gap_insert_after.is_some() {
                            self.controller.pending_gap_insert_after = None;
                            self.sync_text_input();
                            need_redraw = true;
                        }
                        // Interactive PDF hyperlink click (in Cursor / Normal / Navigate mode when not clicking a text field!)
                        if !self.has_any_popup_open()
                            && !self.point_in_chrome_bars(screen_pt)
                            && matches!(
                                (self.controller.mode, self.controller.effective_pen_tool()),
                                (AppMode::Normal, _)
                                    | (AppMode::Navigate, _)
                                    | (AppMode::Pen, AppPenTool::Cursor)
                            )
                        {
                            let over_field = self.doc.pages.get(hit_page).is_some_and(|pg| {
                                pg.active_fields()
                                    .iter()
                                    .any(|f| f.rect.contains_point(page_pt))
                            });
                            if !over_field {
                                if let Some(target) = self
                                    .doc
                                    .pages
                                    .get(hit_page)
                                    .and_then(|pg| pg.link_at(page_pt))
                                    .map(|l| l.target.clone())
                                {
                                    self.controller.unfocus_text_field(&mut self.doc);
                                    let lcmd = self.controller.activate_pdf_link(&self.doc, &target);
                                    self.apply_command(lcmd, qh);
                                    continue;
                                }
                            }
                        }
                        if self.controller.mode == AppMode::Pen
                            && self.controller.effective_pen_tool() == AppPenTool::Pan
                        {
                            self.controller.unfocus_text_field(&mut self.doc);
                            self.sync_text_input();
                            self.pointer_pan_last = Some(screen_pt);
                            self.controller.pan_grab_active = true;
                            need_redraw = true;
                            continue;
                        }
                        self.controller.page_index = hit_page;
                        self.pointer_left_down = true;
                        let cmd = self.controller.handle_pointer_down(
                            &mut self.doc,
                            &self.config,
                            page_pt,
                            PointerButton::Left,
                            self.modifiers,
                        );
                        if self.controller.laser_drawing {
                            self.cancel_laser_fade_timer();
                        }
                        if self.controller.active_stroke.is_some() {
                            self.arm_hold_snap_timer(qh);
                        }
                        // Position exact caret & begin click-drag text selection when clicking a text field!
                        if self.controller.mode == AppMode::Insert
                            && !self.controller.is_dragging_field()
                        {
                            if let Some(fid) = self.controller.focused_field.clone() {
                                if let Some(field) = self
                                    .doc
                                    .pages
                                    .get(self.controller.page_index)
                                    .and_then(|p| p.find_field(&fid))
                                {
                                    if field.field_type != FieldType::Checkbox
                                        && field.rect.contains_point(page_pt)
                                    {
                                        let cidx = hit_test_field_char_index(
                                            &self.canvas.font_atlas,
                                            field,
                                            page_pt,
                                            self.config.min_font_size_pt,
                                            self.config.force_default_font,
                                        );
                                        self.controller
                                            .set_insert_click_pos(cidx, self.modifiers.shift);
                                    }
                                }
                            }
                        }
                        if matches!(cmd, AppCommand::Redraw) {
                            need_redraw = true;
                        } else if !matches!(cmd, AppCommand::None) {
                            self.apply_command(cmd, qh);
                        }
                    }
                }
                PointerEventKind::Release { button, .. } => {
                    if button == 0x110 && self.finish_active_ui_drag(qh) {
                        self.pointer_left_down = false;
                        continue;
                    }
                    if (button == 0x110 || button == 0x112) && self.handle_right_split_release(qh) {
                        self.pointer_left_down = false;
                        continue;
                    }
                    if button == 0x112 || (button == 0x110 && self.pointer_pan_last.is_some()) {
                        self.pointer_pan_last = None;
                        self.controller.pan_grab_active = false;
                        need_redraw = true;
                        continue;
                    }
                    if button == 0x110 {
                        self.pointer_left_down = false;
                        if self.controller.insert_text_dragging {
                            self.controller.finish_insert_text_drag();
                            need_redraw = true;
                            continue;
                        }
                        self.cancel_hold_snap_timer();
                        let was_laser = self.controller.laser_drawing;
                        let cmd = self.controller.handle_pointer_up(&mut self.doc);
                        if was_laser && !self.controller.laser_trails.is_empty() {
                            self.arm_laser_fade_timer(qh);
                        }
                        if matches!(cmd, AppCommand::Redraw) {
                            need_redraw = true;
                        } else if !matches!(cmd, AppCommand::None) {
                            self.apply_command(cmd, qh);
                        }
                    }
                }
                PointerEventKind::Axis {
                    vertical,
                    horizontal,
                    ..
                } => {
                    if self.controller.help_open {
                        let step = if vertical.absolute > 0.0 {
                            2
                        } else if vertical.absolute < 0.0 {
                            -2
                        } else {
                            0
                        };
                        if step != 0 {
                            self.controller.scroll_help(step);
                            need_redraw = true;
                        }
                        continue;
                    }
                    // Wheel-scroll inside the open Native Installed Font Family popdown!
                    if self.font_dropdown_open {
                        if let Some(anchor) = self.font_dropdown_anchor {
                            let (panel, _) = font_dropdown_hit_rects(
                                self.width as f32,
                                self.height as f32,
                                anchor,
                                &self.font_dropdown_families,
                                self.font_dropdown_scroll,
                            );
                            if panel.contains_point(screen_pt) {
                                let step: isize = if vertical.absolute > 0.0 {
                                    2
                                } else if vertical.absolute < 0.0 {
                                    -2
                                } else {
                                    0
                                };
                                if step != 0 {
                                    let max_s = self.font_dropdown_families.len().saturating_sub(10);
                                    self.font_dropdown_scroll = (self.font_dropdown_scroll as isize + step)
                                        .clamp(0, max_s as isize)
                                        as usize;
                                    need_redraw = true;
                                }
                                continue;
                            }
                        }
                    }
                    // Shift+Scroll rotates active Geometry Tool smoothly!
                    if self.modifiers.shift && self.controller.geometry_tool.is_some() {
                        let step = if vertical.absolute > 0.0 {
                            5.0
                        } else if vertical.absolute < 0.0 {
                            -5.0
                        } else {
                            0.0
                        };
                        if step != 0.0 {
                            self.controller.rotate_geometry_tool(step, false);
                            need_redraw = true;
                            continue;
                        }
                    }
                    // Wheel-scroll Pages or TOC inside the Right Inspector when hovering over it!
                    // Fast O(1) bounding-box pre-check skips `right_inspector_hit_rects` on normal PDF scrolls!
                    if self
                        .right_inspector_panel_bounds()
                        .is_some_and(|r| r.contains_point(screen_pt))
                    {
                        let (panel_rect, _, hits) = right_inspector_hit_rects_for_tool(
                            self.width as f32,
                            self.height as f32,
                            self.controller.right_panel_folded,
                            self.controller.right_panel_width,
                            self.controller.right_panel_popped_out,
                            self.controller.right_panel_float_size,
                            self.controller.right_section_weights,
                            self.active_palette_color_count(),
                            self.signatures.signatures.len() + self.stamps.all_stamps().len(),
                            self.doc.page_count(),
                            self.controller.pages_scroll,
                            self.doc.bookmarks.len(),
                            &self.outline,
                            &self.controller.marks,
                            self.controller.toc_scroll,
                            to_render_tool(self.controller.effective_pen_tool()),
                        );
                        if panel_rect.contains_point(screen_pt) {
                            let step: isize = if vertical.absolute > 0.0 {
                                1
                            } else if vertical.absolute < 0.0 {
                                -1
                            } else {
                                0
                            };
                            if step != 0 {
                                // Check if cursor is in bottom section (Outline) vs Pages section
                                let in_toc = hits.iter().any(|h| {
                                    matches!(
                                        h.action,
                                        RightInspectorHit::TocPage(_)
                                            | RightInspectorHit::MarkPage(_)
                                    ) && screen_pt.y >= h.rect.y - 24.0
                                });
                                if in_toc {
                                    let max_s = (self.outline.len() + self.controller.marks.len())
                                        .saturating_sub(3);
                                    self.controller.toc_scroll = (self.controller.toc_scroll
                                        as isize
                                        + step)
                                        .clamp(0, max_s as isize)
                                        as usize;
                                } else {
                                    let max_p = self.doc.page_count().saturating_sub(2);
                                    self.controller.pages_scroll = (self.controller.pages_scroll
                                        as isize
                                        + step)
                                        .clamp(0, max_p as isize)
                                        as usize;
                                }
                                need_redraw = true;
                            }
                            continue;
                        }
                    }
                    if in_right {
                        let right_w = self.split_right_logical_width() as f32;
                        let local_x = screen_pt.x - self.primary_logical_width() as f32;
                        let mut did_zoom = false;
                        if let Some(sp) = self.split_pane.as_mut() {
                            if self.modifiers.ctrl {
                                let old_zoom = sp.zoom;
                                let factor = if vertical.absolute < 0.0 {
                                    1.12
                                } else {
                                    1.0 / 1.12
                                };
                                let new_zoom = (old_zoom * factor).clamp(0.35, 5.0);
                                let ratio = new_zoom / old_zoom.max(0.05);
                                let cx = right_w * 0.5;
                                sp.pan_x = (local_x - cx) - ((local_x - cx) - sp.pan_x) * ratio;
                                sp.pan_y =
                                    screen_pt.y - (screen_pt.y - sp.pan_y) * ratio;
                                sp.zoom = new_zoom;
                                did_zoom = true;
                            } else {
                                sp.pan_y -= vertical.absolute as f32 * 2.0;
                                sp.pan_x -= horizontal.absolute as f32 * 2.0;
                            }
                        }
                        self.clamp_right_split_pan();
                        if did_zoom {
                            self.schedule_zoom_settle();
                        }
                        need_redraw = true;
                        continue;
                    }
                    if self.modifiers.ctrl {
                        let old_zoom = self.controller.zoom;
                        let factor = if vertical.absolute < 0.0 {
                            1.12
                        } else {
                            1.0 / 1.12
                        };
                        let new_zoom = (old_zoom * factor).clamp(0.35, 5.0);
                        let ratio = new_zoom / old_zoom;
                        // Keep zoom centered around cursor position
                        let cx = self.primary_logical_width() as f32 * 0.5;
                        self.controller.pan_x = (screen_pt.x - cx)
                            - ((screen_pt.x - cx) - self.controller.pan_x) * ratio;
                        self.controller.pan_y =
                            screen_pt.y - (screen_pt.y - self.controller.pan_y) * ratio;
                        self.controller.zoom = new_zoom;
                        self.schedule_zoom_settle();
                    } else {
                        self.controller.pan_y -= vertical.absolute as f32 * 2.0;
                        self.controller.pan_x -= horizontal.absolute as f32 * 2.0;
                    }
                    self.clamp_pan();
                    let active_page = self.viewport().closest_page_to_center(&self.doc);
                    if active_page != self.controller.page_index {
                        self.controller.page_index = active_page;
                        self.ensure_scan_window(active_page);
                    }
                    need_redraw = true;
                }
                PointerEventKind::Leave { .. } => {
                    self.controller.hover_page_pos = None;
                    self.controller.hover_screen_pos = None;
                    self.hovered_inspector_page = None;
                    self.last_hover_in_ui = false;
                    self.last_custom_cursor_shown = false;
                    self.pointer_enter_serial = None;
                    self.os_pointer_hidden = false;
                    self.os_pointer_col_resize = false;
                    if let Some(sp) = self.split_pane.as_mut() {
                        sp.hover_screen_pos = None;
                        sp.hover_page_pos = None;
                    }
                    need_redraw = true;
                }
            }
        }
        if need_redraw {
            self.request_redraw(qh);
        }
    }
}

impl ShmHandler for WaylandApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for WaylandApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

// Fractional scale & viewporter dispatch for razor-sharp HiDPI rendering
impl Dispatch<WpViewporter, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: <WpViewporter as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: <WpViewport as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpFractionalScaleManagerV1,
        _: <WpFractionalScaleManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            if scale >= 120 {
                state.has_fractional_scale = true;
                state.scale_factor = (scale as f32 / 120.0).clamp(1.0, 4.0);
                state.request_redraw(qh);
            }
        }
    }
}

// Trackpad two-finger pinch-to-zoom (zwp_pointer_gestures_v1)
impl Dispatch<ZwpPointerGesturesV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpPointerGesturesV1,
        _: <ZwpPointerGesturesV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpPointerGesturePinchV1, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGesturePinchV1,
        event: zwp_pointer_gesture_pinch_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_pointer_gesture_pinch_v1::Event::Begin { fingers, .. } => {
                if fingers == 2 {
                    let target_right = state.split_pane.is_some()
                        && (state.is_in_right_split(state.last_pointer_screen)
                            || state.split_focus_right);
                    if target_right {
                        let split_x = state.primary_logical_width() as f32;
                        let right_w = state.split_right_logical_width() as f32;
                        let local_anchor = if state.is_in_right_split(state.last_pointer_screen) {
                            Point::new(
                                state.last_pointer_screen.x - split_x,
                                state.last_pointer_screen.y,
                            )
                        } else {
                            Point::new(right_w * 0.5, state.height as f32 * 0.5)
                        };
                        if let Some(sp) = state.split_pane.as_ref() {
                            state.split_focus_right = true;
                            state.pinch = PinchState {
                                active: true,
                                target_right: true,
                                base_zoom: sp.zoom,
                                base_pan_x: sp.pan_x,
                                base_pan_y: sp.pan_y,
                                anchor_screen: local_anchor,
                            };
                        }
                    } else {
                        state.pinch = PinchState {
                            active: true,
                            target_right: false,
                            base_zoom: state.controller.zoom,
                            base_pan_x: state.controller.pan_x,
                            base_pan_y: state.controller.pan_y,
                            anchor_screen: state.last_pointer_screen,
                        };
                    }
                }
            }
            zwp_pointer_gesture_pinch_v1::Event::Update { dx, dy, scale, .. } => {
                if state.pinch.active {
                    let new_zoom = (state.pinch.base_zoom * scale as f32).clamp(0.35, 5.0);
                    let ratio = new_zoom / state.pinch.base_zoom.max(0.05);
                    let anchor = state.pinch.anchor_screen;
                    if state.pinch.target_right {
                        let right_w = state.split_right_logical_width();
                        let cx = right_w as f32 * 0.5;
                        let sp_h = state.height as f32;
                        if let Some(sp) = state.split_pane.as_mut() {
                            sp.zoom = new_zoom;
                            sp.pan_x = (anchor.x - cx)
                                - ((anchor.x - cx) - state.pinch.base_pan_x) * ratio
                                + dx as f32;
                            sp.pan_y =
                                anchor.y - (anchor.y - state.pinch.base_pan_y) * ratio + dy as f32;
                            let sp_doc = sp.doc.as_ref().unwrap_or(&state.doc);
                            let sp_vp = ViewportTransform::new_logical(
                                right_w as f32,
                                sp_h,
                                sp.zoom,
                                sp.pan_x,
                                sp.pan_y,
                            );
                            sp.page_index = sp_vp.closest_page_to_center(sp_doc);
                        }
                        state.clamp_right_split_pan();
                    } else {
                        let cx = state.primary_logical_width() as f32 * 0.5;
                        state.controller.zoom = new_zoom;
                        state.controller.pan_x = (anchor.x - cx)
                            - ((anchor.x - cx) - state.pinch.base_pan_x) * ratio
                            + dx as f32;
                        state.controller.pan_y =
                            anchor.y - (anchor.y - state.pinch.base_pan_y) * ratio + dy as f32;
                        state.clamp_pan();
                        state.controller.page_index =
                            state.viewport().closest_page_to_center(&state.doc);
                    }
                    state.request_redraw(qh);
                }
            }
            zwp_pointer_gesture_pinch_v1::Event::End { .. } => {
                if state.pinch.active {
                    state.pinch.active = false;
                    // Trigger crisp full-resolution settle redraw + async high-DPI tile upgrade!
                    state.request_redraw(qh);
                }
            }
            _ => {}
        }
    }
}

// Direct zwp_tablet_manager_v2 dispatch implementations (ADR-0001)
impl Dispatch<ZwpTabletManagerV2, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpTabletManagerV2,
        _: <ZwpTabletManagerV2 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTabletSeatV2, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &ZwpTabletSeatV2,
        event: zwp_tablet_seat_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_seat_v2::Event::TabletAdded { id } => state.tablets.push(id),
            zwp_tablet_seat_v2::Event::ToolAdded { id } => state.tablet_tools.push(id),
            zwp_tablet_seat_v2::Event::PadAdded { id } => state.tablet_pads.push(id),
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandApp, ZwpTabletSeatV2, [
        zwp_tablet_seat_v2::EVT_TABLET_ADDED_OPCODE => (ZwpTabletV2, ()),
        zwp_tablet_seat_v2::EVT_TOOL_ADDED_OPCODE => (ZwpTabletToolV2, ()),
        zwp_tablet_seat_v2::EVT_PAD_ADDED_OPCODE => (ZwpTabletPadV2, ()),
    ]);
}

impl Dispatch<ZwpTabletV2, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpTabletV2,
        _: <ZwpTabletV2 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTabletToolV2, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        tool: &ZwpTabletToolV2,
        event: zwp_tablet_tool_v2::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_tool_v2::Event::Type {
                tool_type: WEnum::Value(tt),
            } => {
                state.stylus.is_eraser_end = tt == zwp_tablet_tool_v2::Type::Eraser;
            }
            zwp_tablet_tool_v2::Event::ProximityIn { serial, .. } => {
                state.using_stylus = true;
                state.stylus.in_proximity = true;
                // Hide system arrow so Covalence's custom pen/eraser radius cursor is unobscured
                tool.set_cursor(serial, None, 0, 0);
                let cmd = state.controller.handle_tablet(
                    &mut state.doc,
                    &state.config,
                    TabletInputEvent::ProximityIn {
                        is_eraser_end: state.stylus.is_eraser_end || state.stylus.barrel_eraser,
                    },
                );
                state.apply_command(cmd, qh);
            }
            zwp_tablet_tool_v2::Event::ProximityOut => {
                state.using_stylus = false;
                state.stylus.in_proximity = false;
                state.stylus.consumed_by_ui = false;
                state.stylus.barrel_pan = false;
                state.stylus.barrel_eraser = false;
                state.stylus.pan_last_screen = None;
                state.stylus.tip_down = false;
                state.controller.pan_grab_active = false;
                state.controller.hover_screen_pos = None;
                state.doc.commit_erase_session();
                let _ = state.handle_right_split_release(qh);
                if let Some(sp) = state.split_pane.as_mut() {
                    sp.hover_screen_pos = None;
                    sp.hover_page_pos = None;
                }
                let cmd = state.controller.handle_tablet(
                    &mut state.doc,
                    &state.config,
                    TabletInputEvent::ProximityOut,
                );
                state.apply_command(cmd, qh);
            }
            zwp_tablet_tool_v2::Event::Motion { x, y } => {
                state.stylus.surface_x = x;
                state.stylus.surface_y = y;
                state.stylus.motion_pending = true;
            }
            zwp_tablet_tool_v2::Event::Pressure { pressure } => {
                state.stylus.pressure = (pressure as f32 / 65535.0).clamp(0.0, 1.0);
            }
            zwp_tablet_tool_v2::Event::Tilt { tilt_x, tilt_y } => {
                state.stylus.tilt_x = tilt_x as f32;
                state.stylus.tilt_y = tilt_y as f32;
            }
            zwp_tablet_tool_v2::Event::Button {
                button,
                state: WEnum::Value(bs),
                ..
            } => {
                let pressed = bs == zwp_tablet_tool_v2::ButtonState::Pressed;
                // Linux evdev: BTN_STYLUS = 0x14b (331, Primary lower button) -> Pan / Camera Grab!
                //              BTN_STYLUS2 = 0x14c (332, Secondary upper button) -> Eraser!
                match button {
                    0x14b | 0 => {
                        state.stylus.barrel_pan = pressed;
                        state.controller.pan_grab_active = pressed;
                        if pressed {
                            state.controller.active_stroke = None;
                            state.doc.commit_erase_session();
                            state.stylus.pan_last_screen = Some(Point::new(
                                state.stylus.surface_x as f32,
                                state.stylus.surface_y as f32,
                            ));
                        } else {
                            state.stylus.pan_last_screen = None;
                        }
                    }
                    _ => {
                        // Secondary button (0x14c / BTN_STYLUS2, 0x149 / BTN_STYLUS3, or 1) -> Eraser
                        state.stylus.barrel_eraser = pressed;
                        state.controller.stylus_eraser_active =
                            state.stylus.is_eraser_end || state.stylus.barrel_eraser;
                        if !pressed {
                            state.doc.commit_erase_session();
                        }
                    }
                }
                state.request_redraw(qh);
            }
            zwp_tablet_tool_v2::Event::Down { serial } => {
                state.last_input_serial = serial;
                state.stylus.tip_down = true;
                state.stylus.down_pending = true;
            }
            zwp_tablet_tool_v2::Event::Up => {
                state.stylus.tip_down = false;
                state.stylus.up_pending = true;
            }
            zwp_tablet_tool_v2::Event::Frame { .. } => {
                state.using_stylus = true;
                let screen_pt = Point::new(
                    state.stylus.surface_x as f32,
                    state.stylus.surface_y as f32,
                );
                let in_right = state.is_in_right_split(screen_pt);
                let (hit_page, page_pos) = state.screen_to_page_hit(screen_pt);
                let is_eraser = state.stylus.is_eraser_end || state.stylus.barrel_eraser;
                state.controller.stylus_eraser_active = is_eraser;

                if !in_right && !state.right_split_has_active_drag() {
                    state.controller.hover_page_index = hit_page;
                    state.controller.hover_screen_pos = Some(screen_pt);
                    if let Some(sp) = state.split_pane.as_mut() {
                        sp.hover_screen_pos = None;
                        sp.hover_page_pos = None;
                    }
                }

                // Primary stylus barrel button OR Pan tool: Camera / Pan-Grab drags active pane 1:1!
                let pan_mode_active = state.stylus.barrel_pan
                    || (state.controller.mode == AppMode::Pen
                        && !is_eraser
                        && state.controller.pen_tool == AppPenTool::Pan
                        && state.stylus.tip_down);
                if pan_mode_active {
                    state.controller.pan_grab_active = true;
                    if state.stylus.down_pending {
                        state.stylus.down_pending = false;
                        if !state.stylus.barrel_pan && state.try_handle_ui_click(screen_pt, qh) {
                            state.stylus.consumed_by_ui = true;
                            return;
                        }
                        if in_right {
                            state.handle_right_split_press(
                                screen_pt,
                                state.stylus.pressure,
                                state.stylus.tilt_x,
                                state.stylus.tilt_y,
                                false,
                                true,
                                qh,
                            );
                            return;
                        }
                        state.stylus.pan_last_screen = Some(screen_pt);
                    }
                    if state.stylus.motion_pending {
                        state.stylus.motion_pending = false;
                        if state.right_split_has_active_drag()
                            || (in_right && state.stylus.pan_last_screen.is_none())
                        {
                            state.handle_right_split_motion(
                                screen_pt,
                                state.stylus.pressure,
                                state.stylus.tilt_x,
                                state.stylus.tilt_y,
                                qh,
                            );
                            return;
                        }
                        if let Some(prev) = state.stylus.pan_last_screen {
                            let dx = screen_pt.x - prev.x;
                            let dy = screen_pt.y - prev.y;
                            state.controller.pan_x += dx;
                            state.controller.pan_y += dy;
                            state.clamp_pan();
                            let active_page =
                                state.viewport().closest_page_to_center(&state.doc);
                            if active_page != state.controller.page_index {
                                state.controller.page_index = active_page;
                                state.ensure_scan_window(active_page);
                            }
                        }
                        state.stylus.pan_last_screen = Some(screen_pt);
                        state.request_redraw(qh);
                    }
                    if state.stylus.up_pending {
                        state.stylus.up_pending = false;
                        let _ = state.handle_right_split_release(qh);
                        if !state.stylus.barrel_pan {
                            state.stylus.pan_last_screen = None;
                            state.controller.pan_grab_active = false;
                        }
                        state.request_redraw(qh);
                    }
                    return;
                }

                if state.stylus.down_pending {
                    state.stylus.down_pending = false;
                    // Allow tapping Left Tool Rail, Right Inspector, `:settings`, `:help`, or Find bar directly with the Wacom pen!
                    if state.try_handle_ui_click(screen_pt, qh) {
                        state.stylus.consumed_by_ui = true;
                    } else if in_right {
                        state.stylus.consumed_by_ui = false;
                        state.handle_right_split_press(
                            screen_pt,
                            state.stylus.pressure,
                            state.stylus.tilt_x,
                            state.stylus.tilt_y,
                            is_eraser,
                            false,
                            qh,
                        );
                    } else {
                        state.stylus.consumed_by_ui = false;
                        state.split_focus_right = false;
                        state.controller.page_index = hit_page;
                        state.controller.shape_snap_active = state.modifiers.ctrl;
                        let cmd = state.controller.handle_tablet(
                            &mut state.doc,
                            &state.config,
                            TabletInputEvent::Down {
                                page_pos,
                                pressure: state.stylus.pressure.max(0.05),
                                tilt_x: state.stylus.tilt_x,
                                tilt_y: state.stylus.tilt_y,
                                is_eraser_end: is_eraser,
                            },
                        );
                        if state.controller.laser_drawing {
                            state.cancel_laser_fade_timer();
                        }
                        if state.controller.active_stroke.is_some() {
                            state.arm_hold_snap_timer(qh);
                        }
                        state.apply_command(cmd, qh);
                    }
                } else if state.stylus.motion_pending {
                    state.stylus.motion_pending = false;
                    if state.stylus.consumed_by_ui {
                        state.handle_active_ui_drag_motion(screen_pt, qh);
                    } else if state.right_split_has_active_drag()
                        || (in_right && !state.stylus.tip_down)
                    {
                        state.handle_right_split_motion(
                            screen_pt,
                            state.stylus.pressure,
                            state.stylus.tilt_x,
                            state.stylus.tilt_y,
                            qh,
                        );
                    } else if state.stylus.tip_down
                        && state.point_in_chrome_bars(screen_pt)
                        && (state.controller.active_stroke.is_some()
                            || state.controller.is_erasing()
                            || state.controller.draft_shape_start.is_some())
                    {
                        // Do nothing when stylus drags under Left Rail, Right Inspector, or Statusline.
                        state.request_redraw(qh);
                    } else {
                        if state.modifiers.ctrl && state.controller.active_stroke.is_some() {
                            state.controller.shape_snap_active = true;
                        }
                        let cmd = state.controller.handle_tablet(
                            &mut state.doc,
                            &state.config,
                            TabletInputEvent::Motion {
                                page_pos,
                                pressure: state.stylus.pressure,
                                tilt_x: state.stylus.tilt_x,
                                tilt_y: state.stylus.tilt_y,
                            },
                        );
                        if state.stylus.tip_down {
                            state.update_hold_snap_on_motion(page_pos, qh);
                        }
                        state.apply_command(cmd, qh);
                    }
                }
                if state.stylus.up_pending {
                    state.stylus.up_pending = false;
                    if state.stylus.consumed_by_ui {
                        state.stylus.consumed_by_ui = false;
                        state.finish_active_ui_drag(qh);
                    } else if state.handle_right_split_release(qh) {
                        // Already committed stroke/erase/pan on right split pane
                    } else {
                        state.cancel_hold_snap_timer();
                        let was_laser = state.controller.laser_drawing;
                        let cmd = state.controller.handle_tablet(
                            &mut state.doc,
                            &state.config,
                            TabletInputEvent::Up,
                        );
                        if was_laser && !state.controller.laser_trails.is_empty() {
                            state.arm_laser_fade_timer(qh);
                        }
                        state.apply_command(cmd, qh);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpTabletPadV2, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &ZwpTabletPadV2,
        event: zwp_tablet_pad_v2::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_tablet_pad_v2::Event::Group { pad_group } => {
                state.tablet_pad_groups.push(pad_group);
            }
            zwp_tablet_pad_v2::Event::Button {
                button,
                state: WEnum::Value(zwp_tablet_pad_v2::ButtonState::Pressed),
                ..
            } => {
                let idx = state.resolve_pad_button_index(button);
                let cmd = state.controller.handle_tablet(
                    &mut state.doc,
                    &state.config,
                    TabletInputEvent::PadButton { index: idx },
                );
                state.apply_command(cmd, qh);
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(WaylandApp, ZwpTabletPadV2, [
        zwp_tablet_pad_v2::EVT_GROUP_OPCODE => (ZwpTabletPadGroupV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadGroupV2, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &ZwpTabletPadGroupV2,
        event: zwp_tablet_pad_group_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_tablet_pad_group_v2::Event::Buttons { buttons } = event {
            state.pad_button_codes = buttons
                .chunks_exact(4)
                .map(|c| u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
        }
    }

    wayland_client::event_created_child!(WaylandApp, ZwpTabletPadGroupV2, [
        wayland_protocols::wp::tablet::zv2::client::zwp_tablet_pad_group_v2::EVT_RING_OPCODE => (ZwpTabletPadRingV2, ()),
        wayland_protocols::wp::tablet::zv2::client::zwp_tablet_pad_group_v2::EVT_STRIP_OPCODE => (ZwpTabletPadStripV2, ()),
        wayland_protocols::wp::tablet::zv2::client::zwp_tablet_pad_group_v2::EVT_DIAL_OPCODE => (ZwpTabletPadDialV2, ()),
    ]);
}

impl Dispatch<ZwpTabletPadRingV2, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadRingV2,
        _: <ZwpTabletPadRingV2 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTabletPadStripV2, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadStripV2,
        _: <ZwpTabletPadStripV2 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTabletPadDialV2, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpTabletPadDialV2,
        _: <ZwpTabletPadDialV2 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

// Wayland Cursor Shape (`wp_cursor_shape_v1`) for hiding/restoring native OS pointer cursor
impl Dispatch<WpCursorShapeManagerV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpCursorShapeManagerV1,
        _: <WpCursorShapeManagerV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpCursorShapeDeviceV1, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &WpCursorShapeDeviceV1,
        _: <WpCursorShapeDeviceV1 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

// Wayland IME (`zwp_text_input_v3`) for Fcitx5 / IBus Chinese Pinyin & layout switching
impl Dispatch<ZwpTextInputManagerV3, ()> for WaylandApp {
    fn event(
        _: &mut Self,
        _: &ZwpTextInputManagerV3,
        _: <ZwpTextInputManagerV3 as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpTextInputV3, ()> for WaylandApp {
    fn event(
        state: &mut Self,
        _: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_text_input_v3::Event::Enter { .. } => {
                state.ime.entered = true;
                state.ime.enabled = false;
                state.sync_text_input();
            }
            zwp_text_input_v3::Event::Leave { .. } => {
                state.ime.entered = false;
                state.ime.enabled = false;
                state.ime.pending_preedit = None;
                state.ime.pending_commit = None;
                state.ime.pending_delete = None;
                if state.controller.ime_preedit.take().is_some() {
                    state.request_redraw(qh);
                }
            }
            zwp_text_input_v3::Event::PreeditString { text, .. } => {
                state.ime.pending_preedit = text;
            }
            zwp_text_input_v3::Event::CommitString { text } => {
                state.ime.pending_commit = text;
            }
            zwp_text_input_v3::Event::DeleteSurroundingText {
                before_length,
                after_length,
            } => {
                state.ime.pending_delete = Some((before_length, after_length));
            }
            zwp_text_input_v3::Event::Done { .. } => {
                let mut changed = false;
                if let Some((before, after)) = state.ime.pending_delete.take() {
                    let cmd = state
                        .controller
                        .handle_ime_delete_surrounding(&mut state.doc, before, after);
                    if !matches!(cmd, AppCommand::None) {
                        changed = true;
                    }
                }
                if let Some(committed) = state.ime.pending_commit.take() {
                    if !committed.is_empty() {
                        let cmd = state
                            .controller
                            .handle_ime_commit(&mut state.doc, &committed);
                        if !matches!(cmd, AppCommand::None) {
                            changed = true;
                        }
                    }
                }
                let next_preedit = state
                    .ime
                    .pending_preedit
                    .take()
                    .filter(|s| !s.is_empty());
                if state.controller.ime_preedit != next_preedit {
                    state.controller.ime_preedit = next_preedit;
                    changed = true;
                }
                state.sync_text_input();
                if changed {
                    state.request_redraw(qh);
                }
            }
            _ => {}
        }
    }
}

// Native Wayland clipboard & Drag-and-Drop via SCTK DataDeviceManager (zero subprocesses!)
impl DataDeviceHandler for WaylandApp {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        dd: &wayland_client::protocol::wl_data_device::WlDataDevice,
        x: f64,
        y: f64,
        _: &wl_surface::WlSurface,
    ) {
        self.dnd_screen_pos = Some(Point::new(x as f32, y as f32));
        self.dnd_offer_mime = None;
        let Some(dev) = self.data_device.as_ref() else {
            return;
        };
        if dev.inner() != dd {
            return;
        }
        if let Some(offer) = dev.data().drag_offer() {
            let chosen = offer.with_mime_types(|types| {
                for pref in [
                    "image/svg+xml",
                    "image/png",
                    "image/jpeg",
                    "image/webp",
                    "image/bmp",
                    "text/uri-list",
                ] {
                    if types.iter().any(|t| t == pref) {
                        return Some(pref.to_string());
                    }
                }
                None
            });
            if let Some(mime) = chosen {
                offer.accept_mime_type(offer.serial, Some(mime.clone()));
                offer.set_actions(DndAction::Copy, DndAction::Copy);
                self.dnd_offer_mime = Some(mime);
            } else {
                offer.accept_mime_type(offer.serial, None);
            }
        }
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wayland_client::protocol::wl_data_device::WlDataDevice,
    ) {
        self.dnd_offer_mime = None;
        self.dnd_screen_pos = None;
    }

    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wayland_client::protocol::wl_data_device::WlDataDevice,
        x: f64,
        y: f64,
    ) {
        self.dnd_screen_pos = Some(Point::new(x as f32, y as f32));
    }

    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wayland_client::protocol::wl_data_device::WlDataDevice,
    ) {
    }

    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        dd: &wayland_client::protocol::wl_data_device::WlDataDevice,
    ) {
        let Some(mime) = self.dnd_offer_mime.take() else {
            return;
        };
        let drop_pos = self.dnd_screen_pos.take();
        let Some(dev) = self.data_device.as_ref() else {
            return;
        };
        if dev.inner() != dd {
            return;
        }
        let Some(offer) = dev.data().drag_offer() else {
            return;
        };
        if let Ok(mut pipe) = offer.receive(mime.clone()) {
            let _ = self.conn.flush();
            let bg_tx = self.bg_tx.clone();
            thread::spawn(move || {
                let mut bytes = Vec::new();
                if pipe.read_to_end(&mut bytes).is_ok() && !bytes.is_empty() {
                    let _ = bg_tx.send(BgMessage::MediaPasted {
                        bytes,
                        mime,
                        drop_screen_pos: drop_pos,
                    });
                }
            });
        }
        offer.finish();
    }
}

impl DataOfferHandler for WaylandApp {
    fn source_actions(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer, _: DndAction) {}
    fn selected_action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer, _: DndAction) {}
}

impl DataSourceHandler for WaylandApp {
    fn accept_mime(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wayland_client::protocol::wl_data_source::WlDataSource, _: Option<String>) {}
    fn send_request(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wayland_client::protocol::wl_data_source::WlDataSource, mime: String, mut fd: WritePipe) {
        if mime == "image/png" {
            if let Some(bytes) = &self.clipboard_png {
                let _ = fd.write_all(bytes);
                return;
            }
        }
        let _ = fd.write_all(self.clipboard_text.as_bytes());
    }
    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wayland_client::protocol::wl_data_source::WlDataSource) {
        self.copy_source = None;
    }
    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wayland_client::protocol::wl_data_source::WlDataSource) {}
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wayland_client::protocol::wl_data_source::WlDataSource) {}
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wayland_client::protocol::wl_data_source::WlDataSource, _: DndAction) {}
}

delegate_compositor!(WaylandApp);
delegate_data_device!(WaylandApp);
delegate_output!(WaylandApp);
delegate_shm!(WaylandApp);
delegate_seat!(WaylandApp);
delegate_keyboard!(WaylandApp);
delegate_pointer!(WaylandApp);
delegate_xdg_shell!(WaylandApp);
delegate_xdg_window!(WaylandApp);
delegate_registry!(WaylandApp);
