use crate::{config::Account, draft, operations};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

pub struct DraftSession {
    pub account: usize,
    pub text: String,
    submission: Submission,
    source: Option<PathBuf>,
}

enum Submission {
    Editing,
    Unknown(PathBuf),
    Accepted {
        recovery: PathBuf,
        sent_copy: SentCopy,
    },
}

enum SentCopy {
    Pending { folder: PathBuf, bytes: Vec<u8> },
    Filing(operations::MaildirWrite),
    Filed,
}

pub struct EditorJob {
    editor: String,
    directory: TempDir,
}

impl EditorJob {
    pub fn finish(self) -> Result<String> {
        let file = self.directory.path().join("draft.eml");
        let result = operations::edit(&self.editor, &file)
            .and_then(|()| fs::read_to_string(&file).context("read edited draft"));
        if result.is_err() && file.is_file() {
            let directory = self.directory.keep();
            return result.with_context(|| {
                format!(
                    "editor buffer kept at {}",
                    directory.join("draft.eml").display()
                )
            });
        }
        result
    }
}

impl DraftSession {
    pub fn new(account: usize, text: String) -> Self {
        Self {
            account,
            text,
            submission: Submission::Editing,
            source: None,
        }
    }

    pub fn with_source(mut self, source: PathBuf) -> Self {
        self.source = Some(source);
        self
    }

    pub fn postpone(&self, folder: &Path) -> Result<PathBuf> {
        self.ensure_editable()?;
        if let Some(source) = &self.source
            && operations::replace_maildir_draft(folder, source, self.text.as_bytes())?
        {
            return Ok(source.clone());
        }
        operations::write_maildir(folder, self.text.as_bytes(), "DS")
    }

    pub fn editor_job(&self, editor: String) -> Result<EditorJob> {
        self.ensure_editable()?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("carta-editor-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(fs::Permissions::from_mode(0o700));
        }
        let directory = builder
            .tempdir()
            .context("create private editor directory")?;
        fs::write(directory.path().join("draft.eml"), self.text.as_bytes())
            .context("write editor buffer")?;
        Ok(EditorJob { editor, directory })
    }

    pub fn ensure_editable(&self) -> Result<()> {
        ensure!(
            matches!(self.submission, Submission::Editing),
            "submission already attempted"
        );
        Ok(())
    }

    pub fn submit(&mut self, account: &Account, sent_folder: Option<&Path>) -> Result<()> {
        self.submit_with_recovery(account, sent_folder, recovery_copy)
    }

    fn submit_with_recovery(
        &mut self,
        account: &Account,
        sent_folder: Option<&Path>,
        recover: impl FnOnce(&[u8]) -> Result<PathBuf>,
    ) -> Result<()> {
        match &self.submission {
            Submission::Editing => {}
            Submission::Unknown(path) => bail!(
                "submission outcome is unknown. Verify delivery before retrying. Recovery: {}",
                path.display()
            ),
            Submission::Accepted { .. } => return self.finish_sent(),
        }

        let (program, args) = account
            .send_command
            .split_first()
            .context("configure a send command")?;
        let bytes = draft::prepare(&self.text, &account.address)?;
        let recovery = recover(&bytes)?;
        self.submission = Submission::Unknown(recovery.clone());
        operations::pipe(program, args, &bytes).with_context(|| {
            format!(
                "submission outcome is unknown. Recovery: {}",
                recovery.display()
            )
        })?;
        let sent_copy = sent_folder.map_or(SentCopy::Filed, |folder| SentCopy::Pending {
            folder: folder.to_owned(),
            bytes: without_bcc(&bytes),
        });
        self.submission = Submission::Accepted {
            recovery,
            sent_copy,
        };
        self.finish_sent()
    }

    fn finish_sent(&mut self) -> Result<()> {
        let Submission::Accepted {
            recovery,
            sent_copy,
        } = &mut self.submission
        else {
            bail!("message has no confirmed delivery");
        };
        if let SentCopy::Pending { folder, bytes } = sent_copy {
            *sent_copy = SentCopy::Filing(
                operations::MaildirWrite::stage(folder, bytes, "S")
                    .context("message accepted. Sent filing can be retried")?,
            );
        }
        if let SentCopy::Filing(write) = sent_copy {
            write
                .finish()
                .context("message accepted. Sent filing can be retried")?;
            *sent_copy = SentCopy::Filed;
        }
        if let Some(source) = &self.source {
            remove_if_present(source).with_context(|| {
                format!(
                    "message accepted. Original draft removal can be retried: {}",
                    source.display()
                )
            })?;
            self.source = None;
        }
        remove_if_present(recovery).with_context(|| {
            format!(
                "message accepted. Recovery cleanup can be retried: {}",
                recovery.display()
            )
        })?;
        Ok(())
    }
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn recovery_copy(bytes: &[u8]) -> Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/state")))
        .context("locate Carta state directory")?;
    let directory = base.join("carta/submissions");
    fs::create_dir_all(&directory)?;
    save_recovery(&directory, bytes)
}

fn save_recovery(directory: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let mut recovery = tempfile::Builder::new()
        .prefix("submission-")
        .suffix(".eml")
        .tempfile_in(directory)?;
    recovery.write_all(bytes)?;
    recovery.as_file().sync_all()?;
    let (_, path) = recovery.keep().map_err(|error| error.error)?;
    Ok(path)
}

fn without_bcc(bytes: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(bytes.len());
    let mut headers = true;
    let mut bcc = false;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if headers {
            if line == b"\r\n" || line == b"\n" {
                headers = false;
                bcc = false;
            } else if !line.starts_with(b" ") && !line.starts_with(b"\t") {
                bcc = line
                    .get(..4)
                    .is_some_and(|name| name.eq_ignore_ascii_case(b"bcc:"));
            }
        }
        if !bcc {
            output.extend_from_slice(line);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: &str =
        "To: reader@example.org\nBcc: private@example.org\nSubject: Follow-up\n\nThank you.\n";

    #[test]
    fn postponing_replaces_only_the_matching_drafts_message() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("Drafts");
        let original = operations::write_maildir(&folder, b"Old draft", "DS")?;
        let session = DraftSession::new(0, MESSAGE.into()).with_source(original.clone());
        assert_eq!(session.postpone(&folder)?, original);
        assert_eq!(fs::read(&original)?, MESSAGE.as_bytes());
        assert_eq!(fs::read_dir(folder.join("cur"))?.count(), 1);

        let other = root.path().join("OtherDrafts");
        let copy = session.postpone(&other)?;
        assert!(copy.starts_with(&other));
        fs::remove_file(original)?;
        let recreated = session.postpone(&folder)?;
        assert_ne!(recreated, copy);
        assert_eq!(fs::read(recreated)?, MESSAGE.as_bytes());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn retries_filing_and_source_removal_without_resubmitting_or_refiling() -> Result<()> {
        let root = tempfile::tempdir()?;
        let drafts = root.path().join("Drafts");
        let sent = root.path().join("Sent");
        let log = root.path().join("transport-log");
        let source = operations::write_maildir(&drafts, MESSAGE.as_bytes(), "DS")?;
        let mut session = DraftSession::new(0, MESSAGE.into()).with_source(source.clone());
        let account = account(&log, "cat >> \"$1\"");
        let recovery = |bytes: &[u8]| save_recovery(root.path(), bytes);

        fs::write(&sent, "temporarily blocked")?;
        let error = session
            .submit_with_recovery(&account, Some(&sent), recovery)
            .unwrap_err();
        assert!(error.to_string().contains("Sent filing"));
        assert!(source.is_file());
        assert!(session.postpone(&drafts).is_err());

        fs::remove_file(&sent)?;
        fs::remove_file(&source)?;
        fs::create_dir(&source)?;
        let error = session
            .submit_with_recovery(&account, Some(&sent), recovery)
            .unwrap_err();
        assert!(error.to_string().contains("Original draft removal"));
        assert_eq!(fs::read_dir(sent.join("cur"))?.count(), 1);

        fs::remove_dir(&source)?;
        fs::write(&source, MESSAGE)?;
        session.submit_with_recovery(&account, Some(&sent), recovery)?;
        assert!(!source.exists());
        let filed = fs::read_dir(sent.join("cur"))?.next().unwrap()?.path();
        assert_eq!(fs::read_dir(sent.join("cur"))?.count(), 1);
        assert!(!fs::read_to_string(filed)?.contains("Bcc:"));
        assert_eq!(
            fs::read_to_string(log)?
                .matches("Subject: Follow-up")
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn unknown_delivery_preserves_recovery_and_disallows_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let account = account(&root.path().join("transport-log"), "cat >> \"$1\"; exit 1");
        let mut session = DraftSession::new(0, MESSAGE.into());
        let error = session
            .submit_with_recovery(&account, None, |bytes| save_recovery(root.path(), bytes))
            .unwrap_err();
        assert!(error.to_string().contains("submission outcome is unknown"));
        let Submission::Unknown(recovery) = &session.submission else {
            panic!("expected an unknown submission outcome");
        };
        assert!(fs::read_to_string(recovery)?.contains("Subject: Follow-up"));
        assert!(session.postpone(&root.path().join("Drafts")).is_err());
        assert!(session.editor_job("false".into()).is_err());
        assert!(
            session
                .submit_with_recovery(&account, None, |_| panic!("must not retry"))
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    fn account(log: &Path, command: &str) -> Account {
        Account {
            name: "Work".into(),
            address: "sender@example.com".into(),
            inbox: "Inbox".into(),
            archive: None,
            trash: None,
            drafts: Some("Drafts".into()),
            starred: None,
            sent: Some("Sent".into()),
            send_command: vec![
                "sh".into(),
                "-c".into(),
                command.into(),
                "sh".into(),
                log.to_string_lossy().into_owned(),
            ],
            copy_sent: true,
        }
    }
}
