//! Compiles SQLite from sources of the better-sqlite3 package with the same options, so that both implementations
//! have the same version and features.

use std::path::{Path, PathBuf};

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let candidates = ["node_modules", "plugins/dbgate-plugin-sqlite/node_modules"]
        .map(|x| root.join(x).join("better-sqlite3/deps"));
    let Some(deps) = candidates.iter().find(|x| x.is_dir()) else {
        panic!("Package better-sqlite3 not found, run yarn in the root directory first");
    };
    let source: PathBuf = deps.join("sqlite3/sqlite3.c");
    let options = deps.join("defines.gypi");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", source.display());
    println!("cargo:rerun-if-changed={}", options.display());

    let mut build = cc::Build::new();
    build.file(source).warnings(false).define("NDEBUG", None);
    let options = std::fs::read_to_string(options).expect("options of better-sqlite3");
    let defines: Vec<&str> = options
        .lines()
        .filter_map(|x| x.trim().strip_prefix('\'')?.strip_suffix("',"))
        .collect();
    assert!(
        defines.contains(&"SQLITE_ENABLE_COLUMN_METADATA"),
        "unknown format of defines.gypi"
    );
    for define in defines {
        match define.split_once('=') {
            Some((name, value)) => build.define(name, value),
            None => build.define(define, None),
        };
    }
    build.compile("sqlite3");
}
