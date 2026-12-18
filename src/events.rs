//! Progress events. The engine reports what it is doing; the terminal progress bars and the
//! GUI window are both just listeners (a `Sink`).

use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

/// CPU used by one codec process over its lifetime.
#[derive(Debug, Clone)]
pub struct CodecCpu {
    pub label: String,
    pub cpu_secs: Option<f64>,
    pub wall_secs: f64,
}

impl CodecCpu {
    /// Average number of busy cores.
    pub fn cores(&self) -> Option<f64> {
        self.cpu_secs.map(|c| c / self.wall_secs.max(0.001))
    }
}

#[derive(Debug, Clone)]
pub enum Event {
    /// What is about to run.
    Plan { jobs: usize, compressed: u64, output: u64 },
    JobStarted { id: usize, label: String, method: String, compressed: u64, output: u64 },
    /// Compressed bytes this job has consumed so far.
    JobProgress { id: usize, done: u64 },
    /// Decoded bytes this job has produced so far. Steadier than input progress: some decoders
    /// read their whole input before producing anything.
    JobOutput { id: usize, done: u64 },
    JobFinished { id: usize, label: String, files: u64, output: u64, secs: f64, codecs: Vec<CodecCpu>, error: Option<String> },
    /// The installed-file check started: how many files it will hash and their total size.
    CheckStarted { files: usize, bytes: u64 },
    /// The installed-file check started hashing `path` (size in bytes) as check job `id`.
    CheckFile { id: usize, path: String, size: u64 },
    /// Bytes hashed so far for check job `id`.
    CheckFileProgress { id: usize, done: u64 },
    /// The installed-file check finished hashing check job `id`.
    CheckFileDone { id: usize },
    /// A new step of a multi-step operation (install), e.g. "Verifying archives".
    Phase { name: String },
    /// The compressed input of the whole install, known up front (script-driven installs).
    /// Later `Plan` events are then part of it, not additions.
    Total { compressed: u64, output: u64 },
    /// The install script started step `index` (1-based) of `total`, in plain words.
    Step { index: usize, total: usize, label: String },
    /// Status line: notes, warnings, dismissed codec dialogs.
    Message { level: Level, text: String },
}

pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;

pub fn null_sink() -> Sink {
    Arc::new(|_| {})
}

pub fn info(sink: &Sink, text: impl Into<String>) {
    sink(Event::Message { level: Level::Info, text: text.into() });
}

pub fn warn(sink: &Sink, text: impl Into<String>) {
    sink(Event::Message { level: Level::Warn, text: text.into() });
}

/// The step an install's log line reports as done (as `install.rs` words them), how long it took
/// and whether it failed: "step 31: run build01.bat (in …) (71.1s)", "… (71.1s) FAILED", or
/// "step 31 finished (71.1s)" for a step that ran beside the next ones. The window lists the
/// steps with their times from these.
pub fn step_done(text: &str) -> Option<(usize, f64, bool)> {
    let rest = text.strip_prefix("step ")?;
    let n = rest[..rest.find(|c: char| !c.is_ascii_digit())?].parse().ok()?;
    let (body, failed) = match text.strip_suffix(" FAILED") {
        Some(b) => (b, true),
        None => (text, false),
    };
    let secs = body.strip_suffix("s)")?.rsplit_once('(')?.1.parse().ok()?;
    Some((n, secs, failed))
}

#[cfg(test)]
mod tests {
    use super::step_done;

    #[test]
    fn step_done_reads_the_engines_step_lines() {
        assert_eq!(step_done(r"step 30: run run.exe (in C:\Games\Watch Dogs) (0.0s)"), Some((30, 0.0, false)));
        assert_eq!(step_done(r"step 31: run build01.bat (in C:\Games\Watch Dogs\temp) (71.1s)"), Some((31, 71.1, false)));
        assert_eq!(step_done("step 7: extract fg-02.bin (12.5s) FAILED"), Some((7, 12.5, true)));
        assert_eq!(step_done("step 12 finished (44.0s)"), Some((12, 44.0, false)));
        // Not an end: a start beside the next steps, a wait, other lines.
        assert_eq!(step_done(r"step 12: run x2.exe (in C:\g) (runs beside the next steps)"), None);
        assert_eq!(step_done("step 12 waited 2.0s for a free CPU (8 steps running)"), None);
        assert_eq!(step_done("    build01.bat: 813s cpu / 71s wall (11.4 cores)"), None);
    }
}
