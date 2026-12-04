//! Resolve project, target and per-source settings from an Xcode project.

use crate::compile_db::file_key;
use crate::{CompileFlags, FlagResolver};
use anyhow::{anyhow, Result};
use plist::{Dictionary, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub struct XcodeProject {
    files: HashMap<PathBuf, CompileFlags>,
    // Xcode 16 synchronized groups infer build membership from the directory.
    groups: Vec<(PathBuf, TargetFlags)>,
}

fn field<'a>(object: &'a Dictionary, name: &str) -> Option<&'a str> {
    object.get(name)?.as_string()
}

fn ids<'a>(object: &'a Dictionary, name: &str) -> impl Iterator<Item = &'a str> {
    object
        .get(name)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_string)
}

struct Project<'a> {
    root: &'a Path,
    objects: &'a Dictionary,
}

impl Project<'_> {
    fn object(&self, id: &str) -> Option<&Dictionary> {
        self.objects.get(id)?.as_dictionary()
    }

    fn paths(&self, id: &str, parent: &Path, paths: &mut HashMap<String, PathBuf>) {
        let Some(object) = self.object(id) else {
            return;
        };
        let base = match field(object, "sourceTree").unwrap_or("<group>") {
            "<group>" => parent,
            "SOURCE_ROOT" | "<absolute>" => self.root,
            _ => return, // SDK and build product references are not project sources.
        };
        let path = base.join(field(object, "path").unwrap_or(""));
        if paths.contains_key(id) {
            return;
        }
        paths.insert(id.to_owned(), path.clone());
        for child in ids(object, "children") {
            self.paths(child, &path, paths);
        }
    }

    fn configuration(&self, owner: &Dictionary) -> Option<&Dictionary> {
        let list = self.object(field(owner, "buildConfigurationList")?)?;
        let configs: Vec<_> = ids(list, "buildConfigurations")
            .filter_map(|id| self.object(id))
            .collect();
        configs
            .iter()
            .find(|cfg| field(cfg, "name") == Some("Debug"))
            .or_else(|| {
                configs
                    .iter()
                    .find(|cfg| field(cfg, "name") == field(list, "defaultConfigurationName"))
            })
            .or_else(|| configs.first())?
            .get("buildSettings")?
            .as_dictionary()
    }
}

type Settings = BTreeMap<String, Vec<String>>;

fn merge_settings(settings: &mut Settings, layer: Option<&Dictionary>) {
    for (name, value) in layer.into_iter().flatten() {
        let words = match value {
            Value::String(s) => shlex::split(s).unwrap_or_default(),
            Value::Array(values) => values
                .iter()
                .filter_map(Value::as_string)
                .map(str::to_owned)
                .collect(),
            _ => continue,
        };
        let inherited = settings.remove(name).unwrap_or_default();
        let mut merged = Vec::new();
        for word in words {
            if word == "$(inherited)" || word == "${inherited}" {
                merged.extend(inherited.iter().cloned());
            } else {
                merged.push(word);
            }
        }
        settings.insert(name.clone(), merged);
    }
}

fn expand(value: &str, settings: &Settings) -> String {
    fn resolve(value: &str, settings: &Settings, visiting: &mut Vec<String>) -> String {
        let mut result = String::new();
        let mut rest = value;
        while let Some(dollar) = rest.find('$') {
            result.push_str(&rest[..dollar]);
            rest = &rest[dollar + 1..];
            let end = match rest.as_bytes().first() {
                Some(b'(') => ')',
                Some(b'{') => '}',
                _ => {
                    result.push('$');
                    continue;
                }
            };
            let Some(close) = rest.find(end) else {
                result.push('$');
                break;
            };
            let name = &rest[1..close];
            match settings.get(name) {
                Some(words) if !visiting.iter().any(|key| key == name) => {
                    visiting.push(name.to_owned());
                    result.push_str(&resolve(&words.join(" "), settings, visiting));
                    visiting.pop();
                }
                _ => {
                    result.push('$');
                    result.push_str(&rest[..=close]);
                }
            }
            rest = &rest[close + 1..];
        }
        result.push_str(rest);
        result
    }
    resolve(value, settings, &mut Vec::new())
}

#[derive(Clone)]
struct TargetFlags {
    common: CompileFlags,
    cxx: Vec<String>,
}

impl TargetFlags {
    fn for_file(&self, path: &Path) -> CompileFlags {
        let mut flags = self.common.clone();
        if path.extension().is_some_and(|ext| ext == "mm") {
            flags.args.extend_from_slice(&self.cxx);
        }
        flags
    }
}

fn build_flags(settings: &Settings, root: &Path) -> TargetFlags {
    let mut args = Vec::new();
    for (key, flag) in [
        ("GCC_PREPROCESSOR_DEFINITIONS", "-D"),
        ("HEADER_SEARCH_PATHS", "-I"),
        ("USER_HEADER_SEARCH_PATHS", "-iquote"),
        ("SYSTEM_HEADER_SEARCH_PATHS", "-isystem"),
        ("FRAMEWORK_SEARCH_PATHS", "-F"),
    ] {
        for value in settings.get(key).into_iter().flatten() {
            args.push(flag.to_owned());
            args.push(expand(value, settings));
        }
    }
    args.extend(
        settings
            .get("OTHER_CFLAGS")
            .into_iter()
            .flatten()
            .map(|arg| expand(arg, settings)),
    );
    for (key, flag) in [
        ("CLANG_ENABLE_OBJC_ARC", "-fobjc-arc"),
        ("CLANG_ENABLE_MODULES", "-fmodules"),
    ] {
        if settings
            .get(key)
            .and_then(|v| v.first())
            .is_some_and(|v| v == "YES")
        {
            args.push(flag.to_owned());
        }
    }
    TargetFlags {
        common: CompileFlags {
            args,
            working_dir: root.to_owned(),
        },
        cxx: settings
            .get("OTHER_CPLUSPLUSFLAGS")
            .into_iter()
            .flatten()
            .map(|arg| expand(arg, settings))
            .collect(),
    }
}

impl XcodeProject {
    pub fn load(bundle: &Path) -> Result<Self> {
        let plist = Value::from_file(bundle.join("project.pbxproj"))?;
        let doc = plist
            .as_dictionary()
            .ok_or_else(|| anyhow!("invalid pbxproj"))?;
        let root = bundle
            .parent()
            .ok_or_else(|| anyhow!("missing project directory"))?;
        let project = Project {
            root,
            objects: doc
                .get("objects")
                .and_then(Value::as_dictionary)
                .ok_or_else(|| anyhow!("missing objects"))?,
        };
        let main = field(doc, "rootObject")
            .and_then(|id| project.object(id))
            .ok_or_else(|| anyhow!("missing PBXProject"))?;
        let mut paths = HashMap::new();
        if let Some(id) = field(main, "mainGroup") {
            project.paths(id, root, &mut paths);
        }
        let mut result = Self {
            files: HashMap::new(),
            groups: Vec::new(),
        };
        for target in ids(main, "targets").filter_map(|id| project.object(id)) {
            let mut settings = Settings::new();
            merge_settings(&mut settings, project.configuration(main));
            merge_settings(&mut settings, project.configuration(target));
            for key in ["SRCROOT", "SOURCE_ROOT", "PROJECT_DIR"] {
                settings.insert(key.into(), vec![root.to_string_lossy().into_owned()]);
            }
            let flags = build_flags(&settings, root);
            for group in ids(target, "fileSystemSynchronizedGroups").filter_map(|id| paths.get(id))
            {
                result.groups.push((file_key(group), flags.clone()));
            }
            for phase in ids(target, "buildPhases").filter_map(|id| project.object(id)) {
                if !matches!(
                    field(phase, "isa"),
                    Some("PBXSourcesBuildPhase" | "PBXHeadersBuildPhase")
                ) {
                    continue;
                }
                for file in ids(phase, "files").filter_map(|id| project.object(id)) {
                    let Some(path) = field(file, "fileRef").and_then(|id| paths.get(id)) else {
                        continue;
                    };
                    let mut flags = flags.for_file(path);
                    if let Some(extra) = file
                        .get("settings")
                        .and_then(Value::as_dictionary)
                        .and_then(|s| field(s, "COMPILER_FLAGS"))
                    {
                        flags.args.extend(
                            shlex::split(extra)
                                .unwrap_or_default()
                                .into_iter()
                                .map(|s| expand(&s, &settings)),
                        );
                    }
                    result.files.entry(file_key(path)).or_insert(flags);
                }
            }
        }
        result
            .groups
            .sort_by_key(|(dir, _)| std::cmp::Reverse(dir.components().count()));
        Ok(result)
    }

    pub fn find_and_load(start: &Path) -> Option<Self> {
        for dir in start.ancestors() {
            let mut bundles: Vec<_> = std::fs::read_dir(dir)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(|entry| Some(entry.ok()?.path()))
                .filter(|p| p.extension().is_some_and(|ext| ext == "xcodeproj"))
                .collect();
            bundles.sort();
            for bundle in bundles {
                match Self::load(&bundle) {
                    Ok(project) => return Some(project),
                    Err(error) => tracing::warn!("Cannot load {}: {error}", bundle.display()),
                }
            }
        }
        None
    }
}

impl FlagResolver for XcodeProject {
    fn flags_for(&self, file: &Path) -> Option<CompileFlags> {
        let path = file_key(file);
        self.files.get(&path).cloned().or_else(|| {
            self.groups
                .iter()
                .find(|(dir, _)| path.starts_with(dir))
                .map(|(_, flags)| flags.for_file(&path))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_configuration_and_per_file_flags_for_explicit_and_synchronized_sources() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let bundle = root.join("App.xcodeproj");
        let synced = root.join("Sources/Generated");
        std::fs::create_dir_all(&synced).unwrap();
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(bundle.join("project.pbxproj"), r#"{
            rootObject = PROJECT;
            objects = {
                PROJECT = { mainGroup = ROOT; targets = (APP); buildConfigurationList = PC; };
                ROOT = { children = (SOURCES); };
                SOURCES = { path = Sources; sourceTree = SOURCE_ROOT; children = (MAIN, GENERATED); };
                MAIN = { path = Main.mm; };
                GENERATED = { isa = PBXFileSystemSynchronizedRootGroup; path = Generated; };
                APP = { buildConfigurationList = TC; buildPhases = (BUILD); fileSystemSynchronizedGroups = (GENERATED); };
                BUILD = { isa = PBXSourcesBuildPhase; files = (BM); };
                BM = { fileRef = MAIN; settings = { COMPILER_FLAGS = "-DFILE=1"; }; };
                PC = { buildConfigurations = (PR, PD); defaultConfigurationName = Release; };
                PR = { name = Release; buildSettings = { GCC_PREPROCESSOR_DEFINITIONS = RELEASE; }; };
                PD = { name = Debug; buildSettings = {
                    GCC_PREPROCESSOR_DEFINITIONS = DEBUG;
                    INCLUDE_ROOT = "$(SRCROOT)/Includes";
                    HEADER_SEARCH_PATHS = ("$(INCLUDE_ROOT)/Public Headers");
                }; };
                TC = { buildConfigurations = (DEV, SHIPPING); defaultConfigurationName = Shipping; };
                DEV = { name = Dev; buildSettings = { GCC_PREPROCESSOR_DEFINITIONS = DEV; }; };
                SHIPPING = { name = Shipping; buildSettings = {
                    GCC_PREPROCESSOR_DEFINITIONS = ("$(inherited)", SHIPPING);
                    OTHER_CPLUSPLUSFLAGS = "-std=c++17";
                    CLANG_ENABLE_OBJC_ARC = YES;
                }; };
            };
        }"#).unwrap();
        let project = XcodeProject::find_and_load(&synced).unwrap();
        let expected = vec![
            "-D".to_owned(),
            "DEBUG".into(),
            "-D".into(),
            "SHIPPING".into(),
            "-I".into(),
            root.join("Includes/Public Headers")
                .to_str()
                .unwrap()
                .into(),
            "-fobjc-arc".into(),
        ];
        let get_flags = |path: &Path| {
            let flags = project.flags_for(path).expect("target membership");
            assert_eq!(flags.working_dir, root);
            flags.args
        };
        assert_eq!(get_flags(&synced.join("Future.m")), expected);
        let mut cxx = expected;
        cxx.push("-std=c++17".into());
        assert_eq!(get_flags(&synced.join("Future.mm")), cxx);
        cxx.push("-DFILE=1".into());
        assert_eq!(get_flags(&root.join("Sources/Main.mm")), cxx);
        assert!(project
            .flags_for(&root.join("Sources/GeneratedElsewhere.m"))
            .is_none());
    }

    #[test]
    fn preserves_unknown_and_cyclic_variables_while_expanding_other_paths() {
        let vars = Settings::from([
            ("A".into(), vec!["$(B)".into()]),
            ("B".into(), vec!["$(A)".into()]),
            ("ROOT".into(), vec!["Project Files".into()]),
        ]);
        assert_eq!(
            expand("$(A)/${ROOT}/$(MISSING)/$literal", &vars),
            "$(A)/Project Files/$(MISSING)/$literal"
        );
    }
}
