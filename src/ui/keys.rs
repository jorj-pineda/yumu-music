//! Global keyboard shortcuts for the app window.
//!
//! Consumes matched key events before views draw and emits [`Action`]s; never
//! mutates application state directly.
//
// Adapted from Spotifast (MIT), src/ui/keys.rs: guarding plain/Alt shortcuts
// with `ctx.text_edit_focused()`, handling `Cmd/Ctrl+W`/`Q`, and preventing
// shifted variants from matching unshifted shortcuts.

use eframe::egui::{self, Event, Key, Modifiers};

use super::{Action, Page};

/// Inspect key and mouse navigation events for this frame, consume matched
/// shortcuts, and push the resulting [`Action`]s.
pub fn handle(ctx: &egui::Context, actions: &mut Vec<Action>) {
    // egui's default quit shortcut uses `matches_logically`, which ignores an
    // extra Shift and turns Cmd/Ctrl+Shift+Q into Close. Disable it so our
    // exact-modifier handler below owns Cmd/Ctrl+Q.
    if ctx.options(|options| !options.quit_shortcuts.is_empty()) {
        ctx.options_mut(|options| options.quit_shortcuts.clear());
    }

    let editing_text = ctx.text_edit_focused();
    ctx.input_mut(|input| {
        if consume_exact(input, Modifiers::COMMAND, Key::F)
            || consume_exact(input, Modifiers::COMMAND, Key::K)
        {
            actions.push(Action::Open(Page::Search));
        }
        if consume_exact(input, Modifiers::COMMAND, Key::Num1) {
            actions.push(Action::Open(Page::Home));
        }
        if consume_exact(input, Modifiers::COMMAND, Key::Num2) {
            actions.push(Action::Open(Page::Search));
        }
        if consume_exact(input, Modifiers::COMMAND, Key::Num3) {
            actions.push(Action::Open(Page::Library));
        }
        if consume_exact(input, Modifiers::COMMAND, Key::OpenBracket) {
            actions.push(Action::GoBack);
        }
        if consume_exact(input, Modifiers::COMMAND, Key::CloseBracket) {
            actions.push(Action::GoForward);
        }
        if consume_exact(input, Modifiers::COMMAND, Key::Q)
            || consume_exact(input, Modifiers::COMMAND, Key::W)
        {
            actions.push(Action::CloseWindow);
        }

        // Plain and Alt-modified keys belong to text editing while a field has
        // focus (typing `/`, or moving the caret by word with Alt+Arrow).
        if !editing_text {
            if consume_exact(input, Modifiers::NONE, Key::Slash) {
                input
                    .events
                    .retain(|event| !matches!(event, Event::Text(text) if text == "/"));
                actions.push(Action::Open(Page::Search));
            }
            if consume_exact(input, Modifiers::ALT, Key::ArrowLeft) {
                actions.push(Action::GoBack);
            }
            if consume_exact(input, Modifiers::ALT, Key::ArrowRight) {
                actions.push(Action::GoForward);
            }
        }
    });

    // Map mouse back and forward buttons to navigation.
    let (back, forward) = ctx.input(|input| {
        (
            input.pointer.button_pressed(egui::PointerButton::Extra1),
            input.pointer.button_pressed(egui::PointerButton::Extra2),
        )
    });
    if back {
        actions.push(Action::GoBack);
    }
    if forward {
        actions.push(Action::GoForward);
    }
}

/// Consume matching key-press events only when their modifiers match `pattern`
/// exactly (so `Cmd+Shift+Q` never triggers `Cmd+Q`, `Cmd+Ctrl+F` never
/// triggers `Cmd+F` on macOS, and `Shift+/` never triggers `/`).
fn consume_exact(input: &mut egui::InputState, pattern: Modifiers, target: Key) -> bool {
    let mut matched = false;
    input.events.retain(|event| match event {
        Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } if *key == target
            && modifiers.matches_exact(pattern)
            && !(modifiers.mac_cmd && modifiers.ctrl && !pattern.ctrl) =>
        {
            matched = true;
            false
        }
        _ => true,
    });
    matched
}
