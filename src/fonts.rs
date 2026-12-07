//! A fallback font for Japanese, Chinese and Korean titles.
//!
//! egui's built-in fonts have no CJK characters, so a title like "うっせぇわ"
//! drew as empty boxes. Like Spotifast, Yumu borrows a font the system already
//! has rather than shipping one: nothing added to the download, no font
//! licence to carry. If none is installed, text looks as it did before.

use std::path::{Path, PathBuf};

use eframe::egui;

const NAME: &str = "cjk-fallback";

/// Installed fonts that cover Japanese kana and kanji (and most Chinese and
/// Korean), best first. A `.ttc` holds several faces; the number picks one.
fn candidates() -> Vec<(PathBuf, u32)> {
    let mut found = Vec::new();
    if cfg!(target_os = "macos") {
        found.push(("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc".into(), 0));
        found.push(("/System/Library/Fonts/Hiragino Sans GB.ttc".into(), 0));
    } else if cfg!(target_os = "windows") {
        let windows = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
        let fonts = Path::new(&windows).join("Fonts");
        for file in ["YuGothR.ttc", "meiryo.ttc", "msgothic.ttc", "msyh.ttc"] {
            found.push((fonts.join(file), 0));
        }
    } else {
        // Noto Sans CJK's first face is the Japanese one. The folders are
        // Debian and Ubuntu's, Arch's, then Fedora's.
        for dir in [
            "/usr/share/fonts/opentype/noto",
            "/usr/share/fonts/noto-cjk",
            "/usr/share/fonts/google-noto-cjk",
        ] {
            found.push((Path::new(dir).join("NotoSansCJK-Regular.ttc"), 0));
        }
        found.push((
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf".into(),
            0,
        ));
    }
    found
}

/// The first candidate that can be read.
fn read_first(candidates: &[(PathBuf, u32)]) -> Option<egui::FontData> {
    candidates.iter().find_map(|(path, index)| {
        let bytes = std::fs::read(path).ok()?;
        let mut font = egui::FontData::from_owned(bytes);
        font.index = *index;
        Some(font)
    })
}

/// Reads the fallback font on a thread of its own, because it is several
/// megabytes of disk, and adds it behind the built-in fonts when it is in.
pub fn install_fallback(ctx: &egui::Context) {
    let ctx = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("yumu-fonts".into())
        .spawn(move || {
            let Some(font) = read_first(&candidates()) else {
                return;
            };
            ctx.add_font(egui::epaint::text::FontInsert::new(
                NAME,
                font,
                [egui::FontFamily::Proportional, egui::FontFamily::Monospace]
                    .into_iter()
                    .map(|family| egui::epaint::text::InsertFontFamily {
                        family,
                        priority: egui::epaint::text::FontPriority::Lowest,
                    })
                    .collect(),
            ));
            ctx.request_repaint();
        });
    // Without the thread, text simply stays as it was.
    drop(spawned);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_readable_candidate_wins() {
        let dir = std::env::temp_dir().join(format!("yumu-fonts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let second = dir.join("second.ttc");
        std::fs::write(&second, b"font bytes").unwrap();
        let font = read_first(&[(dir.join("missing.ttc"), 0), (second, 2)])
            .expect("the second file exists");
        assert_eq!(&*font.font, b"font bytes");
        assert_eq!(font.index, 2);
        assert!(read_first(&[(dir.join("missing.ttc"), 0)]).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn every_platform_has_somewhere_to_look() {
        assert!(!candidates().is_empty());
    }
}
