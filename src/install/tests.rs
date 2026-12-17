//! Tests for the install module.

use super::*;
use super::checksums::*;
use super::codecs::*;
use super::paths::*;
use super::runner::*;
use super::scan::*;
use super::scheduler::*;
use super::touches::*;
use crate::tools::Memory;

#[test]
fn cmd_steps_say_what_they_do() {
    // As Far Cry 4's script words them.
    assert_eq!(cmd_label(r#"/C "copy /Y "data\a.forge" "C:\Games\Far Cry 4\data_win32\a.forge"""#), "Copying files");
    assert_eq!(cmd_label(r#"/C "mkdir temp-fitgirl""#), "Making folders");
    assert_eq!(cmd_label(r#"/C "rd /S /Q temp-fitgirl""#), "Removing folders");
    assert_eq!(cmd_label(r#"/C "if exist x.tmp del /Q x.tmp""#), "Deleting files");
    assert_eq!(cmd_label(r#"/C "if exist a ren a b""#), "Renaming files");
    assert_eq!(cmd_label("/C echo done"), "Finishing up files");
}

#[test]
fn only_archives_matches_by_file_name() {
    let only = parse_archive_names("fg-03.bin, E:\\Torrents\\fg-04.BIN;fg-05.bin").unwrap();
    assert_eq!(only, ["fg-03.bin", "fg-04.BIN", "fg-05.bin"]);
    assert!(archive_wanted(Path::new(r"E:\r\fg-03.bin"), Some(&only)));
    assert!(archive_wanted(Path::new("fg-04.bin"), Some(&only)));
    assert!(!archive_wanted(Path::new("fg-01.bin"), Some(&only)));
    assert!(archive_wanted(Path::new("fg-01.bin"), None));
    assert!(parse_archive_names("  , ; ").is_none());
}

#[test]
fn remaining_need_credits_files_already_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(game.join("a.bin"), vec![0u8; 100]).unwrap();
    std::fs::write(game.join("b.bin"), vec![0u8; 40]).unwrap();
    let a = Archive {
        path: PathBuf::from("fg-03.bin"),
        len: 0,
        checksum: crate::format::Checksum::Standard,
        blocks: Vec::new(),
        entries: vec![
            crate::format::Entry { path: "a.bin".into(), size: 100, mtime: 0, is_dir: false, crc: 0 },
            crate::format::Entry { path: "b.bin".into(), size: 80, mtime: 0, is_dir: false, crc: 0 },
            crate::format::Entry { path: "c.bin".into(), size: 50, mtime: 0, is_dir: false, crc: 0 },
        ],
        unlisted: None,
    };
    // a.bin full, b.bin short by 40, c.bin missing: 0 + 40 + 50.
    assert_eq!(remaining_for_archive(&a, dir.path()), 90);
}

/// What an installer unpacks into the codec cache's `setup` folder (FitGirl's layout).
const SETUP: &[(&str, &[u8])] = &[
    ("tmp\\unarc.dll", b"MZ unarc"),
    ("tmp\\xtool\\xtool.exe", b"MZ xtool"),
    ("tmp\\CLS.ini", b"[Srep]\r\nTempPath={app}\\srep\r\n"),
    ("tmp\\arc.ini", b"[External compressor:ucrn]\r\nunpackcmd = ucrn.exe d $$arcdatafile$$.tmp\r\n"),
    ("app\\fitgirl.md5", b"00"),
];

/// A codec cache as `prepare_codecs` makes it from an installer with `files`: unpacked, the
/// originals of CLS.ini and arc.ini kept, and those two edited.
fn codec_cache(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Vec<SetupFileSum>) {
    let root = tempfile::tempdir().unwrap();
    let sums: Vec<SetupFileSum> = files.iter().map(|(rel, b)| (PathBuf::from(rel), b.len() as u64, sha1_smol::Sha1::from(b).digest().bytes())).collect();
    for (rel, b) in files {
        let p = root.path().join("setup").join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b).unwrap();
    }
    std::fs::create_dir_all(root.path().join("originals")).unwrap();
    for (rel, name) in edited(&sums) {
        std::fs::copy(root.path().join("setup").join(rel), root.path().join("originals").join(name)).unwrap();
    }
    remake_edited(&root.path().join("setup"), &root.path().join("originals"), &sums, &root.path().join("work")).unwrap();
    (root, sums)
}

fn check_cache(root: &Path, sums: &[SetupFileSum]) -> Result<()> {
    check_codec_cache(&root.join("setup"), &root.join("originals"), sums)
}

/// The codec cache is used only as setup.exe made it: any program of the user's can change
/// it, and its codecs run as administrator.
#[test]
fn a_codec_cache_is_used_only_as_setup_made_it() {
    let (root, sums) = codec_cache(SETUP);
    check_cache(root.path(), &sums).unwrap();
    // CLS.ini and arc.ini are edited (checked through their originals).
    let cls = std::fs::read_to_string(root.path().join("setup\\tmp\\CLS.ini")).unwrap();
    assert!(cls.contains(&*root.path().join("work").to_string_lossy()) && !cls.contains("{app}"), "{cls}");
    assert!(std::fs::read_to_string(root.path().join("setup\\tmp\\arc.ini")).unwrap().contains("ucrn.exe -m1g d"));

    let changed = |change: &dyn Fn(&Path), why: &str| {
        let (root, sums) = codec_cache(SETUP);
        change(root.path());
        let e = format!("{:#}", check_cache(root.path(), &sums).unwrap_err());
        assert!(e.contains(why), "{e}");
    };
    changed(&|r| std::fs::write(r.join("setup\\tmp\\xtool\\xtool.exe"), b"MZ other program").unwrap(), "xtool.exe is not setup.exe's");
    // (Same size: the SHA-1 tells.)
    changed(&|r| std::fs::write(r.join("setup\\tmp\\unarc.dll"), b"MZ unarX").unwrap(), "unarc.dll is not setup.exe's");
    changed(&|r| std::fs::write(r.join("setup\\tmp\\xtool\\version.dll"), b"MZ planted").unwrap(), "version.dll is not one of setup.exe's files");
    changed(&|r| std::fs::write(r.join("setup\\tmp\\cls-x.dll"), b"MZ planted").unwrap(), "cls-x.dll is not one of setup.exe's files");
    changed(&|r| std::fs::remove_file(r.join("setup\\app\\fitgirl.md5")).unwrap(), "1 of setup.exe's files are missing");
    changed(&|r| std::fs::write(r.join("originals\\arc.ini"), b"[External compressor:x]\r\nunpackcmd = x.exe\r\n").unwrap(), "the original of tmp\\arc.ini");
    #[cfg(windows)]
    changed(
        &|r| {
            // A folder made a link to one elsewhere (mklink /J needs no administrator rights).
            let (xtool, elsewhere) = (r.join("setup\\tmp\\xtool"), r.join("elsewhere"));
            std::fs::rename(&xtool, &elsewhere).unwrap();
            let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&xtool).arg(&elsewhere).output().unwrap();
            assert!(made.status.success(), "{made:?}");
        },
        "xtool is a link",
    );
}

/// A CLS.ini or arc.ini changed in the cache is made again from its original; a copy of the
/// xtool plugin that isn't arc-unpack's own is removed (`place_xtool_timer` puts it back).
#[test]
fn a_codec_cache_is_made_as_setup_made_it_again() {
    let (root, sums) = codec_cache(SETUP);
    let (setup, cls) = (root.path().join("setup"), root.path().join("setup\\tmp\\CLS.ini"));
    let made = std::fs::read(&cls).unwrap();
    std::fs::write(&cls, b"[Srep]\r\nTempPath=C:\\elsewhere\r\n").unwrap();
    let plugin = setup.join("tmp\\xtool").join(crate::helpers::XTOOL_TIMER);
    std::fs::write(&plugin, b"MZ other plugin").unwrap();
    check_cache(root.path(), &sums).unwrap();
    assert!(!plugin.exists());
    remake_edited(&setup, &root.path().join("originals"), &sums, &root.path().join("work")).unwrap();
    assert_eq!(std::fs::read(&cls).unwrap(), made);
}

/// Runs Windows' icacls.exe on `path` with `args`.
#[cfg(windows)]
fn icacls(path: &Path, args: &[&str]) {
    let out = std::process::Command::new(crate::sysdirs::system32().join("icacls.exe")).arg(path).args(args).output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

/// Makes `file` one that can't be deleted, as any program can do to a file of its own: no
/// one (Everyone, S-1-1-0) may delete it, nor delete files in its folder. Undone by
/// `deletable`.
#[cfg(windows)]
fn undeletable(file: &Path) {
    icacls(file, &["/deny", "*S-1-1-0:(D)"]);
    icacls(file.parent().unwrap(), &["/deny", "*S-1-1-0:(DC)"]);
    assert!(std::fs::remove_file(file).is_err(), "{} was deleted", file.display());
}

#[cfg(windows)]
fn deletable(file: &Path) {
    icacls(file.parent().unwrap(), &["/remove:d", "*S-1-1-0"]);
    icacls(file, &["/remove:d", "*S-1-1-0"]);
}

/// A file planted in the codec cache that can't be deleted makes the cache unusable, never a
/// file beside the codecs unpacked again (xtool loads every DLL in its folder).
#[cfg(windows)]
#[test]
fn a_codec_cache_with_a_file_that_cant_be_deleted_is_not_used() {
    let (root, sums) = codec_cache(SETUP);
    let planted = root.path().join("setup\\tmp\\xtool\\evil.dll");
    std::fs::write(&planted, b"MZ planted").unwrap();
    undeletable(&planted);
    let e = format!("{:#}", check_cache(root.path(), &sums).unwrap_err());
    assert!(e.contains("evil.dll is not one of setup.exe's files"), "{e}");
    // What prepare_codecs does then, before it extracts setup.exe.
    let e = format!("{:#}", fresh_dir(root.path(), &root.path().join("setup")).unwrap_err());
    assert!(e.contains("holds files arc-unpack can't delete"), "{e}");
    assert!(planted.is_file());
    deletable(&planted);
    fresh_dir(root.path(), &root.path().join("setup")).unwrap();
    assert_eq!(std::fs::read_dir(root.path().join("setup")).unwrap().count(), 0);
}

/// The codec tools a repack's archives put in the codec cache go again when the install
/// ends, so the next install finds the cache as setup.exe made it; nothing else goes.
#[test]
fn codec_tools_leave_the_cache_as_setup_made_it() {
    use crate::format::Entry;
    let (root, sums) = codec_cache(SETUP);
    let codec_dir = root.path().join("setup\\tmp");
    let entry = |p: &str, is_dir: bool| Entry { path: p.into(), size: 1, mtime: 0, is_dir, crc: 0 };
    let entries = vec![entry("xtool3", true), entry("xtool3/xtool.exe", false), entry("xtool3/x/plugin.dll", false), entry("xtool/tool.exe", false)];
    let archive = Archive { path: PathBuf::new(), len: 0, blocks: Vec::new(), entries, checksum: crate::format::Checksum::Standard, unlisted: None };
    let tools = ScannedArchive { archive, role: Role::CodecTools, md5: None };
    let tools_in_cache = CodecTools::new(root.path(), &codec_dir, &[&tools]);
    for f in ["xtool3\\xtool.exe", "xtool3\\x\\plugin.dll", "xtool\\tool.exe"] {
        std::fs::create_dir_all(codec_dir.join(f).parent().unwrap()).unwrap();
        std::fs::write(codec_dir.join(f), b"MZ tool").unwrap();
    }
    assert!(check_cache(root.path(), &sums).is_err());
    drop(tools_in_cache);
    assert!(!codec_dir.join("xtool3").exists());
    // xtool\ is setup.exe's folder: only the tool's file left it.
    assert!(codec_dir.join("xtool\\xtool.exe").is_file());
    check_cache(root.path(), &sums).unwrap();
}

/// The codec tools go through no link, also none on the way to the codec folder: a
/// `codecs\<key>` swapped for a junction once the codecs have exited leaves the folder it
/// leads to as it was.
#[cfg(windows)]
#[test]
fn codec_tools_go_through_no_link() {
    use crate::format::Entry;
    let cache = tempfile::tempdir().unwrap();
    let key = cache.path().join("codecs\\0123456789ab");
    let codec_dir = key.join("setup\\tmp");
    std::fs::create_dir_all(&codec_dir).unwrap();
    let entries = vec![Entry { path: "xtool.exe".into(), size: 1, mtime: 0, is_dir: false, crc: 0 }];
    let archive = Archive { path: PathBuf::new(), len: 0, blocks: Vec::new(), entries, checksum: crate::format::Checksum::Standard, unlisted: None };
    let tools = ScannedArchive { archive, role: Role::CodecTools, md5: None };
    let tools_in_cache = CodecTools::new(cache.path(), &codec_dir, &[&tools]);
    std::fs::write(codec_dir.join("xtool.exe"), b"MZ tool").unwrap();
    let elsewhere = cache.path().join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("setup\\tmp")).unwrap();
    std::fs::write(elsewhere.join("setup\\tmp\\xtool.exe"), b"keep").unwrap();
    std::fs::rename(&key, cache.path().join("moved")).unwrap();
    let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&key).arg(&elsewhere).output().unwrap();
    assert!(made.status.success(), "{made:?}");
    drop(tools_in_cache);
    assert_eq!(std::fs::read(elsewhere.join("setup\\tmp\\xtool.exe")).unwrap(), b"keep");
    std::fs::remove_dir(&key).unwrap();
}

/// Each scripted install starts from an empty temporary folder of its own: what an earlier
/// one (or a program of the user's) left is removed, and one that can't be is an error.
#[cfg(windows)]
#[test]
fn a_scripted_install_has_a_fresh_temporary_folder() {
    let cache = tempfile::tempdir().unwrap();
    let target = Path::new(r"C:\Games\Game");
    let run = fresh_run_dir(cache.path(), target).unwrap();
    assert!(run.starts_with(cache.path().join("run")));
    let planted = run.join("tmp\\xtool\\evil.dll");
    let plant = || {
        std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
        std::fs::write(&planted, b"MZ planted").unwrap();
    };
    plant();
    assert_eq!(fresh_run_dir(cache.path(), target).unwrap(), run);
    assert_eq!(std::fs::read_dir(&run).unwrap().count(), 0);
    plant();
    undeletable(&planted);
    let e = format!("{:#}", fresh_run_dir(cache.path(), target).unwrap_err());
    assert!(e.contains("holds files arc-unpack can't delete"), "{e}");
    assert!(planted.is_file());
    deletable(&planted);
}

/// A link in arc-unpack's folders is never followed, to delete or write: `codecs\<key>`
/// made a junction to another folder (C:\Program Files\<Vendor>, say) leaves that alone.
#[cfg(windows)]
#[test]
fn links_in_the_cache_are_not_followed() {
    let cache = tempfile::tempdir().unwrap();
    let (key, vendor) = (cache.path().join("codecs\\0123456789ab"), cache.path().join("vendor"));
    std::fs::create_dir_all(vendor.join("setup")).unwrap();
    std::fs::write(vendor.join("setup\\keep.txt"), b"keep").unwrap();
    std::fs::create_dir(cache.path().join("codecs")).unwrap();
    let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&key).arg(&vendor).output().unwrap();
    assert!(made.status.success(), "{made:?}");
    for path in [key.join("setup"), key.join("codecs.toml"), key.clone()] {
        let e = format!("{:#}", no_links_below(cache.path(), &path).unwrap_err());
        assert!(e.contains("0123456789ab is a link"), "{e}");
    }
    let e = format!("{:#}", fresh_dir(cache.path(), &key.join("setup")).unwrap_err());
    assert!(e.contains("is a link"), "{e}");
    assert_eq!(std::fs::read(vendor.join("setup\\keep.txt")).unwrap(), b"keep");
    // (The cache folder itself may be one: whatever it leads to, nothing below it is a link.)
    no_links_below(&key, &key.join("setup")).unwrap();
    // A link that can't be read (Everyone, administrators too, denied reading it and its
    // folder's list) is still one to follow; it can't be checked, so it isn't followed either.
    let codecs = cache.path().join("codecs");
    let link_acl = |args: &[&str]| {
        let out = std::process::Command::new(crate::sysdirs::system32().join("icacls.exe")).arg(&key).arg("/L").args(args).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    link_acl(&["/deny", "*S-1-1-0:(RA,REA,RD)"]);
    icacls(&codecs, &["/deny", "*S-1-1-0:(RD)"]);
    let unreadable = std::fs::symlink_metadata(&key).is_err();
    let through = key.join("setup\\keep.txt").is_file();
    let checked = [no_links_below(cache.path(), &key.join("setup")).map_err(|e| format!("{e:#}")), fresh_dir(cache.path(), &key.join("setup")).map_err(|e| format!("{e:#}"))];
    icacls(&codecs, &["/remove:d", "*S-1-1-0"]);
    link_acl(&["/remove:d", "*S-1-1-0"]);
    assert!(unreadable && through, "the link could be read, or not followed: the test shows nothing");
    for e in checked {
        let e = e.unwrap_err();
        assert!(e.contains("0123456789ab can't be checked"), "{e}");
    }
    assert_eq!(std::fs::read(vendor.join("setup\\keep.txt")).unwrap(), b"keep");
    std::fs::remove_dir(&key).unwrap();
}

#[test]
fn md5_list_parsing() {
    let dir = std::env::temp_dir().join(format!("arcunp-md5-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("x.md5");
    std::fs::write(&p, "; comment\r\n0123456789abcdef0123456789ABCDEF *data-01.bin\r\nffffffffffffffffffffffffffffffff  sub\\data-02.bin\r\n").unwrap();
    let m = read_md5_list(&p);
    assert_eq!(m.get("data-01.bin").unwrap(), "0123456789abcdef0123456789abcdef");
    assert_eq!(m.get("data-02.bin").unwrap(), "ffffffffffffffffffffffffffffffff");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn md5_lists_in_code_page_1251() {
    // RimWorld's fitgirl.md5: ASCII lines, and Cyrillic names in code page 1251.
    let mut bytes = b"\xef\xbb\xbf0123456789abcdef0123456789abcdef *..\\Data\\Core\\About.xml\r\n".to_vec();
    bytes.extend_from_slice(b"2791a01a58fc95edd73f1812840669d2 *..\\Data\\Core\\Languages\\Russian (\xd0\xf3\xf1\xf1\xea\xe8\xe9).tar\r\n");
    bytes.extend_from_slice(b"7a1e8599571ee9838bf3be2f41273f86 *..\\Data\\Biotech\\Languages\\Ukrainian (\xd3\xea\xf0\xe0\xbf\xed\xf1\xfc\xea\xe0).tar\r\n");
    let text = md5_list_text(&bytes);
    assert!(text.starts_with("0123456789abcdef"));
    assert!(text.contains(r"Languages\Russian (Русский).tar"));
    assert!(text.contains(r"Languages\Ukrainian (Українська).tar"));
    let mut list = Md5List::new();
    parse_installed_md5(&text, &["_Redist"], &mut list);
    assert!(list.contains_key(&extract::md5_key(r"Data\Biotech\Languages\Ukrainian (Українська).tar")));
    // Cities: Skylines: a dash in code page 1251 (0x96).
    let dash = md5_list_text(b"00000000000000000000000000000000 *..\\Files\\Radio\\Music\\GoldFM\\Etta James \x96 At Last.ogg\n");
    assert!(dash.ends_with("Etta James – At Last.ogg\n"));
    // UTF-8 lists are unchanged.
    assert_eq!(md5_list_text("a *Español.txt\n".as_bytes()), "a *Español.txt\n");
}

#[test]
fn md5_lists_in_code_page_1252() {
    // EA SPORTS FC 27's fitgirl.md5: Western names in code page 1252. Read as 1251 they were
    // "Suporte TЙcnico.rtf" and the like, and arc-unpack reported 7 files missing.
    let line = |name: &[u8]| [b"0123456789abcdef0123456789abcdef *Support\\EA Help\\".as_slice(), name, b".rtf\r\n"].concat();
    for (bytes, name) in [
        (line(b"Suporte T\xe9cnico"), "Suporte Técnico"),
        (line(b"Servicio t\xe9cnico"), "Servicio técnico"),
        (line(b"Technick\xe1 podpora"), "Technická podpora"),
        (line(b"Apoio T\xe9cnico"), "Apoio Técnico"),
        (line(b"Hj\xe4lp"), "Hjälp"),
        (line(b"Assist\xeancia"), "Assistência"),
    ] {
        assert!(md5_list_text(&bytes).contains(&format!("EA Help\\{name}.rtf")), "{name}: {}", md5_list_text(&bytes));
    }
    // A list mixing both: each line on its own.
    let mut both = line(b"Suporte T\xe9cnico");
    both.extend_from_slice(b"2791a01a58fc95edd73f1812840669d2 *Languages\\Russian (\xd0\xf3\xf1\xf1\xea\xe8\xe9).tar\r\n");
    let text = md5_list_text(&both);
    assert!(text.contains("Suporte Técnico.rtf") && text.contains("Russian (Русский).tar"), "{text}");
    // Polish "ł" (0xb3) is a symbol in 1252 ("³"), a letter in 1250.
    assert!(md5_list_text(b"0 *Pomoc techniczna \xb3\xb9cznie.txt\n").contains("łącznie"));
}

#[test]
fn file_lists_compare_by_line() {
    let a = hash_lines("; header\r\n0123456789ABCDEF0123456789ABCDEF *..\\Game\\A.dat\r\nnot a line\r\n");
    let b = hash_lines("0123456789abcdef0123456789abcdef *..\\game\\a.dat\nffffffffffffffffffffffffffffffff *..\\x\n");
    assert_eq!(a.len(), 1);
    assert!(a.is_subset(&b));
    assert!(!b.is_subset(&a));
}

#[test]
fn replaced_files_are_backed_up() {
    use crate::format::Entry;
    let root = std::env::temp_dir().join(format!("arcunp-backup-{}", std::process::id()));
    let (game, backup) = (root.join("game"), root.join("game").join(BACKUP_DIR).join("fg-selective-french"));
    std::fs::create_dir_all(game.join("Data")).unwrap();
    std::fs::write(game.join("Data").join("voice.pck"), b"english").unwrap();
    std::fs::write(game.join("keep.txt"), b"untouched").unwrap();
    let entry = |p: &str, is_dir: bool| Entry { path: p.into(), size: 1, mtime: 0, is_dir, crc: 0 };
    let archive = |entries| Archive { path: PathBuf::new(), len: 0, blocks: Vec::new(), entries, checksum: crate::format::Checksum::Standard, unlisted: None };
    // Only files the archive holds and the game already has are moved, keeping their paths.
    let a = archive(vec![entry("Data", true), entry("Data/voice.pck", false), entry("new.txt", false)]);
    assert_eq!(back_up_replaced(&a, &game, None, &game, &backup).unwrap(), 1);
    assert!(!game.join("Data").join("voice.pck").exists());
    assert_eq!(std::fs::read(backup.join("Data").join("voice.pck")).unwrap(), b"english");
    assert!(game.join("keep.txt").is_file());
    // A part of an archive (ExtractedPath): its prefix is dropped, other paths are ignored.
    let a = archive(vec![entry("Sub/keep.txt", false), entry("Other/keep.txt", false)]);
    assert_eq!(back_up_replaced(&a, &game, Some("Sub"), &game, &backup).unwrap(), 1);
    assert_eq!(std::fs::read(backup.join("keep.txt")).unwrap(), b"untouched");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn installed_md5_list_paths() {
    let mut list = Md5List::new();
    let text = "; header\r\n\
        0123456789abcdef0123456789ABCDEF *..\\Game_Data\\level0\r\n\
        ffffffffffffffffffffffffffffffff *local.txt\r\n\
        00000000000000000000000000000000 *..\\..\\outside.txt\r\n\
        nothex0123456789abcdef0123456789 *..\\x\r\n";
    parse_installed_md5(text, &["_Redist"], &mut list);
    assert_eq!(list.len(), 2);
    let e = &list[&extract::md5_key("game_data/LEVEL0")];
    assert_eq!(e.path, r"Game_Data\level0");
    assert_eq!(extract::hex(&e.md5), "0123456789abcdef0123456789abcdef");
    assert!(list.contains_key(&extract::md5_key(r"_Redist\local.txt")));
}

#[test]
fn md5_check_after_extraction() {
    let dir = std::env::temp_dir().join(format!("arcunp-md5chk-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("a.txt"), b"hello").unwrap();
    std::fs::write(dir.join("b.txt"), b"tampered").unwrap();
    let mut list = Md5List::new();
    for (p, content) in [(r"sub\a.txt", &b"hello"[..]), ("b.txt", b"original"), ("gone.txt", b"x"), ("optional.txt", b"y")] {
        list.insert(extract::md5_key(p), ExpectedMd5::new(md5::compute(content).0, p.to_string()));
    }
    let in_archives: HashSet<String> = ["sub/a.txt", "b.txt", "gone.txt"].iter().map(|p| extract::md5_key(p)).collect();
    let entries: Vec<(&String, &ExpectedMd5)> = list.iter().collect();
    let c = check_md5_list(&entries, &dir, Some(&in_archives), None, &AtomicBool::new(false));
    assert_eq!((c.ok, c.after), (1, 1));
    assert_eq!(c.problems.len(), 2, "{:?}", c.problems);
    assert!(c.problems.iter().any(|p| p.starts_with("b.txt (MD5 mismatch")));
    assert!(c.problems.iter().any(|p| p.contains("gone.txt")));
    assert_eq!(c.notes.len(), 1);
    assert!(c.notes[0].contains("optional.txt"));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A FreeArc archive whose one directory block is in tor, which arc-unpack doesn't decode:
/// tests/synthetic.rs's `build_full` layout, cut down to what `Archive::open` reads (the
/// footer, stored, and the directory's bytes, never decoded).
fn tor_directory_archive() -> Vec<u8> {
    use crate::format::{BLOCK_DIR, BLOCK_FOOTER, SIGNATURE, encode_varint as varint};
    let cstr = |out: &mut Vec<u8>, s: &str| {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    };
    let mut out = SIGNATURE.to_vec();
    out.extend_from_slice(&[0; 4]);
    let dir_pos = out.len() as u64;
    out.extend_from_slice(b"tor data");
    let footer_pos = out.len() as u64;
    let mut footer = varint(1);
    footer.extend(varint(BLOCK_DIR));
    cstr(&mut footer, "tor:3");
    footer.extend(varint(footer_pos - dir_pos));
    footer.extend(varint(100));
    footer.extend(varint(8));
    footer.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&footer);
    let mut desc = SIGNATURE.to_vec();
    desc.extend(varint(BLOCK_FOOTER));
    cstr(&mut desc, "storing");
    desc.extend(varint(footer.len() as u64));
    desc.extend(varint(footer.len() as u64));
    desc.extend_from_slice(&crc32fast::hash(&footer).to_le_bytes());
    let desc_crc = crc32fast::hash(&desc);
    desc.extend_from_slice(&desc_crc.to_le_bytes());
    out.extend_from_slice(&desc);
    out
}

/// A minimal readable archive with one data block whose method is `method` (for tests that only
/// inspect method resolution / `codec_programs`, never decode the block).
fn method_archive(method: &str, data: &[u8]) -> Vec<u8> {
    use crate::format::{BLOCK_DIR, BLOCK_FOOTER, SIGNATURE, encode_varint as varint};
    let cstr = |out: &mut Vec<u8>, s: &str| {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    };
    let hash = crc32fast::hash;
    let descriptor = |out: &mut Vec<u8>, kind: u64, method: &str, orig: usize, comp: usize, crc: u32| {
        let start = out.len();
        out.extend_from_slice(SIGNATURE);
        out.extend(varint(kind));
        cstr(out, method);
        out.extend(varint(orig as u64));
        out.extend(varint(comp as u64));
        out.extend_from_slice(&crc.to_le_bytes());
        let dcrc = hash(&out[start..]);
        out.extend_from_slice(&dcrc.to_le_bytes());
    };
    let mut out = SIGNATURE.to_vec();
    let hdr = b"ArC\x01\x00\x00\x06\x07".to_vec();
    out.extend_from_slice(&hdr);
    descriptor(&mut out, 1, "storing", 8, 8, hash(&hdr));
    let data_pos = out.len() as u64;
    out.extend_from_slice(data);
    let dir_pos = out.len() as u64;
    let mut d = Vec::new();
    d.extend(varint(1)); // one data block
    d.extend(varint(1)); // one file
    cstr(&mut d, method);
    d.extend(varint(dir_pos - data_pos));
    d.extend(varint(data.len() as u64));
    d.extend(varint(1)); // one directory
    cstr(&mut d, "");
    cstr(&mut d, "file.bin");
    d.extend(varint(0)); // directory index
    d.extend(varint(data.len() as u64));
    d.extend_from_slice(&0u32.to_le_bytes());
    d.push(0); // not a directory
    d.extend_from_slice(&hash(data).to_le_bytes());
    d.extend(varint(0)); // end of tagged fields
    out.extend_from_slice(&d);
    descriptor(&mut out, BLOCK_DIR, "storing", d.len(), d.len(), hash(&d));
    let footer_pos = out.len() as u64;
    let mut ft = Vec::new();
    ft.extend(varint(2)); // header + directory
    ft.extend(varint(1));
    cstr(&mut ft, "storing");
    ft.extend(varint(footer_pos));
    ft.extend(varint(8));
    ft.extend(varint(8));
    ft.extend_from_slice(&hash(&hdr).to_le_bytes());
    ft.extend(varint(BLOCK_DIR));
    cstr(&mut ft, "storing");
    ft.extend(varint(footer_pos - dir_pos));
    ft.extend(varint(d.len() as u64));
    ft.extend(varint(d.len() as u64));
    ft.extend_from_slice(&hash(&d).to_le_bytes());
    ft.push(0); // locked
    ft.extend(varint(0)); // old comment
    cstr(&mut ft, ""); // recovery settings
    ft.extend(varint(0)); // comment
    out.extend_from_slice(&ft);
    descriptor(&mut out, BLOCK_FOOTER, "storing", ft.len(), ft.len(), hash(&ft));
    out
}

#[test]
fn codec_programs_waits_for_bare_tools_unpacked_later() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let cfg_path = tmp.join("codecs.toml");
    std::fs::write(&cfg_path, "codec_dir = '.'\n[methods.awc]\ncmd = 'awc.exe {input} {output}'\nheader = false\n").unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let archive = dir.path().join("game.bin");
    std::fs::write(&archive, method_archive("awc", b"payload")).unwrap();

    // Bare program absent: the prefetch waits for the path it is expected to appear at in {tmp}.
    assert_eq!(codec_programs(&cfg, &archive), vec![tmp.join("awc.exe")]);
    std::fs::write(tmp.join("awc.exe"), b"MZ").unwrap();
    assert_eq!(codec_programs(&cfg, &archive), vec![tmp.join("awc.exe")]);

    // A tool present in the repack folder is found there instead, even without `{tmp}`.
    std::fs::remove_file(tmp.join("awc.exe")).unwrap();
    let repack = dir.path().join("repack");
    std::fs::create_dir_all(&repack).unwrap();
    std::fs::write(repack.join("awc.exe"), b"MZ").unwrap();
    let mut cfg = cfg;
    cfg.add_program_dir(&repack);
    assert_eq!(codec_programs(&cfg, &archive), vec![repack.join("awc.exe")]);
}

#[test]
fn missing_external_decoder_lists_searched_paths_before_extracting() {
    let dir = tempfile::tempdir().unwrap();
    let codec = dir.path().join("codec");
    std::fs::create_dir_all(&codec).unwrap();
    let cfg_path = dir.path().join("codecs.toml");
    std::fs::write(
        &cfg_path,
        "codec_dir = 'codec'\n[methods.missingtool]\ncmd = 'arcunp-definitely-missing-decoder.exe {input} {output}'\nheader = false\n",
    )
    .unwrap();
    let cfg = Config::load(&cfg_path).unwrap();
    let archive_path = dir.path().join("game.bin");
    std::fs::write(&archive_path, method_archive("missingtool", b"payload")).unwrap();
    let archive = Archive::open(&archive_path).unwrap();
    let opts = Options {
        pause: Default::default(),
        out_dir: None,
        jobs: 1,
        writers: 1,
        overwrite: false,
        skip_missing: false,
        tune: false,
        temp_dir: dir.path().join("temp"),
        host_dir: dir.path().to_path_buf(),
        stall_timeout: 0,
        cancel: Arc::new(AtomicBool::new(false)),
        heavy_jobs: 0,
        done_dir: None,
        md5: None,
        md5_prefix: String::new(),
        first_job_started: None,
        publish: None,
        only_block: None,
        failed_tasks: None,
    };
    let err = match extract::run(vec![archive], &cfg, &opts, &events::null_sink()) {
        Ok(_) => panic!("expected a missing decoder error"),
        Err(e) => e,
    };
    assert!(err.downcast_ref::<extract::MissingDecoders>().is_some(), "{err:#}");
    let text = format!("{err:#}");
    assert!(text.contains("arcunp-definitely-missing-decoder.exe"), "{text}");
    assert!(text.contains(&codec.display().to_string()), "{text}");
}

/// An archive whose directory arc-unpack can't read (`Archive::unlisted`) is still scanned:
/// as game files, counting its own size for the space check, never extracted early, and with
/// every missing file of the MD5 list a problem (any may be one of its).
#[test]
fn unlisted_archive_in_the_install_flow() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = tor_directory_archive();
    std::fs::write(dir.path().join("fg-01.bin"), &bytes).unwrap();
    let scan = scan(dir.path(), None).unwrap();
    assert_eq!(scan.archives.len(), 1);
    let a = &scan.archives[0];
    assert_eq!(a.role, Role::Game);
    assert_eq!(a.archive.unlisted.as_deref(), Some("its directory is compressed with 'tor:3', which arc-unpack doesn't decode itself"));
    let len = bytes.len() as u64;
    assert_eq!(needed_size(&scan, None), (len, len));
    assert_eq!(scan.game_bytes(), len);

    let stage = dir.path().join("staging");
    let cfg = Config::default();
    assert_eq!(not_extracted_early(&a.archive, &cfg, &stage), a.archive.unlisted);
    let entry = |p: &str| crate::format::Entry { path: p.into(), size: 1, mtime: 0, is_dir: false, crc: 0 };
    let listed = ScannedArchive {
        archive: Archive { path: PathBuf::new(), len: 0, blocks: Vec::new(), entries: vec![entry("Data/a.pak")], checksum: crate::format::Checksum::Standard, unlisted: None },
        role: Role::Game,
        md5: None,
    };
    assert_eq!(not_extracted_early(&listed.archive, &cfg, &stage), None);

    // Data/b.pak is listed and missing: with the unlisted archive among the game archives
    // it is a problem; were it known to be in none of them, only a note (a part that wasn't
    // downloaded).
    let mut list = Md5List::new();
    let b = r"Data\b.pak";
    list.insert(extract::md5_key(b), ExpectedMd5::new(md5::compute(b"b").0, b.to_string()));
    let entries: Vec<(&String, &ExpectedMd5)> = list.iter().collect();
    let target = dir.path().join("game");
    assert_eq!(files_in_archives(&[&listed, a]), None);
    let c = check_md5_list(&entries, &target, files_in_archives(&[&listed, a]).as_ref(), None, &AtomicBool::new(false));
    assert_eq!((c.problems.len(), c.notes.len()), (1, 0), "{:?}", c.problems);
    assert!(c.problems[0].contains(b), "{}", c.problems[0]);
    let only_listed = files_in_archives(&[&listed]);
    assert_eq!(only_listed, Some([extract::md5_key("Data/a.pak")].into_iter().collect()));
    let c = check_md5_list(&entries, &target, only_listed.as_ref(), None, &AtomicBool::new(false));
    assert_eq!((c.problems.len(), c.notes.len()), (0, 1), "{:?}", c.problems);
}

#[test]
fn md5_check_explains_files_rtpatch_left() {
    // RimWorld on a PC with OEM code page 437: x3.exe couldn't find the Cyrillic-named files
    // its patch names, so they keep the bytes they had before its step.
    let dir = tempfile::tempdir().unwrap();
    let lang = dir.path().join("Data").join("Core").join("Languages");
    std::fs::create_dir_all(&lang).unwrap();
    let (ru, ua, ko) = (r"Data\Core\Languages\Russian (Русский).tar", r"Data\Core\Languages\Ukrainian (Українська).tar", r"Data\Core\Languages\Korean (한국어).tar");
    std::fs::write(dir.path().join(ru), b"unpatched").unwrap();
    // Changed after the step (or by it): a problem, whatever the step left.
    std::fs::write(dir.path().join(ua), b"damaged").unwrap();
    // Not one the step couldn't find: a problem.
    std::fs::write(dir.path().join(ko), b"damaged").unwrap();
    std::fs::write(dir.path().join("Version.txt"), b"1.5").unwrap();
    let mut list = Md5List::new();
    for (p, content) in [(ru, &b"patched"[..]), (ua, b"patched"), (ko, b"patched"), ("Version.txt", b"1.5")] {
        list.insert(extract::md5_key(p), ExpectedMd5::new(md5::compute(content).0, p.to_string()));
    }
    let mut unpatched = crate::rtpatch::Unpatched { oem: 437, applier: "x3.exe".into(), ..Default::default() };
    unpatched.files.insert(extract::md5_key(ru), md5::compute(b"unpatched").0);
    unpatched.files.insert(extract::md5_key(ua), md5::compute(b"unpatched").0);
    let entries: Vec<(&String, &ExpectedMd5)> = list.iter().collect();
    let c = check_md5_list(&entries, dir.path(), None, Some(&unpatched), &AtomicBool::new(false));
    assert_eq!(c.ok, 1);
    assert_eq!(c.problems.len(), 2, "{:?}", c.problems);
    assert!(c.problems.iter().any(|p| p.starts_with(&format!("{ua} (MD5 mismatch"))));
    assert!(c.problems.iter().any(|p| p.starts_with(&format!("{ko} (MD5 mismatch"))));
    assert_eq!(c.notes.len(), 1, "{:?}", c.notes);
    assert!(c.notes[0].starts_with("1 file with a Cyrillic name was left unpatched by the repack's own patch step (x3.exe, RTPatch)"), "{}", c.notes[0]);
    assert!(c.notes[0].contains("OEM code page is 437") && c.notes[0].ends_with(ru), "{}", c.notes[0]);
    // Without the record, every mismatch is a problem.
    let c = check_md5_list(&entries, dir.path(), None, None, &AtomicBool::new(false));
    assert_eq!((c.problems.len(), c.notes.len()), (3, 0), "{:?}", c.problems);
}

#[test]
fn rtpatch_steps() {
    let dir = Path::new(r"C:\Games\RimWorld");
    let x3 = |p: &Path| p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("x3.exe"));
    let cmd = Path::new(r"C:\Windows\system32\cmd.exe");
    let step = |program: &Path, args: &str| rtpatch_step(program, args, dir, x3);
    // RimWorld's step 24.
    assert_eq!(
        step(cmd, r" /C C:\Run\tmp\x3.exe rimworld.x3&&del rimworld.x3"),
        Some((PathBuf::from(r"C:\Run\tmp\x3.exe"), dir.join("rimworld.x3")))
    );
    assert_eq!(step(cmd, r#"/c "C:\Run\tmp\x3.exe" D:\p\game.x3"#), Some((PathBuf::from(r"C:\Run\tmp\x3.exe"), PathBuf::from(r"D:\p\game.x3"))));
    // cmd.exe strips this line's first and last quote, so x3 never runs as written.
    assert_eq!(step(cmd, r#"/c "C:\Run\tmp\x3.exe" "D:\p\game.x3""#), None);
    assert_eq!(step(Path::new(r"C:\Run\tmp\x3.exe"), " rimworld.x3"), Some((PathBuf::from(r"C:\Run\tmp\x3.exe"), dir.join("rimworld.x3"))));
    // Other shapes, and other programs, aren't.
    assert_eq!(step(cmd, r"/C cd Data&&C:\Run\tmp\x3.exe rimworld.x3"), None);
    assert_eq!(step(cmd, r"/C C:\Run\tmp\x3.exe /u rimworld.x3"), None);
    assert_eq!(step(cmd, r"/C C:\Run\tmp\x3.exe /u"), None);
    assert_eq!(step(cmd, r"/C C:\Run\tmp\x3.exe rimworld.x3 Data"), None);
    assert_eq!(step(cmd, r"/C C:\Run\tmp\x3.exe rimworld.x3 & del rimworld.x3"), None);
    assert_eq!(step(cmd, r"/C C:\Run\tmp\x5.exe a b c"), None);
    assert_eq!(step(Path::new(r"C:\Run\tmp\x5.exe"), " rimworld.x3"), None);
}

/// Every cmd.exe a step starts gets /D (no AutoRun commands from the user's registry), with
/// the rest of its line as before.
#[test]
fn steps_start_cmd_without_autorun() {
    // The script's {cmd} as Inno spells it, as GetSystemDirectoryW does, and in capitals.
    let inno = crate::sysdirs::windows().join("System32").join("cmd.exe");
    for cmd in [inno.clone(), crate::sysdirs::cmd(), PathBuf::from(inno.to_string_lossy().to_uppercase())] {
        assert_eq!(exec_line(&cmd, r#" /C "copy /b a+b c""#), (cmd.clone(), r#"/D /C "copy /b a+b c""#.to_string()));
    }
    assert_eq!(exec_line(&inno, "").1, "/D");
    let bat = Path::new(r"C:\Run\tmp\a b\x y.bat");
    assert_eq!(exec_line(bat, r#" one "two words""#), (crate::sysdirs::cmd(), r#"/D /C ""C:\Run\tmp\a b\x y.bat" one "two words"""#.to_string()));
    // A repack's own program of that name isn't Windows' cmd.exe; other programs keep their line.
    assert_eq!(exec_line(Path::new(r"C:\Run\tmp\cmd.exe"), " /C x").1, "/C x");
    assert_eq!(exec_line(Path::new(r"C:\Run\tmp\x.exe"), " -d a b").1, "-d a b");
}

/// A step's program gets the stand-ins' variables only from arc-unpack: an ARC_UNPACK_SELF
/// (or a list of stand-ins) from the user's environment never reaches it, also when no
/// program of arc-unpack's own is known (this test program is none).
#[test]
fn standins_learn_arc_unpacks_program_only_from_it() {
    use crate::tools::{MAP_ENV, SELF_ENV};
    assert_eq!(cli_exe(), None);
    let envs = |map: Option<&Path>, cli: Option<PathBuf>| {
        let mut cmd = std::process::Command::new("x.exe");
        // As if inherited.
        cmd.env(SELF_ENV, r"C:\Users\u\x.exe").env(MAP_ENV, r"C:\Users\u\map.txt");
        standin_env(&mut cmd, map, cli);
        let get = |k: &str| cmd.get_envs().find(|(n, _)| *n == k).and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()));
        (get(MAP_ENV), get(SELF_ENV))
    };
    let (map, cli) = (Path::new(r"C:\run\tools.map"), PathBuf::from(r"C:\Downloads\arc-unpack.exe"));
    assert_eq!(envs(None, Some(cli.clone())), (None, None));
    assert_eq!(envs(Some(map), None), (Some(map.display().to_string()), None));
    assert_eq!(envs(Some(map), Some(cli.clone())), (Some(map.display().to_string()), Some(cli.display().to_string())));
}

/// The stand-ins' arc-unpack is the program the install runs in, and only arc-unpack.exe or
/// the window: never an arc-unpack.exe next to the window (as one planted in Downloads), and
/// none for a program by another name, also a renamed copy of the window.
#[test]
fn standins_run_only_the_program_the_install_runs_in() {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| {
        let p = dir.path().join(name);
        std::fs::write(&p, b"MZ").unwrap();
        p
    };
    // The window, with an arc-unpack.exe and a renamed window next to it.
    let (gui, beside, renamed) = (file("arc-unpack-gui.exe"), file("arc-unpack.exe"), file("arc-unpack-gui (1).exe"));
    assert_eq!(cli_exe_for(gui.clone()), Some(gui), "the window gives itself, never the arc-unpack.exe beside it");
    let upper = dir.path().join("ARC-UNPACK-GUI.EXE");
    assert_eq!(cli_exe_for(upper.clone()), Some(upper));
    // arc-unpack.exe itself, when the install runs in it.
    assert_eq!(cli_exe_for(beside.clone()), Some(beside));
    assert_eq!(cli_exe_for(renamed), None);
    assert_eq!(cli_exe_for(dir.path().join("x.exe")), None);
}

/// With /D, cmd runs the steps' lines as before, quotes and all (`cmd /?`: the line after
/// /C is read the same way whatever switches come before it).
#[cfg(windows)]
#[test]
fn cmd_lines_run_as_before_with_d() {
    let dir = tempfile::tempdir().unwrap();
    let ab = dir.path().join("a b");
    std::fs::create_dir(&ab).unwrap();
    let bat = ab.join("x y.bat");
    std::fs::write(&bat, "@>\"%~dp0out.txt\" echo 1=%1 2=%2\r\n").unwrap();
    std::fs::write(ab.join("t1.txt"), "hello").unwrap();
    std::fs::write(ab.join("t2.txt"), " world").unwrap();
    let run = |program: &Path, args: &str| {
        let (exe, line) = exec_line(program, args);
        let mut c = std::process::Command::new(exe);
        raw_arg(&mut c, &line);
        assert!(c.current_dir(&ab).status().unwrap().success(), "{line}");
    };
    run(&bat, r#" one "two words""#);
    assert_eq!(std::fs::read_to_string(ab.join("out.txt")).unwrap().trim_end(), r#"1=one 2="two words""#);
    let cmd = crate::sysdirs::windows().join("System32").join("cmd.exe");
    run(&cmd, r#" /C "copy /b t1.txt+t2.txt t3.txt""#);
    assert_eq!(std::fs::read_to_string(ab.join("t3.txt")).unwrap(), "hello world");
    run(&cmd, r#" /C copy /b t1.txt+t2.txt t4.txt&&del t1.txt"#);
    assert_eq!(std::fs::read_to_string(ab.join("t4.txt")).unwrap(), "hello world");
    assert!(!ab.join("t1.txt").exists());
}

/// Set (to the test's folder) in the run of this test program that
/// `steps_take_no_comspec_from_the_environment` starts, with ComSpec naming a program
/// planted there.
#[cfg(windows)]
const COMSPEC_INNER: &str = "ARC_UNPACK_TEST_COMSPEC_INNER";

/// A batch step's FOR /F command and pipe run in Windows' cmd.exe when the environment names
/// another program as ComSpec (a copy of hostname.exe here, which answers neither): a cmd.exe
/// started as before takes it for both, a step's doesn't, nor one started as before once
/// `use_windows_comspec` has given this process Windows' ComSpec.
#[cfg(windows)]
#[test]
fn steps_take_no_comspec_from_the_environment() {
    use std::process::Command;
    let out = |c: &mut Command| String::from_utf8_lossy(&c.output().unwrap().stdout).into_owned();
    if let Some(dir) = std::env::var_os(COMSPEC_INNER).map(PathBuf::from) {
        let bat = dir.join("t.bat");
        let before = || {
            let (exe, line) = exec_line(&bat, "");
            let mut c = Command::new(exe);
            raw_arg(&mut c, &line);
            out(&mut c)
        };
        let both = |text: &str| text.contains("got-forf-ok") && text.contains("pipe-ok");
        let was = before();
        assert!(!was.contains("forf-ok") && !was.contains("pipe-ok"), "cmd didn't take the planted ComSpec: the test shows nothing ({was})");
        let step = out(&mut step_command(&bat, ""));
        assert!(both(&step), "{step}");
        crate::sysdirs::use_windows_comspec();
        assert!(crate::sysdirs::is_cmd(Path::new(&std::env::var_os("ComSpec").unwrap())));
        let now = before();
        assert!(both(&now), "{now}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let planted = dir.path().join("planted.exe");
    std::fs::copy(crate::sysdirs::system32().join("hostname.exe"), &planted).unwrap();
    let bat = "@echo off\r\nfor /f \"delims=\" %%a in ('echo forf-ok') do echo got-%%a\r\necho pipe-ok | findstr pipe\r\n";
    std::fs::write(dir.path().join("t.bat"), bat).unwrap();
    let run = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "install::tests::steps_take_no_comspec_from_the_environment", "--test-threads", "1"])
        .env(COMSPEC_INNER, dir.path())
        .env("ComSpec", &planted)
        .output()
        .unwrap();
    let all = format!("{}{}", String::from_utf8_lossy(&run.stdout), String::from_utf8_lossy(&run.stderr));
    assert!(run.status.success() && all.contains("1 passed"), "{all}");
}

#[test]
fn setup_file_languages() {
    assert!(english_or_neutral(""));
    assert!(english_or_neutral("en"));
    assert!(english_or_neutral("russian or english"));
    assert!(!english_or_neutral("russian"));
    assert!(!english_or_neutral("de"));
}

#[test]
fn tool_paths_from_config() {
    let cfg: Config = toml::from_str(
        "[methods.xt]\ncmd = 'xtool3\\xtool.exe decode -t100p - -'\n[methods.p]\ncmd = 'precomp.exe -r'\n",
    )
    .unwrap();
    let t = referenced_tool_paths(&cfg);
    assert!(t.contains("xtool3/xtool.exe"));
    assert_eq!(t.len(), 1);
}

#[test]
fn benign_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let fart = dir.path().join("fart.exe");
    assert!(benign_exit(&fart, 8), "fart: 8 replacements");
    assert!(benign_exit(&fart, 0));
    assert!(!benign_exit(&fart, -2), "fart: an error");
    // A bat that deleted itself; one that is still there failed for real.
    let gone = dir.path().join("build01.bat");
    assert!(benign_exit(&gone, 1));
    assert!(!benign_exit(&gone, 2));
    let kept = dir.path().join("build02.bat");
    std::fs::write(&kept, "@echo off").unwrap();
    assert!(!benign_exit(&kept, 1));
    assert!(!benign_exit(&dir.path().join("x5.exe"), 2));
}

#[test]
fn fitgirl_batch_files_dont_touch_the_codec_config() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("Run").join("tmp");
    let work = tmp.join("work");
    let app = dir.path().join("Game");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&app).unwrap();
    let t = tmp.display().to_string();
    // Shapes of the saved bats and lists, after FitGirl's fart.exe put the real {tmp} in.
    let bat = work.join("build01.bat");
    std::fs::write(
        &bat,
        format!("\"{t}\\work\\run.exe\" \" \" http://bit.ly/fitgirl-repacks-new-list \"{t}\\work\\fitgirl01.txt\" 0\r\ndel \"{t}\\work\\fitgirl01.txt\"\r\ndel \"{t}\\work\\build01.bat\""),
    )
    .unwrap();
    let list = work.join("fitgirl01.txt");
    // Cricket 19, and The Sims 3 (whose files are named like 160-1-ini.ini).
    std::fs::write(
        &list,
        format!(
            "cmd /c \"\"{t}\\work\\fgpack.exe\" e 22.fgpack 22.fgpack_ >nul 2>&1&&del 22.fgpack&&\"{t}\\work\\x5.exe\" 22.fgpack_ 22.fgpack.x5 22.fgpack\"\r\ncmd /c \"\"{t}\\work\\fgpack.exe\" c 160-1-ini.ini 160-1-ini.ini_ \"c1\" nul nul&&move 160-1-ini.ini_ 160-1-ini.ini\"\r\n"
        ),
    )
    .unwrap();
    assert!(!batch_touches(&bat, &app, "arc.ini", &tmp));
    assert!(!batch_touches(&bat, &app, "ini.ini", &tmp), "names are whole words");
    assert!(batch_touches(&bat, &app, "160-1-ini.ini", &tmp), "a name in the list");
    // Run in {tmp} itself: its relative names could be anything there.
    assert!(batch_touches(&bat, &tmp, "arc.ini", &tmp));
    assert!(!batch_touches(&bat, &work, "arc.ini", &tmp));

    let touching = |body: String| {
        let b = work.join("build02.bat");
        std::fs::write(&b, body).unwrap();
        batch_touches(&b, &app, "arc.ini", &tmp)
    };
    assert!(touching(format!("copy x \"{t}\\arc.ini\"")), "the config itself");
    assert!(touching("copy x arc.ini".into()), "the config by name");
    assert!(!touching("copy x xarc.ini".into()), "another name that ends like it");
    assert!(touching(format!("del \"{t}\\cls-srep.dll\"")), "a codec in {{tmp}}");
    assert!(touching("call other.bat".into()), "another batch file");
    assert!(touching(format!("\"{t}\\work\\run.exe\" \" \" url \"{t}\\work\\missing.txt\" 0")), "an unreadable list");
    assert!(batch_touches(&work.join("none.bat"), &app, "arc.ini", &tmp), "an unreadable bat");
}

#[test]
fn command_words() {
    assert_eq!(cmd_words(r#""C:\t\run.exe" " " http://x "C:\t\l.txt" 0"#), [r"C:\t\run.exe", " ", "http://x", r"C:\t\l.txt", "0"]);
    assert!(has_word("del arc.ini\r\n", "arc.ini") && has_word(r"x\arc.ini", "arc.ini") && !has_word("xarc.ini", "arc.ini") && !has_word("arc.ini_", "arc.ini"));
}

#[test]
fn and_chains_and_paths() {
    assert_eq!(split_and_and(r#"C:\t\nz.exe d9 a.unp a.hif9 a.raw&&del a.unp"#), Some(vec![r"C:\t\nz.exe d9 a.unp a.hif9 a.raw", "del a.unp"]));
    assert_eq!(split_and_and(r#""C:\a & b\x.exe" in out"#), Some(vec![r#""C:\a & b\x.exe" in out"#]), "& inside quotes");
    assert_eq!(split_and_and("a & b"), None, "a lone & is not a chain");
    assert_eq!(split_and_and("a&&"), None);
    assert_eq!(path_key(Path::new(r"C:\Games\X\..\Y\File.TXT\")).as_deref(), Some(r"c:\games\y\file.txt"));
    assert_eq!(path_key(Path::new(r"C:\ſ.dat")), path_key(Path::new(r"C:\S.DAT")), "one name to NTFS");
    let a = r"c:\g\inner_";
    assert!(meets(a, r"c:\g\inner_\00000137.raw"), "a file inside a folder another step removes");
    assert!(meets(r"c:\g\inner_\00000137.raw", a));
    assert!(meets(a, r"c:\g\inner_"));
    assert!(!meets(a, r"c:\g\inner_2") && !meets(a, r"c:\g\inner"));
}

/// The tool kinds of the overlap tests: nz.exe (raw2hif, one mode word), x.exe (xdelta3)
/// and x5.exe (hpatchz) in `C:\Run\tmp` (x.exe also in a {tmp} with a space), and
/// builder.exe.
fn test_kind(tool: &Path) -> Option<ToolKind> {
    match tool.to_string_lossy().to_ascii_lowercase().as_str() {
        r"c:\run\tmp\nz.exe" => Some(ToolKind::Named(1, Memory::Files)),
        r"c:\run\tmp\x.exe" | r"c:\users\john smith\run\tmp\x.exe" => Some(ToolKind::Named(0, Memory::Xdelta3)),
        r"c:\run\tmp\x5.exe" => Some(ToolKind::Named(0, Memory::Hpatchz)),
        r"c:\run\tmp\x2.exe" | r"c:\run\tmp\fsb.exe" | r"c:\run\tmp\cls-precomp.dll" => Some(ToolKind::Named(0, Memory::Files)),
        r"c:\run\tmp\_redist\builder.exe" => Some(ToolKind::MapListed),
        r"c:\run\tmp\work\fgpack2.exe" => Some(ToolKind::InfListed),
        _ => None,
    }
}

#[test]
fn steps_beside_others_fit_in_memory() {
    const GIB: u64 = 1 << 30;
    let tmp = tempfile::tempdir().unwrap();
    let long = std::fs::canonicalize(tmp.path()).unwrap();
    let dir = PathBuf::from(long.to_string_lossy().trim_start_matches(r"\\?\"));
    let d = dir.to_string_lossy().into_owned();
    // Beast of Reincarnation's x5 steps: a 2 GB cache each, the diffs not compressed (as
    // Far Cry 3's cze.fgpack.x5 starts).
    std::fs::write(dir.join("p1.ucas.x5"), b"HDIFF13&\0\x81\xda\xd1\x88\x5e").unwrap();
    let beast = touches(CMD, r" /C C:\Run\tmp\x5.exe -s-2g p1.ucas p1.ucas.x5 p1.ucas_&&del p1.ucas p1.ucas.x5&&move p1.ucas_ p1.ucas", &d).unwrap();
    assert_eq!(beast.memory, [Need::Hpatchz { cache: 2 * GIB, old: None, diff: dir.join("p1.ucas.x5") }]);
    assert_eq!(step_need(&beast.memory), Some(2 * GIB + STEP_FLOOR));
    // 128m without -s-N; -m loads the old file whole; a compressed diff, or none, isn't told.
    std::fs::write(dir.join("old"), vec![0u8; 3000]).unwrap();
    let x5 = |args: &str| step_need(&touches(r"C:\Run\tmp\x5.exe", args, &d).unwrap().memory);
    assert_eq!(x5(" old p1.ucas.x5 new"), Some(128 * MIB + STEP_FLOOR));
    assert_eq!(x5(" -s-256m old p1.ucas.x5 new"), Some(256 * MIB + STEP_FLOOR));
    assert_eq!(x5(" -s-512k old p1.ucas.x5 new"), Some(512 * 1024 + STEP_FLOOR));
    assert_eq!(x5(" -m old p1.ucas.x5 new"), Some(3000 + STEP_FLOOR));
    std::fs::write(dir.join("z.x5"), b"HDIFF13&lzma\0").unwrap();
    for args in [" old z.x5 new", " old none.x5 new", " -s-1x old p1.ucas.x5 new", " -o old p1.ucas.x5 new", " old p1.ucas.x5"] {
        assert_eq!(x5(args), None, "{args}");
    }
    // xdelta3: its source window (-B, 64 MiB by default, rounded up to a power of two) and
    // 4 × 16 MiB for its target window, when its delta's header says that is all; an encode
    // or another switch isn't told.
    std::fs::write(dir.join("delta"), b"\xD6\xC3\xC4\x00\x00").unwrap();
    let x = |args: &str| step_need(&touches(r"C:\Run\tmp\x.exe", args, &d).unwrap().memory);
    assert_eq!(x(" -v -f -d -s src delta out"), Some(128 * MIB + STEP_FLOOR));
    assert_eq!(x(" -f -d -B 1048576 -s src delta out"), Some(MIB + 64 * MIB + STEP_FLOOR));
    assert_eq!(x(" -f -d -B2097152 -s src delta out"), Some(2 * MIB + 64 * MIB + STEP_FLOOR));
    assert_eq!(x(" -f -d -B 600000000 -s src delta out"), Some(GIB + 64 * MIB + STEP_FLOOR));
    assert_eq!(x(" -e -s src new delta"), None);
    assert_eq!(x(" -f -d -B 64m -s src delta out"), None);
    assert_eq!(x(" -f -d -s"), None, "no source");
    // An LZMA secondary compressor (its decoders' dictionaries aren't told), a delta that
    // isn't there: not told. djw and fgk are.
    std::fs::write(dir.join("lzma.x"), b"\xD6\xC3\xC4\x00\x01\x02").unwrap();
    std::fs::write(dir.join("djw.x"), b"\xD6\xC3\xC4\x00\x05\x01").unwrap();
    assert_eq!(x(" -f -d -s src lzma.x out"), None);
    assert_eq!(x(" -f -d -s src none.x out"), None);
    assert_eq!(x(" -f -d -s src djw.x out"), Some(128 * MIB + STEP_FLOOR));
    assert!(vcdiff_told(b"\xD6\xC3\xC4\x00\x00") && vcdiff_told(b"\xD6\xC3\xC4\x00\x01\x10"));
    assert!(!vcdiff_told(b"\xD6\xC3\xC4\x00\x01\x07"), "a secondary id xdelta3 doesn't offer");
    assert!(!vcdiff_told(b"\xD6\xC3\xC4\x00\x01"), "cut short");
    assert!(!vcdiff_told(b"\xD6\xC3\xC4\x00") && !vcdiff_told(b"\x1f\x8b\x08\x00\x00") && !vcdiff_told(b""));
    // A tool with no memory option: its floor and twice its files that are there.
    std::fs::write(dir.join("a.unp"), vec![0u8; 1000]).unwrap();
    let nz = touches(CMD, r" /C C:\Run\tmp\nz.exe d9 a.unp a.hif9 a.raw&&del a.unp", &d).unwrap();
    assert_eq!(step_need(&nz.memory), Some(TOOL_FLOOR + 2000 + STEP_FLOOR));
    // LzmaAlone: e with its dictionary; d isn't told.
    assert_eq!(tool_need(Memory::Lzma, &["e".into(), "-d19".into(), "a".into(), "b".into()], 1, &dir), Need::Bytes(12 << 19, vec![]));
    assert_eq!(tool_need(Memory::Lzma, &["e".into(), "a".into(), "b".into()], 1, &dir), Need::Bytes(12 << 24, vec![]));
    assert_eq!(tool_need(Memory::Lzma, &["d".into(), "a".into(), "b".into()], 1, &dir), Need::Unknown);
    assert_eq!(tool_need(Memory::Lzma, &["e".into(), "-d31".into(), "a".into(), "b".into()], 1, &dir), Need::Unknown);
    // Its switches in any case (-D27 is -d27); only those whose memory is known: -f86 (the
    // whole file in memory), -si, -so or any other isn't told.
    let lz = |w: &[&str]| tool_need(Memory::Lzma, &w.iter().map(|s| s.to_string()).collect::<Vec<_>>(), 1, &dir);
    assert_eq!(lz(&["e", "-D27", "a", "b"]), Need::Bytes(12 << 27, vec![]));
    let known = ["e", "-d20", "-mfbt4", "-MFHC4", "-mfbt2", "-fb273", "-mc32", "-lc3", "-LP0", "-pb2", "-a1", "-mt2", "-eos", "-EOS", "a", "b"];
    assert_eq!(lz(&known), Need::Bytes(12 << 20, vec![]));
    for sw in ["-f86", "-F86", "-si", "-SO", "-mfbt5", "-mm", "-x9", "-e", "-", "-lzma2", "-d", "-D"] {
        assert_eq!(lz(&["e", sw, "a", "b"]), Need::Unknown, "{sw}");
    }
    // A chain takes the most of its tools; builtins and builder.exe only the floor.
    assert_eq!(step_need(&[Need::Bytes(5, vec![]), Need::Bytes(9, vec![])]), Some(9 + STEP_FLOOR));
    assert_eq!(step_need(&[Need::Bytes(5, vec![]), Need::Unknown]), None);
    assert_eq!(step_need(&touches(CMD, " /C del a.unp", &d).unwrap().memory), Some(STEP_FLOOR));

    // This PC (31.8 GB, 19.7 GB free): of Beast's 12 steps, the first starts alone and six
    // more beside it, whatever they took so far; then they would leave the reserve free.
    let (total, free, commit, each) = (31_800 * MIB, 19_700 * MIB, 40 * GIB, 2 * GIB + STEP_FLOOR);
    let running = (0..12u64).take_while(|&k| k == 0 || fits(free, commit, total, each, k * each)).count();
    assert_eq!(running, 7);
    // Once they took it, what they took counts twice: four then keep a fifth waiting.
    assert!(fits(free - 3 * each, commit, total, each, 3 * each));
    assert!(!fits(free - 4 * each, commit, total, each, 4 * each));
    // A 16 GB PC with 8 GB free: two at once. Short of commit (a small page file): none
    // beside. Not told: none beside, and none beside it.
    let running = (0..12u64).take_while(|&k| k == 0 || fits(8 * GIB, commit, 16 * GIB, each, k * each)).count();
    assert_eq!(running, 2);
    assert!(!fits(free, 3 * GIB, total, each, each));
    assert!(!fits(free, commit, total, u64::MAX, each) && !fits(free, commit, total, each, u64::MAX));
    // FS17's 217 nz.exe steps (small files): one per CPU.
    let nz_each = TOOL_FLOOR + STEP_FLOOR + 2 * 20 * MIB;
    assert!(fits(free, commit, total, nz_each, 31 * nz_each));
}

#[test]
fn steps_beside_others_fit_on_the_disk() {
    const GIB: u64 = 1 << 30;
    let tmp = tempfile::tempdir().unwrap();
    let long = std::fs::canonicalize(tmp.path()).unwrap();
    let dir = PathBuf::from(long.to_string_lossy().trim_start_matches(r"\\?\"));
    let d = dir.to_string_lossy().into_owned();
    let write = |name: &str, len: usize| std::fs::write(dir.join(name), vec![0u8; len]).unwrap();
    let disk = |program: &str, args: &str| disk_bytes(&touches(program, args, &d).unwrap().disk, &mut |p: &Path| crate::guard::volume_of(p));
    // Batman: Arkham City's xdelta3 steps write about their source and delta (X.usm); the
    // dels after write nothing.
    write("X.mpg", 3000);
    write("X.usm.x", 500);
    let batman = r#" /C C:\Run\tmp\x.exe -f -d -s "X.mpg" "X.usm.x" "X.usm"&&del "X.mpg"&&del "X.usm.x""#;
    assert_eq!(disk(CMD, batman), Some(3500));
    // An output that is there already counts too (-f writes over it).
    write("X.usm", 100);
    assert_eq!(disk(CMD, batman), Some(3600));
    // hpatchz: the new file's size from its diff's header, else the old file and the diff
    // together. Beast of Reincarnation's chain: its move within the folder writes nothing.
    write("old", 3000);
    std::fs::write(dir.join("p.x5"), b"HDIFF13&lzma\0\x82\x01\x96\x30").unwrap();
    assert_eq!(disk(r"C:\Run\tmp\x5.exe", " -s-2g old p.x5 new"), Some(257));
    std::fs::write(dir.join("q.x5"), b"HDIFF19&").unwrap();
    assert_eq!(disk(r"C:\Run\tmp\x5.exe", " old q.x5 new"), Some(3008));
    std::fs::write(dir.join("p1.ucas.x5"), b"HDIFF13&\0\x81\xda\xd1\x88\x5e").unwrap();
    let beast = r" /C C:\Run\tmp\x5.exe -s-2g p1.ucas p1.ucas.x5 p1.ucas_&&del p1.ucas p1.ucas.x5&&move p1.ucas_ p1.ucas";
    assert_eq!(disk(CMD, beast), Some(458_507_358));
    assert_eq!(hdiff_new_size(b"HDIFF13&\0\x05"), Some(5));
    assert_eq!(hdiff_new_size(b"HDIFF13&lzma\0\x81"), None, "cut short");
    assert_eq!(hdiff_new_size(b"HDIFF13&lzma"), None);
    assert_eq!(hdiff_new_size(b"HDIFFSF20&\0\x05"), None);
    // builder.exe: its map's largest offset, the biggest file listed there and X.sml (the
    // files lie at their offsets with X.sml's bytes between them: here a.dat, 5 of o.sml's
    // bytes, b.dat and its last 5, 310 bytes). An empty file at the same offset counts no
    // more; a listed file that isn't there isn't looked at.
    let mut map = 4u32.to_le_bytes().to_vec();
    for (f, at) in [("a.dat", 0u64), ("gone.dat", 50), ("e.dat", 105), ("b.dat", 105)] {
        map.extend(f.as_bytes());
        map.push(0);
        map.extend(at.to_le_bytes());
    }
    std::fs::write(dir.join("o.map"), map).unwrap();
    write("a.dat", 100);
    write("e.dat", 0);
    write("b.dat", 200);
    write("o.sml", 10);
    assert_eq!(disk(CMD, r" /C C:\Run\tmp\_Redist\builder.exe o&&del o.map&&del o.sml"), Some(105 + 200 + 10));
    // copy: its sources (a+b's parts, the files a name* wildcard finds); del, ren, rd, md and
    // a move within the volume: nothing.
    write("037-1", 1000);
    write("037-2", 2000);
    write("038-1", 4000);
    assert_eq!(disk(CMD, r#" /C "copy /b nul+037-* 037.fgp&&del 037-*""#), Some(3000));
    assert_eq!(disk(CMD, " /C copy /b a.dat+b.dat c.dat"), Some(300));
    assert_eq!(disk(CMD, " /C copy /y a.dat c.dat"), Some(100));
    assert_eq!(disk(CMD, " /C del a.dat&&ren b.dat e.dat&&rd /q /s sub&&md sub2&&move old f.dat"), Some(0));
    // A tool with no memory option: its named files.
    assert_eq!(disk(CMD, r" /C C:\Run\tmp\nz.exe d9 a.dat b.dat a.raw&&del a.dat"), Some(300));
    // Not told: a tool whose memory isn't told, LzmaAlone's d, a switch that may make a
    // tool's output bigger (lz4's -d; its -12 compresses).
    let none: [String; 0] = [];
    assert_eq!(tool_disk(Memory::Unknown, &none, 0, &dir), Disk::Unknown);
    let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(tool_disk(Memory::Lzma, &words(&["d", "a", "b"]), 1, &dir), Disk::Unknown);
    assert_eq!(tool_disk(Memory::Lzma, &words(&["e", "a.dat", "b"]), 1, &dir), Disk::Files(vec![dir.join("a.dat"), dir.join("b")]));
    assert_eq!(tool_disk(Memory::Files, &words(&["-d", "a", "b"]), 0, &dir), Disk::Unknown);
    assert_eq!(tool_disk(Memory::Files, &words(&["-12", "a", "b"]), 0, &dir), Disk::Files(vec![dir.join("a"), dir.join("b")]));
    assert_eq!(disk_bytes(&[Disk::Files(vec![dir.join("a.dat")]), Disk::Unknown], &mut |p: &Path| crate::guard::volume_of(p)), None);
    // A move counts its file only to another volume, told by folder (asked of the caller,
    // which asks each once): the file's, and the folder it goes into, `to` itself when that
    // is a folder.
    let mv = |from: &str, to: PathBuf| vec![Disk::Move { from: dir.join(from), to }];
    let mut asked: Vec<PathBuf> = Vec::new();
    let same = disk_bytes(
        &mv("a.dat", dir.join("f.dat")),
        &mut |p: &Path| {
            asked.push(p.to_path_buf());
            Some("C:".to_string())
        },
    );
    assert_eq!(same, Some(0));
    assert_eq!(asked, [dir.clone(), dir.clone()]);
    std::fs::create_dir_all(dir.join("sub3")).unwrap();
    let other = |p: &Path| Some((if p == dir.as_path() { "C:" } else { "D:" }).to_string());
    assert_eq!(disk_bytes(&mv("a.dat", dir.join("sub3")), &mut |p: &Path| other(p)), Some(100));
    assert_eq!(disk_bytes(&mv("a.dat", dir.join("sub3").join("g.dat")), &mut |p: &Path| other(p)), Some(100));
    assert_eq!(disk_bytes(&mv("a.dat", dir.join("h.dat")), &mut |p: &Path| other(p)), Some(0));
    assert_eq!(disk_bytes(&mv("a.dat", dir.join("h.dat")), &mut |_: &Path| None::<String>), Some(100), "volumes not told");

    // The gate. Batman's steps of 700 MB each on a disk with 1.5 GB to spare beyond what
    // the archives unpacked: one at a time, as before b53fdfb; with 100 GB free, all side by
    // side (up to one per CPU).
    let (c, each) = (Some("C:"), 700 * MIB);
    let running = |free: u64| (0..41usize).take_while(|&k| k == 0 || disk_room(Some(free), 0, c, each, std::iter::repeat_n((c, each), k))).count();
    assert_eq!(running(1_500 * MIB), 1);
    assert_eq!(running(100 * GIB), 41);
    // What steps in flight may write counts on top of what is free now.
    assert!(disk_room(Some(GIB + 2 * each), 0, c, each, [(c, each)]));
    assert!(!disk_room(Some(GIB + 2 * each - 1), 0, c, each, [(c, each)]));
    // So does what early extractions may still write: 100 GB free with 99 GB of archives
    // still to unpack is 1 GB to spare.
    assert!(!disk_room(Some(100 * GIB), 99 * GIB, c, each, [(c, each)]));
    assert!(disk_room(Some(100 * GIB), 90 * GIB, c, each, [(c, each)]));
    // An early extraction counts what it unpacks to less the files it wrote in full (free
    // space shows those already); one whose archive couldn't be opened counts nothing
    // until it starts, and all while it runs.
    assert_eq!(early_left(Some(20 * GIB), true, 12 * GIB), 8 * GIB);
    assert_eq!(early_left(Some(20 * GIB), false, 0), 20 * GIB);
    assert_eq!(early_left(Some(5), true, 9), 0);
    assert_eq!(early_left(None, false, 0), 0);
    assert_eq!(early_left(None, true, 0), u64::MAX);
    // Nothing in flight on its volume: it starts, whatever it and early extractions may
    // write, as before; so does a step when free space isn't told.
    assert!(disk_room(Some(0), u64::MAX, c, u64::MAX, []));
    assert!(disk_room(None, u64::MAX, c, u64::MAX, [(c, u64::MAX)]));
    // Not told what it writes: not beside others there, and none beside it.
    assert!(!disk_room(Some(100 * GIB), 0, c, u64::MAX, [(c, 0)]));
    assert!(!disk_room(Some(100 * GIB), 0, c, 0, [(c, u64::MAX)]));
    // Steps on another volume don't count; one whose volume isn't told counts on all.
    let dv = Some("D:");
    assert!(disk_room(Some(1_500 * MIB), 0, dv, each, [(c, 50 * GIB)]));
    assert!(!disk_room(Some(1_500 * MIB), 0, dv, each, [(None, each)]));
    assert!(!disk_room(Some(1_500 * MIB), 0, None, each, [(c, each)]));
}

#[test]
fn one_step_with_big_files_at_a_time_on_a_spinning_disk() {
    // A step's files over 256 MiB (or not told) on a disk that spins make it heavy; whether
    // the disk spins is asked only then.
    assert!(heavy_step(BIG_FILES + 1, || true) && heavy_step(u64::MAX, || true));
    assert!(!heavy_step(BIG_FILES + 1, || false), "an SSD, or a disk that doesn't say");
    assert!(!heavy_step(BIG_FILES, || panic!("asked for a small step")));
    assert!(!heavy_step(20 * MIB, || panic!("asked for a small step")), "FS17's nz steps");
    // Beast of Reincarnation's x5 steps on a spinning disk: one at a time, as before b53fdfb.
    let (c, d) = (Some("C:"), Some("D:"));
    assert!(!seek_room(true, c, [(c, true)]));
    assert!(!seek_room(true, c, [(c, false), (c, true)]));
    // Small-file steps run beside a heavy one and beside each other, and a heavy one beside
    // small ones.
    assert!(seek_room(false, c, [(c, true)]));
    assert!(seek_room(false, c, [(c, false), (c, false)]));
    assert!(seek_room(true, c, [(c, false), (c, false)]));
    // A heavy one on another disk, or nothing in flight: it starts.
    assert!(seek_room(true, c, [(d, true)]));
    assert!(seek_room(true, c, []));
}

#[test]
fn builder_steps_read_what_their_maps_list() {
    let tmp = tempfile::tempdir().unwrap();
    // (Its long name: the steps' keys spell out short names, `key` below doesn't.)
    let long = std::fs::canonicalize(tmp.path()).unwrap();
    let dir = PathBuf::from(long.to_string_lossy().trim_start_matches(r"\\?\"));
    let map = |name: &str, files: &[&str]| {
        let mut b = (files.len() as u32).to_le_bytes().to_vec();
        for (i, f) in files.iter().enumerate() {
            b.extend(f.as_bytes());
            b.push(0);
            b.extend((i as u64 * 100).to_le_bytes());
        }
        std::fs::write(dir.join(format!("{name}.map")), b).unwrap();
    };
    // Sniper Elite 3: 278.asr.map lists files of 031, 188 and 249 (with Windows' trailing
    // space), 277.asr.map also 031's.
    map("278.asr", &["249\\FAAN_chunk\\.84.dat ", "188\\a.dat", "031\\shared.dat", "278\\b.dat"]);
    map("277.asr", &["031\\shared.dat", "277\\c.dat"]);
    map("249.asr", &["249\\FAAN_chunk\\.84.dat "]);
    let d = dir.to_string_lossy().into_owned();
    let builder = r"C:\Run\tmp\_Redist\builder.exe";
    let step = |n: &str| touches(CMD, &format!(r" /C {builder} {n}.asr&&del {n}.asr.map&&del {n}.asr.sml&&rd /q /s {n}"), &d).unwrap();
    let (s278, s277, s249) = (step("278"), step("277"), step("249"));
    let key = |rel: &str| path_key(&dir.join(rel)).unwrap();
    assert!(s278.reads.contains(&key(r"249\FAAN_chunk\.84.dat")) && s278.reads.contains(&key(r"031\shared.dat")));
    assert!(s278.reads.contains(&key("278.asr.map")) && s278.reads.contains(&key("278.asr.sml")));
    assert_eq!(s278.settled, [r"c:\run\tmp\_redist\builder.exe".to_string(), key("278.asr.map")]);
    assert!(s278.writes.contains(&key("278.asr")));
    // Two builders reading the same file run at once; the step that deletes a folder
    // whose files an earlier builder reads waits for it.
    assert_eq!(s278.conflict(&s277), None);
    assert_eq!(s278.conflict(&s249).as_deref(), Some(key(r"249\FAAN_chunk\.84.dat").as_str()));
    // Run directly too (step 1: `builder.exe QuickSFV.zip` in _Redist).
    map("QuickSFV.zip", &["QuickSFV.EXE"]);
    let quick = touches(builder, " QuickSFV.zip", &d).unwrap();
    assert!(quick.reads.contains(&key("QuickSFV.EXE")) && quick.writes == [key("QuickSFV.zip")]);
    // No map, or one builder doesn't read as such, or another shape: it runs alone.
    assert!(touches(CMD, &format!(r" /C {builder} 999.asr"), &d).unwrap_err().starts_with("reading "));
    std::fs::write(dir.join("bad.asr.map"), b"\x05\x00\x00\x00x").unwrap();
    assert!(touches(CMD, &format!(r" /C {builder} bad.asr"), &d).unwrap_err().ends_with("isn't a map builder.exe reads as such"));
    assert!(touches(CMD, &format!(r" /C {builder} 278.asr 277.asr"), &d).is_err());
    // A step in flight that may still change the map (a copy over it, or deleting its
    // folder) sends the builder step to run alone; one that only reads it doesn't.
    let over = touches(CMD, " /C copy /y new.map 278.asr.map", &d).unwrap();
    let rd = touches(CMD, &format!(r" /C rd /q /s {d}"), r"C:\").unwrap();
    assert_eq!(settled_beside(&s278, [(7, &over)]).unwrap_err(), "step 7 may still change 278.asr.map, which tells what this step touches");
    assert!(settled_beside(&s278, [(3, &s277), (8, &rd)]).unwrap_err().starts_with("step 8 "));
    assert_eq!(settled_beside(&s278, [(3, &s277), (4, &s249)]), Ok(()));
    assert_eq!(settled_beside(&s278, []), Ok(()));
    // So does a line that changes the map itself before its builder runs (it was told by the
    // old map); its own del of the map after the builder is fine (`step("278")` above).
    assert_eq!(
        touches(CMD, &format!(r" /C copy /y 278.asr.map2 278.asr.map&&{builder} 278.asr&&del 278.asr.map"), &d).unwrap_err(),
        "an earlier command of its line may change 278.asr.map, which tells what a later one touches"
    );
    assert!(touches(CMD, &format!(r" /C del 278*&&{builder} 278.asr"), &d).is_err(), "a wildcard that may delete the map");
    assert_eq!(path_key(Path::new(r"C:\a\.101.dat ")).as_deref(), Some(r"c:\a\.101.dat"));
    assert_eq!(path_key(Path::new(r"C:\a. \b")).as_deref(), Some(r"c:\a\b"));
    assert_eq!(path_key(Path::new(r"C:\a\...")), None);
}

fn touches(program: &str, args: &str, dir: &str) -> Result<Touches, String> {
    step_touches(Path::new(program), args, Path::new(dir), &mut test_kind, &|_| false)
}

#[test]
fn cmd_quotes_as_cmd_strips_them() {
    let none = |_: &str| false;
    let all = |_: &str| true;
    let line = |l: &str, p: &dyn Fn(&str) -> bool| cmd_quoted_line(l, p);
    // AC4: two quotes, no special characters, whitespace inside, and no program by that
    // name: cmd strips them.
    assert_eq!(line(r#""del /f /q DataPC_extra_chr.forge""#, &none).unwrap(), "del /f /q DataPC_extra_chr.forge");
    // ... but were there a program called that, cmd would run it: the quotes stay, and the
    // line is as it is.
    assert_eq!(line(r#""del /f /q X.forge""#, &all).unwrap(), r#""del /f /q X.forge""#);
    assert_eq!(line(r#""C:\My Tools\x5.exe" a b c "#, &all).unwrap(), r#""C:\My Tools\x5.exe" a b c"#);
    assert_eq!(line(r#""C:\My Tools\x5.exe""#, &none).unwrap(), r"C:\My Tools\x5.exe");
    // Any of the other conditions failing strips them, program or not: a special
    // character between them (Sims 3), no whitespace between them, more than two quotes.
    assert_eq!(line(r#""copy /b nul+037-* 037.fgp&&del 037-*""#, &all).unwrap(), "copy /b nul+037-* 037.fgp&&del 037-*");
    assert_eq!(line(r#""C:\t\x5.exe" a b c"#, &all).unwrap(), r"C:\t\x5.exe a b c");
    // (The first and the last quote go; the text after the last stays.)
    assert_eq!(line(r#""C:\a b\x.exe" "in file" out"#, &all).unwrap(), r#"C:\a b\x.exe" "in file out"#);
    assert_eq!(line(r#""del x" y"#, &none).unwrap(), "del x y");
    assert_eq!(line(r#""del x"#, &none).unwrap(), "del x");
    // A line that doesn't start with a quote is as it is.
    assert_eq!(line(r#"C:\t\x.exe -d -s "a b" c&&del "a b""#, &all).unwrap(), r#"C:\t\x.exe -d -s "a b" c&&del "a b""#);
    // A quote after more spaces than the one after /C: not something to rely on.
    assert!(line(r#"  "del x""#, &none).is_err());
    assert_eq!(line(" del x ", &none).unwrap(), "del x");

    // In a step: AC4's quoted del is a builtin now, and meets only its own file.
    let dir = r"C:\ab\2-a";
    let del = touches(CMD, r#" /C "del /f /q DataPC_CaribbeanSea.forge""#, dir).unwrap();
    assert_eq!(del, Touches { writes: vec![r"c:\ab\2-a\datapc_caribbeansea.forge".into()], ..Default::default() });
    let x = touches(CMD, r" /C C:\Run\tmp\x.exe -v -f -d -s DataPC_extra_chr.forge2 DataPC_extra_chr.forge.x DataPC_extra_chr.forge", dir).unwrap();
    assert_eq!(del.conflict(&x), None);
    // A program named "del /f /q X.forge" is no tool known here.
    let quoted_program = step_touches(Path::new(CMD), r#" /C "del /f /q X.forge""#, Path::new(dir), &mut test_kind, &|_| true);
    assert!(quoted_program.unwrap_err().ends_with("X.forge isn't known to touch only the files it is given"));
    // A tool in a folder with a space, quoted ({tmp} of a user named so): cmd keeps the
    // quotes and runs it with its words, which run beside others as unquoted ones do.
    let spaced = r#" /C "C:\Users\John Smith\run\tmp\x.exe" -d -s a b c"#;
    let t = step_touches(Path::new(CMD), spaced, Path::new(dir), &mut test_kind, &|p| p == r"C:\Users\John Smith\run\tmp\x.exe").unwrap();
    assert_eq!((t.reads, t.writes), (vec![r"c:\users\john smith\run\tmp\x.exe".to_string()], vec![r"c:\ab\2-a\a".to_string(), r"c:\ab\2-a\b".into(), r"c:\ab\2-a\c".into()]));
    // (With no program there, cmd strips them, and runs C:\Users\John.)
    assert!(step_touches(Path::new(CMD), spaced, Path::new(dir), &mut test_kind, &|_| false).is_err());
}

#[test]
fn wildcards_meet_every_name_they_may_find() {
    // The Sims 3: each copy joins the parts of one file, then x5 patches it.
    let dir = r"C:\ab\9-a\temp2";
    let copy = |n: &str| touches(CMD, &format!(r#" /C "copy /b nul+{n}-* {n}.fgp&&del {n}-*""#), dir).unwrap();
    let x5 = |n: &str| touches(CMD, &format!(r" /C C:\Run\tmp\x.exe {n}.fgp {n}.package.x5 {n}.package&&del {n}.fgp&&del {n}.package.x5"), dir).unwrap();
    let c37 = copy("037");
    assert_eq!(c37.globs, [(r"c:\ab\9-a\temp2".to_string(), "037-".to_string()), (r"c:\ab\9-a\temp2".to_string(), "037-".to_string())]);
    assert_eq!(c37.writes, [r"c:\ab\9-a\temp2\037.fgp"]);
    // The patch waits for its copy; the next copy runs beside that patch.
    assert_eq!(c37.conflict(&x5("037")).as_deref(), Some(r"c:\ab\9-a\temp2\037.fgp"));
    assert_eq!(copy("038").conflict(&x5("037")), None);
    assert_eq!(copy("038").conflict(&c37), None);
    // Whatever makes, deletes or reads a name it may find meets it, before or after it in
    // the script: also through an 8.3 name (spaces and dots dropped) or any name that isn't
    // ASCII, and the folder itself or one around it.
    let step = |line: &str| touches(CMD, line, dir).unwrap();
    for line in [r" /C C:\Run\tmp\x.exe a 037-9 b", r" /C del 037-1", r" /C ren x 037-2", r#" /C del "0 37-x""#, r" /C del 037.-x", r" /C del 03ü7", r" /C rd /q /s ..\temp2", r" /C rd /q /s C:\ab"] {
        assert!(step(line).conflict(&c37).is_some(), "{line}");
    }
    assert_eq!(step(r" /C del 037x").conflict(&c37), None);
    assert_eq!(step(r" /C del 0370-1").conflict(&c37), None);
    assert_eq!(step(r" /C del ..\037-1").conflict(&c37), None, "another folder");
    assert_eq!(step(r" /C del sub\037-1").conflict(&c37), None, "a subfolder whose own name doesn't match");
    assert!(step(r" /C del 037-sub\x").conflict(&c37).is_some(), "inside a folder whose name matches");
    // Two wildcards in one folder meet when one prefix starts the other.
    assert!(step(r" /C del 03*").conflict(&c37).is_some());
    assert!(step(r" /C del sub\x*").conflict(&step(r" /C del s*")).is_some(), "a folder that matches");
    assert_eq!(step(r" /C del sub\x*").conflict(&step(r" /C del t*")), None);
    // Only name* in del and in copy's sources; nothing else with a wildcard runs beside.
    for line in [r" /C del *.fgp", r" /C del 037-?", r" /C del 037-*.dat", r" /C del a*b", r" /C del *", r" /C del \037-*", r" /C copy a 037-*", r" /C move 037-* x", r" /C rd 037-*", r" /C C:\Run\tmp\x.exe 037-* a b", r" /C del 0_*"] {
        assert!(touches(CMD, line, dir).is_err(), "{line}");
    }
    assert_eq!(step(r" /C del sub\037-*").globs, [(r"c:\ab\9-a\temp2\sub".to_string(), "037-".to_string())]);
    // copy or move with one name puts it here: the copy /b waits for the part it may find.
    let in_here = step(r" /C copy ..\parts\037-7");
    assert_eq!(in_here.writes, [r"c:\ab\9-a\parts\037-7", r"c:\ab\9-a\temp2\037-7"]);
    assert_eq!(in_here.settled, [r"c:\ab\9-a\parts\037-7"], "whether it is a folder");
    assert_eq!(in_here.conflict(&c37).as_deref(), Some(r"c:\ab\9-a\temp2\037-7"));
    assert!(step(r" /C move ..\parts\037-8").conflict(&c37).is_some());
    assert_eq!(step(r" /C move ..\parts\m1").writes, [r"c:\ab\9-a\parts\m1", r"c:\ab\9-a\temp2\m1"]);
    assert_eq!(step(r" /C copy /b ..\p\a+..\q\b").writes[3..], [r"c:\ab\9-a\temp2\a".to_string(), r"c:\ab\9-a\temp2\b".to_string()]);
    // Two names: the second is where it goes.
    assert_eq!(step(r" /C copy ..\parts\037-7 x").writes, [r"c:\ab\9-a\parts\037-7", r"c:\ab\9-a\temp2\x"]);
    // A folder copied so puts all its files here; a + of its own leaves the destination
    // to cmd; a name with no name part.
    // (In %TEMP%, which on GitHub's runners is C:\Users\RUNNER~1\...: that short name is
    // spelled out before the folder is looked at.)
    let tmp = tempfile::tempdir().unwrap();
    let folder = format!(r#" /C copy "{}""#, tmp.path().display());
    assert!(touches(CMD, &folder, dir).unwrap_err().contains("copies a folder's files"));
    for line in [r" /C copy a + b", r" /C copy a+ b", r" /C copy ..", r" /C move C:\"] {
        assert!(touches(CMD, line, dir).is_err(), "{line}");
    }
    assert!(may_match("037-1", "037-") && may_match("0 3 7 - 1", "037-") && may_match("é", "037-") && !may_match("037", "037-"));
    // NTFS's hashed short names: the first two characters, four hex digits, ~N. A prefix
    // whose third to sixth characters may be such digits may find any name starting with
    // its first two (FS17's 000000C3.hif9 may be 00A3F2~1.HIF); Sims 3's 037- may not.
    assert!(may_match("000000c3.hif9", "00a3") && may_match("000000c3.hif9", "00a3f2") && may_match("000000c3.hif9", "00f"));
    assert!(!may_match("000000c3.hif9", "00a3f2b") && !may_match("000000c3.hif9", "01a3") && !may_match("03abc", "037-") && !may_match("0x1", "0a"));
    let hif = r"C:\ab\2-a\inner_";
    let nz = touches(CMD, r" /C C:\Run\tmp\nz.exe d9 000000C3.unp 000000C3.hif9 000000C3.raw", hif).unwrap();
    assert!(touches(CMD, r" /C del 00a3*", hif).unwrap().conflict(&nz).is_some());
    assert!(touches(CMD, r" /C del 0000*", hif).unwrap().conflict(&touches(CMD, r" /C del 00a3*", hif).unwrap()).is_some(), "one file by two names");
    assert!(step(r" /C del 03ab*").conflict(&c37).is_some());
    assert_eq!(step(r" /C del 03xy*").conflict(&c37), None);
}

#[test]
fn stand_ins_count_while_they_are_there() {
    let dir = tempfile::tempdir().unwrap();
    let (program, tool, map) = (dir.path().join("arc-unpack-tool.exe"), dir.path().join("xx.exe"), dir.path().join("tool-standins.txt"));
    std::fs::write(&program, b"MZ stand-in").unwrap();
    std::fs::copy(&program, &tool).unwrap();
    std::fs::write(&map, format!("{}\txor\t{}\n", tool.display(), dir.path().join("orig").display())).unwrap();
    let with = Some((program.as_path(), map.as_path()));
    assert_eq!(tool_kind(&tool, with), Some(ToolKind::Named(0, Memory::Files)), "Xor 0.2's stand-in");
    assert_eq!(tool_kind(&tool, None), None);
    // Another program put where the stand-in was is told by itself.
    std::fs::write(&tool, b"MZ another tool").unwrap();
    assert_eq!(tool_kind(&tool, with), None);
    assert_eq!(tool_kind(&dir.path().join("gone.exe"), with), None);
}

#[test]
fn tools_are_told_once_per_file() {
    let dir = tempfile::tempdir().unwrap();
    let tool = dir.path().join("x.exe");
    std::fs::write(&tool, b"MZ xdelta3").unwrap();
    let (mut known, told) = (HashMap::new(), std::cell::Cell::new(0));
    let kind = |known: &mut HashMap<ToolFile, Option<ToolKind>>| {
        kind_once(known, &tool, |_| {
            told.set(told.get() + 1);
            Some(ToolKind::Named(0, Memory::Files))
        })
    };
    assert_eq!((kind(&mut known), kind(&mut known), told.get()), (Some(ToolKind::Named(0, Memory::Files)), Some(ToolKind::Named(0, Memory::Files)), 1));
    // Another program put at the same path (an archive unpacking over it) is told again.
    std::fs::write(&tool, b"MZ another program").unwrap();
    assert_eq!((kind(&mut known), told.get()), (Some(ToolKind::Named(0, Memory::Files)), 2));
    // Nothing there: no tool, and nothing told.
    std::fs::remove_file(&tool).unwrap();
    assert_eq!((kind(&mut known), told.get()), (None, 2));
}

#[test]
fn programs_cmd_may_find() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("my tool.exe"), b"MZ").unwrap();
    // As named, or with a PATHEXT extension, in the working folder.
    let nothing = |_: &str| false;
    assert!(cmd_may_find("my tool.exe", dir.path(), &nothing));
    assert!(cmd_may_find("my tool", dir.path(), &nothing));
    assert!(!cmd_may_find("del /f /q X.forge", dir.path(), &nothing));
    assert!(!cmd_may_find("other tool", dir.path(), &nothing));
    // One a step in flight may make counts too (its key as steps have it: with the short
    // names %TEMP% may have spelled out, `long_key`).
    let making = Touches { writes: vec![long_key(&dir.path().join("other tool.exe")).unwrap().0], ..Default::default() };
    assert!(cmd_may_find("other tool", dir.path(), &|k: &str| making.may_change(k)));
}

/// GetShortPathNameW's form of `p`: its short (8.3) names, where they were made.
#[cfg(windows)]
fn short_path_name(p: &Path) -> PathBuf {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut buf = vec![0u16; 1024];
    // SAFETY: `wide` ends with a zero, and the buffer holds `buf.len()` characters.
    let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    assert!(n > 0 && n < buf.len(), "GetShortPathNameW {}: {}", p.display(), std::io::Error::last_os_error());
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
}

#[cfg(windows)]
#[test]
fn short_names_are_spelled_out() {
    let tmp = tempfile::tempdir().unwrap();
    // A game folder with spaces in its name, by its long name (%TEMP% may have short ones).
    let long = long_path_name(tmp.path()).unwrap().join("Game Folder With Spaces");
    std::fs::create_dir(&long).unwrap();
    for f in ["data file.forge", "save~old.dat"] {
        std::fs::write(long.join(f), b"x").unwrap();
    }
    let d = long.to_string_lossy().into_owned();
    let tool_line = r"C:\Run\tmp\x.exe -d -s a.forge2 a.forge.x a.forge";
    let x = &format!(" /C {tool_line}");
    // Whatever the volume makes: a long name with a ~ still runs alone (once its file is
    // gone, it may be another one's short name), and so does a short-looking name of
    // nothing, as a file or as a folder.
    assert_eq!(touches(CMD, r" /C del save~old.dat", &d).unwrap_err(), format!(r"{d}\save~old.dat may be a short (8.3) name"));
    assert!(touches(CMD, r" /C del NOTHER~1.FOR", &d).unwrap_err().ends_with("may be a short (8.3) name"));
    assert!(touches(CMD, x, &format!(r"{d}\NOTHER~1")).unwrap_err().ends_with("may be a short (8.3) name"));
    let short = short_path_name(&long);
    if short == long {
        // (Not on GitHub's runners, whose %TEMP% is C:\Users\RUNNER~1\...: there it must
        // run, or this test would pass without testing anything.)
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "no short (8.3) names on the way to {d} on a GitHub runner");
        eprintln!("no short (8.3) names on the way to {d}: the rest is skipped");
        return;
    }
    // Reached through its short names (C:\Users\RUNNER~1\... on GitHub's runners), it runs
    // beside others as by its long name: the same keys, with what was spelled out noted.
    let s = short.to_string_lossy().into_owned();
    let (by_short, by_long) = (touches(CMD, x, &s).unwrap(), touches(CMD, x, &d).unwrap());
    assert_eq!(by_short.writes, by_long.writes);
    assert_eq!((by_short.named.len(), by_long.named.len()), (1, 0));
    assert!(path_key(&long).unwrap().starts_with(&by_short.named[0]));
    assert_eq!(long_key(&short.join(r"new\..\later.dat")).unwrap().0, path_key(&long.join("later.dat")).unwrap(), "a name not there yet stays");
    // What a short name stands for was read now: a step in flight that may delete or rename
    // it, or a folder it is in, sends the step to run alone. One that writes inside it
    // doesn't, nor one told by the long name (it only meets the rename, and waits for it).
    let entry = Path::new(&by_short.named[0]);
    let (name, parent) = (entry.file_name().unwrap().to_string_lossy(), entry.parent().unwrap().to_string_lossy());
    let ren = touches(CMD, &format!(r#" /C ren "{name}" other"#), &parent).unwrap();
    assert!(settled_beside(&by_short, [(5, &ren)]).unwrap_err().starts_with(&format!("step 5 may still delete or rename {name}, ")));
    let rd = touches(CMD, &format!(r#" /C rd /q /s "{parent}""#), r"C:\").unwrap();
    assert!(settled_beside(&by_short, [(6, &rd)]).is_err());
    assert_eq!(settled_beside(&by_short, [(7, &by_long)]), Ok(()));
    assert_eq!(settled_beside(&by_long, [(5, &ren)]), Ok(()));
    assert!(by_long.conflict(&ren).is_some());
    // So does a line that renames it before a command told by its short name; renaming it
    // after is fine.
    let entry = entry.display();
    assert!(touches(CMD, &format!(r#" /C ren "{entry}" other&&{tool_line}"#), &s).unwrap_err().starts_with("an earlier command of its line may delete or rename "));
    assert!(touches(CMD, &format!(r#"{x}&&ren "{entry}" other"#), &s).is_ok());
    // One file by two names: a del through its short name meets a tool given its long one.
    let file = short_path_name(&long.join("data file.forge"));
    let alias = file.file_name().unwrap().to_string_lossy();
    if alias != "data file.forge" {
        let del = touches(CMD, &format!(" /C del {alias}"), &d).unwrap();
        let tool = touches(CMD, r#" /C C:\Run\tmp\x.exe -d -s a b "data file.forge""#, &d).unwrap();
        assert_eq!(del.conflict(&tool), path_key(&long.join("data file.forge")));
        // A copy given only its source's short name makes the long one here, while here that
        // short name may be another file's ("data file two.forge" above the game folder).
        let above = long.parent().unwrap();
        std::fs::write(above.join("data file two.forge"), b"x").unwrap();
        let copy = touches(CMD, &format!(r#" /C copy "Game Folder With Spaces\{alias}""#), &above.to_string_lossy());
        assert!(copy.unwrap_err().contains("short (8.3)"));
    }
}

const CMD: &str = r"C:\Windows\system32\cmd.exe";

#[test]
fn steps_of_one_tool_run_at_once() {
    // FS17's steps 123 and 124: nz.exe is only read, so they don't meet.
    let dir = r"C:\ab\2-a\inner_";
    let a = touches(CMD, r" /C C:\Run\tmp\nz.exe d9 000000C3.unp 000000C3.hif9 000000C3.raw&&del 000000C3.unp", dir).unwrap();
    let b = touches(CMD, r" /C C:\Run\tmp\nz.exe d9 000000C4.unp 000000C4.hif9 000000C4.raw&&del 000000C4.unp", dir).unwrap();
    assert_eq!(a.reads, [r"c:\run\tmp\nz.exe"]);
    assert_eq!(a.writes, [r"c:\ab\2-a\inner_\000000c3.unp", r"c:\ab\2-a\inner_\000000c3.hif9", r"c:\ab\2-a\inner_\000000c3.raw", r"c:\ab\2-a\inner_\000000c3.unp"]);
    assert_eq!(a.conflict(&b), None);
    // A step that deletes or replaces the program meets every step that runs it, and one
    // that removes the folder meets every step inside it.
    let del = touches(CMD, r" /C del C:\Run\tmp\nz.exe", dir).unwrap();
    assert_eq!(a.conflict(&del).as_deref(), Some(r"c:\run\tmp\nz.exe"));
    assert_eq!(del.conflict(&b).as_deref(), Some(r"c:\run\tmp\nz.exe"));
    let rd = touches(CMD, r" /C rd /q /s C:\Run\tmp", dir).unwrap();
    assert!(rd.conflict(&a).is_some());
    // The program was told by its file now: while a step in flight may still replace it,
    // a step running it runs alone (then it is told again), directly or through cmd.
    let replace = touches(CMD, r" /C copy /y C:\Run\tmp\nz_new.exe C:\Run\tmp\nz.exe", dir).unwrap();
    assert_eq!(a.settled, [r"c:\run\tmp\nz.exe"]);
    assert_eq!(settled_beside(&a, [(122, &replace)]).unwrap_err(), "step 122 may still change nz.exe, which tells what this step touches");
    let direct = touches(r"C:\Run\tmp\nz.exe", " d9 a.unp a.hif9 a.raw", dir).unwrap();
    assert!(settled_beside(&direct, [(122, &replace)]).is_err());
    assert_eq!(settled_beside(&a, [(123, &b)]), Ok(()), "another step of the same tool");
    // A line that replaces the program itself before running it: alone too. Running it and
    // then deleting it is fine.
    assert_eq!(
        touches(CMD, r" /C copy /y C:\Run\tmp\xnew.exe C:\Run\tmp\x.exe&&C:\Run\tmp\x.exe -f -d -s a b c", dir).unwrap_err(),
        "an earlier command of its line may change x.exe, which tells what a later one touches"
    );
    assert!(touches(CMD, r" /C C:\Run\tmp\x.exe -f -d -s a b c&&del C:\Run\tmp\x.exe", dir).is_ok());
    let rd = touches(CMD, r" /C rd /q /s inner_", r"C:\ab\2-a").unwrap();
    assert_eq!(rd.conflict(&a).as_deref(), Some(r"c:\ab\2-a\inner_\000000c3.unp"));
    // Steps naming the same file still meet.
    let c = touches(CMD, r" /C C:\Run\tmp\nz.exe d9 000000C3.unp x.hif9 y.raw", dir).unwrap();
    assert_eq!(a.conflict(&c).as_deref(), Some(r"c:\ab\2-a\inner_\000000c3.unp"));
    // A program not known to touch only its named files never runs beside others.
    assert_eq!(touches(CMD, r" /C C:\Run\tmp\x3.exe a.x3", dir).unwrap_err(), "x3.exe isn't known to touch only the files it is given");
    assert_eq!(steps_list(&[86]), "step 86");
    assert_eq!(steps_list(&[85, 86]), "steps 85, 86");
    // What cmd's builtins really touch: a word starting with - is a file to them; ren's new
    // name is in the old one's folder; del /s reaches into subfolders.
    assert_eq!(touches(CMD, r" /C del /f /q -x.dat", dir).unwrap().writes, [r"c:\ab\2-a\inner_\-x.dat"]);
    assert_eq!(touches(CMD, r" /C ren sub\a.dat b.dat", dir).unwrap().writes, [r"c:\ab\2-a\inner_\sub\a.dat", r"c:\ab\2-a\inner_\b.dat", r"c:\ab\2-a\inner_\sub\b.dat"]);
    assert_eq!(touches(CMD, r" /C del /s /q a.dat", dir).unwrap_err(), "del /s reaches into every subfolder");
    for (cmd, line) in [("del", r" /C del /q/s a.dat"), ("del", r" /C del /f/S/q a.dat"), ("erase", r" /C erase /S a.dat")] {
        assert_eq!(touches(CMD, line, dir).unwrap_err(), format!("{cmd} /s reaches into every subfolder"), "{line}");
    }
    assert_eq!(touches(CMD, r" /C del /f/q a.dat", dir).unwrap().writes, [r"c:\ab\2-a\inner_\a.dat"]);
    assert_eq!(touches(CMD, r" /C del /a:s a.dat", dir).unwrap().writes, [r"c:\ab\2-a\inner_\a.dat"], "system files, not subfolders");
    assert!(touches(CMD, r" /C del sub/a.dat", dir).is_err());
    // , ; and = part names for cmd's builtins (but not for a tool's runtime).
    for line in [r" /C del a,b", r" /C del c;d", r" /C del e=f", r#" /C del "a,b""#, r" /C move x a;b", r" /C copy /b a+b,c d"] {
        assert!(touches(CMD, line, dir).unwrap_err().contains(", ; or ="), "{line}");
    }
    assert_eq!(touches(CMD, r" /C C:\Run\tmp\x.exe -d -s a,b c d", dir).unwrap().writes[0], r"c:\ab\2-a\inner_\a,b");
    assert_eq!(touches(CMD, r" /C copy /b a+b c", dir).unwrap().writes, [r"c:\ab\2-a\inner_\a", r"c:\ab\2-a\inner_\b", r"c:\ab\2-a\inner_\a+b", r"c:\ab\2-a\inner_\c"]);
    // A tool gets the whole word, and its runtime's \" isn't cmd's.
    assert_eq!(touches(CMD, r" /C C:\Run\tmp\x.exe -d -s old+1.dat d n", dir).unwrap().writes, [r"c:\ab\2-a\inner_\old+1.dat", r"c:\ab\2-a\inner_\d", r"c:\ab\2-a\inner_\n"]);
    assert_eq!(touches(r"C:\Run\tmp\x.exe", r#" -d -s "a\" b c"#, dir).unwrap_err(), "a backslash before a quote");
    // An 8.3 name of nothing yet may become another name of a file another step names in
    // full (those that are there are spelled out: `short_names_are_spelled_out`).
    assert_eq!(touches(CMD, r" /C del DATAPC~1.FOR", dir).unwrap_err(), r"C:\ab\2-a\inner_\DATAPC~1.FOR may be a short (8.3) name");
    assert!(touches(CMD, r" /C del x", r"C:\ab\NOGAME~1\Game").is_err());
}

#[test]
fn extracts_of_made_archives_run_beside_others() {
    // Call of Duty: Black Ops: builder.exe makes iw_39.fgpack, which is extracted into main;
    // then builder.exe makes iw_38.fgpack from its own folder.
    let main = Path::new(r"C:\ab\2-a\main");
    let (archive, ini, tool) = (main.join("iw_39.fgpack"), PathBuf::from(r"C:\Run\tmp\arc.ini"), PathBuf::from(r"C:\Run\tmp\cls-lolz.dll"));
    let x = extract_touches(&archive, &ini, std::slice::from_ref(&tool), main, ["zone/english/a.ff", "b.ff"].into_iter()).unwrap();
    assert_eq!(x.reads, [r"c:\ab\2-a\main\iw_39.fgpack", r"c:\run\tmp\arc.ini", r"c:\run\tmp\cls-lolz.dll"]);
    assert_eq!(x.writes, [r"c:\ab\2-a\main\zone\english\a.ff", r"c:\ab\2-a\main\b.ff"]);
    let next = touches(CMD, r" /C C:\Run\tmp\x.exe -f -d -s iw_38.x iw_38.fgpack.x iw_38.fgpack&&del iw_38.x&&rd /q /s iw_38", r"C:\ab\2-a\main").unwrap();
    assert_eq!(x.conflict(&next), None);
    // A step that makes the archive, deletes what it unpacks or its folder, or replaces a
    // codec it runs, meets it.
    let make = touches(CMD, r" /C C:\Run\tmp\x.exe -f -d -s iw_39.x iw_39.fgpack.x iw_39.fgpack", r"C:\ab\2-a\main").unwrap();
    assert_eq!(x.conflict(&make).as_deref(), Some(r"c:\ab\2-a\main\iw_39.fgpack"));
    let del = touches(CMD, r" /C del b.ff", r"C:\ab\2-a\main").unwrap();
    assert_eq!(x.conflict(&del).as_deref(), Some(r"c:\ab\2-a\main\b.ff"));
    let rd = touches(CMD, r" /C rd /q /s zone", r"C:\ab\2-a\main").unwrap();
    assert!(x.conflict(&rd).is_some());
    let codec = touches(CMD, r" /C copy /y C:\Run\tmp\new.dll C:\Run\tmp\cls-lolz.dll", r"C:\ab\2-a").unwrap();
    assert_eq!(x.conflict(&codec).as_deref(), Some(r"c:\run\tmp\cls-lolz.dll"));
    // Another archive unpacking the same file goes after it.
    let y = extract_touches(&main.join("iw_38.fgpack"), &ini, &[], main, ["b.ff"].into_iter()).unwrap();
    assert_eq!(x.conflict(&y).as_deref(), Some(r"c:\ab\2-a\main\b.ff"));
    // A short (8.3) name, or a path that leaves the folder, keeps it alone.
    assert!(extract_touches(&archive, &ini, &[], Path::new(r"C:\ab\NOGAME~1"), ["a"].into_iter()).unwrap_err().contains("short (8.3)"));
    assert!(extract_touches(&archive, &ini, &[], main, ["../x"].into_iter()).is_err());
}

#[test]
fn fsb_steps_run_beside_the_next_files_x2_steps() {
    // SILENT HILL - Townfall's steps 4-7: x2 patches each .fgpack, then fsb rebuilds it.
    // The x2 of the next file meets neither the fsb before it nor that fsb's move, so the
    // fsb steps run side by side; the fsb of a file waits for that file's own x2.
    let dir = r"C:\ab\2-a";
    let x2_01 = touches(CMD, r" /C C:\Run\tmp\x2.exe 01.fgpack 01.fgpack.x2&&del 01.fgpack.x2", dir).unwrap();
    let fsb_01 = touches(CMD, r" /C C:\Run\tmp\fsb.exe 01.fgpack 01.fgpack.fsb&&move 01.fgpack.fsb 01.fgpack", dir).unwrap();
    let x2_02 = touches(CMD, r" /C C:\Run\tmp\x2.exe 02.fgpack 02.fgpack.x2&&del 02.fgpack.x2", dir).unwrap();
    let fsb_02 = touches(CMD, r" /C C:\Run\tmp\fsb.exe 02.fgpack 02.fgpack.fsb&&move 02.fgpack.fsb 02.fgpack", dir).unwrap();
    assert_eq!(x2_02.writes, [r"c:\ab\2-a\02.fgpack", r"c:\ab\2-a\02.fgpack.x2", r"c:\ab\2-a\02.fgpack.x2"]);
    assert_eq!(fsb_01.conflict(&x2_02), None);
    assert_eq!(fsb_01.conflict(&fsb_02), None);
    assert_eq!(x2_01.conflict(&fsb_01).as_deref(), Some(r"c:\ab\2-a\01.fgpack"));
    assert_eq!(x2_02.conflict(&fsb_02).as_deref(), Some(r"c:\ab\2-a\02.fgpack"));
}

#[test]
fn sims3_ealayer3_steps_run_beside_the_next_files() {
    // The Sims 3's steps 36-39: ealayer3 (cls-precomp.dll) encodes each .sns, then x5
    // patches it. The next file's ealayer3 meets neither, so they run side by side; each
    // file's x5 still waits for that file's ealayer3, which it reads (and whose input it
    // makes again after ealayer3's del).
    let dir = r"C:\ab\9-a\temp2";
    let ea_0 = touches(CMD, r" /C C:\Run\tmp\cls-precomp.dll -E 008-0-sns.sns -o 008-0-sns.sns_&&del 008-0-sns.sns", dir).unwrap();
    let x5_0 = touches(CMD, r" /C C:\Run\tmp\x5.exe 008-0-sns.sns_ 008-0-sns.sns.x5 008-0-sns.sns&&del 008-0-sns.sns.x5&&del 008-0-sns.sns_", dir).unwrap();
    let ea_1 = touches(CMD, r" /C C:\Run\tmp\cls-precomp.dll -E 008-1-sns.sns -o 008-1-sns.sns_&&del 008-1-sns.sns", dir).unwrap();
    let x5_1 = touches(CMD, r" /C C:\Run\tmp\x5.exe 008-1-sns.sns_ 008-1-sns.sns.x5 008-1-sns.sns&&del 008-1-sns.sns.x5&&del 008-1-sns.sns_", dir).unwrap();
    // -E and -o are switches; the files are the input and the output, then the del.
    assert_eq!(ea_0.reads, [r"c:\run\tmp\cls-precomp.dll"]);
    assert_eq!(ea_0.writes, [r"c:\ab\9-a\temp2\008-0-sns.sns", r"c:\ab\9-a\temp2\008-0-sns.sns_", r"c:\ab\9-a\temp2\008-0-sns.sns"]);
    assert_eq!(ea_0.conflict(&ea_1), None);
    assert_eq!(x5_0.conflict(&ea_1), None);
    assert_eq!(ea_0.conflict(&x5_1), None);
    assert!(ea_0.conflict(&x5_0).is_some());
    assert!(ea_1.conflict(&x5_1).is_some());
    // A step that names the same file still waits.
    let del = touches(CMD, r" /C del 008-1-sns.sns", dir).unwrap();
    assert_eq!(ea_1.conflict(&del).as_deref(), Some(r"c:\ab\9-a\temp2\008-1-sns.sns"));
}

#[test]
fn mgsv_fgpack2_steps_run_beside_each_other() {
    // MGSV's steps 10-14 (texture0-4) and 216-221 (chunk0-4, data1): `fgpack2 X.inf&&rd /q /s
    // X` packs the files X.inf lists, in folder X, into X.dat. One .inf's step meets no other's;
    // X.dat's x2n step, a step that removes another's folder, and the `del *.inf` after
    // them wait.
    const GIB: u64 = 1 << 30;
    let tmp = tempfile::tempdir().unwrap();
    let long = std::fs::canonicalize(tmp.path()).unwrap();
    let dir = PathBuf::from(long.to_string_lossy().trim_start_matches(r"\\?\"));
    let d = dir.to_string_lossy().into_owned();
    let key = |rel: &str| path_key(&dir.join(rel)).unwrap();
    // An .inf as the QAR tool's unpack writes it: SQAR, its flags and section, then a
    // hash|path line for each file.
    let inf = |name: &str, files: &[(&str, usize)]| {
        let mut s = String::from("SQAR\nflags 800\nunk_section 1\n5c3a2b19\n");
        for (i, (p, n)) in files.iter().enumerate() {
            s += &format!("{:x}|{p} key=0 version=0 compressed=0\n", 0x1f2e_3d4c_5b6a_7900u64 + i as u64);
            let f = dir.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, vec![0u8; *n]).unwrap();
        }
        std::fs::write(dir.join(name), s).unwrap();
    };
    inf("texture0.inf", &[(r"texture0\Assets\tpp\a.ftexs", 3000), (r"texture0\Assets\tpp\b.ftexs", 500), (r"texture0\5c1f7a.lua", 20)]);
    inf("texture1.inf", &[(r"texture1\Assets\c.ftexs", 700)]);
    inf("chunk0.inf", &[(r"chunk0\x.fpk", 10)]);
    inf("chunk1.inf", &[(r"chunk1\y.fpk", 10)]);
    const TOOL: &str = r"C:\Run\tmp\work\fgpack2.exe";
    let step = |line: &str| touches(CMD, &format!(r" /C {TOOL} {line}"), &d);
    let t0 = step("texture0.inf&&rd /q /s texture0").unwrap();
    let t1 = step("texture1.inf&&rd /q /s texture1").unwrap();
    // It reads its program, the .inf and the folder of the listed files, and writes X.dat
    // (the rd is the line's own).
    assert_eq!(t0.reads, [r"c:\run\tmp\work\fgpack2.exe".to_string(), key("texture0.inf"), key("texture0")]);
    assert_eq!(t0.writes, [key("texture0.dat"), key("texture0")]);
    assert!(t0.settled.contains(&key("texture0.inf")));
    assert_eq!(t0.conflict(&t1), None);
    // A 32-bit program without the large-address flag; on the disk, what the folder holds.
    assert_eq!(step_need(&t0.memory), Some(2 * GIB + STEP_FLOOR));
    assert!(t0.disk.contains(&Disk::Tree(vec![dir.join("texture0")])));
    assert_eq!(tree_bytes(&dir.join("texture0")), 3520);
    assert_eq!(tree_bytes(&dir.join(r"texture0\5c1f7a.lua")), 20);
    // X.dat's patch waits for it, as does a step changing a listed file.
    let x2 = touches(CMD, r" /C C:\Run\tmp\x2.exe texture0.dat texture0.dat.x2", &d).unwrap();
    assert_eq!(t0.conflict(&x2).as_deref(), Some(key("texture0.dat").as_str()));
    let inside = touches(CMD, r" /C C:\Run\tmp\x2.exe texture0\Assets\tpp\a.ftexs a.x2", &d).unwrap();
    assert!(t0.conflict(&inside).is_some());
    // Step 217 also removes chunk0, which step 216 reads: it waits.
    let c0 = step("chunk0.inf&&rd /q /s chunk0").unwrap();
    let c1 = step("chunk1.inf&&rd /q /s chunk1&&rd /q /s chunk0").unwrap();
    assert!(c0.conflict(&c1).is_some());
    assert_eq!(c1.conflict(&t0), None);
    // Step 227's `del ... *.inf` (a wildcard other than name*) runs alone, after them all.
    let del = touches(CMD, r" /C C:\Run\tmp\x2.exe data1.dat data1.dat.x2&&del data1.dat.x2 *.inf", &d);
    assert!(del.unwrap_err().contains("other than name*"));
    // Anything else runs alone: another case of the name (it would unpack), switches, a
    // missing or unknown .inf, a / (it would stay in its folder).
    assert!(step("texture0.INF").unwrap_err().contains("written so"));
    assert!(step("-r texture0.inf").unwrap_err().contains("other than one file"));
    assert!(step("missing.inf").unwrap_err().contains("reading"));
    std::fs::write(dir.join("odd.inf"), "hello\n").unwrap();
    assert!(step("odd.inf").unwrap_err().contains("isn't an .inf"));
    assert!(step("sub/texture0.inf").is_err());
    // In a folder named with a \, it reads and writes there.
    std::fs::create_dir_all(dir.join(r"1\0")).unwrap();
    std::fs::write(dir.join(r"1\0\00.inf"), "QARversion=24\n1a2b|00\\Assets\\x.lua key=0 version=0\n").unwrap();
    let sub = step(r"1\0\00.inf").unwrap();
    assert_eq!(sub.writes, [key(r"1\0\00.dat")]);
    assert_eq!(sub.reads[2], key(r"1\0\00"));
}

#[test]
fn direct_tool_steps_run_beside_others() {
    // AC4's shapes: x.exe through cmd, then a program run directly. A direct step of a tool
    // known to touch only its named files runs beside the others like the cmd form.
    let dir = r"C:\ab\2-a";
    let cmd = touches(CMD, r" /C C:\Run\tmp\x.exe -v -f -d -s DataPC_extra_chr.forge2 DataPC_extra_chr.forge.x DataPC_extra_chr.forge&&del DataPC_extra_chr.forge.x&&del DataPC_extra_chr.forge2", dir).unwrap();
    let direct = touches(r"C:\Run\tmp\x.exe", r" -f -d -s DataPC_CaribbeanSea.forge2 DataPC_CaribbeanSea.forge.x DataPC_CaribbeanSea.forge", dir).unwrap();
    assert_eq!(direct.reads, [r"c:\run\tmp\x.exe"]);
    assert_eq!(direct.writes, [r"c:\ab\2-a\datapc_caribbeansea.forge2", r"c:\ab\2-a\datapc_caribbeansea.forge.x", r"c:\ab\2-a\datapc_caribbeansea.forge"]);
    assert_eq!(cmd.conflict(&direct), None);
    let same = touches(r"C:\Run\tmp\x.exe", r" -f -d -s DataPC_extra_chr.forge2 a.x b", dir).unwrap();
    assert_eq!(cmd.conflict(&same).as_deref(), Some(r"c:\ab\2-a\datapc_extra_chr.forge2"));
    // Mode words are no files (nz.exe's d9), whichever way it runs.
    assert_eq!(touches(r"C:\Run\tmp\nz.exe", " d9 a.unp a.hif9 a.raw", dir).unwrap().writes.len(), 3);
    // A program that isn't known stays alone: AC4's cls-pzlib.dll, a batch file, anything
    // whose own runtime might expand a wildcard.
    assert_eq!(
        touches(r"C:\ab\2-a\cls-pzlib.dll", " DataPC_CaribbeanSea.forge DataPC_CaribbeanSea.forge2", dir).unwrap_err(),
        "cls-pzlib.dll isn't known to touch only the files it is given"
    );
    assert_eq!(touches(r"C:\Run\tmp\work\build01.bat", "", dir).unwrap_err(), "a batch file");
    assert!(touches(r"C:\Run\tmp\x.exe", " -f -d -s *.forge2 a.x b", dir).is_err());
}
