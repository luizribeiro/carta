use anyhow::{Context, Result, bail, ensure};
use std::fs::{self, DirBuilder};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn edit(editor: &str, path: &Path) -> Result<()> {
    let words = shell_words::split(editor).context("invalid editor command")?;
    let (program, args) = words.split_first().context("editor command is empty")?;
    run_command(Command::new(program).args(args).arg(path))
}

pub fn write_maildir(folder: &Path, bytes: &[u8], flags: &str) -> Result<PathBuf> {
    let mut write = MaildirWrite::stage(folder, bytes, flags)?;
    write.finish()?;
    Ok(write.path)
}

pub struct MaildirWrite {
    staged: Option<tempfile::NamedTempFile>,
    folder: PathBuf,
    path: PathBuf,
}

impl MaildirWrite {
    pub fn stage(folder: &Path, bytes: &[u8], flags: &str) -> Result<Self> {
        ensure!(
            flags.bytes().all(|flag| flag.is_ascii_alphabetic()),
            "invalid Maildir flags"
        );
        let mut flags: Vec<_> = flags.chars().collect();
        flags.sort_unstable();
        flags.dedup();
        let flags: String = flags.into_iter().collect();

        for directory in ["tmp", "new", "cur"] {
            create_private_directory(&folder.join(directory))?;
        }
        let staged = stage_message(folder, bytes)?;
        let mut name = staged
            .path()
            .file_name()
            .context("missing Maildir filename")?
            .to_os_string();
        let directory = if flags.is_empty() {
            "new"
        } else {
            name.push(format!(":2,{flags}"));
            "cur"
        };
        Ok(Self {
            staged: Some(staged),
            folder: folder.to_owned(),
            path: folder.join(directory).join(name),
        })
    }

    pub fn finish(&mut self) -> Result<()> {
        if let Some(staged) = self.staged.take() {
            if let Err(error) = staged.persist_noclobber(&self.path) {
                self.staged = Some(error.file);
                return Err(error.error).context("publish Maildir message");
            }
        }
        sync_maildir(&self.folder, &self.path)
    }
}

pub fn replace_maildir_draft(folder: &Path, source: &Path, bytes: &[u8]) -> Result<bool> {
    let Some(parent) = source.parent() else {
        return Ok(false);
    };
    if !matches!(
        parent.file_name().and_then(|name| name.to_str()),
        Some("cur" | "new")
    ) {
        return Ok(false);
    }

    let Some(source_folder) = optional_canonical_path(parent.parent().unwrap_or(Path::new(".")))?
    else {
        return Ok(false);
    };
    if optional_canonical_path(folder)?.as_ref() != Some(&source_folder) {
        return Ok(false);
    }

    match fs::symlink_metadata(source) {
        Ok(metadata) => ensure!(metadata.is_file(), "draft source is not a regular file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("inspect original draft"),
    }
    create_private_directory(&folder.join("tmp"))?;
    stage_message(folder, bytes)?
        .persist(source)
        .map_err(|error| error.error)
        .context("replace original Maildir draft")?;
    sync_maildir(folder, source)?;
    Ok(true)
}

fn optional_canonical_path(path: &Path) -> Result<Option<PathBuf>> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("resolve Maildir path"),
    }
}

pub struct MaildirSource {
    path: PathBuf,
    file: fs::File,
}

impl MaildirSource {
    pub fn open(path: &Path) -> Result<Self> {
        let expected = fs::symlink_metadata(path).context("inspect selected Maildir file")?;
        ensure!(expected.is_file(), "Maildir source is not a regular file");
        let file = fs::File::open(path).context("open selected Maildir file")?;
        ensure!(
            same_inode(&expected, &file.metadata()?),
            "Maildir source changed during selection"
        );
        Ok(Self {
            path: path.to_owned(),
            file,
        })
    }

    pub fn move_to(&self, destination: &Path) -> Result<PathBuf> {
        move_selected_maildir(&self.path, destination, &self.file.metadata()?)
    }
}

#[cfg(test)]
fn move_maildir(source: &Path, destination: &Path) -> Result<PathBuf> {
    MaildirSource::open(source)?.move_to(destination)
}

fn move_selected_maildir(
    source: &Path,
    destination: &Path,
    original: &fs::Metadata,
) -> Result<PathBuf> {
    let source_directory = source
        .parent()
        .context("missing Maildir source directory")?;
    let mailbox_state = source_directory
        .file_name()
        .filter(|name| *name == "cur" || *name == "new")
        .context("Maildir source must be directly in cur or new")?;
    let source_directory = source_directory
        .canonicalize()
        .context("resolve Maildir source directory")?;
    let current = fs::symlink_metadata(source).context("inspect Maildir source")?;
    ensure!(
        same_inode(original, &current),
        "selected Maildir file changed before filing"
    );

    for directory in ["tmp", "new", "cur"] {
        create_private_directory(&destination.join(directory))?;
    }
    let target_directory = destination.join(mailbox_state);
    if target_directory
        .canonicalize()
        .context("resolve Maildir destination directory")?
        == source_directory
    {
        return Ok(source.to_owned());
    }
    let source_name = source
        .file_name()
        .context("missing Maildir source filename")?;
    let resolved_source = source_directory.join(source_name);
    let name = moved_maildir_name(&resolved_source, original)?;
    let target = target_directory.join(name);

    match fs::hard_link(&resolved_source, &target) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing =
                fs::symlink_metadata(&target).context("inspect existing Maildir destination")?;
            ensure!(
                same_inode(original, &existing),
                "Maildir destination already exists: {}",
                target.display()
            );
        }
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            bail!("Maildir source and destination are on different filesystems");
        }
        Err(error) => return Err(error).context("link message into destination Maildir"),
    }
    sync_maildir(destination, &target)?;
    #[cfg(unix)]
    {
        let source_now =
            fs::symlink_metadata(&resolved_source).context("recheck Maildir source")?;
        let target_now = fs::symlink_metadata(&target).context("recheck Maildir destination")?;
        ensure!(
            same_inode(original, &source_now) && same_inode(original, &target_now),
            "Maildir source or destination changed during filing"
        );
    }
    fs::remove_file(&resolved_source)
        .context("unlink Maildir source after publishing destination")?;
    sync_directory(&source_directory)
        .context("message moved, but syncing its previous directory failed")?;
    Ok(target)
}

fn moved_maildir_name(source: &Path, _metadata: &fs::Metadata) -> Result<String> {
    let filename = source
        .file_name()
        .context("missing Maildir source filename")?;
    let filename = filename.as_encoded_bytes();
    let flags = filename
        .windows(3)
        .rposition(|bytes| bytes == b":2,")
        .map(|start| {
            let flags = &filename[start + 3..];
            ensure!(
                flags.iter().all(u8::is_ascii_alphabetic),
                "invalid Maildir source flags"
            );
            Ok::<_, anyhow::Error>(std::str::from_utf8(flags)?)
        })
        .transpose()?;

    // Include the original inode so a new message reusing the old path gets its own name.
    let mut hash = 0xcbf29ce484222325_u64;
    let mut add = |bytes: &[u8]| {
        for &byte in bytes {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    };
    add(source.as_os_str().as_encoded_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        add(&_metadata.dev().to_le_bytes());
        add(&_metadata.ino().to_le_bytes());
    }
    let mut name = format!("carta-move-{hash:016x}");
    if let Some(flags) = flags {
        name.push_str(":2,");
        name.push_str(flags);
    }
    Ok(name)
}

fn same_inode(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        left.is_file() && right.is_file() && left.dev() == right.dev() && left.ino() == right.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (left, right);
        false
    }
}

fn stage_message(folder: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    let mut staged = tempfile::Builder::new()
        .prefix("carta-")
        .rand_bytes(16)
        .tempfile_in(folder.join("tmp"))
        .context("create temporary Maildir message")?;
    staged.write_all(bytes).context("write Maildir message")?;
    staged
        .as_file()
        .sync_all()
        .context("sync Maildir message")?;
    Ok(staged)
}

fn sync_maildir(folder: &Path, published: &Path) -> Result<()> {
    sync_directory(published.parent().context("missing Maildir directory")?)?;
    sync_directory(&folder.join("tmp"))?;
    sync_directory(folder)?;
    if let Some(parent) = folder
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        sync_directory(parent)?;
    }
    Ok(())
}

fn create_private_directory(path: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).context("create Maildir directory")
}

fn sync_directory(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(_path)
        .and_then(|directory| directory.sync_all())
        .context("sync Maildir directory")?;
    Ok(())
}

pub fn pipe(program: &str, args: &[String], input: &[u8]) -> Result<Vec<u8>> {
    pipe_command(Command::new(program).args(args), input)
}

pub fn pipe_with_notmuch_config(
    program: &str,
    args: &[String],
    input: &[u8],
    config: Option<&Path>,
) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(config) = config {
        command.env("NOTMUCH_CONFIG", config);
    }
    pipe_command(&mut command, input)
}

fn pipe_command(command: &mut Command, input: &[u8]) -> Result<Vec<u8>> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("start {program}"))?;
    let mut stdin = child.stdin.take().context("missing command stdin")?;

    let (output, written) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        (child.wait_with_output(), writer.join())
    });
    let output = output.with_context(|| format!("wait for {program}"))?;
    if !output.status.success() {
        bail!("{program} failed ({})", output.status);
    }
    match written.map_err(|_| anyhow::anyhow!("command stdin writer panicked"))? {
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            bail!("{program} closed stdin before receiving all input");
        }
        result => result.with_context(|| format!("write to {program}"))?,
    }
    Ok(output.stdout)
}

pub fn open_path(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer.exe";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let program = "xdg-open";

    let path = std::path::absolute(path).context("resolve path to open")?;
    run_command(Command::new(program).arg(path))
}

fn run_command(command: &mut Command) -> Result<()> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command.status().with_context(|| format!("run {program}"))?;
    if !status.success() {
        bail!("{program} failed ({status})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn source_selection_rejects_a_replacement_file() {
        let work = tempfile::tempdir().unwrap();
        let source_folder = work.path().join("Inbox");
        let source = write_maildir(&source_folder, b"selected", "").unwrap();
        let selection = MaildirSource::open(&source).unwrap();
        fs::remove_file(&source).unwrap();
        fs::write(&source, b"replacement").unwrap();
        let destination = work.path().join("Archive");

        let error = selection.move_to(&destination).unwrap_err();
        assert!(error.to_string().contains("changed before filing"));
        assert_eq!(fs::read(&source).unwrap(), b"replacement");
        assert!(!destination.exists());
    }

    #[test]
    fn files_maildir_messages_with_synthetic_names_and_original_flags() -> Result<()> {
        let root = tempfile::tempdir()?;
        let inbox = root.path().join("Inbox");
        let archive = root.path().join("Archive");
        let message = b"Subject: File me\r\n\r\nSome text.\r\n";
        for (state, filename, expected_flags) in [
            ("cur", "1700000000.1.host,U=729:2,FSb", ":2,FSb"),
            ("new", "1700000000.2.host,U=730", ""),
        ] {
            fs::create_dir_all(inbox.join(state))?;
            let source = inbox.join(state).join(filename);
            fs::write(&source, message)?;
            assert_eq!(move_maildir(&source, &inbox)?, source);
            let target = move_maildir(&source, &archive)?;
            assert_eq!(target.parent(), Some(archive.join(state).as_path()));
            let name = target.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("carta-move-"));
            assert_eq!(name.get(27..), Some(expected_flags));
            assert_eq!(fs::read(target)?, message);
            assert!(!source.exists());
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn retries_an_existing_hard_link_and_preserves_an_unrelated_collision() -> Result<()> {
        let root = tempfile::tempdir()?;
        let inbox = root.path().join("Inbox");
        let archive = root.path().join("Archive");
        let source = write_maildir(&inbox, b"Original", "S")?;
        let target_directory = archive.join("cur");
        fs::create_dir_all(&target_directory)?;
        let name = moved_maildir_name(&source.canonicalize()?, &fs::metadata(&source)?)?;
        let target = target_directory.join(name);
        fs::write(&target, b"A different message")?;
        let error = move_maildir(&source, &archive).unwrap_err();
        assert!(error.to_string().contains("destination already exists"));
        assert_eq!(fs::read(&source)?, b"Original");
        assert_eq!(fs::read(&target)?, b"A different message");

        fs::remove_file(&target)?;
        fs::hard_link(&source, &target)?;
        assert_eq!(move_maildir(&source, &archive)?, target);
        assert_eq!(fs::read(target)?, b"Original");
        assert!(!source.exists());
        assert_eq!(fs::read_dir(target_directory)?.count(), 1);
        Ok(())
    }

    #[test]
    fn publishes_unique_private_messages_with_maildir_flags() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("Drafts");
        let message = b"Subject: Meeting follow-up\r\n\r\nThank you for your time.\r\n";
        let draft = write_maildir(&folder, message, "SDD")?;
        let second = write_maildir(&folder, message, "DS")?;
        let unread = write_maildir(&folder, message, "")?;

        assert_eq!(draft.parent(), Some(folder.join("cur").as_path()));
        assert!(draft.to_string_lossy().ends_with(":2,DS"));
        assert_ne!(draft, second);
        assert_eq!(unread.parent(), Some(folder.join("new").as_path()));
        assert_eq!(fs::read(&draft)?, message);
        assert_eq!(fs::read_dir(folder.join("tmp"))?.count(), 0);
        assert!(write_maildir(&folder, message, "../D").is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(draft)?.permissions().mode() & 0o077, 0);
            assert_eq!(fs::metadata(folder)?.permissions().mode() & 0o077, 0);
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn retries_directory_sync_for_the_same_published_maildir_message() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let outer = tempfile::tempdir()?;
        let root = outer.path().join("mail");
        let folder = root.join("Sent");
        let mut write = MaildirWrite::stage(&folder, b"Subject: Sent\r\n\r\nThanks.", "S")?;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o300))?;
        let result = write.finish();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        if result.is_err() {
            assert!(write.staged.is_none());
        }
        write.finish()?;
        assert_eq!(fs::read_dir(folder.join("cur"))?.count(), 1);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn passes_explicit_notmuch_config_to_the_child() -> Result<()> {
        let parent_config = std::env::var_os("NOTMUCH_CONFIG");
        let config = Path::new("example workspace/notmuch-config");
        let args = [
            "-c".to_owned(),
            "printf '%s' \"$NOTMUCH_CONFIG\"".to_owned(),
        ];
        let result = pipe_with_notmuch_config("sh", &args, &[], Some(config))?;
        assert_eq!(result, config.as_os_str().as_encoded_bytes());
        assert_eq!(std::env::var_os("NOTMUCH_CONFIG"), parent_config);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn captures_large_output_and_reports_early_stdin_close() -> Result<()> {
        let message = b"Subject: Large message\r\n\r\n".repeat(128 * 1024);
        assert_eq!(pipe("cat", &[], &message)?, message);
        let error = pipe("true", &[], &message).unwrap_err();
        assert!(error.to_string().contains("closed stdin"));
        Ok(())
    }
}
