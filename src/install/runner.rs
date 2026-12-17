//! Runs the installer's own script: steps, prefetching, overlapped tools and stand-ins.

use super::checksums::back_up_replaced;
use super::paths::{path_inside, path_key};
use super::scan::{archive_wanted, unpacked_size};
use super::scheduler::{disk_bytes, disk_room, early_left, fits, heavy_step, seek_room, step_need};
use super::touches::{cmd_may_find, cmd_words, exec_touches, extract_touches, has_word, kind_once, not_extracted_early, rtpatch_step, settled_beside, step_touches, steps_list, tool_kind, ToolKind, Touches};
use super::InstallOptions;

use crate::config::Config;
use crate::events::{self, Event, Sink};
use crate::extract::{self, Md5List, Options, Summary};
use crate::format::Archive;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};


/// Carries out the script's steps with arc-unpack's engine.
pub(super) struct ScriptRunner<'a> {
    pub(super) opts: &'a InstallOptions,
    pub(super) sink: &'a Sink,
    pub(super) state: Option<super::state::StateTracker>,
    pub(super) md5: Option<Arc<Md5List>>,
    pub(super) app: PathBuf,
    pub(super) summary: Summary,
    /// Codec configs imported from the script's arc.ini, by (path, content hash).
    pub(super) configs: Vec<(PathBuf, String, Config)>,
    pub(super) n: usize,
    pub(super) tmp: PathBuf,
    pub(super) prefetch: Vec<Prefetch>,
    /// Changes the script has made so far to each codec config, by lowercase file name.
    pub(super) changes: HashMap<String, usize>,
    /// Steps in the plan (0 if unknown).
    pub(super) steps_total: usize,
    /// Adding parts: game files an archive replaces are moved under here first.
    pub(super) backup: Option<PathBuf>,
    /// Programs the script started without waiting for them, by name.
    pub(super) background: Vec<(String, std::process::Child)>,
    /// Processes already tuned (see `exec`).
    pub(super) tuned: HashSet<u32>,
    /// Stand-ins for repack tools we know exactly (src/tools.rs): the stand-in program, the
    /// list of stand-ins and where the originals go. None: disabled or not found.
    pub(super) standins: Option<(PathBuf, PathBuf, PathBuf)>,
    /// Tool steps running beside the next steps (see `step_touches`), and which programs
    /// qualify, by path, size and time.
    pub(super) overlapped: Vec<Overlapped>,
    pub(super) safe_tools: HashMap<ToolFile, Option<ToolKind>>,
    /// Whether the disk under each volume a step ran on spins (`guard::seek_penalty`), by
    /// `guard::volume_of`'s name, asked once per volume (see `spins`).
    pub(super) spinning: HashMap<String, bool>,
    /// Each folder's volume (`guard::volume_of`), asked once per folder (see `volume`).
    pub(super) volumes: HashMap<PathBuf, Option<String>>,
    /// Game files RTPatch steps couldn't find on this PC, as they were before (see
    /// `note_unpatchable`).
    pub(super) unpatched: crate::rtpatch::Unpatched,
}

/// A program file as told apart for `ScriptRunner::safe_tools`: its path, size and time.
pub(super) type ToolFile = (PathBuf, (u64, Option<std::time::SystemTime>));

/// A step running beside the next steps: a tool, or the extraction of an archive an earlier step
/// made (see `overlap_extract`).
pub(super) struct Overlapped {
    n: usize,
    /// The tool and its arguments, or the archive (and no arguments).
    program: PathBuf,
    args: String,
    job: Job,
    cpu: Option<crate::perf::CpuJob>,
    started: std::time::Instant,
    /// The files and folders it touches (see `step_touches`).
    touches: Touches,
    /// What it may take in memory (`step_need`; u64::MAX if that isn't told).
    need: u64,
    /// What it may write (`disk_bytes`; u64::MAX if that isn't told), and on which volume: its
    /// working folder's (`guard::volume_of`; None if that isn't told).
    disk: u64,
    volume: Option<String>,
    /// Whether it reads or writes big files on a spinning disk (see `seek_room`).
    heavy: bool,
}

/// What runs for a step in flight.
pub(super) enum Job {
    Process(std::process::Child),
    /// `extract::run` on a thread of its own, stopped through `cancel`.
    Extract { handle: Option<std::thread::JoinHandle<Result<Summary>>>, cancel: Arc<AtomicBool> },
}

/// How long programs the script started without waiting may run on after the script ended.
pub(super) const BACKGROUND_GRACE: std::time::Duration = std::time::Duration::from_secs(300);

/// Removes queued failures for `archive` once the archive has succeeded (e.g. an early
/// extraction failed and the normal extraction later succeeded).
fn clear_failures_for(queue: &Arc<std::sync::Mutex<Vec<crate::extract::FailedTask>>>, archive: &Path) {
    let Some(name) = archive.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()) else { return };
    queue.lock().unwrap().retain(|t| {
        t.archive.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).as_deref() != Some(name.as_str())
    });
}

/// A repack archive the script will extract later, extracted early into a staging folder.
pub(super) struct Prefetch {
    pub(super) archive: PathBuf,
    pub(super) out: PathBuf,
    pub(super) base: Option<String>,
    /// The codec config it uses, relative to `{tmp}`, and its lowercase file name.
    pub(super) cfg_rel: PathBuf,
    pub(super) cfg_name: String,
    /// How many changes the script makes to that config before this step: the early
    /// extraction starts once the real run has made them all, so it uses the same config.
    pub(super) changes_before: usize,
    pub(super) stage: PathBuf,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) handle: Option<std::thread::JoinHandle<Result<Summary>>>,
    pub(super) used: bool,
    /// The programs its codecs run (worked out once its config is final).
    pub(super) programs: Option<Vec<PathBuf>>,
    /// The first of them still missing when it was last tried (unpacked by a later step).
    pub(super) missing: Option<PathBuf>,
    /// Moves its files in, in the archive's order, while a program started without waiting
    /// runs (see `take_prefetch`).
    pub(super) publish: Option<Arc<crate::publish::Publisher>>,
    /// What it unpacks to (`unpacked_size`): recorded when it starts, or looked at once before
    /// (see `ScriptRunner::early_bytes`).
    pub(super) bytes: Option<u64>,
}

/// The codec programs an archive's blocks run, given by a path (`xt\xtool.exe`, or absolute).
/// Scripts often unpack these into their temp folder in an early step; an early extraction
/// waits until they are there. Programs are resolved through the config's search folders (then
/// PATH); one that is not there yet keeps the path where it is expected to appear, including
/// bare names such as `awc.exe` unpacked into `{tmp}`.
pub(super) fn codec_programs(cfg: &Config, archive: &Path) -> Vec<PathBuf> {
    let Ok(a) = Archive::open(archive) else { return Vec::new() };
    let dirs = cfg.program_dirs();
    let mut out: Vec<PathBuf> = Vec::new();
    for b in &a.blocks {
        let Ok(stages) = cfg.resolve(&b.method) else { continue }; // unarc.dll's job, not ours
        for s in Config::flatten(&stages) {
            if let crate::config::Codec::External(e) = &s.codec {
                let p = match crate::programs::resolve_program(&e.argv[0], &dirs) {
                    Ok(p) => p,
                    Err(_) => crate::programs::primary_candidate(&e.argv[0], &dirs),
                };
                if !out.contains(&p) {
                    out.push(p);
                }
            }
        }
    }
    out
}

/// Staging folder for early extractions: next to the game folder (same drive, so moving the
/// files in is a rename) and outside it (the script never sees it).
pub(super) fn staging_dir(target: &Path) -> PathBuf {
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "game".into());
    target.with_file_name(format!("{name}.arc-unpack-staging"))
}

pub(super) fn is_batch(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
}

/// Exit codes that don't mean failure:
/// - fart.exe (FART 1.99b, FitGirl's find-and-replace) returns how many replacements it made;
///   only -1 to -4 are errors;
/// - FitGirl's buildNN.bat files end by deleting themselves, so cmd then fails to read the next
///   line and returns 1.
pub(super) fn benign_exit(program: &Path, code: i32) -> bool {
    let fart = program.file_name().is_some_and(|n| n.eq_ignore_ascii_case("fart.exe"));
    (fart && code >= 0) || (is_batch(program) && code == 1 && !program.exists())
}

/// Can the batch file `bat` (run in `dir`) change what an early extraction with codec config
/// `cfg_name` depends on: the config itself, or anything else in the temp folder `tmp` (codec
/// programs, CLS.ini)? Read with the run.exe lists it passes on. FitGirl's buildNN.bat files
/// only use `{tmp}\work\` (their tools and lists) and the game folder. Anything unclear counts
/// as yes: an unreadable file, another batch file, the config's name as a word, a path into
/// `{tmp}` outside `work\`, or running in `{tmp}` itself.
pub(super) fn batch_touches(bat: &Path, dir: &Path, cfg_name: &str, tmp: &Path) -> bool {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase().trim_end_matches('\\').to_string();
    let tmp_l = format!("{}\\", lower(tmp));
    let work = format!("{tmp_l}work\\");
    let dir_l = format!("{}\\", lower(dir));
    if dir_l.starts_with(&tmp_l) && !dir_l.starts_with(&work) {
        return true;
    }
    let read = |p: &Path| std::fs::read(p).ok().map(|b| b.iter().map(|&c| (c as char).to_ascii_lowercase()).collect::<String>());
    let Some(text) = read(bat) else { return true };
    let mut texts = vec![text.clone()];
    for line in text.lines().filter(|l| l.contains("run.exe")) {
        // "<tmp>\work\run.exe" " " <url> "<tmp>\work\fitgirl01.txt" 0: the list is the third
        // word after run.exe.
        let words = cmd_words(line);
        let Some(list) = words.iter().position(|w| w.ends_with("run.exe")).and_then(|i| words.get(i + 3)) else { return true };
        let list = Path::new(list);
        let list = if list.is_absolute() { list.to_path_buf() } else { dir.join(list) };
        match read(&list) {
            Some(t) => texts.push(t),
            None => return true,
        }
    }
    let own = bat.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    texts.iter().any(|t| {
        has_word(t, cfg_name)
            || t.match_indices(&tmp_l).any(|(i, _)| !t[i + tmp_l.len()..].starts_with("work\\"))
            || t.split(|c: char| c.is_whitespace() || "\"&|<>()".contains(c)).any(|w| {
                let name = w.rsplit(['\\', '/']).next().unwrap_or("");
                (name.ends_with(".bat") || name.ends_with(".cmd")) && name != own
            })
    })
}

/// The program an Exec step of the script starts for `program`, and its command line. As Inno's
/// Exec does, a batch file runs through cmd.exe: Windows' own, not the environment's ComSpec,
/// which a program of the user's can set (see `sysdirs`).
///
/// Every cmd.exe starts with /D: without it, cmd first runs the AutoRun commands in
/// HKCU\Software\Microsoft\Command Processor (`cmd /?`), which any program of the user's can
/// write without administrator rights. Set once, AutoRun would run as administrator in nearly
/// every install (the batch steps, and the script's `{cmd} /C` lines), also of a freshly
/// downloaded arc-unpack. /D turns off AutoRun only, and cmd treats the rest of the line as before
/// (its quotes too): what the step does is the same. The cmd.exe a repack's own programs or
/// batch files start themselves are theirs.
pub(super) fn exec_line(program: &Path, args: &str) -> (PathBuf, String) {
    if is_batch(program) {
        return (crate::sysdirs::cmd(), format!("/D /C \"\"{}\"{args}\"", program.display()));
    }
    let args = args.trim_start();
    // (`runnable` lets the script start no cmd.exe but Windows' own, by its {cmd} path; a
    // repack's own program by that name is no cmd.exe to give /D.)
    let line = if !crate::sysdirs::is_cmd(program) {
        args.to_string()
    } else if args.is_empty() {
        "/D".to_string()
    } else {
        format!("/D {args}")
    };
    (program.to_path_buf(), line)
}

/// The command that starts an Exec step's `program` (`exec_line`), with Windows' cmd.exe as
/// its ComSpec (`sysdirs::comspec`): the cmd.exe of a batch step or a `{cmd} /C` line starts
/// ComSpec's program for a FOR /F command and each side of a pipe, which one set in the user's
/// environment would make theirs, run as administrator. (`main` gives arc-unpack's own process
/// that value too; this holds also where arc-unpack is used as a library, as in its tests.)
pub(super) fn step_command(program: &Path, args: &str) -> std::process::Command {
    let (exe, line) = exec_line(program, args);
    let mut cmd = std::process::Command::new(exe);
    raw_arg(&mut cmd, &line);
    cmd.env("ComSpec", crate::sysdirs::comspec());
    cmd
}

/// What a step's program is told about the stand-ins (`tools::substitute`): their list (`map`,
/// None without stand-ins) and arc-unpack's program (`cli`, for the FreeArc ones,
/// `tools::freearc_extract`), each only from here. The stand-in runs the program named in
/// ARC_UNPACK_SELF as administrator: one inherited from the user's environment (HKCU\Environment,
/// which any program of the user's can set) would run on every later install of a repack with
/// FreeArc's unarc as a tool, also from a freshly downloaded arc-unpack.
pub(super) fn standin_env(cmd: &mut std::process::Command, map: Option<&Path>, cli: Option<PathBuf>) {
    cmd.env_remove(crate::tools::MAP_ENV).env_remove(crate::tools::SELF_ENV);
    if let Some(map) = map {
        cmd.env(crate::tools::MAP_ENV, map);
        if let Some(cli) = cli {
            cmd.env(crate::tools::SELF_ENV, cli);
        }
    }
}

/// arc-unpack's program for the FreeArc stand-ins: this one, arc-unpack.exe or the window, which
/// takes the stand-in's `extract` command line itself (`tools::extract_main`). Never one found
/// elsewhere: an arc-unpack.exe next to the window in Downloads came from somewhere else, and,
/// planted once, would run as administrator on every later install.
pub(super) fn cli_exe() -> Option<PathBuf> {
    cli_exe_for(std::env::current_exe().ok()?)
}

/// `cli_exe` for the program `me`: itself when it is arc-unpack.exe or the window (the
/// programs that take the stand-in's command line), else none; never a file next to it.
pub(super) fn cli_exe_for(me: PathBuf) -> Option<PathBuf> {
    let name = me.file_name()?.to_string_lossy().to_ascii_lowercase();
    ["arc-unpack.exe", "arc-unpack-gui.exe"].contains(&name.as_str()).then_some(me)
}

impl ScriptRunner<'_> {
    pub(super) fn config(&mut self, arc_ini: &Path) -> Result<Config> {
        let bytes = std::fs::read(arc_ini).with_context(|| format!("read {}", arc_ini.display()))?;
        let hash = sha1_smol::Sha1::from(&bytes).digest().to_string();
        if let Some((_, _, c)) = self.configs.iter().find(|(p, h, _)| p == arc_ini && *h == hash) {
            return Ok(c.clone());
        }
        let toml = crate::arcini::to_toml(arc_ini)?;
        let path = arc_ini.with_extension("arc-unpack.toml");
        std::fs::write(&path, toml)?;
        let mut cfg = Config::load(&path)?;
        // The script's `{tmp}` (arc.ini's folder) and the repack folder can both hold codec
        // tools; add them before caching so clones keep the same search folders.
        cfg.add_program_dir(&self.tmp);
        cfg.add_program_dir(&self.opts.repack_dir);
        self.configs.push((arc_ini.to_path_buf(), hash, cfg.clone()));
        Ok(cfg)
    }

    /// Extraction options for writing into `dest`; `final_out` is where the files end up (for
    /// MD5 list lookups, which are relative to the game folder).
    pub(super) fn options(&self, dest: PathBuf, final_out: Option<&Path>, cancel: Arc<AtomicBool>) -> Options {
        let prefix = final_out.and_then(|o| o.strip_prefix(&self.app).ok()).map(|rel| {
            if rel.as_os_str().is_empty() { String::new() } else { format!("{}\\", rel.display()) }
        });
        Options {
            out_dir: Some(dest),
            jobs: self.opts.jobs,
            writers: self.opts.writers,
            overwrite: true,
            skip_missing: false,
            tune: self.opts.tune,
            temp_dir: self.opts.cache_dir.join("tmp"),
            host_dir: self.opts.host_dir.clone(),
            stall_timeout: self.opts.stall_timeout,
            cancel,
            pause: self.opts.pause.clone(),
            heavy_jobs: self.opts.heavy_jobs,
            done_dir: None,
            md5: prefix.as_ref().and(self.md5.clone()),
            md5_prefix: prefix.unwrap_or_default(),
            first_job_started: None,
            publish: None,
            only_block: None,
            failed_tasks: Some(self.opts.failed_tasks.clone()),
        }
    }

    /// Starts every early extraction whose codec config is final by now, largest archive
    /// first: the longest one decides when the install ends, so it must get its memory-heavy
    /// slot before smaller archives take the slots.
    pub(super) fn start_prefetches(&mut self) {
        let mut ready: Vec<usize> = (0..self.prefetch.len())
            .filter(|&i| {
                let p = &self.prefetch[i];
                !(p.used || p.handle.is_some() || self.changes.get(&p.cfg_name).copied().unwrap_or(0) < p.changes_before)
            })
            .collect();
        let size = |p: &Prefetch| std::fs::metadata(&p.archive).map(|m| m.len()).unwrap_or(0);
        ready.sort_by_key(|&i| std::cmp::Reverse(size(&self.prefetch[i])));
        for i in ready {
            let p = &self.prefetch[i];
            if self.opts.cancel.load(Ordering::Relaxed) {
                return;
            }
            // Not while Windows is short of commit: the rest start at a later call (one runs
            // before and after every step). God of War III started 14 at once and ran out, and
            // its codecs failed to allocate or start, so five archives were decoded twice.
            let (_, total, commit) = crate::guard::memory_and_commit();
            if total > 0 && commit < (2u64 << 30).max(total / 8) {
                return;
            }
            if self.opts.max_archives > 0 {
                let active = self.prefetch.iter().filter(|p| p.handle.as_ref().is_some_and(|h| !h.is_finished())).count();
                if active >= self.opts.max_archives {
                    break;
                }
            }
            let (archive, stage, cfg_path) = (p.archive.clone(), p.stage.clone(), self.tmp.join(&p.cfg_rel));
            let (out, whole) = (p.out.clone(), p.base.is_none());
            if self.state.as_ref().is_some_and(|s| s.should_skip(&archive)) {
                self.prefetch[i].used = true;
                continue;
            }
            let cfg = match self.config(&cfg_path) {
                Ok(c) => c,
                Err(e) => {
                    events::warn(self.sink, format!("no early extraction of {}: {e:#}", archive.display()));
                    self.prefetch[i].used = true;
                    continue;
                }
            };
            // Its codec programs may still be unpacked by an earlier step: then try again later.
            let programs = self.prefetch[i].programs.get_or_insert_with(|| codec_programs(&cfg, &archive));
            let missing = programs.iter().find(|p| !p.is_file()).cloned();
            if missing.is_some() {
                self.prefetch[i].missing = missing;
                continue;
            }
            let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let opened = Archive::open(&archive).ok();
            if let Some(why) = opened.as_ref().and_then(|a| not_extracted_early(a, &cfg, &stage)) {
                events::info(self.sink, format!("{name}: not extracted early: {why}"));
                self.prefetch[i].used = true;
                continue;
            }
            let mut eopts = self.options(stage.clone(), whole.then_some(out.as_path()), self.prefetch[i].cancel.clone());
            let started = Arc::new(AtomicBool::new(false));
            eopts.first_job_started = Some(started.clone());
            let publish = opened.as_ref().map(|a| Arc::new(crate::publish::Publisher::new(a, &stage, &out, self.prefetch[i].base.as_deref())));
            eopts.publish = publish.clone();
            self.prefetch[i].publish = publish;
            // What it will write, from the archive opened here (for `early_bytes`; None if it
            // couldn't be: its thread tries again).
            self.prefetch[i].bytes = opened.as_ref().map(unpacked_size);
            let sink = self.sink.clone();
            events::info(self.sink, format!("{name}: extracting early (the script needs it later)"));
            let handle = std::thread::spawn(move || {
                std::fs::create_dir_all(&stage)?;
                std::fs::create_dir_all(&eopts.temp_dir)?;
                let a = match opened {
                    Some(a) => a,
                    None => Archive::open(&archive)?,
                };
                extract::run(vec![a], &cfg, &eopts, &sink)
            });
            // Let it pick its first job (and slot) before the next, smaller one starts.
            let waited = std::time::Instant::now();
            while !started.load(Ordering::Relaxed) && !handle.is_finished() && waited.elapsed() < std::time::Duration::from_secs(3) {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            self.prefetch[i].handle = Some(handle);
        }
    }

    /// The early extraction for this step, if there is one: waits for it and moves its files in.
    /// Returns None if there was none (or it failed), so the step extracts normally.
    pub(super) fn take_prefetch(&mut self, archive: &Path, out: &Path, base: Option<&str>) -> Result<Option<bool>> {
        let Some(i) = self.prefetch.iter().position(|p| !p.used && p.archive == archive && p.out == out && p.base.as_deref() == base)
        else {
            return Ok(None);
        };
        self.prefetch[i].used = true;
        let Some(handle) = self.prefetch[i].handle.take() else {
            // Say why, so a step that waits for a whole archive can be told apart in the log.
            let p = &self.prefetch[i];
            let made = self.changes.get(&p.cfg_name).copied().unwrap_or(0);
            let why = if made < p.changes_before {
                format!("{} had {made} of the {} changes made before this step", p.cfg_name, p.changes_before)
            } else if let Some(m) = &p.missing {
                format!("{} was unpacked only later", m.file_name().unwrap_or_default().to_string_lossy())
            } else {
                format!("{} got its last change just before this step", p.cfg_name)
            };
            let name = archive.file_name().unwrap_or_default().to_string_lossy();
            events::info(self.sink, format!("{name}: not extracted early: {why}"));
            return Ok(None);
        };
        let stage = self.prefetch[i].stage.clone();
        // A program the script started without waiting may watch for these files: they move in
        // as they complete, in the archive's order (src/publish.rs). Otherwise all at the end.
        // (One that has finished already moves in only if it succeeded, as below.)
        let watched = self.watched();
        let publish = self.prefetch[i].publish.clone().filter(|_| watched);
        if let Some(p) = &publish
            && !handle.is_finished()
        {
            p.arm();
        }
        while !handle.is_finished() {
            if self.opts.cancel.load(Ordering::Relaxed) {
                self.prefetch[i].cancel.store(true, Ordering::Relaxed);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let result = handle.join().map_err(|_| anyhow::anyhow!("early extraction crashed"))?;
        match result {
            Ok(s) if s.problems.is_empty() && !s.cancelled => {
                let part = match base {
                    Some(b) => stage.join(b.replace('/', "\\")),
                    None => stage.clone(),
                };
                let moved = match &publish {
                    // (Then what the archive's entries don't name: none, or what a codec left.)
                    Some(p) => p.finish().and_then(|()| if part.is_dir() { crate::publish::move_leftovers(&part, out) } else { Ok(()) }),
                    None if part.is_dir() => move_tree(&part, out),
                    None => Ok(()),
                };
                if let Err(e) = moved {
                    let _ = std::fs::remove_dir_all(&stage);
                    return Err(e);
                }
                let _ = std::fs::remove_dir_all(&stage);
                self.merge(s);
                if let Some(state) = &self.state
                    && let Some(name) = archive.file_name()
                {
                    state.mark_completed(&name.to_string_lossy());
                }
                clear_failures_for(&self.opts.failed_tasks, archive);
                Ok(Some(true))
            }
            Ok(_) if self.opts.cancel.load(Ordering::Relaxed) => {
                let _ = std::fs::remove_dir_all(&stage);
                bail!("cancelled")
            }
            other => {
                let why = match other {
                    Ok(s) => s.problems.join("; "),
                    Err(e) => format!("{e:#}"),
                };
                let _ = std::fs::remove_dir_all(&stage);
                // A codec that made no progress for the whole stall timeout would hang the same
                // way again: don't make the user wait for it twice.
                if why.contains("no progress for") {
                    bail!("{}: {why}", archive.display());
                }
                // Some of its files are in the game folder already, and the program watching for
                // them may be changing them: unpacking it again would undo that. (FreeArc stops.)
                if publish.as_ref().is_some_and(|p| p.moved()) {
                    bail!("{}: {why}", archive.display());
                }
                // The normal extraction below replaces this discarded attempt's error; keep
                // any failure queued only if that normal extraction fails too.
                clear_failures_for(&self.opts.failed_tasks, archive);
                events::warn(self.sink, format!("early extraction of {} failed ({why}); extracting again", archive.display()));
                Ok(None)
            }
        }
    }

    /// Stops early extractions the script never asked for and waits for them.
    pub(super) fn discard_prefetches(&mut self) {
        for p in &mut self.prefetch {
            p.cancel.store(true, Ordering::Relaxed);
        }
        for p in &mut self.prefetch {
            if let Some(h) = p.handle.take() {
                let _ = h.join();
            }
        }
    }

    /// Programs the script started without waiting: Setup leaves them running, but they work
    /// on the game's files (the script usually waits for them itself), so the install waits
    /// for them before the file check. Stopped at once when the script failed or the install
    /// was cancelled, and after `BACKGROUND_GRACE` otherwise.
    pub(super) fn finish_background(&mut self, failed: bool) {
        // Tool steps still running beside the script's last steps.
        if failed || self.opts.cancel.load(Ordering::Relaxed) {
            self.kill_overlapped();
        } else if let Err(e) = self.join_overlapped() {
            self.summary.problems.push(format!("{e:#}"));
        }
        let started = std::time::Instant::now();
        for (name, mut child) in std::mem::take(&mut self.background) {
            loop {
                if !matches!(child.try_wait(), Ok(None)) {
                    break;
                }
                let cancelled = self.opts.cancel.load(Ordering::Relaxed);
                if failed || cancelled || self.opts.pause.active_elapsed_since(started) > BACKGROUND_GRACE {
                    let _ = child.kill();
                    let _ = child.wait();
                    if !failed && !cancelled {
                        let note = format!("{name} (started without waiting) still ran {} s after the script ended: stopped it", BACKGROUND_GRACE.as_secs());
                        events::warn(self.sink, note.clone());
                        self.summary.notes.push(note);
                    }
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    /// Is a program the script started without waiting still running? It may be waiting for
    /// files the archives unpack: they then move in in the archive's order (src/publish.rs).
    pub(super) fn watched(&mut self) -> bool {
        self.background.iter_mut().any(|(_, c)| matches!(c.try_wait(), Ok(None)))
    }

    pub(super) fn merge(&mut self, s: Summary) {
        let sm = &mut self.summary;
        sm.files_ok += s.files_ok;
        sm.files_unverified += s.files_unverified;
        sm.bytes += s.bytes;
        sm.cancelled |= s.cancelled;
        sm.skipped += s.skipped;
        for a in s.completed_archives {
            if !sm.completed_archives.iter().any(|x| x.eq_ignore_ascii_case(&a)) {
                sm.completed_archives.push(a);
            }
        }
        sm.problems.extend(s.problems);
        sm.failures.extend(s.failures);
        for n in s.notes {
            if !sm.notes.contains(&n) {
                sm.notes.push(n);
            }
        }
    }

    pub(super) fn extract(&mut self, archive: &Path, out: &Path, arc_ini: &Path, base: Option<&str>) -> Result<bool> {
        // `--archives` only skips extracts into the game folder. Archives the script unpacks into
        // {tmp} (codec tools such as awc.exe) must still run, or the selected ones can't decode.
        let into_game = out == self.app || path_inside(out, &self.app);
        if into_game && !archive_wanted(archive, self.opts.only_archives.as_deref()) {
            let name = archive.file_name().unwrap_or_default().to_string_lossy();
            events::info(self.sink, format!("{name}: skipped (not in --archives)"));
            return Ok(true);
        }
        if into_game && self.state.as_ref().is_some_and(|s| s.should_skip(archive)) {
            let name = archive.file_name().unwrap_or_default().to_string_lossy();
            events::info(self.sink, format!("{name}: already completed and MD5-validated by an earlier run, skipping"));
            self.summary.skipped += 1;
            return Ok(true);
        }
        if let Some(ok) = self.take_prefetch(archive, out, base)? {
            return Ok(ok);
        }
        if !archive.is_file() {
            events::warn(self.sink, format!("{}: not found", archive.display()));
            return Ok(false);
        }
        let cfg = self.config(arc_ini)?;
        let a = Archive::open(archive)?;
        if let Some(root) = &self.backup {
            let stem = archive.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "part".into());
            let mut dir = root.join(&stem);
            for i in 2.. {
                if !dir.exists() {
                    break;
                }
                dir = root.join(format!("{stem}-{i}"));
            }
            let moved = back_up_replaced(&a, out, base, &self.app, &dir)?;
            if moved > 0 {
                self.summary.notes.push(format!("{moved} game files {stem} replaces were moved to {}", dir.display()));
            }
            if let Some(why) = &a.unlisted {
                let note = format!("{stem}: {why}, so the game files it replaces could not be backed up first");
                events::warn(self.sink, note.clone());
                self.summary.notes.push(note);
            }
        }
        // While a program the script started without waiting runs, game files go to a staging
        // folder next to the game folder and move in one by one, in the archive's order, as
        // FreeArc writes them (src/publish.rs). unarc.dll writes them in that order itself.
        // (Only into the game folder: the staging folder is on its drive, so a move is a rename.)
        let staged = (out == self.app || path_inside(out, &self.app)) && !extract::goes_to_unarc(&a, &cfg) && self.watched();
        let publish = staged
            .then(|| {
                let stage = staging_dir(&self.app).join(format!("step-{}", self.n));
                let _ = std::fs::remove_dir_all(&stage);
                match std::fs::create_dir_all(&stage) {
                    Ok(()) => Some((stage.clone(), Arc::new(crate::publish::Publisher::new(&a, &stage, out, base)))),
                    Err(e) => {
                        events::warn(self.sink, format!("can't create {} ({e}): unpacking straight into the game folder", stage.display()));
                        None
                    }
                }
            })
            .flatten();
        if let Some((_, p)) = &publish {
            p.arm();
        }
        // A part of the archive: extract everything next to the target, then move that part in.
        let stage = match &publish {
            Some((stage, _)) => Some(stage.clone()),
            None => base.map(|_| out.join(format!(".arc-unpack-part-{}", self.n))),
        };
        // Such a part (unarc.dll unpacks the whole archive) moves in in the archive's order
        // too while that program runs, all at the end: unarc reports no files on the way.
        let in_order = (publish.is_none() && base.is_some() && (out == self.app || path_inside(out, &self.app)) && self.watched())
            .then(|| stage.as_ref().map(|stage| crate::publish::Publisher::new(&a, stage, out, base)))
            .flatten();
        let dest = stage.clone().unwrap_or_else(|| out.to_path_buf());
        let mut eopts = self.options(dest, base.is_none().then_some(out), self.opts.cancel.clone());
        eopts.publish = publish.as_ref().map(|(_, p)| p.clone());
        std::fs::create_dir_all(&eopts.temp_dir)?;
        let s = extract::run(vec![a], &cfg, &eopts, self.sink)?;
        if let Some((stage, p)) = &publish {
            // After a failure the rest stays out, so a file there still means the ones before
            // it are complete.
            if s.problems.is_empty() && !s.cancelled {
                let part = match base {
                    Some(b) => stage.join(b.replace('/', "\\")),
                    None => stage.clone(),
                };
                let moved = p.finish().and_then(|()| if part.is_dir() { crate::publish::move_leftovers(&part, out) } else { Ok(()) });
                if let Err(e) = moved {
                    let _ = std::fs::remove_dir_all(stage);
                    return Err(e);
                }
            }
            let _ = std::fs::remove_dir_all(stage);
        } else if let (Some(stage), Some(base)) = (&stage, base) {
            let part = stage.join(base.replace('/', "\\"));
            match &in_order {
                Some(p) if s.problems.is_empty() && !s.cancelled => {
                    p.finish()?;
                    if part.is_dir() {
                        crate::publish::move_leftovers(&part, out)?;
                    }
                }
                Some(_) => {}
                None if part.is_dir() => move_tree(&part, out)?,
                None => {}
            }
            let _ = std::fs::remove_dir_all(stage);
        }
        let ok = s.problems.is_empty() && !s.cancelled;
        self.merge(s);
        if ok && into_game
            && let Some(state) = &self.state
            && let Some(name) = archive.file_name()
        {
            state.mark_completed(&name.to_string_lossy());
        }
        if ok {
            clear_failures_for(&self.opts.failed_tasks, archive);
        }
        Ok(ok)
    }

    /// ISRarExtract: unpacks a RAR archive with the installer's Unrar.dll, through the 32-bit
    /// helper (Unrar.dll is 32-bit, like unarc.dll).
    pub(super) fn unrar(&mut self, archive: &Path, out: &Path, unrar: &Path, password: &str) -> Result<bool> {
        if !unrar.is_file() {
            events::warn(self.sink, format!("{}: the installer has no Unrar.dll", archive.display()));
            return Ok(false);
        }
        let host = crate::stage::helper_exe(&["unarc-host-x86.exe"], &self.opts.host_dir)?;
        std::fs::create_dir_all(out)?;
        // (A trailing separator: Unrar.dll treats the destination as a folder.)
        let dest = format!("{}\\", out.display().to_string().trim_end_matches(['\\', '/']));
        let mut cmd = std::process::Command::new(&host);
        cmd.arg("--rar").arg(unrar).arg(archive).arg(&dest);
        if !password.is_empty() {
            cmd.arg(password);
        }
        cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        crate::stage::apply_child_flags(&mut cmd, self.opts.tune);
        if !self.opts.pause.wait_while_paused_cancelled(&self.opts.cancel) {
            bail!("cancelled");
        }
        let mut child = cmd.spawn().with_context(|| format!("start {}", host.display()))?;
        self.opts.pause.after_process_spawn(child.id());
        crate::perf::restrict_child(&child);
        let mut stdout_pipe = child.stdout.take().unwrap();
        let mut stderr_pipe = child.stderr.take().unwrap();
        let out_thread = std::thread::spawn(move || {
            use std::io::Read;
            let mut v = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut v);
            v
        });
        let err_thread = std::thread::spawn(move || {
            use std::io::Read;
            let mut v = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut v);
            v
        });
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if self.opts.pause.is_paused() {
                if !self.opts.pause.wait_while_paused_cancelled(&self.opts.cancel) {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("cancelled");
                }
                continue;
            }
            if self.opts.cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("cancelled");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let stdout = out_thread.join().unwrap_or_default();
        let stderr = err_thread.join().unwrap_or_default();
        let stdout = String::from_utf8_lossy(&stdout);
        let files = stdout.lines().filter(|l| l.starts_with("file ")).count();
        if !status.success() {
            let why = String::from_utf8_lossy(&stderr).trim().to_string();
            events::warn(self.sink, format!("unrar {}: {why}", archive.display()));
            return Ok(false);
        }
        let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        events::info(self.sink, format!("{name} (RAR): {files} files"));
        Ok(true)
    }

    /// IS7zipExtract: unpacks a 7z archive the way ISDone does (src/sevenz.rs). A failure is
    /// the call returning FALSE; the script decides what happens then.
    pub(super) fn seven_zip(&mut self, archive: &Path, out: &Path, password: &str) -> bool {
        let name = archive.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let started = std::time::Instant::now();
        match crate::sevenz::extract_paused(archive, out, (!password.is_empty()).then_some(password), &self.opts.cancel, &self.opts.pause) {
            Ok(r) => {
                let mb = r.bytes as f64 / 1e6;
                events::info(self.sink, format!("{name} (7z): {} files, {mb:.1} MB in {:.0}s", r.files, self.opts.pause.active_secs_since(started)));
                self.summary.problems.extend(r.problems);
                true
            }
            Err(e) => {
                events::warn(self.sink, format!("{name}: {e:#}"));
                false
            }
        }
    }

    pub(super) fn exec(&mut self, program: &Path, args: &str, dir: &Path, wait: bool) -> Result<bool> {
        if !wait {
            // Started now, as Setup does: it works on beside the next steps. Such a program
            // waits for a file an archive unpacks and then works on the files before it (GTA V's
            // build03.bat: z02.rpf, then z01.rpf; 007 First Light's w01.bat): while it runs,
            // archives move into the game folder in their own order (`watched`).
            // (It counts as changing configs at once: archives waiting for that start now.)
            let (now, after) = self.config_changes(program, args, dir);
            self.count_changes(now);
            self.count_changes(after);
            self.note_unpatchable(program, args, dir);
            let child = self.spawn(program, args, dir)?;
            let name = program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            self.background.push((name, child));
            return Ok(true);
        }
        // Archives that only waited for this step to settle their codec config start now, and
        // unpack while it runs (FitGirl's buildNN.bat files never touch it). Before it starts,
        // so they see only files earlier steps finished.
        let (now, after) = self.config_changes(program, args, dir);
        self.count_changes(now);
        self.start_prefetches();
        self.note_unpatchable(program, args, dir);
        let mut child = self.spawn(program, args, dir)?;
        // CPU time of the program and everything it starts (cmd.exe -> run.exe -> 32 tools):
        // shows whether a step is CPU-bound, single-threaded or waiting.
        let cpu = crate::perf::CpuJob::track(&child);
        let started = std::time::Instant::now();
        let mut stall = crate::guard::StallCheck::with_pause(self.opts.stall_timeout, self.opts.pause.clone());
        let mut next_look = started;
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if self.opts.pause.is_paused() {
                if !self.opts.pause.wait_while_paused_cancelled(&self.opts.cancel) {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!("cancelled");
                }
                continue;
            }
            if std::time::Instant::now() >= next_look {
                next_look = std::time::Instant::now() + std::time::Duration::from_millis(300);
                self.look_after_children();
            }
            if self.opts.cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                bail!("cancelled");
            }
            if stall.stalled() {
                // Named before stopping it: what still runs is the best hint at why.
                let running = crate::guard::running_programs().join(", ");
                let _ = child.kill();
                let name = program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                bail!(
                    "{name}{args} made no progress for {} s (nothing read or written; still running: {running}): stopped it",
                    stall.limit_secs()
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        self.count_changes(after);
        self.report_exit(program, args, status, cpu.as_ref(), started, None);
        // Like ISDone: a program that ran counts as done; the final MD5 check catches failures.
        Ok(true)
    }

    /// Before a step that runs RTPatch's applier: the game files its patch names that it can't
    /// find on this PC (see `rtpatch`), with their MD5s now, so that the final check can tell
    /// them from damaged files: a file it lists is explained there only if it is still exactly
    /// as it is now. (Steps that run beside others never run it: see `step_touches`.)
    pub(super) fn note_unpatchable(&mut self, program: &Path, args: &str, dir: &Path) {
        let Some((tool, patch)) = rtpatch_step(program, args, dir, crate::rtpatch::is_applier) else { return };
        let oem = crate::rtpatch::oem_code_page();
        let files = match crate::rtpatch::unfound_files(&patch, dir, oem) {
            Ok(f) => f,
            Err(e) => {
                events::warn(self.sink, format!("reading the names in {}: {e}", patch.display()));
                return;
            }
        };
        let mut named = Vec::new();
        for f in files {
            let (Ok(rel), Ok(md5)) = (f.strip_prefix(&self.app), extract::md5_of_file(&f)) else { continue };
            let rel = rel.to_string_lossy().into_owned();
            // (If two steps' patches name it, the first one's MD5 counts: a change in between is
            // left a problem.)
            self.unpatched.files.entry(extract::md5_key(&rel)).or_insert(md5);
            named.push(rel);
        }
        if named.is_empty() {
            return;
        }
        let name = tool.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.unpatched.oem = oem;
        if self.unpatched.applier.is_empty() {
            self.unpatched.applier = name.clone();
        }
        events::info(
            self.sink,
            format!(
                "{name} (RTPatch) will leave {} files as they are, as the repack's own installer does on this PC: its patch names \
                 them in code page {}, this PC reads them in its OEM code page {oem} ({})",
                named.len(),
                crate::rtpatch::PATCH_CODE_PAGE,
                named.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
            ),
        );
    }

    /// While programs run: the tools they start (through cmd.exe or the repack's own runner)
    /// get the codecs' tuning (above-normal priority, no power throttling, which would put a
    /// single-threaded tool on the slow cores), and error dialogs are closed. As during
    /// extraction.
    pub(super) fn look_after_children(&mut self) {
        if self.opts.tune && std::env::var_os("ARC_UNPACK_NO_DESCENDANT_TUNE").is_none() {
            crate::guard::tune_descendants(&mut self.tuned);
        }
        for m in crate::guard::dismiss_codec_dialogs() {
            let note = format!("error dialog (closed automatically): {m}");
            events::warn(self.sink, note.clone());
            self.summary.notes.push(note);
        }
    }

    /// Logs how a step's program did: its CPU use, and an exit code that means trouble.
    pub(super) fn report_exit(
        &mut self,
        program: &Path,
        args: &str,
        status: std::process::ExitStatus,
        cpu: Option<&crate::perf::CpuJob>,
        started: std::time::Instant,
        step: Option<usize>,
    ) {
        let name = program.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let wall = self.opts.pause.active_secs_since(started);
        if let Some(n) = step {
            // (The step's own line came when it started.)
            events::info(self.sink, format!("step {n} finished ({wall:.1}s)"));
        }
        if let Some(cpu) = cpu.and_then(|j| j.cpu_seconds())
            && wall >= 1.0
        {
            events::info(self.sink, format!("    {name}: {cpu:.0}s cpu / {wall:.0}s wall ({:.1} cores)", cpu / wall));
        }
        if !status.success() && !benign_exit(program, status.code().unwrap_or(-1)) {
            let note = format!("{name}{args}: exited with code {}", status.code().unwrap_or(-1));
            events::warn(self.sink, note.clone());
            self.summary.notes.push(note);
        }
    }

    /// What a waiting Exec step touches, if it may run beside the next steps (`step_touches`),
    /// and nothing that can change a codec config. Err says why it runs alone, after the steps
    /// in flight.
    pub(super) fn overlap_touches(&mut self, program: &Path, args: &str, dir: &Path) -> Result<Touches, String> {
        if std::env::var_os("ARC_UNPACK_NO_OVERLAP").is_some() {
            return Err("ARC_UNPACK_NO_OVERLAP is set".into());
        }
        let (now, after) = self.config_changes(program, args, dir);
        if !now.is_empty() || !after.is_empty() {
            return Err("it may change a codec config".into());
        }
        let stand_in = self.standins.as_ref().map(|s| (s.0.clone(), s.1.clone()));
        let in_flight = &self.overlapped;
        let known = &mut self.safe_tools;
        let t = step_touches(
            program,
            args,
            dir,
            &mut |tool: &Path| kind_once(known, tool, |p| tool_kind(p, stand_in.as_ref().map(|(p, m)| (p.as_path(), m.as_path())))),
            &|text: &str| cmd_may_find(text, dir, &|k: &str| in_flight.iter().any(|o| o.touches.may_change(k))),
        )?;
        settled_beside(&t, self.overlapped.iter().map(|o| (o.n, &o.touches)))?;
        Ok(t)
    }

    /// Starts a step that runs beside the next ones, once no step in flight changes what it
    /// touches or touches what it changes, fewer than one per CPU are running, what it and they
    /// may take in memory is free (`fits`), and what they may write fits on its disk
    /// (`disk_room`).
    pub(super) fn start_overlapped(&mut self, program: &Path, args: &str, dir: &Path, touches: Touches) -> Result<()> {
        let (need, disk, volume, heavy) = self.admit(dir, &touches, None)?;
        let child = self.spawn(program, args, dir)?;
        let cpu = crate::perf::CpuJob::track(&child);
        self.overlapped.push(Overlapped {
            n: self.n,
            program: program.to_path_buf(),
            args: args.to_string(),
            job: Job::Process(child),
            cpu,
            started: std::time::Instant::now(),
            touches,
            need,
            disk,
            volume,
            heavy,
        });
        Ok(())
    }

    /// Waits until a step touching `touches` in `dir` may start beside the steps in flight: none
    /// of them touches what it changes or changes what it touches, a CPU is free, and (with what
    /// they all may take) the spinning disk, memory and disk space allow it. What it may take
    /// in memory and write are told from `touches` (`step_need`, `disk_bytes`), or given in
    /// `told`. Returns those two, its volume and whether it is heavy (for its `Overlapped`).
    pub(super) fn admit(&mut self, dir: &Path, touches: &Touches, told: Option<(u64, u64)>) -> Result<(u64, u64, Option<String>, bool)> {
        let limit = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        // The steps in flight it meets, worked out once (a builder.exe step reads a thousand
        // files): no step starts meanwhile, and these only finish. Logged when it had to wait,
        // and for what: the .err then shows what kept steps apart.
        let blockers: Vec<(usize, String)> = self.overlapped.iter().filter_map(|o| Some((o.n, o.touches.conflict(touches)?))).collect();
        let ns: Vec<usize> = blockers.iter().map(|b| b.0).collect();
        let full = self.overlapped.len() >= limit;
        let waited = std::time::Instant::now();
        self.wait_overlapped(|r| r.overlapped.is_empty() || (r.overlapped.len() < limit && r.overlapped.iter().all(|o| !ns.contains(&o.n))))?;
        let secs = waited.elapsed().as_secs_f64();
        if let Some((_, path)) = blockers.first() {
            let file = path.rsplit('\\').next().unwrap_or(path);
            events::info(self.sink, format!("step {} waited {secs:.1}s for {} ({file})", self.n, steps_list(&ns)));
        } else if full && secs >= 0.1 {
            events::info(self.sink, format!("step {} waited {secs:.1}s for a free CPU ({limit} steps running)", self.n));
        }
        // What it may write, and where (for the disk below): told from its files now, as its
        // memory is. (A few metadata calls; each folder's volume is asked once.)
        let volume = self.volume(dir);
        let writes = match told {
            Some((_, bytes)) => bytes,
            None => disk_bytes(&touches.disk, &mut |p: &Path| self.volume(p)).unwrap_or(u64::MAX),
        };
        // On a spinning disk, one step with big files at a time (`seek_room`).
        let heavy = heavy_step(writes, || volume.as_deref().is_some_and(|v| self.spins(v)));
        let one_big = |r: &Self| seek_room(heavy, volume.as_deref(), r.overlapped.iter().map(|o| (o.volume.as_deref(), o.heavy)));
        if !one_big(self) {
            let ns: Vec<usize> = self.overlapped.iter().filter(|o| o.heavy && o.volume == volume).map(|o| o.n).collect();
            let waited = std::time::Instant::now();
            self.wait_overlapped(one_big)?;
            events::info(
                self.sink,
                format!(
                    "step {} waited {:.1}s for {} (one step with big files at a time on a spinning disk)",
                    self.n,
                    waited.elapsed().as_secs_f64(),
                    steps_list(&ns)
                ),
            );
        }
        // Then memory: copies of one tool may run one per CPU (12 x5.exe -s-2g in a row), so
        // a step starts beside others only while what they all may take is free. Told from
        // its files now, which no step in flight touches any more.
        let mine = match told {
            Some((bytes, _)) => bytes,
            None => step_need(&touches.memory).unwrap_or(u64::MAX),
        };
        let room = move |r: &Self| {
            let in_flight = r.overlapped.iter().fold(0u64, |a, o| a.saturating_add(o.need));
            let (free, total, commit) = crate::guard::memory_and_commit();
            r.overlapped.is_empty() || fits(free, commit, total, mine, in_flight)
        };
        if !room(self) {
            let ns: Vec<usize> = self.overlapped.iter().map(|o| o.n).collect();
            let theirs = self.overlapped.iter().fold(0u64, |a, o| a.saturating_add(o.need));
            let mb = |b: u64| if b == u64::MAX { "an amount not told".to_string() } else { format!("{} MB", b >> 20) };
            let waited = std::time::Instant::now();
            self.wait_overlapped(room)?;
            events::info(
                self.sink,
                format!(
                    "step {} waited {:.1}s for free memory (it may take {}, {} may take {})",
                    self.n,
                    waited.elapsed().as_secs_f64(),
                    mb(mine),
                    steps_list(&ns),
                    mb(theirs)
                ),
            );
        }
        // Then disk space: steps that ran one after another may now run side by side, so what
        // they write is on the disk at once. Batman: Arkham City's 41 `x.exe -f -d -s
        // "MoviesStereo\X.mpg" "MoviesStereo\X.usm.x" "MoviesStereo\X.usm"&&del ..&&del ..`
        // steps (3-43) ran one at a time until b53fdfb (they shared x.exe: one partly written
        // .usm of 0.72 GB at most), and one per CPU since (32 on this PC: about 4.6 GB of
        // partly written .usm files at the peak), while the preflight keeps only 1 GiB spare
        // beyond what the archives unpack to. On a disk with 1.5 GB to spare, which the original
        // installer and one step at a time fill fine, xdelta3 would fail mid-file, its && chain
        // stop, and the .usm stay cut. So a step starts beside others only while what it and
        // the steps in flight on its volume may write leaves `DISK_SPARE` free. With room to
        // spare nothing changes. Early extractions write beside the game folder meanwhile
        // (`staging_dir`, started after any step, and not short of room themselves): what they
        // may still write there counts as written, else the room this step was let in by would
        // be theirs later. (These, and free space, are asked only with steps in flight: without,
        // it starts anyway; the staging folder's volume only with early extractions to come.)
        let early = if self.overlapped.is_empty() { 0 } else { self.early_bytes() };
        let early = if early == 0 {
            0
        } else {
            let staging_folder = staging_dir(&self.app);
            let staging = self.volume(&staging_folder);
            if staging.is_none() || volume.is_none() || staging == volume { early } else { 0 }
        };
        let space = {
            let (dir, volume) = (dir.to_path_buf(), volume.clone());
            move |r: &Self| {
                r.overlapped.is_empty()
                    || disk_room(crate::guard::free_space(&dir), early, volume.as_deref(), writes, r.overlapped.iter().map(|o| (o.volume.as_deref(), o.disk)))
            }
        };
        if !space(self) {
            let there = |o: &Overlapped| o.volume.is_none() || volume.is_none() || o.volume == volume;
            let ns: Vec<usize> = self.overlapped.iter().filter(|&o| there(o)).map(|o| o.n).collect();
            let theirs = self.overlapped.iter().filter(|&o| there(o)).fold(0u64, |a, o| a.saturating_add(o.disk));
            let free = crate::guard::free_space(dir).unwrap_or(0);
            let mb = |b: u64| if b == u64::MAX { "an amount not told".to_string() } else { format!("{} MB", b >> 20) };
            let waited = std::time::Instant::now();
            self.wait_overlapped(&space)?;
            events::info(
                self.sink,
                format!(
                    "step {} waited {:.1}s for free disk space (it may write {}, {} may write {}, early extractions {} more, {} free)",
                    self.n,
                    waited.elapsed().as_secs_f64(),
                    mb(writes),
                    steps_list(&ns),
                    mb(theirs),
                    mb(early),
                    mb(free)
                ),
            );
        }
        Ok((mine, writes, volume, heavy))
    }

    /// What early extractions may still write (for `disk_room`): `early_left` of each one that
    /// hasn't finished, started or not (one not started yet may start beside the steps in
    /// flight: `start_prefetches` runs after each step starts). What it unpacks to is recorded by
    /// `start_prefetches` from the archive it opened; for one not started, its archive is opened
    /// here, once. One that won't run early (`used` with no files moved in) is extracted by its
    /// own step, which runs alone, after the steps in flight.
    pub(super) fn early_bytes(&mut self) -> u64 {
        let mut sum = 0u64;
        for p in self.prefetch.iter_mut() {
            if p.used || p.handle.as_ref().is_some_and(|h| h.is_finished()) {
                continue;
            }
            if p.bytes.is_none() {
                p.bytes = Archive::open(&p.archive).ok().map(|a| unpacked_size(&a));
            }
            let written = p.publish.as_ref().map_or(0, |w| w.written());
            sum = sum.saturating_add(early_left(p.bytes, p.handle.is_some(), written));
        }
        sum
    }

    /// The volume `folder` is on (`guard::volume_of`), asked once per folder: each call walks the
    /// path (GetVolumePathNameW) and asks the mount manager (GetVolumeNameForVolumeMountPointW),
    /// and the steps of a script run in a few folders, whose volumes don't change while it runs.
    pub(super) fn volume(&mut self, folder: &Path) -> Option<String> {
        if let Some(v) = self.volumes.get(folder) {
            return v.clone();
        }
        let v = crate::guard::volume_of(folder);
        self.volumes.insert(folder.to_path_buf(), v.clone());
        v
    }

    /// Whether the disk under `volume` spins (`guard::seek_penalty`), asked once per volume and
    /// logged when it does. When Windows doesn't say, it counts as not spinning: steps then run
    /// side by side as on an SSD, as they did before this was asked.
    pub(super) fn spins(&mut self, volume: &str) -> bool {
        if let Some(&s) = self.spinning.get(volume) {
            return s;
        }
        let s = crate::guard::seek_penalty(volume).unwrap_or(false);
        if s {
            events::info(self.sink, format!("{volume} is on a spinning disk: steps with big files there run one at a time"));
        }
        self.spinning.insert(volume.to_string(), s);
        s
    }

    /// Waits for every step in flight.
    pub(super) fn join_overlapped(&mut self) -> Result<()> {
        self.wait_overlapped(|r| r.overlapped.is_empty())
    }

    /// Waits for every step in flight before `what` runs alone, and logs it when there were
    /// any: how long, for which steps, and `why` it couldn't run beside them.
    pub(super) fn join_logged(&mut self, what: &str, why: &str) -> Result<()> {
        if self.overlapped.is_empty() {
            return Ok(());
        }
        let ns: Vec<usize> = self.overlapped.iter().map(|o| o.n).collect();
        let waited = std::time::Instant::now();
        self.join_overlapped()?;
        events::info(self.sink, format!("{what} waited {:.1}s for {} ({why})", waited.elapsed().as_secs_f64(), steps_list(&ns)));
        Ok(())
    }

    /// Reaps (and reports) finished steps in flight until `done` holds, looking after the running
    /// ones as `exec` does: tuning, error dialogs, cancel, and the stall check.
    pub(super) fn wait_overlapped(&mut self, done: impl Fn(&Self) -> bool) -> Result<()> {
        let mut stall = crate::guard::StallCheck::with_pause(self.opts.stall_timeout, self.opts.pause.clone());
        let mut next_look = std::time::Instant::now();
        loop {
            let mut i = 0;
            while i < self.overlapped.len() {
                match &mut self.overlapped[i].job {
                    Job::Process(child) => match child.try_wait()? {
                        Some(status) => {
                            let o = self.overlapped.remove(i);
                            self.report_exit(&o.program, &o.args, status, o.cpu.as_ref(), o.started, Some(o.n));
                        }
                        None => i += 1,
                    },
                    Job::Extract { handle, .. } if handle.as_ref().is_none_or(|h| h.is_finished()) => {
                        let done = handle.take().map(|h| h.join());
                        let o = self.overlapped.remove(i);
                        if let Err(e) = self.report_extract(&o, done) {
                            self.kill_overlapped();
                            return Err(e);
                        }
                    }
                    Job::Extract { .. } => i += 1,
                }
            }
            if done(self) {
                return Ok(());
            }
            if self.opts.pause.is_paused() {
                if !self.opts.pause.wait_while_paused_cancelled(&self.opts.cancel) {
                    self.kill_overlapped();
                    bail!("cancelled");
                }
                continue;
            }
            if std::time::Instant::now() >= next_look {
                next_look = std::time::Instant::now() + std::time::Duration::from_millis(300);
                self.look_after_children();
            }
            if self.opts.cancel.load(Ordering::Relaxed) {
                self.kill_overlapped();
                bail!("cancelled");
            }
            if stall.stalled() {
                let running = crate::guard::running_programs().join(", ");
                let steps: Vec<String> = self.overlapped.iter().map(|o| format!("step {}", o.n)).collect();
                self.kill_overlapped();
                bail!("{} made no progress for {} s (nothing read or written; still running: {running}): stopped them", steps.join(", "), stall.limit_secs());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Starts the extraction of `archive` into `out` beside the next steps, if it may: Ok(Err)
    /// says why it runs alone instead. Only for an archive the script made itself (not one from
    /// the repack folder: those are extracted early, `plan_prefetches`), whole, with no backup
    /// of the files it replaces and nothing the script started without waiting still running
    /// (both need it alone: `extract`). It waits for the steps in flight that may still change
    /// the archive or its config, then reads its file list: what it writes (`extract_touches`).
    /// The steps after it wait for it where they meet it, as for a tool step.
    pub(super) fn overlap_extract(&mut self, archive: &Path, out: &Path, arc_ini: &Path) -> Result<Result<(), String>> {
        if std::env::var_os("ARC_UNPACK_EXTRACT_ALONE").is_some() {
            return Ok(Err("ARC_UNPACK_EXTRACT_ALONE is set".into()));
        }
        // (Tools the script unpacks to {tmp} are swapped for stand-ins before each tool step,
        // `substitute_tools`: they must be complete by then.)
        if !(out == self.app || path_inside(out, &self.app)) {
            return Ok(Err("it unpacks outside the game folder".into()));
        }
        // Repack archives into the game folder always go through `extract` / early prefetch, never
        // beside other steps. Checking only `self.prefetch` is not enough: `--archives` drops the
        // ones it skips from that list, and those must not start here either.
        let repack = std::path::absolute(&self.opts.repack_dir).unwrap_or_else(|_| self.opts.repack_dir.clone());
        if path_inside(archive, &repack) || archive.starts_with(&repack) {
            return Ok(Err("it is a repack archive (extracted early, or not at all beside steps)".into()));
        }
        if !archive_wanted(archive, self.opts.only_archives.as_deref()) {
            return Ok(Err("not in --archives".into()));
        }
        if self.prefetch.iter().any(|p| p.archive == archive) {
            return Ok(Err("it is a repack archive (extracted early, or not at all beside steps)".into()));
        }
        if self.backup.is_some() {
            return Ok(Err("the game files it replaces are backed up first".into()));
        }
        if self.watched() {
            return Ok(Err("a program the script started without waiting is still running".into()));
        }
        let (Some(arc_key), Some(cfg_key)) = (path_key(archive), path_key(arc_ini)) else {
            return Ok(Err("its paths can't be compared".into()));
        };
        let ns: Vec<usize> = self.overlapped.iter().filter(|o| o.touches.may_change(&arc_key) || o.touches.may_change(&cfg_key)).map(|o| o.n).collect();
        if !ns.is_empty() {
            let waited = std::time::Instant::now();
            self.wait_overlapped(|r| r.overlapped.iter().all(|o| !ns.contains(&o.n)))?;
            let file = archive.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
            events::info(self.sink, format!("step {} waited {:.1}s for {} ({file})", self.n, waited.elapsed().as_secs_f64(), steps_list(&ns)));
        }
        if !archive.is_file() {
            return Ok(Err("its archive isn't there".into()));
        }
        let cfg = self.config(arc_ini)?;
        let a = match Archive::open(archive) {
            Ok(a) => a,
            Err(e) => return Ok(Err(format!("its archive can't be read ({e:#})"))),
        };
        if let Some(why) = &a.unlisted {
            return Ok(Err(format!("what it unpacks isn't known: {why}")));
        }
        let programs = codec_programs(&cfg, archive);
        let touches = match extract_touches(archive, arc_ini, &programs, out, a.entries.iter().map(|e| e.path.as_str())) {
            Ok(t) => t,
            Err(why) => return Ok(Err(why)),
        };
        // Its memory is the codecs', which the extraction itself waits for (src/guard.rs), as an
        // early extraction does: 0 here, and what it holds shows in the free memory steps see.
        let bytes = unpacked_size(&a);
        let (need, disk, volume, heavy) = self.admit(out, &touches, Some((0, bytes)))?;
        let cancel = Arc::new(AtomicBool::new(false));
        let eopts = self.options(out.to_path_buf(), Some(out), cancel.clone());
        std::fs::create_dir_all(&eopts.temp_dir)?;
        let sink = self.sink.clone();
        let handle = std::thread::spawn(move || extract::run(vec![a], &cfg, &eopts, &sink));
        self.overlapped.push(Overlapped {
            n: self.n,
            program: archive.to_path_buf(),
            args: String::new(),
            job: Job::Extract { handle: Some(handle), cancel },
            cpu: None,
            started: std::time::Instant::now(),
            touches,
            need,
            disk,
            volume,
            heavy,
        });
        Ok(Ok(()))
    }

    /// Logs how an extraction beside other steps did, and counts its files and problems as
    /// `extract` does; an error (or a thread that panicked) fails the install, as there.
    pub(super) fn report_extract(&mut self, o: &Overlapped, done: Option<std::thread::Result<Result<Summary>>>) -> Result<()> {
        let wall = self.opts.pause.active_secs_since(o.started);
        let s = match done {
            Some(Ok(r)) => r.with_context(|| format!("step {}: extract {}", o.n, o.program.display()))?,
            _ => bail!("step {}: the extraction of {} stopped unexpectedly", o.n, o.program.display()),
        };
        let ok = s.problems.is_empty() && !s.cancelled;
        events::info(self.sink, format!("step {} finished ({wall:.1}s){}", o.n, if ok { "" } else { " FAILED" }));
        self.merge(s);
        Ok(())
    }

    pub(super) fn kill_overlapped(&mut self) {
        for mut o in std::mem::take(&mut self.overlapped) {
            match &mut o.job {
                Job::Process(child) => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                Job::Extract { handle, cancel } => {
                    cancel.store(true, Ordering::Relaxed);
                    if let Some(h) = handle.take() {
                        let _ = h.join();
                    }
                }
            }
        }
    }

    /// Puts stand-ins in place of the known tools in the temporary folder (see src/tools.rs):
    /// before each program the script runs, as its archives may have unpacked new tools.
    pub(super) fn substitute_tools(&mut self) {
        let Some((program, map, originals)) = &self.standins else { return };
        match crate::tools::substitute(&self.tmp, program, originals, map) {
            Ok(done) => {
                for d in done {
                    events::info(self.sink, format!("using arc-unpack's own version of {d}"));
                }
            }
            Err(e) => events::warn(self.sink, format!("stand-in for a repack tool: {e:#}")),
        }
    }

    /// What the stand-ins did: how often they did the work themselves, and (with
    /// ARC_UNPACK_TOOL_VERIFY=1) how their output compared with the original tools'.
    pub(super) fn report_standins(&mut self) {
        let Some((_, map, _)) = &self.standins else { return };
        let log = std::fs::read_to_string(map.with_extension("log")).unwrap_or_default();
        let mut counts: BTreeMap<String, (usize, f64)> = BTreeMap::new();
        for l in log.lines() {
            let mut w = l.split_whitespace();
            if let (Some(role), Some("native"), Some(secs)) = (w.next(), w.next(), w.next().and_then(|x| x.parse::<f64>().ok())) {
                let c = counts.entry(role.to_string()).or_default();
                c.0 += 1;
                c.1 += secs;
            }
            if l.contains(" failed (") {
                events::warn(self.sink, format!("stand-in: {l}"));
            }
        }
        for (role, (n, secs)) in counts {
            events::info(self.sink, format!("arc-unpack's own {role}: {n} runs, {secs:.0} s in all"));
        }
        let verify = std::fs::read_to_string(map.with_extension("verify.log")).unwrap_or_default();
        let (mut same, mut different) = (0, 0);
        // One result per line normally; count every result on a line anyway (lines written by
        // several processes at once could merge).
        const VERDICTS: [&str; 5] = [": same (", ": DIFFERENT", ": ours FAILED", ": original wrote nothing", ": ours wrote nothing"];
        for l in verify.lines().filter(|l| !l.trim().is_empty()) {
            let results = VERDICTS.iter().map(|v| l.matches(v).count()).sum::<usize>().max(1);
            let ok = l.matches(VERDICTS[0]).count();
            same += ok;
            if ok < results {
                different += results - ok;
                events::warn(self.sink, format!("tool check: {l}"));
                self.summary.problems.push(format!("a stand-in's output differs from the original tool's: {l}"));
            }
        }
        if same + different > 0 {
            events::info(self.sink, format!("tool check: {same} of {} outputs identical to the original tools'", same + different));
        }
    }

    pub(super) fn spawn(&mut self, program: &Path, args: &str, dir: &Path) -> Result<std::process::Child> {
        if !self.opts.pause.wait_while_paused_cancelled(&self.opts.cancel) {
            bail!("cancelled");
        }
        let mut cmd = step_command(program, args);
        cmd.current_dir(dir).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        standin_env(&mut cmd, self.standins.as_ref().map(|(_, map, _)| map.as_path()), cli_exe());
        crate::stage::apply_child_flags(&mut cmd, self.opts.tune);
        let child = cmd.spawn().with_context(|| format!("start {}", program.display()))?;
        self.opts.pause.after_process_spawn(child.id());
        crate::perf::restrict_child(&child);
        Ok(child)
    }

    /// The codec configs (of early extractions) a step may change, split into those it can't
    /// really touch (counted as changed at once, so archives waiting for it can start while it
    /// runs) and those it may (counted once it has finished). Batch files are read to decide
    /// (`batch_touches`); any other program touches a config its command line names.
    pub(super) fn config_changes(&self, program: &Path, args: &str, dir: &Path) -> (Vec<String>, Vec<String>) {
        let names: HashSet<String> = self.prefetch.iter().map(|p| p.cfg_name.clone()).collect();
        let (mut now, mut after) = (Vec::new(), Vec::new());
        for n in names {
            if !exec_touches(program, args, &n) {
                continue;
            }
            if is_batch(program) && !batch_touches(program, dir, &n, &self.tmp) {
                now.push(n);
            } else {
                after.push(n);
            }
        }
        (now, after)
    }

    pub(super) fn count_changes(&mut self, names: Vec<String>) {
        for n in names {
            *self.changes.entry(n).or_default() += 1;
        }
    }
}

impl crate::setup_script::Runner for ScriptRunner<'_> {
    fn run(&mut self, step: &crate::setup_script::Step) -> Result<bool> {
        use crate::setup_script::Step;
        ensure!(!self.opts.cancel.load(Ordering::Relaxed), "cancelled");
        self.start_prefetches();
        self.n += 1;
        let total = self.steps_total.max(self.n);
        (self.sink)(Event::Step { index: self.n, total, label: step_label(step) });
        if matches!(step, Step::Exec { .. }) {
            self.substitute_tools();
        }
        // An archive an earlier step made (Call of Duty: Black Ops' 26 iw_XX.fgpack, each made by
        // builder.exe and extracted right after) extracts beside the next steps when nothing in
        // flight or to come meets it; else it runs alone, as before.
        let mut extract_alone = None;
        if let Step::Extract { archive, out, cfg, base: None } = step {
            match self.overlap_extract(archive, out, cfg)? {
                Ok(()) => {
                    events::info(self.sink, format!("step {}: {step} (runs beside the next steps)", self.n));
                    self.start_prefetches();
                    return Ok(true);
                }
                Err(why) => extract_alone = Some(why),
            }
        }
        let alone = match step {
            Step::Exec { program, args, dir, wait: true } => match self.overlap_touches(program, args, dir) {
                Ok(touches) => {
                    self.start_overlapped(program, args, dir, touches)?;
                    events::info(self.sink, format!("step {}: {step} (runs beside the next steps)", self.n));
                    self.start_prefetches();
                    return Ok(true);
                }
                Err(why) => why,
            },
            Step::Exec { wait: false, .. } => "the script doesn't wait for it".into(),
            Step::Extract { .. } => extract_alone.unwrap_or_else(|| "it unpacks part of an archive".into()),
            Step::Rar { .. } | Step::SevenZip { .. } => "it unpacks an archive".into(),
        };
        // Everything else runs alone, after the tool steps still running.
        self.join_logged(&format!("step {}", self.n), &format!("runs alone: {alone}"))?;
        let started = std::time::Instant::now();
        let ok = match step {
            Step::Extract { archive, out, cfg, base } => self.extract(archive, out, cfg, base.as_deref())?,
            Step::Exec { program, args, dir, wait } => self.exec(program, args, dir, *wait)?,
            Step::Rar { archive, out, unrar, password } => self.unrar(archive, out, unrar, password)?,
            Step::SevenZip { archive, out, password } => self.seven_zip(archive, out, password),
        };
        let secs = started.elapsed().as_secs_f64();
        events::info(self.sink, format!("step {}: {step} ({secs:.1}s){}", self.n, if ok { "" } else { " FAILED" }));
        self.start_prefetches();
        Ok(ok)
    }

    fn file_written(&mut self, path: &Path) {
        if let Some(name) = path.file_name() {
            *self.changes.entry(name.to_string_lossy().to_lowercase()).or_default() += 1;
        }
    }

    fn barrier(&mut self) -> Result<()> {
        self.join_logged(&format!("after step {}, the script", self.n), "it looks at files itself")
    }
}

/// A step in plain words, for the window.
/// What a `cmd /C ...` step that runs no program of the repack's does, from the first command
/// word in it (`if exist x del x` deletes): Far Cry 4's 55 copies and 48 mkdirs read as such, not
/// as hundreds of "Finishing up files". The same words for every file, so the window can group
/// a run of them.
pub(super) fn cmd_label(args: &str) -> &'static str {
    args.split(|c: char| c.is_whitespace() || matches!(c, '"' | '(' | ')' | '&' | '|'))
        .find_map(|t| match t.to_ascii_lowercase().as_str() {
            "copy" | "xcopy" | "robocopy" => Some("Copying files"),
            "move" => Some("Moving files"),
            "del" | "erase" => Some("Deleting files"),
            "ren" | "rename" => Some("Renaming files"),
            "mkdir" | "md" => Some("Making folders"),
            "rd" | "rmdir" => Some("Removing folders"),
            _ => None,
        })
        .unwrap_or("Finishing up files")
}

pub(super) fn step_label(step: &crate::setup_script::Step) -> String {
    use crate::setup_script::Step;
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match step {
        Step::Extract { archive, .. } | Step::Rar { archive, .. } | Step::SevenZip { archive, .. } => {
            format!("Unpacking {}", name(archive))
        }
        Step::Exec { program, args, .. } => {
            // `cmd /C tool.exe ...`: name the tool, not cmd.
            let tool = args
                .split(|c: char| c.is_whitespace() || c == '"')
                .find(|t| {
                    let t = t.to_ascii_lowercase();
                    t.ends_with(".exe") || t.ends_with(".bat") || t.ends_with(".cmd")
                })
                .map(|t| name(Path::new(t)))
                .filter(|_| name(program).eq_ignore_ascii_case("cmd.exe"))
                .unwrap_or_else(|| name(program));
            if tool.eq_ignore_ascii_case("cmd.exe") {
                cmd_label(args).to_string()
            } else {
                format!("Running the repack's tools ({tool})")
            }
        }
    }
}

#[cfg(windows)]
pub(super) fn raw_arg(cmd: &mut std::process::Command, args: &str) {
    use std::os::windows::process::CommandExt;
    if !args.is_empty() {
        cmd.raw_arg(args);
    }
}

#[cfg(not(windows))]
pub(super) fn raw_arg(cmd: &mut std::process::Command, args: &str) {
    cmd.args(args.split_whitespace());
}

/// Moves every file under `from` into `to` (same volume: renames), replacing existing ones.
pub(super) fn move_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let dst = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            move_tree(&e.path(), &dst)?;
        } else {
            std::fs::rename(e.path(), &dst).with_context(|| format!("move {} to {}", e.path().display(), dst.display()))?;
        }
    }
    Ok(())
}

