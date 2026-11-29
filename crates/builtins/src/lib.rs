//! Built-in launcher providers shipped with `where-gemma`.

use where_gemma_plugin::Provider;

pub mod calc;
pub mod repo;

pub use repo::RepoEnv;

/// Returns every built-in provider in display/prefix priority order.
pub fn all(repo_env: RepoEnv) -> Vec<Box<dyn Provider>> {
    vec![
        Box::new(calc::Calculator),
        Box::new(repo::Repos::new(repo_env)),
    ]
}
