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
pub fn handle(
    ctx: &egui::Context,
    page: &Page,
    back: &[Page],
    forward: &[Page],
    actions: &mut Vec<Action>,
) {
    // egui's default quit shortcut uses `matches_logically`, which ignores an
    // extra Shift and turns Cmd/Ctrl+Shift+Q into Close. Disable it so our
    // exact-modifier handler below owns Cmd/Ctrl+Q.
    if ctx.options(|options| !options.quit_shortcuts.is_empty()) {
        ctx.options_mut(|options| options.quit_shortcuts.clear());
    }

    let mut editing_text = ctx.text_edit_focused();
    let mut focus_changed = false;
    let mut drop_slash_text = 0usize;
    let mut nav = NavShadow::new(page, back, forward);
    ctx.input_mut(|input| {
        let mut retained = Vec::with_capacity(input.events.len());
        for event in std::mem::take(&mut input.events) {
            match &event {
                Event::Text(text) if drop_slash_text > 0 && text == "/" => {
                    drop_slash_text -= 1;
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
                        apply_to_shadow(&action, &mut nav, &mut editing_text, &mut focus_changed);
                        actions.push(action);
                    } else {
                        retained.push((event, editing_text));
                    }
                }
                Event::PointerButton {
                    button: PointerButton::Extra1,
                    pressed: true,
                    ..
                } => {
                    let action = Action::GoBack;
                    apply_to_shadow(&action, &mut nav, &mut editing_text, &mut focus_changed);
                    actions.push(action);
                }
                Event::PointerButton {
                    button: PointerButton::Extra2,
                    pressed: true,
                    ..
                } => {
                    let action = Action::GoForward;
                    apply_to_shadow(&action, &mut nav, &mut editing_text, &mut focus_changed);
                    actions.push(action);
                }
                _ => retained.push((event, editing_text)),
            }
        }
        // When shortcuts changed text focus and this frame ends on Search, drop
        // keyboard/text events that arrived while no text field had focus so
        // keys pressed on another page never leak into Search, while keeping
        // events typed earlier while Search still had focus.
        let drop_unfocused_text = focus_changed && *nav.current_page() == Page::Search;
        input.events = retained
            .into_iter()
            .filter_map(|(event, had_text_focus)| {
                if drop_unfocused_text && !had_text_focus && is_text_input_event(&event) {
                    None
                } else {
                    Some(event)
                }
            })
            .collect();
    });
}

fn apply_to_shadow(
    action: &Action,
    nav: &mut NavShadow<'_>,
    editing_text: &mut bool,
    focus_changed: &mut bool,
) {
    match action {
        Action::Open(target) => {
            nav.open(target.clone());
            let next_editing = *target == Page::Search;
            if next_editing != *editing_text {
                *focus_changed = true;
            }
            *editing_text = next_editing;
        }
        Action::GoBack if nav.go_back() => {
            if *editing_text {
                *focus_changed = true;
            }
            *editing_text = false;
        }
        Action::GoForward if nav.go_forward() => {
            if *editing_text {
                *focus_changed = true;
            }
            *editing_text = false;
        }
        _ => {}
    }
}

fn is_text_input_event(event: &Event) -> bool {
    matches!(
        event,
        Event::Key { .. }
            | Event::Text(_)
            | Event::Paste(_)
            | Event::Ime(_)
            | Event::Copy
            | Event::Cut
    )
}

/// Read-only shadow of the navigation stack, lazily cloned only when a
/// navigation shortcut fires in the current frame, so same-frame sequences like
/// `Cmd+[` followed by `/` see accurate history and focus state.
struct NavShadow<'a> {
    current: &'a Page,
    back: &'a [Page],
    forward: &'a [Page],
    sim: Option<(Page, Vec<Page>, Vec<Page>)>,
}

impl<'a> NavShadow<'a> {
    fn new(current: &'a Page, back: &'a [Page], forward: &'a [Page]) -> Self {
        Self {
            current,
            back,
            forward,
            sim: None,
        }
    }

    fn current_page(&self) -> &Page {
        self.sim.as_ref().map_or(self.current, |(page, _, _)| page)
    }

    fn ensure_sim(&mut self) -> &mut (Page, Vec<Page>, Vec<Page>) {
        self.sim.get_or_insert_with(|| {
            (
                self.current.clone(),
                self.back.to_vec(),
                self.forward.to_vec(),
            )
        })
    }

    fn open(&mut self, next: Page) {
        let (current, back, forward) = self.ensure_sim();
        if current.same_destination(&next) {
            return;
        }
        let previous = std::mem::replace(current, next);
        back.push(previous);
        forward.clear();
    }

    fn go_back(&mut self) -> bool {
        let (current, back, forward) = self.ensure_sim();
        if let Some(prev) = back.pop() {
            let old = std::mem::replace(current, prev);
            forward.push(old);
            true
        } else {
            false
        }
    }

    fn go_forward(&mut self) -> bool {
        let (current, back, forward) = self.ensure_sim();
        if let Some(next) = forward.pop() {
            let old = std::mem::replace(current, next);
            back.push(old);
            true
        } else {
            false
        }
    }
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
