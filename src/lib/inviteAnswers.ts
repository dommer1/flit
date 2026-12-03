// Invite answers given this run, by message id.
//
// why app-wide and not state of the card: an answer waits out the undo
// window, and the card may be closed before it is sent or undone.

import { SvelteMap } from "svelte/reactivity";
import { onSendFinished, onSendUndone, respondToInvite } from "./api";
import type { InviteResponse } from "./types";

/** Still in its undo window or on the wire. `sendId` is null until the
 * backend has queued it. */
const pending = new SvelteMap<
  number,
  { sendId: number | null; response: InviteResponse }
>();

/** Delivered — a body cached before then does not say so yet. */
const delivered = new SvelteMap<number, InviteResponse>();

/** The answer given to a message's invite this run, if any. */
export function answerGiven(messageId: number): InviteResponse | undefined {
  return pending.get(messageId)?.response ?? delivered.get(messageId);
}

/** The send is over: delivered, or never going to be. */
function settle(sendId: number, sent: boolean) {
  for (const [messageId, answer] of pending) {
    if (answer.sendId !== sendId) continue;
    if (sent) delivered.set(messageId, answer.response);
    pending.delete(messageId);
  }
}

let listening: Promise<unknown> | null = null;

/** Queue an answer; rejects when it cannot be sent at all. */
export async function answerInvite(
  messageId: number,
  response: InviteResponse,
): Promise<void> {
  listening ??= Promise.all([
    onSendUndone((event) => settle(event.id, false)),
    onSendFinished((event) => settle(event.id, event.error === null)),
  ]);
  const before = pending.get(messageId);
  // Shown at once; the backend replaces an answer still waiting.
  pending.set(messageId, { sendId: null, response });
  try {
    await listening;
    const sendId = await respondToInvite(messageId, response);
    pending.set(messageId, { sendId, response });
  } catch (error) {
    if (before) pending.set(messageId, before);
    else pending.delete(messageId);
    throw error;
  }
}
