// Who else is here: pure, so it is easy to test.

export type Role = "watch" | "drive";
export type Present = { name: string; role: Role | null }; // role null = the owner
export type Me = { name: string; role: Role } | null; // null = the owner

export const TYPING_MS = 3000;

// "Bob (drive), rick (owner) · Bob is typing…", leaving out `me`; "" when alone.
export function presence(online: Present[], typing: Record<string, number>, me: string, now: number): string {
  const others = online.filter((p) => p.name !== me);
  const typers = Object.entries(typing)
    .filter(([name, at]) => name !== me && now - at < TYPING_MS)
    .map(([name]) => name);
  const here = others.map((p) => `${p.name} (${p.role ?? "owner"})`).join(", ");
  const typed = typers.length ? `${typers.join(", ")} ${typers.length > 1 ? "are" : "is"} typing…` : "";
  return [here && `Here: ${here}`, typed].filter(Boolean).join(" · ");
}

// May this connection edit or drop a queued message? The daemon checks again.
export const mayTouch = (me: Me, by: string | undefined) => me === null || me.name === by;
