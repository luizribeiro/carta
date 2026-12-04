use std::collections::HashSet;
use std::ffi::OsString;
use std::future::Future;
use std::io::{self, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::Arc;

use crate::loader::Cancellation;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer, SeqAccess, Visitor};
use smol::io::AsyncReadExt;
use url::Url;

const JSON_FORMAT: [&str; 2] = ["--format=json", "--format-version=3"];
const REPLY_HTML_PLACEHOLDER: &str = "Non-text part: text/html";

#[derive(Clone)]
pub struct Backend {
    config: Option<PathBuf>,
    cancel: Option<Cancellation>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub subject: String,
    pub authors: String,
    pub tags: Vec<String>,
    pub timestamp: i64,
    pub total: usize,
    pub matched: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub id: String,
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: String,
    pub timestamp: i64,
    pub attachment_count: usize,
    pub body: Arc<String>,
    pub tags: Vec<String>,
    pub files: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Attachment {
    pub part: usize,
    pub name: String,
    pub kind: String,
}

#[derive(Deserialize)]
struct SearchSummary {
    thread: String,
    subject: String,
    authors: String,
    tags: Vec<String>,
    timestamp: i64,
    #[serde(default)]
    total: usize,
    #[serde(default)]
    matched: usize,
}

impl From<SearchSummary> for Row {
    fn from(row: SearchSummary) -> Self {
        Self {
            id: format!("thread:{}", row.thread),
            subject: row.subject,
            authors: row.authors,
            tags: row.tags,
            timestamp: row.timestamp,
            total: row.total,
            matched: row.matched,
        }
    }
}

#[derive(Deserialize)]
struct ShowMessage {
    id: String,
    headers: Headers,
    tags: Vec<String>,
    filename: Vec<PathBuf>,
    #[serde(default, rename = "match")]
    matched: bool,
    #[serde(default)]
    timestamp: i64,
    #[serde(default)]
    body: Vec<MimePart>,
    #[serde(default)]
    duplicate: usize,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Headers {
    #[serde(rename = "Subject")]
    subject: String,
    #[serde(rename = "From")]
    from: String,
    #[serde(rename = "To")]
    to: String,
    #[serde(rename = "Cc")]
    cc: String,
    #[serde(rename = "Date")]
    date: String,
}

#[derive(Deserialize)]
struct ThreadNode(Option<ShowMessage>, Vec<ThreadNode>);

#[derive(Deserialize)]
struct MimePart {
    #[serde(rename = "id")]
    number: usize,
    #[serde(rename = "content-type")]
    kind: String,
    #[serde(rename = "content-disposition")]
    disposition: Option<String>,
    filename: Option<String>,
    content: Option<MimeContent>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MimeContent {
    Text(String),
    Parts(Vec<MimePart>),
    Other(serde::de::IgnoredAny),
}

#[derive(Default, PartialEq, Eq, PartialOrd, Ord)]
enum BodyKind {
    #[default]
    Empty,
    Html,
    Plain,
}

#[derive(Default)]
struct BodyText {
    kind: BodyKind,
    text: String,
}

impl Backend {
    pub fn new(config: Option<PathBuf>) -> Self {
        Self {
            config,
            cancel: None,
        }
    }

    pub fn with_cancel(&self, cancel: Cancellation) -> Self {
        Self {
            config: self.config.clone(),
            cancel: Some(cancel),
        }
    }

    #[cfg(test)]
    pub fn search(&self, query: &str) -> Result<Vec<Row>> {
        let results: Vec<SearchSummary> = self.json(
            "search",
            &["--output=summary", "--sort=newest-first"],
            query,
        )?;
        Ok(results.into_iter().map(Row::from).collect())
    }

    pub fn stream_rows(
        &self,
        query: &str,
        include_excluded: bool,
        cancel: &Cancellation,
        mut publish: impl FnMut(Vec<Row>),
    ) -> Result<Vec<Row>> {
        let args = JSON_FORMAT
            .into_iter()
            .chain(["--output=summary", "--sort=newest-first"])
            .chain(exclusion_option(include_excluded))
            .chain(["--", query]);
        let command = self.command("search", args);
        stream_search(command, cancel, &mut publish).context("run notmuch search")
    }

    #[cfg(test)]
    pub fn thread(&self, query: &str) -> Result<Vec<Message>> {
        self.show_thread(query, false, false)
    }

    pub fn thread_headers(&self, query: &str, include_excluded: bool) -> Result<Vec<Message>> {
        self.show_thread(query, true, include_excluded)
    }

    fn show_thread(
        &self,
        query: &str,
        headers_only: bool,
        include_excluded: bool,
    ) -> Result<Vec<Message>> {
        let body_option = if headers_only {
            "--body=false"
        } else {
            "--include-html"
        };
        let mut options = vec!["--entire-thread=true", body_option];
        options.extend(exclusion_option(include_excluded));
        let threads: Vec<Vec<ThreadNode>> = self.json("show", &options, query)?;
        let mut messages = Vec::new();
        for thread in threads {
            collect_messages(thread, &mut messages, headers_only, self.cancel.as_ref())?;
        }
        Ok(messages)
    }

    pub fn message_ids(&self, query: &str, include_excluded: bool) -> Result<Vec<String>> {
        let mut options = vec!["--output=messages"];
        options.extend(exclusion_option(include_excluded));
        self.json("search", &options, query)
    }

    pub fn message_files(&self, id: &str) -> Result<Vec<PathBuf>> {
        self.json(
            "search",
            &["--output=files", "--exclude=false"],
            &message_query(id)?,
        )
    }

    pub fn message_tags(&self, id: &str) -> Result<Vec<String>> {
        self.json(
            "search",
            &["--output=tags", "--exclude=false"],
            &message_query(id)?,
        )
    }

    pub fn update_tags(&self, id: &str, add: &[&str], remove: &[&str]) -> Result<()> {
        let query = message_query(id)?;
        let changes = remove
            .iter()
            .map(|tag| tag_argument('-', tag))
            .chain(add.iter().map(|tag| tag_argument('+', tag)))
            .collect::<Result<Vec<_>>>()?;
        if !changes.is_empty() {
            self.change_tags(&query, &changes)?;
        }
        Ok(())
    }

    pub fn clear_tags(&self, id: &str, tags: &[&str]) -> Result<()> {
        self.update_tags(id, &[], tags)
    }

    pub fn mark_read(&self, id: &str) -> Result<()> {
        self.update_tags(id, &[], &["unread"])
    }

    pub fn raw(&self, id: &str) -> Result<Vec<u8>> {
        self.run("show", ["--format=raw", "--", &message_query(id)?])
    }

    pub fn attachments(&self, id: &str, copy: Option<(usize, &Path)>) -> Result<Vec<Attachment>> {
        let message = self.show_message(id, copy.map(|(index, _)| index), &[])?;
        check_message_copy(&message.filename, copy, "listing attachments")?;
        let mut attachments = Vec::new();
        visit_attachments(&message.body, &mut |part| {
            attachments.push(part.to_attachment())
        });
        Ok(attachments)
    }

    pub fn message(&self, id: &str, duplicate: Option<usize>) -> Result<Message> {
        self.show_message(id, duplicate, &["--include-html"])?
            .into_message(self.cancel.as_ref())
    }

    pub fn links(&self, id: &str, copy: Option<(usize, &Path)>) -> Result<Vec<String>> {
        let message = self.show_message(id, copy.map(|(index, _)| index), &["--include-html"])?;
        check_message_copy(&message.filename, copy, "listing links")?;
        let mut links = LinkList::default();
        for part in message.body {
            links.collect(part);
        }
        Ok(links.urls)
    }

    fn show_message(
        &self,
        id: &str,
        duplicate: Option<usize>,
        extra_options: &[&str],
    ) -> Result<ShowMessage> {
        let option = duplicate_option(duplicate)?;
        let mut options = vec!["--part=0", "--entire-thread=false"];
        options.extend_from_slice(extra_options);
        options.extend(option.as_deref());
        let message: ShowMessage = self.json("show", &options, &message_query(id)?)?;
        if let Some(index) = duplicate {
            ensure!(
                message.duplicate == index + 1,
                "requested message copy is unavailable"
            );
        }
        Ok(message)
    }

    pub fn attachment(
        &self,
        id: &str,
        copy: Option<(usize, &Path)>,
        part: usize,
    ) -> Result<Vec<u8>> {
        let duplicate = copy.map(|(index, _)| index);
        let message = self.show_message(id, duplicate, &[])?;
        check_message_copy(&message.filename, copy, "reading attachment")?;
        let mut found = false;
        visit_attachments(&message.body, &mut |attachment| {
            found |= attachment.number == part
        });
        ensure!(found, "message attachment {part} was not found");
        let option = duplicate_option(duplicate)?;
        let part = format!("--part={part}");
        let query = message_query(id)?;
        let mut args = vec!["--format=raw", part.as_str()];
        args.extend(option.as_deref());
        args.extend(["--", &query]);
        let bytes = self.run("show", args)?;
        if copy.is_some() {
            check_message_copy(&self.message_files(id)?, copy, "reading attachment")?;
        }
        Ok(bytes)
    }

    #[cfg(test)]
    pub fn reply(&self, id: &str, all: bool) -> Result<Vec<u8>> {
        self.reply_duplicate(id, all, None)
    }

    pub fn reply_duplicate(
        &self,
        id: &str,
        all: bool,
        duplicate: Option<usize>,
    ) -> Result<Vec<u8>> {
        let recipients = if all {
            "--reply-to=all"
        } else {
            "--reply-to=sender"
        };
        let option = duplicate_option(duplicate)?;
        let query = message_query(id)?;
        let mut args = vec!["--format=default", recipients];
        args.extend(option.as_deref());
        args.extend(["--", &query]);
        let reply = self.run("reply", args)?;
        ensure!(!reply.is_empty(), "message {id:?} was not found");
        if let Ok(reply_text) = std::str::from_utf8(&reply)
            && let Some((headers, body)) = reply_text.split_once("\n\n")
            && body.lines().any(|line| line == REPLY_HTML_PLACEHOLDER)
        {
            let message = self.show_message(id, duplicate, &["--include-html"])?;
            let rendered = render_parts(message.body, self.cancel.as_ref())?;
            if rendered.kind == BodyKind::Html && !rendered.text.is_empty() {
                return Ok(quote_html_reply(headers, body, &rendered.text).into_bytes());
            }
        }
        Ok(reply)
    }

    pub fn reindex(&self) -> Result<()> {
        self.run("new", ["--no-hooks"])?;
        Ok(())
    }

    fn change_tags(&self, query: &str, changes: &[String]) -> Result<()> {
        let args = changes.iter().map(String::as_str).chain(["--", query]);
        self.run("tag", args)?;
        Ok(())
    }

    fn json<T: DeserializeOwned>(&self, action: &str, options: &[&str], query: &str) -> Result<T> {
        let args = JSON_FORMAT.into_iter().chain(options.iter().copied());
        let output = self.run(action, args.chain(["--", query]))?;
        let decoded = serde_json::from_slice(&output)
            .with_context(|| format!("decode notmuch {action} JSON"))?;
        check_cancelled(self.cancel.as_ref())?;
        Ok(decoded)
    }

    fn command<'a>(&self, action: &str, args: impl IntoIterator<Item = &'a str>) -> Command {
        let mut command = Command::new("notmuch");
        if let Some(config) = &self.config {
            let mut option = OsString::from("--config=");
            option.push(config);
            command.arg(option);
        }
        command.arg(action).args(args);
        command
    }

    fn run<'a>(&self, action: &str, args: impl IntoIterator<Item = &'a str>) -> Result<Vec<u8>> {
        let mut command = self.command(action, args);
        let result = match self.cancel.as_ref() {
            Some(cancel) => cancellable_output(command, cancel),
            None => command.output().map_err(Into::into),
        }
        .with_context(|| format!("run notmuch {action}"))?;
        check_status(action, result.status, &result.stderr)?;
        Ok(result.stdout)
    }
}

fn exclusion_option(include_excluded: bool) -> Option<&'static str> {
    include_excluded.then_some("--exclude=false")
}

fn check_cancelled(cancel: Option<&Cancellation>) -> Result<()> {
    ensure!(!cancel.is_some_and(Cancellation::is_cancelled), "cancelled");
    Ok(())
}

fn check_status(action: &str, status: ExitStatus, stderr: &[u8]) -> Result<()> {
    if !status.success() {
        let error = String::from_utf8_lossy(stderr);
        let error = error.trim();
        if error.is_empty() {
            bail!("notmuch {action} failed ({status})");
        }
        bail!("notmuch {action} failed ({status}): {error}");
    }
    Ok(())
}

fn stream_search(
    command: Command,
    cancel: &Cancellation,
    publish: &mut impl FnMut(Vec<Row>),
) -> Result<Vec<Row>> {
    ensure!(!cancel.is_cancelled(), "cancelled");
    let mut stderr = tempfile::tempfile().context("allocate search stderr")?;
    let mut child = smol::process::Command::from(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr.try_clone()?)
        .kill_on_drop(true)
        .spawn()?;
    let stdout = child.stdout.take().context("missing search stdout")?;
    let parsed = parse_streamed_rows(
        BufReader::with_capacity(64 * 1024, CancellableReader { stdout, cancel }),
        cancel,
        publish,
    );
    let status = if parsed
        .as_ref()
        .is_err_and(|error| error.is_syntax() || error.is_data())
    {
        let Some(status) = child.try_status()? else {
            stop_child(&mut child)?;
            return parsed.context("decode notmuch search JSON");
        };
        ensure!(!cancel.is_cancelled(), "cancelled");
        status
    } else {
        wait_for_child(&mut child, cancel)?
    };
    if !status.success() {
        let mut output = Vec::new();
        stderr.rewind()?;
        stderr.read_to_end(&mut output)?;
        check_status("search", status, &output)?;
    }
    parsed.context("decode notmuch search JSON")
}

fn wait_for_child(child: &mut smol::process::Child, cancel: &Cancellation) -> Result<ExitStatus> {
    let status = wait_or_cancel(cancel, child.status());
    if cancel.is_cancelled() {
        stop_child(child)?;
        bail!("cancelled");
    }
    status.context("wait for command")
}

fn stop_child(child: &mut smol::process::Child) -> Result<()> {
    let _ = child.kill();
    smol::block_on(child.status()).context("reap stopped command")?;
    Ok(())
}

struct CancellableReader<'a> {
    stdout: smol::process::ChildStdout,
    cancel: &'a Cancellation,
}

impl Read for CancellableReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        wait_or_cancel(self.cancel, self.stdout.read(bytes))
    }
}

fn wait_or_cancel<T>(
    cancel: &Cancellation,
    action: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    smol::block_on(smol::future::race(
        async {
            cancel.cancelled().await;
            Err(io::Error::other("cancelled"))
        },
        action,
    ))
}

fn parse_streamed_rows(
    source: impl Read,
    cancel: &Cancellation,
    publish: &mut impl FnMut(Vec<Row>),
) -> serde_json::Result<Vec<Row>> {
    struct Rows<'a, F> {
        cancel: &'a Cancellation,
        publish: &'a mut F,
    }

    impl<'de, F: FnMut(Vec<Row>)> Visitor<'de> for Rows<'_, F> {
        type Value = Vec<Row>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an array of Notmuch thread summaries")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
            let mut limit = 32;
            let mut rows = Vec::with_capacity(limit);
            while let Some(row) = sequence.next_element::<SearchSummary>()? {
                if self.cancel.is_cancelled() {
                    return Err(serde::de::Error::custom("cancelled"));
                }
                rows.push(row.into());
                if rows.len() == limit {
                    limit = 512;
                    (self.publish)(std::mem::replace(&mut rows, Vec::with_capacity(limit)));
                }
            }
            Ok(rows)
        }
    }

    let mut decoder = serde_json::Deserializer::from_reader(source);
    let tail = decoder.deserialize_seq(Rows { cancel, publish })?;
    decoder.end()?;
    Ok(tail)
}

fn cancellable_output(command: Command, cancel: &Cancellation) -> Result<Output> {
    ensure!(!cancel.is_cancelled(), "cancelled");
    let mut stderr = tempfile::tempfile().context("allocate command stderr")?;
    let mut child = smol::process::Command::from(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr.try_clone()?)
        .kill_on_drop(true)
        .spawn()?;
    let mut stdout = child.stdout.take().context("missing command stdout")?;
    let mut bytes = Vec::new();
    if let Err(error) = wait_or_cancel(cancel, stdout.read_to_end(&mut bytes)) {
        stop_child(&mut child)?;
        ensure!(!cancel.is_cancelled(), "cancelled");
        return Err(error).context("read command stdout");
    }
    let status = wait_for_child(&mut child, cancel)?;
    stderr.rewind()?;
    let mut errors = Vec::new();
    stderr.read_to_end(&mut errors)?;
    Ok(Output {
        status,
        stdout: bytes,
        stderr: errors,
    })
}

fn message_query(id: &str) -> Result<String> {
    ensure!(!id.is_empty(), "message ID is empty");
    Ok(format!("id:\"{}\"", id.replace('"', "\"\"")))
}

fn check_message_copy(
    files: &[PathBuf],
    copy: Option<(usize, &Path)>,
    operation: &str,
) -> Result<()> {
    if let Some((index, path)) = copy {
        ensure!(
            files.get(index).map(PathBuf::as_path) == Some(path),
            "selected message copy changed while {operation}"
        );
    }
    Ok(())
}

fn duplicate_option(duplicate: Option<usize>) -> Result<Option<String>> {
    duplicate
        .map(|index| {
            let number = index.checked_add(1).context("invalid message copy index")?;
            Ok(format!("--duplicate={number}"))
        })
        .transpose()
}

fn tag_argument(direction: char, tag: &str) -> Result<String> {
    ensure!(!tag.is_empty(), "tag is empty");
    Ok(format!("{direction}{tag}"))
}

fn collect_messages(
    nodes: Vec<ThreadNode>,
    output: &mut Vec<Message>,
    matched_only: bool,
    cancel: Option<&Cancellation>,
) -> Result<()> {
    for ThreadNode(message, replies) in nodes {
        check_cancelled(cancel)?;
        if let Some(message) = message
            && (!matched_only || message.matched)
        {
            output.push(message.into_message(cancel)?);
        }
        collect_messages(replies, output, matched_only, cancel)?;
    }
    Ok(())
}

fn quote_html_reply(headers: &str, body: &str, html_text: &str) -> String {
    let mut reply = String::with_capacity(headers.len() + body.len() + html_text.len());
    reply.push_str(headers);
    reply.push_str("\n\n");
    let mut quoted = false;
    for line in body.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) != REPLY_HTML_PLACEHOLDER {
            reply.push_str(line);
        } else if !quoted {
            for line in html_text.lines() {
                reply.push_str("> ");
                reply.extend(line.chars().filter(|ch| !ch.is_control() || *ch == '\t'));
                reply.push('\n');
            }
            quoted = true;
        }
    }
    reply
}

impl ShowMessage {
    fn into_message(self, cancel: Option<&Cancellation>) -> Result<Message> {
        check_cancelled(cancel)?;
        let mut attachment_count = 0;
        visit_attachments(&self.body, &mut |_| attachment_count += 1);
        let rendered = render_parts(self.body, cancel)?;
        Ok(Message {
            id: self.id,
            subject: self.headers.subject,
            from: self.headers.from,
            to: self.headers.to,
            cc: self.headers.cc,
            date: self.headers.date,
            timestamp: self.timestamp,
            attachment_count,
            body: Arc::new(rendered.text),
            tags: self.tags,
            files: self.filename,
        })
    }
}

fn render_parts(parts: Vec<MimePart>, cancel: Option<&Cancellation>) -> Result<BodyText> {
    let mut body = BodyText::default();
    for part in parts {
        let rendered = render_part(part, cancel)?;
        if rendered.text.is_empty() {
            continue;
        }
        if body.text.is_empty() {
            body = rendered;
            continue;
        }
        if !body.text.ends_with('\n') {
            body.text.push('\n');
        }
        body.text.push_str(&rendered.text);
        body.kind = body.kind.max(rendered.kind);
    }
    Ok(body)
}

fn visit_attachments(parts: &[MimePart], visit: &mut impl FnMut(&MimePart)) {
    for part in parts {
        if part.is_attachment()
            || part.kind.eq_ignore_ascii_case("text/calendar")
            || part.kind.eq_ignore_ascii_case("message/rfc822")
        {
            visit(part);
        } else if let Some(MimeContent::Parts(parts)) = &part.content {
            visit_attachments(parts, visit);
        }
    }
}

impl MimePart {
    fn to_attachment(&self) -> Attachment {
        let kind = self.kind.to_ascii_lowercase();
        let name = self
            .filename
            .as_ref()
            .filter(|name| !name.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| {
                let extension = match kind.as_str() {
                    "text/calendar" => ".ics",
                    "text/plain" => ".txt",
                    "text/html" => ".html",
                    "message/rfc822" => ".eml",
                    _ => "",
                };
                format!("part-{}{extension}", self.number)
            });
        Attachment {
            part: self.number,
            name,
            kind,
        }
    }

    fn is_attachment(&self) -> bool {
        self.filename.is_some()
            || self
                .disposition
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("attachment"))
    }
}

#[derive(Default)]
struct LinkList {
    urls: Vec<String>,
    seen: HashSet<Url>,
}

impl LinkList {
    fn collect(&mut self, part: MimePart) {
        if part.is_attachment() {
            return;
        }
        match (part.kind.to_ascii_lowercase().as_str(), part.content) {
            ("text/plain", Some(MimeContent::Text(text))) => {
                for word in text.split(|ch: char| {
                    ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '\x60')
                }) {
                    let url = word.trim_start_matches(['(', '[', '{']);
                    let url = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
                    self.push(trim_url_closers(url));
                }
            }
            ("text/html", Some(MimeContent::Text(html))) => self.html(&html),
            (kind, Some(MimeContent::Parts(parts))) if kind.starts_with("multipart/") => {
                for child in parts {
                    self.collect(child);
                }
            }
            _ => {}
        }
    }

    fn push(&mut self, value: &str) {
        let value = value.trim();
        let Some((scheme, authority)) = value.split_once("://") else {
            return;
        };
        if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            || authority.starts_with(['/', '\\'])
            || value
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            return;
        }
        if let Ok(url) = Url::parse(value) {
            if url.has_host() && self.seen.insert(url) {
                self.urls.push(value.to_owned());
            }
        }
    }

    fn html(&mut self, mut html: &str) {
        while let Some((_, rest)) = html.split_once('<') {
            if let Some(comment) = rest.strip_prefix("!--") {
                let Some((_, after)) = comment.split_once("-->") else {
                    return;
                };
                html = after;
                continue;
            }
            html = rest;
            if !rest
                .starts_with(|ch: char| ch.is_ascii_alphabetic() || matches!(ch, '/' | '!' | '?'))
            {
                continue;
            }
            let Some(end) = html_tag_end(rest) else {
                return;
            };
            let tag = &rest[..end];
            html = &rest[end + 1..];
            let boundary = tag
                .find(|ch: char| ch.is_ascii_whitespace() || ch == '/')
                .unwrap_or(tag.len());
            let name = &tag[..boundary];
            if name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style") {
                html = after_hidden_element(html, name);
            } else if (name.eq_ignore_ascii_case("a") || name.eq_ignore_ascii_case("area"))
                && let Some(href) = html_href(&tag[boundary..])
            {
                self.push(&html_escape::decode_html_entities(href));
            }
        }
    }
}

fn trim_url_closers(mut value: &str) -> &str {
    let mut balances = [0isize; 3];
    for byte in value.bytes() {
        if let Some((pair, change)) = url_bracket(byte) {
            balances[pair] += change;
        }
    }
    while let Some((pair, 1)) = value.bytes().next_back().and_then(url_bracket) {
        if balances[pair] <= 0 {
            break;
        }
        balances[pair] -= 1;
        value = &value[..value.len() - 1];
    }
    value
}

fn url_bracket(byte: u8) -> Option<(usize, isize)> {
    match byte {
        b'(' => Some((0, -1)),
        b')' => Some((0, 1)),
        b'[' => Some((1, -1)),
        b']' => Some((1, 1)),
        b'{' => Some((2, -1)),
        b'}' => Some((2, 1)),
        _ => None,
    }
}

fn html_href(mut attributes: &str) -> Option<&str> {
    while !attributes.is_empty() {
        attributes = attributes.trim_start();
        let boundary = attributes
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '=')
            .unwrap_or(attributes.len());
        let name = &attributes[..boundary];
        attributes = attributes[boundary..].trim_start();
        let Some(value) = attributes.strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let (value, rest) =
            if let Some(quote) = value.chars().next().filter(|ch| matches!(ch, '"' | '\'')) {
                value[quote.len_utf8()..].split_once(quote)?
            } else {
                let boundary = value.find(char::is_whitespace).unwrap_or(value.len());
                value.split_at(boundary)
            };
        if name.eq_ignore_ascii_case("href") {
            return Some(value);
        }
        attributes = rest;
    }
    None
}

fn render_part(part: MimePart, cancel: Option<&Cancellation>) -> Result<BodyText> {
    check_cancelled(cancel)?;
    if part.is_attachment() {
        return Ok(BodyText::default());
    }

    let kind = part.kind.to_ascii_lowercase();
    Ok(match (kind.as_str(), part.content) {
        ("text/plain", Some(MimeContent::Text(text))) if !text.trim().is_empty() => BodyText {
            kind: BodyKind::Plain,
            text,
        },
        ("text/html", Some(MimeContent::Text(html))) => BodyText {
            kind: BodyKind::Html,
            text: html_text(&html, cancel)?,
        },
        ("multipart/alternative", Some(MimeContent::Parts(parts))) => {
            let mut body = BodyText::default();
            for part in parts {
                let candidate = render_part(part, cancel)?;
                if candidate.kind >= body.kind && !candidate.text.trim().is_empty() {
                    body = candidate;
                }
            }
            body
        }
        ("multipart/related", Some(MimeContent::Parts(parts))) => parts
            .into_iter()
            .next()
            .map(|part| render_part(part, cancel))
            .transpose()?
            .unwrap_or_default(),
        (_, Some(MimeContent::Parts(parts))) if kind.starts_with("multipart/") => {
            render_parts(parts, cancel)?
        }
        _ => BodyText::default(),
    })
}

fn html_text(html: &str, cancel: Option<&Cancellation>) -> Result<String> {
    check_cancelled(cancel)?;
    let mut text = String::new();
    let mut rest = html;
    while let Some(index) = rest.find('<') {
        check_cancelled(cancel)?;
        push_html_text(&mut text, &rest[..index]);
        rest = &rest[index + 1..];
        if let Some(comment) = rest.strip_prefix("!--") {
            let Some((_, after)) = comment.split_once("-->") else {
                return Ok(text.trim().to_owned());
            };
            rest = after;
            continue;
        }
        if !rest.starts_with(|ch: char| ch.is_ascii_alphabetic() || matches!(ch, '/' | '!' | '?')) {
            text.push('<');
            continue;
        }
        let Some(end) = html_tag_end(rest) else {
            text.push('<');
            push_html_text(&mut text, rest);
            return Ok(text.trim().to_owned());
        };
        let tag = rest[..end].trim().to_ascii_lowercase();
        rest = &rest[end + 1..];
        let closing = tag.starts_with('/');
        let name = tag
            .trim_start_matches('/')
            .split(|ch: char| ch.is_ascii_whitespace() || ch == '/')
            .next()
            .unwrap_or_default();
        if matches!(name, "head" | "script" | "style") && !closing {
            rest = after_hidden_element(rest, name);
        } else if matches!(
            name,
            "br" | "div" | "p" | "li" | "tr" | "blockquote" | "hr" | "h1" | "h2" | "h3"
        ) && !text.ends_with('\n')
        {
            if text.ends_with(' ') {
                text.pop();
            }
            text.push('\n');
        }
    }
    push_html_text(&mut text, rest);
    Ok(text.trim().to_owned())
}

fn after_hidden_element<'a>(html: &'a str, name: &str) -> &'a str {
    for (start, _) in html.match_indices("</") {
        let tail = &html[start + 2..];
        let Some(prefix) = tail.get(..name.len()) else {
            continue;
        };
        if prefix.eq_ignore_ascii_case(name) {
            let tail = tail[name.len()..].trim_start();
            if let Some(after) = tail.strip_prefix('>') {
                return after;
            }
        }
    }
    ""
}

fn html_tag_end(rest: &str) -> Option<usize> {
    let mut quote = None;
    for (index, ch) in rest.char_indices() {
        match quote {
            Some(open) if ch == open => quote = None,
            Some(_) => {}
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch == '>' => return Some(index),
            None => {}
        }
    }
    None
}

fn push_html_text(output: &mut String, fragment: &str) {
    for ch in html_escape::decode_html_entities(fragment).chars() {
        if ch.is_whitespace() {
            if !output.is_empty() && !output.ends_with([' ', '\n']) {
                output.push(' ');
            }
        } else {
            output.push(ch);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, io, time::Duration};

    use super::*;

    #[test]
    fn trims_surplus_url_brackets_without_changing_balanced_punctuation() {
        let url = "https://[2001:db8::1]/topic_(example)?format=[compact]&value={a,b}";
        assert_eq!(trim_url_closers(url), url);
        assert_eq!(trim_url_closers(&format!("{url})]}}")), url);
        assert_eq!(
            trim_url_closers(&format!("{url}{}", ")".repeat(100_000))),
            url
        );

        let text = format!("See ({url}), then https://example.invalid/?x=hi,there&y=yes.");
        let mut links = LinkList::default();
        links.collect(MimePart {
            number: 1,
            kind: "text/plain".into(),
            disposition: None,
            filename: None,
            content: Some(MimeContent::Text(text)),
        });
        assert_eq!(
            links.urls,
            [url, "https://example.invalid/?x=hi,there&y=yes"]
        );
    }

    #[test]
    fn renders_replies_below_missing_messages_and_prefers_plain_text() -> Result<()> {
        let json = r#"[[[null, [[{
            "id": "reply@example.invalid",
            "filename": ["/mail/cur/one", "/mail/archive/cur/one"],
            "headers": {"Subject": "Re: Project", "From": "Writer <writer@example.invalid>"},
            "tags": ["inbox"],
            "body": [{"id": 1, "content-type": "multipart/mixed", "content": [
                {"id": 2, "content-type": "multipart/alternative", "content": [
                    {"id": 3, "content-type": "text/plain", "content": "Plain reply\n"},
                    {"id": 4, "content-type": "text/html", "content": "<p>HTML reply</p>"}
                ]},
                {"id": 5, "content-type": "text/plain", "filename": "attachment.txt", "content": "Attachment"},
                {"id": 6, "content-type": "message/rfc822", "content": [{"headers": {}, "body": []}]}
            ]}]
        }, []]]]]]"#;
        let mut messages = Vec::new();
        for thread in serde_json::from_str::<Vec<Vec<ThreadNode>>>(json)? {
            collect_messages(thread, &mut messages, false, None)?;
        }
        assert_eq!(
            messages,
            vec![Message {
                id: "reply@example.invalid".into(),
                subject: "Re: Project".into(),
                from: "Writer <writer@example.invalid>".into(),
                to: String::new(),
                cc: String::new(),
                date: String::new(),
                timestamp: 0,
                attachment_count: 2,
                body: Arc::new("Plain reply\n".into()),
                tags: vec!["inbox".into()],
                files: vec!["/mail/cur/one".into(), "/mail/archive/cur/one".into()],
            }]
        );
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn streams_a_batch_before_the_command_writes_its_tail() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let released = directory.path().join("release-tail");
        let row = r#"{"thread":"first","subject":"Synthetic thread","authors":"Tester","tags":[],"timestamp":1}"#;
        let head = format!(
            "[{}",
            std::iter::repeat_n(row, 32).collect::<Vec<_>>().join(",")
        );
        let tail = format!(
            ",{}]",
            std::iter::repeat_n(row, 513).collect::<Vec<_>>().join(",")
        );
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"printf '%s' "$1"; i=0; while [ ! -f "$3" ]; do
                    [ "$i" -lt 200 ] || { echo 'first batch did not arrive' >&2; exit 1; }
                    i=$((i+1)); sleep 0.01
                done; printf '%s' "$2""#,
                "test",
                &head,
                &tail,
            ])
            .arg(&released);
        let mut sizes = Vec::new();
        let tail = stream_search(command, &Cancellation::new(), &mut |batch| {
            if sizes.is_empty() {
                fs::write(&released, "").expect("release fake search tail");
            }
            sizes.push(batch.len());
        })?;
        assert_eq!(sizes, [32, 512]);
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].id, "thread:first");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn preserves_command_failure_instead_of_returning_a_valid_json_tail() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            r#"printf '[]'; echo 'synthetic database error' >&2; exit 17"#,
        ]);
        let error = stream_search(command, &Cancellation::new(), &mut |_| {
            panic!("unexpected batch");
        })
        .unwrap_err();
        assert!(error.to_string().contains("synthetic database error"));
        assert!(error.to_string().contains("17"));
    }

    #[test]
    #[cfg(unix)]
    fn malformed_search_stops_the_child_without_waiting_for_more_output() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf '[invalid'; exec sleep 8"]);
        let started = std::time::Instant::now();
        let error = stream_search(command, &Cancellation::new(), &mut |_| {
            panic!("unexpected batch");
        })
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(error.to_string(), "decode notmuch search JSON");
    }

    #[test]
    #[cfg(unix)]
    fn cancels_while_the_search_stdout_is_stalled() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let started = directory.path().join("started");
        let cancel = Cancellation::new();
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut command = Command::new("sh");
                command
                    .args([
                        "-c",
                        "printf '['; echo ready > \"$1\"; exec sleep 30",
                        "test",
                    ])
                    .arg(&started);
                stream_search(command, &cancel, &mut |_| panic!("unexpected batch"))
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !started.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let cancelled_at = std::time::Instant::now();
            cancel.cancel();
            let result = worker.join().expect("search worker");
            assert!(cancelled_at.elapsed() < Duration::from_secs(3));
            result
        });
        assert!(started.exists());
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn cancels_a_running_command_with_output() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let started = directory.path().join("started");
        let cancel = Cancellation::new();
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let mut command = Command::new("sh");
                command
                    .args([
                        "-c",
                        "echo output; echo diagnostics >&2; echo ready > \"$1\"; exec sleep 30",
                        "test",
                    ])
                    .arg(&started);
                cancellable_output(command, &cancel)
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !started.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.cancel();
            worker.join().expect("command worker")
        });
        assert!(started.exists());
        assert_eq!(result.unwrap_err().to_string(), "cancelled");
        Ok(())
    }

    #[test]
    fn renders_html_as_readable_text() -> Result<()> {
        assert_eq!(
            html_text(
                "<head><title>Hidden</title></head><p>Six &amp; seven</p>\n<div><a title='1 > 0'>Link</a><br>Next</div><!-- hidden -->",
                None,
            )?,
            "Six & seven\nLink\nNext"
        );
        assert_eq!(
            html_text(
                "<SCRIPT>if (3 < 9) console.log(\"hidden\")</SCRIPT><p>3 < 9</p>",
                None
            )?,
            "3 < 9"
        );
        let cancel = Cancellation::new();
        cancel.cancel();
        assert_eq!(
            html_text("<p>Abandoned</p>", Some(&cancel))
                .unwrap_err()
                .to_string(),
            "cancelled"
        );
        Ok(())
    }

    #[test]
    fn quotes_literal_message_ids() -> Result<()> {
        assert_eq!(message_query("a\" ) OR *")?, r#"id:"a"" ) OR *""#);
        assert!(message_query("").is_err());
        Ok(())
    }

    #[test]
    fn synthetic_mail_workflow() -> Result<()> {
        match Command::new("notmuch").arg("--version").output() {
            Ok(version) => ensure!(version.status.success(), "notmuch --version failed"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }

        let directory = tempfile::tempdir()?;
        let config = directory.path().join("notmuch config");
        let maildir = directory.path().join("mail");
        for name in ["cur", "new", "tmp"] {
            fs::create_dir_all(maildir.join(name))?;
        }
        fs::write(
            &config,
            format!(
                "[database]\npath={}\n[user]\nname=Tester\nprimary_email=test@example.invalid\nother_email=alias@example.invalid\n[new]\ntags=inbox;unread\n[maildir]\nsynchronize_flags=false\n[search]\nexclude_tags=spam;\n",
                maildir.display()
            ),
        )?;
        let file = maildir.join("new").join("synthetic");
        let message = concat!(
            "From: Writer <writer@example.invalid>\n",
            "To: Tester <alias@example.invalid>\n",
            "Cc: Reader <reader@example.invalid>\n",
            "Message-ID: <sample@example.invalid>\n",
            "References: <parent@example.invalid>\n",
            "Date: Fri, 4 Dec 2026 09:00:00 +0000\n",
            "Subject: Synthetic delivery\n",
            "MIME-Version: 1.0\n",
            "Content-Type: text/html; charset=iso-8859-1\n",
            "Content-Transfer-Encoding: quoted-printable\n",
            "\n",
            "<p><a href=3D'https://first.example.invalid/view?one=3D1&amp;two=3D2'>=\n",
            "HTML &amp; fallback</a></p><p>Caf=E9</p>\n"
        );
        fs::write(&file, message)?;

        let backend = Backend::new(Some(config));
        backend.reindex()?;
        let rows = backend.search("tag:inbox")?;
        let streamed = backend.stream_rows("tag:inbox", false, &Cancellation::new(), |_| {
            panic!("single-row search should only return its tail");
        })?;
        assert_eq!(streamed, rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject, "Synthetic delivery");
        assert!(rows[0].id.starts_with("thread:"));
        assert_eq!((rows[0].total, rows[0].matched), (1, 1));
        assert_eq!(
            backend
                .with_cancel(Cancellation::new())
                .search("tag:inbox")?,
            rows
        );
        let cancelled = Cancellation::new();
        cancelled.cancel();
        assert!(backend.with_cancel(cancelled).search("tag:inbox").is_err());
        assert!(backend.search("subject:unmatched")?.is_empty());

        let messages = backend.thread(&rows[0].id)?;
        assert_eq!(messages.len(), 1);
        let sample = &messages[0];
        assert_eq!(sample.body.as_str(), "HTML & fallback\nCafé");
        assert_eq!(sample.to, "Tester <alias@example.invalid>");
        assert_eq!(sample.cc, "Reader <reader@example.invalid>");
        assert!(!sample.date.is_empty());
        assert_eq!(sample.timestamp, 1_796_374_800);
        assert_eq!(sample.attachment_count, 0);
        assert_eq!(sample.files, [file]);
        assert_eq!(
            backend.message_ids(&rows[0].id, false)?,
            ["sample@example.invalid"]
        );
        assert_eq!(backend.raw(&sample.id)?, message.as_bytes());
        assert!(backend.raw("unmatched@example.invalid").is_err());
        assert!(backend.reply("unmatched@example.invalid", false).is_err());
        let reply = String::from_utf8(backend.reply(&sample.id, false)?)?;
        assert!(reply.contains("To: Writer <writer@example.invalid>"));
        assert!(!reply.contains("reader@example.invalid"));
        let reply_all = String::from_utf8(backend.reply(&sample.id, true)?)?;
        let (headers, _) = reply_all.split_once("\n\n").context("reply body missing")?;
        assert!(headers.contains("From: Tester <alias@example.invalid>"));
        assert!(headers.contains("Cc: Reader <reader@example.invalid>"));
        assert_eq!(headers.matches("alias@example.invalid").count(), 1);
        for reply in [&reply, &reply_all] {
            assert!(reply.contains("Subject: Re: Synthetic delivery\n"));
            assert!(reply.contains("In-Reply-To: <sample@example.invalid>\n"));
            assert!(
                reply.contains("References: <parent@example.invalid> <sample@example.invalid>\n")
            );
            assert!(reply.contains("> HTML & fallback\n> Café\n"));
            assert!(!reply.contains(REPLY_HTML_PLACEHOLDER));
        }

        backend.mark_read(&sample.id)?;
        backend.mark_read(&sample.id)?;
        assert!(backend.search("tag:unread")?.is_empty());
        backend.update_tags(&sample.id, &["archived"], &["inbox"])?;
        assert!(backend.search("tag:inbox")?.is_empty());
        assert_eq!(backend.search("tag:archived")?.len(), 1);
        backend.update_tags(&sample.id, &[], &["archived"])?;
        assert!(backend.search("tag:archived")?.is_empty());

        let duplicate = maildir.join("cur").join("with-attachments:2,S");
        fs::write(
            &duplicate,
            concat!(
                "From: Writer <writer@example.invalid>\n",
                "To: Tester <test@example.invalid>\n",
                "Message-ID: <sample@example.invalid>\n",
                "Subject: Delivery with attachments\n",
                "MIME-Version: 1.0\n",
                "Content-Type: multipart/mixed; boundary=outer\n\n",
                "--outer\nContent-Type: multipart/alternative; boundary=alternatives\n\n",
                "--alternatives\nContent-Type: text/plain\n\nPlain (https://second.example.invalid/topic_(example)).\n",
                "--alternatives\nContent-Type: text/html\n\n",
                "<!-- <a href='https://hidden.example.invalid'>Hidden</a> -->",
                "<script>let tag = \"<a href='https://script.example.invalid'>\"</script>",
                "<A data-note='x > y' HREF=https://SECOND.example.invalid/topic_(example)>Duplicate</A>",
                "<a href='mailto:a@example.invalid'>Mail</a>",
                "<a href='http:///invalid.example.invalid'>Invalid</a>",
                "<a href='https://third.example.invalid/?x=1&amp;y=2'>Third</a>\n",
                "--alternatives\nContent-Type: text/calendar\n\nBEGIN:VCALENDAR\nEND:VCALENDAR\n",
                "--alternatives--\n",
                "--outer\nContent-Type: application/octet-stream\n",
                "Content-Disposition: attachment; filename=test.bin\n",
                "Content-Transfer-Encoding: base64\n\nAQI=\n",
                "--outer\nContent-Type: text/plain\n",
                "Content-Disposition: attachment; filename=empty.txt\n\n",
                "--outer--\n",
            ),
        )?;
        backend.reindex()?;
        let files = backend.message_files(&sample.id)?;
        assert_eq!(files.len(), 2);
        let index = files
            .iter()
            .position(|path| path == &duplicate)
            .context("duplicate file missing")?;
        let original = backend.message(&sample.id, Some(1 - index))?;
        assert_eq!(original.subject, "Synthetic delivery");
        assert_eq!(original.body.as_str(), "HTML & fallback\nCafé");
        let copy = backend.message(&sample.id, Some(index))?;
        assert_eq!(copy.files.get(index), Some(&duplicate));
        assert_eq!(copy.subject, "Delivery with attachments");
        assert!(copy.body.starts_with("Plain "));
        assert_eq!(copy.attachment_count, 3);
        let original_reply =
            String::from_utf8(backend.reply_duplicate(&sample.id, false, Some(1 - index))?)?;
        assert!(original_reply.contains("> HTML & fallback\n> Café\n"));
        let copy_reply =
            String::from_utf8(backend.reply_duplicate(&sample.id, true, Some(index))?)?;
        assert!(copy_reply.contains("> Plain (https://second.example.invalid/topic_(example))."));
        assert!(!copy_reply.contains("Café"));
        let original_copy = Some((1 - index, files[1 - index].as_path()));
        let attachment_copy = Some((index, duplicate.as_path()));
        let mismatched_copy = Some((index, files[1 - index].as_path()));
        assert_eq!(
            backend.links(&sample.id, original_copy)?,
            ["https://first.example.invalid/view?one=1&two=2"]
        );
        assert_eq!(
            backend.links(&sample.id, attachment_copy)?,
            [
                "https://second.example.invalid/topic_(example)",
                "https://third.example.invalid/?x=1&y=2",
            ]
        );
        assert_eq!(
            backend
                .links(&sample.id, mismatched_copy)
                .unwrap_err()
                .to_string(),
            "selected message copy changed while listing links"
        );
        assert_eq!(
            backend.message(&sample.id, None)?,
            backend.message(&sample.id, Some(0))?
        );
        assert!(backend.attachments(&sample.id, original_copy)?.is_empty());
        let attachments = backend.attachments(&sample.id, attachment_copy)?;
        assert_eq!(attachments.len(), 3);
        assert_eq!(attachments[0].name, "part-5.ics");
        assert_eq!(attachments[1].name, "test.bin");
        assert_eq!(attachments[2].name, "empty.txt");
        assert_eq!(
            backend
                .attachments(&sample.id, mismatched_copy)
                .unwrap_err()
                .to_string(),
            "selected message copy changed while listing attachments"
        );
        assert_eq!(backend.attachment(&sample.id, attachment_copy, 6)?, [1, 2]);
        assert!(
            backend
                .attachment(&sample.id, attachment_copy, 7)?
                .is_empty()
        );
        assert!(backend.attachment(&sample.id, attachment_copy, 4).is_err());
        assert_eq!(
            backend
                .attachment(&sample.id, mismatched_copy, 6)
                .unwrap_err()
                .to_string(),
            "selected message copy changed while reading attachment"
        );
        assert!(
            backend
                .attachments(&sample.id, Some((2, duplicate.as_path())))
                .is_err()
        );

        let other_id = "other@example.invalid";
        fs::write(
            maildir.join("new").join("other"),
            message.replace(&sample.id, other_id).replace(
                "References: <parent@example.invalid>",
                "References: <sample@example.invalid>",
            ),
        )?;
        backend.reindex()?;
        for id in [sample.id.as_str(), other_id] {
            backend.update_tags(id, &["staged", "retained"], &[])?;
        }
        let other_tags = backend.message_tags(other_id)?;
        let original_tags = backend.message_tags(&sample.id)?;
        assert!(backend.update_tags(&sample.id, &[""], &["staged"]).is_err());
        assert_eq!(backend.message_tags(&sample.id)?, original_tags);
        backend.update_tags(&sample.id, &["archived"], &["staged"])?;
        let updated_tags = backend.message_tags(&sample.id)?;
        assert!(updated_tags.iter().any(|tag| tag == "archived"));
        assert!(updated_tags.iter().any(|tag| tag == "retained"));
        assert!(!updated_tags.iter().any(|tag| tag == "staged"));
        assert_eq!(backend.message_tags(other_id)?, other_tags);
        let light = backend.thread_headers(&rows[0].id, false)?;
        assert_eq!(
            light
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            [sample.id.as_str(), other_id]
        );
        assert_eq!(light[0].files, files);
        assert_eq!(light[0].tags, updated_tags);
        assert_eq!(light[1].tags, other_tags);
        let mut full = backend.thread(&rows[0].id)?;
        assert!(full.iter().all(|message| !message.body.is_empty()));
        for message in &mut full {
            message.body = Arc::default();
            message.attachment_count = 0;
        }
        assert_eq!(light, full);
        let scoped_query = format!("({}) AND tag:archived", rows[0].id);
        assert_eq!(
            backend.thread_headers(&scoped_query, false)?,
            [light[0].clone()]
        );
        assert_eq!(backend.thread(&scoped_query)?.len(), 2);

        backend.update_tags(&sample.id, &["spam", "spam-review"], &[])?;
        let query = "tag:spam-review";
        assert!(backend.message_ids(query, false)?.is_empty());
        assert_eq!(backend.message_ids(query, true)?, [sample.id.clone()]);
        assert!(backend.thread_headers(query, false)?.is_empty());
        assert_eq!(backend.thread_headers(query, true)?[0].id, sample.id);
        assert!(
            backend
                .stream_rows(query, false, &Cancellation::new(), |_| {})?
                .is_empty()
        );
        assert_eq!(
            backend.stream_rows(query, true, &Cancellation::new(), |_| {})?[0].matched,
            1
        );
        Ok(())
    }
}
