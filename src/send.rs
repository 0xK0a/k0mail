use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use lettre::address::Envelope;
use lettre::message::header::ContentType;
use lettre::message::{
    Attachment, Mailbox, Message, MessageBuilder, MultiPart, SinglePart,
};
use lettre::transport::smtp::Error as SmtpError;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::response::Response;
use lettre::{SmtpTransport, Transport};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::util::expand_tilde;

static MESSAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default)]
pub struct SendParams {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: bool,
    pub attachments: Vec<String>,
    pub from: Option<String>,
    pub reply_to: String,
    pub in_reply_to: String,
    pub references: String,
}

#[derive(Debug, Clone)]
pub struct BuiltMessage {
    pub message: Message,
    pub sender: Mailbox,
    pub recipients: Vec<Mailbox>,
}

pub fn build_message(
    config: &Config,
    params: &SendParams,
    include_bcc: bool,
) -> Result<BuiltMessage> {
    let sender_text = params
        .from
        .as_deref()
        .or(config.from())
        .unwrap_or(config.user())
        .trim();
    let sender = parse_mailbox(sender_text)?;
    let to = parse_mailboxes(&params.to)?;
    let cc = parse_mailboxes(&params.cc)?;
    let bcc = parse_mailboxes(&params.bcc)?;
    let mut recipients = to.clone();
    recipients.extend(cc.iter().cloned());
    recipients.extend(bcc.iter().cloned());
    if recipients.is_empty() {
        return Err(Error::Send(
            "no recipients: pass at least one --to/--cc/--bcc".to_string(),
        ));
    }

    let domain = sender.email.domain();
    let mut builder = Message::builder()
        .from(sender.clone())
        .subject(params.subject.clone())
        .date(SystemTime::now())
        .message_id(Some(make_message_id(domain)));
    builder = add_headers(builder, params, &to, &cc, &bcc, include_bcc)?;
    if include_bcc {
        builder = builder.keep_bcc();
    }
    let attachments = attachment_parts(&params.attachments)?;
    let message = if attachments.is_empty() {
        builder.singlepart(body_part(params))
    } else {
        let mut multipart = MultiPart::mixed().singlepart(body_part(params));
        for attachment in attachments {
            multipart = multipart.singlepart(attachment);
        }
        builder.multipart(multipart)
    }
    .map_err(|err| Error::Send(format!("cannot build message: {err}")))?;

    Ok(BuiltMessage {
        message,
        sender,
        recipients,
    })
}

fn add_headers(
    mut builder: MessageBuilder,
    params: &SendParams,
    to: &[Mailbox],
    cc: &[Mailbox],
    bcc: &[Mailbox],
    include_bcc: bool,
) -> Result<MessageBuilder> {
    if !params.reply_to.trim().is_empty() {
        builder = builder.reply_to(parse_mailbox(params.reply_to.trim())?);
    }
    if !params.in_reply_to.is_empty() {
        builder = builder.in_reply_to(params.in_reply_to.clone());
    }
    if !params.references.is_empty() {
        builder = builder.references(params.references.clone());
    }
    for mailbox in to {
        builder = builder.to(mailbox.clone());
    }
    for mailbox in cc {
        builder = builder.cc(mailbox.clone());
    }
    if include_bcc {
        for mailbox in bcc {
            builder = builder.bcc(mailbox.clone());
        }
    }
    Ok(builder)
}

fn body_part(params: &SendParams) -> SinglePart {
    if params.html {
        SinglePart::html(params.body.clone())
    } else {
        SinglePart::plain(params.body.clone())
    }
}

fn attachment_parts(paths: &[String]) -> Result<Vec<SinglePart>> {
    let mut parts = Vec::with_capacity(paths.len());
    for raw_path in paths {
        let path = expand_tilde(raw_path);
        let data = std::fs::read(&path).map_err(|err| {
            Error::Send(format!(
                "cannot read attachment {}: {err}",
                path.display()
            ))
        })?;
        let filename = path.file_name().map_or_else(
            || "attachment".to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let mime = mime_guess::from_path(&path).first_or_octet_stream();
        let content_type =
            ContentType::parse(mime.as_ref()).map_err(|err| {
                Error::Send(format!("bad attachment content type: {err}"))
            })?;
        parts.push(Attachment::new(filename).body(data, content_type));
    }
    Ok(parts)
}

fn parse_mailbox(value: &str) -> Result<Mailbox> {
    value
        .parse::<Mailbox>()
        .map_err(|err| Error::Send(format!("invalid address {value:?}: {err}")))
}

fn parse_mailboxes(values: &[String]) -> Result<Vec<Mailbox>> {
    let mut mailboxes = Vec::new();
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        mailboxes.push(parse_mailbox(trimmed)?);
    }
    Ok(mailboxes)
}

fn make_message_id(domain: &str) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let counter = MESSAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "<{}.{}.{}.{}@{}>",
        now.as_secs(),
        now.subsec_nanos(),
        std::process::id(),
        counter,
        domain
    )
}

pub fn send_message(config: &Config, built: &BuiltMessage) -> Result<String> {
    let transport = build_transport(config)?;
    let envelope = Envelope::new(
        Some(built.sender.email.clone()),
        built
            .recipients
            .iter()
            .map(|mailbox| mailbox.email.clone())
            .collect(),
    )
    .map_err(|err| Error::Send(format!("cannot build envelope: {err}")))?;
    let response = transport
        .send_raw(&envelope, &built.message.formatted())
        .map_err(|err| map_smtp_error(&err, "send"))?;
    Ok(format_response(&response))
}

fn format_response(response: &Response) -> String {
    let code = response.code();
    let message = response.message().collect::<Vec<&str>>().join(" ");
    if message.is_empty() {
        code.to_string()
    } else {
        format!("{code} {message}")
    }
}

pub fn check_smtp(config: &Config) -> Result<()> {
    let transport = build_transport(config)?;
    match transport.test_connection() {
        Ok(true) => Ok(()),
        Ok(false) => Err(Error::Send(
            "SMTP check failed: server rejected NOOP".to_string(),
        )),
        Err(err) => Err(map_smtp_error(&err, "check")),
    }
}

fn build_transport(config: &Config) -> Result<SmtpTransport> {
    let host = config.smtp_host();
    let tls_parameters = TlsParameters::new(host.to_string())
        .map_err(|err| Error::Send(format!("SMTP TLS setup failed: {err}")))?;
    let tls = if config.smtp_port() == 465 {
        Tls::Wrapper(tls_parameters)
    } else {
        Tls::Required(tls_parameters)
    };
    let builder = SmtpTransport::builder_dangerous(host)
        .port(config.smtp_port())
        .timeout(Some(config.timeout()))
        .credentials(Credentials::new(
            config.user().to_string(),
            config.password().to_string(),
        ))
        .tls(tls);
    Ok(builder.build())
}

fn map_smtp_error(err: &SmtpError, action: &str) -> Error {
    let is_auth = err.status().is_some_and(|code| u16::from(code) == 535)
        || err
            .to_string()
            .to_ascii_lowercase()
            .contains("authentication");
    if is_auth {
        return Error::Send(format!("SMTP authentication failed: {err}"));
    }
    Error::Send(format!("SMTP {action} failed: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;

    fn test_config() -> Config {
        crate::config::load_config(
            Some("/nonexistent/k0mail-creds.yml"),
            &[
                ("K0MAIL_USER".to_string(), "user@example.com".to_string()),
                ("K0MAIL_PASS".to_string(), "p".to_string()),
            ]
            .into_iter()
            .collect(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn build_message_sets_headers_and_attachment() {
        let dir = std::env::temp_dir()
            .join(format!("k0mail-send-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let attachment = dir.join("file.txt");
        std::fs::write(&attachment, b"attachment content").unwrap();
        let params = SendParams {
            to: vec!["a@example.com".to_string()],
            cc: vec!["b@example.com".to_string()],
            bcc: vec!["c@example.com".to_string()],
            subject: "test".to_string(),
            body: "hello".to_string(),
            attachments: vec![attachment.to_string_lossy().into_owned()],
            in_reply_to: "<orig@example.com>".to_string(),
            references: "<orig@example.com>".to_string(),
            ..SendParams::default()
        };
        let built = build_message(&test_config(), &params, true).unwrap();
        assert_eq!(built.sender.email.to_string(), "user@example.com");
        assert_eq!(
            built
                .recipients
                .iter()
                .map(|mailbox| mailbox.email.to_string())
                .collect::<Vec<String>>(),
            vec![
                "a@example.com".to_string(),
                "b@example.com".to_string(),
                "c@example.com".to_string()
            ]
        );
        let formatted = String::from_utf8(built.message.formatted()).unwrap();
        assert!(formatted.contains("Subject: test"));
        assert!(formatted.contains("Bcc: c@example.com"));
        assert!(formatted.contains("In-Reply-To: <orig@example.com>"));
        assert!(formatted.contains("Content-Disposition: attachment"));
        assert!(formatted.contains("file.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_message_requires_recipient() {
        let params = SendParams {
            body: "x".to_string(),
            ..SendParams::default()
        };
        assert!(build_message(&test_config(), &params, true).is_err());
    }

    #[test]
    fn config_from_overrides_user_sender() {
        let config = load_config(
            Some("/nonexistent/k0mail-from-creds.yml"),
            &[
                ("K0MAIL_USER".to_string(), "user@example.com".to_string()),
                ("K0MAIL_PASS".to_string(), "p".to_string()),
                ("K0MAIL_FROM".to_string(), "k0akuma@waifu.club".to_string()),
            ]
            .into_iter()
            .collect::<std::collections::BTreeMap<String, String>>(),
            None,
        )
        .unwrap();
        assert_eq!(config.from(), Some("k0akuma@waifu.club"));
        let params = SendParams {
            to: vec!["a@example.com".to_string()],
            subject: "test".to_string(),
            body: "hello".to_string(),
            ..SendParams::default()
        };
        let built = build_message(&config, &params, false).unwrap();
        assert_eq!(built.sender.email.to_string(), "k0akuma@waifu.club");
        let params = SendParams {
            from: Some("other@example.com".to_string()),
            ..params
        };
        let built = build_message(&config, &params, false).unwrap();
        assert_eq!(built.sender.email.to_string(), "other@example.com");
    }

    #[test]
    fn format_response_joins_message_lines() {
        use lettre::transport::smtp::response::{
            Category, Code, Detail, Severity,
        };

        let code = Code::new(
            Severity::PositiveCompletion,
            Category::MailSystem,
            Detail::Zero,
        );
        let queued =
            Response::new(code, vec!["2.0.0 Ok: queued as ABC123".to_string()]);
        assert_eq!(format_response(&queued), "250 2.0.0 Ok: queued as ABC123");
        let empty = Response::new(code, Vec::new());
        assert_eq!(format_response(&empty), "250");
        let multi = Response::new(
            code,
            vec!["first".to_string(), "second".to_string()],
        );
        assert_eq!(format_response(&multi), "250 first second");
    }

    #[test]
    fn build_message_missing_attachment_fails() {
        let params = SendParams {
            to: vec!["a@example.com".to_string()],
            body: "x".to_string(),
            attachments: vec!["/nonexistent/file".to_string()],
            ..SendParams::default()
        };
        assert!(build_message(&test_config(), &params, true).is_err());
    }
}
