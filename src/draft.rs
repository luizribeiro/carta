use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use lettre::Address;
use lettre::message::header::{
    Bcc, Cc, ContentTransferEncoding, ContentType, From as FromHeader, HeaderName, HeaderValue,
    Headers, MimeVersion, ReplyTo, To,
};
use lettre::message::{Attachment, Body, Mailbox, Mailboxes, MultiPart, SinglePart};
use mailparse::{DispositionType, MailHeaderMap, ParsedMail};
use std::collections::HashSet;
use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const ATTACHMENT_DRAFT_HEADER: &str = "X-Carta-Attachment-Draft";
const ATTACHMENT_COUNT_HEADER: &str = "X-Carta-Attachment-Count";

pub struct OutgoingAttachment {
    pub name: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

pub struct ImportedDraft {
    pub text: String,
    pub attachments: Vec<OutgoingAttachment>,
}

impl OutgoingAttachment {
    pub(crate) fn validate(&self) -> Result<()> {
        self.mime_type().map(|_| ())
    }

    fn mime_type(&self) -> Result<ContentType> {
        ensure!(
            !self.name.trim().is_empty()
                && !self.name.contains(['/', '\\'])
                && !self.name.chars().any(char::is_control),
            "invalid attachment filename"
        );
        ensure!(
            self.content_type.is_ascii() && !self.content_type.chars().any(char::is_control),
            "invalid attachment content type"
        );
        self.content_type
            .parse()
            .context("invalid attachment content type")
    }
}

pub fn new_message(address: &str) -> String {
    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    let address = crate::config::sender_address(address).ok();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pid = std::process::id();
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let domain = address.as_ref().map_or("localhost", message_id_domain);
    let from = address.as_ref().map_or("", AsRef::as_ref);
    format!(
        "From: {from}\nTo: \nSubject: \nMessage-ID: <carta.{now:x}.{pid:x}.{sequence:x}@{domain}>\n\n"
    )
}

pub fn prepare_with_attachments(
    text: &str,
    sender: &Mailbox,
    attachments: &[OutgoingAttachment],
) -> Result<Vec<u8>> {
    let account = &sender.email;
    let text = text.replace("\r\n", "\n");
    let (raw_headers, body) = text
        .split_once("\n\n")
        .context("add a blank line between the message headers and body")?;
    let fields = parse_headers(raw_headers)?;
    if !attachments.is_empty() {
        check_editable_attachment_headers(&fields)?;
    }
    let mut headers = Headers::new();
    let mut recipients = false;
    let mut explicit_mime = false;
    let mut transfer_encoding = None;
    let mut mutt_reply = None;

    for (name, value) in fields {
        let kind = name.to_ascii_lowercase();
        if let Some(private) = mutt_draft_header(&kind) {
            ensure!(
                !matches!(private, "pgp" | "smime") || value.is_empty(),
                "this draft requests NeoMutt signing or encryption"
            );
            if private == "references" && valid_message_id(&value) {
                mutt_reply = Some(value);
            }
            continue;
        }
        match kind.as_str() {
            "from" => {
                if value.is_empty() {
                    continue;
                }
                let mut from = if value == sender.to_string() {
                    sender.clone()
                } else {
                    value.parse::<Mailbox>().context("invalid From header")?
                };
                ensure!(
                    from.email.user() == account.user()
                        && from.email.domain().eq_ignore_ascii_case(account.domain()),
                    "From address does not match the selected account"
                );
                from.email = account.clone();
                headers.set(FromHeader::from(
                    std::iter::once(from).collect::<Mailboxes>(),
                ));
            }
            "to" | "cc" | "bcc" | "reply-to" => {
                if value.is_empty() {
                    continue;
                }
                let mailboxes = value
                    .parse::<Mailboxes>()
                    .with_context(|| format!("invalid {name} header"))?;
                ensure!(mailboxes.iter().next().is_some(), "empty {name} header");
                match kind.as_str() {
                    "to" => headers.set(To::from(mailboxes)),
                    "cc" => headers.set(Cc::from(mailboxes)),
                    "bcc" => headers.set(Bcc::from(mailboxes)),
                    _ => headers.set(ReplyTo::from(mailboxes)),
                }
                recipients |= kind != "reply-to";
            }
            "date" => {
                DateTime::parse_from_rfc2822(&value).context("invalid Date header")?;
                set_text_header(&mut headers, name, value)?;
            }
            "message-id" => {
                ensure!(valid_message_id(&value), "invalid Message-ID header");
                set_text_header(&mut headers, name, value)?;
            }
            "mime-version" => {
                ensure!(value == "1.0", "invalid MIME-Version header");
                headers.set(MimeVersion::default());
            }
            "content-type" => {
                let content_type = value
                    .parse::<ContentType>()
                    .context("invalid Content-Type header")?;
                headers.set(content_type);
                explicit_mime = true;
            }
            "content-transfer-encoding" => {
                let encoding = value
                    .to_ascii_lowercase()
                    .parse::<ContentTransferEncoding>()
                    .map_err(|_| anyhow::anyhow!("invalid Content-Transfer-Encoding header"))?;
                headers.set(encoding);
                transfer_encoding = Some(encoding);
                explicit_mime = true;
            }
            "sender" | "return-path" => bail!("{name} is managed by the mail transport"),
            name if name.starts_with("resent-") => {
                bail!("Resent headers are unsupported in drafts")
            }
            _ if is_attachment_draft_header(name) => {}
            _ => set_text_header(&mut headers, name, value)?,
        }
    }
    ensure!(recipients, "add at least one recipient to To, Cc, or Bcc");
    if let Some(parent) = mutt_reply
        && headers.get_raw("In-Reply-To").is_none()
        && headers.get_raw("References").is_none()
    {
        set_text_header(&mut headers, "In-Reply-To", parent.clone())?;
        set_text_header(&mut headers, "References", parent)?;
    }

    if headers.get_raw("From").is_none() {
        headers.set(FromHeader::from(
            std::iter::once(sender.clone()).collect::<Mailboxes>(),
        ));
    }
    if headers.get_raw("Date").is_none() {
        set_text_header(&mut headers, "Date", Utc::now().to_rfc2822())?;
    }
    if headers.get_raw("Message-ID").is_none() {
        let mut hash = DefaultHasher::new();
        text.hash(&mut hash);
        account.hash(&mut hash);
        set_text_header(
            &mut headers,
            "Message-ID",
            format!(
                "<carta.import.{:016x}@{}>",
                hash.finish(),
                message_id_domain(account)
            ),
        )?;
    }
    if headers.get_raw("MIME-Version").is_none() {
        headers.set(MimeVersion::default());
    }
    ensure!(
        !body.contains(['\r', '\0']),
        "invalid control character in message body"
    );
    if !attachments.is_empty() {
        return attachment_message(headers.to_string(), body, attachments);
    }
    if headers.get_raw("Content-Type").is_none() {
        headers.set(ContentType::TEXT_PLAIN);
    }
    let body = if explicit_mime {
        preserve_mime_body(
            body,
            transfer_encoding.unwrap_or(ContentTransferEncoding::SevenBit),
        )?
    } else {
        let encoded = Body::new(body.to_owned());
        headers.set(encoded.encoding());
        encoded.into_vec()
    };
    let formatted = headers.to_string();
    ensure!(
        formatted.split("\r\n").all(|line| line.len() <= 998),
        "message header line exceeds 998 bytes"
    );
    let mut message = formatted.into_bytes();
    message.extend_from_slice(b"\r\n");
    message.extend_from_slice(&body);
    if !message.ends_with(b"\r\n") {
        message.extend_from_slice(b"\r\n");
    }
    Ok(message)
}

pub fn attachment_draft(text: &str, attachments: &[OutgoingAttachment]) -> Result<Vec<u8>> {
    ensure!(
        !attachments.is_empty(),
        "an attachment draft must contain at least one attachment"
    );
    let text = text.replace("\r\n", "\n");
    let (raw_headers, body) = text
        .split_once("\n\n")
        .context("add a blank line between the message headers and body")?;
    let fields = parse_headers(raw_headers)?;
    check_editable_attachment_headers(&fields)?;
    ensure!(
        !body.contains(['\r', '\0']),
        "invalid control character in message body"
    );
    let mut headers = String::new();
    for (name, value) in fields {
        if !is_attachment_draft_header(name) {
            write!(headers, "{name}: {value}\r\n")?;
        }
    }
    write!(
        headers,
        "{ATTACHMENT_DRAFT_HEADER}: 1\r\n{ATTACHMENT_COUNT_HEADER}: {}\r\nMIME-Version: 1.0\r\n",
        attachments.len()
    )?;
    attachment_message(headers, body, attachments)
}

pub fn import_stored(raw: Vec<u8>) -> Result<ImportedDraft> {
    let message = mailparse::parse_mail(&raw).context("parse stored draft MIME")?;
    ensure!(
        !message.headers.iter().any(|header| {
            matches!(
                mutt_draft_header(&header.get_key_ref().to_ascii_lowercase()),
                Some("pgp" | "smime")
            ) && !header.get_value().trim().is_empty()
        }),
        "this draft requests NeoMutt signing or encryption"
    );
    let expected = attachment_draft_count(&message)?;
    let editable = editable_mime(&message);
    if let Some(expected) = expected {
        let (_, attachments) = editable
            .as_ref()
            .context("invalid Carta attachment draft MIME")?;
        ensure!(
            attachments.len() == expected,
            "saved draft declares {expected} attachments but contains {}",
            attachments.len()
        );
    }
    let Some((body, attachments)) = editable else {
        return Ok(ImportedDraft {
            text: String::from_utf8(raw)
                .context("stored draft cannot be opened as UTF-8 MIME source")?,
            attachments: Vec::new(),
        });
    };
    let header_text =
        std::str::from_utf8(message.get_headers().get_raw_bytes())?.replace("\r\n", "\n");
    let fields = parse_headers(header_text.trim_end_matches('\n'))?;
    let mut text = String::new();
    for (name, value) in fields {
        if !is_mime_header(name) && !is_attachment_draft_header(name) {
            writeln!(text, "{name}: {value}")?;
        }
    }
    text.push('\n');
    let body_bytes = body
        .get_body_raw()
        .context("decode stored draft body transfer encoding")?;
    let charset = charset::Charset::for_label_no_replacement(body.ctype.charset.as_bytes())
        .with_context(|| format!("unsupported draft body charset {}", body.ctype.charset))?;
    let (content, _, damaged) = charset.decode(&body_bytes);
    ensure!(
        !damaged && !content.contains('\0'),
        "invalid byte sequence in stored draft body"
    );
    if body
        .ctype
        .params
        .get("format")
        .is_some_and(|format| format.eq_ignore_ascii_case("flowed"))
    {
        let delsp = body
            .ctype
            .params
            .get("delsp")
            .is_some_and(|value| value.eq_ignore_ascii_case("yes"));
        text.push_str(&crate::flowed::unflow(&content, delsp));
    } else {
        text.push_str(&content.replace("\r\n", "\n"));
    }
    Ok(ImportedDraft { text, attachments })
}

fn attachment_draft_count(message: &ParsedMail<'_>) -> Result<Option<usize>> {
    let versions = message.headers.get_all_values(ATTACHMENT_DRAFT_HEADER);
    if versions.is_empty() {
        return Ok(None);
    }
    ensure!(
        versions == ["1"],
        "unsupported Carta attachment draft version"
    );
    let counts = message.headers.get_all_values(ATTACHMENT_COUNT_HEADER);
    let [count] = counts.as_slice() else {
        bail!("Carta attachment draft is missing a valid attachment count");
    };
    count
        .parse::<usize>()
        .ok()
        .filter(|&count| count > 0)
        .map(Some)
        .context("Carta attachment draft is missing a valid attachment count")
}

fn editable_mime<'a, 'bytes>(
    message: &'a ParsedMail<'bytes>,
) -> Option<(&'a ParsedMail<'bytes>, Vec<OutgoingAttachment>)> {
    if !ordinary_mime_part(message) {
        return None;
    }
    let (body, parts) = match message.ctype.mimetype.as_str() {
        "text/plain"
            if message
                .headers
                .iter()
                .any(|header| is_mime_header(&header.get_key_ref())) =>
        {
            (message, &[][..])
        }
        "multipart/mixed" if message.subparts.len() >= 2 && complete_multipart(message) => {
            message.subparts.split_first()?
        }
        _ => return None,
    };
    if body.ctype.mimetype != "text/plain"
        || !body.subparts.is_empty()
        || body.get_content_disposition().disposition != DispositionType::Inline
        || body.ctype.params.contains_key("name")
        || !ordinary_mime_part(body)
    {
        return None;
    }
    let attachments = parts.iter().map(decode_attachment).collect::<Option<_>>()?;
    Some((body, attachments))
}

fn complete_multipart(message: &ParsedMail<'_>) -> bool {
    let Some(boundary) = message.ctype.params.get("boundary") else {
        return false;
    };
    let boundary = format!("--{boundary}");
    let close = format!("{boundary}--");
    let lines = message
        .raw_bytes
        .split(|&byte| byte == b'\n')
        .map(|line| line.trim_ascii_end());
    let delimiters = lines.filter(|&line| line == boundary.as_bytes() || line == close.as_bytes());
    let mut outgoing = 0;
    for delimiter in delimiters {
        if delimiter == close.as_bytes() {
            return outgoing == message.subparts.len();
        }
        outgoing += 1;
    }
    false
}

fn ordinary_mime_part(part: &ParsedMail<'_>) -> bool {
    !part.headers.iter().any(|header| {
        let name = header.get_key_ref().to_ascii_lowercase();
        name.starts_with("content-")
            && !matches!(
                name.as_str(),
                "content-type" | "content-disposition" | "content-transfer-encoding"
            )
    }) && [
        "Content-Type",
        "Content-Disposition",
        "Content-Transfer-Encoding",
    ]
    .into_iter()
    .all(|name| part.headers.get_all_values(name).len() <= 1)
        && part
            .headers
            .get_first_value("Content-Transfer-Encoding")
            .is_none_or(|value| {
                matches!(
                    value.to_ascii_lowercase().as_str(),
                    "7bit" | "8bit" | "binary" | "base64" | "quoted-printable"
                )
            })
}

fn decode_attachment(part: &ParsedMail<'_>) -> Option<OutgoingAttachment> {
    if !part.subparts.is_empty()
        || part.ctype.mimetype.starts_with("multipart/")
        || part.ctype.mimetype.starts_with("message/")
        || !ordinary_mime_part(part)
    {
        return None;
    }
    let disposition = part.get_content_disposition();
    if disposition.disposition != DispositionType::Attachment {
        return None;
    }
    let name = disposition
        .params
        .get("filename")
        .or_else(|| part.ctype.params.get("name"))?;
    let mut content_type = part.ctype.mimetype.clone();
    for (key, value) in part
        .ctype
        .params
        .iter()
        .filter(|(key, _)| key.as_str() != "name")
    {
        if value.contains(['"', '\\']) {
            return None;
        }
        write!(content_type, "; {key}=\"{value}\"").ok()?;
    }
    let attachment = OutgoingAttachment {
        name: name.clone(),
        content_type,
        bytes: part.get_body_raw().ok()?,
    };
    attachment.validate().ok()?;
    Some(attachment)
}

fn mutt_draft_header(name: &str) -> Option<&str> {
    if name == "pgp" {
        return Some(name);
    }
    name.strip_prefix("mutt-")
        .or_else(|| name.strip_prefix("x-mutt-"))
}

fn is_attachment_draft_header(name: &str) -> bool {
    name.eq_ignore_ascii_case(ATTACHMENT_DRAFT_HEADER)
        || name.eq_ignore_ascii_case(ATTACHMENT_COUNT_HEADER)
}

fn check_editable_attachment_headers(fields: &[(&str, String)]) -> Result<()> {
    ensure!(
        !fields.iter().any(|(name, _)| is_mime_header(name)),
        "adding files to an existing MIME message requires an editable text draft"
    );
    Ok(())
}

fn is_mime_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("MIME-Version")
        || name
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("Content-"))
}

fn attachment_message(
    headers: String,
    body: &str,
    attachments: &[OutgoingAttachment],
) -> Result<Vec<u8>> {
    ensure!(
        headers.split("\r\n").all(|line| line.len() <= 998),
        "message header line exceeds 998 bytes"
    );
    let mut multipart = MultiPart::mixed().singlepart(SinglePart::plain(body.to_owned()));
    for attachment in attachments {
        let part = Attachment::new(attachment.name.clone())
            .body(attachment.bytes.clone(), attachment.mime_type()?);
        multipart = multipart.singlepart(part);
    }
    let mut message = headers.into_bytes();
    message.extend_from_slice(&multipart.formatted());
    Ok(message)
}

fn message_id_domain(address: &Address) -> &str {
    let domain = address.domain();
    if domain
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
    {
        domain
    } else {
        "localhost"
    }
}

fn valid_message_id(value: &str) -> bool {
    value
        .strip_prefix('<')
        .and_then(|value| value.strip_suffix('>'))
        .and_then(|value| value.split_once('@'))
        .is_some_and(|(left, right)| {
            left.split('.').all(|atom| {
                !atom.is_empty()
                    && atom.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || b"!#$%&'*+-/=?^_`{|}~".contains(&byte)
                    })
            }) && right.split('.').all(|atom| {
                !atom.is_empty()
                    && atom
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        })
}

fn parse_headers(headers: &str) -> Result<Vec<(&str, String)>> {
    let mut fields: Vec<(&str, String)> = Vec::new();
    let mut seen = HashSet::new();
    for line in headers.split_terminator('\n') {
        ensure!(
            !line
                .chars()
                .any(|character| character.is_control() && character != '\t'),
            "invalid control character in message header"
        );
        if line.starts_with([' ', '\t']) {
            let (_, value) = fields
                .last_mut()
                .context("header continuation has no preceding field")?;
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        let (name, value) = line
            .split_once(':')
            .context("invalid message header line")?;
        ensure!(
            !name.is_empty() && name.bytes().all(|byte| (33..=126).contains(&byte)),
            "invalid message header name"
        );
        ensure!(
            seen.insert(name.to_ascii_lowercase()),
            "duplicate {name} header"
        );
        fields.push((name, value.trim().to_owned()));
    }
    Ok(fields)
}

fn set_text_header(headers: &mut Headers, name: impl Into<String>, value: String) -> Result<()> {
    let name = HeaderName::new_from_ascii(name.into()).context("invalid message header name")?;
    headers.insert_raw(HeaderValue::new(name, value));
    Ok(())
}

fn preserve_mime_body(body: &str, encoding: ContentTransferEncoding) -> Result<Vec<u8>> {
    if !matches!(
        encoding,
        ContentTransferEncoding::EightBit | ContentTransferEncoding::Binary
    ) {
        ensure!(
            body.is_ascii(),
            "message body does not match its transfer encoding"
        );
    }
    ensure!(
        body.split('\n').all(|line| line.len() <= 998),
        "MIME body line exceeds 998 bytes"
    );
    Ok(body.replace('\n', "\r\n").into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: &str = "alex@example.com";

    fn sender() -> Mailbox {
        ADDRESS.parse().unwrap()
    }

    fn prepare(text: &str) -> Result<Vec<u8>> {
        prepare_with_attachments(text, &sender(), &[])
    }

    fn attachment() -> OutgoingAttachment {
        OutgoingAttachment {
            name: "receipt.pdf".into(),
            content_type: "application/pdf".into(),
            bytes: vec![0, 1, 2, 255],
        }
    }

    #[test]
    fn restores_an_incomplete_attachment_draft_and_omits_the_marker_when_sending() -> Result<()> {
        let text = format!(
            "From: {ADDRESS}\nTo: \nSubject: Suivi — café\nMessage-ID: <draft@example.com>\n\nMerci pour le café.\n"
        );
        let saved = String::from_utf8(attachment_draft(&text, &[attachment()])?)?;
        assert!(saved.contains("X-Carta-Attachment-Draft: 1\r\n"));
        assert!(saved.contains("Content-Type: multipart/mixed;"));
        assert!(saved.contains("filename=\"receipt.pdf\""));
        assert!(saved.contains("AAEC/w==\r\n"));
        let imported = import_stored(saved.into_bytes())?;
        let editable = imported.text;
        assert_eq!(imported.attachments.len(), 1);
        assert_eq!(editable, text);
        assert!(prepare_with_attachments(&editable, &sender(), &imported.attachments).is_err());

        let completed = editable.replace("To: \n", "To: taylor@example.org\n");
        let sent = String::from_utf8(prepare_with_attachments(
            &completed,
            &sender(),
            &imported.attachments,
        )?)?;
        assert!(!sent.contains(ATTACHMENT_DRAFT_HEADER));
        assert!(!sent.contains(ATTACHMENT_COUNT_HEADER));
        assert!(sent.contains("Content-Type: multipart/mixed;"));
        assert!(sent.contains("Message-ID: <draft@example.com>\r\n"));
        assert!(sent.contains("Merci pour le caf=C3=A9.\r\n"));
        assert!(sent.contains("AAEC/w==\r\n"));
        Ok(())
    }

    #[test]
    fn marked_attachment_drafts_require_a_positive_unique_count() -> Result<()> {
        let saved = String::from_utf8(attachment_draft(
            "To: \nSubject: Report\n\nAttached.\n",
            &[attachment(), attachment()],
        )?)?;
        assert_eq!(
            import_stored(saved.as_bytes().to_vec())?.attachments.len(),
            2
        );
        let count = "X-Carta-Attachment-Count: 2\r\n";
        for invalid in [
            "",
            "X-Carta-Attachment-Count: 0\r\n",
            "X-Carta-Attachment-Count: bogus\r\n",
            "X-Carta-Attachment-Count: 1\r\nX-Carta-Attachment-Count: 2\r\n",
        ] {
            assert!(import_stored(saved.replace(count, invalid).into_bytes()).is_err());
        }
        Ok(())
    }

    #[test]
    fn rejects_damaged_text_and_drafts_that_request_neomutt_crypto() {
        let damaged =
            b"To: recipient@example.org\nContent-Type: text/plain; charset=utf-8\n\ninvalid \xff";
        assert!(import_stored(damaged.to_vec()).is_err());
        let encryption = "To: recipient@example.org\nMutt-PGP: E\n\nPrivate draft";
        assert!(import_stored(encryption.as_bytes().to_vec()).is_err());
        assert!(prepare(encryption).is_err());
    }

    #[test]
    fn adds_missing_thread_headers_without_sending_neomutt_state() -> Result<()> {
        let raw = "To: recipient@example.org\nX-Mutt-References: <parent@example.org>\nMutt-Fcc: +Sent\n\nFollow-up.";
        let wire = String::from_utf8(prepare(raw)?)?;
        assert!(wire.contains("In-Reply-To: <parent@example.org>"));
        assert!(wire.contains("References: <parent@example.org>"));
        assert!(!wire.contains("Mutt-"));
        Ok(())
    }

    #[test]
    fn editable_draft_has_stable_id_and_encodes_unicode() -> Result<()> {
        let draft = new_message(ADDRESS)
            .replace("To: ", "To: \"Dawson, Taylor\" <taylor@example.org>")
            .replace("Subject: ", "Subject: Suivi — café");
        let draft = format!("{draft}Merci pour le café!\n");
        let message = String::from_utf8(prepare(&draft)?)?;
        let id = draft
            .lines()
            .find(|line| line.starts_with("Message-ID:"))
            .unwrap();
        assert!(message.lines().any(|line| line == id));
        assert!(message.lines().any(|line| line.starts_with("Date: ")));
        assert!(
            message.lines().any(|line| line.starts_with("Subject:")
                && line.to_ascii_lowercase().contains("=?utf-8?")),
            "{message}"
        );
        assert!(message.contains("Content-Type: text/plain; charset=utf-8"));
        assert!(message.contains("Content-Transfer-Encoding: quoted-printable"));
        assert!(message.contains("Merci pour le caf=C3=A9!\r\n"));
        assert!(!message.replace("\r\n", "").contains(['\r', '\n']));
        Ok(())
    }

    #[test]
    fn accepts_friendly_from_and_bcc_only() -> Result<()> {
        let mut sender = sender();
        sender.name = Some("Default Sender".into());
        let message = prepare_with_attachments(
            "From: Alex Smith <alex@EXAMPLE.COM>\nTo: \nBcc: taylor@example.org\n\nNote.",
            &sender,
            &[],
        )?;
        let message = String::from_utf8(message)?;
        assert!(
            message.contains("From: Alex Smith <alex@example.com>\r\n")
                || message.contains("From: \"Alex Smith\" <alex@example.com>\r\n")
        );
        assert!(message.contains("Bcc: taylor@example.org\r\n"));
        assert!(!message.contains("\r\nTo:"));
        Ok(())
    }

    #[test]
    fn named_sender_round_trips_and_is_the_default_for_a_missing_from() -> Result<()> {
        let mut sender = sender();
        sender.name = Some(r#"Élise, "Ops" \  Desk"#.into());
        let without_from = "To: taylor@example.org\nSubject: Follow-up\n\nNote.\n";
        let draft = format!("From: {sender}\n{without_from}");
        for text in [&draft, without_from] {
            let encoded = prepare_with_attachments(text, &sender, &[])?;
            let message = mailparse::parse_mail(&encoded)?;
            let from = message
                .headers
                .get_first_header("From")
                .context("missing From")?;
            let actual = mailparse::addrparse_header(from)?
                .extract_single_info()
                .unwrap();
            assert_eq!(actual.display_name, sender.name);
            assert_eq!(actual.addr, ADDRESS);
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_identity_and_recipient_headers() {
        for headers in [
            "From: other@example.com\nTo: taylor@example.org",
            "From: alex@example.com\nFrom: other@example.com\nTo: taylor@example.org",
            "From: alex@example.com\rBcc: bad@example.org\nTo: taylor@example.org",
            "To: taylor@example.org malformed",
            "To: taylor@example.org,",
            "Cc: ",
        ] {
            assert!(prepare(&format!("{headers}\n\nNote")).is_err(), "{headers}");
        }
    }

    #[test]
    fn preserves_mime_body_and_existing_message_headers() -> Result<()> {
        let body = "--section\r\nContent-Type: text/plain\r\n\r\nOriginal body.\r\n--section--\r\n";
        let draft = format!(
            "To: taylor@example.org\r\nDate: Wed, 14 May 2025 11:00:00 -0400\r\nMessage-ID: <original@example.com>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=section\r\n\r\n{body}"
        );
        let imported = import_stored(draft.as_bytes().to_vec())?;
        assert_eq!(imported.text, draft);
        assert!(imported.attachments.is_empty());
        let message = String::from_utf8(prepare(&draft)?)?;
        let (headers, actual_body) = message.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("Message-ID: <original@example.com>"));
        assert!(headers.contains("Date: Wed, 14 May 2025 11:00:00 -0400"));
        assert!(headers.contains("Content-Type: multipart/mixed; boundary=section"));
        assert_eq!(actual_body, body);
        Ok(())
    }
}
