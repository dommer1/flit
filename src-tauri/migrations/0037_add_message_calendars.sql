-- A message's iCalendar part, read by mail::invite for the invite card.
--
-- why a side table, like message_images: a column on messages would sit
-- after the bodies.
CREATE TABLE message_calendars (
    message_id INTEGER PRIMARY KEY REFERENCES messages (id) ON DELETE CASCADE,
    ics TEXT NOT NULL
);

-- Bodies cached before this hold no calendar part. Their attachment list
-- says which had one: have the next open of those fetch it, once.
UPDATE messages SET attachments_scanned = 0 WHERE id IN (
    SELECT message_id FROM message_attachments
    WHERE content_type IN ('text/calendar', 'application/ics')
       OR lower(filename) LIKE '%.ics'
);
