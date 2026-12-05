// SPDX-License-Identifier: AGPL-3.0-only
//! Node scope: files under the managed directory.
use std::{
    collections::HashSet,
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

use bn_proto::agent::{ManagedFile, NodeSpec};

use super::Report;

/// A relative path that stays inside the managed directory.
fn safe_path(root: &Path, relative: &str) -> Option<PathBuf> {
    let path = Path::new(relative);
    let plain = !relative.is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)));
    plain.then(|| root.join(path))
}

fn write(path: &Path, file: &ManagedFile) -> std::io::Result<bool> {
    let mode = if file.mode == 0 { 0o600 } else { file.mode & 0o777 };
    let unchanged = fs::read(path).is_ok_and(|current| current == file.content)
        && fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o777 == mode);
    if unchanged {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bn-new");
    let staged = path.with_file_name(name);
    let _ = fs::remove_file(&staged);
    let mut out = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&staged)?;
    out.write_all(&file.content)?;
    // The mode given at creation is narrowed by the umask.
    out.set_permissions(fs::Permissions::from_mode(mode))?;
    fs::rename(&staged, path)?;
    Ok(true)
}

/// Relative paths of every file under the managed directory.
pub fn list_files(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            // `file_type` does not follow symlinks, so a link cannot lead the walk outside.
            match entry.file_type() {
                Ok(t) if t.is_dir() => pending.push(entry.path()),
                Ok(_) => {
                    if let Ok(relative) = entry.path().strip_prefix(root) {
                        found.push(relative.to_string_lossy().into_owned());
                    }
                }
                Err(_) => {}
            }
        }
    }
    found.sort();
    found
}

pub fn apply_node(root: &Path, spec: &NodeSpec, deletions: bool) -> Report {
    let mut report = Report::default();
    let mut wanted = HashSet::new();
    for file in &spec.files {
        let Some(path) = safe_path(root, &file.path) else {
            report.error(format!("refused file path `{}`", file.path));
            continue;
        };
        wanted.insert(file.path.clone());
        match write(&path, file) {
            Ok(true) => report.changed += 1,
            Ok(false) => {}
            Err(e) => report.error(format!("writing `{}`: {e}", file.path)),
        }
    }
    if deletions {
        for extra in list_files(root).into_iter().filter(|f| !wanted.contains(f)) {
            match fs::remove_file(root.join(&extra)) {
                Ok(()) => report.changed += 1,
                Err(e) => report.error(format!("removing `{extra}`: {e}")),
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, content: &str) -> ManagedFile {
        ManagedFile { path: path.into(), content: content.into(), mode: 0 }
    }

    #[test]
    fn writes_updates_and_removes_files() {
        let root = crate::testing::tempdir().join("files");
        let spec = NodeSpec { files: vec![file("traefik/a.yml", "1"), file("b", "2")], ..Default::default() };
        assert_eq!(apply_node(&root, &spec, true), Report { changed: 2, errors: vec![] });
        assert_eq!(apply_node(&root, &spec, true).changed, 0, "a second pass does nothing");
        assert_eq!(fs::metadata(root.join("b")).unwrap().permissions().mode() & 0o777, 0o600);

        let next = NodeSpec { files: vec![file("traefik/a.yml", "3")], ..Default::default() };
        assert_eq!(apply_node(&root, &next, true).changed, 2);
        assert_eq!(list_files(&root), ["traefik/a.yml"]);
        assert_eq!(fs::read_to_string(root.join("traefik/a.yml")).unwrap(), "3");
    }

    #[test]
    fn nothing_is_removed_while_deletions_are_held() {
        let root = crate::testing::tempdir().join("files");
        apply_node(&root, &NodeSpec { files: vec![file("keep", "1")], ..Default::default() }, true);
        let report = apply_node(&root, &NodeSpec { files: vec![file("new", "2")], ..Default::default() }, false);
        assert_eq!(report.changed, 1);
        assert_eq!(list_files(&root), ["keep", "new"]);
    }

    #[test]
    fn paths_cannot_escape_the_managed_directory() {
        let base = crate::testing::tempdir();
        let root = base.join("files");
        let spec = NodeSpec {
            files: vec![file("../escape", "x"), file("/etc/passwd", "x"), file("a/../../b", "x"), file("", "x")],
            ..Default::default()
        };
        let report = apply_node(&root, &spec, true);
        assert_eq!((report.changed, report.errors.len()), (0, 4));
        assert!(!base.join("escape").exists() && !base.join("b").exists());
    }
}
