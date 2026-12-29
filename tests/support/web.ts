// The web pages as the server serves them, for tests that run them without a server:
// scripts bundled from web/ the way build.rs bundles them, pages with their inline
// scripts filled in, and the translation module.
import {buildSync} from "esbuild";
import {execFileSync, spawn, spawnSync} from "node:child_process";
import fs from "node:fs";
import {createRequire} from "node:module";
import net from "node:net";
import path from "node:path";
import vm from "node:vm";
import type {Browser, LaunchOptions, Page, Route} from "playwright";

export const root = path.resolve(import.meta.dirname, "..", "..");

/** Playwright, or the module named by PLAYWRIGHT_MODULE, resolved from tests/ as `require` did. */
export const {chromium} = createRequire(path.join(root, "tests", "index.js"))(process.env.PLAYWRIGHT_MODULE || "playwright") as typeof import("playwright");

/**
 * A headless browser: the PLAYWRIGHT_CHANNEL browser when set (CI sets "chromium"), otherwise
 * Edge on Windows, where it is always installed, and Playwright's own Chromium elsewhere.
 */
export function launch(options: LaunchOptions = {}): Promise<Browser> {
  const channel = process.env.PLAYWRIGHT_CHANNEL || (process.platform === "win32" ? "msedge" : undefined);
  return chromium.launch({headless: true, ...(channel ? {channel} : {}), ...options});
}

/** Collects `page`'s uncaught errors, and what the server's Content-Security-Policy blocked. */
export function collectErrors(page: Page, errors: string[]): void {
  page.on("pageerror", error => errors.push(error.message));
  page.on("console", message => { if (message.type() === "error" && message.text().includes("Content Security Policy")) errors.push(message.text()); });
}

/** A server started by `startServer`. */
export interface Server {
  /** Where it listens, such as http://127.0.0.1:41234. */
  base: string;
  /** Stops it and closes its log; safe to call more than once. */
  stop(): Promise<void>;
}

function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const socket = net.createServer();
    socket.once("error", reject);
    socket.listen(0, "127.0.0.1", () => {
      const {port} = socket.address() as net.AddressInfo;
      socket.close(() => resolve(port));
    });
  });
}

/**
 * Starts the compiled server (ANKIQUEST_BIN, or target/debug/ankiquest) on a free local port, with
 * `config` plus its `addr` and `state_dir` written to `dir`/config.json and its output appended to
 * `dir`/server.log. Resolves once it answers /auth/status.
 */
export async function startServer(dir: string, config: Record<string, unknown>): Promise<Server> {
  const exe = process.env.ANKIQUEST_BIN || path.join(root, "target", "debug", process.platform === "win32" ? "ankiquest.exe" : "ankiquest");
  const port = await freePort(), base = `http://127.0.0.1:${port}`;
  const file = path.join(dir, "config.json"), logFile = path.join(dir, "server.log");
  fs.writeFileSync(file, JSON.stringify({addr: `127.0.0.1:${port}`, state_dir: dir, ...config}));
  // Players given a token become accounts that keep it, the way an operator moves them over;
  // the server then starts without the tokens, which it refuses.
  const users = config.users as Record<string, Record<string, unknown>> | undefined;
  if (users && Object.values(users).some(user => "token" in user)) {
    const adopted = spawnSync(exe, [file, "admin", "adopt-players"], {windowsHide: true, encoding: "utf8"});
    if (adopted.status !== 0) throw new Error(`adopt-players failed: ${adopted.stderr}`);
    const kept = Object.fromEntries(Object.entries(users).map(([name, {token: _, ...rest}]) => [name, rest]));
    fs.writeFileSync(file, JSON.stringify({addr: `127.0.0.1:${port}`, state_dir: dir, ...config, users: kept}));
  }
  const log = fs.openSync(logFile, "a");
  const child = spawn(exe, [file], {windowsHide: true, stdio: ["ignore", log, log]});
  let stopped: Promise<void> | undefined;
  const stop = () => stopped ??= (async () => {
    if (child.exitCode === null && child.signalCode === null) {
      const exited = new Promise(resolve => child.once("exit", resolve));
      child.kill();
      await exited;
    }
    fs.closeSync(log);
  })();
  for (let attempt = 0; attempt < 100; attempt++) {
    if (child.exitCode !== null) break;
    try { if ((await fetch(base + "/auth/status")).ok) return {base, stop}; } catch (_) { /* not listening yet */ }
    await new Promise(resolve => setTimeout(resolve, 100));
  }
  await stop();
  throw new Error(`the server did not start: ${fs.readFileSync(logFile, "utf8")}`);
}

const scripts = new Map<string, string>();

/** A web/ entry such as "site", "avatars" or "pages/index", bundled like build.rs does. */
export function script(entry: string): string {
  let code = scripts.get(entry);
  if (code === undefined) {
    const result = buildSync({
      entryPoints: [path.join(root, "web", `${entry}.ts`)],
      bundle: true,
      format: "iife",
      target: "es2022",
      charset: "utf8",
      write: false,
      logLevel: "warning",
    });
    code = result.outputFiles[0]!.text;
    scripts.set(entry, code);
  }
  return code;
}

/**
 * The top of a page script, up to (not including) `end`, as plain JavaScript for a
 * classic <script>: its imports are bundled in, and its top-level functions and
 * constants become page globals, so tests can call the real renderers without
 * starting the page.
 */
export function prefix(entry: string, end: string): string {
  const file = path.join(root, "web", `${entry}.ts`);
  const source = fs.readFileSync(file, "utf8");
  const index = source.indexOf(end);
  if (index < 0) throw new Error(`web/${entry}.ts no longer contains ${JSON.stringify(end)}`);
  const result = buildSync({
    stdin: {contents: source.slice(0, index), loader: "ts", resolveDir: path.dirname(file), sourcefile: file},
    bundle: true,
    format: "esm",
    treeShaking: false,
    target: "es2022",
    charset: "utf8",
    write: false,
    logLevel: "warning",
  });
  return result.outputFiles[0]!.text;
}

/** A page from static/ with each `<script data-entry>` placeholder pointed at its file. */
export function page(name: string): string {
  const source = fs.readFileSync(path.join(root, "static", `${name}.html`), "utf8");
  return source.replace(/<script data-entry="([^"]+)"><\/script>/g, (_, entry: string) => `<script src="/${entry}.js"></script>`);
}

let wasm: Buffer | undefined;

/** The translation module, built with the same profile as the server's. */
function wasmBytes(): Buffer {
  if (!wasm) {
    execFileSync("cargo", ["build", "--quiet", "--package=ankiquest-i18n-wasm", "--target=wasm32-unknown-unknown", "--profile=wasm"], {cwd: root, stdio: "inherit"});
    wasm = fs.readFileSync(path.join(root, "target/wasm32-unknown-unknown/wasm/ankiquest_i18n_wasm.wasm"));
  }
  return wasm;
}

let compiled: WebAssembly.Module | undefined;

/** The compiled translation module, which `web/i18n.ts` accepts as `AnkiQuestI18nModule`. */
function wasmModule(): WebAssembly.Module {
  compiled ??= new WebAssembly.Module(new Uint8Array(wasmBytes()));
  return compiled;
}

/** A translation catalog from static/. */
export function catalog(language: "es" | "fr" | "de" | "pt"): Record<string, string> {
  return JSON.parse(fs.readFileSync(path.join(root, "static", `translations-${language}.json`), "utf8")) as Record<string, string>;
}

/** Globals that are not part of JavaScript itself, for scripts run in a `vm` context. */
export function hostGlobals(): Record<string, unknown> {
  return {URL, URLSearchParams, Request, Headers, Response, DOMException, Event, AbortController, TextEncoder, TextDecoder, console, setTimeout, clearTimeout, queueMicrotask, AnkiQuestI18nModule: wasmModule()};
}

/** Runs a bundled entry in a fresh context. The context doubles as `window`. */
export function run(entry: string, context: Record<string, unknown>): vm.Context {
  context.window ??= context;
  vm.createContext(context);
  vm.runInContext(script(entry), context);
  return context;
}

/** URL names that predate the pose list, and the pose each serves (src/aki.rs). */
const STORED_POSES: Record<string, string> = {celebrate: "happy"};

/**
 * The master in the art submodule that the server serves as is at `pathname`, such as
 * art/aki/happy.png for /aki/celebrate.png; undefined for other paths and for pictures
 * build.rs makes (face-192.png, Anki-tan's web pictures).
 */
export function companionPicture(pathname: string): string | undefined {
  const match = pathname.match(/^\/(aki|ankilope)\/(\w+)\.png$/);
  if (!match) return undefined;
  const [, companion, name] = match;
  const file = path.join(root, "art", companion!, `${STORED_POSES[name!] ?? name}.png`);
  return fs.existsSync(file) ? file : undefined;
}

let artOut: string | undefined;

/**
 * The folder build.rs writes the server's generated pictures to, building the server first.
 * Call it before a page loads: a cold build takes longer than a navigation may.
 */
export function builtArtFolder(): string {
  if (artOut) return artOut;
  const messages = execFileSync("cargo", ["build", "--quiet", "--package=ankiquest", "--message-format=json"], {cwd: root, encoding: "utf8", maxBuffer: 256 * 1024 * 1024});
  for (const line of messages.split("\n")) {
    if (!line.startsWith("{")) continue;
    const message = JSON.parse(line) as {reason?: string; package_id?: string; out_dir?: string};
    if (message.reason === "build-script-executed" && /[#/]ankiquest@/.test(message.package_id ?? "") && message.out_dir) {
      artOut = path.join(message.out_dir, "art");
    }
  }
  if (!artOut) throw new Error("cargo build reported no build script output for the server");
  return artOut;
}

/**
 * A picture build.rs makes that the server serves at `pathname`, such as /aki/face-192.png
 * or /anki-tan/happy.png; undefined for other paths.
 */
export function builtPicture(pathname: string): string | undefined {
  const match = pathname.match(/^\/(aki|ankilope|anki-tan|cow)\/([\w-]+)\.png$/);
  if (!match) return undefined;
  const file = path.join(builtArtFolder(), match[1]!, `${match[2]}.png`);
  return fs.existsSync(file) ? file : undefined;
}

/**
 * Answers a Playwright route for a file the server builds or embeds, or returns
 * false. Pages that load site.js need /i18n.wasm too.
 */
export async function fulfillAsset(route: Route, pathname: string): Promise<boolean> {
  // A page's own script, bundled like build.rs does, or its style from static/.
  const pageAsset = pathname.match(/^\/pages\/([\w-]+)\.(js|css)$/);
  if (pageAsset) {
    const body = pageAsset[2] === "js"
      ? script(`pages/${pageAsset[1]}`)
      : fs.readFileSync(path.join(root, "static", `${pageAsset[1]}.css`), "utf8");
    await route.fulfill({contentType: pageAsset[2] === "js" ? "text/javascript" : "text/css", body});
    return true;
  }
  const files: Record<string, [string, () => string | Buffer]> = {
    "/site.js": ["text/javascript", () => script("site")],
    "/avatars.js": ["text/javascript", () => script("avatars")],
    "/personal.js": ["text/javascript", () => script("personal")],
    "/i18n.wasm": ["application/wasm", wasmBytes],
    "/site.css": ["text/css", () => fs.readFileSync(path.join(root, "static/site.css"), "utf8")],
    "/avatars.css": ["text/css", () => fs.readFileSync(path.join(root, "static/avatars.css"), "utf8")],
    "/personal.css": ["text/css", () => fs.readFileSync(path.join(root, "static/personal.css"), "utf8")],
  };
  const file = files[pathname];
  if (!file) return false;
  await route.fulfill({contentType: file[0], body: file[1]()});
  return true;
}

/**
 * Opens `body` at a fake origin that answers only the built assets, so a page can
 * load site.js and fetch /i18n.wasm. Every other request is aborted.
 */
export async function open(page: Page, body: string, url = "https://ankiquest.test/"): Promise<void> {
  await page.route("**/*", async route => {
    const request = route.request();
    if (request.url() === url && request.resourceType() === "document") return route.fulfill({contentType: "text/html", body});
    if (!await fulfillAsset(route, new URL(request.url()).pathname)) await route.abort();
  });
  await page.goto(url);
}

/** Adds site.js (translations, companion, site helpers) and waits until translations are ready. */
export async function addSite(page: Page): Promise<void> {
  await page.addScriptTag({content: script("site")});
  await page.evaluate(() => AnkiQuestI18n.ready);
}
