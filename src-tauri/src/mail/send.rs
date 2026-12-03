//! Sending: the undo queue, Send Later, and the one SMTP delivery path both
//! end in. Progress goes out as the send-* events the main window renders
//! as outbox badges; a failed send reopens its draft, never loses it.

use sqlx::SqlitePool;
use tauri::{AppHandle, Emitter, Manager};

use crate::auth::Credential;
use crate::clock::now_epoch;
use crate::error::AppError;
use crate::mail::rsvp::PendingReply;
use crate::models::{Account, InviteResponse, OutgoingMessage};
use crate::state::AppState;
use crate::windows::open_compose_window;
use crate::{mail, storage};

// note: there is deliberately no direct send command — every outgoing
// message goes through the undoable queue below.

/// How long a queued message can still be undone before it really sends.
const UNDO_WINDOW: std::time::Duration = std::time::Duration::from_secs(8);

/// One id sequence for every send-* badge event, whichever path emits it
/// (undo queue, scheduler) — the outbox keys badges by this id.
static SEND_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Payload of the send-queued / send-finished / send-undone events the main
/// window renders as outbox badges.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct SendEvent {
    id: u64,
    subject: String,
    error: Option<String>,
    /// Length of the undo window in milliseconds — drives the countdown
    /// donut in the badge. Only meaningful on send-queued; 0 elsewhere.
    undo_ms: u64,
}

/// Park a composed message for its undo window, then send it. Returns as
/// soon as the message is queued; progress is broadcast as events.
pub async fn queue_send(
    app: &AppHandle,
    state: &AppState,
    message: OutgoingMessage,
) -> Result<(), AppError> {
    // why: build the MIME now even though it is rebuilt at send time — an
    // invalid address must surface in the compose window immediately, not
    // as a failure badge eight seconds after the window closed.
    let (from_name, from_email) = storage::aliases::sender(&state.pool, &message).await?;
    mail::smtp::build_message(&from_name, &from_email, &message).await?;

    // why best effort: the contacts book is a convenience — a failed write
    // must never block or fail a send that already validated.
    if let Err(err) =
        storage::contacts::harvest_sent(&state.pool, &[&message.to, &message.cc, &message.bcc])
            .await
    {
        eprintln!("failed to record recipients as contacts: {err}");
    }

    let id = SEND_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let subject = message.subject.clone();
    state.park_send(id, message);
    app.emit(
        "send-queued",
        SendEvent {
            id,
            subject: subject.clone(),
            error: None,
            undo_ms: UNDO_WINDOW.as_millis() as u64,
        },
    )?;

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(UNDO_WINDOW).await;
        // why: take_send is the ownership handshake — None means undo won
        // the race and this message must never leave the machine.
        let Some(message) = app.state::<AppState>().take_send(id) else {
            return;
        };
        let error = deliver(&app, &message).await.err();
        if let Some(err) = &error {
            eprintln!("queued send {id} failed: {err}");
            // why: a failed send must never destroy mail — the draft comes
            // back as a fresh compose window while the badge shows the error.
            if let Err(reopen) = open_compose_window(&app, message).await {
                eprintln!("failed to reopen draft for send {id}: {reopen}");
            }
        }
        let _ = app.emit(
            "send-finished",
            SendEvent {
                id,
                subject,
                error: error.map(|e| e.to_string()),
                undo_ms: 0,
            },
        );
    });
    Ok(())
}

/// Work out the answer to a message's invite: from which identity, to whom
/// and saying what. All from the cache — the webview names only a message and
/// an answer, never an address.
async fn prepare_reply(
    pool: &SqlitePool,
    message_id: i64,
    response: InviteResponse,
    now: i64,
) -> Result<PendingReply, AppError> {
    let account_id = storage::messages::location(pool, message_id)
        .await?
        .account_id;
    let Some(ics) = storage::messages::calendar(pool, message_id).await? else {
        return Err(AppError::Invalid(
            "this message has no invitation".to_string(),
        ));
    };
    let cannot = || AppError::Invalid("this invitation cannot be answered".to_string());
    let own = storage::accounts::identities(pool, account_id).await?;
    let rsvp = mail::rsvp::target(&ics, &own).ok_or_else(cannot)?;

    // Answer as the identity that was invited.
    let account = storage::accounts::get(pool, account_id).await?;
    let (from_name, from_email) = if account.email.eq_ignore_ascii_case(&rsvp.attendee) {
        (account.name, account.email)
    } else {
        let alias = storage::aliases::find_by_email(pool, account_id, &rsvp.attendee)
            .await?
            .ok_or_else(cannot)?;
        (alias.name, alias.email)
    };
    let answer = mail::rsvp::answer(&ics, &rsvp, &from_name, response, now).ok_or_else(cannot)?;
    let in_reply_to = storage::messages::header(pool, message_id)
        .await?
        .message_id;
    // why build the mail now though it is rebuilt at send time: what cannot
    // be sent must fail on the click, not as a badge eight seconds later.
    mail::smtp::build_invite_reply(
        &from_name,
        &from_email,
        &rsvp.organizer,
        &in_reply_to,
        &answer,
    )?;
    Ok(PendingReply {
        account_id,
        from_name,
        from_email,
        in_reply_to,
        rsvp,
        response,
        answer,
    })
}

/// Answer a message's invite: the reply waits out the same undo window as a
/// composed mail, with the same badge events. Returns the id they carry.
pub async fn queue_invite_reply(
    app: &AppHandle,
    state: &AppState,
    message_id: i64,
    response: InviteResponse,
) -> Result<u64, AppError> {
    let reply = prepare_reply(&state.pool, message_id, response, now_epoch()).await?;
    let id = SEND_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let subject = reply.answer.subject.clone();
    let event = |id, error, undo_ms| SendEvent {
        id,
        subject: subject.clone(),
        error,
        undo_ms,
    };
    for replaced in state.park_reply(id, reply) {
        app.emit("send-undone", event(replaced, None, 0))?;
    }
    app.emit(
        "send-queued",
        event(id, None, UNDO_WINDOW.as_millis() as u64),
    )?;

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(UNDO_WINDOW).await;
        let state = app.state::<AppState>();
        // None: undone, or replaced by a later answer.
        let Some(reply) = state.take_reply(id) else {
            return;
        };
        let error = deliver_reply(&state, &reply).await.err();
        if let Some(err) = &error {
            eprintln!("invite answer {id} failed: {err}");
        }
        let _ = app.emit(
            "send-finished",
            SendEvent {
                id,
                subject: reply.answer.subject,
                error: error.map(|e| e.to_string()),
                undo_ms: 0,
            },
        );
    });
    Ok(id)
}

/// Send an invite answer and remember it.
async fn deliver_reply(state: &AppState, reply: &PendingReply) -> Result<(), AppError> {
    let account = storage::accounts::get(&state.pool, reply.account_id).await?;
    let mime = mail::smtp::build_invite_reply(
        &reply.from_name,
        &reply.from_email,
        &reply.rsvp.organizer,
        &reply.in_reply_to,
        &reply.answer,
    )?;
    transmit(state, &account, mime).await?;
    // why only after the send, and best effort: the card must not claim an
    // answer that never left, and one that did leave is no failed send.
    if let Err(err) =
        storage::invites::remember(&state.pool, reply.account_id, &reply.rsvp, reply.response).await
    {
        eprintln!("could not record an invite answer: {err}");
    }
    Ok(())
}

/// Cancel a queued send inside its undo window: a composed mail reopens in
/// a new compose window, an invite answer is simply dropped. A no-op when
/// the timer already fired — the badge will resolve to sent/failed on its
/// own.
pub async fn undo_send(app: &AppHandle, state: &AppState, id: u64) -> Result<(), AppError> {
    let subject = if let Some(draft) = state.take_send(id) {
        let subject = draft.subject.clone();
        open_compose_window(app, draft).await?;
        subject
    } else if let Some(reply) = state.take_reply(id) {
        reply.answer.subject
    } else {
        return Ok(());
    };
    app.emit(
        "send-undone",
        SendEvent {
            id,
            subject,
            error: None,
            undo_ms: 0,
        },
    )?;
    Ok(())
}

/// Park a composed message in SQLite until its delivery time ("Send Later").
/// Validation mirrors queue_send: problems must surface in the compose
/// window now, not as a failure badge when the time comes.
pub async fn schedule_send(
    app: &AppHandle,
    state: &AppState,
    message: OutgoingMessage,
    scheduled_at: i64,
) -> Result<(), AppError> {
    let (from_name, from_email) = storage::aliases::sender(&state.pool, &message).await?;
    mail::smtp::build_message(&from_name, &from_email, &message).await?;
    validate_scheduled_at(scheduled_at, now_epoch())?;
    storage::scheduled::insert(&state.pool, &message, scheduled_at).await?;
    // why: no payload — listeners (scheduled list in the sidebar) re-query
    // the DB, which is the single source of truth for parked messages.
    app.emit("scheduled-changed", ())?;
    Ok(())
}

/// "Send now" for one parked message (the catch-up dialog's confirm). The
/// take() is the claim — if the scheduler beat us to it, this is a no-op.
pub async fn send_scheduled_now(
    app: &AppHandle,
    state: &AppState,
    id: i64,
) -> Result<(), AppError> {
    let Some(message) = storage::scheduled::take(&state.pool, id).await? else {
        return Ok(());
    };
    app.emit("scheduled-changed", ())?;
    // why spawn: delivery talks to the SMTP server — the dialog gets its
    // answer now, progress arrives as the usual outbox badge events.
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        deliver_scheduled(&app, message.outgoing()).await;
    });
    Ok(())
}

/// Cancel one parked message: it leaves the schedule and reopens as a
/// compose window, so nothing the user wrote is ever destroyed.
pub async fn cancel_scheduled(app: &AppHandle, state: &AppState, id: i64) -> Result<(), AppError> {
    let Some(message) = storage::scheduled::take(&state.pool, id).await? else {
        return Ok(());
    };
    app.emit("scheduled-changed", ())?;
    open_compose_window(app, message.outgoing()).await?;
    Ok(())
}

/// A schedule time must be strictly in the future — "now" belongs to the
/// ordinary send button.
fn validate_scheduled_at(scheduled_at: i64, now: i64) -> Result<(), AppError> {
    if scheduled_at <= now {
        return Err(AppError::Invalid(
            "scheduled time is in the past".to_string(),
        ));
    }
    Ok(())
}

/// Deliver a message the scheduler claimed, with the same badge events and
/// failure recovery (reopen as a draft window) as the undo queue — minus the
/// undo window, which already passed when the user picked a time.
pub(crate) async fn deliver_scheduled(app: &AppHandle, message: OutgoingMessage) {
    let id = SEND_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let subject = message.subject.clone();
    let _ = app.emit(
        "send-queued",
        SendEvent {
            id,
            subject: subject.clone(),
            error: None,
            undo_ms: 0,
        },
    );
    let error = deliver(app, &message).await.err();
    if let Some(err) = &error {
        eprintln!("scheduled send {id} failed: {err}");
        // why: a failed send must never destroy mail — same contract as the
        // undo queue's failure path.
        if let Err(reopen) = open_compose_window(app, message).await {
            eprintln!("failed to reopen draft for scheduled send {id}: {reopen}");
        }
    }
    let _ = app.emit(
        "send-finished",
        SendEvent {
            id,
            subject,
            error: error.map(|e| e.to_string()),
            undo_ms: 0,
        },
    );
}

/// The one SMTP delivery path: account row → MIME → session cache → send.
async fn deliver(app: &AppHandle, message: &OutgoingMessage) -> Result<(), AppError> {
    let state = app.state::<AppState>();
    let state = &*state;
    let account = storage::accounts::get(&state.pool, message.account_id).await?;
    let (from_name, from_email) = storage::aliases::sender(&state.pool, message).await?;
    let mime = mail::smtp::build_message(&from_name, &from_email, message).await?;
    let credential = transmit(state, &account, mime).await?;
    // Same rule as for the Sent copy: a leftover draft is cosmetic, the
    // next save/sync can deal with it.
    if let Some(draft_id) = &message.draft_message_id {
        if let Err(err) =
            mail::drafts::delete_sent_draft(app, state, &account, &credential, draft_id).await
        {
            eprintln!("could not delete draft {draft_id} after send: {err}");
        }
    }
    Ok(())
}

/// Hand a built message to the account's SMTP server and keep a copy in
/// Sent. Returns the credential it used, for any follow-up IMAP work.
async fn transmit(
    state: &AppState,
    account: &Account,
    mime: lettre::Message,
) -> Result<Credential, AppError> {
    // why: the session cache reads the keychain at most once per account per
    // run; the credential never reaches events or logs.
    let credential = state.credential(account).await?;
    // why: formatted() consumes nothing but we need the raw bytes twice —
    // once for SMTP, once for the Sent-folder copy below.
    let raw = mime.formatted();
    mail::smtp::send(
        &account.smtp_host,
        account.smtp_port,
        &account.username,
        &credential,
        mime,
    )
    .await?;
    // why: best effort — the mail already left the machine, so a failed
    // Sent copy must never surface as a failed send (or reopen the draft).
    if let Err(err) = save_sent_copy(state, account, &credential, &raw).await {
        eprintln!("sent copy for account {} failed: {err}", account.id);
    }
    Ok(credential)
}

/// Mirror a delivered message into the account's IMAP Sent folder so other
/// clients (webmail, phone) see it. Skipped for servers that store their own
/// copy (Gmail), where appending would duplicate the message.
async fn save_sent_copy(
    state: &AppState,
    account: &Account,
    credential: &Credential,
    raw: &[u8],
) -> Result<(), AppError> {
    if mail::smtp::server_saves_sent_copy(&account.smtp_host) {
        return Ok(());
    }
    let Some(sent) = storage::mailboxes::sent_name(&state.pool, account.id).await? else {
        return Err(AppError::Imap("no sent folder discovered yet".to_string()));
    };
    let mut session = mail::imap::connect(
        &account.imap_host,
        account.imap_port,
        &account.username,
        credential,
    )
    .await?;
    let result = mail::imap::append(&mut session, &sent, "(\\Seen)", raw).await;
    let _ = session.logout().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cached invite to me@example.org in an account of work@example.org.
    async fn cached_invite() -> (SqlitePool, i64, i64) {
        let pool = storage::test_pool().await;
        let account = storage::accounts::insert(
            &pool,
            &crate::models::NewAccount {
                name: "Work".to_string(),
                email: "work@example.org".to_string(),
                imap_host: "imap.example.org".to_string(),
                imap_port: 993,
                smtp_host: "smtp.example.org".to_string(),
                smtp_port: 587,
                username: "work@example.org".to_string(),
            },
        )
        .await
        .unwrap();
        let header = storage::messages::FetchedHeader {
            uid: 1,
            message_id: "invite@example.com".to_string(),
            ..Default::default()
        };
        storage::messages::upsert_headers(&pool, account.id, "INBOX", &[header])
            .await
            .unwrap();
        let id: i64 = sqlx::query_scalar("SELECT id FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        let ics = Some(include_str!("testdata/exchange_invite.ics"));
        storage::messages::set_body(&pool, id, Some(""), None, "", &[], &[], None, ics)
            .await
            .unwrap();
        (pool, account.id, id)
    }

    #[tokio::test]
    async fn an_answer_goes_from_the_invited_identity_to_the_organizer() {
        let (pool, account_id, id) = cached_invite().await;
        storage::aliases::add(&pool, account_id, "Me Myself", "Me@Example.org")
            .await
            .unwrap();

        let reply = prepare_reply(&pool, id, InviteResponse::Accepted, 1_796_293_800)
            .await
            .unwrap();

        assert_eq!(reply.account_id, account_id);
        assert_eq!(reply.from_name, "Me Myself");
        assert_eq!(reply.from_email, "Me@Example.org");
        assert_eq!(reply.rsvp.organizer, "sales@example.com");
        assert_eq!(reply.in_reply_to, "invite@example.com");
        assert!(reply.answer.subject.starts_with("Accepted: "));
        assert_eq!(reply.answer.text, "Me Myself has accepted this invitation.");
    }

    #[tokio::test]
    async fn what_does_not_ask_this_account_cannot_be_answered() {
        let (pool, _, id) = cached_invite().await;
        let answer = |pool: SqlitePool| async move {
            prepare_reply(&pool, id, InviteResponse::Declined, 0)
                .await
                .unwrap_err()
                .to_string()
        };

        // The invite does not list this account's address.
        assert!(answer(pool.clone()).await.contains("cannot be answered"));

        sqlx::query("DELETE FROM message_calendars")
            .execute(&pool)
            .await
            .unwrap();
        assert!(answer(pool).await.contains("no invitation"));
    }

    #[test]
    fn schedule_times_must_be_in_the_future() {
        assert!(validate_scheduled_at(1_001, 1_000).is_ok());
        // "now" and the past both belong to the ordinary send button
        assert!(validate_scheduled_at(1_000, 1_000).is_err());
        assert!(validate_scheduled_at(999, 1_000).is_err());
    }
}
