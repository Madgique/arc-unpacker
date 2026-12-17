//! One-step install of a FreeArc-based repack folder:
//!   1. find the installer (`setup.exe`) and the FreeArc archives (by magic, not by name);
//!   2. optionally verify the archives against the repack's MD5 list;
//!   3. prepare the codecs once per installer (extract, fix CLS.ini, import arc.ini) in a cache;
//!   4. classify archives: codec tools (contain programs arc.ini needs) go into the codec
//!      folder, installer scripts are set aside for review, everything else is the game;
//!   5. extract the game into the target folder.
//! Nothing from the installer's own install script is run.

mod codecs;
mod checksums;
mod paths;
mod runner;
mod scan;
mod scheduler;
pub mod state;
mod touches;

#[cfg(test)]
mod tests;

pub use self::codecs::prepare_codecs;
pub use self::checksums::{english_or_neutral, find_installed, InstalledGame};
pub use self::scan::{archive_wanted, find_setup, install_need, needed_size, parse_archive_names, scan, scan_prepared};

use self::codecs::{no_links_below, fresh_dir};
use self::checksums::{verify_md5, md5_keys_on_disk, md5_list_from_setup, merge_part_lists, check_md5_list_paused, install_setup_files};
use self::runner::{ScriptRunner, staging_dir};
use self::scan::{unpacked_size, norm_path};
use self::touches::plan_prefetches;
use crate::config::Config;
use crate::events::{self, Event, Sink};
use crate::extract::{self, ExpectedMd5, Md5List, Options, Summary, human};
use crate::format::Archive;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Game files: extracted into the target folder.
    Game,
    /// Programs the codecs need (e.g. xtool folders): extracted into the codec folder first.
    CodecTools,
    /// Small archives of batch scripts the installer runs afterwards: set aside for review.
    Scripts,
}

impl Role {
    pub fn describe(self) -> &'static str {
        match self {
            Role::Game => "game files",
            Role::CodecTools => "codec tools",
            Role::Scripts => "installer scripts",
        }
    }
}

pub struct ScannedArchive {
    pub archive: Archive,
    pub role: Role,
    pub md5: Option<String>,
}

/// What's in a repack folder.
pub struct Scan {
    pub setup: Option<PathBuf>,
    pub archives: Vec<ScannedArchive>,
    pub md5_file: Option<PathBuf>,
    pub codec_dir: Option<PathBuf>,
}

impl Scan {
    pub fn game_bytes(&self) -> u64 {
        self.archives.iter().filter(|a| a.role == Role::Game).map(|a| unpacked_size(&a.archive)).sum()
    }
    pub fn compressed_bytes(&self) -> u64 {
        self.archives.iter().map(|a| a.archive.len).sum()
    }
}

pub struct InstallOptions {
    pub repack_dir: PathBuf,
    pub target_dir: PathBuf,
    /// Where prepared codecs and set-aside scripts are kept (default %LOCALAPPDATA%\arc-unpack).
    pub cache_dir: PathBuf,
    /// Use this codecs.toml instead of preparing codecs from setup.exe.
    pub config: Option<PathBuf>,
    pub verify_md5: bool,
    pub jobs: usize,
    pub heavy_jobs: usize,
    pub writers: usize,
    /// Maximum archives extracted/checked at the same time (0 = no extra limit beyond the
    /// memory-heavy slots and free commit).
    pub max_archives: usize,
    /// Process priority override for arc-unpack and all children (None = default tuned policy).
    pub priority: Option<crate::perf::Priority>,
    /// Optional CPU affinity mask inherited by children (None = all CPUs).
    pub cpu_affinity: Option<u64>,
    pub overwrite: bool,
    pub stall_timeout: u64,
    pub tune: bool,
    pub host_dir: PathBuf,
    pub cancel: Arc<AtomicBool>,
    /// Hot pause/resume control shared with the GUI and the extraction engine.
    pub pause: crate::pause::Pause,
    /// Set while the archive check runs to skip the rest of it; the install continues.
    pub skip_verify: Arc<AtomicBool>,
    /// Scan, prepare codecs and check space, but extract nothing.
    pub dry_run: bool,
    /// Run the installer's own install script (falls back to plain extraction if it can't).
    pub script: bool,
    /// Components to install (None: default selection plus downloaded optional parts).
    pub components: Option<Vec<String>>,
    /// After the game: install the runtimes it needs that this PC is missing (DirectX, Visual
    /// C++, ...), downloaded from the links the installer uses. See `runtimes`.
    pub runtimes: bool,
    /// Keep RAM use to about this many bytes (see `memlimit`). Callers also set `heavy_jobs` to 1.
    pub memory_limit: Option<u64>,
    /// Make the uninstaller: `uninstall.exe` in the game folder and an entry in Windows' list of
    /// installed apps (see `uninstall`).
    pub uninstaller: bool,
    /// After a successful install, create the installer's desktop shortcuts and Start menu
    /// entries.
    pub desktop_shortcut: bool,
    pub start_menu: bool,
    /// Only extract these archives (matched by file name, e.g. `fg-03.bin`). Other extract
    /// steps are skipped, so a stopped install can finish without unpacking archives that
    /// already succeeded. `None` = every archive the script names.
    pub only_archives: Option<Vec<String>>,
    /// Skip archives recorded as completed and MD5-validated in the destination's JSON state
    /// file (`.arc-unpack-state.json`) by an earlier install to the same folder.
    pub resume: bool,
    /// Shared queue of failed extraction tasks (with full execution context), for manual retry.
    pub failed_tasks: Arc<Mutex<Vec<extract::FailedTask>>>,
}

#[derive(Default)]
pub struct InstallReport {
    pub summary: Summary,
    pub codec_dir: PathBuf,
    /// Batch scripts from installer-script archives, for the user to review.
    pub scripts: Vec<PathBuf>,
    pub scripts_dir: Option<PathBuf>,
    pub md5_checked: usize,
    /// Files the installer itself puts in the game folder (launcher stubs, `_Redist`, MD5 list).
    pub setup_files: usize,
    /// Installed files that matched the repack's own MD5 list.
    pub files_md5: usize,
    /// Steps the installer's own script took (0 when it wasn't used).
    pub script_steps: usize,
    /// Desktop shortcuts the original installer would create (not created yet: see
    /// `setup_script::create_shortcuts`).
    pub shortcuts: Vec<crate::setup_script::Shortcut>,
    /// The installer's Start menu entries for this selection (made if `start_menu` is set).
    pub start_menu: Vec<crate::setup_script::Shortcut>,
    /// The shortcuts made (desktop and Start menu).
    pub shortcuts_made: Vec<PathBuf>,
    /// The uninstaller put in the game folder.
    pub uninstaller: Option<PathBuf>,
    /// The game's name and Start menu folder, as the installer gives them.
    pub app: Option<crate::inno::AppInfo>,
    /// Only parts were added to a game that was already installed.
    pub added_parts: bool,
    /// What happened to each runtime installed after the game (one line each).
    pub runtimes: Vec<String>,
}

pub fn default_cache_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("arc-unpack")
}

/// Keeps the requested CPU affinity applied for the duration of an install (some external
/// process managers can reset a process's affinity after it starts).
struct AffinityWatch {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl AffinityWatch {
    fn start(mask: u64, sink: Sink) -> AffinityWatch {
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::Builder::new()
            .name("cpu-affinity-watch".into())
            .spawn(move || {
                let mut warned = false;
                while !stop2.load(Ordering::Relaxed) {
                    if crate::perf::process_cpu_mask() != mask {
                        let _ = crate::perf::set_cpu_affinity(Some(mask));
                        if !warned {
                            warned = true;
                            events::warn(
                                &sink,
                                format!(
                                    "another program changed arc-unpack's CPU affinity (e.g. Process Lasso / ProcessGovernor): \
                                     keeping {} CPU(s) selected; check/disable its CPU-affinity rule for arc-unpack if the CPU \
                                     still uses all cores",
                                    mask.count_ones()
                                ),
                            );
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(200));
                }
            })
            .ok();
        AffinityWatch { stop, handle }
    }
}

impl Drop for AffinityWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_role(
    archives: &[&ScannedArchive],
    cfg: &Config,
    out: &Path,
    overwrite: bool,
    opts: &InstallOptions,
    done_dir: Option<PathBuf>,
    md5: Option<Arc<Md5List>>,
    sink: &Sink,
) -> Result<Summary> {
    if archives.is_empty() {
        return Ok(Summary::default());
    }
    let reopened: Vec<Archive> = archives.iter().map(|a| Archive::open(&a.archive.path)).collect::<Result<_>>()?;
    let eopts = Options {
        out_dir: Some(out.to_path_buf()),
        jobs: opts.jobs,
        writers: opts.writers,
        overwrite,
        skip_missing: false,
        tune: opts.tune,
        temp_dir: opts.cache_dir.join("tmp"),
        host_dir: opts.host_dir.clone(),
        stall_timeout: opts.stall_timeout,
        cancel: opts.cancel.clone(),
        pause: opts.pause.clone(),
        heavy_jobs: opts.heavy_jobs,
        done_dir,
        md5,
        md5_prefix: String::new(),
        first_job_started: None,
        publish: None,
        only_block: None,
        failed_tasks: Some(opts.failed_tasks.clone()),
    };
    std::fs::create_dir_all(&eopts.temp_dir)?;
    extract::run(reopened, cfg, &eopts, sink)
}

/// Installs a repack into `opts.target_dir` (see `install_game`), then makes the shortcuts and
/// the uninstaller.
pub fn install(opts: &InstallOptions, sink: &Sink) -> Result<InstallReport> {
    crate::perf::set_priority(opts.priority);
    let _affinity_watch = match opts.cpu_affinity {
        Some(mask) => {
            ensure!(crate::perf::set_cpu_affinity(Some(mask)), "Windows rejected the CPU selection {mask:#x}");
            Some(AffinityWatch::start(mask, sink.clone()))
        }
        None => None,
    };
    let target = std::path::absolute(&opts.target_dir).unwrap_or_else(|_| opts.target_dir.clone());
    // What the folder holds already: the uninstaller removes only what the install adds.
    let before = (opts.uninstaller && !opts.dry_run).then(|| crate::uninstall::before_install(&target, &opts.cache_dir));
    let mut report = install_game(opts, sink)?;
    if opts.dry_run || report.summary.cancelled {
        return Ok(report);
    }
    let app = report.app.clone().unwrap_or_default();
    let name = app.display_name().unwrap_or_else(|| target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Game".into()));
    let mut made = Vec::new();
    let mut made_dirs = Vec::new();
    if report.summary.problems.is_empty() && !report.added_parts {
        if opts.desktop_shortcut && !report.shortcuts.is_empty() {
            match crate::setup_script::create_desktop_shortcuts(&report.shortcuts) {
                Ok(links) => made.extend(links),
                Err(e) => report.summary.problems.push(format!("the desktop shortcut: {e:#}")),
            }
        }
        if opts.start_menu && !report.start_menu.is_empty() {
            let group = Some(app.group.trim()).filter(|g| !g.is_empty() && !g.contains('{')).map_or_else(|| name.clone(), str::to_string);
            match crate::setup_script::create_start_menu_shortcuts(&group, &report.start_menu) {
                Ok((links, dirs)) => {
                    made.extend(links);
                    made_dirs = dirs;
                }
                Err(e) => report.summary.problems.push(format!("the Start menu entry: {e:#}")),
            }
        }
    }
    report.shortcuts_made = made.clone();
    // When parts are added to a game installed some other way (FitGirl's own installer), that
    // game's own uninstaller is left as it is.
    if let Some(before) = before
        && (!report.added_parts || target.join(crate::uninstall::LIST).is_file())
    {
        let icon = app
            .uninstall_icon
            .strip_prefix("{app}")
            .map(|rest| target.join(rest.trim_start_matches('\\')))
            .filter(|p| p.is_file())
            .or_else(|| report.shortcuts.iter().chain(&report.start_menu).map(|s| s.target.clone()).next());
        let details = crate::uninstall::Details { name, publisher: app.publisher.clone(), version: app.version.clone(), icon };
        let made_uninstaller = crate::helpers::find(&[crate::uninstall::PROGRAM], &opts.host_dir)
            .and_then(|program| crate::uninstall::create(&target, &before, &details, &made, &made_dirs, &program, true));
        match made_uninstaller {
            Ok(notes) => {
                report.summary.notes.extend(notes);
                report.uninstaller = Some(target.join(crate::uninstall::EXE));
                crate::uninstall::forget_before(&target, &opts.cache_dir);
            }
            Err(e) => report.summary.problems.push(format!("the uninstaller: {e:#}")),
        }
    }
    Ok(report)
}

/// The install itself.
fn install_game(opts: &InstallOptions, sink: &Sink) -> Result<InstallReport> {
    sink(Event::Phase { name: "Scanning".into() });
    let first = scan(&opts.repack_dir, None)?;
    // Preferred: run the installer's own install script (exact result, any post-processing).
    if opts.script
        && opts.config.is_none()
        && let Some(setup) = &first.setup
    {
        let usable = crate::inno::Setup::open(setup).and_then(|inno| {
            ensure!(!inno.code.is_empty(), "the installer has no install script");
            let script = crate::pascal::Script::load(&inno.code)?;
            ensure!(script.find("CURSTEPCHANGED").is_some(), "the installer's script has no install procedure");
            Ok((inno, script))
        });
        match usable {
            Ok((inno, script)) => return install_scripted(opts, &first, setup, &inno, &script, sink),
            Err(e) => events::warn(sink, format!("can't run the installer's own script ({e:#}); extracting the archives directly")),
        }
    }
    let config_path = match &opts.config {
        Some(c) => c.clone(),
        None => {
            sink(Event::Phase { name: "Preparing codecs".into() });
            let setup = first.setup.as_deref().context("no Inno Setup installer (setup.exe) found in the repack folder")?;
            prepare_codecs(setup, &opts.cache_dir, sink)?
        }
    };
    let mut cfg = Config::load(&config_path)?;
    cfg.add_program_dir(&opts.repack_dir);
    let scan = scan(&opts.repack_dir, Some(&cfg))?;
    for a in &scan.archives {
        match &a.archive.unlisted {
            // (So it is taken for game files: its contents are known only once unarc.dll runs.)
            Some(why) => events::info(sink, format!("{}: {}, {why}; taken as {}", a.archive.name(), human(a.archive.len), a.role.describe())),
            None => events::info(
                sink,
                format!("{}: {} → {}, {}", a.archive.name(), human(a.archive.len), human(a.archive.total_size()), a.role.describe()),
            ),
        }
    }

    let only = opts.only_archives.as_deref();
    if let Some(names) = only {
        ensure!(
            scan.archives.iter().any(|a| archive_wanted(&a.archive.path, Some(names))),
            "none of --archives matched a repack archive: {}",
            names.join(", ")
        );
        events::info(
            sink,
            format!(
                "only unpacking {}: other game archives are skipped",
                names.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")
            ),
        );
    }
    let (need, _) = install_need(&scan, None, only, Some(&opts.target_dir));
    if let Some(free) = crate::guard::free_space(&opts.target_dir) {
        ensure!(
            free > need + (1 << 30),
            "not enough space on the target drive: need {}, {} free",
            human(need),
            human(free)
        );
    }

    if opts.dry_run {
        events::info(sink, format!("would install {} of game files into {}", human(need), opts.target_dir.display()));
        return Ok(InstallReport {
            summary: Summary::default(),
            codec_dir: cfg.codec_dir(),
            scripts: Vec::new(),
            scripts_dir: None,
            md5_checked: 0,
            setup_files: 0,
            files_md5: 0,
            script_steps: 0,
            shortcuts: Vec::new(),
            ..Default::default()
        });
    }

    let tracker = state::StateTracker::new(&opts.target_dir, opts.resume, &scan);
    let skippable = tracker.skippable_names();
    if opts.resume && !skippable.is_empty() {
        events::info(sink, format!("resume: {} archive(s) already completed and MD5-validated in this folder; skipping them", skippable.len()));
    }
    let mut md5_checked = 0;
    if opts.verify_md5 {
        sink(Event::Phase { name: "Verifying archives".into() });
        let verified = tracker.verified_handle();
        md5_checked = verify_md5(
            &scan,
            None,
            &opts.cancel,
            &opts.skip_verify,
            &opts.pause,
            opts.max_archives,
            Some(&skippable),
            Some(verified.as_ref()),
            sink,
        )?;
    }

    let by_role = |r: Role| scan.archives.iter().filter(|a| a.role == r).collect::<Vec<_>>();
    let codec_dir = cfg.codec_dir();

    let tools = by_role(Role::CodecTools);
    // (Taken out of the codec cache again when the install ends, whichever way it ends.)
    let _tools_in_cache = opts.config.is_none().then(|| CodecTools::new(&opts.cache_dir, &codec_dir, &tools));
    if !tools.is_empty() {
        sink(Event::Phase { name: "Extracting codec tools".into() });
        let s = run_role(&tools, &cfg, &codec_dir, true, opts, None, None, sink)?;
        ensure!(s.problems.is_empty() && !s.cancelled, "codec tools failed: {}", s.problems.join("; "));
    }

    let mut scripts = Vec::new();
    let mut scripts_dir = None;
    let script_archives = by_role(Role::Scripts);
    if !script_archives.is_empty() {
        sink(Event::Phase { name: "Setting aside installer scripts".into() });
        let dir = opts.cache_dir.join("scripts").join(opts.repack_dir.file_name().unwrap_or_default());
        let s = run_role(&script_archives, &cfg, &dir, true, opts, None, None, sink)?;
        if !s.problems.is_empty() {
            events::warn(sink, format!("installer scripts: {}", s.problems.join("; ")));
        }
        for a in &script_archives {
            for e in a.archive.entries.iter().filter(|e| !e.is_dir) {
                let p = e.path.to_ascii_lowercase();
                if p.ends_with(".bat") || p.ends_with(".cmd") {
                    scripts.push(dir.join(&e.path));
                }
            }
        }
        scripts_dir = Some(dir);
    }

    sink(Event::Phase { name: "Installing game files".into() });
    std::fs::create_dir_all(&opts.target_dir)?;
    // Resume: finished archives leave a marker per target folder; a retry skips them and
    // overwrites whatever the failed one left half-written.
    let target_key = sha1_smol::Sha1::from(opts.target_dir.to_string_lossy().to_lowercase()).digest().to_string();
    let done_dir = opts.cache_dir.join("progress").join(&target_key[..12]);
    let resuming = std::fs::read_dir(&done_dir).map(|mut d| d.next().is_some()).unwrap_or(false);
    if resuming {
        events::info(sink, "resuming an earlier install into this folder: finished archives are skipped");
    }
    let overwrite = opts.overwrite || resuming;

    // setup.exe carries a few files of its own for the game folder, and usually the repack's
    // list of installed-file MD5s: with it, every listed file is checked while it is written,
    // which replaces the installer's separate "verify files" pass.
    let inno = first.setup.as_ref().and_then(|s| match crate::inno::Setup::open(s) {
        Ok(i) => Some(i),
        Err(e) => {
            events::warn(sink, format!("can't read {}: {e:#}", s.display()));
            None
        }
    });
    let md5 = inno
        .as_ref()
        .and_then(|i| match md5_list_from_setup(i, None) {
            Ok(l) => l,
            Err(e) => {
                events::warn(sink, format!("installed-file MD5 list: {e:#}"));
                None
            }
        })
        .map(Arc::new);
    if let Some(l) = &md5 {
        events::info(sink, format!("{} files will be checked against the repack's MD5 list as they are written", l.len()));
    }

    let game_wanted: Vec<&ScannedArchive> = by_role(Role::Game)
        .into_iter()
        .filter(|a| archive_wanted(&a.archive.path, opts.only_archives.as_deref()))
        .collect();
    let mut skipped_archives = 0u64;
    let mut game = Vec::new();
    for a in &game_wanted {
        let name = a.archive.name();
        if opts.resume && skippable.contains(&name.to_ascii_lowercase()) {
            events::info(sink, format!("{name}: already completed and MD5-validated by an earlier run, skipping"));
            skipped_archives += 1;
        } else {
            game.push(*a);
        }
    }
    let mut summary = match run_role(&game, &cfg, &opts.target_dir, overwrite, opts, Some(done_dir), md5.clone(), sink) {
        Ok(s) => s,
        Err(e) if e.downcast_ref::<extract::MissingDecoders>().is_some() => {
            // Keep the final report (and GUI summary) even when validation stops the game
            // extraction before a single block ran; the problem names the missing programs and
            // every path searched.
            Summary { problems: vec![format!("{e:#}")], ..Default::default() }
        }
        Err(e) => return Err(e),
    };
    summary.skipped += skipped_archives;
    for name in &summary.completed_archives {
        tracker.mark_completed(name);
    }
    tracker.finalize();
    let mut setup_files = 0;
    if !summary.cancelled
        && let Some(inno) = &inno
    {
        match install_setup_files(inno, &opts.target_dir, sink, None, false) {
            Ok(n) => setup_files = n,
            Err(e) => summary.problems.push(format!("files from setup.exe: {e:#}")),
        }
    }
    let mut files_md5 = 0;
    if !summary.cancelled
        && let Some(list) = &md5
    {
        sink(Event::Phase { name: "Checking files".into() });
        let in_archives = files_in_archives(&game);
        let entries: Vec<(&String, &ExpectedMd5)> = list.iter().collect();
        let check = check_md5_list_paused(&entries, &opts.target_dir, in_archives.as_ref(), None, &opts.cancel, &opts.pause);
        if check.after > 0 {
            events::info(sink, format!("{} files written by unarc.dll or an earlier run were hashed afterwards", check.after));
        }
        files_md5 = check.ok;
        summary.problems.extend(check.problems);
        summary.notes.extend(check.notes);
    }
    sink(Event::Phase { name: if summary.cancelled { "Cancelled".into() } else { "Done".into() } });
    Ok(InstallReport {
        summary,
        codec_dir,
        scripts,
        scripts_dir,
        md5_checked,
        setup_files,
        files_md5,
        script_steps: 0,
        app: inno.as_ref().map(|i| i.app.clone()),
        ..Default::default()
    })
}

/// The files codec-tool archives (`Role::CodecTools`) put in the codec cache, removed again
/// when this is dropped, at the end of the install. They come from the repack's archives on
/// every install, so nothing is lost; left there, they would be files that aren't setup.exe's
/// to the next install's check of the cache (`check_codec_cache`), which would extract the
/// installer again every time, not only the first time.
struct CodecTools {
    /// arc-unpack's cache folder (`--cache-dir`), which holds the codec folder `dir`.
    cache_dir: PathBuf,
    dir: PathBuf,
    files: Vec<PathBuf>,
}

impl CodecTools {
    fn new(cache_dir: &Path, dir: &Path, archives: &[&ScannedArchive]) -> CodecTools {
        let entries = archives.iter().flat_map(|a| a.archive.entries.iter().filter(|e| !e.is_dir));
        let files = entries.filter_map(|e| extract::safe_join(dir, &e.path).ok()).collect();
        CodecTools { cache_dir: cache_dir.to_path_buf(), dir: dir.to_path_buf(), files }
    }
}

impl Drop for CodecTools {
    fn drop(&mut self) {
        let mut dirs = BTreeSet::new();
        for f in &self.files {
            // Never through a link a program of the user's made in the cache meanwhile, on the
            // way to the codec folder too: once the install's last codec has exited, nothing
            // holds codecs\<key> open, and a junction put in its place (or in `setup`'s) would
            // lead these deletes, as administrator, to the files of the same names elsewhere.
            if f.starts_with(&self.cache_dir) && no_links_below(&self.cache_dir, f).is_ok() {
                let _ = std::fs::remove_file(f);
                dirs.extend(f.ancestors().skip(1).take_while(|d| d.starts_with(&self.dir) && *d != self.dir).map(Path::to_path_buf));
            }
        }
        // The folders they made, deepest first, when nothing else is left in them.
        let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for d in dirs {
            let _ = std::fs::remove_dir(d);
        }
    }
}

/// The files (MD5-list keys) the game archives hold, so that a listed file that's missing
/// because its part wasn't downloaded isn't taken for a problem (`check_md5_list`). None when
/// an archive's file list couldn't be read (`Archive::unlisted`): any listed file may be one of
/// its, so every missing one is a problem.
fn files_in_archives(game: &[&ScannedArchive]) -> Option<HashSet<String>> {
    if game.iter().any(|a| a.archive.unlisted.is_some()) {
        return None;
    }
    Some(game.iter().flat_map(|a| a.archive.entries.iter().filter(|e| !e.is_dir).map(|e| extract::md5_key(&e.path))).collect())
}

/// Installs by running the installer's own install script (see `setup_script`): every archive
/// extraction goes through arc-unpack's engine, the repack's own post-processing runs as the
/// script says, and the result is checked against the repack's MD5 list.
fn install_scripted(
    opts: &InstallOptions,
    scan: &Scan,
    setup_exe: &Path,
    inno: &crate::inno::Setup,
    script: &crate::pascal::Script,
    sink: &Sink,
) -> Result<InstallReport> {
    use crate::setup_script as ss;
    let abs = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let target = abs(&opts.target_dir);
    let selected: std::collections::BTreeSet<String> = match &opts.components {
        Some(list) => ss::with_exclusive_choices(inno, list.iter().map(|c| c.trim().to_ascii_lowercase()).filter(|c| !c.is_empty()).collect()),
        None => ss::apply_wizard_checks(
            inno,
            ss::default_components(inno, &ss::repack_files(&opts.repack_dir)),
            &ss::wizard_checks(inno, script, setup_exe, &opts.repack_dir),
        ),
    };
    events::info(sink, format!("running the installer's own install script; components: {}", selected.iter().cloned().collect::<Vec<_>>().join(", ")));
    // Optional parts the selection leaves out, and whether this only adds parts to a game that
    // is already installed (no base-game component selected).
    let parts = ss::parts_for(inno, &ss::repack_files(&opts.repack_dir), &selected);
    if parts.only_optional {
        let game = find_installed(inno, &target)?;
        events::info(sink, format!("adding parts to the game installed in {} ({} files)", target.display(), game.files));
    }
    if !parts.skip.is_empty() {
        events::info(sink, format!("not installing (unticked): {}", parts.skip.iter().cloned().collect::<Vec<_>>().join(", ")));
    }

    // What the script will do with this selection: which repack archives it needs (all must be
    // here), how much space they take, and what can be extracted early.
    let plan = match ss::plan_with(inno, script, setup_exe, &opts.repack_dir, &target, Some(selected.clone())) {
        Ok(p) => Some(p),
        Err(e) => {
            events::warn(sink, format!("couldn't plan the install ahead: {e:#}"));
            None
        }
    };
    if parts.only_optional
        && let Some(p) = &plan
    {
        ensure!(
            p.steps.iter().any(|s| matches!(s, ss::Step::Extract { .. })),
            "nothing to add: the selected parts' archives aren't in the repack folder"
        );
    }
    let needed = plan.as_ref().map(|p| ss::preflight(p, &opts.repack_dir));
    if let Some(pf) = &needed {
        ensure!(
            pf.missing.is_empty(),
            "the selected parts need {} which {} not in the repack folder: download {}, or don't select the parts that need {}",
            pf.missing.join(", "),
            if pf.missing.len() == 1 { "is" } else { "are" },
            if pf.missing.len() == 1 { "it" } else { "them" },
            if pf.missing.len() == 1 { "it" } else { "them" }
        );
    }
    let only = opts.only_archives.as_deref();
    if let Some(names) = only {
        ensure!(
            scan.archives.iter().any(|a| archive_wanted(&a.archive.path, Some(names))),
            "none of --archives matched a repack archive: {}",
            names.join(", ")
        );
        events::info(
            sink,
            format!(
                "only unpacking {}: other extract steps are skipped",
                names.iter().map(|n| n.as_str()).collect::<Vec<_>>().join(", ")
            ),
        );
    }
    let (need, packed) = install_need(scan, needed.as_ref(), only, Some(&target));
    if let Some(free) = crate::guard::free_space(&target) {
        ensure!(free > need + (1 << 30), "not enough space on the target drive: need {}, {} free", human(need), human(free));
    }
    if opts.dry_run {
        let plan = plan.context("the install script couldn't be planned")?;
        for (i, s) in plan.steps.iter().enumerate() {
            events::info(sink, format!("step {}: {s}", i + 1));
        }
        if let Some(e) = plan.error {
            events::warn(sink, format!("the script would stop: {e}"));
        }
        events::info(sink, format!("would install up to {} into {}", human(need), target.display()));
        let mut report = empty_report(PathBuf::new());
        report.script_steps = plan.steps.len();
        return Ok(report);
    }

    // The downloaded archives are checked against the repack's MD5 list while the install runs
    // (the same bytes are being read anyway). A damaged archive stops the install.
    sink(Event::Phase { name: "Installing".into() });
    sink(Event::Total { compressed: packed, output: need });
    let damaged: Mutex<Option<String>> = Mutex::new(None);
    // Only the archives this install uses are checked (not left-out parts, nor the base game's
    // archives when adding parts). With `--archives`, only those names.
    let uses: Option<HashSet<String>> = {
        let from_plan: Option<HashSet<String>> = needed.as_ref().map(|pf| pf.needed.iter().map(|p| norm_path(p)).collect());
        match (from_plan, only) {
            (plan, Some(names)) => Some(
                scan.archives
                    .iter()
                    .filter(|a| archive_wanted(&a.archive.path, Some(names)))
                    .map(|a| norm_path(&a.archive.path))
                    .filter(|p| plan.as_ref().is_none_or(|n| n.contains(p)))
                    .collect(),
            ),
            (plan, None) => plan,
        }
    };
    let tracker = state::StateTracker::new(&target, opts.resume, scan);
    let skippable = tracker.skippable_names();
    if opts.resume && !skippable.is_empty() {
        events::info(sink, format!("resume: {} archive(s) already completed and MD5-validated in this folder; skipping them", skippable.len()));
    }
    std::thread::scope(|threads| {
        let check = opts.verify_md5.then(|| {
            let verified = tracker.verified_handle();
            let damaged_ref = &damaged;
            threads.spawn(move || match verify_md5(
                scan,
                uses.as_ref(),
                &opts.cancel,
                &opts.skip_verify,
                &opts.pause,
                opts.max_archives,
                Some(&skippable),
                Some(verified.as_ref()),
                sink,
            ) {
                Ok(n) => n,
                Err(e) => {
                    if !opts.cancel.load(Ordering::Relaxed) {
                        *damaged_ref.lock().unwrap() = Some(format!("{e:#}"));
                        opts.cancel.store(true, Ordering::Relaxed);
                    }
                    0
                }
            })
        });
        let report = run_scripted(opts, setup_exe, inno, script, sink, &target, selected, &parts, plan.as_ref(), Some(tracker.clone()));
        let md5_checked = check.map(|c| c.join().unwrap_or(0)).unwrap_or(0);
        tracker.finalize();
        let damaged = damaged.lock().unwrap().take();
        match (report, damaged) {
            // The archive differs from the list, yet every installed file was verified.
            (Ok(mut r), Some(why)) if r.files_md5 > 0 && r.summary.problems.is_empty() && !r.summary.cancelled => {
                // (Files RTPatch couldn't find are explained in their own note.)
                let explained = r.summary.notes.iter().any(|n| n.contains("left unpatched by the repack's own patch step"));
                let or = if explained { ", or is explained above" } else { "" };
                r.summary.notes.push(format!("{why} (every installed file still matched the repack's MD5 list{or})"));
                r.md5_checked = md5_checked;
                Ok(r)
            }
            (_, Some(why)) => bail!("{why}. The install was stopped; the partly installed game folder can be deleted."),
            (report, None) => report.map(|mut r| {
                r.md5_checked = md5_checked;
                r
            }),
        }
    })
    .map(|mut r| {
        // Runtimes the game needs, once the game itself is in place.
        if opts.runtimes && r.summary.problems.is_empty() && !r.summary.cancelled {
            let list = crate::runtimes::of_repack(inno, Some(script), &ss::repack_files(&opts.repack_dir));
            let missing = crate::runtimes::missing(&list);
            if missing.is_empty() {
                r.runtimes.push("All the runtimes this game needs are already installed".into());
            } else {
                sink(Event::Phase { name: "Installing runtimes".into() });
                let (done, problems) = crate::runtimes::install(inno, &missing, &opts.cache_dir.join("runtimes"), sink);
                r.runtimes = done;
                r.summary.problems.extend(problems.into_iter().map(|p| format!("runtime {p}")));
                sink(Event::Phase { name: "Done".into() });
            }
        }
        r
    })
}

/// The install itself: the script's steps, the installer's own files, the final file check.
#[allow(clippy::too_many_arguments)]
fn run_scripted(
    opts: &InstallOptions,
    setup_exe: &Path,
    inno: &crate::inno::Setup,
    script: &crate::pascal::Script,
    sink: &Sink,
    target: &Path,
    selected: std::collections::BTreeSet<String>,
    parts: &crate::setup_script::Parts,
    plan: Option<&crate::setup_script::Plan>,
    state: Option<state::StateTracker>,
) -> Result<InstallReport> {
    use crate::setup_script::{self as ss, Folders, InnoHost};
    let abs = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    let target = target.to_path_buf();
    let md5_checked = 0;

    // A fresh copy of the installer's temporary files per run: the script edits some of them.
    let run_dir = fresh_run_dir(&opts.cache_dir, &target)?;
    let tmp = run_dir.join("tmp");
    ss::prepare_tmp(inno, &tmp).context("unpacking the installer's temporary files")?;
    // CLS.ini carries "{app}" placeholders (codecs' temp folders) the installer fills in.
    for name in ["CLS.ini", "cls.ini"] {
        let p = tmp.join(name);
        if let Ok(b) = std::fs::read(&p) {
            let text = String::from_utf8_lossy(&b);
            if text.contains("{app}") {
                std::fs::write(&p, text.replace("{app}", &target.to_string_lossy()))?;
            }
            break;
        }
    }
    crate::memlimit::set(opts.memory_limit);
    let (free, physical) = crate::guard::memory();
    if let Some(note) = crate::memlimit::make_safe(&tmp, physical) {
        events::info(sink, note);
    }
    if let Some(limit) = opts.memory_limit {
        events::info(sink, crate::memlimit::apply(&tmp, limit, physical));
    } else if let Some(note) = crate::memlimit::size_fogg(&tmp, free) {
        events::info(sink, note);
    }
    std::fs::create_dir_all(&target)?;

    let md5 = match md5_list_from_setup(inno, Some(&selected)) {
        Ok(l) => l.map(Arc::new),
        Err(e) => {
            events::warn(sink, format!("installed-file MD5 list: {e:#}"));
            None
        }
    };

    // Repack archives the script extracts later start early, into a staging folder next to the
    // game folder, while earlier steps run; at their step they are moved into place.
    let staging = staging_dir(&target);
    let _ = std::fs::remove_dir_all(&staging);
    // (Not when adding parts: their archives replace game files one at a time, with backups.)
    // Skip prefetch for `--archives`: a selective retry must not stage a second full copy of a
    // large bin next to the game (often not enough free space), and elevation does not keep
    // ARC_UNPACK_NO_PREFETCH.
    let prefetch = match plan {
        Some(p)
            if !parts.only_optional
                && opts.only_archives.is_none()
                && std::env::var_os("ARC_UNPACK_NO_PREFETCH").is_none() =>
        {
            plan_prefetches(p, &abs(&opts.repack_dir), &target, &staging)
        }
        _ => Vec::new(),
    };

    let mut runner = ScriptRunner {
        opts,
        sink,
        state,
        md5: md5.clone(),
        app: target.clone(),
        tmp: tmp.clone(),
        summary: Summary::default(),
        configs: Vec::new(),
        n: 0,
        prefetch,
        changes: HashMap::new(),
        steps_total: plan.map(|p| p.steps.len()).unwrap_or(0),
        backup: parts.only_optional.then(|| target.join(BACKUP_DIR)),
        background: Vec::new(),
        tuned: HashSet::new(),
        standins: (std::env::var_os("ARC_UNPACK_NO_TOOL_STANDINS").is_none())
            .then(|| crate::helpers::find(&[crate::tools::PROGRAM], &opts.host_dir).ok())
            .flatten()
            .map(|p| (p, run_dir.join(crate::tools::MAP_FILE), run_dir.join("tool-originals"))),
        overlapped: Vec::new(),
        safe_tools: HashMap::new(),
        spinning: HashMap::new(),
        volumes: HashMap::new(),
        unpatched: Default::default(),
    };
    let folders = Folders { app: target.clone(), tmp: tmp.clone(), src: abs(&opts.repack_dir), setup_exe: abs(setup_exe) };
    let mut host = InnoHost::new(folders, inno, selected.clone(), &mut runner);
    host.parts = parts.clone();
    let mut vm = crate::pascal::Vm::new(script);
    let mut script_error = None;
    let mut setup_files = 0;
    // Inno's order: ssInstall, then its [Files], then ssPostInstall (where repacks unpack), ssDone.
    for step in [ss::SS_INSTALL, ss::SS_POST_INSTALL, ss::SS_DONE] {
        if step == ss::SS_POST_INSTALL {
            match install_setup_files(inno, &target, sink, Some(&selected), parts.only_optional) {
                Ok(n) => setup_files = n,
                Err(e) => script_error = Some(format!("files from setup.exe: {e:#}")),
            }
        }
        if script_error.is_some() {
            break;
        }
        if let Err(e) = ss::run_step(script, &mut vm, &mut host, step) {
            script_error = Some(format!("{e:#}"));
        }
    }
    let messages = std::mem::take(&mut host.messages);
    let script_steps = host.steps.len();
    drop(host);
    runner.finish_background(script_error.is_some());
    runner.report_standins();
    runner.discard_prefetches();
    let _ = std::fs::remove_dir_all(&staging);
    let mut summary = runner.summary;
    let unpatched = runner.unpatched;
    summary.notes.extend(messages);
    if opts.cancel.load(Ordering::Relaxed) {
        summary.cancelled = true;
    } else if let Some(e) = script_error {
        summary.problems.push(format!("the installer's script stopped: {e}"));
    }

    // Adding parts: the merge of the parts' file lists into the game's was left out with the
    // base game's archives; done here. Only the parts' files are checked then.
    let mut part_keys = None;
    if parts.only_optional && !summary.cancelled && summary.problems.is_empty() {
        match merge_part_lists(inno, &target, &selected) {
            Ok(k) => part_keys = Some(k),
            Err(e) => summary.problems.push(format!("adding the parts' files to the game's file list: {e:#}")),
        }
    }
    let mut files_md5 = 0;
    if !summary.cancelled
        && let Some(list) = &md5
    {
        sink(Event::Phase { name: "Checking files".into() });
        // Check what the installed list (after the script merged optional parts) names.
        let wanted = match part_keys {
            Some(k) => Some(k),
            None => md5_keys_on_disk(inno, &target),
        };
        let entries: Vec<(&String, &ExpectedMd5)> = list.iter().filter(|(k, _)| wanted.as_ref().is_none_or(|w| w.contains(*k))).collect();
        let check = check_md5_list_paused(&entries, &target, None, Some(&unpatched), &opts.cancel, &opts.pause);
        files_md5 = check.ok;
        summary.problems.extend(check.problems);
        summary.notes.extend(check.notes);
    }
    let _ = std::fs::remove_dir_all(&run_dir);
    let shortcuts = ss::desktop_shortcuts(inno, &selected, &target).into_iter().filter(|s| s.target.is_file()).collect();
    let start_menu = ss::start_menu_shortcuts(inno, &selected, &target).into_iter().filter(|s| s.target.is_file()).collect();
    sink(Event::Phase { name: if summary.cancelled { "Cancelled".into() } else { "Done".into() } });
    Ok(InstallReport {
        summary,
        codec_dir: tmp,
        scripts: Vec::new(),
        scripts_dir: None,
        md5_checked,
        setup_files,
        files_md5,
        script_steps,
        shortcuts,
        start_menu,
        app: Some(inno.app.clone()),
        added_parts: parts.only_optional,
        ..Default::default()
    })
}

/// The install's own folder for the installer's temporary files, `run\<key>` in the cache (by
/// the game folder `target`), empty and made just now (`fresh_dir`). Its codecs and tools run
/// as administrator, and its key is easy to tell (the SHA-1 of the game folder's path, which
/// the game's Settings → Apps entry gives when it is reinstalled or parts are added): a DLL a
/// program of the user's left there, made undeletable, would run beside them.
fn fresh_run_dir(cache_dir: &Path, target: &Path) -> Result<PathBuf> {
    let target_key = sha1_smol::Sha1::from(target.to_string_lossy().to_lowercase()).digest().to_string();
    let run_dir = cache_dir.join("run").join(&target_key[..12]);
    fresh_dir(cache_dir, &run_dir).context("the install's temporary folder")?;
    Ok(run_dir)
}

fn empty_report(codec_dir: PathBuf) -> InstallReport {
    InstallReport {
        summary: Summary::default(),
        codec_dir,
        scripts: Vec::new(),
        scripts_dir: None,
        md5_checked: 0,
        setup_files: 0,
        files_md5: 0,
        script_steps: 0,
        ..Default::default()
    }
}

/// Adding parts: where game files a part replaces are kept (inside the game folder).
pub const BACKUP_DIR: &str = "_arc-unpack-backup";

