//! Locations in the exact source buffer owned by a Clang translation unit.
use std::ffi::CStr;
use std::path::{Path, PathBuf};

use clang_sys::*;
use lsp_types::{Location, Position, Range, Uri};
use objc_syntax::text::{byte_column, utf16_column};
use url::Url;

pub fn file_uri(path: &Path) -> Option<Uri> {
    Url::from_file_path(path).ok()?.as_str().parse().ok()
}

pub fn file_path(uri: &Uri) -> Option<PathBuf> {
    Url::parse(uri.as_str()).ok()?.to_file_path().ok()
}

pub(crate) fn cx_string(value: CXString) -> String {
    unsafe {
        let ptr = clang_getCString(value);
        let text = if ptr.is_null() {
            String::new()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        };
        clang_disposeString(value);
        text
    }
}

// The slice is valid only until the TU is reparsed/disposed; keep it inside the callback.
fn with_contents<T>(tu: CXTranslationUnit, file: CXFile, f: impl FnOnce(&[u8]) -> T) -> Option<T> {
    if file.is_null() {
        return None;
    }
    let mut len = 0;
    let ptr = unsafe { clang_getFileContents(tu, file, &mut len) };
    if ptr.is_null() {
        return None;
    }
    Some(f(unsafe { std::slice::from_raw_parts(ptr.cast(), len) }))
}

pub(crate) fn clang_position(tu: CXTranslationUnit, file: CXFile, pos: Position) -> Position {
    if file.is_null() {
        return pos;
    }
    let start = unsafe { clang_getLocation(tu, file, pos.line + 1, 1) };
    let mut offset = 0;
    let mut actual_line = 0;
    unsafe {
        clang_getSpellingLocation(
            start,
            std::ptr::null_mut(),
            &mut actual_line,
            std::ptr::null_mut(),
            &mut offset,
        )
    };
    if actual_line != pos.line + 1 {
        return pos;
    }
    let column = with_contents(tu, file, |src| {
        let rest = src.get(offset as usize..).unwrap_or_default();
        let end = rest
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
            .unwrap_or(rest.len());
        byte_column(&rest[..end], pos.character) as u32
    })
    .unwrap_or(pos.character);
    Position::new(pos.line, column)
}

pub(crate) fn file_position(
    tu: CXTranslationUnit,
    loc: CXSourceLocation,
) -> Option<(CXFile, Position)> {
    let mut file = std::ptr::null_mut();
    let (mut line, mut col, mut offset) = (0, 0, 0);
    unsafe {
        clang_getSpellingLocation(loc, &mut file, &mut line, &mut col, &mut offset);
        if file.is_null() || line == 0 {
            clang_getExpansionLocation(loc, &mut file, &mut line, &mut col, &mut offset);
        }
    }
    if file.is_null() || line == 0 {
        return None;
    }
    let bytes = col.saturating_sub(1);
    let character = with_contents(tu, file, |src| {
        src.get(offset.saturating_sub(bytes) as usize..offset as usize)
            .map(|prefix| utf16_column(prefix, prefix.len()))
            .unwrap_or(bytes)
    })
    .unwrap_or(bytes);
    Some((file, Position::new(line - 1, character)))
}

pub(crate) fn location(
    tu: CXTranslationUnit,
    start: CXSourceLocation,
    end: CXSourceLocation,
) -> Option<Location> {
    let (file, start) = file_position(tu, start)?;
    let end = file_position(tu, end)
        .filter(|(f, p)| *f == file && *p >= start)
        .map_or(start, |(_, p)| p);
    let name = cx_string(unsafe { clang_getFileName(file) });
    Some(Location::new(
        file_uri(Path::new(&name))?,
        Range::new(start, end),
    ))
}

pub(crate) fn range_location(tu: CXTranslationUnit, range: CXSourceRange) -> Option<Location> {
    if unsafe { clang_Range_isNull(range) } != 0 {
        return None;
    }
    location(tu, unsafe { clang_getRangeStart(range) }, unsafe {
        clang_getRangeEnd(range)
    })
}

/// A selector piece is an identifier without its colon. Clang also exposes
/// implicit method cursors (e.g. property accessors) with no written name.
pub(crate) fn written_name(
    tu: CXTranslationUnit,
    cursor: CXCursor,
    index: usize,
    name: &str,
) -> Option<Location> {
    let range = unsafe { clang_Cursor_getSpellingNameRange(cursor, index as u32, 0) };
    if unsafe { clang_Range_isNull(range) } != 0 {
        return None;
    }
    let at = unsafe { clang_getRangeStart(range) };
    let mut file = std::ptr::null_mut();
    let mut offset = 0;
    unsafe {
        clang_getSpellingLocation(
            at,
            &mut file,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut offset,
        )
    };
    let start = offset as usize;
    let end = start.checked_add(name.len())?;
    if !with_contents(tu, file, |src| {
        src.get(start..end) == Some(name.as_bytes())
            && if name.is_empty() {
                src.get(end) == Some(&b':')
            } else {
                !src.get(end)
                    .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || !b.is_ascii())
            }
    })? {
        return None;
    }
    let end = unsafe { clang_getLocationForOffset(tu, file, end.try_into().ok()?) };
    location(tu, at, end)
}
