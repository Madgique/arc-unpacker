//! Memory and disk budgets deciding which script steps may run beside others.

use super::paths::resolve_in;
use super::touches::may_match;

use std::io::Read;
use std::path::{Path, PathBuf};


pub(super) const MIB: u64 = 1 << 20;
/// What any step beside others may take besides its tools' own needs: cmd.exe, the program
/// itself, its buffers (builder.exe streams: 5 MB at most on SE3's 805 MB job).
pub(super) const STEP_FLOOR: u64 = 64 * MIB;
/// A tool with no memory option, besides its files (`Need::Bytes`).
pub(super) const TOOL_FLOOR: u64 = 256 * MIB;

/// What one tool of a step may take in memory at most (see `ScriptRunner::start_overlapped`),
/// from its command line (`tools::Memory`); the files it names are looked at when the step
/// starts, once no step in flight touches them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Need {
    /// This many bytes, and twice the size of each of these files (a tool that may hold the
    /// files it is given whole, and its output as big again).
    Bytes(u64, Vec<PathBuf>),
    /// hpatchz: its cache, or with -m the old file's size (`old`), if its diff isn't compressed;
    /// what a compressed one's decompressors take isn't told here.
    Hpatchz { cache: u64, old: Option<PathBuf>, diff: PathBuf },
    /// xdelta3: this many bytes, if its delta's header says its decoder takes nothing more
    /// (`vcdiff_told`).
    Xdelta3 { bytes: u64, delta: PathBuf },
    /// Not told: the step starts only with no step in flight, and none starts beside it.
    Unknown,
}

/// `Need` of a tool (`memory`) run with `args`, after `skip` mode words, in `dir`. Anything
/// its command line leaves unclear is `Need::Unknown`.
pub(super) fn tool_need(memory: crate::tools::Memory, args: &[String], skip: usize, dir: &Path) -> Need {
    use crate::tools::Memory;
    let files = || args.get(skip..).unwrap_or_default().iter().filter(|w| !w.starts_with('-') && !w.eq_ignore_ascii_case("nul"));
    match memory {
        Memory::Files => Need::Bytes(TOOL_FLOOR, files().map(|w| resolve_in(dir, w)).collect()),
        Memory::Hpatchz => {
            // hpatchz's sizes: digits and k, m or g (KiB, MiB, GiB).
            let size = |s: &str| {
                let (n, unit) = match s.char_indices().last()? {
                    (i, 'k' | 'K') => (&s[..i], 10),
                    (i, 'm' | 'M') => (&s[..i], 20),
                    (i, 'g' | 'G') => (&s[..i], 30),
                    _ => (s, 0),
                };
                n.parse::<u64>().ok()?.checked_mul(1 << unit)
            };
            let (mut cache, mut whole) = (128 * MIB, false);
            for w in args.iter().filter(|w| w.starts_with('-')) {
                match w.as_str() {
                    "-m" => whole = true,
                    "-s" => {}
                    _ => match w.strip_prefix("-s-").and_then(size) {
                        Some(n) => cache = n,
                        None => return Need::Unknown,
                    },
                }
            }
            let [old, diff, _] = files().collect::<Vec<_>>()[..] else { return Need::Unknown };
            let old = resolve_in(dir, old);
            if whole {
                Need::Hpatchz { cache: 0, old: Some(old), diff: resolve_in(dir, diff) }
            } else {
                Need::Hpatchz { cache, old: None, diff: resolve_in(dir, diff) }
            }
        }
        Memory::Xdelta3 => {
            let mut window = 64 * MIB;
            let mut delta: Option<PathBuf> = None;
            let mut words = args.iter();
            while let Some(w) = words.next() {
                match w.as_str() {
                    "-d" | "-f" | "-v" | "-q" => {}
                    // -s names its source, the next word.
                    "-s" => match words.next() {
                        Some(s) if !s.starts_with('-') => {}
                        _ => return Need::Unknown,
                    },
                    "-B" => match words.next().and_then(|n| n.parse().ok()) {
                        Some(n) => window = n,
                        None => return Need::Unknown,
                    },
                    _ if w.starts_with("-B") => match w[2..].parse() {
                        Ok(n) => window = n,
                        Err(_) => return Need::Unknown,
                    },
                    _ if w.starts_with('-') => return Need::Unknown,
                    // Its input (the delta) comes first, then its output.
                    _ => {
                        if delta.is_none() {
                            delta = Some(resolve_in(dir, w));
                        }
                    }
                }
            }
            // xdelta3 rounds -B up to a power of two (main_set_source): `-B 600000000` takes
            // 1 GiB, not 572 MiB.
            let (Some(window), Some(delta)) = (window.checked_next_power_of_two(), delta) else { return Need::Unknown };
            Need::Xdelta3 { bytes: window.saturating_add(4 * 16 * MIB), delta }
        }
        Memory::Lzma => {
            if args.first().map(String::as_str) != Some("e") {
                return Need::Unknown;
            }
            // Its switches as its parser reads them (7-Zip's CParser: a word that starts with -,
            // matched in any case, so `-D27` is `-d27`, a 128 MiB dictionary; its table holds
            // "...F86.SO..SI..EOS.MT..MF..PB..L..." in capitals). Only those whose memory is known
            // count: -d sets the dictionary, which 12 times it covers with any of -mf's match
            // finders (bt4 takes about 11.5 times it, the others less); -a, -fb, -mc, -lc, -lp,
            // -pb, -mt and -eos take no more than `STEP_FLOOR` holds. Any other isn't told:
            // -f86 reads the whole input into memory and puts its output there too ("File is
            // too big", "Can not allocate memory" in its strings), -si and -so stream.
            let mut dict = 1u64 << 24;
            for w in args.iter().skip(1) {
                let Some(s) = w.strip_prefix('-') else { continue };
                let s = s.to_ascii_lowercase();
                if let Some(n) = s.strip_prefix('d') {
                    match n.parse::<u32>() {
                        Ok(n @ 12..=30) => dict = 1 << n,
                        _ => return Need::Unknown,
                    }
                } else if let Some(mf) = s.strip_prefix("mf") {
                    if !matches!(mf, "bt2" | "bt3" | "bt4" | "hc4") {
                        return Need::Unknown;
                    }
                } else if !(s == "eos" || ["a", "fb", "mc", "lc", "lp", "pb", "mt"].iter().any(|k| s.starts_with(*k))) {
                    return Need::Unknown;
                }
            }
            Need::Bytes(12 * dict, Vec::new())
        }
        Memory::Unknown => Need::Unknown,
    }
}

/// What a `Need` comes to in bytes, its files looked at now; None when not told.
pub(super) fn need_bytes(need: &Need) -> Option<u64> {
    let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
    match need {
        Need::Bytes(n, files) => Some(files.iter().fold(*n, |a, f| a.saturating_add(size(f).saturating_mul(2)))),
        Need::Hpatchz { cache, old, diff } => {
            let mut head = [0u8; 9];
            let plain = std::fs::File::open(diff).and_then(|mut f| f.read_exact(&mut head)).is_ok() && &head == b"HDIFF13&\0";
            plain.then(|| cache.saturating_add(old.as_deref().map_or(0, size)))
        }
        Need::Xdelta3 { bytes, delta } => vcdiff_told(&read_head(delta, 6)).then_some(*bytes),
        Need::Unknown => None,
    }
}

/// Whether an xdelta3 delta's first bytes say its decoder takes nothing besides its windows
/// (`tools::Memory::Xdelta3`): a VCDIFF file (D6 C3 C4 00, then hdr_indicator) with no secondary
/// compressor (hdr_indicator's bit 0, VCD_SECONDARY, clear), or one of the two the help of
/// xdelta3 offers (`-S djw|fgk`, ids 1 and 16: small Huffman tables). Not its LZMA one (id 2):
/// the shipped 3.0.8 x.exe decodes that too (its strings: "lzma stream init failed",
/// "XD3_SEC_LZMA"), with a liblzma stream decoder for each of a window's data, inst and addr
/// sections, each with the dictionary the encoder chose: 64 MiB at xdelta3's -9, but a delta
/// made by another build may name more, and only the xz streams inside the windows say, not
/// this header. So such a step runs alone, as steps of one tool did before b53fdfb, rather than
/// beside others with 3 × 64 MiB + 3 × 16 MiB counted that nothing here can check: slower,
/// never short of memory. (No bench log's delta is known to use it; AC4's headers weren't
/// looked at.) A file too short to tell, one that can't be read or isn't VCDIFF isn't told
/// either.
pub(super) fn vcdiff_told(head: &[u8]) -> bool {
    if head.len() < 5 || !head.starts_with(&[0xD6, 0xC3, 0xC4, 0x00]) {
        return false;
    }
    (head[4] & 1) == 0 || matches!(head.get(5).copied(), Some(1 | 16))
}

/// What a step may take in memory at most: `STEP_FLOOR` and the most any of its tools may (a
/// chain's commands run one after another). None when that isn't told.
pub(super) fn step_need(needs: &[Need]) -> Option<u64> {
    needs.iter().try_fold(0, |most, n| need_bytes(n).map(|b| b.max(most))).map(|b| b.saturating_add(STEP_FLOOR))
}

/// Whether a step that may take `need` bytes may start beside steps in flight that may take
/// `in_flight` together, with `free` bytes of RAM free, `commit` more that Windows can commit,
/// of `total` RAM: only while, once all of them took that, 2 GB and an eighth of RAM stay free
/// in both (early extractions use it too). Short of RAM they page; short of commit one fails
/// to allocate (hpatchz stops with "insufficient memory", and its && chain leaves the old
/// file). What steps in flight took already counts twice: free memory can't tell what a step
/// just started has yet to take. Beast of Reincarnation's 12 `x5.exe -s-2g` steps (2 GB caches)
/// would all start within a second else: about 24 GB with 19.7 GB free.
pub(super) fn fits(free: u64, commit: u64, total: u64, need: u64, in_flight: u64) -> bool {
    let want = (2u64 << 30).max(total / 8).saturating_add(need).saturating_add(in_flight);
    free >= want && commit >= want
}

/// What one command of a step may write at most (see `ScriptRunner::start_overlapped`), from its
/// command line; its files are looked at when the step starts, once no step in flight touches
/// them (`disk_bytes`). A chain's commands add up: what one writes is still there while the next
/// runs (Batman: Arkham City's `x.exe -f -d -s X.mpg X.usm.x X.usm&&del X.mpg&&del X.usm.x`
/// holds X.usm beside its inputs until the dels).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Disk {
    /// As much as these files hold together (a folder: the files right in it): a tool's named
    /// files (`tool_disk`), copy's sources.
    Files(Vec<PathBuf>),
    /// builder.exe's X: the largest offset its map gives (`end`), the biggest of the files
    /// listed there (`last`) and X.sml (`builder_touches`). The map's files lie at their offsets
    /// with X.sml's bytes between them (12 of Sniper Elite 3's maps rebuilt so byte for byte),
    /// so the one at the largest offset ends last and what follows it is part of X.sml. This
    /// reads two sizes when the step starts, not every listed file's: SE3's 403 maps list
    /// 106,617 files, a metadata call each (10-30 us) on the thread that starts the steps.
    Built { end: u64, last: Vec<PathBuf>, sml: PathBuf },
    /// As much as the files a `<prefix>*` wildcard may find in a folder hold (as
    /// `Touches::globs` has it: The Sims 3's `copy /b nul+037-* 037.fgp`).
    Glob(String, String),
    /// As much as these files, and everything in these folders and their subfolders, hold:
    /// fgpack2.exe's X.dat holds the files X.inf lists (`inf_touches`), which are counted by
    /// their folders (one walk, not a metadata call for each of 30,000 files).
    Tree(Vec<PathBuf>),
    /// hpatchz's new file: the size its diff's header gives (`hdiff_new_size`), else the old
    /// file's and the diff's together.
    Hpatchz { old: PathBuf, diff: PathBuf },
    /// move: nothing within one volume (a rename), the file's size to another.
    Move { from: PathBuf, to: PathBuf },
    /// Not told: it counts as u64::MAX, so the step starts only with no step in flight on its
    /// volume, and none starts beside it there, however much is free. That is on purpose
    /// stricter than "alone only when space is short": with nothing known of what it may write
    /// (lz4 -d's output may be many times its input), no amount of free space is known to be
    /// short or enough, and a finite guess could fill a disk that one step at a time (FitGirl's
    /// installer) fits. It costs nothing measured: such steps are mostly tools whose memory
    /// isn't told either, which run alone anyway, and the rest (a Files tool with a switch other
    /// than a level, a move of other than one or two names) is in none of the 361 bench logs'
    /// steps.
    Unknown,
}

/// `Disk` of a tool (`memory` tells which kind it is) run with `args`, after `skip` mode words,
/// in `dir`: the files it names, as they are when it starts. Each one's output is no bigger than
/// its inputs together, or about as big: xdelta3's (`-d -s source delta out`) is its source's
/// bytes with the delta's changes (Batman: Arkham City's X.usm from X.mpg and X.usm.x); raw2hif's
/// .raw is the deflated form of its .unp; fsb, FS22's fgpack and the xor stand-in write as much
/// as they read; lz4 -12 and LzmaAlone's e compress (data that doesn't compress grows by well
/// under 1%, which `DISK_SPARE` holds); x2n patches its target in place. An output that is there
/// already (-f) counts too: more, never less. hpatchz's new file is told by its diff
/// (`Disk::Hpatchz`). Anything else (another shape, LzmaAlone's d, a switch such as lz4's -d
/// that may make the output bigger than its input) is `Disk::Unknown`.
pub(super) fn tool_disk(memory: crate::tools::Memory, args: &[String], skip: usize, dir: &Path) -> Disk {
    use crate::tools::Memory;
    let words = args.get(skip..).unwrap_or_default();
    let files: Vec<PathBuf> = words.iter().filter(|w| !w.starts_with('-') && !w.eq_ignore_ascii_case("nul")).map(|w| resolve_in(dir, w)).collect();
    match memory {
        Memory::Hpatchz => match files.as_slice() {
            [old, diff, _] => Disk::Hpatchz { old: old.clone(), diff: diff.clone() },
            _ => Disk::Unknown,
        },
        Memory::Xdelta3 => Disk::Files(files),
        Memory::Lzma if args.first().map(String::as_str) == Some("e") => Disk::Files(files),
        // (Only a compression level such as lz4's -12 is known to keep the output small.)
        Memory::Files if words.iter().filter_map(|w| w.strip_prefix('-')).all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) => {
            Disk::Files(files)
        }
        _ => Disk::Unknown,
    }
}

/// The first `n` bytes of a file (fewer if it is shorter or can't be read).
pub(super) fn read_head(p: &Path, n: u64) -> Vec<u8> {
    let mut head = Vec::new();
    if let Ok(f) = std::fs::File::open(p) {
        let _ = f.take(n).read_to_end(&mut head);
    }
    head
}

/// The new file's size an hpatchz diff's first bytes give: `HDIFF13&`, its compressor's name and
/// a NUL (the header itself isn't compressed), then newDataSize as HDiffPatch packs a number
/// (patch.c, `read_diffz_head` and `hpatch_unpackUIntWithTag`: 7 bits a byte, the most
/// significant first, the top bit set on every byte but the last). None for anything else.
pub(super) fn hdiff_new_size(head: &[u8]) -> Option<u64> {
    let rest = head.strip_prefix(b"HDIFF13&")?;
    let end = rest.iter().position(|&b| b == 0)?;
    let mut n = 0u64;
    for &b in rest.get(end + 1..)?.iter().take(10) {
        n = n.checked_mul(128)? | u64::from(b & 0x7f);
        if (b & 0x80) == 0 {
            return Some(n);
        }
    }
    None
}

/// The bytes of the files right in `folder` whose names (lowercase, as `path_key` has them)
/// `keep` takes.
pub(super) fn folder_bytes(folder: &Path, keep: impl Fn(&str) -> bool) -> u64 {
    let Ok(entries) = std::fs::read_dir(folder) else { return 0 };
    entries
        .flatten()
        .filter(|e| keep(e.file_name().to_string_lossy().to_uppercase().to_lowercase().as_str()))
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .fold(0u64, |a, m| a.saturating_add(m.len()))
}

/// What a file holds, or a folder with all its subfolders (links not followed); 0 if it isn't
/// there. (The sizes come with the folder listing: no call per file.)
pub(super) fn tree_bytes(p: &Path) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(p) else { return 0 };
    if !meta.is_dir() {
        return if meta.is_file() { meta.len() } else { 0 };
    }
    let mut sum = 0u64;
    let mut todo = vec![p.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() && !m.file_type().is_symlink() {
                todo.push(e.path());
            } else if m.is_file() {
                sum = sum.saturating_add(m.len());
            }
        }
    }
    sum
}

/// What a step may write at most (`Touches::disk`), its files looked at now; None when that
/// isn't told. Files that aren't there count nothing (an output not made yet, or a step whose
/// command fails without them). `volume` tells a folder's volume (`ScriptRunner::volume`, which
/// asks each folder once) for a move.
pub(super) fn disk_bytes(disk: &[Disk], volume: &mut dyn FnMut(&Path) -> Option<String>) -> Option<u64> {
    let size = |p: &Path| match std::fs::metadata(p) {
        Ok(m) if m.is_dir() => folder_bytes(p, |_| true),
        Ok(m) => m.len(),
        Err(_) => 0,
    };
    disk.iter().try_fold(0u64, |sum, d| {
        let bytes = match d {
            Disk::Files(files) => files.iter().fold(0u64, |a, f| a.saturating_add(size(f))),
            Disk::Built { end, last, sml } => end.saturating_add(last.iter().map(|p| size(p)).max().unwrap_or(0)).saturating_add(size(sml)),
            Disk::Glob(folder, prefix) => folder_bytes(Path::new(folder), |name| may_match(name, prefix)),
            Disk::Tree(paths) => paths.iter().fold(0u64, |a, p| a.saturating_add(tree_bytes(p))),
            Disk::Hpatchz { old, diff } => hdiff_new_size(&read_head(diff, 64)).unwrap_or_else(|| size(old).saturating_add(size(diff))),
            Disk::Move { from, to } => {
                // The file stays on its folder's volume; it goes into the folder `to` names, or
                // else into `to`'s folder.
                let from: &Path = from;
                let to: &Path = to;
                let into = if to.is_dir() { to } else { to.parent().unwrap_or(to) };
                let a = volume(from.parent().unwrap_or(from));
                if a.is_some() && a == volume(into) { 0 } else { size(from) }
            }
            Disk::Unknown => return None,
        };
        Some(sum.saturating_add(bytes))
    })
}

/// What steps beside others leave free on their volume: what the preflight keeps beside what the
/// archives unpack to (`need` + 1 GiB).
pub(super) const DISK_SPARE: u64 = 1 << 30;

/// Whether a step that may write `own` bytes (`disk_bytes`; u64::MAX if not told) on `volume`
/// may start beside the steps in flight (`in_flight`: each one's volume and what it may write),
/// with `free` bytes free there and early extractions still to write `early` bytes there
/// (`ScriptRunner::early_bytes`): only while, once all of them wrote that, `DISK_SPARE` stays
/// free. What steps in flight wrote already counts twice (free space can't tell what a step just
/// started has yet to write), as in `fits`. Steps on other volumes don't count; one whose volume
/// isn't told counts on every volume. With none in flight on its volume, or free space not told,
/// it starts as before, so this never waits for ever.
pub(super) fn disk_room<'a>(free: Option<u64>, early: u64, volume: Option<&str>, own: u64, in_flight: impl IntoIterator<Item = (Option<&'a str>, u64)>) -> bool {
    let mut theirs: Option<u64> = None;
    for (v, bytes) in in_flight {
        if v.is_none() || volume.is_none() || v == volume {
            theirs = Some(theirs.unwrap_or(0).saturating_add(bytes));
        }
    }
    match (free, theirs) {
        (Some(free), Some(theirs)) => free >= DISK_SPARE.saturating_add(early).saturating_add(own).saturating_add(theirs),
        _ => true,
    }
}

/// What an early extraction may still write (`ScriptRunner::early_bytes`): what it unpacks to
/// (`unpacks`, `unpacked_size`) less what it has written in full so far (`written`,
/// `Publisher::written`), which free space shows already. A file it is still writing counts
/// in full again: more, never less. Without what it unpacks to (its archive couldn't be
/// opened): nothing if it hasn't `started` (its own thread would fail to open it too), and not
/// told (u64::MAX) while it runs.
pub(super) fn early_left(unpacks: Option<u64>, started: bool, written: u64) -> u64 {
    match unpacks {
        Some(b) => b.saturating_sub(written),
        None if started => u64::MAX,
        None => 0,
    }
}

/// Files a step may write (`disk_bytes`) above this make it a big-file step: what it reads, for
/// every tool but hpatchz, whose new file is about as big as its old one.
pub(super) const BIG_FILES: u64 = 256 * MIB;

/// Whether a step is a big-file one on a spinning disk (see `seek_room`): what it may write is
/// over `BIG_FILES` (or not told) and its volume has a seek penalty (`spins`, asked only then).
pub(super) fn heavy_step(writes: u64, spins: impl FnOnce() -> bool) -> bool {
    writes > BIG_FILES && spins()
}

/// Whether a step may start beside the steps in flight (`in_flight`: each one's volume and
/// whether it is heavy, `heavy_step`) as far as a spinning disk goes: a heavy one only while no
/// other heavy one runs on its volume. Steps of one tool ran one at a time until b53fdfb; side by
/// side on one spindle, streams of several GB each (Beast of Reincarnation's 12 `x5 -s-2g` steps
/// on .ucas files of up to 12.9 GB, GTA IV's 80 x5 steps, Batman: Arkham City's 41
/// xdelta3 steps) would make its head seek between them, and may well take longer than one after
/// another (not measured: no HDD here). Small-file steps (FS17's 217 nz steps, CoD Black Ops' 235
/// raw2hif steps) still run beside each other and beside a heavy one.
pub(super) fn seek_room<'a>(heavy: bool, volume: Option<&str>, in_flight: impl IntoIterator<Item = (Option<&'a str>, bool)>) -> bool {
    !heavy || !in_flight.into_iter().any(|(v, h)| h && v == volume)
}

