use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use base64::Engine;
use chrono::Local;
use native_tls::TlsConnector;

use crate::config::Config;
use crate::error::{Error, Result};
use crate::mime::{self, Headers};

#[derive(Debug, Clone)]
pub struct Folder {
    pub name: String,
    pub flags: Vec<String>,
    pub delimiter: String,
}

#[derive(Debug, Clone, Default)]
pub struct MessageSummary {
    pub uid: u64,
    pub flags: Vec<String>,
    pub internaldate: String,
    pub size: u64,
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub date: String,
    pub message_id: String,
    pub references: String,
}

#[derive(Debug, Clone)]
pub struct FetchedMessage {
    pub uid: u64,
    pub flags: Vec<String>,
    pub raw: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct MailboxStatus {
    pub messages: Option<u64>,
    pub unseen: Option<u64>,
}

#[derive(Debug, Clone)]
struct ResponseLine {
    text: String,
    literals: Vec<Vec<u8>>,
}

#[derive(Debug, Clone)]
struct CommandReply {
    ok: bool,
    detail: String,
    untagged: Vec<ResponseLine>,
}

enum AppendStep {
    Proceed,
    Accepted,
}

struct ImapClient {
    reader: BufReader<native_tls::TlsStream<TcpStream>>,
    next_tag: u32,
    host: String,
    port: u16,
}

impl ImapClient {
    fn connect(config: &Config) -> Result<Self> {
        let timeout = config.timeout();
        let stream =
            connect_tcp(config.imap_host(), config.imap_port(), timeout)?;
        stream
            .set_read_timeout(Some(timeout))
            .and_then(|()| stream.set_write_timeout(Some(timeout)))
            .map_err(|err| {
                Error::Imap(format!("IMAP connection setup failed: {err}"))
            })?;
        let connector = TlsConnector::new().map_err(|err| {
            Error::Imap(format!("IMAP TLS setup failed: {err}"))
        })?;
        let tls =
            connector
                .connect(config.imap_host(), stream)
                .map_err(|err| {
                    Error::Imap(format!(
                        "IMAP connection to {}:{} failed: {err}",
                        config.imap_host(),
                        config.imap_port()
                    ))
                })?;
        let mut client = Self {
            reader: BufReader::new(tls),
            next_tag: 1,
            host: config.imap_host().to_string(),
            port: config.imap_port(),
        };
        client.read_greeting()?;
        client.login(config.user(), config.password())?;
        Ok(client)
    }

    fn read_greeting(&mut self) -> Result<()> {
        let line = self.read_line()?;
        let upper = line.text.to_ascii_uppercase();
        if upper.starts_with("* OK") || upper.starts_with("* PREAUTH") {
            return Ok(());
        }
        Err(Error::Imap(format!(
            "IMAP connection to {}:{} failed: {}",
            self.host, self.port, line.text
        )))
    }

    fn login(&mut self, user: &str, password: &str) -> Result<()> {
        let command = format!(
            "LOGIN {} {}",
            quote_imap_string(user)?,
            quote_imap_string(password)?
        );
        let reply = self.command(&command)?;
        if reply.ok {
            return Ok(());
        }
        Err(Error::Imap(format!(
            "IMAP login failed for {user}: {}",
            reply.detail
        )))
    }

    fn next_tag(&mut self) -> String {
        let tag = format!("A{:04}", self.next_tag);
        self.next_tag += 1;
        tag
    }

    fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        let stream = self.reader.get_mut();
        stream
            .write_all(bytes)
            .and_then(|()| stream.flush())
            .map_err(|err| Error::Imap(format!("IMAP connection error: {err}")))
    }

    fn read_line(&mut self) -> Result<ResponseLine> {
        read_response_line(&mut self.reader)
            .map_err(|err| Error::Imap(format!("IMAP connection error: {err}")))
    }

    fn command(&mut self, command: &str) -> Result<CommandReply> {
        let tag = self.next_tag();
        let line = format!("{tag} {command}\r\n");
        self.write_raw(line.as_bytes())?;
        self.read_reply(&tag)
    }

    fn read_reply(&mut self, tag: &str) -> Result<CommandReply> {
        let prefix = format!("{tag} ");
        self.read_reply_prefix(&prefix, Vec::new())
    }

    fn read_reply_prefix(
        &mut self,
        prefix: &str,
        mut untagged: Vec<ResponseLine>,
    ) -> Result<CommandReply> {
        let line = self.read_line()?;
        if let Some((ok, detail)) = parse_tagged_line(&line.text, prefix) {
            return Ok(CommandReply {
                ok,
                detail,
                untagged,
            });
        }
        untagged.push(line);
        self.read_reply_prefix(prefix, untagged)
    }

    fn wait_for_append_continuation(
        &mut self,
        prefix: &str,
        mailbox: &str,
    ) -> Result<AppendStep> {
        let line = self.read_line()?;
        if line.text.starts_with('+') {
            return Ok(AppendStep::Proceed);
        }
        if let Some((true, _)) = parse_tagged_line(&line.text, prefix) {
            return Ok(AppendStep::Accepted);
        }
        if let Some((false, detail)) = parse_tagged_line(&line.text, prefix) {
            return Err(Error::Imap(format!(
                "APPEND {mailbox} failed: {detail}"
            )));
        }
        self.wait_for_append_continuation(prefix, mailbox)
    }

    fn logout(&mut self) {
        let tag = self.next_tag();
        let line = format!("{tag} LOGOUT\r\n");
        let _ = self.write_raw(line.as_bytes());
        let _ = self.read_reply(&tag);
    }

    fn select_mailbox(&mut self, mailbox: &str, readonly: bool) -> Result<u64> {
        let verb = if readonly { "EXAMINE" } else { "SELECT" };
        let quoted = quote_imap_string(mailbox)?;
        let reply = self.command(&format!("{verb} {quoted}"))?;
        if !reply.ok {
            return Err(Error::Imap(format!(
                "cannot open mailbox '{mailbox}': {}",
                reply.detail
            )));
        }
        Ok(reply
            .untagged
            .iter()
            .find_map(|line| parse_exists(&line.text))
            .unwrap_or(0))
    }

    fn list_folders(&mut self) -> Result<Vec<Folder>> {
        let reply = self.command("LIST \"\" \"*\"")?;
        if !reply.ok {
            return Err(Error::Imap(format!("LIST failed: {}", reply.detail)));
        }
        let mut folders: Vec<Folder> = reply
            .untagged
            .iter()
            .filter_map(parse_folder_line)
            .collect();
        folders.sort_by_key(|folder| {
            (
                !folder.name.eq_ignore_ascii_case("INBOX"),
                folder.name.to_lowercase(),
            )
        });
        Ok(folders)
    }

    fn search_uids(&mut self, terms: &[String]) -> Result<Vec<u64>> {
        let mut parts = vec!["UID".to_string(), "SEARCH".to_string()];
        if terms.iter().any(|term| !term.is_ascii()) {
            parts.push("CHARSET".to_string());
            parts.push("\"UTF-8\"".to_string());
        }
        parts.extend(terms.iter().cloned());
        let reply = self.command(&parts.join(" "))?;
        if !reply.ok {
            return Err(Error::Imap(format!(
                "SEARCH failed: {}",
                reply.detail
            )));
        }
        let mut uids: Vec<u64> = reply
            .untagged
            .iter()
            .flat_map(|line| parse_search_uids(&line.text))
            .collect();
        uids.sort_unstable();
        Ok(uids)
    }

    fn fetch_summary(&mut self, uid: u64) -> Result<MessageSummary> {
        let query = "(UID FLAGS INTERNALDATE RFC822.SIZE \
                     BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID REFERENCES)])";
        let reply = self.command(&format!("UID FETCH {uid} {query}"))?;
        if !reply.ok {
            return Err(Error::Imap(format!(
                "FETCH UID {uid} failed: {}",
                reply.detail
            )));
        }
        let Some(raw_headers) = reply
            .untagged
            .iter()
            .find_map(|line| line.literals.first().map(Vec::as_slice))
        else {
            return Err(Error::Imap(format!("message UID {uid} not found")));
        };
        let metadata = reply
            .untagged
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<&str>>()
            .join(" ");
        let headers: Headers = mime::parse_headers(raw_headers);
        Ok(MessageSummary {
            uid,
            flags: parse_flags(&metadata),
            internaldate: parse_internaldate(&metadata),
            size: parse_rfc822_size(&metadata),
            subject: headers.subject,
            from: headers.from,
            to: headers.to,
            cc: headers.cc,
            date: headers.date,
            message_id: headers.message_id,
            references: headers.references,
        })
    }

    fn fetch_summaries(&mut self, uids: &[u64]) -> Result<Vec<MessageSummary>> {
        let mut summaries = Vec::with_capacity(uids.len());
        for uid in uids {
            summaries.push(self.fetch_summary(*uid)?);
        }
        Ok(summaries)
    }

    fn fetch_raw(&mut self, uid: u64) -> Result<FetchedMessage> {
        let query = "(UID FLAGS INTERNALDATE RFC822.SIZE BODY.PEEK[])";
        let reply = self.command(&format!("UID FETCH {uid} {query}"))?;
        if !reply.ok {
            return Err(Error::Imap(format!(
                "FETCH UID {uid} failed: {}",
                reply.detail
            )));
        }
        let Some(raw) = reply
            .untagged
            .iter()
            .find_map(|line| line.literals.first().cloned())
        else {
            return Err(Error::Imap(format!("message UID {uid} not found")));
        };
        let metadata = reply
            .untagged
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<&str>>()
            .join(" ");
        Ok(FetchedMessage {
            uid,
            flags: parse_flags(&metadata),
            raw,
        })
    }

    fn mailbox_status(&mut self, mailbox: &str) -> Result<MailboxStatus> {
        let quoted = quote_imap_string(mailbox)?;
        let reply = self
            .command(&format!("STATUS {quoted} (MESSAGES UNSEEN UIDNEXT)"))?;
        if !reply.ok {
            return Err(Error::Imap(format!(
                "STATUS {mailbox} failed: {}",
                reply.detail
            )));
        }
        let text = reply
            .untagged
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<&str>>()
            .join(" ");
        Ok(MailboxStatus {
            messages: status_number(&text, "MESSAGES"),
            unseen: status_number(&text, "UNSEEN"),
        })
    }

    fn append_message(&mut self, mailbox: &str, raw: &[u8]) -> Result<()> {
        let tag = self.next_tag();
        let date = Local::now().format("%d-%b-%Y %H:%M:%S %z").to_string();
        let command = format!(
            "{tag} APPEND {} (\\Seen) {} {{{}}}\r\n",
            quote_imap_string(mailbox)?,
            quote_imap_string(&date)?,
            raw.len()
        );
        self.write_raw(command.as_bytes())?;
        let prefix = format!("{tag} ");
        if matches!(
            self.wait_for_append_continuation(&prefix, mailbox)?,
            AppendStep::Accepted
        ) {
            return Ok(());
        }
        self.write_raw(raw)?;
        self.write_raw(b"\r\n")?;
        let reply = self.read_reply(&tag)?;
        if reply.ok {
            return Ok(());
        }
        Err(Error::Imap(format!(
            "APPEND {mailbox} failed: {}",
            reply.detail
        )))
    }

    fn mark_seen(&mut self, uid: u64) -> Result<()> {
        let reply =
            self.command(&format!("UID STORE {uid} +FLAGS (\\Seen)"))?;
        if reply.ok {
            return Ok(());
        }
        Err(Error::Imap(format!(
            "STORE UID {uid} failed: {}",
            reply.detail
        )))
    }

    fn move_message(&mut self, uid: u64, target: &str) -> Result<()> {
        let quoted = quote_imap_string(target)?;
        let reply = self.command(&format!("UID MOVE {uid} {quoted}"))?;
        if reply.ok {
            return Ok(());
        }
        // Fallback for servers without MOVE: copy, then delete the source.
        self.copy_message(uid, target)?;
        self.mark_deleted(uid)?;
        self.expunge()
    }

    fn copy_message(&mut self, uid: u64, target: &str) -> Result<()> {
        let quoted = quote_imap_string(target)?;
        let reply = self.command(&format!("UID COPY {uid} {quoted}"))?;
        if reply.ok {
            return Ok(());
        }
        Err(Error::Imap(format!(
            "COPY UID {uid} failed: {}",
            reply.detail
        )))
    }

    fn mark_deleted(&mut self, uid: u64) -> Result<()> {
        let reply = self
            .command(&format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)"))?;
        if reply.ok {
            return Ok(());
        }
        Err(Error::Imap(format!(
            "STORE UID {uid} failed: {}",
            reply.detail
        )))
    }

    fn expunge(&mut self) -> Result<()> {
        let reply = self.command("EXPUNGE")?;
        if reply.ok {
            return Ok(());
        }
        Err(Error::Imap(format!("EXPUNGE failed: {}", reply.detail)))
    }

    fn delete_in_mailbox(
        &mut self,
        mailbox: &str,
        message_id: &str,
    ) -> Result<()> {
        self.select_mailbox(mailbox, false)?;
        let terms = vec![
            "HEADER".to_string(),
            "MESSAGE-ID".to_string(),
            quote_imap_string(message_id)?,
        ];
        let uids = self.search_uids(&terms)?;
        for uid in uids {
            self.mark_deleted(uid)?;
        }
        self.expunge()
    }
}

fn parse_tagged_line(text: &str, prefix: &str) -> Option<(bool, String)> {
    let rest = text.strip_prefix(prefix)?;
    let (status, detail) = rest.split_once(' ').unwrap_or((rest, ""));
    let detail = if detail.is_empty() { status } else { detail };
    Some((status.eq_ignore_ascii_case("OK"), detail.to_string()))
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream> {
    let addresses: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|err| {
            Error::Imap(format!(
                "IMAP connection to {host}:{port} failed: {err}"
            ))
        })?
        .collect();
    let mut last_error = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_error = Some(err),
        }
    }
    let detail = last_error.map_or_else(
        || "no addresses resolved".to_string(),
        |err| err.to_string(),
    );
    Err(Error::Imap(format!(
        "IMAP connection to {host}:{port} failed: {detail}"
    )))
}

fn with_session<T>(
    config: &Config,
    operation: impl FnOnce(&mut ImapClient) -> Result<T>,
) -> Result<T> {
    let mut client = ImapClient::connect(config)?;
    let result = operation(&mut client);
    client.logout();
    result
}

pub fn list_folders(config: &Config) -> Result<Vec<Folder>> {
    with_session(config, ImapClient::list_folders)
}

pub fn check_imap(config: &Config) -> Result<(usize, MailboxStatus)> {
    with_session(config, |client| {
        let folders = client.list_folders()?;
        let status = client.mailbox_status("INBOX")?;
        Ok((folders.len(), status))
    })
}

pub fn search_and_fetch(
    config: &Config,
    mailbox: &str,
    terms: &[String],
    limit: usize,
) -> Result<Vec<MessageSummary>> {
    with_session(config, |client| {
        client.select_mailbox(mailbox, true)?;
        let uids = client.search_uids(terms)?;
        let selected = if limit > 0 && uids.len() > limit {
            &uids[uids.len() - limit..]
        } else {
            &uids[..]
        };
        let mut summaries = client.fetch_summaries(selected)?;
        summaries.reverse();
        Ok(summaries)
    })
}

pub fn read_message(
    config: &Config,
    mailbox: &str,
    uid: u64,
    mark_seen: bool,
) -> Result<FetchedMessage> {
    with_session(config, |client| {
        client.select_mailbox(mailbox, !mark_seen)?;
        let mut fetched = client.fetch_raw(uid)?;
        if mark_seen {
            client.mark_seen(uid)?;
            fetched.flags.push("\\Seen".to_string());
            fetched.flags.sort();
            fetched.flags.dedup();
        }
        Ok(fetched)
    })
}

pub fn fetch_summary(
    config: &Config,
    mailbox: &str,
    uid: u64,
) -> Result<MessageSummary> {
    with_session(config, |client| {
        client.select_mailbox(mailbox, true)?;
        client.fetch_summary(uid)
    })
}

pub fn save_sent_copy(config: &Config, raw: &[u8]) -> Result<Option<String>> {
    with_session(config, |client| {
        let folders = client.list_folders()?;
        let Some(mailbox) = find_sent_mailbox(&folders) else {
            return Ok(None);
        };
        client.append_message(&mailbox, raw)?;
        Ok(Some(mailbox))
    })
}

pub fn move_message(
    config: &Config,
    mailbox: &str,
    uid: u64,
    target: &str,
    delete: bool,
) -> Result<()> {
    with_session(config, |client| {
        client.select_mailbox(mailbox, false)?;
        let message_id = if delete {
            client.fetch_summary(uid)?.message_id
        } else {
            String::new()
        };
        client.move_message(uid, target)?;
        if delete && !message_id.is_empty() {
            client.delete_in_mailbox(target, &message_id)?;
        }
        Ok(())
    })
}

pub fn quote_imap_string(value: &str) -> Result<String> {
    if value.contains('\r') || value.contains('\n') {
        return Err(Error::Imap(
            "IMAP strings cannot contain CR or LF".to_string(),
        ));
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("\"{escaped}\""))
}

pub fn decode_modified_utf7(value: &str) -> String {
    let mut result = String::new();
    let mut rest = value;
    while let Some(position) = rest.find('&') {
        result.push_str(&rest[..position]);
        let after = &rest[position + 1..];
        let Some(end) = after.find('-') else {
            result.push_str(&rest[position..]);
            return result;
        };
        let chunk = &after[..end];
        if chunk.is_empty() {
            result.push('&');
        } else if let Some(decoded) = decode_utf7_chunk(chunk) {
            result.push_str(&decoded);
        } else {
            result.push('&');
            result.push_str(chunk);
            result.push('-');
        }
        rest = &after[end + 1..];
    }
    result.push_str(rest);
    result
}

fn decode_utf7_chunk(chunk: &str) -> Option<String> {
    let encoded = chunk.replace(',', "/");
    let padding = (4 - encoded.len() % 4) % 4;
    let padded = format!("{encoded}{}", "=".repeat(padding));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let units: Vec<u16> =
        pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect();
    String::from_utf16(&units).ok()
}

fn read_response_line(reader: &mut impl BufRead) -> io::Result<ResponseLine> {
    let mut text = String::new();
    let mut literals = Vec::new();
    loop {
        let mut buffer = Vec::new();
        let count = reader.read_until(b'\n', &mut buffer)?;
        if count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed",
            ));
        }
        let trimmed = trim_line_end(&buffer);
        text.push_str(&String::from_utf8_lossy(trimmed));
        let Some(length) = trailing_literal_len(trimmed) else {
            break;
        };
        let mut data = vec![0_u8; length];
        reader.read_exact(&mut data)?;
        literals.push(data);
    }
    Ok(ResponseLine { text, literals })
}

fn trim_line_end(buffer: &[u8]) -> &[u8] {
    let mut end = buffer.len();
    if end > 0 && buffer[end - 1] == b'\n' {
        end -= 1;
    }
    if end > 0 && buffer[end - 1] == b'\r' {
        end -= 1;
    }
    &buffer[..end]
}

fn trailing_literal_len(line: &[u8]) -> Option<usize> {
    let text = std::str::from_utf8(line).ok()?;
    let start = text.rfind('{')?;
    let inner = text[start + 1..].strip_suffix('}')?;
    let digits = inner.strip_suffix('+').unwrap_or(inner);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn strip_prefix_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    value.get(prefix.len()..)
}

fn parse_quoted(value: &str) -> Option<(String, &str)> {
    let mut chars = value.char_indices();
    let (_, first) = chars.next()?;
    if first != '"' {
        return None;
    }
    let mut output = String::new();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\\' => {
                let (_, escaped) = chars.next()?;
                output.push(escaped);
            }
            '"' => return Some((output, &value[index + 1..])),
            _ => output.push(ch),
        }
    }
    None
}

fn parse_folder_line(line: &ResponseLine) -> Option<Folder> {
    let rest = strip_prefix_ci(line.text.trim_start(), "* LIST")?.trim_start();
    if !rest.starts_with('(') {
        return None;
    }
    let close = rest.find(')')?;
    let flags = rest[1..close]
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<String>>();
    let rest = rest[close + 1..].trim_start();
    let (delimiter, rest) = if rest.starts_with('"') {
        parse_quoted(rest)?
    } else {
        let after = strip_prefix_ci(rest, "NIL")?;
        (String::new(), after)
    };
    let rest = rest.trim_start();
    let name = if rest.starts_with('"') {
        parse_quoted(rest)?.0
    } else if rest.starts_with('{') {
        rest.find('}')?;
        let literal = line.literals.first()?;
        String::from_utf8_lossy(literal).into_owned()
    } else {
        rest.trim().to_string()
    };
    Some(Folder {
        name: decode_modified_utf7(&name),
        flags,
        delimiter,
    })
}

fn parse_exists(text: &str) -> Option<u64> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.len() < 3 || !tokens[2].eq_ignore_ascii_case("EXISTS") {
        return None;
    }
    tokens[1].parse().ok()
}

fn parse_search_uids(text: &str) -> Vec<u64> {
    let Some(rest) = strip_prefix_ci(text.trim_start(), "* SEARCH") else {
        return Vec::new();
    };
    rest.split_whitespace()
        .filter_map(|token| token.parse().ok())
        .collect()
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
}

fn parse_flags(metadata: &str) -> Vec<String> {
    let Some(start) = find_ci(metadata, "FLAGS (") else {
        return Vec::new();
    };
    let rest = &metadata[start + "FLAGS (".len()..];
    let Some(end) = rest.find(')') else {
        return Vec::new();
    };
    rest[..end].split_whitespace().map(str::to_string).collect()
}

fn parse_internaldate(metadata: &str) -> String {
    let Some(start) = find_ci(metadata, "INTERNALDATE \"") else {
        return String::new();
    };
    let rest = &metadata[start + "INTERNALDATE \"".len()..];
    let Some(end) = rest.find('"') else {
        return String::new();
    };
    rest[..end].to_string()
}

fn parse_rfc822_size(metadata: &str) -> u64 {
    let Some(start) = find_ci(metadata, "RFC822.SIZE ") else {
        return 0;
    };
    let rest = &metadata[start + "RFC822.SIZE ".len()..];
    let digits: String =
        rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(0)
}

fn status_number(text: &str, key: &str) -> Option<u64> {
    let tokens: Vec<&str> = text
        .split_whitespace()
        .map(|token| token.trim_matches(['(', ')']))
        .collect();
    tokens.windows(2).find_map(|pair| {
        if pair[0].eq_ignore_ascii_case(key) {
            pair[1].parse().ok()
        } else {
            None
        }
    })
}

pub fn find_sent_mailbox(folders: &[Folder]) -> Option<String> {
    if let Some(folder) = folders
        .iter()
        .find(|folder| folder.flags.iter().any(|flag| flag == "\\Sent"))
    {
        return Some(folder.name.clone());
    }
    folders
        .iter()
        .find(|folder| {
            matches!(
                folder.name.to_lowercase().as_str(),
                "sent" | "sent items" | "sent messages"
            )
        })
        .map(|folder| folder.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn quote_imap_string_escapes_quotes() {
        assert_eq!(quote_imap_string("a\"b\\c").unwrap(), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn decode_modified_utf7_handles_ascii_and_escapes() {
        assert_eq!(decode_modified_utf7("INBOX"), "INBOX");
        assert_eq!(decode_modified_utf7("&AOk-"), "é");
        assert_eq!(decode_modified_utf7("a&-b"), "a&b");
    }

    #[test]
    fn find_sent_mailbox_prefers_flag_then_name() {
        let flagged = vec![
            Folder {
                name: "INBOX".to_string(),
                flags: Vec::new(),
                delimiter: ".".to_string(),
            },
            Folder {
                name: "Outbox".to_string(),
                flags: vec!["\\Sent".to_string()],
                delimiter: ".".to_string(),
            },
        ];
        assert_eq!(find_sent_mailbox(&flagged).as_deref(), Some("Outbox"));
        let named = vec![
            Folder {
                name: "INBOX".to_string(),
                flags: Vec::new(),
                delimiter: ".".to_string(),
            },
            Folder {
                name: "Sent".to_string(),
                flags: Vec::new(),
                delimiter: ".".to_string(),
            },
        ];
        assert_eq!(find_sent_mailbox(&named).as_deref(), Some("Sent"));
        let none = vec![Folder {
            name: "INBOX".to_string(),
            flags: Vec::new(),
            delimiter: ".".to_string(),
        }];
        assert!(find_sent_mailbox(&none).is_none());
    }

    #[test]
    fn parses_list_line_with_flags_and_quoted_name() {
        let line = ResponseLine {
            text: "* LIST (\\HasNoChildren \\Sent) \"/\" \"Sent Items\""
                .to_string(),
            literals: Vec::new(),
        };
        let folder = parse_folder_line(&line).unwrap();
        assert_eq!(folder.name, "Sent Items");
        assert_eq!(folder.delimiter, "/");
        assert_eq!(folder.flags, vec!["\\HasNoChildren", "\\Sent"]);
    }

    #[test]
    fn parses_fetch_metadata() {
        let metadata = "* 1 FETCH (UID 5 FLAGS (\\Seen \\Answered) \
                        INTERNALDATE \"27-Dec-2026 12:00:00 +0000\" \
                        RFC822.SIZE 1234 BODY[HEADER.FIELDS (FROM)] {10})";
        assert_eq!(parse_flags(metadata), vec!["\\Seen", "\\Answered"]);
        assert_eq!(parse_internaldate(metadata), "27-Dec-2026 12:00:00 +0000");
        assert_eq!(parse_rfc822_size(metadata), 1234);
    }

    #[test]
    fn reads_response_line_with_literal() {
        let raw = b"* 1 FETCH (UID 1 BODY[] {5}\r\nhello)\r\n* OK done\r\n";
        let mut reader = Cursor::new(&raw[..]);
        let first = read_response_line(&mut reader).unwrap();
        assert!(first.text.contains("UID 1"));
        assert!(first.text.ends_with(')'));
        assert_eq!(first.literals, vec![b"hello".to_vec()]);
        let second = read_response_line(&mut reader).unwrap();
        assert_eq!(second.text, "* OK done");
    }

    #[test]
    fn parses_search_and_status() {
        assert_eq!(parse_search_uids("* SEARCH 3 1 2"), vec![3, 1, 2]);
        assert_eq!(parse_exists("* 7 EXISTS"), Some(7));
        assert_eq!(
            status_number("* STATUS INBOX (MESSAGES 4 UNSEEN 2)", "UNSEEN"),
            Some(2)
        );
        assert_eq!(
            status_number("* STATUS INBOX (MESSAGES 4 UNSEEN 2)", "MESSAGES"),
            Some(4)
        );
    }
}
