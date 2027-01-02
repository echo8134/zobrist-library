//! The database format as seen by a writer and a new reader.

use std::collections::HashSet;
use std::error::Error;
use std::io::{Cursor, Seek, Write};
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{array, fs, io, iter};

use ruzstd::encoding::{CompressionLevel, compress_to_vec};
#[cfg(target_os = "linux")]
use seccompiler::SeccompRule;
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
use zobrist_core::editor::{GameEditor, MoveSymbol};
use zobrist_core::game::{AnnotationSymbol, Game, GameBuilder, Outcome, Tag};
use zobrist_core::pgn::{self, Entry};
use zobrist_core::rules::{CastlingRules, ChessPosition, WrittenPosition};
use zobrist_store::{
    AddedGames, Condition, Database, DatabaseId, DatabaseMove, DatabaseWriter, GameColumn, GameKey,
    GameQuery, ImportError, Name, NameColumn, NameKind, NameQuery, OpenError, PendingWrite,
    PgnBatch, PgnExport, PgnExportReport, PgnGameRow, PgnWriteConflict, PositionMatches,
    PositionQuery, append_database_game, append_database_game_to, back_up_database,
    compose_collection, copy_games, export_pgn, import_pgn, import_pgn_for_task,
    replace_database_game, upgrade_database, zip_pgns,
};
#[cfg(target_os = "linux")]
use zobrist_store::{
    PgnHistory, pgn_states, prepare_pgn_restore, replace_pgn_game, restore_pgn_state,
};

#[path = "shared/positions.rs"]
mod positions;
#[path = "shared/rows.rs"]
mod rows;

use positions::Collections;

struct Directory(PathBuf);

impl Directory {
    fn new(test: &str) -> io::Result<Self> {
        let path = std::env::temp_dir().join(format!("zobrist-store-{test}-{}", process::id()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

fn tag(name: &str, value: &str) -> Tag {
    Tag {
        name: name.to_owned(),
        value: value.to_owned(),
    }
}

fn play(builder: &mut GameBuilder, moves: &[&str]) -> Result<(), String> {
    for text in moves {
        let san = text.parse().map_err(|error| format!("{text}: {error}"))?;
        builder
            .play(san)
            .map_err(|error| format!("{text}: {error:?}"))?;
    }
    Ok(())
}

fn store(path: &Path, games: &[Game]) -> io::Result<()> {
    let mut writer = DatabaseWriter::create(path)?;
    for game in games {
        writer.push(game)?;
    }
    writer.finish()
}

/// The `u64` at this byte.
fn number(bytes: &[u8], start: usize) -> usize {
    usize::from_le_bytes(array::from_fn(|index| bytes[start + index]))
}

fn unpacked(bytes: &[u8], segment: usize) -> Result<Vec<u8>, Box<dyn Error>> {
    let start = number(bytes, segment);
    let table = start + number(bytes, segment + 56);
    let length: usize = (0..5)
        .map(|part| number(bytes, segment + 16 + 8 * part))
        .sum();
    let ends = bytes[table..]
        .as_chunks::<4>()
        .0
        .iter()
        .take(length.div_ceil(16 * 1024));
    let mut content = Vec::new();
    let mut from = start;
    for end in ends {
        let to = start + u32::from_le_bytes(*end) as usize;
        match bytes[from] {
            0 => content.extend(&bytes[from + 1..to]),
            _ => content.extend(zstd::bulk::decompress(&bytes[from + 1..to], 16 * 1024)?),
        }
        from = to;
    }
    assert_eq!(from, table);
    assert_eq!(content.len(), length);
    Ok(content)
}

/// Where the newest state lies in a collection.
fn newest(bytes: &[u8]) -> Range<usize> {
    let state = number(bytes, 12);
    state..state + number(bytes, 20) % (1 << 32)
}

/// Changes the only segment of a collection without an index and makes all checksums fit. The
/// change gets the segment without its packing, and where each of the five parts starts.
fn changed(
    bytes: &[u8],
    change: impl FnOnce(&mut [u8], [usize; 5]),
) -> Result<Vec<u8>, Box<dyn Error>> {
    let state = number(bytes, 12);
    let segment = state + 68;
    let start = number(bytes, segment);
    let mut content = unpacked(bytes, segment)?;
    let lengths: [usize; 5] = array::from_fn(|part| number(bytes, segment + 16 + 8 * part));
    change(
        &mut content,
        array::from_fn(|part| lengths[..part].iter().sum()),
    );

    // A block may also be stored as it is.
    let mut file = bytes[..start].to_vec();
    let (mut ends, mut checksums) = (Vec::new(), Vec::new());
    for block in content.chunks(16 * 1024) {
        let block = [&[0], block].concat();
        file.extend(&block);
        ends.extend(u32::try_from(file.len() - start)?.to_le_bytes());
        checksums.extend(crc32fast::hash(&block).to_le_bytes());
    }
    let packed = (file.len() - start).to_le_bytes();
    let table = [ends, checksums].concat();
    file.extend(&table);
    let moved = file.len();
    file.extend(&bytes[newest(bytes)]);
    let segment = moved + 68;
    file[segment + 56..segment + 64].copy_from_slice(&packed);
    file[segment + 64..segment + 68].copy_from_slice(&crc32fast::hash(&table).to_le_bytes());
    file[12..20].copy_from_slice(&moved.to_le_bytes());
    let checksum = crc32fast::hash(&file[moved..]).to_le_bytes();
    file[24..28].copy_from_slice(&checksum);
    Ok(file)
}

/// Text that hardly gets shorter when it is packed.
fn noise(length: usize) -> String {
    let mut state = 1_u64;
    let characters = std::iter::repeat_with(|| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        char::from(b'0' + (state >> 58) as u8)
    });
    characters.take(length).collect()
}

/// The bytes of a collection without the time and name of its save and the checksums that depend
/// on them.
fn undated(mut bytes: Vec<u8>) -> Vec<u8> {
    let state = number(&bytes, 12);
    for range in [state + 8..state + 16, state + 24..state + 36] {
        bytes[range].fill(0);
    }
    without_checksum(bytes)
}

/// The bytes of a collection without its ID and the checksum that depends on it.
fn without_id(mut bytes: Vec<u8>) -> Vec<u8> {
    let state = number(&bytes, 12);
    bytes[state + 52..state + 68].fill(0);
    without_checksum(bytes)
}

/// The bytes of a collection without the checksum of its newest state, in the header and behind
/// the state.
fn without_checksum(mut bytes: Vec<u8>) -> Vec<u8> {
    let end = newest(&bytes).end;
    for start in [24, end + 28] {
        // The first files of this version have nothing behind a state.
        if let Some(checksum) = bytes.get_mut(start..start + 4) {
            checksum.fill(0);
        }
    }
    bytes
}

fn read(path: &Path) -> Result<Vec<Game>, OpenError> {
    let mut database = Database::open(path)?;
    let games: Vec<_> = database.games()?.collect::<Result<_, _>>()?;
    assert_eq!(database.game_count(), games.len() as u64);
    Ok(games)
}

#[test]
fn pages_survive_repetition_sparse_hits_and_replacement() {
    let directory = Directory::new("position-pages").unwrap();
    let path = directory.0.join("games");
    let mut repeated = GameBuilder::new(
        vec![tag("White", "Ada"), tag("Date", "2020.01.01")],
        ChessPosition::default(),
    );
    play(&mut repeated, &["Nf3", "Nf6", "Ng1", "Ng8", "d4"]).unwrap();
    let repeated = repeated.finish(Outcome::Unknown);
    let mut target = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut target, &["Nf3"]).unwrap();
    let mut other = GameBuilder::new(
        vec![tag("White", "Bob"), tag("Date", "2023.01.01")],
        ChessPosition::default(),
    );
    play(&mut other, &["e4"]).unwrap();
    let other = other.finish(Outcome::Unknown);
    let mut writer = DatabaseWriter::create(&path).unwrap();
    for index in 0..2300 {
        let game = if index < 101 || index == 2299 {
            &repeated
        } else {
            &other
        };
        writer.push(game).unwrap();
    }
    writer.finish().unwrap();
    let original = fs::read(&path).unwrap();
    let database = Database::open(&path).unwrap();
    let sources = std::slice::from_ref(&database);
    let start_position = ChessPosition::default();
    let first = NonZeroUsize::MIN;
    let filtered = Database::compare_position_filtered(
        sources,
        &start_position,
        None,
        Some("e4"),
        first,
        Some(&(2023..=2023)),
    )
    .unwrap();
    assert_eq!(filtered.total, 2198);
    assert_eq!(filtered.moves.len(), 1);
    assert_eq!(filtered.rows[0].row.number, 102);
    let start = Database::compare_position(sources, &start_position, None, None, first).unwrap();
    assert_eq!(start.total, 2300);
    assert_eq!(start.moves.len(), 2);
    assert_eq!(start.moves[1].san, "Nf3");
    assert_eq!(start.moves[1].cells[0].as_ref().unwrap().games, 102);
    let page = NonZeroUsize::new(2).unwrap();
    let late = Database::compare_position(sources, target.position(), None, None, page).unwrap();
    assert_eq!(late.total, 102);
    assert_eq!(late.rows.len(), 2);
    assert_eq!(late.rows[0].origins, [(0, 101)]);
    assert_eq!(late.rows[1].origins, [(0, 2300)]);
    assert_eq!(late.rows[1].ply, 1);
    assert_eq!(late.rows[1].row.white, "Ada");
    assert_eq!(late.rows[1].san.as_deref(), Some("Nf6"));
    let empty =
        Database::compare_position(sources, target.position(), None, None, NonZeroUsize::MAX)
            .unwrap();
    assert_eq!(empty.total, 102);
    assert!(empty.rows.is_empty());
    let by_year = Database::compare_position_filtered(
        sources,
        &start_position,
        None,
        None,
        first,
        Some(&(2020..=2020)),
    )
    .unwrap();
    assert_eq!(by_year.total, 102);
    assert_eq!(by_year.moves.len(), 1);
    let total = |source: &Database, position| {
        Database::compare_position(std::slice::from_ref(source), position, None, None, first)
            .unwrap()
            .total
    };
    let mut missing = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut missing, &["a3"]).unwrap();
    assert_eq!(total(&database, missing.position()), 0);
    assert_eq!(
        database.clone().game(NonZeroU64::MIN).unwrap().unwrap(),
        repeated
    );
    assert_eq!(fs::read(&path).unwrap(), original);
    append_database_game(&path, &repeated).unwrap();
    let reopened = Database::open(&path).unwrap();
    assert_eq!(total(&reopened, target.position()), 103);
    assert_eq!(total(&database, target.position()), 102);
    assert_eq!(directory.0.read_dir().unwrap().count(), 1);
}

#[test]
fn a_large_collection_counts_every_game_across_its_separately_replayed_runs() {
    // One thread replays at most 8192 games of this collection at a time.
    const GAMES: u64 = 2 * 8192 + 300;
    let directory = Directory::new("replayed-runs").unwrap();
    let path = directory.0.join("games");
    let game = |moves: &[&str], result| {
        let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
        play(&mut builder, moves).unwrap();
        builder.finish(result)
    };
    let won = Outcome::WhiteWin;
    let common = game(&["e4", "e5"], won);
    let rare = game(&["e4", "c5"], Outcome::Draw);
    let mut writer = DatabaseWriter::create(&path).unwrap();
    for number in 1..=GAMES {
        let rare_game = [8192, 8193, GAMES].contains(&number);
        writer
            .push(if rare_game { &rare } else { &common })
            .unwrap();
    }
    writer.finish().unwrap();

    let position = |moves: &[&str]| {
        let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
        play(&mut builder, moves).unwrap();
        builder.position().clone()
    };
    let indexed = Database::open(&path).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let index_end = number(&bytes, 12) - 1;
    bytes[index_end] ^= 1;
    let path = directory.0.join("damaged-index");
    fs::write(&path, bytes).unwrap();
    let scanned = Database::open(&path).unwrap();
    for mut database in [scanned, indexed] {
        let mut numbers = |moves: &[&str], page: usize| {
            let found = database
                .search_position(&position(moves), None, NonZeroUsize::new(page).unwrap())
                .unwrap();
            let numbers: Vec<_> = found.games.rows.iter().map(|row| row.number).collect();
            (found.games.total, numbers, found.moves)
        };
        let (total, rows, moves) = numbers(&["e4"], 82);
        assert_eq!(total, 16684);
        assert_eq!(rows, (8101..=8200).collect::<Vec<_>>());
        assert_eq!(
            moves,
            [
                DatabaseMove {
                    san: "e5".to_owned(),
                    games: 16681,
                    white_wins: 16681,
                    draws: 0,
                    black_wins: 0,
                },
                DatabaseMove {
                    san: "c5".to_owned(),
                    games: 3,
                    white_wins: 0,
                    draws: 3,
                    black_wins: 0,
                },
            ]
        );
        let (total, rows, _) = numbers(&["e4", "e5"], 82);
        assert_eq!(total, 16681);
        assert_eq!(rows[..91], (8101..=8191).collect::<Vec<_>>());
        assert_eq!(rows[91..], (8194..=8202).collect::<Vec<_>>());
        let (total, rows, _) = numbers(&["e4", "e5"], 167);
        assert_eq!((total, rows.len()), (16681, 81));
        assert_eq!((rows[0], rows[80]), (16603, 16683));
        let (total, rows, _) = numbers(&["e4", "c5"], 1);
        assert_eq!((total, rows), (3, vec![8192, 8193, 16684]));
    }
}

#[test]
fn a_tag_of_more_than_a_megabyte_reads_back() {
    let directory = Directory::new("long-tag").unwrap();
    let path = directory.0.join("games");
    let game = GameBuilder::new(
        vec![tag("Site", &"x".repeat(1024 * 1024 + 1))],
        ChessPosition::default(),
    )
    .finish(Outcome::Unknown);
    // With so many games the collection has an index.
    let games = vec![game; 128];
    store(&path, &games).unwrap();
    assert_eq!(read(&path).unwrap(), games);
    let mut database = Database::open(&path).unwrap();
    let game = database.game(NonZeroU64::MIN).unwrap();
    assert_eq!(game.as_ref(), games.first());
}

#[test]
fn every_game_of_an_import_with_a_long_latin1_tag_can_be_written() {
    let directory = Directory::new("long-latin1-tag").unwrap();
    let source = directory.0.join("games.pgn");
    let path = directory.0.join("games");
    let game = |black: &[u8]| {
        [
            b"[White \"White\"]\n[Black \"",
            black,
            b"\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n",
        ]
        .concat()
    };
    let collection = |black: &[u8]| [game(b"First"), game(black), game(b"Last")].concat();
    fs::write(&source, collection(&vec![0xe9; 40_000])).unwrap();
    let report = import_pgn(&source, &path, |_| Ok(())).unwrap();
    assert_eq!((report.games, report.problems), (3, 0));

    let mut written = Vec::new();
    for game in read(&path).unwrap() {
        zobrist_core::pgn::write_game(&game, &mut written).unwrap();
    }
    assert!(written == collection("é".repeat(40_000).as_bytes()));
}

#[test]
fn a_whole_collection_becomes_a_new_pgn_file_or_none() -> io::Result<()> {
    const GAMES: &str = "[White \"Ada\"]\n[Black \"Ben\"]\n[Result \"1-0\"]\n\n1. e4 {Best.} (1. d4 d5) 1... e5 1-0\n\n\
        [White \"Cora\"]\n[Black \"Dan\"]\n[Result \"*\"]\n\n1. Nf3 *\n";
    let directory = Directory::new("export-pgn")?;
    let source = directory.0.join("source.pgn");
    fs::write(&source, GAMES)?;
    let path = directory.0.join("games");
    import_pgn(&source, &path, |_| Ok(())).unwrap();
    let folder = directory.0.join("exports");
    fs::create_dir(&folder)?;
    let target = folder.join("games.pgn");
    let export = |collection: &Path, task: &PendingWrite| {
        let mut database = Database::open(collection).unwrap();
        export_pgn(&mut database, &target, task)
    };

    let given_up = PendingWrite::default();
    given_up.abandon();
    let stopped = export(&path, &given_up).unwrap_err();
    assert_eq!(stopped.kind(), io::ErrorKind::Interrupted);
    let mut damaged = fs::read(&path)?;
    damaged[28] ^= 1;
    let copy = directory.0.join("damaged");
    fs::write(&copy, damaged)?;
    let refused = export(&copy, &PendingWrite::default()).unwrap_err();
    assert_eq!(refused.to_string(), "damaged zobrist database");
    assert_eq!(fs::read_dir(&folder)?.count(), 0);

    let report = export(&path, &PendingWrite::default())?;
    assert_eq!(
        report,
        PgnExportReport {
            games: 2,
            problems: 0,
            first_problem: None
        }
    );
    assert_eq!(fs::read_to_string(&target)?, GAMES);
    fs::write(&target, "mine")?;
    let refused = export(&path, &PendingWrite::default()).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read_to_string(&target)?, "mine");
    assert_eq!(fs::read_dir(&folder)?.count(), 1);
    Ok(())
}

/// An earlier version wrote this file. It had refused the `FEN` tags of the games, and then a player
/// put 1. e4 into the first two.
#[test]
fn a_stored_game_with_a_refused_start_position_can_be_exported_edited_and_saved()
-> Result<(), Box<dyn Error>> {
    let directory = Directory::new("refused-fen")?;
    let path = directory.0.join("games");
    fs::write(&path, include_bytes!("fixtures/refused-fen.zobrist"))?;
    let games = read(&path)?;
    let play = |editor: &mut GameEditor| {
        let [from, to] = ["e2", "e4"].map(|square| square.parse().unwrap());
        editor.play(from, to, None).unwrap();
    };
    for game in &games {
        let mut editor = GameEditor::new(game.clone());
        editor.set_move_symbol(Some(MoveSymbol::Good)).unwrap_err();
        assert_eq!((editor.game(), editor.can_undo()), (game, false));
        editor.set_comment("good").unwrap();
        editor.undo();
        play(&mut editor);
        // A move that is there already leaves the comment to be redone.
        let is_known = game.steps().next().is_some();
        assert_eq!(
            (editor.can_undo(), editor.can_redo()),
            (!is_known, is_known)
        );
    }

    let target = directory.0.join("games.pgn");
    let report = export_pgn(
        &mut Database::open(&path)?,
        &target,
        &PendingWrite::default(),
    )?;
    assert_eq!((report.games, report.problems), (3, 0));
    let start = WrittenPosition::start();
    assert_eq!(
        fs::read_to_string(&target)?,
        format!(
            "[White \"Ada\"]\n[FEN \"{start}\"]\n\n1. e4 *\n\n\
             [White \"Ben\"]\n[FEN \"{start}\"]\n\n1. e4 *\n\n\
             [White \"Ada\"]\n[FEN \"nowhere\"]\n\n*\n"
        )
    );

    for (place, game) in games.iter().enumerate() {
        let mut editor = GameEditor::new(game.clone());
        play(&mut editor);
        editor.set_comment("good").unwrap();
        replace_database_game(&path, id(&path)?, one_based(place), editor.game(), game)?;
        assert_eq!(read(&path)?[place], *editor.game());
        // This also reads the file back and compares the game.
        zobrist_store::add_pgn_game(&target, editor.game(), None)?;
    }
    Ok(())
}

/// An earlier version wrote this file, see `position_index.rs`. It had refused the castling rights
/// in the tag of one of these games and the en passant square in that of the other, and stored
/// both with the usual start.
#[test]
fn a_move_in_a_stored_game_with_only_tags_is_played_from_the_position_in_its_tag()
-> Result<(), Box<dyn Error>> {
    let directory = Directory::new("refused-starts")?;
    let path = directory.0.join("games");
    fs::write(&path, include_bytes!("fixtures/refused-starts.zobrist"))?;
    for (place, [from, to], san) in [(6, ["e2", "f3"], "3. Kf3"), (7, ["e7", "e5"], "1... e5")] {
        let stored = read(&path)?.swap_remove(place);
        let mut text = Vec::new();
        pgn::write_game(&stored, &mut text)?;
        let parsed = pgn::read_single_game(&text).unwrap();
        assert!(parsed.left_out.is_empty());
        assert_eq!(parsed.game, stored);

        let mut editor = GameEditor::new(stored.clone());
        editor.play(from.parse()?, to.parse()?, None).unwrap();
        replace_database_game(&path, id(&path)?, one_based(place), editor.game(), &stored)?;
        let saved = read(&path)?.swap_remove(place);
        assert_eq!(saved, *editor.game());
        let (tags, result) = (String::from_utf8(text)?, stored.result());
        let tags = tags.strip_suffix(&format!("{result}\n")).unwrap();
        let mut text = Vec::new();
        pgn::write_game(&saved, &mut text)?;
        assert_eq!(String::from_utf8(text)?, format!("{tags}{san} {result}\n"));
    }
    Ok(())
}

#[test]
fn an_export_reports_a_line_break_and_keeps_the_whole_tag() -> io::Result<()> {
    let directory = Directory::new("export-line-break")?;
    let path = directory.0.join("games");
    let game = |white: &str| {
        let tags = vec![tag("White", white), tag("Black", "B")];
        let mut builder = GameBuilder::new(tags, ChessPosition::default());
        builder.play("e4".parse().unwrap()).unwrap();
        builder.comment("keep\nthis".to_owned());
        builder.finish(Outcome::WhiteWin)
    };
    let original = game("A\\\n");
    store(&path, std::slice::from_ref(&original))?;
    let target = directory.0.join("games.pgn");
    let mut database = Database::open(&path).unwrap();
    let report = export_pgn(&mut database, &target, &PendingWrite::default())?;
    assert_eq!(report.games, 1);
    let text = fs::read(&target)?;
    let parsed = pgn::read_single_game(&text).unwrap();
    assert!(parsed.left_out.is_empty());
    assert_eq!(parsed.game, game("A\\ "));
    assert_eq!(read(&path).unwrap(), [original]);
    assert_eq!(report.problems, 1);
    assert_eq!(
        report.first_problem.as_deref(),
        Some("game 1 (A\\  - B): replaced a line break in PGN tag White with a space")
    );
    Ok(())
}

#[test]
fn an_export_goes_on_behind_a_game_that_pgn_cannot_hold() -> io::Result<()> {
    let directory = Directory::new("export-unwritable")?;
    let path = directory.0.join("games");
    let mut games = Vec::new();
    let game = |black: &str, start: ChessPosition, comment: &str| {
        let tags = vec![tag("White", "A"), tag("Black", black)];
        let mut builder = GameBuilder::new(tags, start);
        builder.play("e4".parse().unwrap()).unwrap();
        builder.comment(comment.to_owned());
        builder.finish(Outcome::Unknown)
    };
    let elsewhere = "4k3/8/8/8/8/8/4P3/4K3 w - - 0 37"
        .parse::<WrittenPosition>()
        .unwrap()
        .check(CastlingRules::Standard, &[])
        .unwrap();
    // No tag gives the start of the first game.
    games.push(game("1", elsewhere, ""));
    games.push(game("2", ChessPosition::default(), "good"));
    games.push(game(
        "3\n4",
        ChessPosition::default(),
        &"x".repeat((1 << 21) + 1),
    ));
    games.push(game("5", ChessPosition::default(), "last"));
    store(&path, &games)?;

    let target = directory.0.join("games.pgn");
    let mut database = Database::open(&path).unwrap();
    let report = export_pgn(&mut database, &target, &PendingWrite::default())?;
    assert_eq!(
        report,
        PgnExportReport {
            games: 3,
            problems: 2,
            first_problem: Some(
                "game 1 (A - 1): left out, because PGN cannot hold it: \
                 PGN tags do not give the game's starting position"
                    .to_owned()
            )
        }
    );
    assert_eq!(
        fs::read_to_string(&target)?,
        "[White \"A\"]\n[Black \"2\"]\n\n1. e4 {good} *\n\n\
         [White \"A\"]\n[Black \"3 4\"]\n\n1. e4 *\n\n\
         [White \"A\"]\n[Black \"5\"]\n\n1. e4 {last} *\n"
    );
    let mut export = PgnExport::new(io::sink());
    assert_eq!(
        export.push(&games[2])?.as_deref(),
        Some("game 1 (A - 3 4): PGN comment exceeds 2 MiB in UTF-8, written without it")
    );
    Ok(())
}

#[test]
fn a_write_removes_what_a_killed_program_left_behind() {
    let directory = Directory::new("left-behind").unwrap();
    let unfinished = |name: &str| {
        let path = directory.0.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("lock"), "").unwrap();
        fs::write(path.join("database"), "half a database").unwrap();
        path
    };
    let killed = unfinished(".zobrist-1-0");
    let running = unfinished(".zobrist-1-1");
    let personal = unfinished(".zobrist-games-1");
    let lock = fs::File::open(running.join("lock")).unwrap();
    lock.lock().unwrap();

    let slow = DatabaseWriter::create(&directory.0.join("slow.zobrist")).unwrap();
    store(&directory.0.join("first.zobrist"), &[]).unwrap();
    assert!(!killed.exists());
    assert!(running.join("database").exists());
    slow.finish().unwrap();

    drop(lock);
    store(&directory.0.join("second.zobrist"), &[]).unwrap();
    assert!(!running.exists());
    assert!(personal.join("database").exists());
    // The three databases and the personal folder.
    assert_eq!(directory.0.read_dir().unwrap().count(), 4);
}

#[test]
fn append_database_game_keeps_both_versions_and_indexes_the_new_line() {
    let directory = Directory::new("append").unwrap();
    let path = directory.0.join("games.zobrist");
    store(&path, &[]).unwrap();

    let start = || {
        GameBuilder::new(
            vec![tag("Event", "Club"), tag("White", "Ada")],
            ChessPosition::default(),
        )
    };
    let mut original = start();
    play(&mut original, &["e4", "e5"]).unwrap();
    original.comment("First version".to_owned());
    let first = original.finish(Outcome::Unknown);
    let added = append_database_game(&path, &first).unwrap();
    assert_eq!(added.number, 1);
    assert!(added.sync_error.is_none());
    assert_eq!(read(&path).unwrap(), std::slice::from_ref(&first));

    let mut target = start();
    play(&mut target, &["e4", "c5"]).unwrap();
    let matches = |database: &mut Database| {
        database
            .search_position(target.position(), None, NonZeroUsize::MIN)
            .unwrap()
            .games
    };
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // Match the desktop's cached reader, which shares read and delete access.
        options.share_mode(1 | 4);
    }
    let mut previous = Database::from_file(options.open(&path).unwrap()).unwrap();
    assert_eq!(matches(&mut previous).total, 0);

    let mut edited = start();
    play(&mut edited, &["e4", "c5"]).unwrap();
    edited.annotate(AnnotationSymbol(1)).unwrap();
    edited.comment("New line [%cal Gg1f3] [%csl Rd4]".to_owned());
    edited.begin_variation().unwrap();
    play(&mut edited, &["e5", "Nf3"]).unwrap();
    edited.comment("Alternative".to_owned());
    edited.end_variation();
    let second = edited.finish("1-0".parse().unwrap());
    let added = append_database_game(&path, &second).unwrap();
    assert_eq!(added.number, 2);
    assert!(added.sync_error.is_none());
    assert_eq!(read(&path).unwrap(), [first, second]);

    let mut current = Database::open(&path).unwrap();
    assert_eq!(matches(&mut current).total, 1);
    assert_eq!(matches(&mut current).rows[0].number, 2);
    assert_eq!(matches(&mut previous).total, 0);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

#[test]
fn append_database_game_requires_an_existing_writable_unlocked_database() {
    let directory = Directory::new("append-refused").unwrap();
    let path = directory.0.join("games.zobrist");
    let game = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
    assert_eq!(
        append_database_game(&path, &game).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert!(!path.exists());

    store(&path, &[]).unwrap();
    let original = fs::read(&path).unwrap();
    let writer = fs::File::open(&path).unwrap();
    writer.try_lock().unwrap();
    assert!(append_database_game(&path, &game).is_err());
    drop(writer);
    assert_eq!(fs::read(&path).unwrap(), original);

    let permissions = fs::metadata(&path).unwrap().permissions();
    let mut read_only = permissions.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&path, read_only).unwrap();
    let refused = append_database_game(&path, &game);
    fs::set_permissions(&path, permissions).unwrap();
    assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&path).unwrap(), original);

    let mut damaged = original;
    damaged.truncate(damaged.len() - 33);
    fs::write(&path, &damaged).unwrap();
    assert!(append_database_game(&path, &game).is_err());
    assert_eq!(fs::read(&path).unwrap(), damaged);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

/// A new program holds a copy of every file that this one has open until it has found itself. Here
/// it looks in many folders that are not there.
#[cfg(unix)]
#[test]
fn a_program_that_starts_meanwhile_keeps_no_save_away() {
    const ROUNDS: usize = 40;
    let directory = Directory::new("starting").unwrap();
    let path = directory.0.join("games");
    let pgn = directory.0.join("games.pgn");
    let games: Vec<_> = (0..=ROUNDS)
        .map(|number| small_game(number).unwrap())
        .collect();
    store(&path, &games[..1]).unwrap();
    let database = id(&path).unwrap();
    let folders = "/nowhere:".repeat(5_000);
    let started = std::thread::scope(|scope| {
        // Without room for a message, each one is sent in the moment in which it is received.
        let (start, starts) = std::sync::mpsc::sync_channel(0);
        let programs = scope.spawn(move || {
            let mut started = 0;
            while start.send(()).is_ok() {
                let mut program = process::Command::new("zobrist-nowhere");
                let missing = program.env("PATH", &folders).status().unwrap_err();
                assert_eq!(missing.kind(), io::ErrorKind::NotFound);
                started += 1;
            }
            started
        });
        for number in 1..=ROUNDS {
            starts.recv().unwrap();
            let [old, new] = [&games[number - 1], &games[number]];
            append_database_game(&path, new).unwrap();
            replace_database_game(&path, database, one_based(0), new, old).unwrap();
            // A refused save must not keep the next one away either.
            replace_database_game(&path, database, one_based(number), new, old).unwrap_err();
            let (place, _) = zobrist_store::add_pgn_game(&pgn, new, None).unwrap();
            assert_eq!(place, one_based(number - 1));
        }
        drop(starts);
        programs.join().unwrap()
    });
    assert_eq!(started, ROUNDS);
    let stored = [&games[ROUNDS..], &games[1..]].concat();
    assert_eq!(read(&path).unwrap(), stored);
    let saves = Database::open(&path).unwrap().saves().count();
    assert_eq!(saves, 1 + 2 * ROUNDS);
}

fn small_game(number: usize) -> Result<Game, String> {
    let mut game = GameBuilder::new(
        vec![tag("White", &format!("Player {number}")), tag("Round", "1")],
        ChessPosition::default(),
    );
    play(&mut game, &["d4", "d5"])?;
    game.comment("Added".to_owned());
    Ok(game.finish(Outcome::Unknown))
}

fn annotated_game(size: usize) -> Result<Game, String> {
    let mut game = GameBuilder::new(vec![tag("White", "Earlier")], ChessPosition::default());
    play(&mut game, &["e4"])?;
    game.comment(noise(size));
    Ok(game.finish(Outcome::Unknown))
}

/// A comment that fills a block on its own and leaves the tag dictionary in a later one.
fn store_annotated(path: &Path, count: usize) -> Result<(), Box<dyn Error>> {
    let mut games = vec![annotated_game(40_000)?];
    games.resize(count, small_game(1)?);
    store(path, &games)?;
    Ok(())
}

fn damage_first_block(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut damaged = fs::read(path)?;
    damaged[40] ^= 1;
    fs::write(path, &damaged)?;
    assert!(matches!(
        Database::open(path)?.game(one_based(0)),
        Err(OpenError::Damaged)
    ));
    Ok(damaged)
}

#[test]
fn a_save_after_damage_cannot_leave_an_unreachable_game() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("save-after-damage")?;
    // At 127 games the append itself has to build the first index.
    for count in [60, 126, 127] {
        let path = directory.0.join(count.to_string());
        store_annotated(&path, count)?;
        let damaged = damage_first_block(&path)?;
        let refused = append_database_game(&path, &small_game(2)?).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        assert!(refused.to_string().contains("damaged"));
        assert!(fs::read(&path)? == damaged);
    }
    Ok(())
}

#[test]
fn a_save_after_damage_in_the_unindexed_tail_is_refused() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("damage-past-index")?;
    let path = directory.0.join("games");
    let indexed = 10_000;
    store_annotated(&path, indexed)?;
    let start = usize::try_from(fs::metadata(&path)?.len())?;
    let tail = Database::open(&path)?.game(one_based(0))?.unwrap();
    append_database_game(&path, &tail)?;

    // Only the first block after the indexed games is damaged.
    let mut damaged = fs::read(&path)?;
    damaged[start + 12] ^= 1;
    fs::write(&path, &damaged)?;
    let mut reader = Database::open(&path)?;
    reader.verify_index()?;
    assert_eq!(reader.game(one_based(indexed - 1))?, Some(small_game(1)?));
    assert!(matches!(
        reader.game(one_based(indexed)),
        Err(OpenError::Damaged)
    ));
    drop(reader);
    let refused = append_database_game(&path, &small_game(2)?).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    assert!(refused.to_string().contains("damaged"));
    assert!(fs::read(&path)? == damaged);
    Ok(())
}

fn check_saved(path: &Path, number: NonZeroU64, game: &Game) -> Result<(), Box<dyn Error>> {
    let index = usize::try_from(number.get() - 1)?;
    let page = NonZeroUsize::new(index / 100 + 1);
    let list = Database::open(path)?.query(&GameQuery::default(), page);
    assert!(list.is_ok(), "cannot list saved game {number}: {list:?}");
    assert_eq!(
        list?.rows.get(index % 100),
        Some(&PgnGameRow::new(number.get(), game))
    );
    let opened = Database::open(path)?.game(number);
    assert!(
        opened
            .as_ref()
            .is_ok_and(|found| found.as_ref() == Some(game)),
        "game {number} is listed but cannot be opened unchanged: {opened:?}"
    );
    Ok(())
}

fn save_past_annotation(indexed: usize) -> Result<(), Box<dyn Error>> {
    let directory = Directory::new(&format!("damage-in-annotation-{indexed}"))?;
    let path = directory.0.join("games");
    // Keep the first segment large enough that the annotation starts a separate one.
    let mut games = vec![small_game(1)?; indexed];
    games[0] = annotated_game(150_000)?;
    store(&path, &games)?;
    let start = usize::try_from(fs::metadata(&path)?.len())?;
    let tail = annotated_game(62_000)?;
    append_database_game(&path, &tail)?;
    let clean = fs::read(&path)?;
    let extra = small_game(2)?;
    let number = one_based(indexed + 1);
    for damage in [None, Some(40), Some(start + 17_500)] {
        let mut before = clean.clone();
        if let Some(byte) = damage {
            before[byte] ^= 1;
        }
        fs::write(&path, &before)?;
        let mut reader = Database::open(&path)?;
        reader.verify_index()?;
        if damage == Some(40) {
            assert!(matches!(reader.game(one_based(0)), Err(OpenError::Damaged)));
        }
        let in_tail = damage == Some(start + 17_500);
        if in_tail {
            assert!(matches!(
                reader.game(one_based(indexed)),
                Err(OpenError::Damaged)
            ));
        } else {
            assert_eq!(reader.game(one_based(indexed))?.as_ref(), Some(&tail));
        }
        drop(reader);
        match append_database_game(&path, &extra) {
            Ok(saved) => {
                assert!(saved.sync_error.is_none());
                assert_eq!(saved.number, number.get());
                check_saved(&path, number, &extra)?;
            }
            Err(error) => {
                assert!(in_tail, "{error}");
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(error.to_string().contains("damaged"));
                assert!(fs::read(&path)? == before);
            }
        }
    }
    Ok(())
}

#[test]
fn game_130_after_damage_in_an_annotation() -> Result<(), Box<dyn Error>> {
    save_past_annotation(128)
}

#[test]
fn game_1026_after_damage_in_an_annotation() -> Result<(), Box<dyn Error>> {
    save_past_annotation(1024)
}

#[test]
fn a_refusal_after_damage_keeps_even_an_interrupted_save() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("damage-after-interruption")?;
    let path = directory.0.join("games");
    store_annotated(&path, 1)?;
    let before = fs::read(&path)?;
    append_database_game(&path, &small_game(2)?)?;
    let mut interrupted = damage_first_block(&path)?;
    // The interrupted save left some of the new header, or none of it.
    for (end, count) in [(20, 2), (28, 1)] {
        interrupted[12..end].copy_from_slice(&before[12..end]);
        fs::write(&path, &interrupted)?;
        assert_eq!(Database::open(&path)?.game_count(), count);
        let refused = append_database_game(&path, &small_game(3)?).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        assert!(fs::read(&path)? == interrupted);
    }
    Ok(())
}

#[test]
fn a_copy_after_damage_cannot_leave_unreachable_games() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("copy-after-damage")?;
    let path = directory.0.join("games");
    store_annotated(&path, 1)?;
    // Damage the second unpacked block. The copy can still read the rows to check for duplicates.
    let mut damaged = changed(&fs::read(&path)?, |_, _| {})?;
    damaged[28 + 1 + 16 * 1024] ^= 1;
    fs::write(&path, &damaged)?;
    let games = [small_game(2)?, small_game(3)?];
    let refused = copy_games(&games, &path, &PendingWrite::default()).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    assert!(fs::read(&path)? == damaged);
    Ok(())
}

#[test]
fn a_batch_after_damage_cannot_leave_unreachable_games() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("batch-after-damage")?;
    let path = directory.0.join("games");
    store_annotated(&path, 1)?;
    let damaged = damage_first_block(&path)?;
    let mut batch = PgnBatch::new()?;
    batch.push_game(&small_game(2)?)?;
    batch.push_game(&small_game(3)?)?;
    let key = GameKey(&[("White", |name| Some(name.into()))]);
    let refused = batch
        .add_new_to_database(&path, Some(id(&path)?), key, |_| Ok(()))
        .unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    assert!(refused.to_string().contains("damaged"));
    assert!(fs::read(&path)? == damaged);
    Ok(())
}

#[test]
fn an_index_can_still_reach_games_saved_after_damage() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("indexed-after-damage")?;
    let path = directory.0.join("games");
    store_annotated(&path, 128)?;
    damage_first_block(&path)?;
    let added = small_game(2)?;
    let saved = append_database_game(&path, &added)?;
    let number = one_based(128);
    assert_eq!(saved.number, number.get());
    check_saved(&path, number, &added)?;
    let replacement = small_game(3)?;
    replace_database_game(&path, saved.database, number, &replacement, &added)?;
    check_saved(&path, number, &replacement)
}

#[test]
fn a_save_after_damage_must_also_appear_in_the_list() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("list-after-damage")?;
    // Adding the first UTCDate makes the list look for missing dates in the older games.
    let mut game = GameBuilder::new(vec![tag("UTCDate", "2026.01.01")], ChessPosition::default());
    play(&mut game, &["e4"])?;
    let extra = game.finish(Outcome::Unknown);
    for count in [128, 199, 200, 201, 300] {
        let path = directory.0.join(count.to_string());
        store_annotated(&path, count)?;
        let before = damage_first_block(&path)?;
        // A page holds 100 games. Alone on its page, the new game needs no older one.
        let alone = count % 100 == 0;
        match append_database_game(&path, &extra) {
            Ok(saved) => {
                assert_eq!(saved.number, one_based(count).get());
                check_saved(&path, one_based(count), &extra)?;
            }
            Err(error) => {
                assert!(!alone, "behind {count} games: {error}");
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(error.to_string().contains("damaged"));
                assert!(fs::read(&path)? == before);
            }
        }
    }
    Ok(())
}

/// A save cuts off what an interrupted one has left behind the published games, but never in a
/// damaged collection, because it could not undo that.
#[test]
fn a_refusal_removes_at_most_what_an_interrupted_save_has_left() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("refusal-and-tail")?;
    let path = directory.0.join("games");
    store_annotated(&path, 128)?;
    let published = fs::read(&path)?;
    let with_tail = |bytes: &[u8]| [bytes, b"x"].concat();
    fs::write(&path, with_tail(&published))?;
    let mut batch = PgnBatch::new()?;
    batch.push_game(&small_game(2)?)?;
    let key = GameKey(&[("White", |name| Some(name.into()))]);
    let refused = batch
        .add_new_to_database(&path, Some(id(&path)?), key, |_| {
            Err(io::Error::other("the owner refuses"))
        })
        .unwrap_err();
    assert_eq!(refused.to_string(), "the owner refuses");
    assert!(fs::read(&path)? == published);

    let damaged = damage_first_block(&path)?;
    fs::write(&path, with_tail(&damaged))?;
    for _ in 0..2 {
        let refused = append_database_game(&path, &small_game(2)?).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        assert!(fs::read(&path)? == with_tail(&damaged));
    }
    fs::write(&path, &damaged)?;
    append_database_game(&path, &small_game(2)?)?;
    check_saved(&path, one_based(128), &small_game(2)?)
}

#[test]
fn an_append_that_was_interrupted_anywhere_leaves_the_earlier_games() {
    let directory = Directory::new("interrupted").unwrap();
    let path = directory.0.join("games");
    // The last of them brings an index.
    let games: Vec<_> = (0..129).map(|number| small_game(number).unwrap()).collect();
    for held in [1, 2, 3, 127] {
        fs::remove_file(&path).ok();
        store(&path, &games[..held]).unwrap();
        let before = fs::read(&path).unwrap();
        append_database_game(&path, &games[held]).unwrap();
        let after = fs::read(&path).unwrap();
        assert!(after[28..before.len()] == before[28..]);
        // The place of the newest state is written last, so until then it is the old one.
        let mut interrupted = after.clone();
        interrupted[12..28].copy_from_slice(&before[12..28]);
        let step = (after.len() - before.len()) / 20 + 1;
        for length in (before.len()..after.len()).step_by(step) {
            fs::write(&path, &interrupted[..length]).unwrap();
            assert_eq!(read(&path).unwrap(), games[..held], "cut at byte {length}");
        }
        interrupted.resize(after.len() + 5_000, b'x');
        fs::write(&path, interrupted).unwrap();
        assert_eq!(read(&path).unwrap(), games[..held]);

        // The next append removes what the interrupted one left.
        append_database_game(&path, &games[held]).unwrap();
        assert!(undated(fs::read(&path).unwrap()) == undated(after));
        assert_eq!(read(&path).unwrap(), games[..=held]);
    }
}

/// Leaves the newest place that the header names half-written, as a crash can. These are the bytes
/// of the file before its last save.
fn tear(path: &Path, before: &[u8]) -> io::Result<()> {
    let mut bytes = fs::read(path)?;
    let whole = bytes.clone();
    bytes[12..20].copy_from_slice(&before[12..20]);
    assert!(bytes != whole && bytes[12..28] != before[12..28]);
    fs::write(path, bytes)
}

#[test]
fn a_header_that_was_written_in_part_leads_to_the_newest_games() {
    let directory = Directory::new("torn").unwrap();
    let path = directory.0.join("games");
    // The last of them brings an index.
    let games: Vec<_> = (0..128).map(|number| small_game(number).unwrap()).collect();
    for held in [0, 1, 2, 127] {
        fs::remove_file(&path).ok();
        store(&path, &games[..held]).unwrap();
        let first = Database::open(&path).unwrap();
        let before = fs::read(&path).unwrap();
        append_database_game(&path, &games[held]).unwrap();
        let after = fs::read(&path).unwrap();
        let places = (12..28).flat_map(|start| (start + 1..=28).map(move |end| start..end));
        for (place, [old, new]) in places.flat_map(|place| {
            [[&before, &after], [&after, &before]].map(|states| (place.clone(), states))
        }) {
            let mut torn = after.clone();
            torn[12..28].copy_from_slice(&old[12..28]);
            torn[place.clone()].copy_from_slice(&new[place.clone()]);
            // Without a byte of the new place nothing says that the save had got so far.
            let count = held + usize::from(torn[12..28] != before[12..28]);
            fs::write(&path, &torn).unwrap();
            let database = Database::open(&path).unwrap();
            assert_eq!(read(&path).unwrap(), games[..count], "bytes {place:?}");
            assert!(database.verify().is_ok() && database.verify_index().is_ok());
            assert!(database.continues(&first));
            assert_eq!(
                Database::newest_state(&path).unwrap(),
                database.state().unwrap()
            );
        }
    }
}

#[test]
fn whatever_is_saved_after_a_torn_header_keeps_every_game() {
    let directory = Directory::new("torn-saves").unwrap();
    let path = directory.0.join("games");
    // A replaced game stays in the file of a large collection, and brings a small one a new file.
    for in_place in [false, true] {
        fs::remove_file(&path).ok();
        let mut games = if in_place {
            store_large(&path, 150).unwrap()
        } else {
            let games = [0, 1, 2].map(|number| small_game(number).unwrap());
            store(&path, &games).unwrap();
            games.to_vec()
        };
        let save = |number: usize| {
            let before = fs::read(&path).unwrap();
            append_database_game(&path, &small_game(number).unwrap()).unwrap();
            tear(&path, &before).unwrap();
            small_game(number).unwrap()
        };
        let is_whole = || {
            let bytes = fs::read(&path).unwrap();
            let state = newest(&bytes);
            bytes[12..28] == bytes[state.end + 16..]
                && bytes[24..28] == crc32fast::hash(&bytes[state]).to_le_bytes()
        };
        let first = Database::open(&path).unwrap();

        games.push(save(500));
        assert!(!is_whole());
        append_database_game(&path, &games[1]).unwrap();
        games.push(games[1].clone());
        assert!(is_whole() && read(&path).unwrap() == games);

        games.push(save(501));
        let copy = directory.0.join(format!("copy {in_place}"));
        back_up_database(&path, &copy, &PendingWrite::default()).unwrap();
        assert_eq!(read(&copy).unwrap(), games);
        let other = small_game(777).unwrap();
        let file = first.file_identity().unwrap();
        let place = games.len() - 2;
        let held = &games[place];
        replace_database_game(&path, first.id(), one_based(place), &other, held).unwrap();
        games[place] = other;
        assert!(is_whole() && read(&path).unwrap() == games);
        let last = Database::open(&path).unwrap();
        assert_eq!(last.file_identity().unwrap() == file, in_place);
        assert!(last.continues(&first) && last.saves().count() == first.saves().count() + 4);
    }
}

#[test]
fn a_file_without_places_behind_its_state_grows_like_any_other() {
    let directory = Directory::new("without-places").unwrap();
    let path = directory.0.join("games");
    let games = [0, 1, 2, 3].map(|number| small_game(number).unwrap());
    store(&path, &games[..2]).unwrap();
    let before = fs::read(&path).unwrap();
    append_database_game(&path, &games[2]).unwrap();
    // The first files of this version have nothing behind a state.
    let mut bytes = fs::read(&path).unwrap();
    bytes.truncate(bytes.len() - 32);
    fs::write(&path, &bytes).unwrap();
    assert_eq!(read(&path).unwrap(), games[..3]);

    tear(&path, &before).unwrap();
    let torn = fs::read(&path).unwrap();
    assert!(matches!(Database::open(&path), Err(OpenError::Damaged)));
    assert!(append_database_game(&path, &games[3]).is_err());
    assert_eq!(fs::read(&path).unwrap(), torn);

    fs::write(&path, &bytes).unwrap();
    append_database_game(&path, &games[3]).unwrap();
    tear(&path, &bytes).unwrap();
    assert_eq!(read(&path).unwrap(), games);
}

#[test]
fn a_changed_byte_after_games_were_added_never_changes_a_game() {
    let directory = Directory::new("grown-damage").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..10).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..2]).unwrap();
    for game in &games[2..9] {
        append_database_game(&path, game).unwrap();
    }
    let before = fs::read(&path).unwrap();
    append_database_game(&path, &games[9]).unwrap();
    let database = id(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let state = newest(&bytes);
    tear(&path, &before).unwrap();
    // Here the header has the whole checksum of the state before, so it says nothing about the
    // newest one.
    let mut without_checksum = bytes.clone();
    without_checksum[20..28].copy_from_slice(&before[20..28]);
    for sound in [fs::read(&path).unwrap(), without_checksum, bytes.clone()] {
        let mut changed = sound.clone();
        let mut refused = 0;
        for offset in 0..sound.len() {
            changed[offset] ^= 1;
            fs::write(&path, &changed).unwrap();
            // Only bytes that a later append has superseded may change unnoticed.
            match read(&path) {
                Ok(found) => {
                    assert!(!state.contains(&offset), "changed byte {offset}");
                    assert!(found == games, "changed byte {offset}");
                    assert_eq!(id(&path).unwrap(), database, "changed byte {offset}");
                }
                Err(_) => refused += 1,
            }
            changed[offset] ^= 1;
        }
        assert!(refused > 400, "{refused} changes were refused");
    }
    let mut changed = bytes.clone();
    // An impossible number of tag values, with a checksum that fits.
    changed[state.start + 36..][..8].copy_from_slice(&u64::MAX.to_le_bytes());
    let checksum = crc32fast::hash(&changed[state.clone()]).to_le_bytes();
    changed[24..28].copy_from_slice(&checksum);
    fs::write(&path, &changed).unwrap();
    assert!(matches!(Database::open(&path), Err(OpenError::Damaged)));
    // Cut anywhere, also where an earlier state ends.
    for length in 28..state.end {
        fs::write(&path, &bytes[..length]).unwrap();
        assert!(matches!(Database::open(&path), Err(OpenError::Damaged)));
        assert!(append_database_game(&path, &games[1]).is_err());
        assert_eq!(fs::metadata(&path).unwrap().len(), length as u64);
    }
    // The header of a file that is complete.
    let mut changed = bytes;
    for (offset, change) in (12..28).flat_map(|offset| (1..=255).map(move |byte| (offset, byte))) {
        changed[offset] ^= change;
        fs::write(&path, &changed).unwrap();
        if let Ok(found) = read(&path) {
            assert!(found == games, "byte {offset} changed by {change}");
        }
        changed[offset] ^= change;
    }
}

#[test]
fn a_collection_is_written_again_when_its_old_bytes_must_go_or_stay() {
    let directory = Directory::new("written-again").unwrap();
    let path = directory.0.join("games");
    let mut games: Vec<_> = (0..3).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    let identity = || Database::open(&path).unwrap().file_identity().unwrap();
    let first = identity();
    append_database_game(&path, &games[1]).unwrap();
    assert_eq!(identity(), first);

    // A second name of the file keeps its games.
    let copy = directory.0.join("copy");
    fs::hard_link(&path, &copy).unwrap();
    append_database_game(&path, &games[2]).unwrap();
    assert_eq!(read(&path).unwrap(), games);
    assert_ne!(identity(), first);
    assert_eq!(read(&copy).unwrap(), games[..2]);

    // The first long game is written twice, which leaves too many superseded bytes.
    for expected in [false, false, true] {
        let before = identity();
        let mut long = GameBuilder::new(Vec::new(), ChessPosition::default());
        long.comment(noise(3_000_000));
        games.push(long.finish(Outcome::Unknown));
        append_database_game(&path, games.last().unwrap()).unwrap();
        assert_eq!(identity() != before, expected);
        assert_eq!(read(&path).unwrap(), games);
    }
    assert!(fs::metadata(&path).unwrap().len() < 9_100_000);

    let before = fs::metadata(&path).unwrap();
    let mut read_only = before.permissions();
    read_only.set_readonly(true);
    fs::set_permissions(&path, read_only).unwrap();
    let refused = append_database_game(&path, &games[1]).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    fs::set_permissions(&path, before.permissions()).unwrap();
    let lock = fs::File::open(&path).unwrap();
    lock.try_lock().unwrap();
    assert!(append_database_game(&path, &games[1]).is_err());
    assert_eq!(fs::metadata(&path).unwrap().len(), before.len());
}

fn id(path: &Path) -> Result<DatabaseId, OpenError> {
    Ok(Database::open(path)?.id())
}

fn one_based(place: usize) -> NonZeroU64 {
    NonZeroU64::MIN.saturating_add(place as u64)
}

#[test]
fn a_replaced_game_keeps_its_number_and_leaves_the_others_alone() {
    let directory = Directory::new("replace").unwrap();
    let path = directory.0.join("games");
    let mut games: Vec<_> = (0..5).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..3]).unwrap();
    append_database_game(&path, &games[3]).unwrap();
    append_database_game(&path, &games[4]).unwrap();
    let mut longer = GameBuilder::new(
        vec![tag("White", "Ada"), tag("Opening", "QG")],
        ChessPosition::default(),
    );
    play(&mut longer, &["d4", "d5", "c4"]).unwrap();
    longer.begin_variation().unwrap();
    play(&mut longer, &["Nf3"]).unwrap();
    longer.end_variation();
    let shorter = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
    let longer = longer.finish("1-0".parse().unwrap());
    for place in [4, 0, 2] {
        for game in [&longer, &shorter, &longer] {
            replace_database_game(
                &path,
                id(&path).unwrap(),
                one_based(place),
                game,
                &games[place],
            )
            .unwrap();
            games[place] = game.clone();
            assert_eq!(read(&path).unwrap(), games);
        }
    }
    let mut database = Database::open(&path).unwrap();
    let players = |name: &str| GameQuery {
        conditions: vec![Condition::Player(Name::Part(name.to_owned()))],
        ..GameQuery::default()
    };
    assert_eq!(database.query(&players("ada"), None).unwrap().total, 3);
    assert_eq!(database.query(&players("player"), None).unwrap().total, 2);
    database.verify().unwrap();
    let saves: Vec<_> = database.saves().map(|save| save.unwrap().1).collect();
    assert_eq!(saves, [5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 4, 3]);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

#[test]
fn a_game_is_replaced_only_while_the_collection_holds_the_one_that_was_opened() {
    let directory = Directory::new("replace-changed").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..4).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..3]).unwrap();
    let before = fs::read(&path).unwrap();
    // Another game at this number, one more game than there are, and no game at all.
    for (place, held) in [(0, 1), (3, 2), (usize::MAX - 1, 0)] {
        let refused = replace_database_game(
            &path,
            id(&path).unwrap(),
            one_based(place),
            &games[3],
            &games[held],
        )
        .unwrap_err();
        assert_eq!(
            PgnWriteConflict::from_io_error(&refused),
            Some(PgnWriteConflict::GameChanged)
        );
        assert!(fs::read(&path).unwrap() == before);
    }
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

#[test]
fn a_game_is_replaced_only_in_the_database_that_it_came_from() {
    let directory = Directory::new("replace-elsewhere").unwrap();
    let path = directory.0.join("games");
    let other = directory.0.join("other");
    let games: Vec<_> = (0..4).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..3]).unwrap();
    let opened = id(&path).unwrap();
    let replace = |game| replace_database_game(&path, opened, one_based(1), game, &games[1]);
    let backup = directory.0.join("backup");
    back_up_database(&path, &backup, &PendingWrite::default()).unwrap();

    // The same games at the same numbers do not make it the same database. With a second name the
    // file would be replaced and not changed in place.
    fs::rename(&path, directory.0.join("moved")).unwrap();
    store(&path, &games[..3]).unwrap();
    let before = fs::read(&path).unwrap();
    for second_name in [false, true] {
        if second_name {
            fs::hard_link(&path, &other).unwrap();
        }
        assert_eq!(
            PgnWriteConflict::from_io_error(&replace(&games[3]).unwrap_err()),
            Some(PgnWriteConflict::OtherDatabase)
        );
        assert!(append_database_game_to(&path, opened, &games[3]).is_err());
        assert!(fs::read(&path).unwrap() == before);
    }

    // An older copy and a newer one still are the same database.
    fs::rename(&backup, &path).unwrap();
    let saved = replace(&games[3]).unwrap();
    assert_eq!((saved.number, saved.database), (2, opened));
    let expected = [&games[0], &games[3], &games[2]].map(Clone::clone);
    assert_eq!(read(&path).unwrap(), expected);
    fs::rename(directory.0.join("moved"), &path).unwrap();
    append_database_game(&path, &games[0]).unwrap();
    replace(&games[3]).unwrap();
    assert_eq!(read(&path).unwrap()[..3], expected);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 2);
}

#[test]
fn a_database_keeps_its_id_and_every_new_one_gets_its_own() {
    let directory = Directory::new("ids").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..4).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..2]).unwrap();
    let first = id(&path).unwrap();
    let task = PendingWrite::default;
    assert_eq!(
        append_database_game(&path, &games[2]).unwrap().database,
        first
    );
    replace_database_game(&path, first, one_based(0), &games[3], &games[0]).unwrap();
    assert_eq!(id(&path).unwrap(), first);
    copy_games(&games[..1], &path, &task()).unwrap();
    assert_eq!(id(&path).unwrap(), first);
    let mut batch = PgnBatch::new().unwrap();
    batch
        .push("[Site \"a\"]\n[Result \"1-0\"]\n\n1. e4 1-0\n")
        .unwrap();
    let file = Database::open(&path).unwrap().file_identity().unwrap();
    let key = GameKey(&[("Site", |site| Some(site.into()))]);
    let added = batch.add_new_to_database(&path, Some(first), key, |_| Ok(()));
    assert_eq!(added.unwrap().added, 1);
    assert_eq!(id(&path).unwrap(), first);
    // With a second name the file is written again.
    let second_name = directory.0.join("second name");
    fs::hard_link(&path, &second_name).unwrap();
    append_database_game(&path, &games[2]).unwrap();
    let rewritten = Database::open(&path).unwrap();
    assert_ne!(rewritten.file_identity().unwrap(), file);
    assert_eq!(rewritten.id(), first);

    let backup = directory.0.join("backup");
    back_up_database(&path, &backup, &task()).unwrap();
    assert!(fs::read(&backup).unwrap() == fs::read(&path).unwrap());
    let mut ids = vec![first];
    let all = read(&path).unwrap();
    for (name, sources) in [
        ("copy", vec![path.clone()]),
        ("both", vec![path.clone(), second_name]),
        ("empty", Vec::new()),
    ] {
        let new = directory.0.join(name);
        compose_collection(&sources, &new, &task()).unwrap();
        if name == "copy" {
            assert_eq!(read(&new).unwrap(), all);
        }
        ids.push(id(&new).unwrap());
    }
    let same_games = directory.0.join("same games");
    store(&same_games, &all).unwrap();
    ids.push(id(&same_games).unwrap());
    for (place, id) in ids.iter().enumerate() {
        assert!(!ids[..place].contains(id), "{ids:?}");
    }
}

#[test]
fn a_batch_goes_only_into_the_database_that_it_is_meant_for() {
    let directory = Directory::new("batch-elsewhere").unwrap();
    let path = directory.0.join("games");
    let other = directory.0.join("other");
    let games: Vec<_> = (0..3).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    store(&other, &games[1..]).unwrap();
    let meant = id(&path).unwrap();
    let add = |site: &str| {
        let mut batch = PgnBatch::new().unwrap();
        batch
            .push(&format!(
                "[Site \"{site}\"]\n[Result \"1-0\"]\n\n1. e4 1-0\n"
            ))
            .unwrap();
        let key = GameKey(&[("Site", |site| Some(site.into()))]);
        let added = batch.add_new_to_database(&path, Some(meant), key, |_| Ok(()));
        added.map(|report| report.added)
    };

    // A save writes a new file because this one has a second name, which keeps an older copy.
    let copy = directory.0.join("copy");
    fs::hard_link(&path, &copy).unwrap();
    append_database_game(&path, &games[1]).unwrap();
    assert_eq!(add("a").unwrap(), 1);
    assert_eq!(Database::open(&path).unwrap().game_count(), 3);
    fs::rename(&copy, &path).unwrap();
    assert_eq!(add("a").unwrap(), 1);
    assert_eq!(Database::open(&path).unwrap().game_count(), 2);

    // Another database copied over the file keeps the number that the system gave the file.
    fs::copy(&other, &path).unwrap();
    assert!(add("b").is_err());
    assert_eq!(read(&path).unwrap(), games[1..]);
}

#[cfg(unix)]
#[test]
fn games_that_went_into_a_replaced_file_do_not_count_as_saved() {
    let directory = Directory::new("replaced-meanwhile").unwrap();
    let path = directory.0.join("games");
    let other = directory.0.join("other");
    let games: Vec<_> = (0..3).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    store(&other, &games[1..]).unwrap();
    let mut batch = PgnBatch::new().unwrap();
    batch
        .push("[Site \"a\"]\n[Result \"1-0\"]\n\n1. e4 1-0\n")
        .unwrap();
    let key = GameKey(&[("Site", |site| Some(site.into()))]);
    let replace = |_: &mut Database| fs::rename(&other, &path);
    let meant = id(&path).unwrap();
    let added = batch.add_new_to_database(&path, Some(meant), key, replace);
    assert_eq!(read(&path).unwrap(), games[1..]);
    assert!(added.is_err());
}

#[test]
fn a_copy_does_not_tell_what_was_removed_from_its_source() {
    let directory = Directory::new("removed").unwrap();
    let game = |white: &str, note: &str| {
        let mut game = GameBuilder::new(vec![tag("White", white)], ChessPosition::default());
        play(&mut game, &["e4", "e5"]).unwrap();
        game.comment(note.to_owned());
        game.finish(Outcome::Unknown)
    };
    let (kept, before) = (game("Ada", "Good"), game("Secret name", "Secret note"));
    let after = game("Ben", "Better");
    let [changed, plain] = ["changed", "plain"].map(|name| directory.0.join(name));
    store(&changed, &[kept.clone(), before.clone()]).unwrap();
    let database = id(&changed).unwrap();
    replace_database_game(&changed, database, one_based(1), &after, &before).unwrap();
    store(&plain, &[kept, after]).unwrap();

    let [copied, expected] = [changed, plain].map(|source| {
        let copy = source.with_extension("copy");
        compose_collection(&[source], &copy, &PendingWrite::default()).unwrap();
        without_id(undated(fs::read(copy).unwrap()))
    });
    assert!(
        copied == expected,
        "The copy holds more than the games of its source."
    );
}

#[test]
fn a_refused_replacement_leaves_the_earlier_games() {
    let directory = Directory::new("replace-refused").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..150).map(|number| small_game(number).unwrap()).collect();
    let other = small_game(777).unwrap();
    let replace_in =
        |database| replace_database_game(&path, database, one_based(40), &other, &games[40]);
    let missing = replace_in(DatabaseId::default()).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    store(&path, &games).unwrap();
    // Windows lets nobody read a locked file, so the ID comes first.
    let database = id(&path).unwrap();
    let replace = || replace_in(database);
    let before = fs::read(&path).unwrap();

    let lock = fs::File::open(&path).unwrap();
    lock.try_lock().unwrap();
    assert!(replace().is_err());
    drop(lock);
    let permissions = fs::metadata(&path).unwrap().permissions();
    let mut read_only = permissions.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&path, read_only).unwrap();
    let refused = replace().unwrap_err();
    fs::set_permissions(&path, permissions).unwrap();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    assert!(fs::read(&path).unwrap() == before);

    replace().unwrap();
    assert_eq!(read(&path).unwrap()[40], other);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

/// Creates a collection that is too large to write it again whenever a game is replaced, with
/// small games at its end.
fn store_large(path: &Path, small: usize) -> Result<Vec<Game>, Box<dyn Error>> {
    let mut long = GameBuilder::new(Vec::new(), ChessPosition::default());
    long.comment(noise(3_000_000));
    let mut games = vec![long.finish(Outcome::Unknown); 8];
    store(path, &games)?;
    for number in 0..small {
        games.push(small_game(number)?);
    }
    copy_games(&games[8..], path, &PendingWrite::default())?;
    Ok(games)
}

#[test]
fn an_interrupted_replacement_in_a_large_collection_leaves_the_earlier_games() {
    let directory = Directory::new("replace-interrupted").unwrap();
    let path = directory.0.join("games");
    let games = store_large(&path, 150).unwrap();
    let other = small_game(777).unwrap();
    let replace = || {
        let database = id(&path).unwrap();
        replace_database_game(&path, database, one_based(48), &other, &games[48]).unwrap();
    };
    let before = fs::read(&path).unwrap();
    replace();
    let after = fs::read(&path).unwrap();
    assert!(after[28..before.len()] == before[28..]);
    // The place of the newest state is written last, so until then it is the old one.
    let mut interrupted = after.clone();
    interrupted[12..28].copy_from_slice(&before[12..28]);
    fs::write(&path, &interrupted).unwrap();
    let file = fs::File::options().write(true).open(&path).unwrap();
    let step = (after.len() - before.len()) / 20 + 1;
    for length in (before.len()..after.len()).step_by(step).rev() {
        file.set_len(length as u64).unwrap();
        assert!(read(&path).unwrap() == games, "cut at byte {length}");
    }
    drop(file);
    replace();
    assert_eq!(read(&path).unwrap()[48], other);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

#[test]
fn a_replacement_writes_the_file_again_when_its_old_bytes_must_go_or_stay() {
    let directory = Directory::new("replace-again").unwrap();
    let path = directory.0.join("games");
    let mut games: Vec<_> = (0..3).map(|number| small_game(number).unwrap()).collect();
    let mut long = GameBuilder::new(Vec::new(), ChessPosition::default());
    long.comment(noise(3_000_000));
    games.push(long.finish(Outcome::Unknown));
    store(&path, &games).unwrap();
    let length = fs::metadata(&path).unwrap().len();
    // Writing the long game behind itself would leave too many superseded bytes.
    let other = small_game(4).unwrap();
    replace_database_game(&path, id(&path).unwrap(), one_based(1), &other, &games[1]).unwrap();
    games[1] = other;
    assert_eq!(read(&path).unwrap(), games);
    assert!(fs::metadata(&path).unwrap().len() < length + 200);

    // A second name of the file keeps its games.
    let copy = directory.0.join("copy");
    fs::hard_link(&path, &copy).unwrap();
    let other = small_game(5).unwrap();
    replace_database_game(&path, id(&path).unwrap(), one_based(0), &other, &games[0]).unwrap();
    assert_eq!(read(&copy).unwrap(), games);
    games[0] = other;
    assert_eq!(read(&path).unwrap(), games);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 2);
}

#[test]
fn no_game_is_lost_when_several_writers_replace_a_collection_at_once() {
    let directory = Directory::new("several-writers").unwrap();
    let path = directory.0.join("games");
    let game = small_game(0).unwrap();
    store(&path, std::slice::from_ref(&game)).unwrap();
    let mut games = 1;
    for round in 0..20 {
        // With a second name the file must be replaced.
        let copy = directory.0.join(format!("copy {round}"));
        fs::hard_link(&path, &copy).unwrap();
        std::thread::scope(|scope| {
            let append = || append_database_game(&path, &game).is_ok();
            let writers = [(); 4].map(|()| scope.spawn(append));
            for writer in writers {
                games += u64::from(writer.join().unwrap());
            }
        });
        assert_eq!(Database::open(&path).unwrap().game_count(), games);
    }
    assert!(games > 20, "{games} games");
    // The collection and its copies.
    assert_eq!(directory.0.read_dir().unwrap().count(), 21);
}

#[test]
fn copied_games_go_behind_the_others_unless_they_are_there_already() {
    let directory = Directory::new("copy-games").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..4).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..2]).unwrap();
    let mut commented = GameBuilder::new(games[1].tags().to_vec(), ChessPosition::default());
    play(&mut commented, &["e4"]).unwrap();
    commented.comment("Another opinion".to_owned());
    let commented = commented.finish(games[1].result());
    let unnamed = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
    let odd_names = GameBuilder::new(
        vec![
            tag("White", "A\tname \n on two lines"),
            tag("Black", &"Long".repeat(500)),
            tag("Event", ""),
        ],
        ChessPosition::default(),
    )
    .finish(Outcome::Unknown);
    let chosen = [
        &games[3], &games[1], &commented, &unnamed, &odd_names, &games[3],
    ]
    .map(Clone::clone);
    let copy = || copy_games(&chosen, &path, &PendingWrite::default()).unwrap();
    let report = |added, skipped| AddedGames {
        added,
        skipped,
        left_out: 0,
    };

    assert_eq!(copy(), report(4, 2));
    let [first, second, _, fourth] = games.try_into().unwrap();
    let expected = [first, second, fourth, commented, unnamed, odd_names];
    assert_eq!(read(&path).unwrap(), expected);
    let before = fs::read(&path).unwrap();
    assert_eq!(copy(), report(0, 6));
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

#[test]
fn a_collection_remembers_when_it_was_saved() {
    let directory = Directory::new("saves").unwrap();
    let path = directory.0.join("games");
    let now = || {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        u64::try_from(time.as_millis()).unwrap()
    };
    let before = now();
    store(&path, &[]).unwrap();
    for number in 0..3 {
        append_database_game(&path, &small_game(number).unwrap()).unwrap();
    }
    let saves = || {
        let database = Database::open(&path).unwrap();
        database.saves().collect::<Result<Vec<_>, _>>().unwrap()
    };
    let earlier = saves();
    let games: Vec<_> = earlier.iter().map(|(_, games)| *games).collect();
    assert_eq!(games, [3, 2, 1, 0]);
    let times = earlier.iter().rev().map(|(time, _)| *time);
    let times = iter::once(before).chain(times).chain([now()]);
    assert!(times.is_sorted());

    // A second name makes the next append write a new file, which keeps the list.
    fs::hard_link(&path, directory.0.join("copy")).unwrap();
    append_database_game(&path, &small_game(3).unwrap()).unwrap();
    let saves = saves();
    assert_eq!(saves[0].1, 4);
    assert_eq!(saves[1..], earlier);
}

#[test]
fn a_state_has_the_same_name_until_something_is_saved() {
    let directory = Directory::new("state").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..3).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    let database = Database::open(&path).unwrap();
    let first = database.state().unwrap();
    assert_eq!(Database::newest_state(&path).unwrap(), first);
    assert_eq!(Database::open(&path).unwrap().state().unwrap(), first);

    append_database_game(&path, &games[1]).unwrap();
    let added = Database::newest_state(&path).unwrap();
    replace_database_game(
        &path,
        id(&path).unwrap(),
        one_based(1),
        &games[2],
        &games[1],
    )
    .unwrap();
    let replaced = Database::newest_state(&path).unwrap();
    assert!(added != first && replaced != added);
    assert_eq!(database.state().unwrap(), first);

    let copy = directory.0.join("copy");
    fs::copy(&path, &copy).unwrap();
    assert_ne!(Database::newest_state(&copy).unwrap(), replaced);
    fs::write(&copy, b"no database").unwrap();
    assert!(matches!(
        Database::newest_state(&copy),
        Err(OpenError::NotDatabase)
    ));
}

#[test]
fn a_database_continues_an_earlier_one_after_later_saves() {
    let directory = Directory::new("continues").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..5).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..2]).unwrap();
    let open = || Database::open(&path).unwrap();
    let first = open();
    assert!(open().continues(&first));

    append_database_game(&path, &games[2]).unwrap();
    replace_database_game(
        &path,
        id(&path).unwrap(),
        one_based(1),
        &games[3],
        &games[1],
    )
    .unwrap();
    let grown = open();
    assert!(grown.continues(&first));
    assert!(!first.continues(&grown));

    // A second name makes the next append write a new file.
    fs::hard_link(&path, directory.0.join("second name")).unwrap();
    append_database_game(&path, &games[4]).unwrap();
    let rewritten = open();
    assert_ne!(
        rewritten.file_identity().unwrap(),
        grown.file_identity().unwrap()
    );
    assert!(rewritten.continues(&grown));
    assert!(rewritten.continues(&first));
    assert!(!grown.continues(&rewritten));

    // A copy that was saved on its own has the same ID. Even its saves can look the same, if it got
    // as many games in the same millisecond.
    let copy = directory.0.join("copy");
    fs::copy(&path, &copy).unwrap();
    append_database_game(&path, &games[0]).unwrap();
    append_database_game(&copy, &small_game(6).unwrap()).unwrap();
    let last = open();
    let mut bytes = fs::read(&copy).unwrap();
    let state = number(&bytes, 12);
    let (saved, _) = last.saves().next().unwrap().unwrap();
    bytes[state + 8..state + 16].copy_from_slice(&saved.to_le_bytes());
    let checksum = crc32fast::hash(&bytes[state..state + 32]).to_le_bytes();
    bytes[state + 32..state + 36].copy_from_slice(&checksum);
    let checksum = crc32fast::hash(&bytes[newest(&bytes)]).to_le_bytes();
    bytes[24..28].copy_from_slice(&checksum);
    fs::write(&copy, bytes).unwrap();
    fs::rename(&copy, &path).unwrap();
    let diverged = open();
    let history = |database: &Database| database.saves().map(Result::unwrap).collect::<Vec<_>>();
    assert_eq!(history(&diverged), history(&last));
    assert!(!diverged.continues(&last));
}

#[test]
fn a_database_continues_an_earlier_one_however_often_its_games_were_replaced() {
    let directory = Directory::new("continues-replaced").unwrap();
    let path = directory.0.join("games");
    let copy = directory.0.join("copy");
    let games: Vec<_> = (0..14).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    let replace = |path: &Path, round: usize| {
        let database = id(path).unwrap();
        let (game, held) = (&games[round + 1], &games[round]);
        replace_database_game(path, database, one_based(0), game, held).unwrap();
        Database::open(path).unwrap()
    };
    let first = Database::open(&path).unwrap();
    let mut earlier = Database::open(&path).unwrap();
    for round in 0..12 {
        let later = replace(&path, round);
        // Each of these saves writes a new file.
        assert_ne!(
            later.file_identity().unwrap(),
            earlier.file_identity().unwrap()
        );
        assert!(later.continues(&earlier) && later.continues(&first));
        assert!(!earlier.continues(&later));
        earlier = later;
    }
    // Two copies that get the same game on their own are two databases from then on.
    fs::copy(&path, &copy).unwrap();
    let [one, other] = [&path, &copy].map(|path| replace(path, 12));
    assert!(one.continues(&earlier) && other.continues(&earlier));
    assert!(!one.continues(&other) && !other.continues(&one));
}

#[test]
fn a_database_continues_no_other_one_that_took_its_place() {
    let directory = Directory::new("continues-other").unwrap();
    let path = directory.0.join("games");
    let other = directory.0.join("other");
    let games: Vec<_> = (0..4).map(|number| small_game(number).unwrap()).collect();
    store(&other, &games[2..]).unwrap();
    append_database_game(&other, &games[0]).unwrap();
    let written_over: fn(&Path, &Path) = |other, path| {
        fs::copy(other, path).unwrap();
    };
    let renamed: fn(&Path, &Path) = |other, path| fs::rename(other, path).unwrap();
    for replace in [written_over, renamed] {
        fs::remove_file(&path).ok();
        store(&path, &games[..2]).unwrap();
        let first = Database::open(&path).unwrap();
        replace(&other, &path);
        assert!(!Database::open(&path).unwrap().continues(&first));
    }
}

#[test]
fn a_database_saved_at_the_same_time_with_as_many_games_is_another_one() {
    let directory = Directory::new("same-time").unwrap();
    let path = directory.0.join("games");
    let other = directory.0.join("other");
    let game = |name: &str, moves: &[&str], comment: &str| {
        let mut game = GameBuilder::new(vec![tag("White", name)], ChessPosition::default());
        play(&mut game, moves).unwrap();
        game.comment(comment.to_owned());
        game.finish(Outcome::Unknown)
    };
    let held = game("Ada", &["d4", "d5"], "Good");
    for different in [
        game("Eva", &["d4", "d5"], "Good"),
        game("Ada", &["e4", "e5"], "Good"),
        game("Ada", &["d4", "d5"], "Poor"),
    ] {
        for (path, second) in [(&path, &held), (&other, &different)] {
            fs::remove_file(path).ok();
            store(path, &[held.clone(), second.clone()]).unwrap();
        }
        let first = Database::open(&path).unwrap();
        let (time, _) = first.saves().next().unwrap().unwrap();

        let mut bytes = fs::read(&other).unwrap();
        let state = number(&bytes, 12);
        bytes[state + 8..state + 16].copy_from_slice(&time.to_le_bytes());
        let checksum = crc32fast::hash(&bytes[state..state + 32]).to_le_bytes();
        bytes[state + 32..state + 36].copy_from_slice(&checksum);
        let checksum = crc32fast::hash(&bytes[newest(&bytes)]).to_le_bytes();
        bytes[24..28].copy_from_slice(&checksum);
        fs::write(&other, bytes).unwrap();

        let second = Database::open(&other).unwrap();
        let saves = |database: &Database| database.saves().map(Result::unwrap).collect::<Vec<_>>();
        assert_eq!(saves(&second), saves(&first));
        assert!(!second.continues(&first));
    }
}

#[test]
fn readers_see_whole_states_while_games_are_added() {
    let directory = Directory::new("readers").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..300).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    let mut earlier = Database::open(&path).unwrap();
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let adding = scope.spawn(|| {
            start.wait();
            for (number, game) in games.iter().enumerate().skip(1) {
                if number % 50 == 0 {
                    // A second name makes this append write a new file.
                    let name = directory.0.join(format!("{number}"));
                    fs::hard_link(&path, name).unwrap();
                }
                append_database_game(&path, game).unwrap();
            }
        });
        let mut looks = 0;
        start.wait();
        while !adding.is_finished() {
            looks += 1;
            let mut database = Database::open(&path).unwrap();
            assert!(database.continues(&earlier));
            let count = usize::try_from(database.game_count()).unwrap();
            let start = ChessPosition::default();
            let found = database.search_position(&start, None, NonZeroUsize::MIN);
            assert_eq!(found.unwrap().games.total, count);
            let read: Vec<_> = database.games().unwrap().map(Result::unwrap).collect();
            assert!(read == games[..count], "{count} games");
            earlier = database;
        }
        assert!(looks > 0, "nobody looked while games were added");
    });
    assert_eq!(read(&path).unwrap(), games);
}

#[test]
fn comments_on_adjacent_moves_keep_their_owners_in_a_database() {
    let directory = Directory::new("before-comment").unwrap();
    let path = directory.0.join("game.zobrist");
    let mut games = Vec::new();
    let pgn = b"1. e4 {Centre} {[%zobrist before] Reply?} 1... c5 {Sicilian} *";
    pgn::read_games(pgn.as_slice(), |entry| {
        if let Entry::Game { game, problem, .. } = entry {
            assert_eq!(problem, None);
            games.push(*game);
        }
    })
    .unwrap();
    store(&path, &games).unwrap();
    let reopened = read(&path).unwrap();
    let mut line = reopened[0].steps();
    assert_eq!(line.next().unwrap().node().comments_after(), ["Centre"]);
    let reply = line.next().unwrap();
    assert_eq!(reply.node().comments_before(), ["Reply?"]);
    assert_eq!(reply.node().comments_after(), ["Sicilian"]);
    assert_eq!(reopened, games);
}

#[test]
fn a_comment_in_front_of_a_move_in_a_variation_keeps_its_owner_in_a_database() {
    let directory = Directory::new("before-comment-variation").unwrap();
    let source = directory.0.join("source.pgn");
    let path = directory.0.join("game.zobrist");
    let pgn = "1. e4 (1. d4 {Queen's pawn} {[%zobrist before] Reply?} 1... d5 {Closed}) 1... c5 *";
    fs::write(&source, pgn).unwrap();
    import_pgn(&source, &path, |_| Ok(())).unwrap();
    let games = read(&path).unwrap();
    let first = games[0].steps().next().unwrap();
    let variation = first.variations().next().unwrap();
    let comments: Vec<_> = variation
        .map(|step| (step.node().comments_before(), step.node().comments_after()))
        .collect();
    assert_eq!(
        comments,
        [
            (&[][..], &["Queen's pawn".to_owned()][..]),
            (&["Reply?".to_owned()], &["Closed".to_owned()]),
        ]
    );
}

#[test]
fn both_versions_of_the_fixture_read_as_two_games_and_rebuild_byte_for_byte() {
    let start = |round, white, black, result| {
        GameBuilder::new(
            vec![
                tag("Event", "Example"),
                tag("Site", "?"),
                tag("Date", "2024.01.01"),
                tag("Round", round),
                tag("White", white),
                tag("Black", black),
                tag("Result", result),
            ],
            ChessPosition::default(),
        )
    };
    let mut first = start("1", "Alpha", "Beta", "1-0");
    play(&mut first, &["e4", "e5", "Qh5", "Nc6", "Bc4", "Nf6"]).unwrap();
    first.annotate(AnnotationSymbol(4)).unwrap();
    first.comment("Overlooks the mate.".to_owned());
    first.begin_variation().unwrap();
    play(&mut first, &["g6", "Qf3"]).unwrap();
    first.end_variation();
    play(&mut first, &["Qxf7#"]).unwrap();

    let mut second = start("2", "Gamma", "Delta", "0-1");
    play(&mut second, &["f3", "e5", "g4", "Qh4#"]).unwrap();
    let expected = [
        first.finish("1-0".parse().unwrap()),
        second.finish("0-1".parse().unwrap()),
    ];
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let fixture = fixtures.join("clean.zobrist");
    assert_eq!(read(&fixture).unwrap(), expected);
    let directory = Directory::new("fixture").unwrap();
    let path = directory.0.join("games");
    store(&path, &expected).unwrap();
    let written = |path: &Path| without_id(undated(fs::read(path).unwrap()));
    let fixture = written(&fixture);
    // The fixture is one of the first files of this version, with nothing behind its state.
    let rebuilt = written(&path);
    assert_eq!(rebuilt[..rebuilt.len() - 32], fixture);

    let path = directory.0.join("version-1");
    fs::copy(fixtures.join("version-1.zobrist"), &path).unwrap();
    upgrade_database(&path, &PendingWrite::default()).unwrap();
    assert_eq!(written(&path), rebuilt);
}

#[test]
fn comparison_keeps_original_numbers_and_groups_only_matching_games_between_sources() {
    let directory = Directory::new("compare").unwrap();
    let game = |round: &str, moves: &[&str]| {
        let mut builder = GameBuilder::new(
            vec![
                tag("White", "Ada"),
                tag("Black", "Bea"),
                tag("Round", round),
            ],
            ChessPosition::default(),
        );
        play(&mut builder, moves).unwrap();
        builder.finish(Outcome::Unknown)
    };
    let first = directory.0.join("first");
    let second = directory.0.join("second");
    let repeated = game("1", &["e4", "e5", "Nf3"]);
    store(
        &first,
        &[repeated.clone(), repeated.clone(), game("2", &["e4"])],
    )
    .unwrap();
    store(
        &second,
        &[
            game("1", &["d4"]),
            repeated,
            game("1", &["e4", "e5", "Nc3"]),
            game("3", &["e4", "e5", "Nf3"]),
            game("4", &["e4", "c5"]),
        ],
    )
    .unwrap();
    let sources = [
        Database::open(&first).unwrap(),
        Database::open(&second).unwrap(),
    ];
    let mut board = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut board, &["e4"]).unwrap();
    let search = |source, san| {
        Database::compare_position(&sources, board.position(), source, san, NonZeroUsize::MIN)
            .unwrap()
    };
    let all = search(None, None);
    assert_eq!(all.total, 6);
    assert_eq!(all.rows[0].origins, [(0, 1), (1, 2)]);
    assert_eq!(all.rows[0].ply, 1);
    assert_eq!(all.rows[0].san.as_deref(), Some("e5"));
    assert_eq!(all.rows[1].origins, [(0, 2)]);
    assert_eq!(all.rows[2].san, None);
    assert_eq!(all.rows[3].origins, [(1, 3)]);
    assert_eq!(all.rows[4].origins, [(1, 4)]);
    assert_eq!(all.rows[5].origins, [(1, 5)]);
    assert_eq!(all.moves[0].san, "e5");
    assert_eq!(all.moves[0].cells[0].as_ref().unwrap().games, 2);
    assert_eq!(all.moves[0].cells[1].as_ref().unwrap().games, 3);
    assert_eq!(all.moves[1].san, "c5");
    assert_eq!(all.moves[1].cells[0], None);
    assert_eq!(search(None, Some("e5")).total, 4);
    let selected = search(Some(1), Some("e5"));
    assert_eq!(selected.total, 3);
    assert_eq!(selected.moves, all.moves);
    assert_eq!(selected.rows[0].row.number, 2);
    assert_eq!(selected.rows[0].origins, [(1, 2), (0, 1)]);
    assert_eq!(search(Some(0), None).total, 3);
}

#[test]
fn comparison_pages_after_grouping_and_keeps_unidentified_games_separate() {
    let directory = Directory::new("compare-page").unwrap();
    let first = directory.0.join("first");
    let second = directory.0.join("second");
    let anonymous = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
    let mut games = vec![anonymous.clone()];
    for round in 1..=100 {
        let mut builder = GameBuilder::new(
            vec![
                tag("White", "Ada"),
                tag("Black", "Bea"),
                tag("Round", &round.to_string()),
            ],
            ChessPosition::default(),
        );
        play(&mut builder, &["Nf3", "Nf6", "Ng1", "Ng8", "e4"]).unwrap();
        games.push(builder.finish(Outcome::Unknown));
    }
    store(&first, &games).unwrap();
    games.reverse();
    store(&second, &games).unwrap();
    let sources = [
        Database::open(&first).unwrap(),
        Database::open(&second).unwrap(),
    ];
    let page = Database::compare_position(
        &sources,
        &ChessPosition::default(),
        None,
        None,
        NonZeroUsize::new(2).unwrap(),
    )
    .unwrap();
    assert_eq!(page.total, 102);
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.rows[0].origins, [(0, 101), (1, 1)]);
    assert_eq!(page.rows[0].ply, 0);
    assert_eq!(page.rows[0].san.as_deref(), Some("Nf3"));
    assert_eq!(page.rows[1].origins, [(1, 101)]);
    assert_eq!(page.rows[1].san, None);
    let scoped = Database::compare_position(
        &sources,
        &ChessPosition::default(),
        Some(0),
        None,
        NonZeroUsize::MIN,
    )
    .unwrap();
    assert_eq!(scoped.total, 101);
    assert_eq!(scoped.rows.len(), 100);
    assert_eq!(scoped.rows[99].origins, [(0, 100), (1, 2)]);
    assert_eq!(scoped.moves, page.moves);
}

fn continuations(matches: &PositionMatches) -> Vec<(&str, usize)> {
    matches
        .moves
        .iter()
        .map(|row| (row.san.as_str(), row.games))
        .collect()
}

#[test]
fn position_search_counts_transposed_main_lines_and_excludes_variations() {
    let directory = Directory::new("position-transposed").unwrap();
    let path = directory.0.join("games");
    let source = directory.0.join("games.pgn");
    fs::write(
        &source,
        concat!(
            "[Event \"A\"]\n\n1. Nf3 Nf6 2. g3 g6 3. Bg2 *\n\n",
            "[Event \"B\"]\n\n1. g3 Nf6 2. Nf3 g6 3. d4 *\n\n",
            "[Event \"C\"]\n\n1. e4 (1. Nf3 Nf6 2. g3 g6 3. c4) e5 *\n",
        ),
    )
    .unwrap();
    let report = import_pgn(&source, &path, |_| Ok(())).unwrap();
    assert_eq!(
        (report.games, report.variations, report.problems),
        (3, 1, 0)
    );
    let mut database = Database::open(&path).unwrap();
    let mut board = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut board, &["Nf3", "Nf6", "g3", "g6"]).unwrap();
    for _ in 0..2 {
        let matches = database
            .search_position(board.position(), None, NonZeroUsize::MIN)
            .unwrap();
        assert_eq!(matches.games.total, 2);
        assert_eq!(continuations(&matches), [("Bg2", 1), ("d4", 1)]);
    }
    play(&mut board, &["c4"]).unwrap();
    let empty = database
        .search_position(board.position(), None, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(empty.games.total, 0);
    assert_eq!(empty.moves, []);
}

#[test]
fn position_search_counts_the_first_continuation_and_keeps_final_positions_in_games() {
    let directory = Directory::new("position").unwrap();
    let path = directory.0.join("games");
    let source = directory.0.join("games.pgn");
    fs::write(
        &source,
        concat!(
            "[White \"First\"]\n\n1. e4 e5 (1... c5 2. Nf3) 1-0\n\n",
            "[White \"Second\"]\n\n1. d4 d5 0-1\n\n",
            "[White \"Third\"]\n\n1. e4 1/2-1/2\n\n",
            "[White \"Fourth\"]\n\n1. Nf3 Nf6 2. Ng1 Ng8 3. e4 e5 *\n\n",
            "[White \"Fifth\"]\n\n*\n",
        ),
    )
    .unwrap();
    import_pgn(&source, &path, |_| Ok(())).unwrap();
    let original = fs::read(&path).unwrap();
    let mut database = Database::open(&path).unwrap();
    let first = NonZeroUsize::MIN;
    let start = database
        .search_position(&ChessPosition::default(), None, first)
        .unwrap();
    assert_eq!(start.games.total, 5);
    assert_eq!(
        start.moves,
        [
            DatabaseMove {
                san: "e4".to_owned(),
                games: 2,
                white_wins: 1,
                draws: 1,
                black_wins: 0
            },
            DatabaseMove {
                san: "Nf3".to_owned(),
                games: 1,
                white_wins: 0,
                draws: 0,
                black_wins: 0
            },
            DatabaseMove {
                san: "d4".to_owned(),
                games: 1,
                white_wins: 0,
                draws: 0,
                black_wins: 1
            },
        ]
    );
    let selected = database
        .search_position(&ChessPosition::default(), Some("e4"), first)
        .unwrap();
    assert_eq!(selected.moves, start.moves);
    assert_eq!(selected.games.total, 2);
    assert_eq!(
        selected
            .games
            .rows
            .iter()
            .map(|row| (row.number, row.white.as_str()))
            .collect::<Vec<_>>(),
        [(1, "First"), (3, "Third")]
    );
    let mut board = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut board, &["e4"]).unwrap();
    let after = database
        .search_position(board.position(), None, first)
        .unwrap();
    assert_eq!(after.games.total, 3);
    assert_eq!(
        after.moves,
        [DatabaseMove {
            san: "e5".to_owned(),
            games: 2,
            white_wins: 1,
            draws: 0,
            black_wins: 0
        }]
    );
    assert_eq!(
        database
            .search_position(board.position(), Some("e5"), first)
            .unwrap()
            .games
            .total,
        2
    );
    play(&mut board, &["c5"]).unwrap();
    let none = database
        .search_position(board.position(), None, first)
        .unwrap();
    assert_eq!(none.games.total, 0);
    assert_eq!(none.moves, []);
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn a_repertoire_has_every_position_of_its_lines_up_to_the_last_one() {
    let directory = Directory::new("repertoire").unwrap();
    let path = directory.0.join("games");
    let mut game = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut game, &["e4", "e5"]).unwrap();
    game.begin_variation().unwrap();
    play(&mut game, &["c5", "Nf3"]).unwrap();
    game.end_variation();
    store(&path, &[game.finish(Outcome::Unknown)]).unwrap();
    let after = |moves: &[&str]| {
        let mut board = GameBuilder::new(Vec::new(), ChessPosition::default());
        play(&mut board, moves).unwrap();
        board.position().clone()
    };
    let played = [
        &[][..],
        &["e4"],
        &["e4", "e5"],
        &["e4", "c5"],
        &["e4", "c5", "Nf3"],
    ]
    .map(after);
    let others = [&["d4"][..], &["e4", "e5", "Nf3"]].map(after);
    let database = Database::open(&path).unwrap();
    // The first answer reads the games, the second one comes from what the first has kept.
    for _ in 0..2 {
        let found = database.repertoire_positions(played.iter().chain(&others));
        let found: HashSet<_> = found.unwrap().collect();
        assert_eq!(found, played.iter().collect());
    }
}

#[test]
fn position_search_matches_transpositions_and_stored_starts_and_preserves_numbers_across_pages() {
    let directory = Directory::new("position-page").unwrap();
    let path = directory.0.join("games");
    let mut board = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut board, &["d4", "Nf6", "Nf3", "d5"]).unwrap();
    let mut stored = GameBuilder::new(Vec::new(), board.position().clone());
    play(&mut stored, &["c4"]).unwrap();
    let mut other_order = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut other_order, &["Nf3", "d5", "d4", "Nf6", "c4"]).unwrap();
    let mut games = vec![other_order.finish(Outcome::Unknown); 100];
    games.push(GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown));
    games.push(stored.finish(Outcome::Unknown));
    store(&path, &games).unwrap();
    let mut database = Database::open(&path).unwrap();
    let first = database
        .search_position(board.position(), None, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(first.games.total, 101);
    assert_eq!(first.games.rows.len(), 100);
    assert_eq!(first.moves[0].games, 101);
    let next = database
        .search_position(board.position(), Some("c4"), NonZeroUsize::new(2).unwrap())
        .unwrap();
    assert_eq!(next.games.total, 101);
    assert_eq!(next.games.rows.len(), 1);
    assert_eq!(next.games.rows[0].number, 102);
}

#[test]
fn year_filters_page_only_matching_dates_without_narrowing_the_position_index() {
    let directory = Directory::new("position-years").unwrap();
    let path = directory.0.join("games");
    let mut games = Vec::new();
    for round in 1..=101 {
        for (date, reply) in [("2018.12.31", "c5"), ("2021.??.??", "e5")] {
            let mut builder = GameBuilder::new(
                vec![tag("Date", date), tag("White", &format!("White {round}"))],
                ChessPosition::default(),
            );
            play(&mut builder, &["e4", reply]).unwrap();
            games.push(builder.finish(Outcome::Unknown));
        }
    }
    store(&path, &games).unwrap();
    let sources = [Database::open(&path).unwrap()];
    let mut board = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut board, &["e4"]).unwrap();
    for san in [None, None, Some("e5")] {
        let matches = Database::compare_position_filtered(
            &sources,
            board.position(),
            None,
            san,
            NonZeroUsize::new(2).unwrap(),
            Some(&(2021..=2021)),
        )
        .unwrap();
        assert_eq!(matches.total, 101);
        assert_eq!(matches.rows.len(), 1);
        assert_eq!(matches.rows[0].row.number, 202);
        assert_eq!(matches.rows[0].row.white, "White 101");
        assert_eq!(matches.rows[0].ply, 1);
        assert_eq!(matches.moves.len(), 1);
        assert_eq!(matches.moves[0].san, "e5");
        assert_eq!(matches.moves[0].cells[0].as_ref().unwrap().games, 101);
    }
    play(&mut board, &["c5"]).unwrap();
    let all = Database::compare_position(&sources, board.position(), None, None, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(all.total, 101);
    assert_eq!(all.rows[0].row.number, 1);
    assert_eq!(all.rows[0].ply, 2);
}

#[test]
fn position_search_distinguishes_castling_and_legal_en_passant_and_shows_mate() {
    let directory = Directory::new("position-rights").unwrap();
    let path = directory.0.join("games");
    let position = |text: &str| {
        text.parse::<WrittenPosition>()
            .unwrap()
            .check(CastlingRules::Standard, &[])
            .unwrap()
    };
    let with_rights = position("4k3/8/8/3pP3/8/8/8/4K2R w K d6 0 2");
    let mut capture = GameBuilder::new(Vec::new(), with_rights.clone());
    play(&mut capture, &["exd6"]).unwrap();
    store(&path, &[capture.finish(Outcome::Unknown)]).unwrap();
    let mut database = Database::open(&path).unwrap();
    let first = NonZeroUsize::MIN;
    for target in [with_rights, position("4k3/8/8/3pP3/8/8/8/4K2R w K d6 0 80")] {
        let matches = database.search_position(&target, None, first).unwrap();
        assert_eq!(matches.games.total, 1);
        assert_eq!(continuations(&matches), [("exd6", 1)]);
    }
    for different in [
        "4k3/8/8/3pP3/8/8/8/4K2R w - d6 0 2",
        "4k3/8/8/3pP3/8/8/8/4K2R w K - 0 2",
    ] {
        assert_eq!(
            database
                .search_position(&position(different), None, first)
                .unwrap()
                .games
                .total,
            0
        );
    }
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/clean.zobrist");
    let mut file = fs::File::open(fixture).unwrap();
    file.seek(io::SeekFrom::End(0)).unwrap();
    let mut database = Database::from_file(file).unwrap();
    let mut board = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut board, &["f3", "e5", "g4"]).unwrap();
    let mate = database
        .search_position(board.position(), None, first)
        .unwrap();
    assert_eq!(continuations(&mate), [("Qh4#", 1)]);
    play(&mut board, &["Qh4#"]).unwrap();
    let end = database
        .search_position(board.position(), None, first)
        .unwrap();
    assert_eq!(end.games.total, 1);
    assert_eq!(end.moves, []);
}

#[test]
fn indexed_position_ignores_en_passant_when_the_capturing_pawn_is_pinned() {
    let directory = Directory::new("position-pinned").unwrap();
    let path = directory.0.join("games");
    let position = |fen: &str| {
        fen.parse::<WrittenPosition>()
            .unwrap()
            .check(CastlingRules::Standard, &[])
            .unwrap()
    };
    let start = position("k3r3/3p4/8/4P3/8/8/8/4K3 b - - 0 1");
    let mut game = GameBuilder::new(Vec::new(), start.clone());
    play(&mut game, &["d5", "Kd2"]).unwrap();
    store(&path, &[game.finish(Outcome::Unknown)]).unwrap();
    let mut database = Database::open(&path).unwrap();
    database
        .search_position(&start, None, NonZeroUsize::MIN)
        .unwrap();
    let without_capture = position("k3r3/8/8/3pP3/8/8/8/4K3 w - - 12 32");
    let matches = database
        .search_position(&without_capture, None, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(matches.games.total, 1);
    assert_eq!(continuations(&matches), [("Kd2", 1)]);
    let black = position("k3r3/8/8/3pP3/8/8/8/4K3 b - - 0 2");
    let other_turn = database
        .search_position(&black, None, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(other_turn.games.total, 0);
}

#[test]
fn indexed_position_pages_match_the_games_across_sources() {
    let directory = Directory::new("position-index").unwrap();
    let first = directory.0.join("first");
    let second = directory.0.join("second");
    let mut targets = Vec::new();
    let mut game = |start: ChessPosition, moves: &[&str]| {
        let mut builder = GameBuilder::new(vec![tag("White", "Ada"), tag("Black", "Bea")], start);
        targets.push(builder.position().clone());
        for san in moves {
            play(&mut builder, &[san]).unwrap();
            targets.push(builder.position().clone());
        }
        builder.comment("Kept in this source".to_owned());
        builder.finish(Outcome::Unknown)
    };
    let repeated = game(
        ChessPosition::default(),
        &["Nf3", "Nf6", "Ng1", "Ng8", "d4", "d5", "--"],
    );
    let castle = game(
        ChessPosition::default(),
        &[
            "e4", "e5", "Nf3", "Nc6", "Bb5", "a6", "Ba4", "Nf6", "O-O", "Be7", "Re1", "b5", "Bb3",
            "d6", "c3", "O-O",
        ],
    );
    let capture = game(
        ChessPosition::default(),
        &["e4", "a6", "e5", "d5", "exd6", "cxd6"],
    );
    let promotion = game(
        "4k3/P7/8/8/8/8/8/4K3 w - - 0 1"
            .parse::<WrittenPosition>()
            .unwrap()
            .check(CastlingRules::Standard, &[])
            .unwrap(),
        &["a8=Q+"],
    );
    let mut games = vec![repeated; 137];
    games[20] = promotion.clone();
    games[24] = capture.clone();
    games[121] = castle.clone();
    games[136] = capture.clone();
    let collections = [games, vec![capture, castle, promotion]];
    store(&first, &collections[0]).unwrap();
    store(&second, &collections[1]).unwrap();
    let collections = Collections::new(&collections);
    let sources = [&first, &second].map(|path| Database::open(path).unwrap());
    let page = NonZeroUsize::MIN;
    std::thread::scope(|scope| {
        let mut other = sources[0].clone();
        let last = targets.last().unwrap();
        let reader = scope.spawn(move || other.search_position(last, None, page).unwrap());
        let start =
            Database::compare_position(&sources, &ChessPosition::default(), None, None, page)
                .unwrap();
        assert_eq!(start.total, 136);
        assert_eq!(reader.join().unwrap().games.rows[0].number, 21);
    });
    for target in &targets {
        let query = PositionQuery {
            target: target.clone(),
            ..PositionQuery::default()
        };
        let mut expected = collections.answer(&query, |_| true);
        expected.rows.truncate(100);
        let found = Database::compare_position(&sources, target, None, None, page).unwrap();
        assert!(!found.rows.is_empty());
        assert_eq!(format!("{found:?}"), format!("{expected:?}"));
    }
    let late = Database::compare_position(
        &sources,
        &ChessPosition::default(),
        None,
        Some("Nf3"),
        NonZeroUsize::new(2).unwrap(),
    )
    .unwrap();
    assert_eq!(late.total, 133);
    assert_eq!(late.rows[0].origins, [(0, 103)]);
    assert_eq!(late.rows.last().unwrap().origins, [(0, 136)]);
    assert_eq!(directory.0.read_dir().unwrap().count(), 2);
}

#[test]
fn imports_only_the_nested_pgn_without_extracting_or_overwriting_files() {
    let directory = Directory::new("zip-import").unwrap();
    let source = directory.0.join("Weekly.ZIP");
    let destination = directory.0.join("Weekly.zobrist");
    let archive = zip_games(
        CompressionMethod::Deflated,
        &[
            ("Notes.txt", "1. d4 d5 *"),
            (
                "Rounds/Weekly.PGN",
                "[White \"Alpha\"]\n\n1. e4 e5 1-0\n\n[White \"Beta\"]\n\n1. Nf3 *",
            ),
        ],
    )
    .unwrap();
    fs::write(&source, &archive).unwrap();
    assert_eq!(zip_pgns(&source).unwrap()[0].0, "Rounds/Weekly.PGN");
    let report = import_pgn(&source, &destination, |_| Ok(())).unwrap();
    assert_eq!(
        (report.games, report.main_line_moves, report.problems),
        (2, 3, 0)
    );
    let games = read(&destination).unwrap();
    assert_eq!(games[0].tag("White"), Some("Alpha"));
    assert_eq!(games[1].tag("White"), Some("Beta"));
    assert_eq!(directory.0.read_dir().unwrap().count(), 2);
    let original = fs::read(&destination).unwrap();
    assert!(matches!(import_pgn(&source, &destination, |_| Ok(())),
        Err(ImportError::Create(error)) if error.kind() == io::ErrorKind::AlreadyExists));
    assert_eq!(fs::read(&destination).unwrap(), original);
    assert_eq!(fs::read(source).unwrap(), archive);
}

fn zip_games(method: CompressionMethod, files: &[(&str, &str)]) -> zip::result::ZipResult<Vec<u8>> {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(method);
    for (name, contents) in files {
        writer.start_file(name, options)?;
        writer.write_all(contents.as_bytes())?;
    }
    Ok(writer.finish()?.into_inner())
}

#[test]
fn chooses_one_nested_pgn_by_full_name_and_checksum_and_rejects_stale_choices() {
    let directory = Directory::new("zip-choice").unwrap();
    let source = directory.0.join("Training.zip");
    let first = "Solutions/Mixed.pgn";
    let second = "No-Solutions/Mixed.pgn";
    let archive = zip_games(
        CompressionMethod::Deflated,
        &[
            (first, "[White \"One\"]\n\n1. e4 *"),
            ("Solutions/Mixed.cbh", "1. d4 *"),
            (second, "[White \"Two\"]\n\n1. c4 *"),
        ],
    )
    .unwrap();
    fs::write(&source, &archive).unwrap();
    let members = zip_pgns(&source).unwrap();
    assert_eq!(
        members
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        [first, second]
    );
    let import = |member: &(String, u32), path: &Path| {
        import_pgn_for_task(
            &source,
            Some((&member.0, member.1)),
            path,
            &PendingWrite::default(),
            |_| Ok(()),
            || (),
        )
    };
    for (member, white) in members.iter().zip(["One", "Two"]) {
        let destination = directory.0.join(format!("{white}.zobrist"));
        let (report, ()) = import(member, &destination).unwrap();
        assert_eq!(report.games, 1);
        assert_eq!(read(&destination).unwrap()[0].tag("White"), Some(white));
    }
    assert_eq!(fs::read(&source).unwrap(), archive);
    fs::write(
        &source,
        zip_games(CompressionMethod::Stored, &[(first, "1. b4 *")]).unwrap(),
    )
    .unwrap();
    for member in &members {
        let destination = directory.0.join("changed.zobrist");
        assert!(matches!(import(member, &destination),
            Err(ImportError::Read(error)) if error.to_string().contains("changed")));
        assert!(!destination.exists());
    }
    assert_eq!(directory.0.read_dir().unwrap().count(), 3);
}

#[test]
fn limits_the_number_of_archive_choices() {
    let directory = Directory::new("zip-limit").unwrap();
    let source = directory.0.join("Huge.zip");
    let names = (0..=256).map(|i| format!("{i}.pgn")).collect::<Vec<_>>();
    let files = names
        .iter()
        .map(|name| (name.as_str(), "*"))
        .collect::<Vec<_>>();
    fs::write(
        &source,
        zip_games(CompressionMethod::Stored, &files).unwrap(),
    )
    .unwrap();
    assert!(zip_pgns(&source).unwrap_err().to_string().contains("256"));
}

#[test]
fn rejects_conflicting_zip_headers_before_publishing_the_selected_game() {
    let directory = Directory::new("zip-headers").unwrap();
    let source = directory.0.join("Games.zip");
    let output = directory.0.join("Games.zobrist");
    let archive = zip_games(CompressionMethod::Stored, &[("A.pgn", "1. e4 *")]).unwrap();
    fs::write(&source, &archive).unwrap();
    let members = zip_pgns(&source).unwrap();
    let (name, checksum) = &members[0];
    let name_offset = archive
        .windows(5)
        .position(|bytes| bytes == b"A.pgn")
        .unwrap();
    // The local CRC-32 starts at byte 14. The central directory is unchanged.
    for offset in [name_offset, 14] {
        let mut damaged = archive.clone();
        damaged[offset] ^= 1;
        fs::write(&source, damaged).unwrap();
        let result = import_pgn_for_task(
            &source,
            Some((name, *checksum)),
            &output,
            &PendingWrite::default(),
            |_| Ok(()),
            || (),
        );
        assert!(matches!(result, Err(ImportError::Read(_))));
        assert!(!output.exists());
    }
}

#[test]
fn refuses_missing_ambiguous_and_damaged_zip_members_and_discards_the_stage() {
    let directory = Directory::new("zip-error").unwrap();
    let source = directory.0.join("Weekly.zip");
    let destination = directory.0.join("Weekly.zobrist");
    let mut damaged = zip_games(CompressionMethod::Stored, &[("game.pgn", "1. e4 e5 *")]).unwrap();
    let move_offset = damaged.windows(2).position(|bytes| bytes == b"e4").unwrap();
    damaged[move_offset] = b'd';
    for (archive, reason) in [
        (
            zip_games(CompressionMethod::Stored, &[("notes.txt", "Hello")]).unwrap(),
            "No PGN",
        ),
        (
            zip_games(CompressionMethod::Stored, &[("a.pgn", "*"), ("b.PGN", "*")]).unwrap(),
            "Multiple PGNs",
        ),
        (b"not an archive".to_vec(), "Could not read the ZIP archive"),
        (damaged, "Could not read the ZIP archive"),
    ] {
        fs::write(&source, &archive).unwrap();
        assert!(matches!(import_pgn(&source, &destination, |_| Ok(())),
            Err(ImportError::Read(error)) if error.to_string().contains(reason)));
        assert_eq!(fs::read(&source).unwrap(), archive);
        assert_eq!(directory.0.read_dir().unwrap().count(), 1);
    }
}

#[test]
fn streams_concatenated_zstandard_frames_across_a_game_and_refuses_a_truncated_last_frame() {
    let directory = Directory::new("zstandard").unwrap();
    let source = directory.0.join("League.pgn.zst");
    let destination = directory.0.join("League.zobrist");
    let mut bytes = compress_to_vec(
        "[White \"One\"]\n\n1. e4 e".as_bytes(),
        CompressionLevel::Fastest,
    );
    bytes.extend(compress_to_vec(
        "5 *\n\n[White \"Two\"]\n\n1. c4 *".as_bytes(),
        CompressionLevel::Fastest,
    ));
    fs::write(&source, &bytes).unwrap();
    let report = import_pgn(&source, &destination, |_| Ok(())).unwrap();
    assert_eq!(
        (report.games, report.main_line_moves, report.problems),
        (2, 3, 0)
    );
    assert_eq!(read(&destination).unwrap()[1].tag("White"), Some("Two"));
    assert_eq!(fs::read(&source).unwrap(), bytes);
    fs::write(&source, &bytes[..bytes.len() - 1]).unwrap();
    assert!(
        matches!(import_pgn(&source, &directory.0.join("partial"), |_| Ok(())),
        Err(ImportError::Read(error)) if error.to_string().contains("Zstandard"))
    );
    assert_eq!(directory.0.read_dir().unwrap().count(), 2);
}

#[test]
fn refuses_a_compressed_pgn_that_is_far_larger_than_its_file_and_discards_the_stage() {
    let directory = Directory::new("unpacked-size").unwrap();
    let destination = directory.0.join("Weekly.zobrist");
    let long_comment = |length: usize| {
        let start = "1. e4 {";
        start.to_owned() + &"a".repeat(length - start.len())
    };
    let largest = long_comment(64 << 20);
    let larger = long_comment((64 << 20) + 1);
    let zip =
        |games: &str| zip_games(CompressionMethod::Deflated, &[("Weekly.pgn", games)]).unwrap();
    let small_file = compress_to_vec(larger.as_bytes(), CompressionLevel::Fastest);
    // The same PGN is in proportion to a larger file. The decoder skips the frame at its end.
    let mut large_file = small_file.clone();
    large_file.extend(0x184D_2A50_u32.to_le_bytes());
    large_file.extend((3_u32 << 20).to_le_bytes());
    large_file.resize(large_file.len() + (3 << 20), 0);
    for (name, archive, accepted) in [
        ("Weekly.zip", zip(&largest), true),
        ("Weekly.zip", zip(&larger), false),
        ("Weekly.pgn.zst", small_file, false),
        ("Weekly.pgn.zst", large_file, true),
    ] {
        let source = directory.0.join(name);
        fs::write(&source, archive).unwrap();
        let result = import_pgn(&source, &destination, |_| Ok(()));
        if accepted {
            assert_eq!(result.unwrap().games, 1);
            fs::remove_file(&destination).unwrap();
        } else {
            assert!(matches!(result,
                Err(ImportError::Read(error)) if error.to_string().contains("Unpack it yourself")));
        }
        assert_eq!(directory.0.read_dir().unwrap().count(), 1);
        fs::remove_file(&source).unwrap();
    }
}

#[test]
fn abandoning_a_compressed_import_keeps_the_source_and_no_collection() {
    let directory = Directory::new("zip-abandon").unwrap();
    let source = directory.0.join("Weekly.zip");
    let destination = directory.0.join("Weekly.zobrist");
    let archive = zip_games(CompressionMethod::Deflated, &[("game.pgn", "1. e4 Ke7 *")]).unwrap();
    fs::write(&source, &archive).unwrap();
    let task = PendingWrite::default();
    let result = import_pgn_for_task(
        &source,
        None,
        &destination,
        &task,
        |diagnostic| {
            if diagnostic.is_some() {
                task.abandon();
            }
            Ok(())
        },
        || (),
    );
    assert!(
        matches!(result, Err(ImportError::Create(error)) if error.kind() == io::ErrorKind::Interrupted)
    );
    assert_eq!(fs::read(&source).unwrap(), archive);
    assert_eq!(directory.0.read_dir().unwrap().count(), 1);
}

#[test]
fn a_diagnostic_that_cannot_be_finished_leaves_no_database() -> io::Result<()> {
    let directory = Directory::new("diagnostic-error")?;
    let pgn = directory.0.join("input.pgn");
    let target = directory.0.join("study.zobrist");
    fs::write(&pgn, "1. e4 Ke7 *")?;
    let mut lines = Vec::new();
    let result = import_pgn(&pgn, &target, |line| {
        if let Some(line) = line {
            lines.push(line);
            Ok(())
        } else {
            Err(io::Error::other("cannot finish the report"))
        }
    });
    assert_eq!(
        lines,
        ["game 1 (? - ?): illegal move \"Ke7\" at Black's move 1, 1 move kept"]
    );
    assert!(
        matches!(result, Err(ImportError::Create(error)) if error.to_string() == "cannot finish the report")
    );
    assert!(!target.exists());
    assert_eq!(fs::read_dir(&directory.0)?.count(), 1);
    Ok(())
}

#[test]
fn the_progress_of_an_import_counts_every_game_once_all_are_read() {
    let directory = Directory::new("import-progress").unwrap();
    let source = directory.0.join("input.pgn");
    fs::write(&source, "1. e4 *\n\n1. d4 Ke7 *\n\n1. c4 *\n").unwrap();
    let task = PendingWrite::default();
    let (_, progress) = import_pgn_for_task(
        &source,
        None,
        &directory.0.join("games"),
        &task,
        |_| Ok(()),
        || task.pgn_progress(),
    )
    .unwrap();
    let problem = "game 2 (? - ?): illegal move \"Ke7\" at Black's move 1, 1 move kept";
    assert_eq!(progress, (3, 1, Some(problem.to_owned())));
}

#[test]
fn an_empty_database_appears_only_after_finish() {
    let directory = Directory::new("empty").unwrap();
    let path = directory.0.join("games");
    let writer = DatabaseWriter::create(&path).unwrap();
    assert!(!path.exists());
    drop(writer);
    assert_eq!(directory.0.read_dir().unwrap().count(), 0);
    let writer = DatabaseWriter::create(&path).unwrap();
    assert!(!path.exists());
    writer.finish().unwrap();
    assert_eq!(read(&path).unwrap(), []);
    assert_eq!(directory.0.read_dir().unwrap().count(), 1);
}

#[test]
fn abandoning_an_import_releases_its_stage_once_and_prevents_publication() -> io::Result<()> {
    let directory = Directory::new("abandon-import")?;
    let collections = directory.0.join("collections");
    fs::create_dir(&collections)?;
    let pgn = directory.0.join("game.pgn");
    fs::write(&pgn, "1. e4 *")?;
    let write = PendingWrite::default();
    let target = collections.join("study");
    let result = import_pgn_for_task(
        &pgn,
        None,
        &target,
        &write,
        |_| {
            let stage = collections.read_dir()?.next().unwrap()?.path();
            write.abandon();
            write.finish_abandoning();
            assert_eq!(collections.read_dir()?.count(), 0);
            // Someone else can use this path before the abandoned reader returns.
            fs::create_dir(&stage)?;
            fs::write(stage.join("new owner's file"), "keep")
        },
        || (),
    );
    assert!(
        matches!(result, Err(ImportError::Create(error)) if error.kind() == io::ErrorKind::Interrupted)
    );
    let stage = collections.read_dir()?.next().unwrap()?.path();
    assert_eq!(fs::read(stage.join("new owner's file"))?, b"keep");
    assert_eq!(stage.read_dir()?.count(), 1);
    assert!(!target.exists());
    Ok(())
}

#[test]
fn closing_abandons_a_completed_import_while_its_catalog_lock_is_held() -> io::Result<()> {
    let directory = Directory::new("blocked-import-catalog")?;
    let collections = directory.0.join("collections");
    fs::create_dir(&collections)?;
    let source = directory.0.join("source.pgn");
    let destination = collections.join("study");
    fs::write(&source, "1. e4 *")?;
    let lock_path = directory.0.join("databases.lock");
    let held = fs::File::create(&lock_path)?;
    held.lock()?;
    let write = PendingWrite::default();
    let (started, waiting) = std::sync::mpsc::channel();
    std::thread::scope(|scope| -> io::Result<()> {
        let importing = scope.spawn(|| {
            let result = import_pgn_for_task(
                &source,
                None,
                &destination,
                &write,
                |_| Ok(()),
                || {
                    let lock = fs::File::open(&lock_path)?;
                    started.send(()).unwrap();
                    lock.lock()?;
                    Ok::<_, io::Error>(lock)
                },
            );
            write.finish();
            result
        });
        waiting.recv().unwrap();
        let (done, stopped) = std::sync::mpsc::channel();
        let write = &write;
        scope.spawn(move || {
            write.abandon();
            write.finish_abandoning();
            done.send(()).unwrap();
        });
        let abandoned = stopped.recv_timeout(std::time::Duration::from_secs(2));
        let remaining = collections.read_dir()?.count();
        held.unlock()?;
        let result = importing.join().unwrap();
        assert_eq!(abandoned, Ok(()));
        assert_eq!(remaining, 0);
        assert!(
            matches!(result, Err(ImportError::Create(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        Ok(())
    })?;
    assert!(!destination.exists());
    Ok(())
}

#[test]
fn a_cancelled_import_keeps_the_database_published_by_a_retry_at_the_same_path() {
    let directory = Directory::new("import-retry").unwrap();
    let first = directory.0.join("first.pgn");
    let second = directory.0.join("second.pgn");
    let destination = directory.0.join("games.zobrist");
    fs::write(&first, "[White \"Ada\"]\n\n1. e4 *").unwrap();
    fs::write(&second, "[White \"Ben\"]\n\n1. d4 *").unwrap();

    let task = PendingWrite::default();
    let mut published = Vec::new();
    let result = import_pgn_for_task(
        &first,
        None,
        &destination,
        &task,
        |_| Ok(()),
        || {
            assert!(task.try_abandon());
            task.finish_abandoning();
            import_pgn(&second, &destination, |_| Ok(())).unwrap();
            published = fs::read(&destination).unwrap();
        },
    );
    task.finish();

    assert!(
        matches!(result, Err(ImportError::Create(error)) if error.kind() == io::ErrorKind::Interrupted)
    );
    assert_eq!(fs::read(&destination).unwrap(), published);
    let games = read(&destination).unwrap();
    assert_eq!(games.len(), 1);
    assert_eq!(games[0].tag("White"), Some("Ben"));
    assert_eq!(directory.0.read_dir().unwrap().count(), 3);
}

#[test]
fn another_writer_cannot_replace_a_file_even_if_it_won_the_race_to_start() {
    let directory = Directory::new("existing").unwrap();
    let path = directory.0.join("games");
    let mut first = DatabaseWriter::create(&path).unwrap();
    first
        .push(&GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown))
        .unwrap();
    store(&path, &[]).unwrap();
    assert_eq!(
        first.finish().unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(read(&path).unwrap(), []);
    assert_eq!(directory.0.read_dir().unwrap().count(), 1);
}

/// Runs the work while the system answers each of these calls with an error.
#[cfg(target_os = "linux")]
fn refusing<T: Send>(
    calls: &[(i64, i32)],
    work: impl FnOnce() -> io::Result<T> + Send,
) -> io::Result<T> {
    let calls: Vec<_> = calls
        .iter()
        .map(|&(call, error)| (call, error, Vec::new()))
        .collect();
    refusing_some(&calls, work)
}

#[cfg(target_os = "linux")]
fn refuse_on_this_thread(calls: &[(i64, i32, Vec<SeccompRule>)]) -> io::Result<()> {
    use seccompiler::{BackendError, BpfProgram, SeccompAction, SeccompFilter, apply_filter};

    for (call, error, rules) in calls {
        let filter = SeccompFilter::new(
            iter::once((*call, rules.clone())).collect(),
            SeccompAction::Allow,
            SeccompAction::Errno(error.unsigned_abs()),
            std::env::consts::ARCH
                .try_into()
                .map_err(io::Error::other)?,
        );
        let program: Result<BpfProgram, BackendError> = filter.and_then(TryInto::try_into);
        apply_filter(&program.map_err(io::Error::other)?).map_err(io::Error::other)?;
    }
    Ok(())
}

/// As for [`refusing`], but only the calls that match one of their rules, if they have any.
#[cfg(target_os = "linux")]
fn refusing_some<T: Send>(
    calls: &[(i64, i32, Vec<SeccompRule>)],
    work: impl FnOnce() -> io::Result<T> + Send,
) -> io::Result<T> {
    let refuse = || {
        refuse_on_this_thread(calls)?;
        work()
    };
    // The refusal holds for this thread and those that it starts, until they end.
    std::thread::scope(|scope| scope.spawn(refuse).join())
        .unwrap_or_else(|_| Err(io::Error::other("the work panicked")))
}

/// Android answers every hard link of an app like this.
#[cfg(target_os = "linux")]
const NO_HARD_LINKS: (i64, i32) = (libc::SYS_linkat, libc::EACCES);

/// Creates a database at each path: written, copied and from a batch. Right before the file of
/// the batch appears, `before` runs.
#[cfg(target_os = "linux")]
fn create_in_every_way(
    source: &Path,
    [written, copied, batch]: [&Path; 3],
    before: impl FnOnce() -> io::Result<()>,
) -> io::Result<[io::Result<()>; 3]> {
    let games = read(source).map_err(io::Error::other)?;
    let mut downloaded = PgnBatch::new()?;
    downloaded.push("[Site \"one\"]\n[Result \"1-0\"]\n\n1. e4 1-0\n")?;
    let site = GameKey(&[("Site", |value| Some(value.into()))]);
    Ok([
        store(written, &games),
        compose_collection(&[source.to_owned()], copied, &PendingWrite::default()).map(drop),
        downloaded
            .add_new_to_database(batch, None, site, |_| before())
            .map(drop),
    ])
}

/// As on a full disk, a faulty one or one without rights to change the folder.
#[cfg(target_os = "linux")]
#[test]
fn a_replacement_or_backup_that_the_system_refuses_leaves_the_earlier_files() {
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition};

    let directory = Directory::new("system-refuses").unwrap();
    let small = directory.0.join("small");
    let few: Vec<_> = (0..3).map(|number| small_game(number).unwrap()).collect();
    store(&small, &few).unwrap();
    let large = directory.0.join("large");
    let many = store_large(&large, 3).unwrap();
    let backup = directory.0.join("backup");
    let full_from = |byte: u64| {
        let behind = SeccompCondition::new(3, SeccompCmpArgLen::Qword, SeccompCmpOp::Ge, byte);
        let rule = SeccompRule::new(vec![behind.unwrap()]).unwrap();
        vec![(libc::SYS_pwrite64, libc::ENOSPC, vec![rule])]
    };
    let refused = |call| vec![(call, libc::EIO, Vec::new())];
    let end = |path: &Path| fs::metadata(path).unwrap().len();
    let new_file = |path: &Path| {
        let [link, name] = [libc::SYS_linkat, libc::SYS_renameat2].map(refused);
        let full = [0, 1, end(path) / 3].map(full_from);
        [
            full.to_vec(),
            vec![refused(libc::SYS_fsync), [link, name].concat()],
        ]
        .concat()
    };
    // A large collection grows in its own file.
    let grown = [0, 1].map(|more| full_from(end(&large) + more));
    let grown = [grown.to_vec(), vec![refused(libc::SYS_fdatasync)]].concat();

    for (path, games, place, refusals) in [
        (&small, &few, 1, new_file(&small)),
        (&large, &many, 9, grown),
    ] {
        let before = fs::read(path).unwrap();
        let database = id(path).unwrap();
        for calls in refusals {
            let (number, other) = (one_based(place), small_game(777).unwrap());
            let replace = || replace_database_game(path, database, number, &other, &games[place]);
            assert!(refusing_some(&calls, replace).is_err(), "{calls:?}");
            assert!(fs::read(path).unwrap() == before, "{calls:?}");
        }
        for calls in new_file(path) {
            let copy = || back_up_database(path, &backup, &PendingWrite::default());
            assert!(refusing_some(&calls, copy).is_err(), "{calls:?}");
            assert!(fs::read(path).unwrap() == before, "{calls:?}");
        }
        // Neither half a backup nor an unfinished file is left.
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 2);
    }
}

/// On Windows a file of this name keeps others away while a database is replaced, and goes in the
/// end.
#[test]
fn what_somebody_else_has_at_the_name_of_the_lock_stays_there() {
    let directory = Directory::new("name-of-the-lock").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..2).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    let lock = directory.0.join(".games.zobrist-lock");
    fs::write(&lock, "my notes").unwrap();
    // With a second name the file is replaced and not changed in place.
    fs::hard_link(&path, directory.0.join("second name")).unwrap();
    let appended = append_database_game(&path, &games[1]);
    assert_eq!(fs::read(&lock).unwrap(), b"my notes");
    if cfg!(windows) {
        let refused = appended.unwrap_err().to_string();
        assert!(refused.contains(".games.zobrist-lock"), "{refused}");
        assert_eq!(read(&path).unwrap(), games[..1]);
        fs::remove_file(&lock).unwrap();
        append_database_game(&path, &games[1]).unwrap();
    } else {
        appended.unwrap();
    }
    assert_eq!(read(&path).unwrap(), games);
}

/// The save that has the lock ends while another one looks at it. Then nothing is in the way any
/// more. On a drive without locks the lock is a folder.
#[cfg(target_os = "linux")]
#[test]
fn a_lock_that_goes_away_during_the_look_at_it_is_not_in_the_way() {
    use seccompiler::{SeccompCmpArgLen, SeccompCmpOp, SeccompCondition};

    let directory = Directory::new("lock-goes-away").unwrap();
    let path = directory.0.join("games.pgn");
    fs::create_dir(directory.0.join(".games.pgn.zobrist-lock")).unwrap();
    let save = |refused: &[_]| {
        let mut batch = PgnBatch::new().unwrap();
        batch.push("[Result \"1-0\"]\n\n1. e4 1-0\n").unwrap();
        let no_locks = (libc::SYS_flock, libc::EOPNOTSUPP, Vec::new());
        let calls = [&[no_locks], refused].concat();
        let saved = refusing_some(&calls, || batch.append_to(&path, None).map(drop));
        saved.unwrap_err().to_string()
    };
    let in_the_way = save(&[]);
    assert!(in_the_way.contains("delete it"), "{in_the_way}");
    let folder = u64::from(libc::O_DIRECTORY.unsigned_abs());
    let opens_folder = SeccompCondition::new(
        2,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::MaskedEq(folder),
        folder,
    );
    let opens_folder = SeccompRule::new(vec![opens_folder.unwrap()]).unwrap();
    // It is gone, or the next save has put a file there.
    for error in [libc::ENOENT, libc::ENOTDIR] {
        let busy = save(&[(libc::SYS_openat, error, vec![opens_folder.clone()])]);
        assert_eq!(
            busy,
            "The file changed while it was being saved. Try again."
        );
    }
    assert!(!path.try_exists().unwrap());
}

/// Most network folders answer like this.
#[cfg(target_os = "linux")]
#[test]
fn a_database_is_written_again_where_two_files_cannot_be_exchanged() {
    let directory = Directory::new("no-exchange").unwrap();
    let path = directory.0.join("games");
    let games: Vec<_> = (0..2).map(|number| small_game(number).unwrap()).collect();
    store(&path, &games[..1]).unwrap();
    // With a second name the file is replaced and not changed in place.
    fs::hard_link(&path, directory.0.join("second name")).unwrap();
    refusing(&[(libc::SYS_renameat2, libc::EINVAL)], || {
        append_database_game(&path, &games[1])
    })
    .unwrap();
    assert_eq!(read(&path).unwrap(), games);
    assert_eq!(directory.0.read_dir().unwrap().count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn a_database_is_created_where_hard_links_are_refused() {
    let directory = Directory::new("no-hard-links").unwrap();
    let source = directory.0.join("source.zobrist");
    store(&source, &[small_game(1).unwrap()]).unwrap();
    let paths = ["written", "copied", "batch"].map(|name| directory.0.join(name));

    let created = refusing(&[NO_HARD_LINKS], || {
        create_in_every_way(&source, paths.each_ref().map(PathBuf::as_path), || Ok(()))
    })
    .unwrap();
    for (path, created) in paths.iter().zip(created) {
        created.unwrap();
        assert_eq!(read(path).unwrap().len(), 1);
    }
    let copied = without_id(fs::read(&paths[1]).unwrap());
    assert_eq!(without_id(fs::read(&source).unwrap()), copied);
    assert_eq!(directory.0.read_dir().unwrap().count(), 4);
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_that_was_taken_meanwhile_is_kept_where_hard_links_are_refused() {
    let directory = Directory::new("taken-name").unwrap();
    let source = directory.0.join("source.zobrist");
    store(&source, &[]).unwrap();
    let [written, other, batch, link] =
        ["written", "other", "batch", "link"].map(|name| directory.0.join(name));
    // Only the last step notices a link that leads nowhere.
    std::os::unix::fs::symlink("nowhere", &link).unwrap();

    let refused = refusing(&[NO_HARD_LINKS], || {
        let mut late = DatabaseWriter::create(&written)?;
        late.push(&small_game(1).map_err(io::Error::other)?)?;
        store(&written, &[])?;
        let [_, copied, downloaded] =
            create_in_every_way(&source, [&other, &link, &batch], || {
                fs::write(&batch, "keep")
            })?;
        Ok([late.finish(), copied, downloaded])
    })
    .unwrap();
    for refused in refused {
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
    }
    assert_eq!(read(&written).unwrap(), []);
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("nowhere"));
    assert_eq!(fs::read(&batch).unwrap(), b"keep");
    assert_eq!(directory.0.read_dir().unwrap().count(), 5);
}

#[cfg(target_os = "linux")]
#[test]
fn one_of_several_writers_creates_a_database_where_hard_links_are_refused() {
    let directory = Directory::new("writers-at-once").unwrap();
    for round in 0..20 {
        let path = directory.0.join(round.to_string());
        let mut writers = Vec::new();
        for games in 1..=4 {
            let mut writer = DatabaseWriter::create(&path).unwrap();
            for game in 0..games {
                writer.push(&small_game(game).unwrap()).unwrap();
            }
            writers.push((games, writer));
        }
        let start = &std::sync::Barrier::new(writers.len());
        let finished = refusing(&[NO_HARD_LINKS], || {
            Ok(std::thread::scope(|scope| {
                let writers: Vec<_> = writers
                    .into_iter()
                    .map(|(games, writer)| {
                        scope.spawn(move || {
                            start.wait();
                            (games, writer.finish())
                        })
                    })
                    .collect();
                let results = writers.into_iter().map(|writer| writer.join().unwrap());
                results.collect::<Vec<_>>()
            }))
        });
        let mut created = Vec::new();
        for (games, result) in finished.unwrap() {
            match result {
                Ok(()) => created.push(games),
                Err(error) => assert_eq!(error.kind(), io::ErrorKind::AlreadyExists),
            }
        }
        assert_eq!(created, [read(&path).unwrap().len()]);
    }
    assert_eq!(directory.0.read_dir().unwrap().count(), 20);
}

#[cfg(target_os = "linux")]
#[test]
fn nothing_is_created_where_an_existing_file_could_be_replaced() {
    let directory = Directory::new("no-safe-way").unwrap();
    let path = directory.0.join("games");
    // Some shared folders know neither hard links nor a rename that keeps an existing file.
    let calls = [NO_HARD_LINKS, (libc::SYS_renameat2, libc::EINVAL)];
    let created = refusing(&calls, || store(&path, &[]));
    assert_eq!(created.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(directory.0.read_dir().unwrap().count(), 0);
}

/// Some network folders can only write, rename and remove files.
#[cfg(target_os = "linux")]
#[test]
fn a_pgn_file_is_saved_without_links_locks_and_a_rename_that_keeps_files() {
    let directory = Directory::new("plain-folder").unwrap();
    let path = directory.0.join("games.pgn");
    let calls = [
        NO_HARD_LINKS,
        (libc::SYS_renameat2, libc::EINVAL),
        (libc::SYS_flock, libc::EOPNOTSUPP),
    ];
    // The first save creates the file.
    for games in 1..=3 {
        let mut batch = PgnBatch::new().unwrap();
        batch.push("[Result \"1-0\"]\n\n1. e4 1-0\n").unwrap();
        refusing(&calls, || batch.append_to(&path, None)).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(saved.matches("1. e4").count(), games);
    }
    assert_eq!(directory.0.read_dir().unwrap().count(), 1);
}

#[test]
fn open_distinguishes_read_failure_file_type_and_format_version() {
    let directory = Directory::new("errors").unwrap();
    let path = directory.0.join("games");
    assert!(
        matches!(Database::open(&path), Err(OpenError::Read(error)) if error.kind() == std::io::ErrorKind::NotFound)
    );
    fs::write(&path, b"[Event \"Example\"]").unwrap();
    assert!(matches!(Database::open(&path), Err(OpenError::NotDatabase)));
    let mut bytes = include_bytes!("fixtures/clean.zobrist").to_vec();
    bytes[8..12].copy_from_slice(&27_u32.to_le_bytes());
    fs::write(&path, bytes).unwrap();
    assert!(matches!(
        Database::open(&path),
        Err(OpenError::Version {
            found: 27,
            expected: 6
        })
    ));
}

#[test]
fn every_single_byte_change_and_every_truncation_is_noticed() {
    let directory = Directory::new("damage").unwrap();
    let path = directory.0.join("games");
    let mut bytes = include_bytes!("fixtures/clean.zobrist").to_vec();
    let verified = || Database::open(&path).and_then(|database| database.verify());
    for offset in 0..bytes.len() {
        bytes[offset] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(verified().is_err(), "changed byte {offset}");
        assert!(read(&path).is_err(), "changed byte {offset}");
        bytes[offset] ^= 1;
        fs::write(&path, &bytes[..offset]).unwrap();
        assert!(Database::open(&path).is_err(), "cut at byte {offset}");
    }
    fs::write(&path, &bytes).unwrap();
    assert!(verified().is_ok());
}

#[test]
fn a_changed_byte_far_inside_a_large_part_is_noticed() {
    let directory = Directory::new("large-part").unwrap();
    let path = directory.0.join("games");
    let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
    builder.comment(noise(20_000_000));
    let games = [builder.finish(Outcome::Unknown)];
    store(&path, &games).unwrap();
    assert_eq!(read(&path).unwrap(), games);

    let bytes = fs::read(&path).unwrap();
    let mut file = fs::File::options().write(true).open(&path).unwrap();
    let mut write = |offset: usize, byte| {
        file.seek(io::SeekFrom::Start(offset as u64)).unwrap();
        file.write_all(&[byte]).unwrap();
    };
    for offset in [1_000, 10_000_000, bytes.len() - 100_000] {
        write(offset, bytes[offset] ^ 1);
        let mut database = Database::open(&path).unwrap();
        assert!(matches!(database.verify(), Err(OpenError::Damaged)));
        let game = database.game(NonZeroU64::MIN);
        assert!(matches!(game, Err(OpenError::Damaged)));
        write(offset, bytes[offset]);
        assert!(database.verify().is_ok());
    }
}

#[test]
fn correct_checksums_do_not_turn_an_illegal_move_into_a_game() {
    let directory = Directory::new("illegal").unwrap();
    let path = directory.0.join("games.zobrist");
    // First a move that no piece can reach. Then the sixth move, after 1. e4 e5 2. Bc4 Nc6
    // 3. Qh5: the pawn on f7 goes to f6, but the queen would give check.
    let before = ["e4", "e5", "Bc4", "Nc6", "Qh5", "g6"];
    for (place, code, searched) in [(0, 22, &[][..]), (5, 11, &before)] {
        let fixture = include_bytes!("fixtures/clean.zobrist");
        let bytes = changed(fixture, |content, parts| content[parts[1] + place] = code).unwrap();
        fs::write(&path, &bytes).unwrap();

        let mut target = GameBuilder::new(Vec::new(), ChessPosition::default());
        play(&mut target, searched).unwrap();
        let mut database = Database::open(&path).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                database.search_position(target.position(), None, NonZeroUsize::MIN),
                Err(OpenError::Damaged)
            ));
        }
        assert!(matches!(
            database.game(NonZeroU64::MIN),
            Err(OpenError::Damaged)
        ));
        let second = database.game(NonZeroU64::new(2).unwrap()).unwrap();
        assert_eq!(second.unwrap().tag("White"), Some("Gamma"));
        let mut games = database.games().unwrap();
        assert!(matches!(games.next(), Some(Err(OpenError::Damaged))));
        assert!(games.next().is_none());
    }
}

#[test]
fn keeps_start_positions_independent_of_tags_and_uses_them_to_rebuild_moves() {
    let directory = Directory::new("starts").unwrap();
    let path = directory.0.join("games");
    let positions = [
        (
            "4k3/8/8/8/3pP3/8/8/4K3 b - e3 0 47",
            CastlingRules::Standard,
            "dxe3",
        ),
        (
            "k7/8/8/8/8/8/8/5K1R w H - 16 99",
            CastlingRules::Chess960,
            "O-O",
        ),
        (
            "rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 7 6",
            CastlingRules::Chess960,
            "e4",
        ),
    ];
    let mut games = Vec::new();
    for (fen, rules, first_move) in positions {
        let start = fen
            .parse::<WrittenPosition>()
            .unwrap()
            .check(rules, &[])
            .unwrap();
        let mut game = GameBuilder::new(
            vec![
                tag("Other", "one"),
                tag("Other", "Renée"),
                tag("Result", "1-0"),
            ],
            start,
        );
        play(&mut game, &[first_move, "--"]).unwrap();
        games.push(game.finish(Outcome::Unknown));
    }
    games.push(GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown));
    store(&path, &games).unwrap();
    let actual = read(&path).unwrap();
    for (game, expected) in actual.iter().zip(&games) {
        let start = game.start_position();
        assert_eq!(start.written(), expected.start_position().written());
        assert_eq!(
            start.castling_rules(),
            expected.start_position().castling_rules()
        );
    }
    assert_eq!(actual, games);
}

#[test]
fn a_start_position_keeps_an_en_passant_square_that_no_pawn_can_reach() {
    let directory = Directory::new("unused-en-passant").unwrap();
    let source = directory.0.join("source.pgn");
    let path = directory.0.join("games");
    let fen = "rnbqkbnr/pppppppp/8/8/4P3/8/PPPP1PPP/RNBQKBNR b KQkq e3 0 1";
    let pgn = format!("[FEN \"{fen}\"]\n\n1... c5 *\n");
    fs::write(&source, &pgn).unwrap();
    import_pgn(&source, &path, |_| Ok(())).unwrap();
    let games = read(&path).unwrap();
    assert_eq!(games[0].start_position().written().to_string(), fen);
    // Without the square the tag would name another start, and the game could not be written.
    let mut written = Vec::new();
    pgn::write_game(&games[0], &mut written).unwrap();
    assert_eq!(String::from_utf8(written).unwrap(), pgn);
}

#[test]
fn restores_nested_and_sibling_variations_comments_symbols_and_damaged_games() {
    let directory = Directory::new("annotations").unwrap();
    let path = directory.0.join("games");
    let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
    builder.comment("before".to_owned());
    play(&mut builder, &["e4"]).unwrap();
    builder.annotate(AnnotationSymbol(3)).unwrap();
    builder.annotate(AnnotationSymbol(255)).unwrap();
    builder.comment("after".to_owned());
    builder.begin_variation().unwrap();
    builder.comment("variation".to_owned());
    play(&mut builder, &["d4"]).unwrap();
    builder.begin_variation().unwrap();
    play(&mut builder, &["--", "c5"]).unwrap();
    builder.end_variation();
    builder.end_variation();
    builder.begin_variation().unwrap();
    play(&mut builder, &["c4"]).unwrap();
    builder.end_variation();
    builder.comment("before the reply".to_owned());
    play(&mut builder, &["e5"]).unwrap();
    let mut empty = GameBuilder::new(Vec::new(), ChessPosition::default());
    empty.comment(" {with braces} ".to_owned());
    empty.comment(String::new());
    let mut games = vec![
        builder.finish(Outcome::Unknown),
        empty.finish(Outcome::Unknown),
    ];
    pgn::read_games(&b"1. e4 e5 2. Ke3 *"[..], |entry| {
        let Entry::Game {
            game,
            problem: Some(_),
            ..
        } = entry
        else {
            unreachable!("expected the kept part of a damaged game");
        };
        games.push(*game);
    })
    .unwrap();

    let mut kept = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut kept, &["e4", "e5"]).unwrap();
    assert_eq!(games[2], kept.finish(Outcome::Unknown));
    store(&path, &games).unwrap();
    assert_eq!(read(&path).unwrap(), games);
}

#[test]
fn stores_every_variation_at_the_depth_limit() {
    let directory = Directory::new("depth").unwrap();
    let path = directory.0.join("games");
    let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut builder, &["e4"]).unwrap();
    for _ in 0..255 {
        builder.begin_variation().unwrap();
        play(&mut builder, &["d4"]).unwrap();
    }
    let games = [builder.finish(Outcome::Unknown)];
    store(&path, &games).unwrap();
    assert_eq!(read(&path).unwrap(), games);
}

#[test]
fn pages_sorted_headers_across_the_collection_and_reports_the_full_total() {
    let directory = Directory::new("sorted-pages").unwrap();
    let path = directory.0.join("games");
    let mut writer = DatabaseWriter::create(&path).unwrap();
    for number in 1..=401 {
        let white = if number % 2 == 0 { "Zoë" } else { "Ada" };
        let game = GameBuilder::new(vec![tag("White", white)], ChessPosition::default())
            .finish(Outcome::Unknown);
        writer.push(&game).unwrap();
    }
    writer.finish().unwrap();
    let mut database = Database::open(&path).unwrap();
    let query = GameQuery {
        sort: GameColumn::White,
        descending: true,
        ..GameQuery::default()
    };
    for (page, expected) in [
        (1, (2..=200).step_by(2).collect::<Vec<_>>()),
        (2, (202..=400).step_by(2).collect()),
        (5, vec![401]),
        (6, vec![]),
    ] {
        let result = database.query(&query, NonZeroUsize::new(page)).unwrap();
        assert_eq!(result.total, 401);
        assert_eq!(
            result.rows.iter().map(|row| row.number).collect::<Vec<_>>(),
            expected
        );
    }
    let query = GameQuery {
        conditions: vec![Condition::Player(Name::Part("OË".into()))],
        ..query
    };
    let result = database.query(&query, NonZeroUsize::new(3)).unwrap();
    assert_eq!(result.total, 200);
    assert_eq!(result.rows, []);
}

#[test]
fn a_search_ignores_accents_and_takes_special_letters_as_plain_ones() {
    let directory = Directory::new("accents").unwrap();
    let path = directory.0.join("games");
    let players = [
        "Müller, Jörg",
        "Muller, Karl",
        "Mu\u{308}ller, Eva",
        "Sørensen, Bjørn",
        "Łukasz Żółć",
        "Đorđe Šarić",
        "José Peña",
        "Þór Guðmundsson",
        "Ağrı Işık",
        "İpek Şahin",
        "Nguyễn Đức",
        "Weiß, Cæsar",
        "Карпов, Андрей",
        "Παπάς",
        "مُحَمَّد",
        "דָּוִד",
    ];
    let mut writer = DatabaseWriter::create(&path).unwrap();
    for player in players {
        let tags = vec![tag("White", player), tag("Event", "Český Œuvre")];
        let game = GameBuilder::new(tags, ChessPosition::default()).finish(Outcome::Unknown);
        writer.push(&game).unwrap();
    }
    writer.finish().unwrap();
    let mut database = Database::open(&path).unwrap();
    for (find, expected) in [
        ("muller", vec![1, 2, 3]),
        ("MÜLLER", vec![1, 2, 3]),
        ("Mu\u{308}ller", vec![1, 2, 3]),
        ("sorensen, bjorn", vec![4]),
        ("lukasz zolc", vec![5]),
        ("dorde saric", vec![6]),
        ("JOSE PENA", vec![7]),
        ("thor gudmundsson", vec![8]),
        ("agri isik", vec![9]),
        ("ipek sahin", vec![10]),
        ("nguyen duc", vec![11]),
        ("weiss, caesar", vec![12]),
        ("WEIẞ", vec![12]),
        ("андреи", vec![13]),
        ("ΠΑΠΑΣ", vec![14]),
        ("محمد", vec![15]),
        ("דוד", vec![16]),
        ("mueller", vec![]),
        ("karpov", vec![]),
    ] {
        let query = GameQuery {
            conditions: vec![Condition::Player(Name::Part(find.into()))],
            ..GameQuery::default()
        };
        let list = database.query(&query, None).unwrap();
        let numbers: Vec<_> = list.rows.iter().map(|row| row.number).collect();
        assert_eq!(numbers, expected, "{find}");
        let names = NameQuery {
            kind: NameKind::Player,
            find: find.into(),
            sort: NameColumn::Name,
            descending: false,
        };
        let names = database.names(&names, NonZeroUsize::MIN, &[]).unwrap();
        let mut found: Vec<_> = names.rows.iter().map(|row| row.name.as_str()).collect();
        found.sort_by_key(|name| players.iter().position(|player| player == name));
        let numbered = players.into_iter().zip(1..);
        let expected: Vec<_> = numbered
            .filter_map(|(player, number)| expected.contains(&number).then_some(player))
            .collect();
        assert_eq!(found, expected, "{find}");
    }
    let event = GameQuery {
        conditions: vec![Condition::Event(Name::Part("cesky oeuvre".into()))],
        ..GameQuery::default()
    };
    assert_eq!(database.query(&event, None).unwrap().total, 16);
}

#[test]
fn a_player_is_found_whatever_the_order_of_the_words() {
    let directory = Directory::new("word-order").unwrap();
    let path = directory.0.join("games");
    let players = [
        "Yılmaz, Işıl",
        "Carlsen, Magnus",
        "Carlsen, Tom",
        "Smith, John",
        "Vachier-Lagrave, Maxime",
        "García Márquez, José Luis",
        "Magnus Berg",
        "Li, Li",
    ];
    let mut writer = DatabaseWriter::create(&path).unwrap();
    for player in players {
        let tags = vec![tag("White", player), tag("Event", "Tata Steel Masters")];
        let game = GameBuilder::new(tags, ChessPosition::default()).finish(Outcome::Unknown);
        writer.push(&game).unwrap();
    }
    writer.finish().unwrap();
    let mut database = Database::open(&path).unwrap();
    for (find, expected) in [
        ("yilmaz isil", vec!["Yılmaz, Işıl"]),
        ("isil yilmaz", vec!["Yılmaz, Işıl"]),
        ("Işıl,Yılmaz", vec!["Yılmaz, Işıl"]),
        ("  isil   yil ", vec!["Yılmaz, Işıl"]),
        ("magnus carlsen", vec!["Carlsen, Magnus"]),
        ("m. carlsen", vec!["Carlsen, Magnus"]),
        ("carlsen, m", vec!["Carlsen, Magnus"]),
        ("carlsen", vec!["Carlsen, Magnus", "Carlsen, Tom"]),
        ("arlsen, t", vec!["Carlsen, Tom"]),
        ("tom arlsen", vec![]),
        ("smith s", vec![]),
        ("s smith", vec![]),
        ("maxime lagrave", vec!["Vachier-Lagrave, Maxime"]),
        ("jose garcia marquez", vec!["García Márquez, José Luis"]),
        ("magnus tom", vec![]),
        ("li l", vec!["Li, Li"]),
        ("li li li", vec![]),
        ("-", vec!["Vachier-Lagrave, Maxime"]),
        (", ,", vec![]),
    ] {
        let query = GameQuery {
            conditions: vec![Condition::Player(Name::Part(find.into()))],
            ..GameQuery::default()
        };
        let list = database.query(&query, None).unwrap();
        let found: Vec<_> = list.rows.iter().map(|row| row.white.as_str()).collect();
        assert_eq!(found, expected, "{find}");
        let names = NameQuery {
            kind: NameKind::Player,
            find: find.into(),
            sort: NameColumn::Name,
            descending: false,
        };
        let names = database.names(&names, NonZeroUsize::MIN, &[]).unwrap();
        let mut found: Vec<_> = names.rows.iter().map(|row| row.name.as_str()).collect();
        found.sort_by_key(|name| players.iter().position(|player| player == name));
        assert_eq!(found, expected, "{find}");
    }
    for (find, expected) in [("steel mas", 8), ("masters steel", 0)] {
        let event = GameQuery {
            conditions: vec![Condition::Event(Name::Part(find.into()))],
            ..GameQuery::default()
        };
        assert_eq!(database.query(&event, None).unwrap().total, expected);
        let names = NameQuery {
            kind: NameKind::Event,
            find: find.into(),
            sort: NameColumn::Name,
            descending: false,
        };
        let names = database.names(&names, NonZeroUsize::MIN, &[]).unwrap();
        assert_eq!(names.total, expected.min(1), "{find}");
    }
}

#[test]
fn numbered_pages_and_extra_filters_keep_original_numbers_in_both_directions() {
    let directory = Directory::new("numbered-pages").unwrap();
    let path = directory.0.join("games");
    let mut writer = DatabaseWriter::create(&path).unwrap();
    for number in 1..=203 {
        let mut tags = vec![tag("White", &format!("Player {number}"))];
        if number % 2 == 1 {
            tags.push(tag("Event", "Club"));
        }
        let game = GameBuilder::new(tags, ChessPosition::default()).finish(Outcome::Unknown);
        writer.push(&game).unwrap();
    }
    writer.finish().unwrap();
    let mut database = Database::open(&path).unwrap();
    let first = GameQuery::default();
    let descending = GameQuery {
        descending: true,
        ..GameQuery::default()
    };
    for (query, page, expected) in [
        (&first, 3, vec![201, 202, 203]),
        (&descending, 1, (104..=203).rev().collect()),
        (&descending, 2, (4..=103).rev().collect()),
        (&descending, 3, vec![3, 2, 1]),
        (&first, 2, (101..=200).collect()),
        (&first, usize::MAX, Vec::new()),
        (&descending, usize::MAX, Vec::new()),
    ] {
        let list = database
            .clone()
            .query(query, NonZeroUsize::new(page))
            .unwrap();
        assert_eq!(list.total, 203);
        assert_eq!(
            list.rows.iter().map(|row| row.number).collect::<Vec<_>>(),
            expected
        );
        for row in list.rows {
            assert_eq!(row.white, format!("Player {}", row.number));
        }
    }
    let club = GameQuery {
        conditions: vec![Condition::Event(Name::Whole("Club".to_owned()))],
        ..descending
    };
    let filtered = database.query(&club, NonZeroUsize::new(2)).unwrap();
    assert_eq!(filtered.total, 102);
    assert_eq!(
        filtered
            .rows
            .iter()
            .map(|row| row.number)
            .collect::<Vec<_>>(),
        [3, 1]
    );
}

#[test]
fn reading_late_games_reuses_verified_starts_tags_and_annotation_boundaries() {
    let directory = Directory::new("game-offsets").unwrap();
    let path = directory.0.join("games");
    let mut setup = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut setup, &["d4", "d5"]).unwrap();
    let games = (1..=259)
        .map(|number| {
            let start = if number % 3 == 0 {
                setup.position().clone()
            } else {
                ChessPosition::default()
            };
            let mut builder = GameBuilder::new(vec![tag("Round", &number.to_string())], start);
            play(&mut builder, &["Nf3", "Nf6", "--"]).unwrap();
            if number % 5 == 0 {
                builder.comment(format!("{number} {}", "test".repeat(75)));
                builder.begin_variation().unwrap();
                play(&mut builder, &["c4"]).unwrap();
                builder.end_variation();
            }
            builder.finish(Outcome::Unknown)
        })
        .collect::<Vec<_>>();
    store(&path, &games).unwrap();
    let original = fs::read(&path).unwrap();
    let mut database = Database::open(&path).unwrap();
    let mut other = database.clone();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            for number in [255, 33, 225, 1, 257, 192, 65] {
                let game = other
                    .game(NonZeroU64::new(number).unwrap())
                    .unwrap()
                    .unwrap();
                assert_eq!(game, games[usize::try_from(number - 1).unwrap()]);
            }
        });
        assert_eq!(
            database
                .games()
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            games
        );
        reader.join().unwrap();
    });
    assert!(database.game(NonZeroU64::MAX).unwrap().is_none());
    assert_eq!(
        database
            .game(NonZeroU64::new(259).unwrap())
            .unwrap()
            .as_ref(),
        games.last()
    );
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn opening_a_game_after_position_search_uses_the_same_start_and_main_line() {
    let directory = Directory::new("position-game").unwrap();
    let path = directory.0.join("games");
    let mut setup = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut setup, &["e4", "e5"]).unwrap();
    let mut builder = GameBuilder::new(vec![tag("White", "Ada")], setup.position().clone());
    play(&mut builder, &["Nf3", "Nc6"]).unwrap();
    let expected = builder.finish(Outcome::Unknown);
    let mut games = vec![setup.finish(Outcome::Unknown); 81];
    games[80] = expected.clone();
    store(&path, &games).unwrap();
    let mut database = Database::open(&path).unwrap();
    database
        .search_position(&ChessPosition::default(), None, NonZeroUsize::MIN)
        .unwrap();
    assert_eq!(
        database.clone().game(NonZeroU64::new(81).unwrap()).unwrap(),
        Some(expected)
    );
    assert!(database.game(NonZeroU64::MAX).unwrap().is_none());
}

#[test]
fn an_illegal_move_refuses_only_its_own_game() {
    let directory = Directory::new("invalid-prefix").unwrap();
    let path = directory.0.join("games");
    let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut builder, &["e4"]).unwrap();
    let game = builder.finish(Outcome::Unknown);
    store(&path, &vec![game.clone(); 66]).unwrap();
    // White has twenty first moves, and the king reaches two rooks. No move has this number.
    let bytes = changed(&fs::read(&path).unwrap(), |content, parts| {
        content[parts[1] + 32] = 22;
    })
    .unwrap();
    fs::write(&path, bytes).unwrap();
    let mut database = Database::open(&path).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            database.clone().game(NonZeroU64::new(33).unwrap()),
            Err(OpenError::Damaged)
        ));
    }
    for number in [32, 34, 66] {
        let number = NonZeroU64::new(number).unwrap();
        assert_eq!(database.game(number).unwrap().as_ref(), Some(&game));
    }
}

#[test]
fn an_illegal_move_gets_no_index() {
    let directory = Directory::new("illegal-index").unwrap();
    let path = directory.0.join("games");
    let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
    play(&mut builder, &["e4"]).unwrap();
    let game = builder.finish(Outcome::Unknown);
    store(&path, &vec![game.clone(); 127]).unwrap();
    let bytes = changed(&fs::read(&path).unwrap(), |content, parts| {
        content[parts[1]] = 22;
    })
    .unwrap();
    fs::write(&path, &bytes).unwrap();
    assert!(Database::open(&path).unwrap().verify().is_ok());
    // The next game is the first that needs an index.
    let error = append_database_game(&path, &game).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(fs::read(&path).unwrap() == bytes);
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
}

#[test]
fn a_bad_tag_refuses_the_page_and_the_searches_that_read_it() {
    let directory = Directory::new("bad-tag").unwrap();
    let path = directory.0.join("games");
    let game = GameBuilder::new(vec![tag("White", "Ada")], ChessPosition::default())
        .finish(Outcome::Unknown);
    store(&path, &vec![game; 101]).unwrap();
    let bytes = changed(&fs::read(&path).unwrap(), |content, parts| {
        // A game ends with the index of the value of its last tag.
        content[parts[1] - 1] = 1;
    })
    .unwrap();
    fs::write(&path, bytes).unwrap();
    let mut database = Database::open(&path).unwrap();
    let second = NonZeroUsize::new(2).unwrap();
    for _ in 0..2 {
        let first = database.query(&GameQuery::default(), Some(NonZeroUsize::MIN));
        assert_eq!(first.unwrap().rows.len(), 100);
        assert!(matches!(
            database.query(&GameQuery::default(), Some(second)),
            Err(OpenError::Damaged)
        ));
        assert!(matches!(
            Database::compare_position_filtered(
                std::slice::from_ref(&database),
                &ChessPosition::default(),
                None,
                None,
                NonZeroUsize::MIN,
                Some(&(2024..=2024)),
            ),
            Err(OpenError::Damaged)
        ));
    }
}

#[test]
fn reads_the_selected_complete_game_by_its_original_number() {
    let path = Path::new("tests/fixtures/clean.zobrist");
    let mut database = Database::open(path).unwrap();
    let first = database.game(NonZeroU64::MIN).unwrap().unwrap();
    assert_eq!(first.tag("White"), Some("Alpha"));
    let mut written = Vec::new();
    pgn::write_game(&first, &mut written).unwrap();
    let text = String::from_utf8(written).unwrap();
    assert!(text.contains("{Overlooks the mate.}"));
    assert!(text.contains("(3... g6 4. Qf3)"));
    let second = database.game(NonZeroU64::new(2).unwrap()).unwrap().unwrap();
    assert_eq!(second.tag("White"), Some("Gamma"));
    assert!(
        database
            .game(NonZeroU64::new(3).unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_list_shows_the_first_kibibyte_of_a_long_tag_value() {
    let directory = Directory::new("long-field").unwrap();
    let path = directory.0.join("games.zobrist");
    let event = "\u{e9}".repeat(1000);
    let game = GameBuilder::new(vec![tag("Event", &event)], ChessPosition::default())
        .finish(Outcome::Unknown);
    store(&path, &[game]).unwrap();

    let mut database = Database::open(&path).unwrap();
    let list = database.query(&GameQuery::default(), None).unwrap();
    assert_eq!(list.rows[0].event, "\u{e9}".repeat(512));
    let stored = database.games().unwrap().next().unwrap().unwrap();
    assert_eq!(stored.tag("Event"), Some(event.as_str()));
}

#[test]
fn an_edited_game_with_more_than_fifty_thousand_plies_reads_back_whole() {
    let source = format!("{}*", "Nf3 Nf6 Ng1 Ng8 ".repeat(12_500));
    let mut editor = zobrist_core::editor::GameEditor::new(
        pgn::read_single_game(source.as_bytes()).unwrap().game,
    );
    assert!(editor.add_variation(&["e2e4".parse().unwrap()]).unwrap());
    let game = editor.into_game();
    assert_eq!(game.counts().main_line_moves, 50_000);
    assert_eq!(game.counts().variations, 1);
    let directory = Directory::new("large-analysis").unwrap();
    let file = directory.0.join("analysis.pgn");
    zobrist_store::add_pgn_game(&file, &game, None).unwrap();
    let text = fs::read(&file).unwrap();
    assert!(
        pgn::read_single_game(&text)
            .is_some_and(|read| read.game == game && read.left_out.is_empty()),
        "lost the 50,001-ply analysis"
    );
    let path = directory.0.join("analysis");
    store(&path, std::slice::from_ref(&game)).unwrap();
    assert_eq!(read(&path).unwrap(), [game]);
}

#[test]
fn an_edited_game_beyond_the_pgn_memory_limit_cannot_be_written() {
    let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
    for _ in 0..127 {
        builder.comment("x".repeat(1 << 21));
    }
    let room = zobrist_core::game::MAX_GAME_SIZE - builder.size() - size_of::<String>();
    builder.comment("x".repeat(room));
    assert_eq!(builder.size(), zobrist_core::game::MAX_GAME_SIZE);
    let mut editor = zobrist_core::editor::GameEditor::new(builder.finish(Outcome::Unknown));
    pgn::write_game(editor.game(), io::sink()).unwrap();
    editor
        .play("e2".parse().unwrap(), "e4".parse().unwrap(), None)
        .unwrap();
    let game = editor.into_game();
    assert_eq!(game.counts().comments, 128);
    let mut text = Vec::new();
    let error = pgn::write_game(&game, &mut text).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(text.len(), 0);
    assert!(pgn::write_game_partly(&game, io::sink()).is_err());
}

#[test]
fn an_edited_game_beyond_the_database_memory_limit_is_not_published() {
    let directory = Directory::new("oversize-game").unwrap();
    let path = directory.0.join("games");
    let mut tags = vec![tag("Event", "large")];
    tags.extend(vec![tag("Note", &"x".repeat(1 << 16)); 8192]);
    let game = GameBuilder::new(tags, ChessPosition::default()).finish(Outcome::Unknown);
    let error = store(&path, &[game]).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert!(!path.exists());
}

#[test]
fn a_game_that_the_pgn_reader_stopped_at_its_limit_can_be_stored() {
    let directory = Directory::new("longest-game").unwrap();
    let path = directory.0.join("games.zobrist");
    let source = format!("1. e4 e5 {}*\n", "Nf3 Nf6 Ng1 Ng8 ".repeat(750_000));
    let mut games = Vec::new();
    pgn::read_games(source.as_bytes(), |entry| {
        if let Entry::Game { game, problem, .. } = entry {
            assert_eq!(problem.unwrap().reason, pgn::Reason::GameTooLong);
            games.push(*game);
        }
    })
    .unwrap();
    store(&path, &games).unwrap();

    let mut database = Database::open(&path).unwrap();
    let stored = database.games().unwrap().next().unwrap().unwrap();
    assert_eq!(stored.counts(), games[0].counts());
}

#[test]
fn a_trailing_space_is_part_of_a_tag_value() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("trailing-space")?;
    let path = directory.0.join("games");
    let games = ["Ann", "Ann "].map(|white| {
        GameBuilder::new(vec![tag("White", white)], ChessPosition::default())
            .finish(Outcome::Unknown)
    });
    store(&path, &games)?;
    assert_eq!(read(&path)?, games);
    Ok(())
}

#[test]
fn repeated_symbols_survive_storage() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("repeated-symbols")?;
    let path = directory.0.join("games");
    let game = pgn::read_single_game(b"1. e4 $10 $10 *").unwrap().game;
    assert_eq!(
        game.steps()
            .next()
            .unwrap()
            .node()
            .annotation_symbols()
            .len(),
        2
    );
    store(&path, std::slice::from_ref(&game))?;
    assert_eq!(read(&path)?, [game]);
    Ok(())
}

#[test]
fn a_capture_promoting_to_a_rook_keeps_its_move_code() {
    // The writer and reader can both agree on a wrong order. Check the wire
    // value against version 6 even if the game itself round-trips.
    let directory = Directory::new("promotion-code").unwrap();
    let path = directory.0.join("game");
    let game = pgn::read_single_game(b"[FEN \"1r5k/P7/8/8/8/8/8/4K3 w - - 0 1\"]\n\n1. axb8=R+ *")
        .unwrap()
        .game;
    store(&path, &[game]).unwrap();
    let bytes = fs::read(path).unwrap();
    let segment = number(&bytes, 12) + 68;
    let moves = number(&bytes, segment + 16);
    // Five king moves, four promotions on a8, then knight and bishop on b8.
    assert_eq!(unpacked(&bytes, segment).unwrap()[moves], 11);
}

#[test]
fn a_backup_clears_a_removed_tag_across_block_boundaries() -> Result<(), Box<dyn Error>> {
    let directory = Directory::new("backup-across-blocks")?;
    let [path, copy] = ["games", "copy"].map(|name| directory.0.join(name));
    let games = store_large(&path, 0)?;
    assert!(fs::metadata(&path)?.len() > 10 * 1024 * 1024);
    let removed = GameBuilder::new(
        vec![tag("Site", &"Z".repeat(60_000))],
        ChessPosition::default(),
    )
    .finish(Outcome::Unknown);
    let saved = append_database_game(&path, &removed)?;
    replace_database_game(
        &path,
        saved.database,
        one_based(games.len()),
        &small_game(42)?,
        &removed,
    )?;
    back_up_database(&path, &copy, &PendingWrite::default())?;
    let bytes = fs::read(&copy)?;
    let state = number(&bytes, 12);
    let count = u32::from_le_bytes(bytes[state + 44..state + 48].try_into()?);
    assert!(count > 0);
    for i in 0..count as usize {
        let segment = state + 68 + 68 * i;
        let values: usize = (0..4)
            .map(|part| number(&bytes, segment + 16 + 8 * part))
            .sum();
        let data = unpacked(&bytes, segment)?;
        assert!(!data[values..].windows(64).any(|s| s == [b'Z'; 64]));
    }
    Ok(())
}

#[test]
fn a_backup_reports_a_block_that_ends_in_front_of_its_start_as_damage() -> Result<(), Box<dyn Error>>
{
    let directory = Directory::new("blocks-out-of-order")?;
    let [path, copy] = ["games", "copy"].map(|name| directory.0.join(name));
    let games: Vec<_> = (0..8000).map(small_game).collect::<Result<_, _>>()?;
    store(&path, &games)?;
    let bytes = fs::read(&path)?;
    let state = newest(&bytes);
    let segment = state.start + 68;
    let table = number(&bytes, segment) + number(&bytes, segment + 56);
    let length: usize = (0..5)
        .map(|part| number(&bytes, segment + 16 + 8 * part))
        .sum();
    let blocks = length.div_ceil(16 * 1024);
    assert!(blocks > 12);
    Database::open(&path)?.verify()?;
    let end =
        |block: usize| u32::from_le_bytes(array::from_fn(|byte| bytes[table + 4 * block + byte]));
    // Each block but the last in turn, which has to end where the table starts.
    for block in 1..blocks - 1 {
        let mut changed = bytes.clone();
        // One byte in front of its start, with checksums that fit.
        let ends = (end(block - 1) - 1).to_le_bytes();
        changed[table + 4 * block..][..4].copy_from_slice(&ends);
        let checksum = crc32fast::hash(&changed[table..table + 8 * blocks]).to_le_bytes();
        changed[segment + 64..segment + 68].copy_from_slice(&checksum);
        let checksum = crc32fast::hash(&changed[state.clone()]).to_le_bytes();
        changed[24..28].copy_from_slice(&checksum);
        fs::write(&path, &changed)?;
        let backup = back_up_database(&path, &copy, &PendingWrite::default());
        assert!(
            matches!(&backup, Err(error) if error.kind() == io::ErrorKind::InvalidData),
            "block {block}: {:?}",
            backup.map(|_| ())
        );
        assert!(!copy.exists(), "block {block}");
        assert!(Database::open(&path)?.verify().is_err(), "block {block}");
    }
    Ok(())
}

/// Adds a downloaded game to the database at this path, or to a new one. Refuses a call as soon as
/// only the step is left that makes the game visible. Returns also what the file held until then.
#[cfg(target_os = "linux")]
fn refusing_last_step(
    path: &Path,
    call: i64,
    error: i32,
) -> io::Result<(io::Result<AddedGames>, Vec<u8>)> {
    let database = path.try_exists()?.then(|| Database::open(path));
    let database = database.transpose().map_err(io::Error::other)?;
    let id = database.map(|database| database.id());
    let mut download = PgnBatch::new()?;
    download.push("[Site \"new\"]\n\n1. e4 1-0\n")?;
    let key = GameKey(&[("Site", |site| Some(site.into()))]);
    let mut before = Vec::new();
    let add = || {
        download.add_new_to_database(path, id, key, |_| {
            if id.is_some() {
                before = fs::read(path)?;
            }
            refuse_on_this_thread(&[(call, error, Vec::new())])
        })
    };
    // The refusal holds until this thread ends.
    let added = std::thread::scope(|scope| scope.spawn(add).join());
    let added = added.map_err(|_| io::Error::other("the download panicked"))?;
    Ok((added, before))
}

/// An empty database that has to be replaced, because it has a second name.
#[cfg(target_os = "linux")]
fn with_a_second_name(path: &Path) -> io::Result<()> {
    store(path, &[])?;
    fs::hard_link(path, path.with_extension("second"))
}

#[cfg(target_os = "linux")]
#[test]
fn replacing_a_file_reports_a_failed_directory_sync() -> io::Result<()> {
    let directory = Directory::new("directory-sync")?;
    let path = directory.0.join("games");
    with_a_second_name(&path)?;
    // All other files are flushed before the last step.
    let (added, _) = refusing_last_step(&path, libc::SYS_fsync, libc::EIO)?;
    assert_eq!(added.unwrap_err().raw_os_error(), Some(libc::EIO));
    assert_eq!(read(&path).unwrap().len(), 1);
    Ok(())
}

/// Some network folders answer like this, and the game is saved all the same.
#[cfg(target_os = "linux")]
#[test]
fn a_game_is_saved_in_a_folder_that_cannot_be_synced() -> io::Result<()> {
    let directory = Directory::new("no-directory-sync")?;
    for error in [libc::EINVAL, libc::EOPNOTSUPP] {
        let [new, replaced] = ["new", "replaced"].map(|name| {
            let name = format!("{name}-{error}");
            directory.0.join(name)
        });
        with_a_second_name(&replaced)?;
        for path in [new, replaced] {
            let (added, _) = refusing_last_step(&path, libc::SYS_fsync, error)?;
            assert_eq!(added?.added, 1);
            assert_eq!(read(&path).unwrap().len(), 1);
        }
    }
    Ok(())
}

/// An earlier save can have been stopped before the disk knew the name that it gave the file. A
/// power cut could then undo that save together with all that were reported since.
#[cfg(target_os = "linux")]
#[test]
fn games_are_added_only_once_the_name_of_the_file_is_on_the_disk() -> io::Result<()> {
    let directory = Directory::new("unsynced-name")?;
    let path = directory.0.join("games");
    let text = "[Site \"new\"]\n\n1. e4 1-0\n";
    let game = pgn::read_single_game(text.as_bytes())
        .expect("a valid game")
        .game;
    store(&path, std::slice::from_ref(&game))?;
    let before = fs::read(&path)?;
    let id = Some(Database::open(&path).map_err(io::Error::other)?.id());
    let add = || append_database_game(&path, &game).map(|_| ());
    let skip = || {
        // The game is there already, so the player may delete the download.
        let mut download = PgnBatch::new()?;
        download.push(text)?;
        let key = GameKey(&[("Site", |site| Some(site.into()))]);
        let added = download.add_new_to_database(&path, id, key, |_| Ok(()))?;
        assert_eq!((added.added, added.skipped), (0, 1));
        Ok(())
    };
    skip()?;
    let added = refusing(&[(libc::SYS_fsync, libc::EIO)], add);
    let skipped = refusing(&[(libc::SYS_fsync, libc::EIO)], skip);
    for refused in [added, skipped] {
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(libc::EIO));
    }
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}

/// The save that added them can have been stopped before the disk had them.
#[cfg(target_os = "linux")]
#[test]
fn games_that_are_there_already_are_on_the_disk_before_they_are_skipped() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let directory = Directory::new("unsynced-games")?;
    let path = directory.0.join("games");
    let text = "[Site \"new\"]\n\n1. e4 1-0\n";
    let game = pgn::read_single_game(text.as_bytes())
        .expect("a valid game")
        .game;
    store(&path, std::slice::from_ref(&game))?;
    let id = Some(Database::open(&path).map_err(io::Error::other)?.id());
    let copy = || copy_games(std::slice::from_ref(&game), &path, &PendingWrite::default());
    let skip = || {
        let mut download = PgnBatch::new()?;
        download.push(text)?;
        let key = GameKey(&[("Site", |site| Some(site.into()))]);
        // There is no new game to remember.
        download.add_new_to_database(&path, id, key, |_| Err(io::ErrorKind::Other.into()))
    };
    // Only a new file is written for these, and not the one that holds the games.
    for (name, add) in [("one", &copy as &(dyn Fn() -> _ + Sync)), ("two", &skip)] {
        fs::hard_link(&path, directory.0.join(name))?;
        let refused = refusing(&[(libc::SYS_fsync, libc::EIO)], add);
        assert_eq!(refused.unwrap_err().raw_os_error(), Some(libc::EIO));
        let added = add()?;
        assert_eq!((added.added, added.skipped), (0, 1));
        assert_eq!(read(&path).unwrap(), std::slice::from_ref(&game));
        // The new file has taken the place of the one that the disk may not have.
        assert_eq!(fs::metadata(&path)?.nlink(), 1);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn games_are_added_through_a_link() -> io::Result<()> {
    let directory = Directory::new("linked-database")?;
    let folder = directory.0.join("elsewhere");
    fs::create_dir(&folder)?;
    let [path, link] = [folder.join("games"), directory.0.join("link")];
    store(&path, &[])?;
    std::os::unix::fs::symlink(&path, &link)?;
    for (count, moves) in ["1. e4 *\n", "1. d4 *\n"].into_iter().enumerate() {
        let game = pgn::read_single_game(moves.as_bytes())
            .expect("a valid game")
            .game;
        assert_eq!(
            copy_games(&[game], &link, &PendingWrite::default())?.added,
            1
        );
        assert_eq!(read(&path).unwrap().len(), count + 1);
        assert!(link.is_symlink());
        // The next game needs a new file.
        fs::hard_link(&path, folder.join(count.to_string()))?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_pgn_file_that_has_the_same_bytes_is_saved_again() -> io::Result<()> {
    let directory = Directory::new("same-pgn")?;
    let path = directory.0.join("games.pgn");
    let root = directory.0.join("states");
    fs::create_dir(&root)?;
    fs::write(&path, "1. d4 *\n")?;
    let game = pgn::read_single_game(b"1. e4 *\n")
        .expect("a valid game")
        .game;
    let history = || PgnHistory {
        root: &root,
        captured_at: 1_767_346_200,
    };
    let replace = || replace_pgn_game(&path, NonZeroU64::MIN, &game, None, Some(history()));
    let restore = || {
        let stamp = prepare_pgn_restore(&path, &root, 1)?;
        restore_pgn_state(&path, history(), 1, &stamp)
    };
    let fails = [(libc::SYS_fsync, libc::EIO)];
    replace()?;
    let states = pgn_states(&path, &root)?.len();
    assert!(refusing(&fails, replace).is_err());
    assert_eq!(replace()?, None);
    assert_eq!(pgn_states(&path, &root)?.len(), states);
    restore()?;
    let states = pgn_states(&path, &root)?.len();
    assert!(refusing(&fails, restore).is_err());
    restore()?;
    assert_eq!(pgn_states(&path, &root)?.len(), states);
    assert_eq!(fs::read(&path)?, b"1. d4 *\n");
    Ok(())
}

#[cfg(unix)]
#[test]
fn games_are_added_in_a_folder_that_cannot_be_opened() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = Directory::new("closed-folder")?;
    let path = directory.0.join("games");
    let game = pgn::read_single_game(b"1. e4 1-0\n")
        .expect("a valid game")
        .game;
    store(&path, std::slice::from_ref(&game))?;
    fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o111))?;
    let added = append_database_game(&path, &game);
    fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o755))?;
    assert!(added?.sync_error.is_none());
    assert_eq!(read(&path).unwrap().len(), 2);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn a_header_write_error_must_not_truncate_the_just_written_state() -> io::Result<()> {
    let directory = Directory::new("uncertain-header")?;
    let path = directory.0.join("games");
    store(&path, &[])?;
    let first = fs::metadata(&path)?.len();
    let (added, prepared) = refusing_last_step(&path, libc::SYS_pwrite64, libc::EIO)?;
    assert_eq!(added.unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(prepared.len() as u64 > first);
    // The system can report an error even if the new header reached the
    // disk. Either possible header needs all the data it might name.
    assert_eq!(fs::read(path)?, prepared);
    Ok(())
}
