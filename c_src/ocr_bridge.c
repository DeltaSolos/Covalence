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

static CovCvBox *boxa_to_cov(BOXA *boxa, int *out_count) {
    *out_count = 0;
    if (!boxa) return NULL;
    int n = boxaGetCount(boxa);
    if (n <= 0) return NULL;
    CovCvBox *arr = (CovCvBox *)calloc((size_t)n, sizeof(CovCvBox));
    if (!arr) return NULL;
    for (int i = 0; i < n; i++) {
        l_int32 x = 0, y = 0, w = 0, h = 0;
        boxaGetBoxGeometry(boxa, i, &x, &y, &w, &h);
        arr[i].x = (int)x;
        arr[i].y = (int)y;
        arr[i].w = (int)w;
        arr[i].h = (int)h;
    }
    *out_count = n;
    return arr;
}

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

    PIX *bin = NULL;
    if (p80 < 235) {
        PIX *norm = pixBackgroundNormSimple(gray, NULL, NULL);
        if (norm) {
            bin = pixThresholdToBinary(norm, 206);
            pixDestroy(&norm);
        }
    }
    if (!bin) {
        bin = pixThresholdToBinary(gray, 222);
    }
    /* Free 8-bit grayscale buffer immediately after binarization to lower peak RSS. */
    pixDestroy(&gray);
    if (!bin) {
        return 0;
    }

    /* Scale morphological kernels by DPI (tuned around 200 DPI baseline) */
    float scale = dpi > 10.0f ? (dpi / 200.0f) : 1.0f;
    int h_len = (int)(44.0f * scale);
    if (h_len < 15) h_len = 15;
    int v_len = (int)(32.0f * scale);
    if (v_len < 12) v_len = 12;

    /* 1. Solid horizontal & vertical lines with mild 1px skew tolerance using
     * composite DWA morphology (O(sqrt(N)) word ops instead of O(N) rasterops). */
    PIX *bin_h_tol = pixDilateBrickDwa(NULL, bin, 1, 2);
    PIX *hlines = pixOpenCompBrickDwa(NULL, bin_h_tol ? bin_h_tol : bin, h_len, 1);
    if (!hlines) {
        hlines = pixOpenCompBrick(NULL, bin_h_tol ? bin_h_tol : bin, h_len, 1);
    }
    if (bin_h_tol) pixDestroy(&bin_h_tol);

    PIX *bin_v_tol = pixDilateBrickDwa(NULL, bin, 2, 1);
    PIX *vlines = pixOpenCompBrickDwa(NULL, bin_v_tol ? bin_v_tol : bin, 1, v_len);
    if (!vlines) {
        vlines = pixOpenCompBrick(NULL, bin_v_tol ? bin_v_tol : bin, 1, v_len);
    }
    if (bin_v_tol) pixDestroy(&bin_v_tol);

    BOXA *hbox = pixConnCompBB(hlines, 8);
    BOXA *vbox = pixConnCompBB(vlines, 8);
    out->h_lines = boxa_to_cov(hbox, &out->h_line_count);
    out->v_lines = boxa_to_cov(vbox, &out->v_line_count);
    boxaDestroy(&hbox);
    boxaDestroy(&vbox);

    /* 2. Dotted / dashed horizontal lines:
     * Close small horizontal gaps, open to keep long thin runs, then subtract solid lines in-place. */
    int dot_gap = (int)(16.0f * scale);
    if (dot_gap < 6) dot_gap = 6;
    PIX *h_closed = pixCloseCompBrickDwa(NULL, bin, dot_gap, 1);
    if (!h_closed) {
        h_closed = pixCloseCompBrick(NULL, bin, dot_gap, 1);
    }
    PIX *h_all = h_closed ? pixOpenCompBrickDwa(NULL, h_closed, h_len, 1) : NULL;
    if (h_closed && !h_all) {
        h_all = pixOpenCompBrick(NULL, h_closed, h_len, 1);
    }
    if (h_closed) pixDestroy(&h_closed);
    if (h_all) {
        if (hlines) {
            pixSubtract(h_all, h_all, hlines);
        }
        /* Filter out tall blobs (text merged horizontally) by keeping thin components only */
        BOXA *dbox_raw = pixConnCompBB(h_all, 8);
        if (dbox_raw) {
            int nd = boxaGetCount(dbox_raw);
            CovCvBox *darr = NULL;
            int kept = 0;
            int cap = 0;
            int max_thick = (int)(9.0f * scale);
            if (max_thick < 4) max_thick = 4;
            for (int i = 0; i < nd; i++) {
                l_int32 x = 0, y = 0, w = 0, h = 0;
                boxaGetBoxGeometry(dbox_raw, i, &x, &y, &w, &h);
                if (h <= max_thick && w >= h_len) {
                    push_cov_box(&darr, &kept, &cap, (int)x, (int)y, (int)w, (int)h);
                }
            }
            out->dotted_lines = darr;
            out->dotted_line_count = kept;
            boxaDestroy(&dbox_raw);
        }
        pixDestroy(&h_all);
    }

    /* 3. Small square checkbox candidates (~9.5..24pt -> ~26..66px at 200 DPI)
     * Verify BOTH hollow interior AND strong 4-edge rectangular border density so letters
     * like 'O', '0', 'D', 'Q' and tiny bullet glyphs are rejected. */
    int min_cb = (int)(26.0f * scale);
    if (min_cb < 14) min_cb = 14;
    int max_cb = (int)(66.0f * scale);
    BOXA *cc_all = pixConnCompBB(bin, 8);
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
                    float interior = bin_rect_density(bin, x + pad, y + pad, x + w - pad, y + h - pad);
                    if (interior < 0.14f) {
                        int band = (int)(3.0f * scale);
                        if (band < 2) band = 2;
                        if (band > pad) band = pad;
                        float top_d = bin_rect_density(bin, x + 1, y, x + w - 1, y + band);
                        float bot_d = bin_rect_density(bin, x + 1, y + h - band, x + w - 1, y + h);
                        float lft_d = bin_rect_density(bin, x, y + 1, x + band, y + h - 1);
                        float rgt_d = bin_rect_density(bin, x + w - band, y + 1, x + w, y + h - 1);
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

    /* 4. Skip line subtraction & OCR completely when run_tesseract == 0.
     * When run_tesseract != 0, subtract lines in-place and pass 1-bit clean_bin directly
     * to TessBaseAPISetImage2 (skips 8x pixConvert1To8 RAM bloat + Otsu re-binarization). */
    if (run_tesseract) {
        if (hlines && vlines) {
            pixOr(hlines, hlines, vlines);
            pixDestroy(&vlines);
            pixSubtract(bin, bin, hlines);
            pixDestroy(&hlines);
        } else if (hlines) {
            pixSubtract(bin, bin, hlines);
            pixDestroy(&hlines);
        } else if (vlines) {
            pixSubtract(bin, bin, vlines);
            pixDestroy(&vlines);
        }

        TessBaseAPI *api = TessBaseAPICreate();
        if (api) {
            const char *use_lang = (lang && lang[0]) ? lang : "eng";
            /* bin is already normalized to dark ink (1) on white background (0), so skip
             * Tesseract's costly second inverted-image LSTM pass on noisy lines. */
            char *scan_vars[1] = { (char *)"tessedit_do_invert" };
            char *scan_vals[1] = { (char *)"0" };
            if (TessBaseAPIInit4(
                    api, tessdata_dir, use_lang, OEM_DEFAULT, NULL, 0, scan_vars, scan_vals, 1, 0
                ) == 0) {
                TessBaseAPISetImage2(api, bin);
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
        pixDestroy(&bin);
    } else {
        if (hlines) pixDestroy(&hlines);
        if (vlines) pixDestroy(&vlines);
        pixDestroy(&bin);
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
