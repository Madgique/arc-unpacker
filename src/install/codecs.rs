//! Preparing and checking the installer's codec folder in the cache.

use crate::events::{self, Sink};
use anyhow::{Context, Result, bail, ensure};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};


/// Extracts the installer's codecs into the cache (once per installer) and returns the
/// generated config path. A cache made before is used only as setup.exe made it
/// (`check_codec_cache`); otherwise it is made again.
pub fn prepare_codecs(setup: &Path, cache_dir: &Path, sink: &Sink) -> Result<PathBuf> {
    let bytes = std::fs::read(setup)?;
    let key = sha1_smol::Sha1::from(&bytes).digest().to_string()[..12].to_string();
    let root = cache_dir.join("codecs").join(&key);
    let config = root.join("codecs.toml");
    let (unpacked, originals, work) = (root.join("setup"), root.join("originals"), root.join("work"));
    let inno = crate::inno::Setup::parse(bytes).with_context(|| format!("read {}", setup.display()))?;
    let files = inno.extracted_files()?;
    let codec_dir = unpacked.join(codec_folder(&files));
    // Nothing on the way to what the cache holds may be a link: arc-unpack deletes, writes and
    // runs there as administrator (see `no_links_below`).
    for p in [&unpacked, &originals, &work, &config, &root.join(".ready")] {
        no_links_below(cache_dir, p)?;
    }
    let reuse = root.join(".ready").is_file()
        && config.is_file()
        && match check_codec_cache(&unpacked, &originals, &files) {
            Ok(()) => true,
            Err(e) => {
                events::info(sink, format!("the prepared codecs in {} are not setup.exe's ({e:#}): extracting them again", root.display()));
                false
            }
        };
    if reuse {
        events::info(sink, format!("using prepared codecs in {} (checked against setup.exe)", root.display()));
        remake_edited(&unpacked, &originals, &files, &work)?;
    } else {
        events::info(sink, format!("extracting codecs from {}", setup.display()));
        let _ = std::fs::remove_file(root.join(".ready"));
        // Into folders made just now: a file left there because it can't be deleted (any
        // program of the user's can make a file of its own so) would run beside the codecs.
        fresh_dir(cache_dir, &unpacked)?;
        fresh_dir(cache_dir, &originals)?;
        let extracted = inno.extract_all(&unpacked)?;
        events::info(sink, format!("{} installer files extracted (SHA-1 verified)", extracted.len()));
        // The files edited next, as unpacked: what the next run checks and remakes them from.
        for (rel, name) in edited(&files) {
            std::fs::create_dir_all(&originals)?;
            std::fs::copy(unpacked.join(rel), originals.join(name))?;
        }
        // CLS.ini carries "{app}" placeholders the installer fills in (temp folders for codecs).
        for name in ["CLS.ini", "cls.ini"] {
            let p = codec_dir.join(name);
            if let Ok(b) = std::fs::read(&p) {
                std::fs::write(&p, fill_app(&b, &work))?;
                break;
            }
        }
        let (_, physical) = crate::guard::memory();
        if let Some(note) = crate::memlimit::make_safe(&codec_dir, physical) {
            events::info(sink, note);
        }
    }
    std::fs::create_dir_all(&work)?;
    // Made again each time, as it names the programs the codecs run (and make_safe may have
    // changed arc.ini's commands, which it holds).
    let toml = if codec_dir.join("arc.ini").is_file() {
        crate::arcini::to_toml(&codec_dir.join("arc.ini"))?
    } else {
        let mut t = format!("codec_dir = '{}'\n", codec_dir.display());
        if codec_dir.join("unarc.dll").is_file() {
            t.push_str("unarc = 'unarc.dll'\n");
        }
        t
    };
    if std::fs::read_to_string(&config).ok().as_deref() != Some(toml.as_str()) {
        std::fs::write(&config, toml)?;
    }
    if !reuse {
        std::fs::write(root.join(".ready"), "")?;
    }
    Ok(config)
}

/// Errs when a folder or file on the way from `root` (not itself) to `path` is a link (a
/// junction or symbolic link; mklink /J needs no administrator rights). arc-unpack's own folder
/// is the user's, and arc-unpack deletes, writes and runs things there as administrator:
/// through a link, `codecs\<key>` (its key is the SHA-1 of the repack's setup.exe, which any
/// program can read) could lead to C:\Program Files\<Vendor>, whose `setup` folder would be
/// deleted and filled, and that link would stay for every later install.
///
/// Only what isn't there passes unread: a link can be made that can't be read (its permissions
/// and its folder's deny reading them, which they may for Everyone, administrators too) while a
/// path through it still leads on, so one that can't be checked is an error too.
pub(super) fn no_links_below(root: &Path, path: &Path) -> Result<()> {
    for p in path.ancestors().take_while(|p| p.starts_with(root) && *p != root) {
        match std::fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_symlink() => {
                bail!("{} is a link to another place, which arc-unpack doesn't follow in its own folders: delete the link and try again", p.display())
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => bail!("{} can't be checked for a link to another place ({e}), so arc-unpack doesn't use it: delete it and try again", p.display()),
        }
    }
    Ok(())
}

/// Makes `dir` (in `cache_dir`, through no link) an empty folder made just now, or errs. What
/// was in it is removed; what can't be removed (a file any program of the user's can make
/// undeletable through its permissions, and keep there) is never used beside the files put
/// there next.
pub(super) fn fresh_dir(cache_dir: &Path, dir: &Path) -> Result<()> {
    no_links_below(cache_dir, dir)?;
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        bail!("{} holds files arc-unpack can't delete ({e}), so it isn't used: delete the folder and try again", dir.display());
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::create_dir(dir).with_context(|| format!("create {}", dir.display()))
}

/// A file the installer unpacks into the codec cache's `setup` folder: its path there, size and
/// SHA-1 (from setup.exe, `inno::Setup::extracted_files`).
pub(super) type SetupFileSum = (PathBuf, u64, [u8; 20]);

/// The codec folder, relative to the cache's `setup` folder: Inno's {tmp}, where installers put
/// their codecs, or the folder itself for other layouts.
pub(super) fn codec_folder(files: &[SetupFileSum]) -> PathBuf {
    let in_tmp = files.iter().any(|(rel, ..)| rel.components().next().is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("tmp")));
    PathBuf::from(if in_tmp { "tmp" } else { "" })
}

/// The installer's files that `prepare_codecs` edits after unpacking them, CLS.ini (its {app}
/// placeholders, `memlimit::make_safe`) and arc.ini (`make_safe`) in the codec folder: their
/// paths, and the lowercased names their originals are kept under in the cache's `originals`.
pub(super) fn edited(files: &[SetupFileSum]) -> Vec<(&Path, String)> {
    let folder = codec_folder(files);
    let mut out: Vec<(&Path, String)> = Vec::new();
    for (rel, ..) in files {
        let name = rel.file_name().unwrap_or_default().to_string_lossy().to_ascii_lowercase();
        if rel.parent() == Some(folder.as_path()) && (name == "cls.ini" || name == "arc.ini") && !out.iter().any(|(_, n)| *n == name) {
            out.push((rel, name));
        }
    }
    out
}

/// CLS.ini with its "{app}" placeholders filled in with `work`, as the installer fills them in.
pub(super) fn fill_app(cls_ini: &[u8], work: &Path) -> Vec<u8> {
    String::from_utf8_lossy(cls_ini).replace("{app}", &work.to_string_lossy()).into_bytes()
}

pub(super) fn sha1_file(path: &Path) -> std::io::Result<[u8; 20]> {
    let mut f = std::fs::File::open(path)?;
    let mut h = sha1_smol::Sha1::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match f.read(&mut buf)? {
            0 => return Ok(h.digest().bytes()),
            n => h.update(&buf[..n]),
        }
    }
}

/// Errs, saying why, unless the codec cache's `setup` folder (`unpacked`) holds what
/// `prepare_codecs` made from the installer, `files`: each of them, of its size and SHA-1 (the
/// CLS.ini and arc.ini it edits, by their originals in `originals`), and nothing else (no links
/// either) but arc-unpack's own xtool plugin, which `helpers::place_xtool_timer` puts there.
///
/// The cache is in the user's own folder: any program the user runs can change it without
/// administrator rights, and arc-unpack runs the codecs there as administrator. A codec
/// swapped, an arc.ini command added or a DLL planted beside a codec (Windows looks in a
/// program's own folder first for the DLLs it needs, and a cls-*.dll in the codec folder is
/// taken as a codec) would otherwise stay there for every later install from the same
/// setup.exe, and a fresh download of the repack doesn't replace it. Checked when a run starts;
/// the codec tools a repack's archives unpack into the folder are taken out again when the
/// install ends (`CodecTools`).
pub(super) fn check_codec_cache(unpacked: &Path, originals: &Path, files: &[SetupFileSum]) -> Result<()> {
    // By lowercased path, as Windows compares names; where several files go to one path, the
    // last one written is what is there.
    let key = |p: &Path| p.components().map(|c| c.as_os_str().to_string_lossy().to_lowercase()).collect::<Vec<_>>().join("\\");
    let mut want: HashMap<String, (u64, [u8; 20])> = HashMap::new();
    for (rel, size, sha1) in files {
        want.insert(key(rel), (*size, *sha1));
    }
    let edited = edited(files);
    let same = |path: &Path, &(size, sha1): &(u64, [u8; 20])| std::fs::metadata(path).is_ok_and(|m| m.len() == size) && sha1_file(path).is_ok_and(|s| s == sha1);
    let mut found = 0;
    let mut todo = vec![PathBuf::new()];
    while let Some(dir) = todo.pop() {
        for e in std::fs::read_dir(unpacked.join(&dir)).with_context(|| format!("read {}", unpacked.join(&dir).display()))? {
            let e = e?;
            let rel = dir.join(e.file_name());
            let path = unpacked.join(&rel);
            let kind = e.file_type()?;
            if kind.is_dir() {
                todo.push(rel);
                continue;
            }
            ensure!(kind.is_file(), "{} is a link", rel.display());
            let Some(sum) = want.get(&key(&rel)) else {
                if e.file_name().eq_ignore_ascii_case(crate::helpers::XTOOL_TIMER) {
                    // Put back from arc-unpack's own copy by `place_xtool_timer` before xtool
                    // runs, when arc-unpack tunes the codecs (otherwise left alone, and loaded
                    // by xtool): so arc-unpack's own copy stays, any other goes.
                    if !crate::helpers::is_embedded_copy(crate::helpers::XTOOL_TIMER, &path) {
                        std::fs::remove_file(&path).with_context(|| format!("{} is not arc-unpack's own", rel.display()))?;
                    }
                    continue;
                }
                bail!("{} is not one of setup.exe's files", rel.display());
            };
            found += 1;
            // (An edited file is checked through its original, below.)
            ensure!(edited.iter().any(|(r, _)| key(r) == key(&rel)) || same(&path, sum), "{} is not setup.exe's", rel.display());
        }
    }
    ensure!(found == want.len(), "{} of setup.exe's files are missing", want.len() - found);
    for (rel, name) in &edited {
        ensure!(same(&originals.join(name), &want[&key(rel)]), "the original of {} is not setup.exe's", rel.display());
    }
    Ok(())
}

/// Makes CLS.ini and arc.ini in a checked codec cache (`check_codec_cache`) what `prepare_codecs`
/// made of their originals: CLS.ini's {app} filled in with `work`, then `memlimit::make_safe`'s
/// edits. Each is written only when it differs, so another install using the cache meanwhile
/// never reads a half-edited one.
pub(super) fn remake_edited(unpacked: &Path, originals: &Path, files: &[SetupFileSum], work: &Path) -> Result<()> {
    let codec_dir = unpacked.join(codec_folder(files));
    for (rel, name) in edited(files) {
        let original = std::fs::read(originals.join(&name))?;
        let filled = if name == "cls.ini" { fill_app(&original, work) } else { original };
        let want = crate::memlimit::safe_ini(&codec_dir, &name, &filled).unwrap_or(filled);
        let path = unpacked.join(rel);
        if std::fs::read(&path).ok().as_deref() != Some(want.as_slice()) {
            std::fs::write(&path, want)?;
        }
    }
    Ok(())
}

