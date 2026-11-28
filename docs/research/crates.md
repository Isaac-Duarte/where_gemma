# Crate research: extraction, infrastructure, quality

Date: 2026-11-28. Versions and release dates come from `https://crates.io/api/v1/crates/<name>`.
"+N crates" means the number of crates the dependency adds to **this** `Cargo.lock`, measured with
`cargo tree -e normal` in a scratch copy of the manifest. This matters because gpui-kit already pulls
854 locked crates, and many candidates are among them.

Lens: fewest dependencies, smallest complete solution, battery first. When a crate is already
compiled into the binary, using it is free. A process spawn costs about 2 ms (`unzip`) to 13 ms
(`pdftotext` startup), measured on this M-series machine. That is small next to a GPU embedding
call, so a spawn is only worth removing when it happens per page or per slide, not once per file.

## Recommendations

| Area | Pick | Why | Weight |
|---|---|---|---|
| ZIP containers | `zip@9.9.0`, `default-features = false, features = ["deflate-flate2-zlib-rs"]` | Today a pptx spawns `unzip` once per slide plus one listing call, and every container is reparsed per entry. The crate opens the file once and also unlocks EPUB, ODF, archive listings and iWork previews. calamine and rbook already require zip 9. | +4 (zip, typed-path, constant_time_eq, zlib-rs) |
| XML text | `quick-xml@0.42.0` | The hand-rolled stripper has real bugs (see §2). quick-xml is the crate calamine and rbook already use. | +1 (its only dependency, memchr, is already locked) |
| PDF text | Keep the `pdftotext` CLI | Best correctness of all the options, one spawn per file. No pure-Rust crate matches it. hayro has no text extraction. | 0 |
| PDF page render | Keep `pdftoppm`, but call it **once per file** instead of once per page | Today it spawns per page and reparses the PDF each time (~56 ms per page). hayro@0.9.0 is the pure-Rust fallback if you ever drop poppler. | 0 (hayro would be +25) |
| Spreadsheets | `calamine@0.38.0` | xlsx, xlsm, xlsb, xls and ods with sheets and cells. Today only `sharedStrings.xml` is read, which loses numbers, sheet names and cell order. | +12 incl. zip and quick-xml (+7 beyond them) |
| EPUB | Hand-roll on zip + quick-xml | ~30 lines: container.xml → OPF spine → XHTML. `epub` is GPL-3.0. `rbook@0.7.13` is the fallback (+1 beyond zip and quick-xml). | 0 |
| HTML | Hand-roll (the same stripper, skipping `<script>`/`<style>`) | Today raw tags get embedded. html2text pulls html5ever. | 0 (html2text: +8) |
| Email | `mail-parser@1.0.2` | Robust MIME, HTML-to-text body, mbox iterator. | +3 |
| RTF | `rtf-parser@0.5.0`, **`default-features = false`** | The default `jsbindings` feature pulls wasm-bindgen (+12). | +1 |
| Legacy .doc/.ppt | `antiword` / `catppt` CLI when installed, otherwise skip | Both are installed on this Aurora 44 machine. No maintained pure-Rust Word-binary parser exists. | 0 |
| Jupyter | `serde_json` (already locked via gpui) | Index cell sources, skip outputs. | 0 |
| EXIF (dates, GPS, camera) | `kamadak-exif@0.6.2` | Pure Rust, one dependency, reads JPEG, TIFF, HEIF, PNG and WebP. Stored as **text**, it makes photos searchable today. | +2 |
| Audio decode | Keep the `ffmpeg` CLI | symphonia + rubato is +29 crates and still has no Opus decoder. Stream the output instead of buffering 20 minutes. | 0 (+29) |
| Video frames | Keep the `ffmpeg` CLI, decode **keyframes only** | `fps=1/10` decodes every frame of the video. ffmpeg-next means linking libav and tracking its ABI. | 0 |
| Images / thumbnails | `image@0.25.10` (already compiled by gpui, with webp, gif, tiff, bmp and more) | Transcode for lily, which decodes only PNG and JPEG, and make thumbnails. | 0 |
| Type detection | Extension + the existing NUL-byte sniff | `infer` only helps files with no extension. | 0 (infer: +2) |
| Directory walk | Keep the `std::fs` recursion, add a `CACHEDIR.TAG` skip | 15 lines that work. Parallel walking hurts battery. `ignore` is already locked if you want gitignore support for the code index. | 0 |
| File watching | `notify@9.0.0` (upgrade from 8.2.2) | 9.x stops abandoning a recursive watch when one directory fails and fixes inotify queue overflow on large trees. The release is one week old: lock it. | +2 (notify 9, xxhash-rust; gpui-component keeps its own 8.2.2) |
| Logging | Keep `eprintln!` (journald captures stderr) | When you want gpui's internal logs: `tracing-subscriber@0.3.23` (tracing is already locked). | 0 (+6) |
| Errors | `anyhow@1.0.105` (as now), no thiserror | It's a binary: nobody matches on the error types. | 0 |
| Config / XDG paths | Keep the plain `folders` file and the hand-rolled XDG lookup | Move to TOML only once there are several settings (`toml@1.2.3`, +3). | 0 |
| D-Bus | `zbus` 5 (already locked via ashpd/accesskit, 5.19.0) | For UPower signals and FileManager1, if you want to replace the `dbus-send` spawn. | 0 |
| Tray | `ksni@0.3.8`, `default-features = false, features = ["async-io", "blocking"]` | Built on zbus ^5, which is shared with gpui. The default feature pulls tokio. | +3 |
| Global shortcut portal | `ashpd@0.13.13` + `global_shortcuts` | The same version gpui-kit uses. 0.14.3 moves to zbus 6 and would add a second ashpd. | 0 (0.14: +1) |
| Battery state | Hand-roll: read `/sys/class/power_supply/*/{type,online}` | `macsmc-ac` (type Mains) shows `online=1` here. `upower_dbus` is stuck on zbus 3 (2023) and `battery` is dead (2020). | 0 |
| Lints / fmt / CI | Small curated `[lints]` set; no `rustfmt.toml`; CI on `ubuntu-24.04-arm` that clones lily to the relative path | See §10. | 0 |

## 1. ZIP containers: `zip` vs the `unzip` CLI

- [zip 9.9.0](https://crates.io/crates/zip), released 2026-11-28, MIT, 367M downloads. The default
  features pull AES, bzip2, lzma, zstd, ppmd, deflate64 and zopfli (a compressor). Turn defaults
  off and use `deflate-flate2-zlib-rs`: OOXML, ODF and EPUB only need stored and deflate entries.
- Cadence ([changelog](https://github.com/zip-rs/zip2/blob/master/CHANGELOG.md)): majors 5→9
  between Sep 2025 and Oct 2026, then nine 9.x minors in seven weeks. Rely on `Cargo.lock` and
  expect a major bump about twice a year. The 9.x line contains hardening fixes (a read past the
  declared size now errors, an OOM fix for huge declared sizes, symlink fixes on extract).
- Cost today: `pptx()` runs `unzip -Z1` and then one `unzip -p` per slide. Each call rereads the
  central directory (~2.3 ms per call measured, so a 60-slide deck takes 61 spawns and about
  140 ms). docx, xlsx and odt take one spawn each. The crate opens the file once and inflates
  entries in-process.
- Guard against zip bombs: check `ZipFile::size()` against a cap and read through `.take(cap)`.
- `rc-zip@5.4.1` (sans-io) is less used and adds nothing here.
- **Verdict: zip.** The `unzip` runtime tool goes away.

## 2. XML text: quick-xml vs the hand-rolled stripper

Bugs in the current `xml_text`:
- `&amp;lt;` decodes to `<` instead of `&lt;`, because `&amp;` is replaced first.
- Numeric entities (`&#8217;`, `&#x2019;`) are never decoded.
- Line breaks only match exact tag text, so `<w:br w:type="page"/>`, `<a:br/>` (pptx),
  `<text:line-break/>`, `<text:tab/>` and `<text:s text:c="3"/>` (ODF spaces) glue words together.
- Spreadsheet cells (`</c>`, `</table:table-cell>`) get no separator. calamine makes this moot for
  sheets.
- CDATA is not handled.

[quick-xml 0.42.0](https://crates.io/crates/quick-xml) (2026-08-22, MIT, 587M downloads) is a
streaming pull parser that depends only on memchr. It decodes entities via `unescape`/`decode`, and
you match on `local_name()`, so attributes and namespaces stop mattering. 0.41 is already locked
through wayland-scanner, but only at build time. calamine and rbook pin 0.42, so pick 0.42.
roxmltree 0.21 is also locked (via usvg), but it builds a DOM of the whole file: more RAM for a
large `document.xml`.

**Verdict: quick-xml.** The replacement is about as long as the current function and fixes every
case above. Keep the existing test and add cases for entities and breaks that carry attributes.

## 3. PDF text and page rendering

| Option | Version / date | Text | Render | Weight | Notes |
|---|---|---|---|---|---|
| poppler CLIs (current) | poppler-utils 26.01 (Fedora 44) | excellent | excellent | 0 crates, system package (present on this install) | ~13 ms `pdftotext` startup; ~56 ms per page for `pdftoppm -scale-to 1024` |
| [pdfium-render](https://crates.io/crates/pdfium-render) | 0.9.6, 2026-11-21 | excellent | excellent | +5 crates, **plus libpdfium.so**, which Fedora doesn't package (you'd ship bblanchon's ~6 MB aarch64 build) | Chrome's engine, loaded via libloading |
| [poppler-rs](https://crates.io/crates/poppler-rs) | 0.26.0, 2026-02-21 | excellent | via cairo | +10 (the glib/gio/cairo binding stack) | libpoppler-glib is present, but the binding stack compiles slowly and is GObject-heavy |
| [hayro](https://github.com/LaurenzV/hayro) | 0.9.0, 2026-11-02 | **none** (render-only; `hayro-interpret` exposes a `Device`, no text API) | good: 1,600+ PDF regression suite, "most correct Rust renderer"; misses knockout groups and CMYK blending | +25 (vello_cpu, skrifa, fearless_simd…), embeds fonts and cmaps by default | API still settling, MSRV 1.92 |
| [pdf_oxide](https://github.com/yfedoseev/pdf_oxide) | 0.3.78, 2026-09-08 | claims 99.5% parity with PyMuPDF (self-run, no poppler comparison) | undocumented | ~40 required dependencies (brotli, nom, regex, chrono, taffy, uuid, env_logger…) | single maintainer, promotional README, 19 language bindings |
| [lopdf](https://crates.io/crates/lopdf) + [pdf-extract](https://crates.io/crates/pdf-extract) | 0.47.0 / 0.12.1 | weak: pdf-extract pins the old lopdf 0.42 and passes 91.5% in pdf_oxide's own corpus | none | moderate | known to fail on real-world fonts and encodings |

Fixes in the current approach that matter more than any crate:
- `pdf_pages()` calls `render_page()` once per page, so up to 200 `pdftoppm` spawns, each
  reparsing the PDF. Use one `pdftoppm -png -scale-to 1024 -f 1 -l N file outprefix` call, which
  writes `outprefix-01.png`… Rename the files like `frames()` does.
- Drop the `pdfinfo` spawn: the number of form feeds in the `pdftotext` output already gives the
  page count, and the text runs first anyway.
- Uncertainty: `-layout` keeps tables aligned, but it pads multi-column pages with runs of spaces
  and interleaves the columns line by line. The default (reading order) is often better for
  embeddings. A/B test it with `where-gemma eval` on real PDFs before changing it.

**Verdict: keep poppler.** Batch the rendering. Revisit hayro (rendering only) when it reaches 1.0
or if poppler ever goes missing from the base image.

## 4. Further formats

| Format | Pick | Notes |
|---|---|---|
| EPUB | hand-roll (zip + quick-xml) | `META-INF/container.xml` → OPF `<spine>` → XHTML through the HTML stripper; `loc` = `ch N`. [epub 2.1.6](https://crates.io/crates/epub) is **GPL-3.0-or-later**. [rbook 0.7.13](https://crates.io/crates/rbook) (Apache-2.0, 2026-11-13, 88k downloads, so young) if spine edge cases bite. |
| RTF | [rtf-parser 0.5.0](https://crates.io/crates/rtf-parser) without default features | 2026-11-09, MIT, 361k downloads. Uncertain how robust it is on TextEdit/Word RTF (`\'xx`, `\uN`, `{\*\…}` destinations). Test with real files and fall back to a hand-written control-word stripper if it fails. |
| HTML / XHTML / saved pages | hand-roll | Reuse the stripper. Drop `<script>`, `<style>` and `<head>` content, turn `</p>`, `<br>` and `</li>` into newlines, decode entities. [html2text 0.17.4](https://crates.io/crates/html2text) is better, but costs +8 (html5ever). |
| Email `.eml` / `.mbox` | [mail-parser 1.0.2](https://crates.io/crates/mail-parser) | Stalwart, 2026-11-23, Apache-2.0/MIT, MSRV 1.98. `body_text(0)` converts HTML parts to text. Has an mbox reader. Subject/From/Date go into the first piece. [mailparse 0.19.0](https://crates.io/crates/mailparse) (+4, 0BSD) is the simpler alternative. Thunderbird's maildir/mbox files live in hidden dirs, which are skipped anyway. |
| Jupyter `.ipynb` | serde_json | `cells[].source` (markdown and code). Skip `outputs` (base64 images). Today .ipynb isn't indexed at all. |
| xlsx/xlsm/xlsb/xls/ods | [calamine 0.38.0](https://crates.io/crates/calamine) | 2026-11-02, MIT, 20M downloads. `loc` = sheet name. It loads a whole sheet into RAM, so cap the file size (~20 MB) and the number of rows. Its zip dependency forces the `deflate` feature, which pulls zopfli (+1 compressor you never use). |
| .doc / .ppt | `antiword` (fall back to `catdoc`) / `catppt` CLI | Both are installed here (`antiword-0.37`, `catdoc-0.95`, Fedora packages). Whether they're in the Aurora base image or were layered isn't verified. Skip the format when the tool is missing. `cfb@0.16.0` + a hand-parsed Word piece table is ~150 lines: not worth it. |
| Apple iWork (.pages/.numbers/.key) | zip: extract `preview.jpg` / `QuickLook/Thumbnail.jpg` as an image | Modern iWork bodies are Snappy-compressed protobuf (IWA), so there's no practical text path. Image only, once lily embeds images. |
| LaTeX, BibTeX | plain text (already) | Add `bib`, `sty` and `cls` to `TEXT`. |
| Subtitles | plain text (already srt, vtt) | Add `ass`/`ssa`. Also extract a video's embedded subtitle stream as text: `ffmpeg -i f -map 0:s:0 -f srt -`, one cheap spawn, searchable **today**. |
| CSV/TSV, JSON/YAML/TOML/INI | plain text (already) | Fine as is. Big CSV/JSON hits the 8 MB cap, and only the start is meaningful anyway. |
| Source code | plain text (already) | Add `kts`, `m`, `mm`, `r`, `jl`, `pl`, `ps1`, `tf`, `proto`, `gradle` and `Makefile`/`Dockerfile` (they have no extension, so match by name). |
| SVG | quick-xml for `<text>`/`<title>`/`<desc>`; render via resvg (already locked, 0.45/0.46) for the image modality | Cheap text today. |
| Archives | `.zip`: member names as text (central directory only, cheap) | tar.gz needs full decompression. sevenz-rust2 pulls lzma and more. unrar has a non-free licence. Skip all three. |
| Image metadata | [kamadak-exif 0.6.2](https://crates.io/crates/kamadak-exif) | 2026-11-05, BSD-2-Clause, one dependency. Write "Photo taken 2024-05-12 14:03, iPhone 15, GPS 40.71 N 74.00 W" as a text piece. A date is also worth its own column for filters later. Reverse geocoding would need an offline gazetteer: skip. |
| Audio/video tags | `ffprobe -show_entries format_tags -of json` (serde_json) | Title, artist, album, comment as text, searchable **today**. lofty 0.25.5 would add crates for the same thing. |
| Missing and common | `.key`/`.pages` (above), `.vcf`/`.ics` (plain text; already readable if added to `TEXT`), `.gpx`/`.kml` (XML), `.webloc`/`.desktop`/`.url` (text), `.fb2` (XML ebook) | All of these are one-line additions to `TEXT` or reuse the XML stripper. |

**Metadata-as-text is the cheapest big win.** lily embeds text now, and EXIF, audio tags,
embedded subtitles and iWork/SVG text are all text. Photos, music and video become partly
searchable months before media embedding lands. Note that `indexable()` gates on the file's
modality, so these files need a text path (for example, `wanted_mask` gains a text bit for media).

## 5. Audio and video

- [symphonia 0.6.1](https://crates.io/crates/symphonia) (2026-08-13, MPL-2.0) + [rubato 5.1.0](https://crates.io/crates/rubato) / audioadapter 5.0.0: +29 crates. The
  [README](https://github.com/pdeljanov/Symphonia) still marks **Opus** and HE-AAC as "in work or
  not started". mp3, aac and isomp4 are off by default. The CPU cost per file is about the same as
  ffmpeg's. The only saving is one spawn per file.
- [ffmpeg-next 9.1.0](https://crates.io/crates/ffmpeg-next) (WTFPL wrapper, links LGPL libav*):
  only +2 crates, but it needs `ffmpeg-devel` headers in the toolbox and in CI, and you have to
  track libav's ABI across Fedora updates. In return you get in-process frames, which buys nothing
  for 1 frame every 10 s.
- **Verdict: keep the ffmpeg CLI**, and fix how it's called:
  - Video: `fps=1/10` makes ffmpeg decode every frame of the file (100k+ frames for an hour of
    4K). Decode keyframes only: `-skip_frame nokey -i f -vf "select='isnan(prev_selected_t)+gte(t-prev_selected_t\,10)',scale=768:-2" -fps_mode vfr`,
    or seek per timestamp with `-ss` before `-i`. Both are orders of magnitude less CPU.
  - Audio: read `stdout` incrementally into 30 s windows (resolves the existing `shortcut:`) instead
    of holding 77 MB.
  - Add `-threads 1` and run extraction at idle priority (`nice -n 19` / `ioprio`, or
    `SCHED_IDLE` on the indexer thread via libc, which is already locked).
- **Surprise, platform:** Aurora 44 ships `ffmpeg-free 8.1.3` with **no HEVC decoder**. H.264 goes
  only through `libopenh264` (Constrained Baseline and Main; 10-bit or interlaced files fail), and
  `libheif` has no HEVC plugin. iPhone `.heic` photos and HEVC `.mov` videos can't be decoded at
  all on a stock install. AV1/AVIF (dav1d), VP9, Opus, AAC (incl. fdk) and JPEG XL work. For HEIC
  and HEVC files, plan on filename + EXIF/tags text only.

## 6. Image decode and thumbnails

- `image 0.25.10` (2026-03-10) is **already compiled into the binary** by gpui-pre, with bmp, dds,
  exr, gif, hdr, ico, jpeg, png, pnm, qoi, tga, tiff, webp and rayon. Adding it as a direct
  dependency costs 0 crates. Use the same features, or `default-features = false`, which gpui then
  unifies anyway.
- [zune-image 0.5.0](https://crates.io/crates/zune-image): 152k downloads, would add a parallel
  stack. No.
- lily decodes only PNG and JPEG (png 0.18 + zune-jpeg 0.5, per lily's `Cargo.toml`). webp, gif,
  bmp, tiff, avif and heic in `IMAGE` therefore need transcoding before `Part::Image` reaches lily:
  - Through `image` for webp, gif, bmp and tiff.
  - Through `ffmpeg` for avif and jxl.
  - heic can't be decoded (§5).

  Better: propose that lily's multimodal API take RGB8 pixels plus dimensions as well as a path, to
  avoid a PNG re-encode.
- Thumbnails: `image::open(p)?.thumbnail(512, 512)` saved as JPEG into the existing `thumbs_dir`.
  This also fixes previews for formats gpui can't draw (avif, heic: fall back to a placeholder).

## 7. File type detection

Extension mapping plus the existing NUL-in-first-8-KB check covers personal files.
[infer 0.22.0](https://crates.io/crates/infer) (+2, MIT) and
[file-format 0.29.0](https://crates.io/crates/file-format) (0 deps) only help with files that have
no extension or the wrong one. A cheaper fallback is to treat a failed extractor as plain text, so
for example an `.xls` that is really HTML/CSV still gets indexed. **Verdict: no crate.**

## 8. Walking and watching

- Walk: the current recursion is single-threaded and doesn't follow symlinks, which is right for
  battery. [ignore 0.4.35](https://crates.io/crates/ignore) is already locked (via rust-i18n's
  build-time chain) and would add `.gitignore` awareness. That helps the `code:` index skip
  generated files the hard-coded list misses. But the watcher path would also need the matcher, so
  it's not a drop-in. Cheap middle ground: skip any directory containing `CACHEDIR.TAG` (the
  standard cache marker), one extra `exists()` per directory, and add `.git`-less build dirs as
  they show up. walkdir 2.5.1 is also locked, but it buys nothing over the 15 lines.
- Watch: [notify 9.0.0](https://crates.io/crates/notify) (2026-11-21, MSRV 1.91;
  [changelog](https://github.com/notify-rs/notify/blob/main/notify/CHANGELOG.md)) fixes exactly the
  daily-driver failure modes:
  - A recursive watch is no longer abandoned when one subdirectory fails; failures are reported.
  - Large recursive registrations no longer overflow the inotify queue.
  - New nested subdirectories are picked up.
  - Renames are reported from `MODIFY_NAME` alone.

  The breaking changes (`watched_paths`, the `Error` constructors, non-exhaustive enums) don't touch
  this code, which only uses `recommended_watcher`, `watch` and `RecursiveMode`. gpui-component
  keeps notify 8.2.2, so you'd have two copies (+2 crates). notify-debouncer-full 0.8 isn't needed:
  the 1.5 s hand-rolled debounce is fine.
- Watch limits: here `max_user_watches = 540480` (the kernel scales it with RAM) and
  `max_user_instances = 256`. One watch per directory. Handling:
  - Count directories during the walk.
  - When `watch()` returns an error (or `ErrorKind::MaxFilesWatch`), keep that root on a periodic
    rescan (e.g. every 30 min, on AC only) and print the `sysctl fs.inotify.max_user_watches` hint
    once.
  - fanotify would avoid per-directory watches but needs `CAP_SYS_ADMIN`: out.

## 9. App infrastructure

- **Logging:** `eprintln!` reaches the journal when Plasma launches the app as a systemd scope.
  gpui-kit logs through `tracing` (locked, 0.1.44). If you want those messages:
  [tracing-subscriber 0.3.23](https://crates.io/crates/tracing-subscriber) with
  `fmt, env-filter` (+6). env_logger 0.11.12 is +4, but wouldn't capture tracing events without a
  bridge.
- **Errors:** anyhow 1.0.105 (2026-11-23). thiserror 2.0.21 is already locked, but a binary
  doesn't need typed errors.
- **Config / XDG:** the `folders` file and the hand-rolled `XDG_*` lookup are already written and
  correct. `dirs` 7.0.0 (2026-09-05), `directories` 6.0.0 and `etcetera` 0.11.0 all work. dirs 6 is
  already locked (build-time only). Not worth a change. When settings grow (battery policy,
  excluded folders): `toml@1.2.3` (+3) with serde (locked).
- **D-Bus:** zbus **5.19.0** is the version to share. ashpd 0.13, accesskit_unix, oo7 and ksni all
  use zbus 5. zbus 6.5.0 is locked too (via notify-rust). Use the blocking API from the indexer
  thread.
- **Tray:** [ksni 0.3.8](https://crates.io/crates/ksni) (2026-11-26, Unlicense) speaks
  StatusNotifierItem natively, which is what Plasma uses. Turn default features off to avoid tokio.
  Uncertainty: check that the `blocking` feature pairs with `async-io` in 0.3.8's docs before
  wiring it.
- **Global shortcut:** [ashpd](https://crates.io/crates/ashpd) **0.13.13** with `global_shortcuts`.
  gpui-kit already compiles 0.13.13 with `async-io, file_chooser, inhibit, open_uri, secret,
  settings, wayland`. 0.14.3 (2026-11-21) moves to zbus 6. Uncertainty: for unsandboxed apps,
  xdg-desktop-portal identifies the app through the host Registry portal / `.desktop` file. A
  missing or unmatched desktop file is the usual reason `BindShortcuts` fails on KDE. Ship a
  `.desktop` file first.
- **Battery:** read `/sys/class/power_supply/*/type == "Mains"` → `online`. Re-check before each
  heavy job (an occasional read is cheap, so no signal is needed). If you later want instant
  reaction to unplugging, subscribe to UPower's `OnBattery` `PropertiesChanged` with zbus 5. Also
  available for free: `ashpd` `power_profile_monitor`, which reports power-saver mode (worth
  honouring too). Avoid [upower_dbus 0.3.2](https://crates.io/crates/upower_dbus) (2023, zbus 3)
  and [battery 0.7.8](https://crates.io/crates/battery) (2020). starship-battery 0.12.0 is
  maintained, but it's a cross-platform IOKit/sysfs abstraction you don't need.

## 10. Quality standards

**Lints.** Measured on this tree: default clippy reports **1** warning. `-W clippy::pedantic -W
clippy::nursery` reports **52**, mostly noise:
- casts: 12, by design with i64 SQLite and f32 vectors
- `doc_markdown` 5, `missing_const_for_fn` 5, `map_unwrap_or` 5, `missing_errors_doc` 4
- `semicolon_if_nothing_returned` 3, `option_if_let_else` 2
- `significant_drop_tightening` 2 (a nursery lint with false positives), `wildcard_imports` 1
  (gpui's prelude)

Enable the default groups plus a handful of lints, chosen by name:

```toml
[lints.rust]
unsafe_code = "deny"            # none today; a future SCHED_IDLE/pre_exec gets a local #[expect(unsafe_code, reason = "...")]

[lints.clippy]
dbg_macro = "warn"
todo = "warn"
allow_attributes_without_reason = "warn"
needless_pass_by_value = "warn"       # 1 real hit today
needless_pass_by_ref_mut = "warn"     # 2 real hits today
assigning_clones = "warn"             # 2 hits: clone_from reuses the allocation
redundant_closure_for_method_calls = "warn"
or_fun_call = "warn"                  # 2 hits
```

Don't enable whole `pedantic`/`nursery`/`restriction` groups, and skip `unwrap_used`: gpui code
legitimately unwraps. Enforce in CI with `-D warnings`, not with `#![deny(warnings)]` in source.

**rustfmt:** none needed. With `edition = "2024"`, `cargo fmt` already uses `style_edition = 2024`.
A `rustfmt.toml` is only worth it to copy lily's `max_width = 88` if you want the two repos to
match.

**CI (GitHub Actions).** Linux arm64 standard runners have worked in **private** repos too since
2026-01-29 ([changelog](https://github.blog/changelog/2026-01-29-arm64-standard-runners-are-now-available-in-private-repositories),
2 vCPU). lily is a path dependency, and a Cargo feature can't hide it: Cargo still reads optional
path dependencies to build the lockfile. Two options:
1. Smallest: clone lily to the same relative path. From `/home/runner/work/where_gemma/where_gemma`,
   `../../../aurora/src/aurora-lily` is `/home/runner/aurora/src/aurora-lily`. Pin a SHA in the
   workflow. The lily repo (`Isaac-Duarte/aurora-lily`) is public.
2. More reproducible: `lily = { git = "https://github.com/Isaac-Duarte/aurora-lily", rev = "…" }`
   in `Cargo.toml`, plus a local override in `~/.cargo/config.toml`:
   `[patch."https://github.com/Isaac-Duarte/aurora-lily"] lily = { path = "…" }`.

```yaml
name: ci
on: [push, pull_request]
jobs:
  check:
    runs-on: ubuntu-24.04-arm
    steps:
      - uses: actions/checkout@v4
      - run: |
          git init /home/runner/aurora/src/aurora-lily && cd $_
          git fetch --depth 1 https://github.com/Isaac-Duarte/aurora-lily "$LILY_SHA" && git checkout FETCH_HEAD
        env: { LILY_SHA: "<pin>" }
      - run: sudo apt-get update && sudo apt-get install -y glslc libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libfontconfig-dev libvulkan-dev
      - uses: dtolnay/rust-toolchain@stable
        with: { components: "clippy, rustfmt" }
      - uses: Swatinem/rust-cache@v2
      - run: cargo fmt --check
      - run: cargo clippy --all-targets --locked -- -D warnings
      - run: cargo test --locked
```

Uncertainties:
- The exact apt package list GPUI needs on Ubuntu: start from the README's list and add what the
  first run asks for.
- Ubuntu 24.04's `glslc` may be too old for lily's cooperative-matrix shaders. lily's `build.rs`
  already drops optional extensions that glslc can't compile.
- The runner has no GPU. Any test that loads the model must be `#[ignore]` (or skip when `embed`
  finds no Vulkan device).

**Testing patterns** (no new seams):
- Keep the unit tests in each module (the current style).
- Add `tests/fixtures/` with tiny hand-made docx, pptx, odt, xlsx, epub, eml, rtf and pdf files, and
  assert on `extract::pieces` text and `loc`. This is the regression net for the extractor rework.
- `Store` tests against an in-memory SQLite with fake vectors.
- `where-gemma eval` stays the quality gate for anything that changes ranking. Run it locally,
  since it needs the GPU.

Don't add an `Embedder` trait just for mocking. The pure parts are where the bugs are.

**Module layout:** the flat seven-file layout is right for about 5k lines. Once the new formats
push `extract.rs` past ~800 lines, split it by cost class: `extract/{mod.rs` (dispatch, `chunk`,
lists), `office.rs` (zip, XML, epub, calamine, mail), `pdf.rs`, `media.rs` (ffmpeg, image, exif)`}`.
No registry or plugin trait: a `match` on the extension stays the dispatch.

## Format support matrix

Cost class covers extraction only (embedding cost scales with piece count on top).
- cheap: in-process, or one spawn, less than ~20 ms
- medium: whole-file parse or decode, bounded by caps
- heavy: rendering or decoding media, deferred to AC power

| Format | Extractor | Modality | Cost |
|---|---|---|---|
| txt md rst org adoc tex bib log ini vcf ics desktop | `fs::read` + `chunk` | text | cheap |
| csv tsv json yaml toml xml gpx kml | `fs::read` (8 MB cap) | text | cheap |
| source code (`code:` index) | `fs::read` | text | cheap |
| srt vtt ass/ssa | `fs::read` | text | cheap |
| html htm xhtml | stripper (skips script/style) | text | cheap |
| ipynb | serde_json (cell sources) | text | cheap |
| docx | zip + quick-xml | text | cheap |
| pptx, odp | zip + quick-xml, per slide | text | cheap |
| odt, fb2 | zip/quick-xml | text | cheap |
| rtf | rtf-parser | text | cheap |
| eml | mail-parser | text | cheap |
| doc / ppt | antiword / catppt CLI (if installed) | text | cheap |
| zip | zip (member names only) | text | cheap |
| svg | quick-xml text nodes; resvg render | text; image | cheap; medium |
| xlsx xlsm xlsb xls ods | calamine (size/row caps) | text | medium |
| epub | zip + quick-xml, per spine item | text | medium |
| mbox | mail-parser mbox iterator | text | medium |
| pdf (text) | `pdftotext` (one spawn) | text | medium |
| pdf (pages) | one `pdftoppm` per file | image | heavy |
| jpg png | as is | image | cheap (embed is the cost) |
| webp gif bmp tiff | `image` → PNG/RGB | image | medium |
| avif jxl | ffmpeg (dav1d, libjxl) | image | medium |
| heic | **no decoder on Aurora** (ffmpeg-free/libheif lack HEVC) | none | — |
| photos, any format: EXIF date/camera/GPS | kamadak-exif | text | cheap |
| key pages numbers | zip → `preview.jpg` | image | cheap |
| mp3 m4a wav flac ogg opus aac: tags | ffprobe | text | cheap |
| mp3 m4a wav flac ogg opus aac: audio | ffmpeg → 16 kHz mono f32, streamed | audio | heavy |
| mp4 mkv webm mov avi: tags, embedded subtitles | ffprobe / `ffmpeg -map 0:s:0 -f srt` | text | cheap |
| mp4 mkv webm mov avi: frames | ffmpeg, keyframes every 10 s | image | heavy |
| mp4 mkv webm mov avi: audio | ffmpeg | audio | heavy |
| HEVC video (iPhone .mov) | **no decoder on Aurora** | text (tags) only | — |
| tar.gz 7z rar | skipped | — | — |

## Not checked

- No crate was compiled or run against real files. The "+N crates" counts come from the lockfile
  resolution only.
- rtf-parser robustness, the zip 9.9.0 API (released today) and ksni's `blocking` feature are
  unverified in practice.
- Whether poppler-utils, antiword and catdoc are in the Aurora base image or were layered on this
  machine.
- Whether Aurora's `ffmpeg-free` build ever gains HEVC (RPM Fusion's `ffmpeg` swap or
  `libheif-freeworld` would fix HEIC/HEVC, but that's a user choice).
