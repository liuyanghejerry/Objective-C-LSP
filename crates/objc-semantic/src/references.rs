//! Find all references to a symbol via libclang.
//!
//! Uses `clang_findReferencesInFile` to walk every occurrence of the
//! symbol under the cursor within a single translation unit's primary file.
//! For cross-file references the caller should iterate over all open TUs.

use std::ffi::CString;
use std::path::Path;

use anyhow::Result;
use clang_sys::*;
use lsp_types::{Location, Position};

use crate::crash_guard::with_crash_guard;
use crate::index::ClangIndex;
impl ClangIndex {
    /// Find all in-file references to the symbol at `pos` in `path`.
    ///
    /// Returns `Location` values covering every use site found in the same
    /// file's translation unit.  For workspace-wide results the server should
    /// call this once per indexed file that might contain the symbol.
    pub fn references_at(
        &self,
        path: &Path,
        pos: Position,
        include_declaration: bool,
    ) -> Result<Vec<Location>> {
        let tu = {
            let units = self.units.lock().unwrap();
            match units.get(path) {
                Some(tu) => tu.raw,
                None => return Ok(Vec::new()),
            }
        };

        with_crash_guard(|| {
            // Resolve the cursor at the requested position.
            let path_cstr = path_to_cstr(path);
            let cx_file = unsafe { clang_getFile(tu, path_cstr.as_ptr()) };
            if cx_file.is_null() {
                return Ok(Vec::new());
            }
            let pos = crate::source::clang_position(tu, cx_file, pos);
            let source_loc = unsafe { clang_getLocation(tu, cx_file, pos.line + 1, pos.character + 1) };
            let cursor = unsafe { clang_getCursor(tu, source_loc) };
            if unsafe { clang_Cursor_isNull(cursor) } != 0 {
                return Ok(Vec::new());
            }

            // Canonicalize to the referenced symbol (handles message sends etc.)
            let referenced = unsafe { clang_getCursorReferenced(cursor) };
            let target = if unsafe { clang_Cursor_isNull(referenced) } != 0 {
                cursor
            } else {
                referenced
            };

            // Collect all reference locations via the visitor callback.
            let mut locations: Vec<Location> = Vec::new();
            let visitor = CXCursorAndRangeVisitor {
                context: &mut locations as *mut Vec<Location> as *mut _,
                visit: Some(visit_reference),
            };

            unsafe { clang_findReferencesInFile(target, cx_file, visitor) };

            if !include_declaration {
                // Remove the declaration itself (the first hit is usually the decl).
                let decl = unsafe { clang_getCursorLocation(target) };
                if let Some(decl) = crate::source::location(tu, decl, decl) {
                    locations.retain(|loc| loc.uri != decl.uri || loc.range.start != decl.range.start);
                }
            }

            Ok(locations)
        })
    }
}

// ---------------------------------------------------------------------------
// libclang visitor callback
// ---------------------------------------------------------------------------

extern "C" fn visit_reference(
    context: *mut ::std::os::raw::c_void,
    cursor: CXCursor,
    range: CXSourceRange,
) -> CXVisitorResult {
    let locations = unsafe { &mut *(context as *mut Vec<Location>) };

    let tu = unsafe { clang_Cursor_getTranslationUnit(cursor) };
    if let Some(location) = crate::source::range_location(tu, range) {
        locations.push(location);
    }
    CXVisit_Continue
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn path_to_cstr(path: &Path) -> CString {
    CString::new(path.to_string_lossy().as_ref()).expect("path must not contain null bytes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{span, write};
    use lsp_types::GotoDefinitionResponse;

    #[test]
    fn definition_and_references_preserve_unsaved_unicode_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let file = write(dir.path(), "局部.m", "int saved;\n");
        let text = "/* 中文😀 */ static int value(void) { return 1; }\nint f(void) { /* 🍎 */ return value(); }\n";
        let index = ClangIndex::new().unwrap();
        index.update_file(&file, &[], &[(&file, text)]).unwrap();
        let decl = span(text, 0, "value");
        let call = span(text, 1, "value");
        for destination in [
            index.definition_at(&file, call.start),
            index.declaration_at(&file, call.start),
        ] {
            let Some(GotoDefinitionResponse::Scalar(loc)) = destination.unwrap() else {
                panic!("expected a location");
            };
            assert_eq!(loc.uri, crate::source::file_uri(&file).unwrap());
            assert_eq!(loc.range.start, decl.start);
        }
        let refs = index.references_at(&file, call.start, false).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].range, call);
        assert_eq!(
            index.references_at(&file, call.start, true).unwrap().len(),
            2
        );
    }
}
