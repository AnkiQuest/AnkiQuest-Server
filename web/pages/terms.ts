/* The terms of use: a signed-in player who hasn't accepted them can do it here. */
import {request} from "../http";

(async () => {
  const [access] = await Promise.all([AnkiQuestSite!.status(), AnkiQuestI18n.ready]);
  const user = access?.member?.user;
  const version = access?.terms;
  if (typeof user !== "string" || typeof version !== "number" || access?.terms_accepted !== false) {
    return;
  }

  const {t: aqText} = AnkiQuestI18n;
  const box = document.getElementById("terms-accept")!;
  const button = box.querySelector("button")!;
  const status = document.getElementById("terms-status")!;
  box.hidden = false;
  button.addEventListener("click", async () => {
    button.disabled = true;
    try {
      await request(`/api/terms/${encodeURIComponent(user)}`, {json: {version}});
      box.hidden = true;
      status.textContent = aqText("You accepted the terms of use.");
    } catch {
      status.textContent = aqText("That could not be saved. Please try again.");
      button.disabled = false;
    }
  });
})();
