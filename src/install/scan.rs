//! Scanning a repack folder and planning space needs for its archives.

use super::checksums::read_md5_list;
use super::codecs::prepare_codecs;
use super::{Role, Scan, ScannedArchive};

use crate::config::Config;
use crate::events::{self};
use crate::format::Archive;
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};


pub(super) fn has_prefix(path: &Path, magic: &[u8]) -> bool {
    let mut buf = vec![0u8; magic.len()];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut buf)).is_ok() && buf == magic
}

/// The repack's installer: `setup.exe`, or else the first Inno Setup program in the folder (older
/// repacks call it `setup-multi6.exe` and the like).
pub fn find_setup(repack_dir: &Path) -> Option<PathBuf> {
    let plain = repack_dir.join("setup.exe");
    if plain.is_file() {
        return Some(plain);
    }
    let mut exes: Vec<PathBuf> = std::fs::read_dir(repack_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
        .collect();
    exes.sort();
    exes.into_iter().find(|p| is_inno_setup(p))
}

pub(super) fn is_inno_setup(path: &Path) -> bool {
    // The offset-table magic sits in the loader's resources, well inside the first megabytes.
    std::fs::read(path).map(|b| b.windows(12).any(|w| w == b"rDlPtS\xcd\xe6\xd7{\x0b*")).unwrap_or(false)
}

/// Lowercased, '/'-separated relative program paths that the codec config runs from a
/// subfolder, e.g. `xtool3/xtool.exe` (those folders come from codec-tool archives).
pub(super) fn referenced_tool_paths(cfg: &Config) -> HashSet<String> {
    let mut out = HashSet::new();
    for spec in cfg.methods.values() {
        if let Some(cmd) = &spec.cmd
            && let Some(prog) = crate::config::split_cmdline(cmd).into_iter().next()
        {
            let p = prog.replace('\\', "/").to_ascii_lowercase();
            if p.contains('/') && !Path::new(&prog).is_absolute() {
                out.insert(p.trim_start_matches("./").to_string());
            }
        }
    }
    out
}

pub(super) fn classify(a: &Archive, tools: &HashSet<String>) -> Role {
    let files = || a.entries.iter().filter(|e| !e.is_dir);
    if files().any(|e| tools.contains(&e.path.replace('\\', "/").to_ascii_lowercase())) {
        return Role::CodecTools;
    }
    let scripts = files().any(|e| {
        let p = e.path.to_ascii_lowercase();
        p.ends_with(".bat") || p.ends_with(".cmd")
    });
    if scripts && a.total_size() < 64 << 20 {
        return Role::Scripts;
    }
    Role::Game
}

/// Looks at a repack folder without changing anything. `cfg` (if prepared already) refines
/// the codec-tool classification.
pub fn scan(repack_dir: &Path, cfg: Option<&Config>) -> Result<Scan> {
    let mut setup = None;
    let mut archives = Vec::new();
    let mut md5_file = None;
    let mut entries: Vec<PathBuf> = std::fs::read_dir(repack_dir)
        .with_context(|| format!("read {}", repack_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in &entries {
        if p.is_dir() {
            if md5_file.is_none()
                && let Ok(rd) = std::fs::read_dir(p)
            {
                md5_file = rd.flatten().map(|e| e.path()).find(|f| f.extension().is_some_and(|x| x.eq_ignore_ascii_case("md5")));
            }
            continue;
        }
        let ext = p.extension().map(|x| x.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if ext == "md5" && md5_file.is_none() {
            md5_file = Some(p.clone());
        } else if ext == "exe" && setup.is_none() && is_inno_setup(p) {
            setup = Some(p.clone());
        } else if has_prefix(p, b"ArC\x01") {
            archives.push(Archive::open(p)?);
        }
    }
    ensure!(!archives.is_empty(), "no FreeArc archives found in {}", repack_dir.display());
    let md5s = md5_file.as_deref().map(read_md5_list).unwrap_or_default();
    let tools = cfg.map(referenced_tool_paths).unwrap_or_default();
    let archives = archives
        .into_iter()
        .map(|a| {
            let role = classify(&a, &tools);
            let md5 = md5s.get(&a.name().to_ascii_lowercase()).cloned();
            ScannedArchive { archive: a, role, md5 }
        })
        .collect();
    Ok(Scan { setup, archives, md5_file, codec_dir: cfg.map(|c| c.codec_dir()) })
}

/// `scan` after preparing the codecs (cached, so cheap after the first time), so that
/// codec-tool archives are recognized. Falls back to a plain scan without an installer.
pub fn scan_prepared(repack_dir: &Path, cache_dir: &Path) -> Result<Scan> {
    let first = scan(repack_dir, None)?;
    let Some(setup) = first.setup.clone() else { return Ok(first) };
    let cfg = Config::load(&prepare_codecs(&setup, cache_dir, &events::null_sink())?)?;
    scan(repack_dir, Some(&cfg))
}

/// Space the install needs (everything the needed archives hold; inner archives are extracted
/// and deleted again) and the compressed bytes it reads. Without a plan: every archive.
pub fn needed_size(scan: &Scan, needed: Option<&crate::setup_script::Preflight>) -> (u64, u64) {
    install_need(scan, needed, None, None)
}

/// Like [`needed_size`], optionally limited to `--archives` and reduced by files already in
/// `target` (a retry that overwrites a full-size file needs no more room for it).
pub fn install_need(scan: &Scan, needed: Option<&crate::setup_script::Preflight>, only: Option<&[String]>, target: Option<&Path>) -> (u64, u64) {
    // Script paths can carry doubled separators ("R:\\fg-01.bin" from "{src}\\..." with
    // {src} = "R:\\"): compare normalized, case-insensitively.
    let needed: Option<Vec<String>> = needed.map(|n| n.needed.iter().map(|x| norm_path(x)).collect());
    let archives = scan.archives.iter().filter(|a| {
        needed.as_ref().is_none_or(|n| n.contains(&norm_path(&a.archive.path))) && archive_wanted(&a.archive.path, only)
    });
    let packed = archives.clone().map(|a| a.archive.len).sum();
    let bytes = archives.map(|a| match target {
        Some(dir) if dir.as_os_str().len() > 0 => remaining_for_archive(&a.archive, dir),
        _ => unpacked_size(&a.archive),
    }).sum();
    (bytes, packed)
}

/// File names from a comma/semicolon list (`fg-03.bin, fg-04.bin`), for `--archives` / the window.
pub fn parse_archive_names(s: &str) -> Option<Vec<String>> {
    let names: Vec<String> = s
        .split(|c| c == ',' || c == ';')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(|x| Path::new(x).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| x.to_string()))
        .collect();
    (!names.is_empty()).then_some(names)
}

/// Whether this archive is one `--archives` asked to unpack (`None` = every archive).
pub fn archive_wanted(archive: &Path, only: Option<&[String]>) -> bool {
    let Some(only) = only else { return true };
    let name = archive.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    only.iter().any(|n| {
        let n = Path::new(n).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_else(|| n.clone());
        n.eq_ignore_ascii_case(&name)
    })
}

/// Bytes still needed for `archive`'s files under `target`: each file's size less what is
/// already there (same path under `target` or `target\game`, which is where FitGirl scripts put them).
pub(super) fn remaining_for_archive(a: &Archive, target: &Path) -> u64 {
    if a.unlisted.is_some() {
        return a.len;
    }
    a.entries.iter().filter(|e| !e.is_dir).map(|e| {
        let have = existing_entry_bytes(target, &e.path).min(e.size);
        e.size.saturating_sub(have)
    }).sum()
}

pub(super) fn existing_entry_bytes(target: &Path, rel: &str) -> u64 {
    let rel = rel.replace('/', "\\");
    for p in [target.join(&rel), target.join("game").join(&rel)] {
        if let Ok(m) = std::fs::metadata(p) {
            return m.len();
        }
    }
    0
}

/// What an archive unpacks to, for the space check. One whose directory arc-unpack can't read
/// (`Archive::unlisted`) counts its own size: a guess, nothing more is known before unarc.dll
/// reads it.
pub(super) fn unpacked_size(a: &Archive) -> u64 {
    if a.unlisted.is_some() { a.len } else { a.total_size() }
}

/// A path for comparing: absolute, normalized (script paths can carry doubled separators) and
/// lower case.
pub(super) fn norm_path(p: &Path) -> String {
    let p = std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
    p.components().collect::<PathBuf>().to_string_lossy().to_lowercase()
}

