//! Windows path normalisation, 8.3 short names and command-line splitting.

use anyhow::Result;
use std::path::{Path, PathBuf};


/// A cmd command line's `&&`-chained commands (quotes respected); None if it uses `&` alone.
pub(super) fn split_and_and(line: &str) -> Option<Vec<&str>> {
    let (mut out, mut start, mut quoted) = (Vec::new(), 0, false);
    let b = line.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => quoted = !quoted,
            b'&' if !quoted => {
                if b.get(i + 1) != Some(&b'&') {
                    return None;
                }
                out.push(line[start..i].trim());
                i += 2;
                start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(line[start..].trim());
    (!quoted && out.iter().all(|s| !s.is_empty())).then_some(out)
}

/// `word` as a path, relative to `dir` unless absolute.
pub(super) fn resolve_in(dir: &Path, word: &str) -> PathBuf {
    let p = Path::new(word);
    if p.is_absolute() { p.to_path_buf() } else { dir.join(p) }
}

/// A path for comparing: absolute, `.`/`..` resolved, lowercase, no trailing separator, and no
/// trailing spaces or dots in a name: Windows drops them from the last (SE3's builder maps name
/// `143\FAAN_chunk\.101.dat ` for `.101.dat`), and dropping them everywhere can only make more
/// paths compare equal. Lowercase after uppercase: NTFS compares names in capitals, where ſ is
/// S (lowercase alone would keep ſ and s apart).
pub(super) fn path_key(p: &Path) -> Option<String> {
    let out = plain_path(p)?;
    Some(out.to_string_lossy().to_uppercase().to_lowercase().replace('/', "\\").trim_end_matches('\\').to_string())
}

/// `p` as `path_key` reads it, in its own case: `.`/`..` resolved, no trailing spaces or dots
/// in a name.
pub(super) fn plain_path(p: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            std::path::Component::CurDir => {}
            std::path::Component::Normal(n) => {
                let n = n.to_string_lossy();
                let n = n.trim_end_matches([' ', '.']);
                if n.is_empty() {
                    return None;
                }
                out.push(n);
            }
            c => out.push(c),
        }
    }
    Some(out)
}

/// `path_key` of `p` with its short (8.3) names spelled out (`spelled_out`), when it has a ~ and
/// they can be, and the key of the file or folder spelled out last (whose name was read for
/// that). Otherwise its own key, ~ and all. On GitHub's runners %TEMP% is
/// C:\Users\RUNNER~1\AppData\Local\Temp: a cache, game or repack folder given through a short
/// name puts a ~ in every path of its steps (before, every one of them ran alone for it:
/// `touch_key`).
pub(super) fn long_key(p: &Path) -> Option<(String, Option<String>)> {
    let key = path_key(p)?;
    if key.contains('~')
        && let Some((long, last)) = plain_path(p).as_deref().and_then(spelled_out)
        && let (Some(k), Some(l)) = (path_key(&long), path_key(&last))
    {
        return Some((k, Some(l)));
    }
    Some((key, None))
}

/// `p` (`plain_path`) as Windows will find it: GetLongPathNameW (which looks a short name up in
/// its folder, and leaves other names as they are) on its part up to its last name with a ~, and
/// the rest after it as it is; with that part, spelled out. None for no ~, or when that part
/// isn't there (a short name of nothing yet) or Windows doesn't say.
pub(super) fn spelled_out(p: &Path) -> Option<(PathBuf, PathBuf)> {
    let parts: Vec<_> = p.components().collect();
    let last = parts.iter().rposition(|c| c.as_os_str().to_string_lossy().contains('~'))?;
    let head = long_path_name(&parts[..=last].iter().collect::<PathBuf>())?;
    let mut long = head.clone();
    long.extend(&parts[last + 1..]);
    Some((long, head))
}

#[cfg(windows)]
pub(super) fn long_path_name(p: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut buf = vec![0u16; 512];
    // (Twice at most: the second time as long as the first one asked for.)
    for _ in 0..2 {
        // SAFETY: `wide` ends with a zero, and the buffer holds `buf.len()` characters.
        let n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        match n {
            0 => return None,
            // Too small: `n` is the size it needs, with the terminating zero.
            n if n >= buf.len() => buf.resize(n, 0),
            n => return Some(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))),
        }
    }
    None
}

#[cfg(not(windows))]
pub(super) fn long_path_name(_: &Path) -> Option<PathBuf> {
    None
}

/// `path_key` with short names spelled out (`long_key`), or why the path can't be compared;
/// what was spelled out goes in `named` (`Touches::named`). Not a path that still has a ~ in
/// it: an 8.3 short name of nothing yet (DATAPC~1.FOR), which a file another step makes and
/// names in full may get, or a long name with a ~, which may be such a name once its file is
/// gone; no comparison of names would catch either.
pub(super) fn touch_key(p: &Path, named: &mut Vec<String>) -> Result<String, String> {
    let (k, last) = long_key(p).ok_or_else(|| format!("{} goes above its drive", p.display()))?;
    if k.contains('~') {
        return Err(format!("{} may be a short (8.3) name", p.display()));
    }
    if let Some(l) = last
        && !named.contains(&l)
    {
        named.push(l);
    }
    Ok(k)
}

pub(super) fn path_inside(p: &Path, root: &Path) -> bool {
    let (p, r) = (p.to_string_lossy().to_lowercase(), root.to_string_lossy().to_lowercase());
    p.starts_with(&format!("{}\\", r.trim_end_matches('\\')))
}

