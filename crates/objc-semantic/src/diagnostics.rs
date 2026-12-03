//! Diagnostics from the live translation unit and the on-save Clang analyzer.
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

use anyhow::{anyhow, ensure, Result};
use clang_sys::*;
use lsp_types::{Diagnostic, DiagnosticRelatedInformation, DiagnosticSeverity, Position, Range};
use plist::Value;

use crate::crash_guard::with_crash_guard;
use crate::index::ClangIndex;
use crate::source::{cx_string, file_uri, location};

impl ClangIndex {
    pub fn diagnostics_for(&self, path: &Path) -> Result<Vec<Diagnostic>> {
        let units = self.units.lock().unwrap();
        let Some(unit) = units.get(path) else {
            return Ok(Vec::new());
        };
        let tu = unit.raw;
        let uri = file_uri(path);
        with_crash_guard(|| {
            let mut result = Vec::new();
            for i in 0..unsafe { clang_getNumDiagnostics(tu) } {
                let diag = unsafe { clang_getDiagnostic(tu, i) };
                let severity = match unsafe { clang_getDiagnosticSeverity(diag) } {
                    CXDiagnostic_Note => Some(DiagnosticSeverity::HINT),
                    CXDiagnostic_Warning => Some(DiagnosticSeverity::WARNING),
                    CXDiagnostic_Error | CXDiagnostic_Fatal => Some(DiagnosticSeverity::ERROR),
                    _ => None,
                };
                if let Some(severity) = severity {
                    let at = unsafe { clang_getDiagnosticLocation(diag) };
                    let message = cx_string(unsafe { clang_getDiagnosticSpelling(diag) });
                    let mut diagnostic = Diagnostic {
                        message,
                        severity: Some(severity),
                        source: Some("objc-lsp".into()),
                        ..Default::default()
                    };
                    if let Some(loc) = location(tu, at, at) {
                        if Some(&loc.uri) == uri.as_ref() {
                            diagnostic.range = loc.range;
                        } else {
                            diagnostic.related_information =
                                Some(vec![DiagnosticRelatedInformation {
                                    location: loc,
                                    message: diagnostic.message.clone(),
                                }]);
                        }
                    }
                    result.push(diagnostic);
                }
                unsafe { clang_disposeDiagnostic(diag) };
            }
            Ok(result)
        })
    }

    pub fn analyzer_diagnostics_for(
        &self,
        path: &Path,
        flags: &[String],
    ) -> Result<Vec<Diagnostic>> {
        analyze_saved_file(path, flags, &std::fs::read_to_string(path)?)
    }
}

/// Run the analyzer driver and read its structured findings. Ordinary compiler
/// diagnostics have already been published by the live translation unit.
pub fn analyze_saved_file(path: &Path, flags: &[String], text: &str) -> Result<Vec<Diagnostic>> {
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("xcrun");
        command.arg("clang");
        command
    };
    #[cfg(not(target_os = "macos"))]
    let mut command = Command::new("clang");
    let output = command
        .args(flags)
        .args([
            "--analyze",
            "-Xanalyzer",
            "-analyzer-output=plist",
            "-o",
            "-",
        ])
        .arg(path)
        .output()?;
    ensure!(
        output.status.success(),
        "clang --analyze failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = Value::from_reader_xml(Cursor::new(output.stdout))?;
    let report = report
        .as_dictionary()
        .ok_or_else(|| anyhow!("invalid analyzer report"))?;
    let files = report
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing analyzer files"))?;
    let findings = report
        .get("diagnostics")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing analyzer diagnostics"))?;
    let lines: Vec<_> = text.lines().collect();
    let mut result = Vec::new();
    for finding in findings.iter().filter_map(Value::as_dictionary) {
        let Some(at) = finding.get("location").and_then(Value::as_dictionary) else {
            continue;
        };
        let number = |name| {
            at.get(name)
                .and_then(Value::as_unsigned_integer)
                .and_then(|n| usize::try_from(n).ok())
        };
        let Some(name) = number("file")
            .and_then(|n| files.get(n))
            .and_then(Value::as_string)
        else {
            continue;
        };
        if Path::new(name) != path {
            continue;
        }
        let (Some(line), Some(col), Some(message)) = (
            number("line"),
            number("col"),
            finding.get("description").and_then(Value::as_string),
        ) else {
            continue;
        };
        let row = line.saturating_sub(1);
        let Some(text) = lines.get(row) else { continue };
        let pos = Position::new(
            row as u32,
            objc_syntax::text::utf16_column(text.as_bytes(), col.saturating_sub(1)),
        );
        result.push(Diagnostic {
            range: Range::new(pos, pos),
            severity: Some(DiagnosticSeverity::WARNING),
            message: message.to_owned(),
            source: Some("clang-analyzer".into()),
            ..Default::default()
        });
    }
    Ok(result)
}
