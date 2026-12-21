/* Reporting stays off until disclosure and access review. Only the server
   can establish that the account still has access to a selected item. */
import {escape as esc} from "./common.ts";
import {request} from "./http.ts";

type Source = {profile: string} | {group: number} | {notification: number};
interface Notice {id: number; sender: string; kind: string; action_required?: boolean}
type Access = {phase: "checking"} | {phase: "ready"; session: OwnerSession};
type Action = {kind: "send"} | {kind: "withdraw"; receipt: string} | {kind: "done"};
const receiptFormat = /^[0-9a-f]{64}$/;
const reasons = new Set(["spam", "harassment", "other"]);

function selection(kind: string | undefined, value: string | undefined): Source | null {
  if (!value) {
    return null;
  }
  if (kind === "profile") {
    return {profile: value};
  }

  const id = Number(value);
  if (!Number.isSafeInteger(id) || id < 1) {
    return null;
  }
  if (kind === "notification") {
    return {notification: id};
  }
  return kind === "group" ? {group: id} : null;
}

interface Receipt {receipt: string; submitted: number}

function validReceipt(item: Receipt) {
  return typeof item?.receipt === "string" && receiptFormat.test(item.receipt)
    && Number.isSafeInteger(item.submitted) && item.submitted > 0
    && Number.isFinite(new Date(item.submitted).getTime());
}

function reportsUrl(session: OwnerSession) {
  return "/api/reports/" + encodeURIComponent(session.user);
}

function withdraw(session: OwnerSession, receipt: string) {
  return request(reportsUrl(session) + "/" + receipt, {session, method: "DELETE"});
}

function withdrawalRow(dialog: HTMLDialogElement, session: OwnerSession, receipt: string, submitted: number) {
  const {t: aqText, language} = AnkiQuestI18n;
  const status = dialog.querySelector<HTMLElement>("[role=status]")!;
  const row = document.createElement("div");
  row.className = "list-row";
  const time = document.createElement("time");
  const date = new Date(submitted);
  time.dateTime = date.toISOString();
  time.textContent = date.toLocaleString(language);
  const remove = document.createElement("button");
  remove.type = "button";
  remove.textContent = aqText("Withdraw report");
  remove.onclick = async () => {
    if (!dialog.open || remove.disabled || !window.confirm(aqText("Withdraw this report?"))) {
      return;
    }
    remove.disabled = true;
    try {
      await withdraw(session, receipt);
      if (!dialog.open) {
        return;
      }
      row.remove();
      status.textContent = aqText("Report withdrawn");
      dialog.querySelector<HTMLButtonElement>("[data-dismiss]")!.focus();
    } catch {
      remove.disabled = false;
      status.textContent = aqText("Could not complete the report action. Try again.");
    }
  };
  row.append(time, remove);
  return row;
}

class Reports {
  #access?: Access;
  #dialog?: HTMLDialogElement;

  clear() {
    this.#access = undefined;
    this.#dialog?.close();
    this.#dialog = undefined;
  }

  async connect(session: OwnerSession) {
    if (this.#access?.phase === "ready" && this.#access.session === session) {
      return;
    }
    this.clear();
    const check: Access = {phase: "checking"};
    this.#access = check;
    try {
      const data = await request<{features: unknown}>("/api/capabilities");
      if (this.#access === check && Array.isArray(data.features) && data.features.includes("reports")) {
        this.#access = {phase: "ready", session};
      }
    } catch {
      // Keep the friends list and inbox available on older servers.
    }
  }

  button(kind: "profile" | "group" | "notification", value: string | number) {
    if (this.#access?.phase !== "ready" || !selection(kind, String(value))) {
      return "";
    }
    if (kind === "profile" && value === this.#access.session.user) {
      return "";
    }
    const {t: aqText} = AnkiQuestI18n;
    return `<button type="button" data-report="${kind}" data-reference="${esc(value)}">${esc(aqText("Report"))}</button>`;
  }

  notice(item: Notice) {
    if (this.#access?.phase !== "ready" || !item.sender || item.sender === this.#access.session.user) {
      return "";
    }
    const invite = item.kind === "group_invite" && item.action_required;
    if (!invite && item.kind !== "message" && item.kind !== "reply") {
      return "";
    }
    return this.button("notification", item.id);
  }

  #createDialog() {
    const dialog = document.createElement("dialog");
    this.#dialog = dialog;
    dialog.setAttribute("aria-labelledby", "report-title");
    dialog.onclose = () => {
      if (this.#dialog === dialog) {
        this.#dialog = undefined;
      }
      dialog.remove();
    };
    return dialog;
  }

  settingsButton() {
    if (this.#access?.phase !== "ready") {
      return "";
    }
    const {t: aqText} = AnkiQuestI18n;
    return `<button type="button" data-report-list>${esc(aqText("Your reports"))}</button>`;
  }

  // Read receipts only when requested. A withdrawal needs no copy of
  // the source, and still works after it disappears from the inbox.
  async showReports() {
    if (this.#access?.phase !== "ready" || this.#dialog?.open) {
      return;
    }
    const {session} = this.#access;
    const url = reportsUrl(session);
    const {t: aqText} = AnkiQuestI18n;
    const dialog = this.#createDialog();
    dialog.innerHTML = `<h2 id="report-title">${esc(aqText("Your reports"))}</h2>
      <p class="status" role="status">${esc(aqText("Loading…"))}</p>
      <div class="stack"></div>
      <div class="actions">
        <button type="button" data-retry hidden>${esc(aqText("Try again"))}</button>
        <button type="button" data-dismiss>${esc(aqText("Close"))}</button>
      </div>`;
    const status = dialog.querySelector<HTMLElement>("[role=status]")!;
    const list = dialog.querySelector<HTMLElement>(".stack")!;
    const retry = dialog.querySelector<HTMLButtonElement>("[data-retry]")!;
    const close = dialog.querySelector<HTMLButtonElement>("[data-dismiss]")!;
    close.onclick = () => dialog.close();
    document.body.append(dialog);
    dialog.showModal();

    const load = async () => {
      retry.hidden = true;
      status.textContent = aqText("Loading…");
      try {
        const {reports} = await request<{reports: Receipt[]}>(url, {session});
        if (!dialog.open) {
          return;
        }
        if (!Array.isArray(reports) || !reports.every(validReceipt)) {
          throw new Error();
        }
        status.textContent = reports.length ? "" : aqText("No reports to withdraw.");
        for (const {receipt, submitted} of reports) {
          list.append(withdrawalRow(dialog, session, receipt, submitted));
        }
      } catch {
        status.textContent = aqText("Could not complete the report action. Try again.");
        retry.hidden = false;
      }
    };
    retry.onclick = load;
    await load();
  }

  open(button: HTMLButtonElement) {
    const source = selection(button.dataset.report, button.dataset.reference);
    if (!source || this.#access?.phase !== "ready" || this.#dialog?.open) {
      return;
    }
    const {session} = this.#access;
    const url = reportsUrl(session);
    const {t: aqText} = AnkiQuestI18n;
    const dialog = this.#createDialog();
    dialog.innerHTML = `<form>
      <h2 id="report-title">${esc(aqText("Report"))}</h2>
      <p class="intro">${esc(aqText("The server stores your username. Operators see the selected item, its author and your reason. Reporting does not mute anyone. Reports are deleted 30 days after resolution or 90 days after submission, whichever comes first."))}</p>
      <label class="field"><select required autofocus>
        <option value="" disabled selected>${esc(aqText("Choose a reason"))}</option>
        <option value="spam">${esc(aqText("Spam"))}</option>
        <option value="harassment">${esc(aqText("Harassment"))}</option>
        <option value="other">${esc(aqText("Other"))}</option>
      </select></label>
      <p class="status" role="status"></p>
      <div class="actions">
        <button type="submit" class="primary">${esc(aqText("Send report"))}</button>
        <button type="button">${esc(aqText("Cancel"))}</button>
      </div>
    </form>`;
    const reason = dialog.querySelector("select")!;
    reason.setAttribute("aria-label", aqText("Choose a reason"));
    const status = dialog.querySelector<HTMLElement>("[role=status]")!;
    const submit = dialog.querySelector<HTMLButtonElement>("[type=submit]")!;
    const cancel = dialog.querySelector<HTMLButtonElement>("[type=button]")!;
    cancel.onclick = () => dialog.close();

    // The receipt belongs only to this confirmation. Never persist it in
    // browser storage or put it in the document.
    let action: Action = {kind: "send"};
    dialog.querySelector("form")!.onsubmit = async event => {
      event.preventDefault();
      if (!dialog.open || submit.disabled || action.kind === "done") {
        return;
      }
      if (action.kind === "send" && !reasons.has(reason.value)) {
        return;
      }
      // A retry must send the original selection, even after a lost response.
      submit.disabled = true;
      reason.disabled = true;
      cancel.textContent = aqText("Close");
      status.textContent = "";
      try {
        if (action.kind === "send") {
          const result = await request<{receipt: unknown}>(url, {session, json: {source, reason: reason.value}});
          if (typeof result.receipt !== "string" || !receiptFormat.test(result.receipt)) {
            throw new Error();
          }
          if (!dialog.open) {
            return;
          }
          action = {kind: "withdraw", receipt: result.receipt};
          reason.hidden = true;
          status.textContent = aqText("Report sent");
          submit.textContent = aqText("Withdraw report");
          cancel.focus();
        } else {
          await withdraw(session, action.receipt);
          if (!dialog.open) {
            return;
          }
          action = {kind: "done"};
          status.textContent = aqText("Report withdrawn");
          submit.hidden = true;
          cancel.focus();
        }
      } catch {
        status.textContent = aqText("Could not complete the report action. Try again.");
      } finally {
        submit.disabled = false;
      }
    };
    document.body.append(dialog);
    dialog.showModal();
  }
}

const reviewed = false;
export const reports = reviewed ? new Reports() : null;
