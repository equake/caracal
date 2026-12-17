//! Links the system libraries the static FFmpeg needs (see scripts/build-ffmpeg.sh).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    match std::env::var("CARGO_CFG_TARGET_OS").unwrap().as_str() {
        "linux" => {
            let sysroot = format!("{root}/../../.deps/sysroot/usr/lib/x86_64-linux-gnu");
            if std::path::Path::new(&sysroot).exists() {
                println!("cargo:rustc-link-search=native={sysroot}");
            }
            for lib in ["va", "va-drm", "drm"] {
                println!("cargo:rustc-link-lib=dylib={lib}");
            }
        }
        "android" => {
            for lib in ["mediandk", "android"] {
                println!("cargo:rustc-link-lib=dylib={lib}");
            }
        }
        "windows" => {
            for lib in ["bcrypt", "ole32", "user32"] {
                println!("cargo:rustc-link-lib=dylib={lib}");
            }
        }
        "macos" | "ios" => {
            for f in ["VideoToolbox", "CoreMedia", "CoreVideo", "CoreFoundation"] {
                println!("cargo:rustc-link-lib=framework={f}");
            }
        }
        _ => {}
    }
}
