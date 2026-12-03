/** Escape text for safe embedding inside an HTML element. */
export function escapeHtml(line: string): string {
  return line
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

/** The Tiptap JSON shape we walk — only what the serializer touches. */
interface ContentNode {
  type?: string;
  text?: string;
  attrs?: Record<string, unknown>;
  content?: ContentNode[];
}

/** Block types that hold inline content — one line of fallback text each. */
const TEXT_BLOCKS = new Set(["paragraph", "heading", "codeBlock"]);

/**
 * Plain-text form of editor content with blockquote nesting rendered as
 * "> " prefixes. Tiptap's own getText flattens blockquotes silently — an
 * expanded reply-quote would lose its quote markers in the multipart
 * fallback (the classic aerion/getText bug).
 */
export function quotedPlainText(doc: ContentNode): string {
  // Runs of identical empty quoted lines (">", "> >", …) squeeze to one —
  // expanded newsletter quotes are full of spacer paragraphs. Blank lines
  // outside a quote are the user's own spacing and stay untouched.
  const lines = blockLines(doc, 0).filter(
    (line, index, all) =>
      line === "" || !/^[>\s]+$/.test(line) || line !== all[index - 1],
  );
  return lines.join("\n").trim();
}

function blockLines(node: ContentNode, depth: number): string[] {
  const lines: string[] = [];
  for (const child of node.content ?? []) {
    if (child.type === "blockquote") {
      lines.push(...blockLines(child, depth + 1));
    } else if (
      TEXT_BLOCKS.has(child.type ?? "") ||
      child.type === "htmlSignature"
    ) {
      const prefix = "> ".repeat(depth);
      // A hard break inside a paragraph is still a line — each piece gets
      // the quote prefix of its block.
      const text =
        child.type === "htmlSignature"
          ? htmlToPlainText(String(child.attrs?.html ?? ""))
          : inlineText(child);
      for (const piece of text.split("\n")) {
        lines.push((prefix + piece).trimEnd());
      }
    } else {
      lines.push(...blockLines(child, depth));
    }
  }
  return lines;
}

function inlineText(node: ContentNode): string {
  return (node.content ?? [])
    .map((child) =>
      child.type === "text"
        ? (child.text ?? "")
        : child.type === "hardBreak"
          ? "\n"
          : inlineText(child),
    )
    .join("");
}

/** Which half of a paste is the signature, or null when neither is HTML.
 * Source code arrives as plain text — beside it editors put a highlighted
 * rendering of the code itself. A signature copied as it looks arrives as
 * text/html. */
export function pastedSignatureSource(
  html: string,
  text: string,
): string | null {
  const source = text.trim();
  const isSource =
    source.startsWith("<") &&
    source.endsWith(">") &&
    // A closing or empty element — <name@example.com> has neither.
    /<\/[a-z]|<(img|br|hr)\b|\/>/i.test(source);
  if (isSource) return source;
  return html.trim() || null;
}

/** Elements that start and end a line of their own. */
const LINE_ELEMENTS = new Set(
  "ADDRESS BLOCKQUOTE DIV H1 H2 H3 H4 H5 H6 HR LI OL P TABLE TR UL".split(" "),
);

/** The text of an HTML fragment, line by line as it would read — an HTML
 * signature's part of the plain-text body. Blank lines are dropped: mail
 * markup is full of empty spacer elements. */
export function htmlToPlainText(html: string): string {
  // An inert document: nothing in it loads or runs.
  const parsed = new DOMParser().parseFromString(html, "text/html");
  let text = "";
  const walk = (node: Node) => {
    if (node.nodeType === Node.TEXT_NODE) {
      text += (node.textContent ?? "").replace(/\s+/g, " ");
      return;
    }
    if (node.nodeName === "BR") text += "\n";
    const ownLine = LINE_ELEMENTS.has(node.nodeName);
    if (ownLine) text += "\n";
    node.childNodes.forEach(walk);
    // Cells of one row read side by side.
    if (node.nodeName === "TD" || node.nodeName === "TH") text += " ";
    if (ownLine) text += "\n";
  };
  walk(parsed.body);
  return text
    .split("\n")
    .map((line) => line.replace(/ +/g, " ").trim())
    .filter(Boolean)
    .join("\n");
}

/**
 * Plain text → editor HTML: one paragraph per line, blank lines become empty
 * paragraphs.
 *
 * why: drafts (reply quotes, reopened sends) arrive as plain text. Feeding
 * the editor one <p> per line keeps the visual line structure and round-trips
 * back through getText({ blockSeparator: "\n" }) unchanged.
 */
export function textToHtml(text: string): string {
  if (!text) return "";
  return text
    .split("\n")
    .map((line) => (line === "" ? "<p></p>" : `<p>${escapeHtml(line)}</p>`))
    .join("");
}
