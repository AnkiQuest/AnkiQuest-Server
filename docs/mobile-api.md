# member sessions, activity, and challenge events

these additions preserve bearer authentication and the existing notification array. XP, challenges' progress rules, review scheduling, streaks, and scoring are unchanged.


## capabilities

`GET /api/capabilities` needs no sign-in, also on a private site, and may be cached for five minutes (`Cache-Control: max-age=300`). It answers what this server supports:

```json
{ "version": 1, "features": ["activity", "app_sign_in", "block", "companion_art", "companion_milestones", "companion_packs", "companion_unlocks", "countdowns", "devices", "display_name", "global_leaderboard_hide", "group_invites", "messages", "mute", "observed_reviews", "provider_sign_in", "reports", "review_ease", "review_offsets", "settings_sync", "share_moments", "share_undo_send", "upload_first", "wins"], "public_url": "https://anki.example.test", "sign_in_providers": ["google", "github"] }
```

`public_url` is the server's main address, without a trailing slash, and is present only when the server has `public_url` configured. A client that saved another address for the same server (an old address that proxies to it) may move to this one: it checks that its saved token works there with one signed-in request that needs it, such as `GET /api/devices/{user}` (the profile also answers without a token), and only then saves the new address and moves anything it keeps per address. Clients only move to an `https` address, keep the saved one when the check fails or they are offline, and ignore the field otherwise.

| feature | meaning |
|---|---|
| `activity` | the durable inbox, `/api/activity/{user}` (below) |
| `app_sign_in` | `POST /api/sign-in/{user}` `{"action": "browser", "provider", "purpose": "link" \| "reauth"}` gives an address to link a provider or sign in with it again in a browser (see `docs/server.md`, sign in with Google, GitHub or GitLab) |
| `companion_art` | the inbox leaves out a companion's unlock moment unless the request names that companion in `X-AnkiQuest-Companion-Art` (below, study companion) |
| `companion_unlocks` | `/api/unlocks/{user}` and the companion `bluma` (below, study companion) |
| `countdowns` | the synced setting `countdowns`, a player's events and exams (below, synced settings) |
| `devices` | password change and the device list and sign-out (`/api/devices/{user}`, see `docs/server.md`) |
| `display_name` | Self-service accounts can change the name shown to other players. The username and all signed-in devices stay the same. |
| `donations` | review data donations: the upload and list endpoints, withdrawal and the public withdrawals feed (below, review data donations) |
| `donations_without_account` | the same for a device that isn't signed in, with a retraction code instead of a token (below, without an account) |
| `global_leaderboard_hide` | private Global leaderboard hides and undo at `/api/leaderboard/hidden/{viewer}` (below) |
| `group_invites` | a group's owner invites a player with `POST /api/social/{user}` `{"action": "invite", "group", "user"}`; the invitee answers with `accept_invite` or `decline_invite` (below, friends and groups for apps) |
| `known_leaderboard` | signed-in Everyone you know board at `GET /api/leaderboard?scope=known` |
| `messages` | sending a friend a message, `POST /api/messages/{user}` (below, messages between friends) |
| `block` | blocking a player, `POST /api/social/{user}` `{ "action": "block" \| "unblock", "user" }`; `blocked` in the social overview (see [community.md](community.md)) |
| `mute` | muting a person, `POST /api/social/{user}` `{ "action": "mute" \| "unmute", "user" }`; `muted` in the social overview (see [community.md](community.md)) |
| `observed_reviews` | observed study from AnkiQuest Lite, `POST /api/observations/{user}` (below, observed study); `unverified` verdicts, `observed` counts and `xp_source` on boards |
| `provider_sign_in` | an app without a token signs in or signs up with Google, GitHub or GitLab in the browser and gets a device token (below, signing in with a provider); `sign_in_providers` lists the providers. Only on servers with at least one provider |
| `reports` | players can report a player, a group or a message (below, reporting an item) |
| `review_ease` | the server stores the button of each review row (`ease`) and fills it in on a resend of a row it has without one (see "review rows"). Clients resend their whole history once to a server that names it, so it can correct the reviews it stored without the button |
| `review_offsets` | an uploaded review row may carry `offset_west_min`, the device's UTC offset when the review was made, and the server dates time-zone changes from it (see `docs/server.md`, "getting reviews in") |
| `settings_sync` | player preferences kept the same on every device, `/api/settings/{user}` (below) |
| `share_moments` | `POST /api/share/{user}` `{ "moment", "to", "note" }` to chosen friends and groups, and `DELETE /api/share/{user}/{win}` (see [sharing.md](sharing.md)) |
| `share_notification` | older owned celebrations and recaps without a saved win can use the moment recipient picker |
| `share_deck_moment` | an explicitly shared deck completion can use the moment recipient picker and be saved as a win |
| `share_undo_send` | `DELETE /api/share/{user}/{win}?until={undo_until}` takes back the one send that answered that `undo_until` (see [sharing.md](sharing.md)) |
| `terms` | the server has terms of use (below, terms of use) |
| `two_factor` | password sign-in may answer `"second_factor": true` and accepts `code`; `/api/two-factor/{user}` turns two-factor authentication on and off (below, two-factor authentication) |
| `upload_first` | other players' study waits for the caller's first uploaded review; locked answers carry `X-Ankiquest-Locked` (below, seeing other players) |
| `username_change` | change a self-service username and recover the current name from the device token |
| `wins` | wins, sharing policies and `{ "win", "to" }` shares (see [sharing.md](sharing.md)) |

An account without a password (signed up with a provider) has to sign in with that provider again before it can be deleted or set its first password: those requests answer `403` with `"reauth": true` until it has, and a device token never counts. Apps ask for a browser address with `{"action": "browser", "purpose": "reauth"}`, open it in the system browser, and the sign-in then counts for ten minutes for their token. On the website, **Sign in again** in Settings (`/auth/oauth/{provider}?reauth=1`) counts for that browser's session. See `docs/server.md`.

A name is never renamed. A name is removed once no supported release of either client checks it: the latest two releases of each client, not nightlies. New names are added as their features land. Clients ignore names they don't know.

From quest-27 and addon-16 on, clients require the current server and don't fall back to older behaviour. Quest-27 shows "Update your AnkiQuest server" when a server lacks a name it requires or answers this endpoint with `404`. Addon-16 doesn't check the names: it shows the same message when a request it makes answers `404`. Earlier releases still fall back. Quest-25 and quest-26 ask for an update only when a server lacks one of the names they require and turn the other features off. Addon-14 and addon-15 turn off each feature the server lacks. Every release that resends review buttons does so only to a server that reports `review_ease`. `version` changes only if the shape of this answer changes.

Real responses for the endpoints the Android app uses are in [api/examples](api/examples/README.md).
Both clients test against these examples on `master`. The [Android compatibility guard](android-contract.md) keeps the shapes of the examples Android reads.

## changing a username

When `username_change` is present, send `POST /api/username/{current}` with the owner's bearer token or a same-origin session and CSRF header. Send `{"user":"new_name","password":"…"}`. For an account without a password, confirm with a linked provider as for deletion and omit the password. The response is the [current username and display name](api/examples/username_change.json).

The sign-up rules apply. Configured users, operators and players with a sync folder need operator assistance. A name can change once every 30 days. Old names stay reserved, with no public alias. Existing links containing an old name stop resolving. The default display name follows the username. A custom display name stays.

A 400 means invalid input, 401 a stale path or session, 403 a wrong password or missing confirmation, 409 a conflict, and 429 a cooldown or attempt limit. Show the returned error. After an ambiguous response or a 401 on a saved owner path, use the same token with `GET /auth/status`. Adopt a changed `member.user` only if the server and credential are still current. Refresh account caches and never replay a write automatically.

## account settings

The Android app's account settings are native and use these endpoints with the device token (all described in `docs/server.md`, "passwords and devices", "sign in with Google, GitHub or GitLab" and the privacy section):

| request | answers |
|---|---|
| `GET /api/sign-in/{user}` | `account`, `password`, `providers` (`provider`, `name`, `linked`; only those the server offers), `linked_unavailable` (the account linked a provider the server no longer offers) and `sign_in` (below) |
| `POST /api/sign-in/{user}` `{"action": "unlink", "provider"}` | the same, after unlinking |
| `POST /api/sign-in/{user}` `{"action": "password", "current", "password", "sign_out_others"}` | the same, after the change |
| `POST /api/sign-in/{user}` `{"action": "browser", "provider", "purpose"}` | `url` to open in the browser, `expires_at` |
| `GET /api/devices/{user}`, `POST` `{"action": "sign_out", "id"}` or `{"action": "sign_out_others"}` | `devices` |
| `GET /api/accounts/{user}` | `user`, `display`, `created_at`, `password`, `confirmed_until` |
| `POST /api/display-name/{user}` with `{"display":"Ana María"}` | Returns `{"display":"Ana María"}` after trimming. Blank resets to the username. The same 40-character limit and control character check apply as at sign-up. Invalid input returns 400, an unauthorized request 401, and a configured player without an account 404. |
| `GET /api/export/{user}` | the data download, saved by the app as it came |
| `DELETE /api/accounts/{user}` `{"password"}`, or no body for an account without a password that signed in again | `204` |

The `403` with `"reauth": true` described under capabilities applies to the first password of an account that signs in with a provider, and to deleting an account without a password.

### signing in with more than a token

`sign_in` says how the player can sign in on a new device:

| `sign_in` | means |
|---|---|
| `password` | with their password (and maybe a provider too) |
| `provider` | with a linked provider the server offers; no password |
| `token_only` | only with a device token: an account with neither a password nor a linked provider the server offers, such as a player the operator moved over from the configuration with `adopt-players` |

A `token_only` player cannot sign in on a new device, so every one of them should set a password. While `sign_in` is `token_only`, clients show a card on Home that never blocks studying, in this order: the title "Set a password", "You sign in with a token only. Set a password so you can still sign in on a new device or if the token stops working.", a **Set a password** button and a **Not now** button. **Not now** hides the card on that device for three days. **Set a password** opens a form titled "Set a password" with "New password" and "New password again", **Cancel** and **Save**; it refuses a password outside 10 to 256 characters ("Use 10 to 256 characters.") or two that differ ("The two passwords are not the same.") before sending.

The form sends `POST /api/sign-in/{user}` `{"action": "password", "password", "sign_out_others": false}` with the device token and no `current`: for a `token_only` player the token is enough. Every device signed in with that token stays signed in. The answer is the sign-in methods, now with `"sign_in": "password"`; clients then hide the card and say "Password saved." Errors are as for any password change (`400` for one under 10 characters, `429` after too many attempts). Examples: [sign_in_methods_token_only.json](api/examples/sign_in_methods_token_only.json), [password_set_token_only.json](api/examples/password_set_token_only.json).

The operator sees who still signs in only with a device token with `ankiquest-admin sign-ins` (see `docs/server.md`).

### no sign-in tokens for players

Players never paste, copy or see a sign-in token. Apps sign in with a username and password (`POST /api/accounts/tokens`, with the two-factor code when the server asks for one) or with a provider (below), and keep the device token they get out of sight: no settings screen shows it and no field takes one. The website no longer hands out a token to copy (`{"action": "token"}` answers `400`), and its sign-in page takes only the shared site password, never a device token. An app opens a website session with the token it keeps, sent as `Authorization: Bearer`.

### signing in with a provider

When the server lists `provider_sign_in`, the sign-in and sign-up screens show a button per provider in `sign_in_providers` (`google`, `github`, `gitlab`; clients ignore names they don't know). It is the authorization code flow with PKCE for native apps (RFC 8252, RFC 7636), with the server as the authorization server:

1. The app makes a random `code_verifier` (43 to 128 unreserved characters) and a random `state`, and opens the system browser (Android: a Custom Tab) at `GET /auth/oauth/{provider}/app?redirect_uri=…&state=…&code_challenge=…&code_challenge_method=S256&device=…`. `code_challenge` is the base64url SHA-256 of the verifier, without padding. `device` names the sign-in in the device list, as in a password sign-in.
2. `redirect_uri` is `http://127.0.0.1:{port}/{path}` or `http://[::1]:{port}/{path}` for the desktop add-on, which listens there for the answer, and a private-use scheme in reverse domain name form (RFC 8252, section 7.1) for an app on the phone: the Android app uses its own application id, such as `org.ankiquest.ankidroid:/{path}`, so debug builds and forks sign in like any other app. A scheme is lowercase letters, digits and `-` in at least two labels separated by dots, starting with a letter. The path holds only `/` and unreserved characters; no query. The server refuses any other address with `400` and never sends the browser to it.
3. The person signs in at the provider. For a linked player, a page names the player, the device and the provider, and goes on only when the person presses **Continue**. Without a linked player, the person picks a username on the same form as on the website, with the terms of use when the server has them; that needs `registration`. The browser never gets a website session.
4. The browser goes to `redirect_uri?code=…&state=…`. The app checks that `state` is its own.
5. The app sends `POST /api/app-sign-in` `{"code", "code_verifier", "redirect_uri"}` within two minutes and gets `{"user", "display", "token"}`, as from `POST /api/accounts/tokens` ([sign_in.json](api/examples/sign_in.json)). A code works once, also when the verifier or address is wrong; every refusal is `400` and counts towards the sign-in limit (`429`).

The confirmation page names the player, the provider, where the code goes (the scheme exactly as the app sent it, such as "The app on this device that opens `org.ankiquest.ankidroid:`", or a program at a port on this computer) and the device name the app sent, labelled as the app's own. Any app can ask, so the scheme is how the person sees which app gets the code; PKCE keeps the code useless to every other app. An account with two-factor authentication on gives its authenticator or recovery code on that page before the app gets a token; a wrong code shows the page again. A new account has no second factor yet. Deleting the account or signing it out ends the sign-ins in progress.

## study companion

`GET /api/companion/{user}` answers the owner's companion, `{"companion": "aki"}`; `POST` with the same shape saves it. The companions are `aki` (the default), `ankilope`, `bluma`, `anki_tan` and `none`, and each planned companion below once it goes live; anything else is `400`. Example: `companion.json`.

Every companion but Aki is earned at a milestone. The conditions are defined once in [`tests/fixtures/companion_unlock.json`](../tests/fixtures/companion_unlock.json), which both clients and the server test against:

| companion | earned by | `kind` | `goal` |
|---|---|---|---|
| `ankilope` | reaching level 30 | `level` | 30 |
| `bluma` (Bluma) | 10 hours of study in total | `study_hours` | 10 |
| `anki_tan` (Anki-tan) | a 66-day streak | `streak` | 66 |
| `anki_tan_chibi` (Anki-tan chibi), planned, secret | an Easter egg: 9 quick taps in a row on Anki-tan's picture, once she is unlocked | `taps` | 9 |
| `quest_chan` (Quest-chan), planned | reaching level 50 | `level` | 50 |
| `quest_chan_chibi` (Quest-chan chibi), planned, secret | an Easter egg: 9 quick taps in a row on Quest-chan's picture, once she is unlocked | `taps` | 9 |
| `leech_kun` (Leech-kun), planned, secret | 3 tamed leeches: cards with at least 8 lapses that later reached a 21-day interval, each card once | `leeches_tamed` | 3 |

Leech-kun's id was `leech_tan` before; no released client offered him, and stored rows moved to `leech_kun`. Companions without art yet are listed with `"status": "planned"`; servers and clients ignore them until they go live: they are not in `unlocks` or `progress`, never granted, and saving or asking for one is `400`. A `secret` companion is hidden until earned; the others show in the picker as a locked silhouette with their condition and progress, and cannot be chosen.

The server decides from what it already has: the level, the whole hours studied, the longest streak the player ever kept (`lifetime.best_streak`, so a streak that ended still counts) and the tamed leeches that the profile shows. A chibi (`taps`) is the exception: the client finds it (below). It checks when reviews are uploaded, on each worker run and on `GET /api/unlocks/{user}`, so a player who already qualifies gets the unlock the next time any of these happens. Unlocks are permanent: a level or streak lost later takes nothing back. Progress is worked out from the reviews each time and never stored.

| request | answers |
|---|---|
| `GET /api/unlocks/{user}` | `{"unlocks": ["bluma"], "progress": {"ankilope": {"kind": "level", "value": 3, "goal": 30}}}`: everything the player has unlocked, `[]` for nothing, and for each locked companion that is not secret, how far the player is. `value` counts in the unit of `kind` and stays below `goal` |
| `POST /api/unlocks/{user}` `{"unlock": "bluma"}` | the same, when the player already has that unlock; `409` when not |
| `POST /api/unlocks/{user}` `{"unlock": "anki_tan_chibi"}` | for a chibi the player found: the server grants it and answers the list when its base, the companion it `requires`, is unlocked; `409` when not. Asking again once granted answers the list. Any other field is `422` |

Both need the player's own token. An unknown unlock, or a planned one, is `400`. Clients ask only for chibis: the server grants every other unlock, and `POST` for those only keeps answering for clients from before milestones. A client that sends `X-AnkiQuest-Companions: milestones` (below) reads `unlocks` and `progress` instead. Unlocks are kept per account and are not settings: they follow the account whatever the **Sync settings** switch says. Unlocks are part of the data download and deleted with the account. Examples: `unlocks.json`, `unlocks_save.json`.

A chibi is an Easter egg, like Android's developer mode. Every chibi names its base in the fixture's `requires` and stays locked until its base is unlocked. Wherever a client shows the picture of a base that has a chibi and is in `unlocks`, it counts taps on it by the fixture's tap rule: `taps` taps in a row, each not earlier than the one before and at most `max_gap_ms` after it; a tap at the same time continues the run, an earlier or later one starts a new run. From tap `hint_from` (4) it shows the fixture's `hint`, "You are 5 taps away from chibi" down to "You are 1 tap away from chibi". On the last tap the picture turns into the chibi with a short grow (no animation with reduced motion) and the client sends the request above, with no proof. Taps on a locked base, or on a companion without a chibi, count nothing. The fixture's `hints`, `chibi_taps` and `requests` are the cases both clients and the server test against.

Saving a companion the player has not unlocked is `409` for a client that sends the header `X-AnkiQuest-Companions: milestones`, which says it shows locked companions itself. Send it with every `POST /api/companion/{user}`. Clients released before milestones offered Ankilope to everyone and do not send it: their save of `ankilope` is accepted and grants the unlock, without a moment, so they show no error; their save of Bluma is `409`, as before.

When the server grants an unlock it records a moment with the event key `companion:{companion}`, such as `companion:bluma`: a `celebration` row in the inbox with `topic` `companion`, the title "Bluma joined you!" (the companion's name), a body naming the milestone ("You have studied for 10 hours in total.", "You kept a 66-day streak.", "You found Anki-tan chibi.", "You tamed 3 leeches.") and a win of kind `companion_unlocked`. Show it like the other moments, with the art of the companion that joined rather than the chosen one, and share it like any other win, for example `POST /api/share/{user}` `{"moment": {"key": "companion:bluma"}, "to": "circle"}`. Its share card shows the companion that joined. Example: `notifications_companion.json`. Players who had Ankilope chosen or Bluma unlocked when this came in keep them without a moment.

A client shows only companions it has art for. It names them in the header `X-AnkiQuest-Companion-Art`, comma-separated, such as `X-AnkiQuest-Companion-Art: aki, ankilope, bluma`, and sends it with every request. `GET /api/notifications/{user}` and `GET /api/activity/{user}`, including its counts, leave out the player's own `companion:{companion}` moments for any companion the header does not name. A request without the header comes from a client released before it, which draws Aki and Ankilope: it gets no moment about Bluma. The row stays in the inbox, unfetched and unread, for clients that name the companion: `POST /api/activity/{user}/read` with `through` leaves out the moments the request's header leaves out. When more than three unlocks arrive at once they share one "N new unlocks" row with `topic` `companion` and no win; it is listed only for a client that names every unlock players can earn. Names the server does not know are ignored. Push notifications, friends' shares of the moment and `GET /api/wins/{user}` are unchanged: they show the server's own share card or text, not the client's art.

Bluma uses her own pose masters from the pinned AnkiQuest-Art release. Her companion ID is `bluma`, as in AnkiQuest-Art.

Clients released before that knew her as `cow`. The server reads `cow` as `bluma` wherever a client sends a companion or a moment key (`companion:cow`). A client whose `X-AnkiQuest-Companion-Art` does not name `bluma` gets her as `cow` in `GET /api/companion/{user}`, the unlocks list and progress, the `moment` of inbox and activity rows, and the `key` of wins. Example: `unlocks_save_released.json`.

### shared companion packs

A player can upload a companion pack they imported and show it to their friends instead of an official companion. Upload, visibility, fetching a friend's pack by hash, limits, reports and removal are in [companion-packs.md](companion-packs.md). Examples: `pack_upload.json`, `pack_visibility.json`, `packs.json`, `packs_friends.json`.

## synced settings

Player preferences that would otherwise live on one device are kept on the server so every device shows the same ones. The keys, their types, ranges and defaults, and each client's own name for them are defined once in [`tests/fixtures/synced_settings.json`](../tests/fixtures/synced_settings.json), with the merge cases both clients and the server test against. Choices the server already keeps elsewhere (companion, daily goal, reminders and quiet hours, streak protection, nudges, celebrations, the global leaderboard, deck alerts, sharing policies) are not repeated here.

| request | answers |
|---|---|
| `GET /api/settings/{user}` | `settings`: each stored key with its `value` and `updated_at` (milliseconds since the epoch). Keys never stored are absent; clients keep their default |
| `PUT /api/settings/{user}` `{"settings": {"<key>": {"value", "updated_at"}}}` | the merged `settings` as above |

Both need the player's token. Send only the keys that changed, each with the time the player changed it. The server keeps, key by key, the value with the later `updated_at`; when the times are equal, the stored value stays. A time in the future counts as now. Keys this server does not know are stored and returned as they are, by the same rule. Every key name is lowercase snake_case starting with a letter, at most 64 characters; a value for an unknown key is at most 1024 bytes of JSON; a player keeps at most 64 keys (`key_rules` in the fixture). A request that breaks one of these, has a known key with a value of the wrong type or outside its range, or a negative time, is refused with `400` and stores nothing. A stored value a known key no longer accepts is left out of answers. Examples: [settings.json](api/examples/settings.json), [settings_save.json](api/examples/settings_save.json).

Clients keep, for each key they have, the time of the last local change (`0` for a value chosen before sync existed). On sign-in, on start, on their regular refresh and after the player changes a synced setting, they read the server's settings and, per key, apply the server's value when its `updated_at` is at least the local time, or send the local value when it is newer or the server has none. A value chosen before sync existed is sent with `updated_at` 0 only when it differs from the default, so any real change elsewhere wins over it. Clients ignore keys they don't have and values they cannot use.

**Sync settings** (default on) is a device setting, never synced. While it is off a client neither sends nor applies synced settings; it still records the time of each local change, so turning it on again merges by the same rule. Clients only sync with a server that lists `settings_sync`.

### countdowns

The synced setting `countdowns` is the player's list of events and exams, sent and merged as one value: a change on one device replaces the whole list on the others, so two devices editing the list at the same time keep the later edit only. Each event is `{"name", "date", "deck"}`: a name (not blank, at most 60 code points), a date `YYYY-MM-DD`, and the full name of an Anki deck to finish by then (`Spanish::A1`, at most 200 code points) or `null`. A player keeps at most 20 events. The limits are the key's entry in [`tests/fixtures/synced_settings.json`](../tests/fixtures/synced_settings.json); a list that breaks them, has another field, or a date that does not exist is refused with `400`. Example: [settings_countdowns.json](api/examples/settings_countdowns.json).

Countdowns are private: only the player's own token reads them, they never appear on profiles, boards or friends' pages, and they are part of the data download. The server does not interpret them. Both clients show the nearest event that is not over ("Spanish exam in 12 days") and, when a deck is linked, the cards a day needed to finish it ("~25 cards a day to finish Spanish › A1 by then"), by the cases in [`tests/fixtures/countdowns.json`](../tests/fixtures/countdowns.json): days counted from the Anki day (the collection's day start hour), the nearest event, the list order, the Anki search for the cards left and the cards a day. Countdowns made while signed out stay on the device, apart from every account's list and shown while signed out. On sign-in, once the account's list has synced, the client offers to add them to the account; the `import` cases say how the lists combine: the account's events first, then the device's in order, skipping an event with the same name and date, up to the limit. What does not fit, or everything when the player declines, stays on the device.

### optimize_reminder

The synced setting `optimize_reminder` is the state of the reminder to run Anki's Optimize All Presets, one for all the player's devices: snoozing or dismissing it on one device hides it on the others, and the settings switch turns it off everywhere. It is one tagged value: `{"kind": "on"}` (the default), `{"kind": "off"}`, `{"kind": "snoozed", "until_ms": N}` (hidden until then) or `{"kind": "dismissed", "optimized_ms": N}` (hidden until Optimize All Presets runs again after the run at `N`). Times are epoch milliseconds, never collection day numbers, since collections on different devices can number their days differently: `until_ms` from 0, `optimized_ms` from 1 or `null` (dismissed before any optimization). A value of another kind, with another field, or with another type or time is refused with `400`. Older servers keep it as an unknown key, so no feature is needed. The server does not interpret it. Both clients decide when to remind, from the collection and this state, by the cases in [`tests/fixtures/optimize_reminder.json`](../tests/fixtures/optimize_reminder.json); the rule is `crates/rules` (`optimize_verdict`, `optimize_next`). Example: [settings_optimize_reminder.json](api/examples/settings_optimize_reminder.json).

### donation_prompt

The synced setting `donation_prompt` says whether to ask the player to donate their review data to improve scheduling, one for all the player's devices. Clients ask only on the first start after a fresh install, when an account is created and when RWKV is turned on (`donation_moment_verdict` and `donation_moment_answer`). "Not now" changes nothing, so the next of these moments may ask. After "No" or a withdrawal, only turning RWKV on asks, once, and any answer then ends in `never_ask`. RWKV works fully whatever the answer. It is one tagged value: `{"kind": "unasked"}` (the default), `{"kind": "ask_later", "until_ms": N}` (refused before; `until_ms` is epoch milliseconds from 0 and only matters to older clients) or `{"kind": "never_ask"}`. A value of another kind, with another field, or with another type or time is refused with `400`. Older servers keep this setting as an unknown key. The server does not interpret it.

The setting records only when to ask. It cannot authorize an upload. The [shared rules](shared-rules.md) and [fixture](../tests/fixtures/donation_prompt.json) require fresh consent state from the server for the signed-in account and the collection's synced donation ID. One enrollment covers both recipients on all devices with that collection. Withdrawing from one recipient leaves the other unchanged.

If a client cannot get that state, for example because the server has `donations` off, it passes no consent to the rule, keeps the prompt hidden and sends no exports. A device preference or the presence of the `donations` capability alone is insufficient.

## review data donations

While the server has `donations` off (the default), every endpoint in this section answers `404` and `donations` is absent from `/api/capabilities`; clients never ask for a donation on such a server.

**Draft protocol. Keep donations off.** Enrolling once covers both recipients on all devices with this synced collection. Server and campaign retractions are independent. Require the registered account's bearer token and a lowercase UUIDv4 from the collection. Treat missing, stale or unverifiable consent as a stop.

| Request under `/api/donations/{user}` | Result |
|---|---|
| `PUT /{id}/enrollment` with `{"disclosure":1}` | Register both recipients. A retry can refresh the disclosure only while both remain enrolled. |
| `GET /{id}` | Return the current record. A valid, unclaimed and unretired ID gives 200 with both choices `{"kind":"undecided"}` and the same ID. A malformed, inaccessible or retired ID without an accessible record returns 404. Never infer consent from errors. |
| `GET` | List this account's collections and stored files, without their contents. |
| `PUT /{id}/retraction/server` or `PUT /{id}/retraction/campaign` | Revoke only the specified recipient. Retry a failed cleanup until the request succeeds. |
| `PUT /{id}` with an export | Require current server consent, `X-AnkiQuest-Disclosure: 1` and an integer `X-AnkiQuest-Reviews`. Return the receipt in `donation_upload.json`. |

Enrollment and retraction return the updated record. Retraction prevents re-enrollment on that ID (409). A new joint enrollment requires a fresh ID. Stop in-flight transfers on account or consent changes. Signing out leaves the existing donation intact. Account deletion retires every ID and removes local files.

All devices share one upload per seven days (429). While the server can't store donations it answers 503 with `Retry-After` in seconds; try again then. An account sends one export at a time (429), each within an hour (408), and donates at most 20 collections at once (403 on enrollment and on a claim). Limit both the archive and unpacked database to 150 MiB each (413 for either). Reserve 450 MiB before receipt for the archive, private snapshot and merged output (507 if full). Count reviews in the merged history independently of the header. Keep distinct scheduling rows even when IDs collide. Reject a mismatched collection and recheck consent before storing. Merge numeric reviews across uploads. Use the latest export alone for allowed card, note, layout and settings columns. Drop previous optional content on replacement. Reject malformed selections. The file format alone cannot prove which optional values the player approved. Verify choice handling across Core and both clients before activation.

Send `X-Campaign-Public-Sharing` with every upload to the campaign: `yes` only if the donor ticked the publication box on this device, `no` otherwise. The box is separate from the donation, which never depends on it, and starts empty.

- **Wording.** Show the campaign's label and help text in full, or a faithful translation, and name it in `X-Campaign-Consent-Text`, with a `no` too. The current wording is `dx-consent-v4`, in section 4 of the [campaign's integration page](https://jschoreels.github.io/anki-rwkv/donations-integration.html). A tick given under other wording counts as `no`. Don't invent a version: the campaign's owner has to agree to any other wording.
- **Several devices.** Keep the tick on the device that made it, out of backups. The synced collection setting `ankiquestDonationPublicDevice` holds `<collection ID>|<random UUID>`, a mark for that device. Send `yes` only while the tick and the mark match. While another device's mark is there, don't offer the box. A missing or unreadable tick or mark is a `no`.
- **Changing it.** The answer belongs to one file. A later `no` doesn't withdraw earlier uploads; the donor asks the campaign for that, so say so next to the box. Read the answer again right before each upload. Clear the tick and the mark when the donor unticks the box or withdraws from the campaign.

`GET /api/campaign/withdrawals` needs no sign-in, also on a private site. It is the feed the campaign polls: `{"format": "ankiquest-donation-withdrawals", "withdrawn": ["<donor id>", …], "files": []}` — only the ids, which stay listed after the account is deleted. It answers an `ETag` and `304` for a matching `If-None-Match`, and may be cached for five minutes. Examples: [donation_upload.json](api/examples/donation_upload.json), [donations.json](api/examples/donations.json), [campaign_withdrawals.json](api/examples/campaign_withdrawals.json).

Deleting the account deletes its donation files. Signing a device out or switching donations off deletes nothing.

### without an account

**Draft protocol. Keep it off.** `donations_without_account` is in `/api/capabilities` only while the operator switched on both `donations` and `donations_without_account` (docs/server.md). A device that isn't signed in may then donate. Call this "without an account", never "anonymous": review times can identify a person.

The owner of a collection ID is either an account or the hash of a retraction code, never both. The device makes the code with a secure random generator when the player agrees: 16 random bytes, written as 32 lowercase hexadecimal characters. Keep it in protected storage on that device, never in the synced collection config, and let the player copy it. Another device with the collection has the ID but not the code: it gets 404, and neither asks nor uploads. Entering the saved code there lets it withdraw. Without the device or a saved copy, nobody can withdraw the donation. The server keeps only its SHA-256 hash. The collection ID proves nothing: retired IDs are public.

Send the code as `X-AnkiQuest-Retraction-Code` with every request below, never in an address, and never log it. Send no `Authorization` header.

| Request under `/api/accountless-donations/{id}` | Result |
|---|---|
| `GET` | The current record. A valid, unclaimed and unretired ID gives both choices `{"kind":"undecided"}` and no `owner`. |
| `PUT /enrollment` with `{"disclosure":1}` | Register both recipients under this code. |
| `PUT` with an export | As with an account: the same two headers, the same receipt, plus the owner. |
| `PUT /retraction/server` or `PUT /retraction/campaign` | Revoke one recipient. |

The record is in [donation_without_account.json](api/examples/donation_without_account.json): the account's record plus `"owner":{"kind":"code"}`. The receipt in [donation_without_account_upload.json](api/examples/donation_without_account_upload.json) has the same `owner`.

| Status | Means |
|---|---|
| 400 | A bad ID, disclosure, header or export |
| 401 | The code is missing or isn't 32 lowercase hexadecimal characters |
| 404 | No record for this ID and code: a wrong code, an ID that belongs to an account, or an ID retired without a record. Enrollment, uploads and a fresh ID also answer 404 while the switch is off. |
| 408 | The upload took over 15 minutes |
| 409 | Enrollment: the ID is retired or taken. Upload: consent ended. |
| 413 | The archive is over 50 MiB, or its database over 150 MiB |
| 429 | This collection donated in the last seven days, or this address sent more than ten enrollments and uploads in an hour, or has an upload running |
| 503 | Too many uploads without an account are running, or the server can't store donations right now. Try again after `Retry-After` seconds when it is given |
| 507 | The space or the number of collections for donations without an account is used up |

Reading and retracting keep working after the operator switches donations without an account off, as long as `donations` is on.

**Signing in later.** The collection ID keeps its owner, so signing in never starts a second donation: reading that ID under the account answers 404, enrolling it 409, and its uploads 404. Ask the player whether to move the donation to the account. If they agree, send `PUT /api/donations/{user}/{id}/claim` with the account's bearer token, the code header and no body. It answers with the account's record and moves the file, the consent and the weekly limit. From then on the account decides and the code no longer works, so delete it. A retry answers the same record. 404 means the code doesn't own the ID, 409 that the account is being deleted. 403 means the account already donates 20 collections to this server; one withdrawn from the server doesn't count, and claiming one always works. The donation then stays with its code. Delete the code only after a 200; after any other answer, or none, keep it and retry later. If they decline, keep donating with the code.

The campaign needs no account either: it knows donors only by the collection ID. Everything above about its uploads, consent and the withdrawals feed applies unchanged.

## two-factor authentication

An account with a password can turn on two-factor authentication: a code from an authenticator app (TOTP, RFC 6238: SHA-1, 6 digits, 30-second steps, one step of drift either way) or one of ten single-use recovery codes. It is optional. It guards password sign-in and new device tokens: an app signing in with Google, GitHub or GitLab gives the code on the confirmation page, while signing in to the website with a provider relies on that provider's own second factor. Device tokens issued before it was turned on keep working.

**Sign-up.** `POST /api/accounts` `{"user", "password", "display", "device", "public", "terms"}` answers `201` with `user`, `display` and `token` (`sign_up.json`). `display`, `device`, `public` and `terms` are optional. `public` is the answer to "Public profile", which the sign-up form asks with the box unticked; without it the profile is private. `terms` is the version of the terms of use the player accepted, sent only to a server with `terms` (below); another version is a `409`. The website sends `X-Ankiquest-CSRF: 1` from its own origin and gets no token: the answer has only `user` and `display` and sets the `ankiquest_session` cookie, as signing in on the website does.

**Sign-in.** `POST /api/accounts/tokens` and `POST /auth/session` `{"user", "password"}` answer as before for an account without it. For an account with it, a right password without a code answers `401` with `{"error": "Enter the code from your authenticator app.", "second_factor": true}` (`sign_in_second_factor.json`). The client then asks for the code and sends the same request again with `"code"`: six digits, or a recovery code (case, spaces and dashes do not matter). A wrong or reused code answers `401` with `"second_factor": true` and `"error": "That code is not right."`. Each code works once. After five wrong codes in 15 minutes the account answers `429` with `"second_factor": true` for the rest of that time, from any address; the per-address limit on wrong passwords applies as well. A wrong password never says `second_factor`.

Send `code` only after the server asked for it. Clients that do not know `second_factor` show the `error` message.

**Settings.** With the device token or a member session:

| request | answers |
|---|---|
| `GET /api/two-factor/{user}` | `available` (an account with a password), `state` (`off`, `pending`, `on`), `recovery_codes_left` (`two_factor.json`) |
| `POST /api/two-factor/{user}` `{"action": "begin"}` | the status with `secret` (base32) and `otpauth_uri`; replaces a secret not confirmed yet (`two_factor_begin.json`) |
| `GET /api/two-factor/{user}/qr.svg` | the pending `otpauth_uri` as a QR code, `image/svg+xml`; `404` when nothing is pending |
| `POST /api/two-factor/{user}` `{"action": "enable", "password", "code"}` | the status with `recovery_codes`, shown this once; `code` must come from the pending secret (`two_factor_enable.json`) |
| `POST /api/two-factor/{user}` `{"action": "recovery_codes", "password", "code"}` | the status with ten new `recovery_codes`, replacing the old ones |
| `POST /api/two-factor/{user}` `{"action": "disable", "password", "code"}` | the status; `code` may be a recovery code (`two_factor_disable.json`) |

A wrong password answers `403` "That password is not right.", a wrong code `403` "That code is not right.", an account without a password `409`. The apps link to Settings on the website to set it up.

## browser identity

`POST /auth/session` still returns `204` with the `ankiquest_session` cookie. a valid `Authorization: Bearer <device-token>`, sent by an app that signed in, establishes that member's session. browser JSON `{ "user", "password", "code"? }` signs a member in with their password; `{ "password": "..." }` alone accepts only the shared site password, never a device token, and requires `X-Ankiquest-CSRF: 1`. a shared-password session can read shared pages but has no personal permissions.

the cookie is HttpOnly, SameSite=Lax, scoped to `/`, and Secure when the configured public URL uses HTTPS. sessions expire after seven days, rotate on sign-in, are revoked by logout or by signing their device out (see `docs/server.md`, passwords and devices), and disappear when the server restarts. tokens never appear in status responses.

`GET /auth/status` returns:

```json
{
  "private_site": true,
  "authenticated": true,
  "member": { "user": "alice", "display": "Alice" }
}
```

`member` is `null` for a master session, an ambiguous token, or no valid member credential. personal endpoints authorize only the URL's owner, through either their existing bearer token or their member cookie. an explicit invalid or different-member Authorization header never falls back to a cookie. shared viewing and owner permission are separate, including when the server runs in public mode.

all cookie-authenticated mutations require `X-Ankiquest-CSRF: 1`. when origin is present it must match the configured site's origin. the custom header also prevents a cross-site form submission when Origin is absent; the server does not enable cross-origin credentialed requests. native bearer mutations do not require a CSRF header. `/auth/logout` retains its explicit header/origin check. clients must clear personal snapshots and pending actions on logout/account change and scope caches to server plus member plus credential.

## durable activity

`GET /api/activity/{user}` accepts optional `days=90` (default) or `days=30`, `limit=100` (default, 1–200), and `before=<positive notification ID>`. Filter with `category=needs_action|messages|challenges|deck_completions|study_updates` and/or `unread_only=true`; omit both for all activity. it returns newest IDs first:

```json
{
  "items": [{
    "id": 42,
    "title": "Challenge invitation",
    "body": "alice invited you to Study together.",
    "day": 20718,
    "created_at": 1790000000,
    "sender": "alice",
    "replied": false,
    "kind": "challenge_invite",
    "read_at": null,
    "challenge_id": 8,
    "route": "/community#challenge-8",
    "action_required": true
  }],
  "unread_count": 1,
  "action_count": 1,
  "retention_days": 90,
  "window_days": 90,
  "next_before": null
}
```

both timestamp fields are Unix **seconds**; challenge `start_at` and `end_at` retain their existing Unix **milliseconds** convention. Non-challenge rows have null `challenge_id` and `route`. existing rows acquire null `read_at` and are unread. activity preserves historical reminder text, including reminders that are no longer timely; it is not a source for replaying old system notifications.

`topic` is present only when the server knows what a row is about, so clients can pick matching art. Celebrations and game events carry the first part of their event key: `achievement`, `level`, `streak`, `record`, `conquered`, `secured`, `goal` or `companion`; a grouped "N new unlocks" row has one only when all of its events share it. A weekly recap carries `place:N` when the player was ranked. Both personal inbox endpoints include it. A `reminder_weekly_recap` body has one sentence a line (reviews and XP, place, friends, change from the previous week, best day, daily wins, streak); show it with its line breaks, or join the lines with spaces where only one line fits. Recaps written before this came as one line.

`moment` is present only when a row is about a win: the player's own celebration, a friend's cheer (`reaction`) for one of the player's wins, or, on a friend's `share` row, that friend's win. It is that win's stable event key, the same key the moment was recorded under, such as `conquered:1793183400000`, `level:4`, `streak:20000:30`, `goal:20012` or `record:day:20000`. A conquered card's key is `conquered:` followed by the `at` the upload response returned for it in `conquests[]`, so a client that already showed that moment can recognise its `celebration` row and not show it twice; check `kind` too, since a cheer for the same win carries the same key. Grouped "N new unlocks" rows and rows not about a win have no `moment`. Unlike `win`, a server id the client cannot know beforehand, the key can be matched against what the client already saw.

`quiet: true` marks a row the server keeps in the inbox without pushing it. Clients normally list it and update a badge without a system notification, tooltip or sound. The daily `secured:{day}` cue is an exception in Android and desktop: it may join the once-per-day post-study card, deduped against the same local streak cue. Desktop's local goal-celebration setting can suppress that card. This does not change server push delivery.

Own moments wait until studying stops and survive an account switch without replaying dismissed keys. Clients check `kind` as well as `moment` and fold the session recap into the same card. Their topic priority is secured, streak, level, rank, achievement, record, leech, conquered, goal, quest, then session; newer moments come first within a priority. Quiet rows other than the daily secured cue only add to the badge.

counts cover all items within the selected window, independently of pagination, push state, and any Android delivery cursor. `unread_count` counts rows with no read timestamp. `action_count` counts still-pending challenge invitations whose challenge is neither cancelled nor past its deadline, and unanswered group invitations. reading an invitation does not accept it. a 30-day view counts its own 30-day window; use the default 90-day view for the full retained inbox. follow `next_before` until null to load more.

`attention` contains up to three still-pending invitations independently of the displayed page, so the all-activity view can show them first. `latest_id` is the newest retained inbox ID in the window, independent of filters and pagination; use it as the cutoff for marking everything currently known read. Neither field is a cursor for announcing historical reminders.

`POST /api/activity/{user}/read` accepts `{ "ids": [42, 43] }` and returns `204`. at most 200 positive IDs per request; clients mark larger selections in batches. For "Mark all read", send `{ "through": 43 }` with the latest ID the server returned: this marks retained inbox rows up to that ID, including older pages, and leaves later arrivals unread. duplicate IDs/retries are safe and preserve the first read timestamp. unknown, expired, push-only, and other members' IDs have no effect. the caller must own `{user}`. read state survives restart and changes neither push acknowledgement nor legacy delivery state.

the server physically retains notifications for 90 days; history already deleted by an older server cannot be reconstructed. the legacy `GET /api/notifications/{user}` remains an oldest-first array of up to 500 notifications from the last seven days, with its existing reminder delivery checks. it gains the four fields `read_at`, `challenge_id`, `route`, and `action_required`; old clients can ignore them. push delivery eligibility also stays seven days. Push-only game events remain excluded from both personal inbox endpoints. new clients can fall back to the legacy endpoint after an Activity `404`, with no inferred unread badge.

## Reporting an item

A server with the endpoints below names `reports` in its capabilities. Clients show reporting only then.

`POST /api/reports/{user}` accepts an authenticated account's selection, such as `{"source":{"notification":42},"reason":"spam"}`. Use exactly one source, a notification ID, a group ID (`{"group":7}`) or a profile username (`{"profile":"bob"}`). Reasons are `spam`, `harassment` and `other`. The client sends no sender, evidence, file or comment. Browser sessions need the usual same-origin and CSRF checks.

The server checks access again when it reads the selected message, reply, pending invitation, group name or profile display name. An inaccessible or missing item gives `404`. Success returns only `{"receipt":"…"}` with 64 lowercase hexadecimal digits. Repeating a submission for the same accessible source and target returns the existing receipt while it is retained. The server allows ten new reports per account per 24-hour window, then returns `429`.

Only the reporter receives the receipt and submission time in their data export. The same account can request `GET /api/reports/{user}` to withdraw later. The response is `{"reports":[{"receipt":"…","submitted":1800000000000}]}`, newest first, with submission times in Unix milliseconds. It includes unexpired reports even after the source disappears. It contains no reason, source, target or moderation status. An empty list is `{"reports":[]}`.

`DELETE /api/reports/{user}/{receipt}` removes their report and gives the same `204` for an unknown receipt. The server also clears the text from SQLite's write-ahead log. Deleting either account also removes the report. Access expires at the earlier of 30 days after first resolution or 90 days after submission. Reporting never mutes a player or applies an automatic penalty.

Clients offer withdrawal in the success dialog and later under **Your reports** in settings. Closing the dialog or changing accounts discards local receipts. The server keeps the report until withdrawal, account deletion or expiry. [Database backups](install.md#back-up-and-restore) omit the reports and their submission counters. Recovery loses open reports and resets the allowance.

## challenge lifecycle

new event kinds are `challenge_invite`, `challenge_accepted`, and `challenge_complete`. the stable ID and relative route above are attached to each event. only selected recipients receive invitations, only the creator receives acceptance events, and only accepted members receive completion events. no challenge creation broadcasts to unrelated members. creation/membership changes, event deduplication, and notification insertion commit or roll back together. completion is reconciled after uploads, in the regular server poll, and before personal challenge/inbox reads; completion notices are deduplicated across retries and restarts. progress continues to use only reviews after joining and before the original deadline; observed study counts too (see observed study below). a completion notice records that the goal was observed complete; later review undo or member departure can still alter live progress under the existing rules.

`POST /api/community/challenges/{user}` accepts optional `request_id`, an 8–128 character string of ASCII letters, numbers, hyphens, and underscores. new clients generate a fresh UUID for each deliberate creation and reuse it only when retrying that creation. a repeated key with the same normalized title, kind, cooperative flag, target, duration, and recipient set returns the existing challenge list without another challenge or event. reusing it with different data returns `400`. keys are scoped to the creator. older clients may omit the key and retain their original create behavior.

repeated successful accept, decline, leave, and creator cancel operations are idempotent. accept retries never reset `joined_at`. accepting or declining an invitation also marks that invitation read. acting as a nonmember is forbidden; all challenge endpoints still require the URL owner's credential. clients should reload challenge details before presenting available actions, since Activity can outlive an invitation, membership, or the challenge deadline.

### the community page

`/community` opens on **Friends**: invitations first, then current goals, with past goals folded away. a new goal opens in a dialog that suggests three study days per person over seven days. **Activity** lists the inbox above, **History** the overview, calendar, trophies, records and year review, and **Reminders** the reminder preferences. a personal target asks each accepted member to reach it alone; a shared total adds up the accepted members' study. only study after accepting counts, and streak freezes are not study days.

apps can link straight to a view. every route also works with `?embed=1` before the hash:

| destination | route |
|---|---|
| friends and invitations | `/community#challenges` |
| one goal | `/community#challenge-<id>` |
| activity | `/community#activity` |
| reminder preferences | `/community#reminders` |
| history overview | `/community#overview` |
| calendar, trophies, records, year review | `/community#calendar`, `#trophies`, `#records`, `#year` |
| player profile | `/week#<user>` |

an unknown view opens Friends. a goal the player cannot see, or one that no longer exists, shows a message instead of another player's data. `tests/mobile_web.test.ts` (part of `npm run test:web`) checks these routes, the member session and the goal and Activity flows in a browser against a built server.

### friend goals for apps

`GET /api/community/challenges/{user}` answers `{ "challenges", "recipients", "weekly_suggestion" }`, newest goal first. `challenges` holds every open goal the player is invited to or has joined, and the latest 100 that are over; a goal the player declined or left is not listed. each goal has `id`, `title`, `kind` (`study_days` or `reviews`), `cooperative`, `creator`, `start_at` and `end_at` (Unix milliseconds), `target`, `progress` (the members' sum), `status`, `weekly`, `started`, `start_when_ready`, and `members`, each with `user`, `display`, `status` (`invited`, `accepted`, `declined` or `left`) and `progress`. a goal's `status` is `active`, `upcoming`, `waiting` (not `started`: it starts once everyone accepts), `complete` (reached, still open until `end_at`), `ended`, `cancelled` (ended early by its creator) or `declined` (a goal waiting for everyone that an invitee declined). an invitation is a goal whose member entry for the player is `invited`. a cooperative goal counts `progress` against `target`, an individual one each accepted member's own. `recipients` are the people the player can invite, as `{ "user", "display" }`. `weekly_suggestion` is null or this week's suggested friend: `week_start`, `expires_at`, `friend`, `target`, `duration_days`, `dismissed` and `challenge_id`, the goal its invitation created.

`POST /api/community/challenges/{user}` creates a goal from `{ "title", "kind", "cooperative", "target", "duration_days", "recipients", "start_when_ready", "request_id" }`: 1–80 characters, 1–31 days, a target of 1 to 100,000 (a study-day target at most the days the participants have), and 1–30 different recipients from `recipients`. `POST /api/community/challenges/{user}/{id}` takes `{ "action" }`: `accept` or `decline` for an invitation, `leave` for a joined goal someone else created, `cancel` for the creator. `POST /api/community/challenges/{user}/weekly` takes `{ "week_start", "action": "invite" | "dismiss" }` for the weekly suggestion. all three answer the same object as the `GET`, so a client redraws from the answer. a refusal is `400` with `{ "error" }` to show, `403` for a goal the player is not part of and `404` for one that does not exist. examples: `challenges.json`, `challenge_create.json` and `challenge_action.json` in [api/examples](api/examples/README.md).

### terms of use

A server whose operator switched `terms` on shows its terms of use at `/terms` and names `terms` in its capabilities. `GET /api/terms/{user}` answers `{ "version", "accepted" }`: the current version and whether this player accepted it. `POST /api/terms/{user}` `{ "version" }` records that they accepted the version they read, and answers the same object, or `409` when it is not the current one. A client asks a new player at sign-up, before the account exists, and an existing player once per version. Until a player accepts, the server answers `403` with `{ "error", "terms" }` (`terms_required.json`), `terms` being the version to accept, to whatever would send or show something to others: messages, replies, nudges, reactions, shares, goals, weekly invitations, told and labelled conquests, deck copies, companion packs, pictures, names, friend requests, joining, creating, renaming and inviting to groups, and making the profile public. Studying, settings, muting, blocking, leaving, removing and withdrawing stay open. A deck finished before accepting is stored but announced to nobody, also not afterwards. Clients then show the question again; a player whose client can't ask accepts at `/terms` on the website. `/auth/status` has the version as `terms` and, for a signed-in player, `terms_accepted`. examples: `terms.json`, `terms_accept.json` and `terms_required.json` in [api/examples](api/examples/README.md).

### friends and groups for apps

`GET /api/social/{user}` answers `{ "friends", "incoming", "outgoing", "muted", "groups", "public" }`, and `invitations` and `blocked` when the player has any. `friends`, `incoming` (requests waiting for the player), `outgoing` (the player's requests waiting for an answer), `muted` and `blocked` are people as `{ "user", "display" }`, by display name. each group has `id`, `name`, `owner` (whether the player owns it), `invite` (its invite code, only for the owner, otherwise null), `members` and, for the owner and only when there are some, `invited`: players invited who have not joined, including those who declined, until their invitation expires. `invitations` lists the groups the player is invited to, newest first, each as `{ "group", "name", "members" (the member count), "from" }` with `from` a person; invitations from people the player muted are left out. Anyone may open a public profile, which appears on the global board unless its player opts out. New profiles are private until the player makes them public: at sign-up (`"public": true` in `POST /api/accounts`) or later with `visibility`. Accounts created while profiles were public by default and whose player never chose stay public; players from before accounts (configured and sync-folder players) who never chose are public too. Players with private profiles can opt in to the global leaderboard. a conquest's `label` reaches viewers outside the player's friends and groups only when the player made the profile public themselves (or is a configured player who never chose), since labels written while profiles were public by default were meant for friends. a group's invite link is `/join/{invite}` on the server's site.

`POST /api/social/{user}` takes one `{ "action", ... }` and answers the same object as the `GET`, so a client redraws from the answer:

| action | fields | |
|---|---|---|
| `befriend` | `user` | sends a request, or accepts one from that player |
| `unfriend` | `user` | removes a friend, declines their request or withdraws the player's own |
| `mute`, `unmute` | `user` | see above |
| `block`, `unblock` | `user` | blocks a player both ways (see [community.md](community.md)). Unblocking restores no friendship, request or invitation |
| `create_group` | `name` | 1–40 characters; the player owns the new group |
| `rename_group` | `group`, `name` | owner only |
| `new_invite` | `group` | owner only; the old code stops working |
| `join` | `invite` | the code from a `/join/{invite}` link; joining again is fine. Answers an invitation to that group too |
| `invite` | `group`, `user` | owner only, since only the owner holds the invite link; the player must exist, not be a member and have a profile the owner can see. Inviting again while the invitation waits, or before a declined one expires, changes nothing |
| `accept_invite` | `group` | joins a group the player is invited to, within the same limits as `join` |
| `decline_invite` | `group` | the invitation leaves the player's `invitations` and stops needing an answer; declining again is fine. The owner is not told: it stays in their `invited` until it expires, and re-inviting does nothing until then |
| `leave` | `group` | the longest-standing member inherits an owner's group; an empty group is deleted |
| `remove` | `group`, `member` | owner only, not themselves |
| `visibility` | `public` | |

a refusal has `{ "error" }` to show: `400` for a group name, `403` for an owner action by someone else, `404` for an unknown player or invite, `404` for an invitation that does not exist any more, `409` when the player is in 20 groups, a group has 200 members, 50 requests or 50 invitations to one group wait, 500 people are muted or blocked, a friend request goes to someone the player blocked, or an invited player is already a member. `GET /api/invites/{code}` needs no credential and answers `{ "name", "members" }` (the member count) to show before joining, or `404`. examples: `social.json`, `group_create.json`, `invite.json`, `social_change.json`, `group_invite.json`, `social_invitation.json` and `group_invite_accept.json` in [api/examples](api/examples/README.md). friend requests and group joins send no notifications yet.

An invitation puts a `group_invite` row in the invitee's activity, in the `messages` category, with `sender` (the owner) and `group` (the group's id). Its `action_required` is true, and it counts in `action_count` and `attention`, until the player accepts, declines or joins by link, which also marks it read, or until the group is deleted. Only the row of the current invitation can need an answer; rows of earlier invitations to the same group stay answered. An invitation lasts as long as its row (90 days) from when it was sent, declined or not; once it expires, the owner can invite the player again, which adds a new row. When the invitee muted the owner, the invitation is kept, so the owner sees no difference, but the invitee gets no row and it is not in their `invitations`. Apps without `group_invites` share the `/join/{invite}` link instead.

### messages between friends

`POST /api/messages/{user}` sends a friend a message: `{ "to": "<user>", "message": "<text>" }`, answered with `{ "sent_to": "<display name>" }`. The text is trimmed and is 1 to 200 bytes on one line, the same rule as replies. It reaches the friend's activity as a `message` row, in the `messages` category, with `sender` and the title `💬 <display name>`, is pushed like other rows, and shows in the sender's `GET /api/activity/{user}/sent`. Messages cannot be edited or taken back. Errors: `400` for the text, `401` for someone else's `{user}`, `403` when `to` is not a friend (an accepted friendship; group mates and strangers cannot be messaged), `404` for an unknown player or the player themselves, `429` after 30 messages in 24 hours from one sender. When the recipient muted the sender, the message is not delivered or pushed, but it is stored for the sender: it shows in their sent list (never read) and counts toward the 30, so the sender sees nothing different. Example: `message.json`; `activity_messages.json` shows a message and an invitation in the recipient's activity.

The recipient answers any row with a `sender` with `POST /api/reply/{user}` `{ "notification": <id>, "message": "<text>" }`, answered with `{ "sent_to" }`, once per row: `404` once it is answered or when there is nobody to answer. The answer arrives as a `reply` row with `reply_to` (the row it answers) and can be answered in turn. A reply to a player who muted the replier is not delivered, but it shows in the replier's sent list like any other.

## sharing a win

`POST /api/share/{user}` passes a win on to everyone in the player's circle. The body is either `{ "notification": 42 }`, one of the player's own `celebration`, `challenge_complete` or `reminder_weekly_recap` rows, or `{ "place": 2 }`, the player's current place (1 to 3) on this week's board. It answers `{ "recipients": n }`, the friends who got it now.

the same endpoint sends any moment that is a win to chosen friends and groups with a note: `{ "moment": { "win" | "key" | "notification" | "conquest": … }, "to": "circle" | { "friends": [...], "groups": [...] }, "note"? }` answers `{ "recipients", "link", "win", "undo_until" }`, and `DELETE /api/share/{user}/{win}` takes it back for a day; with `?until={undo_until}` only that send (see [sharing.md](sharing.md)). examples: `share_moment.json`, `share_moment_group.json`, `share_undo.json` and `share_undo_send.json`.

Conquest shares and `/api/conquests/{user}/{at}/tell` recognize each other's deliveries:
one friend gets one copy, whichever action sends first. Each Undo still owns only that
action's messages; a read, cheered or answered copy prevents sending it again through
the other action. Existing request and response shapes are unchanged.

With `share_place`, `{ "moment": { "place": 1 }, "to": { "friends": ["cerro"] } }`
shares a verified current top-three weekly place through the same picker API, including notes
and per-send Undo. The rank must still match the circle's board and have positive XP (`409`
otherwise; `400` outside 1–3). The first explicit share keeps a daily snapshot, without
automatic sending. Legacy `{ "place": 1 }` requests share that delivery path and retain their
response shape; existing legacy deliveries still prevent duplicates. Example: `share_place.json`.

With `share_notification`, `moment: { "notification": id }` also saves older owned celebration,
challenge-completion and weekly-recap rows that have no win. Their original date, day, topic and
words are retained. Other people's rows, messages and push-only rows remain `404`.
Its saved win has kind `moment` and policy `private`. The legacy `{ "notification": id }`
request still shares a private quote without creating a public link; the explicit picker keeps
the normal non-deck win link behavior.

With `share_deck_moment`, `moment: { "deck": { "id": "7", "name": "My Japanese" } }` saves an
explicit completion once per deck and Anki day with the chosen name. It changes no automatic
deck setting. Its win has kind `deck`, policy `private` and `link: null`; deck names never get a
public card page. Direct `to: "link"` requests for deck wins return `404`. Both references support chosen friends/groups, private notes, authenticated owner pictures and per-send
Undo, and recognize legacy deliveries to prevent duplicates. Deck-alert opt-outs still apply.
Both manual kinds stay out of `/api/sharing` and cannot be set to automatic sharing.
Examples: `share_notification.json` and `share_deck_moment.json`.

friends receive a `share` row from the player, with the title and body quoted in the player's own words ("I reached level 4 with 900 XP." rather than "You reached…") and the same `topic` (`place:N` for a place), so it shows the same art and can be replied to.

wins, the daily goal (`/api/goal/{user}`), sharing policies (`/api/sharing/{user}`), `{ "win": id, "to": "friends" | "link" }` shares, `GET /api/wins/{user}`, `DELETE /api/wins/{user}/{id}/link`, automatic digests and `POST /api/react/{user}` are described in [sharing.md](sharing.md). Inbox rows may carry `win` (the win they are about), `share_title` and `share_body` (on the player's own shareable rows, what sharing it tells others, when that differs from `title` and `body`; clients share these and fall back to `title` and `body`), `image` (a friend's shared card), `note` (what the friend wrote with a moment they sent by hand) and `reacted: true` (you cheered it); the sender of a cheer gets a replyable `reaction` row. Each win reaches each friend once; friends who muted the player are skipped. Unknown or unshareable notifications are `404`, a place the player doesn't hold is `409`, and anything else is `400`.

## seeing other players: upload first

As on Anki Leaderboard, a player sees other players' study only after uploading their own. The server opens it once it holds at least one of the player's reviews, ever: an upload without reviews (a sync of an empty collection, or decks only) does not count. There is no time window. A visitor who is not signed in sees no one's study. A shared-password session of a private site counts as having uploaded. Pages a player published on purpose, the `/w/` links of shared wins, stay public.

Until then the answers keep their shape and leave the others out:

- `GET /api/leaderboard` (every scope) and `GET /api/records` list only the caller, once they have reviews, so a fresh account gets `[]` (`leaderboard_locked.json`). `POST /api/rank/{user}` orders only the caller and reports no change.
- `GET /api/profile/{other}`, `POST /api/preview/{other}` and `GET /api/conquests/{other}/{at}` are `404`, as for a profile the caller may not see.
- `GET /api/activity/{user}` and `GET /api/notifications/{user}` leave out what reports another player's study (`share`, `completion` and `conquest` rows). Messages, nudges, reactions and challenge rows stay. They appear once the player has uploaded, if still within the window. The activity answer has `"locked": "upload_first"` (`activity_locked.json`).
- `GET /api/community/challenges/{user}` gives other members' `progress` as 0 and each goal's `progress` as the caller's own, with `"locked": "upload_first"`.
- `GET /api/community` empties `players`, `awards`, `records`, `head_to_head`, the `winner_history` lists and every period's `standings` and `winners`, with `"locked"`. `GET /api/winners` empties its lists the same way.

Every answer of those paths, and of `POST /api/reviews/{user}`, carries the header `X-Ankiquest-Locked` while the caller is locked: `upload_first` for a signed-in player, `sign_in` for a visitor. The header is absent otherwise, so the answer to the first upload with a review already leaves it out. Clients show "Study and sync once to see how others are doing." while it is `upload_first`. Older clients read the same shapes and show an empty board.

## leaderboards and profiles

the app's native leaderboard and player profiles read the same JSON as the website's `/`, `/hour` … `/all` and `/week#<user>` pages.

`GET /api/leaderboard?period=hour|day|week|month|year|all` answers the players the viewer may see, ordered by `xp` in that period, then `xp_total`, then `user`. Players without XP in that period are left out, on every board; the viewer's own row always stays. Without `period`, only players without any XP are left out, so that a client can order the answer by its `periods`. An unknown or missing `period` is `week`. Full rows have `user`, `display`, `level`, `xp` for the requested period, `xp_source` (`exact`, or `observed` when that XP includes answers observed without the review log, see observed study below), `period`, `periods` for every period, `xp_total`, `week_xp`, `streak`, `streak_state` and today's `today_reviews`, `today_minutes` and `streak_minutes`, valid until `day_ends_at` in milliseconds. A streak minimum of 0 means any review counts. While the player's Sunday is still running after the board switched weeks, `closing_xp` gives the XP still counting toward the week the board has just left; while their Monday has begun before the switch, `next_xp` gives the XP already counting toward the week the board switches to next. See `closing_week` and `next_week` below. Use `scope` to choose a board.

- `friends` (or `circle`): the viewer, their friends and the members of their groups. Members get this board when they omit `scope`. Shared-password sessions get their full community standings without the global cap. Signed-out visitors get `[]` (see seeing other players, above).
- `group` with `group=<id>` (or `group:<id>`, as on the website's board picker): the members of that group only. a group the viewer is not in, or that does not exist, is `403`; `scope=group` without a numeric `group` is `400`.
- `global`: the global leaderboard, see below.

anything else is `400`. rows come only for players who have synced reviews.

### the global leaderboard

`GET /api/leaderboard?scope=global&period=…` ranks every public profile (see `GET /api/social/{user}` for who has one) except players who turned the global leaderboard off, plus, for signed-in viewers, private profiles that turned it on. a viewer who is not signed in sees no one. players the viewer muted are left out; muting stays one way, so a player who muted the viewer still sees the viewer and is still seen. the board lists the first 100 places, plus the viewer's own row when it is further down, and every row has `rank`, its place from 1 among everyone on that board. ranks are unique even for equal XP (the order is the one above).

the viewer's own row is always there once they have synced reviews, listed or not. it carries `"me": true` and `shown`: whether other players see it on this board. with `"shown": false` the app can say "you, not shown to others". other rows have neither field.

Rows for the viewer, their friends and their group mates match the circle board. For everyone outside that circle, the global board returns only `rank`, `user`, `display`, `level`, `xp` for the requested period, `xp_source`, `period` and `streak`. Apps use `user` to fetch the profile picture at `GET /api/avatar/{user}` and to mute a player with `POST /api/social/{user}` and `{"action": "mute", "user": "<user>"}`. Muting takes that player off the viewer's global board. Public profiles remain readable at `GET /api/profile/{user}`, including their study counts, by players who have uploaded a review. A private player's opt-in applies to the global leaderboard. Strangers still get `404` from their profile, and the opt-in does not list them in records or `POST /api/rank`.

When the [capabilities response](api/examples/capabilities.json) includes `known_leaderboard`, signed-in players can request `GET /api/leaderboard?scope=known&period=week` for Everyone you know. It returns the Global row format and adds friends and group mates once. Turning off Global hides you from strangers. Accepted friends and group mates can still see you on Everyone you know. Muted players take no place. As on Global, the viewer can see their own private result and hidden rows leave gaps. A request without a member returns 401. The scope does not change Global, Friends, groups, records or the weekly recap. Recap rank and daily wins still refer to Global. Clients without this capability keep their current choices.

Signed-in players can hide a stranger's row just for themselves. `GET /api/leaderboard/hidden/{viewer}` returns the viewer's hidden players as `{user, display}`. A player no longer visible on Global uses their username as the display label. `POST` to the same path with `{"action": "hide", "user": "<user>"}` or `{"action": "unhide", "user": "<user>"}` returns the updated list (see `leaderboard_hide.json`). Both requests must be signed in as `{viewer}`. Hiding an ineligible player returns `404`, hiding yourself returns `400`, and the limit of 500 hidden players returns `409`. Both actions are safe to repeat. The choice is private, leaves rank and XP intact, and applies to both ranked boards across all periods. Global records also omit the viewer's hidden and muted players, and continue to exclude private opt-ins. It doesn't mute anyone or change the Friends or Group boards.

the switch is `global_leaderboard` in the player's settings, beside `nudges` and `celebrations`: `GET /api/decks/{user}` answers whether the player is listed, which until they choose is whether their profile is public (false for accounts created since new profiles became private, unless they chose a public one at sign-up), and `POST /api/decks/{user}` with `{"decks": [], "global_leaderboard": false}` (or `true`) stores the choice and keeps everything else, answering the same settings. an explicit choice wins over the profile: `false` takes a public profile off the global board, `true` lists a private one there as a stranger. servers before this default had the switch off until turned on, and kept a public profile on the board either way. examples: `leaderboard_global.json` (a viewer whose stranger row is Ana), `leaderboard_global_hidden.json` (Ana after making her profile private, before turning the global leaderboard on: her row with `"shown": false`) and `global_leaderboard_on.json` (the settings answer after turning it on).

`GET /api/week` answers `{ "ends_at", "starts_at", "timezone" }`: when the week the board shows began and when the board switches to the next one (ms). By default the board switches at Monday 12:00 UTC, which is Monday 00:00 in UTC-12. The hour is server configuration (`week_rollover_hour`), so read `ends_at` rather than assuming one.

The desktop Today board and native leaderboard request the selected scope and period from the server. They preserve its rank gaps after hiding, show the top five plus the player's own row on Today, and show all returned rows in the native window. Scope and period are kept per account and follow a verified server-address move. Avatars load in the background for visible rows, with initials while waiting; their authenticated PNG reads stay in memory and cannot redirect credentials. A stranger's **Hide for me** action is private and reversible in **Hidden players**. Records use the same selected scope. See the [Today board](https://github.com/AnkiQuest/AnkiQuest-Desktop/blob/master/docs/screenshots/desktop-boards-light.png) and [native window](https://github.com/AnkiQuest/AnkiQuest-Desktop/blob/master/docs/screenshots/desktop-board-window.png).

`GET /api/profile/{user}` answers the player's level, XP, `periods`, `xp_sources` (`exact` or `observed` for each period, as `xp_source` on boards), `records`, streak and `streak_state`, streak freezes (`stored_freezes`, `freezes_enabled`, `freeze_earned_today`), `today`, `lifetime`, daily `quests`, `achievements`, `heatmap` and `conquests`. Only the owner's own profile has `goal`. An Anki day counts toward the week of its own date on the player's clock, and `week_xp` is the XP of the week the board shows. `periods.month` and `periods.year` are the month and year of the player's current day. At most one of two fields says when the current day counts toward another week. `closing_week: { "xp", "ends_at" }` is there while the player's Sunday is still running after the board switched (UTC-12 with a 04:00 rollover, until Monday 16:00 UTC): `xp` is what counts toward the week the board has just left, today's included, and `ends_at` (ms) is when it closes for them, the start of their own Monday. Clients show it as "Last week still counting" and drop it once `ends_at` has passed. `next_week: { "xp", "starts_at" }` is there while the player's Monday has begun before the board switched (Berlin on Monday morning): `xp` is what already counts toward the next week, today's included, and `starts_at` (ms) is when the board switches to it. Clients show it as "Next week already counting" and drop it once `starts_at` has passed. A player the viewer may not see is `404`, the same as an unknown one. The owner's recent wins are `GET /api/wins/{user}` (see [sharing.md](sharing.md)).

### day verdicts

The server is the only judge of a day. `streak_state` is today's verdict for the streak: `studied` (today already counts), `unverified` (today counts on observed answers whose review time is not known, short of the minimum; see observed study below), `protected` (a freeze kept yesterday, or moving the clock east stepped over it, and today has not counted yet) or `pending` (today has not counted yet). `today` has `starts_at` (when today began, ms), `reviews`, `observed` (of `reviews`, those observed without the review log), `time_ms` (exact review time; `minutes` rounds it down), `minutes` and `streak_minutes` (the minutes today needs; 0 when any review counts), all valid until `day_ends_at`. Each `heatmap` cell has `date`, `reviews`, `observed`, `minutes`, `streak_minutes` (what that day needed), `xp`, `frozen` and `state`:

| `state` | meaning |
| --- | --- |
| `met` | the day reached the streak minimum and counts toward the streak |
| `unverified` | reviews short of the minimum, some of them observed without the review log, so their time is not known; the day counts toward the streak |
| `short` | reviews short of the minimum; today stays `short` until it is met or ends |
| `frozen` | a freeze kept the streak through the day, reviewed or not, or moving the clock east stepped over it |
| `skipped` | the player's rest day, or a day that moving the clock east stepped over; it keeps the streak like a frozen day, without a freeze |
| `none` | no reviews, and nothing kept the streak |

`frozen` is true for both `frozen` and `skipped`. Clients colour and word days by `state`; a day with reviews is not a study day for the streak unless it is `met` or `unverified`. The study history (`GET /api/study/{user}`) has the same `state`, `observed` and `streak_minutes` on each day. Clients that predate `unverified` show such a day without a verdict; only players with observed study have them.

A client may judge one thing itself: today, with reviews it holds but has not uploaded yet, so that it can show progress right after answering offline. It does so only the server's way, and shows the result as waiting for upload until the server confirms it:

- a profile whose `day_ends_at` has passed says nothing about today: show today as unknown;
- unsent reviews are those with an id after `last_review_id`; of them, only ids from `today.starts_at` up to `day_ends_at` count toward today, each with its revlog time, uncapped beyond what Anki records;
- unsent observed answers (AnkiQuest Lite) have no time; they count toward today's reviews and `observed`, whatever their id;
- today is met exactly when `streak_state` is `studied`, or when there is at least one review and `today.time_ms` plus the unsent reviews' time reaches `today.streak_minutes` minutes; today is met unverified when it is not met exactly but `streak_state` is `unverified` or `today.observed` plus the unsent observed answers is above 0. Either way today counts, and the state becomes `studied` or `unverified`;
- the streak is `streak` plus one when today becomes met and `streak_state` was neither `studied` nor `unverified`; otherwise `streak`, and while not met the state stays `streak_state`. An unsent review from an earlier day can change that day's verdict, so the streak and, while today is not met, its state are then unknown until the upload lands.
- the day's words (`label` in the fixture) are `studied` when today is met exactly; `unverified` when it is met unverified; `unknown` when an unsent review from an earlier day leaves today open; `short` when today has reviews, even while `streak_state` is `protected`; `protected` when it is `protected` with no reviews today; otherwise `pending`. A protected streak with reviews today is short, not unstudied.

`tests/fixtures/day_verdicts.json` holds cases worked out by the server (`src/day_verdicts.rs`); clients test their copy of the rule against it.

The desktop Today panel uses this same verdict for its streak pill, companion mood, warning and own leaderboard row. A locally met day says “Syncing” until the server confirms it; an expired day hides the old streak and daily XP. Session cards and the review heatmap name the server's historical states explicitly, including the difference between a frozen and a skipped day. A session without a known server day stays unknown instead of treating its review count as proof that the minimum was met.

## observed study (AnkiQuest Lite)

AnkiQuest Lite reads stock AnkiDroid through its content provider, which has no review log: it sees each card's state and Anki's `prop:rated` searches, never how long an answer took. It uploads what it read.

`POST /api/observations/{user}`, signed in as `{user}`:

```json
{ "clock": { "offset_west_min": -60, "rollover_hour": 4 }, "read_at_ms": 1793182800000,
  "cards": [{ "cid": 1700000000001, "reps": 5, "type": 2, "interval": 21, "last_review_time_secs": 1793183100 }],
  "days": [{ "day": 20754, "cards": 3 }], "silent": false }
```

- `cards`: the state of cards answered recently (`rated:1`, or `rated:2` around the rollover), as the provider's `cards` URI gives it on AnkiDroid 2.24 and later: `reps`, `type` (0 new, 1 learning, 2 review, 3 relearning), `interval` and `last_review_time_secs` (null when the card has none). `read_at_ms` is when the client read them. At most 5000 cards.
- `days`: for each Anki day the client counted, the distinct cards `prop:rated=-N` found (`cards:` search on 2.24+, `notes` otherwise). `day` is the study day number (`study_day` in `clients.json`). A later upload for the same day replaces the count. At most 400 days, none after tomorrow; send history once as backfill, then today.
- `clock` and `silent` are as for `POST /api/reviews/{user}`.

The server keeps the last state of each card and works out the answers since, by the rule in `tests/fixtures/observed_reviews.json` (`snapshots`): the first state of a card counts its last answer; more `reps` count that many answers (at most 50), the last at `last_review_time_secs`, the earlier ones only when the previous state was read on the same Anki day; fewer `reps` undo the newest answers; a card reset to new counts nothing; more `reps` without a later `last_review_time_secs` count nothing (the day's count covers them). Sending the same state again counts nothing, so a retry is safe. A day's count adds the cards on that day nothing else covers.

Observed answers are stored apart from review rows. They earn the base XP of their kind (6 learning or relearning, 10 review, 5 more from a 21-day interval), without combo, and cards a day's count adds earn the learning rate. When review rows (fork app, desktop add-on, `sync_base`) arrive for a card on a day, they replace every observed answer to that card on that day (`merge` in the fixture), so nothing is counted twice. Observed answers have no duration: with a streak minimum above 0, a day with observed answers that the exact review time does not meet is `unverified`, and counts. They never change `last_review_id`.

The answer is the same as an upload's (profile, `announced`, `feedback`), plus `observed`: `answered`, `undone`, `reset` and `undated`, counted over the upload's cards. `400` for a bad clock, a `read_at_ms` more than five minutes ahead of the server, a card answered after it was read or a day after tomorrow; `413` above the limits; `422` for an unknown card `type`. Examples: `observations.json` and `leaderboard_observed.json`.

Friend goals and the monthly community competition count observed study as profiles do: a `reviews` goal counts every answer `merge` keeps, a card a day's count adds included, and a `study_days` goal counts each day with any of them once, an `unverified` day included, since it counts toward the streak. A day's count sits at the start of its day, so it falls outside a goal that began later that day. Conquered cards count review rows only: observed answers have no button, so a lapse cannot be told.

## records and study history

the app's native records and study history screens read the same JSON as the website's `/records` and `/history` pages.

`GET /api/records` answers seven boards, in this order: `hour`, `day`, `week`, `month` and `year` (the best rolling hour, 24 hours, 7, 30 and 365 days of XP anyone has had), then `streak` (longest streak) and `days` (days studied). Each is `{ "window", "unit", "holders" }`, `unit` being `xp` or `days`. `holders` are the top three players with anything at all, best first, each with `user`, `display`, `value`, `detail` (the reviews in that window; 0 for `streak` and `days`), `at` and `until` (ms). For a rolling window `at` is its first review and `until` its last; a streak's `at` is when it ended and `days`' when the player first studied, with `until` the same. Optional `scope` and who is included are as for `GET /api/leaderboard`. example: `records.json`.

`GET /api/study/{user}?year=YYYY` is the owner's own study calendar, for the year asked or the player's current one: `{ "year", "years", "days", "last_review_at", "last_received_at", "latest_session" }`. `years` lists every year with history, newest first. `days` has one entry per Anki day from the player's first study day on (days without reviews included, with zeros), each with `date` (`YYYY-MM-DD`, following the player's cutoff), `at` (when that day began, ms), `reviews`, `time_ms`, `xp`, `new_cards`, `streak` (the streak on that day) and `frozen` (a streak freeze covered it), `streak_minutes` (what the day needed) and `state` (the server's verdict, as in the heatmap; see [day verdicts](#day-verdicts)). `last_review_at` is the newest uploaded review (ms) and `last_received_at` when reviews last arrived; either is null before the first upload. `latest_session` is null or `{ "started_at", "ended_at", "reviews", "time_ms", "new_cards" }`. Another player's history is `401` or `403`, a year outside the supported range `400`. example: `study.json`.

## review rows

Each row of `POST /api/reviews/{user}` and `POST /api/preview/{user}` is a revlog row answered with a button (`ease > 0`) and of type below 4: `id`, `cid`, `last_ivl` (`lastIvl`), `ivl`, `time_ms` (`time`), `kind` (`type`) and `ease`, the button pressed (1 Again, 2 Hard, 3 Good, 4 Easy). The server counts a review row as a lapse when `ease` is 1; rows without `ease` fall back to a negative `ivl` (see `docs/server.md`, "conquered cards"). `ease` is optional: older clients leave it out. A resent row fills in a missing `ease` and never changes a known one. Rows stored before the server kept `ease` have none, so a client resends its whole review history once, in uploads of at most 5000 rows, to a server whose capabilities name `review_ease`, and then remembers that it did.

## community calendar, reminders and conquered cards

the app's native community calendar, reminder settings and conquered-card screens read the same JSON as the website's `/community#calendar`, `/community#reminders` and `/conquered/{user}/{at}` pages.

`GET /api/community?year=YYYY&month=M` needs no credential and answers the competition archive described in [community.md](community.md): `meta` (with `time_zone`, `rollover_hour`, `grace_hours`, `start_date` and `scoring_note`), `calendar` (the days of the month asked), `weeks` and `seasons` (the weeks and months of that year), and `players`, `awards`, `records`, `head_to_head` and `winner_history`. Each period has `key`, `start`, `end`, `kind` (`day`, `week` or `month`), `status` (`ongoing`, `provisional` or `final`), `reconstructed`, `partial`, `winners` (usernames; more than one for a shared win), `winning_margin` (XP) and `standings`, each with `user`, `display`, `xp`, `reviews`, `time_ms`, `new_cards`, `days_active`, `best_streak` and `freezes_used`. A year or month out of range is `400`. example: `community.json`.

`GET /api/community/reminders/{user}` answers the owner's reminder settings and `POST` replaces them all, answering the saved settings: see [community.md](community.md). examples: `reminders.json` and `reminders_save.json`.

`GET /api/conquests/{user}/{at}` answers a conquered card the viewer may see: `user`, `display`, `conquest` (`at`, the answer that conquered it, and `since`, its first answer, both ms; `lapses`, `answers` and `leech`) and `label` when its owner said what the card was. The owner also gets `told` (whether friends have been told), `friends` (how many there are), `undo_until` (ms) while telling friends can still be taken back, and `win`: the id of the conquest's win, to share its card through `POST /api/share/{user}` with `{ "win", "to": "link" }`. A conquest announced before the server kept wins gets its win when its owner opens it, kept quietly with no stats and never sent to friends by an automatic sharing policy; only a conquest the worker has not announced yet has no `win`, so ask again shortly. `POST /api/conquests/{user}/{at}/tell` tells the owner's friends once and answers `{ "told" }`, the friends it reached; `DELETE` on the same path takes it back for a day after telling, unless a friend cheered or answered it since: friends who have not read it lose the row and can be told again, those who read it keep it, and a push already delivered stays on their phone. It answers `{ "retracted" }`, the rows taken back (`0` when friends were not told, so asking twice is harmless), or `409` once it is too late; `POST /api/conquests/{user}/{at}/label` with `{ "label" }` and `DELETE` on the same path set and remove the label and answer `204`. A card that cannot be found or seen is `404`. examples: `conquest.json`, `conquest_tell.json` and `conquest_untell.json`.

## crash reports

`POST /api/crash-reports` takes a crash report as the app's ACRA (5.13) `HttpSender` sends it with `HttpSender.Method.POST` and `StringFormat.JSON`: the report's JSON object as the body, `Content-Type: application/json`. It needs no credential, also on a private site. Answers:

| status | when |
|---|---|
| `204` | received: stored, only counted, or dropped (see below); the app does not resend it |
| `400` | the body is not a JSON object |
| `413` | the body is over 256 KiB (262,144 bytes) |
| `429` | this client address (an IPv6 /64) sent 10 reports in the last hour |

Before storing, the server removes `USER_EMAIL`, `DEVICE_ID`, `INSTALLATION_ID`, `android_id`, `ankiquestToken`, `ankiquestUser` and `ankiquestUrl` wherever they appear; in `SHARED_PREFERENCES`, every key starting with `ankiquest` (any case) and AnkiDroid's `username`, `hkey`, `currentSyncUri` and `browser_search_history`; and in every string and key name replaces each email address (a local part, `@`, and a domain of at least two labels ending in two or more letters; AnkiWeb usernames are email addresses) and anything that looks like a token (a run of letters, digits, `-` and `_` at least 32 long with both letters and digits, or the word after `Bearer`) with `[removed]`. `tests/fixtures/crash_redaction.json` holds cases for that token rule (`tokens`), which the app also applies before it saves or sends a report, and cases only the app tests (`device`): it also replaces its server hosts with `[server]` and its stored token with `[removed]`. Both redact preference key names as they redact strings (cases with `"in": "preference_key"`), because a key can hold a server or a credential: AnkiQuest keeps per-server records under keys such as `ankiquestUploadedThrough:https://<host>/<user>`. The app does not collect keys starting with `ankiquest`, and the server would remove them; redacting names covers every other key. Names that are not email addresses, such as an AnkiQuest username typed into a comment or written to the log, are not recognised. `REPORT_ID` and a well-formed `ANKIQUEST_SIGNATURE` are kept as sent (the signature lowercased). Reports are deleted after 30 days. Devs read them in the dev console (see [server.md](server.md#dev-console)). examples: `crash_report.json` (as sent) and `crash_report_stored.json` (what is kept).

Reports of one crash share a signature. The server stores the first 2 reports of each signature it holds and only counts later ones (how many, first and last seen, the last 10 app versions, each cut to 64 bytes, the latest exception line cut to 1 KiB); once both stored reports are deleted after 30 days, the next report is stored again. A signature and its counts are deleted 30 days after it was last seen. The server computes the signature from `STACK_TRACE` (from an empty text when there is none). The app sends at most 2 reports per signature per install and puts its own signature in `CUSTOM_DATA.ANKIQUEST_SIGNATURE` (ACRA custom data; a top-level `ANKIQUEST_SIGNATURE` is read too); the server keeps it in the stored report so a mismatch can be found, but does not group by it, so a sender cannot fill another crash's samples.

So a flood from many addresses cannot fill the database, the server stores at most 500 reports an hour in all and keeps at most 2,000 signatures. Over the hourly cap, a report of a known signature is only counted and one of a new signature is dropped. When 2,000 signatures are kept, a new one replaces the least recently seen signature without stored reports, or is dropped when every one has reports; stored reports are never deleted to make room. That bounds the stored reports at 4,000.

The signature is the lowercase hex SHA-256 of the UTF-8 text made of these lines, joined by `\n` (no `\n` after the last):

1. the exception class;
2. its message, with ASCII digits `0`–`9` removed, then trailing whitespace removed (empty when there is none);
3. `class.method` of each of the outer exception's first 8 frames, without file or line number (fewer when it has fewer).

From `STACK_TRACE` (Java's `printStackTrace` text): split it into lines at `\n` and drop a `\r` at the end of each. A frame line is one that starts with `at ` after leading whitespace; its `class.method` is what follows `at ` up to the first `(`, trimmed. The lines before the first frame line, joined by `\n`, are `class: message`: split at the first `: `; with none, the whole text is the class and the message is empty; trim the class. The frames are the frame lines right after those, up to the first line that is not one, so `Caused by:`, `Suppressed:` and `... n more` end them. On the device the same comes from the `Throwable`: `javaClass.name`, `localizedMessage ?: ""`, and `stackTrace.take(8)` as `className + "." + methodName`. `tests/fixtures/crash_signatures.json` holds cases (`stack_trace`, the `canonical` text and its `signature`) both sides test against.

the privacy notice (`/privacy`) is an HTML page filled in with the operator's own details; there is no JSON for it, and apps open it in the browser.
