# Database Architecture (Format Version 6)

A single high-level overview of how the `.zobrist` file format, derived indexes,
query paths, and invariants fit together in `crates/store`. Byte-level field
tables remain in the source module docs:
[`lib.rs`](../crates/store/src/lib.rs),
[`index_file.rs`](../crates/store/src/index_file.rs),
[`list_tables.rs`](../crates/store/src/list_tables.rs),
[`move_codes.rs`](../crates/store/src/move_codes.rs), and
[`upgrade.rs`](../crates/store/src/upgrade.rs).

## High-Level Layout

```mermaid
flowchart LR
    header["Header (bytes 0-27)\nmagic, version, state pointer"]
    state["State\nprevious state, save name, counts,\ncollection ID, segment & index tables"]
    places["32 bytes behind the state\nold and new state pointer"]
    seg["Segments (canonical)\n16 KiB packed blocks (raw / zstd)\nGames, Moves, Annotations,\nTag names, Tag values"]
    idx["Position Indexes (rebuildable)\nCards, Years, Lists, Tag values,\nPositions (buckets + common lists),\nDirectories, Footer"]
    query["Query Paths\nposition search, list filter/sort,\ngame replay"]

    header --> state
    places -. "after a torn header" .-> state
    state --> seg
    state --> idx
    idx --> query
    seg --> query
```

## Canonical vs. Rebuildable Data

| Layer | Source Module | Role | Rebuildable? |
| --- | --- | --- | --- |
| **Header & State** | `lib.rs` | Magic `ZOBRIST\0`, version `6`, offset/length/CRC-32 of newest state, collection ID, name of each save, tables of segments and indexes | State points to both; header swap commits changes |
| **Segments** (`Games`, `Moves`, `Annotations`, `Tag names`, `Tag values`) | `lib.rs`, `move_codes.rs` | Canonical game data split into 16 KiB blocks (uncompressed `0` or zstd `1`) with IEEE CRC-32 checksums | **No** — canonical source of truth |
| **Cards & Years** | `index_file.rs` | Compact display rows (blocks of 32 games) and `u16` year/result arrays | **Yes** |
| **List Tables** (`Ratings`, `Codes`, `White`, `Black`, `Date`, `Event`) | `list_tables.rs` | Fixed-width rating/ECO groups and prefix-compressed sorted dictionaries with delta-coded game orders | **Yes** |
| **Position Buckets & Common Lists** | `index_file.rs` | 80-bit position keys mapped to buckets; common positions (`>= 32` games) get direct posting lists with move counts | **Yes** |

## Crash Safety and Append Model

- Within a file, writing is **append-only**: existing bytes stay in place, except
  for the header. New segments, indexes, and states are appended after the newest
  save and synced first.
- Once synced, bytes 12 to 27 of the header (state offset, length, CRC-32) are
  overwritten in a single write.
- Behind each state lie 32 bytes: bytes 12 to 27 of the header as they were
  before this save, and as they are after it. If a crash leaves a mix of both in
  the header, readers recognize it by these bytes at the end of the file and take
  the new state. The first files of version 6 lack them.
- Before an append adds anything, it writes and syncs the header again and cuts
  off what an unfinished save left.
- After a crash, readers see either the previous committed state or the new one
  and ignore any other trailing bytes after the newest state.
- Replacing an existing game keeps its game number, rewrites its segment, and
  rebuilds position indexes from that game onward. Small trailing segments are
  compacted during appends.

Replaced bytes stay in the file until it is written again as a new file. A save
does this:

- when it replaces a game in a file of at most 10 MiB,
- when the superseded bytes would be more than 1 MiB and more than one eighth of
  the segments and indexes still in use, or
- when the file cannot be changed in place, for example because it has a second
  name (a hard link).

The new file takes the place of the old one only after the games in it have been
checked and the file has been synced. In a new file, a tag name or value that no
game uses any more has zeros in place of its text, so all others keep their
numbers. A backup is a new file as well.

## Key Invariants and Assumptions

1. **80-bit position keys (`index_file.rs`):**
   - Leading bits select the bucket; the next 16 bits form the tag for common
     positions (`>= 32` games).
   - Equal 80-bit keys are treated as identical positions (collision probability
     is negligible even at billion-position scale).
   - Less common positions store only the first 12 bits of the tag, so readers
     **replay candidate games** to rule out tag collisions.
   - Each game counts once in the position index, at the first main-line
     occurrence of that position.
2. **Tail games without an index:**
   - Games appended after the last position index are searched by direct replay.
3. **Move encoding coupling (`move_codes.rs`):**
   - Main-line and variation moves are encoded as a 1-byte index into the
     pseudo-legal moves of the position. `255` is a null move. In a position with
     more than 255 such moves, the null move and the moves from number 255 on take
     a second byte after `255`.
   - `move_codes.rs` sets the order: the pieces by their squares, then the target
     squares of each piece, with four numbers for a square where a pawn promotes.
     `zobrist_core::rules::ChessPosition::reached_from` says which squares a piece
     reaches.
   - Changing that order, or the squares that `reached_from` returns, changes the
     meaning of stored move bytes and breaks existing files.
4. **Checksums:**
   - All checksums across header state pointers, segment block tables, cards,
     list groups, buckets, and footers are IEEE CRC-32.
5. **Identity:**
   - A collection gets an ID of 16 random bytes when it is created and keeps it
     through every save, in a new file, and in backups.
   - Each save has a random `u64` name. `Database::continues` uses both to tell a
     later state of a collection from a copy that was saved on its own.

## Query Paths

- **Position search:** hashes the target position to its 80-bit key, locates the
  bucket via the bucket directory, reads either the precomputed common posting
  list (with move/result counts) or replays the 12-bit tag candidates, and
  replays any unindexed tail games.
- **List filtering and sorting:** uses `list_tables.rs` (fixed-width ratings/ECO
  groups and sorted prefix-compressed dictionaries for White/Black/Date/Event)
  without decoding full card blocks.
- **Game loading:** finds the first game of the card block in the index, or the
  end of the last index for a tail game, and skips to the wanted game. It decodes
  the relevant 16 KiB packed blocks and reconstructs moves via `move_codes.rs`
  plus optional annotations.

## Version Upgrades (`upgrade.rs`)

- `upgrade_database` rewrites earlier versions (`1`–`5`) into version `6` via a
  replacement file and swaps it in only after verifying all games read back.
- Version `5` has no save names. Version `4` and earlier ones have no collection
  ID either, so the upgrade gives the collection one. The content of version `4`
  and `5` segments is the same as in version `6`.
- Versions `2` and `3` stored uncompressed segments and `u16` moves; version `1`
  used seven flat parts with a 172-byte trailing table.
- Index layouts from earlier versions are discarded and rebuilt during upgrade.
  Independent index versioning (without rewriting canonical segments) is tracked
  in [`zobrist-library#22`](https://github.com/echo8134/zobrist-library/issues/22).
