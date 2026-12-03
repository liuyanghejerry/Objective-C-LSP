//! Per-file parser arguments from a Clang JSON compilation database.

use crate::{CompileFlags, FlagResolver};
use anyhow::Result;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
struct Entry {
    directory: PathBuf,
    file: PathBuf,
    #[serde(default)]
    arguments: Vec<String>,
    command: Option<String>,
}

pub struct CompileCommandsDb {
    files: BTreeMap<PathBuf, CompileFlags>,
}

pub(crate) fn file_key(path: &Path) -> PathBuf {
    path.canonicalize()
        .ok()
        .or_else(|| {
            // The editor may have opened a new file under an existing directory.
            Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
        })
        .unwrap_or_else(|| path.to_owned())
}

impl CompileCommandsDb {
    pub fn load(path: &Path) -> Result<Self> {
        let entries: Vec<Entry> = serde_json::from_slice(&std::fs::read(path)?)?;
        let base = path.parent().unwrap_or(Path::new("."));
        let mut files = BTreeMap::new();
        for entry in entries {
            let directory = file_key(&base.join(entry.directory));
            let file = file_key(&directory.join(entry.file));
            let argv = if entry.arguments.is_empty() {
                let Some(argv) = entry.command.as_deref().and_then(shlex::split) else {
                    continue;
                };
                argv
            } else {
                entry.arguments
            };
            let args = parser_arguments(&argv, &directory, &file);
            files.entry(file).or_insert(CompileFlags {
                args,
                working_dir: directory,
            });
        }
        Ok(Self { files })
    }

    pub fn find_and_load(start: &Path) -> Option<Self> {
        let start = if start.is_file() {
            start.parent()?
        } else {
            start
        };
        for dir in start.ancestors() {
            for name in ["compile_commands.json", "build/compile_commands.json"] {
                let path = dir.join(name);
                if path.is_file() {
                    match Self::load(&path) {
                        Ok(db) => return Some(db),
                        Err(error) => tracing::warn!("Cannot load {}: {error}", path.display()),
                    }
                }
            }
        }
        None
    }
}

impl FlagResolver for CompileCommandsDb {
    fn flags_for(&self, file: &Path) -> Option<CompileFlags> {
        self.files.get(&file_key(file)).cloned()
    }
}

fn parser_arguments(argv: &[String], directory: &Path, file: &Path) -> Vec<String> {
    let mut args = argv.iter();
    // Compilation databases produced through a compiler cache include both executables.
    if let Some(driver) = args.next() {
        if matches!(
            Path::new(driver).file_name().and_then(|n| n.to_str()),
            Some("ccache" | "sccache" | "distcc")
        ) {
            args.next();
        }
    }
    let mut flags = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "-S" | "-E" | "-M" | "-MM" | "-MD" | "-MMD" | "-MP" | "--" => {}
            "-o"
            | "--output"
            | "-MF"
            | "-MT"
            | "-MQ"
            | "-MJ"
            | "--serialize-diagnostics"
            | "-serialize-diagnostics" => {
                args.next();
            }
            // Keep option operands together, even when they happen to match the source path.
            "-include" | "-imacros" | "-include-pch" | "-Xclang" | "-Xpreprocessor" | "-I"
            | "-F" | "-isystem" | "-iquote" | "-iframework" | "-isysroot" | "-target" | "-arch"
            | "-D" | "-U" | "-x" => {
                flags.push(arg.clone());
                flags.extend(args.next().cloned());
            }
            _ if ["-MF", "-MT", "-MQ", "-MJ", "--output="]
                .iter()
                .any(|prefix| arg.starts_with(prefix)) => {}
            _ if arg.starts_with("-o")
                && ![
                    "-objc", "-ObjC", "-object", "-openmp", "-offload", "-opt", "-order", "-omit",
                ]
                .iter()
                .any(|p| arg.starts_with(p)) => {}
            _ if !arg.starts_with('-') && file_key(&directory.join(arg)) == file => {}
            _ => flags.push(arg.clone()),
        }
    }
    flags
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_parser_options_and_their_operands() {
        let root = Path::new("/project");
        let argv = shlex::split(
            r#"ccache clang -x objective-c -include Foo.m -I'Public Headers' -D'FOO=two words' -objcmt-migrate-literals -c Foo.m -MMD -MFdeps.d --output Foo.o"#,
        ).unwrap();
        assert_eq!(
            parser_arguments(&argv, root, &root.join("Foo.m")),
            [
                "-x",
                "objective-c",
                "-include",
                "Foo.m",
                "-IPublic Headers",
                "-DFOO=two words",
                "-objcmt-migrate-literals",
            ]
        );
    }

    #[test]
    fn same_filename_in_different_directories_has_independent_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("compile_commands.json");
        let entries = ["first", "second"].map(|dir| {
            let path = tmp.path().join(dir);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("Foo.m"), "").unwrap();
            json!({"file":"Foo.m", "directory":dir, "arguments":["clang",format!("-D{dir}"),"-c","Foo.m"]})
        });
        std::fs::write(&db_path, serde_json::to_vec(&entries).unwrap()).unwrap();
        let db = CompileCommandsDb::load(&db_path).unwrap();
        for dir in ["first", "second"] {
            let flags = db.flags_for(&tmp.path().join(dir).join("Foo.m")).unwrap();
            assert_eq!(flags.args, [format!("-D{dir}")]);
            assert_eq!(
                flags.working_dir,
                tmp.path().join(dir).canonicalize().unwrap()
            );
        }
        assert!(db.flags_for(&tmp.path().join("Foo.m")).is_none());
    }
}
