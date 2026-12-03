import { afterEach, describe, expect, it, vi } from "vitest";
import {
  formatFileSize,
  formatFullDate,
  formatInviteTime,
  formatListDate,
  inviteStart,
  sectionFor,
  senderInitials,
  senderName,
} from "./format";
import type { DateFormat, TimeFormat } from "./types";

// Local-time ISO strings (no Z) keep the tests timezone-independent.
const now = new Date(2026, 6, 9, 15, 0); // Thursday 9 July 2026, 15:00

describe("senderName", () => {
  it("extracts the display name from name-addr form", () => {
    expect(senderName("Alice <alice@example.com>")).toBe("Alice");
  });

  it("strips surrounding quotes", () => {
    expect(senderName('"Mery, Dominik" <domco@example.com>')).toBe(
      "Mery, Dominik",
    );
  });

  it("falls back to the raw address when there is no display name", () => {
    expect(senderName("alice@example.com")).toBe("alice@example.com");
  });
});

describe("senderInitials", () => {
  it("takes the first letter of the first two name words", () => {
    expect(senderInitials("Alžbeta Ostrihoňová <a@example.com>")).toBe("AO");
  });

  it("uses a single initial for one-word names", () => {
    expect(senderInitials("Alice <alice@example.com>")).toBe("A");
  });

  it("uses the first letter of a bare address", () => {
    expect(senderInitials("alice@example.com")).toBe("A");
  });

  it("returns a placeholder when nothing usable remains", () => {
    expect(senderInitials("")).toBe("?");
  });
});

describe("formatListDate", () => {
  it("shows the time for messages from today", () => {
    const expected = new Intl.DateTimeFormat(undefined, {
      timeStyle: "short",
    }).format(new Date(2026, 6, 9, 10, 6));
    expect(formatListDate("2026-07-09T10:06:00", now)).toBe(expected);
  });

  it("shows Yesterday for messages from the previous day", () => {
    expect(formatListDate("2026-07-08T23:59:00", now)).toBe("Yesterday");
  });

  it("shows the weekday within the last week", () => {
    const expected = new Intl.DateTimeFormat(undefined, {
      weekday: "long",
    }).format(new Date(2026, 6, 6));
    expect(formatListDate("2026-07-06T08:00:00", now)).toBe(expected);
  });

  it("shows a numeric date for older messages", () => {
    const expected = new Intl.DateTimeFormat(undefined, {
      year: "numeric",
      month: "2-digit",
      day: "2-digit",
    }).format(new Date(2026, 4, 8));
    expect(formatListDate("2026-05-08T19:51:00", now)).toBe(expected);
  });

  it("returns the raw string for unparseable dates", () => {
    expect(formatListDate("not a date", now)).toBe("not a date");
  });
});

describe("sectionFor", () => {
  // now is Thursday 9 July 2026 — the current (Monday-start) week began
  // Mon 6 July, the previous week ran Mon 29 June – Sun 5 July.
  it("groups today's messages under Today", () => {
    expect(sectionFor("2026-07-09T00:01:00", now)).toBe("Today");
  });

  it("puts future-dated messages (clock skew) under Today too", () => {
    expect(sectionFor("2026-07-10T09:00:00", now)).toBe("Today");
  });

  it("groups the previous day under Yesterday", () => {
    expect(sectionFor("2026-07-08T23:59:00", now)).toBe("Yesterday");
  });

  it("groups earlier days of the current week under This Week", () => {
    expect(sectionFor("2026-07-06T00:00:00", now)).toBe("This Week");
    expect(sectionFor("2026-07-07T12:00:00", now)).toBe("This Week");
  });

  it("groups the previous calendar week under Last Week", () => {
    expect(sectionFor("2026-07-05T23:59:00", now)).toBe("Last Week");
    expect(sectionFor("2026-06-29T00:00:00", now)).toBe("Last Week");
  });

  it("keeps Last Week days that spill into the previous month", () => {
    expect(sectionFor("2026-06-30T10:00:00", now)).toBe("Last Week");
  });

  it("groups current-month days older than last week under This Month", () => {
    // Tuesday 28 July 2026: last week ran 20–26 July, so 10 July is left
    // for the month bucket.
    const lateJuly = new Date(2026, 6, 28, 15, 0);
    expect(sectionFor("2026-07-10T09:00:00", lateJuly)).toBe("This Month");
  });

  it("labels older months of the current year with month and year", () => {
    const expected = new Intl.DateTimeFormat(undefined, {
      month: "long",
      year: "numeric",
    }).format(new Date(2026, 4, 8));
    expect(sectionFor("2026-05-08T19:51:00", now)).toBe(expected);
  });

  it("labels previous years with the year alone", () => {
    expect(sectionFor("2025-12-31T23:59:00", now)).toBe("2025");
    expect(sectionFor("2024-01-05T08:00:00", now)).toBe("2024");
  });

  it("falls back to Unknown for unparseable dates", () => {
    expect(sectionFor("not a date", now)).toBe("Unknown");
  });
});

describe("formatFullDate", () => {
  it("shows a long date with time", () => {
    const expected = new Intl.DateTimeFormat(undefined, {
      dateStyle: "long",
      timeStyle: "short",
    }).format(new Date(2026, 4, 8, 19, 51));
    expect(formatFullDate("2026-05-08T19:51:00")).toBe(expected);
  });

  it("returns the raw string for unparseable dates", () => {
    expect(formatFullDate("not a date")).toBe("not a date");
  });
});

describe("the chosen date and time format", () => {
  const at = (time: TimeFormat) => ({ date: "system" as const, time });
  const on = (date: DateFormat) => ({ date, time: "system" as const });

  it("writes the list date in the chosen pattern", () => {
    const may8 = "2026-05-08T19:51:00";
    expect(formatListDate(may8, now, on("dd.mm.yyyy"))).toBe("08.05.2026");
    expect(formatListDate(may8, now, on("dd.mm.yy"))).toBe("08.05.26");
    expect(formatListDate(may8, now, on("dd/mm/yyyy"))).toBe("08/05/2026");
    expect(formatListDate(may8, now, on("mm/dd/yyyy"))).toBe("05/08/2026");
    expect(formatListDate(may8, now, on("yyyy-mm-dd"))).toBe("2026-05-08");
    expect(formatListDate(may8, now, on("yyyy/mm/dd"))).toBe("2026/05/08");
  });

  it("writes today's row and the full date on the chosen clock", () => {
    const afternoon = "2026-07-09T14:30:00";
    expect(formatListDate(afternoon, now, at("24h"))).toBe("14:30");
    expect(formatListDate(afternoon, now, at("12h"))).toBe("2:30 PM");
    expect(formatFullDate(afternoon, { date: "dd.mm.yyyy", time: "24h" })).toBe(
      "09.07.2026 14:30",
    );
  });

  it("keeps midnight at 00:00 on the 24-hour clock", () => {
    // why: hour12:false renders midnight as 24:00 in some locales — the
    // formatter has to pin the h23 cycle, not just switch hour12 off.
    expect(formatListDate("2026-07-09T00:15:00", now, at("24h"))).toBe("00:15");
  });

  it("leaves relative labels and month sections alone", () => {
    expect(formatListDate("2026-07-08T23:59:00", now, on("yyyy-mm-dd"))).toBe(
      "Yesterday",
    );
    const weekday = new Intl.DateTimeFormat(undefined, {
      weekday: "long",
    }).format(new Date(2026, 6, 6));
    expect(formatListDate("2026-07-06T08:00:00", now, on("yyyy-mm-dd"))).toBe(
      weekday,
    );
  });

  it("still writes a long locale date when only the clock is pinned", () => {
    const date = new Date(2026, 4, 8, 19, 51);
    const long = new Intl.DateTimeFormat(undefined, {
      dateStyle: "long",
    }).format(date);
    expect(formatFullDate("2026-05-08T19:51:00", at("24h"))).toBe(
      `${long} 19:51`,
    );
  });

  it("falls back to the locale for unparseable dates", () => {
    expect(formatListDate("not a date", now, on("dd.mm.yyyy"))).toBe(
      "not a date",
    );
    expect(formatFullDate("not a date", on("dd.mm.yyyy"))).toBe("not a date");
  });
});

describe("formatFileSize", () => {
  it("keeps byte counts plain below 1 kB", () => {
    expect(formatFileSize(0)).toBe("0 B");
    expect(formatFileSize(999)).toBe("999 B");
  });

  it("uses one decimal under 10 units and none above", () => {
    expect(formatFileSize(1200)).toBe("1.2 kB");
    expect(formatFileSize(45_600)).toBe("46 kB");
    expect(formatFileSize(2_400_000)).toBe("2.4 MB");
    expect(formatFileSize(123_000_000)).toBe("123 MB");
    expect(formatFileSize(1_100_000_000)).toBe("1.1 GB");
  });
});

describe("formatter caching", () => {
  // why a fresh module: the cache is module-level, so an import shared with
  // the tests above would already be warm and the constructor never called.
  async function freshFormat() {
    vi.resetModules();
    return await import("./format");
  }

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("builds one Intl.DateTimeFormat for repeated calls with the same options", async () => {
    const mod = await freshFormat();
    const ctor = vi.spyOn(Intl, "DateTimeFormat");
    const format = { date: "system", time: "system" } as const;
    for (let i = 0; i < 5; i++) {
      mod.formatListDate("2026-07-09T09:15:00", now, format);
    }
    expect(ctor).toHaveBeenCalledTimes(1);
  });

  it("keeps a separate formatter per distinct options", async () => {
    const mod = await freshFormat();
    const ctor = vi.spyOn(Intl, "DateTimeFormat");
    const format = { date: "system", time: "system" } as const;
    mod.formatListDate("2026-07-09T09:15:00", now, format); // time
    mod.formatListDate("2026-07-07T09:15:00", now, format); // weekday
    mod.formatListDate("2026-07-07T09:15:00", now, format);
    expect(ctor).toHaveBeenCalledTimes(2);
  });
});

describe("formatInviteTime", () => {
  const format = { date: "dd.mm.yyyy" as const, time: "24h" as const };
  const weekday = (day: number) =>
    new Intl.DateTimeFormat(undefined, { weekday: "short" }).format(
      new Date(2026, 11, day),
    );
  const mon = `${weekday(14)} 14.12.2026`;
  const tue = `${weekday(15)} 15.12.2026`;
  // Local moments, so the tests read the same in every timezone.
  const at = (day: number, hour: number) =>
    new Date(2026, 11, day, hour, 0).getTime() / 1000;
  const timed = (start: number, end: number | null) =>
    formatInviteTime({ kind: "timed", start, end }, format);

  it("names the day once when the event ends on it", () => {
    expect(timed(at(14, 9), at(14, 10))).toBe(`${mon} · 09:00 – 10:00`);
    expect(timed(at(14, 9), null)).toBe(`${mon} · 09:00`);
  });

  it("names both days when it runs past midnight", () => {
    expect(timed(at(14, 23), at(15, 1))).toBe(`${mon} 23:00 – ${tue} 01:00`);
  });

  it("shows all-day events by their days", () => {
    const allDay = (start: string, end: string) =>
      formatInviteTime({ kind: "allDay", start, end }, format);

    expect(allDay("2026-12-14", "2026-12-14")).toBe(`${mon} · All day`);
    expect(allDay("2026-12-14", "2026-12-15")).toBe(
      `${mon} – ${tue} · All day`,
    );
  });

  it("keeps a time of an unknown zone as written and names the zone", () => {
    const floating = (zone: string | null) =>
      formatInviteTime(
        {
          kind: "floating",
          start: "2026-12-14T09:00",
          end: "2026-12-14T10:00",
          zone,
        },
        format,
      );

    expect(floating("Customized Time Zone")).toBe(
      `${mon} · 09:00 – 10:00 (Customized Time Zone)`,
    );
    expect(floating(null)).toBe(`${mon} · 09:00 – 10:00`);
  });

  it("writes the day in words when the system decides", () => {
    const day = new Intl.DateTimeFormat(undefined, {
      weekday: "short",
      day: "numeric",
      month: "long",
      year: "numeric",
    }).format(new Date(2026, 11, 14));

    expect(
      formatInviteTime(
        { kind: "allDay", start: "2026-12-14", end: "2026-12-14" },
        { date: "system", time: "system" },
      ),
    ).toBe(`${day} · All day`);
  });

  it("starts an all-day event on its own day in any timezone", () => {
    const start = inviteStart({
      kind: "allDay",
      start: "2026-12-14",
      end: "2026-12-14",
    });

    expect([start.getMonth(), start.getDate()]).toEqual([11, 14]);
  });
});
