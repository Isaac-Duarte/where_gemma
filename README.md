# where-gemma

Find files on Aurora Linux by describing them, and start apps, settings pages and session actions
by name. A GPUI ([gpui-kit](https://crates.io/crates/gpui-kit))
launcher over a local index embedded with **EmbeddingGemma 2**, running in-process on
[aurora-lily](https://github.com/aurora-silicon/aurora-lily)'s Vulkan kernels. Inspired by
[DigUp](https://github.com/ARahim3/DigUp). Linux on Apple Silicon (aarch64) only for now.

Nothing leaves the machine: the index is one SQLite file at
`~/.local/share/where-gemma/index.db`. A newer version of where-gemma upgrades it in place; an older
one (from here on) refuses to start with a database from a newer one, and leaves it as it is.

![Semantic file search and preview](docs/screenshots/search.png)

| Multimodal image search (`images:` / `i:`) | App launcher & light theme |
|---|---|
| ![Multimodal image search grid](docs/screenshots/images.png) | ![App launcher in light theme](docs/screenshots/apps.png) |

## How it works

- **Indexer**: walks the `folders` in `~/.config/where-gemma/config.toml` (created with your XDG
  user dirs on first run), then follows changes with inotify. Hidden folders, build output,
  anything that looks like a key or credential, and your `exclude` patterns are skipped. The most
  recently modified files go first, in the first walk, in a catch-up after a pause and in a rebuild
  for a new model, so what you worked on lately is searchable soonest.
- **Files that can't be read** (too large, binary, corrupt, an unsupported format) are logged
  `skip` once and remembered. They are found by name, and by whatever was read of them before; a
  new one has no meaning or word matches. They are tried again when the file changes, when what the
  model can embed changes (the projector appears or goes), and after an update that changes the
  parsers. Failures that are the machine's (model or GPU unavailable, a failed model call, a tool
  missing, hung or killed, out of memory, a full disk, no permission, a database error) are never
  remembered.
- **Pieces**: text, markdown and code are cut into ~1500-char chunks (`L<line>`), PDFs per page
  (`p<n>`, via `pdftotext`), slides per slide, plus docx/xlsx/odt/odp/ods text.
- **Modalities**: EmbeddingGemma 2 puts text, images, audio and video in one space, so a text
  query finds a photo, a chart on a PDF page, a voice memo or a moment in a video. Images go in
  as they are (AVIF through `ffmpeg`; HEIC/HEVC can't be decoded on stock Aurora, so those keep
  only their metadata), PDF pages as rendered images (`pdftoppm`), video as a keyframe every
  10 s plus audio, audio as 30 s windows every 25 s at 16 kHz mono (`ffmpeg`). Media search
  needs the projector GGUF (`mmproj-*.gguf`) beside the model; without it everything is
  text-only. Each file stores the modality mask it was indexed with, so media files are
  re-indexed when the projector appears. Media work waits for AC power.
- **Previews** show why a result matched: the passage with your words marked (plain text and code
  with line numbers), the image, the rendered PDF page, or the video frame and the place in the
  recording. Renders are cached under `~/.cache/where-gemma/thumbs`; page counts, picture sizes and
  lengths are read from the file (`pdfinfo`, the image header, `ffprobe`) when you look at it, not
  stored. A page or frame that can't be rendered (an HEVC video on stock Aurora) isn't tried again
  until the file or the parsers change, or you delete that cache; the same machine failures as
  above don't count.
- **Search**: the query (`task: search result | query: …`) is scored against a 256-d Matryoshka
  copy of every vector in RAM, the shortlist is reranked at the full 768-d from SQLite, and chunks
  containing every query word (FTS5) get a small boost, as do files whose name has words starting
  with every query word. Best chunk per file wins. Name matches need no model, so they are listed
  first; keyword matches stand in for meaning matches when the model can't be used.
- **Files you use** win near-ties in the launcher. A file opened from it gets up to 0.02 added to
  its meaning score, halving every 14 days (the keyword boost is 0.08, the name boost 0.15, and
  `eval`'s best match leads the next by about 0.1), so nothing passes a match more than 0.02 better.
  Among name matches it can pass a name at most one character shorter. `search` and `eval` ignore
  what you have opened, and so do the word matches listed without the model.
- **Dates in plain words** rank files from those days higher and hide nothing ("dentist invoice
  from last spring", "notes from yesterday", "photos from March 2025", "receipt from two weeks
  ago", "trip in 2024"); `last:`, `after:` and `before:` are the strict way. A phrase counts after
  `from`, `in` or `during`: `today`, `yesterday`; `last` or `this` with `week` (from Monday),
  `month`, `year`, a month or a season; a month or season with a year; a year from 1990 on; or a
  month alone at the end of the query. Without one, only `<n> days/weeks/months/years ago` counts
  (`a`, `one` to `twelve`, or digits). Seasons are the northern ones by month (spring is March to
  May; winter 2025 runs into February 2026), and `last` means the latest one that is over. So
  "spring boot tutorial", "march madness", "may report", "yesterday lyrics" and "tax 2024
  checklist" search as before. The model, the keyword boost and name matches get the words without
  the phrase (all of them if nothing else is left). A file from those days gets 0.04 added, and
  among name and word matches comes first. 0.04 reorders files of one kind (alike invoices or
  photos are within about 0.03), and is less than the smallest lead of a right photo over a wrong
  one we measured (0.042; text leads by more), so an unrelated file from those days doesn't pass a
  clearly better match, nor does it a file named for your words. When the phrase is all you typed,
  or the other words fit any such file ("my photos from last summer", "videos from 2024"), files
  from those days come before all others instead. A file is from the date in its
  name when it has one (`PXL_20250314_…`, `IMG_20250314_…`, `Screenshot_20250314…`,
  `2025-03-14`, also with `_` or `.`; from 1990 and no later than two days after the file was
  last changed), else from when it was last changed: copied or synced photos keep the date in
  their name but not their modification time. Capture dates inside photos and videos aren't used.
  Only for files, images, audio and video: `code:` queries describe what code does, and the
  clipboard and `recent:` match words as they are.
- **Code** lives in its own index: source files and everything inside a git repository (READMEs,
  configs and images too). Start the query with `code:` (or `c:`).
- **One kind of media**: start the query with `images:` (`image:`, `i:`), `audio:` (`a:`) or
  `video:` (`videos:`, `v:`) to search only image, audio or video files outside the code index. A
  file is what its type says: a PDF's pages and a video's frames are not images.
- **Clipboard history (`cb:` / `clip:`):** watches the Wayland clipboard (`wl-paste --watch`) for
  copied text and screenshots, saves them privately under `~/.local/share/where-gemma/clipboard.db`
  (`0600` permissions, skipping password-manager / sensitive entries, private keys, and file URIs),
  and embeds them locally (images on AC power) for semantic lookup. Set `clipboard_history = false`
  to disable, or run `where-gemma clipboard clear` to wipe saved entries.
- **Recent files (`recent:`):** indexed files by when you last opened them from the launcher or
  changed them, newest first. Words after it narrow by name (the start of a word) or text (all in
  one passage), matched as words rather than meaning, and the inline filters work
  (`recent: ext:pdf in:Taxes`; dates filter by modification time). Code files show only once opened
  from here. Files opened elsewhere count only when that changes them.
- **Search history and saved searches:** `↑` on an empty bar brings back the last query a result
  was used from; `↑` again, while the selection is still at the top and the text unchanged, the one
  before (the newest 50 are kept). `Ctrl+K` → **Pin search** saves the query in the field; pinned
  ones head the `/` palette, `Enter` puts one back in the field, and `Ctrl+K` → **Unpin search**
  removes it. These, and when files were opened, are in
  `~/.local/share/where-gemma/searches.toml` (`0600`).
- **Listening before opening:** on an audio or video result, `Space` plays the sound from the
  matched time (no window, with `ffplay`) once you have moved the selection with the arrows or a
  click since last typing; until then `Space` types a space. `Ctrl+Space`, or a click on the bar
  under the preview, always toggles. Playback stops when you toggle it, select something else, edit
  the query or close the launcher. If `Ctrl+Space` is also what opens the launcher (see
  **Shortcut**), the desktop takes it first: use `Space` or the click.
- **Model**: the model loads on the first semantic search (or when the indexer needs it), the projector on the first image or audio; both are
  dropped to free GPU memory 3 minutes after a search, or 30 s after the indexer is done. The
  journal logs each load and unload. If the GPU can't hold the model, indexing waits (1 min,
  doubling to 30) and resumes where it left off.
- **Changing the model:** the databases record which model made their vectors, by the weights every
  quantization stores alike, so BF16, Q8_0 and UD-Q4_K_XL of one model, or the same file moved or
  renamed, keep the index. A different model (or projector) rebuilds it when the app next starts (or
  on `where-gemma index`): every file is embedded again, and so is the clipboard history. Meanwhile
  name and word matches cover everything as before, and meaning matches only what has been embedded
  again. A missing or unreadable model file changes nothing. `search` with a model other than the
  recorded one refuses meaning search. A model file replaced while the app runs isn't loaded until a
  restart. (A fine-tune that leaves the norms untouched, such as merged LoRA, is not told apart:
  delete `index.db` after swapping one in.)

## Apps

Type part of an app's name and an **Apps** group with up to three matches appears above the files;
`Enter` starts the selected one. An app is selected by default only when its name, or a word in it,
starts with what you typed. Apps found only by their generic name or keywords ("web browser") are
listed but leave the selection on the first file, and one letter, a comment or the middle of a word
lists none. Start the query with `programs:` (`program:`, `apps:`, `app:`, `p:`) to see only apps,
all of them alphabetically until you type more; there comments and parts of words match too. Apps
you start from here come first among equal matches (counted in
`~/.local/share/where-gemma/launches.toml`).

- **Which apps:** the desktop entries in `applications/` under `XDG_DATA_HOME` and `XDG_DATA_DIRS`
  (Flatpak exports included), as KDE's menu picks them: yours override the system's, and hidden,
  `NoDisplay`, other-desktop and missing (`TryExec`) ones are left out. Names, descriptions and
  keywords follow your language. Installs and removals show the next time the launcher opens.
- **Icons:** from the icon theme set in KDE, what it inherits, and `hicolor`; SVG and PNG.
- **Starting:** over D-Bus for apps that ask for it, else their `Exec` line (never through a shell).
  Terminal apps open in KDE's default terminal (Konsole unless you chose another).
- **Restarts:** a program where-gemma runs for you (an app's `Exec` line, a result's viewer or
  editor, a page or terminal from a plugin) is moved into a systemd scope of its own before it runs,
  so restarting where-gemma closes neither it nor anything it starts. (Apps started over D-Bus were
  never part of it.) If systemd takes over a second to move it, the program starts anyway and is
  moved when systemd gets to it; processes it started before then close with where-gemma.

## Settings and session actions

They are typed like an app's name, share the three rows above the files with apps (an app comes
first among equal matches), and need at least three letters. `Enter` means one by default only when
its name starts with what you typed: a later word ("time" for **Date & Time**, "down" for **Shut
Down**) or a keyword lists it and leaves the selection on the first file. They have no prefix, and
`programs:` lists apps only.

- **System Settings pages:** the installed modules KDE offers to search
  (`X-KDE-AliasFor=systemsettings` desktop entries), with names in your language and the keywords
  and description from each module's plugin ("wifi", "resolution", "microphone"). All the words of
  a query must be in the name and one keyword. Phone-only and X11-only modules are left out.
  `Enter` opens the page.
- **Session actions:** **Lock** and **Sleep** (also "suspend") happen at once. **Restart**
  ("reboot"), **Shut Down** ("shutdown", "power off") and **Log Out** ("logout", "sign out") only
  open KDE's own prompt, which asks before anything happens. There is no hibernate. What you typed
  for one is not kept in the search history, so `↑` can't bring it back under `Enter`.

Window switching is a KRunner thing where-gemma does not do.

## Plugins

- **Web search (`:s` / `:search`, `:g`, `:ddg`, `:gh`, `:yt`, `:w` / `:wiki`, `:mdn`, `:arch`):**
  quick browser search shortcuts plus a fallback row at the bottom of unscoped results for your
  default search engine. `Enter` opens the search in your default browser; `Ctrl+Enter` copies the
  URL. Set `search_engine = "ddg"` (or `"off"` to disable the fallback) and add or override engines
  with `[[search_engines]]` (`name`, `prefix`/`prefixes`, `url` with `{}`) in `config.toml`.
- **Browser bookmarks and history (`:web` / `:bookmarks`):** searches the titles and addresses in
  your local Firefox, Zen, LibreWolf, Waterfox, Chrome, Chromium, Brave, Edge, Vivaldi and Helium
  profiles, Flatpaks included. Every word must appear; bookmarks come before history, newest first.
  `Enter` opens the page in your default browser; `Ctrl+Enter` or `Ctrl+K` copies the URL. Nothing
  is read until you use `web:`, and a browser's own files are never opened by SQLite or changed:
  each database (with its log) is copied into a private directory under `$XDG_RUNTIME_DIR`, read
  and deleted, and what was read stays in memory until the source changes. History is the newest
  20,000 pages of each profile.
- **Built-in calculator (`=` / `calc:`):** math, percentages (`18% of 240`),
  hex/binary/octal literals (`0x1a00`, `255 to hex`), and unit conversions (`42 lb to kg`,
  `72 F to C`, `1 GiB to MiB`, `1.5 h to min`) work directly as you type or behind `=` / `calc:`.
  `Enter` copies the answer; `Ctrl+Enter` copies the full equation.
- **Git repository switcher (`repo:` / `repos:` / `r:`):** lists git repositories and worktrees
  under your indexed folders with branch, remote, and latest commit. `Enter` opens the repo in
  your editor; `Ctrl+Enter` opens a terminal there; `Ctrl+K` offers folder, path, and remote URL
  actions. Built-ins live in `crates/builtins/` (`where-gemma-builtins`) and implement the shared
  `where-gemma-plugin` (`crates/plugin-api/`) protocol.
- **External plugins:** drop a directory under `~/.config/where-gemma/plugins/<name>/` with a
  `plugin.toml` (`name`, `prefixes`, optional `unscoped = true`, `mode = "worker"` or `"oneshot"`,
  `exec = [...]`, optional `timeout_ms`) and an executable speaking NDJSON lines over stdio.
  External workers start lazily on demand, never block the UI thread (150 ms query timeout by
  default), and exit automatically after 60 s idle so they cost zero CPU on battery. A plugin
  starts a program by returning a `launch` or `open` action; one its own process starts stays in
  where-gemma's service and closes with it. See `examples/plugins/quick-uuid/` for a working example.

## Install

Build (see [Build](#build)), then install into `~/.local` and start it at every login:

```sh
make install          # PREFIX=~/.local by default; DESTDIR stages elsewhere
systemctl --user daemon-reload && systemctl --user enable --now where-gemma.service
```

`make install` puts the binary in `~/.local/bin`, the app entry
(`io.github.Isaac_Duarte.WhereGemma.desktop`) and its icon in `~/.local/share`, a Dolphin
service menu (right-click a file → **Find similar files**), and the systemd user unit
`where-gemma.service`, which runs `where-gemma daemon` after the graphical session starts and
restarts it on failure. Logs: `journalctl --user -u where-gemma`. `make uninstall` removes it all
(disable the unit first).

**Model:** link or copy a GGUF to `~/.local/share/where-gemma/embeddinggemma-2-BF16.gguf`, set
`model` in the config, or set `WHERE_GEMMA_MODEL`. BF16 is the default: on M5 it is both fastest
in lily (no dequantization before the cooperative-matrix units, ~14% more throughput than Q8_0)
and lossless; Q8_0 or UD-Q4_K_XL only save memory.
For media search, keep an `mmproj` GGUF in the same directory as the model (a symlinked model is
resolved first, so beside its target). Switching to a different model rebuilds the index (see
**Changing the model** under [How it works](#how-it-works)).
Without a model file the app still starts: it searches what is already indexed by name and words,
and the launcher offers **Choose model file…**, which saves the choice and starts the app over.
`index`, `search` and `eval` refuse to run.

**Shortcut:** on first start, KDE asks you to confirm `Ctrl+Space` for "Open where-gemma" (change
it there, or later in System Settings → Keyboard → Shortcuts). It needs the installed `.desktop`
file; without it the shortcut is skipped and logged, and you can bind the `where-gemma` command
yourself as before.

**In place of KRunner:** where-gemma does not take KRunner's keys. In System Settings → Keyboard →
Shortcuts, remove the ones you want (by default `Alt+Space`, `Alt+F2` and the `Search` key) from
**KRunner** and add them to **Open where-gemma** (or to a `where-gemma` command shortcut).

**Tray:** the tooltip shows the indexing state (Full / Light on battery / Paused on battery / Paused
until plugged in / Off until 18:00 (schedule) / Snoozed until 18:30 / Paused, and progress with the
time left). A left-click opens the launcher; a right-click opens the app's own menu under the icon:
the state in large type, Search, Pause/Resume indexing, Snooze (30 min / 1 h / 3 h), Effort (Low /
Medium / High, with a line saying what a pick does now, and **Use schedule** to undo one made during
a block), Settings… and Quit. Pause, snooze and effort keep the menu open. `↑/↓` or `Tab` move between
rows, `←/→` within Snooze and Effort, `Enter` picks; `Esc`, a click elsewhere off the bar or a second
right-click closes it. The icon stays Active: bars like Waybar hide Passive items entirely, which
would leave no way to pause or quit.

**Settings:** the tray menu's **Settings…** opens a window with the tabs **Folders** (folders with
their file counts, and exclusions; **Locate…** points a missing folder at where it went),
**Indexing** (effort; when to index: plugged in only and the schedule; battery levels) and
**General** (model, theme, shortcut). `Ctrl+Tab` moves between them. Nothing changes until
**Apply**, which covers all three, names the tabs with changes, and takes effect at once (the model
at the next start); if it refuses something, it opens that tab and marks the field. A removed
folder, a new exclusion or a folder located elsewhere leaves the index right away, so adding it back
means indexing it again. Apply rewrites only what you changed in
`~/.config/where-gemma/config.toml` (an old `folders` file is migrated once):

```toml
folders = ["~/Documents", "~/Downloads"]   # indexed recursively
exclude = ["node_modules", "*.iso", "/home/me/Downloads/old"]   # gitignore-style
model = "~/models/embeddinggemma-2-BF16.gguf"
effort = "medium"                          # low, medium (default) or high
battery_full_above = 80                    # percent: on battery, indexing is light below this
battery_pause_below = 20                   # percent: on battery, indexing stops below this
plugged_in_only = false                    # true: index nothing while on battery
clipboard_history = true                   # false: disable Wayland clipboard history
theme = "dark"                             # dark (default), light or system

[[schedule]]                               # any number, below every setting above
from = "22:00"                             # local time, every day; may cross midnight
to = "08:00"
effort = "high"                            # off, low, medium or high
```

Hand edits apply on restart: `systemctl --user restart where-gemma`.

**Theme** (`theme`, or **General** in Settings): the launcher, tray menu and settings window are
dark unless set to `light`, or to `system` to follow the desktop's colour scheme. A value that is
none of these reads as dark. The text is IBM Plex, built into the binary (`assets/fonts`, SIL Open
Font License).

**Effort** sets how hard indexing works the machine. After each model call, medium rests as long
as the call took, and low three times as long (at most 60 s at once), also sending smaller text
batches; high never rests. Searches and `eval` are always full speed. Change it in the tray
menu, which applies at once, or in Settings.

**Only when plugged in** (`plugged_in_only`, off by default; a switch in Settings) indexes nothing at all on battery. Files changed meanwhile are picked up on AC, and
searching works either way.

**Snooze** (tray menu) pauses indexing for 30 minutes, 1 or 3 hours, then resumes by itself;
Resume ends it early. A restart forgets it. Pause and snooze come before the battery rules, those
before the schedule, and the schedule before the normal `effort`.

The **schedule** sets the effort, or turns indexing off, by time of day; outside its blocks `effort`
applies, and where blocks overlap the first one wins. Edit it in Settings (a 24-hour strip shows the
day; a block that loses time to an earlier one says so; **Move up** or `Alt+↑/↓` reorders, and a
removed block can be undone) or as `[[schedule]]` tables at the end of the file. A block that makes
no sense is reported and skipped.
During a block, picking an effort in the tray, or Resume during an off block, wins until that block
ends (and isn't saved). Clock times in the app follow the system's 12- or 24-hour form (`LC_TIME`;
in KDE, the Time region setting, from the next login), and either form can be typed; `config.toml`
is 24-hour. A schedule never makes indexing run when Pause or the battery says no, `where-gemma
index` ignores it, and searching is never affected. After a suspend, a block that started or ended
meanwhile takes effect within a minute.

## Use

```sh
where-gemma                  # toggle the launcher (starts the app if it isn't running)
where-gemma daemon           # run resident (indexer, tray, shortcut) without opening the launcher
where-gemma find "tax forms" # open the launcher with a query typed in
where-gemma similar FILE     # open the launcher with files similar to FILE
where-gemma index            # bring the index up to date once and exit
where-gemma search "dentist invoice from last spring"
where-gemma search "code: retry with exponential backoff"
where-gemma search "images: dog on a beach"   # up to 200 for images: and video:, else 40
where-gemma search "p: fire"  # installed apps, without the model or index; "p:" lists them all
where-gemma search "r: gemma" # git repositories under indexed folders ("r:" lists all)
where-gemma search "recent: ext:pdf" # files lately opened or changed, newest first
where-gemma search "web: rust" # browser bookmarks and history
where-gemma search "cb: screenshot of receipt" # search saved clipboard text & images ("cb:" lists recent)
where-gemma clipboard clear  # wipe saved clipboard history
where-gemma search "= 1280 * 1.75"  # built-in calculator & unit conversions (or any plugin prefix)
where-gemma eval [DIR]       # recall@1/@5, MRR over DIR/corpus + DIR/queries.tsv (default evals/)
```

The checked-in `evals/` set (37 files, 31 reworded queries) scores recall@1 97%, MRR 0.984 (BF16 and
Q8_0 alike). It is too easy to separate prompt variants (`title: none` vs file name, code vs search
prompt all tie), so for tuning, write a `queries.tsv` over your own files and point `eval` at it.

`evals/media.sh` is the media check (KDE wallpapers plus generated audio, video and PDFs; needs
`ffmpeg`, `magick`, `espeak-ng`): 17/17 queries at rank 1, including four search-by-example ones.

**Launcher:** matching apps, settings pages and session actions come first (see [Apps](#apps) and
[Settings and session actions](#settings-and-session-actions)), then file-name matches under **Names** (at most three) and stay where they
are; meaning matches fill in under them. The right pane shows why the selected file matched, and the
footer says what `Enter` will do with it. `images:` and `video:` show a **grid** of thumbnails
instead (up to 200, video tiles with the matched moment and its time), and the footer names the
selected file. Thumbnails are made off the UI thread for what is on or near the screen; a file that
can't be drawn (HEIC on stock Aurora) shows its name. Like KRunner, the launcher closes when you
click elsewhere. With
nothing wrong the bar is just the field; while indexing, paused or waiting it says so at the right.

| Key | Does |
|---|---|
| `↑/↓`, `Ctrl+P/N` | Select; in the grid, by row |
| `↑` on an empty bar | Recall recent searches, newest first |
| `Space` / `Ctrl+Space` | On audio or video: play from the match, or stop (`Space` once the selection was moved) |
| `←/→` | In the grid with the caret at the end of the text: next or previous tile (`←` only once you have moved the selection since typing). Otherwise they move the caret |
| Click | Open; in the grid, select (double-click opens) |
| `Enter` | Open, at the match (or stepped match) when the app can; on an app, launch it |
| `Ctrl+Enter` | Show the file in Dolphin |
| `Ctrl+K` | Actions menu (*Copy file*, *Copy matched passage*, *Copy path*, *Find similar*, *Exclude from index*, *Pin search*) |
| `Alt+←/→`, `Ctrl+[/]` | Step through top matching pages, lines, or timestamps in the selected file (or click `<` / `>`) |
| `Ctrl+C` / `Ctrl+Shift+C` | Copy image (for image files) or copy file (`text/uri-list`); `Ctrl+Shift+C` always copies the path |
| `Ctrl+V` | Paste a clipboard image (or file) to search for visually similar files |
| `Tab` | Files similar to the selected one (or autofill in the `/` palette) |
| `:` (or click `:`) | Command & prefix autofill palette with clickable examples; `:` mid-query autofills filters |
| `ext:`/`type:`, `-ext:`/`-type:`, `in:`, `-in:`, `last:`, `after:`, `before:` | Inline filters and exclusions with live value autofill (e.g. `ext:pdf,md -in:archive last:7d`); filter-only queries list newest first without the GPU |
| `:code` `:c`, `:images` `:i`, `:audio` `:a`, `:video` `:v`, `:programs` `:p`, `:cb` `:clip`, `:recent`, `:repo` `:r`, `:web`, `:s` `:g` `:ddg` `:gh` `:yt` `:w` `:mdn` `:arch` | At the start (with space or Tab/Enter): search only that (becomes a chip) |
| `Backspace` on an empty field | Remove the chip, back to the search before |
| `Esc` | Dismiss palette, remove the chip, else close |

To search by example from outside, right-click a file in Dolphin → **Find similar files**, or drop
a file on the launcher. Every command but `daemon` talks to the running instance over
`$XDG_RUNTIME_DIR/where-gemma.sock`.

**Open at the match:** `Enter` opens the file in your default app for its type (System Settings →
Default Applications), at the matched place when that app has a way to be told:

| Match | Apps that jump to it |
|---|---|
| PDF page | Okular; Firefox, Brave, Chrome and Chromium (not their Flatpaks) |
| Audio and video time | mpv, VLC |
| Line in code, text and markdown | Zed, VS Code and VSCodium, Kate, KWrite |

Any other app (Dragon, Elisa and Haruna included), and slides, sheets and chapters, open the file
from the start. With no default app at all, an installed one from the table is used. They start
outside where-gemma's service (see **Restarts** under [Apps](#apps)).

Code files are never run by `Enter`: they open in an editor (your text editor when the type's
default app can't jump to a line), or are only shown in the file manager.

## Build

lily comes from git (`aurora-silicon/aurora-lily`); `Cargo.lock` pins the commit. To build against
a local lily checkout instead, add a gitignored `.cargo/config.toml`:

```toml
[patch."https://github.com/aurora-silicon/aurora-lily"]
lily = { path = "/path/to/aurora-lily" }
```

GPUI needs fontconfig, wayland and xkbcommon headers, and lily needs `glslc`. On Aurora, build in
a toolbox:

```sh
toolbox run -c gpui-kit-build bash -lc 'GLSLC=/run/host/usr/bin/glslc cargo build --release'
```

Runtime tools: `pdftotext`, `pdftoppm`, `pdfinfo` (poppler-utils), `ffmpeg`, `ffplay`, `unzip`,
`xdg-open`, `xdg-mime`, `gio`, `busctl`, `dbus-send`, `wl-copy`, `wl-paste` (wl-clipboard), `konsole` (terminal apps),
`systemsettings` and `kcmshell6` (settings pages).

## Not yet

A full window with filters beyond the prefixes.
