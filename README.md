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

## nixos flake

in your `flake.nix`:

```nix
{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    covalence.url = "github:DeltaSolos/Covalence";
  };

  outputs = { self, nixpkgs, covalence, ... }: {
    nixosConfigurations.my-host = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      specialArgs = { inherit covalence; };
      modules = [ ./configuration.nix ];
    };
  };
}
```

in your `configuration.nix`:

```nix
{ pkgs, covalence, ... }: {
  environment.systemPackages = [
    covalence.packages.${pkgs.stdenv.hostPlatform.system}.default
  ];
}
```

## credits

built on top of:

- pdfium, onnx runtime, leptonica, tesseract, zstd, wayland, libxkbcommon
- hunspell (`en_US` and `de_DE` dicts), dejavu fonts, excalifont
- pp-ocrv5 mobile det (`paddlepaddle/pp-ocrv5_mobile_det_onnx`), en/latin rec (`monkt/paddleocr-onnx`), and server rec (`paddlepaddle/pp-ocrv5_server_rec_onnx`)

## ai disclosure

this project was fully made using gemini under my supervision.

## license

mit
