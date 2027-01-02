//! The bytes of a collection file: its header, its states and the checked blocks of its segments.

use std::fs::File;
use std::io::{self, BufRead, Read};
use std::ops::Range;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::codec::damaged;
use crate::{
    DatabaseId, MAGIC, OpenError, PendingWrite, Stopped, VERSION, index_file, packing, read_bytes,
};

pub(super) const PARTS: usize = 5;
pub(super) const GAMES: usize = 0;
pub(super) const MOVES: usize = 1;
pub(super) const ANNOTATIONS: usize = 2;
pub(super) const NAMES: usize = 3;
pub(super) const VALUES: usize = 4;

/// Magic, version and the place of the newest state.
pub(super) const HEADER: u64 = 28;
/// Where the header names the newest state.
pub(super) const NEWEST: u64 = 12;
/// The bytes of a segment that are packed together and share a checksum.
pub(super) const BLOCK: usize = 16 * 1024;
const SEGMENT_ENTRY: u64 = 68;
/// In versions 2 and 3, which did not pack the blocks.
const UNPACKED_SEGMENT_ENTRY: u64 = 60;
const INDEX_ENTRY: u64 = 16;
/// The least bytes of a state in any version.
const STATE_START: usize = 44;
/// The bytes of a [`Place`].
pub(super) const PLACE: u64 = 16;
/// Behind each state lie the place of the state before it and its own.
pub(super) const PLACES: u64 = 2 * PLACE;

/// An open file. Its size is that of the time when it was opened or last written.
#[derive(Debug)]
pub(super) struct Source {
    pub file: File,
    /// Counts a packed block with all its bytes.
    #[cfg(test)]
    pub bytes_read: AtomicU64,
    /// Where the drive cannot read.
    #[cfg(test)]
    pub unreadable: AtomicU64,
}

impl Source {
    pub(super) fn new(file: File) -> Self {
        Self {
            file,
            #[cfg(test)]
            bytes_read: AtomicU64::default(),
            #[cfg(test)]
            unreadable: AtomicU64::new(u64::MAX),
        }
    }

    pub(super) fn read(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(test)]
        {
            self.bytes_read
                .fetch_add(buffer.len() as u64, Ordering::Relaxed);
            if offset == self.unreadable.load(Ordering::Relaxed) {
                return Err(io::Error::other("The drive cannot read this."));
            }
        }
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::read_exact_at(&self.file, buffer, offset);
        #[cfg(windows)]
        {
            let (mut buffer, mut offset) = (buffer, offset);
            while !buffer.is_empty() {
                match std::os::windows::fs::FileExt::seek_read(&self.file, buffer, offset) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(count) => {
                        buffer = &mut buffer[count..];
                        offset += count as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }

    pub(super) fn write(&self, bytes: &[u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::FileExt::write_all_at(&self.file, bytes, offset);
        #[cfg(windows)]
        {
            let (mut bytes, mut offset) = (bytes, offset);
            while !bytes.is_empty() {
                match std::os::windows::fs::FileExt::seek_write(&self.file, bytes, offset) {
                    Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                    Ok(count) => {
                        bytes = &bytes[count..];
                        offset += count as u64;
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        }
    }
}

/// What the header of a file is to its newest state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HeaderIs {
    /// It names that state, or no state that a reader could take.
    Whole,
    /// A crash left it with only a part of the new place. The end of the file has all of it.
    Torn,
    /// One of its bytes has changed on the disk. The end of the file still names the state.
    Changed,
}

/// Where a state lies in the file, as the header names it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Place {
    pub offset: u64,
    pub length: u32,
    pub checksum: u32,
}

impl Place {
    /// The place of the newest state in a collection with this format version. If the file is
    /// damaged, no state lies there.
    pub(super) fn newest(source: &Source, version: u32) -> Result<Self, OpenError> {
        Ok(Self::found(source, version)?.0)
    }

    /// The place of the newest state, and what the header is to it.
    pub(super) fn found(source: &Source, version: u32) -> Result<(Self, HeaderIs), OpenError> {
        let named = Self::named(source, version)?;
        match named.at_end(source) {
            Err(OpenError::Damaged) => Ok((named, HeaderIs::Whole)),
            found => found,
        }
    }

    /// The place of the newest state if this header does not lead to it, but the end of the file
    /// does. Otherwise the header decides, and this is `Damaged`.
    ///
    /// The end of the file counts only if its last place names a state right before the two
    /// places, as a save leaves it, and the header is neither of them. If the header names a sound
    /// state there itself, one of the places has changed on the disk, and the header is right.
    ///
    /// A crash can interrupt the write that lets the header name the new state. Each byte then
    /// belongs to its place or still to the one before it. Such a mix can even name an older
    /// state, so nobody may read what lies there. Behind a save that did not finish, the end of
    /// the file can look almost the same. The place before is not whole then, so it names no state.
    ///
    /// A byte of the header can also change on the disk. All its other bytes are then still those
    /// of the last place. A file that has lost its last saves ends with the places of an earlier
    /// one. They differ from the header in more than one byte, so that file stays damaged, and
    /// nobody gets an older state without a word.
    fn at_end(self, source: &Source) -> Result<(Self, HeaderIs), OpenError> {
        let size = source.file.metadata()?.len();
        let end = size.checked_sub(PLACES).ok_or(OpenError::Damaged)?;
        let [earlier, newest] = [Self::at(source, end)?, Self::at(source, end + PLACE)?];
        let ends_there =
            |place: Self| place.offset.checked_add(u64::from(place.length)) == Some(end);
        if [earlier, newest].contains(&self)
            || !ends_there(newest)
            || ends_there(self) && self.is_sound(source)?
        {
            return Err(OpenError::Damaged);
        }
        let places = newest.bytes().into_iter().zip(earlier.bytes());
        let mut bytes = self.bytes().into_iter().zip(places);
        if bytes.all(|(byte, (new, old))| byte == new || byte == old) && earlier.is_sound(source)? {
            return Ok((newest, HeaderIs::Torn));
        }
        let bytes = self.bytes().into_iter().zip(newest.bytes());
        if bytes.filter(|(byte, new)| byte != new).count() == 1 {
            return Ok((newest, HeaderIs::Changed));
        }
        Err(OpenError::Damaged)
    }

    /// Whether the state that was saved here is still there.
    pub(super) fn is_sound(self, source: &Source) -> Result<bool, OpenError> {
        match self.read(source) {
            Err(OpenError::Damaged) => Ok(false),
            read => read.map(|_| true),
        }
    }

    /// The place of a state with these bytes.
    pub(super) fn of(offset: u64, state: &[u8]) -> io::Result<Self> {
        Ok(Self {
            offset,
            length: u32::try_from(state.len()).map_err(io::Error::other)?,
            checksum: crc32fast::hash(state),
        })
    }

    /// What the header of a collection with this format version names, whatever lies there.
    fn named(source: &Source, version: u32) -> Result<Self, OpenError> {
        let mut magic = [0; MAGIC.len()];
        match source.read(&mut magic, 0) {
            Ok(()) if &magic == MAGIC => {}
            Ok(()) => return Err(OpenError::NotDatabase),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(OpenError::NotDatabase);
            }
            Err(error) => return Err(OpenError::Read(error)),
        }
        let mut found = [0; 4];
        source.read(&mut found, MAGIC.len() as u64)?;
        let found = u32::from_le_bytes(found);
        if found != version {
            return Err(OpenError::Version {
                found,
                expected: VERSION,
            });
        }
        Self::at(source, NEWEST)
    }

    pub(super) fn at(source: &Source, offset: u64) -> Result<Self, OpenError> {
        let mut place = [0; 16];
        source.read(&mut place, offset)?;
        Ok(Self::from_bytes(&place)?)
    }

    fn from_bytes(mut place: &[u8]) -> io::Result<Self> {
        let place = &mut place;
        Ok(Self {
            offset: u64::from_le_bytes(read_bytes(place)?),
            length: u32::from_le_bytes(read_bytes(place)?),
            checksum: u32::from_le_bytes(read_bytes(place)?),
        })
    }

    /// Goes through the saves in this part of the file, from the last to the first, until `take` has
    /// what it needs. Each has its own place behind its state, which fits where it lies, and a
    /// record with a checksum. The state itself can be damaged. Only a rescue looks for saves here.
    pub(super) fn search<T>(
        source: &Source,
        range: Range<u64>,
        task: &PendingWrite,
        mut take: impl FnMut(Self) -> Option<T>,
    ) -> io::Result<Option<T>> {
        const AT_ONCE: u64 = 1024 * 1024;
        let first = range.start.max(HEADER);
        let mut end = range.end;
        let mut bytes = Vec::new();
        while end >= first + PLACE {
            task.check()?;
            // A place can begin in these bytes and end in those read before.
            let start = end.saturating_sub(AT_ONCE).max(first);
            bytes.resize(usize::try_from(end - start).map_err(io::Error::other)?, 0);
            if source.read(&mut bytes, start).is_ok() {
                for (at, place) in bytes.array_windows::<16>().enumerate().rev() {
                    let place = Self::from_bytes(place)?;
                    let own = place.offset.checked_add(u64::from(place.length) + PLACE);
                    if own == Some(start + at as u64)
                        && place.offset >= first
                        && Save::read(VERSION, source, place.offset).is_ok()
                    {
                        task.check()?;
                        if let Some(taken) = take(place) {
                            return Ok(Some(taken));
                        }
                    }
                }
            }
            if start == first {
                break;
            }
            end = start + PLACE - 1;
        }
        Ok(None)
    }

    pub(super) fn bytes(self) -> [u8; 16] {
        let mut bytes = [0; 16];
        bytes[..8].copy_from_slice(&self.offset.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.length.to_le_bytes());
        bytes[12..].copy_from_slice(&self.checksum.to_le_bytes());
        bytes
    }

    pub(super) fn end(self) -> u64 {
        self.offset + u64::from(self.length)
    }

    /// The bytes of the state, if they are still those that were saved here.
    pub(super) fn read(self, source: &Source) -> Result<Vec<u8>, OpenError> {
        let size = source.file.metadata()?.len();
        let length = usize::try_from(self.length).map_err(|_| OpenError::Damaged)?;
        if self.offset < HEADER
            || self
                .offset
                .checked_add(u64::from(self.length))
                .is_none_or(|end| end > size)
        {
            return Err(OpenError::Damaged);
        }
        let mut bytes = vec![0; length];
        source.read(&mut bytes, self.offset)?;
        if crc32fast::hash(&bytes) != self.checksum || length < STATE_START {
            return Err(OpenError::Damaged);
        }
        Ok(bytes)
    }
}

/// Five parts that lie back to back in packed blocks, followed by the table of these blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Segment {
    pub offset: u64,
    pub games: u64,
    pub lengths: [u64; PARTS],
    /// The bytes that the packed blocks take.
    pub packed: u64,
    /// The checksum of the table.
    pub checksum: u32,
}

impl Segment {
    pub(super) fn length(&self) -> u64 {
        self.lengths.iter().sum()
    }

    /// The bytes in the file, with the table.
    pub(super) fn stored(&self) -> u64 {
        self.packed + self.length().div_ceil(BLOCK as u64) * 8
    }

    /// Where a part starts in this segment.
    pub(super) fn start(&self, part: usize) -> u64 {
        self.lengths[..part].iter().sum()
    }
}

/// Where the blocks of a segment lie, and their checksums.
#[derive(Clone, Debug, Default)]
pub(super) struct Blocks {
    /// Where each block ends, counted from the start of the segment.
    ends: Vec<u32>,
    checksums: Vec<u32>,
    /// Whether the segment has an earlier format version, which did not pack its blocks.
    unpacked: bool,
    /// Whether the table does not fit its checksum in the state. The blocks can then be those of
    /// another save. Only a rescue reads them.
    pub unproven: bool,
}

impl Blocks {
    /// Adds the checksum of the next block as the file holds it.
    pub(super) fn add(&mut self, block: &[u8]) -> io::Result<()> {
        let end = u64::from(self.end()) + block.len() as u64;
        self.ends
            .push(u32::try_from(end).map_err(io::Error::other)?);
        self.checksums.push(crc32fast::hash(block));
        Ok(())
    }

    /// Adds these blocks of another segment as they are. Returns where its bytes of them lie.
    pub(super) fn copy(&mut self, other: &Self, numbers: Range<usize>) -> io::Result<Range<u64>> {
        let bytes = other.bytes(numbers.clone())?;
        let before = u64::from(self.end());
        for end in &other.ends[numbers.clone()] {
            let end = u64::from(*end).checked_sub(bytes.start);
            let end = before + end.ok_or_else(damaged)?;
            self.ends
                .push(u32::try_from(end).map_err(io::Error::other)?);
        }
        self.checksums.extend_from_slice(&other.checksums[numbers]);
        Ok(bytes)
    }

    /// Where the bytes of these blocks lie. A table that lets them end in front of their start is
    /// damaged.
    fn bytes(&self, numbers: Range<usize>) -> io::Result<Range<u64>> {
        let end_of = |blocks: usize| blocks.checked_sub(1).map_or(0, |last| self.ends[last]);
        let (start, end) = (end_of(numbers.start), end_of(numbers.end));
        if start > end {
            return Err(damaged());
        }
        Ok(u64::from(start)..u64::from(end))
    }

    /// The bytes that all blocks take.
    pub(super) fn end(&self) -> u32 {
        self.ends.last().copied().unwrap_or_default()
    }

    pub(super) fn count(&self) -> usize {
        self.checksums.len()
    }

    /// The table that follows the blocks.
    pub(super) fn table(&self) -> Vec<u8> {
        let numbers = self.ends.iter().chain(&self.checksums);
        numbers.flat_map(|number| number.to_le_bytes()).collect()
    }

    fn from_table(table: &[u8]) -> Self {
        let mut ends = numbers(table);
        let checksums = ends.split_off(ends.len() / 2);
        Self {
            ends,
            checksums,
            ..Self::default()
        }
    }

    /// The blocks of a segment of version 2 or 3, which are all full except for the last one.
    fn from_checksums(checksums: &[u8], length: u64) -> io::Result<Self> {
        let checksums = numbers(checksums);
        let ends = (1..=checksums.len() as u64).map(|block| length.min(block * BLOCK as u64));
        Ok(Self {
            ends: ends
                .map(|end| u32::try_from(end).map_err(|_| damaged()))
                .collect::<io::Result<_>>()?,
            checksums,
            unpacked: true,
            unproven: false,
        })
    }
}

fn numbers(bytes: &[u8]) -> Vec<u32> {
    let (numbers, _) = bytes.as_chunks();
    let numbers = numbers.iter().map(|bytes| u32::from_le_bytes(*bytes));
    numbers.collect()
}

/// A segment with what is needed to read it.
#[derive(Clone, Debug)]
pub(super) struct StoredSegment {
    pub segment: Segment,
    /// The bytes of each part, and the games, in the segments before this one.
    pub before: [u64; PARTS],
    pub games_before: u64,
    pub blocks: Arc<Blocks>,
}

impl StoredSegment {
    /// Reads and checks the block that holds this byte of the segment.
    pub(super) fn block(
        &self,
        source: &Source,
        byte: u64,
        buffer: &mut Vec<u8>,
    ) -> io::Result<usize> {
        let block = byte / BLOCK as u64;
        let start = block * BLOCK as u64;
        let length = (self.segment.length() - start).min(BLOCK as u64);
        let number = usize::try_from(block).map_err(|_| damaged())?;
        let length = usize::try_from(length).map_err(|_| damaged())?;
        let ends = &self.blocks.ends;
        let first = number.checked_sub(1).map_or(0, |before| ends[before]);
        // One more byte says how the block is packed.
        let stored = ends[number]
            .checked_sub(first)
            .and_then(|stored| usize::try_from(stored).ok())
            .filter(|stored| *stored <= BLOCK + 1)
            .ok_or_else(damaged)?;
        let mut bytes = vec![0; stored];
        source.read(&mut bytes, self.segment.offset + u64::from(first))?;
        if crc32fast::hash(&bytes) != self.blocks.checksums[number] {
            return Err(damaged());
        }
        if self.blocks.unpacked {
            *buffer = bytes;
        } else {
            packing::unpack(&bytes, length, buffer)?;
            #[cfg(test)]
            source.bytes_read.fetch_add(
                (length + 1).saturating_sub(stored) as u64,
                Ordering::Relaxed,
            );
        }
        if buffer.len() != length {
            return Err(damaged());
        }
        usize::try_from(byte - start).map_err(|_| damaged())
    }

    /// Whether the files hold the same bytes for these blocks of a segment and its copy.
    pub(super) fn same_packed(
        &self,
        source: &Source,
        copy: &Self,
        copied: &Source,
        numbers: Range<usize>,
    ) -> io::Result<bool> {
        const AT_ONCE: usize = 1024 * 1024;
        let place = |own: &Self, number| {
            let bytes = own.blocks.bytes(number..number + 1)?;
            io::Result::Ok((bytes.end - bytes.start, own.blocks.checksums[number]))
        };
        for number in numbers.clone() {
            if place(self, number)? != place(copy, number)? {
                return Ok(false);
            }
        }
        let bytes = self.blocks.bytes(numbers.clone())?;
        let own = self.segment.offset + bytes.start;
        let other = copy.segment.offset + copy.blocks.bytes(numbers)?.start;
        let length = bytes.end - bytes.start;
        let [mut expected, mut found] = [Vec::new(), Vec::new()];
        for done in (0..length).step_by(AT_ONCE) {
            let left = usize::try_from(length - done).unwrap_or(usize::MAX);
            expected.resize(left.min(AT_ONCE), 0);
            found.resize(left.min(AT_ONCE), 0);
            source.read(&mut expected, own + done)?;
            copied.read(&mut found, other + done)?;
            if expected != found {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// What a collection held when it was saved.
#[derive(Clone, Debug, Default)]
pub(super) struct State {
    pub previous: u64,
    /// Milliseconds since 1970.
    pub saved: u64,
    /// A random number that tells this save from every other one of the same collection, also from
    /// those of its copies.
    pub name: u64,
    pub id: DatabaseId,
    pub segments: Vec<StoredSegment>,
    /// The number of tag values.
    pub values: u64,
    /// The file offsets and lengths of the position indexes.
    pub indexes: Vec<(u64, u64)>,
}

/// The part of a state that stays when its games lie elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Save {
    pub previous: u64,
    pub saved: u64,
    pub games: u64,
    /// See [`State::name`]. Zero for a save of an earlier format version.
    pub name: u64,
}

impl Save {
    /// The bytes before the checksum in a file of this format version.
    const fn checked(version: u32) -> usize {
        if version >= 6 { 32 } else { 24 }
    }

    pub(super) fn bytes(self) -> Vec<u8> {
        let numbers = [self.previous, self.saved, self.games, self.name];
        let mut bytes: Vec<_> = numbers.into_iter().flat_map(u64::to_le_bytes).collect();
        let checksum = crc32fast::hash(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    pub(super) fn read(version: u32, source: &Source, offset: u64) -> io::Result<Self> {
        let mut bytes = vec![0; Self::checked(version) + 4];
        source.read(&mut bytes, offset)?;
        Self::from_bytes(version, &mut bytes.as_slice())
    }

    fn from_bytes(version: u32, input: &mut &[u8]) -> io::Result<Self> {
        let checked = Self::checked(version);
        let checksum = input.get(..checked).map(crc32fast::hash);
        let mut number = || read_bytes(input).map(u64::from_le_bytes);
        let save = Self {
            previous: number()?,
            saved: number()?,
            games: number()?,
            name: if checked == 32 { number()? } else { 0 },
        };
        if checksum != Some(u32::from_le_bytes(read_bytes(input)?)) {
            return Err(damaged());
        }
        Ok(save)
    }
}

impl State {
    pub(super) fn games(&self) -> u64 {
        self.segments
            .last()
            .map_or(0, |last| last.games_before + last.segment.games)
    }

    /// The bytes of each part in all segments.
    pub(super) fn lengths(&self) -> [u64; PARTS] {
        self.segments.last().map_or([0; PARTS], |last| {
            std::array::from_fn(|part| last.before[part] + last.segment.lengths[part])
        })
    }

    /// The bytes that the segments and indexes take in the file.
    pub(super) fn held(&self) -> u64 {
        let segments = self.segments.iter().map(|stored| stored.segment.stored());
        let indexes = self.indexes.iter().map(|(_, length)| length);
        segments.sum::<u64>() + indexes.sum::<u64>()
    }

    pub(super) fn add(&mut self, segment: Segment, blocks: Arc<Blocks>) {
        self.segments.push(StoredSegment {
            segment,
            before: self.lengths(),
            games_before: self.games(),
            blocks,
        });
    }

    pub(super) fn read(source: &Source, place: Place) -> Result<Self, OpenError> {
        Self::of_version(VERSION, source, place)
    }

    /// Reads a state of this version, which is at least 2.
    pub(super) fn of_version(
        version: u32,
        source: &Source,
        place: Place,
    ) -> Result<Self, OpenError> {
        Self::with_tables(version, source, place, true)
    }

    /// Reads a state also if the table of a segment is damaged. This loses only the blocks whose
    /// entries are damaged, but nothing ties the others to this state any more.
    pub(super) fn of_rescue(source: &Source, place: Place) -> Result<Self, OpenError> {
        Self::with_tables(VERSION, source, place, false)
    }

    fn with_tables(
        version: u32,
        source: &Source,
        place: Place,
        sound: bool,
    ) -> Result<Self, OpenError> {
        let packed = version >= 4;
        let (segment_entry, block_entry) = if packed {
            (SEGMENT_ENTRY, 8)
        } else {
            (UNPACKED_SEGMENT_ENTRY, 4)
        };
        let bytes = place.read(source)?;
        let mut input = bytes.as_slice();
        let save = Save::from_bytes(version, &mut input)?;
        let values = u64::from_le_bytes(read_bytes(&mut input)?);
        let segments = u32::from_le_bytes(read_bytes(&mut input)?);
        let indexes = u32::from_le_bytes(read_bytes(&mut input)?);
        let id = if version >= 5 {
            DatabaseId(read_bytes(&mut input)?)
        } else {
            // Earlier versions had none, so the upgrade gives the collection this one.
            DatabaseId::random()?
        };
        if input.len() as u64
            != u64::from(segments) * segment_entry + u64::from(indexes) * INDEX_ENTRY
        {
            return Err(OpenError::Damaged);
        }
        let mut state = Self {
            previous: save.previous,
            saved: save.saved,
            name: save.name,
            id,
            values,
            ..Self::default()
        };
        // Every segment and index has bytes of its own.
        let mut unclaimed = place.offset - HEADER;
        let mut claim = |offset: u64, length: Option<u64>| {
            let end = length.and_then(|length| {
                unclaimed = unclaimed.checked_sub(length)?;
                offset.checked_add(length)
            });
            offset >= HEADER && end.is_some_and(|end| end <= place.offset)
        };
        for _ in 0..segments {
            let mut number = || read_bytes(&mut input).map(u64::from_le_bytes);
            let mut segment = Segment {
                offset: number()?,
                games: number()?,
                ..Segment::default()
            };
            for length in &mut segment.lengths {
                *length = number()?;
            }
            let length = segment
                .lengths
                .iter()
                .try_fold(0, |sum: u64, length| sum.checked_add(*length));
            let length = length.ok_or(OpenError::Damaged)?;
            segment.packed = if packed {
                u64::from_le_bytes(read_bytes(&mut input)?)
            } else {
                length
            };
            segment.checksum = u32::from_le_bytes(read_bytes(&mut input)?);
            let table_length = length.div_ceil(BLOCK as u64) * block_entry;
            // Checked before memory is set aside for the table. A game takes at least three bytes.
            if !claim(segment.offset, segment.packed.checked_add(table_length))
                || segment.games > segment.lengths[GAMES] / 3
            {
                return Err(OpenError::Damaged);
            }
            let table_length = usize::try_from(table_length).map_err(|_| OpenError::Damaged)?;
            let mut table = vec![0; table_length];
            let read = source.read(&mut table, segment.offset + segment.packed);
            if sound {
                read?;
            }
            let unproven = crc32fast::hash(&table) != segment.checksum;
            if sound && unproven {
                return Err(OpenError::Damaged);
            }
            let mut blocks = if packed {
                Blocks::from_table(&table)
            } else {
                Blocks::from_checksums(&table, length)?
            };
            if sound && u64::from(blocks.end()) != segment.packed {
                return Err(OpenError::Damaged);
            }
            blocks.unproven = unproven;
            state.add(segment, Arc::new(blocks));
        }
        for _ in 0..indexes {
            let offset = u64::from_le_bytes(read_bytes(&mut input)?);
            let length = u64::from_le_bytes(read_bytes(&mut input)?);
            if !claim(offset, Some(length)) {
                return Err(OpenError::Damaged);
            }
            state.indexes.push((offset, length));
        }
        // A string takes at least one byte, for its length.
        if state.games() != save.games || values > state.lengths()[VALUES] {
            return Err(OpenError::Damaged);
        }
        Ok(state)
    }

    pub(super) fn bytes(&self) -> Vec<u8> {
        let save = Save {
            previous: self.previous,
            saved: self.saved,
            games: self.games(),
            name: self.name,
        };
        let mut bytes = save.bytes();
        bytes.extend_from_slice(&self.values.to_le_bytes());
        for count in [self.segments.len(), self.indexes.len()] {
            let count = u32::try_from(count).unwrap_or(u32::MAX);
            bytes.extend_from_slice(&count.to_le_bytes());
        }
        bytes.extend_from_slice(&self.id.0);
        for StoredSegment { segment, .. } in &self.segments {
            bytes.extend_from_slice(&segment.offset.to_le_bytes());
            bytes.extend_from_slice(&segment.games.to_le_bytes());
            for length in segment.lengths {
                bytes.extend_from_slice(&length.to_le_bytes());
            }
            bytes.extend_from_slice(&segment.packed.to_le_bytes());
            bytes.extend_from_slice(&segment.checksum.to_le_bytes());
        }
        for (offset, length) in &self.indexes {
            bytes.extend_from_slice(&offset.to_le_bytes());
            bytes.extend_from_slice(&length.to_le_bytes());
        }
        bytes
    }

    /// Reads every block of these segments on several cores and compares its checksum.
    pub(super) fn verify(source: &Source, segments: &[StoredSegment]) -> io::Result<()> {
        const BLOCKS: usize = 512;
        let mut runs = Vec::new();
        for segment in segments {
            let blocks = 0..segment.blocks.count();
            runs.extend(blocks.step_by(BLOCKS).map(|first| (segment, first)));
        }
        index_file::in_order(
            runs.len(),
            |run| {
                let (segment, first) = runs[run];
                let mut buffer = Vec::new();
                for block in first..segment.blocks.count().min(first + BLOCKS) {
                    segment.block(source, (block * BLOCK) as u64, &mut buffer)?;
                }
                Ok(())
            },
            Ok,
        )
    }
}

/// Reads one part of all segments as if it were a file of its own.
pub(super) struct PartReader<'file> {
    source: &'file Source,
    segments: &'file [StoredSegment],
    part: usize,
    /// All segments, and the one and the block that the bytes below come from.
    all: &'file [StoredSegment],
    held: Option<(u64, u64)>,
    /// The bytes of the part before the next one to read.
    pub position: u64,
    block: Vec<u8>,
    /// The next byte and the end of the part in the block.
    next: usize,
    end: usize,
    /// No block is read once this is set.
    pub stop: Option<&'file AtomicBool>,
}

impl<'file> PartReader<'file> {
    pub(super) fn new(
        source: &'file Source,
        segments: &'file [StoredSegment],
        part: usize,
        position: u64,
    ) -> io::Result<Self> {
        let mut reader = Self {
            source,
            segments,
            part,
            all: segments,
            held: None,
            position,
            block: Vec::new(),
            next: 0,
            end: 0,
            stop: None,
        };
        reader.seek(position)?;
        Ok(reader)
    }

    /// Goes on at this byte of the part. A block that is still in memory is not read again.
    pub(super) fn seek(&mut self, position: u64) -> io::Result<()> {
        let part = self.part;
        let end = |stored: &StoredSegment| stored.before[part] + stored.segment.lengths[part];
        if position > self.all.last().map_or(0, end) {
            return Err(damaged());
        }
        let first = self.all.partition_point(|stored| end(stored) <= position);
        self.segments = &self.all[first..];
        self.position = position;
        self.next = 0;
        self.end = 0;
        Ok(())
    }

    /// Reads the next bytes. A stored length can be wrong, so this sets memory aside only for
    /// bytes that are there.
    pub(super) fn read_vec(&mut self, length: u64) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if self.by_ref().take(length).read_to_end(&mut bytes)? as u64 != length {
            return Err(damaged());
        }
        Ok(bytes)
    }
}

impl BufRead for PartReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.next == self.end
            && let [stored, later @ ..] = self.segments
        {
            let read = self.position - stored.before[self.part];
            let length = stored.segment.lengths[self.part];
            if read == length {
                self.segments = later;
                continue;
            }
            let start = stored.segment.start(self.part);
            let block = (stored.segment.offset, (start + read) / BLOCK as u64);
            if self.held == Some(block) {
                self.next = usize::try_from((start + read) % BLOCK as u64).unwrap_or_default();
            } else {
                if self.stop.is_some_and(|stop| stop.load(Ordering::Relaxed)) {
                    return Err(io::Error::other(Stopped));
                }
                self.held = None;
                self.next = stored.block(self.source, start + read, &mut self.block)?;
                self.held = Some(block);
            }
            let left = usize::try_from(length - read).unwrap_or(usize::MAX);
            self.end = self.block.len().min(self.next.saturating_add(left));
        }
        Ok(&self.block[self.next..self.end])
    }

    fn consume(&mut self, count: usize) {
        self.next += count;
        self.position += count as u64;
    }
}

impl Read for PartReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let count = available.len().min(buffer.len());
        buffer[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::sync::Arc;
    use std::{env, io};

    use super::*;
    use crate::{DatabaseWriter, StagingDirectory};

    #[test]
    fn blocks_that_end_in_front_of_the_copied_ones_are_damage() {
        // The third block ends in front of the first two.
        let numbers = [10_u32, 20, 5, 30, 1, 2, 3, 4].map(u32::to_le_bytes);
        let table = Blocks::from_table(numbers.as_flattened());
        let mut copy = Blocks::default();
        assert_eq!(copy.copy(&table, 0..2).unwrap(), 0..20);
        assert_eq!(
            copy.table(),
            [10_u32, 20, 1, 2].map(u32::to_le_bytes).as_flattened()
        );
        for numbers in [2..3, 2..4, 1..4] {
            let refused = Blocks::default().copy(&table, numbers).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        }
    }

    /// The last place has a changed byte, and the header names a sound state. If the drive cannot read
    /// that state now, nobody knows which of the two is right.
    #[test]
    fn a_state_that_the_drive_cannot_read_never_counts_as_damaged() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("unreadable-state.zobrist"))?;
        let path = root.0.join("games.zobrist");
        DatabaseWriter::create(&path)?.finish()?;
        let mut file = fs::read(&path)?;
        *file.last_mut().unwrap() ^= 1;
        fs::write(&path, file)?;
        let source = Source::new(File::open(&path)?);
        let named = Place::at(&source, NEWEST).unwrap();
        assert_eq!(Place::newest(&source, VERSION).unwrap(), named);
        source.unreadable.store(named.offset, Ordering::Relaxed);
        let refused = Place::newest(&source, VERSION);
        assert!(matches!(refused, Err(OpenError::Read(_))), "{refused:?}");
        Ok(())
    }

    #[test]
    fn a_torn_header_never_leads_to_an_older_state_that_it_names_by_chance() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("mixed.zobrist"))?;
        let path = root.0.join("games.zobrist");
        let [earlier, newest] = [[1; STATE_START], [2; STATE_START]];
        let places = [Place::of(0x210, &earlier)?, Place::of(0x680, &newest)?];
        // The upper byte of the later offset and the lower one of the earlier.
        let mixed = Place {
            offset: 0x610,
            ..places[0]
        };
        let mut file = [MAGIC.as_slice(), &VERSION.to_le_bytes(), &mixed.bytes()].concat();
        for (state, offset) in [(earlier, 0x210), (earlier, 0x610), (newest, 0x680)] {
            file.resize(offset, 0);
            file.extend(state);
        }
        file.extend(places.map(Place::bytes).concat());
        fs::write(&path, file)?;
        let source = Source::new(File::open(&path)?);
        assert!(mixed.read(&source).is_ok());
        let found = Place::newest(&source, VERSION).map_err(io::Error::other)?;
        assert_eq!(found, places[1]);
        Ok(())
    }

    #[test]
    fn a_save_that_lost_a_part_of_its_end_hides_no_earlier_state() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("lost.zobrist"))?;
        let path = root.0.join("games.zobrist");
        let [earlier, newest] = [[1; STATE_START], [2; STATE_START]];
        // Both offsets end with the same byte.
        let places = [Place::of(0x280, &earlier)?, Place::of(0x680, &newest)?];
        let header = places[0].bytes();
        let mut file = [MAGIC.as_slice(), &VERSION.to_le_bytes(), &header].concat();
        file.resize(0x280, 0);
        file.extend(earlier);
        file.resize(0x680 + STATE_START, 0);
        // Everything before the second byte of the places did not reach the disk.
        let mut end = places.map(Place::bytes).concat();
        end[0] = 0;
        file.extend(end);
        fs::write(&path, file)?;
        let source = Source::new(File::open(&path)?);
        let found = Place::newest(&source, VERSION).map_err(io::Error::other)?;
        assert_eq!(found, places[0]);
        Ok(())
    }

    #[test]
    fn segments_that_claim_too_many_games_are_damage() -> io::Result<()> {
        let root = StagingDirectory::beside(&env::temp_dir().join("claims.zobrist"))?;
        let path = root.0.join("games.zobrist");
        DatabaseWriter::create(&path)?.finish()?;
        let file = File::options().read(true).write(true).open(&path)?;
        let source = Source::new(file);
        let end = fs::metadata(&path)?.len();
        for (games, sound) in [([0, 0], true), ([0, 1], false), ([u64::MAX, 2], false)] {
            let mut state = State::default();
            for games in games {
                let segment = Segment {
                    offset: HEADER,
                    games,
                    ..Segment::default()
                };
                state.segments.push(StoredSegment {
                    segment,
                    before: [0; PARTS],
                    games_before: 0,
                    blocks: Arc::default(),
                });
            }
            let bytes = state.bytes();
            source.write(&bytes, end)?;
            let place = Place {
                offset: end,
                length: u32::try_from(bytes.len()).unwrap(),
                checksum: crc32fast::hash(&bytes),
            };
            assert_eq!(State::read(&source, place).is_ok(), sound);
        }
        Ok(())
    }
}
