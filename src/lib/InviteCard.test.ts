import { expect, it, vi } from "vitest";
import { fireEvent, render, waitFor } from "@testing-library/svelte";
import InviteCard from "./InviteCard.svelte";
import { formatInviteTime } from "./format";
import type {
  Invite,
  InvitePerson,
  InviteResponse,
  InviteStatus,
  SendEvent,
} from "./types";

// What the backend's events would call.
const events = vi.hoisted(() => ({
  undone: (_: SendEvent) => {},
  finished: (_: SendEvent) => {},
}));

vi.mock("./api", () => ({
  respondToInvite: vi.fn(),
  onSendUndone: vi.fn(async (callback: (event: SendEvent) => void) => {
    events.undone = callback;
    return () => {};
  }),
  onSendFinished: vi.fn(async (callback: (event: SendEvent) => void) => {
    events.finished = callback;
    return () => {};
  }),
}));

import * as api from "./api";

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

const card = (changes: Partial<Invite> = {}, messageId = 1) =>
  render(InviteCard, {
    props: { invite: { ...invite, ...changes }, messageId },
  });

/** A card that asks for an answer. Answers are remembered per message for
 * the whole run, so each test takes a message id of its own. */
const asked = (messageId: number, response: InviteResponse | null = null) =>
  card({ rsvp: { response } }, messageId);

const event = (id: number, error: string | null = null): SendEvent => ({
  id,
  subject: "Accepted: Budget review",
  error,
  undoMs: 0,
});

/** Which answer the card shows as given. */
function chosen(view: ReturnType<typeof card>): string | null {
  return (
    ["Yes", "No", "Maybe"].find(
      (name) =>
        view.getByRole("button", { name }).getAttribute("aria-pressed") ===
        "true",
    ) ?? null
  );
}

const click = (view: ReturnType<typeof card>, name: string) =>
  fireEvent.click(view.getByRole("button", { name }));

it("offers no answer buttons when nothing is asked", () => {
  const view = card();

  expect(view.queryByRole("button", { name: "Yes" })).toBeNull();
});

it("sends an answer and says where it goes", async () => {
  vi.mocked(api.respondToInvite).mockResolvedValueOnce(11);
  const view = asked(11);
  view.getByText("Your answer is emailed to sales@example.com");
  expect(chosen(view)).toBeNull();

  await click(view, "Yes");

  await waitFor(() =>
    expect(api.respondToInvite).toHaveBeenCalledWith(11, "accepted"),
  );
  expect(chosen(view)).toBe("Yes");
});

it("shows the answer already sent and does not send it twice", async () => {
  vi.mocked(api.respondToInvite).mockClear();
  const view = asked(12, "tentative");
  expect(chosen(view)).toBe("Maybe");

  await click(view, "Maybe");

  expect(api.respondToInvite).not.toHaveBeenCalled();
});

it("goes back to the sent answer when the new one is undone", async () => {
  vi.mocked(api.respondToInvite).mockResolvedValueOnce(13);
  const view = asked(13, "accepted");
  await click(view, "No");
  await waitFor(() => expect(chosen(view)).toBe("No"));

  events.undone(event(13));

  await waitFor(() => expect(chosen(view)).toBe("Yes"));
});

it("keeps a delivered answer when the message is opened again", async () => {
  vi.mocked(api.respondToInvite).mockResolvedValueOnce(14);
  const first = asked(14);
  await click(first, "No");
  await waitFor(() => expect(api.respondToInvite).toHaveBeenCalled());
  events.finished(event(14));
  first.unmount();

  // The cached body may still say nothing was answered.
  expect(chosen(asked(14))).toBe("No");
});

it("takes an answer back when the send fails", async () => {
  vi.mocked(api.respondToInvite).mockResolvedValueOnce(15);
  const view = asked(15);
  await click(view, "Yes");
  await waitFor(() => expect(chosen(view)).toBe("Yes"));

  events.finished(event(15, "smtp error: no"));

  await waitFor(() => expect(chosen(view)).toBeNull());
});

it("says why an answer could not be queued", async () => {
  vi.mocked(api.respondToInvite).mockRejectedValueOnce(
    "this invitation cannot be answered",
  );
  const view = asked(16);

  await click(view, "Yes");

  expect((await view.findByRole("alert")).textContent).toContain(
    "cannot be answered",
  );
  expect(chosen(view)).toBeNull();
});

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
