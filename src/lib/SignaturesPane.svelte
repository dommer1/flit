<script lang="ts">
  import { onMount } from "svelte";
  import {
    createSignature,
    deleteSignature,
    listSignatures,
    onSignaturesChanged,
    setSignatureAccounts,
    signaturePreview,
    updateSignature,
  } from "./api";
  import { pastedSignatureSource } from "./richtext";
  import type { Account, Signature } from "./types";
  import RichTextEditor from "./RichTextEditor.svelte";
  import SignaturePreview from "./SignaturePreview.svelte";

  let { accounts }: { accounts: Account[] } = $props();

  let signatures = $state<Signature[]>([]);
  let selectedId = $state<number | null>(null);
  let name = $state("");
  let bodyHtml = $state("");
  /** The signature is a pasted HTML block: shown, never edited. */
  let isHtml = $state(false);
  let htmlBody = $state("");
  /** The box waiting for ⌘V is open. */
  let pasting = $state(false);
  let error = $state<string | null>(null);

  const selected = $derived(
    signatures.find((sig) => sig.id === selectedId) ?? null,
  );
  /** Accounts currently defaulting to the selected signature. */
  const defaultFor = $derived(
    new Set(
      accounts
        .filter((account) => account.signatureId === selectedId)
        .map((account) => account.id),
    ),
  );
  const allChecked = $derived(
    accounts.length > 0 && accounts.every((a) => defaultFor.has(a.id)),
  );

  function select(sig: Signature) {
    selectedId = sig.id;
    name = sig.name;
    isHtml = sig.isHtml;
    htmlBody = sig.isHtml ? sig.body : "";
    pasting = false;
    error = null;
    // bodyHtml re-syncs from the remounted editor ({#key selectedId}).
  }

  async function pasteSignature(event: ClipboardEvent) {
    event.preventDefault();
    const source = pastedSignatureSource(
      event.clipboardData?.getData("text/html") ?? "",
      event.clipboardData?.getData("text/plain") ?? "",
    );
    if (!source) {
      error = "That is plain text, not HTML. Type it into the editor instead.";
      return;
    }
    const pastedFor = selectedId;
    error = null;
    try {
      const { html } = await signaturePreview(source, false);
      if (selectedId !== pastedFor) return;
      if (!html) {
        error = "Nothing usable was left of that HTML.";
        return;
      }
      htmlBody = html;
      isHtml = true;
      pasting = false;
    } catch (err) {
      error = String(err);
    }
  }

  function writeInstead() {
    isHtml = false;
    htmlBody = "";
  }

  /** Focus on arrival, so ⌘V works right away. */
  function grabFocus(node: HTMLElement) {
    node.focus();
  }

  async function refresh(keepSelection = true) {
    signatures = await listSignatures();
    const current = keepSelection
      ? signatures.find((sig) => sig.id === selectedId)
      : undefined;
    if (current) {
      // why: another window may have renamed it — refresh the form fields
      // only when the user isn't mid-edit on a different row.
      return;
    }
    if (signatures.length > 0) select(signatures[0]);
    else selectedId = null;
  }

  async function add() {
    error = null;
    try {
      const created = await createSignature("Signature");
      signatures = await listSignatures();
      select(created);
    } catch (err) {
      error = String(err);
    }
  }

  async function remove() {
    if (selectedId === null) return;
    error = null;
    try {
      await deleteSignature(selectedId);
      selectedId = null;
      await refresh(false);
    } catch (err) {
      error = String(err);
    }
  }

  async function save() {
    if (selectedId === null) return;
    error = null;
    const body = isHtml ? htmlBody : bodyHtml;
    try {
      await updateSignature(selectedId, name, body, isHtml);
      signatures = signatures.map((sig) =>
        sig.id === selectedId ? { ...sig, name, body, isHtml } : sig,
      );
    } catch (err) {
      error = String(err);
    }
  }

  /** Toggle one account's membership in the selected signature's defaults. */
  async function toggleAccount(accountId: number) {
    if (selectedId === null) return;
    const next = new Set(defaultFor);
    if (next.has(accountId)) next.delete(accountId);
    else next.add(accountId);
    await applyDefaults([...next]);
  }

  async function toggleAll() {
    await applyDefaults(allChecked ? [] : accounts.map((a) => a.id));
  }

  async function applyDefaults(accountIds: number[]) {
    if (selectedId === null) return;
    error = null;
    try {
      // The backend broadcasts accounts-changed; the parent refetches and
      // the checkboxes re-render from the new account rows.
      await setSignatureAccounts(selectedId, accountIds);
    } catch (err) {
      error = String(err);
    }
  }

  onMount(() => {
    void refresh(false);
    const unlisten = onSignaturesChanged(() => void refresh());
    return () => {
      void unlisten.then((stop) => stop());
    };
  });
</script>

<section class="pane">
  <aside class="sidebar">
    <ul class="list" aria-label="Signatures">
      {#each signatures as sig (sig.id)}
        <li>
          <button
            class="row"
            class:selected={sig.id === selectedId}
            onclick={() => select(sig)}
          >
            {sig.name}
          </button>
        </li>
      {/each}
    </ul>
    <div class="list-actions">
      <button aria-label="Add signature" onclick={add}>+</button>
      <button
        aria-label="Delete signature"
        disabled={selectedId === null}
        onclick={remove}
      >
        −
      </button>
    </div>
  </aside>

  <div class="detail">
    {#if selected}
      <div class="editor-card">
        <input
          class="name"
          aria-label="Signature name"
          bind:value={name}
          placeholder="Signature name"
        />
        {#if pasting}
          <textarea
            class="paste-box"
            aria-label="Paste HTML here"
            placeholder="Press ⌘V to paste the signature — its HTML code, or a signature copied from a web page or another app."
            use:grabFocus
            onpaste={pasteSignature}
          ></textarea>
        {/if}
        <!-- why hidden and not removed: closing the paste box must not lose
             what was typed. -->
        <div class="body" class:hidden={pasting}>
          {#if isHtml}
            <div class="html-body">
              <SignaturePreview html={htmlBody} />
              {#if htmlBody.includes('src="data:')}
                <p class="note">
                  Pictures embedded in the signature may not show for
                  recipients. A logo hosted at an https address will.
                </p>
              {/if}
            </div>
          {:else}
            {#key selectedId}
              <RichTextEditor
                initialHtml={selected.isHtml ? "" : selected.body}
                bind:html={bodyHtml}
                ariaLabel="Signature body"
              />
            {/key}
          {/if}
        </div>
        <div class="save-row">
          {#if pasting}
            <button class="plain" onclick={() => (pasting = false)}>
              Cancel
            </button>
          {:else}
            <button class="plain" onclick={() => (pasting = true)}>
              Paste HTML…
            </button>
            {#if isHtml}
              <button class="plain" onclick={writeInstead}>
                Write it instead
              </button>
            {/if}
          {/if}
          <button class="save" onclick={save} disabled={pasting}>Save</button>
        </div>
      </div>

      <fieldset class="defaults">
        <legend>Use this signature as default for:</legend>
        <label class="choice">
          <input type="checkbox" checked={allChecked} onchange={toggleAll} />
          All
        </label>
        {#each accounts as account (account.id)}
          <label class="choice">
            <input
              type="checkbox"
              checked={defaultFor.has(account.id)}
              onchange={() => void toggleAccount(account.id)}
            />
            {account.email}
          </label>
        {/each}
      </fieldset>
    {:else}
      <p class="empty">
        No signatures yet. Click + to create one, then pick it while writing
        a message.
      </p>
    {/if}

    {#if error}
      <p class="error" role="alert">{error}</p>
    {/if}
  </div>
</section>

<style>
  .pane {
    display: flex;
    flex: 1;
    min-height: 0;
  }

  /* Same master column as the accounts tab. */
  .sidebar {
    display: flex;
    flex-direction: column;
    width: 200px;
    flex-shrink: 0;
    border-right: 1px solid var(--hairline);
  }

  .list {
    flex: 1;
    margin: 0;
    padding: 12px 8px;
    overflow-y: auto;
    overflow-x: hidden;
    list-style: none;
  }

  .row {
    display: block;
    width: 100%;
    padding: 8px 10px;
    border: none;
    border-radius: 7px;
    background: none;
    font: inherit;
    font-size: 12.5px;
    font-weight: 600;
    text-align: left;
    color: var(--text-primary);
    cursor: default;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .row:hover:not(.selected) {
    background: var(--bg-hover);
  }

  .row.selected {
    background: var(--accent);
    color: var(--on-accent);
  }

  .list-actions {
    display: flex;
    gap: 4px;
    padding: 4px 10px 10px;
  }

  .list-actions button {
    width: 26px;
    height: 24px;
    border: 1px solid var(--border-chrome);
    border-radius: 6px;
    background: var(--bg-window);
    font: inherit;
    font-size: 14px;
    line-height: 1;
    color: var(--text-primary);
    cursor: default;
  }

  .list-actions button:hover:not(:disabled) {
    background: var(--bg-hover);
  }

  .list-actions button:disabled {
    opacity: 0.4;
  }

  .detail {
    display: flex;
    flex-direction: column;
    gap: 12px;
    flex: 1;
    min-width: 0;
    padding: 18px 22px;
    overflow-y: auto;
    overflow-x: hidden;
  }

  /* White editor box on the grouped-gray canvas. */
  .editor-card {
    display: flex;
    flex-direction: column;
    flex: 1;
    min-height: 0;
    border: 1px solid var(--hairline);
    border-radius: 8px;
    background: var(--bg-window);
    overflow: hidden;
  }

  .name {
    flex-shrink: 0;
    margin: 0 20px;
    padding: 10px 0;
    border: none;
    border-bottom: 1px solid var(--hairline);
    background: transparent;
    font: inherit;
    font-size: 13px;
    font-weight: 600;
    color: var(--text-primary);
  }

  .name:focus {
    outline: none;
  }

  .body {
    display: flex;
    flex-direction: column;
    flex: 1;
    min-height: 0;
  }

  .body.hidden {
    display: none;
  }

  .html-body {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 14px 20px;
  }

  .note {
    margin: 8px 0 0;
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .paste-box {
    flex: 1;
    min-height: 0;
    margin: 14px 20px;
    padding: 10px 12px;
    border: 1px dashed var(--border-chrome);
    border-radius: 8px;
    background: transparent;
    font: inherit;
    font-size: 12.5px;
    color: var(--text-primary);
    resize: none;
  }

  .plain {
    padding: 6px 12px;
    border: 1px solid var(--border-chrome);
    border-radius: 7px;
    background: var(--bg-window);
    font: inherit;
    font-size: 12.5px;
    color: var(--text-primary);
    cursor: default;
  }

  .plain:hover {
    background: var(--bg-hover);
  }

  .save:disabled {
    opacity: 0.45;
  }

  .save-row {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    flex-shrink: 0;
    padding: 8px 12px;
    border-top: 1px solid var(--hairline);
  }

  .save {
    margin-left: auto;
    padding: 6px 18px;
    border: none;
    border-radius: 7px;
    background: var(--accent);
    font: inherit;
    font-size: 12.5px;
    font-weight: 600;
    color: var(--on-accent);
    cursor: default;
  }

  .save:hover {
    filter: brightness(1.08);
  }

  .defaults {
    flex-shrink: 0;
    margin: 0;
    padding: 10px 14px;
    border: 1px solid var(--hairline);
    border-radius: 9px;
    background: var(--bg-window);
  }

  legend {
    padding: 0 4px;
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  .choice {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 3px 0;
    font-size: 13px;
    cursor: pointer;
  }

  .empty {
    margin: auto;
    max-width: 26rem;
    font-size: 13px;
    text-align: center;
    color: var(--text-secondary);
  }

  .error {
    flex-shrink: 0;
    margin: 0;
    font-size: 12px;
    color: var(--danger);
  }
</style>
