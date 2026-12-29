# running AnkiQuest

For a first installation, HTTPS deployment, backups and upgrades, start with
the [installation guide](install.md). This page is the configuration and
administration reference.

XP, levels, streaks, daily quests, achievements and a leaderboard for Anki. clients send review log rows (card id, timestamp, previous and new interval, time taken, review type), never card content. deck names and daily counts are only sent by players who use deck completion notifications.

XP never depends on which answer button was pressed, so there is no incentive to grade dishonestly.

`review_weighting` (Nix: `reviewWeighting`) chooses how reviews are weighted. the default, `"flat"`, pays every answer its full rate. `"diminishing"` makes each further answer of the same card on the same day worth half as much, so a card you keep failing cannot out-earn one you learn, and pays learning steps 9 XP instead of 6. XP is recalculated from review history, so changing it applies to past reviews too.

`streak_minutes` (Nix: `streakMinutes`, default 0) is the review time an Anki day needs to count toward the streak. 0 lets a single review count. review time is the revlog's time per answer, which Anki caps (60 s by default). streaks are recalculated from review history, so a change applies to past days too and can lengthen or shorten existing streaks. a day under the minimum counts as missed, so a freeze can cover it. profiles carry `today.minutes` and `today.streak_minutes`, standings `today_minutes` and `streak_minutes`, and the streak warning and reminders say how many minutes are done, e.g. "6 of 10 minutes today".

`donations` (Nix `donations`, default false) must stay off until bounded export validation, lossless history storage and the client and campaign checks are complete. While off the endpoints return 404 and the capability is absent. Each enrolled collection uses one ID across devices, with separate server and campaign retractions. Server uploads are weekly. Files live under `state_dir/donations/<row id>`. The server refuses to infer a collection from legacy device records. Preserve the files and database for an explicit migration. See [the draft protocol](mobile-api.md#review-data-donations).

`donation_storage_limit_bytes` (Nix: `donationStorageLimitBytes`, default 10737418240, 10 GiB) bounds the logical size of all files under `state_dir/donations/`, including reservations and files left by an interrupted process. Each upload reserves 450 MiB before receipt (150 MiB each for input, private snapshot and output). Existing history still counts. A concurrent scan may count partial output as well until the worker finishes. The server returns `507` if a reservation fails. A zero limit pauses uploads. Provision physical storage separately.

Keep the feature off. Isolated staging requires an absolute state directory. With Nix the service manager supplies a private Unix socket to the HTTP server. Each connection starts a static worker under its own root with a fresh 610 MiB memory filesystem, no network, no view of other processes and no mount of the server state or credentials. The server sends a collection ID and bounded file contents, never host paths. The worker has 60 CPU seconds, 90 wall seconds, 512 MiB of address space and a 1152 MiB memory cap; on a donation store, 1 GiB and 1664 MiB, because a merge at the size limits peaked at 475 MB. Merging an upload into the largest history the size limits allow (about 5 million reviews) took 7.4 seconds on a Ryzen 3 8300GE and 24 on a slower machine. nginx waits up to 150 seconds for the answer. The server accepts one staging job at a time. A busy worker returns 507. A broken or missing configured socket fails the upload. Outside Nix, without `ANKIQUEST_DONATION_SOCKET`, Linux needs a trusted static `ankiquest-donation-worker`, `prlimit` and `bwrap` alongside the server. Neither path parses an archive in the HTTP process.

`donation_store` (Nix `donationStore`, default none) names the Unix socket of a donation store that keeps the donated files instead of `state_dir/donations/`. Run one with `ankiquest donation-store <state directory> <socket> <storage limit in bytes>` (Nix `services.ankiquest-donation-store`), which merges each upload with the collection's previous one through the same worker and enforces its own storage limit. It may run on another machine: forward its socket to the server, for example with `ssh -N -R`, so that the server's group `ankiquest-donation` can connect. The server keeps accounts, consent and one row for each stored file, and streams uploads through. While the store can't be reached, uploads answer `503` with `Retry-After`; deletions from retractions and account deletions wait in `donation_store_deletions`, which holds only collection IDs and outlasts a deleted account, and are sent every minute until the store confirms them. The store follows the server when a collection changes owner. Every hour the server also deletes files the store holds without active consent. Back up the store's state directory with the server's database.

`donations_without_account` (Nix `donationsWithoutAccount`, default false) also takes donations from devices that aren't signed in, while `donations` is on. A retraction code made on the device proves who may replace or retract the donation. The `user` column of `donation_collections` and `donations` then holds `code:` and the code's SHA-256 hash, which marks the donation as made without an account. The server never stores or logs the code or the address. Anyone can send made-up data this way, so filter on that mark before using or publishing the data. The limits are ten enrollments and uploads an hour for each address (an IPv6 /64), one running upload for each address and two in all, 15 minutes and 50 MiB for each archive, 10,000 collections including retracted ones, and `donations_without_account_limit_bytes` (Nix `donationsWithoutAccountLimitBytes`, default 2 GiB) of `donation_storage_limit_bytes`. Uploads from accounts keep the rest. Switching it off stops new donations but not retraction. The nginx virtual host from the module doesn't log these requests. Behind another proxy, keep `/api/accountless-donations/` out of its access log.

A donor who writes to you quotes the code. `ankiquest-admin retract-donation both` (or `server`, or `campaign`) reads it from standard input. If it answers `pending donation cleanup`, an upload is being stored: run it again.

Before activation, test in a disposable NixOS VM using the actual service identity. Check the socket permissions, read-only root, writable work mount, runtime limits and lack of network, credentials and state access. Upload a synthetic Core export twice a week apart, retract during transfer, stop the worker mid-request and confirm the prior committed file survives a failed replacement. Check recovery after a restart. Keep the existing server sandbox intact. The input archive and unpacked database each have a 150 MiB limit. A `413` requires a smaller export. A `507` indicates insufficient storage or output capacity. Run only one server per state directory. At startup it reconciles pending swaps against committed rows and removes interrupted stages and reservations. Retain the database and donation files together for recovery.

## administer

`ankiquest [config.json] admin <command>` (on NixOS: `sudo ankiquest-admin <command>`) works on the state of a running server:

- `settings` shows the settings in effect and where each comes from.
- `set review_weighting diminishing`, `set log_retention_days 365` or `set streak_minutes 10` overrides a setting; `reset <setting>` returns to the configured value. the service applies changes within a minute, without a restart.
- `logs [--since 30m|12h|7d|all] [--level info|warning|error] [--user <player>] [--limit <n>]` prints the server log. errors, warnings and setting changes are kept in the state database for `log_retention_days` (default 90; 0 keeps them forever), and still go to stderr for the journal.
- `backup` saves a snapshot without abuse reports or their submission counters. See [back up and restore](install.md#back-up-and-restore) for memory requirements and recovery checks.
- `reports` prints the reports players sent, open ones first, one JSON object per line with the reported player, the reason and the copied text. nothing announces a new report, so look regularly.
- `resolve-report <id>` marks a report as handled. it is deleted 30 days later, or 90 days after it was sent if that is sooner. it does nothing to the reported player; use `remove-player` or `pack-remove` for that.
- `sql "<query>"` runs a read-only query against the state database.
- `remove-player <user>` deletes everything stored about any player: a self-service account (as if they had deleted it themselves), a configured player, or one who is no longer configured or has no account. that covers reviews and settings, decks and deck notifications both ways, inbox messages sent and received, friendships, group memberships (each group passes to its longest member), weekly suggestions, goals they created and the rest. it prints how many rows went from each table. the service drops them from memory and signs their devices out within a minute. a player still in `users` or the sync folder comes back empty, so take them out there too; the command says so.
- `group-add <group> <user>...` puts players in a group by its id (`sql "select id, name from groups"`), with the same limits as joining by invite (20 groups each, 200 members). `--all` instead of names adds every configured player and account.
- `group-remove <group> <user>...` takes players out of a group, like the owner removing them: the longest member inherits a group whose owner leaves, an empty group is deleted, and deck notifications stop between people who no longer share a group or a friendship.
- `befriend <user> <user>...` makes every pair of these players friends, accepting open requests between them. `befriend --all` makes everyone friends.
- `unfriend <user> [<other>...]` ends the friendships and open requests between the first player and the others, or all of theirs without others, and stops deck notifications the same way.

these five check everything first and change nothing when a name is wrong. then they save the same filtered snapshot as `backup` to `$ANKIQUEST_BACKUP_DIR`, by default `backups/` in the state directory and `/var/backups/ankiquest/` with `ankiquest-admin` on NixOS, print the file and every change, and record it in the server log. the service reads groups and friendships from the database on every request, so changes show without a restart.

on start, the service warns in the server log (`logs --level warning`) about every player who still has rows but is neither configured, nor an account, nor in the sync folder, for example someone taken out of the configuration, with how many rows each table holds. it deletes nothing; check, then use `remove-player`.
- `set-password <user>` gives a self-service account a new random password (16 letters and digits, in groups of four) and prints it once, for someone who forgot theirs. it works straight away, also for an account that signs in with a provider; their devices stay signed in. pass it on privately and ask them to change it under Settings. the log records that it happened, not the password.
- `adopt-players` turns every player the configuration still gives a `token` or `token_file` into a regular account with the same name, display name and token, so their devices stay signed in without anyone signing in again. it runs while the server refuses to start over those tokens (see [configured tokens](#configured-tokens)). players who already have an account are left alone, and running it twice is safe. afterwards remove every `token` and `token_file` from the configuration and restart; they keep all their history, friends and groups, and keep seeing the players from before accounts as they did. their devices are listed as "Earlier sign-in". they have no password yet: give them one with `set-password`, or let them link a sign-in provider; the apps also ask them to set one.
- `sign-ins` lists how each player with a token in the configuration signs in (`password`, `provider` or `token only`), and then the other accounts that have only a device token. the apps ask every `token only` player to set a password (see `docs/mobile-api.md`). a `provider` there means a linked provider the configuration names.

## dev console

`"devs": ["hill"]` (Nix: `devs`) lets those players open `/dev` on the website, which is linked in the header only for them. it shows player, activity, review, sign-up, group and retention totals, the last week's server errors, and sends announcements to everyone or to chosen groups. announcements arrive as ordinary inbox messages, are pushed like any other, and are recorded in the server log. names in `devs` cannot be taken by a new sign-up, so create a self-service account before listing it. the endpoints are `GET /api/dev/<user>/stats`, `/groups`, `/errors` and `GET`/`POST /api/dev/<user>/announcements` with `{"title", "body", "groups"?: [id, ...]}`; other players get 403.

the console also lists the Android app's crashes, one row per signature, last seen first (at most 100): the exception line, how many reports came, first and last seen, the latest app version, and links to the stored samples as JSON, `GET /api/dev/<user>/crash-reports/<id>`. the list is `GET /api/dev/<user>/crash-reports` (`signature`, `count`, `first_seen`, `last_seen`, `app_version`, `app_versions`, `exception`, `reports`: the stored ids). without a dev account, read them on the host with `sudo ankiquest-admin sql "select signature, count, datetime(last_seen / 1000, 'unixepoch'), exception from crash_signatures order by last_seen desc limit 20"` and `sudo ankiquest-admin sql "select id, signature, json_extract(report, '$.STACK_TRACE') from crash_reports order by id desc limit 20"`.

## crash reports

the Android app sends ACRA crash reports to `POST /api/crash-reports` (see [mobile-api.md](mobile-api.md#crash-reports)). the server removes account, device and install identifiers, email addresses and anything that looks like a token before storing a report in the `crash_reports` table, and keeps it 30 days. reports of one crash share a signature, computed from the stack trace (see [mobile-api.md](mobile-api.md#crash-reports)): only the first 2 of each are stored; every report counts in `crash_signatures` (`first_seen`, `last_seen`, `count`, `exception`: the latest report's first stack trace line, at most 1 KiB, `app_versions`: the last 10, each cut to 64 bytes), and a signature row is deleted 30 days after it was last seen; each report is counted and stored in one transaction. each client address (an IPv6 /64) may send 10 reports an hour; the address is held only in memory, forgotten by the worker an hour after its last report, and never stored. phones behind one carrier-grade NAT address share those 10. across all addresses, at most 500 reports are stored an hour and 2,000 signatures kept: over the hourly cap a known signature is only counted and a new one dropped; at 2,000 a new signature replaces the least recently seen one without stored reports, or is dropped, so stored samples are never pushed out. that bounds `crash_reports` at 4,000 rows. a sender can still fill a crash's 2 samples by sending its real stack trace.

## report email

with `report_email` set, the server emails the operators once a day when new player reports came in: how many, and to read them with `ankiquest-admin reports`. it never sends report content or usernames. it is off by default.

```json
"report_email": {
  "to": ["operator@example.org"],
  "from": "reports@example.org",
  "account_id": "<cloudflare account id>",
  "token_file": "/run/secrets/report-email-token",
  "hour_utc": 8
}
```

- it sends through the Cloudflare Email Sending REST API. `from` must be on a domain onboarded to Email Sending. on the Workers Free plan, `to` takes only verified destination addresses of the account.
- `token_file` holds an API token with the account permission Email Sending: Edit. the server reads it at startup.
- from `hour_utc` (default 8), the worker counts open reports newer than the last email. it sends only when there are some. a failed send is logged and tried again an hour later. withdrawn, expired and resolved reports aren't counted.
- the server stops at startup on a missing or empty token, or an invalid address.

on NixOS: `services.ankiquest.reportEmail = { to = [...]; from = "..."; accountId = "..."; tokenFile = "/run/secrets/..."; };`. the module loads the token as a systemd credential.

## sign in with Google, GitHub or GitLab

each provider is off until it has a client id and a client secret file. once it has, the sign-in page shows a button for it and players can link or unlink it under Settings. a first sign-in creates an account after the person confirms a username, so it needs `registration`; signing into a player who linked the provider always works. the server keeps the provider's user id for each link, nothing else from the provider. an account made this way has no password: the apps sign it in with the provider in the browser (below). nobody copies a sign-in token anywhere: an app keeps the device token it got when it signed in, out of sight. to delete itself, set its first password or link another provider, it first signs in again with a provider it already linked (`/auth/oauth/<provider>?reauth=1`, the **Sign in again** button in Settings); that counts for ten minutes, in that browser only, so someone who just holds a signed-in device cannot do these. until then `DELETE /api/accounts/<user>` and the first-password action answer `403` with `"reauth": true`, and `GET /api/accounts/<user>` gives `confirmed_until` (milliseconds, or null). a device token alone can never confirm: an app has its player sign in again in a browser it opens for that (below), which then counts for that token. if no provider it linked is configured any more, the operator removes the account with `remove-player`; `GET /api/sign-in/<user>` lists only the providers the server offers and says `"linked_unavailable": true` for such an account, so apps can tell it apart from one that never linked a provider. the last way to sign in cannot be unlinked.

```json
{
  "public_url": "https://anki.example.com",
  "registration": true,
  "oauth": {
    "google": { "client_id": "…", "client_secret_file": "google.secret" },
    "github": { "client_id": "…", "client_secret_file": "github.secret" },
    "gitlab": { "client_id": "…", "client_secret_file": "gitlab.secret" }
  }
}
```

`public_url` is required: the callback addresses are built from it. `"base_url": "https://gitlab.example.com"` points `gitlab` at a self-hosted GitLab (on NixOS it must be reachable on a public address).

register one app per provider:

| provider | where | callback URL | scopes |
| --- | --- | --- | --- |
| Google | [Google Cloud console](https://console.cloud.google.com/apis/credentials) → Create credentials → OAuth client ID → Web application, under Authorized redirect URIs. Set up the OAuth consent screen first and publish it, or only its test users can sign in. | `https://<domain>/auth/oauth/google/callback` | `openid profile` |
| GitHub | [Settings → Developer settings → OAuth Apps](https://github.com/settings/developers) → New OAuth App, as Authorization callback URL | `https://<domain>/auth/oauth/github/callback` | none |
| GitLab | [User settings → Applications](https://gitlab.com/-/user_settings/applications), confidential, as Redirect URI | `https://<domain>/auth/oauth/gitlab/callback` | `openid profile` |

for `https://ankiquest.org` the callbacks are `https://ankiquest.org/auth/oauth/google/callback`, `…/github/callback` and `…/gitlab/callback`. the server requests the scopes itself; on GitLab also tick `openid` and `profile` on the application. put each client secret in its own file.

on NixOS, `domain` sets `public_url` and the secrets are loaded as systemd credentials:

```nix
services.ankiquest = {
  registration = true;
  oauth = {
    google = { clientId = "…"; clientSecretFile = "/run/secrets/ankiquest-google"; };
    github = { clientId = "…"; clientSecretFile = "/run/secrets/ankiquest-github"; };
    gitlab = { clientId = "…"; clientSecretFile = "/run/secrets/ankiquest-gitlab"; };
  };
};
```

`/auth/status` lists the configured providers in `oauth`. `GET /auth/oauth/<provider>?next=/today` starts a sign-in, `?link=1` links the provider to the signed-in player, and the provider returns to `/auth/oauth/<provider>/callback`. `GET /api/sign-in/<user>` lists the player's sign-ins; `POST` with `{"action": "unlink", "provider": "github"}` unlinks one. the `{"action": "token"}` that handed out a new device token to copy is gone and answers `400`.

an app signed in with a device token links a provider, or signs in with one again, in a browser that has no session: `POST /api/sign-in/<user>` with `{"action": "browser", "provider": "github", "purpose": "link"}` (or `"reauth"`) and the token answers `{"url", "expires_at"}`, an address `/auth/oauth/<provider>?ticket=…` for the app to open in the browser (relative, `/auth/oauth/…`, when the server has no `public_url`: the app resolves it against the server address). the ticket works once, for five minutes, and only for that provider; each token has at most one waiting (a new one replaces it) and each player at most four. the address opens a page that names the player and, for signing in again, the device asking and when it signed in, and goes on to the provider only when the person presses **Continue** there (a form posted from this site with a single-use value bound to that browser), so a ticket sent to someone else cannot sign in or link without them seeing what it is for. the token must still belong to the player when the provider answers; signing it out, or deleting the account, ends its sign-ins in progress. linking needs the same as on the website (`403` with `"reauth": true` for an account without a password that has not signed in again); signing in again needs a provider already linked (`404` otherwise) and then counts for ten minutes for the token that asked, not for its other devices. the browser ends on a page that says to go back to the app, which reads the result with `GET /api/sign-in/<user>` or `GET /api/accounts/<user>` (`confirmed_until`). website requests get `400`: the website has its own buttons. servers that have this list `app_sign_in` in `/api/capabilities`.

an app without a token signs in or signs up with a provider at `/auth/oauth/<provider>/app`: the authorization code flow with PKCE for native apps, where the server acts for the app towards the provider and sends the browser back to a loopback address (the add-on) or a private-use scheme in reverse domain name form (RFC 8252, section 7.1), such as `org.ankiquest.ankidroid:/`, with a one-time code. the Android app uses its own application id, so debug builds and forks work like any other app; the confirmation page shows the scheme as the app sent it, so the person sees which app gets the code, and PKCE keeps the code useless to any other app. only the app's own verifier trades it for a device token at `POST /api/app-sign-in`, within two minutes, once. a linked player confirms on a page that names the player, where the code goes and the device name the app sent, with the two-factor code when the account has two-factor on; a new player picks a username on the same form as on the website, with the terms. the provider calls back to the same `/auth/oauth/<provider>/callback` address, so the provider apps need no new settings. codes and pending sign-ins live in memory only. servers with a provider list `provider_sign_in` and `sign_in_providers` in `/api/capabilities`; see `docs/mobile-api.md`, signing in with a provider.

## run

requires rust 1.88 or later with the `wasm32-unknown-unknown` target, and esbuild (`npm ci` installs it; build.rs also finds it on `PATH` or in `ESBUILD`).

```sh
cargo run -- ankiquest.json
```

```json
{
  "addr": "127.0.0.1:8097",
  "state_dir": "state",
  "ntfy": "https://ntfy.sh",
  "public_url": "https://anki.example.com",
  "week_timezone": "Europe/Berlin",
  "week_rollover_hour": 4,
  "review_weighting": "flat",
  "log_retention_days": 90,
  "streak_minutes": 0,
  "device_idle_days": 0,
  "registration": true,
  "users": {
    "hill": { "display": "hill", "ntfy_topic": "some-secret-topic" }
  }
}
```

players sign up for accounts and sign in with a password or a provider. `users` gives players a display name and an ntfy topic, for example players whose reviews come from `sync_base`; it signs nobody in by itself. a name in `users` is taken: nobody can sign up with it, by password or provider. so list `hill` only once hill has an account.

### configured tokens

servers could once declare their players in the configuration, each with a `token` or a `token_file` pasted into their apps. that is gone: players sign in with a username and password, or with a provider, and nothing else. while the configuration still gives a player a `token` or `token_file`, the server refuses to start and names those players. to move them over without anyone pasting anything:

1. run `ankiquest-admin adopt-players`. each becomes an account that keeps their token, so every device already signed in stays signed in.
2. give each a password with `ankiquest-admin set-password <user>` and pass it on, or let them link a sign-in provider. the apps also ask a player with nothing but a device token to set a password.
3. remove every `token`, `token_file` and `configured_tokens` from the configuration, and start the server.

on NixOS the module fails evaluation while a `users.<name>.tokenFile` or `configuredTokens` is set, so run steps 1 and 2 on the running server before you upgrade it.

open `/#<user>` for a profile, `/` for the leaderboard. `/hour`, `/day`, `/week`, `/month`, `/year` and `/all` show the same board for another period, as does `GET /api/leaderboard?period=<name>`; each standing carries `xp` for the requested period and `periods` with all of them. the hour is the last 60 minutes and counts review XP only, the day is each player's own Anki day, and month and year follow the calendar in `week_timezone`. the leaderboard week runs Monday to Sunday in `week_timezone` and turns over at `week_rollover_hour` for everyone at once; each Anki day counts towards the week it started in. so for a player whose day began before the reset, the board already shows the new week while that day still counts for the old one; until their day ends their profile carries `closing_week` (`xp`, `ends_at`) and their board row `closing_xp`, and the website, the add-on and the app show that week as still counting, with its XP and when it closes for them. streaks, quests and "today" still follow each player's own Anki day. the board shows a player's friends and groups; `?scope=group&group=<id>` shows one group and `?scope=global` every public profile (profiles are public until their player makes them private) except players who turned the global leaderboard off, and private profiles that turned it on, with only name, picture, level, XP and streak for those strangers (see [mobile-api.md](mobile-api.md#the-global-leaderboard)). a player sees others only after uploading a review, and a visitor who is not signed in sees no one (see [mobile-api.md](mobile-api.md#seeing-other-players-upload-first)). `/robots.txt` asks every crawler to stay out, except link-preview bots on the `/w/` pages players share, and every answer carries `X-Robots-Tag: noindex`.

`/records` and `GET /api/records` name whoever has had the best hour, day, week, month and year here, with the XP and the review count of each and the two who came closest, along with the longest streak and the most days studied; a profile shows the same as personal bests. the record hour is any 60 minutes, not a clock hour.

## passwords and devices

a self-service account signs up with `POST /api/accounts` (`{"user", "password", "display"?, "device"?}`), which gives an app its first device token and the website a browser session instead, and trades its password for a token for each further device with `POST /api/accounts/tokens` (`{"user", "password", "device"?}`); `DELETE /api/accounts/tokens` with that token signs the device out. a token lasts until then, or until it goes unused for `device_idle_days` days when that is set (NixOS: `deviceIdleDays`; 0, the default, keeps it forever). the server keeps only their SHA-256 hash, the device name and when it signed in.

under Settings a player changes their password and sees and signs out their devices:

| endpoint | does |
| --- | --- |
| `POST /api/sign-in/<user>` `{"action": "password", "current": "…", "password": "…", "sign_out_others": false}` | sets a new password of 10 to 256 characters and returns the sign-in methods. `current` is needed when the account has a password; one that signs in with a provider sets its first without, after signing in with it again (see above; otherwise `403` with `"reauth": true`). a wrong `current` is `403` and counts towards the same per-address limit as signing in (`429`). a player who signs in only with a device token (`"sign_in": "token_only"`: an account with neither a password nor a linked provider the server offers, such as one `adopt-players` made) sets their first password with that token alone. devices stay signed in unless `sign_out_others` is true. |
| `GET /api/devices/<user>` | `{"devices": [{"id", "kind", "name", "created_at", "last_used_at", "current"}]}`, the requesting device first, then newest. `last_used_at` is when a device token last reached the server, saved at most once an hour per token, so it can be up to an hour old; it is null for browser sessions and for tokens not used since the server started recording it. `kind` is `app` for a device token (`name` is the device it signed in as) or `web` for a website session signed in with a password or a provider (`name` is null). a website session opened with a device token, such as AnkiDroid's, counts as that device. `id` is the start of a hash, never a secret. |
| `POST /api/devices/<user>` `{"action": "sign_out", "id": "…"}` | signs that device out and returns the list; `404` when it is not one of the player's. |
| `POST /api/devices/<user>` `{"action": "sign_out_others"}` | signs out every token and website session except the one making the request, and returns the list. |

all of these need the player's own token or website session (`401` otherwise), and website requests send `X-Ankiquest-CSRF: 1`. signing a token out also ends the website sessions it opened. website sessions live in memory and end when the server restarts; device tokens are kept.

### two-factor authentication

an account with a password may turn on two-factor authentication under Settings on the website: an authenticator app code (TOTP, SHA-1, 6 digits, 30 seconds) or one of ten single-use recovery codes. password sign-in on the website and `POST /api/accounts/tokens` then ask for a code; an app signing in with a provider asks for the code on its confirmation page; website sign-in with a provider relies on the provider's own second factor; device tokens issued earlier keep working. the server keeps the authenticator secret, which it needs to check codes, the last time step a code was accepted for, so no code works twice, and SHA-256 hashes of the recovery codes. five wrong codes lock an account's code entry for 15 minutes. a player who lost both their authenticator and their recovery codes asks the operator to remove the row: `delete from two_factor where user = '<user>'; delete from two_factor_recovery where user = '<user>';`. the endpoints are in [mobile-api.md](mobile-api.md#two-factor-authentication).

## clients

the Android app and the desktop add-on show what the server writes, so they word things the same way. upload and preview responses carry `feedback` (`headlines` and an XP `status` line). profiles carry `day_ends_at` and a `streak_warning` while the streak is at risk. `POST /api/rank/<user>` with `{"previous": [...], "week": ms}` returns the weekly `order`, the `week` it belongs to (when the competition week began, in ms) and a `change` notice for the player (`title`, `body`). a climb also carries `share_title` and `share_body`, the same news in the first person ("👑 I took the crown", "I passed Cerro.") for the player to share with friends; drops leave them out. clients keep `order` and `week` together and send both back; an order from another week gives no change. older clients may leave `week` out; for them the server remembers the week it last answered each device, and a device's first answer in a week (or since the server started) has no change. only players with XP this week count: moving past someone still at zero, such as right after the weekly reset, is not a change. behavior that has to stay in each client, such as the study day, the review row format and undo reconciliation, is pinned by `tests/fixtures/clients.json`, which the server, the add-on (AnkiQuest-Desktop) and the app all test against. the verdict on each day is the server's: profiles carry `streak_state`, `today` and a `state` on every heatmap and history day, and clients show those instead of judging reviews themselves. the one verdict a client works out, today's with reviews it has not uploaded yet, follows the rule in [mobile-api.md](mobile-api.md#day-verdicts) and is pinned by `tests/fixtures/day_verdicts.json`, which the server writes from its own calculation.

## community and reminders

`/today` is the member's home page on the website. it puts daily quests, streak and XP progress, friend invitations, recent updates, and a direct study link together. it also shows when study data was last updated, so an old sync is visible. `/history` has a selectable study-day calendar with review counts, time, XP, new cards, streaks, and freeze days; `/settings` brings reminder, nudge, freeze, and deck-notification controls together. sign in with your password or a provider to use these personal pages. a shared site password can unlock the public areas, but cannot view another member's study history or change their settings.

the latest-session recap on Today groups uploaded reviews from the same Anki day when gaps between their timestamps are under five minutes. it is an estimate from review logs, not a separate live study timer. `GET /api/study/<user>?year=YYYY` supplies the selected year's study days, available years, last review/upload timestamps, and latest estimated session to that member only.

open `/community` for the winners calendar, weekly and monthly results, trophy cabinet, improvement and consistency awards, head-to-head history, comeback recognition, records, and year in review. coverage starts with the earliest retained reviews and is labeled **available history**. historical reconstructions and provisional results are identified; results become permanent after a 24-hour late-sync window. existing review XP weights are unchanged.

choose daily, urgent streak, freeze-used, freeze-refill, milestone, weekly closing, and weekly recap reminders, or invite friends to private challenges and shared goals. in the AnkiQuest Android app, **Settings → ankiquest → Community reminders** opens this page using your saved account. in a standalone browser, sign in. all seven reminder types are off by default, with personal quiet hours and a daily limit. bearer tokens stay in page memory only. the server issues a secure account session that works across pages until you disconnect. see [the community guide](community.md) for details and API endpoints.

the old server-wide `remind_hour` / NixOS `remindHour` setting has been removed (the JSON key is ignored; the NixOS option now fails evaluation with a pointer here); enable personal reminders in `/community` instead. existing device-only AnkiQuest Android and desktop add-on alarms are controlled separately in each client's settings.

## conquered cards

a card that lapsed at least four times and then earns an interval of 21 days or more is *conquered*; from eight lapses, Anki's default leech threshold, it is a *tamed leech*. a lapse is a review answered Again (`ease` 1). rows without `ease`, from older clients and from reviews stored before the server kept it, fall back: a review with a negative new interval, or, without the new interval, a review followed by a relearning step. without the new interval a card counts once a review finds it after a mature interval and no relearning step follows it within a day. on those rows, lapses on decks without relearning steps cannot be told from a pass and go uncounted, and passes that Anki forks with intraday review intervals log with a negative interval count as lapses. only retained history counts, so a card's earlier lapses may be missing.

conquests from the last two days are celebrated like achievements: upload feedback carries a `🏆` headline, and the player's inbox and push get a celebration. profiles list the latest twelve in `conquests` (`at`, `lapses`, `answers`, `since`, `leech`) and count them all in `lifetime.conquered`. `/conquered/<user>/<at>` shows one as a big companion card with a shareable picture and link, visible to whoever may see the player's profile. its owner can tell their friends once, which puts it in their friends' activity. for a day, and until a friend cheers or answers it, the owner can take that back (`DELETE` on the `tell` path): rows friends have not read yet leave their activity. `GET /api/conquests/<user>/<at>` returns the card's numbers; `POST /api/conquests/<user>/<at>/tell` needs the owner's token or session. no card id or content is shared unless the owner adds a label for it; the label then also appears on the conquest's shared win card and page (see `docs/sharing.md`).

the owner may also say what the card was. `POST /api/conquests/<user>/<at>/label` with `{"label":"das Eichhörnchen"}` stores one line of plain text of up to 120 characters, shown on the card, in its picture and in the message friends get when told; `DELETE` takes it back. both need the owner's token or session. nothing about the card is stored until the owner saves a label: the desktop add-on offers the card's first field as a suggestion in the page's URL fragment (`#suggest=…`), which browsers never send to the server, and the page drops it from the address once read. friends already told keep the message they received. labels are part of the data download and are deleted with the account.

Re-uploading reviews with their new intervals (**Upload everything again** in the add-on's settings) fills in intervals that older uploads left out.

## deck copies with friends

in the AnkiQuest Android app's today screen, choose **Share a deck**, select a deck and up to 20 friends, and send them an independent copy. the app exports cards, deck settings, and media as an Anki package without scheduling or review history. each selected friend sees the offer on Today and chooses whether to import it into their own collection; importing does not keep later edits in sync. offers expire after 30 days and recipients can remove them sooner. packages are limited to 25 MiB, and each sender can have up to ten active offers. for larger decks, use Anki's usual export workflow.

only the sender can create an offer, and only a selected recipient can list, download, or dismiss it. the server stores package bytes in its existing state database. `GET /api/deck-copies/<user>` lists offers and eligible friends; `POST /api/deck-copies/<user>?deck=<name>&recipients=<JSON array>` accepts the raw `.apkg` body; `GET /api/deck-copies/<user>/<id>` downloads it; and `DELETE /api/deck-copies/<user>/<id>` removes a recipient's offer. these endpoints require that member's own token or session, with the usual CSRF protection for browser writes.

## profile pictures

profile pictures are optional. open your profile and choose **Profile picture**, or connect your account in Community and use the same control there. choose a JPEG or PNG, preview its center square, then save. the editor asks you to sign in first if you are not. **remove picture** restores your initials. photos appear on the leaderboard and community views; compatible Android clients also display them in widgets and offer a picture picker in AnkiQuest settings.

the website accepts files up to 20 MB and reduces them before upload. the server accepts PNG/JPEG bodies up to 2 MiB and 4096 × 4096 pixels, stores a normalized 256 × 256 PNG in its existing database, and strips original file metadata. pictures have the same visibility as the community’s player profiles: private sites require a browser session or a member’s token to read pictures and their revision list. uploading and removing always require the owner’s bearer token; the shared site password and browser session do not grant permission to change someone’s picture. tokens are never stored by the picture editor.

- `GET /api/avatars` returns an object mapping usernames with pictures to revision strings.
- `GET /api/avatar/<user>?v=<revision>` returns the current PNG or 404, with an ETag for conditional requests. like other site data, responses use `Cache-Control: no-store` so photos cannot remain readable through a browser cache after logout.
- `POST /api/avatar/<user>` accepts the raw picture body with `Authorization: Bearer <token>` and returns `{"revision":"1"}`.
- `DELETE /api/avatar/<user>` removes the picture and returns 204.

browser regression checks are in `tests/avatar_layout.test.ts`, `tests/avatar_index_layout.test.ts`, and `tests/avatar_photos.test.ts`. run them with Node and Playwright installed; `PLAYWRIGHT_MODULE` and `PLAYWRIGHT_CHANNEL` optionally select an existing installation/browser. the tests use synthetic users and mocked requests.

## private website access

the leaderboard, profiles, records, and Community share the same navigation, colors, cards, and controls, including light and dark themes. enable private access to put those pages and their data behind a sign-in screen:

```json
{
  "private_site": true,
  "site_password_file": "/run/secrets/ankiquest-site-password",
  "public_url": "https://anki.example.com"
}
```

add these fields to your existing configuration. store the shared member password in the named file, readable only by the service and server administrator; do not commit the password or put it in the Nix store. the shared password is optional with `registration`, since members sign in with their accounts. private mode refuses to start without either. existing installations remain public until `private_site` is enabled.

for NixOS, add these options to the existing service definition:

```nix
services.ankiquest = {
  privateSite = true;
  sitePasswordFile = "/etc/nixos/secrets/ankiquest-site-password";
};
```

the module loads the password through a systemd credential. use HTTPS and set `public_url` to the actual HTTPS address (the NixOS `domain` option does this). browser sign-in creates an opaque, HttpOnly, SameSite cookie that lasts seven days. select **Lock site** to end the session. restarting the service clears browser sessions; restart after changing the password file to load it. passwords and tokens are never placed in website URLs or browser storage.

the shared password and browser session grant access to community pages and read data. managing profile pictures, reminders, challenges, deck notifications, freezes, or an inbox still requires that player's own sign-in; the shared password cannot impersonate members.

update the Android app before enabling private mode: authenticated reads and automatic embedded-page sign-in are required. the desktop add-on already sends its configured token on API requests; when opening the website in an external browser, sign in there once. sign each app in with its player's account, not the shared website password. Tokenless clients cannot read a private server. see [the access guide](private-site.md) for API behavior and rollout checks.

## getting reviews in

both clients upload new review rows after each answer and show XP feedback while reviewing. sync itself can stay on AnkiWeb.

- Android: install `AnkiQuest.apk` from the [AnkiQuest-Android releases](https://github.com/AnkiQuest/AnkiQuest-Android/releases/latest) and fill in Settings → ankiquest.
- desktop: install the add-on from [AnkiWeb](https://ankiweb.net/shared/info/414948448) or the [AnkiQuest-Desktop releases](https://github.com/AnkiQuest/AnkiQuest-Desktop/releases/latest), then fill in **Tools → AnkiQuest settings…**. the leaderboard appears under the deck list, with the period links it shares with the website.

`POST /api/reviews/<user>` with `Authorization: Bearer <token>` and

```json
{
  "reviews": [{ "id": 0, "cid": 0, "last_ivl": 0, "ivl": 0, "time_ms": 0, "kind": 0, "ease": 3 }],
  "clock": { "offset_west_min": -120, "rollover_hour": 4 },
  "silent": false
}
```

stores the rows and returns the profile. `POST /api/preview/<user>` takes the same `reviews` without storing anything.

each row is a revlog row: `id`, `cid`, `last_ivl` (`lastIvl`), `ivl`, `time_ms` (`time`), `kind` (`type`) and `ease`, the button pressed (1 Again, 2 Hard, 3 Good, 4 Easy). `ivl` and `ease` are optional, for clients that predate them; a resend of a stored row fills in either when it was missing and never changes a known value. the server reads `ease` to tell a lapse from a pass (see conquered cards).

the `clock` is the one a player keeps now. each upload that reports a different `offset_west_min` or `rollover_hour` than the last records an entry in `clock_history`, dated from that upload, and every review is read against the clock that was in force when it happened.

a review row may also carry `offset_west_min`, the device's UTC offset (minutes west, like `clock`) at the moment it was answered: `{ "id": …, "cid": …, …, "offset_west_min": 180 }`. a stamped review whose offset differs from the clock in force at that moment starts a new `clock_history` entry at that review, keeping the rollover hour. without stamps a move is dated from the first upload that reports it, so reviews made offline after landing, or queued across a daylight-saving change, are read on the old clock; with them, each lands on the day it was made on. stamps from the future are ignored, an offset outside ±1440 answers `400`, and an unstamped row behaves as before. clients stamp only reviews they saw answered, never rows that reached them through AnkiWeb from another device. the server lists `review_offsets` in `/api/capabilities`; moving time zone therefore cannot relabel days already studied: a player who studied every morning in Berlin and then moved to California keeps those Berlin mornings on the Berlin days, instead of having them slide back one and leaving an empty day behind. travelling west gains hours, and the day that repeats counts once; travelling far enough east to step the numbering over a day entirely leaves a day nobody could have studied in, and that day reads as protected rather than missed.

a move made before a server recorded any history cannot be recovered from the review data, since Anki stores only a timestamp. such a player gets one entry holding the clock the server knows about, reaching back over everything they have uploaded. declaring the earlier clock takes two statements: point the existing entry at the instant of the move, and insert the clock kept before it.

```sql
update clock_history set effective_from_ms = <move in epoch ms> where user = '<player>' and effective_from_ms = 0;
insert into clock_history (user, effective_from_ms, offset_west_min, rollover_hour) values ('<player>', 0, -120, 4);
```

pick an instant after their last study session on the old clock and before the first on the new one. the earliest entry always reaches back to the beginning of time, whatever instant it carries.

alternatively set `sync_base` to the `SYNC_BASE` of a self-hosted Anki sync server: every folder in it with a `collection.anki2` becomes a player, and collections are copied before reading and never written.

## streak freezes

streak freezes are on by default and start at zero. open **Settings → ankiquest → Streak protection** in the Android app, or choose **Manage streak freezes** on your own dashboard profile, which opens **Streak protection** on your settings page, to turn protection off or back on. the updated Android app dashboard reuses your saved token for your own player; its toolbar's **Settings** action opens all AnkiQuest preferences. in a standalone browser, sign in once to use streak, deck, and Community settings; your account session is reused across pages. complete all three daily quests while enabled to earn one freeze per Anki day, up to three stored. this replaces the automatic freeze awarded every seven study days. on an existing server, previously protected days and their streak/XP history are preserved; unused automatic freezes are cleared on the upgrade's Anki day. completing extra reviews cannot claim that day's reward again. completing the quests with a full inventory does not bank a fourth freeze for later.

the choice covers the player's whole history. turning protection off removes every freeze: none is earned, saved or spent on any day, and days a freeze kept count as missed. turning it back on restores them all. upgrading turns protection on for every player and every day, including players who had turned it off before.

when an Anki day ends with no reviews, one available freeze automatically protects an existing streak. a protected day preserves the streak count without adding a study day. consecutive missed days each need one freeze; once there is none available, the next missed day resets the streak. day boundaries follow the player's Anki timezone and rollover, not midnight on the server.

`GET /api/streak-freezes/<user>` and `POST` with either `enabled` or `rest_days` require that player's bearer token and return `{"enabled":true,"freezes":0,"capacity":3,"rest_days":[6,7]}`. `rest_days` holds at most two weekdays, from 1 for Monday to 7 for Sunday: missing one keeps the streak without a freeze, on past days too. the server calculates the balance from reviews and the saved choice; clients cannot set it. the public profile includes `freezes_enabled`, `stored_freezes`, and `freeze_earned_today`. its existing `freezes` field is the available balance, zero while protection is off. review previews can show a projected reward but do not save it. as with XP and quests, importing or deleting review history recalculates the result.

## deck completion notifications

notifications are off by default for every deck. to set them up, tick the decks you want to share and the people to notify: in the Android app under **Settings → ankiquest → Deck completion notifications**, on desktop under **Tools → AnkiQuest deck notifications…**, or under **What I share** on the website's settings page, which **Manage deck notifications** on your dashboard profile opens. ticking a deck ticks its subdecks.

after you review at least one card in a deck and finish its scheduled work for the day, selected people receive a message such as “cerro has finished their Spanish studies for today.” A parent deck includes its subdecks. daily limits are respected, and learning cards due later that day still count as unfinished work. each deck is announced at most once per Anki day, using your Anki day rollover, even across retries or a server restart. turning sharing on after finishing a deck does not send a retrospective announcement.

when a deck and its subdeck complete together with the same review total, each recipient hears only about the most specific deck they follow. parent notifications remain when they cover additional reviews or different recipients. suppressed parent completions are still recorded for the day, so later uploads cannot announce them again.

recipients receive announcements through the Android app's background notification checks (roughly every 15 minutes, subject to Android's background limits), on desktop through the add-on's own check every five minutes, and through their configured ntfy topic when available (the server checks every 20 seconds). each announcement can be answered once, with a cheer or your own words: from the Android notification itself, or from **Tools → AnkiQuest inbox…** on desktop. `POST /api/reply/<user>` with `{"notification": 1, "message": "Good job!"}` delivers the answer, which can be answered in turn. the upload response lists what it just announced, so the client that finished a deck can say who was told. deck names and recipient preferences are private to the authenticated player; only selected recipients receive the completion message. the settings page reuses the current server account session. it never stores the token in URLs, local storage or session storage. AnkiDroid supplies its saved token only to its configured dashboard; browsing another player does not reuse that credential.

to control announcements you receive, open **Deck completion alerts I receive** on your settings page; **Notifications I receive** on the leaderboard or your dashboard profile leads there. your signed-in account is reused; otherwise sign in. select a person under **Unsubscribe from specific people** and save to remove yourself from all of their deck-sharing lists. they cannot select you again, including through an older client or an already-open settings window. only you can subscribe again by clearing their name and saving. previous deck selections are restored unless the sender has since edited or deleted them; subscribing never adds you to other private decks. these controls work on the website and the Android dashboard and apply to desktop, Android, and ntfy delivery without a native app update.

receiving stays enabled by default. Unsubscribing cancels that sender's pending completion pushes, including retries, and removes matching completion alerts from the server inbox and Activity. subscribing again does not replay old alerts; a deck already finished when reporting resumes is treated as a baseline. turn off **Receive deck completion notifications** to pause every sender without changing your subscriptions. sender subscriptions remain editable while all alerts are off. previous per-person mutes are preselected in the new editor; saving converts those selections into unsubscriptions. already delivered device notifications cannot be recalled. streak reminders, nudges, messages, replies, and your own outgoing sharing remain unaffected.

players can opt into nudges through **Automatic progress nudges** on the settings page. when a place on the weekly board, their best day ever or the next level is within 150 XP, they hear about it once a day each, in reviews as well as XP. nudges only arrive between 9:00 and 22:00 of a player's own day, and only after they have already reviewed something, so they never tell anyone to start studying.

an ntfy push is marked delivered only after a successful HTTP response. urgent streak warnings and existing notification types request high priority; other community reminders use normal priority, subject to the phone's notification settings. failed pushes retry after 20 seconds, backing off to at most 15 minutes. a recipient without an ntfy topic (or a server without `ntfy`) gets no push: the worker marks the row `push_cancelled = 2` ("no push destination", unlike `1` for a real cancellation such as a mute or opt-out), and the inbox copy stays for the phone's own checks. adding a topic later does not push those older messages. `fetched_at` records when the player's inbox request (`GET /api/notifications/<user>` or Activity) first returned a message, separately from `read_at`. the queue and inbox retain messages for seven days. retries take turns between recipients and limit network work to 20 seconds per server check. unlocks retain their existing ntfy-only delivery. community reminders are available through both the inbox and ntfy; their relevance and quiet hours are rechecked before delivery. upgrading retires pending legacy streak warnings. a server restart or a lost HTTP response can occasionally cause a duplicate push, but retries keep the same inbox notification.

the server and the client used to study must both be updated. clients only report progress for decks you share, so players who never enable a deck send no deck data. sending the deck list again replaces the stored one, which removes deleted decks.

AnkiQuest supports English, German, Spanish, French and Portuguese. Updated Android and desktop clients pass the language selected in Anki, including when it differs from the phone's language. standalone browsers use their preferred language. other languages currently fall back to English. the catalogs are in `static/translations-*.json` (Spanish: `static/translations-es.json`); Android strings are in `values-es/ankiquest*.xml`. names, deck names, goal titles and written messages are kept as authored.

authenticated profile, upload and inbox requests remember the owner's `Accept-Language` for later server pushes. public profile views do not change it. `GET` and `POST /api/language/<user>` also require the owner's bearer token or personal session; cookie writes require CSRF protection. a POST accepts `{"language":"es-ES"}`. stored notification text remains unchanged so each recipient can receive their own translation.

clients may include a `decks` array in the review upload. each entry has `id` (a string), `name`, `remaining`, `reviewed_today`, and `day` (the local Anki day number, days since the Unix epoch after applying timezone and rollover). omit this field when a reliable snapshot is unavailable. initial silent uploads populate the deck list without announcing completions. set `"catalog": true` when `decks` is the full deck list; decks missing from it are removed.

`GET /api/decks/<user>` with the user's bearer token returns private deck preferences and available recipients: friends and group mates who have used AnkiQuest at least once (an upload or a device sign-in) or have an ntfy topic. someone already chosen for a deck stays accepted for that deck, so saving an unchanged selection still works. `POST` to the same endpoint accepts `{"decks":[{"id":"123","enabled":true,"recipients":["hill"]}]}`. `GET /api/notifications/<user>` with the recipient's bearer token returns their recent completion announcements, with `id`, `title`, `body`, `day`, and `created_at` (Unix seconds). these endpoints never expose another player's deck settings or notification inbox without that player's token.

`GET /api/deck-subscriptions/<user>` requires the recipient's token or personal member session and returns `{"enabled":true,"muted_senders":[],"unsubscribed_senders":[],"sharing_senders":["hill"],"senders":[{"user":"hill","display":"hill"}]}`. `sharing_senders` lists owners of enabled decks that currently select this recipient, even if the recipient has paused all alerts. the editor shows those senders plus saved unsubscriptions and legacy mutes; `senders` supplies identity labels and validation choices. `POST` accepts `{"enabled":true,"unsubscribed_senders":["hill"]}` and returns the updated settings. at most 100 distinct sender IDs can be selected. IDs must be in the available senders; unknown fields, duplicates, invalid names, and unsubscribing from yourself are rejected. the response exposes identities, never another person's deck names. Personal-session writes require the site's CSRF header. saving subscriptions also clears legacy mutes; the website first includes those mutes in the unsubscribe selection.

the older `/api/notification-preferences/<user>` endpoint has been removed. mutes saved through it still apply until the player next saves subscriptions. older outgoing settings cannot restore a recipient who has unsubscribed.

## NixOS

```nix
inputs.ankiquest.url = "github:AnkiQuest/AnkiQuest-Server";

imports = [inputs.ankiquest.nixosModules.default];

services.ankiquest = {
  enable = true;
  domain = "anki.example.com";
  weekTimezone = "Europe/Berlin";
  ntfy = "https://ntfy.sh";
  registration = true;
  users.hill.ntfyTopic = "some-secret-topic";
};
```

as in the JSON configuration, `users.hill` takes the name `hill`: hill needs an account before this. `configuredTokens` and `users.<name>.tokenFile` are gone; see [configured tokens](#configured-tokens) to move those players to accounts.

the module runs the server in a tight sandbox. systemd holds the port and
passes it in, and the service may not connect to loopback or private
addresses, only out to the internet for ntfy. so `ntfy` must be a public
server. outside systemd, `addr` is bound as usual.

`GET /api/health` needs no sign-in, even on a private site, and is never cached. it answers 200 with `{"ok": true, "worker_age_s": 12}` while the state database can be locked within two seconds and the background worker finished a pass in the last 100 seconds, and 503 with `"ok": false` otherwise. it says nothing about players. release builds abort on a panic, so a crashed server or worker exits and systemd restarts it.

## development

the pages' scripts are TypeScript in `web/`; build.rs bundles them with esbuild and the server embeds the result, serving each page's own script from `/pages/…` where a page has `<script data-entry="pages/…"></script>`. translation lives in `crates/i18n`, which the server links directly and the pages load as `/i18n.wasm` (built from `crates/i18n-wasm`), so both look up the same catalogs the same way.

the companion art is the pinned [AnkiQuest-Art](https://github.com/AnkiQuest/AnkiQuest-Art) release, staged into `art/`; build.rs reads its masters, so stage it first.

```sh
cargo install --locked --git https://github.com/AnkiQuest/Infra ankiquest-ci
ankiquest-ci art --out art masters.zip archive.zip manifest.json poses.json
rustup target add wasm32-unknown-unknown
npm ci
npm run typecheck
cargo test --workspace
npm run test:web
```
