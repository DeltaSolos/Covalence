use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=c_src/pdfium_bridge.c");
    println!("cargo:rerun-if-changed=c_src/ocr_bridge.c");
    println!("cargo:rerun-if-changed=c_src/ort_bridge.c");
    println!("cargo:rerun-if-env-changed=PDFIUM_LIB_DIR");
    println!("cargo:rerun-if-env-changed=PDFIUM_INCLUDE_DIR");
    println!("cargo:rerun-if-env-changed=ONNXRUNTIME_LIB_DIR");
    println!("cargo:rerun-if-env-changed=ONNXRUNTIME_INCLUDE_DIR");

    let pdfium_lib_dir = env::var("PDFIUM_LIB_DIR").expect("PDFIUM_LIB_DIR must be set");
    let pdfium_inc_dir = env::var("PDFIUM_INCLUDE_DIR").expect("PDFIUM_INCLUDE_DIR must be set");
    let ort_lib_dir = env::var("ONNXRUNTIME_LIB_DIR").expect("ONNXRUNTIME_LIB_DIR must be set");
    let ort_inc_dir = env::var("ONNXRUNTIME_INCLUDE_DIR").expect("ONNXRUNTIME_INCLUDE_DIR must be set");

    // Probe include paths without emitting link metadata yet (link libs MUST appear AFTER static C archives!)
    let tess = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("tesseract")
        .expect("tesseract pkg-config not found");
    let lept = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("lept")
        .expect("leptonica (lept) pkg-config not found");

    // Compile PDFium C bridge
    cc::Build::new()
        .file("c_src/pdfium_bridge.c")
        .include(&pdfium_inc_dir)
        .opt_level(2)
        .warnings(true)
        .compile("covalence_pdfium_bridge");

    // Compile Leptonica + Tesseract C bridge
    let mut ocr_build = cc::Build::new();
    ocr_build
        .file("c_src/ocr_bridge.c")
        .opt_level(2)
        .warnings(true);
    for inc in &tess.include_paths {
        ocr_build.include(inc);
    }
    for inc in &lept.include_paths {
        ocr_build.include(inc);
    }
    ocr_build.compile("covalence_ocr_bridge");

    // Compile ONNX Runtime C bridge (dlopen'd lazily on first handwriting conversion -> 0 ms startup & 0 MB idle RAM!)
    let ort_default_so = format!("\"{}/libonnxruntime.so\"", ort_lib_dir);
    cc::Build::new()
        .file("c_src/ort_bridge.c")
        .include(&ort_inc_dir)
        .define("COVALENCE_ORT_DEFAULT_LIB", Some(ort_default_so.as_str()))
        .opt_level(2)
        .warnings(true)
        .compile("covalence_ort_bridge");

    // Emit dynamic link libraries AFTER static bridge archives so GNU ld --as-needed resolves them cleanly
    println!("cargo:rustc-link-search=native={}", pdfium_lib_dir);
    println!("cargo:rustc-link-lib=dylib=pdfium");
    println!("cargo:rustc-link-lib=dylib=dl");

    let _ = pkg_config::Config::new().probe("tesseract");
    let _ = pkg_config::Config::new().probe("lept");

    let pdfium_path = PathBuf::from(&pdfium_lib_dir);
    if pdfium_path.exists() {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", pdfium_lib_dir);
    }
}
