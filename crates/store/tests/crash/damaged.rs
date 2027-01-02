//! Changes every byte of a small file. The library has to read the right games or refuse.

use std::fmt::Debug;
use std::fs::{self, File};
use std::num::{NonZeroU64, NonZeroUsize};
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::thread::{self, ScopedJoinHandle};

use zobrist_core::game::Game;
use zobrist_core::rules::ChessPosition;
use zobrist_store::{
    Condition, Database, GameColumn, GameQuery, Name, NameColumn, NameKind, NameQuery, OpenError,
    PendingWrite, PgnGameRow, PositionMatches, append_database_game, upgrade_database,
};

use crate::plan::{self, Content, DATABASE, Files, Plan, game};
use crate::{Counts, Directory, Result, fault, is_full};

const THREADS: usize = 4;

/// A file before its bytes change.
struct Original {
    bytes: Vec<u8>,
    games: Vec<Game>,
    /// Whether it has an earlier version, which only an upgrade reads.
    earlier: bool,
    answers: Answers,
}

/// What the library says about the game with a number, or nothing if it refuses.
type Found = Option<Result<Game, NoSuchGame>>;

#[derive(Debug, PartialEq)]
struct NoSuchGame;

/// What the app gets from a file without comparing all checksums first. There is nothing where the
/// library refuses to answer.
#[derive(Default)]
struct Answers {
    games: Vec<Found>,
    lists: Vec<Option<String>>,
    /// How many games the lists of a player and of the two positions have.
    totals: [usize; 3],
}

/// What a changed byte gets instead: all other values, or some that each change other bits.
fn values(old: u8, place: usize, length: usize) -> Vec<u8> {
    let some = [!old, old ^ 1, old ^ 0x80];
    match (is_full(), length < 4000) {
        (true, true) => (0..=u8::MAX).filter(|value| *value != old).collect(),
        (false, true) => some.to_vec(),
        (_, false) => vec![some[place % some.len()]],
    }
}

pub fn change_every_byte(name: &str) -> Result<Counts> {
    let (_, kind) = name.split_once('/').ok_or("no kind")?;
    let folder = Directory::new(name)?;
    // Several saves in one file, with and without an index, or an earlier version to upgrade.
    let plan = match kind {
        "small" | "unindexed" | "index" => &format!("append/{kind}"),
        version => &version.replace("version-", "upgrade/"),
    };
    let plan = Plan::named(plan)?;
    let mut files = Files::new();
    let earlier = kind.starts_with("version-");
    let saves = if earlier { 0 } else { plan.steps.len() };
    for action in plan.prepare.iter().chain(&plan.steps[..saves]) {
        action.run(&folder.root(), &files)?;
        action.expect(&mut files)?;
    }
    let path = folder.root().join(DATABASE);
    let content = &files[DATABASE];
    let original = Original {
        bytes: fs::read(&path)?,
        games: content.games().to_vec(),
        earlier: matches!(content, Content::Earlier(..)),
        answers: answers(&path, content.games(), 1),
    };
    if !earlier {
        // The answers for the sound file are right, and so the others can be compared with them.
        let found = original.answers.games.iter().flatten().flatten();
        if found.ne(&original.games) || original.answers.lists.iter().any(Option::is_none) {
            return Err(fault("the library finds other games in a sound file"));
        }
        let (player, next) = examples(&original.games)?;
        let plays = |game: &&Game| {
            let tags = [game.tag("White"), game.tag("Black")];
            tags.contains(&Some(player.as_str()))
        };
        let reaches = |game: &&Game| {
            let first = game.steps().next().map(|step| step.position_after());
            first.is_some_and(|own| own.epd() == next.epd())
        };
        let games = original.games.iter();
        let expected = [
            games.clone().filter(plays).count(),
            games.len(),
            games.filter(reaches).count(),
        ];
        if original.answers.totals != expected || expected.contains(&0) {
            let found = original.answers.totals;
            return Err(fault(format!(
                "{found:?} games in the lists instead of {expected:?}"
            )));
        }
    }

    // A file that is not small gets a choice of its bytes, which always has the first ones. The full
    // run takes every byte, except in earlier versions, where each change needs an upgrade.
    let most = match (is_full(), original.bytes.len()) {
        (_, ..4000) => 4000,
        (true, _) if earlier => 5000,
        (true, length) => length,
        (false, _) => 100,
    };
    let step = original.bytes.len() / (most + 1) + 1;
    let places: Vec<_> = (0..original.bytes.len())
        .filter(|place| *place < 64 || place % step == 0)
        .collect();
    let results = thread::scope(|scope| {
        let change = |number| {
            let (name, original, places) = (&name, &original, &places);
            let path = folder.beside(&format!("changed-{number}"));
            move || {
                let places = places.iter().skip(number).step_by(THREADS);
                change_bytes(name, original, places, &path).map_err(|error| error.to_string())
            }
        };
        let threads: Vec<_> = (0..THREADS)
            .map(|number| scope.spawn(change(number)))
            .collect();
        let results = threads.into_iter().map(ScopedJoinHandle::join);
        results.collect::<Vec<_>>()
    });
    let mut counts = Counts::new();
    for result in results {
        let counted = result.map_err(|_| fault(format!("{name}: a thread has panicked")))?;
        for (what, count) in counted? {
            *counts.entry(what).or_default() += count;
        }
    }
    Ok(counts)
}

fn change_bytes<'a>(
    name: &str,
    original: &Original,
    places: impl Iterator<Item = &'a usize>,
    path: &Path,
) -> Result<Counts> {
    let mut counts = Counts::new();
    fs::write(path, &original.bytes)?;
    // Otherwise it would not mean anything that the library refuses a changed file.
    let is_sound = || -> Result<()> {
        let right = check(path, original, 0, 1, &mut Counts::new());
        if !right.map_err(|problem| fault(format!("{name} without a change: {problem}")))? {
            return Err("the library refuses the sound file".into());
        }
        Ok(fs::write(path, &original.bytes)?)
    };
    is_sound()?;
    for &place in places {
        let old = original.bytes[place];
        for (number, value) in values(old, place, original.bytes.len())
            .into_iter()
            .enumerate()
        {
            let file = File::options().write(true).open(path)?;
            file.write_all_at(&[value], place as u64)?;
            let right = check(path, original, number, place, &mut counts).map_err(|problem| {
                fault(format!(
                    "{name} with byte {place} changed from {old} to {value}: {problem}"
                ))
            })?;
            *counts.entry("changes").or_default() += 1;
            *counts
                .entry(if right { "right" } else { "refused" })
                .or_default() += 1;
            // An upgrade and the next save write into the file.
            if original.earlier || number == 0 {
                fs::write(path, &original.bytes)?;
            }
        }
        let file = File::options().write(true).open(path)?;
        file.write_all_at(&[old], place as u64)?;
    }
    is_sound()?;
    Ok(counts)
}

/// Whether the file could still be read. Fails if it holds other games.
fn check(
    path: &Path,
    original: &Original,
    number: usize,
    place: usize,
    counts: &mut Counts,
) -> Result<bool> {
    let games = &original.games;
    let compare = |found: &[Game]| {
        if found == games {
            Ok(())
        } else {
            Err("other games")
        }
    };
    let read = plan::read_database(path);
    let earlier = matches!(read, Err(OpenError::Version { found, .. }) if found < 6);
    if original.earlier && read.is_ok() {
        return Err("an old file opens without an upgrade".into());
    }
    if original.earlier || earlier {
        let before = fs::read(path)?;
        if upgrade_database(path, &PendingWrite::default()).is_err() {
            if fs::read(path)? != before {
                return Err("a failed upgrade has changed the file".into());
            }
            return Ok(false);
        }
        return match plan::read_database(path) {
            Ok(found) => compare(&found).map(|()| true).map_err(Into::into),
            // The changed byte says that there is nothing to upgrade.
            Err(_) if fs::read(path)? == before => Ok(false),
            Err(error) => Err(format!("damaged by the upgrade: {error}").into()),
        };
    }
    let right = match &read {
        Ok(found) => compare(found).map(|()| true)?,
        Err(_) => false,
    };
    // A full run asks for every game of every file, and a quick one for a choice of them.
    let step = if is_full() { 1 } else { games.len() / 8 + 1 };
    if number < 3 {
        let found = answers(path, games, step);
        let expected = (original.answers.games.iter().step_by(step)).zip(&found.games);
        for (number, (expected, found)) in expected.enumerate() {
            if found.is_some() && found != expected {
                return Err(format!("another game instead of {}", number * step + 1).into());
            }
        }
        for (expected, found) in original.answers.lists.iter().zip(&found.lists) {
            if found.is_some() && found != expected {
                return Err(format!("{found:?} instead of {expected:?}").into());
            }
        }
    }
    // A save in a damaged file must not hide the damage or lose more.
    if number == 0 && place.is_multiple_of(2) {
        let extra = game(7000, 0, 10)?;
        let before = fs::read(path)?;
        let Ok(saved) = append_database_game(path, &extra) else {
            if fs::read(path)? != before {
                return Err("a refused save has changed the file".into());
            }
            *counts.entry("refused-saves").or_default() += 1;
            return Ok(right);
        };
        let number = NonZeroU64::new(saved.number).ok_or("saved game number zero")?;
        let found = Database::open(path).and_then(|mut database| database.game(number));
        if saved.number != games.len() as u64 + 1
            || !found.is_ok_and(|game| game.as_ref() == Some(&extra))
        {
            return Err("cannot open the saved game by its number".into());
        }
        let page = NonZeroUsize::new(games.len() / 100 + 1);
        let list = Database::open(path)?.query(&GameQuery::default(), page)?;
        if list.rows.last() != Some(&PgnGameRow::new(saved.number, &extra)) {
            return Err("the list does not show the saved game".into());
        }
        *counts.entry("opened-saves").or_default() += 1;
        match plan::read_database(path) {
            Ok(found) if found[..] != [&games[..], &[extra]].concat() => {
                return Err("other games after a save".into());
            }
            Err(error) if right => return Err(format!("damaged by a save: {error}").into()),
            _ => {}
        }
    }
    Ok(right)
}

/// A player of the first of these games, and the position after the first move of the last.
fn examples(games: &[Game]) -> Result<(String, ChessPosition)> {
    let player = games.first().and_then(|game| game.tag("White"));
    let step = games.last().and_then(|game| game.steps().next());
    let position = step.ok_or("no moves")?.position_after();
    Ok((player.ok_or("no player")?.to_owned(), position))
}

/// Asks for games by their numbers, and for lists of games, positions and names.
fn answers(path: &Path, games: &[Game], step: usize) -> Answers {
    let (Ok(mut database), Ok((player, next))) = (Database::open(path), examples(games)) else {
        return Answers::default();
    };
    let page = NonZeroUsize::MIN;
    let numbers = (0..games.len() as u64).step_by(step);
    let by_player = GameQuery {
        conditions: vec![Condition::Player(Name::Whole(player))],
        ..GameQuery::default()
    };
    let by_white = GameQuery {
        sort: GameColumn::White,
        ..GameQuery::default()
    };
    let names = NameQuery {
        kind: NameKind::Player,
        find: String::new(),
        sort: NameColumn::Games,
        descending: true,
    };
    let of_player = database.query(&by_player, Some(page));
    let of_start = database.search_position(&ChessPosition::default(), None, page);
    let of_next = database.search_position(&next, None, page);
    let total =
        |found: &Result<PositionMatches, _>| found.as_ref().map_or(0, |found| found.games.total);
    Answers {
        games: numbers
            .map(|number| {
                let found = database.game(NonZeroU64::MIN.saturating_add(number));
                Some(found.ok()?.ok_or(NoSuchGame))
            })
            .collect(),
        totals: [
            of_player.as_ref().map_or(0, |found| found.total),
            total(&of_start),
            total(&of_next),
        ],
        lists: vec![
            Some(format!(
                "{:?} with {} games",
                database.id(),
                database.game_count()
            )),
            text(of_player),
            text(of_start),
            text(of_next),
            text(database.query(&GameQuery::default(), Some(page))),
            text(database.query(&by_white, None)),
            text(database.names(&names, page, &[])),
        ],
    }
}

fn text<T: Debug>(answer: Result<T, OpenError>) -> Option<String> {
    answer.ok().map(|answer| format!("{answer:?}"))
}
