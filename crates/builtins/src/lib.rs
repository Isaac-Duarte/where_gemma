//! Built-in launcher providers shipped with `where-gemma`.

use where_gemma_plugin::Provider;

pub mod bookmarks;
pub mod calc;
pub mod repo;

pub use bookmarks::BrowserEnv;
pub use repo::RepoEnv;

/// Returns every built-in provider in display/prefix priority order.
pub fn all(repo_env: RepoEnv, browser_env: BrowserEnv) -> Vec<Box<dyn Provider>> {
    vec![
        Box::new(calc::Calculator),
        Box::new(repo::Repos::new(repo_env)),
        Box::new(bookmarks::Bookmarks::new(browser_env)),
    ]
}
