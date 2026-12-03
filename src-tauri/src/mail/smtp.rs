//! SECURITY-RELEVANT: SMTP TLS setup lives here. Strict certificate
//! validation via lettre's native-tls defaults — never disable it.

use std::time::Duration;

use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism, DEFAULT_MECHANISMS};
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

use crate::auth::Credential;
use crate::error::AppError;
use crate::mail::rsvp::Answer;
use crate::models::{AttachmentRef, OutgoingMessage};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
// why: a send uploads the whole message after connecting, so it gets more
// headroom than the plain connection check.
const SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// Port 465 speaks TLS from the first byte (SMTPS); everything else starts
/// plain and upgrades via STARTTLS before any credentials are sent.
pub fn uses_implicit_tls(port: u16) -> bool {
    port == 465
}

/// Authenticated TLS transport to the account's SMTP server — the single
/// construction path for both the connection check and real sends.
fn transport(
    host: &str,
    port: u16,
    username: &str,
    credential: &Credential,
) -> Result<AsyncSmtpTransport<Tokio1Executor>, AppError> {
    let builder = if uses_implicit_tls(port) {
        AsyncSmtpTransport::<Tokio1Executor>::relay(host)
    } else {
        AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)
    }
    .map_err(|e| AppError::Smtp(e.to_string()))?;

    let secret = match credential {
        Credential::Password(password) => password,
        Credential::AccessToken(token) => token,
    };
    Ok(builder
        .port(port)
        .credentials(Credentials::new(username.to_string(), secret.clone()))
        .authentication(mechanisms(credential))
        .build())
}

/// SASL mechanisms offered for a credential. An access token is only
/// meaningful to XOAUTH2 — offering PLAIN too would send it as a password.
fn mechanisms(credential: &Credential) -> Vec<Mechanism> {
    match credential {
        Credential::Password(_) => DEFAULT_MECHANISMS.to_vec(),
        Credential::AccessToken(_) => vec![Mechanism::Xoauth2],
    }
}

/// Whether this SMTP server stores its own copy of every sent message.
/// Gmail does (any authenticated send lands in "Sent Mail" server-side), so
/// appending our own copy would duplicate it there.
pub fn server_saves_sent_copy(smtp_host: &str) -> bool {
    let host = smtp_host.to_ascii_lowercase();
    host == "gmail.com"
        || host.ends_with(".gmail.com")
        || host == "googlemail.com"
        || host.ends_with(".googlemail.com")
}

/// Most providers cap incoming messages around 25 MB; failing above that
/// locally beats an opaque server rejection after the upload.
const MAX_ATTACHMENT_TOTAL: usize = 25 * 1024 * 1024;

/// Reject attachment payloads the receiving server would bounce anyway.
/// pub(crate): the draft path enforces the same budget before an APPEND.
pub(crate) fn ensure_attachment_budget(total: usize) -> Result<(), AppError> {
    if total > MAX_ATTACHMENT_TOTAL {
        return Err(AppError::Smtp(
            "attachments exceed the 25 MB limit".to_string(),
        ));
    }
    Ok(())
}

/// Parse one comma-separated address list; empty input is an empty list.
// why not `list.parse::<Mailboxes>()`: a reply prefills recipients from the
// displayed header, where a display name may carry an unquoted comma
// ("Obchod, Gavaplast s.r.o. <o@x>") — the strict RFC parser reads that as
// two mailboxes and rejects the send. Split with the compose window's own
// heuristic instead, then let lettre encode each name safely.
fn parse_recipients(list: &str, field: &str) -> Result<Vec<Mailbox>, AppError> {
    crate::mail::recipients::split(list)
        .into_iter()
        .map(|piece| {
            parse_mailbox(&piece)
                .map_err(|e| AppError::Smtp(format!("invalid {field} recipient: {e}")))
        })
        .collect()
}

/// One typed recipient: `Name <addr>` splits into display name + address —
/// `Mailbox::new` then RFC-2047-encodes any specials in the name, so it can
/// never corrupt the header. Anything else must parse as a bare mailbox.
fn parse_mailbox(piece: &str) -> Result<Mailbox, lettre::address::AddressError> {
    if let Some((name, rest)) = piece.rsplit_once('<') {
        if let Some(addr) = rest.strip_suffix('>') {
            let address: Address = addr.trim().parse()?;
            let name = name.trim().trim_matches('"').trim();
            let mailbox = Mailbox::new((!name.is_empty()).then(|| name.to_string()), address);
            return Ok(mailbox);
        }
    }
    piece.parse()
}

/// Build the MIME message for an outgoing mail. `to`/`cc`/`bcc` accept
/// comma-separated recipient lists. A draft with an HTML body goes out as
/// multipart/alternative (plain text + HTML); otherwise plain text only.
// why async: attachment bytes will be read from disk here — file I/O must
// not block the runtime, so the signature is async ahead of that change.
pub async fn build_message(
    from_name: &str,
    from_email: &str,
    outgoing: &OutgoingMessage,
) -> Result<Message, AppError> {
    let from = sender_mailbox(from_name, from_email)?;
    let to = parse_recipients(&outgoing.to, "to")?;
    if to.is_empty() {
        return Err(AppError::Smtp("no recipient given".to_string()));
    }

    let mut builder = Message::builder().from(from).subject(&outgoing.subject);
    // why: .to()/.cc()/.bcc() append to their header on every call —
    // lettre's way of setting multiple recipients without hand-building
    // the header.
    for recipient in to {
        builder = builder.to(recipient);
    }
    for recipient in parse_recipients(&outgoing.cc, "cc")? {
        builder = builder.cc(recipient);
    }
    // SECURITY: no .keep_bcc() here. lettre derives the SMTP envelope
    // (RCPT TO) from all recipients, then strips the Bcc header from the
    // formatted bytes — so hidden recipients get the mail but are never
    // named in what other recipients (or the Sent copy) see.
    for recipient in parse_recipients(&outgoing.bcc, "bcc")? {
        builder = builder.bcc(recipient);
    }

    // Threading: ids are stored bracket-less; lettre writes these header
    // values verbatim, so the RFC 5322 angle brackets go on here.
    if let Some(parent) = outgoing
        .in_reply_to
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        builder = builder.in_reply_to(format!("<{parent}>"));
    }
    let references = outgoing
        .references
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(|id| format!("<{id}>"))
        .collect::<Vec<_>>()
        .join(" ");
    if !references.is_empty() {
        builder = builder.references(references);
    }

    // why filter on trim: an editor that was opened but left empty may emit
    // a stray blank string upstream — that must not force a pointless
    // multipart body.
    let html = outgoing
        .body_html
        .as_deref()
        .filter(|h| !h.trim().is_empty());

    if outgoing.attachments.is_empty() {
        return match html {
            Some(html) => builder.multipart(MultiPart::alternative_plain_html(
                outgoing.body.clone(),
                html.to_string(),
            )),
            None => builder
                .header(ContentType::TEXT_PLAIN)
                .body(outgoing.body.clone()),
        }
        .map_err(|e| AppError::Smtp(e.to_string()));
    }

    // multipart/mixed: the typed text first, then one part per file. An HTML
    // draft nests its plain+HTML pair as multipart/alternative inside.
    let mut parts = match html {
        Some(html) => MultiPart::mixed().multipart(MultiPart::alternative_plain_html(
            outgoing.body.clone(),
            html.to_string(),
        )),
        None => MultiPart::mixed().singlepart(SinglePart::plain(outgoing.body.clone())),
    };
    let mut total = 0usize;
    for attachment in &outgoing.attachments {
        parts = parts.singlepart(load_attachment(attachment, &mut total).await?);
    }
    builder
        .multipart(parts)
        .map_err(|e| AppError::Smtp(e.to_string()))
}

/// The mail carrying an invite answer (iMIP, RFC 6047): a line for a person
/// and the calendar part the organizer's calendar acts on, to the organizer
/// alone. `in_reply_to` is the invite's Message-ID, empty when it had none.
pub fn build_invite_reply(
    from_name: &str,
    from_email: &str,
    organizer: &str,
    in_reply_to: &str,
    answer: &Answer,
) -> Result<Message, AppError> {
    let organizer: Address = organizer
        .parse()
        .map_err(|e| AppError::Smtp(format!("invalid organizer address: {e}")))?;
    let mut builder = Message::builder()
        .from(sender_mailbox(from_name, from_email)?)
        .to(Mailbox::new(None, organizer))
        .subject(&answer.subject);
    if !in_reply_to.is_empty() {
        builder = builder.in_reply_to(format!("<{in_reply_to}>"));
    }
    let calendar = ContentType::parse("text/calendar; method=REPLY; charset=UTF-8")
        .map_err(|e| AppError::Smtp(e.to_string()))?;
    builder
        .multipart(
            MultiPart::alternative()
                .singlepart(SinglePart::plain(answer.text.clone()))
                .singlepart(
                    SinglePart::builder()
                        .header(calendar)
                        .body(answer.ics.clone()),
                ),
        )
        .map_err(|e| AppError::Smtp(e.to_string()))
}

fn sender_mailbox(name: &str, email: &str) -> Result<Mailbox, AppError> {
    let address: Address = email
        .parse()
        .map_err(|e| AppError::Smtp(format!("invalid from address: {e}")))?;
    // why Mailbox::new, not parsing "Name <addr>": a display name containing
    // commas or quotes must never corrupt the header — lettre encodes it.
    let name = name.trim();
    Ok(Mailbox::new(
        (!name.is_empty()).then(|| name.to_string()),
        address,
    ))
}

/// Read one attachment from disk into a MIME part, keeping the running
/// size total honest against the budget.
async fn load_attachment(
    attachment: &AttachmentRef,
    total: &mut usize,
) -> Result<SinglePart, AppError> {
    let bytes = tokio::fs::read(&attachment.path)
        .await
        .map_err(|e| AppError::Smtp(format!("cannot read attachment {}: {e}", attachment.name)))?;
    *total += bytes.len();
    ensure_attachment_budget(*total)?;
    // why guess from `name`, not `path`: the recipient only ever sees the
    // filename, so the advertised type must match what they can see.
    let mime = mime_guess::from_path(&attachment.name).first_or_octet_stream();
    let content_type = ContentType::parse(mime.essence_str())
        .map_err(|e| AppError::Smtp(format!("bad content type for {}: {e}", attachment.name)))?;
    Ok(Attachment::new(attachment.name.clone()).body(bytes, content_type))
}

/// Send one built message through the account's SMTP server.
pub async fn send(
    host: &str,
    port: u16,
    username: &str,
    credential: &Credential,
    message: Message,
) -> Result<(), AppError> {
    let transport = transport(host, port, username, credential)?;
    tokio::time::timeout(SEND_TIMEOUT, transport.send(message))
        .await
        .map_err(|_| AppError::Smtp(format!("sending via {host}:{port} timed out")))?
        .map_err(|e| AppError::Smtp(e.to_string()))?;
    Ok(())
}

/// Connection check for the add-account flow: connect, TLS, EHLO, AUTH, NOOP.
pub async fn verify(
    host: &str,
    port: u16,
    username: &str,
    credential: &Credential,
) -> Result<(), AppError> {
    let transport = transport(host, port, username, credential)?;

    // why: test_connection authenticates while establishing the pooled
    // connection, so bad credentials fail here — exactly what Verify & Save
    // wants. The timeout guards against black-holed servers.
    let healthy = tokio::time::timeout(CONNECT_TIMEOUT, transport.test_connection())
        .await
        .map_err(|_| AppError::Smtp(format!("connection to {host}:{port} timed out")))?
        .map_err(|e| AppError::Smtp(e.to_string()))?;
    if healthy {
        Ok(())
    } else {
        Err(AppError::Smtp(
            "server refused the connection test".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_offer_lettres_default_mechanisms() {
        let password = Credential::Password("heslo".to_string());
        assert_eq!(mechanisms(&password), DEFAULT_MECHANISMS.to_vec());
    }

    #[test]
    fn access_tokens_authenticate_with_xoauth2_only() {
        let token = Credential::AccessToken("ya29.token".to_string());
        assert_eq!(mechanisms(&token), vec![Mechanism::Xoauth2]);
    }

    #[test]
    fn port_465_is_implicit_tls() {
        assert!(uses_implicit_tls(465));
    }

    #[test]
    fn submission_ports_use_starttls() {
        assert!(!uses_implicit_tls(587));
        assert!(!uses_implicit_tls(25));
    }

    #[test]
    fn gmail_hosts_save_their_own_sent_copy() {
        assert!(server_saves_sent_copy("smtp.gmail.com"));
        assert!(server_saves_sent_copy("SMTP.Gmail.com"));
        assert!(server_saves_sent_copy("smtp.googlemail.com"));
    }

    #[test]
    fn other_hosts_need_an_explicit_sent_copy() {
        assert!(!server_saves_sent_copy("smtp.example.com"));
        assert!(!server_saves_sent_copy("smtp.mail.me.com"));
        // A lookalike suffix must not match.
        assert!(!server_saves_sent_copy("smtp.notgmail.com"));
    }

    fn outgoing(to: &str) -> OutgoingMessage {
        OutgoingMessage {
            account_id: 1,
            alias_id: None,
            to: to.to_string(),
            cc: String::new(),
            bcc: String::new(),
            subject: "Hello".to_string(),
            body: "Hi there".to_string(),
            body_html: None,
            attachments: Vec::new(),
            draft_message_id: None,
            in_reply_to: None,
            references: None,
            quote: None,
        }
    }

    /// Write a unique temp file and return an AttachmentRef pointing at it.
    fn temp_attachment(name: &str, contents: &[u8]) -> AttachmentRef {
        let path = std::env::temp_dir().join(format!("flit-smtp-test-{name}"));
        std::fs::write(&path, contents).unwrap();
        AttachmentRef {
            path: path.to_string_lossy().into_owned(),
            name: name.to_string(),
        }
    }

    #[tokio::test]
    async fn html_body_becomes_multipart_alternative() {
        let mut out = outgoing("alice@example.com");
        out.body_html = Some("<p>Hi <b>there</b></p>".to_string());

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("text/plain"));
        assert!(raw.contains("text/html"));
        // Both renderings travel in the same message.
        assert!(raw.contains("Hi there"));
        assert!(raw.contains("<p>Hi <b>there</b></p>"));
    }

    #[tokio::test]
    async fn html_with_attachments_nests_alternative_inside_mixed() {
        let mut out = outgoing("alice@example.com");
        out.body_html = Some("<p>Hi <b>there</b></p>".to_string());
        out.attachments = vec![temp_attachment("note.txt", b"hello")];

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("<p>Hi <b>there</b></p>"));
        assert!(raw.contains("Hi there"));
        assert!(raw.contains("Content-Disposition: attachment; filename=\"note.txt\""));
    }

    #[tokio::test]
    async fn blank_html_body_stays_plain_text() {
        let mut out = outgoing("alice@example.com");
        out.body_html = Some("   ".to_string());

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(!raw.contains("multipart/alternative"));
        assert!(raw.contains("Hi there"));
    }

    #[tokio::test]
    async fn builds_a_plain_text_message() {
        let message = build_message("", "domco@example.com", &outgoing("alice@example.com"))
            .await
            .unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("From: domco@example.com"));
        assert!(raw.contains("To: alice@example.com"));
        assert!(raw.contains("Subject: Hello"));
        assert!(raw.contains("Hi there"));
    }

    #[test]
    fn an_invite_answer_is_a_line_of_text_and_a_calendar_reply() {
        let answer = Answer {
            subject: "Accepted: Budget".to_string(),
            text: "Me has accepted this invitation.".to_string(),
            ics: "BEGIN:VCALENDAR\r\nMETHOD:REPLY\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:1\r\n\
                  END:VEVENT\r\nEND:VCALENDAR\r\n"
                .to_string(),
        };
        let build = |in_reply_to| {
            build_invite_reply(
                "Me",
                "me@example.org",
                "boss@example.com",
                in_reply_to,
                &answer,
            )
            .unwrap()
        };

        let message = build("invite@example.com");

        let to: Vec<String> = message
            .envelope()
            .to()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(to, ["boss@example.com"]);
        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("<me@example.org>"), "{raw}");
        assert!(raw.contains("Subject: Accepted: Budget"), "{raw}");
        assert!(raw.contains("In-Reply-To: <invite@example.com>"), "{raw}");
        assert!(raw.contains("multipart/alternative"), "{raw}");
        assert!(
            raw.contains("Content-Type: text/calendar; method=REPLY; charset=utf-8"),
            "{raw}"
        );
        // Read back the way a receiving client would.
        let read = crate::mail::parse::parse_body(raw.as_bytes());
        assert_eq!(
            read.text.as_deref().map(str::trim),
            Some("Me has accepted this invitation.")
        );
        let invite = crate::mail::invite::parse(&read.calendar.unwrap()).unwrap();
        assert_eq!(invite.method, crate::models::InviteMethod::Reply);

        let unthreaded = String::from_utf8(build("").formatted()).unwrap();
        assert!(!unthreaded.contains("In-Reply-To:"), "{unthreaded}");
    }

    #[tokio::test]
    async fn replies_carry_threading_headers() {
        let mut out = outgoing("alice@example.com");
        out.in_reply_to = Some("parent@example.com".to_string());
        out.references = Some("root@example.com parent@example.com".to_string());

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("In-Reply-To: <parent@example.com>"));
        assert!(raw.contains("References: <root@example.com> <parent@example.com>"));
    }

    #[tokio::test]
    async fn fresh_mail_has_no_threading_headers() {
        let message = build_message("", "domco@example.com", &outgoing("alice@example.com"))
            .await
            .unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(!raw.contains("In-Reply-To:"));
        assert!(!raw.contains("References:"));
    }

    #[tokio::test]
    async fn from_header_carries_the_display_name() {
        let message = build_message(
            "Dominik Mery",
            "domco@example.com",
            &outgoing("a@example.com"),
        )
        .await
        .unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("From: \"Dominik Mery\" <domco@example.com>"));
    }

    #[tokio::test]
    async fn encodes_a_display_name_with_a_comma() {
        let message = build_message(
            "Mery, Dominik",
            "domco@example.com",
            &outgoing("a@example.com"),
        )
        .await
        .unwrap();

        // why: lettre RFC-2047-encodes names with specials — a raw comma
        // must never reach the header, where it would read as a second
        // (empty) sender.
        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(!raw.contains("Mery, Dominik"));
        assert!(raw.contains("From: =?utf-8?b?"));
        assert!(raw.contains("<domco@example.com>"));
    }

    #[tokio::test]
    async fn accepts_a_comma_separated_recipient_list() {
        let message = build_message(
            "",
            "domco@example.com",
            &outgoing("alice@example.com, Bob <bob@example.com>"),
        )
        .await
        .unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("alice@example.com"));
        assert!(raw.contains("bob@example.com"));
    }

    #[tokio::test]
    async fn accepts_a_recipient_display_name_with_a_comma() {
        // A reply prefills To from the displayed header, where a legal-name
        // sender reads "Obchod, Gavaplast s.r.o. <obchod@gavaplast.sk>" —
        // the comma must not split it into two (invalid) recipients.
        let message = build_message(
            "",
            "domco@example.com",
            &outgoing("Obchod, Gavaplast s.r.o. <obchod@gavaplast.sk>, bob@example.com"),
        )
        .await
        .unwrap();

        let envelope: Vec<String> = message
            .envelope()
            .to()
            .iter()
            .map(|a| a.to_string())
            .collect();
        assert_eq!(envelope, vec!["obchod@gavaplast.sk", "bob@example.com"]);
        let raw = String::from_utf8(message.formatted()).unwrap();
        // The comma-bearing name travels RFC-2047-encoded, never raw —
        // raw it would read as an extra empty recipient on the wire.
        assert!(!raw.contains("Obchod, Gavaplast"));
        assert!(raw.contains("<obchod@gavaplast.sk>"));
    }

    #[tokio::test]
    async fn strips_quotes_around_a_quoted_display_name() {
        let message = build_message(
            "",
            "domco@example.com",
            &outgoing("\"Novák, Ján\" <jan@example.com>"),
        )
        .await
        .unwrap();

        let envelope: Vec<String> = message
            .envelope()
            .to()
            .iter()
            .map(|a| a.to_string())
            .collect();
        assert_eq!(envelope, vec!["jan@example.com"]);
    }

    #[tokio::test]
    async fn cc_recipients_land_in_the_cc_header() {
        let mut out = outgoing("alice@example.com");
        out.cc = "Carol <carol@example.com>, dan@example.com".to_string();

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("Cc:"));
        assert!(raw.contains("carol@example.com"));
        assert!(raw.contains("dan@example.com"));
    }

    #[tokio::test]
    async fn bcc_reaches_the_envelope_but_never_the_headers() {
        let mut out = outgoing("alice@example.com");
        out.bcc = "hidden@example.com".to_string();

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        // The transmitted bytes (also the Sent copy) must not name the
        // hidden recipient anywhere.
        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(!raw.contains("hidden@example.com"));
        // …but SMTP must still deliver to them via RCPT TO.
        let envelope: Vec<String> = message
            .envelope()
            .to()
            .iter()
            .map(|a| a.to_string())
            .collect();
        assert!(envelope.contains(&"hidden@example.com".to_string()));
        assert!(envelope.contains(&"alice@example.com".to_string()));
    }

    #[tokio::test]
    async fn plain_messages_stay_single_part() {
        let message = build_message("", "domco@example.com", &outgoing("alice@example.com"))
            .await
            .unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(!raw.contains("multipart/mixed"));
    }

    #[tokio::test]
    async fn attachments_produce_a_multipart_mixed_message() {
        // Non-ASCII bytes force lettre's encoder to base64, so the exact
        // transported form is predictable.
        let contents: &[u8] = b"%PDF-1.4\x00\xff binary";
        let mut out = outgoing("alice@example.com");
        out.attachments = vec![temp_attachment("report.pdf", contents)];

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("multipart/mixed"));
        assert!(raw.contains("Content-Disposition: attachment; filename=\"report.pdf\""));
        assert!(raw.contains("application/pdf"));
        // The typed text still travels alongside the attachment…
        assert!(raw.contains("Hi there"));
        // …and the file bytes go out base64-encoded.
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(contents);
        assert!(raw.contains(&encoded));
    }

    #[tokio::test]
    async fn unknown_extensions_fall_back_to_octet_stream() {
        let mut out = outgoing("alice@example.com");
        out.attachments = vec![temp_attachment("data.flitblob", b"\x00\x01\x02")];

        let message = build_message("", "domco@example.com", &out).await.unwrap();

        let raw = String::from_utf8(message.formatted()).unwrap();
        assert!(raw.contains("application/octet-stream"));
    }

    #[tokio::test]
    async fn missing_attachment_file_fails_the_build() {
        let mut out = outgoing("alice@example.com");
        out.attachments = vec![AttachmentRef {
            path: "/nonexistent/flit/gone.txt".to_string(),
            name: "gone.txt".to_string(),
        }];

        let err = build_message("", "domco@example.com", &out)
            .await
            .unwrap_err();

        assert!(err.to_string().contains("gone.txt"));
    }

    #[test]
    fn attachment_budget_has_a_hard_ceiling() {
        assert!(ensure_attachment_budget(MAX_ATTACHMENT_TOTAL).is_ok());
        assert!(ensure_attachment_budget(MAX_ATTACHMENT_TOTAL + 1).is_err());
    }

    #[tokio::test]
    async fn rejects_an_invalid_cc_or_bcc() {
        let mut out = outgoing("alice@example.com");
        out.cc = "not-an-address".to_string();
        assert!(build_message("", "domco@example.com", &out)
            .await
            .unwrap_err()
            .to_string()
            .contains("cc"));

        let mut out = outgoing("alice@example.com");
        out.bcc = "also bad".to_string();
        assert!(build_message("", "domco@example.com", &out)
            .await
            .unwrap_err()
            .to_string()
            .contains("bcc"));
    }

    #[tokio::test]
    async fn rejects_an_invalid_recipient() {
        let err = build_message("", "domco@example.com", &outgoing("not-an-address"))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("recipient"));
    }

    #[tokio::test]
    async fn rejects_an_empty_recipient_list() {
        let err = build_message("", "domco@example.com", &outgoing("   "))
            .await
            .unwrap_err();

        assert!(err.to_string().contains("recipient"));
    }
}
