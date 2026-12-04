use std::fmt::Write;

use anyhow::{Context, Result, ensure};
use chrono::{NaiveDate, NaiveDateTime};
use ical::{IcalParser, property::Property};

use crate::terminal::{clean_body, one_line};

pub fn preview(bytes: &[u8]) -> Result<String> {
    let mut rendered = String::new();
    let mut unfolded = unfold(bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes));
    normalize_components(&mut unfolded)?;
    let text = std::str::from_utf8(&unfolded).context("Calendar invitation is not UTF-8")?;
    let calendars = IcalParser::new(text.as_bytes());
    for calendar in calendars {
        let calendar = calendar.map_err(|_| anyhow::anyhow!("Invalid iCalendar data"))?;
        let cancelled = value(&calendar.properties, "METHOD")
            .is_some_and(|method| method.eq_ignore_ascii_case("CANCEL"));
        for event in calendar.events {
            if !rendered.is_empty() {
                rendered.push('\n');
            }
            render_event(&mut rendered, &event.properties, cancelled)?;
        }
    }
    ensure!(
        !rendered.is_empty(),
        "Calendar invitation contains no events"
    );
    Ok(clean_body(&rendered).unwrap_or(rendered))
}

fn unfold(bytes: &[u8]) -> Vec<u8> {
    // A fold can bisect a UTF-8 code point.
    let mut unfolded = Vec::with_capacity(bytes.len());
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        if matches!(line.first(), Some(b' ' | b'\t')) && unfolded.last() == Some(&b'\n') {
            unfolded.pop();
            if unfolded.last() == Some(&b'\r') {
                unfolded.pop();
            }
            unfolded.extend_from_slice(&line[1..]);
        } else {
            unfolded.extend_from_slice(line);
        }
    }
    unfolded
}

fn normalize_components(text: &mut [u8]) -> Result<()> {
    let mut components: Vec<&[u8]> = Vec::new();
    for line in text.split_inclusive_mut(|&byte| byte == b'\n') {
        let Some(separator) = line.iter().position(|&byte| byte == b':') else {
            continue;
        };
        let (name, value) = line.split_at_mut(separator);
        let begins = name.eq_ignore_ascii_case(b"BEGIN");
        if !begins && !name.eq_ignore_ascii_case(b"END") {
            continue;
        }
        name.make_ascii_uppercase();
        let len = value.trim_ascii_end().len();
        let component = &mut value[1..len];
        component.make_ascii_uppercase();
        if begins {
            components.push(component);
        } else {
            ensure!(
                components.pop() == Some(component),
                "Mismatched iCalendar component boundaries"
            );
        }
    }
    ensure!(components.is_empty(), "Unclosed iCalendar component");
    Ok(())
}

fn render_event(output: &mut String, properties: &[Property], cancelled: bool) -> Result<()> {
    let summary = value(properties, "SUMMARY")
        .map(unescape_text)
        .unwrap_or_else(|| "Calendar event".into());
    writeln!(output, "{}", one_line(&summary))?;
    let status = value(properties, "STATUS");
    if cancelled || status.is_some_and(|status| status.eq_ignore_ascii_case("CANCELLED")) {
        writeln!(output, "Status: Cancelled")?;
    }
    if let Some(start) = property(properties, "DTSTART").and_then(|date| format_date(date, false)) {
        writeln!(output, "Starts: {start}")?;
    }
    if let Some(end) = property(properties, "DTEND").and_then(|date| format_date(date, true)) {
        writeln!(output, "Ends: {end}")?;
    }
    if let Some(location) = value(properties, "LOCATION") {
        writeln!(output, "Location: {}", one_line(&unescape_text(location)))?;
    }
    if let Some(organizer) = property(properties, "ORGANIZER")
        && let Some(address) = organizer.value.as_deref().filter(|value| !value.is_empty())
    {
        let address = address
            .split_once(':')
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("mailto"))
            .map_or(address, |(_, address)| address);
        if let Some(name) = parameter(organizer, "CN").filter(|name| !name.is_empty()) {
            writeln!(
                output,
                "Organizer: {} <{}>",
                one_line(name),
                one_line(address)
            )?;
        } else {
            writeln!(output, "Organizer: {}", one_line(address))?;
        }
    }
    if let Some(uid) = value(properties, "UID") {
        writeln!(output, "UID: {}", one_line(&unescape_text(uid)))?;
    }
    if let Some(description) = value(properties, "DESCRIPTION") {
        writeln!(output, "Description:\n{}", unescape_text(description))?;
    }
    Ok(())
}

fn property<'a>(properties: &'a [Property], name: &str) -> Option<&'a Property> {
    properties
        .iter()
        .find(|property| property.name.eq_ignore_ascii_case(name))
}

fn value<'a>(properties: &'a [Property], name: &str) -> Option<&'a str> {
    property(properties, name)?
        .value
        .as_deref()
        .filter(|value| !value.is_empty())
}

fn parameter<'a>(property: &'a Property, name: &str) -> Option<&'a str> {
    property
        .params
        .as_ref()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?
        .1
        .first()
        .map(String::as_str)
}

fn format_date(property: &Property, end: bool) -> Option<String> {
    let value = property.value.as_deref()?;
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y%m%d") {
        let kind = if end { "all-day, exclusive" } else { "all-day" };
        return Some(format!("{date} ({kind})"));
    }
    let (local, zone) = if let Some(utc) = value.strip_suffix('Z') {
        (utc, "UTC")
    } else {
        (
            value,
            parameter(property, "TZID").unwrap_or("time zone unspecified"),
        )
    };
    if let Ok(date) = NaiveDateTime::parse_from_str(local, "%Y%m%dT%H%M%S") {
        return Some(format!("{date} {}", one_line(zone)));
    }
    Some("Invalid calendar date".into())
}

fn unescape_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            text.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => text.push('\n'),
            Some(ch @ ('\\' | ',' | ';')) => text.push(ch),
            Some(other) => {
                text.push('\\');
                text.push(other);
            }
            None => text.push('\\'),
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::preview;

    #[test]
    fn renders_folded_escaped_event_details_and_time_zones() {
        let input = concat!(
            "BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "BEGIN:VEVENT\r\n",
            "SUMMARY:Planning\\, review\r\n",
            "  and decisions\r\n",
            "DTSTART;TZID=America/New_York:20261204T090000\r\n",
            "DTEND:20261204T150000Z\r\n",
            "ORGANIZER;CN=\"Team Lead\":mailto:lead@example.invalid\r\n",
            "LOCATION:Room A\\; Second floor\r\n",
            "UID:planning-123\r\n",
            "DESCRIPTION:Agenda\\nFirst item\\\\second item\x1b\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n"
        );
        assert_eq!(
            preview(input.as_bytes()).unwrap(),
            concat!(
                "Planning, review and decisions\n",
                "Starts: 2026-12-04 09:00:00 America/New_York\n",
                "Ends: 2026-12-04 15:00:00 UTC\n",
                "Location: Room A; Second floor\n",
                "Organizer: Team Lead <lead@example.invalid>\n",
                "UID: planning-123\n",
                "Description:\nAgenda\nFirst item\\second item\n"
            )
        );
    }

    #[test]
    fn renders_cancelled_all_day_and_floating_events_without_requiring_metadata() {
        let input = b"BEGIN:VCALENDAR\nMETHOD:CANCEL\nBEGIN:VEVENT\nDTSTART;VALUE=DATE:20261204\nDTEND;VALUE=DATE:20261206\nEND:VEVENT\nBEGIN:VEVENT\nSUMMARY:Other\nDTSTART:20261210T090000\nEND:VEVENT\nEND:VCALENDAR\n";
        assert_eq!(
            preview(input).unwrap(),
            concat!(
                "Calendar event\n",
                "Status: Cancelled\n",
                "Starts: 2026-12-04 (all-day)\n",
                "Ends: 2026-12-06 (all-day, exclusive)\n",
                "\nOther\n",
                "Status: Cancelled\n",
                "Starts: 2026-12-10 09:00:00 time zone unspecified\n"
            )
        );
    }

    #[test]
    fn unfolds_before_decoding_and_preserves_space_at_the_fold() {
        let input = b"BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nSUMMARY:Caf\xc3\r\n \xa9 \r\n meeting\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert_eq!(preview(input).unwrap(), "Café meeting\n");
    }

    #[test]
    fn accepts_case_insensitive_component_names_and_checks_pairing() {
        let input =
            b"begin:vcalendar\nBEGIN:VEvent\nSUMMARY:Mixed case\nend:vevent\nEND:vcalendar\n";
        assert_eq!(preview(input).unwrap(), "Mixed case\n");
        let wrong_end = b"BEGIN:VCALENDAR\nBEGIN:VEVENT\nEND:VALARM\nEND:VCALENDAR\n";
        assert!(preview(wrong_end).is_err());
    }

    #[test]
    fn reports_bad_or_missing_calendar_data() {
        assert_eq!(
            preview(b"\x1b[2Jbad calendar").unwrap_err().to_string(),
            "Invalid iCalendar data"
        );
        assert!(preview(b"BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:Missing end\n").is_err());
        assert_eq!(
            preview(b"BEGIN:VCALENDAR\nEND:VCALENDAR\n")
                .unwrap_err()
                .to_string(),
            "Calendar invitation contains no events"
        );
    }
}
