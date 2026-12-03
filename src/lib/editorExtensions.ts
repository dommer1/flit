// The Tiptap extensions of the compose editor, shared by the component and
// its tests.
import { Extension, type Editor } from "@tiptap/core";
import Image from "@tiptap/extension-image";
import type { Transaction } from "@tiptap/pm/state";
import { liftTarget } from "@tiptap/pm/transform";
import StarterKit from "@tiptap/starter-kit";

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
 * and its headings, lists and quotes. Behind ⌘\ and the format bar. */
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
    return { "Mod-\\": () => removeFormatting(this.editor) };
  },
});

// SECURITY: links in the editor are text to edit, never to follow. Tiptap's
// default openOnClick calls window.open(href, target) with the target from
// pasted HTML, so target="_top" navigated the compose window itself.
export const EXTENSIONS = [
  StarterKit.configure({ link: { openOnClick: false } }),
  InlineImage,
  RemoveFormatting,
];
