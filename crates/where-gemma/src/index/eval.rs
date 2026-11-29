//! Retrieval eval: index `DIR/corpus` into a scratch DB, run each `query<TAB>expected file name`
//! line of `DIR/queries.tsv`, and report recall@1, recall@5, MRR and the top-1 margin.
//! A `like:PATH` query (relative to DIR) searches by example with that file.

use std::path::Path;

use anyhow::{Context as _, Result};

use crate::app::Core;
use crate::index::indexer;

pub fn run(dir: &Path) -> Result<()> {
    let corpus = dir.join("corpus").canonicalize().context("DIR/corpus")?;
    let queries = std::fs::read_to_string(dir.join("queries.tsv")).context("DIR/queries.tsv")?;
    let scratch = std::env::temp_dir().join(format!("where-gemma-eval-{}", std::process::id()));
    let core = Core::open(&scratch.join("index.db"))?;
    // Index a copy: inside a git repository everything would land in the `code:` index.
    let copy = scratch.join("corpus");
    std::fs::create_dir_all(&copy)?;
    for entry in std::fs::read_dir(&corpus)? {
        let entry = entry?;
        std::fs::copy(entry.path(), copy.join(entry.file_name()))?;
    }
    indexer::run(&core.store, &core.embedder, &[copy], &core.control, false)?;

    let (mut n, mut top1, mut top5, mut rr, mut margin) = (0usize, 0usize, 0usize, 0f32, 0f32);
    for line in queries.lines().filter(|l| !l.trim().is_empty()) {
        let (query, want) = line.split_once('\t').context("query<TAB>file per line")?;
        let hits = match query.strip_prefix("like:") {
            Some(example) => core.search_like(&dir.join(example))?,
            None => core.search(query)?,
        };
        let rank = hits
            .iter()
            .position(|h| h.path.file_name().is_some_and(|f| f == want));
        n += 1;
        match rank {
            Some(0) => {
                top1 += 1;
                margin += hits[0].score - hits.get(1).map_or(0., |h| h.score);
            }
            Some(r) => {
                let got = hits[0]
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                println!("  #{:<3} {query:<55} top: {got}", r + 1);
            }
            None => println!("  miss {query:<55} want: {want}"),
        }
        if rank.is_some_and(|r| r < 5) {
            top5 += 1;
        }
        rr += rank.map_or(0., |r| 1. / (r + 1) as f32);
    }
    let _ = std::fs::remove_dir_all(&scratch);
    let pct = |x: usize| 100. * x as f32 / n.max(1) as f32;
    println!(
        "recall@1 {:.0}%  recall@5 {:.0}%  MRR {:.3}  top-1 margin {:.3}  ({n} queries)",
        pct(top1),
        pct(top5),
        rr / n.max(1) as f32,
        margin / top1.max(1) as f32
    );
    Ok(())
}
