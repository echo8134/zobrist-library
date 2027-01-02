//! Editing games through the public PGN file API.

use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::{env, fs, io, process};

use zobrist_core::game::{Game, GameBuilder, Outcome, Tag};
use zobrist_core::pgn::{self, Entry};
use zobrist_core::rules::ChessPosition;
use zobrist_store::{
    Database, GameKey, PendingWrite, PgnBatch, PgnGameRow, PgnHistory, PgnState, PgnStateDetails,
    add_pgn_game, add_pgn_games, delete_pgn_game, list_pgn_games, pgn_states, prepare_pgn_restore,
    problem_line, read_listed_pgn_games, read_pgn_game, replace_pgn_game, restore_pgn_state,
};

const OLD_GAME: &[u8] = b"[White \"Old\"]\n\n1. e4 e5 1-0";
const NEW_GAME: &[u8] = b"[White \"New\"]\n\n1. d4 d5 *";
/// The reader keeps the tags, and reports that it cannot read the start position.
const ONLY_TAGS: &[u8] = b"[White \"Ada\"]\n[FEN \"nowhere\"]\n\n*";

fn target(test: &str) -> PathBuf {
    env::temp_dir().join(format!("zobrist-store-pgn-{test}-{}.pgn", process::id()))
}

fn game(text: &[u8]) -> io::Result<Game> {
    let mut games = Vec::new();
    pgn::read_games(text, |entry| {
        if let Entry::Game { game, .. } = entry {
            games.push(*game);
        }
    })?;
    games.pop().ok_or_else(|| io::Error::other("no game"))
}

fn number(number: u64) -> io::Result<NonZeroU64> {
    NonZeroU64::new(number).ok_or_else(|| io::Error::other("game numbers start at 1"))
}

#[test]
fn a_batch_keeps_an_unfinished_game_and_its_repertoire_variation() -> io::Result<()> {
    let path = target("broadcast-batch").with_extension("zobrist");
    let source = game(b"[GameURL \"round/game-board-1\"]\n\n1. e4 c5 (1... e5 2. Nf3) *")?;
    let mut batch = PgnBatch::new()?;
    batch.push_game(&source)?;
    let report = batch.add_new_to_database(
        &path,
        None,
        GameKey(&[("GameURL", |address| Some(address.into()))]),
        |_| Ok(()),
    )?;
    assert_eq!((report.added, report.skipped, report.left_out), (1, 0, 0));
    let database = Database::open(&path).map_err(io::Error::other)?;
    let line = game(b"1. e4 e5 2. Nf3 Nc6 *")?;
    let positions: Vec<_> = line.steps().map(|step| step.position_after()).collect();
    for _ in 0..2 {
        let known = database
            .repertoire_lines(&positions)
            .map_err(io::Error::other)?;
        assert_eq!(known.len(), 2);
        assert_eq!(known[&positions[0]].len(), 2);
        assert_eq!(known[&positions[1]].len(), 1);
    }
    drop(database);
    fs::remove_file(path)
}

#[test]
fn batch_preserves_a_variant_and_appends_after_a_save_during_staging() -> io::Result<()> {
    let root = target("batch-save");
    fs::create_dir(&root)?;
    let path = root.join("Study.pgn");
    let original = "[Event \"Original\"]\n\n1. c4 {Keep my note} *";
    let saved = "[Event \"Local save\"]\n\n1. d4 *";
    let variant = "[Event \"Drops\"]\r\n[Variant \"Crazyhouse\"]\r\n[Result \"1-0\"]\r\n\r\n1. N@e4 { [%clk 0:03:05] } 1-0\r\n";
    fs::write(&path, original)?;
    let mut batch = PgnBatch::new()?;
    batch.push(variant)?;
    add_pgn_game(&path, &game(saved.as_bytes())?, None)?;
    batch.push(variant)?;
    assert_eq!(batch.append_to(&path, Some(history(&root)))?, (2, None));
    assert_eq!(
        fs::read_to_string(&path)?,
        format!("{original}\n\n{saved}\n\n{variant}\n{variant}")
    );
    let stamp = prepare_pgn_restore(&path, &root, 1)?;
    restore_pgn_state(&path, history(&root), 1, &stamp)?;
    assert_eq!(
        fs::read_to_string(&path)?,
        format!("{original}\n\n{saved}\n")
    );
    fs::remove_dir_all(root)
}

#[test]
fn an_abandoned_batch_cannot_append_or_record_history_after_its_input_resumes() -> io::Result<()> {
    let root = target("abandoned-batch");
    fs::create_dir(&root)?;
    let path = root.join("games.pgn");
    fs::write(&path, OLD_GAME)?;
    let write = std::sync::Arc::new(PendingWrite::default());
    let mut batch = PgnBatch::for_task(&write)?;
    batch.push("1. d4 1-0")?;
    write.abandon();
    write.finish_abandoning();
    assert_eq!(
        batch
            .append_to(&path, Some(history(&root)))
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
    assert_eq!(fs::read(&path)?, OLD_GAME);
    assert_eq!(root.read_dir()?.count(), 1);
    fs::remove_dir_all(root)
}

#[test]
fn a_nonempty_batch_creates_its_destination() -> io::Result<()> {
    let path = target("new-batch");
    let mut batch = PgnBatch::new()?;
    batch.push("1. d4 d5 1/2-1/2")?;
    assert_eq!(batch.append_to(&path, None)?, (1, None));
    assert_eq!(fs::read_to_string(&path)?, "1. d4 d5 1/2-1/2\n");
    fs::remove_file(path)
}

#[test]
fn empty_or_failed_batches_never_publish() -> io::Result<()> {
    let path = target("empty-batch");
    assert_eq!(PgnBatch::new()?.append_to(&path, None)?, (0, None));
    assert!(!path.exists());
    for bad in [
        "",
        "[Result \"*\"]\n\n1. e4 *",
        "[Event \"Cut\"]\n\n1. e4",
        "1. e4 { the result is 1-0",
        "1. e4 *\n\n1. c4 1-0",
        "[Result \"0-1\"]\n\n1. e4 1-0",
    ] {
        let mut batch = PgnBatch::new()?;
        batch.push("1. e4 e5 1-0")?;
        assert_eq!(
            batch.push(bad).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(batch.append_to(&path, None).is_err());
        assert!(!path.exists());
    }
    Ok(())
}

#[test]
fn batch_refuses_destinations_that_absorb_the_first_record() -> io::Result<()> {
    let path = target("batch-open");
    for old in ["1. d4 {unfinished", "1. d4 *\n\n[Black \"Cut"] {
        fs::write(&path, old)?;
        let mut batch = PgnBatch::new()?;
        batch.push("[Event \"First\"]\n\n1. e4 1-0")?;
        batch.push("[Event \"Second\"]\n\n1. d4 0-1")?;
        assert_eq!(
            batch.append_to(&path, None).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(fs::read_to_string(&path)?, old);
    }
    fs::remove_file(path)
}

#[test]
fn copies_the_old_bytes_and_supplies_only_missing_line_breaks() -> io::Result<()> {
    let path = target("separator");
    let game = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
    let cases: &[(Option<&[u8]>, &[u8])] = &[
        (None, b"*\n\n*\n"),
        (Some(b""), b"*\n\n*\n"),
        (Some(b"\xff"), b"\xff\n\n*\n\n*\n"),
        (Some(b"old\n"), b"old\n\n*\n\n*\n"),
        (Some(b"old\n\n"), b"old\n\n*\n\n*\n"),
        (Some(b"old\n\n\n"), b"old\n\n\n*\n\n*\n"),
        (Some(b"old\r\n\r\n"), b"old\r\n\r\n*\n\n*\n"),
    ];
    for &(old, expected) in cases {
        if let Some(bytes) = old {
            fs::write(&path, bytes)?;
        }
        let count = add_pgn_games(&path, None, |add| {
            add(&game)?;
            add(&game)
        })?;
        assert_eq!(count, (2, None));
        assert_eq!(fs::read(&path)?, expected);
        fs::remove_file(&path)?;
    }
    Ok(())
}

#[test]
fn a_game_that_cannot_be_written_leaves_the_target_intact() -> io::Result<()> {
    let path = target("failed-write");
    fs::write(&path, b"1. e4 *")?;
    let game = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
    let invalid = GameBuilder::new(
        vec![Tag {
            name: "Event".to_owned(),
            value: "two\nlines\u{feff}[more".to_owned(),
        }],
        ChessPosition::default(),
    )
    .finish(Outcome::Unknown);
    let error = add_pgn_games(&path, None, |add| {
        add(&game)?;
        add(&invalid)
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&path)?, b"1. e4 *");
    let result = add_pgn_games::<io::Error>(&path, None, |add| {
        assert!(add(&invalid).is_err());
        Ok(())
    });
    assert!(result.is_err());
    assert_eq!(fs::read(&path)?, b"1. e4 *");
    fs::remove_file(path)
}

#[test]
fn a_change_by_another_program_during_an_append_stays_in_the_file() -> io::Result<()> {
    let root = target("change-during-append");
    fs::create_dir(&root)?;
    let path = root.join("Club.pgn");
    let changed = b"1. c4 {From another program} *\n";
    for history in [None, Some(history(&root))] {
        fs::write(&path, OLD_GAME)?;
        let error = add_pgn_games(&path, history, |append| {
            append(&game(NEW_GAME)?)?;
            fs::write(&path, changed)
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "The file changed while it was being saved. Try again."
        );
        assert_eq!(fs::read(&path)?, changed);
        assert_eq!(pgn_states(&path, &root)?, []);

        let (added, warning) = add_pgn_games(&path, history, |append| append(&game(NEW_GAME)?))?;
        assert_eq!((added, warning), (1, None));
        assert_eq!(
            fs::read(&path)?,
            [&changed[..], b"\n", NEW_GAME, b"\n"].concat()
        );
    }
    fs::remove_dir_all(root)
}

#[test]
fn a_file_created_or_deleted_during_an_append_stays_so() -> io::Result<()> {
    let root = target("creation-during-append");
    fs::create_dir(&root)?;
    let path = root.join("Club.pgn");
    for history in [None, Some(history(&root))] {
        add_pgn_games(&path, history, |append| {
            append(&game(NEW_GAME)?)?;
            fs::write(&path, OLD_GAME)
        })
        .unwrap_err();
        assert_eq!(fs::read(&path)?, OLD_GAME);
        add_pgn_games(&path, history, |append| {
            append(&game(NEW_GAME)?)?;
            fs::remove_file(&path)
        })
        .unwrap_err();
        assert!(!path.try_exists()?);
    }
    fs::remove_dir_all(root)
}

#[cfg(unix)]
#[test]
fn adding_through_a_symbolic_link_preserves_it_and_updates_its_destination() -> io::Result<()> {
    let directory = target("symbolic-link");
    let archive = directory.join("archive");
    fs::create_dir(&directory)?;
    fs::create_dir(&archive)?;
    let destination = archive.join("mine.pgn");
    let link = directory.join("favorite.pgn");
    let relative = std::path::Path::new("archive/mine.pgn");
    std::os::unix::fs::symlink(relative, &link)?;
    let game = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);

    fs::write(&destination, "1. e4 *")?;
    add_pgn_games(&link, None, |add| add(&game))?;
    assert_eq!(fs::read_to_string(&destination)?, "1. e4 *\n\n*\n");
    assert_eq!(fs::read_link(&link)?, relative);

    fs::remove_file(&destination)?;
    add_pgn_games(&link, None, |add| add(&game))?;
    assert_eq!(fs::read_to_string(&destination)?, "*\n");
    assert_eq!(fs::read_link(&link)?, relative);
    fs::remove_dir_all(directory)
}

#[test]
fn only_a_tag_line_break_can_change_on_append_and_replacement() -> io::Result<()> {
    let path = target("line-break");
    let with_tag = |value: &str, white: &str| {
        let tags = [("Event", value), ("White", white)].map(|(name, value)| Tag {
            name: name.to_owned(),
            value: value.to_owned(),
        });
        let mut builder = GameBuilder::new(tags.to_vec(), ChessPosition::default());
        builder.play("d4".parse().unwrap()).unwrap();
        builder.finish(Outcome::Draw)
    };
    let stored = with_tag("two\nlines", "A");
    let expected = with_tag("two lines", "A");
    fs::write(&path, OLD_GAME)?;
    assert_eq!(add_pgn_game(&path, &stored, None)?.0, number(2)?);
    assert_eq!(add_pgn_games(&path, None, |add| add(&stored))?.0, 1);
    replace_pgn_game(&path, number(1)?, &stored, Some(&game(OLD_GAME)?), None)?;
    for row in 1..=3 {
        assert_eq!(
            read_pgn_game(&path, number(row)?)?.as_ref(),
            Some(&expected)
        );
    }

    // The caller remembers the game it supplied, including the line break.
    let mut held = stored.clone();
    for white in ["B", "C"] {
        let edited = with_tag("two\nlines", white);
        replace_pgn_game(&path, number(2)?, &edited, Some(&held), None)?;
        assert_eq!(
            read_pgn_game(&path, number(2)?)?,
            Some(with_tag("two lines", white))
        );
        held = edited;
    }

    // The same result and Event cannot hide another change to White.
    let before = fs::read(&path)?;
    let error =
        replace_pgn_game(&path, number(2)?, &game(NEW_GAME)?, Some(&stored), None).unwrap_err();
    assert_eq!(
        zobrist_store::PgnWriteConflict::from_io_error(&error),
        Some(zobrist_store::PgnWriteConflict::GameChanged)
    );
    assert_eq!(fs::read(&path)?, before);

    let open = b"1. d4 *\n\n[Black \"Cut";
    fs::write(&path, open)?;
    assert_eq!(
        add_pgn_game(&path, &stored, None).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(fs::read(&path)?, open);
    fs::remove_file(path)
}

#[test]
fn adds_one_game_as_the_last_game_and_gives_its_number() -> io::Result<()> {
    let path = target("add-one");
    let new = game(NEW_GAME)?;
    assert_eq!(add_pgn_game(&path, &new, None)?, (number(1)?, None));
    assert_eq!(fs::read(&path)?, [NEW_GAME, b"\n"].concat());

    fs::write(&path, [OLD_GAME, b"\n\n", OLD_GAME].concat())?;
    assert_eq!(add_pgn_game(&path, &new, None)?, (number(3)?, None));
    assert_eq!(
        fs::read(&path)?,
        [OLD_GAME, b"\n\n", OLD_GAME, b"\n\n", NEW_GAME, b"\n"].concat()
    );
    fs::remove_file(path)
}

#[test]
fn an_append_keeps_old_tag_fragments_out_of_the_game() -> io::Result<()> {
    let path = target("old-tag-fragments");
    let new = game(b"[White \"Ada\"]\n\n1. e4 *")?;
    fs::write(&path, "[bad")?;
    let (row, _) = add_pgn_game(&path, &new, None)?;
    assert_eq!(row, number(1)?);
    let held = read_pgn_game(&path, row)?;
    assert_eq!(held.as_ref(), Some(&new));
    let added = fs::read(&path)?;
    replace_pgn_game(&path, row, &game(NEW_GAME)?, held.as_ref(), None)?;
    assert_eq!(
        fs::read(&path)?,
        [b"[bad\n\n".as_slice(), NEW_GAME, b"\n"].concat()
    );
    replace_pgn_game(&path, row, &new, None, None)?;
    assert_eq!(fs::read(&path)?, added);

    for old in ["[]", "[Round 3]"] {
        fs::write(&path, old)?;
        let error = add_pgn_game(&path, &new, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(&path)?, old);
    }
    fs::remove_file(path)
}

#[test]
fn appends_a_batch_with_a_tag_fragment_before_the_first_game() -> io::Result<()> {
    let path = target("batch-tag-fragment");
    let first = "[White \"A\"]\n[Result \"1-0\"]\n\n1. e4 1-0\n";
    let next = "1. d4 {keep} 0-1\n";
    for fragment in ["[\n", "[Event\r\n\r\n"] {
        fs::write(&path, "")?;
        let mut batch = PgnBatch::new()?;
        batch.push(&format!("{fragment}{first}"))?;
        batch.push(next)?;
        assert_eq!(batch.append_to(&path, None)?, (2, None));
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("{fragment}{first}\n{next}")
        );
        assert_eq!(
            read_pgn_game(&path, number(1)?)?,
            Some(game(first.as_bytes())?)
        );
        assert_eq!(
            read_pgn_game(&path, number(2)?)?,
            Some(game(next.as_bytes())?)
        );
    }
    fs::remove_file(path)
}

#[test]
fn saves_again_after_a_cut_off_tag_name() -> io::Result<()> {
    let path = target("cut-off-tag-name");
    let new = game(NEW_GAME)?;
    let edited = game(OLD_GAME)?;
    let tag = b"[Event ";
    let mut saved = 0;
    for length in 1..=tag.len() {
        for end in [b"".as_slice(), b"\n", b"\r\n"] {
            let old = [OLD_GAME, b" {keep}\n\n", &tag[..length], end].concat();
            fs::write(&path, &old)?;
            let (row, _) = add_pgn_game(&path, &new, None)?;
            assert_eq!(row, number(2)?);
            let held = read_pgn_game(&path, row)?;
            assert_eq!(held.as_ref(), Some(&new));
            replace_pgn_game(&path, row, &edited, held.as_ref(), None)?;
            let separator: &[u8] = if end.is_empty() { b"\n\n" } else { b"\n" };
            assert_eq!(
                fs::read(&path)?,
                [old.as_slice(), separator, OLD_GAME, b"\n"].concat()
            );
            saved += 1;
        }
    }
    assert_eq!(saved, 21);
    fs::remove_file(path)
}

#[test]
fn refuses_to_append_when_a_cut_off_tag_hides_the_boundary() -> io::Result<()> {
    let path = target("cut-off-tag-value");
    // Repeating the tag name can give the new game its own number but no range.
    let new = game(b"[Event \"Next\"]\n\n*")?;
    let tag = b"[Event \"Cup\"]";
    let mut refused = 0;
    let prefixes = (b"[Event \"".len()..=tag.len()).map(|length| &tag[..length]);
    // A closing bracket without quotes gives the game a range that starts too early.
    for tail in prefixes.chain([b"[Event Cup]".as_slice()]) {
        for end in [b"".as_slice(), b"\n", b"\r\n"] {
            let old = [OLD_GAME, b"\n\n", tail, end].concat();
            fs::write(&path, &old)?;
            let error = add_pgn_game(&path, &new, None).unwrap_err();
            assert!(error.to_string().contains("end of the file"));
            assert_eq!(fs::read(&path)?, old);
            let error = add_pgn_games(&path, None, |add| add(&new)).unwrap_err();
            assert!(error.to_string().contains("end of the file"));
            assert_eq!(fs::read(&path)?, old);
            refused += 1;
        }
    }
    assert_eq!(refused, 21);
    fs::remove_file(path)
}

#[test]
fn a_game_added_after_a_lone_bracket_can_be_saved_again() -> io::Result<()> {
    let path = target("lone-bracket");
    let new = game(b"[White \"New\"]\n\n*")?;
    let edited = b"[White \"New\"]\n[Black \"Edited\"]\n\n1. d4 *";
    let cases: &[(&[u8], &[u8])] = &[
        (b"", b""),
        (b"[\n", b"\n"),
        (b"[", b"\n\n"),
        (b"[ \t\r\n\r\n", b""),
    ];
    for &(tail, separator) in cases {
        let old = [OLD_GAME, b" {keep this comment}\n\n", tail].concat();
        fs::write(&path, &old)?;
        let (row, _) = add_pgn_game(&path, &new, None)?;
        assert_eq!(row, number(2)?);
        let held = read_pgn_game(&path, row)?;
        assert_eq!(held.as_ref(), Some(&new));
        let added = fs::read(&path)?;
        replace_pgn_game(&path, row, &game(edited)?, held.as_ref(), None)?;
        assert_eq!(
            fs::read(&path)?,
            [old.as_slice(), separator, edited, b"\n"].concat()
        );
        replace_pgn_game(&path, row, &new, None, None)?;
        assert_eq!(fs::read(&path)?, added);
    }
    fs::remove_file(path)
}

#[test]
fn saves_a_game_with_only_tags_and_an_unreadable_start_position() -> io::Result<()> {
    let path = target("only-tags");
    let new = game(ONLY_TAGS)?;
    assert_eq!(add_pgn_game(&path, &new, None)?, (number(1)?, None));
    assert_eq!(add_pgn_game(&path, &new, None)?, (number(2)?, None));
    let once = [ONLY_TAGS, b"\n"].concat();
    assert_eq!(fs::read(&path)?, [&once[..], b"\n", &once].concat());

    fs::write(&path, [OLD_GAME, b"\n\n", OLD_GAME, b"\n"].concat())?;
    replace_pgn_game(&path, number(1)?, &new, None, None)?;
    assert_eq!(
        fs::read(&path)?,
        [ONLY_TAGS, b"\n\n", OLD_GAME, b"\n"].concat()
    );
    assert_eq!(read_pgn_game(&path, number(1)?)?, Some(new));
    fs::remove_file(path)
}

#[test]
fn refuses_to_save_over_a_game_whose_unreadable_start_position_can_hide_text() -> io::Result<()> {
    let path = target("hidden-text");
    let held = game(ONLY_TAGS)?;
    for text in ["*", "1. e4 e5 *", "1. e4", "stray text *", "{cut off"] {
        let old = format!("[White \"Ada\"]\n[FEN \"nowhere\"]\n\n{text}");
        fs::write(&path, &old)?;
        assert_eq!(read_pgn_game(&path, number(1)?)?.as_ref(), Some(&held));
        for new in [NEW_GAME, ONLY_TAGS] {
            let error = replace_pgn_game(&path, number(1)?, &game(new)?, Some(&held), None);
            assert_eq!(
                error.unwrap_err().to_string(),
                "Only a part of this game could be read. Save it as a new game. \
                 Problem: FEN tag is not a legal position."
            );
            assert_eq!(fs::read_to_string(&path)?, old);
        }
    }
    fs::remove_file(path)
}

#[test]
fn refuses_to_add_a_game_that_the_end_of_the_file_would_take_in() -> io::Result<()> {
    let path = target("add-one-open");
    let open_ends: [&[u8]; 5] = [
        b"1. d4 {unfinished",
        b"1. d4 *\n\n[Black \"Cut",
        // The reader gives the same game for these as for the new one, and reports another problem
        // first or the same one.
        b"[White \"New\"]\n\n1. d4 d5 2. Ke5 {unfinished",
        b"[White \"Ada\"]\n[FEN \"nowhere\"]\n\n{unfinished",
        b"[White \"Ada\"]\n[FEN \"nowhere\"]\n\n1. e4 stray {unfinished",
    ];
    for old in open_ends {
        for new in [NEW_GAME, ONLY_TAGS] {
            fs::write(&path, old)?;
            let error = add_pgn_game(&path, &game(new)?, None).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(
                error.to_string(),
                "The new game cannot be kept separate. Check the end of the file for unfinished tags or comments."
            );
            assert_eq!(fs::read(&path)?, old);
        }
    }
    fs::remove_file(path)
}

#[test]
fn reads_listed_games_in_the_order_asked_for_until_the_file_changes() -> io::Result<()> {
    let path = target("read-listed");
    let third = b"1. c4 *";
    fs::write(
        &path,
        [OLD_GAME, b"\n\n", NEW_GAME, b"\n\n", third, b"\n"].concat(),
    )?;
    let (_, _, version) = list_pgn_games(&path)?;
    assert_eq!(
        read_listed_pgn_games(&path, &version, &[number(3)?, number(1)?, number(4)?])?,
        [Some(game(third)?), Some(game(OLD_GAME)?), None]
    );
    fs::write(&path, [NEW_GAME, b"\n\n", OLD_GAME, b"\n"].concat())?;
    let error = read_listed_pgn_games(&path, &version, &[number(1)?]).unwrap_err();
    assert_eq!(
        error.to_string(),
        "This file changed since the list was read. Reopen the file and choose the game again."
    );
    fs::remove_file(path)
}

#[test]
fn reads_one_game_by_its_number_and_none_behind_the_last_game() -> io::Result<()> {
    let path = target("read-one");
    fs::write(
        &path,
        [OLD_GAME, b"\n\n", NEW_GAME, b"\n\n1. e4 e5 2. Ke3 *\n"].concat(),
    )?;
    assert_eq!(read_pgn_game(&path, number(1)?)?, Some(game(OLD_GAME)?));
    assert_eq!(read_pgn_game(&path, number(2)?)?, Some(game(NEW_GAME)?));
    assert_eq!(
        read_pgn_game(&path, number(3)?)?,
        Some(game(b"1. e4 e5 *")?)
    );
    assert_eq!(read_pgn_game(&path, number(4)?)?, None);
    fs::remove_file(&path)?;
    let error = read_pgn_game(&path, number(1)?).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    Ok(())
}

#[test]
fn a_row_holds_the_number_and_each_tag_in_one_field() {
    let tags = [
        ("White", "First\tLast"),
        ("Event", "two\\\nlines"),
        ("Result", "1-0"),
        ("ECO", "D00"),
        ("WhiteElo", "2120"),
    ];
    let tags = tags.map(|(name, value)| Tag {
        name: name.to_owned(),
        value: value.to_owned(),
    });
    let game = GameBuilder::new(tags.to_vec(), ChessPosition::default()).finish(Outcome::Draw);
    assert_eq!(
        PgnGameRow::new(7, &game),
        PgnGameRow {
            number: 7,
            white: "First Last".to_owned(),
            black: "?".to_owned(),
            result: "1/2-1/2".to_owned(),
            date: "?".to_owned(),
            event: "two\\ lines".to_owned(),
            eco: Some("D00".to_owned()),
            white_elo: Some("2120".to_owned()),
            black_elo: None,
        }
    );
}

#[test]
fn replaces_one_game_and_keeps_every_byte_around_it() -> io::Result<()> {
    let path = target("replace");
    let new = game(NEW_GAME)?;
    let cases: &[(&[u8], u64, &[u8])] = &[
        (b"", 1, b""),
        (
            b"[White \"A\"]\n\n1. c4 *\n\n",
            2,
            b"\n\n[White \"B\"]\n\n1. Nf3 *\n",
        ),
        (b"1. c4 *\n\n\n\n", 2, b"\n\n\n\n\n1. Nf3 *\n\n\n"),
        (
            b"[White \"A\"]\n\n1. c4 *  \n\n",
            2,
            b"  \n \n[White \"B\"]\n\n1. Nf3 *  \n",
        ),
        (
            b"\xEF\xBB\xBF",
            1,
            b"\n\n\xEF\xBB\xBF[White \"B\"]\n\n1. Nf3 *\n",
        ),
        (
            b"\xEF\xBB\xBF[White \"A\"]\n\n1. c4 *\xEF\xBB\xBF",
            2,
            b"\xEF\xBB\xBF[White \"B\"]\n\n1. Nf3 *",
        ),
        (
            b"[White \"A\"]\r\n\r\n1. c4 *\r\n\r\n",
            2,
            b"\r\n\r\n[White \"B\"]\r\n\r\n1. Nf3 *\r\n",
        ),
        (
            b"[White \"A\"]\n\n1. c4 *\n\nnot a game\n\n",
            2,
            b"\n\nnot a game either\n\n[White \"B\"]\n\n1. Nf3 *\n",
        ),
    ];
    for &(before, game_number, after) in cases {
        fs::write(&path, [before, OLD_GAME, after].concat())?;
        replace_pgn_game(&path, number(game_number)?, &new, None, None)?;
        assert_eq!(fs::read(&path)?, [before, NEW_GAME, after].concat());
    }
    fs::remove_file(path)
}

#[test]
fn refuses_a_number_that_the_target_does_not_have() -> io::Result<()> {
    let path = target("no-such-game");
    let old = [OLD_GAME, b"\n\n", OLD_GAME, b"\n"].concat();
    fs::write(&path, &old)?;
    let error = replace_pgn_game(&path, number(3)?, &game(NEW_GAME)?, None, None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(error.to_string(), "there is no game 3, the file holds 2");
    assert_eq!(fs::read(&path)?, old);
    fs::remove_file(path)
}

#[test]
fn a_new_game_that_cannot_be_written_leaves_the_target_as_it_was() -> io::Result<()> {
    let path = target("replace-failed-write");
    fs::write(&path, OLD_GAME)?;
    let invalid = GameBuilder::new(
        vec![Tag {
            name: "Event".to_owned(),
            value: "two\nlines\u{feff}[more".to_owned(),
        }],
        ChessPosition::default(),
    )
    .finish(Outcome::Unknown);
    let error = replace_pgn_game(&path, number(1)?, &invalid, None, None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(&path)?, OLD_GAME);
    fs::remove_file(path)
}

#[test]
fn refuses_a_game_with_only_tags_that_a_game_follows_and_that_game() -> io::Result<()> {
    let path = target("only-tags");
    let old = b"[White \"A\"]\n\n[White \"B\"]\n\n1. e4 *\n";
    fs::write(&path, old)?;
    for game_number in [1, 2] {
        let error = replace_pgn_game(&path, number(game_number)?, &game(NEW_GAME)?, None, None)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            error.to_string(),
            format!(
                "game {game_number} has only tags or follows a game with only tags, \
                 so its place in the file is unknown"
            )
        );
        assert_eq!(fs::read(&path)?, old);
    }
    fs::remove_file(path)
}

#[test]
fn refuses_a_new_game_that_would_merge_with_the_game_in_front_of_it() -> io::Result<()> {
    let path = target("merge");
    let without_tags = game(b"1. d4 d5 *")?;
    let old = [b"1. c4 *\n", OLD_GAME, b"\n"].concat();
    fs::write(&path, &old)?;
    let error = replace_pgn_game(&path, number(2)?, &without_tags, None, None).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert_eq!(
        error.to_string(),
        "the file would not read back with the same number of games and the new game as game 2"
    );
    assert_eq!(fs::read(&path)?, old);

    fs::write(&path, [b"1. c4 *\n\n", OLD_GAME, b"\n"].concat())?;
    replace_pgn_game(&path, number(2)?, &without_tags, None, None)?;
    assert_eq!(fs::read(&path)?, b"1. c4 *\n\n1. d4 d5 *\n");
    fs::remove_file(path)
}

#[cfg(unix)]
#[test]
fn replacing_through_a_symbolic_link_preserves_it_and_updates_its_destination() -> io::Result<()> {
    let directory = target("replace-symbolic-link");
    let archive = directory.join("archive");
    fs::create_dir(&directory)?;
    fs::create_dir(&archive)?;
    let destination = archive.join("mine.pgn");
    let link = directory.join("favorite.pgn");
    let relative = std::path::Path::new("archive/mine.pgn");
    std::os::unix::fs::symlink(relative, &link)?;

    fs::write(&destination, [OLD_GAME, b"\n"].concat())?;
    replace_pgn_game(&link, number(1)?, &game(NEW_GAME)?, None, None)?;
    assert_eq!(fs::read(&destination)?, [NEW_GAME, b"\n"].concat());
    assert_eq!(fs::read_link(&link)?, relative);
    assert_eq!(
        fs::read_dir(&directory)?.count() + fs::read_dir(&archive)?.count(),
        3
    );
    fs::remove_dir_all(directory)
}

fn history(root: &Path) -> PgnHistory<'_> {
    PgnHistory {
        root,
        captured_at: 1_767_346_200,
    }
}

const ADA: &[u8] = b"[White \"Ada\"]\r\n\r\n1. e4 {keep  this} *\r\n";
const BEA: &[u8] = b"[White \"Bea\"]\n[Black \"Bo\"]\n\n1. d4 *\n";
const CY: &[u8] = b"[White \"Cy\"]\n\n1. c4 *";
const BOM: &[u8] = b"\xef\xbb\xbf";

#[test]
fn deletes_one_listed_game_and_restores_every_original_byte() -> io::Result<()> {
    let root = target("delete-positions");
    fs::create_dir(&root)?;
    let three = [ADA, b"\r\n", BEA, b"\n", CY].concat();
    let cases = [
        (three.clone(), 1, [BEA, b"\n", CY].concat()),
        (three.clone(), 2, [ADA, b"\r\n", CY].concat()),
        (three, 3, [ADA, b"\r\n", BEA].concat()),
        (BEA.to_vec(), 1, Vec::new()),
        ([BEA, b"\n", BEA].concat(), 1, BEA.to_vec()),
        ([BOM, BEA].concat(), 1, BOM.to_vec()),
        (
            [BOM, ADA, b"\r\n", BEA, b"\n", BOM, CY].concat(),
            2,
            [BOM, ADA, b"\r\n", BOM, CY].concat(),
        ),
        ([ADA, b"\r\n", BOM, CY].concat(), 2, [ADA, BOM].concat()),
        (
            [ADA, b"\r\nnot a game\n\n", BEA, b"\n", CY].concat(),
            2,
            [ADA, b"\r\nnot a game\n\n", CY].concat(),
        ),
    ];
    for (case, (original, row, remaining)) in cases.into_iter().enumerate() {
        let file = root.join(format!("Club-{case}.pgn"));
        fs::write(&file, &original)?;
        let (_, _, version) = list_pgn_games(&file)?;
        assert_eq!(pgn_states(&file, &root)?, []);
        assert_eq!(
            delete_pgn_game(&file, number(row)?, &version, history(&root))?,
            file.canonicalize()?
        );
        assert_eq!(fs::read(&file)?, remaining, "case {case}");
        let stamp = prepare_pgn_restore(&file, &root, 1)?;
        restore_pgn_state(&file, history(&root), 1, &stamp)?;
        assert_eq!(fs::read(&file)?, original);
        let stamp = prepare_pgn_restore(&file, &root, 2)?;
        restore_pgn_state(&file, history(&root), 2, &stamp)?;
        assert_eq!(fs::read(&file)?, remaining);
    }
    fs::remove_dir_all(root)
}

#[test]
fn a_file_keeps_its_last_twenty_states() -> io::Result<()> {
    let root = target("twenty-states");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, b"")?;
    let new = game(NEW_GAME)?;
    let mut earlier = Vec::new();
    for _ in 0..22 {
        earlier.push(fs::read(&file)?);
        add_pgn_game(&file, &new, Some(history(&root)))?;
    }
    let states = pgn_states(&file, &root)?;
    let numbers: Vec<_> = states.iter().map(|state| state.number).collect();
    assert_eq!(numbers, (3..=22).rev().collect::<Vec<_>>());
    let stamp = prepare_pgn_restore(&file, &root, 3)?;
    restore_pgn_state(&file, history(&root), 3, &stamp)?;
    assert_eq!(fs::read(&file)?, earlier[2]);
    fs::remove_dir_all(root)
}

#[test]
fn deleting_a_game_preserves_unowned_escape_lines() -> io::Result<()> {
    let root = target("delete-escape-lines");
    fs::create_dir(&root)?;
    let cases = [
        (
            2,
            "[White \"A\"]\n\n1. e4 *\n\n[White \"B\"]\n\n1. d4 *\n\n% note for the next game\n[White \"C\"]\n[Black \"D\"]\n\n1. c4 *\n",
            "[White \"A\"]\n\n1. e4 *\n\n% note for the next game\n[White \"C\"]\n[Black \"D\"]\n\n1. c4 *\n",
        ),
        (
            1,
            "[White \"A\"]\n\n1. e4 *\n\n% note for the next game\n[White \"B\"]\n\n1. d4 *\n",
            "% note for the next game\n[White \"B\"]\n\n1. d4 *\n",
        ),
        (
            2,
            "[White \"A\"]\n\n1. e4 *\n\n% note before the last game\n[White \"B\"]\n\n1. d4 *\n",
            "[White \"A\"]\n\n1. e4 *\n\n% note before the last game\n",
        ),
        (
            2,
            "[White \"A\"]\n\n1. e4 *\n\n[White \"B\"]\n\n1. d4 *\n\n% end of the file \t\n",
            "[White \"A\"]\n\n1. e4 *\n% end of the file \t\n",
        ),
    ];
    for (index, (row, original, remaining)) in cases.into_iter().enumerate() {
        for (name, ending) in [("LF", "\n"), ("CRLF", "\r\n")] {
            let file = root.join(format!("{index}-{name}.pgn"));
            fs::write(&file, original.replace('\n', ending))?;
            let (_, _, version) = list_pgn_games(&file)?;
            delete_pgn_game(&file, number(row)?, &version, history(&root))?;
            assert_eq!(
                fs::read_to_string(&file)?,
                remaining.replace('\n', ending),
                "case {index}, {name}"
            );
        }
    }
    fs::remove_dir_all(root)
}

#[test]
fn refuses_deletion_that_would_join_an_escape_line_to_a_surviving_game() -> io::Result<()> {
    let root = target("delete-escape-after-byte-order-mark");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    let originals: &[&[u8]] = &[
        b"1. e4 *\xef\xbb\xbf[White \"B\"]\n\n1. d4 *\n\n% {comment}\n[White \"C\"]\n[Black \"D\"]\n\n1. c4 *\n",
        b"1. e4 *\xef\xbb\xbf[White \"B\"]\n\n1. d4 *\n\n% note for the next game\n[White \"C\"]\n[Black \"D\"]\n\n1. c4 *\n",
    ];
    for &original in originals {
        fs::write(&file, original)?;
        let (_, _, version) = list_pgn_games(&file)?;
        let error = delete_pgn_game(&file, number(2)?, &version, history(&root)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Could not locate game 2 safely in {}. Your PGN file is untouched.",
                file.display()
            )
        );
        assert_eq!(fs::read(&file)?, original);
        assert_eq!(pgn_states(&file, &root)?, []);
    }
    fs::remove_dir_all(root)
}

#[test]
fn refuses_to_guess_an_unknown_game_boundary_and_discards_the_capture() -> io::Result<()> {
    let root = target("delete-unknown");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    let original = b"[White \"A\"]\n\n[White \"B\"]\n\n1. e4 *\n";
    fs::write(&file, original)?;
    let (rows, _, version) = list_pgn_games(&file)?;
    assert_eq!(
        rows.iter()
            .map(|row| row.white.as_str())
            .collect::<Vec<_>>(),
        ["A", "B"]
    );
    for row in [1, 2] {
        let error = delete_pgn_game(&file, number(row)?, &version, history(&root)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "Could not locate game {row} safely in {}. Your PGN file is untouched.",
                file.display()
            )
        );
        assert_eq!(fs::read(&file)?, original);
        assert_eq!(pgn_states(&file, &root)?, []);
    }
    fs::remove_dir_all(root)
}

#[test]
fn refuses_deletion_that_would_merge_the_two_surviving_games() -> io::Result<()> {
    let root = target("delete-between-tagless-games");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    let original = b"1. a3 *\n[White \"B\"]\n\n1. d4 *\n\n1. c4 *";
    fs::write(&file, original)?;
    let (rows, _, version) = list_pgn_games(&file)?;
    assert_eq!(rows.len(), 3);
    let error = delete_pgn_game(&file, number(2)?, &version, history(&root)).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Could not locate game 2 safely in {}. Your PGN file is untouched.",
            file.display()
        )
    );
    assert_eq!(fs::read(&file)?, original);
    assert_eq!(pgn_states(&file, &root)?, []);
    fs::remove_dir_all(root)
}

#[test]
fn a_delete_belongs_to_the_path_and_all_bytes_of_the_listed_version() -> io::Result<()> {
    let root = target("delete-version");
    fs::create_dir(&root)?;
    let file = root.join("587fd3befe5c6ffa.pgn");
    let other = root.join("e2f3679cc5968d27.pgn");
    let original = [ADA, b"\r\n", BEA, b"\n", CY].concat();
    let changed = [
        b"[White \"Ada\"]\r\n\r\n1. e3 {keep  this} *\r\n",
        b"\r\n".as_slice(),
        BEA,
        b"\n",
        CY,
    ]
    .concat();
    fs::write(&file, &original)?;
    fs::write(&other, &original)?;
    let (rows, problems, version) = list_pgn_games(&file)?;
    assert_eq!(problems, 0);
    assert_eq!(
        rows.iter()
            .map(|row| (row.number, row.white.as_str()))
            .collect::<Vec<_>>(),
        [(1, "Ada"), (2, "Bea"), (3, "Cy")]
    );
    let modified = fs::metadata(&file)?.modified()?;
    fs::write(&file, &changed)?;
    fs::File::options()
        .write(true)
        .open(&file)?
        .set_modified(modified)?;
    let stale =
        "This file changed since the list was read. Reopen the file and choose the game again.";
    for destination in [&file, &other] {
        let error = delete_pgn_game(destination, number(2)?, &version, history(&root)).unwrap_err();
        assert_eq!(error.to_string(), stale);
        assert_eq!(pgn_states(destination, &root)?, []);
    }
    assert_eq!(fs::read(&file)?, changed);
    assert_eq!(fs::read(&other)?, original);
    fs::remove_file(&file)?;
    let error = delete_pgn_game(&file, number(2)?, &version, history(&root)).unwrap_err();
    assert_eq!(error.to_string(), stale);
    assert!(!file.try_exists()?);
    fs::remove_dir_all(root)
}

#[test]
fn saves_games_with_windows_line_ends_in_their_comments() -> io::Result<()> {
    const COMMENTED: &[u8] = b"[White \"Dee\"]\r\n\r\n1. e4 {one\r\ntwo} *\r\n";
    let path = target("comment-line-ends");
    let original = [ADA, b"\r\n", COMMENTED, b"\r\n", ADA].concat();
    fs::write(&path, &original)?;
    let held = read_pgn_game(&path, number(2)?)?.unwrap();
    assert_eq!(held, game(COMMENTED)?);

    // As the editor of the app saves: twice, each time with the game that it holds.
    let edited = game(b"[White \"Dee\"]\r\n\r\n1. e4 {one\r\ntwo\r\nthree} *\r\n")?;
    replace_pgn_game(&path, number(2)?, &edited, Some(&held), None)?;
    assert_eq!(read_pgn_game(&path, number(2)?)?.unwrap(), edited);
    replace_pgn_game(&path, number(2)?, &held, Some(&edited), None)?;
    assert_eq!(read_pgn_game(&path, number(2)?)?.unwrap(), held);
    let saved = fs::read(&path)?;
    assert!(saved.starts_with(&[ADA, b"\r\n"].concat()));
    assert!(saved.ends_with(&[b"\r\n\r\n", ADA].concat()));

    // A caller can build such a game without the reader, as the database does.
    let mut builder = GameBuilder::new(Vec::new(), ChessPosition::default());
    builder.comment("one\r\ntwo\r\r\nthree".to_owned());
    let built = builder.finish(Outcome::Draw);
    add_pgn_game(&path, &built, None)?;
    add_pgn_games(&path, None, |add| add(&built))?;
    replace_pgn_game(&path, number(1)?, &built, None, None)?;
    for row in [1, 4, 5] {
        assert_eq!(read_pgn_game(&path, number(row)?)?.unwrap(), built);
    }
    fs::remove_file(path)
}

#[cfg(unix)]
#[test]
fn listing_a_pipe_and_its_regular_file_copy_gives_the_same_rows_and_version() -> io::Result<()> {
    use std::io::Write as _;

    let root = target("delete-pipe");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    assert!(
        process::Command::new("mkfifo")
            .arg(&file)
            .status()?
            .success()
    );
    let original = [ADA, b"\n", BEA, b"\n", CY, b" {", &vec![b'x'; 8193], b"}"].concat();
    let from_pipe = std::thread::scope(|scope| -> io::Result<_> {
        let writer = scope.spawn(|| -> io::Result<()> {
            let mut pipe = fs::File::options().write(true).open(&file)?;
            for chunk in original.chunks(83) {
                pipe.write_all(chunk)?;
            }
            Ok(())
        });
        let listed = list_pgn_games(&file)?;
        writer.join().unwrap()?;
        Ok(listed)
    })?;
    fs::remove_file(&file)?;
    fs::write(&file, original)?;
    let (rows, problems, version) = list_pgn_games(&file)?;
    assert_eq!(rows.len(), 3);
    assert_eq!(problems, 0);
    assert_eq!(from_pipe, (rows, 0, version));
    fs::remove_dir_all(root)
}

#[test]
fn refuses_deletion_with_read_only_history_then_retries_without_a_gap() -> io::Result<()> {
    let root = target("delete-readonly");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    let original = [ADA, b"\r\n", BEA, b"\n", CY].concat();
    fs::write(&file, &original)?;
    let (_, _, version) = list_pgn_games(&file)?;
    delete_pgn_game(&file, number(2)?, &version, history(&root))?;
    let stamp = prepare_pgn_restore(&file, &root, 1)?;
    restore_pgn_state(&file, history(&root), 1, &stamp)?;
    let folder = fs::read_dir(root.join("pgn-history"))?
        .next()
        .unwrap()?
        .path();
    let first = fs::read(folder.join("1.state"))?;
    let second = fs::read(folder.join("2.state"))?;
    let permissions = folder.metadata()?.permissions();
    let mut read_only = permissions.clone();
    read_only.set_readonly(true);
    fs::set_permissions(&folder, read_only)?;
    let error = delete_pgn_game(&file, number(2)?, &version, history(&root)).unwrap_err();
    fs::set_permissions(&folder, permissions)?;
    assert_eq!(
        error.to_string(),
        format!(
            "Could not delete game 2. The current state of the file could not be kept in {}. The history folder is read-only. Allow writing to this folder and try again.",
            folder.display()
        )
    );
    assert_eq!(fs::read(&file)?, original);
    assert_eq!(fs::read(folder.join("1.state"))?, first);
    assert_eq!(fs::read(folder.join("2.state"))?, second);
    assert!(!folder.join("3.state").try_exists()?);
    delete_pgn_game(&file, number(2)?, &version, history(&root))?;
    assert_eq!(fs::read(&file)?, [ADA, b"\r\n", CY].concat());
    assert_eq!(fs::read(folder.join("3.state"))?, first);
    fs::remove_dir_all(root)
}

#[test]
fn refuses_a_stale_restore_without_creating_a_state() -> io::Result<()> {
    let root = target("restore-conflict");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    let new = game(NEW_GAME)?;
    fs::write(&file, b"1. d4 {unfinished")?;
    assert!(add_pgn_game(&file, &new, Some(history(&root))).is_err());
    assert_eq!(pgn_states(&file, &root)?, []);
    fs::write(&file, OLD_GAME)?;
    add_pgn_game(&file, &new, Some(history(&root)))?;
    let stamp = prepare_pgn_restore(&file, &root, 1)?;
    fs::write(&file, b"1. e4 *")?;
    let error = restore_pgn_state(&file, history(&root), 1, &stamp).unwrap_err();
    assert_eq!(
        error.to_string(),
        "This file changed. Choose the state again."
    );
    assert_eq!(fs::read(&file)?, b"1. e4 *");
    assert_eq!(
        pgn_states(&file, &root)?,
        [PgnState {
            number: 1,
            details: Some(PgnStateDetails {
                captured_at: 1_767_346_200,
                length: 27
            })
        }]
    );
    fs::remove_dir_all(root)
}

#[test]
fn refuses_a_changed_payload_and_a_timestamp_outside_the_displayed_calendar() -> io::Result<()> {
    let root = target("state-checksum");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, b"1. e4 *")?;
    add_pgn_game(&file, &game(NEW_GAME)?, Some(history(&root)))?;
    let folder = fs::read_dir(root.join("pgn-history"))?
        .next()
        .unwrap()?
        .path();
    let state = folder.join("1.state");
    let mut bytes = fs::read(&state)?;
    *bytes.last_mut().unwrap() = b'!';
    fs::write(&state, &bytes)?;
    let expected = format!(
        "Could not read {}. Your PGN files are untouched. Restore this state file from a backup or choose another state.",
        state.display()
    );
    assert_eq!(
        prepare_pgn_restore(&file, &root, 1)
            .unwrap_err()
            .to_string(),
        expected
    );
    assert_eq!(
        fs::read(&file)?,
        b"1. e4 *\n\n[White \"New\"]\n\n1. d4 d5 *\n"
    );
    assert_eq!(fs::read(&state)?, bytes);
    bytes[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
    fs::write(&state, &bytes)?;
    fs::write(folder.join("01.state"), b"not a state number")?;
    assert_eq!(
        pgn_states(&file, &root)?,
        [PgnState {
            number: 1,
            details: None
        }]
    );
    fs::remove_dir_all(root)
}

/// Nothing that a save creates beside the file may have a name that is too long.
#[cfg(unix)]
#[test]
fn a_file_with_the_longest_name_takes_a_game() -> io::Result<()> {
    let root = target("longest-name");
    fs::create_dir(&root)?;
    for letter in ["x", "ж"] {
        let path = root.join(format!("{}.pgn", letter.repeat(251 / letter.len())));
        fs::write(&path, OLD_GAME)?;
        assert_eq!(add_pgn_game(&path, &game(NEW_GAME)?, None)?.0, number(2)?);
    }
    assert_eq!(fs::read_dir(&root)?.count(), 2);
    fs::remove_dir_all(root)
}

/// A save keeps others away with a file of this name, and removes it in the end.
#[test]
fn what_somebody_else_has_at_the_name_of_the_lock_stays_there() -> io::Result<()> {
    let root = target("name-of-the-lock");
    fs::create_dir(&root)?;
    let (path, lock) = (root.join("two.pgn"), root.join(".two.pgn.zobrist-lock"));
    fs::write(&path, OLD_GAME)?;
    // Only what a save can have left may be deleted.
    let assert_refused = |advice: &str| -> io::Result<()> {
        let refused = add_pgn_game(&path, &game(NEW_GAME)?, None).unwrap_err();
        let refused = refused.to_string();
        assert!(refused.contains(".two.pgn.zobrist-lock"), "{refused}");
        assert!(refused.contains(advice), "{refused}");
        assert_eq!(fs::read(&path)?, OLD_GAME);
        Ok(())
    };
    fs::write(&lock, "my notes")?;
    assert_refused("Move or rename")?;
    assert_eq!(fs::read(&lock)?, b"my notes");
    fs::remove_file(&lock)?;
    fs::create_dir(&lock)?;
    assert_refused("delete it")?;
    // To say that another program is saving would be wrong for as long as this is there.
    fs::write(lock.join("notes"), "")?;
    assert_refused("Move or rename")?;
    fs::remove_file(lock.join("notes"))?;
    fs::create_dir(lock.join("left"))?;
    assert_refused("delete it")?;
    fs::write(lock.join("left/notes"), "")?;
    assert_refused("Move or rename")?;
    fs::remove_dir_all(&lock)?;
    #[cfg(unix)]
    {
        let (file, folder) = (root.join("file"), root.join("folder"));
        fs::write(&file, "")?;
        fs::create_dir(&folder)?;
        for empty in [&file, &folder] {
            std::os::unix::fs::symlink(empty, &lock)?;
            assert_refused("Move or rename")?;
            assert_eq!(fs::read_link(&lock)?, *empty);
            fs::remove_file(&lock)?;
        }
        fs::create_dir(&lock)?;
        std::os::unix::fs::symlink(&folder, lock.join("link"))?;
        assert_refused("Move or rename")?;
        fs::remove_dir_all(&lock)?;
        // The lock of another user's save can be closed to this one, or only the folder inside.
        let set_mode = |path: &Path, mode| {
            fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
        };
        let left = lock.join("left");
        fs::create_dir_all(&left)?;
        for closed in [&lock, &left] {
            set_mode(closed, 0)?;
            assert_refused("Another program is saving this file, or a stopped one has left it")?;
            set_mode(closed, 0o700)?;
        }
        // What lies beside such folders is still somebody's. Some drives list the newest first.
        fs::write(lock.join("notes"), "")?;
        let closed: [_; 6] = std::array::from_fn(|number| lock.join(number.to_string()));
        for closed in &closed {
            fs::create_dir(closed)?;
            set_mode(closed, 0)?;
        }
        assert_refused("Move or rename")?;
        for closed in &closed {
            fs::remove_dir(closed)?;
        }
        fs::remove_dir_all(&lock)?;
        fs::remove_file(&file)?;
        fs::remove_dir(&folder)?;
    }
    // A program that was stopped during its save leaves an empty file. That of another user can be
    // one that this user may not write into.
    fs::write(&lock, "")?;
    let usual = fs::metadata(&lock)?.permissions();
    let mut of_another_user = usual.clone();
    of_another_user.set_readonly(true);
    fs::set_permissions(&lock, of_another_user)?;
    assert_refused("delete it")?;
    fs::set_permissions(&lock, usual)?;
    assert_eq!(add_pgn_game(&path, &game(NEW_GAME)?, None)?.0, number(2)?);
    assert_eq!(fs::read_dir(&root)?.count(), 1);
    fs::remove_dir_all(root)
}

#[test]
fn simultaneous_saves_without_history_keep_every_confirmed_game() -> io::Result<()> {
    let path = target("simultaneous-saves");
    fs::write(&path, OLD_GAME)?;
    let confirmed = std::thread::scope(|scope| {
        let savers: Vec<_> = (0..6)
            .map(|saver| {
                let path = &path;
                scope.spawn(move || {
                    let names = (0..300).map(|save| format!("{saver}-{save}"));
                    let saved = names.filter(|name| {
                        let text = format!("[White \"{name}\"]\n\n1. d4 d5 *");
                        game(text.as_bytes())
                            .is_ok_and(|game| add_pgn_game(path, &game, None).is_ok())
                    });
                    saved.collect::<Vec<_>>()
                })
            })
            .collect();
        let confirmed = savers.into_iter().flat_map(|saver| saver.join().unwrap());
        confirmed.collect::<Vec<_>>()
    });
    let saved = fs::read_to_string(&path)?;
    fs::remove_file(&path)?;
    let missing = confirmed
        .iter()
        .filter(|name| !saved.contains(&format!("\"{name}\"")));
    assert_eq!(missing.collect::<Vec<_>>(), [] as [&String; 0]);
    assert_ne!(confirmed, [] as [String; 0]);
    Ok(())
}

#[test]
fn simultaneous_board_appends_capture_each_actual_predecessor() -> io::Result<()> {
    let root = target("concurrent-history");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, b"")?;
    let new = game(NEW_GAME)?;
    let start = std::sync::Barrier::new(4);
    let mut numbers = std::thread::scope(|scope| -> io::Result<Vec<_>> {
        let writers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    add_pgn_game(&file, &new, Some(history(&root)))
                })
            })
            .collect();
        writers
            .into_iter()
            .map(|writer| writer.join().unwrap())
            .collect()
    })?;
    numbers.sort_unstable();
    assert_eq!(
        numbers,
        [
            (number(1)?, None),
            (number(2)?, None),
            (number(3)?, None),
            (number(4)?, None)
        ]
    );
    for (state, games) in [(4, 3), (3, 2), (2, 1), (1, 0)] {
        let stamp = prepare_pgn_restore(&file, &root, state)?;
        restore_pgn_state(&file, history(&root), state, &stamp)?;
        let one = "[White \"New\"]\n\n1. d4 d5 *\n";
        assert_eq!(fs::read_to_string(&file)?, vec![one; games].join("\n"));
    }
    fs::remove_dir_all(root)
}

#[test]
fn keeps_distinct_owners_when_two_path_keys_collide() -> io::Result<()> {
    let root = target("colliding-history");
    fs::create_dir(&root)?;
    // These equal-length names have the same CRC32 after any common directory prefix.
    let first = root.join("587fd3befe5c6ffa.pgn");
    let second = root.join("e2f3679cc5968d27.pgn");
    fs::write(&first, b"1. e4 *")?;
    fs::write(&second, b"1. d4 *")?;
    let new = game(NEW_GAME)?;
    for file in [&first, &second] {
        add_pgn_game(file, &new, Some(history(&root)))?;
    }
    for (file, old) in [(&first, b"1. e4 *"), (&second, b"1. d4 *")] {
        let stamp = prepare_pgn_restore(file, &root, 1)?;
        restore_pgn_state(file, history(&root), 1, &stamp)?;
        assert_eq!(fs::read(file)?, old);
    }
    fs::remove_dir_all(root)
}

/// Nobody can wait for the name of a new folder if the one above it cannot be read. A folder that was
/// there before needs no such wait.
#[cfg(unix)]
#[test]
fn keeps_no_history_in_a_new_folder_whose_name_may_get_lost() -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = target("unreadable-folder-above");
    let above = root.join("above");
    fs::create_dir_all(above.join("found"))?;
    let file = root.join("Club.pgn");
    fs::write(&file, OLD_GAME)?;
    let (old, new) = (game(OLD_GAME)?, game(NEW_GAME)?);
    fs::set_permissions(&above, fs::Permissions::from_mode(0o300))?;
    let readable = fs::read_dir(&above).is_ok();
    let save = |folder, game: &Game, held: &Game| {
        let data = above.join(folder);
        replace_pgn_game(
            &file,
            NonZeroU64::MIN,
            game,
            Some(held),
            Some(history(&data)),
        )
    };
    let in_new = save("new", &new, &old);
    let in_found = save("found", &old, &new);
    let left = above.join("new").try_exists();
    fs::set_permissions(&above, fs::Permissions::from_mode(0o700))?;
    let later = save("new", &new, &old)?;
    if readable {
        // This user may read everything.
        return Ok(());
    }
    let warning = in_new?.unwrap();
    let advice = format!("Allow reading {}, or create", above.display());
    assert!(warning.contains(&advice), "{warning}");
    assert!(!left?);
    assert_eq!(in_found?, None);
    assert_eq!(later, None);
    assert_eq!(pgn_states(&file, &above.join("found"))?.len(), 1);
    assert_eq!(pgn_states(&file, &above.join("new"))?.len(), 1);
    Ok(())
}

/// A power cut can take the folder of the first file, or only what is in it.
#[test]
fn a_missing_history_folder_hides_no_other_with_the_same_key() -> io::Result<()> {
    for empty in [false, true] {
        let root = target(&format!("gap-before-history-{empty}"));
        fs::create_dir(&root)?;
        // A file that does not exist yet gets its key from the path as it is given, also below a link.
        let root = root.canonicalize()?;
        let first = root.join("587fd3befe5c6ffa.pgn");
        let second = root.join("e2f3679cc5968d27.pgn");
        fs::write(&second, OLD_GAME)?;
        let new = game(NEW_GAME)?;
        add_pgn_game(&first, &new, Some(history(&root)))?;
        add_pgn_game(&second, &new, Some(history(&root)))?;
        let folders = || -> io::Result<Vec<PathBuf>> {
            let folders = fs::read_dir(root.join("pgn-history"))?;
            let mut folders: Vec<_> = folders
                .map(|entry| Ok(entry?.path()))
                .collect::<io::Result<_>>()?;
            folders.sort();
            Ok(folders)
        };
        let before = folders()?;
        assert_eq!(before.len(), 2);
        fs::remove_dir_all(&before[0])?;
        if empty {
            fs::create_dir(&before[0])?;
        }

        assert_eq!(pgn_states(&second, &root)?.len(), 1);
        assert_eq!(pgn_states(&first, &root)?.len(), 0);
        add_pgn_game(&second, &new, Some(history(&root)))?;
        assert_eq!(pgn_states(&second, &root)?.len(), 2);
        assert!(!before[0].join("owner").exists());
        add_pgn_game(&first, &new, Some(history(&root)))?;
        assert_eq!(pgn_states(&first, &root)?.len(), 1);
        assert_eq!(folders()?, before);
        fs::remove_dir_all(root)?;
    }
    Ok(())
}

/// A program of its own, which may open only few files.
#[cfg(unix)]
#[test]
fn a_lookup_and_a_save_end_when_no_more_files_can_be_opened() -> io::Result<()> {
    let output = process::Command::new("sh")
        .args(["-c", "ulimit -n 64 && exec \"$0\" \"$@\""])
        .arg(env::current_exe()?)
        .args(["--exact", "with_few_open_files", "--ignored"])
        .output()?;
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{report}");
    assert!(report.contains("1 passed"), "{report}");
    Ok(())
}

#[cfg(unix)]
#[test]
#[ignore = "another test runs it"]
fn with_few_open_files() -> io::Result<()> {
    let root = target("few-open-files");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, OLD_GAME)?;
    let new = game(NEW_GAME)?;
    add_pgn_game(&file, &new, Some(history(&root)))?;
    let (mut held, mut games) = (Vec::new(), 2);
    for free in 0..16 {
        while let Ok(nothing) = fs::File::open("/dev/null") {
            held.push(nothing);
        }
        held.truncate(held.len().saturating_sub(free));
        let (send, receive) = std::sync::mpsc::channel();
        let (path, data, game) = (file.clone(), root.clone(), new.clone());
        // If it never ends, this program still does.
        std::thread::spawn(move || {
            let states = pgn_states(&path, &data).is_ok();
            let saved = add_pgn_game(&path, &game, Some(history(&data))).is_ok();
            send.send((states, saved)).ok();
        });
        let answer = receive.recv_timeout(std::time::Duration::from_secs(10));
        let no_answer = |_| io::Error::other(format!("no answer with {free} free files"));
        let (_, saved) = answer.map_err(no_answer)?;
        held.clear();
        games += u64::from(saved);
        assert_eq!(list_pgn_games(&file)?.0.len() as u64, games);
    }
    assert!(games > 2, "no save had enough files");
    fs::remove_dir_all(root)
}

/// The save waits for the lock of a folder that another program then puts a new one in place of. It
/// must not write into the new one, whose lock somebody else holds.
#[cfg(unix)]
#[test]
fn a_save_that_waited_for_an_old_history_folder_leaves_the_new_one_alone() -> io::Result<()> {
    let root = target("replaced-history-folder");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, OLD_GAME)?;
    let (old, new) = (game(OLD_GAME)?, game(NEW_GAME)?);
    replace_pgn_game(&file, number(1)?, &new, Some(&old), Some(history(&root)))?;
    let histories = root.join("pgn-history");
    let folder = fs::read_dir(&histories)?.next().unwrap()?.path();
    let before = fs::read(&file)?;

    let old_lock = fs::File::open(folder.join("owner"))?;
    old_lock.lock()?;
    let (saved, new_lock) = std::thread::scope(|scope| {
        let save = scope
            .spawn(|| replace_pgn_game(&file, number(1)?, &old, Some(&new), Some(history(&root))));
        // If the save has not reached the lock by then, it waits for the new one and is refused too.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let other = histories.join("other");
        fs::create_dir(&other)?;
        fs::copy(folder.join("owner"), other.join("owner"))?;
        let new_lock = fs::File::open(other.join("owner"))?;
        new_lock.lock()?;
        fs::rename(&folder, root.join("old"))?;
        fs::rename(&other, &folder)?;
        old_lock.unlock()?;
        io::Result::Ok((save.join().unwrap(), new_lock))
    })?;
    let error = saved.unwrap_err();
    assert_eq!(
        zobrist_store::PgnWriteConflict::from_io_error(&error),
        Some(zobrist_store::PgnWriteConflict::HistoryLocked)
    );
    assert_eq!(fs::read(&file)?, before);
    assert_eq!(fs::read_dir(&folder)?.count(), 1, "only the owner");
    drop(new_lock);
    replace_pgn_game(&file, number(1)?, &old, Some(&new), Some(history(&root)))?;
    assert_eq!(pgn_states(&file, &root)?.len(), 1);
    Ok(())
}

/// The PGN bytes of all earlier states, the oldest first.
fn kept(file: &Path, root: &Path) -> io::Result<Vec<Vec<u8>>> {
    let folder = fs::read_dir(root.join("pgn-history"))?
        .next()
        .ok_or_else(|| io::Error::other("no history"))??
        .path();
    let states = pgn_states(file, root)?.into_iter().rev();
    let bytes = states.map(|state| fs::read(folder.join(format!("{}.state", state.number))));
    bytes.map(|bytes| Ok(bytes?.split_off(28))).collect()
}

/// A save that is stopped after it has kept the state, and before it changes the file, leaves
/// exactly this behind.
fn stop_a_save(file: &Path, new: &Game, history: PgnHistory<'_>) -> io::Result<()> {
    let before = fs::read(file)?;
    assert_eq!(add_pgn_game(file, new, Some(history))?.1, None);
    fs::write(file, before)
}

#[test]
fn saves_that_are_stopped_push_no_version_out_of_the_history() -> io::Result<()> {
    let root = target("stopped-saves");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, OLD_GAME)?;
    let new = game(NEW_GAME)?;
    let mut versions = Vec::new();
    for _ in 0..3 {
        versions.push(fs::read(&file)?);
        add_pgn_game(&file, &new, Some(history(&root)))?;
    }
    versions.push(fs::read(&file)?);
    for _ in 0..25 {
        stop_a_save(&file, &new, history(&root))?;
        assert_eq!(kept(&file, &root)?, versions);
    }
    // The player made the change now, and not when the first save was stopped.
    let later = PgnHistory {
        captured_at: 1_767_346_999,
        ..history(&root)
    };
    add_pgn_game(&file, &new, Some(later))?;
    assert_eq!(kept(&file, &root)?, versions);
    let details = pgn_states(&file, &root)?[0].details.clone();
    assert_eq!(
        details.map(|details| details.captured_at),
        Some(1_767_346_999)
    );

    // A change that fails has not made the state that was there before.
    stop_a_save(&file, &new, history(&root))?;
    versions.push(fs::read(&file)?);
    let (_, _, version) = list_pgn_games(&file)?;
    delete_pgn_game(&file, number(99)?, &version, history(&root)).unwrap_err();
    assert_eq!(kept(&file, &root)?, versions);

    // A file that goes back to an earlier content has both states.
    let now = pgn_states(&file, &root)?[0].number;
    for state in [1, now] {
        let stamp = prepare_pgn_restore(&file, &root, state)?;
        restore_pgn_state(&file, history(&root), state, &stamp)?;
    }
    versions.push(versions[0].clone());
    assert_eq!(kept(&file, &root)?, versions);
    fs::remove_dir_all(root)
}

/// The library kept the same state again for each stopped save until January 2027.
#[test]
fn many_equal_states_in_a_row_count_as_one() -> io::Result<()> {
    let root = target("equal-states");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, OLD_GAME)?;
    let new = game(NEW_GAME)?;
    let first = fs::read(&file)?;
    add_pgn_game(&file, &new, Some(history(&root)))?;
    let second = fs::read(&file)?;
    stop_a_save(&file, &new, history(&root))?;
    let folder = fs::read_dir(root.join("pgn-history"))?
        .next()
        .ok_or_else(|| io::Error::other("no history"))??
        .path();
    for state in 3..30 {
        fs::copy(
            folder.join("2.state"),
            folder.join(format!("{state}.state")),
        )?;
    }
    add_pgn_game(&file, &new, Some(history(&root)))?;
    assert_eq!(kept(&file, &root)?, [first, second]);
    fs::remove_dir_all(root)
}

/// One changed bit can turn a kept version into the one that the file has now. Its number must not
/// stand for another version then.
#[test]
fn a_damaged_state_never_counts_as_equal() -> io::Result<()> {
    const NOW: &[u8] = b"[White \"Ada\"]\n\n1. e4 *\n";
    let root = target("damaged-equal-state");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, b"[White \"Ada\"]\n\n1. d4 *\n")?;
    let new = game(NEW_GAME)?;
    add_pgn_game(&file, &new, Some(history(&root)))?;
    let folder = fs::read_dir(root.join("pgn-history"))?
        .next()
        .ok_or_else(|| io::Error::other("no history"))??
        .path();
    let state = |number: u64| folder.join(format!("{number}.state"));
    let numbers = || -> io::Result<Vec<u64>> {
        let states = pgn_states(&file, &root)?;
        Ok(states.iter().map(|state| state.number).collect())
    };
    let mut damaged = fs::read(state(1))?;
    damaged.truncate(28);
    damaged.extend(NOW);
    fs::write(state(1), &damaged)?;
    fs::write(&file, NOW)?;
    stop_a_save(&file, &new, history(&root))?;
    assert_eq!(numbers()?, [2, 1]);
    assert_eq!(fs::read(state(1))?, damaged);
    prepare_pgn_restore(&file, &root, 1).unwrap_err();

    // Between equal states it ends the row.
    for number in [3, 5] {
        fs::copy(state(2), state(number))?;
    }
    fs::write(state(4), &damaged)?;
    add_pgn_game(&file, &new, Some(history(&root)))?;
    assert_eq!(numbers()?, [5, 4, 3, 2, 1]);
    assert_eq!(fs::read(state(4))?, damaged);
    prepare_pgn_restore(&file, &root, 4).unwrap_err();
    for number in [2, 3, 5] {
        prepare_pgn_restore(&file, &root, number)?;
    }
    fs::remove_dir_all(root)
}

#[test]
fn refuses_a_save_and_restore_while_another_handle_holds_the_history_lock() -> io::Result<()> {
    let root = target("held-history-lock");
    fs::create_dir(&root)?;
    let file = root.join("Club.pgn");
    fs::write(&file, OLD_GAME)?;
    let new = game(NEW_GAME)?;
    let old = game(OLD_GAME)?;
    replace_pgn_game(&file, number(1)?, &new, Some(&old), Some(history(&root)))?;
    let stamp = prepare_pgn_restore(&file, &root, 1)?;
    let (_, _, version) = list_pgn_games(&file)?;
    let folder = fs::read_dir(root.join("pgn-history"))?
        .next()
        .unwrap()?
        .path();
    let first_state = fs::read(folder.join("1.state"))?;

    let refuse = |result: io::Result<()>| result.map_err(|error| error.to_string());
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let owner = fs::File::open(folder.join("owner"))?;
        owner.lock()?;
        scope.spawn(|| {
            send.send(refuse(
                replace_pgn_game(
                    &file,
                    NonZeroU64::MIN,
                    &old,
                    Some(&new),
                    Some(history(&root)),
                )
                .map(drop),
            ))
            .ok();
        });
        scope.spawn(|| {
            send.send(refuse(restore_pgn_state(&file, history(&root), 1, &stamp)))
                .ok();
        });
        scope.spawn(|| {
            send.send(refuse(
                delete_pgn_game(&file, NonZeroU64::MIN, &version, history(&root)).map(drop),
            ))
            .ok();
        });
        let mut batch = PgnBatch::new()?;
        batch.push("1. e4 1-0")?;
        scope.spawn(|| {
            send.send(refuse(
                batch.append_to(&file, Some(history(&root))).map(drop),
            ))
            .ok();
        });
        // Leave room for worker scheduling around the five-second lock deadline.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        for _ in 0..4 {
            let answer =
                receive.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
            assert_eq!(
                answer,
                Ok(Err(
                    "Another change to this file is still running. Try again.".to_owned()
                ))
            );
        }
        assert_eq!(fs::read(&file)?, NEW_GAME);
        assert_eq!(fs::read(folder.join("1.state"))?, first_state);
        assert!(!folder.join("2.state").try_exists()?);
        Ok::<(), io::Error>(())
    })?;

    assert_eq!(
        replace_pgn_game(&file, number(1)?, &old, Some(&new), Some(history(&root)))?,
        None
    );
    let stamp = prepare_pgn_restore(&file, &root, 2)?;
    restore_pgn_state(&file, history(&root), 2, &stamp)?;
    assert_eq!(fs::read(&file)?, NEW_GAME);
    assert_eq!(
        pgn_states(&file, &root)?
            .iter()
            .map(|state| state.number)
            .collect::<Vec<_>>(),
        [3, 2, 1]
    );
    fs::remove_dir_all(root)
}

fn problem_lines(source: &str) -> io::Result<Vec<String>> {
    let mut lines = Vec::new();
    pgn::read_games(source.as_bytes(), |entry| {
        lines.extend(problem_line(&entry));
    })?;
    Ok(lines)
}

#[test]
fn reports_text_that_the_reader_leaves_out_of_a_game() -> io::Result<()> {
    for (source, line) in [
        ("1. e4 e5 2. Nx6", r#"game 1 (? - ?): skipped text "Nx6""#),
        (
            "1. e4 e5 2. Nf3 Nx6 3. Bb5 a6 *",
            "game 1 (? - ?): illegal move \"Bb5\" at Black's move 2, 3 moves kept, \
             skipped text \"Nx6\"",
        ),
        (
            "1. e4 {best} White is better e5 novelty *",
            "game 1 (? - ?): skipped text \"White is better\", \
             skipped text \"novelty\"",
        ),
        (
            "1. e4 e5\n% a line of a program\n2. Nf3 $300 *",
            r#"game 1 (? - ?): skipped text "% a line of a program", skipped text "$300""#,
        ),
        (
            "[White \"A\"]\n[Round 3]\n\n1. e4 *",
            r#"game 1 (A - ?): skipped text "[Round 3]""#,
        ),
        (
            "[White \"A\" (GM)]\n[Black \"B\"]\n\n1. e4 *",
            r#"game 1 (A - B): skipped text "(GM)""#,
        ),
        (
            "[White \"A\"] strong\n[Black \"B\"] ; weak\n[Round \"1\"]\n\n1. e4 *",
            r#"game 1 (A - B): skipped text "strong", skipped text "; weak""#,
        ),
        ("1. e4 e5 1/2-", r#"game 1 (? - ?): skipped text "1/2-""#),
        (
            "1. Ke3 {never closed",
            "game 1 (? - ?): illegal move \"Ke3\" at White's move 1, 0 moves kept, \
             comment is not closed, the rest of the file was read as its text",
        ),
        (
            "1. e4 x e5 x Nf3 x Nf6 x Nc3 x Nc6 x Bc4 x *",
            "game 1 (? - ?): skipped text \"x\", skipped text \"x\", skipped text \"x\", \
             skipped text \"x\", skipped text \"x\", and 2 more",
        ),
        (
            "% made by a program\n% on Monday\n1. e4 *",
            "after game 0: text that is not part of a game",
        ),
    ] {
        assert_eq!(problem_lines(source)?, [line], "{source}");
    }
    Ok(())
}

#[test]
fn reads_a_tag_line_behind_a_game_on_the_same_line() -> io::Result<()> {
    let source = "[White \"A\"]\n\n1. e4 * [White \"B\"]\n[Black \"C\"]\n\n1. Ke3 *";
    assert_eq!(
        problem_lines(source)?,
        [r#"game 2 (B - C): illegal move "Ke3" at White's move 1, 0 moves kept"#]
    );
    Ok(())
}

#[test]
fn the_list_of_a_file_counts_games_with_text_that_was_left_out() -> io::Result<()> {
    let path = target("list-left-out");
    fs::write(&path, "1. e4 best *\n\n1. d4 *\n\n% note\n\n1. c4 Ke3 *\n")?;
    let (rows, problems, _) = list_pgn_games(&path)?;
    assert_eq!((rows.len(), problems), (3, 2));
    fs::remove_file(path)
}

#[test]
fn saves_over_a_game_with_a_line_comment_and_a_short_draw() -> io::Result<()> {
    let path = target("replace-line-comment");
    for (original, saved) in [
        (
            "1. e4 ; the best move\ne5 *\n",
            "1. e4 {the best move} 1... e5 *\n",
        ),
        ("1. e4 e5 1/2\n", "1. e4 e5 1/2-1/2\n"),
    ] {
        fs::write(&path, original)?;
        let read = game(original.as_bytes())?;
        replace_pgn_game(&path, number(1)?, &read, Some(&read), None)?;
        assert_eq!(fs::read_to_string(&path)?, saved);
    }

    let original = "1. e4 novelty e5 1-\n";
    fs::write(&path, original)?;
    let read = game(original.as_bytes())?;
    let error = replace_pgn_game(&path, number(1)?, &read, Some(&read), None).unwrap_err();
    assert!(
        error
            .to_string()
            .ends_with(r#"Problem: skipped text "novelty", skipped text "1-"."#),
        "{error}"
    );
    assert_eq!(fs::read_to_string(&path)?, original);
    fs::remove_file(path)
}

#[test]
fn refuses_to_save_over_a_variation_that_was_read_in_part() -> io::Result<()> {
    let path = target("replace-broken-variation");
    let original = b"1. e4 e5 (1... c5 2. Ke5 a6) 2. Nf3 *\n";
    fs::write(&path, original)?;
    let read = game(original)?;
    assert_eq!(read, game(b"1. e4 e5 (1... c5) 2. Nf3 *")?);

    let error = replace_pgn_game(&path, number(1)?, &read, Some(&read), None).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("illegal move \"Ke5\" at White's move 2"),
        "{error}"
    );
    assert_eq!(fs::read(&path)?, original);
    fs::remove_file(path)
}
