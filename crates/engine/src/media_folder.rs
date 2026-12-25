use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use control::MediaConfig;

use crate::error::EngineError;
use crate::media::{
    StageBudget, handle_path, local_source_path, open_confined_upload, opened_inside,
    stream_copy_and_hash,
};

const MAX_FOLDER_DEPTH: usize = 16;
const FILE_ONLY_SCHEMES: [&str; 4] = ["base64://", "http://", "https://", "stream://"];

/// Copies a folder under `upload_dir` into `into`, checking every file like a single upload.
pub(crate) async fn copy_upload_folder(
    source: &str,
    name: &str,
    into: &Path,
    cfg: &MediaConfig,
    budget: &mut StageBudget,
) -> Result<PathBuf, EngineError> {
    let src = folder_path(source)
        .ok_or_else(|| EngineError::NotFound("outbound folders must be local paths".into()))?;
    let dest = into.join(folder_name(&src, name)?);
    let upload = cfg
        .upload_dir
        .clone()
        .ok_or_else(|| EngineError::NotFound("outbound upload_dir is not configured".into()))?;
    let (copy_dest, mut spent) = (dest.clone(), budget.clone());
    let copy = move || -> Result<StageBudget, EngineError> {
        copy_folder(&src, &upload, &copy_dest, &mut spent)?;
        Ok(spent)
    };
    *budget = tokio::task::spawn_blocking(copy)
        .await
        .map_err(|e| EngineError::Storage(e.to_string()))??;
    Ok(dest)
}

/// Folders outside `upload_dir` count as absent, so the answer reveals nothing about them.
pub(crate) fn is_upload_folder(source: &str, cfg: &MediaConfig) -> bool {
    let (Some(path), Some(upload)) = (folder_path(source), cfg.upload_dir.as_deref()) else {
        return false;
    };
    fs::canonicalize(upload).is_ok_and(|root| open_confined_dir(&path, &root).is_ok())
}

fn folder_path(source: &str) -> Option<PathBuf> {
    let file_only = FILE_ONLY_SCHEMES
        .iter()
        .any(|scheme| source.starts_with(scheme));
    (!file_only).then(|| local_source_path(source))
}

/// The shown name also names the copy, so it must be one plain path component.
fn folder_name(src: &Path, requested: &str) -> Result<String, EngineError> {
    let name = match requested {
        "" => src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        given => given.to_owned(),
    };
    if Path::new(&name).file_name() != Some(OsStr::new(&name)) {
        return Err(EngineError::NotFound(format!(
            "folder name {name:?} must be a single path component"
        )));
    }
    Ok(name)
}

fn copy_folder(
    src: &Path,
    upload: &Path,
    dest: &Path,
    budget: &mut StageBudget,
) -> Result<(), EngineError> {
    let root = fs::canonicalize(upload)
        .map_err(|_| EngineError::NotFound("outbound upload directory unavailable".into()))?;
    let mut pending = vec![(src.to_path_buf(), dest.to_path_buf(), 0)];
    while let Some((dir, into, depth)) = pending.pop() {
        let (handle, listed) = open_confined_dir(&dir, &root)?;
        fs::DirBuilder::new().mode(0o700).create(&into)?;
        // Listing through the handle keeps a directory swapped in after the check from being read.
        let listing = handle_path(&handle).unwrap_or_else(|| listed.clone());
        for entry in fs::read_dir(listing)? {
            let entry = entry?;
            budget.take_files(1)?;
            let name = entry.file_name();
            let (from, to) = (listed.join(&name), into.join(&name));
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push((from, to, descend(depth)?));
            } else if kind.is_file() {
                copy_file(&from, &root, &to, budget)?;
            } else {
                return Err(EngineError::NotFound(format!(
                    "outbound folder holds a link or special file: {}",
                    from.display()
                )));
            }
        }
    }
    Ok(())
}

fn copy_file(
    from: &Path,
    root: &Path,
    to: &Path,
    budget: &mut StageBudget,
) -> Result<(), EngineError> {
    let max_bytes = budget.next_file_cap();
    let src = open_confined_upload(from, root, max_bytes)?;
    let (copied, _) = stream_copy_and_hash(src, to, max_bytes)?;
    budget.charge(copied);
    Ok(())
}

fn descend(depth: usize) -> Result<usize, EngineError> {
    if depth >= MAX_FOLDER_DEPTH {
        return Err(EngineError::NotFound(format!(
            "outbound folder nests deeper than {MAX_FOLDER_DEPTH} levels"
        )));
    }
    Ok(depth + 1)
}

// The opened directory must be the one its canonical path names under upload_dir.
fn open_confined_dir(path: &Path, root: &Path) -> Result<(File, PathBuf), EngineError> {
    let refused = || {
        EngineError::NotFound(format!(
            "{} is not a directory under upload_dir",
            path.display()
        ))
    };
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(path)
        .map_err(|_| refused())?;
    let canon = fs::canonicalize(path).map_err(|_| refused())?;
    let (opened, resolved) = (handle.metadata()?, fs::metadata(&canon)?);
    let same = opened.dev() == resolved.dev() && opened.ino() == resolved.ino();
    if !canon.starts_with(root) || !same || !opened_inside(&handle, root) {
        return Err(refused());
    }
    Ok((handle, canon))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::media::StageDir;
    use crate::media::tests::split_dirs;

    #[test]
    fn folder_names_are_single_components() {
        let src = Path::new("/up/pics/");
        assert_eq!(folder_name(src, "").expect("default"), "pics");
        assert_eq!(folder_name(src, "trip").expect("given"), "trip");
        for bad in ["a/b", "..", "."] {
            assert!(folder_name(src, bad).is_err(), "{bad}");
        }
        assert!(folder_name(Path::new("/up/.."), "").is_err());
    }

    async fn copy(source: &Path, stage: &StageDir, cfg: &MediaConfig) -> Option<PathBuf> {
        let source = source.to_string_lossy();
        let mut budget = StageBudget::per_request(cfg);
        copy_upload_folder(&source, "", stage.path(), cfg, &mut budget)
            .await
            .ok()
    }

    #[tokio::test]
    async fn folders_are_copied_whole_into_the_stage_dir() {
        let (base, cfg) = split_dirs("folder_copy");
        let pics = cfg.upload_dir.clone().expect("upload").join("pics");
        fs::create_dir_all(pics.join("sub/empty")).expect("mkdir");
        fs::write(pics.join("a.txt"), b"aa").expect("write");
        fs::write(pics.join("sub/b.txt"), b"bbb").expect("write");
        let stage = StageDir::for_transfer(&cfg).expect("stage");
        let copied = copy(&pics, &stage, &cfg).await.expect("copy");
        assert_eq!(copied, stage.path().join("pics"));
        assert_eq!(fs::read(copied.join("a.txt")).expect("a"), b"aa");
        assert_eq!(fs::read(copied.join("sub/b.txt")).expect("b"), b"bbb");
        assert!(copied.join("sub/empty").is_dir());
        drop(stage);
        assert!(!copied.exists());
        let _ = fs::remove_dir_all(&base);
    }

    fn fill(dir: &Path, files: usize, size: usize) {
        for i in 0..files {
            fs::write(dir.join(format!("{i}")), vec![0u8; size]).expect("write");
        }
    }

    fn plant(case: &str, pics: &Path, outside: &Path) {
        fs::create_dir_all(pics).expect("mkdir");
        fs::write(pics.join("ok.txt"), b"ok").expect("write");
        match case {
            "file link" => symlink(outside.join("secret.txt"), pics.join("leak.txt")).expect("ln"),
            "folder link" => symlink(outside, pics.join("leak")).expect("ln"),
            "hard link" => {
                fs::hard_link(outside.join("secret.txt"), pics.join("leak.txt")).expect("ln")
            }
            "large file" => fill(pics, 1, 1100),
            "large total" => fill(pics, 11, 1000),
            "too deep" => {
                let deep: PathBuf = std::iter::repeat_n("d", MAX_FOLDER_DEPTH + 1).collect();
                fs::create_dir_all(pics.join(deep)).expect("mkdir");
            }
            "too many" => fill(pics, 1000, 0),
            _ => unreachable!("{case}"),
        }
    }

    #[tokio::test]
    async fn folders_breaking_upload_rules_are_refused() {
        let cases = [
            "file link",
            "folder link",
            "hard link",
            "large file",
            "large total",
            "too deep",
            "too many",
        ];
        for case in cases {
            let (base, cfg) = split_dirs("folder_refuse");
            let outside = base.join("private");
            fs::create_dir_all(&outside).expect("mkdir");
            fs::write(outside.join("secret.txt"), b"secret").expect("write");
            let pics = cfg.upload_dir.clone().expect("upload").join("pics");
            plant(case, &pics, &outside);
            let stage = StageDir::for_transfer(&cfg).expect("stage");
            assert_eq!(copy(&pics, &stage, &cfg).await, None, "{case}");
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[tokio::test]
    async fn folders_outside_the_upload_dir_are_refused() {
        let (base, cfg) = split_dirs("folder_outside");
        let outside = base.join("private");
        fs::create_dir_all(&outside).expect("mkdir");
        let upload = cfg.upload_dir.clone().expect("upload");
        symlink(&outside, upload.join("alias")).expect("ln");
        let stage = StageDir::for_transfer(&cfg).expect("stage");
        for source in [outside, upload.join("alias"), upload.join("../private")] {
            assert_eq!(copy(&source, &stage, &cfg).await, None, "{source:?}");
            assert!(!is_upload_folder(&source.to_string_lossy(), &cfg));
        }
        assert!(is_upload_folder(&upload.to_string_lossy(), &cfg));
        let _ = fs::remove_dir_all(&base);
    }
}
