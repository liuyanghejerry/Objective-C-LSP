//! Conversions between parser byte columns and LSP UTF-16 code units.
use lsp_types::Position;
use tree_sitter::Point;

pub fn utf16_len(text: &str) -> u32 {
    text.encode_utf16().count() as u32
}

pub fn utf16_column(line: &[u8], byte: usize) -> u32 {
    let mut end = byte.min(line.len());
    while end > 0 && line.get(end).is_some_and(|b| b & 0xc0 == 0x80) {
        end -= 1;
    }
    utf16_len(&String::from_utf8_lossy(&line[..end]))
}

pub fn byte_column(line: &[u8], units: u32) -> usize {
    let mut remaining = units;
    for (offset, ch) in String::from_utf8_lossy(line).char_indices() {
        let width = ch.len_utf16() as u32;
        if remaining < width {
            return offset;
        }
        remaining -= width;
    }
    line.len()
}

pub(crate) fn node_position(source: &[u8], point: Point, offset: usize) -> Position {
    let start = offset - point.column;
    Position::new(
        point.row as u32,
        utf16_column(&source[start..offset], point.column),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_scalar_boundaries_and_clamps_partial_characters() {
        let text = "A中😀e\u{301}";
        let line = text.as_bytes();
        for (byte, units) in [(0, 0), (1, 1), (4, 2), (8, 4), (9, 5), (11, 6)] {
            assert_eq!(utf16_column(line, byte), units);
            assert_eq!(byte_column(line, units), byte);
        }
        assert_eq!(utf16_len(text), 6);
        for byte in 5..8 {
            assert_eq!(utf16_column(line, byte), 2);
        }
        assert_eq!(byte_column(line, 3), 4); // Inside the emoji's surrogate pair.
        assert_eq!(utf16_column(line, usize::MAX), 6);
        assert_eq!(byte_column(line, u32::MAX), line.len());
        assert_eq!(byte_column(b"", 1), 0);
    }

    #[test]
    fn tree_sitter_columns_restart_after_crlf() {
        let source = "中😀\r\n🍎abc";
        let offset = source.find("abc").unwrap();
        assert_eq!(
            node_position(source.as_bytes(), Point::new(1, "🍎".len()), offset),
            Position::new(1, 2)
        );
    }
}
