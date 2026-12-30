{
  description = "Covalence — minimal-dependency native Wayland PDF editor (Rust + PDFium + Leptonica/Tesseract)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; };

      # Minimal Tesseract closure: only English by default (overrideable via package/HM module)
      tesseractMinimal = pkgs.tesseract.override {
        enableLanguages = [ "eng" ];
      };

      # Offline neural handwriting recognition models (19.7 MB total: PP-OCRv5 mobile det + en/latin rec)
      htrModels = pkgs.runCommand "covalence-htr-models" { } ''
        mkdir -p $out
        ln -s ${pkgs.fetchurl {
          url = "https://huggingface.co/PaddlePaddle/PP-OCRv5_mobile_det_onnx/resolve/main/inference.onnx";
          hash = "sha256-pDGYVlnckhl0F3qVrc+7kP2eUZiaXgTXDQt19Ze25h0=";
        }} $out/det_v5.onnx
        ln -s ${pkgs.fetchurl {
          url = "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/languages/english/rec.onnx";
          hash = "sha256-ThbesixNpkaL3KU5ss08hoeCVTi2cQkXfEfTWauZTNc=";
        }} $out/en_rec_v5.onnx
        ln -s ${pkgs.fetchurl {
          url = "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/languages/english/dict.txt";
          hash = "sha256-4CWmbTHzJ7oMIy4D9AeujRBeHnCefMs/QIqneMJOcNY=";
        }} $out/en_dict.txt
        ln -s ${pkgs.fetchurl {
          url = "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/languages/latin/rec.onnx";
          hash = "sha256-YU/8LW05AtNg+tfxsN1FXuReh3Bp0UxOUamdxO8URAk=";
        }} $out/latin_rec_v5.onnx
        ln -s ${pkgs.fetchurl {
          url = "https://huggingface.co/monkt/paddleocr-onnx/resolve/main/languages/latin/dict.txt";
          hash = "sha256-PAqKebYSZTwl92UnFxT3EoHk6VWWLBU+Jyt7jB0rE/8=";
        }} $out/latin_dict.txt
        ln -s ${pkgs.fetchurl {
          url = "https://huggingface.co/PaddlePaddle/PP-OCRv5_server_rec_onnx/resolve/main/inference.onnx";
          hash = "sha256-2dwzPJx7BCxt/7jjPXK29lycHUY9CjwveBdP6lXpR1I=";
        }} $out/server_rec_v5.onnx
        ln -s ${pkgs.fetchurl {
          url = "https://huggingface.co/PaddlePaddle/PP-OCRv5_server_rec_onnx/resolve/main/inference.yml";
          hash = "sha256-LHGdugRMTiIorvj/kvX1dTlNddJMFt4JajO3z9kC9m0=";
        }} $out/server_dict.yml
      '';

      hunspellDirs = "${pkgs.hunspellDicts.en_US}/share/hunspell:${pkgs.hunspellDicts.de_DE}/share/hunspell";

      # Lightweight bundled handwritten font (Excalifont ~120 KiB: Latin, Greek, math accents)
      # for Apple-Notes-style handwritten math calculation answers!
      handwrittenFonts = pkgs.runCommand "covalence-handwritten-fonts" { } ''
        mkdir -p $out
        for f in ${pkgs.excalifont}/share/fonts/ttf/*.ttf; do
          ln -s "$f" "$out/$(basename "$f")"
        done
      '';

      mkCovalence = { tesseract ? tesseractMinimal }:
        pkgs.rustPlatform.buildRustPackage {
          pname = "covalence";
          version = "0.1.0";

          src = pkgs.lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let base = baseNameOf (toString path);
              in base != ".scratch" && base != "target" && base != ".git" && base != ".worktrees" && base != ".agents";
          };

          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = with pkgs; [
            pkg-config
            makeWrapper
          ];

          buildInputs = with pkgs; [
            wayland
            wayland-protocols
            libxkbcommon
            pdfium
            onnxruntime
            leptonica
            tesseract
            zstd
          ];

          PDFIUM_LIB_DIR = "${pkgs.pdfium}/lib";
          PDFIUM_INCLUDE_DIR = "${pkgs.pdfium.dev}/include/public";
          ONNXRUNTIME_LIB_DIR = "${pkgs.onnxruntime}/lib";
          ONNXRUNTIME_INCLUDE_DIR = "${pkgs.onnxruntime.dev}/include";
          TESSDATA_PREFIX = "${tesseract}/share/tessdata";
          COVALENCE_FONT_DIR = "${pkgs.dejavu_fonts.minimal}/share/fonts/truetype";
          COVALENCE_HANDWRITTEN_FONT_DIR = "${handwrittenFonts}";
          COVALENCE_HTR_MODEL_DIR = "${htrModels}";
          COVALENCE_HUNSPELL_DIRS = hunspellDirs;

          # Integration tests depend on .scratch/covalence/bench/worksheet.pdf which is excluded
          # from the clean package source; run unit tests during Nix build.
          cargoTestFlags = [ "--lib" ];

          postInstall = ''
            wrapProgram $out/bin/covalence \
              --set-default TESSDATA_PREFIX "${tesseract}/share/tessdata" \
              --set-default COVALENCE_FONT_DIR "${pkgs.dejavu_fonts.minimal}/share/fonts/truetype" \
              --set-default COVALENCE_HANDWRITTEN_FONT_DIR "${handwrittenFonts}" \
              --set-default COVALENCE_HTR_MODEL_DIR "${htrModels}" \
              --set-default COVALENCE_HUNSPELL_DIRS "${hunspellDirs}" \
              --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath [
                pkgs.wayland
                pkgs.libxkbcommon
                pkgs.pdfium
                pkgs.onnxruntime
                pkgs.leptonica
                pkgs.zstd
                tesseract
              ]}"
          '';

          meta = with pkgs.lib; {
            description = "Minimal-dependency native Wayland PDF editor with local OCR, Vim motions, Wacom stylus support, and local MCP server";
            license = licenses.mit;
            platforms = [ "x86_64-linux" ];
            mainProgram = "covalence";
          };
        };

      covalencePkg = pkgs.lib.makeOverridable mkCovalence { };
    in
    {
      packages.${system} = {
        default = covalencePkg;
        covalence = covalencePkg;
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          rustc
          cargo
          rustfmt
          clippy
          gcc
          pkg-config
          wayland
          wayland-protocols
          libxkbcommon
          pdfium
          onnxruntime
          tesseractMinimal
          leptonica
          zstd
        ];

        PDFIUM_LIB_DIR = "${pkgs.pdfium}/lib";
        PDFIUM_INCLUDE_DIR = "${pkgs.pdfium.dev}/include/public";
        ONNXRUNTIME_LIB_DIR = "${pkgs.onnxruntime}/lib";
        ONNXRUNTIME_INCLUDE_DIR = "${pkgs.onnxruntime.dev}/include";
        TESSDATA_PREFIX = "${tesseractMinimal}/share/tessdata";
        COVALENCE_FONT_DIR = "${pkgs.dejavu_fonts.minimal}/share/fonts/truetype";
        COVALENCE_HANDWRITTEN_FONT_DIR = "${handwrittenFonts}";
        COVALENCE_HTR_MODEL_DIR = "${htrModels}";
        COVALENCE_HUNSPELL_DIRS = hunspellDirs;

        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
          pkgs.wayland
          pkgs.libxkbcommon
          pkgs.pdfium
          pkgs.onnxruntime
          tesseractMinimal
          pkgs.leptonica
          pkgs.zstd
        ];
      };

      homeManagerModules.default = { pkgs, ... }@args: {
        imports = [ ./nix/hm-module.nix ];
        programs.covalence.package = pkgs.lib.mkDefault self.packages.${pkgs.stdenv.hostPlatform.system}.covalence;
      };
    };
}
