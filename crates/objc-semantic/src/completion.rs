//! Code completion via libclang.

use std::ffi::{CStr, CString};
use std::path::Path;

use anyhow::Result;
use clang_sys::*;
use lsp_types::{CompletionItem, CompletionItemKind, Documentation, InsertTextFormat, Position};

use crate::crash_guard::with_crash_guard;
use crate::index::ClangIndex;
impl ClangIndex {
    /// Request completions at `pos` in `file`.
    ///
    /// `unsaved_content` is the current (possibly unsaved) buffer content
    /// so clang doesn't need to re-read from disk.
    pub fn completions_at(
        &self,
        path: &Path,
        pos: Position,
        unsaved_content: Option<&str>,
    ) -> Result<Vec<CompletionItem>> {
        let buffers: Vec<_> = unsaved_content
            .into_iter()
            .map(|text| (path, text))
            .collect();
        self.complete_with_buffers(path, pos, &buffers)
    }

    pub fn complete_with_buffers(
        &self,
        path: &Path,
        pos: Position,
        buffers: &[(&Path, &str)],
    ) -> Result<Vec<CompletionItem>> {
        let path_cstr = CString::new(path.to_string_lossy().as_bytes())?;
        let units = self.units.lock().unwrap();
        let Some(unit) = units.get(path) else {
            return Ok(Vec::new());
        };
        let tu = unit.raw;
        crate::index::with_unsaved(buffers, |unsaved_ptr, unsaved_len| {
            with_crash_guard(|| {
                // Code completion can receive a newer snapshot than the cached translation unit.
                let pos = if let Some((_, source)) = buffers.iter().find(|(file, _)| *file == path)
                {
                    let line = source.lines().nth(pos.line as usize).unwrap_or_default();
                    let byte = objc_syntax::text::byte_column(line.as_bytes(), pos.character);
                    Position::new(pos.line, byte as u32)
                } else {
                    let file = unsafe { clang_getFile(tu, path_cstr.as_ptr()) };
                    crate::source::clang_position(tu, file, pos)
                };
                let results = unsafe {
                    clang_codeCompleteAt(
                        tu,
                        path_cstr.as_ptr(),
                        pos.line + 1,
                        pos.character + 1,
                        unsaved_ptr,
                        unsaved_len,
                        CXCodeComplete_IncludeCodePatterns | CXCodeComplete_IncludeBriefComments,
                    )
                };

                if results.is_null() {
                    return Ok(Vec::new());
                }

                let num = unsafe { (*results).NumResults };
                let mut items = Vec::with_capacity(num as usize);

                for i in 0..num {
                    let result = unsafe { &(*(*results).Results.add(i as usize)) };
                    if let Some(item) = cx_completion_to_lsp(result) {
                        items.push(item);
                    }
                }

                unsafe { clang_disposeCodeCompleteResults(results) };
                Ok(items)
            })
        })
    }
}

fn cx_completion_to_lsp(result: &CXCompletionResult) -> Option<CompletionItem> {
    let string = result.CompletionString;
    if string.is_null() {
        return None;
    }

    let kind = cx_cursor_kind_to_completion_kind(result.CursorKind);

    // Build label from typed-text chunk.
    let num_chunks = unsafe { clang_getNumCompletionChunks(string) };
    let mut label = String::new();
    // snippet holds the insertText in VSCode snippet format.
    let mut snippet = String::new();
    let mut snippet_count: u32 = 0;
    let mut detail = String::new();
    for i in 0..num_chunks {
        let chunk_kind = unsafe { clang_getCompletionChunkKind(string, i) };
        let chunk_text_cx = unsafe { clang_getCompletionChunkText(string, i) };
        let chunk_text = cx_str_to_owned(chunk_text_cx);

        match chunk_kind {
            CXCompletionChunk_TypedText => {
                label.push_str(&chunk_text);
                snippet.push_str(&chunk_text);
            }
            CXCompletionChunk_ResultType => {
                detail = chunk_text;
            }
            CXCompletionChunk_Placeholder => {
                // Convert clang placeholder `<#type#>` → VSCode snippet `${N:type}`.
                let inner = chunk_text
                    .trim_start_matches("<#")
                    .trim_end_matches("#>")
                    .trim();
                snippet_count += 1;
                snippet.push_str(&format!("${{{}:{inner}}}", snippet_count));
                label.push_str(&chunk_text);
            }
            CXCompletionChunk_Text | CXCompletionChunk_Informative => {
                label.push_str(&chunk_text);
                snippet.push_str(&chunk_text);
            }
            CXCompletionChunk_CurrentParameter => {
                label.push_str(&chunk_text);
            }
            _ => {}
        }
    }

    if label.is_empty() {
        return None;
    }

    // Brief comment as documentation.
    let comment_cx = unsafe { clang_getCompletionBriefComment(string) };
    let doc = cx_str_to_owned(comment_cx);
    let documentation = if doc.is_empty() {
        None
    } else {
        Some(Documentation::String(doc))
    };

    Some(CompletionItem {
        label,
        kind: Some(kind),
        detail: if detail.is_empty() { None } else { Some(detail) },
        documentation,
        insert_text: Some(snippet),
        insert_text_format: Some(InsertTextFormat::SNIPPET),
        ..Default::default()
    })
}

fn cx_cursor_kind_to_completion_kind(kind: CXCursorKind) -> CompletionItemKind {
    match kind {
        CXCursor_ObjCInstanceMethodDecl | CXCursor_ObjCClassMethodDecl => {
            CompletionItemKind::METHOD
        }
        CXCursor_ObjCPropertyDecl => CompletionItemKind::PROPERTY,
        CXCursor_ObjCInterfaceDecl | CXCursor_ObjCImplementationDecl => CompletionItemKind::CLASS,
        CXCursor_ObjCProtocolDecl => CompletionItemKind::INTERFACE,
        CXCursor_FunctionDecl => CompletionItemKind::FUNCTION,
        CXCursor_VarDecl | CXCursor_ObjCIvarDecl => CompletionItemKind::VARIABLE,
        CXCursor_MacroDefinition => CompletionItemKind::CONSTANT,
        CXCursor_TypedefDecl | CXCursor_StructDecl | CXCursor_EnumDecl => {
            CompletionItemKind::STRUCT
        }
        _ => CompletionItemKind::TEXT,
    }
}

fn cx_str_to_owned(s: CXString) -> String {
    let ptr = unsafe { clang_getCString(s) };
    let result = if ptr.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
    };
    unsafe { clang_disposeString(s) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{span, write};

    #[test]
    fn member_completion_uses_unsaved_header_and_utf16_position_in_the_supplied_source() {
        let dir = tempfile::tempdir().unwrap();
        let saved_header = "typedef struct { int savedOnly; } Value;\n";
        let live_header = "typedef struct { double liveOnly; } Value;\n";
        let header = write(dir.path(), "Value.h", saved_header);
        let saved = "#include \"Value.h\"\nvoid f(Value v) { v.; }\n";
        let live = "#include \"Value.h\"\nvoid f(Value v) { /* 中文😀 */ v.; }\n";
        let file = write(dir.path(), "Example.m", saved);
        let index = ClangIndex::new().unwrap();
        index.parse_file(&file, &[]).unwrap();

        let saved_items = index
            .completions_at(&file, span(saved, 1, "v.").end, None)
            .unwrap();
        assert!(saved_items.iter().any(|item| item.label == "savedOnly"));
        let items = index
            .complete_with_buffers(
                &file,
                span(live, 1, "v.").end,
                &[(&file, live), (&header, live_header)],
            )
            .unwrap();
        let field = items
            .iter()
            .find(|item| item.label == "liveOnly")
            .expect("unsaved member completion");
        assert_eq!(field.detail.as_deref(), Some("double"));
        assert_eq!(field.insert_text.as_deref(), Some("liveOnly"));
        assert!(!items.iter().any(|item| item.label == "savedOnly"));
    }

    #[test]
    fn completion_before_parse_returns_no_items() {
        let index = ClangIndex::new().unwrap();
        assert!(index
            .completions_at(Path::new("Unopened.m"), Position::new(0, 0), None)
            .unwrap()
            .is_empty());
    }
}
