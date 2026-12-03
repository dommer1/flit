<script lang="ts">
  import { signaturePreview } from "./api";
  import type { SignaturePreview } from "./types";

  /** The only way a pasted HTML signature reaches the screen. */
  let { html }: { html: string } = $props();

  let preview = $state<SignaturePreview | null>(null);
  let error = $state<string | null>(null);
  // why the html and not a flag: the click allows the images of the
  // signature on screen, not of whatever is pasted next.
  let imagesAllowedFor = $state<string | null>(null);

  $effect(() => {
    const source = html;
    const loadImages = imagesAllowedFor === source;
    let stale = false;
    signaturePreview(source, loadImages).then(
      (next) => {
        if (!stale) preview = next;
      },
      (err: unknown) => {
        if (!stale) error = String(err);
      },
    );
    return () => {
      stale = true;
    };
  });

  function fit(event: Event) {
    const frame = event.currentTarget as HTMLIFrameElement;
    const root = frame.contentDocument?.documentElement;
    if (!root) return;
    // Shrink first: scrollHeight never reports less than the frame itself.
    frame.style.height = "0px";
    frame.style.height = `${root.scrollHeight}px`;
  }
</script>

<div class="signature-preview">
  {#if preview}
    <!-- SECURITY: sandboxed like a message body, never allow-scripts
         (CLAUDE.md hard rule). allow-same-origin only measures the height. -->
    <iframe
      title="Signature preview"
      sandbox="allow-same-origin"
      referrerpolicy="no-referrer"
      srcdoc={preview.srcdoc}
      onload={fit}
    ></iframe>
    {#if preview.blockedImages > 0 && imagesAllowedFor !== html}
      <button type="button" onclick={() => (imagesAllowedFor = html)}>
        Load images
      </button>
    {/if}
  {:else if error}
    <p role="alert">{error}</p>
  {/if}
</div>

<style>
  .signature-preview {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 4px;
  }

  iframe {
    display: block;
    width: 100%;
    height: 80px;
    border: none;
    border-radius: 6px;
    /* Signature colours are chosen for a white page, dark mode included. */
    background: #ffffff;
    /* A click belongs to whatever holds the preview, not to its links. */
    pointer-events: none;
  }

  button {
    padding: 2px 8px;
    border: 1px solid var(--border-chrome);
    border-radius: 6px;
    background: var(--bg-window);
    font: inherit;
    font-size: 11px;
    color: var(--text-secondary);
    cursor: default;
  }

  p {
    margin: 0;
    font-size: 12px;
    color: var(--danger);
  }
</style>
