import { afterEach, expect, it, vi } from "vitest";
import { Editor } from "@tiptap/core";

vi.mock("./api", () => ({
  signaturePreview: vi.fn(async (html: string) => ({
    html,
    srcdoc: html,
    blockedImages: 0,
  })),
}));

import { EXTENSIONS } from "./editorExtensions";
import { messageHtml, signatureBlock } from "./htmlSignature";
import { quotedPlainText } from "./richtext";

const TABLE =
  '<table cellpadding="4"><tbody><tr><td style="color:#0a7">' +
  '<img src="https://img.shop.zz/logo.png"><div>Dominik</div>' +
  "<div>Vocalio</div></td></tr></tbody></table>";

let editor: Editor | undefined;
afterEach(() => editor?.destroy());

function open(content: string): Editor {
  editor = new Editor({
    element: document.createElement("div"),
    extensions: EXTENSIONS,
    content,
  });
  return editor;
}

const blocks = (target: Editor) =>
  (target.getJSON().content ?? []).filter((n) => n.type === "htmlSignature");

const paste = (target: Editor, html: string) =>
  target.view.pasteHTML(html, new Event("paste") as ClipboardEvent);

it("carries a signature block through the editor as it was written", () => {
  const target = open(`<p>Ahoj</p>${signatureBlock(TABLE)}`);

  expect(blocks(target)).toHaveLength(1);
  expect(messageHtml(target)).toContain(signatureBlock(TABLE));
  // The markup is a string to the editor, never elements of the app.
  expect(target.view.dom.querySelector("table, img")).toBeNull();
});

it("puts the signature's text into the plain-text body", () => {
  const target = open(`<p>Ahoj</p>${signatureBlock(TABLE)}`);

  expect(quotedPlainText(target.getJSON())).toBe("Ahoj\nDominik\nVocalio");
});

it("does not let pasted markup pose as a signature block", () => {
  // Such a block would go out in mail without having met the sanitizer.
  const target = open("<p></p>");

  for (const cls of ["flit-signature", "FLIT-SIGNATURE x"]) {
    paste(target, `<div class="${cls}"><p onclick="x()">pasted</p></div>`);
  }
  paste(
    target,
    `<div class="flit-signature" data-signature-html="<script>x()</script>"></div>`,
  );

  expect(blocks(target)).toHaveLength(0);
  expect(messageHtml(target)).not.toMatch(/script|onclick|flit-signature/i);
});

it("keeps its own block through a cut and paste", () => {
  const target = open(`<p>Ahoj</p>${signatureBlock(TABLE)}`);
  const copied = target.getHTML();
  target.commands.setContent("<p></p>");

  paste(target, copied);

  expect(blocks(target)).toHaveLength(1);
  expect(messageHtml(target)).toContain(signatureBlock(TABLE));
});

it("treats a signature inside a quote as ordinary quoted text", () => {
  const target = open(
    `<blockquote>${signatureBlock("<p>theirs</p>")}</blockquote>`,
  );

  expect(JSON.stringify(target.getJSON())).not.toContain("htmlSignature");
  expect(target.getText()).toContain("theirs");
});
