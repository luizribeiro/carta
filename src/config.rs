use anyhow::{Context, Result, ensure};
use carta_codegen::Folder;
use serde::Deserialize;
use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub notmuch_config: Option<PathBuf>,
    pub read_only: bool,
    pub refresh_seconds: Option<u64>,
    pub mail_root: Option<PathBuf>,
    pub editor: Option<String>,
    pub move_command: Vec<String>,
    pub sync_command: Vec<String>,
    pub browser_command: Vec<String>,
    pub accounts: Vec<Account>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub name: String,
    #[serde(default)]
    pub address: String,
    pub inbox: String,
    pub archive: Option<String>,
    pub trash: Option<String>,
    pub drafts: Option<String>,
    pub starred: Option<String>,
    pub sent: Option<String>,
    #[serde(default)]
    pub send_command: Vec<String>,
    #[serde(default)]
    pub copy_sent: bool,
}

impl Account {
    pub fn folder(&self, role: Folder) -> Option<&str> {
        match role {
            Folder::Inbox => Some(&self.inbox),
            Folder::Archive => self.archive.as_deref(),
            Folder::Trash => self.trash.as_deref(),
            Folder::Drafts => self.drafts.as_deref(),
            Folder::Starred => self.starred.as_deref(),
            Folder::Sent => self.sent.as_deref(),
        }
    }
}

impl Config {
    pub fn load(explicit: Option<&Path>, read_only: bool) -> Result<Self> {
        let default = env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|home| home.join(".config")))
            .map(|dir| dir.join("carta/config.toml"));
        let Some(path) = explicit.or(default.as_deref()) else {
            return Ok(Self {
                read_only,
                ..Self::default()
            });
        };
        let content = match fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if explicit.is_none() && err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    read_only,
                    ..Self::default()
                });
            }
            Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
        };
        let mut config: Self =
            toml::from_str(&content).with_context(|| format!("parse {}", path.display()))?;
        config.read_only |= read_only;
        config.mail_root = config.mail_root.map(expand_home).transpose()?;
        config.notmuch_config = config.notmuch_config.map(expand_home).transpose()?;
        let mut names = HashSet::new();
        let mut inboxes = HashSet::new();
        for account in &config.accounts {
            ensure!(
                !account.name.trim().is_empty() && names.insert(&account.name),
                "account names must be nonempty and unique"
            );
            ensure!(
                inboxes.insert(Path::new(&account.inbox)),
                "configured Inbox folders must be distinct"
            );
            ensure!(
                (config.read_only || !account.address.trim().is_empty())
                    && !account.address.contains(['\r', '\n', '<', '>']),
                "invalid account address"
            );
            ensure!(
                config.read_only || !account.send_command.is_empty(),
                "missing send_command for {}",
                account.name
            );
            ensure!(
                !account.copy_sent || account.sent.is_some(),
                "missing Sent folder for {}",
                account.name
            );
            for role in [
                Folder::Inbox,
                Folder::Archive,
                Folder::Trash,
                Folder::Drafts,
                Folder::Sent,
                Folder::Starred,
            ] {
                if let Some(folder) = account.folder(role) {
                    ensure!(
                        !folder.is_empty()
                            && Path::new(folder)
                                .components()
                                .all(|part| matches!(part, std::path::Component::Normal(_))),
                        "account folders must be relative Maildir paths"
                    );
                }
            }
        }
        Ok(config)
    }
}

fn expand_home(path: PathBuf) -> Result<PathBuf> {
    if let Ok(relative) = path.strip_prefix("~") {
        return Ok(env::home_dir()
            .context("cannot expand ~ without a home directory")?
            .join(relative));
    }
    Ok(path)
}

pub fn folder_query(name: &str) -> String {
    format!("folder:\"{}\"", name.replace('"', "\"\""))
}
