//! Create collections and append games to them.
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead as _, Seek as _};
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use zobrist_core::game::Game;
use zobrist_core::pgn::Entry;

use crate::codec::{self, Decoder, Dictionary, Location};
#[cfg(unix)]
use crate::pgn_file::is_alone;
use crate::query::PAGE_SIZE;
use crate::storage::{BLOCK, NEWEST, PARTS, PLACE, PLACES, Source, StoredSegment, VALUES};
use crate::unused::{self, Unused};
use crate::writer::{Exchange, Growth, publish_new, stage};
use crate::{
    Condition, Database, DatabaseId, DatabaseWriter, Folder, GameQuery, Locked, Name, OpenError,
    PendingWrite, PgnBatch, PgnGameRow, PgnWriteConflict, StagingDirectory, VERSION,
};

impl Database {
    /// Volume and file number of the snapshot, even after its path has been reused.
    pub fn file_identity(&self) -> io::Result<[u64; 2]> {
        file_identity(&self.source.file)
    }
}

#[cfg(windows)]
pub(super) fn file_identity(file: &File) -> io::Result<[u64; 2]> {
    let info = winapi_util::file::information(file)?;
    Ok([info.volume_serial_number(), info.file_index()])
}

#[cfg(unix)]
pub(super) fn file_identity(file: &File) -> io::Result<[u64; 2]> {
    use std::os::unix::fs::MetadataExt as _;
    let info = file.metadata()?;
    Ok([info.dev(), info.ino()])
}

/// A game published in a collection. A directory sync warning must never prompt a second write.
#[derive(Debug)]
pub struct StoredGame {
    /// One-based number of the game.
    pub number: u64,
    /// The database that holds the game.
    pub database: DatabaseId,
    /// The game is visible, but it could not be flushed to disk.
    pub sync_error: Option<io::Error>,
}

/// Append one game to an existing collection and report publication and durability.
/// Open databases remain snapshots. Reopen the path to see the new game and indexes.
/// In a damaged collection the game is refused as [`io::ErrorKind::InvalidData`] if it could not be
/// opened or listed afterwards. The file then stays as it was, and trying again does not help. The
/// player needs a backup or a new collection.
/// Another program can save at the same moment, see [the limits](crate#two-saves-at-once).
pub fn append_database_game(path: &Path, game: &Game) -> io::Result<StoredGame> {
    append_game(path, None, game)
}

/// As for [`append_database_game`], but only while the path names this `database`.
pub fn append_database_game_to(
    path: &Path,
    database: DatabaseId,
    game: &Game,
) -> io::Result<StoredGame> {
    append_game(path, Some(database), game)
}

fn append_game(path: &Path, expected: Option<DatabaseId>, game: &Game) -> io::Result<StoredGame> {
    let path = std::path::absolute(path)?;
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let task = PendingWrite::default();
    let mut addition = Addition::to(&path, expected, &task)?;
    let number = addition.earlier.game_count() + 1;
    let database = addition.earlier.id();
    addition.growth.push(game)?;
    let sync_error = addition.finish(&task, 1, |added| added == game, |_| Ok(()))?;
    Ok(StoredGame {
        number,
        database,
        sync_error,
    })
}

/// Replaces the game with this number, but only while the path names this `database` and it holds
/// `held` there. Otherwise it refuses with [`PgnWriteConflict::OtherDatabase`] or
/// [`PgnWriteConflict::GameChanged`]. All other games keep their numbers. Open databases remain
/// snapshots, as after an append.
/// Another program can save at the same moment, see [the limits](crate#two-saves-at-once).
pub fn replace_database_game(
    path: &Path,
    database: DatabaseId,
    number: NonZeroU64,
    game: &Game,
    held: &Game,
) -> io::Result<StoredGame> {
    let path = std::path::absolute(path)?;
    if !fs::symlink_metadata(&path)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let task = PendingWrite::default();
    let addition = Addition::begin(&path, &task, |collection| {
        // This is the file that will be written or replaced, whatever the path names by now.
        if collection.id() != database {
            return Err(PgnWriteConflict::OtherDatabase.into());
        }
        match Exchange::new(collection, number, game)? {
            Some((exchange, stored)) if stored == *held => Ok(Some(exchange)),
            _ => Err(PgnWriteConflict::GameChanged.into()),
        }
    })?;
    let sync_error = addition.finish(&task, 0, |replaced| replaced == game, |_| Ok(()))?;
    Ok(StoredGame {
        number: number.get(),
        database,
        sync_error,
    })
}

/// Games that are being added to a collection, or one that takes the place of another. They go
/// behind the others in its own file, or into a file that replaces it.
struct Addition {
    path: PathBuf,
    earlier: Database,
    exchange: Option<Exchange>,
    /// The texts that the new file leaves out.
    unused: Unused,
    growth: Growth,
    replacement: Option<Replacement>,
    unpublished: Unpublished,
    /// The locked file, if the games go into it. It is the last field, so that nobody else writes
    /// there before the unpublished bytes are gone.
    _alone: Option<Locked>,
}

/// The unfinished file, and what the file that it replaces must still look like then.
pub(super) struct Replacement {
    folder: Folder,
    staging: Arc<StagingDirectory>,
    pub source: Locked,
    original: fs::Metadata,
}

impl Replacement {
    /// Starts to replace the collection in this open file, which looked like this before anything
    /// was read from it. Returns also the empty file for the new one.
    pub(super) fn of(
        path: &Path,
        (source, original): (Locked, fs::Metadata),
        task: &PendingWrite,
    ) -> io::Result<(Self, File)> {
        let folder = Folder::of(path)?;
        let (staging, file) = stage(path, task)?;
        let replacement = Self {
            folder,
            staging,
            source,
            original,
        };
        Ok((replacement, file))
    }

    /// Replaces the collection unless its file has changed since. Returns whether flushing the
    /// folder failed.
    pub(super) fn publish(
        self,
        path: &Path,
        mut written: Database,
        task: &PendingWrite,
        remember: impl FnOnce(&mut Database) -> io::Result<()>,
    ) -> io::Result<Option<io::Error>> {
        written.publish()?;
        let prepared = self.staging.file(path)?;
        fs::set_permissions(&prepared, self.original.permissions())?;
        written.source.file.sync_all()?;
        task.begin_publication()?;
        remember(&mut written)?;
        drop(written);
        publish_replacement(path, &self.staging, &prepared, &self.source, &self.original)?;
        Ok(self.folder.sync().err())
    }
}

/// Removes what was written behind the collection in its file, unless that was published.
struct Unpublished(Option<(Arc<Source>, u64)>);

impl Drop for Unpublished {
    fn drop(&mut self) {
        if let Some((source, end)) = self.0.take() {
            source.file.set_len(end).ok();
        }
    }
}

impl Addition {
    /// Starts to add games, but only to the `expected` database if there is one.
    fn to(path: &Path, expected: Option<DatabaseId>, task: &PendingWrite) -> io::Result<Self> {
        Self::begin(path, task, |collection| {
            // This is the file that will be written or replaced, whatever the path names by now.
            if expected.is_some_and(|database| database != collection.id()) {
                return Err(changed_collection());
            }
            Ok(None)
        })
    }

    /// Opens the collection for writing and then asks which of its games to exchange.
    fn begin(
        path: &Path,
        task: &PendingWrite,
        exchange: impl Fn(&Database) -> io::Result<Option<Exchange>>,
    ) -> io::Result<Self> {
        // The file is written in its own folder, so a link to it stays one.
        let linked = path
            .is_symlink()
            .then(|| crate::pgn_file::resolve_file(path))
            .transpose()?;
        let path = linked.as_deref().unwrap_or(path);
        let mut alone = open_alone(path)?;
        let (source, earlier, mut exchange, unused) = loop {
            let (source, can_grow) = match alone.take() {
                Some((file, can_grow)) => {
                    (file.metadata().map(|original| (file, original))?, can_grow)
                }
                None => (open_to_replace(path)?, false),
            };
            let earlier = Database::from_file(source.0.try_clone()?).map_err(io::Error::other)?;
            let exchange = exchange(&earlier)?;
            let earlier = match &exchange {
                Some(exchange) => earlier.indexed_before(exchange.game)?,
                None => earlier,
            };
            let grows = can_grow && !Growth::is_wasteful(&earlier, exchange.as_ref());
            let unused = if grows && !Growth::forgets(&earlier, exchange.as_ref()) {
                None
            } else {
                match Unused::of(&earlier, exchange.as_ref()).map_err(OpenError::from) {
                    // The player can still save a game in a collection with a damaged one.
                    Err(OpenError::Damaged) if grows => None,
                    unused => Some(unused.map_err(OpenError::into_io)?),
                }
            };
            // While Windows has the file open for writing, the desktop's readers cannot open it. To
            // replace it, this needs only to read it.
            if !(cfg!(windows) && can_grow && unused.is_some()) {
                break (source, earlier, exchange, unused);
            }
        };
        let Some(unused) = unused else {
            // The save that gave this file its name can have ended before the disk knew the name.
            match Folder::of(path) {
                // Only somebody who may open the folder can make up for that.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
                folder => folder?.sync()?,
            }
            // A save that writes a new file does this when it makes its own folder.
            StagingDirectory::sweep(path);
            let end = earlier.end()?;
            // After an interrupted save, extend repairs the header or cuts off a tail.
            // Truncating back to end cannot undo either. Check for damage before that repair.
            let mut named = [0; 16];
            earlier.source.read(&mut named, NEWEST)?;
            if source.1.len() != end || named != earlier.place.bytes() {
                earlier.verify_saves().map_err(OpenError::into_io)?;
            }
            let unpublished = Unpublished(Some((Arc::clone(&earlier.source), end)));
            return Ok(Self {
                path: path.to_owned(),
                growth: Growth::extend(&earlier, exchange.as_mut())?,
                earlier,
                exchange,
                unused: Unused::default(),
                replacement: None,
                unpublished,
                _alone: Some(source.0),
            });
        };
        let (replacement, file) = Replacement::of(path, source, task)?;
        let saves = earlier.kept_saves(VERSION)?;
        let growth = Growth::rewrite(&earlier, &saves, exchange.as_mut(), &unused, file, task)?;
        Ok(Self {
            path: path.to_owned(),
            growth,
            earlier,
            exchange,
            unused,
            replacement: Some(replacement),
            unpublished: Unpublished(None),
            _alone: None,
        })
    }

    /// Ends without a new game. The save that added the earlier ones can have been stopped before
    /// the disk had them. In the same file the start has made up for that, and otherwise the new
    /// file does.
    fn finish_without_games(self, task: &PendingWrite) -> io::Result<()> {
        if self.replacement.is_none() {
            return check_place(&self.earlier, &self.path);
        }
        let sync_error = self.finish(task, 0, |_| false, |_| Ok(()))?;
        sync_error.map_or(Ok(()), Err)
    }

    /// Publishes the new games once they and the earlier ones have been read back. A game that
    /// takes the place of another one is expected before those that were added. The owner can
    /// remember the complete collection before its file shows them. Returns why flushing the file
    /// failed, if it did.
    fn finish(
        mut self,
        task: &PendingWrite,
        added: u64,
        expected: impl FnMut(&Game) -> bool,
        remember: impl FnOnce(&mut Database) -> io::Result<()>,
    ) -> io::Result<Option<io::Error>> {
        let mut written = self.growth.finish(&self.path, task)?;
        let exchange = self.exchange.as_ref();
        verify_growth(
            &self.earlier,
            &written,
            exchange,
            &self.unused,
            added,
            expected,
        )?;
        if let Some(replacement) = self.replacement {
            return replacement.publish(&self.path, written, task, remember);
        }
        written.source.file.sync_data()?;
        task.begin_publication()?;
        remember(&mut written)?;
        self.unpublished.0 = None;
        written.publish()?;
        check_place(&written, &self.path)?;
        Ok(written.source.file.sync_data().err())
    }
}

/// What Windows says when another program has the file open and that does not allow this.
#[cfg(windows)]
const SHARING_VIOLATION: i32 = 32;

/// Opens the collection for writing, and tells whether its file can be changed in place. No other
/// save can change or replace it while the file is open. Returns nothing if Windows has readers that
/// prevent this, or if the file there has another name. Then [`open_to_replace`] can open it.
fn open_alone(path: &Path) -> io::Result<Option<(Locked, bool)>> {
    let mut options = File::options();
    options.read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const READ_AND_DELETE: u32 = 1 | 4;
        // A lock would stop the readers. Denying write access stops only other appends.
        match options.share_mode(READ_AND_DELETE).open(path) {
            Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => Ok(None),
            opened => {
                keep_alone(path, opened?).map(|(file, can_grow)| can_grow.then_some((file, true)))
            }
        }
    }
    #[cfg(unix)]
    keep_alone(path, options.open(path)?).map(Some)
}

/// Keeps other saves away from this file, which was opened at the path. Tells also whether it has
/// no other name, because the games under that one must stay as they are.
///
/// The lock has to be there before anything is read. The system can show the new times of a file
/// before its new bytes, so what somebody else saves just then need not show in the metadata.
fn keep_alone(path: &Path, file: File) -> io::Result<(Locked, bool)> {
    #[cfg(unix)]
    file.try_lock()?;
    let file = Locked(file);
    // Another save can have replaced the file before this one could lock it.
    if file_identity(&file)? != file_identity(&File::open(path)?)? {
        return Err(changed_collection());
    }
    let found = file.metadata()?;
    if found.permissions().readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    #[cfg(windows)]
    let names = winapi_util::file::information(&*file)?.number_of_links();
    #[cfg(unix)]
    let names = std::os::unix::fs::MetadataExt::nlink(&found);
    Ok((file, names == 1))
}

/// Opens a collection that a new file will replace. Returns also what it looks like now.
/// Fails with [`io::ErrorKind::WouldBlock`] while another save changes it in place.
pub(super) fn open_to_replace(path: &Path) -> io::Result<(Locked, fs::Metadata)> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(unix)]
    options.write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // The desktop's cached readers allow replacement but deny in-place writes.
        const READ_AND_DELETE: u32 = 1 | 4;
        options.share_mode(READ_AND_DELETE);
    }
    let opened = options.open(path);
    // Readers do not stop this. Another save that writes into the file does.
    #[cfg(windows)]
    let opened = opened.map_err(|error| match error.raw_os_error() {
        Some(SHARING_VIOLATION) => io::ErrorKind::WouldBlock.into(),
        _ => error,
    });
    let source = Locked(opened?);
    #[cfg(unix)]
    source.try_lock()?;
    let original = source.metadata()?;
    if original.permissions().readonly() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok((source, original))
}

/// Checks that a written collection holds the games of the `earlier` one unchanged and in place,
/// except for an exchanged one, followed by `added` games. Zeros have to be in place of the
/// `unused` texts. `expected` accepts the new games in order.
fn verify_growth(
    earlier: &Database,
    written: &Database,
    exchange: Option<&Exchange>,
    unused: &Unused,
    added: u64,
    mut expected: impl FnMut(&Game) -> bool,
) -> io::Result<()> {
    let unexpected = |problem: &str| io::Error::new(io::ErrorKind::InvalidData, problem);
    let lengths = earlier.state.lengths();
    let same_file = written.file_identity()? == earlier.file_identity()?;
    // The bytes that an exchange takes out of each part, and where those behind them lie now.
    let gone = exchange.map_or(lengths.map(|length| length..length), |exchange| {
        exchange.earlier.clone()
    });
    let behind: [u64; PARTS] = std::array::from_fn(|part| {
        gone[part].start + exchange.map_or(0, |exchange| exchange.bytes[part].len() as u64)
    });
    for (place, stored) in earlier.state.segments.iter().enumerate() {
        let moved = |part: usize, byte: u64| {
            if byte < gone[part].end {
                byte
            } else {
                behind[part] + (byte - gone[part].end)
            }
        };
        let copy = written.state.segments.get(place).filter(|copy| {
            let in_place = (0..PARTS).all(|part| {
                stored.segment.lengths[part] == 0
                    || copy.before[part] == moved(part, stored.before[part])
            });
            in_place
                && copy.segment.games == stored.segment.games
                && copy.segment.lengths == stored.segment.lengths
        });
        // What stays at its place in the same file was not written. Other copies need hardly any
        // unpacking.
        if let Some(copy) = copy
            && (same_file && copy.segment == stored.segment
                || same_blocks(earlier, stored, written, copy, unused)?)
        {
            continue;
        }
        for (part, gone) in gone.iter().enumerate() {
            let start = stored.before[part];
            let end = start + stored.segment.lengths[part];
            for bytes in [start..end.min(gone.start), start.max(gone.end)..end] {
                let position = moved(part, bytes.start);
                if !bytes.is_empty()
                    && !same_bytes(earlier, written, unused, part, bytes, position)?
                {
                    return Err(unexpected(
                        "The existing games did not read back unchanged.",
                    ));
                }
            }
        }
    }
    // Where the earlier games end in the parts of the written collection.
    let ends = std::array::from_fn(|part| behind[part] + (lengths[part] - gone[part].end));
    let count = earlier.game_count();
    let dictionary = Dictionary::of_added(written, earlier.state.values, lengths[VALUES])?;
    let decoder =
        |number, location| Decoder::with_dictionary(written, &dictionary, number, location);
    // Growth::finish opened this state with Database::at, just as open will once the header
    // names it. Keep the lookups independent of the writer's dictionary and offsets.
    let mut reader = written.clone();
    let mut rows = Vec::new();
    let mut check = |index, game: &Game| -> io::Result<()> {
        let number = NonZeroU64::MIN.saturating_add(index);
        // Check a replacement and both ends of a batch directly as well.
        if (index <= count || number.get() == written.game_count())
            && reader.game(number).map_err(OpenError::into_io)?.as_ref() != Some(game)
        {
            return Err(codec::damaged());
        }
        verify_row(written, number, game, &mut rows)?;
        if !expected(game) {
            return Err(unexpected("The new game did not read back unchanged."));
        }
        Ok(())
    };
    if let Some(exchange) = exchange {
        let starts = std::array::from_fn(|part| exchange.earlier[part].start);
        let end = std::array::from_fn(|part| starts[part] + exchange.bytes[part].len() as u64);
        let mut decoder = decoder(exchange.game, Location::after(starts))?;
        let game = decoder.next_game()?.ok_or_else(codec::damaged)?;
        check(exchange.game, &game)?;
        if decoder.location() != Location::after(end) {
            return Err(unexpected("The new game did not read back unchanged."));
        }
    }
    // The names and values of an exchanged game lie behind the others and belong to no other game.
    let appended = decoder(count, Location::after(ends))?;
    if count.checked_add(added) != Some(written.game_count())
        || dictionary.values() as u64 != written.state.values
    {
        return Err(unexpected("The new game did not read back unchanged."));
    }
    verify_appended(earlier, written, appended, check)?;
    unused.verify(written)
}

/// For each game, walk exactly the path of `Database::game` from `near`. Games starting
/// at the same place share the skips. Compare all three positions with the decoder
/// that actually reads the game, so a skip that lands elsewhere refuses the save.
fn verify_appended(
    earlier: &Database,
    written: &Database,
    mut direct: Decoder<'_>,
    mut check: impl FnMut(u64, &Game) -> io::Result<()>,
) -> io::Result<()> {
    let count = earlier.game_count();
    let batch = written.game_count() - count > 1;
    if batch {
        verify_values(written, earlier.state.values, &mut direct)?;
    }
    let mut walk = None;
    for index in count..written.game_count() {
        if batch {
            let near = written.near(index);
            if walk.as_ref().is_none_or(|(from, _)| *from != near) {
                let mut decoder = Decoder::for_few_games(written, near.0, near.1)?;
                for _ in near.0..index {
                    decoder.skip_stored_game()?;
                }
                walk = Some((near, decoder));
            }
            let (_, decoder) = walk.as_mut().ok_or_else(codec::damaged)?;
            if decoder.location() != direct.location() {
                return Err(codec::damaged());
            }
            decoder.skip_stored_game()?;
        }
        let game = direct.next_game()?.ok_or_else(codec::damaged)?;
        check(index, &game)?;
    }
    direct.check_end()
}

/// The encoder gives the batch its own tag values. Check every one by number in
/// file order, once even when many games share it.
fn verify_values(written: &Database, mut first: u64, direct: &mut Decoder<'_>) -> io::Result<()> {
    let end = written.state.values;
    let mut check = |number, value: &[u8]| {
        let index = usize::try_from(number).map_err(|_| codec::damaged())?;
        if direct.value(index)?.as_bytes() != value {
            return Err(codec::damaged());
        }
        Ok(())
    };
    if let Some(index) = &written.index {
        let mut reader = written.reader(VALUES, 0)?;
        index.visit_values(&mut reader, first..index.covered.values, &mut check)?;
        first = first.max(index.covered.values);
    }
    if first < end {
        let mut reader = Decoder::for_few_games(written, 0, Location::default())?;
        for number in first..end {
            let value = usize::try_from(number).map_err(|_| codec::damaged())?;
            check(number, reader.value(value)?.as_bytes())?;
        }
    }
    Ok(())
}

fn verify_row(
    written: &Database,
    number: NonZeroU64,
    game: &Game,
    rows: &mut Vec<PgnGameRow>,
) -> io::Result<()> {
    // Games in a batch share a page. Its rows can depend on other games on the same page.
    let index = usize::try_from(number.get() - 1).map_err(|_| codec::damaged())?;
    let offset = index % PAGE_SIZE;
    if rows
        .get(offset)
        .is_none_or(|row| row.number != number.get())
    {
        let page = NonZeroUsize::new(index / PAGE_SIZE + 1);
        *rows = Database {
            indexes: Arc::default(),
            ..written.clone()
        }
        .query(&GameQuery::default(), page)
        .map_err(OpenError::into_io)?
        .rows;
    }
    if rows.get(offset) != Some(&PgnGameRow::new(number.get(), game)) {
        return Err(codec::damaged());
    }
    Ok(())
}

/// Whether the copy of a segment holds the same blocks. Those with an unused text have to hold zeros
/// in its place.
fn same_blocks(
    earlier: &Database,
    stored: &StoredSegment,
    written: &Database,
    copy: &StoredSegment,
    unused: &Unused,
) -> io::Result<bool> {
    let texts = unused.within(stored);
    let same_packed = |numbers| stored.same_packed(&earlier.source, copy, &written.source, numbers);
    let [mut expected, mut found] = [Vec::new(), Vec::new()];
    let mut next = 0;
    for number in unused::blocks(&texts) {
        let start = (number * BLOCK) as u64;
        stored.block(&earlier.source, start, &mut expected)?;
        unused::clear(&texts, start, &mut expected);
        copy.block(&written.source, start, &mut found)?;
        if found != expected || !same_packed(next..number)? {
            return Ok(false);
        }
        next = number + 1;
    }
    same_packed(next..stored.blocks.count())
}

/// Whether these bytes of a part lie in the written collection from this position on, with zeros
/// in place of the unused texts.
fn same_bytes(
    earlier: &Database,
    written: &Database,
    unused: &Unused,
    part: usize,
    range: Range<u64>,
    position: u64,
) -> io::Result<bool> {
    let mut left = range.end - range.start;
    let mut stored = earlier.reader(part, range.start)?;
    let mut copied = written.reader(part, position)?;
    let mut expected = Vec::new();
    while left > 0 {
        let bytes = stored.fill_buf()?;
        let copy = copied.fill_buf()?;
        let count = bytes.len().min(copy.len());
        let count = usize::try_from(left).map_or(count, |left| left.min(count));
        expected.clear();
        expected.extend_from_slice(&bytes[..count]);
        unused.clear(part, stored.position, &mut expected);
        if count == 0 || expected != copied.fill_buf()?[..count] {
            return Ok(false);
        }
        stored.consume(count);
        copied.consume(count);
        left -= count as u64;
    }
    Ok(true)
}

/// Names a game by the value of one tag. The first of these tags that a game has decides, and its
/// function reads the key from the value.
#[derive(Clone, Copy, Debug)]
pub struct GameKey(pub &'static [(&'static str, ReadKey)]);

type ReadKey = fn(&str) -> Option<Cow<'_, str>>;

impl GameKey {
    /// The key of this game, if it has one.
    #[must_use]
    pub fn of(self, game: &Game) -> Option<String> {
        let (value, read) = self
            .0
            .iter()
            .find_map(|(name, read)| Some((game.tag(name)?, read)))?;
        read(value).map(Cow::into_owned)
    }
}

impl Database {
    /// Those of these keys that a game of the collection has.
    fn known_keys(
        &self,
        key: GameKey,
        wanted: &HashSet<&str>,
        task: &PendingWrite,
    ) -> io::Result<HashSet<String>> {
        // A value can stand in several tags, and each tag reads it in its own way.
        let mut named = HashMap::new();
        codec::visit_values(self, |index, value| {
            if index.is_multiple_of(TAGS_BETWEEN_CHECKS) {
                task.check()?;
            }
            for (place, (_, read)) in key.0.iter().enumerate() {
                if let Some(name) = read(value).filter(|name| wanted.contains(name.as_ref())) {
                    named.insert((place, index), name.into_owned());
                }
            }
            Ok(())
        })?;
        let mut known = HashSet::new();
        if named.is_empty() {
            return Ok(known);
        }
        let mut read = 0_u64;
        codec::visit_tags(self, |tags| {
            read += 1;
            if read.is_multiple_of(TAGS_BETWEEN_CHECKS) {
                task.check()?;
            }
            let tag = key.0.iter().enumerate().find_map(|(place, (name, _))| {
                let &(_, _, value) = tags.iter().find(|(_, tag, _)| tag == name)?;
                Some((place, value))
            });
            known.extend(tag.and_then(|tag| named.get(&tag)).cloned());
            Ok(())
        })?;
        Ok(known)
    }
}

/// How many values or games are read before the player's wish to cancel is noticed.
const TAGS_BETWEEN_CHECKS: u64 = 1024;

/// Adds games of other collections or files to an existing collection in one write, behind the
/// games that it has. A game is skipped if the collection already holds it with the same tags,
/// moves and comments. Without a new game the collection stays as it is.
/// Another program can save at the same moment, see [the limits](crate#two-saves-at-once).
pub fn copy_games(games: &[Game], target: &Path, task: &PendingWrite) -> io::Result<AddedGames> {
    let mut addition = Addition::to(&std::path::absolute(target)?, None, task)?;
    let mut added = Vec::new();
    for game in games {
        if !added.contains(&game) {
            added.push(game);
        }
    }
    let held = addition.earlier.held_among(&added, task);
    let held = held.map_err(|error| {
        if let OpenError::Read(error) = error {
            error
        } else {
            io::Error::other(error)
        }
    })?;
    added.retain(|game| !held.contains(game));
    for game in &added {
        addition.growth.push(game)?;
    }
    let report = AddedGames {
        added: added.len() as u64,
        skipped: (games.len() - added.len()) as u64,
        left_out: 0,
    };
    if added.is_empty() {
        addition.finish_without_games(task)?;
        return Ok(report);
    }
    let mut added = added.into_iter();
    let expected = |game: &Game| added.next() == Some(game);
    let sync_error = addition.finish(task, report.added, expected, |_| Ok(()))?;
    sync_error.map_or(Ok(report), Err)
}

impl Database {
    /// Those of the games that the collection holds with the same tags, moves and comments.
    fn held_among<'a>(
        &self,
        games: &[&'a Game],
        task: &PendingWrite,
    ) -> Result<Vec<&'a Game>, OpenError> {
        // Many exercises have no names, so games with the same ones share one look at the others.
        let mut by_names: HashMap<_, Vec<_>> = HashMap::new();
        for &game in games {
            let row = PgnGameRow::new(0, game);
            let names = [row.white, row.black, row.event];
            by_names.entry(names).or_default().push(game);
        }
        let mut held = Vec::new();
        for ([white, black, event], games) in by_names {
            let same_names = self.game_test(&[
                Condition::White(Name::Whole(white)),
                Condition::Black(Name::Whole(black)),
                Condition::Event(Name::Whole(event)),
            ])?;
            let numbers = self.numbers(&same_names)?;
            held.extend(self.read_shares(&numbers, |reader, number| {
                task.check()?;
                let stored = reader.annotated_at(number - 1)?.next_game()?;
                let mut games = games.iter().copied();
                Ok(games.find(|game| stored.as_ref() == Some(game)))
            })?);
        }
        Ok(held)
    }
}

/// What was added to a native collection.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AddedGames {
    /// Games appended after the games the collection already had.
    pub added: u64,
    /// Games that the collection or an earlier added game already had.
    pub skipped: u64,
    /// Games that could not be read completely.
    pub left_out: u64,
}

impl PgnBatch {
    /// Adds the new games of the batch to a native collection in one staged write.
    /// A game of the batch is skipped when the collection or an earlier game of the batch has its
    /// key, and left out when it cannot be read completely.
    /// The target must hold the `expected` database, in whatever file, or be absent for a new one.
    /// The owner records the complete collection before its file shows the new games. Without
    /// a new game it records nothing and the collection stays as it is.
    /// If the owner refuses, no game changes. Bytes that an interrupted save has left behind the
    /// published ones may be gone.
    /// Another program can save at the same moment, see [the limits](crate#two-saves-at-once).
    pub fn add_new_to_database(
        mut self,
        target: &Path,
        expected: Option<DatabaseId>,
        key: GameKey,
        remember: impl FnOnce(&mut Database) -> io::Result<()>,
    ) -> io::Result<AddedGames> {
        let games = self.games.ok_or_else(crate::pgn_file::failed_write)?;
        let mut report = AddedGames::default();
        if games == 0 {
            return Ok(report);
        }
        let task = Arc::clone(&self.write);
        task.check()?;
        let path = std::path::absolute(target)?;
        let mut names = Vec::new();
        let mut read = 0;
        self.read_games(|game| {
            task.check()?;
            read += 1;
            names.push(match game {
                Some(game) => Some(key.of(&game).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "A downloaded game does not say which game it is.",
                    )
                })?),
                None => None,
            });
            Ok(())
        })?;
        if read != games {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The downloaded games could not be read back one by one.",
            ));
        }
        let mut seen;
        let mut target = if let Some(database) = expected {
            let addition = Addition::to(&path, Some(database), &task)?;
            let wanted = names.iter().flatten().map(String::as_str).collect();
            seen = addition.earlier.known_keys(key, &wanted, &task)?;
            Target::Existing(Box::new(addition))
        } else {
            seen = HashSet::new();
            Target::New(Box::new(DatabaseWriter::create_for_task(&path, &task)?))
        };

        let mut added = Vec::new();
        let mut names = names.into_iter();
        self.read_games(|game| {
            task.check()?;
            let (Some(game), Some(name)) = (game, names.next().flatten()) else {
                report.left_out += 1;
                return Ok(());
            };
            if seen.insert(name.clone()) {
                match &mut target {
                    Target::Existing(addition) => addition.growth.push(&game)?,
                    Target::New(writer) => writer.push(&game)?,
                }
                added.push(name);
            } else {
                report.skipped += 1;
            }
            Ok(())
        })?;
        report.added = added.len() as u64;
        if added.is_empty() {
            if let Target::Existing(addition) = target {
                addition.finish_without_games(&task)?;
            }
            return Ok(report);
        }
        match target {
            Target::Existing(addition) => {
                let mut names = added.iter();
                let expected = |game: &Game| key.of(game).as_ref() == names.next();
                let sync_error = addition.finish(&task, report.added, expected, remember)?;
                sync_error.map_or(Ok(report), Err)
            }
            Target::New(mut writer) => {
                let folder = Folder::of(&path)?;
                let prepared = writer.complete(&task)?;
                task.begin_publication()?;
                remember(&mut Database::open(&prepared).map_err(io::Error::other)?)?;
                publish_new(&prepared, &path)?;
                drop(writer);
                folder.sync()?;
                Ok(report)
            }
        }
    }
}

impl PgnBatch {
    /// Passes on the games in order, or nothing for one that cannot be read completely.
    fn read_games(
        &mut self,
        mut visit: impl FnMut(Option<Box<Game>>) -> io::Result<()>,
    ) -> io::Result<()> {
        self.file.rewind()?;
        crate::read_pgn_entries(
            &self.file,
            |error| error,
            |entry| match entry {
                Entry::Game { game, problem, .. } => visit(problem.is_none().then_some(game)),
                Entry::StrayText { .. } => Ok(()),
            },
        )
    }
}

/// Where the games of a batch go.
enum Target {
    Existing(Box<Addition>),
    New(Box<DatabaseWriter>),
}

fn publish_replacement(
    path: &Path,
    staging: &StagingDirectory,
    prepared: &Path,
    source: &File,
    original: &fs::Metadata,
) -> io::Result<()> {
    // Check the path under the lock in case another append already published a longer collection.
    #[cfg(not(windows))]
    source.try_lock()?;
    #[cfg(windows)]
    let _alone = replace_alone(path, true)?;
    #[cfg(windows)]
    {
        // A replacement may have the same size and timestamps, but its header names another state.
        #[expect(clippy::cast_possible_truncation, reason = "The header has 28 bytes.")]
        const HEADER: usize = crate::storage::HEADER as usize;
        let header = |mut file: &File| {
            file.rewind()?;
            crate::read_bytes::<HEADER>(&mut file)
        };
        if header(source)? != header(&File::open(path)?)? {
            return Err(changed_collection());
        }
    }
    if !is_unchanged(path, source, original)? {
        return Err(changed_collection());
    }
    match take_place(staging, prepared, path, original)? {
        Some(true) => Ok(()),
        Some(false) => Err(changed_collection()),
        None => fs::rename(prepared, path),
    }
}

/// Whether the path still names this open file, and nobody has written into it since its metadata was
/// read. Where files cannot be exchanged, this is the last look before a rename over the path.
pub(super) fn is_unchanged(path: &Path, file: &File, original: &fs::Metadata) -> io::Result<bool> {
    let now = fs::symlink_metadata(path)?;
    if !now.is_file()
        || now.len() != original.len()
        || now.modified()? != original.modified()?
        || now.created().ok() != original.created().ok()
        || now.permissions() != original.permissions()
    {
        return Ok(false);
    }
    #[cfg(windows)]
    let named = file_identity(&File::open(path)?)?;
    #[cfg(unix)]
    let named = {
        use std::os::unix::fs::MetadataExt as _;
        if (now.ctime(), now.ctime_nsec()) != (original.ctime(), original.ctime_nsec()) {
            return Ok(false);
        }
        [now.dev(), now.ino()]
    };
    Ok(named == file_identity(file)?)
}

/// Puts the prepared file in the place of the original one. What another program has saved there
/// since the last check goes back to its place, and then this returns `false`. Where two files
/// cannot be exchanged, it does nothing and returns `None`. A rename has to follow, and that
/// overwrites what a program without this library has saved there since the last check.
#[cfg(target_os = "linux")]
pub(super) fn take_place(
    staging: &StagingDirectory,
    prepared: &Path,
    path: &Path,
    original: &fs::Metadata,
) -> io::Result<Option<bool>> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let exchange = || renameat_with(CWD, prepared, CWD, path, RenameFlags::EXCHANGE);
    take_place_by(staging, prepared, original, exchange)
}

/// As for [`take_place`]. Tests can let the exchange fail or save something before it.
#[cfg(target_os = "linux")]
fn take_place_by(
    staging: &StagingDirectory,
    prepared: &Path,
    original: &fs::Metadata,
    mut exchange: impl FnMut() -> rustix::io::Result<()>,
) -> io::Result<Option<bool>> {
    use rustix::io::Errno;
    use std::os::unix::fs::MetadataExt as _;
    let identity = |file: &fs::Metadata| (file.dev(), file.ino());
    // The exchange itself can set the time of the last change to the metadata, so that is left out.
    let version = |file: &fs::Metadata| {
        let modified = (file.mtime(), file.mtime_nsec());
        (identity(file), file.len(), modified)
    };
    // No other append may write into the new file while it can still be taken back. Where files
    // cannot be locked, there are no such appends.
    let new = Locked(File::options().read(true).write(true).open(prepared)?);
    new.try_lock().ok();
    let prepared_as = new.metadata()?;
    let mut placed = version(&prepared_as);
    // From here on the folder can hold the only copy of what another program saved.
    staging.keep_others([&prepared_as, original])?;
    match exchange() {
        // Network folders and some drives cannot exchange two files.
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
            staging.keep_nothing();
            return Ok(None);
        }
        // Another program has removed the file.
        Err(Errno::NOENT) => return Ok(Some(false)),
        exchanged => exchanged?,
    }
    let replaced = (|| {
        let mut taken = fs::symlink_metadata(prepared)?;
        if version(&taken) == version(original) {
            return Ok(Some(true));
        }
        loop {
            exchange()?;
            let back = fs::symlink_metadata(prepared)?;
            if version(&back) == placed {
                return Ok(Some(false));
            }
            // Something newer was saved there in between, or written into the file that was there, so
            // that goes back instead.
            placed = version(&taken);
            taken = back;
        }
    })();
    match &replaced {
        Ok(_) => staging.keep_nothing(),
        Err(_) => staging.keep(),
    }
    replaced.map_err(|error: io::Error| {
        let kept = prepared.display();
        io::Error::new(
            error.kind(),
            format!("{error}. The file that was there before is now {kept}."),
        )
    })
}

/// Leaves it to the rename. macOS can exchange two files too. But if anything opens the file at that
/// moment, its name can go on opening the earlier one, and it can seem to be missing. A rename does
/// neither.
#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "Where a save can take the place of the file, it can fail at it."
)]
pub(super) fn take_place(
    _staging: &StagingDirectory,
    _prepared: &Path,
    _path: &Path,
    _original: &fs::Metadata,
) -> io::Result<Option<bool>> {
    Ok(None)
}

/// Keeps other saves away from a file that is being replaced. It is an empty file beside that one,
/// or a folder on a drive without locks, and is removed in the end.
pub(super) struct ReplaceLock {
    path: PathBuf,
    file: Option<Locked>,
    /// Inside the folder: one whose name only this save knows.
    own: PathBuf,
}

impl Drop for ReplaceLock {
    /// Somebody can have written into the lock by now, or moved it away, so that its name belongs to
    /// another save. Then it stays. Only what happens right before the removal goes unnoticed.
    fn drop(&mut self) {
        let Some(file) = self.file.take() else {
            // The folder of another save does not have this one.
            if fs::remove_dir(&self.own).is_ok() {
                fs::remove_dir(&self.path).ok();
            }
            return;
        };
        // Whoever has opened the file by now finds out that it has lost its name.
        #[cfg(unix)]
        let is_own = fs::symlink_metadata(&self.path).and_then(|now| {
            use std::os::unix::fs::MetadataExt as _;
            Ok(now.len() == 0 && [now.dev(), now.ino()] == file_identity(&file)?)
        });
        // Windows has removed a new file when it is closed, but not one that was there before. It does
        // not remove a file that another save has open.
        #[cfg(windows)]
        let is_own = {
            drop(file);
            is_empty_file(&self.path)
        };
        if is_own.unwrap_or(false) {
            fs::remove_file(&self.path).ok();
        }
    }
}

fn is_empty_file(path: &Path) -> io::Result<bool> {
    let found = fs::symlink_metadata(path)?;
    Ok(found.is_file() && found.len() == 0)
}

/// Whether this is what a save can have left: an empty file, or a folder with nothing but empty
/// folders. Those of another user can be closed to this one, and then nobody can tell them from
/// empty ones.
fn is_left_by_a_save(lock: &Path) -> io::Result<bool> {
    let look_into = |folder: &Path| match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(None),
        inside => inside.map(Some),
    };
    let found = fs::symlink_metadata(lock)?;
    if !found.is_dir() {
        return Ok(found.is_file() && found.len() == 0);
    }
    for inside in look_into(lock)?.into_iter().flatten() {
        let inside = inside?;
        if !inside.file_type()?.is_dir() {
            return Ok(false);
        }
        // While a save removes the folder, reading it can fail. That says nothing about what is in it.
        if let Some(further) = look_into(&inside.path())?.into_iter().flatten().next() {
            further?;
            return Ok(false);
        }
    }
    Ok(true)
}

/// Explains why nothing was saved. The player may delete only what a save can have left.
fn in_the_way(lock: &Path) -> io::Error {
    let advice = match is_left_by_a_save(lock) {
        // The other save has removed it since the first look. The next one can already have put a
        // file in the place of the folder.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return io::ErrorKind::WouldBlock.into();
        }
        // So has Windows if it denies the look and the folder lists its files. Otherwise the look would
        // have found the name there.
        Err(error) if is_denied_by_windows(&error) && lists_its_files(lock) => {
            return io::ErrorKind::WouldBlock.into();
        }
        Ok(true) => {
            "Another program is saving this file, or a stopped one has left it. If no other program \
             is saving, delete it and try again."
        }
        Ok(false) | Err(_) => {
            "A save needs this name for a moment. Move or rename what is there, and try again."
        }
    };
    io::Error::other(format!(
        "Nothing was saved, because {} is in the way. Your file manager may hide it, because its \
         name begins with a dot. {advice}",
        lock.display()
    ))
}

/// When a save has just ended, Windows denies all access to its lock until it has deleted it. It says
/// the same about a file or folder for which this user has no right.
fn is_denied_by_windows(error: &io::Error) -> bool {
    cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied
}

fn lists_its_files(file: &Path) -> bool {
    file.parent()
        .is_some_and(|folder| folder.read_dir().is_ok())
}

/// Creates the file of a lock.
fn create_lock(new: &fs::OpenOptions, lock: &Path) -> io::Result<File> {
    let created = new.open(lock);
    if !created.as_ref().is_err_and(is_denied_by_windows) || lock.is_dir() {
        return created;
    }
    // Other saves create and delete the lock all the time. Only a name that none of them uses tells
    // for certain whether this user may create files here.
    let own = lock.with_extension(format!("zobrist-{:x}", getrandom::u64()?));
    new.open(own).and(Err(io::ErrorKind::WouldBlock.into()))
}

/// Opens the file of a lock that is there already.
fn take_over_lock(
    options: &fs::OpenOptions,
    new: &fs::OpenOptions,
    lock: &Path,
) -> io::Result<File> {
    let opened = is_empty_file(lock).and_then(|is_empty| {
        if is_empty {
            options.open(lock)
        } else {
            // A file with content belongs to somebody else.
            Err(in_the_way(lock))
        }
    });
    let opened = match opened {
        Err(error) if is_denied_by_windows(&error) => create_lock(new, lock),
        opened => opened,
    };
    opened.map_err(|error| {
        use io::ErrorKind::{AlreadyExists, IsADirectory, PermissionDenied};
        // Another user can have left it, or a folder has taken its place since.
        if matches!(
            error.kind(),
            AlreadyExists | IsADirectory | PermissionDenied
        ) {
            in_the_way(lock)
        } else {
            error
        }
    })
}

/// Where the lock of a PGN file is while somebody saves it.
pub(super) fn lock_of(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let name = name.to_string_lossy();
    // The longest names leave no room for more. Files whose names begin alike can share a lock.
    let name = &name[..name.floor_char_boundary(100)];
    Ok(path.with_file_name(format!(".{name}.zobrist-lock")))
}

/// Stops other replacements of this file while the result exists, or fails with
/// [`io::ErrorKind::WouldBlock`] during another one. Whatever gives a PGN file its
/// name takes this lock. One on the file itself would end before the new one is in its place, and on
/// Windows it would refuse the readers.
///
/// A file that a stopped program has left is free, because its lock has ended. On a drive without
/// locks nobody can tell, so the player has to remove what is left there. It is a folder, which
/// nobody takes for a free file, not even another computer whose locks work.
pub(super) fn replace_alone(path: &Path, has_locks: bool) -> io::Result<ReplaceLock> {
    #[cfg(windows)]
    const DELETE_ON_CLOSE: u32 = 0x0400_0000;
    let path_of_lock = lock_of(path)?;
    if !has_locks {
        let own = path_of_lock.join(format!("{:x}", getrandom::u64()?));
        match fs::create_dir(&path_of_lock) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(in_the_way(&path_of_lock));
            }
            created => created?,
        }
        // If this program stops, everybody who may save the file can remove both.
        if let Some(Ok(folder)) = path.parent().map(fs::metadata) {
            fs::set_permissions(&path_of_lock, folder.permissions()).ok();
        }
        if let Err(error) = fs::create_dir(&own) {
            fs::remove_dir(&path_of_lock).ok();
            return Err(error);
        }
        return Ok(ReplaceLock {
            path: path_of_lock,
            file: None,
            own,
        });
    }
    let mut options = File::options();
    options.write(true);
    let mut new = options.clone();
    new.create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(0);
        // Not for a file that is there, because it can get content before it is open.
        new.share_mode(0).custom_flags(DELETE_ON_CLOSE);
    }
    let opened = match create_lock(&new, &path_of_lock) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            take_over_lock(&options, &new, &path_of_lock)
        }
        #[cfg(unix)]
        Ok(created) => {
            // If this program stops, everybody who may save the file can take the lock over.
            if let Ok(replaced) = fs::metadata(path) {
                created.set_permissions(replaced.permissions()).ok();
            }
            Ok(created)
        }
        opened => opened,
    };
    let file = match opened {
        // The other save has just removed it.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        #[cfg(windows)]
        Err(error) if error.raw_os_error() == Some(SHARING_VIOLATION) => {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // Windows does not say that a folder is there.
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied && path_of_lock.is_dir() => {
            return Err(in_the_way(&path_of_lock));
        }
        opened => Locked(opened?),
    };
    let found = file.metadata()?;
    #[cfg(unix)]
    let failed = match is_alone(&file, &found, &path_of_lock) {
        Ok(true) => None,
        Ok(false) => return Err(io::ErrorKind::WouldBlock.into()),
        // Another save can have taken the new file by now. Only who gets the lock may remove it.
        Err(error) if is_alone(&file, &found, &path_of_lock)? => Some(error),
        Err(error) => return Err(error),
    };
    let lock = ReplaceLock {
        path: path_of_lock,
        file: Some(file),
        own: PathBuf::new(),
    };
    #[cfg(unix)]
    if let Some(error) = failed {
        return Err(error);
    }
    // Somebody can have written into it since the look at its name.
    if found.len() != 0 {
        return Err(in_the_way(&lock.path));
    }
    Ok(lock)
}

/// Another program can have put another file at the path, which does not have these games.
fn check_place(collection: &Database, path: &Path) -> io::Result<()> {
    if collection.file_identity()? != file_identity(&File::open(path)?)? {
        return Err(changed_collection());
    }
    Ok(())
}

fn changed_collection() -> io::Error {
    io::Error::other("The database changed while the game was being saved. Please retry.")
}

/// Creates a database with the games of the sources, or an empty one without any. The games are
/// streamed in order, preserving annotations and duplicate games. Nothing else goes along, such as
/// a note that the player has removed. A single source that was saved only once holds nothing else,
/// so it is copied and verified, which is faster. The owner must call [`PendingWrite::finish`] once
/// registration is complete.
pub fn compose_collection(
    sources: &[PathBuf],
    destination: &Path,
    task: &PendingWrite,
) -> io::Result<u64> {
    if sources.iter().collect::<BTreeSet<_>>().len() != sources.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Select each source only once.",
        ));
    }
    task.check()?;
    if let [source] = sources {
        // All of it comes from this open file, so a save in the meantime does not get into the copy.
        let source = Database::open(source).map_err(io::Error::other)?;
        if source.was_saved_once()? {
            return copy_verified(destination, task, |file| {
                let mut copy = Growth::back_up(&source, &Unused::default(), file, task)?;
                copy.become_another()?;
                Ok(copy)
            });
        }
    }
    let mut output = DatabaseWriter::create_for_task(destination, task)?;
    let mut count = 0;
    for path in sources {
        task.check()?;
        let problem =
            |error| io::Error::other(format!("Could not read {}: {error}", path.display()));
        let mut input = Database::open(path).map_err(problem)?;
        for game in input.games().map_err(problem)? {
            task.check()?;
            output.push(&game.map_err(problem)?)?;
            count += 1;
        }
    }
    output.finish_for_task(task, || ())?;
    Ok(count)
}

/// Makes a verified copy, which is the same database in another file. It holds no game, name or note
/// that the player has replaced. The owner must call [`PendingWrite::finish`] afterwards. Returns
/// the number of games.
pub fn back_up_database(source: &Path, destination: &Path, task: &PendingWrite) -> io::Result<u64> {
    copy_verified(destination, task, |file| {
        let source = Database::open(source).map_err(io::Error::other)?;
        let unused = Unused::of(&source, None)?;
        let copy = Growth::back_up(&source, &unused, file, task)?;
        verify_growth(&source, &copy, None, &unused, 0, |_| false)?;
        copy.publish()?;
        Ok(copy)
    })
}

impl Database {
    /// Whether the file holds only what its first save wrote. Later ones leave replaced games and
    /// their tag values behind, and an interrupted one leaves a part of its own.
    fn was_saved_once(&self) -> io::Result<bool> {
        let end = self.place.end() + PLACES;
        Ok(self.state.previous == 0 && end == self.source.file.metadata()?.len())
    }

    /// Gives the collection an ID of its own. Nobody else may know its file yet.
    fn become_another(&mut self) -> io::Result<()> {
        let state = Arc::make_mut(&mut self.state);
        state.id = DatabaseId::random()?;
        let bytes = state.bytes();
        self.place.checksum = crc32fast::hash(&bytes);
        self.source.write(&bytes, self.place.offset)?;
        let named = self.place.end() + PLACE;
        self.source.write(&self.place.bytes(), named)?;
        self.publish()
    }
}

/// Gives a new file its name once every block that `write` has put there reads back.
fn copy_verified(
    destination: &Path,
    task: &PendingWrite,
    write: impl FnOnce(File) -> io::Result<Database>,
) -> io::Result<u64> {
    let target = std::path::absolute(destination)?;
    if target.try_exists()? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    let (staging, file) = stage(&target, task)?;
    let copy = write(file)?;
    copy.verify().map_err(io::Error::other)?;
    copy.source.file.sync_all()?;
    let games = copy.game_count();
    drop(copy);
    let folder = Folder::of(&target)?;
    task.begin_publication()?;
    publish_new(&staging.file(&target)?, &target)?;
    drop(staging);
    folder.sync()?;
    Ok(games)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StagingDirectory;
    use std::cell::RefCell;
    use std::sync::atomic::Ordering;
    use std::{env, process};
    use zobrist_core::game::{GameBuilder, Outcome, Tag};
    use zobrist_core::pgn::read_single_game;
    use zobrist_core::rules::ChessPosition;

    fn game(white: &str) -> Game {
        let tag = Tag {
            name: "White".to_owned(),
            value: white.to_owned(),
        };
        GameBuilder::new(vec![tag], ChessPosition::default()).finish(Outcome::Unknown)
    }

    /// The white players of all games.
    fn names(path: &Path) -> io::Result<Vec<String>> {
        let mut database = Database::open(path).map_err(io::Error::other)?;
        let games = database.games().map_err(io::Error::other)?;
        games
            .map(|game| Ok(game.map_err(io::Error::other)?.tags()[0].value.clone()))
            .collect()
    }

    #[test]
    fn a_delayed_append_cannot_overwrite_a_completed_append() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("append.zobrist"))?;
        let path = root.0.join("games.zobrist");
        DatabaseWriter::create(&path)?.finish()?;
        let source = File::open(&path)?;
        let original = source.metadata()?;
        let pending =
            GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
        let prepared = root.0.join("prepared.zobrist");
        let mut writer = DatabaseWriter::create(&prepared)?;
        writer.push(&pending)?;
        writer.finish()?;
        let written = Database::open(&prepared).unwrap();
        let earlier = Database::open(&path).unwrap();
        let unused = Unused::default();
        verify_growth(&earlier, &written, None, &unused, 1, |game| {
            game == &pending
        })?;

        let other =
            GameBuilder::new(Vec::new(), ChessPosition::default()).finish("1-0".parse().unwrap());
        assert_eq!(append_database_game(&path, &other)?.number, 1);
        let saved = fs::read(&path)?;
        assert!(publish_replacement(&path, &root, &prepared, &source, &original).is_err());
        // The refused replacement holds its lock until then, and on Windows a lock stops readers.
        drop(source);
        assert_eq!(fs::read(&path)?, saved);
        Ok(())
    }

    /// A damaged record of an earlier save may be left out of a new file. One that the drive cannot
    /// read now may be sound, so it must not be dropped.
    #[test]
    fn a_record_of_a_save_that_the_drive_cannot_read_is_not_left_out() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("unreadable.zobrist"))?;
        let path = root.0.join("games.zobrist");
        DatabaseWriter::create(&path)?.finish()?;
        let game = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
        append_database_game(&path, &game)?;
        append_database_game(&path, &game)?;
        let database = Database::open(&path).unwrap();
        let saves = database.kept_saves(VERSION)?;
        assert_eq!(saves.len(), 3);
        for newer in &saves[..2] {
            let unreadable = &database.source.unreadable;
            unreadable.store(newer.previous, Ordering::Relaxed);
            let refused = database.kept_saves(VERSION).map(|saves| saves.len());
            assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::Other);
            assert!(matches!(database.verify(), Err(OpenError::Read(_))));
            database.verify_games().unwrap();
        }
        Ok(())
    }

    #[test]
    fn a_wrong_number_of_tag_values_refuses_an_append() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("values.zobrist"))?;
        let path = root.0.join("games.zobrist");
        let game = |name: &str| {
            let tag = zobrist_core::game::Tag {
                name: "White".to_owned(),
                value: name.to_owned(),
            };
            GameBuilder::new(vec![tag], ChessPosition::default()).finish(Outcome::Unknown)
        };
        let mut writer = DatabaseWriter::create(&path)?;
        writer.push(&game("Alpha"))?;
        writer.finish()?;
        let sound = fs::read(&path)?;
        for values in [0, 2] {
            fs::write(&path, &sound)?;
            let file = File::options().read(true).write(true).open(&path)?;
            let mut database = Database::from_file(file).unwrap();
            Arc::make_mut(&mut database.state).values = values;
            let state = database.state.bytes();
            database.place.checksum = crc32fast::hash(&state);
            database.source.write(&state, database.place.offset)?;
            database.publish()?;
            drop(database);

            let changed = fs::read(&path)?;
            assert!(append_database_game(&path, &game("Beta")).is_err());
            assert_eq!(fs::read(&path)?, changed);
        }
        Ok(())
    }

    #[test]
    fn final_check_rejects_a_replacement_with_matching_size_and_times() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("append.zobrist"))?;
        let path = root.0.join("games.zobrist");
        let replacement = root.0.join("other.zobrist");
        let create = |target: &Path, result| -> io::Result<()> {
            let mut writer = DatabaseWriter::create(target)?;
            let game = GameBuilder::new(Vec::new(), ChessPosition::default());
            writer.push(&game.finish(result))?;
            writer.finish()
        };
        create(&path, Outcome::Unknown)?;
        let prepared = root.0.join("prepared.zobrist");
        fs::copy(&path, &prepared)?;
        let source = File::open(&path)?;
        let original = source.metadata()?;
        create(&replacement, "1-0".parse().unwrap())?;
        let times = fs::FileTimes::new().set_modified(original.modified()?);
        #[cfg(windows)]
        let times = {
            use std::os::windows::fs::FileTimesExt as _;
            times.set_created(original.created()?)
        };
        File::options()
            .write(true)
            .open(&replacement)?
            .set_times(times)?;
        let external = fs::read(&replacement)?;
        fs::rename(&replacement, &path)?;
        assert_eq!(fs::metadata(&path)?.len(), original.len());
        assert_eq!(fs::metadata(&path)?.modified()?, original.modified()?);
        assert!(publish_replacement(&path, &root, &prepared, &source, &original).is_err());
        assert_eq!(fs::read(&path)?, external);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_another_program_saves_after_the_last_check_stays() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("gap.zobrist"))?;
        let [path, prepared, other] = ["games", "prepared", "other"].map(|name| root.0.join(name));
        let write = |bytes: [&str; 3]| -> io::Result<fs::Metadata> {
            for (path, bytes) in [&path, &prepared, &other].into_iter().zip(bytes) {
                fs::write(path, bytes)?;
            }
            fs::symlink_metadata(&path)
        };
        let original = write(["earlier", "new", "theirs"])?;
        assert_eq!(take_place(&root, &prepared, &path, &original)?, Some(true));
        assert_eq!(fs::read(&path)?, b"new");

        // One program puts another file there, and one writes into the file itself.
        let original = write(["earlier", "new", "theirs"])?;
        fs::rename(&other, &path)?;
        let replaced = take_place(&root, &prepared, &path, &original)?;
        let kept = fs::read(&path)?;
        let original = write(["earlier", "new", "theirs"])?;
        fs::write(&path, "earlier and more")?;
        let extended = take_place(&root, &prepared, &path, &original)?;
        assert_eq!(
            [kept, fs::read(&path)?],
            [&b"theirs"[..], b"earlier and more"]
        );
        // One program removes it.
        let original = write(["earlier", "new", "theirs"])?;
        fs::remove_file(&path)?;
        let removed = take_place(&root, &prepared, &path, &original)?;
        assert_eq!([replaced, extended, removed], [Some(false); 3]);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn only_one_of_two_saves_at_once_replaces_a_file() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("begun.zobrist"))?;
        let [path, second_name] = ["games", "second"].map(|name| root.0.join(name));
        DatabaseWriter::create(&path)?.finish()?;
        // So that the games under the second name stay as they are, each save writes a new file.
        fs::hard_link(&path, &second_name)?;
        let task = PendingWrite::default();
        let theirs = RefCell::new(None);
        let mut addition = Addition::begin(&path, &task, |_| {
            *theirs.borrow_mut() = Some(append_database_game(&path, &game("theirs")));
            Ok(None)
        })?;
        let ours = game("ours");
        addition.growth.push(&ours)?;
        let saved = addition.finish(&task, 1, |added| *added == ours, |_| Ok(()));
        let theirs = theirs.take().unwrap();
        // On Windows the other save ends first. It cannot change the file that this one reads, but it
        // can put a new one in its place.
        let kept = if cfg!(windows) {
            assert!(theirs.is_ok() && saved.is_err());
            "theirs"
        } else {
            assert_eq!(theirs.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            assert!(saved?.is_none());
            "ours"
        };
        assert_eq!(names(&path)?, [kept]);
        Ok(())
    }

    /// Whoever is refused can try again, and an app has to be able to tell that on every system.
    #[test]
    fn what_comes_while_games_go_into_the_same_file_is_told_that_it_is_busy() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("busy.zobrist"))?;
        let path = root.0.join("games");
        DatabaseWriter::create(&path)?.finish()?;
        let task = PendingWrite::default();
        let append = || append_database_game(&path, &game("theirs")).map(drop);
        let upgrade = || crate::upgrade_database(&path, &PendingWrite::default());

        let ours = game("ours");
        let mut running = Addition::to(&path, None, &task)?;
        assert!(running.replacement.is_none(), "it writes another file");
        let refused = [append(), upgrade()].map(|refused| refused.unwrap_err().kind());
        assert_eq!(refused, [io::ErrorKind::WouldBlock; 2]);
        running.growth.push(&ours)?;
        let sync_error = running.finish(&task, 1, |added| *added == ours, |_| Ok(()))?;
        assert!(sync_error.is_none());

        append()?;
        upgrade()?;
        assert_eq!(names(&path)?, ["ours", "theirs"]);
        Ok(())
    }

    /// The other save ends between the two calls that open and lock the file.
    #[test]
    fn a_file_that_another_save_has_replaced_is_not_saved_to() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("replaced.zobrist"))?;
        let [path, second_name] = ["games", "second"].map(|name| root.0.join(name));
        DatabaseWriter::create(&path)?.finish()?;
        fs::hard_link(&path, &second_name)?;
        let opened = File::open(&path)?;
        append_database_game(&path, &game("theirs"))?;
        assert!(keep_alone(&path, opened).is_err());
        let opened = File::open(&path)?;
        assert!(keep_alone(&path, opened)?.1);
        // The earlier file has lost its last name.
        let opened = File::open(&second_name)?;
        fs::remove_file(&second_name)?;
        assert!(keep_alone(&path, opened).is_err());
        assert_eq!(names(&path)?, ["theirs"]);
        Ok(())
    }

    /// An earlier version of this library can still add games to a file that is being upgraded.
    #[cfg(unix)]
    #[test]
    fn a_file_is_locked_before_anything_is_read_to_replace_it() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("locked.zobrist"))?;
        let path = root.0.join("games");
        DatabaseWriter::create(&path)?.finish()?;
        let (source, _) = open_to_replace(&path)?;
        let other = File::open(&path)?;
        assert!(matches!(
            other.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(source);
        other.try_lock()?;
        Ok(())
    }

    #[test]
    fn games_in_a_file_that_has_lost_its_place_are_not_skipped() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("place.zobrist"))?;
        let [path, other] = ["games", "other"].map(|name| root.0.join(name));
        for path in [&path, &other] {
            DatabaseWriter::create(path)?.finish()?;
        }
        let task = PendingWrite::default();
        Addition::to(&path, None, &task)?.finish_without_games(&task)?;
        let addition = Addition::to(&path, None, &task)?;
        fs::rename(&other, &path)?;
        assert!(addition.finish_without_games(&task).is_err());
        Ok(())
    }

    #[test]
    fn a_save_after_a_torn_header_can_be_interrupted_too() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("torn.zobrist"))?;
        let path = root.0.join("games");
        let game = GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown);
        DatabaseWriter::create(&path)?.finish()?;
        let before = fs::read(&path)?;
        append_database_game(&path, &game)?;
        // The offset of the newest state did not reach the disk.
        let mut torn = fs::read(&path)?;
        torn[12..20].copy_from_slice(&before[12..20]);
        fs::write(&path, torn)?;

        let task = PendingWrite::default();
        let mut addition = Addition::to(&path, None, &task)?;
        addition.growth.push(&game)?;
        let written = addition.growth.finish(&path, &task)?;
        // The second game is complete behind the first, but nothing names it yet.
        let read = Database::open(&path).map_err(io::Error::other)?;
        assert_eq!([read.game_count(), written.game_count()], [1, 2]);
        Ok(())
    }

    #[test]
    fn a_text_that_a_game_uses_cannot_be_cleared() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("used.zobrist"))?;
        let game = |name: &str, value: &str| {
            let tag = Tag {
                name: name.to_owned(),
                value: value.to_owned(),
            };
            GameBuilder::new(vec![tag], ChessPosition::default()).finish(Outcome::Unknown)
        };
        let task = PendingWrite::default();
        for (number, (name, value)) in [("White", "Beta"), ("Coach", "Alpha")].iter().enumerate() {
            let path = root.0.join(format!("games-{number}"));
            let mut writer = DatabaseWriter::create(&path)?;
            writer.push(&game("White", "Alpha"))?;
            writer.push(&game(name, value))?;
            writer.finish()?;
            let database = Database::open(&path).map_err(io::Error::other)?;
            // What would be unused without the second game, which stays.
            let second = NonZeroU64::new(2).unwrap();
            let without = Exchange::new(&database, second, &game("White", "Alpha"))?;
            let mistaken = Unused::of(&database, without.as_ref().map(|(exchange, _)| exchange))?;
            for (unused, sound) in [(Unused::default(), true), (mistaken, false)] {
                let file = File::options()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(root.0.join(format!("copy-{number}-{sound}")))?;
                let copy = Growth::back_up(&database, &unused, file, &task)?;
                let verified = verify_growth(&database, &copy, None, &unused, 0, |_| false);
                assert_eq!(verified.is_ok(), sound);
            }
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_replaced_file_of_a_stopped_program_is_removed_by_the_next_save() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("stopped.zobrist"))?;
        let path = root.0.join("games");
        for (exchanged, left) in [(false, "earlier"), (true, "new")] {
            fs::write(&path, "earlier")?;
            let original = fs::symlink_metadata(&path)?;
            let staging = StagingDirectory::beside(&path)?;
            staging.claim();
            let prepared = staging.0.join("games");
            fs::write(&prepared, "new")?;
            let stopped = take_place_by(&staging, &prepared, &original, || {
                if exchanged {
                    let aside = staging.0.join("aside");
                    fs::rename(&path, &aside).unwrap();
                    fs::rename(&prepared, &path).unwrap();
                    fs::rename(&aside, &prepared).unwrap();
                }
                // Nothing happens while the program runs.
                StagingDirectory::sweep(&path);
                assert!(prepared.exists());
                drop(staging.2.lock().unwrap().take());
                StagingDirectory::sweep(&path);
                Err(rustix::io::Errno::IO)
            });
            assert!(stopped.is_err());
            assert!(!staging.0.exists());
            assert_eq!(fs::read(&path)?, left.as_bytes());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn what_another_program_saved_outlives_a_failure_between_the_exchanges() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("between.zobrist"))?;
        let path = root.0.join("games");
        // Another program saves before the first exchange. The function runs before the second.
        let save = |between: &dyn Fn(&StagingDirectory) -> rustix::io::Result<()>| {
            fs::write(&path, "earlier")?;
            let original = fs::symlink_metadata(&path)?;
            let staging = StagingDirectory::beside(&path)?;
            staging.claim();
            let prepared = staging.0.join("games");
            fs::write(&prepared, "new")?;
            let mut exchanges = 0;
            let saved = take_place_by(&staging, &prepared, &original, || {
                exchanges += 1;
                match exchanges {
                    1 => fs::write(&path, "theirs and more").unwrap(),
                    2 => between(&staging)?,
                    _ => {}
                }
                let aside = staging.0.join("aside");
                fs::rename(&path, &aside).unwrap();
                fs::rename(&prepared, &path).unwrap();
                fs::rename(&aside, &prepared).unwrap();
                Ok(())
            });
            drop(staging);
            io::Result::Ok((saved, prepared))
        };

        // The way back fails.
        let (saved, prepared) = save(&|_| Err(rustix::io::Errno::IO))?;
        let message = saved.unwrap_err().to_string();
        assert_eq!(fs::read(&prepared)?, b"theirs and more");
        assert!(message.contains(prepared.to_str().unwrap()), "{message}");
        assert_eq!(fs::read(&path)?, b"new");

        // The program stops there, and the next save removes what such programs left.
        let (_, prepared) = save(&|staging| {
            drop(staging.2.lock().unwrap().take());
            StagingDirectory::sweep(&path);
            assert_eq!(
                fs::read(staging.0.join("games")).unwrap(),
                b"theirs and more"
            );
            Ok(())
        })?;
        assert!(!prepared.exists());

        // A still newer save takes the place of the new file, or is written into it.
        for replaces in [true, false] {
            let (saved, prepared) = save(&|_| {
                let newest = root.0.join("newest");
                fs::write(if replaces { &newest } else { &path }, "newest").unwrap();
                if replaces {
                    fs::rename(newest, &path).unwrap();
                }
                Ok(())
            })?;
            assert_eq!(saved?, Some(false));
            assert_eq!(fs::read(&path)?, b"newest", "replaces: {replaces}");
            assert!(!prepared.exists());
        }
        Ok(())
    }

    #[test]
    fn only_one_save_at_a_time_replaces_a_file() -> io::Result<()> {
        use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
        use std::time::{Duration, Instant};

        let root = StagingDirectory::beside(&env::temp_dir().join("alone.pgn"))?;
        let path = root.0.join("games.pgn");
        let now = AtomicU64::new(0);
        let drives = [[true; 4], [false; 4], [true, true, false, false]];
        // Also for a drive whose locks only some of them can use.
        for savers in drives {
            let start = Instant::now();
            std::thread::scope(|scope| {
                for has_locks in savers {
                    let (path, now) = (&path, &now);
                    scope.spawn(move || {
                        let (mut tries, mut saves) = (0, 0);
                        // Most tries fail, because another thread holds the lock.
                        while tries < 3_000 || saves < 25 {
                            tries += 1;
                            match replace_alone(path, has_locks) {
                                Ok(_alone) => {
                                    assert_eq!(now.fetch_add(1, SeqCst), 0);
                                    std::thread::yield_now();
                                    now.fetch_sub(1, SeqCst);
                                    saves += 1;
                                }
                                // Only saves have been there, so nobody has to move anything. On
                                // Windows all drives have locks, and no save leaves a folder.
                                Err(refused) => {
                                    let is_busy = refused.kind() == io::ErrorKind::WouldBlock
                                        || refused
                                            .to_string()
                                            .contains("Another program is saving");
                                    let has_folders = savers != [true; 4];
                                    assert!(
                                        is_busy || cfg!(windows) && has_folders,
                                        "{savers:?}: {refused:?}"
                                    );
                                    std::thread::yield_now();
                                }
                            }
                            // A lock that stays behind would keep everybody out from then on.
                            let waited = start.elapsed();
                            assert!(
                                waited < Duration::from_secs(30),
                                "{saves} saves of {savers:?}"
                            );
                        }
                    });
                }
            });
        }
        Ok(())
    }

    /// This is not the ordinary case of two saves at once, which the test above is about. Somebody
    /// else moves the lock of a running save away. Nothing can prevent that, and then a second save
    /// does not know of the first. But a third one has to know of the second.
    #[cfg(unix)]
    #[test]
    fn a_save_whose_lock_was_moved_away_leaves_the_lock_of_another_one() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("moved-lock.pgn"))?;
        let path = root.0.join("games.pgn");
        let lock = root.0.join(".games.pgn.zobrist-lock");
        for locks in 0..4 {
            let [first, second] = [locks & 1 == 0, locks & 2 == 0];
            let ended = replace_alone(&path, first)?;
            fs::rename(&lock, root.0.join(format!("moved {locks}")))?;
            let running = replace_alone(&path, second)?;
            drop(ended);
            for third in [true, false] {
                assert!(
                    replace_alone(&path, third).is_err(),
                    "{first} {second} {third}"
                );
            }
            drop(running);
            assert!(!lock.try_exists()?);
        }
        Ok(())
    }

    /// Windows lets nobody near the lock while it is in use.
    #[cfg(unix)]
    #[test]
    fn what_somebody_puts_at_the_name_of_a_lock_in_use_stays_there() -> io::Result<()> {
        type Put<'a> = &'a dyn Fn() -> io::Result<()>;

        let root = StagingDirectory::beside(&env::temp_dir().join("lock-in-use.pgn"))?;
        let path = root.0.join("games.pgn");
        let lock = root.0.join(".games.pgn.zobrist-lock");
        let notes = root.0.join("notes");
        let into_it: Put<'_> = &|| fs::write(&lock, "my notes");
        let in_its_place: Put<'_> = &|| {
            fs::write(&notes, "my notes")?;
            fs::rename(&notes, &lock)
        };
        let after_it: Put<'_> = &|| {
            fs::rename(&lock, root.0.join("moved"))?;
            in_its_place()
        };
        for (has_locks, put) in [(true, into_it), (true, in_its_place), (false, after_it)] {
            let running = replace_alone(&path, has_locks)?;
            put()?;
            drop(running);
            assert_eq!(fs::read(&lock)?, b"my notes");
            fs::remove_file(&lock)?;
        }
        let running = replace_alone(&path, false)?;
        fs::write(lock.join("notes"), "my notes")?;
        drop(running);
        assert_eq!(fs::read(lock.join("notes"))?, b"my notes");
        Ok(())
    }

    /// A virus scanner can look at the lock while its save ends. Windows then keeps the name until the
    /// look is over, and denies all access to it.
    #[cfg(windows)]
    #[test]
    fn a_save_is_busy_while_windows_deletes_the_lock_of_another_one() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt as _;

        let root = StagingDirectory::beside(&env::temp_dir().join("deleted-lock.pgn"))?;
        let path = root.0.join("games.pgn");
        let lock = root.0.join(".games.pgn.zobrist-lock");
        let running = replace_alone(&path, true)?;
        let scanner = File::options().access_mode(0).open(&lock)?;
        drop(running);
        let refused = replace_alone(&path, true).map(drop);
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(scanner);
        replace_alone(&path, true).map(drop)
    }

    /// Most users can create folders in `C:\`, but no files.
    #[cfg(windows)]
    #[test]
    fn a_missing_right_is_not_taken_for_another_save() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("no-right.pgn"))?;
        let path = root.0.join("games.pgn");
        let lock = root.0.join(".games.pgn.zobrist-lock");
        // Nobody may write into this file, or create a file in this folder.
        let deny = |path: &Path| -> io::Result<()> {
            let mut icacls = process::Command::new("icacls");
            let done = icacls.arg(path).args(["/deny", "*S-1-1-0:(WD)"]).output()?;
            assert!(done.status.success(), "{done:?}");
            Ok(())
        };
        fs::write(&lock, "")?;
        deny(&lock)?;
        let refused = replace_alone(&path, true).map(drop).unwrap_err();
        assert!(refused.to_string().contains("is in the way"), "{refused}");
        fs::remove_file(&lock)?;

        fs::write(&lock, "")?;
        deny(&root.0)?;
        // What a stopped save has left is free there too.
        replace_alone(&path, true).map(drop)?;
        assert!(!lock.try_exists()?);
        let refused = crate::add_pgn_game(&path, &game("ours"), None).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        Ok(())
    }

    const WHOLE: ReadKey = |value| Some(value.into());
    const ROUND: ReadKey = |value| Some(format!("round {value}").into());

    #[test]
    fn a_batch_reads_the_stored_games_only_as_far_as_their_keys_need() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("reads.zobrist"))?;
        let path = root.0.join("games.zobrist");
        let key = GameKey(&[("GameId", WHOLE), ("Site", WHOLE)]);
        let known = |wanted: &str| -> io::Result<(HashSet<String>, u64)> {
            let database = Database::open(&path).map_err(io::Error::other)?;
            let opened = database.source.bytes_read.load(Ordering::Relaxed);
            let found =
                database.known_keys(key, &HashSet::from([wanted]), &PendingWrite::default())?;
            let read = database.source.bytes_read.load(Ordering::Relaxed) - opened;
            Ok((found, read))
        };
        let mut batch = PgnBatch::new()?;
        let moves = "1. Nf3 Nf6 2. Ng1 Ng8 ".repeat(100);
        for game in 0..400 {
            batch.push(&format!(
                "[Event \"Elsewhere\"]\n[Site \"site {game}\"]\n[GameId \"id {game}\"]\n\
                 [Result \"1-0\"]\n\n{moves} 1-0\n"
            ))?;
        }
        batch.push("[Site \"only site\"]\n[Result \"1-0\"]\n\n1. e4 1-0\n")?;
        batch.add_new_to_database(&path, None, key, |_| Ok(()))?;
        let all = Database::open(&path).map_err(io::Error::other)?;
        let [games, moves, _, names, values] = all.state.lengths();
        // Each part can start and end inside a block of 16 KiB.
        let blocks = |parts: u64| 2 * parts * 16 * 1024;
        assert!(moves > 10 * (games + names + values));

        let (found, read) = known("id 1000")?;
        assert_eq!(found, HashSet::new());
        assert!(read <= values + blocks(1), "{read} bytes");
        for (wanted, is_known) in [
            ("id 7", true),
            ("only site", true),
            // The first tag of a game decides, so its other tags do not name it.
            ("site 7", false),
            ("Elsewhere", false),
        ] {
            let (found, read) = known(wanted)?;
            assert_eq!(found.contains(wanted), is_known, "{wanted}");
            assert!(read <= games + names + values + blocks(3), "{read} bytes");
        }
        Ok(())
    }

    #[test]
    fn games_with_the_same_names_are_read_once_for_all_that_are_added() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("exercises.zobrist"))?;
        let path = root.0.join("exercises.zobrist");
        let exercise = |number: usize| {
            let mut game = GameBuilder::new(Vec::new(), ChessPosition::default());
            game.comment(format!("Exercise {number}"));
            game.finish(Outcome::Unknown)
        };
        let mut writer = DatabaseWriter::create(&path)?;
        for number in 0..400 {
            writer.push(&exercise(number))?;
        }
        writer.finish()?;
        let bytes_for = |added: Range<usize>| {
            let exercises: Vec<_> = added.map(exercise).collect();
            let database = Database::open(&path).map_err(io::Error::other)?;
            let opened = database.source.bytes_read.load(Ordering::Relaxed);
            let held = database.held_among(
                &exercises.iter().collect::<Vec<_>>(),
                &PendingWrite::default(),
            );
            assert_eq!(held.map_err(io::Error::other)?, Vec::<&Game>::new());
            Ok::<_, io::Error>(database.source.bytes_read.load(Ordering::Relaxed) - opened)
        };
        assert_eq!(bytes_for(400..500)?, bytes_for(400..401)?);
        Ok(())
    }

    #[test]
    fn a_batch_adds_only_the_games_whose_key_the_collection_does_not_hold() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("batch.zobrist"))?;
        let path = root.0.join("Lichess Rook.zobrist");
        let id = || Database::open(&path).map(|database| Some(database.id()));
        let id = || id().map_err(io::Error::other);
        let key = GameKey(&[("GameId", WHOLE)]);
        let record =
            |id: &str, moves: &str| format!("[GameId \"{id}\"]\n[Result \"1-0\"]\n\n{moves} 1-0\n");
        let add = |games: &[(&str, &str)], create: bool| {
            let mut batch = PgnBatch::new()?;
            for (id, moves) in games {
                batch.push(&record(id, moves))?;
            }
            let expected = if create { None } else { id()? };
            batch.add_new_to_database(&path, expected, key, |_| Ok(()))
        };
        let keys = || -> io::Result<Vec<String>> {
            let mut database = Database::open(&path).map_err(io::Error::other)?;
            database
                .games()
                .map_err(io::Error::other)?
                .map(|game| Ok(key.of(&game.map_err(io::Error::other)?).unwrap_or_default()))
                .collect()
        };

        assert_eq!(
            PgnBatch::new()?.add_new_to_database(&path, None, key, |_| Ok(()))?,
            AddedGames::default()
        );
        assert!(!path.try_exists()?);
        // The same moves under two keys are two games. A key is case-sensitive.
        let first = [
            ("AbCd1234", "1. e4 {Keep} (1. d4) e5"),
            ("abcd1234", "1. e4 e5"),
            ("AbCd1234", "1. e4 {Keep} (1. d4) e5"),
            ("Zz99yy88", "1. e4 e5"),
        ];
        assert_eq!(
            add(&first, true)?,
            AddedGames {
                added: 3,
                skipped: 1,
                left_out: 0
            }
        );
        assert_eq!(keys()?, ["AbCd1234", "abcd1234", "Zz99yy88"]);
        assert_eq!(
            add(&[("Qq11ww22", "1. c4")], true).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );

        let saved = fs::read(&path)?;
        assert_eq!(
            add(&first, false)?,
            AddedGames {
                added: 0,
                skipped: 4,
                left_out: 0
            }
        );
        let write = Arc::new(PendingWrite::default());
        let mut abandoned = PgnBatch::for_task(&write)?;
        abandoned.push(&record("Qq11ww22", "1. c4"))?;
        write.abandon();
        assert_eq!(
            abandoned
                .add_new_to_database(&path, id()?, key, |_| Ok(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read(&path)?, saved);

        let mut overlap = PgnBatch::new()?;
        overlap.push(&record("Zz99yy88", "1. e4 e5"))?;
        overlap.push(
            "[GameId \"Va11rr22\"]\n[Variant \"Antichess\"]\n[Result \"1-0\"]\n\n1. Ke3 1-0\n",
        )?;
        overlap.push(&record("Nn55mm66", "1. Nf3"))?;
        assert_eq!(
            overlap.add_new_to_database(&path, id()?, key, |_| Ok(()))?,
            AddedGames {
                added: 1,
                skipped: 1,
                left_out: 1
            }
        );
        assert_eq!(keys()?, ["AbCd1234", "abcd1234", "Zz99yy88", "Nn55mm66"]);
        let mut database = Database::open(&path).map_err(io::Error::other)?;
        let kept = database
            .games()
            .map_err(io::Error::other)?
            .next()
            .transpose()
            .map_err(io::Error::other)?
            .unwrap();
        assert_eq!(kept.counts().comments, 1);
        assert_eq!(kept.counts().variations, 1);
        Ok(())
    }

    #[test]
    fn a_batch_gives_the_same_games_as_writing_all_at_once() -> io::Result<()> {
        const GAMES: [&str; 5] = [
            "[White \"Ada\"]\n[Black \"Bo\"]\n[Result \"1-0\"]\n\n1. e4 e5 1-0\n",
            "[White \"Bo\"]\n[Black \"Ada\"]\n[Result \"0-1\"]\n\n{Start} 1. d4 $1 (1. c4 c5) d5 0-1\n",
            "[White \"Cy\"]\n[Round \"Ada\"]\n[Result \"0-1\"]\n\n0-1\n",
            "[FEN \"4k3/8/8/8/8/8/8/4K2R w K - 0 1\"]\n[White \"New\"]\n[Result \"1-0\"]\n\n1. O-O 1-0\n",
            "[Round \"New\"]\n[Black \"Cy\"]\n[Result \"1/2-1/2\"]\n\n1. e4 {Last} 1/2-1/2\n",
        ];
        let root = StagingDirectory::beside(&env::temp_dir().join("batch.zobrist"))?;
        let add = |path: &Path, games: &[&str], expected| {
            let mut batch = PgnBatch::new()?;
            for game in games {
                batch.push(game)?;
            }
            // The last game shares a value with another one, in a tag that names it otherwise.
            let key = GameKey(&[("White", WHOLE), ("Round", ROUND)]);
            batch.add_new_to_database(path, expected, key, |_| Ok(()))
        };
        let games = |path: &Path| -> io::Result<Vec<Game>> {
            let mut database = Database::open(path).map_err(io::Error::other)?;
            let games = database.games().map_err(io::Error::other)?;
            games.collect::<Result<_, _>>().map_err(io::Error::other)
        };
        let whole = root.0.join("whole.zobrist");
        assert_eq!(add(&whole, &GAMES, None)?.added, 5);
        let whole = games(&whole)?;
        assert_eq!(
            whole,
            GAMES.map(|game| read_single_game(game.as_bytes()).unwrap().game)
        );
        for first in 1..5 {
            let path = root.0.join(format!("{first}.zobrist"));
            add(&path, &GAMES[..first], None)?;
            let id = Database::open(&path).map_err(io::Error::other)?.id();
            let added = add(&path, &GAMES, Some(id))?;
            assert_eq!(
                (added.added, added.skipped),
                (5 - first as u64, first as u64)
            );
            assert_eq!(games(&path)?, whole);
        }
        Ok(())
    }

    #[test]
    fn checking_a_batch_does_not_read_the_same_blocks_for_every_game() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("batch-reads.zobrist"))?;
        let path = root.0.join("games");
        DatabaseWriter::create(&path)?.finish()?;
        let earlier = Database::open(&path).map_err(OpenError::into_io)?;
        // The new games span several index blocks and list pages. Each also refers back
        // to the first tag value, even after the later values fill several blocks.
        let count = 512;
        let mut batch = PgnBatch::new()?;
        for game in 0..count {
            batch.push(&format!(
                "[White \"Ada\"]\n[GameId \"{game:0128}\"]\n[Result \"1-0\"]\n\n\
                 1. e4 {{Note {game}}} (1. d4 d5) e5 1-0\n"
            ))?;
        }
        let key = GameKey(&[("GameId", WHOLE)]);
        let report = batch.add_new_to_database(&path, Some(earlier.id()), key, |_| Ok(()))?;
        assert_eq!(report.added, count);
        let mut written = Database::open(&path).map_err(OpenError::into_io)?;
        let opened = written.source.bytes_read.load(Ordering::Relaxed);
        let mut games = 0;
        verify_growth(
            &earlier,
            &written,
            None,
            &Unused::default(),
            count,
            |game| {
                let id = format!("{games:0128}");
                games += 1;
                game.tag("GameId") == Some(id.as_str())
            },
        )?;
        assert_eq!(games, count);
        let read = written.source.bytes_read.load(Ordering::Relaxed) - opened;
        // Allow several blocks per group of indexed games, even at part boundaries.
        let groups = count.div_ceil(crate::index_file::BLOCK_GAMES);
        assert!(read < groups * 12 * BLOCK as u64, "{read} bytes");
        let mut reader = Database::open(&path).map_err(OpenError::into_io)?;
        let mut stored = written.games().map_err(OpenError::into_io)?;
        for index in 0..count {
            let number = NonZeroU64::MIN.saturating_add(index);
            let expected = stored.next().unwrap().map_err(OpenError::into_io)?;
            assert_eq!(
                reader.game(number).map_err(OpenError::into_io)?,
                Some(expected)
            );
        }
        assert!(stored.next().is_none());
        Ok(())
    }

    #[test]
    fn batches_extend_an_indexed_collection_and_show_it_to_the_owner_first() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("rounds.zobrist"))?;
        let path = root.0.join("Rounds.zobrist");
        let key = GameKey(&[("GameId", WHOLE)]);
        for round in 1..=3 {
            let mut batch = PgnBatch::new()?;
            for game in 0..200 {
                batch.push(&format!(
                    "[Event \"Round {round}\"]\n[GameId \"{round}-{game}\"]\n[Tag{round} \"{game}\"]\n\
                     [Result \"1-0\"]\n\n1. e4 e5 1-0\n"
                ))?;
            }
            let id = Database::open(&path).ok().map(|database| database.id());
            let mut shown = 0;
            batch.add_new_to_database(&path, id, key, |prepared| {
                shown = prepared.game_count();
                Ok(())
            })?;
            assert_eq!(shown, round * 200);
        }
        let mut database = Database::open(&path).map_err(io::Error::other)?;
        let last = database.game(600.try_into().unwrap());
        let last = last.map_err(io::Error::other)?.unwrap();
        assert_eq!(last.tag("Event"), Some("Round 3"));
        assert_eq!(last.tag("Tag3"), Some("199"));
        Ok(())
    }

    #[test]
    fn a_batch_does_not_publish_when_the_game_or_collection_cannot_be_identified() -> io::Result<()>
    {
        let root = StagingDirectory::beside(&env::temp_dir().join("batch.zobrist"))?;
        let path = root.0.join("Lichess Rook.zobrist");
        let key = GameKey(&[("GameId", WHOLE)]);
        let batch = || -> io::Result<PgnBatch> {
            let mut games = PgnBatch::new()?;
            games.push("[GameId \"Qq11ww22\"]\n[Result \"1-0\"]\n\n1. c4 1-0\n")?;
            Ok(games)
        };
        let refuse =
            |_: &mut Database| Err(io::Error::other("Could not save the database identity."));
        assert_eq!(
            batch()?
                .add_new_to_database(&path, None, key, refuse)
                .unwrap_err()
                .to_string(),
            "Could not save the database identity."
        );
        assert!(!path.try_exists()?);
        compose_collection(&[], &path, &PendingWrite::default())?;
        let saved = fs::read(&path)?;
        let id = Database::open(&path).map_err(io::Error::other)?.id();
        let mut unnamed = PgnBatch::new()?;
        unnamed.push("[Result \"1-0\"]\n\n1. c4 1-0\n")?;
        assert_eq!(
            unnamed
                .add_new_to_database(&path, Some(id), key, |_| Ok(()))
                .unwrap_err()
                .to_string(),
            "A downloaded game does not say which game it is."
        );
        let other = DatabaseId::default();
        assert_eq!(
            batch()?
                .add_new_to_database(&path, Some(other), key, |_| Ok(()))
                .unwrap_err()
                .to_string(),
            "The database changed while the game was being saved. Please retry."
        );
        assert_eq!(
            batch()?
                .add_new_to_database(&path, Some(id), key, refuse)
                .unwrap_err()
                .to_string(),
            "Could not save the database identity."
        );
        assert_eq!(fs::read(&path)?, saved);
        Ok(())
    }

    #[test]
    fn creates_copies_and_merges_without_replacing_inputs() -> io::Result<()> {
        let root = env::temp_dir().join(format!("zobrist-compose-{}", process::id()));
        fs::create_dir(&root)?;
        let empty = root.join("empty.zobrist");
        let pgn = root.join("source.pgn");
        let first = root.join("first.zobrist");
        let second = root.join("copy.zobrist");
        let merged = root.join("merge.zobrist");
        let attempt = root.join("partial.zobrist");
        let write = |sources: &[PathBuf], dest: &Path| {
            let task = PendingWrite::default();
            let result = compose_collection(sources, dest, &task);
            task.finish();
            result
        };
        assert_eq!(write(&[], &empty)?, 0);
        assert_eq!(
            Database::open(&empty)
                .map_err(io::Error::other)?
                .game_count(),
            0
        );
        fs::write(&pgn, "[Event \"A\"]\n\n1. e4 {Keep} (1. d4) *\n")?;
        crate::import_pgn(&pgn, &first, |_| Ok(()))
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        let original = fs::read(&first)?;
        assert_eq!(write(std::slice::from_ref(&first), &second)?, 1);
        // Only the ID tells the copy from its source, and the checksum that covers it, which the file
        // has twice.
        let mut copy = fs::read(&second)?;
        let place = Database::open(&first).map_err(io::Error::other)?.place;
        let id = usize::try_from(place.offset).unwrap() + 52;
        for changed in [24..28, id..id + 16, copy.len() - 4..copy.len()] {
            assert_ne!(copy[changed.clone()], original[changed.clone()]);
            copy[changed.clone()].copy_from_slice(&original[changed]);
        }
        assert_eq!(copy, original);
        assert_eq!(write(&[first.clone(), empty, second.clone()], &merged)?, 2);
        let mut db = Database::open(&merged).map_err(io::Error::other)?;
        let games = db
            .games()
            .map_err(io::Error::other)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)?;
        assert_eq!(games.len(), 2);
        for game in games {
            assert_eq!(game.counts().variations, 1);
            assert_eq!(game.counts().comments, 1);
        }
        drop(db);
        assert!(write(&[first.clone(), first.clone()], &attempt).is_err());
        assert!(write(&[first.clone(), pgn.clone()], &attempt).is_err());
        assert!(write(&[pgn], &attempt).is_err());
        assert!(write(&[second], &first).is_err());
        let abandoned = PendingWrite::default();
        abandoned.abandon();
        assert!(compose_collection(&[], &attempt, &abandoned).is_err());
        assert!(!attempt.try_exists()?);
        assert_eq!(fs::read(&first)?, original);
        fs::remove_dir_all(root)
    }
}
