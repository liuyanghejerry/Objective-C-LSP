//! Choose libclang before starting the server. clang-sys accepts a specific
//! library via LIBCLANG_PATH but has no API to pass a path directly.
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{ensure, Context, Result};

fn developer_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("DEVELOPER_DIR").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        return Ok(if path.extension().is_some_and(|ext| ext == "app") {
            path.join("Contents/Developer")
        } else {
            path
        });
    }

    let output = Command::new("/usr/bin/xcode-select")
        .arg("--print-path")
        .output()
        .context("Could not run xcode-select")?;
    ensure!(
        output.status.success(),
        "Could not determine the active Xcode: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let path =
        String::from_utf8(output.stdout).context("xcode-select returned a non-UTF-8 path")?;
    Ok(PathBuf::from(path.trim_end_matches(['\r', '\n'])))
}

fn libclang_in(developer_dir: &Path) -> Result<PathBuf> {
    ensure!(
        developer_dir.is_absolute(),
        "The Xcode developer directory must be absolute: {}",
        developer_dir.display()
    );
    let xcode = developer_dir.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/libclang.dylib");
    if xcode.is_file() {
        return Ok(xcode);
    }
    // A selected standalone Command Line Tools installation uses this layout.
    let clt = developer_dir.join("usr/lib/libclang.dylib");
    if clt.is_file() {
        return Ok(clt);
    }
    anyhow::bail!(
        "No libclang found in {}. Select a full Xcode with xcode-select or set DEVELOPER_DIR.",
        developer_dir.display()
    )
}

pub fn prepare_libclang() -> Result<()> {
    // Respect explicit overrides. On the second entry, this also prevents
    // another exec. Setting the child's environment avoids mutating the
    // process-wide environment or relying on SIP-sensitive DYLD_* variables.
    if std::env::var_os("LIBCLANG_PATH").is_some_and(|value| !value.is_empty()) {
        return Ok(());
    }

    let library = libclang_in(&developer_dir()?)?;
    let executable = std::env::current_exe().context("Could not locate objc-lsp")?;
    let error = Command::new(executable)
        .env("LIBCLANG_PATH", library)
        .args(std::env::args_os().skip(1))
        .exec();
    Err(error).context("Could not restart objc-lsp with the selected Xcode")
}
