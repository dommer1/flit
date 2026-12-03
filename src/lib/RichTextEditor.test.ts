import { expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";

vi.mock("./api", () => ({
  signaturePreview: vi.fn(async (html: string) => ({
    html,
    srcdoc: html,
    blockedImages: 0,
  })),
}));

import { signatureBlock } from "./htmlSignature";
import RichTextEditor from "./RichTextEditor.svelte";

it("renders the initial text as editable content", async () => {
  render(RichTextEditor, { props: { initialText: "hello\nworld" } });

  const box = await screen.findByRole("textbox", { name: "Message body" });
  expect(box).toHaveTextContent("hello");
  expect(box).toHaveTextContent("world");
  // One paragraph per input line, so the line structure survives.
  expect(box.querySelectorAll("p")).toHaveLength(2);
});

it("marks the bold control active once toggled", async () => {
  render(RichTextEditor, { props: { initialText: "hi" } });

  const bold = await screen.findByRole("button", { name: "Bold" });
  expect(bold).not.toHaveClass("active");

  await fireEvent.click(bold);

  expect(screen.getByRole("button", { name: "Bold" })).toHaveClass("active");
});

it("wraps the current paragraph when toggling a bullet list", async () => {
  render(RichTextEditor, { props: { initialText: "hi" } });

  await fireEvent.click(
    await screen.findByRole("button", { name: "Bullet list" }),
  );

  const box = screen.getByRole("textbox", { name: "Message body" });
  expect(box.querySelector("ul li")).not.toBeNull();
});

it("renders an initial blockquote as a real quote block", async () => {
  render(RichTextEditor, {
    props: {
      initialHtml: "<p>Vďaka!</p><blockquote><p>pôvodný</p></blockquote>",
    },
  });

  const box = await screen.findByRole("textbox", { name: "Message body" });
  expect(box.querySelector("blockquote p")).toHaveTextContent("pôvodný");
});

it("keeps inline data: images but drops remote ones", async () => {
  render(RichTextEditor, {
    props: {
      initialHtml:
        '<p>pics</p><img src="data:image/gif;base64,R0lGOD" alt="inline">' +
        '<img src="https://t.example/pixel.png" alt="tracker">',
    },
  });

  const box = await screen.findByRole("textbox", { name: "Message body" });
  expect(box.querySelector('img[src^="data:image/"]')).not.toBeNull();
  expect(box.querySelector('img[src^="https:"]')).toBeNull();
});

it("appendContent drops source whitespace instead of spawning empty lines", async () => {
  // A table-heavy newsletter fragment is full of whitespace runs between
  // tags — parsed as-is they exploded into hundreds of empty paragraphs.
  const { component } = render(RichTextEditor, {
    props: { initialText: "hi" },
  });
  const box = await screen.findByRole("textbox", { name: "Message body" });

  component.appendContent(
    "<blockquote>\n  \n  <p>quoted</p>\n  \n  <p>line</p>\n  \n</blockquote>",
  );

  await waitFor(() => expect(box.querySelector("blockquote")).not.toBeNull());
  expect(box.querySelectorAll("blockquote p")).toHaveLength(2);
});

it("disables the formatting controls while queueing", async () => {
  render(RichTextEditor, { props: { initialText: "", disabled: true } });

  const bold = await screen.findByRole("button", { name: "Bold" });
  expect(bold).toBeDisabled();
});

it("offers a button that removes formatting", async () => {
  render(RichTextEditor, {
    props: { initialHtml: "<ul><li><p>pasted</p></li></ul>" },
  });
  const button = await screen.findByRole("button", {
    name: "Remove formatting",
  });
  // An action, not a toggle — it never shows as switched on.
  expect(button).not.toHaveClass("active");

  await fireEvent.click(button);

  const box = screen.getByRole("textbox", { name: "Message body" });
  expect(box.querySelector("ul")).toBeNull();
  expect(box).toHaveTextContent("pasted");
});

it("hands out a signature block written out, and swaps it whole", async () => {
  let html = "";
  const first = signatureBlock("<table><tbody><tr><td>one</td></tr></tbody></table>");
  const second = signatureBlock("<table><tbody><tr><td>two</td></tr></tbody></table>");
  const { component } = render(RichTextEditor, {
    props: {
      initialHtml: `<p>Ahoj</p><p></p>${first}`,
      get html() {
        return html;
      },
      set html(value: string) {
        html = value;
      },
    },
  });
  await waitFor(() => expect(html).toContain(first));
  // On screen it is the sandboxed preview, nothing else.
  const frame = await screen.findByTitle("Signature preview");
  expect(frame).toHaveAttribute("sandbox", "allow-same-origin");

  component.swapBlock(first, second);

  await waitFor(() => expect(html).toContain(second));
  expect(html).not.toContain("one");
});

it("settles content that ends in a block at mount, not at the first click", async () => {
  // The editor keeps a paragraph after a closing block. Added on the first
  // transaction, it would make an untouched compose window count as edited.
  let html = "";
  render(RichTextEditor, {
    props: {
      initialHtml: `<p>Ahoj</p>${signatureBlock("<p>sig</p>")}`,
      get html() {
        return html;
      },
      set html(value: string) {
        html = value;
      },
    },
  });
  await screen.findByRole("textbox", { name: "Message body" });

  await waitFor(() => expect(html).toMatch(/<\/div><p><\/p>$/));
});
