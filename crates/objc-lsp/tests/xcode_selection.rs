#![cfg(target_os = "macos")]

use std::io::{BufReader, Write};
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use lsp_server::{Message, RequestId};
use serde_json::json;

const XCODE_LIBCLANG: &str = "Toolchains/XcodeDefault.xctoolchain/usr/lib/libclang.dylib";

#[test]
fn server_has_no_launch_time_dependency_on_libclang() {
    let output = Command::new("/usr/bin/otool")
        .args(["-L", env!("CARGO_BIN_EXE_objc-lsp")])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dependencies = String::from_utf8(output.stdout).unwrap();
    assert!(!dependencies.contains("libclang.dylib"), "{dependencies}");
}

fn smoke_test(developer_override: Option<&Path>, expected_library: &Path) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_objc-lsp"));
    command
        .env_remove("DEVELOPER_DIR")
        .env_remove("LIBCLANG_PATH")
        .env_remove("DYLD_LIBRARY_PATH")
        .env("OBJC_LSP_LOG", "info")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = developer_override {
        command.env("DEVELOPER_DIR", path);
    }
    let mut child = command.spawn().unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for message in [
            json!({"jsonrpc":"2.0", "id":1, "method":"initialize", "params":{"capabilities":{}}}),
            json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}),
            json!({"jsonrpc":"2.0", "id":2, "method":"shutdown"}),
            json!({"jsonrpc":"2.0", "method":"exit"}),
        ] {
            let body = message.to_string();
            write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
    }

    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "objc-lsp did not exit: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("Loaded libclang"), "{stderr}");
    assert!(
        stderr.contains(&*expected_library.to_string_lossy()),
        "expected {} in server log: {stderr}",
        expected_library.display()
    );

    let mut stdout = BufReader::new(output.stdout.as_slice());
    let mut initialized = false;
    let mut shutdown = false;
    while let Some(message) = Message::read(&mut stdout).unwrap() {
        if let Message::Response(response) = message {
            assert!(response.error.is_none(), "{response:?}");
            if response.id == RequestId::from(1) {
                initialized = response.result.unwrap().get("capabilities").is_some();
            } else if response.id == RequestId::from(2) {
                shutdown = true;
            }
        }
    }
    assert!(initialized && shutdown, "{stderr}");
}

#[test]
fn selects_default_and_versioned_xcode_paths() {
    let selection = Command::new("/usr/bin/xcode-select")
        .arg("--print-path")
        .env_remove("DEVELOPER_DIR")
        .output()
        .unwrap();
    assert!(
        selection.status.success(),
        "{}",
        String::from_utf8_lossy(&selection.stderr)
    );
    let selection = String::from_utf8(selection.stdout).unwrap();
    let developer = Path::new(selection.trim_end_matches(['\r', '\n']));
    let libclang = if developer.join(XCODE_LIBCLANG).is_file() {
        XCODE_LIBCLANG
    } else {
        "usr/lib/libclang.dylib" // Standalone Command Line Tools.
    };
    smoke_test(None, &developer.join(libclang));

    let tmp = tempfile::tempdir().unwrap();
    let bundle = tmp.path().join("Xcode 26.6.app");
    let alias = bundle.join("Contents/Developer");
    std::fs::create_dir_all(alias.parent().unwrap()).unwrap();
    symlink(developer, &alias).unwrap();
    let library = alias.join(libclang);
    smoke_test(Some(&bundle), &library);
    smoke_test(Some(&alias), &library);
}
