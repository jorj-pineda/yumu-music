//! Global keyboard and mouse navigation shortcuts for the app window.
//!
//! Consumes matched events before views draw and emits [`Action`]s; never
//! mutates application state directly.
//
// Adapted from Spotifast (MIT), src/ui/keys.rs: guarding plain/Alt shortcuts
// with `ctx.text_edit_focused()`, handling `Cmd/Ctrl+W`/`Q`, mouse back/forward
// buttons, and preventing shifted variants from matching unshifted shortcuts.

use eframe::egui::{self, Event, Key, Modifiers, PointerButton};

use super::{Action, Page};

/// Inspect key and mouse navigation events for this frame in event order,
/// consume matched shortcuts, and push the resulting [`Action`]s.
pub fn handle(ctx: &egui::Context, actions: &mut Vec<Action>) {
    // egui's default quit shortcut uses `matches_logically`, which ignores an
    // extra Shift and turns Cmd/Ctrl+Shift+Q into Close. Disable it so our
    // exact-modifier handler below owns Cmd/Ctrl+Q.
    if ctx.options(|options| !options.quit_shortcuts.is_empty()) {
        ctx.options_mut(|options| options.quit_shortcuts.clear());
    }

    let mut editing_text = ctx.text_edit_focused();
    let mut drop_slash_text = 0usize;
    ctx.input_mut(|input| {
        input.events.retain(|event| match event {
            Event::Text(text) if drop_slash_text > 0 && text == "/" => {
                drop_slash_text -= 1;
                false
            }
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                if let Some(action) = match_key(*key, *modifiers, editing_text) {
                    if *key == Key::Slash && matches_exact(*modifiers, Modifiers::NONE) {
                        drop_slash_text += 1;
                    }
                    match &action {
                        Action::Open(Page::Search) => editing_text = true,
                        Action::Open(Page::Home | Page::Library) => editing_text = false,
                        _ => {}
                    }
                    actions.push(action);
                    false
                } else {
                    true
                }
            }
            Event::PointerButton {
                button: PointerButton::Extra1,
                pressed: true,
                ..
            } => {
                actions.push(Action::GoBack);
                false
            }
            Event::PointerButton {
                button: PointerButton::Extra2,
                pressed: true,
                ..
            } => {
                actions.push(Action::GoForward);
                false
            }
            _ => true,
        });
    });
}

fn match_key(key: Key, modifiers: Modifiers, editing_text: bool) -> Option<Action> {
    if matches_exact(modifiers, Modifiers::COMMAND) {
        return match key {
            Key::F | Key::K | Key::Num2 => Some(Action::Open(Page::Search)),
            Key::Num1 => Some(Action::Open(Page::Home)),
            Key::Num3 => Some(Action::Open(Page::Library)),
            Key::OpenBracket => Some(Action::GoBack),
            Key::CloseBracket => Some(Action::GoForward),
            Key::Q | Key::W => Some(Action::CloseWindow),
            _ => None,
        };
    }

    // Plain and Alt-modified keys belong to text editing while a field has
    // focus (typing `/`, or moving the caret by word with Alt+Arrow).
    if editing_text {
        return None;
    }

    if matches_exact(modifiers, Modifiers::NONE) && key == Key::Slash {
        return Some(Action::Open(Page::Search));
    }
    if matches_exact(modifiers, Modifiers::ALT) {
        return match key {
            Key::ArrowLeft => Some(Action::GoBack),
            Key::ArrowRight => Some(Action::GoForward),
            _ => None,
        };
    }
    None
}

/// Exact modifier match that also rejects macOS `Cmd+Ctrl+<key>` (such as
/// `Cmd+Ctrl+F` for native fullscreen) when matching `Modifiers::COMMAND`.
fn matches_exact(modifiers: Modifiers, pattern: Modifiers) -> bool {
    modifiers.matches_exact(pattern) && !(modifiers.mac_cmd && modifiers.ctrl && !pattern.ctrl)
}
