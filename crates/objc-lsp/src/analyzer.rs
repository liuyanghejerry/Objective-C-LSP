//! Run saves off the protocol thread; an edit, another save, or close
//! drops the document's ticket and invalidates queued or in-flight results.
use std::path::PathBuf;
use std::sync::Weak;

use crossbeam_channel::{unbounded, Receiver, Sender};
use lsp_types::{Diagnostic, Uri};

pub struct Job {
    pub uri: Uri,
    pub path: PathBuf,
    pub flags: Vec<String>,
    pub text: String,
    pub ticket: Weak<()>,
}

pub struct Report {
    pub uri: Uri,
    pub ticket: Weak<()>,
    pub diagnostics: Vec<Diagnostic>,
}

pub struct Analyzer {
    pub jobs: Sender<Job>,
    pub reports: Receiver<Report>,
}

impl Analyzer {
    pub fn new() -> Self {
        let (jobs, queue) = unbounded::<Job>();
        let (results, reports) = unbounded();
        std::thread::spawn(move || {
            for job in queue {
                if job.ticket.strong_count() == 0 {
                    continue;
                }
                match objc_semantic::diagnostics::analyze_saved_file(
                    &job.path, &job.flags, &job.text,
                ) {
                    Ok(diagnostics) => {
                        if results
                            .send(Report {
                                uri: job.uri,
                                ticket: job.ticket,
                                diagnostics,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!("Analyzer failed for {}: {error}", job.path.display())
                    }
                }
            }
        });
        Self { jobs, reports }
    }
}
