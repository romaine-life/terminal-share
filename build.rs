//! Lists web/static's files for the binary to carry (src/web.rs): the pages, their font and,
//! once build.mjs has run (the image's npm stage), the engine in vendor/.

use std::fmt::Write as _;
use std::path::Path;

fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            walk(root, &path, out);
        } else {
            let rel = path.strip_prefix(root).unwrap();
            let key = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((key, path.to_string_lossy().into_owned()));
        }
    }
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("web")
        .join("static");
    println!("cargo:rerun-if-changed={}", root.display());
    let mut files = Vec::new();
    walk(&root, &root, &mut files);
    let mut src = String::from(
        "/// The page's files: each one's path under web/static, and its bytes.\npub static STATIC_FILES: &[(&str, &[u8])] = &[\n",
    );
    for (key, path) in &files {
        println!("cargo:rerun-if-changed={path}");
        writeln!(src, "    ({key:?}, include_bytes!({path:?})),").unwrap();
    }
    src.push_str("];\n");
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("static_files.rs");
    std::fs::write(out, src).unwrap();
}
