# where-gemma v1 roadmap

Goal: a launcher people use every day, on battery, with good-quality Rust. Product decisions:
clone-and-install distribution, light indexing on battery, no OCR (EmbeddingGemma vision only),
tray + settings window in v1. Research: `docs/research/crates.md`,
`docs/research/desktop-and-power.md`.

Every workstream: load the `ponytail` skill, keep `cargo clippy` clean, keep `cargo test` and
`where-gemma eval` green, small focused commits.

## W1 Formats and extraction (`src/index/extract*`) — merged
- Split `src/extract.rs` into `src/extract/` by format family.
- `zip` + `quick-xml` for OOXML/ODF/EPUB (fixes entity and word-gluing bugs), `calamine` for
  spreadsheets, `mail-parser` for .eml/.mbox, hand-rolled HTML and .ipynb, `rtf-parser` (no default
  features), `kamadak-exif` + audio/video tags as searchable metadata text, `antiword`/`catppt`
  for legacy .doc/.ppt when installed.
- `pdftoppm` once per file, not per page; ffmpeg keyframes only for video.
- Owns `extract::heavy()` (the battery policy's "deferred" test).

## W2 Indexer and power (`src/index/indexer.rs`, `src/config/power.rs`) — merged
- UPower subscription (zbus) and the 4-state battery policy (Full, Light, LowPaused, UserPaused);
  Light skips `extract::heavy` files, a rescan flag catches up on AC.
- Indexer thread at nice 19 + `SCHED_IDLE`; pause without polling; `notify` 9, drop Access
  events, rescan on queue overflow; gitignore-aware walking with `ignore`.
- Batch small files into fewer embed calls.
- A control handle (status, user pause/resume) for the tray.

## W3 Desktop integration (after W2) — merged
- `where-gemma daemon`, systemd user unit, `make install` (binary, .desktop, icon, unit).
- `config.toml`, reverse-DNS app id, `ksni` tray (status, pause/resume, settings, quit),
  GlobalShortcuts portal via `ashpd`, launcher `OnDemand` focus + dismiss on focus loss,
  correct output for the top margin.

## W4 Settings window (after W3)
Folders, exclusions, shortcut, model path, battery policy; writes `config.toml`.

## W6 Media embedding (lily multimodal landed) — merged
Load the mmproj beside the model, make `embed::supports` real, map `Part::Image`/`Part::Audio`
to lily's multimodal inputs; PDFs, photos, audio and video re-index via `wanted_mask`.

## W7 GPU failure and memory safety — merged, GPU checks pending
Back off when the model or GPU is unavailable, load the projector only for media, release the
model 30 s after indexing. Not yet run against the model.

## W8 Instant, smooth querying — merged
Prewarm on open, keyword/name matches before semantic ones, stable results and preview while
typing, animated panel growth and progress line.

## W9 Open at the match — merged
PDF page, code line, audio/video timestamp.

## W5 Quality (any time)
`[lints]` table, CI on `ubuntu-24.04-arm` (lily from git), README refresh.
