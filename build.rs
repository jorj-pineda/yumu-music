//! Rasterizes the Lucide icons in assets/icons/ into 64×64 alpha masks in
//! OUT_DIR, which src/ui/icons.rs builds into the app. Doing it here keeps
//! SVG parsing off the app's UI thread and out of the binary entirely.

use std::path::Path;

/// Pixels per side: sharp up to an 18-point icon on a 3× display.
const SIDE: u32 = 64;

fn main() {
    let icons = Path::new("assets/icons");
    println!("cargo:rerun-if-changed={}", icons.display());
    let out = Path::new(&std::env::var("OUT_DIR").expect("cargo sets OUT_DIR")).join("icons");
    // Start empty, so an icon whose SVG was removed or renamed fails the
    // build at its include_bytes! instead of keeping a stale mask.
    if out.exists() {
        std::fs::remove_dir_all(&out).expect("clear OUT_DIR/icons");
    }
    std::fs::create_dir_all(&out).expect("create OUT_DIR/icons");
    let mut entries: Vec<_> = std::fs::read_dir(icons)
        .expect("assets/icons exists")
        .map(|entry| entry.expect("readable entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "svg"))
        .collect();
    entries.sort();
    for path in entries {
        println!("cargo:rerun-if-changed={}", path.display());
        let data = std::fs::read(&path).expect("readable svg");
        let tree = resvg::usvg::Tree::from_data(&data, &resvg::usvg::Options::default())
            .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let mut pixmap = resvg::tiny_skia::Pixmap::new(SIDE, SIDE).expect("non-zero size");
        let size = tree.size();
        let transform = resvg::tiny_skia::Transform::from_scale(
            SIDE as f32 / size.width(),
            SIDE as f32 / size.height(),
        );
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        // The icons are white, so coverage is all that is kept.
        let alpha: Vec<u8> = pixmap.pixels().iter().map(|p| p.alpha()).collect();
        let name = path.file_stem().expect("file name").to_string_lossy();
        std::fs::write(out.join(format!("{name}.alpha")), alpha).expect("write mask");
    }
}
