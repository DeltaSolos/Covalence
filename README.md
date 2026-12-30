# covalence

a minimal-dependency native wayland pdf editor written in rust with thin c bridges for pdfium, onnx runtime, leptonica, and tesseract.

## features

- fast multi-tier rendering and low memory usage
- pen, highlighter, eraser, shapes, and wacom stylus support
- vim-style keybindings alongside casual mode with tool rail and inspector
- local ocr and offline neural handwriting-to-text/math conversion
- direct math calculation and handwritten math rendering
- markdown dynamic note pages between or after pdf pages
- wysiwyg pdf export with zstd sidecar persistence
- local unix socket ipc and mcp server support

## build

run inside the nix devshell:

```bash
nix develop path:. --command cargo test
nix develop path:. --command cargo build --release
```

or build the nix package directly:

```bash
nix build path:. --no-link
```

## license

mit
