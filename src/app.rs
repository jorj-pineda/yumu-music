//! The app window: owns what the interface shows, draws it each frame, and
//! applies the actions the views asked for once drawing is done.

use eframe::egui;

use crate::backend::{Backend, Event, Kind, SignOutOutcome};
use crate::theme::{self, Palette};
use crate::ui::auth::{Auth, AuthStatus};
use crate::ui::detail::{DetailLoad, DetailView};
use crate::ui::search::{Results, Search};
use crate::ui::{self, Action, Page};

/// Maximum number of Back/Forward history entries kept in memory.
const MAX_HISTORY: usize = 50;

/// Open the app window and run until it is closed.
pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Yumu")
            .with_app_id("yumu")
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Yumu",
        options,
        Box::new(|cc| {
            let mut app = App::new(Backend::new(cc.egui_ctx.clone()));
            app.check_auth();
            theme::apply(&cc.egui_ctx, &app.palette);
            Ok(Box::new(app))
        }),
    )
}

pub struct App {
    page: Page,
    back: Vec<Page>,
    forward: Vec<Page>,
    palette: Palette,
    search: Search,
    detail: DetailView,
    auth: Auth,
    backend: Backend,
    /// What the views asked for this frame, applied after drawing.
    actions: Vec<Action>,
}

impl App {
    fn new(backend: Backend) -> Self {
        Self {
            page: Page::default(),
            back: Vec::new(),
            forward: Vec::new(),
            palette: Palette::default(),
            search: Search::default(),
            detail: DetailView::default(),
            auth: Auth::default(),
            backend,
            actions: Vec::new(),
        }
    }

    fn check_auth(&mut self) {
        self.auth.attempt += 1;
        self.auth.status = AuthStatus::Checking;
        self.backend.check_auth(self.auth.attempt);
    }

    fn navigate_to(&mut self, next: Page) {
        if self.page.same_destination(&next) {
            if next == Page::Search {
                self.search.focus = true;
            }
            return;
        }
        let previous = std::mem::replace(&mut self.page, next);
        if self.back.len() >= MAX_HISTORY {
            self.back.remove(0);
        }
        self.back.push(previous);
        self.forward.clear();
        self.search.focus = self.page == Page::Search;
        self.sync_detail(false);
    }

    /// Synchronize the detail view with `self.page`: hit the cache if present,
    /// otherwise enter `Loading` immediately and ask the backend to fetch it.
    fn sync_detail(&mut self, force_refresh: bool) {
        self.detail.request += 1;
        let Some((kind, id)) = self.page.detail_key() else {
            self.detail.current = None;
            return;
        };
        let id = id.to_string();
        if !force_refresh && let Some(cached) = self.detail.get_cached(kind, &id) {
            self.detail.current = Some(DetailLoad::Loaded(cached));
            return;
        }
        self.detail.current = Some(DetailLoad::Loading);
        self.backend.load_detail(self.detail.request, kind, id);
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Open(page) => self.navigate_to(page),
            Action::GoBack => {
                if let Some(prev) = self.back.pop() {
                    let current = std::mem::replace(&mut self.page, prev);
                    if self.forward.len() >= MAX_HISTORY {
                        self.forward.remove(0);
                    }
                    self.forward.push(current);
                    self.search.focus = false;
                    self.sync_detail(false);
                }
            }
            Action::GoForward => {
                if let Some(next) = self.forward.pop() {
                    let current = std::mem::replace(&mut self.page, next);
                    if self.back.len() >= MAX_HISTORY {
                        self.back.remove(0);
                    }
                    self.back.push(current);
                    self.search.focus = false;
                    self.sync_detail(false);
                }
            }
            Action::RetryDetail => {
                if self.page.detail_key().is_some() {
                    self.sync_detail(true);
                }
            }
            Action::Search(query) => {
                self.search.query = query;
                self.search.id += 1;
                self.search.results.clear();
                self.fetch(self.search.kind);
            }
            Action::SearchKind(kind) => {
                self.search.kind = kind;
                if !self.search.results.contains_key(&kind) {
                    self.fetch(kind);
                }
            }
            Action::RetryAuthCheck => {
                if matches!(self.auth.status, AuthStatus::CheckFailed(_)) {
                    self.check_auth();
                }
            }
            Action::StartSignIn => {
                if matches!(
                    self.auth.status,
                    AuthStatus::Checking | AuthStatus::Saving | AuthStatus::SigningOut
                ) {
                    return;
                }
                self.navigate_to(Page::Library);
                self.auth.attempt += 1;
                self.auth.status = AuthStatus::RequestingCode;
                self.backend.start_sign_in(self.auth.attempt);
            }
            Action::CancelSignIn => {
                if !self.auth.is_signing_in() {
                    return;
                }
                let cancelled = self.auth.attempt;
                self.auth.attempt += 1;
                self.auth.status = AuthStatus::SignedOut;
                self.backend.cancel_sign_in(cancelled, self.auth.attempt);
            }
            Action::CodeCopied => {
                if let AuthStatus::WaitingForCode { copied, .. } = &mut self.auth.status {
                    *copied = true;
                }
            }
            Action::SignOut => {
                if !self.auth.is_signed_in() {
                    return;
                }
                self.auth.attempt += 1;
                self.auth.status = AuthStatus::SigningOut;
                self.backend.sign_out(self.auth.attempt);
            }
        }
    }

    /// Show the tab as loading at once, and ask the backend to fill it.
    fn fetch(&mut self, kind: Kind) {
        self.search.results.insert(kind, Results::Loading);
        let query = self.search.query.clone();
        self.backend.search(self.search.id, query, kind);
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Searched {
                search,
                kind,
                result,
            } => {
                // An answer to an older search, or for a tab already filled,
                // is dropped rather than replacing what is shown.
                let waiting = self.search.results.get(&kind) == Some(&Results::Loading);
                if search == self.search.id && waiting {
                    let results = match result {
                        Ok(rows) => Results::Loaded(rows),
                        Err(why) => Results::Failed(why),
                    };
                    self.search.results.insert(kind, results);
                }
            }
            Event::DetailLoaded {
                request,
                kind,
                id,
                result,
            } => {
                let matches_page = self.page.detail_key() == Some((kind, id.as_str()));
                if request == self.detail.request && matches_page {
                    self.detail.current = Some(match result {
                        Ok(detail) => {
                            if detail.kind() == kind && detail.id() == id {
                                self.detail.insert_cache(kind, id, detail.clone());
                            }
                            DetailLoad::Loaded(detail)
                        }
                        Err(why) => DetailLoad::Failed(why),
                    });
                }
            }
            Event::AuthChecked { attempt, result } => {
                if attempt == self.auth.attempt && self.auth.status == AuthStatus::Checking {
                    self.auth.status = match result {
                        Ok(true) => AuthStatus::SignedIn {
                            sign_out_error: None,
                        },
                        Ok(false) => AuthStatus::SignedOut,
                        Err(why) => AuthStatus::CheckFailed(why),
                    };
                }
            }
            Event::SignInCode { attempt, result } => {
                if attempt == self.auth.attempt && self.auth.status == AuthStatus::RequestingCode {
                    self.auth.status = match result {
                        Ok(code) => AuthStatus::WaitingForCode {
                            code,
                            copied: false,
                        },
                        Err(why) => AuthStatus::Failed(why),
                    };
                }
            }
            Event::SignInApproved { attempt } => {
                if attempt == self.auth.attempt
                    && matches!(self.auth.status, AuthStatus::WaitingForCode { .. })
                {
                    self.auth.status = AuthStatus::Saving;
                    self.backend.persist_sign_in(attempt);
                }
            }
            Event::SignInFinished { attempt, result } => {
                if attempt == self.auth.attempt
                    && matches!(
                        self.auth.status,
                        AuthStatus::WaitingForCode { .. } | AuthStatus::Saving
                    )
                {
                    self.auth.status = match result {
                        Ok(()) => AuthStatus::SignedIn {
                            sign_out_error: None,
                        },
                        Err(why) => AuthStatus::Failed(why),
                    };
                }
            }
            Event::SignedOut { attempt, outcome } => {
                if attempt == self.auth.attempt && self.auth.status == AuthStatus::SigningOut {
                    self.auth.status = match outcome {
                        SignOutOutcome::Complete => AuthStatus::SignedOut,
                        SignOutOutcome::StillSignedIn(why) => AuthStatus::SignedIn {
                            sign_out_error: Some(why),
                        },
                        SignOutOutcome::RevokedLocallyLeft(why) => AuthStatus::Failed(why),
                    };
                }
            }
        }
    }

    fn apply_actions(&mut self) {
        for action in std::mem::take(&mut self.actions) {
            self.apply(action);
        }
    }
    fn draw_frame(&mut self, ui: &mut egui::Ui) {
        // Defer SignInApproved until after this frame's clicks are applied so a
        // click on the visible Cancel button always beats an approval that
        // arrived before the click was processed.
        let mut pending_approval = None;
        while let Some(event) = self.backend.poll() {
            match event {
                Event::SignInApproved { attempt } => pending_approval = Some(attempt),
                other => self.handle(other),
            }
        }
        egui::Panel::bottom("player_bar")
            .exact_size(64.0)
            .show(ui, |ui| ui::player_bar::show(ui, &mut self.actions));
        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(220.0)
            .min_size(160.0)
            .max_size(360.0)
            .show(ui, |ui| {
                ui::sidebar::show(ui, &self.page, &self.auth, &mut self.actions)
            });
        let main = egui::Frame::central_panel(ui.style()).fill(self.palette.window);
        egui::CentralPanel::default().frame(main).show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.back.is_empty(), egui::Button::new("Back"))
                    .clicked()
                {
                    self.actions.push(Action::GoBack);
                }
                if ui
                    .add_enabled(!self.forward.is_empty(), egui::Button::new("Forward"))
                    .clicked()
                {
                    self.actions.push(Action::GoForward);
                }
            });
            ui.add_space(6.0);
            match &self.page {
                Page::Search => {
                    ui::search::show(ui, &mut self.search, &self.palette, &mut self.actions)
                }
                Page::Library => ui::auth::show(ui, &self.auth, &self.palette, &mut self.actions),
                Page::Detail { kind, id, title } => ui::detail::show(
                    ui,
                    *kind,
                    id,
                    title,
                    &self.detail,
                    &self.palette,
                    &mut self.actions,
                ),
                Page::Home => {
                    ui.heading(Page::Home.title());
                }
            }
        });
        self.apply_actions();
        if let Some(attempt) = pending_approval {
            self.handle(Event::SignInApproved { attempt });
            ui.ctx().request_repaint();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw_frame(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{DetailKind, DeviceCode, Row};

    #[test]
    fn opening_a_page_shows_it_after_drawing() {
        let mut app = App::new(Backend::offline("offline"));
        assert_eq!(app.page, Page::Home);
        app.actions.push(Action::Open(Page::Search));
        assert_eq!(app.page, Page::Home, "actions wait until drawing is done");
        app.apply_actions();
        assert_eq!(app.page, Page::Search);
        assert!(app.actions.is_empty());
    }

    fn searched(search: u64, kind: Kind, result: Result<Vec<Row>, String>) -> Event {
        Event::Searched {
            search,
            kind,
            result,
        }
    }

    fn song(title: &str) -> Row {
        Row {
            id: title.into(),
            title: title.into(),
            subtitle: "Radiohead".into(),
            length: Some("5:18".into()),
        }
    }

    #[test]
    fn a_search_shows_loading_at_once_then_the_answer() {
        let mut app = App::new(Backend::offline("No connection in tests."));
        app.apply(Action::Search("radiohead".into()));
        assert_eq!(app.search.results[&Kind::Songs], Results::Loading);
        let answer = app.backend.poll().expect("the backend answers");
        app.handle(answer);
        assert_eq!(
            app.search.results[&Kind::Songs],
            Results::Failed("No connection in tests.".into())
        );
    }

    #[test]
    fn an_answer_to_an_older_search_is_dropped() {
        let mut app = App::new(Backend::offline("offline"));
        // The same words twice, as when retrying after an error.
        app.apply(Action::Search("radiohead".into()));
        app.apply(Action::Search("radiohead".into()));
        app.handle(searched(1, Kind::Songs, Err("timed out".into())));
        assert_eq!(app.search.results[&Kind::Songs], Results::Loading);
        app.handle(searched(2, Kind::Songs, Ok(vec![song("Reckoner")])));
        assert_eq!(
            app.search.results[&Kind::Songs],
            Results::Loaded(vec![song("Reckoner")])
        );
    }

    #[test]
    fn each_tab_is_fetched_once_per_search() {
        let mut app = App::new(Backend::offline("offline"));
        app.apply(Action::Search("radiohead".into()));
        app.apply(Action::SearchKind(Kind::Albums));
        assert_eq!(app.search.kind, Kind::Albums);
        while app.backend.poll().is_some() {}
        app.handle(searched(1, Kind::Songs, Ok(vec![song("Reckoner")])));
        app.apply(Action::SearchKind(Kind::Songs));
        assert!(app.backend.poll().is_none(), "Songs was asked for again");
        assert_eq!(
            app.search.results[&Kind::Songs],
            Results::Loaded(vec![song("Reckoner")])
        );
        // A new search starts every tab over.
        app.apply(Action::Search("bjork".into()));
        assert_eq!(app.search.results.len(), 1);
        assert_eq!(app.search.results[&Kind::Songs], Results::Loading);
    }

    #[test]
    fn typing_and_pressing_enter_asks_to_search() {
        let ctx = egui::Context::default();
        let mut search = Search {
            focus: true,
            ..Search::default()
        };
        let mut actions = Vec::new();
        let key = |pressed| egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![],
            vec![egui::Event::Text("  radiohead ".into())],
            vec![key(true), key(false)],
        ] {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui::search::show(ui, &mut search, &Palette::dark(), &mut actions)
            });
            output.textures_delta.clear();
        }
        assert_eq!(actions, [Action::Search("radiohead".into())]);
    }

    #[test]
    fn clicking_a_sidebar_entry_asks_to_open_it() {
        let ctx = egui::Context::default();
        // Screen readers' view of the window tells us where "Search" is.
        ctx.enable_accesskit();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(240.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let mut actions = Vec::new();
        // Draw one frame of the sidebar. There is no GPU here, so drop the
        // texture updates a renderer would upload.
        let draw = |events, actions: &mut Vec<Action>| {
            let auth = Auth::default();
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::sidebar::show(ui, &Page::Home, &auth, actions)
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Search"))
            .and_then(|(_, node)| node.bounds())
            .expect("the sidebar has a Search entry");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        assert!(actions.is_empty(), "drawing alone asks for nothing");

        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(at), button(true)],
            vec![button(false)],
        ] {
            draw(events, &mut actions);
        }
        assert_eq!(actions, [Action::Open(Page::Search)]);
    }

    #[test]
    fn sign_in_moves_through_code_and_drops_cancelled_answers() {
        let mut app = App::new(Backend::offline("offline"));
        app.apply(Action::StartSignIn);
        assert_eq!(app.page, Page::Library);
        assert_eq!(app.auth.status, AuthStatus::RequestingCode);
        // Drain the offline error so we can drive the real sequence.
        let _ = app.backend.poll();

        let code = DeviceCode {
            user_code: "ABCD-EFGH".into(),
        };
        app.handle(Event::SignInCode {
            attempt: 1,
            result: Ok(code.clone()),
        });
        assert_eq!(
            app.auth.status,
            AuthStatus::WaitingForCode {
                code: code.clone(),
                copied: false,
            }
        );

        app.apply(Action::CodeCopied);
        assert_eq!(
            app.auth.status,
            AuthStatus::WaitingForCode { code, copied: true }
        );

        // Cancel invalidates attempt 1; a late SignInApproved or SignInFinished
        // must not save or sign in.
        app.apply(Action::CancelSignIn);
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        app.handle(Event::SignInApproved { attempt: 1 });
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        app.handle(Event::SignInFinished {
            attempt: 1,
            result: Ok(()),
        });
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
    }

    #[test]
    fn startup_auth_check_blocks_sign_in_until_resolved() {
        let mut app = App::new(Backend::offline("offline"));
        app.check_auth();
        assert_eq!(app.auth.status, AuthStatus::Checking);

        // Explicit sign-in waits until startup validation finishes.
        app.apply(Action::StartSignIn);
        assert_eq!(app.auth.status, AuthStatus::Checking);
        assert_eq!(app.auth.attempt, 1);

        let checked = app.backend.poll().expect("startup check answers");
        app.handle(checked);
        assert_eq!(app.auth.status, AuthStatus::SignedOut);

        // Transient check error enters CheckFailed and can be retried without
        // forcing a fresh device-code flow.
        app.check_auth();
        let _ = app.backend.poll();
        app.handle(Event::AuthChecked {
            attempt: 2,
            result: Err("offline".into()),
        });
        assert_eq!(app.auth.status, AuthStatus::CheckFailed("offline".into()));

        app.apply(Action::RetryAuthCheck);
        assert_eq!(app.auth.status, AuthStatus::Checking);
        let _ = app.backend.poll();
        app.handle(Event::AuthChecked {
            attempt: 3,
            result: Ok(true),
        });
        assert!(app.auth.is_signed_in());

        app.apply(Action::SignOut);
        assert_eq!(app.auth.status, AuthStatus::SigningOut);
        let event = app.backend.poll().expect("offline sign-out answers");
        app.handle(event);
        assert_eq!(
            app.auth.status,
            AuthStatus::SignedIn {
                sign_out_error: Some("offline".into()),
            }
        );

        // If Google revoked the session but local cleanup failed, do not claim
        // SignedIn anymore; surface the failure in the signed-out view.
        app.apply(Action::SignOut);
        app.handle(Event::SignedOut {
            attempt: 5,
            outcome: SignOutOutcome::RevokedLocallyLeft("disk full".into()),
        });
        assert_eq!(app.auth.status, AuthStatus::Failed("disk full".into()));

        // A late AuthChecked after an explicit sign-out is ignored.
        app.handle(Event::AuthChecked {
            attempt: 3,
            result: Ok(true),
        });
        assert_eq!(app.auth.status, AuthStatus::Failed("disk full".into()));
    }

    #[test]
    fn clicking_sign_in_in_the_library_asks_to_start() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let auth = Auth::default();
        let palette = Palette::dark();
        let mut actions = Vec::new();
        let draw = |events, actions: &mut Vec<Action>| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::auth::show(ui, &auth, &palette, actions)
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Sign in with a code"))
            .and_then(|(_, node)| node.bounds())
            .expect("sign-in button is shown");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        for events in [
            vec![egui::Event::PointerMoved(at), button(true)],
            vec![button(false)],
        ] {
            draw(events, &mut actions);
        }
        assert_eq!(actions, [Action::StartSignIn]);
    }

    #[test]
    fn open_device_page_button_requests_fixed_google_device_url() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let auth = Auth {
            status: AuthStatus::WaitingForCode {
                code: DeviceCode {
                    user_code: "ABCD-EFGH".into(),
                },
                copied: false,
            },
            attempt: 1,
        };
        let palette = Palette::dark();
        let mut actions = Vec::new();
        let draw = |events, actions: &mut Vec<Action>| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::auth::show(ui, &auth, &palette, actions)
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Open google.com/device"))
            .and_then(|(_, node)| node.bounds())
            .expect("device URL button is shown");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            vec![egui::Event::PointerMoved(at), button(true)],
            &mut actions,
        );
        let released = draw(vec![button(false)], &mut actions);
        let opened = released.platform_output.commands.iter().any(|cmd| {
            matches!(
                cmd,
                egui::OutputCommand::OpenUrl(url)
                    if url.url == crate::backend::DEVICE_LOGIN_URL && url.new_tab
            )
        });
        assert!(opened, "clicking the button must open the fixed device URL");
    }

    #[test]
    fn same_frame_cancel_click_beats_sign_in_approved_and_keeps_prior_session() {
        let dir = std::path::PathBuf::from("target")
            .join("test-auth")
            .join(format!("same-frame-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("auth.json");
        let prior = r#"{"oauth_token":{"access_token":"a1","refresh_token":"ref-prior"}}"#;
        let replacement = r#"{"oauth_token":{"access_token":"b1","refresh_token":"ref-new"}}"#;
        std::fs::write(&auth_path, prior).unwrap();

        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = App::new(Backend::offline_with_auth_path(
            "offline",
            auth_path.clone(),
        ));
        app.page = Page::Library;
        app.auth.attempt = 1;
        app.auth.status = AuthStatus::WaitingForCode {
            code: DeviceCode {
                user_code: "ABCD-EFGH".into(),
            },
            copied: false,
        };

        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        let draw = |app: &mut App, events| {
            let mut output = ctx.run_ui(frame(events), |ui| app.draw_frame(ui));
            output.textures_delta.clear();
            output
        };

        // Frame 1: locate the visible Cancel button and press the mouse on it.
        let drawn = draw(&mut app, vec![]);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("Cancel"))
            .and_then(|(_, node)| node.bounds())
            .expect("Cancel button is shown");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(&mut app, vec![egui::Event::PointerMoved(at), button(true)]);

        // Before the mouse-release frame runs, Google approves attempt 1 and
        // queues SignInApproved on the backend channel.
        app.backend
            .stage_approved_for_test(1, replacement.to_string());

        // Frame 2: both SignInApproved and the Cancel click release arrive in
        // the same frame. Cancel must win and leave the prior session intact.
        draw(&mut app, vec![button(false)]);
        assert_eq!(app.auth.status, AuthStatus::SignedOut);
        drop(app);
        assert_eq!(std::fs::read_to_string(&auth_path).unwrap(), prior);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_detail_pages_tracks_history_drops_stale_answers_and_caches_hits() {
        use crate::backend::{AlbumDetail, Detail, TrackRow};

        let mut app = App::new(Backend::offline("offline"));
        let album_a = Page::detail(DetailKind::Album, "A".into(), "In Rainbows".into());
        let album_b = Page::detail(DetailKind::Album, "B".into(), "OK Computer".into());

        app.apply(Action::Open(album_a.clone()));
        assert_eq!(app.page, album_a);
        assert_eq!(app.detail.current, Some(DetailLoad::Loading));
        assert_eq!(app.back, [Page::Home]);
        // Drain offline answer from request 1.
        let _ = app.backend.poll();

        // Navigate to B before A arrives: A's late response (request 1) is
        // ignored and never replaces B.
        app.apply(Action::Open(album_b.clone()));
        let _ = app.backend.poll();
        let loaded_a = Detail::Album(AlbumDetail {
            id: "A".into(),
            title: "In Rainbows".into(),
            subtitle: "Album · 2007".into(),
            artists: vec![],
            description: None,
            tracks: vec![TrackRow {
                id: "t1".into(),
                number: Some(1),
                title: "15 Step".into(),
                subtitle: String::new(),
                length: Some("3:57".into()),
            }],
        });
        app.handle(Event::DetailLoaded {
            request: 1,
            kind: DetailKind::Album,
            id: "A".into(),
            result: Ok(loaded_a),
        });
        assert_eq!(app.detail.current, Some(DetailLoad::Loading));

        let loaded_b = Detail::Album(AlbumDetail {
            id: "B".into(),
            title: "OK Computer".into(),
            subtitle: "Album · 1997".into(),
            artists: vec![],
            description: None,
            tracks: vec![],
        });
        app.handle(Event::DetailLoaded {
            request: 2,
            kind: DetailKind::Album,
            id: "B".into(),
            result: Ok(loaded_b.clone()),
        });
        assert_eq!(
            app.detail.current,
            Some(DetailLoad::Loaded(loaded_b.clone()))
        );

        // GoBack returns to A (not cached yet -> fetches), then GoForward
        // returns to B immediately from cache with no backend request.
        app.apply(Action::GoBack);
        assert_eq!(app.page, album_a);
        assert!(app.backend.poll().is_some());
        app.apply(Action::GoForward);
        assert_eq!(app.page, album_b);
        assert_eq!(app.detail.current, Some(DetailLoad::Loaded(loaded_b)));
        assert!(
            app.backend.poll().is_none(),
            "cached detail page should open without refetching"
        );
    }

    #[test]
    fn clicking_an_album_in_search_asks_to_open_its_detail_page() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut search = Search {
            typed: "radiohead".into(),
            query: "radiohead".into(),
            id: 1,
            kind: Kind::Albums,
            results: std::collections::HashMap::from([(
                Kind::Albums,
                Results::Loaded(vec![Row {
                    id: "MPREb_1".into(),
                    title: "In Rainbows".into(),
                    subtitle: "Album · Radiohead · 2007".into(),
                    length: None,
                }]),
            )]),
            focus: false,
        };
        let palette = Palette::dark();
        let mut actions = Vec::new();
        let frame = |events: Vec<egui::Event>| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            events,
            ..Default::default()
        };
        let draw = |search: &mut Search, events, actions: &mut Vec<Action>| {
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::search::show(ui, search, &palette, actions)
            });
            output.textures_delta.clear();
            output
        };
        let drawn = draw(&mut search, vec![], &mut actions);
        let tree = drawn
            .platform_output
            .accesskit_update
            .expect("accesskit is on");
        let bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some("In Rainbows"))
            .and_then(|(_, node)| node.bounds())
            .expect("album row is exposed by title");
        let at = egui::pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        let button = |pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        draw(
            &mut search,
            vec![egui::Event::PointerMoved(at), button(true)],
            &mut actions,
        );
        draw(&mut search, vec![button(false)], &mut actions);
        assert_eq!(
            actions,
            [Action::Open(Page::detail(
                DetailKind::Album,
                "MPREb_1".into(),
                "In Rainbows".into()
            ))]
        );
    }
}
