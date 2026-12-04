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
        Self::spawn(|job| {
            objc_semantic::diagnostics::analyze_saved_file(&job.path, &job.flags, &job.text)
        })
    }

    fn spawn(analyze: impl Fn(&Job) -> anyhow::Result<Vec<Diagnostic>> + Send + 'static) -> Self {
        let (jobs, queue) = unbounded::<Job>();
        let (results, reports) = unbounded();
        std::thread::spawn(move || {
            for job in queue {
                if job.ticket.strong_count() == 0 {
                    continue;
                }
                match analyze(&job) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn skips_expired_jobs_and_delivers_the_next_result_after_a_driver_error() {
        let (attempts, attempted) = unbounded();
        let analyzer = Analyzer::spawn(move |job| {
            attempts.send(job.text.clone()).unwrap();
            if job.text == "broken" {
                anyhow::bail!("clang failed");
            }
            Ok(vec![Diagnostic::new_simple(
                Default::default(),
                job.text.clone(),
            )])
        });
        let ticket = Arc::new(());
        let job = |text: &str, ticket| Job {
            uri: format!("file:///{text}.m").parse().unwrap(),
            path: PathBuf::from(format!("{text}.m")),
            flags: Vec::new(),
            text: text.into(),
            ticket,
        };
        analyzer.jobs.send(job("expired", Weak::new())).unwrap();
        analyzer
            .jobs
            .send(job("broken", Arc::downgrade(&ticket)))
            .unwrap();
        analyzer
            .jobs
            .send(job("latest", Arc::downgrade(&ticket)))
            .unwrap();
        drop(analyzer.jobs);

        let reports: Vec<_> = analyzer.reports.into_iter().collect();
        assert_eq!(
            attempted.try_iter().collect::<Vec<_>>(),
            ["broken", "latest"]
        );
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].uri.as_str(), "file:///latest.m");
        assert!(Weak::ptr_eq(&reports[0].ticket, &Arc::downgrade(&ticket)));
        assert_eq!(reports[0].diagnostics[0].message, "latest");
    }
}
