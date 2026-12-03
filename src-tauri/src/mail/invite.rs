//! A meeting invite read from a message's iCalendar part (RFC 5545), for the
//! card the viewer shows above the body.
//!
//! SECURITY: everything here is sender-controlled. It leaves this module as
//! plain strings the frontend renders as text — never as HTML.

use calcard::common::timezone::Tz;
use calcard::icalendar::timezone::TzResolver;
use calcard::icalendar::{
    ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarEntry, ICalendarMethod,
    ICalendarParameterName, ICalendarParameterValue, ICalendarParticipationRole,
    ICalendarParticipationStatus, ICalendarProperty, ICalendarStatus, ICalendarUserTypes,
    ICalendarValue,
};
use chrono::{NaiveDate, NaiveDateTime, TimeDelta, TimeZone};

use crate::models::{Invite, InviteMethod, InvitePerson, InviteStatus, InviteTime};

/// A larger calendar part is no invite worth a card (a whole-calendar
/// export, say) — it stays a plain attachment.
const MAX_ICS_BYTES: usize = 256 * 1024;

/// Read the invite out of one calendar part; None when it holds no single
/// event.
pub fn parse(ics: &str) -> Option<Invite> {
    if ics.len() > MAX_ICS_BYTES {
        return None;
    }
    let calendar = ICalendar::parse(ics).ok()?;
    let event = the_event(&calendar)?;
    let method = method(&calendar);
    Some(Invite {
        method,
        cancelled: method == InviteMethod::Cancel
            || matches!(event.status(), Some(ICalendarStatus::Cancelled)),
        title: text(event, &ICalendarProperty::Summary).unwrap_or_default(),
        time: time(&calendar.build_tz_resolver(), event),
        recurring: event.is_recurrent_or_override(),
        organizer: event
            .property(&ICalendarProperty::Organizer)
            .and_then(person),
        attendees: event
            .properties(&ICalendarProperty::Attendee)
            .filter(|entry| !is_room(entry))
            .filter_map(person)
            .collect(),
    })
}

/// An ORGANIZER or ATTENDEE; None when it carries no mail address.
fn person(entry: &ICalendarEntry) -> Option<InvitePerson> {
    let address = entry.values.first()?.as_text()?;
    let email = address
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("mailto:"))
        .and_then(|_| address.get(7..))?
        .trim();
    if email.is_empty() {
        return None;
    }
    let name = entry
        .parameters(&ICalendarParameterName::Cn)
        .find_map(|value| value.as_text())
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.eq_ignore_ascii_case(email));
    let status = entry
        .parameters(&ICalendarParameterName::Partstat)
        .find_map(|value| match value {
            ICalendarParameterValue::Partstat(status) => Some(status),
            _ => None,
        });
    Some(InvitePerson {
        name: name.map(str::to_string),
        email: email.to_string(),
        status: match status {
            Some(ICalendarParticipationStatus::Accepted) => InviteStatus::Accepted,
            Some(ICalendarParticipationStatus::Declined) => InviteStatus::Declined,
            Some(ICalendarParticipationStatus::Tentative) => InviteStatus::Tentative,
            _ => InviteStatus::NeedsAction,
        },
        optional: entry
            .parameters(&ICalendarParameterName::Role)
            .any(|value| {
                matches!(
                    value,
                    ICalendarParameterValue::Role(ICalendarParticipationRole::OptParticipant)
                )
            }),
    })
}

/// Rooms and equipment are booked, not invited.
fn is_room(entry: &ICalendarEntry) -> bool {
    entry
        .parameters(&ICalendarParameterName::Cutype)
        .any(|value| {
            matches!(
                value,
                ICalendarParameterValue::Cutype(
                    ICalendarUserTypes::Resource | ICalendarUserTypes::Room
                )
            )
        })
}

/// The one event an invite is about. A series with changed instances has
/// several VEVENTs under one UID — the master (no RECURRENCE-ID) describes
/// it. Several different UIDs make a calendar export, not an invite.
fn the_event(calendar: &ICalendar) -> Option<&ICalendarComponent> {
    let mut events = calendar
        .components
        .iter()
        .filter(|c| c.component_type == ICalendarComponentType::VEvent);
    let first = events.next()?;
    let uid = text(first, &ICalendarProperty::Uid);
    let mut master = (!first.is_recurrence_override()).then_some(first);
    for event in events {
        if text(event, &ICalendarProperty::Uid) != uid {
            return None;
        }
        if master.is_none() && !event.is_recurrence_override() {
            master = Some(event);
        }
    }
    Some(master.unwrap_or(first))
}

fn method(calendar: &ICalendar) -> InviteMethod {
    let method = calendar
        .components
        .iter()
        .filter(|c| c.component_type == ICalendarComponentType::VCalendar)
        .filter_map(|c| c.property(&ICalendarProperty::Method))
        .find_map(|entry| match entry.values.first() {
            Some(ICalendarValue::Method(method)) => Some(method),
            _ => None,
        });
    match method {
        Some(ICalendarMethod::Request) => InviteMethod::Request,
        Some(ICalendarMethod::Cancel) => InviteMethod::Cancel,
        Some(ICalendarMethod::Reply) => InviteMethod::Reply,
        _ => InviteMethod::Publish,
    }
}

/// A property's text, trimmed; None when absent or blank.
fn text(component: &ICalendarComponent, property: &ICalendarProperty) -> Option<String> {
    let entry = component.property(property)?;
    // why join: an unescaped comma in free text parses as several values.
    let joined = entry
        .values
        .iter()
        .filter_map(|value| value.as_text())
        .collect::<Vec<_>>()
        .join(",");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// One DTSTART/DTEND as far as it can be pinned down.
enum Moment<'a> {
    Day(NaiveDate),
    /// Unix seconds.
    Absolute(i64),
    Wall(NaiveDateTime, Option<&'a str>),
}

fn moment<'a>(zones: &TzResolver<&str>, entry: &'a ICalendarEntry) -> Option<Moment<'a>> {
    let Some(ICalendarValue::PartialDateTime(partial)) = entry.values.first() else {
        return None;
    };
    let read = partial.to_date_time()?;
    if partial.hour.is_none() {
        return Some(Moment::Day(read.date_time.date()));
    }
    // "…Z" or an explicit offset says it all.
    if let Some(offset) = read.offset {
        let utc = read.date_time.and_utc().timestamp() - i64::from(offset.local_minus_utc());
        return Some(Moment::Absolute(utc));
    }
    let name = entry.tz_id();
    let absolute = name
        .and_then(|name| zone(zones, name))
        // why earliest: a wall time repeated when clocks go back has two
        // answers; one skipped when they go forward has none.
        .and_then(|tz| tz.from_local_datetime(&read.date_time).earliest());
    Some(match absolute {
        Some(at) => Moment::Absolute(at.timestamp()),
        None => Moment::Wall(read.date_time, name),
    })
}

/// The time zone a TZID stands for — IANA and Windows names, directly or
/// through the file's own VTIMEZONE.
fn zone(zones: &TzResolver<&str>, name: &str) -> Option<Tz> {
    // why not display names ("(UTC+01:00) Belgrade, …"): calcard reads them
    // as the fixed offset they mention, which is an hour off all summer.
    if name.starts_with('(') {
        return None;
    }
    zones.resolve(name).filter(|tz| *tz != Tz::Floating)
}

fn time(zones: &TzResolver<&str>, event: &ICalendarComponent) -> Option<InviteTime> {
    let start = moment(zones, event.property(&ICalendarProperty::Dtstart)?)?;
    let end = event
        .property(&ICalendarProperty::Dtend)
        .and_then(|entry| moment(zones, entry));
    let duration = event
        .property(&ICalendarProperty::Duration)
        .and_then(|entry| match entry.values.first() {
            Some(ICalendarValue::Duration(duration)) => {
                TimeDelta::try_seconds(duration.as_seconds())
            }
            _ => None,
        });
    let wall = |at: NaiveDateTime| at.format("%Y-%m-%dT%H:%M").to_string();

    Some(match start {
        Moment::Day(first) => {
            // why minus one day: DTEND names the day after the last one.
            let after = match end {
                Some(Moment::Day(after)) => Some(after),
                _ => duration.and_then(|d| first.checked_add_signed(d)),
            };
            let last = after
                .and_then(|day| day.pred_opt())
                .map_or(first, |day| day.max(first));
            InviteTime::AllDay {
                start: first.to_string(),
                end: last.to_string(),
            }
        }
        Moment::Absolute(start) => InviteTime::Timed {
            start,
            end: match end {
                Some(Moment::Absolute(end)) => Some(end),
                _ => duration.and_then(|d| start.checked_add(d.num_seconds())),
            },
        },
        Moment::Wall(start, zone) => InviteTime::Floating {
            start: wall(start),
            end: match end {
                Some(Moment::Wall(end, _)) => Some(end),
                _ => duration.and_then(|d| start.checked_add_signed(d)),
            }
            .map(wall),
            zone: zone.map(str::to_string),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{InviteMethod, InvitePerson, InviteStatus, InviteTime};

    /// What Exchange sends (names and addresses made up).
    const EXCHANGE: &str = include_str!("testdata/exchange_invite.ics");

    /// 2026-12-14T08:00:00Z — 09:00 in Bratislava that winter.
    const DEC_14_9AM: i64 = 1_797_235_200;

    /// One VEVENT with the given property lines, under METHOD:REQUEST.
    fn event(lines: &str) -> String {
        format!(
            "BEGIN:VCALENDAR\nMETHOD:REQUEST\nVERSION:2.0\nBEGIN:VEVENT\nUID:1\n{lines}\n\
             END:VEVENT\nEND:VCALENDAR\n"
        )
    }

    fn time_of(lines: &str) -> Option<InviteTime> {
        parse(&event(lines)).unwrap().time
    }

    #[test]
    fn an_exchange_invite_yields_its_title_and_time() {
        // Real mail arrives with CRLF line ends.
        let invite = parse(&EXCHANGE.replace('\n', "\r\n")).unwrap();

        assert_eq!(invite.method, InviteMethod::Request);
        assert_eq!(invite.title, "Stretnutie s klientom - nepovinné");
        assert_eq!(
            invite.time,
            Some(InviteTime::Timed {
                start: DEC_14_9AM,
                end: Some(DEC_14_9AM + 3600),
            })
        );
        assert!(!invite.cancelled);
        assert!(!invite.recurring);
    }

    #[test]
    fn utc_and_iana_zoned_times_are_absolute() {
        let timed = |start| {
            Some(InviteTime::Timed {
                start,
                end: Some(start + 1800),
            })
        };

        assert_eq!(
            time_of("DTSTART:20261214T080000Z\nDURATION:PT30M"),
            timed(DEC_14_9AM)
        );
        assert_eq!(
            time_of(
                "DTSTART;TZID=Europe/Bratislava:20261214T090000\n\
                 DTEND;TZID=Europe/Bratislava:20261214T093000"
            ),
            timed(DEC_14_9AM)
        );
    }

    #[test]
    fn an_all_day_event_ends_on_its_last_day() {
        // DTEND of a DATE event is the day after the last one.
        assert_eq!(
            time_of("DTSTART;VALUE=DATE:20261214\nDTEND;VALUE=DATE:20261216"),
            Some(InviteTime::AllDay {
                start: "2026-12-14".to_string(),
                end: "2026-12-15".to_string(),
            })
        );
        assert_eq!(
            time_of("DTSTART;VALUE=DATE:20261214"),
            Some(InviteTime::AllDay {
                start: "2026-12-14".to_string(),
                end: "2026-12-14".to_string(),
            })
        );
    }

    #[test]
    fn an_unresolvable_zone_keeps_the_time_as_written() {
        let floating = |zone: Option<&str>| {
            Some(InviteTime::Floating {
                start: "2026-07-14T09:00".to_string(),
                end: None,
                zone: zone.map(str::to_string),
            })
        };

        assert_eq!(
            time_of("DTSTART;TZID=Customized Time Zone:20260714T090000"),
            floating(Some("Customized Time Zone"))
        );
        // A display name maps only to a fixed offset, an hour off all
        // summer — better shown as written than converted wrongly.
        assert_eq!(
            time_of("DTSTART;TZID=\"(UTC+01:00) Belgrade, Bratislava\":20260714T090000"),
            floating(Some("(UTC+01:00) Belgrade, Bratislava"))
        );
        assert_eq!(time_of("DTSTART:20260714T090000"), floating(None));
    }

    #[test]
    fn cancellations_and_series_are_flagged() {
        let cancel = event("DTSTART:20261214T080000Z").replace("METHOD:REQUEST", "METHOD:CANCEL");
        let invite = parse(&cancel).unwrap();
        assert_eq!(invite.method, InviteMethod::Cancel);
        assert!(invite.cancelled);

        let invite = parse(&event("STATUS:CANCELLED")).unwrap();
        assert!(invite.cancelled);

        let invite = parse(&event("RRULE:FREQ=WEEKLY;BYDAY=MO")).unwrap();
        assert!(invite.recurring);
        assert_eq!(invite.time, None);
        assert_eq!(invite.title, "");
    }

    #[test]
    fn a_series_is_described_by_its_master_event() {
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:1\nRECURRENCE-ID:20261221T080000Z\n\
                   SUMMARY:Moved\nEND:VEVENT\nBEGIN:VEVENT\nUID:1\nSUMMARY:Weekly\n\
                   RRULE:FREQ=WEEKLY\nEND:VEVENT\nEND:VCALENDAR\n";

        let invite = parse(ics).unwrap();

        assert_eq!(invite.title, "Weekly");
        assert_eq!(invite.method, InviteMethod::Publish);
    }

    fn person(
        name: Option<&str>,
        email: &str,
        status: InviteStatus,
        optional: bool,
    ) -> InvitePerson {
        InvitePerson {
            name: name.map(str::to_string),
            email: email.to_string(),
            status,
            optional,
        }
    }

    #[test]
    fn organizer_and_guests_come_with_names_and_answers() {
        use InviteStatus::NeedsAction;
        let invite = parse(&EXCHANGE.replace('\n', "\r\n")).unwrap();

        assert_eq!(
            invite.organizer,
            Some(person(
                Some("Sales, Example Ltd."),
                "sales@example.com",
                NeedsAction,
                false
            ))
        );
        assert_eq!(
            invite.attendees,
            [
                person(
                    // The name is folded across two lines.
                    Some("Jána Šimková, Example Ltd."),
                    "jana@example.com",
                    NeedsAction,
                    false
                ),
                person(
                    Some("Ing. Peter Novak"),
                    "peter@example.com",
                    NeedsAction,
                    false
                ),
                person(Some("Me Myself"), "me@example.org", NeedsAction, true),
            ]
        );
    }

    #[test]
    fn answers_are_read_and_rooms_are_not_guests() {
        let invite = parse(&event(
            "ATTENDEE;PARTSTAT=ACCEPTED;CN=a@example.com:MAILTO:a@example.com\n\
             ATTENDEE;PARTSTAT=DECLINED:mailto:b@example.com\n\
             ATTENDEE;PARTSTAT=TENTATIVE:mailto:c@example.com\n\
             ATTENDEE;CUTYPE=RESOURCE;CN=Room 2:mailto:room2@example.com\n\
             ATTENDEE;CN=No address:urn:uuid:1",
        ))
        .unwrap();

        assert_eq!(
            invite.attendees,
            [
                // A "name" that only repeats the address is no name.
                person(None, "a@example.com", InviteStatus::Accepted, false),
                person(None, "b@example.com", InviteStatus::Declined, false),
                person(None, "c@example.com", InviteStatus::Tentative, false),
            ]
        );
        assert_eq!(invite.organizer, None);
    }

    #[test]
    fn what_is_not_one_event_is_not_an_invite() {
        let two = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:1\nEND:VEVENT\nBEGIN:VEVENT\nUID:2\n\
                   END:VEVENT\nEND:VCALENDAR\n";
        assert_eq!(parse(two), None);
        assert_eq!(parse("BEGIN:VCALENDAR\nEND:VCALENDAR\n"), None);
        assert_eq!(parse("not a calendar"), None);
        let huge = event(&format!("DESCRIPTION:{}", "x".repeat(300 * 1024)));
        assert_eq!(parse(&huge), None);
    }
}
