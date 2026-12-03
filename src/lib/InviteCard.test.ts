import { expect, it } from "vitest";
import { fireEvent, render } from "@testing-library/svelte";
import InviteCard from "./InviteCard.svelte";
import { formatInviteTime } from "./format";
import type { Invite, InvitePerson, InviteStatus } from "./types";

const person = (
  name: string | null,
  email: string,
  status: InviteStatus = "needsAction",
): InvitePerson => ({ name, email, status, optional: false });

const invite: Invite = {
  method: "request",
  cancelled: false,
  title: "Budget review",
  time: { kind: "timed", start: 1_797_235_200, end: 1_797_238_800 },
  recurring: false,
  location: "Room 2",
  link: {
    url: "https://meet.google.com/abc",
    host: "meet.google.com",
    meeting: true,
  },
  description: "Bring the numbers.",
  organizer: person("Sales", "sales@example.com"),
  attendees: [
    person("Jana", "jana@example.com", "accepted"),
    person(null, "peter@example.com"),
  ],
  rsvp: null,
};

const card = (changes: Partial<Invite> = {}) =>
  render(InviteCard, { props: { invite: { ...invite, ...changes } } });

it("shows what, when, where, who and the way in", () => {
  const view = card();

  view.getByText("Budget review");
  view.getByText(formatInviteTime(invite.time!));
  view.getByText("Room 2");
  // The organizer's address is shown, not only the name they chose.
  view.getByText("Sales <sales@example.com>");
  view.getByText("Jana");
  view.getByText("peter@example.com");
  view.getByText(/1 yes, 1 awaiting/);
  view.getByText("Bring the numbers.");

  const join = view.getByRole("link", { name: "Join · meet.google.com" });
  expect(join).toHaveAttribute("href", "https://meet.google.com/abc");
  // A new-window request: Rust denies it and opens the default browser.
  expect(join).toHaveAttribute("target", "_blank");
});

it("does not call an event page a meeting to join", () => {
  const view = card({
    link: {
      url: "https://example.com/e",
      host: "example.com",
      meeting: false,
    },
  });

  view.getByRole("link", { name: "Open link · example.com" });
});

it("marks a cancelled event and a repeating one", () => {
  const view = card({ cancelled: true, recurring: true, title: "" });

  view.getByText("Cancelled");
  view.getByText("(No title)");
  view.getByText("Repeating event");
});

it("says who answered in a reply", () => {
  const view = card({
    method: "reply",
    attendees: [person("Jana", "jana@example.com", "declined")],
  });

  view.getByText("Jana declined this invitation.");
  expect(view.queryByText("Guests")).toBeNull();
});

it("folds a long guest list until asked", async () => {
  const attendees = Array.from({ length: 6 }, (_, i) =>
    person(`Guest ${i}`, `g${i}@example.com`),
  );
  const view = card({ attendees });

  expect(view.queryByText("Guest 0")).toBeNull();
  await fireEvent.click(view.getByRole("button", { name: /6 guests/ }));
  view.getByText("Guest 0");
});

it("renders the sender's text as text, never as markup", () => {
  const hostile = '<img src="https://tracker.example/x.png">';
  const view = card({
    title: hostile,
    location: hostile,
    description: hostile,
  });

  expect(view.container.querySelector("img")).toBeNull();
  expect(view.getAllByText(hostile)).toHaveLength(3);
});
