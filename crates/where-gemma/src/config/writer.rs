//! What the settings window shows and changes, and the writer that puts it into config.toml
//! keeping the comments.

use std::io::Read as _;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context as _;
use ignore::gitignore::GitignoreBuilder;
use toml_edit::{DocumentMut, Item, Table};

use super::triggers::{self, COMMANDS, Triggers};
use super::{
    BUILTIN_SKIPS, Effort, Folder, Row, ThemeChoice, from_text, get, model_file, path, schedule,
};

/// What the settings window shows and changes, as written in the file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub folders: Vec<Folder>,
    pub exclude: Vec<String>,
    /// `BUILTIN_SKIPS` walked after all.
    pub unskip: Vec<String>,
    /// Empty for the default model.
    pub model: String,
    pub effort: Effort,
    pub full_above: u8,
    pub pause_below: u8,
    pub plugged_in_only: bool,
    pub schedule: Vec<Row>,
    pub theme: ThemeChoice,
    /// The commands whose triggers aren't the built-in ones.
    pub triggers: Triggers,
}

/// The settings in the file as it is on disk now. An error if it doesn't parse, so that a broken
/// file is never written over.
pub fn read() -> anyhow::Result<Settings> {
    parse(&std::fs::read_to_string(path())?)
}

fn parse(text: &str) -> anyhow::Result<Settings> {
    let config = from_text(text)?;
    let limits = config.limits();
    Ok(Settings {
        effort: config.effort(),
        full_above: limits.full_above as u8,
        pause_below: limits.pause_below as u8,
        plugged_in_only: limits.plugged_in_only,
        schedule: config.rows(),
        theme: config.theme(),
        triggers: config.read_triggers(),
        model: config.model.unwrap_or_default(),
        folders: config.folders,
        exclude: config.exclude,
        unskip: config.unskip,
    })
}

/// The setting `check` refused.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Field {
    Levels,
    /// A place in `Settings::schedule`.
    Block(usize),
    /// A place in `Settings::exclude`.
    Pattern(usize),
    /// A place in `Settings::folders`, for a rule that makes no sense.
    Folder(usize),
    /// A folder's place, and the place of its pattern in its `exclude`.
    FolderPattern(usize, usize),
    /// A place in `Settings::unskip`.
    Unskip(usize),
    Model,
    /// A place in `COMMANDS`.
    Trigger(usize),
}

/// Rejects what would break the next start or silently do nothing, saying which field it is.
pub fn check(old: &Settings, new: &Settings) -> Result<(), (Field, anyhow::Error)> {
    let levels = || {
        anyhow::ensure!(
            new.full_above <= 100 && new.pause_below <= 100,
            "the battery levels are whole numbers from 0 to 100"
        );
        anyhow::ensure!(
            new.pause_below < new.full_above,
            "the pause level must be below the full-speed level"
        );
        Ok(())
    };
    levels().map_err(|e| (Field::Levels, e))?;
    for (i, row) in new.schedule.iter().enumerate() {
        row.block()
            .with_context(|| format!("schedule block {}", i + 1))
            .map_err(|e| (Field::Block(i), e))?;
    }
    let mut patterns = GitignoreBuilder::new("/");
    for (i, p) in new.exclude.iter().enumerate() {
        patterns
            .add_line(None, p)
            .with_context(|| format!("bad exclude pattern {p:?}"))
            .map_err(|e| (Field::Pattern(i), e))?;
    }
    for (i, f) in new.folders.iter().enumerate() {
        let rules = || {
            anyhow::ensure!(f.depth != Some(0), "{}: depth starts at 1", f.path);
            anyhow::ensure!(
                f.kinds.contains(&true),
                "{}: pick a kind of file to index",
                f.path
            );
            Ok(())
        };
        rules().map_err(|e| (Field::Folder(i), e))?;
        for (j, p) in f.exclude.iter().enumerate() {
            patterns
                .add_line(None, p)
                .with_context(|| format!("bad exclude pattern {p:?} in {}", f.path))
                .map_err(|e| (Field::FolderPattern(i, j), e))?;
        }
    }
    if let Some(i) = new
        .unskip
        .iter()
        .position(|u| !BUILTIN_SKIPS.contains(&u.as_str()))
    {
        let why = anyhow::anyhow!(
            "{:?} isn't a built-in skip; those are {}",
            new.unskip[i],
            BUILTIN_SKIPS.join(", ")
        );
        return Err((Field::Unskip(i), why));
    }
    // A model that can't be opened would keep the app, and this window, from starting.
    let model = || {
        let model = model_file(&new.model);
        anyhow::ensure!(model.is_absolute(), "give the model's full path");
        let mut magic = [0; 4];
        std::fs::File::open(&model)
            .and_then(|mut f| f.read_exact(&mut magic))
            .with_context(|| format!("can't read the model {}", model.display()))?;
        anyhow::ensure!(&magic == b"GGUF", "{} isn't a GGUF model", model.display());
        Ok(())
    };
    if new.model != old.model {
        model().map_err(|e| (Field::Model, e))?;
    }
    if new.triggers != old.triggers {
        // shortcut: external plugins' prefixes aren't known here; a scope trigger wins over one.
        let taken = triggers::plugin_prefixes(get().web_search());
        if let Some((name, why)) = triggers::faults(&new.triggers, &taken).into_iter().next() {
            let at = COMMANDS.iter().position(|(n, _)| *n == name).unwrap_or(0);
            return Err((Field::Trigger(at), anyhow::anyhow!(why)));
        }
    }
    Ok(())
}

/// Writes what differs between `old` and `new` into the file as it is on disk now, leaving the
/// rest alone, so a change made meanwhile (the tray's effort) isn't undone.
pub fn write(old: &Settings, new: &Settings) -> anyhow::Result<()> {
    edit(&path(), |doc| change(doc, old, new))
}

/// Sets one top-level `key` in the config file, leaving everything else alone.
pub fn save_key(key: &str, value: impl Into<toml_edit::Value>) -> anyhow::Result<()> {
    edit(&path(), |doc| set(doc, key, value.into()))
}

/// One write at a time: the settings window writes off the UI thread, and writers share a
/// temp file.
static WRITING: Mutex<()> = Mutex::new(());

/// Rewrites `file` through `change`; a file that doesn't parse is left alone.
fn edit(file: &Path, change: impl FnOnce(&mut DocumentMut)) -> anyhow::Result<()> {
    let _writing = WRITING.lock().unwrap();
    // Through a symlink, so the rename doesn't replace it. A missing file stays missing: one
    // holding only a setting or two would list no folders.
    let file = file.canonicalize().context("no config file")?;
    let mut doc: DocumentMut = std::fs::read_to_string(&file)?
        .parse()
        .context("the file isn't valid TOML")?;
    change(&mut doc);
    let tmp = file.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string())?;
    std::fs::rename(tmp, file)?;
    Ok(())
}

fn change(doc: &mut DocumentMut, old: &Settings, new: &Settings) {
    if new.folders != old.folders {
        set_list(
            doc,
            "folders",
            &old.folders,
            &new.folders,
            |f| &f.path,
            Folder::value,
        );
    }
    let plain = |s: &String| -> toml_edit::Value { s.as_str().into() };
    if new.exclude != old.exclude {
        set_list(
            doc,
            "exclude",
            &old.exclude,
            &new.exclude,
            String::as_str,
            plain,
        );
    }
    if new.unskip != old.unskip {
        set_list(
            doc,
            "unskip",
            &old.unskip,
            &new.unskip,
            String::as_str,
            plain,
        );
    }
    if new.model != old.model {
        if new.model.is_empty() {
            doc.remove("model");
        } else {
            set(doc, "model", new.model.as_str().into());
        }
    }
    if new.effort != old.effort {
        set(doc, "effort", new.effort.name().into());
    }
    if new.full_above != old.full_above {
        set(doc, "battery_full_above", i64::from(new.full_above).into());
    }
    if new.pause_below != old.pause_below {
        set(
            doc,
            "battery_pause_below",
            i64::from(new.pause_below).into(),
        );
    }
    if new.plugged_in_only != old.plugged_in_only {
        set(doc, "plugged_in_only", new.plugged_in_only.into());
    }
    if new.schedule != old.schedule {
        set_schedule(doc, &old.schedule, &new.schedule);
    }
    if new.theme != old.theme {
        set(doc, "theme", new.theme.name().into());
    }
    if new.triggers != old.triggers {
        set_triggers(doc, &old.triggers, &new.triggers);
    }
}

/// Writes the commands whose triggers went from `old` to `new` into the `triggers` table, in
/// place; the others, and comments, stay.
fn set_triggers(doc: &mut DocumentMut, old: &Triggers, new: &Triggers) {
    if doc.get("triggers").and_then(Item::as_table_like).is_none() {
        set(doc, "triggers", toml_edit::InlineTable::new().into());
    }
    let Some(table) = doc["triggers"].as_table_like_mut() else {
        return;
    };
    for (name, _) in COMMANDS {
        let (was, now) = (old.get(name), new.get(name));
        if was == now {
            continue;
        }
        let Some(now) = now else {
            table.remove(name);
            continue;
        };
        let mut value: toml_edit::Value = now.iter().collect::<toml_edit::Array>().into();
        if let Some(old) = table.get(name).and_then(Item::as_value) {
            *value.decor_mut() = old.decor().clone();
        }
        table.insert(name, Item::Value(value));
    }
}

/// Edits, removes, adds and reorders `[[schedule]]` tables as the rows went from `old` to `new`.
/// Blocks the window doesn't show (bad ones), and any changed by hand meanwhile, stay as they are.
fn set_schedule(doc: &mut DocumentMut, old: &[Row], new: &[Row]) {
    let disk = parse(&doc.to_string()).map_or_else(|_| Vec::new(), |s| s.schedule);
    let item = doc.entry("schedule").or_insert(Item::None);
    let tables = std::mem::take(item)
        .into_array_of_tables()
        .unwrap_or_default();
    // Each table with its row's place in `new`; `None` for those left alone.
    let mut tables: Vec<(Option<usize>, Table)> = tables.into_iter().map(|t| (None, t)).collect();
    // Back to front, so removing one doesn't move those still to be visited.
    for was in old.iter().rev().filter(|r| disk.contains(r)) {
        let Some(at) = was.at else { continue };
        let Some(now) = new.iter().position(|r| r.at == was.at) else {
            tables.remove(at);
            continue;
        };
        if let Some((place, table)) = tables.get_mut(at) {
            *place = Some(now);
            set_block(table, Some(was), &new[now]);
        }
    }
    for (place, row) in new.iter().enumerate().filter(|(_, r)| r.at.is_none()) {
        let mut table = Table::new();
        set_block(&mut table, None, row);
        tables.push((Some(place), table));
    }
    let places: Vec<usize> = tables.iter().filter_map(|t| t.0).collect();
    if !places.is_sorted() {
        // The window's blocks trade places among themselves; the others keep theirs.
        let slots: Vec<usize> = (0..tables.len())
            .filter(|&i| tables[i].0.is_some())
            .collect();
        let mut moved: Vec<_> = slots
            .iter()
            .map(|&i| std::mem::take(&mut tables[i]))
            .collect();
        moved.sort_by_key(|t| t.0);
        for (slot, table) in slots.into_iter().zip(moved) {
            tables[slot] = table;
        }
        // Tables are written by position, so that has to stop telling them apart.
        let first = tables.iter().filter_map(|t| t.1.position()).min();
        for (_, table) in &mut tables {
            table.set_position(first);
        }
    }
    *item = Item::ArrayOfTables(tables.into_iter().map(|t| t.1).collect());
}

/// Writes the keys of `row` that differ from `was`.
fn set_block(table: &mut Table, was: Option<&Row>, row: &Row) {
    let Ok(block) = row.block() else { return };
    if was.is_none_or(|w| w.from != row.from) {
        set(table, "from", schedule::hhmm(block.from).into());
    }
    if was.is_none_or(|w| w.to != row.to) {
        set(table, "to", schedule::hhmm(block.to).into());
    }
    if was.is_none_or(|w| w.effort != row.effort) {
        set(table, "effort", row.level().into());
    }
}

/// Sets a `key`, keeping the comment beside its old value.
fn set(table: &mut Table, key: &str, mut value: toml_edit::Value) {
    if let Some(old) = table.get(key).and_then(|i| i.as_value()) {
        *value.decor_mut() = old.decor().clone();
    }
    table[key] = Item::Value(value);
}

/// Like `set`, but takes out and adds only what changed from `old` to `new`, in place: an entry
/// added by hand meanwhile stays, and so do the comment lines above the others. Entries are told
/// apart by `name`: a string, or a table's `path`.
/// shortcut: toml_edit files a comment after an entry's comma under the next one, so removing
/// that one drops it; move such comments over first if anyone loses one.
fn set_list<T: PartialEq>(
    doc: &mut DocumentMut,
    key: &str,
    old: &[T],
    new: &[T],
    name: impl Fn(&T) -> &str,
    value: impl Fn(&T) -> toml_edit::Value,
) {
    let Some(array) = doc.get_mut(key).and_then(|i| i.as_array_mut()) else {
        return set(
            doc,
            key,
            new.iter().map(value).collect::<toml_edit::Array>().into(),
        );
    };
    let named = |list: &[T], n: &str| list.iter().any(|t| name(t) == n);
    let entry = |v: &toml_edit::Value| {
        v.as_str()
            .or_else(|| v.as_inline_table()?.get("path")?.as_str())
            .map(String::from)
    };
    // Keeps the comment above the entry it replaces.
    let replace = |array: &mut toml_edit::Array, was: &str, now: &T| {
        let at = array.iter().position(|v| entry(v).as_deref() == Some(was));
        if let Some(i) = at
            && let Some(decor) = array.get(i).map(|v| v.decor().clone())
        {
            let mut value = value(now);
            *value.decor_mut() = decor;
            array.replace_formatted(i, value);
        }
    };
    // An entry changed in its place: a folder located again, or its rules edited.
    for (was, now) in old.iter().zip(new) {
        if !named(new, name(was)) && !named(old, name(now)) {
            replace(array, name(was), now);
        }
    }
    for now in new {
        if old.iter().any(|was| name(was) == name(now) && was != now) {
            replace(array, name(now), now);
        }
    }
    array.retain(|v| entry(v).is_none_or(|s| !named(old, &s) || named(new, &s)));
    for now in new.iter().filter(|n| !named(old, name(n))) {
        if !array.iter().any(|v| entry(v).as_deref() == Some(name(now))) {
            array.push(value(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{HEADER, load};

    #[test]
    fn saving_changes_only_what_differs() {
        let mine = "# mine\n\nfolders = [\n  # keep\n  \"~/Notes\",\n  \"/srv/old\",\n]\neffort = \"lwo\" # quiet\n";
        let edited = |old: &Settings, new: &Settings| {
            let mut doc: DocumentMut = mine.parse().unwrap();
            change(&mut doc, old, new);
            doc.to_string()
        };
        let old = parse(mine).unwrap();
        assert_eq!(
            (old.effort, old.full_above, old.pause_below),
            (Effort::Medium, 80, 20)
        );
        assert_eq!(edited(&old, &old), mine, "nothing changed");

        let mut new = old.clone();
        new.folders = vec![Folder::new("~/Notes"), Folder::new("/srv/new")];
        new.exclude = vec!["*.iso".into()];
        new.effort = Effort::Low;
        new.pause_below = 30;
        new.plugged_in_only = true;
        let text = edited(&old, &new);
        for kept in [
            "# mine\n",
            "# keep\n  \"~/Notes\",",
            "effort = \"low\" # quiet\n",
        ] {
            assert!(text.contains(kept), "{kept:?} in {text}");
        }
        assert!(!text.contains("/srv/old") && !text.contains("battery_full_above"));
        assert_eq!(parse(&text).unwrap(), new);

        // An entry added by hand since the window read the file stays.
        let mut stale = old.clone();
        stale.folders = vec![Folder::new("~/Notes")];
        let mut removed = stale.clone();
        removed.folders.clear();
        assert_eq!(
            parse(&edited(&stale, &removed)).unwrap().folders,
            [Folder::new("/srv/old")]
        );

        // A wrong switch value reads as off and keeps the rest.
        let typo = parse("folders = [\"/srv\"]\nplugged_in_only = \"yes\"\n").unwrap();
        assert_eq!((typo.folders.len(), typo.plugged_in_only), (1, false));

        // A broken file is never written over, and bad values are refused before writing.
        assert!(parse("folders = [").is_err());
        let model = std::env::temp_dir().join(format!("wg-model-{}", std::process::id()));
        std::fs::write(&model, "GGUF and the rest").unwrap();
        new.model = model.display().to_string();
        assert!(check(&old, &new).is_ok());
        std::fs::remove_file(model).unwrap();
        new.model = old.model.clone();
        let at = |new: &Settings| check(&old, new).err().map(|(field, _)| field);
        new.pause_below = 90;
        assert_eq!(at(&new), Some(Field::Levels));
        new.pause_below = 20;
        new.full_above = u8::MAX;
        assert_eq!(at(&new), Some(Field::Levels), "not a number");
        new.full_above = 80;
        for model in ["/no/such/model.gguf", "Cargo.toml", "/etc/hostname"] {
            new.model = model.into();
            assert_eq!(at(&new), Some(Field::Model), "{model}");
        }
        new.model = old.model.clone();
        new.exclude = vec!["*.iso".into(), "a{".into()];
        assert_eq!(at(&new), Some(Field::Pattern(1)));
    }

    #[test]
    fn the_theme_and_a_folder_located_again_are_written_in_place() {
        let mine =
            "folders = [\n  # scans\n  \"/mnt/old\",\n  \"~/Notes\",\n]\ntheme = \"Light\" # day\n";
        let old = parse(mine).unwrap();
        assert_eq!(old.theme, ThemeChoice::Light);
        let mut new = old.clone();
        new.theme = ThemeChoice::System;
        new.folders[0].path = "/mnt/new".into();
        let mut doc: DocumentMut = mine.parse().unwrap();
        change(&mut doc, &old, &new);
        assert_eq!(
            doc.to_string(),
            mine.replace("/mnt/old", "/mnt/new")
                .replace("\"Light\"", "\"system\"")
        );
    }

    #[test]
    fn folder_rules_round_trip_keeping_comments() {
        use crate::config::Repos;
        let mine = "folders = [\n  # notes\n  \"~/Notes\",\n  # work\n  { path = \"~/code\", repos = \"skip\" },\n  \"~/Pictures\",\n]\nunskip = [\"vendor\"] # php\n";
        let old = parse(mine).unwrap();
        assert_eq!(old.folders[1].repos, Repos::Skip);
        assert_eq!(old.unskip, ["vendor"]);
        let written = |new: &Settings| {
            let mut doc: DocumentMut = mine.parse().unwrap();
            change(&mut doc, &old, new);
            doc.to_string()
        };
        assert_eq!(written(&old), mine, "nothing changed");

        // Rules on, rules back to the defaults (a plain string again), and in place.
        let mut new = old.clone();
        new.folders[0].depth = Some(2);
        new.folders[1].repos = Repos::Index;
        new.folders[2].exclude = vec!["Screenshots/".into()];
        new.unskip.push("build".into());
        let text = written(&new);
        assert_eq!(
            text,
            "folders = [\n  # notes\n  { path = \"~/Notes\", depth = 2 },\n  # work\n  \"~/code\",\n  { path = \"~/Pictures\", exclude = [\"Screenshots/\"] },\n]\nunskip = [\"vendor\", \"build\"] # php\n"
        );
        assert_eq!(parse(&text).unwrap(), new);

        let at = |new: &Settings| check(&old, new).err().map(|(field, _)| field);
        new.folders[2].exclude.push("a{".into());
        assert_eq!(at(&new), Some(Field::FolderPattern(2, 1)));
        new.folders[2].exclude.pop();
        new.folders[1].kinds = [false; 6];
        assert_eq!(at(&new), Some(Field::Folder(1)));
        new.folders[1].kinds = [true; 6];
        new.unskip.push(".git".into());
        assert_eq!(at(&new), Some(Field::Unskip(2)));
    }

    #[test]
    fn triggers_round_trip_keeping_comments() {
        let mine = "folders = [\"/srv\"]\n# mine\ntriggers = { code = [\":code\", \":src\"], quit = [\":q\"] } # keys\n";
        let old = parse(mine).unwrap();
        assert_eq!(old.triggers["code"], [":code", ":src"]);
        let written = |old: &Settings, new: &Settings, text: &str| {
            let mut doc: DocumentMut = text.parse().unwrap();
            change(&mut doc, old, new);
            doc.to_string()
        };
        assert_eq!(written(&old, &old, mine), mine, "nothing changed");

        // One edited, one reset, one added: the comments stay.
        let mut new = old.clone();
        new.triggers
            .insert("code".into(), vec![":code".into(), ":k".into()]);
        new.triggers.remove("quit");
        new.triggers.insert("pause".into(), vec![":hold".into()]);
        let text = written(&old, &new, mine);
        assert!(text.contains("# mine\ntriggers = {"), "{text}");
        assert!(text.contains("} # keys\n"), "{text}");
        assert!(!text.contains(":q\""), "{text}");
        assert_eq!(parse(&text).unwrap(), new);

        // A file without the table gets one.
        let bare = "folders = [\"/srv\"]\n";
        let none = parse(bare).unwrap();
        let mut added = none.clone();
        added.triggers.insert("clipboard".into(), vec![":k".into()]);
        let text = written(&none, &added, bare);
        assert_eq!(parse(&text).unwrap(), added, "{text}");

        // A clash or an empty list is refused, at its command.
        let at = |new: &Settings| check(&none, new).err().map(|(field, _)| field);
        let mut bad = none.clone();
        bad.triggers.insert("pause".into(), vec![":p".into()]);
        assert_eq!(at(&bad), Some(Field::Trigger(8)));
        bad.triggers.insert("pause".into(), Vec::new());
        assert_eq!(at(&bad), Some(Field::Trigger(8)));
        bad.triggers.insert("pause".into(), vec![":g".into()]);
        assert_eq!(at(&bad), Some(Field::Trigger(8)), "google's prefix");
        assert_eq!(at(&added), None);
    }

    #[test]
    fn reordered_blocks_take_their_comments_and_leave_the_bad_ones() {
        let block = |note: &str, from: &str, effort: &str| {
            format!(
                "\n# {note}\n[[schedule]]\nfrom = \"{from}\"\nto = \"23:00\"\neffort = \"{effort}\"\n"
            )
        };
        let [one, bad, two, three] = [
            block("one", "01:00", "low"),
            block("bad", "23:00", "low"),
            block("two", "02:00", "high"),
            block("three", "03:00", "off"),
        ];
        let mine = format!("folders = [\"/srv\"]\n{one}{bad}{two}{three}");
        let old = parse(&mine).unwrap();
        let written = |new: &Settings| {
            let mut doc: DocumentMut = mine.parse().unwrap();
            change(&mut doc, &old, new);
            doc.to_string()
        };

        // Three moves to the top: the block that makes no sense stays second.
        let mut new = old.clone();
        new.schedule.rotate_right(1);
        assert_eq!(
            written(&new),
            format!("folders = [\"/srv\"]\n{three}{bad}{one}{two}")
        );

        // A new block ahead of the old ones, one of them removed and one edited.
        new.schedule.remove(1);
        new.schedule[1].effort = Some(Effort::Medium);
        new.schedule.insert(
            0,
            Row {
                at: None,
                from: "04:00".into(),
                to: "05:00".into(),
                effort: None,
            },
        );
        let text = written(&new);
        let froms: Vec<_> = parse(&text)
            .unwrap()
            .schedule
            .iter()
            .map(|r| (r.from.clone(), r.effort))
            .collect();
        assert_eq!(
            froms,
            [
                ("04:00".to_string(), None),
                ("03:00".to_string(), None),
                ("02:00".to_string(), Some(Effort::Medium)),
            ],
            "{text}"
        );
        for kept in ["# bad\n", "# two\n", "# three\n", "folders = [\"/srv\"]\n"] {
            assert!(text.contains(kept), "{kept:?} in {text}");
        }
        assert!(!text.contains("# one"), "{text}");
    }

    #[test]
    fn bad_schedule_blocks_cost_neither_the_file_nor_their_neighbors() {
        use Effort::{High, Low};
        let mine = "folders = [\"/srv\"]\n\
            \n[[schedule]] # nights\nfrom = 22:00\nto = \"8:00\"\neffort = \"High\" # go\n\
            \n[[schedule]]\nfrom = \"9:00\"\nto = \"9:00\"\neffort = \"low\"\n\
            \n[[schedule]]\nfrom = \"12:00\"\nto = \"13:00\"\neffort = \"off\"\n";
        let old = parse(mine).unwrap();
        assert_eq!(old.folders, [Folder::new("/srv")]);
        let row = |at, from: &str, to: &str, effort| Row {
            at,
            from: from.into(),
            to: to.into(),
            effort,
        };
        assert_eq!(
            old.schedule,
            [
                row(Some(0), "22:00", "08:00", Some(High)),
                row(Some(2), "12:00", "13:00", None),
            ]
        );

        // The window edits one, removes one and adds one; the bad block and comments stay, and a
        // setting added meanwhile goes above the tables.
        let mut new = old.clone();
        new.schedule[0].effort = Some(Low);
        new.schedule.remove(1);
        new.schedule.push(row(None, "18:00", "19:30", None));
        new.plugged_in_only = true;
        let mut doc: DocumentMut = mine.parse().unwrap();
        change(&mut doc, &old, &new);
        let text = doc.to_string();
        for kept in [
            "[[schedule]] # nights\nfrom = 22:00\n",
            "effort = \"low\" # go\n",
            "to = \"9:00\"\n",
        ] {
            assert!(text.contains(kept), "{kept:?} in {text}");
        }
        let saved = parse(&text).unwrap();
        assert_eq!((saved.folders.len(), saved.plugged_in_only), (1, true));
        let times = |s: &Settings| {
            let row = |r: &Row| (r.from.clone(), r.effort);
            s.schedule.iter().map(row).collect::<Vec<_>>()
        };
        assert_eq!(times(&saved), times(&new));
        assert!(check(&old, &new).is_ok());
        new.schedule[0].to = "late".into();
        assert!(check(&old, &new).is_err());

        // The tray's saver puts a new key above the tables, and leaves their `effort` alone.
        let mut doc: DocumentMut = mine.parse().unwrap();
        set(&mut doc, "effort", "medium".into());
        let text = doc.to_string();
        assert!(
            text.find("effort = \"medium\"") < text.find("[[schedule]]"),
            "{text}"
        );
        assert!(text.contains("effort = \"High\" # go"), "{text}");

        // A block pasted above the settings doesn't take them with it.
        let above = "[[schedule]]\nfrom = \"1:00\"\nto = \"2:00\"\neffort = \"off\"\n\nfolders = [\"/srv\"]\n";
        let cfg = from_text(above).unwrap();
        assert_eq!((cfg.folders.len(), cfg.schedule().len()), (1, 1));

        // Nor does a syntax error in one, at the next start.
        let dir = std::env::temp_dir().join(format!("wg-schedule-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let broken = mine.replace("\"off\"", "off");
        std::fs::write(dir.join("config.toml"), broken).unwrap();
        let cfg = load(&dir, Path::new("/home/u"));
        assert_eq!(
            (cfg.folders.clone(), cfg.schedule().len()),
            (vec![Folder::new("/srv")], 0)
        );
        std::fs::remove_dir_all(&dir).unwrap();

        // The commented example in the header is a block once uncommented.
        let example: String = HEADER
            .split_once("#\n# [[schedule]]")
            .map(|(_, rest)| format!("[[schedule]]{rest}"))
            .unwrap()
            .replace("\n# ", "\n");
        assert_eq!(from_text(&example).unwrap().schedule().len(), 1);
    }
}
