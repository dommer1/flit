//! Answering a meeting invite: the iTIP REPLY (RFC 5546) that goes back to
//! the organizer, built from the invite's own calendar part.
//!
//! SECURITY: the invite is sender-controlled, the organizer address with it,
//! so an answer is only ever composed on the user's explicit click, to one
//! parsed address, and carries nothing but the event and their own answer.

use calcard::common::PartialDateTime;
use calcard::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarEntry, ICalendarMethod,
    ICalendarParameter, ICalendarParameterName, ICalendarParameterValue,
    ICalendarParticipationStatus, ICalendarProperty, ICalendarStatus, ICalendarValue,
};

use super::invite;
use crate::models::{InviteMethod, InviteResponse};

/// What can be answered: who answers which event, and to whom.
#[derive(Debug, Clone, PartialEq)]
pub struct Rsvp {
    /// The user's address as the invite lists it.
    pub attendee: String,
    pub organizer: String,
    pub uid: String,
    /// The RECURRENCE-ID line of an invite to one instance of a series;
    /// empty for a whole event or series.
    pub recurrence_id: String,
    pub sequence: i64,
    /// Empty when the event has no summary.
    pub title: String,
}

/// What the reply mail says.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    pub subject: String,
    /// For a person reading it; calendars act on `ics`.
    pub text: String,
    pub ics: String,
}

/// An answer on its way: all that sending and remembering it needs.
#[derive(Debug, Clone)]
pub struct PendingReply {
    pub account_id: i64,
    pub from_name: String,
    pub from_email: String,
    /// The invite's Message-ID; empty when it had none.
    pub in_reply_to: String,
    pub rsvp: Rsvp,
    pub response: InviteResponse,
    pub answer: Answer,
}

/// The answer to `rsvp`, from the person called `name` (may be blank).
pub fn answer(
    ics: &str,
    rsvp: &Rsvp,
    name: &str,
    response: InviteResponse,
    now: i64,
) -> Option<Answer> {
    let who = match name.trim() {
        "" => &rsvp.attendee,
        name => name,
    };
    let (label, verb) = match response {
        InviteResponse::Accepted => ("Accepted", "accepted"),
        InviteResponse::Tentative => ("Tentative", "tentatively accepted"),
        InviteResponse::Declined => ("Declined", "declined"),
    };
    // why: a summary may hold line breaks, a subject may not.
    let title: String = rsvp
        .title
        .split(|c: char| c.is_control() || c == ' ')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    Some(Answer {
        subject: match title.as_str() {
            "" => format!("{label}: Invitation"),
            title => format!("{label}: {title}"),
        },
        text: format!("{who} has {verb} this invitation."),
        ics: reply_ics(ics, rsvp, name, response, now)?,
    })
}

/// Whether this calendar asks one of `own` addresses for an answer.
pub fn target(ics: &str, own: &[String]) -> Option<Rsvp> {
    let calendar = invite::read(ics)?;
    let event = invite::the_event(&calendar)?;
    if invite::method(&calendar) != InviteMethod::Request
        || matches!(event.status(), Some(ICalendarStatus::Cancelled))
    {
        return None;
    }
    let uid = invite::text(event, &ICalendarProperty::Uid)?;
    let organizer = invite::person(event.property(&ICalendarProperty::Organizer)?)?.email;
    // why parsed as one address: it becomes the recipient, and anything
    // looser (a comma list) would let the sender pick who else gets mail.
    organizer.parse::<lettre::Address>().ok()?;
    let attendee = event
        .properties(&ICalendarProperty::Attendee)
        .filter_map(invite::person)
        .find(|person| is_one_of(&person.email, own))?
        .email;
    if is_one_of(&organizer, own) {
        return None;
    }
    Some(Rsvp {
        attendee,
        organizer,
        uid,
        recurrence_id: event
            .property(&ICalendarProperty::RecurrenceId)
            .and_then(line_of)
            .unwrap_or_default(),
        sequence: match event
            .property(&ICalendarProperty::Sequence)
            .and_then(|entry| entry.values.first())
        {
            Some(ICalendarValue::Integer(sequence)) => *sequence,
            _ => 0,
        },
        title: invite::text(event, &ICalendarProperty::Summary).unwrap_or_default(),
    })
}

fn is_one_of(address: &str, own: &[String]) -> bool {
    own.iter().any(|mine| mine.eq_ignore_ascii_case(address))
}

/// A property as the one line it is written as.
fn line_of(entry: &ICalendarEntry) -> Option<String> {
    let mut line = String::new();
    entry.write_to(&mut line).ok()?;
    Some(line.trim_end().to_string())
}

/// The REPLY calendar: the event as the invite names it, with only the
/// answering attendee. `now` is the DTSTAMP, in Unix seconds.
pub fn reply_ics(
    ics: &str,
    rsvp: &Rsvp,
    name: &str,
    response: InviteResponse,
    now: i64,
) -> Option<String> {
    let calendar = invite::read(ics)?;
    let event = invite::the_event(&calendar)?;
    let copy = |property: ICalendarProperty| event.property(&property).cloned();

    let mut mine = event
        .properties(&ICalendarProperty::Attendee)
        .find(|entry| {
            invite::person(entry).is_some_and(|p| p.email.eq_ignore_ascii_case(&rsvp.attendee))
        })?
        .clone();
    mine.params = vec![ICalendarParameter {
        name: ICalendarParameterName::Partstat,
        value: ICalendarParameterValue::Partstat(match response {
            InviteResponse::Accepted => ICalendarParticipationStatus::Accepted,
            InviteResponse::Tentative => ICalendarParticipationStatus::Tentative,
            InviteResponse::Declined => ICalendarParticipationStatus::Declined,
        }),
    }];
    // why no control characters: a parameter value cannot escape a newline,
    // so one would start a line of its own.
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    if !name.trim().is_empty() {
        mine.params.push(ICalendarParameter {
            name: ICalendarParameterName::Cn,
            value: ICalendarParameterValue::Text(name.trim().to_string()),
        });
    }

    let entry = |name: ICalendarProperty, value: ICalendarValue| ICalendarEntry {
        name,
        params: Vec::new(),
        values: vec![value],
    };
    let mut vevent = component(ICalendarComponentType::VEvent);
    vevent.entries = [
        copy(ICalendarProperty::Uid),
        copy(ICalendarProperty::Sequence),
        Some(entry(
            ICalendarProperty::Dtstamp,
            ICalendarValue::PartialDateTime(Box::new(PartialDateTime::from_utc_timestamp(now))),
        )),
        copy(ICalendarProperty::Organizer),
        Some(mine),
        copy(ICalendarProperty::RecurrenceId),
        copy(ICalendarProperty::Dtstart),
        copy(ICalendarProperty::Dtend),
        copy(ICalendarProperty::Duration),
        copy(ICalendarProperty::Summary),
    ]
    .into_iter()
    .flatten()
    .collect();

    let mut root = component(ICalendarComponentType::VCalendar);
    root.entries = vec![
        entry(
            ICalendarProperty::Prodid,
            ICalendarValue::Text("-//Flit//Flit Mail//EN".to_string()),
        ),
        entry(
            ICalendarProperty::Version,
            ICalendarValue::Text("2.0".to_string()),
        ),
        entry(
            ICalendarProperty::Method,
            ICalendarValue::Method(ICalendarMethod::Reply),
        ),
    ];
    // Component 0 is the calendar; children are named by index.
    let mut components = vec![root];
    for zone in &calendar.components {
        if zone.component_type == ICalendarComponentType::VTimezone {
            copy_zone(&calendar, zone, &mut components);
        }
    }
    let at = components.len() as u32;
    components[0].component_ids.push(at);
    components.push(vevent);

    let mut reply = String::new();
    ICalendar { components }.write_to(&mut reply).ok()?;
    Some(reply)
}

fn component(component_type: ICalendarComponentType) -> ICalendarComponent {
    ICalendarComponent {
        component_type,
        entries: Vec::new(),
        component_ids: Vec::new(),
    }
}

/// A VTIMEZONE with its STANDARD and DAYLIGHT rules, as a child of the
/// calendar: the copied times name it.
fn copy_zone(from: &ICalendar, zone: &ICalendarComponent, into: &mut Vec<ICalendarComponent>) {
    let at = into.len();
    into[0].component_ids.push(at as u32);
    let mut copy = component(ICalendarComponentType::VTimezone);
    copy.entries = zone.entries.clone();
    into.push(copy);
    // why one level only: that is all a time zone has, and a hostile file
    // may nest without end.
    for rule in zone
        .component_ids
        .iter()
        .filter_map(|&id| from.components.get(id as usize))
        .filter(|rule| {
            matches!(
                rule.component_type,
                ICalendarComponentType::Standard | ICalendarComponentType::Daylight
            )
        })
    {
        let child = into.len() as u32;
        into[at].component_ids.push(child);
        let mut copy = component(rule.component_type.clone());
        copy.entries = rule.entries.clone();
        into.push(copy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::invite;
    use crate::models::{InviteMethod, InviteStatus, InviteTime};

    const EXCHANGE: &str = include_str!("testdata/exchange_invite.ics");

    /// 2026-12-03T10:30:00Z
    const NOW: i64 = 1_796_293_800;

    fn exchange() -> String {
        EXCHANGE.replace('\n', "\r\n")
    }

    fn own(addresses: &[&str]) -> Vec<String> {
        addresses.iter().map(|a| a.to_string()).collect()
    }

    /// A REQUEST from boss@ to me@, plus the given VEVENT lines.
    fn request(lines: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\nMETHOD:REQUEST\nVERSION:2.0\nBEGIN:VEVENT\nUID:1\n\
             ORGANIZER:mailto:boss@example.com\nATTENDEE:mailto:me@example.org\n{lines}\n\
             END:VEVENT\nEND:VCALENDAR\n"
        )
    }

    #[test]
    fn an_invited_address_of_mine_can_answer_the_organizer() {
        let rsvp = target(&exchange(), &own(&["other@example.org", "ME@Example.ORG"])).unwrap();

        // The invite's spelling, not the account's.
        assert_eq!(rsvp.attendee, "me@example.org");
        assert_eq!(rsvp.organizer, "sales@example.com");
        assert!(rsvp.uid.starts_with("040000008200E000"), "{}", rsvp.uid);
        assert_eq!(rsvp.recurrence_id, "");
        assert_eq!(rsvp.sequence, 1);
        assert_eq!(rsvp.title, "Stretnutie s klientom - nepovinné");
    }

    #[test]
    fn what_asks_me_nothing_cannot_be_answered() {
        let me = own(&["me@example.org"]);
        let ask = |ics: &str| target(ics, &me);
        assert!(ask(&request("SUMMARY:x")).is_some());

        // Not invited (a distribution list, someone else's invite).
        assert_eq!(target(&exchange(), &own(&["who@example.org"])), None);
        // Only a REQUEST asks for an answer.
        for method in ["REPLY", "CANCEL", "PUBLISH"] {
            let ics = request("SUMMARY:x").replace("METHOD:REQUEST", &format!("METHOD:{method}"));
            assert_eq!(ask(&ics), None, "{method}");
        }
        assert_eq!(ask(&request("STATUS:CANCELLED")), None);
        // My own event.
        assert_eq!(
            ask(&request("SUMMARY:x").replace("boss@example.com", "me@example.org")),
            None
        );
        // Nowhere to send it: no organizer, or not one plain address.
        let organizer = "ORGANIZER:mailto:boss@example.com\n";
        assert_eq!(ask(&request("SUMMARY:x").replace(organizer, "")), None);
        assert_eq!(
            ask(&request("SUMMARY:x").replace(
                "mailto:boss@example.com",
                "mailto:boss@example.com\\,evil@x.example"
            )),
            None
        );
        assert_eq!(ask(&request("SUMMARY:x").replace("UID:1\n", "")), None);
    }

    #[test]
    fn the_reply_carries_the_event_and_only_my_answer() {
        let me = own(&["me@example.org"]);
        let rsvp = target(&exchange(), &me).unwrap();

        let reply = reply_ics(
            &exchange(),
            &rsvp,
            "Janko Hraško",
            InviteResponse::Tentative,
            NOW,
        )
        .unwrap();

        let read = invite::parse(&reply).unwrap();
        assert_eq!(read.method, InviteMethod::Reply);
        assert_eq!(read.title, "Stretnutie s klientom - nepovinné");
        // The Windows zone still resolves: its VTIMEZONE came along.
        assert!(reply.contains("BEGIN:VTIMEZONE"), "{reply}");
        assert!(reply.contains("BEGIN:DAYLIGHT"), "{reply}");
        assert_eq!(
            read.time,
            Some(InviteTime::Timed {
                start: 1_797_235_200,
                end: Some(1_797_238_800),
            })
        );
        assert_eq!(read.organizer.unwrap().email, "sales@example.com");
        assert_eq!(read.attendees.len(), 1);
        assert_eq!(read.attendees[0].email, "me@example.org");
        assert_eq!(read.attendees[0].name.as_deref(), Some("Janko Hraško"));
        assert_eq!(read.attendees[0].status, InviteStatus::Tentative);

        // Unfolded, to look for whole lines.
        let lines = reply.replace("\r\n ", "");
        let has = |line: &str| lines.lines().any(|l| l == line);
        assert!(has(&format!("UID:{}", rsvp.uid)), "{lines}");
        assert!(has("SEQUENCE:1"), "{lines}");
        assert!(has("DTSTAMP:20261203T103000Z"), "{lines}");
        // Nothing of the organizer's the answer does not need.
        for gone in [
            "VALARM",
            "DESCRIPTION:REMINDER",
            "jana@",
            "RSVP=",
            "X-MICROSOFT",
        ] {
            assert!(!lines.contains(gone), "{gone} in {lines}");
        }
        assert!(reply.ends_with("END:VCALENDAR\r\n"), "{reply}");
    }

    #[test]
    fn an_answer_to_one_instance_names_it() {
        let ics = request("RECURRENCE-ID:20261221T080000Z\nDTSTART:20261221T090000Z");
        let rsvp = target(&ics, &own(&["me@example.org"])).unwrap();

        assert_eq!(rsvp.recurrence_id, "RECURRENCE-ID:20261221T080000Z");
        assert_eq!(rsvp.sequence, 0);

        let reply = reply_ics(&ics, &rsvp, "", InviteResponse::Declined, NOW).unwrap();

        assert!(
            reply.contains("RECURRENCE-ID:20261221T080000Z\r\n"),
            "{reply}"
        );
        assert!(reply.contains("PARTSTAT=DECLINED"), "{reply}");
        // No name, no CN.
        assert!(!reply.contains("CN="), "{reply}");
    }

    #[test]
    fn the_answer_says_in_words_what_the_calendar_says() {
        let rsvp = target(&exchange(), &own(&["me@example.org"])).unwrap();
        let say = |name, response| answer(&exchange(), &rsvp, name, response, NOW).unwrap();

        let yes = say("Janko Hraško", InviteResponse::Accepted);
        assert_eq!(yes.subject, "Accepted: Stretnutie s klientom - nepovinné");
        assert_eq!(yes.text, "Janko Hraško has accepted this invitation.");
        assert!(yes.ics.contains("PARTSTAT=ACCEPTED"), "{}", yes.ics);

        // A nameless account goes by its address.
        let no = say("  ", InviteResponse::Declined);
        assert_eq!(no.subject, "Declined: Stretnutie s klientom - nepovinné");
        assert_eq!(no.text, "me@example.org has declined this invitation.");

        let maybe = say("", InviteResponse::Tentative);
        assert!(maybe.subject.starts_with("Tentative: "));
        assert_eq!(
            maybe.text,
            "me@example.org has tentatively accepted this invitation."
        );
    }

    #[test]
    fn the_subject_is_one_line_even_without_a_title() {
        let subject = |lines: &str| {
            let ics = request(lines);
            let rsvp = target(&ics, &own(&["me@example.org"])).unwrap();
            answer(&ics, &rsvp, "", InviteResponse::Accepted, NOW)
                .unwrap()
                .subject
        };

        assert_eq!(subject("SUMMARY:a\\nb"), "Accepted: a b");
        assert_eq!(subject("SEQUENCE:0"), "Accepted: Invitation");
    }

    #[test]
    fn the_organizers_text_cannot_add_lines_to_my_reply() {
        let ics = request("SUMMARY:x\\nATTENDEE:mailto:else@example.com");
        let rsvp = target(&ics, &own(&["me@example.org"])).unwrap();

        let reply = reply_ics(
            &ics,
            &rsvp,
            "A\r\nORGANIZER:mailto:else@example.com",
            InviteResponse::Accepted,
            NOW,
        )
        .unwrap();

        let read = invite::parse(&reply).unwrap();
        assert_eq!(read.organizer.unwrap().email, "boss@example.com");
        assert_eq!(read.attendees.len(), 1);
        assert_eq!(read.attendees[0].email, "me@example.org");
    }
}
