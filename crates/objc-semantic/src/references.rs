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
