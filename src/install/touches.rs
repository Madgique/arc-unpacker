//! What a script step touches (files, memory, disk), so steps can run beside others safely.

use super::paths::{long_key, path_inside, path_key, resolve_in, split_and_and, touch_key};
use super::runner::{is_batch, Prefetch, ToolFile};
use super::scheduler::{tool_disk, tool_need, Disk, Need};

use crate::config::Config;
use crate::extract::{self};
use crate::format::Archive;
use anyhow::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;


/// What extracting `archive` (with its config `arc_ini` and codec programs `programs`) into `out`
/// touches: it reads those and writes each of the archive's `entries` there (with its folders).
/// Err when a path can't be compared, or holds a short (8.3) name, which may be another name of
/// a file another step names.
pub(super) fn extract_touches<'a>(archive: &Path, arc_ini: &Path, programs: &[PathBuf], out: &Path, entries: impl Iterator<Item = &'a str>) -> Result<Touches, String> {
    let key = |p: &Path| -> Result<String, String> {
        let k = path_key(p).ok_or_else(|| format!("{} can't be compared", p.display()))?;
        if k.contains('~') {
            return Err(format!("{} may be a short (8.3) name", p.display()));
        }
        Ok(k)
    };
    let mut t = Touches::default();
    for p in [archive, arc_ini].into_iter().chain(programs.iter().map(PathBuf::as_path)) {
        t.reads.push(key(p)?);
    }
    for e in entries {
        let path = extract::safe_join(out, e).map_err(|e| format!("{e:#}"))?;
        t.writes.push(key(&path)?);
    }
    Ok(t)
}

/// Whether two `path_key`s meet: the same file, or one inside the other's folder.
pub(super) fn meets(x: &str, y: &str) -> bool {
    let inside = |a: &str, b: &str| a.len() > b.len() && a.starts_with(b) && a.as_bytes()[b.len()] == b'\\';
    x == y || inside(x, y) || inside(y, x)
}

/// What a step running beside others touches (see `step_touches`), as `path_key`s.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Touches {
    /// Files and folders it may create, change or delete (or only read: its command line
    /// doesn't say which).
    pub(super) writes: Vec<String>,
    /// Files it only reads: its program, builder.exe's inputs. Steps that only read the same
    /// file run at once (SE3's builder maps share files across folders).
    pub(super) reads: Vec<String>,
    /// Files read now to tell the rest (builder.exe's map): no step in flight may change them.
    pub(super) settled: Vec<String>,
    /// Files and folders a short (8.3) name in its paths was spelled out to (`long_key`): that
    /// name is theirs only while they are there, so no step in flight may delete or rename them
    /// (`may_rename`), and nothing before it in its line.
    pub(super) named: Vec<String>,
    /// del/copy wildcards `<folder>\<prefix>*` (see `glob_of`), as (folder, lowercase prefix):
    /// every file in the folder whose name may match, now or once another step made it. Files
    /// it changes (del) or reads (copy).
    pub(super) globs: Vec<(String, String)>,
    /// What its tools may take in memory, one by one (see `step_need`).
    pub(super) memory: Vec<Need>,
    /// What its commands may write, together (see `disk_bytes`).
    pub(super) disk: Vec<Disk>,
}

impl Touches {
    /// Adds what another command of the same step touches, after this one's.
    pub(super) fn absorb(&mut self, other: Touches) {
        self.writes.extend(other.writes);
        self.reads.extend(other.reads);
        self.settled.extend(other.settled);
        self.named.extend(other.named);
        self.globs.extend(other.globs);
        self.memory.extend(other.memory);
        self.disk.extend(other.disk);
    }

    /// Whether this step may create, change or delete the file or folder `path`.
    pub(super) fn may_change(&self, path: &str) -> bool {
        self.writes.iter().any(|w| meets(w, path)) || self.globs.iter().any(|g| glob_meets(g, path))
    }

    /// Whether this step may delete, rename or replace the file or folder `entry` itself: a
    /// write of it or of a folder it is in, or a wildcard that may find it or a folder it is in.
    /// Not what it writes inside it (`may_change`): a file made in a folder leaves the folder's
    /// names, its short one too, as they are (on GitHub's runners every step writes inside
    /// C:\Users\RUNNER~1).
    pub(super) fn may_rename(&self, entry: &str) -> bool {
        let finds = |(folder, prefix): &(String, String)| {
            entry.strip_prefix(folder.as_str()).and_then(|r| r.strip_prefix('\\')).is_some_and(|r| may_match(r.split('\\').next().unwrap_or_default(), prefix))
        };
        self.writes.iter().any(|w| meets(w, entry) && w.len() <= entry.len()) || self.globs.iter().any(finds)
    }

    /// What keeps this step and `other` from running at the same time, if anything: a file or
    /// folder one of them changes and the other touches.
    pub(super) fn conflict(&self, other: &Touches) -> Option<String> {
        let changed = |a: &Touches, b: &Touches| -> Option<String> {
            for x in &a.writes {
                if let Some(y) = b.writes.iter().chain(&b.reads).find(|y| meets(x, y)) {
                    return Some(if x.len() >= y.len() { x.clone() } else { y.clone() });
                }
                if b.globs.iter().any(|g| glob_meets(g, x)) {
                    return Some(x.clone());
                }
            }
            for g in &a.globs {
                if let Some(y) = b.reads.iter().find(|y| glob_meets(g, y)) {
                    return Some(y.clone());
                }
                if b.globs.iter().any(|h| globs_meet(g, h)) {
                    return Some(format!("{}\\{}*", g.0, g.1));
                }
            }
            None
        };
        changed(self, other).or_else(|| changed(other, self))
    }
}

/// Whether a file named `name` (lowercase, one part of a path) may be one that `<prefix>*`
/// finds. Windows matches a wildcard against the long name and against the 8.3 short name,
/// which is the long name in capitals without its spaces and dots (but the one before the
/// extension), other characters made '_' or taken from the code page, cut to six characters and
/// ~N; or, once a few names share those six, its first two, four hex digits of a hash and ~N
/// (FS17's 000000C3.hif9 beside 000000C4.hif9 may be 00A3F2~1.HIF). So: yes when the name
/// without spaces and dots starts with the prefix (ASCII letters, digits and -, which a short
/// name keeps as they are), or starts with its first two when the rest of it (up to six) may
/// be hash digits (`hashed_form`), and for any name with a character that isn't ASCII (whose
/// short form can't be told here).
pub(super) fn may_match(name: &str, prefix: &str) -> bool {
    let plain = || name.chars().filter(|c| !matches!(c, ' ' | '.'));
    !name.is_ascii() || plain().take(prefix.len()).eq(prefix.chars()) || (hashed_form(prefix) && plain().take(2).eq(prefix.chars().take(2)))
}

/// Whether a wildcard prefix (lowercase) may match a hashed short name (see `may_match`): two
/// characters, then up to four hex digits; nothing longer (the seventh is ~, no prefix's).
pub(super) fn hashed_form(prefix: &str) -> bool {
    (3..=6).contains(&prefix.chars().count()) && prefix.chars().skip(2).all(|c| c.is_ascii_hexdigit())
}

/// Whether the path `p` meets the wildcard `<folder>\<prefix>*`: the folder itself or one it is
/// in, or something in it whose name (its first part below the folder) may match.
pub(super) fn glob_meets((folder, prefix): &(String, String), p: &str) -> bool {
    match p.strip_prefix(folder.as_str()) {
        Some("") => true,
        Some(rest) if rest.starts_with('\\') => may_match(rest[1..].split('\\').next().unwrap_or_default(), prefix),
        _ => folder.starts_with(p) && folder.as_bytes().get(p.len()) == Some(&b'\\'),
    }
}

/// Whether two wildcards may find the same file: in one folder, when one prefix starts the
/// other (a file's long name and its plain short name start with the same characters), or both
/// start with the same two and one may match a hashed short name (`may_match`: 0000* finds
/// 000000C3.hif9 by its long name, 00a3* by 00A3F2~1.HIF); when one's folder is in the
/// other's, when its first part below the other's folder may match the other.
pub(super) fn globs_meet(g: &(String, String), h: &(String, String)) -> bool {
    if g.0 == h.0 {
        let hashed = (hashed_form(&g.1) || hashed_form(&h.1)) && g.1.chars().take(2).eq(h.1.chars().take(2));
        return g.1.starts_with(&h.1) || h.1.starts_with(&g.1) || hashed;
    }
    let inside = |a: &(String, String), b: &(String, String)| {
        a.0.strip_prefix(b.0.as_str()).and_then(|r| r.strip_prefix('\\')).is_some_and(|r| may_match(r.split('\\').next().unwrap_or_default(), &b.1))
    };
    inside(g, h) || inside(h, g)
}

/// A del/copy wildcard as `Touches::globs` holds it: only `<folder>\<prefix>*` with a prefix of
/// ASCII letters, digits and - (The Sims 3's 214 `copy /b nul+037-* 037.fgp&&del 037-*`
/// lines). It stays a wildcard: cmd lists the files when it runs, so a file another step makes
/// or deletes meanwhile, before or after this step in the script, would change what it finds;
/// any step that may touch such a name meets it instead. Other wildcards (?, a * elsewhere)
/// are Err. (`named`: see `touch_key`.)
pub(super) fn glob_of(dir: &Path, word: &str, named: &mut Vec<String>) -> Result<(String, String), String> {
    let other = || format!("a wildcard other than name* ({word})");
    let (folder, name) = match word.rfind('\\') {
        Some(0) => return Err(other()),
        Some(i) => (resolve_in(dir, &word[..i]), &word[i + 1..]),
        None => (dir.to_path_buf(), word),
    };
    let prefix = name.strip_suffix('*').filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).ok_or_else(other)?;
    if word[..word.len() - name.len()].contains(['*', '?']) {
        return Err(other());
    }
    Ok((touch_key(&folder, named)?, prefix.to_ascii_lowercase()))
}

/// How a program touches files, for running its steps beside others (see `step_touches`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolKind {
    /// Only the files its command line names, after this many leading mode words (raw2hif's
    /// `d9`; see `tools::named_files_tool`), and what it may take in memory.
    Named(usize, crate::tools::Memory),
    /// FitGirl's builder.exe (`tools::map_listed_tool`): `builder X` writes X from X.map, X.sml
    /// and the files X.map lists.
    MapListed,
    /// MGSV's fgpack2.exe (`tools::inf_listed_tool`): `fgpack2 X.inf` writes X.dat from the
    /// files X.inf lists.
    InfListed,
}

/// Step numbers for the log: "step 86", "steps 85, 86".
pub(super) fn steps_list(ns: &[usize]) -> String {
    let list = ns.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", ");
    format!("step{} {list}", if ns.len() == 1 { "" } else { "s" })
}

/// A file's size and time, to tell whether it is still the same file.
pub(super) fn file_stamp(p: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    std::fs::metadata(p).ok().map(|m| (m.len(), m.modified().ok()))
}

/// How the program at `tool` touches files, if it is one we know (see `ToolKind`).
/// `stand_in`: arc-unpack's tool program and its list of stand-ins (`tools::substitute`): a path
/// listed there counts as a stand-in only while its file is still a copy of that program (same
/// size and time): an archive may have put another program there since.
pub(super) fn tool_kind(tool: &Path, stand_in: Option<(&Path, &Path)>) -> Option<ToolKind> {
    let map = stand_in.filter(|(program, _)| file_stamp(program).is_some() && file_stamp(program) == file_stamp(tool)).map(|s| s.1);
    let named = crate::tools::overlap_tool(tool, map).map(|(skip, memory)| ToolKind::Named(skip, memory));
    named
        .or_else(|| crate::tools::map_listed_tool(tool).then_some(ToolKind::MapListed))
        .or_else(|| crate::tools::inf_listed_tool(tool).then_some(ToolKind::InfListed))
}

/// `classify(tool)`, told once per file, not per path (`ToolFile`: path, size and time): an
/// archive may put another program where a tool was. None for a file that isn't there.
pub(super) fn kind_once(known: &mut HashMap<ToolFile, Option<ToolKind>>, tool: &Path, classify: impl FnOnce(&Path) -> Option<ToolKind>) -> Option<ToolKind> {
    let stamp = file_stamp(tool)?;
    *known.entry((tool.to_path_buf(), stamp)).or_insert_with(|| classify(tool))
}

/// Err when a step in flight (`in_flight`: its number and what it touches) may still change a
/// file this step read to tell what it touches (`Touches::settled`, builder.exe's map), or
/// delete or rename one a short name of its paths was spelled out to (`Touches::named`): what it
/// read may not be what it will find, so it runs alone, after them. (Meeting them is not
/// enough: it would wait for the one it meets, then start beside the others as told before.)
pub(super) fn settled_beside<'a>(t: &Touches, in_flight: impl IntoIterator<Item = (usize, &'a Touches)>) -> Result<(), String> {
    for (n, o) in in_flight {
        if let Some(s) = t.settled.iter().find(|s| o.may_change(s)) {
            let name = s.rsplit('\\').next().unwrap_or(s);
            return Err(format!("step {n} may still change {name}, which tells what this step touches"));
        }
        if let Some(e) = t.named.iter().find(|e| o.may_rename(e)) {
            let name = e.rsplit('\\').next().unwrap_or(e);
            return Err(format!("step {n} may still delete or rename {name}, whose short (8.3) name this step uses"));
        }
    }
    Ok(())
}

/// The command line `cmd /C <line>` runs, quotes treated as cmd.exe treats them (`cmd /?`): if
/// the line has exactly two quotes, none of &<>()@^| between them, whitespace between them, and
/// the text between them names a program (`names_program`), the quotes stay; otherwise a line
/// that starts with a quote loses that quote and the last one, and keeps any text after the
/// last. AC4's `cmd /C "del /f /q DataPC_extra_chr.forge"` runs `del /f /q
/// DataPC_extra_chr.forge` (before, its one quoted word was no builtin, so the step waited for
/// every step in flight). When the quotes stay, the line is as it is: its first word is then the
/// quoted program, as `cmd_words` reads it (`"C:\Users\John Smith\...\x.exe" -d -s a b c`; a
/// program named `del /f /q X` is no tool known here). Err for a quote after more than one
/// space (a case `cmd /?` doesn't cover).
pub(super) fn cmd_quoted_line(line: &str, names_program: &dyn Fn(&str) -> bool) -> Result<String, String> {
    if line.starts_with(char::is_whitespace) && line.trim_start().starts_with('"') {
        return Err("a quoted cmd line after more than one space".into());
    }
    let line = line.trim_start();
    let Some(rest) = line.strip_prefix('"') else { return Ok(line.trim_end().to_string()) };
    let inner = rest.split('"').next().unwrap_or_default();
    if line.matches('"').count() == 2
        && !inner.contains(['&', '<', '>', '(', ')', '@', '^', '|'])
        && inner.contains(char::is_whitespace)
        && names_program(inner)
    {
        return Ok(line.trim_end().to_string());
    }
    let out = match rest.rfind('"') {
        Some(i) => format!("{}{}", &rest[..i], &rest[i + 1..]),
        None => rest.to_string(),
    };
    Ok(out.trim_end().to_string())
}

/// Whether cmd, run in `dir`, may find a program named `text` (for `cmd_quoted_line`): it looks
/// in its folder and then on PATH, for the name as it is and with each PATHEXT extension.
/// Yes when any of those exists, or a step in flight may make one (`in_flight_may_change`, given
/// a `path_key` with short names spelled out, as theirs are: `long_key`).
pub(super) fn cmd_may_find(text: &str, dir: &Path, in_flight_may_change: &dyn Fn(&str) -> bool) -> bool {
    let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let p = Path::new(text);
    let mut bases = vec![resolve_in(dir, text)];
    if !p.is_absolute() {
        bases.extend(std::env::var_os("PATH").iter().flat_map(std::env::split_paths).map(|d| d.join(p)));
    }
    bases.iter().any(|b| {
        let names = std::iter::once(b.clone()).chain(exts.split(';').filter(|e| !e.is_empty()).map(|e| PathBuf::from(format!("{}{e}", b.display()))));
        names.into_iter().any(|c| c.exists() || long_key(&c).is_none_or(|(k, _)| in_flight_may_change(&k)))
    })
}

/// The files and folders a waiting Exec step touches, if it may run beside the next steps:
/// a tool whose files its command line tells (`kind`: named on it, or builder.exe's map), run
/// directly or by `cmd /C` with a chain of `&&` commands, each one such a tool or a plain
/// del/move/copy/ren/rd/md, with no redirection, pipes or variables, and wildcards only as
/// `builtin_touches` takes them. Err says why not. ISExec and Exec report success once a
/// program has run, whatever its exit code
/// (arc-unpack's Exec gives ResultCode 0), so the script can't tell whether it waited: running
/// such steps side by side only changes when they finish. FS17 runs 217 raw2hif steps in a
/// row, one core each.
/// `names_program`: whether cmd would find a program by this name (see `cmd_quoted_line`).
pub(super) fn step_touches(
    program: &Path,
    args: &str,
    dir: &Path,
    kind: &mut dyn FnMut(&Path) -> Option<ToolKind>,
    names_program: &dyn Fn(&str) -> bool,
) -> Result<Touches, String> {
    const SPECIAL: [char; 10] = ['|', '<', '>', '%', '^', '(', ')', '*', '?', '!'];
    if is_batch(program) {
        return Err("a batch file".into());
    }
    // A program's runtime reads \" as a quote inside a word: its words wouldn't be these.
    if args.contains("\\\"") {
        return Err("a backslash before a quote".into());
    }
    let mut t = Touches::default();
    if !program.file_name().is_some_and(|n| n.eq_ignore_ascii_case("cmd.exe")) {
        // A program run directly, as AC4 runs its cls-pzlib.dll steps between the x.exe steps
        // it runs through cmd: the same rules as for a tool in a cmd line (its own runtime
        // splits the command line, the same way for these words). Before, any such step waited
        // for every step in flight (AC4's x.exe step 86, 5.8 s, before step 87 could start).
        if args.contains(SPECIAL) {
            return Err("its command line has |<>%^()*?! in it".into());
        }
        tool_touches(&mut t, program, &cmd_words(args), dir, kind)?;
        return Ok(t);
    }
    let rest = args.trim_start();
    let line = rest.strip_prefix("/C ").or_else(|| rest.strip_prefix("/c ")).ok_or("cmd without /C")?;
    let line = cmd_quoted_line(line, names_program)?;
    // (A * is del's and copy's to expand: see `builtin_touches`.)
    if line.is_empty() || line.contains(|c| c != '*' && SPECIAL.contains(&c)) {
        return Err("a cmd line with |<>%^()?! in it".into());
    }
    for seg in split_and_and(&line).ok_or("a cmd line with a lone &")? {
        let words = cmd_words(seg);
        let (cmd, rest) = words.split_first().ok_or("an empty command")?;
        const BUILTINS: [&str; 10] = ["del", "erase", "move", "copy", "ren", "rename", "rd", "rmdir", "md", "mkdir"];
        let mut s = Touches::default();
        if BUILTINS.contains(&cmd.to_ascii_lowercase().as_str()) {
            builtin_touches(&mut s, &cmd.to_ascii_lowercase(), rest, dir)?;
        } else {
            tool_touches(&mut s, &resolve_in(dir, cmd), rest, dir, kind)?;
        }
        // What a command was told by (`Touches::settled`: builder.exe's map, a tool's program, a
        // one-name copy's source) is read now, before the line runs: an earlier command of the
        // same line that may change it (`copy /y 278.asr.map2 278.asr.map&&builder.exe 278.asr`,
        // `copy /y xnew.exe x.exe&&x.exe ...`) would leave it told by the old file, and the new
        // one may touch other files. settled_beside only asks the steps in flight. Later
        // commands may change it (SE3's own `builder.exe X&&del X.map`): they run after it.
        if let Some(p) = s.settled.iter().find(|p| t.may_change(p)) {
            let name = p.rsplit('\\').next().unwrap_or(p);
            return Err(format!("an earlier command of its line may change {name}, which tells what a later one touches"));
        }
        // So is what a short name of a command was spelled out to (`Touches::named`): an
        // earlier command that deletes or renames it may leave that name to another file.
        if let Some(e) = s.named.iter().find(|e| t.may_rename(e)) {
            let name = e.rsplit('\\').next().unwrap_or(e);
            return Err(format!("an earlier command of its line may delete or rename {name}, whose short (8.3) name a later one uses"));
        }
        t.absorb(s);
    }
    Ok(t)
}

/// Adds what a tool (`kind`) touches with these arguments, or says why it can't run beside
/// others.
pub(super) fn tool_touches(t: &mut Touches, tool: &Path, args: &[String], dir: &Path, kind: &mut dyn FnMut(&Path) -> Option<ToolKind>) -> Result<(), String> {
    let name = tool.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (skip, memory) = match kind(tool) {
        Some(ToolKind::Named(skip, memory)) => (skip, memory),
        Some(ToolKind::MapListed) => return builder_touches(t, tool, args, dir),
        Some(ToolKind::InfListed) => return inf_touches(t, tool, args, dir),
        None => return Err(format!("{name} isn't known to touch only the files it is given")),
    };
    t.memory.push(tool_need(memory, args, skip, dir));
    t.disk.push(tool_disk(memory, args, skip, dir));
    // Its program is only read: steps of the same tool run at once (FS17's nz.exe step 124
    // waited for step 123, 15.5 s, only for sharing nz.exe). A step that changes or deletes
    // the program still meets it. It is settled too: it was told by its file just now, so a
    // step in flight that may still replace it (`copy /y x_new.exe x.exe`) sends this one to
    // run alone, told again after them (this step would run the new program).
    let key = touch_key(tool, &mut t.named)?;
    t.reads.push(key.clone());
    t.settled.push(key);
    // Every other word that isn't a switch counts as a file it changes, as the tool sees it:
    // the whole word (a tool doesn't split `a+b.dat`).
    for w in args.get(skip..).unwrap_or_default() {
        let switch = w.starts_with('-') || (w.starts_with('/') && w.len() <= 3);
        if w.contains(['*', '?']) {
            // (MinGW's runtime expands wildcards in a program's arguments itself.)
            return Err(format!("a wildcard given to a tool ({w})"));
        }
        if !switch && !w.eq_ignore_ascii_case("nul") {
            t.writes.push(touch_key(&resolve_in(dir, w), &mut t.named)?);
        }
    }
    Ok(())
}

/// Adds what `builder X` (FitGirl's builder.exe, `tools::MAP_LISTED`) touches: it writes X and
/// reads X.map, X.sml and every file X.map lists, read from the map now (Sniper Elite 3 runs
/// 403 of these in a row, 68 s, one at a time before). Their maps list files of other folders
/// too, which later steps delete (`rd /q /s 249` after 278.asr, whose map lists 249's files):
/// counted as read, those make the delete wait. The map itself is `settled`: a step in flight
/// that may still change it makes this one run alone.
pub(super) fn builder_touches(t: &mut Touches, tool: &Path, args: &[String], dir: &Path) -> Result<(), String> {
    let [out] = args else { return Err("builder.exe with other than one file".into()) };
    if out.starts_with(['-', '/']) || out.contains(['*', '?']) {
        return Err(format!("builder.exe {out}"));
    }
    let out = resolve_in(dir, out);
    let with = |ext: &str| PathBuf::from(format!("{}{ext}", out.display()));
    let map = with(".map");
    let bytes = std::fs::read(&map).map_err(|e| format!("reading {}: {e}", map.display()))?;
    let entries = crate::tools::builder_map_entries(&bytes).ok_or_else(|| format!("{} isn't a map builder.exe reads as such", map.display()))?;
    // (Its program is read and settled as any tool's: see `tool_touches`. It streams, so the
    // step's floor is all it may take: `STEP_FLOOR`.)
    t.memory.push(Need::Bytes(0, Vec::new()));
    let key = touch_key(tool, &mut t.named)?;
    t.reads.push(key.clone());
    t.settled.push(key);
    t.writes.push(touch_key(&out, &mut t.named)?);
    t.settled.push(touch_key(&map, &mut t.named)?);
    t.reads.push(touch_key(&map, &mut t.named)?);
    t.reads.push(touch_key(&with(".sml"), &mut t.named)?);
    // What it writes, X, is the listed files at their offsets with X.sml's bytes between them
    // (`tools::MAP_LISTED`), so it ends with the file at the largest offset and what of X.sml
    // follows it: `Disk::Built`, two files' sizes, not every listed one's.
    let end = entries.iter().map(|e| e.1).max().unwrap_or(0);
    let mut last = Vec::new();
    for (n, offset) in entries {
        if n.contains(['*', '?']) {
            return Err(format!("a wildcard in {}", map.display()));
        }
        let p = resolve_in(dir, &n);
        t.reads.push(touch_key(&p, &mut t.named)?);
        if offset == end {
            last.push(p);
        }
    }
    t.disk.push(Disk::Built { end, last, sml: with(".sml") });
    Ok(())
}

/// Adds what `fgpack2 X.inf` (MGSV's QAR tool, `tools::INF_LISTED`) touches: it reads X.inf and
/// every path X.inf lists, and writes X.dat (X up to the name's first dot), in the folder X.inf
/// is in. The .inf is read now and `settled` (a step in flight that may still change it makes
/// this one run alone). Its paths name the folder they were unpacked to and the files inside
/// (texture0\Assets\...): counted as read by their first folder, so 30,000 of them make a few
/// keys, which the step's own `&&rd /q /s texture0` and later steps meet as before. What it may
/// write is what those hold together (`Disk::Tree`); in memory, a 32-bit program without the
/// large-address flag: 2 GiB at most.
pub(super) fn inf_touches(t: &mut Touches, tool: &Path, args: &[String], dir: &Path) -> Result<(), String> {
    let [inf] = args else { return Err("fgpack2.exe with other than one file".into()) };
    // (It goes into the .inf's folder only for a \ in its name: with a /, it would read the
    // listed paths and write X.dat from where it started.)
    if inf.starts_with('-') || inf.contains(['*', '?', '/']) {
        return Err(format!("fgpack2.exe {inf}"));
    }
    let inf = resolve_in(dir, inf);
    let (Some(folder), Some(name)) = (inf.parent(), inf.file_name().and_then(|n| n.to_str())) else {
        return Err(format!("fgpack2.exe {}", inf.display()));
    };
    // It packs only for a name holding ".inf" as written (strstr), and names X.dat after the
    // name's first dot.
    if !name.ends_with(".inf") {
        return Err(format!("fgpack2.exe {name} (it packs an .inf, written so)"));
    }
    let base = name.split('.').next().unwrap_or_default();
    let bytes = std::fs::read(&inf).map_err(|e| format!("reading {}: {e}", inf.display()))?;
    let paths = crate::tools::qar_inf_paths(&bytes).ok_or_else(|| format!("{} isn't an .inf fgpack2.exe reads as such", inf.display()))?;
    t.memory.push(Need::Bytes(2 << 30, Vec::new()));
    let key = touch_key(tool, &mut t.named)?;
    t.reads.push(key.clone());
    t.settled.push(key);
    let inf_key = touch_key(&inf, &mut t.named)?;
    t.reads.push(inf_key.clone());
    t.settled.push(inf_key);
    t.writes.push(touch_key(&folder.join(format!("{base}.dat")), &mut t.named)?);
    let mut tops: Vec<PathBuf> = Vec::new();
    for p in paths {
        if p.contains(['*', '?']) {
            return Err(format!("a wildcard in {}", inf.display()));
        }
        // A relative path inside a folder counts as that folder; anything else as itself.
        let mut parts = p.split(['\\', '/']).filter(|s| !s.is_empty());
        let first = parts.next().unwrap_or_default();
        let relative = !p.starts_with(['\\', '/']) && !p.contains(':');
        let top = if relative && parts.next().is_some() && first != "." && first != ".." { folder.join(first) } else { resolve_in(folder, &p) };
        if !tops.contains(&top) {
            t.reads.push(touch_key(&top, &mut t.named)?);
            tops.push(top);
        }
    }
    t.disk.push(Disk::Tree(tops));
    Ok(())
}

/// Adds what one of cmd's del/erase/move/copy/ren/rd/md (`cmd`, lowercase) touches. Every word
/// that isn't a switch counts as a file or folder it changes: a folder can be named "04"
/// (Sleeping Dogs' `rd /q /s 04`); copy's `a+b` names a, b (and a+b). Switches start with /
/// (a word starting with - is a file to cmd). Not `del /s`, which deletes the name in every
/// subfolder too. ren's new name is in the old one's folder; copy or move with one name puts it
/// in `dir`. Wildcards (`glob_of`) only in what del deletes and in what copy copies from.
pub(super) fn builtin_touches(t: &mut Touches, cmd: &str, words: &[String], dir: &Path) -> Result<(), String> {
    let (switches, files): (Vec<&String>, Vec<&String>) = words.iter().partition(|w| w.starts_with('/'));
    // cmd reads joined switches one by one (`del /q/s zz` deleted sub\zz too; checked in cmd):
    // any switch starting with s counts.
    let s_switch = switches.iter().flat_map(|w| w.split('/')).any(|s| s.starts_with(['s', 'S']));
    if matches!(cmd, "del" | "erase") && s_switch {
        return Err(format!("{cmd} /s reaches into every subfolder"));
    }
    if files.iter().any(|w| w.contains('/')) {
        return Err(format!("{cmd} with a / inside a word (cmd may take it for a switch)"));
    }
    // cmd's builtins split names at , ; and = too (`del a,b`, `del c;d` and `del e=f` each
    // deleted both files; checked in cmd), and the quotes that keep them in a name are gone
    // from these words.
    if let Some(w) = words.iter().find(|w| w.contains([',', ';', '='])) {
        return Err(format!("{cmd} with , ; or = in a word ({w})"));
    }
    for (i, w) in files.iter().enumerate() {
        let source = cmd == "copy" && i + 1 < files.len();
        let wild = w.contains(['*', '?']);
        if wild && !(matches!(cmd, "del" | "erase") || source) {
            return Err(format!("a wildcard in {cmd} ({w})"));
        }
        // copy's a+b names a, b, and (no wildcard in it) the whole word too.
        let mut parts: Vec<&str> = w.split('+').collect();
        if parts.len() > 1 && !wild {
            parts.push(w);
        }
        for part in parts {
            if part.is_empty() || part.eq_ignore_ascii_case("nul") {
                continue;
            }
            if part.contains(['*', '?']) {
                t.globs.push(glob_of(dir, part, &mut t.named)?);
            } else {
                t.writes.push(touch_key(&resolve_in(dir, part), &mut t.named)?);
            }
        }
    }
    if let (true, [old, new]) = (matches!(cmd, "ren" | "rename"), files.as_slice()) {
        let old = resolve_in(dir, old);
        t.writes.push(touch_key(&old.parent().unwrap_or(dir).join(new), &mut t.named)?);
    }
    if cmd == "copy" && files.iter().any(|w| w.starts_with('+') || w.ends_with('+')) {
        // (`copy a + b` with no destination writes a's name here: which word is which isn't
        // worth telling apart.)
        return Err("copy with a + apart from its names".into());
    }
    if let (true, [word]) = (matches!(cmd, "copy" | "move"), files.as_slice()) {
        // With one name, copy and move put it in the working folder under its own name
        // (`copy ..\parts\037-7` makes 037-7 here; checked in cmd), which a name* wildcard of
        // this folder may find. copy's a+b makes a here. A folder copied so would put each of
        // its files here: Err, and whether it is one is settled (no step in flight may make
        // it one, and later steps that may wait for this one).
        for part in word.split('+').filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case("nul")) {
            let src = resolve_in(dir, part);
            if cmd == "copy" {
                if src.is_dir() {
                    return Err(format!("copy {word} copies a folder's files into the working folder"));
                }
                t.settled.push(touch_key(&src, &mut t.named)?);
            }
            let name = Path::new(part).file_name().ok_or_else(|| format!("{cmd} {word} (no name to put here)"))?;
            // A short (8.3) name puts the file here under its long name, and here the short one
            // may be another file's.
            if name.to_string_lossy().contains('~') {
                return Err(format!("{cmd} {word} names the file here after a short (8.3) name's long one"));
            }
            t.writes.push(touch_key(&dir.join(name), &mut t.named)?);
        }
    }
    // What it may write (`Disk`): copy as much as its sources hold (every name but the last, or
    // its one name; a+b's parts; the files a name* wildcard finds), move a file to another
    // volume, del, ren, rd and md nothing.
    if cmd == "copy" {
        let sources = &files[..if files.len() == 1 { 1 } else { files.len().saturating_sub(1) }];
        let mut paths = Vec::new();
        for part in sources.iter().flat_map(|w| w.split('+')).filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case("nul")) {
            if part.contains(['*', '?']) {
                let (folder, prefix) = glob_of(dir, part, &mut t.named)?;
                t.disk.push(Disk::Glob(folder, prefix));
            } else {
                paths.push(resolve_in(dir, part));
            }
        }
        t.disk.push(Disk::Files(paths));
    }
    if cmd == "move" {
        t.disk.push(match files.as_slice() {
            [from] => Disk::Move { from: resolve_in(dir, from), to: dir.to_path_buf() },
            [from, to] => Disk::Move { from: resolve_in(dir, from), to: resolve_in(dir, to) },
            _ => Disk::Unknown,
        });
    }
    Ok(())
}

/// The words of a command line, quotes removed ("a b" c -> [a b, c]).
pub(super) fn cmd_words(line: &str) -> Vec<String> {
    let (mut words, mut cur, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any || !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any || !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// The applier and patch file of a step that runs RTPatch's applier (`is_applier`, see
/// `rtpatch`) in its folder: `x3.exe <patch>`, directly or as the first command of a `cmd /C`
/// line (RimWorld: `cmd /C <tmp>\x3.exe rimworld.x3&&del rimworld.x3`). Only that shape: a
/// switch or a second argument (a folder to patch) could change which files it looks for, and
/// an earlier command could change its folder. Later commands in the chain run after it.
pub(super) fn rtpatch_step(program: &Path, args: &str, dir: &Path, is_applier: impl Fn(&Path) -> bool) -> Option<(PathBuf, PathBuf)> {
    let words = if program.file_name().is_some_and(|n| n.eq_ignore_ascii_case("cmd.exe")) {
        let rest = args.trim_start();
        let line = rest.strip_prefix("/C ").or_else(|| rest.strip_prefix("/c "))?.trim();
        // cmd.exe drops the first and the last quote of a line that starts with one and has more
        // than two: the words it then runs aren't these.
        if line.starts_with('"') && line.matches('"').count() > 2 {
            return None;
        }
        cmd_words(split_and_and(line)?.first()?)
    } else {
        std::iter::once(program.to_string_lossy().into_owned()).chain(cmd_words(args)).collect()
    };
    let [tool, patch] = words.as_slice() else { return None };
    let tool = resolve_in(dir, tool);
    (!patch.starts_with(['/', '-']) && is_applier(&tool)).then(|| (tool, resolve_in(dir, patch)))
}

/// `word` in `text` as a whole word (a file name: not part of a longer name).
pub(super) fn has_word(text: &str, word: &str) -> bool {
    let name_char = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    text.match_indices(word).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + word.len()..].chars().next();
        before.is_none_or(|c| "\\/\" \t\r\n".contains(c)) && after.is_none_or(|c| !name_char(c))
    })
}

/// Does an Exec step (possibly) change `cfg_name`? Batch files are opaque, so they count.
pub(super) fn exec_touches(program: &Path, args: &str, cfg_name: &str) -> bool {
    is_batch(program) || args.to_lowercase().contains(cfg_name)
}

/// Every extraction of a repack archive (from the repack folder into the game folder) the plan
/// contains, with what must happen before it may start.
pub(super) fn plan_prefetches(plan: &crate::setup_script::Plan, src: &Path, app: &Path, staging: &Path) -> Vec<Prefetch> {
    use crate::setup_script::Step;
    let mut out = Vec::new();
    for (j, step) in plan.steps.iter().enumerate() {
        let Step::Extract { archive, out: dest, cfg, base } = step else { continue };
        if !path_inside(archive, src) || !(path_inside(dest, app) || dest == app) {
            continue;
        }
        let cfg_rel = cfg.strip_prefix(&plan.tmp).map(Path::to_path_buf).unwrap_or_else(|_| cfg.clone());
        let cfg_name = cfg.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let same = |p: &Path| p.file_name().is_some_and(|f| f.to_string_lossy().to_lowercase() == cfg_name);
        let writes = plan.writes.iter().filter(|(n, p)| *n <= j && same(p)).count();
        let execs = plan.steps[..j]
            .iter()
            .filter(|s| matches!(s, Step::Exec { program, args, .. } if exec_touches(program, args, &cfg_name)))
            .count();
        out.push(Prefetch {
            archive: archive.clone(),
            out: dest.clone(),
            base: base.clone(),
            cfg_rel,
            cfg_name,
            changes_before: writes + execs,
            stage: staging.join(j.to_string()),
            cancel: Arc::new(AtomicBool::new(false)),
            handle: None,
            used: false,
            programs: None,
            missing: None,
            publish: None,
            bytes: None,
        });
    }
    out
}

/// Why an archive isn't extracted early into the staging folder `stage`, if it isn't; it is
/// then extracted when the script gets to it.
/// - Nothing is known about one whose directory arc-unpack can't read (`Archive::unlisted`),
///   not even the length of its paths.
/// - unarc.dll can't write a path of 260 characters or more (as with the repack's own
///   installer), and the staging folder is longer than the game folder: an archive that would
///   pass that there waits.
pub(super) fn not_extracted_early(a: &Archive, cfg: &Config, stage: &Path) -> Option<String> {
    if let Some(why) = &a.unlisted {
        return Some(why.clone());
    }
    if extract::goes_to_unarc(a, cfg) {
        let base = std::path::absolute(stage).unwrap_or_else(|_| stage.to_path_buf()).to_string_lossy().chars().count() + 1;
        let longest = a.entries.iter().map(|e| e.path.chars().count()).max().unwrap_or(0);
        if base + longest > 259 {
            return Some(format!(
                "its longest path would be {} characters in the staging folder, and unarc.dll stops at 259",
                base + longest
            ));
        }
    }
    None
}

