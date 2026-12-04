use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use lettre::Address;
use lettre::message::header::{
    Bcc, Cc, ContentTransferEncoding, ContentType, From as FromHeader, HeaderName, HeaderValue,
    Headers, MimeVersion, ReplyTo, To,
};
use lettre::message::{Attachment, Body, Mailbox, Mailboxes, MultiPart, SinglePart};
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

    let address = account_address(address).ok();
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

pub fn prepare(text: &str, address: &str) -> Result<Vec<u8>> {
    prepare_with_attachments(text, address, &[])
}

pub fn prepare_with_attachments(
    text: &str,
    address: &str,
    attachments: &[OutgoingAttachment],
) -> Result<Vec<u8>> {
    let account = account_address(address)?;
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

    for (name, value) in fields {
        let kind = name.to_ascii_lowercase();
        match kind.as_str() {
            "from" => {
                if value.is_empty() {
                    continue;
                }
                let mut from = value.parse::<Mailbox>().context("invalid From header")?;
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

    if headers.get_raw("From").is_none() {
        headers.set(FromHeader::from(
            std::iter::once(Mailbox::new(None, account.clone())).collect::<Mailboxes>(),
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
                message_id_domain(&account)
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

pub fn editable_attachment_draft(raw: &str, decoded_body: &str) -> Result<Option<(String, usize)>> {
    let raw = raw.replace("\r\n", "\n");
    let parts = raw.split_once("\n\n");
    let candidate_headers = parts.map_or(raw.as_str(), |(headers, _)| headers);
    if !candidate_headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .any(|(name, _)| name.eq_ignore_ascii_case(ATTACHMENT_DRAFT_HEADER))
    {
        return Ok(None);
    }
    let (raw_headers, _) = parts.context("Carta attachment draft is missing its MIME body")?;
    let fields = parse_headers(raw_headers)?;
    ensure!(
        fields.iter().any(
            |(name, value)| name.eq_ignore_ascii_case(ATTACHMENT_DRAFT_HEADER) && value == "1"
        ),
        "unsupported Carta attachment draft version"
    );
    let count = fields
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(ATTACHMENT_COUNT_HEADER))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .filter(|&count| count > 0)
        .context("Carta attachment draft is missing a valid attachment count")?;
    ensure!(
        fields
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("Content-Type")
                && value
                    .split(';')
                    .next()
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("multipart/mixed"))),
        "Carta attachment draft is missing its multipart content type"
    );
    let mut text = String::new();
    for (name, value) in fields {
        if !is_mime_header(name) && !is_attachment_draft_header(name) {
            writeln!(text, "{name}: {value}")?;
        }
    }
    text.push('\n');
    text.push_str(decoded_body);
    Ok(Some((text, count)))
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

fn account_address(address: &str) -> Result<Address> {
    let address = address.trim_matches([' ', '\t']);
    ensure!(
        !address.chars().any(char::is_control),
        "invalid account email address"
    );
    address.parse().context("invalid account email address")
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
        let (editable, count) =
            editable_attachment_draft(&saved, "Merci pour le café.\n")?.unwrap();
        assert_eq!(count, 1);
        assert_eq!(editable, text);
        assert!(prepare_with_attachments(&editable, ADDRESS, &[attachment()]).is_err());

        let completed = editable.replace("To: \n", "To: taylor@example.org\n");
        let sent = String::from_utf8(prepare_with_attachments(
            &completed,
            ADDRESS,
            &[attachment()],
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
            editable_attachment_draft(&saved, "Attached.")?.unwrap().1,
            2
        );
        let count = "X-Carta-Attachment-Count: 2\r\n";
        for invalid in [
            "",
            "X-Carta-Attachment-Count: 0\r\n",
            "X-Carta-Attachment-Count: bogus\r\n",
            "X-Carta-Attachment-Count: 1\r\nX-Carta-Attachment-Count: 2\r\n",
        ] {
            assert!(editable_attachment_draft(&saved.replace(count, invalid), "").is_err());
        }
        Ok(())
    }

    #[test]
    fn editable_draft_has_stable_id_and_encodes_unicode() -> Result<()> {
        let draft = new_message(ADDRESS)
            .replace("To: ", "To: \"Dawson, Taylor\" <taylor@example.org>")
            .replace("Subject: ", "Subject: Suivi — café");
        let draft = format!("{draft}Merci pour le café!\n");
        let message = String::from_utf8(prepare(&draft, ADDRESS)?)?;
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
        let message = prepare(
            "From: Alex Smith <alex@EXAMPLE.COM>\nTo: \nBcc: taylor@example.org\n\nNote.",
            ADDRESS,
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
    fn rejects_invalid_identity_and_recipient_headers() {
        for headers in [
            "From: other@example.com\nTo: taylor@example.org",
            "From: alex@example.com\nFrom: other@example.com\nTo: taylor@example.org",
            "From: alex@example.com\rBcc: bad@example.org\nTo: taylor@example.org",
            "To: taylor@example.org malformed",
            "To: taylor@example.org,",
            "Cc: ",
        ] {
            assert!(
                prepare(&format!("{headers}\n\nNote"), ADDRESS).is_err(),
                "{headers}"
            );
        }
    }

    #[test]
    fn preserves_mime_body_and_existing_message_headers() -> Result<()> {
        let body = "--section\r\nContent-Type: text/plain\r\n\r\nOriginal body.\r\n--section--\r\n";
        let draft = format!(
            "To: taylor@example.org\r\nDate: Wed, 14 May 2025 11:00:00 -0400\r\nMessage-ID: <original@example.com>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=section\r\n\r\n{body}"
        );
        assert!(editable_attachment_draft(&draft, "Original body.")?.is_none());
        let message = String::from_utf8(prepare(&draft, ADDRESS)?)?;
        let (headers, actual_body) = message.split_once("\r\n\r\n").unwrap();
        assert!(headers.contains("Message-ID: <original@example.com>"));
        assert!(headers.contains("Date: Wed, 14 May 2025 11:00:00 -0400"));
        assert!(headers.contains("Content-Type: multipart/mixed; boundary=section"));
        assert_eq!(actual_body, body);
        Ok(())
    }
}
