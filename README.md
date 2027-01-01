# k0mail

A small command-line mail client that reads, searches, and fetches mail over
IMAP and sends mail over SMTP. It is written in Rust, uses TLS for every
connection, and opens one connection per operation.

## Build from source

Rust 1.98 or newer (edition 2024) is required.

```sh
git clone https://github.com/0xK0a/k0mail.git
cd k0mail
cargo build --release
install -m 755 target/release/k0mail ~/.local/bin/k0mail
```

Run `cargo test` for the unit tests. They cover credential parsing, IMAP
protocol helpers, MIME rendering, attachment saving, message composition, and
CLI parsing, without opening a network connection.

## Usage

Global flags work before or after a subcommand: `--creds PATH` (default
`~/.config/k0mail/credentials.yml`), `--timeout SECONDS` (default 30),
`--version`, `-h`.

### check

Verify IMAP and SMTP logins and show INBOX counts.

```sh
k0mail check
k0mail check --json
```

### folders

List mailboxes with their IMAP flags.

```sh
k0mail folders
k0mail folders --json
```

### list

List the newest messages in a mailbox (default INBOX, limit 20, `0` means all).

```sh
k0mail list
k0mail list --unread --limit 50
k0mail list --mailbox Junk --json
```

### search

Run an IMAP search with optional text, header, date, and unread filters. The
default limit is 50; `0` returns all matches.

```sh
k0mail search "invoice"
k0mail search --from alice@ --since 2026-12-01
k0mail search --subject "test" --unread
k0mail search --to bob@ --body "meeting" --before 2027-01-01 -n 100
```

### read

Print a message by UID, including headers, attachment list, and the plain text
body (or HTML converted to text).

```sh
k0mail read 1
k0mail read 1 --raw                  # original RFC 822 source
k0mail read 1 --json
k0mail read 1 --mark-seen
k0mail read 1 --save-attachments /tmp/mail-att
```

Reading uses `EXAMINE` and `BODY.PEEK[...]`, so messages stay unread unless
`--mark-seen` is passed. Attachment names are reduced to safe basenames and
collisions get numeric suffixes.

### move

Move a message to another mailbox (default destination: Trash).

```sh
k0mail move 20                      # move UID 20 from INBOX to Trash
k0mail move 20 --to Archive         # move to another mailbox
k0mail move 20 --delete             # move, then delete it in the destination
```

Moves use IMAP `MOVE` when the server supports it, falling back to copy plus
delete with expunge otherwise. `--delete` finds the message in the destination
by Message-ID and expunges it there, so it is gone for good.

### send

Compose and send a message over SMTPS or STARTTLS.

```sh
k0mail send --to you@example.com --subject "hi" --body "hello"
k0mail send --to a@example.com --cc b@example.com \
    --subject "files" --body-file msg.txt --attach report.pdf --attach pic.png
echo "piped body" | k0mail send --to you@example.com --subject "piped"
k0mail send --to you@example.com --subject "test" --body "hi" --dry-run
k0mail send --to you@example.com --subject "test" --body "hi" --save-sent
```

On success it prints the server's reply after `SMTP response:`, including the
queue id when the server returns one. `--body-file -` reads the body from
stdin. `--html` sends the body as HTML.
`--from ADDR` overrides the sender and `--reply-to ADDR` sets Reply-To.
`--reply-to-uid UID` reads the original message (from `--mailbox`, default
INBOX) and fills in To, Subject, In-Reply-To, and References unless you
provide them. `--dry-run` prints the built message without connecting to
SMTP.

`--save-sent` appends a copy to the Sent mailbox over IMAP. If the account has
no Sent mailbox, the flag prints a warning and skips the copy instead of
failing after the message was sent.

## Credentials and configuration

Credentials live in `~/.config/k0mail/credentials.yml` (mode `600`):

```yaml
user: user@example.com
pass: your-password
# optional sender address for sent mail (defaults to `user`)
from: me@example.net
# optional overrides
imap_host: imap.example.com
imap_port: 993
smtp_host: smtp.example.com
smtp_port: 465
```

The parser is deliberately simple: flat `key: value` lines, full-line `#`
comments ignored, inline `#` kept as part of the value, and matching outer
quotes stripped. Environment variables override the file:

| Variable | Meaning |
|---|---|
| `K0MAIL_CREDS_FILE` | credentials YAML path |
| `K0MAIL_USER` | override `user` |
| `K0MAIL_PASS` | override `pass` |
| `K0MAIL_FROM` | override `from` (default sender address) |
| `K0MAIL_IMAP_HOST` / `K0MAIL_IMAP_PORT` | IMAP host and port (default 993) |
| `K0MAIL_SMTP_HOST` / `K0MAIL_SMTP_PORT` | SMTP host and port (default 465) |
| `K0MAIL_TIMEOUT` | network timeout in seconds |

If both `K0MAIL_USER` and `K0MAIL_PASS` are set, the credentials file is
optional. The password is never printed in logs, errors, or JSON output.

SMTP uses implicit TLS on port 465 and STARTTLS on other ports such as 587.

## Server notes

These notes come from testing against cock.li-style mail hosts and apply to
servers built from the same common stack (Dovecot IMAP, Postfix SMTP):

- **Username:** use the full email address. Local-part-only usernames fail on
  IMAP, POP3, and SMTP. Double-check for typos in the domain or local part:
  authentication failures look identical to a wrong password.
- **IMAP:** port 993 with implicit TLS works using `LOGIN` with the full
  address, and `AUTHENTICATE PLAIN` with SASL-IR also works.
- **SMTP:** port 465 with implicit TLS and port 587 with STARTTLS both work.
  Both advertise `AUTH PLAIN LOGIN`.
- **POP3:** port 995 with TLS works with the same address and password.
- **Password characters:** passwords may contain `!`, `#`, and `%`. The YAML
  parser keeps inline `#` in values, and no extra escaping is needed for IMAP
  `LOGIN`, `AUTHENTICATE PLAIN`, or SMTP auth.
- **Webmail:** the web frontend speaks IMAP, SMTP, and ManageSieve over
  WebSockets using binary frames. There is no separate webmail login or app
  password; it uses the same IMAP `LOGIN`, so the full address is required
  there too.
- **Rate limiting:** repeated failed SMTP authentication can trigger
  `421 4.7.0 ... too many errors`. k0mail opens one clean connection per
  operation.
- **Hosts:** the client-facing host serves IMAP, POP3, and SMTP; MX hosts are
  inbound only.
- **IPv6:** IPv6 connectivity may be unavailable, so connecting over IPv4 is
  supported.

| Service | TLS | STARTTLS |
|---|---|---|
| IMAP | `993` | `143` |
| POP3 | `995` | `110` |
| SMTP submission | `465` | `587` |
| MX (inbound only) | - | `25`/`587` |

## License

MIT. See [LICENSE](LICENSE).
