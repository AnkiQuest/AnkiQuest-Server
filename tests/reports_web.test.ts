// Exercise a private instance against fake routes. Both shipped pages keep it off.
import assert from "node:assert/strict";
import {test} from "node:test";
import {launch, open, prefix} from "./support/web.ts";

test("report selection, confirmation and withdrawal stay with one account", async t => {
  const browser = await launch();
  t.after(() => browser.close());
  const page = await browser.newPage();
  await open(page, "<main></main>");
  const receipt = "ab".repeat(32);
  const writes: {path: string; method: string; body: unknown; auth?: string; csrf?: string}[] = [];
  let features: string[] = [];
  await page.route("**/api/**", route => {
    const req = route.request(), path = new URL(req.url()).pathname;
    if (path === "/api/capabilities") {
      return route.fulfill({json: {version: 1, features}});
    }
    const headers = req.headers();
    writes.push({path, method: req.method(), body: req.postDataJSON(),
      auth: headers.authorization, csrf: headers["x-ankiquest-csrf"]});
    if (writes.length === 1 || writes.length === 3) {
      return route.fulfill({status: 503, json: {error: "private detail"}});
    }
    return req.method() === "DELETE" ? route.fulfill({status: 204}) : route.fulfill({json: {receipt}});
  });

  // Use the real owner request helper and dialog without enabling the page switch.
  await page.addScriptTag({content: `
    window.AnkiQuestI18n = {t: key => key};
    ${prefix("reports", "export const reports")}
    const draft = new Reports();
    const account = {user: "alice", token: "synthetic"};
    async function render() {
      await draft.connect(account);
      const note = {id: 42, sender: "bob", kind: "message"};
      document.querySelector("main").innerHTML = [
        draft.button("profile", "alice"), draft.button("profile", "bob"),
        draft.button("group", 7), draft.notice(note),
        draft.notice({...note, id: 43, kind: "reply"}),
        draft.notice({...note, id: 44, kind: "group_invite", action_required: true}),
        draft.notice({...note, kind: "group_invite"}), draft.notice({...note, sender: ""}),
        draft.notice({...note, sender: "alice"}), draft.notice({...note, kind: "nudge"})
      ].join("");
    }
    document.addEventListener("click", event => {
      if (event.target.dataset.report) {
        draft.open(event.target);
      }
    });
  `});
  assert.equal(await page.evaluate("reviewed"), false);
  await page.evaluate("render()");
  assert.equal(await page.locator("[data-report]").count(), 0);
  features = ["reports"];
  await page.evaluate("render()");
  const selections = await page.locator("[data-report]").evaluateAll(nodes =>
    nodes.map(node => [node.getAttribute("data-report"), node.getAttribute("data-reference")]));
  assert.deepEqual(selections, [
    ["profile", "bob"], ["group", "7"], ["notification", "42"], ["notification", "43"], ["notification", "44"],
  ]);
  const button = (name: string) => page.getByRole("button", {name, exact: true});
  await page.locator('[data-report="group"]').click();
  await button("Cancel").click();
  assert.equal(writes.length, 0);

  await page.locator('[data-reference="42"]').click();
  await button("Send report").click();
  assert.equal(writes.length, 0);
  await page.getByLabel("Choose a reason").selectOption("harassment");
  await button("Send report").click();
  const failure = page.getByText("Could not complete the report action. Try again.");
  await failure.waitFor();
  assert.equal(await page.getByText("private detail").count(), 0);
  await button("Send report").click();
  await page.getByText("Report sent", {exact: true}).waitFor();
  assert.ok(!(await page.content()).includes(receipt));
  await button("Withdraw report").click();
  await failure.waitFor();
  await button("Withdraw report").click();
  await page.getByText("Report withdrawn", {exact: true}).waitFor();

  const owner = {auth: "Bearer synthetic", csrf: "1"};
  const path = "/api/reports/alice";
  const send = {...owner, path, method: "POST", body: {source: {notification: 42}, reason: "harassment"}};
  const withdraw = {...owner, path: path + "/" + receipt, method: "DELETE", body: null};
  assert.deepEqual(writes, [send, send, withdraw, withdraw]);

  await button("Close").click();
  await page.locator('[data-report="profile"]').click();
  await page.evaluate("draft.clear()");
  await page.locator("dialog").waitFor({state: "detached"});
  await page.locator('[data-report="profile"]').click();
  assert.equal(await page.locator("dialog").count(), 0);
  assert.equal(writes.length, 4);
});

test("settings can withdraw a report after the confirmation has closed", async t => {
  const browser = await launch();
  t.after(() => browser.close());
  const page = await browser.newPage();
  await open(page, "<main></main>");
  const receipt = "de".repeat(32), path = "/api/reports/alice";
  const calls: string[] = [];
  let listed = 0;
  await page.route("**/api/**", route => {
    const req = route.request(), url = new URL(req.url()).pathname;
    if (url === "/api/capabilities") {
      return route.fulfill({json: {features: ["reports"]}});
    }
    const headers = req.headers();
    calls.push([req.method(), url, headers.authorization, headers["x-ankiquest-csrf"]].filter(Boolean).join(" "));
    if (req.method() === "DELETE") {
      return route.fulfill({status: 204});
    }
    listed++;
    // A malformed list cannot be used to construct a withdrawal URL.
    const row = {submitted: 1800000000000, receipt: listed === 1 ? "../bad" : receipt};
    return route.fulfill({json: {reports: listed > 2 ? [] : [row]}});
  });
  await page.addScriptTag({content: `
    window.AnkiQuestI18n = {t: key => key, language: "en"};
    ${prefix("reports", "export const reports")}
    const draft = new Reports();
    async function settings() {
      await draft.connect({user: "alice", token: "synthetic"});
      document.querySelector("main").innerHTML = draft.settingsButton();
      document.querySelector("[data-report-list]").onclick = () => draft.showReports();
    }
  `});
  await page.evaluate("settings()");
  assert.deepEqual(calls, []);
  const button = (name: string) => page.getByRole("button", {name, exact: true});
  await button("Your reports").click();
  await button("Try again").click();
  await button("Withdraw report").waitFor();
  assert.ok(!(await page.content()).includes(receipt));
  assert.equal(await page.locator("time").getAttribute("datetime"), new Date(1800000000000).toISOString());

  page.once("dialog", dialog => dialog.dismiss());
  await button("Withdraw report").click();
  assert.equal(calls.length, 2);
  page.once("dialog", dialog => dialog.accept());
  await button("Withdraw report").click();
  await page.getByText("Report withdrawn", {exact: true}).waitFor();
  assert.equal(await page.locator("time").count(), 0);
  await button("Close").click();
  await button("Your reports").click();
  await page.getByText("No reports to withdraw.").waitFor();
  await page.evaluate("draft.clear()");
  await page.locator("dialog").waitFor({state: "detached"});

  const get = `GET ${path} Bearer synthetic`;
  assert.deepEqual(calls, [get, get, `DELETE ${path}/${receipt} Bearer synthetic 1`, get]);
});
