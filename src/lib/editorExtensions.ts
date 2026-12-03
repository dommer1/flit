// The Tiptap extensions of the compose editor, shared by the component and
// its tests.
import { Extension, type Editor, type EditorOptions } from "@tiptap/core";
import Image from "@tiptap/extension-image";
import { Fragment, Slice } from "@tiptap/pm/model";
import { Plugin, type Transaction } from "@tiptap/pm/state";
import { liftTarget } from "@tiptap/pm/transform";
import StarterKit from "@tiptap/starter-kit";
import { HtmlSignature } from "./htmlSignature";

// SECURITY: the compose editor may hold an expanded reply-quote — images
// are limited to the message's own inline forms (data:/cid:). A remote
// URL would be a network load in the app's main frame, so it is rejected
// at parse time and the node is dropped.
const InlineImage = Image.extend({
  parseHTML() {
    return [
      {
        tag: "img[src]",
        getAttrs: (element) =>
          /^(data:image\/|cid:)/i.test(element.getAttribute("src") ?? "")
            ? null
            : false,
      },
    ];
  },
});

/** Lift one selected block a step out of its list or quote; false once
 * nothing is left to lift.
 *
 * why not Tiptap's clearNodes: one pass leaves nested lists half unwrapped,
 * and running it twice in a transaction maps positions twice and throws. */
function liftOneBlock(tr: Transaction): boolean {
  let lifted = false;
  tr.doc.nodesBetween(tr.selection.from, tr.selection.to, (node, pos) => {
    if (lifted || !node.isTextblock) return !lifted;
    const range = tr.doc.resolve(pos + 1).blockRange();
    const target = range && liftTarget(range);
    if (range && target !== null) {
      tr.lift(range, target);
      lifted = true;
    }
    return false;
  });
  return lifted;
}

/** Back to plain paragraphs: the selection loses its marks (links included)
 * and its headings, lists and quotes. Behind ⌘⇧T and the format bar. */
export function removeFormatting(editor: Editor): boolean {
  return editor
    .chain()
    .focus()
    .unsetAllMarks()
    .command(({ tr }) => {
      // why setBlockType: it also turns a code block's newlines into line
      // breaks, which would otherwise collapse into spaces.
      const { from, to } = tr.selection;
      tr.setBlockType(from, to, editor.schema.nodes.paragraph);
      while (liftOneBlock(tr));
      return true;
    })
    .run();
}

const RemoveFormatting = Extension.create({
  name: "removeFormatting",
  addKeyboardShortcuts() {
    // why not Gmail's ⌘\: on Slovak and other European layouts the backslash
    // key is the one macOS cycles windows with. ⌘⇧T is Mail's "plain text".
    return { "Mod-Shift-t": () => removeFormatting(this.editor) };
  },
});

// A paragraph of this editor is one line (no margins), so plain text maps
// line for line in both directions through the clipboard. ProseMirror's own
// parser squeezes blank lines away.
const PlainTextLines = Extension.create({
  name: "plainTextLines",
  addProseMirrorPlugins() {
    const { schema } = this.editor;
    return [
      new Plugin({
        props: {
          clipboardTextParser: (text, $context) => {
            const marks = $context.marks();
            const lines = text
              .split(/\r\n?|\n/)
              .map((line) =>
                schema.nodes.paragraph.create(
                  null,
                  line ? schema.text(line, marks) : null,
                ),
              );
            // Open on both ends: the first and last line join the text
            // around the caret.
            return new Slice(Fragment.fromArray(lines), 1, 1);
          },
        },
      }),
    ];
  },
});

/** The copying half of the above — Tiptap would put a blank line between
 * every two paragraphs. */
export const CORE_OPTIONS: EditorOptions["coreExtensionOptions"] = {
  clipboardTextSerializer: { blockSeparator: "\n" },
};

// SECURITY: links in the editor are text to edit, never to follow. Tiptap's
// default openOnClick calls window.open(href, target) with the target from
// pasted HTML, so target="_top" navigated the compose window itself.
export const EXTENSIONS = [
  StarterKit.configure({ link: { openOnClick: false } }),
  InlineImage,
  HtmlSignature,
  RemoveFormatting,
  PlainTextLines,
];
