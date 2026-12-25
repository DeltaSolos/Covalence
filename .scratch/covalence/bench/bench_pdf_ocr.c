#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>
#include <time.h>
#include <sys/resource.h>

#ifdef USE_PDFIUM
#include <fpdfview.h>
#include <fpdf_edit.h>
#endif

#ifdef USE_MUPDF
#include <mupdf/fitz.h>
#endif

#ifdef USE_OCR
#include <leptonica/allheaders.h>
#include <tesseract/capi.h>
#endif

static double now_ms(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (double)ts.tv_sec * 1000.0 + (double)ts.tv_nsec / 1e6;
}

static long peak_rss_kb(void) {
    struct rusage ru;
    getrusage(RUSAGE_SELF, &ru);
    return ru.ru_maxrss;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: %s <worksheet.pdf> [runs]\n", argv[0]);
        return 1;
    }
    const char *pdf_path = argv[1];
    int runs = (argc > 2) ? atoi(argv[2]) : 10;

#ifdef USE_PDFIUM
    double t0 = now_ms();
    FPDF_InitLibrary();
    FPDF_DOCUMENT doc = FPDF_LoadDocument(pdf_path, NULL);
    if (!doc) {
        fprintf(stderr, "PDFium failed to load %s\n", pdf_path);
        return 2;
    }
    FPDF_PAGE page = FPDF_LoadPage(doc, 0);
    double w_pt = FPDF_GetPageWidth(page);
    double h_pt = FPDF_GetPageHeight(page);
    /* 200 DPI */
    int w_px = (int)(w_pt * 200.0 / 72.0);
    int h_px = (int)(h_pt * 200.0 / 72.0);

    FPDF_BITMAP bmp = FPDFBitmap_Create(w_px, h_px, 0);
    FPDFBitmap_FillRect(bmp, 0, 0, w_px, h_px, 0xFFFFFFFF);
    FPDF_RenderPageBitmap(bmp, page, 0, 0, w_px, h_px, 0, FPDF_ANNOT);
    double cold_ms = now_ms() - t0;

    /* Warm full-page renders */
    double t1 = now_ms();
    for (int i = 0; i < runs; i++) {
        FPDFBitmap_FillRect(bmp, 0, 0, w_px, h_px, 0xFFFFFFFF);
        FPDF_RenderPageBitmap(bmp, page, 0, 0, w_px, h_px, 0, FPDF_ANNOT);
    }
    double warm_avg_ms = (now_ms() - t1) / runs;

    /* Warm 512x512 tile render */
    FPDF_BITMAP tile = FPDFBitmap_Create(512, 512, 0);
    FS_MATRIX mat = { 200.0f / 72.0f, 0, 0, 200.0f / 72.0f, -200.0f, -200.0f };
    FS_RECTF clip = { 0, 0, 512, 512 };
    double t2 = now_ms();
    for (int i = 0; i < runs; i++) {
        FPDFBitmap_FillRect(tile, 0, 0, 512, 512, 0xFFFFFFFF);
        FPDF_RenderPageBitmapWithMatrix(tile, page, &mat, &clip, FPDF_ANNOT);
    }
    double tile_avg_ms = (now_ms() - t2) / runs;

    /* Count vector paths & text objects (digital fast path) */
    double t3 = now_ms();
    int n_obj = FPDFPage_CountObjects(page);
    int n_path = 0, n_text = 0;
    for (int i = 0; i < n_obj; i++) {
        FPDF_PAGEOBJECT obj = FPDFPage_GetObject(page, i);
        int tp = FPDFPageObj_GetType(obj);
        if (tp == FPDF_PAGEOBJ_PATH) n_path++;
        else if (tp == FPDF_PAGEOBJ_TEXT) n_text++;
    }
    double obj_scan_ms = now_ms() - t3;

    printf("PDFIUM | page=%dx%d | cold=%.2f ms | warm_full=%.2f ms | warm_tile512=%.2f ms | obj_scan=%.3f ms (paths=%d text=%d) | peak_rss=%.1f MB\n",
           w_px, h_px, cold_ms, warm_avg_ms, tile_avg_ms, obj_scan_ms, n_path, n_text, peak_rss_kb() / 1024.0);

#ifdef USE_OCR
    /* Convert BGRA buffer to grayscale Leptonica Pix for CV + OCR benchmark */
    uint8_t *buf = (uint8_t *)FPDFBitmap_GetBuffer(bmp);
    int stride = FPDFBitmap_GetStride(bmp);
    PIX *pix = pixCreate(w_px, h_px, 8);
    for (int y = 0; y < h_px; y++) {
        uint8_t *row = buf + y * stride;
        l_uint32 *dst = pixGetData(pix) + y * pixGetWpl(pix);
        for (int x = 0; x < w_px; x++) {
            uint8_t b = row[x * 4 + 0];
            uint8_t g = row[x * 4 + 1];
            uint8_t r = row[x * 4 + 2];
            uint8_t lum = (uint8_t)((77 * r + 150 * g + 29 * b) >> 8);
            SET_DATA_BYTE(dst, x, lum);
        }
    }

    double t_cv0 = now_ms();
    PIX *bin = pixThresholdToBinary(pix, 200);
    PIX *hlines = pixOpenBrick(NULL, bin, 40, 1);
    PIX *vlines = pixOpenBrick(NULL, bin, 1, 40);
    BOXA *hbox = pixConnCompBB(hlines, 8);
    BOXA *vbox = pixConnCompBB(vlines, 8);
    int nh = boxaGetCount(hbox);
    int nv = boxaGetCount(vbox);
    double cv_ms = now_ms() - t_cv0;

    printf("LEPTONICA_CV | time=%.2f ms | horiz_lines=%d | vert_lines=%d | peak_rss=%.1f MB\n",
           cv_ms, nh, nv, peak_rss_kb() / 1024.0);

    double t_ti0 = now_ms();
    TessBaseAPI *api = TessBaseAPICreate();
    if (TessBaseAPIInit3(api, NULL, "eng") != 0) {
        fprintf(stderr, "Tesseract init failed (check TESSDATA_PREFIX)\n");
        return 3;
    }
    double tess_init_ms = now_ms() - t_ti0;

    double t_ocr0 = now_ms();
    TessBaseAPISetImage2(api, pix);
    char *txt = TessBaseAPIGetUTF8Text(api);
    double tess_ocr_ms = now_ms() - t_ocr0;

    size_t tlen = txt ? strlen(txt) : 0;
    printf("TESSERACT | init=%.2f ms | ocr=%.2f ms | chars=%zu | peak_rss=%.1f MB\n",
           tess_init_ms, tess_ocr_ms, tlen, peak_rss_kb() / 1024.0);
    if (txt) {
        printf("OCR_SAMPLE: %.160s\n", txt);
        TessDeleteText(txt);
    }
    TessBaseAPIDelete(api);
    boxaDestroy(&hbox);
    boxaDestroy(&vbox);
    pixDestroy(&hlines);
    pixDestroy(&vlines);
    pixDestroy(&bin);
    pixDestroy(&pix);
#endif

    FPDFBitmap_Destroy(tile);
    FPDFBitmap_Destroy(bmp);
    FPDF_ClosePage(page);
    FPDF_CloseDocument(doc);
    FPDF_DestroyLibrary();
#endif

#ifdef USE_MUPDF
    double t0 = now_ms();
    fz_context *ctx = fz_new_context(NULL, NULL, FZ_STORE_UNLIMITED);
    fz_register_document_handlers(ctx);
    fz_document *doc = fz_open_document(ctx, pdf_path);
    fz_page *page = fz_load_page(ctx, doc, 0);
    fz_matrix ctm = fz_scale(200.0f / 72.0f, 200.0f / 72.0f);
    fz_rect bounds = fz_bound_page(ctx, page);
    fz_irect bbox = fz_round_rect(fz_transform_rect(bounds, ctm));
    fz_pixmap *pix = fz_new_pixmap_from_page(ctx, page, ctm, fz_device_rgb(ctx), 0);
    double cold_ms = now_ms() - t0;

    double t1 = now_ms();
    for (int i = 0; i < runs; i++) {
        fz_pixmap *p = fz_new_pixmap_from_page(ctx, page, ctm, fz_device_rgb(ctx), 0);
        fz_drop_pixmap(ctx, p);
    }
    double warm_avg_ms = (now_ms() - t1) / runs;

    fz_irect tbbox = { 200, 200, 712, 712 };
    double t2 = now_ms();
    for (int i = 0; i < runs; i++) {
        fz_pixmap *tp = fz_new_pixmap_with_bbox(ctx, fz_device_rgb(ctx), tbbox, NULL, 0);
        fz_clear_pixmap_with_value(ctx, tp, 0xFF);
        fz_device *dev = fz_new_draw_device(ctx, ctm, tp);
        fz_run_page(ctx, page, dev, fz_identity, NULL);
        fz_close_device(ctx, dev);
        fz_drop_device(ctx, dev);
        fz_drop_pixmap(ctx, tp);
    }
    double tile_avg_ms = (now_ms() - t2) / runs;

    printf("MUPDF | page=%dx%d | cold=%.2f ms | warm_full=%.2f ms | warm_tile512=%.2f ms | peak_rss=%.1f MB\n",
           bbox.x1 - bbox.x0, bbox.y1 - bbox.y0, cold_ms, warm_avg_ms, tile_avg_ms, peak_rss_kb() / 1024.0);

    fz_drop_pixmap(ctx, pix);
    fz_drop_page(ctx, page);
    fz_drop_document(ctx, doc);
    fz_drop_context(ctx);
#endif

    return 0;
}
