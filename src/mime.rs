use std::borrow::Cow;
use std::fs;
use std::path::PathBuf;

use mail_parser::{AddressList, MessageParser, MessagePart};

use crate::error::{Error, Result};
use crate::util::expand_tilde;

#[derive(Debug, Clone)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub size: usize,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct Headers {
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: String,
    pub message_id: String,
    pub references: String,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedMessage {
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: String,
    pub message_id: String,
    pub body: String,
    pub attachments: Vec<Attachment>,
}

pub fn parse_headers(raw: &[u8]) -> Headers {
    let parser = MessageParser::new();
    let Some(message) = parser.parse_headers(raw) else {
        return Headers::default();
    };
    Headers {
        subject: message.subject().unwrap_or_default().to_string(),
        from: format_addresses(message.from()),
        to: format_addresses(message.to()),
        cc: format_addresses(message.cc()),
        date: format_date(message.date()),
        message_id: format_message_id(message.message_id()),
        references: message
            .references()
            .map(|list| {
                list.iter()
                    .map(|id| format!("<{id}>"))
                    .collect::<Vec<String>>()
                    .join(" ")
            })
            .unwrap_or_default(),
    }
}

pub fn parse_message(raw: &[u8]) -> ParsedMessage {
    let Some(message) = MessageParser::new().parse(raw) else {
        return ParsedMessage::default();
    };
    let mut plain_parts = Vec::new();
    let mut html_parts = Vec::new();
    let mut attachments = Vec::new();

    for part in message.parts() {
        if part.is_multipart() || part.is_message() {
            continue;
        }
        collect_part(
            &part,
            &mut plain_parts,
            &mut html_parts,
            &mut attachments,
        );
    }

    let body = choose_body(&plain_parts, &html_parts);
    ParsedMessage {
        subject: message.subject().unwrap_or_default().to_string(),
        from: format_addresses(message.from()),
        to: format_addresses(message.to()),
        cc: format_addresses(message.cc()),
        date: format_date(message.date()),
        message_id: format_message_id(message.message_id()),
        body,
        attachments,
    }
}

fn collect_part(
    part: &MessagePart<'_>,
    plain_parts: &mut Vec<String>,
    html_parts: &mut Vec<String>,
    attachments: &mut Vec<Attachment>,
) {
    let filename = part.attachment_name();
    let is_attachment = part
        .content_disposition()
        .is_some_and(|disposition| disposition.is_attachment());
    if is_attachment || filename.is_some() {
        let data = part.decoded().into_owned();
        let name = filename.map_or_else(
            || format!("attachment-{}", attachments.len() + 1),
            str::to_string,
        );
        let content_type = content_type_of(part);
        attachments.push(Attachment {
            filename: name,
            content_type,
            size: data.len(),
            data,
        });
        return;
    }
    let content_type = content_type_of(part);
    match content_type.as_str() {
        "text/plain" => {
            let text = part.text().map(Cow::into_owned).unwrap_or_default();
            plain_parts.push(text.trim_end().to_string());
        }
        "text/html" => {
            let text = part.text().map(Cow::into_owned).unwrap_or_default();
            html_parts.push(text);
        }
        _ => {
            let data = part.decoded().into_owned();
            if !data.is_empty() {
                attachments.push(Attachment {
                    filename: format!("inline-{}", attachments.len() + 1),
                    content_type,
                    size: data.len(),
                    data,
                });
            }
        }
    }
}

fn choose_body(plain_parts: &[String], html_parts: &[String]) -> String {
    let plain: Vec<&str> = plain_parts
        .iter()
        .map(String::as_str)
        .filter(|part| !part.trim().is_empty())
        .collect();
    if !plain.is_empty() {
        return plain.join("\n");
    }
    let html: Vec<String> = html_parts
        .iter()
        .filter(|part| !part.trim().is_empty())
        .map(|part| strip_html(part))
        .collect();
    html.join("\n")
}

fn content_type_of(part: &MessagePart<'_>) -> String {
    let Some(content_type) = part.content_type() else {
        return "text/plain".to_string();
    };
    let major = content_type.ctype().to_ascii_lowercase();
    let minor = content_type.subtype().map_or_else(
        || {
            if major == "text" {
                "plain".to_string()
            } else {
                "octet-stream".to_string()
            }
        },
        str::to_ascii_lowercase,
    );
    format!("{major}/{minor}")
}

fn format_addresses(list: Option<AddressList<'_>>) -> String {
    let Some(list) = list else {
        return String::new();
    };
    list.mailboxes()
        .map(|mailbox| match (mailbox.name(), mailbox.address()) {
            (Some(name), Some(address)) if !name.trim().is_empty() => {
                format!("{name} <{address}>")
            }
            (_, Some(address)) => address.to_string(),
            (Some(name), None) => name.to_string(),
            (None, None) => String::new(),
        })
        .collect::<Vec<String>>()
        .join(", ")
}

fn format_date(date: Option<mail_parser::DateTime>) -> String {
    date.map(|date| date.to_rfc822()).unwrap_or_default()
}

fn format_message_id(id: Option<&str>) -> String {
    id.map(|id| format!("<{id}>")).unwrap_or_default()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "display sizes are far below 2^52 bytes"
)]
pub fn format_size(size: usize) -> String {
    if size < 1024 {
        return format!("{size} B");
    }
    if size < 1024 * 1024 {
        return format!("{:.1} KiB", size as f64 / 1024.0);
    }
    format!("{:.1} MiB", size as f64 / (1024.0 * 1024.0))
}

pub fn render_message(parsed: &ParsedMessage, flags: &[String]) -> String {
    let mut lines = vec![
        format!("From: {}", parsed.from),
        format!("To: {}", parsed.to),
    ];
    if !parsed.cc.is_empty() {
        lines.push(format!("Cc: {}", parsed.cc));
    }
    lines.push(format!("Date: {}", parsed.date));
    lines.push(format!("Subject: {}", parsed.subject));
    lines.push(format!("Message-ID: {}", parsed.message_id));
    let flags_text = if flags.is_empty() {
        "(none)".to_string()
    } else {
        flags.join(" ")
    };
    lines.push(format!("Flags: {flags_text}"));
    if !parsed.attachments.is_empty() {
        lines.push("Attachments:".to_string());
        for attachment in &parsed.attachments {
            lines.push(format!(
                "  - {} ({}, {})",
                attachment.filename,
                attachment.content_type,
                format_size(attachment.size)
            ));
        }
    }
    lines.push(String::new());
    if parsed.body.is_empty() {
        lines.push("(empty body)".to_string());
    } else {
        lines.push(parsed.body.clone());
    }
    let mut output = lines.join("\n").trim_end().to_string();
    output.push('\n');
    output
}

pub fn save_attachments(
    attachments: &[Attachment],
    directory: &str,
) -> Result<Vec<PathBuf>> {
    let target = expand_tilde(directory);
    fs::create_dir_all(&target).map_err(|err| {
        Error::Io(format!("cannot create {}: {err}", target.display()))
    })?;
    let mut saved = Vec::new();
    for (index, attachment) in attachments.iter().enumerate() {
        let name = safe_basename(&attachment.filename, index + 1);
        let candidate = unique_path(&target, &name);
        fs::write(&candidate, &attachment.data).map_err(|err| {
            Error::Io(format!("cannot write {}: {err}", candidate.display()))
        })?;
        saved.push(candidate);
    }
    Ok(saved)
}

fn safe_basename(filename: &str, index: usize) -> String {
    let normalized = filename.replace('\\', "/").replace('\0', "");
    let name = normalized.rsplit('/').next().unwrap_or_default();
    if name.is_empty() || name == "." || name == ".." {
        return format!("attachment-{index}");
    }
    name.to_string()
}

fn unique_path(directory: &std::path::Path, name: &str) -> PathBuf {
    let candidate = directory.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let (stem, suffix) = split_suffix(name);
    let mut counter = 1;
    loop {
        let next = directory.join(format!("{stem}-{counter}{suffix}"));
        if !next.exists() {
            return next;
        }
        counter += 1;
    }
}

fn split_suffix(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index..]),
        _ => (name, ""),
    }
}

const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "div",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "tr",
    "ul",
];

#[derive(Default)]
struct HtmlExtractor {
    parts: String,
    skip_depth: usize,
    links: Vec<String>,
}

pub fn strip_html(html: &str) -> String {
    let mut extractor = HtmlExtractor::default();
    extractor.feed(html);
    normalize_text(&extractor.parts)
}

impl HtmlExtractor {
    fn feed(&mut self, html: &str) {
        let mut index = 0;
        while index < html.len() {
            index = self.consume_until_tag(html, index);
        }
    }

    fn consume_until_tag(&mut self, html: &str, index: usize) -> usize {
        let rest = &html[index..];
        let Some(relative) = rest.find('<') else {
            self.push_text(rest);
            return html.len();
        };
        let tag_start = index + relative;
        self.push_text(&html[index..tag_start]);
        self.consume_tag(html, tag_start)
    }

    fn consume_tag(&mut self, html: &str, tag_start: usize) -> usize {
        if html[tag_start..].starts_with("<!--") {
            return skip_comment(html, tag_start);
        }
        let Some(tag_end) = find_tag_end(html, tag_start) else {
            self.push_text(&html[tag_start..]);
            return html.len();
        };
        self.handle_tag(&html[tag_start + 1..tag_end]);
        tag_end + 1
    }

    fn push_text(&mut self, text: &str) {
        if self.skip_depth == 0 {
            self.parts.push_str(&decode_entities(text));
        }
    }

    fn handle_tag(&mut self, content: &str) {
        let trimmed = content.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('!')
            || trimmed.starts_with('?')
        {
            return;
        }
        if let Some(rest) = trimmed.strip_prefix('/') {
            self.handle_end_tag(rest);
        } else {
            self.handle_start_tag(trimmed);
        }
    }

    fn handle_start_tag(&mut self, content: &str) {
        let (name, attrs) = split_tag(content);
        let name = name.to_ascii_lowercase();
        if name == "script" || name == "style" {
            self.skip_depth += 1;
        } else if name == "br" || BLOCK_TAGS.contains(&name.as_str()) {
            self.parts.push('\n');
        } else if name == "a" {
            let link = parse_href(attrs)
                .filter(|href| is_link_scheme(href))
                .unwrap_or_default();
            self.links.push(link);
        }
    }

    fn handle_end_tag(&mut self, content: &str) {
        let name = split_tag(content).0.to_ascii_lowercase();
        if name == "script" || name == "style" {
            self.skip_depth = self.skip_depth.saturating_sub(1);
        } else if name == "a" {
            self.close_link();
        } else if BLOCK_TAGS.contains(&name.as_str()) {
            self.parts.push('\n');
        }
    }

    fn close_link(&mut self) {
        let Some(href) = self.links.pop() else {
            return;
        };
        if href.is_empty() {
            return;
        }
        self.parts.push_str(" (");
        self.parts.push_str(&href);
        self.parts.push(')');
    }
}

fn is_link_scheme(href: &str) -> bool {
    href.starts_with("http://")
        || href.starts_with("https://")
        || href.starts_with("mailto:")
}

fn skip_comment(html: &str, start: usize) -> usize {
    let rest = &html[start + 4..];
    rest.find("-->")
        .map_or(html.len(), |offset| start + 4 + offset + 3)
}

fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut index = start + 1;
    let mut quote = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if quote != 0 && byte == quote {
            quote = 0;
        } else if quote == 0 && (byte == b'"' || byte == b'\'') {
            quote = byte;
        } else if quote == 0 && byte == b'>' {
            return Some(index);
        }
        index += 1;
    }
    None
}

fn split_tag(content: &str) -> (&str, &str) {
    let trimmed = content.trim_start();
    let end = trimmed
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(trimmed.len());
    trimmed.split_at(end)
}

fn parse_href(attrs: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len()
            && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/')
        {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'='
        {
            index += 1;
        }
        let name = &attrs[name_start..index];
        let (value, next) = parse_attr_value(attrs, index);
        index = next;
        if name.eq_ignore_ascii_case("href") {
            return Some(decode_entities(&value));
        }
    }
    None
}

fn parse_attr_value(attrs: &str, mut index: usize) -> (String, usize) {
    let bytes = attrs.as_bytes();
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if index >= bytes.len() || bytes[index] != b'=' {
        return (String::new(), index);
    }
    index += 1;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if index >= bytes.len() {
        return (String::new(), index);
    }
    let quote = bytes[index];
    if quote == b'"' || quote == b'\'' {
        index += 1;
        let start = index;
        while index < bytes.len() && bytes[index] != quote {
            index += 1;
        }
        let value = attrs[start..index].to_string();
        (value, (index + 1).min(bytes.len()))
    } else {
        let start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        (attrs[start..index].to_string(), index)
    }
}

fn decode_entities(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let after = &rest[index + 1..];
        let Some(end) = after.find(';') else {
            output.push_str(&rest[index..]);
            return output;
        };
        if let Some(decoded) = decode_entity(&after[..end]) {
            output.push_str(&decoded);
            rest = &after[end + 1..];
        } else {
            output.push('&');
            rest = after;
        }
    }
    output.push_str(rest);
    output
}

fn decode_entity(name: &str) -> Option<String> {
    if let Some(number) = name.strip_prefix('#') {
        let code = if let Some(hex) = number
            .strip_prefix('x')
            .or_else(|| number.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            number.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|c| c.to_string());
    }
    let decoded = match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        _ => return None,
    };
    Some(decoded.to_string())
}

fn normalize_line(line: &str) -> String {
    let mut collapsed = String::new();
    let mut pending_space = false;
    for ch in line.chars() {
        if ch == ' ' || ch == '\t' {
            pending_space = true;
            continue;
        }
        if pending_space && !collapsed.is_empty() {
            collapsed.push(' ');
        }
        pending_space = false;
        collapsed.push(ch);
    }
    collapsed
}

fn normalize_text(text: &str) -> String {
    let lines: Vec<String> = text.split('\n').map(normalize_line).collect();
    let mut compact: Vec<String> = Vec::with_capacity(lines.len());
    let mut previous_empty = false;
    for line in lines {
        let empty = line.is_empty();
        if empty && previous_empty {
            continue;
        }
        compact.push(line);
        previous_empty = empty;
    }
    compact.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_html_drops_scripts_and_keeps_links() {
        let text = strip_html(
            "<html><body><p>Hello <b>world</b></p><script>bad()</script>\
             <a href='https://example.com'>link</a></body></html>",
        );
        assert!(text.contains("Hello world"));
        assert!(!text.contains("bad()"));
        assert!(text.contains("https://example.com"));
    }

    #[test]
    fn parse_plain_message_with_attachment() {
        let raw = concat!(
            "From: a@example.com\r\n",
            "To: b@example.com\r\n",
            "Subject: hi\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"b\"\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "\r\n",
            "plain body\r\n",
            "--b\r\n",
            "Content-Type: text/plain; name=\"file.txt\"\r\n",
            "Content-Disposition: attachment; filename=\"file.txt\"\r\n",
            "\r\n",
            "data\r\n",
            "--b--\r\n",
        );
        let parsed = parse_message(raw.as_bytes());
        assert_eq!(parsed.subject, "hi");
        assert_eq!(parsed.body, "plain body");
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(parsed.attachments[0].filename, "file.txt");
        let rendered = render_message(&parsed, &["\\Seen".to_string()]);
        assert!(rendered.contains("Subject: hi"));
        assert!(rendered.contains("file.txt"));
        assert!(rendered.contains("plain body"));
    }

    #[test]
    fn html_only_message_becomes_text() {
        let raw = concat!(
            "Subject: html\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<p>Hello <b>there</b></p>\r\n",
        );
        let parsed = parse_message(raw.as_bytes());
        assert!(parsed.body.contains("Hello there"));
    }

    #[test]
    fn save_attachments_sanitizes_and_deduplicates() {
        let dir = std::env::temp_dir()
            .join(format!("k0mail-att-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let attachments = vec![
            Attachment {
                filename: "../../evil.txt".to_string(),
                content_type: "text/plain".to_string(),
                size: 3,
                data: b"one".to_vec(),
            },
            Attachment {
                filename: "evil.txt".to_string(),
                content_type: "text/plain".to_string(),
                size: 3,
                data: b"two".to_vec(),
            },
        ];
        let saved =
            save_attachments(&attachments, dir.to_str().unwrap()).unwrap();
        assert_eq!(saved[0], dir.join("evil.txt"));
        assert_eq!(saved[1], dir.join("evil-1.txt"));
        assert_eq!(fs::read(&saved[0]).unwrap(), b"one");
        assert_eq!(fs::read(&saved[1]).unwrap(), b"two");
        let _ = fs::remove_dir_all(&dir);
    }
}
