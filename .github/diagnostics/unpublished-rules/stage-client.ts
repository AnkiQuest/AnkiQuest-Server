/** Local test-only subset assembler. The run is not a release. */
import { lstatSync, readFileSync, mkdirSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { validateMetadata, readJson, gitBlob, parseArchive, verifySums, ANDROID_LIBS, PLATFORMS, KT, PY, digest } from "./stage-rules.ts";

const root = fileURLToPath(new URL("./", import.meta.url));
const pin = readJson(join(root, "pin.json"));
const proof = readJson(join(root, "evidence.json"));
const metadata = join(root, "metadata");
const fixturePath = join(root, "donation_prompt.json");
function insist(value: unknown, detail: string): asserts value {
  if (!value) throw new Error(detail);
}
export type SourceInputs = {metadata: string; fixture: string};
const localEvidence = {metadata, fixture: fixturePath};
export function exactMetadata(input: SourceInputs = localEvidence) {
  validateMetadata(pin, input.metadata);
  const master = readJson(join(input.metadata, "master.json"));
  const jobs = readJson(join(input.metadata, "jobs.json")).jobs;
  const attempts = readJson(join(input.metadata, "attempts.json")).attempts;
  const artifacts = readJson(join(input.metadata, "artifacts.json")).artifacts;
  const run = readJson(join(input.metadata, "run.json"));
  const pr = readJson(join(input.metadata, "pr.json"));
  insist(master.ref === "refs/heads/master" && master.object.sha === pin.merge_base &&
    pr.merge_commit_sha === pin.merge, "stale master or synthetic merge");
  insist(run.pull_requests.length === 1 && run.pull_requests[0].base.sha === proof.runMetadataBase &&
    pr.base.sha === proof.prMetadataBase, "unexpected raw base metadata");
  insist(jobs.length === 9 && jobs.every((j: any) => j.head_sha === pin.head && j.run_attempt === pin.run_attempt &&
    j.status === "completed" && j.conclusion === "success"), "wrong attempt or unsuccessful job");
  insist(attempts.length === 2 && attempts[0].attempt === 1 && attempts[1].attempt === 2 &&
    attempts.every((a: any) => a.head === pin.head) && attempts[0].conclusion === "failure" &&
    attempts[1].conclusion === "success", "wrong actual attempt history");
  insist(proof.physicalProducerProof.length === 8 && new Set(proof.physicalProducerProof.map((j: any) => j.id)).size === 8,
    "missing producer checkout evidence");
  for (const artifact of pin.artifacts) {
    const matches = proof.physicalProducerProof.filter((j: any) => j.uploads.some((s: string) => s.includes(`Artifact ${artifact.name} has been successfully uploaded! Final size is ${artifact.size} bytes. Artifact ID is ${artifact.id}`)));
    insist(matches.length === 1 && artifact.producer_job === matches[0].id, "wrong artifact producer");
    const log = matches[0];
    const physicalAttempt = attempts.find((a: any) => a.attempt === artifact.producer_attempt);
    const physicalJob = physicalAttempt?.jobs.find((j: any) => j.id === artifact.producer_job);
    const created = Date.parse(artifacts.find((a: any) => a.id === artifact.id)?.created_at);
    insist(physicalJob?.status === "completed" && physicalJob.conclusion === "success" &&
      physicalJob.run_attempt === artifact.producer_attempt && physicalJob.head_sha === pin.head &&
      Date.parse(physicalJob.started_at) >= Date.parse(physicalAttempt.run_started_at) &&
      created >= Date.parse(physicalJob.started_at) && created <= Date.parse(physicalJob.completed_at),
      "producer did not physically run and upload within original attempt");
    insist(log.attempt === artifact.producer_attempt && log.head === pin.head && log.checkout.includes(`Merge ${pin.head} into ${pin.merge_base}`) &&
      log.mergeFetch.includes(`+${pin.merge}:refs/remotes/pull/${pin.pull_request}/merge`) &&
      log.uploads.some((s: string) => s.includes(`SHA256 digest of uploaded artifact is ${artifact.sha256}`)),
      "wrong producer source, attempt, or digest");
  }
  const fixture = readFileSync(input.fixture);
  insist(gitBlob(fixture) === pin.fixture_git_blob, "fixture blob mismatch");
  const counts = JSON.parse(fixture.toString("utf8"));
  for (const [k,v] of Object.entries(pin.fixture_counts)) insist(counts[k]?.length === v, "fixture count mismatch: " + k);
}

function open(name: string, file: string) {
  const a = pin.artifacts.find((x: any) => x.name === name);
  insist(a, "unknown artifact: " + name);
  const st = lstatSync(file);
  insist(st.isFile() && !st.isSymbolicLink() && st.size === a.size, "wrong archive type or size");
  const raw = readFileSync(file);
  insist(raw.length === a.size && digest(raw) === a.sha256, "archive bytes differ from reviewed pin");
  // The actual ignored inert Python bytecode member inventory cannot be known
  // without ZIP bytes. Try only four exact subsets of the preexisting parser's
  // two allowed bytecode names. No unknown path/extra entry is accepted.
  const pycs = ["__pycache__/ankiquest_rules.cpython-39.pyc", "__pycache__/ankiquest_rules.cpython-313.pyc"];
  const variants = name === "ankiquest-rules-windows-x86_64" || name === "ankiquest-rules-linux-x86_64" ? [[], [pycs[0]], [pycs[1]], pycs] : [[]];
  for (const ignored_members of variants) {
    try { return parseArchive(raw, {...a, ignored_members}); } catch (e) {
      if (variants.length === 1) throw e;
    }
  }
  throw new Error("desktop archive not accepted by narrow parser");
}

/** Use the producer's native filename alongside the canonical Python binding. */
export function desktopAssets(kind: string, a: Map<string, Buffer>, b: Map<string, Buffer>, producers: number[]) {
  insist(kind === "linux-x86_64" || kind === "windows-x86_64", "unsupported Desktop test host");
  insist(producers.length === 2 && producers.every(x => x === 1), "refusing mixed physical attempts");
  const [source] = PLATFORMS[kind];
  verifySums(a, [source]);
  insist(b.has(PY) && a.get("ankiquest_rules.py")?.equals(b.get(PY)!), "different Python binding copies");
  return new Map<string, Buffer>([[source, a.get(source)!], ["ankiquest_rules.py", a.get("ankiquest_rules.py")!]]);
}

export function stage(kind: string, artifact: string, bindings: string, dest: string, input: SourceInputs = localEvidence) {
  exactMetadata(input);
  const host = kind === "windows" ? "windows-x86_64" : kind === "linux" ? "linux-x86_64" : null;
  const requested = kind === "android" ? "ankiquest-rules-android" : host ? `ankiquest-rules-${host}` : null;
  const selected = pin.artifacts.find((a: any) => a.name === requested);
  const canonical = pin.artifacts.find((a: any) => a.name === "ankiquest-rules-bindings");
  insist(selected && canonical && selected.producer_attempt === 1 && selected.producer_attempt === canonical.producer_attempt,
    "refusing cross-attempt or unknown subset");
  const b = open("ankiquest-rules-bindings", bindings);
  const assets = new Map<string, Buffer>();
  if (kind === "android") {
    const a = open("ankiquest-rules-android", artifact);
    verifySums(a, [...ANDROID_LIBS,"ankiquest_rules.kt"]);
    insist(a.get("ankiquest_rules.kt")?.equals(b.get(KT)!), "different Kotlin binding copies");
    for (const n of [...ANDROID_LIBS,"ankiquest_rules.kt"]) assets.set(n,a.get(n)!);
  } else if (host) {
    const a = open(`ankiquest-rules-${host}`, artifact);
    for (const [name, data] of desktopAssets(host, a, b, [selected.producer_attempt, canonical.producer_attempt])) {
      assets.set(name, data);
    }
  } else throw new Error("unknown subset");
  // The full clients need their ordinary validation and complete asset sets;
  // do not represent this subset as a released artifact or full client build.
  mkdirSync(dest);
  for (const [n,bytes] of assets) writeFileSync(join(dest,n),bytes,{flag:"wx"});
  writeFileSync(join(dest,"SHA256SUMS"),[...assets.keys()].sort().map(n=>`${digest(assets.get(n)!)}  ${n}`).join("\n")+"\n",{flag:"wx"});
  return {stage:kind, files:[...assets.keys()], publication:"HELD", clientTests:"NOT RUN", source:pin.merge, producerAttempt:selected.producer_attempt, latestEffectiveAttempt:pin.run_attempt};
}

/** Build the exact set AnkiquestRules.APP_ASSETS and useRulesHostLibrary expect. */
export function androidAssets(kind: string, a: Map<string, Buffer>, b: Map<string, Buffer>,
  h: Map<string, Buffer>, producers: number[]) {
  insist(kind === "linux-x86_64" || kind === "windows-x86_64", "unsupported Android test host");
  insist(producers.length === 3 && producers.every(x => x === 1), "refusing mixed physical attempts");
  const [source, target] = PLATFORMS[kind];
  verifySums(a, [...ANDROID_LIBS,"ankiquest_rules.kt"]);
  verifySums(h, [source]);
  insist(b.has(KT) && a.get("ankiquest_rules.kt")?.equals(b.get(KT)!), "different Kotlin binding copies");
  insist(b.has(PY) && h.get("ankiquest_rules.py")?.equals(b.get(PY)!), "different Python binding copies");
  return new Map<string, Buffer>([
    ...[...ANDROID_LIBS,"ankiquest_rules.kt"].map(n => [n,a.get(n)!] as [string, Buffer]),
    [target,h.get(source)!],
  ]);
}

export function stageAndroidHost(kind: string, artifact: string, bindings: string, host: string, dest: string, input: SourceInputs = localEvidence) {
  exactMetadata(input);
  insist(kind === "linux-x86_64" || kind === "windows-x86_64", "unsupported Android test host");
  const names = ["ankiquest-rules-android", "ankiquest-rules-bindings", `ankiquest-rules-${kind}`];
  const records = names.map(name => pin.artifacts.find((x: any) => x.name === name));
  insist(records.every(Boolean) && records.every(x => x.producer_attempt === 1), "wrong physical attempt");
  const assets = androidAssets(kind, open(names[0], artifact), open(names[1], bindings),
    open(names[2], host), records.map(r => r.producer_attempt));
  mkdirSync(dest);
  for (const [n,bytes] of assets) writeFileSync(join(dest,n),bytes,{flag:"wx"});
  writeFileSync(join(dest,"SHA256SUMS"),[...assets.keys()].sort().map(n=>`${digest(assets.get(n)!)}  ${n}`).join("\n")+"\n",{flag:"wx"});
  return {stage:"android-host", host:kind, files:[...assets.keys()], publication:"HELD", clientTests:"NOT RUN", source:pin.merge, producerAttempt:1, latestEffectiveAttempt:pin.run_attempt};
}

if (process.argv[1] && resolve(process.argv[1])===fileURLToPath(import.meta.url)) {
  try {
    if(process.argv[2]==="metadata" && process.argv.length===3) {
      exactMetadata(); console.log("Exact current merge checkout and 109-case fixture metadata verified. Latest effective attempt 2 green; seven artifact origins attempt 1, macOS ARM origin attempt 2; subsets cannot cross attempts. Local bytes NOT checked.");
    } else if (process.argv[2]==="android-host" && process.argv.length===8) console.log(JSON.stringify(stageAndroidHost(process.argv[3],process.argv[4],process.argv[5],process.argv[6],process.argv[7]),null,2));
    else if (["windows","linux"].includes(process.argv[2]) && process.argv.length===6) console.log(JSON.stringify(stage(process.argv[2],process.argv[3],process.argv[4],process.argv[5]),null,2));
    else throw new Error("usage: stage-client.ts metadata | windows|linux artifact.zip bindings.zip fresh-output-directory | android-host linux-x86_64|windows-x86_64 android.zip bindings.zip host.zip fresh-output-directory");
  } catch(e) { console.error(String(e)); process.exitCode=1; }
}
