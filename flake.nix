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
            leptonica
            tesseract
            zstd
          ];

          PDFIUM_LIB_DIR = "${pkgs.pdfium}/lib";
          PDFIUM_INCLUDE_DIR = "${pkgs.pdfium.dev}/include/public";
          TESSDATA_PREFIX = "${tesseract}/share/tessdata";
          COVALENCE_FONT_DIR = "${pkgs.dejavu_fonts.minimal}/share/fonts/truetype";

          # Integration tests depend on .scratch/covalence/bench/worksheet.pdf which is excluded
          # from the clean package source; run unit tests during Nix build.
          cargoTestFlags = [ "--lib" ];

          postInstall = ''
            wrapProgram $out/bin/covalence \
              --set-default TESSDATA_PREFIX "${tesseract}/share/tessdata" \
              --set-default COVALENCE_FONT_DIR "${pkgs.dejavu_fonts.minimal}/share/fonts/truetype" \
              --prefix LD_LIBRARY_PATH : "${pkgs.lib.makeLibraryPath [
                pkgs.wayland
                pkgs.libxkbcommon
                pkgs.pdfium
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
          tesseractMinimal
          leptonica
          zstd
        ];

        PDFIUM_LIB_DIR = "${pkgs.pdfium}/lib";
        PDFIUM_INCLUDE_DIR = "${pkgs.pdfium.dev}/include/public";
        TESSDATA_PREFIX = "${tesseractMinimal}/share/tessdata";
        COVALENCE_FONT_DIR = "${pkgs.dejavu_fonts.minimal}/share/fonts/truetype";

        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
          pkgs.wayland
          pkgs.libxkbcommon
          pkgs.pdfium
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
