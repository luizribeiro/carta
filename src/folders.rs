use crate::config::Account;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

pub fn discover(root: &Path) -> Vec<String> {
    discover_until(root, || false)
}

pub fn discover_until(root: &Path, cancelled: impl Fn() -> bool) -> Vec<String> {
    let mut folders = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        if cancelled() {
            return Vec::new();
        }
        if is_maildir(&directory)
            && let Ok(relative) = directory.strip_prefix(root)
            && let Some(name) = relative.to_str().filter(|name| !name.is_empty())
        {
            folders.push(name.to_owned());
        }
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        pending.extend(
            entries
                .flatten()
                .take_while(|_| !cancelled())
                .filter_map(|entry| {
                    if matches!(
                        entry.file_name().to_str()?,
                        "cur" | "new" | "tmp" | ".notmuch"
                    ) || !entry.file_type().ok()?.is_dir()
                    {
                        return None;
                    }
                    Some(entry.path())
                }),
        );
    }
    if cancelled() {
        return Vec::new();
    }
    folders.sort_unstable();
    folders
}

pub fn owner(folder: &str, accounts: &[Account]) -> Option<usize> {
    let path = Path::new(folder);
    let mut candidates = accounts.iter().enumerate().filter(|(_, account)| {
        Path::new(&account.inbox)
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty() && path.starts_with(parent))
    });
    let first = candidates.next()?.0;
    candidates.next().is_none().then_some(first)
}

pub fn filing_destination(root: &Path, folder: &str, discovered: bool) -> Result<PathBuf> {
    let root = root.canonicalize().context("resolve Maildir root")?;
    let mut destination = root.clone();
    for component in Path::new(folder).components() {
        let Component::Normal(name) = component else {
            bail!("invalid Maildir folder path")
        };
        destination.push(name);
        match destination.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(metadata) if metadata.is_symlink() && !discovered => {
                destination = destination
                    .canonicalize()
                    .context("resolve configured Maildir folder")?;
                ensure!(
                    destination.starts_with(&root) && destination.is_dir(),
                    "destination is outside Maildir root"
                );
            }
            Err(error) if error.kind() == ErrorKind::NotFound && !discovered => {}
            Ok(_) => bail!("destination folder changed or is not a directory"),
            Err(error) => return Err(error).context("inspect destination folder"),
        }
    }
    ensure!(destination != root, "select a Maildir folder");
    if discovered {
        ensure!(
            is_maildir(&destination),
            "discovered destination is no longer a Maildir"
        );
    }
    Ok(destination)
}

fn is_maildir(directory: &Path) -> bool {
    ["cur", "new", "tmp"].iter().all(|name| {
        directory
            .join(name)
            .symlink_metadata()
            .is_ok_and(|entry| entry.is_dir())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_nested_folders_without_scanning_message_or_index_storage() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path();
        for folder in [
            "Projects",
            "one/Inbox",
            "one/Inbox/.sub",
            "one/Inbox/new/fake",
            ".notmuch/fake",
        ] {
            for state in ["cur", "new", "tmp"] {
                fs::create_dir_all(root.join(folder).join(state)).unwrap();
            }
        }
        fs::create_dir(root.join("Incomplete")).unwrap();
        assert_eq!(discover(root), ["Projects", "one/Inbox", "one/Inbox/.sub"]);
    }

    #[test]
    fn stops_discovery_when_cancelled() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path();
        for name in ["cur", "new", "tmp"] {
            fs::create_dir_all(root.join("Projects").join(name)).unwrap();
        }
        assert!(discover_until(root, || true).is_empty());
        assert_eq!(discover_until(root, || false), ["Projects"]);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_discovered_folder_replaced_with_another_maildir() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().join("mail");
        let old = root.join("Projects");
        let target = tree.path().join("other");
        for folder in [&old, &target] {
            for state in ["cur", "new", "tmp"] {
                fs::create_dir_all(folder.join(state)).unwrap();
            }
        }
        assert!(filing_destination(&root, "Projects", true).is_ok());
        fs::rename(&old, root.join("moved")).unwrap();
        std::os::unix::fs::symlink(&target, &old).unwrap();
        assert!(filing_destination(&root, "Projects", true).is_err());
        assert!(filing_destination(&root, "Projects", false).is_err());
    }
}
