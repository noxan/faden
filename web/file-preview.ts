import { Marked } from "marked";

export function localFilePath(href: string): string | null {
  if (!href || /^(#|\?|\/\/)/.test(href)) return null;
  let path = href;
  if (/^file:\/\//i.test(href)) {
    try {
      const url = new URL(href);
      if (url.hostname) return null;
      path = url.pathname;
    } catch {
      return null;
    }
  } else if (/^[a-z][a-z\d+.-]*:/i.test(href) && !/^[^:/]+\.[^:/]+:\d+(?::\d+)?$/.test(href)) {
    return null;
  }
  path = path.replace(/:\d+(?::\d+)?$/, "");
  try { path = decodeURIComponent(path); } catch { /* a literal percent in a filename */ }
  return path || null;
}

const escapeText = (value: string) => value.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
const previewButton = (path: string, label: string) =>
  `<button type="button" class="link" data-file-preview="${encodeURIComponent(path)}">${escapeText(label || path)}</button>`;

export const chatMarkdown = new Marked({ renderer: {
  link({ href, tokens }) {
    const path = localFilePath(href);
    return path ? previewButton(path, this.parser.parseInline(tokens, this.parser.textRenderer)) : false;
  },
  image({ href, text }) {
    const path = localFilePath(href);
    return path ? previewButton(path, text ? `Preview ${text}` : "Preview image") : false;
  },
} });

const imageTypes: Record<string, string> = {
  avif: "image/avif", bmp: "image/bmp", gif: "image/gif", ico: "image/x-icon",
  jpeg: "image/jpeg", jpg: "image/jpeg", png: "image/png", svg: "image/svg+xml", webp: "image/webp",
};

export function fileContent(name: string, data: string) {
  const raw = atob(data);
  const bytes = new Uint8Array(raw.length);
  for (let i = 0; i < raw.length; i++) bytes[i] = raw.charCodeAt(i);
  const extension = name.split(".").pop()?.toLowerCase() ?? "";
  const image = Object.hasOwn(imageTypes, extension) ? imageTypes[extension] : undefined;
  let text: string | null = null;
  if (!image) {
    try {
      const decoded = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
      if (!/[\x00-\x08\x0E-\x1F]/.test(decoded)) text = decoded;
    } catch { /* binary file */ }
  }
  return { blob: new Blob([bytes], { type: image ?? "application/octet-stream" }), image: !!image, text };
}
