// Machine specs from the URL hash, and the protocol gate. Pure, so tests can import it.

// The wire protocol this page speaks. A daemon's `chats` message carries its own `protocol`.
export const PROTOCOL = 2;

export type Spec = { name: string; port: string; token: string; iroh: { id: string; relay: string } | null };

// `name:port:token` (a local daemon, plain WebSocket) or `name:iroh:<endpoint id>:<token>:<relay url>`.
// The relay URL is URI-encoded in links, but the hash parser decodes it once, so it may hold
// colons: everything after the token is the relay.
export function parseSpec(entry: string): Spec {
  const [name, second, ...rest] = entry.split(":");
  if (second !== "iroh") return { name, port: second, token: rest.join(":"), iroh: null };
  const [id, token, ...relay] = rest;
  return { name, port: "", token, iroh: { id, relay: decode(relay.join(":")) } };
}

function decode(s: string) {
  try {
    return decodeURIComponent(s);
  } catch {
    return s;
  }
}

// A guest's link carries an invite secret where a member's carries a token.
export const isInvite = (token: string) => token.startsWith("inv_");

// The `d=` value with an invite secret replaced by the member token it was traded for.
export const swapToken = (spec: string, secret: string, token: string) => spec.replace(secret, token);

export const parseSpecs = (spec: string) => spec.split(",").map(parseSpec);

// Why this page must not talk to a daemon, or null if it may. A local daemon without a version
// is fine: this page is served next to it (`bun dev`). A remote one is reached from the hosted page.
export function protocolProblem(name: string, protocol: unknown, remote = true): string | null {
  if (typeof protocol !== "number") return remote ? `${name}: daemon predates protocol versions: update it` : null;
  if (protocol > PROTOCOL) return `${name}: daemon speaks protocol ${protocol}, this page ${PROTOCOL}: reload for a newer page`;
  return null;
}
