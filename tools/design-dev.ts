/**
 * Optimus — design sandbox dev server
 *
 * Static file server over ./design with live reload. No dependencies.
 *
 *   bun tools/design-dev.ts        # or: make design
 *   PORT=4000 bun tools/design-dev.ts
 *
 * How reload works: HTML responses get a tiny EventSource client injected
 * before </body>. A fs.watch over the folder pushes "reload" to every open
 * page when a file changes, so the browser refreshes itself — no bundler,
 * no framework, the design files stay plain HTML/CSS.
 */
import { join, normalize, extname, sep } from "node:path";
import { watch } from "node:fs";

const ROOT = normalize(join(import.meta.dir, "..", "design"));
const PORT = Number(process.env.PORT ?? 5173);

const MIME: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".webp": "image/webp",
  ".gif": "image/gif",
  ".ico": "image/x-icon",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".txt": "text/plain; charset=utf-8",
};

const RELOAD_CLIENT = `<script data-design-reload>(()=>{const es=new EventSource("/__design/sse");es.onmessage=()=>location.reload();})();</script>`;

interface Client { send(chunk: string): void; close(): void }
const clients = new Set<Client>();
const enc = new TextEncoder();

function broadcast(): void {
  if (clients.size === 0) return;
  for (const c of [...clients]) {
    try { c.send("data: reload\n\n"); } catch { clients.delete(c); }
  }
  console.log(`  ↻ reload pushed to ${clients.size} client${clients.size === 1 ? "" : "s"}`);
}

// Keep SSE connections alive through proxies / idle timeouts.
setInterval(() => {
  for (const c of [...clients]) { try { c.send(": ping\n\n"); } catch { clients.delete(c); } }
}, 15_000);

function resolveSafe(pathname: string): string | null {
  let rel: string;
  try { rel = decodeURIComponent(pathname); } catch { return null; }
  const abs = normalize(join(ROOT, rel));
  return abs === ROOT || abs.startsWith(ROOT + sep) ? abs : null;
}

Bun.serve({
  port: PORT,
  async fetch(req) {
    const url = new URL(req.url);
    const { pathname } = url;

    // Server-sent events channel for reload notifications.
    if (pathname === "/__design/sse") {
      let closed = false;
      const stream = new ReadableStream<Uint8Array>({
        start(controller) {
          const client: Client = {
            send(chunk) { if (!closed) controller.enqueue(enc.encode(chunk)); },
            close() { if (!closed) { closed = true; try { controller.close(); } catch { /* already closed */ } } },
          };
          clients.add(client);
          client.send("retry: 300\n\n");
          req.signal.addEventListener("abort", () => { clients.delete(client); client.close(); });
        },
      });
      return new Response(stream, {
        headers: {
          "content-type": "text/event-stream; charset=utf-8",
          "cache-control": "no-cache, no-transform",
          connection: "keep-alive",
        },
      });
    }

    if (pathname === "/favicon.ico") return new Response(null, { status: 204 });

    const abs = resolveSafe(pathname === "/" ? "/index.html" : pathname);
    if (!abs) return new Response("403 — forbidden", { status: 403, headers: { "content-type": "text/plain; charset=utf-8" } });

    const file = Bun.file(abs);
    if (!(await file.exists())) {
      return new Response(`404 — ${pathname}`, { status: 404, headers: { "content-type": "text/plain; charset=utf-8" } });
    }

    const type = MIME[extname(abs).toLowerCase()] ?? "application/octet-stream";
    const headers = { "content-type": type, "cache-control": "no-store" };

    if (type.startsWith("text/html")) {
      const html = await file.text();
      return new Response(html.replace(/<\/body>/i, `${RELOAD_CLIENT}\n</body>`), { headers });
    }
    return new Response(file, { headers });
  },
});

// Debounced watcher: a single save can emit several events.
let pending: ReturnType<typeof setTimeout> | null = null;
watch(ROOT, { recursive: true }, (_event, filename) => {
  if (filename && /(^|[\\/])\./.test(filename)) return; // ignore dotfiles / editor temp
  if (pending) clearTimeout(pending);
  pending = setTimeout(broadcast, 60);
});

console.log(`
  Optimus design sandbox
  → http://localhost:${PORT}
  root   : ${ROOT}
  reload : watching for changes
`);
