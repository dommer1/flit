import { expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/svelte";
import type { Account, NewAccount } from "./types";

const accounts: Account[] = [
  {
    id: 1,
    name: "Personal",
    email: "domco@example.com",
    imapHost: "imap.example.com",
    imapPort: 993,
    smtpHost: "smtp.example.com",
    smtpPort: 587,
    username: "domco@example.com",
    lastError: null,
    checkedAt: 1751900000,
    color: null,
    signatureId: null,
    notifyEnabled: null,
    notifySound: null,
    defaultAliasId: null,
    auth: "password",
  },
  {
    id: 2,
    name: "Work",
    email: "hello@vocalio.sk",
    imapHost: "imap.vocalio.sk",
    imapPort: 993,
    smtpHost: "smtp.vocalio.sk",
    smtpPort: 587,
    username: "hello@vocalio.sk",
    lastError: null,
    checkedAt: 1751900000,
    color: null,
    signatureId: null,
    notifyEnabled: null,
    notifySound: null,
    defaultAliasId: null,
    auth: "password",
  },
];

vi.mock("./api", () => ({
  listAccounts: vi.fn(async () => accounts),
  listAliases: vi.fn(async () => []),
  addAlias: vi.fn(async () => null),
  updateAlias: vi.fn(async () => undefined),
  deleteAlias: vi.fn(async () => undefined),
  setDefaultAlias: vi.fn(async () => undefined),
  addAccount: vi.fn(async (account: NewAccount, _password: string) => ({
    id: 99,
    ...account,
  })),
  deleteAccount: vi.fn(async () => undefined),
  setAccountColor: vi.fn(async () => undefined),
  testConnection: vi.fn(async () => undefined),
  oauthProviders: vi.fn(async () => ["google"]),
  addOAuthAccount: vi.fn(async (_provider: string, _name: string) => ({
    ...accounts[0],
    id: 100,
    name: "jan@gmail.com",
    email: "jan@gmail.com",
    auth: "google",
  })),
  cancelOAuthSignIn: vi.fn(async () => undefined),
  reconnectAccount: vi.fn(async () => undefined),
  confirmAccountDeletion: vi.fn(async () => true),
  closeSettings: vi.fn(async () => undefined),
  onAccountsChanged: vi.fn(async () => () => {}),
  getRemoteImagePolicy: vi.fn(async () => "ask"),
  setRemoteImagePolicy: vi.fn(async () => undefined),
  getAvatarLookupEnabled: vi.fn(async () => false),
  setAvatarLookupEnabled: vi.fn(async () => undefined),
  getLlmSummaryEnabled: vi.fn(async () => false),
  setLlmSummaryEnabled: vi.fn(async () => undefined),
  llmStatus: vi.fn(async () => ({
    enabled: false,
    activeModel: null,
    ready: false,
    models: [],
  })),
  setLlmModel: vi.fn(async () => undefined),
  getLlmSummaryLanguage: vi.fn(async () => "auto"),
  setLlmSummaryLanguage: vi.fn(async () => undefined),
  downloadLlmModel: vi.fn(async () => undefined),
  cancelLlmDownload: vi.fn(async () => undefined),
  removeLlmModel: vi.fn(async () => undefined),
  onLlmDownloadProgress: vi.fn(async () => () => {}),
  onLlmModelsChanged: vi.fn(async () => () => {}),
  getSwipeActions: vi.fn(async () => ({
    left: "archive",
    right: "toggleRead",
  })),
  setSwipeActions: vi.fn(async () => undefined),
  getAppearance: vi.fn(async () => "system"),
  setAppearance: vi.fn(async () => undefined),
  getThreadOrder: vi.fn(async () => "newestLast"),
  setThreadOrder: vi.fn(async () => undefined),
  getDateTimeFormat: vi.fn(async () => ({ date: "system", time: "system" })),
  setDateTimeFormat: vi.fn(async () => undefined),
  getNotificationSettings: vi.fn(async () => ({
    enabled: true,
    sound: "default",
    syncIntervalMinutes: 3,
  })),
  setNotificationSettings: vi.fn(async () => undefined),
  setAccountNotifications: vi.fn(async () => undefined),
  getShortcuts: vi.fn(async () => [
    { action: "reply", combo: "Meta+R", defaultCombo: "Meta+R" },
  ]),
  setShortcut: vi.fn(async () => []),
  resetShortcuts: vi.fn(async () => []),
}));

import * as api from "./api";
import { formatFullDate } from "./format";
import SettingsWindow from "./SettingsWindow.svelte";

// why: every field is `required` and jsdom enforces constraint validation —
// a partially filled form never fires submit.
async function fillAccountForm() {
  await fireEvent.click(screen.getByLabelText("Add account"));
  await fireEvent.input(screen.getByLabelText("Name"), {
    target: { value: "New" },
  });
  await fireEvent.input(screen.getByLabelText("Email"), {
    target: { value: "new@example.com" },
  });
  await fireEvent.input(screen.getByLabelText("IMAP host"), {
    target: { value: "imap.new.com" },
  });
  await fireEvent.input(screen.getByLabelText("SMTP host"), {
    target: { value: "smtp.new.com" },
  });
  await fireEvent.input(screen.getByLabelText("Username"), {
    target: { value: "new@example.com" },
  });
  await fireEvent.input(screen.getByLabelText("Password"), {
    target: { value: "pw" },
  });
  await fireEvent.click(screen.getByRole("button", { name: "Verify & Save" }));
}

it("loads accounts and shows the first one's details", async () => {
  render(SettingsWindow);

  expect(
    await screen.findByText("imap.example.com:993"),
  ).toBeInTheDocument();
  expect(screen.getByText("smtp.example.com:587")).toBeInTheDocument();
});

it("adds an account through the form", async () => {
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fillAccountForm();

  expect(api.testConnection).toHaveBeenCalledWith(
    expect.objectContaining({ name: "New", imapHost: "imap.new.com" }),
    "pw",
  );
  expect(api.addAccount).toHaveBeenCalledWith(
    expect.objectContaining({ name: "New", imapHost: "imap.new.com" }),
    "pw",
  );
  // the pane refreshed and left the add form — the detail view is back
  expect(
    await screen.findByText("imap.example.com:993"),
  ).toBeInTheDocument();
  expect(
    screen.queryByRole("button", { name: "Verify & Save" }),
  ).not.toBeInTheDocument();
});

it("adds a Google account through the browser sign-in", async () => {
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fireEvent.click(screen.getByLabelText("Add account"));
  await fireEvent.click(
    await screen.findByRole("button", { name: "Sign in with Google" }),
  );

  expect(api.addOAuthAccount).toHaveBeenCalledWith("google", "");
  // the pane refreshed and left the add form
  expect(
    await screen.findByText("imap.example.com:993"),
  ).toBeInTheDocument();
  expect(
    screen.queryByRole("button", { name: "Sign in with Google" }),
  ).not.toBeInTheDocument();
});

it("says nothing when the user cancels a Google sign-in", async () => {
  vi.mocked(api.addOAuthAccount).mockRejectedValueOnce(
    "sign-in error: sign-in cancelled",
  );
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fireEvent.click(screen.getByLabelText("Add account"));
  await fireEvent.click(
    await screen.findByRole("button", { name: "Sign in with Google" }),
  );

  expect(
    await screen.findByRole("button", { name: "Sign in with Google" }),
  ).toBeEnabled();
  expect(screen.queryByRole("alert")).not.toBeInTheDocument();
});

it("signs a Google account in again and reloads the list", async () => {
  vi.mocked(api.listAccounts).mockResolvedValueOnce([
    { ...accounts[0], auth: "google", lastError: "sign-in expired" },
  ]);
  vi.mocked(api.listAccounts).mockClear();
  render(SettingsWindow);

  await fireEvent.click(
    await screen.findByRole("button", { name: "Sign in again" }),
  );

  expect(api.reconnectAccount).toHaveBeenCalledWith(1);
  await vi.waitFor(() => expect(api.listAccounts).toHaveBeenCalledTimes(2));
});

it("does not save the account when verification fails", async () => {
  vi.mocked(api.testConnection).mockRejectedValueOnce("imap error: login: no");
  vi.mocked(api.addAccount).mockClear();
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fillAccountForm();

  expect(await screen.findByRole("alert")).toHaveTextContent(
    "imap error: login: no",
  );
  expect(api.addAccount).not.toHaveBeenCalled();
  expect(
    screen.getByRole("button", { name: "Verify & Save" }),
  ).toBeInTheDocument();
});

it("deletes the selected account after native confirmation", async () => {
  render(SettingsWindow);
  await screen.findByText("Work");

  await fireEvent.click(screen.getByText("Work"));
  await fireEvent.click(screen.getByLabelText("Delete account"));

  expect(api.confirmAccountDeletion).toHaveBeenCalledWith(
    expect.objectContaining({ id: 2, name: "Work" }),
  );
  expect(api.deleteAccount).toHaveBeenCalledWith(2);
});

it("keeps the account when the confirmation is declined", async () => {
  vi.mocked(api.confirmAccountDeletion).mockResolvedValueOnce(false);
  vi.mocked(api.deleteAccount).mockClear();
  render(SettingsWindow);
  await screen.findByText("Work");

  await fireEvent.click(screen.getByText("Work"));
  await fireEvent.click(screen.getByLabelText("Delete account"));

  expect(api.confirmAccountDeletion).toHaveBeenCalled();
  expect(api.deleteAccount).not.toHaveBeenCalled();
});

it("shows an error and keeps the form open when adding fails", async () => {
  vi.mocked(api.addAccount).mockRejectedValueOnce("keychain says no");
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fillAccountForm();

  expect(await screen.findByRole("alert")).toHaveTextContent(
    "keychain says no",
  );
  expect(screen.getByRole("button", { name: "Verify & Save" })).toBeInTheDocument();
});

it("shows the stored remote-image policy on the privacy tab", async () => {
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fireEvent.click(screen.getByRole("button", { name: "Privacy" }));

  expect(await screen.findByLabelText("Ask for each message")).toBeChecked();
  expect(screen.getByLabelText("Never load")).not.toBeChecked();
  // the accounts pane is gone while the privacy tab is active
  expect(screen.queryByText("imap.example.com:993")).not.toBeInTheDocument();
});

it("saves a remote-image policy change", async () => {
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "Privacy" }));
  await screen.findByLabelText("Always load");

  await fireEvent.click(screen.getByLabelText("Always load"));

  expect(api.setRemoteImagePolicy).toHaveBeenCalledWith("always");
});

it("shows sender avatar lookups switched off by default", async () => {
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "Privacy" }));

  expect(
    await screen.findByLabelText("Look up sender icons online"),
  ).not.toBeChecked();
});

it("saves switching sender avatar lookups on", async () => {
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "Privacy" }));
  const box = await screen.findByLabelText("Look up sender icons online");

  await fireEvent.click(box);

  expect(api.setAvatarLookupEnabled).toHaveBeenCalledWith(true);
});

it("shows the stored swipe actions on the swipes tab", async () => {
  vi.mocked(api.getSwipeActions).mockResolvedValueOnce({
    left: "trash",
    right: "reply",
  });
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fireEvent.click(screen.getByRole("button", { name: "Swipes" }));

  expect(await screen.findByLabelText("Swipe left")).toHaveValue("trash");
  expect(screen.getByLabelText("Swipe right")).toHaveValue("reply");
  // conversation order lives on the General tab, not here
  expect(screen.queryByLabelText("Message order")).not.toBeInTheDocument();
});

it("shows the keyboard shortcuts on the shortcuts tab", async () => {
  render(SettingsWindow);

  await fireEvent.click(screen.getByRole("button", { name: "Shortcuts" }));

  expect(
    await screen.findByRole("button", { name: "Change shortcut for Reply" }),
  ).toHaveTextContent("⌘R");
  // Privacy is still its own tab, not the fallback under Shortcuts.
  expect(
    screen.queryByText("Remote images in messages"),
  ).not.toBeInTheDocument();
});

it("saves a swipe action change", async () => {
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "Swipes" }));
  const left = await screen.findByLabelText("Swipe left");

  await fireEvent.change(left, { target: { value: "reply" } });

  expect(api.setSwipeActions).toHaveBeenCalledWith({
    left: "reply",
    right: "toggleRead",
  });
});

it("picks the appearance from the segmented control on the General tab", async () => {
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "General" }));
  screen.getByRole("radiogroup", { name: "Appearance" });
  expect(await screen.findByRole("radio", { name: "System" })).toHaveAttribute(
    "aria-checked",
    "true",
  );

  await fireEvent.click(screen.getByRole("radio", { name: "Dark" }));

  expect(api.setAppearance).toHaveBeenCalledWith("dark");
  expect(screen.getByRole("radio", { name: "Dark" })).toHaveAttribute(
    "aria-checked",
    "true",
  );
  expect(screen.getByRole("radio", { name: "System" })).toHaveAttribute(
    "aria-checked",
    "false",
  );
});

it("saves the conversation order change on the General tab", async () => {
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "General" }));
  const order = await screen.findByLabelText("Message order");
  expect(order).toHaveValue("newestLast");

  await fireEvent.change(order, { target: { value: "newestFirst" } });

  expect(api.setThreadOrder).toHaveBeenCalledWith("newestFirst");
});

it("saves each half of the date and time format on its own", async () => {
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "General" }));
  const dateFormat = await screen.findByLabelText("Date");
  expect(dateFormat).toHaveValue("system");

  await fireEvent.change(dateFormat, { target: { value: "dd.mm.yyyy" } });

  expect(api.setDateTimeFormat).toHaveBeenCalledWith({
    date: "dd.mm.yyyy",
    time: "system",
  });

  // Picking a clock keeps the date pattern just chosen.
  await fireEvent.change(screen.getByLabelText("Time"), {
    target: { value: "24h" },
  });

  expect(api.setDateTimeFormat).toHaveBeenCalledWith({
    date: "dd.mm.yyyy",
    time: "24h",
  });
});

it("previews the format the pickers are set to", async () => {
  vi.mocked(api.getDateTimeFormat).mockResolvedValueOnce({
    date: "yyyy-mm-dd",
    time: "24h",
  });
  render(SettingsWindow);
  await fireEvent.click(screen.getByRole("button", { name: "General" }));

  // The sample is today at a fixed 14:30, so it never reads as stale and
  // the expected text stays computable here.
  const sample = new Date();
  sample.setHours(14, 30, 0, 0);
  const expected = formatFullDate(sample.toISOString(), {
    date: "yyyy-mm-dd",
    time: "24h",
  });
  expect(await screen.findByText(`Dates show as ${expected}.`)).toBeVisible();
});

it("shows per-account rows on the notifications tab", async () => {
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fireEvent.click(
    screen.getByRole("button", { name: "Notifications" }),
  );

  expect(
    await screen.findByLabelText("Notifications for domco@example.com"),
  ).toBeChecked();
  expect(screen.getByLabelText("Sound for hello@vocalio.sk")).toHaveValue("");
});

it("closes the window on escape", async () => {
  render(SettingsWindow);
  await screen.findByText("imap.example.com:993");

  await fireEvent.keyDown(window, { key: "Escape" });

  expect(api.closeSettings).toHaveBeenCalled();
});
