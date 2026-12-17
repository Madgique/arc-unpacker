//! codecs.toml: how each FreeArc method name is decoded.
//!
//! Resolution order for a method name: [methods.<name>] in the config, then
//! `<codec_dir>/cls-<name>.dll`, then the built-ins (storing, lzma).

use crate::lzma::LzmaParams;
use crate::method::{Method, parse_chain};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Folder with codec executables / DLLs. Relative program names resolve against it, and
    /// it is the default working directory for codec processes. Relative to the config file.
    pub codec_dir: Option<PathBuf>,
    /// FreeArc's own unarc.dll (32-bit). Archives with a method that has no other decoder
    /// (FreeArc built-ins such as delta, dispack, 4x4, tor) are extracted whole through it.
    pub unarc: Option<PathBuf>,
    /// arc.ini handed to unarc.dll (default: codec_dir/arc.ini when it exists).
    pub arc_ini: Option<PathBuf>,
    #[serde(default)]
    pub methods: BTreeMap<String, MethodSpec>,
    /// Extra folders searched for external decoder programs. `codec_dir` is always searched
    /// first; `Config::load` adds the config folder and `Config::add_program_dir` adds e.g. the
    /// repack folder or `{tmp}` once known.
    #[serde(skip)]
    pub program_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MethodSpec {
    /// External decoder command line. Placeholders:
    ///   {input}   temp file with the compressed data   (absent = data is piped to stdin)
    ///   {output}  temp file the decoder must create    (absent = stdout is read)
    ///   {options} FreeArc style: "-p1 -p2 " for method params p1, p2 ("srep:m3yf" -> "-m3yf ")
    ///   {X option Y}  FreeArc style: "Xp1Y Xp2Y" (e.g. "{-option }", "{option}", "-o{option}")
    ///   {params}  params joined with ':' ("m3yf")
    ///   {codec_dir}
    /// With no params, {options}/{X option Y} become `default`.
    /// Empty (`cmd = ''`): an arc.ini section without unpackcmd. FreeArc runs nothing then and
    /// passes the data through, dropping the stage's flag byte first when `header` is on.
    pub cmd: Option<String>,
    /// A FreeArc CLS codec DLL, run through cls-host-x86.exe / cls-host-x64.exe.
    pub cls: Option<PathBuf>,
    /// Replace this method with another chain, e.g. `alias = "lolz:dtb1"`.
    pub alias: Option<String>,
    /// FreeArc's per-stage flag byte (arc.ini `header`, default on): the stage's data starts with
    /// 1 = "run the decoder on the rest" or 0 = "the rest is stored raw".
    #[serde(default = "yes")]
    pub header: bool,
    /// Text used for {options} when the method has no params (arc.ini `default`).
    #[serde(default)]
    pub default: String,
    /// Working directory for the process (default: a fresh empty folder per process, like FreeArc).
    pub workdir: Option<PathBuf>,
    /// Keep this codec on the fastest core class (P-cores on hybrid CPUs).
    #[serde(default)]
    pub performance_cores: bool,
    /// The file the decoder creates in its working folder when `cmd` names no {output} and its
    /// stdout isn't the data (arc.ini `datafile`; NanoZip's `nz.exe x {input}.nz` recreates the
    /// name it packed, "$$arcdatafile$$.tmp").
    #[serde(default)]
    pub datafile: Option<String>,
}

fn yes() -> bool {
    true
}

fn same_path(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[derive(Debug, Clone)]
pub enum Codec {
    Storing,
    /// An arc.ini method with `header` on and no unpackcmd: the stage's flag byte is dropped and
    /// the rest passes through unchanged (see `stage::FlagOnly`).
    FlagOnly,
    Lzma(LzmaParams),
    External(External),
    Cls { dll: PathBuf, method: String, performance_cores: bool },
    /// FreeArc's built-in 4x4: independent blocks, each compressed with the inner method (these
    /// stages, in compression order). Decoded natively, blocks in parallel.
    FourByFour(Vec<Stage>),
}

#[derive(Debug, Clone)]
pub struct External {
    pub argv: Vec<String>,
    /// Set in the config. Otherwise each process runs in a fresh empty folder, as FreeArc runs
    /// external compressors in a temporary folder (some keep fixed-name temp files there).
    pub workdir: Option<PathBuf>,
    pub input_file: bool,
    pub output_file: bool,
    pub header: bool,
    pub performance_cores: bool,
    /// See `MethodSpec::datafile` (then `output_file` is set too).
    pub datafile: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Stage {
    pub method: Method,
    pub codec: Codec,
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
        let base = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let dir = match cfg.codec_dir.take() {
            Some(d) if d.is_relative() => base.join(d),
            Some(d) => d,
            None => base.to_path_buf(),
        };
        // Absolute, because codec processes run with their working directory set to it.
        cfg.codec_dir = Some(std::path::absolute(&dir).with_context(|| format!("codec_dir {}", dir.display()))?);
        cfg.program_dirs.clear();
        // Tools usually live beside arc.ini (codec_dir), beside the config itself, or in a
        // `tmp` folder next to either; install modes add the repack folder afterwards.
        cfg.add_program_dir(base);
        cfg.add_program_dir(base.join("tmp"));
        if let Some(ini) = cfg.arc_ini_path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            cfg.add_program_dir(ini);
        }
        Ok(cfg)
    }

    /// Adds a folder to search for external decoder programs (ignoring duplicates).
    pub fn add_program_dir(&mut self, dir: impl AsRef<Path>) {
        let dir = dir.as_ref();
        if dir.as_os_str().is_empty() {
            return;
        }
        let abs = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
        if !self.program_dirs.iter().any(|d| same_path(d, &abs)) {
            self.program_dirs.push(abs);
        }
    }

    /// Folders searched for external decoder programs, in order: `codec_dir` first, then the
    /// configured extras and finally the folder of `arc.ini` when it exists.
    pub fn program_dirs(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut push = |p: PathBuf| {
            if !p.as_os_str().is_empty() && !out.iter().any(|d| same_path(d, &p)) {
                out.push(p);
            }
        };
        push(self.codec_dir());
        for d in &self.program_dirs {
            push(d.clone());
        }
        if let Some(parent) = self.arc_ini_path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            push(parent);
        }
        out
    }

    pub fn unarc_dll(&self) -> Option<PathBuf> {
        let p = self.unarc.as_ref()?;
        Some(if p.is_relative() { self.codec_dir().join(p) } else { p.clone() })
    }

    pub fn arc_ini_path(&self) -> Option<PathBuf> {
        match &self.arc_ini {
            Some(p) if p.is_relative() => Some(self.codec_dir().join(p)),
            Some(p) => Some(p.clone()),
            None => Some(self.codec_dir().join("arc.ini")).filter(|p| p.is_file()),
        }
    }

    pub fn codec_dir(&self) -> PathBuf {
        self.codec_dir.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    /// Resolves a block's method chain into stages, in *compression* order (decode runs them reversed).
    pub fn resolve(&self, chain: &str) -> Result<Vec<Stage>> {
        let mut out = Vec::new();
        for m in parse_chain(chain) {
            self.resolve_into(m, &mut out, 0)?;
        }
        Ok(out)
    }

    /// The stages of `stages` and those inside them (4x4's inner method).
    pub fn flatten(stages: &[Stage]) -> Vec<&Stage> {
        let mut out = Vec::new();
        for s in stages {
            out.push(s);
            if let Codec::FourByFour(inner) = &s.codec {
                out.extend(Self::flatten(inner));
            }
        }
        out
    }

    /// Lists methods in `chain` that have no usable decoder, with the reason.
    pub fn missing(&self, chain: &str) -> Vec<String> {
        parse_chain(chain)
            .into_iter()
            .filter_map(|m| {
                let mut v = Vec::new();
                self.resolve_into(m.clone(), &mut v, 0).err().map(|e| format!("{}: {e:#}", m.full()))
            })
            .collect()
    }

    /// Lists methods in `chain` whose external decoder program is missing right now, with the
    /// paths searched. Methods without a decoder at all are left to `missing`.
    pub fn missing_programs(&self, chain: &str) -> Vec<String> {
        let dirs = self.program_dirs();
        let mut out = Vec::new();
        for m in parse_chain(chain) {
            let mut stages = Vec::new();
            if self.resolve_into(m, &mut stages, 0).is_err() {
                continue;
            }
            for s in Self::flatten(&stages) {
                if let Codec::External(e) = &s.codec
                    && let Err(err) = crate::programs::resolve_program(&e.argv[0], &dirs)
                {
                    let msg = format!("{}: {err}", s.method.full());
                    if !out.contains(&msg) {
                        out.push(msg);
                    }
                }
            }
        }
        out
    }

    fn resolve_into(&self, m: Method, out: &mut Vec<Stage>, depth: usize) -> Result<()> {
        ensure!(depth < 16, "alias loop at '{}'", m.name);
        let dir = self.codec_dir();
        if let Some(spec) = self.methods.get(&m.name) {
            if let Some(alias) = &spec.alias {
                for am in parse_chain(alias) {
                    self.resolve_into(am, out, depth + 1)?;
                }
                return Ok(());
            }
            let codec = match (&spec.cmd, &spec.cls) {
                // FreeArc (C_External.cpp DeCompress): with an empty command the flag byte, when
                // the section has one, is still read, and the data is copied through.
                (Some(cmd), None) if cmd.trim().is_empty() => {
                    if spec.header {
                        Codec::FlagOnly
                    } else {
                        Codec::Storing
                    }
                }
                (Some(cmd), None) => Codec::External(external(cmd, spec, &m, &dir)?),
                (None, Some(dll)) => {
                    let dll = if dll.is_relative() { dir.join(dll) } else { dll.clone() };
                    ensure!(dll.is_file(), "CLS dll not found: {}", dll.display());
                    Codec::Cls { dll, method: m.full(), performance_cores: spec.performance_cores }
                }
                (None, None) => bail!("[methods.{}] needs one of cmd / cls / alias", m.name),
                (Some(_), Some(_)) => bail!("[methods.{}] has both cmd and cls", m.name),
            };
            out.push(Stage { method: m, codec });
            return Ok(());
        }
        let dll = dir.join(format!("cls-{}.dll", m.name));
        let codec = if dll.is_file() {
            Codec::Cls { dll, method: m.full(), performance_cores: false }
        } else {
            match builtin(&m, |inner, stages| self.resolve_into(inner, stages, depth + 1))? {
                Some(codec) => codec,
                None => bail!("no decoder (add [methods.{}] to the config or put cls-{}.dll in {})", m.name, m.name, dir.display()),
            }
        };
        out.push(Stage { method: m, codec });
        Ok(())
    }
}

/// The FreeArc methods arc-unpack decodes itself: storing, lzma and 4x4 (`inner` resolves 4x4's
/// inner method). None for any other method.
fn builtin(m: &Method, inner: impl FnOnce(Method, &mut Vec<Stage>) -> Result<()>) -> Result<Option<Codec>> {
    Ok(Some(match m.name.as_str() {
        "storing" => Codec::Storing,
        "lzma" => Codec::Lzma(LzmaParams::from_method(m)?),
        "4x4" => {
            // FreeArc (C_4x4.cpp parse_4x4): 4x4's own options start with a digit or have
            // one second ("b16mb", "t4", "16mb"); the first other one starts the inner method.
            let digit = |p: &String| p.as_bytes().first().is_some_and(u8::is_ascii_digit) || p.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
            let at = m.params.iter().position(|p| !digit(p));
            let Some(at) = at else { bail!("4x4 without an inner method") };
            let inner_method = Method { name: m.params[at].clone(), params: m.params[at + 1..].to_vec() };
            let mut stages = Vec::new();
            inner(inner_method, &mut stages)?;
            Codec::FourByFour(stages)
        }
        _ => return Ok(None),
    }))
}

/// Resolves `chain` with arc-unpack's built-in decoders alone (storing, lzma, 4x4 of those): no
/// config, codec folder or cls-<name>.dll is looked at. For an archive's directory and footer,
/// which are read before any config is known.
pub fn resolve_builtin(chain: &str) -> Result<Vec<Stage>> {
    fn into(m: Method, out: &mut Vec<Stage>, depth: usize) -> Result<()> {
        ensure!(depth < 16, "4x4 nested too deep at '{}'", m.name);
        let codec = builtin(&m, |inner, stages| into(inner, stages, depth + 1))?.with_context(|| format!("'{}' isn't built in", m.full()))?;
        out.push(Stage { method: m, codec });
        Ok(())
    }
    let methods = parse_chain(chain);
    ensure!(!methods.is_empty(), "no method");
    let mut out = Vec::new();
    for m in methods {
        into(m, &mut out, 0)?;
    }
    Ok(out)
}

/// FreeArc's {options} / {X option Y} substitution (C_External.cpp `prepare_cmd`): only the
/// first template in the command is replaced.
pub fn expand_options(cmd: &str, params: &[String], default: &str) -> String {
    let (start, end, before, after) = if let Some(i) = cmd.find("{options}") {
        (i, i + "{options}".len(), "-".to_string(), " ".to_string())
    } else {
        let mut found = None;
        let mut search = 0;
        while let Some(o) = cmd[search..].find('{').map(|o| o + search) {
            let Some(c) = cmd[o..].find('}').map(|c| c + o) else { break };
            let inner = &cmd[o + 1..c];
            if let Some(k) = inner.find("option") {
                found = Some((o, c + 1, inner[..k].to_string(), inner[k + "option".len()..].to_string()));
                break;
            }
            search = o + 1;
        }
        match found {
            Some(f) => f,
            None => return cmd.to_string(),
        }
    };
    let replacement = if params.is_empty() {
        default.to_string()
    } else {
        params.iter().map(|p| format!("{before}{p}{after}")).collect()
    };
    format!("{}{}{}", &cmd[..start], replacement, &cmd[end..])
}

pub fn split_cmdline(s: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut have = false;
    for ch in s.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                have = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if have {
                    args.push(std::mem::take(&mut cur));
                    have = false;
                }
            }
            c => {
                cur.push(c);
                have = true;
            }
        }
    }
    if have {
        args.push(cur);
    }
    args
}

fn external(cmd: &str, spec: &MethodSpec, m: &Method, dir: &Path) -> Result<External> {
    let line = expand_options(cmd, &m.params, &spec.default)
        .replace("{params}", &m.params_str())
        .replace("{codec_dir}", &dir.to_string_lossy());
    let mut argv: Vec<String> = split_cmdline(&line).into_iter().filter(|a| a != "<stdin>" && a != "<stdout>").collect();
    ensure!(!argv.is_empty(), "[methods.{}] cmd is empty", m.name);
    let input_file = argv.iter().any(|a| a.contains("{input}"));
    let output_file = argv.iter().any(|a| a.contains("{output}"));
    // Like CreateProcess (which searches the host program's folder first), a bare program
    // name is looked up in codec_dir.
    let prog = Path::new(&argv[0]);
    if prog.is_relative() {
        for cand in [dir.join(prog), dir.join(format!("{}.exe", argv[0]))] {
            if cand.is_file() {
                argv[0] = cand.to_string_lossy().into_owned();
                break;
            }
        }
    }
    let workdir = spec.workdir.as_ref().map(|w| if w.is_relative() { dir.join(w) } else { w.clone() });
    let datafile = spec.datafile.clone().filter(|_| !output_file);
    let output_file = output_file || datafile.is_some();
    Ok(External { argv, workdir, input_file, output_file, header: spec.header, performance_cores: spec.performance_cores, datafile })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn freearc_option_templates() {
        assert_eq!(expand_options("srep {options}-d - -", &p(&["m3yf"]), ""), "srep -m3yf -d - -");
        assert_eq!(expand_options("x {-option } y", &p(&["a", "b"]), ""), "x -a -b  y");
        assert_eq!(expand_options("x {option} y", &p(&["m3"]), ""), "x m3 y");
        assert_eq!(expand_options("x -o{option} y", &p(&["5"]), ""), "x -o5 y");
        assert_eq!(expand_options("x {options}y", &[], "-m1 "), "x -m1 y");
        assert_eq!(expand_options("no template", &p(&["a"]), ""), "no template");
    }

    #[test]
    fn resolve_builtin_alias_and_cmd() {
        let cfg: Config = toml::from_str(
            r#"
            [methods.magic2]
            alias = "lzma:d4m"
            [methods.srep]
            cmd = 'srep.exe {options}-d {input} {output}'
            header = false
            "#,
        )
        .unwrap();
        let st = cfg.resolve("srep:m3yf+magic2").unwrap();
        assert_eq!(st.len(), 2);
        match &st[0].codec {
            Codec::External(e) => {
                assert_eq!(e.argv, p(&["srep.exe", "-m3yf", "-d", "{input}", "{output}"]));
                assert!(e.input_file && e.output_file && !e.header);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(st[1].codec, Codec::Lzma(p) if p.dict == 4 << 20));
        let missing = cfg.missing("xt3uo+srep");
        assert_eq!(missing.len(), 1);
        assert!(missing[0].starts_with("xt3uo: no decoder"));
    }

    #[test]
    fn stdin_stdout_markers_are_dropped() {
        let cfg: Config = toml::from_str("[methods.x]\ncmd = 'x.exe -d - - <stdin> <stdout>'").unwrap();
        match &cfg.resolve("x").unwrap()[0].codec {
            Codec::External(e) => {
                assert_eq!(e.argv, p(&["x.exe", "-d", "-", "-"]));
                assert!(!e.input_file && !e.output_file && e.header);
            }
            other => panic!("{other:?}"),
        }
    }

    /// An arc.ini section without unpackcmd: only the flag byte (with `header`) is handled.
    #[test]
    fn empty_cmd_passes_data_through() {
        let cfg: Config = toml::from_str("[methods.flagged]\ncmd = ''\n[methods.plain]\ncmd = ' '\nheader = false").unwrap();
        assert!(matches!(cfg.resolve("flagged").unwrap()[0].codec, Codec::FlagOnly));
        assert!(matches!(cfg.resolve("plain:x").unwrap()[0].codec, Codec::Storing));
        assert!(cfg.missing("flagged+plain").is_empty());
    }

    /// What an archive's directory and footer can be decoded with before any config is known.
    #[test]
    fn builtin_chains_for_control_blocks() {
        for chain in ["storing", "lzma:mfbt4:d8m", "lzma:d1m+storing", "4x4:b1mb:lzma:1mb", "4x4:b16mb:t4:lzma+lzma:lc8:lp4:pb4"] {
            assert!(resolve_builtin(chain).is_ok(), "{chain}");
        }
        match &resolve_builtin("4x4:b1mb:lzma:1mb").unwrap()[0].codec {
            Codec::FourByFour(inner) => assert!(matches!(inner[0].codec, Codec::Lzma(p) if p.dict == 1 << 20)),
            other => panic!("{other:?}"),
        }
        for chain in ["", "tor:3", "lzma+delta", "4x4:tor:16mb:c3", "4x4:b1mb", "lzma+aes"] {
            assert!(resolve_builtin(chain).is_err(), "{chain}");
        }
    }

    #[test]
    fn external_program_is_found_when_it_appears_late_or_in_repack_folder() {
        let root = tempfile::tempdir().unwrap();
        let cfg_dir = root.path().join("cfg");
        let codec = root.path().join("codec");
        let repack = root.path().join("repack");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::create_dir_all(&codec).unwrap();
        std::fs::create_dir_all(&repack).unwrap();
        std::fs::write(
            cfg_dir.join("codecs.toml"),
            "codec_dir = '../codec'\n[methods.awc]\ncmd = 'awc.exe {input} {output}'\nheader = false\n",
        )
        .unwrap();
        let mut cfg = Config::load(&cfg_dir.join("codecs.toml")).unwrap();
        assert!(cfg.program_dirs().contains(&codec));
        // Missing now: the diagnostic names the program and lists the searched folders.
        let missing = cfg.missing_programs("awc");
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].contains("awc.exe"), "{missing:?}");
        assert!(missing[0].contains(&codec.display().to_string()), "{missing:?}");
        // Unpacked into {tmp}/codec_dir only after the config was loaded: resolve finds it now.
        std::fs::write(codec.join("awc.exe"), b"MZ").unwrap();
        assert!(cfg.missing_programs("awc").is_empty());
        match &cfg.resolve("awc").unwrap()[0].codec {
            Codec::External(e) => assert_eq!(Path::new(&e.argv[0]), codec.join("awc.exe")),
            other => panic!("{other:?}"),
        }

        // A program present only in the repack folder is found once that folder is added.
        std::fs::remove_file(codec.join("awc.exe")).unwrap();
        cfg.add_program_dir(&repack);
        assert_eq!(cfg.missing_programs("awc").len(), 1);
        std::fs::write(repack.join("awc.exe"), b"MZ").unwrap();
        assert!(cfg.missing_programs("awc").is_empty());
        let found = crate::programs::resolve_program("awc.exe", &cfg.program_dirs()).unwrap();
        assert_eq!(found, repack.join("awc.exe"));
    }

    #[test]
    fn cmdline_quotes() {
        assert_eq!(split_cmdline(r#"a "b c" d"#), vec!["a", "b c", "d"]);
        assert_eq!(split_cmdline(r#"x """#), vec!["x", ""]);
    }
}
