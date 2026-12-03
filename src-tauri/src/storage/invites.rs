//! Which meeting invites were answered, and how.

use sqlx::SqlitePool;

use crate::error::AppError;
use crate::mail::rsvp::Rsvp;
use crate::models::InviteResponse;

/// Record the answer that was sent; a later one replaces it.
pub async fn remember(
    pool: &SqlitePool,
    account_id: i64,
    rsvp: &Rsvp,
    response: InviteResponse,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO invite_responses (account_id, uid, recurrence_id, sequence, response)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (account_id, uid, recurrence_id)
         DO UPDATE SET sequence = excluded.sequence, response = excluded.response",
    )
    .bind(account_id)
    .bind(&rsvp.uid)
    .bind(&rsvp.recurrence_id)
    .bind(rsvp.sequence)
    .bind(response)
    .execute(pool)
    .await?;
    Ok(())
}

/// The answer already given to this version of the event, if any.
pub async fn response(
    pool: &SqlitePool,
    account_id: i64,
    rsvp: &Rsvp,
) -> Result<Option<InviteResponse>, AppError> {
    let response = sqlx::query_scalar(
        "SELECT response FROM invite_responses
         WHERE account_id = ? AND uid = ? AND recurrence_id = ? AND sequence >= ?",
    )
    .bind(account_id)
    .bind(&rsvp.uid)
    .bind(&rsvp.recurrence_id)
    .bind(rsvp.sequence)
    .fetch_optional(pool)
    .await?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NewAccount;
    use crate::storage::{accounts, test_pool};

    async fn account(pool: &SqlitePool, email: &str) -> i64 {
        let new = NewAccount {
            name: "Me".to_string(),
            email: email.to_string(),
            imap_host: "imap.example.com".to_string(),
            imap_port: 993,
            smtp_host: "smtp.example.com".to_string(),
            smtp_port: 587,
            username: email.to_string(),
        };
        accounts::insert(pool, &new).await.unwrap().id
    }

    fn rsvp(uid: &str, recurrence_id: &str, sequence: i64) -> Rsvp {
        Rsvp {
            attendee: "me@example.com".to_string(),
            organizer: "boss@example.com".to_string(),
            uid: uid.to_string(),
            recurrence_id: recurrence_id.to_string(),
            sequence,
            title: "Budget".to_string(),
        }
    }

    #[tokio::test]
    async fn an_answer_belongs_to_one_event_of_one_account() {
        let pool = test_pool().await;
        let mine = account(&pool, "me@example.com").await;
        let other = account(&pool, "other@example.com").await;
        let event = rsvp("1", "", 0);
        assert_eq!(response(&pool, mine, &event).await.unwrap(), None);

        remember(&pool, mine, &event, InviteResponse::Accepted)
            .await
            .unwrap();
        // Changing one's mind replaces it.
        remember(&pool, mine, &event, InviteResponse::Declined)
            .await
            .unwrap();

        let of = |account, event| {
            let pool = pool.clone();
            async move { response(&pool, account, &event).await.unwrap() }
        };
        assert_eq!(
            of(mine, event.clone()).await,
            Some(InviteResponse::Declined)
        );
        assert_eq!(of(other, event).await, None);
        assert_eq!(of(mine, rsvp("2", "", 0)).await, None);
        assert_eq!(of(mine, rsvp("1", "RECURRENCE-ID:x", 0)).await, None);
    }

    #[tokio::test]
    async fn a_changed_event_asks_again() {
        let pool = test_pool().await;
        let mine = account(&pool, "me@example.com").await;
        remember(&pool, mine, &rsvp("1", "", 2), InviteResponse::Tentative)
            .await
            .unwrap();

        let newer = response(&pool, mine, &rsvp("1", "", 3)).await.unwrap();
        // An older mail of the same event shows what was last said.
        let older = response(&pool, mine, &rsvp("1", "", 1)).await.unwrap();

        assert_eq!(newer, None);
        assert_eq!(older, Some(InviteResponse::Tentative));
    }
}
