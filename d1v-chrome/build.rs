//! Lists the extension's files, so that the binary carries what `extension/` holds.

use std::{env, fs, path::Path};

fn main() {
    let root = Path::new(&env::var("CARGO_MANIFEST_DIR").expect("set by cargo")).join("extension");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=extension");
    let mut files = Vec::new();
    collect(&root, &root, &mut files);
    files.sort();
    let mut code = String::from("&[\n");
    for (name, path) in files {
        code.push_str(&format!("    ({name:?}, include_bytes!({path:?})),\n"));
    }
    code.push_str("]\n");
    let out = env::var("OUT_DIR").expect("set by cargo");
    fs::write(Path::new(&out).join("extension_files.rs"), code).expect("OUT_DIR is writable");
}

/// (name relative to `root` with `/`, full path) of every file that is not hidden.
fn collect(root: &Path, dir: &Path, files: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).expect("the extension is in the crate") {
        let path = entry.expect("readable").path();
        let hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        if hidden {
            continue;
        }
        if path.is_dir() {
            collect(root, &path, files);
            continue;
        }
        let name: Vec<_> = path
            .strip_prefix(root)
            .expect("under root")
            .iter()
            .map(|part| part.to_string_lossy())
            .collect();
        files.push((name.join("/"), path.to_string_lossy().into_owned()));
    }
}
