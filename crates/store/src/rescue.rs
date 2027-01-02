//! Takes the games that can still be read out of a damaged database.
//!
//! The header names the state of a save, the state has a checksum for the block table of each
//! segment, and the table has one for each block. What is read along this chain is what was saved.
//! A rescue adds two ways to go on where the chain is broken:
//!
//! - It reads the blocks of a table that is damaged itself. They fit their checksums there, but the
//!   table can be that of another save, with the blocks that belong to it.
//! - It takes places and tag values from an index. Nothing ties an index to its games, because a
//!   wrong one costs a search only time.
//!
//! What comes from there can be wrong, so the rescue keeps track of it and names these games. They
//! are not confirmed by what follows, even if the reading ends where it should: two games that
//! changed places, or a start in the middle of a row, can lead to the same end.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::mem;
use std::ops::RangeInclusive;
use std::path::Path;
use std::slice;
use std::sync::Arc;

use zobrist_core::game::{Game, GameBuilder, Tag};
use zobrist_core::rules::ChessPosition;

use crate::codec::{
    Header, MAX_STORED_GAME_SIZE, damaged, read_number, read_texts, skip_annotations,
};
use crate::storage::{
    ANNOTATIONS, GAMES, HEADER, MOVES, NAMES, NEWEST, PLACE, PLACES, PartReader, Place, Save,
    Source, State, StoredSegment, VALUES,
};
use crate::{Database, DatabaseWriter, MAGIC, OpenError, PendingWrite, VERSION};

/// What a rescue could save. A game that is in none of these lists came out exactly as it was
/// saved. Unless [`is_complete`](Self::is_complete) says so, the new database is not a full copy.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use = "it names the games that are missing, not complete or maybe wrong"]
pub struct Rescue {
    /// How many games the new database has. Those that lack something or may be wrong count too.
    pub games: u64,
    /// The games in the new database that lack something, in ascending order.
    pub incomplete: Vec<IncompleteGame>,
    /// The games in the new database that may be wrong, in ascending order. What told where they
    /// lie is damaged itself, so they can be as in an older version of the file, or mixed up with
    /// another game. A game can be incomplete as well.
    pub maybe_wrong: Vec<MaybeWrongGame>,
    /// The games that are not in the new database, in ascending order.
    pub missing: Vec<MissingGames>,
    /// Which save of the damaged database the games are from.
    pub save: RescuedSave,
}

impl Rescue {
    /// Whether the new database has every game of the last save without any change, as far as the
    /// file tells of its [last save](RescuedSave).
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.incomplete.is_empty()
            && self.maybe_wrong.is_empty()
            && self.missing.is_empty()
            && self.save == RescuedSave::Last
    }

    /// How many games of the last save are not in the new database, also those that an earlier save
    /// did not have yet. `None` if the file does not tell how many games the last save had.
    #[must_use]
    pub fn missing_games(&self) -> Option<u64> {
        if let RescuedSave::Earlier {
            games_in_last_save, ..
        } = self.save
        {
            return games_in_last_save?.checked_sub(self.games);
        }
        let counts = self.missing.iter().map(|missing| {
            let (first, last) = (missing.numbers.start(), missing.numbers.end());
            last - first + 1
        });
        Some(counts.sum())
    }
}

/// A rescued game without what could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IncompleteGame {
    /// The number that the game had in the damaged database.
    pub number: u64,
    /// Its number in the new one.
    pub new_number: u64,
    /// What it lacks. A single damaged block can take the same from every game, so they share this.
    pub lacks: Arc<Lacks>,
}

/// What a game lacks. Its moves and its result are always there.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Lacks {
    /// The names of the tags whose values could not be read.
    pub tags: Vec<String>,
    /// How many more tags it lacks because even their names could not be read.
    pub unnamed_tags: u64,
    /// Whether all its comments, symbols and variations are missing.
    pub annotations: bool,
}

/// A rescued game that nothing proves to be as it was saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaybeWrongGame {
    /// The number that the game had in the damaged database.
    pub number: u64,
    /// Its number in the new one.
    pub new_number: u64,
}

/// Games whose moves could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingGames {
    /// The numbers that the games had in the damaged database.
    pub numbers: RangeInclusive<u64>,
    /// The tags that can still be read, so that the player can look for the game elsewhere. Only an
    /// entry for a single game has them, and only if they are certain.
    pub known_tags: Vec<Tag>,
}

/// Which save the rescued games are from.
///
/// This is only as good as what the file still tells. If its start and its end are both from an
/// older version of the file, the rescue cannot tell that there was a newer one.
///
/// The times are milliseconds since 1970. They are a hint, because no checksum ties them to the
/// games.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RescuedSave {
    /// The last one. The start of the file names it, and nothing lies behind it.
    Last,
    /// The one at the end of the file. The start of the file is damaged or names the save before, so
    /// nothing says that this save was finished. Nothing speaks of a later one either.
    AtTheEnd {
        /// When it was saved, as a hint.
        saved: u64,
    },
    /// An earlier one, as far as the file tells: its start names a save that cannot be read, or
    /// something lies behind this one. That can also be a save that was never finished. A game that
    /// was added later is missing and in none of the lists, and a game that was replaced later is as
    /// it was before.
    Earlier {
        /// When it was saved, as a hint.
        saved: u64,
        /// How many games the save at the end of the file had. `None` if that is damaged, or if it
        /// cannot be the last one.
        games_in_last_save: Option<u64>,
    },
}

/// Writes every game that can still be read in a damaged database into a new one, and says which
/// games are missing, not complete or maybe wrong. The damaged file stays as it is.
///
/// Nothing else gives out a part of a database: an export or a backup of a damaged one is refused.
/// The new database has an ID of its own, because its games can have other numbers. If a damaged
/// database has no game that can be read, there is no new one. The owner must call
/// [`PendingWrite::finish`] afterwards.
pub fn rescue_games(damaged: &Path, target: &Path, task: &PendingWrite) -> io::Result<Rescue> {
    rescue(Source::new(File::open(damaged)?), target, task)
}

fn rescue(damaged: Source, target: &Path, task: &PendingWrite) -> io::Result<Rescue> {
    let (database, save) = last_readable(damaged, task)?;
    let mut output = DatabaseWriter::create_for_task(target, task)?;
    let mut games = Games::of(&database, task)?;
    let mut rescue = Rescue {
        games: 0,
        incomplete: Vec::new(),
        maybe_wrong: Vec::new(),
        missing: Vec::new(),
        save,
    };
    let mut known = HashSet::new();
    for index in 0..database.game_count() {
        task.check()?;
        let number = index + 1;
        let Found { game, lacks, sure } = match games.read(index)? {
            Ok(found) => found,
            Err(known_tags) => {
                rescue.miss(number, known_tags);
                continue;
            }
        };
        output.push(&game)?;
        rescue.games += 1;
        let new_number = rescue.games;
        if !sure {
            rescue
                .maybe_wrong
                .push(MaybeWrongGame { number, new_number });
        }
        if lacks != Lacks::default() {
            let lacks = known.get(&lacks).cloned().unwrap_or_else(|| {
                let lacks = Arc::new(lacks);
                known.insert(Arc::clone(&lacks));
                lacks
            });
            rescue.incomplete.push(IncompleteGame {
                number,
                new_number,
                lacks,
            });
        }
    }
    games.find(database.game_count())?;
    if rescue.games == 0 && !rescue.is_complete() {
        return Err(io::Error::other(OpenError::Damaged));
    }
    output.finish_for_task(task, || ())?;
    Ok(rescue)
}

impl Rescue {
    fn miss(&mut self, number: u64, known_tags: Vec<Tag>) {
        if let Some(last) = self.missing.last_mut()
            && known_tags.is_empty()
            && last.known_tags.is_empty()
            && last.numbers.end() + 1 == number
        {
            last.numbers = *last.numbers.start()..=number;
        } else {
            let numbers = number..=number;
            self.missing.push(MissingGames {
                numbers,
                known_tags,
            });
        }
    }
}

/// Opens the last save that can be read, and says what the file tells of later ones.
fn last_readable(source: Source, task: &PendingWrite) -> io::Result<(Database, RescuedSave)> {
    let source = Arc::new(source);
    let size = source.file.metadata()?.len();
    let named = match Place::newest(&source, VERSION) {
        // What another version has written can mean something else.
        Err(error @ OpenError::Version { .. }) => return Err(io::Error::other(error)),
        Err(error @ OpenError::NotDatabase) if !has_version(&source) => {
            return Err(io::Error::other(error));
        }
        Err(_) => Place::at(&source, NEWEST).ok(),
        Ok(place) => Some(place),
    };
    let sound = |place| Some((place, State::of_rescue(&source, place).ok()?));
    let first = named.and_then(sound);
    let is_named = first.is_some();
    let found = match first {
        None => Place::search(&source, 0..size, task, sound)?,
        first => first,
    };
    let (place, state) = found.ok_or_else(|| io::Error::other(OpenError::Damaged))?;
    let saved = state.saved;
    let database = open(Arc::clone(&source), place, state)?;
    let is_end = database.end()? == size;
    let last = last_save(&source, size, named, is_named);
    let save = if is_end && is_named {
        RescuedSave::Last
    } else if is_end && last.is_some() {
        RescuedSave::AtTheEnd { saved }
    } else {
        // Its record can be whole although its games are lost. If it had fewer games than this
        // save, it is from an older and longer file that this one was written over.
        let games = last.and_then(|last| Save::read(VERSION, &source, last.offset).ok());
        let games = games.map(|save| save.games);
        RescuedSave::Earlier {
            saved,
            games_in_last_save: games.filter(|games| *games >= database.game_count()),
        }
    };
    Ok((database, save))
}

/// The place of the save that ends the file, unless the header names another one that is lost.
fn last_save(source: &Source, size: u64, named: Option<Place>, is_sound: bool) -> Option<Place> {
    let (named, end) = (named?, size.checked_sub(PLACES)?);
    let ends = |place: &Place| {
        let behind = place.offset.checked_add(u64::from(place.length));
        place.offset >= HEADER && behind == Some(end)
    };
    let Some(last) = Place::at(source, end + PLACE).ok().filter(ends) else {
        // Its own place behind it is damaged.
        return Some(named).filter(ends);
    };
    let known = is_sound
        // Another part of the header is damaged, or it has no place at all. The offset proves nothing,
        // because two saves of the same size can lie at the same place.
        || named.checksum == last.checksum
        || named == Place::default()
        // The header still names the save before.
        || Place::at(source, end).is_ok_and(|before| before == named);
    known.then_some(last)
}

/// Opens this state, without its index if the drive cannot read that.
fn open(source: Arc<Source>, place: Place, mut state: State) -> io::Result<Database> {
    Database::with_state(Arc::clone(&source), place, state.clone())
        .or_else(|_| {
            state.indexes.clear();
            Database::with_state(source, place, state)
        })
        .map_err(io::Error::other)
}

/// Whether the header names the current version, whatever stands before that.
fn has_version(source: &Source) -> bool {
    let mut version = [0; 4];
    let read = source.read(&mut version, MAGIC.len() as u64);
    read.is_ok() && u32::from_le_bytes(version) == VERSION
}

/// A game that could be read.
struct Found {
    game: Game,
    lacks: Lacks,
    /// Whether all of it is surely from this save.
    sure: bool,
}

/// The fields of a game in Games.
struct Row {
    header: Header,
    start: ChessPosition,
    /// The number of the name and that of the value for each tag.
    tags: Vec<(u64, u64)>,
}

/// A byte of a part where the next game starts.
#[derive(Clone, Copy)]
struct Start {
    at: u64,
    /// Whether this is surely the place in this save.
    sure: bool,
}

/// Reads the games one after the other, also behind a damaged block.
struct Games<'a> {
    database: &'a Database,
    texts: Texts,
    rows: PartReader<'a>,
    moves: PartReader<'a>,
    annotations: PartReader<'a>,
    /// Where the next game lies in Games, Moves and Annotations, as far as this is known.
    next: [Option<Start>; 3],
}

impl<'a> Games<'a> {
    fn of(database: &'a Database, task: &PendingWrite) -> io::Result<Self> {
        Ok(Self {
            database,
            texts: Texts::of(database, task)?,
            rows: database.reader(GAMES, 0)?,
            moves: database.reader(MOVES, 0)?,
            annotations: database.reader(ANNOTATIONS, 0)?,
            next: [None; 3],
        })
    }

    /// Reads the game with this number, counting from zero, or else the tags that are still known
    /// for certain. The numbers have to follow each other.
    fn read(&mut self, number: u64) -> io::Result<Result<Found, Vec<Tag>>> {
        // All that a game has in these three parts lies in one segment.
        let proven = self.find(number)?.is_some_and(is_proven);
        let [row, moves, annotations] = mem::take(&mut self.next);
        let Some((place, row)) = row.and_then(|place| Some((place, self.read_row(place.at).ok()?)))
        else {
            return Ok(Err(Vec::new()));
        };
        let annotated = row.header.annotated();
        let sure = place.sure && proven;
        let after = |place: Start, at| Start {
            at,
            sure: place.sure && sure,
        };
        self.next = [
            Some(after(place, self.rows.position)),
            moves.and_then(|place| {
                let end = place.at.checked_add(row.header.moves)?;
                Some(after(place, end))
            }),
            annotations.and_then(|place| {
                if annotated {
                    self.annotations.seek(place.at).ok()?;
                    skip_annotations(&mut self.annotations).ok()?;
                    return Some(after(place, self.annotations.position));
                }
                Some(after(place, place.at))
            }),
        ];
        let Some((tags, mut lacks, tags_sure)) = self.texts.tags(&row.tags) else {
            return Ok(Err(Vec::new()));
        };
        let known_tags = if sure && tags_sure {
            tags.clone()
        } else {
            Vec::new()
        };
        // Their end is known only if all of them could be read.
        let annotations = annotations.filter(|_| annotated && self.next[ANNOTATIONS].is_some());
        lacks.annotations = annotated && annotations.is_none();
        let Some(moves) = moves else {
            return Ok(Err(known_tags));
        };
        let game = (|| {
            self.moves.seek(moves.at)?;
            let annotations = match annotations {
                Some(place) => {
                    self.annotations.seek(place.at)?;
                    Some(&mut self.annotations)
                }
                None => None,
            };
            let builder = GameBuilder::new(tags, row.start);
            row.header.read_game(builder, &mut self.moves, annotations)
        })();
        let places_sure = moves.sure && annotations.is_none_or(|place| place.sure);
        Ok(game.map_err(|_| known_tags).map(|game| Found {
            game,
            lacks,
            sure: sure && tags_sure && places_sure,
        }))
    }

    /// Finds the next game if the file names its place, and returns its segment.
    fn find(&mut self, number: u64) -> io::Result<Option<&'a StoredSegment>> {
        let state = &self.database.state;
        let segments = &state.segments;
        let own =
            segments.partition_point(|stored| stored.games_before + stored.segment.games <= number);
        let own = segments.get(own);
        let starts = match own {
            Some(stored) if stored.games_before == number => Some(stored.before),
            Some(_) => None,
            None => Some(state.lengths()),
        };
        if let Some(starts) = starts {
            for (next, at) in self.next.iter_mut().zip(starts) {
                let before = next.replace(Start { at, sure: true });
                // No damage leads to this. The file was written wrongly.
                if before.is_some_and(|before| before.sure && before.at != at) {
                    return Err(damaged());
                }
            }
        } else if self.next.iter().any(Option::is_none)
            && let Some(index) = &self.database.index
            && let Ok((first, place)) = index.near(number)
            && first == number
        {
            let places = [place.games, place.move_index, place.annotations];
            let agrees = |(next, at): (&Option<Start>, u64)| next.is_none_or(|next| next.at == at);
            if self.next.iter().zip(places).all(agrees) {
                for (next, at) in self.next.iter_mut().zip(places) {
                    next.get_or_insert(Start { at, sure: false });
                }
            }
        }
        Ok(own)
    }

    fn read_row(&mut self, place: u64) -> io::Result<Row> {
        let rows = &mut self.rows;
        rows.seek(place)?;
        let header = Header::read(rows)?;
        let start = header.start(rows)?;
        let mut tags = Vec::new();
        for _ in 0..read_number(rows)? {
            let tag = (read_number(rows)?, read_number(rows)?);
            // One more than a game can have is enough to refuse it.
            if tags.len() <= MAX_STORED_GAME_SIZE / mem::size_of::<Tag>() {
                tags.push(tag);
            }
        }
        Ok(Row {
            header,
            start,
            tags,
        })
    }
}

/// Whether what its blocks hold is surely from this save.
fn is_proven(stored: &StoredSegment) -> bool {
    !stored.blocks.unproven
}

/// The tag names and values whose numbers are known.
struct Texts {
    /// Nothing tells the numbers of the names behind one that cannot be read.
    names: Prefix,
    values: Prefix,
    /// Values that do not surely follow from those, by their numbers, and whether they are sure.
    later: HashMap<u64, (Box<str>, bool)>,
}

/// The texts of a part before the first one that cannot be read.
#[derive(Default)]
struct Prefix {
    texts: Vec<Box<str>>,
    /// How many of them are surely from this save.
    sure: usize,
    /// Whether these are all texts of the part.
    whole: bool,
}

impl Prefix {
    fn of(database: &Database, part: usize, task: &PendingWrite) -> io::Result<Self> {
        let mut prefix = Self::default();
        let mut sure = true;
        for stored in &database.state.segments {
            task.check()?;
            let (mut texts, end) = own_texts(database, stored, part)?;
            sure &= is_proven(stored) || stored.segment.lengths[part] == 0;
            prefix.texts.append(&mut texts);
            if sure {
                prefix.sure = prefix.texts.len();
            }
            if end.is_err() {
                return Ok(prefix);
            }
        }
        prefix.whole = true;
        Ok(prefix)
    }

    fn get(&self, number: u64) -> Option<(&str, bool)> {
        let index = usize::try_from(number).ok()?;
        Some((self.texts.get(index)?, index < self.sure))
    }
}

/// The texts that lie in this segment, which has only whole ones.
fn own_texts(
    database: &Database,
    stored: &StoredSegment,
    part: usize,
) -> io::Result<(Vec<Box<str>>, io::Result<()>)> {
    let (segment, start) = (slice::from_ref(stored), stored.before[part]);
    let reader = PartReader::new(&database.source, segment, part, start)?;
    Ok(read_texts(reader))
}

impl Texts {
    fn of(database: &Database, task: &PendingWrite) -> io::Result<Self> {
        let names = Prefix::of(database, NAMES, task)?;
        let values = Prefix::of(database, VALUES, task)?;
        let (sure, all) = (values.sure as u64, database.state.values);
        // No damage leads to this. The file was written wrongly.
        if sure > all || values.whole && values.sure == values.texts.len() && sure < all {
            return Err(damaged());
        }
        let mut later = HashMap::new();
        // The number of all values is known, so those at the end can be counted from there.
        let mut last = all;
        let mut proven = true;
        for stored in database.state.segments.iter().rev() {
            if last == sure {
                break;
            }
            task.check()?;
            let (texts, end) = own_texts(database, stored, VALUES)?;
            let first = last.checked_sub(texts.len() as u64);
            let Some(first) = first.filter(|first| end.is_ok() && *first >= sure) else {
                break;
            };
            proven &= is_proven(stored) || stored.segment.lengths[VALUES] == 0;
            later.extend((first..).zip(texts.into_iter().map(|text| (text, proven))));
            last = first;
        }
        if let Some(index) = &database.index {
            let mut part = database.reader(VALUES, 0)?;
            let end = last.min(index.covered.values);
            let mut next = values.texts.len() as u64;
            while next < end {
                task.check()?;
                // An error leaves out the group that holds the next value.
                let read = index.visit_values(&mut part, next..end, |number, text| {
                    let text = str::from_utf8(text).map_err(|_| damaged())?;
                    later.insert(number, (text.into(), false));
                    next = number + 1;
                    Ok(())
                });
                if read.is_err() {
                    next += 1;
                }
            }
        }
        Ok(Self {
            names,
            values,
            later,
        })
    }

    fn value(&self, number: u64) -> Option<(&str, bool)> {
        let later = || {
            let (text, sure) = self.later.get(&number)?;
            Some((&**text, *sure))
        };
        let first = self.values.get(number);
        first.filter(|(_, sure)| *sure).or_else(later).or(first)
    }

    /// The tags with these numbers that can be read, what is missing, and whether these tags are
    /// sure. Returns nothing if they are more than a game can have.
    fn tags(&self, numbers: &[(u64, u64)]) -> Option<(Vec<Tag>, Lacks, bool)> {
        let texts = |&(name, value): &(u64, u64)| (self.names.get(name), self.value(value));
        let length = |text: Option<(&str, bool)>| text.map_or(0, |(text, _)| text.len());
        // Many tags can share one long text, so nothing is copied before this is known.
        let sizes = numbers.iter().map(texts).map(|(name, value)| {
            let texts = length(name) + length(value);
            mem::size_of::<Tag>() + texts
        });
        if sizes.sum::<usize>() > MAX_STORED_GAME_SIZE {
            return None;
        }
        let mut tags = Vec::new();
        let mut lacks = Lacks::default();
        let mut all_sure = true;
        for (name, value) in numbers.iter().map(texts) {
            all_sure &= [name, value].iter().flatten().all(|(_, sure)| *sure);
            match (name, value) {
                (Some((name, _)), Some((value, _))) => tags.push(Tag {
                    name: name.to_owned(),
                    value: value.to_owned(),
                }),
                (Some((name, _)), None) => lacks.tags.push(name.to_owned()),
                (None, _) => lacks.unnamed_tags += 1,
            }
        }
        Some((tags, lacks, all_sure))
    }
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::sync::atomic::Ordering;

    use zobrist_core::game::Outcome;

    use super::*;
    use crate::StagingDirectory;

    /// A database with an index, and the folder that holds it.
    fn saved() -> io::Result<(StagingDirectory, Database)> {
        let folder = StagingDirectory::beside(&env::temp_dir().join("rescue.zobrist"))?;
        let path = folder.0.join("games.zobrist");
        let mut writer = DatabaseWriter::create(&path)?;
        for number in 0..140 {
            let tag = Tag {
                name: "White".to_owned(),
                value: format!("Player {number}"),
            };
            let game = GameBuilder::new(vec![tag], ChessPosition::default());
            writer.push(&game.finish(Outcome::Unknown))?;
        }
        writer.finish()?;
        let database = Database::open(&path).map_err(io::Error::other)?;
        Ok((folder, database))
    }

    #[test]
    fn an_index_that_the_drive_cannot_read_costs_no_game() -> io::Result<()> {
        let (folder, database) = saved()?;
        let (start, length) = database.state.indexes[0];
        let mut without = 0;
        // The start of the last bytes of the index, which say where the rest lies, is among these.
        for offset in start..start + length {
            let source = Source::new(database.source.file.try_clone()?);
            source.unreadable.store(offset, Ordering::Relaxed);
            let source = Arc::new(source);
            let strict = Database::with_state(
                Arc::clone(&source),
                database.place,
                State::clone(&database.state),
            );
            if strict.is_ok() {
                continue;
            }
            without += 1;
            let source = Arc::into_inner(source).ok_or(io::ErrorKind::Other)?;
            let target = folder.0.join(format!("{offset}.zobrist"));
            let rescue = rescue(source, &target, &PendingWrite::default())?;
            assert!(rescue.is_complete() && rescue.games == 140);
        }
        assert!(without > 0);
        Ok(())
    }

    #[test]
    fn a_search_for_saves_and_texts_can_be_cancelled() -> io::Result<()> {
        let (_folder, database) = saved()?;
        let size = database.source.file.metadata()?.len();
        let task = PendingWrite::default();
        let search = |range| Place::search(&database.source, range, &task, Some);
        let empty = 0..database.place.offset;
        assert_eq!(search(0..size)?, Some(database.place));
        assert_eq!(search(empty.clone())?, None);
        assert!(Texts::of(&database, &task).is_ok());
        task.abandon();
        let cancelled = [
            search(0..size).err(),
            search(empty).err(),
            Texts::of(&database, &task).err(),
        ];
        for error in cancelled {
            assert_eq!(
                error.map(|error| error.kind()),
                Some(io::ErrorKind::Interrupted)
            );
        }
        Ok(())
    }
}
