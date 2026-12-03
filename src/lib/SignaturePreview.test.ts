import { beforeEach, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";

vi.mock("./api", () => ({
  signaturePreview: vi.fn(async (html: string, loadImages: boolean) => ({
    html,
    srcdoc: `<!doctype html><body>${html}${loadImages ? " loaded" : ""}</body>`,
    blockedImages: loadImages ? 0 : 1,
  })),
}));

import * as api from "./api";
import SignaturePreview from "./SignaturePreview.svelte";

beforeEach(() => vi.clearAllMocks());

const frame = () => screen.findByTitle("Signature preview");

it("shows the signature only inside a frame that cannot run scripts", async () => {
  const { container } = render(SignaturePreview, {
    props: { html: "<table><tr><td>Dominik</td></tr></table>" },
  });

  const shown = await frame();
  expect(shown).toHaveAttribute("sandbox", "allow-same-origin");
  expect(shown).toHaveAttribute("referrerpolicy", "no-referrer");
  expect(shown.getAttribute("srcdoc")).toContain("Dominik");
  // Nothing of the signature becomes an element of the app's own document.
  expect(container.querySelector("table")).toBeNull();
  expect(api.signaturePreview).toHaveBeenCalledWith(
    expect.stringContaining("Dominik"),
    false,
  );
});

it("loads remote images only when asked, and only for that signature", async () => {
  const { rerender } = render(SignaturePreview, { props: { html: "<p>a</p>" } });

  await fireEvent.click(
    await screen.findByRole("button", { name: "Load images" }),
  );

  await waitFor(() =>
    expect(api.signaturePreview).toHaveBeenCalledWith("<p>a</p>", true),
  );
  await waitFor(() =>
    expect(screen.queryByRole("button", { name: "Load images" })).toBeNull(),
  );

  await rerender({ html: "<p>b</p>" });

  await waitFor(() =>
    expect(api.signaturePreview).toHaveBeenLastCalledWith("<p>b</p>", false),
  );
});
