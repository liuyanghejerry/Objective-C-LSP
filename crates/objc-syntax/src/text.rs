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
