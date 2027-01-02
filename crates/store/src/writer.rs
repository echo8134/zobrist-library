//! Writes games, their position indexes and the state that names them behind what a file holds.

use std::fs::{self, File};
use std::io;
use std::mem;
use std::num::NonZeroU64;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tempfile::TempPath;
use zobrist_core::game::Game;

use crate::codec::{Decoder, Encoder, damaged};
use crate::compose::replace_alone;
use crate::index_file::{Covered, PositionIndex};
use crate::packing;
use crate::storage::{
    ANNOTATIONS, BLOCK, Blocks, GAMES, MOVES, NAMES, NEWEST, PARTS, PLACES, PartReader, Place,
    Save, Segment, Source, State, StoredSegment, VALUES,
};
use crate::unused::{self, Unused};
use crate::{Database, DatabaseId, Folder, MAGIC, PendingWrite, StagingDirectory, VERSION};

/// Games wait in memory until they have this many bytes, and larger segments stay as they are.
const SEGMENT: u64 = 64 * 1024 * 1024;
/// A search replays this many games without a noticeable wait.
pub(super) const UNINDEXED: u64 = 128;
/// An index of more games is not written again with the games that follow them.
const LARGE_INDEX: u64 = 100_000;
/// Superseded bytes that a file may hold whatever its size.
const SMALL: u64 = 1024 * 1024;
/// A file of at most this many bytes is written again whenever a game is replaced, so that nobody
/// finds the earlier game in it. A larger one would make the player wait for the disk.
const FORGETTING: u64 = 10 * 1024 * 1024;
/// The share of a collection that superseded bytes may add to its file, as one part in this many.
const SUPERSEDED: u64 = 8;

/// Writes bytes one after the other.
pub(super) struct Output {
    source: Arc<Source>,
    /// Where the next byte goes.
    pub offset: u64,
    waiting: Vec<u8>,
}

impl Output {
    fn new(source: Arc<Source>, offset: u64) -> Self {
        Self {
            source,
            offset,
            waiting: Vec::new(),
        }
    }

    pub(super) fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        const WAITING: usize = 1024 * 1024;
        self.waiting.extend_from_slice(bytes);
        self.offset += bytes.len() as u64;
        if self.waiting.len() >= WAITING {
            self.flush()?;
        }
        Ok(())
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        let start = self.offset - self.waiting.len() as u64;
        self.source.write(&self.waiting, start)?;
        self.waiting.clear();
        Ok(())
    }
}

/// A game that takes the place of an earlier one. Its bytes replace those of the earlier game in
/// Games, Moves and Annotations. New tag names and values follow the others, so that no other
/// game has to name its own differently.
pub(super) struct Exchange {
    /// The game's number, counting from zero.
    pub game: u64,
    /// Where the earlier game lies in each part.
    pub earlier: [Range<u64>; PARTS],
    pub bytes: [Vec<u8>; PARTS],
    encoder: Encoder,
}

impl Exchange {
    /// Encodes the game for the place of the one with this number, and returns that one too.
    /// Without such a number there is none.
    pub(super) fn new(
        collection: &Database,
        number: NonZeroU64,
        game: &Game,
    ) -> io::Result<Option<(Self, Game)>> {
        let index = number.get() - 1;
        if index >= collection.game_count() {
            return Ok(None);
        }
        let (first, location) = collection.near(index);
        let mut decoder = Decoder::for_few_games(collection, first, location)?;
        for _ in first..index {
            decoder.skip_stored_game()?;
        }
        let start = decoder.location();
        let stored = decoder.next_game()?.ok_or_else(damaged)?;
        let end = decoder.location();
        let mut encoder = Encoder::after(collection)?;
        let mut bytes = <[Vec<u8>; PARTS]>::default();
        encoder.push(game, &mut bytes)?;
        let mut earlier = collection.state.lengths().map(|length| length..length);
        earlier[GAMES] = start.games..end.games;
        earlier[MOVES] = start.move_index..end.move_index;
        earlier[ANNOTATIONS] = start.annotations..end.annotations;
        let exchange = Self {
            game: index,
            earlier,
            bytes,
            encoder,
        };
        Ok(Some((exchange, stored)))
    }

    /// Which bytes of a part of this segment go, and which take their place, if any do.
    fn change(
        &self,
        segments: &[StoredSegment],
        place: usize,
        part: usize,
    ) -> Option<(Range<usize>, &[u8])> {
        if part == NAMES || part == VALUES {
            return None;
        }
        let earlier = &self.earlier[part];
        let span = |stored: &StoredSegment| {
            stored.before[part]..=stored.before[part] + stored.segment.lengths[part]
        };
        // The parts of an upgraded collection can lie in other segments than its games.
        let of_game = segments
            .iter()
            .position(|stored| self.game < stored.games_before + stored.segment.games)
            .filter(|own| span(&segments[*own]).contains(&earlier.start))
            .or_else(|| {
                let mut spans = segments.iter().map(span);
                spans.position(|span| span.contains(&earlier.start))
            });
        let bytes = if of_game == Some(place) {
            self.bytes[part].as_slice()
        } else {
            &[]
        };
        let span = span(&segments[place]);
        let within = |byte: u64| {
            let byte = byte.clamp(*span.start(), *span.end()) - span.start();
            usize::try_from(byte).unwrap_or(usize::MAX)
        };
        let gone = within(earlier.start)..within(earlier.end);
        (!gone.is_empty() || !bytes.is_empty()).then_some((gone, bytes))
    }

    fn touches(&self, segments: &[StoredSegment], place: usize) -> bool {
        (0..PARTS).any(|part| self.change(segments, place, part).is_some())
    }

    /// The bytes that the exchange supersedes in the segments.
    pub(super) fn superseded(&self, collection: &Database) -> u64 {
        let segments = &collection.state.segments;
        (0..segments.len())
            .filter(|place| self.touches(segments, *place))
            .map(|place| segments[place].segment.stored())
            .sum()
    }
}

/// Adds games to a file. They belong to the collection once the header names the new state.
pub(super) struct Growth {
    output: Output,
    state: State,
    /// The place of the state before, if this file has it.
    earlier: Place,
    /// The index of the earlier games, whose places `state` names.
    index: Option<Arc<PositionIndex>>,
    pub encoder: Encoder,
    /// The parts of the games that wait for their segment, and the number of these games.
    pub parts: [Vec<u8>; PARTS],
    pub games: u64,
}

impl Growth {
    /// Starts a new collection in an empty file.
    pub(super) fn create(file: File) -> io::Result<Self> {
        Self::with_id(DatabaseId::random()?, file)
    }

    fn with_id(id: DatabaseId, file: File) -> io::Result<Self> {
        let mut output = Output::new(Arc::new(Source::new(file)), 0);
        output.write(MAGIC)?;
        output.write(&VERSION.to_le_bytes())?;
        output.write(&Place::default().bytes())?;
        Ok(Self {
            output,
            state: State {
                id,
                ..State::default()
            },
            earlier: Place::default(),
            index: None,
            encoder: Encoder::default(),
            parts: Default::default(),
            games: 0,
        })
    }

    /// Continues a collection in its file, which `end` cuts where its newest save ends.
    pub(super) fn extend(earlier: &Database, exchange: Option<&mut Exchange>) -> io::Result<Self> {
        // A torn header leads to the newest state only while nothing follows that. The last save
        // can have ended before it knew that the disk has the whole header.
        earlier.publish()?;
        earlier.source.file.sync_data()?;
        let end = earlier.end()?;
        earlier.source.file.set_len(end)?;
        let mut growth = Self {
            output: Output::new(Arc::clone(&earlier.source), end),
            state: State {
                previous: earlier.place.offset,
                ..State::clone(&earlier.state)
            },
            earlier: earlier.place,
            index: earlier.index.clone(),
            encoder: Encoder::default(),
            parts: Default::default(),
            games: 0,
        };
        if let Some(exchange) = &exchange {
            let segments = mem::take(&mut growth.state.segments);
            for (place, stored) in segments.iter().enumerate() {
                if exchange.touches(&segments, place) {
                    growth.copy_segment(earlier, place, Some(exchange), &Unused::default())?;
                    growth.write_segment(growth.state.segments.len())?;
                } else {
                    let blocks = Arc::clone(&stored.blocks);
                    growth.state.add(stored.segment, blocks);
                }
            }
        }
        growth.name_after(earlier, exchange)?;
        Ok(growth)
    }

    /// Lets the tag names and values that are new follow those of the collection.
    fn name_after(
        &mut self,
        earlier: &Database,
        exchange: Option<&mut Exchange>,
    ) -> io::Result<()> {
        if let Some(exchange) = exchange {
            self.encoder = mem::take(&mut exchange.encoder);
            for part in [NAMES, VALUES] {
                self.parts[part].extend_from_slice(&exchange.bytes[part]);
            }
        } else {
            self.encoder = Encoder::after(earlier)?;
        }
        Ok(())
    }

    /// Adds the games of a segment to the waiting ones.
    fn copy_segment(
        &mut self,
        earlier: &Database,
        place: usize,
        exchange: Option<&Exchange>,
        unused: &Unused,
    ) -> io::Result<()> {
        let stored = &earlier.state.segments[place];
        let segments = slice::from_ref(stored);
        for part in 0..PARTS {
            let start = stored.before[part];
            let mut reader = PartReader::new(&earlier.source, segments, part, start)?;
            let mut bytes = reader.read_vec(stored.segment.lengths[part])?;
            unused.clear(part, start, &mut bytes);
            let change =
                exchange.and_then(|exchange| exchange.change(&earlier.state.segments, place, part));
            if let Some((gone, new)) = change {
                bytes.splice(gone, new.iter().copied());
            }
            self.parts[part].append(&mut bytes);
        }
        self.games += stored.segment.games;
        Ok(())
    }

    /// Writes a segment as it is packed already. Only the blocks that hold an unused text are
    /// packed again.
    fn copy_packed(
        &mut self,
        earlier: &Database,
        place: usize,
        unused: &Unused,
        task: &PendingWrite,
    ) -> io::Result<()> {
        let stored = &earlier.state.segments[place];
        let segment = Segment {
            offset: self.output.offset,
            ..stored.segment
        };
        let texts = unused.within(stored);
        let mut blocks = Blocks::default();
        let mut block = Vec::new();
        let mut packed = Vec::new();
        let mut next = 0;
        for number in unused::blocks(&texts) {
            self.copy_blocks(earlier, place, next..number, &mut blocks, task)?;
            let start = (number * BLOCK) as u64;
            stored.block(&earlier.source, start, &mut block)?;
            unused::clear(&texts, start, &mut block);
            packed.clear();
            packing::pack(&block, &mut packed)?;
            blocks.add(&packed)?;
            self.output.write(&packed)?;
            next = number + 1;
        }
        let all = stored.blocks.count();
        self.copy_blocks(earlier, place, next..all, &mut blocks, task)?;
        self.add_segment(segment, blocks)
    }

    fn copy_blocks(
        &mut self,
        earlier: &Database,
        place: usize,
        numbers: Range<usize>,
        blocks: &mut Blocks,
        task: &PendingWrite,
    ) -> io::Result<()> {
        let stored = &earlier.state.segments[place];
        let bytes = blocks.copy(&stored.blocks, numbers)?;
        let start = stored.segment.offset;
        self.copy_bytes(
            &earlier.source,
            start + bytes.start..start + bytes.end,
            task,
        )
    }

    fn copy_bytes(
        &mut self,
        source: &Source,
        mut bytes: Range<u64>,
        task: &PendingWrite,
    ) -> io::Result<()> {
        const AT_ONCE: usize = 1024 * 1024;
        let mut buffer = Vec::new();
        while !bytes.is_empty() {
            task.check()?;
            let left = usize::try_from(bytes.end - bytes.start).unwrap_or(usize::MAX);
            buffer.resize(left.min(AT_ONCE), 0);
            source.read(&mut buffer, bytes.start)?;
            self.output.write(&buffer)?;
            bytes.start += buffer.len() as u64;
        }
        Ok(())
    }

    fn copy_indexes(&mut self, earlier: &Database, task: &PendingWrite) -> io::Result<()> {
        for &(offset, length) in &earlier.state.indexes {
            self.state.indexes.push((self.output.offset, length));
            self.copy_bytes(&earlier.source, offset..offset + length, task)?;
        }
        Ok(())
    }

    /// Starts to write a collection again in an empty file. It keeps its ID and remembers these
    /// saves, of which the last comes first.
    pub(super) fn with_saves(id: DatabaseId, saves: &[Save], file: File) -> io::Result<Self> {
        let mut growth = Self::with_id(id, file)?;
        for save in saves.iter().rev() {
            let previous = mem::replace(&mut growth.state.previous, growth.output.offset);
            growth.output.write(&Save { previous, ..*save }.bytes())?;
        }
        Ok(growth)
    }

    /// Continues a collection in an empty file, without the bytes that it no longer needs.
    pub(super) fn rewrite(
        earlier: &Database,
        saves: &[Save],
        exchange: Option<&mut Exchange>,
        unused: &Unused,
        file: File,
        task: &PendingWrite,
    ) -> io::Result<Self> {
        let mut growth = Self::with_saves(earlier.id(), saves, file)?;
        let segments = &earlier.state.segments;
        // Only an exchanged game tells already which segments will be written with what follows.
        let kept = exchange.as_ref().map_or(0, |exchange| {
            let texts = [NAMES, VALUES].map(|part| exchange.bytes[part].len() as u64);
            kept_before(segments, texts.iter().sum())
        });
        for place in 0..segments.len() {
            task.check()?;
            let exchange = exchange.as_deref();
            if place < kept && !exchange.is_some_and(|own| own.touches(segments, place)) {
                growth.copy_packed(earlier, place, unused, task)?;
                continue;
            }
            growth.copy_segment(earlier, place, exchange, unused)?;
            if place < kept || growth.waiting() >= SEGMENT / 2 {
                growth.write_segment(growth.state.segments.len())?;
            }
        }
        growth.name_after(earlier, exchange)?;
        growth.encoder.forget(&unused.numbers(NAMES, earlier)?);
        growth.index.clone_from(&earlier.index);
        growth.copy_indexes(earlier, task)?;
        Ok(growth)
    }

    /// Writes a collection as it was saved into an empty file, without the bytes that it no longer
    /// needs.
    pub(super) fn back_up(
        earlier: &Database,
        unused: &Unused,
        file: File,
        task: &PendingWrite,
    ) -> io::Result<Database> {
        let saves = earlier.kept_saves(VERSION)?;
        let mut growth = Self::with_saves(earlier.id(), &saves[1..], file)?;
        for place in 0..earlier.state.segments.len() {
            growth.copy_packed(earlier, place, unused, task)?;
        }
        growth.copy_indexes(earlier, task)?;
        let State {
            saved,
            name,
            values,
            ..
        } = *earlier.state;
        growth.state = State {
            saved,
            name,
            values,
            ..growth.state
        };
        growth.write_state()
    }

    /// Whether the file is so small that it is written again without an exchanged game.
    pub(super) fn forgets(earlier: &Database, exchange: Option<&Exchange>) -> bool {
        exchange.is_some() && earlier.place.end() <= FORGETTING
    }

    /// Whether the file would hold too many superseded bytes if the collection continued in it.
    pub(super) fn is_wasteful(earlier: &Database, exchange: Option<&Exchange>) -> bool {
        let held = earlier.state.held();
        let superseded = exchange.map_or(0, |exchange| exchange.superseded(earlier));
        earlier.place.end() - held + superseded > (held / SUPERSEDED).max(SMALL)
    }

    pub(super) fn push(&mut self, game: &Game) -> io::Result<()> {
        self.encoder.push(game, &mut self.parts)?;
        self.games += 1;
        self.write_full_segment()
    }

    pub(super) fn write_full_segment(&mut self) -> io::Result<()> {
        if self.waiting() >= SEGMENT {
            self.write_segment(self.state.segments.len())?;
        }
        Ok(())
    }

    fn waiting(&self) -> u64 {
        self.parts.iter().map(|part| part.len() as u64).sum()
    }

    /// Writes the waiting games behind these segments. The games of the later ones come first.
    fn write_segment(&mut self, kept: usize) -> io::Result<()> {
        let merged = self.state.segments.split_off(kept);
        if let Some(first) = merged.first() {
            for (part, added) in self.parts.iter_mut().enumerate() {
                let start = first.before[part];
                let length = merged.iter().map(|merged| merged.segment.lengths[part]);
                let mut bytes = PartReader::new(&self.output.source, &merged, part, start)?
                    .read_vec(length.sum())?;
                bytes.append(added);
                *added = bytes;
            }
            self.games += merged
                .iter()
                .map(|merged| merged.segment.games)
                .sum::<u64>();
        }
        let mut segment = Segment {
            offset: self.output.offset,
            games: mem::take(&mut self.games),
            ..Segment::default()
        };
        let mut blocks = Blocks::default();
        let mut block = Vec::with_capacity(BLOCK);
        let mut packed = Vec::new();
        let mut write = |block: &[u8]| {
            packed.clear();
            packing::pack(block, &mut packed)?;
            blocks.add(&packed)?;
            self.output.write(&packed)
        };
        for (length, part) in segment.lengths.iter_mut().zip(&mut self.parts) {
            *length = part.len() as u64;
            let mut bytes = part.as_slice();
            while !bytes.is_empty() {
                let (first, rest) = bytes.split_at(bytes.len().min(BLOCK - block.len()));
                block.extend_from_slice(first);
                bytes = rest;
                if block.len() == BLOCK {
                    write(&block)?;
                    block.clear();
                }
            }
            part.clear();
        }
        if !block.is_empty() {
            write(&block)?;
        }
        self.add_segment(segment, blocks)
    }

    /// Writes the table of a segment behind its blocks.
    fn add_segment(&mut self, mut segment: Segment, blocks: Blocks) -> io::Result<()> {
        let table = blocks.table();
        segment.packed = u64::from(blocks.end());
        segment.checksum = crc32fast::hash(&table);
        self.output.write(&table)?;
        self.output.flush()?;
        self.state.add(segment, Arc::new(blocks));
        Ok(())
    }

    /// Writes the waiting games, together with small segments before them, the index that they
    /// need and the new state. Returns the collection as it will be once the header names it.
    pub(super) fn finish(mut self, target: &Path, task: &PendingWrite) -> io::Result<Database> {
        // The last parts of an upgraded collection can follow all its games.
        if self.waiting() > 0 {
            self.write_segment(kept_before(&self.state.segments, self.waiting()))?;
        }
        self.state.values = self.encoder.values();
        self.write_index(target, task)?;
        let saved = SystemTime::now().duration_since(UNIX_EPOCH);
        let saved = saved.map_or(0, |time| time.as_millis());
        self.state.saved = u64::try_from(saved).unwrap_or(u64::MAX);
        self.state.name = getrandom::u64()?;
        let written = self.write_state()?;
        if written.index.is_none() && !written.state.indexes.is_empty() {
            return Err(damaged());
        }
        Ok(written)
    }

    /// Writes the new state. Returns the collection as it will be once the header names it.
    fn write_state(mut self) -> io::Result<Database> {
        let bytes = self.state.bytes();
        let place = Place::of(self.output.offset, &bytes)?;
        self.output.write(&bytes)?;
        self.output.write(&self.earlier.bytes())?;
        self.output.write(&place.bytes())?;
        self.output.flush()?;
        Database::at(self.output.source, place).map_err(io::Error::other)
    }

    /// Writes an index for the games that have none if they are many, and for those of small
    /// indexes before them.
    fn write_index(&mut self, target: &Path, task: &PendingWrite) -> io::Result<()> {
        let pieces = self.index.as_ref().map_or(&[][..], |index| &index.pieces);
        let covered = |kept: usize| {
            let last = kept.checked_sub(1).map(|last| pieces[last].covered);
            last.unwrap_or_default()
        };
        let all = self.state.games();
        let mut kept = pieces.len();
        if all - covered(kept).games >= UNINDEXED {
            while kept > 0 {
                let games = covered(kept).games - covered(kept - 1).games;
                let later = all - covered(kept).games;
                if games > later * 2 || games + later > LARGE_INDEX {
                    break;
                }
                kept -= 1;
            }
            let covered: Covered = covered(kept);
            let collection = Database {
                source: Arc::clone(&self.output.source),
                place: Place::default(),
                state: Arc::new(self.state.clone()),
                indexes: Arc::default(),
                index: self.index.clone(),
                stop: None,
            };
            let folder = task.stage(target, Ok)?;
            let place = collection.write_index(covered, &mut self.output, &folder, task)?;
            self.state.indexes.truncate(kept);
            self.state.indexes.push(place);
        } else {
            // Without damage this keeps them all.
            self.state.indexes.truncate(kept);
        }
        Ok(())
    }
}

/// How many of these segments stay as they are when this many bytes follow them in a new one.
fn kept_before(segments: &[StoredSegment], mut length: u64) -> usize {
    let mut kept = segments.len();
    // Sizes that at least double keep the number of segments small, and write each game again only
    // rarely.
    while let Some(last) = segments[..kept].last()
        && last.segment.length() <= length * 2
        && last.segment.length() + length <= SEGMENT
    {
        length += last.segment.length();
        kept -= 1;
    }
    kept
}

impl Database {
    /// The same collection with only the indexes that end before this game. Those behind it say
    /// where games lie that move when it is replaced.
    pub(super) fn indexed_before(&self, game: u64) -> io::Result<Self> {
        let pieces = self.index.as_ref().map_or(&[][..], |index| &index.pieces);
        let kept = pieces.partition_point(|piece| piece.covered.games <= game);
        let mut state = State::clone(&self.state);
        state.indexes.truncate(kept);
        let index = PositionIndex::read(&self.source, &state.indexes)?;
        Ok(Self {
            source: Arc::clone(&self.source),
            place: self.place,
            state: Arc::new(state),
            indexes: Arc::default(),
            index: index.map(Arc::new),
            stop: None,
        })
    }

    /// Where the save ends that wrote the newest state. An append that did not finish can have
    /// left something behind it.
    pub(super) fn end(&self) -> io::Result<u64> {
        let size = self.source.file.metadata()?.len();
        // The first files of this version have no places behind their states.
        Ok(size.min(self.place.end() + PLACES))
    }

    /// Lets the header of the file name the state that this database shows. In a file that others
    /// can open, this state has to be synced before and its places have to end the file. Otherwise
    /// `Place::newest` cannot find it if a crash leaves only a part of these bytes.
    pub(super) fn publish(&self) -> io::Result<()> {
        self.source.write(&self.place.bytes(), NEWEST)
    }
}

/// Accepts one game at a time. Finishing the writer publishes the complete database.
pub struct DatabaseWriter {
    target: PathBuf,
    staging: Arc<StagingDirectory>,
    growth: Option<Growth>,
}

impl DatabaseWriter {
    /// Starts a database in the target's directory. An existing target is refused.
    pub fn create(target: &Path) -> io::Result<Self> {
        Self::create_for_task(target, &PendingWrite::default())
    }

    pub(super) fn create_for_task(target: &Path, task: &PendingWrite) -> io::Result<Self> {
        let target = std::path::absolute(target)?;
        match fs::symlink_metadata(&target) {
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let (staging, file) = stage(&target, task)?;
        Ok(Self {
            target,
            staging,
            growth: Some(Growth::create(file)?),
        })
    }

    /// Adds one game. After a write error the writer can only be discarded.
    pub fn push(&mut self, game: &Game) -> io::Result<()> {
        let growth = self.growth.as_mut().ok_or_else(failed_push)?;
        let result = growth.push(game);
        if result.is_err() {
            self.growth = None;
        }
        result
    }

    /// Syncs the file, publishes it without replacing any other, and syncs the directory.
    pub fn finish(self) -> io::Result<()> {
        self.finish_for_task(&PendingWrite::default(), || ())
    }

    pub(super) fn finish_for_task<T>(
        mut self,
        task: &PendingWrite,
        before_publication: impl FnOnce() -> T,
    ) -> io::Result<T> {
        let folder = Folder::of(&self.staging.0)?;
        let path = self.complete(task)?;
        task.check()?;
        let prepared = before_publication();
        task.begin_publication()?;
        publish_new(&path, &self.target)?;
        drop(self.staging);
        folder.sync()?;
        Ok(prepared)
    }

    /// Completes the file and returns its path in the staging folder.
    pub(super) fn complete(&mut self, task: &PendingWrite) -> io::Result<PathBuf> {
        let growth = self.growth.take().ok_or_else(failed_push)?;
        let written = growth.finish(&self.target, task)?;
        written.publish()?;
        written.source.file.sync_all()?;
        self.staging.file(&self.target)
    }
}

/// Gives a finished file its name in one step. A file that already has the name is kept, and so is
/// the finished one if this fails.
///
/// exFAT on macOS has no such step. There an empty file takes the name first and is then replaced by
/// the finished one. It stays if the program is stopped in between. Saves with this library are
/// refused in between. If a program without it replaces the empty file, what it has saved is lost.
pub fn publish_new(prepared: &Path, target: &Path) -> io::Result<()> {
    publish(prepared, target, |prepared, target| {
        reserve_alone(prepared, target, || ())
    })
}

/// The same while the caller already keeps other saves away from this name with [`replace_alone`].
pub(crate) fn publish_new_alone(prepared: &Path, target: &Path) -> io::Result<()> {
    publish(prepared, target, |prepared, target| {
        replace_reserved(prepared, target, || ())
    })
}

fn publish(
    prepared: &Path,
    target: &Path,
    reserve: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match fs::hard_link(prepared, target) {
        // Android refuses every hard link, and some drives have none. The link comes first because
        // other drives have no rename that keeps an existing file.
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            let renamed = TempPath::try_from_path(prepared)?.persist_noclobber(target);
            let Err(refused) = renamed else {
                return Ok(());
            };
            // Dropping the path would delete the file.
            let _kept = refused.path.keep();
            if can_reserve(&refused.error, prepared) {
                return reserve(prepared, target);
            }
            Err(refused.error)
        }
        result => result,
    }
}

/// Whether this is an exFAT drive, which has no rename that keeps an existing file. On a network drive
/// another computer can have put a file there that this one does not see yet, and some of those say
/// that they are attached to this computer. So only the name of the format counts.
#[cfg(target_os = "macos")]
fn can_reserve(refused: &io::Error, prepared: &Path) -> bool {
    use rustix::io::Errno;
    let is_exfat = |drive: rustix::fs::StatFs| {
        let name = drive
            .f_fstypename
            .iter()
            .map(|letter| letter.cast_unsigned());
        name.take_while(|letter| *letter != 0).eq(*b"exfat")
    };
    Errno::from_io_error(refused) == Some(Errno::NOTSUP)
        && rustix::fs::statfs(prepared).is_ok_and(is_exfat)
}

#[cfg(not(target_os = "macos"))]
fn can_reserve(_: &io::Error, _: &Path) -> bool {
    false
}

/// Reserves the name while no save can take the empty file for a PGN without games.
fn reserve_alone(prepared: &Path, target: &Path, between: impl FnOnce()) -> io::Result<()> {
    let _alone = replace_alone(target, true).map_err(|error| {
        if error.kind() != io::ErrorKind::WouldBlock {
            return error;
        }
        let problem = "Another program is saving a file with this name. Try again.";
        io::Error::new(io::ErrorKind::WouldBlock, problem)
    })?;
    replace_reserved(prepared, target, between)
}

/// Takes the name with an empty file, which fails if there is one, and replaces only that. The lock
/// of the name has to be held, because an empty file is a PGN without games.
fn replace_reserved(prepared: &Path, target: &Path, between: impl FnOnce()) -> io::Result<()> {
    File::create_new(target)?;
    between();
    fs::rename(prepared, target).inspect_err(|_| {
        // With content it belongs to somebody else.
        if fs::symlink_metadata(target).is_ok_and(|found| found.len() == 0) {
            fs::remove_file(target).ok();
        }
    })
}

/// Creates the file of an unfinished collection in a folder beside the target.
pub(super) fn stage(
    target: &Path,
    task: &PendingWrite,
) -> io::Result<(Arc<StagingDirectory>, File)> {
    task.stage(target, |staging| {
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(staging.file(target)?)?;
        Ok((staging, file))
    })
}

fn failed_push() -> io::Error {
    io::Error::other("a previous write to this database failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{add_pgn_game, export_pgn};
    use std::{env, panic};
    use zobrist_core::game::{GameBuilder, Outcome};
    use zobrist_core::rules::ChessPosition;

    const TAKEN: Option<io::ErrorKind> = Some(io::ErrorKind::AlreadyExists);

    fn game() -> Game {
        GameBuilder::new(Vec::new(), ChessPosition::default()).finish(Outcome::Unknown)
    }

    /// How a new database, an export and another file that want this name are refused.
    fn refusals(root: &Path, path: &Path) -> io::Result<[Option<io::ErrorKind>; 3]> {
        let [source, other] = ["source", "other"].map(|name| root.join(name));
        if !source.try_exists()? {
            DatabaseWriter::create(&source)?.finish()?;
        }
        fs::write(&other, "other")?;
        let mut source = Database::open(&source).map_err(io::Error::other)?;
        let refusals = [
            DatabaseWriter::create(path).map(drop),
            export_pgn(&mut source, path, &PendingWrite::default()).map(drop),
            replace_reserved(&other, path, || ()),
        ];
        assert_eq!(fs::read(other)?, b"other");
        Ok(refusals.map(|refused| refused.err().map(|error| error.kind())))
    }

    #[test]
    fn a_reserved_name_is_taken_for_everybody_else() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("reserved.pgn"))?;
        let [finished, path] = ["finished", "games.pgn"].map(|name| root.0.join(name));
        fs::write(&finished, "finished")?;
        reserve_alone(&finished, &path, || {
            assert_eq!(refusals(&root.0, &path).unwrap(), [TAKEN; 3]);
            // Only the lock keeps this one away.
            assert!(add_pgn_game(&path, &game(), None).is_err());
            assert_eq!(fs::read(&path).unwrap(), b"");
        })?;
        assert_eq!(fs::read(&path)?, b"finished");
        assert!(!finished.try_exists()?);
        assert_eq!(refusals(&root.0, &path)?, [TAKEN; 3]);
        assert_eq!(fs::read(&path)?, b"finished");
        Ok(())
    }

    #[test]
    fn a_name_that_a_save_holds_cannot_be_reserved() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("held.pgn"))?;
        let [finished, path] = ["finished", "games.pgn"].map(|name| root.0.join(name));
        fs::write(&finished, "finished")?;
        let save = replace_alone(&path, true)?;
        let refused = reserve_alone(&finished, &path, || ()).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
        assert!(!path.try_exists()?);
        drop(save);
        reserve_alone(&finished, &path, || ())?;
        assert_eq!(fs::read(&path)?, b"finished");
        // No lock stays.
        assert_eq!(fs::read_dir(&root.0)?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_program_that_stops_with_a_reserved_name_leaves_an_empty_file() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("stopped.pgn"))?;
        let [finished, path] = ["finished", "games.pgn"].map(|name| root.0.join(name));
        fs::write(&finished, "finished")?;
        let stop = || panic::resume_unwind(Box::new("stopped"));
        let stopped = panic::catch_unwind(|| replace_reserved(&finished, &path, stop));
        assert!(stopped.is_err());
        assert_eq!(fs::read(&finished)?, b"finished");
        assert_eq!(fs::read(&path)?, b"");
        assert_eq!(refusals(&root.0, &path)?, [TAKEN; 3]);
        // For a save it is a PGN file without games.
        assert_eq!(add_pgn_game(&path, &game(), None)?.0.get(), 1);
        Ok(())
    }

    #[test]
    fn a_failed_rename_gives_a_reserved_name_back() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("failed.pgn"))?;
        let [missing, path] = ["missing", "games.pgn"].map(|name| root.0.join(name));
        let failed = replace_reserved(&missing, &path, || ()).unwrap_err();
        assert_eq!(failed.kind(), io::ErrorKind::NotFound);
        assert!(!path.try_exists()?);
        // What somebody else has written there stays.
        assert!(replace_reserved(&missing, &path, || fs::write(&path, "theirs").unwrap()).is_err());
        assert_eq!(fs::read(&path)?, b"theirs");
        Ok(())
    }

    /// `tests/exfat.rs` tries it on exFAT. No other drive may get there, also if it is attached.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_drive_that_is_not_exfat_gets_no_empty_file_first() {
        let unsupported = io::Error::from_raw_os_error(45);
        for drive in [
            env::temp_dir(),
            "/System/Volumes/Data/home".into(),
            "/dev".into(),
        ] {
            assert!(drive.exists(), "{drive:?}");
            assert!(!can_reserve(&unsupported, &drive), "{drive:?}");
        }
    }
}
