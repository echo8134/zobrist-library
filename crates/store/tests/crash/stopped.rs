//! Another program saves while one stands still, after each of its calls in turn. Programs that are
//! killed at random moments meet the few microseconds between two calls only by luck.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, io, slice, thread};

use zobrist_core::game::Game;
use zobrist_core::pgn::write_game;
use zobrist_store::{DatabaseWriter, PgnHistory, add_pgn_game, append_database_game, pgn_states};

use crate::killed::lock_of;
use crate::plan::{
    self, COPY, Content, DATA, DATABASE, OTHER_DATA, PGN, Plan, SAME_KEY, earlier_states, game,
    read_database, read_pgn,
};
use crate::refused::save;
use crate::trace::{Call, KILLED, Refusal, Stopped, record};
use crate::{Counts, Directory, Result, Tree, UNCOUNTED, fault, saver, write_tree};

pub fn stop_at_each_call(name: &str) -> Result<Counts> {
    let (_, operation) = name.split_once('/').ok_or("no operation")?;
    let (plan_name, file) = match operation {
        "open-torn" => ("open/torn".to_owned(), DATABASE),
        "copy" => ("copy/small".to_owned(), COPY),
        "replace-no-exchange" => ("replace/no-exchange".to_owned(), DATABASE),
        "pgn-no-exchange" => ("pgn-add/no-exchange".to_owned(), PGN),
        _ if operation.starts_with("pgn-") => (format!("{operation}/small"), PGN),
        _ => (format!("{operation}/small"), DATABASE),
    };
    let plan = Plan::named(&plan_name)?;
    let expected = plan.expected()?;
    let folder = Directory::new(name)?;
    let (root, log, report) = (folder.root(), folder.beside("log"), folder.beside("report"));
    let start = plan.start(&root)?;
    let (calls, _) = save(&plan_name, &folder, &start, &plan.unknown)?;
    let path = root.join(file);
    let other = game(9000, 1, 40)?;
    let mut counts = Counts::new();
    // Where files cannot be exchanged, what a program without this library saves at the last moment
    // is overwritten.
    let others: &[fn(&Path, &Game) -> Result<()>] = match file {
        PGN if operation != "pgn-no-exchange" => &[save_too, save_without_library],
        _ => &[save_too],
    };
    for (call, save_other) in calls
        .iter()
        .flat_map(|call| others.iter().map(move |save| (call, save)))
    {
        // A lock ends when its file is closed, so a close counts.
        if call.refused || ["lseek", "fcntl", "dup"].contains(&call.name.as_str()) {
            continue;
        }
        write_tree(&root, &start)?;
        fs::write(&report, "")?;
        let command = saver(&plan_name, &root, &report)?;
        let stopped = Stopped::after(&log, &plan.unknown, &call.name, call.number, &command)?;
        let stopped = stopped.ok_or_else(|| format!("no stop after {}", call.text))?;
        let saved = save_other(&path, &other);
        stopped.go_on()?;
        *counts.entry("stops").or_default() += 1;
        if saved.is_ok() {
            *counts.entry("saves-of-others").or_default() += 1;
        }

        let reports = fs::read_to_string(&report)?;
        let failed = reports.lines().any(|line| line.starts_with("failed"));
        // Each step has one line, and the first one says only that the program is ready.
        let done = reports.lines().count() - 1 - usize::from(failed);
        *counts.entry("refused-saves").or_default() += u64::from(failed);
        let what = format!(
            "{name}, stopped after {}. It says {reports:?}, and the other one {saved:?}",
            call.text
        );
        if failed && operation.starts_with("open") {
            return Err(fault(format!("{what}: it could not read")));
        }
        let mut games = match fs::read(&path) {
            Ok(bytes) if file == PGN => read_pgn(&bytes),
            Ok(_) => read_database(&path).map_err(Into::into),
            Err(_) => Ok(Vec::new()),
        }
        .map_err(|error| fault(format!("{what}: {error}")))?;
        if saved.is_ok() {
            let place = games.iter().position(|game| *game == other);
            games.remove(place.ok_or_else(|| fault(format!("{what}: its game is missing")))?);
        }
        // A save that failed can still be there.
        let mut right = expected[done..].iter().take(1 + usize::from(failed));
        if !right.any(|files| files.get(file).map_or(&[][..], Content::games) == games) {
            return Err(fault(format!("{what}: {} other games", games.len())));
        }
        for entry in fs::read_dir(&root)? {
            let entry = entry?.file_name();
            let named = |name: &&str| entry == **name;
            if !["data", "tmp", file].iter().any(named)
                && !start.contains_key(&*entry.to_string_lossy())
            {
                return Err(fault(format!(
                    "{what}: nobody asked for {}",
                    entry.display()
                )));
            }
        }
    }
    Ok(counts)
}

/// What the other program does: it adds a game, or creates the file with it.
fn save_too(path: &Path, game: &Game) -> Result<()> {
    if path.extension().is_some_and(|extension| extension == "pgn") {
        add_pgn_game(path, game, None)?;
    } else if path.try_exists()? {
        append_database_game(path, game)?;
    } else {
        let mut writer = DatabaseWriter::create(path)?;
        writer.push(game)?;
        writer.finish()?;
    }
    Ok(())
}

/// The same by a program that does not know this library and its lock. It puts a whole new file at the
/// path, as an editor does.
fn save_without_library(path: &Path, game: &Game) -> Result<()> {
    let mut games = if path.try_exists()? {
        fs::read(path)?
    } else {
        Vec::new()
    };
    games.push(b'\n');
    write_game(game, &mut games)?;
    let new = path.with_file_name("tmp").join("new.pgn");
    fs::write(&new, games)?;
    Ok(fs::rename(new, path)?)
}

/// Two programs that each add a game to one PGN file, where files cannot be exchanged.
struct Pair {
    name: String,
    folder: Directory,
    start: Tree,
    first: Saver,
    other: Saver,
}

struct Saver {
    plan: String,
    /// What the drive refuses this program.
    refusals: Vec<Refusal>,
    calls: Vec<Call>,
    /// The games before and after its save.
    games: [Vec<Game>; 2],
}

impl Pair {
    /// The size says whether they have histories, in a folder each, and whether the file is new.
    fn new(name: &str, size: &str, has_locks: [bool; 2]) -> Result<Self> {
        let folder = Directory::new(name)?;
        let start = Plan::named(&format!("pgn-one/{size}"))?.start(&folder.root())?;
        let saver = |plan: String, has_locks: bool| -> Result<Saver> {
            let planned = Plan::named(&plan)?;
            let mut refusals = planned.unknown.clone();
            let (mut calls, _) = save(&plan, &folder, &start, &refusals)?;
            if !has_locks {
                // The history lies on the player's own drive, which has locks. They come first.
                let of_history = calls.iter().filter(|call| {
                    call.text.contains("data/") && call.text.ends_with("LOCK_EX|LOCK_NB")
                });
                refusals.push(Refusal {
                    call: "flock".to_owned(),
                    number: Some(of_history.map(|call| call.number).max().unwrap_or_default() + 1),
                    error: "EOPNOTSUPP",
                });
                let (refused, reports) = save(&plan, &folder, &start, &refusals)?;
                // A history that could not be locked would give a warning.
                let is_refused = |call: &Call| call.name == "flock" && call.refused;
                if reports != ["done"] || !refused.iter().any(is_refused) {
                    return Err(format!("{plan} without locks says {reports:?}").into());
                }
                calls = refused;
            }
            let games = planned.expected()?.into_iter().map(|files| {
                let games = files.get(PGN).map_or(&[][..], Content::games);
                games.to_vec()
            });
            let games = games.collect::<Vec<_>>().try_into();
            Ok(Saver {
                plan,
                refusals,
                calls,
                games: games.map_err(|_| "more than one save")?,
            })
        };
        let first = saver(format!("pgn-one/{size}"), has_locks[0])?;
        let other = saver(format!("pgn-other/{size}"), has_locks[1])?;
        Ok(Self {
            name: format!("{name} with {size}"),
            folder,
            start,
            first,
            other,
        })
    }

    /// Lets the first program stand still after each of its calls in turn.
    fn stop(&self, mut then: impl FnMut(&str, Stopped<'_>) -> Result<()>) -> Result<()> {
        let log = self.folder.beside("log");
        for call in &self.first.calls {
            // To stop at a call would undo the refusal of others with its name.
            let refused = |refusal: &Refusal| refusal.call == call.name;
            if ["lseek", "fcntl", "dup"].contains(&call.name.as_str())
                || self.first.refusals.iter().any(refused)
            {
                continue;
            }
            then(
                &format!("{}, stopped after {}", self.name, call.text),
                self.stop_after(call, &log)?,
            )?;
        }
        Ok(())
    }

    /// Starts the first program in the folder of the start. It stands still after this call.
    fn stop_after<'a>(&self, call: &Call, log: &'a Path) -> Result<Stopped<'a>> {
        let (root, report) = (self.folder.root(), self.folder.beside("report"));
        write_tree(&root, &self.start)?;
        fs::write(&report, "")?;
        let command = saver(&self.first.plan, &root, &report)?;
        let refusals = &self.first.refusals;
        let stopped = Stopped::after(log, refusals, &call.name, call.number, &command)?;
        stopped.ok_or_else(|| format!("no stop after {}", call.text).into())
    }

    /// Whether the first program has said that its game is saved.
    fn first_is_done(&self) -> Result<bool> {
        let reports = fs::read_to_string(self.folder.beside("report"))?;
        Ok(reports.lines().any(|line| line == "done"))
    }

    /// Lets the other program save. Returns what it says if its save fails.
    fn save_too(&self) -> Result<Option<String>> {
        let report = self.folder.beside("other-report");
        fs::write(&report, "")?;
        let command = saver(&self.other.plan, &self.folder.root(), &report)?;
        record(
            &self.folder.beside("other-log"),
            &self.other.refusals,
            &command,
        )?;
        let reports = fs::read_to_string(report)?;
        match reports.lines().collect::<Vec<_>>()[..] {
            ["start", "done"] => Ok(None),
            ["start", said] if said.starts_with("failed ") => Ok(Some(said.to_owned())),
            _ => Err(fault(format!("the other program says {reports:?}"))),
        }
    }

    /// The other program saves while the first one stands still, which is refused, and then again.
    fn save_too_and_again(&self, stopped: Stopped<'_>) -> Result<()> {
        let refused = self.save_too()?;
        stopped.go_on()?;
        match (refused, self.save_too()?) {
            (Some(_), None) => Ok(()),
            said => Err(fault(format!("the other program says {said:?}"))),
        }
    }

    /// This program saves the game of the other one and waits until the first one has ended, because
    /// both have the same history.
    fn save_too_with_the_same_history(&self, stopped: Stopped<'_>) -> Result<()> {
        let root = self.folder.root();
        let (path, data) = (root.join(PGN), root.join(DATA));
        let history = PgnHistory {
            root: &data,
            captured_at: 1_798_800_000,
        };
        let game = self.other.games[1].last().ok_or("no game")?;
        thread::scope(|scope| {
            let save = scope.spawn(|| add_pgn_game(&path, game, Some(history)));
            thread::sleep(Duration::from_millis(300));
            let waits = !save.is_finished();
            stopped.go_on()?;
            save.join()
                .map_err(|_| fault("the save has panicked"))?
                .map_err(fault)?;
            waits
                .then_some(())
                .ok_or_else(|| fault("the save did not wait"))
        })
    }

    /// What can be found in the file and in the two histories. A version is named after the games
    /// that it has besides those of the start.
    fn versions(&self, foreign: &Game) -> Result<[Vec<String>; 3]> {
        let root = self.folder.root();
        let [start, _] = &self.first.games;
        let name = |version: Vec<Game>| -> Result<String> {
            let added = version.strip_prefix(&**start).ok_or("a game is gone")?;
            let names = added.iter().map(|game| {
                let is_last = |saver: &Saver| saver.games[1].last() == Some(game);
                match game {
                    _ if is_last(&self.first) => Ok("first"),
                    _ if is_last(&self.other) => Ok("other"),
                    _ if game == foreign => Ok("foreign"),
                    _ => Err("nobody has saved this game"),
                }
            });
            Ok(names.collect::<Result<Vec<_>, _>>()?.join(" "))
        };
        let names =
            |versions: Vec<Vec<Game>>| versions.into_iter().map(name).collect::<Result<Vec<_>>>();
        let file = names(vec![read_pgn(&fs::read(root.join(PGN))?)?]);
        let [first, other] = [DATA, OTHER_DATA].map(|data| earlier_states(&root, PGN, data));
        Ok([file?, names(first?)?, names(other?)?])
    }

    /// Fails unless the file holds the games of the start and those that were saved.
    fn check(&self, first: Option<bool>, other: bool) -> Result<()> {
        let mut games = match fs::read(self.folder.root().join(PGN)) {
            Ok(bytes) => read_pgn(&bytes)?,
            Err(_) => Vec::new(),
        };
        let [_, with_other] = &self.other.games;
        let place = games
            .iter()
            .position(|game| Some(game) == with_other.last());
        if place.is_some() != other {
            return Err(format!("the other game is there: {}", !other).into());
        }
        if let Some(place) = place {
            games.remove(place);
        }
        let [before, after] = &self.first.games;
        if first != Some(true) && games == *before || first != Some(false) && games == *after {
            return Ok(());
        }
        Err(format!("{} other games", games.len()).into())
    }
}

/// The first program reads the whole file, looks at it for the last time and then renames its new one
/// over it, because files cannot be exchanged. Every save ends like that on macOS and Windows.
/// Somebody else changes the file meanwhile. Another save with this library waits or is refused, and
/// nothing is lost. What a program without this library saves before the last look stays. What it
/// saves after that is gone, also from the histories.
pub fn save_at_the_last_moment(name: &str) -> Result<Counts> {
    type Change<'a> = &'a dyn Fn(Stopped<'_>) -> Result<()>;
    // The versions in the file, in the history of the first program and in that of the other one.
    // Each is named after the games that it has besides those of the start.
    type Versions = [&'static [&'static str]; 3];
    const STAYS: Versions = [&["foreign"], &[], &[]];
    const IS_GONE: Versions = [&["first"], &[""], &[]];
    const BOTH: Versions = [&["first other"], &[""], &["first"]];
    const BOTH_IN_ONE: Versions = [&["first other"], &["first", ""], &[]];

    let pair = Pair::new(name, "history", [true, true])?;
    let (root, log) = (pair.folder.root(), pair.folder.beside("log"));
    let path = root.join(PGN);
    let calls = &pair.first.calls;
    let is_rename = |call: &Call| call.name == "rename" && call.text.ends_with(" -> club.pgn");
    let rename = calls.iter().position(is_rename).ok_or("no rename")?;
    // The last look comes right before the file is unlocked.
    let find = |text: &str| calls[..rename].iter().rposition(|call| call.text == text);
    let opened = find("openat club.pgn").ok_or("the file is not opened")?;
    let unlocked = find("flock club.pgn LOCK_UN").ok_or("the file is not unlocked")?;
    let early: Vec<_> = calls[opened..unlocked]
        .iter()
        .filter(|call| !call.refused && call.name != "lseek")
        .collect();
    let late = [&calls[rename - 1]];

    let foreign = game(5000, 1, 40)?;
    let mut theirs = pair.start[PGN].clone().ok_or("no file")?;
    theirs.extend(b"\n");
    write_game(&foreign, &mut theirs)?;
    let replace: Change<'_> = &|stopped| {
        save_without_library(&path, &foreign)?;
        stopped.go_on()
    };
    let write: Change<'_> = &|stopped| {
        fs::write(&path, &theirs)?;
        stopped.go_on()
    };
    let remove: Change<'_> = &|stopped| {
        fs::remove_file(&path).map_err(fault)?;
        stopped.go_on()
    };
    let save: Change<'_> = &|stopped| pair.save_too_and_again(stopped);
    let save_by: Change<'_> = &|stopped| pair.save_too_with_the_same_history(stopped);
    let read = &early[early.len() - 1..];
    let cases: [(&str, Change<'_>, &[&Call], Versions); 8] = [
        ("replaced", replace, &early, STAYS),
        ("written into", write, &early, STAYS),
        ("removed", remove, read, IS_GONE),
        ("replaced", replace, &late, IS_GONE),
        ("written into", write, &late, IS_GONE),
        ("removed", remove, &late, IS_GONE),
        ("saved", save, &late, BOTH),
        ("saved by", save_by, &late, BOTH_IN_ONE),
    ];
    let mut counts = Counts::new();
    for (how, change, stops, expected) in cases {
        for call in stops {
            let what = format!("{name}, {how} after {}", call.text);
            change(pair.stop_after(call, &log)?).map_err(|problem| format!("{problem}, {what}"))?;
            let done = pair.first_is_done()?;
            let found = pair.versions(&foreign);
            let found = found.map_err(|problem| fault(format!("{what}: {problem}")))?;
            if done == (expected == STAYS) || found != expected {
                return Err(fault(format!(
                    "{what}: {found:?} instead of {expected:?}, and it has saved: {done}"
                )));
            }
            *counts.entry("stops").or_default() += 1;
        }
    }
    Ok(counts)
}

/// Two programs save at once where files cannot be exchanged and one of them or both cannot lock
/// files either. None of them may say that its game is saved if it is not.
pub fn stop_without_locks(name: &str) -> Result<Counts> {
    let has_locks = match name {
        "stopped/pgn-no-locks" => [false, false],
        "stopped/pgn-locks-for-first" => [true, false],
        "stopped/pgn-locks-for-other" => [false, true],
        _ => return Err("no such drive".into()),
    };
    let mut counts = Counts::new();
    for size in ["history", "no-history", "new"] {
        let pair = Pair::new(name, size, has_locks)?;
        pair.stop(|what, stopped| {
            let refused = pair.save_too()?;
            stopped.go_on()?;
            let done = pair.first_is_done()?;
            let what = format!("{what}. It has saved: {done}, and the other one says {refused:?}");
            pair.check(Some(done), refused.is_none())
                .map_err(|problem| fault(format!("{what}: {problem}")))?;
            let mut left = fs::read_dir(pair.folder.root())?
                .map(|entry| Ok(entry?.file_name()))
                .collect::<Result<Vec<_>>>()?;
            left.retain(|entry| {
                !["data", OTHER_DATA, "tmp", PGN]
                    .iter()
                    .any(|own| entry == own)
            });
            if !left.is_empty() {
                return Err(fault(format!("{what}: nobody asked for {left:?}")));
            }
            if !done && refused.is_some() {
                return Err(fault(format!("{what}: nobody has saved")));
            }
            *counts.entry("stops").or_default() += 1;
            let other = if refused.is_none() {
                "saves-of-others"
            } else {
                "refused-others"
            };
            *counts.entry(other).or_default() += 1;
            Ok(())
        })?;
    }
    Ok(counts)
}

/// A program saves a game into a new PGN file while another one exports to the same path. The export
/// stands still after its first write or right before its file gets its name, and the save after each
/// of its looks at files in turn, until the export has ended. The drive of the save cannot give a file
/// a name that is free, or fails to, so a rename follows its last look.
pub fn export_meanwhile(name: &str) -> Result<Counts> {
    const SAVE: &str = "pgn-one/new";
    const EXPORT: &str = "export/small";
    let (plan, export) = (Plan::named(SAVE)?, Plan::named(EXPORT)?);
    let folder = Directory::new(name)?;
    let (root, path) = (folder.root(), folder.root().join(PGN));
    let start = export.start(&root)?;
    let games_of = |plan: &Plan| -> Result<_> { Ok(plan.expected()?[1][PGN].games().to_vec()) };
    let (own, exported) = (games_of(&plan)?, games_of(&export)?);
    let (calls, _) = save(EXPORT, &folder, &start, &[])?;
    let first = |name| calls.iter().position(|call| call.name == name);
    let written = first("write").ok_or("the export writes nothing")?;
    let named = first("linkat").ok_or("the export links nothing")?;
    let [logs, reports] = ["log", "report"]
        .map(|kind| ["save", "export"].map(|program| folder.beside(&format!("{program}-{kind}"))));
    let mut counts = Counts::new();
    for (call, error) in [&calls[written], &calls[named - 1]]
        .into_iter()
        .flat_map(|call| ["EPERM", "EIO"].map(|error| (call, error)))
    {
        let mut refusals = plan.unknown.clone();
        let link = refusals.iter_mut().find(|refusal| refusal.call == "linkat");
        link.ok_or("links work")?.error = error;
        for look in UNCOUNTED + 1.. {
            write_tree(&root, &start)?;
            for report in &reports {
                fs::write(report, "")?;
            }
            let command = saver(EXPORT, &root, &reports[1])?;
            let exporting = Stopped::after(&logs[1], &[], &call.name, call.number, &command)?;
            let exporting = exporting.ok_or("the export did not stop")?;
            let command = saver(SAVE, &root, &reports[0])?;
            let Some(saving) = Stopped::after(&logs[0], &refusals, "statx", look, &command)? else {
                break;
            };
            exporting.go_on()?;
            saving.go_on()?;
            let [save, export] = reports.each_ref().map(fs::read_to_string);
            let (save, export) = (save?, export?);
            let [is_saved, is_exported] =
                [&save, &export].map(|said| said.lines().any(|line| line == "done"));
            let games = fs::read(&path).map_or(Ok(Vec::new()), |bytes| read_pgn(&bytes));
            let what = format!(
                "{name}, export after {}, look {look}, links fail with {error}",
                call.text
            );
            let games = games.map_err(|problem| fault(format!("{what}: {problem}")))?;
            let expected = [is_exported.then_some(&exported), is_saved.then_some(&own)];
            let expected = expected.into_iter().flatten().flatten().cloned();
            // Only the first error says that the drive cannot do it.
            if games != expected.collect::<Vec<_>>() || is_saved && error == "EIO" {
                return Err(fault(format!(
                    "{what}: {} games are there. The save says {save:?}, and the export \
                     {export:?}",
                    games.len()
                )));
            }
            *counts.entry("stops").or_default() += 1;
            *counts.entry("exports").or_default() += u64::from(is_exported);
            *counts.entry("saves").or_default() += u64::from(is_saved);
        }
    }
    Ok(counts)
}

/// The first program is killed where it stands. Without locks nobody can tell that it has ended, so
/// the other one may have to refuse its save until the player removes what is left.
pub fn kill_without_locks(name: &str) -> Result<Counts> {
    let mut counts = Counts::new();
    for size in ["history", "no-history", "new"] {
        let pair = Pair::new(name, size, [false, false])?;
        let lock = pair.folder.root().join(lock_of(PGN));
        pair.stop(|what, stopped| {
            stopped.kill()?;
            let first = pair.first_is_done()?.then_some(true);
            let wrong = |problem: String| fault(format!("{what} and killed: {problem}"));
            if lock.try_exists()? {
                let refused = pair.save_too()?;
                if !refused
                    .as_ref()
                    .is_some_and(|refused| refused.contains(&*lock.to_string_lossy()))
                {
                    return Err(wrong(format!("the next save says {refused:?}")));
                }
                pair.check(first, false)
                    .map_err(|problem| wrong(format!("after a refused save, {problem}")))?;
                fs::remove_dir_all(&lock)?;
                *counts.entry("left-locks").or_default() += 1;
            }
            if let Some(refused) = pair.save_too()? {
                return Err(wrong(format!("the next save {refused}")));
            }
            pair.check(first, true)
                .map_err(|problem| wrong(problem.to_string()))?;
            *counts.entry("kills").or_default() += 1;
            Ok(())
        })?;
    }
    Ok(counts)
}

/// Many saves of a PGN file in a row are killed after they have kept its state, and before they
/// change it. None of its earlier versions may leave the history for that.
pub fn kill_many_in_a_row(name: &str) -> Result<Counts> {
    /// The library keeps 20 states.
    const KILLS: u64 = 25;
    let plan_name = "pgn-add/small";
    let folder = Directory::new(name)?;
    let (root, log, report) = (folder.root(), folder.beside("log"), folder.beside("report"));
    // This leaves the file with a few earlier states.
    let (calls, _) = save(
        plan_name,
        &folder,
        &Plan::named(plan_name)?.start(&root)?,
        &[],
    )?;
    let change = calls.iter().find(|call| call.name == "renameat2");
    let change = change.ok_or("the files are not exchanged")?;
    let kill = Refusal {
        call: change.name.clone(),
        number: Some(change.number),
        error: KILLED,
    };
    let content = fs::read(root.join(PGN))?;
    let mut versions = vec![read_pgn(&content)?];
    versions.extend(earlier_states(&root, PGN, DATA)?);
    let command = saver(plan_name, &root, &report)?;
    for _ in 0..KILLS {
        fs::write(&report, "")?;
        record(&log, slice::from_ref(&kill), &command)?;
        let reports = fs::read_to_string(&report)?;
        if reports != "start\n" || fs::read(root.join(PGN)).map_err(fault)? != content {
            return Err(format!("not killed before the change: {reports:?}").into());
        }
    }
    let states = earlier_states(&root, PGN, DATA).map_err(fault)?;
    if states.first() != versions.first() {
        return Err("the killed saves have not kept the state".into());
    }
    if states != versions {
        let problem = format!("{} states instead of {}", states.len(), versions.len());
        return Err(fault(format!("{problem} after {KILLS} killed saves")));
    }
    if !save_with_history(&root.join(DATA), &root.join(PGN), &game(9000, 1, 40)?)? {
        return Err(fault("the next save gets a warning"));
    }
    if earlier_states(&root, PGN, DATA).map_err(fault)? != versions {
        return Err(fault("the next save has changed the earlier states"));
    }
    Ok(Counts::from([("kills", KILLS)]))
}

/// A save of a PGN file that cannot be sure to be alone has to say that it has failed, unless the
/// error means that the drive has no locks at all. It may not leave a lock for the next one either.
pub fn refuse_locks(name: &str) -> Result<Counts> {
    let mut counts = Counts::new();
    for size in ["history", "no-history", "new"] {
        // The one that saves next cannot take over a file that was left.
        let pair = Pair::new(name, size, [true, false])?;
        let plan_name = &pair.first.plan;
        let before = &Plan::named(plan_name)?.expected()?[0];
        let locks = pair.first.calls.iter().filter(|call| {
            let names = [PGN.to_owned(), lock_of(PGN)];
            let ends = names.map(|name| format!("{name} LOCK_EX|LOCK_NB"));
            call.name == "flock" && ends.iter().any(|end| call.text.ends_with(end))
        });
        // A fourth one, during the exchange, only keeps those away that append to a database.
        let mut refusals: Vec<_> = locks
            .take(3)
            .flat_map(|lock| ["EIO", "ENOLCK"].map(|error| (Some(lock.number), error)))
            .collect();
        if size != "history" {
            // All locks at once, and the history would need one too.
            refusals.extend(["EOPNOTSUPP", "ENOSYS"].map(|error| (None, error)));
        }
        for (number, error) in refusals {
            let refusal = Refusal {
                call: "flock".to_owned(),
                number,
                error,
            };
            let refusals = [pair.first.refusals.clone(), vec![refusal]].concat();
            let (_, reports) = save(plan_name, &pair.folder, &pair.start, &refusals)?;
            let root = pair.folder.root();
            let right = if number.is_none() {
                reports == ["done"]
            } else {
                reports.len() == 1
                    && reports[0].starts_with("failed Nothing was saved")
                    && plan::is_unchanged(&root, before)
                    && root.join(PGN).try_exists()? == before.contains_key(PGN)
            };
            if !right {
                let number = number.unwrap_or_default();
                return Err(fault(format!(
                    "{plan_name}, lock {number} with {error}: the library says {reports:?}"
                )));
            }
            if let (Some(number), Some(refused)) = (number, pair.save_too()?) {
                return Err(fault(format!(
                    "{plan_name}, after lock {number} with {error}: the next save {refused}"
                )));
            }
            *counts.entry("refusals").or_default() += 1;
        }
        *counts.entry("operations").or_default() += 1;
    }
    Ok(counts)
}

/// The system cannot sync the name of the new folder for all histories. While the program deals
/// with that, two other PGN files get their first history, at each two moments in turn. Each
/// history that the library has promised has to be there at any time.
pub fn save_other_histories(name: &str) -> Result<Counts> {
    const OTHERS: [&str; 2] = ["second.pgn", "third.pgn"];
    /// The others come between so many calls before the failed sync and after it.
    const AROUND: [usize; 2] = [2, 6];
    let plan_name = "pgn-first-history/small";
    let plan = Plan::named(plan_name)?;
    let folder = Directory::new(name)?;
    let (root, log, report) = (folder.root(), folder.beside("log"), folder.beside("report"));
    let mut start = plan.start(&root)?;
    for other in OTHERS {
        start.insert(other.to_owned(), start[PGN].clone());
    }
    let above = format!("fsync {DATA}");
    let (calls, _) = save(plan_name, &folder, &start, &[])?;
    let sync = calls.iter().find(|call| call.text == above);
    let sync = sync.ok_or_else(|| fault("the folder above is not synced"))?;
    let refusal = Refusal {
        call: sync.name.clone(),
        number: Some(sync.number),
        error: "EIO",
    };
    let (calls, _) = save(plan_name, &folder, &start, &[refusal])?;
    let failed = format!("{above} fails");
    let refused = calls.iter().position(|call| call.text.starts_with(&failed));
    let refused = refused.ok_or("the sync was not refused")?;
    let mut numbers = BTreeMap::new();
    for call in &calls[refused - AROUND[0]..=refused + AROUND[1]] {
        let numbers = numbers.entry(&call.name).or_insert((call.number, 0));
        numbers.1 = call.number;
    }
    // A call cannot be refused once and only stop the program at other times.
    numbers.insert(&sync.name, (sync.number, sync.number));
    let stops = numbers.iter().map(|(call, (first, last))| {
        let error = if *call == &sync.name {
            ":error=EIO"
        } else {
            ""
        };
        format!("{call}{error}:signal=SIGSTOP:when={first}..{last}")
    });
    let stops: Vec<_> = stops.collect();

    let data = root.join(DATA);
    let new = game(9000, 1, 40)?;
    let begin = || -> Result<Stopped<'_>> {
        write_tree(&root, &start)?;
        fs::write(&report, "")?;
        let command = saver(plan_name, &root, &report)?;
        Ok(Stopped::after_any(&log, &stops, &command)?.ok_or("no stop")?)
    };
    // On a busy computer a program now and then goes past a stop, so each run has a few tries.
    let mut last = 1;
    for _ in 0..2 {
        let mut alone = begin()?;
        while alone.go_on_to(last + 1)? {
            last += 1;
        }
    }
    let mut counts = Counts::new();
    for second in 1..=last {
        for first in 1..=second {
            let moments = [first, second];
            let run = || -> Result<Option<u64>> {
                let mut stopped = begin()?;
                let mut promised = Vec::new();
                for (moment, other) in moments.into_iter().zip(OTHERS) {
                    if !stopped.go_on_to(moment)? {
                        return Ok(None);
                    }
                    // The program can also end here for good.
                    check_promised(&data, &root, &promised, moments)?;
                    if save_with_history(&data, &root.join(other), &new)? {
                        promised.push((other, 1));
                    }
                }
                stopped.go_on()?;
                let saves = promised.len() as u64;
                let reports = fs::read_to_string(&report)?;
                promised.push((PGN, reports.lines().filter(|line| *line == "done").count()));
                check_promised(&data, &root, &promised, moments)?;
                Ok(Some(saves))
            };
            let mut saves = None;
            for _ in 0..3 {
                saves = run()?;
                if saves.is_some() {
                    break;
                }
            }
            let saves = saves.ok_or_else(|| format!("no stops {moments:?} of {last}"))?;
            *counts.entry("saves-of-others").or_default() += saves;
            *counts.entry("stops").or_default() += 1;
        }
    }
    Ok(counts)
}

/// Adds a game. Returns whether the library says that it has kept the earlier state.
fn save_with_history(data: &Path, path: &Path, game: &Game) -> Result<bool> {
    let history = PgnHistory {
        root: data,
        captured_at: 1_798_800_001,
    };
    let saved = add_pgn_game(path, game, Some(history));
    let (_, warning) = saved.map_err(|error| fault(format!("{}: {error}", path.display())))?;
    Ok(warning.is_none())
}

/// The system cannot sync the name of the folder that a file has for its history, and has no state
/// yet. The folder of another file with the same key comes after it. The program stops after each of
/// its next calls. It ends there for good, or goes on while the other file is saved. The other file
/// has to keep its one folder with all states.
pub fn save_with_the_same_key(name: &str) -> Result<Counts> {
    /// How many calls after the failed sync the program stops.
    const AFTER: usize = 24;
    let plan_name = "pgn-same-key/small";
    let plan = Plan::named(plan_name)?;
    let folder = Directory::new(name)?;
    let (root, log, report) = (folder.root(), folder.beside("log"), folder.beside("report"));
    let start = plan.start(&root)?;
    let above = format!("fsync {DATA}/pgn-history");
    let (calls, _) = save(plan_name, &folder, &start, &[])?;
    let sync = calls.iter().find(|call| call.text == above);
    let sync = sync.ok_or_else(|| fault("the name of the folder is not synced"))?;
    let refusal = Refusal {
        call: sync.name.clone(),
        number: Some(sync.number),
        error: "EIO",
    };
    let (calls, _) = save(plan_name, &folder, &start, &[refusal])?;
    let refused = calls.iter().position(|call| call.text.starts_with(&above));
    let refused = refused.ok_or("the sync was not refused")?;
    let (data, other) = (root.join(DATA), root.join(SAME_KEY[1]));
    let new = game(9000, 1, 40)?;
    let mut counts = Counts::new();
    for call in calls.iter().skip(refused).take(AFTER) {
        // A call cannot be refused once and only stop the program at another time.
        if call.name == sync.name && call.number != sync.number {
            continue;
        }
        let refusal = format!("{}:error=EIO", sync.name);
        let stop = format!("{}:signal=SIGSTOP:when={}", call.name, call.number);
        let stops = if call.name == sync.name {
            vec![format!("{refusal}:signal=SIGSTOP:when={}", sync.number)]
        } else {
            vec![format!("{refusal}:when={}", sync.number), stop]
        };
        for ends in [true, false] {
            write_tree(&root, &start)?;
            fs::write(&report, "")?;
            let command = saver(plan_name, &root, &report)?;
            let stopped = Stopped::after_any(&log, &stops, &command)?;
            let stopped = stopped.ok_or_else(|| format!("no stop after {}", call.text))?;
            let what = format!("stopped after {}, ends there: {ends}", call.text);
            let names = fs::read_dir(data.join("pgn-history"))
                .map_err(|error| fault(format!("{what}: {error}")))?;
            let names = names.map(|entry| Ok(entry?.file_name()));
            let names: Vec<_> = names.collect::<Result<_>>()?;
            let is_folder = |name: &&OsString| !name.as_encoded_bytes().starts_with(b".");
            let both = names.iter().filter(is_folder).count() == 2;
            if ends {
                // Until it has ended, it can keep the next save of the first file away.
                stopped.kill()?;
                check_one_folder(&data, &other, 1, &what)?;
                if !save_with_history(&data, &other, &new)? {
                    return Err(fault(format!("{what}: the other file gets a warning")));
                }
            } else {
                thread::scope(|scope| -> Result<()> {
                    let save = scope.spawn(|| {
                        save_with_history(&data, &other, &new).map_err(|error| error.to_string())
                    });
                    // It waits for the lock of the first folder, so the program has to go on. But if
                    // that one is missing, it takes the place, and that has to come first.
                    let start = Instant::now();
                    while !save.is_finished()
                        && start.elapsed() < Duration::from_millis(if both { 100 } else { 30_000 })
                    {
                        thread::sleep(Duration::from_millis(1));
                    }
                    stopped.go_on()?;
                    let panics = |_| fault(format!("{what}: the other save panics"));
                    let saved = save.join().map_err(panics)?;
                    if saved != Ok(true) {
                        return Err(fault(format!("{what}: the other save says {saved:?}")));
                    }
                    Ok(())
                })?;
                if fs::read_to_string(&report)? != "start\nwarned\n" {
                    return Err(fault(format!("{what}: no warning")));
                }
            }
            check_one_folder(&data, &other, 2, &what)?;
            // The next save of the first file works again.
            if !save_with_history(&data, &root.join(SAME_KEY[0]), &new)? {
                return Err(fault(format!("{what}: the next save gets a warning")));
            }
            check_one_folder(&data, &root.join(SAME_KEY[0]), 1, &what)?;
            check_one_folder(&data, &other, 2, &what)?;
            // Another program that looked for a free place before would otherwise take a second one.
            if !both {
                return Err(fault(format!("{what}: a folder has given up its place")));
            }
            *counts.entry("stops").or_default() += 1;
        }
    }
    Ok(counts)
}

/// Fails if a file has not exactly one folder, or if the library does not find that many states.
fn check_one_folder(data: &Path, path: &Path, states: usize, what: &str) -> Result<()> {
    let wrong = |error: io::Error| fault(format!("{what}: {error}"));
    let mut folders = 0;
    for entry in fs::read_dir(data.join("pgn-history")).map_err(wrong)? {
        let entry = entry?;
        // What a program leaves behind when it is stopped has such a name.
        if !entry.file_name().as_encoded_bytes().starts_with(b".") {
            let owner = fs::read(entry.path().join("owner")).map_err(wrong)?;
            folders += usize::from(owner == path.as_os_str().as_encoded_bytes());
        }
    }
    let found = pgn_states(path, data).map_err(wrong)?.len();
    if (folders, found) != (1, states) {
        let name = path.file_name().unwrap_or_default().display();
        return Err(fault(format!(
            "{what}: {name} has {folders} folders and {found} states instead of {states}"
        )));
    }
    Ok(())
}

/// Fails if the library does not find as many earlier states of these files as it has promised.
fn check_promised(
    data: &Path,
    root: &Path,
    promised: &[(&str, usize)],
    moments: [usize; 2],
) -> Result<()> {
    for (file, promised) in promised {
        let states = pgn_states(&root.join(file), data);
        let states = states.map_err(|error| fault(format!("{file}: {error}")))?;
        let found = states.len();
        if found < *promised {
            let problem = format!("{file} has {found} earlier states instead of {promised}");
            return Err(fault(format!("{problem}, others at the stops {moments:?}")));
        }
    }
    Ok(())
}
