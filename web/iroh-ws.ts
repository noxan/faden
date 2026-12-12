// A WebSocket look-alike over Iroh, for machines that are not on localhost. It has the surface
// store.ts uses from WebSocket. The wasm (web/iroh/, built into iroh/ beside the page) loads on
// first use, so local owners never download it.

type Wasm = { connect: (id: string, relay: string, protocols: string, onopen: () => void, onmessage: (t: string) => void, onclose: (reason: string) => void) => { send(t: string): void; close(): void } };

let wasm: Promise<Wasm> | null = null;
function load(): Promise<Wasm> {
  // A variable URL, so the bundler leaves it alone; it resolves under the page's base path.
  const js = new URL("iroh/faden_iroh_web.js", document.baseURI).href;
  return (wasm ??= import(/* @vite-ignore */ js).then(async (m) => {
    await m.default({ module_or_path: new URL("iroh/faden_iroh_web_bg.wasm", document.baseURI) });
    return m as Wasm;
  }).catch((e) => ((wasm = null), Promise.reject(e))));
}

export class IrohWS {
  static readonly OPEN = 1;
  readyState = 0; // 0 connecting, 1 open, 3 closed (as WebSocket)
  onopen: (() => void) | null = null;
  onmessage: ((e: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  private conn: { send(t: string): void; close(): void } | null = null;
  private queue: string[] = []; // sends before the stream is up
  private closing = false;

  constructor(id: string, relay: string, protocols: string[]) {
    load().then(
      (w) => {
        if (this.closing) return this.end();
        this.conn = w.connect(id, relay, protocols.join(", "), () => {
          this.readyState = 1;
          this.queue.splice(0).forEach((t) => this.conn!.send(t));
          this.onopen?.();
        }, (data) => this.onmessage?.({ data }), (reason) => {
          if (reason) console.warn("iroh:", reason);
          this.end();
        });
      },
      (e) => {
        console.warn("iroh wasm:", e);
        this.end();
      },
    );
  }

  private end() {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.();
  }

  send(text: string) {
    if (this.readyState === 1) this.conn!.send(text);
    else if (this.readyState === 0) this.queue.push(text);
  }

  close() {
    this.closing = true;
    this.conn?.close();
    if (!this.conn) this.end();
  }
}
