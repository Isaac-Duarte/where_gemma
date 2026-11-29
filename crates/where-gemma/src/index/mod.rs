//! The index: walking and watching the folders, extraction, embedding, the store and the eval.

pub mod control;
pub mod dates;
pub mod embed;
pub mod eval;
pub mod extract;
pub mod filter;
pub mod indexer;
pub mod schema;
pub mod store;

/// Runs `f`, making a panic an error, so it costs one file or one model call rather than the
/// thread. A stack overflow or an abort still ends the process.
fn catching<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|panic| {
        let why = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str));
        Err(anyhow::anyhow!("panicked: {}", why.unwrap_or("no message")))
    })
}
