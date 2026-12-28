//! Per-user Start menu links and the Windows Installed apps entry.
use res_producer::bundle::{APP, BASE, REMOVE, VERSION};
use res_producer::legacy;
use res_producer::storage::known;
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr,
};
use windows::{
    Win32::{
        Foundation::ERROR_FILE_NOT_FOUND,
        Storage::FileSystem::GetLongPathNameW,
        System::{Com::*, Registry::*},
        UI::Shell::*,
    },
    core::{HSTRING, Interface, w},
};

#[derive(Clone)]
pub struct Paths {
    pub root: PathBuf,
    menu: PathBuf,
    desktop: Option<PathBuf>,
}

impl Paths {
    pub fn current() -> io::Result<Self> {
        Ok(Self {
            root: known(&FOLDERID_LocalAppData)?.join("Programs").join(BASE),
            menu: known(&FOLDERID_Programs)?.join(BASE),
            desktop: known(&FOLDERID_Desktop)
                .ok()
                .map(|d| d.join("RES Producer.lnk")),
        })
    }
    pub fn has_desktop(&self) -> bool {
        self.desktop.is_some()
    }
}
const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\RESProducer.Native";
fn registration_paths(app: &Path) -> io::Result<[(&'static str, OsString); 3]> {
    let root = app.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut uninstall = OsString::from("\"");
    uninstall.push(root.join(REMOVE));
    uninstall.push("\"");
    Ok([
        ("DisplayIcon", app.as_os_str().to_owned()),
        ("InstallLocation", root.as_os_str().to_owned()),
        ("UninstallString", uninstall),
    ])
}

fn registry(entry: &str, app: &Path) -> io::Result<()> {
    let paths = registration_paths(app)?;
    // SAFETY: HKCU only. The strings and byte buffers remain alive for each
    // registry call, and the acquired key is closed on success and on error.
    unsafe {
        let mut key = HKEY::default();
        RegCreateKeyW(HKEY_CURRENT_USER, &HSTRING::from(entry), &mut key)
            .ok()
            .map_err(io::Error::other)?;
        let result = (|| -> windows::core::Result<()> {
            for (name, value) in [
                ("DisplayName", OsString::from(BASE)),
                ("DisplayVersion", OsString::from(VERSION)),
            ]
            .into_iter()
            .chain(paths)
            {
                let data: Vec<u8> = value
                    .encode_wide()
                    .chain([0])
                    .flat_map(u16::to_le_bytes)
                    .collect();
                RegSetValueExW(key, &HSTRING::from(name), None, REG_SZ, Some(&data)).ok()?;
            }
            for field in [w!("NoModify"), w!("NoRepair")] {
                RegSetValueExW(key, field, None, REG_DWORD, Some(&1u32.to_le_bytes())).ok()?;
            }
            Ok(())
        })();
        let _ = RegCloseKey(key);
        result.map_err(io::Error::other)
    }
}

enum Link<'a> {
    Check,
    Write(&'a str, &'a [PathBuf]),
    Remove,
}

fn targets_app(actual: &OsStr, app: &Path) -> bool {
    if actual.eq_ignore_ascii_case(app.as_os_str()) {
        return true;
    }
    // Shell can expand an 8.3 profile or temp directory when saving a link.
    // Expand only the trusted parent. Uninstall already removed the EXE,
    // and an unrelated shortcut may point to a remote location.
    let (Some(parent), Some(name)) = (app.parent(), app.file_name()) else {
        return false;
    };
    let mut long = vec![0u16; 32_768];
    // SAFETY: both buffers live through the call. A short buffer returns
    // the required size including the terminator, not a usable path.
    let n =
        unsafe { GetLongPathNameW(&HSTRING::from(parent.as_os_str()), Some(&mut long)) } as usize;
    if n == 0 || n >= long.len() {
        return false;
    }
    let expanded = PathBuf::from(OsString::from_wide(&long[..n])).join(name);
    actual.eq_ignore_ascii_case(expanded.as_os_str())
}

// True means we own this shortcut and carried out the requested action.
// A name collision must never cost a user a shortcut to a different program.
fn shortcut(file: &Path, app: &Path, action: Link<'_>) -> io::Result<bool> {
    let exists = match super::regular(file) {
        Ok(meta) if meta.is_file() => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Ok(_) | Err(_) => return Ok(false),
    };
    if !exists && !matches!(action, Link::Write(..)) {
        return Ok(false);
    }
    // SAFETY: shell objects stay on the thread's initialized COM apartment.
    unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(io::Error::other)?;
        let persist: IPersistFile = link.cast().map_err(io::Error::other)?;
        let path = HSTRING::from(file.as_os_str());
        if exists {
            if persist.Load(&path, STGM_READ).is_err() {
                return Ok(false);
            }
            let mut target = [0u16; 32768];
            link.GetPath(&mut target, ptr::null_mut(), 0)
                .map_err(io::Error::other)?;
            let len = target.iter().position(|c| *c == 0).unwrap_or(target.len());
            let actual = OsString::from_wide(&target[..len]);
            // Only retarget a shortcut pointing to the verified prior installation.
            if !targets_app(&actual, app)
                && !matches!(action, Link::Write(_, prior) if prior.iter().any(|old| targets_app(&actual, old)))
            {
                return Ok(false);
            }
        }
        match action {
            Link::Check => {}
            Link::Remove => {
                drop(persist);
                drop(link);
                fs::remove_file(file)?;
            }
            Link::Write(args, _) => {
                link.SetPath(&HSTRING::from(app.as_os_str()))
                    .map_err(io::Error::other)?;
                link.SetArguments(&HSTRING::from(args))
                    .map_err(io::Error::other)?;
                link.SetWorkingDirectory(&HSTRING::from(
                    app.parent().ok_or(io::ErrorKind::InvalidInput)?.as_os_str(),
                ))
                .map_err(io::Error::other)?;
                link.SetIconLocation(&HSTRING::from(app.as_os_str()), 0)
                    .map_err(io::Error::other)?;
                persist.Save(&path, true).map_err(io::Error::other)?;
            }
        }
    }
    Ok(true)
}

fn prior_link<'a>(file: &Path, previous: &'a [PathBuf]) -> io::Result<Option<&'a Path>> {
    for app in previous {
        if shortcut(file, app, Link::Check)? {
            return Ok(Some(app));
        }
    }
    Ok(None)
}

fn links(
    paths: &Paths,
    app: &Path,
    install: bool,
    desktop: bool,
    previous: &[PathBuf],
) -> io::Result<()> {
    if install {
        fs::create_dir_all(&paths.menu)?;
    }
    if paths.menu.try_exists()? {
        super::regular(&paths.menu)?;
    }
    // SAFETY: this worker owns its COM apartment. The closure ensures
    // uninitialization after all ShellLink objects have been dropped.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(io::Error::other)?;
        let result = (|| -> io::Result<()> {
            let old_menu = paths.menu.with_file_name(legacy::INSTALL_DIR);
            let migrate = !previous.is_empty()
                && old_menu.try_exists()?
                && super::regular(&old_menu)?.is_dir();
            for (name, old_name, args) in [
                (BASE, legacy::NAME, "--studio"),
                ("Quick Record", "Quick Record", "--quick"),
                ("Video Editor", "Video Editor", "--edit"),
            ] {
                let action = if install {
                    Link::Write(args, previous)
                } else {
                    Link::Remove
                };
                let ok = shortcut(&paths.menu.join(format!("{name}.lnk")), app, action)?;
                if migrate && ok {
                    let old = old_menu.join(format!("{old_name}.lnk"));
                    if let Some(target) = prior_link(&old, previous)? {
                        shortcut(&old, target, Link::Remove)?;
                    }
                }
            }
            if migrate {
                let _ = fs::remove_dir(&old_menu);
            }
            if let Some(file) = &paths.desktop {
                let old = file.with_file_name(format!("{}.lnk", legacy::INSTALL_DIR));
                let replace = prior_link(&old, previous)?;
                // Preserve an existing desktop shortcut even with the checkbox off.
                if !install || desktop || replace.is_some() || prior_link(file, previous)?.is_some()
                {
                    let action = if install {
                        Link::Write("--studio", previous)
                    } else {
                        Link::Remove
                    };
                    let ok = shortcut(file, app, action)?;
                    if ok && let Some(target) = replace {
                        shortcut(&old, target, Link::Remove)?;
                    }
                }
            }
            Ok(())
        })();
        CoUninitialize();
        result
    }
}
pub(super) fn verify_links(work: &tempfile::TempDir, previous: &[PathBuf]) -> io::Result<()> {
    let desktop = work.path().join("Desktop.lnk");
    let paths = Paths {
        root: work.path().join(BASE),
        menu: work.path().join("Menu"),
        desktop: Some(desktop.clone()),
    };
    // Seed the earlier shortcuts, then upgrade with the desktop option off.
    // Uninstall can remove them only if they now target the new executable.
    if let Some(prior) = previous.first() {
        links(&paths, prior, true, true, &[])?;
    }
    let app = paths.root.join(APP);
    links(&paths, &app, true, previous.is_empty(), previous)?;
    if !desktop.is_file() || fs::read_dir(&paths.menu)?.count() != 3 {
        return Err(io::Error::other(
            "Setup could not create all test shortcuts.",
        ));
    }
    links(&paths, &app, false, false, &[])?;
    if desktop.try_exists()? {
        return Err(io::Error::other("A test shortcut was left behind."));
    }
    fs::remove_dir(paths.menu)
}

fn upgrade_targets(root: &Path, previous: &[PathBuf], entry: &str) -> io::Result<Vec<PathBuf>> {
    // After an interrupted in-place upgrade, the new receipt is already
    // present. The previous Installed apps entry still proves ownership.
    let mut targets = previous.to_vec();
    let earlier = root.join(legacy::APP);
    if !targets.contains(&earlier) && registration_matches(entry, &earlier)? {
        targets.push(earlier);
    }
    Ok(targets)
}

pub fn register(paths: &Paths, desktop: bool, previous: &[PathBuf]) -> io::Result<()> {
    let app = paths.root.join(APP);
    registry(KEY, &app)?;
    let targets = upgrade_targets(&paths.root, previous, legacy::UNINSTALL)?;
    super::association::register(&paths.root, &targets, true)?;
    links(paths, &app, true, desktop, &targets)?;
    for old in &targets {
        remove_registration(legacy::UNINSTALL, old)?;
    }
    Ok(())
}
pub fn unregister(paths: &Paths) -> io::Result<()> {
    super::association::register(&paths.root, &[], false)?;
    let app = paths.root.join(APP);
    links(paths, &app, false, false, &[])?;
    let _ = fs::remove_dir(&paths.menu);
    remove_registration(KEY, &app)
}

fn registration_matches(key: &str, app: &Path) -> io::Result<bool> {
    for (field, expected) in registration_paths(app)? {
        let Some(actual) = super::association::value(HKEY_CURRENT_USER, key, field)? else {
            return Ok(false);
        };
        if !actual.eq_ignore_ascii_case(&expected) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn remove_registration(key: &str, app: &Path) -> io::Result<()> {
    if !registration_matches(key, app)? {
        return Ok(());
    }
    // SAFETY: only the matching per-user installation's entry is removed.
    let result = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    result.ok().map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registration_repair_recognizes_only_the_installed_program() {
        let dir = tempfile::tempdir().unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        let entry = format!(r"Software\RESProducer.RegistrationTest.{name}");
        let root = dir.path().join("Test App");
        let prior = root.join(legacy::APP);
        let current = root.join(APP);
        let other = dir.path().join("Other App").join(legacy::APP);
        assert!(!registration_matches(&entry, &prior).unwrap());
        registry(&entry, &prior).unwrap();
        assert!(registration_matches(&entry, &prior).unwrap());
        let repair = upgrade_targets(&root, &[], &entry).unwrap();
        assert_eq!(repair, std::slice::from_ref(&prior));
        assert_eq!(upgrade_targets(&root, &repair, &entry).unwrap(), repair);
        assert!(upgrade_targets(dir.path(), &[], &entry).unwrap().is_empty());
        assert!(!registration_matches(&entry, &other).unwrap());
        remove_registration(&entry, &current).unwrap();
        assert!(registration_matches(&entry, &prior).unwrap());
        remove_registration(&entry, &prior).unwrap();
        assert!(!registration_matches(&entry, &prior).unwrap());
        assert!(upgrade_targets(&root, &[], &entry).unwrap().is_empty());
        registry(&entry, &current).unwrap();
        assert!(registration_matches(&entry, &current).unwrap());
        assert_eq!(
            super::super::association::value(HKEY_CURRENT_USER, &entry, "DisplayName")
                .unwrap()
                .unwrap(),
            BASE
        );
        assert_eq!(
            super::super::association::value(HKEY_CURRENT_USER, &entry, "DisplayVersion")
                .unwrap()
                .unwrap(),
            VERSION
        );
        remove_registration(&entry, &current).unwrap();
        assert!(!registration_matches(&entry, &current).unwrap());
    }

    #[test]
    fn shortcut_removal_accepts_an_expanded_parent_after_uninstall() {
        use windows::Win32::Storage::FileSystem::GetShortPathNameW;

        // Program Files usually has an 8.3 alias even when new aliases are
        // disabled. Only the temporary shortcut is written, never its target.
        let root = known(&FOLDERID_ProgramFiles).unwrap();
        let mut short = vec![0u16; 32_768];
        // SAFETY: the input and output buffers live through this call.
        let n = unsafe { GetShortPathNameW(&HSTRING::from(root.as_os_str()), Some(&mut short)) }
            as usize;
        assert!(n > 0 && n < short.len());
        let alias = PathBuf::from(OsString::from_wide(&short[..n]));
        let work = tempfile::tempdir().unwrap();
        let file = work.path().join("Alias.lnk");
        let name = "RES Producer shortcut test.exe";
        let target = root.join(name);
        let expected = alias.join(name);
        // SAFETY: the Shell links are created and released on this thread.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            assert!(shortcut(&file, &target, Link::Write("", &[])).unwrap());
            assert!(!shortcut(&file, &alias.join("other.exe"), Link::Remove).unwrap());
            assert!(!shortcut(&file, &work.path().join(name), Link::Remove).unwrap());
            assert!(shortcut(&file, &expected, Link::Check).unwrap());
            assert!(shortcut(&file, &expected, Link::Remove).unwrap());
            CoUninitialize();
        }
        assert!(!file.exists());
    }

    #[test]
    fn upgrade_retargets_existing_links_and_preserves_unrelated_shortcuts() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let old = base.join(legacy::INSTALL_DIR);
        let new = base.join(BASE);
        for root in [&old, &new] {
            fs::create_dir(root).unwrap();
            fs::write(
                root.join(if root == &old { legacy::APP } else { APP }),
                b"test",
            )
            .unwrap();
        }
        let programs = base.join("menu");
        let desktop = base.join("desktop");
        fs::create_dir_all(programs.join(legacy::INSTALL_DIR)).unwrap();
        fs::create_dir(&desktop).unwrap();
        let paths = Paths {
            root: new.clone(),
            menu: programs.join(BASE),
            desktop: Some(desktop.join("RES Producer.lnk")),
        };
        let old_desktop = desktop.join(format!("{}.lnk", legacy::INSTALL_DIR));
        let first = programs
            .join(legacy::INSTALL_DIR)
            .join(format!("{}.lnk", legacy::NAME));
        let other = programs.join(legacy::INSTALL_DIR).join("Video Editor.lnk");
        // SAFETY: these shell calls stay on the test thread.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            shortcut(
                &old_desktop,
                &old.join(legacy::APP),
                Link::Write("--studio", &[]),
            )
            .unwrap();
            shortcut(&first, &old.join(legacy::APP), Link::Write("--studio", &[])).unwrap();
            shortcut(&other, &base.join("another.exe"), Link::Write("", &[])).unwrap();
            CoUninitialize();
        }
        let earlier = old.join(legacy::APP);
        links(&paths, &earlier, true, true, &[]).unwrap();
        links(&paths, &new.join(APP), true, false, &[earlier]).unwrap();
        assert!(paths.menu.join("RES Producer.lnk").is_file());
        // SAFETY: each shortcut is opened and released in this apartment.
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            for file in [
                paths.menu.join("RES Producer.lnk"),
                paths.menu.join("Video Editor.lnk"),
                paths.menu.join("Quick Record.lnk"),
                paths.desktop.clone().unwrap(),
            ] {
                assert!(shortcut(&file, &new.join(APP), Link::Check).unwrap());
                assert!(!shortcut(&file, &old.join(legacy::APP), Link::Check).unwrap());
            }
            CoUninitialize();
        }
        assert!(paths.desktop.as_ref().unwrap().is_file());
        assert!(!old_desktop.exists() && !first.exists());
        links(&paths, &paths.root.join(APP), false, false, &[]).unwrap();
        assert!(other.is_file());
        assert!(!paths.desktop.as_ref().unwrap().exists());
    }
    #[test]
    fn create_and_remove_only_shortcuts_to_our_executable_in_a_scratch_folder() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().join("App");
        fs::create_dir(&root).unwrap();
        fs::write(root.join(APP), b"placeholder").unwrap();
        let paths = Paths {
            root,
            menu: work.path().join("Menu"),
            desktop: Some(work.path().join("Desktop.lnk")),
        };
        links(&paths, &paths.root.join(APP), true, true, &[]).unwrap();
        assert_eq!(paths.menu.read_dir().unwrap().count(), 3);
        let desktop = paths.desktop.as_ref().unwrap();
        assert!(desktop.is_file());
        let other = Paths {
            root: work.path().join("Another app"),
            menu: paths.menu.clone(),
            desktop: paths.desktop.clone(),
        };
        links(&other, &other.root.join(APP), false, false, &[]).unwrap();
        assert!(desktop.is_file());
        // Production unregistration follows removal of the application.
        fs::remove_file(paths.root.join(APP)).unwrap();
        links(&paths, &paths.root.join(APP), false, false, &[]).unwrap();
        assert_eq!(paths.menu.read_dir().unwrap().count(), 0);
        assert!(!desktop.exists());
    }
}
