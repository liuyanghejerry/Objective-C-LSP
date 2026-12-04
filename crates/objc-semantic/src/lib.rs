//! Semantic analysis layer backed by libclang.
//!
//! Provides full Objective-C type-aware intelligence:
//! - Completions
//! - Hover (types, doc comments)
//! - Diagnostics
//! - Go-to-definition / declaration
//! - Find references
//! - Rename (selectors, properties)

pub mod completion;
pub mod crash_guard;
pub mod diagnostics;
pub mod goto_def;
pub mod hover;
pub mod index;
pub mod source;
pub mod references;
#[cfg(target_os = "macos")]
mod runtime;
pub mod implementation;
pub mod protocol_stubs;
pub mod rename;
pub mod formatting;
pub mod call_hierarchy;
pub mod type_hierarchy;

pub use index::ClangIndex;

#[cfg(target_os = "macos")]
pub use runtime::loaded_libclang;

#[cfg(test)]
mod test_support {
    use lsp_types::{Position, Range};
    use std::path::{Path, PathBuf};

    pub fn write(root: &Path, name: &str, text: &str) -> PathBuf {
        let path = root.canonicalize().unwrap().join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    /// Expected protocol range, measured independently of the server's conversion code.
    pub fn span(source: &str, row: u32, text: &str) -> Range {
        let line = source.lines().nth(row as usize).unwrap();
        let (prefix, _) = line.split_once(text).expect("text on fixture line");
        let start = prefix.encode_utf16().count() as u32;
        let end = start + text.encode_utf16().count() as u32;
        Range::new(Position::new(row, start), Position::new(row, end))
    }
}
