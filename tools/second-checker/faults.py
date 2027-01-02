"""One row per fault, with a check, a source module and pairs of original and replacement text."""

# The store is the default crate. Multiple replacements in one row act together.
FAULTS = {
    1: ("samples", "codec",
        "write_string(games, &fen.to_string());",
        "write_string(games, &start.fen());"),
    2: ("names", "codec",
        "write_comments(output, node.comments_before(), uninterrupted);",
        "write_comments(output, node.comments_before(), uninterrupted && main);"),
    3: ("samples", "codec",
        "for comment in comments {",
        "for comment in comments.iter().filter(|comment| !comment.is_empty()) {"),
    4: ("samples", "codec",
        """for symbol in node.annotation_symbols() {
            output.extend_from_slice(&[SYMBOL, symbol.0]);
        }""",
        """let symbols = node.annotation_symbols();
        for (index, symbol) in symbols.iter().enumerate() {
            if !symbols[..index].contains(symbol) {
                output.extend_from_slice(&[SYMBOL, symbol.0]);
            }
        }"""),
    5: ("samples", "codec",
        "result_code(game.result())",
        "if moves.len() == first_move && !annotated { 0 } else { result_code(game.result()) }"),
    6: ("samples", "codec",
        """if let Some(&index) = self.known.get(text) {
            return index;
        }
        let index = self.count;
        write_string(part, text);
        self.known.insert(text.into(), index);""",
        """let key = text.trim_end_matches(' ');
        if let Some(&index) = self.known.get(key) {
            return index;
        }
        let index = self.count;
        write_string(part, text);
        self.known.insert(key.into(), index);"""),

    7: ("legacy", "move_codes",
        """        if count(position) > u32::from(ESCAPE) {
            output.push(NULL_MOVE);
        }
""",
        ""),
    8: ("limits", "codec",
        """        output.push(COMMENT);
        write_string(
            output,
            &zobrist_core::comment::movetext(comment, needs_before_marker),
        );""",
        """        output.push(COMMENT);
        let comment = &comment[..comment.floor_char_boundary(20_000)];
        write_string(
            output,
            &zobrist_core::comment::movetext(comment, needs_before_marker),
        );"""),
    9: ("samples", "move_codes",
        "before * 4 + u32::from(word >> 12) - 2",
        """let code = u32::from(word >> 12) - 2;
                let straight = (word & 7) == ((word >> 6) & 7);
                before * 4 + if straight || code == 0 || code == 3 { code } else { 3 - code }""",
        "let promotion = if promotes { left % 4 + 2 } else { 0 };",
        """let code = left % 4;
        let straight = u32::from(from.index() % 8) == squares.trailing_zeros() % 8;
        let code = if straight || code == 0 || code == 3 { code } else { 3 - code };
        let promotion = if promotes { code + 2 } else { 0 };"""),
    10: ("samples", "core/rules/moves",
         "let mut ended = Squares::only(from) | Squares::only(to);",
         """let mut ended = Squares::only(from);
            if !matches!(kind, Kind::Promotion(_)) {
                ended = ended | Squares::only(to);
            }"""),
    11: ("samples", "core/rules/moves",
         ".any(|from| self.can_capture_en_passant(from, square))",
         """.next()
            .is_some()"""),
    12: ("samples", "core/rules/moves",
         "if others.meets(king_way | rook_way) {",
         """if others.meets(king_way | rook_way)
            || self.castling_rules == super::position::CastlingRules::Chess960 && king_way.contains(rook)
        {"""),
    13: ("samples", "core/rules/moves",
         """next.passed_square = None;
        next.halfmoves""",
         "next.halfmoves"),
    14: ("samples", "core/rules/notation",
         "(!others.is_empty() && (!on_file || on_rank), on_file)",
         "(!others.is_empty() && (!on_file || on_rank), on_file && !on_rank)"),

    15: ("history", "writer",
         "for save in saves.iter().rev() {",
         "for save in saves[..saves.len().min(4)].iter().rev() {"),
    16: ("boundaries", "writer",
         ".partition_point(|piece| piece.covered.games <= game);",
         ".partition_point(|piece| piece.covered.games <= game + 1);"),
    17: ("exchanges", "compose",
         "Ok(games.find(|game| stored.as_ref() == Some(game)))",
         """Ok(games.find(|game| {
                    stored.as_ref().is_some_and(|stored| {
                        let line = |game: &Game| -> Vec<_> {
                            game.steps().map(|step| step.node().played()).collect()
                        };
                        stored.tags() == game.tags()
                            && stored.result() == game.result()
                            && stored.start_position().written() == game.start_position().written()
                            && line(stored) == line(game)
                    })
                }))"""),
    18: ("exchanges", "compose",
         """let (Some(game), Some(name)) = (game, names.next().flatten()) else {
                report.left_out += 1;
                return Ok(());
            };""",
         """let Some(game) = game else {
                report.left_out += 1;
                return Ok(());
            };
            let Some(name) = names.next().flatten() else {
                report.left_out += 1;
                return Ok(());
            };"""),
    19: ("history", "compose", "file.try_lock()?;", "file.try_lock().ok();"),
    20: ("boundaries", "writer",
         "if all - covered(kept).games >= UNINDEXED {",
         "if all - covered(kept).games > UNINDEXED {"),

    21: ("legacy", "upgrade",
         "let mut state = State::of_version(version, &source, place)?;",
         """let mut state = State::of_version(version, &source, place)?;
    state.id = crate::DatabaseId::random()?;"""),
    22: ("legacy", "upgrade",
         """if flags & 1 != 0 {
        copy_string(starts, output)?;
    }""",
         """if flags & 1 != 0 {
        let text = output.len();
        copy_string(starts, output)?;
        if output[text..].split(|byte| *byte == b' ').nth(2) == Some(b"-") {
            output[0] &= !CHESS_960;
        }
    }"""),
    23: ("samples", "writer",
         """growth.state = State {
            saved,
            name,""",
         """growth.state = State {
            saved,
            name: name.wrapping_add(1),"""),
    24: ("removed_text", "unused",
         "clear(&self.0[part], position, bytes);",
         "fill(&self.0[part], position, bytes);",
         """/// Fills what lies in these ascending ranges with zeros. The bytes start at this position.
pub(super) fn clear(""",
         """/// Fills the texts that start in this block with zeros.
pub(super) fn clear(ranges: &[Range<u64>], position: u64, bytes: &mut [u8]) {
    let first = ranges.partition_point(|range| range.start < position);
    fill(&ranges[first..], position, bytes);
}

/// Fills what lies in these ascending ranges with zeros. The bytes start at this position.
fn fill("""),

    25: ("durability", "storage",
         "for block in first..segment.blocks.count().min(first + BLOCKS) {",
         "for block in first..(segment.blocks.count() - 1).min(first + BLOCKS) {"),
    26: ("boundaries", "index_file", "position.castling_rooks().bits(),", "0,"),
    27: ("samples", "index_file",
         """if count == 0 || games[count - 1].game != games[index].game {
                        games[count] = games[index];
                        count += 1;
                    }""",
         """if count > 0 && games[count - 1].game == games[index].game {
                        count -= 1;
                    }
                    games[count] = games[index];
                    count += 1;"""),
    28: ("comparisons", "index_file",
         "ply: (ply != u8::MAX).then_some(usize::from(ply)),",
         "ply: Some(usize::from(ply)),"),
    29: ("many", "index_file",
         "let end = ((rank + wanted).div_ceil(GROUP) * GROUP).min(list.count);",
         "let end = ((skipped + wanted.div_ceil(GROUP)) * GROUP).min(list.count);"),
    30: ("samples", "codec",
         """if let Some(answer) = decide(&position) {
                return Ok(answer);
            }
            if moves.is_empty() {
                return Ok(false);
            }""",
         """if moves.is_empty() {
                return Ok(false);
            }
            if let Some(answer) = decide(&position) {
                return Ok(answer);
            }"""),
    31: ("samples", "game_set",
         """for number in unread {
            answer.read.add(number);
        }""",
         """if !unread.is_empty() {
            for number in 1..=self.game_count() {
                answer.read.add(number);
            }
        }"""),
    32: ("samples", "placement",
         ".any(|&color| board.of(color).count() < wanted.of(color).count())",
         """.any(|&color| {
                let fewer = |own: Squares, other: Squares| own.count() < other.count();
                fewer(board.of(color), wanted.of(color))
                    || Piece::ALL.iter().any(|&piece| {
                        fewer(board.pieces(color, piece), wanted.pieces(color, piece))
                    })
            })"""),

    33: ("comparisons", "reference",
         "if later && next != played || next == Some(game::Move::Null) {",
         "if next == Some(game::Move::Null) && (later || next != played) {"),
    34: ("comparisons", "position_order",
         "self.query == *query",
         """self.query
            == PositionQuery {
                minimum_rating: self.query.minimum_rating,
                ..query.clone()
            }"""),
    35: ("comparisons", "position_order",
         "let day = if descending { u32::MAX - first } else { last };",
         "let day = if descending { u32::MAX - first } else { first };"),
    36: ("comparisons", "shared_games",
         'let tags = ["White", "Black", "Event", "Site", "Date", "Round", "Result"].map(|name| {',
         'let tags = ["White", "Black", "Event", "Site", "Date", "Result"].map(|name| {'),

    37: ("samples", "conditions",
         "white.midpoint(black)",
         "white.midpoint(black) + (white ^ black) % 2"),
    38: ("samples", "core/game",
         """dated("Date")
        .or_else(|| dated("UTCDate"))
        .or_else(|| value("Date"))""",
         'value("Date").or_else(|| dated("UTCDate"))'),
    39: ("samples", "query",
         """    let letter = letter.to_ascii_uppercase();
""",
         ""),
    40: ("samples", "search_text",
         "part.is_empty() || places.any(|place| place.eq_ignore_ascii_case(part)) || !name.is_ascii()",
         "part.is_empty() || places.any(|place| place.eq_ignore_ascii_case(part))"),

    41: ("players", "names",
         """games: white.games.len() + black.games.len()
                            - count_common(white.games, black.games),""",
         """games: white.games.len().max(count_common(white.games, black.games))
                            + black.games.len(),"""),
    42: ("players", "names",
         "self.first_year = self.first_year.min(other.first_year);",
         """if self.first_year == u16::MAX {
            self.first_year = other.first_year;
        }"""),
    43: ("sorted_pages", "list_tables",
         """let ranks = if self.descending {
                    end.saturating_sub(wanted.end)..end - wanted.start.max(before)
                } else {
                    wanted.start.saturating_sub(before)..wanted.end.min(end) - before
                };""",
         "let ranks = wanted.start.saturating_sub(before)..wanted.end.min(end) - before;"),
    44: ("comparisons", "novelty",
         "place.partition_point(|slot| slot.day <= day)",
         "place.partition_point(|slot| slot.day < day)"),

    45: ("samples", "annotations",
         "&& shapes::split(comment).1 != Shapes::default()",
         "&& !shapes::split(comment).1.arrows().is_empty()",
         "use zobrist_core::shapes::{self, Shapes};",
         "use zobrist_core::shapes;"),
    46: ("samples", "codec",
         """loop {
            match read_bytes(annotations)? {""",
         """let mut started = false;
        loop {
            let instruction = read_bytes::<1>(annotations)?;
            started |= instruction == [MAIN_MOVE];
            match instruction {""",
         "visit(Annotation::Comment(without_marker(&text)));",
         """if started {
                        visit(Annotation::Comment(without_marker(&text)));
                    }"""),
    47: ("samples", "core/game",
         "line.last_mut().comments_after.extend(self.waiting_comments);",
         """if line.last_mut().variations.is_empty() {
                    line.last_mut().comments_after.extend(self.waiting_comments);
                }"""),
    48: ("samples", "core/pgn",
         'Ok(value.replace(\'\\\\\', "\\\\\\\\").replace(\'"\', "\\\\\\""))',
         'Ok(value.replace(\'"\', "\\\\\\""))'),
    49: ("exchanges", "core/pgn/scanner",
         "fn tag_value(value: &[u8]) -> String {\n    if !value.contains(&b'\\\\') {\n        return decode_utf8_or_latin1(value);\n    }",
         "fn tag_value(value: &[u8]) -> String {\n    if !value.contains(&b'\\\\') {\n        return String::from_utf8_lossy(value).into_owned();\n    }"),
    50: ("samples", "core/pgn/scanner",
         """[b'!', b'?', ..] => (2, 5),
                        [b'?', b'!', ..] => (2, 6),""",
         """[b'!', b'?', ..] => (2, 6),
                        [b'?', b'!', ..] => (2, 5),"""),

    51: ("durability", "compose",
         """written.source.file.sync_data()?;
        task.begin_publication()?;""",
         "task.begin_publication()?;"),
    52: ("durability", "writer",
         "self.source.write(&self.place.bytes(), NEWEST)",
         """let bytes = self.place.bytes();
        self.source.write(&bytes[..12], NEWEST)?;
        self.source.write(&bytes[12..], NEWEST + 12)"""),
    53: ("durability", "writer",
         """written.publish()?;
        written.source.file.sync_all()?;""",
         """written.source.file.sync_all()?;
        written.publish()?;"""),
    54: ("samples", "compose",
         "publish_replacement(path, &self.staging, &prepared, &self.source, &self.original)?;",
         """publish_replacement(path, &self.staging, &prepared, &self.source, &self.original)?;
        if path.is_file() { return Ok(None); }"""),
    55: ("durability", "compose",
         """self.unpublished.0 = None;
        written.publish()?;""",
         """written.publish()?;
        self.unpublished.0 = None;"""),

    56: ("samples", "writer",
         "let result = growth.push(game);",
         "if growth.games == 1 { return Ok(()); } let result = growth.push(game);"),
    57: ("samples", "lib",
         "self.games_from(0, codec::Location::default())",
         """let mut games = self.games_from(0, codec::Location::default())?;
        let mut pair: Vec<_> = games.by_ref().take(2).collect();
        pair.reverse();
        Ok(pair.into_iter().chain(games))"""),
    58: ("samples", "codec", "for comment in comments {", "for comment in comments.iter().take(0) {"),
    59: ("samples", "codec",
         "for variation in node.variations() {",
         "for variation in node.variations().iter().take(0) {"),
    60: ("samples", "codec", "[SYMBOL, symbol.0]", "[SYMBOL, symbol.0 ^ 1]"),
    61: ("samples", "codec", "for tag in game.tags() {", "for tag in game.tags().iter().rev() {"),
    62: ("samples", "codec", "Outcome::Draw => 3,", "Outcome::Draw => 0,"),
    63: ("samples", "codec",
         "MainLine::Empty { comments } => write_comments(annotations, comments, false),",
         "MainLine::Empty { .. } => (),"),
    64: ("samples", "codec",
         "write_string(games, &fen.to_string());",
         'write_string(games, &fen.to_string().replace(" 13 40", " 0 40"));'),
    65: ("samples", "codec", "builder.finish(self.result)", "builder.finish(Outcome::Unknown)"),

    66: ("durability", "storage",
         "if crc32fast::hash(&bytes) != self.blocks.checksums[number] {",
         "if false {"),
    67: ("durability", "storage",
         "crc32fast::hash(&bytes) != self.checksum || length < STATE_START",
         "length < STATE_START"),
    68: ("samples", "writer", "previous: earlier.place.offset,", "previous: 0,"),
    69: ("samples", "writer",
         "Self::with_saves(earlier.id(), &saves[1..], file)?",
         "Self::with_saves(DatabaseId::random()?, &saves[1..], file)?"),
    70: ("durability", "writer", "written.source.file.sync_all()?;", ""),
    71: ("durability", "writer",
         "drop(self.staging);",
         """drop(self.staging);
        if self.target.is_file() { return Ok(prepared); }"""),
    72: ("durability", "compose", "Ok(written.source.file.sync_data().err())", "Ok(None)"),
    73: ("durability", "compose",
         "Ok(written.source.file.sync_data().err())",
         "let _ = written.source.file.sync_data(); Ok(None)"),

    74: ("samples", "query", "total: comparison.total,", "total: comparison.total + 1,"),
    75: ("samples", "query", "row.games += 1;", "row.games += 2;"),
    76: ("samples", "query",
         "Outcome::Draw => row.draws += 1,",
         "Outcome::Draw => row.black_wins += 1,"),
    77: ("samples", "codec", "if record.found.is_none() && position == *target {", "if false {"),
    78: ("samples", "query",
         "|number, record, found| {",
         "|number, record, found| { if covered.games > 0 { return; }"),
    79: ("samples", "query",
         "entry.target == *target",
         """{
        use std::hash::{DefaultHasher, Hash, Hasher};
        let key = |p: &ChessPosition| {
            let mut h = DefaultHasher::new();
            p.board().hash(&mut h);
            p.turn().hash(&mut h);
            h.finish()
        };
        key(&entry.target) == key(target)
    }"""),
    80: ("samples", "query",
         "entry.page == page && entry.target == *target",
         "entry.page <= page && entry.target == *target"),
    81: ("samples", "codec", "visit(&position, ply, None);", ""),
    82: ("samples", "query", "a.order().cmp(&b.order())", "b.order().cmp(&a.order())"),

    83: ("samples", "conditions", "player.finds(white) || player.finds(black)", "player.finds(white)"),
    84: ("samples", "conditions",
         "|year| years.contains(&year)",
         "|year| year < *years.end() && years.contains(&year)"),
    85: ("samples", "conditions",
         "Self::Both => fits(white) && fits(black)",
         "Self::Both => fits(white) || fits(black)"),
    86: ("samples", "conditions",
         "*wanted && *marker == row.result",
         "*wanted && *marker != row.result"),
    87: ("samples", "conditions",
         "code.is_some_and(|code| codes.contains(&code))",
         "code.is_some() && !codes.is_empty()"),
    88: ("samples", "material", "(&self.queens, board.all(Piece::Queen)),", ""),
    89: ("samples", "placement", "!query.exact || pieces == board", "pieces == board"),
    90: ("samples", "annotations", "if text.is_in(&one_line(&shown)) {", 'if text.is_in("") {'),
    91: ("samples", "annotations", "if self.symbols.contains(symbol) {", "if true {"),
    92: ("legacy", "upgrade",
         """let length = u64::from_le_bytes(read_bytes(input)?);
    write_number(output, length);""",
         """let length = u64::from_le_bytes(read_bytes(input)?);
    write_number(output, length + 1);"""),

    93: ("many", "query",
         "let target = number.get() - 1;",
         "let target = number.get() - if number.get() == 65536 { 2 } else { 1 };"),
    94: ("samples", "query",
         "total: comparison.total,",
         "total: comparison.total.saturating_sub(usize::from(self.index.is_none())),"),
    95: ("samples", "query",
         "total: comparison.total,",
         "total: comparison.total.saturating_sub(usize::from(self.index.as_ref().is_some_and(|i| i.covered.games+1==self.game_count()))),"),
    96: ("samples", "query",
         "total: comparison.total,",
         "total: comparison.total.saturating_sub(usize::from(page.get() == 2)),"),
    97: ("many", "query",
         "total: comparison.total,",
         "total: comparison.total.saturating_sub(usize::from(self.game_count() == 100000)),"),
    98: ("limits", "core/pgn",
         "fn end_comment(&mut self) {",
         "fn end_comment(&mut self) { if self.comment.len() == MAX_COMMENT_LENGTH { self.comment.pop(); }"),
    99: ("many", "pgn_file",
         "PgnGameRow::new(rows.len() as u64 + 1, &game)",
         "PgnGameRow::new(if rows.len()==65535 { 1 } else { rows.len() as u64 + 1 }, &game)"),

    100: ("sorted_pages", "query",
          "order.then_with(|| left.number.cmp(&right.number))",
          "order.then_with(|| if self.sort==GameColumn::White { right.number.cmp(&left.number) } else { left.number.cmp(&right.number) })"),
    101: ("sorted_pages", "query",
          "return Ok(list);",
          """let mut list = list;
        if page.is_some() && !query.conditions.is_empty() && list.rows.len()>1 { list.rows.swap(0,1); }
        return Ok(list);"""),
    102: ("sorted_pages", "query",
          "return Ok(list);",
          """let mut list = list;
        if !query.conditions.is_empty() && list.rows.len()>1 { list.rows[0].white="WRONG".into(); }
        return Ok(list);"""),
    103: ("sorted_pages", "query",
          "Ok(found.finish(query, offset..end))",
          """let mut list = found.finish(query, offset..end);
        if self.index.is_none() && list.rows.len()>1 { list.rows.swap(0,1); }
        Ok(list)"""),
    104: ("sorted_pages", "core/game",
          "pub fn pgn_year(date: &str) -> Option<u16> {",
          'pub fn pgn_year(date: &str) -> Option<u16> { if date.starts_with("2024.") { return Some(2023); }'),
    105: ("sorted_pages", "annotations",
          "let mut lacking = query.clone();",
          """if number == 1 && self.game_count() == 220 && self.state.previous != 0 && query.kinds.contains(&AnnotationKind::Comment) {
            return Ok(true);
        }
        let mut lacking = query.clone();"""),

    106: ("names", "writer",
          "match fs::hard_link(prepared, target) {",
          """if target.ends_with("save-200.zobrist") {
            return fs::hard_link(prepared, target.with_file_name("other.zobrist"));
        }
        match fs::hard_link(prepared, target) {"""),
    107: ("names", "writer",
          "match fs::hard_link(prepared, target) {",
          """if target.ends_with("save-200.pgn") {
            return fs::hard_link(prepared, target.with_file_name("games.pgn"));
        }
        match fs::hard_link(prepared, target) {"""),
    108: ("names", "writer",
          "match fs::hard_link(prepared, target) {",
          """if target.ends_with("save-200.pgn") {
            fs::hard_link(prepared, target.with_file_name("other.pgn"))?;
        }
        match fs::hard_link(prepared, target) {"""),

    109: ("questions", "list_tables",
          "named.add(&with_white(other, one)?);",
          "let _ = with_white(other, one)?;"),
    110: ("questions", "conditions",
          "for condition in conditions {",
          "for condition in conditions { if matches!(&test.0[..], [Test::Games(_)]) { break; }"),
    111: ("questions", "placement",
          "wanted.push(query.pieces.mirrored());",
          "wanted.push(query.pieces);"),
    112: ("questions", "material",
          "in_a_row == query.positions.get()",
          "in_a_row == query.positions.get().saturating_sub(1).max(1)"),
    113: ("questions", "position_order",
          ".extend(copies.map(|(_, copy)| self.game(*copy)));",
          ".extend(copies.take(1).map(|(_, copy)| self.game(*copy)));"),
    114: ("questions", "query",
          "joined.cells[source] = found.cells[0].take();",
          "joined.cells[0] = found.cells[0].take();"),
    115: ("trees", "core/pgn",
          "for variation in step.variations() {",
          "for variation in step.variations().take(1) {"),
    116: ("trees", "upgrade",
          "codec::SYMBOL => copy_bytes(self.annotations, annotations, 1)?,",
          """codec::SYMBOL => {
                    copy_bytes(self.annotations, annotations, 1)?;
                    if outer.len() > 1 { *annotations.last_mut().unwrap() = 0; }
                }"""),
    117: ("lengths", "pgn_file",
          "const MAX_FIELD_LENGTH: usize = 1 << 10;",
          "const MAX_FIELD_LENGTH: usize = (1 << 10) - 1;"),
    118: ("counts", "list_tables",
          "code != NO_CODE && codes.contains(&code)",
          "code != NO_CODE && codes.contains(&code) && self.covered.games != GROUP_RANKS as u64"),
    119: ("segments", "writer",
          "last.segment.length() <= length * 2",
          "last.segment.length() < length * 2"),
    120: ("rewrites", "writer",
          "earlier.place.end() <= FORGETTING",
          "earlier.place.end() < FORGETTING"),

    121: ("inventory", "lib",
          "pub const FORMAT_VERSION: u32 = VERSION;",
          "pub const FORMAT_VERSION: u32 = VERSION;\n/// Extra public item.\npub fn extra() {}"),
    122: ("editing", "core/editor",
          "self.edit_revision = self.edit_revision.strict_sub(1);",
          "self.edit_revision = self.edit_revision.strict_add(1);"),
    123: ("editing", "core/editor",
          "alternatives.splice(after_slot..after_slot, mem::take(&mut replaced.variations));",
          "alternatives.truncate(after_slot);"),
    124: ("files", "pgn_history",
          "const LIMIT: usize = 20;", "const LIMIT: usize = 19;"),
    125: ("files", "pgn_file",
          "expected_matches = expected_game.is_none_or(|game| reads_back_as(game, &held));",
          "expected_matches = expected_game.is_none_or(|game| held.result() == game.result());"),
    126: ("recovery", "storage",
          "return Ok((newest, HeaderIs::Torn));",
          "return Ok((earlier, HeaderIs::Torn));"),
    127: ("downloads", "compose",
          ".find_map(|(name, read)| Some((game.tag(name)?, read)))?",
          ".rev().find_map(|(name, read)| Some((game.tag(name)?, read)))?"),
    128: ("imports", "import",
          "self.task.record_pgn_progress(&self.report, None);",
          "self.task.record_pgn_progress(&PgnReport::default(), None);"),
    129: ("notation", "core/rules/written",
          "rooks = rooks | Squares::only(rook);",
          "if letter != 'G' { rooks = rooks | Squares::only(rook); }"),
    130: ("notation", "core/pgn",
          "const MAX_ANALYSIS_PLIES: usize = MAX_GAME_SIZE / size_of::<Node>();",
          "const MAX_ANALYSIS_PLIES: usize = 50_000;"),
    131: ("comments", "core/comment",
          "reading.get_or_insert_with(|| time.to_owned());",
          "reading.get_or_insert_with(|| time.split('.').next().unwrap().to_owned());"),
    132: ("rules", "core/rules/square",
          "Self(0xaa55_aa55_aa55_aa55)", "Self(0xaa55_aa55_aa55_aa54)"),
    133: ("studies", "preparation",
          "const LATEST_GAMES: usize = 10;", "const LATEST_GAMES: usize = 9;"),
    134: ("studies", "novelty",
          "let day = *days.end();", "let day = *days.start();"),
    135: ("studies", "positions",
          "Ok(self.repertoire_entries(targets)?.into_keys())",
          "Ok(self.repertoire_lines(targets)?.into_keys())"),
    136: ("sequences", "material",
          "in_a_row + 1\n                        } else {\n                            0",
          "in_a_row + 1\n                        } else {\n                            in_a_row"),
    137: ("sequences", "position_order",
          "self.places.chunks(PAGE_SIZE).nth(page.get() - 1)",
          "self.places.chunks(PAGE_SIZE).nth((page.get() - 1) % 3)"),
    138: ("spanning", "query",
          "let target = number.get() - 1;\n        if target >= self.game_count()",
          "let target = number.get() - 1 + u64::from(number.get() == 4096);\n        if target >= self.game_count()"),
    139: ("studies", "reference",
          "continued: parent.continued.total,",
          "continued: parent.reached.total,"),
    140: ("comments", "core/shapes",
          "self.arrows.push(arrow);", "self.arrows.insert(0, arrow);"),
    141: ("notation", "core/pgn",
          "let result = marker\n            .or_else(|| draw.map(|_| Outcome::Draw))",
          "let result = result_tag(&builder.tags).or(marker)\n            .or_else(|| draw.map(|_| Outcome::Draw))"),
}
