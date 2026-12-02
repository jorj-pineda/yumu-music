//! The app window: owns what the interface shows, draws it each frame, and
//! applies the actions the views asked for once drawing is done.

use eframe::egui;

use crate::backend::{Backend, Event, Kind};
use crate::theme::{self, Palette};
use crate::ui::search::{Results, Search};
use crate::ui::{self, Action, Page};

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
            let app = App::new(Backend::new(cc.egui_ctx.clone()));
            theme::apply(&cc.egui_ctx, &app.palette);
            Ok(Box::new(app))
        }),
    )
}

pub struct App {
    page: Page,
    palette: Palette,
    search: Search,
    backend: Backend,
    /// What the views asked for this frame, applied after drawing.
    actions: Vec<Action>,
}

impl App {
    fn new(backend: Backend) -> Self {
        Self {
            page: Page::default(),
            palette: Palette::default(),
            search: Search::default(),
            backend,
            actions: Vec::new(),
        }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Open(page) => {
                self.search.focus = page == Page::Search;
                self.page = page;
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
        }
    }

    fn apply_actions(&mut self) {
        for action in std::mem::take(&mut self.actions) {
            self.apply(action);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Some(event) = self.backend.poll() {
            self.handle(event);
        }
        egui::Panel::bottom("player_bar")
            .exact_size(64.0)
            .show(ui, |ui| ui::player_bar::show(ui, &mut self.actions));
        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(220.0)
            .min_size(160.0)
            .max_size(360.0)
            .show(ui, |ui| ui::sidebar::show(ui, self.page, &mut self.actions));
        let main = egui::Frame::central_panel(ui.style()).fill(self.palette.window);
        egui::CentralPanel::default()
            .frame(main)
            .show(ui, |ui| match self.page {
                Page::Search => ui::search::show(ui, &mut self.search, &mut self.actions),
                page => {
                    ui.heading(page.title());
                }
            });
        self.apply_actions();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Row;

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
            let mut output =
                ctx.run_ui(input, |ui| ui::search::show(ui, &mut search, &mut actions));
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
            let mut output = ctx.run_ui(frame(events), |ui| {
                ui::sidebar::show(ui, Page::Home, actions)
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
}
