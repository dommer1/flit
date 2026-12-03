-- Answers given to meeting invites, so the card can show them again.
--
-- why keyed by the event and not by a message: one invite is cached once per
-- folder it sits in, and each copy is the same question.
CREATE TABLE invite_responses (
    account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
    uid TEXT NOT NULL,
    recurrence_id TEXT NOT NULL,
    -- The version of the event that was answered: an organizer who changes
    -- it raises SEQUENCE and asks again.
    sequence INTEGER NOT NULL,
    response TEXT NOT NULL,
    PRIMARY KEY (account_id, uid, recurrence_id)
);
