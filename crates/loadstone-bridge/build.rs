use std::path::{Path, PathBuf};

fn main() {
    // Generates the C++ side of the bridge and compiles it into this
    // staticlib. Headers are exported to <target-dir>/cxxbridge/, which the
    // app's CMakeLists adds to its include path.
    //
    // The extra include path makes `include!("loadstone-bridge/include/...")`
    // resolve (it points at the crates/ directory containing this crate).
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate has a parent directory")
        .to_path_buf();
    cxx_build::bridge("src/lib.rs")
        .std("c++17")
        .include(crates_dir)
        .compile("loadstone-bridge");
    export_headers();
    println!("cargo:rerun-if-changed=src/lib.rs");
    println!("cargo:rerun-if-changed=include/ui_callbacks.h");
}

/// Put real copies of the generated headers in <target-dir>/cxxbridge/.
///
/// cxx-build fills that directory with relative symlinks into OUT_DIR, as a
/// convenience it doesn't promise. On Windows, newer Cargo hands build
/// scripts an OUT_DIR that mixes separators (`build\loadstone-bridge/<hash>\out`),
/// the symlink is written with that `/` in its target, and Windows can't
/// resolve it, so the app's `#include "loadstone-bridge/src/lib.rs.h"` fails.
/// Copies don't depend on symlinks at all.
fn export_headers() {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let Some(target_dir) = target_dir(&out_dir) else {
        println!("cargo:warning=target directory not found; headers stay where cxx-build put them");
        return;
    };
    let include = out_dir.join("cxxbridge").join("include");
    let shared = target_dir.join("cxxbridge");
    for rel in ["loadstone-bridge/src/lib.rs.h", "rust/cxx.h"] {
        let (from, to) = (include.join(rel), shared.join(rel));
        // A symlink (possibly dangling) is removed, not written through.
        let _ = std::fs::remove_file(&to);
        std::fs::create_dir_all(to.parent().expect("header has a parent"))
            .unwrap_or_else(|e| panic!("creating {}: {e}", to.display()));
        std::fs::copy(&from, &to)
            .unwrap_or_else(|e| panic!("copying {} to {}: {e}", from.display(), to.display()));
    }
}

/// The directory cxx-build treats as the target dir: CARGO_TARGET_DIR when
/// absolute, else the nearest ancestor of OUT_DIR Cargo marked as one
/// (`target/` for a host build, `target/<triple>/` for a --target build).
fn target_dir(out_dir: &Path) -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from) {
        if dir.is_absolute() {
            return Some(dir);
        }
    }
    out_dir
        .ancestors()
        .find(|d| d.join(".rustc_info.json").exists() || d.join("CACHEDIR.TAG").exists())
        .map(Path::to_path_buf)
}
