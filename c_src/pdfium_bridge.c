#include <fpdfview.h>
#include <fpdf_doc.h>
#include <fpdf_edit.h>
#include <fpdf_text.h>
#include <fpdf_annot.h>

#include <math.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define COV_PAGE_CACHE_SLOTS 4

typedef struct {
    int page_index;
    FPDF_PAGE page;
    uint64_t last_used;
} CovCachedPage;

typedef struct {
    FPDF_DOCUMENT doc;
    CovCachedPage cache[COV_PAGE_CACHE_SLOTS];
    uint64_t lru_clock;
} CovPdfDoc;

typedef struct {
    float left;
    float top;
    float right;
    float bottom;
    int segment_count;
    int has_stroke;
    int has_fill;
    int is_light_fill;
    float line_width;
} CovPdfPathObj;

typedef struct {
    float x1;
    float y1;
    float x2;
    float y2;
} CovPdfLineSeg;

typedef struct {
    float left;
    float top;
    float right;
    float bottom;
    float font_size;
    uint32_t unicode;
    uint16_t font_id;
    uint16_t _pad;
} CovPdfCharObj;

typedef struct {
    char name[64];
} CovPdfFontName;

typedef struct {
    float left;
    float top;
    float right;
    float bottom;
    int subtype;
} CovPdfAnnotObj;

typedef struct {
    float left;
    float top;
    float right;
    float bottom;
    int pixel_w;
    int pixel_h;
} CovPdfImageObj;

void cov_pdfium_init(void) {
    FPDF_InitLibrary();
}

void cov_pdfium_destroy(void) {
    FPDF_DestroyLibrary();
}

CovPdfDoc *cov_pdfium_load_document(const char *path) {
    FPDF_DOCUMENT raw = FPDF_LoadDocument(path, NULL);
    if (!raw) return NULL;
    CovPdfDoc *wrapper = (CovPdfDoc *)calloc(1, sizeof(CovPdfDoc));
    if (!wrapper) {
        FPDF_CloseDocument(raw);
        return NULL;
    }
    wrapper->doc = raw;
    for (int i = 0; i < COV_PAGE_CACHE_SLOTS; i++) {
        wrapper->cache[i].page_index = -1;
        wrapper->cache[i].page = NULL;
        wrapper->cache[i].last_used = 0;
    }
    wrapper->lru_clock = 0;
    return wrapper;
}

void cov_pdfium_close_document(CovPdfDoc *wrapper) {
    if (!wrapper) return;
    /* Close all cached FPDF_PAGE handles before closing the parent FPDF_DOCUMENT. */
    for (int i = 0; i < COV_PAGE_CACHE_SLOTS; i++) {
        if (wrapper->cache[i].page) {
            FPDF_ClosePage(wrapper->cache[i].page);
            wrapper->cache[i].page = NULL;
            wrapper->cache[i].page_index = -1;
        }
    }
    if (wrapper->doc) {
        FPDF_CloseDocument(wrapper->doc);
        wrapper->doc = NULL;
    }
    free(wrapper);
}

static FPDF_PAGE cov_doc_get_page(CovPdfDoc *wrapper, int page_index) {
    if (!wrapper || !wrapper->doc || page_index < 0) return NULL;
    for (int i = 0; i < COV_PAGE_CACHE_SLOTS; i++) {
        if (wrapper->cache[i].page != NULL && wrapper->cache[i].page_index == page_index) {
            wrapper->cache[i].last_used = ++wrapper->lru_clock;
            return wrapper->cache[i].page;
        }
    }
    FPDF_PAGE page = FPDF_LoadPage(wrapper->doc, page_index);
    if (!page) return NULL;

    int victim = 0;
    uint64_t oldest = UINT64_MAX;
    for (int i = 0; i < COV_PAGE_CACHE_SLOTS; i++) {
        if (wrapper->cache[i].page == NULL) {
            victim = i;
            break;
        }
        if (wrapper->cache[i].last_used < oldest) {
            oldest = wrapper->cache[i].last_used;
            victim = i;
        }
    }
    if (wrapper->cache[victim].page != NULL) {
        FPDF_ClosePage(wrapper->cache[victim].page);
    }
    wrapper->cache[victim].page_index = page_index;
    wrapper->cache[victim].page = page;
    wrapper->cache[victim].last_used = ++wrapper->lru_clock;
    return page;
}

int cov_pdfium_get_page_count(CovPdfDoc *wrapper) {
    if (!wrapper || !wrapper->doc) return 0;
    return FPDF_GetPageCount(wrapper->doc);
}

int cov_pdfium_get_page_size(CovPdfDoc *wrapper, int page_index, double *width, double *height) {
    if (!wrapper || !wrapper->doc || !width || !height) return 0;
    return FPDF_GetPageSizeByIndex(wrapper->doc, page_index, width, height) ? 1 : 0;
}

int cov_pdfium_get_all_page_sizes(CovPdfDoc *wrapper, float *out_wh, int count) {
    if (!wrapper || !wrapper->doc || !out_wh || count < 0) return 0;
    for (int i = 0; i < count; i++) {
        double w = 595.0;
        double h = 842.0;
        FPDF_GetPageSizeByIndex(wrapper->doc, i, &w, &h);
        out_wh[(size_t)i * 2u] = (float)w;
        out_wh[(size_t)i * 2u + 1u] = (float)h;
    }
    return 1;
}

/* Renders a full page or tile directly into a caller-supplied RGBA8888 buffer (zero-copy).
 * scale: pixels per PDF point (e.g., dpi / 72.0).
 * offset_x, offset_y: translation in pixels applied after scaling (negative to pan tile).
 * out_rgba must be at least width_px * height_px * 4 bytes.
 */
int cov_pdfium_render_tile(
    CovPdfDoc *wrapper,
    int page_index,
    int width_px,
    int height_px,
    float scale,
    float offset_x,
    float offset_y,
    uint8_t *out_rgba
) {
    if (!wrapper || !wrapper->doc || !out_rgba || width_px <= 0 || height_px <= 0) return 0;
    FPDF_PAGE page = cov_doc_get_page(wrapper, page_index);
    if (!page) return 0;

    int stride = width_px * 4;
    size_t pixel_count = (size_t)width_px * (size_t)height_px;
    size_t byte_len = pixel_count * 4u;

    FPDF_BITMAP bmp = FPDFBitmap_CreateEx(width_px, height_px, FPDFBitmap_BGRx, out_rgba, stride);
    if (!bmp) {
        return 0;
    }

    /* Fast white background fill (0xFF across all RGBA bytes) before rendering. */
    memset(out_rgba, 0xFF, byte_len);

    FS_MATRIX mat = { scale, 0.0f, 0.0f, scale, offset_x, offset_y };
    FS_RECTF clip = { 0.0f, 0.0f, (float)width_px, (float)height_px };
    FPDF_RenderPageBitmapWithMatrix(bmp, page, &mat, &clip, FPDF_REVERSE_BYTE_ORDER | FPDF_ANNOT);

    FPDFBitmap_Destroy(bmp);

    /* Ensure alpha byte is 0xFF on every rendered pixel (64-bit word-wide / auto-vectorized OR). */
#if defined(__BYTE_ORDER__) && __BYTE_ORDER__ == __ORDER_BIG_ENDIAN__
    const uint32_t alpha_mask32 = 0x000000FFu;
    const uint64_t alpha_mask64 = 0x000000FF000000FFULL;
#else
    const uint32_t alpha_mask32 = 0xFF000000u;
    const uint64_t alpha_mask64 = 0xFF000000FF000000ULL;
#endif
    if (((uintptr_t)out_rgba & 7u) == 0u) {
        uint64_t *px64 = (uint64_t *)out_rgba;
        size_t pairs = pixel_count >> 1;
        for (size_t i = 0; i < pairs; i++) {
            px64[i] |= alpha_mask64;
        }
        if (pixel_count & 1u) {
            ((uint32_t *)out_rgba)[pixel_count - 1u] |= alpha_mask32;
        }
    } else if (((uintptr_t)out_rgba & 3u) == 0u) {
        uint32_t *px = (uint32_t *)out_rgba;
        for (size_t i = 0; i < pixel_count; i++) {
            px[i] |= alpha_mask32;
        }
    } else {
        for (size_t i = 0; i < pixel_count; i++) {
            out_rgba[i * 4u + 3u] = 0xFFu;
        }
    }

    return 1;
}

static FS_MATRIX mat_mul(FS_MATRIX outer, FS_MATRIX inner) {
    FS_MATRIX m;
    m.a = outer.a * inner.a + outer.c * inner.b;
    m.b = outer.b * inner.a + outer.d * inner.b;
    m.c = outer.a * inner.c + outer.c * inner.d;
    m.d = outer.b * inner.c + outer.d * inner.d;
    m.e = outer.a * inner.e + outer.c * inner.f + outer.e;
    m.f = outer.b * inner.e + outer.d * inner.f + outer.f;
    return m;
}

static void push_path(
    CovPdfPathObj **arr,
    int *count,
    int *cap,
    CovPdfPathObj item
) {
    if (*count >= *cap) {
        int next_cap = (*cap == 0) ? 64 : (*cap * 2);
        CovPdfPathObj *grown = (CovPdfPathObj *)realloc(*arr, (size_t)next_cap * sizeof(CovPdfPathObj));
        if (!grown) return;
        *arr = grown;
        *cap = next_cap;
    }
    (*arr)[(*count)++] = item;
}

static void push_seg(
    CovPdfLineSeg **arr,
    int *count,
    int *cap,
    float x1,
    float y1,
    float x2,
    float y2
) {
    float dx = fabsf(x2 - x1);
    float dy = fabsf(y2 - y1);
    /* Only keep non-trivial segments (horizontal or vertical rules/box edges) */
    if ((dx >= 6.0f && dy <= 2.5f) || (dy >= 6.0f && dx <= 2.5f)) {
        if (*count >= *cap) {
            int next_cap = (*cap == 0) ? 64 : (*cap * 2);
            CovPdfLineSeg *grown = (CovPdfLineSeg *)realloc(*arr, (size_t)next_cap * sizeof(CovPdfLineSeg));
            if (!grown) return;
            *arr = grown;
            *cap = next_cap;
        }
        (*arr)[*count].x1 = x1;
        (*arr)[*count].y1 = y1;
        (*arr)[*count].x2 = x2;
        (*arr)[*count].y2 = y2;
        (*count)++;
    }
}

typedef struct {
    CovPdfPathObj *paths;
    int p_count;
    int p_cap;
    CovPdfLineSeg *segs;
    int s_count;
    int s_cap;
    CovPdfImageObj *images;
    int img_count;
    int img_cap;
    double page_w;
    double page_h;
    int has_large_image;
} DigitalCollector;

static void push_image(
    CovPdfImageObj **arr,
    int *count,
    int *cap,
    CovPdfImageObj item
) {
    if (*count >= *cap) {
        int next_cap = (*cap == 0) ? 16 : (*cap * 2);
        CovPdfImageObj *grown = (CovPdfImageObj *)realloc(*arr, (size_t)next_cap * sizeof(CovPdfImageObj));
        if (!grown) return;
        *arr = grown;
        *cap = next_cap;
    }
    (*arr)[(*count)++] = item;
}

typedef struct {
    CovPdfFontName *entries;
    int count;
    int cap;
    int last_idx;
} FontTable;

static uint16_t font_table_intern(FontTable *ft, const char *name) {
    if (!name || name[0] == '\0') return 0;
    if (ft->last_idx >= 0 && ft->last_idx < ft->count) {
        if (strcmp(ft->entries[ft->last_idx].name, name) == 0) {
            return (uint16_t)(ft->last_idx + 1);
        }
    }
    for (int i = 0; i < ft->count; i++) {
        if (strcmp(ft->entries[i].name, name) == 0) {
            ft->last_idx = i;
            return (uint16_t)(i + 1);
        }
    }
    if (ft->count >= 65534) {
        return 0;
    }
    if (ft->count >= ft->cap) {
        int next_cap = (ft->cap == 0) ? 16 : (ft->cap * 2);
        CovPdfFontName *grown =
            (CovPdfFontName *)realloc(ft->entries, (size_t)next_cap * sizeof(CovPdfFontName));
        if (!grown) return 0;
        ft->entries = grown;
        ft->cap = next_cap;
    }
    int idx = ft->count++;
    strncpy(ft->entries[idx].name, name, sizeof(ft->entries[idx].name) - 1);
    ft->entries[idx].name[sizeof(ft->entries[idx].name) - 1] = '\0';
    ft->last_idx = idx;
    return (uint16_t)(idx + 1);
}

static void flush_subpath(
    DigitalCollector *col,
    int has_stroke,
    int has_fill,
    int is_light_fill,
    float line_width,
    int sub_segs,
    int closed,
    float min_x,
    float min_y,
    float max_x,
    float max_y
) {
    if (sub_segs < 2) return;
    float w = max_x - min_x;
    float h = max_y - min_y;

    /* Filled thin horizontal/vertical rules (LaTeX \hline/\rule, Word/HTML/Typst tables & underlines) */
    if (has_fill && !has_stroke) {
        if (w >= 12.0f && h <= 3.5f) {
            float mid_y = (min_y + max_y) * 0.5f;
            push_seg(&col->segs, &col->s_count, &col->s_cap, min_x, mid_y, max_x, mid_y);
            return;
        }
        if (h >= 10.0f && w <= 3.5f) {
            float mid_x = (min_x + max_x) * 0.5f;
            push_seg(&col->segs, &col->s_count, &col->s_cap, mid_x, min_y, mid_x, max_y);
            return;
        }
        /* Light-shaded borderless rectangular input box inside a compound filled path */
        if (is_light_fill && sub_segs >= 4 && sub_segs <= 6 && w >= 36.0f && h >= 14.0f) {
            CovPdfPathObj sub;
            sub.left = min_x;
            sub.top = min_y;
            sub.right = max_x;
            sub.bottom = max_y;
            sub.segment_count = sub_segs;
            sub.has_stroke = 0;
            sub.has_fill = 1;
            sub.is_light_fill = 1;
            sub.line_width = line_width;
            push_path(&col->paths, &col->p_count, &col->p_cap, sub);
        }
        return;
    }

    /* Multi-checkbox or multi-box compound stroked path: emit individual closed rectangular subpaths */
    if (has_stroke && !has_fill && (closed || sub_segs >= 4) && sub_segs >= 4 && sub_segs <= 6) {
        if (w >= 7.0f && w <= 24.0f && h >= 7.0f && h <= 24.0f) {
            CovPdfPathObj sub;
            sub.left = min_x;
            sub.top = min_y;
            sub.right = max_x;
            sub.bottom = max_y;
            sub.segment_count = 4;
            sub.has_stroke = 1;
            sub.has_fill = 0;
            sub.is_light_fill = 0;
            sub.line_width = line_width;
            push_path(&col->paths, &col->p_count, &col->p_cap, sub);
        }
    }
}

static void inspect_object(
    DigitalCollector *col,
    FPDF_PAGEOBJECT obj,
    FS_MATRIX parent_mat,
    int depth
) {
    if (!obj || depth > 8) return;
    int otype = FPDFPageObj_GetType(obj);

    if (otype == FPDF_PAGEOBJ_IMAGE) {
        float l = 0, b = 0, r = 0, t = 0;
        if (FPDFPageObj_GetBounds(obj, &l, &b, &r, &t)) {
            float xs[4] = {
                parent_mat.a * l + parent_mat.c * b + parent_mat.e,
                parent_mat.a * r + parent_mat.c * b + parent_mat.e,
                parent_mat.a * r + parent_mat.c * t + parent_mat.e,
                parent_mat.a * l + parent_mat.c * t + parent_mat.e
            };
            float ys[4] = {
                (float)(col->page_h - (double)(parent_mat.b * l + parent_mat.d * b + parent_mat.f)),
                (float)(col->page_h - (double)(parent_mat.b * r + parent_mat.d * b + parent_mat.f)),
                (float)(col->page_h - (double)(parent_mat.b * r + parent_mat.d * t + parent_mat.f)),
                (float)(col->page_h - (double)(parent_mat.b * l + parent_mat.d * t + parent_mat.f))
            };
            float min_x = xs[0], max_x = xs[0], min_y = ys[0], max_y = ys[0];
            for (int k = 1; k < 4; k++) {
                if (xs[k] < min_x) min_x = xs[k];
                if (xs[k] > max_x) max_x = xs[k];
                if (ys[k] < min_y) min_y = ys[k];
                if (ys[k] > max_y) max_y = ys[k];
            }
            float iw = max_x - min_x;
            float ih = max_y - min_y;
            unsigned int pw = 0, ph = 0;
            FPDFImageObj_GetImagePixelSize(obj, &pw, &ph);
            if (iw >= 20.0f && ih >= 20.0f) {
                CovPdfImageObj img_item;
                img_item.left = min_x;
                img_item.top = min_y;
                img_item.right = max_x;
                img_item.bottom = max_y;
                img_item.pixel_w = (int)pw;
                img_item.pixel_h = (int)ph;
                push_image(&col->images, &col->img_count, &col->img_cap, img_item);
            }
            double area = (double)iw * (double)ih;
            double page_area = col->page_w * col->page_h;
            /* Only flag full-page scan image when a single raster covers >= 70% of the page,
             * so digital textbook figures/diagrams don't falsely trigger full-page scanned OCR. */
            if (page_area > 1.0 && area >= page_area * 0.70) {
                col->has_large_image = 1;
            }
        }
        return;
    }

    if (otype == FPDF_PAGEOBJ_FORM) {
        FS_MATRIX form_mat = { 1.0f, 0.0f, 0.0f, 1.0f, 0.0f, 0.0f };
        FPDFPageObj_GetMatrix(obj, &form_mat);
        FS_MATRIX child_parent = mat_mul(parent_mat, form_mat);
        int sub_count = FPDFFormObj_CountObjects(obj);
        for (int i = 0; i < sub_count; i++) {
            FPDF_PAGEOBJECT child = FPDFFormObj_GetObject(obj, (unsigned long)i);
            inspect_object(col, child, child_parent, depth + 1);
        }
        return;
    }

    if (otype != FPDF_PAGEOBJ_PATH) return;

    float l = 0, b = 0, r = 0, t = 0;
    if (!FPDFPageObj_GetBounds(obj, &l, &b, &r, &t)) return;

    /* Transform object bounds through parent_mat into top-down page coordinates */
    float bxs[4] = {
        parent_mat.a * l + parent_mat.c * b + parent_mat.e,
        parent_mat.a * r + parent_mat.c * b + parent_mat.e,
        parent_mat.a * r + parent_mat.c * t + parent_mat.e,
        parent_mat.a * l + parent_mat.c * t + parent_mat.e
    };
    float bys[4] = {
        (float)(col->page_h - (double)(parent_mat.b * l + parent_mat.d * b + parent_mat.f)),
        (float)(col->page_h - (double)(parent_mat.b * r + parent_mat.d * b + parent_mat.f)),
        (float)(col->page_h - (double)(parent_mat.b * r + parent_mat.d * t + parent_mat.f)),
        (float)(col->page_h - (double)(parent_mat.b * l + parent_mat.d * t + parent_mat.f))
    };
    float p_left = bxs[0], p_right = bxs[0], p_top = bys[0], p_bottom = bys[0];
    for (int k = 1; k < 4; k++) {
        if (bxs[k] < p_left) p_left = bxs[k];
        if (bxs[k] > p_right) p_right = bxs[k];
        if (bys[k] < p_top) p_top = bys[k];
        if (bys[k] > p_bottom) p_bottom = bys[k];
    }

    int fillmode = 0;
    FPDF_BOOL stroke = 0;
    FPDFPath_GetDrawMode(obj, &fillmode, &stroke);

    float lw = 1.0f;
    FPDFPageObj_GetStrokeWidth(obj, &lw);
    int n_seg = FPDFPath_CountSegments(obj);
    int has_fill = (fillmode != 0) ? 1 : 0;
    int has_stroke = stroke ? 1 : 0;

    int is_light_fill = 0;
    if (has_fill) {
        unsigned int fr = 0, fg = 0, fb = 0, fa = 0;
        if (FPDFPageObj_GetFillColor(obj, &fr, &fg, &fb, &fa)) {
            unsigned int avg = (fr + fg + fb) / 3u;
            /* Subtle tinted/light-gray box (neither solid dark banner nor invisible pure white) */
            if (fa >= 40u && avg >= 190u && avg <= 248u) {
                is_light_fill = 1;
            }
        }
    }

    CovPdfPathObj dst;
    dst.left = p_left;
    dst.top = p_top;
    dst.right = p_right;
    dst.bottom = p_bottom;
    dst.segment_count = n_seg;
    dst.has_stroke = has_stroke;
    dst.has_fill = has_fill;
    dst.is_light_fill = is_light_fill;
    dst.line_width = lw;
    push_path(&col->paths, &col->p_count, &col->p_cap, dst);

    /* Decompose stroked AND filled paths into transformed H/V segments and subpaths.
     * Skip dense opaque filled curves/artwork/handwriting (>64 segments), while keeping
     * multi-column filled table rows (typically 20..60 segments) intact! */
    int skip_dense_fill = (!has_stroke && !is_light_fill && n_seg > 64);
    if ((has_stroke || has_fill) && n_seg >= 2 && !skip_dense_fill) {
        FS_MATRIX obj_mat = { 1.0f, 0.0f, 0.0f, 1.0f, 0.0f, 0.0f };
        FPDFPageObj_GetMatrix(obj, &obj_mat);
        FS_MATRIX mat = mat_mul(parent_mat, obj_mat);

        float sx = 0.0f, sy = 0.0f;
        float cx = 0.0f, cy = 0.0f;
        int has_cur = 0;

        int sub_segs = 0;
        int sub_closed = 0;
        float sub_min_x = 0.0f, sub_min_y = 0.0f, sub_max_x = 0.0f, sub_max_y = 0.0f;

        for (int s = 0; s < n_seg; s++) {
            FPDF_PATHSEGMENT seg = FPDFPath_GetPathSegment(obj, s);
            if (!seg) continue;
            int stype = FPDFPathSegment_GetType(seg);
            float raw_x = 0.0f, raw_y = 0.0f;
            if (!FPDFPathSegment_GetPoint(seg, &raw_x, &raw_y)) continue;

            float px = mat.a * raw_x + mat.c * raw_y + mat.e;
            float py = (float)(col->page_h - (double)(mat.b * raw_x + mat.d * raw_y + mat.f));

            if (stype == FPDF_SEGMENT_MOVETO) {
                if (sub_segs >= 2) {
                    flush_subpath(
                        col, has_stroke, has_fill, is_light_fill, lw,
                        sub_segs, sub_closed, sub_min_x, sub_min_y, sub_max_x, sub_max_y
                    );
                }
                sx = px;
                sy = py;
                cx = px;
                cy = py;
                has_cur = 1;
                sub_segs = 1;
                sub_closed = 0;
                sub_min_x = sub_max_x = px;
                sub_min_y = sub_max_y = py;
            } else if (stype == FPDF_SEGMENT_LINETO) {
                if (has_cur && has_stroke) {
                    push_seg(&col->segs, &col->s_count, &col->s_cap, cx, cy, px, py);
                }
                cx = px;
                cy = py;
                if (has_cur) {
                    if (px < sub_min_x) sub_min_x = px;
                    if (px > sub_max_x) sub_max_x = px;
                    if (py < sub_min_y) sub_min_y = py;
                    if (py > sub_max_y) sub_max_y = py;
                    sub_segs++;
                }
                if (FPDFPathSegment_GetClose(seg) && has_cur) {
                    if (has_stroke) {
                        push_seg(&col->segs, &col->s_count, &col->s_cap, cx, cy, sx, sy);
                    }
                    cx = sx;
                    cy = sy;
                    sub_closed = 1;
                }
            } else if (stype == FPDF_SEGMENT_BEZIERTO) {
                cx = px;
                cy = py;
                if (has_cur) {
                    if (px < sub_min_x) sub_min_x = px;
                    if (px > sub_max_x) sub_max_x = px;
                    if (py < sub_min_y) sub_min_y = py;
                    if (py > sub_max_y) sub_max_y = py;
                    sub_segs++;
                }
                if (FPDFPathSegment_GetClose(seg) && has_cur) {
                    if (has_stroke) {
                        push_seg(&col->segs, &col->s_count, &col->s_cap, cx, cy, sx, sy);
                    }
                    cx = sx;
                    cy = sy;
                    sub_closed = 1;
                }
            }
        }
        if (sub_segs >= 2) {
            flush_subpath(
                col, has_stroke, has_fill, is_light_fill, lw,
                sub_segs, sub_closed, sub_min_x, sub_min_y, sub_max_x, sub_max_y
            );
        }
    }
}

/* Extracts vector paths (including Form XObjects & filled thin rules), decomposed H/V line
 * segments, characters (top-down page coords in points) with interned font table, annotations,
 * and large-image flag.
 * Caller frees all out_* pointers with cov_pdfium_free().
 */
int cov_pdfium_extract_digital(
    CovPdfDoc *wrapper,
    int page_index,
    CovPdfPathObj **out_paths,
    int *out_path_count,
    CovPdfLineSeg **out_segs,
    int *out_seg_count,
    CovPdfCharObj **out_chars,
    int *out_char_count,
    CovPdfFontName **out_fonts,
    int *out_font_count,
    CovPdfAnnotObj **out_annots,
    int *out_annot_count,
    CovPdfImageObj **out_images,
    int *out_image_count,
    int *out_has_large_image
) {
    *out_paths = NULL;
    *out_path_count = 0;
    *out_segs = NULL;
    *out_seg_count = 0;
    *out_chars = NULL;
    *out_char_count = 0;
    *out_fonts = NULL;
    *out_font_count = 0;
    *out_annots = NULL;
    *out_annot_count = 0;
    if (out_images) *out_images = NULL;
    if (out_image_count) *out_image_count = 0;
    if (out_has_large_image) *out_has_large_image = 0;

    if (!wrapper || !wrapper->doc) return 0;
    FPDF_PAGE page = cov_doc_get_page(wrapper, page_index);
    if (!page) return 0;

    double page_w = FPDF_GetPageWidth(page);
    double page_h = FPDF_GetPageHeight(page);

    /* 1. Extract vector paths, Form XObjects, filled thin rules, and image regions */
    DigitalCollector col;
    memset(&col, 0, sizeof(col));
    col.page_w = page_w;
    col.page_h = page_h;

    int n_obj = FPDFPage_CountObjects(page);
    FS_MATRIX identity = { 1.0f, 0.0f, 0.0f, 1.0f, 0.0f, 0.0f };
    for (int i = 0; i < n_obj; i++) {
        FPDF_PAGEOBJECT obj = FPDFPage_GetObject(page, i);
        inspect_object(&col, obj, identity, 0);
    }
    *out_paths = col.paths;
    *out_path_count = col.p_count;
    *out_segs = col.segs;
    *out_seg_count = col.s_count;
    if (out_images && out_image_count) {
        *out_images = col.images;
        *out_image_count = col.img_count;
    } else {
        free(col.images);
    }
    if (out_has_large_image) *out_has_large_image = col.has_large_image;

    /* 2. Extract digital text characters with per-page interned font names */
    FontTable ftable;
    ftable.entries = NULL;
    ftable.count = 0;
    ftable.cap = 0;
    ftable.last_idx = -1;

    FPDF_TEXTPAGE text_page = FPDFText_LoadPage(page);
    if (text_page) {
        int n_chars = FPDFText_CountChars(text_page);
        if (n_chars > 0) {
            CovPdfCharObj *chars = (CovPdfCharObj *)malloc((size_t)n_chars * sizeof(CovPdfCharObj));
            if (chars) {
                int c_count = 0;
                FPDF_PAGEOBJECT last_tobj = NULL;
                float last_font_size = 0.0f;
                uint16_t last_font_id = 0;

                for (int i = 0; i < n_chars; i++) {
                    unsigned int u = FPDFText_GetUnicode(text_page, i);
                    if (u == 0) continue;
                    double l = 0, r = 0, b = 0, t = 0;
                    if (!FPDFText_GetCharBox(text_page, i, &l, &r, &b, &t)) {
                        continue;
                    }
                    CovPdfCharObj *dst = &chars[c_count++];
                    dst->left = (float)l;
                    dst->top = (float)(page_h - t);
                    dst->right = (float)r;
                    dst->bottom = (float)(page_h - b);
                    dst->unicode = (uint32_t)u;
                    dst->_pad = 0;

                    if (u > 32u) {
                        FPDF_PAGEOBJECT tobj = FPDFText_GetTextObject(text_page, i);
                        if (tobj != NULL && tobj == last_tobj) {
                            dst->font_size = last_font_size;
                            dst->font_id = last_font_id;
                        } else {
                            float fsz = (float)FPDFText_GetFontSize(text_page, i);
                            uint16_t fid = 0;
                            char fbuf[64];
                            int flags = 0;
                            unsigned long flen = FPDFText_GetFontInfo(
                                text_page, i, fbuf, sizeof(fbuf) - 1, &flags
                            );
                            if (flen > 0) {
                                fbuf[sizeof(fbuf) - 1] = '\0';
                                fid = font_table_intern(&ftable, fbuf);
                            }
                            dst->font_size = fsz;
                            dst->font_id = fid;
                            if (tobj != NULL) {
                                last_tobj = tobj;
                                last_font_size = fsz;
                                last_font_id = fid;
                            }
                        }
                    } else {
                        dst->font_size = (float)FPDFText_GetFontSize(text_page, i);
                        dst->font_id = 0;
                    }
                }
                *out_chars = chars;
                *out_char_count = c_count;
            }
        }
        FPDFText_ClosePage(text_page);
    }
    *out_fonts = ftable.entries;
    *out_font_count = ftable.count;

    /* 3. Extract annotations (e.g., AcroForm widgets) */
    int n_annots = FPDFPage_GetAnnotCount(page);
    if (n_annots > 0) {
        CovPdfAnnotObj *annots = (CovPdfAnnotObj *)malloc((size_t)n_annots * sizeof(CovPdfAnnotObj));
        if (annots) {
            int a_count = 0;
            for (int i = 0; i < n_annots; i++) {
                FPDF_ANNOTATION annot = FPDFPage_GetAnnot(page, i);
                if (!annot) continue;
                FS_RECTF rect;
                if (FPDFAnnot_GetRect(annot, &rect)) {
                    CovPdfAnnotObj *dst = &annots[a_count++];
                    dst->left = rect.left;
                    dst->top = (float)(page_h - (double)rect.top);
                    dst->right = rect.right;
                    dst->bottom = (float)(page_h - (double)rect.bottom);
                    dst->subtype = (int)FPDFAnnot_GetSubtype(annot);
                }
                FPDFPage_CloseAnnot(annot);
            }
            *out_annots = annots;
            *out_annot_count = a_count;
        }
    }

    return 1;
}

typedef struct {
    int page_index;
    int depth;
    char title[128];
} CovPdfOutlineItem;

typedef struct {
    CovPdfOutlineItem *items;
    int count;
    int cap;
} OutlineVec;

static void outline_vec_push(OutlineVec *v, int page_index, int depth, const char *title) {
    if (v->count >= 512) return;
    if (v->count >= v->cap) {
        int nc = v->cap == 0 ? 32 : v->cap * 2;
        CovPdfOutlineItem *p = (CovPdfOutlineItem *)realloc(v->items, (size_t)nc * sizeof(CovPdfOutlineItem));
        if (!p) return;
        v->items = p;
        v->cap = nc;
    }
    CovPdfOutlineItem *it = &v->items[v->count++];
    it->page_index = page_index;
    it->depth = depth;
    strncpy(it->title, title, sizeof(it->title) - 1);
    it->title[sizeof(it->title) - 1] = '\0';
}

static void collect_bookmarks(FPDF_DOCUMENT doc, FPDF_BOOKMARK bm, int depth, OutlineVec *out) {
    if (!bm || depth > 8 || out->count >= 512) return;
    while (bm && out->count < 512) {
        unsigned short utf16[128];
        unsigned long len = FPDFBookmark_GetTitle(bm, utf16, sizeof(utf16));
        char utf8[128];
        int oi = 0;
        unsigned long nchars = len / 2;
        for (unsigned long i = 0; i < nchars && oi < (int)sizeof(utf8) - 4; i++) {
            unsigned short ch = utf16[i];
            if (ch == 0) break;
            if (ch < 0x80) {
                utf8[oi++] = (char)ch;
            } else if (ch < 0x800) {
                utf8[oi++] = (char)(0xC0 | (ch >> 6));
                utf8[oi++] = (char)(0x80 | (ch & 0x3F));
            } else {
                utf8[oi++] = (char)(0xE0 | (ch >> 12));
                utf8[oi++] = (char)(0x80 | ((ch >> 6) & 0x3F));
                utf8[oi++] = (char)(0x80 | (ch & 0x3F));
            }
        }
        utf8[oi] = '\0';

        int page_idx = -1;
        FPDF_DEST dest = FPDFBookmark_GetDest(doc, bm);
        if (!dest) {
            FPDF_ACTION act = FPDFBookmark_GetAction(bm);
            if (act) {
                dest = FPDFAction_GetDest(doc, act);
            }
        }
        if (dest) {
            page_idx = FPDFDest_GetDestPageIndex(doc, dest);
        }
        if (oi > 0 && page_idx >= 0) {
            outline_vec_push(out, page_idx, depth, utf8);
        }

        FPDF_BOOKMARK child = FPDFBookmark_GetFirstChild(doc, bm);
        if (child) {
            collect_bookmarks(doc, child, depth + 1, out);
        }
        bm = FPDFBookmark_GetNextSibling(doc, bm);
    }
}

int cov_pdfium_extract_outline(
    void *doc_ptr,
    CovPdfOutlineItem **out_items,
    int *out_count
) {
    *out_items = NULL;
    *out_count = 0;
    if (!doc_ptr) return 0;
    CovPdfDoc *wrapper = (CovPdfDoc *)doc_ptr;
    FPDF_DOCUMENT doc = wrapper->doc;
    if (!doc) return 0;
    OutlineVec v = { NULL, 0, 0 };
    FPDF_BOOKMARK first = FPDFBookmark_GetFirstChild(doc, NULL);
    if (first) {
        collect_bookmarks(doc, first, 0, &v);
    }
    *out_items = v.items;
    *out_count = v.count;
    return 1;
}

typedef struct {
    float left;
    float top;
    float right;
    float bottom;
    int target_page; /* >= 0 for internal page link, -1 for URI */
    float target_y;  /* top-down PDF pt on destination page, or -1.0 if unspecified */
    char uri[512];
} CovPdfLinkObj;

int cov_pdfium_extract_links(
    void *doc_ptr,
    int page_index,
    CovPdfLinkObj **out_links,
    int *out_count
) {
    *out_links = NULL;
    *out_count = 0;
    if (!doc_ptr) return 0;
    CovPdfDoc *wrapper = (CovPdfDoc *)doc_ptr;
    FPDF_DOCUMENT doc = wrapper->doc;
    if (!doc) return 0;
    FPDF_PAGE page = cov_doc_get_page(wrapper, page_index);
    if (!page) return 0;

    double page_h = FPDF_GetPageHeight(page);
    int cap = 0;
    int cnt = 0;
    CovPdfLinkObj *links = NULL;

    int start_pos = 0;
    FPDF_LINK link_annot = NULL;
    while (FPDFLink_Enumerate(page, &start_pos, &link_annot)) {
        if (!link_annot || cnt >= 512) break;
        FS_RECTF rect;
        if (!FPDFLink_GetAnnotRect(link_annot, &rect)) continue;

        float l = rect.left < rect.right ? rect.left : rect.right;
        float r = rect.left < rect.right ? rect.right : rect.left;
        float t_raw = (float)(page_h - (double)rect.top);
        float b_raw = (float)(page_h - (double)rect.bottom);
        float t = t_raw < b_raw ? t_raw : b_raw;
        float b = t_raw < b_raw ? b_raw : t_raw;
        if (r - l < 1.0f || b - t < 1.0f) continue;

        int target_page = -1;
        float target_y = -1.0f;
        char uri[512];
        uri[0] = '\0';

        FPDF_DEST dest = FPDFLink_GetDest(doc, link_annot);
        FPDF_ACTION act = FPDFLink_GetAction(link_annot);
        if (!dest && act) {
            unsigned long atype = FPDFAction_GetType(act);
            if (atype == PDFACTION_GOTO) {
                dest = FPDFAction_GetDest(doc, act);
            } else if (atype == PDFACTION_URI) {
                unsigned long ulen = FPDFAction_GetURIPath(doc, act, uri, sizeof(uri) - 1);
                if (ulen > 0) {
                    uri[sizeof(uri) - 1] = '\0';
                } else {
                    uri[0] = '\0';
                }
            }
        }
        if (dest) {
            int pg = FPDFDest_GetDestPageIndex(doc, dest);
            if (pg >= 0) {
                target_page = pg;
                FPDF_BOOL has_x = 0, has_y = 0, has_z = 0;
                float fx = 0.0f, fy = 0.0f, fz = 0.0f;
                if (FPDFDest_GetLocationInPage(dest, &has_x, &has_y, &has_z, &fx, &fy, &fz) && has_y) {
                    double dst_w = 0.0, dst_h = 0.0;
                    if (FPDF_GetPageSizeByIndex(doc, pg, &dst_w, &dst_h) != 0 && dst_h > 0.0) {
                        target_y = (float)(dst_h - (double)fy);
                        if (target_y < 0.0f) target_y = 0.0f;
                    }
                }
            }
        }

        if (target_page < 0 && uri[0] == '\0') continue;

        if (cnt >= cap) {
            int nc = cap == 0 ? 16 : cap * 2;
            CovPdfLinkObj *p = (CovPdfLinkObj *)realloc(links, (size_t)nc * sizeof(CovPdfLinkObj));
            if (!p) break;
            links = p;
            cap = nc;
        }
        CovPdfLinkObj *dst_obj = &links[cnt++];
        dst_obj->left = l;
        dst_obj->top = t;
        dst_obj->right = r;
        dst_obj->bottom = b;
        dst_obj->target_page = target_page;
        dst_obj->target_y = target_y;
        strncpy(dst_obj->uri, uri, sizeof(dst_obj->uri) - 1);
        dst_obj->uri[sizeof(dst_obj->uri) - 1] = '\0';
    }

    *out_links = links;
    *out_count = cnt;
    return 1;
}

void cov_pdfium_free(void *ptr) {
    free(ptr);
}
