/* Private Today, study history, session recap and account settings. */
import {type ClosingWeek, type NextWeek, day, escape as esc, hourOptions, nativeAccount, number, weekNotice} from "./common";
import {failure, refused, request as call, send} from "./http";
import {reports} from "./reports";

(() => {
  "use strict";
  interface Quest { title: string; progress: number; target: number; done: boolean; reward: number }
  type Policy = "private" | "ask" | "auto";
  type GoalMode = "off" | "cards" | "minutes" | "backlog";
  type Measured = Exclude<GoalMode, "off">;
  interface Goal { mode: GoalMode; value?: number | null; since?: number | null; chosen?: boolean }
  interface GoalProgress extends Goal { progress?: number | null; reached?: boolean; day?: number | null }
  interface Sharing { policies: Record<string, Policy>; daily_cap: number }
  interface Win { id: number; kind: string; created_at: number; title: string; body: string; policy: Policy; shared_with_friends: boolean; link: {url: string; image: string} | null }
  interface Profile { user: string; display: string; level: number; streak: number; today: {reviews: number; xp: number; minutes?: number; streak_minutes?: number}; quests: Quest[]; day_ends_at?: number; goal?: GoalProgress | null; closing_week?: ClosingWeek; next_week?: NextWeek }
  /** `state` and `streak_minutes` are the server's verdict on the day; older servers leave them out. */
  interface StudyDay { date: string; reviews: number; time_ms: number; xp: number; new_cards: number; streak: number; frozen: boolean; streak_minutes?: number; state?: "met" | "unverified" | "short" | "frozen" | "skipped" | "none" }
  interface StudySession { started_at: number; ended_at: number; reviews: number; time_ms: number; new_cards: number }
  interface StudyHistory { year: number; years: number[]; days: StudyDay[]; last_review_at: number | null; last_received_at: number | null; latest_session: StudySession | null }
  interface Challenges { challenges: {id: number; title: string; status: string; members: {user: string; status: string}[]}[] }
  interface Activity { unread_count: number }
  interface Person { user: string; display: string }
  type ReminderKey = "gentle_daily" | "urgent_streak" | "freeze_used" | "freeze_refill" | "milestone" | "weekly_closing" | "weekly_recap";
  type Reminders = Record<ReminderKey, boolean> & {reminder_hour: number; quiet_start: number; quiet_end: number; daily_limit: number};
  interface Settings {
    companion?: {companion: string} | null;
    reminders?: Reminders | null;
    freezes?: {enabled: boolean; freezes: number; capacity: number; rest_days?: number[]} | null;
    nudges?: {receiving: boolean; automatic_receiving: boolean; friends: (Person & {muted_by_me: boolean})[]} | null;
    subscriptions?: Subscriptions | null;
    decks?: {decks: {id: string; name: string; enabled: boolean; recipients: string[]}[]; recipients: Person[]; celebrations: boolean} | null;
    sharing?: Sharing | null;
    goal?: Goal | null;
  }
  /** `/api/deck-subscriptions/{user}` (`ReceivingSettings` in src/decks.rs). */
  interface Subscriptions { enabled: boolean; senders: Person[]; unsubscribed_senders: string[]; sharing_senders: string[]; muted_senders?: string[] }
  interface Account { display: string; created_at: number; password?: boolean; confirmed_until?: number | null }
  /** `sign_in` is absent from older servers. */
  interface SignIn { account: boolean; password: boolean; providers: {provider: string; name: string; linked: boolean}[]; sign_in?: "password" | "provider" | "token_only" }
  interface Device { id: string; kind: "app" | "web"; name: string | null; created_at: number; last_used_at?: number | null; current: boolean }
  interface Group { id: number; name: string; owner: boolean; invite: string | null; members: Person[] }
  interface Social { groups: Group[]; friends: Person[]; incoming: Person[]; outgoing: Person[]; public: boolean; muted: Person[]; blocked?: Person[] }
  interface Invite { name: string; members: number }
  /** `GET /api/unlocks/{user}`: `progress` lists each locked companion that shows before it is earned. */
  interface UnlockProgress { kind: "level" | "study_hours" | "streak"; value: number; goal: number }
  interface Unlocks { unlocks: string[]; progress?: Record<string, UnlockProgress> }
  /** `/api/two-factor/{user}`; `secret`, `otpauth_uri` and `recovery_codes` come only from the action that made them. */
  interface TwoFactor { available: boolean; state: "off" | "pending" | "on"; recovery_codes_left: number; secret?: string; otpauth_uri?: string; recovery_codes?: string[] }
  type SettingName = keyof Settings;
  interface State {
    session: OwnerSession | null; epoch: number; profile: Profile | null; study: StudyHistory | null; challenges: Challenges | null; activity: Activity | null;
    settings: Settings; errors: Record<string, string>; year: number | null; selected: string | null; native: boolean;
    canBlock: boolean; social: Social | null; invite: Invite | null; account: Account | null; signIn: SignIn | null; devices: Device[] | null; unlocks: Unlocks | null; twoFactor: TwoFactor | null;
    wins: Win[] | null; winsError: string; winsMore: boolean; winsLoading: boolean; winStatus: Record<number, {text: string; error: boolean}>;
  }

  const {t:tr, html} = AnkiQuestI18n;
  const site = AnkiQuestSite;
  const $ = <E extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as E;
  const when = (value: unknown) => new Date(Number(value)).toLocaleString(AnkiQuestI18n.language, {dateStyle:"medium", timeStyle:"short"});
  const date = (value: string) => day(value, {dateStyle:"full"});
  const path = location.pathname.replace(/\/+$/, "");
  const page = path === "/history" ? "history" : path === "/settings" ? "settings" : path === "/friends" ? "friends" : path.startsWith("/join/") ? "join" : "today";
  const inviteCode = page === "join" ? decodeURIComponent(path.slice("/join/".length)) : "";
  let reminders: [ReminderKey, string][] = [];
  let moments: [string, string][] = [], policies: [Policy, string][] = [], goalModes: [GoalMode, string][] = [];
  const momentDefaults: Record<string, Policy> = {daily_goal:"ask", streak_secured:"private", streak:"ask", level:"ask", achievement:"ask", record:"ask", quest:"private", conquered:"ask", place:"ask", challenge:"ask"};
  const goalLimits: Record<Measured, {min: number; max: number; fallback: number}> = {cards:{min:1,max:5000,fallback:100}, minutes:{min:1,max:600,fallback:20}, backlog:{min:1,max:365,fallback:30}};
  const backlogPresets = [7, 14, 30, 60];
  const winPage = 10;
  const cards = new Map<number, Promise<string>>();
  const state: State = {session:null, epoch:0, profile:null, study:null, challenges:null, activity:null, settings:{}, errors:{}, year:null, selected:null, native:false, canBlock:false, social:null, invite:null, account:null, signIn:null, devices:null, unlocks:null, twoFactor:null, wins:null, winsError:"", winsMore:false, winsLoading:false, winStatus:{}};
  document.querySelector<HTMLElement>("[data-site-header]")!.dataset.siteSection = page === "settings" ? "settings" : "today";
  // Text waits for translations; restore() does too, so reminders are set before any render.
  void AnkiQuestI18n.ready.then(() => {
    const titles = {today:tr("Today"), history:tr("Study history"), settings:tr("Your settings"), friends:tr("Friends and groups"), join:tr("Join a group")};
    const intros = {
      today:tr("Your progress, one day at a time."),
      history:tr("Every day you showed up adds to your story."),
      settings:tr("Choose how AnkiQuest encourages you and what you share."),
      friends:tr("Study with the people you choose. Only they see your progress unless you make your profile public."),
      join:tr("You were invited to study together."),
    };
    reminders = [
      ["gentle_daily",tr("Gentle daily reminder")], ["urgent_streak",tr("Unprotected streak warning")],
      ["freeze_used",tr("Freeze used")], ["freeze_refill",tr("Freeze refill reminder")],
      ["milestone",tr("Streak milestones")], ["weekly_closing",tr("Weekly competition closing")],
      ["weekly_recap",tr("Weekly recap")],
    ];
    moments = [
      ["daily_goal",tr("Daily goal")], ["streak_secured",tr("Streak secured")], ["streak",tr("Streak milestones")],
      ["level",tr("Level ups")], ["achievement",tr("Achievements")], ["record",tr("Personal bests")],
      ["quest",tr("Daily quests")], ["conquered",tr("Conquered cards")], ["place",tr("Top 3 on the weekly board")],
      ["challenge",tr("Challenges completed")],
    ];
    policies = [["private",tr("Only me")], ["ask",tr("Ask me")], ["auto",tr("Tell friends automatically")]];
    goalModes = [["backlog",tr("Clear my backlog in N days")], ["cards",tr("Cards per day")], ["minutes",tr("Minutes per day")], ["off",tr("No daily goal")]];
    $("personal-title").textContent = titles[page];
    $("personal-intro").textContent = intros[page];
    document.title = titles[page] + " · AnkiQuest";
  });
  document.querySelectorAll<HTMLAnchorElement>("[data-personal-tab]").forEach(tab => {
    tab.href = site.href("/" + tab.dataset.personalTab);
    if (tab.dataset.personalTab === page) tab.setAttribute("aria-current", "page");
  });
  $("personal-refresh").addEventListener("click", () => load());
  document.querySelector(".skip")!.addEventListener("click", event => { event.preventDefault(); $("personal-app").focus(); });

  function showGate(message = "") {
    state.epoch++;
    reports.clear();
    state.session = null;
    state.profile = state.study = state.challenges = state.activity = null;
    state.settings = {};
    state.social = state.invite = null;
    forgetWins();
    $("personal-gate").hidden = false;
    void site.status().then(access => { if (access?.registration) $("personal-login").hidden = false; });
    ($<HTMLFormElement>("personal-connect").elements.namedItem("token") as HTMLInputElement).value = "";
    $("personal-connect").querySelectorAll<HTMLInputElement | HTMLButtonElement>("input,button").forEach(control => control.disabled = false);
    $("personal-content").hidden = true;
    $("personal-refresh").hidden = true;
    $("personal-error").hidden = true;
    $("connect-status").textContent = message;
    $("personal-app").setAttribute("aria-busy", "false");
  }
  function useAccount(session: OwnerSession | null, native = false) {
    if (!session?.user) return showGate();
    if (state.session?.user === session.user && state.session?.token === session.token) return;
    reports.clear();
    state.session = session;
    state.native = native;
    forgetWins();
    state.year = null;
    state.selected = null;
    site.setProfile(session.user, true);
    $("personal-gate").hidden = true;
    $("personal-content").hidden = false;
    $("personal-refresh").hidden = false;
    load();
  }
  async function restore() {
    await AnkiQuestI18n.ready;
    const native = nativeAccount();
    if (native) return useAccount(native, true);
    if (state.native) return showGate(tr("Your account changed. Reconnect to continue."));
    const member = await site.member();
    if (member) useAccount(member);
    else showGate();
  }
  async function request<T = unknown>(route: string, body?: unknown, session = state.session, method?: string, headers?: Record<string, string>): Promise<T | null> {
    if (!session) throw Error(tr("Connect your account first."));
    try {
      return await call<T | null>(route, {session, json: body, ...(method ? {method} : {}), ...(headers ? {headers} : {})});
    } catch (cause) {
      if (!refused(cause)) throw cause;
      const rejected = cause.status === 401 || cause.status === 403;
      cause.message = rejected ? tr("Your account could not be verified. Reconnect with your own token.")
        : cause.detail || tr("This section could not load. Check your connection and try again.");
      if (rejected && state.session === session) showGate(cause.message);
      throw cause;
    }
  }
  const owner = <T = unknown>(route: string, body?: unknown, session = state.session, method?: string, headers?: Record<string, string>) => request<T>(route + "/" + encodeURIComponent(session!.user), body, session, method, headers);
  /** Tells the server this page shows locked companions, so it refuses one that is still locked. */
  const SHOWS_LOCKS = {"X-AnkiQuest-Companions": "milestones"};
  function error(message: string) {
    $("personal-error").hidden = false;
    $("personal-error").textContent = message;
    $<HTMLButtonElement>("personal-refresh").disabled = false;
    $("personal-app").setAttribute("aria-busy", "false");
  }
  async function load() {
    const session = state.session;
    if (!session) return;
    const epoch = ++state.epoch;
    $("personal-error").hidden = true;
    $("personal-app").setAttribute("aria-busy", "true");
    $<HTMLButtonElement>("personal-refresh").disabled = true;
    $("personal-content").innerHTML = html`<p class="loading-copy" role="status">${tr("Loading your progress…")}</p>`;
    try {
      if (page === "friends") {
        const access = reports.connect(session);
        const [social, canBlock] = await Promise.all([
          owner<Social>("/api/social",undefined,session),
          call<{features?: unknown}>("/api/capabilities")
            .then(data => Array.isArray(data?.features) && data.features.includes("block"))
            .catch(() => false),
        ]);
        if (access) {
          await access;
        }
        if (state.session !== session || state.epoch !== epoch) return;
        state.social = social;
        state.canBlock = canBlock;
        renderFriends();
      } else if (page === "join") {
        const [invite,social] = await Promise.allSettled([request<Invite>(`/api/invites/${encodeURIComponent(inviteCode)}`,undefined,session),owner<Social>("/api/social",undefined,session)]);
        if (state.session !== session || state.epoch !== epoch) return;
        if (social.status === "rejected") throw social.reason;
        state.social = social.value;
        state.invite = invite.status === "fulfilled" ? invite.value : null;
        renderJoin();
      } else if (page === "settings") {
        const access = reports.connect(session);
        const names: SettingName[] = ["companion","reminders","freezes","nudges","subscriptions","decks","sharing","goal"];
        const calls = [owner("/api/companion",undefined,session),owner("/api/community/reminders",undefined,session),owner("/api/streak-freezes",undefined,session),owner("/api/friend-nudges",undefined,session),owner("/api/deck-subscriptions",undefined,session),owner("/api/decks",undefined,session),owner("/api/sharing",undefined,session),owner("/api/goal",undefined,session)];
        const [results, account, signIn, devices, unlocks, twoFactor] = await Promise.all([Promise.allSettled(calls), owner<Account>("/api/accounts",undefined,session).catch(() => null), owner<SignIn>("/api/sign-in",undefined,session).catch(() => null), owner<{devices: Device[]}>("/api/devices",undefined,session).catch(() => null), owner<Unlocks>("/api/unlocks",undefined,session).catch(() => null), owner<TwoFactor>("/api/two-factor",undefined,session).catch(() => null)]);
        if (access) {
          await access;
        }
        if (state.session !== session || state.epoch !== epoch) return;
        state.account = account;
        state.twoFactor = twoFactor;
        state.unlocks = unlocks;
        state.signIn = signIn;
        state.devices = devices?.devices ?? null;
        state.errors = {};
        results.forEach((result,index) => {
          const settings = state.settings as Record<SettingName, unknown>;
          if (result.status === "fulfilled") settings[names[index]] = result.value;
          else { settings[names[index]] = null; state.errors[names[index]] = (result.reason as Error).message; }
        });
        renderSettings();
        showLinkedCard();
      } else {
        const year = state.year == null ? "" : `?year=${state.year}`;
        const [profile,study,challenges,activity,wins] = await Promise.allSettled([
          owner<Profile>("/api/profile",undefined,session),
          request<StudyHistory>(`/api/study/${encodeURIComponent(session.user)}${year}`,undefined,session),
          owner<Challenges>("/api/community/challenges",undefined,session),
          request<Activity>(`/api/activity/${encodeURIComponent(session.user)}?days=30&limit=20`,undefined,session),
          page === "today" ? request<unknown>(`/api/wins/${encodeURIComponent(session.user)}?limit=${winPage}`,undefined,session) : Promise.resolve(null),
        ]);
        if (state.session !== session || state.epoch !== epoch) return;
        if (study.status === "rejected") throw study.reason;
        state.profile = profile.status === "fulfilled" ? profile.value : null;
        state.study = study.value;
        state.challenges = challenges.status === "fulfilled" ? challenges.value : null;
        state.activity = activity.status === "fulfilled" ? activity.value : null;
        state.year = study.value!.year;
        if (page === "today") {
          forgetWins();
          if (wins.status === "fulfilled") { state.wins = winRows(wins.value); state.winsMore = state.wins.length >= winPage; }
          else state.winsError = (wins.reason as Error).message;
          renderToday();
        } else renderHistory();
      }
    } catch (cause) {
      if (state.session === session && state.epoch === epoch) error((cause as Error).message);
    } finally {
      if (state.session === session && state.epoch === epoch) {
        $<HTMLButtonElement>("personal-refresh").disabled = false;
        $("personal-app").setAttribute("aria-busy", "false");
      }
    }
  }
  function link(route: string,label: string,primary=false) {
    const [path,fragment] = route.split("#");
    return html`<a class="button-link${primary ? " primary" : ""}" href="${esc(site.href(path, fragment ? "#"+fragment : ""))}">${esc(label)}</a>`;
  }
  function freshness() {
    const sync = state.study?.last_received_at, review = state.study?.last_review_at;
    if (sync) return html`<span class="personal-stamp">${tr("Study data updated: ")}${esc(when(sync))}</span>`;
    if (review) return html`<span class="personal-stamp">${tr("Latest uploaded review: ")}${esc(when(review))}</span>`;
    return html`<span class="personal-stamp">${tr("No reviews uploaded yet.")}</span>`;
  }
  function recap() {
    const session = state.study?.latest_session;
    if (!session) return html`<article class="card"><h2>${tr("Latest synced session")}</h2><p class="section-intro">${tr("Your next study session will appear after its reviews are uploaded.")}</p></article>`;
    const time = Number(session.time_ms) < 60000 ? tr("under a minute") : tr`${Math.round(Number(session.time_ms)/60000)} minutes`;
    return html`<article class="card"><div class="card-head"><div><h2>${tr("Latest synced session")}</h2><p>${esc(when(session.ended_at))}</p></div><span class="chip green">${tr("Nice work")}</span></div><div class="personal-summary"><div><strong>${number(session.reviews)}</strong><span>${tr("reviews")}</span></div><div><strong>${esc(time)}</strong><span>${tr("study time")}</span></div><div><strong>${number(session.new_cards)}</strong><span>${tr("new cards")}</span></div></div><p class="settings-hint">${tr("This recap groups reviews separated by less than five minutes on the same Anki day. It appears after those reviews reach AnkiQuest.")}</p></article>`;
  }
  function quest(quest: Quest) {
    return html`<div class="personal-quest"><div class="toolbar"><strong>${esc(quest.title)}</strong><span class="chip ${quest.done ? "green" : ""}">${quest.done ? tr("Complete") : tr("In progress")}</span></div><progress max="${Math.max(1,Number(quest.target)||1)}" value="${Math.max(0,Number(quest.progress)||0)}"></progress><small>${number(quest.progress)} / ${number(quest.target)} · +${number(quest.reward)} XP</small></div>`;
  }
  function activeGoals() {
    const all = state.challenges?.challenges || [];
    const visible = all.filter(goal => !["complete","cancelled","declined","expired"].includes(goal.status)).slice(0,3);
    const invited = visible.filter(goal => goal.members?.some(member => member.user === state.session!.user && member.status === "invited"));
    const unread = Number(state.activity?.unread_count || 0);
    return html`<article class="card"><div class="card-head"><div><h2>${tr("Study with friends")}</h2><p>${invited.length===1 ? tr("One invitation waiting for you") : invited.length ? tr`${invited.length} invitations waiting for you` : tr("A little encouragement goes a long way.")}</p></div><span class="symbol" aria-hidden="true">✦</span></div>${visible.length ? html`<div class="stack">${visible.map(goal => html`<div class="list-row"><span class="symbol" aria-hidden="true">★</span><div class="row-text"><strong>${esc(goal.title)}</strong><small>${goal.members?.some(member => member.user === state.session!.user && member.status === "invited") ? tr("Invitation waiting") : tr("Friend goal in progress")}</small></div><a class="button-link" href="${esc(site.href("/community","#challenge-"+encodeURIComponent(goal.id)))}">${tr("Open")}</a></div>`).join("")}</div>` : html`<p class="section-intro">${tr("Start a small goal together or cheer on a friend.")}</p>`}<div class="personal-actions">${link("/community#challenges",tr("Friends"),true)}${link("/community#activity",unread ? tr`${unread} new updates` : tr("Activity"))}</div></article>`;
  }
  function renderToday() {
    const profile = state.profile, today: Partial<Profile["today"]> = profile?.today || {}, quests = profile?.quests || [];
    const reviewed = Number(today.reviews || 0), needed = Number(today.streak_minutes || 0);
    const streakNote = needed > 0 ? tr`${number(Math.min(Number(today.minutes || 0), needed))} of ${number(needed)} minutes today` : tr("Anki study days");
    const lead = reviewed ? tr("Every review moved you forward today.") : tr("A small start still counts. Your cards are waiting in Anki.");
    $("personal-content").innerHTML = html`<section class="personal-lead"><div class="eyebrow">${tr("Your Anki day")}</div><h2>${profile ? tr`Hello, ${esc(profile.display)}.` : tr("A fresh page for today.")}</h2><p>${lead}</p><div class="personal-actions">${link("/community#challenges",tr("See friend goals"),true)}${link("/history",tr("View study history"))}<a class="button-link" href="https://ankiweb.net/decks" target="_blank" rel="noopener noreferrer">${tr("Study in AnkiWeb ↗")}</a></div>${freshness()}</section><div class="kpis">${site.kpi(tr("Reviews today"),number(today.reviews),tr("Synced from Anki"),"blue")}${site.kpi(tr("Today's XP"),number(today.xp),tr("Every card counts"),"gold")}${site.kpi(tr("Current streak"),number(profile?.streak || 0),streakNote,"green")}${site.kpi(tr("Level"),number(profile?.level || 1),tr("Keep moving forward"))}</div>${weekNotice(state.profile?.closing_week, state.profile?.next_week)}${goalMeter()}<div class="grid"><article class="card"><div class="card-head"><div><h2>${tr("Today's quests")}</h2><p>${tr("Three small wins to aim for.")}</p></div></div>${quests.length ? html`<div class="stack">${quests.map(quest).join("")}</div>` : html`<p class="personal-empty">${tr("Upload some reviews to see your quests.")}</p>`}</article>${activeGoals()}</div><article class="card personal-wins" id="today-wins">${winsBody()}</article>${recap()}`;
    loadCards();
  }
  function ankiToday(profile: Profile | null | undefined) {
    const offset = new Date().getTimezoneOffset() * 60000;
    return profile?.day_ends_at ? Math.floor((profile.day_ends_at - offset) / 86400000) - 1 : Math.floor((Date.now() - offset) / 86400000);
  }
  function planDay(goal: Goal, today: number) {
    const days = Math.max(1, Number(goal.value) || 1), since = Number(goal.since);
    if (!Number.isFinite(since)) return {day: 1, days};
    const elapsed = today - since;
    return {day: elapsed < 0 ? 1 : (elapsed % days) + 1, days};
  }
  function goalMeter() {
    const goal = state.profile?.goal;
    if (!goal) return "";
    const change = link("/settings#daily-goal", goal.mode === "off" ? tr("Set a daily goal") : tr("Change goal"));
    if (goal.mode === "off") return html`<article class="card personal-goal" id="today-goal"><div class="card-head"><div><h2>${tr("Daily goal")}</h2><p>${tr("No daily goal for now.")}</p></div></div><div class="personal-actions">${change}</div></article>`;
    const value = Math.max(1, Number(goal.value) || 1), progress = goal.progress == null ? null : Math.max(0, Number(goal.progress) || 0);
    const reached = !!goal.reached || (goal.mode !== "backlog" && progress != null && progress >= value);
    const plan = goal.mode === "backlog" ? planDay(goal, Number.isFinite(Number(goal.day)) && goal.day != null ? Number(goal.day) : ankiToday(state.profile)) : null;
    const target = goal.mode === "cards" ? tr`${number(value)} cards a day` : goal.mode === "minutes" ? tr`${number(value)} minutes a day` : tr`Clear the backlog in ${number(value)} days`;
    const detail = plan ? `${tr`Day ${number(plan.day)} of ${number(plan.days)}`} · ${reached ? tr("Today's share is done.") : tr("Your Anki app tells AnkiQuest when today's share is done.")}`
      : goal.mode === "cards" ? tr`${number(progress)} of ${number(value)} cards` : tr`${number(progress)} of ${number(value)} minutes`;
    const meter = plan ? html`<progress max="${plan.days}" value="${plan.day - (reached ? 0 : 1)}" aria-label="${tr("Daily goal")}"></progress>` : html`<progress max="${value}" value="${Math.min(progress ?? 0, value)}" aria-label="${tr("Daily goal")}"></progress>`;
    return html`<article class="card personal-goal${reached ? " reached" : ""}" id="today-goal"><div class="card-head"><div><h2>${tr("Daily goal")}</h2><p>${esc(target)}</p></div><span class="chip ${reached ? "green" : ""}">${reached ? tr("Goal reached") : tr("In progress")}</span></div>${meter}<p class="personal-goal-detail">${esc(detail)}</p><div class="personal-actions">${change}</div></article>`;
  }
  function forgetWins() {
    for (const card of cards.values()) card.then(url => URL.revokeObjectURL(url), () => {});
    cards.clear();
    state.wins = null; state.winsError = ""; state.winsMore = false; state.winsLoading = false; state.winStatus = {};
  }
  function winRows(payload: unknown): Win[] {
    const value = payload as {wins?: unknown; items?: unknown} | null;
    const rows = Array.isArray(payload) ? payload : Array.isArray(value?.wins) ? value.wins : Array.isArray(value?.items) ? value.items : [];
    return (rows as Win[]).filter(win => Number.isSafeInteger(Number(win?.id)));
  }
  function winsBody() {
    const wins = state.wins || [];
    const head = html`<div class="card-head"><div><h2>${tr("Your wins")}</h2><p>${tr("Every celebration from your studying. Share the ones you like.")}</p></div></div>`;
    const error = state.winsError ? html`<p class="status error" role="alert">${esc(state.winsError)}</p>` : "";
    const list = wins.length ? html`<div class="win-list">${wins.map(winRow).join("")}</div>` : state.wins ? html`<p class="personal-empty">${tr("Your wins will appear here as you study.")}</p>` : "";
    const more = state.winsMore && wins.length ? html`<button type="button" class="load-more" data-wins-more ${state.winsLoading ? "disabled" : ""}>${state.winsLoading ? tr("Loading…") : tr("Load earlier wins")}</button>` : "";
    return head + list + error + more;
  }
  function winRow(win: Win) {
    const id = Number(win.id), status = state.winStatus[id];
    const chips = [
      win.shared_with_friends ? html`<span class="chip green">${tr("Shared with friends")}</span>` : "",
      win.link ? html`<span class="chip blue">${tr("Link active")}</span>` : "",
      !win.shared_with_friends && !win.link && win.policy === "private" ? html`<span class="chip">${tr("Only you")}</span>` : "",
    ].join("");
    const linkBox = win.link ? html`<div class="win-link"><label class="field"><span>${tr("Public link")}</span><input readonly value="${esc(win.link.url)}" data-win-url></label><button type="button" data-win-action="unlink" data-win="${id}">${tr("Remove link")}</button></div>` : "";
    // Deck names are shared only with chosen friends; the owner can still download a picture.
    const linkAction = win.kind === "deck" ? "" : html`<button type="button" data-win-action="link" data-win="${id}" title="${esc(tr("Makes a public page for this card. Anyone with the link can see it."))}">${win.link ? tr("Copy link") : tr("Create public link")}</button>`;
    return html`<article class="win-item" data-win-id="${id}"><div class="win-thumb"><img data-win-card="${id}" alt="${esc(tr`Card: ${win.title}`)}" width="96" height="96" hidden></div><div class="win-text"><strong>${esc(win.title)}</strong>${win.body ? html`<span>${esc(win.body)}</span>` : ""}<small>${esc(when(Number(win.created_at) * 1000))}</small>${chips ? html`<div class="win-chips">${chips}</div>` : ""}</div><div class="win-actions"><button type="button" class="primary" data-win-action="friends" data-win="${id}">${tr("Share with friends")}</button>${linkAction}<button type="button" data-win-action="download" data-win="${id}">${tr("Download image")}</button></div>${linkBox}<p class="status${status?.error ? " error" : ""}" role="status" data-win-status>${esc(status?.text || "")}</p></article>`;
  }
  function renderWins() {
    const section = document.getElementById("today-wins");
    if (!section) return;
    section.innerHTML = winsBody();
    loadCards();
  }
  function cardURL(id: number, session: OwnerSession) {
    let card = cards.get(id);
    if (!card) {
      card = (async () => {
        const response = await send(`/api/wins/${encodeURIComponent(session.user)}/${id}/card.png`, {session});
        if (!response.ok) throw await failure(response);
        return URL.createObjectURL(await response.blob());
      })();
      const pending = card;
      pending.catch(() => { if (cards.get(id) === pending) cards.delete(id); });
      cards.set(id, pending);
    }
    return card;
  }
  function loadCards() {
    const session = state.session;
    if (!session) return;
    document.querySelectorAll<HTMLImageElement>("img[data-win-card]").forEach(image => {
      if (image.getAttribute("src")) return;
      cardURL(Number(image.dataset.winCard), session).then(url => {
        if (state.session !== session || !image.isConnected) return;
        image.src = url; image.hidden = false;
      }, () => {});
    });
  }
  async function loadWins() {
    const session = state.session, last = state.wins?.at(-1);
    if (!session || !last || state.winsLoading) return;
    state.winsLoading = true; state.winsError = ""; renderWins();
    try {
      const rows = winRows(await request<unknown>(`/api/wins/${encodeURIComponent(session.user)}?limit=${winPage}&before=${encodeURIComponent(last.id)}`, undefined, session));
      if (state.session !== session) return;
      const known = new Set(state.wins!.map(win => win.id));
      state.wins!.push(...rows.filter(win => !known.has(win.id)));
      state.winsMore = rows.length >= winPage;
    } catch (cause) {
      if (state.session === session) state.winsError = (cause as Error).message;
    } finally {
      if (state.session === session) { state.winsLoading = false; renderWins(); }
    }
  }
  function sayWin(id: number, text: string, error = false) {
    state.winStatus[id] = {text, error};
    const status = document.querySelector<HTMLElement>(`[data-win-id="${id}"] [data-win-status]`);
    if (status) { status.className = error ? "status error" : "status"; status.textContent = text; }
  }
  async function winAction(button: HTMLButtonElement) {
    const session = state.session, id = Number(button.dataset.win), action = button.dataset.winAction;
    const win = state.wins?.find(item => Number(item.id) === id);
    if (!session || !win || button.disabled) return;
    if (action === "unlink" && !button.dataset.armed) {
      button.dataset.armed = "1"; button.textContent = tr("Tap again to confirm");
      sayWin(id, tr("Anyone with the link will no longer see this card."));
      return;
    }
    button.disabled = true;
    try {
      if (action === "friends") {
        const result = await owner<{recipients?: number}>("/api/share", {win:id, to:"friends"}, session);
        if (state.session !== session) return;
        const count = Math.max(0, Number(result?.recipients) || 0);
        if (count) win.shared_with_friends = true;
        renderWins();
        sayWin(id, count === 0 ? tr("Nobody to tell yet") : count === 1 ? tr("Sent to 1 friend") : tr`Sent to ${number(count)} friends`);
      } else if (action === "link") {
        const result = await owner<{url: string; image: string}>("/api/share", {win:id, to:"link"}, session);
        if (state.session !== session || !result) return;
        win.link = {url:result.url, image:result.image};
        renderWins();
        let copied = false;
        try { await navigator.clipboard.writeText(result.url); copied = true; } catch (_) {}
        sayWin(id, copied ? tr("Link copied. Anyone with the link can see this card.") : tr("Copy the link below to share it. Anyone with the link can see this card."));
      } else if (action === "unlink") {
        await request(`/api/wins/${encodeURIComponent(session.user)}/${id}/link`, undefined, session, "DELETE");
        if (state.session !== session) return;
        win.link = null;
        renderWins();
        sayWin(id, tr("Link removed."));
      } else if (action === "download") {
        const url = await cardURL(id, session);
        if (state.session !== session) return;
        const anchor = document.createElement("a");
        anchor.href = url; anchor.download = `ankiquest-win-${id}.png`; document.body.append(anchor); anchor.click(); anchor.remove();
        sayWin(id, tr("Your download has started."));
      }
    } catch (cause) {
      if (state.session === session) sayWin(id, (cause as Error).message, true);
    } finally {
      button.disabled = false;
    }
  }
  function calendarMonth(year: number, month: number, map: Map<string, StudyDay>, max: number) {
    const first = new Date(Date.UTC(year,month,1)), count = new Date(Date.UTC(year,month+1,0)).getUTCDate();
    const pad = (first.getUTCDay()+6)%7;
    const title = new Intl.DateTimeFormat(AnkiQuestI18n.language,{month:"long",timeZone:"UTC"}).format(first);
    const monthDays = [...map.values()].filter(day=>Number(day.date.slice(5,7))===month+1);
    const monthReviews = monthDays.reduce((sum,day)=>sum+Number(day.reviews||0),0);
    const selectedMonth = state.selected?.startsWith(`${year}-${String(month+1).padStart(2,"0")}-`);
    const weekdays = [1,2,3,4,5,6,0].map(day => new Intl.DateTimeFormat(AnkiQuestI18n.language,{weekday:"narrow",timeZone:"UTC"}).format(new Date(Date.UTC(2024,0,7+day))));
    const cells = Array.from({length:pad},()=>html`<span aria-hidden="true"></span>`);
    for(let day=1;day<=count;day++) {
      const key = `${year}-${String(month+1).padStart(2,"0")}-${String(day).padStart(2,"0")}`;
      const item = map.get(key), reviews = Number(item?.reviews||0), verdict = dayState(item);
      // Only a day that counted toward the streak gets a study colour; the server says which did.
      const level = reviews && (verdict === "met" || verdict === "unverified") ? Math.min(4,1+Math.floor(reviews/Math.max(1,max)*3.99)) : 0;
      const frozen = verdict === "frozen" || verdict === "skipped";
      const short = verdict === "short" ? ` · ${esc(shortOf(item!))}` : "";
      const future = new Date(key+"T12:00:00Z").getTime() > Date.now()+12*3600000;
      cells.push(future && !item ? html`<span aria-hidden="true"></span>` : html`<button type="button" data-day="${key}" data-level="${level}" data-frozen="${frozen}" data-state="${verdict}" aria-pressed="${state.selected===key}" aria-label="${esc(date(key))}: ${number(reviews)} ${tr("reviews")}${frozen ? tr(", streak protected") : ""}${short}">${day}</button>`);
    }
    return html`<details class="card personal-month" ${selectedMonth?"open":""}><summary>${esc(title)}<small>${number(monthReviews)} ${tr("reviews")}</small></summary><div class="personal-month-body"><div class="personal-weekdays" aria-hidden="true">${weekdays.map(label=>html`<span>${esc(label)}</span>`).join("")}</div><div class="personal-calendar">${cells.join("")}</div></div></details>`;
  }
  /** The server's verdict on a day; for an older server's days, what `frozen` and the reviews say. */
  function dayState(day: StudyDay | undefined) {
    if (!day) return "none";
    return day.state ?? (day.frozen ? "frozen" : Number(day.reviews || 0) > 0 ? "met" : "none");
  }
  function shortOf(day: StudyDay) {
    return `${tr`${number(Math.floor(Number(day.time_ms || 0)/60000))} of ${number(day.streak_minutes || 0)} minutes`} · ${tr("Short of the streak minimum")}`;
  }
  function dayDetail() {
    if (!state.selected) return html`<article class="card" id="day-detail"><h2>${tr("Choose a day")}</h2><p class="section-intro">${tr("Select a square to see what happened that day.")}</p></article>`;
    const day = state.study!.days.find(item => item.date === state.selected) || {date:state.selected,reviews:0,time_ms:0,xp:0,new_cards:0,streak:0,frozen:false};
    return html`<article class="card" id="day-detail" tabindex="-1"><div class="card-head"><div><div class="eyebrow">${tr("Your Anki day")}</div><h2>${esc(date(day.date))}</h2></div>${day.frozen ? html`<span class="chip blue">${tr("Streak protected")}</span>` : dayState(day) === "short" ? html`<span class="chip">${esc(shortOf(day))}</span>` : dayState(day) === "unverified" ? html`<span class="chip">${tr("Time not known")}</span>` : ""}</div><div class="personal-summary"><div><strong>${number(day.reviews)}</strong><span>${tr("reviews")}</span></div><div><strong>${number(Math.floor(Number(day.time_ms)/60000))}</strong><span>${tr("minutes studied")}</span></div><div><strong>${number(day.xp)}</strong><span>${tr("XP earned")}</span></div><div><strong>${number(day.new_cards)}</strong><span>${tr("new cards")}</span></div><div><strong>${number(day.streak)}</strong><span>${tr("day streak")}</span></div></div><p class="settings-hint">${day.reviews ? tr("These totals reflect reviews uploaded to AnkiQuest.") : tr("No reviews recorded for this day.")}</p></article>`;
  }
  function renderHistory() {
    const days = state.study!.days || [], year = state.study!.year, map = new Map(days.map(day=>[day.date,day]));
    const max = Math.max(1,...days.map(day=>Number(day.reviews)||0));
    const years = [...new Set([year,...(state.study!.years||[])])].sort((a,b)=>b-a);
    if (!state.selected || !map.has(state.selected)) state.selected = [...days].reverse().find(day=>day.reviews>0)?.date || days.at(-1)?.date || null;
    const reviews = days.reduce((sum,day)=>sum+Number(day.reviews),0), studied = days.filter(day=>day.reviews>0).length, xp=days.reduce((sum,day)=>sum+Number(day.xp),0);
    $("personal-content").innerHTML = html`<div class="personal-year"><label for="history-year">${tr("Study year")}</label><select id="history-year">${years.map(item=>html`<option value="${item}" ${item===year?"selected":""}>${item}</option>`).join("")}</select>${freshness()}</div><div class="kpis">${site.kpi(tr("Reviews"),number(reviews),tr("This year"),"blue")}${site.kpi(tr("Study days"),number(studied),tr("This year"),"green")}${site.kpi(tr("XP earned"),number(xp),tr("This year"),"gold")}</div>${dayDetail()}<div class="personal-months">${Array.from({length:12},(_,month)=>calendarMonth(year,month,map,max)).join("")}</div><p class="settings-hint">${tr("A day follows your Anki cutoff. These are uploaded reviews, so another device may have newer activity until it syncs.")}</p>`;
  }
  function personRow(person: Person, actions: string) {
    return html`<div class="list-row">${site.avatar(person.user,person.display)}<div class="row-text"><strong>${esc(person.display)}</strong><small>${esc(person.user)}</small></div>${actions}</div>`;
  }
  const action = (label: string, body: Record<string, unknown>, extra = "") => html`<button type="button" data-social="${esc(JSON.stringify(body))}" ${extra}>${esc(label)}</button>`;
  const inviteLink = (code: string) => location.origin + site.href("/join/" + encodeURIComponent(code));
  const members = (count: number) => count === 1 ? tr("1 member") : tr`${count} members`;
  function blockForm(social: Social, me: string) {
    if (!state.canBlock) return "";
    const blocked = new Set(social.blocked?.map(person => person.user));
    const people = [...social.friends, ...social.incoming, ...social.outgoing, ...social.muted, ...social.groups.flatMap(group => group.members)];
    const choices = new Map(people.filter(p => p.user !== me && !blocked.has(p.user)).map(p => [p.user, p.display]));
    const options = Array.from(choices, ([user, display]) => html`<option value="${esc(user)}">${esc(display)}</option>`).join("");
    return html`<article class="card"><div class="card-head"><div><h2>${tr("Block a player")}</h2><p id="block-hint">${tr("Enter a username or choose someone you know.")}</p></div></div>
      <form id="block-form" class="social-form"><label class="field"><span>${tr("Username")}</span><input name="user" list="block-choices" required maxlength="32" aria-describedby="block-hint" autocomplete="off" spellcheck="false"></label>
      <datalist id="block-choices">${options}</datalist><button type="submit">${tr("Block")}</button></form></article>`;
  }
  function renderFriends() {
    const social = state.social!, me = state.session!.user;
    const muted = new Set(social.muted.map(person => person.user));
    const mute = (person: Person) => person.user === me ? ""
      : muted.has(person.user) ? action(tr("Unmute"),{action:"unmute",user:person.user})
      : action(tr("Mute"),{action:"mute",user:person.user},`data-confirm="${esc(tr`Mute ${person.display}? You won't hear from them. They are not told.`)}"`);
    const actions = (person: Person) => mute(person) + reports.button("profile", person.user);
    const visibility = html`<article class="card"><div class="card-head"><div><h2>${tr("Your profile")}</h2><p>${social.public ? tr("Anyone can see your profile.") : tr("Only your friends and groups can see your profile.")}</p></div></div>${check("",tr("Public profile"),social.public,tr("Off by default. Turn it on so anyone can open your profile and you are listed on the global leaderboard."),"data-social-public")}</article>`;
    const requests = social.incoming.length ? html`<h3>${tr("Friend requests")}</h3><div class="stack">${social.incoming.map(person=>personRow(person,action(tr("Accept"),{action:"befriend",user:person.user},'class="primary"')+action(tr("Decline"),{action:"unfriend",user:person.user}))).join("")}</div>` : "";
    const waiting = social.outgoing.length ? html`<h3>${tr("Waiting for an answer")}</h3><div class="stack">${social.outgoing.map(person=>personRow(person,action(tr("Cancel request"),{action:"unfriend",user:person.user}))).join("")}</div>` : "";
    const friendList = social.friends.length
      ? html`<div class="stack">${social.friends.map(person=>personRow(person,actions(person)+action(tr("Remove"),{action:"unfriend",user:person.user},`data-confirm="${esc(tr`Remove ${person.display} from your friends?`)}"`))).join("")}</div>`
      : html`<p class="settings-hint">${tr("No friends yet. Send a request with their username.")}</p>`;
    const friendsCard = html`<article class="card"><div class="card-head"><div><h2>${tr("Friends")}</h2><p>${tr("Friends see each other's progress and can share decks, goals and nudges.")}</p></div></div><form id="friend-form" class="social-form"><label class="field"><span>${tr("Username")}</span><input name="user" required maxlength="32" autocomplete="off" spellcheck="false"></label><button class="primary" type="submit">${tr("Send friend request")}</button></form>${requests}${waiting}<h3>${tr("Your friends")}</h3>${friendList}</article>`;
    const invite = (item: Group) => item.owner && item.invite
      ? html`<div class="social-invite"><label class="field"><span>${tr("Invite link")}</span><input readonly value="${esc(inviteLink(item.invite))}" data-invite-link></label><div class="setting-actions"><button type="button" data-copy-invite>${tr("Copy link")}</button>${action(tr("New link"),{action:"new_invite",group:item.id},`data-confirm="${esc(tr("The old link will stop working. Make a new one?"))}"`)}</div><p class="settings-hint">${tr("Anyone with this link can join. Share it only with people you want in the group.")}</p></div>`
      : "";
    const member = (item: Group, person: Person) => personRow(person,actions(person)+(item.owner && person.user !== me ? action(tr("Remove"),{action:"remove",group:item.id,member:person.user},`data-confirm="${esc(tr`Remove ${person.display} from ${item.name}?`)}"`) : ""));
    const group = (item: Group) => html`<details class="card social-group" data-group="${item.id}" open><summary><strong>${esc(item.name)}</strong><small>${esc(members(item.members.length))}</small></summary>${invite(item)}<div class="stack">${item.members.map(person=>member(item,person)).join("")}</div><div class="setting-actions">${item.owner ? "" : reports.button("group", item.id)}${action(tr("Leave group"),{action:"leave",group:item.id},`data-confirm="${esc(tr`Leave ${item.name}?`)}"`)}</div></details>`;
    const groupsCard = html`<article class="card"><div class="card-head"><div><h2>${tr("Groups")}</h2><p>${tr("Everyone in a group sees each other on the group's leaderboard.")}</p></div></div><form id="group-form" class="social-form"><label class="field"><span>${tr("Group name")}</span><input name="name" required maxlength="40" autocomplete="off"></label><button class="primary" type="submit">${tr("Create group")}</button></form></article>${social.groups.map(group).join("")}`;
    const mutedCard = social.muted.length ? html`<article class="card" id="muted-people"><div class="card-head"><div><h2>${tr("Muted")}</h2><p>${tr("No challenge invitations, nudges, conquered cards, deck news, shares or cheers from these people. They are not told.")}</p></div></div><div class="stack">${social.muted.map(person=>personRow(person,mute(person))).join("")}</div></article>` : "";
    const blockedCard = social.blocked?.length ? html`<article class="card" id="blocked-people"><div class="card-head"><div><h2>${tr("Blocked")}</h2><p>${tr("You and these people don't see or reach each other. They are not told.")}</p></div></div><div class="stack">${social.blocked.map(person=>personRow(person,action(tr("Unblock"),{action:"unblock",user:person.user})+reports.button("profile",person.user))).join("")}</div></article>` : "";
    $("personal-content").innerHTML = html`<div class="personal-settings">${visibility}${friendsCard}${groupsCard}${mutedCard}${blockForm(social, me)}${blockedCard}</div><p id="social-status" class="status" role="status"></p>`;
  }
  function renderJoin() {
    const invite = state.invite;
    $("personal-content").innerHTML = invite
      ? html`<article class="card"><div class="card-head"><div><div class="eyebrow">${tr("Group invitation")}</div><h2>${esc(invite.name)}</h2><p>${esc(members(invite.members))}</p></div></div><p class="section-intro">${tr("Members see each other's progress on the group's leaderboard and can share decks, goals and nudges.")}</p><div class="setting-actions"><button class="primary" type="button" id="join-group">${tr("Join group")}</button>${link("/friends",tr("Not now"))}</div><p id="social-status" class="status" role="status"></p></article>`
      : html`<article class="card"><h2>${tr("This invite link is not valid any more.")}</h2><p class="section-intro">${tr("Ask whoever sent it for a new link.")}</p><div class="setting-actions">${link("/friends",tr("Friends and groups"),true)}</div></article>`;
  }
  function socialError(status: number | undefined, body: Record<string, unknown>) {
    if (status === 404) return body.action === "join" ? tr("This invite link is not valid any more.") : tr("There is nobody with that username.");
    if (status === 409 && body.action === "block") return tr("You’ve reached the block limit. Unblock someone first.");
    if (status === 409 && body.action === "mute") return tr("You muted as many people as you can. Unmute someone first.");
    if (status === 409 && body.action === "befriend" && state.social?.blocked?.some(person => person.user === body.user)) return tr("You blocked this player. Unblock them first.");
    if (status === 409) return body.action === "befriend" ? tr("Wait for some friend requests to be answered first.") : tr("That group, or your list of groups, is full.");
    if (status === 400) return tr("Group names are 1 to 40 characters.");
    return tr("That could not be saved. Please try again.");
  }
  // All social actions share one question in the status line.
  function clearSocialConfirmation() {
    document.querySelectorAll<HTMLButtonElement>("[data-social][data-armed]").forEach(button => {
      const status = document.getElementById("social-status");
      if (status && status.textContent === button.dataset.confirm) status.textContent = "";
      button.textContent = button.dataset.label ?? button.textContent;
      delete button.dataset.label;
      delete button.dataset.armed;
    });
  }
  if (page === "friends") {
    document.addEventListener("focusin", event => {
      if ((event.target as Element).closest(".social-form")) clearSocialConfirmation();
    });
    document.addEventListener("keydown", event => {
      if (event.key === "Escape") clearSocialConfirmation();
    });
  }
  async function social(body: Record<string, unknown>, controls: (HTMLInputElement | HTMLButtonElement)[]) {
    const session = state.session;
    if (!session) return false;
    clearSocialConfirmation();
    const status = document.getElementById("social-status");
    controls.forEach(control => control.disabled = true);
    if (status) { status.className = "status"; status.textContent = tr("Saving…"); }
    try {
      const saved = await owner<Social>("/api/social",body,session);
      if (state.session !== session) return false;
      state.social = saved;
      if (page === "friends") { renderFriends(); $("social-status").textContent = tr("Saved."); }
      return true;
    } catch (cause) {
      if (state.session === session) {
        controls.forEach(control => control.disabled = false);
        const notice = document.getElementById("social-status");
        if (notice) { notice.className = "status error"; notice.textContent = refused(cause) && cause.terms ? cause.message : socialError((cause as {status?: number}).status, body); }
      }
      return false;
    }
  }
  function check(name: string,title: string,checked: boolean,description="",extra="") {
    return html`<label class="check"><input type="checkbox" ${name?`name="${esc(name)}"`:""} ${extra} ${checked?"checked":""}><span><strong>${esc(title)}</strong>${description?html`<small>${esc(description)}</small>`:""}</span></label>`;
  }
  /** Weekdays from 1 for Monday to 7 for Sunday. With two chosen, the others wait for one to be cleared. */
  function restDayChecks(chosen: number[]) {
    return [1,2,3,4,5,6,7].map(day => {
      const name = new Intl.DateTimeFormat(AnkiQuestI18n.language,{weekday:"long",timeZone:"UTC"}).format(new Date(Date.UTC(2024,0,day)));
      return check("",name,chosen.includes(day),"",`data-rest-day="${day}" ${chosen.length>=2&&!chosen.includes(day)?"disabled":""}`);
    }).join("");
  }
  /**
   * The senders to offer and those to show as unsubscribed. Saving replaces older
   * mutes with unsubscribes, so mutes start checked; people who are gone stay
   * listed while they are still unsubscribed or muted, so they can be cleared.
   */
  function alertSenders(data: Subscriptions): {senders: Person[]; unsubscribed: Set<string>} {
    const unsubscribed = new Set([...data.unsubscribed_senders, ...(data.muted_senders ?? [])]);
    const relevant = new Set([...data.sharing_senders, ...unsubscribed]);
    const people = new Map(data.senders.filter(person => relevant.has(person.user)).map(person => [person.user, person]));
    for (const sender of unsubscribed) if (!people.has(sender)) people.set(sender, {user: sender, display: sender});
    const senders = [...people.values()].sort((a, b) => a.display.localeCompare(b.display) || a.user.localeCompare(b.user));
    return {senders, unsubscribed};
  }
  function settingError(name: SettingName) { return html`<p class="status error" role="alert">${esc(state.errors[name] || tr("This setting could not load. Refresh to try again."))}</p>`; }
  /** How a locked companion is earned and how far the player is, worded as on the desktop. */
  function lockedText(progress: UnlockProgress): [string, string] {
    if (progress.kind === "level") return [tr`Reach level ${progress.goal}`, tr`Level ${progress.value} of ${progress.goal}`];
    if (progress.kind === "streak") return [tr`Keep a ${progress.goal}-day streak`, tr`${progress.value} of ${progress.goal} days`];
    return [tr`Study for ${progress.goal} hours in total`, tr`${progress.value} of ${progress.goal} hours`];
  }
  /** A companion earned at a milestone: a choice once unlocked, a silhouette with its condition
   * while locked, and hidden while secret. Servers before milestones list no progress: there
   * Ankilope is free, as it was, and Bluma shows only once unlocked. */
  function companionChoice(id: string, name: string, face: string, chosen: string): string {
    const progress = state.unlocks?.progress?.[id];
    const unlocked = chosen === id || !!state.unlocks?.unlocks.includes(id);
    const image = html`<img src="${face}" alt="">`;
    if (!unlocked && progress) {
      const [condition, reached] = lockedText(progress);
      return html`<label class="companion-option companion-locked"><input type="radio" name="companion" value="${id}" disabled>${image}<strong>${esc(name)}</strong><span class="companion-condition">${esc(condition)}</span><span class="companion-progress">${esc(reached)}</span></label>`;
    }
    if (!unlocked && id !== "ankilope") return "";
    return html`<label class="companion-option"><input type="radio" name="companion" value="${id}" ${chosen===id?"checked":""}>${image}<strong>${esc(name)}</strong></label>`;
  }
  function renderSettings(card: SettingName | null = null) {
    const {companion,reminders:prefs,freezes,nudges,subscriptions,decks,sharing,goal} = state.settings;
    const companionCard = html`<article class="card"><div class="card-head"><div><h2>${tr("Your study companion")}</h2><p>${tr("Choose who cheers you on. This choice follows your account across devices.")}</p></div></div>${companion?html`<form id="companion-form"><div class="companion-options" role="radiogroup" aria-label="${tr("Your study companion")}"><label class="companion-option"><input type="radio" name="companion" value="aki" ${companion.companion==="aki"?"checked":""}><img src="/aki/face-192.png" alt=""><strong>Aki</strong></label>${companionChoice("ankilope","Ankilope","/ankilope/face-192.png",companion.companion)}${companionChoice("bluma",AnkiQuestAki.blumaName,"/bluma/face-192.png",companion.companion)}${companionChoice("anki_tan","Anki-tan","/anki-tan/face-192.png",companion.companion)}<label class="companion-option companion-none"><input type="radio" name="companion" value="none" ${companion.companion==="none"?"checked":""}><span aria-hidden="true">○</span><strong>${tr("No companion")}</strong></label></div><p class="settings-hint">${tr("Your companion only changes the artwork and encouragement you see.")}</p><div class="setting-actions"><button class="primary" type="submit">${tr("Save companion")}</button></div><p class="status" role="status"></p></form>`:settingError("companion")}</article>`;
    const reminderCard = html`<article class="card"><div class="card-head"><div><h2>${tr("Reminders")}</h2><p>${tr("Choose when AnkiQuest checks in.")}</p></div></div>${prefs ? html`<form id="reminders-form"><div class="stack">${reminders.map(([key,label])=>check(key,label,prefs[key])).join("")}</div><div class="time-grid"><label class="field"><span>${tr("Daily reminder")}</span><select name="reminder_hour">${hourOptions(prefs.reminder_hour)}</select></label><label class="field"><span>${tr("Quiet from")}</span><select name="quiet_start">${hourOptions(prefs.quiet_start)}</select></label><label class="field"><span>${tr("Quiet until")}</span><select name="quiet_end">${hourOptions(prefs.quiet_end)}</select></label><label class="field"><span>${tr("Daily limit")}</span><select name="daily_limit">${[1,2,3,4,5].map(n=>html`<option value="${n}" ${n===prefs.daily_limit?"selected":""}>${n}</option>`).join("")}</select></label></div><p class="settings-hint">${tr("Reminder times use your AnkiQuest timezone. Equal quiet-hour times disable quiet hours.")}</p><div class="setting-actions"><button class="primary" type="submit">${tr("Save reminders")}</button></div><p class="status" role="status"></p></form>` : settingError("reminders")}</article>`;
    const nudgeCard = html`<article class="card"><div class="card-head"><div><h2>${tr("Encouragement")}</h2><p>${tr("Friendly nudges and progress celebrations.")}</p></div></div>${nudges ? html`${check("",tr("Allow friends to nudge me"),nudges.receiving,"",'data-nudge-field="receiving"')}${check("",tr("Automatic progress nudges"),nudges.automatic_receiving,"",'data-nudge-field="automatic"')}<fieldset><legend>${tr("Friends who can nudge me")}</legend>${nudges.friends.length ? nudges.friends.map(friend=>check("",friend.display,!friend.muted_by_me,"",`data-nudge-sender="${esc(friend.user)}"`)).join("") : html`<p class="settings-hint">${tr("No friends to choose yet.")}</p>`}</fieldset><p id="nudge-status" class="status" role="status"></p>` : settingError("nudges")}</article>`;
    const freezeCard = html`<article class="card" id="streak-protection"><div class="card-head"><div><h2>${tr("Streak protection")}</h2><p>${freezes?tr`${freezes.freezes} of ${freezes.capacity} freezes ready`:tr("Keep a little backup for busy days.")}</p></div></div>${freezes?html`${check("",tr("Use saved freezes automatically"),freezes.enabled,"",'id="freeze-toggle"')}<p class="settings-hint">${tr("Turning this off removes freezes from your whole history, so the days they kept count as missed. Turning it back on restores them.")}</p>${freezes.rest_days === undefined ? "" : html`<fieldset id="rest-days"><legend>${tr("Rest days")}</legend><p class="settings-hint">${tr("Pick up to two days a week. Missing one keeps your streak and uses no freeze. This covers your whole history.")}</p>${restDayChecks(freezes.rest_days)}</fieldset>`}<p id="freeze-status" class="status" role="status"></p>`:settingError("freezes")}</article>`;
    const {senders, unsubscribed} = subscriptions ? alertSenders(subscriptions) : {senders: [], unsubscribed: new Set<string>()};
    const subscriptionCard = html`<article class="card" id="deck-alerts"><div class="card-head"><div><h2>${tr("Deck completion alerts I receive")}</h2><p>${tr("Choose the people whose completed decks reach you.")}</p></div></div>${subscriptions?html`<form id="subscriptions-form">${check("enabled",tr("Receive deck completion alerts"),subscriptions.enabled)}<fieldset><legend>${tr("Unsubscribe from specific people")}</legend>${senders.map(person=>check("",person.display,unsubscribed.has(person.user),"",`data-unsubscribe="${esc(person.user)}"`)).join("") || html`<p class="settings-hint">${tr("No one is sharing decks with you yet.")}</p>`}</fieldset><div class="setting-actions"><button class="primary" type="submit">${tr("Save alert preferences")}</button></div><p class="status" role="status"></p></form>`:settingError("subscriptions")}</article>`;
    const deckCard = html`<article class="card" id="deck-sharing"><div class="card-head"><div><h2>${tr("What I share")}</h2><p>${tr("Choose which finished decks friends can hear about.")}</p></div></div>${decks?html`<form id="decks-form"><details><summary>${tr("Manage deck sharing")}</summary>${decks.decks.length?decks.decks.map((deck,index)=>html`<fieldset data-deck-index="${index}"><legend>${esc(deck.name)}</legend>${check("",tr("Share completion"),deck.enabled,"",'data-deck-enabled')}<div class="stack">${decks.recipients.map(person=>check("",person.display,deck.recipients.includes(person.user),"",`data-deck-recipient="${esc(person.user)}"`)).join("") || html`<p class="settings-hint">${tr("No friends are available yet.")}</p>`}</div></fieldset>`).join(""):html`<p class="settings-hint">${tr("Upload reviews from Anki to see your decks here.")}</p>`}</details>${check("",tr("Celebrate milestones"),decks.celebrations!==false,"",'id="celebrations-toggle"')}<div class="setting-actions"><button class="primary" type="submit">${tr("Save deck sharing")}</button></div><p class="status" role="status"></p></form>`:settingError("decks")}</article>`;
    const markup = html`<section class="personal-lead"><div class="eyebrow">${tr("Your account")}</div><h2>${esc(state.session!.user)}</h2><p>${tr("All changes here apply to your AnkiQuest account across devices.")}</p></section><div class="personal-settings">${companionCard}${reminderCard}${nudgeCard}${freezeCard}${goalCard(goal)}${sharingCard(sharing)}${subscriptionCard}${deckCard}<article class="card"><h2>${tr("Privacy and account")}</h2>${displayForm()}<p class="section-intro">${tr("Your member token controls personal changes. The shared website password only lets members view the community.")}</p><div class="setting-actions"><a class="button-link" href="${esc(site.href("/week","#"+encodeURIComponent(state.session!.user)))}">${tr("Edit profile picture")}</a>${reports.settingsButton()}<button type="button" id="personal-disconnect">${tr("Disconnect account")}</button></div><p class="status" role="status"></p></article>${signInCard()}${twoFactorCard()}${devicesCard()}${privacyCard()}</div>`;
    const selector = card && {companion:"#companion-form",reminders:"#reminders-form",nudges:"#nudge-status",freezes:"#freeze-toggle",subscriptions:"#subscriptions-form",decks:"#decks-form",sharing:"#sharing-form",goal:"#goal-form"}[card];
    const current = selector && $("personal-content").querySelector(selector)?.closest(".card");
    if (!current) {$("personal-content").innerHTML = markup;return;}
    const fresh = document.createElement("div");fresh.innerHTML = markup;
    const replacement = fresh.querySelector(selector)!.closest(".card")!;
    if (card === "decks") replacement.querySelector("details")!.open = current.querySelector("details")?.open || false;
    current.replaceWith(replacement);
  }
  /** Scrolls to the card the URL names, such as /settings#deck-sharing from the leaderboard: the
      cards render after their settings load, too late for the browser's own jump to the fragment. */
  function showLinkedCard() {
    const card = location.hash.length > 1 ? document.getElementById(location.hash.slice(1)) : null;
    if (!card?.classList.contains("card") || !$("personal-content").contains(card)) return;
    card.querySelector("details")?.setAttribute("open", "");
    card.scrollIntoView({block: "start"});
  }
  function sharingCard(sharing: Sharing | null | undefined) {
    const choice = (kind: string, label: string) => {
      const current = sharing!.policies?.[kind] ?? momentDefaults[kind];
      return html`<fieldset class="sharing-moment"><legend>${esc(label)}</legend><div class="sharing-choices">${policies.map(([value, text]) => html`<label class="sharing-choice"><input type="radio" name="policy-${esc(kind)}" value="${value}" ${value === current ? "checked" : ""}><span>${esc(text)}</span></label>`).join("")}</div></fieldset>`;
    };
    const cap = Math.min(10, Math.max(1, Number(sharing?.daily_cap) || 3));
    const decks = html`<p class="settings-hint">${tr("Deck completions have their own recipients for each deck.")} <a href="${esc(site.href("/settings", "#deck-sharing"))}">${tr("Choose deck sharing")}</a></p>`;
    return html`<article class="card" id="sharing"><div class="card-head"><div><h2>${tr("Sharing")}</h2><p>${tr("Choose what friends hear about. You always see your own celebrations.")}</p></div></div>${sharing ? html`<form id="sharing-form"><p class="settings-hint">${tr("With Ask me, the win waits under Your wins on Today, ready to share.")}</p><div class="sharing-moments">${moments.map(([kind, label]) => choice(kind, label)).join("")}</div><label class="field sharing-cap"><span>${tr("Automatic shares per friend each day")}</span><select name="daily_cap">${Array.from({length:10}, (_, index) => index + 1).map(n => html`<option value="${n}" ${n === cap ? "selected" : ""}>${n}</option>`).join("")}</select></label><p class="settings-hint">${tr("Wins over this limit stay in your list, and you can still share them yourself.")}</p>${decks}<div class="setting-actions"><button class="primary" type="submit">${tr("Save sharing")}</button></div><p class="status" role="status"></p></form>` : settingError("sharing")}</article>`;
  }
  function goalValue(mode: Measured, goal: Goal | null | undefined) {
    const limits = goalLimits[mode], value = Number(goal?.value);
    return goal?.mode === mode && Number.isInteger(value) && value >= limits.min && value <= limits.max ? value : limits.fallback;
  }
  function goalLabel(mode: GoalMode) {
    return mode === "minutes" ? tr("Minutes each day") : mode === "backlog" ? tr("Days to clear the backlog") : tr("Cards each day");
  }
  function goalHint(mode: GoalMode) {
    if (mode === "off") return tr("No daily goal. Your streak and quests still count.");
    if (mode === "backlog") return tr("The Anki app works out each day's share from your backlog and shows how long each choice takes. This page can't see your collection, so open the goal in the app to compare.");
    return tr("AnkiQuest checks this goal as your reviews upload.");
  }
  function goalDate(day: number) {
    return new Intl.DateTimeFormat(AnkiQuestI18n.language,{dateStyle:"medium",timeZone:"UTC"}).format(new Date(day * 86400000));
  }
  function goalPresets(mode: GoalMode, value: number) {
    return html`<div class="goal-presets" id="goal-presets" role="group" aria-label="${tr("Days to clear the backlog")}" ${mode === "backlog" ? "" : "hidden"}>${backlogPresets.map(days => html`<button type="button" data-goal-days="${days}" aria-pressed="${mode === "backlog" && value === days}">${tr`${number(days)} days`}</button>`).join("")}</div>`;
  }
  function goalPlan(goal: Goal) {
    if (goal.mode === "off" || !goal.chosen || !Number.isFinite(Number(goal.since)) || goal.since == null) return "";
    return html`<div class="goal-plan"><p class="settings-hint" id="goal-since">${tr`Plan started ${goalDate(Number(goal.since))}`}</p><button type="button" id="goal-restart">${tr("Start over")}</button></div>`;
  }
  function goalCard(goal: Goal | null | undefined) {
    const mode: GoalMode = goal && goal.mode in goalLimits ? goal.mode : goal?.mode === "off" ? "off" : "backlog";
    const measured: Measured = mode === "off" ? "backlog" : mode, limits = goalLimits[measured], value = goalValue(measured, goal);
    return html`<article class="card" id="daily-goal"><div class="card-head"><div><h2>${tr("Daily goal")}</h2><p>${tr("One target for each Anki day, the same on every device.")}</p></div></div>${goal ? html`<form id="goal-form" novalidate><div class="goal-grid"><label class="field"><span>${tr("Goal")}</span><select name="mode" id="goal-mode">${goalModes.map(([option, label]) => html`<option value="${option}" ${option === mode ? "selected" : ""}>${esc(label)}</option>`).join("")}</select></label><label class="field" id="goal-value-field" ${mode === "off" ? "hidden" : ""}><span id="goal-value-label">${esc(goalLabel(measured))}</span><input name="value" id="goal-value" type="number" inputmode="numeric" step="1" min="${limits.min}" max="${limits.max}" value="${value}"></label></div>${goalPresets(mode, value)}<p class="settings-hint" id="goal-hint">${esc(goalHint(mode))}</p>${goalPlan(goal)}<div class="setting-actions"><button class="primary" type="submit">${tr("Save goal")}</button></div><p class="status" role="status"></p></form>` : settingError("goal")}</article>`;
  }
  function markGoalPreset() {
    const value = $<HTMLInputElement>("goal-value").value.trim();
    document.querySelectorAll<HTMLElement>("[data-goal-days]").forEach(button => button.setAttribute("aria-pressed", String(button.dataset.goalDays === value)));
  }
  function goalBody(form: HTMLFormElement): Goal | string {
    const mode = (form.elements.namedItem("mode") as HTMLSelectElement).value as GoalMode;
    if (mode === "off") return {mode};
    const limits = goalLimits[mode], raw = (form.elements.namedItem("value") as HTMLInputElement).value.trim(), value = Number(raw);
    if (!/^\d+$/.test(raw) || value < limits.min || value > limits.max) return tr`Choose a whole number from ${number(limits.min)} to ${number(limits.max)}.`;
    return {mode, value};
  }
  /** Whether this browser may change how a passwordless account signs in, or delete it. */
  function confirmed() {
    return state.account?.password !== false || (state.account.confirmed_until ?? 0) > Date.now();
  }
  /** Asks a passwordless account to sign in again with a provider it linked. */
  function reauthBlock() {
    const linked = (state.signIn?.providers ?? []).filter(item => item.linked);
    // Without a linked sign-in to confirm with, only the operator can give it a first password.
    if (!linked.length) return html`<div class="reauth"><p class="settings-hint">${tr("Ask the person who runs your server to set a first password for you; you can change it here afterwards.")}</p></div>`;
    const links = linked.map(item => html`<a class="button-link" data-reauth="${esc(item.provider)}" href="/auth/oauth/${esc(item.provider)}?reauth=1">${esc(tr`Sign in again with ${item.name}`)}</a>`).join("");
    return html`<div class="reauth"><p class="settings-hint">${tr("To set a password, link another sign-in or delete your account, first sign in again with a sign-in you linked. It counts for ten minutes in this browser.")}</p>${links ? html`<div class="setting-actions">${links}</div>` : ""}</div>`;
  }
  function signInCard() {
    const methods = state.signIn;
    // A player who signs in only with a token sets a first password with that token.
    const tokenOnly = methods?.sign_in === "token_only";
    if (!methods || (!methods.providers.length && !methods.account && !tokenOnly)) return "";
    const last = methods.account && !methods.password && methods.providers.filter(item => item.linked).length === 1;
    const rows = methods.providers.map(item => html`<div class="sign-in-row"><strong>${esc(item.name)}</strong>${item.linked
      ? html`<button type="button" data-unlink="${esc(item.provider)}" ${last ? "disabled" : ""}>${tr("Unlink")}</button>`
      : confirmed() ? html`<a class="button-link" href="/auth/oauth/${esc(item.provider)}?link=1">${tr("Link")}</a>`
      : html`<button type="button" disabled>${tr("Link")}</button>`}</div>`).join("");
    const token = methods.account && methods.providers.length ? html`<div class="setting-actions"><button type="button" id="new-device-token">${tr("New device token")}</button></div><p class="settings-hint">${tr("For Anki and AnkiDroid: sign in there with your username and this token.")}</p><code id="device-token" class="device-token" hidden></code>` : "";
    return html`<article class="card"><h2>${tr("Sign-in methods")}</h2>${rows}${last ? html`<p class="settings-hint">${tr("Link another sign-in before unlinking this one.")}</p>` : ""}${token}<p id="sign-in-status" class="status" role="status"></p>${tokenOnly ? passwordForm(false) : methods.account ? confirmed() ? passwordForm(methods.password) : reauthBlock() : ""}</article>`;
  }
  function displayForm() {
    if (!state.account) return "";
    return html`<form id="display-form" class="password-form">
      <label>${tr("Display name (optional)")}<input name="display" value="${esc(state.account.display)}" placeholder="${esc(state.session!.user)}" autocomplete="nickname"></label>
      <button type="submit">${tr("Save")}</button><p class="status" role="status"></p>
    </form>`;
  }

  async function changeDisplay(form: HTMLFormElement) {
    const {session, epoch} = state;
    if (!session || !state.account) return;
    const input = form.querySelector("input")!, button = form.querySelector("button")!;
    if (button.disabled) return;
    const status = form.querySelector<HTMLElement>(".status")!;
    button.disabled = input.disabled = true;
    status.className = "status";
    status.textContent = tr("Saving…");
    try {
      const saved = await owner<{display: string}>("/api/display-name", {display: input.value}, session);
      if (!saved || state.session !== session || state.epoch !== epoch || !state.account) return;
      state.account.display = input.value = saved.display;
      status.textContent = tr("Saved.");
    } catch (cause) {
      if (state.session !== session || state.epoch !== epoch) return;
      status.className = "status error";
      status.textContent = (cause as Error).message;
    } finally {
      button.disabled = input.disabled = false;
    }
  }

  function passwordForm(has: boolean) {
    const current = has ? html`<label class="field"><span>${tr("Current password")}</span><input name="current" type="password" required autocomplete="current-password" maxlength="256"></label>` : "";
    return html`<form id="password-form" class="password-form"><h3>${has ? tr("Change password") : tr("Set a password")}</h3>${has ? "" : html`<p class="settings-hint">${tr("With a password you can also sign in with your username.")}</p>`}${current}<label class="field"><span>${tr("New password (at least 10 characters)")}</span><input name="password" type="password" required minlength="10" maxlength="256" autocomplete="new-password"></label>${check("sign_out_others",tr("Sign out my other devices"),false)}<div class="setting-actions"><button class="primary" type="submit">${has ? tr("Change password") : tr("Set a password")}</button></div><p class="status" role="status"></p></form>`;
  }
  async function changePassword(form: HTMLFormElement) {
    const session = state.session, status = form.querySelector<HTMLElement>(".status")!, controls = [...form.querySelectorAll<HTMLInputElement | HTMLButtonElement>("input,button")];
    if (!session) return;
    const field = (name: string) => form.elements.namedItem(name) as HTMLInputElement | null;
    const others = field("sign_out_others")!.checked;
    const body = {action:"password", password:field("password")!.value, sign_out_others:others, ...(field("current") ? {current:field("current")!.value} : {})};
    controls.forEach(control => control.disabled = true); status.className = "status"; status.textContent = tr("Saving…");
    try {
      const response = await send(`/api/sign-in/${encodeURIComponent(session.user)}`, {session, json:body});
      if (state.session !== session) return;
      if (!response.ok && response.status === 403 && !field("current")) { state.account = state.account && {...state.account, confirmed_until: null}; renderSettings(); return; }
      if (!response.ok) throw Error(response.status === 403 ? tr("That password is not right.") : response.status === 429 ? tr("Too many attempts. Try again in one minute.") : response.status === 400 && body.password.length < 10 ? tr("Passwords need at least 10 characters.") : (await failure(response)).message);
      // Bodies and later calls can finish after the account changed; check again before showing them.
      const signIn = await response.json() as SignIn;
      const devices = others ? (await owner<{devices: Device[]}>("/api/devices",undefined,session).catch(() => null))?.devices : undefined;
      if (state.session !== session) return;
      state.signIn = signIn;
      state.devices = devices ?? state.devices;
      renderSettings();
      $("password-form").querySelector(".status")!.textContent = others ? tr("Password changed. Your other devices were signed out.") : tr("Password changed.");
    } catch (cause) {
      if (state.session !== session) return;
      controls.forEach(control => control.disabled = false);
      status.className = "status error"; status.textContent = (cause as Error).message;
    }
  }
  /** Two-factor authentication: set up with a QR code and a confirming code, then new recovery codes or off. */
  function twoFactorCard() {
    const factor = state.twoFactor;
    if (!factor || !state.signIn?.account) return "";
    const head = html`<h2>${tr("Two-factor authentication")}</h2><p class="section-intro">${tr("Ask for a code from an authenticator app when you sign in with your password. Signing in with Google, GitHub or GitLab relies on their own protection.")}</p>`;
    const password = html`<label class="field"><span>${tr("Password")}</span><input name="password" type="password" required autocomplete="current-password" maxlength="256"></label>`;
    let body: string;
    if (!factor.available) {
      body = html`<p class="settings-hint">${tr("Set a password first to turn on two-factor authentication.")}</p>`;
    } else if (factor.recovery_codes) {
      // Shown once, straight after they were made.
      const codes = factor.recovery_codes.map(code => html`<li><code>${esc(code)}</code></li>`).join("");
      body = html`<p class="settings-hint">${tr("Save these recovery codes somewhere safe. Each works once, if you lose your authenticator app. They are shown only now.")}</p><ol class="recovery-codes">${codes}</ol><div class="setting-actions"><button type="button" class="primary" id="two-factor-saved">${tr("I saved them")}</button></div>`;
    } else if (factor.state === "on") {
      body = html`<p>${esc(tr`Two-factor authentication is on. ${factor.recovery_codes_left} recovery codes left.`)}</p><form id="two-factor-form">${password}<label class="field"><span>${tr("Authenticator code or recovery code")}</span><input name="code" required autocomplete="one-time-code" autocapitalize="none" spellcheck="false" maxlength="64"></label><div class="setting-actions"><button type="submit" value="recovery_codes">${tr("New recovery codes")}</button><button type="submit" class="danger" value="disable">${tr("Turn off two-factor authentication")}</button></div><p class="status" role="status"></p></form>`;
    } else if (factor.state === "pending" && factor.secret && factor.otpauth_uri) {
      body = html`<p class="settings-hint">${tr("Scan this QR code with your authenticator app, or enter the key by hand.")}</p><img id="two-factor-qr" class="two-factor-qr" width="200" height="200" alt="${tr("QR code for your authenticator app")}"><code class="device-token">${esc(factor.secret)}</code><div class="setting-actions"><a class="button-link" href="${esc(factor.otpauth_uri)}">${tr("Open in authenticator app")}</a></div><form id="two-factor-form">${password}<label class="field"><span>${tr("Code from your authenticator app")}</span><input name="code" required autocomplete="one-time-code" inputmode="numeric" maxlength="64"></label><div class="setting-actions"><button type="submit" class="primary" value="enable">${tr("Turn on")}</button></div><p class="status" role="status"></p></form>`;
    } else {
      body = html`<div class="setting-actions"><button type="button" id="two-factor-begin">${tr("Set up two-factor authentication")}</button></div>`;
    }
    return html`<article class="card" id="two-factor">${head}${body}<p id="two-factor-status" class="status" role="status"></p></article>`;
  }
  /** Draws the QR code; fetched rather than linked, so a session with a device token can load it too. */
  async function showQr(session: OwnerSession) {
    const image = document.getElementById("two-factor-qr") as HTMLImageElement | null;
    if (!image) return;
    const response = await send(`/api/two-factor/${encodeURIComponent(session.user)}/qr.svg`, {session}).catch(() => null);
    const svg = response?.ok ? await response.blob() : null;
    if (!svg || state.session !== session) return;
    image.src = URL.createObjectURL(svg);
  }
  async function twoFactorChange(button: HTMLButtonElement, body: {action: string; password?: string; code?: string}, status: HTMLElement) {
    const session = state.session;
    if (!session) return;
    const form = button.closest("form"), controls = form ? [...form.querySelectorAll<HTMLInputElement | HTMLButtonElement>("input,button")] : [button];
    controls.forEach(control => control.disabled = true); status.className = "status"; status.textContent = tr("Saving…");
    try {
      const response = await send(`/api/two-factor/${encodeURIComponent(session.user)}`, {session, json:body});
      if (state.session !== session) return;
      if (!response.ok) {
        const refusal = await failure(response);
        throw Error(refusal.detail === "That code is not right." ? tr("That code is not right.") : response.status === 403 ? tr("That password is not right.") : response.status === 429 ? (refusal.detail.includes("15") ? tr("Too many wrong codes. Try again in 15 minutes.") : tr("Too many attempts. Try again in one minute.")) : refusal.message);
      }
      // The body can arrive after the account changed: a secret or recovery codes belong to `session` only.
      const answer = await response.json() as TwoFactor;
      if (state.session !== session) return;
      state.twoFactor = answer;
      renderSettings();
      $("two-factor-status").textContent = body.action === "disable" ? tr("Two-factor authentication is off.") : body.action === "enable" ? tr("Two-factor authentication is on.") : "";
      if (body.action === "begin") await showQr(session);
    } catch (cause) {
      if (state.session !== session) return;
      controls.forEach(control => control.disabled = false);
      status.className = "status error"; status.textContent = (cause as Error).message;
    }
  }
  function devicesCard() {
    const devices = state.devices;
    if (!devices?.length) return "";
    const rows = devices.map(device => html`<div class="device-row"><span><strong>${esc(device.name || tr("Web browser"))}</strong><small>${esc(tr`Signed in ${when(device.created_at)}`)}</small>${device.last_used_at ? html`<small>${esc(tr`Last used ${when(device.last_used_at)}`)}</small>` : ""}</span>${device.current
      ? html`<span class="settings-hint">${tr("This device")}</span>`
      : html`<button type="button" data-sign-out="${esc(device.id)}">${tr("Sign out")}</button>`}</div>`).join("");
    const others = devices.some(device => !device.current) ? html`<div class="setting-actions"><button type="button" id="sign-out-others">${tr("Sign out all other devices")}</button></div>` : "";
    return html`<article class="card" id="devices"><h2>${tr("Signed-in devices")}</h2><p class="section-intro">${tr("The apps and browsers signed in to your account.")}</p>${rows}${others}<p id="devices-status" class="status" role="status"></p></article>`;
  }
  async function deviceChange(button: HTMLButtonElement, body: {action: string; id?: string}) {
    const session = state.session, status = $("devices-status");
    if (!session) return;
    if (!button.dataset.armed) {
      button.dataset.armed = "1"; button.textContent = tr("Tap again to confirm");
      return;
    }
    button.disabled = true; status.className = "status"; status.textContent = "";
    try {
      const result = await owner<{devices: Device[]}>("/api/devices", body, session);
      if (state.session !== session || !result) return;
      state.devices = result.devices; renderSettings();
      $("devices-status").textContent = body.action === "sign_out" ? tr("Signed out.") : tr("Your other devices were signed out.");
    } catch (cause) {
      if (state.session !== session) return;
      if ((cause as {status?: number}).status === 404) {
        state.devices = (await owner<{devices: Device[]}>("/api/devices",undefined,session).catch(() => null))?.devices ?? state.devices;
        renderSettings(); $("devices-status").textContent = tr("That device is already signed out.");
        return;
      }
      button.disabled = false; status.className = "status error"; status.textContent = (cause as Error).message;
    }
  }
  async function signInChange(button: HTMLButtonElement, body: {action: string; provider?: string}) {
    const session = state.session, status = $("sign-in-status");
    if (!session) return;
    button.disabled = true; status.className = "status"; status.textContent = "";
    try {
      const result = await owner<SignIn & {token?: string}>("/api/sign-in", body, session);
      if (state.session !== session || !result) return;
      if (result.token) {
        const code = $("device-token"); code.textContent = result.token; code.hidden = false;
        status.textContent = tr("Shown once. Copy it now.");
        button.disabled = false;
        return;
      }
      state.signIn = result; renderSettings();
      $("sign-in-status").textContent = tr("Unlinked.");
    } catch (cause) {
      if (state.session !== session) return;
      button.disabled = false; status.className = "status error";
      status.textContent = (cause as {status?: number}).status === 409 ? tr("Link another sign-in before unlinking this one.") : (cause as Error).message;
    }
  }
  function usernameForm() {
    if (!state.account || !state.session) return "";
    const title = html`<h3>${tr("Change username")}</h3>`;
    if (!confirmed()) return html`${title}<p class="settings-hint">${tr("Sign in again with a linked provider above to change your username.")}</p>`;
    const password = state.account.password === false ? "" : html`<label class="field"><span>${tr("Password")}</span><input type="password" name="password" autocomplete="current-password" maxlength="256" required></label>`;
    return html`<form id="username-form" class="password-form">${title}
      <p class="settings-hint">${tr("You can change your username once every 30 days. Your old name stays reserved and old links stop working.")}</p>
      <label class="field"><span>${tr("Username")}</span><input name="user" autocomplete="off" spellcheck="false" value="${esc(state.session.user)}" required minlength="3" maxlength="32"></label>
      ${password}<button type="submit" class="primary">${tr("Change username")}</button><p class="status" role="status"></p></form>`;
  }

  async function changeUsername(form: HTMLFormElement) {
    const session = state.session;
    if (!session) return;
    const user = (form.elements.namedItem("user") as HTMLInputElement).value.trim().toLowerCase();
    const password = form.elements.namedItem("password") as HTMLInputElement | null;
    const button = form.querySelector("button")!, status = form.querySelector<HTMLElement>(".status")!;
    if (user === session.user || button.disabled) return;
    if (!confirm(tr("Change your username? Your old name will stay reserved."))) return;
    button.disabled = true;
    status.className = "status"; status.textContent = tr("Saving…");
    try {
      const response = await send(`/api/username/${encodeURIComponent(session.user)}`, {session, json:{user, ...(password ? {password:password.value} : {})}});
      if (state.session !== session) return;
      if (response.status === 403 && !password) {
        state.account = state.account && {...state.account, confirmed_until:null};
        renderSettings();
        return;
      }
      if (!response.ok) throw await failure(response);
      const saved = await response.json() as {user:string; display:string};
      if (state.session === session && saved.user === user) useAccount({...session, ...saved}, state.native);
    } catch (cause) {
      if (state.session !== session) return;
      status.className = "status error";
      status.textContent = refused(cause) && cause.detail ? tr(cause.detail) : (cause as Error).message;
    } finally {
      if (password) password.value = "";
      button.disabled = false;
    }
  }

  function privacyCard() {
    const intro = html`<h3>${tr("Delete your account")}</h3><p class="settings-hint">${tr("This removes your account, your study data, your settings and everything you shared, straight away. It cannot be undone.")}</p>`;
    const confirm = state.account?.password === false
      ? html`<p class="settings-hint">${tr("You signed in again, so for a few minutes you can delete your account here.")}</p>`
      : html`<label class="field"><span>${tr("Password")}</span><input name="password" type="password" required autocomplete="current-password" maxlength="256"></label>`;
    const remove = !state.account ? ""
      : confirmed() ? html`<form id="delete-account-form" class="danger-zone">${intro}${confirm}<div class="setting-actions"><button type="submit" class="danger">${tr("Delete my account")}</button></div><p class="status" role="status"></p></form>`
      : html`<div id="delete-account-reauth" class="danger-zone">${intro}${reauthBlock()}</div>`;
    return html`<article class="card" id="your-data"><h2>${tr("Your data")}</h2><p class="section-intro">${tr("Download everything AnkiQuest stores about you, as one file.")}</p><div class="setting-actions"><button type="button" id="personal-export">${tr("Download my data")}</button><a class="button-link" href="${esc(site.href("/privacy"))}">${tr("Privacy notice")}</a></div><p id="export-status" class="status" role="status"></p>${usernameForm()}${remove}</article>`;
  }
  async function downloadData(button: HTMLButtonElement) {
    const session = state.session;
    if (!session) return;
    button.disabled = true;
    const status = $("export-status");
    status.className = "status"; status.textContent = tr("Preparing your download…");
    try {
      const response = await send(`/api/export/${encodeURIComponent(session.user)}`, {session});
      if (!response.ok) throw Error(tr("The download could not be prepared. Please try again."));
      const url = URL.createObjectURL(await response.blob()), link = document.createElement("a");
      link.href = url; link.download = `ankiquest-${session.user}.json`; document.body.append(link); link.click(); link.remove();
      setTimeout(() => URL.revokeObjectURL(url), 10000);
      status.textContent = tr("Your download has started.");
    } catch (cause) {
      status.className = "status error"; status.textContent = (cause as Error).message;
    } finally { button.disabled = false; }
  }
  async function deleteAccount(form: HTMLFormElement) {
    const session = state.session, button = form.querySelector<HTMLButtonElement>("button[type=submit]")!, status = form.querySelector<HTMLElement>(".status")!;
    if (!session) return;
    if (!button.dataset.armed) {
      button.dataset.armed = "1"; button.textContent = tr("Tap again to delete everything");
      status.className = "status error"; status.textContent = tr("This cannot be undone.");
      return;
    }
    const field = form.elements.namedItem("password") as HTMLInputElement | null;
    const body = field ? {password: field.value} : {};
    form.querySelectorAll<HTMLInputElement | HTMLButtonElement>("input,button").forEach(control => control.disabled = true);
    status.className = "status"; status.textContent = tr("Deleting…");
    try {
      const response = await send(`/api/accounts/${encodeURIComponent(session.user)}`, {method:"DELETE", session, json:body});
      if (response.status === 204) {
        await site.disconnectMember().catch(() => {});
        showGate(tr("Your account and its data were deleted."));
        return;
      }
      if (response.status === 403 && !field) { state.account = state.account && {...state.account, confirmed_until: null}; renderSettings(); return; }
      throw Error(response.status === 403 ? tr("That password is not right.") : response.status === 429 ? tr("Too many attempts. Try again in one minute.") : tr("Your account could not be deleted. Please try again."));
    } catch (cause) {
      if (state.session !== session) return;
      form.querySelectorAll<HTMLInputElement | HTMLButtonElement>("input,button").forEach(control => control.disabled = false);
      delete button.dataset.armed; button.textContent = tr("Delete my account");
      status.className = "status error"; status.textContent = (cause as Error).message;
    }
  }
  async function submitForm<K extends SettingName>(form: HTMLFormElement, route: string, body: unknown, key: K, method?: string, headers?: Record<string, string>) {
    const session = state.session, controls = [...form.querySelectorAll<HTMLInputElement | HTMLSelectElement | HTMLButtonElement>("input,select,button")], status = form.querySelector<HTMLElement>(".status")!;
    controls.forEach(control=>control.disabled=true);status.className="status";status.textContent=tr("Saving…");
    try {
      const saved = await owner<Settings[K]>(route,body,session,method,headers);
      if (state.session!==session) return;
      state.settings[key]=saved ?? body as Settings[K];
      if (key === "companion") AnkiQuestAki.setChoice((saved as {companion: string}).companion);
      renderSettings(key);
      const notice = $("personal-content").querySelector(`#${form.id} .status`);
      if(notice) notice.textContent=tr("Saved across your devices.");
    } catch(cause) {
      if (state.session===session){status.className="status error";status.textContent=(cause as Error).message;controls.forEach(control=>control.disabled=false);}
    }
  }
  document.addEventListener("submit", async event => {
    const form = event.target as HTMLFormElement;
    if (form.id === "personal-connect") {
      event.preventDefault();const controls=[...form.querySelectorAll<HTMLInputElement | HTMLButtonElement>("input,button")];controls.forEach(c=>c.disabled=true);
      const user=(form.elements.namedItem("user") as HTMLInputElement).value.trim(), token=(form.elements.namedItem("token") as HTMLInputElement).value.trim();$("connect-status").textContent=tr("Connecting…");
      try { const session=await site.connectMember(user,token,()=>form.isConnected);(form.elements.namedItem("token") as HTMLInputElement).value="";useAccount(session); }
      catch(cause){(form.elements.namedItem("token") as HTMLInputElement).value="";$("connect-status").textContent=(cause as Error).message;controls.forEach(c=>c.disabled=false);}
      return;
    }
    if (form.id === "block-form") {
      event.preventDefault();
      const session = state.session;
      if (!session || page !== "friends" || !state.canBlock || !form.isConnected) return;
      const input = form.elements.namedItem("user") as HTMLInputElement;
      const user = input.value.trim().toLowerCase();
      if (!user || input.disabled) return;
      if (user === session.user.toLowerCase()) {
        $("social-status").textContent = tr("You can’t block yourself.");
        return;
      }
      if (state.social?.blocked?.some(person => person.user === user)) {
        $("social-status").textContent = tr("You blocked this player. Unblock them first.");
        return;
      }
      if (!confirm(tr`Block ${user}? This stops direct contact in both directions. It ends any friendship. Unblocking won’t restore it. The player won’t be notified.`)) return;
      if (state.session === session && form.isConnected) {
        await social({action:"block", user}, [input, form.querySelector<HTMLButtonElement>("button")!]);
      }
      return;
    }
    if (state.session && page==="friends" && (form.id === "friend-form" || form.id === "group-form")) {
      event.preventDefault();
      const controls=[...form.querySelectorAll<HTMLInputElement | HTMLButtonElement>("input,button")];
      const body=form.id === "friend-form" ? {action:"befriend",user:(form.elements.namedItem("user") as HTMLInputElement).value.trim().toLowerCase()} : {action:"create_group",name:(form.elements.namedItem("name") as HTMLInputElement).value.trim()};
      social(body,controls);
      return;
    }
    if (!state.session || page!=="settings") return;
    if (form.id === "username-form") { event.preventDefault(); changeUsername(form); return; }
    if (form.id === "delete-account-form") { event.preventDefault(); deleteAccount(form); return; }
    if (form.id === "display-form") { event.preventDefault(); changeDisplay(form); return; }
    if (form.id === "password-form") { event.preventDefault(); changePassword(form); return; }
    if (form.id === "two-factor-form") {
      event.preventDefault();
      const button = ((event as SubmitEvent).submitter ?? form.querySelector("button[type=submit]")) as HTMLButtonElement;
      const field = (name: string) => (form.elements.namedItem(name) as HTMLInputElement).value;
      twoFactorChange(button, {action:button.value, password:field("password"), code:field("code").trim()}, form.querySelector<HTMLElement>(".status")!);
      return;
    }
    if (form.id === "companion-form") {
      event.preventDefault();submitForm(form,"/api/companion",{companion:(form.elements.namedItem("companion") as RadioNodeList).value},"companion",undefined,SHOWS_LOCKS);
    }
    if (form.id === "reminders-form") {
      event.preventDefault();const data=new FormData(form),body: Record<string, boolean | number>={};
      for(const [key] of reminders)body[key]=data.has(key);
      for(const key of ["reminder_hour","quiet_start","quiet_end","daily_limit"])body[key]=Number(data.get(key));
      submitForm(form,"/api/community/reminders",body,"reminders");
    }
    if (form.id === "subscriptions-form") {
      event.preventDefault();submitForm(form,"/api/deck-subscriptions",{enabled:(form.elements.namedItem("enabled") as HTMLInputElement).checked,unsubscribed_senders:[...form.querySelectorAll<HTMLElement>("[data-unsubscribe]:checked")].map(item=>item.dataset.unsubscribe)},"subscriptions");
    }
    if (form.id === "sharing-form") {
      event.preventDefault();const data=new FormData(form);
      const chosen=Object.fromEntries(moments.map(([kind])=>[kind,String(data.get("policy-"+kind) ?? state.settings.sharing?.policies?.[kind] ?? momentDefaults[kind])]));
      submitForm(form,"/api/sharing",{policies:chosen,daily_cap:Number(data.get("daily_cap"))},"sharing","PUT");
    }
    if (form.id === "goal-form") {
      event.preventDefault();const body=goalBody(form);
      if (typeof body === "string") {const status=form.querySelector<HTMLElement>(".status")!;status.className="status error";status.textContent=body;form.querySelector<HTMLInputElement>("#goal-value")?.focus();return;}
      submitForm(form,"/api/goal",body,"goal","PUT");
    }
    if (form.id === "decks-form") {
      event.preventDefault();const current=state.settings.decks!;
      const decks=[...form.querySelectorAll<HTMLElement>("[data-deck-index]")].map(field=>({id:current.decks[Number(field.dataset.deckIndex)].id,enabled:field.querySelector<HTMLInputElement>("[data-deck-enabled]")!.checked,recipients:[...field.querySelectorAll<HTMLElement>("[data-deck-recipient]:checked")].map(input=>input.dataset.deckRecipient)}));
      if (decks.some(deck=>deck.enabled&&!deck.recipients.length)) {form.querySelector(".status")!.textContent=tr("Choose at least one friend for each shared deck.");return;}
      submitForm(form,"/api/decks",{decks,celebrations:form.querySelector<HTMLInputElement>("#celebrations-toggle")!.checked},"decks");
    }
  });
  document.addEventListener("change", async event => {
    const target=event.target as HTMLInputElement;
    if (target.id==="history-year") {state.year=Number(target.value);state.selected=null;load();return;}
    if (target.hasAttribute("data-social-public") && state.session && page==="friends") {social({action:"visibility",public:target.checked},[target]);return;}
    if (!state.session || page!=="settings") return;
    const session=state.session;
    if (target.id==="goal-mode") {
      const mode=target.value as GoalMode, measured: Measured=mode==="off"?"backlog":mode, limits=goalLimits[measured], input=$<HTMLInputElement>("goal-value");
      $("goal-value-field").hidden=mode==="off";$("goal-value-label").textContent=goalLabel(measured);$("goal-hint").textContent=goalHint(mode);
      input.min=String(limits.min);input.max=String(limits.max);input.value=String(goalValue(measured,state.settings.goal));
      $("goal-presets").hidden=mode!=="backlog";markGoalPreset();
      return;
    }
    if (target.id==="freeze-toggle") {
      target.disabled=true;const status=$("freeze-status");status.textContent=tr("Saving…");
      try {const saved=await owner<Settings["freezes"]>("/api/streak-freezes",{enabled:target.checked},session);if(state.session!==session)return;state.settings.freezes=saved;renderSettings("freezes");$("freeze-status").textContent=tr("Saved across your devices.");}
      catch(cause){if(state.session===session){target.checked=!target.checked;target.disabled=false;status.className="status error";status.textContent=(cause as Error).message;}}
    }
    if (target.dataset.restDay) {
      const boxes=[...document.querySelectorAll<HTMLInputElement>("[data-rest-day]")], restDays=boxes.filter(box=>box.checked).map(box=>Number(box.dataset.restDay));
      for(const box of boxes)box.disabled=true;
      const status=$("freeze-status");status.textContent=tr("Saving…");
      try {const saved=await owner<Settings["freezes"]>("/api/streak-freezes",{rest_days:restDays},session);if(state.session!==session)return;state.settings.freezes=saved;renderSettings("freezes");$("freeze-status").textContent=tr("Saved across your devices.");}
      catch(cause){if(state.session===session){renderSettings("freezes");const failed=$("freeze-status");failed.className="status error";failed.textContent=(cause as Error).message;}}
    }
    if (target.dataset.nudgeField || target.dataset.nudgeSender) {
      target.disabled=true;const status=$("nudge-status");status.textContent=tr("Saving…");
      const route=target.dataset.nudgeSender ? `/api/friend-nudges/${encodeURIComponent(session.user)}/senders/${encodeURIComponent(target.dataset.nudgeSender)}` : `/api/friend-nudges/${encodeURIComponent(session.user)}/${target.dataset.nudgeField}`;
      try {await request(route,{enabled:target.checked},session);if(state.session!==session)return;state.settings.nudges=await owner<Settings["nudges"]>("/api/friend-nudges",undefined,session);if(state.session!==session)return;renderSettings("nudges");$("nudge-status").textContent=tr("Saved across your devices.");}
      catch(cause){if(state.session===session){target.checked=!target.checked;target.disabled=false;status.className="status error";status.textContent=(cause as Error).message;}}
    }
  });
  document.addEventListener("input", event => {
    if ((event.target as Element).id === "goal-value") markGoalPreset();
  });
  document.addEventListener("click", async event => {
    const day=(event.target as Element).closest<HTMLElement>("[data-day]");
    const target=event.target as Element, socialButton=target.closest<HTMLButtonElement>("[data-social]");
    if (state.session && target.closest("[data-report-list]")) {
      await reports.showReports();
      return;
    }
    const report = target.closest<HTMLButtonElement>("[data-report]");
    if (report && state.session) {
      reports.open(report);
      return;
    }
    if (socialButton && state.session) {
      if (socialButton.dataset.confirm && !socialButton.dataset.armed) {
        clearSocialConfirmation();
        socialButton.dataset.label = socialButton.textContent ?? "";
        socialButton.dataset.armed = "1";
        socialButton.textContent = tr("Tap again to confirm");
        $("social-status").className = "status";
        $("social-status").textContent = socialButton.dataset.confirm;
        return;
      }
      social(JSON.parse(socialButton.dataset.social!),[socialButton]);
    }
    if (target.closest("[data-copy-invite]")) {
      const input=target.closest(".social-invite")!.querySelector<HTMLInputElement>("[data-invite-link]")!;
      try { await navigator.clipboard.writeText(input.value); $("social-status").textContent=tr("Invite link copied."); }
      catch { input.select(); }
    }
    if (target.id==="join-group" && state.session) {
      if (await social({action:"join",invite:inviteCode},[target as HTMLButtonElement])) location.assign(site.href("/friends"));
    }
    if(day && page==="history") {state.selected=day.dataset.day!;document.querySelectorAll("[data-day]").forEach(button=>button.setAttribute("aria-pressed",String(button===day)));$("day-detail").outerHTML=dayDetail();$("day-detail").focus();}
    const preset=target.closest<HTMLButtonElement>("[data-goal-days]");
    if(preset && page==="settings") {$<HTMLInputElement>("goal-value").value=preset.dataset.goalDays!;markGoalPreset();}
    if(target.id==="goal-restart" && state.session && page==="settings") {
      const saved=state.settings.goal!, form=$<HTMLFormElement>("goal-form");
      submitForm(form,"/api/goal",{mode:saved.mode,value:saved.value,restart:true},"goal","PUT");
    }
    if(target.id==="personal-export") downloadData(target as HTMLButtonElement);
    const winButton=target.closest<HTMLButtonElement>("[data-win-action]");
    if(winButton && page==="today") winAction(winButton);
    if(target.closest("[data-wins-more]") && page==="today") loadWins();
    const unlink=target.closest<HTMLButtonElement>("[data-unlink]");
    if(unlink && page==="settings") signInChange(unlink,{action:"unlink",provider:unlink.dataset.unlink});
    if(target.id==="new-device-token") signInChange(target as HTMLButtonElement,{action:"token"});
    if(target.id==="two-factor-begin" && page==="settings") twoFactorChange(target as HTMLButtonElement,{action:"begin"},$("two-factor-status"));
    if(target.id==="two-factor-saved" && page==="settings" && state.twoFactor) {state.twoFactor={...state.twoFactor,recovery_codes:undefined};renderSettings();}
    const signOut=target.closest<HTMLButtonElement>("[data-sign-out]");
    if(signOut && page==="settings") deviceChange(signOut,{action:"sign_out",id:signOut.dataset.signOut});
    if(target.id==="sign-out-others" && page==="settings") deviceChange(target as HTMLButtonElement,{action:"sign_out_others"});
    if((event.target as Element).id==="personal-disconnect") {
      const button=event.target as HTMLButtonElement;button.disabled=true;
      try {await site.disconnectMember();showGate(tr("Account disconnected."));}
      catch(cause){button.disabled=false;button.closest(".card")!.querySelector(".status")!.textContent=(cause as Error).message;}
    }
  });
  addEventListener("ankiquest:locked",()=>void AnkiQuestI18n.ready.then(()=>showGate(tr("Account disconnected."))));
  addEventListener("ankiquest-auth",()=>restore());
  addEventListener("ankiquest:identity",()=>{if(!state.native)restore();});
  document.addEventListener("DOMContentLoaded",restore,{once:true});
})();
