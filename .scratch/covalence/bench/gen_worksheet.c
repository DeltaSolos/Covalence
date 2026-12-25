#include <stdio.h>
#include <string.h>

/* Generates a clean, valid single-page A4 school worksheet PDF with:
 * - Printed prompts
 * - Solid underlines (vector lines)
 * - Dotted lines (dashed vector lines + text dots)
 * - Empty rectangle box
 * - Checkboxes
 * Zero external dependencies. */
int main(int argc, char **argv) {
    const char *path = (argc > 1) ? argv[1] : "worksheet.pdf";
    FILE *f = fopen(path, "wb");
    if (!f) {
        perror("fopen");
        return 1;
    }

    const char *stream =
        "BT /F1 18 Tf 50 780 Td (Physics Worksheet - Chapter 3) Tj ET\n"
        "BT /F1 12 Tf 50 740 Td (Name:) Tj ET\n"
        "q 0.8 w 95 737 m 320 737 l S Q\n"
        "BT /F1 12 Tf 340 740 Td (Date:) Tj ET\n"
        "q 0.8 w 378 737 m 540 737 l S Q\n"
        "BT /F1 12 Tf 50 695 Td (1. Calculate the velocity of an object moving 120 m in 6 s:) Tj ET\n"
        "q 0.8 w [2 4] 0 d 50 665 m 540 665 l S Q\n"
        "q 0.8 w [2 4] 0 d 50 635 m 540 635 l S Q\n"
        "BT /F1 12 Tf 50 595 Td (2. Select all scalar quantities:) Tj ET\n"
        "q 0.9 w 50 568 12 12 re S Q\n"
        "BT /F1 12 Tf 70 570 Td (Speed) Tj ET\n"
        "q 0.9 w 160 568 12 12 re S Q\n"
        "BT /F1 12 Tf 180 570 Td (Velocity) Tj ET\n"
        "q 0.9 w 290 568 12 12 re S Q\n"
        "BT /F1 12 Tf 310 570 Td (Temperature) Tj ET\n"
        "BT /F1 12 Tf 50 525 Td (3. Show your derivation in the box below:) Tj ET\n"
        "q 1.0 w 50 320 490 190 re S Q\n"
        "BT /F1 12 Tf 50 280 Td (4. Final answer: ........................) Tj ET\n"
        "BT /F1 12 Tf 50 245 Td (5. Notes: ________________________________________) Tj ET\n";

    size_t slen = strlen(stream);
    long offs[6] = {0};

    fprintf(f, "%%PDF-1.4\n");

    offs[1] = ftell(f);
    fprintf(f, "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    offs[2] = ftell(f);
    fprintf(f, "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    offs[3] = ftell(f);
    fprintf(f,
            "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] "
            "/Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n");

    offs[4] = ftell(f);
    fprintf(f,
            "4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");

    offs[5] = ftell(f);
    fprintf(f, "5 0 obj\n<< /Length %zu >>\nstream\n%sendstream\nendobj\n",
            slen, stream);

    long xref_pos = ftell(f);
    fprintf(f, "xref\n0 6\n0000000000 65535 f \n");
    for (int i = 1; i <= 5; i++) {
        fprintf(f, "%010ld 00000 n \n", offs[i]);
    }
    fprintf(f,
            "trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n%ld\n%%%%EOF\n",
            xref_pos);

    fclose(f);
    return 0;
}
