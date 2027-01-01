use std::collections::BTreeMap;
use std::io::{IsTerminal, Read, Write};

use chrono::{Datelike, Local, NaiveDate};
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use crate::config::{self, Config};
use crate::error::{Error, Result};
use crate::imap::{self, Folder, MailboxStatus, MessageSummary};
use crate::mime::{self, ParsedMessage};
use crate::send::{self, BuiltMessage, SendParams};
use crate::util::expand_tilde;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct",
    "Nov", "Dec",
];

#[derive(Parser)]
#[command(
    name = "k0mail",
    version,
    about = "Read and send mail over IMAP/SMTP."
)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        help = "credentials YAML path (default: ~/.config/k0mail/credentials.yml)"
    )]
    creds: Option<String>,
    #[arg(
        long,
        global = true,
        value_name = "SECONDS",
        help = "network timeout in seconds"
    )]
    timeout: Option<f64>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "check IMAP and SMTP login and show INBOX counts")]
    Check(CheckArgs),
    #[command(about = "list mailboxes")]
    Folders(FoldersArgs),
    #[command(about = "list messages in a mailbox")]
    List(ListArgs),
    #[command(about = "search messages with IMAP criteria")]
    Search(SearchArgs),
    #[command(about = "read a message by UID")]
    Read(ReadArgs),
    #[command(about = "move a message to another mailbox")]
    Move(MoveArgs),
    #[command(about = "send a message over SMTPS")]
    Send(SendArgs),
}

#[derive(Args)]
struct CheckArgs {
    #[arg(long, help = "JSON output")]
    json: bool,
}

#[derive(Args)]
struct FoldersArgs {
    #[arg(long, help = "JSON output")]
    json: bool,
}

#[derive(Args)]
struct ListArgs {
    #[arg(
        long,
        default_value = "INBOX",
        help = "mailbox name (default: INBOX)"
    )]
    mailbox: String,
    #[arg(
        short = 'n',
        long,
        default_value_t = 20,
        help = "max messages (default: 20, 0 = all)"
    )]
    limit: i64,
    #[arg(long, help = "only unseen messages")]
    unread: bool,
    #[arg(long, help = "JSON output")]
    json: bool,
}

#[derive(Args)]
struct SearchArgs {
    #[arg(help = "text to search in headers/body")]
    text: Vec<String>,
    #[arg(
        long,
        default_value = "INBOX",
        help = "mailbox name (default: INBOX)"
    )]
    mailbox: String,
    #[arg(long = "from", value_name = "ADDR", help = "match From header")]
    from: Option<String>,
    #[arg(long, value_name = "ADDR", help = "match To header")]
    to: Option<String>,
    #[arg(long, help = "match Subject header")]
    subject: Option<String>,
    #[arg(long, help = "match message body")]
    body: Option<String>,
    #[arg(long, value_name = "YYYY-MM-DD", help = "messages on/after date")]
    since: Option<String>,
    #[arg(long, value_name = "YYYY-MM-DD", help = "messages before date")]
    before: Option<String>,
    #[arg(long, help = "only unseen messages")]
    unread: bool,
    #[arg(
        short = 'n',
        long,
        default_value_t = 50,
        help = "max results (default: 50, 0 = all)"
    )]
    limit: i64,
    #[arg(long, help = "JSON output")]
    json: bool,
}

#[derive(Args)]
struct ReadArgs {
    #[arg(help = "message UID")]
    uid: u64,
    #[arg(
        long,
        default_value = "INBOX",
        help = "mailbox name (default: INBOX)"
    )]
    mailbox: String,
    #[arg(long, help = "print raw RFC 5322 source")]
    raw: bool,
    #[arg(long, help = "JSON output")]
    json: bool,
    #[arg(long, help = "set the \\Seen flag")]
    mark_seen: bool,
    #[arg(long, value_name = "DIR", help = "save attachments into DIR")]
    save_attachments: Option<String>,
}

#[derive(Args)]
struct MoveArgs {
    #[arg(help = "message UID")]
    uid: u64,
    #[arg(
        long,
        default_value = "INBOX",
        help = "mailbox name (default: INBOX)"
    )]
    mailbox: String,
    #[arg(
        long,
        default_value = "Trash",
        help = "destination mailbox (default: Trash)"
    )]
    to: String,
    #[arg(long, help = "delete the message in the destination mailbox")]
    delete: bool,
}

#[derive(Args)]
struct SendArgs {
    #[arg(long, value_name = "ADDR", help = "recipient (repeatable)")]
    to: Vec<String>,
    #[arg(long, value_name = "ADDR", help = "Cc recipient")]
    cc: Vec<String>,
    #[arg(long, value_name = "ADDR", help = "Bcc recipient")]
    bcc: Vec<String>,
    #[arg(long, default_value = "", help = "subject line")]
    subject: String,
    #[arg(long, help = "message body")]
    body: Option<String>,
    #[arg(
        long,
        value_name = "PATH",
        help = "read body from PATH ('-' = stdin)"
    )]
    body_file: Option<String>,
    #[arg(long, help = "treat body as HTML")]
    html: bool,
    #[arg(long, value_name = "FILE", help = "attach file (repeatable)")]
    attach: Vec<String>,
    #[arg(long = "from", value_name = "ADDR", help = "override From address")]
    from: Option<String>,
    #[arg(
        long,
        default_value = "",
        value_name = "ADDR",
        help = "set Reply-To header"
    )]
    reply_to: String,
    #[arg(long, value_name = "UID", help = "reply to a message in --mailbox")]
    reply_to_uid: Option<u64>,
    #[arg(
        long,
        default_value = "INBOX",
        help = "mailbox for --reply-to-uid (default: INBOX)"
    )]
    mailbox: String,
    #[arg(long, help = "append a copy to the Sent mailbox over IMAP")]
    save_sent: bool,
    #[arg(long, help = "print the message instead of sending")]
    dry_run: bool,
}

struct GlobalArgs {
    creds: Option<String>,
    timeout: Option<f64>,
}

pub fn run(cli: Cli) -> Result<()> {
    let global = GlobalArgs {
        creds: cli.creds,
        timeout: cli.timeout,
    };
    match cli.command {
        Command::Check(args) => cmd_check(&global, &args),
        Command::Folders(args) => cmd_folders(&global, &args),
        Command::List(args) => cmd_list(&global, &args),
        Command::Search(args) => cmd_search(&global, &args),
        Command::Read(args) => cmd_read(&global, &args),
        Command::Move(args) => cmd_move(&global, &args),
        Command::Send(args) => cmd_send(&global, &args),
    }
}

fn load_config_for(global: &GlobalArgs) -> Result<Config> {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    config::load_config(global.creds.as_deref(), &env, global.timeout)
}

#[derive(Serialize)]
struct CheckJson {
    user: String,
    imap: String,
    smtp: String,
    mailboxes: usize,
    inbox_messages: Option<u64>,
    inbox_unread: Option<u64>,
}

fn cmd_check(global: &GlobalArgs, args: &CheckArgs) -> Result<()> {
    let config = load_config_for(global)?;
    let (mailboxes, inbox): (usize, MailboxStatus) = imap::check_imap(&config)?;
    send::check_smtp(&config)?;
    if args.json {
        let payload = CheckJson {
            user: config.user().to_string(),
            imap: format!("{}:{}", config.imap_host(), config.imap_port()),
            smtp: format!("{}:{}", config.smtp_host(), config.smtp_port()),
            mailboxes,
            inbox_messages: inbox.messages,
            inbox_unread: inbox.unseen,
        };
        return print_json(&payload);
    }
    println!("Account: {}", config.user());
    println!(
        "IMAP {}:{}: login OK ({} mailboxes)",
        config.imap_host(),
        config.imap_port(),
        mailboxes
    );
    println!(
        "INBOX: {} messages, {} unseen",
        format_optional(inbox.messages),
        format_optional(inbox.unseen)
    );
    println!(
        "SMTP {}:{}: login OK",
        config.smtp_host(),
        config.smtp_port()
    );
    Ok(())
}

fn format_optional(value: Option<u64>) -> String {
    value.map_or_else(|| "None".to_string(), |number| number.to_string())
}

#[derive(Serialize)]
struct FolderJson<'a> {
    name: &'a str,
    flags: &'a [String],
    delimiter: &'a str,
}

fn cmd_folders(global: &GlobalArgs, args: &FoldersArgs) -> Result<()> {
    let config = load_config_for(global)?;
    let folders: Vec<Folder> = imap::list_folders(&config)?;
    if args.json {
        let payload: Vec<FolderJson<'_>> = folders
            .iter()
            .map(|folder| FolderJson {
                name: &folder.name,
                flags: &folder.flags,
                delimiter: &folder.delimiter,
            })
            .collect();
        return print_json(&payload);
    }
    for folder in folders {
        let flags = if folder.flags.is_empty() {
            "-".to_string()
        } else {
            folder.flags.join(" ")
        };
        println!("{}\t{flags}", folder.name);
    }
    Ok(())
}

fn cmd_list(global: &GlobalArgs, args: &ListArgs) -> Result<()> {
    let terms = if args.unread {
        vec!["UNSEEN".to_string()]
    } else {
        vec!["ALL".to_string()]
    };
    list_messages(global, &args.mailbox, &terms, args.limit, args.json)
}

fn cmd_search(global: &GlobalArgs, args: &SearchArgs) -> Result<()> {
    let terms = build_search_terms(args)?;
    list_messages(global, &args.mailbox, &terms, args.limit, args.json)
}

fn build_search_terms(args: &SearchArgs) -> Result<Vec<String>> {
    let mut terms = Vec::new();
    if args.unread {
        terms.push("UNSEEN".to_string());
    }
    if let Some(value) = &args.from {
        terms.push("FROM".to_string());
        terms.push(quote_term(value)?);
    }
    if let Some(value) = &args.to {
        terms.push("TO".to_string());
        terms.push(quote_term(value)?);
    }
    if let Some(value) = &args.subject {
        terms.push("SUBJECT".to_string());
        terms.push(quote_term(value)?);
    }
    if let Some(value) = &args.body {
        terms.push("BODY".to_string());
        terms.push(quote_term(value)?);
    }
    if !args.text.is_empty() {
        terms.push("TEXT".to_string());
        terms.push(quote_term(&args.text.join(" "))?);
    }
    if let Some(value) = &args.since {
        terms.push("SINCE".to_string());
        terms.push(imap_date(value)?);
    }
    if let Some(value) = &args.before {
        terms.push("BEFORE".to_string());
        terms.push(imap_date(value)?);
    }
    if terms.is_empty() {
        terms.push("ALL".to_string());
    }
    Ok(terms)
}

fn quote_term(value: &str) -> Result<String> {
    imap::quote_imap_string(value).map_err(|err| Error::Cli(err.to_string()))
}

fn imap_date(value: &str) -> Result<String> {
    let parsed =
        NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
            Error::Cli(format!("invalid date {value:?}: expected YYYY-MM-DD"))
        })?;
    Ok(format!(
        "{:02}-{}-{}",
        parsed.day(),
        MONTHS[(parsed.month() - 1) as usize],
        parsed.year()
    ))
}

fn list_messages(
    global: &GlobalArgs,
    mailbox: &str,
    terms: &[String],
    limit: i64,
    json: bool,
) -> Result<()> {
    if limit < 0 {
        return Err(Error::Cli("--limit must be zero or positive".to_string()));
    }
    let config = load_config_for(global)?;
    let limit = usize::try_from(limit).unwrap_or(0);
    let summaries = imap::search_and_fetch(&config, mailbox, terms, limit)?;
    if json {
        let payload: Vec<SummaryJson> =
            summaries.iter().map(SummaryJson::from).collect();
        return print_json(&payload);
    }
    print_table(&summaries);
    Ok(())
}

#[derive(Serialize)]
struct SummaryJson {
    uid: u64,
    flags: Vec<String>,
    internaldate: String,
    size: u64,
    from: String,
    to: String,
    cc: String,
    subject: String,
    date: String,
    message_id: String,
}

impl From<&MessageSummary> for SummaryJson {
    fn from(summary: &MessageSummary) -> Self {
        Self {
            uid: summary.uid,
            flags: summary.flags.clone(),
            internaldate: summary.internaldate.clone(),
            size: summary.size,
            from: summary.from.clone(),
            to: summary.to.clone(),
            cc: summary.cc.clone(),
            subject: summary.subject.clone(),
            date: summary.date.clone(),
            message_id: summary.message_id.clone(),
        }
    }
}

fn format_message_date(date_header: &str, internaldate: &str) -> String {
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc2822(date_header) {
        return parsed
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M")
            .to_string();
    }
    if !internaldate.is_empty() {
        return internaldate.to_string();
    }
    date_header.to_string()
}

fn extract_address(value: &str) -> Option<String> {
    let bracketed = value
        .split_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(address, _)| address.trim())
        .filter(|address| !address.is_empty());
    if let Some(address) = bracketed {
        return Some(address.to_string());
    }
    let trimmed = value.trim();
    let first = trimmed.split(',').next().unwrap_or(trimmed).trim();
    if first.contains('@') {
        return Some(first.to_string());
    }
    None
}

fn shorten(value: &str, width: usize) -> String {
    let text = value.split_whitespace().collect::<Vec<&str>>().join(" ");
    if text.chars().count() <= width {
        return text;
    }
    let keep = width.saturating_sub(3);
    let truncated: String = text.chars().take(keep).collect();
    format!("{truncated}...")
}

fn print_table(summaries: &[MessageSummary]) {
    if summaries.is_empty() {
        println!("No messages.");
        return;
    }
    let headers = ["UID", "DATE", "FROM", "SUBJECT", "FLAGS"];
    let rows: Vec<[String; 5]> = summaries
        .iter()
        .map(|summary| {
            let flags = summary
                .flags
                .iter()
                .map(|flag| flag.trim_start_matches('\\').to_lowercase())
                .collect::<Vec<String>>()
                .join(" ");
            let from = extract_address(&summary.from)
                .unwrap_or_else(|| summary.from.clone());
            let subject = if summary.subject.is_empty() {
                "(no subject)"
            } else {
                summary.subject.as_str()
            };
            [
                summary.uid.to_string(),
                format_message_date(&summary.date, &summary.internaldate),
                shorten(&from, 28),
                shorten(subject, 60),
                shorten(&flags, 20),
            ]
        })
        .collect();
    let mut widths = [0_usize; 4];
    for (index, header) in headers.iter().take(4).enumerate() {
        widths[index] = header.chars().count();
    }
    for row in &rows {
        for (index, width) in widths.iter_mut().enumerate() {
            *width = (*width).max(row[index].chars().count());
        }
    }
    let [uid_width, date_width, from_width, subject_width] = widths;
    println!(
        "{:>uid_width$}  {:<date_width$}  {:<from_width$}  {:<subject_width$}  FLAGS",
        headers[0], headers[1], headers[2], headers[3]
    );
    for row in &rows {
        println!(
            "{:>uid_width$}  {:<date_width$}  {:<from_width$}  {:<subject_width$}  {}",
            row[0], row[1], row[2], row[3], row[4]
        );
    }
}

#[derive(Serialize)]
struct AttachmentJson<'a> {
    filename: &'a str,
    content_type: &'a str,
    size: usize,
}

#[derive(Serialize)]
struct HeadersJson<'a> {
    from: &'a str,
    to: &'a str,
    cc: &'a str,
    subject: &'a str,
    date: &'a str,
    message_id: &'a str,
}

#[derive(Serialize)]
struct ReadJson<'a> {
    mailbox: &'a str,
    uid: u64,
    flags: &'a [String],
    headers: HeadersJson<'a>,
    body: &'a str,
    attachments: Vec<AttachmentJson<'a>>,
    saved: Vec<String>,
}

fn cmd_read(global: &GlobalArgs, args: &ReadArgs) -> Result<()> {
    if args.raw && args.json {
        return Err(Error::Cli(
            "--raw and --json cannot be combined".to_string(),
        ));
    }
    let config = load_config_for(global)?;
    let fetched =
        imap::read_message(&config, &args.mailbox, args.uid, args.mark_seen)?;
    if args.raw {
        return write_raw(&fetched.raw);
    }
    let parsed: ParsedMessage = mime::parse_message(&fetched.raw);
    let mut saved = Vec::new();
    if let Some(directory) = &args.save_attachments {
        if parsed.attachments.is_empty() {
            eprintln!("k0mail: message has no attachments to save");
        } else {
            saved = mime::save_attachments(&parsed.attachments, directory)?;
        }
    }
    if args.json {
        let payload = ReadJson {
            mailbox: &args.mailbox,
            uid: fetched.uid,
            flags: &fetched.flags,
            headers: HeadersJson {
                from: &parsed.from,
                to: &parsed.to,
                cc: &parsed.cc,
                subject: &parsed.subject,
                date: &parsed.date,
                message_id: &parsed.message_id,
            },
            body: &parsed.body,
            attachments: parsed
                .attachments
                .iter()
                .map(|attachment| AttachmentJson {
                    filename: &attachment.filename,
                    content_type: &attachment.content_type,
                    size: attachment.size,
                })
                .collect(),
            saved: saved
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect(),
        };
        return print_json(&payload);
    }
    print!("{}", mime::render_message(&parsed, &fetched.flags));
    for path in &saved {
        println!("Saved attachment: {}", path.display());
    }
    Ok(())
}

fn cmd_move(global: &GlobalArgs, args: &MoveArgs) -> Result<()> {
    let config = load_config_for(global)?;
    imap::move_message(
        &config,
        &args.mailbox,
        args.uid,
        &args.to,
        args.delete,
    )?;
    if args.delete {
        println!("Moved UID {} to {} and deleted it", args.uid, args.to);
    } else {
        println!("Moved UID {} to {}", args.uid, args.to);
    }
    Ok(())
}

fn write_raw(raw: &[u8]) -> Result<()> {
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(raw)
        .and_then(|()| {
            if raw.ends_with(b"\n") {
                Ok(())
            } else {
                handle.write_all(b"\n")
            }
        })
        .and_then(|()| handle.flush())
        .map_err(|err| Error::Io(format!("cannot write stdout: {err}")))
}

fn cmd_send(global: &GlobalArgs, args: &SendArgs) -> Result<()> {
    let config = load_config_for(global)?;
    let body = read_body(args)?;
    let mut to = args.to.clone();
    let mut subject = args.subject.clone();
    let mut in_reply_to = String::new();
    let mut references = String::new();
    if let Some(uid) = args.reply_to_uid {
        let original = imap::fetch_summary(&config, &args.mailbox, uid)?;
        apply_reply_context(
            &original,
            &mut to,
            &mut subject,
            &mut in_reply_to,
            &mut references,
        );
    }
    let params = SendParams {
        to: to.clone(),
        cc: args.cc.clone(),
        bcc: args.bcc.clone(),
        subject,
        body,
        html: args.html,
        attachments: args.attach.clone(),
        from: args.from.clone(),
        reply_to: args.reply_to.clone(),
        in_reply_to,
        references,
    };
    if args.dry_run {
        let built = send::build_message(&config, &params, true)?;
        let stdout = std::io::stdout();
        let mut handle = stdout.lock();
        handle
            .write_all(&built.message.formatted())
            .and_then(|()| handle.flush())
            .map_err(|err| Error::Io(format!("cannot write stdout: {err}")))?;
        return Ok(());
    }
    let built = send::build_message(&config, &params, false)?;
    let response = send::send_message(&config, &built)?;
    let recipients: Vec<String> = to
        .iter()
        .chain(args.cc.iter())
        .chain(args.bcc.iter())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect();
    println!("Sent to {}", recipients.join(", "));
    println!("SMTP response: {response}");
    if args.save_sent {
        save_sent_copy(&config, &built);
    }
    Ok(())
}

fn apply_reply_context(
    original: &MessageSummary,
    to: &mut Vec<String>,
    subject: &mut String,
    in_reply_to: &mut String,
    references: &mut String,
) {
    let message_id = original.message_id.trim();
    if !message_id.is_empty() {
        *in_reply_to = message_id.to_string();
        let existing = original.references.trim();
        *references = if existing.is_empty() {
            message_id.to_string()
        } else {
            format!("{existing} {message_id}")
        };
    }
    if subject.is_empty() && !original.subject.is_empty() {
        *subject = if original.subject.to_lowercase().starts_with("re:") {
            original.subject.clone()
        } else {
            format!("Re: {}", original.subject)
        };
    }
    if to.is_empty()
        && let Some(address) = extract_address(&original.from)
    {
        to.push(address);
    }
}

fn save_sent_copy(config: &Config, built: &BuiltMessage) {
    match imap::save_sent_copy(config, &built.message.formatted()) {
        Ok(Some(mailbox)) => println!("Saved copy to {mailbox}"),
        Ok(None) => eprintln!(
            "k0mail: warning: no Sent mailbox found; not saving a copy"
        ),
        Err(err) => {
            eprintln!(
                "k0mail: warning: message sent, but saving a copy failed: {err}"
            );
        }
    }
}

fn read_body(args: &SendArgs) -> Result<String> {
    if args.body.is_some() && args.body_file.is_some() {
        return Err(Error::Cli(
            "use either --body or --body-file, not both".to_string(),
        ));
    }
    if let Some(path) = &args.body_file {
        if path == "-" {
            return read_stdin();
        }
        let expanded = expand_tilde(path);
        return std::fs::read_to_string(&expanded).map_err(|err| {
            Error::Cli(format!("cannot read body file {path}: {err}"))
        });
    }
    if let Some(body) = &args.body {
        return Ok(body.clone());
    }
    if !std::io::stdin().is_terminal() {
        return read_stdin();
    }
    Err(Error::Cli(
        "no message body: pass --body, --body-file, or pipe stdin".to_string(),
    ))
}

fn read_stdin() -> Result<String> {
    let mut buffer = String::new();
    std::io::stdin()
        .read_to_string(&mut buffer)
        .map_err(|err| Error::Cli(format!("cannot read stdin: {err}")))?;
    Ok(buffer)
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|err| Error::Io(format!("cannot format JSON: {err}")))?;
    println!("{text}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn parser_accepts_flags() {
        let cli = Cli::parse_from(["k0mail", "check", "--json"]);
        assert!(matches!(
            cli.command,
            Command::Check(CheckArgs { json: true })
        ));
        let cli = Cli::parse_from([
            "k0mail",
            "send",
            "--to",
            "a@example.com",
            "--save-sent",
        ]);
        assert!(matches!(
            cli.command,
            Command::Send(SendArgs {
                save_sent: true,
                ..
            })
        ));
        let cli = Cli::parse_from([
            "k0mail",
            "search",
            "--creds",
            "/tmp/a",
            "--subject",
            "x",
        ]);
        assert_eq!(cli.creds.as_deref(), Some("/tmp/a"));
        let cli = Cli::parse_from(["k0mail", "--creds", "/tmp/a", "list"]);
        assert_eq!(cli.creds.as_deref(), Some("/tmp/a"));
        Cli::command().debug_assert();
    }

    #[test]
    fn search_terms_match_expected() {
        let cli = Cli::parse_from([
            "k0mail",
            "search",
            "hello",
            "world",
            "--from",
            "s0ra@example.com",
            "--since",
            "2026-12-27",
            "--unread",
        ]);
        let Command::Search(args) = cli.command else {
            panic!("expected search");
        };
        let terms = build_search_terms(&args).unwrap();
        assert_eq!(
            terms,
            vec![
                "UNSEEN".to_string(),
                "FROM".to_string(),
                "\"s0ra@example.com\"".to_string(),
                "TEXT".to_string(),
                "\"hello world\"".to_string(),
                "SINCE".to_string(),
                "27-Dec-2026".to_string(),
            ]
        );
    }

    #[test]
    fn move_args_parse() {
        let cli = Cli::parse_from([
            "k0mail", "move", "20", "--to", "Trash", "--delete",
        ]);
        let Command::Move(args) = cli.command else {
            panic!("expected move");
        };
        assert_eq!(args.uid, 20);
        assert_eq!(args.to, "Trash");
        assert!(args.delete);
    }

    #[test]
    fn invalid_date_is_cli_error() {
        assert!(imap_date("27-12-2026").is_err());
    }
}
