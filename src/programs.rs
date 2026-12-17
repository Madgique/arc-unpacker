//! Finding external decoder programs named by codecs.toml / arc.ini.
//!
//! FreeArc resolves programs beside its own executables. Repacks also keep codec tools in
//! their codec or repack folder, and installer scripts may unpack them into `{tmp}` only when
//! their steps run. `Config` therefore carries the folders to search, and a program is looked
//! up when its stage is built (as well as when a prefetch decides whether it may start).

use std::fmt;
use std::path::{Component, Path, PathBuf};

/// An external program that could not be found, with every path that was tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingProgram {
    pub program: String,
    pub searched: Vec<PathBuf>,
}

impl fmt::Display for MissingProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "decoder program '{}' not found; searched:", self.program)?;
        for p in &self.searched {
            write!(f, "\n    {}", p.display())?;
        }
        Ok(())
    }
}

impl std::error::Error for MissingProgram {}

fn has_exe_extension(program: &str) -> bool {
    Path::new(program).extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
}

fn with_exe(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".exe");
    PathBuf::from(s)
}

/// Candidate files for `program` inside `dir` (or the exact path when `program` is absolute).
/// Like the old codec_dir lookup, a name without `.exe` also tries the `.exe` form.
fn candidates_in(program: &str, dir: &Path) -> Vec<PathBuf> {
    let p = Path::new(program);
    let base = if p.is_absolute() { p.to_path_buf() } else { dir.join(p) };
    let mut out = vec![base.clone()];
    if !has_exe_extension(program) {
        out.push(with_exe(&base));
    }
    out
}

/// A plain file name (no folder part): the only case where Windows also searches PATH.
fn is_bare(program: &str) -> bool {
    let p = Path::new(program);
    !p.is_absolute() && p.components().count() == 1 && matches!(p.components().next(), Some(Component::Normal(_)))
}

fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|v| std::env::split_paths(&v).filter(|p| !p.as_os_str().is_empty()).collect())
        .unwrap_or_default()
}

/// Folders Windows' own CreateProcess search would have tried for a bare/relative program:
/// the current folder and arc-unpack's own folder. Kept after the config's explicit folders
/// so codec/tmp/repack tools always win, but old configs relying on those locations still work.
fn fallback_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(dir) = std::env::current_dir() {
        out.push(dir);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        out.push(dir.to_path_buf());
    }
    out
}

fn find_with_path(program: &str, dirs: &[PathBuf]) -> (Option<PathBuf>, Vec<PathBuf>) {
    let mut searched = Vec::new();
    let p = Path::new(program);
    if p.is_absolute() {
        for cand in candidates_in(program, Path::new("")) {
            if cand.is_file() {
                return (Some(cand), searched);
            }
            searched.push(cand);
        }
        return (None, searched);
    }
    let all_dirs = dirs.iter().cloned().chain(fallback_dirs());
    for dir in all_dirs {
        for cand in candidates_in(program, &dir) {
            if cand.is_file() {
                return (Some(cand), searched);
            }
            searched.push(cand);
        }
    }
    if is_bare(program) {
        for dir in path_dirs() {
            for cand in candidates_in(program, &dir) {
                if cand.is_file() {
                    return (Some(cand), searched);
                }
                searched.push(cand);
            }
        }
    }
    (None, searched)
}

/// Finds `program` in `dirs` (then PATH for a bare name). Absolute paths are checked as given.
pub fn find_program(program: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    find_with_path(program, dirs).0
}

/// Finds `program`, or returns all searched paths in a clear diagnostic.
pub fn resolve_program(program: &str, dirs: &[PathBuf]) -> Result<PathBuf, MissingProgram> {
    let (found, mut searched) = find_with_path(program, dirs);
    if let Some(p) = found {
        return Ok(p);
    }
    if searched.is_empty() {
        searched.push(PathBuf::from(program));
    }
    Err(MissingProgram { program: program.to_string(), searched })
}

/// Where a not-yet-present program is expected to appear: the first search folder (normally
/// codec_dir), preferring the `.exe` form when the config names no extension. Used by early
/// extraction to wait for a tool unpacked by a later script step.
pub fn primary_candidate(program: &str, dirs: &[PathBuf]) -> PathBuf {
    let p = Path::new(program);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let base = match dirs.first() {
        Some(dir) => dir.join(p),
        None => p.to_path_buf(),
    };
    if has_exe_extension(program) { base } else { with_exe(&base) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_in_search_order_with_exe_fallback() {
        let root = tempfile::tempdir().unwrap();
        let codec = root.path().join("codec");
        let repack = root.path().join("repack");
        std::fs::create_dir_all(&codec).unwrap();
        std::fs::create_dir_all(&repack).unwrap();
        std::fs::write(repack.join("awc.exe"), b"MZ").unwrap();

        // Config says `awc` (no extension); the file exists only in the later repack folder.
        let found = resolve_program("awc", &[codec.clone(), repack.clone()]).unwrap();
        assert_eq!(found, repack.join("awc.exe"));

        // codec_dir wins when both have the program.
        std::fs::write(codec.join("awc.exe"), b"MZ").unwrap();
        let found = resolve_program("awc", &[codec.clone(), repack]).unwrap();
        assert_eq!(found, codec.join("awc.exe"));
    }

    #[test]
    fn relative_subpath_is_searched_in_each_folder() {
        let root = tempfile::tempdir().unwrap();
        let codec = root.path().join("codec");
        std::fs::create_dir_all(codec.join("tools")).unwrap();
        std::fs::write(codec.join("tools").join("ttpf.exe"), b"MZ").unwrap();
        let found = resolve_program(r"tools\ttpf", &[codec.clone()]).unwrap();
        assert_eq!(found, codec.join("tools").join("ttpf.exe"));
        let missing = resolve_program(r"tools\missing.exe", &[codec]).unwrap_err();
        assert!(missing.searched.iter().any(|p| p.ends_with("missing.exe")));
    }

    #[test]
    fn missing_program_lists_every_searched_path() {
        let root = tempfile::tempdir().unwrap();
        let codec = root.path().join("codec");
        let repack = root.path().join("repack");
        let err = resolve_program("definitely-missing-arcunp-xyz.exe", &[codec.clone(), repack.clone()]).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("definitely-missing-arcunp-xyz.exe"));
        assert!(text.contains(&codec.display().to_string()));
        assert!(text.contains(&repack.display().to_string()));
    }

    #[test]
    fn absolute_missing_program_lists_that_path() {
        let root = tempfile::tempdir().unwrap();
        let p = root.path().join("nope.exe");
        let err = resolve_program(&p.to_string_lossy(), &[]).unwrap_err();
        assert_eq!(err.searched, vec![p]);
    }

    #[test]
    fn primary_candidate_uses_first_dir_and_exe_form() {
        let dirs = vec![PathBuf::from(r"C:\codec"), PathBuf::from(r"C:\repack")];
        assert_eq!(primary_candidate("awc", &dirs), PathBuf::from(r"C:\codec\awc.exe"));
        assert_eq!(primary_candidate("awc.exe", &dirs), PathBuf::from(r"C:\codec\awc.exe"));
        assert_eq!(primary_candidate(r"C:\other\awc.exe", &dirs), PathBuf::from(r"C:\other\awc.exe"));
    }
}
