//! Exercise the public protocol against a real server and translation units.
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;

use crossbeam_channel::{unbounded, Receiver};
use lsp_server::{Message, Notification, Request, Response};
use lsp_types::{PublishDiagnosticsParams, TextEdit};
use objc_semantic::source::file_uri;
use serde_json::{json, Value};
use tempfile::TempDir;

struct Client {
    child: Child,
    input: ChildStdin,
    output: Receiver<Message>,
    next_id: i32,
    pending: Vec<PublishDiagnosticsParams>,
}

impl Client {
    fn start(root: &Path, options: Value) -> Self {
        Self::with_command(root, options, Command::new(env!("CARGO_BIN_EXE_objc-lsp")))
    }

    fn with_command(root: &Path, options: Value, mut command: Command) -> Self {
        let mut child = command
            .env("OBJC_LSP_LOG", "warn")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, output) = unbounded();
        std::thread::spawn(move || {
            while let Ok(Some(message)) = Message::read(&mut stdout) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            output,
            next_id: 0,
            pending: vec![],
        };
        client.request(
            "initialize",
            json!({
                "rootUri": file_uri(root), "capabilities": {}, "initializationOptions": options
            }),
        );
        client.notify("initialized", json!({}));
        client
    }

    fn send(&mut self, message: Message) {
        message.write(&mut self.input).unwrap();
        self.input.flush().unwrap();
    }

    fn receive(&mut self) -> Option<Response> {
        match self
            .output
            .recv_timeout(Duration::from_secs(30))
            .expect("server reply")
        {
            Message::Response(r) => Some(r),
            Message::Notification(n) if n.method == "textDocument/publishDiagnostics" => {
                self.pending.push(serde_json::from_value(n.params).unwrap());
                None
            }
            other => panic!("unexpected message {other:?}"),
        }
    }

    fn response(&mut self, method: &str, params: Value) -> Response {
        self.next_id += 1;
        self.send(Message::Request(Request::new(
            self.next_id.into(),
            method.into(),
            params,
        )));
        loop {
            if let Some(response) = self.receive() {
                assert_eq!(response.id, self.next_id.into());
                return response;
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let response = self.response(method, params);
        assert!(response.error.is_none(), "{response:?}");
        response.result.unwrap_or(Value::Null)
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(Message::Notification(Notification::new(
            method.into(),
            params,
        )));
    }

    fn diagnostics(&mut self, file: &Path) -> PublishDiagnosticsParams {
        let uri = file_uri(file).unwrap();
        loop {
            if let Some(i) = self.pending.iter().position(|p| p.uri == uri) {
                return self.pending.remove(i);
            }
            assert!(self.receive().is_none());
        }
    }

    fn open(&mut self, file: &Path, text: &str) -> PublishDiagnosticsParams {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": file_uri(file), "languageId": "objective-c", "version": 1, "text": text
            }}),
        );
        self.diagnostics(file)
    }

    fn change(&mut self, file: &Path, version: i32, text: &str) -> PublishDiagnosticsParams {
        self.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri":file_uri(file),"version":version},
            "contentChanges":[{"text":text}]}),
        );
        self.diagnostics(file)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write(path: &Path, text: &str) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    path.to_owned()
}

fn at(file: &Path, source: &str, line: usize, word: &str) -> Value {
    let line_text = source.lines().nth(line).unwrap();
    let col = line_text[..line_text.find(word).unwrap()]
        .encode_utf16()
        .count();
    json!({"textDocument":{"uri":file_uri(file)}, "position":{"line":line,"character":col}})
}

#[test]
fn compilation_database_respects_directory_arguments_and_command() {
    let tmp = TempDir::with_prefix("objc build ").unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let build = root.join("build");
    write(&build.join("Includes A/Value.h"), "#define BASE 100\n");
    let source =
        "#include <Value.h>\nint compute(void) { return BASE + PROJECT_FLAG + missing; }\n";
    let a = write(&root.join("A.m"), source);
    let b = write(&root.join("B B.m"), source);
    let database = json!([
        {"directory":".","file":"../A.m","arguments":["clang","-IIncludes A","-DPROJECT_FLAG=1",
            "-MMD","-MF","side.d","-c","../A.m","-o","side.o"]},
        {"directory":build,"file":b,"command":"clang -IIncludes\\ A -DPROJECT_FLAG=2 -c '../B B.m' -oside.o"}
    ]);
    write(&build.join("compile_commands.json"), &database.to_string());
    let mut client = Client::start(&root, json!({}));
    for file in [a, b] {
        let ds = client.open(&file, source).diagnostics;
        assert_eq!(ds.len(), 1, "{ds:?}");
        assert!(ds[0].message.contains("missing"), "{ds:?}");
        assert!(!client
            .request("textDocument/hover", at(&file, source, 1, "compute"))
            .is_null());
    }
    assert!(!build.join("side.o").exists() && !build.join("side.d").exists());
}

#[test]
fn xcode_project_uses_target_and_per_file_settings() {
    let tmp = TempDir::with_prefix("objc project ").unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write(
        &root.join("Example.xcodeproj/project.pbxproj"),
        r#"// !$*UTF8*$!
{
    rootObject = PROJECT;
    objects = {
        PROJECT = { isa = PBXProject; mainGroup = ROOT; targets = (APP); buildConfigurationList = PC; };
        ROOT = { isa = PBXGroup; children = (SRC); };
        SRC = { isa = PBXGroup; path = Sources; children = (FILE); };
        FILE = { isa = PBXFileReference; path = Sample.m; sourceTree = "<group>"; };
        APP = { isa = PBXNativeTarget; buildConfigurationList = TC; buildPhases = (PHASE); };
        PHASE = { isa = PBXSourcesBuildPhase; files = (BUILD /* Sample.m in Sources */); };
        BUILD = { isa = PBXBuildFile; fileRef = FILE; settings = { COMPILER_FLAGS = "-DFILE_FLAG=3"; }; };
        PC = { buildConfigurations = (PDEBUG); };
        TC = { buildConfigurations = (TDEBUG); };
        PDEBUG = { name = Debug; buildSettings = {
            HEADER_SEARCH_PATHS = ("$(SRCROOT)/Public Headers");
            GCC_PREPROCESSOR_DEFINITIONS = ("PROJECT_FLAG=1");
        }; };
        TDEBUG = { name = Debug; buildSettings = {
            GCC_PREPROCESSOR_DEFINITIONS = ("$(inherited)", "TARGET_FLAG=2");
        }; };
    };
}
"#,
    );
    write(&root.join("Public Headers/Value.h"), "#define BASE 100\n");
    let text = "#include <Value.h>\nint f(void) { return BASE + PROJECT_FLAG + TARGET_FLAG + FILE_FLAG + missing; }\n";
    let file = write(&root.join("Sources/Sample.m"), text);
    let mut client = Client::start(&root, json!({}));
    let ds = client.open(&file, text).diagnostics;
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert!(ds[0].message.contains("missing"), "{ds:?}");
}

#[test]
fn editor_buffers_drive_diagnostics_and_dependent_translation_units() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let h = write(&root.join("Values.h"), "#define BAD 1\n");
    let text = "#include \"Values.h\"\nint f(void) { return GOOD; }\n";
    let m = write(&root.join("User.m"), text);
    let mut client = Client::start(&root, json!({"enableNullabilityChecks":false}));
    assert!(client.open(&h, "#define BAD 1\n").diagnostics.is_empty());
    assert!(client.open(&m, text).diagnostics[0]
        .message
        .contains("GOOD"));
    assert_eq!(client.change(&h, 2, "#define GOOD 1\n").version, Some(2));
    assert!(client.diagnostics(&m).diagnostics.is_empty());
    assert!(client
        .change(&h, 3, "#define OTHER 1\n")
        .diagnostics
        .is_empty());
    assert!(client.diagnostics(&m).diagnostics[0]
        .message
        .contains("GOOD"));
    client.change(&h, 4, "#define GOOD 2\n");
    assert!(client.diagnostics(&m).diagnostics.is_empty());
    let changed = text.replace("GOOD", "unsaved_name");
    let ds = client.change(&m, 4, &changed);
    assert_eq!(ds.version, Some(4));
    assert!(ds.diagnostics[0].message.contains("unsaved_name"));
    client.notify(
        "textDocument/didSave",
        json!({"textDocument":{"uri":file_uri(&m)}}),
    );
    assert!(client.diagnostics(&m).diagnostics[0]
        .message
        .contains("unsaved_name"));
    client.notify(
        "textDocument/didClose",
        json!({"textDocument":{"uri":file_uri(&h)}}),
    );
    assert!(client.diagnostics(&h).diagnostics.is_empty());
    assert!(client.diagnostics(&m).diagnostics[0]
        .message
        .contains("unsaved_name"));
    let new_file = root.join("New.m");
    assert!(client
        .open(&new_file, "int f(void) { return not_on_disk; }\n")
        .diagnostics[0]
        .message
        .contains("not_on_disk"));
}

#[cfg(unix)]
#[test]
fn opening_a_symlinked_header_refreshes_an_already_open_implementation() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let header = write(&root.join("Private/Value.h"), "#define OLD 1\n");
    let public = root.join("Public");
    std::fs::create_dir(&public).unwrap();
    std::os::unix::fs::symlink(&header, public.join("Value.h")).unwrap();
    let text = "#include \"Public/Value.h\"\nint f(void) { return LIVE; }\n";
    let source = write(&root.join("User.m"), text);
    let mut client = Client::start(&root, json!({}));
    assert!(client.open(&source, text).diagnostics[0]
        .message
        .contains("LIVE"));
    client.open(&header, "#define LIVE 2\n");
    assert!(client.diagnostics(&source).diagnostics.is_empty());
}

#[test]
fn analyzer_reports_driver_findings_only_after_save() {
    #[cfg(target_os = "macos")]
    let command = Command::new("xcrun").args(["--find", "clang"]).output();
    #[cfg(not(target_os = "macos"))]
    let command = Command::new("clang").arg("--version").output();
    if !command.is_ok_and(|o| o.status.success()) {
        assert!(
            std::env::var_os("CI").is_none(),
            "Clang driver missing in CI"
        );
        eprintln!("clang driver unavailable; skipping on-save analyzer integration");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let source = "int f(int value) { /* 中文😀 */ value = 12; value = 13; return value; }\n";
    let file = write(&root.join("Analyzer.m"), source);
    let mut client = Client::start(&root, json!({"enableStaticAnalyzer":true}));
    assert!(client.open(&file, source).diagnostics.is_empty());
    assert!(client.change(&file, 2, source).diagnostics.is_empty());
    client.notify(
        "textDocument/didSave",
        json!({"textDocument":{"uri":file_uri(&file)}}),
    );
    assert!(client.diagnostics(&file).diagnostics.is_empty());
    let analyzed = client.diagnostics(&file);
    assert_eq!(analyzed.version, Some(2));
    assert_eq!(analyzed.diagnostics.len(), 1);
    let finding = &analyzed.diagnostics[0];
    assert_eq!(finding.source.as_deref(), Some("clang-analyzer"));
    assert!(finding.message.contains("never read"), "{finding:?}");
    assert_eq!(
        json!(finding.range.start),
        at(&file, source, 0, "value = 12")["position"]
    );
    assert!(client
        .change(&file, 3, "int f(void) { return 1; }\n")
        .diagnostics
        .is_empty());
}

#[cfg(unix)]
#[test]
fn edits_invalidate_in_flight_analyzer_reports() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let driver = if cfg!(target_os = "macos") {
        "xcrun"
    } else {
        "clang"
    };
    let wrapper = write(
        &root.join(driver),
        r#"#!/bin/sh
if [ "$0" = "$ANALYSIS_TEST_ROOT/xcrun" ] && [ "$1" != clang ]; then
    exec /usr/bin/xcrun "$@"
fi
for path do :; done
touch "$ANALYSIS_TEST_ROOT/started"
while [ -d "$ANALYSIS_TEST_ROOT" ] && [ ! -f "$ANALYSIS_TEST_ROOT/release" ]; do sleep 0.02; done
cat <<EOF
<plist version="1.0"><dict>
<key>files</key><array><string>$path</string></array>
<key>diagnostics</key><array><dict>
<key>location</key><dict><key>line</key><integer>1</integer><key>col</key><integer>1</integer><key>file</key><integer>0</integer></dict>
<key>description</key><string>Saved snapshot</string></dict></array>
</dict></plist>
EOF
"#,
    );
    std::fs::set_permissions(wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_objc-lsp"));
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let paths = std::iter::once(root.clone()).chain(std::env::split_paths(&paths));
    command
        .env("PATH", std::env::join_paths(paths).unwrap())
        .env("ANALYSIS_TEST_ROOT", &root);
    let mut client = Client::with_command(&root, json!({"enableStaticAnalyzer":true}), command);
    let source = "int f(void) { return 1; }\n";
    let first = write(&root.join("First.m"), source);
    let last = write(&root.join("Last.m"), source);
    client.open(&first, source);
    client.open(&last, source);
    client.notify(
        "textDocument/didSave",
        json!({"textDocument":{"uri":file_uri(&first)}}),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !root.join("started").exists() {
        assert!(Instant::now() < deadline, "analyzer did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    client.diagnostics(&first);
    let edited = client.change(&first, 2, "int f(void) { return changed; }\n");
    assert!(edited.diagnostics[0].message.contains("changed"));
    write(&root.join("release"), "");
    client.notify(
        "textDocument/didSave",
        json!({"textDocument":{"uri":file_uri(&last)}}),
    );
    client.diagnostics(&last);
    assert_eq!(
        client.diagnostics(&last).diagnostics[0].message,
        "Saved snapshot"
    );
    assert!(
        client.pending.is_empty(),
        "stale report: {:?}",
        client.pending
    );
}

fn apply_edits(text: &str, edits: Value) -> String {
    let mut edits: Vec<TextEdit> = serde_json::from_value(edits).unwrap();
    edits.sort_by_key(|e| std::cmp::Reverse(e.range.start));
    let offset = |pos: lsp_types::Position| {
        let mut lines = text.split_inclusive('\n');
        let start: usize = lines.by_ref().take(pos.line as usize).map(str::len).sum();
        let line = lines.next().unwrap_or("");
        start + objc_syntax::text::byte_column(line.as_bytes(), pos.character)
    };
    let mut out = text.to_owned();
    for edit in edits {
        out.replace_range(
            offset(edit.range.start)..offset(edit.range.end),
            &edit.new_text,
        );
    }
    out
}

#[test]
fn multipart_rename_from_second_piece_changes_only_matching_symbols() {
    let tmp = TempDir::with_prefix("objc selector ").unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let h = "__attribute__((objc_root_class))\n@interface Owner\n- (void)move:(int)x to:(int)y;\n@end\n";
    let m =
        "#import \"Owner.h\"\n@implementation Owner\n- (void)move:(int)x\n to:(int)y { }\n@end\n";
    let calls = "#import \"Owner.h\"\nvoid f(Owner *o) { /* 😀中文 */ [o move:1 to:2]; }\n";
    let header = write(&root.join("Owner.h"), h);
    let implementation = write(&root.join("Owner.m"), m);
    let consumer = write(&root.join("Consumer.m"), calls);
    write(&root.join("Other.h"), &h.replace("Owner", "Unrelated"));
    let mut client = Client::start(&root, json!({"enableNullabilityChecks":false}));
    client.open(&header, h);
    client.open(&consumer, calls);
    let mut point = at(&consumer, calls, 1, "to:2");
    let prep = client.request("textDocument/prepareRename", point.clone());
    assert_eq!(prep["placeholder"], "move:to:");
    assert_eq!(prep["range"]["start"], point["position"]);
    assert!(client
        .request("textDocument/prepareRename", at(&consumer, calls, 1, "/*"))
        .is_null());
    point["newName"] = json!("broken:");
    assert!(client
        .response("textDocument/rename", point.clone())
        .error
        .is_some());
    point["newName"] = json!("slide:toward:");
    let edit = client.request("textDocument/rename", point.clone());
    client.open(&implementation, m);
    assert_eq!(client.request("textDocument/rename", point), edit);
    let changes = edit["changes"].as_object().unwrap();
    assert_eq!(changes.len(), 3, "{edit}");
    for (file, before) in [(&header, h), (&implementation, m), (&consumer, calls)] {
        let after = apply_edits(before, changes[file_uri(file).unwrap().as_str()].clone());
        assert_eq!(
            after,
            before.replace("move:", "slide:").replace("to:", "toward:")
        );
    }
}

#[test]
fn utf16_positions_round_trip_through_clang_and_syntax_features() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let source = "/* 中文😀 */ int answer(void) { return missing; }\r\n/* 😀 */ int f(void) { return answer(); }\n";
    let file = write(&root.join("Unicode.m"), source);
    let mut client = Client::start(&root, json!({}));
    let ds = client.open(&file, source).diagnostics;
    assert_eq!(
        json!(ds[0].range.start),
        at(&file, source, 0, "missing")["position"]
    );
    let call = at(&file, source, 1, "answer");
    assert!(!client.request("textDocument/hover", call.clone()).is_null());
    let def = client.request("textDocument/definition", call.clone());
    assert_eq!(
        def["range"]["start"],
        at(&file, source, 0, "answer")["position"]
    );
    let refs = client.request(
        "textDocument/references",
        json!({"textDocument":call["textDocument"],
        "position":call["position"],"context":{"includeDeclaration":true}}),
    );
    assert!(refs
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["range"]["start"] == call["position"]));
    let tokens = client.request(
        "textDocument/semanticTokens/full",
        json!({"textDocument":call["textDocument"]}),
    );
    let data = tokens["data"].as_array().unwrap();
    assert_eq!(data[2], "/* 中文😀 */".encode_utf16().count());
    let mut line = 0;
    let mut column = 0;
    let has_token_at_call = data.chunks_exact(5).any(|token| {
        let delta_line = token[0].as_u64().unwrap();
        line += delta_line;
        if delta_line > 0 {
            column = 0;
        }
        column += token[1].as_u64().unwrap();
        call["position"] == json!({"line":line, "character":column}) && token[2] == 6
    });
    assert!(has_token_at_call, "{tokens}");
    let mut rename = call;
    rename["newName"] = json!("renamed");
    let edit = client.request("textDocument/rename", rename);
    let after = apply_edits(
        source,
        edit["changes"][file_uri(&file).unwrap().as_str()].clone(),
    );
    assert_eq!(after, source.replace("answer", "renamed"));
}

#[test]
fn property_rename_preserves_accessor_and_ivar_edits() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let text = "__attribute__((objc_root_class))\n@interface Owner { int _value; }\n@property int value;\n@end\n@implementation Owner\n@synthesize value = _value;\n- (int)run { [self setValue:1]; return self.value + _value + [self value]; }\n@end\n";
    let file = write(&root.join("Owner.m"), text);
    let mut client = Client::start(&root, json!({}));
    client.open(&file, text);
    let mut point = at(&file, text, 2, "value");
    point["newName"] = json!("width");
    let edit = client.request("textDocument/rename", point);
    let after = apply_edits(
        text,
        edit["changes"][file_uri(&file).unwrap().as_str()].clone(),
    );
    assert_eq!(
        after,
        text.replace("value", "width")
            .replace("setValue:", "setWidth:")
    );
}

#[test]
fn property_rename_leaves_an_unrelated_ivar_with_the_conventional_name() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let text = "__attribute__((objc_root_class))\n@interface Owner { int storage, _value; }\n@property int value;\n@end\n@implementation Owner\n@synthesize value = storage;\n- (int)run { return self.value + _value; }\n@end\n";
    let file = write(&root.join("Owner.m"), text);
    let mut client = Client::start(&root, json!({}));
    client.open(&file, text);
    let mut point = at(&file, text, 2, "value");
    point["newName"] = json!("width");
    let edit = client.request("textDocument/rename", point);
    let after = apply_edits(
        text,
        edit["changes"][file_uri(&file).unwrap().as_str()].clone(),
    );
    assert_eq!(
        after,
        text.replace(" value", " width")
            .replace("self.value", "self.width")
    );
}

#[test]
fn call_hierarchy_items_round_trip_across_open_implementations() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let header = write(
        &root.join("Meters.h"),
        concat!(
            "__attribute__((objc_root_class)) @interface Meter\n- (int)read;\n@end\n",
            "__attribute__((objc_root_class)) @interface Other\n- (int)read;\n@end\n",
        ),
    );
    let first = "#import \"Meters.h\"\nint first(Meter *m) { /* 中文😀 */ return [m read]; }\n";
    let second = concat!(
        "#import \"Meters.h\"\n",
        "int second(Other *o) { return [o read]; }\n",
        "int third(Meter *m) { return [m read]; }\n"
    );
    let a = write(&root.join("First.m"), first);
    let b = write(&root.join("Second.m"), second);
    let mut client = Client::start(&root, json!({}));
    client.open(&a, first);
    client.open(&b, second);
    let prepared = client.request(
        "textDocument/prepareCallHierarchy",
        at(&a, first, 1, "read"),
    );
    let item = &prepared[0];
    assert_eq!(item["uri"], json!(file_uri(&header)));
    let incoming = |client: &mut Client, item: &Value| {
        let response = client.request("callHierarchy/incomingCalls", json!({"item":item}));
        let mut calls = response.as_array().unwrap().clone();
        calls.sort_by_key(|call| call["from"]["name"].as_str().unwrap().to_owned());
        calls
    };
    let callers = incoming(&mut client, item);
    let mut by_location = item.clone();
    by_location.as_object_mut().unwrap().remove("data");
    assert_eq!(incoming(&mut client, &by_location), callers);
    assert_eq!(callers.len(), 2);
    for (call, name, file, text, line) in [
        (&callers[0], "first", &a, first, 1),
        (&callers[1], "third", &b, second, 2),
    ] {
        assert_eq!(call["from"]["name"], name);
        assert_eq!(call["from"]["uri"], json!(file_uri(file)));
        assert_eq!(
            call["fromRanges"][0]["start"],
            at(file, text, line, "[m read]")["position"]
        );
    }
    let outgoing = client.request(
        "callHierarchy/outgoingCalls",
        json!({"item":callers[0]["from"]}),
    );
    assert_eq!(&outgoing[0]["to"], item);
}
