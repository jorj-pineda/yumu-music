//! A fallback font for Japanese titles.
//!
//! egui's built-in fonts have no Japanese characters, so a title like
//! "うっせぇわ" drew as empty boxes. Like Spotifast, Yumu borrows a font the
//! system already has rather than shipping one: nothing added to the download,
//! no font licence to carry. If none is installed, text looks as it did
//! before.
//!
//! One font only, because egui keeps the whole file in memory (Hiragino adds
//! about 15 MB). Its kanji cover much of Chinese too, and Linux's Noto Sans
//! CJK covers Korean as well, but on macOS and Windows Korean and
//! Simplified-only Chinese characters still draw as boxes. Covering them is a
//! follow-up that loads those fonts only when such text appears.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui;

const NAME: &str = "cjk-fallback";

/// How far to lower Hiragino, as a share of the text size. egui lines each
/// font up by its own ascent, and Hiragino's taller one left Japanese sitting
/// above the Latin text beside it; this puts it on Inter's baseline. Measured
/// by screenshot on macOS only: the other fonts are left where they fall,
/// since the same drop pushes Noto Sans CJK out of the bottom of the search
/// field.
const HIRAGINO_DROP: f32 = 0.2;

/// The font family page titles and headings use, once [`install`] has run.
const SEMIBOLD: &str = "semibold";

/// Inter for text, as in Spotifast: Regular for reading and SemiBold for
/// headings. Both are built into the binary (about 830 KB together), so this
/// reads nothing from disk. Inter is under the SIL Open Font License; see
/// assets/fonts/Inter-LICENSE.txt.
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions());
    ctx.data_mut(|data| data.insert_temp(installed_id(), true));
}

fn definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    for (name, bytes) in [
        (
            "inter",
            &include_bytes!("../assets/fonts/Inter-Regular.ttf")[..],
        ),
        (
            "inter-semibold",
            &include_bytes!("../assets/fonts/Inter-SemiBold.ttf")[..],
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), Arc::new(egui::FontData::from_static(bytes)));
    }
    let proportional = fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default();
    proportional.insert(0, "inter".into());
    // egui's own fonts stay behind Inter for the symbols and emoji it lacks.
    let mut semibold = vec!["inter-semibold".to_string()];
    semibold.extend(proportional.iter().skip(1).cloned());
    fonts
        .families
        .insert(egui::FontFamily::Name(SEMIBOLD.into()), semibold);
    fonts
}

fn installed_id() -> egui::Id {
    egui::Id::new("yumu-inter-installed")
}

/// The family for headings: SemiBold Inter once [`install`] has run, else the
/// ordinary family (as in tests, where asking egui for a family it was never
/// given would panic).
pub fn heading_family(ctx: &egui::Context) -> egui::FontFamily {
    if ctx.data(|data| data.get_temp::<bool>(installed_id()).unwrap_or(false)) {
        egui::FontFamily::Name(SEMIBOLD.into())
    } else {
        egui::FontFamily::Proportional
    }
}

/// An installed font that covers Japanese kana and kanji.
struct Candidate {
    path: PathBuf,
    /// A `.ttc` holds several faces; this picks one.
    index: u32,
    /// How far to lower it, as a share of the text size.
    drop: f32,
}

impl Candidate {
    fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            index: 0,
            drop: 0.0,
        }
    }
}

/// Installed fonts that cover Japanese, best first.
fn candidates() -> Vec<Candidate> {
    let mut found = Vec::new();
    if cfg!(target_os = "macos") {
        found.push(Candidate {
            drop: HIRAGINO_DROP,
            ..Candidate::new("/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc")
        });
        found.push(Candidate::new("/System/Library/Fonts/Hiragino Sans GB.ttc"));
    } else if cfg!(target_os = "windows") {
        let windows = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
        let fonts = Path::new(&windows).join("Fonts");
        for file in ["YuGothR.ttc", "meiryo.ttc", "msgothic.ttc"] {
            found.push(Candidate::new(fonts.join(file)));
        }
    } else {
        // Noto Sans CJK's first face is the Japanese one. The folders are
        // Debian and Ubuntu's, Arch's, then Fedora's (current, then older).
        for dir in [
            "/usr/share/fonts/opentype/noto",
            "/usr/share/fonts/noto-cjk",
            "/usr/share/fonts/google-noto-sans-cjk-fonts",
            "/usr/share/fonts/google-noto-cjk",
        ] {
            found.push(Candidate::new(
                Path::new(dir).join("NotoSansCJK-Regular.ttc"),
            ));
        }
        // Fedora's default install has only the variable-weight build, whose
        // collection keeps the same order: Japanese first.
        found.push(Candidate::new(
            "/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJK-VF.ttc",
        ));
        found.push(Candidate::new(
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        ));
    }
    found
}

/// The first candidate that can be read.
fn read_first(candidates: &[Candidate]) -> Option<egui::FontData> {
    candidates.iter().find_map(|candidate| {
        let bytes = std::fs::read(&candidate.path).ok()?;
        let mut font = egui::FontData::from_owned(bytes);
        font.index = candidate.index;
        font.tweak.y_offset_factor = candidate.drop;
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
                [
                    egui::FontFamily::Proportional,
                    egui::FontFamily::Monospace,
                    heading_family(&ctx),
                ]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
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
    fn headings_use_semibold_inter_once_installed() {
        let ctx = egui::Context::default();
        assert_eq!(heading_family(&ctx), egui::FontFamily::Proportional);
        install(&ctx);
        crate::theme::apply(&ctx, &crate::theme::Palette::dark());
        let heading = ctx.global_style().text_styles[&egui::TextStyle::Heading].clone();
        assert_eq!(heading.family, egui::FontFamily::Name(SEMIBOLD.into()));
        // Inter comes first, so it draws every Latin letter.
        let fonts = definitions();
        assert_eq!(fonts.families[&heading.family][0], "inter-semibold");
        assert_eq!(fonts.families[&egui::FontFamily::Proportional][0], "inter");
        // Drawing a heading in the family must not panic: egui knows it.
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.heading("Liked Music");
        });
        output.textures_delta.clear();
    }

    #[test]
    fn the_first_readable_candidate_wins() {
        let dir = std::env::temp_dir().join(format!("yumu-fonts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let second = dir.join("second.ttc");
        std::fs::write(&second, b"font bytes").unwrap();
        let font = read_first(&[
            Candidate::new(dir.join("missing.ttc")),
            Candidate {
                index: 2,
                drop: 0.1,
                ..Candidate::new(second)
            },
        ])
        .expect("the second file exists");
        assert_eq!(&*font.font, b"font bytes");
        assert_eq!(font.index, 2);
        assert_eq!(font.tweak.y_offset_factor, 0.1);
        assert!(read_first(&[Candidate::new(dir.join("missing.ttc"))]).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
