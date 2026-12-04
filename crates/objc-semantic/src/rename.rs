//! Rename written identifiers and individual Objective-C selector pieces.
//! A cursor belongs to one translation unit. Its USR identifies the same
//! declaration when walking independently parsed headers and implementations.
use std::collections::{BTreeMap, HashMap};
use std::ffi::CString;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use clang_sys::*;
use lsp_types::{Location, Position, PrepareRenameResponse, Range, TextEdit, Uri, WorkspaceEdit};

use crate::crash_guard::with_crash_guard;
use crate::index::ClangIndex;
use crate::source::{clang_position, cx_string, file_uri, written_name};

fn referenced(cursor: CXCursor) -> CXCursor {
    let decl = unsafe { clang_getCursorReferenced(cursor) };
    if unsafe { clang_Cursor_isNull(decl) } == 0 {
        decl
    } else {
        cursor
    }
}

fn selector_parts(name: &str) -> Vec<&str> {
    match name.strip_suffix(':') {
        Some(parts) => parts.split(':').collect(),
        None => vec![name],
    }
}

fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || unicode_ident::is_xid_start(c))
        && chars.all(unicode_ident::is_xid_continue)
}

struct Target {
    cursor: CXCursor,
    name: String,
    selection: Range,
}

fn target_at(tu: CXTranslationUnit, path: &Path, pos: Position) -> Option<Target> {
    let filename = CString::new(path.to_str()?).ok()?;
    let file = unsafe { clang_getFile(tu, filename.as_ptr()) };
    if file.is_null() {
        return None;
    }
    let byte = clang_position(tu, file, pos);
    let at = unsafe { clang_getLocation(tu, file, byte.line + 1, byte.character + 1) };
    let cursor = unsafe { clang_getCursor(tu, at) };
    let decl = referenced(cursor);
    if !matches!(
        decl.kind,
        CXCursor_ObjCPropertyDecl
            | CXCursor_ObjCInstanceMethodDecl
            | CXCursor_ObjCClassMethodDecl
            | CXCursor_ObjCIvarDecl
            | CXCursor_VarDecl
            | CXCursor_ParmDecl
            | CXCursor_FunctionDecl
            | CXCursor_FieldDecl
            | CXCursor_TypedefDecl
    ) {
        return None;
    }
    let name = cx_string(unsafe { clang_getCursorSpelling(decl) });
    let uri = file_uri(path)?;
    for (i, part) in selector_parts(&name).iter().enumerate() {
        if let Some(Location { uri: found, range }) = written_name(tu, cursor, i, part) {
            if found == uri
                && range.start <= pos
                && (pos < range.end || (range.start == range.end && pos == range.start))
            {
                return Some(Target {
                    cursor: decl,
                    name,
                    selection: range,
                });
            }
        }
    }
    None
}

struct Replacement {
    old: Vec<String>,
    new: Vec<String>,
}

impl Replacement {
    fn new(old: &str, new: &str) -> Result<Self> {
        let old_parts = selector_parts(old);
        let new_parts = selector_parts(new);
        ensure!(
            old.ends_with(':') == new.ends_with(':') && old_parts.len() == new_parts.len(),
            "A method rename must preserve the number of selector arguments"
        );
        ensure!(
            new_parts
                .iter()
                .all(|s| is_identifier(s) || (s.is_empty() && new.ends_with(':'))),
            "Expected an identifier or a full Objective-C selector"
        );
        Ok(Self {
            old: old_parts.into_iter().map(str::to_owned).collect(),
            new: new_parts.into_iter().map(str::to_owned).collect(),
        })
    }
}

fn setter(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("set{}{}:", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

type Changes = BTreeMap<Uri, BTreeMap<(Position, Position), String>>;

struct BackingIvar {
    property: String,
    usr: String,
    synthesized: bool,
    changes: Changes,
}

struct Rename {
    names: HashMap<String, Replacement>,
    ivar: Option<BackingIvar>,
    changes: Changes,
}

fn replacements(target: &Target, new_name: &str) -> Result<Rename> {
    let mut names = HashMap::new();
    let mut backing = None;
    let property = cx_string(unsafe { clang_getCursorUSR(target.cursor) });
    ensure!(
        !property.is_empty(),
        "Clang could not identify the rename target"
    );
    names.insert(property.clone(), Replacement::new(&target.name, new_name)?);
    if target.cursor.kind == CXCursor_ObjCPropertyDecl {
        // Explicit custom accessors keep their independent spellings.
        let owner = unsafe { clang_getCursorSemanticParent(target.cursor) };
        let parent = unsafe { clang_getCursorUSR(owner) };
        let getter = cx_string(unsafe { clang_Cursor_getObjCPropertyGetterName(target.cursor) });
        let old_setter =
            cx_string(unsafe { clang_Cursor_getObjCPropertySetterName(target.cursor) });
        let attrs = unsafe { clang_Cursor_getObjCPropertyAttributes(target.cursor, 0) };
        let instance = (attrs & CXObjCPropertyAttr_class == 0) as u32;
        for (old, new) in [
            (getter.clone(), new_name.to_owned()),
            (old_setter.clone(), setter(new_name)),
        ] {
            if old == target.name
                || (attrs & CXObjCPropertyAttr_readonly == 0 && old == setter(&target.name))
            {
                let name = CString::new(old.as_bytes())?;
                let usr = cx_string(unsafe {
                    clang_constructUSR_ObjCMethod(name.as_ptr(), instance, parent)
                });
                names.insert(usr, Replacement::new(&old, &new)?);
            }
        }
        let ivar = format!("_{}", target.name);
        let ivar_name = CString::new(ivar.as_bytes())?;
        let usr = cx_string(unsafe { clang_constructUSR_ObjCIvar(ivar_name.as_ptr(), parent) });
        names.insert(
            usr.clone(),
            Replacement::new(&ivar, &format!("_{new_name}"))?,
        );
        backing = Some(BackingIvar {
            property,
            usr,
            synthesized: false,
            changes: Changes::new(),
        });
        unsafe { clang_disposeString(parent) };
    }
    Ok(Rename {
        names,
        ivar: backing,
        changes: Changes::new(),
    })
}

struct Search<'a> {
    tu: CXTranslationUnit,
    rename: &'a mut Rename,
}

extern "C" fn visit(cursor: CXCursor, parent: CXCursor, data: CXClientData) -> CXChildVisitResult {
    let ctx = unsafe { &mut *data.cast::<Search<'_>>() };
    if unsafe { clang_Location_isFromMainFile(clang_getCursorLocation(cursor)) } == 0 {
        return CXChildVisit_Continue;
    }
    let decl = referenced(cursor);
    let usr = cx_string(unsafe { clang_getCursorUSR(decl) });
    if let Some(replacement) = ctx.rename.names.get(&usr) {
        let changes = match ctx.rename.ivar.as_mut().filter(|ivar| ivar.usr == usr) {
            Some(ivar) => {
                // Both explicit and implicit synthesis contain a reference to the actual ivar.
                if parent.kind == CXCursor_ObjCSynthesizeDecl
                    && cx_string(unsafe { clang_getCursorUSR(parent) }) == ivar.property
                {
                    ivar.synthesized = true;
                }
                &mut ivar.changes
            }
            None => &mut ctx.rename.changes,
        };
        let pieces: Option<Vec<_>> = replacement
            .old
            .iter()
            .enumerate()
            .map(|(i, part)| written_name(ctx.tu, cursor, i, part))
            .collect();
        if let Some(pieces) = pieces {
            for ((loc, old), new) in pieces
                .into_iter()
                .zip(&replacement.old)
                .zip(&replacement.new)
            {
                if old != new {
                    changes
                        .entry(loc.uri)
                        .or_default()
                        .insert((loc.range.start, loc.range.end), new.clone());
                }
            }
        }
    }
    CXChildVisit_Recurse
}

fn collect(tu: CXTranslationUnit, rename: &mut Rename) -> Result<()> {
    with_crash_guard(|| {
        let mut ctx = Search { tu, rename };
        unsafe {
            clang_visitChildren(
                clang_getTranslationUnitCursor(tu),
                visit,
                (&mut ctx as *mut Search<'_>).cast(),
            )
        };
        Ok(())
    })
}

impl ClangIndex {
    pub fn prepare_rename_at(
        &self,
        path: &Path,
        pos: Position,
    ) -> Result<Option<PrepareRenameResponse>> {
        let units = self.units.lock().unwrap();
        let Some(unit) = units.get(path) else {
            return Ok(None);
        };
        with_crash_guard(|| {
            Ok(target_at(unit.raw, path, pos).map(|target| {
                PrepareRenameResponse::RangeWithPlaceholder {
                    range: target.selection,
                    placeholder: target.name,
                }
            }))
        })
    }

    pub fn rename_at(
        &self,
        path: &Path,
        pos: Position,
        new_name: &str,
    ) -> Result<Option<WorkspaceEdit>> {
        self.rename_files(
            path,
            pos,
            new_name,
            true,
            std::iter::empty(),
            |_| Vec::new(),
            &[],
        )
    }

    pub fn rename_across_all_files(
        &self,
        path: &Path,
        pos: Position,
        new_name: &str,
    ) -> Result<Option<WorkspaceEdit>> {
        self.rename_files(
            path,
            pos,
            new_name,
            false,
            std::iter::empty(),
            |_| Vec::new(),
            &[],
        )
    }

    pub fn rename_in_project(
        &self,
        path: &Path,
        pos: Position,
        new_name: &str,
        candidates: impl Iterator<Item = PathBuf>,
        flags_for: impl Fn(&Path) -> Vec<String>,
        buffers: &[(&Path, &str)],
    ) -> Result<Option<WorkspaceEdit>> {
        self.rename_files(path, pos, new_name, false, candidates, flags_for, buffers)
    }

    fn rename_files(
        &self,
        path: &Path,
        pos: Position,
        new_name: &str,
        single_file: bool,
        candidates: impl Iterator<Item = PathBuf>,
        flags_for: impl Fn(&Path) -> Vec<String>,
        buffers: &[(&Path, &str)],
    ) -> Result<Option<WorkspaceEdit>> {
        let units = self.units.lock().unwrap();
        let Some(unit) = units.get(path) else {
            return Ok(None);
        };
        let Some(mut rename) = with_crash_guard(|| {
            target_at(unit.raw, path, pos)
                .map(|target| replacements(&target, new_name))
                .transpose()
        })?
        else {
            return Ok(None);
        };
        for (file, unit) in units.iter() {
            if !single_file || file == path {
                collect(unit.raw, &mut rename)?;
            }
        }
        // Keep only one additional translation unit alive while visiting closed files.
        let mut candidates = candidates
            .filter(|file| !units.contains_key(file))
            .peekable();
        if candidates.peek().is_some() {
            let scratch = ClangIndex::new()?;
            for file in candidates {
                let bytes =
                    std::fs::read(&file).with_context(|| format!("reading {}", file.display()))?;
                let text = String::from_utf8_lossy(&bytes);
                if !rename.names.values().any(|r| {
                    r.old
                        .iter()
                        .any(|part| !part.is_empty() && text.contains(part))
                }) {
                    continue;
                }
                scratch.update_file(&file, &flags_for(&file), buffers)?;
                collect(scratch.units.lock().unwrap()[&file].raw, &mut rename)?;
                scratch.dispose_file(&file);
            }
        }
        let mut changes = rename.changes;
        if let Some(ivar) = rename.ivar.filter(|i| i.synthesized) {
            for (file, edits) in ivar.changes {
                changes.entry(file).or_default().extend(edits);
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        let edits = changes
            .into_iter()
            .map(|(uri, pieces)| {
                (
                    uri,
                    pieces
                        .into_iter()
                        .map(|((start, end), new_text)| TextEdit {
                            range: Range::new(start, end),
                            new_text,
                        })
                        .collect(),
                )
            })
            .collect();
        Ok(Some(WorkspaceEdit {
            changes: Some(edits),
            ..Default::default()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{span, write};

    #[test]
    fn renames_only_the_changed_selector_piece_and_rejects_invalid_names() {
        let dir = tempfile::tempdir().unwrap();
        let source = concat!(
            "__attribute__((objc_root_class)) @interface Meter\n",
            "- (void)move:(int)x to:(int)y;\n@end\n",
            "void send(Meter *m) { /* 中文😀 */ [m move:1 to:2]; }\n",
        );
        let file = write(dir.path(), "Meter.m", source);
        let index = ClangIndex::new().unwrap();
        index.parse_file(&file, &[]).unwrap();
        let selection = span(source, 3, "to");
        assert_eq!(
            index.prepare_rename_at(&file, selection.start).unwrap(),
            Some(PrepareRenameResponse::RangeWithPlaceholder {
                range: selection,
                placeholder: "move:to:".into(),
            })
        );
        for name in ["move:to", "move:", "move:1bad:", "move:two words:"] {
            assert!(
                index.rename_at(&file, selection.start, name).is_err(),
                "{name}"
            );
        }
        assert!(index
            .rename_at(&file, selection.start, "move:to:")
            .unwrap()
            .is_none());
        let edits = index
            .rename_at(&file, selection.start, "move:目标:")
            .unwrap()
            .unwrap()
            .changes
            .unwrap();
        assert_eq!(
            edits[&file_uri(&file).unwrap()],
            [
                TextEdit::new(span(source, 1, "to"), "目标".into()),
                TextEdit::new(selection, "目标".into()),
            ]
        );
    }

    #[test]
    fn readonly_property_rename_preserves_custom_accessors_in_closed_files() {
        let dir = tempfile::tempdir().unwrap();
        let header_text = concat!(
            "__attribute__((objc_root_class)) @interface Meter { int _value; }\n",
            "@property (readonly, getter=readValue) int value;\n",
            "- (void)setValue:(int)n;\n@end\n",
        );
        let source = "#import \"Meter.h\"\nint f(Meter *m) { [m setValue:1]; return [m readValue] + m.value; }\n";
        let header = write(dir.path(), "Meter.h", header_text);
        let consumer = write(dir.path(), "Consumer.m", source);
        let unrelated = write(dir.path(), "Other.m", "int other;\n");
        let index = ClangIndex::new().unwrap();
        index
            .parse_file(&header, &["-x".into(), "objective-c-header".into()])
            .unwrap();
        let position = span(header_text, 1, "value").start;
        let edits = index
            .rename_in_project(
                &header,
                position,
                "width",
                [consumer.clone(), unrelated].into_iter(),
                |candidate| {
                    assert_eq!(candidate, consumer);
                    Vec::new()
                },
                &[],
            )
            .unwrap()
            .unwrap()
            .changes
            .unwrap();
        assert_eq!(edits.len(), 2);
        for (file, range) in [
            (&header, span(header_text, 1, "value")),
            (&consumer, span(source, 1, "value")),
        ] {
            assert_eq!(
                edits[&file_uri(file).unwrap()],
                [TextEdit::new(range, "width".into())]
            );
        }
    }
}
