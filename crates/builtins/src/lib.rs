//! Built-in launcher providers shipped with `where-gemma`.

use where_gemma_plugin::Provider;

pub mod calc;

/// Returns every built-in provider in display/prefix priority order.
pub fn all() -> Vec<Box<dyn Provider>> {
    vec![Box::new(calc::Calculator)]
}
