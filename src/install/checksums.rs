//! Archive MD5 verification, installed-file MD5 lists and replaced-file backups.

use super::scan::norm_path;
use super::{Scan, ScannedArchive};

use crate::events::{self, Event, Sink};
use crate::extract::{self, ExpectedMd5, Md5List};
use crate::format::Archive;
use anyhow::{Context, Result, bail, ensure};
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};


pub(super) fn read_md5_list(path: &Path) -> BTreeMap<String, String> {
    let text = std::fs::read(path).map(|b| md5_list_text(&b)).unwrap_or_default();
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.starts_with(';') || l.len() < 34 {
                return None;
            }
            let (hash, rest) = l.split_at(32);
            let name = rest.trim().trim_start_matches('*').trim();
            let name = name.rsplit(['\\', '/']).next().unwrap_or(name);
            hash.chars().all(|c| c.is_ascii_hexdigit()).then(|| (name.to_ascii_lowercase(), hash.to_ascii_lowercase()))
        })
        .collect()
}

/// Checks the archives against the repack's MD5 list. Returns how many were fully checked
/// (fewer if the rest of the check was skipped through `skip`).
/// Checks the downloaded archives against the repack's MD5 list: all of them, or with `only`,
/// the ones the install uses (see `norm_path`).
pub(super) fn verify_md5(
    scan: &Scan,
    only: Option<&HashSet<String>>,
    cancel: &AtomicBool,
    skip: &AtomicBool,
    pause: &crate::pause::Pause,
    max_archives: usize,
    already_done: Option<&HashSet<String>>,
    verified: Option<&std::sync::Mutex<HashSet<String>>>,
    sink: &Sink,
) -> Result<usize> {
    let listed: Vec<&ScannedArchive> =
        scan.archives.iter().filter(|a| a.md5.is_some() && only.is_none_or(|o| o.contains(&norm_path(&a.archive.path)))).collect();
    let had_listed = !listed.is_empty();
    let todo: Vec<&ScannedArchive> = listed
        .into_iter()
        .filter(|a| already_done.is_none_or(|done| !done.contains(&a.archive.name().to_ascii_lowercase())))
        .collect();
    if todo.is_empty() {
        if had_listed {
            events::info(sink, "completed archives already passed their MD5 check; skipping their verification");
        } else {
            events::warn(sink, "no MD5 list found next to the archives; skipping verification");
        }
        return Ok(0);
    }
    let total: u64 = todo.iter().map(|a| a.archive.len).sum();
    sink(Event::Plan { jobs: todo.len(), compressed: total, output: 0 });
    let one = |a: &ScannedArchive| -> Result<bool> {
        let id = extract::next_job_id();
        let name = a.archive.name();
        let label = format!("checking {name}");
        sink(Event::JobStarted { id, label: label.clone(), method: "md5".into(), compressed: a.archive.len, output: 0 });
        let started = std::time::Instant::now();
        let mut f = std::fs::File::open(&a.archive.path)?;
        let mut ctx = md5::Context::new();
        let mut buf = vec![0u8; 8 << 20];
        let mut done = 0u64;
        loop {
            if !pause.wait_while_paused_checked(|| cancel.load(Ordering::Relaxed)) {
                bail!("cancelled");
            }
            if skip.load(Ordering::Relaxed) {
                sink(Event::JobFinished {
                    id,
                    label: name.clone(),
                    files: 0,
                    output: 0,
                    secs: pause.active_secs_since(started),
                    codecs: Vec::new(),
                    error: None,
                });
                return Ok(false);
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            ctx.consume(&buf[..n]);
            done += n as u64;
            sink(Event::JobProgress { id, done });
        }
        let got = format!("{:x}", ctx.finalize());
        let ok = Some(&got) == a.md5.as_ref();
        if ok && let Some(v) = verified {
            v.lock().unwrap().insert(name.to_ascii_lowercase());
        }
        sink(Event::JobFinished {
            id,
            label: name.clone(),
            files: 1,
            output: 0,
            secs: pause.active_secs_since(started),
            codecs: Vec::new(),
            error: (!ok).then(|| format!("MD5 mismatch: got {got}, expected {}", a.md5.as_deref().unwrap_or("?"))),
        });
        ensure!(ok, "{name} is damaged (MD5 mismatch); download it again");
        Ok(true)
    };
    let workers = if max_archives == 0 { todo.len() } else { todo.len().min(max_archives.max(1)) }.max(1);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<Result<bool>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| -> Vec<Result<bool>> {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(a) = todo.get(i) else { break };
                        out.push(one(a));
                    }
                    out
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|_| vec![Err(anyhow::anyhow!("verify thread panicked"))]))
            .collect()
    });
    let mut checked = 0;
    for r in results {
        checked += r? as usize;
    }
    if checked < todo.len() {
        events::info(sink, "archive check skipped; installed files are still checked against the repack's MD5 list");
    }
    Ok(checked)
}

/// Keys of the MD5 lists as they are in the game folder after the script ran (it may have
/// merged optional parts' lists into the main one), or None if there are none.
pub(super) fn md5_keys_on_disk(inno: &crate::inno::Setup, target: &Path) -> Option<HashSet<String>> {
    let mut list = Md5List::new();
    for f in &inno.files {
        let Some(rel) = f.app_relative() else { continue };
        if !rel.to_ascii_lowercase().ends_with(".md5") {
            continue;
        }
        let Ok(text) = std::fs::read(target.join(rel)) else { continue };
        let mut base: Vec<&str> = rel.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
        base.pop();
        parse_installed_md5(&md5_list_text(&text), &base, &mut list);
    }
    (!list.is_empty()).then(|| list.into_keys().collect())
}

/// The repack's list of installed-file MD5s shipped inside setup.exe (FitGirl:
/// `{app}\_Redist\fitgirl.md5`, lines like `<md5> *..\Game\file.dat` relative to the list's
/// own folder). With a selection, only the lists of selected components: a repack with a
/// language choice ships one list per language, all written to the same file.
pub(super) fn md5_list_from_setup(inno: &crate::inno::Setup, selected: Option<&std::collections::BTreeSet<String>>) -> Result<Option<Md5List>> {
    let mut list = Md5List::new();
    for f in inno.files.iter().filter(|f| f.has_data() && english_or_neutral(&f.languages)) {
        let Some(rel) = f.app_relative() else { continue };
        if let Some(sel) = selected
            && !f.components.is_empty()
            && !crate::setup_script::eval_components(&f.components, sel).unwrap_or(true)
        {
            continue;
        }
        // FitGirl ships optional parts' entries as `*.addon` next to the list (the installer
        // appends them when the part is installed).
        let lower = rel.to_ascii_lowercase();
        if !lower.ends_with(".md5") && !lower.ends_with(".addon") {
            continue;
        }
        let mut base: Vec<&str> = rel.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
        base.pop();
        parse_installed_md5(&md5_list_text(&inno.read(f)?), &base, &mut list);
    }
    Ok((!list.is_empty()).then_some(list))
}

/// The text of an MD5 list. Names that aren't plain ASCII are in an ANSI code page, not UTF-8:
/// 1251 in RimWorld's list ("Russian (Русский).tar", made on a Russian Windows), but 1252 in
/// EA SPORTS FC 27's ("Suporte Técnico.rtf": read as 1251 it was "TЙcnico", and 7 files were
/// reported missing although the install was identical). Lines that are valid UTF-8 are taken as
/// they are; each other line is read in the code page that makes real words of it (`ansi_line`).
pub(crate) fn md5_list_text(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    bytes
        .split_inclusive(|&b| b == b'\n')
        .map(|line| std::str::from_utf8(line).map(str::to_owned).unwrap_or_else(|_| ansi_line(line)))
        .collect()
}

/// A line in some ANSI code page: read in 1251 (Cyrillic, FitGirl's own), 1252 (Western) and
/// 1250 (Central European), the first that gives no word mixing Latin and Cyrillic letters and no
/// symbol inside a word. "Suporte T\xe9cnico" is "TЙcnico" in 1251 (a mixed word), "Técnico" in
/// 1252; "Russian (\xd0\xf3\xf1\xf1\xea\xe8\xe9)" is "Русский" in 1251, and on such a tie 1251 wins.
pub(super) fn ansi_line(bytes: &[u8]) -> String {
    [1251, 1252, 1250].into_iter().map(|cp| code_page(cp, bytes)).min_by_key(|s| oddness(s)).unwrap_or_default()
}

/// How unlike real names a decoded line is: words mixing Latin and Cyrillic letters count most,
/// then symbols inside words ("³" for Polish "ł" read as 1252).
pub(super) fn oddness(s: &str) -> usize {
    let latin = |c: char| c.is_ascii_alphabetic() || (('\u{c0}'..='\u{24f}').contains(&c) && c.is_alphabetic());
    let cyrillic = |c: char| ('\u{400}'..='\u{4ff}').contains(&c);
    let symbol = |c: char| !c.is_ascii() && !c.is_alphabetic() && !('\u{2010}'..='\u{206f}').contains(&c);
    s.split(|c: char| c.is_whitespace() || "\\/.,;:()[]{}_-+&'\"!?*#".contains(c))
        .map(|w| if w.chars().any(latin) && w.chars().any(cyrillic) { 1000 } else { w.chars().filter(|&c| symbol(c)).count() })
        .sum()
}

pub(super) fn code_page(cp: u32, bytes: &[u8]) -> String {
    use windows_sys::Win32::Globalization::MultiByteToWideChar;
    let Ok(len) = i32::try_from(bytes.len()) else { return String::from_utf8_lossy(bytes).into_owned() };
    // SAFETY: `bytes` is `len` bytes long; the second call writes at most `n` units into `wide`.
    let n = unsafe { MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0) };
    if n <= 0 {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut wide = vec![0u16; n as usize];
    let n = unsafe { MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n) };
    String::from_utf16_lossy(&wide[..n.max(0) as usize])
}

pub(super) fn parse_installed_md5(text: &str, base: &[&str], list: &mut Md5List) {
    for line in text.lines().map(str::trim) {
        if line.starts_with(';') {
            continue;
        }
        let (Some(hash), Some(rest)) = (line.get(..32), line.get(32..)) else { continue };
        let Some(md5) = parse_hex16(hash) else { continue };
        let mut parts: Vec<&str> = base.to_vec();
        let mut inside = true;
        for p in rest.trim().trim_start_matches('*').trim().split(['\\', '/']) {
            match p {
                "" | "." => {}
                ".." => inside &= parts.pop().is_some(),
                p => parts.push(p),
            }
        }
        if inside && !parts.is_empty() && parts.iter().all(|p| !p.contains(':')) {
            let path = parts.join("\\");
            list.insert(extract::md5_key(&path), ExpectedMd5::new(md5, path));
        }
    }
}

/// The checksum lines of an MD5 list, normalised (lower case, trimmed), for comparing lists.
pub(super) fn hash_lines(text: &str) -> HashSet<String> {
    text.lines()
        .map(str::trim)
        .filter_map(|l| {
            let (hash, rest) = (l.get(..32)?, l.get(32..)?);
            parse_hex16(hash)?;
            Some(format!("{} {}", hash.to_ascii_lowercase(), rest.trim().to_ascii_lowercase()))
        })
        .collect()
}

/// The component names in an Inno component expression ("bonus", "voice\french or text").
pub(super) fn component_words(expr: &str) -> impl Iterator<Item = String> + '_ {
    expr.split(|c: char| c.is_whitespace() || c == '(' || c == ')')
        .map(str::to_ascii_lowercase)
        .filter(|w| !w.is_empty() && !matches!(w.as_str(), "and" | "or" | "not"))
}

/// A game folder with this repack's game already installed.
#[derive(Debug, Clone)]
pub struct InstalledGame {
    /// Files the game's own list names (all present).
    pub files: usize,
    /// Optional components whose file lists are already merged into the game's list.
    pub parts: std::collections::BTreeSet<String>,
    /// Whether the game folder still has its file list (`_Redist\fitgirl.md5`).
    pub list: bool,
}

/// Checks that `target` has this repack's game installed, by its own installer or by
/// arc-unpack (both leave the repack's file list, `_Redist\fitgirl.md5`): the list is there,
/// matches this repack's, and every file it names exists. Adding optional parts needs that.
pub fn find_installed(inno: &crate::inno::Setup, target: &Path) -> Result<InstalledGame> {
    let is_list = |f: &&crate::inno::SetupFile| {
        f.has_data() && english_or_neutral(&f.languages) && f.app_relative().is_some_and(|r| r.to_ascii_lowercase().ends_with(".md5"))
    };
    let lists: Vec<&crate::inno::SetupFile> = inno.files.iter().filter(is_list).collect();
    ensure!(!lists.is_empty(), "this repack has no file list, so an installed copy of its game can't be recognised");
    let (mut files, mut have, mut list_found) = (0, HashSet::new(), true);
    for f in lists {
        let rel = f.app_relative().unwrap_or_default();
        let ours = md5_list_text(&inno.read(f)?);
        // The game's own copy of the list; people often delete `_Redist` after installing.
        let on_disk = std::fs::read(target.join(crate::inno::safe_dest(rel)?)).ok().map(|b| hash_lines(&md5_list_text(&b)));
        if let Some(on_disk) = &on_disk {
            ensure!(
                hash_lines(&ours).is_subset(on_disk),
                "{} has a different version of this game: its file list doesn't match this repack's",
                target.display()
            );
        }
        let mut base: Vec<&str> = rel.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
        base.pop();
        let mut list = Md5List::new();
        parse_installed_md5(&ours, &base, &mut list);
        let mut missing: Vec<&str> = list.values().filter(|e| !target.join(&e.path).is_file()).map(|e| e.path.as_str()).collect();
        missing.sort();
        ensure!(missing.len() < list.len(), "the game isn't installed in {}", target.display());
        ensure!(
            missing.is_empty(),
            "{} of the game's {} files are missing from {} (e.g. {}): install the base game first",
            missing.len(),
            list.len(),
            target.display(),
            missing.first().unwrap_or(&"")
        );
        if on_disk.is_none() {
            // No list to compare: check a few of the game's smallest files instead (quick), so a
            // different version of the game isn't mistaken for this one.
            let mut sized: Vec<(u64, &ExpectedMd5)> =
                list.values().map(|e| (std::fs::metadata(target.join(&e.path)).map(|m| m.len()).unwrap_or(0), e)).collect();
            sized.sort_by_key(|(len, e)| (*len, e.path.clone()));
            for (_, e) in sized.iter().filter(|(len, _)| *len > 0).take(8) {
                let got = extract::md5_of_file(&target.join(&e.path))?;
                ensure!(
                    got == e.md5,
                    "{} has a different version of this game: {} doesn't match this repack's file list",
                    target.display(),
                    e.path
                );
            }
            list_found = false;
        }
        files += list.len();
        have.extend(on_disk.unwrap_or_default());
    }
    let mut parts = std::collections::BTreeSet::new();
    for f in inno.files.iter().filter(|f| f.has_data() && !f.components.is_empty()) {
        if f.app_relative().is_some_and(|r| r.to_ascii_lowercase().ends_with(".addon")) {
            let lines = hash_lines(&md5_list_text(&inno.read(f)?));
            if !lines.is_empty() && lines.is_subset(&have) {
                parts.extend(component_words(&f.components));
            }
        }
    }
    Ok(InstalledGame { files, parts, list: list_found })
}

/// Adding parts: FitGirl's installer merges each installed part's file list (`*.addon`) into
/// the game's (`copy /b fitgirl.md5+*.addon`) as its very last step, which belongs to the base
/// game's archives and is left out. The same merge, byte for byte (a list already merged is
/// left alone). Returns the merged lists' entries, to check the part's files against.
pub(super) fn merge_part_lists(inno: &crate::inno::Setup, target: &Path, selected: &std::collections::BTreeSet<String>) -> Result<HashSet<String>> {
    let mut keys = HashSet::new();
    let dir_of = |rel: &str| rel.rsplit_once(['\\', '/']).map(|(d, _)| d.to_ascii_lowercase()).unwrap_or_default();
    for f in inno.files.iter().filter(|f| f.has_data() && english_or_neutral(&f.languages) && !f.components.is_empty()) {
        let Some(rel) = f.app_relative() else { continue };
        if !rel.to_ascii_lowercase().ends_with(".addon") || !crate::setup_script::eval_components(&f.components, selected).unwrap_or(false) {
            continue;
        }
        let addon = inno.read(f)?;
        let mut base: Vec<&str> = rel.split(['\\', '/']).filter(|p| !p.is_empty()).collect();
        base.pop();
        let mut list = Md5List::new();
        parse_installed_md5(&md5_list_text(&addon), &base, &mut list);
        keys.extend(list.into_keys());
        let game_list = inno.files.iter().filter_map(|g| g.app_relative()).find(|r| r.to_ascii_lowercase().ends_with(".md5") && dir_of(r) == dir_of(rel));
        // (No list when `_Redist` was deleted after installing: nothing to merge into.)
        if let Some(list_rel) = game_list
            && let Ok(mut text) = std::fs::read(target.join(crate::inno::safe_dest(list_rel)?))
        {
            let path = target.join(crate::inno::safe_dest(list_rel)?);
            if !hash_lines(&md5_list_text(&addon)).is_subset(&hash_lines(&md5_list_text(&text))) {
                text.extend_from_slice(&addon);
                std::fs::write(&path, text).with_context(|| format!("write {}", path.display()))?;
            }
        }
        let _ = std::fs::remove_file(target.join(crate::inno::safe_dest(rel)?));
    }
    Ok(keys)
}

/// Adding parts: game files an archive would replace are moved into `backup` first (same paths
/// relative to the game folder), so they can be put back by hand. Returns how many were moved.
pub(super) fn back_up_replaced(archive: &Archive, out: &Path, base: Option<&str>, game: &Path, backup: &Path) -> Result<usize> {
    let mut moved = 0;
    let prefix = base.map(|b| format!("{}/", b.replace('\\', "/").trim_matches('/').to_ascii_lowercase()));
    for e in archive.entries.iter().filter(|e| !e.is_dir) {
        let rel = match &prefix {
            // Only this part of the archive is extracted, without the prefix.
            Some(p) if e.path.to_ascii_lowercase().starts_with(p.as_str()) => &e.path[p.len()..],
            Some(_) => continue,
            None => e.path.as_str(),
        };
        let dest = extract::safe_join(out, rel)?;
        if !dest.is_file() {
            continue;
        }
        let inside = dest.strip_prefix(game).map(Path::to_path_buf).unwrap_or_else(|_| PathBuf::from(rel));
        let to = backup.join(inside);
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&dest, &to).with_context(|| format!("move {} to {}", dest.display(), to.display()))?;
        moved += 1;
    }
    Ok(moved)
}

pub(super) fn parse_hex16(s: &str) -> Option<[u8; 16]> {
    let mut out = [0u8; 16];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

pub(super) struct Md5Check {
    pub(super) ok: usize,
    /// Of `ok`: hashed after extraction instead of while being written.
    pub(super) after: usize,
    pub(super) problems: Vec<String>,
    pub(super) notes: Vec<String>,
}

/// Completes the MD5 check. Files whose hash matched while they were written only need to
/// still exist; everything else (written by unarc.dll, skipped by a resumed run, or
/// mismatched at write time and possibly replaced later) is hashed from disk now. Missing
/// files are problems, except, with `in_archives`, those no archive here contains (optional
/// parts not downloaded), which are only noted. So are mismatches `unpatched` explains: files an
/// RTPatch step couldn't find (see `rtpatch`) that are still exactly as they were before it.
#[allow(dead_code)]
pub(super) fn check_md5_list(
    entries: &[(&String, &ExpectedMd5)],
    target: &Path,
    in_archives: Option<&HashSet<String>>,
    unpatched: Option<&crate::rtpatch::Unpatched>,
    cancel: &AtomicBool,
) -> Md5Check {
    check_md5_list_paused(entries, target, in_archives, unpatched, cancel, &crate::pause::Pause::default(), &crate::events::null_sink())
}

pub(super) fn check_md5_list_paused(
    entries: &[(&String, &ExpectedMd5)],
    target: &Path,
    in_archives: Option<&HashSet<String>>,
    unpatched: Option<&crate::rtpatch::Unpatched>,
    cancel: &AtomicBool,
    pause: &crate::pause::Pause,
    sink: &Sink,
) -> Md5Check {
    let mut check = Md5Check { ok: 0, after: 0, problems: Vec::new(), notes: Vec::new() };
    let path_of = |x: &ExpectedMd5| target.join(x.path.replace('/', "\\"));
    let mut todo = Vec::new();
    let mut gone = Vec::new();
    for &(key, x) in entries {
        if x.checked.load(Ordering::Relaxed) && x.matched.load(Ordering::Relaxed) {
            if path_of(x).is_file() {
                check.ok += 1;
            } else {
                gone.push((key, x));
            }
        } else {
            todo.push((key, x));
        }
    }
    // Largest first: one thread hashes a file, so the biggest one decides when the check ends,
    // and it shouldn't start after a thread's share of the others.
    todo.sort_by_cached_key(|&(_, x)| std::cmp::Reverse(std::fs::metadata(path_of(x)).map(|m| m.len()).unwrap_or(0)));
    let sizes: Vec<u64> = todo.iter().map(|&(_, x)| std::fs::metadata(path_of(x)).map(|m| m.len()).unwrap_or(0)).collect();
    let bytes_total: u64 = sizes.iter().sum();
    sink(Event::CheckStarted { files: todo.len(), bytes: bytes_total });
    let next = std::sync::atomic::AtomicUsize::new(0);
    let next_check_id = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
    let todo_ref = &todo;
    let sizes_ref = &sizes;
    let sink = Sink::clone(sink);
    let mut results: Vec<(usize, Result<[u8; 16], String>)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        if !pause.wait_while_paused_checked(|| cancel.load(Ordering::Relaxed)) {
                            break;
                        }
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= todo_ref.len() || cancel.load(Ordering::Relaxed) {
                            break;
                        }
                        let path = path_of(todo_ref[i].1);
                        let id = next_check_id.fetch_add(1, Ordering::Relaxed);
                        sink(Event::CheckFile {
                            id,
                            path: todo_ref[i].1.path.clone(),
                            size: sizes_ref.get(i).copied().unwrap_or(0),
                        });
                        let r = extract::md5_of_file_reporting(&path, Some(pause), Some(cancel), |done| {
                            sink(Event::CheckFileProgress { id, done });
                        });
                        sink(Event::CheckFileDone { id });
                        out.push((i, r.map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { String::new() } else { e.to_string() })));
                    }
                    out
                })
            })
            .collect();
        workers.into_iter().flat_map(|w| w.join().unwrap_or_default()).collect()
    });
    let base = todo.len();
    todo.extend(gone);
    results.extend((base..todo.len()).map(|i| (i, Err(String::new()))));
    let (mut missing, mut absent, mut bad, mut left) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (i, r) in results {
        let (key, x) = todo[i];
        match r {
            Ok(md5) if md5 == x.md5 => {
                check.ok += 1;
                check.after += 1;
            }
            Ok(md5) if unpatched.is_some_and(|u| u.files.get(key.as_str()) == Some(&md5)) => left.push(x.path.clone()),
            Ok(_) => bad.push(format!("{} (MD5 mismatch with the repack's list)", x.path)),
            Err(e) if e.is_empty() && in_archives.is_none_or(|a| a.contains(key.as_str())) => missing.push(x.path.clone()),
            Err(e) if e.is_empty() => absent.push(x.path.clone()),
            Err(e) => bad.push(format!("{}: {e}", x.path)),
        }
    }
    let sample = |v: &[String]| v.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    check.problems.extend(bad);
    if !missing.is_empty() {
        check.problems.push(format!("{} files from the archives are missing: {}", missing.len(), sample(&missing)));
    }
    if !absent.is_empty() {
        check.notes.push(format!(
            "{} files in the repack's MD5 list are in none of the archives here (made by the installer's own \
             post-processing, or optional parts not downloaded): {}",
            absent.len(),
            sample(&absent)
        ));
    }
    if let Some(u) = unpatched
        && !left.is_empty()
    {
        left.sort();
        check.notes.push(crate::rtpatch::note(&left, u));
    }
    check
}

/// Whether an Inno `Languages:` expression includes English (or is empty = every language).
/// The silent default is the installer's first language; repacks list English as "en"/"english".
pub fn english_or_neutral(languages: &str) -> bool {
    let words: Vec<String> = languages
        .split(|c: char| c.is_whitespace() || c == ',' || c == '(' || c == ')')
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    words.is_empty() || words.iter().any(|w| w == "en" || w == "eng" || w.starts_with("english"))
}

/// Writes the files the installer itself puts in the game folder (`{app}\...`): launcher
/// stubs, `_Redist` tools, the MD5 list. Same choice as a default silent install: English or
/// language-neutral entries of every component (all archives get installed too). Entries that
/// depend on a task or a script check are skipped and reported. Files the archives already
/// produced are left alone (the installer writes these first, then the archives overwrite).
pub(super) fn install_setup_files(
    inno: &crate::inno::Setup,
    target: &Path,
    sink: &Sink,
    selected: Option<&std::collections::BTreeSet<String>>,
    parts_only: bool,
) -> Result<usize> {
    let mut skipped = Vec::new();
    // `[Dirs]` first, as Inno makes them: a step may run in one before any archive fills it
    // (NARUTO X BORUTO's build01.bat in {app}\data\launch failed to start without it).
    let mut made = 0;
    for d in &inno.dirs {
        let Some(rel) = d.app_relative() else { continue };
        if !english_or_neutral(&d.languages) || (parts_only && d.components.is_empty()) {
            continue;
        }
        if let Some(sel) = selected
            && !d.components.is_empty()
            && !crate::setup_script::eval_components(&d.components, sel).unwrap_or(true)
        {
            continue;
        }
        if !d.tasks.is_empty() || !d.check.is_empty() {
            skipped.push(format!("{rel}\\ (depends on {})", if d.check.is_empty() { &d.tasks } else { &d.check }));
            continue;
        }
        let path = target.join(crate::inno::safe_dest(rel)?);
        if !path.is_dir() {
            std::fs::create_dir_all(&path).with_context(|| format!("create {}", path.display()))?;
            made += 1;
        }
    }
    if made > 0 {
        events::info(sink, format!("{made} folders from setup.exe's [Dirs] made in the game folder"));
    }
    let written = inno.extract_with(|f| {
        let Some(rel) = f.app_relative() else { return Ok(None) };
        if !english_or_neutral(&f.languages) {
            return Ok(None);
        }
        // Adding parts: only the parts' own files. Their file lists (`*.addon`) are merged into
        // the game's list afterwards, and the base game's files are left as they are (also when
        // the player deleted some, such as `_Redist`).
        if parts_only && (f.components.is_empty() || rel.to_ascii_lowercase().ends_with(".addon")) {
            return Ok(None);
        }
        if let Some(sel) = selected
            && !f.components.is_empty()
            && !crate::setup_script::eval_components(&f.components, sel).unwrap_or(true)
        {
            return Ok(None);
        }
        if !f.tasks.is_empty() || !f.check.is_empty() {
            skipped.push(format!("{rel} (depends on {})", if f.check.is_empty() { &f.tasks } else { &f.check }));
            return Ok(None);
        }
        let path = target.join(crate::inno::safe_dest(rel)?);
        Ok((!path.exists()).then_some(path))
    })?;
    for s in skipped {
        events::warn(sink, format!("not installed from setup.exe: {s}"));
    }
    if !written.is_empty() {
        events::info(sink, format!("{} files from setup.exe written to the game folder", written.len()));
    }
    Ok(written.len())
}

