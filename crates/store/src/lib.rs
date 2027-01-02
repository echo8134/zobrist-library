//! Reads, creates and extends game databases. Reads, adds and replaces games in PGN files.
//!
//! # Two saves at once
//!
//! Every save of a PGN file, and some of a database, write a new file that takes the place of the
//! old one. Right before that, the save looks whether the old one has changed, and then it refuses.
//! If another save with this library comes meanwhile, it waits or is refused.
//!
//! A program without this library does not know of that. What it saves between the last look and
//! the moment when the new file takes its place stays only where two files can be exchanged, which
//! is on most drives of Linux. Elsewhere, such as on macOS and Windows, it is overwritten, and the
//! history of the PGN file does not have it either. That moment is as short for a large file as for
//! a small one, but it is not impossible.
//!
//! # File format, version 6
//!
//! What is new follows what the file holds already, and nothing else changes. So a file also holds
//! what was replaced, until all that is still needed is written into a new file. That happens when
//! a game is replaced in a file of at most 10 MiB, and in a larger one once the superseded bytes
//! are too many. A backup is a new file as well. A tag name or value that no game uses any more
//! has zeros in place of its text there, which keeps the numbers and places of all others.
//!
//! All integers are little-endian unless a table says that they are numbers. A number holds seven
//! bits per byte, lowest first, and sets the high bit of every byte but the last. A string is a
//! number of bytes followed by that many UTF-8 bytes. All indexes count from zero. All checksums
//! are IEEE CRC-32.
//!
//! | Header bytes | Field |
//! |---|---|
//! | 0–7 | `ZOBRIST\0` (the eighth byte is zero) |
//! | 8–11 | Version, a `u32` |
//! | 12–19 | File offset of the newest state, a `u64` |
//! | 20–23 | Its length, a `u32` |
//! | 24–27 | Its checksum, a `u32` |
//!
//! A state says what the collection holds since it was saved.
//!
//! | State bytes | Field |
//! |---|---|
//! | 0–7 | File offset of the state before it, a `u64`, or zero |
//! | 8–15 | When it was saved, in milliseconds since 1970, a `u64` |
//! | 16–23 | Number of games, a `u64` |
//! | 24–31 | The name of the save, a random `u64` |
//! | 32–35 | Checksum of the 32 bytes before this field, a `u32` |
//! | 36–43 | Number of tag values, a `u64` |
//! | 44–47 | Number of segments, a `u32` |
//! | 48–51 | Number of position indexes, a `u32` |
//! | 52–67 | The collection's ID |
//! | 68 each | For each segment its file offset, its games, the lengths of its five parts and that of its packed blocks, all `u64`, and the checksum of its block table, a `u32` |
//! | 16 each | For each position index its file offset and its length, both `u64` |
//!
//! Earlier states keep at least their first 36 bytes. The segments and indexes that they name may
//! be gone once a file was written again without its superseded bytes.
//!
//! A collection that has a save of some name goes on from that save, also in a new file. A copy
//! that was saved on its own gets other names from then on.
//!
//! The ID is 16 random bytes that a collection gets when it is created. Every later state repeats
//! it, also in a new file, so a collection keeps its ID for life. A backup has the same one.
//!
//! Behind each state lie 32 bytes: bytes 12 to 27 of the header as they were before this state was
//! saved, and then as they are once the header names it. The first files of version 6 lack them.
//!
//! An append writes its segment and the new state behind those of the last save and syncs them.
//! Then it replaces bytes 12 to 27, so after a crash the file has either the old games or also the
//! new ones. Readers ignore what follows the newest state.
//!
//! A crash can also tear the header, so that it has only some of the new bytes. Readers see this if
//! the last 16 bytes of the file name the state right before the 32 bytes, and each byte of the
//! header is the old or the new one, but not all are the old ones. The old place has to name a
//! sound state too, because a save that did not finish can leave an end that looks alike. They take
//! the last 16 bytes then. If the checksum of that state does not fit, the file is damaged. Every
//! append first writes and syncs the whole header.
//!
//! A byte can also change on the disk. If it is one of the last 32 bytes, a whole header can look
//! torn. So a header that names a sound state right before the 32 bytes is never torn, and readers
//! take what it names. If it is one of the bytes 12 to 27, the header names no sound state any
//! more. Readers see this if the last 16 bytes of the file name the state right before the 32
//! bytes and the header differs from them in one byte only. They take the last 16 bytes then.
//! [`Database::verify`] reports both as damage, and the next append leaves both whole again.
//!
//! A file that has lost its last saves ends with the 32 bytes of an earlier save. Its header
//! differs from them in more than one byte. So it stays damaged, and no reader shows the earlier
//! state.
//!
//! ## Segments
//!
//! A segment holds five parts without padding. They are cut into blocks of 16 KiB, and the file
//! holds each of these packed. The first byte of a packed block tells how: after 0 its bytes
//! follow as they are, after 1 as a zstd frame that names its length. A table follows the packed
//! blocks. For each it has a `u32` with its end, counted from the start of the segment, and then
//! for each a `u32` with the checksum of its packed bytes.
//!
//! Each part of the collection consists of that part of
//! all segments, one after the other. Indexes into a part count from the start of the first
//! segment. A tag value may occur again in a later segment, with an index of its own.
//!
//! | Part | Fields in file order |
//! | --- | --- |
//! | Games | For each game a byte of flags, the number of bytes of its main line in Moves, its start position if it has one, the number of its tags, and for each tag the numbers that are the indexes of its name and its value. |
//! | Moves | One byte per main-line move, its number among those that the pieces can reach (see `move_codes.rs`). 255 is a null move. In a position with more than 255 such numbers, 255 is followed by a second byte: 255 for a null move, or how far the number is above 255. |
//! | Annotations | For each game with annotations, a sequence of the instructions below ending with byte 0. |
//! | Tag names | Strings in order of first appearance. |
//! | Tag values | Strings in order of first appearance. |
//!
//! | Flag bits | Meaning |
//! | --- | --- |
//! | 0–1 | Result (0 unknown, 1 White wins, 2 Black wins, 3 draw) |
//! | 2 | A start position follows as a FEN string, including en passant and both clocks. Other games use the standard opening position. |
//! | 3 | The start position is one of Chess960. |
//! | 4 | The game has annotations. |
//!
//! Earlier versions refused a `FEN` tag with impossible castling rights or an impossible en passant
//! square. They stored such a game with its tags, without moves and without a start position. It
//! starts where the tag says, without what is impossible there.
//!
//! Each annotation instruction starts with one byte. Operands follow immediately.
//!
//! | Byte | Instruction |
//! | --- | --- |
//! | 0 | End game. |
//! | 1 | Play the next move from this game's main line in Moves. |
//! | 2 | Play the following move inside a variation, one byte as in Moves. |
//! | 3 | Begin a variation of the preceding move. |
//! | 4 | End the current variation. |
//! | 5 | Add the following string as a comment. |
//! | 6 | Add the following `u8` annotation symbol to the preceding move. |
//! | 7 | As 2, for a move of two bytes. |
//!
//! An append that finds small segments at the end writes their games again in its own segment,
//! which keeps their number small.
//!
//! A game that replaces another one keeps its number. Its segment is written again, and so are the
//! position indexes from that game on. Its new tag names and values follow all others, so a
//! segment can hold them without any game.

mod annotations;
mod codec;
mod compose;
mod conditions;
mod game_set;
mod import;
mod index_file;
mod list_tables;
mod material;
mod move_codes;
mod names;
mod novelty;
mod packing;
mod pending_write;
mod pgn_export;
mod pgn_file;
mod pgn_history;
mod placement;
mod position_order;
mod positions;
mod preparation;
mod query;
mod reference;
mod rescue;
mod search_text;
mod shared_games;
mod storage;
mod unused;
mod upgrade;
mod writer;

pub use annotations::{AnnotationKind, AnnotationQuery};
pub use conditions::{Condition, Name, RatedPlayers};
pub use import::{
    ImportError, PgnReport, build_reference, import_pgn, import_pgn_export_for_task,
    import_pgn_for_task, import_pgn_text_for_task, problem_line, read_pgn_entries, zip_pgns,
};
pub use material::{BishopSquares, MaterialQuery, SideMaterial};
pub use names::{NameColumn, NameKind, NameList, NameQuery, NameRow};
pub use novelty::Novelty;
pub use pending_write::PendingWrite;
pub use pgn_export::{PgnExport, PgnExportReport, export_pgn};
pub use pgn_file::{
    PgnBatch, PgnGameRow, PgnWriteConflict, add_pgn_game, add_pgn_games, list_pgn_games,
    read_listed_pgn_games, read_pgn_game, replace_pgn_game, resolve_file,
};
pub use placement::PlacementQuery;
pub use position_order::PositionQuery;

pub use pgn_history::{
    PgnHistory, PgnState, PgnStateDetails, delete_pgn_game, pgn_states, prepare_pgn_restore,
    restore_pgn_state,
};

pub use compose::{
    AddedGames, GameKey, StoredGame, append_database_game, append_database_game_to,
    back_up_database, compose_collection, copy_games, replace_database_game,
};
pub use preparation::{
    OpeningLine, PlayerRecord, Preparation, PreparedOpening, PreparedSide, PreparedVariation,
};
pub use query::GameOrder;
pub use query::{
    ComparisonGame, ComparisonMove, DatabaseMove, GameColumn, GameList, GameQuery,
    PositionComparison, PositionMatches, pgn_eco, pgn_rating,
};
pub use reference::ReferenceCount;
pub use rescue::{
    IncompleteGame, Lacks, MaybeWrongGame, MissingGames, Rescue, RescuedSave, rescue_games,
};
pub use search_text::{PlayerSearch, SearchText};

pub use upgrade::upgrade_database;
pub use writer::{DatabaseWriter, publish_new};
pub use zobrist_core::game::pgn_year;

use std::error::Error;
use std::fmt;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Read};
use std::iter;
use std::num::NonZeroU64;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock, PoisonError};

use index_file::{Covered, PositionIndex};
use storage::{HeaderIs, PartReader, Place, Save, Source, State};
use zobrist_core::game::Game;

const MAGIC: &[u8; 8] = b"ZOBRIST\0";
const VERSION: u32 = 6;
/// The version of the file format that this build reads and writes.
pub const FORMAT_VERSION: u32 = VERSION;
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

/// Why a database could not be opened or a stored game could not be read.
#[derive(Debug)]
pub enum OpenError {
    /// Reading the file failed.
    Read(io::Error),
    /// The file does not identify itself as a zobrist database.
    NotDatabase,
    /// The header names another format version.
    Version {
        /// The version in the file.
        found: u32,
        /// The version this reader supports.
        expected: u32,
    },
    /// A length, checksum, or game record is invalid.
    Damaged,
    /// Nobody waits for the answer any more. See [`Database::stopped_by`].
    Stopped,
}

impl fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => error.fmt(formatter),
            Self::NotDatabase => formatter.write_str("not a zobrist database"),
            Self::Version { found, expected } if found < expected => write!(
                formatter,
                "database version {found}, which `zobrist database upgrade` converts to {expected}"
            ),
            Self::Version { found, expected } => {
                write!(formatter, "database version {found}, expected {expected}")
            }
            Self::Damaged => formatter.write_str("damaged zobrist database"),
            Self::Stopped => formatter.write_str("the search was stopped"),
        }
    }
}

impl Error for OpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(error) => Some(error),
            Self::NotDatabase | Self::Version { .. } | Self::Damaged | Self::Stopped => None,
        }
    }
}

impl OpenError {
    /// The error of a reader that [`From`] turns into this one again.
    fn into_io(self) -> io::Error {
        match self {
            Self::Read(error) => error,
            Self::Stopped => io::Error::other(Stopped),
            Self::NotDatabase | Self::Version { .. } | Self::Damaged => codec::damaged(),
        }
    }
}

impl From<io::Error> for OpenError {
    fn from(error: io::Error) -> Self {
        if matches!(
            error.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
        ) {
            Self::Damaged
        } else if error
            .get_ref()
            .is_some_and(<dyn Error + Send + Sync>::is::<Stopped>)
        {
            Self::Stopped
        } else {
            Self::Read(error)
        }
    }
}

/// Marks the [`io::Error`] of a reader that was stopped.
#[derive(Debug)]
struct Stopped;

impl fmt::Display for Stopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        OpenError::Stopped.fmt(formatter)
    }
}

impl Error for Stopped {}

#[derive(Debug, Default)]
struct Indexes {
    position_pages: query::PositionPages,
    position_orders: position_order::PositionOrders,
    dictionary: OnceLock<codec::Dictionary>,
    loading_dictionary: Mutex<()>,
    /// The dictionary for reading single games, which knows most tag values only by their place.
    on_demand: OnceLock<codec::Dictionary>,
    shared_games: Mutex<Option<Arc<shared_games::SharedGames>>>,
    repertoire: Mutex<positions::Repertoire>,
    annotated: Mutex<Option<game_set::Answer<AnnotationQuery>>>,
    with_material: Mutex<Option<game_set::Answer<MaterialQuery>>>,
    with_placement: Mutex<Option<game_set::Answer<PlacementQuery>>>,
}

/// An open database. Opening it reads its directories, and every block of games is verified when
/// it is read. Later changes of the file do not change what an open database holds.
/// Clones share the open file and its in-memory indexes, with independent read cursors.
#[derive(Clone, Debug)]
pub struct Database {
    source: Arc<Source>,
    /// The place of the state that this database shows.
    place: Place,
    state: Arc<State>,
    indexes: Arc<Indexes>,
    index: Option<Arc<PositionIndex>>,
    /// Set once nobody waits for the answers of this clone.
    stop: Option<Arc<AtomicBool>>,
}

/// Tells a database from every other one, whatever file holds it. A database keeps its ID through
/// all changes, and so do its backups and copies of its file. A new database gets its own, also if
/// it starts with the games of another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DatabaseId(pub [u8; 16]);

impl DatabaseId {
    fn random() -> io::Result<Self> {
        let mut id = Self::default();
        getrandom::fill(&mut id.0)?;
        Ok(id)
    }
}

/// Names one state of one database file. What was read from an open database is still up to date
/// while [`Database::newest_state`] gives the same name for its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StateName {
    file: [u64; 2],
    place: Place,
}

impl Database {
    /// Opens a database.
    pub fn open(path: &Path) -> Result<Self, OpenError> {
        Self::from_file(File::open(path).map_err(OpenError::Read)?)
    }

    /// Opens the database in a file that the caller has opened or locked.
    pub fn from_file(file: File) -> Result<Self, OpenError> {
        let source = Arc::new(Source::new(file));
        let mut place = Place::newest(&source, VERSION)?;
        loop {
            let opened = Self::at(Arc::clone(&source), place);
            // An append can replace the place while it is read.
            let current = match opened {
                Err(OpenError::Damaged) => Place::newest(&source, VERSION)?,
                _ => place,
            };
            if current == place {
                return opened;
            }
            place = current;
        }
    }

    /// Opens the state at this place.
    fn at(source: Arc<Source>, place: Place) -> Result<Self, OpenError> {
        let state = State::read(&source, place)?;
        Self::with_state(source, place, state)
    }

    fn with_state(source: Arc<Source>, place: Place, state: State) -> Result<Self, OpenError> {
        // Without a sound index searches read the games.
        let index = match PositionIndex::read(&source, &state.indexes) {
            Err(error) if error.kind() != io::ErrorKind::InvalidData => return Err(error.into()),
            index => index.ok().flatten(),
        };
        let index = index.filter(|index| {
            let covered = index.covered;
            covered.games <= state.games()
                && covered.values <= state.values
                && covered.values_length <= state.lengths()[storage::VALUES]
        });
        Ok(Self {
            source,
            place,
            state: Arc::new(state),
            indexes: Arc::default(),
            index: index.map(Arc::new),
            stop: None,
        })
    }

    /// The same database for questions that somebody may give up. Once `stop` is set, a question
    /// that still has to read games ends with [`OpenError::Stopped`].
    #[must_use]
    pub fn stopped_by(&self, stop: Arc<AtomicBool>) -> Self {
        Self {
            stop: Some(stop),
            ..self.clone()
        }
    }

    /// The state that this database shows, even after its file has got a later one.
    pub fn state(&self) -> io::Result<StateName> {
        Ok(StateName {
            file: self.file_identity()?,
            place: self.place,
        })
    }

    /// The newest state of the file at this path. This reads only the header and the end of the
    /// file, and a state only if those two name different ones.
    pub fn newest_state(path: &Path) -> Result<StateName, OpenError> {
        let source = Source::new(File::open(path).map_err(OpenError::Read)?);
        Ok(StateName {
            file: compose::file_identity(&source.file)?,
            place: Place::newest(&source, VERSION)?,
        })
    }

    /// Whether this is the `earlier` database, maybe after later saves. It can then hold more games
    /// and replaced ones, but every game keeps its number. What cannot be read counts as another
    /// database, and so does a copy that was saved on its own.
    ///
    /// This reads only the list of the later saves.
    #[must_use]
    pub fn continues(&self, earlier: &Self) -> bool {
        // No copy of the database has a save of this name, unless it was made after that save.
        let mut saves = self.past_saves(VERSION).map_while(Result::ok);
        self.id() == earlier.id() && saves.any(|save| save.name == earlier.state.name)
    }

    /// Reads every block of games and the records of all saves, and compares their checksums with
    /// the stored ones. If only the record of an earlier save is damaged, all games can still be
    /// read. A new file, such as a backup, then goes without that record and those before it.
    ///
    /// The header and the end of the file have to name the newest state as a finished save leaves
    /// them, or as a crash does. If only they are damaged, all games can still be read too, and
    /// the next save that adds a game writes them again.
    ///
    /// The state before the newest one has to be whole too. Only a crash during the newest save needed
    /// it, so after the next save only its record still counts.
    pub fn verify(&self) -> Result<(), OpenError> {
        self.verify_saves()?;
        self.verify_places()
    }

    /// The part of [`Self::verify`] that a save needs before it writes the header again.
    fn verify_saves(&self) -> Result<(), OpenError> {
        self.verify_games()?;
        for save in self.past_saves(VERSION) {
            save?;
        }
        Ok(())
    }

    /// Whether the header still names the newest state, and whether the places behind the state
    /// that this database shows are those of its save.
    fn verify_places(&self) -> Result<(), OpenError> {
        let mut found = Place::found(&self.source, VERSION)?;
        loop {
            let (newest, header) = found;
            // A later save can have added a state since this one was opened.
            if header != HeaderIs::Changed
                && (newest == self.place || newest.is_sound(&self.source)?)
            {
                break;
            }
            // A save can replace the place while it is read.
            let current = Place::found(&self.source, VERSION)?;
            if current == found {
                return Err(OpenError::Damaged);
            }
            found = current;
        }
        let size = self.source.file.metadata()?.len();
        let end = self.place.end();
        // The first files of this version have no places behind their states. More than the places
        // is what a later save has written, whether it finished or not. If one left no more than them
        // behind such a first file, that counts as damage, because nothing tells the two apart.
        if size == end || size > end + storage::PLACES {
            return Ok(());
        }
        // If a part of the two places is missing, they cannot be read, which is damage as well.
        let earlier = Place::at(&self.source, end)?;
        let own = Place::at(&self.source, end + storage::PLACE)?;
        // A new file has zeros where no state came before.
        if own != self.place || earlier != Place::default() && !earlier.is_sound(&self.source)? {
            return Err(OpenError::Damaged);
        }
        Ok(())
    }

    /// As for [`Self::verify`], but only the games. This is the check before they are all handed out,
    /// for example as PGN: no game needs the record of an earlier save.
    pub fn verify_games(&self) -> Result<(), OpenError> {
        Ok(State::verify(&self.source, &self.state.segments)?)
    }

    /// Reads the whole index and compares its checksums with the stored ones. An index is also
    /// damaged if it leaves so many games that they need one.
    ///
    /// Such a collection still answers everything from its games, but slowly.
    pub fn verify_index(&self) -> Result<(), OpenError> {
        let pieces = self.index.as_ref().map_or(&[][..], |index| &index.pieces);
        // One that could not be opened leaves all games.
        let covered = pieces.last().map_or(0, |piece| piece.covered.games);
        if self.index.is_none() && !self.state.indexes.is_empty()
            || self.game_count() - covered >= writer::UNINDEXED
        {
            return Err(OpenError::Damaged);
        }
        for piece in pieces {
            piece.verify()?;
        }
        Ok(())
    }

    /// Which database this is.
    #[must_use]
    pub fn id(&self) -> DatabaseId {
        self.state.id
    }

    /// The number of games in the collection.
    #[must_use]
    pub fn game_count(&self) -> u64 {
        self.state.games()
    }

    /// When the collection was saved and how many games it had then, from the last time to the
    /// first. The times are milliseconds since 1970. A damaged record ends this with an error.
    pub fn saves(&self) -> impl Iterator<Item = Result<(u64, u64), OpenError>> + '_ {
        self.past_saves(VERSION).map(|save| {
            let save = save?;
            Ok((save.saved, save.games))
        })
    }

    /// The saves from the last to the first in a file of this format version.
    fn past_saves(&self, version: u32) -> impl Iterator<Item = io::Result<Save>> + '_ {
        let mut next = Some(self.place.offset);
        iter::from_fn(move || {
            let offset = next.take()?;
            let save = Save::read(version, &self.source, offset);
            // Each state lies behind the one before it, so this ends.
            next = save
                .as_ref()
                .ok()
                .map(|save| save.previous)
                .filter(|previous| (storage::HEADER..offset).contains(previous));
            Some(save)
        })
    }

    /// The saves that a new file remembers. A damaged record of an earlier save ends the list, as
    /// nobody can tell what came before it. No game needs these records.
    fn kept_saves(&self, version: u32) -> io::Result<Vec<Save>> {
        let mut saves = Vec::new();
        for save in self.past_saves(version) {
            match save {
                Err(error) if error.kind() == io::ErrorKind::InvalidData && !saves.is_empty() => {
                    break;
                }
                save => saves.push(save?),
            }
        }
        Ok(saves)
    }

    /// Reads games in stored order. Each call starts again at the first game.
    /// The iterator stops after the first read or decoding error.
    pub fn games(
        &mut self,
    ) -> Result<impl Iterator<Item = Result<Game, OpenError>> + '_, OpenError> {
        self.games_from(0, codec::Location::default())
    }

    /// Reads games in stored order, starting with the one that has this original number.
    /// The iterator stops after the first read or decoding error.
    pub fn games_starting_at(
        &self,
        number: NonZeroU64,
    ) -> Result<impl Iterator<Item = Result<Game, OpenError>> + '_, OpenError> {
        let target = (number.get() - 1).min(self.game_count());
        let (first, location) = self.near(target);
        let mut decoder = codec::Decoder::new(self, first, location)?;
        for _ in first..target {
            decoder.skip_stored_game()?;
        }
        Ok(remaining_games(decoder))
    }

    fn games_from(
        &self,
        number: u64,
        location: codec::Location,
    ) -> Result<impl Iterator<Item = Result<Game, OpenError>> + '_, OpenError> {
        Ok(remaining_games(codec::Decoder::new(
            self, number, location,
        )?))
    }

    /// Reads the games after these.
    fn decoder_after(&self, covered: Covered) -> io::Result<codec::Decoder<'_>> {
        if covered.games == 0 {
            codec::Decoder::new(self, 0, covered.location)
        } else {
            codec::Decoder::for_few_games(self, covered.games, covered.location)
        }
    }

    /// The number of a game shortly before this one, and where it lies. Without a sound index
    /// that is the first game.
    fn near(&self, number: u64) -> (u64, codec::Location) {
        let near = self.index.as_ref().map(|index| index.near(number));
        near.and_then(Result::ok).unwrap_or_default()
    }

    fn reader(&self, part: usize, position: u64) -> io::Result<PartReader<'_>> {
        let mut reader = PartReader::new(&self.source, &self.state.segments, part, position)?;
        reader.stop = self.stop.as_deref();
        Ok(reader)
    }
}

fn remaining_games(
    mut decoder: codec::Decoder<'_>,
) -> impl Iterator<Item = Result<Game, OpenError>> + '_ {
    let mut finished = false;
    iter::from_fn(move || {
        if finished {
            return None;
        }
        let next = decoder.next_game();
        finished = !matches!(next, Ok(Some(_)));
        next.map_err(OpenError::from).transpose()
    })
}

fn read_bytes<const N: usize>(source: &mut impl Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The name of the lock that says that the program of a folder still runs.
const LOCK: &str = "lock";
/// The name of the lock before it is locked.
const NEW_LOCK: &str = "new-lock";
/// The name of the lock while its folder can hold a file of another program.
const KEPT_LOCK: &str = "kept-lock";
/// What follows the name of a folder that is being removed.
const REMOVED: &str = "-removed";

/// A folder for unfinished files, with the lock that says its program still runs.
struct StagingDirectory(PathBuf, Once, Mutex<Option<File>>);

impl StagingDirectory {
    fn beside(target: &Path) -> io::Result<Self> {
        let name = target.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let directory = DirBuilder::new();
        #[cfg(unix)]
        let directory = {
            use std::os::unix::fs::DirBuilderExt as _;
            let mut directory = directory;
            directory.mode(0o700);
            directory
        };
        loop {
            let number = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let temporary = format!(".zobrist-{}-{number}", process::id());
            if name.eq_ignore_ascii_case(temporary.as_str()) {
                continue;
            }
            let path = parent.join(temporary);
            match directory.create(&path) {
                Ok(()) => return Ok(Self(path, Once::new(), Mutex::default())),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Where the unfinished file for this target lies in the folder. It already has the name of its
    /// target: for a moment after the file takes its place, macOS still resolves the path of the
    /// target to the name that the file had here. Another save would then write to that name.
    fn file(&self, target: &Path) -> io::Result<PathBuf> {
        let name = target.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let is_lock = |lock: &str| name.eq_ignore_ascii_case(lock);
        let taken = [LOCK, NEW_LOCK, KEPT_LOCK].into_iter().any(is_lock);
        Ok(self.0.join(if taken { "file".as_ref() } else { name }))
    }

    /// Tells other programs that this folder is in use until it is removed. Without support for
    /// locks it stays unmarked, and nobody else removes it.
    fn claim(&self) {
        let unlocked = self.0.join(NEW_LOCK);
        // Nobody may see the lock file before it is locked.
        if let Ok(lock) = File::create_new(&unlocked)
            && lock.try_lock().is_ok()
            && fs::rename(unlocked, self.0.join(LOCK)).is_ok()
        {
            *self.2.lock().unwrap_or_else(PoisonError::into_inner) = Some(lock);
        }
    }

    /// Removes the folders beside the target whose programs were killed before they finished. Only
    /// what another program saved stays.
    fn sweep(target: &Path) {
        let entries = target.parent().and_then(|parent| fs::read_dir(parent).ok());
        for entry in entries.into_iter().flatten().flatten() {
            let name = entry.file_name();
            let name = name.to_str().unwrap_or_default();
            let half_removed = name.strip_suffix(REMOVED);
            let numbers = half_removed
                .unwrap_or(name)
                .strip_prefix(".zobrist-")
                .and_then(|name| name.split_once('-'));
            let path = entry.path();
            let is_left = |lock: &str| {
                // Network folders lock only files that are open for writing.
                let lock = File::options().write(true).open(path.join(lock));
                lock.is_ok_and(|lock| lock.try_lock().is_ok())
            };
            if let Some((process, number)) = numbers
                && process.parse::<u32>().is_ok()
                && number.parse::<u64>().is_ok()
            {
                if half_removed.is_some() {
                    fs::remove_dir_all(&path).ok();
                } else if is_left(LOCK) || is_left(KEPT_LOCK) && Self::holds_only_its_own(&path) {
                    Self::delete(&path);
                }
            }
        }
    }

    /// Lets other programs remove the folder from now on only if it holds no other file than these
    /// once this program has stopped. They look for the lock by its name. Without support for locks
    /// there is none, and they leave the folder alone.
    #[cfg(target_os = "linux")]
    fn keep_others(&self, own: [&fs::Metadata; 2]) -> io::Result<()> {
        use std::io::Write as _;
        let lock = self.2.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut lock) = lock.as_ref() {
            lock.write_all(own.map(Self::version).concat().as_bytes())?;
            fs::rename(self.0.join(LOCK), self.0.join(KEPT_LOCK))?;
        }
        Ok(())
    }

    /// Lets other programs remove the folder once this one has stopped.
    #[cfg(target_os = "linux")]
    fn keep_nothing(&self) {
        fs::rename(self.0.join(KEPT_LOCK), self.0.join(LOCK)).ok();
    }

    /// Leaves the folder in its place for good.
    #[cfg(target_os = "linux")]
    fn keep(&self) {
        self.1.call_once(|| {
            if let Some(lock) = &*self.2.lock().unwrap_or_else(PoisonError::into_inner) {
                lock.set_len(0).ok();
            }
        });
    }

    /// A line that tells a version of a file from all others in its folder, also after a rename.
    #[cfg(target_os = "linux")]
    fn version(file: &fs::Metadata) -> String {
        use std::os::unix::fs::MetadataExt as _;
        let [number, length] = [file.ino(), file.len()];
        format!("{number} {length} {} {}\n", file.mtime(), file.mtime_nsec())
    }

    /// Whether the folder holds only files that its program named with [`Self::keep_others`].
    #[cfg(target_os = "linux")]
    fn holds_only_its_own(path: &Path) -> bool {
        let Ok(own) = fs::read_to_string(path.join(KEPT_LOCK)) else {
            return false;
        };
        let is_own = |entry: io::Result<fs::DirEntry>| {
            let entry = entry?;
            let version = Self::version(&entry.metadata()?);
            let named = own.split_inclusive('\n').any(|line| line == version);
            io::Result::Ok(named || entry.file_name() == KEPT_LOCK)
        };
        fs::read_dir(path)
            .is_ok_and(|mut entries| entries.all(|entry| is_own(entry).unwrap_or(false)))
    }

    /// Only the exchange of two files needs such folders, and only Linux uses it.
    #[cfg(not(target_os = "linux"))]
    fn holds_only_its_own(_path: &Path) -> bool {
        false
    }

    fn remove(&self) {
        self.1.call_once(|| {
            // Windows removes no folder with an open file in it.
            drop(self.2.lock().unwrap_or_else(PoisonError::into_inner).take());
            Self::delete(&self.0);
        });
    }

    fn delete(path: &Path) {
        // If this is interrupted, the lock can be gone before the games. The name then says that
        // the rest may go. Neither step follows a link that somebody put in place of the folder.
        let mut removed = path.as_os_str().to_owned();
        removed.push(REMOVED);
        let renamed = fs::rename(path, &removed).is_ok();
        fs::remove_dir_all(if renamed { Path::new(&removed) } else { path }).ok();
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        self.remove();
    }
}

/// An open file that can have a lock, which ends with this value. To close the file is not enough:
/// a program that another thread starts just then holds a copy of it, with the lock, until it
/// runs.
struct Locked(File);

impl Deref for Locked {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        self.0.unlock().ok();
    }
}

/// The open folder that holds a file.
struct Folder(File);

impl Folder {
    fn of(file: &Path) -> io::Result<Self> {
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            // Opening a directory requires FILE_FLAG_BACKUP_SEMANTICS.
            options.write(true).custom_flags(0x0200_0000);
        }
        let path = file.parent().ok_or(io::ErrorKind::InvalidInput)?;
        options.open(path).map(Self)
    }

    /// Waits until the names of the files in this folder are on the disk. Until then a power cut
    /// can undo that a file got its name.
    fn sync(&self) -> io::Result<()> {
        match self.0.sync_all() {
            // Some network folders do not know this request, so there is nothing to wait for.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
                ) =>
            {
                Ok(())
            }
            synced => synced,
        }
    }
}
