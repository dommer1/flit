import { afterEach, expect, it, vi } from "vitest";
import { Editor } from "@tiptap/core";
import { CORE_OPTIONS, EXTENSIONS } from "./editorExtensions";

let editor: Editor | undefined;
afterEach(() => editor?.destroy());

it("never follows a link clicked inside the editor", () => {
  // A pasted link keeps its target, and Tiptap's default openOnClick called
  // window.open(href, target) — with target="_top" that navigated the
  // compose window itself to the sender's page, draft and all.
  const open = vi.spyOn(window, "open").mockImplementation(() => null);
  editor = new Editor({
    extensions: EXTENSIONS,
    content:
      '<p><a href="https://phish.example/login" target="_top">sign in</a></p>',
  });
  const link = editor.view.dom.querySelector("a")!;
  const click = new MouseEvent("click", { button: 0 });
  Object.defineProperty(click, "target", { value: link });

  // why someProp: jsdom has no layout, so a synthetic click never reaches
  // ProseMirror's own click detection. This is the same hook it would call.
  editor.view.someProp("handleClick", (handle) =>
    handle(editor!.view, 2, click),
  );

  expect(open).not.toHaveBeenCalled();
  open.mockRestore();
});

/** ⌘⇧T as ProseMirror receives it (Ctrl off macOS, which is jsdom). */
function pressRemoveFormatting(target: Editor) {
  const press = new KeyboardEvent("keydown", {
    key: "T",
    keyCode: 84,
    ctrlKey: true,
    shiftKey: true,
  });
  target.view.someProp("handleKeyDown", (handle) =>
    handle(target.view, press),
  );
}

it("turns the selection back into plain paragraphs on ⌘⇧T", () => {
  editor = new Editor({
    extensions: EXTENSIONS,
    content:
      "<h2>Title</h2><p><strong>bold</strong> <em>and</em> " +
      '<a href="https://example.com">a link</a></p>' +
      "<ul><li><p>item</p></li></ul>" +
      "<blockquote><p><u>quoted</u></p></blockquote>",
  });
  editor.commands.selectAll();

  pressRemoveFormatting(editor);

  // The trailing blank paragraph is the one the editor keeps after a quote.
  expect(editor.getHTML()).toBe(
    "<p>Title</p><p>bold and a link</p><p>item</p><p>quoted</p><p></p>",
  );
});

it("unnests every level of a nested list in one go", () => {
  editor = new Editor({
    extensions: EXTENSIONS,
    content:
      "<ol><li><p>1</p></li><li><p>2</p>" +
      "<ul><li><p>2a</p></li></ul></li><li><p>3</p></li></ol>",
  });
  editor.commands.selectAll();

  pressRemoveFormatting(editor);

  expect(editor.getHTML()).toBe("<p>1</p><p>2</p><p>2a</p><p>3</p><p></p>");
});

it("keeps the lines of a pasted code block apart", () => {
  editor = new Editor({
    extensions: EXTENSIONS,
    content: "<pre><code>one\ntwo</code></pre>",
  });
  editor.commands.selectAll();

  pressRemoveFormatting(editor);

  expect(editor.getHTML()).toBe("<p>one<br>two</p><p></p>");
});

it("leaves formatting outside the selection alone", () => {
  editor = new Editor({
    extensions: EXTENSIONS,
    content: "<p><strong>keep</strong></p><p><strong>strip</strong></p>",
  });
  // Positions 7–12 are the second paragraph's text.
  editor.commands.setTextSelection({ from: 7, to: 12 });

  pressRemoveFormatting(editor);

  expect(editor.getHTML()).toBe("<p><strong>keep</strong></p><p>strip</p>");
});

it("keeps blank lines when plain text is pasted", () => {
  editor = new Editor({ extensions: EXTENSIONS });

  editor.view.pasteText(
    "Hi,\r\n\r\nsecond paragraph\nsame block",
    new Event("paste") as ClipboardEvent,
  );

  expect(editor.getHTML()).toBe(
    "<p>Hi,</p><p></p><p>second paragraph</p><p>same block</p>",
  );
});

it("copies one line of text per paragraph", () => {
  editor = new Editor({
    extensions: EXTENSIONS,
    coreExtensionOptions: CORE_OPTIONS,
    content: "<p>a</p><p></p><p>b</p>",
  });
  editor.commands.selectAll();

  const copied = editor.view.serializeForClipboard(
    editor.state.selection.content(),
  );

  expect(copied.text).toBe("a\n\nb");
});
