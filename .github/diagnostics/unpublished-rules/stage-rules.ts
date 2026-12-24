/**
 * Test-only assembler for a reviewed ordinary Rules PR artifact pin.
 * No network, upload, checkout, token, release, or extraction side effects.
 * Node >= 22.15 with TypeScript stripping and node:zlib.crc32.
 */
import { createHash } from "node:crypto";
import { lstatSync, openSync, fstatSync, closeSync, readSync, mkdirSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { crc32, inflateRawSync } from "node:zlib";

type Artifact = {id: number; name: string; size: number; sha256: string; ignored_members: string[]};
type Pin = {
  repository: string; repository_id: number; pull_request: number; head: string; merge: string;
  merge_base: string; workflow_path: string; workflow_id: number; run_id: number; run_attempt: number;
  fixture_git_blob: string; checked_out_successful_jobs: number[]; artifacts: Artifact[];
  client_heads: Record<string, string>;
};
type Files = Map<string, Buffer>;
export const MAX_ENTRY = 16 * 1024 * 1024, MAX_ARCHIVE = 64 * 1024 * 1024, MAX_METADATA = 4 * 1024 * 1024;
export const KT = "kotlin/org/ankiquest/rules/ankiquest_rules.kt", PY = "python/ankiquest_rules.py";
export const ANDROID_LIBS = ["arm64-v8a", "armeabi-v7a", "x86", "x86_64"].map(abi => `libankiquest_rules-android-${abi}.so`);
export const PLATFORMS = {
  "linux-x86_64": ["libankiquest_rules.so", "libankiquest_rules-linux-x86_64.so"],
  "linux-aarch64": ["libankiquest_rules.so", "libankiquest_rules-linux-aarch64.so"],
  "windows-x86_64": ["ankiquest_rules.dll", "ankiquest_rules-windows-x86_64.dll"],
  "macos-arm64": ["libankiquest_rules.dylib", "libankiquest_rules-macos-arm64.dylib"],
  "macos-x86_64": ["libankiquest_rules.dylib", "libankiquest_rules-macos-x86_64.dylib"],
};
const PREFIX = "ankiquest-rules-";
export const EXPECTED: Record<string, string[]> = {
  [PREFIX + "bindings"]: [KT, PY], [PREFIX + "wasm"]: ["ankiquest_rules.wasm", "SHA256SUMS"],
  [PREFIX + "android"]: [...ANDROID_LIBS, "ankiquest_rules.kt", "SHA256SUMS"],
  ...Object.fromEntries(Object.entries(PLATFORMS).map(([platform, [source]]) => [PREFIX + platform, [source, "ankiquest_rules.py", "SHA256SUMS"]])),
};
export const PIN_PATH = fileURLToPath(new URL("./pin.json", import.meta.url));

function require(condition: unknown, detail: string): asserts condition {
  if (!condition) throw new Error(detail);
}
export const digest = (b: Buffer) => createHash("sha256").update(b).digest("hex");
export const gitBlob = (b: Buffer) => createHash("sha1").update(`blob ${b.length}\0`, "ascii").update(b).digest("hex");
function sameSet(a: Iterable<unknown>, b: Iterable<unknown>) {
  const aa = [...a], bb = [...b], set = new Set(aa);
  return aa.length === bb.length && set.size === aa.length && new Set(bb).size === bb.length && bb.every(v => set.has(v));
}
function boundedRead(path: string, limit: number): Buffer {
  const st = lstatSync(path);
  require(st.isFile() && !st.isSymbolicLink() && st.size <= limit, `missing, unsafe, or oversized input: ${path}`);
  const fd = openSync(path, "r");
  try {
    const opened = fstatSync(fd);
    require(opened.isFile() && opened.dev === st.dev && opened.ino === st.ino && opened.size === st.size, "input changed while opening");
    const result = Buffer.alloc(st.size + 1);
    let length = 0;
    while (length < result.length) {
      const read = readSync(fd, result, length, result.length - length, null);
      if (!read) break;
      length += read;
    }
    require(length === st.size, "input changed while reading");
    return result.subarray(0, length);
  } finally { closeSync(fd); }
}
// JSON is untrusted at this boundary. Only explicitly checked fields affect decisions;
// missing or mismatched shape fails closed via validation or a thrown exception.
export function readJson(path: string) { return JSON.parse(boundedRead(path, MAX_METADATA).toString("utf8")); }
export function validateMetadata(pin: Pin, metadata: string) {
  const {run, pr, merge, jobs, artifacts} = Object.fromEntries(
    ["run", "pr", "merge", "jobs", "artifacts"].map(k => [k, readJson(join(metadata, k + ".json"))]));
  const {repository_id: rid, repository: repo, head} = pin;
  require(run.id === pin.run_id && run.run_attempt === pin.run_attempt, "wrong run/attempt");
  require(run.workflow_id === pin.workflow_id && run.path === pin.workflow_path, "wrong workflow");
  require(run.event === "pull_request" && run.status === "completed" && run.conclusion === "success", "not a successful ordinary PR workflow");
  require(run.head_sha === head, "wrong run head");
  for (const r of [run.repository, run.head_repository]) {
    require(r.id === rid && r.full_name === repo, "not the same trusted public repository");
  }
  require(run.repository.private === false, "repository is not public");
  function boundPr(p: typeof pr) {
    return p.number === pin.pull_request && p.head.sha === head && p.head.repo.id === rid &&
      p.base.repo.id === rid && p.base.ref === "master";
  }
  require(Array.isArray(run.pull_requests) && run.pull_requests.some(boundPr), "run does not bind intended same-repo PR");
  require(boundPr(pr) && pr.state === "open" && pr.draft === true, "PR changed or not open draft");
  require(merge.sha === pin.merge && Array.isArray(merge.parents) && merge.parents.length === 2 &&
    merge.parents[0].sha === pin.merge_base && merge.parents[1].sha === head, "wrong recorded merge checkout");
  const jobMap = new Map<number, {status: string; conclusion: string}>(jobs.jobs.map((j: {id: number; status: string; conclusion: string}) => [j.id, j]));
  require(jobMap.size === jobs.jobs.length, "duplicate job ID");
  require(pin.checked_out_successful_jobs.length === 8 && new Set(pin.checked_out_successful_jobs).size === 8, "wrong producer job pin");
  for (const id of pin.checked_out_successful_jobs) require(jobMap.get(id)?.status === "completed" && jobMap.get(id)?.conclusion === "success", "pinned producer job not green");
  type Item = {id: number; name: string; size_in_bytes: number; digest: string; expired: boolean;
    workflow_run: {id: number; head_sha: string; repository_id: number; head_repository_id: number}};
  const byId = new Map<number, Item>(artifacts.artifacts.map((a: Item) => [a.id, a]));
  require(byId.size === artifacts.artifacts.length && byId.size === artifacts.total_count && byId.size === pin.artifacts.length &&
    sameSet(pin.artifacts.map(a => a.name), Object.keys(EXPECTED)) && new Set(pin.artifacts.map(a => a.id)).size === byId.size, "unexpected artifact inventory");
  for (const a of pin.artifacts) {
    require(Number.isSafeInteger(a.id) && a.id > 0 && Number.isSafeInteger(a.size) && a.size > 0 &&
      a.size <= MAX_ARCHIVE && /^[0-9a-f]{64}$/.test(a.sha256), "invalid artifact pin");
    const item = byId.get(a.id);
    require(item && item.name === a.name && item.size_in_bytes === a.size &&
      item.digest === "sha256:" + a.sha256 && item.expired === false, `wrong or expired artifact: ${a.name}`);
    const summary = item.workflow_run;
    require(summary.id === pin.run_id && summary.head_sha === head && summary.repository_id === rid && summary.head_repository_id === rid,
      `different run/repository/head: ${a.name}`);
  }
}

/**
 * Deliberately narrow ZIP32 profile: contiguous local records, end-of-central
 * directory at EOF, no extra fields/comments/ZIP64/multidisk, no encryption,
 * ASCII allowlisted names only, stored or deflate, signed descriptors if used.
 * This is the actual Actions artifact format pinned here, not a general ZIP API.
 * Future different ZIP profiles require review; fail closed rather than guess.
 */
export function parseArchive(raw: Buffer, record: Artifact): Files {
  require(raw.length === record.size && raw.length <= MAX_ARCHIVE && digest(raw) === record.sha256, "archive length or digest mismatch");
  const expected = EXPECTED[record.name];
  require(expected, "unexpected archive name");
  const platform = record.name.slice(PREFIX.length);
  const allowedIgnored = Object.hasOwn(PLATFORMS, platform) ? ["__pycache__/ankiquest_rules.cpython-39.pyc", "__pycache__/ankiquest_rules.cpython-313.pyc"] : [];
  require(Array.isArray(record.ignored_members) && new Set(record.ignored_members).size === record.ignored_members.length &&
    record.ignored_members.every(n => allowedIgnored.includes(n)), "unexpected ignored member in pin");
  const all = [...expected, ...record.ignored_members];
  const allowedDirs = new Set(all.flatMap(n => n.split("/").slice(0, -1).map((_, i) => n.split("/").slice(0, i + 1).join("/") + "/")));
  const e = raw.length - 22;
  require(e >= 0 && raw.readUInt32LE(e) === 0x06054b50, "ZIP must end with ordinary EOCD, no comment");
  require(raw.readUInt16LE(e + 4) === 0 && raw.readUInt16LE(e + 6) === 0 && raw.readUInt16LE(e + 20) === 0, "multidisk or commented ZIP");
  const count = raw.readUInt16LE(e + 10), start = raw.readUInt32LE(e + 16), size = raw.readUInt32LE(e + 12);
  require(count === raw.readUInt16LE(e + 8) && count >= all.length && count <= all.length + allowedDirs.size &&
    start + size === e, "invalid central directory bounds/count");
  const seen = new Set<string>(), files: Files = new Map(), ranges: Array<[number, number]> = [];
  let total = 0, p = start;
  for (let i = 0; i < count; i++) {
    require(p + 46 <= e && raw.readUInt32LE(p) === 0x02014b50, "invalid central record");
    const flags = raw.readUInt16LE(p + 8), method = raw.readUInt16LE(p + 10), crc = raw.readUInt32LE(p + 16),
      compressed = raw.readUInt32LE(p + 20), expanded = raw.readUInt32LE(p + 24), nameLen = raw.readUInt16LE(p + 28),
      attr = raw.readUInt32LE(p + 38), offset = raw.readUInt32LE(p + 42), kind = (attr >>> 16) & 0xf000;
    require(raw.readUInt16LE(p + 30) === 0 && raw.readUInt16LE(p + 32) === 0 && raw.readUInt16LE(p + 34) === 0 &&
      p + 46 + nameLen <= e, "extra/comment/multidisk or truncated central entry");
    require((flags & ~0x808) === 0 && (method === 0 || method === 8), "encrypted ZIP or unsupported flags/compression");
    const nameBytes = raw.subarray(p + 46, p + 46 + nameLen), name = nameBytes.toString("latin1");
    require(!seen.has(name) && (all.includes(name) || allowedDirs.has(name)), `duplicate or unexpected ZIP path: ${JSON.stringify(name)}`);
    seen.add(name);
    const dir = allowedDirs.has(name);
    require(dir ? (kind === 0 || kind === 0x4000) && expanded === 0 :
      (kind === 0 || kind === 0x8000) && !(attr & 0x10) && expanded > 0 && expanded <= MAX_ENTRY, "unsafe ZIP member type or size");
    total += expanded;
    require(total <= MAX_ARCHIVE, "expanded ZIP exceeds limit");
    require(offset + 30 + nameLen <= start && raw.readUInt32LE(offset) === 0x04034b50, "invalid local header bounds");
    require(raw.readUInt16LE(offset + 6) === flags && raw.readUInt16LE(offset + 8) === method &&
      raw.readUInt16LE(offset + 26) === nameLen && raw.readUInt16LE(offset + 28) === 0 &&
      raw.subarray(offset + 30, offset + 30 + nameLen).equals(nameBytes), "central/local header mismatch");
    const dataStart = offset + 30 + nameLen, dataEnd = dataStart + compressed, descriptor = !!(flags & 8);
    const end = dataEnd + (descriptor ? 16 : 0);
    require(end <= start, "ZIP data exceeds local area");
    if (descriptor) {
      require(raw.readUInt32LE(offset + 14) === 0 && raw.readUInt32LE(offset + 18) === 0 && raw.readUInt32LE(offset + 22) === 0 &&
        raw.readUInt32LE(dataEnd) === 0x08074b50 && raw.readUInt32LE(dataEnd + 4) === crc &&
        raw.readUInt32LE(dataEnd + 8) === compressed && raw.readUInt32LE(dataEnd + 12) === expanded, "invalid ZIP data descriptor");
    } else {
      require(raw.readUInt32LE(offset + 14) === crc && raw.readUInt32LE(offset + 18) === compressed &&
        raw.readUInt32LE(offset + 22) === expanded, "central/local checksum or size mismatch");
    }
    const compressedBytes = raw.subarray(dataStart, dataEnd);
    let data: Buffer;
    if (method === 0) data = compressedBytes;
    else {
      const inflated = inflateRawSync(compressedBytes, {maxOutputLength: Math.max(1, expanded), info: true});
      require(inflated.engine.bytesWritten === compressed, "trailing compressed bytes");
      data = inflated.buffer;
    }
    require(data.length === expanded && crc32(data) === crc, "bad ZIP member length or CRC");
    ranges.push([offset, end]);
    if (expected.includes(name)) files.set(name, data);
    p += 46 + nameLen;
  }
  require(p === e && sameSet([...seen].filter(n => !allowedDirs.has(n)), all) &&
    sameSet(files.keys(), expected), "missing members or central directory size mismatch");
  let next = 0;
  for (const [from, to] of ranges.sort((a, b) => a[0] - b[0])) {
    require(from === next, "overlapping or hidden local ZIP data"); next = to;
  }
  require(next === start, "unreferenced local ZIP data");
  return files;
}

function openArchive(archives: string, record: Artifact) {
  return parseArchive(boundedRead(join(archives, `${record.id}.zip`), record.size), record);
}
function get(files: Files, name: string): Buffer {
  const value = files.get(name); require(value, `missing member: ${name}`); return value;
}
export function verifySums(files: Files, expected: string[]) {
  const lines = get(files, "SHA256SUMS").toString("latin1").split(/\r?\n/);
  if (lines.at(-1) === "") lines.pop();
  const listed = new Map<string, string>();
  for (const line of lines) {
    const m = /^([0-9a-f]{64}) [ *]([A-Za-z0-9_.-]+)$/.exec(line);
    require(m && !listed.has(m[2]) && expected.includes(m[2]), "malformed/duplicate/unexpected internal checksum");
    listed.set(m[2], m[1]);
  }
  require(sameSet(listed.keys(), expected), "incomplete internal checksums");
  for (const n of expected) require(digest(get(files, n)) === listed.get(n), `internal checksum mismatch: ${n}`);
}
function ensureFresh(destination: string) {
  // existsSync alone is false for a dangling symlink; lstat catches it.
  try { lstatSync(destination); throw new Error("destination must be fresh"); }
  catch (error) { if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error; }
}
function writeVerified(destination: string, assets: Files) {
  // Validation is complete. Write only known names, never ZIP-controlled paths/modes.
  mkdirSync(destination);
  for (const [name, content] of assets) writeFileSync(join(destination, name), content, {flag: "wx"});
}
export function assemble(pin: Pin, metadata: string, archives: string, destination: string) {
  ensureFresh(destination);
  validateMetadata(pin, metadata);
  const files = new Map(pin.artifacts.map(a => [a.name.slice(PREFIX.length), openArchive(archives, a)]));
  const wasm = files.get("wasm")!, android = files.get("android")!, bindings = files.get("bindings")!;
  verifySums(wasm, ["ankiquest_rules.wasm"]);
  verifySums(android, [...ANDROID_LIBS, "ankiquest_rules.kt"]);
  require(get(android, "ankiquest_rules.kt").equals(get(bindings, KT)), "Kotlin binding copies differ");
  const assets: Files = new Map([
    ["ankiquest_rules.wasm", get(wasm, "ankiquest_rules.wasm")],
    ["ankiquest_rules.kt", get(bindings, KT)], ["ankiquest_rules.py", get(bindings, PY)],
    ...ANDROID_LIBS.map(name => [name, get(android, name)] as [string, Buffer]),
  ]);
  for (const [platform, [source, target]] of Object.entries(PLATFORMS)) {
    const f = files.get(platform)!;
    verifySums(f, [source]);
    require(get(f, "ankiquest_rules.py").equals(get(bindings, PY)), `Python binding copies differ: ${platform}`);
    assets.set(target, get(f, source));
  }
  require(assets.size === 12, "wrong asset count");
  assets.set("SHA256SUMS", Buffer.from([...assets.keys()].sort().map(n => `${digest(get(assets, n))}  ${n}\n`).join(""), "ascii"));
  writeVerified(destination, assets);
}
export function windowsSubset(pin: Pin, metadata: string, archives: string, destination: string) {
  ensureFresh(destination); validateMetadata(pin, metadata);
  const artifact = (name: string) => openArchive(archives, pin.artifacts.find(a => a.name === PREFIX + name)!);
  const bindings = artifact("bindings"), windows = artifact("windows-x86_64");
  verifySums(windows, ["ankiquest_rules.dll"]);
  require(get(windows, "ankiquest_rules.py").equals(get(bindings, PY)), "Python binding copies differ");
  writeVerified(destination, new Map(["ankiquest_rules.dll", "ankiquest_rules.py"].map(n => [n, get(windows, n)])));
}
export function verifyFixture(pin: Pin, path: string) {
  const data = boundedRead(path, MAX_METADATA);
  require(gitBlob(data) === pin.fixture_git_blob, "wrong donation fixture bytes");
  const fixture = JSON.parse(data.toString("utf8"));
  for (const [k, size] of [["cases", 29], ["transitions", 28], ["uploads", 22]] as const) {
    require(Array.isArray(fixture[k]) && fixture[k].length === size, "wrong donation case inventory");
  }
}
function main(args: string[]) {
  const pin = readJson(PIN_PATH) as Pin;
  const [command, ...rest] = args;
  if (command === "verify-fixture" && rest.length === 1) {
    verifyFixture(pin, rest[0]); console.log("Verified exact 79-case donation fixture from pinned merge checkout."); return;
  }
  require(command === "stage" || command === "windows-subset", "usage: stage|windows-subset --metadata DIR --archives DIR --destination FRESH_DIR, or verify-fixture FILE");
  require(rest.length === 6, "exactly three flags with values required");
  const opts = new Map<string, string>();
  for (let i = 0; i < rest.length; i += 2) {
    require(["--metadata", "--archives", "--destination"].includes(rest[i]) && !opts.has(rest[i]) && rest[i+1], "invalid or duplicate flag");
    opts.set(rest[i], rest[i + 1]);
  }
  const fn = command === "stage" ? assemble : windowsSubset;
  fn(pin, opts.get("--metadata")!, opts.get("--archives")!, opts.get("--destination")!);
  console.log(command === "stage" ?
    "Verified 8 pinned ordinary-PR ZIPs and staged 12 test-only assets. No release provenance." :
    "Verified 2 pinned ZIPs and staged Windows loader-only diagnostic. NOT a complete asset set.");
}
if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try { main(process.argv.slice(2)); }
  catch (error) { console.error(error instanceof Error ? error.message : String(error)); process.exitCode = 1; }
}
