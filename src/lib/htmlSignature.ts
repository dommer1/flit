// A pasted HTML signature inside the compose editor: one block the editor
// carries but never reads.
//
// SECURITY: its markup is a string in the node. It becomes elements only
// inside SignaturePreview's sandboxed frame, and only markup this app put
// into the editor may become such a block (CLAUDE.md hard rule).

import { Node, type Editor } from "@tiptap/core";
import type { Node as DocumentNode } from "@tiptap/pm/model";
import { Plugin } from "@tiptap/pm/state";
import { mount, unmount } from "svelte";
import { htmlToPlainText } from "./richtext";
import SignaturePreview from "./SignaturePreview.svelte";
import type { Signature } from "./types";

const NAME = "htmlSignature";
const CLASS = "flit-signature";
/** Holds the markup in the editor's own HTML, where the block is empty. */
const DATA = "data-signature-html";
const PLACEHOLDER = /<div class="flit-signature" data-signature-html="[^"]*"><\/div>/g;

/** How a signature block travels in a message body. */
export function signatureBlock(html: string): string {
  return `<div class="${CLASS}">${html}</div>`;
}

/** What a signature puts into the compose editor. */
export function signatureContent(signature: Signature | null): string {
  if (!signature?.body) return "";
  return signature.isHtml ? signatureBlock(signature.body) : signature.body;
}

/** The editor's HTML with every signature block written out — the body of
 * the message. */
export function messageHtml(editor: Editor): string {
  const signatures: string[] = [];
  editor.state.doc.descendants((node) => {
    if (node.type.name === NAME) signatures.push(node.attrs.html);
  });
  let next = 0;
  return editor
    .getHTML()
    .replace(PLACEHOLDER, () => signatureBlock(signatures[next++]));
}

/** Pasted or dropped markup with every block the editor has not held itself
 * turned back into ordinary content. */
function withoutForeignBlocks(html: string, own: Set<string>): string {
  // An inert document: nothing in it loads or runs.
  const pasted = new DOMParser().parseFromString(html, "text/html");
  const foreign = [...pasted.querySelectorAll(`.${CLASS}`)].filter((block) => {
    const held = block.getAttribute(DATA);
    return held === null || !own.has(held);
  });
  if (foreign.length === 0) return html;
  for (const block of foreign) {
    // why the whole attribute: without a doctype class names match in any
    // case, so removing the one spelling would not be enough.
    block.removeAttribute("class");
    block.removeAttribute(DATA);
  }
  return pasted.body.innerHTML;
}

export const HtmlSignature = Node.create({
  name: NAME,
  group: "block",
  atom: true,

  addAttributes() {
    return { html: { default: "", rendered: false } };
  },

  parseHTML() {
    return [
      {
        tag: `div.${CLASS}`,
        getAttrs: (element) =>
          // Someone else's signature in a quoted original stays text.
          element.closest("blockquote")
            ? false
            : { html: element.getAttribute(DATA) ?? element.innerHTML },
      },
    ];
  },

  renderHTML({ node }) {
    // why not the markup itself: serializing would build it as elements of
    // this document, images and all. messageHtml writes it out as text.
    return ["div", { class: CLASS, [DATA]: node.attrs.html }];
  },

  renderText({ node }) {
    return htmlToPlainText(node.attrs.html);
  },

  addNodeView() {
    return ({ node }) => {
      const dom = document.createElement("div");
      dom.className = "signature-block";
      const preview = mount(SignaturePreview, {
        target: dom,
        props: { html: node.attrs.html },
      });
      return {
        dom,
        // What the component draws in here is not document content.
        ignoreMutation: () => true,
        stopEvent: (event) => event.target instanceof HTMLButtonElement,
        destroy: () => void unmount(preview),
      };
    };
  },

  addProseMirrorPlugins() {
    // The blocks this editor has held — what a cut or copy may bring back.
    const own = new Set<string>();
    const remember = (doc: DocumentNode) =>
      doc.descendants((node) => {
        if (node.type.name === NAME) own.add(node.attrs.html);
      });
    return [
      new Plugin({
        view: (view) => {
          remember(view.state.doc);
          return { update: (view) => remember(view.state.doc) };
        },
        props: {
          transformPastedHTML: (html) => withoutForeignBlocks(html, own),
        },
      }),
    ];
  },
});
