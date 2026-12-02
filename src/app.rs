//! The app window: owns what the interface shows, draws it each frame, and
//! applies the actions the views asked for once drawing is done.

use eframe::egui;

use crate::theme::{self, Palette};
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
            let app = App::default();
            theme::apply(&cc.egui_ctx, &app.palette);
            Ok(Box::new(app))
        }),
    )
}

#[derive(Default)]
pub struct App {
    page: Page,
    palette: Palette,
    /// What the views asked for this frame, applied after drawing.
    actions: Vec<Action>,
}

impl App {
    fn apply(&mut self, action: Action) {
        match action {
            Action::Open(page) => self.page = page,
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
        egui::CentralPanel::default().frame(main).show(ui, |ui| {
            ui.heading(self.page.title());
        });
        self.apply_actions();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opening_a_page_shows_it_after_drawing() {
        let mut app = App::default();
        assert_eq!(app.page, Page::Home);
        app.actions.push(Action::Open(Page::Search));
        assert_eq!(app.page, Page::Home, "actions wait until drawing is done");
        app.apply_actions();
        assert_eq!(app.page, Page::Search);
        assert!(app.actions.is_empty());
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
