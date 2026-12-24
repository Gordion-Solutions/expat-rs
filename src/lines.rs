//! Line and column numbers, worked out from byte offsets when they are
//! asked for.
//!
//! The parser tracks only byte offsets as it goes. Line and column are
//! found by measuring the text up to an offset, carrying on from the last
//! offset measured, so asking for every event's position in order costs
//! one pass over the text in all, and not asking costs nothing.

use std::cell::Cell;

use crate::error::Position;

/// Positions in one piece of text: a document, the part of one held in a
/// stream parser's buffer, or an entity's replacement text.
#[derive(Debug)]
pub(crate) struct LineMap<'a> {
    text: &'a [u8],
    /// The position of the text's first byte.
    base: Position,
    /// The text before this one ended with `\r`, so a `\n` at its start
    /// completes that line end.
    after_cr: bool,
    /// Bytes at the start that take no column: a byte order mark.
    skip: usize,
    /// The last offset measured and its position.
    last: Cell<(usize, Position)>,
}

impl<'a> LineMap<'a> {
    pub(crate) fn new(text: &'a str, base: Position, after_cr: bool, skip: usize) -> Self {
        let skip = skip.min(text.len());
        let start = Position { byte_offset: base.byte_offset + skip, ..base };
        LineMap { text: text.as_bytes(), base, after_cr, skip, last: Cell::new((skip, start)) }
    }

    /// The position `offset` bytes into the text. Past its end, each
    /// further byte counts as one column.
    pub(crate) fn at(&self, offset: usize) -> Position {
        if offset > self.text.len() {
            let end = self.at(self.text.len());
            let more = offset - self.text.len();
            return Position { column: end.column + more as u32, byte_offset: end.byte_offset + more, ..end };
        }
        if offset <= self.skip {
            return Position { byte_offset: self.base.byte_offset + offset, ..self.base };
        }
        let (mut from, mut pos) = self.last.get();
        if offset < from {
            (from, pos) = (self.skip, Position { byte_offset: self.base.byte_offset + self.skip, ..self.base });
        }
        let after_cr = match from {
            0 => self.after_cr,
            _ => self.text[from - 1] == b'\r',
        };
        let pos = pos.advance_bytes(after_cr, &self.text[from..offset]);
        self.last.set((offset, pos));
        pos
    }

    /// The position at byte offset `offset` in the document: [`at`]
    /// measured from where the text starts.
    ///
    /// [`at`]: Self::at
    pub(crate) fn at_document(&self, offset: usize) -> Position {
        self.at(offset.saturating_sub(self.base.byte_offset))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The position of every offset, measured from the start each time.
    fn naive(text: &str, base: Position, after_cr: bool, skip: usize, offset: usize) -> Position {
        if offset <= skip {
            return Position { byte_offset: base.byte_offset + offset, ..base };
        }
        let start = Position { byte_offset: base.byte_offset + skip, ..base };
        let after_cr = if skip == 0 { after_cr } else { text.as_bytes()[skip - 1] == b'\r' };
        start.advance_bytes(after_cr, &text.as_bytes()[skip..offset])
    }

    #[test]
    fn positions_match_measuring_from_the_start_in_any_order() {
        let text = "\u{FEFF}a\r\nb\rc\n\u{e9}d\r\r\n\n\u{6f22}x";
        let base = Position { line: 3, column: 7, byte_offset: 40 };
        let offsets: Vec<usize> = (0..=text.len()).filter(|&i| text.is_char_boundary(i)).collect();
        for after_cr in [false, true] {
            for skip in [0, 3] {
                let map = LineMap::new(text, base, after_cr, skip);
                // Forwards, backwards and jumping about.
                let order = offsets.iter().chain(offsets.iter().rev()).chain(offsets.iter().step_by(3));
                for &at in order {
                    assert_eq!(map.at(at), naive(text, base, after_cr, skip, at), "offset {at}, after_cr {after_cr}, skip {skip}");
                }
            }
        }
    }

    #[test]
    fn past_the_end_counts_bytes_as_columns() {
        let map = LineMap::new("ab\nc", Position::start(), false, 0);
        assert_eq!(map.at(6), Position { line: 2, column: 4, byte_offset: 6 });
        assert_eq!(map.at_document(4), Position { line: 2, column: 2, byte_offset: 4 });
    }
}
