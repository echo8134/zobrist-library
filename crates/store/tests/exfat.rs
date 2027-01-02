//! New files on exFAT, the usual format of USB sticks. macOS has neither hard links there nor a
//! rename that keeps an existing file. The test makes such a drive in an image and mounts it.
#![cfg(target_os = "macos")]

use std::collections::BTreeSet;
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::sync::Barrier;
use std::thread::ScopedJoinHandle;
use std::{env, io, thread};

use tempfile::TempPath;
use zobrist_core::game::{Game, GameBuilder, Outcome, Tag};
use zobrist_core::rules::ChessPosition;
use zobrist_store::{
    Database, DatabaseWriter, GameKey, PendingWrite, PgnBatch, add_pgn_game, append_database_game,
    back_up_database, compose_collection, export_pgn,
};

type Answer<T = ()> = Result<T, Box<dyn Error>>;

/// An image with its drive. Both are gone at the end, also after a failed test. Only a test that is
/// ended from outside leaves them.
struct Drive {
    /// Holds the image and what the test needs beside the drive.
    home: PathBuf,
    device: Option<String>,
    root: PathBuf,
}

impl Drive {
    fn new() -> Answer<Self> {
        let home = env::temp_dir().join(format!("zobrist-exfat-{}", process::id()));
        fs::create_dir(&home)?;
        let mut drive = Self {
            home,
            device: None,
            root: PathBuf::new(),
        };
        let image = drive.home.join("drive.dmg");
        let image = image
            .to_str()
            .ok_or("the temporary folder has no plain name")?;
        let name = format!("ZOB{}", process::id());
        hdiutil(&[
            "create", "-size", "200m", "-fs", "ExFAT", "-volname", &name, image,
        ])?;
        let attached = hdiutil(&["attach", "-nobrowse", image])?;
        // The whole disk comes first, then its partitions. Only the one with the drive has a folder.
        drive.device = attached.split_whitespace().next().map(str::to_owned);
        let mut folders = attached.lines().filter_map(|line| line.split('\t').nth(2));
        let root = folders.find(|folder| !folder.trim().is_empty());
        drive.root = root.ok_or("the drive has no folder")?.trim().into();
        Ok(drive)
    }
}

impl Drop for Drive {
    fn drop(&mut self) {
        let device = self.device.as_deref();
        let detached = device.map(|device| hdiutil(&["detach", "-force", device]));
        fs::remove_dir_all(&self.home).ok();
        if let Some(Err(error)) = detached {
            assert!(thread::panicking(), "the drive is still there: {error}");
        }
    }
}

fn hdiutil(arguments: &[&str]) -> Answer<String> {
    let output = Command::new("hdiutil").args(arguments).output();
    let output = output.map_err(|error| format!("hdiutil did not start: {error}"))?;
    if !output.status.success() {
        return Err(format!("hdiutil {arguments:?}: {output:?}").into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn game(white: &str) -> Game {
    let tags = [("White", white), ("Site", white)].map(|(name, value)| Tag {
        name: name.to_owned(),
        value: value.to_owned(),
    });
    GameBuilder::new(tags.to_vec(), ChessPosition::default()).finish(Outcome::Unknown)
}

fn is_pgn(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "pgn")
}

/// Who plays White in the games of this file.
fn players(path: &Path) -> Answer<Vec<String>> {
    if is_pgn(path) {
        let text = fs::read_to_string(path)?;
        let names = text
            .lines()
            .filter_map(|line| line.strip_prefix("[White \""));
        return Ok(names.map(|name| name.replace("\"]", "")).collect());
    }
    let mut database = Database::open(path)?;
    database.verify()?;
    let games = database.games()?.collect::<Result<Vec<_>, _>>()?;
    let names = games.iter().map(|game| game.tag("White").unwrap_or("?"));
    Ok(names.map(str::to_owned).collect())
}

fn create(path: &Path, white: &str) -> io::Result<()> {
    let mut writer = DatabaseWriter::create(path)?;
    writer.push(&game(white))?;
    writer.finish()
}

/// Right before the database appears, `before` runs.
fn create_from_batch(path: &Path, before: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let mut batch = PgnBatch::new()?;
    batch.push("[White \"Ada\"]\n[Site \"Ada\"]\n[Result \"1-0\"]\n\n1. e4 1-0\n")?;
    let site = GameKey(&[("Site", |value| Some(value.into()))]);
    batch.add_new_to_database(path, None, site, |_| before())?;
    Ok(())
}

fn export(source: &Path, path: &Path) -> io::Result<()> {
    let mut source = Database::open(source).map_err(io::Error::other)?;
    export_pgn(&mut source, path, &PendingWrite::default()).map(drop)
}

fn expect<T: PartialEq + std::fmt::Debug + ?Sized>(found: &T, expected: &T) -> Answer {
    if found == expected {
        return Ok(());
    }
    Err(format!("found {found:?} instead of {expected:?}").into())
}

/// The file that somebody else has put there must still be the same.
fn is_refused(created: io::Result<()>, path: &Path) -> Answer {
    expect(fs::read_to_string(path)?.as_str(), "theirs")?;
    match created {
        Ok(()) => Err("it was not refused".into()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(format!("refused with another reason: {error}").into()),
    }
}

/// While a game is saved into a PGN file, nothing else may take its name. That save would take an
/// empty file there for a PGN without games, and its game would be replaced.
fn is_kept_away(put: &dyn Fn(&Path) -> io::Result<()>, path: &Path) -> Answer {
    let name = path.file_name().and_then(|name| name.to_str());
    let lock = path.with_file_name(format!(".{}.zobrist-lock", name.ok_or("no name")?));
    let save = File::create_new(&lock)?;
    save.lock()?;
    let refused = put(path);
    drop(save);
    fs::remove_file(&lock)?;
    expect(&path.try_exists()?, &false)?;
    match refused {
        Ok(()) => Err("it did not look for the lock".into()),
        Err(error) if error.to_string().starts_with("Another program is saving") => Ok(()),
        Err(error) => Err(format!("refused with another reason: {error}").into()),
    }
}

/// One of them gets the name, and the others hear that it is taken.
fn several_at_once(path: &Path) -> Answer {
    let names = ["Ada", "Bea", "Cleo", "Dora"];
    let mut writers = Vec::new();
    for name in names {
        let mut writer = DatabaseWriter::create(path)?;
        writer.push(&game(name))?;
        writers.push(writer);
    }
    let start = &Barrier::new(names.len());
    let created = thread::scope(|scope| {
        let finish = |writer: DatabaseWriter| {
            scope.spawn(move || {
                start.wait();
                writer.finish()
            })
        };
        let threads: Vec<_> = writers.into_iter().map(finish).collect();
        let finished = threads.into_iter().map(ScopedJoinHandle::join);
        finished.collect::<Result<Vec<_>, _>>()
    });
    let created = created.map_err(|_| "a writer has panicked")?;
    let mut first = Vec::new();
    for (name, created) in names.into_iter().zip(created) {
        match created {
            Ok(()) => first.push(name.to_owned()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            // It came while the first one still held the name.
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
    }
    expect(&first.len(), &1)?;
    expect(&players(path)?, &first)
}

/// Whatever says that it is saved has to be there afterwards.
fn export_beside_a_save(source: &Path, path: &Path) -> Answer {
    let start = Barrier::new(2);
    let (exported, saved) = thread::scope(|scope| {
        let exporting = scope.spawn(|| {
            start.wait();
            export(source, path)
        });
        start.wait();
        let saved = add_pgn_game(path, &game("Late"), None);
        (exporting.join(), saved)
    });
    let exported = exported.map_err(|_| "the export has panicked")?;
    let mut expected = Vec::new();
    if exported.is_ok() {
        expected.push("Ada".to_owned());
    }
    if saved.is_ok() {
        expected.push("Late".to_owned());
    }
    expect(&players(path)?, &expected)
}

type Way<'a> = (&'a str, &'a dyn Fn(&Path) -> io::Result<()>);

#[test]
fn new_files_appear_on_exfat_and_replace_nothing() {
    let drive = Drive::new().unwrap();
    let folder = drive.root.join("games");
    fs::create_dir(&folder).unwrap();
    // Otherwise the rest would pass without the step that it is about. The refused rename removes
    // the first file.
    let [one, other] = ["one", "other"].map(|name| folder.join(name));
    fs::write(&one, "").unwrap();
    let refused = [
        fs::hard_link(&one, &other),
        TempPath::try_from_path(&one)
            .unwrap()
            .persist_noclobber(&other)
            .map_err(|refused| refused.error),
    ];
    let refused = refused.map(|refused| refused.map_err(|error| error.raw_os_error()));
    assert_eq!(refused, [Err(Some(45)); 2], "this drive has another way");

    let [source, second] = ["source", "second"].map(|name| drive.home.join(name));
    create(&source, "Ada").unwrap();
    create(&second, "Bea").unwrap();
    let task = PendingWrite::default;
    let ways: [Way<'_>; 6] = [
        ("export.pgn", &|path| export(&source, path)),
        ("new.zobrist", &|path| create(path, "Ada")),
        ("backup.zobrist", &|path| {
            back_up_database(&source, path, &task()).map(drop)
        }),
        ("copy.zobrist", &|path| {
            compose_collection(std::slice::from_ref(&source), path, &task()).map(drop)
        }),
        ("merged.zobrist", &|path| {
            compose_collection(&[source.clone(), second.clone()], path, &task()).map(drop)
        }),
        ("batch.zobrist", &|path| create_from_batch(path, || Ok(()))),
    ];
    let mut wrong = Vec::new();
    let mut names = BTreeSet::new();
    let mut check = |name: &str, what: &str, answer: &dyn Fn(&Path) -> Answer| {
        names.insert(name.to_owned());
        if let Err(error) = answer(&folder.join(name)) {
            wrong.push(format!("{name}, {what}: {error}"));
        }
    };
    for (name, put) in ways {
        check(name, "and a game into it", &|path| {
            put(path)?;
            let mut expected = players(path)?;
            expect(&expected.first().map(String::as_str), &Some("Ada"))?;
            expected.push("Late".to_owned());
            if is_pgn(path) {
                add_pgn_game(path, &game("Late"), None)?;
            } else {
                append_database_game(path, &game("Late"))?;
            }
            expect(&players(path)?, &expected)
        });
        check(&format!("taken-{name}"), "where a file is", &|path| {
            fs::write(path, "theirs")?;
            is_refused(put(path), path)
        });
        check(&format!("held-{name}"), "while a save holds it", &|path| {
            is_kept_away(put, path)
        });
    }
    check("first.pgn", "two games", &|path| {
        for name in ["Ada", "Late"] {
            add_pgn_game(path, &game(name), None)?;
        }
        expect(players(path)?.join(" ").as_str(), "Ada Late")
    });
    // These find the other file only at the last step.
    check("late.zobrist", "where a file has appeared", &|path| {
        let mut writer = DatabaseWriter::create(path)?;
        writer.push(&game("Ada"))?;
        fs::write(path, "theirs")?;
        is_refused(writer.finish(), path)
    });
    check("late-batch.zobrist", "where a file has appeared", &|path| {
        is_refused(create_from_batch(path, || fs::write(path, "theirs")), path)
    });
    for round in 0..10 {
        check(
            &format!("{round}.zobrist"),
            "four at once",
            &several_at_once,
        );
        check(&format!("{round}.pgn"), "export beside a save", &|path| {
            export_beside_a_save(&source, path)
        });
    }

    // macOS keeps what exFAT has no place for in files that begin like this.
    let left = fs::read_dir(&folder).unwrap();
    let left = left.map(|entry| entry.unwrap().file_name().into_string().unwrap());
    let left: BTreeSet<_> = left.filter(|name| !name.starts_with("._")).collect();
    let unknown: Vec<_> = left.difference(&names).collect();
    if !unknown.is_empty() {
        wrong.push(format!("left behind: {unknown:?}"));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
