<script lang="ts">
  // SECURITY: everything shown here was written by the sender. It is rendered
  // as text only (never {@html}), and the one link comes from the backend
  // already checked to be http(s) and named by its real host.
  import { formatInviteTime, inviteStart } from "./format";
  import { answerGiven, answerInvite } from "./inviteAnswers";
  import type {
    Invite,
    InvitePerson,
    InviteResponse,
    InviteStatus,
  } from "./types";

  let { invite, messageId }: { invite: Invite; messageId: number } = $props();

  const CHOICES: [InviteResponse, string][] = [
    ["accepted", "Yes"],
    ["declined", "No"],
    ["tentative", "Maybe"],
  ];

  let chosen = $derived(
    answerGiven(messageId) ?? invite.rsvp?.response ?? null,
  );
  // why with the id: the card is reused when another message is opened.
  let failure = $state<{ messageId: number; reason: string } | null>(null);

  async function answerWith(response: InviteResponse) {
    if (response === chosen) return;
    const id = messageId;
    failure = null;
    try {
      await answerInvite(id, response);
    } catch (error) {
      failure = { messageId: id, reason: String(error) };
    }
  }

  /** Longer guest lists start folded. */
  const OPEN_GUESTS = 5;

  const MARKS: Record<InviteStatus, [string, string]> = {
    accepted: ["✓", "Accepted"],
    declined: ["✗", "Declined"],
    tentative: ["?", "Maybe"],
    needsAction: ["·", "No answer yet"],
  };

  const ANSWERS: Record<InviteStatus, string> = {
    accepted: "accepted",
    declined: "declined",
    tentative: "tentatively accepted",
    needsAction: "answered",
  };

  const named = (person: InvitePerson) => person.name ?? person.email;

  let start = $derived(invite.time ? inviteStart(invite.time) : null);
  let month = $derived(
    start
      ? new Intl.DateTimeFormat(undefined, { month: "short" }).format(start)
      : "",
  );

  // A reply carries the one attendee who answered.
  let answer = $derived.by(() => {
    const from = invite.method === "reply" ? invite.attendees[0] : undefined;
    return from
      ? `${named(from)} ${ANSWERS[from.status]} this invitation.`
      : null;
  });

  let guestSummary = $derived(
    (
      [
        ["accepted", "yes"],
        ["declined", "no"],
        ["tentative", "maybe"],
        ["needsAction", "awaiting"],
      ] as const
    )
      .map(([status, label]) => {
        const count = invite.attendees.filter(
          (person) => person.status === status,
        ).length;
        return count > 0 ? `${count} ${label}` : null;
      })
      .filter(Boolean)
      .join(", "),
  );

  let toggledGuests = $state<boolean | null>(null);
  let showGuests = $derived(
    toggledGuests ?? invite.attendees.length <= OPEN_GUESTS,
  );

  let wholeDescription = $state(false);
  let longDescription = $derived(
    invite.description !== null &&
      (invite.description.length > 400 ||
        invite.description.split("\n").length > 6),
  );
</script>

<div class="invite" role="group" aria-label="Meeting invite">
  <div class="top">
    {#if start}
      <div class="tile" aria-hidden="true">
        <span class="month">{month}</span>
        <span class="day">{start.getDate()}</span>
      </div>
    {/if}
    <div class="what">
      <p class="title">
        {#if invite.cancelled}
          <span class="cancelled">Cancelled</span>
        {/if}
        <span>{invite.title || "(No title)"}</span>
      </p>
      {#if invite.time}
        <p>{formatInviteTime(invite.time)}</p>
      {/if}
      {#if invite.recurring}
        <p class="muted">Repeating event</p>
      {/if}
      {#if invite.location}
        <p>{invite.location}</p>
      {/if}
      {#if invite.link}
        <!-- A new-window request: Rust denies it and hands the URL to the
             default browser (on_new_window in lib.rs). -->
        <a
          class="link"
          href={invite.link.url}
          title={invite.link.url}
          target="_blank"
          rel="noreferrer"
        >
          {invite.link.meeting ? "Join" : "Open link"} · {invite.link.host}
        </a>
      {/if}
    </div>
  </div>

  {#if answer}
    <p class="answer">{answer}</p>
  {/if}

  {#if invite.rsvp && invite.organizer}
    <div class="rsvp">
      <span class="label">Going?</span>
      <div class="choices">
        {#each CHOICES as [response, label] (response)}
          <button
            class:chosen={chosen === response}
            aria-pressed={chosen === response}
            onclick={() => answerWith(response)}
          >
            {label}
          </button>
        {/each}
      </div>
      <!-- The address is the sender's to choose: say where mail will go. -->
      <span class="muted">
        Your answer is emailed to {invite.organizer.email}
      </span>
    </div>
    {#if failure?.messageId === messageId}
      <p class="failure" role="alert">Couldn't answer: {failure.reason}</p>
    {/if}
  {/if}

  {#if invite.organizer}
    <div class="row">
      <span class="label">Organizer</span>
      <span class="value">
        {invite.organizer.name
          ? `${invite.organizer.name} <${invite.organizer.email}>`
          : invite.organizer.email}
      </span>
    </div>
  {/if}
  {#if invite.method !== "reply" && invite.attendees.length > 0}
    <div class="row">
      <span class="label">Guests</span>
      <div class="value">
        <button
          class="toggle"
          aria-expanded={showGuests}
          onclick={() => (toggledGuests = !showGuests)}
        >
          {invite.attendees.length}
          {invite.attendees.length === 1 ? "guest" : "guests"} · {guestSummary}
        </button>
        {#if showGuests}
          <ul>
            <!-- why keyed by index: a list may name one address twice. -->
            {#each invite.attendees as person, index (index)}
              <li title={person.email}>
                <span
                  class="mark {person.status}"
                  role="img"
                  aria-label={MARKS[person.status][1]}
                >
                  {MARKS[person.status][0]}
                </span>
                <span>{named(person)}</span>
                {#if person.optional}
                  <span class="muted">optional</span>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
      </div>
    </div>
  {/if}

  {#if invite.description}
    <p
      class="description"
      class:clamped={longDescription && !wholeDescription}
    >
      {invite.description}
    </p>
    {#if longDescription}
      <button
        class="toggle"
        onclick={() => (wholeDescription = !wholeDescription)}
      >
        {wholeDescription ? "Show less" : "Show more"}
      </button>
    {/if}
  {/if}
</div>

<style>
  .invite {
    margin-top: 12px;
    padding: 12px 14px;
    border: 1px solid var(--card-border);
    border-radius: 8px;
    background: var(--bg-thread);
    font-size: 12.5px;
    color: var(--text-primary);
    overflow-wrap: anywhere;
    user-select: text;
  }

  p {
    margin: 2px 0 0;
  }

  .top {
    display: flex;
    gap: 14px;
  }

  .tile {
    display: flex;
    flex-direction: column;
    align-items: center;
    flex-shrink: 0;
    align-self: flex-start;
    width: 48px;
    padding: 5px 0 6px;
    border: 1px solid var(--card-border-strong);
    border-radius: 8px;
    background: var(--bg-card);
    user-select: none;
  }

  .month {
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--accent);
  }

  .day {
    font-size: 20px;
    font-weight: 600;
    line-height: 1.15;
  }

  .what {
    min-width: 0;
  }

  .title {
    margin: 0;
    font-size: 14px;
    font-weight: 600;
  }

  .cancelled {
    margin-right: 6px;
    padding: 1px 7px;
    border-radius: 9px;
    border: 1px solid var(--danger);
    font-size: 10.5px;
    color: var(--danger);
  }

  .muted {
    color: var(--text-secondary);
  }

  .link {
    display: inline-block;
    margin-top: 8px;
    padding: 3px 12px;
    border: 1px solid var(--card-border-strong);
    border-radius: 6px;
    background: var(--bg-card);
    font-weight: 600;
    color: var(--accent);
    text-decoration: none;
  }

  .link:hover {
    background: var(--bg-hover);
  }

  .answer {
    margin-top: 10px;
    font-weight: 600;
  }

  .rsvp {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    margin-top: 12px;
  }

  .choices {
    display: flex;
    gap: 6px;
  }

  .choices button {
    min-width: 62px;
    padding: 3px 12px;
    border: 1px solid var(--card-border-strong);
    border-radius: 6px;
    background: var(--bg-card);
    font: inherit;
    font-weight: 600;
    color: var(--text-primary);
    cursor: pointer;
  }

  .choices button:hover {
    background: var(--bg-hover);
  }

  .choices button.chosen {
    border-color: var(--accent);
    background: var(--accent);
    color: #fff;
  }

  .failure {
    margin-top: 6px;
    color: var(--danger);
  }

  .row {
    display: flex;
    gap: 10px;
    margin-top: 10px;
  }

  .label {
    flex-shrink: 0;
    width: 62px;
    color: var(--text-secondary);
  }

  .value {
    min-width: 0;
  }

  .toggle {
    padding: 0;
    border: none;
    background: none;
    font: inherit;
    text-align: left;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .toggle:hover {
    color: var(--text-primary);
  }

  ul {
    margin: 4px 0 0;
    padding: 0;
    list-style: none;
  }

  li {
    display: flex;
    align-items: baseline;
    gap: 6px;
    margin-top: 2px;
  }

  .mark {
    flex-shrink: 0;
    width: 12px;
    text-align: center;
    font-weight: 700;
    color: var(--text-secondary);
  }

  .mark.accepted {
    color: #34c759;
  }

  .mark.declined {
    color: var(--danger);
  }

  .description {
    margin-top: 10px;
    white-space: pre-wrap;
  }

  .description.clamped {
    display: -webkit-box;
    overflow: hidden;
    -webkit-box-orient: vertical;
    -webkit-line-clamp: 6;
    line-clamp: 6;
  }
</style>
