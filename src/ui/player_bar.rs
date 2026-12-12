//! The now-playing bar along the bottom of the window.
//!
//! Draws playback state owned by [`crate::app::App`] and emits [`Action`]s
//! for controls; never talks to the audio engine directly.
//
// Layout follows Spotifast (MIT), src/ui/player_bar.rs: three horizontal zones
// (artwork + track/credits on the left, transport + seek bar centered, mute +
// volume slider on the right).

use std::time::Duration;

use eframe::egui::{self, Align, CornerRadius, CursorIcon, Label, Layout, RichText, Sense, vec2};

use super::artwork::{self, ArtStyle, ArtworkCache};
use super::detail::draw_track_credits;
use super::icons::{ICON_BUTTON_PAD, Icon, circle_button, icon_button, icon_button_with_id};
use super::{Action, Page};
use crate::backend::{self, PlayTrack};
use crate::theme::Palette;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlayStatus {
    #[default]
    Stopped,
    Loading {
        paused: bool,
    },
    Playing,
    Paused,
}

/// One track in the playback queue, tagged with a stable unique ID so widget
/// identity and row actions never retarget when the queue shifts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueItem {
    pub uid: u64,
    pub track: PlayTrack,
}

/// Songs like one the user picked, queued after it ("Start radio").
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Radio {
    #[default]
    None,
    /// Waiting for the songs to follow the queue item `seed`.
    Loading {
        request: u64,
        seed: u64,
    },
    Failed(String),
}

/// Playback queue and active-track state drawn by the bottom bar and views.
pub struct PlaybackState {
    pub queue: Vec<QueueItem>,
    pub next_uid: u64,
    pub index: Option<usize>,
    pub status: PlayStatus,
    pub position: Duration,
    pub volume: f32,
    pub muted: bool,
    pub unmuted_volume: f32,
    pub generation: u64,
    pub seek_seq: u64,
    pub pending_seek: Option<u64>,
    pub resume_seq: u64,
    pub pending_resume: Option<u64>,
    pub error: Option<String>,
    pub needs_sign_in_prompt: bool,
    /// What getting yt-dlp is doing, while playback has to wait for it.
    pub setup_notice: Option<String>,
    /// Getting yt-dlp failed: offer to try again.
    pub setup_failed: bool,
    /// A radio being filled in after the song it started from.
    pub radio: Radio,
    /// The playlist the queue was started from, if any.
    pub from: Option<String>,
    /// The last queue entry that came from `from`. Songs queued or radio
    /// songs added later have higher uids, so they are not the playlist's.
    pub from_last_uid: u64,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            queue: Vec::new(),
            next_uid: 1,
            index: None,
            status: PlayStatus::Stopped,
            position: Duration::ZERO,
            volume: 1.0,
            muted: false,
            unmuted_volume: 1.0,
            generation: 0,
            seek_seq: 0,
            pending_seek: None,
            resume_seq: 0,
            pending_resume: None,
            error: None,
            needs_sign_in_prompt: false,
            setup_notice: None,
            setup_failed: false,
            radio: Radio::None,
            from: None,
            from_last_uid: 0,
        }
    }
}

impl PlaybackState {
    pub fn from_settings(volume: f32, muted: bool) -> Self {
        let remembered = volume.clamp(0.0, 1.0);
        let is_muted = muted || remembered == 0.0;
        Self {
            volume: if is_muted { 0.0 } else { remembered },
            muted: is_muted,
            unmuted_volume: if remembered > 0.0 { remembered } else { 1.0 },
            ..Self::default()
        }
    }

    pub fn alloc_item(&mut self, track: PlayTrack) -> QueueItem {
        let uid = self.next_uid;
        self.next_uid += 1;
        QueueItem { uid, track }
    }

    pub fn replace_queue(&mut self, tracks: Vec<PlayTrack>, from: Option<String>) {
        self.radio = Radio::None;
        self.from = from;
        self.queue.clear();
        self.queue.reserve(tracks.len());
        for track in tracks {
            let item = self.alloc_item(track);
            self.queue.push(item);
        }
        self.from_last_uid = self.next_uid - 1;
    }

    /// The playlist the song playing or paused now came from.
    pub fn playing_from(&self) -> Option<&str> {
        if self.status == PlayStatus::Stopped {
            return None;
        }
        let current = self.index.and_then(|i| self.queue.get(i))?;
        if current.uid > self.from_last_uid {
            return None;
        }
        self.from.as_deref()
    }

    pub fn index_of_uid(&self, uid: u64) -> Option<usize> {
        self.queue.iter().position(|item| item.uid == uid)
    }

    pub fn current(&self) -> Option<&PlayTrack> {
        self.index
            .and_then(|i| self.queue.get(i))
            .map(|item| &item.track)
    }

    pub fn current_id(&self) -> Option<&str> {
        self.current().map(|t| t.id.as_str())
    }

    pub fn has_next(&self) -> bool {
        self.index.is_some_and(|i| i + 1 < self.queue.len())
    }

    pub fn has_prev(&self) -> bool {
        self.index.is_some()
    }

    pub fn is_playing(&self) -> bool {
        matches!(
            self.status,
            PlayStatus::Playing | PlayStatus::Loading { paused: false }
        )
    }

    pub fn is_active(&self) -> bool {
        self.status != PlayStatus::Stopped && self.current().is_some()
    }
}

/// Which of the views the bar's buttons toggle are open, so those buttons
/// are drawn in the accent.
#[derive(Clone, Copy, Default)]
pub struct Open {
    pub queue: bool,
    pub lyrics: bool,
}

/// The like button for the playing song, shown when signed in.
pub struct Heart<'a> {
    pub video_id: &'a str,
    pub liked: bool,
    /// Why the last like could not be saved, until the next click.
    pub error: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)] // One per piece of the bar; a struct would only rename them.
pub fn show(
    ui: &mut egui::Ui,
    playback: &PlaybackState,
    can_play: bool,
    open: Open,
    heart: Option<Heart<'_>>,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let full = ui.available_rect_before_wrap();
    let [left_rect, center_rect, right_rect] = zones(full, Transport::measure(ui).width(ui));
    let active_track = playback
        .current()
        .filter(|_| playback.status != PlayStatus::Stopped || can_play);

    let mut left_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    left_ui.set_clip_rect(left_rect.intersect(ui.clip_rect()));
    if let Some(track) = active_track {
        draw_track_info(
            &mut left_ui,
            track,
            playback,
            heart,
            artwork,
            palette,
            actions,
        );
    } else if let Some(err) = &playback.error {
        left_ui.with_layout(Layout::top_down(Align::Min), |ui| {
            // One line, so the button below always fits in the bar.
            ui.add(Label::new(RichText::new(err).color(ui.visuals().error_fg_color)).truncate())
                .on_hover_text(err);
            if playback.setup_failed && super::clicked(&ui.button("Try again")) {
                actions.push(Action::RetrySetup);
            }
            if playback.needs_sign_in_prompt {
                let open_lib =
                    egui::Button::new(RichText::new("Open Library").color(palette.on_accent))
                        .fill(palette.accent);
                if super::clicked(&ui.add(open_lib)) {
                    actions.push(Action::Open(Page::Library));
                }
            }
        });
    } else if let Some(notice) = playback
        .setup_notice
        .as_ref()
        .filter(|_| !playback.setup_failed)
    {
        // Same place as "Nothing playing", so the text does not jump when setup ends.
        left_ui
            .add(Label::new(RichText::new(notice).color(palette.secondary)).truncate())
            .on_hover_text(notice);
    } else if let Some(notice) = &playback.setup_notice {
        // A failure stacks a "Try again" button under the notice.
        left_ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.add(Label::new(RichText::new(notice).color(palette.secondary)).truncate())
                .on_hover_text(notice);
            if playback.setup_failed && super::clicked(&ui.button("Try again")) {
                actions.push(Action::RetrySetup);
            }
        });
    } else {
        left_ui.label(RichText::new("Nothing playing").weak());
    }

    let mut center_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(center_rect)
            .layout(Layout::top_down(Align::Center)),
    );
    center_ui.set_clip_rect(center_rect.intersect(ui.clip_rect()));
    draw_center_controls(
        &mut center_ui,
        active_track,
        playback,
        can_play,
        palette,
        actions,
    );

    let mut right_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(right_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    // In a very narrow window, controls that do not fit are cut off at the
    // zone's left edge rather than drawn (and clicked) over the seek bar.
    let mut right_clip = ui.clip_rect();
    right_clip.min.x = right_clip.min.x.max(right_rect.left());
    right_ui.set_clip_rect(right_clip);
    draw_volume_controls(&mut right_ui, playback, open, palette, actions);
}

/// Splits the bar into the song on the left, the transport in the middle and
/// volume on the right. The sides are the same width, as in Spotifast, so the
/// transport sits in the middle of the window whatever the song's title. In a
/// narrow window the sides give way first, so the buttons keep `transport`
/// points.
fn zones(full: egui::Rect, transport: f32) -> [egui::Rect; 3] {
    let gap = 12.0;
    let side = (full.width() * 0.3)
        .clamp(200.0, 420.0)
        .min((full.width() - transport - 2.0 * gap) / 2.0)
        .max(0.0);
    let left = egui::Rect::from_min_max(full.min, egui::pos2(full.left() + side, full.bottom()));
    let right = egui::Rect::from_min_max(egui::pos2(full.right() - side, full.top()), full.max);
    let center = egui::Rect::from_min_max(
        egui::pos2(left.right() + gap, full.top()),
        egui::pos2((right.left() - gap).max(left.right() + gap), full.bottom()),
    );
    [left, center, right]
}

/// The glyph size of the bar's small icon buttons (Previous, Next, Mute,
/// Queue).
const ICON: f32 = 18.0;
/// How wide one of those buttons is.
const ICON_BUTTON: f32 = ICON + ICON_BUTTON_PAD;
/// The round Play/Pause button's diameter.
const TOGGLE: f32 = 36.0;
/// Space between the transport buttons.
const TRANSPORT_GAP: f32 = 12.0;

/// Widths of the three transport buttons.
struct Transport {
    prev: f32,
    toggle: f32,
    next: f32,
}

impl Transport {
    fn measure(_ui: &egui::Ui) -> Self {
        Self {
            prev: ICON_BUTTON,
            toggle: TOGGLE,
            next: ICON_BUTTON,
        }
    }

    fn width(&self, _ui: &egui::Ui) -> f32 {
        self.prev + self.toggle + self.next + 2.0 * TRANSPORT_GAP
    }
}

fn draw_track_info(
    ui: &mut egui::Ui,
    track: &PlayTrack,
    playback: &PlaybackState,
    heart: Option<Heart<'_>>,
    artwork: &ArtworkCache,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let (_, art_rect) = ui.allocate_space(vec2(44.0, 44.0));
    if let Some(url) = &track.artwork {
        artwork::paint(
            ui,
            art_rect,
            url,
            ArtStyle::RowSquare,
            palette,
            artwork,
            actions,
        );
    } else {
        ui.painter()
            .rect_filled(art_rect, CornerRadius::same(4), palette.surface_hover);
    }
    ui.add_space(8.0);
    // The heart sits after the title; the text gives up its room first.
    let text_width = if heart.is_some() {
        (ui.available_width() - ICON_BUTTON - ui.spacing().item_spacing.x).max(0.0)
    } else {
        ui.available_width()
    };
    let text_size = vec2(text_width, ui.available_height());
    ui.allocate_ui_with_layout(text_size, Layout::top_down(Align::Min), |ui| {
        ui.set_max_width(text_width);
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add(Label::new(RichText::new(&track.title).strong()).truncate());
        if let Some(err) = &playback.error {
            ui.horizontal(|ui| {
                if playback.setup_failed && super::clicked(&ui.small_button("Try again")) {
                    actions.push(Action::RetrySetup);
                }
                ui.add(
                    Label::new(RichText::new(err).color(ui.visuals().error_fg_color)).truncate(),
                )
                .on_hover_text(err);
            });
        } else if let Some(notice) = playback
            .setup_notice
            .as_ref()
            .filter(|_| matches!(playback.status, PlayStatus::Loading { .. }))
        {
            ui.add(Label::new(RichText::new(notice).color(palette.secondary)).truncate());
        } else {
            draw_track_credits(
                ui,
                &track.artists,
                track.album.as_ref(),
                &track.subtitle,
                palette,
                actions,
            );
        }
    });
    if let Some(heart) = heart {
        draw_heart(ui, &heart, palette, actions);
    }
}

fn draw_heart(ui: &mut egui::Ui, heart: &Heart<'_>, palette: &Palette, actions: &mut Vec<Action>) {
    let rest = ui.visuals().widgets.inactive.fg_stroke.color;
    let hover = ui.visuals().widgets.hovered.fg_stroke.color;
    let (icon, color, hover, label) = if heart.liked {
        (
            Icon::HeartFilled,
            palette.accent,
            palette.accent,
            "Remove like",
        )
    } else {
        (Icon::Heart, rest, hover, "Like")
    };
    // A failed save shows in the error colour, with why in the tooltip and
    // in what a screen reader reads out.
    let (color, name) = match heart.error {
        Some(why) => (ui.visuals().error_fg_color, format!("{label}. {why}")),
        None => (color, label.to_string()),
    };
    // Keyed by the song, so a press on one song's heart cannot become a click
    // on the next song's when the song changes under the pointer.
    let id = egui::Id::new(("like", heart.video_id));
    let response =
        icon_button_with_id(ui, Some(id), icon, ICON, color, hover, &name).on_hover_text(&name);
    if super::clicked(&response) {
        actions.push(Action::SetLike {
            video_id: heart.video_id.to_string(),
            liked: !heart.liked,
        });
    }
}

/// The transport and seek bar. With no `track` they still show, disabled, so
/// the bar keeps its shape before anything plays.
pub(super) fn draw_center_controls(
    ui: &mut egui::Ui,
    track: Option<&PlayTrack>,
    playback: &PlaybackState,
    can_play: bool,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    ui.spacing_mut().item_spacing.y = 4.0;
    let transport = Transport::measure(ui);
    // As tall as the Play circle from the start, so the smaller buttons are
    // centred on it rather than on a shorter first guess of the row.
    let row = vec2(ui.available_width(), TOGGLE);
    ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
        // A horizontal row starts at the left edge, so pad it to put the
        // buttons in the middle.
        ui.add_space(((ui.available_width() - transport.width(ui)) / 2.0).max(0.0));
        ui.spacing_mut().item_spacing.x = TRANSPORT_GAP;
        let (rest, hover) = (palette.secondary, palette.text);
        let prev_btn = ui
            .add_enabled_ui(track.is_some() && playback.has_prev(), |ui| {
                icon_button(ui, Icon::Previous, ICON, rest, hover, "Prev").on_hover_text("Previous")
            })
            .inner;
        if super::clicked(&prev_btn) {
            actions.push(Action::PrevTrack);
        }
        let (toggle_icon, toggle_label) = if playback.is_playing() {
            (Icon::Pause, "Pause")
        } else {
            (Icon::Play, "Play")
        };
        let toggle_btn = ui
            .add_enabled_ui(track.is_some(), |ui| {
                circle_button(
                    ui,
                    toggle_icon,
                    transport.toggle,
                    palette.accent,
                    palette.on_accent,
                    toggle_label,
                )
                .on_hover_text(toggle_label)
            })
            .inner;
        if super::clicked(&toggle_btn) {
            actions.push(Action::TogglePause);
        }
        let next_btn = ui
            .add_enabled_ui(track.is_some() && playback.has_next(), |ui| {
                icon_button(ui, Icon::Next, ICON, rest, hover, "Next").on_hover_text("Next")
            })
            .inner;
        if super::clicked(&next_btn) {
            actions.push(Action::NextTrack);
        }
        // A small spinner beside Next, painted without taking layout room so
        // the row and the seek bar keep their width when loading starts and
        // stops. It fits in the gap even at the narrowest window, where a
        // "Loading…" label was cut off; the words are its hover text.
        if matches!(playback.status, PlayStatus::Loading { .. }) {
            let spinner = egui::Rect::from_center_size(
                egui::pos2(next_btn.rect.right() + 14.0, next_btn.rect.center().y),
                vec2(12.0, 12.0),
            );
            egui::Spinner::new().size(12.0).paint_at(ui, spinner);
            ui.interact(spinner, ui.id().with("loading"), Sense::hover())
                .on_hover_text("Loading…");
        }
    });

    let duration = track.and_then(|track| track.duration_secs);
    let total_secs = duration.unwrap_or(0);
    let can_seek = can_play
        && total_secs > 0
        && matches!(playback.status, PlayStatus::Playing | PlayStatus::Paused);
    let scrub_id = ui.id().with(("scrub", playback.generation));
    let active_scrub: Option<f32> = if can_seek {
        ui.ctx().data(|d| d.get_temp(scrub_id))
    } else {
        ui.ctx().data_mut(|d| d.remove::<f32>(scrub_id));
        None
    };

    let displayed_secs = active_scrub.unwrap_or_else(|| {
        let pos = playback.position.as_secs_f32();
        if total_secs > 0 {
            pos.min(total_secs as f32)
        } else {
            pos
        }
    });
    let total_text = match duration {
        Some(total) => backend::length(total),
        None => "--:--".to_string(),
    };

    let row_width = ui.available_width();
    let (row_rect, _) = ui.allocate_exact_size(vec2(row_width, 16.0), Sense::hover());
    let clock_width = 40.0_f32.min(row_width * 0.25);
    let gap = 8.0;
    let bar_left = row_rect.left() + clock_width + gap;
    let bar_right = (row_rect.right() - clock_width - gap).max(bar_left + 20.0);
    let bar_rect = egui::Rect::from_min_max(
        egui::pos2(bar_left, row_rect.top()),
        egui::pos2(bar_right, row_rect.bottom()),
    );
    // Keep the pointer scrubber out of the keyboard tab order until keyboard
    // slider seeking is implemented, so Tab never lands on a control that
    // cannot respond to Space or arrow keys.
    let sense = if can_seek {
        Sense::CLICK | Sense::DRAG
    } else {
        Sense::hover()
    };
    let response = ui.interact(bar_rect, scrub_id, sense);
    if can_seek && (response.hovered() || response.dragged()) {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let pointer_secs = || -> Option<f32> {
        let pos = response.interact_pointer_pos()?;
        let frac = ((pos.x - bar_rect.left()) / bar_rect.width().max(1.0)).clamp(0.0, 1.0);
        Some(frac * total_secs as f32)
    };

    let mut render_secs = displayed_secs;
    if can_seek {
        if response.dragged() {
            if let Some(target) = pointer_secs() {
                render_secs = target;
                ui.ctx().data_mut(|d| d.insert_temp(scrub_id, target));
            }
        } else if response.drag_stopped() {
            let target = pointer_secs()
                .or(active_scrub)
                .unwrap_or(displayed_secs)
                .clamp(0.0, total_secs as f32);
            ui.ctx().data_mut(|d| d.remove::<f32>(scrub_id));
            render_secs = target;
            actions.push(Action::Seek(Duration::from_secs_f32(target)));
        } else if response.clicked() {
            ui.ctx().data_mut(|d| d.remove::<f32>(scrub_id));
            if let Some(target) = pointer_secs() {
                render_secs = target;
                actions.push(Action::Seek(Duration::from_secs_f32(target)));
            }
        } else if active_scrub.is_some() {
            ui.ctx().data_mut(|d| d.remove::<f32>(scrub_id));
        }
    }

    let elapsed_text = backend::length(render_secs.max(0.0) as u32);
    let elapsed_rect = egui::Rect::from_min_max(
        row_rect.min,
        egui::pos2(row_rect.left() + clock_width, row_rect.bottom()),
    );
    let mut elapsed_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(elapsed_rect)
            .layout(Layout::right_to_left(Align::Center)),
    );
    elapsed_ui.label(RichText::new(elapsed_text).small().weak().monospace());

    let frac = if total_secs > 0 {
        (render_secs / total_secs as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let track_height = if can_seek && (response.hovered() || response.dragged()) {
        6.0
    } else {
        4.0
    };
    let track_rect =
        egui::Rect::from_center_size(bar_rect.center(), vec2(bar_rect.width(), track_height));
    let radius = CornerRadius::same((track_height / 2.0) as u8);
    ui.painter()
        .rect_filled(track_rect, radius, palette.surface_hover);
    if frac > 0.0 {
        let fill_rect = egui::Rect::from_min_max(
            track_rect.min,
            egui::pos2(
                track_rect.left() + track_rect.width() * frac,
                track_rect.bottom(),
            ),
        );
        ui.painter().rect_filled(fill_rect, radius, palette.accent);
    }
    if can_seek && (response.hovered() || response.dragged()) {
        let knob_x = track_rect.left() + track_rect.width() * frac;
        ui.painter().circle_filled(
            egui::pos2(knob_x, track_rect.center().y),
            6.0,
            palette.accent,
        );
    }

    let total_rect = egui::Rect::from_min_max(
        egui::pos2(row_rect.right() - clock_width, row_rect.top()),
        row_rect.max,
    );
    let mut total_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(total_rect)
            .layout(Layout::left_to_right(Align::Center)),
    );
    total_ui.label(RichText::new(total_text).small().weak().monospace());
}

fn draw_volume_controls(
    ui: &mut egui::Ui,
    playback: &PlaybackState,
    open: Open,
    palette: &Palette,
    actions: &mut Vec<Action>,
) {
    let pct_num = (playback.volume * 100.0).round().clamp(0.0, 100.0);
    let pct_text = RichText::new(format!("{pct_num:>3.0}%"))
        .small()
        .weak()
        .monospace();
    // What the buttons need, so the slider and the percentage take only the
    // room that is left: the percentage goes first, then the slider shrinks.
    let spacing = ui.spacing().item_spacing.x;
    let buttons = 4.0 * ICON_BUTTON + 6.0 + 6.0 + 6.0 + 4.0 + 5.0 * spacing;
    let pct_width = egui::WidgetText::from(pct_text.clone())
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        )
        .size()
        .x
        + 4.0
        + spacing;
    let room = ui.available_width() - buttons;
    let show_pct = room - pct_width >= 72.0;
    if show_pct {
        ui.label(pct_text);
        ui.add_space(4.0);
    }

    let mut pct = pct_num;
    let slider_room = if show_pct { room - pct_width } else { room };
    ui.spacing_mut().slider_width = slider_room.clamp(40.0, 72.0);
    let slider = ui.add(egui::Slider::new(&mut pct, 0.0..=100.0).show_value(false));
    if slider.changed() {
        actions.push(Action::SetVolume {
            volume: pct / 100.0,
            commit: !slider.dragged(),
        });
    } else if slider.drag_stopped() {
        actions.push(Action::SetVolume {
            volume: pct / 100.0,
            commit: true,
        });
    }
    ui.add_space(4.0);

    // An active control (muted, queue or lyrics open) is drawn in the accent.
    let is_muted = playback.muted || playback.volume == 0.0;
    let (rest, hover) = (palette.secondary, palette.text);
    let resp = if is_muted {
        icon_button(
            ui,
            Icon::Muted,
            ICON,
            palette.accent,
            palette.accent,
            "Muted",
        )
    } else {
        icon_button(ui, Icon::Volume, ICON, rest, hover, "Mute")
    }
    .on_hover_text("Toggle mute (M)");
    if super::clicked(&resp) {
        actions.push(Action::ToggleMute);
    }
    ui.add_space(6.0);

    let (queue_rest, queue_hover) = if open.queue {
        (palette.accent, palette.accent)
    } else {
        (rest, hover)
    };
    let q_resp = icon_button(ui, Icon::Queue, ICON, queue_rest, queue_hover, "Queue")
        .on_hover_text("Open queue (Cmd/Ctrl+4)");
    if super::clicked(&q_resp) {
        actions.push(Action::ToggleQueue);
    }
    ui.add_space(6.0);

    let (lyrics_rest, lyrics_hover) = if open.lyrics {
        (palette.accent, palette.accent)
    } else {
        (rest, hover)
    };
    // Named for what it does, so a screen reader also says whether lyrics are
    // open.
    let lyrics_label = if open.lyrics {
        "Hide lyrics"
    } else {
        "Show lyrics"
    };
    let l_resp = icon_button(
        ui,
        Icon::Lyrics,
        ICON,
        lyrics_rest,
        lyrics_hover,
        lyrics_label,
    )
    .on_hover_text(format!("{lyrics_label} (L)"));
    if super::clicked(&l_resp) {
        actions.push(Action::ToggleLyrics);
    }
    ui.add_space(6.0);

    let mini = icon_button(ui, Icon::MiniPlayer, ICON, rest, hover, "Mini player")
        .on_hover_text("Mini player (Cmd/Ctrl+Shift+M)");
    super::mini::take_toggle_focus(&mini, false);
    if super::clicked(&mini) {
        actions.push(Action::ToggleMiniPlayer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_transport_sits_in_the_middle_of_the_bar() {
        for width in [480.0, 576.0, 720.0, 1100.0, 2400.0] {
            let full = egui::Rect::from_min_size(egui::pos2(10.0, 0.0), vec2(width, 72.0));
            let [left, center, right] = zones(full, 210.0);
            assert!(
                (center.center().x - full.center().x).abs() < 0.01,
                "{width}"
            );
            assert!((left.width() - right.width()).abs() < 0.01, "{width}");
            assert!(left.right() < center.left() && center.right() < right.left());
            assert!(center.width() >= 210.0, "{width}");
        }
    }
}
