//! Runtime libclang binding for macOS. clang-sys stores its binding in TLS,
//! so each calling thread attaches to the same process-wide library.
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use anyhow::{anyhow, Result};
use clang_sys::SharedLibrary;

static LIBCLANG: OnceLock<Result<Arc<SharedLibrary>, String>> = OnceLock::new();

pub(crate) fn attach() -> Result<()> {
    let library = LIBCLANG
        .get_or_init(|| {
            let library = clang_sys::load_manually()?;
            if library.functions.clang_createIndex.is_none() {
                return Err(format!(
                    "{} is not a usable libclang",
                    library.path().display()
                ));
            }
            Ok(Arc::new(library))
        })
        .as_ref()
        .map_err(|error| anyhow!("Unable to load libclang: {error}"))?;

    if !clang_sys::get_library().is_some_and(|current| Arc::ptr_eq(&current, library)) {
        clang_sys::set_library(Some(Arc::clone(library)));
    }
    Ok(())
}

/// Load libclang and return the actual path used by the process.
pub fn loaded_libclang() -> Result<PathBuf> {
    attach()?;
    let library = clang_sys::get_library().expect("libclang was just attached");
    Ok(library.path().to_path_buf())
}

#[cfg(test)]
mod tests {
    #[test]
    fn index_can_be_dropped_from_another_thread() {
        let index = crate::ClangIndex::new().unwrap();
        std::thread::spawn(move || {
            assert!(!clang_sys::is_loaded());
            drop(index);
            assert!(clang_sys::is_loaded());
        })
        .join()
        .unwrap();
    }
}
