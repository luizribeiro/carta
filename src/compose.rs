use crate::{config::Account, draft, loader::Cancellation, operations};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use tempfile::TempDir;

pub use crate::draft::OutgoingAttachment;

pub struct DraftSession {
    pub account: usize,
    pub text: Arc<String>,
    submission: Submission,
    source: Option<Arc<operations::MaildirSource>>,
    attachments: Vec<OutgoingAttachment>,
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

enum Recovery {
    Created(PathBuf),
    Existing(PathBuf),
}

pub struct EditorPreparation {
    editor: String,
    text: Arc<String>,
    source: Option<Arc<operations::MaildirSource>>,
}

impl EditorPreparation {
    pub fn stage(self, cancel: &Cancellation) -> Result<EditorJob> {
        ensure_source_editable(self.source.as_deref())?;
        ensure!(!cancel.is_cancelled(), "cancelled");
        let directory = operations::private_temp_dir("carta-editor-")
            .context("create private editor directory")?;
        ensure!(!cancel.is_cancelled(), "cancelled");
        fs::write(directory.path().join("draft.eml"), self.text.as_bytes())
            .context("write editor buffer")?;
        Ok(EditorJob {
            editor: self.editor,
            directory,
        })
    }
}

pub struct EditorJob {
    editor: String,
    directory: TempDir,
}

impl EditorJob {
    pub fn finish_with(
        self,
        run: impl FnOnce(&mut std::process::Command) -> Result<()>,
    ) -> Result<String> {
        let file = self.directory.path().join("draft.eml");
        let result = operations::editor_command(&self.editor, &file)
            .and_then(|mut command| run(&mut command))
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
            text: Arc::new(text),
            submission: Submission::Editing,
            source: None,
            attachments: Vec::new(),
        }
    }

    pub fn with_source(mut self, source: operations::MaildirSource) -> Self {
        self.source = Some(Arc::new(source));
        self
    }

    pub fn postpone(&self, folder: &Path) -> Result<PathBuf> {
        self.ensure_editable()?;
        let packaged;
        let bytes = if self.attachments.is_empty() {
            self.text.as_bytes()
        } else {
            packaged = draft::attachment_draft(&self.text, &self.attachments)?;
            &packaged
        };
        if let Some(source) = &self.source
            && let Some(path) = source.replace_draft(folder, bytes)?
        {
            return Ok(path);
        }
        operations::write_maildir(folder, bytes, "DS")
    }

    pub fn add_attachment(&mut self, attachment: OutgoingAttachment) -> Result<()> {
        self.ensure_editable()?;
        attachment.validate()?;
        self.attachments.push(attachment);
        Ok(())
    }

    pub fn restore_attachments(&mut self, attachments: Vec<OutgoingAttachment>) -> Result<()> {
        ensure!(
            matches!(self.submission, Submission::Editing),
            "submission already attempted"
        );
        for attachment in &attachments {
            attachment.validate()?;
        }
        self.attachments = attachments;
        Ok(())
    }

    #[cfg(test)]
    pub fn attachment_names(&self) -> impl Iterator<Item = &str> {
        self.attachments
            .iter()
            .map(|attachment| attachment.name.as_str())
    }

    pub fn attachments(&self) -> &[OutgoingAttachment] {
        &self.attachments
    }

    pub fn remove_attachment(&mut self, index: usize) -> Result<OutgoingAttachment> {
        self.ensure_editable()?;
        ensure!(
            index < self.attachments.len(),
            "attachment number is out of range"
        );
        Ok(self.attachments.remove(index))
    }

    pub fn editor_preparation(&self, editor: String) -> Result<EditorPreparation> {
        self.ensure_editing()?;
        Ok(EditorPreparation {
            editor,
            text: self.text.clone(),
            source: self.source.clone(),
        })
    }

    fn ensure_editing(&self) -> Result<()> {
        ensure!(
            matches!(self.submission, Submission::Editing),
            "submission already attempted"
        );
        Ok(())
    }

    pub fn ensure_editable(&self) -> Result<()> {
        self.ensure_editing()?;
        ensure_source_editable(self.source.as_deref())
    }

    pub fn finish_accepted(&mut self) -> Result<bool> {
        if matches!(self.submission, Submission::Accepted { .. }) {
            self.finish_sent()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn submit(&mut self, account: &Account, sent_folder: Option<&Path>) -> Result<()> {
        self.submit_with_recovery(account, sent_folder, recovery_directory)
    }

    fn submit_with_recovery(
        &mut self,
        account: &Account,
        sent_folder: Option<&Path>,
        state_directory: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<()> {
        match &self.submission {
            Submission::Editing => {}
            Submission::Unknown(path) => return unknown_submission(path),
            Submission::Accepted { .. } => return self.finish_sent(),
        }

        if let Some(source) = &self.source {
            source.ensure_current()?;
        }
        let (program, args) = account
            .send_command
            .split_first()
            .context("configure a send command")?;
        let bytes =
            draft::prepare_with_attachments(&self.text, &account.sender()?, &self.attachments)?;
        let directory = state_directory()?;
        let requested_path = self
            .source
            .as_ref()
            .map(|source| draft_recovery_path(&directory, source))
            .transpose()?;
        let recovery = match save_recovery(&directory, &bytes, requested_path)? {
            Recovery::Created(path) => path,
            Recovery::Existing(path) => {
                self.submission = Submission::Unknown(path.clone());
                return unknown_submission(&path);
            }
        };
        self.submission = Submission::Unknown(recovery.clone());
        if let Err(error) = operations::run_mail_transport(program, args, &bytes) {
            if error.is::<operations::SpawnError>() {
                let cleanup = remove_if_present(&recovery)
                    .context("remove submission recovery file")
                    .and_then(|()| operations::sync_directory(&directory));
                if let Err(cleanup) = cleanup {
                    return Err(error).with_context(|| {
                        format!(
                            "transport did not start. Recovery cleanup failed at {}: {cleanup:#}",
                            recovery.display()
                        )
                    });
                }
                self.submission = Submission::Editing;
                return Err(error).context("transport did not start. Draft retained");
            }
            return Err(error).with_context(|| {
                format!(
                    "submission outcome is unknown. Recovery: {}",
                    recovery.display()
                )
            });
        }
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
            source
                .remove_draft()
                .context("message accepted. Original draft removal can be retried")?;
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

pub fn read_outgoing_attachment(path: &Path, cancel: &Cancellation) -> Result<OutgoingAttachment> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("attachment path has no UTF-8 filename")?;
    let mut attachment = OutgoingAttachment {
        name: name.to_owned(),
        content_type: attachment_content_type(path).into(),
        bytes: Arc::default(),
    };
    attachment.validate()?;
    ensure!(!cancel.is_cancelled(), "cancelled");
    let metadata = fs::metadata(path).context("inspect outgoing attachment")?;
    ensure!(metadata.is_file(), "attachment must be a regular file");
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let mut file = options.open(path).context("open outgoing attachment")?;
    let metadata = file.metadata().context("inspect opened attachment")?;
    ensure!(metadata.is_file(), "attachment must be a regular file");
    let mut buffer = [0; 64 * 1024];
    let mut bytes = Vec::new();
    loop {
        ensure!(!cancel.is_cancelled(), "cancelled");
        match file.read(&mut buffer) {
            Ok(0) => {
                attachment.bytes = Arc::new(bytes);
                return Ok(attachment);
            }
            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("read outgoing attachment"),
        }
    }
}

fn attachment_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("txt") => "text/plain",
        Some("md") => "text/markdown",
        Some("csv") => "text/csv",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "application/octet-stream",
    }
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn unknown_submission(path: &Path) -> Result<()> {
    bail!(
        "submission outcome is unknown. Verify delivery before retrying. Recovery: {}",
        path.display()
    )
}

fn ensure_source_editable(source: Option<&operations::MaildirSource>) -> Result<()> {
    if let Some(source) = source {
        let path = draft_recovery_path(&recovery_directory()?, source)?;
        match fs::symlink_metadata(&path) {
            Ok(_) => return unknown_submission(&path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("check for an unresolved submission"),
        }
    }
    Ok(())
}

fn recovery_directory() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/state")))
        .context("locate Carta state directory")?;
    Ok(base.join("carta/submissions"))
}

fn draft_recovery_path(directory: &Path, source: &operations::MaildirSource) -> Result<PathBuf> {
    Ok(directory.join(format!("draft-{}.eml", source.recovery_key()?)))
}

fn save_recovery(
    directory: &Path,
    bytes: &[u8],
    requested_path: Option<PathBuf>,
) -> Result<Recovery> {
    operations::create_private_directory(directory)
        .context("create submission recovery directory")?;
    let mut recovery = tempfile::Builder::new()
        .prefix("submission-")
        .tempfile_in(directory)
        .context("create private submission recovery file")?;
    recovery
        .write_all(bytes)
        .context("write submission recovery file")?;
    recovery
        .as_file()
        .sync_all()
        .context("sync submission recovery file")?;
    let path = requested_path.unwrap_or_else(|| recovery.path().with_extension("eml"));
    match recovery.persist_noclobber(&path) {
        Ok(_) => {
            operations::sync_directory(directory).context("sync submission recovery directory")?;
            Ok(Recovery::Created(path))
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(Recovery::Existing(path))
        }
        Err(error) => Err(error.error).context("publish submission recovery file"),
    }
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
    #[cfg(unix)]
    fn attaches_restores_and_sends_binary_files() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("report.pdf");
        fs::write(&path, [0, 1, 2, 255])?;
        let text = "To: \nSubject: Report\n\nSee the report.\n";
        let mut session = DraftSession::new(0, text.into());
        let cancel = Cancellation::new();
        session.add_attachment(read_outgoing_attachment(&path, &cancel)?)?;
        assert_eq!(
            session.attachment_names().collect::<Vec<_>>(),
            ["report.pdf"]
        );
        assert!(read_outgoing_attachment(&root.path().join("missing.pdf"), &cancel).is_err());
        assert!(session.remove_attachment(10).is_err());
        assert!(
            session
                .restore_attachments(vec![OutgoingAttachment {
                    name: "invalid\r\nname".into(),
                    content_type: "application/pdf".into(),
                    bytes: Arc::default(),
                }])
                .is_err()
        );
        assert_eq!(
            session.attachment_names().collect::<Vec<_>>(),
            ["report.pdf"]
        );

        let drafts = root.path().join("Drafts");
        let source = session.postpone(&drafts)?;
        let pinned = operations::MaildirSource::open(&source)?;
        let imported = draft::import_stored(pinned.read_bytes()?)?;
        assert_eq!(imported.text, text);
        assert_eq!(imported.attachments.len(), session.attachments.len());
        let mut reopened = DraftSession::new(
            0,
            imported.text.replace("To: \n", "To: reader@example.org\n"),
        )
        .with_source(pinned);
        reopened.restore_attachments(imported.attachments)?;
        reopened.add_attachment(read_outgoing_attachment(&path, &cancel)?)?;
        reopened.remove_attachment(1)?;
        let log = root.path().join("transport-log");
        let account = account(&log, "cat > \"$1\"");
        reopened.submit_with_recovery(&account, None, || Ok(root.path().join("recovery")))?;
        assert!(!source.exists());
        let wire = fs::read_to_string(log)?;
        assert!(!wire.contains("X-Carta-Attachment-Draft"));
        assert!(wire.contains("Content-Type: application/pdf"));
        assert_eq!(wire.matches("AAEC/w==\r\n").count(), 1);
        Ok(())
    }

    #[test]
    fn postponing_replaces_only_the_matching_drafts_message() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("Drafts");
        let original = operations::write_maildir(&folder, b"Old draft", "DS")?;
        let session = DraftSession::new(0, MESSAGE.into())
            .with_source(operations::MaildirSource::open(&original)?);
        let other = root.path().join("OtherDrafts");
        let copy = session.postpone(&other)?;
        assert!(copy.starts_with(&other));
        assert_eq!(session.postpone(&folder)?, original);
        assert_eq!(fs::read(&original)?, MESSAGE.as_bytes());
        assert_eq!(fs::read_dir(folder.join("cur"))?.count(), 1);

        let session = DraftSession::new(0, MESSAGE.into())
            .with_source(operations::MaildirSource::open(&original)?);
        fs::remove_file(original)?;
        let recreated = session.postpone(&folder)?;
        assert_ne!(recreated, copy);
        assert_eq!(fs::read(recreated)?, MESSAGE.as_bytes());
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn replaced_draft_cannot_be_postponed_or_submitted() -> Result<()> {
        let root = tempfile::tempdir()?;
        let drafts = root.path().join("Drafts");
        let source = operations::write_maildir(&drafts, MESSAGE.as_bytes(), "DS")?;
        let pinned = operations::MaildirSource::open(&source)?;
        assert_eq!(pinned.read_text()?, MESSAGE);
        let mut session = DraftSession::new(0, MESSAGE.into()).with_source(pinned);
        let log = root.path().join("transport-log");
        let account = account(&log, "cat >> \"$1\"");
        fs::rename(&source, source.with_extension("original"))?;
        fs::write(&source, "A different draft")?;

        let error = session.postpone(&drafts).unwrap_err();
        assert!(error.to_string().contains("was replaced"));
        let error = session
            .submit_with_recovery(&account, None, || panic!("must not submit"))
            .unwrap_err();
        assert!(error.to_string().contains("was replaced"));
        assert!(!log.exists());
        assert_eq!(fs::read_to_string(source)?, "A different draft");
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
        let mut session = DraftSession::new(0, MESSAGE.into())
            .with_source(operations::MaildirSource::open(&source)?);
        let account = account(&log, "cat >> \"$1\"");
        let recovery = || Ok(root.path().join("recovery"));

        fs::write(&sent, "temporarily blocked")?;
        let error = session
            .submit_with_recovery(&account, Some(&sent), recovery)
            .unwrap_err();
        assert!(error.to_string().contains("Sent filing"));
        assert!(source.is_file());
        assert!(session.postpone(&drafts).is_err());

        fs::remove_file(&sent)?;
        let original = source.with_extension("original");
        fs::rename(&source, &original)?;
        fs::write(&source, "A different draft")?;
        let error = session
            .submit_with_recovery(&account, Some(&sent), recovery)
            .unwrap_err();
        assert!(error.to_string().contains("Original draft removal"));
        assert_eq!(fs::read_dir(sent.join("cur"))?.count(), 1);

        assert_eq!(fs::read_to_string(&source)?, "A different draft");
        fs::rename(&original, &source)?;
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
    fn unknown_submission_blocks_a_reopened_draft_after_maildir_flag_change() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir()?;
        let drafts = root.path().join("Drafts");
        let source = operations::write_maildir(&drafts, MESSAGE.as_bytes(), "DS")?;
        let log = root.path().join("transport-log");
        let account = account(&log, "cat >> \"$1\"; exit 1");
        let directory = root.path().join("recovery");
        let state_directory = || Ok(directory.clone());
        let pinned = operations::MaildirSource::open(&source)?;
        let record = draft_recovery_path(&directory, &pinned)?;
        let mut first = DraftSession::new(0, MESSAGE.into()).with_source(pinned);

        let error = first
            .submit_with_recovery(&account, None, state_directory)
            .unwrap_err();
        assert!(error.to_string().contains("submission outcome is unknown"));
        assert_eq!(fs::metadata(&record)?.permissions().mode() & 0o077, 0);
        let original_recovery = fs::read(&record)?;
        drop(first);

        let filename = source.file_name().unwrap().to_str().unwrap();
        let flagged_source = source.with_file_name(filename.replace(":2,DS", ":2,DFS"));
        fs::rename(&source, &flagged_source)?;
        let pinned = operations::MaildirSource::open(&flagged_source)?;
        assert_eq!(draft_recovery_path(&directory, &pinned)?, record);
        let changed_text = MESSAGE.replace("Follow-up", "Edited follow-up");
        let mut reopened = DraftSession::new(0, changed_text).with_source(pinned);
        let error = reopened
            .submit_with_recovery(&account, None, state_directory)
            .unwrap_err();
        assert!(error.to_string().contains("submission outcome is unknown"));
        assert_eq!(fs::read(&record)?, original_recovery);
        assert_eq!(fs::read_dir(&directory)?.count(), 1);
        assert_eq!(fs::read_to_string(log)?.matches("Subject:").count(), 1);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn failed_spawn_releases_recovery_and_allows_one_corrected_submission() -> Result<()> {
        let root = tempfile::tempdir()?;
        let drafts = root.path().join("Drafts");
        let source = operations::write_maildir(&drafts, MESSAGE.as_bytes(), "DS")?;
        let pinned = operations::MaildirSource::open(&source)?;
        let directory = root.path().join("recovery");
        let record = draft_recovery_path(&directory, &pinned)?;
        let state_directory = || Ok(directory.clone());
        let mut session = DraftSession::new(0, MESSAGE.into()).with_source(pinned);
        let log = root.path().join("transport-log");
        let mut transport = account(&log, "cat >> \"$1\"");
        let valid_command = transport.send_command.clone();
        transport.send_command = vec![
            root.path()
                .join("uninstalled")
                .to_string_lossy()
                .into_owned(),
        ];

        let error = session
            .submit_with_recovery(&transport, None, state_directory)
            .unwrap_err();
        assert!(error.is::<operations::SpawnError>());
        session.ensure_editable()?;
        assert!(!record.exists());
        assert!(source.exists());
        assert!(!log.exists());

        transport.send_command = valid_command;
        session.submit_with_recovery(&transport, None, state_directory)?;
        assert!(!source.exists());
        assert!(!record.exists());
        assert_eq!(fs::read_to_string(log)?.matches("Subject:").count(), 1);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn unknown_delivery_preserves_recovery_and_disallows_changes() -> Result<()> {
        let root = tempfile::tempdir()?;
        let account = account(&root.path().join("transport-log"), "cat >> \"$1\"; exit 1");
        let mut session = DraftSession::new(0, MESSAGE.into());
        let error = session
            .submit_with_recovery(&account, None, || Ok(root.path().join("recovery")))
            .unwrap_err();
        assert!(error.to_string().contains("submission outcome is unknown"));
        let Submission::Unknown(recovery) = &session.submission else {
            panic!("expected an unknown submission outcome");
        };
        assert!(fs::read_to_string(recovery)?.contains("Subject: Follow-up"));
        assert!(session.postpone(&root.path().join("Drafts")).is_err());
        assert!(session.editor_preparation("false".into()).is_err());
        assert!(
            session
                .submit_with_recovery(&account, None, || panic!("must not retry"))
                .is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    fn account(log: &Path, command: &str) -> Account {
        Account {
            name: "Work".into(),
            address: "sender@example.com".into(),
            display_name: None,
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

    #[test]
    fn editor_launcher_returns_edited_text_and_keeps_failed_buffers() -> Result<()> {
        let root = tempfile::tempdir()?;
        for fail in [false, true] {
            let directory = tempfile::tempdir_in(root.path())?;
            let file = directory.path().join("draft.eml");
            fs::write(&file, "Subject: Original\n\nDraft to edit\n")?;
            let job = EditorJob {
                editor: "fixture-editor --title 'Carta draft'".into(),
                directory,
            };
            let edited = "Subject: Updated\n\nEdited draft\n";
            let result = job.finish_with(|command| {
                let args: Vec<_> = command.get_args().collect();
                assert_eq!(command.get_program(), "fixture-editor");
                assert_eq!(args[0], "--title");
                assert_eq!(args[1], "Carta draft");
                assert_eq!(args[2], file.as_os_str());
                assert_eq!(args.len(), 3);
                fs::write(&file, edited)?;
                ensure!(!fail, "fixture editor failed");
                Ok(())
            });
            if fail {
                let error = result.unwrap_err();
                assert!(format!("{error:#}").contains("fixture editor failed"));
                assert_eq!(fs::read_to_string(&file)?, edited);
            } else {
                assert_eq!(result?, edited);
                assert!(!file.exists());
            }
        }
        Ok(())
    }
}
