//! Global keyboard and mouse navigation shortcuts for the app window.
//!
//! Consumes matched events before views draw and emits [`Action`]s; never
//! mutates application state directly.
//
// Adapted from Spotifast (MIT), src/ui/keys.rs: guarding plain/Alt shortcuts
// with `ctx.text_edit_focused()`, handling `Cmd/Ctrl+W`/`Q`, mouse back/forward
// buttons, and preventing shifted variants from matching unshifted shortcuts.

use eframe::egui::{self, Event, Id, Key, Modifiers, PointerButton};

use super::{Action, Page};

const KEY_ACTIVATION_ID: &str = "yumu_key_activation";

/// Record that a focused widget handled a keyboard activation (`Enter`/`Space`)
/// during this draw pass.
pub fn mark_key_activation(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(Id::new(KEY_ACTIVATION_ID), true));
}

/// Take and clear whether any focused widget handled a keyboard activation
/// during this draw pass.
pub fn take_key_activation(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| {
        let id = Id::new(KEY_ACTIVATION_ID);
        let handled = data.get_temp::<bool>(id).unwrap_or(false);
        data.remove_temp::<bool>(id);
        handled
    })
}

/// Shortcut actions split around drawing.
///
/// Most shortcut actions run in `pre` before views draw so navigation renders
/// immediately and search shortcuts accept text in the same frame. When text
/// arrives while Search has focus and a later shortcut in the same frame leaves
/// Search, the leaving actions go in `post` so the search field processes the
/// focused text before the destination page takes over.
pub struct KeyActions {
    pub pre: Vec<Action>,
    pub post: Vec<Action>,
}

/// Output of processing events that arrived after a click in the same frame,
/// once the click's own view actions have already been applied.
pub struct AfterClick {
    pub actions: Vec<Action>,
    /// Focused Search key/text events that arrived after the click (such as
    /// Search text after `Cmd+2` or `/` after clicking Search), replayed at the
    /// start of the next frame's Search draw.
    pub pending_search_input: Vec<Event>,
    /// Leaving actions that followed `pending_search_input` in the same frame,
    /// applied right after the next frame's Search draw processes that text.
    pub deferred_after_search: Vec<Action>,
}

/// Disable egui's built-in quit shortcut (`Cmd/Ctrl+Q`), which uses
/// `matches_logically` and turns `Cmd/Ctrl+Shift+Q` into Close.
fn disable_builtin_quit_shortcuts(ctx: &egui::Context) {
    if ctx.options(|options| !options.quit_shortcuts.is_empty()) {
        ctx.options_mut(|options| options.quit_shortcuts.clear());
    }
}

/// Find the index of the last real click in `events` (primary pointer release
/// after a press, or AccessKit `Click`).
fn last_click_index(events: &[Event], primary_was_down: bool) -> Option<usize> {
    let mut primary_down = primary_was_down;
    let mut last_click_idx = None;
    for (idx, event) in events.iter().enumerate() {
        match event {
            Event::PointerButton {
                button: PointerButton::Primary,
                pressed: true,
                ..
            } => {
                primary_down = true;
            }
            Event::PointerButton {
                button: PointerButton::Primary,
                pressed: false,
                ..
            } => {
                if primary_down {
                    last_click_idx = Some(idx);
                    primary_down = false;
                }
            }
            Event::AccessKitActionRequest(request)
                if request.action == egui::accesskit::Action::Click =>
            {
                last_click_idx = Some(idx);
            }
            _ => {}
        }
    }
    last_click_idx
}

/// Returns true if an event is a global shortcut that must be held back until
/// after a preceding click in the same frame has been drawn and applied.
fn is_global_shortcut(event: &Event) -> bool {
    match event {
        Event::PointerButton {
            button: PointerButton::Extra1 | PointerButton::Extra2,
            pressed: true,
            ..
        } => true,
        Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => {
            // Plain Space activates focused non-text widgets (buttons/links)
            // when one has focus, so leave it mirrored rather than splitting it
            // out unconditionally before widgets draw.
            if *key == Key::Space && matches_exact(*modifiers, Modifiers::NONE) {
                return false;
            }
            match_key(*key, *modifiers, false, false).is_some()
                || match_key(*key, *modifiers, true, false).is_some()
        }
        _ => false,
    }
}

/// Result of [`split_after_last_click`]: events to evaluate after the click's
/// view actions are applied, plus how many leading events of `events` were
/// mirrored (left at the tail of `input.events` for focused non-text widgets
/// when Search was not focused before the draw).
pub struct PostClickSplit {
    pub events: Vec<Event>,
    pub mirrored_len: usize,
}

/// If this frame contains a real click (primary pointer release after a press,
/// or AccessKit `Click`), hold back post-click events so the current page draws
/// and handles the click before those later events are evaluated against the
/// post-click state:
/// - When the Search field already has focus, all events after the last click
///   are split off so text typed after clicking away from Search never leaks
///   into the search field.
/// - Otherwise, events from the first post-click global shortcut onward are
///   split off, while earlier non-shortcut events stay at the tail of
///   `input.events` (so focused buttons on any page—including sidebar buttons
///   while on Search—still activate on `Enter`, `Shift+Enter`, or
///   `Backspace, Enter`) and are also mirrored into `events` in case the click
///   itself opens Search (such as `[Click(Search), Cmd+A, Text]`).
pub fn split_after_last_click(
    ctx: &egui::Context,
    search_focused: bool,
    primary_was_down: bool,
) -> PostClickSplit {
    disable_builtin_quit_shortcuts(ctx);
    ctx.input_mut(|input| {
        let Some(idx) = last_click_index(&input.events, primary_was_down) else {
            return PostClickSplit {
                events: Vec::new(),
                mirrored_len: 0,
            };
        };
        let tail_start = idx + 1;
        if tail_start >= input.events.len() {
            return PostClickSplit {
                events: Vec::new(),
                mirrored_len: 0,
            };
        }
        if search_focused {
            return PostClickSplit {
                events: input.events.split_off(tail_start),
                mirrored_len: 0,
            };
        }
        match input.events[tail_start..]
            .iter()
            .position(is_global_shortcut)
        {
            Some(offset) => {
                let mut events = input.events[tail_start..tail_start + offset].to_vec();
                events.extend(input.events.split_off(tail_start + offset));
                PostClickSplit {
                    events,
                    mirrored_len: offset,
                }
            }
            None => {
                let events = input.events[tail_start..].to_vec();
                let mirrored_len = events.len();
                PostClickSplit {
                    events,
                    mirrored_len,
                }
            }
        }
    })
}

/// Split a frame's own events when the previous frame left carried input or a
/// carried leave action to flush first.
///
/// Returns `(draw_events, before_click_shortcuts, after_click_events)`:
/// - If `frame_events` has no real click, `draw_events` and
///   `before_click_shortcuts` are empty and all of `frame_events` go into
///   `after_click_events` (evaluated after the carried work finishes).
/// - If `frame_events` has a real click, pointer/click events go into
///   `draw_events` so the click still fires on this frame, pre-click keyboard
///   and navigation events go into `before_click_shortcuts` (evaluated after
///   the carried leave and before the click's actions), and post-click events
///   go into `after_click_events`.
pub fn split_carried_frame(
    mut frame_events: Vec<Event>,
    primary_was_down: bool,
) -> (Vec<Event>, Vec<Event>, Vec<Event>) {
    let Some(idx) = last_click_index(&frame_events, primary_was_down) else {
        return (Vec::new(), Vec::new(), frame_events);
    };
    let after_click = if idx + 1 < frame_events.len() {
        frame_events.split_off(idx + 1)
    } else {
        Vec::new()
    };
    let click_event = frame_events.pop().expect("idx is within bounds");
    let mut draw_events = Vec::new();
    let mut before_click = Vec::new();
    for event in frame_events {
        if is_text_input_event(&event)
            || matches!(
                event,
                Event::PointerButton {
                    button: PointerButton::Extra1 | PointerButton::Extra2,
                    ..
                }
            )
        {
            before_click.push(event);
        } else {
            draw_events.push(event);
        }
    }
    draw_events.push(click_event);
    (draw_events, before_click, after_click)
}

/// Current keyboard focus context for shortcut matching.
#[derive(Clone, Copy, Debug)]
pub struct KeyFocus {
    pub editing_text: bool,
    pub widget_focused: bool,
}

/// Inspect key and mouse navigation events for this frame in event order,
/// consume matched shortcuts, and return the resulting [`KeyActions`].
///
/// `pending_search_focus` is true when Search is the active page and about to
/// take focus on this draw (for example after clicking Search in the sidebar on
/// the previous frame). `mirrored_tail_len` is the number of trailing events in
/// `input.events` that were mirrored into `PostClickSplit::events`; if Search
/// will draw this frame, those mirrored events are removed cleanly by tag so
/// they cannot be processed twice without ever disturbing earlier events.
pub fn handle(
    ctx: &egui::Context,
    page: &Page,
    back: &[Page],
    forward: &[Page],
    pending_search_focus: bool,
    mirrored_tail_len: usize,
) -> KeyActions {
    disable_builtin_quit_shortcuts(ctx);
    let focus = KeyFocus {
        editing_text: ctx.text_edit_focused() || pending_search_focus,
        widget_focused: ctx.memory(|m| m.focused().is_some()),
    };
    ctx.input_mut(|input| {
        let events = std::mem::take(&mut input.events);
        let (retained, actions) =
            process_events(events, page, back, forward, focus, mirrored_tail_len);
        input.events = retained;
        actions
    })
}

/// Process events that arrived after a click in the same frame, using the
/// post-click page/history/focus state.
///
/// If a non-text widget had keyboard focus during the draw
/// (`drop_mirrored_activations`), any `Enter`/`Space` keys in the leading
/// `mirrored_len` slice were already delivered to that focused widget and are
/// excluded so they are not replayed into a newly focused Search field.
pub fn handle_after_click(
    mut events: Vec<Event>,
    mirrored_len: usize,
    drop_mirrored_activations: bool,
    page: &Page,
    back: &[Page],
    forward: &[Page],
    focus: KeyFocus,
) -> AfterClick {
    if drop_mirrored_activations && mirrored_len > 0 {
        let mut idx = 0usize;
        let mut drop_next_space_text = false;
        events.retain(|event| {
            let in_mirrored = idx < mirrored_len;
            idx += 1;
            if !in_mirrored {
                return true;
            }
            match event {
                Event::Key {
                    key: Key::Enter,
                    pressed: true,
                    ..
                } => {
                    drop_next_space_text = false;
                    false
                }
                Event::Key {
                    key: Key::Space,
                    pressed: true,
                    modifiers,
                    ..
                } => {
                    drop_next_space_text =
                        !modifiers.ctrl && !modifiers.command && !modifiers.mac_cmd;
                    false
                }
                Event::Text(text) if drop_next_space_text && text == " " => {
                    drop_next_space_text = false;
                    false
                }
                _ => {
                    drop_next_space_text = false;
                    true
                }
            }
        });
    }
    if events.is_empty() {
        return AfterClick {
            actions: Vec::new(),
            pending_search_input: Vec::new(),
            deferred_after_search: Vec::new(),
        };
    }
    let (retained, key_actions) = process_events_tagged(events, page, back, forward, focus, 0);
    let pending_search_input = retained
        .into_iter()
        .filter_map(|(event, had_text_focus)| {
            (had_text_focus && is_text_input_event(&event)).then_some(event)
        })
        .collect();
    AfterClick {
        actions: key_actions.pre,
        pending_search_input,
        deferred_after_search: key_actions.post,
    }
}

fn process_events(
    events: Vec<Event>,
    page: &Page,
    back: &[Page],
    forward: &[Page],
    focus: KeyFocus,
    mirrored_tail_len: usize,
) -> (Vec<Event>, KeyActions) {
    let (retained, actions) =
        process_events_tagged(events, page, back, forward, focus, mirrored_tail_len);
    (
        retained.into_iter().map(|(event, _)| event).collect(),
        actions,
    )
}

fn process_events_tagged(
    events: Vec<Event>,
    page: &Page,
    back: &[Page],
    forward: &[Page],
    focus: KeyFocus,
    mirrored_tail_len: usize,
) -> (Vec<(Event, bool)>, KeyActions) {
    let mut editing_text = focus.editing_text;
    let mut widget_focused = focus.widget_focused;
    let mut focus_changed = false;
    let mut drop_slash_text = 0usize;
    let mut drop_space_text = 0usize;
    let mut drop_m_text = 0usize;
    let mut drop_l_text = 0usize;
    let mut nav = NavShadow::new(page, back, forward);
    let mut all_actions = Vec::new();
    let mut last_focused_text_pos: Option<usize> = None;
    let mirrored_start = events.len().saturating_sub(mirrored_tail_len);
    let mut retained = Vec::with_capacity(events.len());

    for (idx, event) in events.into_iter().enumerate() {
        let is_mirrored = idx >= mirrored_start;
        match &event {
            Event::Text(text) if drop_slash_text > 0 && text == "/" => {
                drop_slash_text -= 1;
            }
            Event::Text(text) if drop_space_text > 0 && text == " " => {
                drop_space_text -= 1;
            }
            Event::Text(text) if drop_m_text > 0 && text.eq_ignore_ascii_case("m") => {
                drop_m_text -= 1;
            }
            Event::Text(text) if drop_l_text > 0 && text.eq_ignore_ascii_case("l") => {
                drop_l_text -= 1;
            }
            Event::Key {
                key,
                pressed: true,
                repeat,
                modifiers,
                ..
            } => {
                // Outside text editing, holding Space must not spam-activate
                // a focused button (Play/Pause, Mute, etc.) or re-toggle.
                if *repeat
                    && !editing_text
                    && *key == Key::Space
                    && matches_exact(*modifiers, Modifiers::NONE)
                {
                    drop_space_text += 1;
                    continue;
                }
                // Mirrored post-click events are held for the draw pass first
                // and evaluated afterward by `handle_after_click`.
                if is_mirrored {
                    retained.push((event, editing_text, is_mirrored));
                } else if let Some(action) =
                    match_key(*key, *modifiers, editing_text, widget_focused)
                {
                    if matches_exact(*modifiers, Modifiers::NONE) {
                        match *key {
                            Key::Slash => drop_slash_text += 1,
                            Key::Space => drop_space_text += 1,
                            Key::M => drop_m_text += 1,
                            Key::L => drop_l_text += 1,
                            _ => {}
                        }
                    }
                    // Ignore key auto-repeat for toggles so holding Space or M
                    // produces a single toggle while still consuming the event.
                    let suppress_repeat = *repeat
                        && matches!(
                            action,
                            Action::TogglePause
                                | Action::ToggleMute
                                | Action::ToggleLyrics
                                | Action::ToggleMiniPlayer
                        );
                    if !suppress_repeat {
                        apply_to_shadow(
                            &action,
                            &mut nav,
                            &mut editing_text,
                            &mut widget_focused,
                            &mut focus_changed,
                        );
                        all_actions.push(action);
                    }
                } else {
                    if *key == Key::Tab {
                        widget_focused = true;
                    }
                    if editing_text && is_text_input_event(&event) {
                        last_focused_text_pos = Some(all_actions.len());
                    }
                    retained.push((event, editing_text, is_mirrored));
                }
            }
            Event::AccessKitActionRequest(request)
                if request.action == egui::accesskit::Action::Focus =>
            {
                widget_focused = true;
                retained.push((event, editing_text, is_mirrored));
            }
            Event::PointerButton {
                button: PointerButton::Extra1,
                pressed: true,
                ..
            } => {
                let action = Action::GoBack;
                apply_to_shadow(
                    &action,
                    &mut nav,
                    &mut editing_text,
                    &mut widget_focused,
                    &mut focus_changed,
                );
                all_actions.push(action);
            }
            Event::PointerButton {
                button: PointerButton::Extra2,
                pressed: true,
                ..
            } => {
                let action = Action::GoForward;
                apply_to_shadow(
                    &action,
                    &mut nav,
                    &mut editing_text,
                    &mut widget_focused,
                    &mut focus_changed,
                );
                all_actions.push(action);
            }
            _ => {
                // A key let go of types nothing, so it does not move where
                // the typed text ends (the shortcut's own release, say).
                let released = matches!(event, Event::Key { pressed: false, .. });
                if !is_mirrored && editing_text && !released && is_text_input_event(&event) {
                    last_focused_text_pos = Some(all_actions.len());
                }
                retained.push((event, editing_text, is_mirrored));
            }
        }
    }

    // The mini player hides Search too, so text typed before it still lands.
    let hides_search = all_actions
        .iter()
        .any(|action| matches!(action, Action::ToggleMiniPlayer));
    let defer_leave =
        (*nav.current_page() != Page::Search || hides_search) && last_focused_text_pos.is_some();
    let will_draw_search = *nav.current_page() == Page::Search || defer_leave;
    // When shortcuts changed text focus and Search will draw, drop keyboard/text
    // events that arrived while no text field had focus so keys pressed on
    // another page never leak into Search, while keeping events typed earlier
    // while Search still had focus. Also drop any mirrored post-click tail
    // events when Search will draw so they are only evaluated once after the
    // click (never duplicated or leaked, and never touching earlier click events).
    let drop_mirrored = will_draw_search && (editing_text || defer_leave);
    let drop_unfocused_text = focus_changed && will_draw_search;
    let retained: Vec<(Event, bool)> = retained
        .into_iter()
        .filter_map(|(event, had_text_focus, is_mirrored)| {
            if drop_mirrored && is_mirrored {
                return None;
            }
            if drop_unfocused_text && !had_text_focus && is_text_input_event(&event) {
                return None;
            }
            Some((event, had_text_focus))
        })
        .collect();

    let actions = if defer_leave && let Some(split) = last_focused_text_pos {
        let post = all_actions.split_off(split);
        KeyActions {
            pre: all_actions,
            post,
        }
    } else {
        KeyActions {
            pre: all_actions,
            post: Vec::new(),
        }
    };
    (retained, actions)
}

fn apply_to_shadow(
    action: &Action,
    nav: &mut NavShadow<'_>,
    editing_text: &mut bool,
    widget_focused: &mut bool,
    focus_changed: &mut bool,
) {
    match action {
        Action::Open(target) => {
            nav.open(target.clone());
            let next_editing = *target == Page::Search;
            if next_editing != *editing_text {
                *focus_changed = true;
            }
            if *editing_text && !next_editing {
                *widget_focused = false;
            }
            *editing_text = next_editing;
        }
        // The mini player has no text field: keys after it are shortcuts.
        Action::ToggleMiniPlayer if *editing_text => {
            *focus_changed = true;
            *widget_focused = false;
            *editing_text = false;
        }
        Action::GoBack if nav.go_back() => {
            if *editing_text {
                *focus_changed = true;
                *widget_focused = false;
            }
            *editing_text = false;
        }
        Action::GoForward if nav.go_forward() => {
            if *editing_text {
                *focus_changed = true;
                *widget_focused = false;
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

fn match_key(
    key: Key,
    modifiers: Modifiers,
    editing_text: bool,
    widget_focused: bool,
) -> Option<Action> {
    if matches_exact(modifiers, Modifiers::COMMAND | Modifiers::SHIFT) {
        return match key {
            Key::M => Some(Action::ToggleMiniPlayer),
            _ => None,
        };
    }
    if matches_exact(modifiers, Modifiers::COMMAND) {
        return match key {
            Key::F | Key::K | Key::Num2 => Some(Action::Open(Page::Search)),
            Key::Num1 => Some(Action::Open(Page::Home)),
            Key::Num3 => Some(Action::Open(Page::Library)),
            Key::Num4 => Some(Action::Open(Page::Queue)),
            Key::OpenBracket => Some(Action::GoBack),
            Key::CloseBracket => Some(Action::GoForward),
            Key::Q | Key::W => Some(Action::CloseWindow),
            Key::ArrowRight if !editing_text => Some(Action::NextTrack),
            Key::ArrowLeft if !editing_text => Some(Action::PrevTrack),
            Key::ArrowUp if !editing_text => Some(Action::AdjustVolume(0.05)),
            Key::ArrowDown if !editing_text => Some(Action::AdjustVolume(-0.05)),
            _ => None,
        };
    }

    // Plain and Alt-modified keys belong to text editing while a field has
    // focus (typing `/`, `m`, space, or moving the caret by word with Alt+Arrow).
    if editing_text {
        return None;
    }

    if matches_exact(modifiers, Modifiers::NONE) {
        return match key {
            Key::Slash => Some(Action::Open(Page::Search)),
            Key::M => Some(Action::ToggleMute),
            Key::L => Some(Action::ToggleLyrics),
            Key::Space if !widget_focused => Some(Action::TogglePause),
            _ => None,
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_typed_before_the_mini_player_shortcut_reaches_search_first() {
        let m = |pressed| Event::Key {
            key: Key::M,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::COMMAND | Modifiers::SHIFT,
        };
        let focus = KeyFocus {
            editing_text: true,
            widget_focused: true,
        };
        let events = vec![Event::Text("a".into()), m(true), m(false)];
        let (retained, actions) = process_events(events, &Page::Search, &[], &[], focus, 0);
        assert!(retained.contains(&Event::Text("a".into())));
        assert!(actions.pre.is_empty());
        assert!(matches!(actions.post[..], [Action::ToggleMiniPlayer]));
    }

    #[test]
    fn keys_after_the_mini_player_shortcut_do_not_type_into_search() {
        let key = |key, pressed, modifiers| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        let shortcut = Modifiers::COMMAND | Modifiers::SHIFT;
        let focus = KeyFocus {
            editing_text: true,
            widget_focused: true,
        };
        let events = vec![
            key(Key::M, true, shortcut),
            key(Key::M, false, shortcut),
            key(Key::M, true, Modifiers::NONE),
            Event::Text("m".into()),
        ];
        let (retained, actions) = process_events(events, &Page::Search, &[], &[], focus, 0);
        assert!(!retained.contains(&Event::Text("m".into())));
        assert!(matches!(
            actions.pre[..],
            [Action::ToggleMiniPlayer, Action::ToggleMute]
        ));
    }
}
