//! Call hierarchy for Objective-C methods and functions.
//!
//! Implements the three LSP methods:
//! - `callHierarchy/prepare` — resolve the symbol at a position
//! - `callHierarchy/incomingCalls` — who calls this method?
//! - `callHierarchy/outgoingCalls` — what does this method call?
//!
//! Uses libclang cursor traversal to find `ObjCMessageExpr` and `CallExpr`
//! nodes in translation units.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use clang_sys::*;
use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, Position, Range,
    SymbolKind, Uri,
};

use crate::crash_guard::with_crash_guard;
use crate::index::ClangIndex;
use crate::source::cx_string;

impl ClangIndex {
    /// Prepare the call hierarchy item at the given position.
    ///
    /// Returns the `CallHierarchyItem` for the method/function under the cursor,
    /// or `None` if the cursor is not on a callable symbol.
    pub fn call_hierarchy_prepare(
        &self,
        path: &Path,
        pos: Position,
    ) -> Result<Option<CallHierarchyItem>> {
        let tu = {
            let units = self.units.lock().unwrap();
            match units.get(path) {
                Some(tu) => tu.raw,
                None => return Ok(None),
            }
        };

        with_crash_guard(|| {
            let path_cstr = path_to_cstr(path);
            let file = unsafe { clang_getFile(tu, path_cstr.as_ptr()) };
            if file.is_null() {
                return Ok(None);
            }
            let pos = crate::source::clang_position(tu, file, pos);
            let location = unsafe { clang_getLocation(tu, file, pos.line + 1, pos.character + 1) };
            let cursor = unsafe { clang_getCursor(tu, location) };
            if unsafe { clang_Cursor_isNull(cursor) } != 0 {
                return Ok(None);
            }

            // Resolve to the declaration.
            let referenced = unsafe { clang_getCursorReferenced(cursor) };
            let target = if unsafe { clang_Cursor_isNull(referenced) } != 0 {
                cursor
            } else {
                referenced
            };

            let kind = unsafe { clang_getCursorKind(target) };
            if !is_callable_kind(kind) {
                return Ok(None);
            }

            Ok(cursor_to_call_item(target))
        })
    }

    /// Find incoming calls (callers) of the given call hierarchy item.
    ///
    /// Traverses all cached translation units looking for message sends /
    /// function calls whose referenced cursor matches `item`.
    pub fn call_hierarchy_incoming(
        &self,
        item: &CallHierarchyItem,
    ) -> Result<Vec<CallHierarchyIncomingCall>> {
        #[cfg(target_os = "macos")]
        crate::runtime::attach()?;
        let resolved = match (&item.data, crate::source::file_path(&item.uri)) {
            (None, Some(path)) => self.call_hierarchy_prepare(&path, item.selection_range.start)?,
            _ => None,
        };
        let target = resolved
            .as_ref()
            .filter(|current| current.name == item.name)
            .unwrap_or(item);
        let units = self.units.lock().unwrap();
        let mut results = CallSites::new();
        let mut ctx = IncomingCtx { target, results: &mut results };
        for unit in units.values() {
            unsafe {
                clang_visitChildren(
                    clang_getTranslationUnitCursor(unit.raw),
                    incoming_visitor,
                    (&mut ctx as *mut IncomingCtx<'_>).cast(),
                );
            }
        }

        Ok(results
            .into_values()
            .map(|(from, from_ranges)| CallHierarchyIncomingCall { from, from_ranges })
            .collect())
    }

    /// Find outgoing calls (callees) from the given call hierarchy item.
    ///
    /// Traverses the body of the method/function identified by `item`,
    /// collecting all message sends and function calls.
    pub fn call_hierarchy_outgoing(
        &self,
        item: &CallHierarchyItem,
    ) -> Result<Vec<CallHierarchyOutgoingCall>> {
        // Find the TU and cursor for the item.
        let item_path = crate::source::file_path(&item.uri);
        let item_path = match item_path {
            Some(p) => p,
            None => return Ok(vec![]),
        };

        let tu = {
            let units = self.units.lock().unwrap();
            match units.get(&item_path) {
                Some(tu) => tu.raw,
                None => return Ok(vec![]),
            }
        };

        with_crash_guard(|| {
            let path_cstr = path_to_cstr(&item_path);
            let file = unsafe { clang_getFile(tu, path_cstr.as_ptr()) };
            if file.is_null() {
                return Ok(vec![]);
            }

            let start = crate::source::clang_position(tu, file, item.selection_range.start);
            let loc = unsafe { clang_getLocation(tu, file, start.line + 1, start.character + 1) };
            let cursor = unsafe { clang_getCursor(tu, loc) };
            if unsafe { clang_Cursor_isNull(cursor) } != 0 {
                return Ok(vec![]);
            }

            let mut callees = CallSites::new();

            unsafe {
                clang_visitChildren(
                    cursor,
                    outgoing_visitor,
                    &mut callees as *mut _ as *mut std::ffi::c_void,
                );
            }

            Ok(callees
                .into_values()
                .map(|(to, from_ranges)| CallHierarchyOutgoingCall { to, from_ranges })
                .collect())
        })
    }
}

// ---------------------------------------------------------------------------
// Visitor context and callbacks
// ---------------------------------------------------------------------------

type CallSites = HashMap<(Uri, Position), (CallHierarchyItem, Vec<Range>)>;

fn record_call(sites: &mut CallSites, item: CallHierarchyItem, range: Range) {
    let key = (item.uri.clone(), item.selection_range.start);
    let (_, ranges) = sites.entry(key).or_insert_with(|| (item, Vec::new()));
    ranges.push(range);
}

struct IncomingCtx<'a> {
    target: &'a CallHierarchyItem,
    results: &'a mut CallSites,
}

fn matches_target(cursor: CXCursor, target: &CallHierarchyItem) -> bool {
    if let Some(usr) = target.data.as_ref().and_then(|data| data.as_str()) {
        return cx_string(unsafe { clang_getCursorUSR(cursor) }) == usr;
    }
    // A client may supply just the item location.
    cursor_to_call_item(cursor).is_some_and(|item| {
        item.uri == target.uri && item.selection_range == target.selection_range
    })
}

extern "C" fn incoming_visitor(
    cursor: CXCursor,
    _parent: CXCursor,
    client_data: CXClientData,
) -> CXChildVisitResult {
    let ctx = unsafe { &mut *client_data.cast::<IncomingCtx<'_>>() };
    let kind = unsafe { clang_getCursorKind(cursor) };

    // Check for message expressions and call expressions.
    if kind == CXCursor_ObjCMessageExpr || kind == CXCursor_CallExpr {
        let referenced = unsafe { clang_getCursorReferenced(cursor) };
        if unsafe { clang_Cursor_isNull(referenced) } == 0 && matches_target(referenced, ctx.target)
        {
            if let Some(caller) = find_enclosing_callable(cursor).and_then(cursor_to_call_item) {
                record_call(ctx.results, caller, cursor_range(cursor));
            }
        }
    }

    CXChildVisit_Recurse
}

extern "C" fn outgoing_visitor(
    cursor: CXCursor,
    _parent: CXCursor,
    client_data: CXClientData,
) -> CXChildVisitResult {
    let callees = unsafe { &mut *client_data.cast::<CallSites>() };

    let kind = unsafe { clang_getCursorKind(cursor) };

    if kind == CXCursor_ObjCMessageExpr || kind == CXCursor_CallExpr {
        let referenced = unsafe { clang_getCursorReferenced(cursor) };
        if unsafe { clang_Cursor_isNull(referenced) } == 0 {
            if let Some(to_item) = cursor_to_call_item(referenced) {
                record_call(callees, to_item, cursor_range(cursor));
            }
        }
    }

    CXChildVisit_Recurse
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn is_callable_kind(kind: CXCursorKind) -> bool {
    matches!(
        kind,
        CXCursor_ObjCInstanceMethodDecl
            | CXCursor_ObjCClassMethodDecl
            | CXCursor_FunctionDecl
            | CXCursor_CXXMethod
    )
}

fn find_enclosing_callable(cursor: CXCursor) -> Option<CXCursor> {
    let mut current = unsafe { clang_getCursorSemanticParent(cursor) };
    loop {
        if unsafe { clang_Cursor_isNull(current) } != 0 {
            return None;
        }
        let kind = unsafe { clang_getCursorKind(current) };
        if is_callable_kind(kind) {
            return Some(current);
        }
        // Stop at translation unit level.
        if kind == CXCursor_TranslationUnit {
            return None;
        }
        current = unsafe { clang_getCursorSemanticParent(current) };
    }
}

fn cursor_range(cursor: CXCursor) -> Range {
    unsafe {
        crate::source::range_location(clang_Cursor_getTranslationUnit(cursor), clang_getCursorExtent(cursor))
            .map(|location| location.range).unwrap_or_default()
    }
}

#[allow(deprecated)]
fn cursor_to_call_item(cursor: CXCursor) -> Option<CallHierarchyItem> {
    let name = cx_string(unsafe { clang_getCursorSpelling(cursor) });
    if name.is_empty() {
        return None;
    }

    let kind = unsafe { clang_getCursorKind(cursor) };
    let symbol_kind = match kind {
        CXCursor_ObjCInstanceMethodDecl | CXCursor_ObjCClassMethodDecl => SymbolKind::METHOD,
        CXCursor_FunctionDecl => SymbolKind::FUNCTION,
        CXCursor_CXXMethod => SymbolKind::METHOD,
        _ => SymbolKind::FUNCTION,
    };

    // Get the location.
    let tu = unsafe { clang_Cursor_getTranslationUnit(cursor) };
    let at = unsafe { clang_getCursorLocation(cursor) };
    let name_range = unsafe { clang_Cursor_getSpellingNameRange(cursor, 0, 0) };
    let name_location = crate::source::range_location(tu, name_range)
        .or_else(|| crate::source::location(tu, at, at))?;
    let uri = name_location.uri;
    let range = cursor_range(cursor);
    let sel_range = name_location.range;

    let usr = cx_string(unsafe { clang_getCursorUSR(cursor) });
    Some(CallHierarchyItem {
        name,
        kind: symbol_kind,
        tags: None,
        detail: None,
        uri,
        range,
        selection_range: sel_range,
        data: (!usr.is_empty()).then(|| usr.into()),
    })
}

fn path_to_cstr(path: &Path) -> std::ffi::CString {
    std::ffi::CString::new(path.to_string_lossy().as_ref()).unwrap_or_default()
}



// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_callable_kind() {
        assert!(is_callable_kind(CXCursor_ObjCInstanceMethodDecl));
        assert!(is_callable_kind(CXCursor_ObjCClassMethodDecl));
        assert!(is_callable_kind(CXCursor_FunctionDecl));
        assert!(!is_callable_kind(CXCursor_ObjCInterfaceDecl));
        assert!(!is_callable_kind(CXCursor_VarDecl));
    }

    #[test]
    fn call_sites_and_callables_use_utf16_ranges_and_distinguish_method_owners() {
        use crate::test_support::{span, write};

        let dir = tempfile::tempdir().unwrap();
        let source = concat!(
            "__attribute__((objc_root_class)) @interface Meter\n",
            "/* 中文😀 */ - (int)read;\n",
            "- (int)total;\n@end\n",
            "@implementation Meter\n",
            "- (int)read { return 1; }\n",
            "/* 中文😀 */ - (int)total {\n",
            "  /* 😀 */ int first = [self read];\n",
            "  return first + [self read];\n}\n@end\n",
            "__attribute__((objc_root_class)) @interface Other\n",
            "- (int)read;\n@end\n",
            "int both(Meter *a, Other *b) { return [a read] + [b read]; }\n",
        );
        let file = write(dir.path(), "中文 Calls.m", source);
        let index = ClangIndex::new().unwrap();
        index.parse_file(&file, &[]).unwrap();

        let total_name = span(source, 6, "total");
        let total = index
            .call_hierarchy_prepare(&file, total_name.start)
            .unwrap()
            .unwrap();
        assert_eq!(total.name, "total");
        assert_eq!(total.kind, SymbolKind::METHOD);
        assert_eq!(total.selection_range, total_name);
        let calls = [
            span(source, 7, "[self read]"),
            span(source, 8, "[self read]"),
        ];
        let outgoing = index.call_hierarchy_outgoing(&total).unwrap();
        assert_eq!(outgoing.len(), 1);
        assert_eq!(outgoing[0].to.selection_range, span(source, 1, "read"));
        assert_eq!(outgoing[0].from_ranges, calls);
        let both_name = span(source, 14, "both");
        let both = index
            .call_hierarchy_prepare(&file, both_name.start)
            .unwrap()
            .unwrap();
        let mut both_calls = index.call_hierarchy_outgoing(&both).unwrap();
        both_calls.sort_by_key(|call| call.to.selection_range.start);
        assert_eq!(both_calls.len(), 2);
        for (call, row, expression) in [
            (&both_calls[0], 1, "[a read]"),
            (&both_calls[1], 12, "[b read]"),
        ] {
            assert_eq!(call.to.selection_range, span(source, row, "read"));
            assert_eq!(call.from_ranges, [span(source, 14, expression)]);
        }

        let mut definition = index
            .call_hierarchy_prepare(&file, span(source, 5, "read").start)
            .unwrap()
            .unwrap();
        definition.data = None;
        for target in [&outgoing[0].to, &definition] {
            let mut incoming = index.call_hierarchy_incoming(target).unwrap();
            incoming.sort_by_key(|call| call.from.selection_range.start);
            assert_eq!(incoming.len(), 2, "{incoming:?}");
            assert_eq!(incoming[0].from.selection_range, total_name);
            assert_eq!(incoming[0].from_ranges, calls);
            assert_eq!(incoming[1].from.selection_range, both_name);
            assert_eq!(incoming[1].from_ranges, [span(source, 14, "[a read]")]);
        }
    }
}
