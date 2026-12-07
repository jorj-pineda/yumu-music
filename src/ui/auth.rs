//! Sign-in view using Google's device-code flow (google.com/device).
//!
//! Draws the current sign-in status and emits [`Action`]s; never performs
//! network work or mutates application state directly.
//
// The card layout follows Spotifast (MIT), src/ui/login.rs: clear steps, a
// primary action in the accent colour, and plain error text.

use eframe::egui::{self, CornerRadius, Frame, Margin, OpenUrl, RichText, Stroke};

use super::Action;
use crate::backend::{DEVICE_LOGIN_URL, DeviceCode, PremiumStatus};
use crate::theme::Palette;

/// What the sign-in flow is doing right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AuthStatus {
    #[default]
    SignedOut,
    /// Validating a saved session on startup before offering sign-in.
    Checking,
    /// Validating a saved session on startup or retry failed transiently (for
    /// example offline); the saved session is still on disk.
    CheckFailed(String),
    /// Asking Google for a one-time device code.
    RequestingCode,
    /// Showing the code while the backend waits for the user to approve it.
    WaitingForCode {
        code: DeviceCode,
        copied: bool,
    },
    /// User approved the sign-in and the backend is saving it to disk.
    Saving,
    SignedIn {
        premium: PremiumStatus,
        sign_out_error: Option<String>,
    },
    SigningOut {
        previous_premium: PremiumStatus,
    },
    Failed(String),
}

/// Sign-in state owned by the app.
#[derive(Default)]
pub struct Auth {
    pub status: AuthStatus,
    /// Counts sign-in attempts so answers from an earlier or cancelled one are
    /// ignored.
    pub attempt: u64,
    /// Counts Premium entitlement checks so older answers are ignored.
    pub premium_request: u64,
}

impl Auth {
    pub fn is_signed_in(&self) -> bool {
        matches!(self.status, AuthStatus::SignedIn { .. })
    }

    pub fn has_premium(&self) -> bool {
        matches!(
            self.status,
            AuthStatus::SignedIn {
                premium: PremiumStatus::Premium,
                ..
            }
        )
    }

    pub fn is_signing_in(&self) -> bool {
        matches!(
            self.status,
            AuthStatus::RequestingCode | AuthStatus::WaitingForCode { .. }
        )
    }
}

pub fn show(ui: &mut egui::Ui, auth: &Auth, palette: &Palette, actions: &mut Vec<Action>) {
    ui.add_space(4.0);
    match &auth.status {
        AuthStatus::Checking => {
            ui.heading("Library");
            ui.add_space(8.0);
            ui.label(RichText::new("Checking sign-in…").weak());
        }
        AuthStatus::CheckFailed(why) => {
            ui.heading("Library");
            ui.add_space(8.0);
            ui.colored_label(ui.visuals().error_fg_color, why);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let retry = egui::Button::new(RichText::new("Retry").color(palette.on_accent))
                    .fill(palette.accent);
                if super::clicked(&ui.add(retry)) {
                    actions.push(Action::RetryAuthCheck);
                }
                if super::clicked(&ui.button("Sign in with a new code")) {
                    actions.push(Action::StartSignIn);
                }
            });
        }
        AuthStatus::SignedIn {
            premium,
            sign_out_error,
        } => {
            ui.heading("Library");
            ui.add_space(8.0);
            match premium {
                PremiumStatus::Checking => {
                    ui.label("Signed in to Google.");
                    ui.label(RichText::new("Checking YouTube Music Premium status…").weak());
                }
                PremiumStatus::Premium => {
                    ui.label("Signed in with YouTube Music Premium.");
                    ui.label(
                        RichText::new(
                            "Double-click any song or click Play on an album or playlist to listen. Your saved playlists will appear here next.",
                        )
                        .weak(),
                    );
                }
                PremiumStatus::Free => {
                    ui.label("Signed in (free account).");
                    ui.label(
                        RichText::new(
                            "You can browse and search freely. Playback in Yumu requires YouTube Music Premium.",
                        )
                        .weak(),
                    );
                    ui.add_space(8.0);
                    if super::clicked(&ui.button("Recheck status")) {
                        actions.push(Action::RetryPremiumCheck);
                    }
                }
                PremiumStatus::Failed(why) => {
                    ui.label("Signed in to Google.");
                    ui.add_space(4.0);
                    ui.colored_label(ui.visuals().error_fg_color, why);
                    ui.add_space(8.0);
                    let retry = egui::Button::new(RichText::new("Retry").color(palette.on_accent))
                        .fill(palette.accent);
                    if super::clicked(&ui.add(retry)) {
                        actions.push(Action::RetryPremiumCheck);
                    }
                }
            }
            if let Some(why) = sign_out_error {
                ui.add_space(8.0);
                ui.colored_label(ui.visuals().error_fg_color, why);
            }
            ui.add_space(12.0);
            if super::clicked(&ui.button("Sign out")) {
                actions.push(Action::SignOut);
            }
        }
        AuthStatus::SigningOut { .. } => {
            ui.heading("Library");
            ui.add_space(8.0);
            ui.label(RichText::new("Signing out…").weak());
        }
        AuthStatus::Saving => {
            ui.heading("Sign in to YouTube Music");
            ui.add_space(12.0);
            ui.label(RichText::new("Saving sign-in…").weak());
        }
        AuthStatus::SignedOut => {
            show_signed_out(ui, palette, None, actions);
        }
        AuthStatus::Failed(why) => {
            show_signed_out(ui, palette, Some(why), actions);
        }
        AuthStatus::RequestingCode => {
            ui.heading("Sign in to YouTube Music");
            ui.add_space(12.0);
            ui.label(RichText::new("Getting a sign-in code…").weak());
            ui.add_space(12.0);
            if super::clicked(&ui.button("Cancel")) {
                actions.push(Action::CancelSignIn);
            }
        }
        AuthStatus::WaitingForCode { code, copied } => {
            ui.heading("Sign in to YouTube Music");
            ui.add_space(8.0);
            ui.label(
                "1. Open google.com/device in your browser and sign in to your Google account.",
            );
            ui.label("2. Enter this code:");
            ui.add_space(10.0);

            Frame::new()
                .fill(palette.surface)
                .stroke(Stroke::new(1.0, palette.outline))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(18, 12))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(&code.user_code)
                            .monospace()
                            .size(24.0)
                            .strong(),
                    );
                });

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let copy_label = if *copied { "Copied" } else { "Copy code" };
                let copy = egui::Button::new(RichText::new(copy_label).color(palette.on_accent))
                    .fill(palette.accent);
                if super::clicked(&ui.add(copy)) {
                    ui.ctx().copy_text(code.user_code.clone());
                    actions.push(Action::CodeCopied);
                }
                if super::clicked(&ui.button("Open google.com/device")) {
                    ui.ctx().open_url(OpenUrl::new_tab(DEVICE_LOGIN_URL));
                }
                if super::clicked(&ui.button("Cancel")) {
                    actions.push(Action::CancelSignIn);
                }
            });

            ui.add_space(12.0);
            // Static status text instead of a spinner: this wait is user-paced
            // and should cost 0% idle CPU while open.
            ui.label(RichText::new("Waiting for you to sign in…").weak());
        }
    }
}

fn show_signed_out(
    ui: &mut egui::Ui,
    palette: &Palette,
    error: Option<&str>,
    actions: &mut Vec<Action>,
) {
    ui.heading("Sign in to YouTube Music");
    ui.add_space(8.0);
    ui.label(
        "Sign in with a one-time code at google.com/device. Yumu never sees your password or browser data.",
    );
    if let Some(why) = error {
        ui.add_space(8.0);
        ui.colored_label(ui.visuals().error_fg_color, why);
    }
    ui.add_space(12.0);
    let label = if error.is_some() {
        "Try again"
    } else {
        "Sign in with a code"
    };
    let button =
        egui::Button::new(RichText::new(label).color(palette.on_accent)).fill(palette.accent);
    if super::clicked(&ui.add(button)) {
        actions.push(Action::StartSignIn);
    }
}
