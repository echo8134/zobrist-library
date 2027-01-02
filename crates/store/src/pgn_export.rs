//! Writing many games as one PGN.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, absolute};

use zobrist_core::game::Game;
use zobrist_core::pgn;

use crate::compose::{lock_of, replace_alone};
use crate::pgn_file::has_locks;
use crate::writer::publish_new_alone;
use crate::{Database, Folder, Locked, PendingWrite, PgnGameRow};

/// Totals of a PGN that was written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PgnExportReport {
    /// Games in the PGN, including those that lack a tag or a comment.
    pub games: u64,
    /// Games that PGN changed, left out or could not hold in full.
    pub problems: usize,
    /// The line about the first of these games.
    pub first_problem: Option<String>,
}

/// Writes games one after the other, with a blank line between two of them. A game that PGN
/// cannot hold does not end the export.
pub struct PgnExport<W> {
    output: W,
    /// The game that is being written. A refused one must not leave half of itself behind.
    encoded: Vec<u8>,
    number: u64,
    report: PgnExportReport,
}

impl<W: Write> PgnExport<W> {
    /// Starts an export without any games.
    pub fn new(output: W) -> Self {
        Self {
            output,
            encoded: Vec::new(),
            number: 0,
            report: PgnExportReport::default(),
        }
    }

    /// Writes the next game as far as PGN can hold it. Returns a line that names the game and says
    /// what was changed or left out, if anything. An error comes from the output.
    pub fn push(&mut self, game: &Game) -> io::Result<Option<String>> {
        self.number += 1;
        self.encoded.clear();
        if self.report.games > 0 {
            self.encoded.push(b'\n');
        }
        let missing = match pgn::write_game_partly(game, &mut self.encoded) {
            Ok(missing) => {
                self.output.write_all(&self.encoded)?;
                self.report.games += 1;
                missing
                    .map(|reason| format!("{reason}, written without it"))
                    .or_else(|| {
                        let tag = game.tags().iter().find(|tag| tag.value.contains('\n'))?;
                        Some(format!(
                            "replaced a line break in PGN tag {} with a space",
                            tag.name
                        ))
                    })
            }
            Err(reason) => Some(format!("left out, because PGN cannot hold it: {reason}")),
        };
        let Some(missing) = missing else {
            return Ok(None);
        };
        let row = PgnGameRow::new(self.number, game);
        let line = format!(
            "game {} ({} - {}): {missing}",
            row.number, row.white, row.black
        );
        self.report.problems += 1;
        self.report
            .first_problem
            .get_or_insert_with(|| line.clone());
        Ok(Some(line))
    }

    /// Passes everything on that the output still holds and returns the totals.
    pub fn finish(mut self) -> io::Result<PgnExportReport> {
        self.output.flush()?;
        Ok(self.report)
    }
}

/// Writes all games of a collection to a new PGN file. A file that has the name already is kept,
/// and a damaged collection or a stopped export leaves none.
pub fn export_pgn(
    database: &mut Database,
    target: &Path,
    task: &PendingWrite,
) -> io::Result<PgnExportReport> {
    let target = absolute(target)?;
    if target.symlink_metadata().is_ok() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let (directory, file) = task.stage(&target, |directory| {
        let file = File::create_new(directory.file(&target)?)?;
        Ok((directory, file))
    })?;
    let has_locks = has_locks(&file)?;
    // A game that is being saved into a new file of this name must not overwrite the export.
    let lock = || match replace_alone(&target, has_locks) {
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
            let problem = "Another program is saving a file with this name. Try again.";
            Err(io::Error::other(problem))
        }
        alone => alone,
    };
    // What is in the way now would stop the export at its end. Where nothing is, a lock could only
    // disturb: another save that begins now, or this export, if a virus scanner still has it open at
    // the end.
    let found = lock_of(&target)?.symlink_metadata();
    if !found.is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
        drop(lock()?);
    }
    // A PGN file holds only the games.
    database.verify_games().map_err(io::Error::other)?;
    let mut output = BufWriter::new(file);
    let mut export = PgnExport::new(&mut output);
    for game in database.games().map_err(io::Error::other)? {
        task.check()?;
        export.push(&game.map_err(io::Error::other)?)?;
    }
    let report = export.finish()?;
    let file = Locked(output.into_inner()?);
    file.sync_all()?;
    let _alone = lock()?;
    drop(file);
    task.begin_publication()?;
    publish_new_alone(&directory.file(&target)?, &target)?;
    let synced = Folder::of(&target).and_then(|folder| folder.sync());
    synced.map_err(|error| {
        let problem = "The PGN file is complete, but a power cut could still undo it.";
        io::Error::new(error.kind(), format!("{problem} {error}"))
    })?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DatabaseWriter, StagingDirectory};
    use std::sync::atomic::Ordering;
    use std::{env, fs};
    use zobrist_core::game::{GameBuilder, Outcome};
    use zobrist_core::rules::ChessPosition;

    /// Nobody waits for a large export that nothing can come of.
    #[test]
    fn an_export_reads_no_game_while_a_lock_is_in_its_way() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("locked-export.pgn"))?;
        let [source, target, lock] =
            ["source", "games.pgn", ".games.pgn.zobrist-lock"].map(|name| root.0.join(name));
        let mut writer = DatabaseWriter::create(&source)?;
        let game = GameBuilder::new(Vec::new(), ChessPosition::default());
        writer.push(&game.finish(Outcome::Unknown))?;
        writer.finish()?;
        let mut database = Database::open(&source).map_err(io::Error::other)?;
        let opened = database.source.bytes_read.load(Ordering::Relaxed);
        let mut refused = |said: &str| {
            let error = export_pgn(&mut database, &target, &PendingWrite::default()).unwrap_err();
            assert!(error.to_string().contains(said), "{error}");
            assert_eq!(database.source.bytes_read.load(Ordering::Relaxed), opened);
        };
        let save = replace_alone(&target, true)?;
        refused("Another program is saving a file with this name.");
        drop(save);
        fs::write(&lock, "my notes")?;
        refused("is in the way");
        fs::remove_file(&lock)?;
        export_pgn(&mut database, &target, &PendingWrite::default())?;
        assert_eq!(fs::read_dir(&root.0)?.count(), 2);
        Ok(())
    }
}
