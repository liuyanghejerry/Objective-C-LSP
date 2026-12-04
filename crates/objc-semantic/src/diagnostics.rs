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
    parse_analyzer_report(path, text, &output.stdout)
}

fn parse_analyzer_report(path: &Path, text: &str, xml: &[u8]) -> Result<Vec<Diagnostic>> {
    let report = Value::from_reader_xml(Cursor::new(xml))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{span, write};

    #[test]
    fn attributes_unsaved_header_errors_and_discards_diagnostics_after_a_reparse() {
        let dir = tempfile::tempdir().unwrap();
        let header = write(dir.path(), "Value.h", "#define VALUE 1\n");
        let source = "#include \"Value.h\"\nint f(void) { return VALUE; }\n";
        let file = write(dir.path(), "Source.m", source);
        let index = ClangIndex::new().unwrap();
        let live_header = "/* 中文😀 */ static const int value = unknown;\n#define VALUE value\n";
        index
            .update_file(&file, &[], &[(&header, live_header)])
            .unwrap();
        let diagnostics = index.diagnostics_for(&file).unwrap();
        let error = diagnostics
            .iter()
            .find(|d| d.message.contains("unknown"))
            .unwrap();
        assert_eq!(error.severity, Some(DiagnosticSeverity::ERROR));
        let related = &error.related_information.as_ref().unwrap()[0];
        assert_eq!(related.location.uri, file_uri(&header).unwrap());
        assert_eq!(
            related.location.range.start,
            span(live_header, 0, "unknown").start
        );
        assert_eq!(index.dependents(&header), [file.clone()]);

        index.update_file(&file, &[], &[]).unwrap();
        assert!(index.diagnostics_for(&file).unwrap().is_empty());
        let changed = source.replace("VALUE", "TARGET_VALUE");
        index
            .update_file(&file, &["-DTARGET_VALUE=7".into()], &[(&file, &changed)])
            .unwrap();
        assert!(index.diagnostics_for(&file).unwrap().is_empty());
        index.dispose_file(&file);
        assert!(index.dependents(&header).is_empty());
    }

    #[test]
    fn analyzer_plist_keeps_findings_for_the_saved_file_and_maps_byte_columns() {
        let path = Path::new("/project/Source.m");
        let text = "int n;\r\n/* 中文😀 */  value = 2;\n";
        let byte_col = text.lines().nth(1).unwrap().find("value").unwrap() + 1;
        let finding = |file, line| {
            format!(
                "<dict><key>description</key><string>Dead store</string><key>location</key><dict>
             <key>file</key><integer>{file}</integer><key>line</key><integer>{line}</integer>
             <key>col</key><integer>{byte_col}</integer></dict></dict>"
            )
        };
        let report = format!("<plist version=\"1.0\"><dict>
            <key>files</key><array><string>/project/Source.m</string><string>/project/Header.h</string></array>
            <key>diagnostics</key><array>{}{}{}{}<dict/></array></dict></plist>",
            finding(0, 2), finding(1, 2), finding(99, 2), finding(0, 99));
        let diagnostics = parse_analyzer_report(path, text, report.as_bytes()).unwrap();
        assert_eq!(diagnostics.len(), 1);
        let finding = &diagnostics[0];
        let pos = span(text, 1, "value").start;
        assert_eq!(finding.range, Range::new(pos, pos));
        assert_eq!(finding.source.as_deref(), Some("clang-analyzer"));
        assert_eq!(finding.severity, Some(DiagnosticSeverity::WARNING));
        assert_eq!(finding.message, "Dead store");
        assert!(parse_analyzer_report(path, text, b"<plist><dict/></plist>").is_err());
    }
}
