# where-gemma

Find files on Aurora Linux by describing them. A GPUI ([gpui-kit](https://crates.io/crates/gpui-kit))
launcher over a local index embedded with **EmbeddingGemma 2**, running in-process on
[aurora-lily](https://github.com/aurora-silicon/aurora-lily)'s Vulkan kernels. Inspired by
[DigUp](https://github.com/ARahim3/DigUp). Linux on Apple Silicon (aarch64) only for now.

Nothing leaves the machine: one SQLite file at `~/.local/share/where-gemma/index.db`.

## How it works

- **Indexer**: walks the folders in `~/.config/where-gemma/folders` (created with your XDG user
  dirs on first run), then follows changes with inotify. Hidden folders, build output and
  anything that looks like a key or credential are skipped.
- **Pieces**: text, markdown and code are cut into ~1500-char chunks (`L<line>`), PDFs per page
  (`p<n>`, via `pdftotext`), slides per slide, plus docx/xlsx/odt/odp/ods text.
- **Modalities**: EmbeddingGemma 2 puts text, images, audio and video in one space. Media is
  already extracted, waiting on lily: images as-is, PDF pages rendered as images (`pdftoppm`),
  video as a frame every 10 s plus audio, audio as 30 s windows every 25 s at 16 kHz mono
  (`ffmpeg`). A file type is indexed once `embed::supports` says lily can embed it; until then
  its files stay unrecorded, and each file stores the modality mask it was indexed with, so
  PDFs and videos are re-indexed when a new modality lands. Today lily embeds text.
- **Previews** show the image, the rendered PDF page, or the video frame at the hit, cached
  under `~/.cache/where-gemma/thumbs`.
- **Search**: the query (`task: search result | query: …`) is scored against a 256-d Matryoshka
  copy of every vector in RAM, the shortlist is reranked at the full 768-d from SQLite, and chunks
  containing every query word (FTS5) get a small boost. Best chunk per file wins.
- **Code** lives in its own index: start the query with `code:`.
- **Model**: loaded on first use, dropped after 3 idle minutes to free GPU memory.

## Use

```sh
where-gemma                  # open the launcher; run again to toggle it
where-gemma find "tax forms" # open the launcher with a query typed in
where-gemma index            # bring the index up to date once and exit
where-gemma search "dentist invoice from last spring"
where-gemma search "code: retry with exponential backoff"
where-gemma eval [DIR]       # recall@1/@5, MRR over DIR/corpus + DIR/queries.tsv (default evals/)
```

The checked-in `evals/` set (37 files, 31 reworded queries) scores recall@1 97%, MRR 0.984 (BF16 and
Q8_0 alike). It is too easy to separate prompt variants (`title: none` vs file name, code vs search
prompt all tie), so for tuning, write a `queries.tsv` over your own files and point `eval` at it.

Launcher keys: type to search, `↑/↓` select, `Enter` open, `Ctrl+Enter` reveal in Dolphin,
`Esc` close. Drop a file onto the launcher to find similar files.

**Global shortcut (KDE):** System Settings → Keyboard → Shortcuts → Add New → Command:
`where-gemma`, bound to `Ctrl+Shift+Space`. The second invocation toggles the running instance
over `$XDG_RUNTIME_DIR/where-gemma.sock`.

**Model:** link or copy a GGUF to `~/.local/share/where-gemma/embeddinggemma-2-BF16.gguf`, or
set `WHERE_GEMMA_MODEL`. BF16 is the default: on M5 it is both fastest in lily (no dequantization
before the cooperative-matrix units, ~14% more throughput than Q8_0) and lossless; Q8_0 or
UD-Q4_K_XL only save memory.

## Build

lily comes from git (`Isaac-Duarte/aurora-lily`, branch `feat/embeddinggemma2`). To build against
a local lily checkout instead, add a gitignored `.cargo/config.toml`:

```toml
[patch."https://github.com/Isaac-Duarte/aurora-lily"]
lily = { path = "/path/to/aurora-lily" }
```

GPUI needs fontconfig, wayland and xkbcommon headers, and lily needs `glslc`. On Aurora, build in
a toolbox:

```sh
toolbox run -c gpui-kit-build bash -lc 'GLSLC=/run/host/usr/bin/glslc cargo build --release'
```

Runtime tools: `pdftotext`, `pdftoppm`, `pdfinfo` (poppler-utils), `ffmpeg`, `unzip`,
`xdg-open`, `dbus-send`.

## Not yet

Tray icon with pause/resume, the full window (grid, filters), the XDG GlobalShortcuts portal,
opening PDFs/code at the matched page/line, and turning media on, which waits on lily's
multimodal API. `embed::Embedder::embed_parts` is the one place to wire it: proposed
`EmbeddingGemma2Model::supports(Modality)` and `embed(&[&[Part]], dims)` with
`Part::{Text(&str), Image(&Path), Audio(&[f32] /* 16 kHz mono */)}`. Video needs no part of its
own: it arrives as frames and audio windows.
