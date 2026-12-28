//! One-time, non-destructive import for native previews. Never move a file
//! referenced by a project, copy an update executable, or follow a junction.
use crate::{bundle::BASE, legacy};
use std::{
    fs, io,
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

const IMPORTED: &str = ".profile-imported";

pub fn import_previous() -> io::Result<()> {
    if let Some(base) = super::app_data() {
        import(&base)?;
    }
    Ok(())
}

fn directory(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 =>
        {
            Ok(true)
        }
        Ok(_) => Err(io::Error::other("Expected a regular settings folder.")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta)
            if meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 =>
        {
            Ok(true)
        }
        Ok(_) => Err(io::Error::other("Expected a regular settings file.")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn source(base: &Path) -> io::Result<Option<PathBuf>> {
    let current = base.join(BASE);
    if directory(&current)? && regular_file(&current.join(IMPORTED))? {
        return Ok(None);
    }
    let previous = base.join(legacy::NAME);
    Ok(directory(&previous)?.then_some(previous))
}

// Setup reads the previous choice before the user accepts an upgrade.
pub(super) fn previous_native(base: &Path) -> Option<PathBuf> {
    let dir = source(base).ok()??.join("Native");
    (directory(&dir).ok()? && regular_file(&dir.join("directory.json")).ok()?).then_some(dir)
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && directory(path)? => Ok(()),
        result => result,
    }
}

fn copy_missing(src: &Path, dest: &Path) -> io::Result<()> {
    if regular_file(dest)? || !regular_file(src)? {
        return Ok(());
    }
    let mut input = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(src)?;
    let meta = input.metadata()?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::other("The settings file changed during import."));
    }
    let mut temp = tempfile::NamedTempFile::new_in(dest.parent().unwrap())?;
    io::copy(&mut input, &mut temp)?;
    temp.as_file().sync_all()?;
    match temp.persist_noclobber(dest) {
        Ok(_) => Ok(()),
        Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.error),
    }
}

fn import(base: &Path) -> io::Result<()> {
    let Some(previous) = source(base)? else {
        return Ok(());
    };
    let current = base.join(BASE);
    let marker = current.join(IMPORTED);
    let native = previous.join("Native");
    let studio = previous.join("Studio");
    let has_native = directory(&native)?;
    let has_studio = directory(&studio)?;
    if !has_native && !has_studio {
        return Ok(());
    }
    ensure_directory(&current)?;
    for (from, to, present) in [
        (&native, current.join("Native"), has_native),
        (&studio, current.join("Studio"), has_studio),
    ] {
        if !present {
            continue;
        }
        ensure_directory(&to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            // A linked library is outside the old profile. Leave it alone
            // without preventing independent settings from being imported.
            if entry.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                continue;
            }
            let name = entry.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            let dst = to.join(&name);
            if from == &studio {
                if lower == "layout.toml" {
                    copy_missing(&entry.path(), &dst)?;
                }
            } else if matches!(lower.as_str(), "avatars" | "fonts" | "whisper") {
                if !directory(&entry.path())? {
                    continue;
                }
                ensure_directory(&dst)?;
                for item in fs::read_dir(entry.path())? {
                    let item = item?;
                    if item.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                        continue;
                    }
                    let file = item.file_name().to_string_lossy().to_ascii_lowercase();
                    if (lower == "avatars" && file.ends_with(".png"))
                        || (lower == "fonts" && file.ends_with(".ttf"))
                        || (lower == "whisper" && file == "ggml-small.bin")
                    {
                        copy_missing(&item.path(), &dst.join(item.file_name()))?;
                    }
                }
            } else if matches!(
                lower.as_str(),
                "appearance.json"
                    | "directory.json"
                    | "editor.json"
                    | "last-update-check.json"
                    | "lexicon.txt"
                    | "narration.json"
                    | "narration-input.json"
                    | "quick.json"
                    | "recent.json"
                    | "updates.json"
                    | "wallpapers.json"
            ) {
                copy_missing(&entry.path(), &dst)?;
            }
        }
    }
    // After a successful import, deleting a library item must be permanent.
    match fs::File::create_new(marker) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_once_without_overwriting_or_recreating_removed_items() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let old = root.join(legacy::NAME);
        let new = root.join(BASE);
        import(root).unwrap();
        assert!(!new.exists());
        let files = [
            "Native/Avatars/Café.rbm.png",
            "Native/Fonts/google-test.ttf",
            "Native/whisper/ggml-small.bin",
            "Studio/layout.toml",
            "Native/Lexicon.txt",
            "Native/recent.json",
            "Native/updates.json",
            "Native/directory.json",
        ];
        for file in files {
            let path = old.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
        fs::write(old.join("Native/Avatars/setup.exe"), "skip").unwrap();
        fs::write(old.join("Native/private.json"), "skip").unwrap();
        fs::write(old.join("Native/editor.json"), "old").unwrap();
        assert_eq!(previous_native(root), Some(old.join("Native")));
        fs::create_dir_all(new.join("Native")).unwrap();
        fs::write(new.join("Native/editor.json"), "new").unwrap();
        import(root).unwrap();
        assert_eq!(fs::read(new.join("Native/editor.json")).unwrap(), b"new");
        assert_eq!(previous_native(root), None);
        for file in files {
            assert_eq!(fs::read_to_string(new.join(file)).unwrap(), file);
            assert_eq!(fs::read_to_string(old.join(file)).unwrap(), file);
        }
        assert!(!new.join("Native/Avatars/setup.exe").exists());
        assert!(!new.join("Native/private.json").exists());
        fs::remove_file(new.join(files[0])).unwrap();
        import(root).unwrap();
        assert!(!new.join(files[0]).exists());
    }

    #[test]
    fn a_conflict_with_an_existing_folder_is_retryable() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join(legacy::NAME).join("Native");
        let new = temp.path().join(BASE).join("Native");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(new.join("directory.json")).unwrap();
        fs::write(old.join("directory.json"), b"previous").unwrap();
        fs::write(new.join("personal.txt"), b"keep").unwrap();
        assert!(import(temp.path()).is_err());
        assert_eq!(previous_native(temp.path()), Some(old.clone()));
        fs::remove_dir(new.join("directory.json")).unwrap();
        import(temp.path()).unwrap();
        assert_eq!(fs::read(new.join("directory.json")).unwrap(), b"previous");
        assert_eq!(fs::read(new.join("personal.txt")).unwrap(), b"keep");
        assert!(previous_native(temp.path()).is_none());
    }

    #[test]
    fn incomplete_import_can_be_retried() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join(legacy::NAME).join("Studio");
        let dest = tmp.path().join(BASE);
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("layout.toml"), "layout").unwrap();
        fs::create_dir(&dest).unwrap();
        fs::write(dest.join("Studio"), "unrelated").unwrap();
        assert!(import(tmp.path()).is_err());
        assert!(!dest.join(IMPORTED).exists());
        assert_eq!(fs::read(dest.join("Studio")).unwrap(), b"unrelated");
        fs::remove_file(dest.join("Studio")).unwrap();
        import(tmp.path()).unwrap();
        assert_eq!(
            fs::read(dest.join("Studio/layout.toml")).unwrap(),
            b"layout"
        );
    }
}
