//! Takes the readable games out of damaged databases. Every game has to come out as it was saved, or
//! the report has to name it.

#[path = "../../core/tests/shared/random.rs"]
#[expect(dead_code, reason = "other tests use the rest")]
mod random;

use std::collections::HashSet;
use std::error::Error;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{env, fs, io, process, thread};

use random::Random;
use zobrist_core::game::{Game, GameBuilder, Outcome, Tag};
use zobrist_core::pgn;
use zobrist_core::rules::ChessPosition;
use zobrist_store::{
    Database, DatabaseWriter, IncompleteGame, MaybeWrongGame, MissingGames, OpenError,
    PendingWrite, Rescue, RescuedSave, append_database_game, back_up_database, export_pgn,
    replace_database_game, rescue_games,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

struct Directory(PathBuf);

impl Directory {
    fn new(test: &str) -> io::Result<Self> {
        let path = env::temp_dir().join(format!("zobrist-rescue-{test}-{}", process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// Three of four games have a comment and a variation or a start of their own. The others are long.
/// The tags fill several blocks as well.
fn game(number: u64) -> Result<Game> {
    let mut random = Random(number);
    let mut noise = |words| -> String {
        let words = (0..words).map(|_| format!("{:x} ", random.number()));
        words.collect()
    };
    let names = format!(
        "[White \"Player {number}\"]\n[Annotator \"{}\"]\n",
        noise(24)
    );
    let tags = (0..70).map(|tag| format!("[Tag{tag} \"{}\"]\n", number % 7));
    let tags = tags.collect::<Vec<_>>().concat();
    let comment = noise(12);
    let moves = match number % 4 {
        0 => format!("\n{} 1-0", "Nf3 Nf6 Ng1 Ng8 ".repeat(100)),
        1 => format!(
            "[SetUp \"1\"]\n[FEN \"4k3/8/8/8/8/8/4P3/4K3 w - - 0 1\"]\n\n1. e4 {{{comment}}} Kd7 *"
        ),
        _ => format!("\n1. d4 d5 {{{comment}}} (1... Nf6 2. c4) 2. c4 $1 e6 1/2-1/2"),
    };
    let text = [names, tags, moves].concat();
    Ok(pgn::read_single_game(text.as_bytes())
        .ok_or("no game")?
        .game)
}

/// Saves the first of these games at once and the last ones one by one.
fn saved(path: &Path, at_once: usize, games: &[Game]) -> Result<Vec<u8>> {
    let mut writer = DatabaseWriter::create(path)?;
    for game in &games[..at_once] {
        writer.push(game)?;
    }
    writer.finish()?;
    for game in &games[at_once..] {
        append_database_game(path, game)?;
    }
    Ok(fs::read(path)?)
}

/// Rescues the games. A backup gives out either all games or none, whatever a rescue can do.
fn rescued(path: &Path) -> Result<(Rescue, Vec<Game>)> {
    let target = path.with_extension("rescued");
    fs::remove_file(&target).ok();
    let damaged = fs::read(path)?;
    let rescue = rescue_games(path, &target, &PendingWrite::default())?;
    assert!(fs::read(path)? == damaged, "the damaged file has changed");
    let mut database = Database::open(&target)?;
    database.verify()?;
    let games = database
        .games()?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let copy = path.with_extension("backup");
    if back_up_database(path, &copy, &PendingWrite::default()).is_ok() {
        // All games of that save, even if something in the file tells of a later one.
        let whole = rescue.incomplete.is_empty() && rescue.missing.is_empty();
        assert!(whole && rescue.maybe_wrong.is_empty(), "a part: {rescue:?}");
        let mut copied = Database::open(&copy)?;
        let copied = copied
            .games()?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        assert!(copied == games, "the backup differs");
        fs::remove_file(&copy)?;
    }
    assert!(!copy.exists());
    Ok((rescue, games))
}

/// The moves of the main line, and whether the game has more than these.
fn moves(game: &Game) -> (Vec<String>, bool) {
    let counts = game.counts();
    let more = counts.comments + counts.variations > 0;
    (game.steps().map(|step| step.notation()).collect(), more)
}

/// Whether the game is the original without exactly what the report names.
fn lacks_only(game: &Game, original: &Game, report: &IncompleteGame) -> bool {
    let mut left = game.tags().iter().peekable();
    let (mut named, mut unnamed) = (Vec::new(), 0);
    for tag in original.tags() {
        if left.next_if_eq(&tag).is_some() {
        } else if report.lacks.tags.contains(&tag.name) {
            named.push(tag.name.clone());
        } else {
            unnamed += 1;
        }
    }
    let same_moves = if report.lacks.annotations {
        moves(original).1 && moves(game) == (moves(original).0, false)
    } else {
        game.main_line() == original.main_line()
    };
    left.next().is_none()
        && named == report.lacks.tags
        && unnamed == report.lacks.unnamed_tags
        && same_moves
        && game.start_position() == original.start_position()
        && game.result() == original.result()
}

/// Compares what came out with the games of that save. Returns how many of them are surely there
/// without any change.
fn compare(rescue: &Rescue, found: &[Game], games: &[Game]) -> Result<u64> {
    compare_except(rescue, found, games, &[])
}

/// The same, but these may be wrong, because a part of the file is from another version.
fn compare_except(
    rescue: &Rescue,
    found: &[Game],
    games: &[Game],
    mixed: &[MaybeWrongGame],
) -> Result<u64> {
    let mut found = found.iter();
    let mut incomplete = rescue.incomplete.iter().peekable();
    let mut maybe_wrong = rescue.maybe_wrong.iter().peekable();
    let (mut complete, mut new_number, mut gone) = (0, 0, 0);
    for (number, original) in (1..).zip(games) {
        let missing = |missing: &&MissingGames| missing.numbers.contains(&number);
        if let Some(missing) = rescue.missing.iter().find(missing) {
            let mut tags = original.tags().iter();
            assert!(
                missing
                    .known_tags
                    .iter()
                    .all(|tag| tags.any(|own| own == tag))
            );
            gone += 1;
            continue;
        }
        new_number += 1;
        let game = found.next().ok_or("too few games")?;
        let report = incomplete.next_if(|report| report.number == number);
        let unproven = maybe_wrong.next_if(|game| game.number == number);
        assert!(unproven.is_none_or(|game| game.new_number == new_number));
        assert!(report.is_none_or(|report| report.new_number == new_number));
        if unproven.is_some_and(|game| mixed.contains(game)) {
        } else if let Some(report) = report {
            assert!(lacks_only(game, original, report), "game {number}");
        } else {
            assert!(game == original, "game {number} differs without a word");
            complete += u64::from(unproven.is_none());
        }
    }
    assert!(found.next().is_none() && incomplete.next().is_none() && maybe_wrong.next().is_none());
    assert_eq!(rescue.games, new_number);
    if let RescuedSave::Earlier { .. } = rescue.save {
        assert!(rescue.missing_games().is_none_or(|games| games >= gone));
    } else {
        assert_eq!(rescue.missing_games(), Some(gone));
    }
    Ok(complete)
}

/// Changes a byte at this many places all over a file, and for every second one also another byte.
/// Returns how often each case was seen.
fn change_all_over(name: &str, at_once: usize, count: u64, places: usize) -> Result<[usize; 9]> {
    let directory = Directory::new(name)?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..count).map(game).collect::<Result<_>>()?;
    let first = saved(&path, at_once, &games[..at_once])?.len();
    fs::remove_file(&path)?;
    let sound = saved(&path, at_once, &games)?;
    let (rescue, found) = rescued(&path)?;
    assert!(rescue.is_complete() && found == games);

    let mut seen = [0; 9];
    let length = sound.len() - 28;
    for turn in 0..places {
        let (start, twice) = (turn * length / places, turn % 2 == 1);
        let place = 28 + start;
        let mut bytes = sound.clone();
        bytes[place] ^= 1 << (place % 8);
        if twice {
            bytes[28 + (start + length / 4) % length] ^= 1;
        }
        fs::write(&path, &bytes)?;
        let (rescue, found) = rescued(&path)?;
        let count = match rescue.save {
            RescuedSave::Last => games.len(),
            // The record of the last save is damaged.
            RescuedSave::Earlier {
                games_in_last_save, ..
            } => {
                let all = games.len() as u64;
                assert!(games_in_last_save.is_none_or(|games| games == all));
                games.len() - 1
            }
            RescuedSave::AtTheEnd { .. } => return Err("the header is sound".into()),
        };
        let complete = compare(&rescue, &found, &games[..count])?;
        let has = |lacks: fn(&IncompleteGame) -> bool| rescue.incomplete.iter().any(lacks);
        let unnamed = has(|game| game.lacks.unnamed_tags > 0);
        // Damage in the first save costs the games of later ones at most the names of their tags.
        if place < first && !twice && !unnamed {
            let lacking = rescue.incomplete.last().map_or(0, |game| game.number);
            let gone = rescue.missing.last().map_or(0, |last| *last.numbers.end());
            assert!(lacking.max(gone) <= at_once as u64, "byte {place}");
        }
        // Only an index finds the games of this save behind a row that cannot be read.
        let gap = |missing: &&MissingGames| missing.known_tags.is_empty();
        if !twice
            && !unnamed
            && let Some(gap) = rescue.missing.iter().find(gap)
        {
            let behind = *gap.numbers.end() + 1..=at_once as u64;
            let marked = rescue.maybe_wrong.iter().map(|game| game.number);
            let missing = rescue
                .missing
                .iter()
                .flat_map(|games| games.numbers.clone());
            let named: HashSet<_> = marked.chain(missing).collect();
            assert!(behind.into_iter().all(|number| named.contains(&number)));
        }
        // Only an index finds comments behind those that cannot be read.
        let gap = |game: &&IncompleteGame| game.lacks.annotations && game.number <= at_once as u64;
        if !twice && let Some(gap) = rescue.incomplete.iter().find(gap) {
            for number in gap.number + 1..=at_once as u64 {
                let lacking = rescue.incomplete.iter().find(|game| game.number == number);
                let marked = rescue.maybe_wrong.iter().any(|game| game.number == number);
                let missing = |games: &MissingGames| games.numbers.contains(&number);
                let named = lacking.is_some_and(|game| game.lacks.annotations)
                    || marked
                    || rescue.missing.iter().any(missing);
                assert!(named || !moves(&games[usize::try_from(number)? - 1]).1);
            }
        }
        let misses = |games: fn(&MissingGames) -> bool| rescue.missing.iter().any(games);
        for (seen, now) in seen.iter_mut().zip([
            rescue.is_complete(),
            // Only an index knows where the games behind a damaged row are.
            misses(|games| games.known_tags.is_empty() && *games.numbers.end() < 140),
            misses(|games| !games.known_tags.is_empty()),
            has(|game| game.new_number != game.number),
            has(|game| game.lacks.annotations),
            has(|game| !game.lacks.tags.is_empty()),
            unnamed,
            complete > 0 && !rescue.is_complete(),
            // Each game has a value of its own, and only an index finds those behind damage.
            !twice
                && has(|game| !game.lacks.tags.is_empty() && game.number < 100)
                && !has(|game| game.number == 140),
        ]) {
            *seen += usize::from(now);
        }
    }
    Ok(seen)
}

#[test]
fn a_game_comes_out_as_it_was_saved_or_the_report_names_it() -> Result<()> {
    let seen = change_all_over("with-an-index", 140, 142, 28)?;
    assert!(seen.iter().all(|seen| *seen > 0), "{seen:?}");
    Ok(())
}

#[test]
fn games_without_an_index_come_out_too() -> Result<()> {
    let seen = change_all_over("without-an-index", 100, 101, 12)?;
    // Nothing finds the games behind a damaged row here, and the values share a block with the names.
    assert!([4, 6, 7].iter().all(|case| seen[*case] > 0), "{seen:?}");
    Ok(())
}

#[test]
fn a_damaged_last_save_costs_no_earlier_game() -> Result<()> {
    let directory = Directory::new("last-save")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..61).map(game).collect::<Result<_>>()?;
    let before = saved(&path, 60, &games[..60])?.len();
    append_database_game(&path, &games[60])?;
    let sound = fs::read(&path)?;
    let saves = Database::open(&path)?
        .saves()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let state = usize::try_from(u64::from_le_bytes(sound[12..20].try_into()?))?;
    let mut seen = [0; 3];
    let length = sound.len() - before;
    let places = (0..16).map(|place| before + place * length / 16);
    // The number of games, which has a checksum with the time and the name, and then the ID.
    for place in places.chain([state + 20, state + 60]) {
        let mut bytes = sound.clone();
        bytes[place] ^= 1;
        fs::write(&path, &bytes)?;
        let (rescue, found) = rescued(&path)?;
        let (case, count) = match rescue.save {
            RescuedSave::Last => (0, 61),
            RescuedSave::Earlier {
                saved,
                games_in_last_save,
            } => {
                assert_eq!(saved, saves[1].0);
                let known = (place >= state + 36).then_some(61);
                assert_eq!(games_in_last_save, known, "byte {place}");
                let missing = known.map(|games| games - rescue.games);
                assert_eq!(rescue.missing_games(), missing);
                (1 + usize::from(known.is_some()), 60)
            }
            RescuedSave::AtTheEnd { .. } => return Err("the header is sound".into()),
        };
        seen[case] += 1;
        let complete = compare(&rescue, &found, &games[..count])?;
        assert!(complete >= 60, "byte {place}");
    }
    assert!(seen.iter().all(|seen| *seen > 0), "{seen:?}");

    // Only the start of the file or only its end still leads to the lost save.
    for place in [12..28, sound.len() - 16..sound.len()] {
        let mut bytes = sound.clone();
        bytes[place].fill(0);
        bytes[state + 60] ^= 1;
        fs::write(&path, &bytes)?;
        let (rescue, found) = rescued(&path)?;
        let save = RescuedSave::Earlier {
            saved: saves[1].0,
            games_in_last_save: Some(61),
        };
        assert_eq!((rescue.save, rescue.missing_games()), (save, Some(1)));
        assert_eq!(compare(&rescue, &found, &games[..60])?, 60);
    }
    Ok(())
}

#[test]
fn a_rescue_says_that_a_later_save_lies_behind_the_one_that_it_used() -> Result<()> {
    let directory = Directory::new("behind")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..7).map(game).collect::<Result<_>>()?;
    let before = saved(&path, 5, &games[..5])?;
    let (first, _) = Database::open(&path)?.saves().next().ok_or("no save")??;
    for game in &games[5..] {
        append_database_game(&path, game)?;
    }
    // The start of the file was not written again, as after a loss of power.
    let mut bytes = fs::read(&path)?;
    bytes[..28].copy_from_slice(&before[..28]);
    fs::write(&path, &bytes)?;
    assert_eq!(Database::open(&path)?.game_count(), 5);
    let target = directory.0.join("target");
    let rescue = rescue_games(&path, &target, &PendingWrite::default())?;
    let save = RescuedSave::Earlier {
        saved: first,
        games_in_last_save: Some(7),
    };
    assert_eq!((rescue.games, rescue.save), (5, save));
    assert_eq!(rescue.missing_games(), Some(2));
    assert!(!rescue.is_complete());
    Ok(())
}

#[test]
fn a_report_about_lost_saves_is_never_better_than_the_truth() -> Result<()> {
    let directory = Directory::new("lost-saves")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..10).map(game).collect::<Result<_>>()?;
    let mut files = vec![saved(&path, 6, &games[..6])?];
    for game in &games[6..] {
        append_database_game(&path, game)?;
        files.push(fs::read(&path)?);
    }
    let database = Database::open(&path)?;
    let times = database
        .saves()
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let last = &files[4];
    let states = [
        number(&files[2], 12)?,
        number(&files[3], 12)?,
        number(last, 12)?,
    ];
    let with_start = |mut file: Vec<u8>, start: &[u8]| {
        file[..28].copy_from_slice(&start[..28]);
        file
    };
    let changed = |mut file: Vec<u8>, places: &[usize]| {
        for place in places {
            file[*place] ^= 1;
        }
        file
    };
    let mut without_end = with_start(last.clone(), &files[3]);
    let end = without_end.len();
    without_end[end - 300..].fill(0);
    let mut wrong = Vec::new();
    // The first 36 bytes of a state are the record of the save.
    for (case, bytes, count) in [
        (
            "only the start is from the last save",
            with_start(files[3].clone(), last),
            9,
        ),
        (
            "the same after three saves",
            with_start(files[1].clone(), last),
            7,
        ),
        (
            "cut off where the save before ended",
            last[..files[3].len()].to_vec(),
            9,
        ),
        (
            "an old start, and the end is cut off",
            with_start(last[..end - 10].to_vec(), &files[1]),
            7,
        ),
        (
            "no record of the last save, the one before damaged",
            changed(last.clone(), &[states[2] + 20, states[1] + 60]),
            8,
        ),
        (
            "an old start, no record of the last save",
            changed(with_start(last.clone(), &files[3]), &[states[2] + 20]),
            9,
        ),
        ("an old start, and zeros at the end", without_end, 9),
    ] {
        fs::write(&path, &bytes)?;
        let (rescue, found) = rescued(&path)?;
        assert_eq!(
            compare(&rescue, &found, &games[..count])?,
            count as u64,
            "{case}"
        );
        let save = RescuedSave::Earlier {
            saved: times[10 - count].0,
            games_in_last_save: None,
        };
        if (rescue.save, rescue.missing_games()) != (save, None) || rescue.is_complete() {
            wrong.push((case, rescue.save, rescue.missing_games()));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");

    // The start names the save right before the one at the end, so nothing later is lost.
    let bytes = changed(with_start(last.clone(), &files[3]), &[states[1] + 60]);
    fs::write(&path, &bytes)?;
    let (rescue, found) = rescued(&path)?;
    assert_eq!(compare(&rescue, &found, &games)?, 10);
    assert_eq!(rescue.save, RescuedSave::AtTheEnd { saved: times[0].0 });
    Ok(())
}

#[test]
fn a_start_that_names_another_save_at_the_same_place_is_not_taken_for_damage() -> Result<()> {
    let directory = Directory::new("same-place")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..3).map(game).collect::<Result<_>>()?;
    let base = saved(&path, 3, &games)?;
    // Two copies of a database each get a game of the same size.
    let result = |result: &str| -> Result<(Vec<Game>, Vec<u8>)> {
        let text = format!("[White \"Player\"]\n\n1. e4 e5 {result}");
        let added = pgn::read_single_game(text.as_bytes()).ok_or("no game")?;
        fs::write(&path, &base)?;
        append_database_game(&path, &added.game)?;
        Ok(([&games[..], &[added.game]].concat(), fs::read(&path)?))
    };
    let (_, newer) = result("1-0")?;
    let (games, mut bytes) = result("0-1")?;
    let (saved, _) = Database::open(&path)?.saves().next().ok_or("no save")??;
    assert_eq!(number(&newer, 12)?, number(&bytes, 12)?);
    assert_ne!(newer[24..28], bytes[24..28]);

    // Only the first page of one of them has reached the other one.
    bytes[..28].copy_from_slice(&newer[..28]);
    fs::write(&path, &bytes)?;
    let (rescue, found) = rescued(&path)?;
    assert_eq!(compare(&rescue, &found, &games)?, 4);
    let save = RescuedSave::Earlier {
        saved,
        games_in_last_save: None,
    };
    assert_eq!(rescue.save, save);
    assert_eq!(rescue.missing_games(), None);
    assert!(!rescue.is_complete());
    Ok(())
}

#[test]
fn the_end_of_an_older_longer_file_says_nothing_about_the_last_save() -> Result<()> {
    let directory = Directory::new("longer")?;
    let path = directory.0.join("games.zobrist");
    let older: Vec<_> = (20..31).map(game).collect::<Result<_>>()?;
    let older = saved(&path, 1, &older)?;
    fs::remove_file(&path)?;
    let games: Vec<_> = (0..12).map(game).collect::<Result<_>>()?;
    let before = saved(&path, 11, &games[..11])?.len();
    append_database_game(&path, &games[11])?;
    let newer = fs::read(&path)?;
    assert!(newer.len() < older.len());
    let mixed = [&newer, &older[newer.len()..]].concat();

    // One game of the last save is lost, and the older file had fewer games.
    let mut bytes = mixed.clone();
    bytes[before + 4] ^= 1;
    fs::write(&path, &bytes)?;
    let (rescue, found) = rescued(&path)?;
    assert_eq!(compare(&rescue, &found, &games)?, 11);
    assert_eq!((rescue.missing.len(), rescue.missing_games()), (1, None));

    // The last save is lost, and its place lies before that of the older one.
    let mut bytes = mixed;
    bytes[number(&newer, 12)? + 60] ^= 1;
    fs::write(&path, &bytes)?;
    let target = directory.0.join("target");
    let rescue = rescue_games(&path, &target, &PendingWrite::default())?;
    assert_eq!(rescue.missing_games(), None);
    assert!(!rescue.is_complete());
    Ok(())
}

#[test]
fn a_value_that_is_counted_over_a_damaged_table_is_marked() -> Result<()> {
    let directory = Directory::new("counted")?;
    let path = directory.0.join("games.zobrist");
    let mut random = Random(0);
    let mut noise = |length| -> String {
        let letters = (0..length).map(|_| char::from(b'0' + (random.number() >> 58) as u8));
        letters.collect()
    };
    // Each save keeps a segment of its own, because the one before is more than twice as large.
    let mut games = Vec::new();
    for (value, comment) in [(120_000, 0), (50_000, 0), (100, 20_000)] {
        let tag = Tag {
            name: "Annotator".to_owned(),
            value: noise(value),
        };
        let mut builder = GameBuilder::new(vec![tag], ChessPosition::default());
        if comment > 0 {
            builder.comment(noise(comment));
        }
        games.push(builder.finish(Outcome::Unknown));
    }
    let mut bytes = saved(&path, 1, &games)?;
    let state = number(&bytes, 12)?;
    assert_eq!(bytes[state + 44..state + 52], [3, 0, 0, 0, 0, 0, 0, 0]);
    let table = |segment: usize| -> Result<_> {
        let entry = state + 68 + 68 * segment;
        Ok(number(&bytes, entry)? + number(&bytes, entry + 56)?)
    };
    let [first, last] = [table(0)?, table(2)?];
    // The value of the first game is lost, so the others are counted from the end. There the
    // checksum of the first of two blocks is wrong, which costs the last game but not its value.
    bytes[first - 1] ^= 1;
    bytes[last + 8] ^= 1;
    fs::write(&path, &bytes)?;
    let (rescue, found) = rescued(&path)?;
    compare(&rescue, &found, &games)?;
    assert!(found[1] == games[1], "the value was not found");
    let marked: Vec<_> = rescue.maybe_wrong.iter().map(|game| game.number).collect();
    assert_eq!(marked, [2]);
    Ok(())
}

#[test]
fn a_rescue_that_finds_no_game_makes_no_database() -> Result<()> {
    let directory = Directory::new("empty")?;
    let path = directory.0.join("games.zobrist");
    let target = directory.0.join("target");
    saved(&path, 0, &[])?;
    let (rescue, found) = rescued(&path)?;
    assert!(rescue.is_complete() && found.is_empty());

    // The save before the damaged one is sound and had no game yet.
    append_database_game(&path, &game(0)?)?;
    let mut bytes = fs::read(&path)?;
    let state = usize::try_from(u64::from_le_bytes(bytes[12..20].try_into()?))?;
    bytes[state + 60] ^= 1;
    fs::write(&path, &bytes)?;
    assert!(is_refused(rescue_games(
        &path,
        &target,
        &PendingWrite::default()
    )));
    assert!(!target.exists());
    Ok(())
}

/// Whether the file is refused as damaged.
fn is_refused(rescue: io::Result<Rescue>) -> bool {
    let Err(error) = rescue else { return false };
    let refused = error.get_ref().and_then(|error| error.downcast_ref());
    matches!(refused, Some(OpenError::Damaged)) || error.kind() == io::ErrorKind::InvalidData
}

/// The number of this size at a byte of a state.
fn number(bytes: &[u8], at: usize) -> Result<usize> {
    let number = bytes[at..at + 8].try_into()?;
    Ok(usize::try_from(u64::from_le_bytes(number))?)
}

/// Lets the file name this state at its end, with right checksums.
fn name_state(file: &mut Vec<u8>, mut state: Vec<u8>) -> Result<()> {
    let save = crc32fast::hash(&state[..32]).to_le_bytes();
    state[32..36].copy_from_slice(&save);
    let mut place = (file.len() as u64).to_le_bytes().to_vec();
    place.extend(u32::try_from(state.len())?.to_le_bytes());
    place.extend(crc32fast::hash(&state).to_le_bytes());
    file.extend(state);
    file.extend([0; 16]);
    file.extend(&place);
    file[12..28].copy_from_slice(&place);
    Ok(())
}

/// Damages the blocks of games one after the other and compares with the games of the file. Returns
/// how many games were marked, and how many of these are wrong.
fn mixed(path: &Path, bytes: &[u8], games: &[Game], damage: &[usize]) -> Result<(usize, usize)> {
    let (mut marked, mut wrong) = (0, 0);
    for place in damage {
        let mut bytes = bytes.to_vec();
        bytes[*place] ^= 1;
        fs::write(path, &bytes)?;
        // All moves can lie in this block.
        let Ok((rescue, found)) = rescued(path) else {
            continue;
        };
        compare_except(&rescue, &found, games, &rescue.maybe_wrong)?;
        marked += rescue.maybe_wrong.len();
        for MaybeWrongGame { number, new_number } in &rescue.maybe_wrong {
            let original = &games[usize::try_from(*number)? - 1];
            let new = &found[usize::try_from(*new_number)? - 1];
            let report = rescue.incomplete.iter().find(|game| game.number == *number);
            let same = match report {
                Some(report) => lacks_only(new, original, report),
                None => new == original,
            };
            wrong += usize::from(!same);
        }
        assert!(rescue.maybe_wrong.is_empty() || !rescue.is_complete());
    }
    Ok((marked, wrong))
}

#[test]
fn games_of_an_older_version_of_the_file_are_named() -> Result<()> {
    let directory = Directory::new("older")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..40).map(game).collect::<Result<_>>()?;
    let older = saved(&path, games.len(), &games)?;
    let mut tried = 0;
    for changed in (0..games.len()).step_by(4) {
        // The same games after the result of one was corrected.
        let mut newer = games.clone();
        let old = &games[changed];
        let mut builder = GameBuilder::new(old.tags().to_vec(), ChessPosition::default());
        for step in old.steps() {
            let played = step.notation().parse().map_err(|_| "no move")?;
            builder.play(played).map_err(|_| "not legal")?;
        }
        newer[changed] = builder.finish(Outcome::Draw);
        fs::remove_file(&path)?;
        let mut bytes = saved(&path, newer.len(), &newer)?;
        let state = number(&bytes, 12)?;
        // Everything but the checksum of the table.
        let layout = state + 68..state + 132;
        if number(&older, 12)? != state || older[layout.clone()] != bytes[layout] {
            continue;
        }
        tried += 1;
        // A write that did not finish left everything before the state as it was.
        bytes[28..state].copy_from_slice(&older[28..state]);
        fs::write(&path, &bytes)?;
        assert!(Database::open(&path).is_err());
        let (rescue, found) = rescued(&path)?;
        assert_eq!(rescue.maybe_wrong.len(), 40);
        assert!(!rescue.is_complete() && found == games);
        compare_except(&rescue, &found, &newer, &rescue.maybe_wrong)?;
    }
    assert!(tried > 0);
    Ok(())
}

#[test]
fn games_of_a_damaged_table_come_out_and_are_named() -> Result<()> {
    let directory = Directory::new("table")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..141).map(game).collect::<Result<_>>()?;
    let before = saved(&path, 140, &games[..140])?;
    append_database_game(&path, &games[140])?;
    let sound = fs::read(&path)?;
    let first = number(&before, 12)?;
    let table = number(&before, first + 68)? + number(&before, first + 124)?;
    let lengths = (0..5).map(|part| number(&before, first + 84 + 8 * part));
    let length: usize = lengths.sum::<Result<_>>()?;
    let (mut out, mut without_moves) = (0, 0);
    // Each block of 16 KiB has an end and a checksum there.
    for place in (table..).step_by(4).take(length.div_ceil(16 * 1024) * 2) {
        let mut bytes = sound.clone();
        bytes[place] ^= 1;
        fs::write(&path, &bytes)?;
        let (rescue, found) = rescued(&path)?;
        assert_eq!(compare(&rescue, &found, &games)?, 0);
        // The game of the later save has the names of its tags from the first one, or none.
        let mut incomplete = rescue.incomplete.iter();
        let nameless = incomplete.any(|game| game.number == 141 && game.lacks.unnamed_tags > 0);
        let marked = rescue.maybe_wrong.len() as u64 + u64::from(nameless);
        assert_eq!(marked, rescue.games);
        let mut missing = rescue.missing.iter();
        assert!(missing.all(|missing| missing.known_tags.is_empty()));
        // The rows of these games are there, so the next ones come out again.
        let gap = rescue
            .missing
            .first()
            .map(|missing| *missing.numbers.start());
        without_moves += usize::from(gap.is_some_and(|first| first > 1));
        out += rescue.games;
    }
    assert!(out > 700 && without_moves > 0, "{out} {without_moves}");
    Ok(())
}

/// A game whose moves can be read from the place of another one.
fn knights(number: u64) -> Result<Game> {
    let tags = game(number)?.tags().to_vec();
    let mut builder = GameBuilder::new(tags, ChessPosition::default());
    let moves = [
        ["Nf3", "Nf6", "Ng1", "Ng8"],
        ["Nc3", "Nc6", "Nb1", "Nb8"],
        ["Na3", "Na6", "Nb1", "Nb8"],
    ];
    let turn = usize::try_from(number % 3)?;
    for played in moves[turn].repeat(turn + 1) {
        let played = played.parse().map_err(|_| "no move")?;
        builder.play(played).map_err(|_| "not legal")?;
    }
    Ok(builder.finish(Outcome::Unknown))
}

#[test]
fn games_that_only_an_old_index_finds_are_named() -> Result<()> {
    let directory = Directory::new("old-index")?;
    let path = directory.0.join("games.zobrist");
    let mut games: Vec<_> = (0..140).map(knights).collect::<Result<_>>()?;
    let older = saved(&path, games.len(), &games)?;
    fs::remove_file(&path)?;
    // An index names the place of every 32nd game and tag value. Here these are other ones.
    for pair in games[1..].as_chunks_mut::<2>().0 {
        pair.swap(0, 1);
    }
    let sound = saved(&path, games.len(), &games)?;
    let index = |bytes: &[u8]| -> Result<_> {
        let state = number(bytes, 12)?;
        let start = number(bytes, state + 136)?;
        Ok((state, start..start + number(bytes, state + 144)?))
    };
    let (_, old) = index(&older)?;
    let (state, _) = index(&sound)?;
    let mut entry = sound[state..sound.len() - 32].to_vec();
    entry[68 + 68..][..8].copy_from_slice(&(state as u64).to_le_bytes());
    entry[68 + 76..][..8].copy_from_slice(&(old.len() as u64).to_le_bytes());
    let mut bytes = sound[..state].to_vec();
    bytes.extend(&older[old]);
    name_state(&mut bytes, entry)?;
    fs::write(&path, &bytes)?;
    // The ordinary reader needs no index to read all games.
    let (rescue, found) = rescued(&path)?;
    assert!(rescue.is_complete() && found == games);

    let length = state - 28;
    let damage: Vec<_> = (0..16).map(|place| 28 + place * length / 16).collect();
    let (marked, wrong) = mixed(&path, &bytes, &games, &damage)?;
    assert!(marked > 0 && wrong > 0, "{marked} {wrong}");
    Ok(())
}

/// A file with one segment of these parts and right checksums everywhere. The blocks are not
/// packed.
fn made_up(parts: [&[u8]; 5], games: u64, values: u64) -> Result<Vec<u8>> {
    let all = parts.concat();
    let (mut file, mut ends, mut checksums) = (b"ZOBRIST\0".to_vec(), Vec::new(), Vec::new());
    file.extend(6_u32.to_le_bytes());
    file.extend([0; 16]);
    for block in all.chunks(16 * 1024) {
        let block = [&[0], block].concat();
        file.extend(&block);
        ends.push(u32::try_from(file.len() - 28)?);
        checksums.push(crc32fast::hash(&block));
    }
    let packed = file.len() as u64 - 28;
    let table = ends.iter().chain(&checksums);
    let table: Vec<_> = table.flat_map(|number| number.to_le_bytes()).collect();
    file.extend(&table);
    let lengths = parts.map(|part| part.len() as u64);
    name_state(
        &mut file,
        one_segment(games, values, lengths, packed, &table),
    )?;
    Ok(file)
}

/// A state with one segment at the start of the file.
fn one_segment(games: u64, values: u64, lengths: [u64; 5], packed: u64, table: &[u8]) -> Vec<u8> {
    let bytes = |numbers: &[u64]| -> Vec<u8> {
        let numbers = numbers.iter();
        numbers.flat_map(|number| number.to_le_bytes()).collect()
    };
    let counts = [1_u32.to_le_bytes(), [0; 4]].concat();
    [
        bytes(&[0, 5, games, 77]),
        vec![0; 4],
        bytes(&[values]),
        counts,
        vec![9; 16],
        bytes(&[28, games]),
        bytes(&lengths),
        bytes(&[packed]),
        crc32fast::hash(table).to_le_bytes().to_vec(),
    ]
    .concat()
}

/// Two games without moves. The second has a comment. Both have the same tag.
const ROWS: &[u8] = &[0, 0, 1, 0, 0, 16, 0, 1, 0, 0];
const COMMENTS: &[u8] = &[5, 1, b'c', 0];

#[test]
fn a_file_that_contradicts_itself_is_refused() -> Result<()> {
    let directory = Directory::new("made-up")?;
    let path = directory.0.join("games.zobrist");
    let target = directory.0.join("target");
    let more = |part: &[u8]| [part, &[0]].concat();
    let (rows, comments) = (more(ROWS), more(COMMENTS));
    let values = b"\x01v";
    let sound = made_up([ROWS, &[], COMMENTS, b"\x01N", values], 2, 1)?;
    fs::write(&path, sound)?;
    let (rescue, found) = rescued(&path)?;
    assert!(rescue.is_complete() && found.len() == 2);

    for (case, bytes) in [
        // A part goes on behind its last game.
        made_up([&rows, &[], COMMENTS, b"\x01N", values], 2, 1)?,
        made_up([ROWS, &[0, 0], COMMENTS, b"\x01N", values], 2, 1)?,
        made_up([ROWS, &[], &comments, b"\x01N", values], 2, 1)?,
        // There are more or fewer values than the state says.
        made_up([ROWS, &[], COMMENTS, b"\x01N", values], 2, 0)?,
        made_up([ROWS, &[], COMMENTS, b"\x01N", values], 2, 2)?,
    ]
    .iter()
    .enumerate()
    {
        fs::write(&path, bytes)?;
        let rescue = rescue_games(&path, &target, &PendingWrite::default());
        assert!(is_refused(rescue), "case {case}");
        assert!(!target.exists());
    }
    Ok(())
}

#[test]
fn a_game_with_too_many_long_tags_is_missing_and_the_others_come_out() -> Result<()> {
    let directory = Directory::new("too-large")?;
    let path = directory.0.join("games.zobrist");
    // The first game names a value of 4 MiB so often that it takes more than a game may have.
    let mut rows = vec![0, 0, 0xc8, 1];
    rows.extend([0, 0].repeat(200));
    rows.extend([0, 0, 1, 0, 1]);
    let length = 4 << 20;
    let mut values = vec![0x80, 0x80, 0x80, 2];
    values.resize(4 + length, b'a');
    values.extend(b"\x01v");
    fs::write(&path, made_up([&rows, &[], &[], b"\x01N", &values], 2, 2)?)?;
    let strict = Database::open(&path)?.games()?.next().ok_or("no game")?;
    assert!(strict.is_err());

    let target = directory.0.join("target");
    let rescue = rescue_games(&path, &target, &PendingWrite::default())?;
    let missing = MissingGames {
        numbers: 1..=1,
        known_tags: Vec::new(),
    };
    assert_eq!((rescue.games, rescue.missing), (1, vec![missing]));
    let mut target = Database::open(&target)?;
    let found = target
        .games()?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(found[0].tags()[0].value, "v");
    Ok(())
}

#[test]
fn a_rescue_can_be_cancelled_while_it_reads_the_games() -> Result<()> {
    let directory = Directory::new("cancelled")?;
    let path = directory.0.join("games.zobrist");
    // A state that promises a billion games without a block that can be read.
    let table = vec![0; 2 << 20];
    let rows = table.len() as u64 / 8 * 16 * 1024;
    let mut file = b"ZOBRIST\0\x06\0\0\0".to_vec();
    file.extend([0; 16]);
    file.extend(&table);
    let state = one_segment(rows / 4, 0, [rows, 0, 0, 0, 0], 0, &table);
    name_state(&mut file, state)?;
    fs::write(&path, file)?;
    let task = PendingWrite::default();
    let rescue = thread::scope(|scope| {
        let rescue = scope.spawn(|| rescue_games(&path, &directory.0.join("target"), &task));
        // It makes a folder for the new database when it begins with the games.
        while fs::read_dir(&directory.0)?.count() < 2 && !rescue.is_finished() {
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(50));
        task.abandon();
        rescue
            .join()
            .map_err(|_| io::Error::other("a panic"))
            .flatten()
    });
    assert_eq!(rescue.unwrap_err().kind(), io::ErrorKind::Interrupted);
    Ok(())
}

#[test]
fn a_game_that_was_replaced_in_a_lost_save_comes_out_as_it_was_before() -> Result<()> {
    let directory = Directory::new("replaced")?;
    let path = directory.0.join("games.zobrist");
    // Only a file of more than 10 MiB keeps the earlier game, and only if the large one can stay.
    let mut random = Random(0);
    let mut large = GameBuilder::new(Vec::new(), ChessPosition::default());
    let letters = (0..15_000_000).map(|_| char::from(b'0' + (random.number() >> 58) as u8));
    large.comment(letters.collect());
    let games = [large.finish(Outcome::Unknown), game(0)?, game(1)?, game(2)?];
    let before = saved(&path, 1, &games)?;
    let database = Database::open(&path)?;
    let (id, first) = (database.id(), database.saves().next().ok_or("no save")??);
    drop(database);
    let (second, new) = (NonZeroU64::new(2).ok_or("zero")?, game(9)?);
    replace_database_game(&path, id, second, &new, &games[1])?;
    let mut bytes = fs::read(&path)?;
    assert!(bytes[28..before.len()] == before[28..], "a new file");
    let state = u64::from_le_bytes(bytes[12..20].try_into()?);
    bytes[usize::try_from(state)? + 20] ^= 1;
    fs::write(&path, &bytes)?;

    let (rescue, found) = rescued(&path)?;
    assert!(found == games, "another game");
    // No list can name the game, but the report does not call this the last save.
    assert!(rescue.incomplete.is_empty() && rescue.missing.is_empty() && !rescue.is_complete());
    let save = RescuedSave::Earlier {
        saved: first.0,
        // The damaged byte was a part of this number.
        games_in_last_save: None,
    };
    assert_eq!(rescue.save, save);
    Ok(())
}

#[test]
fn a_damaged_header_costs_no_game() -> Result<()> {
    let directory = Directory::new("header")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..5).map(game).collect::<Result<_>>()?;
    let sound = saved(&path, 2, &games)?;
    let (saved, _) = Database::open(&path)?.saves().next().ok_or("no save")??;
    for place in 0..28 {
        let mut bytes = sound.clone();
        bytes[place] ^= 0x10;
        fs::write(&path, &bytes)?;
        if (8..12).contains(&place) {
            // The file can come from a later version, whose games this one could read wrongly.
            assert!(rescued(&path).is_err());
            continue;
        }
        let (rescue, found) = rescued(&path)?;
        assert_eq!(compare(&rescue, &found, &games)?, 5, "byte {place}");
        // Without its first bytes the file is no database, but the start still names the save.
        let save = if place < 8 || Database::open(&path).is_ok() {
            RescuedSave::Last
        } else {
            RescuedSave::AtTheEnd { saved }
        };
        assert_eq!(rescue.save, save, "byte {place}");
    }
    // The offset, the checksum and all of the place. Without the checksum, the start could name
    // another save, even at the same offset.
    let unknown = RescuedSave::Earlier {
        saved,
        games_in_last_save: None,
    };
    let at_the_end = RescuedSave::AtTheEnd { saved };
    for (zeros, save) in [
        ([12..20, 0..0], at_the_end),
        ([24..28, 0..0], unknown),
        ([12..28, 0..0], at_the_end),
        ([12..20, 24..28], unknown),
    ] {
        let mut bytes = sound.clone();
        for zeros in zeros.clone() {
            bytes[zeros].fill(0);
        }
        fs::write(&path, &bytes)?;
        let (rescue, found) = rescued(&path)?;
        assert_eq!(compare(&rescue, &found, &games)?, 5);
        assert_eq!(rescue.save, save, "{zeros:?}");
        assert!(!rescue.is_complete());
    }

    // A file without its end still has the saves before that.
    fs::write(&path, &sound[..sound.len() - 40])?;
    let (rescue, found) = rescued(&path)?;
    assert!(matches!(rescue.save, RescuedSave::Earlier { .. }));
    assert_eq!(rescue.missing_games(), None);
    assert_eq!(compare(&rescue, &found, &games[..4])?, 4);

    // The search reads a MiB at once. The place of a save can begin in one and end in the next.
    let mut bytes = sound.clone();
    bytes[12..28].fill(1);
    for behind in (1 << 20) - 17..=1 << 20 {
        bytes.truncate(sound.len());
        bytes.resize(sound.len() + behind, 0);
        fs::write(&path, &bytes)?;
        let target = directory.0.join("target");
        let rescue = rescue_games(&path, &target, &PendingWrite::default())?;
        assert_eq!(rescue.games, 5);
        fs::remove_file(&target)?;
    }
    Ok(())
}

#[test]
fn zeros_at_the_start_cost_only_the_games_there() -> Result<()> {
    let directory = Directory::new("zeros")?;
    let path = directory.0.join("games.zobrist");
    let games: Vec<_> = (0..140).map(game).collect::<Result<_>>()?;
    let sound = saved(&path, games.len(), &games)?;
    // The place of the last save, and then also the first bytes of the first block.
    for (end, least) in [(28, 140), (32, 1)] {
        let mut bytes = sound.clone();
        bytes[12..end].fill(0);
        fs::write(&path, &bytes)?;
        let (rescue, found) = rescued(&path)?;
        assert!(matches!(rescue.save, RescuedSave::AtTheEnd { .. }));
        compare(&rescue, &found, &games)?;
        assert!(rescue.games >= least, "{end}: {}", rescue.games);
    }
    Ok(())
}

#[test]
fn only_a_rescue_gives_out_a_part_of_the_games() -> Result<()> {
    let directory = Directory::new("only")?;
    let path = directory.0.join("games.zobrist");
    let target = directory.0.join("target");
    let games: Vec<_> = (0..4).map(game).collect::<Result<_>>()?;
    let mut bytes = saved(&path, 4, &games)?;
    bytes[40] ^= 1;
    fs::write(&path, &bytes)?;
    let task = PendingWrite::default();
    assert!(back_up_database(&path, &target, &task).is_err());
    assert!(export_pgn(&mut Database::open(&path)?, &target, &task).is_err());
    assert!(!target.exists());

    // Everything lies in the damaged block, so there is nothing to write.
    let refused = rescue_games(&path, &target, &task).unwrap_err();
    let refused = refused.get_ref().and_then(|error| error.downcast_ref());
    assert!(matches!(refused, Some(OpenError::Damaged)));
    assert!(!target.exists());

    fs::write(&target, "other")?;
    let kept = rescue_games(&path, &target, &task).unwrap_err();
    assert_eq!(kept.kind(), io::ErrorKind::AlreadyExists);
    assert!(rescue_games(&path, &path, &task).is_err());
    assert_eq!(fs::read(&target)?, b"other");
    assert!(fs::read(&path)? == bytes);
    assert_eq!(fs::read_dir(&directory.0)?.count(), 2);
    Ok(())
}
