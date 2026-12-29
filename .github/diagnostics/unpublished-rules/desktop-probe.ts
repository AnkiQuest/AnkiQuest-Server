/** Test-only, same-repository retrieval for a reviewed fixed diagnostic. */
import assert from "node:assert/strict";
import {execFileSync} from "node:child_process";
import {mkdirSync, readFileSync, writeFileSync} from "node:fs";
import {join, resolve} from "node:path";
import {fileURLToPath} from "node:url";
import {digest, gitBlob, readJson} from "./stage-rules.ts";
import {exactMetadata, stage} from "./stage-client.ts";

const here=fileURLToPath(new URL("./",import.meta.url));
const pin=readJson(join(here,"pin.json"));
const BASE="c8517037919554320e63afcda1cd550f6fb957bf";
const REPO="AnkiQuest/AnkiQuest-Server";
const DESKTOP="AnkiQuest/AnkiQuest-Desktop";
const HEAD="e4a228961bed65da5611d76e2a1301b8ceaf40f7";
const RUN=51580501879;
const BRANCH="ci/desktop-bindings-diagnostic";
const ARTIFACTS=[17765457511,17766086079];
const PATH=".github/diagnostics/unpublished-rules/";
const FILES=[".github/workflows/unpublished-desktop-diagnostic.yml", ...["desktop-probe.ts","stage-client.ts","stage-rules.ts","pin.json","evidence.json"].map(f=>PATH+f)].sort();
const API_MAX=4*1024*1024;

type Api=(path:string)=>any;
export function attemptRecord(attempt:any, listed:any, n:number) {
  assert.equal(attempt.id,RUN);
  assert.equal(attempt.run_attempt,n);
  assert.equal(attempt.head_sha,pin.head);
  assert.equal(attempt.status,"completed");
  assert.equal(listed.total_count,9);
  assert.equal(listed.jobs.length,listed.total_count);
  return {attempt:n,head:attempt.head_sha,run_started_at:attempt.run_started_at,updated_at:attempt.updated_at,conclusion:attempt.conclusion,jobs:listed.jobs};
}
export function desktopPr(p:any) {
  assert.equal(p.number,569);
  assert.equal(p.state,"open");
  assert.equal(p.draft,true);
  assert.equal(p.head.sha,HEAD);
  assert.equal(p.head.repo.full_name,DESKTOP);
  assert.equal(p.base.repo.full_name,DESKTOP);
  assert.equal(p.base.ref,"master");
  assert.equal(pin.client_heads["AnkiQuest-Desktop#569"],HEAD);
}
function apiUrl(path:string) {
  assert.ok(path.startsWith("repos/"+REPO+"/")||path===`repos/${DESKTOP}/pulls/569`,"unexpected endpoint");
  return `https://api.github.com/${path}`;
}
type Fetch=typeof fetch;
async function bounded(response:Response, maximum:number) {
  assert.equal(response.status,200);
  const declared=response.headers.get("content-length");
  if(declared!==null){assert.match(declared,/^\d+$/);assert.ok(Number(declared)<=maximum);}
  assert.ok(response.body);
  const reader=response.body.getReader(), chunks:Buffer[]=[];
  let total=0;
  try {
    while(true) {
      const {done,value}=await reader.read();
      if(done){break;}
      total+=value.length;
      assert.ok(total<=maximum,"oversized response");
      chunks.push(Buffer.from(value));
    }
  } finally {await reader.cancel();}
  return Buffer.concat(chunks,total);
}
async function apiBytes(path:string,token:string,request:Fetch=fetch) {
  const headers:Record<string,string>={accept:"application/vnd.github+json"};
  // The token is only for the owning Server repository, never a different repo.
  if(path.startsWith(`repos/${REPO}/`)){headers.authorization=`Bearer ${token}`;}
  return bounded(await request(apiUrl(path),{redirect:"error",credentials:"omit",headers,signal:AbortSignal.timeout(60_000)}),API_MAX);
}

/** GitHub's short-lived signed redirect is requested WITHOUT the API authorization. */
export async function artifactBytes(id:number,token:string,request:Fetch=fetch) {
  assert.ok(ARTIFACTS.includes(id));
  const record=pin.artifacts.find((a:any)=>a.id===id);
  assert.ok(record && record.producer_attempt===1);
  const reply=await request(apiUrl(`repos/${REPO}/actions/artifacts/${id}/zip`),{redirect:"manual",credentials:"omit",headers:{authorization:`Bearer ${token}`,accept:"application/vnd.github+json"},signal:AbortSignal.timeout(60_000)});
  assert.equal(reply.status,302);
  const location=reply.headers.get("location");
  assert.ok(location);
  const url=new URL(location);
  assert.equal(url.protocol,"https:");
  assert.ok(!url.username && !url.password && !url.port && !url.hash);
  assert.ok(/^[a-z0-9]+\.blob\.core\.windows\.net$/.test(url.hostname)||/^[a-z0-9-]+\.actions\.githubusercontent\.com$/.test(url.hostname),"unrecognized artifact storage host");
  await reply.body?.cancel();
  // Never send the token, cookies, or any API header to the signed storage URL.
  const bytes=await bounded(await request(url,{redirect:"error",credentials:"omit",headers:{},signal:AbortSignal.timeout(60_000)}),record.size);
  assert.equal(bytes.length,record.size);
  assert.equal(digest(bytes),record.sha256);
  return bytes;
}

async function apiValues(token:string) {
  const prefix=`repos/${REPO}/`, run=`${prefix}actions/runs/${RUN}`;
  const paths=[run,`${run}/artifacts?per_page=25`,`${run}/jobs?per_page=25`,`${prefix}pulls/270`,`${prefix}commits/${pin.merge}`,`${prefix}git/ref/heads/master`,...([1,2].flatMap(n=>[`${run}/attempts/${n}`,`${run}/attempts/${n}/jobs?per_page=25`])),`repos/${DESKTOP}/pulls/569`];
  const values=new Map<string,any>();
  for(const path of paths){values.set(path,JSON.parse((await apiBytes(path,token)).toString("utf8")));}
  return (path:string)=>{assert.ok(values.has(path));return values.get(path);};
}

export function metadataInputs(api:Api, dest:string) {
  const prefix=`repos/${REPO}/`;
  const run=`${prefix}actions/runs/${RUN}`;
  const a=api(`${run}/artifacts?per_page=25`);
  assert.equal(a.total_count,8);
  assert.equal(a.artifacts.length,a.total_count);
  const jobs=api(`${run}/jobs?per_page=25`);
  assert.equal(jobs.total_count,9);
  assert.equal(jobs.jobs.length,jobs.total_count);
  const values={run:api(run),pr:api(`${prefix}pulls/270`),merge:api(`${prefix}commits/${pin.merge}`),master:api(`${prefix}git/ref/heads/master`),jobs,artifacts:a,attempts:{attempts:[1,2].map(n=>attemptRecord(api(`${run}/attempts/${n}`),api(`${run}/attempts/${n}/jobs?per_page=25`),n))}};
  desktopPr(api(`repos/${DESKTOP}/pulls/569`));
  mkdirSync(dest);
  for(const [name,value] of Object.entries(values)) {writeFileSync(join(dest,`${name}.json`),JSON.stringify(value),{flag:"wx"});}
}

export function guard(event:any, env:NodeJS.ProcessEnv, checkout:string, changed:string[]) {
  assert.equal(env.GITHUB_ACTIONS,"true");
  assert.equal(env.GITHUB_EVENT_NAME,"pull_request");
  assert.equal(env.GITHUB_REPOSITORY,REPO);
  assert.equal(event.action,"opened");
  const p=event.pull_request;
  assert.equal(p.draft,true);
  assert.equal(p.head.ref,BRANCH);
  assert.equal(p.head.repo.full_name,REPO);
  assert.equal(p.base.ref,"master");
  assert.equal(p.base.repo.full_name,REPO);
  assert.equal(p.base.sha,BASE);
  const [merge,first,second]=checkout.trim().split(" ");
  assert.equal(merge,env.GITHUB_SHA);
  assert.equal(first,BASE);
  assert.equal(second,p.head.sha);
  assert.deepEqual([...changed].sort(),FILES);
}
function candidateGuard() {
  const event=JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH!,"utf8"));
  const checkout=execFileSync("git",["rev-list","--parents","-n","1","HEAD"],{encoding:"utf8"});
  const changed=execFileSync("git",["diff","--name-only","-z",BASE,"HEAD"],{encoding:"utf8"}).split("\0").filter(Boolean);
  guard(event,process.env,checkout,changed);
  assert.ok(process.env.RUNNER_TEMP && resolve(process.env.RUNNER_TEMP)===process.env.RUNNER_TEMP);
  assert.ok(process.env.GH_TOKEN,"the retrieval step needs the owning repository read token");
}
async function run() {
  candidateGuard();
  const token=process.env.GH_TOKEN!;
  const root=join(process.env.RUNNER_TEMP!,"unpublished-desktop-evidence");
  const metadata=join(root,"metadata"), fixture=join(root,"donation_prompt.json");
  mkdirSync(root);
  metadataInputs(await apiValues(token),metadata);
  const raw=JSON.parse((await apiBytes(`repos/${REPO}/git/blobs/${pin.fixture_git_blob}`,token)).toString("utf8"));
  assert.equal(raw.sha,pin.fixture_git_blob);
  assert.equal(raw.encoding,"base64");
  const bytes=Buffer.from(raw.content,"base64");
  assert.equal(bytes.length,raw.size);
  assert.equal(gitBlob(bytes),pin.fixture_git_blob);
  writeFileSync(fixture,bytes,{flag:"wx"});
  exactMetadata({metadata,fixture});
  for(const id of ARTIFACTS) {
    const bytes=await artifactBytes(id,token);
    writeFileSync(join(root,`${id}.zip`),bytes,{flag:"wx"});
  }
  stage("linux",join(root,`${ARTIFACTS[0]}.zip`),join(root,`${ARTIFACTS[1]}.zip`),join(root,"staged"),{metadata,fixture});
  console.log("Exact reviewed producer and same-attempt Linux Desktop native files verified; no upload or release.");
}

if (process.argv[1] && resolve(process.argv[1])===fileURLToPath(import.meta.url)) {
  try {await run();}
  catch {console.error("Unpublished Desktop verification failed closed; no candidate loaded.");process.exitCode=1;}
}
