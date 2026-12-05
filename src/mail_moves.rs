use crate::{
    backend::Backend,
    config::{Account, Config, folder_query},
    folders, operations,
};
use anyhow::{Context, Result, bail, ensure};
use carta_codegen::Folder;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

const SCOPE_PREFIX: &str = "carta-move-";

pub fn scoped_tag(inbox: &str, tag: &str) -> String {
    format!("{SCOPE_PREFIX}{:x}-{tag}", Sha256::digest(inbox.as_bytes()))
}

pub fn scoped_route(tag: &str) -> Option<&str> {
    let (hash, route) = tag.strip_prefix(SCOPE_PREFIX)?.split_once('-')?;
    (hash.len() == 64
        && hash
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && !route.is_empty())
    .then_some(route)
}

struct Inbox<'a> {
    account: &'a Account,
    path: PathBuf,
}

pub(crate) struct TagToggle<'a> {
    pub tag: &'a str,
    pub remove: &'a [&'a str],
}

#[derive(Debug)]
pub(crate) struct TagDelta {
    add: Option<String>,
    remove: BTreeSet<String>,
}

impl TagDelta {
    pub(crate) fn adds_tag(&self) -> bool {
        self.add.is_some()
    }

    pub(crate) fn apply_to(&self, tags: &mut Vec<String>) {
        tags.retain(|tag| !self.remove.contains(tag));
        if let Some(tag) = &self.add
            && !tags.contains(tag)
        {
            tags.push(tag.clone());
            tags.sort_unstable();
        }
    }

    pub(crate) fn remove(tag: &str) -> Self {
        Self {
            add: None,
            remove: BTreeSet::from([tag.to_owned()]),
        }
    }

    pub(crate) fn write(
        self,
        backend: &Backend,
        id: &str,
        applied: &mut BTreeMap<String, Self>,
    ) -> Result<()> {
        let add = self.add.as_deref();
        let remove = self.remove.iter().map(String::as_str).collect::<Vec<_>>();
        backend.update_tags(id, add.as_slice(), &remove)?;
        applied.insert(id.to_owned(), self);
        Ok(())
    }
}

pub(crate) fn toggle_tags(
    backend: &Backend,
    ids: &BTreeSet<String>,
    preferred_inbox: Option<&str>,
    toggle: TagToggle<'_>,
    applied: &mut BTreeMap<String, TagDelta>,
) -> Result<()> {
    for id in ids {
        let tags = backend.message_tags(id)?;
        toggle_change(preferred_inbox, &tags, &toggle).write(backend, id, applied)?;
    }
    Ok(())
}

fn toggle_change(
    preferred_inbox: Option<&str>,
    tags: &[String],
    toggle: &TagToggle<'_>,
) -> TagDelta {
    let mut remove = toggle
        .remove
        .iter()
        .map(|tag| (*tag).to_owned())
        .collect::<BTreeSet<_>>();
    remove.extend(tags.iter().filter_map(|mark| {
        let route = scoped_route(mark)?;
        (toggle.remove.contains(&route)
            && preferred_inbox.is_none_or(|inbox| *mark == scoped_tag(inbox, route)))
        .then(|| mark.clone())
    }));
    let add = if tags.iter().any(|tag| tag == toggle.tag) {
        remove.insert(toggle.tag.to_owned());
        None
    } else {
        Some(toggle.tag.to_owned())
    };
    TagDelta { add, remove }
}

pub(crate) fn stage(
    backend: &Backend,
    config: &Config,
    ids: &BTreeSet<String>,
    preferred_inbox: Option<&str>,
    toggle: TagToggle<'_>,
    routes: &[(&str, Folder)],
    applied: &mut BTreeMap<String, TagDelta>,
) -> Result<()> {
    let root = config.mail_root.as_deref().context("configure mail_root")?;
    let inboxes = configured_inboxes(root, config)?;
    let (_, role) = routes
        .iter()
        .find(|(tag, _)| *tag == toggle.tag)
        .context("unknown staged move route")?;

    let mut changes = Vec::new();
    for id in ids {
        let files = backend.message_files(id)?;
        let matching = matching_inboxes(&inboxes, &files);
        let inbox = select_inbox(&matching, preferred_inbox)?;
        move_destination(root, inbox, *role)?;
        let tags = backend.message_tags(id)?;
        let only_selected_inbox = files
            .iter()
            .all(|file| physical_folder(file).as_deref() == Some(inbox.path.as_path()));
        let delta = stage_change(
            &inbox.account.inbox,
            matching.len() == 1,
            only_selected_inbox,
            &tags,
            &toggle,
            routes,
        );
        changes.push((id, delta));
    }

    for (id, delta) in changes {
        delta.write(backend, id, applied)?;
    }
    Ok(())
}

fn stage_change(
    inbox: &str,
    unique: bool,
    only_selected_inbox: bool,
    tags: &[String],
    toggle: &TagToggle<'_>,
    routes: &[(&str, Folder)],
) -> TagDelta {
    let current = scoped_tag(inbox, toggle.tag);
    let enabled = tags.contains(&current) || (unique && tags.iter().any(|tag| tag == toggle.tag));
    let mut cleared = BTreeSet::from([toggle.tag.to_owned()]);
    for tag in toggle.remove {
        if routes.iter().any(|(route, _)| route == tag) {
            cleared.insert((*tag).to_owned());
            cleared.insert(scoped_tag(inbox, tag));
        } else if only_selected_inbox {
            cleared.insert((*tag).to_owned());
        }
    }
    let add = if enabled {
        cleared.insert(current);
        None
    } else {
        Some(current)
    };
    TagDelta {
        add,
        remove: cleared,
    }
}

struct PlannedMove {
    id: String,
    sources: Vec<operations::MaildirSource>,
    destination: PathBuf,
    consumed: BTreeSet<String>,
}

pub(crate) fn pending_query<'a>(
    inboxes: impl IntoIterator<Item = &'a str>,
    routes: &[(&str, Folder)],
) -> Option<String> {
    let inboxes = inboxes.into_iter().collect::<Vec<_>>();
    if inboxes.is_empty() || routes.is_empty() {
        return None;
    }
    let folders = inboxes
        .iter()
        .map(|inbox| folder_query(inbox))
        .collect::<Vec<_>>()
        .join(" OR ");
    let legacy = routes
        .iter()
        .map(|(tag, _)| tag_query(tag))
        .collect::<Vec<_>>()
        .join(" OR ");
    let scoped = inboxes
        .iter()
        .flat_map(|inbox| routes.iter().map(|(tag, _)| scoped_tag(inbox, tag)))
        .map(|tag| tag_query(&tag))
        .collect::<Vec<_>>()
        .join(" OR ");
    Some(format!("({scoped}) OR (({folders}) AND ({legacy}))"))
}

pub fn apply(backend: &Backend, config: &Config, routes: &[(&str, Folder)]) -> Result<()> {
    let Some(root) = config.mail_root.as_deref() else {
        return Ok(());
    };
    let inboxes = configured_inboxes(root, config)?;
    let mut ids = BTreeSet::new();
    if let Some(query) = pending_query(
        inboxes.iter().map(|inbox| inbox.account.inbox.as_str()),
        routes,
    ) {
        ids.extend(backend.message_ids(&query, false)?);
    }

    let mut planned = Vec::new();
    let mut stale = BTreeMap::<String, Vec<(&Inbox<'_>, Vec<String>)>>::new();
    for id in ids {
        let files = backend.message_files(&id)?;
        let tags = backend.message_tags(&id)?;
        let matching = matching_inboxes(&inboxes, &files);
        let legacy = routes
            .iter()
            .map(|(tag, _)| *tag)
            .filter(|&tag| tags.iter().any(|existing| existing == tag))
            .collect::<Vec<_>>();
        ensure!(
            legacy.is_empty() || matching.len() <= 1,
            "message {id} has legacy move tags and copies in multiple account inboxes; stage a move from a physical Inbox"
        );

        for inbox in &inboxes {
            let scoped = routes
                .iter()
                .map(|(tag, role)| (scoped_tag(&inbox.account.inbox, tag), *role))
                .filter(|(tag, _)| tags.contains(tag))
                .collect::<Vec<_>>();
            if !matching.iter().any(|active| active.path == inbox.path) {
                if !scoped.is_empty() {
                    let tags = scoped.into_iter().map(|(tag, _)| tag).collect();
                    stale.entry(id.clone()).or_default().push((inbox, tags));
                }
                continue;
            }
            let role = scoped.first().map(|(_, role)| *role).or_else(|| {
                routes
                    .iter()
                    .find_map(|(tag, role)| legacy.contains(tag).then_some(*role))
            });
            let Some(role) = role else {
                continue;
            };
            let destination = move_destination(root, inbox, role)?;
            let sources = files
                .iter()
                .filter(|source| physical_folder(source).as_deref() == Some(inbox.path.as_path()))
                .map(|source| operations::MaildirSource::open(source))
                .collect::<Result<Vec<_>>>()?;
            ensure!(
                !sources.is_empty(),
                "selected account Inbox no longer contains message {id}"
            );
            let consumed = scoped
                .into_iter()
                .map(|(tag, _)| tag)
                .chain(legacy.iter().map(|tag| (*tag).to_owned()))
                .collect();
            planned.push(PlannedMove {
                id: id.clone(),
                sources,
                destination,
                consumed,
            });
        }
    }

    let mut moved = BTreeMap::<String, BTreeSet<String>>::new();
    let outcome = (|| -> Result<()> {
        for plan in planned {
            for source in plan.sources {
                source.move_to(&plan.destination)?;
            }
            moved.entry(plan.id).or_default().extend(plan.consumed);
        }
        Ok(())
    })();
    backend.reindex()?;
    for (id, scopes) in stale {
        let files = backend.message_files(&id)?;
        let matching = matching_inboxes(&inboxes, &files);
        for (inbox, tags) in scopes {
            if !matching.iter().any(|active| active.path == inbox.path) {
                moved.entry(id.clone()).or_default().extend(tags);
            }
        }
    }
    for (id, tags) in moved {
        let tags = tags.iter().map(String::as_str).collect::<Vec<_>>();
        backend.clear_tags(&id, &tags)?;
    }
    outcome
}

pub(crate) fn tag_query(tag: &str) -> String {
    format!("tag:\"{}\"", tag.replace('"', "\"\""))
}

fn configured_inboxes<'a>(root: &Path, config: &'a Config) -> Result<Vec<Inbox<'a>>> {
    let mut inboxes = Vec::new();
    let mut seen = BTreeSet::new();
    for account in &config.accounts {
        let path = folders::filing_destination(root, &account.inbox, false)?;
        ensure!(
            seen.insert(path.clone()),
            "multiple accounts share the Inbox {}",
            path.display()
        );
        inboxes.push(Inbox { account, path });
    }
    Ok(inboxes)
}

fn matching_inboxes<'a>(inboxes: &'a [Inbox<'_>], files: &[PathBuf]) -> Vec<&'a Inbox<'a>> {
    let folders = files
        .iter()
        .filter(|file| fs::symlink_metadata(file).is_ok_and(|metadata| metadata.is_file()))
        .filter_map(|file| physical_folder(file))
        .collect::<BTreeSet<_>>();
    inboxes
        .iter()
        .filter(|inbox| folders.contains(&inbox.path))
        .collect()
}

fn select_inbox<'a>(matching: &[&'a Inbox<'a>], preferred: Option<&str>) -> Result<&'a Inbox<'a>> {
    if let Some(preferred) = preferred {
        return matching
            .iter()
            .copied()
            .find(|inbox| inbox.account.inbox == preferred)
            .context("selected physical account Inbox no longer contains this message");
    }
    match matching {
        [inbox] => Ok(inbox),
        [] => bail!("message has no copy in a configured account Inbox"),
        _ => {
            bail!("message has copies in multiple account inboxes; stage it from a physical Inbox")
        }
    }
}

fn move_destination(root: &Path, inbox: &Inbox<'_>, role: Folder) -> Result<PathBuf> {
    let folder = inbox
        .account
        .folder(role)
        .with_context(|| format!("configure the {role:?} folder for {}", inbox.account.name))?;
    let destination = folders::filing_destination(root, folder, false)?;
    ensure!(
        destination != inbox.path,
        "move destination is the same as the account Inbox"
    );
    Ok(destination)
}

pub fn physical_folder(file: &Path) -> Option<PathBuf> {
    let directory = file.parent()?;
    let state = directory.file_name()?.to_str()?;
    if !matches!(state, "cur" | "new") {
        return None;
    }
    fs::canonicalize(directory.parent()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTES: &[(&str, Folder)] =
        &[("to-archive", Folder::Archive), ("to-trash", Folder::Trash)];

    #[test]
    fn pending_query_pairs_known_scoped_marks_with_inbox_filtered_legacy_marks() {
        let inboxes = ["one/Inbox", "two/\"Inbox"];
        let routes = [
            ("to-archive", Folder::Archive),
            ("to-\"trash", Folder::Trash),
        ];
        let expected = format!(
            "(tag:\"{}\" OR tag:\"{}\" OR tag:\"{}\" OR tag:\"{}\") OR ((folder:\"one/Inbox\" OR folder:\"two/\"\"Inbox\") AND (tag:\"to-archive\" OR tag:\"to-\"\"trash\"))",
            scoped_tag(inboxes[0], routes[0].0),
            scoped_tag(inboxes[0], "to-\"\"trash"),
            scoped_tag(inboxes[1], routes[0].0),
            scoped_tag(inboxes[1], "to-\"\"trash"),
        );
        assert_eq!(pending_query(inboxes, &routes), Some(expected));
        assert_eq!(pending_query([], &routes), None);
        assert_eq!(pending_query(inboxes, &[]), None);
    }

    #[test]
    fn scoped_tags_have_stable_lowercase_sha256_keys() {
        let tag = scoped_tag("Inbox", "to-archive");
        assert_eq!(
            tag,
            "carta-move-94835ea2fcf775cd77cb9c9cee01b5cbd9bc515467aab1215f48a5ade9ca5274-to-archive"
        );
        assert_eq!(scoped_route(&tag), Some("to-archive"));
        assert_eq!(scoped_route("carta-move-abc-to-archive"), None);
        assert_eq!(scoped_route("to-archive"), None);
    }

    #[test]
    fn staging_clears_conflicts_only_for_the_selected_inbox_and_migrates_legacy() {
        let existing = vec![scoped_tag("two/Inbox", "to-trash"), "to-archive".to_owned()];
        let TagDelta { add, remove } = stage_change(
            "one/Inbox",
            false,
            false,
            &existing,
            &TagToggle {
                tag: "to-archive",
                remove: &["to-trash", "spam-review", "unread"],
            },
            ROUTES,
        );
        assert_eq!(add, Some(scoped_tag("one/Inbox", "to-archive")));
        assert!(remove.contains("to-archive"));
        assert!(remove.contains("to-trash"));
        assert!(remove.contains(&scoped_tag("one/Inbox", "to-trash")));
        assert!(!remove.contains(&scoped_tag("two/Inbox", "to-trash")));
        assert!(!remove.contains("spam-review"));
        assert!(!remove.contains("unread"));

        let TagDelta { add, remove } = stage_change(
            "one/Inbox",
            true,
            true,
            &existing,
            &TagToggle {
                tag: "to-archive",
                remove: &[],
            },
            ROUTES,
        );
        assert!(add.is_none());
        assert!(remove.contains("to-archive"));
        assert!(remove.contains(&scoped_tag("one/Inbox", "to-archive")));
    }

    #[test]
    fn toggle_delta_removes_only_selected_scoped_conflicts() {
        let other_scope = scoped_tag("two/Inbox", "to-trash");
        let existing = vec![
            scoped_tag("one/Inbox", "to-trash"),
            other_scope.clone(),
            "to-trash".to_owned(),
            "unread".to_owned(),
        ];
        let toggle = TagToggle {
            tag: "spam-review",
            remove: &["to-trash", "unread"],
        };

        let mut tags = existing.clone();
        toggle_change(Some("one/Inbox"), &existing, &toggle).apply_to(&mut tags);
        assert_eq!(tags, [other_scope, "spam-review".to_owned()]);

        let mut tags = existing;
        toggle_change(None, &tags, &toggle).apply_to(&mut tags);
        assert_eq!(tags, ["spam-review"]);
        toggle_change(None, &tags, &toggle).apply_to(&mut tags);
        assert!(tags.is_empty());
    }

    #[test]
    fn a_stale_explicit_inbox_does_not_fall_back_to_the_remaining_copy() {
        let account: Account = toml::from_str("name = 'Two'\ninbox = 'two/Inbox'").unwrap();
        let matching = Inbox {
            path: PathBuf::from("/mail/two/Inbox"),
            account: &account,
        };
        assert!(select_inbox(&[&matching], Some("one/Inbox")).is_err());
        assert_eq!(
            select_inbox(&[&matching], None).unwrap().account.inbox,
            "two/Inbox"
        );
    }

    #[test]
    fn retries_cleanup_for_a_scoped_move_already_outside_the_inbox() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().join("mail");
        let message = b"From: sender@example.invalid\r\nMessage-ID: <retry@example.invalid>\r\nSubject: Archived retry\r\n\r\nAlready moved.\r\n";
        let archive = operations::write_maildir(&root.join("one/Archive"), message, "S")?;
        let notmuch_config = directory.path().join("notmuch-config");
        fs::write(
            &notmuch_config,
            format!(
                "[database]\npath={}\n[user]\nname=Test\nprimary_email=reader@example.invalid\n[new]\ntags=inbox;\n",
                root.display()
            ),
        )?;
        let backend = Backend::new(Some(notmuch_config));
        backend.reindex()?;
        let config = Config {
            mail_root: Some(root),
            accounts: vec![toml::from_str(
                "name = 'One'\ninbox = 'one/Inbox'\narchive = 'one/Archive'",
            )?],
            ..Config::default()
        };
        let id = "retry@example.invalid";
        let scoped = scoped_tag("one/Inbox", "to-archive");
        backend.update_tags(id, &[&scoped, "to-trash"], &[])?;

        apply(&backend, &config, ROUTES)?;
        let tags = backend.message_tags(id)?;
        assert!(!tags.contains(&scoped));
        assert!(tags.iter().any(|tag| tag == "to-trash"));
        assert_eq!(backend.message_files(id)?, [archive]);
        Ok(())
    }
}
