//! What the index and clipboard databases share: versioned migrations, and the record of which
//! model made their vectors.

use std::path::Path;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior};

use crate::index::embed::Identity;

/// The step to the next `PRAGMA user_version`. Change a schema by adding a step, never by
/// editing one that has shipped.
pub type Migration = fn(&Connection) -> Result<()>;

/// Runs the steps the database at `path` hasn't had, all or none. One written by a newer
/// where-gemma is refused before anything is written to it.
pub fn migrate(conn: &mut Connection, path: &Path, steps: &[Migration]) -> Result<()> {
    let version = |conn: &Connection| -> Result<usize> {
        let v = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            v <= steps.len(),
            "{} was written by a newer where-gemma (schema {v}, this one reads up to {}): update \
             where-gemma. The file is left as it is",
            path.display(),
            steps.len()
        );
        Ok(v)
    };
    let seen = version(conn)?;
    conn.execute_batch("PRAGMA journal_mode = WAL")?;
    if seen < steps.len() {
        // Immediate, and the version read again: another process may be doing the same.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for step in &steps[version(&tx)?..] {
            step(&tx)?;
        }
        tx.pragma_update(None, "user_version", steps.len())?;
        tx.commit()?;
    }
    Ok(())
}

/// Whether the vectors were made by another model or projector than `ours`. Nothing recorded (a
/// new database, or one from before the record) counts as the same.
fn differs(conn: &Connection, ours: &Identity) -> Result<bool> {
    let other = |key: &str, ours: &String| -> Result<bool> {
        let sql = "SELECT value FROM meta WHERE key = ?1";
        let recorded: Option<String> = conn.query_row(sql, [key], |r| r.get(0)).optional()?;
        Ok(recorded.is_some_and(|r| r != *ours))
    };
    Ok(other("model", &ours.model)?
        || match &ours.projector {
            Some(projector) => other("projector", projector)?,
            None => false,
        })
}

/// To call before vectors are written or compared.
pub fn same_model(conn: &Connection, ours: Option<&Identity>) -> Result<()> {
    if let Some(ours) = ours {
        anyhow::ensure!(
            !differs(conn, ours)?,
            "indexed with a different model: restart where-gemma to rebuild"
        );
    }
    Ok(())
}

/// Records `ours` as the model of the vectors, for a process that indexes. If another made them,
/// `forget` (SQL) first drops them; true if it did.
pub fn adopt(conn: &mut Connection, ours: &Identity, forget: &str) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = differs(&tx, ours)?;
    if changed {
        tx.execute_batch(forget)?;
        tx.execute("DELETE FROM meta WHERE key = 'projector'", [])?;
    }
    let record = "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)";
    tx.execute(record, ["model", &ours.model])?;
    // A projector that is gone stays on record, to tell a different one from it later.
    if let Some(projector) = &ours.projector {
        tx.execute(record, ["projector", projector])?;
    }
    tx.commit()?;
    Ok(changed)
}
