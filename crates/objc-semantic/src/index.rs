//! libclang index and translation units for a single LSP session.
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use clang_sys::*;

use crate::crash_guard::with_crash_guard;
use crate::source::cx_string;

pub(crate) struct TranslationUnit {
    pub raw: CXTranslationUnit,
    args: Vec<String>,
    includes: HashSet<PathBuf>,
}

pub struct ClangIndex {
    pub(crate) cx: CXIndex,
    pub(crate) units: Mutex<HashMap<PathBuf, TranslationUnit>>,
}

// Ownership can move between threads. Queries and reparses must not run concurrently.
unsafe impl Send for ClangIndex {}

pub(crate) fn with_unsaved<T>(
    buffers: &[(&Path, &str)],
    f: impl FnOnce(*mut CXUnsavedFile, u32) -> Result<T>,
) -> Result<T> {
    let names: Vec<_> = buffers
        .iter()
        .map(|(p, _)| CString::new(p.to_string_lossy().as_bytes()))
        .collect::<Result<_, _>>()?;
    let mut files: Vec<_> = names
        .iter()
        .zip(buffers)
        .map(|(name, (_, text))| CXUnsavedFile {
            Filename: name.as_ptr(),
            Contents: text.as_ptr().cast(),
            Length: text.len() as _,
        })
        .collect();
    f(files.as_mut_ptr(), files.len() as u32)
}

extern "C" fn record_include(
    file: CXFile,
    _: *mut CXSourceLocation,
    depth: u32,
    data: CXClientData,
) {
    if depth != 0 {
        // The include spelling can be a symlink, e.g. a CocoaPods public header.
        let physical = cx_string(unsafe { clang_File_tryGetRealPathName(file) });
        let path = if physical.is_empty() {
            let path = PathBuf::from(cx_string(unsafe { clang_getFileName(file) }));
            path.canonicalize().unwrap_or(path)
        } else {
            PathBuf::from(physical)
        };
        let includes = unsafe { &mut *data.cast::<HashSet<PathBuf>>() };
        includes.insert(path);
    }
}

impl ClangIndex {
    pub fn new() -> Result<Self> {
        #[cfg(target_os = "macos")]
        crate::runtime::attach()?;
        let cx = unsafe { clang_createIndex(1, 0) };
        if cx.is_null() {
            bail!("clang_createIndex returned null");
        }
        Ok(Self {
            cx,
            units: Mutex::new(HashMap::new()),
        })
    }

    pub fn dependents(&self, path: &Path) -> Vec<PathBuf> {
        let real_path = path.canonicalize();
        let path = real_path.as_deref().unwrap_or(path);
        self.units
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, unit)| unit.includes.contains(path))
            .map(|(file, _)| file.clone())
            .collect()
    }

    pub fn parse_file(&self, path: &Path, args: &[String]) -> Result<()> {
        self.update_file(path, args, &[])
    }

    pub fn update_file(
        &self,
        path: &Path,
        args: &[String],
        buffers: &[(&Path, &str)],
    ) -> Result<()> {
        let mut units = self.units.lock().unwrap();
        with_unsaved(buffers, |files, count| {
            with_crash_guard(|| {
                if let Some(unit) = units.get_mut(path) {
                    if unit.args == args
                        && unsafe {
                            clang_reparseTranslationUnit(
                                unit.raw,
                                count,
                                files,
                                clang_defaultReparseOptions(unit.raw),
                            )
                        } == 0
                    {
                        unit.includes.clear();
                        unsafe {
                            clang_getInclusions(
                                unit.raw,
                                record_include,
                                (&mut unit.includes as *mut HashSet<PathBuf>).cast(),
                            )
                        };
                        return Ok(());
                    }
                    // Failed reparses invalidate the TU. Never serve a previous snapshot.
                    let old = units.remove(path).unwrap();
                    unsafe { clang_disposeTranslationUnit(old.raw) };
                }
                let name = CString::new(path.to_string_lossy().as_bytes())?;
                let argv: Vec<_> = args
                    .iter()
                    .map(|a| CString::new(a.as_bytes()))
                    .collect::<Result<_, _>>()?;
                let ptrs: Vec<_> = argv.iter().map(|arg| arg.as_ptr()).collect();
                let raw = unsafe {
                    clang_parseTranslationUnit(
                        self.cx,
                        name.as_ptr(),
                        ptrs.as_ptr(),
                        ptrs.len() as i32,
                        files,
                        count,
                        CXTranslationUnit_DetailedPreprocessingRecord
                            | CXTranslationUnit_PrecompiledPreamble,
                    )
                };
                if raw.is_null() {
                    bail!("clang_parseTranslationUnit failed");
                }
                let mut includes = HashSet::new();
                unsafe {
                    clang_getInclusions(
                        raw,
                        record_include,
                        (&mut includes as *mut HashSet<PathBuf>).cast(),
                    )
                };
                units.insert(
                    path.to_owned(),
                    TranslationUnit {
                        raw,
                        args: args.to_vec(),
                        includes,
                    },
                );
                Ok(())
            })
        })
        .with_context(|| format!("parsing {}", path.display()))
    }

    pub fn dispose_file(&self, path: &Path) {
        #[cfg(target_os = "macos")]
        crate::runtime::attach().expect("libclang was loaded when the index was created");
        if let Some(unit) = self.units.lock().unwrap().remove(path) {
            unsafe { clang_disposeTranslationUnit(unit.raw) };
        }
    }
}

impl Drop for ClangIndex {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        crate::runtime::attach().expect("libclang was loaded when the index was created");
        for unit in self.units.get_mut().unwrap().values() {
            unsafe { clang_disposeTranslationUnit(unit.raw) };
        }
        unsafe { clang_disposeIndex(self.cx) };
    }
}

impl Default for ClangIndex {
    fn default() -> Self {
        Self::new().expect("libclang must be available")
    }
}
