use anyhow::{Context, Result, ensure};
use carta_codegen::Folder;
use lettre::message::Mailbox;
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
    pub open_command: Vec<String>,
    pub browser_command: Vec<String>,
    pub accounts: Vec<Account>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub name: String,
    #[serde(default)]
    pub address: String,
    pub display_name: Option<String>,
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
    pub fn sender(&self) -> Result<Mailbox> {
        let address = self.address.trim_matches([' ', '\t']);
        ensure!(
            !address.chars().any(char::is_control),
            "invalid account email address"
        );
        let email = address.parse().context("invalid account email address")?;
        Ok(Mailbox::new(self.sender_name()?.map(str::to_owned), email))
    }

    fn sender_name(&self) -> Result<Option<&str>> {
        let Some(name) = self.display_name.as_deref() else {
            return Ok(None);
        };
        ensure!(
            !name.trim().is_empty()
                && !name
                    .chars()
                    .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}')),
            "invalid display_name for {}",
            self.name
        );
        Ok(Some(name.trim()))
    }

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
        expand_executable(&mut config.move_command).context("expand move_command")?;
        expand_executable(&mut config.sync_command).context("expand sync_command")?;
        expand_executable(&mut config.open_command).context("expand open_command")?;
        expand_executable(&mut config.browser_command).context("expand browser_command")?;
        let mut names = HashSet::new();
        let mut inboxes = HashSet::new();
        for account in &mut config.accounts {
            expand_executable(&mut account.send_command)
                .with_context(|| format!("expand send_command for {}", account.name))?;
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
            account.sender_name()?;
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

fn expand_executable(command: &mut [String]) -> Result<()> {
    if let Some(executable) = command.first_mut()
        && executable.starts_with("~/")
    {
        *executable = expand_home(PathBuf::from(executable.as_str()))?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("expanded executable path is not UTF-8"))?;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_a_named_sender_and_rejects_invalid_display_names() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let profile = directory.path().join("carta.toml");
        let base = r#"
read_only = true
[[accounts]]
name = "Work"
address = "reader@example.invalid"
inbox = "Inbox"
"#;
        for (name, expected) in [
            ("  Élodie, Support  ", Some("Élodie, Support")),
            (" ", None),
            ("Reader\nBcc: user@example.invalid", None),
            ("Reader\u{2028}Support", None),
        ] {
            let value = toml::Value::String(name.into());
            fs::write(&profile, format!("{base}display_name = {value}\n"))?;
            let result = Config::load(Some(&profile), false);
            if let Some(expected) = expected {
                let sender = result?.accounts[0].sender()?;
                assert_eq!(sender.name.as_deref(), Some(expected));
                assert_eq!(sender.email.to_string(), "reader@example.invalid");
            } else {
                let Err(error) = result else {
                    panic!("accepted {name:?}")
                };
                assert!(error.to_string().contains("invalid display_name for Work"));
            }
        }
        Ok(())
    }

    #[test]
    fn expands_only_the_executable_in_each_configured_command() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let profile = directory.path().join("carta.toml");
        fs::write(
            &profile,
            r#"
move_command = ["~/.neomutt/scripts/apply moves", "~/move-argument"]
sync_command = ["~/.neomutt/scripts/mailsync", "~/sync-argument"]
open_command = ["~/.neomutt/scripts/open", "~/open-argument"]
browser_command = ["~/.neomutt/scripts/browser", "~/browser-argument"]
editor = "~/bin/editor"

[[accounts]]
name = "Work"
address = "reader@example.invalid"
inbox = "Inbox"
send_command = ["~/.neomutt/scripts/send", "~/send-argument"]
"#,
        )?;
        let config = Config::load(Some(&profile), false)?;
        let home = env::home_dir().context("locate test home directory")?;
        for (command, executable, argument) in [
            (config.move_command, "apply moves", "~/move-argument"),
            (config.sync_command, "mailsync", "~/sync-argument"),
            (config.open_command, "open", "~/open-argument"),
            (config.browser_command, "browser", "~/browser-argument"),
            (
                config.accounts.into_iter().next().unwrap().send_command,
                "send",
                "~/send-argument",
            ),
        ] {
            assert_eq!(
                Path::new(&command[0]),
                home.join(".neomutt/scripts").join(executable)
            );
            assert_eq!(command[1..], [argument]);
        }
        assert_eq!(config.editor.as_deref(), Some("~/bin/editor"));

        for executable in ["notmuch", "some/~", "~other/bin/tool", "~"] {
            let mut command = [executable.to_owned()];
            expand_executable(&mut command)?;
            assert_eq!(command, [executable]);
        }
        Ok(())
    }
}
