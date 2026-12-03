//! The app window's views. A view draws the state it is given and pushes what
//! the user asked for as an [`Action`]; the app applies actions after drawing,
//! so no view changes state while it is being drawn.
//
// The views-emit-actions pattern follows Spotifast (MIT), src/ui and src/app.rs.

pub mod auth;
pub mod player_bar;
pub mod search;
pub mod sidebar;

use crate::backend::Kind;

/// What the main view shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Home,
    Search,
    Library,
}

impl Page {
    pub fn title(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Search => "Search",
            Self::Library => "Library",
        }
    }
}

/// Something the user asked for while a view was drawn.
#[derive(Debug, PartialEq)]
pub enum Action {
    /// Show a page in the main view.
    Open(Page),
    /// Search for this text, starting with the open tab.
    Search(String),
    /// Open a tab of search results.
    SearchKind(Kind),
    /// Retry validating a saved Google sign-in after a transient failure.
    RetryAuthCheck,
    /// Begin Google device-code sign-in.
    StartSignIn,
    /// Stop waiting on an in-progress sign-in attempt.
    CancelSignIn,
    /// Mark the current device code as copied so the button confirms it.
    CodeCopied,
    /// Revoke the saved Google sign-in.
    SignOut,
}
