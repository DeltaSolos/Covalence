#include <leptonica/allheaders.h>
#include <tesseract/capi.h>

#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    int x;
    int y;
    int w;
    int h;
} CovCvBox;

typedef struct {
    int x;
    int y;
    int w;
    int h;
    float confidence;
    char *text;
} CovOcrWord;

typedef struct {
    CovCvBox *h_lines;
    int h_line_count;
    CovCvBox *v_lines;
    int v_line_count;
    CovCvBox *dotted_lines;
    int dotted_line_count;
    CovCvBox *small_boxes;
    int small_box_count;
    CovOcrWord *words;
    int word_count;
} CovOcrScanOutput;

/* Counts fraction of foreground (1) pixels in a rectangular window of a 1-bit PIX
 * using direct 32-bit word popcount (32x faster than pixel-by-pixel pixGetPixel). */
static float bin_rect_density(PIX *bin, int x0, int y0, int x1, int y1) {
    int pw = pixGetWidth(bin);
    int ph = pixGetHeight(bin);
    if (x0 < 0) x0 = 0;
    if (y0 < 0) y0 = 0;
    if (x1 > pw) x1 = pw;
    if (y1 > ph) y1 = ph;
    if (x1 <= x0 || y1 <= y0) return 0.0f;

    l_uint32 *data = pixGetData(bin);
    l_int32 wpl = pixGetWpl(bin);
    int w0 = x0 >> 5;
    int b0 = x0 & 31;
    int w1 = (x1 - 1) >> 5;
    int b1 = (x1 - 1) & 31;
    l_uint32 left_mask = 0xFFFFFFFFu >> b0;
    l_uint32 right_mask = 0xFFFFFFFFu << (31 - b1);

    int fg = 0;
    int total = (x1 - x0) * (y1 - y0);
    if (w0 == w1) {
        l_uint32 mask = left_mask & right_mask;
        for (int py = y0; py < y1; py++) {
            fg += __builtin_popcount(data[py * wpl + w0] & mask);
        }
    } else {
        for (int py = y0; py < y1; py++) {
            const l_uint32 *row = data + py * wpl;
            fg += __builtin_popcount(row[w0] & left_mask);
            for (int w = w0 + 1; w < w1; w++) {
                fg += __builtin_popcount(row[w]);
            }
            fg += __builtin_popcount(row[w1] & right_mask);
        }
    }
    return (float)fg / (float)total;
}

/* Helper to push a box onto a dynamically grown CovCvBox array (avoids over-allocating
 * calloc(nc, ...) for every connected component on dense pages). */
static int push_cov_box(CovCvBox **arr, int *count, int *cap, int x, int y, int w, int h) {
    if (*count >= *cap) {
        int new_cap = (*cap == 0) ? 16 : (*cap * 2);
        CovCvBox *next = (CovCvBox *)realloc(*arr, (size_t)new_cap * sizeof(CovCvBox));
        if (!next) return 0;
        *arr = next;
        *cap = new_cap;
    }
    CovCvBox *slot = &(*arr)[*count];
    slot->x = x;
    slot->y = y;
    slot->w = w;
    slot->h = h;
    (*count)++;
    return 1;
}

/* Runs deterministic Leptonica CV (horizontal/vertical lines, dotted lines, small checkboxes)
 * followed by line-subtracted Tesseract OCR (releasing TessBaseAPI immediately when done
 * so idle RAM stays low).
 */
int cov_ocr_scan_rgba(
    const uint8_t *rgba,
    int width,
    int height,
    float dpi,
    const char *lang,
    const char *tessdata_dir,
    int run_tesseract,
    CovOcrScanOutput *out
) {
    if (!rgba || width <= 0 || height <= 0 || !out) return 0;
    memset(out, 0, sizeof(*out));

    /* Convert RGBA to 8-bit grayscale Leptonica PIX packing 4 pixels per 32-bit word
     * & sampling background luminance every 4x4 pixels with zero inner-loop branches. */
    PIX *gray = pixCreate(width, height, 8);
    if (!gray) return 0;
    l_int32 wpl = pixGetWpl(gray);
    l_uint32 *gdata = pixGetData(gray);
    unsigned int hist[256];
    memset(hist, 0, sizeof(hist));
    unsigned int hist_total = 0;

    int width4 = width & ~3;
    for (int y = 0; y < height; y++) {
        const uint8_t *row = rgba + (size_t)y * (size_t)width * 4;
        l_uint32 *dst = gdata + y * wpl;
        if ((y & 3) == 0) {
            for (int x = 0; x < width4; x += 4) {
                const uint8_t *p = row + (size_t)x * 4;
                l_uint32 l0 = (l_uint32)((77u * p[0] + 150u * p[1] + 29u * p[2]) >> 8);
                l_uint32 l1 = (l_uint32)((77u * p[4] + 150u * p[5] + 29u * p[6]) >> 8);
                l_uint32 l2 = (l_uint32)((77u * p[8] + 150u * p[9] + 29u * p[10]) >> 8);
                l_uint32 l3 = (l_uint32)((77u * p[12] + 150u * p[13] + 29u * p[14]) >> 8);
                dst[x >> 2] = (l0 << 24) | (l1 << 16) | (l2 << 8) | l3;
                hist[l0]++;
                hist_total++;
            }
            for (int x = width4; x < width; x++) {
                const uint8_t *p = row + (size_t)x * 4;
                uint8_t lum = (uint8_t)((77u * p[0] + 150u * p[1] + 29u * p[2]) >> 8);
                SET_DATA_BYTE(dst, x, lum);
                if ((x & 3) == 0) {
                    hist[lum]++;
                    hist_total++;
                }
            }
        } else {
            for (int x = 0; x < width4; x += 4) {
                const uint8_t *p = row + (size_t)x * 4;
                l_uint32 l0 = (l_uint32)((77u * p[0] + 150u * p[1] + 29u * p[2]) >> 8);
                l_uint32 l1 = (l_uint32)((77u * p[4] + 150u * p[5] + 29u * p[6]) >> 8);
                l_uint32 l2 = (l_uint32)((77u * p[8] + 150u * p[9] + 29u * p[10]) >> 8);
                l_uint32 l3 = (l_uint32)((77u * p[12] + 150u * p[13] + 29u * p[14]) >> 8);
                dst[x >> 2] = (l0 << 24) | (l1 << 16) | (l2 << 8) | l3;
            }
            for (int x = width4; x < width; x++) {
                const uint8_t *p = row + (size_t)x * 4;
                uint8_t lum = (uint8_t)((77u * p[0] + 150u * p[1] + 29u * p[2]) >> 8);
                SET_DATA_BYTE(dst, x, lum);
            }
        }
    }

    /* Estimate 80th percentile background brightness to pick optimal threshold:
     * - Clean white/digital pages (p80 >= 235): use threshold 222 so light-gray form rules (#CCC) survive.
     * - Uneven/darker scans (p80 < 235): normalize illumination before binarizing. */
    int p80 = 255;
    if (hist_total > 0) {
        unsigned int target = (hist_total * 4u) / 5u;
        unsigned int acc = 0;
        for (int i = 0; i < 256; i++) {
            acc += hist[i];
            if (acc >= target) {
                p80 = i;
                break;
            }
        }
    }

    /* Build two clean 1-bit views from 8-bit grayscale:
     * 1) `bin_text`: illumination-normalized so text, underlines (`___`), and dotted blanks
     *    inside green/gray/blue shaded boxes stay crisp dark ink on clean white background.
     * 2) `bin_lines`: union of `bin_text` + thin light-gray rules (with solid tinted boxes
     *    removed via 11x11 opening so shaded boxes never turn into solid black blobs). */
    PIX *norm = pixBackgroundNormSimple(gray, NULL, NULL);
    PIX *bin_text = NULL;
    if (norm) {
        bin_text = pixThresholdToBinary(norm, 174);
        pixDestroy(&norm);
    }
    if (!bin_text) {
        bin_text = pixThresholdToBinary(gray, p80 < 235 ? 196 : 206);
    }

    PIX *bin_light = NULL;
    if (p80 >= 235) {
        bin_light = pixThresholdToBinary(gray, 224);
        if (bin_light) {
            /* Strip solid filled tinted/shaded rectangles (>= 11x11px) while preserving thin
             * 1..4px light-gray Karopapier grid lines and faint form borders! */
            PIX *solid = pixOpenBrickDwa(NULL, bin_light, 11, 11);
            if (!solid) solid = pixOpenBrick(NULL, bin_light, 11, 11);
            if (solid) {
                PIX *solid_dil = pixDilateBrickDwa(NULL, solid, 5, 5);
                pixSubtract(bin_light, bin_light, solid_dil ? solid_dil : solid);
                if (solid_dil) pixDestroy(&solid_dil);
                pixDestroy(&solid);
            }
        }
    }
    /* Free 8-bit grayscale buffer immediately after binarization to lower peak RSS. */
    pixDestroy(&gray);
    if (!bin_text) {
        if (bin_light) pixDestroy(&bin_light);
        return 0;
    }

    PIX *bin_lines = bin_light ? pixOr(NULL, bin_text, bin_light) : pixClone(bin_text);
    if (bin_light) pixDestroy(&bin_light);
    if (!bin_lines) {
        pixDestroy(&bin_text);
        return 0;
    }

    /* Scale morphological kernels by DPI (tuned around 200 DPI baseline) */
    float scale = dpi > 10.0f ? (dpi / 200.0f) : 1.0f;
    int h_len = (int)(32.0f * scale);
    if (h_len < 14) h_len = 14;
    int v_len = (int)(30.0f * scale);
    if (v_len < 12) v_len = 12;

    /* 1. Solid horizontal & vertical lines with mild 1px skew tolerance using
     * composite DWA morphology (O(sqrt(N)) word ops instead of O(N) rasterops). */
    PIX *bin_h_tol = pixDilateBrickDwa(NULL, bin_lines, 1, 2);
    PIX *hlines = pixOpenCompBrickDwa(NULL, bin_h_tol ? bin_h_tol : bin_lines, h_len, 1);
    if (!hlines) {
        hlines = pixOpenCompBrick(NULL, bin_h_tol ? bin_h_tol : bin_lines, h_len, 1);
    }
    if (bin_h_tol) pixDestroy(&bin_h_tol);

    PIX *bin_v_tol = pixDilateBrickDwa(NULL, bin_lines, 2, 1);
    PIX *vlines = pixOpenCompBrickDwa(NULL, bin_v_tol ? bin_v_tol : bin_lines, 1, v_len);
    if (!vlines) {
        vlines = pixOpenCompBrick(NULL, bin_v_tol ? bin_v_tol : bin_lines, 1, v_len);
    }
    if (bin_v_tol) pixDestroy(&bin_v_tol);

    int max_line_thick = (int)(9.0f * scale);
    if (max_line_thick < 5) max_line_thick = 5;

    BOXA *hbox = pixConnCompBB(hlines, 8);
    if (hbox) {
        int nh = boxaGetCount(hbox);
        CovCvBox *harr = NULL;
        int kept = 0, cap = 0;
        for (int i = 0; i < nh; i++) {
            l_int32 x = 0, y = 0, w = 0, h = 0;
            boxaGetBoxGeometry(hbox, i, &x, &y, &w, &h);
            if (h <= max_line_thick && w >= h_len) {
                push_cov_box(&harr, &kept, &cap, (int)x, (int)y, (int)w, (int)h);
            }
        }
        out->h_lines = harr;
        out->h_line_count = kept;
        boxaDestroy(&hbox);
    }

    BOXA *vbox = pixConnCompBB(vlines, 8);
    if (vbox) {
        int nv = boxaGetCount(vbox);
        CovCvBox *varr = NULL;
        int kept = 0, cap = 0;
        for (int i = 0; i < nv; i++) {
            l_int32 x = 0, y = 0, w = 0, h = 0;
            boxaGetBoxGeometry(vbox, i, &x, &y, &w, &h);
            if (w <= max_line_thick && h >= v_len) {
                push_cov_box(&varr, &kept, &cap, (int)x, (int)y, (int)w, (int)h);
            }
        }
        out->v_lines = varr;
        out->v_line_count = kept;
        boxaDestroy(&vbox);
    }

    /* 2. Dotted / spaced-dot horizontal lines (including inside shaded boxes!):
     * Filter to dot-sized components first so normal text letters NEVER merge into fake
     * dotted lines, then close horizontally across spaced dots (` . . . . . . `). */
    int max_dot = (int)(7.0f * scale);
    if (max_dot < 4) max_dot = 4;
    int dot_gap = (int)(22.0f * scale);
    if (dot_gap < 8) dot_gap = 8;
    int dot_min_len = (int)(34.0f * scale);
    if (dot_min_len < 16) dot_min_len = 16;

    BOXA *cc_text = pixConnCompBB(bin_text, 8);
    if (cc_text) {
        PIX *dots_only = pixCreate(width, height, 1);
        if (dots_only) {
            int nt = boxaGetCount(cc_text);
            int dot_cnt = 0;
            for (int i = 0; i < nt; i++) {
                l_int32 x = 0, y = 0, w = 0, h = 0;
                boxaGetBoxGeometry(cc_text, i, &x, &y, &w, &h);
                if (w >= 1 && w <= max_dot && h >= 1 && h <= max_dot) {
                    pixRasterop(dots_only, x, y, w, h, PIX_SET, NULL, 0, 0);
                    dot_cnt++;
                }
            }
            if (dot_cnt >= 4) {
                PIX *d_closed = pixCloseCompBrickDwa(NULL, dots_only, dot_gap, 2);
                if (!d_closed) d_closed = pixCloseCompBrick(NULL, dots_only, dot_gap, 2);
                PIX *d_open = d_closed ? pixOpenCompBrickDwa(NULL, d_closed, dot_min_len, 1) : NULL;
                if (d_closed && !d_open) d_open = pixOpenCompBrick(NULL, d_closed, dot_min_len, 1);
                if (d_closed) pixDestroy(&d_closed);
                if (d_open) {
                    if (hlines) pixSubtract(d_open, d_open, hlines);
                    BOXA *dbox_raw = pixConnCompBB(d_open, 8);
                    if (dbox_raw) {
                        int nd = boxaGetCount(dbox_raw);
                        CovCvBox *darr = NULL;
                        int kept = 0, cap = 0;
                        int max_thick = max_dot + 3;
                        for (int i = 0; i < nd; i++) {
                            l_int32 x = 0, y = 0, w = 0, h = 0;
                            boxaGetBoxGeometry(dbox_raw, i, &x, &y, &w, &h);
                            if (h <= max_thick && w >= dot_min_len) {
                                push_cov_box(&darr, &kept, &cap, (int)x, (int)y, (int)w, (int)h);
                            }
                        }
                        out->dotted_lines = darr;
                        out->dotted_line_count = kept;
                        boxaDestroy(&dbox_raw);
                    }
                    pixDestroy(&d_open);
                }
            }
            pixDestroy(&dots_only);
        }
        boxaDestroy(&cc_text);
    }

    /* 3. Small square checkbox candidates (~9.5..24pt -> ~26..66px at 200 DPI)
     * Verify BOTH hollow interior AND strong 4-edge rectangular border density so letters
     * like 'O', '0', 'D', 'Q' and tiny bullet glyphs are rejected. */
    int min_cb = (int)(26.0f * scale);
    if (min_cb < 14) min_cb = 14;
    int max_cb = (int)(66.0f * scale);
    BOXA *cc_all = pixConnCompBB(bin_lines, 8);
    if (cc_all) {
        int nc = boxaGetCount(cc_all);
        CovCvBox *cbs = NULL;
        int kept = 0;
        int cap = 0;
        for (int i = 0; i < nc; i++) {
            l_int32 x = 0, y = 0, w = 0, h = 0;
            boxaGetBoxGeometry(cc_all, i, &x, &y, &w, &h);
            if (w >= min_cb && w <= max_cb && h >= min_cb && h <= max_cb) {
                float ratio = (float)w / (float)h;
                if (ratio >= 0.82f && ratio <= 1.22f) {
                    int pad = w / 4;
                    if (pad < 4) pad = 4;
                    float interior = bin_rect_density(bin_lines, x + pad, y + pad, x + w - pad, y + h - pad);
                    if (interior < 0.14f) {
                        int band = (int)(3.0f * scale);
                        if (band < 2) band = 2;
                        if (band > pad) band = pad;
                        float top_d = bin_rect_density(bin_lines, x + 1, y, x + w - 1, y + band);
                        float bot_d = bin_rect_density(bin_lines, x + 1, y + h - band, x + w - 1, y + h);
                        float lft_d = bin_rect_density(bin_lines, x, y + 1, x + band, y + h - 1);
                        float rgt_d = bin_rect_density(bin_lines, x + w - band, y + 1, x + w, y + h - 1);
                        if (top_d >= 0.55f && bot_d >= 0.55f && lft_d >= 0.55f && rgt_d >= 0.55f) {
                            push_cov_box(&cbs, &kept, &cap, (int)x, (int)y, (int)w, (int)h);
                        }
                    }
                }
            }
        }
        out->small_boxes = cbs;
        out->small_box_count = kept;
        boxaDestroy(&cc_all);
    }

    pixDestroy(&bin_lines);

    /* 4. Skip line subtraction & OCR completely when run_tesseract == 0.
     * When run_tesseract != 0, subtract ONLY thin lines from background-normalized `bin_text`
     * and pass 1-bit `bin_text` directly to TessBaseAPISetImage2! */
    if (run_tesseract) {
        if (hlines && vlines) {
            pixOr(hlines, hlines, vlines);
            pixDestroy(&vlines);
            pixSubtract(bin_text, bin_text, hlines);
            pixDestroy(&hlines);
        } else if (hlines) {
            pixSubtract(bin_text, bin_text, hlines);
            pixDestroy(&hlines);
        } else if (vlines) {
            pixSubtract(bin_text, bin_text, vlines);
            pixDestroy(&vlines);
        }

        TessBaseAPI *api = TessBaseAPICreate();
        if (api) {
            const char *use_lang = (lang && lang[0]) ? lang : "eng";
            /* bin_text is already normalized to dark ink (1) on white background (0), so skip
             * Tesseract's costly second inverted-image LSTM pass on noisy lines. */
            char *scan_vars[1] = { (char *)"tessedit_do_invert" };
            char *scan_vals[1] = { (char *)"0" };
            if (TessBaseAPIInit4(
                    api, tessdata_dir, use_lang, OEM_DEFAULT, NULL, 0, scan_vars, scan_vals, 1, 0
                ) == 0) {
                TessBaseAPISetImage2(api, bin_text);
                TessBaseAPISetSourceResolution(api, (int)(dpi > 10.0f ? dpi : 200.0f));
                if (TessBaseAPIRecognize(api, NULL) == 0) {
                    TessResultIterator *ri = TessBaseAPIGetIterator(api);
                    if (ri) {
                        int cap = 128;
                        int count = 0;
                        CovOcrWord *words = (CovOcrWord *)calloc((size_t)cap, sizeof(CovOcrWord));
                        const TessPageIterator *pi = TessResultIteratorGetPageIteratorConst(ri);
                        do {
                            char *txt = TessResultIteratorGetUTF8Text(ri, RIL_WORD);
                            if (txt) {
                                char *p = txt;
                                while (*p == ' ' || *p == '\t' || *p == '\r' || *p == '\n') p++;
                                size_t len = strlen(p);
                                while (len > 0 && (p[len - 1] == ' ' || p[len - 1] == '\t' || p[len - 1] == '\r' || p[len - 1] == '\n')) {
                                    len--;
                                }
                                int x1 = 0, y1 = 0, x2 = 0, y2 = 0;
                                if (len > 0 && TessPageIteratorBoundingBox(pi, RIL_WORD, &x1, &y1, &x2, &y2)) {
                                    if (count >= cap) {
                                        cap *= 2;
                                        words = (CovOcrWord *)realloc(words, (size_t)cap * sizeof(CovOcrWord));
                                    }
                                    char *copy = (char *)malloc(len + 1);
                                    memcpy(copy, p, len);
                                    copy[len] = '\0';
                                    words[count].x = x1;
                                    words[count].y = y1;
                                    words[count].w = x2 - x1;
                                    words[count].h = y2 - y1;
                                    words[count].confidence = TessResultIteratorConfidence(ri, RIL_WORD);
                                    words[count].text = copy;
                                    count++;
                                }
                                TessDeleteText(txt);
                            }
                        } while (TessPageIteratorNext((TessPageIterator *)pi, RIL_WORD));
                        out->words = words;
                        out->word_count = count;
                        TessResultIteratorDelete(ri);
                    }
                }
            }
            TessBaseAPIDelete(api);
        }
        pixDestroy(&bin_text);
    } else {
        if (hlines) pixDestroy(&hlines);
        if (vlines) pixDestroy(&vlines);
        pixDestroy(&bin_text);
    }
    return 1;
}

void cov_ocr_free_output(CovOcrScanOutput *out) {
    if (!out) return;
    free(out->h_lines);
    free(out->v_lines);
    free(out->dotted_lines);
    free(out->small_boxes);
    if (out->words) {
        for (int i = 0; i < out->word_count; i++) {
            free(out->words[i].text);
        }
        free(out->words);
    }
    memset(out, 0, sizeof(*out));
}

/* Short-lived reusable crop OCR session (kept alive only for one convert_strokes_to_field
 * invocation and destroyed via Rust Drop so idle RSS remains < 80 MB). */
typedef struct {
    TessBaseAPI *api;
} CovOcrCropSession;

CovOcrCropSession *cov_ocr_crop_session_new(
    const char *lang,
    const char *tessdata_dir,
    const char *whitelist
) {
    TessBaseAPI *api = TessBaseAPICreate();
    if (!api) return NULL;
    const char *use_lang = (lang && lang[0]) ? lang : "eng";
    int rc;
    if (whitelist && whitelist[0]) {
        /* Disable English word dictionaries at init time in Math mode so variables like
         * 3x+2y aren't mangled into words AND Tesseract skips loading DAWG dictionaries.
         * Also disable tessedit_do_invert since crops are always black ink on white paper. */
        char *vars_vec[3] = {
            (char *)"load_system_dawg",
            (char *)"load_freq_dawg",
            (char *)"tessedit_do_invert"
        };
        char *vars_vals[3] = { (char *)"0", (char *)"0", (char *)"0" };
        rc = TessBaseAPIInit4(
            api, tessdata_dir, use_lang, OEM_DEFAULT, NULL, 0, vars_vec, vars_vals, 3, 0
        );
    } else {
        char *vars_vec[1] = { (char *)"tessedit_do_invert" };
        char *vars_vals[1] = { (char *)"0" };
        rc = TessBaseAPIInit4(
            api, tessdata_dir, use_lang, OEM_DEFAULT, NULL, 0, vars_vec, vars_vals, 1, 0
        );
    }
    if (rc != 0) {
        TessBaseAPIDelete(api);
        return NULL;
    }
    TessBaseAPISetVariable(api, "user_defined_dpi", "300");
    if (whitelist && whitelist[0]) {
        TessBaseAPISetVariable(api, "tessedit_char_whitelist", whitelist);
    }
    CovOcrCropSession *session = (CovOcrCropSession *)malloc(sizeof(CovOcrCropSession));
    if (!session) {
        TessBaseAPIDelete(api);
        return NULL;
    }
    session->api = api;
    return session;
}

char *cov_ocr_crop_session_recognize_gray(
    CovOcrCropSession *session,
    const uint8_t *gray,
    int width,
    int height,
    int psm,
    float *out_confidence
) {
    if (out_confidence) *out_confidence = 0.0f;
    if (!session || !session->api || !gray || width <= 0 || height <= 0) return NULL;

    TessBaseAPISetPageSegMode(session->api, (TessPageSegMode)psm);
    TessBaseAPISetImage(session->api, gray, width, height, 1, width);
    TessBaseAPISetSourceResolution(session->api, 300);

    char *result = NULL;
    if (TessBaseAPIRecognize(session->api, NULL) == 0) {
        char *txt = TessBaseAPIGetUTF8Text(session->api);
        if (txt) {
            size_t len = strlen(txt);
            result = (char *)malloc(len + 1);
            if (result) {
                memcpy(result, txt, len + 1);
            }
            TessDeleteText(txt);
        }
        if (out_confidence) {
            *out_confidence = (float)TessBaseAPIMeanTextConf(session->api);
        }
    }
    return result;
}

void cov_ocr_crop_session_destroy(CovOcrCropSession *session) {
    if (!session) return;
    if (session->api) {
        TessBaseAPIDelete(session->api);
        session->api = NULL;
    }
    free(session);
}

/* Dedicated handwriting / snippet crop OCR bridge:
 * - Zero line subtraction (preserves handwritten 1, l, t, +, -, =, fraction bars, etc.)
 * - Feeds 8-bit grayscale directly to Tesseract 5 LSTM at explicit 300 DPI
 * - Supports explicit PageSegMode (6=SINGLE_BLOCK, 7=SINGLE_LINE, 8=SINGLE_WORD, 10=SINGLE_CHAR, 11=SPARSE)
 * - Optional char whitelist (pass NULL for unrestricted)
 * - Releases TessBaseAPI immediately so idle RSS stays < 80 MB.
 */
char *cov_ocr_recognize_crop(
    const uint8_t *rgba,
    int width,
    int height,
    int psm,
    const char *lang,
    const char *tessdata_dir,
    const char *whitelist,
    float *out_confidence
) {
    if (out_confidence) *out_confidence = 0.0f;
    if (!rgba || width <= 0 || height <= 0) return NULL;

    size_t npix = (size_t)width * (size_t)height;
    uint8_t *gray = (uint8_t *)malloc(npix);
    if (!gray) return NULL;
    for (size_t i = 0; i < npix; i++) {
        const uint8_t *p = rgba + i * 4;
        gray[i] = (uint8_t)((77u * p[0] + 150u * p[1] + 29u * p[2]) >> 8);
    }

    CovOcrCropSession *session = cov_ocr_crop_session_new(lang, tessdata_dir, whitelist);
    char *result = NULL;
    if (session) {
        result = cov_ocr_crop_session_recognize_gray(session, gray, width, height, psm, out_confidence);
        cov_ocr_crop_session_destroy(session);
    }
    free(gray);
    return result;
}

void cov_ocr_free_string(char *s) {
    free(s);
}

/* Native raster image decoder (JPEG / PNG / WebP / BMP / TIFF / GIF / PNM) via already-linked
 * Leptonica (`pixReadMem`). Outputs straight 8-bit RGBA (`*out_rgba`) allocated via malloc.
 * Caller must free `*out_rgba` with `cov_leptonica_free`. Returns 0 on success.
 */
int cov_leptonica_decode_image(
    const uint8_t *data,
    size_t len,
    uint8_t **out_rgba,
    int *out_w,
    int *out_h
) {
    if (out_rgba) *out_rgba = NULL;
    if (out_w) *out_w = 0;
    if (out_h) *out_h = 0;
    if (!data || len == 0 || !out_rgba || !out_w || !out_h) return -1;

    PIX *raw = pixReadMem(data, len);
    if (!raw) return -2;

    l_int32 orig_spp = pixGetSpp(raw);
    PIX *rgba_pix = pixConvertTo32(raw);
    pixDestroy(&raw);
    if (!rgba_pix) return -3;

    int w = pixGetWidth(rgba_pix);
    int h = pixGetHeight(rgba_pix);
    if (w <= 0 || h <= 0 || w > 16384 || h > 16384) {
        pixDestroy(&rgba_pix);
        return -4;
    }

    size_t nbytes = (size_t)w * (size_t)h * 4u;
    uint8_t *buf = (uint8_t *)malloc(nbytes);
    if (!buf) {
        pixDestroy(&rgba_pix);
        return -5;
    }

    l_uint32 *src = pixGetData(rgba_pix);
    l_int32 wpl = pixGetWpl(rgba_pix);
    int has_alpha = (orig_spp == 4);
    for (int y = 0; y < h; y++) {
        const l_uint32 *row = src + (size_t)y * (size_t)wpl;
        uint8_t *dst = buf + (size_t)y * (size_t)w * 4u;
        for (int x = 0; x < w; x++) {
            l_uint32 px = row[x];
            dst[x * 4 + 0] = (uint8_t)((px >> L_RED_SHIFT) & 0xFFu);
            dst[x * 4 + 1] = (uint8_t)((px >> L_GREEN_SHIFT) & 0xFFu);
            dst[x * 4 + 2] = (uint8_t)((px >> L_BLUE_SHIFT) & 0xFFu);
            dst[x * 4 + 3] = has_alpha ? (uint8_t)((px >> L_ALPHA_SHIFT) & 0xFFu) : 255u;
        }
    }

    pixDestroy(&rgba_pix);
    *out_rgba = buf;
    *out_w = w;
    *out_h = h;
    return 0;
}

void cov_leptonica_free(void *ptr) {
    free(ptr);
}
