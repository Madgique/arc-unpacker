//! arc-unpack window: pick (or drop) a repack folder, choose what to install, press Install.
//! Launch it by double-clicking, or drop the repack folder onto the .exe.
#![windows_subsystem = "windows"]

use arc_unpack::events::{Event, Level, Sink};
use arc_unpack::extract::{FailedTask, Summary, human};
use arc_unpack::inno::Setup;
use arc_unpack::install::{self, InstallOptions, InstallReport, Scan};
use arc_unpack::pascal::Script;
use arc_unpack::pause::Pause;
use arc_unpack::perf::Priority;
use arc_unpack::setup_script::{self as ss, Choice};
use crossbeam_channel::{Receiver, unbounded};
use eframe::egui::{self, Color32, RichText};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// White on black with one accent (docs/logo.svg).
const BG: Color32 = Color32::from_rgb(17, 17, 18);
const SURFACE: Color32 = Color32::from_rgb(24, 24, 26);
const BORDER: Color32 = Color32::from_rgb(44, 44, 46);
const BORDER_STRONG: Color32 = Color32::from_rgb(70, 70, 74);
const TEXT: Color32 = Color32::from_rgb(236, 233, 226);
const MUTED: Color32 = Color32::from_rgb(143, 140, 134);
const ACCENT: Color32 = Color32::from_rgb(34, 197, 94);
const OK: Color32 = Color32::from_rgb(74, 222, 128);
const BAD: Color32 = Color32::from_rgb(248, 113, 113);
const WARN: Color32 = Color32::from_rgb(251, 191, 36);

/// The window icon, 128 x 128 RGBA (docs/logo.svg rendered).
const LOGO: &[u8] = include_bytes!("../../assets/icon-128.rgba");

fn semibold() -> egui::FontFamily {
    egui::FontFamily::Name("semibold".into())
}

/// Fonts and colours. Segoe UI comes from this PC's Windows folder; without it egui's own
/// font is used.
fn apply_theme(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = arc_unpack::sysdirs::windows().join("Fonts");
    if let Ok(bytes) = std::fs::read(dir.join("segoeui.ttf")) {
        fonts.font_data.insert("segoe".into(), Arc::new(egui::FontData::from_owned(bytes)));
        fonts.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "segoe".into());
    }
    let mut bold: Vec<String> = Vec::new();
    if let Ok(bytes) = std::fs::read(dir.join("seguisb.ttf")) {
        fonts.font_data.insert("segoe-semibold".into(), Arc::new(egui::FontData::from_owned(bytes)));
        bold.push("segoe-semibold".into());
    }
    bold.extend(fonts.families.get(&egui::FontFamily::Proportional).cloned().unwrap_or_default());
    // Bahnschrift is a variable font: SemiBold Condensed is its width and weight axes set.
    let mut condensed: Vec<String> = Vec::new();
    if let Ok(bytes) = std::fs::read(dir.join("bahnschrift.ttf")) {
        use egui::epaint::text::{FontTweak, VariationCoords};
        let tweak = FontTweak { coords: VariationCoords::new([(b"wdth", 75.0), (b"wght", 600.0)]), y_offset_factor: CAP_DROP, ..Default::default() };
        fonts.font_data.insert("bahnschrift-condensed".into(), Arc::new(egui::FontData::from_owned(bytes).tweak(tweak)));
        condensed.push("bahnschrift-condensed".into());
    }
    condensed.extend(bold.iter().cloned());
    fonts.families.insert(semibold(), bold);
    fonts.families.insert(cond(), condensed);
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|style| {
        use egui::{FontFamily::Proportional, FontId, Stroke, TextStyle};
        style.text_styles.insert(TextStyle::Body, FontId::new(15.0, Proportional));
        style.text_styles.insert(TextStyle::Button, FontId::new(15.0, Proportional));
        style.text_styles.insert(TextStyle::Small, FontId::new(12.5, Proportional));
        style.text_styles.insert(TextStyle::Heading, FontId::new(22.0, semibold()));
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(14.0, 7.0);
        style.spacing.interact_size.y = 32.0;
        style.spacing.icon_width = 18.0;
        let v = &mut style.visuals;
        *v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = BG;
        v.extreme_bg_color = SURFACE;
        v.faint_bg_color = SURFACE;
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = Color32::from_rgb(22, 101, 52);
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        let radius = egui::CornerRadius::same(8);
        let w = &mut v.widgets;
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.corner_radius = radius;
        for (state, fill, border) in [
            (&mut w.inactive, Color32::from_rgb(32, 32, 36), BORDER),
            (&mut w.hovered, Color32::from_rgb(44, 44, 48), BORDER_STRONG),
            (&mut w.active, Color32::from_rgb(56, 56, 62), BORDER_STRONG),
            (&mut w.open, Color32::from_rgb(44, 44, 48), BORDER_STRONG),
        ] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::new(1.0, border);
            state.fg_stroke = Stroke::new(1.0, TEXT);
            state.corner_radius = radius;
            state.expansion = 0.0;
        }
    });
}

/// The drop area shown until a repack is picked, in the logo's style (as docs/drop.svg): its three
/// streams, white, green and white, trail a folder that the pointer carries in. While a folder is
/// dragged over the window, the area turns green and the folder settles. (Run as administrator,
/// the window only hears of the drop itself, not the drag before it, so then nothing lights up.)
fn drop_zone(ui: &mut egui::Ui, active: bool) -> egui::Response {
    use egui::epaint::RectShape;
    use egui::{CornerRadius, Rect, Shape, Stroke, pos2, vec2};
    let ctx = ui.ctx().clone();
    let t = ctx.animate_bool_with_time(egui::Id::unique("drop-zone-active"), active, 0.2);
    // The art is drawn in the units of docs/drop.svg (x 180..640, y 120..350), at this scale;
    // below it, two lines of text.
    let s = 0.55;
    let (pad, text_h) = (30.0, 16.0 + 29.0 + 20.0);
    let (zone, response) = ui.allocate_exact_size(vec2(ui.available_width(), pad + 230.0 * s + text_h + pad), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    // Clicking it opens the folder picker: a lighter border says so on hover.
    let border = if response.hovered() && !active { INK_DIM } else { HAIR };
    let painter = ui.painter_at(zone);
    painter.rect(
        zone,
        3u8,
        Color32::TRANSPARENT.lerp_to_gamma(ACCENT.gamma_multiply(0.08), t),
        Stroke::new(1.0 + t, border.lerp_to_gamma(ACCENT, t)),
        egui::StrokeKind::Inside,
    );

    let origin = pos2(zone.center().x - (640.0 - 180.0) * s / 2.0, zone.top() + pad);
    let at = |x: f32, y: f32| origin + vec2((x - 180.0) * s, (y - 120.0) * s);

    // The streams: fading in from the left, as long as the logo's (green longest, then white,
    // white), ending under the folder.
    let ramp_id = egui::Id::unique("drop-zone-ramp");
    let ramp = ctx.data(|d| d.get_temp::<egui::TextureHandle>(ramp_id)).unwrap_or_else(|| {
        let pixels = (0..64).map(|i| Color32::from_white_alpha((i * 255 / 63) as u8)).collect();
        let texture = ctx.load_texture("drop-zone-ramp", egui::ColorImage::new([64, 1], pixels), egui::TextureOptions::LINEAR);
        ctx.data_mut(|d| d.insert_temp(ramp_id, texture.clone()));
        texture
    });
    let up = vec2(2.0, -1.0).normalized();
    let white = Color32::WHITE.gamma_multiply(0.3);
    for (y, len, color) in [(180.0, 230.0, white), (215.0, 280.0, ACCENT.gamma_multiply(0.95)), (250.0, 170.0, white)] {
        let center = at(470.0, y) - up * (len * s / 2.0);
        let stream = RectShape::filled(Rect::from_center_size(center, vec2(len * s, 16.0 * s)), 0u8, color)
            .with_texture(ramp.id(), Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)))
            .with_angle(up.angle());
        painter.add(stream);
    }

    // The folder, tilted on its way in; it straightens and settles while a drop is coming.
    let shift = vec2(4.0, 12.0) * (t * s);
    let tilt = (-8.0f32).to_radians() * (1.0 - t);
    let pivot = at(540.0, 200.0) + shift;
    let r = |v: f32| (v * s).round() as u8;
    let part = |x0: f32, y0: f32, x1: f32, y1: f32, corners: CornerRadius, fill: Color32| {
        RectShape::filled(Rect::from_min_max(at(x0, y0) + shift, at(x1, y1) + shift), corners, fill).with_angle_and_pivot(tilt, pivot)
    };
    painter.add(part(460.0, 138.0, 530.0, 168.0, CornerRadius { nw: r(14.0), ne: r(8.0), sw: 0, se: 0 }, MUTED));
    painter.add(part(460.0, 154.0, 620.0, 262.0, CornerRadius::same(r(14.0)), MUTED));
    painter.add(part(460.0, 170.0, 620.0, 262.0, CornerRadius { nw: r(12.0), ne: r(12.0), sw: r(14.0), se: r(14.0) }, Color32::WHITE));

    // The pointer carrying it: filled as triangles (its outline isn't convex), then outlined.
    let tip = at(598.0, 224.0) + shift;
    let outline: Vec<egui::Pos2> =
        [(0.0, 0.0), (0.0, 40.0), (10.0, 31.0), (18.0, 48.0), (26.0, 44.0), (18.0, 28.0), (32.0, 28.0)].iter().map(|&(x, y)| tip + vec2(x, y) * s).collect();
    let mut mesh = egui::Mesh::default();
    for &p in &outline {
        mesh.colored_vertex(p, Color32::WHITE);
    }
    for [a, b, c] in [[0, 1, 2], [0, 2, 5], [0, 5, 6], [2, 3, 4], [2, 4, 5]] {
        mesh.add_triangle(a, b, c);
    }
    painter.add(Shape::mesh(mesh));
    painter.add(Shape::closed_line(outline, Stroke::new(1.4, BG)));

    let title = if active { "DROP TO USE THIS REPACK" } else { "DROP A REPACK FOLDER HERE, OR CLICK TO BROWSE" };
    let y = at(0.0, 350.0).y + 16.0;
    painter.text(pos2(zone.center().x, y), egui::Align2::CENTER_TOP, title, egui::FontId::new(22.0, cond()), INK.lerp_to_gamma(Color32::WHITE, t));
    painter.text(
        pos2(zone.center().x, y + 29.0),
        egui::Align2::CENTER_TOP,
        "THE FOLDER WITH SETUP.EXE AND THE FG-*.BIN FILES",
        egui::FontId::new(17.0, cond()),
        INK_DIM,
    );
    response
}

fn main() -> eframe::Result {
    // Before anything else: every program this one starts gets Windows' cmd.exe as ComSpec,
    // never one set in the user's environment (`sysdirs::comspec`).
    arc_unpack::sysdirs::use_windows_comspec();
    // Started by a stand-in for FreeArc's unarc as arc-unpack's program (an install from this
    // window runs it, never one found next to it): it extracts, with no window.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let Some(code) = arc_unpack::tools::extract_main(&args) {
        std::process::exit(code);
    }
    arc_unpack::guard::kill_descendants_on_exit();
    arc_unpack::perf::tune_self();
    let flags = Flags::parse();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([780.0, 560.0])
            .with_icon(egui::IconData { rgba: LOGO.to_vec(), width: 128, height: 128 })
            // Run as administrator, the window can't receive Explorer's drag-and-drop: see
            // `elevated_drop`, which takes over then.
            .with_drag_and_drop(!arc_unpack::guard::is_elevated()),
        ..Default::default()
    };
    eframe::run_native(
        "arc-unpack",
        options,
        Box::new(move |cc| {
            apply_theme(&cc.egui_ctx);
            if arc_unpack::guard::is_elevated() {
                elevated_drop::install(cc);
            }
            Ok(Box::new(App::new(flags)))
        }),
    )
}

/// Drag-and-drop for a window run as administrator. Explorer runs without administrator rights,
/// and Windows doesn't deliver its (OLE) drag-and-drop to a program with more rights. The older
/// WM_DROPFILES way can be let through, so the window uses that instead.
mod elevated_drop {
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryFileW, HDROP, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{ChangeWindowMessageFilterEx, MSGFLT_ALLOW, WM_COPYDATA, WM_DROPFILES};

    /// The message Windows uses to copy the dropped file list across to the window.
    const WM_COPYGLOBALDATA: u32 = 0x0049;
    static DROPPED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    static CTX: OnceLock<eframe::egui::Context> = OnceLock::new();

    pub fn install(cc: &eframe::CreationContext<'_>) {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let Ok(handle) = cc.window_handle() else { return };
        let RawWindowHandle::Win32(h) = handle.as_raw() else { return };
        let hwnd = h.hwnd.get() as HWND;
        let _ = CTX.set(cc.egui_ctx.clone());
        // SAFETY: a live window of this thread; the subclass procedure lives for the program.
        unsafe {
            for msg in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
                ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, std::ptr::null_mut());
            }
            DragAcceptFiles(hwnd, 1);
            SetWindowSubclass(hwnd, Some(on_message), 1, 0);
        }
    }

    /// Paths dropped since the last call.
    pub fn take() -> Vec<PathBuf> {
        std::mem::take(&mut *DROPPED.lock().unwrap_or_else(|e| e.into_inner()))
    }

    unsafe extern "system" fn on_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize) -> LRESULT {
        if msg != WM_DROPFILES {
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        let drop = wparam as HDROP;
        let mut paths = Vec::new();
        // SAFETY: `drop` is the HDROP Windows passed with WM_DROPFILES; buffers are sized to it.
        unsafe {
            for i in 0..DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0) {
                let mut buf = vec![0u16; DragQueryFileW(drop, i, std::ptr::null_mut(), 0) as usize + 1];
                let n = DragQueryFileW(drop, i, buf.as_mut_ptr(), buf.len() as u32) as usize;
                paths.push(PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])));
            }
            DragFinish(drop);
        }
        DROPPED.lock().unwrap_or_else(|e| e.into_inner()).extend(paths);
        if let Some(ctx) = CTX.get() {
            ctx.request_repaint();
        }
        0
    }
}

/// Command line: an optional repack folder (or a file in it), plus hidden flags used for
/// screenshots and end-to-end tests of the window.
#[derive(Default)]
struct Flags {
    repack: Option<PathBuf>,
    /// `--install-to <dir>`
    target: Option<String>,
    /// `--auto-install`: press Install as soon as it's possible.
    auto_install: bool,
    /// `--screenshot <file.png>`: save the window when it's ready (or, with --auto-install,
    /// `<file>-installing.png` mid-install and `<file>-done.png` at the end), then close.
    screenshot: Option<PathBuf>,
    /// `--select a,b`: tick exactly these components once the repack is read.
    select: Option<BTreeSet<String>>,
    /// `--ram-limit <GB>`: tick "Limit RAM to" with this value.
    ram_limit: Option<u32>,
}

impl Flags {
    fn parse() -> Flags {
        let mut f = Flags::default();
        let mut args = std::env::args_os().skip(1);
        while let Some(a) = args.next() {
            match a.to_str() {
                Some("--install-to") => f.target = args.next().map(|v| v.to_string_lossy().into_owned()),
                Some("--auto-install") => f.auto_install = true,
                Some("--screenshot") => f.screenshot = args.next().map(PathBuf::from),
                Some("--ram-limit") => f.ram_limit = args.next().and_then(|v| v.to_str()?.parse().ok()),
                Some("--select") => {
                    f.select = args.next().map(|v| v.to_string_lossy().split(',').map(|c| c.trim().to_ascii_lowercase()).filter(|c| !c.is_empty()).collect())
                }
                _ => f.repack = f.repack.take().or_else(|| repack_dir_of(PathBuf::from(&a))),
            }
        }
        f
    }
}

/// A dropped/opened path as a repack folder: the folder itself, or the folder of a setup.exe /
/// .bin file inside it.
fn repack_dir_of(p: PathBuf) -> Option<PathBuf> {
    if p.is_dir() {
        Some(p)
    } else if p.is_file() {
        p.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

fn default_target(repack: &Path) -> String {
    let name = repack.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // "Title [Some Repack]" -> "Title"
    let clean = name.split(" [").next().unwrap_or(&name).trim().to_string();
    let base = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    format!("{base}\\Games\\{}", if clean.is_empty() { "Game".into() } else { clean })
}

/// "1 min 24 s", "45 s", "1 h 3 min".
fn duration(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

/// "0:51", "1:02:05".
fn clock(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s % 3600 / 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// "3,489".
fn count(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What reading a repack folder found (done in the background).
struct Analysis {
    repack: PathBuf,
    setup_exe: Option<PathBuf>,
    inno: Option<Arc<Setup>>,
    /// The installer's script, if arc-unpack can run it.
    script: Option<Arc<Script>>,
    scan: Arc<Scan>,
    choices: Vec<Choice>,
    /// The base game's components (unticking all of them = add parts to an installed game).
    base: BTreeSet<String>,
    /// Runtimes the game needs (DirectX, Visual C++, ...), with whether this PC has them.
    runtimes: Vec<arc_unpack::runtimes::Runtime>,
    /// Why the script can't be used (then the archives are extracted directly).
    note: Option<String>,
    /// Optional parts that weren't downloaded, with their missing archives.
    not_downloaded: BTreeMap<String, Vec<String>>,
}

/// The optional parts whose archives aren't in the repack folder, with those archives (the
/// repack's own installer greys these out too). Each part is planned on its own on top of the
/// base game: the optional archives it adds that are missing are its own.
fn not_downloaded(inno: &Setup, script: &Script, exe: &Path, repack: &Path, choices: &[Choice], base: &BTreeSet<String>) -> BTreeMap<String, Vec<String>> {
    let missing = |selected: BTreeSet<String>| -> Vec<String> {
        match ss::plan_with(inno, script, exe, repack, Path::new("C:\\arc-unpack-plan"), Some(selected)) {
            Ok(plan) => ss::preflight(&plan, repack).missing.into_iter().filter(|m| ss::is_optional_archive(m)).collect(),
            Err(_) => Vec::new(),
        }
    };
    let always: BTreeSet<String> = choices.iter().filter(|c| c.fixed || base.contains(&c.name)).map(|c| c.name.clone()).collect();
    let before = missing(always.clone());
    let mut out = BTreeMap::new();
    for c in choices.iter().filter(|c| !always.contains(&c.name)) {
        let mut selected = always.clone();
        selected.insert(c.name.clone());
        if let Some((parent, _)) = c.name.rsplit_once('\\') {
            selected.insert(parent.to_string());
        }
        let own: Vec<String> = missing(selected).into_iter().filter(|m| !before.contains(m)).collect();
        if !own.is_empty() {
            out.insert(c.name.clone(), own);
        }
    }
    out
}

fn analyze(repack: PathBuf) -> Result<Analysis, String> {
    let scan = install::scan(&repack, None).map_err(|e| format!("{e:#}"))?;
    let setup_exe = scan.setup.clone();
    let mut a = Analysis {
        repack: repack.clone(),
        setup_exe: setup_exe.clone(),
        inno: None,
        script: None,
        scan: Arc::new(scan),
        choices: Vec::new(),
        base: BTreeSet::new(),
        runtimes: Vec::new(),
        note: None,
        not_downloaded: BTreeMap::new(),
    };
    let Some(exe) = setup_exe else {
        a.note = Some("No setup.exe here, so its install steps can't be run.".into());
        return Ok(a);
    };
    let inno = match Setup::open(&exe) {
        Ok(i) => Arc::new(i),
        Err(e) => {
            a.note = Some(format!("This setup.exe isn't supported ({e:#})."));
            return Ok(a);
        }
    };
    let usable = (|| -> anyhow::Result<(Script, Vec<Choice>)> {
        anyhow::ensure!(!inno.code.is_empty(), "it has no install script");
        let script = Script::load(&inno.code)?;
        let plan = ss::plan_with(&inno, &script, &exe, &repack, Path::new("C:\\arc-unpack-plan"), None)?;
        if let Some(e) = &plan.error {
            anyhow::bail!("{e}");
        }
        let choices = ss::choices(&inno, &plan, &repack);
        Ok((script, choices))
    })();
    match usable {
        Ok((script, choices)) => {
            a.runtimes = arc_unpack::runtimes::of_repack(&inno, Some(&script), &ss::repack_files(&repack));
            a.base = ss::base_components(&inno);
            a.not_downloaded = not_downloaded(&inno, &script, &exe, &repack, &choices, &a.base);
            a.script = Some(Arc::new(script));
            a.choices = choices;
        }
        Err(e) => {
            a.note = Some(format!("The installer's own steps can't be run ({e:#}); the archives will be extracted directly."));
            a.base = ss::base_components(&inno);
        }
    }
    a.inno = Some(inno);
    Ok(a)
}

/// Creates the installer's desktop shortcuts: "Created <names> on the desktop", or why not.
/// Creates the installer's desktop shortcuts after the install (and adds them to the game's
/// uninstall list, so uninstalling removes them too).
fn make_shortcuts(shortcuts: &[ss::Shortcut], game: &Path) -> Result<String, String> {
    let made = ss::create_desktop_shortcuts(shortcuts).map_err(|e| format!("{e:#}"))?;
    let _ = arc_unpack::uninstall::add_shortcuts(game, &made);
    Ok(format!("Created {} on the desktop", made.iter().filter_map(|p| p.file_stem()).map(|n| n.to_string_lossy()).collect::<Vec<_>>().join(", ")))
}

/// Whether this selection only adds parts to an installed game (no base-game component ticked).
fn adding_parts(a: &Analysis, selected: &BTreeSet<String>) -> bool {
    !a.base.is_empty() && a.base.is_disjoint(selected)
}

/// The ticked optional parts, by their labels ("Bonus Soundtrack, Artbook").
fn part_labels(a: &Analysis, selected: &BTreeSet<String>) -> String {
    let labels: Vec<&str> = a.choices.iter().filter(|c| !a.base.contains(&c.name) && selected.contains(&c.name)).map(|c| c.label.as_str()).collect();
    if labels.is_empty() { "nothing".into() } else { labels.join(", ") }
}

/// What the current selection needs from the folder and the disk.
#[derive(Default, Clone)]
struct Check {
    missing: Vec<String>,
    need: u64,
    steps: usize,
    error: Option<String>,
    /// Archives this selection takes.
    parts: ss::Parts,
    /// Repack archives the selection extracts.
    archives: usize,
    /// Adding parts: the game installed in the chosen folder, or why it isn't usable.
    installed: Option<Result<install::InstalledGame, String>>,
}

fn check(a: &Analysis, selected: &BTreeSet<String>, target: &str, only_archives: Option<&[String]>) -> Check {
    let target_path = Path::new(target.trim());
    let (Some(inno), Some(script), Some(exe)) = (&a.inno, &a.script, &a.setup_exe) else {
        let (need, _) = install::install_need(&a.scan, None, only_archives, Some(target_path).filter(|p| !p.as_os_str().is_empty()));
        return Check { need, ..Default::default() };
    };
    match ss::plan_with(inno, script, exe, &a.repack, Path::new("C:\\arc-unpack-plan"), Some(selected.clone())) {
        Ok(plan) => {
            let pf = ss::preflight(&plan, &a.repack);
            let (need, _) = install::install_need(&a.scan, Some(&pf), only_archives, Some(target_path).filter(|p| !p.as_os_str().is_empty()));
            let installed = plan.parts.only_optional.then(|| install::find_installed(inno, target_path).map_err(|e| format!("{e:#}")));
            let archives = match only_archives {
                Some(names) => pf.needed.iter().filter(|p| install::archive_wanted(p, Some(names))).count(),
                None => pf.needed.len(),
            };
            Check { missing: pf.missing, need, steps: plan.steps.len(), error: plan.error, parts: plan.parts, archives, installed }
        }
        Err(e) => Check { error: Some(format!("{e:#}")), ..Default::default() },
    }
}

struct JobView {
    label: String,
    total: u64,
    done: u64,
    /// Decoded bytes expected / produced so far.
    out_total: u64,
    out_done: u64,
    started: Instant,
    finished: Option<(f64, Option<String>)>,
}

/// A file being hashed by the installed-file check.
struct CheckFileView {
    path: String,
    size: u64,
    done: u64,
}

/// Progress of the installed-file MD5 check ("Checking files").
#[derive(Default)]
struct CheckView {
    files_total: usize,
    bytes_total: u64,
    files_done: usize,
    bytes_done: u64,
    active: BTreeMap<usize, CheckFileView>,
}

/// A step of the install's script, as the left column lists it.
struct StepView {
    index: usize,
    label: String,
    started: Instant,
    /// How long it took, from the engine's line for it; None while it runs.
    secs: Option<f64>,
    failed: bool,
}

#[derive(Default)]
struct Progress {
    phase: String,
    phase_started: Option<Instant>,
    jobs: BTreeMap<usize, JobView>,
    total: u64,
    total_fixed: bool,
    /// Decoded bytes the whole install produces (0 if unknown).
    total_out: u64,
    step: Option<(usize, usize, String)>,
    /// The script's steps so far, in order.
    steps: Vec<StepView>,
    /// The installed-file check, while that phase runs.
    check: Option<CheckView>,
    log: Vec<(Level, String)>,
    /// (time, bytes done) over the last few seconds, for a steady speed readout.
    samples: std::collections::VecDeque<(Instant, u64)>,
    /// Last speed readout, held while paused so the display freezes instead of going blank.
    last_speed: Option<f64>,
}

impl Progress {
    /// Bytes per second over the last ~4 seconds of active time. While paused the previous
    /// readout is returned unchanged.
    fn speed(&mut self, done: u64, pause: &Pause) -> Option<f64> {
        if pause.is_paused() {
            return self.last_speed;
        }
        let now = Instant::now();
        if self.samples.back().is_none_or(|(t, _)| now.duration_since(*t) >= Duration::from_millis(250)) {
            self.samples.push_back((now, done));
        }
        while self.samples.len() > 2 && self.samples.front().is_some_and(|(t, _)| pause.active_between(*t, now) > Duration::from_secs(4)) {
            self.samples.pop_front();
        }
        let (t0, d0) = *self.samples.front()?;
        let secs = pause.active_between(t0, now).as_secs_f64();
        let speed = (secs >= 1.0).then(|| done.saturating_sub(d0) as f64 / secs);
        if speed.is_some() {
            self.last_speed = speed;
        }
        speed
    }
}

struct Running {
    events: Receiver<Event>,
    result: Receiver<anyhow::Result<InstallReport>>,
    cancel: Arc<AtomicBool>,
    skip_verify: Arc<AtomicBool>,
    pause: Pause,
    /// Failed extraction tasks (with full context) accumulated during this run.
    failures: Arc<Mutex<Vec<FailedTask>>>,
    started: Instant,
}

#[derive(Default)]
struct RetryReport {
    succeeded: Vec<String>,
    summary: Summary,
    failed: Vec<FailedTask>,
}

/// Background manual retry of failed extraction tasks.
struct RetryState {
    events: Receiver<Event>,
    result: Receiver<anyhow::Result<RetryReport>>,
    cancel: Arc<AtomicBool>,
    pause: Pause,
    started: Instant,
    total: usize,
}

enum Outcome {
    Done { report: InstallReport, secs: f64 },
    Failed(String),
}

struct App {
    repack: String,
    target: String,
    /// The target was filled in automatically (so a new repack may replace it).
    target_auto: bool,
    edited: Instant,
    analysis: Option<Result<Arc<Analysis>, String>>,
    /// The folder `analysis` is about (also when reading it failed, so it isn't read again and again).
    analyzed: Option<String>,
    analyzing: Option<(String, Receiver<Result<Analysis, String>>)>,
    selected: BTreeSet<String>,
    check: Option<Check>,
    checking: Option<((BTreeSet<String>, String, String), Receiver<Check>)>,
    checked_for: Option<(BTreeSet<String>, String, String)>,
    /// `--select`: the parts to tick once the repack is read.
    preset: Option<BTreeSet<String>>,
    /// The parts being added to an installed game (for the result's title), if that's the run.
    adding: Option<String>,
    /// When the running check started (its result is only dimmed if it takes a moment).
    check_started: Instant,
    limit_ram: bool,
    /// The limit to use when `limit_ram` is ticked, in GB.
    ram_limit_gb: u32,
    /// Skip archives listed as completed and MD5-validated in the target's state file.
    resume: bool,
    /// Blocks decoded at the same time.
    jobs: usize,
    /// Archives extracted/checked at the same time (0 = no extra limit).
    max_archives: usize,
    /// Logical CPUs available on this PC and the selected subset (bit i = CPU i).
    available_cpu_mask: u64,
    cpu_mask: u64,
    /// CCD/die (or L3 cache) groups shown one per line in the CPU selector.
    cpu_groups: Vec<arc_unpack::perf::CpuGroup>,
    /// Windows priority for arc-unpack and all its children (None = default tuned policy).
    priority: Option<Priority>,
    skip_check: bool,
    /// Skip the installed-file MD5 check ("Checking files") after installing.
    skip_file_check: bool,
    /// Only these archives (comma-separated names); empty = all. See `--archives`.
    only_archives: String,
    /// Optional `--cache-dir` (codec temp folder); empty = `%LOCALAPPDATA%\arc-unpack`.
    cache_dir: String,
    /// Install the runtimes this PC is missing after the game (opt-in: it downloads).
    install_runtimes: bool,
    progress: Progress,
    running: Option<Running>,
    /// Failed tasks from the last run, kept for individual or "Retry all" commands.
    failed_tasks: Vec<FailedTask>,
    retrying: Option<RetryState>,
    outcome: Option<Outcome>,
    /// "Create a desktop shortcut" and "Create a Start menu entry" (made once the install
    /// succeeded), and whether the desktop one was asked for in the install that ran.
    create_shortcut: bool,
    start_menu: bool,
    desktop_asked: bool,
    shortcut_result: Option<Result<String, String>>,
    cpu: f64,
    ram: (u64, u64),
    free: Option<(String, Option<u64>, Instant)>,
    last_sample: Instant,
    screenshot: Option<PathBuf>,
    /// Frames the window has been settled for (screenshot timing).
    settled_frames: u32,
    shots_taken: u32,
    auto_install: bool,
    /// The path being typed in, if one is (clicking a step's path turns it into a text box).
    editing: Option<Field>,
    /// The left column shows the log instead of its table.
    show_log: bool,
    /// Requested CPU subset for the running install, checked once a second for external
    /// overrides (Process Lasso etc.), and whether the warning was already logged.
    checked_cpu_mask: Option<u64>,
    affinity_warned: bool,
    next_affinity_check: Instant,
    /// The window was closed during an install: asking whether to stop it.
    confirm_close: bool,
    /// STOP AND CLOSE was pressed: close once the install has stopped.
    close_when_stopped: bool,
}

/// The two paths the window asks for.
#[derive(Clone, Copy, PartialEq)]
enum Field {
    Repack,
    Target,
}

impl App {
    fn new(flags: Flags) -> Self {
        let mut app = App {
            repack: String::new(),
            target: String::new(),
            target_auto: true,
            edited: Instant::now(),
            analysis: None,
            analyzed: None,
            analyzing: None,
            selected: BTreeSet::new(),
            check: None,
            checking: None,
            checked_for: None,
            preset: flags.select,
            adding: None,
            check_started: Instant::now(),
            limit_ram: flags.ram_limit.is_some(),
            ram_limit_gb: flags.ram_limit.map_or_else(default_ram_limit_gb, |gb| gb.clamp(2, physical_ram_gb())),
            resume: true,
            jobs: 3,
            max_archives: 0,
            available_cpu_mask: arc_unpack::perf::available_cpu_mask(),
            cpu_mask: arc_unpack::perf::available_cpu_mask(),
            cpu_groups: arc_unpack::perf::cpu_groups(),
            priority: None,
            skip_check: false,
            skip_file_check: false,
            only_archives: String::new(),
            cache_dir: String::new(),
            // As FitGirl's installer, which ticks DirectX and Visual C++ (only offered when missing).
            install_runtimes: true,
            progress: Progress::default(),
            running: None,
            failed_tasks: Vec::new(),
            retrying: None,
            outcome: None,
            create_shortcut: true,
            start_menu: true,
            desktop_asked: false,
            shortcut_result: None,
            cpu: 0.0,
            ram: (0, 0),
            free: None,
            last_sample: Instant::now() - Duration::from_secs(1),
            screenshot: flags.screenshot,
            settled_frames: 0,
            shots_taken: 0,
            auto_install: flags.auto_install,
            editing: None,
            show_log: false,
            checked_cpu_mask: None,
            affinity_warned: false,
            next_affinity_check: Instant::now(),
            confirm_close: false,
            close_when_stopped: false,
        };
        if let Some(d) = flags.repack {
            app.set_repack(&d);
        }
        if let Some(t) = flags.target {
            app.target = t;
            app.target_auto = false;
        }
        app
    }

    fn set_repack(&mut self, dir: &Path) {
        self.repack = dir.display().to_string();
        self.edited = Instant::now() - Duration::from_secs(1);
        if self.target_auto || self.target.is_empty() {
            self.target = default_target(dir);
            self.target_auto = true;
        }
    }

    /// Reads the repack folder in the background once its path has stopped changing.
    fn analyze_if_needed(&mut self, ctx: &egui::Context) {
        let path = self.repack.trim().to_string();
        let current = self.analyzing.as_ref().map(|(p, _)| p.clone()).or_else(|| self.analyzed.clone());
        if path.is_empty() || current.as_deref() == Some(path.as_str()) || self.edited.elapsed() < Duration::from_millis(300) {
            return;
        }
        if !Path::new(&path).is_dir() {
            self.analysis = Some(Err("That folder doesn't exist.".into()));
            return;
        }
        let (tx, rx) = unbounded();
        let (p, c) = (PathBuf::from(&path), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(analyze(p));
            c.request_repaint();
        });
        self.analyzing = Some((path, rx));
        self.analysis = None;
        self.check = None;
        self.checked_for = None;
        self.outcome = None;
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        if let Some((path, rx)) = &self.analyzing
            && let Ok(r) = rx.try_recv()
        {
            let path = path.clone();
            let stale = path.as_str() != self.repack.trim();
            self.analyzing = None;
            if !stale {
                if let Ok(a) = &r {
                    self.selected = match &self.preset {
                        Some(p) => p.clone(),
                        None => a
                            .choices
                            .iter()
                            .filter(|c| (c.fixed || c.default) && !a.not_downloaded.contains_key(&c.name))
                            .map(|c| c.name.clone())
                            .collect(),
                    };
                }
                self.analysis = Some(r.map(Arc::new));
                self.analyzed = Some(path.clone());
            }
        }
        let key = (self.selected.clone(), self.target.trim().to_string(), self.only_archives.trim().to_string());
        if let Some((for_key, rx)) = &self.checking
            && let Ok(c) = rx.try_recv()
        {
            if *for_key == key {
                self.check = Some(c);
                self.checked_for = Some(for_key.clone());
            }
            self.checking = None;
        }
        // Re-check what the selection needs whenever it (or the game folder) changes.
        if let Some(Ok(a)) = &self.analysis
            && self.checking.is_none()
            && self.checked_for.as_ref() != Some(&key)
        {
            let (tx, rx) = unbounded();
            let only = install::parse_archive_names(&key.2);
            let (a, sel, target, c) = (a.clone(), key.0.clone(), key.1.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(check(&a, &sel, &target, only.as_deref()));
                c.request_repaint();
            });
            self.checking = Some((key, rx));
            self.check_started = Instant::now();
        }
    }

    fn free_space(&mut self) -> Option<u64> {
        let stale = self.free.as_ref().is_none_or(|(t, _, at)| *t != self.target || at.elapsed() > Duration::from_secs(3));
        if stale {
            let t = self.target.trim();
            let f = if t.is_empty() { None } else { arc_unpack::guard::free_space(Path::new(t)) };
            self.free = Some((self.target.clone(), f, Instant::now()));
        }
        self.free.as_ref().and_then(|(_, f, _)| *f)
    }

    fn start(&mut self, ctx: &egui::Context) {
        if self.retrying.is_some() {
            return;
        }
        let (etx, erx) = unbounded::<Event>();
        let (rtx, rrx) = unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let skip_verify = Arc::new(AtomicBool::new(false));
        let pause = Pause::new();
        let failures = Arc::new(Mutex::new(Vec::<FailedTask>::new()));
        let repaint = ctx.clone();
        let sink: Sink = Arc::new(move |e| {
            let _ = etx.send(e);
            repaint.request_repaint();
        });
        let script = matches!(&self.analysis, Some(Ok(a)) if a.script.is_some());
        self.adding = match (&self.analysis, &self.check) {
            (Some(Ok(a)), Some(c)) if c.parts.only_optional => Some(part_labels(a, &self.selected)),
            _ => None,
        };
        let cache = {
            let t = self.cache_dir.trim();
            if t.is_empty() { install::default_cache_dir() } else { PathBuf::from(t) }
        };
        arc_unpack::perf::set_priority(self.priority);
        let selected = if self.cpu_mask == 0 { self.available_cpu_mask } else { self.cpu_mask & self.available_cpu_mask };
        let cpu_arg = if selected == self.available_cpu_mask { None } else { Some(selected) };
        let mut cpu_warned = cpu_arg.is_none();
        let cpu_note = if arc_unpack::perf::set_cpu_affinity(cpu_arg) {
            let actual = arc_unpack::perf::process_cpu_mask();
            if actual != selected {
                cpu_warned = true;
                Some((
                    Level::Warn,
                    format!(
                        "CPU selection not applied (asked {selected:#x}, process is {actual:#x}): check for Process Lasso / \
                         ProcessGovernor or another tool that sets CPU affinity for arc-unpack and disable its rule"
                    ),
                ))
            } else {
                (selected != self.available_cpu_mask).then(|| {
                    (Level::Info, format!("CPU selection: {}/{} logical CPUs", selected.count_ones(), self.available_cpu_mask.count_ones()))
                })
            }
        } else {
            cpu_warned = true;
            Some((
                Level::Warn,
                format!(
                    "Windows rejected the CPU selection {selected:#x}; using all CPUs (check for Process Lasso / \
                     ProcessGovernor or another tool that sets CPU affinity for arc-unpack)"
                ),
            ))
        };
        let opts = InstallOptions {
            repack_dir: PathBuf::from(self.repack.trim()),
            target_dir: PathBuf::from(self.target.trim()),
            cache_dir: cache,
            config: None,
            verify_md5: !self.skip_check,
            verify_files: !self.skip_file_check,
            jobs: self.jobs.clamp(1, 64),
            heavy_jobs: if self.limit_ram { 1 } else { 2 },
            writers: 8,
            max_archives: self.max_archives,
            priority: self.priority,
            cpu_affinity: cpu_arg,
            overwrite: true,
            stall_timeout: 600,
            tune: true,
            host_dir: std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_default(),
            cancel: cancel.clone(),
            pause: pause.clone(),
            skip_verify: skip_verify.clone(),
            dry_run: false,
            script,
            components: script.then(|| self.selected.iter().cloned().collect()),
            runtimes: self.install_runtimes && self.adding.is_none(),
            memory_limit: self.limit_ram.then(|| (self.ram_limit_gb.max(1) as u64) << 30),
            uninstaller: true,
            desktop_shortcut: self.create_shortcut && self.adding.is_none(),
            start_menu: self.start_menu && self.adding.is_none(),
            only_archives: install::parse_archive_names(&self.only_archives),
            resume: self.resume,
            failed_tasks: failures.clone(),
        };
        self.desktop_asked = opts.desktop_shortcut;
        let done_ctx = ctx.clone();
        std::thread::spawn(move || {
            let r = install::install(&opts, &sink);
            let _ = rtx.send(r);
            done_ctx.request_repaint();
        });
        self.progress = Progress::default();
        if let Some(note) = cpu_note {
            self.progress.log.push(note);
        }
        self.outcome = None;
        self.failed_tasks.clear();
        self.shortcut_result = None;
        self.checked_cpu_mask = cpu_arg;
        self.affinity_warned = cpu_warned;
        self.next_affinity_check = Instant::now() + Duration::from_secs(1);
        self.running = Some(Running { events: erx, result: rrx, cancel, skip_verify, pause, failures, started: Instant::now() });
    }

    fn pump(&mut self) {
        let Some(run) = &self.running else { return };
        while let Ok(e) = run.events.try_recv() {
            let p = &mut self.progress;
            match e {
                Event::Phase { name } => {
                    p.phase = name;
                    p.phase_started = Some(Instant::now());
                    p.jobs.clear();
                    p.total = 0;
                    p.total_fixed = false;
                    p.total_out = 0;
                    p.samples.clear();
                    p.last_speed = None;
                    p.step = None;
                    p.steps.clear();
                    p.check = None;
                }
                Event::CheckStarted { files, bytes } => {
                    p.check = Some(CheckView { files_total: files, bytes_total: bytes, ..Default::default() });
                }
                Event::CheckFile { id, path, size } => {
                    let c = p.check.get_or_insert_with(Default::default);
                    c.active.insert(id, CheckFileView { path, size, done: 0 });
                }
                Event::CheckFileProgress { id, done } => {
                    if let Some(c) = &mut p.check
                        && let Some(f) = c.active.get_mut(&id)
                    {
                        let delta = done.saturating_sub(f.done);
                        f.done = done.max(f.done);
                        c.bytes_done = c.bytes_done.saturating_add(delta);
                    }
                }
                Event::CheckFileDone { id } => {
                    if let Some(c) = &mut p.check
                        && c.active.remove(&id).is_some()
                    {
                        c.files_done += 1;
                    }
                }
                Event::Total { compressed, output } => {
                    p.total = compressed;
                    p.total_out = output;
                    p.total_fixed = true;
                }
                Event::JobOutput { id, done } => {
                    if let Some(j) = p.jobs.get_mut(&id) {
                        j.out_done = done.max(j.out_done);
                    }
                }
                Event::Plan { compressed, .. } if !p.total_fixed => p.total += compressed,
                Event::Plan { .. } => {}
                Event::Step { index, total, label } => {
                    p.steps.push(StepView { index, label: label.clone(), started: Instant::now(), secs: None, failed: false });
                    p.step = Some((index, total, label));
                }
                Event::JobStarted { id, label, compressed, output, .. } => {
                    p.jobs.insert(
                        id,
                        JobView { label, total: compressed, done: 0, out_total: output, out_done: 0, started: Instant::now(), finished: None },
                    );
                }
                Event::JobProgress { id, done } => {
                    if let Some(j) = p.jobs.get_mut(&id) {
                        j.done = done.max(j.done);
                    }
                }
                Event::JobFinished { id, label, secs, error, .. } => {
                    if let Some(err) = &error {
                        for (i, line) in err.lines().enumerate() {
                            let text = if i == 0 { format!("{label}: FAILED: {line}") } else { format!("  {line}") };
                            p.log.push((Level::Error, text));
                        }
                    }
                    if let Some(j) = p.jobs.get_mut(&id) {
                        j.done = j.total;
                        j.out_done = j.out_total;
                        j.finished = Some((secs, error));
                    }
                }
                Event::Message { level, text } => {
                    if let Some((n, secs, failed)) = arc_unpack::events::step_done(&text)
                        && let Some(st) = p.steps.iter_mut().rev().find(|st| st.index == n)
                    {
                        st.secs = Some(secs);
                        st.failed = failed;
                    }
                    p.log.push((level, text));
                }
            }
        }
        if let Ok(r) = run.result.try_recv() {
            let secs = run.pause.active_secs_since(run.started);
            self.failed_tasks = std::mem::take(&mut *run.failures.lock().unwrap());
            match &r {
                Ok(report) => {
                    for problem in &report.summary.problems {
                        if !self.progress.log.iter().any(|(_, t)| t.contains(problem.as_str())) {
                            self.progress.log.push((Level::Error, format!("problem: {problem}")));
                        }
                    }
                }
                Err(e) => self.progress.log.push((Level::Error, format!("install failed: {e:#}"))),
            }
            self.outcome = Some(match r {
                Ok(report) => Outcome::Done { report, secs },
                Err(e) => Outcome::Failed(format!("{e:#}")),
            });
            self.running = None;
        }
    }

    /// Starts retrying one failed task (`Some(index)`) or every failed task (`None`) on a
    /// background thread, cleaning each task's partial files first inside `FailedTask::retry`.
    fn start_retry(&mut self, ctx: &egui::Context, which: Option<usize>) {
        if self.running.is_some() || self.retrying.is_some() {
            return;
        }
        let tasks: Vec<FailedTask> = match which {
            Some(i) if i < self.failed_tasks.len() => vec![self.failed_tasks.remove(i)],
            Some(_) => return,
            None => std::mem::take(&mut self.failed_tasks),
        };
        if tasks.is_empty() {
            return;
        }
        let total = tasks.len();
        let (etx, erx) = unbounded::<Event>();
        let (rtx, rrx) = unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let pause = Pause::new();
        let (cancel_thread, pause_thread) = (cancel.clone(), pause.clone());
        let repaint = ctx.clone();
        let sink: Sink = Arc::new(move |e| {
            let _ = etx.send(e);
            repaint.request_repaint();
        });
        let done_ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut report = RetryReport::default();
            let mut left = tasks.into_iter();
            while let Some(mut task) = left.next() {
                if cancel_thread.load(Ordering::Relaxed) {
                    task.error = "cancelled".into();
                    report.failed.push(task);
                    report.failed.extend(left);
                    break;
                }
                match task.retry_with_control(&sink, cancel_thread.clone(), pause_thread.clone()) {
                    Ok(s) if s.cancelled || !s.problems.is_empty() => {
                        task.error = if s.cancelled { "cancelled".into() } else { s.problems.join("; ") };
                        report.failed.push(task);
                    }
                    Ok(s) => {
                        report.succeeded.push(task.label.clone());
                        let dst = &mut report.summary;
                        dst.files_ok += s.files_ok;
                        dst.files_unverified += s.files_unverified;
                        dst.bytes += s.bytes;
                        dst.skipped += s.skipped;
                        dst.notes.extend(s.notes);
                        dst.completed_archives.extend(s.completed_archives);
                    }
                    Err(e) => {
                        task.error = format!("{e:#}");
                        report.failed.push(task);
                    }
                }
            }
            let _ = rtx.send(Ok(report));
            done_ctx.request_repaint();
        });
        self.progress.log.push((Level::Info, format!("retrying {} failed task(s)…", total)));
        self.retrying = Some(RetryState { events: erx, result: rrx, cancel, pause, started: Instant::now(), total });
    }

    fn pump_retry(&mut self) {
        let Some(rt) = &self.retrying else { return };
        let mut messages = Vec::new();
        while let Ok(e) = rt.events.try_recv() {
            match e {
                Event::Message { level, text } => messages.push((level, text)),
                Event::JobFinished { label, error: Some(err), .. } => {
                    messages.push((Level::Error, format!("{label}: FAILED: {}", err.lines().next().unwrap_or(""))));
                }
                _ => {}
            }
        }
        self.progress.log.extend(messages);
        if let Ok(result) = rt.result.try_recv() {
            let secs = rt.pause.active_elapsed_since(rt.started).as_secs_f64();
            let total = rt.total;
            self.retrying = None;
            match result {
                Ok(report) => {
                    let succeeded = report.succeeded.len();
                    self.failed_tasks.extend(report.failed);
                    if let Some(Outcome::Done { report: out, secs: outcome_secs }) = &mut self.outcome {
                        *outcome_secs += secs;
                        for label in &report.succeeded {
                            let prefix = format!("{label}:");
                            out.summary.problems.retain(|p| !p.starts_with(&prefix) && p != label);
                        }
                        out.summary.files_ok += report.summary.files_ok;
                        out.summary.files_unverified += report.summary.files_unverified;
                        out.summary.bytes += report.summary.bytes;
                        out.summary.skipped += report.summary.skipped;
                        out.summary.notes.extend(report.summary.notes);
                        out.summary.completed_archives.extend(report.summary.completed_archives);
                    }
                    let failed = self.failed_tasks.len();
                    let tail = if failed > 0 { format!(", {failed} still failed") } else { String::new() };
                    self.progress.log.push((Level::Info, format!("retried {total} failed task(s) in {:.0}s: {succeeded} succeeded{tail}", secs)));
                }
                Err(e) => self.progress.log.push((Level::Error, format!("retry failed: {e:#}"))),
            }
        }
    }

    fn sample_system(&mut self) {
        if self.last_sample.elapsed() >= Duration::from_millis(1000) {
            let (cpu, used, total) = arc_unpack::guard::system_usage();
            self.cpu = cpu;
            self.ram = (used, total);
            self.last_sample = Instant::now();
        }
    }

    fn take_dropped(&mut self, ctx: &egui::Context) {
        let mut dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        dropped.extend(elevated_drop::take());
        if self.running.is_none()
            && let Some(dir) = dropped.into_iter().find_map(repack_dir_of)
        {
            self.set_repack(&dir);
        }
    }

    /// Test hooks: --auto-install presses Install once it's possible; --screenshot saves the
    /// window at the right moments and closes it at the end.
    fn test_hooks(&mut self, ctx: &egui::Context) {
        let ready = self.check.as_ref().is_some_and(|c| c.missing.is_empty() && c.error.is_none()) && self.checking.is_none();
        if self.auto_install && ready && self.running.is_none() && self.outcome.is_none() {
            self.auto_install = false;
            self.start(ctx);
        }
        let Some(path) = self.screenshot.clone() else { return };
        let in_install = self.progress.phase == "Installing" && self.progress.step.as_ref().is_some_and(|s| s.0 >= 3);
        let (moment, last) = if self.outcome.is_some() {
            (Some("done"), true)
        } else if in_install && self.shots_taken == 0 && self.running.is_some() {
            (Some("installing"), false)
        } else if self.repack.trim().is_empty() && self.running.is_none() {
            (Some(""), true)
        } else if !self.auto_install && self.running.is_none() && self.outcome.is_none() && ready && self.analyzing.is_none() {
            (Some(""), true)
        } else {
            (None, false)
        };
        let Some(moment) = moment else {
            self.settled_frames = 0;
            ctx.request_repaint();
            return;
        };
        self.settled_frames += 1;
        if self.settled_frames == 20 {
            let file = if moment.is_empty() {
                path
            } else {
                let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                path.with_file_name(format!("{stem}-{moment}.png"))
            };
            self.shots_taken += 1;
            let c = ctx.clone();
            ctx.request_screenshot(move |img| {
                let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
                let _ = save_png(&file, img.size[0] as u32, img.size[1] as u32, &rgba);
                if last {
                    c.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                c.request_repaint();
            });
        }
        ctx.request_repaint();
    }
}

/// This PC's RAM in whole GB (at least 2).
fn physical_ram_gb() -> u32 {
    let (_, total) = arc_unpack::guard::memory();
    (((total as f64) / (1u64 << 30) as f64).round() as u32).max(2)
}

/// The limit offered when "Limit RAM" is ticked: half of this PC's RAM.
fn default_ram_limit_gb() -> u32 {
    (physical_ram_gb() / 2).max(2)
}

fn save_png(path: &Path, w: u32, h: u32, rgba: &[u8]) -> anyhow::Result<()> {
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(rgba)?;
    Ok(())
}

/// The arc-unpack mark (docs/logo.svg without its tile): a box whose top carries three bands,
/// white, green, white, that fold over its front edge, run down its side and leave it at one
/// height as streams, the box's front corner whole below them. Its pieces in units of its width
/// (it is 0.830 as tall); 1 = green.
const MARK: [(u8, &[(f32, f32)]); 11] = [
    (0, &[(0.0000, 0.6291), (0.3487, 0.8304), (0.3487, 0.4278), (0.0000, 0.2265)]),
    (0, &[(0.3632, 0.0000), (0.7119, 0.2013), (0.6150, 0.2572), (0.2663, 0.0559)]),
    (0, &[(0.7264, 0.2265), (0.6295, 0.2824), (0.6295, 0.4837), (0.7264, 0.4278)]),
    (0, &[(0.7264, 0.4278), (0.9625, 0.5641), (0.8656, 0.6200), (0.6295, 0.4837)]),
    (1, &[(0.2373, 0.0727), (0.5860, 0.2740), (0.4891, 0.3299), (0.1404, 0.1286)]),
    (1, &[(0.6005, 0.2992), (0.5036, 0.3551), (0.5036, 0.5564), (0.6005, 0.5005)]),
    (1, &[(0.6005, 0.5005), (1.0000, 0.7311), (0.9031, 0.7870), (0.5036, 0.5564)]),
    (0, &[(0.1114, 0.1454), (0.4600, 0.3467), (0.3632, 0.4026), (0.0145, 0.2013)]),
    (0, &[(0.4746, 0.3719), (0.3777, 0.4278), (0.3777, 0.6291), (0.4746, 0.5732)]),
    (0, &[(0.3777, 0.8304), (0.4746, 0.7745), (0.4746, 0.7185), (0.3777, 0.6626)]),
    (0, &[(0.4746, 0.5732), (0.7470, 0.7304), (0.6501, 0.7863), (0.3777, 0.6291)]),
];

/// Draws the mark with its top-left corner at `at`, `width` wide.
fn paint_mark(p: &egui::Painter, at: egui::Pos2, width: f32) {
    for (color, pts) in MARK {
        let points: Vec<egui::Pos2> = pts.iter().map(|&(x, y)| at + egui::vec2(x, y) * width).collect();
        p.add(egui::Shape::convex_polygon(points, if color == 1 { ACCENT } else { INK }, egui::Stroke::NONE));
    }
}

/// How far Bahnschrift's capitals are moved down, in ems, to sit in the middle of their row. egui
/// puts the baseline at the font's ascent (0.794 em) and the line gap (0.200 em) under the
/// descent, so in a 1.2 em row the capitals (0.710 em tall) are centred at 0.439 em instead of
/// 0.600 em: everything centred on its row would read high. Text placed by its top edge
/// subtracts `CAP_DROP * size` to stay where it is.
const CAP_DROP: f32 = 0.161;

/// The condensed face for the whole window: Bahnschrift SemiBold Condensed (Windows' own
/// DIN-style font, its width and weight axes set), falling back to Segoe UI Semibold.
fn cond() -> egui::FontFamily {
    egui::FontFamily::Name("cond".into())
}

/// A bar button, as the window's INSTALL and the website's: green with dark caps, or outlined in
/// ink; 44 high.
fn bar_button(ui: &mut egui::Ui, label: &str, green: bool, width: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width, 44.0), egui::Sense::click());
    let p = ui.painter();
    if green {
        p.rect_filled(rect, 3, if resp.hovered() { OK } else { ACCENT });
    } else {
        p.rect_stroke(rect, 3, egui::Stroke::new(2.0, if resp.hovered() { Color32::WHITE } else { INK }), egui::StrokeKind::Inside);
    }
    p.text(rect.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::new(21.0, cond()), if green { ON_GREEN } else { INK });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Text in the condensed face.
fn cd(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(egui::FontId::new(size, cond()))
}

/// The manifest's ink: warm off-white on near-black, a dimmer ink, hairlines.
const INK: Color32 = Color32::from_rgb(236, 233, 226);
const INK_DIM: Color32 = Color32::from_rgb(143, 140, 134);
const HAIR: Color32 = Color32::from_rgb(44, 44, 46);
/// Near-black text on the green.
const ON_GREEN: Color32 = Color32::from_rgb(5, 24, 12);

/// The drive a path is on ("C:"), for "SPACE ON C:".
fn drive_of(path: &str) -> String {
    Path::new(path).components().next().map(|p| p.as_os_str().to_string_lossy().into_owned()).unwrap_or_default()
}

/// Lays `text` out in one line, cut with "…" past `max_w`.
fn one_line(ui: &egui::Ui, text: RichText, max_w: f32) -> Arc<egui::Galley> {
    egui::WidgetText::from(text).into_galley(ui, Some(egui::TextWrapMode::Truncate), max_w, egui::FontSelection::Default)
}

/// A tick box: green with a dark check when on, an off-white outline when off.
fn paint_tick(p: &egui::Painter, r: egui::Rect, on: bool, enabled: bool, radio: bool, hovered: bool) {
    use egui::{Stroke, vec2};
    let dim = |c: Color32| if enabled { c } else { c.gamma_multiply(0.35) };
    let radius = if radio { r.width() / 2.0 } else { 3.0 };
    if on {
        p.rect_filled(r, radius, dim(ACCENT));
        if radio {
            p.circle_filled(r.center(), r.width() * 0.2, ON_GREEN);
        } else {
            let at = |x: f32, y: f32| r.min + vec2(x, y) * (r.width() / 21.0);
            p.line(vec![at(5.0, 11.0), at(9.0, 15.0), at(16.0, 6.5)], Stroke::new(2.4, ON_GREEN));
        }
    } else {
        let edge = if hovered && enabled { Color32::WHITE } else { INK };
        p.rect_stroke(r, radius, Stroke::new(1.6, dim(edge)), egui::StrokeKind::Inside);
    }
}

/// Before installing: whether INSTALL can be pressed, and what's wrong (said in the status row).
struct Readiness {
    can: bool,
    adding: bool,
    problem: Option<(Color32, String)>,
    /// A changed choice is being re-checked: the previous result stays, dimmed, so nothing moves.
    dim: bool,
}

/// The install in progress.
struct ProgressView {
    title: String,
    /// "STEP 312 OF 749" while the installer's steps run.
    sub: String,
    frac: f64,
    show_bar: bool,
    speed: Option<f64>,
    left: Option<f64>,
    elapsed: f64,
    cancelled: bool,
    paused: bool,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let pause_key = ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.command && (i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::P)));
        if !self.confirm_close && pause_key {
            if let Some(r) = &self.running
                && !r.cancel.load(Ordering::Relaxed)
            {
                r.pause.toggle();
            } else if let Some(rt) = &self.retrying
                && !rt.cancel.load(Ordering::Relaxed)
            {
                rt.pause.toggle();
            }
        }
        let retry_key = self.running.is_none()
            && self.retrying.is_none()
            && !self.failed_tasks.is_empty()
            && !self.confirm_close
            && !ctx.egui_wants_keyboard_input()
            && ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.command && i.key_pressed(egui::Key::R));
        if retry_key {
            self.start_retry(&ctx, None);
        }
        if self.running.is_some()
            && !self.affinity_warned
            && let Some(mask) = self.checked_cpu_mask
            && Instant::now() >= self.next_affinity_check
        {
            self.next_affinity_check = Instant::now() + Duration::from_secs(1);
            if arc_unpack::perf::process_cpu_mask() != mask {
                self.affinity_warned = true;
                self.progress.log.push((
                    Level::Warn,
                    "another program changed arc-unpack's CPU affinity (e.g. Process Lasso / ProcessGovernor): \
                     check/disable its CPU-affinity rule for arc-unpack if the CPU uses all cores"
                        .into(),
                ));
            }
        }
        self.pump();
        self.pump_retry();
        self.take_dropped(&ctx);
        self.analyze_if_needed(&ctx);
        self.poll_background(&ctx);
        self.sample_system();
        if self.running.is_some() || self.retrying.is_some() || self.analyzing.is_some() || self.checking.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let busy = self.running.is_some();
        let dragging = ctx.input(|i| !i.raw.hovered_files.is_empty());
        egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::ZERO).show(ui, |ui| {
            use egui::{Rect, pos2};
            let r = ui.max_rect();
            // Everything below is placed by position, so the frame (the window's ground) is told
            // to cover the whole window.
            ui.set_min_size(r.size());
            let (m, gap) = (31.0, 48.0);
            let colw = (r.width() - 2.0 * m - gap) / 2.0;
            let top = r.top() + 150.0;
            let bottom = r.bottom() - 25.0;
            let left = Rect::from_min_max(pos2(r.left() + m, top), pos2(r.left() + m + colw, bottom));
            let right = Rect::from_min_max(pos2(left.right() + gap, top), pos2(r.right() - m, bottom));

            // The masthead: the mark, the game (or the app), what it does.
            let painter = ui.painter().clone();
            paint_mark(&painter, pos2(r.left() + m, r.top() + 35.0), 91.0);
            let title = self.game_name().unwrap_or_else(|| "arc-unpack".into()).to_uppercase();
            let x = r.left() + m + 107.0;
            painter.galley(pos2(x, r.top() + 34.0 - CAP_DROP * 54.0), one_line(ui, cd(title, 54.0).color(INK), r.right() - m - x), INK);
            painter.galley(
                pos2(x, r.top() + 90.0 - CAP_DROP * 20.0),
                one_line(ui, cd("INSTALLS REPACKS FASTER, USING THE INSTALLER'S OWN STEPS.", 20.0).color(INK), r.right() - m - x),
                INK,
            );

            let ready = self.readiness();
            self.left_column(ui, left, &ready, busy, dragging);
            self.right_column(ui, right, &ready, busy, &ctx);
        });
        self.guard_close(&ctx);
        self.test_hooks(&ctx);
    }
}

impl App {
    /// Closing the window during an install asks first, since closing would end it halfway. STOP
    /// AND CLOSE stops it as STOP INSTALLING does and closes once it has stopped; KEEP INSTALLING,
    /// Esc or a click beside the question carries on.
    fn guard_close(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && self.running.is_some() && !self.close_when_stopped {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm_close = true;
        }
        if self.close_when_stopped && self.running.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if !self.confirm_close || self.running.is_none() {
            self.confirm_close = false;
            return;
        }
        let frame = egui::Frame::new().fill(SURFACE).stroke(egui::Stroke::new(1.0, BORDER_STRONG)).corner_radius(3).inner_margin(28);
        let modal = egui::Modal::new(egui::Id::unique("confirm-close")).frame(frame).backdrop_color(Color32::from_black_alpha(170)).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
            ui.label(cd("STOP INSTALLING AND CLOSE?", 30.0).color(INK));
            ui.add_space(10.0);
            ui.label(cd("THE INSTALL STOPS WHERE IT IS, AND THE GAME FOLDER IS LEFT UNFINISHED. INSTALL AGAIN TO COMPLETE IT.", 19.0).color(INK_DIM));
            ui.add_space(26.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let keep = bar_button(ui, "KEEP INSTALLING", true, 214.0).clicked();
                let stop = bar_button(ui, "STOP AND CLOSE", false, 214.0).clicked();
                (keep, stop)
            })
            .inner
        });
        let (keep, stop) = modal.inner;
        if stop {
            if let Some(r) = &self.running {
                r.cancel.store(true, Ordering::Relaxed);
            }
            self.close_when_stopped = true;
            self.confirm_close = false;
        } else if keep || modal.should_close() {
            self.confirm_close = false;
        }
    }

    /// Left: what's in the repack (the parts list), then, while installing, each decoder's
    /// progress, and once done, what the install did. Its foot is the status row.
    fn left_column(&mut self, ui: &mut egui::Ui, area: egui::Rect, ready: &Readiness, busy: bool, dragging: bool) {
        use egui::{Rect, Stroke, UiBuilder, pos2, vec2};
        let painter = ui.painter().clone();
        let status = Rect::from_min_max(pos2(area.left(), area.bottom() - 47.0), area.max);
        let body = Rect::from_min_max(area.min, pos2(area.right(), status.top() - 14.0));

        if dragging || self.repack.trim().is_empty() {
            ui.scope_builder(UiBuilder::new().max_rect(body), |ui| {
                if drop_zone(ui, dragging).clicked()
                    && let Some(dir) = rfd::FileDialog::new().pick_folder().and_then(repack_dir_of)
                {
                    self.set_repack(&dir);
                }
            });
            self.status_row(ui, status, ready, busy);
            return;
        }
        // The column's label, with the log behind a toggle on its right.
        let label = if busy {
            let v = self.progress_view();
            if v.paused && !v.cancelled { format!("{} · PAUSED", v.sub) } else { v.sub }
        } else if self.retrying.is_some() {
            "RETRYING FAILED TASKS…".into()
        } else if self.outcome.is_some() {
            match &self.outcome {
                Some(Outcome::Done { report, .. }) if report.summary.cancelled => "INSTALL STOPPED".into(),
                Some(Outcome::Done { report, .. }) if !report.summary.problems.is_empty() => "FINISHED WITH PROBLEMS".into(),
                Some(Outcome::Done { .. }) => "INSTALLED".into(),
                _ => "INSTALL FAILED".into(),
            }
        } else {
            "PARTS LIST".into()
        };
        painter.galley(pos2(area.left(), area.top() + 4.0 - CAP_DROP * 21.0), one_line(ui, cd(label, 21.0).color(INK), area.width() - 90.0), INK);
        if !self.progress.log.is_empty() {
            let at = Rect::from_min_max(pos2(area.right() - 200.0, area.top()), pos2(area.right(), area.top() + 30.0));
            let text = if self.show_log { "HIDE LOG".to_string() } else { format!("LOG ({})", self.progress.log.len()) };
            ui.scope_builder(UiBuilder::new().max_rect(at).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                let link = |ui: &mut egui::Ui, text: String| {
                    ui.add(egui::Label::new(cd(text, 16.0).color(INK_DIM)).sense(egui::Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
                };
                if link(ui, text) {
                    self.show_log = !self.show_log;
                }
                if self.show_log {
                    ui.add_space(20.0);
                    if link(ui, "COPY LOG".into()) {
                        ui.ctx().copy_text(self.log_text());
                    }
                }
            });
        }
        let table = Rect::from_min_max(pos2(area.left(), area.top() + 34.0), body.max);
        painter.hline(table.x_range(), table.top(), Stroke::new(1.0, HAIR));
        ui.scope_builder(UiBuilder::new().max_rect(table.with_min_y(table.top() + 1.0)), |ui| {
            // The log, and the steps while installing, keep to their newest line, as a console does
            // (scrolling up stops that until the end is back in view). Each view scrolls on its own
            // (egui only keeps to the end of a list that was at its end), so they open at the end
            // and the parts at the top.
            let (view, follow) = if self.show_log && !self.progress.log.is_empty() {
                ("log", true)
            } else if busy {
                ("steps", true)
            } else {
                ("list", false)
            };
            egui::ScrollArea::vertical().id_salt(view).auto_shrink([false, false]).stick_to_bottom(follow).show(ui, |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                if self.show_log && !self.progress.log.is_empty() {
                    self.log_rows(ui);
                } else if busy {
                    self.job_rows(ui);
                } else if self.outcome.is_some() {
                    self.result_rows(ui);
                } else {
                    self.part_rows(ui);
                }
            });
        });
        self.status_row(ui, status, ready, busy);
    }

    /// One row of a hairline table: `paint` draws into it; returns its response.
    fn row(ui: &mut egui::Ui, height: f32, sense: egui::Sense, paint: impl FnOnce(&egui::Painter, egui::Rect, bool)) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), height), sense);
        let p = ui.painter();
        if resp.hovered() && sense.senses_click() {
            p.rect_filled(rect, 0, Color32::from_white_alpha(6));
        }
        paint(p, rect, resp.hovered());
        p.hline(rect.x_range(), rect.bottom() - 0.5, egui::Stroke::new(1.0, HAIR));
        resp
    }

    /// The parts, numbered, with their tick boxes; a part that wasn't downloaded is greyed out
    /// and says so on hover; a pick-one group's parts get round boxes.
    fn part_rows(&mut self, ui: &mut egui::Ui) {
        use egui::{Rect, Stroke, pos2, vec2};
        let Some(Ok(a)) = self.analysis.clone() else {
            match &self.analysis {
                Some(Err(e)) => {
                    ui.add_space(10.0);
                    ui.label(cd(e.to_uppercase(), 18.0).color(BAD));
                }
                _ => {
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(18.0).color(INK_DIM));
                        ui.label(cd("READING SETUP.EXE…", 20.0).color(INK_DIM));
                    });
                }
            }
            return;
        };
        let adding = adding_parts(&a, &self.selected);
        let installed_parts = match &self.check {
            Some(Check { installed: Some(Ok(g)), .. }) if adding => g.parts.clone(),
            _ => BTreeSet::new(),
        };
        // A part inside a group (Watch Dogs' languages in "Speech packs (select at least one)") sits
        // under the group's row, indented, with its own name only.
        let depth = |name: &str| {
            let mut d = 0;
            let mut n = name;
            while let Some((parent, _)) = n.rsplit_once('\\')
                && a.choices.iter().any(|c| c.name == parent)
            {
                d += 1;
                n = parent;
            }
            d
        };
        let mut toggled: Option<(String, bool, bool)> = None;
        for (i, c) in a.choices.iter().enumerate() {
            let on = self.selected.contains(&c.name);
            let missing = a.not_downloaded.get(&c.name);
            let enabled = missing.is_none();
            let label = c.label.to_uppercase();
            let indent = 22.0 * depth(&c.name) as f32;
            let note = if adding && a.base.contains(&c.name) {
                "NOT REINSTALLED"
            } else if installed_parts.contains(&c.name) {
                "ALREADY INSTALLED"
            } else if missing.is_some() {
                "NOT DOWNLOADED"
            } else {
                ""
            };
            let number = one_line(ui, cd(format!("{:02}", i + 1), 22.0).color(INK), 40.0);
            let text = one_line(ui, cd(&label, 22.0).color(if enabled { INK } else { INK_DIM }), ui.available_width() - 90.0 - indent - if note.is_empty() { 0.0 } else { 120.0 });
            let note_g = one_line(ui, cd(note, 15.0).color(INK_DIM), 130.0);
            let resp = Self::row(ui, 35.0, if enabled { egui::Sense::click() } else { egui::Sense::hover() }, |p, r, hovered| {
                let y = r.center().y;
                p.galley(pos2(r.left(), y - number.size().y / 2.0), number.clone(), INK);
                p.vline(r.left() + 29.0, r.y_range(), Stroke::new(1.0, HAIR));
                p.vline(r.left() + 70.0, r.y_range(), Stroke::new(1.0, HAIR));
                paint_tick(p, Rect::from_center_size(pos2(r.left() + 49.5, y), vec2(21.0, 21.0)), on, enabled, c.exclusive, hovered);
                p.galley(pos2(r.left() + 80.0 + indent, y - text.size().y / 2.0), text.clone(), INK);
                if !note.is_empty() {
                    p.galley(pos2(r.right() - note_g.size().x - 6.0, y - note_g.size().y / 2.0), note_g.clone(), INK_DIM);
                }
            });
            let resp = match missing {
                Some(files) => {
                    let verb = if files.len() == 1 { "isn't" } else { "aren't" };
                    resp.on_hover_text(format!("Not downloaded: {} {verb} in the repack folder", files.join(", ")))
                }
                None if a.base.contains(&c.name) => resp.on_hover_text("Untick to add only the other parts to a game that's already installed"),
                None => resp,
            };
            if enabled && resp.clicked() && !(c.exclusive && on) {
                toggled = Some((c.name.clone(), !on, c.exclusive));
            }
        }
        if let Some((name, on, exclusive)) = toggled {
            if on {
                if exclusive {
                    // Only one of an exclusive group (e.g. a language) at a time.
                    let parent = |n: &str| n.rsplit_once('\\').map(|(p, _)| p.to_string()).unwrap_or_default();
                    let group = parent(&name);
                    for other in a.choices.iter().filter(|o| o.exclusive && o.name != name && parent(&o.name) == group) {
                        self.selected.remove(&other.name);
                    }
                }
                self.selected.insert(name);
            } else {
                self.selected.remove(&name);
            }
        }
    }

    /// While installing: the script's steps in order, each with how long it took (one still
    /// running with its time so far, its number in green; a failed one in red), then the decoders
    /// at work under them, each with its bar. Without steps (the archive check, or an install with
    /// no script): the finished decoders, then the running ones. The newest rows are at the foot,
    /// where the list keeps to.
    fn job_rows(&mut self, ui: &mut egui::Ui) {
        use egui::pos2;
        let pause = self.running.as_ref().map(|r| r.pause.clone()).unwrap_or_default();
        let p = &self.progress;
        let width = ui.available_width();
        if p.phase == "Checking files"
            && let Some(c) = &p.check
        {
            let summary = one_line(
                ui,
                cd(
                    format!(
                        "{} OF {} FILES CHECKED · {} OF {}",
                        c.files_done,
                        c.files_total,
                        human(c.bytes_done),
                        human(c.bytes_total)
                    )
                    .to_uppercase(),
                    18.0,
                )
                .color(INK_DIM),
                width,
            );
            Self::row(ui, 34.0, egui::Sense::hover(), |pt, r, _| {
                pt.galley(pos2(r.left(), r.center().y - summary.size().y / 2.0), summary.clone(), INK_DIM);
            });
            for f in c.active.values() {
                let pct = if f.size > 0 { (f.done as f64 / f.size as f64 * 100.0).floor() as u32 } else { 0 };
                let right_text = format!("{pct}% · {} / {}", human(f.done), human(f.size));
                let right = one_line(ui, cd(right_text.to_uppercase(), 18.0).color(INK_DIM), 190.0);
                let name = one_line(ui, cd(f.path.to_uppercase(), 21.0).color(INK), width - right.size().x - 16.0);
                let frac = f.done as f32 / f.size.max(1) as f32;
                let resp = Self::row(ui, 46.0, egui::Sense::hover(), |pt, r, _| {
                    pt.galley(pos2(r.left(), r.top() + 6.0 - CAP_DROP * 21.0), name.clone(), INK);
                    pt.galley(pos2(r.right() - right.size().x, r.top() + 8.0 - CAP_DROP * 18.0), right.clone(), INK_DIM);
                    let track = egui::Rect::from_min_max(pos2(r.left(), r.bottom() - 11.0), pos2(r.right(), r.bottom() - 7.0));
                    pt.rect_filled(track, 0, HAIR);
                    pt.rect_filled(track.with_max_x(track.left() + track.width() * frac.clamp(0.0, 1.0)), 0, ACCENT);
                });
                resp.on_hover_text(&f.path);
            }
            if c.active.is_empty() {
                let g = one_line(ui, cd("HASHING…", 19.0).color(INK_DIM), width);
                Self::row(ui, 35.0, egui::Sense::hover(), |pt, r, _| {
                    pt.galley(pos2(r.left(), r.center().y - g.size().y / 2.0), g.clone(), INK_DIM);
                });
            }
            return;
        }
        // A run of finished steps with the same label (Far Cry 4's hundreds of precomp.exe runs,
        // Watch Dogs' six fart.exe ones) is one row: its first number, "· N STEPS", their time.
        let mut i = 0;
        while i < p.steps.len() {
            let st = &p.steps[i];
            let done = |s: &StepView| s.secs.is_some() && !s.failed;
            let mut end = i + 1;
            if done(st) {
                while end < p.steps.len() && p.steps[end].label == st.label && done(&p.steps[end]) {
                    end += 1;
                }
            }
            let group = &p.steps[i..end];
            let running = st.secs.is_none();
            let (ink, number_ink) = if st.failed {
                (BAD, BAD)
            } else if running {
                (INK, ACCENT)
            } else {
                (INK_DIM, INK_DIM)
            };
            let time = match st.secs {
                _ if st.failed => "FAILED".to_string(),
                Some(_) => duration(group.iter().filter_map(|s| s.secs).sum()).to_uppercase(),
                None => clock(pause.active_elapsed_since(st.started).as_secs_f64()),
            };
            let text = if group.len() > 1 { format!("{} · {} STEPS", st.label, group.len()) } else { st.label.clone() };
            let number = one_line(ui, cd(format!("{:02}", st.index), 20.0).color(number_ink), 44.0);
            let time = one_line(ui, cd(time, 18.0).color(ink), 110.0);
            let label = one_line(ui, cd(text.to_uppercase(), 20.0).color(ink), width - 48.0 - time.size().x - 16.0);
            let resp = Self::row(ui, 35.0, egui::Sense::hover(), |pt, r, _| {
                let y = r.center().y;
                pt.galley(pos2(r.left(), y - number.size().y / 2.0), number.clone(), number_ink);
                pt.galley(pos2(r.left() + 48.0, y - label.size().y / 2.0), label.clone(), ink);
                pt.galley(pos2(r.right() - time.size().x, y - time.size().y / 2.0), time.clone(), ink);
            });
            if let [first, .., last] = group {
                resp.on_hover_text(format!("Steps {} to {}", first.index, last.index));
            }
            i = end;
        }
        let stepped = !p.steps.is_empty();
        // Finished decoders: listed when there are no steps to show; with steps, only a failure.
        for j in p.jobs.values() {
            let (text, color) = match &j.finished {
                Some((_, Some(err))) => (format!("{} FAILED: {}", j.label, err.lines().next().unwrap_or("")).to_uppercase(), BAD),
                Some((secs, None)) if !stepped => (format!("{} · DONE IN {}", j.label, duration(*secs)).to_uppercase(), INK_DIM),
                _ => continue,
            };
            let g = one_line(ui, cd(text, 19.0).color(color), width);
            Self::row(ui, 35.0, egui::Sense::hover(), |pt, r, _| {
                pt.galley(pos2(r.left(), r.center().y - g.size().y / 2.0), g.clone(), color);
            });
        }
        // The decoders at work, under the steps (indented as their labels).
        let inset = if stepped { 48.0 } else { 0.0 };
        for j in p.jobs.values().filter(|j| j.finished.is_none()) {
            let (d, t) = if j.out_total > 0 && j.out_done > 0 { (j.out_done, j.out_total) } else { (j.done, j.total) };
            let rate = d as f64 / pause.active_elapsed_since(j.started).as_secs_f64().max(0.1);
            let name = one_line(ui, cd(j.label.to_uppercase(), 21.0).color(INK), width - inset - 120.0);
            let speed = one_line(ui, cd(format!("{}/S", human(rate as u64)).to_uppercase(), 18.0).color(INK_DIM), 120.0);
            let frac = d as f32 / t.max(1) as f32;
            Self::row(ui, 46.0, egui::Sense::hover(), |pt, r, _| {
                pt.galley(pos2(r.left() + inset, r.top() + 6.0 - CAP_DROP * 21.0), name.clone(), INK);
                pt.galley(pos2(r.right() - speed.size().x, r.top() + 8.0 - CAP_DROP * 18.0), speed.clone(), INK_DIM);
                let track = egui::Rect::from_min_max(pos2(r.left() + inset, r.bottom() - 11.0), pos2(r.right(), r.bottom() - 7.0));
                pt.rect_filled(track, 0, HAIR);
                pt.rect_filled(track.with_max_x(track.left() + track.width() * frac.clamp(0.0, 1.0)), 0, ACCENT);
            });
        }
    }

    /// Once an install ended: what it did, as key-value rows.
    fn result_rows(&mut self, ui: &mut egui::Ui) {
        let Some(outcome) = &self.outcome else { return };
        let mut rows: Vec<(String, String, Color32)> = Vec::new();
        match outcome {
            Outcome::Done { report, secs } => {
                let s = &report.summary;
                if !s.cancelled {
                    rows.push(("FILES".into(), count(s.files_ok + s.files_unverified), INK));
                    rows.push(("SIZE".into(), human(s.bytes), INK));
                    rows.push(("TIME".into(), duration(*secs).to_uppercase(), INK));
                    rows.push(("AVERAGE".into(), format!("{}/S", human((s.bytes as f64 / secs.max(0.1)) as u64)).to_uppercase(), INK));
                }
                if report.files_md5 > 0 {
                    rows.push(("CHECKED".into(), format!("ALL {} FILES MATCH THE MD5 LIST", count(report.files_md5 as u64)), OK));
                }
                for p in &s.problems {
                    rows.push(("PROBLEM".into(), p.clone(), BAD));
                }
                for n in s.notes.iter().filter(|n| n.contains(install::BACKUP_DIR)) {
                    rows.push(("NOTE".into(), n.clone(), INK_DIM));
                }
                for line in &report.runtimes {
                    rows.push(("RUNTIMES".into(), line.clone(), OK));
                }
                let in_menu = |p: &PathBuf| p.to_string_lossy().to_lowercase().contains("\\start menu\\");
                let places: Vec<&str> = [
                    report.shortcuts_made.iter().any(|p| !in_menu(p)).then_some("ON THE DESKTOP"),
                    report.shortcuts_made.iter().any(in_menu).then_some("IN THE START MENU"),
                ]
                .into_iter()
                .flatten()
                .collect();
                if !places.is_empty() {
                    rows.push(("SHORTCUT".into(), places.join(" AND "), INK));
                }
                match &self.shortcut_result {
                    Some(Ok(t)) => rows.push(("SHORTCUT".into(), t.clone(), OK)),
                    Some(Err(e)) => rows.push(("SHORTCUT".into(), format!("Couldn't create it: {e}"), BAD)),
                    None => {}
                }
                if report.uninstaller.is_some() {
                    rows.push(("UNINSTALL".into(), "SETTINGS → APPS, OR UNINSTALL.EXE IN THE GAME FOLDER".into(), INK_DIM));
                }
            }
            Outcome::Failed(e) => rows.push(("ERROR".into(), e.clone(), BAD)),
        }
        for (key, value, color) in rows {
            Self::kv_row(ui, &key, egui::WidgetText::from(cd(value, 19.0).color(color)), 35.0);
        }
        if !self.failed_tasks.is_empty() {
            ui.add_space(8.0);
            let retrying = self.retrying.is_some();
            let tasks: Vec<(String, String)> = self.failed_tasks.iter().map(|t| (t.label.clone(), t.error.clone())).collect();
            let mut clicked = None;
            for (i, (label, error)) in tasks.into_iter().enumerate() {
                let left = one_line(ui, cd(format!("{}: {}", label, error), 17.0).color(if retrying { INK_DIM } else { BAD }), ui.available_width() - 72.0);
                let action = if retrying { "WAIT" } else { "RETRY" };
                let right = one_line(ui, cd(action, 16.0).color(if retrying { INK_DIM } else { ACCENT }), 64.0);
                let resp = Self::row(ui, 35.0, if retrying { egui::Sense::hover() } else { egui::Sense::click() }, |p, r, _| {
                    let y = r.center().y;
                    p.galley(egui::pos2(r.left(), y - left.size().y / 2.0), left.clone(), BAD);
                    p.galley(egui::pos2(r.right() - right.size().x, y - right.size().y / 2.0), right.clone(), ACCENT);
                });
                let resp = if retrying { resp } else { resp.on_hover_text("Remove this task's partial files and retry it").on_hover_cursor(egui::CursorIcon::PointingHand) };
                if resp.clicked() && !retrying {
                    clicked = Some(i);
                }
            }
            if let Some(i) = clicked {
                let ctx = ui.ctx().clone();
                self.start_retry(&ctx, Some(i));
            }
        }
    }

    /// The log as the terminal prints it (warning: and error: say what the colours do), for COPY LOG.
    fn log_text(&self) -> String {
        let lines: Vec<String> = self
            .progress
            .log
            .iter()
            .map(|(level, text)| match level {
                Level::Info => text.clone(),
                Level::Warn => format!("warning: {text}"),
                Level::Error => format!("error: {text}"),
            })
            .collect();
        lines.join("\n")
    }

    /// The log as hairline rows, one line each in the window's caps (cut with "…", the whole line
    /// on hover): the steps in ink, their details dimmer and indented, warnings and errors in their
    /// colours, and the game's and the repack's folders shortened to their names.
    fn log_rows(&mut self, ui: &mut egui::Ui) {
        let folders: Vec<(String, String)> = [self.target.trim(), self.repack.trim()]
            .into_iter()
            .map(|d| d.trim_end_matches(['\\', '/']))
            .filter_map(|d| Some((d.to_string(), Path::new(d).file_name()?.to_string_lossy().into_owned())))
            .collect();
        for (level, text) in &self.progress.log {
            let detail = text.starts_with(char::is_whitespace);
            let (color, prefix) = match level {
                Level::Info => (if detail { INK_DIM } else { INK }, ""),
                Level::Warn => (WARN, "WARNING: "),
                Level::Error => (BAD, "ERROR: "),
            };
            let mut line = text.trim().to_string();
            for (dir, name) in &folders {
                line = line.replace(dir.as_str(), name);
            }
            let indent = if detail { 18.0 } else { 0.0 };
            let g = one_line(ui, cd(format!("{prefix}{line}").to_uppercase(), 17.0).color(color), ui.available_width() - indent);
            Self::row(ui, 28.0, egui::Sense::hover(), |p, r, _| {
                p.galley(egui::pos2(r.left() + indent, r.center().y - g.size().y / 2.0), g.clone(), color);
            })
            .on_hover_text(text.trim());
        }
    }

    /// A key-value row: the key in a 98 px column, a hairline, the value (cut with "…").
    fn kv_row(ui: &mut egui::Ui, key: &str, value: egui::WidgetText, height: f32) -> egui::Response {
        use egui::{Stroke, pos2};
        let key_g = one_line(ui, cd(format!("{key}:"), 21.0).color(INK), 96.0);
        let value_g = value.into_galley(ui, Some(egui::TextWrapMode::Truncate), ui.available_width() - 110.0, egui::FontSelection::Default);
        Self::row(ui, height, egui::Sense::hover(), |p, r, _| {
            let y = r.center().y;
            p.galley(pos2(r.left(), y - key_g.size().y / 2.0), key_g.clone(), INK);
            p.vline(r.left() + 98.0, r.y_range(), Stroke::new(1.0, HAIR));
            p.galley(pos2(r.left() + 108.0, y - value_g.size().y / 2.0), value_g.clone(), INK);
        })
    }

    /// The left column's foot: a square in the state's colour and what it says.
    fn status_row(&mut self, ui: &mut egui::Ui, area: egui::Rect, ready: &Readiness, busy: bool) {
        use egui::{Rect, pos2, vec2};
        let (color, text) = if busy {
            let paused = self.running.as_ref().is_some_and(|r| r.pause.is_paused() && !r.cancel.load(Ordering::Relaxed));
            if paused {
                (WARN, format!("PAUSED · CPU {:.0}% · RAM {} OF {}", self.cpu * 100.0, human(self.ram.0), human(self.ram.1)))
            } else {
                (INK_DIM, format!("CPU {:.0}% · RAM {} OF {}", self.cpu * 100.0, human(self.ram.0), human(self.ram.1)))
            }
        } else if let Some(rt) = &self.retrying {
            (ACCENT, format!("RETRYING {} FAILED TASK(S) · {}", rt.total, clock(rt.pause.active_elapsed_since(rt.started).as_secs_f64())))
        } else if let Some(o) = &self.outcome {
            match o {
                Outcome::Done { report, secs } if report.summary.problems.is_empty() && !report.summary.cancelled => {
                    (OK, format!("INSTALLED IN {}", duration(*secs)).to_uppercase())
                }
                Outcome::Done { report, .. } if report.summary.cancelled => (WARN, "THE INSTALL WAS STOPPED".into()),
                Outcome::Done { report, .. } => (BAD, format!("FINISHED WITH {} PROBLEM{}", report.summary.problems.len(), if report.summary.problems.len() == 1 { "" } else { "S" })),
                Outcome::Failed(_) => (BAD, "THE INSTALL FAILED".into()),
            }
        } else if self.repack.trim().is_empty() {
            (INK_DIM, "CHOOSE A REPACK FOLDER".into())
        } else if let Some((c, t)) = &ready.problem {
            (if ready.dim { INK_DIM } else { *c }, t.clone())
        } else if let Some(Ok(a)) = &self.analysis
            && let Some(note) = &a.note
        {
            (WARN, note.clone())
        } else if self.check.is_some() {
            (if ready.dim { INK_DIM } else { ACCENT }, "ALL NEEDED FILES ARE HERE".into())
        } else if self.analysis.is_some() {
            (INK_DIM, "CHECKING WHAT'S NEEDED…".into())
        } else {
            (INK_DIM, "READING THE REPACK…".into())
        };
        let painter = ui.painter();
        let sq = Rect::from_min_size(pos2(area.left(), area.center().y - 12.5), vec2(25.0, 25.0));
        painter.rect_filled(sq, 0, color);
        let ink = if color == BAD || color == WARN { color } else { INK };
        let size = if text.len() > 44 { 16.0 } else { 22.0 };
        let galley = egui::WidgetText::from(cd(text, size).color(ink)).into_galley(ui, Some(egui::TextWrapMode::Wrap), area.width() - 40.0, egui::FontSelection::Default);
        painter.galley(pos2(sq.right() + 12.0, area.center().y - galley.size().y / 2.0), galley, ink);
    }

    /// Right: where from, where to, the weight and the space, the options, and INSTALL (which
    /// fills up as the progress while installing).
    fn right_column(&mut self, ui: &mut egui::Ui, area: egui::Rect, ready: &Readiness, busy: bool, ctx: &egui::Context) {
        use egui::{Rect, Stroke, UiBuilder, pos2, vec2};
        let painter = ui.painter().clone();
        let table = Rect::from_min_max(pos2(area.left(), area.top() - 2.0), pos2(area.right(), area.top() - 2.0 + 5.0 * 35.0));
        let check = self.check.clone();
        let target = self.target.trim().to_string();
        ui.scope_builder(UiBuilder::new().max_rect(table), |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            self.path_row(ui, Field::Repack, "FROM", busy);
            self.path_row(ui, Field::Target, "TO", busy);
            let dash = || cd("—", 21.0).color(INK_DIM);
            let need = check.as_ref().map(|c| cd(human(c.need), 21.0).color(INK)).unwrap_or_else(dash);
            Self::kv_row(ui, "WEIGHT", need.into(), 35.0);
            let free = if target.is_empty() { None } else { self.free_space() };
            let short = matches!((&check, free), (Some(c), Some(f)) if c.need + (1 << 30) > f);
            let free_t = free.map(|f| cd(human(f), 21.0).color(if short { BAD } else { INK })).unwrap_or_else(dash);
            let drive = if target.is_empty() { "SPACE".to_string() } else { format!("SPACE ON {}", drive_of(&target).trim_end_matches(':')) };
            Self::kv_row(ui, &drive, free_t.into(), 35.0);
            // While installing, the install's own count (it can differ from the dry run's), as the
            // left column's STEP n OF N says.
            let live = if busy { self.progress.step.as_ref().map(|(_, n, _)| *n) } else { None };
            let steps_t = live
                .or(check.as_ref().map(|c| c.steps).filter(|n| *n > 0))
                .map(|n| cd(n.to_string(), 21.0).color(INK))
                .unwrap_or_else(dash);
            Self::kv_row(ui, "STEPS", steps_t.into(), 35.0);
        });

        // The middle: the options before installing; the progress while it runs.
        let mid = Rect::from_min_max(pos2(area.left(), table.bottom() + 4.0), pos2(area.right(), area.bottom() - 47.0 - 12.0));
        let button = Rect::from_min_max(pos2(area.left(), area.bottom() - 47.0), area.max);
        if busy {
            let v = self.progress_view();
            ui.scope_builder(UiBuilder::new().max_rect(mid), |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                ui.add_space(16.0);
                Self::kv_row(ui, "ELAPSED", cd(clock(v.elapsed), 21.0).color(INK).into(), 35.0);
                let left = v.left.map(|s| format!("ABOUT {}", clock(s))).unwrap_or_else(|| "—".into());
                Self::kv_row(ui, "LEFT", cd(left, 21.0).color(INK).into(), 35.0);
                let speed = v.speed.map(|b| format!("{}/S", human(b as u64)).to_uppercase()).unwrap_or_else(|| "—".into());
                Self::kv_row(ui, "SPEED", cd(speed, 21.0).color(INK).into(), 35.0);
                // What runs now: a long tool step (no bytes flowing) reads as work, not as a hang.
                if let Some((_, _, label)) = &self.progress.step {
                    Self::kv_row(ui, "NOW", cd(label.to_uppercase(), 21.0).color(INK).into(), 35.0);
                } else if self.progress.phase == "Checking files"
                    && let Some(c) = &self.progress.check
                    && let Some(f) = c.active.values().next()
                {
                    let extra = c.active.len().saturating_sub(1);
                    let now = if extra > 0 { format!("{} (+{extra} MORE)", f.path) } else { f.path.clone() };
                    Self::kv_row(ui, "NOW", cd(now.to_uppercase(), 21.0).color(INK).into(), 35.0);
                }
                // Skip the archive check while it runs.
                if let Some(r) = &self.running
                    && self.progress.phase == "Verifying archives"
                    && !r.skip_verify.load(Ordering::Relaxed)
                {
                    ui.add_space(10.0);
                    if ui.add(egui::Label::new(cd("SKIP ARCHIVE CHECK →", 18.0).color(ACCENT)).sense(egui::Sense::click())).clicked() {
                        r.skip_verify.store(true, Ordering::Relaxed);
                    }
                }
            });
            // INSTALL fills up: the phase and percentage on it, dark on the green, light on the rest.
            painter.rect_filled(button, 3, Color32::from_rgb(22, 38, 28));
            let frac = if v.show_bar { v.frac as f32 } else { 0.0 };
            let filled = Rect::from_min_max(button.min, pos2(button.left() + button.width() * frac, button.bottom()));
            painter.with_clip_rect(filled).rect_filled(button, 3, ACCENT);
            let label = if v.cancelled || !v.show_bar { v.title.to_uppercase() } else { format!("{} {}%", v.title.to_uppercase(), (v.frac * 100.0).floor()) };
            let font = egui::FontId::new(30.0, cond());
            painter.with_clip_rect(filled).text(button.center(), egui::Align2::CENTER_CENTER, &label, font.clone(), ON_GREEN);
            painter.with_clip_rect(Rect::from_min_max(pos2(filled.right(), button.top()), button.max)).text(button.center(), egui::Align2::CENTER_CENTER, &label, font, INK);
            if let Some(r) = &self.running
                && !v.cancelled
            {
                let at = Rect::from_min_max(pos2(area.left(), button.top() - 30.0), pos2(area.right(), button.top() - 4.0));
                ui.scope_builder(UiBuilder::new().max_rect(at).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                    if ui.add(egui::Label::new(cd("STOP INSTALLING", 17.0).color(INK_DIM)).sense(egui::Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        r.cancel.store(true, Ordering::Relaxed);
                    }
                    ui.add_space(22.0);
                    let (label, color) = if v.paused { ("RESUME (SPACE)", WARN) } else { ("PAUSE (SPACE)", ACCENT) };
                    if ui
                        .add(egui::Label::new(cd(label, 17.0).color(color)).sense(egui::Sense::click()))
                        .on_hover_text("Press P or Space to pause or resume")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        r.pause.toggle();
                    }
                });
            }
            return;
        }
        if !self.failed_tasks.is_empty() && self.retrying.is_none() {
            let at = Rect::from_min_max(pos2(area.left(), button.top() - 30.0), pos2(area.right(), button.top() - 4.0));
            ui.scope_builder(UiBuilder::new().max_rect(at).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                let label = format!("RETRY ALL FAILED ({}) (R)", self.failed_tasks.len());
                if ui
                    .add(egui::Label::new(cd(label, 17.0).color(ACCENT)).sense(egui::Sense::click()))
                    .on_hover_text("Clean up and retry every failed extraction task")
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    self.start_retry(ctx, None);
                }
            });
        }
        if self.installed() {
            // Done: open the game, or make the desktop shortcut that wasn't asked for.
            let offer = match &self.outcome {
                Some(Outcome::Done { report, .. }) if !self.desktop_asked && !report.shortcuts.is_empty() && self.shortcut_result.is_none() => Some(report.shortcuts.clone()),
                _ => None,
            };
            if let Some(shortcuts) = offer {
                let at = Rect::from_min_max(pos2(area.left(), button.top() - 30.0), pos2(area.right(), button.top() - 4.0));
                ui.scope_builder(UiBuilder::new().max_rect(at).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                    let label = if shortcuts.len() == 1 { "CREATE A DESKTOP SHORTCUT" } else { "CREATE DESKTOP SHORTCUTS" };
                    if ui.add(egui::Label::new(cd(label, 17.0).color(ACCENT)).sense(egui::Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        self.shortcut_result = Some(make_shortcuts(&shortcuts, Path::new(self.target.trim())));
                    }
                });
            }
            let resp = ui.allocate_rect(button, egui::Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            painter.rect_stroke(button, 3, Stroke::new(if resp.hovered() { 2.0 } else { 1.5 }, INK), egui::StrokeKind::Inside);
            painter.text(button.center(), egui::Align2::CENTER_CENTER, "OPEN GAME FOLDER", egui::FontId::new(26.0, cond()), INK);
            if resp.clicked() {
                // (By its full path: a bare name is looked for next to this program first.)
                let _ = std::process::Command::new(arc_unpack::sysdirs::explorer()).arg(self.target.trim()).spawn();
            }
            return;
        }
        if matches!(&self.analysis, Some(Ok(_))) && self.analyzing.is_none() {
            ui.scope_builder(UiBuilder::new().max_rect(mid), |ui| {
                egui::ScrollArea::vertical().id_salt("options").auto_shrink([false, false]).show(ui, |ui| self.options(ui));
            });
        }
        // INSTALL.
        let resp = ui.allocate_rect(button, if ready.can { egui::Sense::click() } else { egui::Sense::hover() });
        let resp = if ready.can { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp };
        let fill = match (ready.can, resp.hovered()) {
            (true, true) => Color32::from_rgb(74, 222, 128),
            (true, false) => ACCENT,
            _ => Color32::from_rgb(30, 30, 32),
        };
        painter.rect_filled(button, 3, fill);
        let ink = if ready.can { ON_GREEN } else { INK_DIM };
        let label = if ready.adding { "ADD TO INSTALLED GAME" } else { "INSTALL" };
        painter.text(button.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::new(30.0, cond()), ink);
        // The arrow, drawn: a shaft and a head.
        let (ax, ay) = (button.right() - 34.0, button.center().y);
        let s = Stroke::new(3.0, ink);
        painter.line_segment([pos2(ax - 16.0, ay), pos2(ax + 8.0, ay)], s);
        painter.line(vec![pos2(ax - 1.0, ay - 9.0), pos2(ax + 8.0, ay), pos2(ax - 1.0, ay + 9.0)], s);
        if resp.clicked() {
            self.start(ctx);
        }
    }

    /// FROM or TO: the path (clicking it turns it into a text box, for typing or pasting a
    /// path) and CHANGE, which opens the folder picker.
    fn path_row(&mut self, ui: &mut egui::Ui, field: Field, key: &str, busy: bool) {
        use egui::{Rect, Stroke, UiBuilder, pos2, vec2};
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 35.0), egui::Sense::hover());
        let p = ui.painter().clone();
        p.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, HAIR));
        let key_g = one_line(ui, cd(format!("{key}:"), 21.0).color(INK), 96.0);
        p.galley(pos2(rect.left(), rect.center().y - key_g.size().y / 2.0), key_g, INK);
        p.vline(rect.left() + 98.0, rect.y_range(), Stroke::new(1.0, HAIR));
        let have = !self.repack.trim().is_empty();
        let change = !busy && (field == Field::Repack || have);
        let change_w = if change { 64.0 } else { 0.0 };
        let cell = Rect::from_min_max(pos2(rect.left() + 108.0, rect.top()), pos2(rect.right() - change_w, rect.bottom()));
        let id = ui.make_persistent_id(("path", field as u8));
        ui.scope_builder(UiBuilder::new().max_rect(cell).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
            if self.editing == Some(field) && !busy {
                let (changed, done) = {
                    let value = match field {
                        Field::Repack => &mut self.repack,
                        Field::Target => &mut self.target,
                    };
                    let hint = if field == Field::Repack { "the repack folder" } else { "where the game goes" };
                    let edit = ui.add(egui::TextEdit::singleline(value).id(id).hint_text(hint).desired_width(ui.available_width() - 4.0).margin(vec2(6.0, 3.0)));
                    // Explorer's Copy as path (Ctrl+Shift+C) puts the path in double quotes, a
                    // character no Windows file name can have, so a pasted one would never be found.
                    if edit.changed() && value.contains('"') {
                        value.retain(|c| c != '"');
                    }
                    (edit.changed(), edit.lost_focus())
                };
                if changed {
                    match field {
                        Field::Repack => {
                            self.edited = Instant::now();
                            if self.target_auto {
                                self.target = default_target(Path::new(self.repack.trim()));
                            }
                        }
                        Field::Target => self.target_auto = false,
                    }
                }
                if done {
                    self.editing = None;
                }
                return;
            }
            let full = match field {
                Field::Repack => self.repack.trim().to_string(),
                Field::Target => self.target.trim().to_string(),
            };
            let shown = if full.is_empty() { cd("—", 21.0).color(INK_DIM) } else { cd(full.clone(), 21.0).color(INK) };
            let resp = ui.add(egui::Label::new(shown).truncate().sense(egui::Sense::click()));
            if !busy {
                let tip = if full.is_empty() { "Click to type or paste a path".to_string() } else { format!("{full}\nClick to type or paste another path") };
                let resp = resp.on_hover_cursor(egui::CursorIcon::Text).on_hover_text(tip);
                if resp.clicked() {
                    self.editing = Some(field);
                    ui.memory_mut(|m| m.request_focus(id));
                }
            }
        });
        if change {
            let at = Rect::from_min_max(pos2(rect.right() - change_w, rect.top()), rect.max);
            ui.scope_builder(UiBuilder::new().max_rect(at).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
                let resp = ui.add(egui::Label::new(cd("CHANGE", 16.0).color(ACCENT)).sense(egui::Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    match field {
                        Field::Repack => {
                            if let Some(dir) = rfd::FileDialog::new().pick_folder().and_then(repack_dir_of) {
                                self.set_repack(&dir);
                            }
                        }
                        Field::Target => {
                            if let Some(d) = rfd::FileDialog::new().pick_folder() {
                                self.target = d.display().to_string();
                                self.target_auto = false;
                            }
                        }
                    }
                }
            });
        }
    }

    /// OPTIONS, as the repack's own installer offers them.
    fn options(&mut self, ui: &mut egui::Ui) {
        use egui::{Rect, Stroke, UiBuilder, pos2, vec2};
        let Some(Ok(a)) = self.analysis.clone() else { return };
        let adding = adding_parts(&a, &self.selected);
        let (shortcuts, menu_entries) = match &a.inno {
            Some(inno) if !adding => {
                let app = Path::new(self.target.trim());
                (ss::desktop_shortcuts(inno, &self.selected, app).len(), ss::start_menu_shortcuts(inno, &self.selected, app).len())
            }
            _ => (0, 0),
        };
        // Runtimes are only offered when this PC lacks something the game needs (most PCs have them all).
        let runtimes = if adding { Vec::new() } else { arc_unpack::runtimes::missing(&a.runtimes) };
        let has_list = a.scan.md5_file.is_some();
        ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
        ui.add_space(14.0);
        let (head, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), egui::Sense::hover());
        let g = one_line(ui, cd("OPTIONS", 21.0).color(INK), head.width());
        ui.painter().galley(pos2(head.left(), head.top() + 2.0 - CAP_DROP * 21.0), g, INK);
        ui.painter().hline(head.x_range(), head.bottom(), Stroke::new(1.0, HAIR));
        ui.add_space(4.0);
        let row = |ui: &mut egui::Ui, value: &mut bool, label: &str, enabled: bool, tip: &str| {
            let g = one_line(ui, cd(label.to_uppercase(), 20.0).color(if enabled { INK } else { INK_DIM }), ui.available_width() - 34.0);
            let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), if enabled { egui::Sense::click() } else { egui::Sense::hover() });
            let p = ui.painter();
            paint_tick(p, Rect::from_center_size(pos2(rect.left() + 10.5, rect.center().y), vec2(21.0, 21.0)), *value, enabled, false, resp.hovered());
            p.galley(pos2(rect.left() + 32.0, rect.center().y - g.size().y / 2.0), g, INK);
            let resp = if tip.is_empty() { resp } else { resp.on_hover_text(tip) };
            if enabled && resp.clicked() {
                *value = !*value;
            }
        };
        if shortcuts > 0 {
            row(ui, &mut self.create_shortcut, if shortcuts == 1 { "Create a desktop shortcut" } else { "Create desktop shortcuts" }, true, "");
        }
        if menu_entries > 0 {
            row(ui, &mut self.start_menu, if menu_entries == 1 { "Create a Start menu entry" } else { "Create Start menu entries" }, true, "");
        }
        if !runtimes.is_empty() {
            let names = arc_unpack::runtimes::labels(&runtimes);
            row(
                ui,
                &mut self.install_runtimes,
                &format!("Install missing runtimes: {names}"),
                true,
                "This PC doesn't have them, and the game may not start without them. They're downloaded from Microsoft \
                 (DirectX's installer comes with the repack), checked for Microsoft's signature, and installed silently \
                 after the game. FitGirl's installer offers the same.",
            );
        }
        let hint = "Tells the decoders to stay within this much RAM and runs one memory-hungry decoder at a time. Slower. A game packed with very large settings can still need more.";
        ui.horizontal(|ui| {
            let w = 150.0;
            ui.allocate_ui(vec2(w, 32.0), |ui| {
                ui.set_width(w);
                row(ui, &mut self.limit_ram, "Limit RAM to", true, hint);
            });
            // The limit itself, in the manifest's type: drag or type it. As tall as the row (a 24 pt
            // line and 4 pt above and below), so it centres on the row as the label does.
            ui.style_mut().override_font_id = Some(egui::FontId::new(20.0, cond()));
            ui.spacing_mut().button_padding.y = 4.0;
            let w = &mut ui.visuals_mut().widgets;
            w.inactive.weak_bg_fill = Color32::TRANSPARENT;
            w.inactive.bg_stroke = egui::Stroke::new(1.0, HAIR);
            w.inactive.fg_stroke = egui::Stroke::new(1.0, INK);
            ui.add_enabled(self.limit_ram, egui::DragValue::new(&mut self.ram_limit_gb).range(2..=physical_ram_gb()).speed(0.1).suffix(" GB")).on_hover_text(hint);
        });
        let skip_tip = if has_list {
            "Don't check the downloaded .bin files before installing. Faster; installed files are still checked as they're written."
        } else {
            "This repack has no MD5 list for its .bin files."
        };
        row(ui, &mut self.skip_check, "Skip archive check", has_list, skip_tip);
        row(
            ui,
            &mut self.skip_file_check,
            "Skip checking files",
            true,
            "Don't check the installed files against the repack's MD5 list after installing (the 'Checking files' phase). \
             Faster on a huge game; missing or mismatched files won't be reported at the end.",
        );
        row(
            ui,
            &mut self.resume,
            "Resume completed archives",
            true,
            "Skip .bin archives the destination's .arc-unpack-state.json lists as completed and MD5-validated by an earlier run into this folder.",
        );
        let drag_style = |ui: &mut egui::Ui| {
            ui.style_mut().override_font_id = Some(egui::FontId::new(19.0, cond()));
            ui.spacing_mut().button_padding.y = 4.0;
            let w = &mut ui.visuals_mut().widgets;
            w.inactive.weak_bg_fill = Color32::TRANSPARENT;
            w.inactive.bg_stroke = egui::Stroke::new(1.0, HAIR);
            w.inactive.fg_stroke = egui::Stroke::new(1.0, INK);
        };
        ui.horizontal(|ui| {
            let w = 150.0;
            ui.allocate_ui(vec2(w, 32.0), |ui| {
                ui.set_width(w);
                let g = one_line(ui, cd("WORKERS / ARCHIVES", 18.0).color(INK), w);
                let (rect, _) = ui.allocate_exact_size(vec2(w, 32.0), egui::Sense::hover());
                ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, INK);
            });
            drag_style(ui);
            let w_tip = "Blocks decoded at the same time. Lower uses less CPU and RAM.";
            let a_tip = "Archives unpacked or checked at the same time. 0 leaves only the RAM-heavy slot and free-memory limits.";
            ui.add(egui::DragValue::new(&mut self.jobs).range(1..=64).speed(0.1)).on_hover_text(w_tip);
            ui.label(cd("/", 20.0).color(INK_DIM));
            ui.add(egui::DragValue::new(&mut self.max_archives).range(0..=64).speed(0.1)).on_hover_text(a_tip);
            ui.label(cd("0 = AUTO", 15.0).color(INK_DIM)).on_hover_text(a_tip);
        });
        // CPUs: quick presets (25/50/75/90/100%) plus individual logical CPUs toggled by click.
        let avail_mask = self.available_cpu_mask;
        let avail_count = avail_mask.count_ones().max(1) as usize;
        let preset = |pct: usize| -> u64 {
            let n = arc_unpack::perf::cpu_count_for_percent(avail_count, pct);
            arc_unpack::perf::cpu_mask_for_count(avail_mask, n)
        };
        ui.horizontal(|ui| {
            let w = 150.0;
            ui.allocate_ui(vec2(w, 32.0), |ui| {
                ui.set_width(w);
                let g = one_line(ui, cd("CPUs", 18.0).color(INK), w);
                let (rect, _) = ui.allocate_exact_size(vec2(w, 32.0), egui::Sense::hover());
                ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, INK);
            });
            ui.spacing_mut().item_spacing.x = 4.0;
            for (pct, label) in [(25, "25%"), (50, "50%"), (75, "75%"), (90, "90%"), (100, "100%")] {
                let mask = preset(pct);
                let selected = self.cpu_mask == mask;
                let resp = ui.add(
                    egui::Button::new(cd(label, 14.0).color(if selected { ON_GREEN } else { INK }))
                        .fill(if selected { ACCENT } else { SURFACE })
                        .stroke(egui::Stroke::new(1.0, if selected { ACCENT } else { HAIR }))
                        .corner_radius(3),
                );
                if resp.on_hover_text(format!("Select {} of {} logical CPUs", mask.count_ones(), avail_count)).clicked() {
                    self.cpu_mask = mask;
                }
            }
        });
        ui.horizontal(|ui| {
            let w = 150.0;
            let selected = (self.cpu_mask & avail_mask).count_ones();
            let g = one_line(ui, cd(format!("{} OF {} CPUS", selected, avail_count), 16.0).color(INK_DIM), ui.available_width());
            let (rect, _) = ui.allocate_exact_size(vec2(w, 26.0), egui::Sense::hover());
            ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, INK_DIM);
        });
        let groups = self.cpu_groups.clone();
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing = vec2(2.0, 3.0);
            for group in &groups {
                let mask = group.mask & avail_mask;
                if mask == 0 {
                    continue;
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = vec2(2.0, 2.0);
                    let g = one_line(ui, cd(&group.name, 13.0).color(INK_DIM), 42.0);
                    let (rect, _) = ui.allocate_exact_size(vec2(42.0, 22.0), egui::Sense::hover());
                    ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, INK_DIM);
                    ui.spacing_mut().button_padding = vec2(3.0, 2.0);
                    for bit in 0..64u32 {
                        let one = 1u64 << bit;
                        if mask & one == 0 {
                            continue;
                        }
                        let on = self.cpu_mask & one != 0;
                        let resp = ui
                            .add(
                                egui::Button::new(cd(format!("{bit}"), 13.0).color(if on { ON_GREEN } else { INK }))
                                    .min_size(vec2(22.0, 22.0))
                                    .fill(if on { ACCENT } else { SURFACE })
                                    .stroke(egui::Stroke::new(1.0, if on { ACCENT } else { HAIR }))
                                    .corner_radius(3),
                            )
                            .on_hover_text(format!("CPU {bit}: click to toggle"));
                        if resp.clicked() {
                            if on && self.cpu_mask.count_ones() <= 1 {
                                // Keep at least one CPU selected.
                            } else if on {
                                self.cpu_mask &= !one;
                            } else {
                                self.cpu_mask |= one;
                            }
                        }
                    }
                });
            }
        });
        ui.horizontal(|ui| {
            let w = 150.0;
            ui.allocate_ui(vec2(w, 32.0), |ui| {
                ui.set_width(w);
                let g = one_line(ui, cd("PRIORITY", 18.0).color(INK), w);
                let (rect, _) = ui.allocate_exact_size(vec2(w, 32.0), egui::Sense::hover());
                ui.painter().galley(pos2(rect.left(), rect.center().y - g.size().y / 2.0), g, INK);
            });
            let choices: [(&str, Option<Priority>); 4] =
                [("AUTO", None), ("NORMAL", Some(Priority::Normal)), ("BELOW", Some(Priority::BelowNormal)), ("IDLE", Some(Priority::Idle))];
            for (label, value) in choices {
                let selected = self.priority == value;
                let text = cd(label, 15.0).color(if selected { ON_GREEN } else { INK });
                let resp = ui.add(
                    egui::Button::new(text)
                        .fill(if selected { ACCENT } else { SURFACE })
                        .stroke(egui::Stroke::new(1.0, if selected { ACCENT } else { HAIR }))
                        .corner_radius(3),
                );
                let resp = if value.is_none() {
                    resp.on_hover_text("Keep the tuned policy: normal arc-unpack, above-normal codecs when tuning is on")
                } else {
                    resp.on_hover_text("Run arc-unpack and every child it starts at this Windows priority class")
                };
                if resp.clicked() {
                    self.priority = value;
                }
            }
        });
        ui.add_space(6.0);
        let option_field = |ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, tip: &str| {
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), egui::Sense::hover());
            let key_g = one_line(ui, cd(format!("{label}:"), 18.0).color(INK), 118.0);
            ui.painter().galley(pos2(rect.left(), rect.center().y - key_g.size().y / 2.0), key_g, INK);
            let cell = Rect::from_min_max(pos2(rect.left() + 124.0, rect.top() + 2.0), pos2(rect.right(), rect.bottom() - 2.0));
            ui.scope_builder(UiBuilder::new().max_rect(cell).layout(egui::Layout::left_to_right(egui::Align::Center)), |ui| {
                ui.style_mut().override_font_id = Some(egui::FontId::new(18.0, cond()));
                let edit = ui.add(egui::TextEdit::singleline(value).hint_text(hint).desired_width(ui.available_width()).margin(vec2(6.0, 3.0)));
                if !tip.is_empty() {
                    edit.on_hover_text(tip);
                }
            });
        };
        option_field(
            ui,
            "Only archives",
            &mut self.only_archives,
            "all, or e.g. fg-03.bin, fg-04.bin",
            "Comma-separated .bin names to unpack; leave blank for every archive. Use this to finish a stopped install without redoing archives that already succeeded.",
        );
        option_field(
            ui,
            "Cache folder",
            &mut self.cache_dir,
            "%LOCALAPPDATA%\\arc-unpack",
            "Where codec temp files go. Put this on a drive with plenty of free space (not C: if C: is nearly full); blank uses the default.",
        );
    }

    /// Whether the last install succeeded (then the window shows what it did, until another
    /// repack is picked).
    fn installed(&self) -> bool {
        matches!(&self.outcome, Some(Outcome::Done { report, .. }) if report.summary.problems.is_empty() && !report.summary.cancelled)
    }

    /// Pre-flight: are the needed files here, and does it fit?
    fn readiness(&mut self) -> Readiness {
        let mut r = Readiness { can: false, adding: false, problem: None, dim: false };
        if self.retrying.is_some() {
            return r;
        }
        let Some(Ok(_)) = &self.analysis else { return r };
        let free = self.free_space();
        r.dim = self.checking.is_some() && self.check_started.elapsed() > Duration::from_millis(150);
        let Some(c) = &self.check else { return r };
        let fits = free.is_none_or(|f| f > c.need + (1 << 30));
        r.adding = c.parts.only_optional;
        if let (true, Some(Err(e))) = (r.adding, &c.installed) {
            r.problem = Some((BAD, format!("{e}. Choose the folder the game is installed in, or tick the base game.")));
        } else if r.adding && c.archives == 0 {
            r.problem = Some((WARN, "Tick the parts to add to the installed game.".into()));
        } else if !c.missing.is_empty() {
            let (s, it) = if c.missing.len() == 1 { ("", "it") } else { ("s", "them") };
            r.problem = Some((BAD, format!("Missing file{s}: {}. Download {it} into the repack folder, or untick the part that needs {it}.", c.missing.join(", "))));
        } else if let Some(e) = &c.error {
            r.problem = Some((BAD, format!("The installer's steps can't be run: {e}")));
        } else if !fits {
            r.problem = Some((BAD, format!("Needs {}, but only {} is free on {}", human(c.need), human(free.unwrap_or(0)), drive_of(self.target.trim()))));
        } else {
            // Pressing Install mid-check is safe: the install checks for itself.
            r.can = !self.target.trim().is_empty();
        }
        // (Some come from an error that starts in lower case.)
        if let Some((_, t)) = &mut r.problem
            && let Some(first) = t.get(..1)
        {
            let up = first.to_uppercase();
            t.replace_range(..1, &up);
        }
        r
    }

    /// The game's name for the masthead, once its repack is read: setup.exe's AppName, else the
    /// repack folder's name.
    fn game_name(&self) -> Option<String> {
        let Some(Ok(a)) = &self.analysis else { return None };
        // Not while the folder box says another folder (until that one is read).
        if self.analyzing.is_some() || self.analyzed.as_deref() != Some(self.repack.trim()) {
            return None;
        }
        let app = a.inno.as_ref().map(|i| i.app.name.trim()).filter(|n| !n.is_empty() && !n.contains('{'));
        app.map(str::to_string).or_else(|| a.repack.file_name().map(|n| n.to_string_lossy().into_owned()))
    }

    /// The install's progress: measured in decoded output when it's known (decoders may read
    /// all their input first); otherwise in compressed input.
    fn progress_view(&mut self) -> ProgressView {
        let pause = self.running.as_ref().map(|r| r.pause.clone()).unwrap_or_default();
        let paused = pause.is_paused();
        let p = &self.progress;
        let checking = p.phase == "Checking files" && p.check.is_some();
        let (done, total, show_bar) = if checking
            && let Some(c) = &p.check
        {
            let (d, t) = if c.bytes_total > 0 { (c.bytes_done, c.bytes_total) } else { (c.files_done as u64, c.files_total as u64) };
            (d, t, true)
        } else {
            let out_done: u64 = p.jobs.values().map(|j| j.out_done.min(j.out_total.max(j.out_done))).sum();
            let by_output = p.total_out > 0 || p.jobs.values().any(|j| j.out_done > 0);
            let (d, t) = if by_output {
                let total: u64 = if p.total_out > 0 { p.total_out } else { p.jobs.values().map(|j| j.out_total).sum() };
                (out_done, total)
            } else {
                let (d, t) = p.jobs.values().fold((0u64, 0u64), |(d, t), j| (d + j.done.min(j.total), t + j.total));
                (d, if p.total_fixed { p.total } else { t.max(p.total) })
            };
            (d, t, !p.jobs.is_empty() || p.total_fixed)
        };
        let speed = self.progress.speed(done, &pause).filter(|b| *b > 0.0);
        let p = &self.progress;
        let frac = if total > 0 { (done as f64 / total as f64).min(0.995) } else { 0.0 };
        let elapsed = p.phase_started.map(|t| pause.active_elapsed_since(t).as_secs_f64()).unwrap_or(0.0);
        let cancelled = self.running.as_ref().is_some_and(|r| r.cancel.load(Ordering::Relaxed));
        let (title, sub) = match p.phase.as_str() {
            _ if cancelled => ("Stopping…".to_string(), "STOPPING…".to_string()),
            "Verifying archives" => ("Checking files".to_string(), "CHECKING THE DOWNLOADED FILES".to_string()),
            "Checking files" => {
                let sub = p
                    .check
                    .as_ref()
                    .map(|c| format!("CHECKING INSTALLED FILES · {} OF {} FILES", c.files_done, c.files_total))
                    .unwrap_or_else(|| "CHECKING THE INSTALLED FILES".to_string());
                ("Checking files".to_string(), sub)
            }
            "Installing" | "Installing game files" => (
                "Installing".to_string(),
                p.step.as_ref().map(|(i, n, _)| format!("STEP {i} OF {n}")).unwrap_or_else(|| "INSTALLING".into()),
            ),
            other => (other.to_string(), other.to_uppercase()),
        };
        // Projected from the bytes unpacked so far: once they're (nearly) all out, what's left is
        // the repack's own tools, which give no measure, so it says nothing rather than "0:02".
        let left = (frac > 0.02 && frac < 0.98 && elapsed > 5.0 && (checking || !p.jobs.is_empty())).then(|| elapsed * (1.0 - frac) / frac);
        ProgressView { title, sub, frac, show_bar, speed, left, elapsed, cancelled, paused }
    }
}
