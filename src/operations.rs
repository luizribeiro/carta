use anyhow::{Context, Result, bail, ensure};
use smol::io::{AsyncReadExt, AsyncWriteExt};
use std::fs::{self, DirBuilder};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn editor_command(editor: &str, path: &Path) -> Result<Command> {
    let words = shell_words::split(editor).context("invalid editor command")?;
    let (program, args) = words.split_first().context("editor command is empty")?;
    let mut command = Command::new(program);
    command.args(args).arg(path);
    Ok(command)
}

pub fn write_maildir(folder: &Path, bytes: &[u8], flags: &str) -> Result<PathBuf> {
    MaildirWrite::stage(folder, bytes, flags)?.finish_draft()
}

#[derive(Debug)]
pub(crate) struct PublishedMaildirError {
    path: PathBuf,
    source: anyhow::Error,
}

impl std::fmt::Display for PublishedMaildirError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Message written to {:?}, but syncing it failed",
            self.path
        )
    }
}

impl std::error::Error for PublishedMaildirError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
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

        prepare_maildir(folder)?;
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
        validate_maildir(&self.folder, false)?;
        if let Some(staged) = self.staged.take() {
            if let Err(error) = staged.persist_noclobber(&self.path) {
                self.staged = Some(error.file);
                return Err(error.error).context("publish Maildir message");
            }
        }
        sync_maildir(&self.folder, &self.path)
    }

    fn finish_draft(mut self) -> Result<PathBuf> {
        match self.finish() {
            Ok(()) => Ok(self.path),
            Err(source) if self.staged.is_none() => Err(PublishedMaildirError {
                path: self.path,
                source,
            }
            .into()),
            Err(error) => Err(error),
        }
    }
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

#[derive(Debug)]
pub(crate) struct CommittedMoveError(anyhow::Error);

impl std::fmt::Display for CommittedMoveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("message moved, but syncing its previous directory failed")
    }
}

impl std::error::Error for CommittedMoveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl MaildirSource {
    pub fn open(path: &Path) -> Result<Self> {
        let directory = path.parent().context("missing Maildir source directory")?;
        ensure!(
            matches!(
                directory.file_name().and_then(|name| name.to_str()),
                Some("cur" | "new")
            ),
            "Maildir source must be directly in cur or new"
        );
        let filename = path
            .file_name()
            .context("missing Maildir source filename")?;
        let path = directory
            .canonicalize()
            .context("resolve Maildir source directory")?
            .join(filename);
        let expected = fs::symlink_metadata(&path).context("inspect selected Maildir file")?;
        ensure!(expected.is_file(), "Maildir source is not a regular file");
        let file = fs::File::open(&path).context("open selected Maildir file")?;
        ensure!(
            same_inode(&expected, &file.metadata()?),
            "Maildir source changed during selection"
        );
        Ok(Self { path, file })
    }

    pub fn read_bytes(&self) -> Result<Vec<u8>> {
        self.ensure_current()?;
        let mut file = &self.file;
        let mut bytes = Vec::new();
        file.rewind().context("rewind selected Maildir file")?;
        file.read_to_end(&mut bytes)
            .context("read selected Maildir file")?;
        Ok(bytes)
    }

    #[cfg(test)]
    pub fn read_text(&self) -> Result<String> {
        String::from_utf8(self.read_bytes()?).context("decode selected Maildir file")
    }

    pub fn ensure_current(&self) -> Result<()> {
        ensure!(
            self.is_current()?,
            "selected Maildir file disappeared: {}",
            self.path.display()
        );
        Ok(())
    }

    pub fn recovery_key(&self) -> Result<String> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            use std::time::UNIX_EPOCH;

            let metadata = self
                .file
                .metadata()
                .context("identify selected Maildir source")?;
            let mut key = format!("{:x}-{:x}", metadata.dev(), metadata.ino());
            if let Ok(created) = metadata.created()
                && let Ok(created) = created.duration_since(UNIX_EPOCH)
            {
                key.push_str(&format!("-{:x}", created.as_nanos()));
            }
            Ok(key)
        }
        #[cfg(not(unix))]
        bail!("persistent Maildir source identity is unavailable on this platform")
    }

    fn is_current(&self) -> Result<bool> {
        match fs::symlink_metadata(&self.path) {
            Ok(current) => {
                ensure!(
                    same_inode(&self.file.metadata()?, &current),
                    "selected Maildir file was replaced: {}",
                    self.path.display()
                );
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).context("inspect selected Maildir file"),
        }
    }

    pub fn replace_draft(&self, folder: &Path, bytes: &[u8]) -> Result<Option<PathBuf>> {
        if !self.is_current()?
            || optional_canonical_path(folder)?.as_deref()
                != self.path.parent().and_then(Path::parent)
        {
            return Ok(None);
        }

        prepare_maildir(folder)?;
        let staged = stage_message(folder, bytes)?;
        validate_maildir(folder, false)?;
        self.ensure_current()?;
        staged
            .persist(&self.path)
            .map_err(|error| error.error)
            .context("replace original Maildir draft")?;
        sync_maildir(folder, &self.path).map_err(|source| PublishedMaildirError {
            path: self.path.clone(),
            source,
        })?;
        Ok(Some(self.path.clone()))
    }

    pub fn remove_draft(&self) -> Result<()> {
        if self.is_current()? {
            fs::remove_file(&self.path).context("unlink selected Maildir draft")?;
        }
        sync_directory(
            self.path
                .parent()
                .context("missing Maildir source directory")?,
        )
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

    prepare_maildir(destination)?;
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

    publish_selected_link(&resolved_source, destination, &target, original)?;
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
    sync_directory(&source_directory).map_err(CommittedMoveError)?;
    Ok(target)
}

fn publish_selected_link(
    source: &Path,
    destination: &Path,
    target: &Path,
    original: &fs::Metadata,
) -> Result<()> {
    // Verify the link in tmp, before a Maildir reader can see it or act on it.
    let mut builder = tempfile::Builder::new();
    builder.prefix("carta-link-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = builder
        .tempdir_in(destination.join("tmp"))
        .context("create private Maildir link directory")?;
    let link = staging.path().join("message");
    hard_link(source, &link).context("stage selected Maildir file")?;
    let staged = fs::symlink_metadata(&link).context("inspect staged Maildir file")?;
    ensure!(
        same_inode(original, &staged),
        "selected Maildir file changed before publishing"
    );

    match hard_link(&link, target) {
        Ok(()) => Ok(()),
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::AlreadyExists) =>
        {
            let existing =
                fs::symlink_metadata(target).context("inspect existing Maildir destination")?;
            ensure!(
                same_inode(original, &existing),
                "Maildir destination already exists: {}",
                target.display()
            );
            Ok(())
        }
        Err(error) => Err(error).context("link message into destination Maildir"),
    }
}

fn hard_link(source: &Path, target: &Path) -> Result<()> {
    match fs::hard_link(source, target) {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            bail!("Maildir source and destination are on different filesystems");
        }
        result => Ok(result?),
    }
}

const MAILDIR_DIRECTORIES: [&str; 3] = ["tmp", "new", "cur"];

fn prepare_maildir(folder: &Path) -> Result<()> {
    validate_maildir(folder, true)?;
    for name in MAILDIR_DIRECTORIES {
        create_private_directory(&folder.join(name))?;
    }
    validate_maildir(folder, false)
}

fn validate_maildir(folder: &Path, allow_missing: bool) -> Result<()> {
    for name in MAILDIR_DIRECTORIES {
        let directory = folder.join(name);
        match fs::symlink_metadata(&directory) {
            Ok(metadata) => ensure!(
                metadata.is_dir(),
                "destination Maildir requires a real directory: {}",
                directory.display()
            ),
            Err(error) if allow_missing && error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect destination Maildir directory"),
        }
    }
    Ok(())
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

pub(crate) fn create_private_directory(path: &Path) -> Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).context("create Maildir directory")
}

pub(crate) fn private_temp_dir(prefix: &str) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

pub(crate) fn sync_directory(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::File::open(_path)
        .and_then(|directory| directory.sync_all())
        .context("sync Maildir directory")?;
    Ok(())
}

pub fn pipe(program: &str, args: &[String], input: &[u8]) -> Result<Vec<u8>> {
    pipe_command(Command::new(program).args(args), input)
}

fn mail_command(program: &str, args: &[String], config: Option<&Path>) -> Command {
    let mut command = Command::new(program);
    command.args(args);
    if let Some(config) = config {
        command.env("NOTMUCH_CONFIG", config);
    }
    command
}

pub fn run_mail_hook(command: &[String], config: Option<&Path>) -> Result<()> {
    let (program, args) = command
        .split_first()
        .context("mail hook command is empty")?;
    let label = format!("mail hook {}", hook_excerpt(program.as_bytes()));
    let child = mail_command(program, args, config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {label}"))?;
    wait_mail_process(child, &label, None)
}

pub fn run_mail_transport(program: &str, args: &[String], input: &[u8]) -> Result<()> {
    let program_label = hook_excerpt(program.as_bytes());
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| SpawnError {
            program: program_label.clone(),
            source,
        })?;
    wait_mail_process(
        child,
        &format!("mail transport {program_label}"),
        Some(input),
    )
}

fn wait_mail_process(
    mut child: std::process::Child,
    label: &str,
    input: Option<&[u8]>,
) -> Result<()> {
    let input = input.filter(|input| !input.is_empty());
    let stdin = child
        .stdin
        .take()
        .filter(|_| input.is_some())
        .map(mail_pipe)
        .transpose();
    let mut stderr = child.stderr.take().and_then(|pipe| mail_pipe(pipe).ok());
    let mut diagnostics = Vec::with_capacity(HOOK_TAIL_BYTES);
    let mut written = input.is_none().then_some(Ok(()));
    let status = smol::block_on(async {
        let mut wait = std::pin::pin!(wait_for_mail_child(&mut child));
        let pump = async {
            smol::future::zip(
                async {
                    if let Some(input) = input {
                        written = Some(write_transport_input(stdin, input).await);
                    }
                },
                async {
                    if let Some(pipe) = &mut stderr {
                        let _ = drain_hook_stderr(pipe, &mut diagnostics).await;
                    }
                    drop(stderr.take());
                },
            )
            .await;
            None
        };
        let status = match smol::future::race(async { Some(wait.as_mut().await) }, pump).await {
            Some(status) => status,
            None => wait.await,
        }
        .with_context(|| format!("wait for {label}"))?;

        if (!status.success() || !matches!(written, Some(Ok(()))))
            && let Some(pipe) = &mut stderr
        {
            drain_ready_stderr(pipe, &mut diagnostics).await;
        }
        Ok::<_, anyhow::Error>(status)
    })?;
    let diagnostic_suffix = || {
        let excerpt = hook_excerpt(&diagnostics);
        if excerpt.is_empty() {
            String::new()
        } else {
            format!(": {excerpt}")
        }
    };
    if !status.success() {
        bail!("{label} failed ({status}){}", diagnostic_suffix());
    }
    match written {
        Some(Ok(())) => {}
        Some(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => {
            bail!(
                "{label} closed stdin before receiving all input ({status}){}",
                diagnostic_suffix()
            );
        }
        Some(Err(error)) => {
            return Err(error)
                .with_context(|| format!("write to {label} ({status}){}", diagnostic_suffix()));
        }
        None => bail!(
            "{label} exited before receiving all input ({status}){}",
            diagnostic_suffix()
        ),
    }
    Ok(())
}

#[cfg(unix)]
type MailPipe<T> = smol::Async<T>;

#[cfg(unix)]
fn mail_pipe<T: std::os::fd::AsFd>(pipe: T) -> io::Result<MailPipe<T>> {
    smol::Async::new(pipe)
}

#[cfg(not(unix))]
type MailPipe<T> = smol::Unblock<T>;

#[cfg(not(unix))]
fn mail_pipe<T: Send + 'static>(pipe: T) -> io::Result<MailPipe<T>> {
    Ok(smol::Unblock::new(pipe))
}

async fn wait_for_mail_child(
    child: &mut std::process::Child,
) -> io::Result<std::process::ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        smol::Timer::after(std::time::Duration::from_millis(20)).await;
    }
}

async fn write_transport_input(
    stdin: io::Result<Option<MailPipe<std::process::ChildStdin>>>,
    input: &[u8],
) -> io::Result<()> {
    let mut stdin = stdin?.ok_or_else(|| io::Error::other("missing mail transport stdin"))?;
    let mut chunks = input.chunks(16 * 1024).peekable();
    while let Some(chunk) = chunks.next() {
        stdin.write_all(chunk).await?;
        if chunks.peek().is_some() {
            smol::future::yield_now().await;
        }
    }
    stdin.flush().await
}

async fn drain_ready_stderr(stderr: &mut MailPipe<std::process::ChildStderr>, tail: &mut Vec<u8>) {
    // Descendants can inherit stderr after the command has exited.
    let mut buffer = [0; HOOK_TAIL_BYTES];
    for _ in 0..256 {
        let Some(Ok(count)) = smol::future::poll_once(stderr.read(&mut buffer)).await else {
            break;
        };
        if count == 0 {
            break;
        }
        append_hook_tail(tail, &buffer[..count]);
    }
}

const HOOK_TAIL_BYTES: usize = 4096;

async fn drain_hook_stderr(
    stderr: &mut MailPipe<std::process::ChildStderr>,
    tail: &mut Vec<u8>,
) -> io::Result<()> {
    let mut buffer = [0; HOOK_TAIL_BYTES];
    loop {
        let count = match stderr.read(&mut buffer).await {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        append_hook_tail(tail, &buffer[..count]);
        smol::future::yield_now().await;
    }
}

fn append_hook_tail(tail: &mut Vec<u8>, bytes: &[u8]) {
    let discard = (tail.len() + bytes.len()).saturating_sub(HOOK_TAIL_BYTES);
    tail.drain(..discard);
    tail.extend_from_slice(bytes);
}

fn hook_excerpt(bytes: &[u8]) -> String {
    const CHARACTERS: usize = 320;
    let text = String::from_utf8_lossy(bytes);
    let text: String = text.chars()
        .filter(|&ch| {
            (ch.is_whitespace() || !ch.is_control())
                && !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((index, _)) = line.char_indices().rev().nth(CHARACTERS - 1)
        && index != 0
    {
        return format!("…{}", &line[index..]);
    }
    line
}

#[derive(Debug)]
pub(crate) struct SpawnError {
    program: String,
    source: io::Error,
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "start {}", self.program)
    }
}

impl std::error::Error for SpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn pipe_command(command: &mut Command, input: &[u8]) -> Result<Vec<u8>> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|source| SpawnError {
            program: program.clone(),
            source,
        })?;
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
    let path = std::path::absolute(path).context("resolve path to open")?;
    open_target(&path)
}

pub fn open_url(url: &str) -> Result<()> {
    let url = browser_url(url)?;
    open_target(url.as_str())
}

fn browser_url(url: &str) -> Result<url::Url> {
    let url = url::Url::parse(url).context("invalid link URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host().is_some(),
        "only HTTP and HTTPS links with a host can be opened"
    );
    Ok(url)
}

fn open_target(target: impl AsRef<std::ffi::OsStr>) -> Result<()> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer.exe";
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let program = "xdg-open";

    run_command(Command::new(program).arg(target))
}

pub(crate) fn run_command(command: &mut Command) -> Result<()> {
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

    #[test]
    #[cfg(unix)]
    fn mail_transport_writes_the_payload_and_ignores_inherited_output() -> Result<()> {
        let root = tempfile::tempdir()?;
        let recording = root.path().join("original transport argument");
        let args = [
            "-c".into(),
            "cat > \"$1\" && { sleep 5 >&2 & printf discarded; }".into(),
            "test".into(),
            recording.to_string_lossy().into_owned(),
        ];
        let payload = b"Subject: Transport test\r\n\r\nBody line.\r\n".repeat(16_384);
        let started = std::time::Instant::now();
        run_mail_transport("sh", &args, &payload)?;
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        assert_eq!(fs::read(recording)?, payload);
        run_mail_transport("true", &[], b"")?;
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn mail_transport_reports_incomplete_input_when_a_descendant_holds_stdin() {
        let args = [
            "-c".into(),
            "exec 3<&0; sleep 5 <&3 >&2 & printf 'sleeping descendant' >&2; exit 0".into(),
        ];
        let payload = vec![b'a'; 1024 * 1024];
        let started = std::time::Instant::now();
        let error = run_mail_transport("sh", &args, &payload).unwrap_err();
        assert!(!error.is::<SpawnError>());
        assert!(
            error.to_string().contains("before receiving all input"),
            "{error}"
        );
        assert!(error.to_string().contains("sleeping descendant"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    #[cfg(unix)]
    fn mail_transport_separates_spawn_failure_from_direct_exit_status() -> Result<()> {
        let root = tempfile::tempdir()?;
        let missing = root.path().join("missing");
        let error = run_mail_transport(&missing.to_string_lossy(), &[], b"").unwrap_err();
        assert!(error.is::<SpawnError>());
        let args = [
            "-c".into(),
            "cat >/dev/null; sleep 5 >&2 & printf 'direct child diagnostic' >&2; exit 19".into(),
        ];
        let started = std::time::Instant::now();
        let error = run_mail_transport("sh", &args, b"test message").unwrap_err();
        assert!(!error.is::<SpawnError>());
        assert!(error.to_string().contains("exit status: 19"), "{error}");
        assert!(
            error.to_string().ends_with("direct child diagnostic"),
            "{error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn mail_hook_preserves_arguments_and_child_config_with_closed_stdin() -> Result<()> {
        let root = tempfile::tempdir()?;
        let config = root.path().join("explicit notmuch config");
        let recording = root.path().join("recorded arguments");
        let argument = "spaces and literal $(printf substitution)";
        let parent_config = std::env::var_os("NOTMUCH_CONFIG");
        let command = vec![
            "sh".into(),
            "-c".into(),
            r#"if IFS= read -r line; then exit 19; fi
                [ "$NOTMUCH_CONFIG" = "$1" ] || exit 20
                printf '%s' "$2" > "$3"
                printf 'discarded standard output'
                printf 'success diagnostics' >&2"#
                .into(),
            "test".into(),
            config.to_string_lossy().into_owned(),
            argument.into(),
            recording.to_string_lossy().into_owned(),
        ];

        run_mail_hook(&command, Some(&config))?;
        assert_eq!(fs::read_to_string(recording)?, argument);
        assert_eq!(std::env::var_os("NOTMUCH_CONFIG"), parent_config);
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn mail_hook_drains_large_stderr_and_reports_only_a_safe_tail() {
        let command = [
            "sh".into(),
            "-c".into(),
            r#"printf 'discarded stdout: hidden'
                printf 'discarded stderr prefix: hidden\n' >&2
                i=0
                while [ "$i" -lt 128 ]; do
                    printf '%01024d' 0 >&2
                    i=$((i+1))
                done
                printf '\nfinal\r\ndiagnostic\033\007\n' >&2
                exit 23"#
                .into(),
        ];
        let message = run_mail_hook(&command, None).unwrap_err().to_string();
        assert!(message.contains("exit status: 23"), "{message}");
        assert!(message.ends_with("final diagnostic"), "{message}");
        assert!(!message.contains("hidden"));
        assert!(!message.chars().any(char::is_control));
        assert!(message.chars().count() < 380);
        assert_eq!(hook_excerpt("a\u{202e}b\u{2028}c".as_bytes()), "ab c");
    }

    #[test]
    #[cfg(unix)]
    fn mail_hook_reports_exit_without_waiting_for_inherited_stderr() {
        let command = [
            "sh".into(),
            "-c".into(),
            "sleep 5 >&2 & printf 'direct child error' >&2; exit 19".into(),
        ];
        let started = std::time::Instant::now();
        let error = run_mail_hook(&command, None).unwrap_err().to_string();
        assert!(error.ends_with("direct child error"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
    }

    #[test]
    fn browser_opener_accepts_only_web_urls() {
        assert!(browser_url("https://example.org/path?q=1").is_ok());
        assert!(browser_url("http://example.org/").is_ok());
        for invalid in [
            "/path",
            "https://",
            "file:///tmp/message",
            "javascript:alert(1)",
            "mailto:friend@example.org",
        ] {
            assert!(browser_url(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn writing_or_replacing_a_draft_refuses_symlinked_maildir_children() -> Result<()> {
        use std::os::unix::fs::symlink;

        for name in MAILDIR_DIRECTORIES {
            let root = tempfile::tempdir()?;
            let folder = root.path().join("Drafts");
            let path = write_maildir(&folder, b"Original", "DS")?;
            let source = MaildirSource::open(&path)?;
            let outside = root.path().join("outside");
            fs::rename(folder.join(name), &outside)?;
            symlink(&outside, folder.join(name))?;
            let before = fs::read_dir(&outside)?.count();

            let error = MaildirWrite::stage(&folder, b"New", "DS").err().unwrap();
            assert!(error.to_string().contains("requires a real directory"));
            let error = source.replace_draft(&folder, b"Replacement").unwrap_err();
            assert!(error.to_string().contains("requires a real directory"));
            assert_eq!(fs::read(&path)?, b"Original");
            assert_eq!(fs::read_dir(outside)?.count(), before);
        }
        Ok(())
    }

    #[test]
    fn draft_finish_retains_published_path_on_later_failure() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().join("Drafts");
        let write = MaildirWrite::stage(&folder, b"Unpublished", "DS")?;
        let cur = folder.join("cur");
        fs::rename(&cur, folder.join("pending"))?;
        let error = write.finish_draft().unwrap_err();
        assert!(error.downcast_ref::<PublishedMaildirError>().is_none());
        assert_eq!(fs::read_dir(folder.join("pending"))?.count(), 0);
        fs::rename(folder.join("pending"), &cur)?;

        let mut write = MaildirWrite::stage(&folder, b"Published", "DS")?;
        write.finish()?;
        let path = write.path.clone();
        fs::remove_dir(folder.join("tmp"))?;
        let error = write.finish_draft().unwrap_err();
        let published = error.downcast_ref::<PublishedMaildirError>().unwrap();
        assert_eq!(published.path, path);
        assert!(error.to_string().contains("but syncing it failed"));
        assert!(error.chain().any(|cause| {
            cause
                .to_string()
                .contains("inspect destination Maildir directory")
        }));
        assert_eq!(fs::read(path)?, b"Published");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn sent_retry_keeps_staging_when_destination_is_temporarily_a_symlink() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let folder = root.path().join("Sent");
        let mut staged = MaildirWrite::stage(&folder, b"Sent message", "S")?;
        let outside = root.path().join("outside");
        let cur = folder.join("cur");
        fs::rename(&cur, &outside)?;
        symlink(&outside, &cur)?;

        let error = staged.finish().unwrap_err();
        assert!(error.to_string().contains("requires a real directory"));
        assert_eq!(fs::read_dir(&outside)?.count(), 0);
        fs::remove_file(&cur)?;
        fs::rename(&outside, &cur)?;

        staged.finish()?;
        staged.finish()?;
        assert_eq!(fs::read_dir(cur)?.count(), 1);
        assert_eq!(fs::read(&staged.path)?, b"Sent message");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn filing_refuses_symlinks_in_the_destination_maildir() -> Result<()> {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir()?;
        let source = write_maildir(&root.path().join("Inbox"), b"Selected", "S")?;
        let real = root.path().join("elsewhere");
        fs::create_dir(&real)?;
        for name in ["tmp", "new", "cur"] {
            let destination = root.path().join(format!("archive-{name}"));
            fs::create_dir(&destination)?;
            symlink(&real, destination.join(name))?;
            let error = move_maildir(&source, &destination).unwrap_err();
            assert!(error.to_string().contains("requires a real directory"));
            assert_eq!(fs::read(&source)?, b"Selected");
            assert_eq!(fs::read_dir(&real)?.count(), 0);
        }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn avoids_publishing_a_replacement_link_during_filing() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = write_maildir(&root.path().join("Inbox"), b"Selected", "S")?;
        let selection = MaildirSource::open(&source)?;
        let original = selection.file.metadata()?;
        let destination = root.path().join("Archive");
        for directory in ["tmp", "cur"] {
            fs::create_dir_all(destination.join(directory))?;
        }
        let target = destination.join("cur/message:2,S");
        fs::rename(&source, source.with_extension("original"))?;
        fs::write(&source, "Replacement")?;

        let error = publish_selected_link(&source, &destination, &target, &original).unwrap_err();
        assert!(error.to_string().contains("changed before publishing"));
        assert!(!target.exists());
        assert_eq!(fs::read_dir(destination.join("tmp"))?.count(), 0);
        assert_eq!(fs::read_to_string(&source)?, "Replacement");
        Ok(())
    }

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
    fn captures_large_output_and_reports_early_stdin_close() -> Result<()> {
        let message = b"Subject: Large message\r\n\r\n".repeat(128 * 1024);
        assert_eq!(pipe("cat", &[], &message)?, message);
        let error = pipe("true", &[], &message).unwrap_err();
        assert!(error.to_string().contains("closed stdin"));
        Ok(())
    }
}
