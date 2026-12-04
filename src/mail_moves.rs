use crate::{
    backend::Backend,
    config::{Config, folder_query},
    folders, operations,
};
use anyhow::{Context, Result, ensure};
use carta_codegen::Folder;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

pub fn apply(backend: &Backend, config: &Config, routes: &[(&str, Folder)]) -> Result<()> {
    let Some(root) = &config.mail_root else {
        return Ok(());
    };
    let mut planned = BTreeMap::new();
    for account in &config.accounts {
        let inbox = root.join(&account.inbox);
        if !inbox.exists() {
            continue;
        }
        let inbox = fs::canonicalize(inbox).context("resolve account Inbox")?;
        for &(tag, role) in routes {
            let Some(folder) = account.folder(role) else {
                continue;
            };
            let query = format!(
                "{} AND tag:\"{}\"",
                folder_query(&account.inbox),
                tag.replace('"', "\"\"")
            );
            for id in backend.message_ids(&query)? {
                check_scope(backend, config, &id)?;
                for source in backend.message_files(&id)? {
                    if physical_folder(&source).as_deref() == Some(inbox.as_path()) {
                        if let std::collections::btree_map::Entry::Vacant(entry) =
                            planned.entry(source.clone())
                        {
                            entry.insert((
                                id.clone(),
                                operations::MaildirSource::open(&source)?,
                                folders::filing_destination(root, folder, false)?,
                            ));
                        }
                    }
                }
            }
        }
    }
    let mut moved = BTreeSet::new();
    for (id, source, destination) in planned.into_values() {
        source.move_to(&destination)?;
        moved.insert(id);
    }
    backend.reindex()?;
    let tags: Vec<_> = routes.iter().map(|(tag, _)| *tag).collect();
    for id in moved {
        backend.clear_tags(&id, &tags)?;
    }
    Ok(())
}

pub fn check_scope(backend: &Backend, config: &Config, id: &str) -> Result<()> {
    let Some(root) = &config.mail_root else {
        return Ok(());
    };
    let files = backend.message_files(id)?;
    let folders: std::collections::BTreeSet<_> = files
        .iter()
        .filter_map(|file| physical_folder(file))
        .collect();
    let matching_inboxes = config
        .accounts
        .iter()
        .filter_map(|account| fs::canonicalize(root.join(&account.inbox)).ok())
        .filter(|inbox| folders.contains(inbox))
        .take(2)
        .count();
    ensure!(
        matching_inboxes < 2,
        "message has copies in multiple account inboxes. Use l in the physical mailbox to move one copy"
    );
    Ok(())
}

pub fn physical_folder(file: &Path) -> Option<PathBuf> {
    let directory = file.parent()?;
    let state = directory.file_name()?.to_str()?;
    if !matches!(state, "cur" | "new") {
        return None;
    }
    fs::canonicalize(directory.parent()?).ok()
}
